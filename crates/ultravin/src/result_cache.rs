//! Reuse full results across VINs that differ only by serial.
//!
//! Real fleets repeat: most VINs in a registration file share everything but
//! the serial with an earlier one, and for a clean VIN the serial changes
//! nothing in the decoded result except the echoed `vin`. A stream keeps one
//! direct-mapped [`Table`] of clean results that all its workers read and
//! write, and a worker hands a result out instead of decoding again.
//!
//! The key is everything a clean result can depend on besides the `vin` echo:
//!
//! - the sanitized VIN with position 9 masked: a served VIN must carry a valid
//!   check digit, and nothing else reads position 9 (the descriptor masks it;
//!   `var_keys`, the correction scan and E6 skip it);
//! - positions 12-17 with each digit collapsed to `#`, except where the WMI
//!   reads them: positions 12-14 of a `9` WMI (they extend it, so they reach
//!   `wmi`, the descriptor and every WMI lookup), and any position up to
//!   [`Db::wmi_key_depth`], the deepest position a key of the WMI constrains.
//!   Past that depth no pattern match, formula value or correction charset
//!   can see the character; only its class matters (the invalid-character
//!   scan and the check digit), and letters stay verbatim;
//! - the caller's model year.
//!
//! A result also reads the database and the clock (the current year and
//! publication dates). Neither is in the key: a table lives for one stream,
//! which has one of each.
//!
//! Only VINs of 17 valid characters with a valid check digit that are not
//! check-digit exceptions are looked up or stored, and only results whose
//! codes are exactly `[0]` are stored. The check digit is computed without the
//! car flag, which differs only for a letter at position 13: a car WMI makes
//! that letter invalid (code 400), so no such result is ever stored to hit.
//!
//! An entry never changes once published. Each slot is an [`AtomicPtr`]
//! managed by a 3-epoch EBR scheme: a probe pins its worker's epoch slot and
//! reads the pointer with `Acquire`, and a store swaps in a fresh `Arc<Entry>`
//! and pushes the displaced pointer into the worker's retirement batch (64
//! entries per reclaim pass) rather than synchronously walking every thread's
//! debt list. Two workers missing the same key both decode and both store, and
//! the last one wins.
//!
//! A store shares the decoded row's element list with the entry instead of
//! copying it, and a hit hands the row that list ([`Elements`] is either an
//! owned or a shared list). A row already sharing the entry's list holds its
//! whole result, so a hit on it writes only `vin`. A list lives as long as any
//! row or entry holding it, past its entry's eviction and past the stream.
//!
//! Every row a worker decodes gets an id, and a stored entry keeps the id of
//! the row it came from, so a hit names the result it shares: rows with one
//! id hold equal results apart from `vin`. Ids are unique in the process.
//! Workers take them in blocks from one counter, so they are not dense.

use std::cell::UnsafeCell;
use std::ptr::NonNull;
use std::sync::atomic::{
    fence, AtomicBool, AtomicPtr, AtomicU64,
    Ordering::{AcqRel, Acquire, Relaxed, Release, SeqCst},
};
use std::sync::Arc;

use crate::{Db, DecodeResult, DecodedElement, Elements};

/// Entries of a stream's table when `ULTRAVIN_RESULT_CACHE` is unset.
pub(crate) const DEFAULT_ENTRIES: usize = 16_384;

/// Entries of one stream's table: `ULTRAVIN_RESULT_CACHE`, else the default.
pub(crate) fn configured_entries() -> usize {
    std::env::var("ULTRAVIN_RESULT_CACHE")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(DEFAULT_ENTRIES)
}

/// Entries of a table shared across many chunks: `ULTRAVIN_RESULT_CACHE` if
/// explicitly set, otherwise `DEFAULT_ENTRIES.min(cap)` so long-lived streams
/// keep cross-chunk locality without retaining hundreds of megabytes of stale
/// prefixes.
#[cfg(any(feature = "cli", feature = "parquet"))]
pub(crate) fn configured_entries_capped(cap: usize) -> usize {
    std::env::var("ULTRAVIN_RESULT_CACHE")
        .ok()
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or_else(|| DEFAULT_ENTRIES.min(cap))
}

/// Ids a worker takes from [`NEXT_ID`] at a time.
const ID_BLOCK: u64 = 4096;

static NEXT_ID: AtomicU64 = AtomicU64::new(0);
static NEXT_WORKER_ID: AtomicU64 = AtomicU64::new(1);

/// Reserve `count` consecutive unique result ids from the global counter.
#[cfg(feature = "parquet")]
pub(crate) fn alloc_id_block(count: u64) -> u64 {
    NEXT_ID.fetch_add(count, Relaxed)
}

static HITS: AtomicU64 = AtomicU64::new(0);
static PROBES: AtomicU64 = AtomicU64::new(0);
static UNCOPIED: AtomicU64 = AtomicU64::new(0);

/// Process-wide `(hits, probes, uncopied hits)` of finished stream workers,
/// for tuning; an uncopied hit found its row already sharing the entry's list.
#[doc(hidden)]
pub fn result_cache_counters() -> (u64, u64, u64) {
    (
        HITS.load(Relaxed),
        PROBES.load(Relaxed),
        UNCOPIED.load(Relaxed),
    )
}

/// VIN bytes 1-16, then byte 17 with the caller year above it.
#[derive(Debug, Clone, Copy, Eq, Default)]
pub(crate) struct Key([u64; 3]);

impl PartialEq for Key {
    #[inline(always)]
    fn eq(&self, other: &Self) -> bool {
        ((self.0[0] ^ other.0[0]) | (self.0[1] ^ other.0[1]) | (self.0[2] ^ other.0[2])) == 0
    }
}

impl std::hash::Hash for Key {
    #[inline(always)]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl Key {
    #[cfg(test)]
    fn new(vin: &[u8; 17], caller_year: Option<i32>) -> Self {
        let word = |at: usize| u64::from_le_bytes(vin[at..at + 8].try_into().expect("8 bytes"));
        let year = caller_year.map_or(0, |year| u64::from(year as u32) << 8 | 1 << 40);
        Self([word(0), word(8), u64::from(vin[16]) | year])
    }

    #[inline(always)]
    fn hash(self) -> usize {
        let [a, b, c] = self.0;
        let mut h =
            a.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ b.wrapping_mul(0xC2B2_AE3D_27D4_EB4F) ^ c;
        h ^= h >> 33;
        h = h.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
        h ^= h >> 33;
        h as usize
    }

    #[inline(always)]
    fn index(self, mask: usize) -> usize {
        self.hash() & mask
    }
}

/// A clean result, its `vin` left empty and its elements shared, the key it
/// answers and the id of the row it was decoded for.
pub(crate) struct Entry<'a> {
    key: Key,
    id: u64,
    result: DecodeResult<'a>,
}

/// Sentinel stored in [`ReaderSlot::epoch`] when a worker is not reading a slot.
const INACTIVE: u64 = u64::MAX;
/// Retired entries buffered per worker before attempting epoch advancement.
const RETIRE_BATCH: usize = 64;

static NEXT_TABLE_ID: AtomicU64 = AtomicU64::new(1);

#[repr(align(64))]
struct AlignedAtomicU64(AtomicU64);

/// `'static` per-reader state shared via `Arc` between a table's [`EpochNode`]
/// and the owning [`Worker`] so `Worker::drop` never touches a freed [`Table`].
#[repr(align(64))]
struct ReaderSlot {
    epoch: AtomicU64,
    in_use: AtomicBool,
}

impl ReaderSlot {
    fn new(in_use: bool) -> Self {
        Self {
            epoch: AtomicU64::new(INACTIVE),
            in_use: AtomicBool::new(in_use),
        }
    }

    #[inline(always)]
    fn unpin(&self) {
        self.epoch.store(INACTIVE, Release);
    }
}

/// Append-only node in a table's reader list; freed only in `EbrTable::drop`.
struct EpochNode<E> {
    header: Arc<ReaderSlot>,
    /// Mutated exclusively by the single worker that holds `header.in_use`, or
    /// by `EbrTable::drop(&mut self)`.
    retired: UnsafeCell<Vec<(u64, *mut E)>>,
    next: AtomicPtr<EpochNode<E>>,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<Entry<'_>>();
    assert_send_sync::<FlatJsonEntry>();
};

/// One stream's entries, shared by its workers via 3-epoch EBR; disabled at
/// capacity 0. It holds for one database and one clock, so it must not outlive
/// the stream.
pub(crate) struct EbrTable<E: Send + Sync> {
    /// Monotonic id avoiding pointer-reuse ABA in worker `sync_table`.
    table_id: u64,
    /// Power-of-two direct-mapped slots of `Arc::into_raw(E)` pointers;
    /// `None` when disabled.
    slots: Option<Box<[AtomicPtr<E>]>>,
    /// Monotonic global epoch counter, cache-line isolated from slots.
    global_epoch: AlignedAtomicU64,
    /// Append-only linked list of reader nodes, freed only in `EbrTable::drop`.
    readers: AtomicPtr<EpochNode<E>>,
    /// First worker id to probe this table (`0` before any probe).
    first_worker: AtomicU64,
    /// Set once a second distinct worker touches this table; single-worker
    /// tables never pay to clone private L1 copies.
    multi_worker: AtomicBool,
}

/// One stream's decoded results, shared by its workers.
pub(crate) type Table<'a> = EbrTable<Entry<'a>>;

/// One stream's pre-encoded flat JSON tails, shared by its workers.
pub(crate) type FlatJsonTable = EbrTable<FlatJsonEntry>;

// SAFETY: `slots` stores `Arc::into_raw` pointers to immutable `E: Send + Sync`
// values, reclaimed only after at least two full epochs have passed since
// unlinking. `EpochNode::retired` is accessed exclusively by the unique worker
// holding `header.in_use`, or by `EbrTable::drop(&mut self)`.
unsafe impl<E: Send + Sync> Send for EbrTable<E> {}
unsafe impl<E: Send + Sync> Sync for EbrTable<E> {}

impl<E: Send + Sync> EbrTable<E> {
    /// `entries` rounds up to a power of two; capacity `0` disables caching.
    pub(crate) fn new(entries: usize) -> Self {
        let slots = (entries != 0).then(|| {
            let capacity = entries.next_power_of_two();
            (0..capacity)
                .map(|_| AtomicPtr::new(std::ptr::null_mut()))
                .collect::<Vec<_>>()
                .into_boxed_slice()
        });
        Self {
            table_id: NEXT_TABLE_ID.fetch_add(1, Relaxed),
            slots,
            global_epoch: AlignedAtomicU64(AtomicU64::new(0)),
            readers: AtomicPtr::new(std::ptr::null_mut()),
            first_worker: AtomicU64::new(0),
            multi_worker: AtomicBool::new(false),
        }
    }

    fn register_worker(&self, worker_id: u64) {
        if let Err(first) = self
            .first_worker
            .compare_exchange(0, worker_id, Relaxed, Relaxed)
        {
            if first != worker_id {
                self.multi_worker.store(true, Relaxed);
            }
        }
    }

    #[inline]
    fn is_multi_worker(&self) -> bool {
        self.multi_worker.load(Relaxed)
    }

