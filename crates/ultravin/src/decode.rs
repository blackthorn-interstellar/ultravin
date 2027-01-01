//! The decode core, in the exact order of `spvindecode_core`: pattern pass,
//! layered sources, Formula Pattern, dedup, make, conversion, vehicle specs,
//! and defaults.

use std::borrow::Cow;
#[cfg(test)]
use std::cell::RefCell;
use std::cmp::Ordering;
use std::mem::MaybeUninit;

use crate::db::{Db, SchemaResolver};
use crate::hash::{ElementIndex, ElementSet, IntMap, IntSet};
use crate::matcher::like_match;
use crate::tables::{
    is_exempt, ArchivedPattern, ArchivedWmi, ArchivedWmiVinSchema, NULL_I32, NULL_I64,
};

/// Compact tag classifying a `DecodingItem`'s `source` without string compares.
#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SourceKind {
    Other = 0,
    Pattern = 1,
    PatternModel = 2,
    Default = 3,
    Corrections = 4,
    Dynamic = 5,
}

pub(crate) use crate::matcher::USED_MASK_UNKNOWN;

/// A single decoding item (the `tblDecodingItem` ROW), pre-resolution.
///
/// `source` is a static literal for every source but Conversion, and `value` is
/// the `"XXX"` sentinel for every pattern/spec/default item (resolved lazily, and
/// only on the winning pass). These common literals borrow instead of allocating.
/// Resolved values, keys and attribute ids also borrow the archive until output
/// needs an owned string; losing passes and discarded rows avoid those copies.
#[derive(Debug, Clone)]
pub struct DecodingItem<'a> {
    pub created_on: i64, // NULL_I64 = none
    pub pattern_id: i32, // NULL_I32 = none
    pub keys: Cow<'a, str>,
    pub vin_schema_id: i32, // NULL_I32 = none
    pub wmi_id: i32,        // NULL_I32 = none
    pub element_id: i32,
    pub attribute_id: Cow<'a, str>,
    pub value: Cow<'a, str>,
    pub source: Cow<'a, str>,
    pub priority: i32,
    pub to_be_qced: bool,
    pub(crate) source_kind: SourceKind,
    pub(crate) used_mask: u8,
}

const _: () = assert!(std::mem::size_of::<DecodingItem>() == 128);

/// Borrow already-uppercase archive keys; preserve ASCII-only casing on unusual data.
#[cold]
#[inline(never)]
fn uppercase_key_owned(key: &str) -> Cow<'_, str> {
    Cow::Owned(key.to_ascii_uppercase())
}

/// Per-byte bit-7 marker set iff the corresponding byte is in `b'a'..=b'z'`.
#[inline]
fn ascii_lowercase_mask(w: u64) -> u64 {
    const ONES: u64 = 0x0101_0101_0101_0101;
    const HIGH: u64 = 0x8080_8080_8080_8080;
    let low7 = w & !HIGH;
    let ge_a = low7 + (ONES * (0x80 - b'a' as u64));
    let ge_z1 = (low7 | HIGH) - (ONES * (b'z' as u64 + 1));
    ge_a & !ge_z1 & !w & HIGH
}

#[inline]
pub(crate) fn has_ascii_lowercase(bytes: &[u8]) -> bool {
    if bytes.len() <= 16 {
        if let (Some(&first), Some(&last)) = (bytes.first_chunk::<8>(), bytes.last_chunk::<8>()) {
            return (ascii_lowercase_mask(u64::from_ne_bytes(first))
                | ascii_lowercase_mask(u64::from_ne_bytes(last)))
                != 0;
        }
        let mut hit = 0u8;
        for &b in bytes {
            hit |= u8::from(b.is_ascii_lowercase());
        }
        return hit != 0;
    }
    let (&last, _) = (bytes.last_chunk::<8>().expect("len > 16"), bytes.len());
    let (chunks, _) = bytes.as_chunks::<8>();
    let mut hit = ascii_lowercase_mask(u64::from_ne_bytes(last));
    for &chunk in chunks {
        hit |= ascii_lowercase_mask(u64::from_ne_bytes(chunk));
    }
    hit != 0
}

#[inline]
fn uppercase_key(key: &str) -> Cow<'_, str> {
    if has_ascii_lowercase(key.as_bytes()) {
        uppercase_key_owned(key)
    } else {
        Cow::Borrowed(key)
    }
}

/// Archive names commonly already have their required uppercase spelling.
/// Unicode names retain the full to_uppercase behavior, including expansions.
pub(crate) fn uppercase_name(name: &str) -> Cow<'_, str> {
    if name.is_ascii() && !name.bytes().any(|b| b.is_ascii_lowercase()) {
        Cow::Borrowed(name)
    } else {
        Cow::Owned(name.to_uppercase())
    }
}

/// Per-decode memo of the pattern-key scan, keyed by VIN schema id.
///
/// Which patterns of a schema a VIN's keys match depends only on the keys, not on
/// the model year — but [`crate::decode_full`] runs the core once per candidate
/// year (~1.5 passes per VIN over the parity corpus), and that scan is the single
/// hottest loop in a decode. Caching the hit list per schema makes the later
/// passes a replay instead of a rescan. Values are indices into
/// [`crate::db::Db::patterns`], avoiding another schema-range search on replay.
const MAX_RETAINED_PATTERN_SCHEMAS: usize = 128;
const MAX_RETAINED_PATTERN_HITS: usize = 4_096;

#[derive(Default)]
pub(crate) struct PatternScanStorage {
    inline_schemas: [(i32, u16, bool); 8],
    inline_len: usize,
    schema_slots: IntMap<i32, (usize, bool)>,
    hit_vectors: Vec<Vec<u32>>,
    used_vectors: usize,
}

impl PatternScanStorage {
    fn clear(&mut self) {
        self.inline_len = 0;
        if !self.schema_slots.is_empty() {
            self.schema_slots.clear();
        }
        for hits in &mut self.hit_vectors[..self.used_vectors] {
            hits.clear();
        }
        self.used_vectors = 0;
    }

    fn bound_retained_capacity(&mut self) {
        let total_hits = self.hit_vectors.iter().map(Vec::capacity).sum::<usize>();
        if self.schema_slots.capacity() > MAX_RETAINED_PATTERN_SCHEMAS
            || self.hit_vectors.capacity() > MAX_RETAINED_PATTERN_SCHEMAS
            || total_hits > MAX_RETAINED_PATTERN_HITS
        {
            *self = Self::default();
        }
    }

    pub(crate) fn reset_for_decode(&mut self) {
        self.clear();
        self.bound_retained_capacity();
    }

    fn hits_slot(
        &mut self,
        db: &Db,
        schema_id: i32,
        index: &crate::matcher::PatternIndex,
        keys: &str,
    ) -> (usize, bool) {
        for &(sid, slot, sorted) in &self.inline_schemas[..self.inline_len] {
            if sid == schema_id {
                return (slot as usize, sorted);
            }
        }
        if self.inline_len == self.inline_schemas.len() && !self.schema_slots.is_empty() {
            if let Some(&entry) = self.schema_slots.get(&schema_id) {
                return entry;
            }
        }
        let slot = self.used_vectors;
        self.used_vectors += 1;
        if slot == self.hit_vectors.len() {
            self.hit_vectors.push(Vec::new());
        }
        let hits = &mut self.hit_vectors[slot];
        index.hits_into(db, keys, hits);
        let sorted = index.rows_sorted_by_id;
        if sorted {
            let n = hits.len();
            if n <= 32 {
                // Inline insertion sort avoids `sort_unstable` overhead and a
                // separate `is_sorted` pass when 2-4 matched groups interleave.
                for i in 1..n {
                    let key = hits[i];
                    if key < hits[i - 1] {
                        let mut j = i;
                        while j > 0 && hits[j - 1] > key {
                            hits[j] = hits[j - 1];
                            j -= 1;
                        }
                        hits[j] = key;
                    }
                }
            } else if !hits.is_sorted() {
                hits.sort_unstable();
            }
        }
        if self.inline_len < self.inline_schemas.len() {
            self.inline_schemas[self.inline_len] = (schema_id, slot as u16, sorted);
            self.inline_len += 1;
        } else {
            self.schema_slots.insert(schema_id, (slot, sorted));
        }
        (slot, sorted)
    }

    #[inline]
    fn slot_hits(&self, slot: usize) -> &[u32] {
        &self.hit_vectors[slot]
    }
}

#[cfg(test)]
thread_local! {
    static PATTERN_SCAN_SCRATCH: RefCell<PatternScanStorage> = RefCell::new(PatternScanStorage::default());
}

#[cfg(test)]
pub struct PatternScan {
    storage: PatternScanStorage,
}

#[cfg(test)]
impl Default for PatternScan {
    fn default() -> Self {
        let storage = PATTERN_SCAN_SCRATCH
            .try_with(|slot| {
                slot.try_borrow_mut()
                    .map(|mut slot| std::mem::take(&mut *slot))
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        // Pooled storage was cleared when its last scan dropped.
        Self { storage }
    }
}

#[cfg(test)]
impl Drop for PatternScan {
    fn drop(&mut self) {
        self.storage.reset_for_decode();
        let _ = PATTERN_SCAN_SCRATCH.try_with(|slot| {
            if let Ok(mut slot) = slot.try_borrow_mut() {
                // A nested scan returns first; the outer one then finds the
                // pool occupied and is freed.
                if slot.hit_vectors.capacity() == 0 {
                    *slot = std::mem::take(&mut self.storage);
                }
            }
        });
    }
}

/// Output of the core pass.
pub struct CoreResult<'a> {
    pub items: Vec<DecodingItem<'a>>,
    pub wmi_found: bool,
    /// The vehicle type whose default rows were left out of `items` because
    /// [`Db::defaults_independent`]; they belong after every item listed.
    pub defaults: Option<i32>,
}

const MAX_RETAINED_MATCHED_PATTERNS: usize = 256;
const MAX_RETAINED_SCHEMA_PRIORITIES: usize = 128;
const MAX_RETAINED_CONV_ROWS: usize = 64;
const MAX_RETAINED_SPEC_TBL1: usize = 64;
const MAX_RETAINED_SPEC_KEEP: usize = 64;

struct SpecTbl1 {
    schema_id: i32,
    sp_id: i32,
    element_id: i32,
    attribute_id: u32,
    changed_on: i64,
}

#[derive(Copy, Clone)]
struct ConvRow {
    item_idx: usize,
    priority: i32,
    created_on: i64,
    conv_id: i32,
    to_elem: i32,
    formula_id: u32,
}

#[derive(Default)]
struct SchemaYears {
    inline: [(i32, i32); 8],
    len: usize,
    overflow: IntMap<i32, i32>,
}

impl SchemaYears {
    #[inline]
    fn clear(&mut self) {
        self.len = 0;
        if !self.overflow.is_empty() {
            self.overflow.clear();
        }
    }

    #[inline]
    fn get_or_insert(&mut self, sid: i32, yearfrom: i32) -> i32 {
        for &(k, v) in &self.inline[..self.len] {
            if k == sid {
                return v;
            }
        }
        if self.len < self.inline.len() {
            self.inline[self.len] = (sid, yearfrom);
            self.len += 1;
            return yearfrom;
        }
        *self.overflow.entry(sid).or_insert(yearfrom)
    }

    #[inline]
    fn get(&self, sid: i32) -> Option<i32> {
        for &(k, v) in &self.inline[..self.len] {
            if k == sid {
                return Some(v);
            }
        }
        if self.overflow.is_empty() {
            None
        } else {
            self.overflow.get(&sid).copied()
        }
    }

