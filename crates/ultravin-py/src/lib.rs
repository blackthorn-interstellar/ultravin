//! PyO3 bindings: exposes `ultravin._ultravin` with `decode`/`decode_batch`.
//! All logic lives in `ultravin`; this layer only marshals to Python.

use std::any::Any;
use std::cell::{OnceCell, RefCell};
use std::ffi::{CStr, OsString};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use arrow_array::array::make_array;
use arrow_array::ffi::{from_ffi, from_ffi_and_data_type, FFI_ArrowArray};
use arrow_array::ffi_stream::FFI_ArrowArrayStream;
use arrow_array::{
    Array, ArrayRef, RecordBatch, RecordBatchIterator, RecordBatchOptions, RecordBatchReader,
    StructArray,
};
use arrow_schema::ffi::FFI_ArrowSchema;
use arrow_schema::{ArrowError as ArrowRsError, DataType, Field, Fields, Schema, SchemaRef};
use pyo3::exceptions::{PyImportError, PyOSError, PyRuntimeError, PyTypeError, PyValueError};
use pyo3::ffi;
use pyo3::intern;
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyCapsule, PyDateTime, PyDict, PyList, PyString, PyTuple};

use ultravin::adaptive::{BatchFeedback, BatchRebatcher};
use ultravin::parquet_io::{
    check_dst_outside_src, decode_compact_at, open_chunks_at, open_chunks_auto_at, IpcCompression,
    IpcSink, ParquetChunkIter, ParquetCompression, ParquetOpts, ParquetSink,
};
use ultravin::predictor::{predict_batch, BatchFormat, BatchPrediction};
use ultravin::{
    ArrowDecoder, ArrowError, ArrowOpts, ColumnNames, ColumnSpec, DecodeResult, DecodedElement,
};

// The decode engine is allocation-bound; a sharded allocator both speeds the
// single-stream malloc path and removes the global-heap-lock contention that was
// capping `decode_batch` scaling across rayon workers. Gated to the arches that
// carry the mimalloc dep (mainstream 64-bit); the exotic cross targets keep the
// system allocator and stay pure-Rust. See Cargo.toml.
#[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

thread_local! {
    /// A private 15-key template per element. Copying its fixed metadata and
    /// key layout avoids rebuilding the same dictionary for every VIN; only
    /// the item-dependent fields need individual stores.
    ///
    /// Subinterpreter safety: the cached Python objects are keyed per-thread, not
    /// per-interpreter. This module does NOT declare `Py_mod_multiple_interpreters`,
    /// so CPython refuses to import it under a per-interpreter GIL — the mode where
    /// unsynchronized cross-interpreter refcounting would be UB. Legacy shared-GIL
    /// subinterpreters (`Py_NewInterpreter()`, mod_wsgi) DO import it, and there the
    /// cache hands one interpreter's objects to another: an isolation-contract
    /// violation, accepted knowingly — the GIL serializes the refcounting and the
    /// templates are private and only copied, and pyo3's own `intern!`
    /// (used throughout `elem_to_dict`) shares strings process-wide the same way,
    /// so keying this cache by interpreter would not make the module clean.
    /// After `fork()`, the child inherits the calling thread's cache in its own
    /// address space; the batch pool re-keys on pid (see `ultravin::lib`). If this
    /// module opts into multiple-interpreters, this cache MUST key by interpreter.
    static ELEM_TEMPLATES: RefCell<Vec<Option<Py<PyDict>>>> = const { RefCell::new(Vec::new()) };
    /// The same finite archive variable names recur in every flat dictionary.
    /// This cache has the same interpreter constraints as ELEM_TEMPLATES above.
    static FLAT_KEYS: OnceCell<FxMap<&'static str, Py<PyString>>> = const { OnceCell::new() };
    /// Shared immutable static strings for element template metadata (`group_name`,
    /// `data_type`, `decode`, `code`) so repeated strings share one Python object.
    static STATIC_STRS: RefCell<FxMap<&'static str, Py<PyString>>> = RefCell::new(FxMap::default());
}

fn static_py_str<'py>(py: Python<'py>, text: &'static str) -> Bound<'py, PyString> {
    let cached = STATIC_STRS.with(|cache| cache.borrow().get(text).map(|s| s.clone_ref(py)));
    if let Some(s) = cached {
        return s.into_bound(py);
    }
    let s = PyString::new(py, text);
    STATIC_STRS.with(|cache| {
        cache.borrow_mut().insert(text, s.clone().unbind());
    });
    s
}

/// FxHash (rustc's own hasher): the dict paths look up trusted, short keys
/// many times per VIN; SipHash made flat dicts ~8% slower.
#[derive(Default)]
struct Fx(u64);

impl Fx {
    fn add(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

impl std::hash::Hasher for Fx {
    fn write(&mut self, bytes: &[u8]) {
        let (words, rest) = bytes.as_chunks::<8>();
        for word in words {
            self.add(u64::from_ne_bytes(*word));
        }
        for &byte in rest {
            self.add(u64::from(byte));
        }
    }
    fn write_u8(&mut self, i: u8) {
        self.add(u64::from(i));
    }
    fn write_u32(&mut self, i: u32) {
        self.add(u64::from(i));
    }
    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64);
    }
    fn finish(&self) -> u64 {
        self.0
    }
}

type FxMap<K, V> = std::collections::HashMap<K, V, std::hash::BuildHasherDefault<Fx>>;

/// Construct keys in the public insertion order. Placeholders are overwritten
/// after copying; the cached dictionary itself is never exposed or modified.
fn make_element_template<'py>(
    py: Python<'py>,
    e: &DecodedElement<'static>,
) -> PyResult<Bound<'py, PyDict>> {
    let d = PyDict::new(py);
    let none = py.None();
    d.set_item(intern!(py, "group_name"), static_py_str(py, e.group_name))?;
    d.set_item(intern!(py, "variable"), static_py_str(py, e.variable))?;
    d.set_item(intern!(py, "value"), &none)?;
    d.set_item(intern!(py, "element_id"), e.element_id)?;
    d.set_item(intern!(py, "attribute_id"), &none)?;
    d.set_item(intern!(py, "code"), static_py_str(py, e.code))?;
    d.set_item(intern!(py, "data_type"), static_py_str(py, e.data_type))?;
    d.set_item(intern!(py, "decode"), static_py_str(py, e.decode))?;
    d.set_item(intern!(py, "source"), intern!(py, "Pattern"))?;
    d.set_item(intern!(py, "pattern_id"), &none)?;
    d.set_item(intern!(py, "vin_schema_id"), &none)?;
    d.set_item(intern!(py, "keys"), &none)?;
    d.set_item(intern!(py, "created_on"), &none)?;
    d.set_item(intern!(py, "wmi_id"), &none)?;
    d.set_item(intern!(py, "to_be_qced"), &none)?;
    Ok(d)
}

fn element_template<'py>(
    py: Python<'py>,
    e: &DecodedElement<'static>,
) -> PyResult<Bound<'py, PyDict>> {
    let Ok(id) = usize::try_from(e.element_id) else {
        return make_element_template(py, e);
    };
    let cached = ELEM_TEMPLATES.with(|cache| {
        cache
            .borrow()
            .get(id)
            .and_then(|slot| slot.as_ref())
            .map(|d| d.clone_ref(py))
    });
    if let Some(template) = cached {
        return template.bind(py).copy();
    }
    // Python allocation can run GC callbacks. Never hold a RefCell borrow
    // while building/copying a dictionary, so a reentrant decode is safe.
    let template = make_element_template(py, e)?;
    ELEM_TEMPLATES.with(|cache| {
        let mut cache = cache.borrow_mut();
        if id >= cache.len() {
            cache.resize_with(id + 1, || None);
        }
        cache[id] = Some(template.clone().unbind());
    });
    template.copy()
}

/// These source labels are fixed by the decoder. Dynamic conversion text
/// remains uncached, so caller-dependent strings cannot grow this cache.
fn source_to_python<'py>(py: Python<'py>, source: &str) -> Bound<'py, PyString> {
    match source {
        "Pattern" => intern!(py, "Pattern").clone(),
        "EngineModelPattern" => intern!(py, "EngineModelPattern").clone(),
        "VehType" => intern!(py, "VehType").clone(),
        "Manu. Name" => intern!(py, "Manu. Name").clone(),
        "Manu. Id" => intern!(py, "Manu. Id").clone(),
        "ModelYear" => intern!(py, "ModelYear").clone(),
        "Formula Pattern" => intern!(py, "Formula Pattern").clone(),
        "pattern - model" => intern!(py, "pattern - model").clone(),
        "Make" => intern!(py, "Make").clone(),
        "Vehicle Specs" => intern!(py, "Vehicle Specs").clone(),
        "Default" => intern!(py, "Default").clone(),
        "Corrections" => intern!(py, "Corrections").clone(),
        _ => PyString::new(py, source),
    }
}

fn elem_to_dict<'py>(
    py: Python<'py>,
    keys: &BatchKeys<'py>,
    e: &DecodedElement<'static>,
) -> PyResult<Bound<'py, PyDict>> {
    let d = element_template(py, e)?;
    let dp = d.as_ptr();
    let val = if e.value.as_bytes() == b"Not Applicable" {
        keys.not_applicable.clone()
    } else {
        PyString::new(py, e.value.as_ref())
    };
    ffi_set_item(py, dp, keys.value, val.as_ptr())?;
    let attr_id = if e.attribute_id.as_bytes() == b"0" {
        keys.zero_str.clone()
    } else {
        PyString::new(py, e.attribute_id.as_ref())
    };
    ffi_set_item(py, dp, keys.attribute_id, attr_id.as_ptr())?;
    // Pattern is the common source and is already in the private template.
    if e.source.as_bytes() != b"Pattern" {
        let src = source_to_python(py, e.source.as_ref());
        ffi_set_item(py, dp, keys.source, src.as_ptr())?;
    }
    let pattern_id = e.pattern_id.into_pyobject(py)?;
    ffi_set_item(py, dp, keys.pattern_id, pattern_id.as_ptr())?;
    let vin_schema_id = e.vin_schema_id.into_pyobject(py)?;
    ffi_set_item(py, dp, keys.vin_schema_id, vin_schema_id.as_ptr())?;
    let keys_str = if e.keys.is_empty() {
        keys.empty_str.clone()
    } else {
        PyString::new(py, e.keys.as_ref())
    };
    ffi_set_item(py, dp, keys.keys, keys_str.as_ptr())?;
    let created_on = e.created_on.into_pyobject(py)?;
    ffi_set_item(py, dp, keys.created_on, created_on.as_ptr())?;
    let wmi_id = e.wmi_id.into_pyobject(py)?;
    ffi_set_item(py, dp, keys.wmi_id, wmi_id.as_ptr())?;
    let to_be_qced = PyBool::new(py, e.to_be_qced);
    ffi_set_item(py, dp, keys.to_be_qced, to_be_qced.as_ptr())?;
    Ok(d)
}

#[inline]
fn ffi_copy_dict<'py>(py: Python<'py>, src: *mut ffi::PyObject) -> PyResult<Bound<'py, PyDict>> {
    // SAFETY: `src` is a valid `PyDict`; `PyDict_Copy` returns a new dict ref or null on error.
    let ptr = unsafe { ffi::PyDict_Copy(src) };
    if ptr.is_null() {
        return Err(PyErr::fetch(py));
    }
    // SAFETY: `ptr` is a non-null owned `PyDict` reference.
    Ok(unsafe { Bound::from_owned_ptr(py, ptr).cast_into_unchecked::<PyDict>() })
}

#[inline]
fn ffi_set_item(
    py: Python<'_>,
    dict: *mut ffi::PyObject,
    key: *mut ffi::PyObject,
    value: *mut ffi::PyObject,
) -> PyResult<()> {
    // SAFETY: `dict`, `key`, and `value` are valid Python objects under the GIL.
    if unsafe { ffi::PyDict_SetItem(dict, key, value) } < 0 {
        Err(PyErr::fetch(py))
    } else {
        Ok(())
    }
}

#[inline]
fn ffi_new_list<'py>(py: Python<'py>, len: usize) -> PyResult<Bound<'py, PyList>> {
    let len = isize::try_from(len)
        .map_err(|_| PyValueError::new_err("result list exceeds platform size"))?;
    // SAFETY: `PyList_New` returns a new owned `PyList` reference or null on error.
    let ptr = unsafe { ffi::PyList_New(len) };
    if ptr.is_null() {
        return Err(PyErr::fetch(py));
    }
    // SAFETY: `ptr` is a non-null owned `PyList` reference.
    Ok(unsafe { Bound::from_owned_ptr(py, ptr).cast_into_unchecked::<PyList>() })
}

#[inline]
fn ffi_list_set_steal(
    py: Python<'_>,
    list: *mut ffi::PyObject,
    index: usize,
    item: Bound<'_, PyAny>,
) -> PyResult<()> {
    // SAFETY: `PyList_SetItem` steals the reference from `item.into_ptr()`.
    if unsafe { ffi::PyList_SetItem(list, index as isize, item.into_ptr()) } < 0 {
        Err(PyErr::fetch(py))
    } else {
        Ok(())
    }
}

#[inline]
fn ffi_copy_list<'py>(py: Python<'py>, src: *mut ffi::PyObject) -> PyResult<Bound<'py, PyList>> {
    // SAFETY: `src` is a valid `PyList`; `PyList_GetSlice` returns a new list ref or null.
    let len = unsafe { ffi::PyList_Size(src) };
    let ptr = unsafe { ffi::PyList_GetSlice(src, 0, len) };
    if ptr.is_null() {
        return Err(PyErr::fetch(py));
    }
    // SAFETY: `ptr` is a non-null owned `PyList` reference.
    Ok(unsafe { Bound::from_owned_ptr(py, ptr).cast_into_unchecked::<PyList>() })
}

