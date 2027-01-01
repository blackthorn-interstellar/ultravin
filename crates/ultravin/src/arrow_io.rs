//! Arrow-native columnar decode: a `RecordBatch` of VINs in, a `RecordBatch` of
//! typed columns out. No file I/O and no source of its own — parquet row groups
//! ([`crate::parquet_io`]), an Arrow C stream handed over from pyarrow/polars,
//! and batches a caller built by hand all enter through the same door.
//!
//! One [`ArrowDecoder`] is built per input schema and then reused for every
//! batch of that stream: column resolution, projection validation, and the
//! output schema are settled once, so a chunk costs a decode and two casts.
//! Memory is O(batch) and flat in the input's width — only the VIN and
//! caller-year columns are read.
//!
//! A batch whose VINs repeat a vehicle (most of a sorted registration file)
//! decodes one row per vehicle and copies its columns to the rest; a sample
//! of each batch decides, so input that does not repeat decodes row by row as
//! before. See `Repeats`.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use arrow_array::builder::{ArrayBuilder, Float64Builder, Int64Builder};
use arrow_array::{cast::AsArray, new_empty_array, Array, ArrayRef, Int32Array, RecordBatch};
use arrow_cast::cast;
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use arrow_select::concat::{concat, concat_batches};

use crate::db::Db;
use crate::ids::{decode_chunks_at, resolve_columns, ColumnSpec, ColumnWriter, IdMeta, IdsDType};

/// `Io` covers a batch that will not cast or assemble; `Config` is a caller
/// mistake (missing/ambiguous columns, bad column requests) worth a
/// `ValueError`. [`crate::parquet_io`] reports its file-level failures through
/// the same enum, so one door's errors map to Python the way the other's do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ArrowError {
    Io(String),
    Config(String),
}

impl std::fmt::Display for ArrowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ArrowError::Io(m) | ArrowError::Config(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for ArrowError {}

/// A decode stream reaches the Arrow C data interface as a `RecordBatchReader`,
/// whose error type is the arrow ecosystem's. `Config` rides across as
/// `InvalidArgumentError` and back, so a caller mistake that only surfaces
/// mid-stream still reads as one on the far side instead of decaying to "I/O".
impl From<ArrowError> for arrow_schema::ArrowError {
    fn from(e: ArrowError) -> arrow_schema::ArrowError {
        match e {
            ArrowError::Config(m) => arrow_schema::ArrowError::InvalidArgumentError(m),
            ArrowError::Io(m) => arrow_schema::ArrowError::ComputeError(m),
        }
    }
}

impl From<arrow_schema::ArrowError> for ArrowError {
    fn from(e: arrow_schema::ArrowError) -> ArrowError {
        match e {
            arrow_schema::ArrowError::InvalidArgumentError(m) => ArrowError::Config(m),
            // The two variants `From<ArrowError>` produces map back verbatim, so
            // a message that crosses the boundary twice is unchanged.
            arrow_schema::ArrowError::ComputeError(m) => ArrowError::Io(m),
            other => ArrowError::Io(other.to_string()),
        }
    }
}

/// The decoded model year's output column name. Reserved: an input carrying it
/// already would be shadowed.
pub const DECODED_YEAR: &str = "decoded_model_year";

/// Buffers arbitrary input batches and returns row-exact batches on demand.
/// Slices are zero-copy; concatenation is only used when a requested batch
/// crosses an input boundary.
#[derive(Debug, Default)]
pub struct ArrowBatchRebatcher {
    batches: VecDeque<RecordBatch>,
    rows: usize,
}

impl ArrowBatchRebatcher {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, batch: RecordBatch) {
        self.rows += batch.num_rows();
        if batch.num_rows() > 0 {
            self.batches.push_back(batch);
        }
    }

    pub fn take(&mut self, rows: usize) -> Result<Option<RecordBatch>, ArrowError> {
        let rows = rows.max(1);
        if self.rows < rows {
            return Ok(None);
        }
        self.take_available(rows).map(Some)
    }

    pub fn finish(&mut self) -> Result<Option<RecordBatch>, ArrowError> {
        if self.rows == 0 {
            Ok(None)
        } else {
            self.take_available(self.rows).map(Some)
        }
    }

    fn take_available(&mut self, rows: usize) -> Result<RecordBatch, ArrowError> {
        let mut remaining = rows;
        let mut pieces = Vec::new();
        while remaining > 0 {
            let batch = self
                .batches
                .pop_front()
                .expect("buffered row count is exact");
            if batch.num_rows() <= remaining {
                remaining -= batch.num_rows();
                pieces.push(batch);
            } else {
                pieces.push(batch.slice(0, remaining));
                self.batches
                    .push_front(batch.slice(remaining, batch.num_rows() - remaining));
                remaining = 0;
            }
        }
        self.rows -= rows;
        if pieces.len() == 1 {
            Ok(pieces.pop().expect("one piece"))
        } else {
            let schema = pieces[0].schema();
            concat_batches(&schema, &pieces).map_err(ArrowError::from)
        }
    }
}

/// Year-column candidates tried by name (case-insensitive) — the common names
/// across NHTSA, fleet-telemetry, and registration exports.
pub(crate) const YEAR_NAMES: [&str; 5] = [
    "year",
    "model_year",
    "model_yr_num",
    "veh_mfg_yr",
    "sf_model_year",
];

/// Which input columns to read and which elements to emit.
#[derive(Debug, Clone, Default)]
pub struct ArrowOpts {
    /// Input VIN column name; `None` → autodetect by name (`vin`).
    pub vin: Option<String>,
    /// Input caller-year column name; `None` → autodetect by name (absence is
    /// fine — those rows just decode without the hint).
    pub year: Option<String>,
    /// Elements to project, by id or name, in output order.
    pub columns: Vec<ColumnSpec>,
    /// How to label the projected columns; defaults to the variable name.
    pub names: ColumnNames,
    /// Emit projected text columns as `Dictionary(Int32, Utf8)` instead of
    /// flat `Utf8`. Passthrough `vin` stays `Utf8`. Defaults to `false`.
    pub dictionary: bool,
}

/// A decoder bound to one input schema: `RecordBatch` in, `RecordBatch` out.
///
/// Output layout is `[vin, year?, decoded_model_year, ..projected]` — the VIN
/// (and the caller-year column, when there is one) passed through, the decoded
/// model year, then one typed column per requested element. Row order and row
/// count equal the input's: an undecodable VIN is a row of nulls, never a raise
/// and never a dropped row.
#[derive(Debug)]
pub struct ArrowDecoder {
    vin_idx: usize,
    year_idx: Option<usize>,
    metas: Vec<IdMeta>,
    out_schema: SchemaRef,
    now_micros: i64,
    dictionary: bool,
}

impl ArrowDecoder {
    /// Bind a decoder to `in_schema`, resolving columns by name.
    ///
    /// The VIN column must resolve — explicitly named, or exactly one field
    /// called `vin` (case-insensitively). A caller-year column is optional: it is
    /// taken from [`YEAR_NAMES`] when not named, and its absence is not an error.
    pub fn new(in_schema: &SchemaRef, opts: &ArrowOpts) -> Result<ArrowDecoder, ArrowError> {
        Self::new_at(in_schema, opts, crate::now_micros())
    }

    pub fn new_at(
        in_schema: &SchemaRef,
        opts: &ArrowOpts,
        now_micros: i64,
    ) -> Result<ArrowDecoder, ArrowError> {
        let metas = resolve_columns(Db::embedded(), &opts.columns).map_err(ArrowError::Config)?;
        let vin_idx = vin_by_name(in_schema, opts.vin.as_deref())?.ok_or_else(|| {
            ArrowError::Config(
                "could not autodetect a VIN-like column — pass the column name explicitly"
                    .to_string(),
            )
        })?;
        let year_idx = year_by_name(in_schema, opts.year.as_deref())?;
        ArrowDecoder::with_columns_impl(
            in_schema,
            vin_idx,
            year_idx,
            metas,
            opts.names,
            now_micros,
            opts.dictionary,
        )
    }

    /// Bind a decoder to `in_schema` with the columns already resolved — for a
    /// caller that found them some other way ([`crate::parquet_io`] falls back to
    /// sniffing values when the names give nothing).
    pub fn with_columns_at(
        in_schema: &SchemaRef,
        vin_idx: usize,
        year_idx: Option<usize>,
        metas: Vec<IdMeta>,
        names: ColumnNames,
        now_micros: i64,
    ) -> Result<ArrowDecoder, ArrowError> {
        ArrowDecoder::with_columns_impl(
            in_schema, vin_idx, year_idx, metas, names, now_micros, false,
        )
    }

    #[cfg(feature = "parquet")]
    pub(crate) fn with_columns_dict_at(
        in_schema: &SchemaRef,
        vin_idx: usize,
        year_idx: Option<usize>,
        metas: Vec<IdMeta>,
        names: ColumnNames,
        now_micros: i64,
        dictionary: bool,
    ) -> Result<ArrowDecoder, ArrowError> {
        ArrowDecoder::with_columns_impl(
            in_schema, vin_idx, year_idx, metas, names, now_micros, dictionary,
        )
    }

    fn with_columns_impl(
        in_schema: &SchemaRef,
        vin_idx: usize,
        year_idx: Option<usize>,
        metas: Vec<IdMeta>,
        names: ColumnNames,
        now_micros: i64,
        dictionary: bool,
    ) -> Result<ArrowDecoder, ArrowError> {
        if vin_idx >= in_schema.fields().len() {
            return Err(ArrowError::Config(format!(
                "VIN column index {vin_idx} is past the end of a {}-column schema",
                in_schema.fields().len()
            )));
        }
        // A VIN column holding numbers would be cast to text and decoded as
        // garbage — silently, since an undecodable VIN is a null row by design.
        // An all-missing column arrives as Null and casts to all-null text.
        let vin_type = in_schema.field(vin_idx).data_type();
        if !matches!(vin_type, DataType::Null) && !is_stringish(vin_type) {
            return Err(ArrowError::Config(format!(
                "VIN column {:?} holds {vin_type}, not text",
                in_schema.field(vin_idx).name()
            )));
        }
        // One column cannot be both the VIN and the caller year: the output would
        // carry its name twice, with the second write winning.
        if year_idx == Some(vin_idx) {
            return Err(ArrowError::Config(format!(
                "column {:?} was named as both the VIN and the caller-year column",
                in_schema.field(vin_idx).name()
            )));
        }
        if let Some(yi) = year_idx.filter(|&yi| yi >= in_schema.fields().len()) {
            return Err(ArrowError::Config(format!(
                "caller-year column index {yi} is past the end of a {}-column schema",
                in_schema.fields().len()
            )));
        }
        // A caller-year column that is not a number casts to nonsense rather than
        // failing: a Date32 becomes days-since-epoch, a Boolean becomes 0/1. Every
        // value then lands outside vPIC's [1980, current+2] window, so the hint is
        // discarded *and* error code 12 is stamped on every row — a whole-dataset
        // corruption that looks like a decode result. Floats are fine: that is what
        // pandas gives an integer column with a missing value, and the cast is safe
        // (`NaN` and out-of-range become null, i.e. no hint for that row).
        if let Some(yi) = year_idx {
            let year_type = in_schema.field(yi).data_type();
            if !is_yearish(year_type) {
                return Err(ArrowError::Config(format!(
                    "caller-year column {:?} holds {year_type}, not a number; \
                     cast it to an integer or float column first",
                    in_schema.field(yi).name()
                )));
            }
        }
        let base = build_out_schema(in_schema, vin_idx, year_idx, &metas, names, dictionary)?;
        let provenance = crate::provenance();
        let mut metadata = base.metadata().clone();
        metadata.insert("ultravin.data_month".into(), provenance.data_month.into());
        metadata.insert(
            "ultravin.artifact_blake3".into(),
            provenance.artifact_blake3.into(),
        );
        metadata.insert(
            "ultravin.decoder_version".into(),
            provenance.decoder_version.into(),
        );
        metadata.insert("ultravin.now_micros".into(), now_micros.to_string());
        let out_schema = Arc::new(base.as_ref().clone().with_metadata(metadata));
        Ok(ArrowDecoder {
            vin_idx,
            year_idx,
            metas,
            out_schema,
            now_micros,
            dictionary,
        })
    }

    /// The schema every batch this decoder emits carries.
    pub fn out_schema(&self) -> &SchemaRef {
        &self.out_schema
    }

    /// The resolved projection, in output order.
    pub fn columns(&self) -> &[IdMeta] {
        &self.metas
    }

    /// The input column indices this decoder reads.
    pub fn vin_index(&self) -> usize {
        self.vin_idx
    }

    /// The resolved caller-year column, if the input has one.
    pub fn year_index(&self) -> Option<usize> {
        self.year_idx
    }

    /// Estimate buffers owned by one decode batch without charging a zero-copy
    /// passthrough slice for the full upstream allocation it references, and
    /// counting buffers shared across all-null columns only once.
    pub fn batch_working_bytes(&self, output: &RecordBatch) -> usize {
        let rows = output.num_rows();
        let passthrough = 1 + usize::from(self.year_idx.is_some());
        let mut seen = crate::hash::IntSet::<usize>::default();
        let mut owned = 0usize;
        for column in output.columns().iter().skip(passthrough) {
            owned += unique_array_bytes(column.as_ref(), &mut seen);
        }
        let vin = output.column(0).as_string::<i32>();
        let offsets = vin.value_offsets();
        let vin_values = offsets
            .last()
            .zip(offsets.first())
            .map_or(0, |(last, first)| (*last - *first) as usize);
        let logical_vin = vin_values + (rows + 1) * std::mem::size_of::<i32>() + rows.div_ceil(8);
        let logical_year = usize::from(self.year_idx.is_some()) * rows * std::mem::size_of::<i32>();
        owned + logical_vin + logical_year
    }

    /// Decode + project one batch into [`out_schema`](Self::out_schema).
    ///
    /// A null VIN decodes as the empty string but stays null on the passthrough
    /// column. The batch must have the schema this decoder was built for; only
    /// the two columns it reads are checked.
    pub fn decode_batch(&self, batch: &RecordBatch) -> Result<RecordBatch, ArrowError> {
        if batch.num_columns() <= self.vin_idx
            || self.year_idx.is_some_and(|yi| batch.num_columns() <= yi)
        {
            return Err(ArrowError::Config(format!(
                "batch has {} columns, too few for the schema this decoder was built for",
                batch.num_columns()
            )));
        }
        let vin_col = batch.column(self.vin_idx);
        let vin_arr = if vin_col.data_type() == &DataType::Utf8 {
            vin_col.clone()
        } else {
            cast(vin_col, &DataType::Utf8)
                .map_err(|e| ArrowError::Io(format!("casting VIN column: {e}")))?
        };
        let vin = vin_arr.as_string::<i32>();
        let vins: Vec<&str> = if vin.null_count() == 0 {
            (0..vin.len()).map(|i| vin.value(i)).collect()
        } else {
            (0..vin.len())
                .map(|i| if vin.is_null(i) { "" } else { vin.value(i) })
                .collect()
        };

        // The caller-year column is cast once and reused: the kernel reads it and
        // the passthrough emits it, both as Int32.
        let year_arr =
            match self.year_idx {
                None => None,
                Some(yi) => Some(cast(batch.column(yi), &DataType::Int32).map_err(|e| {
                    ArrowError::Io(format!("casting caller-year column to int: {e}"))
                })?),
            };
        let years: Option<Vec<Option<i32>>> = year_arr.as_ref().map(|a| {
            let y = a.as_primitive::<arrow_array::types::Int32Type>();
            (0..y.len())
                .map(|i| (!y.is_null(i)).then(|| y.value(i)))
                .collect()
        });

        let (model_year, decoded) = decode_arrays(
            &vins,
            years.as_deref(),
            &self.metas,
            self.now_micros,
            self.dictionary,
        )?;

        let mut cols: Vec<ArrayRef> = Vec::with_capacity(self.metas.len() + 3);
        cols.push(vin_arr);
        cols.extend(year_arr);
        cols.push(Arc::new(Int32Array::from(model_year)));
        cols.extend(decoded);
        RecordBatch::try_new(self.out_schema.clone(), cols)
            .map_err(|e| ArrowError::Io(format!("assembling output batch: {e}")))
    }
}

/// Arrow storage is the final owner of the text. Borrowed lookup values go
/// directly into its byte buffer rather than through one String per cell.
/// Starts as `Empty` so all-null columns (~two thirds of a wide schema) never
/// allocate builders, null bitmaps, or offset buffers.
/// Sparse-friendly UTF-8 column builder: leaves null gaps zeroed in the bitmap
/// instead of pushing null bits and offsets one by one, and pre-sizes byte
/// storage to avoid ~10 realloc waves per batch column.
struct RawStringColumn {
    values: Vec<u8>,
    offsets: Vec<i32>,
    len: u32,
    capacity: u32,
    nulls: Option<Vec<u8>>,
    bpr_hint: u16,
    has_valid_empty: bool,
}

impl RawStringColumn {
    fn new(capacity: usize, first_row: usize, first_value: &str) -> Self {
        assert!(capacity <= u32::MAX as usize && first_row < u32::MAX as usize);
        let mut offsets = Vec::with_capacity(capacity.saturating_add(1).max(first_row + 2));
        offsets.push(0);
        let bpr_hint = first_value.len().clamp(8, 32);
        let init_bytes = capacity.saturating_mul(bpr_hint).min(i32::MAX as usize);
        let values = Vec::with_capacity(init_bytes.max(first_value.len()));
        assert!(values.capacity() <= i32::MAX as usize);
        let nulls = (first_row > 0).then(|| vec![0u8; capacity.max(first_row + 1).div_ceil(8)]);
        let mut col = Self {
            values,
            offsets,
            len: 0,
            capacity: capacity as u32,
            nulls,
            bpr_hint: bpr_hint as u16,
            has_valid_empty: false,
        };
        col.push(first_row, first_value);
        col
    }

    fn new_repeated(capacity: usize, count: usize, value: &str) -> Self {
        let bytes = value.as_bytes();
        let cap = capacity.max(count);
        assert!(cap <= u32::MAX as usize);
        let mut offsets = Vec::with_capacity(cap.saturating_add(1));
        offsets.push(0);
        let mut values = Vec::with_capacity(cap.saturating_mul(bytes.len()));
        assert!(values.capacity() <= i32::MAX as usize);
        if count > 0 {
            fill_repeated_bytes(&mut values, bytes, count);
            fill_linear_offsets(&mut offsets, 0, bytes.len() as i32, count);
        }
        Self {
            values,
            offsets,
            len: count as u32,
            capacity: cap as u32,
            nulls: None,
            bpr_hint: bytes.len().clamp(1, usize::from(u16::MAX)) as u16,
            has_valid_empty: count > 0 && bytes.is_empty(),
        }
    }

    fn ensure_nulls(&mut self, rows: usize) {
        let need_bytes = rows.div_ceil(8);
        let cap_bytes = (self.capacity as usize).div_ceil(8);
        if let Some(bits) = &mut self.nulls {
            if bits.len() < need_bytes {
                bits.resize(need_bytes.max(cap_bytes), 0);
            }
        } else {
            let alloc = need_bytes.max(cap_bytes);
            let mut bits = vec![0u8; alloc];
            set_bits(&mut bits, 0, self.len as usize);
            self.nulls = Some(bits);
        }
    }

    #[cold]
    #[inline(never)]
    fn push_slow(&mut self, row: usize, value: &str) {
        assert!(row < u32::MAX as usize);
        let cap = self.capacity as usize;
        let cur_len = self.len as usize;
        let bytes = value.as_bytes();
        let old = self.values.len();
        let vcap = self.values.capacity();
        // Fast path for the common sparse-gap append after the first null.
        if row < cap && !bytes.is_empty() && bytes.len() <= vcap - old {
            if let Some(bits) = &mut self.nulls {
                let byte_idx = row >> 3;
                if byte_idx < bits.len() && self.offsets.capacity() > row + 1 {
                    let gap = row - cur_len;
                    if gap > 0 {
                        let cur = *self.offsets.last().expect("offsets starts with 0");
                        fill_linear_offsets(&mut self.offsets, cur, 0, gap);
                    }
                    // SAFETY: guarded by `byte_idx < bits.len()`.
                    unsafe {
                        *bits.get_unchecked_mut(byte_idx) |= 1 << (row & 7);
                    }
                    let new_vlen = old + bytes.len();
                    debug_assert!(new_vlen <= i32::MAX as usize);
                    unsafe {
                        copy_gather_nonoverlapping(
                            bytes.as_ptr(),
                            self.values.as_mut_ptr().add(old),
                            bytes.len(),
                        );
                        self.values.set_len(new_vlen);
                        let olen = self.offsets.len();
                        debug_assert!(olen < self.offsets.capacity());
                        self.offsets.as_mut_ptr().add(olen).write(new_vlen as i32);
                        self.offsets.set_len(olen + 1);
                    }
                    self.len = (row + 1) as u32;
                    return;
                }
            }
        }
        let need_offsets = cap.saturating_add(1);
        if self.offsets.capacity() < need_offsets {
            self.offsets.reserve(need_offsets - self.offsets.len());
        }
        let gap = row - cur_len;
        if gap > 0 {
            self.ensure_nulls(row + 1);
            let cur = *self.offsets.last().expect("offsets starts with 0");
            self.offsets.reserve(gap + 1);
            fill_linear_offsets(&mut self.offsets, cur, 0, gap);
            self.len = row as u32;
        }
        if let Some(bits) = &mut self.nulls {
            let byte_idx = row >> 3;
            let need = byte_idx + 1;
            if bits.len() < need {
                bits.resize(need, 0);
            }
            bits[byte_idx] |= 1 << (row & 7);
        }
        if bytes.is_empty() {
            self.has_valid_empty = true;
        }
        let next_len = self
            .values
            .len()
            .checked_add(bytes.len())
            .and_then(|n| i32::try_from(n).ok())
            .expect("a decoded text column holds over 2 GiB in one batch");
        if vcap == 0 {
            let init_bytes = cap
                .saturating_mul(usize::from(self.bpr_hint))
                .max(bytes.len())
                .min(i32::MAX as usize);
            self.values.reserve_exact(init_bytes);
        } else if next_len as usize > (i32::MAX as usize) / 2 {
            self.values.reserve_exact(bytes.len());
        } else {
            let need = old + bytes.len();
            if vcap < need {
                let est = if cur_len > 0 {
                    need.div_ceil(cur_len + 1).saturating_mul(cap)
                } else {
                    0
                };
                let target = vcap
                    .saturating_mul(2)
                    .max(est)
                    .max(need)
                    .min(i32::MAX as usize);
                self.values.reserve_exact(target - old);
            }
        }
        assert!(self.values.capacity() <= i32::MAX as usize);
        // SAFETY: `reserve(...)` guarantees capacity for `bytes`; `bytes` does
        // not alias `self.values`.
        unsafe {
            copy_gather_nonoverlapping(
                bytes.as_ptr(),
                self.values.as_mut_ptr().add(old),
                bytes.len(),
            );
            self.values.set_len(old + bytes.len());
        }
        self.offsets.push(next_len);
        self.len = (row + 1) as u32;
    }

    #[inline]
    fn push(&mut self, row: usize, value: &str) {
        let bytes = value.as_bytes();
        let vlen = self.values.len();
        let vcap = self.values.capacity();
        let olen = self.offsets.len();
        let ocap = self.offsets.capacity();
        let cur_len = self.len as usize;
        if row == cur_len && !bytes.is_empty() && bytes.len() <= vcap - vlen && olen < ocap {
            if let Some(bits) = &mut self.nulls {
                let byte_idx = row >> 3;
                debug_assert!(row >= self.capacity as usize || byte_idx < bits.len());
                if byte_idx < bits.len() {
                    // SAFETY: guarded by `byte_idx < bits.len()`.
                    unsafe {
                        *bits.get_unchecked_mut(byte_idx) |= 1 << (row & 7);
                    }
                } else {
                    self.push_slow(row, value);
                    return;
                }
            }
            let new_vlen = vlen + bytes.len();
            debug_assert_eq!(olen, cur_len + 1);
            debug_assert!(new_vlen <= vcap && new_vlen <= i32::MAX as usize);
            // SAFETY:
            // - `bytes.len() <= vcap - vlen` guarantees `self.values` has room
            //   for `bytes`, and `&mut self` ensures `bytes` does not alias
            //   `self.values`.
            // - `olen < ocap` guarantees `self.offsets` has room for one offset.
            // - `vcap <= i32::MAX as usize` guarantees `new_vlen` fits in `i32`.
            unsafe {
                copy_gather_nonoverlapping(
                    bytes.as_ptr(),
                    self.values.as_mut_ptr().add(vlen),
                    bytes.len(),
                );
                self.values.set_len(new_vlen);
                self.offsets.as_mut_ptr().add(olen).write(new_vlen as i32);
                self.offsets.set_len(olen + 1);
            }
            self.len = (row + 1) as u32;
            return;
        }
        self.push_slow(row, value);
    }

    fn finish_rows(&mut self, rows: usize) {
        assert!(rows <= u32::MAX as usize);
        let cur_len = self.len as usize;
        if rows > cur_len {
            let gap = rows - cur_len;
            self.ensure_nulls(rows);
            let cur = *self.offsets.last().expect("offsets starts with 0");
            self.offsets.reserve(gap);
            fill_linear_offsets(&mut self.offsets, cur, 0, gap);
            self.len = rows as u32;
        }
    }

    fn constant_value(&self) -> Option<&str> {
        let len = self.len as usize;
        if self.nulls.is_some() || len == 0 {
            return None;
        }
        let first_len = self.offsets[1] as usize;
        if self.values.len() != first_len.checked_mul(len)? {
            return None;
        }
        if len > 1 && (self.offsets[2] - self.offsets[1]) as usize != first_len {
            return None;
        }
        let first = &self.values[..first_len];
        for i in 1..len {
            let lo = self.offsets[i] as usize;
            let hi = self.offsets[i + 1] as usize;
            if hi - lo != first_len || &self.values[lo..hi] != first {
                return None;
            }
        }
        // SAFETY: `RawStringColumn` only appends valid `&str` bytes.
        Some(unsafe { std::str::from_utf8_unchecked(first) })
    }

    #[cfg(test)]
    fn finish(&mut self) -> arrow_array::StringArray {
        let len = std::mem::take(&mut self.len) as usize;
        let values = std::mem::take(&mut self.values);
        if len > 0 {
            self.bpr_hint = values
                .len()
                .div_ceil(len)
                .clamp(1, usize::from(u16::MAX)) as u16;
        }
        let offsets = std::mem::replace(&mut self.offsets, vec![0]);
        let nulls = self.nulls.take().map(|bits| {
            arrow_buffer::NullBuffer::new(arrow_buffer::BooleanBuffer::new(
                arrow_buffer::Buffer::from_vec(bits),
                0,
                len,
            ))
        });
        // SAFETY: `offsets` starts at 0, grows monotonically by valid UTF-8 byte
        // lengths, and `nulls` (when present) has length `len`.
        unsafe {
            arrow_array::StringArray::new_unchecked(
                arrow_buffer::OffsetBuffer::new_unchecked(offsets.into()),
                values.into(),
                nulls,
            )
        }
    }

    fn into_array(self) -> arrow_array::StringArray {
        let nulls = self.nulls.map(|bits| {
            arrow_buffer::NullBuffer::new(arrow_buffer::BooleanBuffer::new(
                arrow_buffer::Buffer::from_vec(bits),
                0,
                self.len as usize,
            ))
        });
        // SAFETY: `offsets` starts at 0, grows monotonically by valid UTF-8 byte
        // lengths, and `nulls` (when present) has length `self.len`.
        unsafe {
            arrow_array::StringArray::new_unchecked(
                arrow_buffer::OffsetBuffer::new_unchecked(self.offsets.into()),
                self.values.into(),
                nulls,
            )
        }
    }
}

enum ArrowColumn {
    Empty {
        dtype: IdsDType,
        capacity: usize,
        rows: usize,
    },
    ConstStr {
        value: &'static str,
        capacity: usize,
        rows: usize,
    },
    Str(RawStringColumn),
    Int(Int64Builder),
    Float(Float64Builder),
}

const _: () = assert!(std::mem::size_of::<RawStringColumn>() <= 88);
const _: () = assert!(std::mem::size_of::<ArrowColumn>() <= 112);

impl ArrowColumn {
    fn new(dtype: IdsDType, rows: usize) -> Self {
        Self::Empty {
            dtype,
            capacity: rows,
            rows: 0,
        }
    }

    fn is_all_null(&self) -> bool {
        matches!(self, Self::Empty { .. })
    }

    fn constant_str(&self) -> Option<&str> {
        match self {
            Self::ConstStr { value, rows, .. } if *rows > 0 => Some(*value),
            Self::Str(v) => v.constant_value(),
            _ => None,
        }
    }

    #[cfg(all(test, feature = "parquet"))]
    fn finish(&mut self) -> ArrayRef {
        match self {
            Self::Empty { dtype, rows, .. } => {
                let n = std::mem::take(rows);
                let dt = match dtype {
                    IdsDType::Str => DataType::Utf8,
                    IdsDType::Int => DataType::Int64,
                    IdsDType::Float => DataType::Float64,
                };
                if n == 0 {
                    new_empty_array(&dt)
                } else {
                    NullTemplates::new(n).array(&dt)
                }
            }
            Self::ConstStr { value, rows, .. } => {
                let n = std::mem::take(rows);
                if n == 0 {
                    new_empty_array(&DataType::Utf8)
                } else {
                    build_constant_string_array(value, n, false)
                }
            }
            Self::Str(v) => Arc::new(v.finish()),
            Self::Int(v) => Arc::new(v.finish()),
            Self::Float(v) => Arc::new(v.finish()),
        }
    }

    fn into_array(self) -> ArrayRef {
        match self {
            Self::Empty { dtype, rows, .. } => {
                let dt = match dtype {
                    IdsDType::Str => DataType::Utf8,
                    IdsDType::Int => DataType::Int64,
                    IdsDType::Float => DataType::Float64,
                };
                if rows == 0 {
                    new_empty_array(&dt)
                } else {
                    NullTemplates::new(rows).array(&dt)
                }
            }
            Self::ConstStr { value, rows, .. } => {
                if rows == 0 {
                    new_empty_array(&DataType::Utf8)
                } else {
                    build_constant_string_array(value, rows, false)
                }
            }
            Self::Str(v) => Arc::new(v.into_array()),
            Self::Int(mut v) => Arc::new(v.finish()),
            Self::Float(mut v) => Arc::new(v.finish()),
        }
    }
    #[cold]
    #[inline(never)]
    fn push_str_cold(&mut self, row: usize, value: &str) {
        match self {
            Self::Empty {
                dtype,
                capacity,
                rows,
            } => {
                let cap = *capacity;
                match *dtype {
                    IdsDType::Str => {
                        if row == 0 && crate::simd::eq_bytes_14(value, b"Not Applicable") {
                            *self = Self::ConstStr {
                                value: "Not Applicable",
                                capacity: cap,
                                rows: 1,
                            };
                        } else {
                            *self = Self::Str(RawStringColumn::new(cap, row, value));
                        }
                    }
                    IdsDType::Int => match value.parse::<i64>() {
                        Ok(n) => {
                            let mut b = Int64Builder::with_capacity(cap);
                            b.append_nulls(row);
                            b.append_value(n);
                            *self = Self::Int(b);
                        }
                        Err(_) => *rows = row + 1,
                    },
                    IdsDType::Float => match value.parse::<f64>() {
                        Ok(n) => {
                            let mut b = Float64Builder::with_capacity(cap);
                            b.append_nulls(row);
                            b.append_value(n);
                            *self = Self::Float(b);
                        }
                        Err(_) => *rows = row + 1,
                    },
                }
            }
            Self::ConstStr {
                value: cval,
                capacity,
                rows,
            } => {
                debug_assert_eq!(*cval, "Not Applicable");
                let mut col = RawStringColumn::new_repeated(*capacity, *rows, cval);
                col.push(row, value);
                *self = Self::Str(col);
            }
            _ => unreachable!("push_str_cold only handles Empty and transitioning ConstStr"),
        }
    }

    #[cold]
    #[inline(never)]
    fn push_int(v: &mut Int64Builder, row: usize, value: &str) {
        v.append_nulls(row - v.len());
        v.append_option(value.parse::<i64>().ok());
    }

    #[cold]
    #[inline(never)]
    fn push_float(v: &mut Float64Builder, row: usize, value: &str) {
        v.append_nulls(row - v.len());
        v.append_option(value.parse::<f64>().ok());
    }

    #[inline(never)]
    fn push_str_non_str(&mut self, row: usize, value: &str) {
        match self {
            Self::ConstStr {
                value: cval, rows, ..
            } if row == *rows && crate::simd::eq_bytes_14(value, b"Not Applicable") => {
                debug_assert_eq!(*cval, "Not Applicable");
                *rows += 1;
            }
            Self::Int(v) => Self::push_int(v, row, value),
            Self::Float(v) => Self::push_float(v, row, value),
            Self::Empty { .. } | Self::ConstStr { .. } => self.push_str_cold(row, value),
            Self::Str(_) => unreachable!("handled in push_str fast path"),
        }
    }

    #[inline(always)]
    fn push_str(&mut self, row: usize, value: &str) {
        if let Self::Str(v) = self {
            let bytes = value.as_bytes();
            let blen = bytes.len();
            let vlen = v.values.len();
            let vcap = v.values.capacity();
            let olen = v.offsets.len();
            let ocap = v.offsets.capacity();
            if blen <= 64
                && blen != 0
                && row == v.len as usize
                && row < v.capacity as usize
                && blen <= vcap - vlen
                && olen < ocap
            {
                if let Some(bits) = &mut v.nulls {
                    let byte_idx = row >> 3;
                    debug_assert!(byte_idx < bits.len());
                    // SAFETY: `ensure_nulls` and `RawStringColumn::new` allocate at
                    // least `self.capacity.div_ceil(8)` bytes, and `row < v.capacity`.
                    unsafe {
                        *bits.get_unchecked_mut(byte_idx) |= 1 << (row & 7);
                    }
                }
                let new_vlen = vlen + blen;
                debug_assert_eq!(olen, v.len as usize + 1);
                debug_assert!(new_vlen <= vcap && new_vlen <= i32::MAX as usize);
                // SAFETY: guarded by `blen <= vcap - vlen`, `olen < ocap`, and `vcap <= i32::MAX`.
                unsafe {
                    copy_gather_nonoverlapping(
                        bytes.as_ptr(),
                        v.values.as_mut_ptr().add(vlen),
                        blen,
                    );
                    v.values.set_len(new_vlen);
                    v.offsets.as_mut_ptr().add(olen).write(new_vlen as i32);
                    v.offsets.set_len(olen + 1);
                }
                v.len = (row + 1) as u32;
            } else {
                v.push_slow(row, value);
            }
        } else {
            self.push_str_non_str(row, value);
        }
    }
}