    fn capacity(&self) -> usize {
        self.overflow.capacity()
    }

    #[cfg(test)]
    fn reserve(&mut self, additional: usize) {
        self.overflow.reserve(additional);
    }
}

#[derive(Default)]
pub(crate) struct DecodeScratch {
    matched_patterns: Vec<(i32, u32)>,
    schema_yearfrom: SchemaYears,
    conv_rows: Vec<ConvRow>,
    spec_tbl1: Vec<SpecTbl1>,
    spec_keep: Vec<usize>,
}

impl DecodeScratch {
    fn clear(&mut self) {
        self.matched_patterns.clear();
        self.schema_yearfrom.clear();
        self.conv_rows.clear();
        self.spec_tbl1.clear();
        self.spec_keep.clear();
    }

    fn bound_retained_capacity(&mut self) {
        if self.matched_patterns.capacity() > MAX_RETAINED_MATCHED_PATTERNS {
            self.matched_patterns = Vec::new();
        }
        if self.schema_yearfrom.capacity() > MAX_RETAINED_SCHEMA_PRIORITIES {
            self.schema_yearfrom = SchemaYears::default();
        }
        if self.conv_rows.capacity() > MAX_RETAINED_CONV_ROWS {
            self.conv_rows = Vec::new();
        }
        if self.spec_tbl1.capacity() > MAX_RETAINED_SPEC_TBL1 {
            self.spec_tbl1 = Vec::new();
        }
        if self.spec_keep.capacity() > MAX_RETAINED_SPEC_KEEP {
            self.spec_keep = Vec::new();
        }
    }

    fn reset_for_decode(&mut self) {
        self.clear();
        self.bound_retained_capacity();
    }
}

#[cfg(test)]
thread_local! {
    static DECODE_SCRATCH: RefCell<DecodeScratch> = RefCell::new(DecodeScratch::default());
}

#[cfg(test)]
struct DecodeScratchGuard {
    scratch: DecodeScratch,
}

#[cfg(test)]
impl DecodeScratchGuard {
    fn take() -> Self {
        let scratch = DECODE_SCRATCH
            .try_with(|slot| {
                slot.try_borrow_mut()
                    .map(|mut slot| std::mem::take(&mut *slot))
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        Self { scratch }
    }
}

#[cfg(test)]
impl std::ops::Deref for DecodeScratchGuard {
    type Target = DecodeScratch;

    fn deref(&self) -> &Self::Target {
        &self.scratch
    }
}

#[cfg(test)]
impl std::ops::DerefMut for DecodeScratchGuard {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.scratch
    }
}

#[cfg(test)]
impl Drop for DecodeScratchGuard {
    fn drop(&mut self) {
        self.scratch.clear();
        self.scratch.bound_retained_capacity();
        let _ = DECODE_SCRATCH.try_with(|slot| {
            if let Ok(mut slot) = slot.try_borrow_mut() {
                if slot.matched_patterns.capacity() < self.scratch.matched_patterns.capacity() {
                    slot.matched_patterns = std::mem::take(&mut self.scratch.matched_patterns);
                }
                if slot.schema_yearfrom.capacity() < self.scratch.schema_yearfrom.capacity() {
                    slot.schema_yearfrom = std::mem::take(&mut self.scratch.schema_yearfrom);
                }
                if slot.conv_rows.capacity() < self.scratch.conv_rows.capacity() {
                    slot.conv_rows = std::mem::take(&mut self.scratch.conv_rows);
                }
            }
        });
    }
}

pub(crate) const DEFAULT_MODEL_YEAR_SOURCE: &str = "***X*|Y";

const FIRST_STATIC_MODEL_YEAR: i32 = 1900;
const STATIC_MODEL_YEAR_COUNT: usize = 300;

const fn static_model_year_texts() -> [[u8; 4]; STATIC_MODEL_YEAR_COUNT] {
    let mut texts = [[0; 4]; STATIC_MODEL_YEAR_COUNT];
    let mut index = 0;
    while index < STATIC_MODEL_YEAR_COUNT {
        let year = FIRST_STATIC_MODEL_YEAR as usize + index;
        texts[index] = [
            b'0' + (year / 1000) as u8,
            b'0' + ((year / 100) % 10) as u8,
            b'0' + ((year / 10) % 10) as u8,
            b'0' + (year % 10) as u8,
        ];
        index += 1;
    }
    texts
}

static MODEL_YEAR_TEXTS: [[u8; 4]; STATIC_MODEL_YEAR_COUNT] = static_model_year_texts();

fn static_model_year_text(year: i32) -> Option<&'static str> {
    let index = usize::try_from(year.checked_sub(FIRST_STATIC_MODEL_YEAR)?).ok()?;
    let bytes = MODEL_YEAR_TEXTS.get(index)?;
    debug_assert!(bytes.is_ascii());
    // SAFETY: `static_model_year_texts()` emits only ASCII digits b'0'..=b'9'.
    Some(unsafe { std::str::from_utf8_unchecked(bytes) })
}

fn model_year_values(year: i32) -> (Cow<'static, str>, Cow<'static, str>) {
    if let Some(text) = static_model_year_text(year) {
        (Cow::Borrowed(text), Cow::Borrowed(text))
    } else {
        let text = year.to_string();
        (Cow::Owned(text.clone()), Cow::Owned(text))
    }
}

/// Stack-backed form of the at-most-14-byte VIN key used by the decode core.
pub(crate) struct VarKeys {
    bytes: [u8; 14],
    len: usize,
}

impl VarKeys {
    pub(crate) fn as_str(&self) -> &str {
        // SAFETY: `build_var_keys_stack` stores only ASCII bytes.
        unsafe { std::str::from_utf8_unchecked(&self.bytes[..self.len]) }
    }
}

pub(crate) fn build_var_keys_stack(vin: &str) -> VarKeys {
    let b = vin.as_bytes();
    let mut out = VarKeys {
        bytes: [0; 14],
        len: 0,
    };
    if b.len() <= 3 {
        return out;
    }
    let end = b.len().min(8);
    let first = &b[3..end];
    out.bytes[..first.len()].copy_from_slice(first);
    out.len = first.len();
    if b.len() > 9 {
        out.bytes[out.len] = b'|';
        out.len += 1;
        let end2 = b.len().min(17);
        let second = &b[9..end2];
        out.bytes[out.len..out.len + second.len()].copy_from_slice(second);
        out.len += second.len();
    }
    // Decode VINs are already sanitized to ASCII; this keeps `as_str` sound
    // for any other input.
    for byte in &mut out.bytes[..out.len] {
        if !byte.is_ascii() {
            *byte = b'&';
        }
    }
    out
}

/// `var_keys = vin[3..8] || ('|' || vin[9..17])` (1-based 4-8 and 10-17).
#[cfg(test)]
fn build_var_keys_reference(vin: &str) -> String {
    let b = vin.as_bytes();
    if b.len() <= 3 {
        return String::new();
    }
    let mut k = String::new();
    let end = b.len().min(8);
    k.push_str(&vin[3..end]);
    if b.len() > 9 {
        k.push('|');
        let end2 = b.len().min(17);
        k.push_str(&vin[9..end2]);
    }
    k
}

/// Run the decode core using caller-owned item storage and TLS scratch fallback.
///
/// The returned [`CoreResult`] always owns the supplied vector, cleared before
/// use. This lets a worker recycle its allocation without retaining database
/// references between calls.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_core_into<'a>(
    db: &'a Db,
    wmi: Option<&'a ArchivedWmi>,
    var_keys: &str,
    model_year: Option<i32>,
    model_year_source: &str,
    scan: &mut PatternScan,
    items: Vec<DecodingItem<'a>>,
) -> CoreResult<'a> {
    // Move owned scratch out instead of holding a RefCell borrow through the
    // decode. A nested decode therefore receives a fresh default scratch, and
    // the guard restores bounded capacity even while unwinding a panic.
    let mut scratch = DecodeScratchGuard::take();
    let wvs_rows = wmi.map_or(&[][..], |w| db.wmi_vinschema_for(w.id.to_native()));
    decode_core_into_with_scratch(
        db,
        wmi,
        wvs_rows,
        var_keys,
        model_year,
        model_year_source,
        &mut scan.storage,
        &mut scratch,
        items,
    )
}

