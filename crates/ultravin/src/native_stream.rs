//! Bounded, ordered native-thread streaming with reusable result slots.

use std::any::Any;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use crate::{
    current_year_at, decode_full_cached, decode_id_cached, Db, DecodeResult, DecodeWorkspace,
};

const MAX_RETAINED_VIN_BYTES: usize = 64;

/// A batch mostly hit the result cache when at most one row in this many
/// missed.
const MISS_SHARE: usize = 4;

#[cfg(test)]
static PANIC_WORKER_BATCH: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(usize::MAX);
#[cfg(test)]
static PANIC_WORKER_INPUT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(usize::MAX);
#[cfg(test)]
static PANIC_DECODE_BATCH: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(usize::MAX);
#[cfg(test)]
static PANIC_DECODE_INPUT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(usize::MAX);

/// Resource limits for native-thread streaming.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NativeStreamConfig {
    pub workers: usize,
    /// Rows of a worker's batch while its rows miss the result cache. While
    /// they mostly hit, its batches grow, up to `batch_size +
    /// max_inflight_rows / workers` rows.
    pub batch_size: usize,
    pub slots_per_worker: usize,
    /// Rows that missed the result cache, held across all worker slots.
    /// A hit shares its element list with the cache and is not counted. The
    /// cap is checked when a batch is claimed, before its rows are known to
    /// hit; see [`Db::decode_native_stream_at`] for the worst case.
    pub max_inflight_rows: usize,
}

impl NativeStreamConfig {
    /// Check the configuration before any worker or result-slot allocation.
    pub fn validate(self) -> Result<Self, NativeStreamError> {
        if self.workers == 0 {
            return Err(NativeStreamError::InvalidConfig(
                "workers must be greater than zero",
            ));
        }
        if self.batch_size == 0 {
            return Err(NativeStreamError::InvalidConfig(
                "batch_size must be greater than zero",
            ));
        }
        if self.slots_per_worker == 0 {
            return Err(NativeStreamError::InvalidConfig(
                "slots_per_worker must be greater than zero",
            ));
        }
        if self.max_inflight_rows == 0 {
            return Err(NativeStreamError::InvalidConfig(
                "max_inflight_rows must be greater than zero",
            ));
        }
        if self.batch_size > self.max_inflight_rows {
            return Err(NativeStreamError::InvalidConfig(
                "batch_size must not exceed max_inflight_rows",
            ));
        }
        let slots = self.workers.checked_mul(self.slots_per_worker).ok_or(
            NativeStreamError::InvalidConfig("workers * slots_per_worker overflows usize"),
        )?;
        let cells = slots
            .checked_mul(self.batch_size)
            .ok_or(NativeStreamError::InvalidConfig(
                "total result-slot size overflows usize",
            ))?;
        if cells > isize::MAX as usize / std::mem::size_of::<Option<DecodeResult<'static>>>() {
            return Err(NativeStreamError::InvalidConfig(
                "total result-slot allocation exceeds platform limits",
            ));
        }
        Ok(self)
    }
}

/// The caller model year of each input row.
#[derive(Clone, Copy)]
pub(crate) enum Years<'a> {
    /// The same year, or none, for every row.
    All(Option<i32>),
    /// Entry `i` for row `i`; a `None` or missing entry means none.
    Each(&'a [Option<i32>]),
}

impl<'a> Years<'a> {
    pub(crate) fn each(years: Option<&'a [Option<i32>]>) -> Self {
        years.map_or(Self::All(None), Self::Each)
    }

    pub(crate) fn at(self, row: usize) -> Option<i32> {
        match self {
            Self::All(year) => year,
            Self::Each(years) => years.get(row).copied().flatten(),
        }
    }
}

/// A complete batch borrowed from a worker-owned result slot, delivered in
/// stream order: input order, unless the stream visits the inputs in another
/// order (see [`NativeBatch::input_indices`]).
pub struct NativeBatch<'batch, 'db> {
    batch_index: usize,
    start_index: usize,
    results: &'batch mut [Option<DecodeResult<'db>>],
    /// The input index of each row, when the stream reorders its inputs.
    order: Option<&'batch [u32]>,
    /// Each row's result id, and whether this batch decoded it.
    ids: &'batch [u64],
    #[cfg_attr(not(test), allow(dead_code))]
    fresh: &'batch [bool],
}

impl<'batch, 'db> NativeBatch<'batch, 'db> {
    pub fn batch_index(&self) -> usize {
        self.batch_index
    }

    pub fn start_index(&self) -> usize {
        self.start_index
    }

    pub fn len(&self) -> usize {
        self.results.len()
    }

    pub fn is_empty(&self) -> bool {
        self.results.is_empty()
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = &DecodeResult<'db>> + '_ {
        self.results
            .iter()
            .map(|result| result.as_ref().expect("published native slot is complete"))
    }

    /// The position in the stream's inputs of each result, in [`Self::iter`]
    /// order: `start_index..start_index + len` unless the stream reorders.
    pub fn input_indices(&self) -> impl ExactSizeIterator<Item = usize> + '_ {
        let (start, order) = (self.start_index, self.order);
        (0..self.len()).map(move |row| order.map_or(start + row, |order| order[row] as usize))
    }

    /// The id of each result, in [`Self::iter`] order: rows with one id hold
    /// equal results apart from `vin`. A row decoded by this batch is
    /// [`Self::fresh`]; any other shares the result of a fresh row of this or
    /// another batch of the stream. Empty for a batch not off a stream.
    /// Not part of the API: `ultravin-py` builds Python objects once per id.
    #[doc(hidden)]
    pub fn result_ids(&self) -> &[u64] {
        self.ids
    }

    /// Whether this batch decoded each row, in [`Self::iter`] order: exactly
    /// one row of a stream is fresh for each id. Empty as `result_ids` is.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn fresh(&self) -> &[bool] {
        self.fresh
    }

    /// All of a call's results, in input order, as one batch.
    pub(crate) fn whole(results: &'batch mut [Option<DecodeResult<'db>>]) -> Self {
        Self {
            batch_index: 0,
            start_index: 0,
            results,
            order: None,
            ids: &[],
            fresh: &[],
        }
    }

    /// Move the results out with their input indices; their rows decode into
    /// new storage next time.
    pub(crate) fn take(&mut self) -> impl Iterator<Item = (usize, DecodeResult<'db>)> + '_ {
        let (start, order) = (self.start_index, self.order);
        self.results
            .iter_mut()
            .enumerate()
            .map(move |(row, result)| {
                let index = order.map_or(start + row, |order| order[row] as usize);
                (
                    index,
                    result.take().expect("published native slot is complete"),
                )
            })
    }
}

/// Failure to configure or finish native streaming.
#[derive(Debug)]
pub enum NativeStreamError {
    InvalidConfig(&'static str),
    WorkerStopped,
}

impl fmt::Display for NativeStreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(message) => write!(f, "invalid native stream config: {message}"),
            Self::WorkerStopped => f.write_str("native decode worker stopped before completion"),
        }
    }
}

impl std::error::Error for NativeStreamError {}

/// Stream decoded batches from the embedded database in input order. Batch
/// lengths vary; see [`Db::decode_native_stream_at`].
pub fn decode_native_stream_at<F>(
    inputs: &[String],
    model_year: Option<i32>,
    now_micros: i64,
    config: NativeStreamConfig,
    consume: F,
) -> Result<(), NativeStreamError>
where
    F: for<'batch> FnMut(NativeBatch<'batch, 'static>),
{
    Db::embedded().decode_native_stream_at(inputs, model_year, now_micros, config, consume)
}

enum SlotState {
    Free,
    Published { len: usize, permit: Permit },
    Recycle { len: usize, permit: Permit },
}

struct Slot<'db, T> {
    results: Vec<Option<DecodeResult<'db>>>,
    ids: Vec<u64>,
    fresh: Vec<bool>,
    /// What the converter made of the published batch.
    output: Option<T>,
    state: SlotState,
}

impl<'db, T> Slot<'db, T> {
    fn new(batch_size: usize) -> Self {
        Self {
            results: (0..batch_size).map(|_| None).collect(),
            ids: vec![0; batch_size],
            fresh: vec![false; batch_size],
            output: None,
            state: SlotState::Free,
        }
    }
}

/// The next row and batch number to claim, and the rows that claims hold
/// until recycled. Claims reserve rows only under the `next` lock, so they
/// reserve in batch order, and a batch that holds more after decoding adds
/// them without waiting: an earlier batch never waits on rows a later one
/// holds.
struct Coordinator {
    next: Mutex<(usize, usize)>,
    inflight_rows: AtomicUsize,
    max_inflight_rows: usize,
    /// Workers waiting for `inflight_rows` to fall.
    row_waiters: AtomicUsize,
    cancelled: AtomicBool,
    /// One per worker: everything a worker can wait on wakes only it.
    wakes: Vec<Wake>,
}