    /// Acquire an idle reader node (recycling across chunks) or append a new one.
    fn acquire_reader(&self) -> (Arc<ReaderSlot>, NonNull<EpochNode<E>>) {
        let mut cur = self.readers.load(Acquire);
        while let Some(node_ptr) = NonNull::new(cur) {
            // SAFETY: nodes in `self.readers` are never freed until `EbrTable::drop(&mut self)`.
            let node = unsafe { node_ptr.as_ref() };
            if node
                .header
                .in_use
                .compare_exchange(false, true, Acquire, Relaxed)
                .is_ok()
            {
                debug_assert_eq!(node.header.epoch.load(Relaxed), INACTIVE);
                return (Arc::clone(&node.header), node_ptr);
            }
            cur = node.next.load(Relaxed);
        }
        let header = Arc::new(ReaderSlot::new(true));
        let node = NonNull::from(Box::leak(Box::new(EpochNode {
            header: Arc::clone(&header),
            retired: UnsafeCell::new(Vec::new()),
            next: AtomicPtr::new(std::ptr::null_mut()),
        })));
        let mut head = self.readers.load(Relaxed);
        loop {
            // SAFETY: `node` is exclusively owned until the CAS publishes it.
            unsafe {
                node.as_ref().next.store(head, Relaxed);
            }
            match self
                .readers
                .compare_exchange_weak(head, node.as_ptr(), Release, Relaxed)
            {
                Ok(_) => return (header, node),
                Err(actual) => head = actual,
            }
        }
    }

    /// Pin `reader` at the current global epoch, looping if the epoch advances
    /// concurrently so `global_epoch == g` holds at the `SeqCst` fence.
    #[inline(always)]
    fn pin(&self, reader: &ReaderSlot) {
        loop {
            let g = self.global_epoch.0.load(Relaxed);
            reader.epoch.store(g, Release);
            fence(SeqCst);
            if self.global_epoch.0.load(Relaxed) == g {
                return;
            }
        }
    }

    #[inline(always)]
    fn unpin(reader: &ReaderSlot) {
        reader.unpin();
    }

    /// Attempt to advance `global_epoch` once; returns `true` if zero active
    /// readers were observed.
    fn try_advance_once(&self) -> bool {
        let g = self.global_epoch.0.load(Relaxed);
        fence(SeqCst);
        let mut active = 0usize;
        let mut cur = self.readers.load(Acquire);
        while !cur.is_null() {
            // SAFETY: nodes remain allocated until `EbrTable::drop(&mut self)`.
            let node = unsafe { &*cur };
            let epoch = node.header.epoch.load(Acquire);
            if epoch != INACTIVE {
                active += 1;
                if epoch < g {
                    return false;
                }
            }
            cur = node.next.load(Relaxed);
        }
        let _ = self
            .global_epoch
            .0
            .compare_exchange(g, g + 1, Release, Relaxed);
        active == 0
    }

    /// Advance epochs (twice when uncontended so batches drain immediately) and
    /// drop every retired entry older than two epochs.
    #[cold]
    #[inline(never)]
    fn try_reclaim(&self, retired: &mut Vec<(u64, *mut E)>) {
        if self.try_advance_once() {
            let _ = self.try_advance_once();
        }
        let g_now = self.global_epoch.0.load(Acquire);
        let mut i = 0;
        while i < retired.len() {
            if g_now.saturating_sub(retired[i].0) >= 2 {
                let (_, ptr) = retired.swap_remove(i);
                // SAFETY: `ptr` came from `Arc::into_raw` when swapped out of `slots`,
                // and at least two full epochs have elapsed since it was stamped.
                unsafe {
                    drop(Arc::from_raw(ptr));
                }
            } else {
                i += 1;
            }
        }
    }

    /// Retire a non-null pointer just swapped out of `slots`.
    ///
    /// # Safety
    /// `node` must belong to `self` and be exclusively owned by the calling
    /// worker via `header.in_use`. `old` must be a non-null pointer produced by
    /// `Arc::into_raw` and no longer reachable in `slots`.
    #[inline]
    unsafe fn retire(&self, node: NonNull<EpochNode<E>>, old: *mut E) {
        // Stamp after unlinking so no reader observing the new epoch and then
        // loading `old` can be reclaimed fewer than two full epochs later.
        fence(SeqCst);
        let g_r = self.global_epoch.0.load(Relaxed);
        let retired = unsafe { &mut *node.as_ref().retired.get() };
        retired.push((g_r, old));
        if retired.len() >= RETIRE_BATCH {
            self.try_reclaim(retired);
        }
    }
}

impl<E: Send + Sync> Drop for EbrTable<E> {
    fn drop(&mut self) {
        use rayon::prelude::*;
        if let Some(slots) = self.slots.take() {
            let ptrs: Vec<usize> = slots
                .into_vec()
                .into_iter()
                .filter_map(|slot| {
                    let ptr = slot.into_inner();
                    (!ptr.is_null()).then_some(ptr as usize)
                })
                .collect();
            if ptrs.len() >= 256
                && !std::thread::panicking()
                && crate::batch_pool().current_thread_index().is_none()
            {
                crate::install_batch_work(|| {
                    ptrs.into_par_iter().for_each(|addr| {
                        // SAFETY: `&mut self` guarantees exclusive access; each
                        // non-null slot holds one `Arc::into_raw` reference.
                        unsafe {
                            drop(Arc::from_raw(addr as *mut E));
                        }
                    });
                });
            } else {
                for addr in ptrs {
                    // SAFETY: same as above.
                    unsafe {
                        drop(Arc::from_raw(addr as *mut E));
                    }
                }
            }
        }
        let mut cur = *self.readers.get_mut();
        while !cur.is_null() {
            // SAFETY: `&mut self` guarantees no worker holds a reference to
            // `self.readers` or any `EpochNode<E>`. Each node came from `Box::into_raw`.
            let mut node = unsafe { Box::from_raw(cur) };
            cur = *node.next.get_mut();
            for (_, ptr) in node.retired.get_mut().drain(..) {
                // SAFETY: each retired pointer came from `Arc::into_raw` on eviction.
                unsafe {
                    drop(Arc::from_raw(ptr));
                }
            }
        }
    }
}

/// Shared hit guard that unpins the worker's reader slot on drop.
///
/// Stores the raw `Arc::into_raw` pointer directly so [`FlatHit::clone_arc`]
/// preserves original allocation provenance across `Arc::increment_strong_count`
/// and `Arc::from_raw`.
pub(crate) struct EpochHit<'t, E> {
    entry: *const E,
    reader: &'t ReaderSlot,
    _marker: std::marker::PhantomData<&'t E>,
}

impl<E> EpochHit<'_, E> {
    #[inline(always)]
    fn as_ref(&self) -> &E {
        // SAFETY: `self.entry` is non-null and cannot be reclaimed while
        // `self.reader` remains pinned (until `EpochHit::drop`).
        unsafe { &*self.entry }
    }
}

impl<E> Drop for EpochHit<'_, E> {
    #[inline(always)]
    fn drop(&mut self) {
        self.reader.unpin();
    }
}

/// Copy a short string (up to 16 bytes) into an existing buffer with inline
/// loads/stores when it already fits, avoiding `_platform_memmove`.
#[inline]
fn copy_short_str(dst: &mut String, src: &str) {
    let len = src.len();
    dst.clear();
    if len <= 16 && dst.capacity() >= len {
        // SAFETY: `src` and `dst` are disjoint (`&str` vs `&mut String`),
        // `len <= 16`, `dst.capacity() >= len`, and copying all bytes of a
        // valid `&str` preserves UTF-8 validity.
        unsafe {
            let bytes = dst.as_mut_vec();
            crate::simd::copy_short_nonoverlapping(src.as_ptr(), bytes.as_mut_ptr(), len);
            bytes.set_len(len);
        }
    } else {
        dst.push_str(src);
    }
}

/// A pre-encoded flat JSON tail for a clean VIN: everything starting right
/// after `{"vin":"<17-byte-vin>"` (with no trailing delimiter), plus its UTF-8
/// encoding width (`0` = ASCII, `1` = Latin-1, `2` = wider UTF-8).
pub(crate) struct FlatJsonEntry {
    key: Key,
    id: u64,
    utf8_kind: u8,
    tail: Box<[u8]>,
}

impl FlatJsonEntry {
    #[inline]
    pub(crate) fn tail(&self) -> &[u8] {
        &self.tail
    }
}

/// A probe's answer for [`FlatJsonTable`]: either a borrowed shared entry or a
/// worker-private L1 entry.
pub(crate) enum FlatHit<'w> {
    Shared(EpochHit<'w, FlatJsonEntry>),
    Local(&'w Arc<FlatJsonEntry>),
}

impl FlatHit<'_> {
    #[inline]
    fn entry(&self) -> &FlatJsonEntry {
        match self {
            Self::Shared(guard) => guard.as_ref(),
            Self::Local(entry) => entry.as_ref(),
        }
    }

    #[inline]
    pub(crate) fn id(&self) -> u64 {
        self.entry().id
    }

    #[inline]
    pub(crate) fn clone_arc(&self) -> Arc<FlatJsonEntry> {
        match self {
            Self::Local(entry) => Arc::clone(entry),
            Self::Shared(guard) => {
                // SAFETY: `guard.entry` came from `Arc::into_raw` in
                // `FlatJsonWorker::store()` and cannot be reclaimed while
                // `guard.reader` remains pinned (until `EpochHit::drop`).
                unsafe {
                    Arc::increment_strong_count(guard.entry);
                    Arc::from_raw(guard.entry)
                }
            }
        }
    }

    #[inline]
    pub(crate) fn tail(&self) -> &[u8] {
        &self.entry().tail
    }

    #[inline]
    pub(crate) fn utf8_kind(&self) -> u8 {
        self.entry().utf8_kind
    }
}

pub(crate) enum FlatProbe<'w> {
    Skip,
    Hit(FlatHit<'w>),
    Miss(usize, Key),
}

/// A probe's answer: either a borrowed shared entry or a worker-private L1 entry.
pub(crate) enum Hit<'w, 'a> {
    Shared(EpochHit<'w, Entry<'a>>),
    Local(&'w Entry<'a>),
}

impl<'a> Hit<'_, 'a> {
    #[inline]
    fn entry(&self) -> &Entry<'a> {
        match self {
            Self::Shared(guard) => guard.as_ref(),
            Self::Local(entry) => entry,
        }
    }

    /// The id of the row the entry was decoded for.
    #[inline]
    pub(crate) fn id(&self) -> u64 {
        self.entry().id
    }

    /// Write the entry's result into `out`, whose `vin` already holds the
    /// sanitized VIN, unless `out` already shares the entry's elements.
    /// Returns the elements `out` held before, if it did not.
    pub(crate) fn fill(&self, out: &mut DecodeResult<'a>) -> Option<Elements<'a>> {
        let stored = &self.entry().result;
        if out.elements.shares(&stored.elements) {
            return None;
        }
        copy_short_str(&mut out.wmi, &stored.wmi);
        copy_short_str(&mut out.descriptor, &stored.descriptor);
        out.model_year = stored.model_year;
        if stored.error_codes.as_slice() == [0] {
            if let Some(first) = out.error_codes.first_mut() {
                *first = 0;
                out.error_codes.truncate(1);
            } else {
                out.error_codes.push(0);
            }
        } else {
            out.error_codes.clone_from(&stored.error_codes);
        }
        out.check_digit_valid = stored.check_digit_valid;
        out.corrected_vin.clear();
        Some(std::mem::replace(
            &mut out.elements,
            stored.elements.clone(),
        ))
    }
}

pub(crate) enum Probe<'w, 'a> {
    /// Not eligible: decode normally and store nothing.
    Skip,
    Hit(Hit<'w, 'a>),
    Miss(usize, Key),
}

/// Answer for ID-only cache probes (compact output only reads `DecodeResult` on misses).
pub(crate) enum ProbeId {
    Skip,
    Hit(u64),
    Miss(usize, Key),
}

/// Slots in a worker's private compact `(Key, id)` L1 table for ID-only streams.
const LOCAL_ID_ENTRIES: usize = 512;