/// Run the decode core reusing caller-owned scan and scratch storage directly
/// (no TLS lookup, `RefCell` borrow, `mem::take`, or drop glue per pass).
#[allow(clippy::too_many_arguments)]
pub(crate) fn decode_core_into_with_scratch<'a>(
    db: &'a Db,
    wmi: Option<&'a ArchivedWmi>,
    wvs_rows: &'a [crate::tables::ArchivedWmiVinSchema],
    var_keys: &str,
    model_year: Option<i32>,
    model_year_source: &str,
    scan: &mut PatternScanStorage,
    scratch: &mut DecodeScratch,
    mut items: Vec<DecodingItem<'a>>,
) -> CoreResult<'a> {
    items.clear();
    let Some(wmi) = wmi else {
        return CoreResult {
            items,
            wmi_found: false,
            defaults: None,
        };
    };
    let wmiid = wmi.id.to_native();
    scratch.reset_for_decode();

    // Pre-size for a typical decode (pattern matches + layered sources + specs +
    // defaults + the 6 corrections) so the hot push loops don't repeatedly realloc.
    items.reserve(96);

    // --- Pattern pass: collect matches, then order globally by Pattern.Id ASC.
    // Capture each year-eligible schema's `YearFrom` here (in slice order, first
    // wins) so the Pattern-source priority is one inline/map lookup per matched
    // pattern instead of rescanning `wmi_vinschema`. When a single schema with
    // `rows_sorted_by_id` matches, emit directly from its cached hit vector
    // without touching `matched_patterns` or sorting `(id, index)` pairs.
    enum HitState {
        Empty,
        Single {
            slot: usize,
            yearfrom: i32,
            has_lowercase: bool,
        },
        Multi {
            has_lowercase: bool,
        },
    }
    let mut hit_state = HitState::Empty;
    let mut prev_id = i32::MIN;
    let mut needs_sort = false;
    let mut has_formula = false;
    let patterns = db.patterns();
    let mut schema_resolver: Option<SchemaResolver<'a>> = None;
    for wvs in wvs_rows {
        if let Some(my) = model_year {
            if my < wvs.yearfrom.to_native() || my > wvs.yearto_or(2999) {
                continue;
            }
        }
        let sid = wvs.vinschemaid.to_native();
        let yearfrom = scratch
            .schema_yearfrom
            .get_or_insert(sid, wvs.yearfrom.to_native());
        let schemas = schema_resolver.get_or_insert_with(|| db.schema_resolver());
        let Some((vs, index)) = schemas.vinschema_and_pattern_index(sid) else {
            has_formula = true;
            continue;
        };
        if !index.formula_rows.is_empty() {
            has_formula = true;
        }
        if vs.tobeqced {
            continue;
        }
        // Year-independent, so the first pass to reach this schema pays for the
        // scan and any later pass replays its hit list (see [`PatternScan`]).
        let (slot, rows_sorted_by_id) = scan.hits_slot(db, sid, index, var_keys);
        let hits = scan.slot_hits(slot);
        if hits.is_empty() {
            continue;
        }
        let schema_has_lowercase = index.keys_has_lowercase;
        match hit_state {
            HitState::Empty if rows_sorted_by_id => {
                hit_state = HitState::Single {
                    slot,
                    yearfrom,
                    has_lowercase: schema_has_lowercase,
                };
            }
            HitState::Single {
                slot: first_slot,
                has_lowercase: first_has_lowercase,
                ..
            } => {
                let first_hits = scan.slot_hits(first_slot);
                scratch
                    .matched_patterns
                    .reserve(first_hits.len() + hits.len());
                for &packed in first_hits {
                    let id = patterns[(packed >> 7) as usize].id.to_native();
                    prev_id = id;
                    scratch.matched_patterns.push((id, packed));
                }
                for &packed in hits {
                    let id = patterns[(packed >> 7) as usize].id.to_native();
                    if id < prev_id {
                        needs_sort = true;
                    }
                    prev_id = id;
                    scratch.matched_patterns.push((id, packed));
                }
                hit_state = HitState::Multi {
                    has_lowercase: first_has_lowercase || schema_has_lowercase,
                };
            }
            HitState::Empty => {
                scratch.matched_patterns.reserve(hits.len());
                for &packed in hits {
                    let id = patterns[(packed >> 7) as usize].id.to_native();
                    if id < prev_id {
                        needs_sort = true;
                    }
                    prev_id = id;
                    scratch.matched_patterns.push((id, packed));
                }
                hit_state = HitState::Multi {
                    has_lowercase: schema_has_lowercase,
                };
            }
            HitState::Multi {
                has_lowercase: ref mut any_lower,
            } => {
                *any_lower |= schema_has_lowercase;
                scratch.matched_patterns.reserve(hits.len());
                for &packed in hits {
                    let id = patterns[(packed >> 7) as usize].id.to_native();
                    if id < prev_id {
                        needs_sort = true;
                    }
                    prev_id = id;
                    scratch.matched_patterns.push((id, packed));
                }
            }
        }
    }
    let (arena_bytes, arena_offsets) = db.arena_slices();
    let mut best_elem18: Option<usize> = None;
    match hit_state {
        HitState::Empty => {}
        HitState::Single {
            slot,
            yearfrom,
            has_lowercase,
        } => {
            let hits = scan.slot_hits(slot);
            items.reserve(hits.len());
            let base_len = items.len();
            let spare = items.spare_capacity_mut();
            debug_assert!(spare.len() >= hits.len());
            let mut written = 0usize;
            if has_lowercase {
                for &packed in hits {
                    let p = &patterns[(packed >> 7) as usize];
                    let used_mask = crate::matcher::unpack_used_mask((packed & 0x7F) as u8);
                    let keys =
                        uppercase_key(arena_str(arena_bytes, arena_offsets, p.keys.to_native()));
                    let attr = arena_str(arena_bytes, arena_offsets, p.attributeid.to_native());
                    let is_18 = p.elementid.to_native() == 18;
                    write_pattern_item_in_place(
                        &mut spare[written],
                        p,
                        wmiid,
                        yearfrom,
                        keys,
                        attr,
                        used_mask,
                    );
                    written += 1;
                    if is_18 {
                        // SAFETY: slots `0..written` were just initialized.
                        unsafe { items.set_len(base_len + written) };
                        update_best_elem18(&mut best_elem18, &items, base_len + written - 1);
                        break;
                    }
                }
            } else {
                for &packed in hits {
                    let p = &patterns[(packed >> 7) as usize];
                    let used_mask = crate::matcher::unpack_used_mask((packed & 0x7F) as u8);
                    let keys =
                        Cow::Borrowed(arena_str(arena_bytes, arena_offsets, p.keys.to_native()));
                    let attr = arena_str(arena_bytes, arena_offsets, p.attributeid.to_native());
                    let is_18 = p.elementid.to_native() == 18;
                    write_pattern_item_in_place(
                        &mut spare[written],
                        p,
                        wmiid,
                        yearfrom,
                        keys,
                        attr,
                        used_mask,
                    );
                    let slot_idx = written;
                    written += 1;
                    if is_18 {
                        let abs_idx = base_len + slot_idx;
                        match best_elem18 {
                            None => {
                                best_elem18 = Some(abs_idx);
                            }
                            Some(bi) if bi >= base_len => {
                                // SAFETY: `spare[slot_idx]` and `spare[bi - base_len]` were initialized.
                                let cur = unsafe { spare[slot_idx].assume_init_ref() };
                                let best = unsafe { spare[bi - base_len].assume_init_ref() };
                                if is_better_elem18(cur, abs_idx, best, bi) {
                                    best_elem18 = Some(abs_idx);
                                }
                            }
                            Some(_) => {
                                // SAFETY: slots `0..written` were just initialized.
                                unsafe { items.set_len(base_len + written) };
                                update_best_elem18(&mut best_elem18, &items, abs_idx);
                                break;
                            }
                        }
                    }
                }
            }
            // If we broke out early for elem 18, finish remaining rows safely.
            if written < hits.len() {
                for &packed in &hits[written..] {
                    let p = &patterns[(packed >> 7) as usize];
                    let used_mask = crate::matcher::unpack_used_mask((packed & 0x7F) as u8);
                    let raw_keys = arena_str(arena_bytes, arena_offsets, p.keys.to_native());
                    let keys = if has_lowercase {
                        uppercase_key(raw_keys)
                    } else {
                        Cow::Borrowed(raw_keys)
                    };
                    let i = items.len();
                    items.push(pattern_item_arena(
                        arena_bytes,
                        arena_offsets,
                        p,
                        wmiid,
                        yearfrom,
                        keys,
                        used_mask,
                    ));
                    if items[i].element_id == 18 {
                        update_best_elem18(&mut best_elem18, &items, i);
                    }
                }
            } else {
                // SAFETY: `spare[..written]` were all initialized and `hits.len() <= spare.len()`.
                unsafe { items.set_len(base_len + written) };
            }
        }
        HitState::Multi { has_lowercase } => {
            // Pattern ids are unique, so the order is total — no need for a
            // stable sort (which allocates a scratch buffer), and skip sorting
            // when already ascending.
            if needs_sort {
                scratch.matched_patterns.sort_unstable_by_key(|&(id, _)| id);
            }
            items.reserve(scratch.matched_patterns.len());
            let base_len = items.len();
            let spare = items.spare_capacity_mut();
            debug_assert!(spare.len() >= scratch.matched_patterns.len());
            let mut written = 0usize;
            if has_lowercase {
                for &(_, packed) in &scratch.matched_patterns {
                    let p = &patterns[(packed >> 7) as usize];
                    let used_mask = crate::matcher::unpack_used_mask((packed & 0x7F) as u8);
                    let priority = scratch
                        .schema_yearfrom
                        .get(p.vinschemaid.to_native())
                        .unwrap_or(0);
                    let keys =
                        uppercase_key(arena_str(arena_bytes, arena_offsets, p.keys.to_native()));
                    let attr = arena_str(arena_bytes, arena_offsets, p.attributeid.to_native());
                    let is_18 = p.elementid.to_native() == 18;
                    write_pattern_item_in_place(
                        &mut spare[written],
                        p,
                        wmiid,
                        priority,
                        keys,
                        attr,
                        used_mask,
                    );
                    let slot_idx = written;
                    written += 1;
                    if is_18 {
                        let abs_idx = base_len + slot_idx;
                        match best_elem18 {
                            None => best_elem18 = Some(abs_idx),
                            Some(bi) if bi >= base_len => {
                                // SAFETY: both slots were just initialized.
                                let cur = unsafe { spare[slot_idx].assume_init_ref() };
                                let best = unsafe { spare[bi - base_len].assume_init_ref() };
                                if is_better_elem18(cur, abs_idx, best, bi) {
                                    best_elem18 = Some(abs_idx);
                                }
                            }
                            Some(_) => {
                                // SAFETY: slots `0..written` were initialized.
                                unsafe { items.set_len(base_len + written) };
                                update_best_elem18(&mut best_elem18, &items, abs_idx);
                                break;
                            }
                        }
                    }
                }
            } else {
                for &(_, packed) in &scratch.matched_patterns {
                    let p = &patterns[(packed >> 7) as usize];
                    let used_mask = crate::matcher::unpack_used_mask((packed & 0x7F) as u8);
                    let priority = scratch
                        .schema_yearfrom
                        .get(p.vinschemaid.to_native())
                        .unwrap_or(0);
                    let keys =
                        Cow::Borrowed(arena_str(arena_bytes, arena_offsets, p.keys.to_native()));
                    let attr = arena_str(arena_bytes, arena_offsets, p.attributeid.to_native());
                    let is_18 = p.elementid.to_native() == 18;
                    write_pattern_item_in_place(
                        &mut spare[written],
                        p,
                        wmiid,
                        priority,
                        keys,
                        attr,
                        used_mask,
                    );
                    let slot_idx = written;
                    written += 1;
                    if is_18 {
                        let abs_idx = base_len + slot_idx;
                        match best_elem18 {
                            None => best_elem18 = Some(abs_idx),
                            Some(bi) if bi >= base_len => {
                                // SAFETY: both slots were just initialized.
                                let cur = unsafe { spare[slot_idx].assume_init_ref() };
                                let best = unsafe { spare[bi - base_len].assume_init_ref() };
                                if is_better_elem18(cur, abs_idx, best, bi) {
                                    best_elem18 = Some(abs_idx);
                                }
                            }
                            Some(_) => {
                                // SAFETY: slots `0..written` were initialized.
                                unsafe { items.set_len(base_len + written) };
                                update_best_elem18(&mut best_elem18, &items, abs_idx);
                                break;
                            }
                        }
                    }
                }
            }
            if written < scratch.matched_patterns.len() {
                for &(_, packed) in &scratch.matched_patterns[written..] {
                    let p = &patterns[(packed >> 7) as usize];
                    let used_mask = crate::matcher::unpack_used_mask((packed & 0x7F) as u8);
                    let priority = scratch
                        .schema_yearfrom
                        .get(p.vinschemaid.to_native())
                        .unwrap_or(0);
                    let raw_keys = arena_str(arena_bytes, arena_offsets, p.keys.to_native());
                    let keys = if has_lowercase {
                        uppercase_key(raw_keys)
                    } else {
                        Cow::Borrowed(raw_keys)
                    };
                    let i = items.len();
                    items.push(pattern_item_arena(
                        arena_bytes,
                        arena_offsets,
                        p,
                        wmiid,
                        priority,
                        keys,
                        used_mask,
                    ));
                    if items[i].element_id == 18 {
                        update_best_elem18(&mut best_elem18, &items, i);
                    }
                }
            } else {
                // SAFETY: `spare[..written]` were all initialized.
                unsafe { items.set_len(base_len + written) };
            }
        }
    }

    // --- (a) EngineModelPattern (priority 50).
    if let Some(idx) = best_elem18 {
        let trimmed = items[idx].attribute_id.trim();
        let mut stack_buf = [0u8; 64];
        let heap_norm;
        let em_name: &str = if trimmed.len() <= stack_buf.len() && trimmed.is_ascii() {
            for (dst, &src) in stack_buf[..trimmed.len()]
                .iter_mut()
                .zip(trimmed.as_bytes())
            {
                *dst = src.to_ascii_lowercase();
            }
            // SAFETY: ASCII bytes lowercased with `to_ascii_lowercase` remain valid UTF-8.
            unsafe { std::str::from_utf8_unchecked(&stack_buf[..trimmed.len()]) }
        } else {
            heap_norm = trimmed.to_ascii_lowercase();
            &heap_norm
        };
        let keys = items[idx].keys.clone();
        let pattern_id = items[idx].pattern_id;
        let vin_schema_id = items[idx].vin_schema_id;
        let used_mask = items[idx].used_mask;
        if let Some(em) = db.enginemodel_by_norm(em_name) {
            for child in db.enginemodelpatterns_for(em.id.to_native()) {
                items.push(DecodingItem {
                    created_on: child.createdon_key.to_native(),
                    pattern_id,
                    keys: keys.clone(),
                    vin_schema_id,
                    wmi_id: wmiid,
                    element_id: child.elementid.to_native(),
                    attribute_id: Cow::Borrowed(db.s(child.attributeid.to_native())),
                    value: Cow::Borrowed("XXX"),
                    source: Cow::Borrowed("EngineModelPattern"),
                    priority: 50,
                    to_be_qced: false,
                    source_kind: SourceKind::Pattern,
                    used_mask,
                });
            }
        }
    }

    let strings = db.wmi_strings(wmi);
    let wmi_upper = Cow::Borrowed(strings.wmi.as_str());

    // --- (b) VehType 39 (priority 100).
    if let Some((id, name)) = &strings.vehicle {
        items.push(DecodingItem {
            created_on: wmi.createdon_key.to_native(),
            pattern_id: NULL_I32,
            keys: wmi_upper.clone(),
            vin_schema_id: NULL_I32,
            wmi_id: wmiid,
            element_id: 39,
            attribute_id: Cow::Borrowed(id.as_str()),
            value: Cow::Borrowed(name.as_str()),
            source: Cow::Borrowed("VehType"),
            priority: 100,
            to_be_qced: false,
            source_kind: SourceKind::Other,
            used_mask: 0,
        });
    }

    // --- (c)/(d) Manufacturer Name 27 and Id 157 (priority 100).
    if let Some((id, name)) = &strings.manufacturer {
        items.push(DecodingItem {
            created_on: NULL_I64,
            pattern_id: NULL_I32,
            keys: wmi_upper.clone(),
            vin_schema_id: NULL_I32,
            wmi_id: wmiid,
            element_id: 27,
            attribute_id: Cow::Borrowed(id.as_str()),
            value: Cow::Borrowed(name.as_str()),
            source: Cow::Borrowed("Manu. Name"),
            priority: 100,
            to_be_qced: false,
            source_kind: SourceKind::Other,
            used_mask: 0,
        });
        items.push(DecodingItem {
            created_on: NULL_I64,
            pattern_id: NULL_I32,
            keys: wmi_upper,
            vin_schema_id: NULL_I32,
            wmi_id: wmiid,
            element_id: 157,
            attribute_id: Cow::Borrowed(id.as_str()),
            value: Cow::Borrowed(id.as_str()),
            source: Cow::Borrowed("Manu. Id"),
            priority: 100,
            to_be_qced: false,
            source_kind: SourceKind::Other,
            used_mask: 0,
        });
    }

    // --- (e) ModelYear 29 (priority 100).
    if let Some(my) = model_year {
        let (attribute_id, value) = model_year_values(my);
        items.push(DecodingItem {
            created_on: NULL_I64,
            pattern_id: NULL_I32,
            keys: if crate::simd::eq_bytes_7(model_year_source, b"***X*|Y") {
                Cow::Borrowed(DEFAULT_MODEL_YEAR_SOURCE)
            } else {
                Cow::Owned(model_year_source.to_string())
            },
            vin_schema_id: NULL_I32,
            wmi_id: NULL_I32,
            element_id: 29,
            attribute_id,
            value,
            source: Cow::Borrowed("ModelYear"),
            priority: 100,
            to_be_qced: false,
            source_kind: SourceKind::Other,
            used_mask: 0,
        });
    }

    // --- Formula Pattern (priority 100): patterns whose keys carry `#` digit
    // placeholders; the matched VIN digits become the value directly.
    if has_formula {
        if let Some(ref schemas) = schema_resolver {
            append_formula_patterns(
                db, &mut items, wvs_rows, patterns, schemas, var_keys, model_year,
            );
        }
    }

    // --- Dedup (once), capturing presence bits and elem 28/39 indices.
    let mut dedup = dedup_per_element(&mut items);

    // --- Make 26 (post-dedup, never re-deduped).
    if append_make(
        db,
        &mut items,
        wmiid,
        db.s(wmi.wmi.to_native()),
        wmi.createdon_key.to_native(),
        &strings.makes,
        dedup.elem28_idx,
    ) {
        dedup.present_bits[0] |= 1u64 << 26;
    }

    // --- Conversion (priority 100): derive sibling elements via vpic.conversion.
    append_conversions(
        db,
        &mut items,
        &mut scratch.conv_rows,
        &dedup.present_bits,
        dedup.has_other,
    );

    // --- Vehicle Specs (priority -100): make/model/year/vehicletype matching.
    let veh_type = append_vehicle_specs_with_keys(
        db,
        &mut items,
        &strings.spec_makes,
        model_year,
        dedup.elem39_idx,
        dedup.elem28_idx,
        &mut scratch.spec_tbl1,
        &mut scratch.spec_keep,
    );

    // --- DefaultValue (priority 10).
    let defaults = if db.defaults_independent() {
        veh_type
    } else {
        append_default_values(db, &mut items);
        None
    };

    CoreResult {
        items,
        wmi_found: true,
        defaults,
    }
}