const WAKE_EMPTY: u8 = 0;
const WAKE_NOTIFIED: u8 = 1;
const WAKE_PARKED: u8 = 2;

/// A worker's wake-up token and recycle bitmask, sharing one cache line so
/// marking a slot reusable and waking its owner hit the same line.
///
/// The wake state uses the standard three-state `SeqCst` protocol
/// (`EMPTY` / `NOTIFIED` / `PARKED`) so a `wake()` arriving between a worker's
/// condition check and `wait()` leaves `NOTIFIED` set without locking or
/// calling `notify_one()`, and only a `PARKED` worker triggers the mutex +
/// condvar notification. Lost wakeups are impossible:
/// - `mark_recycle` / `cancelled` / `inflight_rows` all store with `SeqCst`
///   before calling `wake()`.
/// - `wake()` reads `NOTIFIED` or swaps to `NOTIFIED` with `SeqCst`.
/// - `wait()` consumes `NOTIFIED` (swapping/storing `EMPTY` with `SeqCst`)
///   before returning, so any `wake()` that observed `NOTIFIED` ordered its
///   prior state update before the worker's next `SeqCst` re-check.
#[repr(align(128))]
#[derive(Default)]
struct Wake {
    state: AtomicU8,
    recycle_mask: AtomicU64,
    recycle_overflow: AtomicBool,
    lock: Mutex<()>,
    changed: Condvar,
}

impl Wake {
    fn wake(&self) {
        if self.state.load(SeqCst) == WAKE_NOTIFIED {
            return;
        }
        if self.state.swap(WAKE_NOTIFIED, SeqCst) == WAKE_PARKED {
            drop(lock(&self.lock));
            self.changed.notify_one();
        }
    }

    fn wait(&self) {
        if self.state.swap(WAKE_EMPTY, SeqCst) == WAKE_NOTIFIED {
            return;
        }
        let mut guard = lock(&self.lock);
        if self
            .state
            .compare_exchange(WAKE_EMPTY, WAKE_PARKED, SeqCst, SeqCst)
            .is_err()
        {
            // Single waiter: failure means a waker stored `WAKE_NOTIFIED`.
            self.state.store(WAKE_EMPTY, SeqCst);
            return;
        }
        while self.state.load(SeqCst) == WAKE_PARKED {
            guard = self
                .changed
                .wait(guard)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        self.state.store(WAKE_EMPTY, SeqCst);
    }

    fn mark_recycle(&self, slot_index: usize) {
        if slot_index < 64 {
            self.recycle_mask.fetch_or(1u64 << slot_index, SeqCst);
        } else {
            self.recycle_overflow.store(true, SeqCst);
        }
    }

    fn take_recycle(&self, has_overflow_slots: bool) -> (u64, bool) {
        let mask = if self.recycle_mask.load(SeqCst) != 0 {
            self.recycle_mask.swap(0, SeqCst)
        } else {
            0
        };
        let overflow = has_overflow_slots
            && self.recycle_overflow.load(SeqCst)
            && self.recycle_overflow.swap(false, SeqCst);
        (mask, overflow)
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Coordinator {
    /// Claim the next `len` rows (fewer at the end), reserving at most
    /// `base` of them: a batch longer than `base` follows one that mostly
    /// hit, and settles its true count once decoded.
    fn claim(self: &Arc<Self>, rows: usize, len: usize, base: usize) -> Claim {
        let mut next = lock(&self.next);
        if self.cancelled() {
            return Claim::Cancelled;
        }
        let (start, batch) = *next;
        if start >= rows {
            return Claim::Finished;
        }
        let end = start + len.min(rows - start);
        let reserve = (end - start).min(base);
        if self.inflight_rows.load(SeqCst) > self.max_inflight_rows - reserve {
            return Claim::Blocked(reserve);
        }
        *next = (end, batch + 1);
        self.inflight_rows.fetch_add(reserve, SeqCst);
        Claim::Work {
            batch,
            start,
            end,
            permit: Permit {
                coordinator: Arc::clone(self),
                rows: reserve,
            },
        }
    }

    /// Wait until `rows` more fit under the cap, or anything else wakes `owner`.
    fn wait_for_rows(&self, owner: usize, rows: usize) {
        self.row_waiters.fetch_add(1, SeqCst);
        // Look again now that a dropped permit will wake us.
        if !self.cancelled() && self.inflight_rows.load(SeqCst) > self.max_inflight_rows - rows {
            self.wakes[owner].wait();
        }
        self.row_waiters.fetch_sub(1, SeqCst);
    }

    fn cancel(&self) {
        self.cancelled.store(true, SeqCst);
        for wake in &self.wakes {
            wake.wake();
        }
    }

    fn cancelled(&self) -> bool {
        self.cancelled.load(SeqCst)
    }
}

struct Permit {
    coordinator: Arc<Coordinator>,
    rows: usize,
}

impl Permit {
    /// Hold `rows` instead. Adding never waits, so it may pass the cap.
    fn settle(&mut self, rows: usize) {
        if rows > self.rows {
            let more = rows - self.rows;
            self.coordinator.inflight_rows.fetch_add(more, SeqCst);
        } else if rows < self.rows {
            self.release(self.rows - rows);
        }
        self.rows = rows;
    }

    fn release(&self, rows: usize) {
        let coordinator = &self.coordinator;
        coordinator.inflight_rows.fetch_sub(rows, SeqCst);
        if coordinator.row_waiters.load(SeqCst) > 0 {
            for wake in &coordinator.wakes {
                wake.wake();
            }
        }
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.release(self.rows);
    }
}

enum Claim {
    Work {
        batch: usize,
        start: usize,
        end: usize,
        permit: Permit,
    },
    Blocked(usize),
    Finished,
    Cancelled,
}

enum Published {
    Ready {
        batch: usize,
        owner: usize,
        slot: usize,
    },
    Panicked(Box<dyn Any + Send>),
}

struct PublishState {
    queue: VecDeque<Published>,
    open_senders: usize,
    waiting: bool,
}

/// Multi-producer, single-consumer batch queue backed by a preallocated
/// `VecDeque` so sends never allocate list nodes or touch `mpmc`'s waker
/// mutex, and only signal the condvar when the consumer is parked.
struct PublishQueue {
    state: Mutex<PublishState>,
    ready: Condvar,
}

impl PublishQueue {
    fn new(open_senders: usize, capacity: usize) -> Self {
        Self {
            state: Mutex::new(PublishState {
                queue: VecDeque::with_capacity(capacity),
                open_senders,
                waiting: false,
            }),
            ready: Condvar::new(),
        }
    }

    fn send(&self, message: Published) {
        let notify = {
            let mut state = lock(&self.state);
            state.queue.push_back(message);
            std::mem::take(&mut state.waiting)
        };
        if notify {
            self.ready.notify_one();
        }
    }

    fn close_sender(&self) {
        let notify = {
            let mut state = lock(&self.state);
            state.open_senders = state.open_senders.saturating_sub(1);
            state.open_senders == 0 && std::mem::take(&mut state.waiting)
        };
        if notify {
            self.ready.notify_one();
        }
    }

    /// Swap all queued messages into the empty `out` buffer; returns `false`
    /// only when all senders have closed and the queue is empty.
    fn recv_batch(&self, out: &mut VecDeque<Published>) -> bool {
        debug_assert!(out.is_empty());
        let mut state = lock(&self.state);
        loop {
            if !state.queue.is_empty() {
                std::mem::swap(&mut state.queue, out);
                return true;
            }
            if state.open_senders == 0 {
                return false;
            }
            state.waiting = true;
            state = self
                .ready
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state.waiting = false;
        }
    }

    fn take_panic(&self, mut local: VecDeque<Published>) -> Option<Box<dyn Any + Send>> {
        while let Some(message) = local.pop_front() {
            if let Published::Panicked(payload) = message {
                return Some(payload);
            }
        }
        let mut state = lock(&self.state);
        while let Some(message) = state.queue.pop_front() {
            if let Published::Panicked(payload) = message {
                return Some(payload);
            }
        }
        None
    }
}

struct PublishSender<'a>(&'a PublishQueue);

impl PublishSender<'_> {
    fn send(&self, message: Published) {
        self.0.send(message);
    }
}

impl Drop for PublishSender<'_> {
    fn drop(&mut self) {
        self.0.close_sender();
    }
}

fn clear_slot<T>(slot: &mut Slot<'_, T>, len: usize) {
    for result in &mut slot.results[..len] {
        drop(result.take());
    }
    slot.output = None;
}