/// One cache-line-isolated seqlock slot storing a `(Key, id)` pair.
#[cfg(any(feature = "parquet", test))]
#[repr(align(64))]
struct IdSlot {
    seq: AtomicU64,
    w0: AtomicU64,
    w1: AtomicU64,
    w2: AtomicU64,
    id: AtomicU64,
}

#[cfg(any(feature = "parquet", test))]
impl IdSlot {
    const fn empty() -> Self {
        Self {
            seq: AtomicU64::new(0),
            w0: AtomicU64::new(0),
            w1: AtomicU64::new(0),
            w2: AtomicU64::new(0),
            id: AtomicU64::new(0),
        }
    }
}

/// Lock-free, zero-`unsafe` direct-mapped `(Key, id)` table backed by a per-slot
/// seqlock. Wait-free on reads (no `arc-swap` debt registration) and
/// non-blocking on writes (contended slots simply skip publishing).
#[cfg(any(feature = "parquet", test))]
pub(crate) struct IdTable {
    slots: Option<Box<[IdSlot]>>,
    mask: usize,
}

#[cfg(any(feature = "parquet", test))]
impl IdTable {
    /// `entries` rounds up to a power of two; capacity `0` disables caching.
    pub(crate) fn new(entries: usize) -> Self {
        if entries == 0 {
            return Self {
                slots: None,
                mask: 0,
            };
        }
        let capacity = entries.next_power_of_two();
        let slots = (0..capacity)
            .map(|_| IdSlot::empty())
            .collect::<Vec<_>>()
            .into_boxed_slice();
        Self {
            slots: Some(slots),
            mask: capacity - 1,
        }
    }

    /// Honor `ULTRAVIN_RESULT_CACHE` like [`configured_entries_capped`],
    /// otherwise default to `DEFAULT_ENTRIES.min(max)` rounded up to a power of
    /// two.
    #[cfg(feature = "parquet")]
    pub(crate) fn configured_entries_capped(max: usize) -> Self {
        Self::new(configured_entries_capped(max))
    }

    #[inline]
    #[cfg(feature = "parquet")]
    pub(crate) fn is_enabled(&self) -> bool {
        self.slots.is_some()
    }

    /// Wait-free seqlock lookup. Returns `None` if disabled, empty, contended,
    /// or occupied by a different key.
    #[cfg(test)]
    #[inline]
    pub(crate) fn probe(&self, key: Key) -> Option<u64> {
        self.probe_hashed(key, key.hash())
    }

    /// Wait-free seqlock lookup reusing a precomputed [`Key::hash`].
    #[inline]
    pub(crate) fn probe_hashed(&self, key: Key, hash: usize) -> Option<u64> {
        let slots = self.slots.as_deref()?;
        let slot = &slots[hash & self.mask];
        let seq1 = slot.seq.load(Acquire);
        if seq1 == 0 || (seq1 & 1) != 0 {
            return None;
        }
        let w0 = slot.w0.load(Relaxed);
        let w1 = slot.w1.load(Relaxed);
        let w2 = slot.w2.load(Relaxed);
        let id = slot.id.load(Relaxed);
        fence(Acquire);
        let seq2 = slot.seq.load(Relaxed);
        if seq1 == seq2 && Key([w0, w1, w2]) == key {
            Some(id)
        } else {
            None
        }
    }

    /// Non-blocking seqlock publish. Skips the store if disabled, already
    /// populated with `key`, or contended by another writer.
    #[cfg(test)]
    #[inline]
    pub(crate) fn store(&self, key: Key, id: u64) {
        let _ = self.store_if_new(key, id);
    }

    /// Like [`Self::store`], returning `true` if a new entry was published.
    #[inline]
    fn store_if_new(&self, key: Key, id: u64) -> bool {
        let Some(slots) = self.slots.as_deref() else {
            return false;
        };
        let slot = &slots[key.index(self.mask)];
        let s = slot.seq.load(Acquire);
        if (s & 1) != 0 {
            return false;
        }
        if s != 0 {
            let w0 = slot.w0.load(Relaxed);
            let w1 = slot.w1.load(Relaxed);
            let w2 = slot.w2.load(Relaxed);
            fence(Acquire);
            if slot.seq.load(Relaxed) == s && Key([w0, w1, w2]) == key {
                return false;
            }
        }
        if slot
            .seq
            .compare_exchange(s, s.wrapping_add(1), Acquire, Relaxed)
            .is_err()
        {
            return false;
        }
        fence(Release);
        slot.w0.store(key.0[0], Relaxed);
        slot.w1.store(key.0[1], Relaxed);
        slot.w2.store(key.0[2], Relaxed);
        slot.id.store(id, Relaxed);
        slot.seq.store(s.wrapping_add(2), Release);
        true
    }
}

/// WMI depths remembered per worker, so a probe rarely searches the database.
const DEPTH_MEMO: usize = 512;

/// Cache keys of sanitized VINs, with a memo of WMI collapse starts and a 1-slot
/// last-WMI fast path so sorted batches rarely probe the table or database.
#[derive(Default)]
pub(crate) struct Keys {
    /// `(packed WMI, meta)` for the most recently queried WMI.
    last_wmi: (u64, u8),
    /// `(packed WMI, meta)`, where `meta & 0x7F` is `first_collapsed` (`12..=18`,
    /// or `0` if absent from DB) and `meta & 0x80` marks whether the WMI's 3-byte
    /// prefix has any 17-byte check-digit exception row.
    depths: Option<Box<[(u64, u8); DEPTH_MEMO]>>,
}

impl Keys {
    const EXC_FLAG: u8 = 0x80;
    const DEPTH_MASK: u8 = 0x7F;

    /// Pack the 3-byte (or 6-byte for `9`-prefix WMIs) WMI directly into a `u64`
    /// without invoking `memcpy`.
    #[inline(always)]
    fn pack_wmi(b: &[u8; 17], nine: bool) -> u64 {
        let base = u64::from(b[0]) | (u64::from(b[1]) << 8) | (u64::from(b[2]) << 16);
        if nine {
            base | (u64::from(b[11]) << 24) | (u64::from(b[12]) << 32) | (u64::from(b[13]) << 40)
        } else {
            base
        }
    }

    #[cold]
    #[inline(never)]
    fn init_depths(
        depths: &mut Option<Box<[(u64, u8); DEPTH_MEMO]>>,
    ) -> &mut [(u64, u8); DEPTH_MEMO] {
        let boxed: Box<[(u64, u8); DEPTH_MEMO]> = vec![(0u64, 0u8); DEPTH_MEMO]
            .into_boxed_slice()
            .try_into()
            .expect("fixed DEPTH_MEMO size");
        depths.insert(boxed)
    }

    #[cold]
    #[inline(never)]
    fn wmi_key_meta_slow(&mut self, db: &Db, b: &[u8; 17], nine: bool, packed: u64) -> u8 {
        let depths = match &mut self.depths {
            Some(d) => d,
            None => Self::init_depths(&mut self.depths),
        };
        let slot_idx =
            (packed.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 55) as usize & (DEPTH_MEMO - 1);
        let slot = &mut depths[slot_idx];
        if slot.0 != packed {
            let mut wmi_buf = [0u8; 6];
            wmi_buf[..3].copy_from_slice(&b[..3]);
            let wmi_len = if nine {
                wmi_buf[3..].copy_from_slice(&b[11..14]);
                6
            } else {
                3
            };
            debug_assert!(wmi_buf[..wmi_len].is_ascii());
            // SAFETY: `wmi_key_meta_slow` is only called after `compute_key`
            // validated all 17 VIN bytes as ASCII.
            let wmi = unsafe { std::str::from_utf8_unchecked(&wmi_buf[..wmi_len]) };
            let meta = match db.wmi_key_depth(wmi) {
                Some(depth) if depth != 0 => {
                    let first_collapsed = if nine { 15u8 } else { 12u8 }.max(depth + 1);
                    debug_assert!(first_collapsed <= Self::DEPTH_MASK);
                    if db.wmi_has_vinexception_17([b[0], b[1], b[2]]) {
                        first_collapsed | Self::EXC_FLAG
                    } else {
                        first_collapsed
                    }
                }
                _ => 0,
            };
            *slot = (packed, meta);
        }
        let entry = *slot;
        self.last_wmi = entry;
        entry.1
    }

    /// Cached `(first_collapsed, has_vinexception_17)` for the VIN's WMI.
    #[inline(always)]
    fn wmi_key_meta(&mut self, db: &Db, b: &[u8; 17], nine: bool) -> Option<(usize, bool)> {
        let packed = Self::pack_wmi(b, nine);
        let meta = if self.last_wmi.0 == packed {
            self.last_wmi.1
        } else {
            self.wmi_key_meta_slow(db, b, nine, packed)
        };
        let first_collapsed = usize::from(meta & Self::DEPTH_MASK);
        (first_collapsed != 0).then_some((first_collapsed, (meta & Self::EXC_FLAG) != 0))
    }

    /// Branchless 8-byte SWAR digit masking directly into a cache [`Key`].
    #[inline(always)]
    fn mask_into_key_inner<const CHECK_B16: bool>(
        b: &[u8; 17],
        first_collapsed: usize,
        caller_year: Option<i32>,
    ) -> Key {
        let w0 = u64::from_le_bytes(b[0..8].try_into().expect("8 bytes"));
        let w1_raw =
            (u64::from_le_bytes(b[8..16].try_into().expect("8 bytes")) & !0xFF) | u64::from(b'*');
        const ONES: u64 = 0x0101_0101_0101_0101;
        const HIGH: u64 = 0x8080_8080_8080_8080;
        let lane_mask = if first_collapsed <= 16 {
            u64::MAX << ((first_collapsed - 9) * 8)
        } else {
            0
        };
        let is_digit_hi =
            w1_raw.wrapping_add(0x50 * ONES) & !w1_raw.wrapping_add(0x46 * ONES) & HIGH & lane_mask;
        let digit_mask = (is_digit_hi >> 7) * 0xFF;
        let w1 = (w1_raw & !digit_mask) | (digit_mask & (u64::from(b'#') * ONES));
        let collapse_16 = first_collapsed <= 17 && (!CHECK_B16 || b[16].is_ascii_digit());
        let b16 = if collapse_16 { b'#' } else { b[16] };
        let year = caller_year.map_or(0, |y| u64::from(y as u32) << 8 | 1 << 40);
        Key([w0, w1, u64::from(b16) | year])
    }

    #[cfg(test)]
    #[inline]
    fn mask_into_key(b: &[u8; 17], first_collapsed: usize, caller_year: Option<i32>) -> Key {
        Self::mask_into_key_inner::<true>(b, first_collapsed, caller_year)
    }

    #[inline]
    fn compute_key(&mut self, db: &Db, vin: &str, caller_year: Option<i32>) -> Option<(Key, bool)> {
        let b = <&[u8; 17]>::try_from(vin.as_bytes()).ok()?;
        let sum = crate::simd::vin_weighted_sum_17(b)?;
        let rem = (sum % 11) as u8;
        let expected = if rem == 10 { b'X' } else { b'0' + rem };
        if b[8] != expected {
            return None;
        }
        let nine = b[2] == b'9';
        if !nine && !b[13].is_ascii_digit() {
            return None;
        }
        let (first_collapsed, has_exc) = self.wmi_key_meta(db, b, nine)?;
        Some((
            Self::mask_into_key_inner::<false>(b, first_collapsed, caller_year),
            has_exc,
        ))
    }