impl ColumnWriter for ArrowColumn {
    #[inline]
    fn push_value(&mut self, row: usize, value: std::borrow::Cow<'_, str>) {
        self.push_str(row, value.as_ref());
    }

    #[inline]
    fn push_str(&mut self, row: usize, value: &str) {
        ArrowColumn::push_str(self, row, value);
    }

    fn finish_rows(&mut self, rows: usize) {
        match self {
            Self::Empty { rows: cur, .. } => *cur = rows,
            Self::ConstStr {
                value,
                capacity,
                rows: cur,
            } => {
                if rows > *cur {
                    let mut col = RawStringColumn::new_repeated(*capacity, *cur, value);
                    col.finish_rows(rows);
                    *self = Self::Str(col);
                }
            }
            Self::Str(v) => v.finish_rows(rows),
            Self::Int(v) => v.append_nulls(rows - v.len()),
            Self::Float(v) => v.append_nulls(rows - v.len()),
        }
    }
}

/// What the parquet layer's compact decode builds its vehicle rows with.
#[cfg(feature = "parquet")]
mod results {
    use super::*;
    #[cfg(test)]
    use crate::DecodeResult;
    #[cfg(test)]
    use arrow_array::builder::Int32Builder;

    #[cfg(test)]
    impl ArrowColumn {
        fn len(&self) -> usize {
            match self {
                Self::Empty { rows, .. } | Self::ConstStr { rows, .. } => *rows,
                Self::Str(v) => v.len,
                Self::Int(v) => v.len(),
                Self::Float(v) => v.len(),
            }
        }
    }

    /// Full decode results projected onto a decoder's columns: what
    /// [`ArrowDecoder::decode_batch`] makes of the same VINs and years, read off
    /// results the native stream already holds instead of decoded again.
    pub(crate) struct ResultProjection {
        metas: Vec<IdMeta>,
        /// The column of each element id, for the public ones requested; the
        /// last request for an id wins, as in [`decode_chunks_at`].
        column_of: Vec<Option<usize>>,
    }

    impl ResultProjection {
        pub(crate) fn new(metas: &[IdMeta]) -> Self {
            let db = Db::embedded();
            let mut column_of = Vec::new();
            for (ci, m) in metas.iter().enumerate() {
                let Ok(id) = usize::try_from(m.id) else {
                    continue;
                };
                if db
                    .element_by_id(m.id)
                    .is_some_and(|e| crate::public_decode(db, e).is_some())
                {
                    if column_of.len() <= id {
                        column_of.resize(id + 1, None);
                    }
                    column_of[id] = Some(ci);
                }
            }
            Self {
                metas: metas.to_vec(),
                column_of,
            }
        }

        /// Empty columns with room for `rows` rows.
        #[cfg(test)]
        pub(crate) fn columns(&self, rows: usize) -> ResultColumns {
            ResultColumns {
                year: Int32Builder::with_capacity(rows),
                columns: self
                    .metas
                    .iter()
                    .map(|m| ArrowColumn::new(m.dtype, rows))
                    .collect(),
                rows: 0,
            }
        }

        #[inline]
        pub(crate) fn metas(&self) -> &[IdMeta] {
            &self.metas
        }

        #[inline]
        pub(crate) fn column_of(&self, element_id: i32) -> Option<usize> {
            usize::try_from(element_id)
                .ok()
                .and_then(|id| self.column_of.get(id).copied().flatten())
        }

        /// Append `result` as a row of `out`. An element's first occurrence
        /// wins even when empty, and empty is null.
        #[cfg(test)]
        pub(crate) fn push(&self, out: &mut ResultColumns, result: &DecodeResult<'_>) {
            let row = out.rows;
            out.year.append_option(result.model_year);
            for e in result.elements.iter() {
                let column = usize::try_from(e.element_id)
                    .ok()
                    .and_then(|id| self.column_of.get(id).copied().flatten());
                let Some(column) = column.map(|ci| &mut out.columns[ci]) else {
                    continue;
                };
                if column.len() > row {
                    continue;
                }
                if e.value.is_empty() {
                    column.finish_rows(row + 1);
                } else {
                    column.push_str(row, &e.value);
                }
            }
            out.rows += 1;
        }

        /// Append a decoded [`crate::RawResult`] directly without constructing
        /// [`DecodedElement`]s or running `project_into`, then recycle its buffers.
        #[cfg(test)]
        pub(crate) fn push_raw<'a>(
            &self,
            db: &'a Db,
            out: &mut ResultColumns,
            mut raw: crate::RawResult<'a>,
            workspace: &mut crate::DecodeWorkspace<'a>,
        ) {
            let row = out.rows;
            let defaults = raw.default_records();
            out.year.append_option(raw.model_year);
            for it in &mut raw.items {
                let Some(ci) = usize::try_from(it.element_id)
                    .ok()
                    .and_then(|id| self.column_of.get(id).copied().flatten())
                else {
                    continue;
                };
                let column = &mut out.columns[ci];
                if column.len() > row {
                    continue;
                }
                if crate::simd::eq_bytes_3(&it.value, b"XXX") {
                    let value = crate::resolve::felement_attribute_value(
                        db,
                        it.element_id,
                        std::mem::take(&mut it.attribute_id),
                    );
                    if value.is_empty() {
                        column.finish_rows(row + 1);
                    } else {
                        column.push_str(row, value.as_ref());
                    }
                } else {
                    crate::scrub_value_in_place(&mut it.value);
                    if it.value.is_empty() {
                        column.finish_rows(row + 1);
                    } else {
                        column.push_str(row, it.value.as_ref());
                    }
                }
            }
            if let Some((group, mask)) = defaults {
                for (i, &(_, bit)) in group.keys.iter().enumerate() {
                    if mask & bit == 0 {
                        continue;
                    }
                    let record = &group.records[i];
                    let Some(ci) = usize::try_from(record.element_id)
                        .ok()
                        .and_then(|id| self.column_of.get(id).copied().flatten())
                    else {
                        continue;
                    };
                    let column = &mut out.columns[ci];
                    if column.len() > row {
                        continue;
                    }
                    if record.value.is_empty() {
                        column.finish_rows(row + 1);
                    } else {
                        column.push_str(row, record.value.as_ref());
                    }
                }
            }
            out.rows += 1;
            workspace.put_items(raw.items);
            workspace.put_str_bufs(raw.vin, raw.wmi, raw.descriptor);
        }
    }

    /// Rows of [`ResultProjection`] columns being built.
    #[cfg(test)]
    pub(crate) struct ResultColumns {
        year: Int32Builder,
        columns: Vec<ArrowColumn>,
        rows: usize,
    }

    #[cfg(test)]
    impl ResultColumns {
        /// The decoded model year, then one array per projected column; the
        /// builder is empty again after.
        pub(crate) fn finish(&mut self) -> Vec<ArrayRef> {
            let mut arrays: Vec<ArrayRef> = Vec::with_capacity(self.columns.len() + 1);
            arrays.push(Arc::new(self.year.finish()));
            let rows = self.rows;
            let mut null_templates: Option<NullTemplates> = None;
            for column in &mut self.columns {
                column.finish_rows(rows);
                if let ArrowColumn::Empty { dtype, rows: r, .. } = column {
                    let n = std::mem::take(r);
                    let dt = match dtype {
                        IdsDType::Str => DataType::Utf8,
                        IdsDType::Int => DataType::Int64,
                        IdsDType::Float => DataType::Float64,
                    };
                    if n == 0 {
                        arrays.push(new_empty_array(&dt));
                    } else {
                        let templates = null_templates.get_or_insert_with(|| NullTemplates::new(n));
                        arrays.push(templates.array(&dt));
                    }
                } else {
                    arrays.push(column.finish());
                }
            }
            self.rows = 0;
            arrays
        }
    }
}
#[cfg(feature = "parquet")]
pub(crate) use results::ResultProjection;

/// The decoded model year and one array per projected column, a row per VIN.
type Decoded = (Vec<Option<i32>>, Vec<ArrayRef>);

fn unique_array_bytes(array: &dyn Array, seen: &mut crate::hash::IntSet<usize>) -> usize {
    let data = array.to_data();
    let mut owned = 0usize;
    for buf in data.buffers() {
        if !buf.is_empty() && seen.insert(buf.as_ptr() as usize) {
            owned += buf.len();
        }
    }
    if let Some(nulls) = data.nulls() {
        let buf = nulls.buffer();
        if !buf.is_empty() && seen.insert(buf.as_ptr() as usize) {
            owned += buf.len();
        }
    }
    if let Some(dict) = array
        .as_any()
        .downcast_ref::<arrow_array::DictionaryArray<arrow_array::types::Int32Type>>()
    {
        owned += unique_array_bytes(dict.values().as_ref(), seen);
    }
    owned
}

fn projected_data_type(dtype: IdsDType, dictionary: bool) -> DataType {
    match dtype {
        IdsDType::Str if dictionary => {
            DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8))
        }
        IdsDType::Str => DataType::Utf8,
        IdsDType::Int => DataType::Int64,
        IdsDType::Float => DataType::Float64,
    }
}

fn decode_arrays(
    vins: &[&str],
    years: Option<&[Option<i32>]>,
    metas: &[IdMeta],
    now_micros: i64,
    dictionary: bool,
) -> Result<Decoded, ArrowError> {
    if vins.is_empty() {
        return decode_rows(vins, years, metas, now_micros, dictionary).map(|(decoded, _)| decoded);
    }
    // Enter the batch pool once so nested `install_batch_work` calls in
    // `group_par`, `pick`, `locality_order`, `decode_chunks_at`, `by_col`,
    // `build_model_year_and_runs_chunked`, and `gather_pair` run inline
    // without bouncing the caller through `LockLatch::wait_and_reset`.
    crate::install_batch_work(|| match Repeats::find(vins, years) {
        Some(repeats) => repeats.decode(vins, years, metas, now_micros, dictionary),
        None => decode_rows(vins, years, metas, now_micros, dictionary).map(|(decoded, _)| decoded),
    })
}

/// Batches shorter than this always decode every row.
const REPEATS_MIN_ROWS: usize = 2_048;
/// Runs of neighbouring rows sampled to tell whether a batch repeats, and
/// their length: sorted input repeats between neighbours, shuffled input
/// between any rows.
const SAMPLE_RUNS: usize = 16;
const SAMPLE_RUN_ROWS: usize = 16;

/// Result-cache keys of a batch's rows: `None` for a row the cache would not
/// look up (see [`crate::result_cache`]).
struct BatchKeys<'v> {
    vins: &'v [&'v str],
    years: Option<&'v [Option<i32>]>,
    db: &'static Db,
    keys: crate::result_cache::Keys,
    vin: String,
}

impl<'v> BatchKeys<'v> {
    fn new(vins: &'v [&'v str], years: Option<&'v [Option<i32>]>) -> Self {
        Self {
            vins,
            years,
            db: Db::embedded(),
            keys: crate::result_cache::Keys::default(),
            vin: String::new(),
        }
    }

    fn key(&mut self, row: usize) -> Option<crate::result_cache::Key> {
        let raw = self.vins[row];
        let year = crate::year_at(self.years, row);
        if let Ok(raw_arr) = <&[u8; 17]>::try_from(raw.as_bytes()) {
            // `Keys::key_checked` accepts only uppercase valid VIN ASCII, for
            // which `sanitize_into` is a no-op.
            if let Some(key) = self.keys.key_checked(self.db, raw, year) {
                return Some(key);
            }
            if crate::simd::is_clean_vin_ascii_17(raw_arr) {
                return None;
            }
        }
        self.vin = crate::sanitize_into(raw, std::mem::take(&mut self.vin));
        self.keys.key_checked(self.db, &self.vin, year)
    }
}

/// A batch's rows by result-cache key ([`crate::result_cache`]). Rows with
/// one key have results equal but for `vin` once one of them decodes clean,
/// so such a group decodes one row and copies its columns to the rest.
struct Repeats {
    /// For each row, the first row with its key: itself when it has no key
    /// or is that first row.
    first: Vec<u32>,
    /// Indices of all rows where `first[row] == row`, in ascending order.
    firsts: Vec<u32>,
    /// Pre-populated decoded slot index for `firsts` rows; `u32::MAX` for repeats.
    slot: Vec<u32>,
}

impl Repeats {
    /// The batch's groups, or `None` when it should decode row by row: it is
    /// short, a sample of it barely repeats, or its rows barely do.
    fn find(vins: &[&str], years: Option<&[Option<i32>]>) -> Option<Repeats> {
        let n = vins.len();
        if n < REPEATS_MIN_ROWS {
            return None;
        }
        let mut keys = BatchKeys::new(vins, years);
        let mut sampled = crate::hash::IntSet::default();
        let stride = n / SAMPLE_RUNS;
        let repeated = (0..SAMPLE_RUNS)
            .flat_map(|run| run * stride..run * stride + SAMPLE_RUN_ROWS)
            .filter_map(|row| keys.key(row))
            .filter(|k| !sampled.insert(*k))
            .count();
        // Input that never repeats (generated VINs) repeats in no sample.
        // Shuffled registrations repeat in ~5% of one (13-15 of 256 rows)
        // though three quarters of their batch's rows repeat: two sampled
        // rows share a key with the square of its share of the batch.
        if repeated * 32 < SAMPLE_RUNS * SAMPLE_RUN_ROWS {
            return None;
        }
        let repeats = Self::group(vins, years);
        // Copying a row's columns costs about a tenth of decoding it.
        (repeats.firsts.len() * 10 < n * 9).then_some(repeats)
    }

    /// Group every row of the batch.
    fn group(vins: &[&str], years: Option<&[Option<i32>]>) -> Repeats {
        const GROUP_PAR_MIN_ROWS: usize = 4_096;
        if vins.len() < GROUP_PAR_MIN_ROWS {
            Self::group_seq(vins, years)
        } else {
            Self::group_par(vins, years)
        }
    }

    /// Single-threaded grouping for small batches (and reference oracle in tests).
    fn group_seq(vins: &[&str], years: Option<&[Option<i32>]>) -> Repeats {
        let n = vins.len();
        let mut keys = BatchKeys::new(vins, years);
        let mut firsts_map: HashMap<_, u32, crate::hash::FxBuildHasher> =
            HashMap::with_capacity_and_hasher(n / 4, Default::default());
        let mut first = Vec::with_capacity(n);
        let mut firsts = Vec::with_capacity(n / 4);
        let mut slot = Vec::with_capacity(n);
        // Neighbours often share a key: only a new one is looked up.
        let mut last = None;
        for row_idx in 0..n {
            let row = row_idx as u32;
            let Some(key) = keys.key(row_idx) else {
                let at = firsts.len() as u32;
                firsts.push(row);
                first.push(row);
                slot.push(at);
                continue;
            };
            let first_row = match last {
                Some((k, f)) if k == key => f,
                _ => {
                    let f = *firsts_map.entry(key).or_insert(row);
                    last = Some((key, f));
                    f
                }
            };
            first.push(first_row);
            if first_row == row {
                let at = firsts.len() as u32;
                firsts.push(row);
                slot.push(at);
            } else {
                slot.push(u32::MAX);
            }
        }
        Repeats {
            first,
            firsts,
            slot,
        }
    }

    /// Sharded parallel grouping: compute keys and collapse contiguous runs in
    /// parallel chunks, deduplicate each shard's run-heads on its own L1/L2-sized
    /// map in ascending chunk order, then assign `firsts`/`slot` in one linear pass.
    fn group_par(vins: &[&str], years: Option<&[Option<i32>]>) -> Repeats {
        use rayon::prelude::*;
        const KEY_ROWS: usize = 4_096;
        const SHARDS: usize = 32;
        #[inline]
        fn key_shard(key: crate::result_cache::Key) -> usize {
            use std::hash::{BuildHasher, Hasher};
            let mut h = crate::hash::FxBuildHasher::default().build_hasher();
            std::hash::Hash::hash(&key, &mut h);
            let mut x = h.finish();
            // Mix independently of FxHasher bits used by HashMap probing.
            x ^= x >> 33;
            x = x.wrapping_mul(0xFF51_AFD7_ED55_8CCD);
            x ^= x >> 33;
            ((x >> 32) as usize) & (SHARDS - 1)
        }

        let n = vins.len();
        // Allocate `first` on the caller thread so pool threads do not retain it.
        let mut first = vec![0u32; n];
        let updates: Vec<Vec<(u32, u32)>> = crate::install_batch_work(|| {
            let chunk_shards: Vec<Vec<Vec<(u32, crate::result_cache::Key)>>> = first
                .par_chunks_mut(KEY_ROWS)
                .enumerate()
                .map(|(chunk, first_chunk)| {
                    let start = chunk * KEY_ROWS;
                    let mut keys = BatchKeys::new(vins, years);
                    let mut shards: Vec<Vec<(u32, crate::result_cache::Key)>> =
                        (0..SHARDS).map(|_| Vec::new()).collect();
                    let mut last: Option<(crate::result_cache::Key, u32)> = None;
                    for (offset, slot_first) in first_chunk.iter_mut().enumerate() {
                        let row = (start + offset) as u32;
                        let Some(key) = keys.key(start + offset) else {
                            *slot_first = row;
                            last = None;
                            continue;
                        };
                        match last {
                            Some((prev_key, head_row)) if prev_key == key => {
                                *slot_first = head_row;
                            }
                            _ => {
                                *slot_first = row;
                                last = Some((key, row));
                                shards[key_shard(key)].push((row, key));
                            }
                        }
                    }
                    shards
                })
                .collect();
            (0..SHARDS)
                .into_par_iter()
                .map(|s| {
                    let total: usize = chunk_shards.iter().map(|cs| cs[s].len()).sum();
                    if total == 0 {
                        return Vec::new();
                    }
                    let mut map: HashMap<
                        crate::result_cache::Key,
                        u32,
                        crate::hash::FxBuildHasher,
                    > = HashMap::with_capacity_and_hasher(total, Default::default());
                    let mut shard_updates = Vec::new();
                    for cs in &chunk_shards {
                        for &(head_row, key) in &cs[s] {
                            match map.entry(key) {
                                std::collections::hash_map::Entry::Vacant(e) => {
                                    e.insert(head_row);
                                }
                                std::collections::hash_map::Entry::Occupied(e) => {
                                    shard_updates.push((head_row, *e.get()));
                                }
                            }
                        }
                    }
                    shard_updates
                })
                .collect()
        });
        for shard_updates in updates {
            for (row, min_row) in shard_updates {
                debug_assert!(min_row < row);
                first[row as usize] = min_row;
            }
        }
        let mut firsts = Vec::with_capacity(n / 4);
        let mut slot = Vec::with_capacity(n);
        for row_idx in 0..n {
            let row = row_idx as u32;
            let f = first[row_idx];
            if f == row {
                let at = firsts.len() as u32;
                firsts.push(row);
                slot.push(at);
            } else {
                // Run-heads already hold the global minimum, so one hop suffices.
                let root = first[f as usize];
                debug_assert_eq!(first[root as usize], root);
                first[row_idx] = root;
                slot.push(u32::MAX);
            }
        }
        Repeats {
            first,
            firsts,
            slot,
        }
    }

    /// Decode the first row of every group, then every other row of a group
    /// whose first row was not clean, and gather each row's columns.
    fn decode(
        mut self,
        vins: &[&str],
        years: Option<&[Option<i32>]>,
        metas: &[IdMeta],
        now_micros: i64,
        dictionary: bool,
    ) -> Result<Decoded, ArrowError> {
        const PICK_PAR_THRESHOLD: usize = 16_384;
        const RUNS_PAR_CHUNK: usize = 32_768;
        let n = self.first.len();
        let pick = |rows: &[u32]| -> (Vec<&str>, Option<Vec<Option<i32>>>) {
            if rows.len() >= PICK_PAR_THRESHOLD {
                use rayon::prelude::*;
                let mut out_vins: Vec<&str> = vec![""; rows.len()];
                let out_years = if let Some(ys) = years {
                    let mut buf: Vec<Option<i32>> = vec![None; rows.len()];
                    crate::install_batch_work(|| {
                        out_vins
                            .par_chunks_mut(PICK_PAR_THRESHOLD)
                            .zip(buf.par_chunks_mut(PICK_PAR_THRESHOLD))
                            .zip(rows.par_chunks(PICK_PAR_THRESHOLD))
                            .for_each(|((dv, dy), rs)| {
                                for ((dst_v, dst_y), &r) in
                                    dv.iter_mut().zip(dy.iter_mut()).zip(rs.iter())
                                {
                                    let r = r as usize;
                                    *dst_v = vins[r];
                                    *dst_y = ys.get(r).copied().flatten();
                                }
                            });
                    });
                    Some(buf)
                } else {
                    crate::install_batch_work(|| {
                        out_vins
                            .par_chunks_mut(PICK_PAR_THRESHOLD)
                            .zip(rows.par_chunks(PICK_PAR_THRESHOLD))
                            .for_each(|(dv, rs)| {
                                for (dst_v, &r) in dv.iter_mut().zip(rs.iter()) {
                                    *dst_v = vins[r as usize];
                                }
                            });
                    });
                    None
                };
                (out_vins, out_years)
            } else {
                let out_vins: Vec<&str> = rows.iter().map(|&r| vins[r as usize]).collect();
                let out_years = years.map(|ys| {
                    rows.iter()
                        .map(|&r| ys.get(r as usize).copied().flatten())
                        .collect()
                });
                (out_vins, out_years)
            }
        };
        let (first_vins, first_years) = pick(&self.firsts);
        let ((mut model_year, columns), clean) = decode_rows(
            &first_vins,
            first_years.as_deref(),
            metas,
            now_micros,
            false,
        )?;
        let rest: Vec<u32> = if clean.iter().any(|&c| !c) {
            (0..n as u32)
                .filter(|&row| {
                    let first = self.first[row as usize];
                    first != row && !clean[self.slot[first as usize] as usize]
                })
                .collect()
        } else {
            Vec::new()
        };
        let mut rest_columns: Option<Vec<ArrayRef>> = None;
        if !rest.is_empty() {
            let (rest_vins, rest_years) = pick(&rest);
            let ((rest_year, rc), _) =
                decode_rows(&rest_vins, rest_years.as_deref(), metas, now_micros, false)?;
            for (at, &row) in rest.iter().enumerate() {
                self.slot[row as usize] = (self.firsts.len() + at) as u32;
            }
            model_year.extend(rest_year);
            rest_columns = Some(rc);
        }
        let first_len = columns.first().map_or(0, |c| c.len());
        let rest_len = rest_columns
            .as_ref()
            .and_then(|rc| rc.first())
            .map_or(0, |c| c.len());
        let distinct = first_len + rest_len;
        let (out_model_year, runs) = build_model_year_and_runs_chunked(
            &self.slot,
            &self.first,
            &model_year,
            distinct,
            RUNS_PAR_CHUNK,
        );
        Ok((
            out_model_year,
            Runs {
                runs,
                rows: n,
                distinct,
            }
            .gather_pair(&columns, rest_columns.as_deref(), dictionary),
        ))
    }
}

fn build_runs_chunk(
    slot: &[u32],
    slot_chunk: &[u32],
    first_chunk: &[u32],
    model_year: &[Option<i32>],
    distinct: usize,
    out_year: &mut [Option<i32>],
) -> Vec<(u32, u32)> {
    assert_eq!(slot_chunk.len(), first_chunk.len());
    assert_eq!(slot_chunk.len(), out_year.len());
    let mut local_runs: Vec<(u32, u32)> = Vec::new();
    let mut cur = u32::MAX;
    let mut cur_year: Option<i32> = None;
    let mut run_len = 0u32;
    for i in 0..slot_chunk.len() {
        let mut s = slot_chunk[i];
        if s == u32::MAX {
            s = slot[first_chunk[i] as usize];
        }
        if run_len != 0 && s == cur {
            run_len += 1;
        } else {
            assert!(
                (s as usize) < distinct,
                "run index {s} out of bounds for {distinct} distinct rows"
            );
            if run_len != 0 {
                local_runs.push((cur, run_len));
            }
            cur = s;
            cur_year = model_year[s as usize];
            run_len = 1;
        }
        out_year[i] = cur_year;
    }
    if run_len != 0 {
        local_runs.push((cur, run_len));
    }
    local_runs
}

fn build_model_year_and_runs_chunked(
    slot: &[u32],
    first: &[u32],
    model_year: &[Option<i32>],
    distinct: usize,
    chunk_size: usize,
) -> (Vec<Option<i32>>, Vec<(u32, u32)>) {
    let n = first.len();
    assert_eq!(slot.len(), n);
    if n == 0 {
        return (Vec::new(), Vec::new());
    }
    if n < chunk_size {
        let mut out_model_year = vec![None; n];
        let runs = build_runs_chunk(slot, slot, first, model_year, distinct, &mut out_model_year);
        return (out_model_year, runs);
    }
    use rayon::prelude::*;
    let mut out_model_year = vec![None; n];
    let chunks: Vec<Vec<(u32, u32)>> = crate::install_batch_work(|| {
        out_model_year
            .par_chunks_mut(chunk_size)
            .zip(slot.par_chunks(chunk_size))
            .zip(first.par_chunks(chunk_size))
            .map(|((out_chunk, slot_chunk), first_chunk)| {
                build_runs_chunk(
                    slot,
                    slot_chunk,
                    first_chunk,
                    model_year,
                    distinct,
                    out_chunk,
                )
            })
            .collect()
    });
    let cap: usize = chunks.iter().map(Vec::len).sum();
    let mut runs: Vec<(u32, u32)> = Vec::with_capacity(cap);
    for chunk_runs in chunks {
        let mut iter = chunk_runs.into_iter();
        if let Some(first_run) = iter.next() {
            if let Some(last) = runs.last_mut().filter(|last| last.0 == first_run.0) {
                last.1 += first_run.1;
            } else {
                runs.push(first_run);
            }
            runs.extend(iter);
        }
    }
    (out_model_year, runs)
}

/// A batch's rows as runs of rows copying one decoded row: neighbours in
/// sorted input mostly share a vehicle, so a column is copied a run at a
/// time rather than a row at a time.
struct Runs {
    /// `(decoded row, rows)` in output order.
    runs: Vec<(u32, u32)>,
    rows: usize,
    distinct: usize,
}

impl Runs {
    /// Every column's rows, in output order.
    #[cfg(test)]
    fn gather(&self, columns: &[ArrayRef], dictionary: bool) -> Vec<ArrayRef> {
        self.gather_pair(columns, None, dictionary)
    }