/// Empty each row but keep its buffers. A row sharing a result-table
/// entry's elements keeps that result too: a hit on the same entry then
/// rewrites only `vin`, and any other decode resets every field itself.
/// Rows from `base` on, which only a long batch fills, drop owned element
/// buffers so long batches do not retain unbounded unique allocations, while
/// keeping shared entry handles alive so repeated vehicles stay uncopied.
fn prepare_slot_reuse<T>(slot: &mut Slot<'_, T>, len: usize, base: usize) {
    for (row, result) in slot.results[..len].iter_mut().enumerate() {
        let Some(result) = result else { continue };
        result.vin.clear();
        if result.vin.capacity() > MAX_RETAINED_VIN_BYTES {
            result.vin = String::new();
        }
        if result.elements.is_shared() {
            continue;
        }
        if row >= base {
            result.elements = crate::Elements::default();
        }
        result.wmi.clear();
        result.descriptor.clear();
        result.error_codes.clear();
        if result.error_codes.capacity() > 16 {
            result.error_codes = Vec::new();
        }
        result.corrected_vin.clear();
        if result.corrected_vin.capacity() > MAX_RETAINED_VIN_BYTES {
            result.corrected_vin = String::new();
        }
        let elements = result.elements.to_mut();
        crate::clear_elements(elements);
        if elements.capacity() > crate::MAX_RETAINED_ELEMENTS {
            *elements = Vec::new();
        }
    }
}

fn clear_all_slots<T>(slots: &[Mutex<Slot<'_, T>>]) {
    for mutex in slots {
        let mut slot = lock(mutex);
        let len = slot.results.len();
        clear_slot(&mut slot, len);
        slot.state = SlotState::Free;
    }
}

fn recycle_slot<T>(
    mutex: &Mutex<Slot<'_, T>>,
    index: usize,
    free: &mut Vec<usize>,
    cancelled: bool,
    retain_results: bool,
    base: usize,
) {
    let mut slot = lock(mutex);
    let recyclable = matches!(slot.state, SlotState::Recycle { .. })
        || (cancelled && matches!(slot.state, SlotState::Published { .. }));
    if !recyclable {
        return;
    }
    let state = std::mem::replace(&mut slot.state, SlotState::Free);
    let (len, permit) = match state {
        SlotState::Published { len, permit } | SlotState::Recycle { len, permit } => (len, permit),
        SlotState::Free => unreachable!(),
    };
    if retain_results && !cancelled {
        prepare_slot_reuse(&mut slot, len, base);
    } else {
        clear_slot(&mut slot, len);
    }
    drop(permit);
    free.push(index);
}

fn recycle<T>(
    slots: &[Mutex<Slot<'_, T>>],
    wake: &Wake,
    free: &mut Vec<usize>,
    cancelled: bool,
    retain_results: bool,
    base: usize,
) {
    if cancelled {
        for (index, mutex) in slots.iter().enumerate() {
            recycle_slot(mutex, index, free, true, retain_results, base);
        }
        return;
    }
    let (mut mask, overflow) = wake.take_recycle(slots.len() > 64);
    if mask == 0 && !overflow {
        return;
    }
    while mask != 0 {
        let index = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        recycle_slot(&slots[index], index, free, false, retain_results, base);
    }
    if overflow {
        for (index, mutex) in slots.iter().enumerate().skip(64) {
            recycle_slot(mutex, index, free, false, retain_results, base);
        }
    }
}

/// What every worker of one stream shares.
struct Job<'a, 'db, S, C> {
    db: &'db Db,
    inputs: &'a [S],
    /// The input index of each stream row, or input order.
    order: Option<&'a [u32]>,
    /// True when the caller already proved `inputs` is sorted by `locality_key`.
    already_sorted: bool,
    /// True when the caller only reads `DecodeResult` on `fresh` rows.
    ids_only_hits: bool,
    years: Years<'a>,
    now_micros: i64,
    current_year: i32,
    batch_size: usize,
    /// The longest batch a worker claims.
    max_batch_size: usize,
    retain_results: bool,
    result_table: &'a crate::result_cache::Table<'db>,
    convert: &'a C,
}

fn worker<'db, S, T, C>(
    owner: usize,
    job: &Job<'_, 'db, S, C>,
    slots: &[Mutex<Slot<'db, T>>],
    coordinator: &Arc<Coordinator>,
    published: &PublishSender<'_>,
) where
    S: AsRef<str>,
    C: Fn(&mut NativeBatch<'_, 'db>) -> T,
{
    let inputs = job.inputs;
    let base = job.batch_size;
    let mut free = (0..slots.len()).rev().collect::<Vec<_>>();
    let mut order = Vec::<(u64, usize)>::with_capacity(base.min(inputs.len()));
    let mut decode_workspace = DecodeWorkspace::default();
    // The next batch's length: it doubles after a batch that mostly hit the
    // result cache, whose rows cost little time or memory, and falls back to
    // `base` after one that did not.
    let mut len = base;
    loop {
        let cancelled = coordinator.cancelled();
        recycle(
            slots,
            &coordinator.wakes[owner],
            &mut free,
            cancelled,
            job.retain_results,
            base,
        );
        if cancelled {
            clear_all_slots(slots);
            return;
        }
        if free.is_empty() {
            coordinator.wakes[owner].wait();
            continue;
        }
        match coordinator.claim(inputs.len(), len, base) {
            Claim::Work {
                batch,
                start,
                end,
                mut permit,
            } => {
                #[cfg(test)]
                if PANIC_WORKER_INPUT.load(std::sync::atomic::Ordering::SeqCst)
                    == inputs.as_ptr() as usize
                    && PANIC_WORKER_BATCH
                        .compare_exchange(
                            batch,
                            usize::MAX,
                            std::sync::atomic::Ordering::SeqCst,
                            std::sync::atomic::Ordering::SeqCst,
                        )
                        .is_ok()
                {
                    panic!("injected native worker panic");
                }
                let slot_index = free.pop().expect("checked nonempty free slots");
                let mut slot = lock(&slots[slot_index]);
                if slot.results.len() < end - start {
                    slot.results.resize_with(end - start, || None);
                    slot.ids.resize(end - start, 0);
                    slot.fresh.resize(end - start, false);
                }
                let hits = decode_workspace.results.hits();
                let decoded = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let need_sort = if job.order.is_some() || job.already_sorted {
                        false
                    } else {
                        let mut prev = 0u64;
                        let mut sorted = true;
                        for vin in &inputs[start..end] {
                            let key = crate::locality_key(vin.as_ref());
                            if key < prev {
                                sorted = false;
                                break;
                            }
                            prev = key;
                        }
                        !sorted
                    };
                    let Slot {
                        results,
                        ids,
                        fresh,
                        output,
                        ..
                    } = &mut *slot;
                    let batch_len = end - start;
                    let results = &mut results[..batch_len];
                    let ids = &mut ids[..batch_len];
                    let fresh = &mut fresh[..batch_len];
                    #[cfg(test)]
                    let check_panic = || {
                        if PANIC_DECODE_INPUT.load(std::sync::atomic::Ordering::SeqCst)
                            == inputs.as_ptr() as usize
                            && PANIC_DECODE_BATCH
                                .compare_exchange(
                                    batch,
                                    usize::MAX,
                                    std::sync::atomic::Ordering::SeqCst,
                                    std::sync::atomic::Ordering::SeqCst,
                                )
                                .is_ok()
                        {
                            panic!("injected partial native decode panic");
                        }
                    };
                    if need_sort {
                        order.clear();
                        order.extend(
                            (start..end)
                                .map(|row| (crate::locality_key(inputs[row].as_ref()), row)),
                        );
                        order.sort_unstable_by_key(|&(key, _)| key);
                        if job.ids_only_hits {
                            for (_, row) in order.iter().copied() {
                                let local = row - start;
                                let (id, decoded) = decode_id_cached(
                                    job.db,
                                    inputs[row].as_ref(),
                                    job.now_micros,
                                    job.current_year,
                                    job.years.at(row),
                                    &mut results[local],
                                    job.result_table,
                                    &mut decode_workspace,
                                );
                                ids[local] = id;
                                fresh[local] = decoded;
                                #[cfg(test)]
                                check_panic();
                            }
                        } else {
                            for (_, row) in order.iter().copied() {
                                let local = row - start;
                                let (id, decoded) = decode_full_cached(
                                    job.db,
                                    inputs[row].as_ref(),
                                    job.now_micros,
                                    job.current_year,
                                    job.years.at(row),
                                    &mut results[local],
                                    job.result_table,
                                    &mut decode_workspace,
                                );
                                ids[local] = id;
                                fresh[local] = decoded;
                                #[cfg(test)]
                                check_panic();
                            }
                        }
                    } else if let Some(order_slice) = job.order {
                        if job.ids_only_hits {
                            for (((result_slot, id_slot), fresh_slot), &idx) in results
                                .iter_mut()
                                .zip(ids.iter_mut())
                                .zip(fresh.iter_mut())
                                .zip(&order_slice[start..end])
                            {
                                let index = idx as usize;
                                let (id, decoded) = decode_id_cached(
                                    job.db,
                                    inputs[index].as_ref(),
                                    job.now_micros,
                                    job.current_year,
                                    job.years.at(index),
                                    result_slot,
                                    job.result_table,
                                    &mut decode_workspace,
                                );
                                *id_slot = id;
                                *fresh_slot = decoded;
                                #[cfg(test)]
                                check_panic();
                            }
                        } else {
                            for (((result_slot, id_slot), fresh_slot), &idx) in results
                                .iter_mut()
                                .zip(ids.iter_mut())
                                .zip(fresh.iter_mut())
                                .zip(&order_slice[start..end])
                            {
                                let index = idx as usize;
                                let (id, decoded) = decode_full_cached(
                                    job.db,
                                    inputs[index].as_ref(),
                                    job.now_micros,
                                    job.current_year,
                                    job.years.at(index),
                                    result_slot,
                                    job.result_table,
                                    &mut decode_workspace,
                                );
                                *id_slot = id;
                                *fresh_slot = decoded;
                                #[cfg(test)]
                                check_panic();
                            }
                        }
                    } else if job.ids_only_hits {
                        for (local, (((result_slot, id_slot), fresh_slot), vin)) in results
                            .iter_mut()
                            .zip(ids.iter_mut())
                            .zip(fresh.iter_mut())
                            .zip(&inputs[start..end])
                            .enumerate()
                        {
                            let (id, decoded) = decode_id_cached(
                                job.db,
                                vin.as_ref(),
                                job.now_micros,
                                job.current_year,
                                job.years.at(start + local),
                                result_slot,
                                job.result_table,
                                &mut decode_workspace,
                            );
                            *id_slot = id;
                            *fresh_slot = decoded;
                            #[cfg(test)]
                            check_panic();
                        }
                    } else {
                        for (local, (((result_slot, id_slot), fresh_slot), vin)) in results
                            .iter_mut()
                            .zip(ids.iter_mut())
                            .zip(fresh.iter_mut())
                            .zip(&inputs[start..end])
                            .enumerate()
                        {
                            let (id, decoded) = decode_full_cached(
                                job.db,
                                vin.as_ref(),
                                job.now_micros,
                                job.current_year,
                                job.years.at(start + local),
                                result_slot,
                                job.result_table,
                                &mut decode_workspace,
                            );
                            *id_slot = id;
                            *fresh_slot = decoded;
                            #[cfg(test)]
                            check_panic();
                        }
                    }
                    *output = Some((job.convert)(&mut NativeBatch {
                        batch_index: batch,
                        start_index: start,
                        results,
                        order: job.order.map(|order| &order[start..end]),
                        ids,
                        fresh,
                    }));
                }));
                match decoded {
                    Ok(()) => {
                        let rows = end - start;
                        let misses = rows - (decode_workspace.results.hits() - hits) as usize;
                        permit.settle(misses);
                        len = if misses * MISS_SHARE <= rows {
                            len.saturating_mul(2).min(job.max_batch_size)
                        } else {
                            base
                        };
                        slot.state = SlotState::Published { len: rows, permit };
                        drop(slot);
                        published.send(Published::Ready {
                            batch,
                            owner,
                            slot: slot_index,
                        });
                    }
                    Err(payload) => {
                        clear_slot(&mut slot, end - start);
                        drop(permit);
                        drop(slot);
                        coordinator.cancel();
                        published.send(Published::Panicked(payload));
                    }
                }
            }
            Claim::Blocked(rows) => coordinator.wait_for_rows(owner, rows),
            Claim::Finished => {
                if free.len() == slots.len() {
                    clear_all_slots(slots);
                    return;
                }
                coordinator.wakes[owner].wait();
            }
            Claim::Cancelled => {}
        }
    }
}