/// Formula Pattern insert (port of `spvindecode_core` L150-173). `formulaKeys`
/// is `var_keys` with every digit replaced by `#`; a pattern qualifies when its
/// `keys` contain a `#`, its element is not in {26,27,29,39}, and `formulaKeys
/// LIKE replace(keys,'*','_')||'%'`. The emitted value is the slice of
/// `var_keys` spanning the pattern's first-to-last `#`. No Decode/IsPrivate/
/// TobeQCed/PublicAvailability filtering (only `INNER JOIN Element`).
fn append_formula_patterns<'a>(
    db: &'a Db,
    items: &mut Vec<DecodingItem<'a>>,
    wvs_rows: &'a [ArchivedWmiVinSchema],
    patterns: &'a [ArchivedPattern],
    schemas: &SchemaResolver<'a>,
    var_keys: &str,
    model_year: Option<i32>,
) {
    let mut fk_stack = [0u8; 32];
    let mut fk_heap: Vec<u8> = Vec::new();
    let mut fk_ready = false;
    let mut seen_inline = [0i32; 8];
    let mut seen_len = 0usize;
    let mut seen_overflow: IntSet<i32> = IntSet::default();
    for wvs in wvs_rows {
        if let Some(my) = model_year {
            if my < wvs.yearfrom.to_native() || my > wvs.yearto_or(2999) {
                continue;
            }
        }
        let vsid = wvs.vinschemaid.to_native();
        let index = schemas.pattern_index(vsid);
        let rows = index
            .map(|index| index.formula_rows.as_slice())
            .unwrap_or(&[]);
        // Formula patterns do not require a VinSchema row. Preserve that join
        // behavior for orphan schema ids, which have no slot in the lazy index.
        let unindexed = if index.is_none() {
            db.patterns_for(vsid)
        } else {
            &[]
        };
        if rows.is_empty() && unindexed.is_empty() {
            continue;
        }
        if seen_inline[..seen_len].contains(&vsid) {
            continue;
        }
        if seen_len < seen_inline.len() {
            seen_inline[seen_len] = vsid;
            seen_len += 1;
        } else if !seen_overflow.insert(vsid) {
            continue;
        }
        for p in rows.iter().map(|&i| &patterns[i as usize]).chain(unindexed) {
            if matches!(p.elementid.to_native(), 26 | 27 | 29 | 39) {
                continue;
            }
            let keys = db.s(p.keys.to_native());
            if !keys.contains('#') {
                continue;
            }
            if db.element_by_id(p.elementid.to_native()).is_none() {
                continue;
            }
            // Most schemas have no formula rows. Build the substituted VIN
            // only when a surviving formula actually needs to match it.
            let fk = if var_keys.len() <= fk_stack.len() {
                if !fk_ready {
                    for (dst, b) in fk_stack.iter_mut().zip(var_keys.bytes()) {
                        *dst = if b.is_ascii_digit() { b'#' } else { b };
                    }
                    fk_ready = true;
                }
                &fk_stack[..var_keys.len()]
            } else {
                if !fk_ready {
                    fk_heap.reserve(var_keys.len());
                    fk_heap.extend(
                        var_keys
                            .bytes()
                            .map(|b| if b.is_ascii_digit() { b'#' } else { b }),
                    );
                    fk_ready = true;
                }
                fk_heap.as_slice()
            };
            if !like_match(fk, keys.as_bytes()) {
                continue;
            }
            items.push(DecodingItem {
                created_on: p.createdon_key.to_native(),
                pattern_id: p.id.to_native(),
                keys: Cow::Borrowed(keys),
                vin_schema_id: vsid,
                wmi_id: NULL_I32,
                element_id: p.elementid.to_native(),
                attribute_id: Cow::Borrowed(db.s(p.attributeid.to_native())),
                value: formula_value(var_keys, keys),
                source: Cow::Borrowed("Formula Pattern"),
                priority: 100,
                to_be_qced: false,
                source_kind: SourceKind::Pattern,
                used_mask: USED_MASK_UNKNOWN,
            });
        }
    }
}

const ASCII_1: [u8; 128] = {
    let mut table = [0u8; 128];
    let mut i = 0;
    while i < 128 {
        table[i] = i as u8;
        i += 1;
    }
    table
};

const DECIMAL_PAIRS: &[u8; 200] = b"\
0001020304050607080910111213141516171819\
2021222324252627282930313233343536373839\
4041424344454647484950515253545556575859\
6061626364656667686970717273747576777879\
8081828384858687888990919293949596979899";

/// `SUBSTRING(var_keys, STRPOS(keys,'#'), last_hash - first_hash + 1)` — the
/// slice of `var_keys` covering the pattern's first-to-last `#` (1-based, port
/// of the L163 STRPOS/REVERSE expression).
fn formula_value(var_keys: &str, keys: &str) -> Cow<'static, str> {
    let kb = keys.as_bytes();
    let (Some(first), Some(last)) = (
        kb.iter().position(|&c| c == b'#'),
        kb.iter().rposition(|&c| c == b'#'),
    ) else {
        return Cow::Borrowed("");
    };
    let vb = var_keys.as_bytes();
    if first >= vb.len() {
        return Cow::Borrowed("");
    }
    let end = (last + 1).min(vb.len());
    let slice = &vb[first..end];
    if slice.len() == 1 && slice[0] < 128 {
        let i = usize::from(slice[0]);
        // SAFETY: ASCII_1[i] == i < 128 is valid 1-byte UTF-8.
        return Cow::Borrowed(unsafe { std::str::from_utf8_unchecked(&ASCII_1[i..i + 1]) });
    }
    if slice.len() == 2 && slice[0].is_ascii_digit() && slice[1].is_ascii_digit() {
        let idx = (usize::from(slice[0] - b'0') * 10 + usize::from(slice[1] - b'0')) * 2;
        // SAFETY: DECIMAL_PAIRS contains only ASCII digits.
        return Cow::Borrowed(unsafe {
            std::str::from_utf8_unchecked(&DECIMAL_PAIRS[idx..idx + 2])
        });
    }
    Cow::Owned(String::from_utf8_lossy(slice).into_owned())
}

/// Update the best element-18 item index by (Priority DESC, CreatedOn DESC, id DESC).
#[inline(always)]
fn is_better_elem18(it: &DecodingItem, i: usize, cur: &DecodingItem, b: usize) -> bool {
    it.priority > cur.priority
        || (it.priority == cur.priority
            && created_desc_nulls_first(it.created_on, cur.created_on) == Ordering::Less)
        || (it.priority == cur.priority && it.created_on == cur.created_on && i > b)
}

