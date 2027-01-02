//! ultravin — pure-Rust NHTSA vPIC VIN decoder engine.
//!
//! A full decode against the embedded rkyv artifact, targeting byte-for-byte
//! parity with the official Postgres `vpic.spvindecode`: WMI lookup,
//! schema/pattern matching, the layered sources (engine/formula patterns, make,
//! conversions, vehicle specs, defaults), per-element dedup and resolution, the
//! four-pass best-of model-year selection, the error codes, and the suggested-VIN
//! correction machinery. The same artifact also drives VIN generation
//! ([`generate`](fn@generate), [`sweep`], [`pairwise`], [`seeded`], and the
//! built-in cover) for
//! exercising a decoder with nothing else installed.

pub mod adaptive;
#[cfg(feature = "arrow")]
pub mod arrow_io;
mod checkdigit;
#[cfg(feature = "cli")]
pub mod cli;
mod conversion;
pub mod cover;
pub mod db;
mod decode;
mod elements;
mod errors;
pub mod generate;
mod hash;
mod ids;
mod json;
mod jsonl_write;
mod keyspec;
mod matcher;
mod native_auto;
mod native_stream;
#[cfg(feature = "parquet")]
pub mod parquet_io;
pub mod predictor;
mod resolve;
mod result_cache;
mod simd;
#[cfg(feature = "stage-trace")]
#[doc(hidden)]
pub mod stage_trace;
pub mod tables;
mod wmi;
mod year;

use std::fmt::Write as _;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

#[cfg(feature = "arrow")]
pub use arrow_io::{
    ArrowDecoder, ArrowError, ArrowOpts, ColumnNames, ELEMENT_ID_KEY, VARIABLE_KEY,
};
pub use checkdigit::check_digit;
pub use db::Db;
pub use elements::Elements;
#[doc(hidden)] // build-tooling hook (`vpic-import --stale-cache-report`), not API
pub use errors::recompute_valid_chars;
pub use generate::{generate, pairwise, seeded, sweep, Dimension, Filter, DEFAULT_INVALID_RATE};
pub use ids::{
    all_public_ids, decode_batch_ids, decode_batch_ids_at, resolve_columns, resolve_ids,
    ColumnSpec, ColumnValues, IdMeta, IdsBatch, IdsDType,
};
#[doc(hidden)]
pub use json::JsonEncoding;
pub use jsonl_write::WriteJsonlError;
pub use matcher::sqlwild_to_regex;
pub use native_auto::{
    decode_native_stream, decode_native_stream_auto_at, NativeAutoError, NativeAutoOptions,
};
pub use native_stream::{
    decode_native_stream_at, NativeBatch, NativeStreamConfig, NativeStreamError,
};
#[doc(hidden)]
pub use result_cache::result_cache_counters;
pub use wmi::{vin_descriptor, vin_wmi};

/// Identity of the decoder and the embedded NHTSA data artifact.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Provenance<'a> {
    pub data_month: &'static str,
    pub artifact_blake3: &'a str,
    pub decoder_version: &'static str,
}

/// Return the release identity carried by this build.
pub fn provenance() -> Provenance<'static> {
    Db::embedded().provenance()
}

impl Db {
    /// Identity of this decoder and loaded artifact. Artifacts from another
    /// release predate embedded month metadata, so their month is `unknown`.
    pub fn provenance(&self) -> Provenance<'_> {
        let artifact_blake3 = self.artifact_blake3();
        Provenance {
            // An override may supply a valid artifact from another month. The old
            // format does not encode its month, so do not attach this release's
            // month unless the computed content digest proves it is the pinned blob.
            data_month: if artifact_blake3 == env!("ULTRAVIN_ARTIFACT_BLAKE3") {
                env!("ULTRAVIN_DATA_MONTH")
            } else {
                "unknown"
            },
            artifact_blake3,
            decoder_version: env!("CARGO_PKG_VERSION"),
        }
    }
}

/// One resolved output element (the 15-column `spvindecode` row).
///
/// The five element-metadata columns (`group_name`/`variable`/`code`/`data_type`/
/// `decode`) borrow immutable storage owned by `Db`. Item-derived text remains
/// borrowed when it already points into the database arena and owned when
/// resolution or cleanup computed new text. This avoids per-element copies while
/// tying every borrowed field to the backing [`Db`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DecodedElement<'a> {
    pub group_name: &'a str,
    pub variable: &'a str,
    pub value: std::borrow::Cow<'a, str>,
    pub element_id: i32,
    pub attribute_id: std::borrow::Cow<'a, str>,
    pub code: &'a str,
    pub data_type: &'a str,
    pub decode: &'a str,
    pub source: std::borrow::Cow<'a, str>,
    pub pattern_id: Option<i32>,
    pub vin_schema_id: Option<i32>,
    pub keys: std::borrow::Cow<'a, str>,
    pub created_on: Option<i64>,
    pub wmi_id: Option<i32>,
    pub to_be_qced: bool,
}

/// A decoded VIN result. `'a` is the lifetime of the backing [`Db`] whose arena
/// the element-metadata columns borrow; [`decode`]/[`decode_batch`] use the
/// process-static embedded db, so they yield `DecodeResult<'static>`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DecodeResult<'a> {
    pub vin: String,
    pub wmi: String,
    pub descriptor: String,
    pub model_year: Option<i32>,
    pub error_codes: Vec<i32>,
    pub check_digit_valid: bool,
    pub corrected_vin: String,
    pub elements: Elements<'a>,
}

/// One attribute of a [`FlatResult`]: a single value, or the full list for the
/// elements that are allowed to repeat (see [`FlatResult::attributes`]).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(untagged)]
pub enum FlatValue {
    One(String),
    Many(Vec<String>),
}

/// A decoded VIN with its elements collapsed to `variable -> value`.
///
/// Same header fields as [`DecodeResult`]; `elements` is replaced by
/// `attributes`, which drops the 13 per-element provenance columns and keeps the
/// pair almost every caller actually reads. It is a full result collapsed
/// ([`Db::flatten`]); Python marshalling then builds one attribute entry
/// instead of a 15-key dict per element.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct FlatResult<'a> {
    pub vin: String,
    pub wmi: String,
    pub descriptor: String,
    pub model_year: Option<i32>,
    pub error_codes: Vec<i32>,
    pub check_digit_valid: bool,
    pub corrected_vin: String,
    /// `variable -> value`, in the element order of [`DecodeResult::elements`].
    /// Kept as ordered pairs rather than a map so the order survives into
    /// Python/JSON; the keys are unique, so it serializes as a JSON object.
    #[serde(serialize_with = "serialize_pairs")]
    pub attributes: Vec<(&'a str, FlatValue)>,
}

fn serialize_pairs<S: serde::Serializer>(
    pairs: &[(&str, FlatValue)],
    s: S,
) -> Result<S::Ok, S::Error> {
    s.collect_map(pairs.iter().map(|(k, v)| (k, v)))
}

impl<'a> From<DecodeResult<'a>> for FlatResult<'a> {
    /// Collapse `elements` to `attributes`.
    ///
    /// The dedup-exempt elements ([`tables::EXEMPT_ELEMENTS`] — `Note`,
    /// `Other Engine Info`, …) are the only ones the decoder may emit more than
    /// once per VIN, and each row is an independent note rather than a competing
    /// value. They are therefore **always** [`FlatValue::Many`], even at length
    /// one, so a consumer's field type never depends on the data in front of it.
    /// Every other variable takes its first occurrence; a second one is
    /// unreachable with the current archive (no model maps to more than one make)
    /// and would be a data change worth catching in the refresh gates.
    fn from(r: DecodeResult<'a>) -> Self {
        let attributes = flat_values(flatten_values(
            r.elements
                .into_iter()
                .map(|e| (e.variable, e.element_id, e.value.into_owned())),
        ));
        FlatResult {
            vin: r.vin,
            wmi: r.wmi,
            descriptor: r.descriptor,
            model_year: r.model_year,
            error_codes: r.error_codes,
            check_digit_valid: r.check_digit_valid,
            corrected_vin: r.corrected_vin,
            attributes,
        }
    }
}

/// One attribute's value or values, as [`FlatValue`] holds them, of any
/// value type ([`Db::flatten_map`]). Not part of the API.
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Flat<V> {
    One(V),
    Many(Vec<V>),
}

fn flat_values(attributes: Vec<(&str, Flat<String>)>) -> Vec<(&str, FlatValue)> {
    let value = |value| match value {
        Flat::One(value) => FlatValue::One(value),
        Flat::Many(values) => FlatValue::Many(values),
    };
    // Same layout: the collect reuses the allocation.
    (attributes.into_iter())
        .map(|(name, flat)| (name, value(flat)))
        .collect()
}

/// Keep the first value for each variable name, collecting repeatable notes.
fn flatten_values<'a, V>(
    values: impl Iterator<Item = (&'a str, i32, V)>,
) -> Vec<(&'a str, Flat<V>)> {
    let mut attributes: Vec<(&'a str, Flat<V>)> = Vec::with_capacity(values.size_hint().0);
    let mut seen: std::collections::HashMap<&'a str, usize, hash::FxBuildHasher> =
        std::collections::HashMap::default();
    for (variable, element_id, value) in values {
        match seen.get(variable) {
            Some(&i) => {
                if let (_, Flat::Many(list)) = &mut attributes[i] {
                    list.push(value);
                }
            }
            None => {
                seen.insert(variable, attributes.len());
                let value = if tables::is_exempt(element_id) {
                    Flat::Many(vec![value])
                } else {
                    Flat::One(value)
                };
                attributes.push((variable, value));
            }
        }
    }
    attributes
}

/// With unique variable names and element-sorted rows, repeats are adjacent.
/// External databases with duplicate names retain the general name-based path.
fn flatten_unique_variables<'a, V>(
    values: impl Iterator<Item = (&'a str, i32, V)>,
) -> Vec<(&'a str, Flat<V>)> {
    let mut attributes: Vec<(&str, Flat<V>)> = Vec::with_capacity(values.size_hint().0);
    let mut previous = None;
    for (name, id, value) in values {
        if previous == Some(id) {
            if let Some((_, Flat::Many(list))) = attributes.last_mut() {
                list.push(value);
            }
        } else {
            previous = Some(id);
            attributes.push((
                name,
                if tables::is_exempt(id) {
                    Flat::Many(vec![value])
                } else {
                    Flat::One(value)
                },
            ));
        }
    }
    attributes
}

/// The element's `Decode` text when it is one `project` emits, `None` when the
/// element never reaches output (no Decode text, or private). The single gate for
/// "can this element appear in a result", shared by the projection, the
/// multi-valued list and the exported element table so they cannot drift.
pub fn public_decode<'a>(db: &'a Db, e: &'a tables::ArchivedElement) -> Option<&'a str> {
    let decode = db.s(e.decode.to_native());
    (e.decode_present && !decode.is_empty() && !e.isprivate).then_some(decode)
}

/// The variable names whose [`FlatResult`] value is always a list. Only the
/// exempt elements that can actually reach output — an exempt element the
/// projection filters out is never a key, so advertising it would be a lie.
pub fn multi_valued_variables(db: &Db) -> Vec<&str> {
    tables::EXEMPT_ELEMENTS
        .iter()
        .filter_map(|id| db.element_by_id(*id))
        .filter(|e| public_decode(db, e).is_some())
        .map(|e| db.s(e.name.to_native()))
        .collect()
}

fn opt_i32(v: i32) -> Option<i32> {
    if v == tables::NULL_I32 {
        None
    } else {
        Some(v)
    }
}

fn opt_i64(v: i64) -> Option<i64> {
    if v == tables::NULL_I64 {
        None
    } else {
        Some(v)
    }
}

#[cold]
#[inline(never)]
fn scrub_owned(s: &str) -> String {
    s.replace(['\t', '\r', '\n'], " ")
}

/// Column builders can copy clean borrowed text directly into their final
/// buffers; only values containing control characters need an intermediate.
#[inline]
pub(crate) fn scrub_value(v: std::borrow::Cow<'_, str>) -> std::borrow::Cow<'_, str> {
    if has_line_control(v.as_bytes()) {
        std::borrow::Cow::Owned(scrub_owned(&v))
    } else {
        v
    }
}

/// Scrub line-control bytes in place without moving `Cow` on clean values.
#[cfg(feature = "parquet")]
#[inline]
pub(crate) fn scrub_value_in_place(v: &mut std::borrow::Cow<'_, str>) {
    if has_line_control(v.as_bytes()) {
        *v = std::borrow::Cow::Owned(scrub_owned(v));
    }
}

/// Whether `bytes` holds a tab, CR or LF. Values are short and almost never
/// contain one, so test eight bytes at a time for any byte below 0x0E and
/// look closer only then.
pub(crate) fn has_line_control(bytes: &[u8]) -> bool {
    const ONES: u64 = u64::from_ne_bytes([1; 8]);
    let below_0e = |word: [u8; 8]| {
        let w = u64::from_ne_bytes(word);
        w.wrapping_sub(ONES * 0x0E) & !w & (ONES * 0x80)
    };
    let suspect = match bytes.last_chunk::<8>() {
        // The final (possibly overlapping) word covers the tail.
        Some(&last) => {
            let (words, _) = bytes.as_chunks::<8>();
            words
                .iter()
                .fold(below_0e(last), |acc, &w| acc | below_0e(w))
        }
        None => bytes.iter().fold(0, |acc, &b| acc | u64::from(b < 0x0E)),
    };
    suspect != 0 && bytes.iter().any(|b| matches!(b, b'\t' | b'\r' | b'\n'))
}

/// Convert Unix epoch seconds to the calendar year (Hinnant's civil algorithm).
fn epoch_to_year(secs: i64) -> i32 {
    let days = secs.div_euclid(86400);
    let z = days + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }) as i32
}

/// Unix epoch seconds by the system clock, saturating to 0 before 1970.
fn now_secs() -> i64 {
    #[cfg(test)]
    if let Some(secs) = clock_tests::read_clock() {
        return secs;
    }
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The current model year by the system clock, as the decoder reckons it.
pub fn current_year() -> i32 {
    let secs = now_secs();
    epoch_to_year(secs)
}

/// "Now" in the units [`decode_with`], [`decode_full`] and [`generate`](fn@generate) take.
///
/// Those take the clock as an argument so their output is a pure function of
/// their inputs; this is the one place that reads it, for callers who do want
/// the system clock.
pub fn now_micros() -> i64 {
    now_secs() * 1_000_000
}

/// The model year a given clock reading falls in, in the units [`now_micros`]
/// returns. [`current_year`] is this applied to the system clock.
///
/// A caller who supplies its own clock should derive the year from that same
/// reading so the instant and its calendar-year window cannot straddle midnight
/// on New Year's Eve.
pub fn current_year_at(now_micros: i64) -> i32 {
    epoch_to_year(now_micros.div_euclid(1_000_000))
}

/// Decode a VIN using the embedded database and the system clock.
///
/// `year` is the optional caller-supplied model year (the proc's `@year`): when
/// it lands in `[1980, current_year + 2]` and differs from the VIN-derived
/// candidates it gets its own decode pass, which competes in the best-pass
/// scoring (with the +10000 bonus for a pass whose decoded year matches it).
/// In or out of that window, a caller year that contradicts a pass's decoded
/// year flags error 12 on that pass. A VIN whose year NHTSA pins by descriptor
/// (`vpic.VinDescriptor`) keeps that year whatever the caller passes.
pub fn decode(input: &str, year: Option<i32>) -> DecodeResult<'static> {
    Db::embedded().decode(input, year)
}

/// [`decode`] at an explicit instant, for reproducible decoding.
pub fn decode_at(input: &str, year: Option<i32>, now_micros: i64) -> DecodeResult<'static> {
    Db::embedded().decode_at(input, year, now_micros)
}

/// [`decode`] with the [`FlatResult`] shape: elements collapsed to
/// `variable -> value`, the 13 per-element provenance columns dropped.
pub fn decode_flat(input: &str, year: Option<i32>) -> FlatResult<'static> {
    decode_flat_at(input, year, now_micros())
}

/// [`decode_flat`] at an explicit instant.
pub fn decode_flat_at(input: &str, year: Option<i32>, now_micros: i64) -> FlatResult<'static> {
    let db = Db::embedded();
    let mut workspace = DecodeWorkspace::default();
    decode_items_with_workspace(
        db,
        input,
        now_micros,
        current_year_at(now_micros),
        year,
        &mut workspace,
    )
    .into_flat_with_workspace(&mut workspace)
}

/// Decode a VIN against an explicit database and clock (injectable for tests),
/// with no caller-supplied model year.
pub fn decode_with<'a>(
    db: &'a Db,
    input: &str,
    now_micros: i64,
    current_year: i32,
) -> DecodeResult<'a> {
    decode_full(db, input, now_micros, current_year, None)
}

/// Decode many VINs in parallel over the shared (immutable) embedded archive.
///
/// The clock is read once so a batch is internally consistent; the VINs are
/// then decoded on the native stream's workers ([`Db::decode_batch_stream_at`]),
/// which reuse the results of VINs differing only by serial. Output order
/// matches `inputs`. `years` optionally supplies a caller model year per VIN
/// (the batch equivalent of [`decode`]'s `year` — vPIC's batch API carries one
/// per line); a missing entry or a `None` decodes that VIN with no year.
/// Per-VIN output is identical to calling [`decode`] with the matching year.
pub fn decode_batch(
    inputs: &[String],
    years: Option<&[Option<i32>]>,
) -> Vec<DecodeResult<'static>> {
    Db::embedded().decode_batch(inputs, years)
}

/// [`decode_batch`] at an explicit instant.
pub fn decode_batch_at(
    inputs: &[String],
    years: Option<&[Option<i32>]>,
    now_micros: i64,
) -> Vec<DecodeResult<'static>> {
    Db::embedded().decode_batch_at(inputs, years, now_micros)
}

/// [`decode_batch`] with the [`FlatResult`] shape: each result is flattened
/// ([`Db::flatten`]) on the decode workers.
pub fn decode_batch_flat(
    inputs: &[String],
    years: Option<&[Option<i32>]>,
) -> Vec<FlatResult<'static>> {
    Db::embedded().decode_batch_flat(inputs, years)
}

/// [`decode_batch_flat`] at an explicit instant.
pub fn decode_batch_flat_at(
    inputs: &[String],
    years: Option<&[Option<i32>]>,
    now_micros: i64,
) -> Vec<FlatResult<'static>> {
    Db::embedded().decode_batch_flat_at(inputs, years, now_micros)
}

/// Header fields passed to [`RawFlatBuilder::begin`] during direct raw-to-flat
/// encoding without allocating intermediate [`DecodedElement`]s.
#[doc(hidden)]
pub struct RawFlatHeader<'a> {
    pub vin: &'a str,
    pub wmi: &'a str,
    pub descriptor: &'a str,
    pub corrected_vin: &'a str,
    pub model_year: Option<i32>,
    pub error_codes: Vec<i32>,
    pub check_digit_valid: bool,
}