/// Interned header/container keys and cached `0` integer for one batch call,
/// avoiding TLS lookups inside the per-VIN loop.
struct BatchKeys<'py> {
    vin: *mut ffi::PyObject,
    wmi: *mut ffi::PyObject,
    descriptor: *mut ffi::PyObject,
    model_year: *mut ffi::PyObject,
    error_codes: *mut ffi::PyObject,
    check_digit_valid: *mut ffi::PyObject,
    corrected_vin: *mut ffi::PyObject,
    attributes: *mut ffi::PyObject,
    elements: *mut ffi::PyObject,
    value: *mut ffi::PyObject,
    attribute_id: *mut ffi::PyObject,
    source: *mut ffi::PyObject,
    pattern_id: *mut ffi::PyObject,
    vin_schema_id: *mut ffi::PyObject,
    keys: *mut ffi::PyObject,
    created_on: *mut ffi::PyObject,
    wmi_id: *mut ffi::PyObject,
    to_be_qced: *mut ffi::PyObject,
    not_applicable: Bound<'py, PyString>,
    zero_str: Bound<'py, PyString>,
    empty_str: Bound<'py, PyString>,
    zero: Bound<'py, PyAny>,
}

/// GIL-independent handle holding one call's [`BatchKeys`] so streaming
/// callbacks do not repeat TLS `intern!` lookups per 64-row batch.
struct OwnedBatchKeys {
    vin: Py<PyString>,
    wmi: Py<PyString>,
    descriptor: Py<PyString>,
    model_year: Py<PyString>,
    error_codes: Py<PyString>,
    check_digit_valid: Py<PyString>,
    corrected_vin: Py<PyString>,
    attributes: Py<PyString>,
    elements: Py<PyString>,
    value: Py<PyString>,
    attribute_id: Py<PyString>,
    source: Py<PyString>,
    pattern_id: Py<PyString>,
    vin_schema_id: Py<PyString>,
    keys: Py<PyString>,
    created_on: Py<PyString>,
    wmi_id: Py<PyString>,
    to_be_qced: Py<PyString>,
    not_applicable: Py<PyString>,
    zero_str: Py<PyString>,
    empty_str: Py<PyString>,
    zero: Py<PyAny>,
}

impl OwnedBatchKeys {
    fn new(py: Python<'_>) -> PyResult<Self> {
        Ok(Self {
            vin: intern!(py, "vin").clone().unbind(),
            wmi: intern!(py, "wmi").clone().unbind(),
            descriptor: intern!(py, "descriptor").clone().unbind(),
            model_year: intern!(py, "model_year").clone().unbind(),
            error_codes: intern!(py, "error_codes").clone().unbind(),
            check_digit_valid: intern!(py, "check_digit_valid").clone().unbind(),
            corrected_vin: intern!(py, "corrected_vin").clone().unbind(),
            attributes: intern!(py, "attributes").clone().unbind(),
            elements: intern!(py, "elements").clone().unbind(),
            value: intern!(py, "value").clone().unbind(),
            attribute_id: intern!(py, "attribute_id").clone().unbind(),
            source: intern!(py, "source").clone().unbind(),
            pattern_id: intern!(py, "pattern_id").clone().unbind(),
            vin_schema_id: intern!(py, "vin_schema_id").clone().unbind(),
            keys: intern!(py, "keys").clone().unbind(),
            created_on: intern!(py, "created_on").clone().unbind(),
            wmi_id: intern!(py, "wmi_id").clone().unbind(),
            to_be_qced: intern!(py, "to_be_qced").clone().unbind(),
            not_applicable: intern!(py, "Not Applicable").clone().unbind(),
            zero_str: intern!(py, "0").clone().unbind(),
            empty_str: intern!(py, "").clone().unbind(),
            zero: 0i32.into_pyobject(py)?.into_any().unbind(),
        })
    }

    fn borrow<'py>(&self, py: Python<'py>) -> BatchKeys<'py> {
        BatchKeys {
            vin: self.vin.as_ptr(),
            wmi: self.wmi.as_ptr(),
            descriptor: self.descriptor.as_ptr(),
            model_year: self.model_year.as_ptr(),
            error_codes: self.error_codes.as_ptr(),
            check_digit_valid: self.check_digit_valid.as_ptr(),
            corrected_vin: self.corrected_vin.as_ptr(),
            attributes: self.attributes.as_ptr(),
            elements: self.elements.as_ptr(),
            value: self.value.as_ptr(),
            attribute_id: self.attribute_id.as_ptr(),
            source: self.source.as_ptr(),
            pattern_id: self.pattern_id.as_ptr(),
            vin_schema_id: self.vin_schema_id.as_ptr(),
            keys: self.keys.as_ptr(),
            created_on: self.created_on.as_ptr(),
            wmi_id: self.wmi_id.as_ptr(),
            to_be_qced: self.to_be_qced.as_ptr(),
            not_applicable: self.not_applicable.bind(py).clone(),
            zero_str: self.zero_str.bind(py).clone(),
            empty_str: self.empty_str.bind(py).clone(),
            zero: self.zero.bind(py).clone(),
        }
    }
}

impl<'py> BatchKeys<'py> {
    fn new(py: Python<'py>) -> PyResult<Self> {
        Ok(Self {
            vin: intern!(py, "vin").as_ptr(),
            wmi: intern!(py, "wmi").as_ptr(),
            descriptor: intern!(py, "descriptor").as_ptr(),
            model_year: intern!(py, "model_year").as_ptr(),
            error_codes: intern!(py, "error_codes").as_ptr(),
            check_digit_valid: intern!(py, "check_digit_valid").as_ptr(),
            corrected_vin: intern!(py, "corrected_vin").as_ptr(),
            attributes: intern!(py, "attributes").as_ptr(),
            elements: intern!(py, "elements").as_ptr(),
            value: intern!(py, "value").as_ptr(),
            attribute_id: intern!(py, "attribute_id").as_ptr(),
            source: intern!(py, "source").as_ptr(),
            pattern_id: intern!(py, "pattern_id").as_ptr(),
            vin_schema_id: intern!(py, "vin_schema_id").as_ptr(),
            keys: intern!(py, "keys").as_ptr(),
            created_on: intern!(py, "created_on").as_ptr(),
            wmi_id: intern!(py, "wmi_id").as_ptr(),
            to_be_qced: intern!(py, "to_be_qced").as_ptr(),
            not_applicable: intern!(py, "Not Applicable").clone(),
            zero_str: intern!(py, "0").clone(),
            empty_str: intern!(py, "").clone(),
            zero: 0i32.into_pyobject(py)?.into_any(),
        })
    }
}

#[inline]
fn make_error_codes<'py>(
    py: Python<'py>,
    keys: &BatchKeys<'py>,
    codes: &[i32],
) -> PyResult<Bound<'py, PyList>> {
    if codes == [0] {
        let list = ffi_new_list(py, 1)?;
        ffi_list_set_steal(py, list.as_ptr(), 0, keys.zero.clone())?;
        Ok(list)
    } else {
        PyList::new(py, codes)
    }
}

#[inline]
fn copy_error_codes<'py>(
    py: Python<'py>,
    keys: &BatchKeys<'py>,
    codes_is_zero: bool,
    src: *mut ffi::PyObject,
) -> PyResult<Bound<'py, PyList>> {
    if codes_is_zero {
        let list = ffi_new_list(py, 1)?;
        ffi_list_set_steal(py, list.as_ptr(), 0, keys.zero.clone())?;
        Ok(list)
    } else {
        ffi_copy_list(py, src)
    }
}

type MultiValued = Vec<(Py<PyString>, Py<PyList>)>;
type BuiltFull<'py> = (Bound<'py, PyDict>, Bound<'py, PyList>, Vec<Py<PyDict>>);
type BuiltFlat<'py> = (
    Bound<'py, PyDict>,
    Bound<'py, PyList>,
    Bound<'py, PyDict>,
    MultiValued,
);

fn result_to_dict<'py>(
    py: Python<'py>,
    keys: &BatchKeys<'py>,
    r: &DecodeResult<'static>,
    memo: &mut Memo,
    vin_obj: Option<&Py<PyString>>,
) -> PyResult<BuiltFull<'py>> {
    let d = memo.header(py)?;
    let dp = d.as_ptr();
    match vin_obj {
        Some(v) => ffi_set_item(py, dp, keys.vin, v.as_ptr())?,
        None => {
            let v = PyString::new(py, &r.vin);
            ffi_set_item(py, dp, keys.vin, v.as_ptr())?;
        }
    }
    let wmi = PyString::new(py, &r.wmi);
    ffi_set_item(py, dp, keys.wmi, wmi.as_ptr())?;
    let desc = PyString::new(py, &r.descriptor);
    ffi_set_item(py, dp, keys.descriptor, desc.as_ptr())?;
    let year = r.model_year.into_pyobject(py)?;
    ffi_set_item(py, dp, keys.model_year, year.as_ptr())?;
    let error_codes = make_error_codes(py, keys, &r.error_codes)?;
    ffi_set_item(py, dp, keys.error_codes, error_codes.as_ptr())?;
    let valid = PyBool::new(py, r.check_digit_valid);
    ffi_set_item(py, dp, keys.check_digit_valid, valid.as_ptr())?;
    let corrected = PyString::new(py, &r.corrected_vin);
    ffi_set_item(py, dp, keys.corrected_vin, corrected.as_ptr())?;
    let elems = ffi_new_list(py, r.elements.len())?;
    let mut elem_refs = if memo.on {
        Vec::with_capacity(r.elements.len())
    } else {
        Vec::new()
    };
    for (i, e) in r.elements.iter().enumerate() {
        let ed = memo.element(py, keys, e)?;
        if memo.on {
            elem_refs.push(ed.clone().unbind());
        }
        ffi_list_set_steal(py, elems.as_ptr(), i, ed.into_any())?;
    }
    ffi_set_item(py, dp, keys.elements, elems.as_ptr())?;
    memo.remember_header(&d);
    Ok((d, error_codes, elem_refs))
}

/// The default shape: header fields, then one `attributes` dict of
/// `variable -> value`. That is ~41 dict stores per VIN instead of the ~615 the
/// `elements` list costs (one 15-key dict per element), which is the bulk of the
/// GIL-serial marshalling — see `docs/BENCHMARKS.md`.
fn flat_to_dict<'py>(
    py: Python<'py>,
    keys: &BatchKeys<'py>,
    r: &FlatText,
    memo: &mut Memo,
    vin_obj: Option<&Py<PyString>>,
) -> PyResult<BuiltFlat<'py>> {
    let d = memo.header(py)?;
    let dp = d.as_ptr();
    match vin_obj {
        Some(v) => ffi_set_item(py, dp, keys.vin, v.as_ptr())?,
        None => {
            let v = PyString::new(py, r.text(r.vin));
            ffi_set_item(py, dp, keys.vin, v.as_ptr())?;
        }
    }
    let wmi = PyString::new(py, r.text(r.wmi));
    ffi_set_item(py, dp, keys.wmi, wmi.as_ptr())?;
    let desc = PyString::new(py, r.text(r.descriptor));
    ffi_set_item(py, dp, keys.descriptor, desc.as_ptr())?;
    let year = r.model_year.into_pyobject(py)?;
    ffi_set_item(py, dp, keys.model_year, year.as_ptr())?;
    let error_codes = make_error_codes(py, keys, &r.error_codes)?;
    ffi_set_item(py, dp, keys.error_codes, error_codes.as_ptr())?;
    let valid = PyBool::new(py, r.check_digit_valid);
    ffi_set_item(py, dp, keys.check_digit_valid, valid.as_ptr())?;
    let corrected = PyString::new(py, r.text(r.corrected_vin));
    ffi_set_item(py, dp, keys.corrected_vin, corrected.as_ptr())?;
    let (attrs, lists) = memo.attributes(py, keys, r)?;
    ffi_set_item(py, dp, keys.attributes, attrs.as_ptr())?;
    memo.remember_header(&d);
    Ok((d, error_codes, attrs, lists))
}

#[derive(Copy, Clone, Default)]
struct Span32(u32, u32);

enum FlatVal {
    NotApplicable,
    One(Span32),
    Many(Vec<Span32>),
}

/// A flat result with every non-default text packed in one buffer. Default
/// `"Not Applicable"` values carry only a tag (no bytes copied or compared),
/// cutting per-VIN buffer traffic by ~70% on typical batches.
struct FlatText {
    text: String,
    vin: Span32,
    wmi: Span32,
    descriptor: Span32,
    corrected_vin: Span32,
    model_year: Option<i32>,
    error_codes: Vec<i32>,
    check_digit_valid: bool,
    attributes: Vec<(&'static str, FlatVal)>,
}

#[inline]
fn push_span32(text: &mut String, part: &str) -> Span32 {
    let start = text.len() as u32;
    text.push_str(part);
    Span32(start, text.len() as u32)
}

#[derive(Default)]
struct RawFlatTextBuilder {
    text: String,
    vin: Span32,
    wmi: Span32,
    descriptor: Span32,
    corrected_vin: Span32,
    model_year: Option<i32>,
    error_codes: Vec<i32>,
    check_digit_valid: bool,
    attributes: Vec<(&'static str, FlatVal)>,
}

impl ultravin::RawFlatBuilder<'static> for RawFlatTextBuilder {
    type Out = FlatText;

    fn begin(&mut self, header: ultravin::RawFlatHeader<'_>, attr_hint: usize) {
        self.text.reserve(
            header.vin.len()
                + header.wmi.len()
                + header.descriptor.len()
                + header.corrected_vin.len()
                + attr_hint * 8,
        );
        self.vin = push_span32(&mut self.text, header.vin);
        self.wmi = push_span32(&mut self.text, header.wmi);
        self.descriptor = push_span32(&mut self.text, header.descriptor);
        self.corrected_vin = push_span32(&mut self.text, header.corrected_vin);
        self.model_year = header.model_year;
        self.error_codes = header.error_codes;
        self.check_digit_valid = header.check_digit_valid;
        self.attributes = Vec::with_capacity(attr_hint);
    }

    #[inline]
    fn attr(&mut self, name: &'static str, value: ultravin::RawFlatValue<'_>) {
        match value {
            ultravin::RawFlatValue::One(s) if s.as_bytes() == b"Not Applicable" => {
                self.attributes.push((name, FlatVal::NotApplicable));
            }
            ultravin::RawFlatValue::One(s) => {
                let sp = push_span32(&mut self.text, s);
                self.attributes.push((name, FlatVal::One(sp)));
            }
            ultravin::RawFlatValue::ManyFirst(s) => {
                let sp = push_span32(&mut self.text, s);
                self.attributes.push((name, FlatVal::Many(vec![sp])));
            }
            ultravin::RawFlatValue::ManyNext(s) => {
                let sp = push_span32(&mut self.text, s);
                if let Some((_, FlatVal::Many(vs))) = self.attributes.last_mut() {
                    vs.push(sp);
                }
            }
        }
    }