#[inline]
fn update_best_elem18(best: &mut Option<usize>, items: &[DecodingItem], i: usize) {
    match *best {
        None => *best = Some(i),
        Some(b) => {
            if is_better_elem18(&items[i], i, &items[b], b) {
                *best = Some(i);
            }
        }
    }
}

/// CreatedOn DESC with NULLs first (i.e. `Less` == ranks earlier / wins).
fn created_desc_nulls_first(a: i64, b: i64) -> Ordering {
    match (a == NULL_I64, b == NULL_I64) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => b.cmp(&a),
    }
}

/// Key length ignoring `*`, the third rung of [`dedup_cmp`]. `cover` reproduces
/// the same grouping, so both must count identically — hence one function.
#[inline]
pub(crate) fn len_no_star(keys: &str) -> usize {
    keys.bytes()
        .filter(|&b| b != b'*' && (b & 0xC0) != 0x80)
        .count()
}

/// Compare two keys as if their `[`/`]` were stripped, without allocating.
/// Keys are ASCII, so byte order matches `str`'s lexicographic ordering — this
/// is equivalent to `keys_no_brackets(a).cmp(&keys_no_brackets(b))`.
fn cmp_keys_no_brackets(a: &str, b: &str) -> Ordering {
    let ai = a.bytes().filter(|&c| c != b'[' && c != b']');
    let bi = b.bytes().filter(|&c| c != b'[' && c != b']');
    ai.cmp(bi)
}

struct DedupSummary {
    present_bits: [u64; 4],
    has_other: bool,
    elem28_idx: Option<usize>,
    elem39_idx: Option<usize>,
}

/// RANK dedup: keep the best item per non-exempt element id, returning
/// presence bits and the post-dedup positions of elements 28 and 39.
fn dedup_per_element(items: &mut Vec<DecodingItem>) -> DedupSummary {
    let mut best = ElementIndex::default();
    let mut present_bits = [0u64; 4];
    let mut has_other = false;
    let mut any_dup = false;
    let n = items.len();
    let use_keep_bits = n <= 256;
    let mut keep = [0u64; 4];

    for (i, it) in items.iter().enumerate() {
        let elem = it.element_id;
        if let Some(word) = present_bits.get_mut(elem as usize / 64) {
            *word |= 1u64 << (elem as u32 % 64);
        } else {
            has_other = true;
        }
        if is_exempt(elem) {
            if use_keep_bits {
                keep[i >> 6] |= 1u64 << (i & 63);
            }
            continue;
        }
        if use_keep_bits {
            match best.insert_inline(elem, i) {
                None => {
                    keep[i >> 6] |= 1u64 << (i & 63);
                }
                Some(b) => {
                    any_dup = true;
                    if dedup_cmp(it, i, &items[b], b) == Ordering::Less {
                        best.replace_inline(elem, i);
                        keep[b >> 6] &= !(1u64 << (b & 63));
                        keep[i >> 6] |= 1u64 << (i & 63);
                    }
                }
            }
        } else {
            match best.get(&elem) {
                None => {
                    best.insert(elem, i);
                }
                Some(b) => {
                    any_dup = true;
                    if dedup_cmp(it, i, &items[b], b) == Ordering::Less {
                        best.insert(elem, i);
                    }
                }
            }
        }
    }

    let mut elem28_idx = None;
    let mut elem39_idx = None;
    if !any_dup {
        if (present_bits[0] & ((1u64 << 28) | (1u64 << 39))) != 0 {
            elem28_idx = best.get(&28);
            elem39_idx = best.get(&39);
        }
        return DedupSummary {
            present_bits,
            has_other,
            elem28_idx,
            elem39_idx,
        };
    }

    let mut idx = 0usize;
    let mut out = 0usize;
    if use_keep_bits {
        items.retain(|it| {
            let i = idx;
            idx += 1;
            let k = (keep[i >> 6] & (1u64 << (i & 63))) != 0;
            if k {
                if it.element_id == 28 {
                    elem28_idx = Some(out);
                } else if it.element_id == 39 {
                    elem39_idx = Some(out);
                }
                out += 1;
            }
            k
        });
    } else {
        items.retain(|it| {
            let i = idx;
            idx += 1;
            let k = is_exempt(it.element_id) || best.get(&it.element_id) == Some(i);
            if k {
                if it.element_id == 28 {
                    elem28_idx = Some(out);
                } else if it.element_id == 39 {
                    elem39_idx = Some(out);
                }
                out += 1;
            }
            k
        });
    }
    DedupSummary {
        present_bits,
        has_other,
        elem28_idx,
        elem39_idx,
    }
}

/// Dedup comparator: Priority DESC, CreatedOn DESC (NULLS FIRST), len_no_star
/// ASC, keys_no_brackets ASC, synthetic id (insertion order) ASC.
fn dedup_cmp(a: &DecodingItem, ai: usize, b: &DecodingItem, bi: usize) -> Ordering {
    b.priority
        .cmp(&a.priority)
        .then_with(|| created_desc_nulls_first(a.created_on, b.created_on))
        .then_with(|| len_no_star(&a.keys).cmp(&len_no_star(&b.keys)))
        .then_with(|| cmp_keys_no_brackets(&a.keys, &b.keys))
        .then_with(|| ai.cmp(&bi))
}

/// Make (element 26): pattern-model join (priority 1000), else single-WMI make.
/// Returns `true` if a Make item was emitted.
fn append_make<'a>(
    db: &'a Db,
    items: &mut Vec<DecodingItem<'a>>,
    wmiid: i32,
    var_wmi: &'a str,
    wmi_created: i64,
    distinct_makeids: &[i32],
    elem28_idx: Option<usize>,
) -> bool {
    let model_item = elem28_idx.map(|i| {
        let it = &items[i];
        let used_mask = if matches!(
            it.source_kind,
            SourceKind::Pattern | SourceKind::PatternModel
        ) {
            it.used_mask
        } else {
            USED_MASK_UNKNOWN
        };
        (
            it.attribute_id.clone(),
            it.pattern_id,
            it.keys.clone(),
            it.vin_schema_id,
            used_mask,
        )
    });

    if let Some((model_attr, pattern_id, keys, vin_schema_id, used_mask)) = model_item {
        let mut emitted = false;
        if let Some(modelid) = crate::resolve::parse_id(&model_attr) {
            for mm in db.makes_for_model(modelid) {
                let (makeid, name) = db.make_text(mm.makeid.to_native());
                items.push(DecodingItem {
                    created_on: NULL_I64,
                    pattern_id,
                    keys: keys.clone(),
                    vin_schema_id,
                    wmi_id: NULL_I32,
                    element_id: 26,
                    attribute_id: makeid,
                    value: name,
                    source: Cow::Borrowed("pattern - model"),
                    priority: 1000,
                    to_be_qced: false,
                    source_kind: SourceKind::PatternModel,
                    used_mask,
                });
                emitted = true;
            }
        }
        emitted
    } else if distinct_makeids.len() == 1 {
        // single distinct public make via wmi_make
        let (makeid, name) = db.make_text(distinct_makeids[0]);
        items.push(DecodingItem {
            created_on: wmi_created,
            pattern_id: NULL_I32,
            keys: Cow::Borrowed(var_wmi),
            vin_schema_id: NULL_I32,
            wmi_id: wmiid,
            element_id: 26,
            attribute_id: makeid,
            value: name,
            source: Cow::Borrowed("Make"),
            priority: -100,
            to_be_qced: false,
            source_kind: SourceKind::Other,
            used_mask: 0,
        });
        true
    } else {
        false
    }
}

/// Conversion (priority 100): the `vpic.conversion` cursor loop. For each decoded
/// item whose `ElementId` is a conversion `FromElementId`, evaluate the formula
/// (`#x#` = the item's `AttributeId`) and emit the `ToElementId` — but only when
/// that target is not already present for this pass. The cursor order
/// (Priority DESC, CreatedOn DESC NULLS FIRST, conversion id ASC) decides which
/// source wins when several would produce the same target.
fn append_conversions<'a>(
    db: &'a Db,
    items: &mut Vec<DecodingItem<'a>>,
    rows: &mut Vec<ConvRow>,
    present_bits: &[u64; 4],
    has_other: bool,
) {
    // Snapshot the cursor rows before any insert (PostgreSQL evaluates the FOR
    // query once, so conversion-derived items never spawn further conversions).
    let sources = db.conversion_sources();
    if !(has_other && sources.has_other()) && !sources.intersects_bits(present_bits) {
        return;
    }
    rows.clear();
    for (item_idx, it) in items.iter().enumerate() {
        if !sources.contains(&it.element_id) {
            continue;
        }
        for c in db.conversions_from(it.element_id) {
            rows.push(ConvRow {
                item_idx,
                priority: it.priority,
                created_on: it.created_on,
                conv_id: c.id.to_native(),
                to_elem: c.toelementid.to_native(),
                formula_id: c.formula.to_native(),
            });
        }
    }
    if rows.is_empty() {
        return;
    }
    if rows.len() > 1 {
        rows.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then(created_desc_nulls_first(a.created_on, b.created_on))
                .then(a.conv_id.cmp(&b.conv_id))
        });
    }

    let mut present: ElementSet = if has_other {
        items.iter().map(|it| it.element_id).collect()
    } else {
        ElementSet::from_bits(*present_bits)
    };
    for r in rows.iter() {
        if !present.insert(r.to_elem) {
            continue;
        }
        let src = &items[r.item_idx];
        let keys = src.keys.clone();
        let pattern_id = src.pattern_id;
        let vin_schema_id = src.vin_schema_id;
        let wmi_id = src.wmi_id;
        let used_mask = if matches!(
            src.source_kind,
            SourceKind::Pattern | SourceKind::PatternModel
        ) {
            src.used_mask
        } else {
            USED_MASK_UNKNOWN
        };
        let (result, source) = db.eval_conversion(r.conv_id, r.formula_id, &src.attribute_id);
        items.push(DecodingItem {
            created_on: NULL_I64,
            pattern_id,
            keys,
            vin_schema_id,
            wmi_id,
            element_id: r.to_elem,
            attribute_id: result.clone(),
            value: result,
            source,
            priority: 100,
            to_be_qced: false,
            source_kind: SourceKind::Dynamic,
            used_mask,
        });
    }
}

/// Element ids that never block a non-key spec in STEP 3 even when already
/// decoded (the proc's `ElementId NOT IN (1,114,...)` carve-out — note it
/// includes element 1, unlike the dedup-exempt list).
const SPEC_EXEMPT: [i32; 9] = [1, 114, 121, 129, 150, 154, 155, 169, 186];
const SPEC_EXEMPT_MASK: [u64; 4] = {
    let mut mask = [0u64; 4];
    let mut i = 0;
    while i < SPEC_EXEMPT.len() {
        let e = SPEC_EXEMPT[i];
        assert!(e >= 0 && e < 256);
        let u = e as usize;
        mask[u / 64] |= 1u64 << (u % 64);
        i += 1;
    }
    mask
};

struct ItemElementIndex {
    present: ElementSet,
    use_links: bool,
    head: [MaybeUninit<u16>; 256],
    next: [MaybeUninit<u16>; 256],
}

