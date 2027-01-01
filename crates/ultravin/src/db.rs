//! Loader and query surface over the embedded artifact.
//!
//! The artifact bytes are validated **once** (`rkyv::access`) and then held as-is;
//! every accessor returns a reference *into the archived buffer* (true zero-copy)
//! — no owned [`crate::tables::VpicData`] is ever materialized. Loading is just a
//! validate + pointer compute, so cold-start does not pay a ~75 MB deserialize.
//!
//! Archived integers are little-endian wrappers (`rkyv::rend`); accessors call
//! `.to_native()` at the comparison/return boundary. Both backends (embedded
//! `include_bytes!` and external `mmap`) feed the same validated archived bytes,
//! so they decode identically by construction.

use std::borrow::Cow;
use std::sync::OnceLock;

use crate::hash::IntMap;
use crate::matcher::PatternIndex;
use crate::tables::{check_header, validate_body};
use crate::tables::{
    ArchivedConversion, ArchivedDefaultValue, ArchivedElement, ArchivedEngineModel,
    ArchivedEngineModelPattern, ArchivedMakeModel, ArchivedPattern, ArchivedVSpecPattern,
    ArchivedVSpecSchemaModel, ArchivedVSpecSchemaPattern, ArchivedVSpecSchemaYear,
    ArchivedVinSchema, ArchivedVpicData, ArchivedWmi, ArchivedWmiMake, ArchivedWmiVinSchema,
    HEADER_LEN,
};

/// 16-byte-aligned wrapper so `include_bytes!` (align 1) can be `rkyv::access`ed
/// in place. `HEADER_LEN` (64) is a multiple of 16, so the body at that offset
/// inherits the alignment of the whole blob.
#[repr(C, align(16))]
struct Aligned16<T: ?Sized>(T);

/// The artifact baked into the binary (a build product; see `build.rs`), forced
/// to 16-byte alignment so it can be accessed in place with zero copies.
static EMBEDDED: &Aligned16<[u8]> = &Aligned16(*include_bytes!(env!("ULTRAVIN_ARTIFACT")));

/// Owner of the validated archived bytes (keeps the backing memory alive).
enum Backing {
    /// The process-static embedded blob; nothing to own.
    Static,
    /// An owned, 16-aligned copy of the rkyv body (header stripped).
    Owned(rkyv::util::AlignedVec<16>, String),
    /// A memory-mapped artifact file (header included; body at `HEADER_LEN`).
    #[cfg(feature = "external-data")]
    Mmap(memmap2::Mmap),
}

impl Backing {
    /// The 16-aligned rkyv body bytes (no header).
    fn body(&self) -> &[u8] {
        match self {
            Backing::Static => &EMBEDDED.0[HEADER_LEN..],
            Backing::Owned(v, _) => &v[..],
            #[cfg(feature = "external-data")]
            Backing::Mmap(m) => &m[HEADER_LEN..],
        }
    }

    fn artifact_blake3(&self) -> String {
        match self {
            Backing::Static => env!("ULTRAVIN_ACTUAL_ARTIFACT_BLAKE3").to_owned(),
            Backing::Owned(_, digest) => digest.clone(),
            #[cfg(feature = "external-data")]
            Backing::Mmap(m) => crate::tables::compute_artifact_blake3_hex(m),
        }
    }
}

/// Sorted by key. A binary search, not a hash map: WMI bytes come from the
/// artifact, and crafted keys collide under the deterministic Fx hash.
type WmiRangeIndex = Box<[(u64, (usize, usize))]>;

pub(crate) struct WmiStrings {
    pub wmi: String,
    pub vehicle: Option<(String, String)>,
    pub manufacturer: Option<(String, String)>,
    /// Distinct make ids linked to this row, ascending.
    pub makes: Box<[i32]>,
    /// [`Db::makeids_for_wmi_str`] of this row's WMI string.
    pub spec_makes: Box<[i32]>,
}

pub(crate) struct ProjectionMeta {
    pub group_name: Box<str>,
    pub variable: Box<str>,
    pub code: Box<str>,
    pub data_type: Box<str>,
    pub decode: Box<str>,
}

impl ProjectionMeta {
    fn new(db: &Db, element: &ArchivedElement, decode: &str) -> Self {
        Self {
            group_name: db.s(element.groupname.to_native()).into(),
            variable: db.s(element.name.to_native()).into(),
            code: db.s(element.code.to_native()).into(),
            data_type: db.s(element.datatype.to_native()).into(),
            decode: decode.into(),
        }
    }
}

/// Hoisted lookup handle avoiding repeated `OnceLock` and archive root loads
/// inside per-item resolution loops.
pub(crate) struct LookupResolver<'a> {
    rows: &'a [crate::tables::ArchivedLookupRow],
    indexes: &'a [OnceLock<LookupIndex>],
    arena_bytes: &'a [u8],
    arena_offsets: &'a [rkyv::rend::u32_le],
}

impl<'a> LookupResolver<'a> {
    #[inline]
    fn s(&self, id: u32) -> &'a str {
        let i = id as usize;
        let start = self.arena_offsets[i].to_native() as usize;
        let end = self.arena_offsets[i + 1].to_native() as usize;
        // SAFETY: arena UTF-8 invariant guaranteed by Db construction (see Db::s).
        unsafe { std::str::from_utf8_unchecked(&self.arena_bytes[start..end]) }
    }

    #[cold]
    #[inline(never)]
    fn init_slot(&self, slot: &'a OnceLock<LookupIndex>, tag: u16) -> &'a LookupIndex {
        slot.get_or_init(|| {
            LookupIndex::build(self.rows, tag, |name| {
                crate::has_line_control(self.s(name).as_bytes())
            })
        })
    }

    #[inline(always)]
    pub(crate) fn entry(&self, tag: u16, id: i32) -> Option<(u32, bool)> {
        if let Some(slot) = self.indexes.get(usize::from(tag)) {
            let index = match slot.get() {
                Some(index) => index,
                None => self.init_slot(slot, tag),
            };
            index.name(id)
        } else {
            // Custom tags retain the original lower-bound lookup.
            lookup_name(self.rows, tag, id).map(|name| (name, false))
        }
    }

    #[cfg(feature = "parquet")]
    #[inline(always)]
    pub(crate) fn arena_bounds(&self) -> (usize, usize) {
        (self.arena_bytes.as_ptr() as usize, self.arena_bytes.len())
    }

    #[inline(always)]
    pub(crate) fn scrubbed(&self, tag: u16, id: i32) -> Option<Cow<'a, str>> {
        let (name, clean) = self.entry(tag, id)?;
        let name = Cow::Borrowed(self.s(name));
        Some(if clean {
            name
        } else {
            crate::scrub_value(name)
        })
    }
}

/// Hoisted vinschema and pattern-index handle avoiding repeated `OnceLock`
/// acquires and archive root loads inside per-`wmi_vinschema` loops.
pub(crate) struct SchemaResolver<'a> {
    db: &'a Db,
    schemas: &'a [ArchivedVinSchema],
    positions: Option<&'a RowIndex>,
    indexes: &'a [OnceLock<PatternIndex>],
}

impl<'a> SchemaResolver<'a> {
    #[inline]
    fn position(&self, id: i32) -> Option<usize> {
        if let Some(index) = self.positions {
            let (start, end) = index.range(id)?;
            if end == start + 1 {
                return Some(start);
            }
        }
        // Preserve binary_search's row choice for duplicate or sparse ids.
        self.schemas
            .binary_search_by_key(&id, |r| r.id.to_native())
            .ok()
    }

    #[cold]
    #[inline(never)]
    fn init_index(&self, slot: &'a OnceLock<PatternIndex>, id: i32) -> &'a PatternIndex {
        slot.get_or_init(|| {
            let (start, end) = self.db.pattern_range(id);
            let patterns = self.db.patterns();
            PatternIndex::build(self.db, start as u32, &patterns[start..end])
        })
    }

    #[inline]
    pub(crate) fn vinschema_and_pattern_index(
        &self,
        id: i32,
    ) -> Option<(&'a ArchivedVinSchema, &'a PatternIndex)> {
        let i = self.position(id)?;
        let slot = &self.indexes[i];
        let index = match slot.get() {
            Some(index) => index,
            None => self.init_index(slot, id),
        };
        Some((&self.schemas[i], index))
    }

    #[inline]
    pub(crate) fn pattern_index(&self, id: i32) -> Option<&'a PatternIndex> {
        let i = self.position(id)?;
        let slot = &self.indexes[i];
        Some(match slot.get() {
            Some(index) => index,
            None => self.init_index(slot, id),
        })
    }
}

/// The decode database: validated archived bytes plus a pointer to the root.
///
/// The pointer references the heap/static buffer owned by `_backing`; that buffer
/// never moves once allocated (moving `Db` only moves the small owner handle), so
/// the pointer stays valid for the lifetime of the `Db`.
pub struct Db {
    _backing: Backing,
    artifact_blake3: String,
    archive: *const ArchivedVpicData,
    /// Dense `element_id -> slice index` table (`-1` = absent), built once on first
    /// use. Resolution and projection repeatedly consult element metadata, so
    /// an O(1) index avoids searching the element table for every output row.
    element_index: OnceLock<Box<[i32]>>,
    wmi_strings: OnceLock<Box<[OnceLock<Box<WmiStrings>>]>>,
    output_order: OnceLock<Box<[u32]>>,
    /// `element_id -> dense position in public output order` (`u16::MAX` = not
    /// projected), so projection can place items instead of sorting them.
    output_rank: OnceLock<Box<[u16]>>,
    projection_meta: OnceLock<Box<[Option<ProjectionMeta>]>>,
    /// Dense metadata ordered identically to [`Db::output_ranks`] (no `Option`
    /// wrapper since ranks are unique per projected element id).
    meta_by_rank: OnceLock<Box<[ProjectionMeta]>>,
    json_elements: OnceLock<Box<[Option<crate::json::ElementJson>]>>,
    correction_text: OnceLock<Box<[OnceLock<CorrectionPage>]>>,
    /// Initialize lookup tables separately: a first error-code lookup should not
    /// allocate an index for every make/model/engine name in the archive.
    lookup_index: OnceLock<Box<[OnceLock<LookupIndex>]>>,
    /// Dense `element_id -> can this element contribute a pattern match` table
    /// (built once). Index construction uses these immutable element flags to
    /// exclude ineligible rows before they can reach the matching hot path.
    pattern_element_ok: OnceLock<Box<[bool]>>,
    /// One lazily compiled key index per schema, shared by all decoding threads.
    pattern_indexes: OnceLock<Box<[OnceLock<PatternIndex>]>>,
    /// A conversion producing Model can enable vehicle-spec pattern rows even
    /// when no regular/formula schema covers the candidate year.
    model_from_conversion: OnceLock<bool>,
    /// When public variable names are unique, sorted flat rows can be grouped
    /// by adjacent element ids without constructing a per-VIN string hash map.
    unique_public_variables: OnceLock<bool>,
    /// Fixed archive joins: bounded by database rows, including sparse ids.
    schema_positions: OnceLock<Option<RowIndex>>,
    wmi_schema_ranges: OnceLock<Option<RowIndex>>,
    model_make_ranges: OnceLock<Option<RowIndex>>,
    /// Packed WMI bytes -> archive row range. Year selection, core passes and
    /// error correction all consult the same WMI; avoid repeating string searches.
    wmi_index: OnceLock<Box<[OnceLock<WmiRangeIndex>]>>,
    /// The spec join selects by make, model, and vehicle type (excluding QC'd
    /// schemas); a 256 B Bloom filter rejects the >98% miss path before hashing.
    spec_model_index: OnceLock<SpecModelIndex>,
    /// Per `VehicleSpecSchema` slot, lazily compiled years and key/non-key
    /// pattern slices so `append_vehicle_specs` avoids repeated binary searches.
    vspec_compiled: OnceLock<Box<[OnceLock<CompiledVSpecSchema>]>>,
    /// Randomly seeded: names come from the artifact, and a crafted artifact
    /// could collide them under the deterministic Fx hash.
    engine_name_index: OnceLock<std::collections::HashMap<String, usize>>,
    valid_charset_cache: OnceLock<crate::errors::ValidCharsetCache>,
    /// Vehicle type -> its present default rows, in archive order, with the
    /// datatype test already applied: the default pass runs on every decode.
    default_templates: OnceLock<DefaultTemplates>,
    /// A one-bit-per-slot filter over exception VIN hashes: nearly all decodes
    /// miss, and a miss should not binary-search archive strings. A bitset, not
    /// a hash set, so crafted VINs can at worst saturate it (every lookup then
    /// takes the exact search), never build probe chains.
    vinexception_filter: OnceLock<VinExceptionFilter>,
    /// `vpic.VinDescriptor`: descriptor -> model year, keyed by raw 8-byte
    /// descriptor words with FxHash instead of SipHash.
    descriptor_years: OnceLock<DescriptorYears>,
    /// True iff all correction elements (142,143,144,156,191,196) have NULL weight,
    /// letting losing passes skip building correction items.
    correction_elements_unweighted: OnceLock<bool>,
    /// Dense `element_id -> scoring weight` (0 when missing or NULL_I32).
    element_weights: OnceLock<Box<[i32]>>,
    /// 3-byte prefixes of 17-byte `vinexception` rows with `checkdigit = true`,
    /// letting the result cache skip `vinexception_checkdigit` for other WMIs.
    vinexception_prefixes: OnceLock<crate::hash::IntSet<[u8; 3]>>,
    /// Make id -> its decimal text and uppercase name, filled on first use,
    /// over the Make table's id span: every Make item needs both.
    make_texts: OnceLock<Option<MakeTexts>>,
    /// Elements some conversion reads: most items have none to look up.
    conversion_sources: OnceLock<crate::hash::ElementSet>,
    /// 4-way set-associative lock-free memo of `(conv_id, formula_id, value)` ->
    /// `(result, source)` so recurring displacement conversions avoid decimal
    /// arithmetic and heap allocations without permanent direct-mapped collisions.
    conversion_cache: OnceLock<Box<[ConversionCacheSet]>>,
    /// Per WMI string (slot = its first row), the deepest VIN position any of
    /// its pattern keys constrains, filled on first use via `OnceLock` so
    /// concurrent workers share one computation instead of racing on the same
    /// cold WMI.
    wmi_key_depths: OnceLock<Box<[OnceLock<u8>]>>,
    /// Per vinschema row, the deepest VIN position any of its pattern keys
    /// constrains (`>= 11`), filled via `OnceLock` so concurrent workers never
    /// duplicate scans of large shared schemas.
    schema_key_depths: OnceLock<Box<[OnceLock<u8>]>>,
    /// Fallback cache for orphan `vinschemaid`s not present in `vinschema`.
    orphan_schema_key_depths: OnceLock<std::sync::Mutex<IntMap<i32, u8>>>,
    /// Lock-free lazy `vinschemaid -> pattern` slice bounds (`0` = uncomputed,
    /// `u64::MAX` = absent, else `(end << 32) | start`). Initialized in O(1)
    /// from the first and last row keys, avoiding a cold 67 MiB scan.
    pattern_ranges: OnceLock<Option<LazyPatternRanges>>,
}

