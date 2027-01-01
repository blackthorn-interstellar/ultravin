//! Projected batch decode: one typed column per requested element.
//!
//! The columnar paths (`arrow_io`, and `parquet_io` on top of it) decode a chunk
//! of rows and keep only the caller-named elements, emitted as parallel typed
//! columns instead of per-VIN element lists. A column is requested by
//! [`ColumnSpec`] — the stable vPIC `element_id`, or the variable name. Ids are
//! the durable key: a monthly NHTSA dump that renames a variable cannot silently
//! break a pipeline pinned to them.

use crate::db::Db;
use crate::hash::{DenseElementLookup, ElementSet, IntSet};
use crate::public_decode;

/// Value type of a projected column, taken from the element's vPIC `data_type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdsDType {
    /// `data_type` `lookup` or `string` — kept as text.
    Str,
    /// `data_type` `int`.
    Int,
    /// `data_type` `decimal`.
    Float,
}

/// Resolved request for one element id: its column type and output name.
#[derive(Debug, Clone)]
pub struct IdMeta {
    pub id: i32,
    pub dtype: IdsDType,
    /// The variable name (the column label in dataset output).
    pub name: String,
}

/// One requested output column: a vPIC `element_id`, or a variable name.
///
/// The id is the stable key — a monthly NHTSA dump that renames a variable
/// cannot break a pipeline pinned to ids — so a long-lived job should prefer it.
/// The name is what a human reads off `ultravin.ELEMENTS`, and is matched
/// exactly (case-sensitively), as the archive spells it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColumnSpec {
    Id(i32),
    Name(String),
}

impl From<i32> for ColumnSpec {
    fn from(id: i32) -> ColumnSpec {
        ColumnSpec::Id(id)
    }
}

impl From<&str> for ColumnSpec {
    fn from(name: &str) -> ColumnSpec {
        ColumnSpec::Name(name.to_string())
    }
}

/// Validate requested columns against the embedded archive.
///
/// A column that does not exist, is private, or never reaches decode output is a
/// caller mistake worth failing on up front — not a silent all-null column. So is
/// asking for the same element twice, however it was spelled: two ways to name
/// one element still produce one column.
pub fn resolve_columns(db: &Db, columns: &[ColumnSpec]) -> Result<Vec<IdMeta>, String> {
    let mut metas = Vec::with_capacity(columns.len());
    let mut seen = IntSet::<i32>::default();
    for spec in columns {
        let e = match spec {
            ColumnSpec::Id(id) => db.element_by_id(*id).ok_or_else(|| {
                format!(
                    "unknown element_id {id}; valid ids are in ultravin.ELEMENTS \
                     (pin element_id, not variable name)"
                )
            })?,
            // The element table is a few hundred rows and this runs once per job,
            // so a scan beats carrying a name index for the id path to never read.
            ColumnSpec::Name(name) => db
                .elements()
                .iter()
                .find(|e| db.s(e.name.to_native()) == name)
                .ok_or_else(|| {
                    format!(
                        "unknown column {name:?}; valid names are in ultravin.ELEMENTS \
                         (matched exactly, case-sensitively)"
                    )
                })?,
        };
        let id = e.id.to_native();
        let name = db.s(e.name.to_native());
        if !seen.insert(id) {
            return Err(format!("element_id {id} ({name}) requested more than once"));
        }
        if public_decode(db, e).is_none() {
            return Err(format!(
                "element_id {id} ({name}) never appears in decode output"
            ));
        }
        let dtype = match db.s(e.datatype.to_native()) {
            "int" => IdsDType::Int,
            "decimal" => IdsDType::Float,
            _ => IdsDType::Str,
        };
        metas.push(IdMeta {
            id,
            dtype,
            name: name.to_string(),
        });
    }
    Ok(metas)
}

/// [`resolve_columns`] for a plain id list.
pub fn resolve_ids(db: &Db, ids: &[i32]) -> Result<Vec<IdMeta>, String> {
    let columns: Vec<ColumnSpec> = ids.iter().copied().map(ColumnSpec::from).collect();
    resolve_columns(db, &columns)
}