impl ItemElementIndex {
    /// Initialize `dst` in place without constructing a 1,088-byte value on the
    /// stack and copying it into `Option<ItemElementIndex>`.
    fn build_into<'a>(dst: &'a mut MaybeUninit<Self>, items: &[DecodingItem]) -> &'a Self {
        let use_links = items.len() <= 256;
        let base = dst.as_mut_ptr();
        // SAFETY: `present` and `use_links` are initialized before returning
        // `&Self`. `head[e]` is initialized whenever bit `e` is set in `present`
        // and `use_links` is true; `next[i]` is initialized before `head[e]`
        // points to `i`.
        unsafe {
            let present_ptr = std::ptr::addr_of_mut!((*base).present);
            present_ptr.write(ElementSet::default());
            std::ptr::addr_of_mut!((*base).use_links).write(use_links);
            let head_ptr = std::ptr::addr_of_mut!((*base).head).cast::<u16>();
            let next_ptr = std::ptr::addr_of_mut!((*base).next).cast::<u16>();
            let present = &mut *present_ptr;
            for (i, it) in items.iter().enumerate() {
                let elem = it.element_id;
                let fresh = present.insert(elem);
                if use_links {
                    if let Ok(e) = usize::try_from(elem) {
                        if e < 256 {
                            let prev = if fresh {
                                u16::MAX
                            } else {
                                head_ptr.add(e).read()
                            };
                            next_ptr.add(i).write(prev);
                            head_ptr.add(e).write(i as u16);
                        }
                    }
                }
            }
            dst.assume_init_ref()
        }
    }

    #[inline]
    fn head_of(&self, elem_id: i32) -> Option<u16> {
        if self.use_links && (0..256).contains(&elem_id) && self.present.contains(&elem_id) {
            // SAFETY: `present.contains(&elem_id)` holds for an inline id while
            // `use_links` is true, so `head[elem_id]` was initialized in `build`.
            Some(unsafe { self.head[elem_id as usize].assume_init() })
        } else {
            None
        }
    }

    #[inline]
    fn matches_all_keys(
        &self,
        db: &Db,
        items: &[DecodingItem],
        sp: &crate::db::CompiledVSpecPattern,
    ) -> bool {
        if !self.present.contains_mask(&sp.key_elem_mask) {
            return false;
        }
        if sp.distinct_key_elements {
            for &(elem_id, attr_id) in &*sp.keys {
                let attr = db.s(attr_id);
                let found = if let Some(mut cur) = self.head_of(elem_id) {
                    let mut hit = false;
                    while cur != u16::MAX {
                        let i = cur as usize;
                        if items[i].attribute_id.eq_ignore_ascii_case(attr) {
                            hit = true;
                            break;
                        }
                        // SAFETY: every link reachable from an initialized `head`
                        // slot was written to `next[i]` before `head` pointed to `i`.
                        cur = unsafe { self.next[i].assume_init() };
                    }
                    hit
                } else if self.use_links && (0..256).contains(&elem_id) {
                    false
                } else {
                    items.iter().any(|it| {
                        it.element_id == elem_id && it.attribute_id.eq_ignore_ascii_case(attr)
                    })
                };
                if !found {
                    return false;
                }
            }
            return true;
        }
        // Duplicate key element ids: preserve exact `cntTotal == matched.len()`
        // semantics — every key must match >=1 item, and no item may be matched
        // by more than one key.
        if self.use_links {
            let mut matched_bits = [0u64; 4];
            for &(elem_id, attr_id) in &*sp.keys {
                let attr = db.s(attr_id);
                let mut matched_any = false;
                if (0..256).contains(&elem_id) {
                    if let Some(mut cur) = self.head_of(elem_id) {
                        while cur != u16::MAX {
                            let i = cur as usize;
                            if items[i].attribute_id.eq_ignore_ascii_case(attr) {
                                let bit = 1u64 << (i & 63);
                                let word = &mut matched_bits[i >> 6];
                                if *word & bit != 0 {
                                    return false;
                                }
                                *word |= bit;
                                matched_any = true;
                            }
                            // SAFETY: every link reachable from an initialized `head`
                            // slot was written to `next[i]` before `head` pointed to `i`.
                            cur = unsafe { self.next[i].assume_init() };
                        }
                    }
                } else {
                    for (i, it) in items.iter().enumerate() {
                        if it.element_id == elem_id && it.attribute_id.eq_ignore_ascii_case(attr) {
                            let bit = 1u64 << (i & 63);
                            let word = &mut matched_bits[i >> 6];
                            if *word & bit != 0 {
                                return false;
                            }
                            *word |= bit;
                            matched_any = true;
                        }
                    }
                }
                if !matched_any {
                    return false;
                }
            }
            true
        } else {
            let mut matched: IntSet<usize> = IntSet::default();
            for &(elem_id, attr_id) in &*sp.keys {
                let attr = db.s(attr_id);
                let mut matched_any = false;
                for (i, it) in items.iter().enumerate() {
                    if it.element_id == elem_id && it.attribute_id.eq_ignore_ascii_case(attr) {
                        if !matched.insert(i) {
                            return false;
                        }
                        matched_any = true;
                    }
                }
                if !matched_any {
                    return false;
                }
            }
            true
        }
    }
}

/// Vehicle Specs (priority -100): the `spvindecode_core` spec sub-pass.
///
/// Runs once per pass after Conversion (only when a WMI was found). Selects
/// candidate `VSpecSchemaPattern`s by make/vehicletype/model/year, keeps only
/// those whose every `IsKey` pattern matches a decoded item of this pass, then
/// emits each non-key spec attribute for an element not already decoded
/// (modulo [`SPEC_EXEMPT`]), deduped to one row per element by latest ChangedOn.
///
/// Returns the parsed vehicle type (element 39) so the caller can pass it to
/// the defaults check without rescanning `items`.
#[cfg(test)]
fn append_vehicle_specs<'a>(
    db: &'a Db,
    items: &mut Vec<DecodingItem<'a>>,
    makeids: &[i32],
    model_year: Option<i32>,
) -> Option<i32> {
    let mut elem39_idx: Option<usize> = None;
    let mut elem28_idx: Option<usize> = None;
    for (i, it) in items.iter().enumerate() {
        if elem39_idx.is_none() && it.element_id == 39 {
            elem39_idx = Some(i);
            if elem28_idx.is_some() {
                break;
            }
        } else if elem28_idx.is_none() && it.element_id == 28 {
            elem28_idx = Some(i);
            if elem39_idx.is_some() {
                break;
            }
        }
    }
    let mut tbl1 = Vec::new();
    let mut keep = Vec::new();
    append_vehicle_specs_with_keys(
        db, items, makeids, model_year, elem39_idx, elem28_idx, &mut tbl1, &mut keep,
    )
}

#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn append_vehicle_specs_with_keys<'a>(
    db: &'a Db,
    items: &mut Vec<DecodingItem<'a>>,
    makeids: &[i32],
    model_year: Option<i32>,
    elem39_idx: Option<usize>,
    elem28_idx: Option<usize>,
    tbl1: &mut Vec<SpecTbl1>,
    keep: &mut Vec<usize>,
) -> Option<i32> {
    let veh_type = elem39_idx.and_then(|i| crate::resolve::parse_id(&items[i].attribute_id));
    let vt = veh_type?;
    let Some(model_id) = elem28_idx.and_then(|i| crate::resolve::parse_id(&items[i].attribute_id))
    else {
        return veh_type;
    };
    if makeids.is_empty() {
        return veh_type;
    }

    // Fused STEP 1 + STEP 2 + STEP 3: match compiled schemas directly without
    // allocating a candidate vector or repeating archive binary searches.
    let schemas = db.vspecschemas();
    let spec_index = db.spec_model_index();
    let compiled_slots = db.compiled_vspec_schemas();
    let mut idx_storage = MaybeUninit::<ItemElementIndex>::uninit();
    let mut idx_ready = false;
    let mut decoded_nonexempt: Option<ElementSet> = None;
    tbl1.clear();
    for &makeid in makeids {
        for &pos_u32 in spec_index.indices_for(makeid, model_id, vt) {
            let pos = pos_u32 as usize;
            let s = &schemas[pos];
            debug_assert_eq!(s.vehicletypeid.to_native(), vt);
            debug_assert!(!s.tobeqced);
            let compiled = db.compiled_vspec_schema_in(compiled_slots, pos);
            let year_ok = match (compiled.years.is_empty(), model_year) {
                (true, _) => true,
                (false, Some(my)) => compiled.years.contains(&my),
                (false, None) => false,
            };
            if !year_ok || compiled.patterns.is_empty() {
                continue;
            }
            let item_idx = if idx_ready {
                // SAFETY: `idx_ready` is only set after `build_into` initializes `idx_storage`.
                unsafe { idx_storage.assume_init_ref() }
            } else {
                idx_ready = true;
                ItemElementIndex::build_into(&mut idx_storage, items)
            };
            let schema_id = s.id.to_native();
            for sp in &*compiled.patterns {
                if !item_idx.matches_all_keys(db, items, sp) {
                    continue;
                }
                let nonexempt = decoded_nonexempt
                    .get_or_insert_with(|| item_idx.present.without_mask(&SPEC_EXEMPT_MASK));
                for nk in &*sp.nonkeys {
                    if nonexempt.contains(&nk.element_id) {
                        continue;
                    }
                    tbl1.push(SpecTbl1 {
                        schema_id,
                        sp_id: sp.sp_id,
                        element_id: nk.element_id,
                        attribute_id: nk.attribute_id,
                        changed_on: nk.changed_on,
                    });
                }
            }
        }
    }
    if idx_ready {
        // SAFETY: `idx_storage` was initialized by `build_into` when `idx_ready` became true.
        unsafe { idx_storage.assume_init_drop() };
    }

    if tbl1.is_empty() {
        return veh_type;
    }

    // STEP 4: dedup to one per element by latest ChangedOn. Ties (rare) break by
    // highest VSpecSchemaPattern id then highest schema id — deterministic.
    let mut best = ElementIndex::default();
    for (i, t) in tbl1.iter().enumerate() {
        match best.get(&t.element_id) {
            None => {
                best.insert(t.element_id, i);
            }
            Some(b) => {
                let cur = &tbl1[b];
                let better = (t.changed_on, t.sp_id, t.schema_id)
                    > (cur.changed_on, cur.sp_id, cur.schema_id);
                if better {
                    best.insert(t.element_id, i);
                }
            }
        }
    }

    // STEP 5: emit the surviving spec items (value 'XXX', source 'Vehicle Specs').
    keep.clear();
    keep.extend(best.values());
    keep.sort_unstable();
    for &i in keep.iter() {
        let t = &tbl1[i];
        items.push(DecodingItem {
            created_on: t.changed_on,
            pattern_id: t.sp_id,
            keys: Cow::Borrowed(""),
            vin_schema_id: t.schema_id,
            wmi_id: NULL_I32,
            element_id: t.element_id,
            attribute_id: Cow::Borrowed(db.s(t.attribute_id)),
            value: Cow::Borrowed("XXX"),
            source: Cow::Borrowed("Vehicle Specs"),
            priority: -100,
            to_be_qced: false,
            source_kind: SourceKind::Other,
            used_mask: 0,
        });
    }
    veh_type
}

/// The vehicle type (element 39) whose defaults apply, when it parses.
fn default_vehicle_type(items: &[DecodingItem]) -> Option<i32> {
    items
        .iter()
        .find(|it| it.element_id == 39)
        .and_then(|it| it.attribute_id.parse::<i32>().ok())
}

/// Which of the vehicle type's default rows apply: bit `i` is set when row `i`'s
/// element is absent from `items`. Requires [`Db::defaults_independent`].
pub(crate) fn default_mask(db: &Db, vehicle_type: i32, items: &[DecodingItem]) -> u64 {
    db.default_mask(vehicle_type, items.iter().map(|it| it.element_id))
}