impl Db {
    /// Decode on scoped native workers and lend each ordered batch to `consume`.
    ///
    /// Batches vary in length. A worker's batches have `config.batch_size`
    /// rows (fewer at the end of the inputs) until one mostly hits the result
    /// cache, at most a quarter of its rows missing it. Each such batch
    /// doubles the next, up to `batch_size + max_inflight_rows / workers`
    /// rows, and the first that misses more puts it back to `batch_size`.
    /// [`NativeBatch::start_index`] places each batch.
    ///
    /// A claim reserves at most `batch_size` rows against
    /// `max_inflight_rows`; once decoded, a batch holds one row for each of
    /// its misses, since a hit shares its element list with the cache. Input
    /// that misses never lengthens a batch, so it holds what fixed batches
    /// would. At worst, every worker's long batch, claimed after one that
    /// mostly hit, misses throughout, and `2 * max_inflight_rows` missed
    /// rows are held at once.
    pub fn decode_native_stream_at<'db, F>(
        &'db self,
        inputs: &[String],
        model_year: Option<i32>,
        now_micros: i64,
        config: NativeStreamConfig,
        mut consume: F,
    ) -> Result<(), NativeStreamError>
    where
        F: for<'batch> FnMut(NativeBatch<'batch, 'db>),
    {
        self.stream_at(
            inputs,
            None,
            Years::All(model_year),
            now_micros,
            config,
            crate::result_cache::configured_entries(),
            |_| {},
            |batch, ()| consume(batch),
        )
    }

    /// The stream itself: workers on the decoder pool decode the inputs in
    /// batches, visiting row `r` of the stream at input `order[r]` (or `r`),
    /// share a result table of `result_cache_entries`, and pass each batch
    /// to `convert`; `consume` then gets the batches in stream order on the
    /// calling thread, each with what `convert` made of it.
    // The decode inputs, the cache size, then the two per-batch steps.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn stream_at<'db, S, T, C, F>(
        &'db self,
        inputs: &[S],
        order: Option<&[u32]>,
        years: Years<'_>,
        now_micros: i64,
        config: NativeStreamConfig,
        result_cache_entries: usize,
        convert: C,
        mut consume: F,
    ) -> Result<(), NativeStreamError>
    where
        S: AsRef<str> + Sync,
        T: Send,
        C: Fn(&mut NativeBatch<'_, 'db>) -> T + Sync,
        F: for<'batch> FnMut(NativeBatch<'batch, 'db>, T),
    {
        match self.stream_at_try(
            inputs,
            order,
            years,
            now_micros,
            config,
            result_cache_entries,
            convert,
            |batch, output| {
                consume(batch, output);
                Ok::<(), std::convert::Infallible>(())
            },
        ) {
            Ok(()) => Ok(()),
            Err(StreamConsumerError::Stream(err)) => Err(err),
            Err(StreamConsumerError::Consumer(never)) => match never {},
        }
    }

    /// Fallible variant of [`Self::stream_at`]: if `consume` returns `Err(e)`,
    /// workers are cancelled cleanly without unwinding (so callers remain
    /// sound under `panic = "abort"`).
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn stream_at_try<'db, S, T, E, C, F>(
        &'db self,
        inputs: &[S],
        order: Option<&[u32]>,
        years: Years<'_>,
        now_micros: i64,
        config: NativeStreamConfig,
        result_cache_entries: usize,
        convert: C,
        consume: F,
    ) -> Result<(), StreamConsumerError<E>>
    where
        S: AsRef<str> + Sync,
        T: Send,
        C: Fn(&mut NativeBatch<'_, 'db>) -> T + Sync,
        F: for<'batch> FnMut(NativeBatch<'batch, 'db>, T) -> Result<(), E>,
    {
        // A stream stores at most one entry per input; a bigger table only
        // costs its setup and teardown, which a short batch call would feel.
        let result_table = crate::result_cache::Table::new(result_cache_entries.min(inputs.len()));
        self.stream_with_table_at_try(
            inputs,
            order,
            false,
            false,
            years,
            now_micros,
            config,
            &result_table,
            convert,
            consume,
        )
    }

    /// [`Self::stream_at_try`] using a caller-owned result table so multi-chunk
    /// jobs (JSONL streaming, compact parquet) keep their warm cache across chunks.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn stream_with_table_at_try<'db, S, T, E, C, F>(
        &'db self,
        inputs: &[S],
        order: Option<&[u32]>,
        already_sorted: bool,
        ids_only_hits: bool,
        years: Years<'_>,
        now_micros: i64,
        config: NativeStreamConfig,
        result_table: &crate::result_cache::Table<'db>,
        convert: C,
        mut consume: F,
    ) -> Result<(), StreamConsumerError<E>>
    where
        S: AsRef<str> + Sync,
        T: Send,
        C: Fn(&mut NativeBatch<'_, 'db>) -> T + Sync,
        F: for<'batch> FnMut(NativeBatch<'batch, 'db>, T) -> Result<(), E>,
    {
        debug_assert!(order.is_none_or(|order| order.len() == inputs.len()));
        // Workers are jobs on the decoder pool: a caller that is one of its
        // threads would wait on workers that may need that very thread.
        if crate::batch_pool().current_thread_index().is_some() {
            return Err(StreamConsumerError::Stream(
                NativeStreamError::InvalidConfig(
                    "a native stream must not be started from a decoder-pool thread",
                ),
            ));
        }
        let config = config.validate().map_err(StreamConsumerError::Stream)?;
        if inputs.is_empty() {
            return Ok(());
        }
        let batches = inputs.len().div_ceil(config.batch_size);
        let active_workers = config.workers.min(batches);
        let slot_capacity = config.batch_size.min(inputs.len());
        let retain_results = active_workers
            .checked_mul(config.slots_per_worker)
            .and_then(|slots| slots.checked_mul(slot_capacity))
            .is_some_and(|physical_rows| physical_rows <= config.max_inflight_rows);
        let coordinator = Arc::new(Coordinator {
            next: Mutex::new((0, 0)),
            inflight_rows: AtomicUsize::new(0),
            max_inflight_rows: config.max_inflight_rows,
            row_waiters: AtomicUsize::new(0),
            cancelled: AtomicBool::new(false),
            wakes: (0..active_workers).map(|_| Wake::default()).collect(),
        });
        let all_slots = (0..active_workers)
            .map(|_| {
                (0..config.slots_per_worker)
                    .map(|_| Mutex::new(Slot::new(slot_capacity)))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let job = Job {
            db: self,
            inputs,
            order,
            already_sorted,
            ids_only_hits,
            years,
            now_micros,
            current_year: current_year_at(now_micros),
            batch_size: config.batch_size,
            max_batch_size: config
                .batch_size
                .saturating_add(config.max_inflight_rows / active_workers),
            retain_results,
            result_table,
            convert: &convert,
        };
        let queue_capacity = active_workers
            .saturating_mul(config.slots_per_worker)
            .min(batches)
            .saturating_add(active_workers);
        let published = PublishQueue::new(active_workers, queue_capacity);
        let mut local_published = VecDeque::with_capacity(queue_capacity);
        let mut panic_payload = None;
        let mut stream_error = None;
        let mut consumer_error = None;
        // Workers run on the decoder pool's long-lived threads rather than
        // threads of their own: results that outlive the stream (a batch
        // call's `Vec`) are then freed into heaps that keep their pages, not
        // into the abandoned heaps of exited threads.
        crate::batch_pool().in_place_scope(|scope| {
            for (owner, owner_slots) in all_slots.iter().enumerate() {
                let tx = PublishSender(&published);
                let coordinator_ref = Arc::clone(&coordinator);
                let job = &job;
                scope.spawn(move |_| {
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        worker(owner, job, owner_slots, &coordinator_ref, &tx)
                    }));
                    if let Err(payload) = result {
                        coordinator_ref.cancel();
                        recycle(
                            owner_slots,
                            &coordinator_ref.wakes[owner],
                            &mut Vec::new(),
                            true,
                            false,
                            0,
                        );
                        clear_all_slots(owner_slots);
                        tx.send(Published::Panicked(payload));
                    }
                });
            }
            {
                let consumed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut waiting = BTreeMap::new();
                    let (mut next, mut start) = (0, 0);
                    'consume: while start < inputs.len() {
                        if local_published.is_empty() && !published.recv_batch(&mut local_published)
                        {
                            stream_error = Some(NativeStreamError::WorkerStopped);
                            coordinator.cancel();
                            break;
                        }
                        while let Some(message) = local_published.pop_front() {
                            match message {
                                Published::Ready { batch, owner, slot } => {
                                    waiting.insert(batch, (owner, slot));
                                    while let Some((owner, slot_index)) = waiting.remove(&next) {
                                        let mut slot = lock(&all_slots[owner][slot_index]);
                                        let state =
                                            std::mem::replace(&mut slot.state, SlotState::Free);
                                        let (len, permit) = match state {
                                            SlotState::Published { len, permit } => (len, permit),
                                            // Cancelled workers clear slots they already
                                            // published, so a panicking worker's `Panicked`
                                            // can trail this `Ready`. Stop; the drain after
                                            // the join reports that panic, not this symptom.
                                            _ if coordinator.cancelled() => {
                                                stream_error =
                                                    Some(NativeStreamError::WorkerStopped);
                                                break 'consume;
                                            }
                                            _ => panic!(
                                                "native worker published an unavailable slot"
                                            ),
                                        };
                                        let consumed = std::panic::catch_unwind(
                                            std::panic::AssertUnwindSafe(|| {
                                                let Slot {
                                                    results,
                                                    ids,
                                                    fresh,
                                                    output,
                                                    ..
                                                } = &mut *slot;
                                                consume(
                                                    NativeBatch {
                                                        batch_index: next,
                                                        start_index: start,
                                                        results: &mut results[..len],
                                                        order: order.map(|order| {
                                                            &order[start..start + len]
                                                        }),
                                                        ids: &ids[..len],
                                                        fresh: &fresh[..len],
                                                    },
                                                    output.take().expect(
                                                        "a published slot holds its output",
                                                    ),
                                                )
                                            }),
                                        );
                                        slot.state = SlotState::Recycle { len, permit };
                                        drop(slot);
                                        coordinator.wakes[owner].mark_recycle(slot_index);
                                        coordinator.wakes[owner].wake();
                                        match consumed {
                                            Ok(Ok(())) => {}
                                            Ok(Err(err)) => {
                                                consumer_error = Some(err);
                                                coordinator.cancel();
                                                break 'consume;
                                            }
                                            Err(payload) => std::panic::resume_unwind(payload),
                                        }
                                        next += 1;
                                        start += len;
                                    }
                                }
                                Published::Panicked(payload) => {
                                    panic_payload = Some(payload);
                                    coordinator.cancel();
                                    break 'consume;
                                }
                            }
                            if start >= inputs.len() {
                                break 'consume;
                            }
                        }
                    }
                }));
                if let Err(payload) = consumed {
                    panic_payload = Some(payload);
                    coordinator.cancel();
                }
            }
        });
        // The scope has joined every worker.
        {
            if panic_payload.is_none() {
                panic_payload = published.take_panic(local_published);
            }
            debug_assert_eq!(coordinator.inflight_rows.load(SeqCst), 0);
            debug_assert!(all_slots.iter().flatten().all(|mutex| {
                let slot = lock(mutex);
                matches!(slot.state, SlotState::Free) && slot.results.iter().all(Option::is_none)
            }));
        }
        if let Some(payload) = panic_payload {
            std::panic::resume_unwind(payload);
        }
        if let Some(error) = consumer_error {
            return Err(StreamConsumerError::Consumer(error));
        }
        match stream_error {
            Some(error) => Err(StreamConsumerError::Stream(error)),
            None => Ok(()),
        }
    }
}