/// Borrowed attribute value passed to [`RawFlatBuilder::attr`] in output order.
#[doc(hidden)]
pub enum RawFlatValue<'a> {
    One(&'a str),
    ManyFirst(&'a str),
    ManyNext(&'a str),
}

/// Zero-allocation sink for building custom flat rows directly from [`RawResult`].
#[doc(hidden)]
pub trait RawFlatBuilder<'a> {
    type Out;
    fn begin(&mut self, header: RawFlatHeader<'_>, attr_hint: usize);
    fn attr(&mut self, name: &'a str, value: RawFlatValue<'_>);
    fn finish(self) -> Self::Out;
}

/// The decode API against an explicit database, for a [`Db`] you loaded yourself
/// ([`Db::open`] / [`Db::from_bytes`]). The free functions above are these three
/// on [`Db::embedded`]; results borrow the `Db`'s arena for the element metadata.
impl Db {
    /// [`decode`](fn@decode) against this database, with the system clock.
    pub fn decode(&self, input: &str, year: Option<i32>) -> DecodeResult<'_> {
        let secs = now_secs();
        decode_full(self, input, secs * 1_000_000, epoch_to_year(secs), year)
    }

    /// [`Db::decode`] at an explicit instant.
    pub fn decode_at(&self, input: &str, year: Option<i32>, now_micros: i64) -> DecodeResult<'_> {
        decode_full(self, input, now_micros, current_year_at(now_micros), year)
    }

    /// [`decode_batch`](fn@decode_batch) against this database.
    pub fn decode_batch(
        &self,
        inputs: &[String],
        years: Option<&[Option<i32>]>,
    ) -> Vec<DecodeResult<'_>> {
        self.decode_batch_at(inputs, years, now_micros())
    }

    /// [`Db::decode_batch`] at an explicit instant.
    pub fn decode_batch_at(
        &self,
        inputs: &[String],
        years: Option<&[Option<i32>]>,
        now_micros: i64,
    ) -> Vec<DecodeResult<'_>> {
        if inputs.len() < STREAM_MIN_ROWS {
            return batch_at(self, inputs, years, now_micros, |_, r| r.full());
        }
        let mut out = DirectOut::new(inputs.len());
        let writer = out.writer();
        self.batch_stream_at(
            inputs,
            years,
            now_micros,
            |batch| {
                for (index, result) in batch.take() {
                    // SAFETY: each input index appears in exactly one batch.
                    unsafe { writer.write(index, result) };
                }
            },
            |_, ()| {},
        )
        .expect("native decode workers");
        out.into_vec()
    }

    /// [`Db::decode_batch_at`], but each batch of results is lent to
    /// `consume` as soon as it is decoded, and its storage is reused after:
    /// the decode keeps a bounded number of results alive, not all of them.
    /// Batches arrive grouped by VIN prefix for locality, not in input
    /// order; [`NativeBatch::input_indices`] gives each result's input
    /// position. This is the batch calls' engine, the native stream
    /// ([`Db::decode_native_stream_at`]) with one caller year per VIN and
    /// the automatic plan without calibration; a call shorter than 8,192
    /// VINs instead decodes directly and lends all its results as one batch.
    ///
    /// The stream's workers are jobs on ultravin's decoder pool, so it must
    /// not be called from one of that pool's threads (`consume` included);
    /// debug builds assert this.
    pub fn decode_batch_stream_at<'db, F>(
        &'db self,
        inputs: &[String],
        years: Option<&[Option<i32>]>,
        now_micros: i64,
        mut consume: F,
    ) -> Result<(), NativeStreamError>
    where
        F: for<'batch> FnMut(NativeBatch<'batch, 'db>),
    {
        if inputs.len() < STREAM_MIN_ROWS {
            let mut results = batch_at(self, inputs, years, now_micros, |_, r| Some(r.full()));
            if !results.is_empty() {
                consume(NativeBatch::whole(&mut results));
            }
            return Ok(());
        }
        self.batch_stream_at(
            inputs,
            years,
            now_micros,
            |_| {},
            |batch, ()| consume(batch),
        )
    }

    /// [`Self::decode_batch_stream_at`] over `&str` slices for `ultravin-py`,
    /// avoiding one heap `String` per input VIN. Not part of the API.
    #[doc(hidden)]
    pub fn decode_batch_stream_strs_at<'db, F>(
        &'db self,
        inputs: &[&str],
        years: Option<&[Option<i32>]>,
        now_micros: i64,
        mut consume: F,
    ) -> Result<(), NativeStreamError>
    where
        F: for<'batch> FnMut(NativeBatch<'batch, 'db>),
    {
        if inputs.len() < STREAM_MIN_ROWS {
            let mut results = batch_at(self, inputs, years, now_micros, |_, r| Some(r.full()));
            if !results.is_empty() {
                consume(NativeBatch::whole(&mut results));
            }
            return Ok(());
        }
        self.batch_stream_at(
            inputs,
            years,
            now_micros,
            |_| {},
            |batch, ()| consume(batch),
        )
    }

    /// [`Db::decode_batch_stream_at`] with a converter run on the workers,
    /// streaming every call however short.
    pub(crate) fn batch_stream_at<'db, S, T, C, F>(
        &'db self,
        inputs: &[S],
        years: Option<&[Option<i32>]>,
        now_micros: i64,
        convert: C,
        mut consume: F,
    ) -> Result<(), NativeStreamError>
    where
        S: AsRef<str> + Sync,
        T: Send,
        C: Fn(&mut NativeBatch<'_, 'db>) -> T + Sync,
        F: for<'batch> FnMut(NativeBatch<'batch, 'db>, T),
    {
        let order = install_batch_work(|| locality_order(inputs));
        let already_sorted = order.is_none();
        self.stream_with_table_at_try(
            inputs,
            order.as_deref(),
            already_sorted,
            false,
            native_stream::Years::each(years),
            now_micros,
            native_auto::batch_config(inputs.len()),
            &result_cache::Table::new(result_cache::configured_entries().min(inputs.len())),
            convert,
            |batch, output| {
                consume(batch, output);
                Ok::<(), std::convert::Infallible>(())
            },
        )
        .map_err(|err| match err {
            native_stream::StreamConsumerError::Stream(err) => err,
            native_stream::StreamConsumerError::Consumer(never) => match never {},
        })
    }

    /// [`Self::batch_stream_at`] with a precomputed locality ordering.
    fn batch_stream_ordered_at<'db, S, T, C, F>(
        &'db self,
        inputs: &[S],
        years: Option<&[Option<i32>]>,
        now_micros: i64,
        order: Option<&[u32]>,
        convert: C,
        mut consume: F,
    ) -> Result<(), NativeStreamError>
    where
        S: AsRef<str> + Sync,
        T: Send,
        C: Fn(&mut NativeBatch<'_, 'db>) -> T + Sync,
        F: for<'batch> FnMut(NativeBatch<'batch, 'db>, T),
    {
        let already_sorted = order.is_none();
        self.stream_with_table_at_try(
            inputs,
            order,
            already_sorted,
            false,
            native_stream::Years::each(years),
            now_micros,
            native_auto::batch_config(inputs.len()),
            &result_cache::Table::new(result_cache::configured_entries().min(inputs.len())),
            convert,
            |batch, output| {
                consume(batch, output);
                Ok::<(), std::convert::Infallible>(())
            },
        )
        .map_err(|err| match err {
            native_stream::StreamConsumerError::Stream(err) => err,
            native_stream::StreamConsumerError::Consumer(never) => match never {},
        })
    }

    /// [`Db::decode_batch_stream_at`], but `convert` turns each result into a
    /// `T` on the workers, and `consume` gets each batch's values paired with
    /// their input positions; batches arrive grouped by VIN prefix, not in
    /// input order. A call shorter than 8,192 VINs decodes directly and hands
    /// over all its values at once. It must not be called from a
    /// decoder-pool thread either.
    pub fn decode_batch_map_at<'db, T, C, F>(
        &'db self,
        inputs: &[String],
        years: Option<&[Option<i32>]>,
        now_micros: i64,
        convert: C,
        mut consume: F,
    ) -> Result<(), NativeStreamError>
    where
        T: Send,
        C: Fn(&DecodeResult<'db>) -> T + Sync,
        F: FnMut(Vec<(usize, T)>),
    {
        if inputs.len() < STREAM_MIN_ROWS {
            let values = batch_at(self, inputs, years, now_micros, |i, r| {
                (i, convert(&r.full()))
            });
            if !values.is_empty() {
                consume(values);
            }
            return Ok(());
        }
        let convert = |batch: &mut NativeBatch<'_, 'db>| {
            let values = batch.iter().map(&convert);
            batch.input_indices().zip(values).collect::<Vec<_>>()
        };
        self.batch_stream_at(inputs, years, now_micros, convert, |_, values| {
            consume(values)
        })
    }

    /// [`Db::decode_batch_map_at`] for `ultravin-py`, which builds Python
    /// objects once per result: `convert` also learns whether an earlier row
    /// of the same batch had the same result id, and `consume` gets each
    /// value with its row's id ([`NativeBatch::result_ids`]; `None` in a
    /// call short enough to decode directly). Not part of the API.
    #[doc(hidden)]
    pub fn decode_batch_map_ids_at<'db, T, C, F>(
        &'db self,
        inputs: &[String],
        years: Option<&[Option<i32>]>,
        now_micros: i64,
        convert: C,
        consume: F,
    ) -> Result<(), NativeStreamError>
    where
        T: Send,
        C: Fn(&DecodeResult<'db>, bool) -> T + Sync,
        F: FnMut(Vec<(usize, Option<u64>, T)>),
    {
        self.decode_batch_map_ids_slice_at(
            inputs,
            years,
            now_micros,
            |_, r, rep| convert(r, rep),
            consume,
        )
    }

    /// Decode a single input directly into a [`RawFlatBuilder`]. Not part of the API.
    #[doc(hidden)]
    pub fn decode_flat_single_at<'db, B: RawFlatBuilder<'db>>(
        &'db self,
        input: &str,
        year: Option<i32>,
        now_micros: i64,
        builder: B,
    ) -> B::Out {
        let mut ws = DecodeWorkspace::default();
        let current_year = current_year_at(now_micros);
        let raw = decode_items_with_workspace(self, input, now_micros, current_year, year, &mut ws);
        raw.into_flat_with_builder(&mut ws, builder)
    }

    /// Decode a batch into flat rows, bypassing [`DecodeResult`], [`DecodedElement`],
    /// and the result cache on small or low-locality batches while keeping result-id
    /// repeat detection on high-locality batches. Not part of the API.
    #[doc(hidden)]
    #[allow(clippy::too_many_arguments)]
    pub fn decode_batch_flat_rows_slice_at<'db, S, T, B, MakeB, CStream, F>(
        &'db self,
        inputs: &[S],
        years: Option<&[Option<i32>]>,
        now_micros: i64,
        make_builder: MakeB,
        stream: CStream,
        mut consume: F,
    ) -> Result<(), NativeStreamError>
    where
        S: AsRef<str> + Sync,
        T: Send,
        B: RawFlatBuilder<'db, Out = T>,
        MakeB: Fn() -> B + Sync,
        CStream: Fn(usize, &DecodeResult<'db>, bool) -> T + Sync,
        F: FnMut(Vec<(usize, Option<u64>, T)>),
    {
        if inputs.len() < STREAM_MIN_ROWS {
            let current_year = current_year_at(now_micros);
            if inputs.len() >= 1_024 {
                use rayon::prelude::*;
                let order = install_batch_work(|| locality_order(inputs));
                let indices: Vec<usize> = match order {
                    Some(order) => order.into_iter().map(|i| i as usize).collect(),
                    None => (0..inputs.len()).collect(),
                };
                let chunks: Vec<Vec<(usize, Option<u64>, T)>> = install_batch_work(|| {
                    indices
                        .par_chunks(DIRECT_FLAT_CHUNK)
                        .map_init(DecodeWorkspace::default, |workspace, chunk| {
                            let mut out = Vec::with_capacity(chunk.len());
                            for &index in chunk {
                                let raw = decode_items_with_workspace(
                                    self,
                                    inputs[index].as_ref(),
                                    now_micros,
                                    current_year,
                                    year_at(years, index),
                                    workspace,
                                );
                                out.push((
                                    index,
                                    None,
                                    raw.into_flat_with_builder(workspace, make_builder()),
                                ));
                            }
                            out
                        })
                        .collect()
                });
                for chunk in chunks {
                    if !chunk.is_empty() {
                        consume(chunk);
                    }
                }
                return Ok(());
            }
            let values: Vec<(usize, Option<u64>, T)> = {
                let mut ws = DecodeWorkspace::default();
                inputs
                    .iter()
                    .enumerate()
                    .map(|(i, inp)| {
                        let raw = decode_items_with_workspace(
                            self,
                            inp.as_ref(),
                            now_micros,
                            current_year,
                            year_at(years, i),
                            &mut ws,
                        );
                        (i, None, raw.into_flat_with_builder(&mut ws, make_builder()))
                    })
                    .collect()
            };
            if !values.is_empty() {
                consume(values);
            }
            return Ok(());
        }
        let order = install_batch_work(|| locality_order(inputs));
        if low_prefix_locality_ordered(inputs, order.as_deref()) {
            use rayon::prelude::*;
            let current_year = current_year_at(now_micros);
            let indices: Vec<usize> = match order {
                Some(order) => order.into_iter().map(|i| i as usize).collect(),
                None => (0..inputs.len()).collect(),
            };
            const WAVE_ROWS: usize = DIRECT_FLAT_CHUNK * 64;
            for wave in indices.chunks(WAVE_ROWS) {
                let chunks: Vec<Vec<(usize, Option<u64>, T)>> = install_batch_work(|| {
                    wave.par_chunks(DIRECT_FLAT_CHUNK)
                        .map_init(DecodeWorkspace::default, |workspace, chunk| {
                            let mut out = Vec::with_capacity(chunk.len());
                            for &index in chunk {
                                let raw = decode_items_with_workspace(
                                    self,
                                    inputs[index].as_ref(),
                                    now_micros,
                                    current_year,
                                    year_at(years, index),
                                    workspace,
                                );
                                out.push((
                                    index,
                                    None,
                                    raw.into_flat_with_builder(workspace, make_builder()),
                                ));
                            }
                            out
                        })
                        .collect()
                });
                for chunk in chunks {
                    consume(chunk);
                }
            }
            return Ok(());
        }
        let convert = |batch: &mut NativeBatch<'_, 'db>| {
            let mut seen = [u64::MAX; 64];
            let rows = batch.input_indices().zip(batch.iter());
            rows.zip(batch.result_ids())
                .map(|((index, result), &id)| {
                    let slot = &mut seen[id as usize % seen.len()];
                    let repeat = *slot == id;
                    *slot = id;
                    (index, Some(id), stream(index, result, repeat))
                })
                .collect::<Vec<_>>()
        };
        self.batch_stream_ordered_at(
            inputs,
            years,
            now_micros,
            order.as_deref(),
            convert,
            |_, v| consume(v),
        )
    }

    /// [`Self::decode_batch_map_ids_at`] over any `&[S]` (`&str`, `String`),
    /// passing each row's input index to `convert`. Not part of the API.
    #[doc(hidden)]
    pub fn decode_batch_map_ids_slice_at<'db, S, T, C, F>(
        &'db self,
        inputs: &[S],
        years: Option<&[Option<i32>]>,
        now_micros: i64,
        convert: C,
        mut consume: F,
    ) -> Result<(), NativeStreamError>
    where
        S: AsRef<str> + Sync,
        T: Send,
        C: Fn(usize, &DecodeResult<'db>, bool) -> T + Sync,
        F: FnMut(Vec<(usize, Option<u64>, T)>),
    {
        if inputs.len() < STREAM_MIN_ROWS {
            let values = batch_at(self, inputs, years, now_micros, |i, r| {
                (i, None, convert(i, &r.full(), false))
            });
            if !values.is_empty() {
                consume(values);
            }
            return Ok(());
        }
        let convert = |batch: &mut NativeBatch<'_, 'db>| {
            // Recent ids of the batch; a repeat it forgets is converted again.
            let mut seen = [u64::MAX; 64];
            let rows = batch.input_indices().zip(batch.iter());
            rows.zip(batch.result_ids())
                .map(|((index, result), &id)| {
                    let slot = &mut seen[id as usize % seen.len()];
                    let repeat = *slot == id;
                    *slot = id;
                    (index, Some(id), convert(index, result, repeat))
                })
                .collect::<Vec<_>>()
        };
        self.batch_stream_at(inputs, years, now_micros, convert, |_, values| {
            consume(values)
        })
    }

    /// JSON of every input, full or flat: an array, or with `jsonl` one
    /// object per line, each line ending in a newline. Workers write each
    /// row's text, once per result id they see, and the decoder pool copies
    /// the rows into place.
    #[doc(hidden)]
    pub fn batch_json_slice_at<S: AsRef<str> + Sync>(
        &self,
        inputs: &[S],
        years: Option<&[Option<i32>]>,
        now_micros: i64,
        full: bool,
        jsonl: bool,
    ) -> String {
        if inputs.len() >= STREAM_MIN_ROWS {
            let order = install_batch_work(|| locality_order(inputs));
            let low_locality = low_prefix_locality_ordered(inputs, order.as_deref());
            if full && low_locality {
                return json::encode_batch_full_two_pass(
                    self,
                    inputs,
                    years,
                    now_micros,
                    order.as_deref(),
                    jsonl,
                    false,
                )
                .0;
            }
            if !full && !low_locality {
                if order.is_none() {
                    return self
                        .batch_json_flat_direct_at(inputs, years, now_micros, jsonl, false)
                        .0;
                }
                let (batches, _) =
                    self.batch_json_flat_cached_at(inputs, years, now_micros, jsonl, order, false);
                return json::join(batches, jsonl);
            }
            if full || inputs.len() >= FLAT_STREAM_MIN_ROWS {
                let batches = self
                    .batch_json_rows_with_order_at(inputs, years, now_micros, full, jsonl, order);
                return json::join(batches, jsonl);
            }
        }
        let batches = self.batch_json_rows_at(inputs, years, now_micros, full, jsonl);
        json::join(batches, jsonl)
    }

    /// [`Self::batch_json_slice_at`] returning [`JsonEncoding`] so `ultravin-py`
    /// can hand pure-ASCII or Latin-1 batches directly to CPython's fast decoders.
    #[doc(hidden)]
    pub fn batch_json_for_python_at<S: AsRef<str> + Sync>(
        &self,
        inputs: &[S],
        years: Option<&[Option<i32>]>,
        now_micros: i64,
        full: bool,
        jsonl: bool,
    ) -> JsonEncoding {
        if inputs.len() >= STREAM_MIN_ROWS {
            let order = install_batch_work(|| locality_order(inputs));
            let low_locality = low_prefix_locality_ordered(inputs, order.as_deref());
            if full && low_locality {
                let (text, kind) = json::encode_batch_full_two_pass(
                    self,
                    inputs,
                    years,
                    now_micros,
                    order.as_deref(),
                    jsonl,
                    true,
                );
                return json::into_json_encoding(text, kind);
            }
            if !full && !low_locality {
                if order.is_none() {
                    let (text, kind) =
                        self.batch_json_flat_direct_at(inputs, years, now_micros, jsonl, true);
                    return json::into_json_encoding(text, kind);
                }
                let (batches, kind) =
                    self.batch_json_flat_cached_at(inputs, years, now_micros, jsonl, order, true);
                let text = json::join(batches, jsonl);
                return json::into_json_encoding(text, kind);
            }
            if full || inputs.len() >= FLAT_STREAM_MIN_ROWS {
                let batches = self
                    .batch_json_rows_with_order_at(inputs, years, now_micros, full, jsonl, order);
                return json::join_for_python(batches, jsonl);
            }
        }
        let batches = self.batch_json_rows_at(inputs, years, now_micros, full, jsonl);
        json::join_for_python(batches, jsonl)
    }

    /// Encode a contiguous (`order.is_none()`) high-locality flat-JSON batch
    /// directly into one exact-sized output buffer in two passes over
    /// `DIRECT_FLAT_PLAN_CHUNK`-row chunks:
    ///
    /// - Pass 1 resolves every row via [`result_cache::FlatJsonTable`] without
    ///   copying clean cache-hit bytes, storing only deduplicated `Arc` tails
    ///   and encoded bytes for misses/ineligible/sanitized rows.
    /// - Pass 2 streams each chunk once straight into its disjoint prefix-sum
    ///   offset in the final `Vec<u8>`.
    ///
    /// Returns the serialized JSON and, when `track_encoding` is `true`, the
    /// exact maximum UTF-8 width (`0` = ASCII, `1` = Latin-1, `2` = wider UTF-8).
    fn batch_json_flat_direct_at<S: AsRef<str> + Sync>(
        &self,
        inputs: &[S],
        years: Option<&[Option<i32>]>,
        now_micros: i64,
        jsonl: bool,
        track_encoding: bool,
    ) -> (String, u8) {
        use rayon::prelude::*;

        #[derive(Clone, Copy)]
        struct TailSlice {
            ptr: *const u8,
            len: usize,
        }

        // SAFETY: Each `TailSlice` points into an immutable `Box<[u8]>` owned
        // by an `Arc<result_cache::FlatJsonEntry>` in the same `FlatChunkPlan`'s
        // `_tails`, which stays alive until after Pass 2 finishes reading it.
        unsafe impl Send for TailSlice {}

        struct FlatChunkPlan {
            tail_slices: Vec<TailSlice>,
            _tails: Vec<Arc<result_cache::FlatJsonEntry>>,
            miss_bytes: Vec<u8>,
            ops: Vec<u32>,
            total_bytes: usize,
            max_kind: u8,
        }

        #[derive(Clone, Copy)]
        struct RawOutPtr(*mut u8);

        // SAFETY: Pass 2 writes strictly disjoint byte ranges
        // `[chunk_starts[i] .. chunk_starts[i] + plans[i].total_bytes)` inside
        // `open..total_len` of one pre-allocated `Vec<u8>`.
        unsafe impl Send for RawOutPtr {}
        unsafe impl Sync for RawOutPtr {}

        let total = inputs.len();
        if total == 0 {
            return (if jsonl { String::new() } else { "[]".into() }, 0);
        }
        let current_year = current_year_at(now_micros);
        let chunk_size = DIRECT_FLAT_PLAN_CHUNK;
        let base_delim = if jsonl { b'\n' } else { b',' };
        let table = result_cache::FlatJsonTable::new(result_cache::configured_entries().min(total));

        // Pass 1: build per-chunk plans with zero copies for clean cache hits.
        let plans: Vec<FlatChunkPlan> = install_batch_work(|| {
            inputs
                .par_chunks(chunk_size)
                .enumerate()
                .map_init(
                    || {
                        (
                            DecodeWorkspace::default(),
                            result_cache::FlatJsonWorker::default(),
                            String::new(),
                        )
                    },
                    |(workspace, flat_worker, sanitized), (chunk_idx, chunk)| {
                        let start_index = chunk_idx * chunk_size;
                        let mut tails: Vec<Arc<result_cache::FlatJsonEntry>> = Vec::new();
                        let mut tail_slices: Vec<TailSlice> = Vec::new();
                        let mut miss_bytes: Vec<u8> = Vec::new();
                        let mut ops: Vec<u32> = Vec::with_capacity(chunk.len());
                        let mut total_bytes = 0usize;
                        let mut max_kind = 0u8;
                        let mut tail_cache = [(0u64, 0u32); 32];
                        let mut tail_valid = 0u32;

                        for (offset, input_s) in chunk.iter().enumerate() {
                            let input = input_s.as_ref();
                            let caller_year = year_at(years, start_index + offset);
                            let mut miss = None;
                            let mut probed_vin = input;
                            let mut handled = false;

                            if flat_worker.wants_probe(&table) {
                                if input.len() == 17 {
                                    match flat_worker.probe(&table, self, input, caller_year) {
                                        result_cache::FlatProbe::Hit(hit) => {
                                            debug_assert!(simd::is_clean_vin_ascii_17(
                                                input.as_bytes().try_into().expect("17 bytes")
                                            ));
                                            let hit_id = hit.id();
                                            let tail_kind = hit.utf8_kind();
                                            let tail_len = hit.tail().len();
                                            let slot = (hit_id as usize) & 31;
                                            let bit = 1u32 << slot;
                                            let tail_idx = if tail_valid & bit != 0
                                                && tail_cache[slot].0 == hit_id
                                            {
                                                tail_cache[slot].1
                                            } else {
                                                let idx = tails.len();
                                                debug_assert!(idx < FLAT_PLAN_MISS_FLAG as usize);
                                                let arc = hit.clone_arc();
                                                let arc_tail = arc.tail();
                                                tail_slices.push(TailSlice {
                                                    ptr: arc_tail.as_ptr(),
                                                    len: arc_tail.len(),
                                                });
                                                tails.push(arc);
                                                let idx_u32 = idx as u32;
                                                tail_cache[slot] = (hit_id, idx_u32);
                                                tail_valid |= bit;
                                                idx_u32
                                            };
                                            drop(hit);
                                            ops.push(tail_idx);
                                            total_bytes = total_bytes
                                                .checked_add(
                                                    json::FLAT_VIN_PREFIX_LEN + tail_len + 1,
                                                )
                                                .expect("chunk byte length overflow");
                                            if track_encoding {
                                                max_kind = max_kind.max(tail_kind);
                                            }
                                            handled = true;
                                        }
                                        result_cache::FlatProbe::Miss(idx, key) => {
                                            miss = Some((idx, key));
                                        }
                                        result_cache::FlatProbe::Skip => {}
                                    }
                                }
                                if !handled && miss.is_none() {
                                    let owned = std::mem::take(sanitized);
                                    *sanitized = sanitize_into(input, owned);
                                    if sanitized.as_str() != input {
                                        match flat_worker.probe(
                                            &table,
                                            self,
                                            sanitized.as_str(),
                                            caller_year,
                                        ) {
                                            result_cache::FlatProbe::Hit(hit) => {
                                                let tail_kind = hit.utf8_kind();
                                                if miss_bytes.is_empty() {
                                                    miss_bytes.reserve(chunk.len().min(64) * 2_400);
                                                }
                                                let row_start = miss_bytes.len();
                                                json::append_flat_cached_row(
                                                    &mut miss_bytes,
                                                    sanitized.as_str(),
                                                    hit.tail(),
                                                    None,
                                                );
                                                drop(hit);
                                                let row_len = miss_bytes.len() - row_start;
                                                assert!(
                                                    row_len < FLAT_PLAN_MISS_FLAG as usize,
                                                    "flat JSON row exceeds 2 GiB"
                                                );
                                                ops.push(FLAT_PLAN_MISS_FLAG | row_len as u32);
                                                total_bytes = total_bytes
                                                    .checked_add(row_len + 1)
                                                    .expect("chunk byte length overflow");
                                                if track_encoding {
                                                    max_kind = max_kind.max(tail_kind);
                                                }
                                                handled = true;
                                            }
                                            result_cache::FlatProbe::Miss(idx, key) => {
                                                miss = Some((idx, key));
                                                probed_vin = sanitized.as_str();
                                            }
                                            result_cache::FlatProbe::Skip => {}
                                        }
                                    }
                                }
                            }

                            if !handled {
                                let raw = decode_items_with_workspace(
                                    self,
                                    input,
                                    now_micros,
                                    current_year,
                                    caller_year,
                                    workspace,
                                );
                                let eligible = miss.is_some()
                                    && raw.error_codes.is_clean_zero()
                                    && raw.corrected_vin.is_empty();
                                if miss_bytes.is_empty() {
                                    miss_bytes.reserve(chunk.len().min(64) * 2_400);
                                }
                                let row_start = miss_bytes.len();
                                json::encode_raw_flat_into(self, raw, &mut miss_bytes, workspace);
                                let row_end = miss_bytes.len();
                                if eligible {
                                    let (idx, key) = miss.expect("checked is_some");
                                    debug_assert_eq!(
                                        &miss_bytes[row_start..row_start + 8],
                                        b"{\"vin\":\""
                                    );
                                    debug_assert_eq!(
                                        &miss_bytes[row_start + 8..row_start + 25],
                                        probed_vin.as_bytes()
                                    );
                                    debug_assert_eq!(miss_bytes[row_start + 25], b'"');
                                    let tail =
                                        &miss_bytes[row_start + json::FLAT_VIN_PREFIX_LEN..row_end];
                                    let tail_kind = if track_encoding {
                                        json::classify_utf8(tail)
                                    } else {
                                        0
                                    };
                                    flat_worker.store(&table, idx, key, tail, tail_kind);
                                    if track_encoding {
                                        max_kind = max_kind.max(tail_kind);
                                    }
                                } else if track_encoding && max_kind < 2 {
                                    max_kind = max_kind
                                        .max(json::classify_utf8(&miss_bytes[row_start..row_end]));
                                }
                                let row_len = row_end - row_start;
                                assert!(
                                    row_len < FLAT_PLAN_MISS_FLAG as usize,
                                    "flat JSON row exceeds 2 GiB"
                                );
                                ops.push(FLAT_PLAN_MISS_FLAG | row_len as u32);
                                total_bytes = total_bytes
                                    .checked_add(row_len + 1)
                                    .expect("chunk byte length overflow");
                            }
                        }

                        FlatChunkPlan {
                            tail_slices,
                            _tails: tails,
                            miss_bytes,
                            ops,
                            total_bytes,
                            max_kind,
                        }
                    },
                )
                .collect()
        });

        drop(table);

        let open = usize::from(!jsonl);
        let mut chunk_starts = Vec::with_capacity(plans.len());
        let mut total_len = open;
        let mut max_kind = 0u8;
        for plan in &plans {
            chunk_starts.push(total_len);
            total_len = total_len
                .checked_add(plan.total_bytes)
                .expect("JSON output size overflow");
            max_kind = max_kind.max(plan.max_kind);
        }

        let mut out = Vec::<u8>::with_capacity(total_len);
        if !jsonl {
            out.spare_capacity_mut()[0].write(b'[');
        }
        let out_base = RawOutPtr(out.spare_capacity_mut().as_mut_ptr().cast::<u8>());

        // Pass 2: stream each chunk once straight into its disjoint output slice.
        install_batch_work(|| {
            inputs
                .par_chunks(chunk_size)
                .zip(plans.into_par_iter())
                .zip(chunk_starts.into_par_iter())
                .enumerate()
                .for_each(|(chunk_idx, ((chunk, plan), chunk_start))| {
                    let start_index = chunk_idx * chunk_size;
                    let mut miss_pos = 0usize;
                    let base_ptr = out_base;
                    // SAFETY: `chunk_start..chunk_start + plan.total_bytes` is
                    // disjoint from every other chunk and lies within `open..total_len`.
                    let mut dst = unsafe { base_ptr.0.add(chunk_start) };
                    for (offset, (input_s, &op)) in chunk.iter().zip(plan.ops.iter()).enumerate() {
                        let end_byte = if !jsonl && start_index + offset + 1 == total {
                            b']'
                        } else {
                            base_delim
                        };
                        if op & FLAT_PLAN_MISS_FLAG == 0 {
                            let input = input_s.as_ref();
                            let tail = plan.tail_slices[op as usize];
                            if let Some(&next_op) = plan.ops.get(offset + 1) {
                                if next_op & FLAT_PLAN_MISS_FLAG == 0 {
                                    let next_tail = plan.tail_slices[next_op as usize];
                                    // SAFETY: `next_tail.ptr` is live for `next_tail.len` bytes
                                    // (kept alive by `plan._tails`), and `prefetch_read` is a hint.
                                    unsafe {
                                        json::prefetch_read(next_tail.ptr);
                                        if next_tail.len > 128 {
                                            json::prefetch_read(next_tail.ptr.add(128));
                                        }
                                    }
                                }
                            }
                            // SAFETY: Pass 1 reserved `FLAT_VIN_PREFIX_LEN + tail.len + 1`
                            // bytes for this row and verified `input` is a clean 17-byte VIN.
                            // `plan._tails` keeps the underlying `Box<[u8]>` alive.
                            unsafe {
                                std::ptr::copy_nonoverlapping(b"{\"vin\":\"".as_ptr(), dst, 8);
                                simd::copy_short_nonoverlapping(input.as_ptr(), dst.add(8), 17);
                                *dst.add(25) = b'"';
                                json::copy_large_json_bytes(
                                    tail.ptr,
                                    dst.add(json::FLAT_VIN_PREFIX_LEN),
                                    tail.len,
                                );
                                *dst.add(json::FLAT_VIN_PREFIX_LEN + tail.len) = end_byte;
                                dst = dst.add(json::FLAT_VIN_PREFIX_LEN + tail.len + 1);
                            }
                        } else {
                            let row_len = (op & !FLAT_PLAN_MISS_FLAG) as usize;
                            // SAFETY: Pass 1 reserved `row_len + 1` bytes for this row and
                            // wrote `row_len` bytes into `plan.miss_bytes[miss_pos..]`.
                            unsafe {
                                json::copy_large_json_bytes(
                                    plan.miss_bytes.as_ptr().add(miss_pos),
                                    dst,
                                    row_len,
                                );
                                *dst.add(row_len) = end_byte;
                                dst = dst.add(row_len + 1);
                            }
                            miss_pos += row_len;
                        }
                    }
                    debug_assert_eq!(miss_pos, plan.miss_bytes.len());
                    debug_assert_eq!(
                        unsafe { dst.offset_from(base_ptr.0.add(chunk_start)) as usize },
                        plan.total_bytes
                    );
                });
        });

        // SAFETY: every byte in `0..total_len` was initialized above.
        unsafe { out.set_len(total_len) };
        debug_assert!(std::str::from_utf8(&out).is_ok());
        // SAFETY: every row and framing byte is valid UTF-8.
        let text = unsafe { String::from_utf8_unchecked(out) };
        (text, max_kind)
    }

    /// Encode a high-locality flat-JSON batch directly into chunk buffers using
    /// a [`result_cache::FlatJsonTable`] of pre-encoded JSON tails, bypassing
    /// `project_into`, `DecodedElement`, `Hit::fill`, and `native_stream`.
    ///
    /// Returns the chunk batches and, when `track_encoding` is `true`, the
    /// exact maximum UTF-8 width (`0` = ASCII, `1` = Latin-1, `2` = wider UTF-8).
    fn batch_json_flat_cached_at<S: AsRef<str> + Sync>(
        &self,
        inputs: &[S],
        years: Option<&[Option<i32>]>,
        now_micros: i64,
        jsonl: bool,
        order: Option<Vec<u32>>,
        track_encoding: bool,
    ) -> (Vec<json::BatchRows>, u8) {
        use rayon::prelude::*;

        let total = inputs.len();
        if total == 0 {
            return (Vec::new(), 0);
        }
        let current_year = current_year_at(now_micros);
        let chunk_size = DIRECT_FLAT_CACHED_CHUNK;
        let est_row_bytes = 3_584usize;
        let base_delim = if jsonl { b'\n' } else { b',' };
        let table = result_cache::FlatJsonTable::new(result_cache::configured_entries().min(total));

        let pairs: Vec<(json::BatchRows, u8)> = if let Some(ord) = order {
            install_batch_work(|| {
                ord.par_chunks(chunk_size)
                    .map_init(
                        || {
                            (
                                DecodeWorkspace::default(),
                                result_cache::FlatJsonWorker::default(),
                                String::new(),
                            )
                        },
                        |(workspace, flat_worker, sanitized), chunk| {
                            let mut buf = Vec::with_capacity(chunk.len() * est_row_bytes);
                            let mut spans = Vec::with_capacity(chunk.len());
                            let mut max_kind = 0u8;
                            for &idx_u32 in chunk {
                                let index = idx_u32 as usize;
                                let span_start = buf.len();
                                self.encode_flat_cached_row(
                                    inputs[index].as_ref(),
                                    year_at(years, index),
                                    now_micros,
                                    current_year,
                                    None,
                                    &table,
                                    track_encoding,
                                    &mut buf,
                                    workspace,
                                    flat_worker,
                                    sanitized,
                                    &mut max_kind,
                                );
                                spans.push((index, span_start..buf.len()));
                            }
                            (json::BatchRows::from_spans(buf, spans), max_kind)
                        },
                    )
                    .collect()
            })
        } else {
            install_batch_work(|| {
                inputs
                    .par_chunks(chunk_size)
                    .enumerate()
                    .map_init(
                        || {
                            (
                                DecodeWorkspace::default(),
                                result_cache::FlatJsonWorker::default(),
                                String::new(),
                            )
                        },
                        |(workspace, flat_worker, sanitized), (chunk_idx, chunk)| {
                            let start_index = chunk_idx * chunk_size;
                            let mut buf = Vec::with_capacity(chunk.len() * est_row_bytes);
                            let mut max_kind = 0u8;
                            for (offset, input) in chunk.iter().enumerate() {
                                let index = start_index + offset;
                                let end_byte = if !jsonl && index + 1 == total {
                                    b']'
                                } else {
                                    base_delim
                                };
                                self.encode_flat_cached_row(
                                    input.as_ref(),
                                    year_at(years, index),
                                    now_micros,
                                    current_year,
                                    Some(end_byte),
                                    &table,
                                    track_encoding,
                                    &mut buf,
                                    workspace,
                                    flat_worker,
                                    sanitized,
                                    &mut max_kind,
                                );
                            }
                            (
                                json::BatchRows::from_contiguous_bytes(
                                    start_index,
                                    chunk.len(),
                                    buf,
                                ),
                                max_kind,
                            )
                        },
                    )
                    .collect()
            })
        };

        drop(table);
        let mut max_kind = 0u8;
        let mut batches = Vec::with_capacity(pairs.len());
        for (batch, kind) in pairs {
            batches.push(batch);
            max_kind = max_kind.max(kind);
        }
        (batches, max_kind)
    }

    #[allow(clippy::too_many_arguments)]
    #[inline]
    fn encode_flat_cached_row<'db>(
        &'db self,
        input: &str,
        caller_year: Option<i32>,
        now_micros: i64,
        current_year: i32,
        delim: Option<u8>,
        table: &result_cache::FlatJsonTable,
        track_encoding: bool,
        buf: &mut Vec<u8>,
        workspace: &mut DecodeWorkspace<'db>,
        flat_worker: &mut result_cache::FlatJsonWorker,
        sanitized: &mut String,
        max_kind: &mut u8,
    ) {
        let mut miss = None;
        let mut probed_vin = input;
        let mut hit_done = false;
        if flat_worker.wants_probe(table) {
            if input.len() == 17 {
                match flat_worker.probe(table, self, input, caller_year) {
                    result_cache::FlatProbe::Hit(hit) => {
                        let tail_kind = hit.utf8_kind();
                        json::append_flat_cached_row(buf, input, hit.tail(), delim);
                        drop(hit);
                        if track_encoding {
                            *max_kind = (*max_kind).max(tail_kind);
                        }
                        hit_done = true;
                    }
                    result_cache::FlatProbe::Miss(idx, key) => {
                        miss = Some((idx, key));
                    }
                    result_cache::FlatProbe::Skip => {}
                }
            }
            if !hit_done && miss.is_none() {
                let owned = std::mem::take(sanitized);
                *sanitized = sanitize_into(input, owned);
                if sanitized.as_str() != input {
                    match flat_worker.probe(table, self, sanitized.as_str(), caller_year) {
                        result_cache::FlatProbe::Hit(hit) => {
                            let tail_kind = hit.utf8_kind();
                            json::append_flat_cached_row(
                                buf,
                                sanitized.as_str(),
                                hit.tail(),
                                delim,
                            );
                            drop(hit);
                            if track_encoding {
                                *max_kind = (*max_kind).max(tail_kind);
                            }
                            hit_done = true;
                        }
                        result_cache::FlatProbe::Miss(idx, key) => {
                            miss = Some((idx, key));
                            probed_vin = sanitized.as_str();
                        }
                        result_cache::FlatProbe::Skip => {}
                    }
                }
            }
        }
        if !hit_done {
            let raw = decode_items_with_workspace(
                self,
                input,
                now_micros,
                current_year,
                caller_year,
                workspace,
            );
            let eligible =
                miss.is_some() && raw.error_codes.is_clean_zero() && raw.corrected_vin.is_empty();
            let row_start = buf.len();
            json::encode_raw_flat_into(self, raw, buf, workspace);
            let row_end = buf.len();
            if eligible {
                let (idx, key) = miss.expect("checked is_some");
                debug_assert_eq!(&buf[row_start..row_start + 8], b"{\"vin\":\"");
                debug_assert_eq!(&buf[row_start + 8..row_start + 25], probed_vin.as_bytes());
                debug_assert_eq!(buf[row_start + 25], b'"');
                let tail = &buf[row_start + json::FLAT_VIN_PREFIX_LEN..row_end];
                let tail_kind = if track_encoding {
                    json::classify_utf8(tail)
                } else {
                    0
                };
                flat_worker.store(table, idx, key, tail, tail_kind);
                if track_encoding {
                    *max_kind = (*max_kind).max(tail_kind);
                }
            } else if track_encoding && *max_kind < 2 {
                *max_kind = (*max_kind).max(json::classify_utf8(&buf[row_start..row_end]));
            }
            if let Some(d) = delim {
                buf.push(d);
            }
        }
    }

    fn batch_json_rows_at<S: AsRef<str> + Sync>(
        &self,
        inputs: &[S],
        years: Option<&[Option<i32>]>,
        now_micros: i64,
        full: bool,
        jsonl: bool,
    ) -> Vec<json::BatchRows> {
        let min_rows = if full {
            STREAM_MIN_ROWS
        } else {
            FLAT_STREAM_MIN_ROWS
        };
        if inputs.len() < min_rows {
            let rows = batch_at(self, inputs, years, now_micros, |i, r| {
                let mut buf = Vec::new();
                let mut ws = DecodeWorkspace::default();
                if full {
                    json::encode_raw_full_into(self, r, &mut buf, &mut ws);
                } else {
                    json::encode_raw_flat_into(self, r, &mut buf, &mut ws);
                }
                (i, buf)
            });
            return vec![json::BatchRows::from_whole(rows)];
        }
        let order = install_batch_work(|| locality_order(inputs));
        self.batch_json_rows_with_order_at(inputs, years, now_micros, full, jsonl, order)
    }

    fn batch_json_rows_with_order_at<S: AsRef<str> + Sync>(
        &self,
        inputs: &[S],
        years: Option<&[Option<i32>]>,
        now_micros: i64,
        full: bool,
        jsonl: bool,
        order: Option<Vec<u32>>,
    ) -> Vec<json::BatchRows> {
        let encode = |result: &DecodeResult<'_>, out: &mut Vec<u8>| {
            if full {
                json::encode_into(self, result, out);
            } else {
                json::encode_flat_into(self, result, out);
            }
        };
        if low_prefix_locality_ordered(inputs, order.as_deref()) {
            use rayon::prelude::*;
            let current_year = current_year_at(now_micros);
            let total = inputs.len();
            let chunk_size = if full {
                DIRECT_FULL_CHUNK
            } else {
                DIRECT_FLAT_CHUNK
            };
            let est_row_bytes = if full { 22_528 } else { 3_584 };
            if order.is_none() {
                let delim = if jsonl { b'\n' } else { b',' };
                return install_batch_work(|| {
                    inputs
                        .par_chunks(chunk_size)
                        .enumerate()
                        .map_init(DecodeWorkspace::default, |workspace, (chunk_idx, chunk)| {
                            let start_index = chunk_idx * chunk_size;
                            let mut buf = Vec::with_capacity(chunk.len() * est_row_bytes);
                            for (offset, input) in chunk.iter().enumerate() {
                                let index = start_index + offset;
                                let raw = decode_items_with_workspace(
                                    self,
                                    input.as_ref(),
                                    now_micros,
                                    current_year,
                                    year_at(years, index),
                                    workspace,
                                );
                                if full {
                                    json::encode_raw_full_into(self, raw, &mut buf, workspace);
                                } else {
                                    json::encode_raw_flat_into(self, raw, &mut buf, workspace);
                                }
                                let end_byte = if !jsonl && index + 1 == total {
                                    b']'
                                } else {
                                    delim
                                };
                                buf.push(end_byte);
                            }
                            json::BatchRows::from_contiguous_bytes(start_index, chunk.len(), buf)
                        })
                        .collect()
                });
            }
            let indices: Vec<usize> = match order {
                Some(order) => order.into_iter().map(|i| i as usize).collect(),
                None => (0..total).collect(),
            };
            return install_batch_work(|| {
                indices
                    .par_chunks(chunk_size)
                    .map_init(DecodeWorkspace::default, |workspace, chunk| {
                        let mut buf = Vec::with_capacity(chunk.len() * est_row_bytes);
                        let mut spans = Vec::with_capacity(chunk.len());
                        for &index in chunk {
                            let start = buf.len();
                            let raw = decode_items_with_workspace(
                                self,
                                inputs[index].as_ref(),
                                now_micros,
                                current_year,
                                year_at(years, index),
                                workspace,
                            );
                            if full {
                                json::encode_raw_full_into(self, raw, &mut buf, workspace);
                            } else {
                                json::encode_raw_flat_into(self, raw, &mut buf, workspace);
                            }
                            spans.push((index, start..buf.len()));
                        }
                        json::BatchRows::from_spans(buf, spans)
                    })
                    .collect()
            });
        }
        let tables = json::Rows::default();
        let mut batches = Vec::with_capacity(inputs.len().div_ceil(64));
        self.batch_stream_ordered_at(
            inputs,
            years,
            now_micros,
            order.as_deref(),
            |batch| tables.of(batch, encode),
            |_, rows| batches.push(rows),
        )
        .expect("native decode workers");
        // The join frees each batch's text once written; tables would keep some.
        drop(tables);
        batches
    }

    /// [`decode_batch_flat`](fn@decode_batch_flat) against this database.
    pub fn decode_batch_flat(
        &self,
        inputs: &[String],
        years: Option<&[Option<i32>]>,
    ) -> Vec<FlatResult<'_>> {
        self.decode_batch_flat_at(inputs, years, now_micros())
    }

    /// [`Db::decode_batch_flat`] at an explicit instant.
    pub fn decode_batch_flat_at<'db>(
        &'db self,
        inputs: &[String],
        years: Option<&[Option<i32>]>,
        now_micros: i64,
    ) -> Vec<FlatResult<'db>> {
        if inputs.len() < FLAT_STREAM_MIN_ROWS {
            return batch_at(self, inputs, years, now_micros, |_, r| {
                let mut ws = DecodeWorkspace::default();
                r.into_flat_with_workspace(&mut ws)
            });
        }
        let mut out = DirectOut::<FlatResult<'db>>::new(inputs.len());
        let writer = out.writer();
        let order = install_batch_work(|| locality_order(inputs));
        if low_prefix_locality_ordered(inputs, order.as_deref()) {
            use rayon::prelude::*;
            let current_year = current_year_at(now_micros);
            let indices: Vec<usize> = match order {
                Some(order) => order.into_iter().map(|i| i as usize).collect(),
                None => (0..inputs.len()).collect(),
            };
            install_batch_work(|| {
                indices.par_chunks(DIRECT_FLAT_CHUNK).for_each_init(
                    DecodeWorkspace::default,
                    |workspace, chunk| {
                        for &index in chunk {
                            let flat = decode_items_with_workspace(
                                self,
                                &inputs[index],
                                now_micros,
                                current_year,
                                year_at(years, index),
                                workspace,
                            )
                            .into_flat_with_workspace(workspace);
                            // SAFETY: each input index appears in exactly one chunk.
                            unsafe { writer.write(index, flat) };
                        }
                    },
                );
            });
            return out.into_vec();
        }
        self.batch_stream_ordered_at(
            inputs,
            years,
            now_micros,
            order.as_deref(),
            |batch| {
                for (index, result) in batch.input_indices().zip(batch.iter()) {
                    // SAFETY: each input index appears in exactly one batch.
                    unsafe { writer.write(index, self.flatten(result)) };
                }
            },
            |_, ()| {},
        )
        .expect("native decode workers");
        out.into_vec()
    }

    /// `result` as a [`FlatResult`], as `FlatResult::from` makes it.
    pub fn flatten<'a>(&self, result: &DecodeResult<'a>) -> FlatResult<'a> {
        let attributes = if self.unique_public_variables() {
            let mut attrs: Vec<(&'a str, FlatValue)> = Vec::with_capacity(result.elements.len());
            let mut previous: Option<i32> = None;
            for e in result.elements.iter() {
                if previous == Some(e.element_id) {
                    if let Some((_, FlatValue::Many(list))) = attrs.last_mut() {
                        list.push(e.value.as_ref().to_owned());
                    }
                } else {
                    previous = Some(e.element_id);
                    let val = e.value.as_ref().to_owned();
                    attrs.push((
                        e.variable,
                        if tables::is_exempt(e.element_id) {
                            FlatValue::Many(vec![val])
                        } else {
                            FlatValue::One(val)
                        },
                    ));
                }
            }
            attrs
        } else {
            flat_values(flatten_values(
                result
                    .elements
                    .iter()
                    .map(|e| (e.variable, e.element_id, e.value.as_ref().to_owned())),
            ))
        };
        FlatResult {
            vin: result.vin.clone(),
            wmi: result.wmi.clone(),
            descriptor: result.descriptor.clone(),
            model_year: result.model_year,
            error_codes: result.error_codes.clone(),
            check_digit_valid: result.check_digit_valid,
            corrected_vin: result.corrected_vin.clone(),
            attributes,
        }
    }

    /// [`Db::flatten`]'s attributes with each element's value made by
    /// `value`, called once per element in order (the Python binding
    /// gathers a row's text into one buffer). Not part of the API.
    #[doc(hidden)]
    pub fn flatten_map<'a, V>(
        &self,
        result: &DecodeResult<'a>,
        mut value: impl FnMut(&DecodedElement<'a>) -> V,
    ) -> Vec<(&'a str, Flat<V>)> {
        let values = (result.elements.iter()).map(|e| (e.variable, e.element_id, value(e)));
        if self.unique_public_variables() {
            flatten_unique_variables(values)
        } else {
            flatten_values(values)
        }
    }
}