    fn finish(self) -> Self::Out {
        FlatText {
            text: self.text,
            vin: self.vin,
            wmi: self.wmi,
            descriptor: self.descriptor,
            corrected_vin: self.corrected_vin,
            model_year: self.model_year,
            error_codes: self.error_codes,
            check_digit_valid: self.check_digit_valid,
            attributes: self.attributes,
        }
    }
}

#[derive(Default)]
struct RawFlatRowBuilder(RawFlatTextBuilder);

impl ultravin::RawFlatBuilder<'static> for RawFlatRowBuilder {
    type Out = FlatRow;

    fn begin(&mut self, header: ultravin::RawFlatHeader<'_>, attr_hint: usize) {
        self.0.begin(header, attr_hint);
    }

    #[inline]
    fn attr(&mut self, name: &'static str, value: ultravin::RawFlatValue<'_>) {
        self.0.attr(name, value);
    }

    fn finish(self) -> Self::Out {
        FlatRow::Full(self.0.finish())
    }
}

impl FlatText {
    fn new(db: &'static ultravin::Db, r: &DecodeResult<'static>) -> Self {
        let header = [&r.vin, &r.wmi, &r.descriptor, &r.corrected_vin];
        let values = r
            .elements
            .iter()
            .filter(|e| e.value.as_bytes() != b"Not Applicable")
            .map(|e| e.value.len());
        let len = header.iter().map(|text| text.len()).sum::<usize>() + values.sum::<usize>();
        let mut text = String::with_capacity(len);
        let [vin, wmi, descriptor, corrected_vin] = header.map(|part| push_span32(&mut text, part));
        let attributes = db
            .flatten_map(r, |e| {
                if e.value.as_bytes() == b"Not Applicable" {
                    None
                } else {
                    Some(push_span32(&mut text, &e.value))
                }
            })
            .into_iter()
            .map(|(name, val)| {
                let v = match val {
                    ultravin::Flat::One(None) => FlatVal::NotApplicable,
                    ultravin::Flat::One(Some(sp)) => FlatVal::One(sp),
                    ultravin::Flat::Many(vs) => FlatVal::Many(
                        vs.into_iter()
                            .map(|opt| {
                                opt.unwrap_or_else(|| push_span32(&mut text, "Not Applicable"))
                            })
                            .collect(),
                    ),
                };
                (name, v)
            })
            .collect();
        Self {
            text,
            vin,
            wmi,
            descriptor,
            corrected_vin,
            model_year: r.model_year,
            error_codes: r.error_codes.clone(),
            check_digit_valid: r.check_digit_valid,
            attributes,
        }
    }

    #[inline]
    fn text(&self, span: Span32) -> &str {
        &self.text[span.0 as usize..span.1 as usize]
    }
}

/// The Python name of a flat attribute, shared by every flat dict.
fn flat_key<'py>(py: Python<'py>, name: &str) -> Bound<'py, PyString> {
    FLAT_KEYS.with(|cache| {
        let keys = cache.get_or_init(|| {
            let db = ultravin::Db::embedded();
            db.elements()
                .iter()
                .map(|e| {
                    let name = db.s(e.name.to_native());
                    (name, PyString::new(py, name).unbind())
                })
                .collect()
        });
        match keys.get(name) {
            Some(key) => key.bind(py).clone(),
            None => PyString::new(py, name),
        }
    })
}

fn flat_value<'py>(py: Python<'py>, r: &FlatText, value: &FlatVal) -> PyResult<Bound<'py, PyAny>> {
    Ok(match value {
        FlatVal::NotApplicable => intern!(py, "Not Applicable").clone().into_any(),
        FlatVal::One(v) => PyString::new(py, r.text(*v)).into_any(),
        FlatVal::Many(vs) => PyList::new(py, vs.iter().map(|&v| r.text(v)))?.into_any(),
    })
}

#[derive(Copy, Clone)]
enum ShapeVal {
    NotApplicable,
    Span(u32, u32),
    List,
}

/// The attribute names of a flat dict, in order, with their Python keys
/// and the first dict this call built with them. The names are `'static`
/// text of the embedded database, compared by address and length.
struct Shape {
    names: Vec<&'static str>,
    keys: Vec<Py<PyString>>,
    /// The first dict's non-default single values packed in `text`,
    /// compared in pure Rust without calling `_PyUnicode_AsUTF8AndSize`.
    text: String,
    values: Vec<ShapeVal>,
    dict: Py<PyDict>,
}

/// Dicts one batch call has built, to copy instead of building again:
/// vehicles that share no result still share most attribute names (flat)
/// and many whole elements (full). A copy is always a new dict, so no
/// container is ever shared between results; only the immutable values in
/// it are. Every dict here is one this call built and has not returned, so
/// nothing can have changed it. The memo lives for one call, holding a
/// reference per distinct shape or element, so it is bounded by that
/// call's output. A single decode does not use it.
#[derive(Default)]
struct Memo {
    /// Off (`Memo::default()`) for a single decode: nothing to reuse.
    on: bool,
    /// Flat attribute dicts by a hash of their names' addresses.
    shapes: FxMap<u64, Shape>,
    /// Full element dicts by a hash of their content.
    elements: FxMap<u64, (DecodedElement<'static>, Py<PyDict>)>,
    /// The first result dict: every result has its keys, in its order.
    header: Option<Py<PyDict>>,
}

impl Memo {
    fn new() -> Self {
        Self {
            on: true,
            ..Self::default()
        }
    }

    /// A dict for a result to store every key in: a copy of the first
    /// result's, so it is sized and ordered already.
    fn header<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyDict>> {
        match &self.header {
            Some(first) => first.bind(py).copy(),
            None => Ok(PyDict::new(py)),
        }
    }

    fn remember_header(&mut self, dict: &Bound<'_, PyDict>) {
        if self.on && self.header.is_none() {
            self.header = Some(dict.clone().unbind());
        }
    }

    /// A flat `attributes` dict: a copy of the first one with the same
    /// names, in the same order (no resize, no new keys), its values
    /// stored again where they differ; or else built key by key.
    /// Also returns any multi-valued `(key, list)` entries so repeat templates
    /// never need to scan the dict for lists.
    fn attributes<'py>(
        &mut self,
        py: Python<'py>,
        batch_keys: &BatchKeys<'py>,
        r: &FlatText,
    ) -> PyResult<(Bound<'py, PyDict>, MultiValued)> {
        let attributes = &r.attributes;
        if !self.on {
            let dict = PyDict::new(py);
            for (name, value) in attributes {
                dict.set_item(flat_key(py, name), flat_value(py, r, value)?)?;
            }
            return Ok((dict, Vec::new()));
        }
        use std::hash::Hasher;
        let mut hash = Fx::default();
        for (name, _) in attributes {
            hash.write_usize(name.as_ptr() as usize);
            hash.write_usize(name.len());
        }
        let hash = hash.finish();
        let shape = self.shapes.get(&hash).filter(|shape| {
            shape.names.len() == attributes.len()
                && (shape.names.iter().zip(attributes)).all(|(&a, &(b, _))| std::ptr::eq(a, b))
        });
        let mut lists = Vec::new();
        if let Some(shape) = shape {
            let dict = ffi_copy_dict(py, shape.dict.as_ptr())?;
            let rows = shape.keys.iter().zip(&shape.values).zip(attributes);
            for ((key, first), (_, value)) in rows {
                match (value, *first) {
                    (FlatVal::NotApplicable, ShapeVal::NotApplicable) => continue,
                    (FlatVal::NotApplicable, _) => {
                        ffi_set_item(
                            py,
                            dict.as_ptr(),
                            key.as_ptr(),
                            batch_keys.not_applicable.as_ptr(),
                        )?;
                    }
                    (FlatVal::One(v), ShapeVal::Span(s0, s1)) => {
                        let text = r.text(*v);
                        if &shape.text[s0 as usize..s1 as usize] == text {
                            continue;
                        }
                        let val = PyString::new(py, text);
                        ffi_set_item(py, dict.as_ptr(), key.as_ptr(), val.as_ptr())?;
                    }
                    (FlatVal::One(v), _) => {
                        let val = PyString::new(py, r.text(*v));
                        ffi_set_item(py, dict.as_ptr(), key.as_ptr(), val.as_ptr())?;
                    }
                    (FlatVal::Many(vs), _) => {
                        let list = PyList::new(py, vs.iter().map(|&v| r.text(v)))?;
                        ffi_set_item(py, dict.as_ptr(), key.as_ptr(), list.as_ptr())?;
                        lists.push((key.clone_ref(py), list.unbind()));
                    }
                }
            }
            return Ok((dict, lists));
        }
        let dict = PyDict::new(py);
        let mut keys = Vec::with_capacity(attributes.len());
        let mut values = Vec::with_capacity(attributes.len());
        let mut shape_text = String::with_capacity(attributes.len() * 8);
        for (name, value) in attributes {
            let key = flat_key(py, name);
            match value {
                FlatVal::NotApplicable => {
                    ffi_set_item(
                        py,
                        dict.as_ptr(),
                        key.as_ptr(),
                        batch_keys.not_applicable.as_ptr(),
                    )?;
                    keys.push(key.unbind());
                    values.push(ShapeVal::NotApplicable);
                }
                FlatVal::One(v) => {
                    let text = r.text(*v);
                    let val = PyString::new(py, text);
                    ffi_set_item(py, dict.as_ptr(), key.as_ptr(), val.as_ptr())?;
                    keys.push(key.unbind());
                    let start = shape_text.len() as u32;
                    shape_text.push_str(text);
                    values.push(ShapeVal::Span(start, shape_text.len() as u32));
                }
                FlatVal::Many(vs) => {
                    let list = PyList::new(py, vs.iter().map(|&v| r.text(v)))?;
                    ffi_set_item(py, dict.as_ptr(), key.as_ptr(), list.as_ptr())?;
                    lists.push((key.clone().unbind(), list.unbind()));
                    keys.push(key.unbind());
                    values.push(ShapeVal::List);
                }
            }
        }
        if let std::collections::hash_map::Entry::Vacant(slot) = self.shapes.entry(hash) {
            slot.insert(Shape {
                names: attributes.iter().map(|&(name, _)| name).collect(),
                keys,
                text: shape_text,
                values,
                dict: dict.clone().unbind(),
            });
        }
        Ok((dict, lists))
    }

    /// A full element dict: a copy of the first equal element's, or else
    /// built field by field.
    fn element<'py>(
        &mut self,
        py: Python<'py>,
        keys: &BatchKeys<'py>,
        e: &DecodedElement<'static>,
    ) -> PyResult<Bound<'py, PyDict>> {
        if !self.on {
            return elem_to_dict(py, keys, e);
        }
        use std::hash::{Hash, Hasher};
        let mut hash = Fx::default();
        (e.element_id, e.pattern_id, e.vin_schema_id).hash(&mut hash);
        (e.created_on, e.wmi_id, e.to_be_qced).hash(&mut hash);
        for text in [&e.value, &e.attribute_id, &e.source, &e.keys] {
            hash_text(&mut hash, text);
        }
        match self.elements.entry(hash.finish()) {
            std::collections::hash_map::Entry::Occupied(seen) => {
                let (element, dict) = seen.get();
                if same_element(element, e) {
                    dict.bind(py).copy()
                } else {
                    elem_to_dict(py, keys, e)
                }
            }
            std::collections::hash_map::Entry::Vacant(slot) => {
                let dict = elem_to_dict(py, keys, e)?;
                slot.insert((e.clone(), dict.clone().unbind()));
                Ok(dict)
            }
        }
    }
}

/// Borrowed text (database text, mostly) hashes by address and length,
/// owned text by content. Equal text may then hash apart and be built
/// again; unequal text never passes [`same_element`].
#[allow(clippy::ptr_arg)] // which `Cow` variant it is decides the hash
fn hash_text(hash: &mut Fx, text: &std::borrow::Cow<'static, str>) {
    use std::hash::{Hash, Hasher};
    match text {
        std::borrow::Cow::Borrowed(text) => {
            hash.write_usize(text.as_ptr() as usize);
            hash.write_usize(text.len());
        }
        std::borrow::Cow::Owned(text) => text.hash(hash),
    }
}

/// `a == b`, comparing text by address first.
fn same_element(a: &DecodedElement<'_>, b: &DecodedElement<'_>) -> bool {
    let same = |a: &str, b: &str| std::ptr::eq(a, b) || a == b;
    (a.element_id, a.pattern_id, a.vin_schema_id) == (b.element_id, b.pattern_id, b.vin_schema_id)
        && (a.created_on, a.wmi_id, a.to_be_qced) == (b.created_on, b.wmi_id, b.to_be_qced)
        && same(&a.value, &b.value)
        && same(&a.attribute_id, &b.attribute_id)
        && same(&a.source, &b.source)
        && same(&a.keys, &b.keys)
        && same(a.group_name, b.group_name)
        && same(a.variable, b.variable)
        && same(a.code, b.code)
        && same(a.data_type, b.data_type)
        && same(a.decode, b.decode)
}

/// All input VINs extracted from a Python sequence/iterable into one contiguous
/// UTF-8 buffer (avoiding one heap `String` per VIN under the GIL), optionally
/// retaining the original immutable Python `str` objects for already-clean VINs
/// so `decode_batch` can reuse them with a single `Py_INCREF`.
struct PyVins {
    bytes: Vec<u8>,
    offsets: Vec<usize>,
    py_vins: Vec<Option<Py<PyString>>>,
}