pub(crate) enum StreamConsumerError<E> {
    Consumer(E),
    Stream(NativeStreamError),
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_767_225_600_000_000;

    /// `PANIC_DECODE_*` are process-wide, so tests that arm them take turns.
    static DECODE_PANIC: Mutex<()> = Mutex::new(());

    fn inputs() -> Vec<String> {
        [
            "1M8GDM9AXKP042788",
            "1HGCM82633A004352",
            "5YJ3E1EA7KF317000",
            "JH4KA8260MC000000",
            "WP0ZZZ99ZTS392124",
            "INVALID",
            "1FTFW1ET1EFA00001",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    }

    fn recycling_config() -> NativeStreamConfig {
        NativeStreamConfig {
            workers: 2,
            batch_size: 2,
            slots_per_worker: 1,
            max_inflight_rows: 2,
        }
    }

    #[test]
    fn repeated_streams_recycle_slots_and_preserve_full_order() {
        if crate::Db::try_embedded().is_none() {
            eprintln!("skip: artifact not built");
            return;
        }
        let inputs = inputs();
        let expected = crate::decode_batch_at(&inputs, None, NOW);
        for _ in 0..3 {
            let mut actual = Vec::new();
            decode_native_stream_at(&inputs, None, NOW, recycling_config(), |batch| {
                assert_eq!(batch.start_index(), actual.len());
                actual.extend(batch.iter().cloned());
            })
            .unwrap();
            assert_eq!(actual, expected);
        }
    }

    #[test]
    fn recycled_slot_retains_header_and_element_buffers() {
        if crate::Db::try_embedded().is_none() {
            eprintln!("skip: artifact not built");
            return;
        }
        let inputs: Vec<_> = ["1HGCM82633A004352", "1HGCM82633A004352"]
            .into_iter()
            .map(str::to_owned)
            .collect();
        let config = NativeStreamConfig {
            workers: 1,
            batch_size: 1,
            slots_per_worker: 1,
            max_inflight_rows: 1,
        };
        let mut buffers = Vec::new();
        decode_native_stream_at(&inputs, Some(2004), NOW, config, |batch| {
            let result = batch.iter().next().unwrap();
            buffers.push((result.vin.as_ptr(), result.elements.as_ptr()));
        })
        .unwrap();
        assert_eq!(buffers[0], buffers[1]);
    }

    #[test]
    fn reuse_preserves_whitespace_unicode_and_low_volume_headers() {
        if crate::Db::try_embedded().is_none() {
            eprintln!("skip: artifact not built");
            return;
        }
        let inputs = [
            "  1hgcm82633a004352  ",
            "1F9TC25FTAB123456",
            "1HGCM8263Ł3A00435",
            "\u{00a0}AB\u{00a0}",
        ]
        .into_iter()
        .cycle()
        .take(12)
        .map(str::to_owned)
        .collect::<Vec<_>>();
        let expected = crate::decode_batch_at(&inputs, Some(&vec![Some(2004); inputs.len()]), NOW);
        let config = NativeStreamConfig {
            workers: 1,
            batch_size: 1,
            slots_per_worker: 1,
            max_inflight_rows: 1,
        };
        let mut actual = Vec::new();
        decode_native_stream_at(&inputs, Some(2004), NOW, config, |batch| {
            actual.extend(batch.iter().cloned());
        })
        .unwrap();
        assert_eq!(actual, expected);
    }

    #[test]
    fn empty_input_does_not_call_consumer() {
        if crate::Db::try_embedded().is_none() {
            eprintln!("skip: artifact not built");
            return;
        }
        let mut called = false;
        decode_native_stream_at(&[], None, NOW, recycling_config(), |_| called = true).unwrap();
        assert!(!called);
    }

    #[test]
    fn invalid_configs_are_rejected() {
        let base = recycling_config();
        for config in [
            NativeStreamConfig { workers: 0, ..base },
            NativeStreamConfig {
                batch_size: 0,
                ..base
            },
            NativeStreamConfig {
                slots_per_worker: 0,
                ..base
            },
            NativeStreamConfig {
                max_inflight_rows: 0,
                ..base
            },
            NativeStreamConfig {
                batch_size: 3,
                max_inflight_rows: 2,
                ..base
            },
            NativeStreamConfig {
                workers: usize::MAX,
                slots_per_worker: 2,
                ..base
            },
        ] {
            assert!(matches!(
                config.validate(),
                Err(NativeStreamError::InvalidConfig(_))
            ));
        }
    }

    #[test]
    fn consumer_panic_cancels_and_joins_workers() {
        if crate::Db::try_embedded().is_none() {
            eprintln!("skip: artifact not built");
            return;
        }
        let inputs = inputs();
        let panic = std::panic::catch_unwind(|| {
            decode_native_stream_at(&inputs, None, NOW, recycling_config(), |_| {
                panic!("consumer stopped")
            })
            .unwrap();
        });
        assert!(panic.is_err());

        let mut count = 0;
        decode_native_stream_at(&inputs, None, NOW, recycling_config(), |batch| {
            count += batch.len();
        })
        .unwrap();
        assert_eq!(count, inputs.len());
    }

    #[test]
    fn tight_row_cap_with_extra_physical_slots_does_not_stall() {
        if crate::Db::try_embedded().is_none() {
            eprintln!("skip: artifact not built");
            return;
        }
        let inputs: Vec<_> = inputs().into_iter().cycle().take(31).collect();
        let config = NativeStreamConfig {
            workers: 3,
            batch_size: 2,
            slots_per_worker: 3,
            max_inflight_rows: 2,
        };
        let mut indices = Vec::new();
        decode_native_stream_at(&inputs, None, NOW, config, |batch| {
            indices.extend(batch.start_index()..batch.start_index() + batch.len());
        })
        .unwrap();
        assert_eq!(indices, (0..inputs.len()).collect::<Vec<_>>());
    }

    #[test]
    fn consumer_panic_wakes_every_waiting_worker() {
        if crate::Db::try_embedded().is_none() {
            eprintln!("skip: artifact not built");
            return;
        }
        // The slow consumer lets the other workers fill every slot (a wide
        // cap) or block on the cap (one batch in flight) before it panics;
        // the stream must still wake and join them all.
        let inputs: Vec<_> = inputs().into_iter().cycle().take(31).collect();
        for max_inflight_rows in [2, 64] {
            let config = NativeStreamConfig {
                workers: 4,
                batch_size: 2,
                slots_per_worker: 2,
                max_inflight_rows,
            };
            let panic = std::panic::catch_unwind(|| {
                decode_native_stream_at(&inputs, None, NOW, config, |batch| {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    if batch.batch_index() == 1 {
                        panic!("consumer stopped");
                    }
                })
                .unwrap();
            });
            assert!(panic.is_err());
        }
    }

    #[test]
    fn unexpected_worker_panic_is_cancelled_joined_and_propagated() {
        if crate::Db::try_embedded().is_none() {
            eprintln!("skip: artifact not built");
            return;
        }
        let inputs: Vec<_> = inputs().into_iter().cycle().take(31).collect();
        PANIC_WORKER_INPUT.store(
            inputs.as_ptr() as usize,
            std::sync::atomic::Ordering::SeqCst,
        );
        PANIC_WORKER_BATCH.store(3, std::sync::atomic::Ordering::SeqCst);
        let panic = std::panic::catch_unwind(|| {
            decode_native_stream_at(&inputs, None, NOW, recycling_config(), |_| {}).unwrap();
        });
        PANIC_WORKER_BATCH.store(usize::MAX, std::sync::atomic::Ordering::SeqCst);
        PANIC_WORKER_INPUT.store(usize::MAX, std::sync::atomic::Ordering::SeqCst);
        assert!(panic.is_err());

        let mut count = 0;
        Db::embedded()
            .decode_native_stream_at(&inputs, None, NOW, recycling_config(), |batch| {
                count += batch.len();
            })
            .unwrap();
        assert_eq!(count, inputs.len());
    }

    #[test]
    fn decode_panic_is_reported_even_when_a_cancelled_peer_cleared_its_published_slot() {
        if crate::Db::try_embedded().is_none() {
            eprintln!("skip: artifact not built");
            return;
        }
        // The slow first callback lets a peer publish batch 1 while batch 2's
        // decode panics; the peer then clears batch 1 on cancellation, and the
        // consumer used to report that cleared slot instead of the real panic.
        let _turn = lock(&DECODE_PANIC);
        let inputs: Vec<_> = inputs().into_iter().cycle().take(31).collect();
        let config = NativeStreamConfig {
            workers: 2,
            batch_size: 2,
            slots_per_worker: 2,
            max_inflight_rows: 64,
        };
        PANIC_DECODE_INPUT.store(
            inputs.as_ptr() as usize,
            std::sync::atomic::Ordering::SeqCst,
        );
        // The interleaving is timing-dependent, so give it many chances.
        for _ in 0..25 {
            PANIC_DECODE_BATCH.store(2, std::sync::atomic::Ordering::SeqCst);
            let panic = std::panic::catch_unwind(|| {
                decode_native_stream_at(&inputs, None, NOW, config, |batch| {
                    if batch.batch_index == 0 {
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                })
                .unwrap();
            });
            let payload = panic.expect_err("the injected decode panic propagates");
            let message = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str));
            assert_eq!(message, Some("injected partial native decode panic"));
        }
        PANIC_DECODE_BATCH.store(usize::MAX, std::sync::atomic::Ordering::SeqCst);
        PANIC_DECODE_INPUT.store(usize::MAX, std::sync::atomic::Ordering::SeqCst);
    }