    /// Every column's rows, in output order, indexing `columns` for slots
    /// `< first_len` and `rest_columns` (when present) for slots `>= first_len`
    /// without concatenating first. All-null columns share one set of zero
    /// buffers (skipping allocation and run iteration for ~two thirds of a wide
    /// schema). Active columns fuse exact UTF-8 byte counting, buffer
    /// allocation, and run filling into a single parallel pass (avoiding a
    /// separate `utf8_count_bytes` barrier), scheduled using an O(1) work-size
    /// estimate. When `decode_arrays` runs on `batch_pool`, the outer install
    /// collapses all nested `install_batch_work` barriers into one.
    fn gather_pair(
        &self,
        columns: &[ArrayRef],
        rest_columns: Option<&[ArrayRef]>,
        dictionary: bool,
    ) -> Vec<ArrayRef> {
        use rayon::prelude::*;
        assert!(
            rest_columns.is_none_or(|rc| rc.len() == columns.len()),
            "rest_columns length must match columns length"
        );
        let first_len = columns.first().map_or(0, |c| c.len());
        let rest_len = rest_columns
            .and_then(|rc| rc.first())
            .map_or(0, |c| c.len());
        let decoded_rows = first_len + rest_len;
        let dict_dt = DataType::Dictionary(Box::new(DataType::Int32), Box::new(DataType::Utf8));
        let mut null_templates: Option<NullTemplates> = None;
        let mut const_str_owners: [(&str, usize); 32] = [("", 0); 32];
        let mut const_str_len = 0usize;
        let mut const_i64_owners: [(u64, usize); 16] = [(0, 0); 16];
        let mut const_i64_len = 0usize;
        let mut const_f64_owners: [(u64, usize); 16] = [(0, 0); 16];
        let mut const_f64_len = 0usize;
        let mut const_followers: Vec<(usize, usize)> = Vec::new();
        struct ActiveCol<'a> {
            ci: usize,
            has_nulls: bool,
            est_work_bytes: usize,
            known_utf8_bytes: Option<u64>,
            known_const_str: Option<&'a str>,
            known_const_bits: Option<u64>,
        }
        let mut out: Vec<Option<ArrayRef>> = vec![None; columns.len()];
        let mut active: Vec<ActiveCol<'_>> = Vec::with_capacity(columns.len());
        let mut need_utf8_count = false;
        for (ci, column) in columns.iter().enumerate() {
            let rest = rest_columns.map(|rc| &rc[ci]);
            let total_nulls = column.null_count() + rest.map_or(0, |b| b.null_count());
            if column.null_count() == column.len() && rest.is_none_or(|b| b.null_count() == b.len())
            {
                let templates = null_templates.get_or_insert_with(|| NullTemplates::new(self.rows));
                let dt = if dictionary && column.data_type() == &DataType::Utf8 {
                    &dict_dt
                } else {
                    column.data_type()
                };
                out[ci] = Some(templates.array(dt));
                continue;
            }
            let mut known_const_str = None;
            let mut known_const_bits = None;
            if !dictionary {
                match column.data_type() {
                    DataType::Utf8 => {
                        if let Some(val) =
                            constant_string_value(column.as_string::<i32>()).filter(|&v| {
                                rest.is_none_or(|b| {
                                    constant_string_value(b.as_string::<i32>()) == Some(v)
                                })
                            })
                        {
                            if let Some(&(_, owner)) = const_str_owners[..const_str_len]
                                .iter()
                                .find(|&&(v, _)| v == val)
                            {
                                const_followers.push((ci, owner));
                                continue;
                            }
                            if const_str_len < const_str_owners.len() {
                                const_str_owners[const_str_len] = (val, ci);
                                const_str_len += 1;
                            }
                            known_const_str = Some(val);
                        }
                    }
                    DataType::Int64 => {
                        if let Some(bits) = constant_i64_bits(
                            column.as_primitive::<arrow_array::types::Int64Type>(),
                        )
                        .filter(|&bits| {
                            rest.is_none_or(|b| {
                                constant_i64_bits(b.as_primitive::<arrow_array::types::Int64Type>())
                                    == Some(bits)
                            })
                        }) {
                            if let Some(&(_, owner)) = const_i64_owners[..const_i64_len]
                                .iter()
                                .find(|&&(b, _)| b == bits)
                            {
                                const_followers.push((ci, owner));
                                continue;
                            }
                            if const_i64_len < const_i64_owners.len() {
                                const_i64_owners[const_i64_len] = (bits, ci);
                                const_i64_len += 1;
                            }
                            known_const_bits = Some(bits);
                        }
                    }
                    DataType::Float64 => {
                        if let Some(bits) = constant_f64_bits(
                            column.as_primitive::<arrow_array::types::Float64Type>(),
                        )
                        .filter(|&bits| {
                            rest.is_none_or(|b| {
                                constant_f64_bits(
                                    b.as_primitive::<arrow_array::types::Float64Type>(),
                                ) == Some(bits)
                            })
                        }) {
                            if let Some(&(_, owner)) = const_f64_owners[..const_f64_len]
                                .iter()
                                .find(|&&(b, _)| b == bits)
                            {
                                const_followers.push((ci, owner));
                                continue;
                            }
                            if const_f64_len < const_f64_owners.len() {
                                const_f64_owners[const_f64_len] = (bits, ci);
                                const_f64_len += 1;
                            }
                            known_const_bits = Some(bits);
                        }
                    }
                    _ => {}
                }
            }
            let (est_work_bytes, known_utf8_bytes) = if let Some(val) = known_const_str {
                let bytes = val
                    .len()
                    .checked_mul(self.rows)
                    .expect("a decoded text column holds over 2 GiB in one batch")
                    as u64;
                let est = (bytes.min(usize::MAX as u64) as usize)
                    .saturating_add(self.rows.saturating_add(1).saturating_mul(4));
                (est, Some(bytes))
            } else if !dictionary && column.data_type() == &DataType::Utf8 {
                need_utf8_count = true;
                let est = estimate_utf8_work_bytes(
                    column.as_string::<i32>(),
                    rest.map(|r| r.as_string::<i32>()),
                    self.rows,
                    decoded_rows,
                );
                (est, None)
            } else if dictionary && column.data_type() == &DataType::Utf8 {
                (self.rows.saturating_mul(4), Some(0))
            } else {
                (self.rows.saturating_mul(8), Some(0))
            };
            active.push(ActiveCol {
                ci,
                has_nulls: total_nulls > 0,
                est_work_bytes,
                known_utf8_bytes,
                known_const_str,
                known_const_bits,
            });
        }
        if !active.is_empty() {
            let counts: Vec<u32> = if need_utf8_count {
                let mut c = vec![0u32; decoded_rows];
                for &(s, n) in &self.runs {
                    c[s as usize] += n;
                }
                c
            } else {
                Vec::new()
            };
            // Sort descending by estimated work bytes and snake-stripe into
            // contiguous buckets so Rayon's binary split balances heavy string
            // columns evenly across workers instead of packing them left.
            active.sort_unstable_by_key(|item| std::cmp::Reverse(item.est_work_bytes));
            let buckets = crate::install_batch_work(rayon::current_num_threads)
                .clamp(1, 16)
                .min(active.len());
            if buckets > 1 {
                let mut striped: Vec<Vec<ActiveCol<'_>>> = (0..buckets)
                    .map(|_| Vec::with_capacity(active.len().div_ceil(buckets)))
                    .collect();
                for (rank, item) in active.into_iter().enumerate() {
                    let stripe = rank / buckets;
                    let col = rank % buckets;
                    let b = if stripe % 2 == 0 {
                        col
                    } else {
                        buckets - 1 - col
                    };
                    striped[b].push(item);
                }
                active = striped.into_iter().flatten().collect();
            }
            let filled: Vec<(usize, ArrayRef)> = crate::install_batch_work(|| {
                active
                    .into_par_iter()
                    .map(|item| {
                        let col = &columns[item.ci];
                        let rest = rest_columns.map(|rc| &rc[item.ci]);
                        let (utf8_bytes, no_empty_valid) = match item.known_utf8_bytes {
                            Some(bytes) => (bytes, false),
                            None => {
                                let (mut bytes, mut no_empty) =
                                    utf8_count_bytes(col.as_string::<i32>(), &counts[..first_len]);
                                if let Some(r) = rest {
                                    let (rb, r_no_empty) = utf8_count_bytes(
                                        r.as_string::<i32>(),
                                        &counts[first_len..],
                                    );
                                    bytes += rb;
                                    no_empty &= r_no_empty;
                                }
                                (bytes, no_empty)
                            }
                        };
                        let space = self.space(col, item.has_nulls, utf8_bytes, dictionary);
                        (
                            item.ci,
                            self.fill(
                                col,
                                rest,
                                space,
                                item.known_const_str,
                                item.known_const_bits,
                                no_empty_valid,
                            ),
                        )
                    })
                    .collect()
            });
            for (ci, array) in filled {
                out[ci] = Some(array);
            }
        }
        for (follower, owner) in const_followers {
            let shared = Arc::clone(out[owner].as_ref().expect("constant owner was gathered"));
            out[follower] = Some(shared);
        }
        out.into_iter()
            .map(|col| col.expect("every column is gathered"))
            .collect()
    }

    fn space(
        &self,
        column: &ArrayRef,
        has_nulls: bool,
        utf8_bytes: u64,
        dictionary: bool,
    ) -> Space {
        let nulls = has_nulls.then(|| vec![0u8; self.rows.div_ceil(8)]);
        let values = match column.data_type() {
            DataType::Utf8 if dictionary => Values::Dict(Vec::with_capacity(self.rows)),
            DataType::Utf8 => {
                // As a `StringBuilder` would, refuse what `i32` offsets cannot hold.
                let bytes = usize::try_from(
                    i32::try_from(utf8_bytes)
                        .expect("a decoded text column holds over 2 GiB in one batch"),
                )
                .expect("non-negative i32 fits in usize");
                Values::Str(Vec::with_capacity(bytes), Vec::with_capacity(self.rows + 1))
            }
            DataType::Int64 => Values::Int(Vec::with_capacity(self.rows)),
            DataType::Float64 => Values::Float(Vec::with_capacity(self.rows)),
            other => unreachable!("decoded columns are text or numbers, not {other}"),
        };
        Space { values, nulls }
    }

    fn fill(
        &self,
        column: &ArrayRef,
        rest: Option<&ArrayRef>,
        space: Space,
        known_const_str: Option<&str>,
        known_const_bits: Option<u64>,
        no_empty_valid: bool,
    ) -> ArrayRef {
        use arrow_array::types::{Float64Type, Int64Type};
        let first_len = column.len();
        assert_eq!(first_len + rest.map_or(0, |b| b.len()), self.distinct);
        match space.values {
            Values::Str(values, ends) => Arc::new(self.strings(
                column.as_string::<i32>(),
                rest.map(|b| b.as_string::<i32>()),
                values,
                ends,
                space.nulls,
                known_const_str,
                no_empty_valid,
            )),
            Values::Dict(keys) => Arc::new(self.dict_strings(
                column.as_string::<i32>(),
                rest.map(|b| b.as_string::<i32>()),
                keys,
                space.nulls,
            )),
            Values::Int(values) => {
                let a = column.as_primitive::<Int64Type>();
                let b = rest.map(|r| r.as_primitive::<Int64Type>());
                // SAFETY: `i64` and `u64` share size, alignment, and full bit validity.
                let src_a = unsafe {
                    std::slice::from_raw_parts(a.values().as_ptr().cast::<u64>(), a.len())
                };
                let rest_u64 = b.map(|r| {
                    let s = unsafe {
                        std::slice::from_raw_parts(r.values().as_ptr().cast::<u64>(), r.len())
                    };
                    (s, r.nulls())
                });
                let (buf, nulls) = self.primitives_u64(
                    src_a,
                    a.nulls(),
                    rest_u64,
                    values,
                    space.nulls,
                    known_const_bits,
                );
                Arc::new(arrow_array::Int64Array::new(
                    arrow_buffer::ScalarBuffer::<i64>::new(buf, 0, self.rows),
                    nulls,
                ))
            }
            Values::Float(values) => {
                let a = column.as_primitive::<Float64Type>();
                let b = rest.map(|r| r.as_primitive::<Float64Type>());
                // SAFETY: `f64` and `u64` share size and alignment; every bit pattern is valid in `u64`.
                let src_a = unsafe {
                    std::slice::from_raw_parts(a.values().as_ptr().cast::<u64>(), a.len())
                };
                let rest_u64 = b.map(|r| {
                    let s = unsafe {
                        std::slice::from_raw_parts(r.values().as_ptr().cast::<u64>(), r.len())
                    };
                    (s, r.nulls())
                });
                let (buf, nulls) = self.primitives_u64(
                    src_a,
                    a.nulls(),
                    rest_u64,
                    values,
                    space.nulls,
                    known_const_bits,
                );
                Arc::new(arrow_array::Float64Array::new(
                    arrow_buffer::ScalarBuffer::<f64>::new(buf, 0, self.rows),
                    nulls,
                ))
            }
        }
    }

    #[inline(never)]
    fn dict_strings(
        &self,
        column: &arrow_array::StringArray,
        rest: Option<&arrow_array::StringArray>,
        mut keys: Vec<i32>,
        dst_nulls: Option<Vec<u8>>,
    ) -> arrow_array::DictionaryArray<arrow_array::types::Int32Type> {
        let first_len = column.len();
        assert_eq!(first_len + rest.map_or(0, |b| b.len()), self.distinct);
        let mut dict = HashMap::<&str, i32, crate::hash::FxBuildHasher>::with_capacity_and_hasher(
            self.distinct.min(64),
            Default::default(),
        );
        let mut dict_values = Vec::<u8>::new();
        let mut dict_offsets = Vec::<i32>::with_capacity(self.distinct.min(64) + 1);
        dict_offsets.push(0);
        let mut remap = Vec::<i32>::with_capacity(self.distinct);
        for arr in [Some(column), rest].into_iter().flatten() {
            let nulls = dst_nulls.as_ref().and_then(|_| arr.nulls());
            for s in 0..arr.len() {
                if nulls.is_some_and(|n| !n.is_valid(s)) {
                    remap.push(0);
                    continue;
                }
                let val = arr.value(s);
                let key = match dict.entry(val) {
                    std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let k = i32::try_from(dict_offsets.len() - 1)
                            .expect("a decoded dictionary column exceeds i32::MAX unique values");
                        dict_values.extend_from_slice(val.as_bytes());
                        let next_off = i32::try_from(dict_values.len())
                            .expect("a decoded dictionary column holds over 2 GiB of unique text");
                        dict_offsets.push(next_off);
                        *entry.insert(k)
                    }
                };
                remap.push(key);
            }
        }
        // SAFETY: `dict_offsets` starts at 0 and grows monotonically by valid
        // UTF-8 byte lengths from `column` (and `rest`).
        let values: ArrayRef = Arc::new(unsafe {
            arrow_array::StringArray::new_unchecked(
                arrow_buffer::OffsetBuffer::new_unchecked(dict_offsets.into()),
                dict_values.into(),
                None,
            )
        });
        if dst_nulls.is_none() && values.len() == 1 {
            keys.resize(self.rows, 0);
            let key_arr = Int32Array::new(keys.into(), None);
            // SAFETY: every key is 0 and `values` has length 1.
            return unsafe { arrow_array::DictionaryArray::new_unchecked(key_arr, values) };
        }
        assert!(keys.capacity() >= self.rows);
        assert_eq!(remap.len(), self.distinct);
        // SAFETY: `Runs::space` reserved `self.rows` slots in `keys` and
        // `self.rows.div_ceil(8)` bytes in `dst_nulls`. `Repeats::decode` validated
        // every `s < self.distinct == remap.len()`.
        unsafe {
            let k_base = keys.as_mut_ptr();
            let mut pos = 0usize;
            let nulls = if let Some(mut bits) = dst_nulls {
                assert!(bits.len() >= self.rows.div_ceil(8));
                let nulls_a = column.nulls();
                let nulls_b = rest.and_then(|b| b.nulls());
                let bits_ptr = bits.as_mut_ptr();
                let mut valid_count = 0usize;
                for &(s, n) in &self.runs {
                    let s = s as usize;
                    let count = n as usize;
                    let is_valid = if s < first_len {
                        nulls_a.is_none_or(|m| m.is_valid(s))
                    } else {
                        nulls_b.is_none_or(|m| m.is_valid(s - first_len))
                    };
                    if is_valid {
                        set_bits_unchecked(bits_ptr, pos, count);
                        valid_count += count;
                    }
                    let key = *remap.get_unchecked(s);
                    if count == 1 {
                        *k_base.add(pos) = key;
                    } else {
                        crate::simd::fill_linear_i32(k_base.add(pos), key, 0, count);
                    }
                    pos += count;
                }
                debug_assert_eq!(pos, self.rows);
                Some(arrow_buffer::NullBuffer::new_unchecked(
                    arrow_buffer::BooleanBuffer::new(
                        arrow_buffer::Buffer::from_vec(bits),
                        0,
                        self.rows,
                    ),
                    self.rows - valid_count,
                ))
            } else {
                for &(s, n) in &self.runs {
                    let s = s as usize;
                    let count = n as usize;
                    let key = *remap.get_unchecked(s);
                    if count == 1 {
                        *k_base.add(pos) = key;
                    } else {
                        crate::simd::fill_linear_i32(k_base.add(pos), key, 0, count);
                    }
                    pos += count;
                }
                debug_assert_eq!(pos, self.rows);
                None
            };
            keys.set_len(pos);
            let key_arr = Int32Array::new(keys.into(), nulls);
            arrow_array::DictionaryArray::new_unchecked(key_arr, values)
        }
    }

    #[inline(never)]
    fn primitives_u64(
        &self,
        src_a: &[u64],
        nulls_a: Option<&arrow_buffer::NullBuffer>,
        rest: Option<(&[u64], Option<&arrow_buffer::NullBuffer>)>,
        mut values: Vec<u64>,
        dst_nulls: Option<Vec<u8>>,
        known_const_bits: Option<u64>,
    ) -> (arrow_buffer::Buffer, Option<arrow_buffer::NullBuffer>) {
        let first_len = src_a.len();
        let rest_len = rest.map_or(0, |(b, _)| b.len());
        assert_eq!(first_len + rest_len, self.distinct);
        assert!(values.capacity() >= self.rows);
        if let Some(bits) = known_const_bits {
            debug_assert!(dst_nulls.is_none());
            values.resize(self.rows, bits);
            return (arrow_buffer::Buffer::from_vec(values), None);
        }
        let (src_b, nulls_b) = rest.unwrap_or((src_a, nulls_a));
        let has_rest = rest.is_some();
        // SAFETY: `Runs::space` reserved `self.rows` slots in `values` and
        // `self.rows.div_ceil(8)` bytes in `dst_nulls`. Every `s < self.distinct`,
        // and run lengths sum to `self.rows`.
        let nulls = unsafe {
            match (dst_nulls, has_rest) {
                (Some(mut bits), false) => {
                    assert!(bits.len() >= self.rows.div_ceil(8));
                    let valid_count = fill_u64_runs::<true, false>(
                        &self.runs,
                        first_len,
                        src_a,
                        nulls_a,
                        src_b,
                        nulls_b,
                        self.rows,
                        &mut values,
                        &mut bits,
                    );
                    Some(arrow_buffer::NullBuffer::new_unchecked(
                        arrow_buffer::BooleanBuffer::new(
                            arrow_buffer::Buffer::from_vec(bits),
                            0,
                            self.rows,
                        ),
                        self.rows - valid_count,
                    ))
                }
                (Some(mut bits), true) => {
                    assert!(bits.len() >= self.rows.div_ceil(8));
                    let valid_count = fill_u64_runs::<true, true>(
                        &self.runs,
                        first_len,
                        src_a,
                        nulls_a,
                        src_b,
                        nulls_b,
                        self.rows,
                        &mut values,
                        &mut bits,
                    );
                    Some(arrow_buffer::NullBuffer::new_unchecked(
                        arrow_buffer::BooleanBuffer::new(
                            arrow_buffer::Buffer::from_vec(bits),
                            0,
                            self.rows,
                        ),
                        self.rows - valid_count,
                    ))
                }
                (None, false) => {
                    fill_u64_runs::<false, false>(
                        &self.runs,
                        first_len,
                        src_a,
                        nulls_a,
                        src_b,
                        nulls_b,
                        self.rows,
                        &mut values,
                        &mut [],
                    );
                    None
                }
                (None, true) => {
                    fill_u64_runs::<false, true>(
                        &self.runs,
                        first_len,
                        src_a,
                        nulls_a,
                        src_b,
                        nulls_b,
                        self.rows,
                        &mut values,
                        &mut [],
                    );
                    None
                }
            }
        };
        (arrow_buffer::Buffer::from_vec(values), nulls)
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn strings(
        &self,
        column: &arrow_array::StringArray,
        rest: Option<&arrow_array::StringArray>,
        mut values: Vec<u8>,
        mut ends: Vec<i32>,
        dst_nulls: Option<Vec<u8>>,
        known_const_str: Option<&str>,
        no_empty_valid: bool,
    ) -> arrow_array::StringArray {
        let first_len = column.len();
        assert_eq!(first_len + rest.map_or(0, |b| b.len()), self.distinct);
        let off_a = column.value_offsets();
        assert!(off_a.len() > first_len);
        let src_a = column.values().as_slice();
        let nulls_a = column.nulls();
        ends.push(0);
        // Fast path: a non-null constant string column (common for defaults like
        // "Not Applicable") fills values and offsets in one pass instead of per run.
        // Reuses the constant check performed by `Runs::gather_pair` to avoid scanning twice.
        if let Some(val) = known_const_str {
            debug_assert!(dst_nulls.is_none());
            let first = val.as_bytes();
            fill_repeated_bytes(&mut values, first, self.rows);
            fill_linear_offsets(&mut ends, 0, first.len() as i32, self.rows);
            // SAFETY: every row holds a copy of `first`, valid UTF-8, and
            // `ends` marks each copy's exact end.
            return unsafe {
                arrow_array::StringArray::new_unchecked(
                    arrow_buffer::OffsetBuffer::new_unchecked(ends.into()),
                    values.into(),
                    None,
                )
            };
        }
        let total_bytes = values.capacity();
        assert!(ends.capacity() > self.rows);
        let (off_b, src_b, nulls_b) = match rest {
            Some(b) => {
                assert!(b.value_offsets().len() > b.len());
                (b.value_offsets(), b.values().as_slice(), b.nulls())
            }
            None => (off_a, src_a, nulls_a),
        };
        let has_rest = rest.is_some();
        // SAFETY: `Runs::space` reserved exact capacity for `values` (`bytes`),
        // `ends` (`self.rows + 1`), and `dst_nulls` (`self.rows.div_ceil(8)`).
        // Every `s < self.distinct`, and we asserted offsets cover both slices.
        unsafe {
            let nulls = match (dst_nulls, has_rest, no_empty_valid) {
                (Some(mut bits), false, true) => {
                    assert!(bits.len() >= self.rows.div_ceil(8));
                    let valid_count = fill_string_runs::<true, false, true>(
                        &self.runs,
                        first_len,
                        off_a,
                        src_a,
                        nulls_a,
                        off_b,
                        src_b,
                        nulls_b,
                        self.rows,
                        total_bytes,
                        &mut values,
                        &mut ends,
                        &mut bits,
                    );
                    Some(arrow_buffer::NullBuffer::new_unchecked(
                        arrow_buffer::BooleanBuffer::new(
                            arrow_buffer::Buffer::from_vec(bits),
                            0,
                            self.rows,
                        ),
                        self.rows - valid_count,
                    ))
                }
                (Some(mut bits), true, true) => {
                    assert!(bits.len() >= self.rows.div_ceil(8));
                    let valid_count = fill_string_runs::<true, true, true>(
                        &self.runs,
                        first_len,
                        off_a,
                        src_a,
                        nulls_a,
                        off_b,
                        src_b,
                        nulls_b,
                        self.rows,
                        total_bytes,
                        &mut values,
                        &mut ends,
                        &mut bits,
                    );
                    Some(arrow_buffer::NullBuffer::new_unchecked(
                        arrow_buffer::BooleanBuffer::new(
                            arrow_buffer::Buffer::from_vec(bits),
                            0,
                            self.rows,
                        ),
                        self.rows - valid_count,
                    ))
                }
                (Some(mut bits), false, false) => {
                    assert!(bits.len() >= self.rows.div_ceil(8));
                    let valid_count = fill_string_runs::<true, false, false>(
                        &self.runs,
                        first_len,
                        off_a,
                        src_a,
                        nulls_a,
                        off_b,
                        src_b,
                        nulls_b,
                        self.rows,
                        total_bytes,
                        &mut values,
                        &mut ends,
                        &mut bits,
                    );
                    Some(arrow_buffer::NullBuffer::new_unchecked(
                        arrow_buffer::BooleanBuffer::new(
                            arrow_buffer::Buffer::from_vec(bits),
                            0,
                            self.rows,
                        ),
                        self.rows - valid_count,
                    ))
                }
                (Some(mut bits), true, false) => {
                    assert!(bits.len() >= self.rows.div_ceil(8));
                    let valid_count = fill_string_runs::<true, true, false>(
                        &self.runs,
                        first_len,
                        off_a,
                        src_a,
                        nulls_a,
                        off_b,
                        src_b,
                        nulls_b,
                        self.rows,
                        total_bytes,
                        &mut values,
                        &mut ends,
                        &mut bits,
                    );
                    Some(arrow_buffer::NullBuffer::new_unchecked(
                        arrow_buffer::BooleanBuffer::new(
                            arrow_buffer::Buffer::from_vec(bits),
                            0,
                            self.rows,
                        ),
                        self.rows - valid_count,
                    ))
                }
                (None, false, _) => {
                    fill_string_runs::<false, false, false>(
                        &self.runs,
                        first_len,
                        off_a,
                        src_a,
                        nulls_a,
                        off_b,
                        src_b,
                        nulls_b,
                        self.rows,
                        total_bytes,
                        &mut values,
                        &mut ends,
                        &mut [],
                    );
                    None
                }
                (None, true, _) => {
                    fill_string_runs::<false, true, false>(
                        &self.runs,
                        first_len,
                        off_a,
                        src_a,
                        nulls_a,
                        off_b,
                        src_b,
                        nulls_b,
                        self.rows,
                        total_bytes,
                        &mut values,
                        &mut ends,
                        &mut [],
                    );
                    None
                }
            };
            arrow_array::StringArray::new_unchecked(
                arrow_buffer::OffsetBuffer::new_unchecked(ends.into()),
                values.into(),
                nulls,
            )
        }
    }
}

#[inline]
fn utf8_slice_bytes(col: &arrow_array::StringArray) -> u64 {
    let offs = col.value_offsets();
    let len = col.len();
    debug_assert!(offs.len() > len);
    if len == 0 {
        0
    } else {
        u64::from((offs[len] - offs[0]) as u32)
    }
}

#[inline]
fn estimate_utf8_work_bytes(
    first: &arrow_array::StringArray,
    rest: Option<&arrow_array::StringArray>,
    rows: usize,
    decoded_rows: usize,
) -> usize {
    let src_bytes = utf8_slice_bytes(first) + rest.map_or(0, utf8_slice_bytes);
    let est_bytes = if decoded_rows > 0 {
        ((u128::from(src_bytes) * rows as u128) / decoded_rows as u128).min(usize::MAX as u128)
            as usize
    } else {
        0
    };
    est_bytes.saturating_add(rows.saturating_add(1).saturating_mul(4))
}

fn utf8_count_bytes(column: &arrow_array::StringArray, counts: &[u32]) -> (u64, bool) {
    let offs = column.value_offsets();
    let len = counts.len();
    assert!(offs.len() > len);
    let mut bytes = 0u64;
    let Some(nulls) = column.nulls().filter(|n| n.null_count() != 0) else {
        let mut no_empty_valid = true;
        for i in 0..len {
            let span = (offs[i + 1] - offs[i]) as u32;
            if span == 0 {
                no_empty_valid = false;
            }
            bytes += u64::from(span) * u64::from(counts[i]);
        }
        return (bytes, no_empty_valid);
    };
    let n_ptr = nulls.buffer().as_ptr();
    let n_off = nulls.offset();
    let mut no_empty_valid = true;
    for i in 0..len {
        let span = (offs[i + 1] - offs[i]) as u32;
        // SAFETY: `nulls.len() == column.len() >= len`.
        if span == 0 && unsafe { raw_bit_valid(n_ptr, n_off, i) } {
            no_empty_valid = false;
        }
        bytes += u64::from(span) * u64::from(counts[i]);
    }
    (bytes, no_empty_valid)
}

/// Write `count` copies of `val` into `dst`.
///
/// # Safety
/// `count > 0` and `dst` must be writable for at least `count` `u64` elements.
#[inline(always)]
unsafe fn fill_run_u64(mut dst: *mut u64, val: u64, count: usize) {
    debug_assert!(count > 0);
    if count == 1 {
        *dst = val;
    } else if count <= 4 {
        *dst = val;
        *dst.add(1) = val;
        let tail = dst.add(count - 2);
        *tail = val;
        *tail.add(1) = val;
    } else if count <= 8 {
        *dst = val;
        *dst.add(1) = val;
        *dst.add(2) = val;
        *dst.add(3) = val;
        let tail = dst.add(count - 4);
        *tail = val;
        *tail.add(1) = val;
        *tail.add(2) = val;
        *tail.add(3) = val;
    } else {
        let end = dst.add(count);
        let unroll_end = dst.add(count & !3);
        while dst < unroll_end {
            *dst = val;
            *dst.add(1) = val;
            *dst.add(2) = val;
            *dst.add(3) = val;
            dst = dst.add(4);
        }
        while dst < end {
            *dst = val;
            dst = dst.add(1);
        }
    }
}

/// Fill 64-bit primitive run values and optional validity bits from one slice
/// (or two slices when `HAS_REST` is true) in a single pass.
///
/// # Safety
/// `values.capacity() >= rows`, `bits.len() >= rows.div_ceil(8)` when
/// `HAS_NULLS`, `src_a.len() >= first_len`, `src_b.len() >= rest_len` when
/// `HAS_REST`, and every `s < first_len + rest_len` with run lengths summing
/// to `rows`.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
unsafe fn fill_u64_runs<const HAS_NULLS: bool, const HAS_REST: bool>(
    runs: &[(u32, u32)],
    first_len: usize,
    src_a: &[u64],
    nulls_a: Option<&arrow_buffer::NullBuffer>,
    src_b: &[u64],
    nulls_b: Option<&arrow_buffer::NullBuffer>,
    rows: usize,
    values: &mut Vec<u64>,
    bits: &mut [u8],
) -> usize {
    let v_base = values.as_mut_ptr();
    let mut pos = 0usize;
    let bits_ptr = bits.as_mut_ptr();
    let mut valid_count = 0usize;
    let mut pending_byte = 0u8;
    let mut pending_idx = 0usize;
    let (na_ptr, na_off) = if HAS_NULLS {
        match nulls_a.filter(|m| m.null_count() != 0) {
            Some(m) => {
                assert!(m.len() >= first_len);
                (m.buffer().as_ptr(), m.offset())
            }
            None => (std::ptr::null(), 0),
        }
    } else {
        (std::ptr::null(), 0)
    };
    let (nb_ptr, nb_off) = if HAS_NULLS && HAS_REST {
        match nulls_b.filter(|m| m.null_count() != 0) {
            Some(m) => {
                assert!(m.len() >= src_b.len());
                (m.buffer().as_ptr(), m.offset())
            }
            None => (std::ptr::null(), 0),
        }
    } else {
        (std::ptr::null(), 0)
    };
    for &(s, n) in runs {
        let s = s as usize;
        let count = n as usize;
        debug_assert!(count > 0);
        let (val, valid) = if HAS_REST && s >= first_len {
            let rs = s - first_len;
            let valid = if HAS_NULLS && !nb_ptr.is_null() {
                raw_bit_valid(nb_ptr, nb_off, rs)
            } else {
                true
            };
            (*src_b.get_unchecked(rs), valid)
        } else {
            let valid = if HAS_NULLS && !na_ptr.is_null() {
                raw_bit_valid(na_ptr, na_off, s)
            } else {
                true
            };
            (*src_a.get_unchecked(s), valid)
        };
        if HAS_NULLS && valid {
            debug_assert!(pos + count <= rows);
            let byte_idx = pos >> 3;
            let bit_off = pos & 7;
            if byte_idx != pending_idx {
                if pending_byte != 0 {
                    debug_assert!(pending_idx < bits.len());
                    *bits_ptr.add(pending_idx) = pending_byte;
                }
                pending_idx = byte_idx;
                pending_byte = 0;
            }
            if bit_off + count <= 8 {
                let mask = (((1u16 << count) - 1) as u8) << bit_off;
                pending_byte |= mask;
            } else {
                let take = 8 - bit_off;
                pending_byte |= (((1u16 << take) - 1) as u8) << bit_off;
                debug_assert!(pending_idx < bits.len());
                *bits_ptr.add(pending_idx) = pending_byte;
                let rem = count - take;
                let next_byte = (pos + take) >> 3;
                let full_bytes = rem >> 3;
                if full_bytes != 0 {
                    set_all_ones_aligned(bits_ptr.add(next_byte), full_bytes);
                }
                let tail = rem & 7;
                pending_idx = next_byte + full_bytes;
                pending_byte = ((1u16 << tail) - 1) as u8;
            }
            valid_count += count;
        }
        debug_assert!(pos + count <= rows);
        fill_run_u64(v_base.add(pos), val, count);
        pos += count;
    }
    if HAS_NULLS && pending_byte != 0 {
        debug_assert!(pending_idx < bits.len());
        *bits_ptr.add(pending_idx) = pending_byte;
    }
    debug_assert_eq!(pos, rows);
    values.set_len(pos);
    valid_count
}

/// Fill string run values, offsets, and optional validity bits from one slice
/// (or two slices when `HAS_REST` is true) without concatenating them first.
///
/// # Safety
/// Same invariants as `Runs::strings`: pre-reserved `values`/`ends`/`bits`,
/// `off_a.len() > first_len`, `off_b.len() > rest_len` when `HAS_REST`, and
/// every `s < first_len + rest_len`.
#[allow(clippy::too_many_arguments)]
#[inline(always)]
unsafe fn fill_string_runs<
    const HAS_NULLS: bool,
    const HAS_REST: bool,
    const NO_EMPTY_VALID: bool,
>(
    runs: &[(u32, u32)],
    first_len: usize,
    off_a: &[i32],
    src_a: &[u8],
    nulls_a: Option<&arrow_buffer::NullBuffer>,
    off_b: &[i32],
    src_b: &[u8],
    nulls_b: Option<&arrow_buffer::NullBuffer>,
    rows: usize,
    total_bytes: usize,
    values: &mut Vec<u8>,
    ends: &mut Vec<i32>,
    bits: &mut [u8],
) -> usize {
    let v_base = values.as_mut_ptr();
    let mut v_pos = 0usize;
    let e_base = ends.as_mut_ptr();
    *e_base = 0;
    let mut e_pos = 1usize;
    let bits_ptr = bits.as_mut_ptr();
    let mut valid_count = 0usize;
    let mut pending_byte = 0u8;
    let mut pending_idx = 0usize;
    let (na_ptr, na_off) = if HAS_NULLS && !NO_EMPTY_VALID {
        match nulls_a.filter(|m| m.null_count() != 0) {
            Some(m) => {
                assert!(m.len() >= first_len);
                (m.buffer().as_ptr(), m.offset())
            }
            None => (std::ptr::null(), 0),
        }
    } else {
        (std::ptr::null(), 0)
    };
    let (nb_ptr, nb_off) = if HAS_NULLS && HAS_REST && !NO_EMPTY_VALID {
        match nulls_b.filter(|m| m.null_count() != 0) {
            Some(m) => {
                assert!(m.len() >= off_b.len().saturating_sub(1));
                (m.buffer().as_ptr(), m.offset())
            }
            None => (std::ptr::null(), 0),
        }
    } else {
        (std::ptr::null(), 0)
    };
    for &(s, n) in runs {
        let s = s as usize;
        let count = n as usize;
        debug_assert!(count > 0);
        let (src_ptr, vlen, valid) = if HAS_REST && s >= first_len {
            let rs = s - first_len;
            let lo = *off_b.get_unchecked(rs) as usize;
            let hi = *off_b.get_unchecked(rs + 1) as usize;
            let vlen = hi - lo;
            let valid = if HAS_NULLS {
                if NO_EMPTY_VALID {
                    vlen != 0
                } else if !nb_ptr.is_null() {
                    raw_bit_valid(nb_ptr, nb_off, rs)
                } else {
                    true
                }
            } else {
                true
            };
            (src_b.as_ptr().add(lo), vlen, valid)
        } else {
            let lo = *off_a.get_unchecked(s) as usize;
            let hi = *off_a.get_unchecked(s + 1) as usize;
            let vlen = hi - lo;
            let valid = if HAS_NULLS {
                if NO_EMPTY_VALID {
                    vlen != 0
                } else if !na_ptr.is_null() {
                    raw_bit_valid(na_ptr, na_off, s)
                } else {
                    true
                }
            } else {
                true
            };
            (src_a.as_ptr().add(lo), vlen, valid)
        };
        if HAS_NULLS && valid {
            let bit = e_pos - 1;
            debug_assert!(bit + count <= rows);
            let byte_idx = bit >> 3;
            let bit_off = bit & 7;
            if byte_idx != pending_idx {
                if pending_byte != 0 {
                    debug_assert!(pending_idx < bits.len());
                    *bits_ptr.add(pending_idx) = pending_byte;
                }
                pending_idx = byte_idx;
                pending_byte = 0;
            }
            if bit_off + count <= 8 {
                let mask = (((1u16 << count) - 1) as u8) << bit_off;
                pending_byte |= mask;
            } else {
                let take = 8 - bit_off;
                pending_byte |= (((1u16 << take) - 1) as u8) << bit_off;
                debug_assert!(pending_idx < bits.len());
                *bits_ptr.add(pending_idx) = pending_byte;
                let rem = count - take;
                let next_byte = (bit + take) >> 3;
                let full_bytes = rem >> 3;
                if full_bytes != 0 {
                    set_all_ones_aligned(bits_ptr.add(next_byte), full_bytes);
                }
                let tail = rem & 7;
                pending_idx = next_byte + full_bytes;
                pending_byte = ((1u16 << tail) - 1) as u8;
            }
            valid_count += count;
        }
        debug_assert!(v_pos + vlen * count <= total_bytes);
        debug_assert!(e_pos + count <= rows + 1);
        (v_pos, e_pos) = write_string_run(src_ptr, vlen, count, v_base, v_pos, e_base, e_pos);
    }
    if HAS_NULLS && pending_byte != 0 {
        debug_assert!(pending_idx < bits.len());
        *bits_ptr.add(pending_idx) = pending_byte;
    }
    debug_assert!(v_pos <= total_bytes);
    debug_assert_eq!(e_pos, rows + 1);
    values.set_len(v_pos);
    ends.set_len(e_pos);
    valid_count
}

/// Write a single run of `count` copies of `src[..vlen]` and its `count` end
/// offsets into pre-reserved Arrow value and offset buffers.
///
/// # Safety
/// `count > 0`, `src` must be readable for `vlen` bytes, `v_base.add(*v_pos)`
/// must be writable for `vlen * count` bytes without overlapping `src`, and
/// `e_base.add(*e_pos)` must be writable for `count` `i32` elements.
#[inline(always)]
unsafe fn write_string_run(
    src: *const u8,
    vlen: usize,
    count: usize,
    v_base: *mut u8,
    vp: usize,
    e_base: *mut i32,
    ep: usize,
) -> (usize, usize) {
    debug_assert!(count > 0);
    if vlen == 0 {
        if count == 1 {
            *e_base.add(ep) = vp as i32;
            return (vp, ep + 1);
        }
        crate::simd::fill_linear_i32(e_base.add(ep), vp as i32, 0, count);
        return (vp, ep + count);
    }
    if count == 1 {
        crate::simd::copy_short_nonoverlapping(src, v_base.add(vp), vlen);
        let end = vp + vlen;
        *e_base.add(ep) = end as i32;
        (end, ep + 1)
    } else if count <= 8 && vlen <= 16 {
        let mut dst = v_base.add(vp);
        let mut end = vp;
        if vlen >= 8 {
            let lo = src.cast::<u64>().read_unaligned();
            let hi = src.add(vlen - 8).cast::<u64>().read_unaligned();
            for i in 0..count {
                dst.cast::<u64>().write_unaligned(lo);
                dst.add(vlen - 8).cast::<u64>().write_unaligned(hi);
                dst = dst.add(vlen);
                end += vlen;
                *e_base.add(ep + i) = end as i32;
            }
        } else if vlen >= 4 {
            let lo = src.cast::<u32>().read_unaligned();
            let hi = src.add(vlen - 4).cast::<u32>().read_unaligned();
            for i in 0..count {
                dst.cast::<u32>().write_unaligned(lo);
                dst.add(vlen - 4).cast::<u32>().write_unaligned(hi);
                dst = dst.add(vlen);
                end += vlen;
                *e_base.add(ep + i) = end as i32;
            }
        } else if vlen >= 2 {
            let lo = src.cast::<u16>().read_unaligned();
            let hi = *src.add(vlen - 1);
            for i in 0..count {
                dst.cast::<u16>().write_unaligned(lo);
                *dst.add(vlen - 1) = hi;
                dst = dst.add(vlen);
                end += vlen;
                *e_base.add(ep + i) = end as i32;
            }
        } else {
            let b = *src;
            for i in 0..count {
                *dst = b;
                dst = dst.add(1);
                end += 1;
                *e_base.add(ep + i) = end as i32;
            }
        }
        (end, ep + count)
    } else if count <= 4 && vlen <= 32 {
        debug_assert!(vlen > 16 && vlen <= 32);
        let a = src.cast::<u128>().read_unaligned();
        let b = src.add(vlen - 16).cast::<u128>().read_unaligned();
        let mut dst = v_base.add(vp);
        let mut end = vp;
        for i in 0..count {
            dst.cast::<u128>().write_unaligned(a);
            dst.add(vlen - 16).cast::<u128>().write_unaligned(b);
            dst = dst.add(vlen);
            end += vlen;
            *e_base.add(ep + i) = end as i32;
        }
        (end, ep + count)
    } else {
        let dst = v_base.add(vp);
        let full = vlen * count;
        crate::simd::fill_repeated_bytes_raw(dst, src, vlen, count);
        crate::simd::fill_linear_i32(e_base.add(ep), vp as i32, vlen as i32, count);
        (vp + full, ep + count)
    }
}