impl PyVins {
    fn extract(vins: &Bound<'_, PyAny>, keep_py: bool) -> PyResult<Self> {
        if vins.is_instance_of::<PyString>() || vins.is_instance_of::<PyBytes>() {
            return Err(PyTypeError::new_err(format!(
                "vins must be a sequence or iterable of str, not {}",
                type_name(vins)
            )));
        }
        let py = vins.py();
        let push_str = |s: pyo3::Borrowed<'_, '_, PyString>,
                        bytes: &mut Vec<u8>,
                        offsets: &mut Vec<usize>,
                        py_vins: &mut Vec<Option<Py<PyString>>>|
         -> PyResult<()> {
            let text = s.to_str()?;
            bytes.extend_from_slice(text.as_bytes());
            offsets.push(bytes.len());
            if keep_py {
                // Clean printable non-lowercase ASCII passes `sanitize_into` unchanged.
                let clean = text
                    .bytes()
                    .all(|b| b > 0x20 && b < 0x7F && !b.is_ascii_lowercase());
                py_vins.push(clean.then(|| s.to_owned().unbind()));
            }
            Ok(())
        };
        if let Ok(list) = vins.cast::<PyList>() {
            let n = list.len();
            let mut bytes = Vec::with_capacity(n * 18);
            let mut offsets = Vec::with_capacity(n + 1);
            offsets.push(0);
            let mut py_vins = if keep_py {
                Vec::with_capacity(n)
            } else {
                Vec::new()
            };
            let list_ptr = list.as_ptr();
            for i in 0..n {
                // SAFETY: `i < n` and `list` is a live `PyList` under the GIL;
                // `PyList_GetItem` returns a borrowed reference without refcount traffic.
                let ptr = unsafe { ffi::PyList_GetItem(list_ptr, i as isize) };
                let item = unsafe { pyo3::Borrowed::from_ptr(py, ptr) };
                let s = item.cast::<PyString>()?;
                push_str(s, &mut bytes, &mut offsets, &mut py_vins)?;
            }
            return Ok(Self {
                bytes,
                offsets,
                py_vins,
            });
        }
        if let Ok(tuple) = vins.cast::<PyTuple>() {
            let n = tuple.len();
            let mut bytes = Vec::with_capacity(n * 18);
            let mut offsets = Vec::with_capacity(n + 1);
            offsets.push(0);
            let mut py_vins = if keep_py {
                Vec::with_capacity(n)
            } else {
                Vec::new()
            };
            let tuple_ptr = tuple.as_ptr();
            for i in 0..n {
                // SAFETY: `i < n` and `tuple` is a live `PyTuple` under the GIL.
                let ptr = unsafe { ffi::PyTuple_GetItem(tuple_ptr, i as isize) };
                let item = unsafe { pyo3::Borrowed::from_ptr(py, ptr) };
                let s = item.cast::<PyString>()?;
                push_str(s, &mut bytes, &mut offsets, &mut py_vins)?;
            }
            return Ok(Self {
                bytes,
                offsets,
                py_vins,
            });
        }
        let iter = vins.try_iter()?;
        let hint = vins.len().unwrap_or(0);
        let mut bytes = Vec::with_capacity(hint * 18);
        let mut offsets = Vec::with_capacity(hint + 1);
        offsets.push(0);
        let mut py_vins = if keep_py {
            Vec::with_capacity(hint)
        } else {
            Vec::new()
        };
        for item in iter {
            let item = item?;
            let s = item.cast::<PyString>()?;
            push_str(s.as_borrowed(), &mut bytes, &mut offsets, &mut py_vins)?;
        }
        Ok(Self {
            bytes,
            offsets,
            py_vins,
        })
    }

    fn len(&self) -> usize {
        self.offsets.len() - 1
    }

    fn slices(&self) -> Vec<&str> {
        let mut out = Vec::with_capacity(self.len());
        for pair in self.offsets.windows(2) {
            // SAFETY: every slice pushed into `self.bytes` was valid UTF-8.
            out.push(unsafe { std::str::from_utf8_unchecked(&self.bytes[pair[0]..pair[1]]) });
        }
        out
    }

    #[inline]
    fn py_vin(&self, index: usize) -> Option<&Py<PyString>> {
        self.py_vins.get(index).and_then(Option::as_ref)
    }
}

/// The optional per-VIN caller years for a batch, validated against the VIN
/// count. vPIC's batch API carries one optional model year per VIN line, so the
/// binding takes a parallel list; a silent zip-truncation would misattribute
/// years, hence the hard length check.
fn check_years(vin_count: usize, years: &Option<Vec<Option<i32>>>) -> PyResult<()> {
    if let Some(ys) = years {
        if ys.len() != vin_count {
            return Err(PyValueError::new_err(format!(
                "years has {} entries but vins has {}; pass one entry (int or None) per VIN",
                ys.len(),
                vin_count
            )));
        }
    }
    Ok(())
}

/// Decode a single VIN to a dict.
///
/// The default is the attributes shape; `full=True` swaps in the per-element
/// provenance list, which costs ~615 dict stores per VIN instead of ~41.
#[pyfunction]
#[pyo3(signature = (vin, *, year = None, full = false, now = None))]
fn decode<'py>(
    py: Python<'py>,
    vin: &str,
    year: Option<i32>,
    full: bool,
    now: Option<Bound<'py, PyDateTime>>,
) -> PyResult<Bound<'py, PyDict>> {
    let (now_micros, _) = decode_clock(now.as_ref())?;
    let keys = BatchKeys::new(py)?;
    if full {
        Ok(result_to_dict(
            py,
            &keys,
            &ultravin::decode_at(vin, year, now_micros),
            &mut Memo::default(),
            None,
        )?
        .0)
    } else {
        let flat = ultravin::Db::embedded().decode_flat_single_at(
            vin,
            year,
            now_micros,
            RawFlatTextBuilder::default(),
        );
        Ok(flat_to_dict(py, &keys, &flat, &mut Memo::default(), None)?.0)
    }
}

/// Decode a batch of VINs to a list of dicts.
///
/// The decode work runs in parallel with the GIL released; only marshalling
/// results into Python dicts holds the GIL (with `full=True`, batch by batch
/// while the decode goes on).
#[pyfunction]
#[pyo3(signature = (vins, *, years = None, full = false, now = None))]
fn decode_batch<'py>(
    py: Python<'py>,
    vins: &Bound<'py, PyAny>,
    years: Option<Vec<Option<i32>>>,
    full: bool,
    now: Option<Bound<'py, PyDateTime>>,
) -> PyResult<Bound<'py, PyList>> {
    let py_vins = PyVins::extract(vins, true)?;
    let n = py_vins.len();
    check_years(n, &years)?;
    let (now_micros, _) = decode_clock(now.as_ref())?;
    let years = years.as_deref();
    if n == 0 {
        return ffi_new_list(py, 0);
    }
    let slices = py_vins.slices();
    // A singleton has no work to distribute. Use the existing single decoder
    // while retaining batch validation, the released GIL and the list shape.
    if let [vin] = slices.as_slice() {
        let year = years.and_then(|years| years.first()).copied().flatten();
        let vin_obj = py_vins.py_vin(0);
        let keys = BatchKeys::new(py)?;
        let result = if full {
            let result = py.detach(|| ultravin::decode_at(vin, year, now_micros));
            result_to_dict(py, &keys, &result, &mut Memo::default(), vin_obj)?.0
        } else {
            let db = ultravin::Db::embedded();
            let result = py.detach(|| {
                db.decode_flat_single_at(vin, year, now_micros, RawFlatTextBuilder::default())
            });
            flat_to_dict(py, &keys, &result, &mut Memo::default(), vin_obj)?.0
        };
        let list = ffi_new_list(py, 1)?;
        ffi_list_set_steal(py, list.as_ptr(), 0, result.into_any())?;
        return Ok(list);
    }
    let db = ultravin::Db::embedded();
    let out_list = ffi_new_list(py, n)?.unbind();
    let owned_keys = OwnedBatchKeys::new(py)?;
    if full {
        let mut dicts = Dicts::<FullTemplate>::new(out_list, owned_keys);
        let decoded = py.detach(|| {
            db.decode_batch_stream_strs_at(&slices, years, now_micros, |batch| {
                let ids = batch.result_ids().iter().map(|&id| Some(id));
                let ids = ids.chain(std::iter::repeat(None));
                let rows = batch.input_indices().zip(ids).zip(batch.iter());
                let rows = rows.map(|((index, id), result)| (index, id, result));
                dicts.build(
                    rows,
                    &py_vins,
                    |r| &r.vin,
                    |py, keys, r, memo, vin_obj| {
                        let (dict, error_codes, elem_refs) =
                            result_to_dict(py, keys, r, memo, vin_obj)?;
                        let template = FullTemplate {
                            header: dict.clone().unbind(),
                            elements: elem_refs.into_boxed_slice(),
                            codes_is_zero: r.error_codes == [0],
                            error_codes: error_codes.unbind(),
                        };
                        Ok((dict, template))
                    },
                    copy_full,
                );
            })
        });
        decoded.map_err(|error| PyRuntimeError::new_err(error.to_string()))?;
        dicts.finish(py)
    } else {
        let mut dicts = Dicts::<FlatTemplate>::new(out_list, owned_keys);
        let flatten = |index: usize, result: &DecodeResult<'static>, repeat: bool| {
            if repeat {
                if py_vins.py_vin(index).is_some() {
                    FlatRow::RepeatClean
                } else {
                    FlatRow::RepeatVin(result.vin.clone())
                }
            } else {
                FlatRow::Full(FlatText::new(db, result))
            }
        };
        fn to_flat_dict<'py>(
            py: Python<'py>,
            keys: &BatchKeys<'py>,
            row: &FlatRow,
            memo: &mut Memo,
            vin_obj: Option<&Py<PyString>>,
        ) -> PyResult<(Bound<'py, PyDict>, FlatTemplate)> {
            match row {
                FlatRow::Full(flat) => {
                    let (dict, error_codes, attrs, lists) =
                        flat_to_dict(py, keys, flat, memo, vin_obj)?;
                    let template = FlatTemplate {
                        header: dict.clone().unbind(),
                        attributes: attrs.unbind(),
                        lists: lists.into_boxed_slice(),
                        codes_is_zero: flat.error_codes == [0],
                        error_codes: error_codes.unbind(),
                    };
                    Ok((dict, template))
                }
                FlatRow::RepeatClean | FlatRow::RepeatVin(_) => Err(PyRuntimeError::new_err(
                    "a repeated flat row arrived before its result",
                )),
            }
        }
        // Moderate flat batches decode completely in one GIL-released parallel
        // pass, then build all Python dicts in one uninterrupted GIL loop so
        // workers never lock-step with per-64-row GIL acquisitions.
        const FLAT_COLLECT_MAX_ROWS: usize = 65_536;
        if n <= FLAT_COLLECT_MAX_ROWS {
            let mut batches = Vec::with_capacity(n.div_ceil(64));
            let decoded = py.detach(|| {
                db.decode_batch_flat_rows_slice_at(
                    &slices,
                    years,
                    now_micros,
                    RawFlatRowBuilder::default,
                    flatten,
                    |rows| {
                        batches.push(rows);
                    },
                )
            });
            decoded.map_err(|error| PyRuntimeError::new_err(error.to_string()))?;
            for rows in batches {
                dicts.build_with_py(
                    py,
                    rows.into_iter(),
                    &py_vins,
                    flat_vin,
                    to_flat_dict,
                    copy_flat,
                );
            }
            dicts.finish(py)
        } else {
            let decoded = py.detach(|| {
                db.decode_batch_flat_rows_slice_at(
                    &slices,
                    years,
                    now_micros,
                    RawFlatRowBuilder::default,
                    flatten,
                    |rows| {
                        dicts.build(
                            rows.into_iter(),
                            &py_vins,
                            flat_vin,
                            to_flat_dict,
                            copy_flat,
                        );
                    },
                )
            });
            decoded.map_err(|error| PyRuntimeError::new_err(error.to_string()))?;
            dicts.finish(py)
        }
    }
}

/// A flat row of a batch call: its result, or a repeat marker when an earlier
/// row of its batch had the same result id (avoiding per-row `String` clones
/// whenever the caller's Python VIN object is already clean).
enum FlatRow {
    Full(FlatText),
    RepeatClean,
    RepeatVin(String),
}

fn flat_vin(row: &FlatRow) -> &str {
    match row {
        FlatRow::Full(flat) => flat.text(flat.vin),
        FlatRow::RepeatVin(vin) => vin,
        FlatRow::RepeatClean => "",
    }
}

struct FlatTemplate {
    header: Py<PyDict>,
    attributes: Py<PyDict>,
    /// Multi-valued `(key, list)` entries of `attributes`; usually empty.
    lists: Box<[(Py<PyString>, Py<PyList>)]>,
    codes_is_zero: bool,
    error_codes: Py<PyList>,
}

struct FullTemplate {
    header: Py<PyDict>,
    elements: Box<[Py<PyDict>]>,
    codes_is_zero: bool,
    error_codes: Py<PyList>,
}

/// An independent copy of a flat dict with another `vin`: its attributes dict
/// and any multi-valued lists are copied directly via cached references without
/// scanning the dict.
fn copy_flat<'py>(
    py: Python<'py>,
    keys: &BatchKeys<'py>,
    tpl: &FlatTemplate,
    vin_obj: *mut ffi::PyObject,
) -> PyResult<Bound<'py, PyDict>> {
    let copy = ffi_copy_dict(py, tpl.header.as_ptr())?;
    ffi_set_item(py, copy.as_ptr(), keys.vin, vin_obj)?;
    let codes = copy_error_codes(py, keys, tpl.codes_is_zero, tpl.error_codes.as_ptr())?;
    ffi_set_item(py, copy.as_ptr(), keys.error_codes, codes.as_ptr())?;
    let attrs = ffi_copy_dict(py, tpl.attributes.as_ptr())?;
    for (name, list) in &tpl.lists {
        let list_copy = ffi_copy_list(py, list.as_ptr())?;
        ffi_set_item(py, attrs.as_ptr(), name.as_ptr(), list_copy.as_ptr())?;
    }
    ffi_set_item(py, copy.as_ptr(), keys.attributes, attrs.as_ptr())?;
    Ok(copy)
}

/// An independent copy of a full dict with another `vin`: its element list
/// and each element dict are copied directly into a pre-sized `PyList` with
/// zero intermediate `Vec` or redundant refcount traffic.
fn copy_full<'py>(
    py: Python<'py>,
    keys: &BatchKeys<'py>,
    tpl: &FullTemplate,
    vin_obj: *mut ffi::PyObject,
) -> PyResult<Bound<'py, PyDict>> {
    let copy = ffi_copy_dict(py, tpl.header.as_ptr())?;
    ffi_set_item(py, copy.as_ptr(), keys.vin, vin_obj)?;
    let codes = copy_error_codes(py, keys, tpl.codes_is_zero, tpl.error_codes.as_ptr())?;
    ffi_set_item(py, copy.as_ptr(), keys.error_codes, codes.as_ptr())?;
    let elems = ffi_new_list(py, tpl.elements.len())?;
    for (i, elem) in tpl.elements.iter().enumerate() {
        let ec = ffi_copy_dict(py, elem.as_ptr())?;
        ffi_list_set_steal(py, elems.as_ptr(), i, ec.into_any())?;
    }
    ffi_set_item(py, copy.as_ptr(), keys.elements, elems.as_ptr())?;
    Ok(copy)
}