    /// Stream the inputs in reverse order with a converter that joins each
    /// batch's VINs; returns each batch's input indices, text and years.
    fn converted(
        inputs: &[String],
        years: &[Option<i32>],
        convert_panics_at: Option<usize>,
    ) -> Vec<(Vec<usize>, String, Vec<Option<i32>>)> {
        let order: Vec<u32> = (0..inputs.len() as u32).rev().collect();
        let mut seen = Vec::new();
        Db::embedded()
            .stream_at(
                inputs,
                Some(&order),
                Years::Each(years),
                NOW,
                recycling_config(),
                16,
                |batch| {
                    if convert_panics_at == Some(batch.batch_index()) {
                        panic!("injected converter panic");
                    }
                    batch
                        .iter()
                        .map(|r| r.vin.as_str())
                        .collect::<Vec<_>>()
                        .join(",")
                },
                |batch, text| {
                    let years = batch.iter().map(|r| r.model_year).collect();
                    seen.push((batch.input_indices().collect(), text, years));
                },
            )
            .unwrap();
        seen
    }

    #[test]
    fn converter_output_and_per_row_years_follow_the_stream_order() {
        if crate::Db::try_embedded().is_none() {
            eprintln!("skip: artifact not built");
            return;
        }
        let inputs: Vec<_> = inputs().into_iter().cycle().take(31).collect();
        let years: Vec<_> = (0..inputs.len())
            .map(|row| (row % 2 == 0).then_some(2004))
            .collect();
        let expected = crate::decode_batch_at(&inputs, Some(&years), NOW);
        let seen = converted(&inputs, &years, None);
        let mut visited = Vec::new();
        for (indices, text, model_years) in seen {
            let rows: Vec<_> = indices.iter().map(|&index| &expected[index]).collect();
            let vins: Vec<_> = rows.iter().map(|r| r.vin.as_str()).collect();
            assert_eq!(text, vins.join(","));
            let decoded: Vec<_> = rows.iter().map(|r| r.model_year).collect();
            assert_eq!(model_years, decoded);
            visited.extend(indices);
        }
        assert_eq!(visited, (0..inputs.len()).rev().collect::<Vec<_>>());
    }