/// Insert the masked default rows at `at`, where the core pass would have
/// appended them.
pub(crate) fn insert_default_values<'a>(
    db: &'a Db,
    items: &mut Vec<DecodingItem<'a>>,
    vehicle_type: i32,
    mask: u64,
    at: usize,
) {
    let rows = db.default_templates_for(vehicle_type);
    let defaults = rows
        .iter()
        .enumerate()
        .filter(|(i, _)| mask >> i & 1 != 0)
        .map(|(_, dv)| default_item(db, dv));
    items.splice(at..at, defaults);
}

/// DefaultValue (priority 10) for the decoded vehicle type, for absent elements.
fn append_default_values<'a>(db: &'a Db, items: &mut Vec<DecodingItem<'a>>) {
    let Some(veh) = default_vehicle_type(items) else {
        return;
    };
    let present: ElementSet = items.iter().map(|it| it.element_id).collect();
    for dv in db.default_templates_for(veh) {
        if present.contains(&dv.element_id) {
            continue;
        }
        items.push(default_item(db, dv));
    }
}

#[inline(always)]
fn arena_str<'a>(arena_bytes: &'a [u8], arena_offsets: &[rkyv::rend::u32_le], id: u32) -> &'a str {
    let i = id as usize;
    let pair = &arena_offsets[i..i + 2];
    let start = pair[0].to_native() as usize;
    let end = pair[1].to_native() as usize;
    // SAFETY: archive arena UTF-8 invariant (see `Db::s`).
    unsafe { std::str::from_utf8_unchecked(&arena_bytes[start..end]) }
}

#[inline(always)]
fn write_pattern_item_in_place<'a>(
    slot: &mut MaybeUninit<DecodingItem<'a>>,
    p: &'a ArchivedPattern,
    wmiid: i32,
    priority: i32,
    keys: Cow<'a, str>,
    attr: &'a str,
    used_mask: u8,
) {
    let dst = slot.as_mut_ptr();
    // SAFETY: every field of `DecodingItem` is initialized exactly once before return.
    unsafe {
        std::ptr::addr_of_mut!((*dst).created_on).write(p.createdon_key.to_native());
        std::ptr::addr_of_mut!((*dst).pattern_id).write(p.id.to_native());
        std::ptr::addr_of_mut!((*dst).keys).write(keys);
        std::ptr::addr_of_mut!((*dst).vin_schema_id).write(p.vinschemaid.to_native());
        std::ptr::addr_of_mut!((*dst).wmi_id).write(wmiid);
        std::ptr::addr_of_mut!((*dst).element_id).write(p.elementid.to_native());
        std::ptr::addr_of_mut!((*dst).attribute_id).write(Cow::Borrowed(attr));
        std::ptr::addr_of_mut!((*dst).value).write(Cow::Borrowed("XXX"));
        std::ptr::addr_of_mut!((*dst).source).write(Cow::Borrowed("Pattern"));
        std::ptr::addr_of_mut!((*dst).priority).write(priority);
        std::ptr::addr_of_mut!((*dst).to_be_qced).write(false);
        std::ptr::addr_of_mut!((*dst).source_kind).write(SourceKind::Pattern);
        std::ptr::addr_of_mut!((*dst).used_mask).write(used_mask);
    }
}

#[inline(always)]
fn pattern_item_arena<'a>(
    arena_bytes: &'a [u8],
    arena_offsets: &[rkyv::rend::u32_le],
    p: &'a ArchivedPattern,
    wmiid: i32,
    priority: i32,
    keys: Cow<'a, str>,
    used_mask: u8,
) -> DecodingItem<'a> {
    DecodingItem {
        created_on: p.createdon_key.to_native(),
        pattern_id: p.id.to_native(),
        keys,
        vin_schema_id: p.vinschemaid.to_native(),
        wmi_id: wmiid,
        element_id: p.elementid.to_native(),
        attribute_id: Cow::Borrowed(arena_str(
            arena_bytes,
            arena_offsets,
            p.attributeid.to_native(),
        )),
        value: Cow::Borrowed("XXX"),
        source: Cow::Borrowed("Pattern"),
        priority,
        to_be_qced: false,
        source_kind: SourceKind::Pattern,
        used_mask,
    }
}