/// Output vector written directly into disjoint input-order slots by stream
/// workers, avoiding intermediate `Vec<Option<T>>` scatter and second-Vec copies.
/// Tracks initialized slots so a worker panic cleanly drops only written values.
struct DirectOut<T> {
    buf: Vec<std::mem::MaybeUninit<T>>,
    init: Vec<bool>,
}

struct DirectWriter<T> {
    buf: *mut std::mem::MaybeUninit<T>,
    init: *mut bool,
}

// SAFETY: callers write each disjoint input index at most once before `into_vec`.
unsafe impl<T: Send> Send for DirectWriter<T> {}
unsafe impl<T: Send> Sync for DirectWriter<T> {}

impl<T> DirectWriter<T> {
    /// Write `value` into slot `index`.
    ///
    /// # Safety
    /// `index` must be in bounds and written at most once across all threads.
    #[inline]
    unsafe fn write(&self, index: usize, value: T) {
        (*self.buf.add(index)).write(value);
        *self.init.add(index) = true;
    }
}

impl<T> DirectOut<T> {
    fn new(len: usize) -> Self {
        let mut buf = Vec::with_capacity(len);
        // SAFETY: `MaybeUninit<T>` requires no initialization.
        unsafe { buf.set_len(len) };
        Self {
            buf,
            init: vec![false; len],
        }
    }

    fn writer(&mut self) -> DirectWriter<T> {
        DirectWriter {
            buf: self.buf.as_mut_ptr(),
            init: self.init.as_mut_ptr(),
        }
    }

    fn into_vec(mut self) -> Vec<T> {
        assert!(
            self.init.iter().all(|&ready| ready),
            "every input is decoded"
        );
        // Take ownership of the buffer so `Drop` does not drop the moved values.
        let buf = std::mem::take(&mut self.buf);
        self.init.clear();
        let mut buf = std::mem::ManuallyDrop::new(buf);
        // SAFETY: every element in `0..len` was initialized (asserted above),
        // and `MaybeUninit<T>` has identical size and alignment to `T`.
        unsafe { Vec::from_raw_parts(buf.as_mut_ptr().cast::<T>(), buf.len(), buf.capacity()) }
    }
}

impl<T> Drop for DirectOut<T> {
    fn drop(&mut self) {
        for (slot, &ready) in self.buf.iter_mut().zip(&self.init) {
            if ready {
                // SAFETY: `ready` is set only immediately after `slot.write(...)`.
                unsafe { slot.assume_init_drop() };
            }
        }
    }
}

/// Below this many rows a batch call decodes directly on the pool, uncached:
/// the stream's start-up and hand-offs measured 5% slower at 4,096
/// never-repeating VINs on 12 workers, 3% at 8,192 (more at 100-1,000).
const STREAM_MIN_ROWS: usize = 8192;

/// The same for the flat Rust and JSON batch calls, which hand every row's
/// text back to the caller: on the stream, calls of 10,000-50,000
/// never-repeating VINs measured 1-20% slower than decoding directly.
const FLAT_STREAM_MIN_ROWS: usize = 65_536;
const DIRECT_FLAT_CHUNK: usize = 1_024;
const DIRECT_FLAT_CACHED_CHUNK: usize = 512;
const DIRECT_FLAT_PLAN_CHUNK: usize = 1_024;
const FLAT_PLAN_MISS_FLAG: u32 = 0x8000_0000;
const DIRECT_FULL_CHUNK: usize = 256;

/// Sample adjacent 8-byte prefixes in locality order to detect low-repeat
/// batches (e.g. random synthetic corpora) where bypassing result-cache slots pays off.
fn same_cache_prefix(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() >= 11 && bb.len() >= 11 {
        ab[..8] == bb[..8] && ab[9..11] == bb[9..11]
    } else {
        a == b
    }
}

pub(crate) fn low_prefix_locality_ordered<S: AsRef<str>>(
    inputs: &[S],
    order: Option<&[u32]>,
) -> bool {
    if inputs.len() < 2 {
        return false;
    }
    let samples = (inputs.len() - 1).min(256);
    let step = (inputs.len() - 1) / samples;
    let idx = |pos: usize| order.map_or(pos, |o| o[pos] as usize);
    let mut same = 0usize;
    for s in 0..samples {
        let i = s * step;
        if same_cache_prefix(inputs[idx(i)].as_ref(), inputs[idx(i + 1)].as_ref()) {
            same += 1;
        }
    }
    same * 20 < samples
}

/// The thread pool the batch paths run on, rebuilt whenever the pid changes.
///
/// rayon's *global* pool spawns its workers once per process, and `fork()` copies
/// only the calling thread: the child inherits the pool's bookkeeping but none of
/// its threads, so its first `par_iter` queues a job no worker will ever steal and
/// blocks forever. That is the ordinary shape of a fork-based Python deployment —
/// gunicorn prefork after a warmup decode, `multiprocessing` with the `fork` start
/// method. Keying the cached pool on `process::id()` makes the child notice it is
/// not the process that built the pool and build its own.
fn batch_pool() -> Arc<rayon::ThreadPool> {
    /// The cached pool, tagged with the pid that built it.
    type Owned = Mutex<Option<(u32, Arc<rayon::ThreadPool>)>>;

    static POOL: OnceLock<Owned> = OnceLock::new();

    let pid = std::process::id();
    // Poisoning only means another caller panicked while building; whatever is
    // cached is still sound to read.
    let mut slot = POOL
        .get_or_init(|| Mutex::new(None))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some((_, pool)) = slot.as_ref().filter(|(owner, _)| *owner == pid) {
        return Arc::clone(pool);
    }
    // Leak the parent's pool: dropping it wakes workers that no longer exist,
    // through a lock fork() may have left held.
    std::mem::forget(slot.take());
    let pool = Arc::new(
        rayon::ThreadPoolBuilder::new()
            .build()
            .expect("rayon thread pool"),
    );
    *slot = Some((pid, Arc::clone(&pool)));
    pool
}

thread_local! {
    static PRIVATE_CALIBRATION_POOL_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Keep nested batch work on the private Rayon pool installed by predictor
/// calibration. The scope is thread-local so ordinary callers still use the
/// pid-owned pool, including after a fork. The guard restores routing on panic.
pub(crate) fn with_private_calibration_pool_scope<T>(run: impl FnOnce() -> T) -> T {
    struct Reset<'a> {
        depth: &'a std::cell::Cell<usize>,
        previous: usize,
    }

    impl Drop for Reset<'_> {
        fn drop(&mut self) {
            self.depth.set(self.previous);
        }
    }

    PRIVATE_CALIBRATION_POOL_DEPTH.with(|depth| {
        let previous = depth.get();
        depth.set(previous.saturating_add(1));
        let _reset = Reset { depth, previous };
        run()
    })
}

pub(crate) fn install_batch_work<T: Send>(run: impl FnOnce() -> T + Send) -> T {
    if PRIVATE_CALIBRATION_POOL_DEPTH.with(|depth| depth.get() > 0) {
        run()
    } else {
        batch_pool().install(run)
    }
}

/// The caller year for input `i`: `years` may be absent entirely, shorter than
/// the inputs, or hold `None` gaps — all mean "no year for this VIN".
fn year_at(years: Option<&[Option<i32>]>, i: usize) -> Option<i32> {
    years.and_then(|ys| ys.get(i)).copied().flatten()
}

/// The decode order for a batch: input indices sorted by VIN, so neighbouring
/// work shares a WMI (and therefore its schemas, patterns and per-thread memos).
///
/// A decode's cost is dominated by walking that WMI's pattern keys, which are
/// scattered through the 80 MB archive — decoding a WMI-sorted corpus measured
/// ~11% faster than the same VINs shuffled, on identical work. Sorting 3-byte
/// prefixes costs microseconds against that. Output order is restored before
/// return; only the visiting order changes, and a decode depends on nothing but
/// its own VIN, so results are unaffected.
/// Returns `None` when `inputs` is already sorted by `locality_key`, avoiding
/// the sort and the index indirection vector altogether.
pub(crate) fn locality_order<S: AsRef<str> + Sync>(inputs: &[S]) -> Option<Vec<u32>> {
    use rayon::prelude::*;

    let mut prev = 0u64;
    let mut sorted = true;
    for input in inputs {
        let key = locality_key(input.as_ref());
        if key < prev {
            sorted = false;
            break;
        }
        prev = key;
    }
    if sorted {
        return None;
    }
    let n = inputs.len();
    let mut pairs: Vec<(u64, u32)> = Vec::with_capacity(n);
    for (i, input) in inputs.iter().enumerate() {
        pairs.push((locality_key(input.as_ref()), i as u32));
    }
    // The WMI is the first three characters; the next five pick the schema's
    // pattern keys, so sorting on the descriptor prefix clusters both.
    if n <= 131_072 {
        pairs.sort_unstable_by_key(|&(key, _)| key);
    } else {
        pairs.par_sort_unstable_by_key(|&(key, _)| key);
    }
    Some(pairs.into_iter().map(|(_, i)| i).collect())
}

#[inline]
fn locality_key(input: &str) -> u64 {
    let bytes = input.as_bytes();
    if let Some(first8) = bytes.first_chunk::<8>() {
        return u64::from_be_bytes(*first8);
    }
    let mut key = [0u8; 8];
    key[..bytes.len()].copy_from_slice(bytes);
    u64::from_be_bytes(key)
}

/// Run work in locality order while writing each value directly to its final
/// input-order slot. The sorted work list contains disjoint safe references and
/// never owns a result. On panic, initialized `Option`s drop normally and empty
/// slots do nothing; successful extraction performs only shallow moves.
fn collect_in_input_order<S: AsRef<str> + Sync, T: Send>(
    inputs: &[S],
    decode: impl Fn(usize) -> T + Sync,
) -> Vec<T> {
    use rayon::prelude::*;

    #[cfg(feature = "stage-trace")]
    let batch_id = stage_trace::sample_decode_batch();
    #[cfg(feature = "stage-trace")]
    let mut total_span = stage_trace::WorkerSpan::new("decode_total", batch_id);
    #[cfg(feature = "stage-trace")]
    total_span.rows(inputs.len());

    #[cfg(feature = "stage-trace")]
    let mut slots: Vec<Option<T>> =
        stage_trace::serial("decode_slot_setup", batch_id, inputs.len(), || {
            (0..inputs.len()).map(|_| None).collect()
        });
    #[cfg(not(feature = "stage-trace"))]
    let mut slots: Vec<Option<T>> = (0..inputs.len()).map(|_| None).collect();
    #[cfg(feature = "stage-trace")]
    let mut work: Vec<_> =
        stage_trace::serial("decode_worklist_setup", batch_id, inputs.len(), || {
            slots.iter_mut().enumerate().collect()
        });
    #[cfg(not(feature = "stage-trace"))]
    let mut work: Vec<_> = slots.iter_mut().enumerate().collect();
    #[cfg(feature = "stage-trace")]
    stage_trace::serial("decode_locality_sort", batch_id, inputs.len(), || {
        work.par_sort_unstable_by_key(|(index, _)| locality_key(inputs[*index].as_ref()));
    });
    #[cfg(not(feature = "stage-trace"))]
    work.par_sort_unstable_by_key(|(index, _)| locality_key(inputs[*index].as_ref()));
    #[cfg(feature = "stage-trace")]
    if batch_id.is_some() {
        let mut parallel_span = stage_trace::WorkerSpan::new("decode_parallel", batch_id);
        parallel_span.rows(inputs.len());
        work.into_par_iter().for_each_init(
            || stage_trace::WorkerSpan::new("decode_worker", batch_id),
            |span, (index, slot)| {
                span.row();
                *slot = Some(decode(index));
            },
        );
    } else {
        work.into_par_iter()
            .for_each(|(index, slot)| *slot = Some(decode(index)));
    }
    #[cfg(not(feature = "stage-trace"))]
    work.into_par_iter()
        .for_each(|(index, slot)| *slot = Some(decode(index)));
    let extract = || {
        slots
            .into_iter()
            .map(|slot| slot.expect("every batch output slot was initialized"))
            .collect()
    };
    #[cfg(feature = "stage-trace")]
    {
        stage_trace::serial("decode_extract", batch_id, inputs.len(), extract)
    }
    #[cfg(not(feature = "stage-trace"))]
    {
        extract()
    }
}

/// The short batch calls' body: decode every input in parallel over the
/// shared archive, uncached, mapped through `shape` with its input index.
/// Output order matches `inputs`.
fn batch_at<'a, S: AsRef<str> + Sync, T: Send>(
    db: &'a Db,
    inputs: &[S],
    years: Option<&[Option<i32>]>,
    now_micros: i64,
    shape: impl Fn(usize, RawResult<'a>) -> T + Sync,
) -> Vec<T> {
    let current_year = current_year_at(now_micros);
    install_batch_work(|| {
        collect_in_input_order(inputs, |i| {
            let year = year_at(years, i);
            shape(
                i,
                decode_items(db, inputs[i].as_ref(), now_micros, current_year, year),
            )
        })
    })
}

/// Decode one VIN to a compact JSON object string (same shape as the [`decode`]
/// dict). Serializing in Rust avoids the per-field Python dict construction.
pub fn decode_json(input: &str, year: Option<i32>) -> String {
    decode_json_at(input, year, now_micros())
}

/// [`decode_json`] at an explicit instant.
pub fn decode_json_at(input: &str, year: Option<i32>, now_micros: i64) -> String {
    let db = Db::embedded();
    json::encode(db, &db.decode_at(input, year, now_micros))
}

/// [`decode_json`] with the [`FlatResult`] shape.
pub fn decode_json_flat(input: &str, year: Option<i32>) -> String {
    decode_json_flat_at(input, year, now_micros())
}

/// [`decode_json_flat`] at an explicit instant.
pub fn decode_json_flat_at(input: &str, year: Option<i32>, now_micros: i64) -> String {
    let db = Db::embedded();
    json::encode_flat(db, &db.decode_at(input, year, now_micros))
}

/// Decode many VINs to a single compact JSON array string, in parallel.
///
/// Decode **and** serialization run on the native stream's workers (with the
/// GIL released, from Python); the calling thread only appends each batch's
/// text in order. This is the high-throughput batch path: the caller receives
/// one string (one Python allocation) instead of a list of ~60-key dicts per
/// VIN, sidestepping the GIL-serial marshalling that otherwise caps
/// `decode_batch`. The text is exactly what `serde_json` writes for
/// [`decode_batch`]'s results.
pub fn decode_batch_json(inputs: &[String], years: Option<&[Option<i32>]>) -> String {
    decode_batch_json_at(inputs, years, now_micros())
}

/// [`decode_batch_json`] at an explicit instant.
pub fn decode_batch_json_at(
    inputs: &[String],
    years: Option<&[Option<i32>]>,
    now_micros: i64,
) -> String {
    Db::embedded().batch_json_slice_at(inputs, years, now_micros, true, false)
}

/// [`decode_batch_json`] with the [`FlatResult`] shape.
pub fn decode_batch_json_flat(inputs: &[String], years: Option<&[Option<i32>]>) -> String {
    decode_batch_json_flat_at(inputs, years, now_micros())
}

/// [`decode_batch_json_flat`] at an explicit instant.
pub fn decode_batch_json_flat_at(
    inputs: &[String],
    years: Option<&[Option<i32>]>,
    now_micros: i64,
) -> String {
    Db::embedded().batch_json_slice_at(inputs, years, now_micros, false, false)
}

/// Decode a batch as newline-delimited JSON, including a trailing newline.
pub fn decode_batch_jsonl_at(
    inputs: &[String],
    years: Option<&[Option<i32>]>,
    now_micros: i64,
    full: bool,
) -> String {
    Db::embedded().batch_json_slice_at(inputs, years, now_micros, full, true)
}

/// One decode pass (a single `spvindecode_core` invocation): its items (with the
/// 142/143/144/156/191/196 corrections appended, values still pre-resolution) and
/// the metadata the scorer and result need.
struct Pass<'a> {
    id: i32,
    model_year: Option<i32>,
    items: Vec<decode::DecodingItem<'a>>,
    /// Default rows left out of `items`: the vehicle type, and the item count
    /// they would have followed (before the correction items).
    defaults: Option<(i32, usize)>,
    err: errors::ErrorState,
    err_value: i32,
    corrections_appended: bool,
    cached_score: Option<Score>,
    cached_default_mask: Option<u64>,
}

/// Normalize raw decode input into the byte-safe VIN the engine works on.
///
/// Everything downstream — [`vin_wmi`], [`decode::build_var_keys_stack`]'s
/// `&vin[3..8]`/`&vin[9..17]` slices, the check-digit and error-code scans —
/// indexes the VIN *by byte* on the assumption that one byte is one character. That holds only
/// for ASCII: a multibyte char (`é`, `Ł`, …) puts a UTF-8 char boundary
/// mid-index and panics a byte slice. So map every non-ASCII char to one
/// representative invalid ASCII byte (`&`) here, once, at the single entry seam —
/// downstream byte indexing is then unconditionally safe, and a non-ASCII char
/// decodes exactly as an invalid ASCII `&` would at the same character position.
///
/// The all-ASCII case (every real VIN) writes the trimmed input into the supplied
/// buffer and uppercases it in place, allowing native result slots to reuse it.
/// Non-ASCII input maps *before* trimming so the result is byte-for-byte what
/// decoding the `&`-substituted string would produce: a non-ASCII whitespace
/// char becomes a non-whitespace `&` that is kept, not trimmed away.
#[cfg(test)]
fn sanitize(input: &str) -> String {
    sanitize_into(input, String::new())
}

fn sanitize_into(input: &str, mut output: String) -> String {
    output.clear();
    if let Ok(arr) = <&[u8; 17]>::try_from(input.as_bytes()) {
        if crate::simd::is_clean_vin_ascii_17(arr) {
            output.push_str(input);
            return output;
        }
    }
    if input.is_ascii() {
        output.push_str(input.trim());
        output.make_ascii_uppercase();
        return output;
    }
    output.extend(input.chars().map(|c| if c.is_ascii() { c } else { '&' }));
    let trimmed = output.trim();
    let start = trimmed.as_ptr() as usize - output.as_ptr() as usize;
    let end = start + trimmed.len();
    output.drain(end..);
    output.drain(..start);
    output.make_ascii_uppercase();
    output
}