    #[test]
    fn converter_panic_is_cancelled_joined_and_propagated() {
        if crate::Db::try_embedded().is_none() {
            eprintln!("skip: artifact not built");
            return;
        }
        let inputs: Vec<_> = inputs().into_iter().cycle().take(31).collect();
        // Batches of 2 grow to at most 3 rows, so 31 rows make at least 11.
        for batch in [0, 3, 10] {
            let panic = std::panic::catch_unwind(|| converted(&inputs, &[], Some(batch)));
            let payload = panic.expect_err("the converter panic propagates");
            assert_eq!(
                payload.downcast_ref::<&str>(),
                Some(&"injected converter panic")
            );
        }
        let rows: usize = converted(&inputs, &[], None)
            .iter()
            .map(|(indices, ..)| indices.len())
            .sum();
        assert_eq!(rows, inputs.len());
    }

    #[test]
    fn partial_decode_panic_clears_slot_and_releases_credit() {
        let _turn = lock(&DECODE_PANIC);
        let inputs: Vec<_> = inputs().into_iter().cycle().take(31).collect();
        PANIC_DECODE_INPUT.store(
            inputs.as_ptr() as usize,
            std::sync::atomic::Ordering::SeqCst,
        );
        PANIC_DECODE_BATCH.store(2, std::sync::atomic::Ordering::SeqCst);
        let panic = std::panic::catch_unwind(|| {
            decode_native_stream_at(&inputs, None, NOW, recycling_config(), |_| {}).unwrap();
        });
        PANIC_DECODE_BATCH.store(usize::MAX, std::sync::atomic::Ordering::SeqCst);
        PANIC_DECODE_INPUT.store(usize::MAX, std::sync::atomic::Ordering::SeqCst);
        assert!(panic.is_err());
    }

    /// `hits` repeats of one clean VIN, `misses` distinct invalid inputs
    /// (never stored, so never hit), then `hits` repeats again.
    fn hit_miss_hit(hits: usize, misses: usize) -> Vec<String> {
        let hit = || std::iter::repeat_n("1HGCM82633A004352".to_owned(), hits);
        hit()
            .chain((0..misses).map(|row| format!("MISS{row}")))
            .chain(hit())
            .collect()
    }

    /// Each batch's `(start_index, len)`, after checking every result
    /// against an uncached decode.
    fn batch_spans(inputs: &[String], config: NativeStreamConfig) -> Vec<(usize, usize)> {
        let expected = crate::decode_batch_at(inputs, None, NOW);
        let mut spans = Vec::new();
        let mut actual = Vec::new();
        decode_native_stream_at(inputs, None, NOW, config, |batch| {
            assert_eq!(batch.batch_index(), spans.len());
            assert_eq!(batch.start_index(), actual.len());
            spans.push((batch.start_index(), batch.len()));
            actual.extend(batch.iter().cloned());
        })
        .unwrap();
        assert_eq!(actual, expected);
        spans
    }

    #[test]
    fn batch_lengths_grow_on_hits_and_fall_back_on_misses() {
        if crate::Db::try_embedded().is_none() {
            eprintln!("skip: artifact not built");
            return;
        }
        // One worker, so the lengths are exact: base 4, longest 4 + 8 / 1.
        let config = NativeStreamConfig {
            workers: 1,
            batch_size: 4,
            slots_per_worker: 2,
            max_inflight_rows: 8,
        };
        let lengths: Vec<_> = batch_spans(&hit_miss_hit(40, 40), config)
            .into_iter()
            .map(|(_, len)| len)
            .collect();
        let mut expected = vec![4, 8, 12, 12, 12];
        expected.extend([4; 8]);
        expected.extend([4, 8, 12, 12, 4]);
        assert_eq!(lengths, expected);
    }

    #[test]
    fn mixed_lengths_keep_input_order_across_workers() {
        if crate::Db::try_embedded().is_none() {
            eprintln!("skip: artifact not built");
            return;
        }
        let inputs: Vec<_> = (0..6).flat_map(|_| hit_miss_hit(60, 25)).collect();
        let config = NativeStreamConfig {
            workers: 4,
            batch_size: 4,
            slots_per_worker: 2,
            max_inflight_rows: 32,
        };
        for _ in 0..5 {
            let spans = batch_spans(&inputs, config);
            assert!(spans.iter().all(|&(_, len)| len <= 4 + 32 / 4));
            assert!(spans.iter().any(|&(_, len)| len > 4));
            assert!(spans.iter().any(|&(_, len)| len == 4));
        }
    }

    #[test]
    fn each_result_id_is_fresh_once_and_names_one_result_but_for_vin() {
        if crate::Db::try_embedded().is_none() {
            eprintln!("skip: artifact not built");
            return;
        }
        // Repeats hit in this batch, a later one and another worker's; the
        // misses and the year-less rows each get an id of their own.
        let inputs: Vec<_> = (0..4).flat_map(|_| hit_miss_hit(70, 9)).collect();
        let years: Vec<_> = (0..inputs.len())
            .map(|row| (row % 5 != 0).then_some(2003))
            .collect();
        let config = NativeStreamConfig {
            workers: 4,
            batch_size: 4,
            slots_per_worker: 2,
            max_inflight_rows: 32,
        };
        let mut rows = Vec::new();
        Db::embedded()
            .stream_at(
                &inputs,
                None,
                Years::Each(&years),
                NOW,
                config,
                16,
                |_| {},
                |batch, ()| {
                    assert_eq!(batch.result_ids().len(), batch.len());
                    assert_eq!(batch.fresh().len(), batch.len());
                    let ids = batch.result_ids().iter().zip(batch.fresh());
                    for ((index, result), (&id, &fresh)) in
                        batch.input_indices().zip(batch.iter()).zip(ids)
                    {
                        rows.push((id, fresh, index, result.clone()));
                    }
                },
            )
            .unwrap();
        assert_eq!(rows.len(), inputs.len());
        let mut named = std::collections::HashMap::new();
        for (id, fresh, ..) in &rows {
            *named.entry(*id).or_insert(0) += usize::from(*fresh);
        }
        assert!(named.values().all(|&fresh| fresh == 1), "{named:?}");
        assert!(named.len() < inputs.len() / 2, "repeats share ids");
        let first: std::collections::HashMap<_, _> = rows
            .iter()
            .filter(|row| row.1)
            .map(|(id, _, _, result)| (*id, result))
            .collect();
        for (id, _, index, result) in &rows {
            let expected = DecodeResult {
                vin: result.vin.clone(),
                ..first[id].clone()
            };
            assert_eq!(result, &expected, "row {index}");
        }
    }

    #[test]
    fn inputs_that_miss_never_lengthen_a_batch() {
        if crate::Db::try_embedded().is_none() {
            eprintln!("skip: artifact not built");
            return;
        }
        let inputs: Vec<_> = (0..203).map(|row| format!("MISS{row}")).collect();
        let config = NativeStreamConfig {
            workers: 3,
            batch_size: 4,
            slots_per_worker: 3,
            max_inflight_rows: 8,
        };
        let spans = batch_spans(&inputs, config);
        let (last, rest) = spans.split_last().unwrap();
        assert!(rest.iter().all(|&(_, len)| len == 4));
        assert_eq!(last.1, 203 % 4);
    }