/// A batch call's dicts, written directly into the final `PyList` by input index.
struct Dicts<T> {
    out: Py<PyList>,
    keys: OwnedBatchKeys,
    /// The template of the first dict built for each result id.
    templates: FxMap<u64, T>,
    /// The first conversion error; no dicts are built after it.
    failed: Option<PyErr>,
    memo: Memo,
}

impl<T> Dicts<T> {
    fn new(out: Py<PyList>, keys: OwnedBatchKeys) -> Self {
        Self {
            out,
            keys,
            templates: FxMap::default(),
            failed: None,
            memo: Memo::new(),
        }
    }

    /// Build one batch's dicts, taking the GIL once: each `(index, id, row)`
    /// is copied from an earlier template with its id, with the row's `vin`,
    /// or else built by `to_dict`.
    fn build<R>(
        &mut self,
        rows: impl Iterator<Item = (usize, Option<u64>, R)>,
        py_vins: &PyVins,
        vin: impl Fn(&R) -> &str,
        to_dict: impl for<'py> Fn(
            Python<'py>,
            &BatchKeys<'py>,
            &R,
            &mut Memo,
            Option<&Py<PyString>>,
        ) -> PyResult<(Bound<'py, PyDict>, T)>,
        copy: impl for<'py> Fn(
            Python<'py>,
            &BatchKeys<'py>,
            &T,
            *mut ffi::PyObject,
        ) -> PyResult<Bound<'py, PyDict>>,
    ) {
        if self.failed.is_some() {
            return;
        }
        Python::attach(|py| self.build_with_py(py, rows, py_vins, vin, to_dict, copy));
    }

    fn build_with_py<'py, R>(
        &mut self,
        py: Python<'py>,
        rows: impl Iterator<Item = (usize, Option<u64>, R)>,
        py_vins: &PyVins,
        vin: impl Fn(&R) -> &str,
        to_dict: impl for<'a> Fn(
            Python<'a>,
            &BatchKeys<'a>,
            &R,
            &mut Memo,
            Option<&Py<PyString>>,
        ) -> PyResult<(Bound<'a, PyDict>, T)>,
        copy: impl for<'a> Fn(
            Python<'a>,
            &BatchKeys<'a>,
            &T,
            *mut ffi::PyObject,
        ) -> PyResult<Bound<'a, PyDict>>,
    ) {
        if self.failed.is_some() {
            return;
        }
        let keys = self.keys.borrow(py);
        let out_ptr = self.out.as_ptr();
        for (index, id, row) in rows {
            let vin_obj = py_vins.py_vin(index);
            let built = if let Some(tpl) = id.and_then(|id| self.templates.get(&id)) {
                let owned_vin;
                let vin_ptr = match vin_obj {
                    Some(v) => v.as_ptr(),
                    None => {
                        owned_vin = PyString::new(py, vin(&row));
                        owned_vin.as_ptr()
                    }
                };
                copy(py, &keys, tpl, vin_ptr).map(|dict| (dict, None))
            } else {
                to_dict(py, &keys, &row, &mut self.memo, vin_obj)
                    .map(|(dict, tpl)| (dict, id.map(|id| (id, tpl))))
            };
            match built {
                Ok((dict, new_tpl)) => {
                    if let Err(error) = ffi_list_set_steal(py, out_ptr, index, dict.into_any()) {
                        return self.failed = Some(error);
                    }
                    if let Some((id, tpl)) = new_tpl {
                        self.templates.insert(id, tpl);
                    }
                }
                Err(error) => return self.failed = Some(error),
            }
        }
    }

    fn finish(self, py: Python<'_>) -> PyResult<Bound<'_, PyList>> {
        if let Some(error) = self.failed {
            return Err(error);
        }
        Ok(self.out.into_bound(py))
    }
}

/// Decode a single VIN to a JSON object string (same shape as `decode`).
#[pyfunction]
#[pyo3(signature = (vin, *, year = None, full = false, now = None))]
fn decode_json(
    vin: &str,
    year: Option<i32>,
    full: bool,
    now: Option<Bound<'_, PyDateTime>>,
) -> PyResult<String> {
    let (now_micros, _) = decode_clock(now.as_ref())?;
    Ok(if full {
        ultravin::decode_json_at(vin, year, now_micros)
    } else {
        ultravin::decode_json_flat_at(vin, year, now_micros)
    })
}

/// Decoder and embedded-data release identity.
#[pyfunction]
fn provenance(py: Python<'_>) -> PyResult<Bound<'_, PyDict>> {
    let p = ultravin::provenance();
    let out = PyDict::new(py);
    out.set_item("data_month", p.data_month)?;
    out.set_item("artifact_blake3", p.artifact_blake3)?;
    out.set_item("decoder_version", p.decoder_version)?;
    Ok(out)
}

/// The variable names whose `attributes` value is always a list.
#[pyfunction]
fn multi_valued() -> Vec<&'static str> {
    ultravin::multi_valued_variables(ultravin::Db::embedded())
}

/// The static element table: one `(variable, element_id, group_name, code,
/// data_type, decode)` dict per public element, for callers that want to pin to
/// element ids rather than the vPIC variable names (which NHTSA renames between
/// data releases).
#[pyfunction]
fn elements(py: Python<'_>) -> PyResult<Vec<Bound<'_, PyDict>>> {
    let db = ultravin::Db::embedded();
    let mut out = Vec::new();
    for e in db.elements() {
        let Some(decode) = ultravin::public_decode(db, e) else {
            continue;
        };
        let d = PyDict::new(py);
        d.set_item(intern!(py, "variable"), db.s(e.name.to_native()))?;
        d.set_item(intern!(py, "element_id"), e.id.to_native())?;
        d.set_item(intern!(py, "group_name"), db.s(e.groupname.to_native()))?;
        d.set_item(intern!(py, "code"), db.s(e.code.to_native()))?;
        d.set_item(intern!(py, "data_type"), db.s(e.datatype.to_native()))?;
        d.set_item(intern!(py, "decode"), decode)?;
        out.push(d);
    }
    Ok(out)
}

/// Construct a Python `str` from a pre-classified [`ultravin::JsonEncoding`],
/// using CPython's fast ASCII / Latin-1 decoders whenever the batch allows it.
fn json_encoding_to_py_str<'py>(
    py: Python<'py>,
    encoded: ultravin::JsonEncoding,
) -> PyResult<Bound<'py, PyString>> {
    match encoded {
        ultravin::JsonEncoding::Ascii(text) => {
            let len = ffi::Py_ssize_t::try_from(text.len())
                .map_err(|_| PyValueError::new_err("JSON output exceeds platform string size"))?;
            // SAFETY: `text` contains only ASCII bytes (`< 0x80`).
            let ptr =
                unsafe { ffi::PyUnicode_DecodeASCII(text.as_ptr().cast(), len, std::ptr::null()) };
            if ptr.is_null() {
                return Err(PyErr::fetch(py));
            }
            // SAFETY: `ptr` is a newly allocated owned `PyUnicodeObject`.
            Ok(unsafe { Bound::from_owned_ptr(py, ptr).cast_into_unchecked::<PyString>() })
        }
        ultravin::JsonEncoding::Latin1(bytes) => {
            let len = ffi::Py_ssize_t::try_from(bytes.len())
                .map_err(|_| PyValueError::new_err("JSON output exceeds platform string size"))?;
            // SAFETY: `bytes` are ISO-8859-1 code points.
            let ptr = unsafe {
                ffi::PyUnicode_DecodeLatin1(bytes.as_ptr().cast(), len, std::ptr::null())
            };
            if ptr.is_null() {
                return Err(PyErr::fetch(py));
            }
            // SAFETY: `ptr` is a newly allocated owned `PyUnicodeObject`.
            Ok(unsafe { Bound::from_owned_ptr(py, ptr).cast_into_unchecked::<PyString>() })
        }
        ultravin::JsonEncoding::Utf8(text) => Ok(PyString::new(py, &text)),
    }
}

/// Decode a batch of VINs to a single JSON array string.
///
/// Decode *and* JSON serialization run in parallel with the GIL released; the
/// caller gets back one string (`json.loads` it for a list equal to
/// `decode_batch`). For large batches this is several times faster than
/// `decode_batch`, which must build a ~15-key dict per element under the GIL.
#[pyfunction]
#[pyo3(signature = (vins, *, years = None, full = false, now = None))]
fn decode_batch_json<'py>(
    py: Python<'py>,
    vins: &Bound<'py, PyAny>,
    years: Option<Vec<Option<i32>>>,
    full: bool,
    now: Option<Bound<'py, PyDateTime>>,
) -> PyResult<Bound<'py, PyString>> {
    let py_vins = PyVins::extract(vins, false)?;
    check_years(py_vins.len(), &years)?;
    let (now_micros, _) = decode_clock(now.as_ref())?;
    let slices = py_vins.slices();
    let encoded = py.detach(|| {
        let years = years.as_deref();
        if let [vin] = slices.as_slice() {
            let year = years.and_then(|years| years.first()).copied().flatten();
            let json = if full {
                ultravin::decode_json_at(vin, year, now_micros)
            } else {
                ultravin::decode_json_flat_at(vin, year, now_micros)
            };
            return ultravin::JsonEncoding::Utf8(format!("[{json}]"));
        }
        ultravin::Db::embedded().batch_json_for_python_at(&slices, years, now_micros, full, false)
    });
    json_encoding_to_py_str(py, encoded)
}

/// Internal CLI path: decode and frame one compact JSON object per line.
#[pyfunction]
#[pyo3(signature = (vins, *, years = None, full = false, now = None))]
fn _decode_batch_jsonl<'py>(
    py: Python<'py>,
    vins: &Bound<'py, PyAny>,
    years: Option<Vec<Option<i32>>>,
    full: bool,
    now: Option<Bound<'py, PyDateTime>>,
) -> PyResult<Bound<'py, PyString>> {
    let py_vins = PyVins::extract(vins, false)?;
    check_years(py_vins.len(), &years)?;
    let (now_micros, _) = decode_clock(now.as_ref())?;
    let slices = py_vins.slices();
    let encoded = py.detach(|| {
        ultravin::Db::embedded().batch_json_for_python_at(
            &slices,
            years.as_deref(),
            now_micros,
            full,
            true,
        )
    });
    json_encoding_to_py_str(py, encoded)
}

/// Upper bound on a single `generate` request. A larger `n` is almost certainly a
/// mistake, and left unchecked it drives a multi-terabyte allocation that aborts
/// the process (uncatchable) rather than raising. Ten million VINs is already far
/// past any legitimate fixture.
const GENERATE_MAX: usize = 10_000_000;

/// A caller-supplied `now` as the `(now_micros, current_year)` pair the core
/// `generate` takes, both derived from that one instant so they cannot disagree.
///
/// A naive datetime is read as UTC, not as local time: the point of pinning a
/// clock is that the fixture replays identically, and local time would make the
/// same literal mean a different instant in another timezone. An aware one is
/// converted, so both spellings of an instant give the same pair.
///
/// Truncated to whole seconds because that is all `now_micros` carries; the WMI
/// publication dates it ends up compared against are calendar days anyway.
fn clock_from(now: &Bound<'_, PyDateTime>) -> PyResult<(i64, i32)> {
    let py = now.py();
    let datetime = py.import(intern!(py, "datetime"))?;
    let utc = datetime
        .getattr(intern!(py, "timezone"))?
        .getattr(intern!(py, "utc"))?;
    // Python defines a datetime as naive whenever `utcoffset()` is `None`,
    // covering both `tzinfo is None` and custom `tzinfo` subclasses.
    let aware = if now.call_method0(intern!(py, "utcoffset"))?.is_none() {
        let kwargs = PyDict::new(py);
        kwargs.set_item(intern!(py, "tzinfo"), &utc)?;
        now.call_method(intern!(py, "replace"), (), Some(&kwargs))?
    } else {
        now.as_any().clone()
    };
    let epoch = datetime
        .getattr(intern!(py, "datetime"))?
        .call1((1970, 1, 1, 0, 0, 0, 0, &utc))?;
    let delta = aware.sub(&epoch)?;
    let days: i64 = delta.getattr(intern!(py, "days"))?.extract()?;
    let seconds: i64 = delta.getattr(intern!(py, "seconds"))?.extract()?;
    // `timedelta` normalizes `seconds` to `0..86400` and `microseconds` to
    // `0..1_000_000`, giving exact floor(UTC seconds) without `f64` rounding.
    let micros = days
        .saturating_mul(86_400)
        .saturating_add(seconds)
        .saturating_mul(1_000_000);
    Ok((micros, ultravin::current_year_at(micros)))
}

fn decode_clock(now: Option<&Bound<'_, PyDateTime>>) -> PyResult<(i64, i32)> {
    match now {
        Some(dt) => clock_from(dt),
        None => {
            // One reading, derived twice. Calling `now_micros` and `current_year`
            // separately reads the clock twice, and the two can straddle a second
            // — or, once a year, the model-year boundary itself.
            let micros = ultravin::now_micros();
            Ok((micros, ultravin::current_year_at(micros)))
        }
    }
}