    /// The key of a sanitized VIN, excluding VINs listed in `vinexception` (with
    /// `checkdigit = true`) and skipping the per-VIN hash lookup when the WMI's
    /// 3-byte prefix has no 17-byte exception rows.
    #[cfg(any(test, feature = "arrow"))]
    pub(crate) fn key_checked(
        &mut self,
        db: &Db,
        vin: &str,
        caller_year: Option<i32>,
    ) -> Option<Key> {
        let (key, has_exc) = self.compute_key(db, vin, caller_year)?;
        if has_exc && db.vinexception_checkdigit(vin) {
            return None;
        }
        Some(key)
    }
}

/// Slots in a worker's private L1 copy of hot cache entries. Keeping a private
/// `Arc<SharedElements>` per worker keeps `ldadd` refcount updates in L1
/// instead of bouncing shared cache lines across multiple workers.
const LOCAL_ENTRIES: usize = 2048;
/// Shared hits required on a worker before promoting a private copy (16th hit).
const PROMOTE_AFTER_HITS: u8 = 15;

/// One worker's side of the cache: admission, the WMI depth memo, a lazy
/// multi-worker private L1 table of hot entries, and counters.
pub(crate) struct Worker<'a> {
    keys: Keys,
    /// Hits and stores over roughly the last few thousand probes.
    recent_hits: u32,
    recent_stores: u32,
    seen: u64,
    /// The rest of this worker's block of ids.
    ids: std::ops::Range<u64>,
    hits: u64,
    probes: u64,
    pub(crate) uncopied: u64,
    /// Lazily assigned non-zero identity for `Table::register_worker`.
    worker_id: u64,
    /// Monotonic id of the [`Table`] that `seen_shared`, `local`, and
    /// `reader_node` belong to (`0` when detached).
    local_table_id: u64,
    /// `'static` reader slot for the active [`Table`], so `Worker::drop` never
    /// dereferences `reader_node`.
    reader_header: Option<Arc<ReaderSlot>>,
    /// Pointer into the active [`Table`]'s `readers` list; valid only while
    /// `local_table_id == table.table_id` and `&Table` is borrowed.
    reader_node: Option<NonNull<EpochNode<Entry<'a>>>>,
    /// Pointer identity of the [`IdTable`] that `last_id` and `local_ids` belong to.
    #[cfg(feature = "parquet")]
    local_table_ptr: usize,
    /// `(shared entry id, hit count)` per `local` slot; lazily allocated only
    /// when a table is shared by multiple workers.
    seen_shared: Vec<(u64, u8)>,
    /// Lazily allocated 2048-slot direct-mapped private cache.
    local: Vec<Option<Entry<'a>>>,
    /// 1-slot MRU `(key, id)` for consecutive identical vehicles in ID-only mode.
    last_id: (Key, u64),
    /// 1-slot MRU for the most recently stored entry, skipping EBR pinning on
    /// consecutive repeats of a freshly decoded vehicle.
    last_owned: Option<Arc<Entry<'a>>>,
    /// Lazily allocated 256-slot compact L1 `(key, id)` cache for ID-only mode.
    local_ids: Option<Box<[(Key, u64); LOCAL_ID_ENTRIES]>>,
}

// SAFETY: `reader_node` is only dereferenced while `local_table_id == table.table_id`
// under a live `&Table<'a>`, and exclusively by the unique `Worker` holding its
// `header.in_use` flag. `Worker::drop` only touches `reader_header`.
unsafe impl Send for Worker<'_> {}

impl Default for Worker<'_> {
    fn default() -> Self {
        Self {
            keys: Keys::default(),
            recent_hits: 0,
            recent_stores: 0,
            seen: 0,
            ids: std::ops::Range::default(),
            hits: 0,
            probes: 0,
            uncopied: 0,
            worker_id: 0,
            local_table_id: 0,
            reader_header: None,
            reader_node: None,
            #[cfg(feature = "parquet")]
            local_table_ptr: 0,
            seen_shared: Vec::new(),
            local: Vec::new(),
            last_id: (Key([0; 3]), 0),
            last_owned: None,
            local_ids: None,
        }
    }
}

impl Drop for Worker<'_> {
    fn drop(&mut self) {
        self.release_reader();
        if self.probes != 0 {
            HITS.fetch_add(self.hits, Relaxed);
            PROBES.fetch_add(self.probes, Relaxed);
            UNCOPIED.fetch_add(self.uncopied, Relaxed);
        }
    }
}

impl<'a> Worker<'a> {
    #[inline]
    fn release_reader(&mut self) {
        if let Some(header) = self.reader_header.take() {
            header.epoch.store(INACTIVE, Release);
            header.in_use.store(false, Release);
        }
        self.reader_node = None;
        self.local_table_id = 0;
    }

    #[inline(always)]
    fn sync_table(&mut self, table: &Table<'a>) -> NonNull<EpochNode<Entry<'a>>> {
        if self.local_table_id == table.table_id {
            if let Some(node) = self.reader_node {
                return node;
            }
        }
        self.sync_table_slow(table)
    }

    #[cold]
    #[inline(never)]
    fn sync_table_slow(&mut self, table: &Table<'a>) -> NonNull<EpochNode<Entry<'a>>> {
        self.release_reader();
        if self.worker_id == 0 {
            self.worker_id = NEXT_WORKER_ID.fetch_add(1, Relaxed);
        }
        table.register_worker(self.worker_id);
        let (header, node) = table.acquire_reader();
        self.reader_header = Some(header);
        self.reader_node = Some(node);
        self.local_table_id = table.table_id;
        #[cfg(feature = "parquet")]
        {
            self.local_table_ptr = 0;
        }
        if !self.seen_shared.is_empty() {
            self.seen_shared.fill((u64::MAX, 0));
        }
        if !self.local.is_empty() {
            self.local.iter_mut().for_each(|slot| *slot = None);
        }
        self.last_owned = None;
        self.last_id = (Key([0; 3]), 0);
        if let Some(local_ids) = self.local_ids.as_deref_mut() {
            local_ids.fill((Key([0; 3]), 0));
        }
        node
    }

    #[cold]
    #[inline(never)]
    fn promote_local(
        &mut self,
        local_slot: usize,
        pkey: Key,
        pid: u64,
        stored: &DecodeResult<'a>,
    ) -> &Entry<'a> {
        let promoted = DecodeResult {
            vin: String::new(),
            wmi: stored.wmi.clone(),
            descriptor: stored.descriptor.clone(),
            model_year: stored.model_year,
            error_codes: stored.error_codes.clone(),
            check_digit_valid: stored.check_digit_valid,
            corrected_vin: String::new(),
            elements: stored.elements.clone_private(),
        };
        if self.local.is_empty() {
            self.local = (0..LOCAL_ENTRIES).map(|_| None).collect();
        }
        self.local[local_slot] = Some(Entry {
            key: pkey,
            id: pid,
            result: promoted,
        });
        self.local[local_slot].as_ref().expect("just inserted")
    }

    /// Hits this worker has made.
    pub(crate) fn hits(&self) -> u64 {
        self.hits
    }

    /// An id no other row in the process has.
    pub(crate) fn new_id(&mut self) -> u64 {
        if self.ids.is_empty() {
            let start = NEXT_ID.fetch_add(ID_BLOCK, Relaxed);
            self.ids = start..start + ID_BLOCK;
        }
        let id = self.ids.start;
        self.ids.start += 1;
        id
    }

    /// Whether to look this VIN up at all. A store costs a fraction of a
    /// decode and a hit saves most of one, so while fewer than a quarter of
    /// recent stores paid off, only every 64th VIN is probed (and stored on a
    /// miss): enough to notice when the input starts repeating.
    pub(crate) fn wants_probe(&mut self, table: &Table<'_>) -> bool {
        if table.slots.is_none() {
            return false;
        }
        self.seen += 1;
        self.recent_stores <= 4 * self.recent_hits + 16 || self.seen.is_multiple_of(64)
    }

    /// Classify a sanitized VIN and look it up.
    pub(crate) fn probe<'w>(
        &'w mut self,
        table: &'w Table<'a>,
        db: &Db,
        vin: &str,
        caller_year: Option<i32>,
    ) -> Probe<'w, 'a> {
        let Some(slots) = table.slots.as_deref() else {
            return Probe::Skip;
        };
        let Some((key, has_exc)) = self.keys.compute_key(db, vin, caller_year) else {
            return Probe::Skip;
        };
        self.probes += 1;
        if self.probes.is_multiple_of(1024) {
            self.recent_hits /= 2;
            self.recent_stores /= 2;
        }
        if has_exc && db.vinexception_checkdigit(vin) {
            return Probe::Skip;
        }
        let node = self.sync_table(table);
        if self.last_owned.as_deref().is_some_and(|e| e.key == key) {
            self.hits += 1;
            self.recent_hits += 1;
            let entry = self.last_owned.as_deref().expect("checked last_owned hit");
            return Probe::Hit(Hit::Local(entry));
        }
        let multi = table.is_multi_worker();
        let local_slot = key.index(LOCAL_ENTRIES - 1);
        if multi {
            let local_hit = self
                .local
                .get(local_slot)
                .and_then(Option::as_ref)
                .is_some_and(|entry| entry.key == key);
            if local_hit {
                self.hits += 1;
                self.recent_hits += 1;
                let entry = self.local[local_slot].as_ref().expect("checked local hit");
                return Probe::Hit(Hit::Local(entry));
            }
        }
        let index = key.index(slots.len() - 1);
        if slots[index].load(Relaxed).is_null() {
            return Probe::Miss(index, key);
        }
        // SAFETY: `sync_table` guarantees `node` belongs to `table`,
        // which stays borrowed for `'w`.
        let reader: &'w ReaderSlot = unsafe { &node.as_ref().header };
        table.pin(reader);
        let ptr = slots[index].load(Acquire);
        if !ptr.is_null() {
            // SAFETY: `ptr` came from `Arc::into_raw` and cannot be reclaimed while
            // `reader` is pinned; `table` stays borrowed for `'w`.
            let stored: &'w Entry<'a> = unsafe { &*ptr };
            if stored.key == key {
                self.hits += 1;
                self.recent_hits += 1;
                if multi {
                    let (pkey, pid) = (stored.key, stored.id);
                    if self.seen_shared.is_empty() {
                        self.seen_shared = vec![(u64::MAX, 0); LOCAL_ENTRIES];
                    }
                    let seen = &mut self.seen_shared[local_slot];
                    if seen.0 == pid {
                        seen.1 = seen.1.saturating_add(1);
                    } else {
                        *seen = (pid, 1);
                    }
                    if seen.1 > PROMOTE_AFTER_HITS {
                        let promoted = self.promote_local(local_slot, pkey, pid, &stored.result);
                        Table::unpin(reader);
                        return Probe::Hit(Hit::Local(promoted));
                    }
                }
                return Probe::Hit(Hit::Shared(EpochHit {
                    entry: ptr,
                    reader,
                    _marker: std::marker::PhantomData,
                }));
            }
        }
        Table::unpin(reader);
        Probe::Miss(index, key)
    }