struct LazyPatternRanges {
    base: i32,
    fences: Box<[(i32, u32)]>,
    slots: Box<[std::sync::atomic::AtomicU64]>,
}

impl LazyPatternRanges {
    fn from_sorted_bounds(rows: &[ArchivedPattern]) -> Option<Self> {
        let first = rows.first()?.vinschemaid.to_native();
        let last = rows.last()?.vinschemaid.to_native();
        if last < first || rows.len() > u32::MAX as usize {
            return None;
        }
        let span = i128::from(last) - i128::from(first) + 1;
        if span <= 0 || span > 1_048_576 || span as usize > rows.len().saturating_mul(2) {
            return None;
        }
        const FENCE_COUNT: usize = 2048;
        let step = (rows.len() / FENCE_COUNT).max(1);
        let mut fences = Vec::with_capacity(FENCE_COUNT.min(rows.len()));
        let mut i = 0usize;
        while i < rows.len() {
            fences.push((rows[i].vinschemaid.to_native(), i as u32));
            i += step;
        }
        let slots = (0..span as usize)
            .map(|_| std::sync::atomic::AtomicU64::new(0))
            .collect();
        Some(Self {
            base: first,
            fences: fences.into_boxed_slice(),
            slots,
        })
    }

    #[inline]
    fn range(&self, rows: &[ArchivedPattern], vinschemaid: i32) -> (usize, usize) {
        use std::sync::atomic::Ordering;
        let offset = (i128::from(vinschemaid) - i128::from(self.base)) as isize;
        if offset < 0 || offset as usize >= self.slots.len() {
            return (0, 0);
        }
        let slot = &self.slots[offset as usize];
        let packed = slot.load(Ordering::Relaxed);
        if packed != 0 {
            return if packed == u64::MAX {
                (0, 0)
            } else {
                (packed as u32 as usize, (packed >> 32) as usize)
            };
        }
        // Strictly bracket `[lo, hi)` using sampled fences so duplicate key runs
        // are never clipped while shrinking cold binary-search DRAM depth.
        let lo_pos = self.fences.partition_point(|&(k, _)| k < vinschemaid);
        let lo = if lo_pos > 0 {
            self.fences[lo_pos - 1].1 as usize
        } else {
            0
        };
        let hi_pos = self.fences[lo_pos..].partition_point(|&(k, _)| k <= vinschemaid);
        let hi = self
            .fences
            .get(lo_pos + hi_pos)
            .map_or(rows.len(), |&(_, idx)| idx as usize);
        let (rel_start, rel_end) =
            slice_eq_range(&rows[lo..hi], vinschemaid, |p| p.vinschemaid.to_native());
        let start = lo + rel_start;
        let end = lo + rel_end;
        let encoded = if start == end {
            u64::MAX
        } else {
            ((end as u64) << 32) | (start as u64)
        };
        slot.store(encoded, Ordering::Relaxed);
        (start, end)
    }
}

pub(crate) struct DescriptorYears {
    fixed8: IntMap<u64, i32>,
    other: IntMap<Box<str>, i32>,
}

impl DescriptorYears {
    #[inline]
    pub(crate) fn get(&self, descriptor: &str) -> Option<i32> {
        if descriptor.len() == 8 {
            if let Some(&bytes) = descriptor.as_bytes().first_chunk::<8>() {
                return self.fixed8.get(&u64::from_ne_bytes(bytes)).copied();
            }
        }
        if self.other.is_empty() {
            None
        } else {
            self.other.get(descriptor).copied()
        }
    }

    pub(crate) fn keys(&self) -> Vec<String> {
        let mut out = Vec::with_capacity(self.fixed8.len() + self.other.len());
        for &k in self.fixed8.keys() {
            if let Ok(s) = std::str::from_utf8(&k.to_ne_bytes()) {
                out.push(s.to_owned());
            }
        }
        out.extend(self.other.keys().map(|k| k.as_ref().to_owned()));
        out
    }
}

pub(crate) struct VSpecNonKey {
    pub element_id: i32,
    pub attribute_id: u32,
    pub changed_on: i64,
}

pub(crate) struct CompiledVSpecPattern {
    pub sp_id: i32,
    pub key_elem_mask: [u64; 4],
    pub distinct_key_elements: bool,
    pub keys: Box<[(i32, u32)]>,
    pub nonkeys: Box<[VSpecNonKey]>,
}

pub(crate) struct CompiledVSpecSchema {
    pub years: Box<[i32]>,
    pub patterns: Box<[CompiledVSpecPattern]>,
}

const CONVERSION_CACHE_SETS: usize = 2048;
const CONVERSION_CACHE_WAYS: usize = 4;

type ConversionCacheSet = [OnceLock<Box<ConversionCacheEntry>>; CONVERSION_CACHE_WAYS];

struct ConversionCacheEntry {
    conv_id: i32,
    formula_id: u32,
    value: Box<str>,
    result: Box<str>,
    source: Box<str>,
}

pub(crate) struct SpecModelIndex {
    bloom: [u64; 256],
    map: IntMap<(i32, i32, i32), Box<[u32]>>,
}

impl SpecModelIndex {
    #[inline]
    pub(crate) fn indices_for(&self, makeid: i32, modelid: i32, veh_type: i32) -> &[u32] {
        let key = (makeid, modelid, veh_type);
        if !self.bloom_may_contain(Self::hash_key(key)) {
            return &[];
        }
        self.map.get(&key).map_or(&[], Box::as_ref)
    }

    #[inline]
    fn hash_key(key: (i32, i32, i32)) -> u64 {
        use std::hash::Hasher;
        let mut h = crate::hash::FxHasher::default();
        h.write_i32(key.0);
        h.write_i32(key.1);
        h.write_i32(key.2);
        h.finish()
    }

    #[inline]
    fn bloom_set(bloom: &mut [u64; 256], h: u64) {
        let b0 = (h & 16_383) as usize;
        let b1 = ((h >> 14) & 16_383) as usize;
        let b2 = ((h >> 28) & 16_383) as usize;
        bloom[b0 >> 6] |= 1u64 << (b0 & 63);
        bloom[b1 >> 6] |= 1u64 << (b1 & 63);
        bloom[b2 >> 6] |= 1u64 << (b2 & 63);
    }

    #[inline]
    fn bloom_may_contain(&self, h: u64) -> bool {
        let b0 = (h & 16_383) as usize;
        let b1 = ((h >> 14) & 16_383) as usize;
        let b2 = ((h >> 28) & 16_383) as usize;
        ((self.bloom[b0 >> 6] >> (b0 & 63))
            & (self.bloom[b1 >> 6] >> (b1 & 63))
            & (self.bloom[b2 >> 6] >> (b2 & 63))
            & 1)
            != 0
    }
}

struct VinExceptionFilter {
    words: Box<[u64]>,
    shift: u32,
    prefix2_17: [u64; 21],
    has_non_bucket_17: bool,
}

/// The Make table's first id and one lazily filled slot per id in its span.
type MakeTexts = (i32, Box<[OnceLock<MakeText>]>);

struct MakeText {
    id: Box<str>,
    name: Box<str>,
}

/// A `DefaultValue` row reduced to what the default pass emits.
pub(crate) struct DefaultTemplate {
    pub element_id: i32,
    pub attribute_id: u32,
    pub not_applicable: bool,
    pub created_on: i64,
    /// The element's pass-scoring weight; 0 when it has none.
    pub weight: i32,
}

struct DefaultTemplates {
    by_type: IntMap<i32, Box<[DefaultTemplate]>>,
    /// Per vehicle type: every row's bit, and `element_id ->` the bits of the
    /// rows that element displaces, so a mask is one OR per item.
    masks: IntMap<i32, (u64, Box<[u64]>)>,
    /// Whether decode passes can leave default rows out and add them to the
    /// winner only (see [`Db::defaults_independent`]).
    independent: bool,
}

/// Elements that error checks and scoring read by id, plus the correction
/// elements appended after defaults. A default for one of them must stay a
/// real item in every pass.
const DEFAULT_SENSITIVE_ELEMENTS: [i32; 10] = [5, 28, 29, 39, 142, 143, 144, 156, 191, 196];

// SAFETY: the archive is immutable, validated bytes; sharing `&Db` across threads
// only ever reads. The backing owns its buffer for the lifetime of the `Db`.
unsafe impl Send for Db {}
unsafe impl Sync for Db {}

impl Db {
    /// Fully validate the archived body (untrusted input), then hold it.
    fn build(backing: Backing) -> Result<Db, String> {
        // Checked rkyv access (layout + alignment), then the arena UTF-8 proof the
        // hot-path `from_utf8_unchecked` in `s()` relies on, then the element-id
        // cap that bounds the dense `element_index` — see `tables::validate_body`.
        validate_body(backing.body())?;
        // SAFETY: just validated above, and every `Backing` holds its body at
        // 16-byte alignment.
        Ok(unsafe { Db::build_trusted(backing) })
    }

    /// Hold the archived body of a *trusted* artifact without the O(n) full
    /// validation pass. Called directly only for the embedded blob, whose integrity
    /// is identical to the binary's own (built deterministically by our importer
    /// and gated by the frozen-corpus + parity tests); skipping the ~75 MB
    /// validation walk is what brings cold-start under target.
    ///
    /// # Safety
    /// `backing.body()` must be a valid rkyv archive of `ArchivedVpicData` at
    /// 16-byte alignment — guaranteed for the embedded artifact.
    unsafe fn build_trusted(backing: Backing) -> Db {
        let archive =
            rkyv::access_unchecked::<ArchivedVpicData>(backing.body()) as *const ArchivedVpicData;
        let artifact_blake3 = backing.artifact_blake3();
        Db {
            _backing: backing,
            artifact_blake3,
            archive,
            element_index: OnceLock::new(),
            wmi_strings: OnceLock::new(),
            output_order: OnceLock::new(),
            output_rank: OnceLock::new(),
            projection_meta: OnceLock::new(),
            meta_by_rank: OnceLock::new(),
            json_elements: OnceLock::new(),
            correction_text: OnceLock::new(),
            lookup_index: OnceLock::new(),
            pattern_element_ok: OnceLock::new(),
            pattern_indexes: OnceLock::new(),
            schema_positions: OnceLock::new(),
            wmi_schema_ranges: OnceLock::new(),
            model_make_ranges: OnceLock::new(),
            model_from_conversion: OnceLock::new(),
            unique_public_variables: OnceLock::new(),
            wmi_index: OnceLock::new(),
            spec_model_index: OnceLock::new(),
            vspec_compiled: OnceLock::new(),
            engine_name_index: OnceLock::new(),
            valid_charset_cache: OnceLock::new(),
            default_templates: OnceLock::new(),
            vinexception_filter: OnceLock::new(),
            descriptor_years: OnceLock::new(),
            correction_elements_unweighted: OnceLock::new(),
            element_weights: OnceLock::new(),
            vinexception_prefixes: OnceLock::new(),
            make_texts: OnceLock::new(),
            conversion_sources: OnceLock::new(),
            conversion_cache: OnceLock::new(),
            wmi_key_depths: OnceLock::new(),
            schema_key_depths: OnceLock::new(),
            orphan_schema_key_depths: OnceLock::new(),
            pattern_ranges: OnceLock::new(),
        }
    }

    /// Validate and load an artifact byte buffer (header + rkyv body).
    pub fn from_bytes(bytes: &[u8]) -> Result<Db, String> {
        check_header(bytes)?;
        // 16-byte-align the rkyv body (input alignment is unknown).
        let mut aligned = rkyv::util::AlignedVec::<16>::new();
        aligned.extend_from_slice(&bytes[HEADER_LEN..]);
        Db::build(Backing::Owned(
            aligned,
            crate::tables::compute_artifact_blake3_hex(bytes),
        ))
    }