/// Build `fVinDescriptor` directly from normalized ASCII-uppercase output.
///
/// The public [`vin_descriptor`] accepts arbitrary text, so it normalizes through
/// an intermediate byte vector and then creates an uppercase `String`. At this
/// internal call site normalization has already happened. Writing the masked,
/// padded 11/14 bytes directly saves that intermediate allocation and copy.
#[cfg(test)]
fn sanitized_descriptor(vin: &str) -> String {
    sanitized_descriptor_into(vin, String::new())
}

fn sanitized_descriptor_into(vin: &str, mut descriptor: String) -> String {
    debug_assert!(vin.is_ascii());
    debug_assert!(!vin.bytes().any(|byte| byte.is_ascii_lowercase()));
    let bytes = vin.as_bytes();
    let take = if bytes.get(2) == Some(&b'9') { 14 } else { 11 };
    descriptor.clear();
    descriptor.reserve(take);
    for index in 0..take {
        descriptor.push(if index == 8 {
            '*'
        } else {
            bytes.get(index).copied().unwrap_or(b'*') as char
        });
    }
    descriptor
}

fn sanitized_wmi_into(vin: &str, mut wmi: String) -> String {
    let bytes = vin.as_bytes();
    wmi.clear();
    wmi.push_str(&vin[..bytes.len().min(3)]);
    if bytes.get(2) == Some(&b'9') && bytes.len() >= 14 {
        wmi.push_str(&vin[11..14]);
    }
    wmi
}

/// The full wrapper (`vpic.spvindecode`): up to 4 best-of passes, scoring, and
/// the GroupName-ordered projection. `caller_year` is the optional caller MY.
pub fn decode_full<'a>(
    db: &'a Db,
    input: &str,
    now_micros: i64,
    current_year: i32,
    caller_year: Option<i32>,
) -> DecodeResult<'a> {
    decode_items(db, input, now_micros, current_year, caller_year).full()
}

pub(crate) fn decode_full_reusing<'a>(
    db: &'a Db,
    input: &str,
    now_micros: i64,
    current_year: i32,
    caller_year: Option<i32>,
    previous: DecodeResult<'a>,
    workspace: &mut DecodeWorkspace<'a>,
) -> DecodeResult<'a> {
    let DecodeResult {
        vin,
        wmi,
        descriptor,
        error_codes,
        corrected_vin,
        elements,
        ..
    } = previous;
    drop((error_codes, corrected_vin));
    let elements = workspace.take_elements(elements);
    decode_items_with_pruning_and_buffers_workspace(
        db,
        input,
        now_micros,
        current_year,
        caller_year,
        true,
        vin,
        wmi,
        descriptor,
        workspace,
    )
    .full_into_workspace(elements, workspace)
}

/// Full decode into `previous`'s storage, answered from the stream's result
/// table when an earlier VIN differing only by serial was clean. Also returns
/// the result's id and whether this call decoded it: a hit returns the id of
/// the row its entry was decoded for, and anything else a new one.
// The decode inputs, the reused output slot, then the shared and per-worker state.
#[allow(clippy::too_many_arguments)]
#[inline]
pub(crate) fn decode_full_cached<'a>(
    db: &'a Db,
    input: &str,
    now_micros: i64,
    current_year: i32,
    caller_year: Option<i32>,
    slot: &mut Option<DecodeResult<'a>>,
    table: &result_cache::Table<'a>,
    workspace: &mut DecodeWorkspace<'a>,
) -> (u64, bool) {
    let out = slot.get_or_insert_with(empty_result);
    if workspace.results.wants_probe(table) {
        if input.len() == 17 {
            let probed = match workspace.results.probe(table, db, input, caller_year) {
                result_cache::Probe::Hit(hit) => {
                    let id = hit.id();
                    let displaced = hit.fill(out);
                    drop(hit);
                    Ok((id, displaced))
                }
                result_cache::Probe::Miss(index, key) => Err(Some((index, key))),
                result_cache::Probe::Skip => Err(None),
            };
            match probed {
                Ok((id, displaced)) => {
                    // `compute_key` already proved all 17 bytes are uppercase
                    // valid VIN characters, so no `sanitize_into` scan is needed.
                    out.vin.clear();
                    out.vin.push_str(input);
                    match displaced {
                        Some(displaced) => workspace.park_elements(displaced),
                        None => workspace.results.uncopied += 1,
                    }
                    #[cfg(debug_assertions)]
                    assert_eq!(
                        *out,
                        decode_full(db, input, now_micros, current_year, caller_year),
                        "result cache hit differs from a full decode of {input:?}"
                    );
                    return (id, false);
                }
                Err(Some((index, key))) => {
                    out.vin.clear();
                    out.vin.push_str(input);
                    return decode_full_cached_miss(
                        db,
                        input,
                        now_micros,
                        current_year,
                        caller_year,
                        slot,
                        table,
                        workspace,
                        Some((index, key)),
                    );
                }
                Err(None) => {}
            }
        }
        return decode_full_cached_dirty_or_skip(
            db,
            input,
            now_micros,
            current_year,
            caller_year,
            slot,
            table,
            workspace,
        );
    }
    decode_full_cached_miss(
        db,
        input,
        now_micros,
        current_year,
        caller_year,
        slot,
        table,
        workspace,
        None,
    )
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn decode_full_cached_dirty_or_skip<'a>(
    db: &'a Db,
    input: &str,
    now_micros: i64,
    current_year: i32,
    caller_year: Option<i32>,
    slot: &mut Option<DecodeResult<'a>>,
    table: &result_cache::Table<'a>,
    workspace: &mut DecodeWorkspace<'a>,
) -> (u64, bool) {
    let out = slot.get_or_insert_with(empty_result);
    out.vin = sanitize_into(input, std::mem::take(&mut out.vin));
    let mut miss = None;
    if out.vin != input {
        let probed = match workspace.results.probe(table, db, &out.vin, caller_year) {
            result_cache::Probe::Hit(hit) => {
                let id = hit.id();
                let displaced = hit.fill(out);
                drop(hit);
                Ok((id, displaced))
            }
            result_cache::Probe::Miss(index, key) => Err(Some((index, key))),
            result_cache::Probe::Skip => Err(None),
        };
        match probed {
            Ok((id, displaced)) => {
                match displaced {
                    Some(displaced) => workspace.park_elements(displaced),
                    None => workspace.results.uncopied += 1,
                }
                #[cfg(debug_assertions)]
                assert_eq!(
                    *out,
                    decode_full(db, input, now_micros, current_year, caller_year),
                    "result cache hit differs from a full decode of {input:?}"
                );
                return (id, false);
            }
            Err(found) => miss = found,
        }
    }
    decode_full_cached_miss(
        db,
        input,
        now_micros,
        current_year,
        caller_year,
        slot,
        table,
        workspace,
        miss,
    )
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn decode_full_cached_miss<'a>(
    db: &'a Db,
    input: &str,
    now_micros: i64,
    current_year: i32,
    caller_year: Option<i32>,
    slot: &mut Option<DecodeResult<'a>>,
    table: &result_cache::Table<'a>,
    workspace: &mut DecodeWorkspace<'a>,
    miss: Option<(usize, result_cache::Key)>,
) -> (u64, bool) {
    let out = slot.take().unwrap_or_else(empty_result);
    let mut result = decode_full_reusing(
        db,
        input,
        now_micros,
        current_year,
        caller_year,
        out,
        workspace,
    );
    let id = workspace.results.new_id();
    if let Some((index, key)) = miss {
        if let Some(spare) = workspace.results.store(table, index, key, id, &mut result) {
            workspace.park_elements(spare.into());
        }
    }
    *slot = Some(result);
    (id, true)
}

/// Compact-mode cached decode: on cache hits, returns `(id, false)` without
/// touching `slot` or copying any `DecodeResult` fields. On misses, decodes a
/// full `DecodeResult` into `slot` and publishes only `(key, id)` in `table`.
#[allow(clippy::too_many_arguments)]
#[inline]
pub(crate) fn decode_id_cached<'a>(
    db: &'a Db,
    input: &str,
    now_micros: i64,
    current_year: i32,
    caller_year: Option<i32>,
    slot: &mut Option<DecodeResult<'a>>,
    table: &result_cache::Table<'a>,
    workspace: &mut DecodeWorkspace<'a>,
) -> (u64, bool) {
    if workspace.results.wants_probe(table) {
        if input.len() == 17 {
            match workspace.results.probe_id(table, db, input, caller_year) {
                result_cache::ProbeId::Hit(id) => return (id, false),
                result_cache::ProbeId::Miss(index, key) => {
                    return decode_id_cached_miss(
                        db,
                        input,
                        now_micros,
                        current_year,
                        caller_year,
                        slot,
                        table,
                        workspace,
                        Some((index, key)),
                    );
                }
                result_cache::ProbeId::Skip => {}
            }
        }
        return decode_id_cached_dirty_or_skip(
            db,
            input,
            now_micros,
            current_year,
            caller_year,
            slot,
            table,
            workspace,
        );
    }
    decode_id_cached_miss(
        db,
        input,
        now_micros,
        current_year,
        caller_year,
        slot,
        table,
        workspace,
        None,
    )
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn decode_id_cached_dirty_or_skip<'a>(
    db: &'a Db,
    input: &str,
    now_micros: i64,
    current_year: i32,
    caller_year: Option<i32>,
    slot: &mut Option<DecodeResult<'a>>,
    table: &result_cache::Table<'a>,
    workspace: &mut DecodeWorkspace<'a>,
) -> (u64, bool) {
    let out = slot.get_or_insert_with(empty_result);
    out.vin = sanitize_into(input, std::mem::take(&mut out.vin));
    let mut miss = None;
    if out.vin != input {
        match workspace.results.probe_id(table, db, &out.vin, caller_year) {
            result_cache::ProbeId::Hit(id) => return (id, false),
            result_cache::ProbeId::Miss(index, key) => miss = Some((index, key)),
            result_cache::ProbeId::Skip => {}
        }
    }
    decode_id_cached_miss(
        db,
        input,
        now_micros,
        current_year,
        caller_year,
        slot,
        table,
        workspace,
        miss,
    )
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn decode_id_cached_miss<'a>(
    db: &'a Db,
    input: &str,
    now_micros: i64,
    current_year: i32,
    caller_year: Option<i32>,
    slot: &mut Option<DecodeResult<'a>>,
    table: &result_cache::Table<'a>,
    workspace: &mut DecodeWorkspace<'a>,
    miss: Option<(usize, result_cache::Key)>,
) -> (u64, bool) {
    let out = slot.take().unwrap_or_else(empty_result);
    let result = decode_full_reusing(
        db,
        input,
        now_micros,
        current_year,
        caller_year,
        out,
        workspace,
    );
    let id = workspace.results.new_id();
    if let Some((index, key)) = miss {
        workspace.results.store_id(table, index, key, id, &result);
    }
    *slot = Some(result);
    (id, true)
}

/// Compact-mode cached decode without constructing [`DecodeResult`] or running
/// `project_into`: hits return `(id, None)` immediately; misses decode a
/// [`RawResult`], publish `(key, id)` when clean, and return `(id, Some(raw))`.
#[cfg(feature = "parquet")]
#[allow(clippy::too_many_arguments)]
#[inline]
pub(crate) fn decode_id_raw_cached<'a>(
    db: &'a Db,
    input: &str,
    now_micros: i64,
    current_year: i32,
    caller_year: Option<i32>,
    table: &result_cache::IdTable,
    workspace: &mut DecodeWorkspace<'a>,
) -> (u64, Option<RawResult<'a>>) {
    if workspace.results.wants_id_probe(table) {
        if input.len() == 17 {
            match workspace
                .results
                .probe_id_table(table, db, input, caller_year)
            {
                result_cache::ProbeId::Hit(id) => return (id, None),
                result_cache::ProbeId::Miss(_, key) => {
                    return decode_id_raw_cached_miss(
                        db,
                        input,
                        now_micros,
                        current_year,
                        caller_year,
                        table,
                        workspace,
                        Some(key),
                    );
                }
                result_cache::ProbeId::Skip => {}
            }
        }
        return decode_id_raw_cached_dirty_or_skip(
            db,
            input,
            now_micros,
            current_year,
            caller_year,
            table,
            workspace,
        );
    }
    decode_id_raw_cached_miss(
        db,
        input,
        now_micros,
        current_year,
        caller_year,
        table,
        workspace,
        None,
    )
}

#[cfg(feature = "parquet")]
#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn decode_id_raw_cached_dirty_or_skip<'a>(
    db: &'a Db,
    input: &str,
    now_micros: i64,
    current_year: i32,
    caller_year: Option<i32>,
    table: &result_cache::IdTable,
    workspace: &mut DecodeWorkspace<'a>,
) -> (u64, Option<RawResult<'a>>) {
    let sanitized = sanitize_into(input, std::mem::take(&mut workspace.vin_buf));
    let mut miss = None;
    if sanitized != input {
        match workspace
            .results
            .probe_id_table(table, db, &sanitized, caller_year)
        {
            result_cache::ProbeId::Hit(id) => {
                workspace.vin_buf = sanitized;
                return (id, None);
            }
            result_cache::ProbeId::Miss(_, key) => miss = Some(key),
            result_cache::ProbeId::Skip => {}
        }
    }
    workspace.vin_buf = sanitized;
    decode_id_raw_cached_miss(
        db,
        input,
        now_micros,
        current_year,
        caller_year,
        table,
        workspace,
        miss,
    )
}

#[cfg(feature = "parquet")]
#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn decode_id_raw_cached_miss<'a>(
    db: &'a Db,
    input: &str,
    now_micros: i64,
    current_year: i32,
    caller_year: Option<i32>,
    table: &result_cache::IdTable,
    workspace: &mut DecodeWorkspace<'a>,
    miss: Option<result_cache::Key>,
) -> (u64, Option<RawResult<'a>>) {
    let raw =
        decode_items_with_workspace(db, input, now_micros, current_year, caller_year, workspace);
    let id = workspace.results.new_id();
    if let Some(key) = miss {
        if raw.error_codes.is_clean_zero() && raw.corrected_vin.is_empty() {
            debug_assert!(raw.check_digit_valid);
            workspace.results.store_id_table(table, key, id);
        }
    }
    (id, Some(raw))
}

pub(crate) fn empty_result<'a>() -> DecodeResult<'a> {
    DecodeResult {
        vin: String::new(),
        wmi: String::new(),
        descriptor: String::new(),
        model_year: None,
        error_codes: Vec::new(),
        check_digit_valid: false,
        corrected_vin: String::new(),
        elements: Elements::default(),
    }
}

pub(crate) struct DecodeWorkspace<'a> {
    item_vectors: [Vec<decode::DecodingItem<'a>>; 3],
    item_vectors_len: usize,
    passes: Vec<Pass<'a>>,
    pattern_scan: decode::PatternScanStorage,
    scratch: decode::DecodeScratch,
    results: result_cache::Worker<'a>,
    /// Emptied element lists: a cache hit leaves its row's list here, and a
    /// decode into a row whose list is shared takes one.
    spare_elements: Vec<Vec<DecodedElement<'a>>>,
    vin_buf: String,
    wmi_buf: String,
    descriptor_buf: String,
}

impl Default for DecodeWorkspace<'_> {
    fn default() -> Self {
        Self {
            item_vectors: std::array::from_fn(|_| Vec::new()),
            item_vectors_len: 0,
            passes: Vec::new(),
            pattern_scan: decode::PatternScanStorage::default(),
            scratch: decode::DecodeScratch::default(),
            results: result_cache::Worker::default(),
            spare_elements: Vec::new(),
            vin_buf: String::new(),
            wmi_buf: String::new(),
            descriptor_buf: String::new(),
        }
    }
}

/// Element lists a worker keeps spare, and the most elements each may hold.
const MAX_SPARE_ELEMENT_LISTS: usize = 8;
pub(crate) const MAX_RETAINED_ELEMENTS: usize = 256;

impl<'a> DecodeWorkspace<'a> {
    /// An empty list to decode into: `elements`' own unless it is shared.
    fn take_elements(&mut self, elements: Elements<'a>) -> Vec<DecodedElement<'a>> {
        elements
            .into_buffer()
            .or_else(|| self.spare_elements.pop())
            .unwrap_or_default()
    }

    /// Keep `elements`' list for a later [`Self::take_elements`] if no other
    /// result shares it and there is room.
    fn park_elements(&mut self, elements: Elements<'a>) {
        if self.spare_elements.len() < MAX_SPARE_ELEMENT_LISTS {
            if let Some(list) = elements.into_buffer() {
                if list.capacity() <= MAX_RETAINED_ELEMENTS {
                    self.spare_elements.push(list);
                }
            }
        }
    }

    fn take_items(&mut self) -> Vec<decode::DecodingItem<'a>> {
        if self.item_vectors_len == 0 {
            Vec::new()
        } else {
            self.item_vectors_len -= 1;
            std::mem::take(&mut self.item_vectors[self.item_vectors_len])
        }
    }

    pub(crate) fn put_items(&mut self, mut items: Vec<decode::DecodingItem<'a>>) {
        const MAX_RETAINED_ITEMS: usize = 256;
        items.clear();
        if items.capacity() <= MAX_RETAINED_ITEMS && self.item_vectors_len < self.item_vectors.len()
        {
            self.item_vectors[self.item_vectors_len] = items;
            self.item_vectors_len += 1;
        }
    }

    fn take_passes(&mut self) -> Vec<Pass<'a>> {
        std::mem::take(&mut self.passes)
    }

    fn put_passes(&mut self, mut passes: Vec<Pass<'a>>) {
        const MAX_RETAINED_PASSES: usize = 4;
        passes.clear();
        if passes.capacity() <= MAX_RETAINED_PASSES {
            self.passes = passes;
        }
    }

    fn take_str_bufs(&mut self) -> (String, String, String) {
        (
            std::mem::take(&mut self.vin_buf),
            std::mem::take(&mut self.wmi_buf),
            std::mem::take(&mut self.descriptor_buf),
        )
    }

    pub(crate) fn put_str_bufs(&mut self, vin: String, wmi: String, descriptor: String) {
        const MAX_CAP: usize = 64;
        if vin.capacity() <= MAX_CAP {
            self.vin_buf = vin;
        }
        if wmi.capacity() <= MAX_CAP {
            self.wmi_buf = wmi;
        }
        if descriptor.capacity() <= MAX_CAP {
            self.descriptor_buf = descriptor;
        }
    }
}

/// Winning pass, before output-specific value resolution and projection.
/// Flat and column callers never need owned provenance strings.
pub(crate) struct RawResult<'a> {
    db: &'a Db,
    pub(crate) vin: String,
    pub(crate) wmi: String,
    pub(crate) descriptor: String,
    pub(crate) model_year: Option<i32>,
    pub(crate) error_codes: errors::ErrorCodes,
    pub(crate) check_digit_valid: bool,
    pub(crate) corrected_vin: String,
    pub(crate) items: Vec<decode::DecodingItem<'a>>,
    /// Default rows not yet in `items` (see [`Db::defaults_independent`]).
    defaults: Option<Defaults>,
}

/// The winning pass's deferred default rows: bit `i` of `mask` selects the
/// vehicle type's template row `i`; they belong at item index `at`.
#[derive(Clone, Copy)]
struct Defaults {
    vehicle_type: i32,
    mask: u64,
    at: usize,
}

/// The embedded database's default rows as finished output records, per
/// vehicle type and by ascending output rank, each with its template row's
/// mask bit. They borrow only `'static` storage, so a full result can copy
/// them instead of building an item and projecting it per VIN.
type DefaultElements = hash::IntMap<i32, DefaultGroup>;

/// One vehicle type's finished default records in SoA layout: compact
/// `(rank, mask_bit)` keys stay separate from the 240-byte records so scanning
/// skipped defaults touches only 16 bytes each.
pub(crate) struct DefaultGroup {
    pub(crate) keys: Box<[(u32, u64)]>,
    pub(crate) records: Box<[DecodedElement<'static>]>,
    /// Pre-escaped flat JSON attribute fragments (`"<var>":<json_val>`), aligned
    /// with `keys`/`records` so flat JSON skips template lookups and 240 B record reads.
    pub(crate) flat_json: Box<[Box<[u8]>]>,
    /// Pre-escaped full JSON element objects, aligned with `keys`/`records` so
    /// direct full JSON emits defaults with a single copy.
    pub(crate) full_json: Box<[Box<[u8]>]>,
    /// `(full_json_len + 1) as u16` indexed by template row bit `0..64` so
    /// Pass 1 full-JSON counting sums active defaults from a single cache line.
    pub(crate) full_json_lens: [u16; 64],
    /// Mask bits `0..64` whose default row passed `projection_meta` and
    /// `rank != u16::MAX` (and fit in `u16`).
    pub(crate) valid_bits: u64,
    /// `false` if any active default row's `full_json.len() + 1` overflowed `u16`.
    pub(crate) full_json_lens_ok: bool,
}

/// One vehicle type's finished default records and the mask of those that apply.
pub(crate) type DefaultRecords = Option<(&'static DefaultGroup, u64)>;

type DefaultMaskTables = hash::IntMap<i32, (u64, i32, Box<[i32]>, Box<[u64]>)>;

fn default_mask_tables(db: &Db) -> Option<&'static DefaultMaskTables> {
    static MASKS: std::sync::OnceLock<(usize, Option<DefaultMaskTables>)> =
        std::sync::OnceLock::new();
    let (embedded_addr, table) = MASKS.get_or_init(|| {
        let embedded = Db::embedded_raw();
        let addr = std::ptr::from_ref(embedded) as usize;
        let table = embedded.defaults_independent().then(|| {
            embedded
                .default_vehicle_types()
                .map(|vehicle_type| {
                    let rows = embedded.default_templates_for(vehicle_type);
                    let mut all = 0u64;
                    let mut all_weight = 0i32;
                    let mut weights = Vec::with_capacity(rows.len().min(64));
                    let mut by_element = Vec::new();
                    for (i, row) in rows.iter().enumerate().take(64) {
                        all |= 1 << i;
                        all_weight += row.weight;
                        weights.push(row.weight);
                        if row.element_id <= tables::MAX_ELEMENT_ID {
                            if let Ok(element) = usize::try_from(row.element_id) {
                                if by_element.len() <= element {
                                    by_element.resize(element + 1, 0);
                                }
                                by_element[element] |= 1 << i;
                            }
                        }
                    }
                    (
                        vehicle_type,
                        (
                            all,
                            all_weight,
                            weights.into_boxed_slice(),
                            by_element.into_boxed_slice(),
                        ),
                    )
                })
                .collect()
        });
        (addr, table)
    });
    if (std::ptr::from_ref(db) as usize) != *embedded_addr {
        return None;
    }
    table.as_ref()
}

fn default_elements(db: &Db) -> Option<&'static DefaultElements> {
    static ELEMENTS: std::sync::OnceLock<DefaultElements> = std::sync::OnceLock::new();
    let embedded = Db::embedded_raw();
    if !std::ptr::eq(db, embedded) || !embedded.defaults_independent() {
        return None;
    }
    Some(ELEMENTS.get_or_init(|| {
        let ranks = embedded.output_ranks();
        let projection_meta = embedded.projection_meta_lookup();
        embedded
            .default_vehicle_types()
            .map(|vehicle_type| {
                let rows = embedded
                    .default_templates_for(vehicle_type)
                    .iter()
                    .map(|dv| {
                        let meta = projection_meta(dv.element_id)?;
                        let rank = *ranks.get(usize::try_from(dv.element_id).ok()?)?;
                        let attribute_id = embedded.s(dv.attribute_id);
                        let value = if dv.not_applicable {
                            std::borrow::Cow::Borrowed("Not Applicable")
                        } else {
                            resolve::felement_attribute_value(
                                embedded,
                                dv.element_id,
                                std::borrow::Cow::Borrowed(attribute_id),
                            )
                        };
                        Some((
                            rank,
                            DecodedElement {
                                group_name: &meta.group_name,
                                variable: &meta.variable,
                                // Keep every field borrowed so records copy bitwise
                                // (see `copy_default_record`). A default value
                                // with a tab or line break is scrubbed once and
                                // kept for the life of the process.
                                value: match scrub_value(value) {
                                    std::borrow::Cow::Owned(scrubbed) => {
                                        std::borrow::Cow::Borrowed(&*Box::leak(
                                            scrubbed.into_boxed_str(),
                                        ))
                                    }
                                    borrowed => borrowed,
                                },
                                element_id: dv.element_id,
                                attribute_id: std::borrow::Cow::Borrowed(attribute_id),
                                code: &meta.code,
                                data_type: &meta.data_type,
                                decode: &meta.decode,
                                source: std::borrow::Cow::Borrowed(default_record_source()),
                                pattern_id: None,
                                vin_schema_id: None,
                                keys: std::borrow::Cow::Borrowed(""),
                                created_on: opt_i64(dv.created_on),
                                wmi_id: None,
                                to_be_qced: false,
                            },
                        ))
                    })
                    .enumerate()
                    .filter_map(|(row, record)| {
                        let (rank, record) = record?;
                        (rank != u16::MAX).then(|| {
                            (
                                u32::from(rank),
                                1u64.checked_shl(row as u32).unwrap_or(0),
                                record,
                            )
                        })
                    })
                    .collect::<Vec<_>>();
                let mut rows = rows;
                rows.sort_by_key(|row| row.0);
                let mut keys = Vec::with_capacity(rows.len());
                let mut records = Vec::with_capacity(rows.len());
                let mut flat_json = Vec::with_capacity(rows.len());
                let mut full_json = Vec::with_capacity(rows.len());
                let mut full_json_lens = [0u16; 64];
                let mut valid_bits = 0u64;
                let mut full_json_lens_ok = true;
                for (rank, bit, record) in rows {
                    flat_json.push(json::precompute_flat_fragment(
                        record.variable,
                        record.element_id,
                        record.value.as_ref(),
                    ));
                    let full = json::precompute_full_element(&record);
                    if bit != 0 {
                        match full
                            .len()
                            .checked_add(1)
                            .and_then(|n| u16::try_from(n).ok())
                        {
                            Some(len) => {
                                full_json_lens[bit.trailing_zeros() as usize] = len;
                                valid_bits |= bit;
                            }
                            None => full_json_lens_ok = false,
                        }
                    }
                    full_json.push(full);
                    keys.push((rank, bit));
                    records.push(record);
                }
                (
                    vehicle_type,
                    DefaultGroup {
                        keys: keys.into_boxed_slice(),
                        records: records.into_boxed_slice(),
                        flat_json: flat_json.into_boxed_slice(),
                        full_json: full_json.into_boxed_slice(),
                        full_json_lens,
                        valid_bits,
                        full_json_lens_ok,
                    },
                )
            })
            .collect()
    }))
}

/// The `source` text of every default record. Wrapping it in `UnsafeCell`
/// places the static in a mutable data section so LLVM `ConstantMerge` and
/// linker string-merging can never fold an identical `"Default"` literal onto
/// its address; borrowing these exact bytes therefore unambiguously identifies
/// a default record copy.
struct UniqueRecordSource(std::cell::UnsafeCell<[u8; 7]>);

// SAFETY: the bytes inside are never mutated after initialization.
unsafe impl Sync for UniqueRecordSource {}

static DEFAULT_RECORD_SOURCE: UniqueRecordSource =
    UniqueRecordSource(std::cell::UnsafeCell::new(*b"Default"));

fn default_record_source() -> &'static str {
    // SAFETY: `DEFAULT_RECORD_SOURCE` is immutable ASCII for the process lifetime.
    let bytes = unsafe { &*DEFAULT_RECORD_SOURCE.0.get() };
    std::str::from_utf8(bytes).expect("ASCII")
}

/// Empty `elements`, skipping the drop checks of default record copies: every
/// field of a record borrows `'static` text (see [`copy_default_record`]), so
/// dropping one frees nothing, and they are two thirds of a full result.
pub(crate) fn clear_elements(elements: &mut Vec<DecodedElement<'_>>) {
    let len = elements.len();
    // SAFETY: the length is zeroed first, so each element is dropped at most
    // once even if a drop panics; the skipped ones own no heap memory.
    unsafe {
        elements.set_len(0);
        let base = elements.as_mut_ptr();
        for i in 0..len {
            let element = base.add(i);
            let is_record = matches!(
                &(*element).source,
                std::borrow::Cow::Borrowed(source)
                    if std::ptr::eq(source.as_ptr(), DEFAULT_RECORD_SOURCE.0.get().cast::<u8>())
            );
            if !is_record {
                std::ptr::drop_in_place(element);
            }
        }
    }
}

/// A default record as an independent output element, copied bitwise.
#[inline(always)]
fn copy_default_record<'a>(record: &DecodedElement<'static>) -> DecodedElement<'a> {
    debug_assert!([
        &record.value,
        &record.attribute_id,
        &record.source,
        &record.keys
    ]
    .iter()
    .all(|text| matches!(text, std::borrow::Cow::Borrowed(_))));
    // SAFETY: `default_elements` builds records whose every field borrows
    // `'static` text, so the copy owns nothing and neither copy's drop frees.
    unsafe { std::ptr::read(record) }
}