fn constant_string_value(column: &arrow_array::StringArray) -> Option<&str> {
    if column.null_count() > 0 || column.is_empty() {
        return None;
    }
    let offsets = column.value_offsets();
    let len = column.len();
    let first_lo = offsets[0] as usize;
    let first_hi = offsets[1] as usize;
    let first_len = first_hi - first_lo;
    let source = column.values().as_slice();
    let total_span = (offsets[len] - offsets[0]) as usize;
    if total_span != first_len.checked_mul(len)? {
        return None;
    }
    if len > 1 && (offsets[2] - offsets[1]) as usize != first_len {
        return None;
    }
    let first = &source[first_lo..first_hi];
    for i in 1..len {
        let lo = offsets[i] as usize;
        let hi = offsets[i + 1] as usize;
        if hi - lo != first_len || &source[lo..hi] != first {
            return None;
        }
    }
    // SAFETY: `StringArray` values are valid UTF-8.
    Some(unsafe { std::str::from_utf8_unchecked(first) })
}

fn constant_i64_bits(column: &arrow_array::Int64Array) -> Option<u64> {
    if column.null_count() > 0 || column.is_empty() {
        return None;
    }
    let values = column.values();
    let first = values[0];
    if values[1..].iter().all(|&v| v == first) {
        Some(first as u64)
    } else {
        None
    }
}

fn constant_f64_bits(column: &arrow_array::Float64Array) -> Option<u64> {
    if column.null_count() > 0 || column.is_empty() {
        return None;
    }
    let values = column.values();
    let first = values[0].to_bits();
    if values[1..].iter().all(|&v| v.to_bits() == first) {
        Some(first)
    } else {
        None
    }
}

fn build_constant_string_array(val: &str, total_rows: usize, dictionary: bool) -> ArrayRef {
    if dictionary {
        let values: ArrayRef = Arc::new(arrow_array::StringArray::from(vec![val]));
        let keys = Int32Array::from(vec![0i32; total_rows]);
        // SAFETY: every key is 0 and `values` has length 1.
        return Arc::new(unsafe {
            arrow_array::DictionaryArray::<arrow_array::types::Int32Type>::new_unchecked(
                keys, values,
            )
        });
    }
    let bytes = val.as_bytes();
    let mut values = Vec::with_capacity(bytes.len().saturating_mul(total_rows));
    let mut ends = Vec::with_capacity(total_rows + 1);
    ends.push(0);
    fill_repeated_bytes(&mut values, bytes, total_rows);
    fill_linear_offsets(&mut ends, 0, bytes.len() as i32, total_rows);
    // SAFETY: every row holds a copy of `val`, valid UTF-8, and `ends` marks
    // each copy's exact end.
    Arc::new(unsafe {
        arrow_array::StringArray::new_unchecked(
            arrow_buffer::OffsetBuffer::new_unchecked(ends.into()),
            values.into(),
            None,
        )
    })
}

/// Read bit `offset + i` from a little-endian Arrow validity bitmap.
///
/// # Safety
/// `ptr` must be readable for at least `(offset + i) / 8 + 1` bytes.
#[inline(always)]
unsafe fn raw_bit_valid(ptr: *const u8, offset: usize, i: usize) -> bool {
    let idx = offset + i;
    (*ptr.add(idx >> 3) >> (idx & 7)) & 1 != 0
}

/// Set `full_bytes` contiguous bytes at `dst` to `0xFF`.
///
/// # Safety
/// `dst` must be writable for at least `full_bytes` bytes.
#[inline(always)]
unsafe fn set_all_ones_aligned(dst: *mut u8, full_bytes: usize) {
    if full_bytes == 8 {
        dst.cast::<u64>().write_unaligned(u64::MAX);
    } else if full_bytes < 8 {
        if full_bytes >= 4 {
            dst.cast::<u32>().write_unaligned(u32::MAX);
            dst.add(full_bytes - 4)
                .cast::<u32>()
                .write_unaligned(u32::MAX);
        } else if full_bytes >= 2 {
            dst.cast::<u16>().write_unaligned(u16::MAX);
            dst.add(full_bytes - 2)
                .cast::<u16>()
                .write_unaligned(u16::MAX);
        } else if full_bytes == 1 {
            *dst = 0xFF;
        }
    } else {
        std::ptr::write_bytes(dst, 0xFF, full_bytes);
    }
}

/// Set `count` bits starting at `bit` in a little-endian Arrow validity bitmap.
///
/// # Safety
/// `ptr` must be writable for at least `(bit + count).div_ceil(8)` bytes.
#[inline]
unsafe fn set_bits_unchecked(ptr: *mut u8, mut bit: usize, mut count: usize) {
    if count == 0 {
        return;
    }
    let head = bit & 7;
    if head != 0 {
        let take = (8 - head).min(count);
        let mask = (((1u16 << take) - 1) as u8) << head;
        *ptr.add(bit >> 3) |= mask;
        bit += take;
        count -= take;
    }
    let full_bytes = count >> 3;
    if full_bytes != 0 {
        set_all_ones_aligned(ptr.add(bit >> 3), full_bytes);
        bit += full_bytes << 3;
        count &= 7;
    }
    if count != 0 {
        let mask = ((1u16 << count) - 1) as u8;
        *ptr.add(bit >> 3) |= mask;
    }
}

/// Set `count` bits starting at `bit` in a little-endian Arrow validity bitmap.
#[inline]
fn set_bits(buf: &mut [u8], bit: usize, count: usize) {
    if count == 0 {
        return;
    }
    assert!((bit + count).div_ceil(8) <= buf.len());
    // SAFETY: asserted `(bit + count).div_ceil(8) <= buf.len()`.
    unsafe { set_bits_unchecked(buf.as_mut_ptr(), bit, count) }
}

/// Append `count` copies of `value` to `values` using SIMD tiling for short
/// values and doubling copies for large fills.
#[inline]
fn fill_repeated_bytes(values: &mut Vec<u8>, value: &[u8], count: usize) {
    let vlen = value.len();
    let full = vlen * count;
    if full == 0 {
        return;
    }
    values.reserve(full);
    let old_len = values.len();
    // SAFETY: `reserve(full)` guarantees `old_len + full <= values.capacity()`,
    // `vlen > 0`, `count > 0`, and `value` does not overlap `values`.
    unsafe {
        let base = values.as_mut_ptr().add(old_len);
        crate::simd::fill_repeated_bytes_raw(base, value.as_ptr(), vlen, count);
        values.set_len(old_len + full);
    }
}

/// Append `start + step`, `start + 2*step`, ..., `start + count*step` to `ends`.
/// Caller must have reserved at least `count` elements in `ends`.
#[inline]
fn fill_linear_offsets(ends: &mut Vec<i32>, start: i32, step: i32, count: usize) {
    let old_len = ends.len();
    debug_assert!(ends.capacity() - old_len >= count);
    // SAFETY: caller reserved at least `count` elements past `old_len`.
    unsafe {
        crate::simd::fill_linear_i32(ends.as_mut_ptr().add(old_len), start, step, count);
        ends.set_len(old_len + count);
    }
}

/// Shared zero buffers for all-null columns of one gathered batch.
struct NullTemplates {
    rows: usize,
    nulls: arrow_buffer::NullBuffer,
    str_offsets: Option<arrow_buffer::OffsetBuffer<i32>>,
    empty_bytes: arrow_buffer::Buffer,
    zero_words: Option<arrow_buffer::Buffer>,
    zero_i32: Option<arrow_buffer::Buffer>,
    empty_utf8: Option<ArrayRef>,
}

impl NullTemplates {
    fn new(rows: usize) -> Self {
        let bits = arrow_buffer::Buffer::from_vec(vec![0u8; rows.div_ceil(8)]);
        let nulls = arrow_buffer::NullBuffer::new(arrow_buffer::BooleanBuffer::new(bits, 0, rows));
        Self {
            rows,
            nulls,
            str_offsets: None,
            empty_bytes: arrow_buffer::Buffer::from_vec(Vec::<u8>::new()),
            zero_words: None,
            zero_i32: None,
            empty_utf8: None,
        }
    }

    fn array(&mut self, dtype: &DataType) -> ArrayRef {
        match dtype {
            DataType::Utf8 => {
                let offsets = self
                    .str_offsets
                    .get_or_insert_with(|| {
                        let buf = arrow_buffer::ScalarBuffer::from(vec![0i32; self.rows + 1]);
                        // SAFETY: all-zero offsets are monotonically non-decreasing.
                        unsafe { arrow_buffer::OffsetBuffer::new_unchecked(buf) }
                    })
                    .clone();
                // SAFETY: all slices are 0..0 (empty UTF-8) and `nulls` has `self.rows` entries.
                Arc::new(unsafe {
                    arrow_array::StringArray::new_unchecked(
                        offsets,
                        self.empty_bytes.clone(),
                        Some(self.nulls.clone()),
                    )
                })
            }
            DataType::Dictionary(k, v) if **k == DataType::Int32 && **v == DataType::Utf8 => {
                let buf = self
                    .zero_i32
                    .get_or_insert_with(|| arrow_buffer::Buffer::from_vec(vec![0i32; self.rows]))
                    .clone();
                let keys = Int32Array::new(
                    arrow_buffer::ScalarBuffer::<i32>::new(buf, 0, self.rows),
                    Some(self.nulls.clone()),
                );
                let values = self
                    .empty_utf8
                    .get_or_insert_with(|| new_empty_array(&DataType::Utf8))
                    .clone();
                // SAFETY: every key in `keys` is null, so an empty dictionary is valid.
                Arc::new(unsafe {
                    arrow_array::DictionaryArray::<arrow_array::types::Int32Type>::new_unchecked(
                        keys, values,
                    )
                })
            }
            DataType::Int64 => {
                let buf = self
                    .zero_words
                    .get_or_insert_with(|| arrow_buffer::Buffer::from_vec(vec![0u64; self.rows]))
                    .clone();
                let values = arrow_buffer::ScalarBuffer::<i64>::new(buf, 0, self.rows);
                Arc::new(arrow_array::Int64Array::new(
                    values,
                    Some(self.nulls.clone()),
                ))
            }
            DataType::Float64 => {
                let buf = self
                    .zero_words
                    .get_or_insert_with(|| arrow_buffer::Buffer::from_vec(vec![0u64; self.rows]))
                    .clone();
                let values = arrow_buffer::ScalarBuffer::<f64>::new(buf, 0, self.rows);
                Arc::new(arrow_array::Float64Array::new(
                    values,
                    Some(self.nulls.clone()),
                ))
            }
            other => unreachable!("decoded columns are text or numbers, not {other}"),
        }
    }
}

/// A gathered column's buffers, allocated to size.
struct Space {
    values: Values,
    nulls: Option<Vec<u8>>,
}

enum Values {
    /// Value bytes and offsets.
    Str(Vec<u8>, Vec<i32>),
    Dict(Vec<i32>),
    Int(Vec<u64>),
    Float(Vec<u64>),
}

/// Encode chunk `StringArray`s directly into one deduplicated
/// `DictionaryArray<Int32Type>` without concatenating flat strings first.
fn chunks_to_dict(
    parts: &[ArrayRef],
    total_rows: usize,
) -> arrow_array::DictionaryArray<arrow_array::types::Int32Type> {
    let any_nulls = parts.iter().any(|p| p.null_count() > 0);
    let mut dict = HashMap::<&str, i32, crate::hash::FxBuildHasher>::with_capacity_and_hasher(
        total_rows.min(64),
        Default::default(),
    );
    let mut dict_values = Vec::<u8>::new();
    let mut dict_offsets = Vec::<i32>::with_capacity(total_rows.min(64) + 1);
    dict_offsets.push(0);
    let mut keys = Vec::<i32>::with_capacity(total_rows);
    let mut dst_nulls = any_nulls.then(|| vec![0u8; total_rows.div_ceil(8)]);
    let mut row = 0usize;
    for part in parts {
        let arr = part.as_string::<i32>();
        let part_nulls = arr.nulls();
        for i in 0..arr.len() {
            if part_nulls.is_some_and(|n| !n.is_valid(i)) {
                keys.push(0);
                row += 1;
                continue;
            }
            if let Some(bits) = &mut dst_nulls {
                bits[row >> 3] |= 1 << (row & 7);
            }
            let val = arr.value(i);
            let key = match dict.entry(val) {
                std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let k = i32::try_from(dict_offsets.len() - 1)
                        .expect("a decoded dictionary column exceeds i32::MAX unique values");
                    dict_values.extend_from_slice(val.as_bytes());
                    let next_off = i32::try_from(dict_values.len())
                        .expect("a decoded dictionary column holds over 2 GiB of unique text");
                    dict_offsets.push(next_off);
                    *entry.insert(k)
                }
            };
            keys.push(key);
            row += 1;
        }
    }
    // SAFETY: `dict_offsets` starts at 0 and grows monotonically by valid UTF-8
    // byte lengths from `parts`, and every non-null key is in `0..dict.len()`.
    unsafe {
        let values: ArrayRef = Arc::new(arrow_array::StringArray::new_unchecked(
            arrow_buffer::OffsetBuffer::new_unchecked(dict_offsets.into()),
            dict_values.into(),
            None,
        ));
        let nulls = dst_nulls.map(|bits| {
            arrow_buffer::NullBuffer::new(arrow_buffer::BooleanBuffer::new(
                arrow_buffer::Buffer::from_vec(bits),
                0,
                total_rows,
            ))
        });
        arrow_array::DictionaryArray::new_unchecked(Int32Array::new(keys.into(), nulls), values)
    }
}

/// Copy `count` validity bits from `src` (starting at bit 0) into zero-filled
/// tail space of `dst` starting at bit `dst_bit`, returning the number of set
/// bits copied.
///
/// # Safety
/// - `src` must be readable for `count.div_ceil(8)` bytes.
/// - `dst` must be writable for `(dst_bit + count).div_ceil(8)` bytes, with all
///   bits at index `>= dst_bit` initially zero.
#[inline]
unsafe fn copy_bits_count_unchecked(
    src: *const u8,
    dst: *mut u8,
    dst_bit: usize,
    count: usize,
) -> usize {
    if count == 0 {
        return 0;
    }
    let full_bytes = count >> 3;
    let rem = count & 7;
    let mut byte_idx = dst_bit >> 3;
    let sh = dst_bit & 7;
    let mut valid = 0usize;
    let mut i = 0usize;
    if sh == 0 {
        if full_bytes != 0 {
            std::ptr::copy_nonoverlapping(src, dst.add(byte_idx), full_bytes);
            while i + 8 <= full_bytes {
                valid += src.add(i).cast::<u64>().read_unaligned().count_ones() as usize;
                i += 8;
            }
            while i < full_bytes {
                valid += (*src.add(i)).count_ones() as usize;
                i += 1;
            }
        }
        if rem != 0 {
            let b = *src.add(full_bytes) & ((1u8 << rem) - 1);
            *dst.add(byte_idx + full_bytes) = b;
            valid += b.count_ones() as usize;
        }
        return valid;
    }
    while i + 8 <= full_bytes {
        let word = src.add(i).cast::<u64>().read_unaligned();
        valid += word.count_ones() as usize;
        let d = dst.add(byte_idx);
        let prev = d.cast::<u64>().read_unaligned();
        d.cast::<u64>().write_unaligned(prev | (word << sh));
        *d.add(8) |= (word >> (64 - sh)) as u8;
        i += 8;
        byte_idx += 8;
    }
    while i < full_bytes {
        let b = *src.add(i);
        valid += b.count_ones() as usize;
        *dst.add(byte_idx) |= b << sh;
        *dst.add(byte_idx + 1) |= b >> (8 - sh);
        i += 1;
        byte_idx += 1;
    }
    if rem != 0 {
        let b = *src.add(full_bytes) & ((1u8 << rem) - 1);
        valid += b.count_ones() as usize;
        *dst.add(byte_idx) |= b << sh;
        if sh + rem > 8 {
            *dst.add(byte_idx + 1) |= b >> (8 - sh);
        }
    }
    valid
}

#[inline(always)]
unsafe fn prefetch_read(ptr: *const u8) {
    #[cfg(target_arch = "aarch64")]
    {
        std::arch::asm!(
            "prfm pldl1keep, [{p}]",
            p = in(reg) ptr,
            options(nostack, readonly, preserves_flags),
        );
    }
    #[cfg(target_arch = "x86_64")]
    {
        std::arch::x86_64::_mm_prefetch::<{ std::arch::x86_64::_MM_HINT_T0 }>(ptr.cast::<i8>());
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64")))]
    {
        let _ = ptr;
    }
}

#[derive(Clone, Copy)]
struct StrOnlyChunkView<'a> {
    vals: *const u8,
    offs: *const i32,
    nulls: *const u8,
    #[cfg(debug_assertions)]
    vals_len: usize,
    #[cfg(debug_assertions)]
    offs_len: usize,
    #[cfg(debug_assertions)]
    nulls_len: usize,
    _marker: std::marker::PhantomData<&'a ()>,
}

impl<'a> StrOnlyChunkView<'a> {
    #[inline(always)]
    fn from_raw(s: &'a RawStringColumn) -> Self {
        Self {
            vals: s.values.as_ptr(),
            offs: s.offsets.as_ptr(),
            nulls: s.nulls.as_deref().map_or(std::ptr::null(), <[u8]>::as_ptr),
            #[cfg(debug_assertions)]
            vals_len: s.values.len(),
            #[cfg(debug_assertions)]
            offs_len: s.offsets.len(),
            #[cfg(debug_assertions)]
            nulls_len: s.nulls.as_deref().map_or(0, <[u8]>::len),
            _marker: std::marker::PhantomData,
        }
    }

    #[inline(always)]
    unsafe fn resolve<const HAS_NULLS: bool>(self, local: usize) -> (bool, *const u8, usize) {
        if HAS_NULLS && !self.nulls.is_null() {
            #[cfg(debug_assertions)]
            debug_assert!((local >> 3) < self.nulls_len);
            if (*self.nulls.add(local >> 3) >> (local & 7)) & 1 == 0 {
                return (false, std::ptr::NonNull::dangling().as_ptr(), 0);
            }
        }
        #[cfg(debug_assertions)]
        debug_assert!(local + 1 < self.offs_len);
        let lo = *self.offs.add(local) as usize;
        let hi = *self.offs.add(local + 1) as usize;
        #[cfg(debug_assertions)]
        debug_assert!(lo <= hi && hi <= self.vals_len);
        (true, self.vals.add(lo), hi - lo)
    }
}