    /// The process-wide embedded database (loaded once).
    ///
    /// # Panics
    /// If this binary was built with the empty placeholder artifact (`build.rs`
    /// stubs one so a fresh checkout compiles before the importer has run). A
    /// placeholder decodes every VIN to "manufacturer not registered" — refusing
    /// loudly here beats silently serving wrong answers to a crate consumer who
    /// was never told the importer exists. Use [`Db::try_embedded`] to probe.
    pub fn embedded() -> &'static Db {
        let db = Db::embedded_raw();
        assert!(
            db.is_loaded(),
            "ultravin: this binary embeds the EMPTY placeholder artifact (no vpic.rkyv at \
             build time), so every decode would be wrong. Get real data: download \
             vpic.rkyv from the GitHub release matching this crate version and rebuild \
             with ULTRAVIN_DATA=/abs/path/vpic.rkyv (or Db::open it with the \
             external-data feature); in the repo, `make download && make data`."
        );
        db
    }

    /// The embedded database, or `None` when this binary carries only the empty
    /// placeholder artifact. The non-panicking form of [`Db::embedded`], for
    /// tests and callers that degrade gracefully.
    pub fn try_embedded() -> Option<&'static Db> {
        let db = Db::embedded_raw();
        db.is_loaded().then_some(db)
    }

    /// The embedded blob as-is, placeholder or not (loaded once). Crate-visible
    /// so in-crate tests can probe `is_loaded` and skip without tripping the
    /// [`Db::embedded`] refusal.
    pub(crate) fn embedded_raw() -> &'static Db {
        static DB: OnceLock<Db> = OnceLock::new();
        DB.get_or_init(|| {
            check_header(&EMBEDDED.0).expect("embedded artifact header is valid");
            // SAFETY: the embedded artifact is a trusted, deterministically built
            // blob baked into this binary; its body is a valid 16-aligned archive.
            unsafe { Db::build_trusted(Backing::Static) }
        })
    }

    /// `true` once a real (non-empty) artifact has been baked in.
    pub fn is_loaded(&self) -> bool {
        !self.a().wmi.is_empty()
    }

    /// The digest computed from this database artifact's content.
    pub fn artifact_blake3(&self) -> &str {
        &self.artifact_blake3
    }

    pub(crate) fn valid_charset_cache(&self) -> &crate::errors::ValidCharsetCache {
        self.valid_charset_cache
            .get_or_init(|| crate::errors::ValidCharsetCache::new(self))
    }

    /// Load an artifact from a file via memory map (external-data backend).
    ///
    /// # Safety contract
    /// The returned [`Db`] holds a read-only [`memmap2::Mmap`] over `path` for its
    /// entire lifetime and treats those bytes as immutable, already-validated rkyv.
    /// The backing file must not be mutated or truncated while the `Db` lives —
    /// another writer changing bytes out from under the zero-copy views would cause
    /// torn reads or out-of-bounds slicing. A caller that cannot guarantee a stable
    /// file should load an owned copy with [`Db::from_bytes`] instead.
    ///
    /// Accepted TOCTOU (do not flag as a runtime vuln): mapping-after-validate lets
    /// a local writer mutate/truncate the file after `Db::build` checks it, faulting
    /// (SIGBUS) or tearing reads. This is an accepted opt-in risk, not a bug to fix —
    /// `open` is behind the non-default `external-data` cargo feature, is NOT compiled
    /// into the shipped Python wheel, and has no in-repo caller; only an embedder who
    /// enables the feature and owns the data file reaches it, and the contract above
    /// puts the immutability obligation on them.
    #[cfg(feature = "external-data")]
    pub fn open(path: &std::path::Path) -> Result<Db, String> {
        let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let map = unsafe { memmap2::Mmap::map(&file).map_err(|e| e.to_string())? };
        check_header(&map)?;
        Db::build(Backing::Mmap(map))
    }

    /// The archived root (zero-copy view into the validated buffer).
    #[inline]
    fn a(&self) -> &ArchivedVpicData {
        // SAFETY: pointer is valid for as long as `self` (see struct docs).
        unsafe { &*self.archive }
    }

    /// Resolve an arena string id.
    #[inline]
    pub fn s(&self, id: u32) -> &str {
        let a = self.a();
        let i = id as usize;
        let start = a.arena_offsets[i].to_native() as usize;
        let end = a.arena_offsets[i + 1].to_native() as usize;
        // SAFETY: the arena is valid UTF-8 at every declared offset — guaranteed by
        // the importer for the embedded blob and proven once by `validate_arena`
        // for untrusted artifacts. `s()` is the single hottest call in a decode;
        // re-validating UTF-8 here (per call) was ~13% of decode self-time.
        unsafe { std::str::from_utf8_unchecked(&a.arena_bytes[start..end]) }
    }

    #[inline(always)]
    pub(crate) fn arena_slices(&self) -> (&[u8], &[rkyv::rend::u32_le]) {
        let a = self.a();
        (a.arena_bytes.as_slice(), a.arena_offsets.as_slice())
    }

    /// Position of a borrowed WMI row inside `self.wmis()`.
    #[inline(always)]
    pub(crate) fn wmi_row_index(&self, wmi: &ArchivedWmi) -> Option<usize> {
        let wmis = self.wmis();
        let base = wmis.as_ptr() as usize;
        let ptr = std::ptr::from_ref(wmi) as usize;
        let stride = std::mem::size_of::<ArchivedWmi>();
        if ptr < base {
            return None;
        }
        let off = ptr - base;
        let idx = off / stride;
        (off.is_multiple_of(stride) && idx < wmis.len()).then_some(idx)
    }

    /// Find the first WMI row published as of the supplied clock.
    pub fn wmi_by_str(&self, wmi: &str, now_micros: i64) -> Option<&ArchivedWmi> {
        self.wmi_rows(wmi).iter().find(|w| w.is_public(now_micros))
    }

    /// Any WMI row by string (ignoring availability) — for vehicle/truck type.
    pub fn wmi_any(&self, wmi: &str) -> Option<&ArchivedWmi> {
        self.wmi_rows(wmi).first()
    }

    /// Resolve unrestricted and time-gated views with one index lookup.
    pub(crate) fn wmi_context(
        &self,
        wmi: &str,
        now_micros: i64,
    ) -> (Option<&ArchivedWmi>, Option<&ArchivedWmi>) {
        let rows = self.wmi_rows(wmi);
        (
            rows.first(),
            rows.iter().find(|row| row.is_public(now_micros)),
        )
    }

    /// All rows for one WMI, in archive order. Availability remains a per-call
    /// decision: a cached range must not freeze a future publication date.
    fn wmi_rows(&self, wmi: &str) -> &[ArchivedWmi] {
        let v = self.a().wmi.as_slice();
        if let (Some(bucket), Some(key)) = (wmi_prefix_bucket(wmi), packed_wmi(wmi)) {
            let buckets = self
                .wmi_index
                .get_or_init(|| (0..36 * 36).map(|_| OnceLock::new()).collect());
            let index = buckets[bucket].get_or_init(|| {
                // Only index this two-character prefix. A first decode needs a
                // handful of nearby WMIs, not every manufacturer in the archive.
                let prefix = &wmi.as_bytes()[..2];
                let row_prefix = |row: &ArchivedWmi| {
                    let bytes = self.s(row.wmi.to_native()).as_bytes();
                    &bytes[..bytes.len().min(2)]
                };
                let start = v.partition_point(|row| row_prefix(row) < prefix);
                let len = v[start..].partition_point(|row| row_prefix(row) == prefix);
                // Validated order keeps equal strings adjacent.
                let mut index: Vec<(u64, (usize, usize))> = Vec::new();
                for (offset, row) in v[start..start + len].iter().enumerate() {
                    let i = start + offset;
                    if let Some(key) = packed_wmi(self.s(row.wmi.to_native())) {
                        match index.last_mut() {
                            Some((last, range)) if *last == key => range.1 = i + 1,
                            _ => index.push((key, (i, i + 1))),
                        }
                    }
                }
                index.sort_unstable_by_key(|&(key, _)| key);
                index.into_boxed_slice()
            });
            return index
                .binary_search_by_key(&key, |&(key, _)| key)
                .map_or(&[], |i| {
                    let (start, end) = index[i].1;
                    &v[start..end]
                });
        }
        // Retain the ordinary lookup for short, nonstandard or long strings
        // supplied through the explicit-database API.
        let lo = v.partition_point(|w| self.s(w.wmi.to_native()) < wmi);
        let len = v[lo..].partition_point(|w| self.s(w.wmi.to_native()) <= wmi);
        &v[lo..lo + len]
    }

    /// Contiguous `wmi_vinschema` rows for a wmi id.
    pub fn wmi_vinschema_for(&self, wmiid: i32) -> &[ArchivedWmiVinSchema] {
        let rows = self.a().wmi_vinschema.as_slice();
        match self
            .wmi_schema_ranges
            .get_or_init(|| RowIndex::build(rows, |r| r.wmiid.to_native()))
        {
            Some(index) => index.slice(rows, wmiid),
            None => slice_eq(rows, wmiid, |r| r.wmiid.to_native()),
        }
    }

    /// Conservative preflight for a pass that needs a PatternId-bearing row to
    /// compete. Any year-eligible link is enough, including orphan/QC schemas:
    /// formula matching intentionally permits those. With no links, only a
    /// conversion to Model could enable the vehicle-spec source later in core.
    #[cfg(test)]
    pub(crate) fn may_have_pattern_rows(&self, wmi: &str, year: Option<i32>, now: i64) -> bool {
        self.may_have_pattern_rows_for(self.wmi_by_str(wmi, now), year)
    }

    #[cfg(test)]
    pub(crate) fn may_have_pattern_rows_for(
        &self,
        wmi: Option<&ArchivedWmi>,
        year: Option<i32>,
    ) -> bool {
        let Some(wmi) = wmi else {
            return false;
        };
        self.may_have_pattern_rows_in(self.wmi_vinschema_for(wmi.id.to_native()), year)
    }

    #[inline]
    pub(crate) fn may_have_pattern_rows_in(
        &self,
        wvs_rows: &[ArchivedWmiVinSchema],
        year: Option<i32>,
    ) -> bool {
        wvs_rows.iter().any(|r| {
            year.is_none_or(|year| year >= r.yearfrom.to_native() && year <= r.yearto_or(2999))
        }) || *self.model_from_conversion.get_or_init(|| {
            self.a()
                .conversion
                .iter()
                .any(|c| c.toelementid.to_native() == 28)
        })
    }

    fn pattern_range(&self, vinschemaid: i32) -> (usize, usize) {
        let rows = self.a().pattern.as_slice();
        match self
            .pattern_ranges
            .get_or_init(|| LazyPatternRanges::from_sorted_bounds(rows))
        {
            Some(index) => index.range(rows, vinschemaid),
            None => slice_eq_range(rows, vinschemaid, |p| p.vinschemaid.to_native()),
        }
    }

    /// Contiguous `pattern` rows for a vin schema id.
    pub fn patterns_for(&self, vinschemaid: i32) -> &[ArchivedPattern] {
        let (start, end) = self.pattern_range(vinschemaid);
        &self.a().pattern.as_slice()[start..end]
    }

    fn schema_position(&self, id: i32) -> Option<usize> {
        let rows = self.a().vinschema.as_slice();
        if let Some(index) = self
            .schema_positions
            .get_or_init(|| RowIndex::build(rows, |r| r.id.to_native()))
        {
            let (start, end) = index.range(id)?;
            if end == start + 1 {
                return Some(start);
            }
        }
        // Preserve binary_search's row choice for duplicate or sparse ids.
        rows.binary_search_by_key(&id, |r| r.id.to_native()).ok()
    }

    pub fn vinschema_by_id(&self, id: i32) -> Option<&ArchivedVinSchema> {
        self.schema_position(id)
            .map(|i| &self.a().vinschema.as_slice()[i])
    }

    /// Hoist vinschema table, position index, and pattern-index slots once
    /// outside per-`wmi_vinschema` loops.
    #[inline]
    pub(crate) fn schema_resolver(&self) -> SchemaResolver<'_> {
        let schemas = self.a().vinschema.as_slice();
        let positions = self
            .schema_positions
            .get_or_init(|| RowIndex::build(schemas, |r| r.id.to_native()))
            .as_ref();
        let indexes = self
            .pattern_indexes
            .get_or_init(|| (0..schemas.len()).map(|_| OnceLock::new()).collect());
        SchemaResolver {
            db: self,
            schemas,
            positions,
            indexes,
        }
    }

    #[cfg(test)]
    pub(crate) fn vinschema_and_pattern_index(
        &self,
        id: i32,
    ) -> Option<(&ArchivedVinSchema, &PatternIndex)> {
        self.schema_resolver().vinschema_and_pattern_index(id)
    }

    #[cfg(test)]
    pub(crate) fn pattern_index(&self, id: i32) -> Option<&PatternIndex> {
        self.schema_resolver().pattern_index(id)
    }

    /// `wmi` is the row returned by this database's WMI lookup. Row positions
    /// distinguish even duplicate ids; addresses are only used to compute an
    /// array index, never to reconstruct a pointer.
    pub(crate) fn wmi_strings(&self, wmi: &ArchivedWmi) -> &WmiStrings {
        let position = (std::ptr::from_ref(wmi) as usize - self.wmis().as_ptr() as usize)
            / std::mem::size_of::<ArchivedWmi>();
        let slots = self
            .wmi_strings
            .get_or_init(|| (0..self.wmis().len()).map(|_| OnceLock::new()).collect());
        slots[position].get_or_init(|| {
            let vehicle_id = wmi.vehicletypeid.to_native();
            let vehicle = (vehicle_id != crate::tables::NULL_I32)
                .then(|| {
                    crate::tables::element_lookup_tag(39)
                        .and_then(|tag| self.lookup(tag, vehicle_id))
                })
                .flatten()
                .map(|name| (vehicle_id.to_string(), name.to_uppercase()));
            let manufacturer_id = wmi.manufacturerid.to_native();
            let manufacturer = (manufacturer_id != crate::tables::NULL_I32).then(|| {
                let name = crate::tables::element_lookup_tag(27)
                    .and_then(|tag| self.lookup(tag, manufacturer_id))
                    .unwrap_or_default();
                (manufacturer_id.to_string(), name.to_uppercase())
            });
            let mut makes: Vec<i32> = self
                .wmi_makes_for(wmi.id.to_native())
                .iter()
                .map(|m| m.makeid.to_native())
                .collect();
            makes.sort_unstable();
            makes.dedup();
            Box::new(WmiStrings {
                makes: makes.into_boxed_slice(),
                spec_makes: self
                    .makeids_for_wmi_str(self.s(wmi.wmi.to_native()))
                    .into_boxed_slice(),
                wmi: self.s(wmi.wmi.to_native()).to_ascii_uppercase(),
                vehicle,
                manufacturer,
            })
        })
    }

    pub fn element_by_id(&self, id: i32) -> Option<&ArchivedElement> {
        if id < 0 {
            return None;
        }
        let idx = self.element_index();
        let slot = *idx.get(id as usize)?;
        if slot < 0 {
            None
        } else {
            Some(&self.a().element.as_slice()[slot as usize])
        }
    }

    /// `element_id -> projection metadata`, with its tables fetched once for
    /// per-item loops.
    pub(crate) fn projection_meta_lookup<'a>(
        &'a self,
    ) -> impl Fn(i32) -> Option<&'a ProjectionMeta> + 'a {
        let index = self.element_index();
        let metadata = self.projection_meta.get_or_init(|| {
            self.elements()
                .iter()
                .map(|element| {
                    let decode = crate::public_decode(self, element)?;
                    Some(ProjectionMeta::new(self, element, decode))
                })
                .collect()
        });
        move |id| {
            let slot = *index.get(usize::try_from(id).ok()?)?;
            metadata.get(usize::try_from(slot).ok()?)?.as_ref()
        }
    }

    /// Dense `element_id -> JSON template` table for all projected elements.
    /// Hoisted once outside per-VIN encoding loops to avoid per-element
    /// `OnceLock` acquire barriers and double indirection.
    #[inline]
    pub(crate) fn json_elements(&self) -> &[Option<crate::json::ElementJson>] {
        self.json_elements.get_or_init(|| {
            let mut out: Vec<Option<crate::json::ElementJson>> =
                (0..self.element_index().len()).map(|_| None).collect();
            for element in self.elements() {
                if crate::public_decode(self, element).is_some() {
                    let id = element.id.to_native() as usize;
                    out[id] = Some(crate::json::ElementJson::new(self, element));
                }
            }
            out.into_boxed_slice()
        })
    }

    /// Public output ordering is a property of the database, not the VIN.
    /// The validated element-id cap keeps (group rank, id) in one u32 key.
    pub(crate) fn output_sort_key(&self, id: i32) -> Option<u32> {
        let slot = *self.element_index().get(id as usize)?;
        let order = self.output_order.get_or_init(|| {
            self.elements()
                .iter()
                .map(|e| {
                    if e.id.to_native() < 0 || crate::public_decode(self, e).is_none() {
                        u32::MAX
                    } else {
                        crate::tables::group_rank(self.s(e.groupname.to_native())) as u32
                            * (crate::tables::MAX_ELEMENT_ID as u32 + 1)
                            + e.id.to_native() as u32
                    }
                })
                .collect()
        });
        order
            .get(slot as usize)
            .copied()
            .filter(|&key| key != u32::MAX)
    }

    fn sorted_projected_elements(&self) -> Vec<(u32, usize)> {
        let ids = self.element_index().len();
        let mut keyed: Vec<(u32, usize)> = (0..ids)
            .filter_map(|id| Some((self.output_sort_key(id as i32)?, id)))
            .collect();
        keyed.sort_unstable();
        keyed
    }

    /// `element_id ->` position among all projected elements, ordered by
    /// [`Db::output_sort_key`]; `u16::MAX` where the element is not projected.
    /// Keys are unique per element id, so so are ranks.
    pub(crate) fn output_ranks(&self) -> &[u16] {
        self.output_rank.get_or_init(|| {
            let ids = self.element_index().len();
            let keyed = self.sorted_projected_elements();
            let mut ranks = vec![u16::MAX; ids];
            for (rank, &(_, id)) in keyed.iter().enumerate() {
                ranks[id] = u16::try_from(rank).unwrap_or(u16::MAX);
            }
            ranks.into_boxed_slice()
        })
    }

    /// Dense projection metadata indexed directly by the rank returned from
    /// [`Db::output_ranks`].
    #[inline]
    pub(crate) fn projection_meta_by_rank(&self) -> &[ProjectionMeta] {
        self.meta_by_rank.get_or_init(|| {
            self.sorted_projected_elements()
                .into_iter()
                .take(usize::from(u16::MAX))
                .map(|(_, id)| {
                    let element = self.element_by_id(id as i32).expect("public element");
                    let decode = crate::public_decode(self, element).expect("public decode");
                    ProjectionMeta::new(self, element, decode)
                })
                .collect()
        })
    }

    /// `element_id -> eligible for the pattern pass`: the element exists, has a
    /// public decode, and is not one of the four the pass skips (26/27/29/39 are
    /// added by their own later passes). Indexed by element id; ids past the end
    /// are absent, hence ineligible.
    pub fn pattern_element_ok(&self) -> &[bool] {
        self.pattern_element_ok.get_or_init(|| {
            let idx = self.element_index();
            let mut ok = vec![false; idx.len()].into_boxed_slice();
            for (id, slot) in idx.iter().enumerate() {
                if *slot < 0 || matches!(id, 26 | 27 | 29 | 39) {
                    continue;
                }
                let e = &self.a().element.as_slice()[*slot as usize];
                ok[id] = e.decode_present && !e.isprivate;
            }
            ok
        })
    }

    /// Lazily-built dense `element_id -> slice index` table (see field docs).
    fn element_index(&self) -> &[i32] {
        self.element_index.get_or_init(|| {
            let v = self.a().element.as_slice();
            let max = v.iter().map(|e| e.id.to_native()).max().unwrap_or(-1);
            let mut idx = vec![-1i32; (max + 1).max(0) as usize];
            for (i, e) in v.iter().enumerate() {
                let id = e.id.to_native();
                if id >= 0 {
                    idx[id as usize] = i as i32;
                }
            }
            idx.into_boxed_slice()
        })
    }

    pub(crate) fn unique_public_variables(&self) -> bool {
        *self.unique_public_variables.get_or_init(|| {
            let mut names = std::collections::HashSet::new();
            self.elements()
                .iter()
                .filter(|e| crate::public_decode(self, e).is_some())
                .all(|e| names.insert(self.s(e.name.to_native())))
        })
    }

    /// The whole element table. The public output set — elements with a non-empty
    /// Decode and not private — is the subset `public_decode` keeps in the caller.
    pub fn elements(&self) -> &[ArchivedElement] {
        self.a().element.as_slice()
    }

    // --- Whole-table access. Decoding only ever needs keyed lookups; generating
    // test VINs needs to walk the tables, so these exist for `generate`. ---

    /// The baked behavioural cover: the smallest VIN set that exercises every
    /// decode behaviour this data month can reach.
    pub fn cover(&self) -> Vec<String> {
        self.a().cover.iter().map(|v| v.to_string()).collect()
    }

    /// Every WMI, sorted by (wmi string ASC, id ASC).
    pub fn wmis(&self) -> &[ArchivedWmi] {
        self.a().wmi.as_slice()
    }

    /// Every pattern, sorted by (vinschemaid ASC, id ASC).
    pub fn patterns(&self) -> &[crate::tables::ArchivedPattern] {
        self.a().pattern.as_slice()
    }

    /// Every VinException VIN, sorted by the VIN string.
    pub fn vinexceptions(&self) -> &[crate::tables::ArchivedVinException] {
        self.a().vinexception.as_slice()
    }

    /// Every engine model, sorted by id.
    pub fn enginemodels(&self) -> &[crate::tables::ArchivedEngineModel] {
        self.a().enginemodel.as_slice()
    }

    /// Every vehicle-spec schema, sorted by (makeid ASC, id ASC).
    pub fn vspecschemas(&self) -> &[crate::tables::ArchivedVSpecSchema] {
        self.a().vspecschema.as_slice()
    }

    /// Every DefaultValue row, sorted by (vehicletypeid ASC, id ASC).
    pub fn defaultvalues(&self) -> &[crate::tables::ArchivedDefaultValue] {
        self.a().defaultvalue.as_slice()
    }

    /// Lookup ids whose value matches `name` case-insensitively, for one table
    /// tag — the reverse of [`Db::lookup`], used to turn a make name into ids.
    pub fn lookup_ids_by_name(&self, tag: u16, name: &str) -> Vec<i32> {
        self.a()
            .lookups
            .iter()
            .filter(|r| {
                r.tag.to_native() == tag && self.s(r.name.to_native()).eq_ignore_ascii_case(name)
            })
            .map(|r| r.id.to_native())
            .collect()
    }

    pub fn makes_for_model(&self, modelid: i32) -> &[ArchivedMakeModel] {
        let rows = self.a().make_model.as_slice();
        match self
            .model_make_ranges
            .get_or_init(|| RowIndex::build(rows, |r| r.modelid.to_native()))
        {
            Some(index) => index.slice(rows, modelid),
            None => slice_eq(rows, modelid, |r| r.modelid.to_native()),
        }
    }

    pub fn wmi_makes_for(&self, wmiid: i32) -> &[ArchivedWmiMake] {
        slice_eq(self.a().wmi_make.as_slice(), wmiid, |r| r.wmiid.to_native())
    }

    /// First engine model whose trimmed name equals `norm`, ignoring ASCII case.
    /// Normalization is indexed once; the decode path supplies a lowercase key.
    pub fn enginemodel_by_norm(&self, norm: &str) -> Option<&ArchivedEngineModel> {
        let index = self.engine_name_index.get_or_init(|| {
            let mut index = std::collections::HashMap::new();
            // Normalize each interned name once, however many rows share it.
            let mut seen = crate::hash::IntSet::default();
            for (i, model) in self.enginemodels().iter().enumerate() {
                let name = model.name.to_native();
                if seen.insert(name) {
                    index
                        .entry(self.s(name).trim().to_ascii_lowercase())
                        .or_insert(i);
                }
            }
            index
        });
        let key = if norm.bytes().any(|b| b.is_ascii_uppercase()) {
            std::borrow::Cow::Owned(norm.to_ascii_lowercase())
        } else {
            std::borrow::Cow::Borrowed(norm)
        };
        index.get(key.as_ref()).map(|&i| &self.enginemodels()[i])
    }

    pub fn enginemodelpatterns_for(&self, emid: i32) -> &[ArchivedEngineModelPattern] {
        slice_eq(self.a().enginemodelpattern.as_slice(), emid, |r| {
            r.enginemodelid.to_native()
        })
    }

    pub fn defaultvalues_for(&self, vehicletypeid: i32) -> &[ArchivedDefaultValue] {
        slice_eq(self.a().defaultvalue.as_slice(), vehicletypeid, |r| {
            r.vehicletypeid.to_native()
        })
    }

    /// [`Db::defaultvalues_for`] rows with a value, as emit-ready templates.
    pub(crate) fn default_templates_for(&self, vehicletypeid: i32) -> &[DefaultTemplate] {
        self.default_templates()
            .by_type
            .get(&vehicletypeid)
            .map_or(&[], |rows| rows)
    }

    /// Which of the vehicle type's first 64 default rows have an element absent
    /// from `elements`: bit `i` stands for row `i`.
    pub(crate) fn default_mask(
        &self,
        vehicletypeid: i32,
        elements: impl Iterator<Item = i32>,
    ) -> u64 {
        let Some((all, by_element)) = self.default_templates().masks.get(&vehicletypeid) else {
            return 0;
        };
        let present = elements.fold(0, |present, element| {
            present
                | usize::try_from(element)
                    .ok()
                    .and_then(|element| by_element.get(element))
                    .copied()
                    .unwrap_or(0)
        });
        all & !present
    }

    /// Elements that some conversion reads as input.
    pub(crate) fn conversion_sources(&self) -> &crate::hash::ElementSet {
        self.conversion_sources.get_or_init(|| {
            self.a()
                .conversion
                .iter()
                .map(|c| c.fromelementid.to_native())
                .collect()
        })
    }

    /// Vehicle types that have default rows.
    pub(crate) fn default_vehicle_types(&self) -> impl Iterator<Item = i32> + '_ {
        self.default_templates().by_type.keys().copied()
    }

    /// Defaults affect a pass only through its element weights when no default
    /// row targets an element that errors, scoring or corrections read, and no
    /// vehicle type repeats an element or lists more than 64 rows (a `u64`
    /// mask). Passes then carry the vehicle type instead of ~40 default items.
    pub(crate) fn defaults_independent(&self) -> bool {
        self.default_templates().independent
    }

    fn default_templates(&self) -> &DefaultTemplates {
        self.default_templates.get_or_init(|| {
            let mut by_type: IntMap<i32, Vec<DefaultTemplate>> = IntMap::default();
            for dv in self.a().defaultvalue.iter() {
                if !dv.defaultvalue_present {
                    continue;
                }
                let element_id = dv.elementid.to_native();
                let attribute_id = dv.defaultvalue.to_native();
                let element = self.element_by_id(element_id);
                let is_lookup = element
                    .map(|e| {
                        self.s(e.datatype.to_native())
                            .eq_ignore_ascii_case("lookup")
                    })
                    .unwrap_or(false);
                by_type
                    .entry(dv.vehicletypeid.to_native())
                    .or_default()
                    .push(DefaultTemplate {
                        element_id,
                        attribute_id,
                        not_applicable: is_lookup && self.s(attribute_id) == "0",
                        created_on: dv.createdon_key.to_native(),
                        weight: element
                            .map(|e| e.weight.to_native())
                            .filter(|&w| w != crate::tables::NULL_I32)
                            .unwrap_or(0),
                    });
            }
            let independent = by_type.values().all(|rows| {
                let mut seen = crate::hash::IntSet::default();
                rows.len() <= 64
                    && rows.iter().all(|row| {
                        row.element_id <= crate::tables::MAX_ELEMENT_ID
                            && !DEFAULT_SENSITIVE_ELEMENTS.contains(&row.element_id)
                            && seen.insert(row.element_id)
                    })
            });
            let masks = by_type
                .iter()
                .map(|(&id, rows)| {
                    let mut all = 0u64;
                    let mut by_element = Vec::new();
                    for (i, row) in rows.iter().enumerate().take(64) {
                        all |= 1 << i;
                        if row.element_id <= crate::tables::MAX_ELEMENT_ID {
                            if let Ok(element) = usize::try_from(row.element_id) {
                                if by_element.len() <= element {
                                    by_element.resize(element + 1, 0);
                                }
                                by_element[element] |= 1 << i;
                            }
                        }
                    }
                    (id, (all, by_element.into_boxed_slice()))
                })
                .collect();
            DefaultTemplates {
                masks,
                by_type: by_type
                    .into_iter()
                    .map(|(id, rows)| (id, rows.into_boxed_slice()))
                    .collect(),
                independent,
            }
        })
    }

    /// A Make item's attribute id and value: the make id as text and the
    /// make's name, uppercased, or empty when the id has no name.
    pub(crate) fn make_text(&self, makeid: i32) -> (Cow<'_, str>, Cow<'_, str>) {
        let tag = crate::tables::element_lookup_tag(26);
        let name = || {
            tag.and_then(|t| self.lookup(t, makeid))
                .map(crate::decode::uppercase_name)
                .unwrap_or_default()
        };
        let texts = self.make_texts.get_or_init(|| {
            let rows = self.a().lookups.as_slice();
            let tag = tag?;
            let start = rows.partition_point(|r| r.tag.to_native() < tag);
            let end = start + rows[start..].partition_point(|r| r.tag.to_native() == tag);
            let first = rows[start..end].first()?.id.to_native();
            let last = rows[start..end].last()?.id.to_native();
            let span = usize::try_from(i64::from(last) - i64::from(first) + 1)
                .ok()
                .filter(|&span| span <= 1 << 20 && span <= (end - start).saturating_mul(2))?;
            Some((first, (0..span).map(|_| OnceLock::new()).collect()))
        });
        let slot = texts.as_ref().and_then(|(first, slots)| {
            slots.get(usize::try_from(i64::from(makeid) - i64::from(*first)).ok()?)
        });
        match slot {
            Some(slot) => {
                let text = slot.get_or_init(|| MakeText {
                    id: makeid.to_string().into(),
                    name: name().into(),
                });
                (Cow::Borrowed(&text.id), Cow::Borrowed(&text.name))
            }
            None => (Cow::Owned(makeid.to_string()), name()),
        }
    }

    /// Every VIN descriptor `vpic.VinDescriptor` pins, with its model year.
    pub(crate) fn descriptor_years(&self) -> &DescriptorYears {
        self.descriptor_years.get_or_init(|| {
            let tag = crate::tables::tag_of_table(crate::tables::VIN_DESCRIPTOR);
            let mut fixed8 = IntMap::default();
            let mut other = IntMap::default();
            for r in self
                .a()
                .lookups
                .iter()
                .filter(|r| Some(r.tag.to_native()) == tag)
            {
                let name = self.s(r.name.to_native());
                let year = r.id.to_native();
                if name.len() == 8 {
                    if let Some(&bytes) = name.as_bytes().first_chunk::<8>() {
                        fixed8.insert(u64::from_ne_bytes(bytes), year);
                        continue;
                    }
                }
                other.insert(name.into(), year);
            }
            DescriptorYears { fixed8, other }
        })
    }

    /// True iff none of the correction elements (142,143,144,156,191,196) carry
    /// a scoring weight, so losing passes can skip appending correction items.
    pub(crate) fn correction_elements_unweighted(&self) -> bool {
        *self.correction_elements_unweighted.get_or_init(|| {
            [142, 143, 144, 156, 191, 196].into_iter().all(|id| {
                self.element_by_id(id)
                    .is_none_or(|e| e.weight.to_native() == crate::tables::NULL_I32)
            })
        })
    }

    /// Dense `element_id -> scoring weight` table (0 when absent or NULL).
    #[inline]
    pub(crate) fn element_weights(&self) -> &[i32] {
        self.element_weights.get_or_init(|| {
            let elems = self.elements();
            let max_id = elems
                .iter()
                .map(|e| e.id.to_native())
                .filter(|&id| id >= 0)
                .max()
                .unwrap_or(0) as usize;
            let mut weights = vec![0i32; max_id + 1].into_boxed_slice();
            for e in elems {
                let id = e.id.to_native();
                let w = e.weight.to_native();
                if id >= 0 && w != crate::tables::NULL_I32 {
                    weights[id as usize] = w;
                }
            }
            weights
        })
    }

    /// `true` if `vin` has a check-digit exception.
    pub fn vinexception_checkdigit(&self, vin: &str) -> bool {
        let v = self.a().vinexception.as_slice();
        let hash = |s: &str| {
            use std::hash::BuildHasher;
            crate::hash::FxBuildHasher::default().hash_one(s)
        };
        let filter = self.vinexception_filter.get_or_init(|| {
            // ~16 bits per VIN: a false positive only costs the exact search below.
            let bits = (v.len() * 16).next_power_of_two().max(64);
            let shift = 64 - bits.trailing_zeros();
            let mut words = vec![0u64; bits / 64];
            let mut prefix2_17 = [0u64; 21];
            let mut has_non_bucket_17 = false;
            // Equal VINs are adjacent and interned once: hash each string once.
            let mut prev_id = u32::MAX;
            for r in v {
                let id = r.vin.to_native();
                if r.checkdigit {
                    let s = self.s(id);
                    if s.len() == 17 {
                        if let Some(b) = wmi_prefix_bucket(s) {
                            prefix2_17[b / 64] |= 1u64 << (b % 64);
                        } else {
                            has_non_bucket_17 = true;
                        }
                    }
                }
                if id != prev_id {
                    prev_id = id;
                    let i = (hash(self.s(id)) >> shift) as usize;
                    words[i / 64] |= 1 << (i % 64);
                }
            }
            VinExceptionFilter {
                words: words.into_boxed_slice(),
                shift,
                prefix2_17,
                has_non_bucket_17,
            }
        });
        if vin.len() == 17 && !filter.has_non_bucket_17 {
            if let Some(b) = wmi_prefix_bucket(vin) {
                if filter.prefix2_17[b / 64] & (1u64 << (b % 64)) == 0 {
                    return false;
                }
            }
        }
        let i = (hash(vin) >> filter.shift) as usize;
        if filter.words[i / 64] & (1 << (i % 64)) == 0 {
            return false;
        }
        let lo = v.partition_point(|r| self.s(r.vin.to_native()) < vin);
        v.get(lo)
            .map(|r| self.s(r.vin.to_native()) == vin && r.checkdigit)
            .unwrap_or(false)
    }

    /// True if any 17-byte `vinexception` row with `checkdigit = true` starts
    /// with `prefix3`. Used by the result cache to skip per-VIN exception hashing.
    pub(crate) fn wmi_has_vinexception_17(&self, prefix3: [u8; 3]) -> bool {
        let prefixes = self.vinexception_prefixes.get_or_init(|| {
            let mut set = crate::hash::IntSet::default();
            for r in self.a().vinexception.as_slice() {
                if !r.checkdigit {
                    continue;
                }
                let s = self.s(r.vin.to_native());
                if s.len() == 17 {
                    let b = s.as_bytes();
                    set.insert([b[0], b[1], b[2]]);
                }
            }
            set
        });
        prefixes.contains(&prefix3)
    }

    #[cfg(test)]
    pub(crate) fn vinexception_checkdigit_vins_17(&self) -> Vec<&str> {
        self.a()
            .vinexception
            .as_slice()
            .iter()
            .filter(|r| r.checkdigit)
            .map(|r| self.s(r.vin.to_native()))
            .filter(|s| s.len() == 17)
            .collect()
    }

    /// Conversions whose `FromElementId` equals `from_element_id` (`vpic.conversion`).
    pub fn conversions_from(
        &self,
        from_element_id: i32,
    ) -> impl Iterator<Item = &ArchivedConversion> {
        self.a()
            .conversion
            .iter()
            .filter(move |c| c.fromelementid.to_native() == from_element_id)
    }

    pub(crate) fn eval_conversion(
        &self,
        conv_id: i32,
        formula_id: u32,
        value: &str,
    ) -> (Cow<'_, str>, Cow<'_, str>) {
        use std::hash::Hasher;
        let mut h = crate::hash::FxHasher::default();
        h.write_i32(conv_id);
        h.write_u32(formula_id);
        h.write(value.as_bytes());
        let idx = h.finish() as usize & (CONVERSION_CACHE_SETS - 1);
        let sets = self.conversion_cache.get_or_init(|| {
            std::iter::repeat_with(|| std::array::from_fn(|_| OnceLock::new()))
                .take(CONVERSION_CACHE_SETS)
                .collect()
        });
        let set = &sets[idx];
        let can_insert = value.len() <= 64;
        for way in set {
            if let Some(e) = way.get() {
                if e.conv_id == conv_id && e.formula_id == formula_id && e.value.as_ref() == value {
                    return (Cow::Borrowed(&e.result), Cow::Borrowed(&e.source));
                }
                continue;
            }
            if !can_insert {
                break;
            }
            let e = way.get_or_init(|| {
                let formula = self.s(formula_id);
                Box::new(ConversionCacheEntry {
                    conv_id,
                    formula_id,
                    value: value.into(),
                    result: crate::conversion::eval(formula, value).into(),
                    source: crate::conversion::format_source(conv_id, formula, value).into(),
                })
            });
            if e.conv_id == conv_id && e.formula_id == formula_id && e.value.as_ref() == value {
                return (Cow::Borrowed(&e.result), Cow::Borrowed(&e.source));
            }
        }
        let formula = self.s(formula_id);
        (
            Cow::Owned(crate::conversion::eval(formula, value)),
            Cow::Owned(crate::conversion::format_source(conv_id, formula, value)),
        )
    }

    /// All make ids linked (via `Wmi_Make`) to any `Wmi` row whose string equals
    /// `wmi` (no public-availability filter, matching the spec candidate join).
    pub fn makeids_for_wmi_str(&self, wmi: &str) -> Vec<i32> {
        let mut out: Vec<i32> = Vec::new();
        for row in self.wmi_rows(wmi) {
            for m in self.wmi_makes_for(row.id.to_native()) {
                out.push(m.makeid.to_native());
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// All `Wmi.id`s whose string equals `wmi` (no availability filter), for the
    /// `fExtractValidCharsPerWmiYear` join (correction charset).
    /// The deepest 1-based VIN position (at least 11) that any pattern key of
    /// any schema linked to any row of `wmi` constrains, or `None` for a WMI the
    /// archive lacks. This covers every key the decode reads for `wmi`: the
    /// pattern scan, formula values and the correction charset (which unions QC
    /// and orphan schemas too). Key index `k` (1-based, a `[...]` class counts
    /// once) is VIN position `k + 3`; only `*` leaves a position unread.
    fn schema_key_depth(&self, schema_id: i32) -> u8 {
        let compute = || {
            let mut depth = 11u8;
            let mut seen = [u32::MAX; 64];
            for p in self.patterns_for(schema_id) {
                let key_id = p.keys.to_native();
                let slot = &mut seen[key_id as usize & 63];
                if *slot == key_id {
                    continue;
                }
                *slot = key_id;
                let key = self.s(key_id);
                let bytes = key.as_bytes();
                // Pure-ASCII keys without `%` or `[` have depth <= bytes.len() + 3,
                // so any key this short cannot raise `depth`.
                if bytes.len() <= usize::from(depth - 3)
                    && bytes
                        .iter()
                        .all(|&b| b.is_ascii() && b != b'%' && b != b'[')
                {
                    continue;
                }
                depth = depth.max(key_vin_depth(key));
                if depth == 17 {
                    break;
                }
            }
            depth
        };
        if let Some(pos) = self.schema_position(schema_id) {
            let slots = self.schema_key_depths.get_or_init(|| {
                (0..self.a().vinschema.len())
                    .map(|_| OnceLock::new())
                    .collect()
            });
            return *slots[pos].get_or_init(compute);
        }
        let cache = self
            .orphan_schema_key_depths
            .get_or_init(|| std::sync::Mutex::new(IntMap::default()));
        if let Some(&known) = cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&schema_id)
        {
            return known;
        }
        let depth = compute();
        cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(schema_id, depth);
        depth
    }

    pub(crate) fn wmi_key_depth(&self, wmi: &str) -> Option<u8> {
        let rows = self.wmi_rows(wmi);
        let first = rows.first()?;
        let position = (std::ptr::from_ref(first) as usize - self.wmis().as_ptr() as usize)
            / std::mem::size_of::<ArchivedWmi>();
        let slots = self
            .wmi_key_depths
            .get_or_init(|| (0..self.wmis().len()).map(|_| OnceLock::new()).collect());
        let depth = *slots[position].get_or_init(|| {
            let mut depth = 11u8;
            'rows: for row in rows {
                for link in self.wmi_vinschema_for(row.id.to_native()) {
                    depth = depth.max(self.schema_key_depth(link.vinschemaid.to_native()));
                    if depth == 17 {
                        break 'rows;
                    }
                }
            }
            depth
        });
        Some(depth)
    }

    pub fn wmi_ids_for_str(&self, wmi: &str) -> Vec<i32> {
        self.wmi_rows(wmi)
            .iter()
            .map(|w| w.id.to_native())
            .collect()
    }

    pub(crate) fn spec_model_index(&self) -> &SpecModelIndex {
        self.spec_model_index.get_or_init(|| {
            let mut map: IntMap<(i32, i32, i32), Vec<u32>> = IntMap::default();
            for (i, schema) in self.vspecschemas().iter().enumerate() {
                if schema.tobeqced {
                    continue;
                }
                let make = schema.makeid.to_native();
                let vt = schema.vehicletypeid.to_native();
                let mut previous_model = None;
                for model in self.vspecschema_models_for(schema.id.to_native()) {
                    let id = model.modelid.to_native();
                    // The old join used `any`: duplicate model rows must not
                    // duplicate the schema. Model rows are sorted by model id.
                    if previous_model != Some(id) {
                        map.entry((make, id, vt)).or_default().push(i as u32);
                        previous_model = Some(id);
                    }
                }
            }
            let mut bloom = [0u64; 256];
            let map = map
                .into_iter()
                .map(|(k, v)| {
                    SpecModelIndex::bloom_set(&mut bloom, SpecModelIndex::hash_key(k));
                    (k, v.into_boxed_slice())
                })
                .collect();
            SpecModelIndex { bloom, map }
        })
    }

    #[cfg(test)]
    pub(crate) fn vspecschema_indices_for_make_model(
        &self,
        makeid: i32,
        modelid: i32,
        veh_type: i32,
    ) -> &[u32] {
        self.spec_model_index()
            .indices_for(makeid, modelid, veh_type)
    }

    #[inline]
    pub(crate) fn compiled_vspec_schemas(&self) -> &[OnceLock<CompiledVSpecSchema>] {
        self.vspec_compiled.get_or_init(|| {
            (0..self.vspecschemas().len())
                .map(|_| OnceLock::new())
                .collect()
        })
    }

    #[inline]
    pub(crate) fn compiled_vspec_schema_in<'a>(
        &'a self,
        slots: &'a [OnceLock<CompiledVSpecSchema>],
        pos: usize,
    ) -> &'a CompiledVSpecSchema {
        slots[pos].get_or_init(|| {
            let schema_id = self.vspecschemas()[pos].id.to_native();
            let years: Box<[i32]> = self
                .vspecschema_years_for(schema_id)
                .iter()
                .map(|y| y.year.to_native())
                .collect();
            let mut patterns = Vec::new();
            for sp in self.vspecschemapatterns_for(schema_id) {
                let sp_id = sp.id.to_native();
                let mut keys = Vec::new();
                let mut nonkeys = Vec::new();
                let mut key_elem_mask = [0u64; 4];
                for p in self.vspecpatterns_for(sp_id) {
                    let element_id = p.elementid.to_native();
                    let attribute_id = p.attributeid.to_native();
                    if p.iskey {
                        if let Ok(elem) = usize::try_from(element_id) {
                            if elem < 256 {
                                key_elem_mask[elem / 64] |= 1u64 << (elem % 64);
                            }
                        }
                        keys.push((element_id, attribute_id));
                    } else {
                        nonkeys.push(VSpecNonKey {
                            element_id,
                            attribute_id,
                            changed_on: p.changedon_key.to_native(),
                        });
                    }
                }
                if keys.is_empty() {
                    continue;
                }
                let mut distinct_key_elements = true;
                for i in 1..keys.len() {
                    let elem = keys[i].0;
                    if keys[..i].iter().any(|&(e, _)| e == elem) {
                        distinct_key_elements = false;
                        break;
                    }
                }
                patterns.push(CompiledVSpecPattern {
                    sp_id,
                    key_elem_mask,
                    distinct_key_elements,
                    keys: keys.into_boxed_slice(),
                    nonkeys: nonkeys.into_boxed_slice(),
                });
            }
            CompiledVSpecSchema {
                years,
                patterns: patterns.into_boxed_slice(),
            }
        })
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn compiled_vspec_schema(&self, pos: usize) -> &CompiledVSpecSchema {
        self.compiled_vspec_schema_in(self.compiled_vspec_schemas(), pos)
    }

    #[cfg(test)]
    pub(crate) fn vspecschemas_for_make_model(
        &self,
        makeid: i32,
        modelid: i32,
        veh_type: i32,
    ) -> impl Iterator<Item = &crate::tables::ArchivedVSpecSchema> {
        self.vspecschema_indices_for_make_model(makeid, modelid, veh_type)
            .iter()
            .map(|&i| &self.vspecschemas()[i as usize])
    }

    /// `VSpecSchemaPattern` rows for a schema id.
    pub fn vspecschemapatterns_for(&self, schemaid: i32) -> &[ArchivedVSpecSchemaPattern] {
        slice_eq(self.a().vspecschemapattern.as_slice(), schemaid, |r| {
            r.schemaid.to_native()
        })
    }

    /// `VehicleSpecPattern` rows for a `VSpecSchemaPattern` id.
    pub fn vspecpatterns_for(&self, vspid: i32) -> &[ArchivedVSpecPattern] {
        slice_eq(self.a().vspecpattern.as_slice(), vspid, |r| {
            r.vspecschemapatternid.to_native()
        })
    }

    /// `VehicleSpecSchema_Model` rows for a schema id.
    pub fn vspecschema_models_for(&self, schemaid: i32) -> &[ArchivedVSpecSchemaModel] {
        slice_eq(self.a().vspecschemamodel.as_slice(), schemaid, |r| {
            r.schemaid.to_native()
        })
    }

    /// `VehicleSpecSchema_Year` rows for a schema id.
    pub fn vspecschema_years_for(&self, schemaid: i32) -> &[ArchivedVSpecSchemaYear] {
        slice_eq(self.a().vspecschemayear.as_slice(), schemaid, |r| {
            r.schemaid.to_native()
        })
    }

    /// Hoist lookup tables and arena slices once for per-item resolution loops.
    #[inline]
    pub(crate) fn lookup_resolver(&self) -> LookupResolver<'_> {
        let a = self.a();
        let indexes = self.lookup_index.get_or_init(|| {
            (0..crate::tables::LOOKUP_TABLES.len())
                .map(|_| OnceLock::new())
                .collect()
        });
        LookupResolver {
            rows: a.lookups.as_slice(),
            indexes,
            arena_bytes: a.arena_bytes.as_slice(),
            arena_offsets: a.arena_offsets.as_slice(),
        }
    }

    /// Resolve a lookup (`tag`, numeric id) to its name.
    pub fn lookup(&self, tag: u16, id: i32) -> Option<&str> {
        self.lookup_entry(tag, id).map(|(name, _)| self.s(name))
    }

    /// [`Db::lookup`] with tabs and line breaks replaced by spaces, as every
    /// output shape shows a value. Dense tables record which names need it.
    #[cfg(test)]
    pub(crate) fn lookup_scrubbed(&self, tag: u16, id: i32) -> Option<Cow<'_, str>> {
        self.lookup_resolver().scrubbed(tag, id)
    }

    /// A lookup's name id, and whether the name is known to have no tab or
    /// line break (`false` when unknown).
    fn lookup_entry(&self, tag: u16, id: i32) -> Option<(u32, bool)> {
        self.lookup_resolver().entry(tag, id)
    }

    /// Cache immutable correction strings by a validated 18-bit code/flag key.
    /// The top-level table and each 256-entry page allocate lazily, bounding the
    /// address space while paying only for key regions this database observes.
    /// Its size is independent of input rows: VIN text and decode clocks are not
    /// part of correction text and are never retained here.
    pub(crate) fn correction_text(
        &self,
        key: usize,
        build: impl FnOnce() -> CorrectionText,
    ) -> &CorrectionText {
        const PAGE_BITS: usize = 8;
        const PAGE_SIZE: usize = 1 << PAGE_BITS;
        const PAGE_COUNT: usize = 1 << (18 - PAGE_BITS);
        debug_assert!(key < 1 << 18);

        let pages = self.correction_text.get_or_init(|| {
            std::iter::repeat_with(OnceLock::new)
                .take(PAGE_COUNT)
                .collect()
        });
        let page = pages[key >> PAGE_BITS].get_or_init(|| {
            std::iter::repeat_with(OnceLock::new)
                .take(PAGE_SIZE)
                .collect()
        });
        page[key & (PAGE_SIZE - 1)]
            .get_or_init(|| Box::new(build()))
            .as_ref()
    }
}