    /// Classify a VIN and look up only its result id, avoiding any `DecodeResult`
    /// clone or `Arc<SharedElements>` refcounting on hits.
    #[inline]
    pub(crate) fn probe_id(
        &mut self,
        table: &Table<'a>,
        db: &Db,
        vin: &str,
        caller_year: Option<i32>,
    ) -> ProbeId {
        let Some(slots) = table.slots.as_deref() else {
            return ProbeId::Skip;
        };
        let Some((key, has_exc)) = self.keys.compute_key(db, vin, caller_year) else {
            return ProbeId::Skip;
        };
        self.probes += 1;
        if self.probes.is_multiple_of(1024) {
            self.recent_hits /= 2;
            self.recent_stores /= 2;
        }
        if has_exc && db.vinexception_checkdigit(vin) {
            return ProbeId::Skip;
        }
        let node = self.sync_table(table);
        // Valid VIN byte 0 is never '\0', so default `Key([0; 3])` never matches.
        if self.last_id.0 == key {
            self.hits += 1;
            self.recent_hits += 1;
            return ProbeId::Hit(self.last_id.1);
        }
        let local_slot = key.index(LOCAL_ID_ENTRIES - 1);
        if let Some(local_ids) = self.local_ids.as_deref() {
            let entry = local_ids[local_slot];
            if entry.0 == key {
                self.last_id = entry;
                self.hits += 1;
                self.recent_hits += 1;
                return ProbeId::Hit(entry.1);
            }
        }
        let index = key.index(slots.len() - 1);
        // SAFETY: `sync_table` guarantees `node` belongs to `table`.
        let reader = unsafe { &node.as_ref().header };
        table.pin(reader);
        let ptr = slots[index].load(Acquire);
        let hit_id = if !ptr.is_null() {
            // SAFETY: `ptr` is protected by the pinned reader epoch.
            let stored = unsafe { &*ptr };
            (stored.key == key).then_some(stored.id)
        } else {
            None
        };
        Table::unpin(reader);
        if let Some(id) = hit_id {
            let local_ids = self.local_ids.get_or_insert_with(|| {
                vec![(Key([0; 3]), 0); LOCAL_ID_ENTRIES]
                    .into_boxed_slice()
                    .try_into()
                    .expect("fixed size")
            });
            local_ids[local_slot] = (key, id);
            self.last_id = (key, id);
            self.hits += 1;
            self.recent_hits += 1;
            return ProbeId::Hit(id);
        }
        ProbeId::Miss(index, key)
    }

    #[cfg(feature = "parquet")]
    #[inline(always)]
    fn sync_id_table(&mut self, table: &IdTable) {
        let ptr = std::ptr::from_ref(table) as usize;
        if self.local_table_ptr != ptr {
            self.release_reader();
            self.local_table_ptr = ptr;
            self.last_id = (Key([0; 3]), 0);
            if let Some(local_ids) = self.local_ids.as_deref_mut() {
                local_ids.fill((Key([0; 3]), 0));
            }
        }
    }

    /// Admission check for an [`IdTable`]; mirrors [`Self::wants_probe`].
    #[cfg(feature = "parquet")]
    pub(crate) fn wants_id_probe(&mut self, table: &IdTable) -> bool {
        if !table.is_enabled() {
            return false;
        }
        self.seen += 1;
        self.recent_stores <= 4 * self.recent_hits + 16 || self.seen.is_multiple_of(64)
    }

    /// Classify a VIN and look up only its result id in a lock-free [`IdTable`],
    /// avoiding `arc-swap` debt registration and `Arc` allocations.
    #[cfg(feature = "parquet")]
    #[inline]
    pub(crate) fn probe_id_table(
        &mut self,
        table: &IdTable,
        db: &Db,
        vin: &str,
        caller_year: Option<i32>,
    ) -> ProbeId {
        let Some((key, has_exc)) = self.keys.compute_key(db, vin, caller_year) else {
            return ProbeId::Skip;
        };
        self.probes += 1;
        if self.probes.is_multiple_of(1024) {
            self.recent_hits /= 2;
            self.recent_stores /= 2;
        }
        if has_exc && db.vinexception_checkdigit(vin) {
            return ProbeId::Skip;
        }
        self.sync_id_table(table);
        // Valid VIN byte 0 is never '\0', so default `Key([0; 3])` never matches.
        if self.last_id.0 == key {
            self.hits += 1;
            self.recent_hits += 1;
            return ProbeId::Hit(self.last_id.1);
        }
        let hash = key.hash();
        let local_slot = hash & (LOCAL_ID_ENTRIES - 1);
        if let Some(local_ids) = self.local_ids.as_deref() {
            let entry = local_ids[local_slot];
            if entry.0 == key {
                self.last_id = entry;
                self.hits += 1;
                self.recent_hits += 1;
                return ProbeId::Hit(entry.1);
            }
        }
        if let Some(id) = table.probe_hashed(key, hash) {
            let local_ids = self.local_ids.get_or_insert_with(|| {
                vec![(Key([0; 3]), 0); LOCAL_ID_ENTRIES]
                    .into_boxed_slice()
                    .try_into()
                    .expect("fixed size")
            });
            local_ids[local_slot] = (key, id);
            self.last_id = (key, id);
            self.hits += 1;
            self.recent_hits += 1;
            return ProbeId::Hit(id);
        }
        ProbeId::Miss(0, key)
    }

    /// Publish `(key, id)` for a verified clean decode into a lock-free
    /// [`IdTable`] without allocating an `Arc<Entry>`.
    #[cfg(feature = "parquet")]
    #[inline]
    pub(crate) fn store_id_table(&mut self, table: &IdTable, key: Key, id: u64) {
        let local_slot = key.index(LOCAL_ID_ENTRIES - 1);
        let local_ids = self.local_ids.get_or_insert_with(|| {
            vec![(Key([0; 3]), 0); LOCAL_ID_ENTRIES]
                .into_boxed_slice()
                .try_into()
                .expect("fixed size")
        });
        local_ids[local_slot] = (key, id);
        self.last_id = (key, id);
        if table.store_if_new(key, id) {
            self.recent_stores += 1;
        }
    }

    /// Publish `(key, id)` for a clean decode without copying or sharing its
    /// `DecodeResult` (the caller keeps its owned buffers for zero-alloc reuse).
    pub(crate) fn store_id(
        &mut self,
        table: &Table<'a>,
        index: usize,
        key: Key,
        id: u64,
        result: &DecodeResult<'a>,
    ) {
        if result.error_codes != [0] || !result.corrected_vin.is_empty() {
            return;
        }
        debug_assert!(result.check_digit_valid);
        self.store_id_eligible(table, index, key, id);
    }

    /// Publish `(key, id)` for a clean decode whose eligibility the caller has
    /// already verified (`error_codes == [0]`, `corrected_vin.is_empty()`,
    /// `check_digit_valid`).
    pub(crate) fn store_id_eligible(&mut self, table: &Table<'a>, index: usize, key: Key, id: u64) {
        let local_slot = key.index(LOCAL_ID_ENTRIES - 1);
        let local_ids = self.local_ids.get_or_insert_with(|| {
            vec![(Key([0; 3]), 0); LOCAL_ID_ENTRIES]
                .into_boxed_slice()
                .try_into()
                .expect("fixed size")
        });
        local_ids[local_slot] = (key, id);
        self.last_id = (key, id);
        let Some(slots) = table.slots.as_deref() else {
            return;
        };
        let node = self.sync_table(table);
        // SAFETY: `sync_table` guarantees `node` belongs to `table`.
        let reader = unsafe { &node.as_ref().header };
        table.pin(reader);
        let cur = slots[index].load(Acquire);
        // SAFETY: `cur` is protected by the pinned reader epoch.
        let dup = !cur.is_null() && unsafe { &*cur }.key == key;
        Table::unpin(reader);
        if dup {
            return;
        }
        self.recent_stores += 1;
        let entry = Arc::new(Entry {
            key,
            id,
            result: crate::empty_result(),
        });
        let old = slots[index].swap(Arc::into_raw(entry).cast_mut(), AcqRel);
        if !old.is_null() {
            // SAFETY: `node` belongs to `table` and is exclusively owned by this
            // worker; `old` was just unlinked from `slots[index]`.
            unsafe {
                table.retire(node, old);
            }
        }
    }

    /// Publish a clean result, decoded for the row `id`, for the probed
    /// key; anything else is not stored. `result` keeps its elements, now shared with the entry. A
    /// list with much more room than it fills (a recycled row's buffer) moves
    /// to one of its own size first, so a full table holds no slack, and the
    /// emptied buffer is returned for reuse.
    pub(crate) fn store(
        &mut self,
        table: &Table<'a>,
        index: usize,
        key: Key,
        id: u64,
        result: &mut DecodeResult<'a>,
    ) -> Option<Vec<DecodedElement<'a>>> {
        if result.error_codes != [0] || !result.corrected_vin.is_empty() {
            return None;
        }
        debug_assert!(result.check_digit_valid);
        let slots = table.slots.as_deref()?;
        let node = self.sync_table(table);
        // SAFETY: `sync_table` guarantees `node` belongs to `table`.
        let reader = unsafe { &node.as_ref().header };
        // When concurrent workers miss the same cold key at once, only the
        // first publishes it; skipping duplicate stores avoids redundant
        // `DecodeResult` clones and retirement traffic.
        table.pin(reader);
        let cur = slots[index].load(Acquire);
        // SAFETY: `cur` is protected by the pinned reader epoch.
        let dup = !cur.is_null() && unsafe { &*cur }.key == key;
        Table::unpin(reader);
        if dup {
            return None;
        }
        self.recent_stores += 1;
        let spare = result.elements.shrink_if_excess();
        let result = DecodeResult {
            vin: String::new(),
            wmi: result.wmi.clone(),
            descriptor: result.descriptor.clone(),
            model_year: result.model_year,
            error_codes: result.error_codes.clone(),
            check_digit_valid: result.check_digit_valid,
            corrected_vin: String::new(),
            elements: result.elements.share(),
        };
        let entry = Arc::new(Entry { key, id, result });
        self.last_owned = Some(Arc::clone(&entry));
        let old = slots[index].swap(Arc::into_raw(entry).cast_mut(), AcqRel);
        if !old.is_null() {
            // SAFETY: `node` belongs to `table` and is exclusively owned by this
            // worker; `old` was just unlinked from `slots[index]`.
            unsafe {
                table.retire(node, old);
            }
        }
        spare
    }
}

/// One worker's side of [`FlatJsonTable`]: admission, the WMI depth memo, a
/// lazy 512-slot private L1 cache, and a 1-slot `last_owned` MRU.
#[derive(Default)]
pub(crate) struct FlatJsonWorker {
    keys: Keys,
    recent_hits: u32,
    recent_stores: u32,
    seen: u64,
    ids: std::ops::Range<u64>,
    hits: u64,
    probes: u64,
    worker_id: u64,
    local_table_id: u64,
    reader_header: Option<Arc<ReaderSlot>>,
    reader_node: Option<NonNull<EpochNode<FlatJsonEntry>>>,
    seen_shared: Vec<(u64, u8)>,
    local: Vec<Option<Arc<FlatJsonEntry>>>,
    last_owned: Option<Arc<FlatJsonEntry>>,
}

// SAFETY: `reader_node` is only dereferenced while `local_table_id == table.table_id`
// under a live `&FlatJsonTable`, and exclusively by the unique `FlatJsonWorker`
// holding its `header.in_use` flag. `Drop` only touches `reader_header`.
unsafe impl Send for FlatJsonWorker {}

impl Drop for FlatJsonWorker {
    fn drop(&mut self) {
        self.release_reader();
        if self.probes != 0 {
            HITS.fetch_add(self.hits, Relaxed);
            PROBES.fetch_add(self.probes, Relaxed);
        }
    }
}

impl FlatJsonWorker {
    #[inline]
    fn release_reader(&mut self) {
        if let Some(header) = self.reader_header.take() {
            header.epoch.store(INACTIVE, Release);
            header.in_use.store(false, Release);
        }
        self.reader_node = None;
        self.local_table_id = 0;
    }

    #[inline(always)]
    fn sync_table(&mut self, table: &FlatJsonTable) -> NonNull<EpochNode<FlatJsonEntry>> {
        if self.local_table_id == table.table_id {
            if let Some(node) = self.reader_node {
                return node;
            }
        }
        self.sync_table_slow(table)
    }