/// Every public element id in archive order — the wide projection (`columns=None`).
pub fn all_public_ids(db: &Db) -> Vec<i32> {
    db.elements()
        .iter()
        .filter(|e| public_decode(db, e).is_some())
        .map(|e| e.id.to_native())
        .collect()
}

/// One projected column's values, typed by [`IdsDType`].
#[derive(Debug, Clone, PartialEq)]
pub enum ColumnValues {
    Str(Vec<Option<String>>),
    Int(Vec<Option<i64>>),
    Float(Vec<Option<f64>>),
}

impl ColumnValues {
    pub fn len(&self) -> usize {
        match self {
            ColumnValues::Str(v) => v.len(),
            ColumnValues::Int(v) => v.len(),
            ColumnValues::Float(v) => v.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// A chunk of projected decodes: one row per input VIN, columns in request order.
///
/// Row alignment with the inputs is the contract: an undecodable VIN yields a
/// row of nulls (`model_year` included when even the year pass found nothing),
/// never a raise and never a dropped row.
#[derive(Debug, Clone, PartialEq)]
pub struct IdsBatch {
    pub model_year: Vec<Option<i32>>,
    pub columns: Vec<ColumnValues>,
}

/// A typed column written in row order. Missing values are filled as null gaps,
/// avoiding a scan of every requested column for every decoded row.
pub(crate) trait ColumnWriter: Send {
    fn push_value(&mut self, row: usize, value: std::borrow::Cow<'_, str>);
    #[inline]
    fn push_str(&mut self, row: usize, value: &str) {
        self.push_value(row, std::borrow::Cow::Borrowed(value));
    }
    fn finish_rows(&mut self, rows: usize);
}

impl ColumnWriter for ColumnValues {
    fn push_value(&mut self, row: usize, value: std::borrow::Cow<'_, str>) {
        match self {
            ColumnValues::Str(v) => {
                v.resize(row, None);
                v.push(Some(value.into_owned()));
            }
            ColumnValues::Int(v) => {
                v.resize(row, None);
                v.push(value.parse::<i64>().ok());
            }
            ColumnValues::Float(v) => {
                v.resize(row, None);
                v.push(value.parse::<f64>().ok());
            }
        }
    }

    fn finish_rows(&mut self, rows: usize) {
        match self {
            ColumnValues::Str(v) => v.resize(rows, None),
            ColumnValues::Int(v) => v.resize(rows, None),
            ColumnValues::Float(v) => v.resize(rows, None),
        }
    }
}

pub(crate) struct ColumnChunk<C> {
    pub(crate) model_year: Vec<Option<i32>>,
    pub(crate) columns: Vec<C>,
    /// Whether each row decoded clean (codes `[0]`, no corrected VIN): the
    /// results the result cache would share.
    #[cfg_attr(not(feature = "arrow"), allow(dead_code))]
    pub(crate) clean: Vec<bool>,
}

/// Move one chunk into its final column, releasing the chunk's allocation.
fn append_column(dst: &mut ColumnValues, src: &mut ColumnValues) {
    match (dst, src) {
        (ColumnValues::Str(dst), ColumnValues::Str(src)) => dst.extend(std::mem::take(src)),
        (ColumnValues::Int(dst), ColumnValues::Int(src)) => dst.extend(std::mem::take(src)),
        (ColumnValues::Float(dst), ColumnValues::Float(src)) => dst.extend(std::mem::take(src)),
        _ => unreachable!("chunk and destination use the same column metadata"),
    }
}

/// Decode every input in parallel over the shared archive, projecting each
/// result down to the requested element columns. Output order matches `inputs`
/// and per-row semantics equal [`crate::decode`] with the matching year.
///
/// First occurrence wins for the repeat-exempt elements (the free-text notes):
/// a dataset column holds one value per row by construction, and the notes are
/// provenance, not competing facts.
pub fn decode_batch_ids(
    inputs: &[String],
    years: Option<&[Option<i32>]>,
    metas: &[IdMeta],
) -> IdsBatch {
    decode_batch_ids_at(inputs, years, metas, crate::now_micros())
}

/// [`decode_batch_ids`] at an explicit instant.
pub fn decode_batch_ids_at(
    inputs: &[String],
    years: Option<&[Option<i32>]>,
    metas: &[IdMeta],
    now_micros: i64,
) -> IdsBatch {
    let mut chunks = decode_chunks_at(
        inputs,
        years,
        metas,
        |dtype, rows| match dtype {
            IdsDType::Str => ColumnValues::Str(Vec::with_capacity(rows)),
            IdsDType::Int => ColumnValues::Int(Vec::with_capacity(rows)),
            IdsDType::Float => ColumnValues::Float(Vec::with_capacity(rows)),
        },
        now_micros,
    );

    let model_year = chunks
        .iter_mut()
        .flat_map(|chunk| std::mem::take(&mut chunk.model_year))
        .collect();
    // Allocate and assemble one final column at a time, freeing its old chunk
    // buffers as they are consumed. Peak storage stays near the final columns'
    // size rather than holding two full rectangular representations at once.
    let columns = metas
        .iter()
        .enumerate()
        .map(|(ci, m)| {
            let mut column = match m.dtype {
                IdsDType::Str => ColumnValues::Str(Vec::with_capacity(inputs.len())),
                IdsDType::Int => ColumnValues::Int(Vec::with_capacity(inputs.len())),
                IdsDType::Float => ColumnValues::Float(Vec::with_capacity(inputs.len())),
            };
            for chunk in &mut chunks {
                append_column(&mut column, &mut chunk.columns[ci]);
            }
            column
        })
        .collect();
    IdsBatch {
        model_year,
        columns,
    }
}

/// Decode each row once into bounded typed chunks at one explicit instant.
pub(crate) fn decode_chunks_at<I: AsRef<str> + Sync, C: ColumnWriter>(
    inputs: &[I],
    years: Option<&[Option<i32>]>,
    metas: &[IdMeta],
    make_column: impl Fn(IdsDType, usize) -> C + Sync,
    now_micros: i64,
) -> Vec<ColumnChunk<C>> {
    use rayon::prelude::*;
    let current_year = crate::current_year_at(now_micros);
    let db = Db::embedded();
    // IdMeta is public: retain visibility filtering and last-column-wins
    // behavior even when the caller bypasses resolve_columns.
    let mut index = DenseElementLookup::default();
    for (ci, m) in metas.iter().enumerate() {
        if db
            .element_by_id(m.id)
            .is_some_and(|e| public_decode(db, e).is_some())
        {
            index.insert(m.id, ci);
        }
    }

    // Bound the worker's typed buffers while keeping enough chunks to fill
    // every worker when a deduped batch has only a few thousand distinct VINs.
    // A whole-batch row-major enum matrix duplicates the final columns and
    // costs 210 MiB at 65,536 x 140 cells.
    crate::install_batch_work(|| {
        let workers = rayon::current_num_threads().max(1);
        let chunk_rows = inputs.len().div_ceil(workers * 4).clamp(32, 1024);
        inputs
            .par_chunks(chunk_rows)
            .enumerate()
            .map_init(
                crate::DecodeWorkspace::default,
                |workspace, (chunk_index, vins)| {
                    let lookup = db.lookup_resolver();
                    let mut columns: Vec<_> = metas
                        .iter()
                        .map(|m| make_column(m.dtype, vins.len()))
                        .collect();
                    assert_eq!(columns.len(), metas.len());
                    let mut model_year = Vec::with_capacity(vins.len());
                    let mut clean = Vec::with_capacity(vins.len());
                    for (row, vin) in vins.iter().enumerate() {
                        let input_index = chunk_index * chunk_rows + row;
                        let mut r = crate::decode_items_with_workspace(
                            db,
                            vin.as_ref(),
                            now_micros,
                            current_year,
                            crate::year_at(years, input_index),
                            workspace,
                        );
                        let defaults = r.default_records();
                        model_year.push(r.model_year);
                        clean.push(r.error_codes.is_clean_zero() && r.corrected_vin.is_empty());
                        let mut seen = ElementSet::default();
                        for it in &mut r.items {
                            let Some(ci) = index.get(it.element_id) else {
                                continue;
                            };
                            // Mark seen before checking emptiness: the first note wins
                            // even when its value is null and later notes contain text.
                            if !seen.insert(it.element_id) {
                                continue;
                            }
                            let value = if crate::simd::eq_bytes_3(&it.value, b"XXX") {
                                // `felement_attribute_value_with_lookup` already scrubs.
                                crate::resolve::felement_attribute_value_with_lookup(
                                    &lookup,
                                    it.element_id,
                                    std::mem::take(&mut it.attribute_id),
                                )
                            } else {
                                crate::scrub_value(std::mem::take(&mut it.value))
                            };
                            if value.is_empty() {
                                continue;
                            }
                            debug_assert!(ci < columns.len());
                            // SAFETY: `index` only stores `ci` values from `0..metas.len()`,
                            // and we asserted `columns.len() == metas.len()`.
                            unsafe { columns.get_unchecked_mut(ci) }.push_value(row, value);
                        }
                        if let Some((group, mask)) = defaults {
                            for (i, &(_, bit)) in group.keys.iter().enumerate() {
                                if mask & bit == 0 {
                                    continue;
                                }
                                let record = &group.records[i];
                                let Some(ci) = index.get(record.element_id) else {
                                    continue;
                                };
                                if !seen.insert(record.element_id) || record.value.is_empty() {
                                    continue;
                                }
                                debug_assert!(ci < columns.len());
                                // Default records are pre-resolved and pre-scrubbed.
                                // SAFETY: `index` only stores `ci` values from `0..metas.len()`,
                                // and we asserted `columns.len() == metas.len()`.
                                unsafe { columns.get_unchecked_mut(ci) }
                                    .push_str(row, record.value.as_ref());
                            }
                        }
                        workspace.put_items(r.items);
                        workspace.put_str_bufs(r.vin, r.wmi, r.descriptor);
                    }
                    for column in &mut columns {
                        column.finish_rows(vins.len());
                    }
                    ColumnChunk {
                        model_year,
                        columns,
                        clean,
                    }
                },
            )
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Element ids used below, with their vPIC `data_type` in parentheses. Ids
    /// are the stable key by contract — that is the whole reason this module
    /// projects on them instead of variable names.
    const MAKE: i32 = 26; // lookup  -> Str
    const CYLINDERS: i32 = 9; // int     -> Int
    const DISPLACEMENT_L: i32 = 13; // decimal -> Float

    const HONDA: &str = "1HGCM82633A004352";

    /// These tests need real data; a placeholder artifact decodes nothing, so
    /// they skip the way the rest of the crate's tests do.
    fn db() -> Option<&'static Db> {
        Db::try_embedded()
    }

    #[test]
    fn private_calibration_scope_keeps_chunked_decode_serial() {
        // The Arrow/parquet calibration sample decodes through this path; on the
        // shared pool it ran on every core and inflated the single-core rate.
        use std::collections::HashSet;
        use std::sync::Mutex;

        let Some(d) = db() else {
            return;
        };
        let metas = resolve_ids(d, &[MAKE]).unwrap();
        let inputs: Vec<String> = (0..1_024).map(|_| HONDA.to_string()).collect();
        let workers = Mutex::new(Vec::new());
        let threads = Mutex::new(HashSet::new());
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .expect("private calibration pool");
        pool.install(|| {
            crate::with_private_calibration_pool_scope(|| {
                decode_chunks_at(
                    &inputs,
                    None,
                    &metas,
                    |_, rows| {
                        workers.lock().unwrap().push(rayon::current_num_threads());
                        threads.lock().unwrap().insert(std::thread::current().id());
                        ColumnValues::Str(Vec::with_capacity(rows))
                    },
                    1_750_000_000_000_000,
                )
            })
        });
        let workers = workers.into_inner().unwrap();
        assert_eq!(workers.len(), inputs.len() / 256);
        assert!(workers.iter().all(|&n| n == 1), "{workers:?}");
        assert_eq!(threads.into_inner().unwrap().len(), 1);
    }

    fn strs(c: &ColumnValues) -> &[Option<String>] {
        match c {
            ColumnValues::Str(v) => v,
            other => panic!("expected a Str column, got {other:?}"),
        }
    }

    #[test]
    fn resolve_ids_maps_data_type_to_column_type() {
        let Some(d) = db() else {
            return;
        };
        let metas = resolve_ids(d, &[MAKE, CYLINDERS, DISPLACEMENT_L]).unwrap();
        assert_eq!(metas.len(), 3);
        assert_eq!(metas[0].dtype, IdsDType::Str);
        assert_eq!(metas[0].name, "Make");
        assert_eq!(metas[1].dtype, IdsDType::Int);
        assert_eq!(metas[2].dtype, IdsDType::Float);
        // Request order is output order.
        assert_eq!(
            metas.iter().map(|m| m.id).collect::<Vec<_>>(),
            [MAKE, CYLINDERS, DISPLACEMENT_L]
        );
    }

    #[test]
    fn resolve_ids_rejects_an_unknown_id() {
        let Some(d) = db() else {
            return;
        };
        let err = resolve_ids(d, &[MAKE, 999_999]).unwrap_err();
        assert!(err.contains("unknown element_id 999999"), "{err}");
    }

    #[test]
    fn resolve_ids_rejects_a_repeated_id() {
        let Some(d) = db() else {
            return;
        };
        let err = resolve_ids(d, &[MAKE, CYLINDERS, MAKE]).unwrap_err();
        assert!(err.contains("more than once"), "{err}");
    }

    #[test]
    fn resolve_ids_rejects_an_element_that_never_reaches_output() {
        let Some(d) = db() else {
            return;
        };
        // Which ids are private/undecoded shifts with each vPIC dump, so pick
        // one from the archive rather than pinning a number that will rot.
        let hidden = d
            .elements()
            .iter()
            .find(|e| public_decode(d, e).is_none())
            .map(|e| e.id.to_native())
            .expect("the archive has at least one non-public element");
        let err = resolve_ids(d, &[hidden]).unwrap_err();
        assert!(err.contains("never appears in decode output"), "{err}");
        assert!(!all_public_ids(d).contains(&hidden));
    }

    #[test]
    fn resolve_columns_accepts_names_and_ids_interchangeably() {
        let Some(d) = db() else {
            return;
        };
        // Variable names move with the dump, so ask the archive for them rather
        // than pinning strings that will rot — except "Make", which the id test
        // above already pins.
        let by_id = resolve_ids(d, &[MAKE, CYLINDERS, DISPLACEMENT_L]).unwrap();
        let specs: Vec<ColumnSpec> = by_id
            .iter()
            .map(|m| ColumnSpec::Name(m.name.clone()))
            .collect();
        assert_eq!(specs[0], ColumnSpec::Name("Make".to_string()));
        // A name resolves to exactly what its id resolves to, dtype included.
        let by_name = resolve_columns(d, &specs).unwrap();
        assert_eq!(by_name.len(), by_id.len());
        for (n, i) in by_name.iter().zip(&by_id) {
            assert_eq!((n.id, n.dtype, &n.name), (i.id, i.dtype, &i.name));
        }
    }

    #[test]
    fn resolve_columns_rejects_an_unknown_name() {
        let Some(d) = db() else {
            return;
        };
        let err = resolve_columns(d, &[ColumnSpec::Name("make".to_string())]).unwrap_err();
        assert!(err.contains("unknown column \"make\""), "{err}");
        assert!(err.contains("ELEMENTS"), "{err}");
    }

    #[test]
    fn resolve_columns_rejects_one_element_named_twice_two_ways() {
        let Some(d) = db() else {
            return;
        };
        let err = resolve_columns(d, &[MAKE.into(), "Make".into()]).unwrap_err();
        assert!(err.contains("more than once"), "{err}");
    }

    #[test]
    fn all_public_ids_is_exactly_what_resolve_accepts() {
        let Some(d) = db() else {
            return;
        };
        let ids = all_public_ids(d);
        assert!(
            ids.len() > 100,
            "suspiciously few public ids: {}",
            ids.len()
        );
        assert_eq!(resolve_ids(d, &ids).unwrap().len(), ids.len());
    }

    #[test]
    fn hand_built_metas_preserve_visibility_and_duplicate_column_behavior() {
        let Some(db) = db() else { return };
        let mut metas = resolve_ids(db, &[MAKE]).unwrap();
        metas.push(metas[0].clone());
        let hidden = db
            .elements()
            .iter()
            .find(|e| public_decode(db, e).is_none())
            .unwrap();
        metas.push(IdMeta {
            id: hidden.id.to_native(),
            dtype: IdsDType::Str,
            name: "hidden".into(),
        });
        metas.push(IdMeta {
            id: -1,
            dtype: IdsDType::Str,
            name: "unknown".into(),
        });
        let vins = vec![HONDA.to_string(), "".to_string()];
        // A short years list means the remaining rows have no caller year.
        let batch = decode_batch_ids(&vins, Some(&[Some(2003)]), &metas);
        assert_eq!(strs(&batch.columns[0]), &[None, None]);
        assert_eq!(strs(&batch.columns[1]), &[Some("HONDA".into()), None]);
        assert_eq!(strs(&batch.columns[2]), &[None, None]);
        assert_eq!(strs(&batch.columns[3]), &[None, None]);
        assert_eq!(batch.model_year, [Some(2003), None]);
    }

    #[test]
    fn typed_chunks_preserve_rows_across_worker_boundaries() {
        let Some(db) = db() else { return };
        let vins: Vec<_> = [HONDA, "", "1FTFW1ET5DFC10312", "ZZZCM82633A004352"]
            .into_iter()
            .cycle()
            .take(777)
            .map(str::to_string)
            .collect();
        let years: Vec<_> = [None, Some(2013), Some(2003)]
            .into_iter()
            .cycle()
            .take(700)
            .collect();
        let metas = resolve_ids(db, &[MAKE, CYLINDERS, DISPLACEMENT_L, 143]).unwrap();
        let batch = decode_batch_ids(&vins, Some(&years), &metas);
        for (row, vin) in vins.iter().enumerate() {
            let full = crate::decode(vin, crate::year_at(Some(&years), row));
            assert_eq!(batch.model_year[row], full.model_year, "row {row}");
            for (ci, meta) in metas.iter().enumerate() {
                let expected = full
                    .elements
                    .iter()
                    .find(|e| e.element_id == meta.id)
                    .map(|e| e.value.as_ref())
                    .filter(|v| !v.is_empty());
                match &batch.columns[ci] {
                    ColumnValues::Str(values) => assert_eq!(values[row].as_deref(), expected),
                    ColumnValues::Int(values) => {
                        assert_eq!(values[row], expected.and_then(|s| s.parse().ok()))
                    }
                    ColumnValues::Float(values) => {
                        assert_eq!(values[row], expected.and_then(|s| s.parse().ok()))
                    }
                }
            }
        }
        let empty = decode_batch_ids(&[], None, &metas);
        assert!(empty.model_year.is_empty());
        assert_eq!(empty.columns.len(), metas.len());
        assert!(empty.columns.iter().all(ColumnValues::is_empty));
    }

    #[test]
    fn a_bad_vin_is_a_null_row_not_a_raise() {
        if db().is_none() {
            return;
        }
        let vins = vec![String::new(), "nope".to_string(), HONDA.to_string()];
        let metas = resolve_ids(Db::embedded(), &[MAKE, CYLINDERS, DISPLACEMENT_L]).unwrap();
        let batch = decode_batch_ids(&vins, None, &metas);
        for (ci, _) in metas.iter().enumerate() {
            for row in 0..2 {
                let null = match &batch.columns[ci] {
                    ColumnValues::Str(v) => v[row].is_none(),
                    ColumnValues::Int(v) => v[row].is_none(),
                    ColumnValues::Float(v) => v[row].is_none(),
                };
                assert!(null, "column {ci} row {row} should be null");
            }
        }
        assert_eq!(batch.model_year[0], None);
        assert_eq!(batch.model_year[2], Some(2003));
        assert_eq!(strs(&batch.columns[0])[2].as_deref(), Some("HONDA"));
        assert_eq!(
            match &batch.columns[1] {
                ColumnValues::Int(v) => v[2],
                _ => unreachable!(),
            },
            Some(6)
        );
    }

    #[test]
    fn an_empty_projection_still_yields_aligned_rows() {
        if db().is_none() {
            return;
        }
        let vins = vec![HONDA.to_string(), "nope".to_string()];
        let batch = decode_batch_ids(&vins, None, &[]);
        assert!(batch.columns.is_empty());
        assert_eq!(batch.model_year, vec![Some(2003), None]);
    }
}