type CorrectionPage = Box<[OnceLock<Box<CorrectionText>>]>;

pub(crate) struct CorrectionText {
    pub codes: Box<str>,
    pub messages: Box<str>,
}

/// Dense id ranges need one array load. Sparse external ids use an FxHash
/// map so no known lookup tag falls back to binary search.
enum LookupIndex {
    Dense { first: i32, names: Box<[u64]> },
    Hashed(IntMap<i32, u64>),
}

impl LookupIndex {
    /// Set on a dense name that contains a tab or line break.
    const DIRTY: u64 = 1 << 63;

    fn build(
        rows: &[crate::tables::ArchivedLookupRow],
        tag: u16,
        dirty: impl Fn(u32) -> bool,
    ) -> Self {
        let start = rows.partition_point(|r| r.tag.to_native() < tag);
        let end = start + rows[start..].partition_point(|r| r.tag.to_native() == tag);
        let table = &rows[start..end];
        if let (Some(first), Some(last)) = (table.first(), table.last()) {
            let first = first.id.to_native();
            let span = usize::try_from(i64::from(last.id.to_native()) - i64::from(first) + 1).ok();
            if let Some(span) =
                span.filter(|&n| n <= table.len().saturating_mul(4).max(256) && n <= 65_536)
            {
                // Zero means missing; widening before +1 preserves every u32 name
                // id, including the arena's valid empty-string id zero.
                let mut names = vec![0u64; span];
                for row in table {
                    let offset = (i64::from(row.id.to_native()) - i64::from(first)) as usize;
                    if names[offset] == 0 {
                        let name = row.name.to_native();
                        names[offset] =
                            (u64::from(name) + 1) | if dirty(name) { Self::DIRTY } else { 0 };
                    }
                }
                return Self::Dense {
                    first,
                    names: names.into_boxed_slice(),
                };
            }
        }
        let mut map = IntMap::with_capacity_and_hasher(table.len(), Default::default());
        for row in table {
            let id = row.id.to_native();
            map.entry(id).or_insert_with(|| {
                let name = row.name.to_native();
                (u64::from(name) + 1) | if dirty(name) { Self::DIRTY } else { 0 }
            });
        }
        Self::Hashed(map)
    }