/// Year-independent database and validation facts for one sanitized VIN.
struct VinPassContext<'a> {
    /// First row regardless of publication, matching `wmi_any` semantics.
    any_wmi: Option<&'a tables::ArchivedWmi>,
    /// Row index into `db.wmis()` for `any_wmi`, hoisted for charset cache lookup.
    wmi_row_idx: Option<usize>,
    /// First row public at this decode's fixed clock.
    public_wmi: Option<&'a tables::ArchivedWmi>,
    /// Contiguous `wmi_vinschema` rows for `public_wmi`, hoisted across passes.
    wvs_rows: &'a [tables::ArchivedWmiVinSchema],
    is_car_mpv_lt: bool,
    is_vin_exception: bool,
}

impl<'a> VinPassContext<'a> {
    fn new(db: &'a Db, vin: &str, var_wmi: &str, now_micros: i64) -> Self {
        let (any_wmi, public_wmi) = db.wmi_context(var_wmi, now_micros);
        let wmi_row_idx = any_wmi.and_then(|row| db.wmi_row_index(row));
        let wvs_rows = public_wmi.map_or(&[][..], |w| db.wmi_vinschema_for(w.id.to_native()));
        Self {
            any_wmi,
            wmi_row_idx,
            public_wmi,
            wvs_rows,
            is_car_mpv_lt: any_wmi
                .map(tables::ArchivedWmi::is_car_mpv_lt)
                .unwrap_or(false),
            is_vin_exception: db.vinexception_checkdigit(vin),
        }
    }
}

impl<'a> RawResult<'a> {
    /// Put deferred default rows into `items`, exactly where the core pass
    /// would have placed them. Every item-based output shape starts here.
    fn materialize_defaults(&mut self) {
        if let Some(d) = self.defaults.take() {
            decode::insert_default_values(self.db, &mut self.items, d.vehicle_type, d.mask, d.at);
        }
    }

    /// Deferred defaults as finished records when available, else materialized.
    pub(crate) fn default_records(&mut self) -> DefaultRecords {
        let d = self.defaults?;
        let Some(group) =
            default_elements(self.db).and_then(|by_type| by_type.get(&d.vehicle_type))
        else {
            self.materialize_defaults();
            return None;
        };
        self.defaults = None;
        Some((group, d.mask))
    }

    fn full(mut self) -> DecodeResult<'a> {
        let defaults = self.default_records();
        DecodeResult {
            vin: self.vin,
            wmi: self.wmi,
            descriptor: self.descriptor,
            model_year: self.model_year,
            error_codes: self.error_codes.to_vec(),
            check_digit_valid: self.check_digit_valid,
            corrected_vin: self.corrected_vin,
            elements: project(self.db, self.items, defaults),
        }
    }

    fn into_flat_with_builder<B: RawFlatBuilder<'a>>(
        mut self,
        workspace: &mut DecodeWorkspace<'a>,
        mut builder: B,
    ) -> B::Out {
        fn emit_from_full<'db, B: RawFlatBuilder<'db>>(
            db: &'db Db,
            result: DecodeResult<'db>,
            builder: &mut B,
        ) {
            builder.begin(
                RawFlatHeader {
                    vin: &result.vin,
                    wmi: &result.wmi,
                    descriptor: &result.descriptor,
                    corrected_vin: &result.corrected_vin,
                    model_year: result.model_year,
                    error_codes: result.error_codes.clone(),
                    check_digit_valid: result.check_digit_valid,
                },
                result.elements.len(),
            );
            let pairs = result
                .elements
                .iter()
                .map(|e| (e.variable, e.element_id, e.value.as_ref()));
            let flattened = if db.unique_public_variables() {
                flatten_unique_variables(pairs)
            } else {
                flatten_values(pairs)
            };
            for (name, val) in flattened {
                match val {
                    Flat::One(s) => builder.attr(name, RawFlatValue::One(s)),
                    Flat::Many(vs) => {
                        for (i, s) in vs.into_iter().enumerate() {
                            if i == 0 {
                                builder.attr(name, RawFlatValue::ManyFirst(s));
                            } else {
                                builder.attr(name, RawFlatValue::ManyNext(s));
                            }
                        }
                    }
                }
            }
        }
        if !self.db.unique_public_variables() {
            let db = self.db;
            let result = self.full_into_workspace(Vec::new(), workspace);
            emit_from_full(db, result, &mut builder);
            return builder.finish();
        }
        let defaults = self.default_records();
        const RANK_WORDS: usize = 4;
        const MAX_INLINE_DUPS: usize = 8;
        let mut ranked = [0u64; RANK_WORDS];
        let mut item_at = [std::mem::MaybeUninit::<u16>::uninit(); RANK_WORDS * 64];
        let mut dups = [(0u16, 0u16); MAX_INLINE_DUPS];
        let mut dup_len = 0usize;
        let ranks = self.db.output_ranks();
        let meta_by_rank = self.db.projection_meta_by_rank();
        let max_rank = (RANK_WORDS * 64).min(meta_by_rank.len());
        let mut placed_count = 0usize;
        let placed = self.items.len() <= usize::from(u16::MAX)
            && self.items.iter().enumerate().all(|(index, it)| {
                let rank = usize::try_from(it.element_id)
                    .ok()
                    .and_then(|id| ranks.get(id).copied())
                    .unwrap_or(u16::MAX);
                if rank == u16::MAX {
                    return true;
                }
                if usize::from(rank) >= max_rank {
                    return false;
                }
                let (word, bit) = (usize::from(rank / 64), rank % 64);
                if ranked[word] >> bit & 1 != 0 {
                    if dup_len >= MAX_INLINE_DUPS {
                        return false;
                    }
                    dups[dup_len] = (rank, index as u16);
                    dup_len += 1;
                    return true;
                }
                ranked[word] |= 1 << bit;
                // SAFETY: rank < max_rank <= RANK_WORDS * 64.
                unsafe { item_at.get_unchecked_mut(usize::from(rank)) }.write(index as u16);
                placed_count += 1;
                true
            });
        if !placed {
            let db = self.db;
            let result = self.full_with_defaults_into_workspace(defaults, Vec::new(), workspace);
            emit_from_full(db, result, &mut builder);
            return builder.finish();
        }
        let (keys, records, mask) = match defaults {
            Some((group, mask)) => (&*group.keys, &*group.records, mask),
            None => (&[][..], &[][..], 0),
        };
        builder.begin(
            RawFlatHeader {
                vin: &self.vin,
                wmi: &self.wmi,
                descriptor: &self.descriptor,
                corrected_vin: &self.corrected_vin,
                model_year: self.model_year,
                error_codes: self.error_codes.to_vec(),
                check_digit_valid: self.check_digit_valid,
            },
            placed_count + mask.count_ones() as usize,
        );
        let db = self.db;
        let mut next = 0usize;
        let push_default = |builder: &mut B, rec: &DecodedElement<'static>| {
            let val = rec.value.as_ref();
            if tables::is_exempt(rec.element_id) {
                builder.attr(rec.variable, RawFlatValue::ManyFirst(val));
            } else {
                builder.attr(rec.variable, RawFlatValue::One(val));
            }
        };
        for (word, mut bits) in ranked.into_iter().enumerate() {
            while bits != 0 {
                let rank = (word * 64 + bits.trailing_zeros() as usize) as u32;
                bits &= bits - 1;
                while next < keys.len() && keys[next].0 < rank {
                    if mask & keys[next].1 != 0 {
                        push_default(&mut builder, &records[next]);
                    }
                    next += 1;
                }
                // SAFETY: bit set in `ranked` guarantees `item_at[rank]` was written with `< self.items.len()`.
                let index = usize::from(unsafe { *item_at[rank as usize].assume_init_ref() });
                let id = self.items[index].element_id;
                let meta = &meta_by_rank[rank as usize];
                let first = {
                    let it = &mut self.items[index];
                    if simd::eq_bytes_3(&it.value, b"XXX") {
                        resolve::felement_attribute_value(
                            db,
                            id,
                            std::mem::take(&mut it.attribute_id),
                        )
                    } else {
                        scrub_value(std::mem::take(&mut it.value))
                    }
                };
                if tables::is_exempt(id) {
                    builder.attr(&meta.variable, RawFlatValue::ManyFirst(first.as_ref()));
                    if dup_len != 0 {
                        for &(dup_rank, dup_idx) in &dups[..dup_len] {
                            if u32::from(dup_rank) == rank {
                                let dit = &mut self.items[usize::from(dup_idx)];
                                let dval = if simd::eq_bytes_3(&dit.value, b"XXX") {
                                    resolve::felement_attribute_value(
                                        db,
                                        id,
                                        std::mem::take(&mut dit.attribute_id),
                                    )
                                } else {
                                    scrub_value(std::mem::take(&mut dit.value))
                                };
                                builder.attr(&meta.variable, RawFlatValue::ManyNext(dval.as_ref()));
                            }
                        }
                    }
                } else {
                    builder.attr(&meta.variable, RawFlatValue::One(first.as_ref()));
                }
            }
        }
        while next < keys.len() {
            if mask & keys[next].1 != 0 {
                push_default(&mut builder, &records[next]);
            }
            next += 1;
        }
        workspace.put_items(self.items);
        workspace.put_str_bufs(self.vin, self.wmi, self.descriptor);
        builder.finish()
    }

    fn into_flat_with_workspace(mut self, workspace: &mut DecodeWorkspace<'a>) -> FlatResult<'a> {
        if !self.db.unique_public_variables() {
            let db = self.db;
            return db.flatten(&self.full_into_workspace(Vec::new(), workspace));
        }
        let defaults = self.default_records();
        const RANK_WORDS: usize = 4;
        const MAX_INLINE_DUPS: usize = 8;
        let mut ranked = [0u64; RANK_WORDS];
        let mut item_at = [std::mem::MaybeUninit::<u16>::uninit(); RANK_WORDS * 64];
        let mut dups = [(0u16, 0u16); MAX_INLINE_DUPS];
        let mut dup_len = 0usize;
        let ranks = self.db.output_ranks();
        let meta_by_rank = self.db.projection_meta_by_rank();
        let max_rank = (RANK_WORDS * 64).min(meta_by_rank.len());
        let mut placed_count = 0usize;
        let placed = self.items.len() <= usize::from(u16::MAX)
            && self.items.iter().enumerate().all(|(index, it)| {
                let rank = usize::try_from(it.element_id)
                    .ok()
                    .and_then(|id| ranks.get(id).copied())
                    .unwrap_or(u16::MAX);
                if rank == u16::MAX {
                    return true;
                }
                if usize::from(rank) >= max_rank {
                    return false;
                }
                let (word, bit) = (usize::from(rank / 64), rank % 64);
                if ranked[word] >> bit & 1 != 0 {
                    if dup_len >= MAX_INLINE_DUPS {
                        return false;
                    }
                    dups[dup_len] = (rank, index as u16);
                    dup_len += 1;
                    return true;
                }
                ranked[word] |= 1 << bit;
                // SAFETY: rank < max_rank <= RANK_WORDS * 64.
                unsafe { item_at.get_unchecked_mut(usize::from(rank)) }.write(index as u16);
                placed_count += 1;
                true
            });
        if !placed {
            let db = self.db;
            return db.flatten(&self.full_with_defaults_into_workspace(
                defaults,
                Vec::new(),
                workspace,
            ));
        }
        let (keys, records, mask) = match defaults {
            Some((group, mask)) => (&*group.keys, &*group.records, mask),
            None => (&[][..], &[][..], 0),
        };
        let db = self.db;
        let mut attributes: Vec<(&'a str, FlatValue)> =
            Vec::with_capacity(placed_count + mask.count_ones() as usize);
        let mut next = 0usize;
        let push_default = |attrs: &mut Vec<(&'a str, FlatValue)>,
                            rec: &DecodedElement<'static>| {
            let val = rec.value.as_ref().to_owned();
            attrs.push((
                rec.variable,
                if tables::is_exempt(rec.element_id) {
                    FlatValue::Many(vec![val])
                } else {
                    FlatValue::One(val)
                },
            ));
        };
        for (word, mut bits) in ranked.into_iter().enumerate() {
            while bits != 0 {
                let rank = (word * 64 + bits.trailing_zeros() as usize) as u32;
                bits &= bits - 1;
                while next < keys.len() && keys[next].0 < rank {
                    if mask & keys[next].1 != 0 {
                        push_default(&mut attributes, &records[next]);
                    }
                    next += 1;
                }
                // SAFETY: bit set in `ranked` guarantees `item_at[rank]` was written with `< self.items.len()`.
                let index = usize::from(unsafe { *item_at[rank as usize].assume_init_ref() });
                let id = self.items[index].element_id;
                let meta = &meta_by_rank[rank as usize];
                let first = {
                    let it = &mut self.items[index];
                    if simd::eq_bytes_3(&it.value, b"XXX") {
                        resolve::felement_attribute_value(
                            db,
                            id,
                            std::mem::take(&mut it.attribute_id),
                        )
                    } else {
                        scrub_value(std::mem::take(&mut it.value))
                    }
                    .into_owned()
                };
                if tables::is_exempt(id) {
                    let mut values = vec![first];
                    if dup_len != 0 {
                        for &(dup_rank, dup_idx) in &dups[..dup_len] {
                            if u32::from(dup_rank) == rank {
                                let dit = &mut self.items[usize::from(dup_idx)];
                                let dval = if simd::eq_bytes_3(&dit.value, b"XXX") {
                                    resolve::felement_attribute_value(
                                        db,
                                        id,
                                        std::mem::take(&mut dit.attribute_id),
                                    )
                                } else {
                                    scrub_value(std::mem::take(&mut dit.value))
                                }
                                .into_owned();
                                values.push(dval);
                            }
                        }
                    }
                    attributes.push((&meta.variable, FlatValue::Many(values)));
                } else {
                    attributes.push((&meta.variable, FlatValue::One(first)));
                }
            }
        }
        while next < keys.len() {
            if mask & keys[next].1 != 0 {
                push_default(&mut attributes, &records[next]);
            }
            next += 1;
        }
        workspace.put_items(self.items);
        FlatResult {
            vin: self.vin,
            wmi: self.wmi,
            descriptor: self.descriptor,
            model_year: self.model_year,
            error_codes: self.error_codes.to_vec(),
            check_digit_valid: self.check_digit_valid,
            corrected_vin: self.corrected_vin,
            attributes,
        }
    }

    pub(crate) fn full_with_defaults_into_workspace(
        mut self,
        defaults: DefaultRecords,
        mut elements: Vec<DecodedElement<'a>>,
        workspace: &mut DecodeWorkspace<'a>,
    ) -> DecodeResult<'a> {
        let owned = project_reusing(self.db, &mut self.items, defaults, &mut elements);
        let result = DecodeResult {
            vin: self.vin,
            wmi: self.wmi,
            descriptor: self.descriptor,
            model_year: self.model_year,
            error_codes: self.error_codes.to_vec(),
            check_digit_valid: self.check_digit_valid,
            corrected_vin: self.corrected_vin,
            elements: Elements::from_vec_with_owned(elements, owned),
        };
        workspace.put_items(self.items);
        result
    }

    fn full_into_workspace(
        mut self,
        elements: Vec<DecodedElement<'a>>,
        workspace: &mut DecodeWorkspace<'a>,
    ) -> DecodeResult<'a> {
        let defaults = self.default_records();
        self.full_with_defaults_into_workspace(defaults, elements, workspace)
    }
}

fn decode_items<'a>(
    db: &'a Db,
    input: &str,
    now_micros: i64,
    current_year: i32,
    caller_year: Option<i32>,
) -> RawResult<'a> {
    decode_items_with_pruning(db, input, now_micros, current_year, caller_year, true)
}

pub(crate) fn decode_items_with_workspace<'a>(
    db: &'a Db,
    input: &str,
    now_micros: i64,
    current_year: i32,
    caller_year: Option<i32>,
    workspace: &mut DecodeWorkspace<'a>,
) -> RawResult<'a> {
    let (vin, wmi, descriptor) = workspace.take_str_bufs();
    decode_items_with_pruning_and_buffers_workspace(
        db,
        input,
        now_micros,
        current_year,
        caller_year,
        true,
        vin,
        wmi,
        descriptor,
        workspace,
    )
}

fn decode_items_with_pruning<'a>(
    db: &'a Db,
    input: &str,
    now_micros: i64,
    current_year: i32,
    caller_year: Option<i32>,
    prune: bool,
) -> RawResult<'a> {
    let mut workspace = DecodeWorkspace::default();
    decode_items_with_pruning_and_buffers_workspace(
        db,
        input,
        now_micros,
        current_year,
        caller_year,
        prune,
        String::new(),
        String::new(),
        String::new(),
        &mut workspace,
    )
}

#[allow(clippy::too_many_arguments)]
fn decode_items_with_pruning_and_buffers_workspace<'a>(
    db: &'a Db,
    input: &str,
    now_micros: i64,
    current_year: i32,
    caller_year: Option<i32>,
    prune: bool,
    vin: String,
    wmi: String,
    descriptor: String,
    workspace: &mut DecodeWorkspace<'a>,
) -> RawResult<'a> {
    let vin = sanitize_into(input, vin);
    let var_wmi = sanitized_wmi_into(&vin, wmi);
    let descriptor = sanitized_descriptor_into(&vin, descriptor);
    let var_keys = decode::build_var_keys_stack(&vin);
    let context = VinPassContext::new(db, &vin, &var_wmi, now_micros);

    let v_limit = current_year + 2;
    let plan = year::resolve_years_with_wmi(&vin, db, context.any_wmi, current_year);

    let mut passes = workspace.take_passes();
    // Shared by every pass of this decode: the key scan does not vary with year.
    workspace.pattern_scan.reset_for_decode();
    let element_weights = db.element_weights();
    let mask_tables = default_mask_tables(db);
    let corrections_unweighted = db.correction_elements_unweighted();
    let mut model_year_source = std::borrow::Cow::Borrowed(decode::DEFAULT_MODEL_YEAR_SOURCE);
    let mut do3and4 = true;

    // Pass 1: a year pinned to the descriptor replaces every other pass.
    let dmy = db.descriptor_years().get(&descriptor);
    let dmy = dmy.filter(|y| (1980..=v_limit).contains(y));
    if let Some(dmy) = dmy {
        do3and4 = false;
        run_pass_into(
            db,
            &vin,
            &var_wmi,
            var_keys.as_str(),
            &descriptor,
            1,
            Some(dmy),
            &descriptor,
            true,
            caller_year.is_some_and(|yc| yc != dmy),
            i32::MIN,
            None,
            caller_year,
            false,
            element_weights,
            mask_tables,
            corrections_unweighted,
            &context,
            workspace,
            &mut passes,
        );
    }

    // Pass 2: caller year, only when in [1980, v_limit] and not already a candidate.
    if let Some(yc) = caller_year.filter(|_| dmy.is_none()) {
        if (1980..=v_limit).contains(&yc) {
            if Some(yc) == plan.rmy || Some(yc) == plan.omy {
                // SQL sets @do3and4 = 1 here; it is already 1, so this arm is a
                // no-op. Kept explicit to mirror spvindecode.sql line-for-line.
            } else {
                model_year_source = std::borrow::Cow::Owned(yc.to_string());
                let pushed = run_pass_into(
                    db,
                    &vin,
                    &var_wmi,
                    var_keys.as_str(),
                    &descriptor,
                    2,
                    Some(yc),
                    model_year_source.as_ref(),
                    true,
                    true,
                    i32::MIN,
                    None,
                    caller_year,
                    false,
                    element_weights,
                    mask_tables,
                    corrections_unweighted,
                    &context,
                    workspace,
                    &mut passes,
                );
                assert!(pushed, "the first pass is never pruned");
                let p = passes.last().expect("pushed above");
                do3and4 = p.err.codes.contains(&8) && plan.rmy.is_some();
            }
        }
    }

    if do3and4 {
        // Pass 3: rmy.
        let e12 = caller_year.is_some() && plan.rmy.is_some() && caller_year != plan.rmy;
        let floor = if prune {
            best_error_value(&passes)
        } else {
            i32::MIN
        };
        let max_err3 = if e12 { tables::errorcode_weight(12) } else { 0 };
        let best_so_far = if prune && floor >= max_err3 && corrections_unweighted {
            best_pass_with_score(&mut passes, db, caller_year)
        } else {
            None
        };
        let need_score3 = !passes.is_empty() || plan.omy.is_some();
        run_pass_into(
            db,
            &vin,
            &var_wmi,
            var_keys.as_str(),
            &descriptor,
            3,
            plan.rmy,
            model_year_source.as_ref(),
            plan.conclusive,
            e12,
            floor,
            best_so_far,
            caller_year,
            need_score3,
            element_weights,
            mask_tables,
            corrections_unweighted,
            &context,
            workspace,
            &mut passes,
        );
        // Pass 4: omy (only when inconclusive).
        if let Some(omy) = plan.omy {
            let e12 = caller_year.is_some() && caller_year != Some(omy);
            let floor = if prune {
                best_error_value(&passes)
            } else {
                i32::MIN
            };
            let max_err4 = if e12 { tables::errorcode_weight(12) } else { 0 };
            let best_so_far = if prune && floor >= max_err4 && corrections_unweighted {
                best_pass_with_score(&mut passes, db, caller_year)
            } else {
                None
            };
            let need_score4 = !passes.is_empty();
            run_pass_into(
                db,
                &vin,
                &var_wmi,
                var_keys.as_str(),
                &descriptor,
                4,
                Some(omy),
                model_year_source.as_ref(),
                plan.conclusive,
                e12,
                floor,
                best_so_far,
                caller_year,
                need_score4,
                element_weights,
                mask_tables,
                corrections_unweighted,
                &context,
                workspace,
                &mut passes,
            );
        }
    }

    let best_id = best_pass(&mut passes, db, caller_year);
    let best_index = passes
        .iter()
        .position(|pass| pass.id == best_id)
        .expect("at least one pass ran");
    let mut best = passes.swap_remove(best_index);
    for pass in passes.drain(..) {
        workspace.put_items(pass.items);
    }
    workspace.put_passes(passes);

    let mut items = best.items;
    debug_assert!(items.iter().all(|it| !it.to_be_qced));
    let defaults = best.defaults.map(|(vehicle_type, at)| Defaults {
        vehicle_type,
        mask: best
            .cached_default_mask
            .unwrap_or_else(|| decode::default_mask(db, vehicle_type, &items[..at])),
        at,
    });
    if !best.corrections_appended {
        append_corrections(db, &mut items, &mut best.err, &descriptor);
    }

    RawResult {
        db,
        vin,
        wmi: var_wmi,
        descriptor,
        model_year: best.model_year,
        error_codes: best.err.codes,
        check_digit_valid: best.err.check_digit_valid,
        corrected_vin: best.err.corrected_vin,
        items,
        defaults,
    }
}

/// ErrorValue is the first score component, before element weights and the
/// caller-year bonus. Only a strictly worse upper bound permits pruning.
fn best_error_value(passes: &[Pass]) -> i32 {
    passes
        .iter()
        .map(|p| p.cached_score.map_or(p.err_value, |s| s.0))
        .max()
        .unwrap_or(i32::MIN)
}

/// Run one `spvindecode_core` pass, append its corrections, and write the
/// resulting [`Pass`] directly into `passes` (avoiding a 184-byte `Option<Pass>`
/// stack return copy). Returns `true` if a pass was pushed.
#[allow(clippy::too_many_arguments)]
fn run_pass_into<'a>(
    db: &'a Db,
    vin: &str,
    var_wmi: &str,
    var_keys: &str,
    descriptor: &str,
    id: i32,
    model_year: Option<i32>,
    model_year_source: &str,
    conclusive: bool,
    error12: bool,
    error_floor: i32,
    best_so_far: Option<(i32, Score)>,
    caller_year: Option<i32>,
    need_score: bool,
    element_weights: &[i32],
    mask_tables: Option<&'static DefaultMaskTables>,
    corrections_unweighted: bool,
    context: &VinPassContext<'a>,
    workspace: &mut DecodeWorkspace<'a>,
    passes: &mut Vec<Pass<'a>>,
) -> bool {
    if error12 && error_floor > tables::errorcode_weight(12) {
        return false;
    }
    // No WMI means error 7; no PatternId-bearing item means error 8. All
    // additional code weights are non-positive, so this bounds either score.
    let ceiling = tables::errorcode_weight(7).max(tables::errorcode_weight(8));
    if error_floor > ceiling
        && (context.public_wmi.is_none()
            || !db.may_have_pattern_rows_in(context.wvs_rows, model_year))
    {
        return false;
    }
    if error_floor > -100
        && errors::has_charset_error(db, vin, var_wmi, context.wmi_row_idx, model_year)
    {
        return false;
    }
    let items = workspace.take_items();
    let core = decode::decode_core_into_with_scratch(
        db,
        context.public_wmi,
        context.wvs_rows,
        var_keys,
        model_year,
        model_year_source,
        &mut workspace.pattern_scan,
        &mut workspace.scratch,
        items,
    );
    if error_floor > ceiling
        && !core
            .items
            .iter()
            .any(|it| it.pattern_id != tables::NULL_I32)
    {
        workspace.put_items(core.items);
        return false;
    }
    let mut pre_score: Option<(i32, i32, Option<i32>, u64)> = None;
    if let Some((best_id, best_score)) = best_so_far {
        let max_possible_err = if error12 {
            tables::errorcode_weight(12)
        } else {
            0
        };
        if best_score.0 >= max_possible_err {
            let (ew, pat, my, dmask) = score_core(
                &core.items,
                core.defaults.map(|vt| (vt, core.items.len())),
                db,
                caller_year,
            );
            let optimistic = (max_possible_err, ew, pat, my);
            if cmp_score(id, optimistic, best_id, best_score) != std::cmp::Ordering::Greater {
                workspace.put_items(core.items);
                return false;
            }
            pre_score = Some((ew, pat, my, dmask));
        }
    }
    let err_flags = errors::pack_error_flags(
        error12,
        conclusive,
        context.is_car_mpv_lt,
        context.is_vin_exception,
    );
    let mut err;
    if need_score && pre_score.is_none() && corrections_unweighted {
        if let Some(tables) = mask_tables {
            let mask_entry = core.defaults.and_then(|vt| {
                tables
                    .get(&vt)
                    .map(|(all, all_weight, weights, by_element)| {
                        (*all, *all_weight, &**weights, &**by_element)
                    })
            });
            let (e, s) = errors::compute_errors_and_score_with_context(
                db,
                vin,
                var_wmi,
                context.wmi_row_idx,
                &core,
                model_year,
                err_flags,
                errors::ScoreInputs {
                    element_weights,
                    mask_entry,
                    caller_year,
                },
            );
            err = e;
            pre_score = Some(s);
        } else {
            err = errors::compute_errors_with_context(
                db,
                vin,
                var_wmi,
                context.wmi_row_idx,
                &core,
                model_year,
                err_flags,
            );
        }
    } else {
        err = errors::compute_errors_with_context(
            db,
            vin,
            var_wmi,
            context.wmi_row_idx,
            &core,
            model_year,
            err_flags,
        );
    }

    let defaults = core
        .defaults
        .map(|vehicle_type| (vehicle_type, core.items.len()));
    let mut items = core.items;
    let err_value: i32 = if err.codes.is_clean_zero() {
        0
    } else {
        err.codes.iter().map(tables::errorcode_weight).sum()
    };
    let corrections_appended = if corrections_unweighted {
        false
    } else {
        append_corrections(db, &mut items, &mut err, descriptor);
        true
    };
    let (cached_score, cached_default_mask) = match pre_score {
        Some((ew, pat, my, dmask)) if !corrections_appended => {
            (Some((err_value, ew, pat, my)), defaults.map(|_| dmask))
        }
        _ => (None, None),
    };

    passes.reserve(1);
    let len = passes.len();
    // SAFETY: `reserve(1)` ensures `passes.as_mut_ptr().add(len)` is valid and
    // aligned for a `Pass<'a>` write. All fallible/allocating work completed
    // above, so writing fields in place cannot unwind mid-initialization.
    unsafe {
        let out = passes.as_mut_ptr().add(len);
        std::ptr::addr_of_mut!((*out).id).write(id);
        std::ptr::addr_of_mut!((*out).model_year).write(model_year);
        std::ptr::addr_of_mut!((*out).items).write(items);
        std::ptr::addr_of_mut!((*out).defaults).write(defaults);
        std::ptr::addr_of_mut!((*out).err).write(err);
        std::ptr::addr_of_mut!((*out).err_value).write(err_value);
        std::ptr::addr_of_mut!((*out).corrections_appended).write(corrections_appended);
        std::ptr::addr_of_mut!((*out).cached_score).write(cached_score);
        std::ptr::addr_of_mut!((*out).cached_default_mask).write(cached_default_mask);
        passes.set_len(len + 1);
    }
    true
}

fn cmp_score(ida: i32, sa: Score, idb: i32, sb: Score) -> std::cmp::Ordering {
    sa.0.cmp(&sb.0)
        .then(sa.1.cmp(&sb.1))
        .then(sa.2.cmp(&sb.2))
        .then(cmp_year_nulls_last(sa.3, sb.3))
        .then(idb.cmp(&ida)) // lower id wins ties
}