/// Generate `n` valid VINs, deterministic for a given `seed`.
///
/// Each VIN comes from a real WMI, a schema that WMI uses, and one of that
/// schema's patterns, so it decodes to real attributes rather than to an
/// unknown-manufacturer error. Filters are conjunctive; `vehicle_type` is a
/// VehicleType row id (2 = passenger car, 7 = MPV), and `year` (exact) or
/// `min_year`/`max_year` (an inclusive range) and `make` are what the VIN
/// decodes to — not merely the position-10 character or the WMI's
/// make links. Returns fewer than `n` when the filter matches nothing —
/// including a `wmi` that is in the data but not published yet, which the
/// decoder refuses to resolve and this refuses to emit. Every position a
/// pattern leaves open is randomized (serial digits, unpinned VDS/plant
/// positions, free key choices), so repeats are vanishingly rare — but nothing
/// dedups; `seeded` is the deduplicated corpus. Raises `ValueError` when `n`
/// exceeds `GENERATE_MAX`.
///
/// `now` freezes the clock the core function otherwise reads here, which is what
/// makes a seeded fixture reproducible past a year rollover. A `now` before the
/// Unix epoch leaves every WMI's publication date in the future, so nothing is
/// drawable and the result is empty rather than an error.
#[pyfunction]
#[pyo3(signature = (n, *, seed = 0, wmi = None, make = None, year = None, min_year = None, max_year = None, vehicle_type = None, invalid_rate = ultravin::DEFAULT_INVALID_RATE, now = None))]
// One parameter per documented keyword; collapsing them into a struct would only
// move the argument list into Python.
#[allow(clippy::too_many_arguments)]
fn generate<'py>(
    py: Python<'py>,
    n: usize,
    seed: u64,
    wmi: Option<String>,
    make: Option<String>,
    year: Option<i32>,
    min_year: Option<i32>,
    max_year: Option<i32>,
    vehicle_type: Option<i32>,
    invalid_rate: f64,
    now: Option<Bound<'py, PyDateTime>>,
) -> PyResult<Vec<String>> {
    if !(0.0..=1.0).contains(&invalid_rate) {
        return Err(PyValueError::new_err(format!(
            "invalid_rate={invalid_rate} must be between 0 and 1"
        )));
    }
    if n > GENERATE_MAX {
        return Err(PyValueError::new_err(format!(
            "n={n} is too large; generate at most {GENERATE_MAX} VINs per call"
        )));
    }
    let (now_micros, current_year) = decode_clock(now.as_ref())?;
    let filter = ultravin::Filter {
        wmi,
        make,
        year,
        min_year,
        max_year,
        vehicle_type,
        invalid_rate: Some(invalid_rate),
    };
    Ok(py.detach(|| {
        ultravin::generate(
            ultravin::Db::embedded(),
            n,
            seed,
            &filter,
            now_micros,
            current_year,
        )
    }))
}

/// One VIN per row of every requested data dimension — the brute-force list.
///
/// `dimensions` names any of `wmi`, `pattern`, `engine`, `vspec`, `exception`,
/// `default`; omit it for all six. This is large (the `pattern` dimension alone
/// is ~545k VINs), so ask for one dimension at a time unless you want the lot.
#[pyfunction]
#[pyo3(signature = (dimensions = None))]
fn sweep(py: Python<'_>, dimensions: Option<Vec<String>>) -> PyResult<Vec<String>> {
    let dims = match dimensions {
        None => ultravin::Dimension::ALL.to_vec(),
        Some(names) => names
            .iter()
            .map(|n| match n.as_str() {
                "wmi" => Ok(ultravin::Dimension::Wmi),
                "pattern" => Ok(ultravin::Dimension::Pattern),
                "engine" => Ok(ultravin::Dimension::Engine),
                "vspec" => Ok(ultravin::Dimension::VehicleSpec),
                "exception" => Ok(ultravin::Dimension::Exception),
                "default" => Ok(ultravin::Dimension::Default),
                other => Err(PyValueError::new_err(format!("unknown dimension: {other}"))),
            })
            .collect::<PyResult<Vec<_>>>()?,
    };
    Ok(py.detach(|| ultravin::sweep(ultravin::Db::embedded(), &dims, ultravin::current_year())))
}

/// The smallest VIN set that exercises every decode behaviour this data month
/// can reach — computed when the artifact was built, so it costs nothing here.
///
/// Use it as a decoder test corpus: a few hundred VINs that between them touch
/// every resolution rung, error code, conversion and tiebreak the data supports.
#[pyfunction]
fn cover_vins() -> Vec<String> {
    ultravin::Db::embedded().cover()
}

/// Every pair of descriptor character-classes each schema can distinguish.
///
/// The full output space cannot be enumerated — elements driven by disjoint
/// descriptor positions vary independently, so their values multiply. This is
/// the strongest coverage that is finite: strength-2 covering arrays, which buy
/// the interactions the decoder's own logic turns on (dedup, tiebreaks, an
/// element read while resolving a sibling) at roughly 3x the row sweep.
#[pyfunction]
#[pyo3(signature = (*, limit = 0))]
fn pairwise(py: Python<'_>, limit: usize) -> Vec<String> {
    py.detach(|| ultravin::pairwise(ultravin::Db::embedded(), ultravin::current_year(), limit))
}

/// Every decoding rule matched *and* every 2-way descriptor interaction covered,
/// in one corpus.
///
/// Each rule's own key seeds a VIN — the positions it pins stay pinned, so the
/// rule is guaranteed to match — and the positions it leaves free are chosen to
/// knock out outstanding class pairs. Cheaper than sweeping and pairing
/// separately, and stronger per VIN: the freed positions make sibling rules
/// co-match instead of being padding chosen so nothing else does.
#[pyfunction]
#[pyo3(signature = (*, limit = 0))]
fn seeded(py: Python<'_>, limit: usize) -> Vec<String> {
    py.detach(|| ultravin::seeded(ultravin::Db::embedded(), ultravin::current_year(), limit))
}

/// `Config` is a caller mistake (unknown column, bad element id) and `Io` is the
/// filesystem talking, so they get the two exceptions Python callers already
/// catch for those things.
fn arrow_err(e: ArrowError) -> PyErr {
    match e {
        ArrowError::Io(m) => PyOSError::new_err(m),
        ArrowError::Config(m) => PyValueError::new_err(m),
    }
}

/// The two Arrow C data interface capsule names, spelled as the protocol does.
const STREAM_CAPSULE: &CStr = c"arrow_array_stream";
const SCHEMA_CAPSULE: &CStr = c"arrow_schema";
const ARRAY_CAPSULE: &CStr = c"arrow_array";

/// The column an unnamed one-array Arrow source is understood as. A bare string
/// array carries no field name, and a VIN column is the only thing this decoder
/// could be being handed.
const BARE_ARRAY_COLUMN: &str = "vin";

/// `columns = None` means the wide default: every publicly decodable element.
///
/// An entry is an `element_id` (`int`) or a variable name (`str`). Ids are the
/// key NHTSA does not rename between data releases; names are the convenience.
fn column_specs(columns: Option<Vec<Bound<'_, PyAny>>>) -> PyResult<Vec<ColumnSpec>> {
    let Some(items) = columns else {
        return Ok(ultravin::all_public_ids(ultravin::Db::embedded())
            .into_iter()
            .map(ColumnSpec::Id)
            .collect());
    };
    let mut specs = Vec::with_capacity(items.len());
    for item in items {
        if let Ok(name) = item.cast::<PyString>() {
            specs.push(ColumnSpec::Name(name.to_cow()?.into_owned()));
            continue;
        }
        // `bool` is an `int` subclass in Python, so `True` would extract as
        // element id 1 — a real element, silently projected.
        match item.extract::<i32>() {
            Ok(id) if !item.is_instance_of::<PyBool>() => specs.push(ColumnSpec::Id(id)),
            _ => {
                return Err(PyTypeError::new_err(format!(
                    "columns entries are element ids (int) or variable names (str); got {}",
                    type_name(&item)
                )))
            }
        }
    }
    Ok(specs)
}

/// How to label the projected columns.
///
/// A schema-drift decision: `"variable"` reads better, `"id"` (`attr_<id>`)
/// survives NHTSA renaming a variable between monthly data releases.
fn column_names_from(mode: &str) -> PyResult<ColumnNames> {
    match mode {
        "variable" => Ok(ColumnNames::Variable),
        "id" => Ok(ColumnNames::Id),
        other => Err(PyValueError::new_err(format!(
            "column_names must be \"variable\" or \"id\"; got {other:?}"
        ))),
    }
}

/// A Python object's type name, for an error message. Falls back rather than
/// failing: a broken `__name__` must not replace the real complaint.
fn type_name(obj: &Bound<'_, PyAny>) -> String {
    obj.get_type()
        .name()
        .map(|n| n.to_string())
        .unwrap_or_else(|_| "an unknown type".to_string())
}

/// Move the `FFI_ArrowArrayStream` out of a producer's capsule.
///
/// The C data interface transfers ownership on export, so the struct is moved
/// out and an empty one left in its place — the capsule's own destructor then
/// finds nothing to release and cannot double-free the stream we now own.
fn stream_from_capsule(capsule: &Bound<'_, PyCapsule>) -> PyResult<FFI_ArrowArrayStream> {
    let ptr = capsule.pointer_checked(Some(STREAM_CAPSULE))?.as_ptr() as *mut FFI_ArrowArrayStream;
    if !ptr.is_aligned() {
        return Err(PyValueError::new_err(
            "importing an Arrow stream: misaligned capsule pointer",
        ));
    }
    // SAFETY: the capsule is named `arrow_array_stream`, which by protocol means
    // it holds one aligned, initialized `FFI_ArrowArrayStream` for us to take.
    Ok(unsafe { std::ptr::replace(ptr, FFI_ArrowArrayStream::empty()) })
}

/// One `RecordBatch` imported from an `__arrow_c_array__` pair of capsules.
///
/// A struct array is already a batch of named columns. Anything else is a single
/// unnamed column, which can only be the VINs — give it the name the decoder
/// autodetects and pass it through.
fn batch_from_capsules(
    schema_cap: &Bound<'_, PyCapsule>,
    array_cap: &Bound<'_, PyCapsule>,
) -> PyResult<RecordBatch> {
    let schema_ptr =
        schema_cap.pointer_checked(Some(SCHEMA_CAPSULE))?.as_ptr() as *mut FFI_ArrowSchema;
    let array_ptr = array_cap.pointer_checked(Some(ARRAY_CAPSULE))?.as_ptr() as *mut FFI_ArrowArray;
    if !schema_ptr.is_aligned() || !array_ptr.is_aligned() {
        return Err(PyValueError::new_err(
            "importing an Arrow array: misaligned capsule pointer",
        ));
    }
    // SAFETY: both capsules are protocol-named and aligned, so each holds one
    // initialized struct; both are moved out so the capsules' destructors
    // release nothing.
    let (schema, array) = unsafe {
        (
            std::ptr::replace(schema_ptr, FFI_ArrowSchema::empty()),
            std::ptr::replace(array_ptr, FFI_ArrowArray::empty()),
        )
    };
    if schema.release.is_none() || array.is_released() {
        return Err(PyValueError::new_err(
            "importing an Arrow array: already released",
        ));
    }
    // SAFETY: `array` and `schema` are live and were produced together by one
    // exporter, which is exactly the pairing `from_ffi` requires.
    let data = unsafe { from_ffi(array, &schema) }
        .map_err(|e| PyValueError::new_err(format!("importing an Arrow array: {e}")))?;
    column_batch(make_array(data))
        .map_err(|e| PyValueError::new_err(format!("importing an Arrow array: {e}")))
}

/// `fields`, every one nullable.
fn nullable(fields: &Fields) -> Fields {
    fields
        .iter()
        .map(|f| f.as_ref().clone().with_nullable(true))
        .collect()
}

/// A struct array as the batch of its columns; any other array as the lone,
/// unnamed VIN column.
fn column_batch(array: ArrayRef) -> Result<RecordBatch, ArrowRsError> {
    let (fields, columns) = match array.as_any().downcast_ref::<StructArray>() {
        // `flatten` folds a null struct row into every child, so a masked row
        // reads as nulls instead of exposing whatever its children hold. It
        // widens nullability only where a chunk has a masked row, so every
        // column is nullable here: a stream's batches must share one schema.
        Some(st) => {
            let (_, columns) = st.flatten();
            (nullable(st.fields()), columns)
        }
        None => (
            vec![Field::new(
                BARE_ARRAY_COLUMN,
                array.data_type().clone(),
                true,
            )]
            .into(),
            vec![array.clone()],
        ),
    };
    let options = RecordBatchOptions::new().with_row_count(Some(array.len()));
    RecordBatch::try_new_with_options(Arc::new(Schema::new(fields)), columns, &options)
}

/// A C stream read one array at a time exactly as a single array is: a struct
/// chunk as the batch of its columns, a bare one (a chunked column, a polars
/// Series) as the VIN column. `ArrowArrayStreamReader` takes only structs, and
/// drops a chunked StructArray's own nulls, exposing the masked rows' children.
struct BareStream {
    stream: FFI_ArrowArrayStream,
    data_type: DataType,
    schema: SchemaRef,
    done: bool,
}

fn stream_last_error(stream: &mut FFI_ArrowArrayStream, code: i32) -> String {
    // SAFETY: after a failed call, `get_last_error` returns null or a message
    // that lives until the next call on this stream.
    stream
        .get_last_error
        .map(|last| unsafe { last(stream) })
        .filter(|p| !p.is_null())
        .map(|p| {
            unsafe { std::ffi::CStr::from_ptr(p) }
                .to_string_lossy()
                .into_owned()
        })
        .unwrap_or_else(|| format!("error code {code}"))
}

impl Iterator for BareStream {
    type Item = Result<RecordBatch, ArrowRsError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let mut array = FFI_ArrowArray::empty();
        // SAFETY: a live stream's `get_next` fills `array` or reports an error.
        let code = unsafe { self.stream.get_next?(&mut self.stream, &mut array) };
        if code != 0 {
            self.done = true;
            let message = stream_last_error(&mut self.stream, code);
            return Some(Err(ArrowRsError::CDataInterface(format!(
                "reading an Arrow stream: {message}"
            ))));
        }
        if array.is_released() {
            self.done = true;
            return None;
        }
        // SAFETY: every array in the stream has the stream schema's data type.
        let data = unsafe { from_ffi_and_data_type(array, self.data_type.clone()) };
        Some(data.and_then(|data| column_batch(make_array(data))))
    }
}

impl RecordBatchReader for BareStream {
    fn schema(&self) -> SchemaRef {
        self.schema.clone()
    }
}