    #[inline]
    fn name(&self, id: i32) -> Option<(u32, bool)> {
        let packed = match self {
            Self::Dense { first, names } => {
                let offset = usize::try_from(i64::from(id) - i64::from(*first)).ok()?;
                names.get(offset).copied().filter(|&n| n != 0)?
            }
            Self::Hashed(map) => map.get(&id).copied()?,
        };
        Some((
            ((packed & !Self::DIRTY) - 1) as u32,
            packed & Self::DIRTY == 0,
        ))
    }
}

fn lookup_name(rows: &[crate::tables::ArchivedLookupRow], tag: u16, id: i32) -> Option<u32> {
    let key = (tag, id);
    let i = rows.partition_point(|r| (r.tag.to_native(), r.id.to_native()) < key);
    rows.get(i)
        .filter(|r| (r.tag.to_native(), r.id.to_native()) == key)
        .map(|r| r.name.to_native())
}

/// Bounded buckets for the archive's ordinary uppercase alphanumeric prefixes.
/// Other text uses the original string search, without allocating a cache entry.
fn wmi_prefix_bucket(wmi: &str) -> Option<usize> {
    let digit = |byte: u8| match byte {
        b'0'..=b'9' => Some(usize::from(byte - b'0')),
        b'A'..=b'Z' => Some(usize::from(byte - b'A') + 10),
        _ => None,
    };
    let bytes = wmi.as_bytes();
    Some(digit(*bytes.first()?)? * 36 + digit(*bytes.get(1)?)?)
}