fn best_pass_with_score(
    passes: &mut [Pass],
    db: &Db,
    caller_year: Option<i32>,
) -> Option<(i32, Score)> {
    let mut best: Option<(i32, Score)> = None;
    for pass in passes.iter_mut() {
        let s = match pass.cached_score {
            Some(cached) => cached,
            None => {
                let (ew, pat, my, dmask) = score_core(&pass.items, pass.defaults, db, caller_year);
                let s = (pass.err_value, ew, pat, my);
                pass.cached_score = Some(s);
                if pass.defaults.is_some() {
                    pass.cached_default_mask = Some(dmask);
                }
                s
            }
        };
        if best
            .is_none_or(|(bid, bs)| cmp_score(pass.id, s, bid, bs) == std::cmp::Ordering::Greater)
        {
            best = Some((pass.id, s));
        }
    }
    best
}

/// Pick the best pass by the `x` scoring table: ErrorValue desc, ElementsWeight
/// desc, Patterns desc, ModelYear desc (NULLs last), then lowest pass id.
fn best_pass(passes: &mut [Pass], db: &Db, caller_year: Option<i32>) -> i32 {
    if let [pass] = passes {
        return pass.id;
    }
    // Score each candidate once, caching both score and default mask.
    best_pass_with_score(passes, db, caller_year)
        .map(|(id, _)| id)
        .unwrap_or(0)
}

/// (ErrorValue, ElementsWeight, Patterns, ModelYear+bonus) for a pass.
type Score = (i32, i32, i32, Option<i32>);

fn score_core(
    items: &[decode::DecodingItem<'_>],
    defaults: Option<(i32, usize)>,
    db: &Db,
    caller_year: Option<i32>,
) -> (i32, i32, Option<i32>, u64) {
    let weights = db.element_weights();
    let mut weighted = hash::ElementSet::default();
    let mut item_weight = 0i32;
    let mut patterns = 0i32;
    let mut seen_year = false;
    let mut model_year = None;
    let mask_tables = defaults.and_then(|_| default_mask_tables(db));
    let mask_entry = match (defaults, mask_tables) {
        (Some((vehicle_type, at)), Some(tables)) => {
            tables
                .get(&vehicle_type)
                .map(|(all, all_weight, weights, by_element)| {
                    (at, *all, *all_weight, &**weights, &**by_element)
                })
        }
        _ => None,
    };
    let at_limit = mask_entry.map_or(0, |(at, _, _, _, _)| at);
    let by_element = mask_entry.map_or(&[][..], |(_, _, _, _, by_el)| by_el);
    let mut present = 0u64;
    for (i, it) in items.iter().enumerate() {
        let id = it.element_id;
        if i < at_limit {
            if let Some(&bits) = usize::try_from(id).ok().and_then(|idx| by_element.get(idx)) {
                present |= bits;
            }
        }
        let val = it.value.as_ref();
        let val_non_empty = !val.is_empty();
        if val_non_empty && weighted.insert(id) {
            if let Some(&w) = weights.get(id as usize) {
                item_weight += w;
            }
        }
        if val_non_empty
            && it.source_kind == decode::SourceKind::Pattern
            && !simd::eq_bytes_14(val, b"Not Applicable")
        {
            patterns += 1;
        }
        if !seen_year && id == 29 {
            seen_year = true;
            model_year =
                resolve::parse_id(val).map(|y| y + if caller_year == Some(y) { 10000 } else { 0 });
        }
    }
    // Deferred defaults: each applying row has a non-empty value and an element
    // no item shares, so it adds exactly its element's weight.
    let (default_weight, default_mask) = match defaults {
        Some((vehicle_type, at)) => {
            let (mask, w) = match mask_entry {
                Some((_, all, all_weight, weights, _)) => {
                    let mask = all & !present;
                    let w = if mask == 0 {
                        0
                    } else if mask == all {
                        all_weight
                    } else {
                        let mut bits = mask;
                        let mut sum = 0i32;
                        while bits != 0 {
                            let i = bits.trailing_zeros() as usize;
                            bits &= bits - 1;
                            sum += weights[i];
                        }
                        sum
                    };
                    (mask, w)
                }
                None if mask_tables.is_some() => (0, 0),
                None => {
                    let mask = decode::default_mask(db, vehicle_type, &items[..at]);
                    let w = if mask == 0 {
                        0
                    } else {
                        db.default_templates_for(vehicle_type)
                            .iter()
                            .enumerate()
                            .filter(|(i, _)| mask >> i & 1 != 0)
                            .map(|(_, dv)| dv.weight)
                            .sum()
                    };
                    (mask, w)
                }
            };
            (w, mask)
        }
        None => (0, 0),
    };
    (
        item_weight + default_weight,
        patterns,
        model_year,
        default_mask,
    )
}

/// DESC ordering with NULLs last: `Some` always beats `None`.
fn cmp_year_nulls_last(a: Option<i32>, b: Option<i32>) -> std::cmp::Ordering {
    match (a, b) {
        (Some(x), Some(y)) => x.cmp(&y),
        (Some(_), None) => std::cmp::Ordering::Greater,
        (None, Some(_)) => std::cmp::Ordering::Less,
        (None, None) => std::cmp::Ordering::Equal,
    }
}

/// Projected items as `(output rank, item index)` in output order. Each
/// projected element has a fixed rank; when no element repeats, marking ranks
/// in a bitmap and reading it back in order is the sort. Repeated elements
/// (notes) keep insertion order.
fn fill_projection_order(
    order: &mut Vec<(u32, usize)>,
    db: &Db,
    items: &[decode::DecodingItem<'_>],
) {
    order.clear();
    const RANK_WORDS: usize = 4;
    let mut ranked = [0u64; RANK_WORDS];
    let mut item_at = [0u16; RANK_WORDS * 64];
    let ranks = db.output_ranks();
    let rank = |it: &decode::DecodingItem<'_>| {
        usize::try_from(it.element_id)
            .ok()
            .and_then(|id| ranks.get(id).copied())
            .unwrap_or(u16::MAX)
    };
    let placed = items.len() <= usize::from(u16::MAX)
        && items.iter().enumerate().all(|(index, it)| {
            let rank = rank(it);
            if rank == u16::MAX {
                return true;
            }
            let (word, bit) = (usize::from(rank / 64), rank % 64);
            if word >= RANK_WORDS || ranked[word] >> bit & 1 != 0 {
                return false;
            }
            ranked[word] |= 1 << bit;
            item_at[usize::from(rank)] = index as u16;
            true
        });
    if placed {
        for (word, mut bits) in ranked.into_iter().enumerate() {
            while bits != 0 {
                let rank = word * 64 + bits.trailing_zeros() as usize;
                bits &= bits - 1;
                order.push((rank as u32, usize::from(item_at[rank])));
            }
        }
        return;
    }
    order.extend(
        items
            .iter()
            .enumerate()
            .map(|(index, it)| (u32::from(rank(it)), index))
            .filter(|&(rank, _)| rank != u32::from(u16::MAX)),
    );
    // One u64 comparison orders (rank, index) exactly; item counts fit in 32 bits.
    order.sort_unstable_by_key(|&(rank, index)| u64::from(rank) << 32 | index as u64);
}

const MAX_PROJECTION_SCRATCH_ENTRIES: usize = 256;

thread_local! {
    static PROJECTION_ORDER_SCRATCH: std::cell::RefCell<Vec<(u32, usize)>> = const {
        std::cell::RefCell::new(Vec::new())
    };
}

struct ProjectionOrderScratch {
    order: Vec<(u32, usize)>,
}

impl ProjectionOrderScratch {
    /// Take ownership while projecting, so nested decoding can use a fallback
    /// without holding a `RefCell` borrow. Drop returns only bounded capacity.
    fn take() -> Self {
        let order = PROJECTION_ORDER_SCRATCH
            .try_with(|scratch| {
                scratch
                    .try_borrow_mut()
                    .map(|mut scratch| std::mem::take(&mut *scratch))
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        Self { order }
    }
}

impl std::ops::Deref for ProjectionOrderScratch {
    type Target = Vec<(u32, usize)>;

    fn deref(&self) -> &Self::Target {
        &self.order
    }
}

impl std::ops::DerefMut for ProjectionOrderScratch {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.order
    }
}

impl Drop for ProjectionOrderScratch {
    fn drop(&mut self) {
        self.order.clear();
        if self.order.capacity() > MAX_PROJECTION_SCRATCH_ENTRIES {
            self.order = Vec::new();
        }
        let _ = PROJECTION_ORDER_SCRATCH.try_with(|scratch| {
            if let Ok(mut slot) = scratch.try_borrow_mut() {
                if slot.capacity() < self.order.capacity() {
                    *slot = std::mem::take(&mut self.order);
                }
            }
        });
    }
}

/// Project the surviving items into output elements (non-empty Decode, public),
/// ordered by the GroupName CASE rank then element id.
fn project<'a>(
    db: &'a Db,
    mut items: Vec<decode::DecodingItem<'a>>,
    defaults: DefaultRecords,
) -> Elements<'a> {
    let mut elements = Vec::new();
    let owned = project_into(db, &mut items, defaults, &mut elements);
    Elements::from_vec_with_owned(elements, owned)
}

/// Project into `elements`: the items in output order merged with the applied
/// defaults, which are stored by rank and never share an item's element.
/// On the common case (no repeated projected element), iterate the stack
/// rank bitmap directly without touching TLS or building an intermediate `Vec`.
fn project_into<'a>(
    db: &'a Db,
    items: &mut [decode::DecodingItem<'a>],
    defaults: DefaultRecords,
    elements: &mut Vec<DecodedElement<'a>>,
) -> elements::OwnedInline {
    const RANK_WORDS: usize = 4;
    const MAX_INLINE_DUPS: usize = 8;
    let mut ranked = [0u64; RANK_WORDS];
    let mut item_at = [std::mem::MaybeUninit::<u16>::uninit(); RANK_WORDS * 64];
    let mut dups = [(0u16, 0u16); MAX_INLINE_DUPS];
    let mut dup_len = 0usize;
    let ranks = db.output_ranks();
    let meta_by_rank = db.projection_meta_by_rank();
    let max_rank = (RANK_WORDS * 64).min(meta_by_rank.len());
    let mut placed_count = 0usize;
    let placed = items.len() <= usize::from(u16::MAX)
        && items.iter().enumerate().all(|(index, it)| {
            let rank = usize::try_from(it.element_id)
                .ok()
                .and_then(|id| ranks.get(id).copied())
                .unwrap_or(u16::MAX);
            if rank == u16::MAX {
                return true;
            }
            if usize::from(rank) >= max_rank {
                return false;
            }
            let (word, bit) = (usize::from(rank / 64), rank % 64);
            if ranked[word] >> bit & 1 != 0 {
                if dup_len >= MAX_INLINE_DUPS {
                    return false;
                }
                dups[dup_len] = (rank, index as u16);
                dup_len += 1;
                placed_count += 1;
                return true;
            }
            ranked[word] |= 1 << bit;
            // SAFETY: rank < max_rank <= RANK_WORDS * 64.
            unsafe { item_at.get_unchecked_mut(usize::from(rank)) }.write(index as u16);
            placed_count += 1;
            true
        });
    let (keys, records, mask) = match defaults {
        Some((group, mask)) => (&*group.keys, &*group.records, mask),
        None => (&[][..], &[][..], 0),
    };
    if !placed {
        return project_into_slow(db, items, keys, records, mask, elements);
    }
    assert_eq!(keys.len(), records.len());
    let mut next = 0usize;
    let mut remaining_mask = mask;
    let mut owned = if elements.is_empty() {
        elements::OwnedInline::EMPTY
    } else {
        elements::OwnedInline::UNKNOWN
    };
    elements.reserve(placed_count + mask.count_ones() as usize);
    let lookup = db.lookup_resolver();
    let base = elements.len();
    let mut out_idx = base;
    // SAFETY: `reserve` allocated at least `placed_count + mask.count_ones()`
    // spare slots; every `next` index is `< keys.len() == records.len()`; every
    // set bit in `ranked` has `rank < max_rank <= meta_by_rank.len()` and
    // initialized `item_at[rank]` with an index `< items.len()`.
    unsafe {
        let mut out = elements.as_mut_ptr().add(base);
        for (word, mut bits) in ranked.into_iter().enumerate() {
            while bits != 0 {
                let rank = (word * 64 + bits.trailing_zeros() as usize) as u32;
                bits &= bits - 1;
                while remaining_mask != 0 && next < keys.len() && keys.get_unchecked(next).0 < rank
                {
                    let bit = keys.get_unchecked(next).1;
                    if remaining_mask & bit != 0 {
                        remaining_mask &= !bit;
                        out.write(copy_default_record(records.get_unchecked(next)));
                        out = out.add(1);
                        out_idx += 1;
                    }
                    next += 1;
                }
                let index = usize::from(*item_at.get_unchecked(rank as usize).assume_init_ref());
                let it = items.get_unchecked_mut(index);
                let meta = meta_by_rank.get_unchecked(rank as usize);
                let is_owned = write_projected_item(out, &lookup, meta, it);
                if is_owned {
                    owned.record(out_idx);
                }
                out = out.add(1);
                out_idx += 1;
                if dup_len != 0 {
                    for &(dup_rank, dup_idx) in &dups[..dup_len] {
                        if u32::from(dup_rank) == rank {
                            let dit = items.get_unchecked_mut(usize::from(dup_idx));
                            let is_owned = write_projected_item(out, &lookup, meta, dit);
                            if is_owned {
                                owned.record(out_idx);
                            }
                            out = out.add(1);
                            out_idx += 1;
                        }
                    }
                }
            }
        }
        while remaining_mask != 0 && next < keys.len() {
            let bit = keys.get_unchecked(next).1;
            if remaining_mask & bit != 0 {
                remaining_mask &= !bit;
                out.write(copy_default_record(records.get_unchecked(next)));
                out = out.add(1);
            }
            next += 1;
        }
        elements.set_len(out.offset_from(elements.as_ptr()) as usize);
    }
    owned
}

#[cold]
#[inline(never)]
fn project_into_slow<'a>(
    db: &'a Db,
    items: &mut [decode::DecodingItem<'a>],
    keys: &[(u32, u64)],
    records: &[DecodedElement<'static>],
    mask: u64,
    elements: &mut Vec<DecodedElement<'a>>,
) -> elements::OwnedInline {
    let mut order = ProjectionOrderScratch::take();
    fill_projection_order(&mut order, db, items);
    let projection_meta = db.projection_meta_lookup();
    let lookup = db.lookup_resolver();
    let mut next = 0usize;
    let mut written = 0usize;
    let mut remaining_mask = mask;
    let base = elements.len();
    let mut owned = if base == 0 {
        elements::OwnedInline::EMPTY
    } else {
        elements::OwnedInline::UNKNOWN
    };
    // Applied defaults are a subset of the mask's rows.
    elements.reserve(order.len() + mask.count_ones() as usize);
    let spare = elements.spare_capacity_mut();
    for &(rank, index) in order.iter().chain([&(u32::MAX, usize::MAX)]) {
        while remaining_mask != 0 && next < keys.len() && keys[next].0 < rank {
            let bit = keys[next].1;
            if remaining_mask & bit != 0 {
                remaining_mask &= !bit;
                spare[written].write(copy_default_record(&records[next]));
                written += 1;
            }
            next += 1;
        }
        let Some(it) = items.get_mut(index) else {
            break;
        };
        if let Some(meta) = projection_meta(it.element_id) {
            // SAFETY: `spare[written]` is aligned and valid for a `DecodedElement` write.
            let is_owned =
                unsafe { write_projected_item(spare[written].as_mut_ptr(), &lookup, meta, it) };
            if is_owned {
                owned.record(base + written);
            }
            written += 1;
        }
    }
    // SAFETY: the first `written` spare slots were initialized above.
    unsafe { elements.set_len(elements.len() + written) };
    owned
}

#[inline(always)]
pub(crate) fn take_cow_fast<'a>(cow: &mut std::borrow::Cow<'a, str>) -> std::borrow::Cow<'a, str> {
    match *cow {
        std::borrow::Cow::Borrowed(s) => std::borrow::Cow::Borrowed(s),
        std::borrow::Cow::Owned(_) => std::mem::take(cow),
    }
}

#[cold]
#[inline(never)]
fn clone_correction_attr<'a>(value: &std::borrow::Cow<'a, str>) -> std::borrow::Cow<'a, str> {
    value.clone()
}

/// Write an item's output element directly into `out`, resolving `"XXX"` /
/// scrubbing and moving owned text out of the item. Returns `has_owned_text`.
///
/// # Safety
/// `out` must be properly aligned and valid for writing a `DecodedElement<'a>`.
#[inline(always)]
unsafe fn write_projected_item<'a>(
    out: *mut DecodedElement<'a>,
    lookup: &db::LookupResolver<'a>,
    meta: &'a db::ProjectionMeta,
    it: &mut decode::DecodingItem<'a>,
) -> bool {
    let value = resolve::resolve_item_value(lookup, it);
    let mut attribute_id = take_cow_fast(&mut it.attribute_id);
    let source = take_cow_fast(&mut it.source);
    // Owned correction rows defer cloning `value` into `attribute_id` until
    // full projection needs it (see `append_correction`).
    if attribute_id.is_empty()
        && !value.is_empty()
        && it.source_kind == decode::SourceKind::Corrections
    {
        attribute_id = clone_correction_attr(&value);
    }
    let keys = take_cow_fast(&mut it.keys);
    let is_owned = matches!(value, std::borrow::Cow::Owned(_))
        | matches!(attribute_id, std::borrow::Cow::Owned(_))
        | matches!(source, std::borrow::Cow::Owned(_))
        | matches!(keys, std::borrow::Cow::Owned(_));
    // All fallible/allocating work happened above; write fields in place to avoid
    // staging a 224-byte `DecodedElement` on the stack.
    std::ptr::addr_of_mut!((*out).group_name).write(&meta.group_name);
    std::ptr::addr_of_mut!((*out).variable).write(&meta.variable);
    std::ptr::addr_of_mut!((*out).value).write(value);
    std::ptr::addr_of_mut!((*out).element_id).write(it.element_id);
    std::ptr::addr_of_mut!((*out).attribute_id).write(attribute_id);
    std::ptr::addr_of_mut!((*out).code).write(&meta.code);
    std::ptr::addr_of_mut!((*out).data_type).write(&meta.data_type);
    std::ptr::addr_of_mut!((*out).decode).write(&meta.decode);
    std::ptr::addr_of_mut!((*out).source).write(source);
    std::ptr::addr_of_mut!((*out).pattern_id).write(opt_i32(it.pattern_id));
    std::ptr::addr_of_mut!((*out).vin_schema_id).write(opt_i32(it.vin_schema_id));
    std::ptr::addr_of_mut!((*out).keys).write(keys);
    std::ptr::addr_of_mut!((*out).created_on).write(opt_i64(it.created_on));
    std::ptr::addr_of_mut!((*out).wmi_id).write(opt_i32(it.wmi_id));
    std::ptr::addr_of_mut!((*out).to_be_qced).write(it.to_be_qced);
    is_owned
}

fn project_reusing<'a>(
    db: &'a Db,
    items: &mut [decode::DecodingItem<'a>],
    defaults: DefaultRecords,
    elements: &mut Vec<DecodedElement<'a>>,
) -> elements::OwnedInline {
    debug_assert!(elements.is_empty());
    project_into(db, items, defaults, elements)
}

fn error_codes_csv(codes: errors::ErrorCodes) -> String {
    let mut csv = String::new();
    for (index, code) in codes.iter().enumerate() {
        if index > 0 {
            csv.push(',');
        }
        let _ = write!(csv, "{code}");
    }
    csv
}

/// Build the element-191 error text: error-code names joined by `; `.
fn error_messages(db: &Db, err: &errors::ErrorState) -> String {
    // Loop-invariant: with no tag the old per-iteration `break` left the buffer
    // empty on the first pass, so bail here for the same "".
    let Some(t) = tables::element_lookup_tag(143) else {
        return String::new();
    };
    // Push straight into one buffer (`; ` separators) instead of a Vec<String> +
    // per-name owned copies + join — same bytes, far fewer allocations.
    let mut out = String::new();
    let mut first = true;
    for code in err.codes.iter() {
        let Some(name) = db.lookup(t, code) else {
            continue;
        };
        // `; ` before every emitted part but the first — exactly `parts.join("; ")`
        // even when a part trims to empty (so it never collapses a separator).
        if !first {
            out.push_str("; ");
        }
        first = false;
        out.push_str(name.trim());
        if err.is_off_road && code == 1 {
            out.push_str(
                " NOTE: Disregard if this is an off-road vehicle PIN, as check digit calculation may not be accurate.",
            );
        }
        if err.is_vin_exception && code == 0 {
            out.push_str(
                " NOTE: Check Digit Exception - The check digit was given an exception based on data from the OEM indicating an error on production.",
            );
        }
    }
    // `left(errorMessages, 500)` counts CHARACTERS, not bytes; multi-byte chars
    // (e.g. the en-dash in the code-10 message) must not be split mid-codepoint.
    if let Some((byte, _)) = out.char_indices().nth(500) {
        out.truncate(byte);
    }
    out
}

#[inline(always)]
fn correction_key(err: &errors::ErrorState) -> usize {
    let mask = err.codes.bits() as usize;
    let off_road = usize::from(err.is_off_road && mask & (1 << 1) != 0);
    let vin_exception = usize::from(err.is_vin_exception && mask & 1 != 0);
    mask | off_road << 16 | vin_exception << 17
}

fn correction_text<'a>(
    db: &'a Db,
    err: &errors::ErrorState,
) -> (std::borrow::Cow<'a, str>, std::borrow::Cow<'a, str>) {
    use std::borrow::Cow;

    let key = correction_key(err);
    let cached = db.correction_text(key, || crate::db::CorrectionText {
        codes: error_codes_csv(err.codes).into_boxed_str(),
        messages: error_messages(db, err).into_boxed_str(),
    });
    (
        Cow::Borrowed(cached.codes.as_ref()),
        Cow::Borrowed(cached.messages.as_ref()),
    )
}

fn append_corrections<'a>(
    db: &'a Db,
    items: &mut Vec<decode::DecodingItem<'a>>,
    err: &mut errors::ErrorState,
    descriptor: &str,
) {
    let (codes_csv, error_text) = correction_text(db, err);
    let error_bytes = std::mem::take(&mut err.error_bytes);
    let additional_info = std::mem::take(&mut err.additional_info);
    let error_bytes = if error_bytes.is_empty() {
        std::borrow::Cow::Borrowed("")
    } else {
        std::borrow::Cow::Owned(error_bytes)
    };
    let corr_vin = if err.corrected_vin.is_empty() {
        std::borrow::Cow::Borrowed("")
    } else {
        std::borrow::Cow::Owned(err.corrected_vin.clone())
    };
    let desc_val = if descriptor.is_empty() {
        std::borrow::Cow::Borrowed("")
    } else {
        std::borrow::Cow::Owned(descriptor.to_owned())
    };
    let base_len = items.len();
    items.reserve(6);
    let spare = items.spare_capacity_mut();
    spare[0].write(make_correction_item(142, corr_vin));
    spare[1].write(make_correction_item(143, codes_csv));
    spare[2].write(make_correction_item(144, error_bytes));
    spare[3].write(make_correction_item(156, additional_info));
    spare[4].write(make_correction_item(191, error_text));
    spare[5].write(decode::DecodingItem {
        created_on: tables::NULL_I64,
        pattern_id: tables::NULL_I32,
        keys: std::borrow::Cow::Borrowed(""),
        vin_schema_id: tables::NULL_I32,
        wmi_id: tables::NULL_I32,
        element_id: 196,
        attribute_id: std::borrow::Cow::Borrowed(""),
        value: desc_val,
        source: std::borrow::Cow::Borrowed("Corrections"),
        priority: 999,
        to_be_qced: false,
        source_kind: decode::SourceKind::Corrections,
        used_mask: 0,
    });
    // SAFETY: `items.reserve(6)` guarantees `spare.len() >= 6`, and slots
    // `0..6` were all initialized above with no intervening panics.
    unsafe { items.set_len(base_len + 6) };
}