#[derive(Clone, Copy)]
enum StrChunkView<'a> {
    Empty,
    Const(&'a [u8]),
    Str(StrOnlyChunkView<'a>),
}

#[inline(always)]
fn split_chunk_pos<const POW2: bool>(
    pos: usize,
    shift: u32,
    mask: usize,
    chunk_rows: usize,
) -> (usize, usize) {
    if POW2 {
        (pos >> shift, pos & mask)
    } else {
        (pos / chunk_rows, pos % chunk_rows)
    }
}

#[inline(always)]
unsafe fn resolve_str_row<const HAS_NULLS: bool>(
    view: StrChunkView<'_>,
    local: usize,
) -> (bool, *const u8, usize) {
    match view {
        StrChunkView::Const(bytes) => (true, bytes.as_ptr(), bytes.len()),
        StrChunkView::Str(s) => s.resolve::<HAS_NULLS>(local),
        StrChunkView::Empty => {
            debug_assert!(HAS_NULLS, "non-empty Empty chunk when !any_nulls");
            (false, std::ptr::NonNull::dangling().as_ptr(), 0)
        }
    }
}

#[inline(always)]
unsafe fn resolve_str_at<const ALL_STR: bool, const HAS_NULLS: bool>(
    views: &[StrChunkView<'_>],
    str_views: &[StrOnlyChunkView<'_>],
    ci: usize,
    local: usize,
) -> (bool, *const u8, usize) {
    if ALL_STR {
        debug_assert!(ci < str_views.len());
        str_views.get_unchecked(ci).resolve::<HAS_NULLS>(local)
    } else {
        debug_assert!(ci < views.len());
        resolve_str_row::<HAS_NULLS>(*views.get_unchecked(ci), local)
    }
}

#[derive(Clone, Copy)]
struct StrNoNullView<'a> {
    vals: *const u8,
    offs: *const i32,
    #[cfg(debug_assertions)]
    vals_len: usize,
    #[cfg(debug_assertions)]
    offs_len: usize,
    _marker: std::marker::PhantomData<&'a ()>,
}

impl<'a> StrNoNullView<'a> {
    #[inline(always)]
    fn from_raw(s: &'a RawStringColumn) -> Self {
        debug_assert!(!s.has_valid_empty);
        Self {
            vals: s.values.as_ptr(),
            offs: s.offsets.as_ptr(),
            #[cfg(debug_assertions)]
            vals_len: s.values.len(),
            #[cfg(debug_assertions)]
            offs_len: s.offsets.len(),
            _marker: std::marker::PhantomData,
        }
    }

    #[inline(always)]
    unsafe fn resolve_len_null(self, local: usize) -> (bool, *const u8, usize) {
        #[cfg(debug_assertions)]
        debug_assert!(local + 1 < self.offs_len);
        let lo = *self.offs.add(local) as usize;
        let hi = *self.offs.add(local + 1) as usize;
        #[cfg(debug_assertions)]
        debug_assert!(lo <= hi && hi <= self.vals_len);
        let vlen = hi - lo;
        (vlen != 0, self.vals.add(lo), vlen)
    }
}

/// Inline `u128` gather copy avoiding `_platform_memmove` calls for typical
/// 33..=128 B decoded VIN attributes (descriptions, plant info, error strings).
///
/// # Safety
/// `src` must be readable for `len` bytes, `dst` must be writable for `len`
/// bytes, and the regions must not overlap.
#[inline(always)]
unsafe fn copy_gather_nonoverlapping(src: *const u8, dst: *mut u8, len: usize) {
    if len <= 32 {
        crate::simd::copy_short_nonoverlapping(src, dst, len);
    } else if len <= 64 {
        let a = std::ptr::read_unaligned(src.cast::<u128>());
        let b = std::ptr::read_unaligned(src.add(16).cast::<u128>());
        let c = std::ptr::read_unaligned(src.add(len - 32).cast::<u128>());
        let d = std::ptr::read_unaligned(src.add(len - 16).cast::<u128>());
        std::ptr::write_unaligned(dst.cast::<u128>(), a);
        std::ptr::write_unaligned(dst.add(16).cast::<u128>(), b);
        std::ptr::write_unaligned(dst.add(len - 32).cast::<u128>(), c);
        std::ptr::write_unaligned(dst.add(len - 16).cast::<u128>(), d);
    } else if len <= 128 {
        let a = std::ptr::read_unaligned(src.cast::<u128>());
        let b = std::ptr::read_unaligned(src.add(16).cast::<u128>());
        let c = std::ptr::read_unaligned(src.add(32).cast::<u128>());
        let d = std::ptr::read_unaligned(src.add(48).cast::<u128>());
        let e = std::ptr::read_unaligned(src.add(len - 64).cast::<u128>());
        let f = std::ptr::read_unaligned(src.add(len - 48).cast::<u128>());
        let g = std::ptr::read_unaligned(src.add(len - 32).cast::<u128>());
        let h = std::ptr::read_unaligned(src.add(len - 16).cast::<u128>());
        std::ptr::write_unaligned(dst.cast::<u128>(), a);
        std::ptr::write_unaligned(dst.add(16).cast::<u128>(), b);
        std::ptr::write_unaligned(dst.add(32).cast::<u128>(), c);
        std::ptr::write_unaligned(dst.add(48).cast::<u128>(), d);
        std::ptr::write_unaligned(dst.add(len - 64).cast::<u128>(), e);
        std::ptr::write_unaligned(dst.add(len - 48).cast::<u128>(), f);
        std::ptr::write_unaligned(dst.add(len - 32).cast::<u128>(), g);
        std::ptr::write_unaligned(dst.add(len - 16).cast::<u128>(), h);
    } else {
        std::ptr::copy_nonoverlapping(src, dst, len);
    }
}

/// Compact 16-byte null-bitmap-free gather for all-`Str` chunks where no valid
/// slot is empty (`offs[r + 1] == offs[r]` iff null). Avoids bitmap loads and
/// unpredictable null branches while writing 16 validity bits per `u16` store.
#[inline(never)]
#[allow(clippy::too_many_arguments)]
unsafe fn gather_str_rows_len_null<const POW2: bool>(
    str_views: &[StrNoNullView<'_>],
    inv: &[u32],
    chunk_rows: usize,
    total_bytes: usize,
    values: &mut Vec<u8>,
    offsets: &mut Vec<i32>,
    bits: &mut [u8],
) -> usize {
    use std::mem::MaybeUninit;
    let shift = chunk_rows.trailing_zeros();
    let mask = chunk_rows.saturating_sub(1);
    let total_rows = inv.len();
    debug_assert!(offsets.capacity() > total_rows);
    debug_assert!(values.capacity() >= total_bytes);
    debug_assert_eq!(bits.len(), total_rows.div_ceil(8));
    let v_base = values.as_mut_ptr();
    let o_base = offsets.as_mut_ptr();
    let b_base = bits.as_mut_ptr();
    let mut off_pos = 0usize;
    let mut write_pos = 0usize;
    let mut valid_count = 0usize;
    let (chunks16, rem) = inv.as_chunks::<16>();
    let mut orig_idx = 0usize;
    let mut resolved = [[MaybeUninit::<(*const u8, usize)>::uninit(); 16]; 2];
    let mut have_prev = false;
    let mut prev_slot = 0usize;
    for (ci_idx, chunk16) in chunks16.iter().enumerate() {
        let cur_slot = ci_idx & 1;
        let mut meta = [MaybeUninit::<(*const u8, *const i32)>::uninit(); 16];
        for (&pos, mslot) in chunk16.iter().zip(meta.iter_mut()) {
            let (ci, local) = split_chunk_pos::<POW2>(pos as usize, shift, mask, chunk_rows);
            debug_assert!(ci < str_views.len());
            let view = str_views.get_unchecked(ci);
            #[cfg(debug_assertions)]
            debug_assert!(local + 1 < view.offs_len);
            let offs_ptr = view.offs.add(local);
            prefetch_read(offs_ptr.cast::<u8>());
            mslot.write((view.vals, offs_ptr));
        }
        let mut valid_word = 0u16;
        for (k, (mslot, slot)) in meta.iter().zip(resolved[cur_slot].iter_mut()).enumerate() {
            let (vals, offs_ptr) = mslot.assume_init();
            let lo = *offs_ptr as usize;
            let hi = *offs_ptr.add(1) as usize;
            let vlen = hi - lo;
            let src_ptr = vals.add(lo);
            prefetch_read(src_ptr);
            valid_word |= ((vlen != 0) as u16) << k;
            slot.write((src_ptr, vlen));
            off_pos += vlen;
            debug_assert!(orig_idx + 1 + k <= total_rows);
            *o_base.add(orig_idx + 1 + k) = off_pos as i32;
        }
        let b_idx = orig_idx >> 3;
        debug_assert!(b_idx + 2 <= bits.len());
        std::ptr::write_unaligned(b_base.add(b_idx).cast::<u16>(), valid_word.to_le());
        valid_count += valid_word.count_ones() as usize;
        // Drain the previous chunk while `cur_slot`'s payload prefetches stay in flight.
        if have_prev {
            for slot in &resolved[prev_slot] {
                let (src_ptr, vlen) = slot.assume_init();
                if vlen != 0 {
                    debug_assert!(write_pos
                        .checked_add(vlen)
                        .is_some_and(|n| n <= total_bytes));
                    copy_gather_nonoverlapping(src_ptr, v_base.add(write_pos), vlen);
                    write_pos += vlen;
                }
            }
        }
        prev_slot = cur_slot;
        have_prev = true;
        orig_idx += 16;
    }
    if have_prev {
        for slot in &resolved[prev_slot] {
            let (src_ptr, vlen) = slot.assume_init();
            if vlen != 0 {
                debug_assert!(write_pos
                    .checked_add(vlen)
                    .is_some_and(|n| n <= total_bytes));
                copy_gather_nonoverlapping(src_ptr, v_base.add(write_pos), vlen);
                write_pos += vlen;
            }
        }
    }
    debug_assert_eq!(write_pos, off_pos);
    if !rem.is_empty() {
        let mut rem_resolved = [MaybeUninit::<(*const u8, usize)>::uninit(); 15];
        let mut valid_word = 0u16;
        for (k, &pos) in rem.iter().enumerate() {
            let (ci, local) = split_chunk_pos::<POW2>(pos as usize, shift, mask, chunk_rows);
            debug_assert!(ci < str_views.len());
            let (valid, src_ptr, vlen) = str_views.get_unchecked(ci).resolve_len_null(local);
            if vlen != 0 {
                prefetch_read(src_ptr);
            }
            valid_word |= (valid as u16) << k;
            rem_resolved[k].write((src_ptr, vlen));
            off_pos += vlen;
            debug_assert!(orig_idx + 1 + k <= total_rows);
            *o_base.add(orig_idx + 1 + k) = off_pos as i32;
        }
        let b_idx = orig_idx >> 3;
        if rem.len() > 8 {
            debug_assert!(b_idx + 2 <= bits.len());
            std::ptr::write_unaligned(b_base.add(b_idx).cast::<u16>(), valid_word.to_le());
        } else {
            debug_assert!(b_idx < bits.len());
            *b_base.add(b_idx) = valid_word as u8;
        }
        valid_count += valid_word.count_ones() as usize;
        for slot in &rem_resolved[..rem.len()] {
            let (src_ptr, vlen) = slot.assume_init();
            if vlen != 0 {
                debug_assert!(write_pos
                    .checked_add(vlen)
                    .is_some_and(|n| n <= total_bytes));
                copy_gather_nonoverlapping(src_ptr, v_base.add(write_pos), vlen);
                write_pos += vlen;
            }
        }
    }
    debug_assert_eq!(write_pos, off_pos);
    debug_assert!(write_pos <= total_bytes);
    debug_assert!(valid_count <= total_rows);
    values.set_len(write_pos);
    offsets.set_len(total_rows + 1);
    valid_count
}

/// Gathers string rows from `views` (or compact tagless `str_views` when
/// `ALL_STR`) into `values`, `offsets`, and (when `HAS_NULLS`) `bits` using
/// `inv`. Resolves 16-row groups and prefetches non-empty payloads before
/// copying so chunk lookups and cache misses overlap, and stores 16 validity
/// bits in one unaligned `u16` write.
///
/// # Safety
/// - `values` must have capacity for all gathered bytes (`<= total_bytes <= i32::MAX`).
/// - `offsets` must have capacity for `inv.len() + 1` elements with slot 0 initialized to 0.
/// - When `HAS_NULLS`, `bits` must have length `inv.len().div_ceil(8)`.
/// - Every `pos` in `inv` must map via `chunk_rows` to a valid `(chunk_idx, local)` entry
///   in `str_views` (when `ALL_STR`) or `views` (otherwise).
#[inline(never)]
#[allow(clippy::too_many_arguments)]
unsafe fn gather_str_rows<const POW2: bool, const HAS_NULLS: bool, const ALL_STR: bool>(
    views: &[StrChunkView<'_>],
    str_views: &[StrOnlyChunkView<'_>],
    inv: &[u32],
    chunk_rows: usize,
    total_bytes: usize,
    values: &mut Vec<u8>,
    offsets: &mut Vec<i32>,
    bits: &mut [u8],
) -> usize {
    use std::mem::MaybeUninit;
    let shift = chunk_rows.trailing_zeros();
    let mask = chunk_rows.saturating_sub(1);
    let total_rows = inv.len();
    debug_assert!(offsets.capacity() > total_rows);
    debug_assert!(values.capacity() >= total_bytes);
    if HAS_NULLS {
        debug_assert_eq!(bits.len(), total_rows.div_ceil(8));
    }
    let v_base = values.as_mut_ptr();
    let o_base = offsets.as_mut_ptr();
    let b_base = bits.as_mut_ptr();
    let mut off_pos = 0usize;
    let mut write_pos = 0usize;
    let mut valid_count = 0usize;
    let (chunks16, rem) = inv.as_chunks::<16>();
    let mut orig_idx = 0usize;
    let mut resolved = [[MaybeUninit::<(*const u8, usize)>::uninit(); 16]; 2];
    let mut have_prev = false;
    let mut prev_slot = 0usize;
    for (ci_idx, chunk16) in chunks16.iter().enumerate() {
        let cur_slot = ci_idx & 1;
        let mut valid_word = 0u16;
        for (k, (&pos, slot)) in chunk16
            .iter()
            .zip(resolved[cur_slot].iter_mut())
            .enumerate()
        {
            let (ci, local) = split_chunk_pos::<POW2>(pos as usize, shift, mask, chunk_rows);
            let (valid, src_ptr, vlen) =
                resolve_str_at::<ALL_STR, HAS_NULLS>(views, str_views, ci, local);
            if vlen != 0 {
                prefetch_read(src_ptr);
            }
            if HAS_NULLS {
                valid_word |= (valid as u16) << k;
            }
            slot.write((src_ptr, vlen));
            off_pos += vlen;
            debug_assert!(orig_idx + 1 + k <= total_rows);
            *o_base.add(orig_idx + 1 + k) = off_pos as i32;
        }
        if HAS_NULLS {
            let b_idx = orig_idx >> 3;
            debug_assert!(b_idx + 2 <= bits.len());
            std::ptr::write_unaligned(b_base.add(b_idx).cast::<u16>(), valid_word.to_le());
            valid_count += valid_word.count_ones() as usize;
        }
        // Drain the previous chunk while `cur_slot`'s payload prefetches stay in flight.
        if have_prev {
            for slot in &resolved[prev_slot] {
                let (src_ptr, vlen) = slot.assume_init();
                if vlen != 0 {
                    debug_assert!(write_pos
                        .checked_add(vlen)
                        .is_some_and(|n| n <= total_bytes));
                    copy_gather_nonoverlapping(src_ptr, v_base.add(write_pos), vlen);
                    write_pos += vlen;
                }
            }
        }
        prev_slot = cur_slot;
        have_prev = true;
        orig_idx += 16;
    }
    if have_prev {
        for slot in &resolved[prev_slot] {
            let (src_ptr, vlen) = slot.assume_init();
            if vlen != 0 {
                debug_assert!(write_pos
                    .checked_add(vlen)
                    .is_some_and(|n| n <= total_bytes));
                copy_gather_nonoverlapping(src_ptr, v_base.add(write_pos), vlen);
                write_pos += vlen;
            }
        }
    }
    debug_assert_eq!(write_pos, off_pos);
    if !rem.is_empty() {
        let mut rem_resolved = [MaybeUninit::<(*const u8, usize)>::uninit(); 15];
        let mut valid_word = 0u16;
        for (k, &pos) in rem.iter().enumerate() {
            let (ci, local) = split_chunk_pos::<POW2>(pos as usize, shift, mask, chunk_rows);
            let (valid, src_ptr, vlen) =
                resolve_str_at::<ALL_STR, HAS_NULLS>(views, str_views, ci, local);
            if vlen != 0 {
                prefetch_read(src_ptr);
            }
            if HAS_NULLS {
                valid_word |= (valid as u16) << k;
            }
            rem_resolved[k].write((src_ptr, vlen));
            off_pos += vlen;
            debug_assert!(orig_idx + 1 + k <= total_rows);
            *o_base.add(orig_idx + 1 + k) = off_pos as i32;
        }
        if HAS_NULLS {
            let b_idx = orig_idx >> 3;
            if rem.len() > 8 {
                debug_assert!(b_idx + 2 <= bits.len());
                std::ptr::write_unaligned(b_base.add(b_idx).cast::<u16>(), valid_word.to_le());
            } else {
                debug_assert!(b_idx < bits.len());
                *b_base.add(b_idx) = valid_word as u8;
            }
            valid_count += valid_word.count_ones() as usize;
        }
        for slot in &rem_resolved[..rem.len()] {
            let (src_ptr, vlen) = slot.assume_init();
            if vlen != 0 {
                debug_assert!(write_pos
                    .checked_add(vlen)
                    .is_some_and(|n| n <= total_bytes));
                copy_gather_nonoverlapping(src_ptr, v_base.add(write_pos), vlen);
                write_pos += vlen;
            }
        }
    }
    debug_assert_eq!(write_pos, off_pos);
    if HAS_NULLS {
        debug_assert!(write_pos <= total_bytes);
        debug_assert!(valid_count <= total_rows);
    } else {
        debug_assert_eq!(write_pos, total_bytes);
        valid_count = total_rows;
    }
    values.set_len(write_pos);
    offsets.set_len(total_rows + 1);
    valid_count
}

fn concat_string_columns(
    col_chunks: Vec<ArrowColumn>,
    total_rows: usize,
    col_name: &str,
) -> Result<ArrayRef, ArrowError> {
    let mut any_nulls = false;
    let mut total_bytes = 0usize;
    let mut seen_rows = 0usize;
    for c in &col_chunks {
        let (rows, len) = match c {
            ArrowColumn::Str(s) => {
                if s.nulls.is_some() {
                    any_nulls = true;
                }
                (s.len as usize, s.values.len())
            }
            ArrowColumn::ConstStr { value, rows, .. } => {
                let len = value.len().checked_mul(*rows).ok_or_else(|| {
                    ArrowError::Io(format!(
                        "decoded column {col_name} exceeds 2 GiB in one batch"
                    ))
                })?;
                (*rows, len)
            }
            ArrowColumn::Empty { rows, .. } => {
                if *rows > 0 {
                    any_nulls = true;
                }
                (*rows, 0)
            }
            _ => unreachable!("string column chunk"),
        };
        seen_rows += rows;
        total_bytes = total_bytes
            .checked_add(len)
            .filter(|&n| i32::try_from(n).is_ok())
            .ok_or_else(|| {
                ArrowError::Io(format!(
                    "decoded column {col_name} exceeds 2 GiB in one batch"
                ))
            })?;
    }
    assert_eq!(seen_rows, total_rows);
    if total_rows == 0 {
        return Ok(new_empty_array(&DataType::Utf8));
    }
    let mut values = Vec::<u8>::with_capacity(total_bytes);
    let mut offsets = Vec::<i32>::with_capacity(total_rows + 1);
    offsets.push(0);
    let mut bits = if any_nulls {
        vec![0u8; total_rows.div_ceil(8)]
    } else {
        Vec::new()
    };
    let v_base = values.as_mut_ptr();
    let o_base = offsets.as_mut_ptr();
    let b_base = bits.as_mut_ptr();
    let mut v_pos = 0usize;
    let mut row_pos = 0usize;
    let mut valid_count = 0usize;
    // SAFETY: `values` holds exact `total_bytes <= i32::MAX`, `offsets` holds
    // `total_rows + 1` with slot 0 initialized to 0, and when `any_nulls`,
    // `bits` holds `total_rows.div_ceil(8)` zero-initialized bytes.
    unsafe {
        for chunk in &col_chunks {
            match chunk {
                ArrowColumn::Empty { rows, .. } => {
                    let rows = *rows;
                    if rows > 0 {
                        debug_assert!(row_pos + rows <= total_rows);
                        crate::simd::fill_linear_i32(
                            o_base.add(row_pos + 1),
                            v_pos as i32,
                            0,
                            rows,
                        );
                        row_pos += rows;
                    }
                }
                ArrowColumn::ConstStr { value, rows, .. } => {
                    let rows = *rows;
                    if rows > 0 {
                        let bytes = value.as_bytes();
                        let vlen = bytes.len();
                        let span = vlen * rows;
                        debug_assert!(v_pos + span <= total_bytes);
                        debug_assert!(row_pos + rows <= total_rows);
                        if vlen > 0 {
                            crate::simd::fill_repeated_bytes_raw(
                                v_base.add(v_pos),
                                bytes.as_ptr(),
                                vlen,
                                rows,
                            );
                        }
                        crate::simd::fill_linear_i32(
                            o_base.add(row_pos + 1),
                            v_pos as i32,
                            vlen as i32,
                            rows,
                        );
                        if any_nulls {
                            set_bits_unchecked(b_base, row_pos, rows);
                            valid_count += rows;
                        }
                        v_pos += span;
                        row_pos += rows;
                    }
                }
                ArrowColumn::Str(s) => {
                    let rows = s.len as usize;
                    if rows > 0 {
                        let vlen = s.values.len();
                        debug_assert_eq!(s.offsets[0], 0);
                        debug_assert_eq!(s.offsets[rows] as usize, vlen);
                        debug_assert!(v_pos + vlen <= total_bytes);
                        debug_assert!(row_pos + rows <= total_rows);
                        if vlen > 0 {
                            std::ptr::copy_nonoverlapping(
                                s.values.as_ptr(),
                                v_base.add(v_pos),
                                vlen,
                            );
                        }
                        let src_o = s.offsets.as_ptr().add(1);
                        let dst_o = o_base.add(row_pos + 1);
                        if v_pos == 0 {
                            std::ptr::copy_nonoverlapping(src_o, dst_o, rows);
                        } else {
                            let base = v_pos as i32;
                            for i in 0..rows {
                                *dst_o.add(i) = *src_o.add(i) + base;
                            }
                        }
                        if any_nulls {
                            if let Some(src_nulls) = &s.nulls {
                                debug_assert!(src_nulls.len() >= rows.div_ceil(8));
                                valid_count += copy_bits_count_unchecked(
                                    src_nulls.as_ptr(),
                                    b_base,
                                    row_pos,
                                    rows,
                                );
                            } else {
                                set_bits_unchecked(b_base, row_pos, rows);
                                valid_count += rows;
                            }
                        }
                        v_pos += vlen;
                        row_pos += rows;
                    }
                }
                _ => unreachable!("string column chunk"),
            }
        }
        debug_assert_eq!(v_pos, total_bytes);
        debug_assert_eq!(row_pos, total_rows);
        values.set_len(v_pos);
        offsets.set_len(total_rows + 1);
        let nulls = if any_nulls && valid_count < total_rows {
            Some(arrow_buffer::NullBuffer::new_unchecked(
                arrow_buffer::BooleanBuffer::new(
                    arrow_buffer::Buffer::from_vec(bits),
                    0,
                    total_rows,
                ),
                total_rows - valid_count,
            ))
        } else {
            None
        };
        Ok(Arc::new(arrow_array::StringArray::new_unchecked(
            arrow_buffer::OffsetBuffer::new_unchecked(offsets.into()),
            values.into(),
            nulls,
        )))
    }
}

fn fused_gather_strings(
    col_chunks: Vec<ArrowColumn>,
    total_rows: usize,
    chunk_rows: usize,
    inv: &[u32],
    col_name: &str,
) -> Result<ArrayRef, ArrowError> {
    assert_eq!(inv.len(), total_rows);
    let mut any_nulls = false;
    let mut any_empty = false;
    let mut any_const = false;
    let mut any_valid_empty = false;
    let mut total_bytes = 0usize;
    for c in &col_chunks {
        let len = match c {
            ArrowColumn::Str(s) => {
                if s.nulls.is_some() {
                    any_nulls = true;
                }
                if s.has_valid_empty {
                    any_valid_empty = true;
                }
                s.values.len()
            }
            ArrowColumn::ConstStr { value, rows, .. } => {
                any_const = true;
                if *rows > 0 && value.is_empty() {
                    any_valid_empty = true;
                }
                value.len().checked_mul(*rows).ok_or_else(|| {
                    ArrowError::Io(format!(
                        "decoded column {col_name} exceeds 2 GiB in one batch"
                    ))
                })?
            }
            ArrowColumn::Empty { rows, .. } => {
                any_empty = true;
                if *rows > 0 {
                    any_nulls = true;
                }
                0
            }
            _ => unreachable!("string column chunk"),
        };
        total_bytes = total_bytes
            .checked_add(len)
            .filter(|&n| i32::try_from(n).is_ok())
            .ok_or_else(|| {
                ArrowError::Io(format!(
                    "decoded column {col_name} exceeds 2 GiB in one batch"
                ))
            })?;
    }
    let all_str = !any_empty && !any_const;
    let is_pow2 = chunk_rows.is_power_of_two();
    if all_str && any_nulls && !any_valid_empty {
        let no_null_views: Vec<StrNoNullView<'_>> = col_chunks
            .iter()
            .map(|c| match c {
                ArrowColumn::Str(s) => StrNoNullView::from_raw(s),
                _ => unreachable!("all chunks verified Str"),
            })
            .collect();
        let mut values = Vec::<u8>::with_capacity(total_bytes);
        let mut offsets = Vec::<i32>::with_capacity(total_rows + 1);
        offsets.push(0);
        let mut bits = vec![0u8; total_rows.div_ceil(8)];
        // SAFETY: `values`, `offsets`, `bits` are pre-sized, `inv` is a bijection,
        // and no `Str` chunk has valid empty strings so `hi != lo` iff non-null.
        let valid_count = unsafe {
            if is_pow2 {
                gather_str_rows_len_null::<true>(
                    &no_null_views,
                    inv,
                    chunk_rows,
                    total_bytes,
                    &mut values,
                    &mut offsets,
                    &mut bits,
                )
            } else {
                gather_str_rows_len_null::<false>(
                    &no_null_views,
                    inv,
                    chunk_rows,
                    total_bytes,
                    &mut values,
                    &mut offsets,
                    &mut bits,
                )
            }
        };
        // SAFETY: `valid_count` counts exact non-null bits set in `bits`.
        return unsafe {
            let nulls = arrow_buffer::NullBuffer::new_unchecked(
                arrow_buffer::BooleanBuffer::new(
                    arrow_buffer::Buffer::from_vec(bits),
                    0,
                    total_rows,
                ),
                total_rows - valid_count,
            );
            Ok(Arc::new(arrow_array::StringArray::new_unchecked(
                arrow_buffer::OffsetBuffer::new_unchecked(offsets.into()),
                values.into(),
                Some(nulls),
            )))
        };
    }
    let (views, str_views): (Vec<StrChunkView<'_>>, Vec<StrOnlyChunkView<'_>>) = if all_str {
        let sv = col_chunks
            .iter()
            .map(|c| match c {
                ArrowColumn::Str(s) => StrOnlyChunkView::from_raw(s),
                _ => unreachable!("all chunks verified Str"),
            })
            .collect();
        (Vec::new(), sv)
    } else {
        let v = col_chunks
            .iter()
            .map(|c| match c {
                ArrowColumn::ConstStr { value, .. } => StrChunkView::Const(value.as_bytes()),
                ArrowColumn::Str(s) => StrChunkView::Str(StrOnlyChunkView::from_raw(s)),
                ArrowColumn::Empty { .. } => StrChunkView::Empty,
                _ => unreachable!("string column chunk"),
            })
            .collect();
        (v, Vec::new())
    };
    let mut values = Vec::<u8>::with_capacity(total_bytes);
    let mut offsets = Vec::<i32>::with_capacity(total_rows + 1);
    offsets.push(0);
    let mut bits = if any_nulls {
        vec![0u8; total_rows.div_ceil(8)]
    } else {
        Vec::new()
    };
    // SAFETY: `values` holds exact `total_bytes`, `offsets` holds `total_rows + 1`,
    // `bits` holds `total_rows.div_ceil(8)` zeroed bytes when `any_nulls`, and `inv`
    // is a bijection onto valid `(chunk_idx, local)` entries.
    unsafe {
        let valid_count = match (is_pow2, any_nulls, all_str) {
            (true, false, true) => gather_str_rows::<true, false, true>(
                &views,
                &str_views,
                inv,
                chunk_rows,
                total_bytes,
                &mut values,
                &mut offsets,
                &mut bits,
            ),
            (false, false, true) => gather_str_rows::<false, false, true>(
                &views,
                &str_views,
                inv,
                chunk_rows,
                total_bytes,
                &mut values,
                &mut offsets,
                &mut bits,
            ),
            (true, false, false) => gather_str_rows::<true, false, false>(
                &views,
                &str_views,
                inv,
                chunk_rows,
                total_bytes,
                &mut values,
                &mut offsets,
                &mut bits,
            ),
            (false, false, false) => gather_str_rows::<false, false, false>(
                &views,
                &str_views,
                inv,
                chunk_rows,
                total_bytes,
                &mut values,
                &mut offsets,
                &mut bits,
            ),
            (true, true, true) => gather_str_rows::<true, true, true>(
                &views,
                &str_views,
                inv,
                chunk_rows,
                total_bytes,
                &mut values,
                &mut offsets,
                &mut bits,
            ),
            (false, true, true) => gather_str_rows::<false, true, true>(
                &views,
                &str_views,
                inv,
                chunk_rows,
                total_bytes,
                &mut values,
                &mut offsets,
                &mut bits,
            ),
            (true, true, false) => gather_str_rows::<true, true, false>(
                &views,
                &str_views,
                inv,
                chunk_rows,
                total_bytes,
                &mut values,
                &mut offsets,
                &mut bits,
            ),
            (false, true, false) => gather_str_rows::<false, true, false>(
                &views,
                &str_views,
                inv,
                chunk_rows,
                total_bytes,
                &mut values,
                &mut offsets,
                &mut bits,
            ),
        };
        let nulls = any_nulls.then(|| {
            arrow_buffer::NullBuffer::new_unchecked(
                arrow_buffer::BooleanBuffer::new(
                    arrow_buffer::Buffer::from_vec(bits),
                    0,
                    total_rows,
                ),
                total_rows - valid_count,
            )
        });
        Ok(Arc::new(arrow_array::StringArray::new_unchecked(
            arrow_buffer::OffsetBuffer::new_unchecked(offsets.into()),
            values.into(),
            nulls,
        )))
    }
}

fn fused_scatter_dict_strings(
    col_chunks: Vec<ArrowColumn>,
    total_rows: usize,
    order: &[u32],
) -> ArrayRef {
    assert_eq!(order.len(), total_rows);
    let any_nulls = col_chunks.iter().any(|c| match c {
        ArrowColumn::Empty { rows, .. } => *rows > 0,
        ArrowColumn::ConstStr { .. } => false,
        ArrowColumn::Str(s) => s.nulls.is_some(),
        _ => unreachable!("string column chunk"),
    });
    let mut dict = HashMap::<&str, i32, crate::hash::FxBuildHasher>::with_capacity_and_hasher(
        total_rows.min(64),
        Default::default(),
    );
    let mut dict_values = Vec::<u8>::new();
    let mut dict_offsets = Vec::<i32>::with_capacity(total_rows.min(64) + 1);
    dict_offsets.push(0);
    let mut keys = vec![0i32; total_rows];
    let mut dst_nulls = any_nulls.then(|| vec![0u8; total_rows.div_ceil(8)]);
    let mut valid_count = 0usize;
    let mut sorted_pos = 0usize;
    for chunk in &col_chunks {
        match chunk {
            ArrowColumn::Empty { rows, .. } => {
                sorted_pos += *rows;
            }
            ArrowColumn::ConstStr { value, rows, .. } => {
                let key = match dict.entry(value) {
                    std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                    std::collections::hash_map::Entry::Vacant(entry) => {
                        let k = i32::try_from(dict_offsets.len() - 1)
                            .expect("a decoded dictionary column exceeds i32::MAX unique values");
                        dict_values.extend_from_slice(value.as_bytes());
                        let next_off = i32::try_from(dict_values.len())
                            .expect("a decoded dictionary column holds over 2 GiB of unique text");
                        dict_offsets.push(next_off);
                        *entry.insert(k)
                    }
                };
                for _ in 0..*rows {
                    let orig_idx = order[sorted_pos] as usize;
                    sorted_pos += 1;
                    if let Some(bits) = &mut dst_nulls {
                        bits[orig_idx >> 3] |= 1 << (orig_idx & 7);
                        valid_count += 1;
                    }
                    keys[orig_idx] = key;
                }
            }
            ArrowColumn::Str(s) => {
                let src_vals = s.values.as_slice();
                let src_offs = s.offsets.as_slice();
                let src_nulls = s.nulls.as_deref();
                for local in 0..s.len as usize {
                    let orig_idx = order[sorted_pos] as usize;
                    sorted_pos += 1;
                    let valid = src_nulls.is_none_or(|nb| (nb[local >> 3] >> (local & 7)) & 1 != 0);
                    if !valid {
                        continue;
                    }
                    if let Some(bits) = &mut dst_nulls {
                        bits[orig_idx >> 3] |= 1 << (orig_idx & 7);
                        valid_count += 1;
                    }
                    let lo = src_offs[local] as usize;
                    let hi = src_offs[local + 1] as usize;
                    // SAFETY: `RawStringColumn` only stores valid UTF-8 slices.
                    let val = unsafe { std::str::from_utf8_unchecked(&src_vals[lo..hi]) };
                    let key = match dict.entry(val) {
                        std::collections::hash_map::Entry::Occupied(entry) => *entry.get(),
                        std::collections::hash_map::Entry::Vacant(entry) => {
                            let k = i32::try_from(dict_offsets.len() - 1).expect(
                                "a decoded dictionary column exceeds i32::MAX unique values",
                            );
                            dict_values.extend_from_slice(val.as_bytes());
                            let next_off = i32::try_from(dict_values.len()).expect(
                                "a decoded dictionary column holds over 2 GiB of unique text",
                            );
                            dict_offsets.push(next_off);
                            *entry.insert(k)
                        }
                    };
                    keys[orig_idx] = key;
                }
            }
            _ => unreachable!("string column chunk"),
        }
    }
    debug_assert_eq!(sorted_pos, total_rows);
    // SAFETY: `dict_offsets` starts at 0 and grows monotonically by valid UTF-8
    // byte lengths; every non-null key is in `0..dict.len()`.
    unsafe {
        let values: ArrayRef = Arc::new(arrow_array::StringArray::new_unchecked(
            arrow_buffer::OffsetBuffer::new_unchecked(dict_offsets.into()),
            dict_values.into(),
            None,
        ));
        let nulls = dst_nulls.map(|bits| {
            arrow_buffer::NullBuffer::new_unchecked(
                arrow_buffer::BooleanBuffer::new(
                    arrow_buffer::Buffer::from_vec(bits),
                    0,
                    total_rows,
                ),
                total_rows - valid_count,
            )
        });
        Arc::new(arrow_array::DictionaryArray::new_unchecked(
            Int32Array::new(keys.into(), nulls),
            values,
        ))
    }
}

fn fused_scatter_i64(col_chunks: Vec<ArrowColumn>, total_rows: usize, order: &[u32]) -> ArrayRef {
    assert_eq!(order.len(), total_rows);
    let mut out_values = vec![0i64; total_rows];
    let mut bits = vec![0u8; total_rows.div_ceil(8)];
    let mut valid_count = 0usize;
    let mut any_nulls = false;
    let mut sorted_pos = 0usize;
    for chunk in col_chunks {
        match chunk {
            ArrowColumn::Empty { rows, .. } => {
                if rows > 0 {
                    any_nulls = true;
                }
                sorted_pos += rows;
            }
            ArrowColumn::Int(mut b) => {
                let arr = b.finish();
                let vals = arr.values();
                if let Some(src_nulls) = arr.nulls() {
                    if arr.null_count() > 0 {
                        any_nulls = true;
                    }
                    for local in 0..arr.len() {
                        let orig_idx = order[sorted_pos] as usize;
                        sorted_pos += 1;
                        if src_nulls.is_valid(local) {
                            bits[orig_idx >> 3] |= 1 << (orig_idx & 7);
                            valid_count += 1;
                            out_values[orig_idx] = vals[local];
                        }
                    }
                } else {
                    for local in 0..arr.len() {
                        let orig_idx = order[sorted_pos] as usize;
                        sorted_pos += 1;
                        bits[orig_idx >> 3] |= 1 << (orig_idx & 7);
                        valid_count += 1;
                        out_values[orig_idx] = vals[local];
                    }
                }
            }
            _ => unreachable!("i64 column chunk"),
        }
    }
    debug_assert_eq!(sorted_pos, total_rows);
    let nulls = any_nulls.then(|| {
        // SAFETY: every valid bit set above was counted in `valid_count`.
        unsafe {
            arrow_buffer::NullBuffer::new_unchecked(
                arrow_buffer::BooleanBuffer::new(
                    arrow_buffer::Buffer::from_vec(bits),
                    0,
                    total_rows,
                ),
                total_rows - valid_count,
            )
        }
    });
    Arc::new(arrow_array::Int64Array::new(out_values.into(), nulls))
}

fn fused_scatter_f64(col_chunks: Vec<ArrowColumn>, total_rows: usize, order: &[u32]) -> ArrayRef {
    assert_eq!(order.len(), total_rows);
    let mut out_values = vec![0f64; total_rows];
    let mut bits = vec![0u8; total_rows.div_ceil(8)];
    let mut valid_count = 0usize;
    let mut any_nulls = false;
    let mut sorted_pos = 0usize;
    for chunk in col_chunks {
        match chunk {
            ArrowColumn::Empty { rows, .. } => {
                if rows > 0 {
                    any_nulls = true;
                }
                sorted_pos += rows;
            }
            ArrowColumn::Float(mut b) => {
                let arr = b.finish();
                let vals = arr.values();
                if let Some(src_nulls) = arr.nulls() {
                    if arr.null_count() > 0 {
                        any_nulls = true;
                    }
                    for local in 0..arr.len() {
                        let orig_idx = order[sorted_pos] as usize;
                        sorted_pos += 1;
                        if src_nulls.is_valid(local) {
                            bits[orig_idx >> 3] |= 1 << (orig_idx & 7);
                            valid_count += 1;
                            out_values[orig_idx] = vals[local];
                        }
                    }
                } else {
                    for local in 0..arr.len() {
                        let orig_idx = order[sorted_pos] as usize;
                        sorted_pos += 1;
                        bits[orig_idx >> 3] |= 1 << (orig_idx & 7);
                        valid_count += 1;
                        out_values[orig_idx] = vals[local];
                    }
                }
            }
            _ => unreachable!("f64 column chunk"),
        }
    }
    debug_assert_eq!(sorted_pos, total_rows);
    let nulls = any_nulls.then(|| {
        // SAFETY: every valid bit set above was counted in `valid_count`.
        unsafe {
            arrow_buffer::NullBuffer::new_unchecked(
                arrow_buffer::BooleanBuffer::new(
                    arrow_buffer::Buffer::from_vec(bits),
                    0,
                    total_rows,
                ),
                total_rows - valid_count,
            )
        }
    });
    Arc::new(arrow_array::Float64Array::new(out_values.into(), nulls))
}

/// Decode every row; also says which rows decoded clean.
fn decode_rows(
    vins: &[&str],
    years: Option<&[Option<i32>]>,
    metas: &[IdMeta],
    now_micros: i64,
    dictionary: bool,
) -> Result<(Decoded, Vec<bool>), ArrowError> {
    use rayon::prelude::*;
    let order = if vins.len() >= 1_024 {
        crate::install_batch_work(|| crate::locality_order(vins))
    } else {
        None
    };
    let (ordered_vins, ordered_years, inv_vec) = match order {
        Some(ref order) => {
            let ov: Vec<_> = order.iter().map(|&i| vins[i as usize]).collect();
            let oy: Option<Vec<_>> =
                years.map(|ys| order.iter().map(|&i| ys[i as usize]).collect());
            let mut inv = vec![0u32; order.len()];
            for (sorted_pos, &orig_idx) in order.iter().enumerate() {
                inv[orig_idx as usize] = sorted_pos as u32;
            }
            (Some(ov), oy, Some(inv))
        }
        None => (None, None, None),
    };
    let decode_vins = ordered_vins.as_deref().unwrap_or(vins);
    let decode_years = if ordered_vins.is_some() {
        ordered_years.as_deref()
    } else {
        years
    };
    let mut chunks = decode_chunks_at(
        decode_vins,
        decode_years,
        metas,
        ArrowColumn::new,
        now_micros,
    );
    let chunk_rows = chunks.first().map_or(0, |c| c.clean.len());
    debug_assert!(
        chunks.len() <= 1
            || chunks[..chunks.len() - 1]
                .iter()
                .all(|c| c.clean.len() == chunk_rows)
    );
    let total_rows = vins.len();
    let mut clean = Vec::with_capacity(total_rows);
    let mut model_year = Vec::with_capacity(total_rows);
    for c in &mut chunks {
        clean.extend(std::mem::take(&mut c.clean));
        model_year.extend(std::mem::take(&mut c.model_year));
    }
    if let Some(ref inv_slice) = inv_vec {
        let clean_orig = inv_slice.iter().map(|&i| clean[i as usize]).collect();
        let year_orig = inv_slice.iter().map(|&i| model_year[i as usize]).collect();
        clean = clean_orig;
        model_year = year_orig;
    }
    if chunks.is_empty() {
        let columns = metas
            .iter()
            .map(|meta| new_empty_array(&projected_data_type(meta.dtype, dictionary)))
            .collect();
        return Ok(((model_year, columns), clean));
    }
    let mut null_templates: Option<NullTemplates> = None;
    let mut const_str_arrays = HashMap::<String, ArrayRef, crate::hash::FxBuildHasher>::default();
    let mut out: Vec<Option<ArrayRef>> = vec![None; metas.len()];
    let mut active_cols: Vec<(usize, &IdMeta)> = Vec::new();
    for (ci, meta) in metas.iter().enumerate() {
        if chunks.iter().all(|c| c.columns[ci].is_all_null()) {
            let dt = projected_data_type(meta.dtype, dictionary);
            let templates = null_templates.get_or_insert_with(|| NullTemplates::new(total_rows));
            out[ci] = Some(templates.array(&dt));
        } else if !dictionary && meta.dtype == IdsDType::Str {
            let constant = chunks[0].columns[ci].constant_str().filter(|first| {
                chunks[1..]
                    .iter()
                    .all(|c| c.columns[ci].constant_str() == Some(*first))
            });
            if let Some(val) = constant {
                let arr = match const_str_arrays.get(val) {
                    Some(shared) => Arc::clone(shared),
                    None => {
                        let built = build_constant_string_array(val, total_rows, dictionary);
                        const_str_arrays.insert(val.to_owned(), Arc::clone(&built));
                        built
                    }
                };
                out[ci] = Some(arr);
            } else {
                active_cols.push((ci, meta));
            }
        } else {
            active_cols.push((ci, meta));
        }
    }
    if !active_cols.is_empty() {
        let mut by_col: Vec<(usize, &IdMeta, Vec<ArrowColumn>)> = active_cols
            .into_iter()
            .map(|(ci, meta)| (ci, meta, Vec::with_capacity(chunks.len())))
            .collect();
        for c in &mut chunks {
            for (ci, _, list) in &mut by_col {
                let placeholder = ArrowColumn::new(metas[*ci].dtype, 0);
                list.push(std::mem::replace(&mut c.columns[*ci], placeholder));
            }
        }
        let order_ref = order.as_deref();
        let inv_ref = inv_vec.as_deref();
        let built: Vec<Result<(usize, ArrayRef), ArrowError>> = crate::install_batch_work(|| {
            by_col
                .into_par_iter()
                .map(|(ci, meta, col_chunks)| {
                    if let (Some(order), Some(inv)) = (order_ref, inv_ref) {
                        let arr = match meta.dtype {
                            IdsDType::Str if dictionary => {
                                fused_scatter_dict_strings(col_chunks, total_rows, order)
                            }
                            IdsDType::Str => fused_gather_strings(
                                col_chunks, total_rows, chunk_rows, inv, &meta.name,
                            )?,
                            IdsDType::Int => fused_scatter_i64(col_chunks, total_rows, order),
                            IdsDType::Float => fused_scatter_f64(col_chunks, total_rows, order),
                        };
                        return Ok((ci, arr));
                    }
                    if !dictionary && meta.dtype == IdsDType::Str {
                        let arr = if col_chunks.len() == 1 {
                            col_chunks.into_iter().next().unwrap().into_array()
                        } else {
                            concat_string_columns(col_chunks, total_rows, &meta.name)?
                        };
                        return Ok((ci, arr));
                    }
                    let parts: Vec<ArrayRef> = col_chunks
                        .into_iter()
                        .map(ArrowColumn::into_array)
                        .collect();
                    let arr = if dictionary && meta.dtype == IdsDType::Str {
                        Arc::new(chunks_to_dict(&parts, total_rows)) as ArrayRef
                    } else if parts.len() == 1 {
                        parts.into_iter().next().unwrap()
                    } else {
                        let refs: Vec<&dyn Array> = parts.iter().map(Arc::as_ref).collect();
                        concat(&refs).map_err(|e| {
                            ArrowError::Io(format!("assembling decoded column {}: {e}", meta.name))
                        })?
                    };
                    Ok((ci, arr))
                })
                .collect()
        });
        for item in built {
            let (ci, arr) = item?;
            out[ci] = Some(arr);
        }
    }
    let columns = out
        .into_iter()
        .map(|col| col.expect("every column is assembled"))
        .collect();
    Ok(((model_year, columns), clean))
}

/// Whole numbers, including the dictionary encoding an integer column can
/// arrive under. This gates *autodetection* — which columns the parquet sniffer
/// is willing to guess are the caller year — so it stays narrow: a float column
/// is accepted when the caller names one ([`is_yearish`]) but never guessed at,
/// because guessing wider would turn any float column in the model-year range
/// into a second candidate and make a previously fine dataset ambiguous.
pub(crate) fn is_intish(dt: &DataType) -> bool {
    match dt {
        DataType::Int8
        | DataType::Int16
        | DataType::Int32
        | DataType::Int64
        | DataType::UInt8
        | DataType::UInt16
        | DataType::UInt32
        | DataType::UInt64 => true,
        DataType::Dictionary(_, inner) => is_intish(inner),
        _ => false,
    }
}

/// A dtype a caller-year column is allowed to hold: whole numbers, or the floats
/// pandas hands over for an integer column containing a missing value — the
/// single most common way a real year column arrives. Casting those is lossless
/// for the values that matter and yields null for `NaN`, which simply means "no
/// hint for this row". A column whose every value is missing arrives as `Null`
/// and casts to all-null: no hint anywhere.
///
/// Wider than [`is_intish`] on purpose; see there for why autodetect stays narrow.
pub(crate) fn is_yearish(dt: &DataType) -> bool {
    match dt {
        DataType::Null | DataType::Float16 | DataType::Float32 | DataType::Float64 => true,
        DataType::Dictionary(_, inner) => is_yearish(inner),
        other => is_intish(other),
    }
}

/// Text, including the dictionary encoding pandas gives a categorical column —
/// the cast in [`ArrowDecoder::decode_batch`] flattens it either way, so column
/// detection has no reason to skip it.
pub(crate) fn is_stringish(dt: &DataType) -> bool {
    match dt {
        DataType::Utf8
        | DataType::LargeUtf8
        | DataType::Utf8View
        | DataType::Binary
        | DataType::LargeBinary
        | DataType::BinaryView => true,
        DataType::Dictionary(_, inner) => is_stringish(inner),
        _ => false,
    }
}

pub(crate) fn col_index(schema: &SchemaRef, name: &str) -> Option<usize> {
    schema.fields().iter().position(|f| f.name() == name)
}

pub(crate) fn indices(schema: &SchemaRef, pred: impl Fn(&str) -> bool) -> Vec<usize> {
    schema
        .fields()
        .iter()
        .enumerate()
        .filter(|(_, f)| pred(f.name()))
        .map(|(i, _)| i)
        .collect()
}

pub(crate) fn names(schema: &SchemaRef, idx: &[usize]) -> String {
    idx.iter()
        .map(|&i| schema.field(i).name().as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// Resolve the VIN column by name: the caller's if it named one, else the single
/// field called `vin`. `Ok(None)` = no name matched, which is the caller's cue to
/// look further (parquet sniffs values) or to give up.
pub(crate) fn vin_by_name(
    schema: &SchemaRef,
    named: Option<&str>,
) -> Result<Option<usize>, ArrowError> {
    if let Some(name) = named {
        return col_index(schema, name)
            .ok_or_else(|| ArrowError::Config(format!("no column named {name:?}")))
            .map(Some);
    }
    let found = indices(schema, |n| n.eq_ignore_ascii_case("vin"));
    match found.len() {
        1 => Ok(Some(found[0])),
        0 => Ok(None),
        _ => Err(ArrowError::Config(format!(
            "ambiguous VIN column: {} all match by name",
            names(schema, &found)
        ))),
    }
}

/// Resolve the caller-year column by name, over [`YEAR_NAMES`]. `Ok(None)` = no
/// name matched; unlike the VIN, having no year column at all is fine.
pub(crate) fn year_by_name(
    schema: &SchemaRef,
    named: Option<&str>,
) -> Result<Option<usize>, ArrowError> {
    if let Some(name) = named {
        return col_index(schema, name)
            .ok_or_else(|| ArrowError::Config(format!("no column named {name:?}")))
            .map(Some);
    }
    let mut found = Vec::new();
    for cand in YEAR_NAMES {
        found.extend(indices(schema, |n| n.eq_ignore_ascii_case(cand)));
    }
    match found.len() {
        1 => Ok(Some(found[0])),
        0 => Ok(None),
        _ => Err(ArrowError::Config(format!(
            "ambiguous caller-year column: {}",
            names(schema, &found)
        ))),
    }
}

/// Arrow field-metadata keys carried by every projected column, in both naming
/// modes: the stable vPIC `element_id` and the variable name it currently has.
///
/// Whichever of the two the column is *labelled* with, the other is the one a
/// consumer would otherwise have to re-derive — so both travel with the schema.
/// `ArrowWriter` embeds field metadata in the parquet footer, so they survive a
/// round-trip to disk.
pub const ELEMENT_ID_KEY: &str = "element_id";
pub const VARIABLE_KEY: &str = "variable";

/// The label prefix under [`ColumnNames::Id`].
const ATTR_PREFIX: &str = "attr_";

/// How to label the projected output columns.
///
/// This is a schema-drift decision, not a cosmetic one. NHTSA renames variables
/// between monthly data releases, so a pipeline whose columns are named after
/// them silently changes shape on a refresh; the `element_id` never moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ColumnNames {
    /// The vPIC variable name (`Make`, `Displacement (L)`). Readable, and what a
    /// human wants when the output is the end of the road.
    #[default]
    Variable,
    /// `attr_<element_id>` (`attr_26`). Stable across data refreshes, and what a
    /// long-lived table or a downstream schema should be pinned to.
    Id,
}

impl ColumnNames {
    /// The output label for one projected element.
    fn label(self, m: &IdMeta) -> String {
        match self {
            ColumnNames::Variable => m.name.clone(),
            ColumnNames::Id => format!("{ATTR_PREFIX}{}", m.id),
        }
    }
}

/// The output schema: passthrough vin (+ year), [`DECODED_YEAR`], then one typed
/// field per projected element. A projection label colliding with a passthrough
/// name would silently merge two different things — refuse.
fn build_out_schema(
    in_schema: &SchemaRef,
    vin_idx: usize,
    year_idx: Option<usize>,
    metas: &[IdMeta],
    names: ColumnNames,
    dictionary: bool,
) -> Result<SchemaRef, ArrowError> {
    let mut fields: Vec<Field> = Vec::with_capacity(metas.len() + 3);
    fields.push(Field::new(
        in_schema.field(vin_idx).name().clone(),
        DataType::Utf8,
        true,
    ));
    let mut taken: Vec<String> = vec![in_schema.field(vin_idx).name().clone()];
    if let Some(yi) = year_idx {
        let name = in_schema.field(yi).name().clone();
        taken.push(name.clone());
        fields.push(Field::new(name, DataType::Int32, true));
    }
    if taken.iter().any(|t| t == DECODED_YEAR) {
        return Err(ArrowError::Config(format!(
            "input already has a column named {DECODED_YEAR}; remove or rename it"
        )));
    }
    taken.push(DECODED_YEAR.to_string());
    fields.push(Field::new(DECODED_YEAR, DataType::Int32, true));
    for m in metas {
        let dt = projected_data_type(m.dtype, dictionary);
        // The label depends on the naming mode, so the collision check has to be
        // on the label — an input column called `attr_26` collides under `Id`
        // naming exactly as one called `Make` does under `Variable`.
        let label = names.label(m);
        if taken.contains(&label) {
            return Err(ArrowError::Config(format!(
                "projected column {label:?} collides with a passthrough column of the same name; \
                 rename the input column or drop that element from the projection"
            )));
        }
        taken.push(label.clone());
        // Both keys, both modes: whichever the label spells out, the other is
        // what a consumer would otherwise have to re-derive.
        fields.push(Field::new(label, dt, true).with_metadata(HashMap::from([
            (ELEMENT_ID_KEY.to_string(), m.id.to_string()),
            (VARIABLE_KEY.to_string(), m.name.clone()),
        ])));
    }
    Ok(Arc::new(Schema::new(fields)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::{Float64Array, StringArray};

    const MAKE: i32 = 26; // lookup  -> Utf8
    const CYLINDERS: i32 = 9; // int     -> Int64
    const DISPLACEMENT_L: i32 = 13; // decimal -> Float64

    const HONDA: &str = "1HGCM82633A004352";
    const FORD: &str = "1FTFW1ET5DFC10312";

    fn loaded() -> bool {
        Db::try_embedded().is_some()
    }

    fn opts(columns: Vec<ColumnSpec>) -> ArrowOpts {
        ArrowOpts {
            columns,
            ..ArrowOpts::default()
        }
    }

    fn ids(list: &[i32]) -> Vec<ColumnSpec> {
        list.iter().copied().map(ColumnSpec::Id).collect()
    }

    fn batch(cols: Vec<(Field, ArrayRef)>) -> RecordBatch {
        let (fields, arrays): (Vec<_>, Vec<_>) = cols.into_iter().unzip();
        RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays).expect("input batch")
    }

    fn utf8(name: &str, values: &[Option<&str>]) -> (Field, ArrayRef) {
        (
            Field::new(name, DataType::Utf8, true),
            Arc::new(StringArray::from(values.to_vec())),
        )
    }

    fn i32s(name: &str, values: &[Option<i32>]) -> (Field, ArrayRef) {
        (
            Field::new(name, DataType::Int32, true),
            Arc::new(Int32Array::from(values.to_vec())),
        )
    }

    fn out_names(b: &RecordBatch) -> Vec<String> {
        b.schema()
            .fields()
            .iter()
            .map(|f| f.name().clone())
            .collect()
    }

    fn col_utf8(b: &RecordBatch, name: &str) -> Vec<Option<String>> {
        let a = b.column_by_name(name).expect(name).as_string::<i32>();
        (0..a.len())
            .map(|i| (!a.is_null(i)).then(|| a.value(i).to_string()))
            .collect()
    }

    fn col_i32(b: &RecordBatch, name: &str) -> Vec<Option<i32>> {
        let a = b
            .column_by_name(name)
            .expect(name)
            .as_primitive::<arrow_array::types::Int32Type>();
        (0..a.len())
            .map(|i| (!a.is_null(i)).then(|| a.value(i)))
            .collect()
    }

    #[test]
    fn a_hand_built_batch_decodes_into_typed_columns() {
        if !loaded() {
            return;
        }
        let input = batch(vec![
            utf8("vin", &[Some(HONDA), Some(FORD), None, Some("nope")]),
            i32s("year", &[None, None, Some(2010), None]),
        ]);
        let d = ArrowDecoder::new(
            &input.schema(),
            &opts(ids(&[MAKE, CYLINDERS, DISPLACEMENT_L])),
        )
        .expect("decoder");
        assert_eq!(d.vin_index(), 0);
        assert_eq!(d.year_index(), Some(1));

        let out = d.decode_batch(&input).expect("decode");
        assert_eq!(&out.schema(), d.out_schema());
        // Passthrough, decoded year, then the projection labelled by variable
        // name — which the archive owns, so read it back rather than pinning it.
        let mut want = vec![
            "vin".to_string(),
            "year".to_string(),
            DECODED_YEAR.to_string(),
        ];
        want.extend(d.columns().iter().map(|m| m.name.clone()));
        assert_eq!(out_names(&out), want);
        assert_eq!(d.columns()[0].name, "Make");
        // Row count and order are the input's, misses included.
        assert_eq!(out.num_rows(), 4);
        assert_eq!(
            col_utf8(&out, "vin"),
            [
                Some(HONDA.to_string()),
                Some(FORD.to_string()),
                None,
                Some("nope".to_string())
            ]
        );
        assert_eq!(col_utf8(&out, "Make")[0].as_deref(), Some("HONDA"));
        assert_eq!(col_i32(&out, DECODED_YEAR)[0], Some(2003));
        // A garbage VIN with no hint decodes to nothing; the passthrough year is
        // still handed to the decode, so row 2's null VIN keeps its 2010 hint.
        assert_eq!(col_i32(&out, DECODED_YEAR)[3], None);
        assert_eq!(col_utf8(&out, "Make")[3], None);
        assert_eq!(col_i32(&out, "year")[2], Some(2010));
        assert_eq!(col_i32(&out, DECODED_YEAR)[2], Some(2010));
        // Each projected column keeps the type its element declares.
        assert_eq!(
            out.column(4).data_type(),
            &DataType::Int64,
            "an int element projects to Int64"
        );
        assert_eq!(out.column(5).data_type(), &DataType::Float64);
    }

    #[test]
    fn id_naming_labels_the_projection_attr_element_id() {
        if !loaded() {
            return;
        }
        let input = batch(vec![utf8("vin", &[Some(HONDA)]), i32s("year", &[None])]);
        let named = ArrowOpts {
            names: ColumnNames::Id,
            ..opts(ids(&[MAKE, CYLINDERS]))
        };
        let d = ArrowDecoder::new(&input.schema(), &named).expect("decoder");
        // Passthrough columns keep their own names in both modes; only the
        // projection is renamed.
        assert_eq!(
            out_names(&d.decode_batch(&input).expect("decode")),
            ["vin", "year", DECODED_YEAR, "attr_26", "attr_9"]
        );
    }

    #[test]
    fn both_naming_modes_decode_to_the_same_values() {
        if !loaded() {
            return;
        }
        let input = batch(vec![utf8("vin", &[Some(HONDA), Some("nope")])]);
        let by_name = ArrowDecoder::new(&input.schema(), &opts(ids(&[MAKE])))
            .expect("decoder")
            .decode_batch(&input)
            .expect("decode");
        let by_id = ArrowDecoder::new(
            &input.schema(),
            &ArrowOpts {
                names: ColumnNames::Id,
                ..opts(ids(&[MAKE]))
            },
        )
        .expect("decoder")
        .decode_batch(&input)
        .expect("decode");
        assert_eq!(col_utf8(&by_name, "Make"), col_utf8(&by_id, "attr_26"));
        assert_eq!(by_name.num_rows(), by_id.num_rows());
    }

    #[test]
    fn an_attr_label_collides_the_way_a_variable_name_does() {
        if !loaded() {
            return;
        }
        // A source column literally called `attr_26` would be shadowed by the
        // projection under `Id` naming, exactly as one called `Make` is under
        // `Variable` naming.
        let input = batch(vec![utf8("attr_26", &[Some(HONDA)])]);
        let named = ArrowOpts {
            vin: Some("attr_26".to_string()),
            names: ColumnNames::Id,
            ..opts(ids(&[MAKE]))
        };
        let err = ArrowDecoder::new(&input.schema(), &named).unwrap_err();
        assert!(
            format!("{err}").contains("collides with a passthrough"),
            "{err}"
        );
        // ...and under variable naming that same input is fine, because the
        // labels no longer clash.
        let fine = ArrowOpts {
            vin: Some("attr_26".to_string()),
            ..opts(ids(&[MAKE]))
        };
        assert!(ArrowDecoder::new(&input.schema(), &fine).is_ok());
    }

    #[test]
    fn every_projected_field_carries_its_element_id() {
        if !loaded() {
            return;
        }
        let input = batch(vec![utf8("vin", &[Some(HONDA)]), i32s("year", &[None])]);
        let d =
            ArrowDecoder::new(&input.schema(), &opts(ids(&[MAKE, CYLINDERS]))).expect("decoder");
        let schema = d.out_schema();
        // The passthrough and the decoded year are not elements, so they carry
        // nothing; each projected column carries the id it was resolved from.
        for name in ["vin", "year", DECODED_YEAR] {
            let (_, f) = schema.column_with_name(name).expect(name);
            assert!(f.metadata().is_empty(), "{name} should carry no metadata");
        }
        for m in d.columns() {
            let (_, f) = schema.column_with_name(&m.name).expect(&m.name);
            assert_eq!(f.metadata().get(ELEMENT_ID_KEY), Some(&m.id.to_string()));
            assert_eq!(f.metadata().get(VARIABLE_KEY), Some(&m.name));
        }
    }

    #[test]
    fn id_naming_still_carries_the_variable_name_in_metadata() {
        if !loaded() {
            return;
        }
        // The whole point of the pair: whichever key the label spells out, the
        // other is the one a consumer would otherwise have to re-derive.
        let input = batch(vec![utf8("vin", &[Some(HONDA)])]);
        let d = ArrowDecoder::new(
            &input.schema(),
            &ArrowOpts {
                names: ColumnNames::Id,
                ..opts(ids(&[MAKE]))
            },
        )
        .expect("decoder");
        let (_, f) = d.out_schema().column_with_name("attr_26").expect("attr_26");
        assert_eq!(f.metadata().get(ELEMENT_ID_KEY), Some(&"26".to_string()));
        assert_eq!(f.metadata().get(VARIABLE_KEY), Some(&"Make".to_string()));
    }

    #[test]
    fn a_projection_can_be_named_instead_of_numbered() {
        if !loaded() {
            return;
        }
        let input = batch(vec![utf8("vin", &[Some(HONDA)])]);
        let d = ArrowDecoder::new(
            &input.schema(),
            &opts(vec![ColumnSpec::Name("Make".into())]),
        )
        .expect("decoder");
        assert_eq!(d.year_index(), None, "no year column is not an error");
        let out = d.decode_batch(&input).expect("decode");
        assert_eq!(out_names(&out), ["vin", DECODED_YEAR, "Make"]);
        assert_eq!(col_utf8(&out, "Make"), [Some("HONDA".to_string())]);
    }

    #[test]
    fn the_caller_year_column_reaches_the_decode() {
        if !loaded() {
            return;
        }
        // 2013 is not this VIN's derivable year (2003) but is inside vPIC's
        // caller-year window, so the hint has to move the answer.
        let input = batch(vec![
            utf8("vin", &[Some(HONDA), Some(HONDA)]),
            i32s("model_year", &[Some(2013), None]),
        ]);
        let d = ArrowDecoder::new(&input.schema(), &opts(ids(&[MAKE]))).expect("decoder");
        let out = d.decode_batch(&input).expect("decode");
        assert_eq!(col_i32(&out, DECODED_YEAR), [Some(2013), Some(2003)]);
    }

    #[test]
    fn an_empty_projection_still_passes_the_rows_through() {
        if !loaded() {
            return;
        }
        let input = batch(vec![utf8("vin", &[Some(HONDA), Some("nope")])]);
        let d = ArrowDecoder::new(&input.schema(), &opts(Vec::new())).expect("decoder");
        let out = d.decode_batch(&input).expect("decode");
        assert_eq!(out_names(&out), ["vin", DECODED_YEAR]);
        assert_eq!(col_i32(&out, DECODED_YEAR), [Some(2003), None]);
    }

    #[test]
    fn a_zero_row_batch_is_a_zero_row_batch() {
        if !loaded() {
            return;
        }
        let input = batch(vec![utf8("vin", &[])]);
        let d = ArrowDecoder::new(&input.schema(), &opts(ids(&[MAKE]))).expect("decoder");
        let out = d.decode_batch(&input).expect("decode");
        assert_eq!(out.num_rows(), 0);
        assert_eq!(out_names(&out), ["vin", DECODED_YEAR, "Make"]);
    }

    #[test]
    fn column_detection_is_by_name_only_here() {
        if !loaded() {
            return;
        }
        // Value sniffing is the parquet layer's job: a VIN-shaped column not
        // called "vin" is an error at this level, not a lucky guess.
        let input = batch(vec![utf8("chassis", &[Some(HONDA)])]);
        let err = ArrowDecoder::new(&input.schema(), &opts(ids(&[MAKE]))).unwrap_err();
        assert!(format!("{err}").contains("could not autodetect"), "{err}");
        // ...but naming it works.
        let named = ArrowOpts {
            vin: Some("chassis".to_string()),
            ..opts(ids(&[MAKE]))
        };
        let d = ArrowDecoder::new(&input.schema(), &named).expect("decoder");
        assert_eq!(
            col_utf8(&d.decode_batch(&input).unwrap(), "Make")[0].as_deref(),
            Some("HONDA")
        );
    }

    #[test]
    fn a_vin_column_that_is_not_text_is_refused() {
        if !loaded() {
            return;
        }
        let input = batch(vec![i32s("vin", &[Some(1)])]);
        let err = ArrowDecoder::new(&input.schema(), &opts(ids(&[MAKE]))).unwrap_err();
        assert!(format!("{err}").contains("not text"), "{err}");
    }

    #[test]
    fn a_caller_year_column_that_is_not_a_number_is_refused() {
        if !loaded() {
            return;
        }
        // A Date32 casts to days-since-epoch and a Boolean to 0/1; either way
        // every row falls outside vPIC's year window, so the hint is dropped and
        // error code 12 is stamped across the whole dataset. Refuse instead.
        for dt in [DataType::Date32, DataType::Boolean, DataType::Utf8] {
            let input = batch(vec![
                utf8("vin", &[Some(HONDA)]),
                (
                    Field::new("year", dt.clone(), true),
                    arrow_cast::cast(&Int32Array::from(vec![Some(1)]), &dt).expect("cast"),
                ),
            ]);
            let err = ArrowDecoder::new(&input.schema(), &opts(ids(&[MAKE]))).unwrap_err();
            let msg = format!("{err}");
            assert!(msg.contains("caller-year column \"year\""), "{msg}");
            assert!(msg.contains("not a number"), "{msg}");
        }
        // An integer column of any width is still fine.
        let ok = batch(vec![
            utf8("vin", &[Some(HONDA)]),
            i32s("year", &[Some(2013)]),
        ]);
        let d = ArrowDecoder::new(&ok.schema(), &opts(ids(&[MAKE]))).expect("decoder");
        assert_eq!(
            col_i32(&d.decode_batch(&ok).unwrap(), DECODED_YEAR),
            [Some(2013)]
        );
    }

    #[test]
    fn a_float_caller_year_column_decodes_and_nan_means_no_hint() {
        if !loaded() {
            return;
        }
        // pandas hands an integer column with a missing value back as float64, so
        // this is how a real year column most often arrives. The cast is safe:
        // 2013.0 is the hint, NaN is simply no hint for that row.
        let input = batch(vec![
            utf8("vin", &[Some(HONDA), Some(HONDA)]),
            (
                Field::new("year", DataType::Float64, true),
                Arc::new(Float64Array::from(vec![Some(2013.0), Some(f64::NAN)])) as ArrayRef,
            ),
        ]);
        let d = ArrowDecoder::new(&input.schema(), &opts(ids(&[MAKE]))).expect("decoder");
        let out = d.decode_batch(&input).expect("decode");
        // Row 0 takes the hint; row 1 falls back to the VIN's own 2003.
        assert_eq!(col_i32(&out, DECODED_YEAR), [Some(2013), Some(2003)]);
        // The passthrough column is emitted as Int32, with NaN carried through as
        // null rather than as some arbitrary integer.
        assert_eq!(col_i32(&out, "year"), [Some(2013), None]);
    }

    #[test]
    fn a_bad_column_request_is_a_config_error() {
        if !loaded() {
            return;
        }
        let input = batch(vec![utf8("vin", &[Some(HONDA)])]);
        let err =
            ArrowDecoder::new(&input.schema(), &opts(vec![ColumnSpec::Id(999_999)])).unwrap_err();
        assert!(matches!(err, ArrowError::Config(_)), "{err}");
        assert!(format!("{err}").contains("unknown element_id"), "{err}");
    }

    #[test]
    fn a_decoded_year_column_in_the_input_is_refused() {
        if !loaded() {
            return;
        }
        let input = batch(vec![
            utf8("vin", &[Some(HONDA)]),
            i32s(DECODED_YEAR, &[Some(2003)]),
        ]);
        let named = ArrowOpts {
            year: Some(DECODED_YEAR.to_string()),
            ..opts(ids(&[MAKE]))
        };
        let err = ArrowDecoder::new(&input.schema(), &named).unwrap_err();
        assert!(format!("{err}").contains("remove or rename it"), "{err}");
    }

    #[test]
    fn working_bytes_do_not_charge_a_slice_for_its_upstream_vin_buffer() {
        if !loaded() {
            return;
        }
        let vins = vec![Some(HONDA); 100_000];
        let input = batch(vec![utf8("vin", &vins)]).slice(50_000, 1);
        let decoder = ArrowDecoder::new(&input.schema(), &opts(ids(&[MAKE]))).expect("decoder");
        let output = decoder.decode_batch(&input).expect("decode");
        assert!(decoder.batch_working_bytes(&output) < 10_000);
        assert!(output.column(0).get_array_memory_size() > 1_000_000);
    }

    const NOW: i64 = 1_788_220_800_000_000;

    /// `vin` with the check digit it needs, if it can have one.
    fn with_check_digit(vin: &str) -> Option<String> {
        let digit = crate::checkdigit::check_digit_with_flag(vin, false).filter(|&d| d != '?')?;
        let mut bytes = vin.as_bytes().to_vec();
        bytes[8] = digit as u8;
        String::from_utf8(bytes).ok()
    }

    /// Input that repeats in places and nowhere else: seeds (common VINs,
    /// generated ones, many of which decode with errors, and the cover's),
    /// each followed by serial siblings that share its vehicle and by a wrong
    /// check digit, padded lowercase and a short cut; then VINs that share
    /// nothing; then garbage; then the repeating part again, reversed, so
    /// repeats are also far apart. Years go by row, so one vehicle's siblings
    /// fall in several groups.
    fn mixed_input() -> (Vec<String>, Vec<Option<i32>>, std::ops::Range<usize>) {
        let db = Db::embedded();
        let year = crate::current_year_at(NOW);
        let filter = crate::Filter::default();
        let mut seeds: Vec<String> = [HONDA, FORD, "5YJ3E1EA7KF317000", "JH4KA8260MC000000"]
            .map(str::to_owned)
            .into();
        seeds.extend(crate::generate(db, 120, 11, &filter, NOW, year));
        seeds.extend(db.cover().into_iter().filter(|s| s.len() == 17).take(100));
        let mut repeating = Vec::new();
        for (k, seed) in seeds.into_iter().enumerate() {
            repeating.push(seed.clone());
            let Some(clean) = with_check_digit(&seed) else {
                continue;
            };
            for step in 1..=if k < 4 { 300 } else { 12 } {
                let mut sibling = clean.clone().into_bytes();
                let serial = (100_000 + step * 7_919 % 900_000).to_string();
                for (c, digit) in sibling[11..].iter_mut().zip(serial.bytes()) {
                    if c.is_ascii_digit() {
                        *c = digit;
                    }
                }
                repeating.extend(with_check_digit(&String::from_utf8(sibling).unwrap()));
            }
            let mut wrong = clean.clone().into_bytes();
            wrong[8] = if wrong[8] == b'1' { b'2' } else { b'1' };
            repeating.push(String::from_utf8(wrong).unwrap());
            repeating.push(format!("  {}\t", clean.to_ascii_lowercase()));
            repeating.push(clean[..11].to_string());
        }
        let mut vins = repeating.clone();
        vins.extend(crate::generate(db, 3_000, 12, &filter, NOW, year));
        let distinct = repeating.len()..vins.len();
        vins.extend(["", "INVALID", "1HGCM82633A00435Ł", "1HGCM82633A0043521"].map(str::to_owned));
        vins.extend(repeating.into_iter().rev());
        let years = (0..vins.len())
            .map(|row| [None, Some(2010), None, Some(1979), None, Some(2003)][row % 6])
            .collect();
        (vins, years, distinct)
    }

    fn all_columns() -> Vec<IdMeta> {
        let db = Db::embedded();
        let ids: Vec<ColumnSpec> = crate::all_public_ids(db)
            .into_iter()
            .map(ColumnSpec::Id)
            .collect();
        resolve_columns(db, &ids).expect("public columns")
    }

    #[test]
    fn grouped_rows_decode_as_every_row_does() {
        if !loaded() {
            return;
        }
        let (vins, years, _) = mixed_input();
        let vins: Vec<&str> = vins.iter().map(String::as_str).collect();
        let metas = all_columns();
        let n = vins.len();
        // The input exercises both kinds of group: one copied from its clean
        // first row, and one decoded row by row because its first row was not.
        let (mut copied, mut decoded) = (false, false);
        for range in [
            0..n,
            0..REPEATS_MIN_ROWS,
            n / 3..n / 3 + 5_000,
            n - 3_000..n,
        ] {
            for years in [None, Some(&years[range.clone()])] {
                let vins = &vins[range.clone()];
                let ((model_year, columns), clean) =
                    decode_rows(vins, years, &metas, NOW, false).expect("direct");
                let repeats = Repeats::group(vins, years);
                let first_rows = repeats.first.clone();
                let (reused_year, reused) = repeats
                    .decode(vins, years, &metas, NOW, false)
                    .expect("reused");
                assert_eq!(reused_year, model_year, "rows {range:?}");
                assert_eq!(reused.len(), columns.len());
                for ((got, want), meta) in reused.iter().zip(&columns).zip(&metas) {
                    assert_eq!(got, want, "column {} of rows {range:?}", meta.name);
                }
                for (row, &first) in first_rows.iter().enumerate() {
                    if first as usize != row {
                        copied |= clean[first as usize];
                        decoded |= !clean[first as usize];
                    }
                }
            }
        }
        assert!(copied && decoded);
    }

    #[test]
    fn only_repeating_batches_take_the_grouped_path() {
        if !loaded() {
            return;
        }
        let (vins, years, distinct) = mixed_input();
        let vins: Vec<&str> = vins.iter().map(String::as_str).collect();
        assert!(distinct.len() > REPEATS_MIN_ROWS);
        assert!(Repeats::find(&vins[..4_096], Some(&years[..4_096])).is_some());
        assert!(Repeats::find(&vins[distinct], None).is_none());
        assert!(Repeats::find(&vins[..REPEATS_MIN_ROWS - 1], None).is_none());
    }

    #[test]
    fn a_batch_decodes_the_same_whichever_way_it_goes() {
        if !loaded() {
            return;
        }
        let (vins, years, _) = mixed_input();
        let input = batch(vec![
            utf8(
                "vin",
                &vins.iter().map(|v| Some(v.as_str())).collect::<Vec<_>>(),
            ),
            i32s("year", &years),
        ]);
        let specs: Vec<ColumnSpec> = all_columns().iter().map(|m| ColumnSpec::Id(m.id)).collect();
        let decoder = ArrowDecoder::new_at(&input.schema(), &opts(specs), NOW).expect("decoder");
        for rows in [2_500, 4_096, 9_000] {
            for start in (0..input.num_rows()).step_by(rows) {
                let part = input.slice(start, rows.min(input.num_rows() - start));
                let got = decoder.decode_batch(&part).expect("decode");
                let vin = part.column(0).as_string::<i32>();
                let part_vins: Vec<&str> = vin.iter().map(|v| v.unwrap_or("")).collect();
                let part_years = &years[start..start + part.num_rows()];
                let ((model_year, columns), _) =
                    decode_rows(&part_vins, Some(part_years), decoder.columns(), NOW, false)
                        .expect("direct");
                assert_eq!(got.column(2).as_ref(), &Int32Array::from(model_year));
                for (got, want) in got.columns()[3..].iter().zip(&columns) {
                    assert_eq!(got, want, "rows {start}..+{rows}");
                }
            }
        }
    }

    #[test]
    fn set_bits_matches_boolean_buffer_builder() {
        let runs: &[(bool, usize)] = &[
            (false, 0),
            (true, 1),
            (false, 2),
            (true, 3),
            (false, 5),
            (true, 17),
            (false, 8),
            (true, 64),
            (false, 1),
            (true, 2),
            (false, 9),
            (true, 31),
            (false, 4),
            (true, 9),
        ];
        let total: usize = runs.iter().map(|&(_, n)| n).sum();
        let mut builder = arrow_buffer::BooleanBufferBuilder::new(total);
        let mut bits = vec![0u8; total.div_ceil(8)];
        let mut pos = 0;
        for &(valid, n) in runs {
            builder.append_n(n, valid);
            if valid {
                set_bits(&mut bits, pos, n);
            }
            pos += n;
        }
        let want = builder.finish();
        let got = arrow_buffer::BooleanBuffer::new(arrow_buffer::Buffer::from_vec(bits), 0, total);
        assert_eq!(got, want);
    }

    #[test]
    fn fill_repeated_bytes_matches_repeat() {
        for value in [b"".as_slice(), b"4", b"AB", b"Not Applicable"] {
            for count in [0, 1, 2, 3, 7, 16, 33] {
                let mut buf = b"prefix".to_vec();
                fill_repeated_bytes(&mut buf, value, count);
                let mut want = b"prefix".to_vec();
                for _ in 0..count {
                    want.extend_from_slice(value);
                }
                assert_eq!(buf, want, "value={value:?} count={count}");
            }
        }
    }

    #[test]
    fn raw_string_column_matches_dense_and_sparse_shapes() {
        // Dense (no nulls), leading null, middle gap, empty string, trailing nulls,
        // and growth past initial capacity.
        let mut dense = RawStringColumn::new(3, 0, "a");
        dense.push(1, "");
        dense.push(2, "longer value here");
        dense.finish_rows(3);
        let arr = dense.finish();
        assert_eq!(arr.null_count(), 0);
        assert_eq!(arr.len(), 3);
        assert_eq!(arr.value(0), "a");
        assert_eq!(arr.value(1), "");
        assert_eq!(arr.value(2), "longer value here");

        let mut sparse = RawStringColumn::new(4, 2, "x");
        sparse.push(5, "hello");
        sparse.push(6, "");
        sparse.push(11, "past-capacity");
        sparse.finish_rows(14);
        let arr = sparse.finish();
        assert_eq!(arr.len(), 14);
        assert_eq!(arr.null_count(), 10);
        for row in [0, 1, 3, 4, 7, 8, 9, 10, 12, 13] {
            assert!(arr.is_null(row), "row {row} should be null");
        }
        assert_eq!(arr.value(2), "x");
        assert_eq!(arr.value(5), "hello");
        assert_eq!(arr.value(6), "");
        assert_eq!(arr.value(11), "past-capacity");

        // Lazy null bitmap creation followed by sequential pushes across
        // multiple bitmap byte boundaries past initial capacity.
        let mut grown = RawStringColumn::new(3, 0, "head");
        grown.push(1, "one");
        grown.push(3, "gap3");
        for row in 4..20 {
            grown.push(row, if row % 3 == 0 { "" } else { "v" });
        }
        let arr = grown.finish();
        let expected_vals: Vec<Option<&str>> = (0..20)
            .map(|row| match row {
                0 => Some("head"),
                1 => Some("one"),
                2 => None,
                3 => Some("gap3"),
                r if r % 3 == 0 => Some(""),
                _ => Some("v"),
            })
            .collect();
        let expected = StringArray::from(expected_vals);
        assert_eq!(arr.values().as_slice(), expected.values().as_slice());
        assert_eq!(arr.offsets().as_ref(), expected.offsets().as_ref());
        assert_eq!(arr.null_count(), expected.null_count());
        assert_eq!(
            arr.nulls().unwrap().buffer().as_slice(),
            expected.nulls().unwrap().buffer().as_slice()
        );
    }

    #[test]
    fn raw_string_column_finish_updates_bpr_hint_and_lazy_reserves_without_realloc() {
        let cap = 256;
        // Batch 1: 20 bytes per row (distinct from the initial clamp(8, 32) only
        // when values exceed 32 bytes; use 41-byte values so we prove bpr_hint
        // actually updates from finish()).
        let long_val = "0123456789abcdefghijklmnopqrstuvwxyzABCDE"; // 41 bytes
        assert_eq!(long_val.len(), 41);
        let mut col = RawStringColumn::new(cap, 0, long_val);
        assert_eq!(col.bpr_hint, 32);
        for row in 1..cap {
            col.push(row, long_val);
        }
        let arr1 = col.finish();
        assert_eq!(arr1.len(), cap);
        assert_eq!(col.bpr_hint, 41);
        assert_eq!(col.values.capacity(), 0);
        assert_eq!(col.offsets.capacity(), 1);
        assert_eq!(col.len, 0);

        // Finishing an empty batch preserves bpr_hint and allocates nothing.
        let empty = col.finish();
        assert_eq!(empty.len(), 0);
        assert_eq!(col.bpr_hint, 41);
        assert_eq!(col.values.capacity(), 0);
        assert_eq!(col.offsets.capacity(), 1);

        // Batch 2 (dense): first push pre-reserves full values + offsets with
        // zero intermediate reallocs across the remaining 255 pushes.
        col.push(0, long_val);
        let vptr = col.values.as_ptr();
        let vcap = col.values.capacity();
        let optr = col.offsets.as_ptr();
        let ocap = col.offsets.capacity();
        assert!(vcap >= cap * 41, "vcap={vcap}");
        assert!(ocap > cap, "ocap={ocap}");
        for row in 1..cap {
            col.push(row, long_val);
            assert_eq!(col.values.as_ptr(), vptr, "values reallocated at row {row}");
            assert_eq!(col.values.capacity(), vcap);
            assert_eq!(
                col.offsets.as_ptr(),
                optr,
                "offsets reallocated at row {row}"
            );
            assert_eq!(col.offsets.capacity(), ocap);
        }
        let arr2 = col.finish();
        assert_eq!(arr2.len(), cap);
        assert_eq!(arr2.null_count(), 0);
        assert_eq!(arr2.values().as_slice(), arr1.values().as_slice());
        assert_eq!(arr2.offsets().as_ref(), arr1.offsets().as_ref());

        // Batch 3 (sparse: leading null gap, middle gap, empty strings, trailing nulls):
        // first push still pre-reserves once with zero reallocs and matches StringArray.
        let mut expected_vals: Vec<Option<&str>> = vec![None; cap];
        let mut first_alloc: Option<(*const u8, usize, *const i32, usize)> = None;
        for (row, slot) in expected_vals.iter_mut().enumerate() {
            let val = match row {
                0..=2 | 10..=14 | 250..=255 => None,
                r if r % 7 == 0 => Some(""),
                _ => Some(long_val),
            };
            *slot = val;
            if let Some(s) = val {
                col.push(row, s);
                match first_alloc {
                    None => {
                        let s_vcap = col.values.capacity();
                        let s_ocap = col.offsets.capacity();
                        assert!(s_vcap >= cap * 41, "sparse vcap={s_vcap}");
                        assert!(s_ocap > cap, "sparse ocap={s_ocap}");
                        first_alloc =
                            Some((col.values.as_ptr(), s_vcap, col.offsets.as_ptr(), s_ocap));
                    }
                    Some((s_vptr, s_vcap, s_optr, s_ocap)) => {
                        assert_eq!(col.values.as_ptr(), s_vptr);
                        assert_eq!(col.values.capacity(), s_vcap);
                        assert_eq!(col.offsets.as_ptr(), s_optr);
                        assert_eq!(col.offsets.capacity(), s_ocap);
                    }
                }
            }
        }
        col.finish_rows(cap);
        let arr3 = col.finish();
        let expected3 = StringArray::from(expected_vals);
        assert_eq!(arr3.len(), expected3.len());
        assert_eq!(arr3.values().as_slice(), expected3.values().as_slice());
        assert_eq!(arr3.offsets().as_ref(), expected3.offsets().as_ref());
        assert_eq!(arr3.null_count(), expected3.null_count());
        assert_eq!(
            arr3.nulls().unwrap().buffer().as_slice(),
            expected3.nulls().unwrap().buffer().as_slice()
        );
        assert!(col.bpr_hint < 41 && col.bpr_hint >= 1);

        // Batch 4: all empty strings clamp bpr_hint to 1, and repeated init uses max(1).
        for row in 0..cap {
            col.push(row, "");
        }
        let arr4 = col.finish();
        assert_eq!(arr4.len(), cap);
        assert_eq!(arr4.values().len(), 0);
        assert_eq!(col.bpr_hint, 1);

        let rep_empty = RawStringColumn::new_repeated(16, 4, "");
        assert_eq!(rep_empty.bpr_hint, 1);
        let rep_nonempty = RawStringColumn::new_repeated(16, 4, "hello");
        assert_eq!(rep_nonempty.bpr_hint, 5);
    }

    #[test]
    fn fused_gather_strings_exact_layout_across_chunk_shapes_and_tails() {
        let make_const = |value: &'static str, rows: usize| ArrowColumn::ConstStr {
            value,
            capacity: rows,
            rows,
        };
        let make_empty = |rows: usize| ArrowColumn::Empty {
            dtype: IdsDType::Str,
            capacity: rows,
            rows,
        };
        let make_str = |vals: &[Option<&str>]| {
            let mut col: Option<RawStringColumn> = None;
            for (i, v) in vals.iter().enumerate() {
                if let Some(s) = v {
                    match &mut col {
                        Some(c) => c.push(i, s),
                        None => col = Some(RawStringColumn::new(vals.len(), i, s)),
                    }
                }
            }
            let mut c = col.expect("at least one non-null value");
            c.finish_rows(vals.len());
            ArrowColumn::Str(c)
        };
        let assert_exact = |got_arr: ArrayRef, expected_vals: &[Option<&str>]| {
            let got = got_arr.as_string::<i32>();
            let want = StringArray::from(expected_vals.to_vec());
            assert_eq!(got.len(), want.len());
            assert_eq!(got.values().as_slice(), want.values().as_slice());
            assert_eq!(got.offsets().as_ref(), want.offsets().as_ref());
            assert_eq!(got.null_count(), want.null_count());
            match (got.nulls(), want.nulls()) {
                (Some(gn), Some(wn)) => {
                    assert_eq!(gn.buffer().as_slice(), wn.buffer().as_slice());
                }
                (None, None) => {}
                (g, w) => panic!("null buffer presence mismatch: got={g:?} want={w:?}"),
            }
        };

        // Test both power-of-2 and non-power-of-2 chunk sizes, with tails covering
        // 0..=7 mod 8, mixing ConstStr, empty ConstStr, dense Str, sparse Str, and Empty.
        for chunk_rows in [1usize, 3, 4, 5, 7, 8, 9, 13, 16] {
            for tail_rows in [0usize, 1, 2, 3, 4, 5, 6, 7] {
                if tail_rows > chunk_rows {
                    continue;
                }
                let mut chunks = Vec::new();
                let mut flat: Vec<Option<&str>> = Vec::new();
                // Chunk 0: non-empty ConstStr
                chunks.push(make_const("HONDA", chunk_rows));
                flat.extend(std::iter::repeat_n(Some("HONDA"), chunk_rows));
                // Chunk 1: dense Str (no nulls, includes empty string)
                let dense_src: Vec<Option<&str>> = (0..chunk_rows)
                    .map(|i| Some(if i % 3 == 0 { "" } else { "FORD" }))
                    .collect();
                chunks.push(make_str(&dense_src));
                flat.extend(dense_src);
                // Chunk 2: empty-string ConstStr
                chunks.push(make_const("", chunk_rows));
                flat.extend(std::iter::repeat_n(Some(""), chunk_rows));
                // Chunk 3: all-null Empty
                chunks.push(make_empty(chunk_rows));
                flat.extend(std::iter::repeat_n(None, chunk_rows));
                // Chunk 4: sparse Str with nulls and multi-length strings
                let sparse_src: Vec<Option<&str>> = (0..chunk_rows)
                    .map(|i| match i % 4 {
                        0 => Some("A"),
                        1 => None,
                        2 => Some("LONG_STRING_OVER_SIXTEEN_BYTES"),
                        _ => Some(""),
                    })
                    .collect();
                chunks.push(make_str(&sparse_src));
                flat.extend(sparse_src);
                // Optional short trailing chunk
                if tail_rows > 0 {
                    let tail_src: Vec<Option<&str>> = (0..tail_rows)
                        .map(|i| (i % 2 == 0).then_some("TAIL"))
                        .collect();
                    chunks.push(make_str(&tail_src));
                    flat.extend(tail_src);
                }

                let total = flat.len();
                // Deterministic bijection scrambling across chunks so each 8-row group mixes kinds.
                let stride_perm: Vec<u32> =
                    (0..total).map(|i| ((i * 7 + 3) % total) as u32).collect();
                let is_bijection = stride_perm
                    .iter()
                    .copied()
                    .collect::<std::collections::HashSet<_>>()
                    .len()
                    == total;
                let inv: Vec<u32> = if is_bijection {
                    stride_perm
                } else {
                    (0..total).rev().map(|i| i as u32).collect()
                };
                let expected: Vec<Option<&str>> = inv.iter().map(|&p| flat[p as usize]).collect();
                let got = fused_gather_strings(chunks, total, chunk_rows, &inv, "mixed")
                    .expect("gather mixed");
                assert_exact(got, &expected);
            }
        }

        // Dense (!any_nulls) path with ConstStr + Str across pow2 and non-pow2 chunk_rows
        // and total_rows not divisible by 8 (tails of 1, 3, 7, plus exact multiple 0 and 8).
        for (chunk_rows, tail_rows) in [(4usize, 0usize), (4, 1), (4, 3), (5, 2), (7, 4), (8, 7)] {
            let mut chunks = vec![
                make_const("ALPHA", chunk_rows),
                make_const("BETA_VALUE", chunk_rows),
            ];
            let mut flat = vec![Some("ALPHA"); chunk_rows];
            flat.extend(std::iter::repeat_n(Some("BETA_VALUE"), chunk_rows));
            if tail_rows > 0 {
                let tail_src: Vec<Option<&str>> = (0..tail_rows)
                    .map(|i| Some(if i % 2 == 0 { "Z" } else { "" }))
                    .collect();
                chunks.push(make_str(&tail_src));
                flat.extend(tail_src);
            }
            let total = flat.len();
            let inv: Vec<u32> = (0..total).rev().map(|i| i as u32).collect();
            let expected: Vec<Option<&str>> = inv.iter().map(|&p| flat[p as usize]).collect();
            let got = fused_gather_strings(chunks, total, chunk_rows, &inv, "dense")
                .expect("gather dense");
            assert_exact(got, &expected);
        }

        // Empty batch (total_rows == 0).
        let empty =
            fused_gather_strings(vec![make_empty(0)], 0, 0, &[], "empty").expect("gather empty");
        assert_exact(empty, &[]);

        // 16-row path: cover every tail 0..=15 mod 16 for BOTH ALL_STR (dense + nullable)
        // and mixed views (dense + nullable), across pow2 (16) and non-pow2 (17) chunk_rows.
        for chunk_rows in [16usize, 17usize] {
            for tail in 0..=15usize {
                for with_nulls in [false, true] {
                    // ALL_STR chunks (every chunk is ArrowColumn::Str).
                    let make_vals = |len: usize, seed: usize| -> Vec<Option<&'static str>> {
                        (0..len)
                            .map(|i| match (i + seed) % 5 {
                                0 if with_nulls => None,
                                1 => Some(""),
                                2 => Some("X"),
                                3 => Some("SHORT_STR"),
                                _ => Some("LONGER_PAYLOAD_OVER_SIXTEEN_BYTES"),
                            })
                            .collect()
                    };
                    let c0 = make_vals(chunk_rows, 0);
                    let c1 = make_vals(chunk_rows, 2);
                    let c_tail = make_vals(tail, 4);
                    let mut all_str_chunks = vec![make_str(&c0), make_str(&c1)];
                    let mut flat = Vec::new();
                    flat.extend_from_slice(&c0);
                    flat.extend_from_slice(&c1);
                    if tail > 0 {
                        all_str_chunks.push(make_str(&c_tail));
                        flat.extend_from_slice(&c_tail);
                    }
                    let total = flat.len();
                    let inv: Vec<u32> = (0..total).rev().map(|i| i as u32).collect();
                    let expected: Vec<Option<&str>> =
                        inv.iter().map(|&p| flat[p as usize]).collect();
                    let got =
                        fused_gather_strings(all_str_chunks, total, chunk_rows, &inv, "all_str")
                            .expect("gather all_str");
                    assert_exact(got, &expected);

                    // Mixed views (ConstStr + Str + optional Empty) with exact same total % 16 == tail.
                    let m0: Vec<Option<&'static str>> = if with_nulls {
                        vec![None; chunk_rows]
                    } else {
                        vec![Some("CONST_ALPHA"); chunk_rows]
                    };
                    let mut mixed_chunks = vec![
                        if with_nulls {
                            make_empty(chunk_rows)
                        } else {
                            make_const("CONST_ALPHA", chunk_rows)
                        },
                        make_str(&c1),
                    ];
                    let mut mflat = Vec::new();
                    mflat.extend_from_slice(&m0);
                    mflat.extend_from_slice(&c1);
                    if tail > 0 {
                        mixed_chunks.push(make_str(&c_tail));
                        mflat.extend_from_slice(&c_tail);
                    }
                    let mtotal = mflat.len();
                    let minv: Vec<u32> = (0..mtotal).rev().map(|i| i as u32).collect();
                    let mexpected: Vec<Option<&str>> =
                        minv.iter().map(|&p| mflat[p as usize]).collect();
                    let mgot =
                        fused_gather_strings(mixed_chunks, mtotal, chunk_rows, &minv, "mixed16")
                            .expect("gather mixed16");
                    assert_exact(mgot, &mexpected);
                }
            }
        }

        // Exact 0-row tail when mixing ConstStr and Empty, checking overflow guard without allocation.
        let err = fused_gather_strings(
            vec![make_const("abcd", (i32::MAX as usize / 4) + 1)],
            0,
            1,
            &[],
            "huge",
        )
        .expect_err("must reject > 2 GiB ConstStr");
        assert!(err.to_string().contains("exceeds 2 GiB"), "err={err}");
    }

    #[test]
    fn concat_string_columns_matches_arrow_concat_oracle() {
        let make_const = |value: &'static str, rows: usize| ArrowColumn::ConstStr {
            value,
            capacity: rows,
            rows,
        };
        let make_empty = |rows: usize| ArrowColumn::Empty {
            dtype: IdsDType::Str,
            capacity: rows,
            rows,
        };
        let make_str = |vals: &[Option<&str>]| {
            let mut col: Option<RawStringColumn> = None;
            for (i, v) in vals.iter().enumerate() {
                if let Some(s) = v {
                    match &mut col {
                        Some(c) => c.push(i, s),
                        None => col = Some(RawStringColumn::new(vals.len(), i, s)),
                    }
                }
            }
            let mut c = col.expect("at least one non-null value");
            c.finish_rows(vals.len());
            ArrowColumn::Str(c)
        };
        let clone_col = |c: &ArrowColumn| match c {
            ArrowColumn::Empty { dtype, rows, .. } => ArrowColumn::Empty {
                dtype: *dtype,
                capacity: *rows,
                rows: *rows,
            },
            ArrowColumn::ConstStr { value, rows, .. } => ArrowColumn::ConstStr {
                value,
                capacity: *rows,
                rows: *rows,
            },
            ArrowColumn::Str(s) => ArrowColumn::Str(RawStringColumn {
                values: s.values.clone(),
                offsets: s.offsets.clone(),
                nulls: s.nulls.clone(),
                len: s.len,
                capacity: s.capacity,
                bpr_hint: s.bpr_hint,
                has_valid_empty: s.has_valid_empty,
            }),
            _ => unreachable!(),
        };
        let check = |chunks: Vec<ArrowColumn>, label: &str| {
            let total_rows: usize = chunks
                .iter()
                .map(|c| match c {
                    ArrowColumn::Empty { rows, .. } => *rows,
                    ArrowColumn::ConstStr { rows, .. } => *rows,
                    ArrowColumn::Str(s) => s.len as usize,
                    _ => unreachable!(),
                })
                .sum();
            let parts: Vec<ArrayRef> = chunks.iter().map(|c| clone_col(c).into_array()).collect();
            let refs: Vec<&dyn Array> = parts.iter().map(Arc::as_ref).collect();
            let want_arr = if parts.is_empty() {
                new_empty_array(&DataType::Utf8)
            } else {
                concat(&refs).expect("oracle concat")
            };
            let got_arr = concat_string_columns(chunks, total_rows, label).expect("direct concat");
            got_arr.to_data().validate_full().expect("valid array");
            let got = got_arr.as_string::<i32>();
            let want = want_arr.as_string::<i32>();
            assert_eq!(got.len(), want.len(), "{label}: len");
            assert_eq!(
                got.values().as_slice(),
                want.values().as_slice(),
                "{label}: values"
            );
            assert_eq!(
                got.offsets().as_ref(),
                want.offsets().as_ref(),
                "{label}: offsets"
            );
            assert_eq!(got.null_count(), want.null_count(), "{label}: null_count");
            match (got.nulls(), want.nulls()) {
                (Some(gn), Some(wn)) => {
                    assert_eq!(
                        gn.buffer().as_slice(),
                        wn.buffer().as_slice(),
                        "{label}: nulls bitmap"
                    );
                }
                (None, None) => {}
                (g, w) => panic!("{label}: null buffer mismatch got={g:?} want={w:?}"),
            }
        };

        let dense_vals = |n: usize, tag: &'static str| -> Vec<Option<&'static str>> {
            (0..n)
                .map(|i| Some(if i % 3 == 0 { "" } else { tag }))
                .collect()
        };
        let sparse_vals = |n: usize, seed: usize| -> Vec<Option<&'static str>> {
            (0..n)
                .map(|i| match (i + seed) % 7 {
                    0 | 3 => None,
                    1 => Some(""),
                    2 => Some("A"),
                    4 => Some("MID_LEN_STR"),
                    _ => Some("LONG_PAYLOAD_OVER_SIXTEEN_BYTES"),
                })
                .collect()
        };

        // 1. No nulls: aligned & unaligned chunk lengths mixing ConstStr, empty ConstStr, dense Str.
        check(
            vec![
                make_const("HONDA", 8),
                make_str(&dense_vals(5, "FORD")),
                make_const("", 3),
                make_str(&dense_vals(16, "TOYOTA")),
                make_const("BMW", 0),
                make_str(&dense_vals(1, "KIA")),
            ],
            "dense-mixed",
        );

        // 2. With nulls: starts aligned, then hits unaligned offsets across >64-row chunks (exercises u64 shift loop).
        check(
            vec![
                make_str(&sparse_vals(73, 0)),
                make_empty(3),
                make_const("CONST", 5),
                make_str(&sparse_vals(65, 2)),
                make_str(&dense_vals(9, "DENSE")),
                make_empty(0),
                make_str(&sparse_vals(8, 5)),
                make_empty(16),
                make_str(&sparse_vals(1, 1)),
                make_const("", 4),
                make_str(&sparse_vals(72, 3)),
            ],
            "nullable-mixed-unaligned",
        );

        // 3. Starts with Empty (unaligned offset 3), followed by Str with trailing unused bits masked.
        let mut dirty = match make_str(&sparse_vals(70, 4)) {
            ArrowColumn::Str(s) => s,
            _ => unreachable!(),
        };
        if let Some(bits) = &mut dirty.nulls {
            // Dirty the 2 unused top bits of the last byte (70 % 8 == 6).
            let last = bits.last_mut().unwrap();
            *last |= 0b1100_0000;
        }
        check(
            vec![make_empty(3), ArrowColumn::Str(dirty), make_const("END", 6)],
            "dirty-trailing-null-bits",
        );

        // 4. All-Empty chunks (aligned and unaligned).
        check(
            vec![make_empty(5), make_empty(0), make_empty(11)],
            "all-empty",
        );

        // 5. Total rows == 0 across multiple zero-row chunks.
        check(
            vec![make_empty(0), make_const("X", 0)],
            "all-zero-row-chunks",
        );

        // 6. Aligned byte boundaries (multiples of 8) for all chunk types.
        check(
            vec![
                make_str(&sparse_vals(64, 0)),
                make_const("ALIGNED", 16),
                make_empty(8),
                make_str(&sparse_vals(72, 1)),
                make_str(&dense_vals(24, "OK")),
            ],
            "nullable-aligned",
        );

        // 7. > 2 GiB guard without allocation.
        let err = concat_string_columns(
            vec![make_const("abcd", (i32::MAX as usize / 4) + 1)],
            (i32::MAX as usize / 4) + 1,
            "huge",
        )
        .expect_err("must reject > 2 GiB ConstStr");
        assert!(err.to_string().contains("exceeds 2 GiB"), "err={err}");
    }

    #[test]
    fn fill_string_runs_validity_batching_exact_null_bitmap() {
        let src: ArrayRef = Arc::new(StringArray::from(vec![
            Some("a"),
            Some("bb"),
            Some("cccccccccccccccccc"),
            Some(""),
            None,
        ]));
        for start_pad in 0..8u32 {
            for run_len in 1..=20u32 {
                let mut runs = Vec::new();
                let mut expected: Vec<Option<&str>> = Vec::new();
                if start_pad > 0 {
                    runs.push((4, start_pad));
                    expected.extend(std::iter::repeat_n(None, start_pad as usize));
                }
                for step in 0..6u32 {
                    let s = step % 4;
                    let val = src.as_string::<i32>().value(s as usize);
                    runs.push((s, run_len));
                    expected.extend(std::iter::repeat_n(Some(val), run_len as usize));
                    let gap = (step % 3) + 1;
                    runs.push((4, gap));
                    expected.extend(std::iter::repeat_n(None, gap as usize));
                }
                // Trailing valid singletons and a multi-byte run to test final flush.
                runs.push((0, 1));
                expected.push(Some("a"));
                runs.push((1, 1));
                expected.push(Some("bb"));
                runs.push((2, run_len));
                expected.extend(std::iter::repeat_n(
                    Some("cccccccccccccccccc"),
                    run_len as usize,
                ));
                let rows = expected.len();
                let out = Runs {
                    runs,
                    rows,
                    distinct: 5,
                }
                .gather(&[Arc::clone(&src)], false);
                let got = out[0].as_string::<i32>();
                let want = StringArray::from(expected);
                assert_eq!(got.value_data(), want.value_data());
                assert_eq!(got.value_offsets(), want.value_offsets());
                assert_eq!(got.null_count(), want.null_count());
                assert_eq!(
                    got.nulls().unwrap().buffer().as_slice(),
                    want.nulls().unwrap().buffer().as_slice(),
                    "start_pad={start_pad} run_len={run_len}"
                );
            }
        }
    }

    #[test]
    fn dictionary_output_matches_utf8_on_small_empty_and_all_null_batches() {
        if !loaded() {
            return;
        }
        let specs = all_columns()
            .into_iter()
            .map(|m| ColumnSpec::Id(m.id))
            .collect::<Vec<_>>();
        let dict_opts = ArrowOpts {
            columns: specs.clone(),
            dictionary: true,
            ..Default::default()
        };
        let flat_opts = opts(specs);

        for input in [
            batch(vec![utf8("vin", &[])]),
            batch(vec![
                utf8(
                    "vin",
                    &[Some(HONDA), Some(FORD), None, Some("nope"), Some("")],
                ),
                i32s("year", &[None, None, Some(2010), None, None]),
            ]),
        ] {
            let flat_dec = ArrowDecoder::new_at(&input.schema(), &flat_opts, NOW).expect("flat");
            let dict_dec = ArrowDecoder::new_at(&input.schema(), &dict_opts, NOW).expect("dict");
            let flat = flat_dec.decode_batch(&input).expect("flat decode");
            let dict = dict_dec.decode_batch(&input).expect("dict decode");
            assert_eq!(dict.num_rows(), flat.num_rows());
            assert_eq!(dict.schema().fields().len(), flat.schema().fields().len());
            assert_eq!(dict.column(0).data_type(), &DataType::Utf8);
            let mut saw_dict = false;
            let mut saw_all_null_dict = false;
            for (ci, (df, ff)) in dict
                .schema()
                .fields()
                .iter()
                .zip(flat.schema().fields())
                .enumerate()
            {
                assert_eq!(df.name(), ff.name());
                assert_eq!(df.metadata(), ff.metadata());
                let da = dict.column(ci);
                let fa = flat.column(ci);
                da.to_data().validate_full().expect("valid array");
                if matches!(df.data_type(), DataType::Dictionary(k, v) if **k == DataType::Int32 && **v == DataType::Utf8)
                {
                    saw_dict = true;
                    if da.null_count() == da.len() {
                        saw_all_null_dict = true;
                    }
                    let back = cast(da, &DataType::Utf8).expect("cast dict to utf8");
                    assert_eq!(back.as_ref(), fa.as_ref(), "column {}", df.name());
                } else {
                    assert_eq!(df.data_type(), ff.data_type());
                    assert_eq!(da.as_ref(), fa.as_ref(), "column {}", df.name());
                }
            }
            assert!(saw_dict);
            assert!(saw_all_null_dict);
        }
    }

    #[test]
    fn dictionary_output_matches_utf8_across_repeating_and_non_repeating_batches() {
        if !loaded() {
            return;
        }
        let (vins, years, distinct) = mixed_input();
        let input = batch(vec![
            utf8(
                "vin",
                &vins.iter().map(|v| Some(v.as_str())).collect::<Vec<_>>(),
            ),
            i32s("year", &years),
        ]);
        let specs: Vec<ColumnSpec> = all_columns().iter().map(|m| ColumnSpec::Id(m.id)).collect();
        let flat_dec =
            ArrowDecoder::new_at(&input.schema(), &opts(specs.clone()), NOW).expect("flat");
        let dict_dec = ArrowDecoder::new_at(
            &input.schema(),
            &ArrowOpts {
                columns: specs,
                dictionary: true,
                ..Default::default()
            },
            NOW,
        )
        .expect("dict");
        // Exercise both the repeating `Runs::dict_strings` path and the
        // non-repeating `chunks_to_dict` path.
        for slice in [
            input.slice(0, 4_096),
            input.slice(distinct.start, distinct.len()),
        ] {
            let flat = flat_dec.decode_batch(&slice).expect("flat decode");
            let dict = dict_dec.decode_batch(&slice).expect("dict decode");
            for (ci, (df, _ff)) in dict
                .schema()
                .fields()
                .iter()
                .zip(flat.schema().fields())
                .enumerate()
            {
                let da = dict.column(ci);
                let fa = flat.column(ci);
                da.to_data().validate_full().expect("valid array");
                if matches!(df.data_type(), DataType::Dictionary(k, v) if **k == DataType::Int32 && **v == DataType::Utf8)
                {
                    let back = cast(da, &DataType::Utf8).expect("cast dict to utf8");
                    assert_eq!(back.as_ref(), fa.as_ref(), "column {}", df.name());
                } else {
                    assert_eq!(da.as_ref(), fa.as_ref(), "column {}", df.name());
                }
            }
        }
    }

    #[test]
    fn fused_decode_rows_matches_sorted_concat_across_types_and_nulls() {
        if !loaded() {
            return;
        }
        // Unsorted >1,024 rows exercising multi-chunk fused gather/scatter across
        // strings (with nulls), dictionary strings, i64, f64, and all-null columns.
        let mut vins: Vec<String> = Vec::with_capacity(1_500);
        for i in 0..1_500 {
            match i % 5 {
                0 => vins.push(format!("5UXWX7C5XBA{:06}", 999_999 - i)),
                1 => vins.push(format!("1HGCM82633A{:06}", i)),
                2 => vins.push(format!("INVALID_VIN_{:05}", i)),
                3 => vins.push(format!("1FTFW1ET5DF{:06}", 500_000 - i)),
                _ => vins.push(format!("JH4KA8260MC{:06}", i)),
            }
        }
        let specs: Vec<ColumnSpec> = all_columns().iter().map(|m| ColumnSpec::Id(m.id)).collect();
        let vin_opts: Vec<Option<&str>> = vins.iter().map(|v| Some(v.as_str())).collect();
        let unsorted_batch = batch(vec![utf8("vin", &vin_opts)]);

        // Sorted twin avoids `order`/`inv` and uses the reference `concat` path.
        let mut perm: Vec<usize> = (0..vins.len()).collect();
        perm.sort_by_key(|&i| crate::locality_key(&vins[i]));
        let sorted_opts: Vec<Option<&str>> = perm.iter().map(|&i| Some(vins[i].as_str())).collect();
        let sorted_batch = batch(vec![utf8("vin", &sorted_opts)]);
        let mut inv = vec![0u32; perm.len()];
        for (sp, &oi) in perm.iter().enumerate() {
            inv[oi] = sp as u32;
        }
        let inv_arr = arrow_array::UInt32Array::from(inv);

        for dictionary in [false, true] {
            let dec = ArrowDecoder::new_at(
                &unsorted_batch.schema(),
                &ArrowOpts {
                    columns: specs.clone(),
                    dictionary,
                    ..Default::default()
                },
                NOW,
            )
            .expect("decoder");
            let fused = dec.decode_batch(&unsorted_batch).expect("fused decode");
            let sorted = dec.decode_batch(&sorted_batch).expect("sorted decode");
            assert_eq!(fused.num_columns(), sorted.num_columns());
            for ci in 0..fused.num_columns() {
                let fa = fused.column(ci);
                let sa = sorted.column(ci);
                fa.to_data().validate_full().expect("valid fused array");
                let expected =
                    arrow_select::take::take(sa.as_ref(), &inv_arr, None).expect("take sorted");
                if dictionary
                    && matches!(fa.data_type(), DataType::Dictionary(k, v) if **k == DataType::Int32 && **v == DataType::Utf8)
                {
                    let f_str = cast(fa, &DataType::Utf8).expect("cast fused dict");
                    let e_str = cast(&expected, &DataType::Utf8).expect("cast expected dict");
                    assert_eq!(
                        f_str.as_ref(),
                        e_str.as_ref(),
                        "dict column {} mismatch",
                        fused.schema().field(ci).name()
                    );
                } else {
                    assert_eq!(
                        fa.as_ref(),
                        expected.as_ref(),
                        "column {} mismatch",
                        fused.schema().field(ci).name()
                    );
                }
            }
        }
    }

    #[test]
    fn arrow_column_const_str_transitions_match_raw_string_column() {
        use std::borrow::Cow;
        let cases: &[(&[Option<&str>], usize)] = &[
            (
                &[
                    Some("Not Applicable"),
                    Some("Not Applicable"),
                    Some("Not Applicable"),
                ],
                3,
            ),
            (
                &[
                    Some("Not Applicable"),
                    Some("Not Applicable"),
                    Some("Other"),
                ],
                3,
            ),
            (&[Some("Not Applicable"), None, Some("Not Applicable")], 3),
            (
                &[Some("Not Applicable"), Some("Not Applicable"), None, None],
                4,
            ),
            (&[None, Some("Not Applicable")], 2),
        ];
        for (rows, total) in cases {
            let mut col = ArrowColumn::new(IdsDType::Str, *total);
            let mut raw: Option<RawStringColumn> = None;
            for (r, val) in rows.iter().enumerate() {
                if let Some(s) = val {
                    col.push_value(r, Cow::Borrowed(*s));
                    match &mut raw {
                        None => raw = Some(RawStringColumn::new(*total, r, s)),
                        Some(rc) => rc.push(r, s),
                    }
                }
            }
            col.finish_rows(*total);
            let mut rc = raw.expect("at least one non-null row");
            rc.finish_rows(*total);
            let got = col.into_array();
            let expected: ArrayRef = Arc::new(rc.into_array());
            got.to_data().validate_full().expect("valid array");
            assert_eq!(got.as_ref(), expected.as_ref(), "mismatch for {rows:?}");
        }
    }

    #[test]
    fn constant_columns_share_arrays_in_gather_and_decode_rows() {
        if !loaded() {
            return;
        }
        let distinct = 2_048usize;
        let vins: Vec<String> = (0..distinct)
            .map(|i| format!("1HGBH41JXMN{:06}", i))
            .collect();
        let specs: Vec<ColumnSpec> = all_columns().iter().map(|m| ColumnSpec::Id(m.id)).collect();
        for dictionary in [false, true] {
            // Repeating path (`Runs::gather`).
            let rep_vins: Vec<Option<&str>> = (0..4_096).map(|_| Some(HONDA)).collect();
            let rep_batch = batch(vec![utf8("vin", &rep_vins)]);
            let rep_dec = ArrowDecoder::new_at(
                &rep_batch.schema(),
                &ArrowOpts {
                    columns: specs.clone(),
                    dictionary,
                    ..Default::default()
                },
                NOW,
            )
            .expect("rep decoder");
            let rep_out = rep_dec.decode_batch(&rep_batch).expect("rep decode");
            // Verify constant string columns with identical values share one Arc.
            let mut seen = HashMap::<String, ArrayRef>::new();
            let mut shared_count = 0usize;
            for ci in 2..rep_out.num_columns() {
                let col = rep_out.column(ci);
                col.to_data().validate_full().expect("valid gathered array");
                if !dictionary && col.data_type() == &DataType::Utf8 && col.null_count() == 0 {
                    let s = col.as_string::<i32>();
                    if constant_string_value(s).is_some() {
                        let key = s.value(0).to_owned();
                        if let Some(prev) = seen.get(&key) {
                            assert!(
                                Arc::ptr_eq(prev, col),
                                "constant column {} did not share ArrayRef",
                                rep_out.schema().field(ci).name()
                            );
                            shared_count += 1;
                        } else {
                            seen.insert(key, Arc::clone(col));
                        }
                    }
                }
            }
            if !dictionary {
                assert!(shared_count > 0, "expected shared constant columns");
            }

            // Unsorted unique path (`decode_rows`).
            let uniq_vins: Vec<Option<&str>> = vins.iter().map(|v| Some(v.as_str())).collect();
            let uniq_batch = batch(vec![utf8("vin", &uniq_vins)]);
            let uniq_dec = ArrowDecoder::new_at(
                &uniq_batch.schema(),
                &ArrowOpts {
                    columns: specs.clone(),
                    dictionary,
                    ..Default::default()
                },
                NOW,
            )
            .expect("uniq decoder");
            let uniq_out = uniq_dec.decode_batch(&uniq_batch).expect("uniq decode");
            let mut seen_uniq = HashMap::<String, ArrayRef>::new();
            let mut shared_uniq = 0usize;
            for ci in 2..uniq_out.num_columns() {
                let col = uniq_out.column(ci);
                col.to_data().validate_full().expect("valid unique array");
                if !dictionary && col.data_type() == &DataType::Utf8 && col.null_count() == 0 {
                    let s = col.as_string::<i32>();
                    if constant_string_value(s).is_some() {
                        let key = s.value(0).to_owned();
                        if let Some(prev) = seen_uniq.get(&key) {
                            assert!(
                                Arc::ptr_eq(prev, col),
                                "unique constant column {} did not share ArrayRef",
                                uniq_out.schema().field(ci).name()
                            );
                            shared_uniq += 1;
                        } else {
                            seen_uniq.insert(key, Arc::clone(col));
                        }
                    }
                }
            }
            if !dictionary {
                assert!(
                    shared_uniq > 0,
                    "expected shared constant columns in decode_rows"
                );
            }
        }
    }

    #[test]
    fn working_bytes_counts_dictionary_buffers() {
        if !loaded() {
            return;
        }
        let vins = vec![Some(HONDA); 4_096];
        let input = batch(vec![utf8("vin", &vins)]);
        let d = ArrowDecoder::new_at(
            &input.schema(),
            &ArrowOpts {
                columns: ids(&[MAKE]),
                dictionary: true,
                ..Default::default()
            },
            NOW,
        )
        .expect("dict decoder");
        let out = d.decode_batch(&input).expect("decode");
        // Keys buffer alone is 4,096 * 4 = 16,384 bytes plus decoded_model_year
        // (16,384 bytes) plus dictionary values and passthrough VIN bytes.
        assert!(d.batch_working_bytes(&out) > 32_768);
    }

    #[cfg(feature = "parquet")]
    #[test]
    fn result_projection_push_raw_matches_push_full() {
        let Some(db) = Db::try_embedded() else {
            return;
        };
        let metas = resolve_columns(
            db,
            &crate::all_public_ids(db)
                .into_iter()
                .map(ColumnSpec::Id)
                .collect::<Vec<_>>(),
        )
        .expect("all columns");
        let proj = ResultProjection::new(&metas);
        let vins: Vec<String> = [
            "1HGCM82633A004352",
            "SAL00000000000000",
            "ZZZCM82633A004352",
            "5UXWX7C5XBA123456",
            "1FTFW1ET5DFC10312",
            "1HGCM82633A00435é",
            "",
        ]
        .into_iter()
        .map(String::from)
        .chain(db.cover())
        .collect();
        let cy = crate::current_year_at(NOW);
        let mut ws = crate::DecodeWorkspace::default();
        let mut got_cols = proj.columns(vins.len());
        let mut want_cols = proj.columns(vins.len());
        for vin in &vins {
            let raw = crate::decode_items_with_workspace(db, vin, NOW, cy, None, &mut ws);
            proj.push_raw(db, &mut got_cols, raw, &mut ws);
            let full = crate::decode_full(db, vin, NOW, cy, None);
            proj.push(&mut want_cols, &full);
        }
        let got = got_cols.finish();
        let want = want_cols.finish();
        assert_eq!(got.len(), want.len());
        for (ci, (g, w)) in got.iter().zip(&want).enumerate() {
            assert_eq!(g, w, "column index {ci} mismatch");
        }
    }

    #[test]
    fn runs_strings_and_primitives_cover_all_lengths_and_counts() {
        let alphabet: String = (0u8..80u8).map(|i| (b'a' + (i % 26)) as char).collect();
        let strings: Vec<Option<&str>> = (0..=80).map(|vlen| Some(&alphabet[..vlen])).collect();
        let mut with_nulls = strings.clone();
        with_nulls.push(None);
        let null_idx = 81u32;

        // Every (vlen = 0..=80, count = 1..=10) non-null and nullable run.
        for count in 1..=10u32 {
            let mut run_list = Vec::new();
            let mut expected_dense = Vec::new();
            for vlen in 0..=80u32 {
                run_list.push((vlen, count));
                for _ in 0..count {
                    expected_dense.push(Some(&alphabet[..vlen as usize]));
                }
            }
            let total = run_list.iter().map(|&(_, n)| n as usize).sum();
            let src_dense: ArrayRef = Arc::new(arrow_array::StringArray::from(strings.clone()));
            let out = Runs {
                runs: run_list.clone(),
                rows: total,
                distinct: strings.len(),
            }
            .gather(&[src_dense], false);
            let got = out[0].as_string::<i32>();
            let want = arrow_array::StringArray::from(expected_dense);
            assert_eq!(got.value_data(), want.value_data(), "dense count={count}");
            assert_eq!(
                got.value_offsets(),
                want.value_offsets(),
                "dense offsets count={count}"
            );
            assert_eq!(got.null_count(), 0, "dense null_count count={count}");
            assert!(got.nulls().is_none(), "dense nulls buffer count={count}");

            // Interleave null runs to exercise count == 1 and multi-bit validity writes
            // across byte boundaries.
            let mut null_runs = Vec::new();
            let mut expected_nullable = Vec::new();
            for vlen in 0..=80u32 {
                if vlen % 3 == 0 {
                    null_runs.push((null_idx, count));
                    for _ in 0..count {
                        expected_nullable.push(None);
                    }
                }
                null_runs.push((vlen, count));
                for _ in 0..count {
                    expected_nullable.push(Some(&alphabet[..vlen as usize]));
                }
            }
            let total_null = null_runs.iter().map(|&(_, n)| n as usize).sum();
            let src_nullable: ArrayRef =
                Arc::new(arrow_array::StringArray::from(with_nulls.clone()));
            let out_null = Runs {
                runs: null_runs,
                rows: total_null,
                distinct: with_nulls.len(),
            }
            .gather(&[src_nullable], false);
            let got_null = out_null[0].as_string::<i32>();
            let want_null = arrow_array::StringArray::from(expected_nullable);
            assert_eq!(
                got_null.value_data(),
                want_null.value_data(),
                "nullable data count={count}"
            );
            assert_eq!(
                got_null.value_offsets(),
                want_null.value_offsets(),
                "nullable offsets count={count}"
            );
            assert_eq!(
                got_null.null_count(),
                want_null.null_count(),
                "nullable null_count count={count}"
            );
            assert_eq!(
                got_null.nulls(),
                want_null.nulls(),
                "nullable nulls count={count}"
            );
        }

        // Non-null constant string owner/follower path, empty string, and >32 distinct constants.
        let mut const_cols: Vec<ArrayRef> = Vec::new();
        let mut expected_vals: Vec<String> = Vec::new();
        for i in 0..35 {
            let v = if i == 0 {
                String::new()
            } else {
                format!("const-{i:02}-payload")
            };
            expected_vals.push(v.clone());
            const_cols.push(Arc::new(arrow_array::StringArray::from(vec![
                v.as_str();
                3
            ])));
        }
        // Duplicate of an earlier constant to exercise follower buffer sharing.
        let dup_val = expected_vals[1].clone();
        const_cols.push(Arc::new(arrow_array::StringArray::from(vec![
            dup_val
                .as_str();
            3
        ])));
        expected_vals.push(dup_val);
        let out_consts = Runs {
            runs: vec![(0, 2), (1, 1), (2, 4)],
            rows: 7,
            distinct: 3,
        }
        .gather(&const_cols, false);
        for (i, want_val) in expected_vals.iter().enumerate() {
            let got = out_consts[i].as_string::<i32>();
            let want = arrow_array::StringArray::from(vec![want_val.as_str(); 7]);
            assert_eq!(got.value_data(), want.value_data(), "const col {i}");
            assert_eq!(got.value_offsets(), want.value_offsets(), "const col {i}");
            assert_eq!(got.null_count(), 0, "const col {i}");
        }
        assert!(Arc::ptr_eq(&out_consts[1], &out_consts[35]));

        // Primitives run lengths 1..=10 including inline count <= 4 path.
        let mut prim_runs = Vec::new();
        let mut want_i64 = Vec::new();
        let mut want_f64 = Vec::new();
        let src_i64_vals: Vec<i64> = (0..10).map(|i| i * 100 + 7).collect();
        let src_f64_vals: Vec<f64> = (0..10).map(|i| i as f64 * 1.5).collect();
        for (s, count) in (0..10u32).zip(1..=10u32) {
            prim_runs.push((s, count));
            for _ in 0..count {
                want_i64.push(src_i64_vals[s as usize]);
                want_f64.push(src_f64_vals[s as usize]);
            }
        }
        let prim_rows = prim_runs.iter().map(|&(_, n)| n as usize).sum();
        let out_prim = Runs {
            runs: prim_runs,
            rows: prim_rows,
            distinct: 10,
        }
        .gather(
            &[
                Arc::new(arrow_array::Int64Array::from(src_i64_vals)),
                Arc::new(arrow_array::Float64Array::from(src_f64_vals)),
            ],
            false,
        );
        assert_eq!(
            out_prim[0]
                .as_primitive::<arrow_array::types::Int64Type>()
                .values()
                .as_ref(),
            want_i64.as_slice()
        );
        assert_eq!(
            out_prim[1]
                .as_primitive::<arrow_array::types::Float64Type>()
                .values()
                .as_ref(),
            want_f64.as_slice()
        );
    }

    #[test]
    fn repeats_group_par_matches_seq_oracle() {
        if !loaded() {
            return;
        }
        // Pool of clean repeating VINs, distinct VINs, and invalid VINs (None keys).
        let base_vins: Vec<String> = (0..120)
            .map(|i| match i % 6 {
                0 => HONDA.to_string(),
                1 => FORD.to_string(),
                2 => format!("1HGCM82633A{:06}", i),
                3 => format!("1FTFW1ET5DF{:06}", i),
                4 => format!("INVALID_{i}"),
                _ => String::new(),
            })
            .collect();
        let assert_same = |vins: &[&str], years: Option<&[Option<i32>]>, label: &str| {
            let seq = Repeats::group_seq(vins, years);
            let par = Repeats::group_par(vins, years);
            assert_eq!(par.first, seq.first, "{label}: first mismatch");
            assert_eq!(par.firsts, seq.firsts, "{label}: firsts mismatch");
            assert_eq!(par.slot, seq.slot, "{label}: slot mismatch");
            assert!(
                par.firsts.windows(2).all(|w| w[0] < w[1]),
                "{label}: firsts must be strictly ascending"
            );
        };

        // Cover empty, single, exact KEY_ROWS (4_096) boundaries, and multi-chunk mixes.
        for &n in &[0usize, 1, 4_095, 4_096, 4_097, 8_192, 10_000] {
            let mut state = 0x9E37_79B9_7F4A_7C15u64 ^ n as u64;
            let mut next = || {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state
            };
            let mut vins: Vec<&str> = Vec::with_capacity(n);
            let mut years: Vec<Option<i32>> = Vec::with_capacity(n);
            let mut i = 0;
            while i < n {
                // Mix single rows with runs of 1..=9 so runs cross chunk boundaries.
                let run = ((next() % 9) + 1).min((n - i) as u64) as usize;
                let pick = (next() % base_vins.len() as u64) as usize;
                let yr = match next() % 4 {
                    0 => None,
                    1 => Some(2003),
                    2 => Some(2015),
                    _ => Some(2020),
                };
                for _ in 0..run {
                    vins.push(base_vins[pick].as_str());
                    years.push(yr);
                }
                i += run;
            }
            assert_same(&vins, None, &format!("n={n} no-year"));
            assert_same(&vins, Some(&years), &format!("n={n} with-year"));
        }

        // Cross-chunk identical key run straddling row 4_095..=4_097.
        let mut cross = vec![HONDA; 9_000];
        cross[4_095] = FORD;
        cross[4_096] = FORD;
        cross[4_097] = FORD;
        cross[8_191] = "BAD";
        cross[8_192] = "BAD";
        assert_same(&cross, None, "cross-chunk run");
    }

    #[test]
    fn runs_gather_pair_matches_concat_across_null_and_const_shapes() {
        let first_cols: Vec<ArrayRef> = vec![
            // 0: all-null first + non-null rest
            arrow_array::new_null_array(&DataType::Utf8, 3),
            // 1: non-null first + all-null rest
            Arc::new(arrow_array::StringArray::from(vec![
                Some("a"),
                Some(""),
                Some("long-first-value"),
            ])),
            // 2: both all-null
            arrow_array::new_null_array(&DataType::Utf8, 3),
            // 3: constant string matching both slices (owner)
            Arc::new(arrow_array::StringArray::from(vec!["SAME"; 3])),
            // 4: duplicate constant string matching both slices (follower)
            Arc::new(arrow_array::StringArray::from(vec!["SAME"; 3])),
            // 5: constant first, different constant rest
            Arc::new(arrow_array::StringArray::from(vec!["ONE"; 3])),
            // 6: mixed nulls in both slices
            Arc::new(arrow_array::StringArray::from(vec![
                Some("x"),
                None,
                Some("yyyyyyyyyyyyyyyyyyyy"),
            ])),
            // 7: i64 matching constant
            Arc::new(arrow_array::Int64Array::from(vec![42, 42, 42])),
            // 8: i64 null in rest only
            Arc::new(arrow_array::Int64Array::from(vec![1, 2, 3])),
            // 9: f64 differing constant
            Arc::new(arrow_array::Float64Array::from(vec![1.5, 1.5, 1.5])),
            // 10: f64 all-null first, valid rest
            arrow_array::new_null_array(&DataType::Float64, 3),
            // 11: empty first + non-empty rest covered separately below
            Arc::new(arrow_array::Int64Array::from(vec![Some(7), None, Some(9)])),
        ];
        let rest_cols: Vec<ArrayRef> = vec![
            Arc::new(arrow_array::StringArray::from(vec![Some("r0"), Some("r1")])),
            arrow_array::new_null_array(&DataType::Utf8, 2),
            arrow_array::new_null_array(&DataType::Utf8, 2),
            Arc::new(arrow_array::StringArray::from(vec!["SAME"; 2])),
            Arc::new(arrow_array::StringArray::from(vec!["SAME"; 2])),
            Arc::new(arrow_array::StringArray::from(vec!["TWO"; 2])),
            Arc::new(arrow_array::StringArray::from(vec![None, Some("z")])),
            Arc::new(arrow_array::Int64Array::from(vec![42, 42])),
            Arc::new(arrow_array::Int64Array::from(vec![Some(9), None])),
            Arc::new(arrow_array::Float64Array::from(vec![2.5, 2.5])),
            Arc::new(arrow_array::Float64Array::from(vec![3.25, 4.75])),
            arrow_array::new_null_array(&DataType::Int64, 2),
        ];
        let joined: Vec<ArrayRef> = first_cols
            .iter()
            .zip(&rest_cols)
            .map(|(a, b)| concat(&[a.as_ref(), b.as_ref()]).expect("concat"))
            .collect();
        let runs = vec![(0, 1), (3, 3), (1, 2), (4, 1), (2, 4), (3, 1), (0, 2)];
        let rows = runs.iter().map(|&(_, n)| n as usize).sum();
        let runner = Runs {
            runs,
            rows,
            distinct: 5,
        };
        for dictionary in [false, true] {
            let got = runner.gather_pair(&first_cols, Some(&rest_cols), dictionary);
            let want = runner.gather(&joined, dictionary);
            assert_eq!(got.len(), want.len());
            for (ci, (g, w)) in got.iter().zip(&want).enumerate() {
                g.to_data().validate_full().expect("valid array");
                assert_eq!(g.as_ref(), w.as_ref(), "dict={dictionary} col={ci}");
            }
            if !dictionary {
                assert!(
                    Arc::ptr_eq(&got[3], &got[4]),
                    "matching constant across first+rest should share ArrayRef"
                );
            }
        }
    }

    #[test]
    fn repeats_build_model_year_and_runs_par_matches_seq() {
        let oracle = |slot: &[u32],
                      first: &[u32],
                      model_year: &[Option<i32>],
                      distinct: usize|
         -> (Vec<Option<i32>>, Vec<(u32, u32)>) {
            let mut out_model_year = Vec::with_capacity(first.len());
            let mut runs: Vec<(u32, u32)> = Vec::new();
            let mut cur = u32::MAX;
            let mut run_len = 0u32;
            for row in 0..first.len() {
                let mut s = slot[row];
                if s == u32::MAX {
                    s = slot[first[row] as usize];
                }
                assert!((s as usize) < distinct);
                out_model_year.push(model_year[s as usize]);
                if s == cur {
                    run_len += 1;
                } else {
                    if run_len != 0 {
                        runs.push((cur, run_len));
                    }
                    cur = s;
                    run_len = 1;
                }
            }
            if run_len != 0 {
                runs.push((cur, run_len));
            }
            (out_model_year, runs)
        };

        let model_year: Vec<Option<i32>> = (0..64)
            .map(|i| if i % 4 == 0 { None } else { Some(1995 + i) })
            .collect();
        let distinct = model_year.len();

        // Empty input.
        assert_eq!(
            build_model_year_and_runs_chunked(&[], &[], &model_year, distinct, 8),
            (Vec::new(), Vec::new())
        );

        // Single run spanning multiple chunks (tests merging across 3+ adjacent chunks).
        let n_span = 100usize;
        let first_span = vec![0u32; n_span];
        let mut slot_span = vec![u32::MAX; n_span];
        slot_span[0] = 7;
        for &chunk_size in &[1usize, 7, 16, 32, 33, 100, 101] {
            let got = build_model_year_and_runs_chunked(
                &slot_span,
                &first_span,
                &model_year,
                distinct,
                chunk_size,
            );
            let want = oracle(&slot_span, &first_span, &model_year, distinct);
            assert_eq!(got, want, "span chunk_size={chunk_size}");
            assert_eq!(got.1, vec![(7, n_span as u32)]);
        }

        // Mixed runs straddling chunk edges, including repeat rows at chunk start
        // pointing back to first-rows in earlier chunks.
        let mut slot_mix = Vec::new();
        let mut first_mix = Vec::new();
        let mut first_of_slot = vec![u32::MAX; distinct];
        let mut state = 0x517c_c1b7_2722_0a95u64;
        let mut next = || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let n_mix = 257usize;
        while first_mix.len() < n_mix {
            let s = (next() % distinct as u64) as u32;
            let run = ((next() % 11) + 1).min((n_mix - first_mix.len()) as u64) as usize;
            for _ in 0..run {
                let row = first_mix.len() as u32;
                if first_of_slot[s as usize] == u32::MAX {
                    first_of_slot[s as usize] = row;
                    first_mix.push(row);
                    slot_mix.push(s);
                } else {
                    first_mix.push(first_of_slot[s as usize]);
                    slot_mix.push(u32::MAX);
                }
            }
        }
        let want_mix = oracle(&slot_mix, &first_mix, &model_year, distinct);
        for &chunk_size in &[1usize, 8, 15, 16, 17, 64, 256, 257, 258] {
            let got = build_model_year_and_runs_chunked(
                &slot_mix,
                &first_mix,
                &model_year,
                distinct,
                chunk_size,
            );
            assert_eq!(got, want_mix, "mix chunk_size={chunk_size}");
            assert!(
                got.1.windows(2).all(|w| w[0].0 != w[1].0),
                "adjacent runs not merged for chunk_size={chunk_size}"
            );
        }

        // Production chunk boundary (RUNS_PAR_CHUNK = 32_768) with 2 full chunks + tail.
        let n_big = 32_768 * 2 + 5;
        let mut first_big = vec![0u32; n_big];
        let mut slot_big = vec![u32::MAX; n_big];
        slot_big[0] = 3;
        first_big[32_767] = 32_767;
        slot_big[32_767] = 5;
        first_big[32_768] = 32_767; // repeat straddling boundary 1
        first_big[32_769] = 32_767;
        first_big[32_770] = 0; // repeat referencing chunk 0
        first_big[65_535] = 0;
        first_big[65_536] = 0; // repeat straddling boundary 2
        let got_big =
            build_model_year_and_runs_chunked(&slot_big, &first_big, &model_year, distinct, 32_768);
        let want_big = oracle(&slot_big, &first_big, &model_year, distinct);
        assert_eq!(got_big, want_big, "big production chunk boundary");
        assert!(got_big.1.windows(2).all(|w| w[0].0 != w[1].0));

        // End-to-end Repeats::decode exercising parallel pick (>= 16_384) and rest early-out.
        if loaded() {
            let db = Db::try_embedded().expect("embedded db");
            let metas = resolve_columns(db, &[ColumnSpec::Id(MAKE)]).expect("make");
            let mut vins = vec![HONDA; 16_385];
            let years: Vec<Option<i32>> = (0..vins.len())
                .map(|i| Some(2000 + (i % 5) as i32))
                .collect();
            let (my, cols) = Repeats::group_par(&vins, Some(&years))
                .decode(&vins, Some(&years), &metas, NOW, false)
                .expect("decode all clean");
            assert_eq!(my.len(), vins.len());
            assert_eq!(cols[0].len(), vins.len());
            vins[16_384] = "INVALID";
            let (my2, cols2) = Repeats::group_par(&vins, None)
                .decode(&vins, None, &metas, NOW, false)
                .expect("decode with rest");
            assert_eq!(my2.len(), vins.len());
            assert_eq!(cols2[0].len(), vins.len());
            assert_eq!(my2[16_384], None);
        }
    }

    #[test]
    fn fill_u64_runs_matches_i64_and_f64_across_bits_and_counts() {
        let nan1 = f64::from_bits(0x7ff8_0000_0000_1234);
        let nan2 = f64::from_bits(0x7ff8_0000_dead_beef);
        let i64_vals: Vec<Option<i64>> = vec![
            Some(0),
            Some(-1),
            Some(i64::MIN),
            Some(i64::MAX),
            Some(0x0123_4567_89ab_cdef),
            None,
        ];
        let f64_vals: Vec<Option<f64>> = vec![
            Some(0.0),
            Some(-0.0),
            Some(nan1),
            Some(nan2),
            Some(f64::NEG_INFINITY),
            None,
        ];
        let i64_dense: Vec<i64> = vec![10, -20, i64::MIN, i64::MAX, 42, 99];
        let f64_dense: Vec<f64> = vec![0.0, -0.0, nan1, nan2, f64::INFINITY, -3.25];

        let i64_first_null: ArrayRef =
            Arc::new(arrow_array::Int64Array::from(i64_vals[..4].to_vec()));
        let i64_rest_null: ArrayRef =
            Arc::new(arrow_array::Int64Array::from(i64_vals[4..].to_vec()));
        let i64_all_null: ArrayRef = Arc::new(arrow_array::Int64Array::from(i64_vals.clone()));
        let i64_first_dense: ArrayRef =
            Arc::new(arrow_array::Int64Array::from(i64_dense[..4].to_vec()));
        let i64_rest_dense: ArrayRef =
            Arc::new(arrow_array::Int64Array::from(i64_dense[4..].to_vec()));
        let i64_all_dense: ArrayRef = Arc::new(arrow_array::Int64Array::from(i64_dense.clone()));

        let f64_first_null: ArrayRef =
            Arc::new(arrow_array::Float64Array::from(f64_vals[..4].to_vec()));
        let f64_rest_null: ArrayRef =
            Arc::new(arrow_array::Float64Array::from(f64_vals[4..].to_vec()));
        let f64_all_null: ArrayRef = Arc::new(arrow_array::Float64Array::from(f64_vals.clone()));
        let f64_first_dense: ArrayRef =
            Arc::new(arrow_array::Float64Array::from(f64_dense[..4].to_vec()));
        let f64_rest_dense: ArrayRef =
            Arc::new(arrow_array::Float64Array::from(f64_dense[4..].to_vec()));
        let f64_all_dense: ArrayRef = Arc::new(arrow_array::Float64Array::from(f64_dense.clone()));

        for start_pad in 0..8u32 {
            for run_len in 1..=32u32 {
                let mut runs_null = Vec::new();
                let mut runs_dense = Vec::new();
                let mut want_i64_null: Vec<Option<i64>> = Vec::new();
                let mut want_f64_null: Vec<Option<f64>> = Vec::new();
                let mut want_i64_dense: Vec<i64> = Vec::new();
                let mut want_f64_dense: Vec<f64> = Vec::new();

                if start_pad > 0 {
                    runs_null.push((5, start_pad));
                    runs_dense.push((5, start_pad));
                    want_i64_null.extend(std::iter::repeat_n(None, start_pad as usize));
                    want_f64_null.extend(std::iter::repeat_n(None, start_pad as usize));
                    want_i64_dense.extend(std::iter::repeat_n(i64_dense[5], start_pad as usize));
                    want_f64_dense.extend(std::iter::repeat_n(f64_dense[5], start_pad as usize));
                }
                for step in 0..5u32 {
                    runs_null.push((step, run_len));
                    runs_dense.push((step, run_len));
                    want_i64_null.extend(std::iter::repeat_n(
                        i64_vals[step as usize],
                        run_len as usize,
                    ));
                    want_f64_null.extend(std::iter::repeat_n(
                        f64_vals[step as usize],
                        run_len as usize,
                    ));
                    want_i64_dense.extend(std::iter::repeat_n(
                        i64_dense[step as usize],
                        run_len as usize,
                    ));
                    want_f64_dense.extend(std::iter::repeat_n(
                        f64_dense[step as usize],
                        run_len as usize,
                    ));
                    let gap = (step % 3) + 1;
                    runs_null.push((5, gap));
                    runs_dense.push((5, gap));
                    want_i64_null.extend(std::iter::repeat_n(None, gap as usize));
                    want_f64_null.extend(std::iter::repeat_n(None, gap as usize));
                    want_i64_dense.extend(std::iter::repeat_n(i64_dense[5], gap as usize));
                    want_f64_dense.extend(std::iter::repeat_n(f64_dense[5], gap as usize));
                }
                // Trailing valid run across byte boundary.
                runs_null.push((1, 1));
                runs_null.push((2, run_len));
                runs_dense.push((1, 1));
                runs_dense.push((2, run_len));
                want_i64_null.push(i64_vals[1]);
                want_i64_null.extend(std::iter::repeat_n(i64_vals[2], run_len as usize));
                want_f64_null.push(f64_vals[1]);
                want_f64_null.extend(std::iter::repeat_n(f64_vals[2], run_len as usize));
                want_i64_dense.push(i64_dense[1]);
                want_i64_dense.extend(std::iter::repeat_n(i64_dense[2], run_len as usize));
                want_f64_dense.push(f64_dense[1]);
                want_f64_dense.extend(std::iter::repeat_n(f64_dense[2], run_len as usize));

                let rows = want_i64_null.len();
                let r_null = Runs {
                    runs: runs_null,
                    rows,
                    distinct: 6,
                };
                let r_dense = Runs {
                    runs: runs_dense,
                    rows,
                    distinct: 6,
                };
                let want_i64_arr = arrow_array::Int64Array::from(want_i64_null);
                let want_f64_arr = arrow_array::Float64Array::from(want_f64_null);

                for out in [
                    r_null.gather(
                        &[Arc::clone(&i64_all_null), Arc::clone(&f64_all_null)],
                        false,
                    ),
                    r_null.gather_pair(
                        &[Arc::clone(&i64_first_null), Arc::clone(&f64_first_null)],
                        Some(&[Arc::clone(&i64_rest_null), Arc::clone(&f64_rest_null)]),
                        false,
                    ),
                ] {
                    let gi = out[0].as_primitive::<arrow_array::types::Int64Type>();
                    let gf = out[1].as_primitive::<arrow_array::types::Float64Type>();
                    gi.to_data().validate_full().expect("valid i64");
                    gf.to_data().validate_full().expect("valid f64");
                    assert_eq!(gi.null_count(), want_i64_arr.null_count());
                    assert_eq!(gf.null_count(), want_f64_arr.null_count());
                    assert_eq!(
                        gi.nulls().unwrap().buffer().as_slice(),
                        want_i64_arr.nulls().unwrap().buffer().as_slice(),
                        "i64 nulls start_pad={start_pad} run_len={run_len}"
                    );
                    assert_eq!(
                        gf.nulls().unwrap().buffer().as_slice(),
                        want_f64_arr.nulls().unwrap().buffer().as_slice(),
                        "f64 nulls start_pad={start_pad} run_len={run_len}"
                    );
                    for i in 0..rows {
                        if want_i64_arr.is_valid(i) {
                            assert_eq!(gi.value(i), want_i64_arr.value(i));
                        }
                        if want_f64_arr.is_valid(i) {
                            assert_eq!(
                                gf.value(i).to_bits(),
                                want_f64_arr.value(i).to_bits(),
                                "f64 bits mismatch at row={i} start_pad={start_pad} run_len={run_len}"
                            );
                        }
                    }
                }

                for out in [
                    r_dense.gather(
                        &[Arc::clone(&i64_all_dense), Arc::clone(&f64_all_dense)],
                        false,
                    ),
                    r_dense.gather_pair(
                        &[Arc::clone(&i64_first_dense), Arc::clone(&f64_first_dense)],
                        Some(&[Arc::clone(&i64_rest_dense), Arc::clone(&f64_rest_dense)]),
                        false,
                    ),
                ] {
                    let gi = out[0].as_primitive::<arrow_array::types::Int64Type>();
                    let gf = out[1].as_primitive::<arrow_array::types::Float64Type>();
                    assert!(gi.nulls().is_none());
                    assert!(gf.nulls().is_none());
                    assert_eq!(gi.values().as_ref(), want_i64_dense.as_slice());
                    for (i, &want) in want_f64_dense.iter().enumerate() {
                        assert_eq!(
                            gf.value(i).to_bits(),
                            want.to_bits(),
                            "dense f64 bits mismatch at row={i} start_pad={start_pad} run_len={run_len}"
                        );
                    }
                }
            }
        }

        // Constant bit-exact fast path: -0.0 stays -0.0, [-0.0, +0.0] is NOT collapsed,
        // and identical NaN payload bits are preserved.
        let const_runner = Runs {
            runs: vec![(0, 3), (1, 2)],
            rows: 5,
            distinct: 2,
        };
        let out_const = const_runner.gather(
            &[
                Arc::new(arrow_array::Float64Array::from(vec![-0.0_f64, -0.0_f64])),
                Arc::new(arrow_array::Float64Array::from(vec![-0.0_f64, 0.0_f64])),
                Arc::new(arrow_array::Float64Array::from(vec![nan1, nan1])),
            ],
            false,
        );
        let c0 = out_const[0].as_primitive::<arrow_array::types::Float64Type>();
        let c1 = out_const[1].as_primitive::<arrow_array::types::Float64Type>();
        let c2 = out_const[2].as_primitive::<arrow_array::types::Float64Type>();
        assert!(c0
            .values()
            .iter()
            .all(|v| v.to_bits() == (-0.0_f64).to_bits()));
        assert_eq!(
            c1.values().iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
            vec![
                (-0.0_f64).to_bits(),
                (-0.0_f64).to_bits(),
                (-0.0_f64).to_bits(),
                0.0_f64.to_bits(),
                0.0_f64.to_bits(),
            ]
        );
        assert!(c2.values().iter().all(|v| v.to_bits() == nan1.to_bits()));
    }

    #[test]
    fn estimate_utf8_work_bytes_and_gather_pair_handle_sliced_inputs() {
        let base_first = arrow_array::StringArray::from(vec![
            Some("ignored-prefix"),
            Some("alpha"),
            None,
            Some("beta-long"),
            Some("ignored-suffix"),
        ]);
        let base_rest = arrow_array::StringArray::from(vec![
            Some("skip-me"),
            Some("gamma"),
            Some("d"),
            Some("skip-tail"),
        ]);
        let sliced_first = base_first.slice(1, 3);
        let sliced_rest = base_rest.slice(1, 2);
        assert_eq!(utf8_slice_bytes(&sliced_first), 14);
        assert_eq!(utf8_slice_bytes(&sliced_rest), 6);
        assert_eq!(
            estimate_utf8_work_bytes(&sliced_first, Some(&sliced_rest), 10, 5),
            40 + 11 * 4
        );
        let empty = arrow_array::StringArray::from(Vec::<Option<&str>>::new());
        assert_eq!(utf8_slice_bytes(&empty), 0);
        assert_eq!(estimate_utf8_work_bytes(&empty, None, 0, 0), 4);

        let first_cols: Vec<ArrayRef> = vec![Arc::new(sliced_first.clone())];
        let rest_cols: Vec<ArrayRef> = vec![Arc::new(sliced_rest.clone())];
        let joined: Vec<ArrayRef> = vec![concat(&[&sliced_first, &sliced_rest]).expect("concat")];
        let runner = Runs {
            runs: vec![(0, 2), (1, 1), (3, 3), (2, 2), (4, 2)],
            rows: 10,
            distinct: 5,
        };
        for dictionary in [false, true] {
            let got = runner.gather_pair(&first_cols, Some(&rest_cols), dictionary);
            let want = runner.gather(&joined, dictionary);
            got[0].to_data().validate_full().expect("valid array");
            assert_eq!(got[0].as_ref(), want[0].as_ref(), "dict={dictionary}");
        }

        if loaded() {
            let db = Db::try_embedded().expect("embedded db");
            let metas = resolve_columns(db, &[ColumnSpec::Id(MAKE)]).expect("make");
            let (empty_my, empty_cols) =
                decode_arrays(&[], None, &metas, NOW, false).expect("empty decode_arrays");
            assert!(empty_my.is_empty());
            assert_eq!(empty_cols.len(), 1);
            assert_eq!(empty_cols[0].len(), 0);

            let (vins, years, distinct) = mixed_input();
            let vins: Vec<&str> = vins.iter().map(String::as_str).collect();
            for range in [0..4_096, distinct] {
                for dictionary in [false, true] {
                    let slice_vins = &vins[range.clone()];
                    let slice_years = &years[range.clone()];
                    let got = decode_arrays(slice_vins, Some(slice_years), &metas, NOW, dictionary)
                        .expect("decode_arrays");
                    let (want, _) =
                        decode_rows(slice_vins, Some(slice_years), &metas, NOW, dictionary)
                            .expect("decode_rows");
                    assert_eq!(got.0, want.0, "model year mismatch for range {range:?}");
                    assert_eq!(got.1, want.1, "column mismatch for range {range:?}");
                }
            }
        }
    }

    #[test]
    fn copy_gather_nonoverlapping_preserves_bytes_and_canaries() {
        let src: Vec<u8> = (0u8..160u8)
            .map(|i| i.wrapping_mul(29).wrapping_add(7))
            .collect();
        for len in 0..=160 {
            let mut dst = vec![0xCCu8; len + 16];
            unsafe {
                copy_gather_nonoverlapping(src.as_ptr(), dst.as_mut_ptr().add(8), len);
            }
            assert!(dst[..8].iter().all(|&b| b == 0xCC), "len={len} head");
            assert_eq!(&dst[8..8 + len], &src[..len], "len={len} body");
            assert!(dst[8 + len..].iter().all(|&b| b == 0xCC), "len={len} tail");
        }
    }
}