/// The Arrow input a source exposes, as a reader the decoder can pull from.
/// A stream is taken as-is; a single array becomes a one-batch stream.
fn arrow_input(source: &Bound<'_, PyAny>) -> PyResult<Box<dyn RecordBatchReader + Send>> {
    if source.hasattr(intern!(source.py(), "__arrow_c_stream__"))? {
        let capsule = source.call_method0(intern!(source.py(), "__arrow_c_stream__"))?;
        let mut stream = stream_from_capsule(capsule.cast::<PyCapsule>()?)?;
        // A released stream may keep its callbacks; only `release` says it is live.
        let get_schema = stream
            .get_schema
            .filter(|_| stream.release.is_some())
            .ok_or_else(|| PyValueError::new_err("importing an Arrow stream: already released"))?;
        let mut schema = FFI_ArrowSchema::empty();
        // SAFETY: a live stream's `get_schema` fills `schema` or returns a
        // non-zero error code.
        let code = unsafe { get_schema(&mut stream, &mut schema) };
        if code != 0 {
            let message = stream_last_error(&mut stream, code);
            return Err(PyValueError::new_err(format!(
                "importing an Arrow stream: {message}"
            )));
        }
        if schema.release.is_none() {
            return Err(PyValueError::new_err(
                "importing an Arrow stream: empty schema",
            ));
        }
        let field = Field::try_from(&schema)
            .map_err(|e| PyValueError::new_err(format!("importing an Arrow stream: {e}")))?;
        let data_type = field.data_type().clone();
        let schema = Arc::new(match &data_type {
            DataType::Struct(fields) => Schema::new(nullable(fields)),
            _ => Schema::new(vec![Field::new(BARE_ARRAY_COLUMN, data_type.clone(), true)]),
        });
        return Ok(Box::new(BareStream {
            stream,
            data_type,
            schema,
            done: false,
        }));
    }
    let capsules = source.call_method0(intern!(source.py(), "__arrow_c_array__"))?;
    let (schema_cap, array_cap): (Bound<'_, PyAny>, Bound<'_, PyAny>) = capsules.extract()?;
    let batch = batch_from_capsules(
        schema_cap.cast::<PyCapsule>()?,
        array_cap.cast::<PyCapsule>()?,
    )?;
    let schema = batch.schema();
    Ok(Box::new(RecordBatchIterator::new(vec![Ok(batch)], schema)))
}

/// Run one reader step, turning a panic into a stream error.
///
/// The exported stream's `get_next` is an `extern "C"` function that arrow-rs
/// does not wrap in `catch_unwind`, so a panic anywhere under it — a rayon pool
/// the process cannot grow under a pids limit, an i32 offset overflow assembling
/// an oversized string column — would unwind across the C boundary and abort the
/// interpreter instead of raising. Every batch on the capsule path passes
/// through here, so the worst case is a failed stream rather than a dead process.
///
/// `AssertUnwindSafe` is the honest label: a panic can leave the reader
/// half-advanced, which is why this reports an error rather than resuming.
fn caught<F>(poisoned: &mut bool, step: F) -> Option<Result<RecordBatch, ArrowRsError>>
where
    F: FnOnce() -> Option<Result<RecordBatch, ArrowRsError>>,
{
    if *poisoned {
        return Some(Err(ArrowRsError::ComputeError(
            "decode stream poisoned after an earlier panic".into(),
        )));
    }
    match catch_unwind(AssertUnwindSafe(step)) {
        Ok(Some(Err(err))) => {
            // `arrow-array`'s C stream `get_next` turns error strings into a
            // `CString` via `.expect(...)`; strip any NUL byte so it cannot
            // abort across FFI.
            let msg = err.to_string();
            if msg.contains('\0') {
                Some(Err(ArrowRsError::ComputeError(msg.replace('\0', " "))))
            } else {
                Some(Err(err))
            }
        }
        Ok(item) => item,
        Err(payload) => {
            *poisoned = true;
            let message = panic_message(payload.as_ref()).replace('\0', " ");
            Some(Err(ArrowRsError::ComputeError(format!(
                "panic while decoding: {message}"
            ))))
        }
    }
}

/// The message out of a panic payload, which is a `&str` or a `String` for every
/// panic the standard macros raise.
fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "no message".to_string()
    }
}

/// A dataset source as a `RecordBatchReader`.
///
/// [`ParquetChunkIter`] already yields decoded batches; this only restates its
/// schema and its errors in the shapes the Arrow C data interface takes, so a
/// parquet source and an Arrow source reach the same exit.
struct ParquetReader {
    inner: ParquetChunkIter,
    schema: SchemaRef,
    poisoned: bool,
}

impl Iterator for ParquetReader {
    type Item = Result<RecordBatch, ArrowRsError>;

    fn next(&mut self) -> Option<Self::Item> {
        let ParquetReader {
            inner, poisoned, ..
        } = self;
        caught(poisoned, move || {
            inner.next().map(|r| r.map_err(Into::into))
        })
    }
}

impl RecordBatchReader for ParquetReader {
    fn schema(&self) -> SchemaRef {
        self.schema.clone()
    }
}

/// Decode every batch an input reader yields, in the projected output shape.
///
/// This is what an exported decode stream runs: no Python object is touched in
/// `next`, so once it is inside an `FFI_ArrowArrayStream` the consumer drives the
/// whole decode from C.
struct DecodingReader {
    input: DecodingInput,
    decoder: ArrowDecoder,
    feedback: Option<BatchFeedback>,
    poisoned: bool,
}

enum DecodingInput {
    Fixed(Box<dyn RecordBatchReader + Send>),
    Auto(BatchRebatcher),
}

/// Drop unused columns before adaptive concatenation can allocate copies of
/// them. Projection itself only clones Arrow references.
struct ProjectedReader {
    input: Box<dyn RecordBatchReader + Send>,
    columns: Vec<usize>,
    schema: SchemaRef,
}

impl Iterator for ProjectedReader {
    type Item = Result<RecordBatch, ArrowRsError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.input
            .next()
            .map(|batch| batch.and_then(|batch| batch.project(&self.columns)))
    }
}

impl RecordBatchReader for ProjectedReader {
    fn schema(&self) -> SchemaRef {
        self.schema.clone()
    }
}

impl Iterator for DecodingReader {
    type Item = Result<RecordBatch, ArrowRsError>;

    fn next(&mut self) -> Option<Self::Item> {
        let DecodingReader {
            input,
            decoder,
            feedback,
            poisoned,
        } = self;
        caught(poisoned, move || {
            let started = Instant::now();
            let batch = match input {
                DecodingInput::Fixed(reader) => match reader.next()? {
                    Ok(batch) => batch,
                    Err(error) => return Some(Err(error)),
                },
                DecodingInput::Auto(reader) => {
                    let rows = feedback.as_ref().expect("adaptive feedback").next_rows();
                    match reader.next_batch(rows) {
                        Ok(Some(batch)) => batch,
                        Ok(None) => return None,
                        Err(error) => return Some(Err(error)),
                    }
                }
            };
            let decoded = if let Some(feedback) = feedback.as_ref() {
                let decoded = feedback.decode(batch.num_rows(), || {
                    let output = decoder.decode_batch(&batch)?;
                    let bytes = decoder.batch_working_bytes(&output);
                    Ok::<_, ArrowError>((output, bytes))
                });
                if let Ok(output) = &decoded {
                    feedback.observe_total(
                        output.num_rows(),
                        started.elapsed(),
                        decoder.batch_working_bytes(output),
                    );
                }
                decoded
            } else {
                decoder.decode_batch(&batch)
            }
            .map_err(Into::into);
            Some(decoded)
        })
    }
}

impl RecordBatchReader for DecodingReader {
    fn schema(&self) -> SchemaRef {
        self.decoder.out_schema().clone()
    }
}

/// A one-shot stream of decoded Arrow batches.
///
/// Both output doors — the C stream capsule and `to_parquet` — consume the
/// source, so the reader is taken out on first use and a second attempt raises
/// rather than handing back a silently truncated result.
#[pyclass(module = "ultravin._ultravin")]
struct DecodeStream {
    /// `None` once consumed. A `#[pyclass]` must be `Sync` and a reader is only
    /// `Send`, so the lock is also what makes sharing one across threads legal.
    reader: Mutex<Option<Box<dyn RecordBatchReader + Send>>>,
    schema: SchemaRef,
    /// The parquet source, when there was one — `to_parquet` must not write over
    /// the file it is still reading.
    src: Option<PathBuf>,
    row_group: usize,
    feedback: Option<BatchFeedback>,
}

impl DecodeStream {
    /// Take the reader, or say why there isn't one.
    fn take(&self) -> PyResult<Box<dyn RecordBatchReader + Send>> {
        self.reader
            .lock()
            .map_err(|_| {
                PyRuntimeError::new_err("this stream was left unusable by an earlier panic")
            })?
            .take()
            .ok_or_else(|| {
                PyRuntimeError::new_err(
                    "this DecodeStream has already been consumed; call decode_stream() again \
                     to re-read the source",
                )
            })
    }
}

#[pymethods]
impl DecodeStream {
    /// The initial model estimate, available after the real calibration batches.
    #[getter]
    fn batch_prediction<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyDict>>> {
        self.feedback
            .as_ref()
            .and_then(BatchFeedback::prediction)
            .map(|prediction| prediction_dict(py, &prediction))
            .transpose()
    }

    /// The Arrow C stream export: hand the decode to pyarrow, polars, duckdb, …
    ///
    /// `requested_schema` is accepted and ignored, which the protocol allows —
    /// the output schema is fixed by the projection and cannot be renegotiated.
    #[pyo3(signature = (requested_schema = None))]
    fn __arrow_c_stream__<'py>(
        &self,
        py: Python<'py>,
        requested_schema: Option<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyCapsule>> {
        let _ = requested_schema;
        PyCapsule::new_with_value(py, FFI_ArrowArrayStream::new(self.take()?), STREAM_CAPSULE)
    }

    /// The output schema, known before a single row is decoded.
    fn __arrow_c_schema__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyCapsule>> {
        let schema = FFI_ArrowSchema::try_from(self.schema.as_ref())
            .map_err(|e| PyValueError::new_err(format!("exporting the output schema: {e}")))?;
        PyCapsule::new_with_value(py, schema, SCHEMA_CAPSULE)
    }

    /// Decode straight to a parquet file, returning the rows written.
    ///
    /// The whole job stays in Rust with the GIL released — no row is ever a
    /// Python object — and peak memory is one chunk.
    #[pyo3(signature = (dst, *, compression = "snappy"))]
    fn to_parquet(&self, py: Python<'_>, dst: PathBuf, compression: &str) -> PyResult<usize> {
        let compression = parquet_compression_from(compression)?;
        // Refused before the reader is taken, so a rejected destination leaves
        // the stream usable — and, more to the point, leaves the source intact.
        // The sink is opened before the reader is taken too, so an unwritable
        // destination (a missing directory, no permission) also fails here.
        if let Some(src) = &self.src {
            check_dst_outside_src(src, &dst).map_err(arrow_err)?;
        }
        let schema = self.schema.clone();
        let sink = match &self.feedback {
            Some(feedback) => ParquetSink::create_adaptive_with_compression(
                schema,
                &dst,
                feedback.clone(),
                compression,
            ),
            None => ParquetSink::create_with_compression(schema, &dst, self.row_group, compression),
        }
        .map_err(arrow_err)?;
        let reader = self.take()?;
        py.detach(|| sink.write_all(reader.map(|r| r.map_err(ArrowError::from))))
            .map_err(arrow_err)
    }

    /// Decode straight to an Arrow IPC stream file, returning the rows written.
    ///
    /// Readable with `pyarrow.ipc.open_stream` or `polars.read_ipc_stream`.
    /// Defaults to LZ4 compression; combine with `decode_stream(..., dictionary=True)`
    /// for fastest wide output.
    #[pyo3(signature = (dst, *, compression = "lz4"))]
    fn to_ipc(&self, py: Python<'_>, dst: PathBuf, compression: &str) -> PyResult<usize> {
        let compression = ipc_compression_from(compression)?;
        if let Some(src) = &self.src {
            check_dst_outside_src(src, &dst).map_err(arrow_err)?;
        }
        let schema = self.schema.clone();
        let sink = match &self.feedback {
            Some(feedback) => IpcSink::create_adaptive(schema, &dst, compression, feedback.clone()),
            None => IpcSink::create(schema, &dst, compression),
        }
        .map_err(arrow_err)?;
        let reader = self.take()?;
        py.detach(|| sink.write_all(reader.map(|r| r.map_err(ArrowError::from))))
            .map_err(arrow_err)
    }

    /// The decode as a pandas `DataFrame`, via pyarrow.
    ///
    /// pyarrow is imported lazily and is not an ultravin dependency: everything
    /// else here reads and writes Arrow without it.
    fn to_pandas<'py>(slf: Bound<'py, Self>, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let pa = py.import(intern!(py, "pyarrow")).map_err(|e| {
            if e.is_instance_of::<PyImportError>(py) {
                PyImportError::new_err("to_pandas() requires pyarrow: pip install pyarrow")
            } else {
                e
            }
        })?;
        pa.call_method1(intern!(py, "table"), (slf,))?
            .call_method0(intern!(py, "to_pandas"))
    }
}

#[derive(FromPyObject)]
enum PyBatchSize {
    Boolean(bool),
    Rows(i64),
    Mode(String),
}

impl PyBatchSize {
    fn resolve(self) -> PyResult<Option<usize>> {
        match self {
            Self::Rows(rows) if rows > 0 => usize::try_from(rows)
                .map(Some)
                .map_err(|_| PyValueError::new_err("batch_size is too large")),
            Self::Mode(mode) if mode == "auto" => Ok(None),
            Self::Boolean(value) => Err(PyValueError::new_err(format!(
                "batch_size must be 'auto' or a positive integer, got {value}"
            ))),
            _ => Err(PyValueError::new_err(
                "batch_size must be 'auto' or a positive integer",
            )),
        }
    }
}

/// The predictive JSONL batch policy, for the predictor's calibration and benchmarks. No decode or clock work is
/// performed at construction; callers report only completed real batches.
#[pyclass(name = "_BatchTuner", module = "ultravin._ultravin")]
struct PyBatchTuner {
    feedback: BatchFeedback,
}