#[inline]
fn make_correction_item<'a>(
    element_id: i32,
    value: std::borrow::Cow<'a, str>,
) -> decode::DecodingItem<'a> {
    // Defer cloning owned correction text into `attribute_id` until full
    // projection (`projected_item`); flat/arrow/json-flat/discard paths never
    // read `attribute_id` on correction rows unless `value == "XXX"`.
    let attribute_id = match &value {
        std::borrow::Cow::Borrowed(s) => std::borrow::Cow::Borrowed(*s),
        std::borrow::Cow::Owned(s) if simd::eq_bytes_3(s, b"XXX") => {
            std::borrow::Cow::Borrowed("XXX")
        }
        std::borrow::Cow::Owned(_) => std::borrow::Cow::Borrowed(""),
    };
    decode::DecodingItem {
        created_on: tables::NULL_I64,
        pattern_id: tables::NULL_I32,
        keys: std::borrow::Cow::Borrowed(""),
        vin_schema_id: tables::NULL_I32,
        wmi_id: tables::NULL_I32,
        element_id,
        attribute_id,
        value,
        source: std::borrow::Cow::Borrowed("Corrections"),
        priority: 999,
        to_be_qced: false,
        source_kind: decode::SourceKind::Corrections,
        used_mask: 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> &'static Db {
        // Raw accessor: these tests check `is_loaded()` and skip on the
        // placeholder instead of hitting `embedded()`'s refusal.
        Db::embedded_raw()
    }

    #[test]
    fn value_cleanup_preserves_text_and_ownership_across_vector_boundaries() {
        use std::borrow::Cow;
        for offset in 0..65 {
            for marker in ["", "\t", "\r", "\n", "\0", "é", "日本語", "\t\r\n"] {
                let text = format!("{}{marker}value", "a".repeat(offset));
                let expected = text.replace(['\t', '\r', '\n'], " ");
                for value in [Cow::Borrowed(text.as_str()), Cow::Owned(text.clone())] {
                    assert_eq!(scrub_value(value), expected);
                }
                if text == expected {
                    assert!(matches!(
                        scrub_value(Cow::Borrowed(&text)),
                        Cow::Borrowed(_)
                    ));
                }
            }
        }
    }

    #[test]
    fn sanitize_ascii_is_the_old_fast_path() {
        // Byte-identical to the original `input.trim().to_ascii_uppercase()`.
        assert_eq!(sanitize("  1hgcm82633a004352 "), "1HGCM82633A004352");
        assert_eq!(sanitize(""), "");
    }

    #[test]
    fn sanitize_maps_non_ascii_to_invalid_ascii() {
        // Every non-ASCII char collapses to a single `&` at its char position, so
        // downstream byte indexing sees one byte per input char.
        assert_eq!(sanitize("AAé"), "AA&");
        assert_eq!(sanitize("1HGCM8263Ł3A00435"), "1HGCM8263&3A00435");
        assert_eq!(sanitize("1HGCM82633A0043é2"), "1HGCM82633A0043&2");
        // A non-ASCII whitespace char maps to `&` (kept), not trimmed away — so it
        // matches decoding the `&`-substituted string exactly.
        assert_eq!(sanitize("\u{00a0}AB\u{00a0}"), "&AB&");
    }

    #[test]
    fn sanitized_descriptor_matches_public_descriptor() {
        for input in [
            "1HGCM82633A004352",
            "1F9TC25FTAB123456",
            "short",
            "",
            "  1hgcm82633a004352  ",
            "1HGCM82633A0043é2",
            "1HGCM82633A004352EXTRA",
        ] {
            let vin = sanitize(input);
            assert_eq!(sanitized_descriptor(&vin), vin_descriptor(&vin));
        }
    }

    #[test]
    fn multibyte_input_decodes_like_its_ampersand_twin() {
        // The three field repros that raised PanicException through the wheel.
        let d = db();
        if !d.is_loaded() {
            eprintln!("skipping: artifact not built");
            return;
        }
        for (bad, twin) in [
            ("AAé", "AA&"),
            ("1HGCM8263Ł3A00435", "1HGCM8263&3A00435"),
            ("1HGCM82633A0043é2", "1HGCM82633A0043&2"),
        ] {
            let a = decode_with(d, bad, 1_750_000_000_000_000, 2026);
            let b = decode_with(d, twin, 1_750_000_000_000_000, 2026);
            assert_eq!(a, b, "{bad} must decode like {twin}");
        }
    }

    #[test]
    fn canonical_honda_decodes() {
        let d = db();
        if !d.is_loaded() {
            eprintln!("skipping: artifact not built");
            return;
        }
        let r = decode_with(d, "1HGCM82633A004352", 1_750_000_000_000_000, 2026);
        let get = |eid: i32| r.elements.iter().find(|e| e.element_id == eid);
        assert_eq!(get(26).map(|e| e.value.as_ref()), Some("HONDA"));
        assert_eq!(get(28).map(|e| e.value.as_ref()), Some("Accord"));
        assert_eq!(r.model_year, Some(2003));
        assert_eq!(get(18).map(|e| e.value.as_ref()), Some("J30A4"));
        assert_eq!(get(39).map(|e| e.value.as_ref()), Some("PASSENGER CAR"));
        assert_eq!(r.error_codes, vec![0]);
    }

    #[test]
    fn long_all_invalid_input_stamps_without_quadratic_blowup() {
        let d = db();
        if !d.is_loaded() {
            eprintln!("skipping: artifact not built");
            return;
        }
        // 200 chars invalid at every VIN position (`#` fails every char class —
        // unlike `*`, which vPIC treats as a wildcard). The WMI (`###`) is
        // unregistered, so the corrected VIN starts empty and the C5 scan stamps
        // `!` across the whole input — the path that used to rebuild the Vec once
        // per char (O(n^2)). It must complete and yield exactly one `!` per position.
        let input = "#".repeat(200);
        let r = decode_with(d, &input, 1_750_000_000_000_000, 2026);
        assert_eq!(r.corrected_vin, "!".repeat(200));
        assert!(r.error_codes.contains(&400)); // 400 = invalid character(s)
    }

    #[test]
    fn decode_json_is_valid_and_matches() {
        if !db().is_loaded() {
            eprintln!("skipping: artifact not built");
            return;
        }
        let json = decode_json("1HGCM82633A004352", None);
        // Round-trips as valid JSON with the same shape/values as the struct.
        let v: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        assert_eq!(v["wmi"], "1HG");
        assert_eq!(v["model_year"], 2003);
        assert_eq!(v["check_digit_valid"], true);
        assert_eq!(v["error_codes"], serde_json::json!([0]));
        let make = v["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|e| e["element_id"] == 26)
            .expect("make element");
        assert_eq!(make["value"], "HONDA");
        assert_eq!(make["source"], "pattern - model");
    }

    #[test]
    fn full_result_cows_preserve_json_and_borrow_common_archive_text() {
        use std::borrow::Cow;

        if !db().is_loaded() {
            return;
        }
        let vin = "1HGCM82633A004352";
        let now = 1_750_000_000_000_000;
        let result = decode_at(vin, None, now);
        let struct_json = serde_json::to_value(&result).expect("serialize full result");
        let direct_json: serde_json::Value =
            serde_json::from_str(&decode_json_at(vin, None, now)).expect("direct full JSON");
        assert_eq!(struct_json, direct_json);

        assert!(result
            .elements
            .iter()
            .any(|element| matches!(element.value, Cow::Borrowed(_))));
        assert!(result
            .elements
            .iter()
            .any(|element| matches!(element.attribute_id, Cow::Borrowed(_))));
        assert!(result
            .elements
            .iter()
            .any(|element| matches!(element.keys, Cow::Borrowed(_))));

        let error_code = result
            .elements
            .iter()
            .find(|element| element.element_id == 143)
            .expect("Error Code correction");
        assert!(matches!(error_code.value, Cow::Borrowed("0")));
        assert_eq!(error_code.value, "0");
        let error_text = result
            .elements
            .iter()
            .find(|element| element.element_id == 191)
            .expect("Error Text correction");
        assert!(matches!(error_text.value, Cow::Borrowed(_)));

        let multiple = decode_at("1FMAA50A91A111111", None, now);
        let multiple_codes = multiple
            .elements
            .iter()
            .find(|element| element.element_id == 143)
            .expect("multi-code correction");
        assert_eq!(multiple_codes.value, "0,14");
        assert!(matches!(multiple_codes.value, Cow::Borrowed(_)));

        let default_year = result
            .elements
            .iter()
            .find(|element| element.element_id == 29)
            .expect("default model-year element");
        assert_eq!(default_year.keys, decode::DEFAULT_MODEL_YEAR_SOURCE);
        assert!(matches!(default_year.keys, Cow::Borrowed(_)));

        let caller_year = decode_at(vin, Some(2013), now);
        let caller_year = caller_year
            .elements
            .iter()
            .find(|element| element.element_id == 29)
            .expect("caller model-year element");
        assert_eq!(caller_year.keys, "2013");
        assert!(matches!(caller_year.keys, Cow::Owned(_)));
    }

    #[test]
    fn borrowed_error_message_fast_path_matches_owned_reference_edges() {
        fn reference(db: &Db, err: &errors::ErrorState) -> String {
            let Some(tag) = tables::element_lookup_tag(143) else {
                return String::new();
            };
            let mut parts = Vec::new();
            for code in err.codes.iter() {
                let Some(name) = db.lookup(tag, code) else {
                    continue;
                };
                let mut part = name.trim().to_string();
                if err.is_off_road && code == 1 {
                    part.push_str(
                        " NOTE: Disregard if this is an off-road vehicle PIN, as check digit calculation may not be accurate.",
                    );
                }
                if err.is_vin_exception && code == 0 {
                    part.push_str(
                        " NOTE: Check Digit Exception - The check digit was given an exception based on data from the OEM indicating an error on production.",
                    );
                }
                parts.push(part);
            }
            errors::trunc500(&parts.join("; "))
        }

        if !db().is_loaded() {
            return;
        }
        for (codes, off_road, vin_exception) in [
            (&[0][..], false, false),
            (&[0, 14][..], false, false),
            (&[1][..], true, false),
            (&[0][..], false, true),
            (&[10][..], false, false),
            (
                &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 400][..],
                false,
                false,
            ),
        ] {
            let err = errors::ErrorState {
                codes: errors::ErrorCodes::from_codes(codes),
                corrected_vin: String::new(),
                error_bytes: String::new(),
                additional_info: std::borrow::Cow::Borrowed(""),
                is_off_road: off_road,
                is_vin_exception: vin_exception,
                check_digit_valid: false,
            };
            let expected = reference(db(), &err);
            assert_eq!(error_messages(db(), &err), expected);
            assert_eq!(correction_text(db(), &err).1, expected);
        }
        assert_eq!(
            error_codes_csv(errors::ErrorCodes::from_codes(&[0, 14])),
            "0,14"
        );
    }

    #[test]
    fn correction_cache_borrows_canonical_keys_and_owns_fallbacks() {
        use std::borrow::Cow;

        if !db().is_loaded() {
            return;
        }
        let state = |codes: &[i32], off_road, vin_exception| errors::ErrorState {
            codes: errors::ErrorCodes::from_codes(codes),
            corrected_vin: String::new(),
            error_bytes: String::new(),
            additional_info: std::borrow::Cow::Borrowed(""),
            is_off_road: off_road,
            is_vin_exception: vin_exception,
            check_digit_valid: false,
        };

        let canonical = state(&[0, 14], false, false);
        let (codes_a, messages_a) = correction_text(db(), &canonical);
        let (codes_b, messages_b) = correction_text(db(), &canonical);
        assert!(matches!(codes_a, Cow::Borrowed(_)));
        assert!(matches!(messages_a, Cow::Borrowed(_)));
        assert!(std::ptr::eq(codes_a.as_ptr(), codes_b.as_ptr()));
        assert!(std::ptr::eq(messages_a.as_ptr(), messages_b.as_ptr()));

        // Flags that cannot affect these codes normalize to the same cache key.
        let irrelevant_flags = state(&[14], true, true);
        let plain = state(&[14], false, false);
        let (flagged_codes, flagged_messages) = correction_text(db(), &irrelevant_flags);
        let (plain_codes, plain_messages) = correction_text(db(), &plain);
        assert!(std::ptr::eq(flagged_codes.as_ptr(), plain_codes.as_ptr()));
        assert!(std::ptr::eq(
            flagged_messages.as_ptr(),
            plain_messages.as_ptr()
        ));

        for (code, flag_state) in [(1, (true, false)), (0, (false, true))] {
            let without_note = state(&[code], false, false);
            let with_note = state(&[code], flag_state.0, flag_state.1);
            let (_, plain_message) = correction_text(db(), &without_note);
            let (_, noted_message) = correction_text(db(), &with_note);
            assert_ne!(plain_message, noted_message);
            assert!(!std::ptr::eq(
                plain_message.as_ptr(),
                noted_message.as_ptr()
            ));
        }
    }

    #[test]
    fn full_result_borrows_are_anchored_to_an_external_db() {
        if crate::Db::try_embedded().is_none() {
            eprintln!("skip: artifact not built");
            return;
        }
        use std::borrow::Cow;

        fn decode_from<'db>(db: &'db Db) -> DecodeResult<'db> {
            db.decode_at("1HGCM82633A004352", None, 1_750_000_000_000_000)
        }

        let bytes = std::fs::read(env!("ULTRAVIN_ARTIFACT")).expect("read built artifact");
        let external = Db::from_bytes(&bytes).expect("load external database");
        let result = decode_from(&external);
        let second = decode_from(&external);
        assert!(result
            .elements
            .iter()
            .any(|element| matches!(element.value, Cow::Borrowed(_))));
        for (left, right) in result.elements.iter().zip(&second.elements) {
            assert_eq!(left, right);
            assert!(std::ptr::eq(left.variable, right.variable));
            assert!(std::ptr::eq(left.decode, right.decode));
        }
        assert_eq!(result.vin, "1HGCM82633A004352");
    }

    #[test]
    fn projection_order_scratch_reuses_normal_capacity_and_drops_outliers() {
        PROJECTION_ORDER_SCRATCH.with(|scratch| scratch.borrow_mut().clear());
        {
            let mut scratch = ProjectionOrderScratch::take();
            scratch.reserve_exact(64);
        }
        let mut reused = ProjectionOrderScratch::take();
        assert!(reused.capacity() >= 64);
        reused.reserve_exact(MAX_PROJECTION_SCRATCH_ENTRIES + 1);
        drop(reused);
        let bounded = ProjectionOrderScratch::take();
        assert!(bounded.capacity() <= MAX_PROJECTION_SCRATCH_ENTRIES);
    }

    #[test]
    fn projection_order_scratch_has_a_reentrant_fallback() {
        PROJECTION_ORDER_SCRATCH.with(|scratch| {
            let _borrowed = scratch.borrow_mut();
            let fallback = ProjectionOrderScratch::take();
            assert_eq!(fallback.capacity(), 0);
        });
    }

    #[test]
    fn raw_into_flat_matches_flatten_full_across_diverse_vins() {
        let Some(db) = Db::try_embedded() else {
            eprintln!("skip: artifact not built");
            return;
        };
        let now = 1_767_139_200_000_000;
        let cy = current_year_at(now);
        for vin in [
            "1HGCM82633A004352",
            "SAL00000000000000",
            "ZZZCM82633A004352",
            "5UXWX7C5XBA123456",
            "1FTFW1ET5DFC10312",
            "JH4KA8260MC000000",
            "SCFAAAAA7BA111111",
            "1HGCM82633A00435é",
            "",
        ]
        .into_iter()
        .chain(db.cover().iter().map(String::as_str))
        {
            for year in [None, Some(2003), Some(2028)] {
                let mut ws = DecodeWorkspace::default();
                let got = decode_items_with_workspace(db, vin, now, cy, year, &mut ws)
                    .into_flat_with_workspace(&mut ws);
                let want = db.flatten(&decode_full(db, vin, now, cy, year));
                assert_eq!(got, want, "vin={vin:?} year={year:?}");
            }
        }
    }

    #[test]
    fn inline_duplicate_ranks_match_slow_projection_and_flat_encoders() {
        let Some(db) = Db::try_embedded() else { return };
        let make_item = |element_id: i32, val: &'static str| decode::DecodingItem {
            created_on: tables::NULL_I64,
            pattern_id: tables::NULL_I32,
            keys: std::borrow::Cow::Borrowed(""),
            vin_schema_id: tables::NULL_I32,
            wmi_id: tables::NULL_I32,
            element_id,
            attribute_id: std::borrow::Cow::Borrowed("0"),
            value: std::borrow::Cow::Borrowed(val),
            source: std::borrow::Cow::Borrowed("Pattern"),
            priority: 0,
            to_be_qced: false,
            source_kind: decode::SourceKind::Pattern,
            used_mask: decode::USED_MASK_UNKNOWN,
        };
        for dup_count in [0usize, 1, 8, 9] {
            let mut items = vec![make_item(26, "HONDA"), make_item(29, "2020")];
            // Exempt element 114 (note) repeated `dup_count` extra times, plus
            // non-exempt element 26 repeated once (first value must win).
            items.push(make_item(114, "n0"));
            for i in 1..=dup_count {
                items.push(make_item(114, Box::leak(format!("n{i}").into_boxed_str())));
            }
            if dup_count > 0 {
                items.push(make_item(26, "OTHER_MAKE"));
            }
            let mut fast = Vec::new();
            let mut slow = Vec::new();
            let mut items_fast = items.clone();
            let mut items_slow = items.clone();
            let owned_fast = project_into(db, &mut items_fast, None, &mut fast);
            let owned_slow = project_into_slow(db, &mut items_slow, &[], &[], 0, &mut slow);
            assert_eq!(
                fast, slow,
                "project_into mismatch for dup_count={dup_count}"
            );
            assert_eq!(
                owned_fast, owned_slow,
                "project_into owned mismatch for dup_count={dup_count}"
            );

            let raw = RawResult {
                db,
                vin: "1HGCM82633A004352".into(),
                wmi: "1HG".into(),
                descriptor: "1HGCM8263A".into(),
                model_year: Some(2020),
                error_codes: errors::ErrorCodes::from_codes(&[0]),
                check_digit_valid: true,
                corrected_vin: String::new(),
                items: items.clone(),
                defaults: None,
            };
            let mut ws = DecodeWorkspace::default();
            let flat_fast = raw.into_flat_with_workspace(&mut ws);
            let full_ref = DecodeResult {
                vin: "1HGCM82633A004352".into(),
                wmi: "1HG".into(),
                descriptor: "1HGCM8263A".into(),
                model_year: Some(2020),
                error_codes: vec![0],
                check_digit_valid: true,
                corrected_vin: String::new(),
                elements: slow.into(),
            };
            assert_eq!(
                flat_fast,
                db.flatten(&full_ref),
                "into_flat mismatch for dup_count={dup_count}"
            );

            let raw_json = RawResult {
                db,
                vin: "1HGCM82633A004352".into(),
                wmi: "1HG".into(),
                descriptor: "1HGCM8263A".into(),
                model_year: Some(2020),
                error_codes: errors::ErrorCodes::from_codes(&[0]),
                check_digit_valid: true,
                corrected_vin: String::new(),
                items,
                defaults: None,
            };
            let mut fast_json = Vec::new();
            let mut ref_json = Vec::new();
            json::encode_raw_flat_into(db, raw_json, &mut fast_json, &mut ws);
            json::encode_flat_into(db, &full_ref, &mut ref_json);
            assert_eq!(
                fast_json, ref_json,
                "encode_raw_flat_into mismatch for dup_count={dup_count}"
            );
        }
    }

    #[test]
    fn decode_flat_matches_flattening_a_full_decode() {
        let d = db();
        if !d.is_loaded() {
            eprintln!("skipping: artifact not built");
            return;
        }
        let vin = "1HGCM82633A004352";
        assert_eq!(decode_flat(vin, None), FlatResult::from(decode(vin, None)));
        // The caller year reaches the decode through the flat door too.
        assert_eq!(decode_flat(vin, Some(2013)).model_year, Some(2013));
    }

    #[test]
    fn default_records_match_projected_default_items_across_the_builtin_cover() {
        let Some(db) = Db::try_embedded() else { return };
        assert!(db.defaults_independent());
        for vin in db.cover() {
            for year in [None, Some(2003), Some(2028)] {
                let decode = || decode_items(db, &vin, 1_788_739_200_000_000, 2026, year);
                let mut materialized = decode();
                materialized.materialize_defaults();
                assert_eq!(decode().full(), materialized.full(), "{vin}, {year:?}");
            }
        }
    }

    #[test]
    fn pruning_preserves_best_pass_selection_across_the_builtin_cover() {
        let Some(db) = Db::try_embedded() else { return };
        for vin in db.cover() {
            for year in [None, Some(1980), Some(2003), Some(2028)] {
                let run = |prune| {
                    decode_items_with_pruning(db, &vin, 1_788_739_200_000_000, 2026, year, prune)
                        .full()
                };
                assert_eq!(run(true), run(false), "{vin}, {year:?}");
            }
        }
    }

    #[test]
    fn per_vin_context_preserves_lookup_and_year_semantics() {
        let Some(db) = Db::try_embedded() else { return };
        let cases = [
            // Normal WMI, low-volume six-character WMI, ambiguous model year,
            // unknown WMI, and Unicode sanitization/error input.
            ("1HGCM82633A004352", 2026),
            ("1F9TC25FTAB123456", 2026),
            ("ZZZCM82633A004352", 2050),
            ("1HGCM8263Ł3A00435", 2026),
        ];
        for (input, current_year) in cases {
            let vin = sanitize(input);
            let var_wmi = sanitized_wmi_into(&vin, String::new());
            for now in [i64::MIN, 1_788_739_200_000_000, i64::MAX] {
                let context = VinPassContext::new(db, &vin, &var_wmi, now);
                assert_eq!(
                    context.any_wmi.map(|w| w as *const _),
                    db.wmi_any(&var_wmi).map(|w| w as *const _),
                    "any-WMI row changed for {input:?}"
                );
                assert_eq!(
                    context.public_wmi.map(|w| w as *const _),
                    db.wmi_by_str(&var_wmi, now).map(|w| w as *const _),
                    "publication gate changed for {input:?} at {now}"
                );
                assert_eq!(
                    year::resolve_years_with_wmi(&vin, db, context.any_wmi, current_year),
                    year::resolve_years(&vin, &var_wmi, db, current_year),
                    "year plan changed for {input:?}"
                );
            }
            let now = 1_788_739_200_000_000;
            let context = VinPassContext::new(db, &vin, &var_wmi, now);
            let plan = year::resolve_years(&vin, &var_wmi, db, current_year);
            let var_keys = decode::build_var_keys_stack(&vin);
            for model_year in [None, plan.rmy, plan.omy] {
                let core = decode::decode_core_into(
                    db,
                    context.public_wmi,
                    var_keys.as_str(),
                    model_year,
                    decode::DEFAULT_MODEL_YEAR_SOURCE,
                    &mut decode::PatternScan::default(),
                    Vec::new(),
                );
                for error12 in [false, true] {
                    assert_eq!(
                        errors::compute_errors_with_context(
                            db,
                            &vin,
                            &var_wmi,
                            context.wmi_row_idx,
                            &core,
                            model_year,
                            errors::pack_error_flags(
                                error12,
                                plan.conclusive,
                                context.is_car_mpv_lt,
                                context.is_vin_exception,
                            ),
                        ),
                        errors::compute_errors(
                            db,
                            &vin,
                            &var_wmi,
                            &core,
                            model_year,
                            error12,
                            plan.conclusive,
                        ),
                        "validation state changed for {input:?}, {model_year:?}, error12={error12}"
                    );
                }
            }
            // Caller years never enter the context and therefore cannot alter
            // any invariant reused by pass 2/3/4.
            for caller_year in [None, Some(1979), Some(1995), Some(2028)] {
                let result =
                    decode_full(db, input, 1_788_739_200_000_000, current_year, caller_year);
                assert_eq!(result.vin, vin, "caller year {caller_year:?}");
                assert_eq!(result.wmi, var_wmi, "caller year {caller_year:?}");
            }
        }
    }

    #[test]
    fn a_patternless_pass_can_be_pruned_only_below_a_strict_score_floor() {
        let Some(db) = Db::try_embedded() else { return };
        for code in (0..=14).chain([400]) {
            assert!(
                tables::errorcode_weight(code) <= 0,
                "pruning relies on non-positive error weights"
            );
        }
        let mut workspace = DecodeWorkspace::default();
        let context = VinPassContext::new(db, "", "", 1_788_739_200_000_000);
        let element_weights = db.element_weights();
        let mask_tables = default_mask_tables(db);
        let corrections_unweighted = db.correction_elements_unweighted();
        let mut run = |floor| {
            let mut passes = Vec::new();
            run_pass_into(
                db,
                "",
                "",
                "",
                "",
                3,
                None,
                "***X*|Y",
                true,
                false,
                floor,
                None,
                None,
                false,
                element_weights,
                mask_tables,
                corrections_unweighted,
                &context,
                &mut workspace,
                &mut passes,
            )
        };
        assert!(run(i32::MIN));
        let ceiling = tables::errorcode_weight(7).max(tables::errorcode_weight(8));
        assert!(
            run(ceiling),
            "ties still require the remaining score components"
        );
        assert!(!run(ceiling + 1));
    }

    #[test]
    fn adjacent_flat_groups_preserve_first_values_and_repeated_notes() {
        let note = tables::EXEMPT_ELEMENTS[0];
        let rows = vec![
            ("Note", note, "".to_string()),
            ("Note", note, "later note".to_string()),
            ("Make", 26, "".to_string()),
            ("Make", 26, "later make".to_string()),
            ("Model", 28, "example".to_string()),
        ];
        assert_eq!(
            flatten_unique_variables(rows.clone().into_iter()),
            flatten_values(rows.into_iter())
        );
        assert!(flatten_unique_variables(std::iter::empty::<(&str, i32, String)>()).is_empty());
    }

    #[test]
    fn flatten_matches_the_general_conversion() {
        let Some(db) = Db::try_embedded() else { return };
        for vin in [
            "",
            "nope",
            "1HGCM82633A004352",
            "1FTFW1ET5DFC10312",
            "ZZZCM82633A004352",
            "1HGCM8263Ł3A00435",
            "1HGCM826?3A004352",
        ] {
            for year in [
                None,
                Some(1979),
                Some(1980),
                Some(2013),
                Some(2028),
                Some(2029),
            ] {
                let full = decode_full(db, vin, 1_788_739_200_000_000, 2026, year);
                let actual = db.flatten(&full);
                let expected = FlatResult::from(full);
                assert_eq!(actual, expected, "{vin:?}, {year:?}");
                assert_eq!(
                    serde_json::to_string(&actual).unwrap(),
                    serde_json::to_string(&expected).unwrap()
                );
            }
        }
    }

    #[test]
    fn flat_collapses_elements_and_keeps_notes_as_lists() {
        let d = db();
        if !d.is_loaded() {
            eprintln!("skipping: artifact not built");
            return;
        }
        let full = decode_with(d, "1HGCM82633A004352", 1_750_000_000_000_000, 2026);
        let notes: Vec<&str> = multi_valued_variables(d);
        let flat = FlatResult::from(full.clone());

        assert_eq!(flat.vin, full.vin);
        assert_eq!(flat.model_year, full.model_year);
        // Every element's variable is present exactly once, in element order.
        let mut expected: Vec<&str> = Vec::new();
        for e in &full.elements {
            if !expected.contains(&e.variable) {
                expected.push(e.variable);
            }
        }
        let got: Vec<&str> = flat.attributes.iter().map(|(k, _)| *k).collect();
        assert_eq!(got, expected);
        // The exempt note elements are lists even at length one; nothing else is.
        for (name, value) in &flat.attributes {
            match value {
                FlatValue::Many(_) => assert!(notes.contains(name), "{name} should not be a list"),
                FlatValue::One(_) => assert!(!notes.contains(name), "{name} should be a list"),
            }
        }
        let make = flat.attributes.iter().find(|(k, _)| *k == "Make");
        assert_eq!(make.map(|(_, v)| v), Some(&FlatValue::One("HONDA".into())));
    }

    #[test]
    fn flat_json_is_an_object_keyed_by_variable() {
        if !db().is_loaded() {
            return;
        }
        let v: serde_json::Value =
            serde_json::from_str(&decode_json_flat("1HGCM82633A004352", None)).expect("valid JSON");
        assert_eq!(v["model_year"], 2003);
        assert_eq!(v["attributes"]["Make"], "HONDA");
        assert_eq!(v["attributes"]["Model"], "Accord");
        assert!(v["attributes"].get("elements").is_none());
    }

    #[test]
    fn decode_batch_json_is_an_array() {
        if !db().is_loaded() {
            return;
        }
        let json = decode_batch_json(
            &[
                "1HGCM82633A004352".to_string(),
                "SAL00000000000000".to_string(),
            ],
            None,
        );
        let v: serde_json::Value = serde_json::from_str(&json).expect("valid JSON");
        let arr = v.as_array().expect("array");
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["wmi"], "1HG");
    }

    #[test]
    fn batch_reordering_and_json_framing_preserve_input_order() {
        if !db().is_loaded() {
            return;
        }
        let vins = ["1HGCM82633A004352", "1FTFW1ET5DFC10312"];
        let inputs: Vec<String> = (0..2_051).map(|i| vins[i % vins.len()].into()).collect();
        let years: Vec<Option<i32>> = (0..inputs.len())
            .map(|i| (i % 3 == 0).then_some(1995))
            .collect();
        let now = 1_750_000_000_000_000;
        let expected: Vec<_> = inputs
            .iter()
            .zip(&years)
            .map(|(vin, year)| decode_json_flat_at(vin, *year, now))
            .collect();

        assert_eq!(
            decode_batch_json_flat_at(&inputs, Some(&years), now),
            format!("[{}]", expected.join(","))
        );
        let batch = decode_batch_flat_at(&inputs, Some(&years), now);
        assert_eq!(batch.len(), inputs.len());
        assert!(batch
            .iter()
            .zip(&inputs)
            .all(|(result, vin)| &result.vin == vin));
    }

    #[test]
    fn batch_calls_agree_across_the_direct_path_threshold() {
        if !db().is_loaded() {
            return;
        }
        let samples = [
            "1HGCM82633A004352",
            "1HGCM82633A004353",
            "INVALID",
            "5YJ3E1EA7KF317000",
        ];
        let rows = STREAM_MIN_ROWS + 1;
        let inputs: Vec<String> = (0..rows).map(|i| samples[i % 4].into()).collect();
        let years: Vec<Option<i32>> = (0..rows).map(|i| (i % 3 != 0).then_some(2003)).collect();
        let now = 1_750_000_000_000_000;
        let expected: Vec<_> = (0..rows)
            .map(|i| decode_at(&inputs[i], years[i], now))
            .collect();
        let json: Vec<_> = expected
            .iter()
            .map(|r| serde_json::to_string(r).expect("JSON"))
            .collect();
        for n in [STREAM_MIN_ROWS - 1, STREAM_MIN_ROWS, rows] {
            let (inputs, years) = (&inputs[..n], Some(&years[..n]));
            assert_eq!(
                decode_batch_at(inputs, years, now),
                expected[..n],
                "{n} rows"
            );
            assert_eq!(
                decode_batch_json_at(inputs, years, now),
                format!("[{}]", json[..n].join(",")),
                "{n} rows"
            );
        }
    }

    #[test]
    fn flat_batch_calls_agree_across_their_direct_path_threshold() {
        if !db().is_loaded() {
            return;
        }
        let samples = [
            "1HGCM82633A004352",
            "1HGCM82633A004353",
            "INVALID",
            "5YJ3E1EA7KF317000",
        ];
        let rows = FLAT_STREAM_MIN_ROWS;
        let inputs: Vec<String> = (0..rows).map(|i| samples[i % 4].into()).collect();
        let years: Vec<Option<i32>> = (0..rows).map(|i| (i % 3 != 0).then_some(2003)).collect();
        let now = 1_750_000_000_000_000;
        // Rows repeat with period 12, so decode each distinct row once.
        let flat: Vec<_> = (0..12)
            .map(|i| decode_flat_at(&inputs[i], years[i], now))
            .collect();
        let json: Vec<_> = flat
            .iter()
            .map(|r| serde_json::to_string(r).expect("JSON"))
            .collect();
        for n in [rows - 1, rows] {
            let (inputs, years) = (&inputs[..n], Some(&years[..n]));
            let batch = decode_batch_flat_at(inputs, years, now);
            assert_eq!(batch.len(), n);
            assert!(batch.iter().enumerate().all(|(i, r)| *r == flat[i % 12]));
            let lines = decode_batch_jsonl_at(inputs, years, now, false);
            assert!(lines.lines().enumerate().all(|(i, l)| l == json[i % 12]));
            assert_eq!(lines.lines().count(), n);
        }
    }

    /// Clean VINs that share a result with others (serial siblings with
    /// valid check digits, and each VIN again), mixed with rows that never
    /// repeat: wrong check digits, messy, short, garbage and empty input.
    fn repeating_mixed_inputs(rows: usize) -> Vec<String> {
        let clean = [
            "1C4JJXP68PW604973",
            "1C6SRFJT2NN220929",
            "1FDUF5HY2DEB64815",
            "1FMRE11WX3HB40253",
            "1G11B5SA6DF172868",
            "1GBJC34U72F217933",
            "1HGCM82633A004352",
            "5YJ3E1EA7KF317000",
        ];
        let cover = db().cover();
        let mut inputs = Vec::with_capacity(rows);
        for n in 0..rows {
            let seed = match n % 2 {
                0 => clean[n / 2 % clean.len()],
                _ => &cover[n * 7 % cover.len()],
            };
            let seed = seed.as_bytes();
            let mut vin = seed.to_vec();
            if vin.len() == 17 {
                let serial = format!("{:06}", n % 997);
                vin[11..].copy_from_slice(serial.as_bytes());
                let check = checkdigit::check_digit_with_flag(
                    std::str::from_utf8(&vin).expect("ASCII"),
                    false,
                );
                vin[8] = check.map_or(b'0', |c| c as u8);
            }
            let vin = String::from_utf8_lossy(&vin).into_owned();
            inputs.push(match n % 41 {
                0 if vin.len() > 9 => vin[..8].to_string() + "?" + &vin[9..],
                1 => format!("  {}\t", vin.to_lowercase()),
                2 => vin[..10.min(vin.len())].to_string(),
                3 => "é\"\\\n".to_string() + &vin,
                4 => String::new(),
                _ => vin,
            });
        }
        inputs
    }

    #[test]
    fn streamed_json_reuses_rows_and_equals_direct_decodes_byte_for_byte() {
        if !db().is_loaded() {
            return;
        }
        // Enough rows for each call to stream (full from 8,192, flat from
        // 65,536); the oracle is the direct path (uncached, every row
        // encoded) in calls below both thresholds.
        let all = FLAT_STREAM_MIN_ROWS + 3_000;
        let inputs = repeating_mixed_inputs(all);
        let years: Vec<Option<i32>> = (0..all)
            .map(|i| (i % 3 != 0).then_some(1990 + (i / 3 % 40) as i32))
            .collect();
        let now = 1_750_000_000_000_000;
        for (full, rows, budgets) in [
            (true, 12_000, &[64 << 10, 8 << 20][..]),
            (false, all, &[8 << 20]),
        ] {
            let (inputs, years) = (&inputs[..rows], &years[..rows]);
            let calls = inputs.chunks(4_096).zip(years.chunks(4_096));
            let lines: String = calls
                .map(|(inputs, years)| decode_batch_jsonl_at(inputs, Some(years), now, full))
                .collect();
            assert_eq!(decode_batch_jsonl_at(inputs, Some(years), now, full), lines);
            let streamed = if full {
                decode_batch_json_at(inputs, Some(years), now)
            } else {
                decode_batch_json_flat_at(inputs, Some(years), now)
            };
            let array = format!("[{}]", lines.trim_end().replace('\n', ","));
            assert_eq!(streamed, array, "full: {full}");
            for &memory in budgets {
                let mut written = Vec::new();
                db().write_batch_jsonl_at(inputs, Some(years), now, full, memory, |bytes| {
                    written.extend_from_slice(bytes);
                    Ok::<_, ()>(())
                })
                .expect("write");
                assert!(written == lines.as_bytes(), "written, full: {full}");
            }
            if !full {
                assert!(lines.contains("\"Note\":["), "a multi-valued attribute");
            }
        }
    }

    #[test]
    fn batch_json_flat_cached_matches_reference_byte_for_byte() {
        let Some(db) = Db::try_embedded() else { return };
        let now = 1_750_000_000_000_000;
        let exc_vin = db
            .vinexception_checkdigit_vins_17()
            .into_iter()
            .next()
            .map(str::to_owned);
        let mut mixed = vec![
            "1HGCM82633A004352".to_owned(),     // clean seed
            "1HGCM82633A004353".to_owned(),     // serial sibling (wrong check digit)
            "  1hgcm82633a004352\t".to_owned(), // dirty clean VIN
            "1FTFW1ET5DFC10312".to_owned(),     // another clean seed
            "1FTFW1ET5DFC10313".to_owned(),     // bad check digit
            "5YJ3E1EA7KF317000".to_owned(),     // EV seed
            "INVALID".to_owned(),
            "".to_owned(),
            "1HGCM82633A00435é".to_owned(),  // Latin-1 non-ASCII
            "1HGCM82633A00435Ł".to_owned(),  // > 0xFF UTF-8
            "1HGCM82633A0043521".to_owned(), // too long
            "1HGCM82633A00435".to_owned(),   // too short
        ];
        // Add real valid check-digit serial siblings of 1HGCM82633A004352.
        for serial in 4352u32..4372 {
            let mut b = *b"1HGCM82603A000000";
            let s = format!("{serial:06}");
            b[11..17].copy_from_slice(s.as_bytes());
            if let Some(d) =
                checkdigit::check_digit_with_flag(std::str::from_utf8(&b).unwrap(), false)
                    .filter(|&d| d != '?')
            {
                b[8] = d as u8;
                mixed.push(String::from_utf8(b.to_vec()).unwrap());
            }
        }
        if let Some(exc) = exc_vin {
            mixed.push(exc);
        }
        // Build a sorted run and a permuted run with repeats to hit L1/shared/last_owned.
        let mut inputs: Vec<String> = Vec::with_capacity(mixed.len() * 64);
        for v in &mixed {
            for _ in 0..32 {
                inputs.push(v.clone());
            }
        }
        for _ in 0..32 {
            inputs.extend(mixed.iter().cloned());
        }
        let years: Vec<Option<i32>> = (0..inputs.len())
            .map(|i| match i % 5 {
                0 => None,
                1 => Some(2003),
                2 => Some(2015),
                _ => None,
            })
            .collect();
        let ref_text_jsonl = {
            let rows = batch_at(db, &inputs, Some(&years), now, |i, r| {
                let mut buf = Vec::new();
                let mut ws = DecodeWorkspace::default();
                json::encode_raw_flat_into(db, r, &mut buf, &mut ws);
                (i, buf)
            });
            json::join(vec![json::BatchRows::from_whole(rows)], true)
        };
        let ref_text_array = format!("[{}]", ref_text_jsonl.trim_end().replace('\n', ","));
        let ref_kind = json::classify_utf8(ref_text_jsonl.as_bytes());

        // Permuted order covering both order = None and order = Some(..).
        let permuted: Vec<u32> = (0..inputs.len() as u32).rev().collect();
        for jsonl in [false, true] {
            let expected = if jsonl {
                &ref_text_jsonl
            } else {
                &ref_text_array
            };
            for order in [None, Some(permuted.clone())] {
                let (batches, got_kind) = db.batch_json_flat_cached_at(
                    &inputs,
                    Some(&years),
                    now,
                    jsonl,
                    order.clone(),
                    true,
                );
                assert_eq!(json::join(batches, jsonl), *expected, "jsonl={jsonl}");
                assert_eq!(got_kind, ref_kind, "jsonl={jsonl} kind mismatch");

                let (batches_no_kind, no_kind) =
                    db.batch_json_flat_cached_at(&inputs, Some(&years), now, jsonl, order, false);
                assert_eq!(json::join(batches_no_kind, jsonl), *expected);
                assert_eq!(no_kind, 0);
            }
        }

        // Verify exact JsonEncoding classification through batch_json_for_python_at
        // at >= STREAM_MIN_ROWS (high-locality sorted path).
        let ascii_only: Vec<String> = vec!["1HGCM82633A004352".into(); STREAM_MIN_ROWS];
        let (hits_before, _, _) = result_cache_counters();
        match db.batch_json_for_python_at(&ascii_only, None, now, false, true) {
            JsonEncoding::Ascii(text) => {
                let one = decode_json_flat_at("1HGCM82633A004352", None, now);
                let expected = format!("{one}\n").repeat(STREAM_MIN_ROWS);
                assert_eq!(text, expected);
            }
            JsonEncoding::Latin1(_) => panic!("expected Ascii, got Latin1"),
            JsonEncoding::Utf8(_) => panic!("expected Ascii, got Utf8"),
        }
        let (hits_after, _, _) = result_cache_counters();
        assert!(hits_after > hits_before, "expected FlatJsonTable hits");

        let mut wide_inputs = ascii_only.clone();
        wide_inputs[STREAM_MIN_ROWS - 1] = "1HGCM82633A00435Ł".into();
        let expected_wide_last = decode_json_flat_at("1HGCM82633A00435Ł", None, now);
        let expected_wide_kind = json::classify_utf8(expected_wide_last.as_bytes());
        match (
            expected_wide_kind,
            db.batch_json_for_python_at(&wide_inputs, None, now, false, false),
        ) {
            (0, JsonEncoding::Ascii(text)) | (2, JsonEncoding::Utf8(text)) => {
                assert!(text.ends_with(&format!("{expected_wide_last}]")));
            }
            (1, JsonEncoding::Latin1(bytes)) => {
                let text = bytes.iter().map(|&b| b as char).collect::<String>();
                assert!(text.ends_with(&format!("{expected_wide_last}]")));
            }
            (want, got) => {
                let got_kind = match got {
                    JsonEncoding::Ascii(_) => 0,
                    JsonEncoding::Latin1(_) => 1,
                    JsonEncoding::Utf8(_) => 2,
                };
                panic!("encoding mismatch: want {want}, got {got_kind}");
            }
        }

        // Verify high-locality permuted input (>= STREAM_MIN_ROWS) matches reference.
        let mut high_loc_permuted = Vec::with_capacity(STREAM_MIN_ROWS);
        for i in 0..STREAM_MIN_ROWS {
            let serial = 4352u32 + (i as u32 % 8);
            let mut b = *b"1HGCM82603A000000";
            let s = format!("{serial:06}");
            b[11..17].copy_from_slice(s.as_bytes());
            if let Some(d) =
                checkdigit::check_digit_with_flag(std::str::from_utf8(&b).unwrap(), false)
                    .filter(|&d| d != '?')
            {
                b[8] = d as u8;
            }
            high_loc_permuted.push(String::from_utf8(b.to_vec()).unwrap());
        }
        // Reverse order forces locality_order to return Some(..).
        high_loc_permuted.reverse();
        high_loc_permuted[3] = "  1hgcm82633a004352\t".into();
        let expected_high_loc = {
            let rows = batch_at(db, &high_loc_permuted, None, now, |i, r| {
                let mut buf = Vec::new();
                let mut ws = DecodeWorkspace::default();
                json::encode_raw_flat_into(db, r, &mut buf, &mut ws);
                (i, buf)
            });
            json::join(vec![json::BatchRows::from_whole(rows)], false)
        };
        assert_eq!(
            db.batch_json_slice_at(&high_loc_permuted, None, now, false, false),
            expected_high_loc
        );
    }

    #[test]
    fn batch_json_flat_direct_matches_reference_byte_for_byte() {
        let Some(db) = Db::try_embedded() else { return };
        let now = 1_750_000_000_000_000;
        let exc_vin = db
            .vinexception_checkdigit_vins_17()
            .into_iter()
            .next()
            .map(str::to_owned);

        // Empty batch handling.
        assert_eq!(
            db.batch_json_flat_direct_at(&[] as &[String], None, now, false, true),
            ("[]".to_owned(), 0)
        );
        assert_eq!(
            db.batch_json_flat_direct_at(&[] as &[String], None, now, true, true),
            (String::new(), 0)
        );

        let mut seeds = vec![
            "1HGCM82633A004352".to_owned(),     // clean seed
            "  1hgcm82633a004352\t".to_owned(), // dirty/sanitized clean VIN
            "1HGCM82633A004353".to_owned(),     // bad check digit
            "1FTFW1ET5DFC10312".to_owned(),     // another clean seed
            "5YJ3E1EA7KF317000".to_owned(),     // EV seed
            "INVALID".to_owned(),
            "".to_owned(),
            "1HGCM82633A00435é".to_owned(),  // Latin-1
            "1HGCM82633A00435Ł".to_owned(),  // > 0xFF UTF-8
            "1HGCM82633A0043521".to_owned(), // too long
            "1HGCM82633A00435".to_owned(),   // too short
        ];
        for serial in 4352u32..4368 {
            let mut b = *b"1HGCM82603A000000";
            let s = format!("{serial:06}");
            b[11..17].copy_from_slice(s.as_bytes());
            if let Some(d) =
                checkdigit::check_digit_with_flag(std::str::from_utf8(&b).unwrap(), false)
                    .filter(|&d| d != '?')
            {
                b[8] = d as u8;
                seeds.push(String::from_utf8(b.to_vec()).unwrap());
            }
        }
        if let Some(exc) = exc_vin {
            seeds.push(exc);
        }

        // Build > 2 chunks (9,000+ rows) in sorted high-locality order so both
        // multi-chunk prefix sums, MRU tail deduplication, sanitized hits,
        // invalid/unicode rows, and caller years are exercised.
        let mut inputs: Vec<String> = Vec::with_capacity(seeds.len() * 350);
        for v in &seeds {
            for _ in 0..350 {
                inputs.push(v.clone());
            }
        }
        let years: Vec<Option<i32>> = (0..inputs.len())
            .map(|i| match i % 5 {
                0 => None,
                1 => Some(2003),
                2 => Some(2015),
                _ => None,
            })
            .collect();

        let ref_jsonl = {
            let rows = batch_at(db, &inputs, Some(&years), now, |i, r| {
                let mut buf = Vec::new();
                let mut ws = DecodeWorkspace::default();
                json::encode_raw_flat_into(db, r, &mut buf, &mut ws);
                (i, buf)
            });
            json::join(vec![json::BatchRows::from_whole(rows)], true)
        };
        let ref_array = format!("[{}]", ref_jsonl.trim_end().replace('\n', ","));
        let ref_kind = json::classify_utf8(ref_jsonl.as_bytes());

        for jsonl in [false, true] {
            let expected = if jsonl { &ref_jsonl } else { &ref_array };
            let (got, got_kind) =
                db.batch_json_flat_direct_at(&inputs, Some(&years), now, jsonl, true);
            assert_eq!(got, *expected, "jsonl={jsonl} bytes mismatch");
            assert_eq!(got_kind, ref_kind, "jsonl={jsonl} utf8_kind mismatch");

            let (got_no_kind, no_kind) =
                db.batch_json_flat_direct_at(&inputs, Some(&years), now, jsonl, false);
            assert_eq!(got_no_kind, *expected, "jsonl={jsonl} no-kind mismatch");
            assert_eq!(
                no_kind, 0,
                "jsonl={jsonl} expected 0 when track_encoding=false"
            );
        }

        // Also test pure ASCII + Latin-1 encoding classification and exact
        // equality through the public batch_json_slice_at entry point.
        let mut ascii_sorted: Vec<String> = Vec::with_capacity(STREAM_MIN_ROWS);
        for i in 0..STREAM_MIN_ROWS {
            let serial = 4352u32 + (i as u32 / 1024);
            let mut b = *b"1HGCM82603A000000";
            let s = format!("{serial:06}");
            b[11..17].copy_from_slice(s.as_bytes());
            if let Some(d) =
                checkdigit::check_digit_with_flag(std::str::from_utf8(&b).unwrap(), false)
                    .filter(|&d| d != '?')
            {
                b[8] = d as u8;
            }
            ascii_sorted.push(String::from_utf8(b.to_vec()).unwrap());
        }
        assert!(locality_order(&ascii_sorted).is_none());
        let expected_ascii = {
            let rows = batch_at(db, &ascii_sorted, None, now, |i, r| {
                let mut buf = Vec::new();
                let mut ws = DecodeWorkspace::default();
                json::encode_raw_flat_into(db, r, &mut buf, &mut ws);
                (i, buf)
            });
            json::join(vec![json::BatchRows::from_whole(rows)], false)
        };
        assert_eq!(
            db.batch_json_slice_at(&ascii_sorted, None, now, false, false),
            expected_ascii
        );
        match db.batch_json_for_python_at(&ascii_sorted, None, now, false, false) {
            JsonEncoding::Ascii(text) => assert_eq!(text, expected_ascii),
            JsonEncoding::Latin1(_) => panic!("expected Ascii, got Latin1"),
            JsonEncoding::Utf8(_) => panic!("expected Ascii, got Utf8"),
        }

        // Single dirty row at the end of a sorted high-locality batch.
        let mut with_dirty = ascii_sorted;
        with_dirty.push("  1hgcm82633a004352 ".into());
        let expected_dirty_jsonl = {
            let rows = batch_at(db, &with_dirty, None, now, |i, r| {
                let mut buf = Vec::new();
                let mut ws = DecodeWorkspace::default();
                json::encode_raw_flat_into(db, r, &mut buf, &mut ws);
                (i, buf)
            });
            json::join(vec![json::BatchRows::from_whole(rows)], true)
        };
        let (got_dirty, dirty_kind) =
            db.batch_json_flat_direct_at(&with_dirty, None, now, true, true);
        assert_eq!(got_dirty, expected_dirty_jsonl);
        assert_eq!(
            dirty_kind,
            json::classify_utf8(expected_dirty_jsonl.as_bytes())
        );
    }

    #[test]
    fn a_stream_started_on_the_decoder_pool_is_refused() {
        if !db().is_loaded() {
            return;
        }
        let inputs: Vec<String> = vec!["1HGCM82633A004352".into(); STREAM_MIN_ROWS];
        let started = std::panic::catch_unwind(|| {
            batch_pool().install(|| decode_batch_at(&inputs, None, 0).len())
        });
        let payload = started.expect_err("refused");
        let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("");
        assert!(message.contains("decoder-pool thread"), "{message}");
    }

    #[test]
    fn flat_rows_uses_result_cache_at_stream_min_rows_on_high_locality() {
        if !db().is_loaded() {
            return;
        }
        struct NoopBuilder;
        impl RawFlatBuilder<'static> for NoopBuilder {
            type Out = Option<bool>; // None = raw uncached path, Some(repeat) = cached path
            fn begin(&mut self, _header: RawFlatHeader<'_>, _attr_hint: usize) {}
            fn attr(&mut self, _name: &'static str, _value: RawFlatValue<'_>) {}
            fn finish(self) -> Self::Out {
                None
            }
        }
        let d = db();
        let now = 1_750_000_000_000_000; // 2025, after Honda WMI publication date
        let inputs: Vec<&str> = vec!["1HGCM82633A004352"; STREAM_MIN_ROWS];
        let mut cached_rows = 0usize;
        let mut repeats = 0usize;
        let mut raw_rows = 0usize;
        d.decode_batch_flat_rows_slice_at(
            &inputs,
            None,
            now,
            || NoopBuilder,
            |_idx, _res, repeat| Some(repeat),
            |rows| {
                for (_idx, id, outcome) in rows {
                    match outcome {
                        None => raw_rows += 1,
                        Some(repeat) => {
                            assert!(id.is_some());
                            cached_rows += 1;
                            repeats += usize::from(repeat);
                        }
                    }
                }
            },
        )
        .expect("stream");
        assert_eq!(raw_rows, 0);
        assert_eq!(cached_rows, STREAM_MIN_ROWS);
        assert!(repeats > 0);

        // Below STREAM_MIN_ROWS takes the uncached raw builder path.
        let small: Vec<&str> = vec!["1HGCM82633A004352"; STREAM_MIN_ROWS - 1];
        let mut small_raw = 0usize;
        d.decode_batch_flat_rows_slice_at(
            &small,
            None,
            now,
            || NoopBuilder,
            |_idx, _res, repeat| Some(repeat),
            |rows| {
                for (_idx, id, outcome) in rows {
                    assert!(id.is_none());
                    assert_eq!(outcome, None);
                    small_raw += 1;
                }
            },
        )
        .expect("small");
        assert_eq!(small_raw, STREAM_MIN_ROWS - 1);
    }

    #[test]
    fn full_batch_calls_equal_single_decodes_for_every_row_and_year() {
        if !db().is_loaded() {
            return;
        }
        // Serial siblings (cache hits), errors, malformed and messy input, over
        // many stream batches, with per-row years mixed with `None` and a short
        // year list leaving the tail without one.
        let samples = [
            "1HGCM82633A004352",
            "1HGCM82633A004353",
            "  1hgcm82633a004352\t",
            "1FTFW1ET5DFC10312",
            "INVALID",
            "",
            "1HGCM8263Ł3A00435",
            "5YJ3E1EA7KF317000",
        ];
        let inputs: Vec<String> = (0..1_000).map(|i| samples[i % 8].into()).collect();
        let years: Vec<Option<i32>> = (0..900)
            .map(|i| (i % 3 != 0).then_some(1995 + i % 31))
            .collect();
        let now = 1_750_000_000_000_000;
        let expected: Vec<_> = inputs
            .iter()
            .enumerate()
            .map(|(i, vin)| decode_at(vin, years.get(i).copied().flatten(), now))
            .collect();
        let json: Vec<_> = expected
            .iter()
            .map(|r| serde_json::to_string(r).expect("JSON"))
            .collect();
        assert_eq!(decode_batch_at(&inputs, Some(&years), now), expected);
        assert_eq!(
            decode_batch_json_at(&inputs, Some(&years), now),
            format!("[{}]", json.join(","))
        );
        assert_eq!(
            decode_batch_jsonl_at(&inputs, Some(&years), now, true),
            json.iter()
                .map(|line| format!("{line}\n"))
                .collect::<String>()
        );
        let one = &inputs[..1];
        assert_eq!(
            decode_batch_at(one, None, now),
            [decode_at(one[0].as_str(), None, now)]
        );
        assert_eq!(
            decode_batch_json_at(one, None, now),
            format!("[{}]", decode_json_at(&one[0], None, now))
        );
        assert!(decode_batch_at(&[], None, now).is_empty());
        assert_eq!(decode_batch_json_at(&[], None, now), "[]");
        assert_eq!(decode_batch_jsonl_at(&[], None, now, true), "");
    }

    #[test]
    fn private_calibration_scope_keeps_per_vin_batch_work_serial() {
        use std::collections::HashSet;
        use std::sync::Mutex;

        if !db().is_loaded() {
            return;
        }
        let inputs: Vec<String> = (0..64).map(|_| "1HGCM82633A004352".to_string()).collect();
        let native_workers = Mutex::new(Vec::new());
        let native_threads = Mutex::new(HashSet::new());
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .expect("private calibration pool");

        pool.install(|| {
            with_private_calibration_pool_scope(|| {
                drop(batch_at(
                    db(),
                    &inputs,
                    None,
                    1_750_000_000_000_000,
                    |_, result| {
                        native_workers
                            .lock()
                            .expect("native worker observations")
                            .push(rayon::current_num_threads());
                        native_threads
                            .lock()
                            .expect("native thread observations")
                            .insert(std::thread::current().id());
                        result.full()
                    },
                ));
                assert_eq!(native_auto::batch_config(inputs.len()).workers, 1);
            });
        });

        let native_workers = native_workers.into_inner().expect("native workers");
        assert_eq!(native_workers.len(), inputs.len());
        assert!(native_workers.iter().all(|workers| *workers == 1));
        assert_eq!(
            native_threads.into_inner().expect("native threads").len(),
            1
        );
    }

    #[test]
    fn private_calibration_scope_resets_after_panic() {
        let panic = std::panic::catch_unwind(|| {
            with_private_calibration_pool_scope(|| panic!("calibration failed"));
        });
        assert!(panic.is_err());
        assert!(!PRIVATE_CALIBRATION_POOL_DEPTH.with(|depth| depth.get() > 0));
    }

    #[test]
    fn direct_output_slots_preserve_order_and_drop_initialized_values_on_panic() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;

        let inputs: Vec<String> = ["ZZZ", "AAA", "MMM", "BBB"]
            .into_iter()
            .cycle()
            .take(64)
            .map(str::to_owned)
            .collect();
        let output = collect_in_input_order(&inputs, |index| (index, inputs[index].clone()));
        assert!(output
            .iter()
            .enumerate()
            .all(|(index, value)| value.0 == index && value.1 == inputs[index]));

        struct Tracked(Arc<AtomicUsize>);
        impl Drop for Tracked {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        let created = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicUsize::new(0));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe({
            let created = Arc::clone(&created);
            let dropped = Arc::clone(&dropped);
            move || {
                collect_in_input_order(&inputs, |index| {
                    if index == 17 {
                        panic!("decode failed");
                    }
                    created.fetch_add(1, Ordering::Relaxed);
                    Tracked(Arc::clone(&dropped))
                });
            }
        }));
        assert!(result.is_err());
        assert_eq!(
            dropped.load(Ordering::Relaxed),
            created.load(Ordering::Relaxed)
        );
    }

    #[test]
    fn clock_year_tracks_calendar_boundaries() {
        for (micros, year) in [
            (1_767_225_600_000_000, 2026), // Jan 1
            (1_772_236_800_000_000, 2026), // Feb 28
            (1_772_323_200_000_000, 2026), // Mar 1
            (1_798_675_200_000_000, 2026), // Dec 31
            (1_798_761_600_000_000, 2027), // Jan 1
        ] {
            assert_eq!(current_year_at(micros), year);
        }
    }

    #[test]
    fn provenance_reports_the_actual_embedded_digest() {
        let p = db().provenance();
        assert_eq!(p.artifact_blake3, db().artifact_blake3());
        assert_eq!(p.artifact_blake3.len(), 64);
        assert_eq!(p.decoder_version, env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn low_prefix_locality_ordered_uses_cache_prefix() {
        let years = b"123456789ABCDEFGHJKLMNPRSTVWXY";
        let plants = b"ABCDEFGHJKLMNPRSTUVWXYZ0123456789";
        let distinct_year_plant: Vec<String> = (0..512)
            .map(|i| {
                format!(
                    "1HGCM8263{}{}{:06}",
                    years[i % years.len()] as char,
                    plants[(i / years.len()) % plants.len()] as char,
                    i
                )
            })
            .collect();
        assert!(low_prefix_locality_ordered(&distinct_year_plant, None));

        let repeated_prefix: Vec<String> = (0..512)
            .map(|i| format!("1HGCM826{}HA{:06}", i % 10, i))
            .collect();
        assert!(!low_prefix_locality_ordered(&repeated_prefix, None));
    }

    #[test]
    fn take_cow_fast_skips_writeback_for_borrowed() {
        let mut borrowed = std::borrow::Cow::Borrowed("HONDA");
        let ptr_before = borrowed.as_ptr();
        let taken = take_cow_fast(&mut borrowed);
        assert_eq!(taken, "HONDA");
        assert_eq!(borrowed, "HONDA");
        assert_eq!(borrowed.as_ptr(), ptr_before);

        let mut owned = std::borrow::Cow::Owned(String::from("ACURA"));
        let taken_owned = take_cow_fast(&mut owned);
        assert!(matches!(taken_owned, std::borrow::Cow::Owned(_)));
        assert_eq!(taken_owned, "ACURA");
        assert!(matches!(owned, std::borrow::Cow::Owned(ref s) if s.is_empty()));
    }

    #[test]
    fn score_core_matches_reference_default_mask_and_weights() {
        let db = db();
        let vt = db
            .default_vehicle_types()
            .next()
            .expect("embedded db has default vehicle types");
        let make_item =
            |element_id: i32, value: &'static str, source: &'static str| decode::DecodingItem {
                priority: 0,
                element_id,
                value: std::borrow::Cow::Borrowed(value),
                attribute_id: std::borrow::Cow::Borrowed(""),
                source: std::borrow::Cow::Borrowed(source),
                pattern_id: tables::NULL_I32,
                vin_schema_id: tables::NULL_I32,
                keys: std::borrow::Cow::Borrowed(""),
                created_on: tables::NULL_I64,
                wmi_id: tables::NULL_I32,
                to_be_qced: false,
                source_kind: match source {
                    "Pattern" | "Formula Pattern" | "EngineModelPattern" => {
                        decode::SourceKind::Pattern
                    }
                    "pattern - model" => decode::SourceKind::PatternModel,
                    "Default" => decode::SourceKind::Default,
                    "Corrections" => decode::SourceKind::Corrections,
                    _ => decode::SourceKind::Other,
                },
                used_mask: decode::USED_MASK_UNKNOWN,
            };
        let default_el = db.default_templates_for(vt)[0].element_id;
        let items = vec![
            make_item(26, "HONDA", "WMI"),
            make_item(29, "2020", "ModelYear"),
            make_item(default_el, "Displaced", "Pattern"),
            make_item(31, "", "Pattern"),
            make_item(32, "Not Applicable", "Formula Pattern"),
            make_item(33, "V6", "EngineModelPattern"),
            make_item(default_el, "AfterCutoff", "Pattern"),
        ];
        // Cutoff before the last item, and with caller_year bonus matching 2020.
        let at = items.len() - 1;
        let (ew, pat, my, dmask) = score_core(&items, Some((vt, at)), db, Some(2020));

        let ref_mask = decode::default_mask(db, vt, &items[..at]);
        assert_eq!(dmask, ref_mask);

        let ref_default_weight: i32 = db
            .default_templates_for(vt)
            .iter()
            .enumerate()
            .filter(|(i, _)| ref_mask >> i & 1 != 0)
            .map(|(_, dv)| dv.weight)
            .sum();
        let weights = db.element_weights();
        let mut seen = hash::ElementSet::default();
        let mut ref_item_weight = 0i32;
        for it in &items {
            if !it.value.is_empty() && seen.insert(it.element_id) {
                if let Some(&w) = weights.get(it.element_id as usize) {
                    ref_item_weight += w;
                }
            }
        }
        assert_eq!(ew, ref_item_weight + ref_default_weight);
        assert_eq!(pat, 3);
        assert_eq!(my, Some(12020));

        // Also test vt with no defaults present in `default_mask_tables`.
        let (_, _, _, empty_mask) = score_core(&items, Some((-999, at)), db, None);
        assert_eq!(empty_mask, 0);
    }
}

#[cfg(test)]
mod clock_tests;