    #[test]
    fn long_claims_reserve_the_base_and_settle_their_misses() {
        let coordinator = Arc::new(Coordinator {
            next: Mutex::new((0, 0)),
            inflight_rows: AtomicUsize::new(0),
            max_inflight_rows: 8,
            row_waiters: AtomicUsize::new(0),
            cancelled: AtomicBool::new(false),
            wakes: vec![Wake::default()],
        });
        let inflight = || coordinator.inflight_rows.load(SeqCst);
        let Claim::Work {
            batch: 0,
            start: 0,
            end: 20,
            mut permit,
        } = coordinator.claim(100, 20, 4)
        else {
            panic!("a 20-row claim fits");
        };
        assert_eq!(inflight(), 4);
        // Every row missed: the batch holds them all, past the cap.
        permit.settle(20);
        assert_eq!(inflight(), 20);
        assert!(matches!(coordinator.claim(100, 20, 4), Claim::Blocked(4)));
        permit.settle(1);
        assert_eq!(inflight(), 1);
        let Claim::Work {
            batch: 1,
            start: 20,
            end: 22,
            permit: tail,
        } = coordinator.claim(22, 20, 4)
        else {
            panic!("the last rows fit");
        };
        assert_eq!(inflight(), 3);
        assert!(matches!(coordinator.claim(22, 4, 4), Claim::Finished));
        drop((permit, tail));
        assert_eq!(inflight(), 0);
    }

    #[test]
    fn panics_in_long_batches_are_cancelled_joined_and_propagated() {
        if crate::Db::try_embedded().is_none() {
            eprintln!("skip: artifact not built");
            return;
        }
        let _turn = lock(&DECODE_PANIC);
        let inputs = hit_miss_hit(400, 0);
        let config = NativeStreamConfig {
            workers: 3,
            batch_size: 2,
            slots_per_worker: 2,
            max_inflight_rows: 12,
        };
        // The consumer stops at its first long batch.
        let panic = std::panic::catch_unwind(|| {
            decode_native_stream_at(&inputs, None, NOW, config, |batch| {
                assert!(batch.len() <= 2, "long batch");
            })
            .unwrap();
        });
        let payload = panic.expect_err("the consumer panic propagates");
        assert_eq!(payload.downcast_ref::<&str>(), Some(&"long batch"));
        // A decode panics partway through a later, long batch.
        PANIC_DECODE_INPUT.store(inputs.as_ptr() as usize, SeqCst);
        for batch in [20, 60] {
            PANIC_DECODE_BATCH.store(batch, SeqCst);
            let panic = std::panic::catch_unwind(|| {
                decode_native_stream_at(&inputs, None, NOW, config, |_| {}).unwrap();
            });
            let payload = panic.expect_err("the decode panic propagates");
            assert_eq!(
                payload.downcast_ref::<&str>(),
                Some(&"injected partial native decode panic")
            );
        }
        PANIC_DECODE_BATCH.store(usize::MAX, SeqCst);
        PANIC_DECODE_INPUT.store(usize::MAX, SeqCst);
        assert!(batch_spans(&inputs, config).iter().any(|&(_, len)| len > 2));
    }

    #[test]
    fn starting_stream_from_decoder_pool_returns_error_instead_of_deadlocking() {
        if crate::Db::try_embedded().is_none() {
            eprintln!("skip: artifact not built");
            return;
        }
        let inputs = inputs();
        let err = crate::batch_pool()
            .install(|| decode_native_stream_at(&inputs, None, NOW, recycling_config(), |_| {}))
            .unwrap_err();
        assert!(matches!(err, NativeStreamError::InvalidConfig(_)), "{err}");
    }

    #[test]
    fn wake_token_and_concurrent_wake_wait_never_lose_a_wakeup() {
        let wake = Wake::default();
        // Wake before wait leaves a token consumed without parking.
        wake.wake();
        assert_eq!(wake.state.load(SeqCst), WAKE_NOTIFIED);
        wake.wake();
        assert_eq!(wake.state.load(SeqCst), WAKE_NOTIFIED);
        wake.wait();
        assert_eq!(wake.state.load(SeqCst), WAKE_EMPTY);

        // Concurrent wake/wait stress with a separate SeqCst signal flag.
        let wake = Arc::new(Wake::default());
        let signal = Arc::new(AtomicUsize::new(0));
        let iterations = 10_000;
        let producer = {
            let wake = Arc::clone(&wake);
            let signal = Arc::clone(&signal);
            std::thread::spawn(move || {
                for step in 1..=iterations {
                    signal.store(step, SeqCst);
                    wake.wake();
                    while signal.load(SeqCst) == step {
                        std::hint::spin_loop();
                    }
                }
            })
        };
        let mut seen = 0;
        while seen < iterations {
            let next = signal.load(SeqCst);
            if next == 0 {
                wake.wait();
                continue;
            }
            assert_eq!(next, seen + 1);
            seen = next;
            // Clear only after observing so producer can advance.
            signal.store(0, SeqCst);
        }
        producer.join().unwrap();
    }

    #[test]
    fn publish_queue_batches_closes_and_preserves_panic_payload() {
        let queue = PublishQueue::new(2, 4);
        let tx0 = PublishSender(&queue);
        let tx1 = PublishSender(&queue);
        tx0.send(Published::Ready {
            batch: 0,
            owner: 0,
            slot: 0,
        });
        tx1.send(Published::Ready {
            batch: 1,
            owner: 1,
            slot: 0,
        });
        let mut local = VecDeque::with_capacity(4);
        assert!(queue.recv_batch(&mut local));
        assert_eq!(local.len(), 2);
        local.clear();

        // Panic waiting in local buffer is found before checking shared queue.
        local.push_back(Published::Panicked(Box::new("local panic")));
        tx0.send(Published::Panicked(Box::new("shared panic")));
        let payload = queue.take_panic(local).expect("finds panic");
        assert_eq!(payload.downcast_ref::<&str>(), Some(&"local panic"));

        // Panic still in shared queue is found when local buffer has none.
        let payload = queue.take_panic(VecDeque::new()).expect("finds panic");
        assert_eq!(payload.downcast_ref::<&str>(), Some(&"shared panic"));

        // Closing all senders wakes a blocked consumer with false.
        let queue = Arc::new(PublishQueue::new(1, 2));
        let closer = {
            let queue = Arc::clone(&queue);
            std::thread::spawn(move || {
                let _tx = PublishSender(&queue);
                std::thread::sleep(std::time::Duration::from_millis(5));
            })
        };
        let mut out = VecDeque::new();
        assert!(!queue.recv_batch(&mut out));
        closer.join().unwrap();
    }

    #[test]
    fn recycle_skips_unmarked_slots_and_handles_overflow_slots() {
        let coordinator = Arc::new(Coordinator {
            next: Mutex::new((0, 0)),
            inflight_rows: AtomicUsize::new(0),
            max_inflight_rows: 100,
            row_waiters: AtomicUsize::new(0),
            cancelled: AtomicBool::new(false),
            wakes: vec![Wake::default()],
        });
        let slots: Vec<Mutex<Slot<'static, ()>>> =
            (0..66).map(|_| Mutex::new(Slot::new(1))).collect();
        let wake = &coordinator.wakes[0];
        let mut free = Vec::new();

        // Unmarked slots are not locked when recycle_mask is zero.
        let held = lock(&slots[0]);
        recycle(&slots, wake, &mut free, false, false, 1);
        assert!(free.is_empty());

        // Marking slot 1 and overflow slot 65 recycles only those two without
        // touching the held lock on slot 0.
        coordinator.inflight_rows.store(2, SeqCst);
        slots[1].lock().unwrap().state = SlotState::Recycle {
            len: 0,
            permit: Permit {
                coordinator: Arc::clone(&coordinator),
                rows: 1,
            },
        };
        slots[65].lock().unwrap().state = SlotState::Recycle {
            len: 0,
            permit: Permit {
                coordinator: Arc::clone(&coordinator),
                rows: 1,
            },
        };
        wake.mark_recycle(1);
        wake.mark_recycle(65);
        recycle(&slots, wake, &mut free, false, false, 1);
        drop(held);
        assert_eq!(free, vec![1, 65]);
        assert_eq!(coordinator.inflight_rows.load(SeqCst), 0);

        // Cancelled recycle still sweeps unmarked Published slots.
        coordinator.inflight_rows.store(1, SeqCst);
        slots[3].lock().unwrap().state = SlotState::Published {
            len: 0,
            permit: Permit {
                coordinator: Arc::clone(&coordinator),
                rows: 1,
            },
        };
        recycle(&slots, wake, &mut free, true, false, 1);
        assert_eq!(free, vec![1, 65, 3]);
        assert_eq!(coordinator.inflight_rows.load(SeqCst), 0);
    }
}
