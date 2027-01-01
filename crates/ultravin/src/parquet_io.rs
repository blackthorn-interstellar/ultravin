//! Parquet-to-parquet dataset decode: read row groups, decode + project each
//! chunk through [`crate::arrow_io::ArrowDecoder`], write projected parquet.
//!
//! This is the file-I/O layer over the source-agnostic arrow core — everything
//! here is about getting batches off disk (directory expansion, per-file column
//! resolution including the value sniffers, streaming, writing). The batch→batch
//! decode itself lives in [`crate::arrow_io`] and is shared with every other
//! Arrow source.
//!
//! Memory is O(chunk), never O(file): the reader streams record batches at
//! `batch_size` rows, and the writer emits roughly one row group per chunk. It
//! is also flat in the input's width — the reader is projected down to the VIN
//! and caller-year columns, so a 500-column source costs what a 2-column one
//! does. No row of the output is materialized as a Python object on this path —
//! the pyo3 layer hands back either a row count or lazily-iterated column dicts.
//!
//! [`decode_compact`] is the fast door for big files: it decodes on the native
//! stream, whose result cache hands a repeated vehicle to every VIN that has
//! it, and writes that sharing out instead of undoing it. Each input VIN is a
//! row of `vins.parquet` (the VIN and a `vehicle_id`); each vehicle the stream
//! decoded fresh is one row of `vehicles.parquet`, built on the workers from
//! the full result (`arrow_io::ResultProjection`) and encoded a
//! column per thread. Reading, decoding and the two writers each run on their
//! own threads.

use std::collections::hash_map::RandomState;
use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::hash::BuildHasher;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Instant;

use arrow_array::types::Int32Type;
use arrow_array::{cast::AsArray, Array, ArrayRef, RecordBatch, RecordBatchReader, UInt64Array};
use arrow_cast::cast;
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use parquet::arrow::arrow_reader::{
    ArrowReaderMetadata, ArrowReaderOptions, ParquetRecordBatchReaderBuilder,
};
use parquet::arrow::arrow_writer::{compute_leaves, ArrowColumnChunk, ArrowColumnWriter};
use parquet::arrow::{ArrowWriter, ProjectionMask};
use parquet::basic::{
    Compression, ConvertedType, Encoding, EncodingMask, LogicalType, PageType, Type as ParquetType,
};
use parquet::column::page::{CompressedPage, Page, PageWriter};
use parquet::column::writer::ColumnCloseResult;
use parquet::file::metadata::{ColumnChunkMetaData, PageEncodingStats};
use parquet::file::page_index::offset_index::{OffsetIndexMetaData, PageLocation};
use parquet::file::properties::{EnabledStatistics, WriterProperties, WriterVersion};
use parquet::file::reader::ChunkReader;
use parquet::file::writer::{SerializedPageWriter, SerializedRowGroupWriter, TrackedWrite};
use parquet::schema::types::{ColumnDescPtr, ColumnPath, SchemaDescriptor};

use crate::adaptive::BatchFeedback;
use crate::arrow_io::{
    is_intish, is_stringish, names, vin_by_name, year_by_name, ArrowBatchRebatcher, ArrowDecoder,
    ColumnNames, ResultProjection,
};
use crate::db::Db;
use crate::ids::{resolve_columns, ColumnSpec, IdMeta, IdsDType};
use crate::predictor::BatchFormat;

/// The dataset door reports failures through the arrow layer's error type, so a
/// column mistake reads the same whether it came off disk or out of a stream.
pub use crate::arrow_io::ArrowError as ParquetError;

/// Compression codec for Parquet output files. All variants are pure Rust.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ParquetCompression {
    #[default]
    Snappy,
    Lz4,
    Uncompressed,
}

impl ParquetCompression {
    fn to_parquet(self) -> Compression {
        match self {
            ParquetCompression::Snappy => Compression::SNAPPY,
            ParquetCompression::Lz4 => Compression::LZ4_RAW,
            ParquetCompression::Uncompressed => Compression::UNCOMPRESSED,
        }
    }
}

/// Compression codec for Arrow IPC stream output files. All variants are pure Rust.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IpcCompression {
    #[default]
    Lz4,
    Uncompressed,
}

/// Caller-tunable knobs for a dataset job.
#[derive(Debug, Clone)]
pub struct ParquetOpts {
    /// Input VIN column name; `None` → autodetect.
    pub vin: Option<String>,
    /// Input caller-year column name; `None` → autodetect (absence is fine).
    pub year: Option<String>,
    /// Elements to project, by id or name, in output order; validated against
    /// the archive by [`open_chunks`].
    pub columns: Vec<ColumnSpec>,
    /// How to label the projected columns; defaults to the variable name.
    pub names: ColumnNames,
    /// Rows per chunk — memory, not throughput.
    pub batch_size: usize,
    /// How many leading rows to sniff when autodetecting columns. Clamped to at
    /// least 1, as `batch_size` is — sniffing zero rows would report every column
    /// as unrecognizable rather than as unsampled.
    pub sample_rows: usize,
    /// Compression codec for Parquet output files (`decode_parquet_to_file`,
    /// `decode_compact`). Defaults to `Snappy`.
    pub compression: ParquetCompression,
    /// Emit projected text columns as `Dictionary(Int32, Utf8)` instead of flat
    /// `Utf8`. Passthrough `vin` stays `Utf8`. Defaults to `false`.
    pub dictionary: bool,
}

impl Default for ParquetOpts {
    fn default() -> Self {
        ParquetOpts {
            vin: None,
            year: None,
            columns: Vec::new(),
            names: ColumnNames::default(),
            batch_size: 65_536,
            sample_rows: 100,
            compression: ParquetCompression::default(),
            dictionary: false,
        }
    }
}

/// Fraction of non-null sample values that must look like VINs / plausible
/// years for a sniffed candidate to count ("vast majority").
const SNIFF_RATIO_NUM: usize = 9;
const SNIFF_RATIO_DEN: usize = 10;

fn is_vin_like(s: &str) -> bool {
    // vPIC uppercases and rejects I/O/Q as encodables, so lowercase input is
    // still decodable — accept it here rather than failing autodetect on a
    // lowercase export.
    s.len() == 17
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() && !matches!(b.to_ascii_uppercase(), b'I' | b'O' | b'Q')
        })
}

/// Ratio test: at least one non-null value was sampled, and `n_hits` is ≥90% of
/// the `n_total` that were.
/// Shared by both sniffers so the "vast majority" bar lives in one place.
fn ratio_ok(n_total: usize, n_hits: usize) -> bool {
    n_total > 0 && n_hits * SNIFF_RATIO_DEN >= n_total * SNIFF_RATIO_NUM
}

/// Stringish columns of `batch` whose first `sample` non-null values are ≥90%
/// VIN-shaped.
fn sniff_vin_candidates(batch: &RecordBatch, sample: usize) -> Vec<usize> {
    let mut cands = Vec::new();
    for i in 0..batch.num_columns() {
        let dt = batch.column(i).data_type();
        if !is_stringish(dt) {
            continue;
        }
        let Ok(arr) = cast(batch.column(i), &DataType::Utf8) else {
            continue;
        };
        let s = arr.as_string::<i32>();
        let n = sample.min(s.len());
        let (mut non_null, mut hits) = (0usize, 0usize);
        for r in 0..n {
            if s.is_null(r) {
                continue;
            }
            non_null += 1;
            if is_vin_like(s.value(r)) {
                hits += 1;
            }
        }
        if ratio_ok(non_null, hits) {
            cands.push(i);
        }
    }
    cands
}

/// Integer columns whose first `sample` non-null values are ≥90% plausible model
/// years (`[1980, current_year + 2]`, the same window vPIC accepts).
fn sniff_year_candidates_at(batch: &RecordBatch, sample: usize, now_micros: i64) -> Vec<usize> {
    let lo = 1980i64;
    let hi = i64::from(crate::current_year_at(now_micros) + 2);
    let mut cands = Vec::new();
    for i in 0..batch.num_columns() {
        let dt = batch.column(i).data_type();
        if !is_intish(dt) {
            continue;
        }
        // One cast kernel covers every int width/sign.
        let Ok(arr) = cast(batch.column(i), &DataType::Int64) else {
            continue;
        };
        let y = arr.as_primitive::<arrow_array::types::Int64Type>();
        let n = sample.min(y.len());
        let (mut non_null, mut hits) = (0usize, 0usize);
        for r in 0..n {
            if y.is_null(r) {
                continue;
            }
            non_null += 1;
            if (lo..=hi).contains(&y.value(r)) {
                hits += 1;
            }
        }
        if ratio_ok(non_null, hits) {
            cands.push(i);
        }
    }
    cands
}

/// Expand `src` into the ordered list of parquet files to process.
fn expand_src(src: &Path) -> Result<Vec<PathBuf>, ParquetError> {
    if src.is_dir() {
        let mut files: Vec<PathBuf> = std::fs::read_dir(src)
            .map_err(|e| ParquetError::Io(format!("{}: {e}", src.display())))?
            .filter_map(|e| e.ok().map(|e| e.path()))
            .filter(|p| p.extension().is_some_and(|x| x == "parquet"))
            .collect();
        files.sort();
        if files.is_empty() {
            return Err(ParquetError::Config(format!(
                "{} contains no .parquet files",
                src.display()
            )));
        }
        Ok(files)
    } else if src.is_file() {
        Ok(vec![src.to_path_buf()])
    } else {
        Err(ParquetError::Io(format!("{}: not found", src.display())))
    }
}

/// Metadata needed to prefetch row groups of a multi-row-group parquet file
/// independently onto the encoder pool without re-parsing the footer.
struct FilePrefetch {
    path: PathBuf,
    file: Arc<File>,
    metadata: ArrowReaderMetadata,
    mask: ProjectionMask,
    vin_file_col: usize,
    vin_col: usize,
    year_col: Option<usize>,
    batch_size: usize,
}

/// Per-file reader state: the streaming reader, plus the decoder bound to the
/// columns this file resolved.
struct FileState {
    reader: parquet::arrow::arrow_reader::ParquetRecordBatchReader,
    decoder: ArrowDecoder,
    rebatcher: ArrowBatchRebatcher,
    prefetch: Option<FilePrefetch>,
    exhausted: bool,
}

impl FileState {
    /// Open one file: footer-based column resolution (names first, then a sniff
    /// over the leading rows), then a streaming reader projected down to the one
    /// or two columns the decode reads.
    fn open(
        path: &Path,
        opts: &ParquetOpts,
        metas: &[IdMeta],
        now_micros: i64,
        reader_batch_size: usize,
    ) -> Result<Self, ParquetError> {
        let file =
            File::open(path).map_err(|e| ParquetError::Io(format!("{}: {e}", path.display())))?;
        let arrow_meta =
            ArrowReaderMetadata::load(&file, ArrowReaderOptions::default()).map_err(|e| {
                ParquetError::Io(format!("{}: reading parquet footer: {e}", path.display()))
            })?;
        let num_row_groups = arrow_meta.metadata().num_row_groups();
        let prefetch_file = (num_row_groups >= 2)
            .then(|| {
                File::open(path)
                    .map(Arc::new)
                    .map_err(|e| ParquetError::Io(format!("{}: {e}", path.display())))
            })
            .transpose()?;
        let builder = ParquetRecordBatchReaderBuilder::new_with_metadata(file, arrow_meta.clone());
        let schema = builder.schema().clone();

        // The sniff corpus, read at most once per file and only if a name fails
        // to resolve: outer `None` = not read yet, inner `None` = empty file.
        let mut sample: Option<Option<RecordBatch>> = None;

        // Names first — the same resolution every Arrow source gets. Only when
        // they come up empty does the file get sniffed, which is the one thing
        // this layer knows how to do that a bare schema cannot.
        let vin_idx = match vin_by_name(&schema, opts.vin.as_deref())? {
            Some(i) => i,
            None => {
                let b = peek_first(&mut sample, path, opts)?.ok_or_else(|| {
                    ParquetError::Config(format!(
                        "{}: cannot autodetect the VIN column from an empty file — \
                         name the column explicitly",
                        path.display()
                    ))
                })?;
                let cands = sniff_vin_candidates(b, opts.sample_rows.max(1));
                one_candidate(&cands, &schema, "VIN-like")?
            }
        };

        let year_idx = match year_by_name(&schema, opts.year.as_deref())? {
            Some(i) => Some(i),
            None => {
                // No year column is fine — those rows just decode without the
                // caller hint, so an empty file is not fatal here the way a
                // missing VIN column is. Only ambiguity is a mistake.
                let cands = match peek_first(&mut sample, path, opts)? {
                    Some(b) => sniff_year_candidates_at(b, opts.sample_rows.max(1), now_micros),
                    None => Vec::new(),
                };
                if cands.len() > 1 {
                    return Err(ParquetError::Config(format!(
                        "ambiguous caller-year column: {}",
                        names(&schema, &cands)
                    )));
                }
                cands.first().copied()
            }
        };

        // Nothing downstream of here reads any other column, so masking them out
        // keeps a chunk's cost off the input's width. A projected batch holds
        // only the kept columns, still in file order — the indices move with
        // them, so the decoder is bound to the projected schema, not the file's.
        let mut keep = vec![vin_idx];
        keep.extend(year_idx);
        keep.sort_unstable();
        // A column named as both the VIN and the year is a caller mistake the
        // decoder rejects below; don't hand the reader a repeated index to
        // interpret in the meantime.
        keep.dedup();
        let projected = |i: usize| keep.iter().position(|&k| k == i).expect("a kept column");
        let mask = ProjectionMask::roots(builder.parquet_schema(), keep.iter().copied());
        let batch_size = reader_batch_size.max(1);
        let reader = builder
            .with_projection(mask.clone())
            .with_batch_size(batch_size)
            .build()
            .map_err(|e| ParquetError::Io(format!("{}: {e}", path.display())))?;

        let vin_col = projected(vin_idx);
        let year_col = year_idx.map(projected);

        // Validation (a non-text VIN column, one column claimed twice, a name
        // collision in the output) lives with the decoder, so `vin=` naming a
        // number column fails here exactly as it does for any other source.
        let decoder = ArrowDecoder::with_columns_dict_at(
            &reader.schema(),
            vin_col,
            year_col,
            metas.to_vec(),
            opts.names,
            now_micros,
            opts.dictionary,
        )?;

        let prefetch = prefetch_file.map(|file| FilePrefetch {
            path: path.to_path_buf(),
            file,
            metadata: arrow_meta,
            mask,
            vin_file_col: vin_idx,
            vin_col,
            year_col,
            batch_size,
        });

        Ok(FileState {
            reader,
            decoder,
            rebatcher: ArrowBatchRebatcher::new(),
            prefetch,
            exhausted: false,
        })
    }
}

/// The file's leading rows, at full width, cached in `sample` so it is read at
/// most once (outer `None` = not read yet, inner `None` = empty file).
///
/// This is the one read the projection cannot narrow — sniffing has to look at
/// the columns the decode will not touch — so it gets its own throwaway reader,
/// capped at the rows the sniffers actually inspect, and the real reader still
/// starts at row 0.
fn peek_first<'a>(
    sample: &'a mut Option<Option<RecordBatch>>,
    path: &Path,
    opts: &ParquetOpts,
) -> Result<Option<&'a RecordBatch>, ParquetError> {
    if sample.is_none() {
        let file =
            File::open(path).map_err(|e| ParquetError::Io(format!("{}: {e}", path.display())))?;
        let mut reader = ParquetRecordBatchReaderBuilder::try_new(file)
            .map_err(|e| {
                ParquetError::Io(format!("{}: reading parquet footer: {e}", path.display()))
            })?
            .with_batch_size(opts.batch_size.clamp(1, opts.sample_rows.max(1)))
            .build()
            .map_err(|e| ParquetError::Io(format!("{}: {e}", path.display())))?;
        *sample = Some(
            reader
                .next()
                .transpose()
                .map_err(|e| ParquetError::Io(format!("{}: {e}", path.display())))?,
        );
    }
    Ok(sample.as_ref().and_then(Option::as_ref))
}

/// The passthrough (VIN, optional caller-year) column names of an output schema
/// — the only part two files in a directory can disagree about, since every file
/// projects the same id list. The layout is `[vin, year?, decoded_model_year,
/// ..projected]`, so the passthrough prefix is what the projection leaves over.
fn passthrough_names(schema: &SchemaRef, n_projected: usize) -> String {
    let n = schema.fields().len().saturating_sub(n_projected + 1);
    schema
        .fields()
        .iter()
        .take(n)
        .map(|f| f.name().as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn one_candidate(cands: &[usize], schema: &SchemaRef, what: &str) -> Result<usize, ParquetError> {
    match cands {
        [i] => Ok(*i),
        [] => Err(ParquetError::Config(format!(
            "could not autodetect a {what} column — pass the column name explicitly"
        ))),
        many => Err(ParquetError::Config(format!(
            "ambiguous {what} column candidates: {}",
            names(schema, many)
        ))),
    }
}

/// Streaming decoder over one file or a directory of them. Eagerly opens the
/// first file so the output schema is known before the first chunk flows —
/// callers writing parquet need it even for zero-row inputs.
pub struct ParquetChunkIter {
    files: std::vec::IntoIter<PathBuf>,
    state: Option<FileState>,
    opts: ParquetOpts,
    metas: Vec<IdMeta>,
    now_micros: i64,
    feedback: Option<BatchFeedback>,
    /// Set once a chunk or a file open has failed. The reader is then parked
    /// mid-source, so resuming would silently skip whatever it could not read —
    /// stop instead.
    failed: bool,
    /// Output schema (present once the first file is open).
    pub out_schema: Option<SchemaRef>,
}

/// Open a dataset source for chunked decoding.
pub fn open_chunks(src: &Path, opts: ParquetOpts) -> Result<ParquetChunkIter, ParquetError> {
    open_chunks_at(src, opts, crate::now_micros())
}

/// [`open_chunks`] at one explicit instant, shared by every file and batch.
pub fn open_chunks_at(
    src: &Path,
    opts: ParquetOpts,
    now_micros: i64,
) -> Result<ParquetChunkIter, ParquetError> {
    open_chunks_impl(src, opts, now_micros, None)
}

/// Open a dataset with batch sizes learned from the work itself, at one stable
/// instant shared by the whole dataset.
pub fn open_chunks_auto_at(
    src: &Path,
    opts: ParquetOpts,
    memory_bytes: usize,
    now_micros: i64,
) -> Result<ParquetChunkIter, ParquetError> {
    let feedback = BatchFeedback::new_predictive(
        BatchFormat::Columnar,
        memory_bytes,
        crate::predictor::worker_count(),
    )
    .map_err(|e| ParquetError::Config(e.to_string()))?;
    open_chunks_impl(src, opts, now_micros, Some(feedback))
}

fn open_chunks_impl(
    src: &Path,
    opts: ParquetOpts,
    now_micros: i64,
    feedback: Option<BatchFeedback>,
) -> Result<ParquetChunkIter, ParquetError> {
    let metas = resolve_columns(Db::embedded(), &opts.columns).map_err(ParquetError::Config)?;
    let mut iter = ParquetChunkIter {
        files: expand_src(src)?.into_iter(),
        state: None,
        opts,
        metas,
        now_micros,
        feedback,
        failed: false,
        out_schema: None,
    };
    iter.advance_file()?;
    Ok(iter)
}

impl ParquetChunkIter {
    pub fn feedback(&self) -> Option<BatchFeedback> {
        self.feedback.clone()
    }

    /// Open the next file, if any. `Ok(false)` = exhausted.
    ///
    /// Every file in a directory must resolve the same output shape. They are
    /// autodetected independently, so one part file carrying a `year` column its
    /// siblings lack would change the schema mid-stream: the dict form would
    /// yield differently-keyed chunks and the parquet writer, which zips columns
    /// positionally against the schema it opened with, would write a passthrough
    /// year into `decoded_model_year`. Refuse instead, in one place, so all three
    /// output modes fail the same way.
    fn advance_file(&mut self) -> Result<bool, ParquetError> {
        let Some(path) = self.files.next() else {
            return Ok(false);
        };
        let reader_batch_size = if self.feedback.is_some() {
            65_536
        } else {
            self.opts.batch_size.max(1)
        };
        let st = FileState::open(
            &path,
            &self.opts,
            &self.metas,
            self.now_micros,
            reader_batch_size,
        )?;
        let schema = st.decoder.out_schema();
        match &self.out_schema {
            Some(first) if first != schema => {
                return Err(ParquetError::Config(format!(
                    "{}: passes through [{}], but the first file passes through [{}] — \
                     every file in a directory must resolve the same columns; \
                     name the VIN/year columns explicitly",
                    path.display(),
                    passthrough_names(schema, self.metas.len()),
                    passthrough_names(first, self.metas.len()),
                )))
            }
            Some(_) => {}
            None => self.out_schema = Some(schema.clone()),
        }
        self.state = Some(st);
        Ok(true)
    }

    /// Pull, decode, and project the next chunk. Fused: once a call has failed,
    /// every later one reports exhaustion rather than resuming past the gap.
    pub fn next_chunk(&mut self) -> Result<Option<RecordBatch>, ParquetError> {
        if self.failed {
            return Ok(None);
        }
        let r = self.next_chunk_inner();
        self.failed = r.is_err();
        r
    }

    fn next_chunk_inner(&mut self) -> Result<Option<RecordBatch>, ParquetError> {
        if self.feedback.is_none() {
            return match self.next_input()? {
                Some((batch, decoder)) => decoder.decode_batch(&batch).map(Some),
                None => Ok(None),
            };
        }
        loop {
            if self.state.is_none() && !self.advance_file()? {
                return Ok(None);
            }
            if let Some(batch) = self.next_adaptive_batch()? {
                return Ok(Some(batch));
            }
            self.state = None;
        }
    }

    /// The next batch as read, the VIN and year columns only, with the
    /// decoder bound to its file.
    fn next_input(&mut self) -> Result<Option<(RecordBatch, &ArrowDecoder)>, ParquetError> {
        loop {
            if self.state.is_none() && !self.advance_file()? {
                return Ok(None);
            }
            let st = self.state.as_mut().expect("a file is open");
            match st.reader.next().transpose() {
                Err(e) => return Err(ParquetError::Io(format!("reading row group: {e}"))),
                Ok(Some(batch)) => {
                    let st = self.state.as_ref().expect("a file is open");
                    return Ok(Some((batch, &st.decoder)));
                }
                // File drained — fall through to the next one, if any.
                Ok(None) => self.state = None,
            }
        }
    }

    fn next_adaptive_batch(&mut self) -> Result<Option<RecordBatch>, ParquetError> {
        let feedback = self.feedback.as_ref().expect("adaptive mode").clone();
        let target = feedback.next_rows();
        let started = Instant::now();
        let input = loop {
            let st = self.state.as_mut().expect("a file is open");
            if let Some(batch) = st.rebatcher.take(target)? {
                break Some(batch);
            }
            if st.exhausted {
                break st.rebatcher.finish()?;
            }
            match st.reader.next().transpose() {
                Err(e) => return Err(ParquetError::Io(format!("reading row group: {e}"))),
                Ok(Some(batch)) => st.rebatcher.push(batch),
                Ok(None) => st.exhausted = true,
            }
        };
        let Some(input) = input else {
            return Ok(None);
        };
        let rows = input.num_rows();
        let decoder = &self.state.as_ref().expect("a file is open").decoder;
        let mut working_bytes = 0usize;
        let output = feedback.decode(rows, || {
            let output = decoder.decode_batch(&input)?;
            working_bytes = decoder.batch_working_bytes(&output);
            Ok::<_, ParquetError>((output, working_bytes))
        })?;
        feedback.observe_total(rows, started.elapsed(), working_bytes);
        Ok(Some(output))
    }
}

impl Iterator for ParquetChunkIter {
    type Item = Result<RecordBatch, ParquetError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.next_chunk().transpose()
    }
}

/// Where `dst` would land, whether or not it exists yet: an existing path
/// resolved, otherwise its resolved parent plus the file name. `None` when
/// neither resolves — a source that is not there and a destination that cannot
/// be created are both reported later, with better messages.
fn resolve_dst(dst: &Path) -> Option<PathBuf> {
    if let Ok(p) = dst.canonicalize() {
        return Some(p);
    }
    let parent = match dst.parent() {
        Some(p) if p.as_os_str().is_empty() => Path::new("."),
        Some(p) => p,
        None => return None,
    };
    Some(parent.canonicalize().ok()?.join(dst.file_name()?))
}

/// Keep source paths separate from generated output. Replacing the source loses
/// the original input, and adding output inside a source directory changes what
/// the next job reads. Refuse both before consuming the stream.
pub fn check_dst_outside_src(src: &Path, dst: &Path) -> Result<(), ParquetError> {
    let (Ok(src_real), Some(dst_real)) = (src.canonicalize(), resolve_dst(dst)) else {
        return Ok(());
    };
    if src_real.is_dir() {
        if dst_real.starts_with(&src_real) {
            return Err(ParquetError::Config(format!(
                "destination {} is inside the source directory {} — write it elsewhere",
                dst.display(),
                src.display()
            )));
        }
    } else if dst_real == src_real {
        return Err(ParquetError::Config(format!(
            "destination {} is the source being decoded — write it elsewhere",
            dst.display()
        )));
    }
    Ok(())
}

/// Decode a whole source into `dst`, returning the rows written.
pub fn decode_parquet_to_file(
    src: &Path,
    dst: &Path,
    opts: ParquetOpts,
) -> Result<usize, ParquetError> {
    check_dst_outside_src(src, dst)?;
    let row_group = opts.batch_size.max(1);
    let compression = opts.compression;
    let iter = open_chunks(src, opts)?;
    let schema = iter
        .out_schema
        .clone()
        .ok_or_else(|| ParquetError::Config("source expanded to no files".to_string()))?;
    ParquetSink::create_with_compression(schema, dst, row_group, compression)?.write_all(iter)
}

/// Decode a whole source into `dst` as an Arrow IPC stream (readable with
/// `pyarrow.ipc.open_stream` / `polars.read_ipc_stream`), returning the rows written.
pub fn decode_ipc_to_file(
    src: &Path,
    dst: &Path,
    opts: ParquetOpts,
    compression: IpcCompression,
) -> Result<usize, ParquetError> {
    check_dst_outside_src(src, dst)?;
    let iter = open_chunks(src, opts)?;
    let schema = iter
        .out_schema
        .clone()
        .ok_or_else(|| ParquetError::Config("source expanded to no files".to_string()))?;
    IpcSink::create(schema, dst, compression)?.write_all(iter)
}

/// Write every batch a reader yields to `dst` as Snappy parquet, one row group
/// per batch; returns the rows written.
///
/// The reader's schema opens the file, so a zero-row source still writes a valid
/// (empty) parquet with the right columns. One row group per batch keeps peak
/// write-side memory at O(batch), matching the read side.
pub fn write_parquet(
    batches: impl Iterator<Item = Result<RecordBatch, ParquetError>>,
    schema: SchemaRef,
    dst: &Path,
    row_group: usize,
) -> Result<usize, ParquetError> {
    ParquetSink::create(schema, dst, row_group)?.write_all(batches)
}

pub fn write_parquet_adaptive(
    batches: impl Iterator<Item = Result<RecordBatch, ParquetError>>,
    schema: SchemaRef,
    dst: &Path,
    feedback: BatchFeedback,
) -> Result<usize, ParquetError> {
    ParquetSink::create_adaptive(schema, dst, feedback)?.write_all(batches)
}

/// A parquet destination that is ready to take batches: the temporary file
/// beside `dst` is reserved and the writer built. Opening it before taking a
/// one-shot source means a bad destination fails while the source is unread.
pub struct ParquetSink {
    writer: ArrowWriter<BufWriter<std::fs::File>>,
    tmp: TempOutput,
    dst: PathBuf,
    destination_permissions: Option<std::fs::Permissions>,
    feedback: Option<BatchFeedback>,
}

fn reserve_temp_file(
    dst: &Path,
) -> Result<(TempOutput, File, Option<std::fs::Permissions>), ParquetError> {
    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    let destination_permissions = std::fs::metadata(dst)
        .ok()
        .filter(|metadata| metadata.is_file())
        .map(|metadata| metadata.permissions());
    let parent = dst.parent().unwrap_or_else(|| Path::new("."));
    let (tmp, out) = (0..100)
        .find_map(|_| {
            let nonce = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let token = RandomState::new().hash_one(nonce);
            let tmp = parent.join(format!(".ultravin-{}-{token:016x}.tmp", std::process::id()));
            let mut opts = OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            if let Some(perms) = &destination_permissions {
                use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
                // Restrict the temp file at open time to match the file it
                // replaces so restricted (e.g. 0o600) outputs are never
                // world-readable during writes; keep owner rw until close.
                opts.mode((perms.mode() & 0o777) | 0o600);
            }
            match opts.open(&tmp) {
                Ok(file) => Some(Ok((tmp, file))),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => None,
                Err(e) => Some(Err(ParquetError::Io(format!("{}: {e}", tmp.display())))),
            }
        })
        .unwrap_or_else(|| {
            Err(ParquetError::Io(format!(
                "could not reserve a temporary file next to {}",
                dst.display()
            )))
        })?;
    Ok((TempOutput(tmp), out, destination_permissions))
}

/// An Arrow IPC stream destination that atomically replaces `dst` only after
/// every batch and the EOS marker have been written.
///
/// Uses the IPC Stream format (rather than File) so dictionary-encoded text
/// columns can replace dictionaries per batch in O(batch) memory; both
/// `pyarrow.ipc.open_stream` and `polars.read_ipc_stream` read it directly.
pub struct IpcSink {
    writer: arrow_ipc::writer::StreamWriter<BufWriter<File>>,
    tmp: TempOutput,
    dst: PathBuf,
    destination_permissions: Option<std::fs::Permissions>,
    feedback: Option<BatchFeedback>,
}

impl IpcSink {
    pub fn create(
        schema: SchemaRef,
        dst: &Path,
        compression: IpcCompression,
    ) -> Result<Self, ParquetError> {
        Self::open(schema, dst, compression, None)
    }

    pub fn create_adaptive(
        schema: SchemaRef,
        dst: &Path,
        compression: IpcCompression,
        feedback: BatchFeedback,
    ) -> Result<Self, ParquetError> {
        Self::open(schema, dst, compression, Some(feedback))
    }

    fn open(
        schema: SchemaRef,
        dst: &Path,
        compression: IpcCompression,
        feedback: Option<BatchFeedback>,
    ) -> Result<Self, ParquetError> {
        let write_opts = match compression {
            IpcCompression::Lz4 => arrow_ipc::writer::IpcWriteOptions::default()
                .try_with_compression(Some(arrow_ipc::CompressionType::LZ4_FRAME))
                .map_err(ParquetError::from)?,
            IpcCompression::Uncompressed => arrow_ipc::writer::IpcWriteOptions::default(),
        };
        let (tmp, out, destination_permissions) = reserve_temp_file(dst)?;
        let writer = arrow_ipc::writer::StreamWriter::try_new_with_options(
            BufWriter::with_capacity(1 << 20, out),
            schema.as_ref(),
            write_opts,
        )
        .map_err(|e| ParquetError::Io(format!("{}: {e}", tmp.0.display())))?;
        Ok(Self {
            writer,
            tmp,
            dst: dst.to_path_buf(),
            destination_permissions,
            feedback,
        })
    }

    /// Write every batch on a scoped background thread (overlapping decode with
    /// compression and disk I/O), then install the finished file at `dst`.
    pub fn write_all(
        self,
        batches: impl Iterator<Item = Result<RecordBatch, ParquetError>>,
    ) -> Result<usize, ParquetError> {
        let mut writer = self.writer;
        let tmp_path = &self.tmp.0;
        let rows = std::thread::scope(|scope| -> Result<usize, ParquetError> {
            let (tx, rx) = mpsc::sync_channel::<RecordBatch>(1);
            let writer_thread = scope.spawn(move || -> Result<(), arrow_schema::ArrowError> {
                for batch in rx {
                    writer.write(&batch)?;
                }
                writer.finish()?;
                writer.into_inner()?.flush().map_err(Into::into)
            });
            let mut rows = 0usize;
            let mut iter_res: Result<(), ParquetError> = Ok(());
            for batch in batches {
                let batch = match batch {
                    Ok(batch) => batch,
                    Err(e) => {
                        iter_res = Err(e);
                        break;
                    }
                };
                rows += batch.num_rows();
                let started = Instant::now();
                let sent = tx.send(batch);
                if let Some(feedback) = &self.feedback {
                    feedback.add_output_time(started.elapsed());
                }
                if sent.is_err() {
                    break;
                }
            }
            drop(tx);
            let write_res = writer_thread
                .join()
                .unwrap_or_else(|payload| std::panic::resume_unwind(payload));
            iter_res?;
            write_res
                .map_err(|e| ParquetError::Io(format!("finalizing {}: {e}", tmp_path.display())))?;
            Ok(rows)
        })?;
        Written::new(self.tmp, self.dst, self.destination_permissions)?.install()?;
        Ok(rows)
    }
}

impl ParquetSink {
    /// One row group per `row_group` rows, Snappy-compressed, as [`write_parquet`] writes.
    pub fn create(schema: SchemaRef, dst: &Path, row_group: usize) -> Result<Self, ParquetError> {
        Self::open(schema, dst, row_group, ParquetCompression::Snappy, None)
    }

    /// One row group per `row_group` rows with the requested compression codec.
    pub fn create_with_compression(
        schema: SchemaRef,
        dst: &Path,
        row_group: usize,
        compression: ParquetCompression,
    ) -> Result<Self, ParquetError> {
        Self::open(schema, dst, row_group, compression, None)
    }

    /// As [`write_parquet_adaptive`] writes, timing each flush into `feedback`.
    pub fn create_adaptive(
        schema: SchemaRef,
        dst: &Path,
        feedback: BatchFeedback,
    ) -> Result<Self, ParquetError> {
        Self::open(
            schema,
            dst,
            65_536,
            ParquetCompression::Snappy,
            Some(feedback),
        )
    }

    /// As [`Self::create_adaptive`] writes, with the requested compression codec.
    pub fn create_adaptive_with_compression(
        schema: SchemaRef,
        dst: &Path,
        feedback: BatchFeedback,
        compression: ParquetCompression,
    ) -> Result<Self, ParquetError> {
        Self::open(schema, dst, 65_536, compression, Some(feedback))
    }

    fn open(
        schema: SchemaRef,
        dst: &Path,
        row_group: usize,
        compression: ParquetCompression,
        feedback: Option<BatchFeedback>,
    ) -> Result<Self, ParquetError> {
        let mut builder = WriterProperties::builder()
            .set_compression(compression.to_parquet())
            .set_statistics_enabled(EnabledStatistics::Chunk)
            .set_max_row_group_row_count(Some(row_group.max(1)));
        // The first column is the passthrough VIN column: VINs are almost all
        // distinct, so dictionary encoding builds and then discards a full hash
        // table on every row group (same optimization as `decode_compact`).
        if let Some(first) = schema.fields().first() {
            if first.data_type() == &DataType::Utf8 {
                builder = builder
                    .set_column_dictionary_enabled(ColumnPath::from(first.name().as_str()), false);
            }
        }
        let props = builder.build();
        Self::with_props(schema, dst, props, feedback)
    }

    fn with_props(
        schema: SchemaRef,
        dst: &Path,
        props: WriterProperties,
        feedback: Option<BatchFeedback>,
    ) -> Result<Self, ParquetError> {
        let (tmp, out, destination_permissions) = reserve_temp_file(dst)?;
        let writer =
            ArrowWriter::try_new(BufWriter::with_capacity(2 << 20, out), schema, Some(props))
                .map_err(|e| ParquetError::Io(format!("{}: {e}", tmp.0.display())))?;
        Ok(Self {
            writer,
            tmp,
            dst: dst.to_path_buf(),
            destination_permissions,
            feedback,
        })
    }

    /// Write every batch, then install the finished file at `dst`; returns the
    /// rows written. Any error leaves `dst` untouched and removes the temp file.
    /// Encoded row groups (~1-2 MiB compressed) flush to disk on a scoped
    /// background thread so file writes overlap with decoding the next batch.
    pub fn write_all(
        self,
        batches: impl Iterator<Item = Result<RecordBatch, ParquetError>>,
    ) -> Result<usize, ParquetError> {
        let io =
            |e: parquet::errors::ParquetError| ParquetError::Io(format!("writing row group: {e}"));
        let (mut serialized, factory) = self.writer.into_serialized_writer().map_err(io)?;
        let max_rows = serialized
            .properties()
            .max_row_group_row_count()
            .unwrap_or(usize::MAX);
        debug_assert!(serialized.properties().max_row_group_bytes().is_none());
        let tmp_path = &self.tmp.0;
        let rows = std::thread::scope(|scope| -> Result<usize, ParquetError> {
            let (tx, rx) = mpsc::sync_channel::<Vec<ArrowColumnChunk>>(1);
            let writer_thread = scope.spawn(move || -> WriteResult<()> {
                for chunks in rx {
                    let mut group = serialized.next_row_group()?;
                    for chunk in chunks {
                        chunk.append_to_row_group(&mut group)?;
                    }
                    group.close()?;
                }
                serialized.close().map(drop)
            });
            let mut groups = RowGroups::new(factory, max_rows, tx);
            let mut rows = 0usize;
            let mut encode_res: Result<(), ParquetError> = Ok(());
            for batch in batches {
                let batch = match batch {
                    Ok(batch) => batch,
                    Err(e) => {
                        encode_res = Err(e);
                        break;
                    }
                };
                rows += batch.num_rows();
                let started = Instant::now();
                let step = if let Some(feedback) = &self.feedback {
                    let r = groups.write_and_flush(&batch);
                    feedback.add_output_time(started.elapsed());
                    r
                } else {
                    groups.write(&batch)
                };
                if let Err(e) = step {
                    encode_res = Err(io(e));
                    break;
                }
            }
            if encode_res.is_ok() {
                if let Err(e) = groups.flush() {
                    encode_res = Err(io(e));
                }
            }
            drop(groups);
            let write_res = writer_thread
                .join()
                .unwrap_or_else(|payload| std::panic::resume_unwind(payload));
            encode_res?;
            write_res
                .map_err(|e| ParquetError::Io(format!("finalizing {}: {e}", tmp_path.display())))?;
            Ok(rows)
        })?;
        Written::new(self.tmp, self.dst, self.destination_permissions)?.install()?;
        Ok(rows)
    }

    /// Write every batch, each row group of about `row_group` rows buffered
    /// and its columns encoded in parallel on `encoders` (with many columns,
    /// encoding is the work, and it splits by column); then finish the temp
    /// file but leave `dst` alone until [`Written::install`].
    fn write_parallel(
        self,
        batches: impl Iterator<Item = Result<RecordBatch, ParquetError>>,
        row_group: usize,
        encoders: &rayon::ThreadPool,
    ) -> Result<(usize, Written), ParquetError> {
        let io =
            |e: parquet::errors::ParquetError| ParquetError::Io(format!("writing row group: {e}"));
        let (mut file, columns) = self.writer.into_serialized_writer().map_err(io)?;
        let (mut rows, mut groups) = (0, 0);
        let mut pending: Vec<RecordBatch> = Vec::new();
        let mut batches = batches.peekable();
        while let Some(batch) = batches.next() {
            let batch = batch?;
            rows += batch.num_rows();
            pending.push(batch);
            let buffered: usize = pending.iter().map(RecordBatch::num_rows).sum();
            if buffered < row_group && batches.peek().is_some() {
                continue;
            }
            let writers = columns.create_column_writers(groups).map_err(io)?;
            let chunks = encode_columns(
                writers,
                &pending,
                file.schema_descr(),
                file.properties(),
                encoders,
            )?;
            let mut group = file.next_row_group().map_err(io)?;
            for chunk in chunks {
                chunk.append_to_row_group(&mut group).map_err(io)?;
            }
            group.close().map_err(io)?;
            pending.clear();
            groups += 1;
        }
        let tmp = &self.tmp.0;
        file.close()
            .map_err(|e| ParquetError::Io(format!("finalizing {}: {e}", tmp.display())))?;
        let written = Written::new(self.tmp, self.dst, self.destination_permissions)?;
        Ok((rows, written))
    }

    /// Write every batch by slicing it zero-copy into row groups of at most
    /// `sub_row_group` rows and encoding all `(slice, column)` pairs in
    /// parallel on `encoders` (splitting a narrow column such as `vin` across
    /// workers), appending row groups strictly in slice order. Leaves `dst`
    /// untouched until [`Written::install`].
    fn write_chunked_parallel(
        self,
        batches: impl Iterator<Item = Result<RecordBatch, ParquetError>>,
        sub_row_group: usize,
        encoders: &rayon::ThreadPool,
    ) -> Result<(usize, Written), ParquetError> {
        use rayon::prelude::*;
        let io =
            |e: parquet::errors::ParquetError| ParquetError::Io(format!("writing row group: {e}"));
        let (mut file, columns) = self.writer.into_serialized_writer().map_err(io)?;
        let step = sub_row_group.max(1);
        let (mut rows, mut groups) = (0usize, 0usize);
        for batch in batches {
            let batch = batch?;
            let total = batch.num_rows();
            if total == 0 {
                continue;
            }
            rows += total;
            let schema = batch.schema();
            let parquet_schema = file.schema_descr();
            let props = file.properties();
            let num_cols = schema.fields().len();
            let direct_eligible: Vec<bool> = (0..num_cols)
                .map(|i| can_encode_plain_direct(schema.field(i), &parquet_schema.column(i), props))
                .collect();
            let n_slices = total.div_ceil(step);
            let mut slices = Vec::with_capacity(n_slices);
            let mut tasks = Vec::with_capacity(n_slices * num_cols);
            for slice_idx in 0..n_slices {
                let off = slice_idx * step;
                let len = step.min(total - off);
                slices.push(if off == 0 && len == total {
                    batch.clone()
                } else {
                    batch.slice(off, len)
                });
                let writers = columns
                    .create_column_writers(groups + slice_idx)
                    .map_err(io)?;
                assert_eq!(writers.len(), num_cols, "one leaf per column");
                for (col_idx, writer) in writers.into_iter().enumerate() {
                    tasks.push((slice_idx, col_idx, writer));
                }
            }
            let encoded: Vec<(usize, usize, EncodedChunk)> = encoders
                .install(|| {
                    tasks
                        .into_par_iter()
                        .map_init(
                            SnappyScratch::default,
                            |scratch, (slice_idx, col_idx, mut writer)| {
                                let slice = &slices[slice_idx];
                                let field = schema.field(col_idx);
                                if direct_eligible[col_idx] {
                                    let descr = parquet_schema.column(col_idx);
                                    if let Some(chunk) = encode_plain_direct_with_scratch(
                                        slice.column(col_idx),
                                        field,
                                        &descr,
                                        props,
                                        scratch,
                                    )? {
                                        return Ok((slice_idx, col_idx, chunk));
                                    }
                                }
                                for leaf in compute_leaves(field, slice.column(col_idx))? {
                                    writer.write(&leaf)?;
                                }
                                writer
                                    .close()
                                    .map(|chunk| (slice_idx, col_idx, EncodedChunk::Arrow(chunk)))
                            },
                        )
                        .collect::<Result<_, _>>()
                })
                .map_err(|e| ParquetError::Io(format!("encoding column: {e}")))?;
            let mut ordered: Vec<Vec<Option<EncodedChunk>>> = (0..n_slices)
                .map(|_| (0..num_cols).map(|_| None).collect())
                .collect();
            for (slice_idx, col_idx, chunk) in encoded {
                ordered[slice_idx][col_idx] = Some(chunk);
            }
            for slice_chunks in ordered {
                let mut group = file.next_row_group().map_err(io)?;
                for chunk in slice_chunks {
                    chunk
                        .expect("every column encoded")
                        .append_to_row_group(&mut group)
                        .map_err(io)?;
                }
                group.close().map_err(io)?;
            }
            groups += n_slices;
        }
        let tmp = &self.tmp.0;
        file.close()
            .map_err(|e| ParquetError::Io(format!("finalizing {}: {e}", tmp.display())))?;
        let written = Written::new(self.tmp, self.dst, self.destination_permissions)?;
        Ok((rows, written))
    }
}

/// A finished parquet file waiting beside its destination; dropping it
/// removes the file.
struct Written {
    tmp: TempOutput,
    dst: PathBuf,
}

impl Written {
    /// A closed temp file, given the permissions of the file it replaces.
    fn new(
        tmp: TempOutput,
        dst: PathBuf,
        permissions: Option<std::fs::Permissions>,
    ) -> Result<Self, ParquetError> {
        if let Some(permissions) = permissions {
            std::fs::set_permissions(&tmp.0, permissions).map_err(|e| {
                ParquetError::Io(format!("setting permissions on {}: {e}", tmp.0.display()))
            })?;
        }
        Ok(Self { tmp, dst })
    }

    fn install(self) -> Result<(), ParquetError> {
        std::fs::rename(&self.tmp.0, &self.dst).map_err(|e| {
            ParquetError::Io(format!(
                "installing completed parquet at {}: {e}",
                self.dst.display()
            ))
        })?;
        self.tmp.keep();
        Ok(())
    }
}

/// Removes an incomplete output on every error path. The destination itself is
/// untouched until the parquet footer has been written successfully.
struct TempOutput(PathBuf);

impl TempOutput {
    fn keep(mut self) {
        self.0.clear();
    }
}

impl Drop for TempOutput {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            #[cfg(windows)]
            if let Ok(metadata) = std::fs::metadata(&self.0) {
                let mut permissions = metadata.permissions();
                permissions.set_readonly(false);
                let _ = std::fs::set_permissions(&self.0, permissions);
            }
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

/// What [`ArrowWriter`] does with its batches, the same bytes, but each
/// batch's columns written in parallel on the decoder pool (encoding ~140
/// columns one after another was most of a wide decode's time). A file's
/// columns are independent: each column writer sees the same writes in the
/// same order as under `ArrowWriter`, so its pages are the same, and so are
/// the row groups, cut at the same rows.
struct RowGroups {
    factory: parquet::arrow::arrow_writer::ArrowRowGroupWriterFactory,
    max_rows: usize,
    next_group: usize,
    tx: mpsc::SyncSender<Vec<ArrowColumnChunk>>,
    /// The open row group's column writers and its rows so far.
    open: Option<(Vec<ArrowColumnWriter>, usize)>,
}

type WriteResult<T> = Result<T, parquet::errors::ParquetError>;

impl RowGroups {
    fn new(
        factory: parquet::arrow::arrow_writer::ArrowRowGroupWriterFactory,
        max_rows: usize,
        tx: mpsc::SyncSender<Vec<ArrowColumnChunk>>,
    ) -> Self {
        Self {
            factory,
            max_rows,
            next_group: 0,
            tx,
            open: None,
        }
    }

    fn send_group(&mut self, chunks: Vec<WriteResult<ArrowColumnChunk>>) -> WriteResult<()> {
        let ready: Vec<ArrowColumnChunk> = chunks.into_iter().collect::<WriteResult<_>>()?;
        self.tx.send(ready).map_err(|_| {
            parquet::errors::ParquetError::General("parquet file writer thread stopped".into())
        })
    }

    /// [`ArrowWriter::write`]: split a batch at the row-group limit, and close
    /// the group that reaches it.
    fn write(&mut self, batch: &RecordBatch) -> WriteResult<()> {
        let total = batch.num_rows();
        let mut offset = 0;
        while offset < total {
            let buffered = self.open.as_ref().map_or(0, |(_, rows)| *rows);
            let remaining = total - offset;
            let fits = self.max_rows - buffered;
            let take = remaining.min(fits);
            debug_assert!(take > 0);
            if offset == 0 && take == total {
                self.write_chunk(batch)?;
            } else {
                self.write_chunk(&batch.slice(offset, take))?;
            }
            offset += take;
        }
        Ok(())
    }

    /// [`ArrowWriter::write`] followed immediately by [`Self::flush`]: when a
    /// whole row group arrives in one batch (the adaptive mode and exact
    /// row-group chunks), creating, writing, and closing each column in one
    /// parallel pass halves barrier overhead and keeps column writers hot.
    fn write_and_flush(&mut self, batch: &RecordBatch) -> WriteResult<()> {
        if self.open.is_none() && batch.num_rows() > 0 && batch.num_rows() <= self.max_rows {
            return self.write_single_row_group(batch);
        }
        self.write(batch)?;
        self.flush()
    }

    fn write_single_row_group(&mut self, batch: &RecordBatch) -> WriteResult<()> {
        let group_idx = self.next_group;
        self.next_group += 1;
        let writers = self.factory.create_column_writers(group_idx)?;
        let schema = batch.schema();
        if writers.len() == schema.fields().len() {
            let num_rows = batch.num_rows();
            let active: Vec<bool> = batch
                .columns()
                .iter()
                .map(|c| c.null_count() < num_rows)
                .collect();
            let chunks = by_column_balanced(writers, &active, |i, mut writer| {
                for leaf in compute_leaves(schema.field(i), batch.column(i))? {
                    writer.write(&leaf)?;
                }
                writer.close()
            });
            self.send_group(chunks)
        } else {
            self.open = Some((writers, 0));
            self.write_chunk(batch)?;
            self.flush()
        }
    }

    fn write_chunk(&mut self, batch: &RecordBatch) -> WriteResult<()> {
        let rows = batch.num_rows();
        if self.open.is_none() && rows == self.max_rows {
            return self.write_single_row_group(batch);
        }
        if self.open.is_none() {
            let group = self.next_group;
            self.next_group += 1;
            self.open = Some((self.factory.create_column_writers(group)?, 0));
        }
        let (writers, buffered) = self.open.as_mut().expect("a row group is open");
        *buffered += rows;
        let schema = batch.schema();
        if writers.len() == schema.fields().len() {
            by_column(writers.iter_mut().collect(), |i, writer| {
                compute_leaves(schema.field(i), batch.column(i))?
                    .iter()
                    .try_for_each(|leaf| writer.write(leaf))
            })
            .into_iter()
            .collect::<WriteResult<()>>()?;
        } else {
            // A nested column has a writer per leaf; keep them in order.
            let mut writers = writers.iter_mut();
            for (field, column) in schema.fields().iter().zip(batch.columns()) {
                for leaf in compute_leaves(field, column)? {
                    writers.next().expect("a writer per leaf").write(&leaf)?;
                }
            }
        }
        if *buffered >= self.max_rows {
            self.flush()?;
        }
        Ok(())
    }

    /// Close the open row group, if any: its columns finish in parallel and
    /// are sent in schema order to the file writer thread.
    fn flush(&mut self) -> WriteResult<()> {
        let Some((writers, _)) = self.open.take() else {
            return Ok(());
        };
        let chunks = by_column(writers, |_, writer| writer.close());
        self.send_group(chunks)
    }
}

/// `work` on every column's item, in parallel on the decoder pool, item `i`
/// always on the pool's thread `i % threads`; the results in item order.
///
/// A column writer's buffers grow on whichever thread writes to it, and each
/// thread's allocator keeps its own high-water mark, so columns that moved
/// between threads from batch to batch (work stealing) raised every thread's
/// mark. Pinned, each thread holds about its own columns' share.
fn by_column<X: Send, R: Send>(items: Vec<X>, work: impl Fn(usize, X) -> R + Sync) -> Vec<R> {
    crate::install_batch_work(|| {
        let threads = rayon::current_num_threads();
        let mut shares: Vec<Vec<(usize, X)>> = (0..threads).map(|_| Vec::new()).collect();
        for (i, item) in items.into_iter().enumerate() {
            shares[i % threads].push((i, item));
        }
        let shares: Vec<std::sync::Mutex<Vec<(usize, X)>>> =
            shares.into_iter().map(std::sync::Mutex::new).collect();
        let mut done: Vec<(usize, R)> = rayon::broadcast(|thread| {
            let share = std::mem::take(
                &mut *shares[thread.index()]
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            );
            share
                .into_iter()
                .map(|(i, item)| (i, work(i, item)))
                .collect::<Vec<_>>()
        })
        .into_iter()
        .flatten()
        .collect();
        done.sort_unstable_by_key(|&(i, _)| i);
        done.into_iter().map(|(_, result)| result).collect()
    })
}

/// Like [`by_column`], but splits active (non-null) and all-null columns
/// separately across threads in deterministic order so a thread is never
/// stuck with a cluster of heavy columns while another only writes nulls.
/// Column 0 (the wide plain-encoded VIN column) counts as two active slots.
fn by_column_balanced<X: Send, R: Send>(
    items: Vec<X>,
    active: &[bool],
    work: impl Fn(usize, X) -> R + Sync,
) -> Vec<R> {
    crate::install_batch_work(|| {
        let threads = rayon::current_num_threads();
        let mut shares: Vec<Vec<(usize, X)>> = (0..threads).map(|_| Vec::new()).collect();
        let mut active_slot = 0usize;
        let mut null_slot = 0usize;
        for (i, item) in items.into_iter().enumerate() {
            let bucket = if active[i] {
                let b = active_slot % threads;
                active_slot += if i == 0 { 2 } else { 1 };
                b
            } else {
                let b = null_slot % threads;
                null_slot += 1;
                b
            };
            shares[bucket].push((i, item));
        }
        let shares: Vec<std::sync::Mutex<Vec<(usize, X)>>> =
            shares.into_iter().map(std::sync::Mutex::new).collect();
        let mut done: Vec<(usize, R)> = rayon::broadcast(|thread| {
            let share = std::mem::take(
                &mut *shares[thread.index()]
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            );
            share
                .into_iter()
                .map(|(i, item)| (i, work(i, item)))
                .collect::<Vec<_>>()
        })
        .into_iter()
        .flatten()
        .collect();
        done.sort_unstable_by_key(|&(i, _)| i);
        done.into_iter().map(|(_, result)| result).collect()
    })
}

/// O(1)-per-batch encoding cost estimate for a single column (zero row iteration).
/// Returns `0` iff the column is all-null across `batches`.
fn column_encode_cost(batches: &[RecordBatch], col_idx: usize) -> usize {
    let mut cost = 0usize;
    for batch in batches {
        let col = batch.column(col_idx);
        let non_null = col.len().saturating_sub(col.null_count());
        if non_null == 0 {
            continue;
        }
        let col_cost = match col.data_type() {
            DataType::Utf8 => {
                let s = col.as_string::<i32>();
                let offsets = s.value_offsets();
                let bytes = offsets
                    .last()
                    .zip(offsets.first())
                    .map_or(0, |(&end, &start)| {
                        end.saturating_sub(start).max(0) as usize
                    });
                bytes.saturating_add(non_null.saturating_mul(8))
            }
            DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Float16
            | DataType::Float32
            | DataType::Float64 => non_null.saturating_mul(2),
            _ => non_null.saturating_mul(4),
        };
        cost = cost.saturating_add(col_cost);
    }
    cost
}

/// Maximum distinct entries handled by the direct flat-nullable Utf8 dictionary
/// encoder before falling back to [`ArrowColumnWriter`].
const DIRECT_DICT_MAX_ENTRIES: usize = 4096;
/// Maximum serialized PLAIN dictionary buffer size (1 MiB, matching Parquet's
/// default dictionary page threshold) before falling back to [`ArrowColumnWriter`].
const DIRECT_DICT_MAX_BYTES: usize = 1024 * 1024;

/// A finished column chunk produced by either [`ArrowColumnWriter`] or the
/// direct dictionary encoder.
enum EncodedChunk {
    Arrow(ArrowColumnChunk),
    Raw {
        bytes: Vec<u8>,
        close: ColumnCloseResult,
    },
}

impl EncodedChunk {
    fn append_to_row_group<W: Write + Send>(
        self,
        writer: &mut SerializedRowGroupWriter<'_, W>,
    ) -> WriteResult<()> {
        match self {
            EncodedChunk::Arrow(chunk) => chunk.append_to_row_group(writer),
            EncodedChunk::Raw { bytes, close } => {
                writer.append_column(&bytes_as_chunk_reader(bytes), close)
            }
        }
    }
}

/// Move a `Vec<u8>` into a zero-copy `parquet::file::reader::ChunkReader`
/// without taking a direct Cargo dependency on `bytes`.
fn bytes_as_chunk_reader(data: Vec<u8>) -> impl ChunkReader {
    match (Page::DictionaryPage {
        buf: data.into(),
        num_values: 0,
        encoding: Encoding::PLAIN,
        is_sorted: false,
    }) {
        Page::DictionaryPage { buf, .. } => buf,
        _ => unreachable!(),
    }
}

fn can_encode_utf8_dict_direct(
    field: &Field,
    descr: &ColumnDescPtr,
    props: &WriterProperties,
) -> bool {
    field.data_type() == &DataType::Utf8
        && field.is_nullable()
        && descr.max_rep_level() == 0
        && descr.max_def_level() == 1
        && descr.physical_type() == ParquetType::BYTE_ARRAY
        && (descr.logical_type_ref() == Some(&LogicalType::String)
            || descr.converted_type() == ConvertedType::UTF8)
        && props.writer_version() == WriterVersion::PARQUET_1_0
        && props.dictionary_enabled(descr.path())
        && props.dictionary_page_encoding() == Encoding::PLAIN
        && props.dictionary_data_page_encoding() == Encoding::RLE_DICTIONARY
        && props.statistics_enabled(descr.path()) == EnabledStatistics::None
        && props.bloom_filter_properties(descr.path()).is_none()
        && matches!(
            props.compression(descr.path()),
            Compression::SNAPPY | Compression::UNCOMPRESSED
        )
}

#[inline(always)]
fn fx_hash_bytes(bytes: &[u8]) -> u64 {
    const K: u64 = 0x517cc1b727220a95;
    let n = bytes.len();
    if n <= 8 {
        let p = bytes.as_ptr();
        // SAFETY: every branch reads strictly within `[0, n)`.
        let word = unsafe {
            if n >= 4 {
                let lo = u64::from(p.cast::<u32>().read_unaligned());
                let hi = u64::from(p.add(n - 4).cast::<u32>().read_unaligned());
                lo | (hi << 32)
            } else if n >= 2 {
                let lo = u64::from(p.cast::<u16>().read_unaligned());
                let hi = u64::from(*p.add(n - 1));
                lo | (hi << 16)
            } else if n == 1 {
                u64::from(*p)
            } else {
                0
            }
        };
        let hash = (word ^ (n as u64)).wrapping_mul(K);
        return hash ^ (hash >> 32);
    }
    let mut hash: u64 = 0;
    let (chunks, rem) = bytes.as_chunks::<8>();
    for &chunk in chunks {
        let word = u64::from_ne_bytes(chunk);
        hash = (hash.rotate_left(5) ^ word).wrapping_mul(K);
    }
    if rem.len() >= 4 {
        let word = u32::from_ne_bytes(rem[..4].try_into().expect("4 bytes")) as u64;
        hash = (hash.rotate_left(5) ^ word).wrapping_mul(K);
        for &b in &rem[4..] {
            hash = (hash.rotate_left(5) ^ u64::from(b)).wrapping_mul(K);
        }
    } else {
        for &b in rem {
            hash = (hash.rotate_left(5) ^ u64::from(b)).wrapping_mul(K);
        }
    }
    hash ^ (hash >> 32)
}

#[inline]
fn push_vlq(buf: &mut Vec<u8>, mut val: usize) {
    loop {
        let byte = (val & 0x7f) as u8;
        val >>= 7;
        if val == 0 {
            buf.push(byte);
            return;
        }
        buf.push(byte | 0x80);
    }
}

#[inline]
fn push_rle_run(buf: &mut Vec<u8>, bit_width: u8, value: u16, count: usize) {
    debug_assert!(count > 0);
    push_vlq(buf, count << 1);
    let nbytes = usize::from(bit_width).div_ceil(8);
    if nbytes > 0 {
        let le = value.to_le_bytes();
        buf.extend_from_slice(&le[..nbytes]);
    }
}

/// Coalescing RLE emitter for `bit_width = 1` definition levels.
struct DefLevelRle {
    buf: Vec<u8>,
    has_pending: bool,
    pending_val: u16,
    pending_count: usize,
}

impl DefLevelRle {
    fn new(capacity: usize) -> Self {
        let mut buf = Vec::with_capacity(capacity);
        // Reserve 4 bytes for the DataPage v1 LE byte-length prefix.
        buf.extend_from_slice(&0u32.to_le_bytes());
        Self {
            buf,
            has_pending: false,
            pending_val: 0,
            pending_count: 0,
        }
    }

    #[inline]
    fn finish_pending(&mut self) {
        if self.has_pending {
            push_rle_run(&mut self.buf, 1, self.pending_val, self.pending_count);
            self.has_pending = false;
            self.pending_count = 0;
        }
    }

    #[inline]
    fn push_run(&mut self, val: u16, count: usize) {
        if count == 0 {
            return;
        }
        if self.has_pending && self.pending_val == val {
            self.pending_count += count;
        } else {
            if self.has_pending {
                push_rle_run(&mut self.buf, 1, self.pending_val, self.pending_count);
            }
            self.has_pending = true;
            self.pending_val = val;
            self.pending_count = count;
        }
    }

    fn finish(mut self) -> Vec<u8> {
        if self.has_pending {
            push_rle_run(&mut self.buf, 1, self.pending_val, self.pending_count);
        }
        let def_len = (self.buf.len() - 4) as i32;
        self.buf[..4].copy_from_slice(&def_len.to_le_bytes());
        self.buf
    }
}

#[cfg(test)]
#[inline(always)]
fn pack_group_8(dst: &mut [u8], bit_width: u8, group: &[u16; 8]) {
    let bw = usize::from(bit_width);
    debug_assert!(bw <= 16);
    debug_assert!(dst.len() >= bw);
    if bw <= 8 {
        let acc = u64::from(group[0])
            | (u64::from(group[1]) << bw)
            | (u64::from(group[2]) << (bw * 2))
            | (u64::from(group[3]) << (bw * 3))
            | (u64::from(group[4]) << (bw * 4))
            | (u64::from(group[5]) << (bw * 5))
            | (u64::from(group[6]) << (bw * 6))
            | (u64::from(group[7]) << (bw * 7));
        dst[..bw].copy_from_slice(&acc.to_le_bytes()[..bw]);
    } else {
        let acc = u128::from(group[0])
            | (u128::from(group[1]) << bw)
            | (u128::from(group[2]) << (bw * 2))
            | (u128::from(group[3]) << (bw * 3))
            | (u128::from(group[4]) << (bw * 4))
            | (u128::from(group[5]) << (bw * 5))
            | (u128::from(group[6]) << (bw * 6))
            | (u128::from(group[7]) << (bw * 7));
        dst[..bw].copy_from_slice(&acc.to_le_bytes()[..bw]);
    }
}

/// Write an 8-element bit-packed group using a single unaligned `u64`/`u128` store.
///
/// # Safety
/// Caller must ensure `dst` has at least `16` writable bytes (slack past `bw`).
#[inline(always)]
unsafe fn pack_group_8_ptr_slack(dst: *mut u8, bw: usize, group: &[u16; 8]) {
    debug_assert!(bw <= 16);
    if bw <= 8 {
        let acc = u64::from(group[0])
            | (u64::from(group[1]) << bw)
            | (u64::from(group[2]) << (bw * 2))
            | (u64::from(group[3]) << (bw * 3))
            | (u64::from(group[4]) << (bw * 4))
            | (u64::from(group[5]) << (bw * 5))
            | (u64::from(group[6]) << (bw * 6))
            | (u64::from(group[7]) << (bw * 7));
        dst.cast::<u64>().write_unaligned(acc.to_le());
    } else {
        let acc = u128::from(group[0])
            | (u128::from(group[1]) << bw)
            | (u128::from(group[2]) << (bw * 2))
            | (u128::from(group[3]) << (bw * 3))
            | (u128::from(group[4]) << (bw * 4))
            | (u128::from(group[5]) << (bw * 5))
            | (u128::from(group[6]) << (bw * 6))
            | (u128::from(group[7]) << (bw * 7));
        dst.cast::<u128>().write_unaligned(acc.to_le());
    }
}

fn encode_rle_indices(buf: &mut Vec<u8>, bit_width: u8, indices: &[u16]) {
    const MAX_GROUPS: usize = 63;
    let bw = usize::from(bit_width);
    assert!(bw <= 16, "u16 indices require bit_width <= 16");
    // Reserve generous upper bound plus 16 B slack for unaligned `u64`/`u128` stores.
    let est = indices.len().saturating_mul(bw) / 8 + indices.len() / 64 + MAX_GROUPS * bw + 32;
    buf.reserve(est);
    let mut bp_hdr: Option<usize> = None;
    let mut bp_groups = 0usize;
    let mut pending = [0u16; 8];
    let mut pending_len = 0usize;

    let flush_bit_packed = |out: &mut Vec<u8>, hdr: &mut Option<usize>, groups: &mut usize| {
        if let Some(hdr_idx) = hdr.take() {
            debug_assert!(*groups > 0 && *groups <= MAX_GROUPS);
            out[hdr_idx] = ((*groups << 1) | 1) as u8;
            *groups = 0;
        }
    };

    let push_bp_group =
        |out: &mut Vec<u8>, hdr: &mut Option<usize>, groups: &mut usize, group: &[u16; 8]| {
            if hdr.is_none() {
                out.reserve(1 + MAX_GROUPS * bw + 16);
                *hdr = Some(out.len());
                out.push(0);
            }
            // SAFETY: `hdr.is_some()` implies we reserved `1 + MAX_GROUPS * bw + 16` bytes
            // for this bit-packed run and `*groups < MAX_GROUPS`, so at least 16 writable
            // bytes remain at `out.len()`.
            unsafe {
                let len = out.len();
                pack_group_8_ptr_slack(out.as_mut_ptr().add(len), bw, group);
                out.set_len(len + bw);
            }
            *groups += 1;
            if *groups == MAX_GROUPS {
                flush_bit_packed(out, hdr, groups);
            }
        };

    let mut i = 0usize;
    let total = indices.len();
    let ptr = indices.as_ptr();
    while i < total {
        if pending_len == 0 && i + 8 <= total {
            // SAFETY: `i + 8 <= total`.
            let (w0, w1) = unsafe {
                (
                    std::ptr::read_unaligned(ptr.add(i).cast::<u64>()),
                    std::ptr::read_unaligned(ptr.add(i + 4).cast::<u64>()),
                )
            };
            let v = unsafe { *ptr.add(i) };
            let splat = u64::from(v).wrapping_mul(0x0001_0001_0001_0001);
            if w0 != splat || w1 != splat {
                // SAFETY: `i + 8 <= total` and `[u16; 8]` has the same layout as 8 contiguous `u16`s.
                let group: [u16; 8] = unsafe { std::ptr::read_unaligned(ptr.add(i).cast()) };
                push_bp_group(buf, &mut bp_hdr, &mut bp_groups, &group);
                i += 8;
                continue;
            }
            let mut run_end = i + 8;
            while run_end + 8 <= total {
                // SAFETY: `run_end + 8 <= total`.
                let (nw0, nw1) = unsafe {
                    (
                        std::ptr::read_unaligned(ptr.add(run_end).cast::<u64>()),
                        std::ptr::read_unaligned(ptr.add(run_end + 4).cast::<u64>()),
                    )
                };
                if nw0 != splat || nw1 != splat {
                    break;
                }
                run_end += 8;
            }
            while run_end < total && unsafe { *ptr.add(run_end) } == v {
                run_end += 1;
            }
            flush_bit_packed(buf, &mut bp_hdr, &mut bp_groups);
            push_rle_run(buf, bit_width, v, run_end - i);
            i = run_end;
            continue;
        }
        let v = indices[i];
        let mut run_end = i + 1;
        while run_end < total && indices[run_end] == v {
            run_end += 1;
        }
        let run_len = run_end - i;
        let mut run_rem = run_len;
        if pending_len > 0 && run_rem >= 8 {
            let fill = (8 - pending_len).min(run_rem);
            pending[pending_len..pending_len + fill].fill(v);
            pending_len += fill;
            run_rem -= fill;
            if pending_len == 8 {
                push_bp_group(buf, &mut bp_hdr, &mut bp_groups, &pending);
                pending_len = 0;
            }
        }
        if run_rem >= 8 {
            debug_assert_eq!(pending_len, 0);
            flush_bit_packed(buf, &mut bp_hdr, &mut bp_groups);
            push_rle_run(buf, bit_width, v, run_rem);
        } else {
            for _ in 0..run_rem {
                pending[pending_len] = v;
                pending_len += 1;
                if pending_len == 8 {
                    push_bp_group(buf, &mut bp_hdr, &mut bp_groups, &pending);
                    pending_len = 0;
                }
            }
        }
        i = run_end;
    }

    if pending_len > 0 {
        pending[pending_len..].fill(0);
        push_bp_group(buf, &mut bp_hdr, &mut bp_groups, &pending);
    }
    flush_bit_packed(buf, &mut bp_hdr, &mut bp_groups);
}

/// Upper bound on uncompressed bytes for a single direct `PLAIN` DataPage v1
/// so Snappy worst-case output (`32 + n + n / 6`) stays well under `i32::MAX`
/// for `PageLocation::compressed_page_size`.
const DIRECT_PLAIN_MAX_BYTES: usize = 1024 * 1024 * 1024;

fn can_encode_plain_direct(field: &Field, descr: &ColumnDescPtr, props: &WriterProperties) -> bool {
    let type_ok = match field.data_type() {
        DataType::Utf8 => {
            descr.physical_type() == ParquetType::BYTE_ARRAY
                && (descr.logical_type_ref() == Some(&LogicalType::String)
                    || descr.converted_type() == ConvertedType::UTF8)
        }
        DataType::UInt64 => {
            descr.physical_type() == ParquetType::INT64
                && (matches!(
                    descr.logical_type_ref(),
                    Some(LogicalType::Integer(int)) if int.bit_width == 64 && !int.is_signed
                ) || descr.converted_type() == ConvertedType::UINT_64)
        }
        _ => false,
    };
    let def_ok = if field.is_nullable() {
        descr.max_def_level() == 1
    } else {
        descr.max_def_level() == 0
    };
    type_ok
        && def_ok
        && descr.max_rep_level() == 0
        && props.writer_version() == WriterVersion::PARQUET_1_0
        && !props.dictionary_enabled(descr.path())
        && props
            .encoding(descr.path())
            .is_none_or(|e| e == Encoding::PLAIN)
        && props.statistics_enabled(descr.path()) == EnabledStatistics::None
        && props.bloom_filter_properties(descr.path()).is_none()
        && matches!(
            props.compression(descr.path()),
            Compression::SNAPPY | Compression::UNCOMPRESSED
        )
}

#[derive(Default)]
struct SnappyScratch {
    encoder: Option<snap::raw::Encoder>,
    buf: Vec<u8>,
    #[cfg(target_endian = "little")]
    vin_prefix_tab: Vec<(u64, u32)>,
}

fn compress_page_slice(
    buf: &[u8],
    compression: Compression,
    scratch: &mut SnappyScratch,
) -> WriteResult<(Vec<u8>, usize)> {
    let uncompressed_size = buf.len();
    match compression {
        Compression::UNCOMPRESSED => Ok((buf.to_vec(), uncompressed_size)),
        Compression::SNAPPY => {
            if buf.len() <= 60 {
                let n = buf.len();
                if n == 0 {
                    return Ok((vec![0], 0));
                }
                let mut out = Vec::with_capacity(n + 2);
                out.push(n as u8);
                out.push(((n - 1) << 2) as u8);
                out.extend_from_slice(buf);
                return Ok((out, uncompressed_size));
            }
            let need = snap::raw::max_compress_len(buf.len());
            if scratch.buf.len() < need {
                scratch.buf.resize(need, 0);
            }
            let enc = scratch.encoder.get_or_insert_with(snap::raw::Encoder::new);
            let n = enc
                .compress(buf, &mut scratch.buf)
                .map_err(|e| parquet::errors::ParquetError::General(format!("snappy: {e}")))?;
            Ok((scratch.buf[..n].to_vec(), uncompressed_size))
        }
        other => Err(parquet::errors::ParquetError::General(format!(
            "unsupported direct compression codec: {other}"
        ))),
    }
}

fn compress_page_buf(
    buf: Vec<u8>,
    compression: Compression,
    scratch: &mut SnappyScratch,
) -> WriteResult<(Vec<u8>, usize)> {
    if compression == Compression::UNCOMPRESSED {
        let uncompressed_size = buf.len();
        return Ok((buf, uncompressed_size));
    }
    compress_page_slice(&buf, compression, scratch)
}

fn finish_plain_page(
    data_bytes: Vec<u8>,
    uncompressed_size: usize,
    total_rows: usize,
    compression: Compression,
    descr: &ColumnDescPtr,
    props: &WriterProperties,
) -> WriteResult<EncodedChunk> {
    let mut tracked = TrackedWrite::new(Vec::with_capacity(data_bytes.len().saturating_add(64)));
    let data_spec = {
        let mut page_writer = SerializedPageWriter::new(&mut tracked);
        let data_page = CompressedPage::new(
            Page::DataPage {
                buf: data_bytes.into(),
                num_values: total_rows as u32,
                encoding: Encoding::PLAIN,
                def_level_encoding: Encoding::RLE,
                rep_level_encoding: Encoding::RLE,
                statistics: None,
            },
            uncompressed_size,
        );
        let data_spec = page_writer.write_page(data_page)?;
        page_writer.close()?;
        data_spec
    };
    let bytes = tracked.into_inner()?;
    let encodings = [Encoding::PLAIN, Encoding::RLE];
    let metadata = ColumnChunkMetaData::builder(descr.clone())
        .set_compression(compression)
        .set_encodings_mask(EncodingMask::new_from_encodings(encodings.iter()))
        .set_page_encoding_stats(vec![PageEncodingStats {
            page_type: PageType::DATA_PAGE,
            encoding: Encoding::PLAIN,
            count: 1,
        }])
        .set_total_compressed_size(data_spec.compressed_size as i64)
        .set_total_uncompressed_size(data_spec.uncompressed_size as i64)
        .set_num_values(total_rows as i64)
        .set_data_page_offset(data_spec.offset as i64)
        .build()?;
    let offset_index = (!props.offset_index_disabled()).then(|| OffsetIndexMetaData {
        page_locations: vec![PageLocation {
            offset: data_spec.offset as i64,
            compressed_page_size: data_spec.compressed_size as i32,
            first_row_index: 0,
        }],
        unencoded_byte_array_data_bytes: None,
    });
    Ok(EncodedChunk::Raw {
        bytes,
        close: ColumnCloseResult {
            bytes_written: data_spec.bytes_written,
            rows_written: total_rows as u64,
            metadata,
            bloom_filter: None,
            column_index: None,
            offset_index,
        },
    })
}

#[allow(clippy::too_many_arguments)]
fn finish_dict_page(
    dict_buf: Vec<u8>,
    num_dict_entries: usize,
    def_encoder: DefLevelRle,
    total_non_null: usize,
    indices: &[u16],
    total_rows: usize,
    descr: &ColumnDescPtr,
    props: &WriterProperties,
    scratch: &mut SnappyScratch,
) -> WriteResult<EncodedChunk> {
    let mut page_buf = def_encoder.finish();

    let bit_width = if num_dict_entries <= 1 {
        0u8
    } else {
        (usize::BITS - (num_dict_entries - 1).leading_zeros()) as u8
    };
    page_buf.push(bit_width);
    if num_dict_entries == 1 {
        push_rle_run(&mut page_buf, 0, 0, total_non_null);
    } else if num_dict_entries > 1 {
        encode_rle_indices(&mut page_buf, bit_width, indices);
    }

    let compression = props.compression(descr.path());
    let (dict_bytes, dict_uncompressed_size) = compress_page_buf(dict_buf, compression, scratch)?;
    let (data_bytes, data_uncompressed_size) = compress_page_buf(page_buf, compression, scratch)?;

    let mut tracked = TrackedWrite::new(Vec::with_capacity(
        dict_bytes
            .len()
            .saturating_add(data_bytes.len())
            .saturating_add(128),
    ));
    let (dict_spec, data_spec) = {
        let mut page_writer = SerializedPageWriter::new(&mut tracked);
        let dict_page = CompressedPage::new(
            Page::DictionaryPage {
                buf: dict_bytes.into(),
                num_values: num_dict_entries as u32,
                encoding: Encoding::PLAIN,
                is_sorted: false,
            },
            dict_uncompressed_size,
        );
        let dict_spec = page_writer.write_page(dict_page)?;
        let data_page = CompressedPage::new(
            Page::DataPage {
                buf: data_bytes.into(),
                num_values: total_rows as u32,
                encoding: Encoding::RLE_DICTIONARY,
                def_level_encoding: Encoding::RLE,
                rep_level_encoding: Encoding::RLE,
                statistics: None,
            },
            data_uncompressed_size,
        );
        let data_spec = page_writer.write_page(data_page)?;
        page_writer.close()?;
        (dict_spec, data_spec)
    };
    let bytes = tracked.into_inner()?;

    let total_compressed_size = (dict_spec.compressed_size + data_spec.compressed_size) as i64;
    let total_uncompressed_size =
        (dict_spec.uncompressed_size + data_spec.uncompressed_size) as i64;
    let bytes_written = dict_spec.bytes_written + data_spec.bytes_written;
    let encodings = [Encoding::RLE_DICTIONARY, Encoding::PLAIN, Encoding::RLE];
    let metadata = ColumnChunkMetaData::builder(descr.clone())
        .set_compression(compression)
        .set_encodings_mask(EncodingMask::new_from_encodings(encodings.iter()))
        .set_page_encoding_stats(vec![
            PageEncodingStats {
                page_type: PageType::DICTIONARY_PAGE,
                encoding: Encoding::PLAIN,
                count: 1,
            },
            PageEncodingStats {
                page_type: PageType::DATA_PAGE,
                encoding: Encoding::RLE_DICTIONARY,
                count: 1,
            },
        ])
        .set_total_compressed_size(total_compressed_size)
        .set_total_uncompressed_size(total_uncompressed_size)
        .set_num_values(total_rows as i64)
        .set_dictionary_page_offset(Some(dict_spec.offset as i64))
        .set_data_page_offset(data_spec.offset as i64)
        .build()?;

    let offset_index = (!props.offset_index_disabled()).then(|| OffsetIndexMetaData {
        page_locations: vec![PageLocation {
            offset: data_spec.offset as i64,
            compressed_page_size: data_spec.compressed_size as i32,
            first_row_index: 0,
        }],
        unencoded_byte_array_data_bytes: None,
    });

    Ok(EncodedChunk::Raw {
        bytes,
        close: ColumnCloseResult {
            bytes_written,
            rows_written: total_rows as u64,
            metadata,
            bloom_filter: None,
            column_index: None,
            offset_index,
        },
    })
}

/// Encode a raw Snappy uncompressed-length varint into `out`.
#[inline(always)]
fn push_snappy_varint(out: &mut Vec<u8>, mut n: usize) {
    while n >= 0x80 {
        out.push(((n as u8) & 0x7F) | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

/// Emit a literal of `1..=60` bytes into `out`.
///
/// # Safety
/// `out` must have at least `1 + bytes.len()` spare capacity and `1 <= bytes.len() <= 60`.
#[cfg(not(target_endian = "little"))]
#[inline(always)]
unsafe fn write_snappy_lit_short(dst: &mut *mut u8, bytes: &[u8]) {
    let len = bytes.len();
    debug_assert!((1..=60).contains(&len));
    unsafe {
        (*dst).write(((len - 1) as u8) << 2);
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), (*dst).add(1), len);
        *dst = (*dst).add(1 + len);
    }
}

/// Emit a Snappy Copy1 (`4..=11`, offset `1..=2047`) or Copy2 (`1..=64`, offset `1..=65535`).
///
/// # Safety
/// `dst` must have at least 3 spare bytes.
#[inline(always)]
unsafe fn write_snappy_copy(dst: &mut *mut u8, len: usize, offset: usize) {
    if len <= 11 && offset <= 2047 {
        debug_assert!(len >= 4 && offset >= 1);
        let b0 = (((len - 4) as u8) << 2) | ((((offset >> 8) as u8) & 0x07) << 5) | 0x01;
        let b1 = (offset & 0xFF) as u8;
        unsafe {
            (*dst).write(b0);
            (*dst).add(1).write(b1);
            *dst = (*dst).add(2);
        }
    } else {
        debug_assert!((1..=64).contains(&len) && (1..=65535).contains(&offset));
        let b0 = (((len - 1) as u8) << 2) | 0x02;
        unsafe {
            (*dst).write(b0);
            (*dst)
                .add(1)
                .cast::<u16>()
                .write_unaligned((offset as u16).to_le());
            *dst = (*dst).add(3);
        }
    }
}

/// Zero-copy spec-standard raw Snappy encoder for a packed stream of 17-byte
/// UTF-8 VINs formatted as Parquet `PLAIN` (`[17u32_le, vin[0..17]]` per row),
/// with optional `def_prefix` RLE header. Uses adjacent-row (`offset = 21`)
/// matching with duplicate-run coalescing — no hash table and no intermediate
/// `page_buf` copy.
fn compress_vins_17_snappy(
    vins_data: &[u8],
    len: usize,
    def_prefix: &[u8],
    scratch: &mut SnappyScratch,
) -> (Vec<u8>, usize) {
    let uncompressed_size = def_prefix.len() + len * 21;
    // Reserve generous upper bound: varint (<=10) + def_prefix (+2) + row0 (22) + rows*20.
    let need = 64 + def_prefix.len() + len * 21;
    let mut out = Vec::with_capacity(need);
    push_snappy_varint(&mut out, uncompressed_size);
    if !def_prefix.is_empty() {
        // `def_prefix` for an all-valid `DefLevelRle` chunk is always < 16 bytes.
        debug_assert!(def_prefix.len() <= 60);
        out.push(((def_prefix.len() - 1) as u8) << 2);
        out.extend_from_slice(def_prefix);
    }
    // SAFETY: `out` has capacity >= 64 + def_prefix.len() + len * 21. Every row
    // after row 0 emits at most `2 (Copy1) + 1 (lit tag) + 17 (bytes) = 20` bytes,
    // and duplicate runs emit at most `3` bytes per `3` rows.
    unsafe {
        let mut dst = out.as_mut_ptr().add(out.len());
        let src = vins_data.as_ptr();
        // Row 0: literal `[17u32_le, vin0[0..17]]` (21 bytes).
        dst.write((20u8) << 2);
        dst.add(1).cast::<u32>().write_unaligned(17u32.to_le());
        std::ptr::copy_nonoverlapping(src, dst.add(5), 17);
        dst = dst.add(22);

        let mut prev_lo = src.cast::<u64>().read_unaligned();
        let mut prev_hi = src.add(8).cast::<u64>().read_unaligned();
        let mut prev_b16 = *src.add(16);
        let mut dup_bytes = 0usize;
        #[cfg(target_endian = "little")]
        let tab = {
            const TAB_LEN: usize = 512;
            if scratch.vin_prefix_tab.len() != TAB_LEN {
                scratch.vin_prefix_tab.resize(TAB_LEN, (0, 0));
            } else {
                scratch.vin_prefix_tab.fill((0, 0));
            }
            let h0 = ((prev_lo as u32 & 0x00FF_FFFF).wrapping_mul(0x9E37_79B9) >> 23) as usize;
            scratch.vin_prefix_tab[h0] = (prev_lo, 1);
            scratch.vin_prefix_tab.as_mut_ptr()
        };

        for i in 1..len {
            let row_ptr = src.add(i * 17);
            let cur_lo = row_ptr.cast::<u64>().read_unaligned();
            let cur_hi = row_ptr.add(8).cast::<u64>().read_unaligned();
            let cur_b16 = *row_ptr.add(16);
            let diff_lo = cur_lo ^ prev_lo;
            if diff_lo == 0 {
                let diff_hi = cur_hi ^ prev_hi;
                if diff_hi == 0 && cur_b16 == prev_b16 {
                    // Exact duplicate of previous 21-byte logical row.
                    dup_bytes += 21;
                    if dup_bytes == 63 {
                        write_snappy_copy(&mut dst, 63, 21);
                        dup_bytes = 0;
                    }
                    continue;
                }
                if dup_bytes != 0 {
                    write_snappy_copy(&mut dst, dup_bytes, 21);
                    dup_bytes = 0;
                }
                if diff_hi == 0 {
                    write_snappy_copy(&mut dst, 20, 21);
                    #[cfg(target_endian = "little")]
                    {
                        dst.write(0); // 1-byte literal tag
                        dst.add(1).write(cur_b16);
                        dst = dst.add(2);
                    }
                    #[cfg(not(target_endian = "little"))]
                    write_snappy_lit_short(
                        &mut dst,
                        std::slice::from_raw_parts(row_ptr.add(16), 1),
                    );
                } else {
                    #[cfg(target_endian = "little")]
                    {
                        let n = (diff_hi.trailing_zeros() / 8) as usize;
                        let matched = 12 + n;
                        let rem_len = 9 - n; // 2..=9
                        write_snappy_copy(&mut dst, matched, 21);
                        dst.write(((rem_len - 1) as u8) << 2);
                        // Spare capacity has >= 53 bytes past `dst`, so writing
                        // 8 bytes safely spills at most 6 bytes into slack.
                        dst.add(1)
                            .cast::<u64>()
                            .write_unaligned((cur_hi >> (n * 8)).to_le());
                        dst.add(rem_len).write(cur_b16);
                        dst = dst.add(1 + rem_len);
                    }
                    #[cfg(not(target_endian = "little"))]
                    {
                        let n = (diff_hi.leading_zeros() / 8) as usize;
                        let matched = 12 + n;
                        let rem_start = matched - 4;
                        let rem_len = 17 - rem_start;
                        write_snappy_copy(&mut dst, matched, 21);
                        write_snappy_lit_short(
                            &mut dst,
                            std::slice::from_raw_parts(row_ptr.add(rem_start), rem_len),
                        );
                    }
                }
            } else {
                if dup_bytes != 0 {
                    write_snappy_copy(&mut dst, dup_bytes, 21);
                    dup_bytes = 0;
                }
                #[cfg(target_endian = "little")]
                {
                    let n_prev = (diff_lo.trailing_zeros() / 8) as usize; // 0..=7
                    let mut n = n_prev;
                    let mut use_offset = 21usize;
                    let h =
                        ((cur_lo as u32 & 0x00FF_FFFF).wrapping_mul(0x9E37_79B9) >> 23) as usize;
                    let slot = tab.add(h);
                    let (cand_lo, row_plus_1) = *slot;
                    *slot = (cur_lo, (i + 1) as u32);
                    if row_plus_1 != 0 {
                        let d = i - (row_plus_1 as usize - 1);
                        if d <= 3120 {
                            let diff_tab = cur_lo ^ cand_lo;
                            let m = if diff_tab == 0 {
                                8usize
                            } else {
                                (diff_tab.trailing_zeros() / 8) as usize
                            };
                            if d <= 97 {
                                let m_c1 = m.min(7);
                                if m_c1 > n_prev {
                                    n = m_c1;
                                    use_offset = d * 21;
                                }
                            } else if m > n_prev + 1 {
                                n = m;
                                use_offset = d * 21;
                            }
                        }
                    }
                    let matched = 4 + n;
                    let rem_len = 17 - n; // 9..=17
                    if use_offset == 21 {
                        debug_assert!((4..=11).contains(&matched));
                        dst.cast::<u16>()
                            .write_unaligned(u16::from_le_bytes([0x01 | ((n as u8) << 2), 21]));
                        dst = dst.add(2);
                    } else {
                        write_snappy_copy(&mut dst, matched, use_offset);
                    }
                    dst.write(((rem_len - 1) as u8) << 2);
                    if n == 8 {
                        dst.add(1).cast::<u64>().write_unaligned(cur_hi.to_le());
                        dst.add(9).write(cur_b16);
                    } else {
                        dst.add(1)
                            .cast::<u64>()
                            .write_unaligned((cur_lo >> (n * 8)).to_le());
                        dst.add(1 + (8 - n))
                            .cast::<u64>()
                            .write_unaligned(cur_hi.to_le());
                        dst.add(1 + (16 - n)).write(cur_b16);
                    }
                    dst = dst.add(1 + rem_len);
                }
                #[cfg(not(target_endian = "little"))]
                {
                    let n = (diff_lo.leading_zeros() / 8) as usize;
                    let matched = 4 + n;
                    let rem_len = 17 - n;
                    write_snappy_copy(&mut dst, matched, 21);
                    write_snappy_lit_short(
                        &mut dst,
                        std::slice::from_raw_parts(row_ptr.add(n), rem_len),
                    );
                }
            }
            prev_lo = cur_lo;
            prev_hi = cur_hi;
            prev_b16 = cur_b16;
        }
        if dup_bytes != 0 {
            write_snappy_copy(&mut dst, dup_bytes, 21);
        }
        let written = dst.offset_from(out.as_ptr()) as usize;
        out.set_len(written);
    }
    (out, uncompressed_size)
}

/// Zero-copy spec-standard raw Snappy encoder for non-null little-endian `u64`
/// slices (`vehicle_id` in `vins.parquet`). Coalesces identical `u64` runs with
/// overlapping `Copy2(offset = 8)` and shares unchanged high bytes via
/// `Copy1(offset = 8)`.
#[cfg(target_endian = "little")]
fn compress_u64_snappy(raw: &[u8], len: usize, _scratch: &mut SnappyScratch) -> (Vec<u8>, usize) {
    let uncompressed_size = len * 8;
    // Worst case: varint (<=10) + len * 9 bytes (literal tag + 8 bytes).
    let need = 32 + len * 9;
    let mut out = Vec::with_capacity(need);
    push_snappy_varint(&mut out, uncompressed_size);
    // SAFETY: `raw.len() == len * 8`, `out` capacity >= 32 + len * 9, and each
    // row emits at most 9 bytes (1 tag + 8 raw bytes).
    unsafe {
        let mut dst = out.as_mut_ptr().add(out.len());
        let src = raw.as_ptr();
        let mut prev = src.cast::<u64>().read_unaligned();
        dst.write((7u8) << 2);
        dst.add(1).cast::<u64>().write_unaligned(prev);
        dst = dst.add(9);
        let mut dup_bytes = 0usize;
        for i in 1..len {
            let cur_ptr = src.add(i * 8);
            let cur = cur_ptr.cast::<u64>().read_unaligned();
            let diff = cur ^ prev;
            if diff == 0 {
                dup_bytes += 8;
                if dup_bytes == 64 {
                    write_snappy_copy(&mut dst, 64, 8);
                    dup_bytes = 0;
                }
                continue;
            }
            if dup_bytes != 0 {
                write_snappy_copy(&mut dst, dup_bytes, 8);
                dup_bytes = 0;
            }
            if (diff >> 8) == 0 {
                dst.write(0); // 1-byte literal tag
                dst.add(1).write(*cur_ptr);
                dst.add(2)
                    .cast::<u16>()
                    .write_unaligned(u16::from_le_bytes([0x0d, 0x08]));
                dst = dst.add(4);
            } else if (diff >> 16) == 0 {
                dst.write(1u8 << 2); // 2-byte literal tag
                dst.add(1).cast::<u16>().write_unaligned(cur as u16);
                dst.add(3)
                    .cast::<u16>()
                    .write_unaligned(u16::from_le_bytes([0x09, 0x08]));
                dst = dst.add(5);
            } else if (diff >> 24) == 0 {
                dst.write(2u8 << 2); // 3-byte literal tag
                std::ptr::copy_nonoverlapping(cur_ptr, dst.add(1), 3);
                dst.add(4)
                    .cast::<u16>()
                    .write_unaligned(u16::from_le_bytes([0x05, 0x08]));
                dst = dst.add(6);
            } else {
                dst.write(7u8 << 2); // 8-byte literal tag
                dst.add(1).cast::<u64>().write_unaligned(cur);
                dst = dst.add(9);
            }
            prev = cur;
        }
        if dup_bytes != 0 {
            write_snappy_copy(&mut dst, dup_bytes, 8);
        }
        let written = dst.offset_from(out.as_ptr()) as usize;
        out.set_len(written);
    }
    (out, uncompressed_size)
}

fn finish_def_levels(
    cols: &[&ArrayRef],
    max_def_level: i16,
    total_rows: usize,
    total_nulls: usize,
    plain_len: usize,
) -> Vec<u8> {
    if max_def_level == 0 {
        return Vec::with_capacity(plain_len);
    }
    let mut def = DefLevelRle::new(16usize.saturating_add(plain_len));
    if total_nulls == 0 {
        def.push_run(1, total_rows);
    } else if total_nulls == total_rows {
        def.push_run(0, total_rows);
    } else {
        for &col in cols {
            let len = col.len();
            if len == 0 {
                continue;
            }
            let null_count = col.null_count();
            if null_count == 0 {
                def.push_run(1, len);
            } else if null_count == len {
                def.push_run(0, len);
            } else {
                let nulls = col.nulls().expect("null_count > 0");
                let mut pos = 0usize;
                for (run_start, run_end) in nulls.valid_slices() {
                    if run_start > pos {
                        def.push_run(0, run_start - pos);
                    }
                    def.push_run(1, run_end - run_start);
                    pos = run_end;
                }
                if pos < len {
                    def.push_run(0, len - pos);
                }
            }
        }
    }
    def.finish()
}

/// Directly encode a flat `Utf8` or `UInt64` column with dictionary encoding
/// disabled as a single DataPage v1 (`PLAIN`, optional `RLE` def levels, no
/// statistics). Returns `Ok(None)` when the column is empty, ineligible, or
/// exceeds [`DIRECT_PLAIN_MAX_BYTES`] so the caller falls back to
/// [`ArrowColumnWriter`].
#[cfg(test)]
fn encode_plain_direct(
    col: &ArrayRef,
    field: &Field,
    descr: &ColumnDescPtr,
    props: &WriterProperties,
) -> WriteResult<Option<EncodedChunk>> {
    let mut scratch = SnappyScratch::default();
    encode_plain_direct_with_scratch(col, field, descr, props, &mut scratch)
}

fn encode_plain_direct_with_scratch(
    col: &ArrayRef,
    field: &Field,
    descr: &ColumnDescPtr,
    props: &WriterProperties,
    scratch: &mut SnappyScratch,
) -> WriteResult<Option<EncodedChunk>> {
    encode_plain_direct_cols(&[col], field, descr, props, scratch)
}

/// Multi-batch version of [`encode_plain_direct`] for `encode_columns`,
/// encoding all batches of column `col_idx` into a single DataPage v1 without
/// per-row reserve checks or thread-local scratch buffers.
#[cfg(test)]
fn encode_plain_direct_batches(
    batches: &[RecordBatch],
    col_idx: usize,
    field: &Field,
    descr: &ColumnDescPtr,
    props: &WriterProperties,
) -> WriteResult<Option<EncodedChunk>> {
    let mut scratch = SnappyScratch::default();
    encode_plain_direct_batches_with_scratch(batches, col_idx, field, descr, props, &mut scratch)
}

fn encode_plain_direct_batches_with_scratch(
    batches: &[RecordBatch],
    col_idx: usize,
    field: &Field,
    descr: &ColumnDescPtr,
    props: &WriterProperties,
    scratch: &mut SnappyScratch,
) -> WriteResult<Option<EncodedChunk>> {
    if batches.is_empty() {
        return Ok(None);
    }
    if batches.len() == 1 {
        return encode_plain_direct_cols(
            &[batches[0].column(col_idx)],
            field,
            descr,
            props,
            scratch,
        );
    }
    let cols: Vec<&ArrayRef> = batches.iter().map(|b| b.column(col_idx)).collect();
    encode_plain_direct_cols(&cols, field, descr, props, scratch)
}

fn encode_plain_direct_cols(
    cols: &[&ArrayRef],
    field: &Field,
    descr: &ColumnDescPtr,
    props: &WriterProperties,
    scratch: &mut SnappyScratch,
) -> WriteResult<Option<EncodedChunk>> {
    let max_def_level = descr.max_def_level();
    let mut total_rows = 0usize;
    let mut total_nulls = 0usize;
    let mut non_empty_cols = 0usize;
    let mut single_non_empty: Option<&ArrayRef> = None;
    for &col in cols {
        let len = col.len();
        if len == 0 {
            continue;
        }
        let null_count = col.null_count();
        if max_def_level == 0 && null_count != 0 {
            return Ok(None);
        }
        let Some(next_rows) = total_rows.checked_add(len) else {
            return Ok(None);
        };
        total_rows = next_rows;
        total_nulls += null_count;
        non_empty_cols += 1;
        if non_empty_cols == 1 {
            single_non_empty = Some(col);
        }
    }
    if total_rows == 0 || u32::try_from(total_rows).is_err() {
        return Ok(None);
    }
    let compression = props.compression(descr.path());

    let (data_bytes, uncompressed_size) = match field.data_type() {
        DataType::Utf8 => {
            let mut data_bytes_len = 0usize;
            for &col in cols {
                let len = col.len();
                if len == 0 {
                    continue;
                }
                let null_count = col.null_count();
                if null_count == len {
                    continue;
                }
                let arr = col.as_string::<i32>();
                let offsets = arr.value_offsets();
                let batch_bytes = if null_count == 0 {
                    (offsets[len] as usize) - (offsets[0] as usize)
                } else {
                    let nulls = arr.nulls().expect("null_count > 0");
                    let mut sum = 0usize;
                    for (run_start, run_end) in nulls.valid_slices() {
                        sum += (offsets[run_end] as usize) - (offsets[run_start] as usize);
                    }
                    sum
                };
                let Some(next) = data_bytes_len.checked_add(batch_bytes) else {
                    return Ok(None);
                };
                data_bytes_len = next;
            }
            let non_null = total_rows - total_nulls;
            let Some(plain_len) = non_null
                .checked_mul(4)
                .and_then(|prefix| prefix.checked_add(data_bytes_len))
            else {
                return Ok(None);
            };
            if plain_len > DIRECT_PLAIN_MAX_BYTES {
                return Ok(None);
            }
            // Zero-copy fast path for a single non-empty non-null batch of 17-byte VINs:
            // bypasses allocating and copying into `page_buf` and runs an adjacent-row
            // spec-standard raw Snappy encoder directly from Arrow's byte buffer.
            if compression == Compression::SNAPPY
                && non_empty_cols == 1
                && total_nulls == 0
                && total_rows >= 2
            {
                let arr = single_non_empty
                    .expect("non_empty_cols == 1")
                    .as_string::<i32>();
                let offsets = arr.value_offsets();
                let base = offsets[0] as usize;
                let expected_end = base + total_rows * 17;
                if offsets[total_rows] as usize == expected_end {
                    let mut start = base;
                    let mut all_17 = true;
                    for &end_i32 in &offsets[1..=total_rows] {
                        let end = end_i32 as usize;
                        if end - start != 17 {
                            all_17 = false;
                            break;
                        }
                        start = end;
                    }
                    if all_17 {
                        let def_prefix = if max_def_level == 0 {
                            Vec::new()
                        } else {
                            let mut def = DefLevelRle::new(16);
                            def.push_run(1, total_rows);
                            def.finish()
                        };
                        if def_prefix.len() <= 60
                            && def_prefix.len().saturating_add(plain_len) <= DIRECT_PLAIN_MAX_BYTES
                        {
                            let vins_data = &arr.value_data()[base..expected_end];
                            let (bytes, uncomp) = compress_vins_17_snappy(
                                vins_data,
                                total_rows,
                                &def_prefix,
                                scratch,
                            );
                            return finish_plain_page(
                                bytes,
                                uncomp,
                                total_rows,
                                compression,
                                descr,
                                props,
                            )
                            .map(Some);
                        }
                    }
                }
            }
            let mut page_buf =
                finish_def_levels(cols, max_def_level, total_rows, total_nulls, plain_len);
            let def_prefix_len = page_buf.len();
            let Some(total_page_len) = def_prefix_len.checked_add(plain_len) else {
                return Ok(None);
            };
            if total_page_len > DIRECT_PLAIN_MAX_BYTES {
                return Ok(None);
            }
            page_buf.reserve(plain_len);
            // SAFETY:
            // - `page_buf.reserve(plain_len)` guarantees at least `plain_len` spare bytes
            //   after `def_prefix_len`.
            // - Total bytes written across all non-null values is exactly
            //   `non_null * 4 + data_bytes_len == plain_len`.
            // - Valid `StringArray` offsets satisfy `0 <= start <= end <= data.len()`.
            // - `page_buf` is uniquely owned and cannot alias Arrow input buffers.
            unsafe {
                let mut dst = page_buf.as_mut_ptr().add(def_prefix_len);
                for &col in cols {
                    let len = col.len();
                    if len == 0 {
                        continue;
                    }
                    let null_count = col.null_count();
                    if null_count == len {
                        continue;
                    }
                    let arr = col.as_string::<i32>();
                    let offsets = arr.value_offsets();
                    let data_ptr = arr.value_data().as_ptr();
                    if null_count == 0 {
                        let mut start = offsets[0] as usize;
                        for &end_i32 in &offsets[1..=len] {
                            let end = end_i32 as usize;
                            let n = end - start;
                            dst.cast::<u32>().write_unaligned((n as u32).to_le());
                            dst = dst.add(4);
                            if n != 0 {
                                std::ptr::copy_nonoverlapping(data_ptr.add(start), dst, n);
                                dst = dst.add(n);
                            }
                            start = end;
                        }
                    } else {
                        let nulls = arr.nulls().expect("null_count > 0");
                        for (run_start, run_end) in nulls.valid_slices() {
                            let mut start = offsets[run_start] as usize;
                            for &end_i32 in &offsets[run_start + 1..=run_end] {
                                let end = end_i32 as usize;
                                let n = end - start;
                                dst.cast::<u32>().write_unaligned((n as u32).to_le());
                                dst = dst.add(4);
                                if n != 0 {
                                    std::ptr::copy_nonoverlapping(data_ptr.add(start), dst, n);
                                    dst = dst.add(n);
                                }
                                start = end;
                            }
                        }
                    }
                }
                debug_assert_eq!(dst, page_buf.as_mut_ptr().add(total_page_len));
                page_buf.set_len(total_page_len);
            }
            compress_page_buf(page_buf, compression, scratch)?
        }
        DataType::UInt64 => {
            let non_null = total_rows - total_nulls;
            let Some(plain_len) = non_null.checked_mul(std::mem::size_of::<u64>()) else {
                return Ok(None);
            };
            if plain_len > DIRECT_PLAIN_MAX_BYTES {
                return Ok(None);
            }
            // Fast path: single non-empty non-nullable little-endian batch
            // compresses straight from the Arrow buffer with zero intermediate copy.
            #[cfg(target_endian = "little")]
            if non_empty_cols == 1 && max_def_level == 0 && total_nulls == 0 {
                let arr = single_non_empty
                    .expect("non_empty_cols == 1")
                    .as_primitive::<arrow_array::types::UInt64Type>();
                let raw = &arr.values().inner().as_slice()[..plain_len];
                if compression == Compression::SNAPPY && total_rows >= 2 {
                    compress_u64_snappy(raw, total_rows, scratch)
                } else {
                    compress_page_slice(raw, compression, scratch)?
                }
            } else {
                let mut page_buf =
                    finish_def_levels(cols, max_def_level, total_rows, total_nulls, plain_len);
                if page_buf.len().saturating_add(plain_len) > DIRECT_PLAIN_MAX_BYTES {
                    return Ok(None);
                }
                if total_nulls < total_rows {
                    for &col in cols {
                        let len = col.len();
                        if len == 0 {
                            continue;
                        }
                        let null_count = col.null_count();
                        if null_count == len {
                            continue;
                        }
                        let arr = col.as_primitive::<arrow_array::types::UInt64Type>();
                        let raw =
                            &arr.values().inner().as_slice()[..len * std::mem::size_of::<u64>()];
                        if null_count == 0 {
                            page_buf.extend_from_slice(raw);
                        } else {
                            let nulls = arr.nulls().expect("null_count > 0");
                            for (run_start, run_end) in nulls.valid_slices() {
                                page_buf.extend_from_slice(&raw[run_start * 8..run_end * 8]);
                            }
                        }
                    }
                }
                compress_page_buf(page_buf, compression, scratch)?
            }
            #[cfg(not(target_endian = "little"))]
            {
                let mut page_buf =
                    finish_def_levels(cols, max_def_level, total_rows, total_nulls, plain_len);
                if page_buf.len().saturating_add(plain_len) > DIRECT_PLAIN_MAX_BYTES {
                    return Ok(None);
                }
                if total_nulls < total_rows {
                    for &col in cols {
                        let len = col.len();
                        if len == 0 {
                            continue;
                        }
                        let null_count = col.null_count();
                        if null_count == len {
                            continue;
                        }
                        let arr = col.as_primitive::<arrow_array::types::UInt64Type>();
                        let values = arr.values();
                        if null_count == 0 {
                            for &v in values.iter() {
                                page_buf.extend_from_slice(&v.to_le_bytes());
                            }
                        } else {
                            let nulls = arr.nulls().expect("null_count > 0");
                            for (run_start, run_end) in nulls.valid_slices() {
                                for &v in &values[run_start..run_end] {
                                    page_buf.extend_from_slice(&v.to_le_bytes());
                                }
                            }
                        }
                    }
                }
                compress_page_buf(page_buf, compression, scratch)?
            }
        }
        _ => return Ok(None),
    };

    finish_plain_page(
        data_bytes,
        uncompressed_size,
        total_rows,
        compression,
        descr,
        props,
    )
    .map(Some)
}

/// Fast byte-slice equality using unaligned word loads for short strings
/// (`n <= 32`) to avoid calling `_platform_memcmp` on dictionary lookups.
#[inline(always)]
fn fast_bytes_eq(a: &[u8], b: &[u8]) -> bool {
    let n = a.len();
    if n != b.len() {
        return false;
    }
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    // SAFETY: `a` and `b` are valid slices of length `n`, and every branch
    // reads strictly within `[0, n)`.
    unsafe {
        if n <= 8 {
            if n >= 4 {
                pa.cast::<u32>().read_unaligned() == pb.cast::<u32>().read_unaligned()
                    && pa.add(n - 4).cast::<u32>().read_unaligned()
                        == pb.add(n - 4).cast::<u32>().read_unaligned()
            } else if n >= 2 {
                pa.cast::<u16>().read_unaligned() == pb.cast::<u16>().read_unaligned()
                    && *pa.add(n - 1) == *pb.add(n - 1)
            } else {
                n == 0 || *pa == *pb
            }
        } else if n <= 16 {
            pa.cast::<u64>().read_unaligned() == pb.cast::<u64>().read_unaligned()
                && pa.add(n - 8).cast::<u64>().read_unaligned()
                    == pb.add(n - 8).cast::<u64>().read_unaligned()
        } else if n <= 32 {
            pa.cast::<u64>().read_unaligned() == pb.cast::<u64>().read_unaligned()
                && pa.add(8).cast::<u64>().read_unaligned()
                    == pb.add(8).cast::<u64>().read_unaligned()
                && pa.add(n - 16).cast::<u64>().read_unaligned()
                    == pb.add(n - 16).cast::<u64>().read_unaligned()
                && pa.add(n - 8).cast::<u64>().read_unaligned()
                    == pb.add(n - 8).cast::<u64>().read_unaligned()
        } else if n <= 64 {
            pa.cast::<u128>().read_unaligned() == pb.cast::<u128>().read_unaligned()
                && pa.add(16).cast::<u128>().read_unaligned()
                    == pb.add(16).cast::<u128>().read_unaligned()
                && pa.add(n - 32).cast::<u128>().read_unaligned()
                    == pb.add(n - 32).cast::<u128>().read_unaligned()
                && pa.add(n - 16).cast::<u128>().read_unaligned()
                    == pb.add(n - 16).cast::<u128>().read_unaligned()
        } else {
            a == b
        }
    }
}

#[inline(always)]
fn pack_dict_slot(hash: u64, entry_idx: u16) -> u32 {
    debug_assert!((entry_idx as usize) < DIRECT_DICT_MAX_ENTRIES);
    ((hash as u32) & 0xFFFF_0000) | (u32::from(entry_idx) + 1)
}

/// Cold backing storage for [`DirectUtf8Dict`], boxed so MRU hits keep
/// `VehicleCol` within a single 128-byte cache line.
struct Utf8DictCold {
    dict_buf: Vec<u8>,
    /// `(data_start_in_dict_buf, len)` for each unique entry.
    entries: Vec<(u32, u32)>,
    /// Open-addressed table storing `((hash as u32) & 0xFFFF_0000) | (entry_idx + 1)`
    /// (`0` = empty; valid since `DIRECT_DICT_MAX_ENTRIES == 4096`). Allocated
    /// lazily when the 2nd distinct value is inserted.
    slots: Vec<u32>,
    /// Direct-mapped pointer cache `(src_ptr, (len << 16) | (entry_idx + 1))`
    /// for immutable strings (Db arena / `'static` defaults), skipping byte
    /// hashing and comparison on repeats. Allocated lazily with `slots`.
    ptr_cache: Option<Box<[(usize, u32); 256]>>,
    non_null_hint: u32,
    max_dict_bytes: u32,
}

/// Compact PLAIN-layout dictionary + open-addressed FxHash table with a 1-entry
/// MRU fast path and lazy table/index allocation so constant columns do zero
/// hashing and zero index-buffer writes.
struct DirectUtf8Dict {
    cold: Box<Utf8DictCold>,
    /// Row indices for non-null values. Allocated lazily when the 2nd distinct
    /// value is inserted; for 0 or 1 distinct values, `total_non_null` suffices.
    indices: Vec<u16>,
    last_src_ptr: usize,
    last_start: u32,
    last_len: u32,
    total_non_null: u32,
    last_idx: u16,
}

impl DirectUtf8Dict {
    fn new(non_null_hint: usize, max_dict_bytes: usize) -> Self {
        Self {
            cold: Box::new(Utf8DictCold {
                dict_buf: Vec::new(),
                entries: Vec::new(),
                slots: Vec::new(),
                ptr_cache: None,
                non_null_hint: non_null_hint.min(u32::MAX as usize) as u32,
                max_dict_bytes: max_dict_bytes.min(u32::MAX as usize) as u32,
            }),
            indices: Vec::new(),
            last_src_ptr: 0,
            last_start: 0,
            last_len: 0,
            total_non_null: 0,
            last_idx: 0,
        }
    }

    #[inline(always)]
    fn entry_bytes(&self, idx: usize) -> &[u8] {
        let (start, len) = self.cold.entries[idx];
        let s = start as usize;
        &self.cold.dict_buf[s..s + len as usize]
    }

    #[inline(always)]
    fn push(&mut self, val: &[u8]) -> bool {
        self.push_inner(val, false)
    }

    /// Push with an optional guarantee that `val.as_ptr()` refers to immutable
    /// memory (Db string arena or `'static` default) whose contents cannot
    /// change or be freed for the lifetime of this dictionary.
    #[inline(always)]
    fn push_inner(&mut self, val: &[u8], immutable: bool) -> bool {
        let src_ptr = val.as_ptr() as usize;
        if self.total_non_null == 0 {
            let Some(idx) = self.append_entry(val) else {
                return false;
            };
            self.last_idx = idx;
            self.last_src_ptr = if immutable { src_ptr } else { 0 };
            self.total_non_null = 1;
            return true;
        }
        // 1-entry MRU check: pointer match first for immutable strings (0 byte loads,
        // never dereferences `self.cold`).
        let vlen = val.len();
        if immutable && src_ptr == self.last_src_ptr && vlen == self.last_len as usize {
            if !self.indices.is_empty() {
                self.indices.push(self.last_idx);
            }
            self.total_non_null += 1;
            return true;
        }
        // Direct-mapped pointer cache for immutable strings (Db arena / `'static`)
        // before loading cold `dict_buf` bytes on low-locality rows.
        if immutable && vlen <= u16::MAX as usize {
            if let Some(cache) = self.cold.ptr_cache.as_deref() {
                let slot = ((src_ptr >> 2).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) & 255;
                let (cp, packed) = cache[slot];
                if cp == src_ptr && (packed >> 16) as usize == vlen && packed != 0 {
                    let idx = ((packed & 0xFFFF) - 1) as u16;
                    let (start, len) = self.cold.entries[idx as usize];
                    self.last_idx = idx;
                    self.last_start = start;
                    self.last_len = len;
                    self.last_src_ptr = src_ptr;
                    self.indices.push(idx);
                    self.total_non_null += 1;
                    return true;
                }
            }
        }
        let ls = self.last_start as usize;
        let ll = self.last_len as usize;
        if fast_bytes_eq(val, &self.cold.dict_buf[ls..ls + ll]) {
            if immutable {
                self.last_src_ptr = src_ptr;
            }
            if !self.indices.is_empty() {
                self.indices.push(self.last_idx);
            }
            self.total_non_null += 1;
            return true;
        }
        self.push_miss(val, immutable)
    }

    fn push_miss(&mut self, val: &[u8], immutable: bool) -> bool {
        if self.cold.slots.is_empty() {
            self.init_table();
        }
        let hash = fx_hash_bytes(val);
        let tag = (hash as u32) & 0xFFFF_0000;
        let mask = self.cold.slots.len() - 1;
        let mut slot = (hash as usize) & mask;
        let (idx, start, len) = loop {
            let entry = self.cold.slots[slot];
            if entry == 0 {
                let Some(new_idx) = self.append_entry(val) else {
                    return false;
                };
                self.cold.slots[slot] = tag | (u32::from(new_idx) + 1);
                if self.cold.entries.len() * 4 > self.cold.slots.len() * 3 {
                    self.grow_table();
                }
                break (new_idx, self.last_start, self.last_len);
            }
            if (entry & 0xFFFF_0000) == tag {
                let cand = ((entry & 0xFFFF) - 1) as usize;
                debug_assert!(cand < self.cold.entries.len());
                // SAFETY: non-zero slots store `entry_idx + 1` pushed to `entries`.
                let (s, l) = unsafe { *self.cold.entries.get_unchecked(cand) };
                if fast_bytes_eq(
                    &self.cold.dict_buf[s as usize..s as usize + l as usize],
                    val,
                ) {
                    break (cand as u16, s, l);
                }
            }
            slot = (slot + 1) & mask;
        };
        self.last_idx = idx;
        self.last_start = start;
        self.last_len = len;
        if immutable && len <= u32::from(u16::MAX) {
            let src_ptr = val.as_ptr() as usize;
            self.last_src_ptr = src_ptr;
            let cache = self
                .cold
                .ptr_cache
                .get_or_insert_with(|| Box::new([(0, 0); 256]));
            let pslot = ((src_ptr >> 2).wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 56) & 255;
            cache[pslot] = (src_ptr, (len << 16) | (u32::from(idx) + 1));
        } else {
            self.last_src_ptr = 0;
        }
        if self.indices.is_empty() {
            self.init_indices();
        }
        self.indices.push(idx);
        self.total_non_null += 1;
        true
    }

    #[cold]
    fn init_table(&mut self) {
        self.cold.slots.resize(64, 0);
        if self.cold.entries.capacity() < 16 {
            self.cold.entries.reserve(16 - self.cold.entries.len());
        }
        let h = fx_hash_bytes(self.entry_bytes(0));
        self.cold.slots[(h as usize) & 63] = pack_dict_slot(h, 0);
    }

    #[cold]
    fn init_indices(&mut self) {
        let cap = (self.cold.non_null_hint as usize).max(self.total_non_null as usize + 1);
        self.indices = Vec::with_capacity(cap);
        self.indices.resize(self.total_non_null as usize, 0);
    }

    fn append_entry(&mut self, val: &[u8]) -> Option<u16> {
        if self.cold.entries.len() >= DIRECT_DICT_MAX_ENTRIES || val.len() > u32::MAX as usize {
            return None;
        }
        let new_len = self
            .cold
            .dict_buf
            .len()
            .saturating_add(4)
            .saturating_add(val.len());
        if new_len > self.cold.max_dict_bytes as usize {
            return None;
        }
        let idx = self.cold.entries.len() as u16;
        let len_u32 = val.len() as u32;
        let need = 4 + val.len();
        if self.cold.dict_buf.capacity() == 0 && self.cold.non_null_hint >= 1024 {
            self.cold.dict_buf.reserve(need.max(1024));
        } else {
            self.cold.dict_buf.reserve(need);
        }
        let start = self.cold.dict_buf.len() + 4;
        self.cold.dict_buf.extend_from_slice(&len_u32.to_le_bytes());
        self.cold.dict_buf.extend_from_slice(val);
        self.cold.entries.push((start as u32, len_u32));
        self.last_start = start as u32;
        self.last_len = len_u32;
        Some(idx)
    }

    fn grow_table(&mut self) {
        let new_cap = self.cold.slots.len() * 2;
        self.rehash_to(new_cap);
    }

    fn reserve_table(&mut self, expected_entries: usize) {
        let capped = expected_entries.min(DIRECT_DICT_MAX_ENTRIES);
        let target = ((capped * 4) / 3 + 1).next_power_of_two().max(32);
        if self.cold.slots.len() >= target {
            return;
        }
        self.rehash_to(target);
    }

    fn rehash_to(&mut self, new_cap: usize) {
        let mask = new_cap - 1;
        let mut new_slots = vec![0u32; new_cap];
        for i in 0..self.cold.entries.len() {
            let h = fx_hash_bytes(self.entry_bytes(i));
            let mut slot = (h as usize) & mask;
            while new_slots[slot] != 0 {
                slot = (slot + 1) & mask;
            }
            new_slots[slot] = pack_dict_slot(h, i as u16);
        }
        self.cold.slots = new_slots;
    }

    /// Look up or insert `val` without modifying `indices` or `total_non_null`.
    /// Used when merging small per-batch dictionaries in `encode_direct_columns`.
    #[inline]
    fn intern_idx(&mut self, val: &[u8]) -> Option<u16> {
        if self.cold.entries.is_empty() {
            let idx = self.append_entry(val)?;
            self.last_idx = idx;
            return Some(idx);
        }
        let ls = self.last_start as usize;
        let ll = self.last_len as usize;
        if fast_bytes_eq(val, &self.cold.dict_buf[ls..ls + ll]) {
            return Some(self.last_idx);
        }
        if self.cold.slots.is_empty() {
            self.init_table();
        }
        let hash = fx_hash_bytes(val);
        let tag = (hash as u32) & 0xFFFF_0000;
        let mask = self.cold.slots.len() - 1;
        let mut slot = (hash as usize) & mask;
        let idx = loop {
            let entry = self.cold.slots[slot];
            if entry == 0 {
                let new_idx = self.append_entry(val)?;
                self.cold.slots[slot] = tag | (u32::from(new_idx) + 1);
                if self.cold.entries.len() * 4 > self.cold.slots.len() * 3 {
                    self.grow_table();
                }
                break new_idx;
            }
            if (entry & 0xFFFF_0000) == tag {
                let cand = ((entry & 0xFFFF) - 1) as usize;
                if fast_bytes_eq(self.entry_bytes(cand), val) {
                    break cand as u16;
                }
            }
            slot = (slot + 1) & mask;
        };
        let (start, len) = self.cold.entries[idx as usize];
        self.last_idx = idx;
        self.last_start = start;
        self.last_len = len;
        Some(idx)
    }

    /// Materialize this dictionary into Parquet PLAIN bytes (`[len_u32_le, bytes...]`)
    /// when a column exceeds dictionary limits and must fall back.
    #[cold]
    fn to_plain_bytes(&self) -> Vec<u8> {
        let total = self.total_non_null as usize;
        let mut buf = Vec::with_capacity(total.saturating_mul(16));
        if self.indices.is_empty() {
            if let Some(&(start, len)) = self.cold.entries.first() {
                let s = start as usize;
                let e = s + len as usize;
                let b = &self.cold.dict_buf[s..e];
                for _ in 0..total {
                    buf.extend_from_slice(&len.to_le_bytes());
                    buf.extend_from_slice(b);
                }
            }
        } else {
            for &idx in &self.indices {
                let (start, len) = self.cold.entries[idx as usize];
                let s = start as usize;
                let e = s + len as usize;
                buf.extend_from_slice(&len.to_le_bytes());
                buf.extend_from_slice(&self.cold.dict_buf[s..e]);
            }
        }
        buf
    }
}

/// Directly encode a flat nullable `Utf8` dictionary-enabled column as a single
/// dictionary page (`PLAIN`) plus a single DataPage v1 (`RLE_DICTIONARY`, `RLE`
/// def levels, no statistics). Returns `Ok(None)` when the column is empty,
/// ineligible, or exceeds the dictionary entry/byte caps so the caller falls
/// back to [`ArrowColumnWriter`].
#[cfg(test)]
fn encode_utf8_dict_direct(
    batches: &[RecordBatch],
    col_idx: usize,
    descr: &ColumnDescPtr,
    props: &WriterProperties,
) -> WriteResult<Option<EncodedChunk>> {
    let mut scratch = SnappyScratch::default();
    encode_utf8_dict_direct_with_scratch(batches, col_idx, descr, props, &mut scratch)
}

fn encode_utf8_dict_direct_with_scratch(
    batches: &[RecordBatch],
    col_idx: usize,
    descr: &ColumnDescPtr,
    props: &WriterProperties,
    scratch: &mut SnappyScratch,
) -> WriteResult<Option<EncodedChunk>> {
    if batches.is_empty() {
        return Ok(None);
    }
    let mut total_rows = 0usize;
    let mut non_null_total = 0usize;
    for batch in batches {
        let col = batch.column(col_idx);
        total_rows = total_rows.saturating_add(col.len());
        non_null_total = non_null_total.saturating_add(col.len().saturating_sub(col.null_count()));
    }
    if total_rows == 0 || u32::try_from(total_rows).is_err() {
        return Ok(None);
    }

    let max_dict_bytes = props
        .dictionary_page_size_limit()
        .min(DIRECT_DICT_MAX_BYTES);
    let mut dict = DirectUtf8Dict::new(non_null_total, max_dict_bytes);
    let mut def_encoder = DefLevelRle::new(64);

    for batch in batches {
        let arr = batch.column(col_idx).as_string::<i32>();
        let len = arr.len();
        if len == 0 {
            continue;
        }
        let null_count = arr.null_count();
        if null_count == len {
            def_encoder.push_run(0, len);
            continue;
        }
        let offsets = arr.value_offsets();
        let data = arr.value_data();
        if null_count == 0 {
            def_encoder.push_run(1, len);
            for i in 0..len {
                let start = offsets[i] as usize;
                let end = offsets[i + 1] as usize;
                if !dict.push(&data[start..end]) {
                    return Ok(None);
                }
            }
        } else {
            let nulls = arr.nulls().expect("null_count > 0");
            let mut pos = 0usize;
            for (run_start, run_end) in nulls.valid_slices() {
                if run_start > pos {
                    def_encoder.push_run(0, run_start - pos);
                }
                def_encoder.push_run(1, run_end - run_start);
                for i in run_start..run_end {
                    let start = offsets[i] as usize;
                    let end = offsets[i + 1] as usize;
                    if !dict.push(&data[start..end]) {
                        return Ok(None);
                    }
                }
                pos = run_end;
            }
            if pos < len {
                def_encoder.push_run(0, len - pos);
            }
        }
    }

    let num_dict_entries = dict.cold.entries.len();
    finish_dict_page(
        dict.cold.dict_buf,
        num_dict_entries,
        def_encoder,
        dict.total_non_null as usize,
        &dict.indices,
        total_rows,
        descr,
        props,
        scratch,
    )
    .map(Some)
}

fn can_encode_prim_dict_direct(
    field: &Field,
    descr: &ColumnDescPtr,
    props: &WriterProperties,
) -> bool {
    let type_ok = match field.data_type() {
        DataType::Int32 => {
            descr.physical_type() == ParquetType::INT32
                && (descr.logical_type_ref().is_none()
                    || matches!(
                        descr.logical_type_ref(),
                        Some(LogicalType::Integer(int)) if int.bit_width == 32 && int.is_signed
                    ))
                && matches!(
                    descr.converted_type(),
                    ConvertedType::NONE | ConvertedType::INT_32
                )
        }
        DataType::Int64 => {
            descr.physical_type() == ParquetType::INT64
                && (descr.logical_type_ref().is_none()
                    || matches!(
                        descr.logical_type_ref(),
                        Some(LogicalType::Integer(int)) if int.bit_width == 64 && int.is_signed
                    ))
                && matches!(
                    descr.converted_type(),
                    ConvertedType::NONE | ConvertedType::INT_64
                )
        }
        DataType::Float64 => {
            descr.physical_type() == ParquetType::DOUBLE
                && descr.logical_type_ref().is_none()
                && descr.converted_type() == ConvertedType::NONE
        }
        _ => false,
    };
    type_ok
        && field.is_nullable()
        && descr.max_rep_level() == 0
        && descr.max_def_level() == 1
        && props.writer_version() == WriterVersion::PARQUET_1_0
        && props.dictionary_enabled(descr.path())
        && props.dictionary_page_encoding() == Encoding::PLAIN
        && props.dictionary_data_page_encoding() == Encoding::RLE_DICTIONARY
        && props.statistics_enabled(descr.path()) == EnabledStatistics::None
        && props.bloom_filter_properties(descr.path()).is_none()
        && matches!(
            props.compression(descr.path()),
            Compression::SNAPPY | Compression::UNCOMPRESSED
        )
}

#[inline(always)]
fn fib_hash_u64(key: u64) -> u64 {
    // Fold high bits down before the single Fibonacci multiply so Float64
    // values (whose entropy lives in sign/exponent/top mantissa) distribute
    // across both slot index and 16-bit tag bits alongside Int32/Int64.
    let h = (key ^ (key >> 32)).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    h ^ (h >> 32)
}

/// Compact raw-bit dictionary + open-addressed Fibonacci hash table with a
/// 1-entry MRU fast path and lazy table/index allocation for fixed-width
/// primitives (`W = 4` for `Int32`, `W = 8` for `Int64`/`Float64`).
struct DirectPrimDict<const W: usize> {
    vals: Vec<u64>,
    /// Open-addressed table storing `((hash as u32) & 0xFFFF_0000) | (entry_idx + 1)`
    /// (`0` = empty; valid since `DIRECT_DICT_MAX_ENTRIES == 4096`). Allocated
    /// lazily when the 2nd distinct value is inserted.
    slots: Option<Box<[u32]>>,
    /// Row indices for non-null values. Allocated lazily when the 2nd distinct
    /// value is inserted; for 0 or 1 distinct values, `total_non_null` suffices.
    indices: Vec<u16>,
    last_key: u64,
    total_non_null: u32,
    non_null_hint: u32,
    last_idx: u16,
    max_entries: u16,
}

impl<const W: usize> DirectPrimDict<W> {
    fn new(non_null_hint: usize, max_dict_bytes: usize) -> Self {
        Self {
            vals: Vec::new(),
            slots: None,
            indices: Vec::new(),
            last_key: 0,
            total_non_null: 0,
            non_null_hint: non_null_hint.min(u32::MAX as usize) as u32,
            last_idx: 0,
            max_entries: DIRECT_DICT_MAX_ENTRIES.min(max_dict_bytes / W) as u16,
        }
    }

    #[inline(always)]
    fn push(&mut self, key: u64) -> bool {
        if self.vals.is_empty() {
            if self.max_entries == 0 {
                return false;
            }
            self.vals.push(key);
            self.last_key = key;
            self.last_idx = 0;
            self.total_non_null += 1;
            return true;
        }
        // 1-entry MRU check: 100% hit rate with 0 hashes on constant columns.
        if key == self.last_key {
            if !self.indices.is_empty() {
                self.indices.push(self.last_idx);
            }
            self.total_non_null += 1;
            return true;
        }
        self.push_miss(key)
    }

    fn push_miss(&mut self, key: u64) -> bool {
        if self.slots.is_none() {
            self.init_table();
        }
        let hash = fib_hash_u64(key);
        let tag = (hash as u32) & 0xFFFF_0000;
        let idx = {
            let slots = self.slots.as_mut().expect("initialized above");
            let mask = slots.len() - 1;
            let mut cur = (hash as usize) & mask;
            loop {
                let entry = slots[cur];
                if entry == 0 {
                    if self.vals.len() >= self.max_entries as usize {
                        return false;
                    }
                    let new_idx = self.vals.len() as u16;
                    self.vals.push(key);
                    slots[cur] = pack_dict_slot(hash, new_idx);
                    if self.vals.len() * 4 > slots.len() * 3 {
                        self.grow_table();
                    }
                    break new_idx;
                }
                if (entry & 0xFFFF_0000) == tag {
                    let cand = ((entry & 0xFFFF) - 1) as usize;
                    debug_assert!(cand < self.vals.len());
                    // SAFETY: non-zero slots store `entry_idx + 1` pushed to `vals`.
                    if unsafe { *self.vals.get_unchecked(cand) } == key {
                        break cand as u16;
                    }
                }
                cur = (cur + 1) & mask;
            }
        };
        self.last_key = key;
        self.last_idx = idx;
        if self.indices.is_empty() {
            self.init_indices();
        }
        self.indices.push(idx);
        self.total_non_null += 1;
        true
    }

    #[cold]
    fn init_table(&mut self) {
        let mut slots = vec![0u32; 64].into_boxed_slice();
        let h = fib_hash_u64(self.vals[0]);
        slots[(h as usize) & 63] = pack_dict_slot(h, 0);
        self.slots = Some(slots);
    }

    #[cold]
    fn init_indices(&mut self) {
        let cap = (self.non_null_hint as usize).max(self.total_non_null as usize + 1);
        self.indices = Vec::with_capacity(cap);
        self.indices.resize(self.total_non_null as usize, 0);
    }

    fn grow_table(&mut self) {
        let new_cap = self.slots.as_ref().map_or(16, |s| s.len() * 2);
        let mask = new_cap - 1;
        let mut new_slots = vec![0u32; new_cap].into_boxed_slice();
        for (i, &val) in self.vals.iter().enumerate() {
            let h = fib_hash_u64(val);
            let mut slot = (h as usize) & mask;
            while new_slots[slot] != 0 {
                slot = (slot + 1) & mask;
            }
            new_slots[slot] = pack_dict_slot(h, i as u16);
        }
        self.slots = Some(new_slots);
    }

    fn into_dict_bytes(self) -> Vec<u8> {
        let mut dict_buf = Vec::with_capacity(self.vals.len() * W);
        for v in self.vals {
            dict_buf.extend_from_slice(&v.to_le_bytes()[..W]);
        }
        dict_buf
    }

    #[inline]
    fn intern_idx(&mut self, key: u64) -> Option<u16> {
        if self.vals.is_empty() {
            if self.max_entries == 0 {
                return None;
            }
            self.vals.push(key);
            self.last_key = key;
            self.last_idx = 0;
            return Some(0);
        }
        if key == self.last_key {
            return Some(self.last_idx);
        }
        if self.slots.is_none() {
            self.init_table();
        }
        let hash = fib_hash_u64(key);
        let tag = (hash as u32) & 0xFFFF_0000;
        let idx = {
            let slots = self.slots.as_mut().expect("initialized above");
            let mask = slots.len() - 1;
            let mut slot = (hash as usize) & mask;
            loop {
                let entry = slots[slot];
                if entry == 0 {
                    if self.vals.len() >= self.max_entries as usize {
                        return None;
                    }
                    let new_idx = self.vals.len() as u16;
                    self.vals.push(key);
                    slots[slot] = pack_dict_slot(hash, new_idx);
                    if self.vals.len() * 4 > slots.len() * 3 {
                        self.grow_table();
                    }
                    break new_idx;
                }
                if (entry & 0xFFFF_0000) == tag {
                    let cand = ((entry & 0xFFFF) - 1) as usize;
                    debug_assert!(cand < self.vals.len());
                    // SAFETY: non-zero slots store `entry_idx + 1` pushed to `vals`.
                    if unsafe { *self.vals.get_unchecked(cand) } == key {
                        break cand as u16;
                    }
                }
                slot = (slot + 1) & mask;
            }
        };
        self.last_key = key;
        self.last_idx = idx;
        Some(idx)
    }

    #[cold]
    fn to_raw_vals(&self) -> Vec<u64> {
        let total = self.total_non_null as usize;
        if self.indices.is_empty() {
            if let Some(&v) = self.vals.first() {
                vec![v; total]
            } else {
                Vec::new()
            }
        } else {
            self.indices
                .iter()
                .map(|&idx| self.vals[idx as usize])
                .collect()
        }
    }
}

fn fill_prim_dict<T, const W: usize, F>(
    batches: &[RecordBatch],
    col_idx: usize,
    dict: &mut DirectPrimDict<W>,
    def_encoder: &mut DefLevelRle,
    key_of: F,
) -> bool
where
    T: arrow_array::types::ArrowPrimitiveType,
    T::Native: Copy,
    F: Fn(T::Native) -> u64,
{
    for batch in batches {
        let arr = batch.column(col_idx).as_primitive::<T>();
        let len = arr.len();
        if len == 0 {
            continue;
        }
        let null_count = arr.null_count();
        if null_count == len {
            def_encoder.push_run(0, len);
            continue;
        }
        let values = arr.values();
        if null_count == 0 {
            def_encoder.push_run(1, len);
            for &v in values.iter() {
                if !dict.push(key_of(v)) {
                    return false;
                }
            }
        } else {
            let nulls = arr.nulls().expect("null_count > 0");
            let mut pos = 0usize;
            for (run_start, run_end) in nulls.valid_slices() {
                if run_start > pos {
                    def_encoder.push_run(0, run_start - pos);
                }
                def_encoder.push_run(1, run_end - run_start);
                for &v in &values[run_start..run_end] {
                    if !dict.push(key_of(v)) {
                        return false;
                    }
                }
                pos = run_end;
            }
            if pos < len {
                def_encoder.push_run(0, len - pos);
            }
        }
    }
    true
}

/// Directly encode a flat nullable `Int32`, `Int64`, or `Float64`
/// dictionary-enabled column as a single dictionary page (`PLAIN`) plus a
/// single DataPage v1 (`RLE_DICTIONARY`, `RLE` def levels, no statistics).
/// Returns `Ok(None)` when the column is empty, ineligible, or exceeds the
/// dictionary entry/byte caps so the caller falls back to [`ArrowColumnWriter`].
#[cfg(test)]
fn encode_prim_dict_direct(
    batches: &[RecordBatch],
    col_idx: usize,
    field: &Field,
    descr: &ColumnDescPtr,
    props: &WriterProperties,
) -> WriteResult<Option<EncodedChunk>> {
    let mut scratch = SnappyScratch::default();
    encode_prim_dict_direct_with_scratch(batches, col_idx, field, descr, props, &mut scratch)
}

fn encode_prim_dict_direct_with_scratch(
    batches: &[RecordBatch],
    col_idx: usize,
    field: &Field,
    descr: &ColumnDescPtr,
    props: &WriterProperties,
    scratch: &mut SnappyScratch,
) -> WriteResult<Option<EncodedChunk>> {
    if batches.is_empty() {
        return Ok(None);
    }
    let mut total_rows = 0usize;
    let mut non_null_total = 0usize;
    for batch in batches {
        let col = batch.column(col_idx);
        total_rows = total_rows.saturating_add(col.len());
        non_null_total = non_null_total.saturating_add(col.len().saturating_sub(col.null_count()));
    }
    if total_rows == 0 || u32::try_from(total_rows).is_err() {
        return Ok(None);
    }

    let max_dict_bytes = props
        .dictionary_page_size_limit()
        .min(DIRECT_DICT_MAX_BYTES);
    let mut def_encoder = DefLevelRle::new(64);
    let (dict_buf, num_dict_entries, total_non_null, indices) = match field.data_type() {
        DataType::Int32 => {
            let mut dict = DirectPrimDict::<4>::new(non_null_total, max_dict_bytes);
            if !fill_prim_dict::<Int32Type, 4, _>(
                batches,
                col_idx,
                &mut dict,
                &mut def_encoder,
                |v| v as u32 as u64,
            ) {
                return Ok(None);
            }
            let n = dict.vals.len();
            let total_non_null = dict.total_non_null as usize;
            let indices = std::mem::take(&mut dict.indices);
            (dict.into_dict_bytes(), n, total_non_null, indices)
        }
        DataType::Int64 => {
            let mut dict = DirectPrimDict::<8>::new(non_null_total, max_dict_bytes);
            if !fill_prim_dict::<arrow_array::types::Int64Type, 8, _>(
                batches,
                col_idx,
                &mut dict,
                &mut def_encoder,
                |v| v as u64,
            ) {
                return Ok(None);
            }
            let n = dict.vals.len();
            let total_non_null = dict.total_non_null as usize;
            let indices = std::mem::take(&mut dict.indices);
            (dict.into_dict_bytes(), n, total_non_null, indices)
        }
        DataType::Float64 => {
            let mut dict = DirectPrimDict::<8>::new(non_null_total, max_dict_bytes);
            if !fill_prim_dict::<arrow_array::types::Float64Type, 8, _>(
                batches,
                col_idx,
                &mut dict,
                &mut def_encoder,
                f64::to_bits,
            ) {
                return Ok(None);
            }
            let n = dict.vals.len();
            let total_non_null = dict.total_non_null as usize;
            let indices = std::mem::take(&mut dict.indices);
            (dict.into_dict_bytes(), n, total_non_null, indices)
        }
        _ => return Ok(None),
    };

    finish_dict_page(
        dict_buf,
        num_dict_entries,
        def_encoder,
        total_non_null,
        &indices,
        total_rows,
        descr,
        props,
        scratch,
    )
    .map(Some)
}

/// Encode column `i` of every batch with `writers[i]` on `encoders`, using
/// cost-weighted LPT ordering and per-column dynamic scheduling, and return
/// the finished chunks in schema order. Every column is flat, one parquet leaf
/// each.
fn encode_columns(
    writers: Vec<ArrowColumnWriter>,
    batches: &[RecordBatch],
    parquet_schema: &SchemaDescriptor,
    props: &WriterProperties,
    encoders: &rayon::ThreadPool,
) -> Result<Vec<EncodedChunk>, ParquetError> {
    use rayon::prelude::*;
    let schema = batches[0].schema();
    let num_cols = writers.len();
    assert_eq!(num_cols, schema.fields().len(), "one leaf per column");
    assert_eq!(
        num_cols,
        parquet_schema.num_columns(),
        "one leaf per column"
    );
    let mut active: Vec<(usize, usize, ArrowColumnWriter)> = Vec::with_capacity(num_cols);
    let mut nulls: Vec<(usize, ArrowColumnWriter)> = Vec::new();
    for (i, writer) in writers.into_iter().enumerate() {
        let cost = column_encode_cost(batches, i);
        if cost == 0 {
            nulls.push((i, writer));
        } else {
            active.push((cost, i, writer));
        }
    }
    // Longest Processing Time first (tie-break by original column index for
    // determinism) on active columns with `with_max_len(1)`; isolate all-null
    // columns behind `rayon::join` with `with_min_len(16)` so tiny null writes
    // don't churn the scheduler or wake idle workers unnecessarily.
    active.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let active_work: Vec<(usize, ArrowColumnWriter)> =
        active.into_iter().map(|(_, i, w)| (i, w)).collect();
    let encode = |scratch: &mut SnappyScratch, (i, mut writer): (usize, ArrowColumnWriter)| {
        let descr = parquet_schema.column(i);
        let field = schema.field(i);
        if can_encode_utf8_dict_direct(field, &descr, props) {
            if let Some(chunk) =
                encode_utf8_dict_direct_with_scratch(batches, i, &descr, props, scratch)?
            {
                return Ok((i, chunk));
            }
        } else if can_encode_prim_dict_direct(field, &descr, props) {
            if let Some(chunk) =
                encode_prim_dict_direct_with_scratch(batches, i, field, &descr, props, scratch)?
            {
                return Ok((i, chunk));
            }
        } else if can_encode_plain_direct(field, &descr, props) {
            if let Some(chunk) =
                encode_plain_direct_batches_with_scratch(batches, i, field, &descr, props, scratch)?
            {
                return Ok((i, chunk));
            }
        }
        for batch in batches {
            for leaf in compute_leaves(field, batch.column(i))? {
                writer.write(&leaf)?;
            }
        }
        writer.close().map(|chunk| (i, EncodedChunk::Arrow(chunk)))
    };
    type EncodedBatch = WriteResult<Vec<(usize, EncodedChunk)>>;
    let (active_res, null_res): (EncodedBatch, EncodedBatch) = encoders.install(|| {
        if nulls.is_empty() {
            (
                active_work
                    .into_par_iter()
                    .with_max_len(1)
                    .map_init(SnappyScratch::default, encode)
                    .collect(),
                Ok(Vec::new()),
            )
        } else if active_work.is_empty() {
            (
                Ok(Vec::new()),
                nulls
                    .into_par_iter()
                    .with_min_len(16)
                    .map_init(SnappyScratch::default, encode)
                    .collect(),
            )
        } else {
            rayon::join(
                || {
                    active_work
                        .into_par_iter()
                        .with_max_len(1)
                        .map_init(SnappyScratch::default, encode)
                        .collect()
                },
                || {
                    nulls
                        .into_par_iter()
                        .with_min_len(16)
                        .map_init(SnappyScratch::default, encode)
                        .collect()
                },
            )
        }
    });
    let mut ordered: Vec<Option<EncodedChunk>> = (0..num_cols).map(|_| None).collect();
    for (i, chunk) in active_res.map_err(|e| ParquetError::Io(format!("encoding column: {e}")))? {
        ordered[i] = Some(chunk);
    }
    for (i, chunk) in null_res.map_err(|e| ParquetError::Io(format!("encoding column: {e}")))? {
        ordered[i] = Some(chunk);
    }
    Ok(ordered
        .into_iter()
        .map(|chunk| chunk.expect("every column encoded"))
        .collect())
}

/// The VIN file a compact decode writes: one row per input VIN, in input
/// order — the VIN as given and its [`VEHICLE_ID`].
pub const COMPACT_VINS: &str = "vins.parquet";
/// The vehicle file a compact decode writes: one row per [`VEHICLE_ID`],
/// carrying every other column [`decode_parquet_to_file`] writes.
pub const COMPACT_VEHICLES: &str = "vehicles.parquet";
/// The column joining [`COMPACT_VINS`] to [`COMPACT_VEHICLES`].
pub const VEHICLE_ID: &str = "vehicle_id";

/// Input rows a compact decode streams at once. Each chunk is one native
/// stream: 512Ki rows ran as fast as 1Mi on sorted NY and held ~0.2 GB less;
/// 4Mi was slower.
const COMPACT_CHUNK_ROWS: usize = 1 << 19;
/// Rows per row group of [`COMPACT_VINS`], sliced zero-copy from each chunk
/// so Snappy encoding of the `vin` column fans out across encoder threads.
const VINS_SUB_ROW_GROUP: usize = 65_536;
/// Vehicle rows gathered into one batch before they are handed on: a stream
/// batch adds a few, and building columns costs per column.
const VEHICLE_BATCH_ROWS: usize = 8_192;
/// Rows per row group of [`COMPACT_VEHICLES`], buffered whole while its
/// columns encode in parallel.
const VEHICLE_ROW_GROUP: usize = 32_768;

/// The rows a compact decode wrote to each file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactRows {
    pub vins: usize,
    pub vehicles: usize,
}

/// Decode `src` into [`COMPACT_VINS`] and [`COMPACT_VEHICLES`] in `dst_dir`.
///
/// `src` is a parquet file or directory, its VIN and caller-year columns
/// found as [`decode_parquet_to_file`] finds them, or any other file, read
/// as one VIN per line. A VIN that repeats a vehicle the decode has seen
/// (the same result but for the serial) gets that vehicle's id instead of
/// another row of vehicle columns, so `vins JOIN vehicles USING
/// (vehicle_id)` is [`decode_parquet_to_file`]'s output, row for row. Ids
/// are unique within the output but not dense, and a vehicle can appear
/// under more than one id. `opts.batch_size` is not used: the decode
/// streams in chunks of its own. Memory is bounded by the chunk, not the
/// input. Neither file is replaced unless both are written.
pub fn decode_compact(
    src: &Path,
    dst_dir: &Path,
    opts: ParquetOpts,
) -> Result<CompactRows, ParquetError> {
    decode_compact_at(src, dst_dir, opts, crate::now_micros())
}

/// [`decode_compact`] at one explicit instant.
pub fn decode_compact_at(
    src: &Path,
    dst_dir: &Path,
    opts: ParquetOpts,
    now_micros: i64,
) -> Result<CompactRows, ParquetError> {
    compact(src, dst_dir, opts, now_micros, COMPACT_CHUNK_ROWS)
}

/// Maximum row groups prefetched concurrently onto the existing `encoders`
/// pool while draining strictly FIFO into the decode stage.
const PARQUET_PREFETCH_WINDOW: usize = 3;

fn batch_to_compact_chunk(
    batch: RecordBatch,
    vin_col: usize,
    year_col: Option<usize>,
) -> Result<CompactChunk, ParquetError> {
    let vins = cast(batch.column(vin_col), &DataType::Utf8)
        .map_err(|e| ParquetError::Io(format!("casting VIN column: {e}")))?;
    let years = year_col
        .map(|yi| cast(batch.column(yi), &DataType::Int32))
        .transpose()
        .map_err(|e| ParquetError::Io(format!("casting caller-year column to int: {e}")))?;
    Ok(CompactChunk { vins, years })
}

struct ThriftCursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> ThriftCursor<'a> {
    #[inline]
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline]
    fn read_u8(&mut self) -> Option<u8> {
        let b = *self.buf.get(self.pos)?;
        self.pos += 1;
        Some(b)
    }

    #[inline]
    fn read_varint(&mut self) -> Option<u64> {
        let mut out = 0u64;
        let mut shift = 0u32;
        loop {
            let b = self.read_u8()?;
            out |= u64::from(b & 0x7F) << shift;
            if b & 0x80 == 0 {
                return Some(out);
            }
            shift += 7;
            if shift >= 70 {
                return None;
            }
        }
    }

    #[inline]
    fn read_i32_zigzag(&mut self) -> Option<i32> {
        let v = self.read_varint()?;
        let z = v as u32;
        Some(((z >> 1) as i32) ^ -((z & 1) as i32))
    }

    #[inline]
    fn read_field_header(&mut self, last_id: &mut i16) -> Option<Option<(i16, u8)>> {
        let b = self.read_u8()?;
        if b == 0 {
            return Some(None);
        }
        let delta = (b >> 4) as i16;
        let ftype = b & 0x0F;
        let id = if delta == 0 {
            let z = self.read_varint()?;
            ((z >> 1) as i16) ^ -((z & 1) as i16)
        } else {
            *last_id + delta
        };
        *last_id = id;
        Some(Some((id, ftype)))
    }

    fn skip_field(&mut self, ftype: u8) -> Option<()> {
        match ftype {
            1 | 2 => Some(()), // BOOL_TRUE / BOOL_FALSE (no payload)
            3 => {
                self.read_u8()?;
                Some(())
            }
            4..=6 => {
                self.read_varint()?;
                Some(())
            }
            7 => {
                // DOUBLE
                self.pos = self.pos.checked_add(8)?;
                (self.pos <= self.buf.len()).then_some(())
            }
            8 => {
                // BINARY / STRING
                let len = usize::try_from(self.read_varint()?).ok()?;
                self.pos = self.pos.checked_add(len)?;
                (self.pos <= self.buf.len()).then_some(())
            }
            9 | 10 => {
                // LIST / SET
                let hdr = self.read_u8()?;
                let elem_type = hdr & 0x0F;
                let count = if (hdr >> 4) == 0x0F {
                    usize::try_from(self.read_varint()?).ok()?
                } else {
                    usize::from(hdr >> 4)
                };
                for _ in 0..count {
                    self.skip_field(elem_type)?;
                }
                Some(())
            }
            11 => {
                // MAP
                let count = usize::try_from(self.read_varint()?).ok()?;
                if count > 0 {
                    let kv = self.read_u8()?;
                    let kt = kv >> 4;
                    let vt = kv & 0x0F;
                    for _ in 0..count {
                        self.skip_field(kt)?;
                        self.skip_field(vt)?;
                    }
                }
                Some(())
            }
            12 => {
                // STRUCT
                let mut last = 0i16;
                while let Some((_id, ft)) = self.read_field_header(&mut last)? {
                    self.skip_field(ft)?;
                }
                Some(())
            }
            _ => None,
        }
    }
}

enum ParsedPageHeader {
    Dict {
        uncomp_size: usize,
        comp_size: usize,
        num_values: usize,
        encoding: i32,
    },
    DataV2 {
        uncomp_size: usize,
        comp_size: usize,
        num_values: usize,
        num_nulls: i32,
        num_rows: usize,
        encoding: i32,
        def_len: usize,
        rep_len: usize,
        is_compressed: bool,
    },
}

fn parse_page_header(buf: &[u8]) -> Option<(ParsedPageHeader, usize)> {
    let mut cur = ThriftCursor::new(buf);
    let mut last = 0i16;
    let mut page_type = None;
    let mut uncomp_size = None;
    let mut comp_size = None;
    let mut dict_hdr = None;
    let mut v2_hdr = None;
    while let Some((id, ft)) = cur.read_field_header(&mut last)? {
        match (id, ft) {
            (1, 5) => page_type = Some(cur.read_i32_zigzag()?),
            (2, 5) => uncomp_size = usize::try_from(cur.read_i32_zigzag()?).ok(),
            (3, 5) => comp_size = usize::try_from(cur.read_i32_zigzag()?).ok(),
            (7, 12) => {
                let mut sub = 0i16;
                let mut num_values = None;
                let mut encoding = None;
                while let Some((sid, sft)) = cur.read_field_header(&mut sub)? {
                    match (sid, sft) {
                        (1, 5) => num_values = usize::try_from(cur.read_i32_zigzag()?).ok(),
                        (2, 5) => encoding = Some(cur.read_i32_zigzag()?),
                        _ => cur.skip_field(sft)?,
                    }
                }
                dict_hdr = Some((num_values?, encoding?));
            }
            (8, 12) => {
                let mut sub = 0i16;
                let mut num_values = None;
                let mut num_nulls = None;
                let mut num_rows = None;
                let mut encoding = None;
                let mut def_len = None;
                let mut rep_len = None;
                let mut is_compressed = true;
                while let Some((sid, sft)) = cur.read_field_header(&mut sub)? {
                    match (sid, sft) {
                        (1, 5) => num_values = usize::try_from(cur.read_i32_zigzag()?).ok(),
                        (2, 5) => num_nulls = Some(cur.read_i32_zigzag()?),
                        (3, 5) => num_rows = usize::try_from(cur.read_i32_zigzag()?).ok(),
                        (4, 5) => encoding = Some(cur.read_i32_zigzag()?),
                        (5, 5) => def_len = usize::try_from(cur.read_i32_zigzag()?).ok(),
                        (6, 5) => rep_len = usize::try_from(cur.read_i32_zigzag()?).ok(),
                        (7, 1) => is_compressed = true,
                        (7, 2) => is_compressed = false,
                        _ => cur.skip_field(sft)?,
                    }
                }
                v2_hdr = Some((
                    num_values?,
                    num_nulls?,
                    num_rows?,
                    encoding?,
                    def_len?,
                    rep_len?,
                    is_compressed,
                ));
            }
            _ => cur.skip_field(ft)?,
        }
    }
    let uncomp_size = uncomp_size?;
    let comp_size = comp_size?;
    let hdr = match page_type? {
        2 => {
            let (num_values, encoding) = dict_hdr?;
            ParsedPageHeader::Dict {
                uncomp_size,
                comp_size,
                num_values,
                encoding,
            }
        }
        3 => {
            let (num_values, num_nulls, num_rows, encoding, def_len, rep_len, is_compressed) =
                v2_hdr?;
            ParsedPageHeader::DataV2 {
                uncomp_size,
                comp_size,
                num_values,
                num_nulls,
                num_rows,
                encoding,
                def_len,
                rep_len,
                is_compressed,
            }
        }
        _ => return None,
    };
    Some((hdr, cur.pos))
}

/// Decode `num_values` Parquet RLE/bit-packed dictionary indices into `out`.
fn decode_rle_bp_indices(
    payload: &[u8],
    num_values: usize,
    dict_len: usize,
    out: &mut Vec<u32>,
) -> Option<()> {
    out.clear();
    out.reserve(num_values);
    let bit_width = *payload.first()?;
    if bit_width > 32 {
        return None;
    }
    if bit_width == 0 {
        if dict_len == 0 && num_values > 0 {
            return None;
        }
        out.resize(num_values, 0);
        return Some(());
    }
    let bw = usize::from(bit_width);
    let byte_width = bw.div_ceil(8);
    let mask = if bw == 32 { u32::MAX } else { (1u32 << bw) - 1 };
    let mut pos = 1usize;
    let mut remaining = num_values;
    while remaining > 0 {
        let mut hdr = 0u64;
        let mut shift = 0u32;
        loop {
            let b = *payload.get(pos)?;
            pos += 1;
            hdr |= u64::from(b & 0x7F) << shift;
            if b & 0x80 == 0 {
                break;
            }
            shift += 7;
            if shift >= 63 {
                return None;
            }
        }
        if hdr & 1 == 0 {
            let count = usize::try_from(hdr >> 1).ok()?.min(remaining);
            if count == 0 || pos + byte_width > payload.len() {
                return None;
            }
            let mut val = 0u32;
            for j in 0..byte_width {
                val |= u32::from(payload[pos + j]) << (j * 8);
            }
            pos += byte_width;
            if (val as usize) >= dict_len {
                return None;
            }
            out.resize(out.len() + count, val);
            remaining -= count;
        } else {
            let groups = usize::try_from(hdr >> 1).ok()?;
            if groups == 0 {
                return None;
            }
            let total_vals = groups.checked_mul(8)?;
            let total_bytes = groups.checked_mul(bw)?;
            let end = pos.checked_add(total_bytes)?;
            if end > payload.len() {
                return None;
            }
            let mut acc = 0u64;
            let mut bits = 0usize;
            let mut bp = pos;
            let take = total_vals.min(remaining);
            for _ in 0..take {
                while bits < bw {
                    acc |= u64::from(payload[bp]) << bits;
                    bp += 1;
                    bits += 8;
                }
                let val = (acc as u32) & mask;
                if (val as usize) >= dict_len {
                    return None;
                }
                out.push(val);
                acc >>= bw;
                bits -= bw;
            }
            pos = end;
            remaining -= take;
        }
    }
    Some(())
}

/// Fast direct single-column `DATA_PAGE_V2` (`PLAIN` + `RLE_DICTIONARY`) reader
/// using stateless Unix `pread` on a shared `Arc<File>`. Returns `Ok(false)` to
/// fall back to `ParquetRecordBatchReader` when the row group uses any layout
/// outside the supported non-null UTF-8 v2 fast path.
#[cfg(unix)]
fn snappy_read_len(src: &[u8]) -> Option<(usize, usize)> {
    let mut len = 0u32;
    for (i, &b) in src.iter().take(5).enumerate() {
        let shift = i * 7;
        if shift == 28 && b > 15 {
            return None;
        }
        len |= u32::from(b & 0x7F) << shift;
        if b & 0x80 == 0 {
            return Some((len as usize, i + 1));
        }
    }
    None
}

#[cfg(unix)]
#[inline(always)]
unsafe fn copy_nonoverlapping_le64(src: *const u8, dst: *mut u8, len: usize) {
    debug_assert!((1..=64).contains(&len));
    if len <= 16 {
        crate::simd::copy_short_nonoverlapping(src, dst, len);
    } else if len <= 32 {
        dst.cast::<u128>()
            .write_unaligned(src.cast::<u128>().read_unaligned());
        dst.add(len - 16)
            .cast::<u128>()
            .write_unaligned(src.add(len - 16).cast::<u128>().read_unaligned());
    } else if len <= 48 {
        dst.cast::<u128>()
            .write_unaligned(src.cast::<u128>().read_unaligned());
        dst.add(16)
            .cast::<u128>()
            .write_unaligned(src.add(16).cast::<u128>().read_unaligned());
        dst.add(len - 16)
            .cast::<u128>()
            .write_unaligned(src.add(len - 16).cast::<u128>().read_unaligned());
    } else {
        dst.cast::<u128>()
            .write_unaligned(src.cast::<u128>().read_unaligned());
        dst.add(16)
            .cast::<u128>()
            .write_unaligned(src.add(16).cast::<u128>().read_unaligned());
        dst.add(32)
            .cast::<u128>()
            .write_unaligned(src.add(32).cast::<u128>().read_unaligned());
        dst.add(len - 16)
            .cast::<u128>()
            .write_unaligned(src.add(len - 16).cast::<u128>().read_unaligned());
    }
}

/// Bounds-checked raw Snappy decoder writing directly into `out`'s spare
/// capacity (no zero-init). Returns `Ok(false)` if the encoded length does not
/// equal `expected` so callers can fall back; returns `Err` on malformed input.
#[cfg(unix)]
fn decompress_snappy_fast(
    src: &[u8],
    out: &mut Vec<u8>,
    expected: usize,
) -> Result<bool, ParquetError> {
    let Some((dlen, hdr_len)) = snappy_read_len(src) else {
        return Err(ParquetError::Io(
            "malformed snappy length varint".to_string(),
        ));
    };
    if dlen != expected {
        return Ok(false);
    }
    out.clear();
    out.reserve(expected);
    if expected == 0 {
        return if hdr_len == src.len() {
            Ok(true)
        } else {
            Err(ParquetError::Io(
                "trailing bytes in empty snappy block".to_string(),
            ))
        };
    }

    // SAFETY: `ip..src_end` is within `src`; `dst_base..dst_end` covers `expected`
    // reserved (uninitialized) bytes of `out`. We never create `&mut [u8]` over
    // uninitialized memory and only call `out.set_len(expected)` after verifying
    // `op == dst_end`.
    unsafe {
        let mut ip = src.as_ptr().add(hdr_len);
        let src_end = src.as_ptr().add(src.len());
        let dst_base = out.as_mut_ptr();
        let mut op = dst_base;
        let dst_end = dst_base.add(expected);

        // Slack fast loop: while >= 64 B remain in both input and output,
        // per-tag src/dst bounds checks collapse to the loop condition.
        if src.len() - hdr_len >= 64 && expected >= 64 {
            let src_slack = src_end.sub(64);
            let dst_slack = dst_end.sub(64);
            while ip <= src_slack && op <= dst_slack {
                let tag = *ip;
                ip = ip.add(1);
                let kind = tag & 3;
                if kind == 1 {
                    let len = (((tag >> 2) & 7) as usize) + 4;
                    let offset = (((tag >> 5) as usize) << 8) | (*ip as usize);
                    ip = ip.add(1);
                    let written = op.offset_from(dst_base) as usize;
                    if offset.wrapping_sub(1) >= written {
                        return Err(ParquetError::Io(
                            "malformed snappy copy1 offset/length".to_string(),
                        ));
                    }
                    if offset >= 16 {
                        op.cast::<u128>()
                            .write_unaligned(op.sub(offset).cast::<u128>().read_unaligned());
                        let nt = *ip;
                        op = op.add(len);
                        // Fuse immediately-following short literal (< 32 B).
                        if (nt & 3) == 0 {
                            let ncode = (nt >> 2) as usize;
                            if ncode < 16 {
                                let nlen = ncode + 1;
                                let lsrc = ip.add(1);
                                op.cast::<u128>()
                                    .write_unaligned(lsrc.cast::<u128>().read_unaligned());
                                ip = lsrc.add(nlen);
                                op = op.add(nlen);
                            } else if ncode < 32 {
                                let nlen = ncode + 1;
                                let lsrc = ip.add(1);
                                op.cast::<u128>()
                                    .write_unaligned(lsrc.cast::<u128>().read_unaligned());
                                op.add(nlen - 16).cast::<u128>().write_unaligned(
                                    lsrc.add(nlen - 16).cast::<u128>().read_unaligned(),
                                );
                                ip = lsrc.add(nlen);
                                op = op.add(nlen);
                            }
                        }
                    } else if offset >= len {
                        crate::simd::copy_short_nonoverlapping(op.sub(offset), op, len);
                        op = op.add(len);
                    } else {
                        let csrc = op.sub(offset);
                        for i in 0..len {
                            *op.add(i) = *csrc.add(i);
                        }
                        op = op.add(len);
                    }
                } else if kind == 0 {
                    let code = (tag >> 2) as usize;
                    if code < 16 {
                        let lit_len = code + 1;
                        op.cast::<u128>()
                            .write_unaligned(ip.cast::<u128>().read_unaligned());
                        ip = ip.add(lit_len);
                        op = op.add(lit_len);
                    } else if code < 32 {
                        let lit_len = code + 1;
                        op.cast::<u128>()
                            .write_unaligned(ip.cast::<u128>().read_unaligned());
                        op.add(lit_len - 16)
                            .cast::<u128>()
                            .write_unaligned(ip.add(lit_len - 16).cast::<u128>().read_unaligned());
                        ip = ip.add(lit_len);
                        op = op.add(lit_len);
                    } else if code < 60 {
                        let lit_len = code + 1;
                        copy_nonoverlapping_le64(ip, op, lit_len);
                        ip = ip.add(lit_len);
                        op = op.add(lit_len);
                    } else {
                        ip = ip.sub(1);
                        break;
                    }
                } else if kind == 2 {
                    let len = ((tag >> 2) as usize) + 1;
                    let offset = u16::from_le(ip.cast::<u16>().read_unaligned()) as usize;
                    ip = ip.add(2);
                    let written = op.offset_from(dst_base) as usize;
                    if offset.wrapping_sub(1) >= written {
                        return Err(ParquetError::Io(
                            "malformed snappy copy2 offset/length".to_string(),
                        ));
                    }
                    if offset >= len {
                        if offset >= 16 && len <= 32 {
                            let csrc = op.sub(offset);
                            let nt = *ip;
                            op.cast::<u128>()
                                .write_unaligned(csrc.cast::<u128>().read_unaligned());
                            if len > 16 {
                                op.add(len - 16).cast::<u128>().write_unaligned(
                                    csrc.add(len - 16).cast::<u128>().read_unaligned(),
                                );
                            }
                            op = op.add(len);
                            if (nt & 3) == 0 {
                                let ncode = (nt >> 2) as usize;
                                if ncode < 16 {
                                    let nlen = ncode + 1;
                                    let lsrc = ip.add(1);
                                    op.cast::<u128>()
                                        .write_unaligned(lsrc.cast::<u128>().read_unaligned());
                                    ip = lsrc.add(nlen);
                                    op = op.add(nlen);
                                } else if ncode < 32 {
                                    let nlen = ncode + 1;
                                    let lsrc = ip.add(1);
                                    op.cast::<u128>()
                                        .write_unaligned(lsrc.cast::<u128>().read_unaligned());
                                    op.add(nlen - 16).cast::<u128>().write_unaligned(
                                        lsrc.add(nlen - 16).cast::<u128>().read_unaligned(),
                                    );
                                    ip = lsrc.add(nlen);
                                    op = op.add(nlen);
                                }
                            }
                        } else {
                            copy_nonoverlapping_le64(op.sub(offset), op, len);
                            op = op.add(len);
                        }
                    } else if offset >= 16 {
                        let csrc = op.sub(offset);
                        let mut i = 0usize;
                        while i < len {
                            op.add(i)
                                .cast::<u128>()
                                .write_unaligned(csrc.add(i).cast::<u128>().read_unaligned());
                            i += 16;
                        }
                        op = op.add(len);
                    } else {
                        let csrc = op.sub(offset);
                        for i in 0..len {
                            *op.add(i) = *csrc.add(i);
                        }
                        op = op.add(len);
                    }
                } else {
                    ip = ip.sub(1);
                    break;
                }
            }
        }

        while ip < src_end {
            let tag = *ip;
            ip = ip.add(1);
            match tag & 3 {
                0 => {
                    // Literal.
                    let code = (tag >> 2) as usize;
                    let lit_len = if code < 60 {
                        code + 1
                    } else {
                        let nb = code - 59; // 1..=4
                        if (src_end.offset_from(ip) as usize) < nb {
                            return Err(ParquetError::Io(
                                "truncated snappy literal length".to_string(),
                            ));
                        }
                        let mut v = 0u32;
                        for k in 0..nb {
                            v |= u32::from(*ip.add(k)) << (k * 8);
                        }
                        ip = ip.add(nb);
                        (v as usize).saturating_add(1)
                    };
                    let src_rem = src_end.offset_from(ip) as usize;
                    let dst_rem = dst_end.offset_from(op) as usize;
                    if lit_len <= 16 && src_rem >= 16 && dst_rem >= 16 {
                        op.cast::<u128>()
                            .write_unaligned(ip.cast::<u128>().read_unaligned());
                        ip = ip.add(lit_len);
                        op = op.add(lit_len);
                    } else if lit_len <= 32 && lit_len <= src_rem && lit_len <= dst_rem {
                        if lit_len <= 16 {
                            crate::simd::copy_short_nonoverlapping(ip, op, lit_len);
                        } else {
                            op.cast::<u128>()
                                .write_unaligned(ip.cast::<u128>().read_unaligned());
                            op.add(lit_len - 16).cast::<u128>().write_unaligned(
                                ip.add(lit_len - 16).cast::<u128>().read_unaligned(),
                            );
                        }
                        ip = ip.add(lit_len);
                        op = op.add(lit_len);
                    } else {
                        if lit_len > src_rem || lit_len > dst_rem {
                            return Err(ParquetError::Io(
                                "snappy literal out of bounds".to_string(),
                            ));
                        }
                        std::ptr::copy_nonoverlapping(ip, op, lit_len);
                        ip = ip.add(lit_len);
                        op = op.add(lit_len);
                    }
                }
                1 => {
                    // Copy with 1-byte offset (len 4..=11, offset 1..=2047).
                    if ip >= src_end {
                        return Err(ParquetError::Io(
                            "truncated snappy copy1 offset".to_string(),
                        ));
                    }
                    let len = (((tag >> 2) & 7) as usize) + 4;
                    let offset = (((tag >> 5) as usize) << 8) | (*ip as usize);
                    ip = ip.add(1);
                    let written = op.offset_from(dst_base) as usize;
                    let dst_rem = dst_end.offset_from(op) as usize;
                    if offset.wrapping_sub(1) >= written || len > dst_rem {
                        return Err(ParquetError::Io(
                            "malformed snappy copy1 offset/length".to_string(),
                        ));
                    }
                    if offset >= 16 && dst_rem >= 16 {
                        let csrc = op.sub(offset);
                        op.cast::<u128>()
                            .write_unaligned(csrc.cast::<u128>().read_unaligned());
                        op = op.add(len);
                        // Fuse immediately-following short literal (< 16 B).
                        if ip < src_end {
                            let nt = *ip;
                            if (nt & 3) == 0 && (nt >> 2) < 16 {
                                let nlen = ((nt >> 2) as usize) + 1;
                                if (src_end.offset_from(ip) as usize) >= 17
                                    && (dst_end.offset_from(op) as usize) >= 16
                                {
                                    let lsrc = ip.add(1);
                                    op.cast::<u128>()
                                        .write_unaligned(lsrc.cast::<u128>().read_unaligned());
                                    ip = lsrc.add(nlen);
                                    op = op.add(nlen);
                                }
                            }
                        }
                    } else if offset >= len {
                        crate::simd::copy_short_nonoverlapping(op.sub(offset), op, len);
                        op = op.add(len);
                    } else {
                        let csrc = op.sub(offset);
                        for i in 0..len {
                            *op.add(i) = *csrc.add(i);
                        }
                        op = op.add(len);
                    }
                }
                2 => {
                    // Copy with 2-byte offset (len 1..=64).
                    if (src_end.offset_from(ip) as usize) < 2 {
                        return Err(ParquetError::Io(
                            "truncated snappy copy2 offset".to_string(),
                        ));
                    }
                    let len = ((tag >> 2) as usize) + 1;
                    let offset = u16::from_le(ip.cast::<u16>().read_unaligned()) as usize;
                    ip = ip.add(2);
                    let written = op.offset_from(dst_base) as usize;
                    let dst_rem = dst_end.offset_from(op) as usize;
                    if offset.wrapping_sub(1) >= written || len > dst_rem {
                        return Err(ParquetError::Io(
                            "malformed snappy copy2 offset/length".to_string(),
                        ));
                    }
                    if len <= 16 && offset >= 16 && dst_rem >= 16 {
                        op.cast::<u128>()
                            .write_unaligned(op.sub(offset).cast::<u128>().read_unaligned());
                    } else if offset >= len {
                        copy_nonoverlapping_le64(op.sub(offset), op, len);
                    } else {
                        let csrc = op.sub(offset);
                        for i in 0..len {
                            *op.add(i) = *csrc.add(i);
                        }
                    }
                    op = op.add(len);
                }
                _ => {
                    // Copy with 4-byte offset (len 1..=64).
                    if (src_end.offset_from(ip) as usize) < 4 {
                        return Err(ParquetError::Io(
                            "truncated snappy copy4 offset".to_string(),
                        ));
                    }
                    let len = ((tag >> 2) as usize) + 1;
                    let offset = u32::from_le(ip.cast::<u32>().read_unaligned()) as usize;
                    ip = ip.add(4);
                    let written = op.offset_from(dst_base) as usize;
                    let dst_rem = dst_end.offset_from(op) as usize;
                    if offset.wrapping_sub(1) >= written || len > dst_rem {
                        return Err(ParquetError::Io(
                            "malformed snappy copy4 offset/length".to_string(),
                        ));
                    }
                    if offset >= len {
                        copy_nonoverlapping_le64(op.sub(offset), op, len);
                    } else {
                        let csrc = op.sub(offset);
                        for i in 0..len {
                            *op.add(i) = *csrc.add(i);
                        }
                    }
                    op = op.add(len);
                }
            }
        }
        if op != dst_end {
            return Err(ParquetError::Io(
                "snappy output length mismatch".to_string(),
            ));
        }
        out.set_len(expected);
    }
    Ok(true)
}

#[cfg(unix)]
#[inline(never)]
fn decode_v2_plain_strings_batch(
    payload: &[u8],
    pos: &mut usize,
    take: usize,
    values: &mut Vec<u8>,
    offsets: &mut Vec<i32>,
) -> Result<(), ParquetError> {
    let p_len = payload.len();
    let p_ptr = payload.as_ptr();
    let mut cur_pos = *pos;
    offsets.reserve(take);
    values.reserve(p_len.saturating_sub(cur_pos).min(take * 21));
    let mut v_len = values.len();
    let mut v_cap = values.capacity();
    let mut v_ptr = values.as_mut_ptr();
    let mut o_len = offsets.len();
    let o_ptr = offsets.as_mut_ptr();
    for _ in 0..take {
        if p_len.saturating_sub(cur_pos) < 4 {
            // SAFETY: `values[..v_len]` and `offsets[..o_len]` are initialized.
            unsafe {
                values.set_len(v_len);
                offsets.set_len(o_len);
            }
            *pos = cur_pos;
            return Err(ParquetError::Io(
                "truncated PLAIN string length".to_string(),
            ));
        }
        // SAFETY: `cur_pos + 4 <= p_len`.
        let slen =
            u32::from_le(unsafe { p_ptr.add(cur_pos).cast::<u32>().read_unaligned() }) as usize;
        cur_pos += 4;
        if p_len - cur_pos < slen {
            // SAFETY: `values[..v_len]` and `offsets[..o_len]` are initialized.
            unsafe {
                values.set_len(v_len);
                offsets.set_len(o_len);
            }
            *pos = cur_pos;
            return Err(ParquetError::Io("truncated PLAIN string bytes".to_string()));
        }
        let Some(new_vlen) = v_len.checked_add(slen).filter(|&n| n <= i32::MAX as usize) else {
            // SAFETY: `values[..v_len]` and `offsets[..o_len]` are initialized.
            unsafe {
                values.set_len(v_len);
                offsets.set_len(o_len);
            }
            *pos = cur_pos;
            return Err(ParquetError::Io(
                "VIN batch exceeds 2 GiB offset limit".to_string(),
            ));
        };
        if new_vlen > v_cap {
            // SAFETY: `values[..v_len]` is initialized.
            unsafe { values.set_len(v_len) };
            values.reserve(slen);
            v_ptr = values.as_mut_ptr();
            v_cap = values.capacity();
        }
        // SAFETY: `cur_pos + slen <= p_len`, `new_vlen <= v_cap`,
        // and `o_len < offsets.capacity()`.
        unsafe {
            let src_s = p_ptr.add(cur_pos);
            let dst_s = v_ptr.add(v_len);
            if slen == 17 {
                dst_s
                    .cast::<u128>()
                    .write_unaligned(src_s.cast::<u128>().read_unaligned());
                *dst_s.add(16) = *src_s.add(16);
            } else {
                std::ptr::copy_nonoverlapping(src_s, dst_s, slen);
            }
            o_ptr.add(o_len).write(new_vlen as i32);
        }
        cur_pos += slen;
        v_len = new_vlen;
        o_len += 1;
    }
    // SAFETY: `values[..v_len]` and `offsets[..o_len]` are initialized.
    unsafe {
        values.set_len(v_len);
        offsets.set_len(o_len);
    }
    *pos = cur_pos;
    Ok(())
}

#[cfg(unix)]
#[inline(never)]
fn decode_v2_dict_strings_batch(
    indices: &[u32],
    dict_bytes: &[u8],
    dict_offs: &[(u32, u32)],
    values: &mut Vec<u8>,
    offsets: &mut Vec<i32>,
) -> Result<(), ParquetError> {
    let take = indices.len();
    offsets.reserve(take);
    values.reserve(take.saturating_mul(17));
    let mut v_len = values.len();
    let mut v_cap = values.capacity();
    let mut v_ptr = values.as_mut_ptr();
    let mut o_len = offsets.len();
    let o_ptr = offsets.as_mut_ptr();
    let db_ptr = dict_bytes.as_ptr();
    let db_len = dict_bytes.len();
    let do_ptr = dict_offs.as_ptr();
    let do_len = dict_offs.len();
    for &idx in indices {
        debug_assert!((idx as usize) < do_len);
        // SAFETY: `decode_rle_bp_indices` verified every `idx < dict_offs.len()`.
        let (s, l) = unsafe { *do_ptr.add(idx as usize) };
        let start = s as usize;
        let slen = l as usize;
        debug_assert!(start.saturating_add(slen) <= db_len);
        let Some(new_vlen) = v_len.checked_add(slen).filter(|&n| n <= i32::MAX as usize) else {
            // SAFETY: `values[..v_len]` and `offsets[..o_len]` are initialized.
            unsafe {
                values.set_len(v_len);
                offsets.set_len(o_len);
            }
            return Err(ParquetError::Io(
                "VIN batch exceeds 2 GiB offset limit".to_string(),
            ));
        };
        if new_vlen > v_cap {
            // SAFETY: `values[..v_len]` is initialized.
            unsafe { values.set_len(v_len) };
            values.reserve(slen);
            v_ptr = values.as_mut_ptr();
            v_cap = values.capacity();
        }
        // SAFETY: `start + slen <= db_len` from Pass 1 dict validation,
        // `new_vlen <= v_cap`, and `o_len < offsets.capacity()`.
        unsafe {
            let src_s = db_ptr.add(start);
            let dst_s = v_ptr.add(v_len);
            if slen == 17 {
                dst_s
                    .cast::<u128>()
                    .write_unaligned(src_s.cast::<u128>().read_unaligned());
                *dst_s.add(16) = *src_s.add(16);
            } else {
                std::ptr::copy_nonoverlapping(src_s, dst_s, slen);
            }
            o_ptr.add(o_len).write(new_vlen as i32);
        }
        v_len = new_vlen;
        o_len += 1;
    }
    // SAFETY: `values[..v_len]` and `offsets[..o_len]` are initialized.
    unsafe {
        values.set_len(v_len);
        offsets.set_len(o_len);
    }
    Ok(())
}

#[cfg(unix)]
fn try_stream_rg_v2_strings(
    file: &File,
    metadata: &ArrowReaderMetadata,
    rg_idx: usize,
    vin_file_col: usize,
    batch_size: usize,
    tx: &mpsc::Sender<Result<Option<CompactChunk>, ParquetError>>,
) -> Result<bool, ParquetError> {
    use std::os::unix::fs::FileExt;
    let rg_meta = metadata.metadata().row_group(rg_idx);
    let rg_rows = usize::try_from(rg_meta.num_rows()).ok().unwrap_or(0);
    if rg_rows == 0 || batch_size == 0 {
        return Ok(false);
    }
    let col_meta = rg_meta.column(vin_file_col);
    let descr = col_meta.column_descr();
    if descr.physical_type() != ParquetType::BYTE_ARRAY
        || descr.max_rep_level() != 0
        || descr.max_def_level() > 1
        || !(matches!(descr.logical_type_ref(), Some(LogicalType::String))
            || descr.converted_type() == ConvertedType::UTF8)
    {
        return Ok(false);
    }
    let compression = col_meta.compression();
    if !matches!(compression, Compression::SNAPPY | Compression::UNCOMPRESSED) {
        return Ok(false);
    }
    if col_meta.statistics().and_then(|s| s.null_count_opt()) != Some(0) {
        return Ok(false);
    }
    let start_off = col_meta
        .dictionary_page_offset()
        .unwrap_or_else(|| col_meta.data_page_offset());
    if start_off < 0 {
        return Ok(false);
    }
    let total_comp = usize::try_from(col_meta.compressed_size()).ok();
    let Some(total_comp) = total_comp.filter(|&n| n > 0) else {
        return Ok(false);
    };
    let mut raw = vec![0u8; total_comp];
    if file.read_exact_at(&mut raw, start_off as u64).is_err() {
        return Ok(false);
    }

    // Pass 1: validate every page header in the column chunk before emitting
    // any chunk, guaranteeing clean fallback on unsupported layouts.
    struct PageSpan {
        hdr: ParsedPageHeader,
        data_start: usize,
        data_end: usize,
    }
    let mut pages = Vec::with_capacity(64);
    let mut off = 0usize;
    let mut total_rows_seen = 0usize;
    let mut has_dict = false;
    while off < raw.len() {
        let Some((hdr, hlen)) = parse_page_header(&raw[off..]) else {
            return Ok(false);
        };
        let (comp_size, ok) = match &hdr {
            ParsedPageHeader::Dict {
                comp_size,
                encoding,
                ..
            } => {
                if has_dict || !matches!(*encoding, 0 | 2) {
                    return Ok(false);
                }
                has_dict = true;
                (*comp_size, true)
            }
            ParsedPageHeader::DataV2 {
                comp_size,
                uncomp_size,
                num_values,
                num_nulls,
                num_rows,
                encoding,
                def_len,
                rep_len,
                ..
            } => {
                if *num_nulls != 0
                    || *rep_len != 0
                    || *num_values != *num_rows
                    || !matches!(*encoding, 0 | 8)
                    || (*encoding == 8 && !has_dict)
                    || *def_len + *rep_len > *comp_size
                    || *def_len + *rep_len > *uncomp_size
                {
                    return Ok(false);
                }
                total_rows_seen = total_rows_seen.saturating_add(*num_rows);
                (*comp_size, true)
            }
        };
        let data_start = off
            .checked_add(hlen)
            .ok_or_else(|| ParquetError::Io("parquet page header offset overflow".to_string()))?;
        let Some(data_end) = data_start.checked_add(comp_size) else {
            return Ok(false);
        };
        if !ok || data_end > raw.len() {
            return Ok(false);
        }
        pages.push(PageSpan {
            hdr,
            data_start,
            data_end,
        });
        off = data_end;
        if total_rows_seen >= rg_rows {
            break;
        }
    }
    if total_rows_seen != rg_rows {
        return Ok(false);
    }

    // Pass 2: decompress & decode straight into `batch_size`-capped `StringArray`s.
    let mut uncomp_buf = Vec::<u8>::new();
    let mut dict_bytes = Vec::<u8>::new();
    let mut dict_offs = Vec::<(u32, u32)>::new();
    let mut idx_buf = Vec::<u32>::new();

    let mut values = Vec::<u8>::with_capacity(batch_size.saturating_mul(18));
    let mut offsets = Vec::<i32>::with_capacity(batch_size + 1);
    offsets.push(0);
    let mut cur_rows = 0usize;

    let flush_chunk = |values: &mut Vec<u8>,
                       offsets: &mut Vec<i32>,
                       cur_rows: &mut usize|
     -> Result<bool, ParquetError> {
        if *cur_rows == 0 {
            return Ok(true);
        }
        if !values.is_ascii() {
            for pair in offsets.windows(2) {
                let lo = pair[0] as usize;
                let hi = pair[1] as usize;
                std::str::from_utf8(&values[lo..hi])
                    .map_err(|e| ParquetError::Io(format!("invalid UTF-8 in VIN column: {e}")))?;
            }
        }
        let out_vals = std::mem::replace(values, Vec::with_capacity(batch_size.saturating_mul(18)));
        let out_offs = std::mem::replace(offsets, Vec::with_capacity(batch_size + 1));
        offsets.push(0);
        *cur_rows = 0;
        // SAFETY: `offsets` starts at 0, grows monotonically to `out_vals.len()`,
        // and every slice was verified ASCII or valid UTF-8 above.
        let arr: ArrayRef = Arc::new(unsafe {
            arrow_array::StringArray::new_unchecked(
                arrow_buffer::OffsetBuffer::new_unchecked(out_offs.into()),
                out_vals.into(),
                None,
            )
        });
        let chunk = CompactChunk {
            vins: arr,
            years: None,
        };
        Ok(tx.send(Ok(Some(chunk))).is_ok())
    };

    for page in &pages {
        match &page.hdr {
            ParsedPageHeader::Dict {
                uncomp_size,
                num_values,
                ..
            } => {
                let src = &raw[page.data_start..page.data_end];
                let payload = match compression {
                    Compression::UNCOMPRESSED => src,
                    Compression::SNAPPY => {
                        if !decompress_snappy_fast(src, &mut uncomp_buf, *uncomp_size)? {
                            return Ok(false);
                        }
                        &uncomp_buf[..*uncomp_size]
                    }
                    _ => return Ok(false),
                };
                if payload.len() > u32::MAX as usize {
                    return Ok(false);
                }
                dict_bytes.clear();
                dict_bytes.reserve(payload.len());
                dict_offs.clear();
                dict_offs.reserve(*num_values);
                let mut pos = 0usize;
                for _ in 0..*num_values {
                    let Some(len_bytes) = payload.get(pos..pos + 4) else {
                        return Ok(false);
                    };
                    let slen = u32::from_le_bytes(len_bytes.try_into().unwrap()) as usize;
                    pos += 4;
                    let Some(s) = payload.get(pos..pos + slen) else {
                        return Ok(false);
                    };
                    pos += slen;
                    let start = dict_bytes.len() as u32;
                    dict_bytes.extend_from_slice(s);
                    dict_offs.push((start, slen as u32));
                }
            }
            ParsedPageHeader::DataV2 {
                uncomp_size,
                num_values,
                encoding,
                def_len,
                rep_len,
                is_compressed,
                ..
            } => {
                let levels_len = def_len + rep_len;
                let src = &raw[page.data_start + levels_len..page.data_end];
                let expected = uncomp_size - levels_len;
                let payload = if *is_compressed && compression == Compression::SNAPPY {
                    if !decompress_snappy_fast(src, &mut uncomp_buf, expected)? {
                        return Ok(false);
                    }
                    &uncomp_buf[..expected]
                } else {
                    if src.len() != expected {
                        return Ok(false);
                    }
                    src
                };
                if *encoding == 0 {
                    // PLAIN BYTE_ARRAY
                    let mut pos = 0usize;
                    let mut rem = *num_values;
                    while rem > 0 {
                        if cur_rows == batch_size
                            && !flush_chunk(&mut values, &mut offsets, &mut cur_rows)?
                        {
                            return Ok(true);
                        }
                        let take = rem.min(batch_size - cur_rows);
                        decode_v2_plain_strings_batch(
                            payload,
                            &mut pos,
                            take,
                            &mut values,
                            &mut offsets,
                        )?;
                        cur_rows += take;
                        rem -= take;
                    }
                } else {
                    // RLE_DICTIONARY
                    if decode_rle_bp_indices(payload, *num_values, dict_offs.len(), &mut idx_buf)
                        .is_none()
                    {
                        return Err(ParquetError::Io(
                            "malformed RLE_DICTIONARY index stream".to_string(),
                        ));
                    }
                    let mut at = 0usize;
                    while at < idx_buf.len() {
                        if cur_rows == batch_size
                            && !flush_chunk(&mut values, &mut offsets, &mut cur_rows)?
                        {
                            return Ok(true);
                        }
                        let take = (idx_buf.len() - at).min(batch_size - cur_rows);
                        decode_v2_dict_strings_batch(
                            &idx_buf[at..at + take],
                            &dict_bytes,
                            &dict_offs,
                            &mut values,
                            &mut offsets,
                        )?;
                        cur_rows += take;
                        at += take;
                    }
                }
            }
        }
    }
    if !flush_chunk(&mut values, &mut offsets, &mut cur_rows)? {
        return Ok(true);
    }
    let _ = tx.send(Ok(None));
    Ok(true)
}

fn spawn_row_group_reader(
    spec: &FilePrefetch,
    rg_idx: usize,
    encoders: &rayon::ThreadPool,
) -> mpsc::Receiver<Result<Option<CompactChunk>, ParquetError>> {
    // Unbounded per-RG channel ensures the encoder worker never blocks on the
    // reader/decode/writer pipeline (no deadlock even with 1 encoder thread).
    // At most `PARQUET_PREFETCH_WINDOW` RGs are in flight at once.
    let (tx, rx) = mpsc::channel();
    let path = spec.path.clone();
    let file = Arc::clone(&spec.file);
    let metadata = spec.metadata.clone();
    let mask = spec.mask.clone();
    let vin_file_col = spec.vin_file_col;
    let vin_col = spec.vin_col;
    let year_col = spec.year_col;
    let batch_size = spec.batch_size;
    encoders.spawn(move || {
        let run = || -> Result<(), ParquetError> {
            #[cfg(unix)]
            if year_col.is_none()
                && try_stream_rg_v2_strings(
                    &file,
                    &metadata,
                    rg_idx,
                    vin_file_col,
                    batch_size.max(1),
                    &tx,
                )?
            {
                return Ok(());
            }
            let _ = (&file, vin_file_col);
            let file = File::open(&path)
                .map_err(|e| ParquetError::Io(format!("{}: {e}", path.display())))?;
            let reader = ParquetRecordBatchReaderBuilder::new_with_metadata(file, metadata)
                .with_row_groups(vec![rg_idx])
                .with_projection(mask)
                .with_batch_size(batch_size.max(1))
                .build()
                .map_err(|e| ParquetError::Io(format!("{}: {e}", path.display())))?;
            for batch in reader {
                let batch =
                    batch.map_err(|e| ParquetError::Io(format!("reading row group: {e}")))?;
                let chunk = batch_to_compact_chunk(batch, vin_col, year_col)?;
                if tx.send(Ok(Some(chunk))).is_err() {
                    return Ok(());
                }
            }
            let _ = tx.send(Ok(None));
            Ok(())
        };
        if let Err(e) = run() {
            let _ = tx.send(Err(e));
        }
    });
    rx
}

fn read_compact_inputs(
    mut input: CompactInput,
    chunk_rows: usize,
    chunks_tx: mpsc::SyncSender<Result<CompactChunk, ParquetError>>,
    encoders: &rayon::ThreadPool,
) {
    match &mut input {
        CompactInput::Text(_) => loop {
            let Some(chunk) = input.next(chunk_rows).transpose() else {
                break;
            };
            let failed = chunk.is_err();
            if chunks_tx.send(chunk).is_err() || failed {
                break;
            }
        },
        CompactInput::Parquet(iter) => loop {
            if iter.state.is_none() {
                match iter.advance_file() {
                    Ok(true) => {}
                    Ok(false) => break,
                    Err(e) => {
                        let _ = chunks_tx.send(Err(e));
                        break;
                    }
                }
            }
            let prefetch = iter
                .state
                .as_ref()
                .expect("a file is open")
                .prefetch
                .as_ref();
            if let Some(spec) = prefetch {
                let num_rgs = spec.metadata.metadata().num_row_groups();
                let mut next_rg = 0usize;
                let mut in_flight = VecDeque::with_capacity(PARQUET_PREFETCH_WINDOW);
                while next_rg < num_rgs && in_flight.len() < PARQUET_PREFETCH_WINDOW {
                    in_flight.push_back(spawn_row_group_reader(spec, next_rg, encoders));
                    next_rg += 1;
                }
                while let Some(rx) = in_flight.pop_front() {
                    loop {
                        match rx.recv() {
                            Ok(Ok(Some(chunk))) => {
                                if chunks_tx.send(Ok(chunk)).is_err() {
                                    return;
                                }
                            }
                            Ok(Ok(None)) => break,
                            Ok(Err(e)) => {
                                let _ = chunks_tx.send(Err(e));
                                return;
                            }
                            Err(_) => {
                                let _ = chunks_tx.send(Err(ParquetError::Io(
                                    "row-group reader task terminated unexpectedly".to_string(),
                                )));
                                return;
                            }
                        }
                    }
                    if next_rg < num_rgs {
                        in_flight.push_back(spawn_row_group_reader(spec, next_rg, encoders));
                        next_rg += 1;
                    }
                }
                iter.state = None;
            } else {
                let next = {
                    let st = iter.state.as_mut().expect("a file is open");
                    st.reader
                        .next()
                        .transpose()
                        .map_err(|e| ParquetError::Io(format!("reading row group: {e}")))
                        .and_then(|opt| {
                            opt.map(|batch| {
                                batch_to_compact_chunk(
                                    batch,
                                    st.decoder.vin_index(),
                                    st.decoder.year_index(),
                                )
                            })
                            .transpose()
                        })
                };
                match next {
                    Ok(Some(chunk)) => {
                        if chunks_tx.send(Ok(chunk)).is_err() {
                            break;
                        }
                    }
                    Ok(None) => iter.state = None,
                    Err(e) => {
                        let _ = chunks_tx.send(Err(e));
                        break;
                    }
                }
            }
        },
    }
}

/// One chunk of input: the VIN column as text and the caller years.
struct CompactChunk {
    vins: ArrayRef,
    years: Option<ArrayRef>,
}

enum CompactInput {
    Parquet(Box<ParquetChunkIter>),
    Text(TextLines),
}

impl CompactInput {
    /// Open `src` with the schema [`decode_parquet_to_file`] would write.
    fn open(
        src: &Path,
        opts: ParquetOpts,
        metas: &[IdMeta],
        now_micros: i64,
        chunk_rows: usize,
    ) -> Result<(Self, SchemaRef), ParquetError> {
        if is_parquet(src)? {
            let opts = ParquetOpts {
                batch_size: chunk_rows,
                dictionary: false,
                ..opts
            };
            let iter = open_chunks_impl(src, opts, now_micros, None)?;
            let schema = iter
                .out_schema
                .clone()
                .ok_or_else(|| ParquetError::Config("source expanded to no files".to_string()))?;
            return Ok((Self::Parquet(Box::new(iter)), schema));
        }
        let file =
            File::open(src).map_err(|e| ParquetError::Io(format!("{}: {e}", src.display())))?;
        let schema = Arc::new(Schema::new(vec![Field::new("vin", DataType::Utf8, true)]));
        let decoder = ArrowDecoder::with_columns_at(
            &schema,
            0,
            None,
            metas.to_vec(),
            opts.names,
            now_micros,
        )?;
        let lines = TextLines {
            file,
            buf: Vec::new(),
            pos: 0,
            eof: false,
            line: 0,
        };
        Ok((Self::Text(lines), decoder.out_schema().clone()))
    }

    fn next(&mut self, rows: usize) -> Result<Option<CompactChunk>, ParquetError> {
        match self {
            Self::Text(lines) => Ok(lines
                .next(rows)?
                .map(|vins| CompactChunk { vins, years: None })),
            Self::Parquet(iter) => {
                let Some((batch, decoder)) = iter.next_input()? else {
                    return Ok(None);
                };
                batch_to_compact_chunk(batch, decoder.vin_index(), decoder.year_index()).map(Some)
            }
        }
    }
}

/// A directory, or a file bounded by parquet's leading and trailing `PAR1`
/// magic (at least 12 bytes: header magic, 4-byte footer length, footer magic).
/// Checking both ends avoids misidentifying a text VIN file whose first VIN
/// happens to begin with `PAR1`.
fn is_parquet(src: &Path) -> Result<bool, ParquetError> {
    if src.is_dir() {
        return Ok(true);
    }
    let mut file = match File::open(src) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(ParquetError::Io(format!("{}: not found", src.display())));
        }
        Err(e) => return Err(ParquetError::Io(format!("{}: {e}", src.display()))),
    };
    let mut magic = [0u8; 4];
    match file.read_exact(&mut magic) {
        Ok(()) if &magic == b"PAR1" => {}
        Ok(()) => return Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(false),
        Err(e) => return Err(ParquetError::Io(format!("{}: {e}", src.display()))),
    }
    let len = file
        .metadata()
        .map_err(|e| ParquetError::Io(format!("{}: {e}", src.display())))?
        .len();
    if len < 12 {
        return Ok(false);
    }
    file.seek(SeekFrom::End(-4))
        .and_then(|_| file.read_exact(&mut magic))
        .map_err(|e| ParquetError::Io(format!("{}: {e}", src.display())))?;
    Ok(&magic == b"PAR1")
}

/// A text file read as one VIN per line; a `\r` before the `\n` is dropped.
struct TextLines {
    file: File,
    buf: Vec<u8>,
    pos: usize,
    eof: bool,
    /// Lines read so far.
    line: usize,
}

impl TextLines {
    /// The next `rows` lines, fewer at the end, `None` after it.
    fn next(&mut self, rows: usize) -> Result<Option<ArrayRef>, ParquetError> {
        let mut values = Vec::<u8>::with_capacity(rows * 17);
        let mut offsets = Vec::<i32>::with_capacity(rows + 1);
        offsets.push(0);
        let mut count = 0usize;
        while count < rows {
            let rest = &self.buf[self.pos..];
            if rest.len() >= 18 && rest[17] == b'\n' {
                let line = <&[u8; 17]>::try_from(&rest[..17]).expect("17 bytes");
                if crate::simd::is_clean_text_line_17(line) {
                    values.extend_from_slice(line);
                    let next_off = i32::try_from(values.len()).map_err(|_| {
                        ParquetError::Io("a text chunk exceeded 2 GiB of VIN bytes".to_string())
                    })?;
                    offsets.push(next_off);
                    count += 1;
                    self.line += 1;
                    self.pos += 18;
                    continue;
                }
            }
            let end = match memchr::memchr(b'\n', rest) {
                Some(end) => end,
                None if self.eof && rest.is_empty() => break,
                None if self.eof => rest.len(),
                None => {
                    self.fill()?;
                    continue;
                }
            };
            let line = &rest[..end];
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            if !line.is_ascii() && std::str::from_utf8(line).is_err() {
                return Err(ParquetError::Io(format!(
                    "line {} is not UTF-8",
                    self.line + 1
                )));
            }
            values.extend_from_slice(line);
            let next_off = i32::try_from(values.len()).map_err(|_| {
                ParquetError::Io("a text chunk exceeded 2 GiB of VIN bytes".to_string())
            })?;
            offsets.push(next_off);
            count += 1;
            self.line += 1;
            self.pos += (end + 1).min(rest.len());
        }
        if count == 0 {
            return Ok(None);
        }
        // SAFETY: every appended line was validated as ASCII or UTF-8 and
        // `offsets` rise monotonically from 0 to `values.len()`.
        let array = unsafe {
            arrow_array::StringArray::new_unchecked(
                arrow_buffer::OffsetBuffer::new_unchecked(offsets.into()),
                values.into(),
                None,
            )
        };
        Ok(Some(Arc::new(array) as ArrayRef))
    }

    fn fill(&mut self) -> Result<(), ParquetError> {
        self.buf.drain(..self.pos);
        self.pos = 0;
        let len = self.buf.len();
        self.buf.resize(len + (4 << 20), 0);
        let read = loop {
            match self.file.read(&mut self.buf[len..]) {
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                read => break read,
            }
        };
        let read = read.map_err(|e| ParquetError::Io(format!("reading input: {e}")))?;
        self.buf.truncate(len + read);
        self.eof = read == 0;
        Ok(())
    }
}

/// Coalescing `(is_valid << 31) | count` runs for nullable flat columns
/// (`max_def_level == 1`). Buffers the active run inline so all-valid columns
/// never allocate `runs`.
#[derive(Default)]
struct DefRuns {
    pending: u32,
    runs: Vec<u32>,
}

impl DefRuns {
    #[inline(always)]
    fn push(&mut self, valid: bool, count: usize) {
        if count == 0 {
            return;
        }
        let bit = u32::from(valid) << 31;
        let c = count as u32;
        if self.pending == 0 {
            self.pending = bit | c;
            return;
        }
        if (self.pending & 0x8000_0000) == bit {
            self.pending += c;
            return;
        }
        self.runs.push(self.pending);
        self.pending = bit | c;
    }

    #[inline(always)]
    fn push_valid_after_gap(&mut self, gap: usize) {
        if gap == 0 && (self.pending & 0x8000_0000) != 0 {
            self.pending += 1;
            return;
        }
        self.push(false, gap);
        self.push(true, 1);
    }

    #[inline]
    fn push_into_rle(&self, def: &mut DefLevelRle) {
        let total_runs = self.runs.len() + usize::from(self.pending != 0);
        if total_runs == 0 {
            return;
        }
        if self.runs.is_empty() {
            def.push_run(
                (self.pending >> 31) as u16,
                (self.pending & 0x7FFF_FFFF) as usize,
            );
            return;
        }
        // Flush `def`'s active run once, then emit interior runs directly into
        // `def.buf` (each run takes at most 6 bytes for `u32` counts < 2^31).
        let first = self.runs[0];
        def.push_run((first >> 31) as u16, (first & 0x7FFF_FFFF) as usize);
        def.finish_pending();
        let rest = &self.runs[1..];
        let max_bytes = rest.len().saturating_mul(6);
        if max_bytes > 0 {
            def.buf.reserve(max_bytes);
            // SAFETY: `count <= 0x7FFF_FFFF`, so `count << 1` encodes in at most 5 VLQ
            // bytes plus 1 value byte (6 bytes total per run).
            unsafe {
                let base = def.buf.as_mut_ptr();
                let mut dst = base.add(def.buf.len());
                for &r in rest {
                    let count = (r & 0x7FFF_FFFF) as usize;
                    let val = (r >> 31) as u8;
                    if count < 64 {
                        *dst = (count << 1) as u8;
                        *dst.add(1) = val;
                        dst = dst.add(2);
                    } else {
                        let mut n = count << 1;
                        while n >= 0x80 {
                            *dst = (n as u8) | 0x80;
                            dst = dst.add(1);
                            n >>= 7;
                        }
                        *dst = n as u8;
                        *dst.add(1) = val;
                        dst = dst.add(2);
                    }
                }
                def.buf.set_len(dst.offset_from(base) as usize);
            }
        }
        if self.pending != 0 {
            def.push_run(
                (self.pending >> 31) as u16,
                (self.pending & 0x7FFF_FFFF) as usize,
            );
        }
    }

    #[inline]
    fn for_each_row(&self, mut f: impl FnMut(bool)) {
        for &r in &self.runs {
            let valid = (r >> 31) != 0;
            let count = (r & 0x7FFF_FFFF) as usize;
            for _ in 0..count {
                f(valid);
            }
        }
        if self.pending != 0 {
            let valid = (self.pending >> 31) != 0;
            let count = (self.pending & 0x7FFF_FFFF) as usize;
            for _ in 0..count {
                f(valid);
            }
        }
    }
}

/// Direct per-column accumulator for `vehicles.parquet` that bypasses
/// `RawStringColumn`, `StringArray`, `RecordBatch`, and cross-core re-hashing
/// during `encode_columns`.
enum VehicleCol {
    /// Zero heap allocations until the first non-null value arrives.
    Empty {
        dtype: IdsDType,
        dict_eligible: bool,
        len: u32,
    },
    Utf8Dict {
        dict: DirectUtf8Dict,
        def: DefRuns,
        len: u32,
    },
    PrimDict4 {
        dict: DirectPrimDict<4>,
        def: DefRuns,
        len: u32,
    },
    PrimDict8 {
        dict: DirectPrimDict<8>,
        def: DefRuns,
        len: u32,
    },
    /// Parquet PLAIN `[len_u32_le, bytes...]` directly, used for dict-disabled
    /// columns (`Vehicle Descriptor`, id 196).
    PlainUtf8 {
        buf: Vec<u8>,
        def: DefRuns,
        non_null: usize,
        len: u32,
    },
    /// Cold overflow when a dictionary column hits entry/byte caps.
    OverflowUtf8 {
        buf: Vec<u8>,
        def: DefRuns,
        len: u32,
    },
    OverflowPrim4 {
        vals: Vec<u64>,
        def: DefRuns,
        len: u32,
    },
    OverflowPrim8 {
        vals: Vec<u64>,
        def: DefRuns,
        len: u32,
    },
}

const _: () = assert!(std::mem::size_of::<VehicleCol>() == 128);

impl VehicleCol {
    #[inline]
    fn empty(dtype: IdsDType, dict_eligible: bool) -> Self {
        Self::Empty {
            dtype,
            dict_eligible,
            len: 0,
        }
    }

    #[inline(always)]
    fn len(&self) -> usize {
        match self {
            Self::Empty { len, .. }
            | Self::Utf8Dict { len, .. }
            | Self::PrimDict4 { len, .. }
            | Self::PrimDict8 { len, .. }
            | Self::PlainUtf8 { len, .. }
            | Self::OverflowUtf8 { len, .. }
            | Self::OverflowPrim4 { len, .. }
            | Self::OverflowPrim8 { len, .. } => *len as usize,
        }
    }

    #[inline(always)]
    fn finish_rows(&mut self, rows: usize) {
        let rows_u32 = rows as u32;
        match self {
            Self::Empty { len, .. } => {
                if rows_u32 > *len {
                    *len = rows_u32;
                }
            }
            Self::Utf8Dict { def, len, .. }
            | Self::PrimDict4 { def, len, .. }
            | Self::PrimDict8 { def, len, .. }
            | Self::PlainUtf8 { def, len, .. }
            | Self::OverflowUtf8 { def, len, .. }
            | Self::OverflowPrim4 { def, len, .. }
            | Self::OverflowPrim8 { def, len, .. } => {
                if rows_u32 > *len {
                    def.push(false, (rows_u32 - *len) as usize);
                    *len = rows_u32;
                }
            }
        }
    }

    #[inline(always)]
    fn push_i32_opt(&mut self, row: usize, val: Option<i32>) {
        if let Some(v) = val {
            self.push_prim4(row, u64::from(v as u32));
        } else {
            self.finish_rows(row + 1);
        }
    }

    #[inline(always)]
    fn push_prim4(&mut self, row: usize, key: u64) {
        let row_u32 = row as u32;
        let next_len = row_u32 + 1;
        match self {
            Self::PrimDict4 { dict, def, len } => {
                if *len > row_u32 {
                    return;
                }
                def.push_valid_after_gap((row_u32 - *len) as usize);
                if dict.push(key) {
                    *len = next_len;
                } else {
                    let mut vals = dict.to_raw_vals();
                    vals.push(key);
                    let def = std::mem::take(def);
                    *self = Self::OverflowPrim4 {
                        vals,
                        def,
                        len: next_len,
                    };
                }
            }
            Self::Empty { len, .. } => {
                if *len > row_u32 {
                    return;
                }
                let mut def = DefRuns::default();
                def.push(false, row);
                def.push(true, 1);
                let mut dict = DirectPrimDict::<4>::new(VEHICLE_BATCH_ROWS, DIRECT_DICT_MAX_BYTES);
                if dict.push(key) {
                    *self = Self::PrimDict4 {
                        dict,
                        def,
                        len: next_len,
                    };
                } else {
                    *self = Self::OverflowPrim4 {
                        vals: vec![key],
                        def,
                        len: next_len,
                    };
                }
            }
            Self::OverflowPrim4 { vals, def, len } => {
                if *len > row_u32 {
                    return;
                }
                def.push_valid_after_gap((row_u32 - *len) as usize);
                vals.push(key);
                *len = next_len;
            }
            _ => unreachable!("push_prim4 on non-i32 VehicleCol"),
        }
    }

    #[cfg(test)]
    #[inline(always)]
    fn push_str(&mut self, row: usize, value: &str, hint: usize) {
        self.push_str_inner(row, value, hint, false);
    }

    #[inline(always)]
    fn push_str_inner(&mut self, row: usize, value: &str, hint: usize, immutable: bool) {
        let row_u32 = row as u32;
        let next_len = row_u32 + 1;
        match self {
            Self::Utf8Dict { dict, def, len } => {
                if *len > row_u32 {
                    return;
                }
                def.push_valid_after_gap((row_u32 - *len) as usize);
                if dict.push_inner(value.as_bytes(), immutable) {
                    *len = next_len;
                } else {
                    let mut buf = dict.to_plain_bytes();
                    let b = value.as_bytes();
                    buf.extend_from_slice(&(b.len() as u32).to_le_bytes());
                    buf.extend_from_slice(b);
                    let def = std::mem::take(def);
                    *self = Self::OverflowUtf8 {
                        buf,
                        def,
                        len: next_len,
                    };
                }
            }
            _ => self.push_str_non_dict(row, value, hint, immutable),
        }
    }

    #[inline(never)]
    fn push_str_non_dict(&mut self, row: usize, value: &str, hint: usize, immutable: bool) {
        let row_u32 = row as u32;
        let next_len = row_u32 + 1;
        match self {
            Self::PlainUtf8 {
                buf,
                def,
                non_null,
                len,
            } => {
                if *len > row_u32 {
                    return;
                }
                def.push_valid_after_gap((row_u32 - *len) as usize);
                let b = value.as_bytes();
                buf.extend_from_slice(&(b.len() as u32).to_le_bytes());
                buf.extend_from_slice(b);
                *non_null += 1;
                *len = next_len;
            }
            Self::PrimDict8 { dict, def, len } => {
                if *len > row_u32 {
                    return;
                }
                let gap = (row_u32 - *len) as usize;
                if let Some(key) = parse_prim8_key(value, false) {
                    def.push_valid_after_gap(gap);
                    if dict.push(key) {
                        *len = next_len;
                    } else {
                        let mut vals = dict.to_raw_vals();
                        vals.push(key);
                        let def = std::mem::take(def);
                        *self = Self::OverflowPrim8 {
                            vals,
                            def,
                            len: next_len,
                        };
                    }
                } else {
                    def.push(false, gap + 1);
                    *len = next_len;
                }
            }
            Self::OverflowUtf8 { buf, def, len } => {
                if *len > row_u32 {
                    return;
                }
                def.push_valid_after_gap((row_u32 - *len) as usize);
                let b = value.as_bytes();
                buf.extend_from_slice(&(b.len() as u32).to_le_bytes());
                buf.extend_from_slice(b);
                *len = next_len;
            }
            Self::OverflowPrim8 { vals, def, len } => {
                if *len > row_u32 {
                    return;
                }
                let gap = (row_u32 - *len) as usize;
                if let Some(key) = parse_prim8_key(value, false) {
                    def.push_valid_after_gap(gap);
                    vals.push(key);
                } else {
                    def.push(false, gap + 1);
                }
                *len = next_len;
            }
            Self::Empty { len, .. } => {
                if *len > row_u32 {
                    return;
                }
                self.push_str_cold(row, value, hint, immutable);
            }
            _ => self.push_str_typed_cold(row, value),
        }
    }

    #[inline(always)]
    fn push_str_typed(&mut self, row: usize, value: &str, dtype: IdsDType, hint: usize) {
        match dtype {
            IdsDType::Str => self.push_str_inner(row, value, hint, false),
            IdsDType::Int => self.push_int(row, value),
            IdsDType::Float => self.push_float(row, value),
        }
    }

    #[inline(always)]
    fn push_str_typed_imm(&mut self, row: usize, value: &str, dtype: IdsDType, hint: usize) {
        match dtype {
            IdsDType::Str => self.push_str_inner(row, value, hint, true),
            IdsDType::Int => self.push_int(row, value),
            IdsDType::Float => self.push_float(row, value),
        }
    }

    #[inline(always)]
    fn push_int(&mut self, row: usize, value: &str) {
        let row_u32 = row as u32;
        if let Ok(n) = value.parse::<i64>() {
            self.push_prim8(row, n as u64);
        } else {
            self.finish_rows((row_u32 + 1) as usize);
        }
    }

    #[inline(always)]
    fn push_float(&mut self, row: usize, value: &str) {
        let row_u32 = row as u32;
        if let Ok(n) = value.parse::<f64>() {
            self.push_prim8(row, n.to_bits());
        } else {
            self.finish_rows((row_u32 + 1) as usize);
        }
    }

    #[inline(always)]
    fn push_prim8(&mut self, row: usize, key: u64) {
        let row_u32 = row as u32;
        let next_len = row_u32 + 1;
        match self {
            Self::PrimDict8 { dict, def, len } => {
                if *len > row_u32 {
                    return;
                }
                def.push_valid_after_gap((row_u32 - *len) as usize);
                if dict.push(key) {
                    *len = next_len;
                } else {
                    let mut vals = dict.to_raw_vals();
                    vals.push(key);
                    let def = std::mem::take(def);
                    *self = Self::OverflowPrim8 {
                        vals,
                        def,
                        len: next_len,
                    };
                }
            }
            _ => self.push_prim8_non_dict(row, key),
        }
    }

    #[inline(never)]
    fn push_prim8_non_dict(&mut self, row: usize, key: u64) {
        let row_u32 = row as u32;
        let next_len = row_u32 + 1;
        match self {
            Self::OverflowPrim8 { vals, def, len } => {
                if *len > row_u32 {
                    return;
                }
                def.push_valid_after_gap((row_u32 - *len) as usize);
                vals.push(key);
                *len = next_len;
            }
            Self::Empty { len, .. } => {
                if *len > row_u32 {
                    return;
                }
                let mut def = DefRuns::default();
                def.push(false, row);
                def.push(true, 1);
                let mut dict = DirectPrimDict::<8>::new(VEHICLE_BATCH_ROWS, DIRECT_DICT_MAX_BYTES);
                if dict.push(key) {
                    *self = Self::PrimDict8 {
                        dict,
                        def,
                        len: next_len,
                    };
                } else {
                    *self = Self::OverflowPrim8 {
                        vals: vec![key],
                        def,
                        len: next_len,
                    };
                }
            }
            _ => unreachable!("push_prim8 on non-64bit VehicleCol"),
        }
    }

    #[cold]
    fn push_str_cold(&mut self, row: usize, value: &str, hint: usize, immutable: bool) {
        let Self::Empty {
            dtype,
            dict_eligible,
            ..
        } = *self
        else {
            unreachable!();
        };
        let next_len = (row as u32) + 1;
        match dtype {
            IdsDType::Str if dict_eligible => {
                let mut def = DefRuns::default();
                def.push(false, row);
                def.push(true, 1);
                let mut dict = DirectUtf8Dict::new(hint, DIRECT_DICT_MAX_BYTES);
                if dict.push_inner(value.as_bytes(), immutable) {
                    *self = Self::Utf8Dict {
                        dict,
                        def,
                        len: next_len,
                    };
                } else {
                    let b = value.as_bytes();
                    let mut buf = Vec::with_capacity(4 + b.len());
                    buf.extend_from_slice(&(b.len() as u32).to_le_bytes());
                    buf.extend_from_slice(b);
                    *self = Self::OverflowUtf8 {
                        buf,
                        def,
                        len: next_len,
                    };
                }
            }
            IdsDType::Str => {
                let mut def = DefRuns::default();
                def.push(false, row);
                def.push(true, 1);
                let b = value.as_bytes();
                let mut buf = Vec::with_capacity(hint.saturating_mul(21).max(4 + b.len()));
                buf.extend_from_slice(&(b.len() as u32).to_le_bytes());
                buf.extend_from_slice(b);
                *self = Self::PlainUtf8 {
                    buf,
                    def,
                    non_null: 1,
                    len: next_len,
                };
            }
            IdsDType::Int => self.push_int(row, value),
            IdsDType::Float => self.push_float(row, value),
        }
    }

    #[cold]
    fn push_str_typed_cold(&mut self, _row: usize, _value: &str) {
        unreachable!("unexpected VehicleCol variant for push_str");
    }

    fn to_arrow_array(&self, data_type: &DataType) -> ArrayRef {
        let len = self.len();
        match self {
            Self::Empty { .. } => arrow_array::new_null_array(data_type, len),
            Self::Utf8Dict { dict, def, .. } => {
                let plain = dict.to_plain_bytes();
                plain_utf8_to_array(&plain, def, len)
            }
            Self::PlainUtf8 { buf, def, .. } | Self::OverflowUtf8 { buf, def, .. } => {
                plain_utf8_to_array(buf, def, len)
            }
            Self::PrimDict4 { dict, def, .. } => {
                let vals = dict.to_raw_vals();
                raw_i32_to_array(&vals, def, len)
            }
            Self::OverflowPrim4 { vals, def, .. } => raw_i32_to_array(vals, def, len),
            Self::PrimDict8 { dict, def, .. } => {
                let vals = dict.to_raw_vals();
                raw_prim8_to_array(&vals, def, data_type, len)
            }
            Self::OverflowPrim8 { vals, def, .. } => raw_prim8_to_array(vals, def, data_type, len),
        }
    }
}

#[inline(always)]
fn parse_prim8_key(value: &str, is_float: bool) -> Option<u64> {
    if is_float {
        value.parse::<f64>().ok().map(f64::to_bits)
    } else {
        value.parse::<i64>().ok().map(|v| v as u64)
    }
}

fn plain_utf8_to_array(plain: &[u8], def: &DefRuns, len: usize) -> ArrayRef {
    let mut b = arrow_array::builder::StringBuilder::with_capacity(len, plain.len());
    let mut pos = 0usize;
    def.for_each_row(|valid| {
        if valid {
            let n =
                u32::from_le_bytes(plain[pos..pos + 4].try_into().expect("4-byte len")) as usize;
            pos += 4;
            let s = std::str::from_utf8(&plain[pos..pos + n]).expect("valid utf8");
            b.append_value(s);
            pos += n;
        } else {
            b.append_null();
        }
    });
    Arc::new(b.finish())
}

fn raw_i32_to_array(vals: &[u64], def: &DefRuns, len: usize) -> ArrayRef {
    let mut b = arrow_array::builder::Int32Builder::with_capacity(len);
    let mut pos = 0usize;
    def.for_each_row(|valid| {
        if valid {
            b.append_value(vals[pos] as u32 as i32);
            pos += 1;
        } else {
            b.append_null();
        }
    });
    Arc::new(b.finish())
}

fn raw_prim8_to_array(vals: &[u64], def: &DefRuns, data_type: &DataType, len: usize) -> ArrayRef {
    match data_type {
        DataType::Int64 => {
            let mut b = arrow_array::builder::Int64Builder::with_capacity(len);
            let mut pos = 0usize;
            def.for_each_row(|valid| {
                if valid {
                    b.append_value(vals[pos] as i64);
                    pos += 1;
                } else {
                    b.append_null();
                }
            });
            Arc::new(b.finish())
        }
        DataType::Float64 => {
            let mut b = arrow_array::builder::Float64Builder::with_capacity(len);
            let mut pos = 0usize;
            def.for_each_row(|valid| {
                if valid {
                    b.append_value(f64::from_bits(vals[pos]));
                    pos += 1;
                } else {
                    b.append_null();
                }
            });
            Arc::new(b.finish())
        }
        other => unreachable!("unexpected 64-bit column type: {other:?}"),
    }
}

#[derive(Clone, Copy)]
enum DirectDefaultVal {
    Null,
    Str(&'static str),
    Prim8(u64),
}

struct DirectDefaultGroup {
    valid_mask: u64,
    non_null_mask: u64,
    unique_cols: bool,
    by_bit: [u16; 64],
    entries: Box<[(u64, u16, DirectDefaultVal)]>,
}

impl DirectDefaultGroup {
    fn from_group(group: &'static crate::DefaultGroup, proj: &DirectProjection) -> Self {
        let mut entries = Vec::new();
        let mut by_bit = [u16::MAX; 64];
        let mut valid_mask = 0u64;
        let mut non_null_mask = 0u64;
        let mut unique_cols = true;
        let mut seen_cols = vec![false; proj.num_cols];
        for (i, &(_, bit)) in group.keys.iter().enumerate() {
            if bit == 0 {
                continue;
            }
            let record = &group.records[i];
            let Some((ci, dtype)) = proj.lookup(record.element_id) else {
                continue;
            };
            if seen_cols[ci] {
                unique_cols = false;
            } else {
                seen_cols[ci] = true;
            }
            let raw_val: &'static str = record.value.as_ref();
            let val = if raw_val.is_empty() {
                DirectDefaultVal::Null
            } else {
                match dtype {
                    IdsDType::Str => DirectDefaultVal::Str(raw_val),
                    IdsDType::Int => raw_val.parse::<i64>().map_or(DirectDefaultVal::Null, |n| {
                        DirectDefaultVal::Prim8(n as u64)
                    }),
                    IdsDType::Float => raw_val.parse::<f64>().map_or(DirectDefaultVal::Null, |n| {
                        DirectDefaultVal::Prim8(n.to_bits())
                    }),
                }
            };
            let ei = entries.len() as u16;
            entries.push((bit, ci as u16, val));
            valid_mask |= bit;
            if !matches!(val, DirectDefaultVal::Null) {
                non_null_mask |= bit;
            }
            if bit.is_power_of_two() {
                let b = bit.trailing_zeros() as usize;
                if by_bit[b] != u16::MAX {
                    unique_cols = false;
                } else {
                    by_bit[b] = ei;
                }
            } else {
                unique_cols = false;
            }
        }
        Self {
            valid_mask,
            non_null_mask,
            unique_cols,
            by_bit,
            entries: entries.into_boxed_slice(),
        }
    }
}

#[derive(Default)]
struct DirectDefaultCache {
    last_ptr: usize,
    last_idx: usize,
    groups: Vec<(usize, DirectDefaultGroup)>,
}

impl DirectDefaultCache {
    #[inline(always)]
    fn get<'a>(
        &'a mut self,
        group: &'static crate::DefaultGroup,
        proj: &DirectProjection,
    ) -> &'a DirectDefaultGroup {
        let ptr = std::ptr::from_ref(group) as usize;
        if self.last_ptr != ptr {
            self.load_slow(group, ptr, proj);
        }
        &self.groups[self.last_idx].1
    }

    #[cold]
    #[inline(never)]
    fn load_slow(
        &mut self,
        group: &'static crate::DefaultGroup,
        ptr: usize,
        proj: &DirectProjection,
    ) {
        if let Some(pos) = self.groups.iter().position(|&(p, _)| p == ptr) {
            self.last_ptr = ptr;
            self.last_idx = pos;
            return;
        }
        let pos = self.groups.len();
        self.groups
            .push((ptr, DirectDefaultGroup::from_group(group, proj)));
        self.last_ptr = ptr;
        self.last_idx = pos;
    }
}

/// Compact `element_id -> (col_idx, dtype)` lookup table (4 B/entry, ~800 B total).
struct DirectProjection {
    col_dtype: Box<[u32]>,
    num_cols: usize,
}

impl DirectProjection {
    fn new(proj: &ResultProjection) -> Self {
        let metas = proj.metas();
        assert!(metas.len() < (1 << 30));
        let max_id = metas
            .iter()
            .filter_map(|m| usize::try_from(m.id).ok())
            .max()
            .map_or(0, |m| m + 1);
        let mut col_dtype = vec![u32::MAX; max_id];
        for (ci, meta) in metas.iter().enumerate() {
            if proj.column_of(meta.id) == Some(ci) {
                if let Ok(id) = usize::try_from(meta.id) {
                    let tag = match meta.dtype {
                        IdsDType::Str => 0u32,
                        IdsDType::Int => 1u32,
                        IdsDType::Float => 2u32,
                    };
                    col_dtype[id] = ((ci as u32) << 2) | tag;
                }
            }
        }
        Self {
            col_dtype: col_dtype.into_boxed_slice(),
            num_cols: metas.len(),
        }
    }

    #[inline(always)]
    fn lookup(&self, element_id: i32) -> Option<(usize, IdsDType)> {
        let id = usize::try_from(element_id).ok()?;
        let packed = *self.col_dtype.get(id)?;
        if packed == u32::MAX {
            return None;
        }
        let dtype = match packed & 3 {
            0 => IdsDType::Str,
            1 => IdsDType::Int,
            _ => IdsDType::Float,
        };
        Some(((packed >> 2) as usize, dtype))
    }
}

/// Direct row-batch for `vehicles.parquet` bypassing Arrow builders and `RecordBatch`.
struct DirectVehicleBatch {
    ids: Vec<u64>,
    caller_years: Option<VehicleCol>,
    model_years: VehicleCol,
    cols: Vec<VehicleCol>,
    /// Compact 2-byte length mirror keeping duplicate-element skips in L1d.
    col_len: Vec<u16>,
    rows: usize,
}

impl DirectVehicleBatch {
    fn new(metas: &[IdMeta], has_year: bool, cap: usize) -> Self {
        let cols: Vec<VehicleCol> = metas
            .iter()
            .map(|m| VehicleCol::empty(m.dtype, m.id != 196))
            .collect();
        let col_len = vec![0u16; cols.len()];
        Self {
            ids: Vec::with_capacity(cap),
            caller_years: has_year.then(|| VehicleCol::empty(IdsDType::Int, true)),
            model_years: VehicleCol::empty(IdsDType::Int, true),
            cols,
            col_len,
            rows: 0,
        }
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn push_raw_xxx<'a>(
        col: &mut VehicleCol,
        lookup: &crate::db::LookupResolver<'a>,
        element_id: i32,
        attribute_id: &str,
        row: usize,
        dtype: IdsDType,
        hint: usize,
        arena_start: usize,
        arena_len: usize,
    ) {
        let value = crate::resolve::resolve_xxx_value(lookup, element_id, attribute_id);
        if value.is_empty() {
            col.finish_rows(row + 1);
        } else {
            let s = value.as_ref();
            let imm = (s.as_ptr() as usize).wrapping_sub(arena_start) < arena_len;
            if imm {
                col.push_str_typed_imm(row, s, dtype, hint);
            } else {
                col.push_str_typed(row, s, dtype, hint);
            }
        }
    }

    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn push_raw_defaults_fast(
        col_len_ptr: *mut u16,
        cols_ptr: *mut VehicleCol,
        cols_len: usize,
        dd: &DirectDefaultGroup,
        mut active: u64,
        row: usize,
        row_u16: u16,
        next_row_u16: u16,
        hint: usize,
    ) {
        while active != 0 {
            let b = active.trailing_zeros() as usize;
            active &= active - 1;
            let ei = dd.by_bit[b] as usize;
            debug_assert!(ei < dd.entries.len());
            // SAFETY: `DirectDefaultGroup::from_group` only sets bits in
            // `valid_mask` when writing a valid `ei < entries.len()` into
            // `by_bit[b]`, and derives `ci` from `proj.lookup`.
            let (_, ci_u16, val) = unsafe { *dd.entries.get_unchecked(ei) };
            let ci = ci_u16 as usize;
            debug_assert!(ci < cols_len);
            let col = unsafe {
                let cl = col_len_ptr.add(ci);
                if *cl > row_u16 {
                    continue;
                }
                *cl = next_row_u16;
                &mut *cols_ptr.add(ci)
            };
            match val {
                DirectDefaultVal::Null => col.finish_rows(row + 1),
                DirectDefaultVal::Str(s) => col.push_str_inner(row, s, hint, true),
                DirectDefaultVal::Prim8(k) => col.push_prim8(row, k),
            }
        }
    }

    #[cold]
    #[inline(never)]
    #[allow(clippy::too_many_arguments)]
    fn push_raw_defaults_slow(
        col_len_ptr: *mut u16,
        cols_ptr: *mut VehicleCol,
        cols_len: usize,
        dd: &DirectDefaultGroup,
        active: u64,
        row: usize,
        row_u16: u16,
        hint: usize,
    ) {
        for &(bit, ci_u16, val) in &*dd.entries {
            if active & bit == 0 {
                continue;
            }
            let ci = ci_u16 as usize;
            debug_assert!(ci < cols_len);
            // SAFETY: `DirectDefaultGroup::from_group` derives `ci` from `proj.lookup`,
            // and caller verified `proj.num_cols == cols_len`.
            unsafe {
                let cl = col_len_ptr.add(ci);
                if *cl > row_u16 {
                    continue;
                }
                *cl = row_u16 + 1;
                let col = &mut *cols_ptr.add(ci);
                match val {
                    DirectDefaultVal::Null => col.finish_rows(row + 1),
                    DirectDefaultVal::Str(s) => col.push_str_inner(row, s, hint, true),
                    DirectDefaultVal::Prim8(k) => col.push_prim8(row, k),
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[inline]
    fn push_raw<'a>(
        &mut self,
        proj: &DirectProjection,
        default_cache: &mut DirectDefaultCache,
        db: &'a Db,
        id: u64,
        caller_year: Option<i32>,
        mut raw: crate::RawResult<'a>,
        workspace: &mut crate::DecodeWorkspace<'a>,
    ) {
        let row = self.rows;
        debug_assert!(row < u16::MAX as usize);
        let row_u16 = row as u16;
        let next_row_u16 = row_u16 + 1;
        let cols_len = self.cols.len();
        assert_eq!(self.col_len.len(), cols_len);
        assert_eq!(proj.num_cols, cols_len);
        let defaults = raw.default_records();
        self.ids.push(id);
        if let Some(cy) = &mut self.caller_years {
            cy.push_i32_opt(row, caller_year);
        }
        self.model_years.push_i32_opt(row, raw.model_year);
        let lookup = db.lookup_resolver();
        let (arena_start, arena_len) = lookup.arena_bounds();
        let hint = self.ids.capacity();
        // Hoist raw pointers so neither loop reloads Vec bases per iteration.
        let col_len_ptr = self.col_len.as_mut_ptr();
        let cols_ptr = self.cols.as_mut_ptr();
        for it in &mut raw.items {
            let Some((ci, dtype)) = proj.lookup(it.element_id) else {
                continue;
            };
            debug_assert!(ci < cols_len);
            // SAFETY: `DirectProjection::lookup` guarantees `ci < proj.num_cols`,
            // and we asserted `proj.num_cols == cols_len == self.col_len.len()`.
            // `col_len` and `cols` are distinct allocations that never resize here.
            let col = unsafe {
                let cl = col_len_ptr.add(ci);
                if *cl > row_u16 {
                    continue;
                }
                *cl = next_row_u16;
                &mut *cols_ptr.add(ci)
            };
            if crate::simd::eq_bytes_3(&it.value, b"XXX") {
                Self::push_raw_xxx(
                    col,
                    &lookup,
                    it.element_id,
                    &it.attribute_id,
                    row,
                    dtype,
                    hint,
                    arena_start,
                    arena_len,
                );
            } else {
                crate::scrub_value_in_place(&mut it.value);
                if it.value.is_empty() {
                    col.finish_rows(row + 1);
                } else {
                    let s = it.value.as_ref();
                    let imm = (s.as_ptr() as usize).wrapping_sub(arena_start) < arena_len;
                    if imm {
                        col.push_str_typed_imm(row, s, dtype, hint);
                    } else {
                        col.push_str_typed(row, s, dtype, hint);
                    }
                }
            }
        }
        if let Some((group, mask)) = defaults {
            let dd = default_cache.get(group, proj);
            if dd.unique_cols {
                let active = mask & dd.non_null_mask;
                if active != 0 {
                    Self::push_raw_defaults_fast(
                        col_len_ptr,
                        cols_ptr,
                        cols_len,
                        dd,
                        active,
                        row,
                        row_u16,
                        next_row_u16,
                        hint,
                    );
                }
            } else {
                let active = mask & dd.valid_mask;
                if active != 0 {
                    Self::push_raw_defaults_slow(
                        col_len_ptr,
                        cols_ptr,
                        cols_len,
                        dd,
                        active,
                        row,
                        row_u16,
                        hint,
                    );
                }
            }
        }
        self.rows += 1;
        workspace.put_items(raw.items);
        workspace.put_str_bufs(raw.vin, raw.wmi, raw.descriptor);
    }

    fn finish_rows(&mut self) {
        let rows = self.rows;
        if let Some(cy) = &mut self.caller_years {
            cy.finish_rows(rows);
        }
        self.model_years.finish_rows(rows);
        for col in &mut self.cols {
            col.finish_rows(rows);
        }
    }

    fn column(&self, col_idx: usize) -> Option<&VehicleCol> {
        if col_idx == 0 {
            return None; // `vehicle_id` lives in `self.ids`.
        }
        let mut idx = col_idx - 1;
        if let Some(cy) = &self.caller_years {
            if idx == 0 {
                return Some(cy);
            }
            idx -= 1;
        }
        if idx == 0 {
            Some(&self.model_years)
        } else {
            Some(&self.cols[idx - 1])
        }
    }

    fn column_mut(&mut self, col_idx: usize) -> Option<&mut VehicleCol> {
        if col_idx == 0 {
            return None; // `vehicle_id` lives in `self.ids`.
        }
        let mut idx = col_idx - 1;
        if let Some(cy) = &mut self.caller_years {
            if idx == 0 {
                return Some(cy);
            }
            idx -= 1;
        }
        if idx == 0 {
            Some(&mut self.model_years)
        } else {
            Some(&mut self.cols[idx - 1])
        }
    }

    fn into_record_batch(mut self, schema: &SchemaRef) -> RecordBatch {
        self.finish_rows();
        let mut arrays: Vec<ArrayRef> = Vec::with_capacity(schema.fields().len());
        arrays.push(Arc::new(UInt64Array::from(self.ids)));
        if let Some(cy) = self.caller_years {
            arrays.push(cy.to_arrow_array(schema.field(arrays.len()).data_type()));
        }
        arrays.push(
            self.model_years
                .to_arrow_array(schema.field(arrays.len()).data_type()),
        );
        for col in self.cols {
            let dt = schema.field(arrays.len()).data_type();
            arrays.push(col.to_arrow_array(dt));
        }
        RecordBatch::try_new(schema.clone(), arrays).expect("vehicle rows match their schema")
    }
}

fn direct_col_cost(batches: &[DirectVehicleBatch], col_idx: usize) -> usize {
    if col_idx == 0 {
        return batches.iter().map(|b| b.rows * 8 + 1).sum();
    }
    let mut cost = 0usize;
    for b in batches {
        match b.column(col_idx).expect("valid col_idx") {
            VehicleCol::Empty { .. } => {}
            VehicleCol::Utf8Dict { dict, .. } => {
                cost += dict.total_non_null as usize + dict.cold.dict_buf.len() + 1;
            }
            VehicleCol::PrimDict4 { dict, .. } => {
                cost += dict.total_non_null as usize + dict.vals.len() * 4 + 1;
            }
            VehicleCol::PrimDict8 { dict, .. } => {
                cost += dict.total_non_null as usize + dict.vals.len() * 8 + 1;
            }
            VehicleCol::PlainUtf8 { buf, non_null, .. } => {
                cost += *non_null + buf.len() + 1;
            }
            VehicleCol::OverflowUtf8 { buf, .. } => cost += buf.len() + 1,
            VehicleCol::OverflowPrim4 { vals, .. } | VehicleCol::OverflowPrim8 { vals, .. } => {
                cost += vals.len() * 8 + 1;
            }
        }
    }
    cost
}

fn encode_direct_vehicle_id(
    batches: &[DirectVehicleBatch],
    total_rows: usize,
    descr: &ColumnDescPtr,
    props: &WriterProperties,
    scratch: &mut SnappyScratch,
) -> WriteResult<EncodedChunk> {
    let compression = props.compression(descr.path());
    let (data_bytes, uncomp) = if batches.len() == 1 {
        let ids = &batches[0].ids;
        #[cfg(target_endian = "little")]
        {
            // SAFETY: `&[u64]` reinterpreted as little-endian bytes for read-only slice.
            let raw =
                unsafe { std::slice::from_raw_parts(ids.as_ptr().cast::<u8>(), ids.len() * 8) };
            if compression == Compression::SNAPPY && total_rows >= 2 {
                compress_u64_snappy(raw, total_rows, scratch)
            } else {
                compress_page_slice(raw, compression, scratch)?
            }
        }
        #[cfg(not(target_endian = "little"))]
        {
            let mut buf = Vec::with_capacity(ids.len() * 8);
            for &v in ids {
                buf.extend_from_slice(&v.to_le_bytes());
            }
            compress_page_buf(buf, compression, scratch)?
        }
    } else {
        let mut buf = Vec::with_capacity(total_rows * 8);
        #[cfg(target_endian = "little")]
        {
            for b in batches {
                // SAFETY: `&[u64]` reinterpreted as little-endian bytes for read-only copy.
                let raw = unsafe {
                    std::slice::from_raw_parts(b.ids.as_ptr().cast::<u8>(), b.ids.len() * 8)
                };
                buf.extend_from_slice(raw);
            }
            if compression == Compression::SNAPPY && total_rows >= 2 {
                compress_u64_snappy(&buf, total_rows, scratch)
            } else {
                compress_page_buf(buf, compression, scratch)?
            }
        }
        #[cfg(not(target_endian = "little"))]
        {
            for b in batches {
                for &v in &b.ids {
                    buf.extend_from_slice(&v.to_le_bytes());
                }
            }
            compress_page_buf(buf, compression, scratch)?
        }
    };
    finish_plain_page(data_bytes, uncomp, total_rows, compression, descr, props)
}

#[inline]
fn append_remapped_indices(dst: &mut Vec<u16>, src: &[u16], remap: &[u16], is_identity: bool) {
    if is_identity {
        dst.extend_from_slice(src);
        return;
    }
    let n = src.len();
    dst.reserve(n);
    let base = dst.len();
    let out = dst.spare_capacity_mut();
    debug_assert!(src.iter().all(|&i| (i as usize) < remap.len()));
    for (k, &idx) in src.iter().enumerate() {
        // SAFETY: `DirectUtf8Dict`/`DirectPrimDict` guarantee every index
        // in `src` is `< dict.entries.len()`/`dict.vals.len() == remap.len()`.
        out[k].write(unsafe { *remap.get_unchecked(idx as usize) });
    }
    // SAFETY: `out[..n]` were all initialized with no intervening panics.
    unsafe { dst.set_len(base + n) };
}

#[allow(clippy::large_enum_variant)]
enum EncodeColOutcome {
    Done(EncodedChunk),
    AllNull,
    Fallback,
}

#[derive(Clone, Copy)]
struct BatchColsMut {
    ptr: *mut DirectVehicleBatch,
    len: usize,
}
// SAFETY: `encode_direct_columns` assigns each distinct `col_idx` to at most
// one Rayon task, and `column_mut(col_idx)` mutates only that disjoint
// `VehicleCol` slot (`col_idx == 0` reads immutable `ids` only). Neither
// `batches` nor any `DirectVehicleBatch::cols` Vec is resized while active.
unsafe impl Send for BatchColsMut {}
unsafe impl Sync for BatchColsMut {}

impl BatchColsMut {
    #[inline]
    fn as_slice(self) -> &'static [DirectVehicleBatch] {
        // SAFETY: used only for read-only `col_idx == 0` (`ids`) within scope.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    #[inline]
    unsafe fn col_ref<'a>(self, bi: usize, col_idx: usize) -> &'a VehicleCol {
        debug_assert!(bi < self.len);
        (*self.ptr.add(bi)).column(col_idx).expect("valid col_idx")
    }

    #[inline]
    unsafe fn col_mut<'a>(self, bi: usize, col_idx: usize) -> &'a mut VehicleCol {
        debug_assert!(bi < self.len);
        (*self.ptr.add(bi))
            .column_mut(col_idx)
            .expect("valid col_idx")
    }
}

#[allow(clippy::too_many_arguments)]
fn encode_direct_vehicle_col(
    batches: BatchColsMut,
    col_idx: usize,
    total_rows: usize,
    field: &Field,
    descr: &ColumnDescPtr,
    props: &WriterProperties,
    writer: &mut ArrowColumnWriter,
    scratch: &mut SnappyScratch,
) -> WriteResult<EncodeColOutcome> {
    if col_idx == 0 {
        return encode_direct_vehicle_id(batches.as_slice(), total_rows, descr, props, scratch)
            .map(EncodeColOutcome::Done);
    }
    let n_batches = batches.len;
    let mut ne_stack = [0usize; 8];
    let mut ne_heap: Vec<usize> = Vec::new();
    let non_empty: &[usize] = if n_batches <= ne_stack.len() {
        let mut count = 0usize;
        for bi in 0..n_batches {
            // SAFETY: distinct `col_idx` owned by this task.
            if !matches!(
                unsafe { batches.col_ref(bi, col_idx) },
                VehicleCol::Empty { .. }
            ) {
                ne_stack[count] = bi;
                count += 1;
            }
        }
        &ne_stack[..count]
    } else {
        ne_heap.reserve(n_batches);
        for bi in 0..n_batches {
            // SAFETY: distinct `col_idx` owned by this task.
            if !matches!(
                unsafe { batches.col_ref(bi, col_idx) },
                VehicleCol::Empty { .. }
            ) {
                ne_heap.push(bi);
            }
        }
        &ne_heap
    };
    if non_empty.is_empty() {
        let null_arr = arrow_array::new_null_array(field.data_type(), total_rows);
        for leaf in compute_leaves(field, &null_arr)? {
            writer.write(&leaf)?;
        }
        return Ok(EncodeColOutcome::AllNull);
    }
    // Check dict-disabled PLAIN UTF-8 (`Vehicle Descriptor`, id 196).
    if matches!(
        unsafe { batches.col_ref(non_empty[0], col_idx) },
        VehicleCol::PlainUtf8 { .. }
    ) {
        let mut plain_len = 0usize;
        for &bi in non_empty {
            if let VehicleCol::PlainUtf8 { buf, .. } = unsafe { batches.col_ref(bi, col_idx) } {
                plain_len = plain_len.saturating_add(buf.len());
            } else {
                return Ok(EncodeColOutcome::Fallback);
            }
        }
        let mut def = DefLevelRle::new(16usize.saturating_add(plain_len));
        for bi in 0..n_batches {
            match unsafe { batches.col_ref(bi, col_idx) } {
                VehicleCol::Empty { len, .. } => def.push_run(0, *len as usize),
                VehicleCol::PlainUtf8 { def: r, .. } => r.push_into_rle(&mut def),
                _ => return Ok(EncodeColOutcome::Fallback),
            }
        }
        let mut page_buf = def.finish();
        if page_buf.len().saturating_add(plain_len) > DIRECT_PLAIN_MAX_BYTES {
            return Ok(EncodeColOutcome::Fallback);
        }
        page_buf.reserve(plain_len);
        for &bi in non_empty {
            if let VehicleCol::PlainUtf8 { buf, .. } = unsafe { batches.col_ref(bi, col_idx) } {
                page_buf.extend_from_slice(buf);
            }
        }
        let compression = props.compression(descr.path());
        let (data_bytes, uncomp) = compress_page_buf(page_buf, compression, scratch)?;
        return finish_plain_page(data_bytes, uncomp, total_rows, compression, descr, props)
            .map(EncodeColOutcome::Done);
    }

    // Single non-empty dict batch: move `dict_buf` straight into `finish_dict_page` (zero clone!).
    if non_empty.len() == 1 {
        let bi = non_empty[0];
        let mut def = DefLevelRle::new(64);
        for j in 0..n_batches {
            match unsafe { batches.col_ref(j, col_idx) } {
                VehicleCol::Empty { len, .. } => def.push_run(0, *len as usize),
                VehicleCol::Utf8Dict { def: r, .. }
                | VehicleCol::PrimDict4 { def: r, .. }
                | VehicleCol::PrimDict8 { def: r, .. } => r.push_into_rle(&mut def),
                _ => return Ok(EncodeColOutcome::Fallback),
            }
        }
        // SAFETY: `col_idx` is exclusively owned by this task, and `finish_dict_page`
        // consumes the dictionary (never returns `Fallback`).
        match unsafe { batches.col_mut(bi, col_idx) } {
            VehicleCol::Utf8Dict { dict, .. } => {
                let dict_buf = std::mem::take(&mut dict.cold.dict_buf);
                return finish_dict_page(
                    dict_buf,
                    dict.cold.entries.len(),
                    def,
                    dict.total_non_null as usize,
                    &dict.indices,
                    total_rows,
                    descr,
                    props,
                    scratch,
                )
                .map(EncodeColOutcome::Done);
            }
            VehicleCol::PrimDict4 { dict, .. } => {
                let mut dict_buf = Vec::with_capacity(dict.vals.len() * 4);
                for &v in &dict.vals {
                    dict_buf.extend_from_slice(&v.to_le_bytes()[..4]);
                }
                return finish_dict_page(
                    dict_buf,
                    dict.vals.len(),
                    def,
                    dict.total_non_null as usize,
                    &dict.indices,
                    total_rows,
                    descr,
                    props,
                    scratch,
                )
                .map(EncodeColOutcome::Done);
            }
            VehicleCol::PrimDict8 { dict, .. } => {
                let mut dict_buf = Vec::with_capacity(dict.vals.len() * 8);
                for &v in &dict.vals {
                    dict_buf.extend_from_slice(&v.to_le_bytes()[..8]);
                }
                return finish_dict_page(
                    dict_buf,
                    dict.vals.len(),
                    def,
                    dict.total_non_null as usize,
                    &dict.indices,
                    total_rows,
                    descr,
                    props,
                    scratch,
                )
                .map(EncodeColOutcome::Done);
            }
            _ => return Ok(EncodeColOutcome::Fallback),
        }
    }

    // Multiple non-empty dict batches: move the first batch's dictionary directly
    // into `merged` (restoring it on overflow fallback) to avoid cloning its
    // buffers and hash table.
    match unsafe { batches.col_ref(non_empty[0], col_idx) } {
        VehicleCol::Utf8Dict { .. } => {
            if !non_empty.iter().all(|&bi| {
                matches!(
                    unsafe { batches.col_ref(bi, col_idx) },
                    VehicleCol::Utf8Dict { .. }
                )
            }) {
                return Ok(EncodeColOutcome::Fallback);
            }
            let total_nn: usize = non_empty
                .iter()
                .map(|&bi| match unsafe { batches.col_ref(bi, col_idx) } {
                    VehicleCol::Utf8Dict { dict, .. } => dict.total_non_null as usize,
                    _ => unreachable!(),
                })
                .sum();
            let first_bi = non_empty[0];
            let VehicleCol::Utf8Dict {
                dict: mut merged,
                def: first_def,
                len: first_len,
            } = std::mem::replace(
                unsafe { batches.col_mut(first_bi, col_idx) },
                VehicleCol::Empty {
                    dtype: IdsDType::Str,
                    dict_eligible: true,
                    len: 0,
                },
            )
            else {
                unreachable!()
            };
            let orig_entries_len = merged.cold.entries.len();
            let orig_buf_len = merged.cold.dict_buf.len();
            let orig_indices_len = merged.indices.len();
            let orig_total_nn = merged.total_non_null;
            merged.cold.max_dict_bytes = DIRECT_DICT_MAX_BYTES as u32;
            merged.cold.non_null_hint = total_nn.min(u32::MAX as usize) as u32;
            let extra_entries: usize = non_empty[1..]
                .iter()
                .map(|&bi| match unsafe { batches.col_ref(bi, col_idx) } {
                    VehicleCol::Utf8Dict { dict, .. } => dict.cold.entries.len(),
                    _ => unreachable!(),
                })
                .sum();
            let all_single = orig_entries_len == 1 && extra_entries == non_empty.len() - 1;
            if !all_single {
                merged.reserve_table(orig_entries_len + extra_entries);
            }
            let mut remap = Vec::new();
            for &bi in &non_empty[1..] {
                let VehicleCol::Utf8Dict { dict, .. } = (unsafe { batches.col_ref(bi, col_idx) })
                else {
                    unreachable!()
                };
                remap.clear();
                remap.reserve(dict.cold.entries.len());
                let mut is_identity = true;
                let mut overflow = false;
                for j in 0..dict.cold.entries.len() {
                    let Some(new_idx) = merged.intern_idx(dict.entry_bytes(j)) else {
                        overflow = true;
                        break;
                    };
                    is_identity &= new_idx as usize == j;
                    remap.push(new_idx);
                }
                if overflow {
                    merged.cold.entries.truncate(orig_entries_len);
                    merged.cold.dict_buf.truncate(orig_buf_len);
                    merged.indices.truncate(orig_indices_len);
                    merged.total_non_null = orig_total_nn;
                    merged.cold.slots.clear();
                    *unsafe { batches.col_mut(first_bi, col_idx) } = VehicleCol::Utf8Dict {
                        dict: merged,
                        def: first_def,
                        len: first_len,
                    };
                    return Ok(EncodeColOutcome::Fallback);
                }
                if merged.cold.entries.len() == 1 {
                    merged.total_non_null += dict.total_non_null;
                } else {
                    if merged.indices.is_empty() {
                        merged.indices = Vec::with_capacity(total_nn);
                        merged.indices.resize(merged.total_non_null as usize, 0);
                    } else {
                        merged
                            .indices
                            .reserve(total_nn.saturating_sub(merged.indices.len()));
                    }
                    if dict.indices.is_empty() {
                        merged.indices.resize(
                            merged.indices.len() + dict.total_non_null as usize,
                            remap[0],
                        );
                    } else {
                        append_remapped_indices(
                            &mut merged.indices,
                            &dict.indices,
                            &remap,
                            is_identity,
                        );
                    }
                    merged.total_non_null += dict.total_non_null;
                }
            }
            let mut def = DefLevelRle::new(total_nn / 16 + 64);
            for bi in 0..n_batches {
                if bi == first_bi {
                    first_def.push_into_rle(&mut def);
                    continue;
                }
                match unsafe { batches.col_ref(bi, col_idx) } {
                    VehicleCol::Empty { len, .. } => def.push_run(0, *len as usize),
                    VehicleCol::Utf8Dict { def: r, .. } => r.push_into_rle(&mut def),
                    _ => unreachable!(),
                }
            }
            let num_entries = merged.cold.entries.len();
            finish_dict_page(
                merged.cold.dict_buf,
                num_entries,
                def,
                merged.total_non_null as usize,
                &merged.indices,
                total_rows,
                descr,
                props,
                scratch,
            )
            .map(EncodeColOutcome::Done)
        }
        VehicleCol::PrimDict4 { .. } => merge_prim_dict_batches::<4>(
            batches, col_idx, non_empty, total_rows, descr, props, scratch,
        ),
        VehicleCol::PrimDict8 { .. } => merge_prim_dict_batches::<8>(
            batches, col_idx, non_empty, total_rows, descr, props, scratch,
        ),
        _ => Ok(EncodeColOutcome::Fallback),
    }
}

fn get_prim_dict<const W: usize>(c: &VehicleCol) -> Option<(&DirectPrimDict<W>, &DefRuns)> {
    match c {
        VehicleCol::PrimDict4 { dict, def, .. } if W == 4 => {
            // SAFETY: `W == 4` guarantees `DirectPrimDict<4>` == `DirectPrimDict<W>`.
            Some((
                unsafe { &*(dict as *const DirectPrimDict<4> as *const DirectPrimDict<W>) },
                def,
            ))
        }
        VehicleCol::PrimDict8 { dict, def, .. } if W == 8 => {
            // SAFETY: `W == 8` guarantees `DirectPrimDict<8>` == `DirectPrimDict<W>`.
            Some((
                unsafe { &*(dict as *const DirectPrimDict<8> as *const DirectPrimDict<W>) },
                def,
            ))
        }
        _ => None,
    }
}

fn get_prim_dict_mut<const W: usize>(c: &mut VehicleCol) -> Option<&mut DirectPrimDict<W>> {
    match c {
        VehicleCol::PrimDict4 { dict, .. } if W == 4 => {
            // SAFETY: `W == 4` guarantees `DirectPrimDict<4>` == `DirectPrimDict<W>`.
            Some(unsafe { &mut *(dict as *mut DirectPrimDict<4> as *mut DirectPrimDict<W>) })
        }
        VehicleCol::PrimDict8 { dict, .. } if W == 8 => {
            // SAFETY: `W == 8` guarantees `DirectPrimDict<8>` == `DirectPrimDict<W>`.
            Some(unsafe { &mut *(dict as *mut DirectPrimDict<8> as *mut DirectPrimDict<W>) })
        }
        _ => None,
    }
}

fn merge_prim_dict_batches<const W: usize>(
    batches: BatchColsMut,
    col_idx: usize,
    non_empty: &[usize],
    total_rows: usize,
    descr: &ColumnDescPtr,
    props: &WriterProperties,
    scratch: &mut SnappyScratch,
) -> WriteResult<EncodeColOutcome> {
    let mut total_nn = 0usize;
    for &bi in non_empty {
        let Some((dict, _)) = get_prim_dict::<W>(unsafe { batches.col_ref(bi, col_idx) }) else {
            return Ok(EncodeColOutcome::Fallback);
        };
        total_nn += dict.total_non_null as usize;
    }
    let first_bi = non_empty[0];
    let mut merged = {
        let dict = get_prim_dict_mut::<W>(unsafe { batches.col_mut(first_bi, col_idx) })
            .expect("checked above");
        std::mem::replace(dict, DirectPrimDict::<W>::new(0, DIRECT_DICT_MAX_BYTES))
    };
    let orig_vals_len = merged.vals.len();
    let orig_indices_len = merged.indices.len();
    let orig_total_nn = merged.total_non_null;
    merged.non_null_hint = total_nn.min(u32::MAX as usize) as u32;
    let mut remap = Vec::new();
    for &bi in &non_empty[1..] {
        let (dict, _) =
            get_prim_dict::<W>(unsafe { batches.col_ref(bi, col_idx) }).expect("checked above");
        remap.clear();
        remap.reserve(dict.vals.len());
        let mut is_identity = true;
        let mut overflow = false;
        for (j, &v) in dict.vals.iter().enumerate() {
            let Some(new_idx) = merged.intern_idx(v) else {
                overflow = true;
                break;
            };
            is_identity &= new_idx as usize == j;
            remap.push(new_idx);
        }
        if overflow {
            merged.vals.truncate(orig_vals_len);
            merged.indices.truncate(orig_indices_len);
            merged.total_non_null = orig_total_nn;
            merged.slots = None;
            if let Some(dict) =
                get_prim_dict_mut::<W>(unsafe { batches.col_mut(first_bi, col_idx) })
            {
                *dict = merged;
            }
            return Ok(EncodeColOutcome::Fallback);
        }
        if merged.vals.len() == 1 {
            merged.total_non_null += dict.total_non_null;
        } else {
            if merged.indices.is_empty() {
                merged.indices = Vec::with_capacity(total_nn);
                merged.indices.resize(merged.total_non_null as usize, 0);
            } else {
                merged
                    .indices
                    .reserve(total_nn.saturating_sub(merged.indices.len()));
            }
            if dict.indices.is_empty() {
                merged.indices.resize(
                    merged.indices.len() + dict.total_non_null as usize,
                    remap[0],
                );
            } else {
                append_remapped_indices(&mut merged.indices, &dict.indices, &remap, is_identity);
            }
            merged.total_non_null += dict.total_non_null;
        }
    }
    let mut def = DefLevelRle::new(total_nn / 16 + 64);
    for bi in 0..batches.len {
        match unsafe { batches.col_ref(bi, col_idx) } {
            VehicleCol::Empty { len, .. } => def.push_run(0, *len as usize),
            c => get_prim_dict::<W>(c)
                .expect("checked above")
                .1
                .push_into_rle(&mut def),
        }
    }
    let num_entries = merged.vals.len();
    let total_non_null = merged.total_non_null as usize;
    let indices = std::mem::take(&mut merged.indices);
    let dict_buf = merged.into_dict_bytes();
    finish_dict_page(
        dict_buf,
        num_entries,
        def,
        total_non_null,
        &indices,
        total_rows,
        descr,
        props,
        scratch,
    )
    .map(EncodeColOutcome::Done)
}

fn encode_direct_columns(
    writers: Vec<ArrowColumnWriter>,
    batches: &mut [DirectVehicleBatch],
    schema: &SchemaRef,
    parquet_schema: &SchemaDescriptor,
    props: &WriterProperties,
    encoders: &rayon::ThreadPool,
) -> Result<Vec<EncodedChunk>, ParquetError> {
    use rayon::prelude::*;
    let num_cols = writers.len();
    let total_rows: usize = batches.iter().map(|b| b.rows).sum();
    let mut active: Vec<(usize, usize, ArrowColumnWriter)> = Vec::with_capacity(num_cols);
    let mut nulls: Vec<(usize, ArrowColumnWriter)> = Vec::new();
    for (i, writer) in writers.into_iter().enumerate() {
        let cost = direct_col_cost(batches, i);
        if cost == 0 {
            nulls.push((i, writer));
        } else {
            active.push((cost, i, writer));
        }
    }
    active.sort_unstable_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let active_work: Vec<(usize, ArrowColumnWriter)> =
        active.into_iter().map(|(_, i, w)| (i, w)).collect();
    let batch_ptrs = BatchColsMut {
        ptr: batches.as_mut_ptr(),
        len: batches.len(),
    };
    let encode = |scratch: &mut SnappyScratch, (i, mut writer): (usize, ArrowColumnWriter)| {
        let descr = parquet_schema.column(i);
        let field = schema.field(i);
        match encode_direct_vehicle_col(
            batch_ptrs,
            i,
            total_rows,
            field,
            &descr,
            props,
            &mut writer,
            scratch,
        )? {
            EncodeColOutcome::Done(chunk) => return Ok((i, chunk)),
            EncodeColOutcome::AllNull => {}
            EncodeColOutcome::Fallback => {
                for bi in 0..batch_ptrs.len {
                    // SAFETY: distinct `col_idx` `i` owned by this task.
                    let arr =
                        unsafe { batch_ptrs.col_ref(bi, i) }.to_arrow_array(field.data_type());
                    for leaf in compute_leaves(field, &arr)? {
                        writer.write(&leaf)?;
                    }
                }
            }
        }
        writer.close().map(|chunk| (i, EncodedChunk::Arrow(chunk)))
    };
    type EncodedBatch = WriteResult<Vec<(usize, EncodedChunk)>>;
    let (active_res, null_res): (EncodedBatch, EncodedBatch) = encoders.install(|| {
        if nulls.is_empty() {
            (
                active_work
                    .into_par_iter()
                    .with_max_len(1)
                    .map_init(SnappyScratch::default, encode)
                    .collect(),
                Ok(Vec::new()),
            )
        } else if active_work.is_empty() {
            (
                Ok(Vec::new()),
                nulls
                    .into_par_iter()
                    .with_min_len(16)
                    .map_init(SnappyScratch::default, encode)
                    .collect(),
            )
        } else {
            rayon::join(
                || {
                    active_work
                        .into_par_iter()
                        .with_max_len(1)
                        .map_init(SnappyScratch::default, encode)
                        .collect()
                },
                || {
                    nulls
                        .into_par_iter()
                        .with_min_len(16)
                        .map_init(SnappyScratch::default, encode)
                        .collect()
                },
            )
        }
    });
    let mut ordered: Vec<Option<EncodedChunk>> = (0..num_cols).map(|_| None).collect();
    for (i, chunk) in active_res.map_err(|e| ParquetError::Io(format!("encoding column: {e}")))? {
        ordered[i] = Some(chunk);
    }
    for (i, chunk) in null_res.map_err(|e| ParquetError::Io(format!("encoding column: {e}")))? {
        ordered[i] = Some(chunk);
    }
    Ok(ordered
        .into_iter()
        .map(|chunk| chunk.expect("every column encoded"))
        .collect())
}

impl ParquetSink {
    fn write_direct_parallel(
        self,
        schema: &SchemaRef,
        batches: impl Iterator<Item = Result<DirectVehicleBatch, ParquetError>>,
        row_group: usize,
        encoders: &rayon::ThreadPool,
    ) -> Result<(usize, Written), ParquetError> {
        let io =
            |e: parquet::errors::ParquetError| ParquetError::Io(format!("writing row group: {e}"));
        let (mut file, columns) = self.writer.into_serialized_writer().map_err(io)?;
        let (mut rows, mut groups) = (0usize, 0usize);
        let mut pending: Vec<DirectVehicleBatch> = Vec::new();
        let mut batches = batches.peekable();
        while let Some(batch) = batches.next() {
            let batch = batch?;
            rows += batch.rows;
            pending.push(batch);
            let buffered: usize = pending.iter().map(|b| b.rows).sum();
            if buffered < row_group && batches.peek().is_some() {
                continue;
            }
            let writers = columns.create_column_writers(groups).map_err(io)?;
            let chunks = encode_direct_columns(
                writers,
                &mut pending,
                schema,
                file.schema_descr(),
                file.properties(),
                encoders,
            )?;
            let mut group = file.next_row_group().map_err(io)?;
            for chunk in chunks {
                chunk.append_to_row_group(&mut group).map_err(io)?;
            }
            group.close().map_err(io)?;
            pending.clear();
            groups += 1;
        }
        let tmp = &self.tmp.0;
        file.close()
            .map_err(|e| ParquetError::Io(format!("finalizing {}: {e}", tmp.display())))?;
        let written = Written::new(self.tmp, self.dst, self.destination_permissions)?;
        Ok((rows, written))
    }
}

/// The vehicle rows of a compact decode: the projection, the output schema,
/// and the rows being gathered.
struct Vehicles<'a> {
    projection: &'a ResultProjection,
    direct_proj: &'a DirectProjection,
    has_year: bool,
    pool: std::sync::Mutex<Vec<DirectVehicleBatch>>,
}

impl Vehicles<'_> {
    fn take(&self) -> DirectVehicleBatch {
        let pooled = self
            .pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop();
        pooled.unwrap_or_else(|| {
            DirectVehicleBatch::new(self.projection.metas(), self.has_year, VEHICLE_BATCH_ROWS)
        })
    }

    fn put(&self, rows: DirectVehicleBatch) {
        self.pool
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(rows);
    }

    /// Take the completed batch, returning a fresh empty batch for continued gathering.
    fn finish(&self, rows: &mut DirectVehicleBatch) -> DirectVehicleBatch {
        rows.finish_rows();
        std::mem::replace(
            rows,
            DirectVehicleBatch::new(self.projection.metas(), self.has_year, VEHICLE_BATCH_ROWS),
        )
    }

    /// Every batch still being gathered.
    fn drain(&self) -> Vec<DirectVehicleBatch> {
        let pool = std::mem::take(&mut *self.pool.lock().unwrap_or_else(|p| p.into_inner()));
        pool.into_iter()
            .filter(|rows| rows.rows > 0)
            .map(|mut rows| {
                rows.finish_rows();
                rows
            })
            .collect()
    }
}

fn compact(
    src: &Path,
    dst_dir: &Path,
    opts: ParquetOpts,
    now_micros: i64,
    chunk_rows: usize,
) -> Result<CompactRows, ParquetError> {
    let metas = resolve_columns(Db::embedded(), &opts.columns).map_err(ParquetError::Config)?;
    let compression = opts.compression.to_parquet();
    let (input, wide) = CompactInput::open(src, opts, &metas, now_micros, chunk_rows)?;
    if let Some(field) = wide.fields().iter().find(|f| f.name() == VEHICLE_ID) {
        return Err(ParquetError::Config(format!(
            "input column {:?} collides with the {VEHICLE_ID} column of a compact decode; \
             rename it",
            field.name()
        )));
    }
    let id_field = Arc::new(Field::new(VEHICLE_ID, DataType::UInt64, false));
    let vin_field = wide.field(0).clone();
    let vins_schema = Arc::new(Schema::new_with_metadata(
        vec![Arc::new(vin_field.clone()), id_field.clone()],
        wide.metadata().clone(),
    ));
    let mut fields = vec![id_field];
    fields.extend(wide.fields().iter().skip(1).cloned());
    let vehicles_schema = Arc::new(Schema::new_with_metadata(fields, wide.metadata().clone()));

    // Made first, so the checks see where the files really land.
    std::fs::create_dir_all(dst_dir)
        .map_err(|e| ParquetError::Io(format!("{}: {e}", dst_dir.display())))?;
    let vins_dst = dst_dir.join(COMPACT_VINS);
    let vehicles_dst = dst_dir.join(COMPACT_VEHICLES);
    check_dst_outside_src(src, &vins_dst)?;
    check_dst_outside_src(src, &vehicles_dst)?;
    let props = |row_group: usize| {
        WriterProperties::builder()
            .set_compression(compression)
            .set_statistics_enabled(EnabledStatistics::None)
            .set_write_batch_size(VEHICLE_BATCH_ROWS)
            .set_max_row_group_row_count(Some(row_group))
    };
    // VINs and vehicle_id are distinct: dictionaries would only be built to be dropped.
    let vins_props = props(VINS_SUB_ROW_GROUP)
        .set_column_dictionary_enabled(ColumnPath::from(vin_field.name().as_str()), false)
        .set_column_dictionary_enabled(ColumnPath::from(VEHICLE_ID), false)
        .build();
    let vins_sink = ParquetSink::with_props(vins_schema.clone(), &vins_dst, vins_props, None)?;
    // The wide layout is `[vin, year?, decoded_model_year, ..projected]`.
    let has_year = wide.fields().len() == metas.len() + 3;
    // `vehicle_id` and `Vehicle Descriptor` (id 196) have high cardinality;
    // keep dictionary encoding on the remaining repeated attribute columns.
    let mut vehicles_props =
        props(VEHICLE_ROW_GROUP).set_column_dictionary_enabled(ColumnPath::from(VEHICLE_ID), false);
    for meta in &metas {
        if meta.id == 196 {
            vehicles_props = vehicles_props
                .set_column_dictionary_enabled(ColumnPath::from(meta.name.as_str()), false);
        }
    }
    let vehicles_props = vehicles_props.build();
    let vehicles_sink =
        ParquetSink::with_props(vehicles_schema.clone(), &vehicles_dst, vehicles_props, None)?;

    let projection = ResultProjection::new(&metas);
    let direct_proj = DirectProjection::new(&projection);
    let vehicle_rows = Vehicles {
        projection: &projection,
        direct_proj: &direct_proj,
        has_year,
        pool: std::sync::Mutex::new(Vec::new()),
    };
    let use_direct_vehicles =
        matches!(compression, Compression::SNAPPY | Compression::UNCOMPRESSED);
    // As many encoders as decode workers, for both files, alive for the call.
    let encoders = rayon::ThreadPoolBuilder::new()
        .num_threads(crate::predictor::worker_count())
        .build()
        .map_err(|e| ParquetError::Io(format!("starting parquet encoders: {e}")))?;
    let encoders = &encoders;
    std::thread::scope(|scope| {
        let (chunks_tx, chunks) = mpsc::sync_channel(2);
        let reader =
            scope.spawn(move || read_compact_inputs(input, chunk_rows, chunks_tx, encoders));
        let (vins_tx, vins_rx) = mpsc::sync_channel(2);
        let vins = scope.spawn(move || {
            vins_sink.write_chunked_parallel(vins_rx.into_iter(), VINS_SUB_ROW_GROUP, encoders)
        });
        let (vehicles_tx, vehicles_rx) = mpsc::sync_channel(8);
        let vehicles = scope.spawn(move || {
            if use_direct_vehicles {
                vehicles_sink.write_direct_parallel(
                    &vehicles_schema,
                    vehicles_rx.into_iter(),
                    VEHICLE_ROW_GROUP,
                    encoders,
                )
            } else {
                let schema = vehicles_schema;
                let batches = vehicles_rx
                    .into_iter()
                    .map(|res| res.map(|b| b.into_record_batch(&schema)));
                vehicles_sink.write_parallel(batches, VEHICLE_ROW_GROUP, encoders)
            }
        });
        let feeds = Feeds {
            vins: vins_tx,
            vehicles: vehicles_tx,
        };
        let decoded = compact_chunks(chunks, &vehicle_rows, &vins_schema, now_micros, &feeds);
        // A writer that is handed the error finishes no file.
        if let Err(e) = &decoded {
            let _ = feeds.vins.send(Err(e.clone()));
            let _ = feeds.vehicles.send(Err(e.clone()));
        }
        drop(feeds);
        fn join<T>(handle: std::thread::ScopedJoinHandle<'_, T>) -> T {
            handle
                .join()
                .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
        }
        // A reader that panicked ended the input early.
        join(reader);
        let (vins, vehicles) = (join(vins), join(vehicles));
        if let Err(e) = decoded {
            // A writer that failed on its own is why the decode stopped.
            let own = [&vins, &vehicles]
                .into_iter()
                .find_map(|written| written.as_ref().err().filter(|w| **w != e));
            return Err(own.cloned().unwrap_or(e));
        }
        let (vin_rows, vins) = vins?;
        let (vehicle_rows, vehicles) = vehicles?;
        vehicles.install()?;
        vins.install()?;
        Ok(CompactRows {
            vins: vin_rows,
            vehicles: vehicle_rows,
        })
    })
}

/// The writers' inboxes.
struct Feeds {
    vins: mpsc::SyncSender<Result<RecordBatch, ParquetError>>,
    vehicles: mpsc::SyncSender<Result<DirectVehicleBatch, ParquetError>>,
}

/// Stream each chunk, sending vehicle rows as they gather and each chunk's
/// VINs with their ids once it is done.
fn compact_chunks(
    chunks: mpsc::Receiver<Result<CompactChunk, ParquetError>>,
    vehicles: &Vehicles<'_>,
    vins_schema: &SchemaRef,
    now_micros: i64,
    feeds: &Feeds,
) -> Result<(), ParquetError> {
    let stopped = || ParquetError::Io("a compact output writer stopped".to_string());
    let db = Db::embedded();
    let table = crate::result_cache::IdTable::configured_entries_capped(16_384);
    #[derive(Clone, Copy)]
    #[repr(transparent)]
    struct RawStr(*const str);
    // SAFETY: only written to disjoint slots while `vins` is alive and immutable,
    // and only dereferenced before `vins` is moved or dropped in the same iteration.
    unsafe impl Send for RawStr {}
    unsafe impl Sync for RawStr {}

    let mut inputs_buf: Vec<RawStr> = Vec::new();
    for chunk in chunks {
        let CompactChunk { vins, years } = chunk?;
        let vin_arr = vins.as_string::<i32>();
        let n = vin_arr.len();
        inputs_buf.clear();
        if vin_arr.null_count() == 0 {
            let bytes = vin_arr.values().as_slice();
            let offsets = vin_arr.value_offsets();
            assert_eq!(offsets.len(), n + 1);
            inputs_buf.reserve(n);
            let fill_chunk = |start: usize, dst: &mut [std::mem::MaybeUninit<RawStr>]| {
                // SAFETY: `StringArray` guarantees `0 <= offsets[i] <= offsets[i + 1] <= bytes.len()`
                // and every slice is valid UTF-8; `dst` starts at `start` with `start + dst.len() <= n`.
                unsafe {
                    let base = bytes.as_ptr();
                    let offs = offsets.as_ptr();
                    let mut lo = *offs.add(start) as usize;
                    for (k, slot) in dst.iter_mut().enumerate() {
                        let hi = *offs.add(start + k + 1) as usize;
                        let s = std::slice::from_raw_parts(base.add(lo), hi - lo);
                        slot.write(RawStr(std::str::from_utf8_unchecked(s)));
                        lo = hi;
                    }
                }
            };
            let spare = &mut inputs_buf.spare_capacity_mut()[..n];
            if n >= 65_536 {
                use rayon::prelude::*;
                crate::install_batch_work(|| {
                    spare
                        .par_chunks_mut(16_384)
                        .enumerate()
                        .for_each(|(ci, dst)| fill_chunk(ci * 16_384, dst));
                });
            } else {
                fill_chunk(0, spare);
            }
            // SAFETY: `spare[..n]` was completely initialized above.
            unsafe { inputs_buf.set_len(n) };
        } else {
            inputs_buf.extend(vin_arr.iter().map(|vin| RawStr(vin.unwrap_or(""))));
        }
        // SAFETY: `RawStr` is `#[repr(transparent)]` over `*const str`, and every
        // entry points into `vins` (or `""`), which stays alive and immutable
        // until after the last use of `inputs` below.
        let inputs: &[&str] =
            unsafe { std::slice::from_raw_parts(inputs_buf.as_ptr().cast::<&str>(), n) };
        let years: Option<Vec<Option<i32>>> =
            years.map(|years| years.as_primitive::<Int32Type>().iter().collect());
        let years = years.as_deref();
        let order = crate::install_batch_work(|| crate::locality_order(inputs));
        if inputs.len() >= 8_192 && crate::low_prefix_locality_ordered(inputs, order.as_deref()) {
            use rayon::prelude::*;
            use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
            const VEHICLE_DIRECT_CHUNK: usize = 8_192;
            let id_base = crate::result_cache::alloc_id_block(inputs.len() as u64);
            let ids: Vec<u64> = (id_base..id_base + inputs.len() as u64).collect();
            let current_year = crate::current_year_at(now_micros);
            let failed = AtomicBool::new(false);
            let decode_direct = |workspace: &mut crate::DecodeWorkspace<'_>,
                                 default_cache: &mut DirectDefaultCache,
                                 index: usize,
                                 batch: &mut DirectVehicleBatch| {
                let id = id_base + index as u64;
                let caller_year = crate::year_at(years, index);
                let raw = crate::decode_items_with_workspace(
                    db,
                    inputs[index],
                    now_micros,
                    current_year,
                    caller_year,
                    workspace,
                );
                batch.push_raw(
                    vehicles.direct_proj,
                    default_cache,
                    db,
                    id,
                    caller_year,
                    raw,
                    workspace,
                );
            };
            crate::install_batch_work(|| match order.as_deref() {
                Some(order) => {
                    order.par_chunks(VEHICLE_DIRECT_CHUNK).for_each_init(
                        || {
                            (
                                crate::DecodeWorkspace::default(),
                                DirectDefaultCache::default(),
                            )
                        },
                        |(workspace, default_cache), chunk| {
                            if failed.load(Relaxed) {
                                return;
                            }
                            let mut batch = DirectVehicleBatch::new(
                                vehicles.projection.metas(),
                                vehicles.has_year,
                                chunk.len(),
                            );
                            for &index in chunk {
                                decode_direct(workspace, default_cache, index as usize, &mut batch);
                            }
                            batch.finish_rows();
                            if feeds.vehicles.send(Ok(batch)).is_err() {
                                failed.store(true, Relaxed);
                            }
                        },
                    );
                }
                None => {
                    let total = inputs.len();
                    let chunk_count = total.div_ceil(VEHICLE_DIRECT_CHUNK);
                    (0..chunk_count).into_par_iter().for_each_init(
                        || {
                            (
                                crate::DecodeWorkspace::default(),
                                DirectDefaultCache::default(),
                            )
                        },
                        |(workspace, default_cache), chunk_idx| {
                            if failed.load(Relaxed) {
                                return;
                            }
                            let start = chunk_idx * VEHICLE_DIRECT_CHUNK;
                            let end = (start + VEHICLE_DIRECT_CHUNK).min(total);
                            let mut batch = DirectVehicleBatch::new(
                                vehicles.projection.metas(),
                                vehicles.has_year,
                                end - start,
                            );
                            for index in start..end {
                                decode_direct(workspace, default_cache, index, &mut batch);
                            }
                            batch.finish_rows();
                            if feeds.vehicles.send(Ok(batch)).is_err() {
                                failed.store(true, Relaxed);
                            }
                        },
                    );
                }
            });
            inputs_buf.clear();
            if failed.load(Relaxed) {
                return Err(stopped());
            }
            let batch = RecordBatch::try_new(
                vins_schema.clone(),
                vec![vins, Arc::new(UInt64Array::from(ids))],
            )
            .map_err(|e| ParquetError::Io(format!("assembling VIN rows: {e}")))?;
            feeds.vins.send(Ok(batch)).map_err(|_| stopped())?;
            continue;
        }
        use rayon::prelude::*;
        use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

        #[derive(Clone, Copy)]
        struct IdWriter(*mut u64);
        // SAFETY: `order` (or `0..inputs.len()`) visits each disjoint index once.
        unsafe impl Send for IdWriter {}
        unsafe impl Sync for IdWriter {}
        impl IdWriter {
            #[inline]
            unsafe fn write(self, index: usize, id: u64) {
                unsafe { self.0.add(index).write(id) };
            }
        }

        let total = inputs.len();
        debug_assert!(order.as_deref().is_none_or(|o| o.len() == total));
        // SAFETY: `ids` keeps `len == 0` on every early-return (`failed`) and
        // unwind path so uninitialized slots are never read or exposed.
        let mut ids = Vec::<u64>::with_capacity(total);
        let ids_writer = IdWriter(ids.as_mut_ptr());
        let order_ref = order.as_deref();
        let current_year = crate::current_year_at(now_micros);
        let failed = AtomicBool::new(false);
        let chunk_count = total.div_ceil(VEHICLE_BATCH_ROWS);
        crate::install_batch_work(|| {
            (0..chunk_count).into_par_iter().for_each_init(
                || {
                    (
                        crate::DecodeWorkspace::default(),
                        DirectDefaultCache::default(),
                    )
                },
                |(workspace, default_cache), chunk_idx| {
                    if failed.load(Relaxed) {
                        return;
                    }
                    let start = chunk_idx * VEHICLE_BATCH_ROWS;
                    let end = (start + VEHICLE_BATCH_ROWS).min(total);
                    let mut rows: Option<DirectVehicleBatch> = None;
                    for pos in start..end {
                        let index = match order_ref {
                            Some(order) => order[pos] as usize,
                            None => pos,
                        };
                        let caller_year = crate::year_at(years, index);
                        let (id, raw) = crate::decode_id_raw_cached(
                            db,
                            inputs[index],
                            now_micros,
                            current_year,
                            caller_year,
                            &table,
                            workspace,
                        );
                        // SAFETY: each `index` in `0..total` is visited once across chunks.
                        unsafe { ids_writer.write(index, id) };
                        if let Some(raw) = raw {
                            let r = rows.get_or_insert_with(|| vehicles.take());
                            r.push_raw(
                                vehicles.direct_proj,
                                default_cache,
                                db,
                                id,
                                caller_year,
                                raw,
                                workspace,
                            );
                            if r.rows >= VEHICLE_BATCH_ROWS {
                                let batch = vehicles.finish(r);
                                if feeds.vehicles.send(Ok(batch)).is_err() {
                                    failed.store(true, Relaxed);
                                    break;
                                }
                            }
                        }
                    }
                    if let Some(r) = rows {
                        vehicles.put(r);
                    }
                },
            );
        });
        inputs_buf.clear();
        if failed.load(Relaxed) {
            return Err(stopped());
        }
        // SAFETY: rayon joined all workers and `!failed`, so every chunk ran
        // to completion without early exit; since `order` (or `0..total`) is a
        // permutation of `0..total`, every slot `0..total` was initialized once.
        unsafe { ids.set_len(total) };
        let batch = RecordBatch::try_new(
            vins_schema.clone(),
            vec![vins, Arc::new(UInt64Array::from(ids))],
        )
        .map_err(|e| ParquetError::Io(format!("assembling VIN rows: {e}")))?;
        feeds.vins.send(Ok(batch)).map_err(|_| stopped())?;
    }
    for gathered in vehicles.drain() {
        feeds.vehicles.send(Ok(gathered)).map_err(|_| stopped())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    use arrow_array::{ArrayRef, Int32Array, StringArray};
    use arrow_schema::{Field, Schema};

    const MAKE: i32 = 26; // lookup  -> Utf8
    const CYLINDERS: i32 = 9; // int     -> Int64
    const DISPLACEMENT_L: i32 = 13; // decimal -> Float64

    const HONDA: &str = "1HGCM82633A004352";
    const FORD: &str = "1FTFW1ET5DFC10312";
    /// Registered WMI, undecodable descriptor — a miss that must still be a row.
    const MISS: &str = "ZZZCM82633A004352";

    fn loaded() -> bool {
        Db::try_embedded().is_some()
    }

    /// A scratch directory that cleans up after itself. The crate carries no
    /// tempfile dev-dependency and these tests need real files on disk.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new() -> Scratch {
            static N: AtomicU32 = AtomicU32::new(0);
            let dir = std::env::temp_dir().join(format!(
                "ultravin-parquet-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).expect("scratch dir");
            Scratch(dir)
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn opts(ids: &[i32]) -> ParquetOpts {
        ParquetOpts {
            columns: ids.iter().copied().map(ColumnSpec::from).collect(),
            ..ParquetOpts::default()
        }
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

    fn batch(cols: Vec<(Field, ArrayRef)>) -> RecordBatch {
        let (fields, arrays): (Vec<_>, Vec<_>) = cols.into_iter().unzip();
        RecordBatch::try_new(Arc::new(Schema::new(fields)), arrays).expect("input batch")
    }

    fn write(path: &Path, b: &RecordBatch) {
        let f = File::create(path).expect("create");
        let mut w = ArrowWriter::try_new(f, b.schema(), None).expect("writer");
        if b.num_rows() > 0 {
            w.write(b).expect("write");
        }
        w.close().expect("close");
    }

    /// Read a written file back as one batch. Every fixture here is a handful of
    /// rows in a single row group, so more than one batch means the writer did
    /// something unexpected and the test should say so.
    fn read(path: &Path) -> RecordBatch {
        let f = File::open(path).expect("open");
        let mut batches: Vec<RecordBatch> = ParquetRecordBatchReaderBuilder::try_new(f)
            .expect("footer")
            .build()
            .expect("reader")
            .collect::<Result<_, _>>()
            .expect("batches");
        assert_eq!(batches.len(), 1, "fixture should be one batch");
        batches.pop().expect("batch")
    }

    #[test]
    fn adaptive_chunks_preserve_multifile_rows_order_and_empty_parts() {
        if !loaded() {
            return;
        }
        let scratch = Scratch::new();
        let parts = scratch.join("parts");
        std::fs::create_dir(&parts).expect("parts");
        write(
            &parts.join("00-empty.parquet"),
            &batch(vec![utf8("vin", &[]), i32s("year", &[])]),
        );
        let hondas = vec![Some(HONDA); 5_000];
        let honda_years = vec![Some(2003); 5_000];
        write(
            &parts.join("01-honda.parquet"),
            &batch(vec![utf8("vin", &hondas), i32s("year", &honda_years)]),
        );
        let fords = vec![Some(FORD); 5_000];
        let ford_years = vec![Some(2013); 5_000];
        write(
            &parts.join("02-ford.parquet"),
            &batch(vec![utf8("vin", &fords), i32s("year", &ford_years)]),
        );
        let named = ParquetOpts {
            vin: Some("vin".into()),
            year: Some("year".into()),
            ..opts(&[MAKE])
        };
        let chunks: Vec<_> = open_chunks_auto_at(&parts, named, 64 << 20, 0)
            .expect("open")
            .collect::<Result<_, _>>()
            .expect("decode");
        assert!(chunks.iter().all(|batch| batch.num_rows() <= 16_384));
        let vins: Vec<_> = chunks
            .iter()
            .flat_map(|batch| {
                batch
                    .column_by_name("vin")
                    .expect("vin")
                    .as_string::<i32>()
                    .iter()
            })
            .flatten()
            .collect();
        assert_eq!(vins.len(), 10_000);
        assert!(vins[..5_000].iter().all(|vin| *vin == HONDA));
        assert!(vins[5_000..].iter().all(|vin| *vin == FORD));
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

    fn col_i64(b: &RecordBatch, name: &str) -> Vec<Option<i64>> {
        let a = b
            .column_by_name(name)
            .expect(name)
            .as_primitive::<arrow_array::types::Int64Type>();
        (0..a.len())
            .map(|i| (!a.is_null(i)).then(|| a.value(i)))
            .collect()
    }

    fn col_f64(b: &RecordBatch, name: &str) -> Vec<Option<f64>> {
        let a = b
            .column_by_name(name)
            .expect(name)
            .as_primitive::<arrow_array::types::Float64Type>();
        (0..a.len())
            .map(|i| (!a.is_null(i)).then(|| a.value(i)))
            .collect()
    }

    /// `n` columns of values that are neither VIN-shaped nor year-shaped, so
    /// autodetect walks past them — the width a real export pads a VIN with.
    fn filler(n: usize, rows: usize) -> Vec<(Field, ArrayRef)> {
        (0..n)
            .map(|i| utf8(&format!("pad{i}"), &vec![Some("filler"); rows]))
            .collect()
    }

    /// How many of the input's columns the reader will actually decode.
    fn reader_width(path: &Path, opts: &ParquetOpts) -> usize {
        use arrow_array::RecordBatchReader;
        let metas = resolve_columns(Db::embedded(), &opts.columns).expect("columns");
        let st = FileState::open(
            path,
            opts,
            &metas,
            crate::now_micros(),
            opts.batch_size.max(1),
        )
        .expect("open");
        st.reader.schema().fields().len()
    }

    fn out_names(b: &RecordBatch) -> Vec<String> {
        b.schema()
            .fields()
            .iter()
            .map(|f| f.name().clone())
            .collect()
    }

    /// The message from a rejected open. Takes the whole `Result` because
    /// `ParquetChunkIter` is not `Debug`, so `unwrap_err` is unavailable.
    fn config_err(r: Result<ParquetChunkIter, ParquetError>) -> String {
        match r {
            Err(ParquetError::Config(m)) => m,
            Err(other) => panic!("expected a Config error, got {other:?}"),
            Ok(_) => panic!("expected the open to be refused"),
        }
    }

    #[test]
    fn round_trip_projects_typed_columns_and_keeps_row_order() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("in.parquet");
        let dst = dir.join("out.parquet");
        write(
            &src,
            &batch(vec![
                utf8("vin", &[Some(HONDA), Some(MISS), None, Some(FORD)]),
                i32s("year", &[Some(2013), None, None, None]),
            ]),
        );

        let rows = decode_parquet_to_file(&src, &dst, opts(&[MAKE, CYLINDERS, DISPLACEMENT_L]))
            .expect("decode");
        assert_eq!(rows, 4);

        let out = read(&dst);
        assert_eq!(
            out.schema()
                .fields()
                .iter()
                .map(|f| (f.name().clone(), f.data_type().clone()))
                .collect::<Vec<_>>(),
            vec![
                ("vin".to_string(), DataType::Utf8),
                ("year".to_string(), DataType::Int32),
                ("decoded_model_year".to_string(), DataType::Int32),
                ("Make".to_string(), DataType::Utf8),
                ("Engine Number of Cylinders".to_string(), DataType::Int64),
                ("Displacement (L)".to_string(), DataType::Float64),
            ]
        );
        assert_eq!(out.num_rows(), 4);
        // Passthrough columns survive verbatim, nulls included.
        assert_eq!(
            col_utf8(&out, "vin"),
            vec![
                Some(HONDA.to_string()),
                Some(MISS.to_string()),
                None,
                Some(FORD.to_string())
            ]
        );
        assert_eq!(col_i32(&out, "year"), vec![Some(2013), None, None, None]);
        // Row 0's caller year (2013) overrides the VIN-derived 2003, and drops
        // its pattern match with it — that is what proves the hint got through.
        assert_eq!(
            col_i32(&out, "decoded_model_year"),
            vec![Some(2013), Some(2003), None, Some(2013)]
        );
        assert_eq!(
            col_utf8(&out, "Make"),
            vec![Some("HONDA".into()), None, None, Some("FORD".into())]
        );
        assert_eq!(
            col_i64(&out, "Engine Number of Cylinders"),
            vec![None, None, None, Some(6)]
        );
        let disp = col_f64(&out, "Displacement (L)");
        assert_eq!(disp[..3], [None, None, None]);
        assert!(
            (disp[3].expect("displacement") - 3.5).abs() < 1e-9,
            "displacement was {:?}",
            disp[3]
        );
    }

    #[test]
    fn the_vin_column_is_matched_by_name_case_insensitively() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("in.parquet");
        let dst = dir.join("out.parquet");
        // Values that would never sniff as VIN-like: only the name can find it.
        write(&src, &batch(vec![utf8("VIN", &[Some(HONDA), Some("x")])]));
        assert_eq!(
            decode_parquet_to_file(&src, &dst, opts(&[MAKE])).expect("decode"),
            2
        );
        assert_eq!(col_utf8(&read(&dst), "Make")[0].as_deref(), Some("HONDA"));
    }

    #[test]
    fn an_unnamed_vin_column_is_sniffed_and_its_rows_still_emit() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("in.parquet");
        let dst = dir.join("out.parquet");
        // No column called "vin" and no column called "year": both are found by
        // sniffing the first batch, which must then still be decoded — that
        // batch is the whole file here, so a dropped sniff batch means 0 rows.
        write(
            &src,
            &batch(vec![
                utf8("chassis_no", &[Some(HONDA), Some(FORD), Some(MISS)]),
                i32s("built", &[Some(2013), Some(2013), Some(2013)]),
                i32s("axles", &[Some(2), Some(2), Some(3)]),
            ]),
        );
        assert_eq!(
            decode_parquet_to_file(&src, &dst, opts(&[MAKE])).expect("decode"),
            3
        );
        let out = read(&dst);
        assert_eq!(
            out.schema().field(0).name(),
            "chassis_no",
            "the sniffed VIN column passes through under its own name"
        );
        assert_eq!(out.schema().field(1).name(), "built");
        // `axles` holds ints outside the model-year window, so it is not a
        // year candidate and the sniff stays unambiguous.
        assert_eq!(col_i32(&out, "decoded_model_year"), vec![Some(2013); 3]);
    }

    #[test]
    fn two_columns_named_vin_are_a_config_error() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("in.parquet");
        write(
            &src,
            &batch(vec![
                utf8("vin", &[Some(HONDA)]),
                utf8("VIN", &[Some(FORD)]),
            ]),
        );
        let err = config_err(open_chunks(&src, opts(&[MAKE])));
        assert!(err.contains("ambiguous VIN column"), "{err}");
    }

    #[test]
    fn two_sniffed_year_candidates_are_a_config_error() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("in.parquet");
        write(
            &src,
            &batch(vec![
                utf8("vin", &[Some(HONDA)]),
                i32s("built", &[Some(2013)]),
                i32s("sold", &[Some(2014)]),
            ]),
        );
        let err = config_err(open_chunks(&src, opts(&[MAKE])));
        assert!(err.contains("ambiguous caller-year column"), "{err}");
    }

    #[test]
    fn no_vin_like_column_is_a_config_error() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("in.parquet");
        write(&src, &batch(vec![utf8("notes", &[Some("hello"), None])]));
        let err = config_err(open_chunks(&src, opts(&[MAKE])));
        assert!(
            err.contains("could not autodetect a VIN-like column"),
            "{err}"
        );
    }

    #[test]
    fn explicit_column_names_skip_autodetect_entirely() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("in.parquet");
        let dst = dir.join("out.parquet");
        // Two VIN-shaped columns and two year-shaped ones: autodetect would
        // refuse both, so naming them is the only way through.
        write(
            &src,
            &batch(vec![
                utf8("primary", &[Some(HONDA)]),
                utf8("secondary", &[Some(FORD)]),
                i32s("built", &[Some(2013)]),
                i32s("sold", &[Some(2014)]),
            ]),
        );
        let named = ParquetOpts {
            vin: Some("secondary".to_string()),
            year: Some("sold".to_string()),
            ..opts(&[MAKE])
        };
        assert_eq!(
            decode_parquet_to_file(&src, &dst, named).expect("decode"),
            1
        );
        let out = read(&dst);
        assert_eq!(col_utf8(&out, "Make"), vec![Some("FORD".to_string())]);
        assert_eq!(col_i32(&out, "decoded_model_year"), vec![Some(2014)]);

        let missing = ParquetOpts {
            vin: Some("nope".to_string()),
            ..opts(&[MAKE])
        };
        let err = config_err(open_chunks(&src, missing));
        assert!(err.contains("no column named \"nope\""), "{err}");
    }

    #[test]
    fn a_directory_is_read_as_one_stream_in_sorted_order() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let parts = dir.join("parts");
        std::fs::create_dir_all(&parts).unwrap();
        // Written out of order; the reader sorts by path.
        write(
            &parts.join("b.parquet"),
            &batch(vec![utf8("vin", &[Some(FORD)])]),
        );
        write(
            &parts.join("a.parquet"),
            &batch(vec![utf8("vin", &[Some(HONDA), Some(MISS)])]),
        );
        std::fs::write(parts.join("README.txt"), b"ignored").unwrap();

        let dst = dir.join("out.parquet");
        assert_eq!(
            decode_parquet_to_file(&parts, &dst, opts(&[MAKE])).expect("decode"),
            3
        );
        assert_eq!(
            col_utf8(&read(&dst), "Make"),
            vec![Some("HONDA".to_string()), None, Some("FORD".to_string())]
        );
    }

    #[test]
    fn an_empty_input_still_writes_a_valid_empty_parquet() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("in.parquet");
        let dst = dir.join("out.parquet");
        write(&src, &batch(vec![utf8("vin", &[])]));

        assert_eq!(
            decode_parquet_to_file(&src, &dst, opts(&[MAKE])).expect("decode"),
            0
        );
        let f = File::open(&dst).unwrap();
        let schema = ParquetRecordBatchReaderBuilder::try_new(f)
            .expect("footer")
            .schema()
            .clone();
        assert_eq!(
            schema
                .fields()
                .iter()
                .map(|f| f.name().as_str())
                .collect::<Vec<_>>(),
            vec!["vin", "decoded_model_year", "Make"]
        );
    }

    #[test]
    fn an_empty_input_with_nothing_to_sniff_is_a_config_error() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("in.parquet");
        write(&src, &batch(vec![utf8("chassis_no", &[])]));
        let err = config_err(open_chunks(&src, opts(&[MAKE])));
        assert!(err.contains("from an empty file"), "{err}");
    }

    #[test]
    fn a_projected_label_colliding_with_a_passthrough_is_refused() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("in.parquet");
        write(&src, &batch(vec![utf8("Make", &[Some(HONDA)])]));
        let named = ParquetOpts {
            vin: Some("Make".to_string()),
            ..opts(&[MAKE])
        };
        let err = config_err(open_chunks(&src, named));
        assert!(err.contains("collides with a passthrough column"), "{err}");

        let src2 = dir.join("in2.parquet");
        write(
            &src2,
            &batch(vec![
                utf8("vin", &[Some(HONDA)]),
                i32s("decoded_model_year", &[Some(2013)]),
            ]),
        );
        let named = ParquetOpts {
            year: Some("decoded_model_year".to_string()),
            ..opts(&[MAKE])
        };
        let err = config_err(open_chunks(&src2, named));
        assert!(err.contains("already has a column named"), "{err}");
    }

    #[test]
    fn bad_element_ids_are_rejected_before_any_io() {
        if !loaded() {
            return;
        }
        let err = config_err(open_chunks(Path::new("/nonexistent"), opts(&[999_999])));
        assert!(err.contains("unknown element_id"), "{err}");
    }

    #[test]
    fn a_missing_source_is_an_io_error() {
        if !loaded() {
            return;
        }
        match open_chunks(Path::new("/nonexistent/x.parquet"), opts(&[MAKE])) {
            Err(ParquetError::Io(m)) => assert!(m.contains("not found"), "{m}"),
            Err(other) => panic!("expected an Io error, got {other:?}"),
            Ok(_) => panic!("expected the open to be refused"),
        }
    }

    #[test]
    fn a_destination_that_is_the_source_is_refused() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("in.parquet");
        write(&src, &batch(vec![utf8("vin", &[Some(HONDA)])]));

        match decode_parquet_to_file(&src, &src, opts(&[MAKE])) {
            Err(ParquetError::Config(m)) => {
                assert!(m.contains("is the source being decoded"), "{m}")
            }
            other => panic!("expected the write to be refused, got {other:?}"),
        }
        // Refused before opening the writer, so the input is still readable.
        assert_eq!(read(&src).num_rows(), 1);

        let parts = dir.join("parts");
        std::fs::create_dir_all(&parts).unwrap();
        write(
            &parts.join("a.parquet"),
            &batch(vec![utf8("vin", &[Some(HONDA)])]),
        );
        match decode_parquet_to_file(&parts, &parts.join("out.parquet"), opts(&[MAKE])) {
            Err(ParquetError::Config(m)) => {
                assert!(m.contains("inside the source directory"), "{m}")
            }
            other => panic!("expected the write to be refused, got {other:?}"),
        }
    }

    #[test]
    fn failed_write_preserves_existing_destination_and_removes_temporary_file() {
        let dir = Scratch::new();
        let dst = dir.join("out.parquet");
        std::fs::write(&dst, b"previous output").expect("seed destination");
        let input = batch(vec![utf8("vin", &[Some(HONDA)])]);
        let schema = input.schema();
        let batches = vec![
            Ok(input),
            Err(ParquetError::Io("injected reader failure".to_string())),
        ];

        let err = write_parquet(batches.into_iter(), schema, &dst, 1).unwrap_err();
        assert!(err.to_string().contains("injected reader failure"), "{err}");
        assert_eq!(std::fs::read(&dst).unwrap(), b"previous output");
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn failed_write_leaves_no_destination_when_none_existed() {
        let dir = Scratch::new();
        let dst = dir.join("out.parquet");
        let input = batch(vec![utf8("vin", &[Some(HONDA)])]);
        let schema = input.schema();
        let batches = vec![
            Ok(input),
            Err(ParquetError::Io("injected reader failure".to_string())),
        ];

        assert!(write_parquet(batches.into_iter(), schema, &dst, 1).is_err());
        assert!(!dst.exists());
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 0);
    }

    #[test]
    fn successful_write_atomically_replaces_existing_destination() {
        let dir = Scratch::new();
        let dst = dir.join("out.parquet");
        std::fs::write(&dst, b"previous output").expect("seed destination");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dst, std::fs::Permissions::from_mode(0o640)).unwrap();
        }
        let input = batch(vec![utf8("vin", &[Some(HONDA), Some(FORD)])]);
        let schema = input.schema();

        assert_eq!(
            write_parquet(vec![Ok(input)].into_iter(), schema, &dst, 2).unwrap(),
            2
        );
        assert_eq!(read(&dst).num_rows(), 2);
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 1);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&dst).unwrap().permissions().mode() & 0o777,
                0o640
            );
        }
    }

    #[test]
    fn rename_failure_preserves_destination_and_removes_temporary_file() {
        let dir = Scratch::new();
        let dst = dir.join("existing-directory");
        std::fs::create_dir(&dst).unwrap();
        let input = batch(vec![utf8("vin", &[Some(HONDA)])]);
        let schema = input.schema();

        let err = write_parquet(vec![Ok(input)].into_iter(), schema, &dst, 1).unwrap_err();
        assert!(
            err.to_string().contains("installing completed parquet"),
            "{err}"
        );
        assert!(dst.is_dir());
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn a_hardlink_destination_does_not_modify_the_source_inode() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("in.parquet");
        let dst = dir.join("out.parquet");
        write(&src, &batch(vec![utf8("vin", &[Some(HONDA)])]));
        std::fs::hard_link(&src, &dst).expect("hard link");

        assert_eq!(
            decode_parquet_to_file(&src, &dst, opts(&[MAKE])).unwrap(),
            1
        );
        assert_eq!(col_utf8(&read(&src), "vin"), [Some(HONDA.to_string())]);
        assert_eq!(col_utf8(&read(&dst), "Make"), [Some("HONDA".to_string())]);
    }

    #[test]
    fn files_resolving_different_columns_are_refused() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let parts = dir.join("parts");
        std::fs::create_dir_all(&parts).unwrap();
        // `b` carries a year column `a` lacks, so the two files project different
        // output shapes — zipped positionally that would write a passthrough year
        // into `decoded_model_year`.
        write(
            &parts.join("a.parquet"),
            &batch(vec![utf8("vin", &[Some(HONDA)])]),
        );
        write(
            &parts.join("b.parquet"),
            &batch(vec![
                utf8("vin", &[Some(HONDA)]),
                i32s("year", &[Some(2013)]),
            ]),
        );

        let mut iter = open_chunks(&parts, opts(&[MAKE])).expect("open");
        assert_eq!(
            iter.next_chunk()
                .expect("first file")
                .expect("a chunk")
                .num_rows(),
            1
        );
        match iter.next_chunk() {
            Err(ParquetError::Config(m)) => {
                assert!(m.contains("b.parquet"), "the offending file is named: {m}");
                assert!(m.contains("passes through"), "{m}");
            }
            other => panic!("expected the second file to be refused, got {other:?}"),
        }

        let dst = dir.join("out.parquet");
        match decode_parquet_to_file(&parts, &dst, opts(&[MAKE])) {
            Err(ParquetError::Config(m)) => assert!(m.contains("b.parquet"), "{m}"),
            other => panic!("expected the decode to be refused, got {other:?}"),
        }
    }

    #[test]
    fn a_failed_chunk_stops_the_iterator_rather_than_skipping_a_file() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let parts = dir.join("parts");
        std::fs::create_dir_all(&parts).unwrap();
        write(
            &parts.join("a.parquet"),
            &batch(vec![utf8("vin", &[Some(HONDA)])]),
        );
        std::fs::write(parts.join("b.parquet"), b"not a parquet file").unwrap();
        write(
            &parts.join("c.parquet"),
            &batch(vec![utf8("vin", &[Some(FORD)])]),
        );

        let mut iter = open_chunks(&parts, opts(&[MAKE])).expect("open");
        assert_eq!(
            iter.next_chunk()
                .expect("first file")
                .expect("a chunk")
                .num_rows(),
            1
        );
        assert!(
            iter.next_chunk().is_err(),
            "the unreadable file must be reported"
        );
        // `c` is never reached: resuming would hand back rows with a silent hole
        // where `b` should have been.
        assert!(iter.next_chunk().expect("fused").is_none());
    }

    #[test]
    fn a_dictionary_encoded_vin_column_is_autodetected() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("in.parquet");
        let dst = dir.join("out.parquet");
        // What pandas writes for a categorical column. The name is unknown, so
        // only the sniffer can find it — and the sniffer skips non-text columns.
        let dict: arrow_array::DictionaryArray<arrow_array::types::Int32Type> =
            [HONDA, FORD, HONDA].into_iter().collect();
        write(
            &src,
            &batch(vec![(
                Field::new("chassis_no", dict.data_type().clone(), true),
                Arc::new(dict) as ArrayRef,
            )]),
        );
        assert_eq!(
            decode_parquet_to_file(&src, &dst, opts(&[MAKE])).expect("decode"),
            3
        );
        assert_eq!(
            col_utf8(&read(&dst), "Make"),
            vec![
                Some("HONDA".to_string()),
                Some("FORD".to_string()),
                Some("HONDA".to_string())
            ]
        );
    }

    #[test]
    fn a_vin_column_that_is_not_text_is_refused() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("in.parquet");
        write(
            &src,
            &batch(vec![utf8("vin", &[Some(HONDA)]), i32s("axles", &[Some(2)])]),
        );
        let named = ParquetOpts {
            vin: Some("axles".to_string()),
            ..opts(&[MAKE])
        };
        let err = config_err(open_chunks(&src, named));
        assert!(err.contains("holds Int32, not text"), "{err}");
    }

    #[test]
    fn one_column_cannot_be_both_the_vin_and_the_year() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("in.parquet");
        write(&src, &batch(vec![utf8("c", &[Some(HONDA)])]));
        let named = ParquetOpts {
            vin: Some("c".to_string()),
            year: Some("c".to_string()),
            ..opts(&[MAKE])
        };
        let err = config_err(open_chunks(&src, named));
        assert!(err.contains("both the VIN and the caller-year"), "{err}");
    }

    #[test]
    fn chunks_stream_at_batch_size_and_cover_every_row() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("in.parquet");
        let vins: Vec<Option<&str>> = vec![Some(HONDA); 5];
        write(&src, &batch(vec![utf8("vin", &vins)]));

        let chunked = ParquetOpts {
            batch_size: 2,
            ..opts(&[MAKE])
        };
        let iter = open_chunks(&src, chunked).expect("open");
        assert!(
            iter.out_schema.is_some(),
            "schema known before the first chunk"
        );
        let sizes: Vec<usize> = iter.map(|b| b.expect("chunk").num_rows()).collect();
        assert_eq!(sizes, vec![2, 2, 1]);
    }

    #[test]
    fn a_wide_file_decodes_only_the_named_columns() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("in.parquet");
        let dst = dir.join("out.parquet");
        let mut cols = filler(30, 2);
        cols.insert(4, utf8("chassis_no", &[Some(HONDA), Some(FORD)]));
        cols.insert(25, i32s("built", &[Some(2013), None]));
        write(&src, &batch(cols));

        let named = ParquetOpts {
            vin: Some("chassis_no".to_string()),
            year: Some("built".to_string()),
            ..opts(&[MAKE])
        };
        assert_eq!(reader_width(&src, &named), 2, "32 columns in, 2 read");
        assert_eq!(
            decode_parquet_to_file(&src, &dst, named).expect("decode"),
            2
        );

        let out = read(&dst);
        assert_eq!(
            out_names(&out),
            ["chassis_no", "built", "decoded_model_year", "Make"].map(String::from)
        );
        assert_eq!(
            col_utf8(&out, "chassis_no"),
            vec![Some(HONDA.to_string()), Some(FORD.to_string())]
        );
        assert_eq!(col_i32(&out, "built"), vec![Some(2013), None]);
        assert_eq!(
            col_i32(&out, "decoded_model_year"),
            vec![Some(2013), Some(2013)]
        );
        assert_eq!(
            col_utf8(&out, "Make"),
            vec![Some("HONDA".to_string()), Some("FORD".to_string())]
        );
    }

    #[test]
    fn a_wide_file_autodetects_across_the_filler_columns() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("in.parquet");
        let dst = dir.join("out.parquet");
        // Neither name resolves, so both columns come out of the sniffer — which
        // reads the full width, then hands the decode a projected reader.
        let mut cols = filler(30, 2);
        cols.insert(4, utf8("chassis_no", &[Some(HONDA), Some(FORD)]));
        cols.insert(25, i32s("built", &[Some(2013), Some(2014)]));
        write(&src, &batch(cols));

        assert_eq!(
            reader_width(&src, &opts(&[MAKE])),
            2,
            "32 columns in, 2 read"
        );
        assert_eq!(
            decode_parquet_to_file(&src, &dst, opts(&[MAKE])).expect("decode"),
            2
        );

        let out = read(&dst);
        assert_eq!(
            out_names(&out),
            ["chassis_no", "built", "decoded_model_year", "Make"].map(String::from)
        );
        assert_eq!(
            col_i32(&out, "decoded_model_year"),
            vec![Some(2013), Some(2014)]
        );
        assert_eq!(
            col_utf8(&out, "Make"),
            vec![Some("HONDA".to_string()), Some("FORD".to_string())]
        );
    }

    #[test]
    fn a_year_column_ahead_of_the_vin_column_keeps_both_straight() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("in.parquet");
        let dst = dir.join("out.parquet");
        // File order is year-then-VIN, so the projection renumbers them the other
        // way round from the usual fixture.
        let mut cols = filler(30, 2);
        cols.insert(2, i32s("built", &[Some(2013), Some(2014)]));
        cols.insert(28, utf8("chassis_no", &[Some(HONDA), Some(FORD)]));
        write(&src, &batch(cols));

        let named = ParquetOpts {
            vin: Some("chassis_no".to_string()),
            year: Some("built".to_string()),
            ..opts(&[MAKE])
        };
        assert_eq!(
            decode_parquet_to_file(&src, &dst, named).expect("decode"),
            2
        );

        let out = read(&dst);
        assert_eq!(
            col_utf8(&out, "chassis_no"),
            vec![Some(HONDA.to_string()), Some(FORD.to_string())]
        );
        assert_eq!(col_i32(&out, "built"), vec![Some(2013), Some(2014)]);
        assert_eq!(
            col_utf8(&out, "Make"),
            vec![Some("HONDA".to_string()), Some("FORD".to_string())]
        );
    }

    #[test]
    fn a_wide_file_without_a_year_column_reads_the_vin_alone() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("in.parquet");
        let dst = dir.join("out.parquet");
        let mut cols = filler(30, 3);
        cols.insert(
            17,
            utf8("chassis_no", &[Some(HONDA), Some(MISS), Some(FORD)]),
        );
        write(&src, &batch(cols));

        assert_eq!(reader_width(&src, &opts(&[MAKE])), 1, "no year to read");
        assert_eq!(
            decode_parquet_to_file(&src, &dst, opts(&[MAKE])).expect("decode"),
            3
        );

        let out = read(&dst);
        assert_eq!(
            out_names(&out),
            ["chassis_no", "decoded_model_year", "Make"].map(String::from)
        );
        assert_eq!(
            col_i32(&out, "decoded_model_year"),
            vec![Some(2003), Some(2003), Some(2013)]
        );
        assert_eq!(
            col_utf8(&out, "Make"),
            vec![Some("HONDA".to_string()), None, Some("FORD".to_string())]
        );
    }

    const NOW: i64 = 1_788_220_800_000_000;

    fn read_all(path: &Path) -> RecordBatch {
        let f = File::open(path).expect("open");
        let reader = ParquetRecordBatchReaderBuilder::try_new(f)
            .expect("footer")
            .build()
            .expect("reader");
        let schema = reader.schema();
        let batches: Vec<RecordBatch> = reader.collect::<Result<_, _>>().expect("batches");
        arrow_select::concat::concat_batches(&schema, &batches).expect("concat")
    }

    /// `src` decoded the wide way, at [`NOW`], into `dst`.
    fn wide(src: &Path, dst: &Path, opts: ParquetOpts) -> RecordBatch {
        let iter = open_chunks_at(src, opts, NOW).expect("open");
        let schema = iter.out_schema.clone().expect("schema");
        write_parquet(iter, schema, dst, 65_536).expect("wide decode");
        read_all(dst)
    }

    /// Join the compact pair in `dir` and check it is `wide`, row for row and
    /// column for column; returns the vehicle rows.
    fn assert_joins_to(dir: &Path, wide: &RecordBatch) -> usize {
        use arrow_array::types::UInt64Type;
        let vins = read_all(&dir.join(COMPACT_VINS));
        let vehicles = read_all(&dir.join(COMPACT_VEHICLES));
        assert_eq!(vins.num_rows(), wide.num_rows());
        assert_eq!(vins.num_columns(), 2);
        assert_eq!(vins.schema().field(0), wide.schema().field(0));
        assert_eq!(vins.column(0), wide.column(0), "the VINs as given");
        let ids = vehicles
            .column_by_name(VEHICLE_ID)
            .expect("vehicle ids")
            .as_primitive::<UInt64Type>();
        let mut row_of = std::collections::HashMap::new();
        for (row, &id) in ids.values().iter().enumerate() {
            assert!(row_of.insert(id, row as u64).is_none(), "id {id} twice");
        }
        let vin_ids = vins.column(1).as_primitive::<UInt64Type>();
        let rows: arrow_array::UInt64Array = vin_ids.values().iter().map(|id| row_of[id]).collect();
        let referenced: std::collections::HashSet<_> = vin_ids.values().iter().collect();
        assert_eq!(referenced.len(), row_of.len(), "every vehicle row is used");
        assert_eq!(vehicles.num_columns(), wide.num_columns());
        assert_eq!(vehicles.schema().metadata(), wide.schema().metadata());
        for (column, field) in wide.columns().iter().zip(wide.schema().fields()).skip(1) {
            let (at, vehicle_field) = vehicles
                .schema()
                .column_with_name(field.name())
                .map(|(at, f)| (at, f.clone()))
                .unwrap_or_else(|| panic!("{}", field.name()));
            assert_eq!(&vehicle_field, field.as_ref());
            let joined = arrow_select::take::take(vehicles.column(at), &rows, None).expect("take");
            assert_eq!(&joined, column, "{}", field.name());
        }
        vehicles.num_rows()
    }

    /// `vin` with position 9 set to its check digit, when it can have one.
    fn with_check_digit(vin: &str) -> Option<String> {
        let digit = crate::checkdigit::check_digit_with_flag(vin, false).filter(|&d| d != '?')?;
        let mut bytes = vin.as_bytes().to_vec();
        bytes[8] = digit as u8;
        String::from_utf8(bytes).ok()
    }

    /// Clean VINs, the cover's and two common ones, each with serial siblings
    /// (which share its vehicle), a wrong check digit, lowercase and padded,
    /// cut short, and raw; then garbage and nulls; all of it twice, so later
    /// rows find vehicles earlier ones decoded. A seed's rows share a caller
    /// year, cycling through none, plausible ones and one out of range.
    fn mixed_corpus() -> (Vec<Option<String>>, Vec<Option<i32>>) {
        let (mut vins, mut years) = (Vec::new(), Vec::new());
        let db = Db::embedded();
        let common = [
            HONDA,
            FORD,
            "5YJ3E1EA7KF317000",
            "5YJSA1E26HF000337",
            "5UXWX7C5XBA123456",
            "3C6TRVAG6JE100000",
            "1M8GDM9AXKP042788",
            "JH4KA8260MC000000",
            "1FMAA50A91A111111",
            "4P1CT02S91A001458",
        ];
        let mut seeds: Vec<_> = common.map(str::to_owned).into();
        let filter = crate::Filter::default();
        let year = crate::current_year_at(NOW);
        seeds.extend(crate::generate(db, 150, 7, &filter, NOW, year));
        seeds.extend(db.cover().into_iter().filter(|s| s.len() == 17).take(150));
        for (k, seed) in seeds.into_iter().enumerate() {
            let start = vins.len();
            vins.push(Some(seed.clone()));
            if let Some(clean) = with_check_digit(&seed) {
                let siblings = if k < common.len() { 60 } else { 4 };
                for step in 1..=siblings {
                    let mut sibling = clean.clone().into_bytes();
                    let serial = (10_000 + step * 7_919 % 90_000).to_string();
                    for (c, digit) in sibling[12..].iter_mut().zip(serial.bytes()) {
                        if c.is_ascii_digit() {
                            *c = digit;
                        }
                    }
                    let sibling = String::from_utf8(sibling).expect("ASCII");
                    vins.extend(with_check_digit(&sibling).map(Some));
                }
                let mut wrong = clean.clone().into_bytes();
                wrong[8] = if wrong[8] == b'1' { b'2' } else { b'1' };
                vins.push(Some(String::from_utf8(wrong).expect("ASCII")));
                vins.push(Some(format!("  {}\t", clean.to_ascii_lowercase())));
                vins.push(Some(clean[..11].to_string()));
                vins.push(Some(clean));
            }
            let year = [None, Some(2003), None, None, Some(2015), Some(1979)][k % 6];
            years.resize(vins.len(), year);
            debug_assert_eq!(years.len() - start, vins.len() - start);
        }
        for garbage in [
            None,
            Some(""),
            Some("INVALID"),
            Some("1HGCM82633A00435Ł"),
            Some("1HGCM82633A0043521"),
        ] {
            vins.push(garbage.map(str::to_owned));
            years.push(None);
        }
        (vins.iter().chain(&vins).cloned().collect(), years.repeat(2))
    }

    fn write_corpus(path: &Path, vins: &[Option<String>], years: Option<&[Option<i32>]>) {
        let vins: Vec<Option<&str>> = vins.iter().map(Option::as_deref).collect();
        let mut cols = vec![utf8("vin", &vins)];
        cols.extend(years.map(|years| i32s("year", years)));
        write(path, &batch(cols));
    }

    #[test]
    fn the_compact_pair_joins_back_to_the_wide_output() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("in.parquet");
        let (vins, years) = mixed_corpus();
        write_corpus(&src, &vins, Some(&years));
        let all = ParquetOpts {
            columns: crate::all_public_ids(Db::embedded())
                .into_iter()
                .map(ColumnSpec::Id)
                .collect(),
            ..ParquetOpts::default()
        };
        let expected = wide(&src, &dir.join("wide.parquet"), all.clone());
        // One chunk, then short ones: several streams, the last partial.
        for chunk_rows in [COMPACT_CHUNK_ROWS, 1_000] {
            let out = dir.join(&format!("out-{chunk_rows}"));
            let rows = compact(&src, &out, all.clone(), NOW, chunk_rows).expect("compact");
            assert_eq!(rows.vins, vins.len());
            assert_eq!(assert_joins_to(&out, &expected), rows.vehicles);
            // How many repeats share a row depends on the worker count (the
            // cache admits by what each worker has seen); that some do does not.
            assert!(rows.vehicles < rows.vins, "repeats share: {rows:?}");
        }

        // Ids name the column the projection asks for, under either naming.
        let named = ParquetOpts {
            names: ColumnNames::Id,
            ..opts(&[MAKE, CYLINDERS, DISPLACEMENT_L])
        };
        let expected = wide(&src, &dir.join("wide-ids.parquet"), named.clone());
        decode_compact_at(&src, &dir.join("ids"), named, NOW).expect("compact");
        assert_joins_to(&dir.join("ids"), &expected);
    }

    #[test]
    fn a_text_file_is_one_vin_per_line() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let lines = [
            HONDA,
            "",
            " 1hgcm82633a004352",
            FORD,
            MISS,
            HONDA,
            "not a vin",
            FORD,
        ];
        let src = dir.join("in.txt");
        std::fs::write(&src, format!("{}\r\n{}", lines[..7].join("\n"), lines[7])).unwrap();
        let parquet = dir.join("in.parquet");
        let vins: Vec<_> = lines.iter().map(|line| Some(line.to_string())).collect();
        write_corpus(&parquet, &vins, None);
        let expected = wide(
            &parquet,
            &dir.join("wide.parquet"),
            opts(&[MAKE, CYLINDERS]),
        );
        // Three-line chunks split the file mid-buffer, and the last is short.
        let rows =
            compact(&src, &dir.join("out"), opts(&[MAKE, CYLINDERS]), NOW, 3).expect("compact");
        assert_eq!(rows.vins, lines.len());
        assert_joins_to(&dir.join("out"), &expected);

        // A trailing newline ends the last line; it does not start another.
        std::fs::write(&src, format!("{HONDA}\n{FORD}\n")).unwrap();
        let rows = decode_compact_at(&src, &dir.join("out"), opts(&[MAKE]), NOW).expect("compact");
        assert_eq!(rows.vins, 2);
        // An empty file is two empty files with the full schemas.
        std::fs::write(&src, "").unwrap();
        let rows = decode_compact_at(&src, &dir.join("out"), opts(&[MAKE]), NOW).expect("compact");
        assert_eq!(
            rows,
            CompactRows {
                vins: 0,
                vehicles: 0
            }
        );
        assert_eq!(
            out_names(&read_all(&dir.join("out").join(COMPACT_VINS))),
            ["vin", VEHICLE_ID]
        );
        assert_eq!(
            out_names(&read_all(&dir.join("out").join(COMPACT_VEHICLES))),
            [VEHICLE_ID, "decoded_model_year", "Make"]
        );
    }

    /// Rows `start..start + rows` of a table with text, numbers and nulls in
    /// a pattern that does not repeat with the row count, plus a struct column
    /// (two leaves) when `nested`.
    fn varied(start: usize, rows: usize, nested: bool) -> RecordBatch {
        use arrow_array::{Float64Array, Int64Array, StructArray};
        let at = |row: usize| start + row;
        let text: StringArray = (0..rows)
            .map(|r| (at(r) % 7 != 3).then(|| format!("value-{}", at(r) * 31 % 997)))
            .collect();
        let ints: Int64Array = (0..rows)
            .map(|r| (at(r) % 5 != 0).then_some((at(r) % 13) as i64))
            .collect();
        let floats: Float64Array = (0..rows).map(|r| Some(at(r) as f64 / 8.0)).collect();
        let mut fields = vec![
            Field::new("text", DataType::Utf8, true),
            Field::new("ints", DataType::Int64, true),
            Field::new("floats", DataType::Float64, true),
        ];
        let mut columns: Vec<ArrayRef> =
            vec![Arc::new(text), Arc::new(ints), Arc::new(floats.clone())];
        if nested {
            let parts = StructArray::from(vec![
                (
                    Arc::new(Field::new("a", DataType::Utf8, true)),
                    columns[0].clone(),
                ),
                (
                    Arc::new(Field::new("b", DataType::Float64, true)),
                    Arc::new(floats) as ArrayRef,
                ),
            ]);
            fields.push(Field::new("parts", parts.data_type().clone(), true));
            columns.push(Arc::new(parts));
        }
        RecordBatch::try_new(Arc::new(Schema::new(fields)), columns).expect("batch")
    }

    #[test]
    fn row_groups_write_the_bytes_arrow_writer_does() {
        let scratch = Scratch::new();
        // Batches that fill, straddle and overrun 4,096-row groups, with a
        // flush after some of them (what an adaptive sink does after each).
        let plan = [
            (1_000, false),
            (5_000, true),
            (3, false),
            (4_096, false),
            (9_999, true),
            (0, true),
            (700, false),
        ];
        for nested in [false, true] {
            let batches: Vec<(RecordBatch, bool)> = plan
                .iter()
                .scan(0, |start, &(rows, flush)| {
                    let batch = varied(*start, rows, nested);
                    *start += rows;
                    Some((batch, flush))
                })
                .collect();
            let schema = batches[0].0.schema();
            let props = || {
                WriterProperties::builder()
                    .set_compression(Compression::SNAPPY)
                    .set_max_row_group_row_count(Some(4_096))
                    .set_data_page_row_count_limit(1_500)
                    .build()
            };
            let expected = scratch.join("arrow_writer.parquet");
            let mut writer = ArrowWriter::try_new(
                File::create(&expected).unwrap(),
                schema.clone(),
                Some(props()),
            )
            .unwrap();
            for (batch, flush) in &batches {
                writer.write(batch).unwrap();
                if *flush {
                    writer.flush().unwrap();
                }
            }
            writer.close().unwrap();
            let got = scratch.join("row_groups.parquet");
            let writer =
                ArrowWriter::try_new(File::create(&got).unwrap(), schema, Some(props())).unwrap();
            let (mut file, factory) = writer.into_serialized_writer().unwrap();
            let max_rows = file
                .properties()
                .max_row_group_row_count()
                .unwrap_or(usize::MAX);
            std::thread::scope(|scope| {
                let (tx, rx) = mpsc::sync_channel::<Vec<ArrowColumnChunk>>(1);
                let handle = scope.spawn(move || -> WriteResult<()> {
                    for chunks in rx {
                        let mut group = file.next_row_group()?;
                        for chunk in chunks {
                            chunk.append_to_row_group(&mut group)?;
                        }
                        group.close()?;
                    }
                    file.close().map(drop)
                });
                let mut groups = RowGroups::new(factory, max_rows, tx);
                for (batch, flush) in &batches {
                    groups.write(batch).unwrap();
                    if *flush {
                        groups.flush().unwrap();
                    }
                }
                groups.flush().unwrap();
                drop(groups);
                handle.join().unwrap().unwrap();
            });
            let (expected, got) = (
                std::fs::read(expected).unwrap(),
                std::fs::read(got).unwrap(),
            );
            assert!(expected == got, "nested: {nested}");
        }
    }

    #[test]
    fn a_failed_compact_decode_replaces_neither_file() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let out = dir.join("out");
        let src = dir.join("in.txt");
        std::fs::write(&src, format!("{HONDA}\n{FORD}\n")).unwrap();
        decode_compact_at(&src, &out, opts(&[MAKE]), NOW).expect("compact");
        let before = |name: &str| std::fs::read(out.join(name)).unwrap();
        let (vins, vehicles) = (before(COMPACT_VINS), before(COMPACT_VEHICLES));
        // The second chunk holds a line that is not UTF-8.
        std::fs::write(
            &src,
            [HONDA.as_bytes(), b"\n", FORD.as_bytes(), b"\n\xff\n"].concat(),
        )
        .unwrap();
        match compact(&src, &out, opts(&[MAKE]), NOW, 2) {
            Err(ParquetError::Io(m)) => assert!(m.contains("line 3 is not UTF-8"), "{m}"),
            other => panic!("expected the bad line to fail the decode, got {other:?}"),
        }
        assert_eq!(before(COMPACT_VINS), vins);
        assert_eq!(before(COMPACT_VEHICLES), vehicles);
        assert_eq!(
            std::fs::read_dir(&out).unwrap().count(),
            2,
            "no temp files left"
        );
    }

    #[test]
    fn compact_direct_raw_path_joins_back_to_wide_output() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("low-locality.parquet");
        // Generate > 8,192 distinct VINs with varying 8-byte prefixes so
        // `compact_chunks` takes the direct raw-to-VehicleRows path.
        const ALPHA: &[u8] = b"ABCDEFGHJKLMNPRSTUVWXYZ0123456789";
        let vins: Vec<Option<String>> = (0..9_000usize)
            .map(|i| {
                let mut v = *b"1HGCM82633A000000";
                v[0] = ALPHA[i % ALPHA.len()];
                v[1] = ALPHA[(i / ALPHA.len()) % ALPHA.len()];
                v[2] = ALPHA[(i / (ALPHA.len() * ALPHA.len())) % ALPHA.len()];
                v[3] = ALPHA[(i / 7) % ALPHA.len()];
                v[4] = ALPHA[(i / 13) % ALPHA.len()];
                v[5] = ALPHA[(i / 19) % ALPHA.len()];
                v[16] = b'0' + (i % 10) as u8;
                Some(String::from_utf8(v.to_vec()).expect("ASCII"))
            })
            .collect();
        write_corpus(&src, &vins, None);
        let all = ParquetOpts {
            columns: crate::all_public_ids(Db::embedded())
                .into_iter()
                .map(ColumnSpec::Id)
                .collect(),
            ..ParquetOpts::default()
        };
        let expected = wide(&src, &dir.join("wide.parquet"), all.clone());
        let out = dir.join("compact");
        let counts = decode_compact_at(&src, &out, all, NOW).expect("compact");
        assert_eq!(counts.vins, 9_000);
        assert_eq!(counts.vehicles, 9_000);
        assert_eq!(assert_joins_to(&out, &expected), 9_000);
    }

    #[test]
    fn compact_outputs_stay_out_of_the_source_and_off_its_columns() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let parts = dir.join("parts");
        std::fs::create_dir_all(&parts).unwrap();
        write(
            &parts.join("a.parquet"),
            &batch(vec![utf8("vin", &[Some(HONDA)])]),
        );
        match decode_compact_at(&parts, &parts.join("out"), opts(&[MAKE]), NOW) {
            Err(ParquetError::Config(m)) => assert!(m.contains("inside the source"), "{m}"),
            other => panic!("expected the destination to be refused, got {other:?}"),
        }
        let src = dir.join("in.parquet");
        write(
            &src,
            &batch(vec![
                utf8("vin", &[Some(HONDA)]),
                i32s(VEHICLE_ID, &[Some(2003)]),
            ]),
        );
        let named = ParquetOpts {
            year: Some(VEHICLE_ID.to_string()),
            ..opts(&[MAKE])
        };
        match decode_compact_at(&src, &dir.join("out"), named, NOW) {
            Err(ParquetError::Config(m)) => assert!(m.contains("collides"), "{m}"),
            other => panic!("expected the column to be refused, got {other:?}"),
        }
        match decode_compact_at(
            &dir.join("missing.txt"),
            &dir.join("out"),
            opts(&[MAKE]),
            NOW,
        ) {
            Err(ParquetError::Io(m)) => assert!(m.contains("not found"), "{m}"),
            other => panic!("expected a missing source to fail, got {other:?}"),
        }
    }

    #[test]
    fn text_file_starting_with_par1_is_not_misdetected_as_parquet() {
        let dir = Scratch::new();
        let src = dir.join("vins.txt");
        std::fs::write(&src, "PAR12345678901234\n").unwrap();
        assert!(!is_parquet(&src).unwrap());
    }

    #[test]
    fn small_row_groups_on_large_batch_do_not_overflow_stack() {
        let dir = Scratch::new();
        let dst = dir.join("out.parquet");
        let rows = vec![Some(HONDA); 2_000];
        let input = batch(vec![utf8("vin", &rows)]);
        let sink = ParquetSink::create(input.schema(), &dst, 1).unwrap();
        assert_eq!(sink.write_all(std::iter::once(Ok(input))).unwrap(), 2_000);
        let reader = ParquetRecordBatchReaderBuilder::try_new(File::open(&dst).unwrap())
            .unwrap()
            .build()
            .unwrap();
        let read_rows: usize = reader.map(|b| b.unwrap().num_rows()).sum();
        assert_eq!(read_rows, 2_000);
    }

    #[test]
    fn parquet_compression_and_dictionary_round_trip() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("in.parquet");
        write(
            &src,
            &batch(vec![
                utf8("vin", &[Some(HONDA), Some(FORD), None, Some(MISS)]),
                i32s("year", &[Some(2013), None, None, None]),
            ]),
        );
        let want_dst = dir.join("want.parquet");
        decode_parquet_to_file(&src, &want_dst, opts(&[MAKE, CYLINDERS, DISPLACEMENT_L])).unwrap();
        let want = read(&want_dst);

        for compression in [ParquetCompression::Lz4, ParquetCompression::Uncompressed] {
            for dictionary in [false, true] {
                let dst = dir.join(&format!("out-{compression:?}-{dictionary}.parquet"));
                let o = ParquetOpts {
                    compression,
                    dictionary,
                    ..opts(&[MAKE, CYLINDERS, DISPLACEMENT_L])
                };
                assert_eq!(decode_parquet_to_file(&src, &dst, o).unwrap(), 4);
                let got = read(&dst);
                assert_eq!(got.num_rows(), want.num_rows());
                for ci in 0..want.num_columns() {
                    let ga = got.column(ci);
                    let wa = want.column(ci);
                    if ga.data_type() != wa.data_type() {
                        let cast_ga = cast(ga, wa.data_type()).expect("cast to want type");
                        assert_eq!(cast_ga.as_ref(), wa.as_ref());
                    } else {
                        assert_eq!(ga.as_ref(), wa.as_ref());
                    }
                }
            }
        }
    }

    #[test]
    fn compact_supports_lz4_and_uncompressed() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("in.parquet");
        write(
            &src,
            &batch(vec![utf8("vin", &[Some(HONDA), Some(FORD), Some(HONDA)])]),
        );
        for compression in [ParquetCompression::Lz4, ParquetCompression::Uncompressed] {
            let out_dir = dir.join(&format!("compact-{compression:?}"));
            let o = ParquetOpts {
                compression,
                ..opts(&[MAKE, CYLINDERS])
            };
            let rows = decode_compact_at(&src, &out_dir, o, NOW).unwrap();
            assert_eq!(rows.vins, 3);
            assert!(rows.vehicles >= 2);
            assert_eq!(read(&out_dir.join(COMPACT_VINS)).num_rows(), 3);
            assert_eq!(
                read(&out_dir.join(COMPACT_VEHICLES)).num_rows(),
                rows.vehicles
            );
        }
    }

    #[test]
    fn ipc_stream_round_trips_multi_batch_dict_flat_and_empty() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("in.parquet");
        write(
            &src,
            &batch(vec![
                utf8(
                    "vin",
                    &[Some(HONDA), Some(HONDA), Some(FORD), None, Some(MISS)],
                ),
                i32s("year", &[None, None, None, None, None]),
            ]),
        );
        let empty_src = dir.join("empty.parquet");
        write(&empty_src, &batch(vec![utf8("vin", &[])]));

        // Flat baseline
        let flat_dst = dir.join("flat.parquet");
        decode_parquet_to_file(&src, &flat_dst, opts(&[MAKE, CYLINDERS, DISPLACEMENT_L])).unwrap();
        let want = read(&flat_dst);

        for compression in [IpcCompression::Lz4, IpcCompression::Uncompressed] {
            for dictionary in [true, false] {
                let dst = dir.join(&format!("out-{compression:?}-{dictionary}.arrow"));
                // batch_size=2 forces multiple batches with different dictionaries.
                let o = ParquetOpts {
                    batch_size: 2,
                    dictionary,
                    ..opts(&[MAKE, CYLINDERS, DISPLACEMENT_L])
                };
                assert_eq!(decode_ipc_to_file(&src, &dst, o, compression).unwrap(), 5);
                let reader =
                    arrow_ipc::reader::StreamReader::try_new(File::open(&dst).unwrap(), None)
                        .expect("open IPC stream");
                let schema = reader.schema();
                let make_dt = schema.field_with_name("Make").unwrap().data_type();
                if dictionary {
                    assert!(
                        matches!(make_dt, DataType::Dictionary(k, v) if **k == DataType::Int32 && **v == DataType::Utf8)
                    );
                } else {
                    assert_eq!(make_dt, &DataType::Utf8);
                }
                let batches: Vec<RecordBatch> = reader.map(|b| b.expect("ipc batch")).collect();
                assert_eq!(batches.len(), 3);
                let mut rows = 0usize;
                for b in &batches {
                    let n = b.num_rows();
                    let want_slice = want.slice(rows, n);
                    for ci in 0..want.num_columns() {
                        let ga = b.column(ci);
                        let wa = want_slice.column(ci);
                        if dictionary && matches!(ga.data_type(), DataType::Dictionary(..)) {
                            assert_eq!(cast(ga, &DataType::Utf8).unwrap().as_ref(), wa.as_ref());
                        } else {
                            assert_eq!(ga.as_ref(), wa.as_ref());
                        }
                    }
                    rows += n;
                }
                assert_eq!(rows, 5);
            }

            // Zero-row input writes a valid empty stream.
            let empty_dst = dir.join(&format!("empty-{compression:?}.arrow"));
            assert_eq!(
                decode_ipc_to_file(&empty_src, &empty_dst, opts(&[MAKE]), compression).unwrap(),
                0
            );
            let reader =
                arrow_ipc::reader::StreamReader::try_new(File::open(&empty_dst).unwrap(), None)
                    .expect("open empty IPC stream");
            assert_eq!(reader.count(), 0);
        }

        // Refuse destination equal to source.
        match decode_ipc_to_file(&src, &src, opts(&[MAKE]), IpcCompression::Lz4) {
            Err(ParquetError::Config(m)) => assert!(m.contains("source being decoded"), "{m}"),
            other => panic!("expected dst==src refusal, got {other:?}"),
        }
    }

    #[test]
    fn write_chunked_parallel_preserves_order_row_groups_and_cleans_up_on_error() {
        let dir = Scratch::new();
        let dst = dir.join("vins.parquet");
        let make_batch = |start: u64, len: usize| {
            let vins: Vec<Option<String>> = (0..len)
                .map(|i| Some(format!("VIN{:014}", start + i as u64)))
                .collect();
            let ids: Vec<u64> = (start..start + len as u64).collect();
            let schema = Arc::new(Schema::new(vec![
                Field::new("vin", DataType::Utf8, true),
                Field::new(VEHICLE_ID, DataType::UInt64, false),
            ]));
            RecordBatch::try_new(
                schema,
                vec![
                    Arc::new(StringArray::from(vins)) as ArrayRef,
                    Arc::new(UInt64Array::from(ids)) as ArrayRef,
                ],
            )
            .expect("batch")
        };
        let empty = make_batch(0, 0);
        let b1 = make_batch(0, 100);
        let b2 = make_batch(100, 32);
        let schema = b1.schema();
        let encoders = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .expect("pool");
        let props = WriterProperties::builder()
            .set_compression(Compression::SNAPPY)
            .set_max_row_group_row_count(Some(32))
            .set_column_dictionary_enabled(ColumnPath::from("vin"), false)
            .set_column_dictionary_enabled(ColumnPath::from(VEHICLE_ID), false)
            .build();
        let sink = ParquetSink::with_props(schema.clone(), &dst, props.clone(), None).unwrap();
        let (rows, written) = sink
            .write_chunked_parallel(
                [Ok(empty), Ok(b1.clone()), Ok(b2.clone())].into_iter(),
                32,
                &encoders,
            )
            .expect("write");
        assert_eq!(rows, 132);
        written.install().expect("install");

        let builder =
            ParquetRecordBatchReaderBuilder::try_new(File::open(&dst).unwrap()).expect("footer");
        let metadata = builder.metadata();
        // 100 rows at 32/group = 4 groups (32, 32, 32, 4), plus 32 rows = 1 group.
        assert_eq!(metadata.num_row_groups(), 5);
        let rg_rows: Vec<i64> = (0..5).map(|i| metadata.row_group(i).num_rows()).collect();
        assert_eq!(rg_rows, vec![32, 32, 32, 4, 32]);
        let got = read_all(&dst);
        let expected = arrow_select::concat::concat_batches(&schema, &[b1, b2]).expect("concat");
        assert_eq!(got, expected);

        // Error propagation leaves destination untouched and removes temp file.
        let before = std::fs::read(&dst).unwrap();
        let sink = ParquetSink::with_props(schema, &dst, props, None).unwrap();
        let err = match sink.write_chunked_parallel(
            [
                Ok(make_batch(0, 40)),
                Err(ParquetError::Io("boom".to_string())),
            ]
            .into_iter(),
            16,
            &encoders,
        ) {
            Err(e) => e,
            Ok(_) => panic!("expected error"),
        };
        assert!(err.to_string().contains("boom"), "{err}");
        assert_eq!(std::fs::read(&dst).unwrap(), before);
        assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn column_encode_cost_and_write_parallel_round_trip() {
        use arrow_array::{BooleanArray, Float64Array, Int64Array};

        let dir = Scratch::new();
        let dst = dir.join("out.parquet");
        let schema = Arc::new(Schema::new(vec![
            Field::new("all_null", DataType::Utf8, true),
            Field::new("nums_i64", DataType::Int64, true),
            Field::new("nums_f64", DataType::Float64, true),
            Field::new("flags", DataType::Boolean, true),
            Field::new("text", DataType::Utf8, true),
        ]));
        let full_text = StringArray::from(vec![Some("drop"), Some("alpha"), None, Some("beta")]);
        let sliced_text = full_text.slice(1, 3); // "alpha", null, "beta" => 9 bytes, 2 non-null
        let batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(StringArray::from(vec![None::<&str>; 3])) as ArrayRef,
                Arc::new(Int64Array::from(vec![Some(1), Some(2), None])) as ArrayRef,
                Arc::new(Float64Array::from(vec![None, Some(1.5), Some(2.5)])) as ArrayRef,
                Arc::new(BooleanArray::from(vec![Some(true), Some(false), None])) as ArrayRef,
                Arc::new(sliced_text) as ArrayRef,
            ],
        )
        .expect("batch");

        let batches = [batch.clone(), batch.clone()];
        assert_eq!(column_encode_cost(&batches, 0), 0);
        assert_eq!(column_encode_cost(&batches, 1), 8); // 2 non-null * 2 * 2 batches
        assert_eq!(column_encode_cost(&batches, 2), 8); // 2 non-null * 2 * 2 batches
        assert_eq!(column_encode_cost(&batches, 3), 16); // 2 non-null * 4 * 2 batches
        assert_eq!(column_encode_cost(&batches, 4), 50); // (9 + 2 * 8) * 2 batches

        let encoders = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .expect("pool");
        let props = WriterProperties::builder()
            .set_compression(Compression::SNAPPY)
            .set_max_row_group_row_count(Some(6))
            .build();
        let sink = ParquetSink::with_props(schema.clone(), &dst, props, None).unwrap();
        let (rows, written) = sink
            .write_parallel(batches.iter().cloned().map(Ok), 6, &encoders)
            .expect("write");
        assert_eq!(rows, 6);
        written.install().expect("install");

        let got = read_all(&dst);
        let expected = arrow_select::concat::concat_batches(&schema, &batches).expect("concat");
        assert_eq!(got, expected);
    }

    #[test]
    fn encode_utf8_dict_direct_matches_arrow_writer_and_metadata() {
        use parquet::file::writer::SerializedFileWriter;

        let make_props = |compression: Compression| {
            WriterProperties::builder()
                .set_compression(compression)
                .set_statistics_enabled(EnabledStatistics::None)
                .set_writer_version(WriterVersion::PARQUET_1_0)
                .build()
        };
        let make_col = |name: &str, values: Vec<Option<&str>>| {
            (
                Field::new(name, DataType::Utf8, true),
                Arc::new(StringArray::from(values)) as ArrayRef,
            )
        };

        let write_direct_vs_arrow = |batches: &[RecordBatch], compression: Compression| {
            let schema = batches[0].schema();
            let props = make_props(compression);
            let dir = Scratch::new();

            // Reference file via ArrowWriter.
            let ref_path = dir.join("ref.parquet");
            {
                let mut w = ArrowWriter::try_new(
                    File::create(&ref_path).unwrap(),
                    schema.clone(),
                    Some(props.clone()),
                )
                .unwrap();
                for b in batches {
                    w.write(b).unwrap();
                }
                w.close().unwrap();
            }

            // Direct file via encode_utf8_dict_direct (with Arrow fallback when None).
            let direct_path = dir.join("direct.parquet");
            let mut used_direct = Vec::new();
            {
                let arrow = ArrowWriter::try_new(
                    File::create(&direct_path).unwrap(),
                    schema.clone(),
                    Some(props.clone()),
                )
                .unwrap();
                let (mut file, factory): (SerializedFileWriter<File>, _) =
                    arrow.into_serialized_writer().unwrap();
                let writers = factory.create_column_writers(0).unwrap();
                let descrs: Vec<_> = (0..writers.len())
                    .map(|i| file.schema_descr().column(i))
                    .collect();
                let mut group = file.next_row_group().unwrap();
                for (i, mut writer) in writers.into_iter().enumerate() {
                    let descr = &descrs[i];
                    assert!(can_encode_utf8_dict_direct(schema.field(i), descr, &props));
                    let chunk = match encode_utf8_dict_direct(batches, i, descr, &props).unwrap() {
                        Some(raw) => {
                            used_direct.push(true);
                            raw
                        }
                        None => {
                            used_direct.push(false);
                            for b in batches {
                                for leaf in compute_leaves(schema.field(i), b.column(i)).unwrap() {
                                    writer.write(&leaf).unwrap();
                                }
                            }
                            EncodedChunk::Arrow(writer.close().unwrap())
                        }
                    };
                    chunk.append_to_row_group(&mut group).unwrap();
                }
                group.close().unwrap();
                file.close().unwrap();
            }

            // Exact row-for-row and schema-for-schema parity.
            let ref_builder =
                ParquetRecordBatchReaderBuilder::try_new(File::open(&ref_path).unwrap()).unwrap();
            let direct_builder =
                ParquetRecordBatchReaderBuilder::try_new(File::open(&direct_path).unwrap())
                    .unwrap();
            assert_eq!(ref_builder.schema(), direct_builder.schema());
            assert_eq!(
                ref_builder.metadata().num_row_groups(),
                direct_builder.metadata().num_row_groups()
            );

            let ref_rg = ref_builder.metadata().row_group(0);
            let direct_rg = direct_builder.metadata().row_group(0);
            assert_eq!(ref_rg.num_rows(), direct_rg.num_rows());
            for (i, &was_direct) in used_direct.iter().enumerate() {
                let dm = direct_rg.column(i);
                assert_eq!(dm.num_values(), ref_rg.column(i).num_values());
                assert!(dm.statistics().is_none());
                if was_direct {
                    assert_eq!(dm.compression(), compression);
                    assert!(dm.dictionary_page_offset().is_some());
                    assert!(dm.data_page_offset() > dm.dictionary_page_offset().unwrap());
                    let encs: Vec<Encoding> = dm.encodings().collect();
                    assert!(encs.contains(&Encoding::RLE_DICTIONARY), "{encs:?}");
                    assert!(encs.contains(&Encoding::PLAIN), "{encs:?}");
                    assert!(encs.contains(&Encoding::RLE), "{encs:?}");
                }
            }

            let got = read_all(&direct_path);
            let want = read_all(&ref_path);
            assert_eq!(got, want);
            used_direct
        };

        for compression in [Compression::SNAPPY, Compression::UNCOMPRESSED] {
            // Single batch covering all-null, constant (bit_width = 0),
            // constant + interleaved nulls, 2 distinct, 16 distinct, 200 distinct,
            // empty strings mixed with nulls and multibyte UTF-8.
            let n = 250usize;
            let distinct_200: Vec<String> = (0..200).map(|i| format!("val_{i:03}")).collect();
            let distinct_200_vals: Vec<Option<&str>> = (0..n)
                .map(|i| {
                    if i % 11 == 0 {
                        None
                    } else {
                        Some(distinct_200[i % 200].as_str())
                    }
                })
                .collect();
            let distinct_16: Vec<String> = (0..16).map(|i| format!("k{i}")).collect();
            let distinct_16_vals: Vec<Option<&str>> =
                (0..n).map(|i| Some(distinct_16[i % 16].as_str())).collect();
            let distinct_2_vals: Vec<Option<&str>> = (0..n)
                .map(|i| Some(if i % 3 == 0 { "yes" } else { "no" }))
                .collect();
            let const_nulls_vals: Vec<Option<&str>> = (0..n)
                .map(|i| {
                    if i % 4 == 0 {
                        None
                    } else {
                        Some("Not Applicable")
                    }
                })
                .collect();
            let utf8_empty_vals: Vec<Option<&str>> = (0..n)
                .map(|i| match i % 5 {
                    0 => None,
                    1 => Some(""),
                    2 => Some("café"),
                    3 => Some("🚗"),
                    _ => Some("日本語テスト"),
                })
                .collect();
            let cols = vec![
                make_col("all_null", vec![None; n]),
                make_col("constant", vec![Some("Not Applicable"); n]),
                make_col("const_nulls", const_nulls_vals),
                make_col("two", distinct_2_vals),
                make_col("sixteen", distinct_16_vals),
                make_col("two_hundred", distinct_200_vals),
                make_col("utf8_empty", utf8_empty_vals),
            ];
            let schema = Arc::new(Schema::new(
                cols.iter().map(|(f, _)| f.clone()).collect::<Vec<_>>(),
            ));
            let batch =
                RecordBatch::try_new(schema, cols.into_iter().map(|(_, a)| a).collect()).unwrap();
            let used = write_direct_vs_arrow(&[batch], compression);
            assert!(used.iter().all(|&u| u), "expected all direct: {used:?}");

            let mut mixed_runs: Vec<Option<&str>> =
                vec![Some("a"), Some("b"), Some("c"), Some("d"), Some("e")];
            // Mid-stream bit-packed -> RLE run transition (pending_len = 5, run_len = 12).
            mixed_runs.extend(std::iter::repeat_n(Some("run"), 12));
            mixed_runs.extend([Some("b"), Some("c"), Some("d")]);
            // Run of 9 after pending_len = 3 (remaining 4 < 8).
            mixed_runs.extend(std::iter::repeat_n(Some("tail"), 9));
            // Trigger MAX_GROUPS (63 * 8 = 504) flush boundary with nulls interleaved.
            for i in 0..600 {
                mixed_runs.push(if i % 37 == 0 {
                    None
                } else {
                    Some(distinct_200[i % 200].as_str())
                });
            }
            let mixed_schema = Arc::new(Schema::new(vec![Field::new(
                "mixed_runs",
                DataType::Utf8,
                true,
            )]));
            let mixed_batch = RecordBatch::try_new(
                mixed_schema,
                vec![Arc::new(StringArray::from(mixed_runs)) as ArrayRef],
            )
            .unwrap();
            let used = write_direct_vs_arrow(&[mixed_batch], compression);
            assert_eq!(used, vec![true]);

            // Multi-batch including sliced arrays with non-zero offsets.
            let b_schema = Arc::new(Schema::new(vec![
                Field::new("s", DataType::Utf8, true),
                Field::new("only_empty", DataType::Utf8, true),
            ]));
            let s1_full = StringArray::from(vec![
                Some("drop0"),
                Some("alpha"),
                None,
                Some("alpha"),
                Some("β"),
                Some("drop1"),
            ]);
            let s2_full = StringArray::from(vec![
                Some("drop2"),
                None,
                None,
                Some("γ"),
                Some(""),
                Some("α"),
            ]);
            let e1_full = StringArray::from(vec![Some("drop"), Some(""), Some(""), Some("")]);
            let e2_full = StringArray::from(vec![Some("x"), Some(""), None, Some("")]);
            let b1 = RecordBatch::try_new(
                b_schema.clone(),
                vec![
                    Arc::new(s1_full.slice(1, 3)) as ArrayRef,
                    Arc::new(e1_full.slice(1, 3)) as ArrayRef,
                ],
            )
            .unwrap();
            let b2 = RecordBatch::try_new(
                b_schema,
                vec![
                    Arc::new(s2_full.slice(2, 3)) as ArrayRef,
                    Arc::new(e2_full.slice(1, 3)) as ArrayRef,
                ],
            )
            .unwrap();
            let used = write_direct_vs_arrow(&[b1, b2], compression);
            assert!(used.iter().all(|&u| u), "expected all direct: {used:?}");

            // > 4096 distinct values must cleanly fall back to ArrowColumnWriter.
            let high_vals: Vec<String> = (0..4100).map(|i| format!("unique_{i:04}")).collect();
            let high_schema = Arc::new(Schema::new(vec![Field::new("high", DataType::Utf8, true)]));
            let high_batch = RecordBatch::try_new(
                high_schema,
                vec![Arc::new(StringArray::from_iter_values(
                    high_vals.iter().map(String::as_str),
                )) as ArrayRef],
            )
            .unwrap();
            let used = write_direct_vs_arrow(&[high_batch], compression);
            assert_eq!(used, vec![false]);
        }

        // Oversized dict (> dictionary_page_size_limit) falls back cleanly.
        let tiny_props = WriterProperties::builder()
            .set_compression(Compression::SNAPPY)
            .set_statistics_enabled(EnabledStatistics::None)
            .set_dictionary_page_size_limit(16)
            .build();
        let schema = Arc::new(Schema::new(vec![Field::new("big", DataType::Utf8, true)]));
        let big_batch = RecordBatch::try_new(
            schema.clone(),
            vec![Arc::new(StringArray::from(vec![
                Some("aaaaaaaaaaaa"),
                Some("bbbbbbbbbbbb"),
            ])) as ArrayRef],
        )
        .unwrap();
        let dir = Scratch::new();
        let arrow = ArrowWriter::try_new(
            File::create(dir.join("tmp.parquet")).unwrap(),
            schema,
            Some(tiny_props.clone()),
        )
        .unwrap();
        let (file, _) = arrow.into_serialized_writer().unwrap();
        let descr = file.schema_descr().column(0);
        assert!(
            encode_utf8_dict_direct(&[big_batch], 0, &descr, &tiny_props)
                .unwrap()
                .is_none()
        );

        // Ineligible columns (non-nullable, dict disabled, non-Utf8, LZ4_RAW, stats enabled).
        let check_ineligible = |field: Field, props: WriterProperties| {
            let schema = Arc::new(Schema::new(vec![field.clone()]));
            let dir = Scratch::new();
            let arrow = ArrowWriter::try_new(
                File::create(dir.join("inelig.parquet")).unwrap(),
                schema,
                Some(props.clone()),
            )
            .unwrap();
            let (file, _) = arrow.into_serialized_writer().unwrap();
            let descr = file.schema_descr().column(0);
            assert!(!can_encode_utf8_dict_direct(&field, &descr, &props));
        };
        let base = make_props(Compression::SNAPPY);
        check_ineligible(Field::new("nn", DataType::Utf8, false), base.clone());
        check_ineligible(Field::new("num", DataType::Int64, true), base);
        check_ineligible(
            Field::new("nodict", DataType::Utf8, true),
            WriterProperties::builder()
                .set_compression(Compression::SNAPPY)
                .set_statistics_enabled(EnabledStatistics::None)
                .set_column_dictionary_enabled(ColumnPath::from("nodict"), false)
                .build(),
        );
        check_ineligible(
            Field::new("lz4", DataType::Utf8, true),
            make_props(Compression::LZ4_RAW),
        );
        check_ineligible(
            Field::new("stats", DataType::Utf8, true),
            WriterProperties::builder()
                .set_compression(Compression::SNAPPY)
                .set_statistics_enabled(EnabledStatistics::Chunk)
                .build(),
        );
    }

    #[test]
    fn encode_plain_direct_matches_arrow_writer_and_metadata() {
        use parquet::file::writer::SerializedFileWriter;

        let make_props = |compression: Compression, offset_index_disabled: bool| {
            let mut b = WriterProperties::builder()
                .set_compression(compression)
                .set_statistics_enabled(EnabledStatistics::None)
                .set_writer_version(WriterVersion::PARQUET_1_0)
                .set_offset_index_disabled(offset_index_disabled);
            for name in ["vin", VEHICLE_ID, "vin_nn", "id_null"] {
                b = b.set_column_dictionary_enabled(ColumnPath::from(name), false);
            }
            b.build()
        };

        let check_batches = |batches: &[RecordBatch],
                             sub_row_group: usize,
                             compression: Compression,
                             offset_index_disabled: bool| {
            let schema = batches[0].schema();
            let props = make_props(compression, offset_index_disabled);
            let dir = Scratch::new();

            // Reference file via ArrowWriter with the same row-group slicing.
            let ref_path = dir.join("ref.parquet");
            let mut expected_rg_rows = Vec::new();
            {
                let mut w = ArrowWriter::try_new(
                    File::create(&ref_path).unwrap(),
                    schema.clone(),
                    Some(props.clone()),
                )
                .unwrap();
                for b in batches {
                    let mut off = 0;
                    while off < b.num_rows() {
                        let len = sub_row_group.min(b.num_rows() - off);
                        let slice = b.slice(off, len);
                        expected_rg_rows.push(len as i64);
                        w.write(&slice).unwrap();
                        w.flush().unwrap();
                        off += len;
                    }
                }
                w.close().unwrap();
            }

            // Direct file via write_chunked_parallel (which uses encode_plain_direct).
            let direct_path = dir.join("direct.parquet");
            let encoders = rayon::ThreadPoolBuilder::new()
                .num_threads(4)
                .build()
                .expect("pool");
            let sink =
                ParquetSink::with_props(schema.clone(), &direct_path, props.clone(), None).unwrap();
            let expected_rows: usize = batches.iter().map(RecordBatch::num_rows).sum();
            let (written_rows, written) = sink
                .write_chunked_parallel(batches.iter().cloned().map(Ok), sub_row_group, &encoders)
                .expect("write");
            assert_eq!(written_rows, expected_rows);
            written.install().expect("install");

            let reader_opts = parquet::arrow::arrow_reader::ArrowReaderOptions::new()
                .with_page_index_policy(parquet::file::metadata::PageIndexPolicy::Optional);
            let ref_builder = ParquetRecordBatchReaderBuilder::try_new_with_options(
                File::open(&ref_path).unwrap(),
                reader_opts.clone(),
            )
            .unwrap();
            let direct_builder = ParquetRecordBatchReaderBuilder::try_new_with_options(
                File::open(&direct_path).unwrap(),
                reader_opts,
            )
            .unwrap();
            assert_eq!(ref_builder.schema(), direct_builder.schema());
            let ref_meta = ref_builder.metadata();
            let direct_meta = direct_builder.metadata();
            assert_eq!(direct_meta.num_row_groups(), expected_rg_rows.len());
            assert_eq!(ref_meta.num_row_groups(), direct_meta.num_row_groups());

            for (rg_idx, &rg_rows) in expected_rg_rows.iter().enumerate() {
                let ref_rg = ref_meta.row_group(rg_idx);
                let direct_rg = direct_meta.row_group(rg_idx);
                assert_eq!(direct_rg.num_rows(), rg_rows);
                assert_eq!(ref_rg.num_rows(), direct_rg.num_rows());
                for col_idx in 0..schema.fields().len() {
                    let dm = direct_rg.column(col_idx);
                    let rm = ref_rg.column(col_idx);
                    assert_eq!(dm.num_values(), rm.num_values());
                    assert_eq!(dm.compression(), compression);
                    assert!(dm.statistics().is_none());
                    assert!(dm.dictionary_page_offset().is_none());
                    assert!(dm.data_page_offset() >= 0);
                    let encs: Vec<Encoding> = dm.encodings().collect();
                    assert!(encs.contains(&Encoding::PLAIN), "{encs:?}");
                    assert!(encs.contains(&Encoding::RLE), "{encs:?}");
                    assert!(!encs.contains(&Encoding::RLE_DICTIONARY), "{encs:?}");
                }
            }

            if offset_index_disabled || direct_meta.num_row_groups() == 0 {
                assert_eq!(
                    direct_meta.offset_index().is_some(),
                    ref_meta.offset_index().is_some()
                );
                if offset_index_disabled {
                    assert!(direct_meta.offset_index().is_none());
                }
            } else {
                let oi = direct_meta.offset_index().expect("offset index");
                assert_eq!(oi.len(), direct_meta.num_row_groups());
                for (rg_idx, cols) in oi.iter().enumerate() {
                    assert_eq!(cols.len(), schema.fields().len());
                    for (col_idx, idx) in cols.iter().enumerate() {
                        let dm = direct_meta.row_group(rg_idx).column(col_idx);
                        assert_eq!(idx.page_locations.len(), 1);
                        let loc = &idx.page_locations[0];
                        assert_eq!(loc.offset, dm.data_page_offset());
                        assert_eq!(loc.first_row_index, 0);
                        assert!(loc.compressed_page_size > 0);
                    }
                }
            }

            let got = read_all(&direct_path);
            let want = read_all(&ref_path);
            assert_eq!(got, want);
        };

        let schema = Arc::new(Schema::new(vec![
            Field::new("vin", DataType::Utf8, true),
            Field::new(VEHICLE_ID, DataType::UInt64, false),
            Field::new("vin_nn", DataType::Utf8, false),
            Field::new("id_null", DataType::UInt64, true),
        ]));

        // Single-value/edge cases: empty string, multibyte UTF-8, embedded NUL,
        // leading/trailing/alternating nulls, and extreme u64 bit patterns.
        let mixed_vins = StringArray::from(vec![
            None,
            Some("1HGCM82633A004352"),
            Some(""),
            Some("café🚗日本語"),
            None,
            None,
            Some("a\0b"),
            Some("JH4KA8260MC000000"),
            None,
        ]);
        let mixed_ids = UInt64Array::from(vec![
            0,
            1,
            42,
            i64::MAX as u64,
            (i64::MAX as u64) + 1,
            u64::MAX - 1,
            u64::MAX,
            7,
            9,
        ]);
        let nn_vins = StringArray::from(vec![
            "VIN00000000000001",
            "",
            "2T1BURHE0JC000002",
            "é",
            "🚀",
            "abc\0def",
            "5YJ3E1EA7KF000003",
            "ZZZ",
            "12345678901234567",
        ]);
        let null_ids = UInt64Array::from(vec![
            Some(0),
            None,
            None,
            Some(u64::MAX),
            Some(12345),
            None,
            Some(i64::MAX as u64 + 1),
            None,
            Some(99),
        ]);
        let edge_batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(mixed_vins) as ArrayRef,
                Arc::new(mixed_ids) as ArrayRef,
                Arc::new(nn_vins) as ArrayRef,
                Arc::new(null_ids) as ArrayRef,
            ],
        )
        .unwrap();

        // All-null batch (for nullable columns) + sliced non-zero-offset batch.
        let all_null_batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(StringArray::from(vec![None::<&str>; 10])) as ArrayRef,
                Arc::new(UInt64Array::from((0..10u64).collect::<Vec<_>>())) as ArrayRef,
                Arc::new(StringArray::from(vec!["x"; 10])) as ArrayRef,
                Arc::new(UInt64Array::from(vec![None::<u64>; 10])) as ArrayRef,
            ],
        )
        .unwrap();
        let sliced_batch = edge_batch.slice(2, 5);

        // Multi-sub-row-group batch (150 rows split at 32 -> 5 row groups).
        let big_vins: Vec<Option<String>> = (0..150)
            .map(|i| {
                if i % 13 == 0 {
                    None
                } else {
                    Some(format!("1FA6P8CF{i:09}"))
                }
            })
            .collect();
        let big_nn_vins: Vec<String> = (0..150).map(|i| format!("1FA6P8CF{i:09}")).collect();
        let big_ids: Vec<u64> = (0..150).map(|i| i as u64 * 1_000_003).collect();
        let big_null_ids: Vec<Option<u64>> = (0..150)
            .map(|i| (i % 7 != 0).then_some(i as u64 * 997))
            .collect();
        let big_batch = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(StringArray::from(big_vins)) as ArrayRef,
                Arc::new(UInt64Array::from(big_ids)) as ArrayRef,
                Arc::new(StringArray::from(big_nn_vins)) as ArrayRef,
                Arc::new(UInt64Array::from(big_null_ids)) as ArrayRef,
            ],
        )
        .unwrap();

        let empty_batch = RecordBatch::new_empty(schema.clone());
        for compression in [Compression::SNAPPY, Compression::UNCOMPRESSED] {
            for offset_index_disabled in [false, true] {
                check_batches(
                    std::slice::from_ref(&empty_batch),
                    32,
                    compression,
                    offset_index_disabled,
                );
                check_batches(
                    &[
                        edge_batch.clone(),
                        all_null_batch.clone(),
                        sliced_batch.clone(),
                    ],
                    32,
                    compression,
                    offset_index_disabled,
                );
                check_batches(
                    std::slice::from_ref(&big_batch),
                    32,
                    compression,
                    offset_index_disabled,
                );
            }
        }

        // Direct helper returns None on empty arrays and rejects ineligible configs.
        let dir = Scratch::new();
        let base_props = make_props(Compression::SNAPPY, false);
        let arrow = ArrowWriter::try_new(
            File::create(dir.join("tmp_plain.parquet")).unwrap(),
            schema.clone(),
            Some(base_props.clone()),
        )
        .unwrap();
        let (file, _): (SerializedFileWriter<File>, _) = arrow.into_serialized_writer().unwrap();
        for i in 0..schema.fields().len() {
            let descr = file.schema_descr().column(i);
            assert!(can_encode_plain_direct(
                schema.field(i),
                &descr,
                &base_props
            ));
            assert!(encode_plain_direct(
                empty_batch.column(i),
                schema.field(i),
                &descr,
                &base_props
            )
            .unwrap()
            .is_none());
        }

        let check_ineligible = |field: Field, props: WriterProperties| {
            let s = Arc::new(Schema::new(vec![field.clone()]));
            let a = ArrowWriter::try_new(
                File::create(dir.join("inelig_plain.parquet")).unwrap(),
                s,
                Some(props.clone()),
            )
            .unwrap();
            let (f, _) = a.into_serialized_writer().unwrap();
            let descr = f.schema_descr().column(0);
            assert!(!can_encode_plain_direct(&field, &descr, &props));
        };
        let utf8 = Field::new("vin", DataType::Utf8, true);
        let u64f = Field::new(VEHICLE_ID, DataType::UInt64, false);
        check_ineligible(
            Field::new("i32", DataType::Int32, false),
            base_props.clone(),
        );
        check_ineligible(
            Field::new("large", DataType::LargeUtf8, true),
            base_props.clone(),
        );
        check_ineligible(
            utf8.clone(),
            WriterProperties::builder()
                .set_compression(Compression::LZ4_RAW)
                .set_statistics_enabled(EnabledStatistics::None)
                .set_column_dictionary_enabled(ColumnPath::from("vin"), false)
                .build(),
        );
        check_ineligible(
            utf8.clone(),
            WriterProperties::builder()
                .set_compression(Compression::SNAPPY)
                .set_statistics_enabled(EnabledStatistics::None)
                .set_column_dictionary_enabled(ColumnPath::from("vin"), true)
                .build(),
        );
        check_ineligible(
            utf8.clone(),
            WriterProperties::builder()
                .set_compression(Compression::SNAPPY)
                .set_statistics_enabled(EnabledStatistics::Chunk)
                .set_column_dictionary_enabled(ColumnPath::from("vin"), false)
                .build(),
        );
        check_ineligible(
            utf8.clone(),
            WriterProperties::builder()
                .set_compression(Compression::SNAPPY)
                .set_statistics_enabled(EnabledStatistics::None)
                .set_writer_version(WriterVersion::PARQUET_2_0)
                .set_column_dictionary_enabled(ColumnPath::from("vin"), false)
                .build(),
        );
        check_ineligible(
            u64f.clone(),
            WriterProperties::builder()
                .set_compression(Compression::SNAPPY)
                .set_statistics_enabled(EnabledStatistics::None)
                .set_column_dictionary_enabled(ColumnPath::from(VEHICLE_ID), false)
                .set_column_encoding(ColumnPath::from(VEHICLE_ID), Encoding::DELTA_BINARY_PACKED)
                .build(),
        );
        check_ineligible(
            utf8,
            WriterProperties::builder()
                .set_compression(Compression::SNAPPY)
                .set_statistics_enabled(EnabledStatistics::None)
                .set_column_dictionary_enabled(ColumnPath::from("vin"), false)
                .set_column_bloom_filter_enabled(ColumnPath::from("vin"), true)
                .build(),
        );
    }

    #[test]
    fn encode_plain_direct_batches_matches_arrow_writer_and_metadata() {
        let schema = Arc::new(Schema::new(vec![
            Field::new("desc", DataType::Utf8, true),
            Field::new(VEHICLE_ID, DataType::UInt64, false),
            Field::new("desc_nn", DataType::Utf8, false),
            Field::new("id_null", DataType::UInt64, true),
            Field::new("all_null_desc", DataType::Utf8, true),
        ]));

        let make_props = |compression: Compression, offset_index_disabled: bool| {
            let mut b = WriterProperties::builder()
                .set_compression(compression)
                .set_statistics_enabled(EnabledStatistics::None)
                .set_writer_version(WriterVersion::PARQUET_1_0)
                .set_offset_index_disabled(offset_index_disabled);
            for name in ["desc", VEHICLE_ID, "desc_nn", "id_null", "all_null_desc"] {
                b = b.set_column_dictionary_enabled(ColumnPath::from(name), false);
            }
            b.build()
        };

        let empty = RecordBatch::new_empty(schema.clone());
        let b1 = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(StringArray::from(vec![
                    None,
                    Some("1HGCM82633A004352"),
                    Some(""),
                    Some("café🚗日本語"),
                    None,
                    Some("a\0b"),
                ])) as ArrayRef,
                Arc::new(UInt64Array::from(vec![
                    0,
                    1,
                    i64::MAX as u64,
                    (i64::MAX as u64) + 1,
                    u64::MAX - 1,
                    u64::MAX,
                ])) as ArrayRef,
                Arc::new(StringArray::from(vec![
                    "alpha", "", "beta", "é", "🚀", "x\0y",
                ])) as ArrayRef,
                Arc::new(UInt64Array::from(vec![
                    Some(10),
                    None,
                    None,
                    Some(u64::MAX),
                    Some(42),
                    None,
                ])) as ArrayRef,
                Arc::new(StringArray::from(vec![None::<&str>; 6])) as ArrayRef,
            ],
        )
        .unwrap();
        let all_null_rows = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(StringArray::from(vec![None::<&str>; 5])) as ArrayRef,
                Arc::new(UInt64Array::from(vec![100, 101, 102, 103, 104])) as ArrayRef,
                Arc::new(StringArray::from(vec!["row"; 5])) as ArrayRef,
                Arc::new(UInt64Array::from(vec![None::<u64>; 5])) as ArrayRef,
                Arc::new(StringArray::from(vec![None::<&str>; 5])) as ArrayRef,
            ],
        )
        .unwrap();
        // Non-zero offsets on all columns via RecordBatch::slice.
        let sliced = b1.slice(2, 3);
        let b2 = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(StringArray::from(vec![
                    Some("Sedan (4-door)"),
                    Some("Truck / Pickup"),
                    None,
                    Some("EV"),
                ])) as ArrayRef,
                Arc::new(UInt64Array::from(vec![7, 8, 9, 10])) as ArrayRef,
                Arc::new(StringArray::from(vec!["d0", "d1", "d2", "d3"])) as ArrayRef,
                Arc::new(UInt64Array::from(vec![Some(1), Some(2), Some(3), Some(4)])) as ArrayRef,
                Arc::new(StringArray::from(vec![None::<&str>; 4])) as ArrayRef,
            ],
        )
        .unwrap();

        let multi_cases: Vec<Vec<RecordBatch>> = vec![
            // Mix of empty, mixed-null, all-null, sliced (non-zero offset), and full batches.
            vec![
                empty.clone(),
                b1.clone(),
                all_null_rows.clone(),
                empty.clone(),
                sliced.clone(),
                b2.clone(),
            ],
            // Empty batch + single non-empty sliced batch (exercises non_empty_cols == 1 fast path).
            vec![empty.clone(), sliced.clone()],
            // Single non-empty batch with all-null column.
            vec![all_null_rows.clone()],
            // Trailing/leading non-null runs coalescing across batch boundaries.
            vec![b2.clone(), b2.clone(), b1.slice(1, 2)],
        ];

        let encoders = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .expect("pool");

        for compression in [Compression::SNAPPY, Compression::UNCOMPRESSED] {
            for offset_index_disabled in [false, true] {
                let props = make_props(compression, offset_index_disabled);
                for batches in &multi_cases {
                    let dir = Scratch::new();
                    let ref_path = dir.join("ref.parquet");
                    {
                        let mut w = ArrowWriter::try_new(
                            File::create(&ref_path).unwrap(),
                            schema.clone(),
                            Some(props.clone()),
                        )
                        .unwrap();
                        for b in batches {
                            w.write(b).unwrap();
                        }
                        w.close().unwrap();
                    }

                    let direct_path = dir.join("direct.parquet");
                    let arrow = ArrowWriter::try_new(
                        File::create(&direct_path).unwrap(),
                        schema.clone(),
                        Some(props.clone()),
                    )
                    .unwrap();
                    let (mut file, columns) = arrow.into_serialized_writer().unwrap();
                    let writers = columns.create_column_writers(0).unwrap();
                    let chunks =
                        encode_columns(writers, batches, file.schema_descr(), &props, &encoders)
                            .expect("encode_columns");
                    let mut rg = file.next_row_group().unwrap();
                    for chunk in chunks {
                        chunk.append_to_row_group(&mut rg).unwrap();
                    }
                    rg.close().unwrap();
                    file.close().unwrap();

                    let reader_opts = parquet::arrow::arrow_reader::ArrowReaderOptions::new()
                        .with_page_index_policy(parquet::file::metadata::PageIndexPolicy::Optional);
                    let ref_builder = ParquetRecordBatchReaderBuilder::try_new_with_options(
                        File::open(&ref_path).unwrap(),
                        reader_opts.clone(),
                    )
                    .unwrap();
                    let direct_builder = ParquetRecordBatchReaderBuilder::try_new_with_options(
                        File::open(&direct_path).unwrap(),
                        reader_opts,
                    )
                    .unwrap();
                    assert_eq!(ref_builder.schema(), direct_builder.schema());
                    let ref_meta = ref_builder.metadata();
                    let direct_meta = direct_builder.metadata();
                    assert_eq!(direct_meta.num_row_groups(), 1);
                    assert_eq!(ref_meta.num_row_groups(), 1);
                    for col_idx in 0..schema.fields().len() {
                        let dm = direct_meta.row_group(0).column(col_idx);
                        let rm = ref_meta.row_group(0).column(col_idx);
                        assert_eq!(dm.num_values(), rm.num_values());
                        assert_eq!(dm.compression(), compression);
                        assert!(dm.statistics().is_none());
                        assert!(dm.dictionary_page_offset().is_none());
                        let encs: Vec<Encoding> = dm.encodings().collect();
                        assert!(encs.contains(&Encoding::PLAIN), "{encs:?}");
                        assert!(encs.contains(&Encoding::RLE), "{encs:?}");
                        assert!(!encs.contains(&Encoding::RLE_DICTIONARY), "{encs:?}");
                    }
                    if offset_index_disabled {
                        assert!(direct_meta.offset_index().is_none());
                    } else {
                        let oi = direct_meta.offset_index().expect("offset index");
                        assert_eq!(oi.len(), 1);
                        for (col_idx, idx) in oi[0].iter().enumerate() {
                            let dm = direct_meta.row_group(0).column(col_idx);
                            assert_eq!(idx.page_locations.len(), 1);
                            assert_eq!(idx.page_locations[0].offset, dm.data_page_offset());
                            assert_eq!(idx.page_locations[0].first_row_index, 0);
                            assert!(idx.page_locations[0].compressed_page_size > 0);
                        }
                    }

                    assert_eq!(read_all(&direct_path), read_all(&ref_path));
                }
            }
        }

        // Direct helper returns None on empty slice or all-empty batches.
        let dir = Scratch::new();
        let props = make_props(Compression::SNAPPY, false);
        let arrow = ArrowWriter::try_new(
            File::create(dir.join("tmp_plain_multi.parquet")).unwrap(),
            schema.clone(),
            Some(props.clone()),
        )
        .unwrap();
        let (file, _) = arrow.into_serialized_writer().unwrap();
        for i in 0..schema.fields().len() {
            let descr = file.schema_descr().column(i);
            let field = schema.field(i);
            assert!(encode_plain_direct_batches(&[], i, field, &descr, &props)
                .unwrap()
                .is_none());
            assert!(encode_plain_direct_batches(
                &[empty.clone(), empty.clone()],
                i,
                field,
                &descr,
                &props
            )
            .unwrap()
            .is_none());
        }
    }

    #[test]
    fn fast_bytes_eq_matches_slice_eq_across_lengths_and_positions() {
        for n in 0..=80 {
            let a: Vec<u8> = (0..n)
                .map(|i| (i as u8).wrapping_mul(31).wrapping_add(7))
                .collect();
            let b = a.clone();
            assert!(fast_bytes_eq(&a, &b), "equal len {n}");
            if n > 0 {
                let mut shorter = a.clone();
                shorter.pop();
                assert!(!fast_bytes_eq(&a, &shorter), "len mismatch {n}");
            }
            for pos in 0..n {
                let mut diff = a.clone();
                diff[pos] ^= 1;
                assert!(!fast_bytes_eq(&a, &diff), "diff len {n} pos {pos}");
            }
        }
    }

    #[test]
    fn direct_utf8_dict_packs_hash_tags_and_preserves_entries_across_growth() {
        let mut dict = DirectUtf8Dict::new(4_096, DIRECT_DICT_MAX_BYTES);
        assert!(dict.push(b"first"));
        assert!(dict.cold.slots.is_empty());
        assert!(dict.push(b"first"));
        assert!(dict.cold.slots.is_empty());
        assert!(dict.push(b"second"));
        assert_eq!(dict.cold.slots.len(), 64);
        assert_eq!(dict.indices, vec![0, 0, 1]);

        for &slot in &dict.cold.slots {
            if slot != 0 {
                let idx = (slot & 0xFFFF) - 1;
                assert!(idx < 2);
                let h = fx_hash_bytes(dict.entry_bytes(idx as usize));
                assert_eq!(slot & 0xFFFF_0000, (h as u32) & 0xFFFF_0000);
            }
        }

        // Insert enough distinct entries to force multiple table doublings.
        let vals: Vec<String> = (0..300).map(|i| format!("entry_{i:04}")).collect();
        for v in &vals {
            assert!(dict.push(v.as_bytes()));
        }
        for v in vals.iter().rev() {
            assert!(dict.push(v.as_bytes()));
        }
        assert!(dict.cold.slots.len() > 128);
        assert_eq!(dict.cold.entries.len(), 302);
        for &slot in &dict.cold.slots {
            if slot != 0 {
                let idx = ((slot & 0xFFFF) - 1) as usize;
                let h = fx_hash_bytes(dict.entry_bytes(idx));
                assert_eq!(slot & 0xFFFF_0000, (h as u32) & 0xFFFF_0000);
            }
        }
        assert_eq!(dict.total_non_null, 603);
        assert_eq!(dict.indices.len(), 603);
        // Verify reversed lookup reused existing entry indices.
        for (k, &entry_idx) in dict.indices[303..].iter().enumerate() {
            assert_eq!(
                dict.entry_bytes(entry_idx as usize),
                vals[299 - k].as_bytes()
            );
        }
    }

    #[test]
    fn compact_prefetches_multi_row_group_parquet_in_order() {
        if !loaded() {
            return;
        }
        let dir = Scratch::new();
        let src = dir.join("multi-rg.parquet");
        let (vins, years) = mixed_corpus();
        let vin_refs: Vec<Option<&str>> = vins.iter().map(Option::as_deref).collect();
        let full = batch(vec![utf8("vin", &vin_refs), i32s("year", &years)]);
        // Force >= 5 row groups so the W = 3 sliding window advances past the initial fill.
        let rg_size = (full.num_rows() / 5).max(1);
        let props = WriterProperties::builder()
            .set_max_row_group_row_count(Some(rg_size))
            .build();
        let mut w =
            ArrowWriter::try_new(File::create(&src).unwrap(), full.schema(), Some(props)).unwrap();
        w.write(&full).unwrap();
        w.close().unwrap();
        let num_rgs = ParquetRecordBatchReaderBuilder::try_new(File::open(&src).unwrap())
            .unwrap()
            .metadata()
            .num_row_groups();
        assert!(num_rgs >= 5, "expected >= 5 row groups, got {num_rgs}");

        let all = ParquetOpts {
            columns: crate::all_public_ids(Db::embedded())
                .into_iter()
                .map(ColumnSpec::Id)
                .collect(),
            ..ParquetOpts::default()
        };
        let expected = wide(&src, &dir.join("wide.parquet"), all.clone());
        let out = dir.join("compact");
        // Small chunk_rows splits each row group into multiple chunks as well.
        let rows = compact(&src, &out, all, NOW, (rg_size / 2).max(1)).expect("compact");
        assert_eq!(rows.vins, vins.len());
        assert_eq!(assert_joins_to(&out, &expected), rows.vehicles);

        // Verify deadlock freedom even on a 1-thread encoder pool.
        let one_thread = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .expect("1-thread pool");
        let metas = resolve_columns(Db::embedded(), &[ColumnSpec::from(MAKE)]).unwrap();
        let input = CompactInput::open(&src, opts(&[MAKE]), &metas, NOW, rg_size.max(1))
            .unwrap()
            .0;
        let (tx, rx) = mpsc::sync_channel(2);
        let mut seen_rows = 0usize;
        std::thread::scope(|scope| {
            let reader =
                scope.spawn(move || read_compact_inputs(input, rg_size.max(1), tx, &one_thread));
            for chunk in rx {
                let chunk = chunk.expect("chunk");
                seen_rows += chunk.vins.len();
            }
            reader.join().unwrap();
        });
        assert_eq!(seen_rows, vins.len());
    }

    #[test]
    fn encode_columns_handles_active_only_null_only_and_many_nulls() {
        let dir = Scratch::new();
        let encoders = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .expect("pool");
        let props = WriterProperties::builder()
            .set_compression(Compression::SNAPPY)
            .set_statistics_enabled(EnabledStatistics::None)
            .build();
        let run_case = |fields: Vec<Field>, arrays: Vec<ArrayRef>, name: &str| {
            let schema = Arc::new(Schema::new(fields));
            let b = RecordBatch::try_new(schema.clone(), arrays).unwrap();
            let dst = dir.join(name);
            let sink = ParquetSink::with_props(schema.clone(), &dst, props.clone(), None).unwrap();
            let (rows, written) = sink
                .write_parallel(std::iter::once(Ok(b.clone())), 64, &encoders)
                .expect("write_parallel");
            assert_eq!(rows, b.num_rows());
            written.install().expect("install");
            assert_eq!(read_all(&dst), b);
        };

        // Active only.
        run_case(
            vec![
                Field::new("a", DataType::Utf8, true),
                Field::new("b", DataType::Utf8, true),
            ],
            vec![
                Arc::new(StringArray::from(vec![Some("x"), Some("y"), Some("x")])),
                Arc::new(StringArray::from(vec![Some("p"), None, Some("q")])),
            ],
            "active-only.parquet",
        );
        // Null only (> 16 columns to hit with_min_len(16) chunking).
        run_case(
            (0..20)
                .map(|i| Field::new(format!("n{i}"), DataType::Utf8, true))
                .collect(),
            (0..20)
                .map(|_| Arc::new(StringArray::from(vec![None::<&str>; 5])) as ArrayRef)
                .collect(),
            "null-only.parquet",
        );
        // Mixed active + >= 16 null columns.
        let mut fields = vec![
            Field::new("a0", DataType::Utf8, true),
            Field::new("a1", DataType::Int64, true),
        ];
        let mut arrays: Vec<ArrayRef> = vec![
            Arc::new(StringArray::from(vec![
                Some("m"),
                Some("n"),
                Some("m"),
                None,
                Some("n"),
            ])),
            Arc::new(arrow_array::Int64Array::from(vec![
                Some(1),
                Some(2),
                None,
                Some(4),
                Some(5),
            ])),
        ];
        for i in 0..20 {
            fields.push(Field::new(format!("n{i}"), DataType::Utf8, true));
            arrays.push(Arc::new(StringArray::from(vec![None::<&str>; 5])));
        }
        run_case(fields, arrays, "mixed.parquet");
    }

    #[test]
    fn pack_group_8_and_encode_rle_indices_match_reference() {
        fn ref_pack_group_8(buf: &mut Vec<u8>, bit_width: u8, group: &[u16; 8]) {
            let bw = usize::from(bit_width);
            let mut acc: u64 = 0;
            let mut bits: usize = 0;
            for &v in group {
                acc |= u64::from(v) << bits;
                bits += bw;
                while bits >= 8 {
                    buf.push(acc as u8);
                    acc >>= 8;
                    bits -= 8;
                }
            }
            assert_eq!(bits, 0);
        }

        for bw in 0..=16u8 {
            let mask = if bw == 16 {
                u16::MAX
            } else {
                (1u16 << bw).saturating_sub(1)
            };
            let group: [u16; 8] = std::array::from_fn(|i| {
                ((i as u16).wrapping_mul(0x9E37).wrapping_add(0x1357)) & mask
            });
            let mut expected = Vec::new();
            ref_pack_group_8(&mut expected, bw, &group);
            let mut got = vec![0xFFu8; usize::from(bw)];
            pack_group_8(&mut got, bw, &group);
            assert_eq!(got, expected, "pack_group_8 mismatch for bit_width={bw}");
        }

        // Cross MAX_GROUPS = 63 flush boundary (65 groups = 520 values), add a
        // mixed RLE run and a partial trailing group, and compare byte-for-byte
        // with a reference implementation using the old heap-Vec packer.
        for bw in [1u8, 4, 8, 9, 12, 16] {
            let mask = if bw == 16 {
                u16::MAX
            } else {
                (1u16 << bw).saturating_sub(1)
            };
            let mut indices = Vec::new();
            for i in 0..520u16 {
                indices.push(i.wrapping_mul(17).wrapping_add(3) & mask);
            }
            // RLE run long enough to flush pending bit-packed groups.
            indices.extend(std::iter::repeat_n(5 & mask, 20));
            // Trailing partial group (3 values).
            indices.extend([1 & mask, 2 & mask, 3 & mask]);

            let mut got = Vec::new();
            encode_rle_indices(&mut got, bw, &indices);

            let mut expected = Vec::new();
            let mut bp_bytes = Vec::new();
            let mut bp_groups = 0usize;
            let mut pending = [0u16; 8];
            let mut pending_len = 0usize;
            let flush = |out: &mut Vec<u8>, bytes: &mut Vec<u8>, groups: &mut usize| {
                if *groups > 0 {
                    out.push(((*groups << 1) | 1) as u8);
                    out.extend_from_slice(bytes);
                    bytes.clear();
                    *groups = 0;
                }
            };
            let mut i = 0;
            while i < indices.len() {
                let v = indices[i];
                let mut run_end = i + 1;
                while run_end < indices.len() && indices[run_end] == v {
                    run_end += 1;
                }
                let mut run_rem = run_end - i;
                if pending_len > 0 && run_rem >= 8 {
                    let fill = (8 - pending_len).min(run_rem);
                    pending[pending_len..pending_len + fill].fill(v);
                    pending_len += fill;
                    run_rem -= fill;
                    if pending_len == 8 {
                        ref_pack_group_8(&mut bp_bytes, bw, &pending);
                        bp_groups += 1;
                        pending_len = 0;
                        if bp_groups == 63 {
                            flush(&mut expected, &mut bp_bytes, &mut bp_groups);
                        }
                    }
                }
                if run_rem >= 8 {
                    flush(&mut expected, &mut bp_bytes, &mut bp_groups);
                    push_rle_run(&mut expected, bw, v, run_rem);
                } else {
                    for _ in 0..run_rem {
                        pending[pending_len] = v;
                        pending_len += 1;
                        if pending_len == 8 {
                            ref_pack_group_8(&mut bp_bytes, bw, &pending);
                            bp_groups += 1;
                            pending_len = 0;
                            if bp_groups == 63 {
                                flush(&mut expected, &mut bp_bytes, &mut bp_groups);
                            }
                        }
                    }
                }
                i = run_end;
            }
            if pending_len > 0 {
                pending[pending_len..].fill(0);
                ref_pack_group_8(&mut bp_bytes, bw, &pending);
                bp_groups += 1;
            }
            flush(&mut expected, &mut bp_bytes, &mut bp_groups);
            assert_eq!(got, expected, "encode_rle_indices mismatch for bw={bw}");
        }
    }

    #[test]
    fn encode_prim_dict_direct_matches_arrow_writer_and_metadata() {
        use arrow_array::types::Float64Type;
        use arrow_array::{Float64Array, Int64Array};
        use parquet::file::writer::SerializedFileWriter;

        let make_props = |compression: Compression| {
            WriterProperties::builder()
                .set_compression(compression)
                .set_statistics_enabled(EnabledStatistics::None)
                .set_writer_version(WriterVersion::PARQUET_1_0)
                .build()
        };

        let assert_batch_bits_eq = |got: &RecordBatch, want: &RecordBatch| {
            assert_eq!(got.schema(), want.schema());
            assert_eq!(got.num_rows(), want.num_rows());
            for col_idx in 0..got.num_columns() {
                let g = got.column(col_idx);
                let w = want.column(col_idx);
                if g.data_type() == &DataType::Float64 {
                    let gf = g.as_primitive::<Float64Type>();
                    let wf = w.as_primitive::<Float64Type>();
                    assert_eq!(gf.null_count(), wf.null_count());
                    for r in 0..gf.len() {
                        assert_eq!(gf.is_null(r), wf.is_null(r), "col {col_idx} row {r}");
                        if !gf.is_null(r) {
                            assert_eq!(
                                gf.value(r).to_bits(),
                                wf.value(r).to_bits(),
                                "f64 bits mismatch col {col_idx} row {r}: {:016x} vs {:016x}",
                                gf.value(r).to_bits(),
                                wf.value(r).to_bits()
                            );
                        }
                    }
                } else {
                    assert_eq!(g.as_ref(), w.as_ref(), "col {col_idx} mismatch");
                }
            }
        };

        let write_direct_vs_arrow = |batches: &[RecordBatch],
                                     compression: Compression|
         -> Vec<bool> {
            let schema = batches[0].schema();
            let props = make_props(compression);
            let dir = Scratch::new();

            let ref_path = dir.join("ref_prim.parquet");
            {
                let mut w = ArrowWriter::try_new(
                    File::create(&ref_path).unwrap(),
                    schema.clone(),
                    Some(props.clone()),
                )
                .unwrap();
                for b in batches {
                    w.write(b).unwrap();
                }
                w.close().unwrap();
            }

            let direct_path = dir.join("direct_prim.parquet");
            let mut used_direct = Vec::new();
            {
                let arrow = ArrowWriter::try_new(
                    File::create(&direct_path).unwrap(),
                    schema.clone(),
                    Some(props.clone()),
                )
                .unwrap();
                let (mut file, factory): (SerializedFileWriter<File>, _) =
                    arrow.into_serialized_writer().unwrap();
                let writers = factory.create_column_writers(0).unwrap();
                let descrs: Vec<_> = (0..writers.len())
                    .map(|i| file.schema_descr().column(i))
                    .collect();
                let mut group = file.next_row_group().unwrap();
                for (i, mut writer) in writers.into_iter().enumerate() {
                    let descr = &descrs[i];
                    let field = schema.field(i);
                    assert!(can_encode_prim_dict_direct(field, descr, &props));
                    let chunk =
                        match encode_prim_dict_direct(batches, i, field, descr, &props).unwrap() {
                            Some(raw) => {
                                used_direct.push(true);
                                raw
                            }
                            None => {
                                used_direct.push(false);
                                for b in batches {
                                    for leaf in compute_leaves(field, b.column(i)).unwrap() {
                                        writer.write(&leaf).unwrap();
                                    }
                                }
                                EncodedChunk::Arrow(writer.close().unwrap())
                            }
                        };
                    chunk.append_to_row_group(&mut group).unwrap();
                }
                group.close().unwrap();
                file.close().unwrap();
            }

            let reader_opts = parquet::arrow::arrow_reader::ArrowReaderOptions::new()
                .with_page_index_policy(parquet::file::metadata::PageIndexPolicy::Optional);
            let ref_builder = ParquetRecordBatchReaderBuilder::try_new_with_options(
                File::open(&ref_path).unwrap(),
                reader_opts.clone(),
            )
            .unwrap();
            let direct_builder = ParquetRecordBatchReaderBuilder::try_new_with_options(
                File::open(&direct_path).unwrap(),
                reader_opts,
            )
            .unwrap();
            assert_eq!(ref_builder.schema(), direct_builder.schema());
            assert_eq!(
                ref_builder.metadata().num_row_groups(),
                direct_builder.metadata().num_row_groups()
            );

            let ref_rg = ref_builder.metadata().row_group(0);
            let direct_rg = direct_builder.metadata().row_group(0);
            assert_eq!(ref_rg.num_rows(), direct_rg.num_rows());
            for (i, &was_direct) in used_direct.iter().enumerate() {
                let dm = direct_rg.column(i);
                assert_eq!(dm.num_values(), ref_rg.column(i).num_values());
                assert!(dm.statistics().is_none());
                if was_direct {
                    assert_eq!(dm.compression(), compression);
                    assert!(dm.dictionary_page_offset().is_some());
                    assert!(dm.data_page_offset() > dm.dictionary_page_offset().unwrap());
                    let encs: Vec<Encoding> = dm.encodings().collect();
                    assert!(encs.contains(&Encoding::RLE_DICTIONARY), "{encs:?}");
                    assert!(encs.contains(&Encoding::PLAIN), "{encs:?}");
                    assert!(encs.contains(&Encoding::RLE), "{encs:?}");
                    let oi = direct_builder
                        .metadata()
                        .offset_index()
                        .expect("offset index");
                    assert_eq!(oi[0][i].page_locations.len(), 1);
                    let loc = &oi[0][i].page_locations[0];
                    assert_eq!(loc.offset, dm.data_page_offset());
                    assert_eq!(loc.first_row_index, 0);
                    assert!(loc.compressed_page_size > 0);
                }
            }

            let got = read_all(&direct_path);
            let want = read_all(&ref_path);
            assert_batch_bits_eq(&got, &want);
            used_direct
        };

        let nan_a = f64::from_bits(0x7FF8_0000_0000_0001);
        let nan_b = f64::from_bits(0x7FF8_0000_0000_1234);
        let neg_nan = f64::from_bits(0xFFF8_0000_0000_0001);

        for compression in [Compression::SNAPPY, Compression::UNCOMPRESSED] {
            let n = 250usize;
            let cols: Vec<(Field, ArrayRef)> = vec![
                // Int32: all-null, constant, const+nulls, 2, 16, 200 distinct.
                (
                    Field::new("i32_all_null", DataType::Int32, true),
                    Arc::new(Int32Array::from(vec![None::<i32>; n])),
                ),
                (
                    Field::new("i32_const", DataType::Int32, true),
                    Arc::new(Int32Array::from(vec![Some(2024); n])),
                ),
                (
                    Field::new("i32_const_nulls", DataType::Int32, true),
                    Arc::new(Int32Array::from(
                        (0..n)
                            .map(|i| (i % 4 != 0).then_some(-2025))
                            .collect::<Vec<_>>(),
                    )),
                ),
                (
                    Field::new("i32_two", DataType::Int32, true),
                    Arc::new(Int32Array::from(
                        (0..n)
                            .map(|i| Some(if i % 3 == 0 { i32::MIN } else { i32::MAX }))
                            .collect::<Vec<_>>(),
                    )),
                ),
                (
                    Field::new("i32_16", DataType::Int32, true),
                    Arc::new(Int32Array::from(
                        (0..n)
                            .map(|i| Some((i % 16) as i32 - 8))
                            .collect::<Vec<_>>(),
                    )),
                ),
                (
                    Field::new("i32_200", DataType::Int32, true),
                    Arc::new(Int32Array::from(
                        (0..n)
                            .map(|i| (i % 11 != 0).then_some((i % 200) as i32 - 100))
                            .collect::<Vec<_>>(),
                    )),
                ),
                // Int64: all-null, constant, const+nulls, 2, 16, 200 distinct.
                (
                    Field::new("i64_all_null", DataType::Int64, true),
                    Arc::new(Int64Array::from(vec![None::<i64>; n])),
                ),
                (
                    Field::new("i64_const", DataType::Int64, true),
                    Arc::new(Int64Array::from(vec![Some(42_000_000_000i64); n])),
                ),
                (
                    Field::new("i64_const_nulls", DataType::Int64, true),
                    Arc::new(Int64Array::from(
                        (0..n)
                            .map(|i| (i % 5 != 0).then_some(-9_000_000_000i64))
                            .collect::<Vec<_>>(),
                    )),
                ),
                (
                    Field::new("i64_two", DataType::Int64, true),
                    Arc::new(Int64Array::from(
                        (0..n)
                            .map(|i| Some(if i % 2 == 0 { i64::MIN } else { i64::MAX }))
                            .collect::<Vec<_>>(),
                    )),
                ),
                (
                    Field::new("i64_16", DataType::Int64, true),
                    Arc::new(Int64Array::from(
                        (0..n)
                            .map(|i| Some(((i % 16) as i64) * 1_000_000_000 - 1))
                            .collect::<Vec<_>>(),
                    )),
                ),
                (
                    Field::new("i64_200", DataType::Int64, true),
                    Arc::new(Int64Array::from(
                        (0..n)
                            .map(|i| (i % 13 != 0).then_some(((i % 200) as i64) << 33 | i as i64))
                            .collect::<Vec<_>>(),
                    )),
                ),
                // Float64: all-null, constant, const+nulls, 2, 16, 200 distinct, -0.0/+0.0/NaNs.
                (
                    Field::new("f64_all_null", DataType::Float64, true),
                    Arc::new(Float64Array::from(vec![None::<f64>; n])),
                ),
                (
                    Field::new("f64_const", DataType::Float64, true),
                    Arc::new(Float64Array::from(vec![Some(3.5); n])),
                ),
                (
                    Field::new("f64_const_nulls", DataType::Float64, true),
                    Arc::new(Float64Array::from(
                        (0..n)
                            .map(|i| (i % 3 != 0).then_some(-0.0))
                            .collect::<Vec<_>>(),
                    )),
                ),
                (
                    Field::new("f64_two", DataType::Float64, true),
                    Arc::new(Float64Array::from(
                        (0..n)
                            .map(|i| Some(if i % 2 == 0 { 0.0 } else { -0.0 }))
                            .collect::<Vec<_>>(),
                    )),
                ),
                (
                    Field::new("f64_16", DataType::Float64, true),
                    Arc::new(Float64Array::from(
                        (0..n)
                            .map(|i| Some((1u64 << (i % 16)) as f64))
                            .collect::<Vec<_>>(),
                    )),
                ),
                (
                    Field::new("f64_200", DataType::Float64, true),
                    Arc::new(Float64Array::from(
                        (0..n)
                            .map(|i| {
                                if i % 11 == 0 {
                                    None
                                } else {
                                    Some((i % 200) as f64 * 0.25)
                                }
                            })
                            .collect::<Vec<_>>(),
                    )),
                ),
                (
                    Field::new("f64_special", DataType::Float64, true),
                    Arc::new(Float64Array::from(
                        (0..n)
                            .map(|i| match i % 7 {
                                0 => None,
                                1 => Some(0.0),
                                2 => Some(-0.0),
                                3 => Some(nan_a),
                                4 => Some(nan_b),
                                5 => Some(neg_nan),
                                _ => Some(f64::NEG_INFINITY),
                            })
                            .collect::<Vec<_>>(),
                    )),
                ),
            ];
            let schema = Arc::new(Schema::new(
                cols.iter().map(|(f, _)| f.clone()).collect::<Vec<_>>(),
            ));
            let batch =
                RecordBatch::try_new(schema, cols.into_iter().map(|(_, a)| a).collect()).unwrap();
            let used = write_direct_vs_arrow(&[batch], compression);
            assert!(used.iter().all(|&u| u), "expected all direct: {used:?}");

            // Multi-batch sliced arrays with non-zero offsets.
            let b_schema = Arc::new(Schema::new(vec![
                Field::new("s_i32", DataType::Int32, true),
                Field::new("s_i64", DataType::Int64, true),
                Field::new("s_f64", DataType::Float64, true),
            ]));
            let i32_1 =
                Int32Array::from(vec![Some(99), Some(1), None, Some(1), Some(-2), Some(88)]);
            let i32_2 = Int32Array::from(vec![Some(77), None, None, Some(3), Some(1), Some(-2)]);
            let i64_1 = Int64Array::from(vec![
                Some(99),
                Some(10),
                None,
                Some(10),
                Some(-20),
                Some(88),
            ]);
            let i64_2 = Int64Array::from(vec![
                Some(77),
                None,
                None,
                Some(i64::MAX),
                Some(10),
                Some(i64::MIN),
            ]);
            let f64_1 = Float64Array::from(vec![
                Some(9.0),
                Some(0.0),
                None,
                Some(-0.0),
                Some(nan_a),
                Some(8.0),
            ]);
            let f64_2 = Float64Array::from(vec![
                Some(7.0),
                None,
                None,
                Some(nan_b),
                Some(0.0),
                Some(neg_nan),
            ]);
            let b1 = RecordBatch::try_new(
                b_schema.clone(),
                vec![
                    Arc::new(i32_1.slice(1, 4)) as ArrayRef,
                    Arc::new(i64_1.slice(1, 4)) as ArrayRef,
                    Arc::new(f64_1.slice(1, 4)) as ArrayRef,
                ],
            )
            .unwrap();
            let b2 = RecordBatch::try_new(
                b_schema,
                vec![
                    Arc::new(i32_2.slice(2, 4)) as ArrayRef,
                    Arc::new(i64_2.slice(2, 4)) as ArrayRef,
                    Arc::new(f64_2.slice(2, 4)) as ArrayRef,
                ],
            )
            .unwrap();
            let used = write_direct_vs_arrow(&[b1, b2], compression);
            assert!(used.iter().all(|&u| u), "expected all direct: {used:?}");

            // > 4096 distinct values must cleanly fall back to ArrowColumnWriter.
            let high_schema = Arc::new(Schema::new(vec![
                Field::new("h_i32", DataType::Int32, true),
                Field::new("h_i64", DataType::Int64, true),
                Field::new("h_f64", DataType::Float64, true),
            ]));
            let high_batch = RecordBatch::try_new(
                high_schema,
                vec![
                    Arc::new(Int32Array::from_iter_values(0..4100i32)) as ArrayRef,
                    Arc::new(Int64Array::from_iter_values(0..4100i64)) as ArrayRef,
                    Arc::new(Float64Array::from_iter_values((0..4100).map(|i| i as f64)))
                        as ArrayRef,
                ],
            )
            .unwrap();
            let used = write_direct_vs_arrow(&[high_batch], compression);
            assert_eq!(used, vec![false, false, false]);
        }

        // Empty batch returns None; tiny dictionary_page_size_limit falls back cleanly.
        let dir = Scratch::new();
        let tiny_props = WriterProperties::builder()
            .set_compression(Compression::SNAPPY)
            .set_statistics_enabled(EnabledStatistics::None)
            .set_dictionary_page_size_limit(16)
            .build();
        let schema = Arc::new(Schema::new(vec![
            Field::new("big_i32", DataType::Int32, true),
            Field::new("big_i64", DataType::Int64, true),
            Field::new("big_f64", DataType::Float64, true),
        ]));
        let arrow = ArrowWriter::try_new(
            File::create(dir.join("tmp_prim.parquet")).unwrap(),
            schema.clone(),
            Some(tiny_props.clone()),
        )
        .unwrap();
        let (file, _) = arrow.into_serialized_writer().unwrap();
        let empty = RecordBatch::new_empty(schema.clone());
        let big = RecordBatch::try_new(
            schema.clone(),
            vec![
                Arc::new(Int32Array::from_iter_values(0..5)) as ArrayRef,
                Arc::new(Int64Array::from_iter_values(0..5)) as ArrayRef,
                Arc::new(Float64Array::from_iter_values((0..5).map(|i| i as f64))) as ArrayRef,
            ],
        )
        .unwrap();
        for i in 0..3 {
            let descr = file.schema_descr().column(i);
            let field = schema.field(i);
            assert!(encode_prim_dict_direct(
                std::slice::from_ref(&empty),
                i,
                field,
                &descr,
                &tiny_props
            )
            .unwrap()
            .is_none());
            assert!(encode_prim_dict_direct(
                &[if i == 0 { big.clone() } else { big.slice(0, 3) }],
                i,
                field,
                &descr,
                &tiny_props
            )
            .unwrap()
            .is_none());
        }

        // Ineligible columns.
        let check_ineligible = |field: Field, props: WriterProperties| {
            let s = Arc::new(Schema::new(vec![field.clone()]));
            let a = ArrowWriter::try_new(
                File::create(dir.join("inelig_prim.parquet")).unwrap(),
                s,
                Some(props.clone()),
            )
            .unwrap();
            let (f, _) = a.into_serialized_writer().unwrap();
            let descr = f.schema_descr().column(0);
            assert!(!can_encode_prim_dict_direct(&field, &descr, &props));
        };
        let base = make_props(Compression::SNAPPY);
        check_ineligible(Field::new("nn", DataType::Int32, false), base.clone());
        check_ineligible(Field::new("u64", DataType::UInt64, true), base.clone());
        check_ineligible(Field::new("f32", DataType::Float32, true), base.clone());
        check_ineligible(Field::new("s", DataType::Utf8, true), base);
        check_ineligible(
            Field::new("nodict", DataType::Int64, true),
            WriterProperties::builder()
                .set_compression(Compression::SNAPPY)
                .set_statistics_enabled(EnabledStatistics::None)
                .set_column_dictionary_enabled(ColumnPath::from("nodict"), false)
                .build(),
        );
        check_ineligible(
            Field::new("lz4", DataType::Float64, true),
            make_props(Compression::LZ4_RAW),
        );
        check_ineligible(
            Field::new("v2", DataType::Int32, true),
            WriterProperties::builder()
                .set_compression(Compression::SNAPPY)
                .set_statistics_enabled(EnabledStatistics::None)
                .set_writer_version(WriterVersion::PARQUET_2_0)
                .build(),
        );
        check_ineligible(
            Field::new("stats", DataType::Int64, true),
            WriterProperties::builder()
                .set_compression(Compression::SNAPPY)
                .set_statistics_enabled(EnabledStatistics::Chunk)
                .build(),
        );
        check_ineligible(
            Field::new("bf", DataType::Float64, true),
            WriterProperties::builder()
                .set_compression(Compression::SNAPPY)
                .set_statistics_enabled(EnabledStatistics::None)
                .set_column_bloom_filter_enabled(ColumnPath::from("bf"), true)
                .build(),
        );

        // Verify lazy table/index allocation and slot tag invariants across table growth.
        let mut dict = DirectPrimDict::<8>::new(2048, DIRECT_DICT_MAX_BYTES);
        assert!(dict.push(1.0_f64.to_bits()));
        assert!(dict.slots.is_none());
        assert!(dict.indices.is_empty());
        assert!(dict.push(1.0_f64.to_bits()));
        assert!(dict.slots.is_none());
        assert!(dict.indices.is_empty());
        assert!(dict.push(2.0_f64.to_bits()));
        assert_eq!(dict.slots.as_ref().expect("allocated").len(), 64);
        assert_eq!(dict.indices, vec![0, 0, 1]);
        for k in 0..300u64 {
            assert!(dict.push(((1u64 << (k % 52)) as f64).to_bits() ^ k));
        }
        let slots = dict.slots.as_ref().expect("allocated");
        assert!(slots.len() > 64);
        for &slot in slots.iter() {
            if slot != 0 {
                let idx = ((slot & 0xFFFF) - 1) as usize;
                let h = fib_hash_u64(dict.vals[idx]);
                assert_eq!(slot & 0xFFFF_0000, (h as u32) & 0xFFFF_0000);
            }
        }
    }

    #[test]
    fn direct_snappy_encoders_round_trip_exact_bytes() {
        let mut scratch = SnappyScratch::default();
        let mut dec = snap::raw::Decoder::new();

        // 17-byte VINs: identical runs (>63B), sorted prefix matches, random mismatches, def_prefix.
        let mut vins = Vec::new();
        for _ in 0..10 {
            vins.extend_from_slice(b"1HGCM82633A004352");
        }
        vins.extend_from_slice(b"1HGCM82633A004353");
        vins.extend_from_slice(b"1HGCM82633A999999");
        vins.extend_from_slice(b"5YJSA1E26MF412345");
        vins.extend_from_slice(b"5YJSA1E26MF412346");
        vins.extend_from_slice(b"WBAVL1C5XEVY12345");
        let n = vins.len() / 17;
        for def_prefix in [&[][..], &[0x1E, 0x01][..]] {
            let mut expected = Vec::from(def_prefix);
            for i in 0..n {
                expected.extend_from_slice(&17u32.to_le_bytes());
                expected.extend_from_slice(&vins[i * 17..(i + 1) * 17]);
            }
            let (compressed, uncomp) = compress_vins_17_snappy(&vins, n, def_prefix, &mut scratch);
            assert_eq!(uncomp, expected.len());
            let decoded = dec.decompress_vec(&compressed).expect("valid snappy");
            assert_eq!(decoded, expected);
        }

        // UInt64: identical runs (>64B), monotonic (+1), 2-byte/3-byte diffs, full random diffs.
        #[cfg(target_endian = "little")]
        {
            let mut vals: Vec<u64> = Vec::new();
            vals.extend(std::iter::repeat_n(42u64, 20));
            vals.extend(100..115u64);
            vals.push(0x0000_0000_0000_1234);
            vals.push(0x0000_0000_0000_5678);
            vals.push(0x0000_0000_0099_5678);
            vals.push(0xFEDC_BA98_7654_3210);
            vals.push(0x0123_4567_89AB_CDEF);
            let mut raw = Vec::with_capacity(vals.len() * 8);
            for &v in &vals {
                raw.extend_from_slice(&v.to_le_bytes());
            }
            let (compressed, uncomp) = compress_u64_snappy(&raw, vals.len(), &mut scratch);
            assert_eq!(uncomp, raw.len());
            let decoded = dec.decompress_vec(&compressed).expect("valid snappy");
            assert_eq!(decoded, raw);
        }
    }

    #[test]
    fn direct_vehicle_batch_handles_gaps_merges_and_overflow() {
        let dir = Scratch::new();
        let out = dir.join("direct.parquet");
        let schema = Arc::new(Schema::new(vec![
            Field::new(VEHICLE_ID, DataType::UInt64, false),
            Field::new("yr", DataType::Int32, true),
            Field::new("make", DataType::Utf8, true),
            Field::new("desc", DataType::Utf8, true),
            Field::new("num", DataType::Int64, true),
        ]));
        let metas = vec![
            IdMeta {
                id: 26,
                name: "make".into(),
                dtype: IdsDType::Str,
            },
            IdMeta {
                id: 196,
                name: "desc".into(),
                dtype: IdsDType::Str,
            },
            IdMeta {
                id: 9,
                name: "num".into(),
                dtype: IdsDType::Int,
            },
        ];
        // Batch 0: leading nulls, single constant value in `make`, plain `desc`, int `num`.
        let mut b0 = DirectVehicleBatch::new(&metas, false, 4);
        b0.ids = vec![10, 11, 12];
        b0.model_years.push_i32_opt(0, None);
        b0.model_years.push_i32_opt(1, Some(2020));
        b0.model_years.push_i32_opt(2, Some(2020));
        b0.cols[0].push_str(1, "HONDA", 4);
        b0.cols[0].push_str(2, "HONDA", 4);
        b0.cols[1].push_str(0, "D0", 4);
        b0.cols[1].push_str(2, "D2", 4);
        b0.cols[2].push_int(0, "not-an-int");
        b0.cols[2].push_int(1, "42");
        b0.rows = 3;
        b0.finish_rows();

        // Batch 1: introduces new values across `model_years`, `make`, and `num`.
        let mut b1 = DirectVehicleBatch::new(&metas, false, 4);
        b1.ids = vec![13, 14];
        b1.model_years.push_i32_opt(0, Some(2021));
        b1.cols[0].push_str(0, "FORD", 4);
        b1.cols[0].push_str(1, "HONDA", 4);
        b1.cols[1].push_str(1, "D4", 4);
        b1.cols[2].push_int(0, "99");
        b1.rows = 2;
        b1.finish_rows();

        let props = WriterProperties::builder()
            .set_compression(Compression::SNAPPY)
            .set_statistics_enabled(EnabledStatistics::None)
            .set_column_dictionary_enabled(ColumnPath::from(VEHICLE_ID), false)
            .set_column_dictionary_enabled(ColumnPath::from("desc"), false)
            .build();
        let sink = ParquetSink::with_props(schema.clone(), &out, props, None).unwrap();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let (rows, written) = sink
            .write_direct_parallel(
                &schema,
                vec![Ok(b0), Ok(b1)].into_iter(),
                VEHICLE_ROW_GROUP,
                &pool,
            )
            .unwrap();
        written.install().unwrap();
        assert_eq!(rows, 5);
        let got = read_all(&out);
        assert_eq!(
            got.column(1)
                .as_primitive::<Int32Type>()
                .iter()
                .collect::<Vec<_>>(),
            vec![None, Some(2020), Some(2020), Some(2021), None]
        );
        assert_eq!(
            col_utf8(&got, "make"),
            vec![
                None,
                Some("HONDA".into()),
                Some("HONDA".into()),
                Some("FORD".into()),
                Some("HONDA".into()),
            ]
        );
        assert_eq!(
            col_utf8(&got, "desc"),
            vec![
                Some("D0".into()),
                None,
                Some("D2".into()),
                None,
                Some("D4".into())
            ]
        );
        assert_eq!(
            got.column(4)
                .as_primitive::<arrow_array::types::Int64Type>()
                .iter()
                .collect::<Vec<_>>(),
            vec![None, Some(42), None, Some(99), None]
        );

        // Overflow path: pushing >4096 distinct entries transitions cleanly to OverflowUtf8.
        let mut overflow = VehicleCol::empty(IdsDType::Str, true);
        for i in 0..(DIRECT_DICT_MAX_ENTRIES + 5) {
            overflow.push_str(i, &format!("v{i}"), 64);
        }
        assert!(matches!(overflow, VehicleCol::OverflowUtf8 { .. }));
        let arr = overflow.to_arrow_array(&DataType::Utf8);
        assert_eq!(arr.len(), DIRECT_DICT_MAX_ENTRIES + 5);
        assert_eq!(arr.as_string::<i32>().value(0), "v0");
        assert_eq!(
            arr.as_string::<i32>().value(DIRECT_DICT_MAX_ENTRIES + 4),
            format!("v{}", DIRECT_DICT_MAX_ENTRIES + 4)
        );
    }

    #[cfg(unix)]
    #[test]
    fn v2_direct_reader_handles_dict_plain_utf8_multibatch_and_fallbacks() {
        let dir = Scratch::new();
        let write_file = |name: &str,
                          vals: Vec<Option<String>>,
                          version: WriterVersion,
                          year_col: bool|
         -> PathBuf {
            let path = dir.join(name);
            let mut fields = vec![Field::new("vin", DataType::Utf8, true)];
            let mut cols: Vec<ArrayRef> = vec![Arc::new(StringArray::from(vals.clone()))];
            if year_col {
                fields.push(Field::new("model_year", DataType::Int32, true));
                cols.push(Arc::new(Int32Array::from(vec![Some(2020); vals.len()])));
            }
            let schema = Arc::new(Schema::new(fields));
            let batch = RecordBatch::try_new(schema.clone(), cols).expect("batch");
            let props = WriterProperties::builder()
                .set_writer_version(version)
                .set_compression(Compression::SNAPPY)
                .set_data_page_row_count_limit(200)
                .build();
            let file = File::create(&path).expect("create");
            let mut w = ArrowWriter::try_new(file, schema, Some(props)).expect("writer");
            w.write(&batch).expect("write");
            w.close().expect("close");
            path
        };
        let read_all = |path: &Path, batch_size: usize| -> (bool, Vec<String>) {
            let file = File::open(path).expect("open");
            let meta = ArrowReaderMetadata::load(&file, ArrowReaderOptions::default()).expect("md");
            let (tx, rx) = mpsc::channel();
            let used =
                try_stream_rg_v2_strings(&file, &meta, 0, 0, batch_size, &tx).expect("direct");
            drop(tx);
            let mut out = Vec::new();
            for msg in rx {
                match msg.expect("ok") {
                    Some(chunk) => {
                        let arr = chunk.vins.as_string::<i32>();
                        for i in 0..arr.len() {
                            out.push(arr.value(i).to_string());
                        }
                    }
                    None => break,
                }
            }
            (used, out)
        };

        // Case 1: DATA_PAGE_V2 mixed dict + plain + non-ASCII UTF-8 + multi-batch split.
        let mut mixed: Vec<Option<String>> = Vec::with_capacity(1_500);
        for i in 0..300 {
            mixed.push(Some(format!("1HGCM82633A{:06}", i % 5)));
        }
        for i in 0..1_200 {
            let s = if i == 50 {
                "CAFÉ1234567890123".to_string()
            } else {
                format!("ZZZ{i:014}")
            };
            mixed.push(Some(s));
        }
        let v2_path = write_file(
            "v2.parquet",
            mixed.clone(),
            WriterVersion::PARQUET_2_0,
            false,
        );
        let (used, got) = read_all(&v2_path, 350);
        assert!(used, "expected DATA_PAGE_V2 fast path to fire");
        assert_eq!(
            got,
            mixed.into_iter().map(Option::unwrap).collect::<Vec<_>>()
        );

        // Case 2: Nulls trigger clean fallback (Ok(false)) with zero emitted chunks.
        let nulls = vec![Some("1HGCM82633A004352".to_string()), None];
        let null_path = write_file("nulls.parquet", nulls, WriterVersion::PARQUET_2_0, false);
        let (used_null, got_null) = read_all(&null_path, 16);
        assert!(!used_null);
        assert!(got_null.is_empty());

        // Case 3: DATA_PAGE v1 triggers clean fallback (Ok(false)).
        let v1_vals = vec![Some("1HGCM82633A004352".to_string()); 50];
        let v1_path = write_file("v1.parquet", v1_vals, WriterVersion::PARQUET_1_0, false);
        let (used_v1, got_v1) = read_all(&v1_path, 16);
        assert!(!used_v1);
        assert!(got_v1.is_empty());

        // Case 4: `year_col.is_some()` skips fast path via `spawn_row_group_reader`.
        let yr_path = write_file(
            "yr.parquet",
            vec![Some("1HGCM82633A004352".to_string()); 50],
            WriterVersion::PARQUET_2_0,
            true,
        );
        let yr_file = File::open(&yr_path).expect("open");
        let yr_meta =
            ArrowReaderMetadata::load(&yr_file, ArrowReaderOptions::default()).expect("md");
        let mask = ProjectionMask::roots(yr_meta.parquet_schema(), [0, 1]);
        let spec = FilePrefetch {
            path: yr_path,
            file: Arc::new(yr_file),
            metadata: yr_meta,
            mask,
            vin_file_col: 0,
            vin_col: 0,
            year_col: Some(1),
            batch_size: 32,
        };
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .expect("pool");
        let rx = spawn_row_group_reader(&spec, 0, &pool);
        let mut rows = 0usize;
        for msg in rx {
            match msg.expect("ok") {
                Some(c) => {
                    assert!(c.years.is_some());
                    rows += c.vins.len();
                }
                None => break,
            }
        }
        assert_eq!(rows, 50);
    }

    #[cfg(unix)]
    #[test]
    fn decompress_snappy_fast_matches_snap_reference_and_rejects_malformed() {
        let mut enc = snap::raw::Encoder::new();
        let mut out = Vec::new();
        let check = |raw: &[u8], out: &mut Vec<u8>, enc: &mut snap::raw::Encoder| {
            let comp = enc.compress_vec(raw).expect("compress");
            assert!(decompress_snappy_fast(&comp, out, raw.len()).expect("decompress"));
            assert_eq!(out.as_slice(), raw);
            // Wrong expected length returns Ok(false).
            assert!(!decompress_snappy_fast(&comp, out, raw.len() + 1).expect("mismatch"));
        };

        // Empty and literal lengths 1..=60 and >60 (extended 1-byte / 2-byte).
        check(b"", &mut out, &mut enc);
        let pseudo: Vec<u8> = (0..1024).map(|i| (i * 73 + 19) as u8).collect();
        for len in (1..=65).chain([128, 255, 256, 300, 1024]) {
            check(&pseudo[..len], &mut out, &mut enc);
        }

        // Overlapping RLE copies for offsets 1, 2, 3, 4, 7, 8.
        for offset in [1usize, 2, 3, 4, 7, 8] {
            let pat: Vec<u8> = (0..offset).map(|i| b'A' + i as u8).collect();
            let raw: Vec<u8> = pat.iter().copied().cycle().take(128).collect();
            check(&raw, &mut out, &mut enc);
        }

        // Copy1 (offset < 2048), Copy2 (offset >= 2048), and direct Copy1+short literal fusion.
        let mut copy1_lit = Vec::new();
        copy1_lit.extend_from_slice(b"1HGCM82633A004352");
        copy1_lit.extend_from_slice(b"1HGCM82633A004353");
        copy1_lit.extend_from_slice(b"1HGCM82633A004354");
        check(&copy1_lit, &mut out, &mut enc);

        let mut scratch = SnappyScratch::default();
        let mut vins = Vec::new();
        for i in 0..40u8 {
            let mut v = *b"1HGCM82633A004350";
            v[15] = b'0' + (i / 10);
            v[16] = b'0' + (i % 10);
            vins.extend_from_slice(&v);
        }
        let (vins_comp, vins_uncomp) = compress_vins_17_snappy(&vins, 40, &[], &mut scratch);
        let vins_ref = snap::raw::Decoder::new()
            .decompress_vec(&vins_comp)
            .expect("ref");
        assert!(decompress_snappy_fast(&vins_comp, &mut out, vins_uncomp).expect("vins"));
        assert_eq!(out, vins_ref);

        // Overlapping Copy2 (offset=21, len=42/63) and fused 17..=32 B literals.
        for dup_count in [3usize, 4, 8] {
            let mut dups = Vec::new();
            for _ in 0..dup_count {
                dups.extend_from_slice(b"1HGCM82633A004352");
            }
            for i in 0..8u8 {
                let mut v = *b"2T1BURHE0JC000000";
                v[16] = b'0' + i;
                dups.extend_from_slice(&v);
            }
            let (comp, uncomp) = compress_vins_17_snappy(&dups, dup_count + 8, &[], &mut scratch);
            let expected = snap::raw::Decoder::new()
                .decompress_vec(&comp)
                .expect("ref");
            assert!(decompress_snappy_fast(&comp, &mut out, uncomp).expect("dups"));
            assert_eq!(out, expected);
        }

        // Copy2 (offset > 2048) and Copy4 (offset > 65535).
        let mut copy2 = (0..3000u32).map(|i| (i * 31 + 7) as u8).collect::<Vec<_>>();
        let head2 = copy2[..64].to_vec();
        copy2.extend_from_slice(&head2);
        check(&copy2, &mut out, &mut enc);

        // Manually crafted Copy4 (tag 0x03 | ((len-1)<<2)) referencing offset 70000.
        let mut copy4_raw = vec![0xAAu8; 70_020];
        for (i, b) in copy4_raw.iter_mut().take(32).enumerate() {
            *b = i as u8;
        }
        copy4_raw.extend_from_slice(&(0..20u8).collect::<Vec<_>>());
        let mut copy4_comp = Vec::new();
        let mut n = copy4_raw.len() as u32;
        loop {
            let mut byte = (n & 0x7F) as u8;
            n >>= 7;
            if n != 0 {
                byte |= 0x80;
            }
            copy4_comp.push(byte);
            if n == 0 {
                break;
            }
        }
        // Literal of 70_020 bytes: code 62 (3-byte length).
        copy4_comp.push(62 << 2);
        copy4_comp.extend_from_slice(&(70_019u32).to_le_bytes()[..3]);
        copy4_comp.extend_from_slice(&copy4_raw[..70_020]);
        // Copy4 of length 20 from offset 70_020.
        copy4_comp.push((19 << 2) | 3);
        copy4_comp.extend_from_slice(&(70_020u32).to_le_bytes());
        assert!(decompress_snappy_fast(&copy4_comp, &mut out, copy4_raw.len()).expect("copy4"));
        assert_eq!(out, copy4_raw);

        // Malformed inputs.
        assert!(decompress_snappy_fast(&[], &mut out, 0).is_err());
        assert!(decompress_snappy_fast(&[0x80, 0x80, 0x80, 0x80, 0x80], &mut out, 0).is_err());
        assert!(decompress_snappy_fast(&[0, 1], &mut out, 0).is_err());
        // Copy1 with offset 0.
        assert!(decompress_snappy_fast(&[4, 0x01, 0x00], &mut out, 4).is_err());
        // Copy1 with offset > written.
        assert!(decompress_snappy_fast(&[5, 0x00, b'a', 0x01, 0x02], &mut out, 5).is_err());
        // Truncated literal.
        assert!(decompress_snappy_fast(&[5, 0x10, b'a'], &mut out, 5).is_err());
        // Short output length mismatch.
        assert!(decompress_snappy_fast(&[5, 0x00, b'a'], &mut out, 5).is_err());
        // Truncated copy2/copy4.
        assert!(decompress_snappy_fast(&[2, 0x02, 0x01], &mut out, 2).is_err());
        assert!(decompress_snappy_fast(&[2, 0x03, 0x01, 0x00], &mut out, 2).is_err());
    }

    #[test]
    fn compress_page_slice_tiny_snappy_matches_reference() {
        let mut scratch = SnappyScratch::default();
        let mut dec = snap::raw::Decoder::new();
        let data: Vec<u8> = (0..64u8)
            .map(|i| i.wrapping_mul(37).wrapping_add(11))
            .collect();
        for len in 0..=60 {
            let (comp, uncomp) =
                compress_page_slice(&data[..len], Compression::SNAPPY, &mut scratch)
                    .expect("compress");
            assert_eq!(uncomp, len);
            let round = dec.decompress_vec(&comp).expect("valid snappy");
            assert_eq!(round, &data[..len]);
        }
        // Verify 61 B falls through to snap encoder properly.
        let (comp, uncomp) =
            compress_page_slice(&data[..61], Compression::SNAPPY, &mut scratch).expect("compress");
        assert_eq!(uncomp, 61);
        assert_eq!(
            dec.decompress_vec(&comp).expect("valid snappy"),
            &data[..61]
        );
    }
}