/// Keep length in the last byte so embedded NULs and short strings cannot alias.
/// The deepest VIN position a pattern key constrains (see
/// [`Db::wmi_key_depth`]): all 17 for any shape whose positions are not one
/// byte or one closed `[...]` class each, or that contains a LIKE `%`.
fn key_vin_depth(key: &str) -> u8 {
    // Formula patterns slice `var_keys` by raw byte offsets of `#` (see
    // `decode::formula_value`), so a `[...]` class before `#` shifts the slice
    // deeper into the VIN than position counting reports.
    if !key.is_ascii() || key.contains('%') || (key.contains('#') && key.contains('[')) {
        return 17;
    }
    let mut rest = key.as_bytes();
    let (mut index, mut deepest) = (0, 0);
    while let [first, tail @ ..] = rest {
        index += 1;
        rest = tail;
        if *first == b'[' {
            let Some(end) = tail.iter().position(|&b| b == b']') else {
                return 17;
            };
            rest = &tail[end + 1..];
        } else if *first == b'*' {
            continue;
        }
        deepest = index;
    }
    u8::try_from(deepest + 3).unwrap_or(17).min(17)
}

fn packed_wmi(wmi: &str) -> Option<u64> {
    let b = wmi.as_bytes();
    if b.len() == 3 {
        return Some(
            u64::from(b[0]) | (u64::from(b[1]) << 8) | (u64::from(b[2]) << 16) | (3u64 << 56),
        );
    }
    if b.len() > 7 {
        return None;
    }
    let mut v = (b.len() as u64) << 56;
    for (i, &byte) in b.iter().enumerate() {
        v |= u64::from(byte) << (i * 8);
    }
    Some(v)
}