fn default_item<'a>(db: &'a Db, dv: &crate::db::DefaultTemplate) -> DecodingItem<'a> {
    DecodingItem {
        created_on: dv.created_on,
        pattern_id: NULL_I32,
        keys: Cow::Borrowed(""),
        vin_schema_id: NULL_I32,
        wmi_id: NULL_I32,
        element_id: dv.element_id,
        attribute_id: Cow::Borrowed(db.s(dv.attribute_id)),
        value: Cow::Borrowed(if dv.not_applicable {
            "Not Applicable"
        } else {
            "XXX"
        }),
        source: Cow::Borrowed("Default"),
        priority: 10,
        to_be_qced: false,
        source_kind: SourceKind::Default,
        used_mask: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn borrowed_keys_preserve_ascii_uppercase_semantics() {
        for key in [
            "",
            "A",
            "a",
            "@`[{",
            "ABC*|12",
            "abc[De]",
            "01234567",
            "0123456a",
            "0123456z",
            "0123456@",
            "0123456`",
            "0123456{",
            "0123456789ABCDEF",
            "0123456789ABCDEf",
            "0123456789ABCDEFG",
            "0123456789ABCDEFg",
            "éaŁ",
            "éÁŁ",
            "日本語",
        ] {
            assert_eq!(uppercase_key(key), key.to_ascii_uppercase(), "key={key:?}");
        }
        assert!(matches!(uppercase_key("ABC*"), Cow::Borrowed(_)));
        assert!(matches!(
            uppercase_key("0123456789ABCDEF"),
            Cow::Borrowed(_)
        ));
        assert!(matches!(uppercase_key("AbC*"), Cow::Owned(_)));
        assert!(matches!(uppercase_key("0123456789ABCDEf"), Cow::Owned(_)));
        // Check every single byte value in every lane of the 8-byte SWAR word.
        for b in 0u8..=255 {
            let expected = if b.is_ascii_lowercase() { 0x80u64 } else { 0 };
            for lane in 0..8 {
                let mut word = [b'A'; 8];
                word[lane] = b;
                let got = ascii_lowercase_mask(u64::from_ne_bytes(word));
                assert_eq!(got, expected << (lane * 8), "byte=0x{b:02x} lane={lane}");
            }
        }
    }

    #[test]
    fn decode_core_uses_schema_keys_has_lowercase_for_borrowing_and_uppercasing() {
        use crate::tables::{
            serialize_artifact, Element, Pattern, VinSchema, VpicData, Wmi, WmiVinSchema,
        };

        let build = |schemas: &[&[&str]]| -> Db {
            let mut strings = vec![String::new()];
            let mut intern = |s: &str| -> u32 {
                if let Some(i) = strings.iter().position(|v| v == s) {
                    return i as u32;
                }
                strings.push(s.into());
                (strings.len() - 1) as u32
            };
            let wmi_str = intern("1HG");
            let mut pattern = Vec::new();
            let mut vinschema = Vec::new();
            let mut wmi_vinschema = Vec::new();
            let mut next_pid = 1i32;
            for (si, keys) in schemas.iter().enumerate() {
                let sid = (si + 1) as i32;
                vinschema.push(VinSchema {
                    id: sid,
                    tobeqced: false,
                });
                wmi_vinschema.push(WmiVinSchema {
                    id: sid,
                    wmiid: 1,
                    vinschemaid: sid,
                    yearfrom: 2000,
                    yearto: 2025,
                });
                for &k in *keys {
                    pattern.push(Pattern {
                        id: next_pid,
                        vinschemaid: sid,
                        keys: intern(k),
                        keys_regex: 0,
                        elementid: next_pid,
                        attributeid: intern("V"),
                        createdon_key: 0,
                        specificity: 0,
                        has_bracket: false,
                    });
                    next_pid += 1;
                }
            }
            let element = (1..next_pid)
                .map(|id| Element {
                    id,
                    name: 0,
                    code: 0,
                    isprivate: false,
                    groupname: 0,
                    datatype: 0,
                    decode: 0,
                    decode_present: true,
                    weight: 0,
                })
                .collect();
            let mut arena_bytes = Vec::new();
            let mut arena_offsets = vec![0];
            for s in strings {
                arena_bytes.extend_from_slice(s.as_bytes());
                arena_offsets.push(arena_bytes.len() as u32);
            }
            let data = VpicData {
                arena_bytes,
                arena_offsets,
                pattern,
                vinschema,
                element,
                wmi: vec![Wmi {
                    id: 1,
                    wmi: wmi_str,
                    manufacturerid: 0,
                    makeid: 0,
                    vehicletypeid: 2,
                    trucktypeid: 0,
                    publicavailabilitydate: 0,
                    createdon_key: 0,
                }],
                wmi_vinschema,
                make_model: vec![],
                wmi_make: vec![],
                enginemodel: vec![],
                enginemodelpattern: vec![],
                defaultvalue: vec![],
                vinexception: vec![],
                conversion: vec![],
                lookups: vec![],
                cover: vec![],
                vspecschema: vec![],
                vspecschemapattern: vec![],
                vspecpattern: vec![],
                vspecschemamodel: vec![],
                vspecschemayear: vec![],
            };
            Db::from_bytes(&serialize_artifact(&data, 1)).unwrap()
        };

        let run = |db: &Db, var_keys: &str| {
            let wmi = db.wmi_by_str("1HG", 0);
            let mut scan = PatternScan::default();
            let res = decode_core_into(
                db,
                wmi,
                var_keys,
                Some(2020),
                DEFAULT_MODEL_YEAR_SOURCE,
                &mut scan,
                Vec::new(),
            );
            res.items
                .into_iter()
                .filter(|item| item.source == "Pattern")
                .map(|item| (matches!(item.keys, Cow::Owned(_)), item.keys.into_owned()))
                .collect::<Vec<_>>()
        };

        let db_upper = build(&[&["AB*"]]);
        assert_eq!(run(&db_upper, "AB1"), vec![(false, "AB*".to_string())]);

        let db_lower = build(&[&["ab*"]]);
        assert_eq!(run(&db_lower, "ab1"), vec![(true, "AB*".to_string())]);

        let db_multi_upper = build(&[&["AB*"], &["A*"]]);
        assert_eq!(
            run(&db_multi_upper, "AB1"),
            vec![(false, "AB*".to_string()), (false, "A*".to_string())]
        );

        let db_multi_mixed = build(&[&["AB*"], &["**", "ab*"]]);
        assert_eq!(
            run(&db_multi_mixed, "AB1"),
            vec![(false, "AB*".to_string()), (false, "**".to_string())]
        );
        // On "ab1", only schema 2 matches ("**" and "ab*"), uppercasing only the lowercase key.
        assert_eq!(
            run(&db_multi_mixed, "ab1"),
            vec![(false, "**".to_string()), (true, "AB*".to_string())]
        );
        // Both schemas hit on "AB1" with schema 1 uppercase and schema 2 having lowercase.
        let db_multi_mixed_hit = build(&[&["A*"], &["*B*", "a*"]]);
        assert_eq!(
            run(&db_multi_mixed_hit, "AB1"),
            vec![(false, "A*".to_string()), (false, "*B*".to_string())]
        );
        // When schema 2's lowercase pattern is actually matched in Multi mode, it is uppercased.
        let db_multi_both_hit = build(&[&["*"], &["*B*", "a*"]]);
        assert_eq!(
            run(&db_multi_both_hit, "aB1"),
            vec![
                (false, "*".to_string()),
                (false, "*B*".to_string()),
                (true, "A*".to_string()),
            ]
        );
    }

    #[test]
    fn stack_var_keys_match_the_public_owned_result_at_every_length() {
        let vin = "1HGCM82633A004352EXTRA";
        for len in 0..=vin.len() {
            let input = &vin[..len];
            assert_eq!(
                build_var_keys_stack(input).as_str(),
                build_var_keys_reference(input)
            );
        }
        assert_eq!(build_var_keys_stack(vin).as_str(), "CM826|3A004352");
        assert_eq!(build_var_keys_stack("1HG").as_str(), "");
        assert_eq!(build_var_keys_stack("1HGCM8263").as_str(), "CM826");
    }

    #[test]
    fn static_model_year_text_matches_formatting_and_preserves_fallback_ownership() {
        for year in 1900..=2199 {
            let expected = year.to_string();
            assert_eq!(static_model_year_text(year), Some(expected.as_str()));
            let (attribute_id, value) = model_year_values(year);
            assert!(matches!(attribute_id, Cow::Borrowed(_)));
            assert!(matches!(value, Cow::Borrowed(_)));
            assert_eq!(attribute_id, expected);
            assert_eq!(value, expected);
        }

        for year in [i32::MIN, -1, 0, 1899, 2200, i32::MAX] {
            assert_eq!(static_model_year_text(year), None);
            let expected = year.to_string();
            let (attribute_id, value) = model_year_values(year);
            assert!(matches!(attribute_id, Cow::Owned(_)));
            assert!(matches!(value, Cow::Owned(_)));
            assert_eq!(attribute_id, expected);
            assert_eq!(value, expected);
        }
    }

    #[test]
    fn nested_and_panicking_scratch_users_do_not_hold_tls_borrows() {
        DECODE_SCRATCH.with(|slot| *slot.borrow_mut() = DecodeScratch::default());
        let mut outer = DecodeScratchGuard::take();
        outer.matched_patterns.reserve(32);
        {
            let mut nested = DecodeScratchGuard::take();
            assert!(nested.matched_patterns.is_empty());
            nested.schema_yearfrom.reserve(8);
        }
        let panic = std::panic::catch_unwind(|| {
            let mut scratch = DecodeScratchGuard::take();
            scratch.schema_yearfrom.reserve(16);
            panic!("injected scratch user panic");
        });
        assert!(panic.is_err());
        drop(outer);
        let restored = DecodeScratchGuard::take();
        assert!(restored.matched_patterns.capacity() >= 32);
        assert!(restored.schema_yearfrom.capacity() >= 16);
    }

    #[test]
    fn scratch_reuse_preserves_duplicate_priority_and_output_order() {
        if crate::Db::try_embedded().is_none() {
            eprintln!("skip: artifact not built");
            return;
        }
        let embedded = Db::embedded();
        let artifact = std::fs::read(env!("ULTRAVIN_ARTIFACT")).expect("database artifact");
        let loaded = Db::from_bytes(&artifact).expect("independently loaded database");
        let now = 1_788_220_800_000_000;
        for vin in [
            "1FMAA50A91A111111",
            "1HGCM82633A004352",
            "5YJSA1E26HF000337",
        ] {
            let expected = embedded.decode_at(vin, None, now);
            for db in [embedded, &loaded, embedded, &loaded] {
                assert_eq!(db.decode_at(vin, None, now), expected);
            }
        }
    }

    #[test]
    fn oversized_scratch_capacity_is_not_retained() {
        {
            let mut scratch = DecodeScratchGuard::take();
            scratch
                .matched_patterns
                .reserve(MAX_RETAINED_MATCHED_PATTERNS + 1);
            scratch
                .schema_yearfrom
                .reserve(MAX_RETAINED_SCHEMA_PRIORITIES + 1);
        }
        let scratch = DecodeScratchGuard::take();
        assert!(scratch.matched_patterns.capacity() <= MAX_RETAINED_MATCHED_PATTERNS);
        assert!(scratch.schema_yearfrom.capacity() <= MAX_RETAINED_SCHEMA_PRIORITIES);
    }

    #[test]
    fn pattern_scan_pool_is_reentrant_and_bounds_retained_hits() {
        PATTERN_SCAN_SCRATCH.with(|slot| *slot.borrow_mut() = PatternScanStorage::default());
        let outer = PatternScan::default();
        {
            let nested = PatternScan::default();
            assert!(nested.storage.schema_slots.is_empty());
            assert!(nested.storage.hit_vectors.is_empty());
        }
        drop(outer);
        {
            let mut oversized = PatternScan::default();
            oversized
                .storage
                .schema_slots
                .reserve(MAX_RETAINED_PATTERN_SCHEMAS + 1);
            oversized.storage.hit_vectors.push(Vec::new());
            oversized.storage.hit_vectors[0].reserve(MAX_RETAINED_PATTERN_HITS + 1);
        }
        let restored = PatternScan::default();
        assert!(restored.storage.schema_slots.capacity() <= MAX_RETAINED_PATTERN_SCHEMAS);
        assert!(
            restored
                .storage
                .hit_vectors
                .iter()
                .map(Vec::capacity)
                .sum::<usize>()
                <= MAX_RETAINED_PATTERN_HITS
        );
    }

    #[test]
    fn core_into_returns_caller_storage_on_missing_wmi() {
        if crate::Db::try_embedded().is_none() {
            eprintln!("skip: artifact not built");
            return;
        }
        let mut items = Vec::with_capacity(123);
        items.push(DecodingItem {
            created_on: 0,
            pattern_id: 0,
            keys: Cow::Borrowed("stale"),
            vin_schema_id: 0,
            wmi_id: 0,
            element_id: 0,
            attribute_id: Cow::Borrowed("stale"),
            value: Cow::Borrowed("stale"),
            source: Cow::Borrowed("stale"),
            priority: 0,
            to_be_qced: false,
            source_kind: SourceKind::Other,
            used_mask: 0,
        });
        let pointer = items.as_ptr();
        let mut scan = PatternScan::default();
        let result = decode_core_into(
            Db::embedded(),
            None,
            "",
            None,
            DEFAULT_MODEL_YEAR_SOURCE,
            &mut scan,
            items,
        );
        assert!(!result.wmi_found);
        assert!(result.items.is_empty());
        assert_eq!(result.items.as_ptr(), pointer);
        assert!(result.items.capacity() >= 123);
    }

    #[test]
    fn duplicate_key_element_vspec_preserves_cnt_total_semantics() {
        use crate::tables::{
            serialize_artifact, VSpecPattern, VSpecSchema, VSpecSchemaModel, VSpecSchemaPattern,
            VpicData,
        };
        let strings = ["", "1", "10", "A", "B", "OUT"];
        let mut arena_bytes = Vec::new();
        let mut arena_offsets = vec![0u32];
        for s in strings {
            arena_bytes.extend_from_slice(s.as_bytes());
            arena_offsets.push(arena_bytes.len() as u32);
        }
        let data = VpicData {
            arena_bytes,
            arena_offsets,
            wmi: Vec::new(),
            wmi_vinschema: Vec::new(),
            vinschema: Vec::new(),
            pattern: Vec::new(),
            element: Vec::new(),
            make_model: Vec::new(),
            wmi_make: Vec::new(),
            enginemodel: Vec::new(),
            enginemodelpattern: Vec::new(),
            defaultvalue: Vec::new(),
            vinexception: Vec::new(),
            conversion: Vec::new(),
            lookups: Vec::new(),
            cover: Vec::new(),
            vspecschema: vec![VSpecSchema {
                id: 1,
                makeid: 7,
                vehicletypeid: 1,
                tobeqced: false,
            }],
            vspecschemapattern: vec![
                VSpecSchemaPattern {
                    id: 10,
                    schemaid: 1,
                },
                VSpecSchemaPattern {
                    id: 20,
                    schemaid: 1,
                },
            ],
            vspecpattern: vec![
                // sp 10: two duplicate keys (elem 100 = "A", elem 100 = "A")
                VSpecPattern {
                    id: 1,
                    vspecschemapatternid: 10,
                    iskey: true,
                    elementid: 100,
                    attributeid: 3, // "A"
                    changedon_key: 1,
                },
                VSpecPattern {
                    id: 2,
                    vspecschemapatternid: 10,
                    iskey: true,
                    elementid: 100,
                    attributeid: 3, // "A"
                    changedon_key: 1,
                },
                VSpecPattern {
                    id: 3,
                    vspecschemapatternid: 10,
                    iskey: false,
                    elementid: 120,
                    attributeid: 5, // "OUT"
                    changedon_key: 1,
                },
                // sp 20: two same-element keys matching disjoint items ("A" and "B")
                VSpecPattern {
                    id: 4,
                    vspecschemapatternid: 20,
                    iskey: true,
                    elementid: 100,
                    attributeid: 3, // "A"
                    changedon_key: 2,
                },
                VSpecPattern {
                    id: 5,
                    vspecschemapatternid: 20,
                    iskey: true,
                    elementid: 100,
                    attributeid: 4, // "B"
                    changedon_key: 2,
                },
                VSpecPattern {
                    id: 6,
                    vspecschemapatternid: 20,
                    iskey: false,
                    elementid: 121,
                    attributeid: 5, // "OUT"
                    changedon_key: 2,
                },
            ],
            vspecschemamodel: vec![VSpecSchemaModel {
                schemaid: 1,
                modelid: 10,
            }],
            vspecschemayear: Vec::new(),
        };
        let bytes = serialize_artifact(&data, 0);
        let db = Db::from_bytes(&bytes).expect("valid synthetic db");
        let make_item = |element_id: i32, attribute_id: &'static str| DecodingItem {
            created_on: 0,
            pattern_id: 0,
            keys: Cow::Borrowed(""),
            vin_schema_id: 0,
            wmi_id: 0,
            element_id,
            attribute_id: Cow::Borrowed(attribute_id),
            value: Cow::Borrowed(""),
            source: Cow::Borrowed(""),
            priority: 0,
            to_be_qced: false,
            source_kind: SourceKind::Other,
            used_mask: 0,
        };
        // Only one "A" and one "B": sp 10 fails (same item hit twice), sp 20 passes.
        let mut items = vec![
            make_item(39, "1"),
            make_item(28, "10"),
            make_item(100, "a"),
            make_item(100, "B"),
        ];
        assert_eq!(append_vehicle_specs(&db, &mut items, &[7], None), Some(1));
        let emitted: Vec<i32> = items
            .iter()
            .filter(|it| it.source == "Vehicle Specs")
            .map(|it| it.element_id)
            .collect();
        assert_eq!(emitted, vec![121]);

        // Two "A" items: sp 10 still fails under `cntTotal == matched.len()`
        // because each key matches both items (cntTotal=4, matched=2); sp 20
        // passes (cntTotal=3, matched=3).
        let mut items = vec![
            make_item(39, "1"),
            make_item(28, "10"),
            make_item(100, "A"),
            make_item(100, "a"),
            make_item(100, "B"),
        ];
        assert_eq!(append_vehicle_specs(&db, &mut items, &[7], None), Some(1));
        let emitted: Vec<i32> = items
            .iter()
            .filter(|it| it.source == "Vehicle Specs")
            .map(|it| it.element_id)
            .collect();
        assert_eq!(emitted, vec![121]);
    }
}

#[cfg(test)]
mod uppercase_name_tests {
    use super::*;

    #[test]
    fn names_preserve_unicode_uppercase_and_borrow_ascii_when_possible() {
        for name in [
            "",
            "HONDA",
            "Passenger Car",
            "Straße",
            "école",
            "İstanbul",
            "日本語",
        ] {
            assert_eq!(uppercase_name(name), name.to_uppercase());
        }
        assert!(matches!(uppercase_name("HONDA"), Cow::Borrowed(_)));
        assert!(matches!(uppercase_name("Straße"), Cow::Owned(_)));
    }
}