    #[cold]
    #[inline(never)]
    fn sync_table_slow(&mut self, table: &FlatJsonTable) -> NonNull<EpochNode<FlatJsonEntry>> {
        self.release_reader();
        if self.worker_id == 0 {
            self.worker_id = NEXT_WORKER_ID.fetch_add(1, Relaxed);
        }
        table.register_worker(self.worker_id);
        let (header, node) = table.acquire_reader();
        self.reader_header = Some(header);
        self.reader_node = Some(node);
        self.local_table_id = table.table_id;
        if !self.seen_shared.is_empty() {
            self.seen_shared.fill((u64::MAX, 0));
        }
        if !self.local.is_empty() {
            self.local.iter_mut().for_each(|slot| *slot = None);
        }
        self.last_owned = None;
        node
    }

    fn new_id(&mut self) -> u64 {
        if self.ids.is_empty() {
            let start = NEXT_ID.fetch_add(ID_BLOCK, Relaxed);
            self.ids = start..start + ID_BLOCK;
        }
        let id = self.ids.start;
        self.ids.start += 1;
        id
    }

    #[cold]
    #[inline(never)]
    fn promote_local(
        &mut self,
        local_slot: usize,
        entry: Arc<FlatJsonEntry>,
    ) -> &Arc<FlatJsonEntry> {
        if self.local.is_empty() {
            self.local = (0..LOCAL_ENTRIES).map(|_| None).collect();
        }
        self.local[local_slot] = Some(entry);
        self.local[local_slot].as_ref().expect("just inserted")
    }

    /// Mirrors [`Worker::wants_probe`]: skips lookups temporarily when recent
    /// stores fail to pay off, probing every 64th VIN to detect repeat phases.
    #[inline]
    pub(crate) fn wants_probe(&mut self, table: &FlatJsonTable) -> bool {
        if table.slots.is_none() {
            return false;
        }
        self.seen += 1;
        self.recent_stores <= 4 * self.recent_hits + 16 || self.seen.is_multiple_of(64)
    }