#[pymethods]
impl PyBatchTuner {
    #[new]
    #[pyo3(signature = (*, memory_bytes))]
    fn new(memory_bytes: usize) -> PyResult<Self> {
        let feedback = BatchFeedback::new_predictive(
            BatchFormat::Jsonl,
            memory_bytes,
            ultravin::predictor::worker_count(),
        )
        .map_err(|error| PyValueError::new_err(error.to_string()))?;
        Ok(Self { feedback })
    }

    fn next_rows(&self) -> usize {
        self.feedback.next_rows()
    }

    fn observe(&self, rows: usize, seconds: f64, output_bytes: usize) -> PyResult<()> {
        let elapsed = Duration::try_from_secs_f64(seconds).map_err(|_| {
            PyValueError::new_err("elapsed seconds must be finite and non-negative")
        })?;
        self.feedback.observe_total(rows, elapsed, output_bytes);
        Ok(())
    }

    #[getter]
    fn prediction<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyDict>>> {
        self.feedback
            .prediction()
            .map(|prediction| prediction_dict(py, &prediction))
            .transpose()
    }

    #[pyo3(signature = (vins, *, years = None, full = false, now = None))]
    fn decode_jsonl(
        &self,
        py: Python<'_>,
        vins: Vec<String>,
        years: Option<Vec<Option<i32>>>,
        full: bool,
        now: Option<Bound<'_, PyDateTime>>,
    ) -> PyResult<String> {
        check_years(vins.len(), &years)?;
        let (now_micros, _) = decode_clock(now.as_ref())?;
        Ok(py.detach(|| {
            self.feedback
                .decode(vins.len(), || {
                    let json =
                        ultravin::decode_batch_jsonl_at(&vins, years.as_deref(), now_micros, full);
                    let bytes = json.len();
                    Ok::<_, std::convert::Infallible>((json, bytes))
                })
                .expect("infallible JSONL serialization")
        }))
    }
}

fn prediction_dict<'py>(
    py: Python<'py>,
    prediction: &BatchPrediction,
) -> PyResult<Bound<'py, PyDict>> {
    let result = PyDict::new(py);
    result.set_item("model_version", prediction.model_version)?;
    result.set_item("batch_size", prediction.batch_size)?;
    result.set_item("workers", prediction.workers)?;
    result.set_item("slots_per_worker", prediction.slots_per_worker)?;
    result.set_item("max_inflight_rows", prediction.max_inflight_rows)?;
    result.set_item(
        "single_core_rows_per_second",
        prediction.single_core_rows_per_second,
    )?;
    result.set_item(
        "estimated_rows_per_second",
        prediction.estimated_rows_per_second,
    )?;
    result.set_item(
        "estimated_peak_rows_per_second",
        prediction.estimated_peak_rows_per_second,
    )?;
    result.set_item("target_fraction", prediction.target_fraction)?;
    result.set_item(
        "estimated_peak_rss_bytes",
        prediction.estimated_peak_rss_bytes,
    )?;
    result.set_item(
        "estimated_working_bytes",
        prediction.estimated_working_bytes,
    )?;
    result.set_item("memory_limited", prediction.memory_limited)?;
    Ok(result)
}

/// Estimate an output batch or a native per-worker batch and slot plan.
#[pyfunction]
#[pyo3(signature = (*, workers, single_core_rows_per_second, output = "parquet", batch_memory_mb = None, bytes_per_row = None))]
fn predict_batch_size<'py>(
    py: Python<'py>,
    workers: usize,
    single_core_rows_per_second: f64,
    output: &str,
    batch_memory_mb: Option<usize>,
    bytes_per_row: Option<f64>,
) -> PyResult<Bound<'py, PyDict>> {
    let (format, default_memory_mb) = match output {
        "parquet" | "arrow" => (BatchFormat::Columnar, 64),
        "jsonl" => (BatchFormat::Jsonl, 8),
        "native" => (BatchFormat::Native, 512),
        _ => {
            return Err(PyValueError::new_err(
                "output must be parquet, arrow, jsonl, or native",
            ))
        }
    };
    let memory_bytes = batch_memory_mb
        .unwrap_or(default_memory_mb)
        .checked_mul(1024 * 1024)
        .ok_or_else(|| PyValueError::new_err("batch_memory_mb is too large"))?;
    let prediction = predict_batch(
        workers,
        single_core_rows_per_second,
        format,
        memory_bytes,
        bytes_per_row.unwrap_or_else(|| format.default_bytes_per_row()),
    )
    .map_err(|error| PyValueError::new_err(error.to_string()))?;
    prediction_dict(py, &prediction)
}

fn parquet_compression_from(value: &str) -> PyResult<ParquetCompression> {
    match value {
        "snappy" => Ok(ParquetCompression::Snappy),
        "lz4" => Ok(ParquetCompression::Lz4),
        "none" => Ok(ParquetCompression::Uncompressed),
        _ => Err(PyValueError::new_err(format!(
            "compression must be 'snappy', 'lz4', or 'none', got {value:?}"
        ))),
    }
}

fn ipc_compression_from(value: &str) -> PyResult<IpcCompression> {
    match value {
        "lz4" => Ok(IpcCompression::Lz4),
        "none" => Ok(IpcCompression::Uncompressed),
        _ => Err(PyValueError::new_err(format!(
            "compression must be 'lz4' or 'none', got {value:?}"
        ))),
    }
}

/// Decode a dataset into a stream of Arrow batches.
///
/// `source` is a parquet file, a directory of them, or any object exposing the
/// Arrow C data interface (`__arrow_c_stream__` or `__arrow_c_array__`) — a
/// pyarrow `Table`/`RecordBatchReader`, a polars `DataFrame`, a duckdb result.
///
/// `column_names` labels the projection: `"variable"` (the default) uses the vPIC
/// variable name, `"id"` uses `attr_<element_id>`, which does not move when NHTSA
/// renames a variable. Either way both keys ride along as field metadata.
#[pyfunction]
#[pyo3(signature = (source, *, vin_column = None, year_column = None, columns = None, column_names = "variable", dictionary = false, batch_size = PyBatchSize::Mode("auto".to_owned()), batch_memory_mb = 64, sample_rows = 100, now = None))]
#[pyo3(
    text_signature = "(source, *, vin_column=None, year_column=None, columns=None, column_names='variable', dictionary=False, batch_size='auto', batch_memory_mb=64, sample_rows=100, now=None)"
)]
// One parameter per documented keyword; collapsing them into a struct would only
// move the argument list into Python.
#[allow(clippy::too_many_arguments)]
fn decode_stream(
    py: Python<'_>,
    source: &Bound<'_, PyAny>,
    vin_column: Option<String>,
    year_column: Option<String>,
    columns: Option<Vec<Bound<'_, PyAny>>>,
    column_names: &str,
    dictionary: bool,
    batch_size: PyBatchSize,
    batch_memory_mb: usize,
    sample_rows: usize,
    now: Option<Bound<'_, PyDateTime>>,
) -> PyResult<DecodeStream> {
    let (now_micros, _) = decode_clock(now.as_ref())?;
    let batch_size = batch_size.resolve()?;
    let memory_bytes = batch_memory_mb
        .checked_mul(1_048_576)
        .filter(|bytes| *bytes > 0)
        .ok_or_else(|| {
            PyValueError::new_err("batch_memory_mb must be a positive, representable size")
        })?;
    // A list of VINs is the one wrong argument worth naming outright: it is what
    // a reader of `decode_batch` would try first, and it is not a dataset. It is
    // checked before the projection is validated, so passing a list *and* a bad
    // column says which one to fix first.
    if source.is_instance_of::<PyList>() {
        return Err(PyTypeError::new_err(
            "decode_stream() takes a dataset, not a list of VINs — use decode_batch(vins) for that",
        ));
    }
    let specs = column_specs(columns)?;
    let names = column_names_from(column_names)?;
    if source.hasattr(intern!(py, "__arrow_c_stream__"))?
        || source.hasattr(intern!(py, "__arrow_c_array__"))?
    {
        let input = arrow_input(source)?;
        let opts = ArrowOpts {
            vin: vin_column,
            year: year_column,
            columns: specs,
            names,
            dictionary,
        };
        let decoder =
            ArrowDecoder::new_at(&input.schema(), &opts, now_micros).map_err(arrow_err)?;
        let feedback = batch_size
            .is_none()
            .then(|| {
                BatchFeedback::new_predictive(
                    BatchFormat::Columnar,
                    memory_bytes,
                    ultravin::predictor::worker_count(),
                )
            })
            .transpose()
            .map_err(|error| PyRuntimeError::new_err(error.to_string()))?;
        let (input, decoder) = if feedback.is_some() {
            let mut columns = vec![decoder.vin_index()];
            columns.extend(decoder.year_index());
            let schema = Arc::new(
                input
                    .schema()
                    .project(&columns)
                    .map_err(|error| arrow_err(error.into()))?,
            );
            let decoder = ArrowDecoder::new_at(&schema, &opts, now_micros).map_err(arrow_err)?;
            let input = ProjectedReader {
                input,
                columns,
                schema,
            };
            (
                DecodingInput::Auto(BatchRebatcher::new(Box::new(input))),
                decoder,
            )
        } else {
            (DecodingInput::Fixed(input), decoder)
        };
        let schema = decoder.out_schema().clone();
        return Ok(DecodeStream {
            reader: Mutex::new(Some(Box::new(DecodingReader {
                input,
                decoder,
                feedback: feedback.clone(),
                poisoned: false,
            }))),
            schema,
            src: None,
            row_group: batch_size.unwrap_or(65_536),
            feedback,
        });
    }
    let src: PathBuf = source.extract().map_err(|_| {
        PyTypeError::new_err(format!(
            "decode_stream() takes a parquet file or directory path (str | os.PathLike), \
             or an object implementing the Arrow C data interface \
             (__arrow_c_stream__ / __arrow_c_array__); got {}",
            type_name(source)
        ))
    })?;
    let opts = ParquetOpts {
        vin: vin_column,
        year: year_column,
        columns: specs,
        names,
        batch_size: batch_size.unwrap_or(8_192),
        sample_rows,
        compression: ParquetCompression::Snappy,
        dictionary,
    };
    let iter = py
        .detach(|| match batch_size {
            Some(_) => open_chunks_at(&src, opts, now_micros),
            None => open_chunks_auto_at(&src, opts, memory_bytes, now_micros),
        })
        .map_err(arrow_err)?;
    let schema = iter
        .out_schema
        .clone()
        .ok_or_else(|| PyValueError::new_err("source expanded to no parquet files"))?;
    let feedback = iter.feedback();
    Ok(DecodeStream {
        reader: Mutex::new(Some(Box::new(ParquetReader {
            inner: iter,
            schema: schema.clone(),
            poisoned: false,
        }))),
        schema,
        src: Some(src),
        row_group: batch_size.unwrap_or(65_536),
        feedback,
    })
}

/// Decode a file of VINs into `vins.parquet` and `vehicles.parquet` in `dst_dir`,
/// returning the rows written to each.
///
/// Every VIN that repeats a vehicle the decode has already seen shares its
/// `vehicle_id` instead of repeating its columns; joining the two files on
/// `vehicle_id` gives `decode_stream(source).to_parquet(...)`'s table.
#[pyfunction]
#[pyo3(signature = (source, dst_dir, *, vin_column = None, year_column = None, columns = None, column_names = "variable", compression = "snappy", sample_rows = 100, now = None))]
#[pyo3(
    text_signature = "(source, dst_dir, *, vin_column=None, year_column=None, columns=None, column_names='variable', compression='snappy', sample_rows=100, now=None)"
)]
// One parameter per documented keyword, as `decode_stream` has.
#[allow(clippy::too_many_arguments)]
fn decode_compact(
    py: Python<'_>,
    source: PathBuf,
    dst_dir: PathBuf,
    vin_column: Option<String>,
    year_column: Option<String>,
    columns: Option<Vec<Bound<'_, PyAny>>>,
    column_names: &str,
    compression: &str,
    sample_rows: usize,
    now: Option<Bound<'_, PyDateTime>>,
) -> PyResult<(usize, usize)> {
    let (now_micros, _) = decode_clock(now.as_ref())?;
    let opts = ParquetOpts {
        vin: vin_column,
        year: year_column,
        columns: column_specs(columns)?,
        names: column_names_from(column_names)?,
        sample_rows,
        compression: parquet_compression_from(compression)?,
        ..ParquetOpts::default()
    };
    let rows = py
        .detach(|| decode_compact_at(&source, &dst_dir, opts, now_micros))
        .map_err(arrow_err)?;
    Ok((rows.vins, rows.vehicles))
}

#[pymodule]
fn _ultravin(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyBatchTuner>()?;
    m.add_function(wrap_pyfunction!(decode, m)?)?;
    m.add_function(wrap_pyfunction!(decode_batch, m)?)?;
    m.add_function(wrap_pyfunction!(decode_json, m)?)?;
    m.add_function(wrap_pyfunction!(decode_batch_json, m)?)?;
    m.add_function(wrap_pyfunction!(_decode_batch_jsonl, m)?)?;
    m.add_function(wrap_pyfunction!(provenance, m)?)?;
    m.add_function(wrap_pyfunction!(predict_batch_size, m)?)?;
    m.add_function(wrap_pyfunction!(multi_valued, m)?)?;
    m.add_function(wrap_pyfunction!(elements, m)?)?;
    m.add_function(wrap_pyfunction!(generate, m)?)?;
    m.add_function(wrap_pyfunction!(sweep, m)?)?;
    m.add_function(wrap_pyfunction!(cover_vins, m)?)?;
    m.add_function(wrap_pyfunction!(pairwise, m)?)?;
    m.add_function(wrap_pyfunction!(seeded, m)?)?;
    m.add_function(wrap_pyfunction!(decode_stream, m)?)?;
    m.add_function(wrap_pyfunction!(decode_compact, m)?)?;
    m.add_function(wrap_pyfunction!(_cli, m)?)?;
    m.add_class::<DecodeStream>()?;
    m.add("__version__", env!("CARGO_PKG_VERSION"))?;
    Ok(())
}

/// The `ultravin` command: run the command line `args` (the program name
/// first) on the process's own stdin, stdout and stderr, and return its exit
/// code. Nothing passes through `sys.stdout`, and the GIL is released throughout.
#[pyfunction]
fn _cli(py: Python<'_>, args: Vec<OsString>) -> i32 {
    py.detach(|| ultravin::cli::main(args))
}