/// Compact ranges for dense, sorted archive ids. Sparse tables retain their
/// original searches; initialization and memory are bounded by the row count.
struct RowIndex {
    first: i32,
    ranges: Box<[(u32, u32)]>,
}

impl RowIndex {
    fn build<T>(rows: &[T], key: impl Fn(&T) -> i32) -> Option<Self> {
        let first = key(rows.first()?);
        let last = key(rows.last()?);
        let span = usize::try_from(i64::from(last) - i64::from(first) + 1).ok()?;
        if span > rows.len().saturating_mul(2) || span > 1_048_576 || rows.len() > u32::MAX as usize
        {
            return None;
        }
        let mut ranges = vec![(0, 0); span];
        let mut cur_key = first;
        let mut run_start = 0u32;
        for (i, row) in rows.iter().enumerate().skip(1) {
            let k = key(row);
            if k == cur_key {
                continue;
            }
            let offset = usize::try_from(i64::from(cur_key) - i64::from(first)).ok()?;
            *ranges.get_mut(offset)? = (run_start, i as u32);
            if k < cur_key {
                return Self::build_unsorted(rows, first, ranges, key);
            }
            cur_key = k;
            run_start = i as u32;
        }
        let offset = usize::try_from(i64::from(cur_key) - i64::from(first)).ok()?;
        *ranges.get_mut(offset)? = (run_start, rows.len() as u32);
        Some(Self {
            first,
            ranges: ranges.into_boxed_slice(),
        })
    }

    #[cold]
    #[inline(never)]
    fn build_unsorted<T>(
        rows: &[T],
        first: i32,
        mut ranges: Vec<(u32, u32)>,
        key: impl Fn(&T) -> i32,
    ) -> Option<Self> {
        ranges.fill((0, 0));
        for (i, row) in rows.iter().enumerate() {
            let offset = usize::try_from(i64::from(key(row)) - i64::from(first)).ok()?;
            let range = ranges.get_mut(offset)?;
            if range.0 == range.1 {
                range.0 = i as u32;
            }
            range.1 = i as u32 + 1;
        }
        Some(Self {
            first,
            ranges: ranges.into_boxed_slice(),
        })
    }

    #[inline]
    fn range(&self, id: i32) -> Option<(usize, usize)> {
        let offset = usize::try_from(i64::from(id) - i64::from(self.first)).ok()?;
        let &(start, end) = self.ranges.get(offset)?;
        (start != end).then_some((start as usize, end as usize))
    }

    fn slice<'a, T>(&self, rows: &'a [T], id: i32) -> &'a [T] {
        self.range(id).map_or(&[], |(start, end)| &rows[start..end])
    }
}

/// Bounds `(lo, hi)` of the contiguous sub-slice of `v` (sorted by `key`)
/// whose key equals `target`, or `(0, 0)` when absent.
fn slice_eq_range<T, F: Fn(&T) -> i32>(v: &[T], target: i32, key: F) -> (usize, usize) {
    let lo = v.partition_point(|r| key(r) < target);
    let tail = &v[lo..];
    if tail.first().is_none_or(|r| key(r) != target) {
        return (0, 0);
    }
    // Exponential search finds the upper bound on nearby cache lines/pages
    // instead of binary-searching the entire remaining suffix.
    let mut step = 1usize;
    while step < tail.len() && key(&tail[step]) <= target {
        step <<= 1;
    }
    let start = step >> 1;
    let end = step.min(tail.len());
    let hi = lo + start + tail[start..end].partition_point(|r| key(r) <= target);
    (lo, hi)
}