    /// Classify a sanitized VIN and look up its pre-encoded flat JSON tail.
    #[inline]
    pub(crate) fn probe<'w>(
        &'w mut self,
        table: &'w FlatJsonTable,
        db: &Db,
        vin: &str,
        caller_year: Option<i32>,
    ) -> FlatProbe<'w> {
        let Some(slots) = table.slots.as_deref() else {
            return FlatProbe::Skip;
        };
        let Some((key, has_exc)) = self.keys.compute_key(db, vin, caller_year) else {
            return FlatProbe::Skip;
        };
        self.probes += 1;
        if self.probes.is_multiple_of(1024) {
            self.recent_hits /= 2;
            self.recent_stores /= 2;
        }
        if has_exc && db.vinexception_checkdigit(vin) {
            return FlatProbe::Skip;
        }
        let node = self.sync_table(table);
        if self.last_owned.as_deref().is_some_and(|e| e.key == key) {
            self.hits += 1;
            self.recent_hits += 1;
            let entry = self.last_owned.as_ref().expect("checked last_owned hit");
            return FlatProbe::Hit(FlatHit::Local(entry));
        }
        let multi = table.is_multi_worker();
        let local_slot = key.index(LOCAL_ENTRIES - 1);
        if multi {
            let local_hit = self
                .local
                .get(local_slot)
                .and_then(Option::as_ref)
                .is_some_and(|entry| entry.key == key);
            if local_hit {
                self.hits += 1;
                self.recent_hits += 1;
                let entry = self.local[local_slot].as_ref().expect("checked local hit");
                return FlatProbe::Hit(FlatHit::Local(entry));
            }
        }
        let index = key.index(slots.len() - 1);
        if slots[index].load(Relaxed).is_null() {
            return FlatProbe::Miss(index, key);
        }
        // SAFETY: `sync_table` guarantees `node` belongs to `table`,
        // which stays borrowed for `'w`.
        let reader: &'w ReaderSlot = unsafe { &node.as_ref().header };
        table.pin(reader);
        let ptr = slots[index].load(Acquire);
        if !ptr.is_null() {
            // SAFETY: `ptr` came from `Arc::into_raw` and cannot be reclaimed while
            // `reader` is pinned; `table` stays borrowed for `'w`.
            let stored: &'w FlatJsonEntry = unsafe { &*ptr };
            if stored.key == key {
                self.hits += 1;
                self.recent_hits += 1;
                if multi {
                    let pid = stored.id;
                    if self.seen_shared.is_empty() {
                        self.seen_shared = vec![(u64::MAX, 0); LOCAL_ENTRIES];
                    }
                    let seen = &mut self.seen_shared[local_slot];
                    if seen.0 == pid {
                        seen.1 = seen.1.saturating_add(1);
                    } else {
                        *seen = (pid, 1);
                    }
                    if seen.1 > PROMOTE_AFTER_HITS {
                        // SAFETY: `ptr` came from `Arc::into_raw` in `store()`
                        // and cannot be reclaimed while `reader` is pinned.
                        let cloned = unsafe {
                            Arc::increment_strong_count(ptr);
                            Arc::from_raw(ptr)
                        };
                        let promoted = self.promote_local(local_slot, cloned);
                        FlatJsonTable::unpin(reader);
                        return FlatProbe::Hit(FlatHit::Local(promoted));
                    }
                }
                return FlatProbe::Hit(FlatHit::Shared(EpochHit {
                    entry: ptr,
                    reader,
                    _marker: std::marker::PhantomData,
                }));
            }
        }
        FlatJsonTable::unpin(reader);
        FlatProbe::Miss(index, key)
    }

    /// Publish a pre-encoded flat JSON tail for a verified clean decode.
    pub(crate) fn store(
        &mut self,
        table: &FlatJsonTable,
        index: usize,
        key: Key,
        tail: &[u8],
        utf8_kind: u8,
    ) {
        let Some(slots) = table.slots.as_deref() else {
            return;
        };
        let node = self.sync_table(table);
        // SAFETY: `sync_table` guarantees `node` belongs to `table`.
        let reader = unsafe { &node.as_ref().header };
        table.pin(reader);
        let cur = slots[index].load(Acquire);
        // SAFETY: `cur` is protected by the pinned reader epoch.
        let dup = !cur.is_null() && unsafe { &*cur }.key == key;
        FlatJsonTable::unpin(reader);
        if dup {
            return;
        }
        self.recent_stores += 1;
        let entry = Arc::new(FlatJsonEntry {
            key,
            id: self.new_id(),
            utf8_kind,
            tail: tail.into(),
        });
        self.last_owned = Some(Arc::clone(&entry));
        let old = slots[index].swap(Arc::into_raw(entry).cast_mut(), AcqRel);
        if !old.is_null() {
            // SAFETY: `node` belongs to `table` and is exclusively owned by this
            // worker; `old` was just unlinked from `slots[index]`.
            unsafe {
                table.retire(node, old);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{checkdigit, current_year_at, decode_full, NativeStreamConfig};

    const NOW: i64 = 1_767_225_600_000_000;

    /// `vin` with position 9 set to its check digit, when it can have one.
    fn with_check_digit(vin: &str) -> Option<String> {
        let digit = checkdigit::check_digit_with_flag(vin, false).filter(|&d| d != '?')?;
        let mut bytes = vin.as_bytes().to_vec();
        bytes[8] = digit as u8;
        String::from_utf8(bytes).ok()
    }

    /// Clean VINs differing from `vin` only in serial digits (positions 12-17).
    fn serial_siblings(vin: &str) -> Vec<String> {
        [
            &[16][..],
            &[15, 16],
            &[13, 14],
            &[11],
            &[11, 12, 13, 14, 15, 16],
        ]
        .iter()
        .enumerate()
        .filter_map(|(step, positions)| {
            let mut bytes = vin.as_bytes().to_vec();
            for &i in *positions {
                if bytes[i].is_ascii_digit() {
                    bytes[i] = b'0' + (bytes[i] - b'0' + step as u8 + 1) % 10;
                }
            }
            with_check_digit(std::str::from_utf8(&bytes).ok()?)
        })
        .collect()
    }

    /// Every cover VIN and its serial siblings, mixed with the inputs the
    /// cache must refuse or must not confuse with them.
    fn inputs(db: &Db) -> Vec<String> {
        let mut seeds = db.cover();
        seeds.extend(
            [
                "1HGCM82633A004352",
                "1B9UT0817EL657798",
                "1Z9BT1915WS076565",
                "JALE5J161V7P03104",
                "1UJBJ0AJXH17A0302",
                "4P1CT02S91A001458",
                "1NFDB343760220209",
            ]
            .map(str::to_owned),
        );
        let exceptions = db
            .vinexceptions()
            .iter()
            .filter(|row| row.checkdigit)
            .take(16)
            .map(|row| db.s(row.vin.to_native()).to_owned());
        seeds.extend(exceptions);
        let mut out = Vec::new();
        for seed in seeds {
            out.push(seed.clone());
            if seed.len() == 17 {
                if let Some(clean) = with_check_digit(&seed) {
                    out.push(clean.clone());
                    out.extend(serial_siblings(&clean));
                    out.push(format!("  {}\t", clean.to_ascii_lowercase()));
                    let mut wrong = clean.into_bytes();
                    wrong[8] = if wrong[8] == b'1' { b'2' } else { b'1' };
                    out.push(String::from_utf8(wrong).expect("ASCII"));
                }
            }
            // The seed again, after its siblings may have been stored.
            out.push(seed.clone());
            out.push(seed.chars().take(11).collect());
        }
        out.extend(["", "INVALID", "1HGCM82633A00435Ł", "1HGCM82633A0043521"].map(str::to_owned));
        out
    }

    /// Stream `inputs` and compare every row to an uncached full decode;
    /// returns the hits and the uncopied hits the stream's workers made.
    fn assert_stream_matches(
        db: &Db,
        inputs: &[String],
        year: Option<i32>,
        entries: usize,
        workers: usize,
    ) -> (u64, u64) {
        let config = NativeStreamConfig {
            workers,
            batch_size: 8,
            slots_per_worker: 2,
            max_inflight_rows: 16 * workers,
        };
        let current_year = current_year_at(NOW);
        let (hits, _, uncopied) = result_cache_counters();
        let mut checked = 0;
        // Every third row without the year: rows of one batch differ in year.
        let years: Vec<_> = (0..inputs.len())
            .map(|row| year.filter(|_| row % 3 != 0))
            .collect();
        let each = crate::native_stream::Years::Each(&years);
        let no_output = |_: &mut crate::NativeBatch<'_, '_>| {};
        db.stream_at(
            inputs,
            None,
            each,
            NOW,
            config,
            entries,
            no_output,
            |batch, ()| {
                for (offset, actual) in batch.iter().enumerate() {
                    let row = batch.start_index() + offset;
                    let (input, year) = (&inputs[row], years[row]);
                    let expected = decode_full(db, input, NOW, current_year, year);
                    assert_eq!(*actual, expected, "{input:?}, {year:?}, {entries} entries");
                    checked += 1;
                }
            },
        )
        .expect("native stream");
        assert_eq!(checked, inputs.len());
        // Counters only grow, so another test running alongside can inflate
        // this but never hide that this stream made none.
        let (after_hits, _, after_uncopied) = result_cache_counters();
        (after_hits - hits, after_uncopied - uncopied)
    }

    #[test]
    fn streamed_results_equal_full_decodes_at_every_cache_size() {
        let Some(db) = Db::try_embedded() else { return };
        let inputs = inputs(db);
        for entries in [0, 1, 2, DEFAULT_ENTRIES] {
            for year in [None, Some(2015)] {
                // A debug build also checked each hit against a full decode.
                let (hits, _) = assert_stream_matches(db, &inputs, year, entries, 1);
                if entries > 0 {
                    assert!(hits > 0, "{entries} entries");
                }
            }
        }
    }

    #[test]
    fn workers_overwriting_a_tiny_shared_table_serve_only_matching_results() {
        let Some(db) = Db::try_embedded() else { return };
        let inputs = inputs(db);
        for entries in [1, 2] {
            for _ in 0..16 {
                let (hits, _) = assert_stream_matches(db, &inputs, None, entries, 4);
                assert!(hits > 0, "{entries} entries");
            }
        }
    }

    #[test]
    fn recycled_rows_alternating_held_entries_new_entries_and_decodes_stay_exact() {
        let Some(db) = Db::try_embedded() else { return };
        // Each batch-sized chunk of `inputs` four times, every other time
        // rotated by one: a recycled row meets the entry it holds (under the
        // same or a sibling VIN), then another entry, an error, an exception
        // or malformed input, and the next chunk.
        let mut inputs_ = Vec::new();
        for chunk in inputs(db).chunks(8) {
            for turn in 0..4 {
                inputs_.extend(
                    chunk
                        .iter()
                        .cycle()
                        .skip(turn % 2)
                        .take(chunk.len())
                        .cloned(),
                );
            }
        }
        for workers in [1, 4] {
            for entries in [1, 2, DEFAULT_ENTRIES] {
                let (hits, uncopied) = assert_stream_matches(db, &inputs_, None, entries, workers);
                assert!(hits > uncopied, "{workers} workers, {entries} entries");
                if workers == 1 && entries == DEFAULT_ENTRIES {
                    assert!(uncopied > 0);
                }
            }
        }
    }

    #[test]
    fn entries_share_the_stored_row_and_outlive_eviction_in_rows_that_hit() {
        let Some(db) = Db::try_embedded() else { return };
        let table = Table::new(1);
        let mut worker = Worker::default();
        let decode = |vin: &str| decode_full(db, vin, NOW, current_year_at(NOW), None);
        let vin = "1HGCM82633A004352";
        let Probe::Miss(index, key) = worker.probe(&table, db, vin, None) else {
            panic!("an empty table misses");
        };
        let mut stored = decode(vin);
        let list = stored.elements.as_ptr();
        worker.store(&table, index, key, 7, &mut stored);
        assert_eq!((stored.elements.as_ptr(), &stored), (list, &decode(vin)));

        let mut row = decode("1FTFW1ET5DFC10312");
        let Probe::Hit(hit) = worker.probe(&table, db, vin, None) else {
            panic!("stored");
        };
        assert_eq!(hit.id(), 7);
        assert!(!hit.fill(&mut row).expect("displaced").is_shared());
        row.vin = vin.to_owned();
        assert_eq!((row.elements.as_ptr(), &row), (list, &decode(vin)));
        assert!(hit.fill(&mut row).is_none(), "already holds the entry");
        drop(hit);

        // Evict the entry: the rows holding its list keep it intact.
        let other = with_check_digit("1FTFW1ET5DFC10312").expect("a check digit");
        let Probe::Miss(index, key) = worker.probe(&table, db, &other, None) else {
            panic!("a different key misses");
        };
        worker.store(&table, index, key, 8, &mut decode(&other));
        let ptr = table.slots.as_deref().expect("enabled")[index].load(Acquire);
        assert!(!ptr.is_null());
        // SAFETY: single-threaded test; `ptr` is live in `table`.
        assert_eq!(unsafe { &*ptr }.key, key);
        assert_eq!(row, decode(vin));
        assert!(
            row.elements.clone().into_buffer().is_none(),
            "shared by stored"
        );
        drop(stored);
        // Drain deferred EBR retirement so the evicted entry releases its ref.
        let node = worker.reader_node.expect("synced reader node");
        // SAFETY: single-threaded test; `node` belongs to `table`.
        unsafe {
            table.try_reclaim(&mut *node.as_ref().retired.get());
        }
        let buffer = row.elements.into_buffer().expect("the last holder");
        assert_eq!((buffer.as_ptr(), buffer.len()), (list, 0));
    }

    #[test]
    fn serial_siblings_hit_and_refused_inputs_do_not() {
        let Some(db) = Db::try_embedded() else { return };
        let current_year = current_year_at(NOW);
        let table = Table::new(DEFAULT_ENTRIES);
        let mut workspace = crate::DecodeWorkspace::default();
        let mut ids = Vec::new();
        let mut decode = |input: &str| {
            let mut slot = None;
            let (id, fresh) = crate::decode_full_cached(
                db,
                input,
                NOW,
                current_year,
                None,
                &mut slot,
                &table,
                &mut workspace,
            );
            let result = slot.expect("decode_full_cached populates the slot");
            assert_eq!(result, decode_full(db, input, NOW, current_year, None));
            ids.push((id, fresh));
        };
        let clean = "1HGCM82633A004352";
        decode(clean);
        let siblings = serial_siblings(clean);
        for sibling in &siblings {
            decode(sibling);
        }
        decode(" 1hgcm82633a004352 ");
        decode("1HGCM82643A004352");
        decode("1HGCM82633A00435");
        // Hits name the row that stored the entry; every other row is new.
        let (first, _) = ids[0];
        let hit = |&(id, fresh): &(u64, bool)| id == first && !fresh;
        assert!(ids[1..=siblings.len() + 1].iter().all(hit), "{ids:?}");
        let rest = &ids[siblings.len() + 2..];
        assert!(rest.iter().all(|&(id, fresh)| fresh && id != first));
        assert_ne!(rest[0].0, rest[1].0);
        assert_eq!(workspace.results.hits, 1 + siblings.len() as u64);
        assert_eq!(workspace.results.probes, 2 + siblings.len() as u64);
    }

    #[test]
    fn another_worker_hits_and_a_new_caller_year_misses() {
        let Some(db) = Db::try_embedded() else { return };
        let table = Table::new(4);
        let mut worker = Worker::default();
        let vin = "1HGCM82633A004352";
        let Probe::Miss(index, key) = worker.probe(&table, db, vin, None) else {
            panic!("an empty table misses");
        };
        let result = decode_full(db, vin, NOW, current_year_at(NOW), None);
        worker.store(&table, index, key, 3, &mut result.clone());
        let mut other = Worker::default();
        assert!(matches!(other.probe(&table, db, vin, None), Probe::Hit(_)));
        assert!(matches!(
            other.probe(&table, db, vin, Some(2003)),
            Probe::Miss(..)
        ));
    }

    #[test]
    fn swar_mask_matches_byte_loop_across_collapse_positions_and_ascii() {
        let samples: [&[u8; 17]; 4] = [
            b"1HGCM82633A004352",
            b"9BWZZZ377VT004251",
            b"ABCDEFGH9JKLMNPQR",
            b"0123456789ABCDEF9",
        ];
        for b in samples {
            for first_collapsed in 12..=18 {
                for year in [None, Some(1999), Some(2026)] {
                    let mut masked = *b;
                    masked[8] = b'*';
                    for c in &mut masked[first_collapsed - 1..] {
                        if c.is_ascii_digit() {
                            *c = b'#';
                        }
                    }
                    assert_eq!(
                        Keys::mask_into_key(b, first_collapsed, year),
                        Key::new(&masked, year),
                        "vin={:?} first_collapsed={first_collapsed} year={year:?}",
                        std::str::from_utf8(b)
                    );
                }
            }
        }
    }

    #[test]
    fn key_checked_skips_checkdigit_exceptions() {
        let Some(db) = Db::try_embedded() else { return };
        let mut keys = Keys::default();
        let vins = db.vinexception_checkdigit_vins_17();
        assert!(!vins.is_empty());
        for vin in vins.into_iter().take(16) {
            assert!(
                keys.key_checked(db, vin, None).is_none(),
                "exception VIN {vin} should be skipped by key_checked"
            );
        }
        assert!(keys.key_checked(db, "1HGCM82633A004352", None).is_some());
    }

    #[test]
    fn repeated_hits_promote_to_private_local_entry_and_reset_on_new_table() {
        let Some(db) = Db::try_embedded() else { return };
        let table1 = Table::new(8);
        let table2 = Table::new(8);
        let vin = "1HGCM82633A004352";
        let mut w1 = Worker::default();
        let Probe::Miss(idx, key) = w1.probe(&table1, db, vin, None) else {
            panic!("empty table1 misses");
        };
        let mut full = decode_full(db, vin, NOW, current_year_at(NOW), None);
        w1.store(&table1, idx, key, 42, &mut full);
        let shared_elems = full.elements.clone();

        // The worker that stored `vin` hits its 1-slot `last_owned` MRU directly,
        // skipping `arc_swap` debt-list reads on consecutive repeats.
        for _ in 0..5 {
            let Probe::Hit(hit @ Hit::Local(local)) = w1.probe(&table1, db, vin, None) else {
                panic!("storing worker should hit last_owned as Hit::Local");
            };
            assert_eq!(hit.id(), 42);
            assert_eq!(local.result.elements, shared_elems);
        }
        assert!(matches!(w1.probe(&table2, db, vin, None), Probe::Miss(..)));
        // Re-syncing `table1` keeps the entry available via the shared slot.
        assert!(matches!(
            w1.probe(&table1, db, vin, None),
            Probe::Hit(Hit::Shared(_))
        ));

        // Once a second worker touches table1, the first `PROMOTE_AFTER_HITS`
        // hits stay shared and the next hit promotes a private copy.
        let mut w2 = Worker::default();
        for _ in 0..PROMOTE_AFTER_HITS {
            assert!(matches!(
                w2.probe(&table1, db, vin, None),
                Probe::Hit(Hit::Shared(_))
            ));
        }
        let Probe::Hit(hit @ Hit::Local(local)) = w2.probe(&table1, db, vin, None) else {
            panic!(
                "hit after PROMOTE_AFTER_HITS on multi-worker table should promote to Hit::Local"
            );
        };
        assert_eq!(hit.id(), 42);
        assert_eq!(local.result.elements, shared_elems);
        assert!(
            !local.result.elements.shares(&shared_elems),
            "promoted local entry must own a separate Arc<SharedElements>"
        );
        drop(hit);
        // Subsequent hit stays local.
        assert!(matches!(
            w2.probe(&table1, db, vin, None),
            Probe::Hit(Hit::Local(_))
        ));
        // Switching tables clears the worker-local cache.
        assert!(matches!(w2.probe(&table2, db, vin, None), Probe::Miss(..)));
    }

    #[test]
    fn id_table_disabled_at_zero_and_never_tears_under_contention() {
        let disabled = IdTable::new(0);
        let key = Key([0x1122_3344_5566_7788, 0x99AA_BBCC_DDEE_FF00, 42]);
        disabled.store(key, 7);
        assert_eq!(disabled.probe(key), None);

        // Tiny table with 16 hot keys forces heavy concurrent read/write collisions.
        let table = IdTable::new(4);
        let writers = 4usize;
        let readers = 4usize;
        let iters = 50_000u64;
        let make_pair = |slot: u64, gen: u64| {
            let w0 = (b'1' as u64) | (slot << 8) | (gen << 16);
            let w1 = slot.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ gen;
            let w2 = (gen & 0xFF) | ((slot + 1) << 8);
            (Key([w0, w1, w2]), w0 ^ w1 ^ w2)
        };
        // Seed slot 0..4 so readers always observe hits even under skewed scheduling.
        for slot in 0..16u64 {
            let (k, id) = make_pair(slot, 0);
            table.store(k, id);
        }
        std::thread::scope(|scope| {
            let mut writer_handles = Vec::with_capacity(writers);
            for tid in 0..writers as u64 {
                let table = &table;
                writer_handles.push(scope.spawn(move || {
                    for i in 0..iters {
                        let slot = (i + tid) % 16;
                        let (k, id) = make_pair(slot, i % 8);
                        table.store(k, id);
                    }
                }));
            }
            let mut reader_handles = Vec::with_capacity(readers);
            for rid in 0..readers as u64 {
                let table = &table;
                reader_handles.push(scope.spawn(move || {
                    let mut checks = 0u64;
                    for i in 0..iters {
                        let slot = (i + rid) % 16;
                        let (k, expected) = make_pair(slot, i % 8);
                        if let Some(observed) = table.probe(k) {
                            assert_eq!(observed, expected, "torn (key, id) observed");
                            checks += 1;
                        }
                    }
                    checks
                }));
            }
            for h in writer_handles {
                h.join().expect("writer thread");
            }
            let total_checks: u64 = reader_handles
                .into_iter()
                .map(|h| h.join().expect("reader thread"))
                .sum();
            assert!(total_checks > 0, "expected concurrent IdTable hits");
        });
    }

    #[test]
    fn ebr_table_reclaims_safely_under_contention_and_drops_before_worker() {
        let Some(db) = Db::try_embedded() else { return };

        // Disabled table stays inactive.
        let disabled = Table::new(0);
        let mut w_disabled = Worker::default();
        assert!(!w_disabled.wants_probe(&disabled));
        let key0 = Key([0x1122_3344_5566_7788, 0x99AA_BBCC_DDEE_FF00, 42]);
        w_disabled.store_id_eligible(&disabled, 0, key0, 7);
        assert!(matches!(
            w_disabled.probe(&disabled, db, "1HGCM82633A004352", None),
            Probe::Skip
        ));
        assert!(matches!(
            w_disabled.probe_id(&disabled, db, "1HGCM82633A004352", None),
            ProbeId::Skip
        ));

        // 4 writers + 4 readers racing on a 4-slot EBR Table with 16 keys.
        let table = Table::new(4);
        let writers = 4usize;
        let readers = 4usize;
        let iters = 20_000u64;
        let make_pair = |slot: u64, gen: u64| {
            let w0 = (b'1' as u64) | (slot << 8) | (gen << 16);
            let w1 = slot.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ gen;
            let w2 = (gen & 0xFF) | ((slot + 1) << 8);
            let key = Key([w0, w1, w2]);
            let id = w0 ^ w1 ^ w2;
            (key, key.index(3), id)
        };
        // Seed the 4 slots so readers always observe hits even under skewed scheduling.
        let mut seeder = Worker::default();
        for slot in 0..16u64 {
            let (key, idx, id) = make_pair(slot, 0);
            seeder.store_id_eligible(&table, idx, key, id);
        }
        drop(seeder);
        let start = std::sync::Barrier::new(writers + readers);
        std::thread::scope(|scope| {
            let mut writer_handles = Vec::with_capacity(writers);
            for tid in 0..writers as u64 {
                let table = &table;
                let start = &start;
                writer_handles.push(scope.spawn(move || {
                    let mut worker = Worker::default();
                    worker.sync_table(table);
                    start.wait();
                    for i in 0..iters {
                        let slot = (i + tid) % 16;
                        let (key, idx, id) = make_pair(slot, i % 8);
                        worker.store_id_eligible(table, idx, key, id);
                    }
                }));
            }
            let mut reader_handles = Vec::with_capacity(readers);
            for rid in 0..readers as u64 {
                let table = &table;
                let start = &start;
                reader_handles.push(scope.spawn(move || {
                    let mut worker = Worker::default();
                    let node = worker.sync_table(table);
                    let slots = table.slots.as_deref().expect("enabled");
                    let mut checks = 0u64;
                    start.wait();
                    for i in 0..iters {
                        let slot = (i + rid) % 16;
                        let (key, idx, expected) = make_pair(slot, i % 8);
                        // SAFETY: `sync_table` guarantees `node` belongs to `table`.
                        let reader = unsafe { &node.as_ref().header };
                        table.pin(reader);
                        let ptr = slots[idx].load(Acquire);
                        if !ptr.is_null() {
                            // SAFETY: `ptr` is protected by `reader`'s pinned epoch.
                            let entry = unsafe { &*ptr };
                            let (k0, k1, k2) = (entry.key.0[0], entry.key.0[1], entry.key.0[2]);
                            assert_eq!(entry.id, k0 ^ k1 ^ k2, "torn Entry observed under EBR");
                            if entry.key == key {
                                assert_eq!(entry.id, expected);
                                checks += 1;
                            }
                        }
                        Table::unpin(reader);
                    }
                    checks
                }));
            }
            for h in writer_handles {
                h.join().expect("writer thread");
            }
            let total_checks: u64 = reader_handles
                .into_iter()
                .map(|h| h.join().expect("reader thread"))
                .sum();
            assert!(total_checks > 0, "expected concurrent EBR Table hits");
        });

        // Hold an `EpochHit` across > RETIRE_BATCH overwriting stores on the same slot.
        let held_table = Table::new(1);
        let vin = "1HGCM82633A004352";
        let mut writer = Worker::default();
        let Probe::Miss(idx, key) = writer.probe(&held_table, db, vin, None) else {
            panic!("empty table misses");
        };
        let mut full = decode_full(db, vin, NOW, current_year_at(NOW), None);
        writer.store(&held_table, idx, key, 99, &mut full);
        let mut reader = Worker::default();
        let Probe::Hit(hit @ Hit::Shared(_)) = reader.probe(&held_table, db, vin, None) else {
            panic!("expected shared EpochHit");
        };
        let epoch_before = held_table.global_epoch.0.load(Acquire);
        let epoch_after = std::thread::scope(|scope| {
            let t = &held_table;
            scope
                .spawn(move || {
                    let mut overwriter = Worker::default();
                    for gen in 1..=(RETIRE_BATCH as u64 * 4) {
                        let k = Key([b'2' as u64 | (gen << 8), gen, 1]);
                        overwriter.store_id_eligible(t, 0, k, gen);
                    }
                    // `reader` stayed pinned at `epoch_before`, so global epoch can
                    // advance at most once past `epoch_before`.
                    let e = t.global_epoch.0.load(Acquire);
                    assert!(
                        e <= epoch_before + 1,
                        "epoch advanced past pinned reader: before={epoch_before}, after={e}"
                    );
                    let retired_len = unsafe {
                        (*overwriter
                            .reader_node
                            .expect("synced")
                            .as_ref()
                            .retired
                            .get())
                        .len()
                    };
                    assert!(
                        retired_len > 0,
                        "expected entries retired during pinned reader to remain queued"
                    );
                    e
                })
                .join()
                .expect("overwriter thread")
        });
        assert_eq!(hit.id(), 99);
        let mut out = crate::empty_result();
        hit.fill(&mut out);
        out.vin = vin.to_owned();
        assert_eq!(out, decode_full(db, vin, NOW, current_year_at(NOW), None));
        drop(hit);
        // After unpinning, another batch of uncontended stores advances past `epoch_after`
        // and drains retired entries.
        let mut drainer = Worker::default();
        for gen in (RETIRE_BATCH as u64 * 4 + 1)..=(RETIRE_BATCH as u64 * 6) {
            let k = Key([b'3' as u64 | (gen << 8), gen, 2]);
            drainer.store_id_eligible(&held_table, 0, k, gen);
        }
        assert!(held_table.global_epoch.0.load(Acquire) >= epoch_after + 2);

        // Dropping `Table` before `Worker` must never touch dangling pointers, and
        // reusing the worker on a fresh `Table` must resync cleanly.
        let mut orphan_worker = Worker::default();
        {
            let short_lived = Table::new(4);
            let Probe::Miss(i, k) = orphan_worker.probe(&short_lived, db, vin, None) else {
                panic!("empty short_lived misses");
            };
            orphan_worker.store_id_eligible(&short_lived, i, k, 123);
        }
        let replacement = Table::new(4);
        assert!(matches!(
            orphan_worker.probe(&replacement, db, vin, None),
            Probe::Miss(..)
        ));
        drop(replacement);
        drop(orphan_worker);
    }

    #[test]
    fn flat_json_table_promotes_local_and_evicts_safely_across_threads() {
        let Some(db) = Db::try_embedded() else { return };
        let disabled = FlatJsonTable::new(0);
        let mut wd = FlatJsonWorker::default();
        assert!(!wd.wants_probe(&disabled));
        assert!(matches!(
            wd.probe(&disabled, db, "1HGCM82633A004352", None),
            FlatProbe::Skip
        ));

        let table = FlatJsonTable::new(2);
        let vin = "1HGCM82633A004352";
        let tail = br#","wmi":"1HG","attributes":{}}"#;
        let mut w1 = FlatJsonWorker::default();
        let FlatProbe::Miss(idx, key) = w1.probe(&table, db, vin, None) else {
            panic!("empty table misses");
        };
        w1.store(&table, idx, key, tail, 1);
        // Storing worker hits `last_owned` locally.
        match w1.probe(&table, db, vin, None) {
            FlatProbe::Hit(hit @ FlatHit::Local(_)) => {
                assert_eq!(hit.tail(), tail);
                assert_eq!(hit.utf8_kind(), 1);
            }
            _ => panic!("expected local hit from last_owned"),
        }

        // Second worker transitions table to multi-worker and promotes after PROMOTE_AFTER_HITS.
        let mut w2 = FlatJsonWorker::default();
        for _ in 0..PROMOTE_AFTER_HITS {
            assert!(matches!(
                w2.probe(&table, db, vin, None),
                FlatProbe::Hit(FlatHit::Shared(_))
            ));
        }
        match w2.probe(&table, db, vin, None) {
            FlatProbe::Hit(hit @ FlatHit::Local(_)) => {
                assert_eq!(hit.tail(), tail);
                assert_eq!(hit.utf8_kind(), 1);
            }
            _ => panic!("expected promoted local hit"),
        }

        // Tiny table under concurrent overwrites never tears tail or utf8_kind.
        let tiny = FlatJsonTable::new(4);
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for tid in 0..4u8 {
                let tiny = &tiny;
                handles.push(scope.spawn(move || {
                    let mut w = FlatJsonWorker::default();
                    for i in 0..10_000u64 {
                        let k = Key([b'1' as u64 | (u64::from(tid) << 8), i % 8, 1]);
                        let s = (i % 8) as usize;
                        let payload = vec![b'a' + (s as u8); 32 + s * 4];
                        w.store(tiny, k.index(3), k, &payload, (s % 3) as u8);
                        if let Some(slots) = tiny.slots.as_deref() {
                            let node = w.reader_node.expect("synced in store");
                            // SAFETY: `sync_table` ran in `store`.
                            let reader = unsafe { &node.as_ref().header };
                            tiny.pin(reader);
                            let ptr = slots[k.index(3)].load(Acquire);
                            if !ptr.is_null() {
                                // SAFETY: `ptr` is protected by the pinned epoch.
                                let entry = unsafe { &*ptr };
                                let expected_s = (entry.key.0[1] % 8) as usize;
                                assert_eq!(entry.utf8_kind, (expected_s % 3) as u8);
                                assert_eq!(entry.tail.len(), 32 + expected_s * 4);
                                assert!(entry.tail.iter().all(|&c| c == b'a' + (expected_s as u8)));
                            }
                            FlatJsonTable::unpin(reader);
                        }
                    }
                }));
            }
            for h in handles {
                h.join().expect("worker thread");
            }
        });
    }
}