/// Contiguous sub-slice of `v` (sorted by `key`) whose key equals `target`.
fn slice_eq<T, F: Fn(&T) -> i32>(v: &[T], target: i32, key: F) -> &[T] {
    let (lo, hi) = slice_eq_range(v, target, key);
    &v[lo..hi]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn indexed_joins_match_archive_searches() {
        let Some(db) = Db::try_embedded() else { return };
        let schemas = db.a().vinschema.as_slice();
        for id in schemas
            .iter()
            .map(|s| s.id.to_native())
            .chain([i32::MIN, -1, 0, i32::MAX])
        {
            let expected = schemas.binary_search_by_key(&id, |s| s.id.to_native()).ok();
            assert_eq!(db.schema_position(id), expected, "schema {id}");
        }
        let links = db.a().wmi_vinschema.as_slice();
        for id in links
            .iter()
            .map(|r| r.wmiid.to_native())
            .chain([i32::MIN, -1, 0, i32::MAX])
        {
            let expected = slice_eq(links, id, |r| r.wmiid.to_native());
            let actual = db.wmi_vinschema_for(id);
            assert_eq!(actual.len(), expected.len(), "WMI {id}");
            if !actual.is_empty() {
                assert!(std::ptr::eq(actual, expected));
            }
        }
        let models = db.a().make_model.as_slice();
        for id in models
            .iter()
            .map(|r| r.modelid.to_native())
            .chain([i32::MIN, -1, 0, i32::MAX])
        {
            let expected = slice_eq(models, id, |r| r.modelid.to_native());
            let actual = db.makes_for_model(id);
            assert_eq!(actual.len(), expected.len(), "model {id}");
            if !actual.is_empty() {
                assert!(std::ptr::eq(actual, expected));
            }
        }
    }

    #[test]
    fn engine_name_index_preserves_first_match_and_ascii_case() {
        let Some(db) = Db::try_embedded() else { return };
        for model in db.enginemodels() {
            let name = db.s(model.name.to_native()).trim();
            for text in [
                name.to_string(),
                name.to_ascii_lowercase(),
                name.to_ascii_uppercase(),
                format!(" {name} "),
            ] {
                let expected = db
                    .enginemodels()
                    .iter()
                    .find(|em| db.s(em.name.to_native()).trim().eq_ignore_ascii_case(&text));
                assert_eq!(
                    db.enginemodel_by_norm(&text).map(|em| em.id.to_native()),
                    expected.map(|em| em.id.to_native()),
                    "{text:?}"
                );
            }
        }
        assert!(db
            .enginemodel_by_norm("not an archived engine model")
            .is_none());
    }

    #[test]
    fn cached_output_order_matches_public_group_and_element_order() {
        let Some(db) = Db::try_embedded() else { return };
        let mut old = Vec::new();
        let mut indexed = Vec::new();
        for e in db.elements() {
            let id = e.id.to_native();
            assert_eq!(
                db.output_sort_key(id).is_some(),
                crate::public_decode(db, e).is_some()
            );
            if let Some(key) = db.output_sort_key(id) {
                old.push((crate::tables::group_rank(db.s(e.groupname.to_native())), id));
                indexed.push((key, id));
            }
        }
        old.sort_unstable();
        indexed.sort_unstable();
        assert_eq!(
            old.iter().map(|&(_, id)| id).collect::<Vec<_>>(),
            indexed.iter().map(|&(_, id)| id).collect::<Vec<_>>()
        );
        for id in [i32::MIN, -1, i32::MAX] {
            assert_eq!(db.output_sort_key(id), None);
        }
    }

    #[test]
    fn projection_meta_by_rank_matches_lookup() {
        let Some(db) = Db::try_embedded() else { return };
        let ranks = db.output_ranks();
        let meta_by_rank = db.projection_meta_by_rank();
        let lookup = db.projection_meta_lookup();
        let mut seen = 0usize;
        for (id, &rank) in ranks.iter().enumerate() {
            if rank == u16::MAX {
                assert!(lookup(id as i32).is_none(), "unranked element {id}");
            } else {
                let by_rank = &meta_by_rank[usize::from(rank)];
                let by_id = lookup(id as i32).expect("ranked element has metadata");
                assert_eq!(by_rank.group_name, by_id.group_name, "id {id}");
                assert_eq!(by_rank.variable, by_id.variable, "id {id}");
                assert_eq!(by_rank.code, by_id.code, "id {id}");
                assert_eq!(by_rank.data_type, by_id.data_type, "id {id}");
                assert_eq!(by_rank.decode, by_id.decode, "id {id}");
                seen += 1;
            }
        }
        assert_eq!(seen, meta_by_rank.len());
    }

    #[test]
    fn row_range_index_keeps_duplicates_gaps_and_extreme_keys() {
        for rows in [
            &[][..],
            &[42][..],
            &[i32::MIN, i32::MIN, i32::MIN + 2][..],
            &[-2, -1, -1, 1][..],
            &[0, 0, 2][..],
            &[i32::MAX - 2, i32::MAX][..],
            &[i32::MIN, -1, 0, i32::MAX][..],
        ] {
            let index = RowIndex::build(rows, |&id| id);
            for id in rows
                .iter()
                .copied()
                .chain([i32::MIN, -3, -2, -1, 0, 1, 2, 42, i32::MAX])
            {
                let expected = slice_eq(rows, id, |&id| id);
                let actual = index.as_ref().map_or_else(
                    || slice_eq(rows, id, |&id| id),
                    |index| index.slice(rows, id),
                );
                assert_eq!(actual, expected, "rows {rows:?}, id {id}");
            }
        }
        assert!(RowIndex::build(&[i32::MIN, i32::MAX], |&id| id).is_none());
        assert!(RowIndex::build(&[-2, 0], |&id| id).is_some());
        // Unsorted fallback keeps original span-covering behavior.
        let unsorted = [1, 3, 2, 3];
        let idx = RowIndex::build(&unsorted, |&id| id).unwrap();
        assert_eq!(idx.range(1), Some((0, 1)));
        assert_eq!(idx.range(2), Some((2, 3)));
        assert_eq!(idx.range(3), Some((1, 4)));
        assert!(RowIndex::build(&[1, 2, 0, 2], |&id| id).is_none());
    }

    #[test]
    fn pattern_range_and_schema_resolver_match_across_threshold() {
        let Some(db) = Db::try_embedded() else { return };
        let rows = db.patterns();
        let schemas = db.schema_resolver();
        let mut seen = crate::hash::IntSet::default();
        let mut checked = 0usize;
        for s in db.a().vinschema.as_slice() {
            let id = s.id.to_native();
            if !seen.insert(id) {
                continue;
            }
            let expected = slice_eq_range(rows, id, |p| p.vinschemaid.to_native());
            assert_eq!(db.pattern_range(id), expected, "schema {id}");
            assert_eq!(
                db.patterns_for(id).len(),
                expected.1 - expected.0,
                "patterns_for {id}"
            );
            let (vs, idx) = schemas.vinschema_and_pattern_index(id).expect("schema");
            let (vs2, idx2) = db.vinschema_and_pattern_index(id).expect("schema");
            assert!(std::ptr::eq(vs, vs2));
            assert!(std::ptr::eq(idx, idx2));
            assert!(std::ptr::eq(schemas.pattern_index(id).unwrap(), idx));
            checked += 1;
            if checked >= 128 {
                break;
            }
        }
        assert!(checked > 64, "expected to cross the 64-lookup threshold");
        assert!(db.pattern_ranges.get().is_some());
        for missing in [i32::MIN, -1, i32::MAX] {
            assert_eq!(db.pattern_range(missing), (0, 0));
            assert!(schemas.vinschema_and_pattern_index(missing).is_none());
            assert!(schemas.pattern_index(missing).is_none());
        }
    }

    #[test]
    fn lookup_ranges_keep_negative_sparse_duplicate_and_empty_names() {
        use crate::tables::LookupRow;
        let data: Vec<_> = [
            (0, -3, 0),
            (0, -1, 1),
            (0, -1, 2),
            (0, 0, u32::MAX),
            (1, i32::MIN, 3),
            (1, 0, 4),
            (1, i32::MAX, 5),
            (u16::MAX, 7, 6),
        ]
        .into_iter()
        .map(|(tag, id, name)| LookupRow { tag, id, name })
        .collect();
        let bytes = rkyv::to_bytes::<rkyv::rancor::Error>(&data).unwrap();
        let rows = rkyv::access::<rkyv::Archived<Vec<LookupRow>>, rkyv::rancor::Error>(&bytes)
            .unwrap()
            .as_slice();
        for tag in [0, 1, 2, u16::MAX] {
            let index = LookupIndex::build(rows, tag, |_| false);
            for id in [i32::MIN, -4, -3, -2, -1, 0, 1, 7, i32::MAX] {
                let expected = data
                    .iter()
                    .find(|r| r.tag == tag && r.id == id)
                    .map(|r| r.name);
                assert_eq!(
                    index.name(id).map(|(name, _)| name),
                    expected,
                    "tag {tag}, id {id}"
                );
                assert_eq!(lookup_name(rows, tag, id), expected);
            }
        }
        assert!(matches!(
            LookupIndex::build(rows, 0, |_| false),
            LookupIndex::Dense { .. }
        ));
        assert!(matches!(
            LookupIndex::build(rows, 1, |_| false),
            LookupIndex::Hashed(..)
        ));
    }

    #[test]
    fn lookup_index_matches_lower_bound_searches() {
        let Some(db) = Db::try_embedded() else { return };
        let rows = db.a().lookups.as_slice();
        let key = |r: &crate::tables::ArchivedLookupRow| (r.tag.to_native(), r.id.to_native());
        for row in rows {
            let (tag, id) = key(row);
            let first = rows.partition_point(|r| key(r) < (tag, id));
            assert_eq!(db.lookup(tag, id), Some(db.s(rows[first].name.to_native())));
            assert_eq!(
                db.lookup_scrubbed(tag, id),
                db.lookup(tag, id)
                    .map(|name| crate::scrub_value(Cow::Borrowed(name)))
            );
        }
        for tag in [0, 1, 26, 27, 39, u16::MAX] {
            for id in [i32::MIN, -1, 0, 1, 100_000, i32::MAX] {
                let first = rows.partition_point(|r| key(r) < (tag, id));
                let expected = rows
                    .get(first)
                    .filter(|r| key(r) == (tag, id))
                    .map(|r| db.s(r.name.to_native()));
                assert_eq!(db.lookup(tag, id), expected, "tag {tag}, id {id}");
            }
        }
    }

    #[test]
    fn pass_preflight_keeps_orphan_schemas_and_conversion_models() {
        use crate::tables::{serialize_artifact, Conversion, VpicData, Wmi, WmiVinSchema};
        let mut data = VpicData {
            arena_bytes: b"ABC#x#".to_vec(),
            arena_offsets: vec![0, 0, 3, 6],
            wmi: vec![
                Wmi {
                    id: 1,
                    wmi: 1,
                    manufacturerid: 1,
                    makeid: 1,
                    vehicletypeid: 2,
                    trucktypeid: 0,
                    publicavailabilitydate: 100,
                    createdon_key: 0,
                },
                Wmi {
                    id: 2,
                    wmi: 1,
                    manufacturerid: 1,
                    makeid: 1,
                    vehicletypeid: 2,
                    trucktypeid: 0,
                    publicavailabilitydate: 0,
                    createdon_key: 0,
                },
            ],
            wmi_vinschema: vec![
                WmiVinSchema {
                    id: 1,
                    wmiid: 1,
                    vinschemaid: 900,
                    yearfrom: 2000,
                    yearto: 2000,
                },
                WmiVinSchema {
                    id: 2,
                    wmiid: 2,
                    vinschemaid: 901,
                    yearfrom: 2010,
                    yearto: 2010,
                },
            ],
            // Formula rows may join an orphan schema: do not require this table.
            vinschema: vec![],
            pattern: vec![],
            element: vec![],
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
        let load = |data: &VpicData| Db::from_bytes(&serialize_artifact(data, 1)).unwrap();
        let db = load(&data);
        assert!(!db.may_have_pattern_rows("ABC", Some(2010), -1));
        assert!(!db.may_have_pattern_rows("ABC", Some(2000), 50));
        assert!(db.may_have_pattern_rows("ABC", Some(2010), 50));
        assert!(db.may_have_pattern_rows("ABC", Some(2000), 100));
        assert!(!db.may_have_pattern_rows("ABC", Some(2010), 100));
        assert!(db.may_have_pattern_rows("ABC", None, 100));
        assert!(!db.may_have_pattern_rows("ABC", Some(1900), 100));
        assert!(!db.may_have_pattern_rows("unknown", None, 100));
        data.conversion.push(Conversion {
            id: 1,
            fromelementid: 39,
            toelementid: 28,
            formula: 2,
        });
        assert!(
            load(&data).may_have_pattern_rows("ABC", Some(1900), 100),
            "a conversion-produced Model can enable vehicle-spec pattern rows"
        );
        data.conversion[0].toelementid = 26;
        assert!(!load(&data).may_have_pattern_rows("ABC", Some(1900), 100));
        data.wmi_vinschema[0].yearto = crate::tables::NULL_I32;
        let db = load(&data);
        assert!(db.may_have_pattern_rows("ABC", Some(2999), 100));
        assert!(!db.may_have_pattern_rows("ABC", Some(3000), 100));
    }

    #[test]
    fn prepared_wmi_strings_match_the_archive() {
        let db = Db::embedded_raw();
        for wmi in db.wmis() {
            let strings = db.wmi_strings(wmi);
            assert_eq!(strings.wmi, db.s(wmi.wmi.to_native()).to_ascii_uppercase());
            let vehicle = wmi.vehicletypeid.to_native();
            let expected_vehicle = (vehicle != crate::tables::NULL_I32)
                .then(|| {
                    crate::tables::element_lookup_tag(39).and_then(|tag| db.lookup(tag, vehicle))
                })
                .flatten()
                .map(|name| (vehicle.to_string(), name.to_uppercase()));
            assert_eq!(strings.vehicle, expected_vehicle);
            let manufacturer = wmi.manufacturerid.to_native();
            let expected_manufacturer = (manufacturer != crate::tables::NULL_I32).then(|| {
                let name = crate::tables::element_lookup_tag(27)
                    .and_then(|tag| db.lookup(tag, manufacturer))
                    .unwrap_or_default();
                (manufacturer.to_string(), name.to_uppercase())
            });
            assert_eq!(strings.manufacturer, expected_manufacturer);
            assert!(std::ptr::eq(strings, db.wmi_strings(wmi)));
        }
    }

    #[test]
    fn wmi_prefix_buckets_are_unique_and_bounded() {
        let chars = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ";
        let mut seen = std::collections::HashSet::new();
        for &a in chars {
            for &b in chars {
                let prefix = String::from_utf8(vec![a, b]).unwrap();
                let bucket = wmi_prefix_bucket(&prefix).unwrap();
                assert!(bucket < 36 * 36);
                assert!(seen.insert(bucket));
                assert_eq!(wmi_prefix_bucket(&(prefix + "9ABC")), Some(bucket));
            }
        }
        for text in ["", "A", "aB", "Aé", "éA", "A\0"] {
            assert_eq!(wmi_prefix_bucket(text), None);
        }
    }

    #[test]
    fn key_depth_counts_classes_once_and_skips_wildcards() {
        assert_eq!(key_vin_depth(""), 3);
        assert_eq!(key_vin_depth("CM8*"), 6);
        assert_eq!(key_vin_depth("CM8**|***"), 9);
        assert_eq!(key_vin_depth("[A-C]M8**|*A"), 11);
        assert_eq!(key_vin_depth("*****|**[0-9]"), 12);
        assert_eq!(key_vin_depth("*****|***##"), 14);
        assert_eq!(key_vin_depth("*****|**_"), 12);
        assert_eq!(key_vin_depth("*****|*********9"), 17);
        assert_eq!(key_vin_depth("[AB"), 17);
        assert_eq!(key_vin_depth("A%"), 17);
        assert_eq!(key_vin_depth("Ł"), 17);
    }

    #[test]
    fn wmi_key_depth_reaches_the_deepest_key_of_every_linked_schema() {
        let Some(db) = Db::try_embedded() else { return };
        assert_eq!(db.wmi_key_depth("1B9UT0"), None);
        let low_volume = db.wmis().iter().map(|row| db.s(row.wmi.to_native()));
        let low_volume = low_volume.filter(|wmi| wmi.len() == 6).take(3);
        for wmi in ["1HG", "JAL", "1UJ"].into_iter().chain(low_volume) {
            let deepest = db
                .wmi_ids_for_str(wmi)
                .into_iter()
                .flat_map(|id| db.wmi_vinschema_for(id))
                .flat_map(|link| db.patterns_for(link.vinschemaid.to_native()))
                .flat_map(|p| crate::errors::valid_chars_in_key(db.s(p.keys.to_native())))
                .map(|(position, _)| position + 3)
                .max()
                .unwrap_or(0)
                .max(11);
            assert_eq!(db.wmi_key_depth(wmi), Some(deepest as u8), "{wmi}");
            assert_eq!(db.wmi_key_depth(wmi), Some(deepest as u8), "{wmi} memo");
        }
    }

    #[test]
    fn packed_wmis_preserve_length_and_embedded_nuls() {
        let strings = ["", "\0", "A", "A\0", "\0A", "ABC", "AB9DEF", "ABCDEFG", "é"];
        let keys: std::collections::HashSet<_> =
            strings.iter().map(|s| packed_wmi(s).unwrap()).collect();
        assert_eq!(keys.len(), strings.len());
        assert_eq!(packed_wmi("ABCDEFGH"), None);
        assert_eq!(packed_wmi("éééé"), None);
    }

    #[test]
    fn wmi_index_preserves_row_order_and_publication_boundaries() {
        let Some(db) = Db::try_embedded() else { return };
        let all = db.wmis();
        for row in all {
            let wmi = db.s(row.wmi.to_native());
            let start = all.partition_point(|w| db.s(w.wmi.to_native()) < wmi);
            let len = all[start..].partition_point(|w| db.s(w.wmi.to_native()) <= wmi);
            let expected = &all[start..start + len];
            let ids: Vec<_> = expected.iter().map(|w| w.id.to_native()).collect();
            assert_eq!(db.wmi_ids_for_str(wmi), ids, "{wmi}");
            assert!(std::ptr::eq(db.wmi_any(wmi).unwrap(), &expected[0]));
            let date = row.publicavailabilitydate.to_native();
            for now in [i64::MIN, 0, date.saturating_sub(1), date, i64::MAX] {
                let want = expected.iter().find(|w| w.is_public(now));
                assert_eq!(
                    db.wmi_by_str(wmi, now).map(|w| w as *const _),
                    want.map(|w| w as *const _),
                    "{wmi}, clock {now}"
                );
            }
        }
        for wmi in ["", "?", "ABC\0", "not a WMI", "a longer string", "éééé"] {
            let expected: Vec<_> = all
                .iter()
                .filter(|w| db.s(w.wmi.to_native()) == wmi)
                .map(|w| w.id.to_native())
                .collect();
            assert_eq!(db.wmi_ids_for_str(wmi), expected, "{wmi:?}");
        }
    }

    #[test]
    fn spec_model_index_preserves_the_original_join_and_order() {
        let Some(db) = Db::try_embedded() else { return };
        let mut triples = std::collections::BTreeSet::new();
        for schema in db.vspecschemas() {
            for model in db.vspecschema_models_for(schema.id.to_native()) {
                triples.insert((
                    schema.makeid.to_native(),
                    model.modelid.to_native(),
                    schema.vehicletypeid.to_native(),
                ));
            }
        }
        triples.insert((-1, -1, -1));
        for (make, model, veh_type) in triples {
            let expected: Vec<i32> = db
                .vspecschemas()
                .iter()
                .filter(|s| {
                    !s.tobeqced
                        && s.makeid.to_native() == make
                        && s.vehicletypeid.to_native() == veh_type
                })
                .filter(|s| {
                    db.vspecschema_models_for(s.id.to_native())
                        .iter()
                        .any(|m| m.modelid.to_native() == model)
                })
                .map(|s| s.id.to_native())
                .collect();
            let actual: Vec<i32> = db
                .vspecschemas_for_make_model(make, model, veh_type)
                .map(|s| s.id.to_native())
                .collect();
            assert_eq!(
                actual, expected,
                "make {make}, model {model}, vt {veh_type}"
            );
        }
    }

    #[test]
    fn key_vin_depth_is_full_for_formula_with_bracket_class() {
        assert_eq!(key_vin_depth("[ABCDE]***|##"), 17);
        assert_eq!(key_vin_depth("*****|##"), 11);
    }

    #[test]
    fn untrusted_artifact_rejects_oversized_defaultvalue_element_id() {
        let mut data = crate::tables::VpicData {
            cover: Vec::new(),
            arena_bytes: vec![0],
            arena_offsets: vec![0, 0],
            wmi: Vec::new(),
            wmi_vinschema: Vec::new(),
            vinschema: Vec::new(),
            pattern: Vec::new(),
            element: Vec::new(),
            make_model: Vec::new(),
            wmi_make: Vec::new(),
            enginemodel: Vec::new(),
            enginemodelpattern: Vec::new(),
            defaultvalue: vec![crate::tables::DefaultValue {
                id: 1,
                vehicletypeid: 2,
                elementid: i32::MAX,
                defaultvalue: 0,
                defaultvalue_present: true,
                createdon_key: 0,
            }],
            vinexception: Vec::new(),
            conversion: Vec::new(),
            lookups: Vec::new(),
            vspecschema: Vec::new(),
            vspecschemapattern: Vec::new(),
            vspecpattern: Vec::new(),
            vspecschemamodel: Vec::new(),
            vspecschemayear: Vec::new(),
        };
        let bytes = crate::tables::serialize_artifact(&data, 0);
        let err = match Db::from_bytes(&bytes) {
            Ok(_) => panic!("expected oversized defaultvalue element id to be rejected"),
            Err(err) => err,
        };
        assert!(err.contains("defaultvalue element id"), "{err}");
        // Within cap still loads cleanly.
        data.defaultvalue[0].elementid = crate::tables::MAX_ELEMENT_ID;
        let ok_bytes = crate::tables::serialize_artifact(&data, 0);
        assert!(Db::from_bytes(&ok_bytes).is_ok());
    }
}
