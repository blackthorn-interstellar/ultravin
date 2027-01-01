//! Full JSON output from a decoded result. Constant element metadata is
//! escaped once per database; each result writes its variable fields into one
//! buffer.

use std::ops::Range;
use std::sync::{Arc, Mutex};

use crate::{public_decode, tables::ArchivedElement, Db, DecodeResult, NativeBatch};

pub(crate) struct ElementJson {
    before_value: Vec<u8>,
    before_attribute: Vec<u8>,
    before_source: Vec<u8>,
    /// Pre-escaped `"<variable>":` prefix for flat JSON output.
    flat_key: Vec<u8>,
    /// Pre-escaped `"<variable>":"Not Applicable"` for flat JSON default attributes.
    flat_not_applicable: Vec<u8>,
    default: std::sync::OnceLock<(Option<i64>, Vec<u8>)>,
}

fn value(out: &mut Vec<u8>, value: impl serde::Serialize) {
    serde_json::to_writer(out, &value).expect("decode fields are infallibly serializable");
}

const DECIMAL_PAIRS: &[u8; 200] = b"\
0001020304050607080910111213141516171819\
2021222324252627282930313233343536373839\
4041424344454647484950515253545556575859\
6061626364656667686970717273747576777879\
8081828384858687888990919293949596979899";

/// Copy `1..=20` non-overlapping bytes using at most two unaligned loads/stores.
///
/// # Safety
/// `src` must be readable for `len` bytes, `dst` must be writable for `len` bytes,
/// `1 <= len <= 20`, and the regions must not overlap.
#[inline(always)]
unsafe fn copy_le20_nonoverlapping(src: *const u8, dst: *mut u8, len: usize) {
    debug_assert!((1..=20).contains(&len));
    if len >= 16 {
        dst.cast::<u128>()
            .write_unaligned(src.cast::<u128>().read_unaligned());
        dst.add(len - 4)
            .cast::<u32>()
            .write_unaligned(src.add(len - 4).cast::<u32>().read_unaligned());
    } else if len >= 8 {
        dst.cast::<u64>()
            .write_unaligned(src.cast::<u64>().read_unaligned());
        dst.add(len - 8)
            .cast::<u64>()
            .write_unaligned(src.add(len - 8).cast::<u64>().read_unaligned());
    } else if len >= 4 {
        dst.cast::<u32>()
            .write_unaligned(src.cast::<u32>().read_unaligned());
        dst.add(len - 4)
            .cast::<u32>()
            .write_unaligned(src.add(len - 4).cast::<u32>().read_unaligned());
    } else if len >= 2 {
        dst.cast::<u16>()
            .write_unaligned(src.cast::<u16>().read_unaligned());
        *dst.add(len - 1) = *src.add(len - 1);
    } else {
        *dst = *src;
    }
}

/// Format `n >= 10` as ASCII decimal into the tail of `buf`, returning the
/// starting index (`0..=18`).
#[inline]
fn format_u64_multi(mut n: u64, buf: &mut [std::mem::MaybeUninit<u8>; 20]) -> usize {
    let mut i = 20usize;
    while n >= 100 {
        let d = ((n % 100) as usize) * 2;
        i -= 2;
        // SAFETY: `d + 1 < 200`; `n` starts as a `u64` (<= 20 decimal digits), so
        // this runs at most 9 times and `i` stays in `2..=18`.
        unsafe {
            std::ptr::copy_nonoverlapping(
                DECIMAL_PAIRS.as_ptr().add(d),
                buf.as_mut_ptr().add(i).cast(),
                2,
            );
        }
        n /= 100;
    }
    if n >= 10 {
        let d = (n as usize) * 2;
        i -= 2;
        // SAFETY: `d + 1 < 200` and `i >= 2`, so `i` stays in `0..=18`.
        unsafe {
            std::ptr::copy_nonoverlapping(
                DECIMAL_PAIRS.as_ptr().add(d),
                buf.as_mut_ptr().add(i).cast(),
                2,
            );
        }
    } else {
        i -= 1;
        // SAFETY: `i >= 2`, so `i - 1 >= 1`.
        unsafe {
            buf.get_unchecked_mut(i).write(b'0' + n as u8);
        }
    }
    i
}

#[inline]
fn write_u64_multi(out: &mut Vec<u8>, n: u64) {
    let mut buf = [std::mem::MaybeUninit::uninit(); 20];
    let i = format_u64_multi(n, &mut buf);
    // SAFETY: `format_u64_multi` initialized `buf[i..20]` with valid ASCII digits.
    let digits = unsafe { std::slice::from_raw_parts(buf.as_ptr().add(i).cast::<u8>(), 20 - i) };
    out.extend_from_slice(digits);
}

#[inline]
fn write_u64(out: &mut Vec<u8>, n: u64) {
    if n < 10 {
        out.push(b'0' + n as u8);
    } else {
        write_u64_multi(out, n);
    }
}

#[inline]
fn write_i64(out: &mut Vec<u8>, n: i64) {
    if n < 0 {
        out.push(b'-');
    }
    write_u64(out, n.unsigned_abs());
}

#[inline]
fn write_i32(out: &mut Vec<u8>, n: i32) {
    write_i64(out, i64::from(n));
}

#[inline]
fn write_opt_i32(out: &mut Vec<u8>, v: Option<i32>) {
    match v {
        Some(n) => write_i32(out, n),
        None => out.extend_from_slice(b"null"),
    }
}

#[inline]
fn write_bool(out: &mut Vec<u8>, v: bool) {
    out.extend_from_slice(if v { b"true" } else { b"false" });
}

#[inline]
fn write_i32_slice(out: &mut Vec<u8>, values: &[i32]) {
    out.push(b'[');
    for (i, &n) in values.iter().enumerate() {
        if i != 0 {
            out.push(b',');
        }
        write_i32(out, n);
    }
    out.push(b']');
}

/// JSON only escapes ASCII control characters, quote and backslash. Inspect
/// eight bytes at a time, then copy ordinary UTF-8 strings directly. The general
/// serializer remains responsible for escaping whenever one of those bytes occurs.
#[inline]
fn string(out: &mut Vec<u8>, text: &str) {
    let bytes = text.as_bytes();
    if crate::simd::needs_json_escape(bytes) {
        value(out, text);
    } else {
        let len = bytes.len();
        out.reserve(len + 2);
        let old = out.len();
        // SAFETY: `reserve(len + 2)` guarantees room for `"`, `bytes`, and `"`.
        unsafe {
            let dst = out.as_mut_ptr().add(old);
            *dst = b'"';
            crate::simd::copy_short_nonoverlapping(bytes.as_ptr(), dst.add(1), len);
            *dst.add(len + 1) = b'"';
            out.set_len(old + len + 2);
        }
    }
}

impl ElementJson {
    pub(crate) fn new(db: &Db, e: &ArchivedElement) -> Self {
        let mut before_value = b"{\"group_name\":".to_vec();
        string(&mut before_value, db.s(e.groupname.to_native()));
        before_value.extend_from_slice(b",\"variable\":");
        string(&mut before_value, db.s(e.name.to_native()));
        before_value.extend_from_slice(b",\"value\":");

        let mut before_attribute = b",\"element_id\":".to_vec();
        value(&mut before_attribute, e.id.to_native());
        before_attribute.extend_from_slice(b",\"attribute_id\":");

        let mut before_source = b",\"code\":".to_vec();
        string(&mut before_source, db.s(e.code.to_native()));
        before_source.extend_from_slice(b",\"data_type\":");
        string(&mut before_source, db.s(e.datatype.to_native()));
        before_source.extend_from_slice(b",\"decode\":");
        string(&mut before_source, public_decode(db, e).unwrap());
        before_source.extend_from_slice(b",\"source\":");
        let mut flat_key = Vec::new();
        string(&mut flat_key, db.s(e.name.to_native()));
        flat_key.push(b':');
        let mut flat_not_applicable = Vec::with_capacity(flat_key.len() + 16);
        flat_not_applicable.extend_from_slice(&flat_key);
        flat_not_applicable.extend_from_slice(b"\"Not Applicable\"");

        Self {
            default: std::sync::OnceLock::new(),
            before_value,
            before_attribute,
            before_source,
            flat_key,
            flat_not_applicable,
        }
    }
    /// Keep one complete "Not Applicable" default per element. Its timestamp
    /// is archive data, but can differ between vehicle types. A mismatch takes
    /// the ordinary encoder, so cache fill order never affects output.
    fn default(&self, created_on: Option<i64>) -> Option<&[u8]> {
        let (timestamp, bytes) = self.default.get_or_init(|| {
            let mut out = self.before_value.clone();
            out.extend_from_slice(b"\"Not Applicable\"");
            out.extend_from_slice(&self.before_attribute);
            out.extend_from_slice(b"\"0\"");
            out.extend_from_slice(&self.before_source);
            out.extend_from_slice(b"\"Default\"");
            out.extend_from_slice(NULL_PROVENANCE);
            value(&mut out, created_on);
            out.extend_from_slice(NULL_WMI);
            (created_on, out)
        });
        (*timestamp == created_on).then_some(bytes)
    }
}

const NULL_PROVENANCE: &[u8] =
    b",\"pattern_id\":null,\"vin_schema_id\":null,\"keys\":\"\",\"created_on\":";
const NULL_WMI: &[u8] = b",\"wmi_id\":null,\"to_be_qced\":false}";

/// Write the shared header prefix from raw fields, ending right before
/// `,"elements":[` or `,"attributes":{`.
#[allow(clippy::too_many_arguments)]
fn write_header_fields(
    vin: &str,
    wmi: &str,
    descriptor: &str,
    model_year: Option<i32>,
    error_codes: &[i32],
    check_digit_valid: bool,
    corrected_vin: &str,
    out: &mut Vec<u8>,
) {
    out.extend_from_slice(VIN_KEY);
    string(out, vin);
    out.extend_from_slice(b",\"wmi\":");
    string(out, wmi);
    out.extend_from_slice(b",\"descriptor\":");
    string(out, descriptor);
    out.extend_from_slice(b",\"model_year\":");
    write_opt_i32(out, model_year);
    out.extend_from_slice(b",\"error_codes\":");
    write_i32_slice(out, error_codes);
    out.extend_from_slice(b",\"check_digit_valid\":");
    write_bool(out, check_digit_valid);
    out.extend_from_slice(b",\"corrected_vin\":");
    string(out, corrected_vin);
}

/// Write the shared header prefix of a full or flat result object, ending right
/// before `,"elements":[` or `,"attributes":{`.
fn write_header(result: &DecodeResult<'_>, out: &mut Vec<u8>) {
    write_header_fields(
        &result.vin,
        &result.wmi,
        &result.descriptor,
        result.model_year,
        &result.error_codes,
        result.check_digit_valid,
        &result.corrected_vin,
        out,
    );
}

/// Append `result` to `out` as the JSON object `serde_json` writes for it.
/// `db` is the database that decoded it.
pub(crate) fn encode_into(db: &Db, result: &DecodeResult<'_>, out: &mut Vec<u8>) {
    out.reserve(result.elements.len() * 320 + 256);
    let mut cursor = JsonCursor::new(out);
    encode_into_sink(db, result, &mut cursor);
}

fn encode_into_sink<S: JsonSink>(db: &Db, result: &DecodeResult<'_>, cursor: &mut S) {
    let templates = db.json_elements();
    cursor.write_header_cursor(
        &result.vin,
        &result.wmi,
        &result.descriptor,
        result.model_year,
        &result.error_codes,
        result.check_digit_valid,
        &result.corrected_vin,
    );
    cursor.push_bytes(b",\"elements\":[");
    for (n, it) in result.elements.iter().enumerate() {
        if n != 0 {
            cursor.push_byte(b',');
        }
        let template = templates[it.element_id as usize]
            .as_ref()
            .expect("projected element has JSON template");
        let null_provenance = it.pattern_id.is_none()
            && it.vin_schema_id.is_none()
            && it.wmi_id.is_none()
            && it.keys.is_empty()
            && !it.to_be_qced;
        if null_provenance
            && crate::simd::eq_bytes_7(&it.source, b"Default")
            && crate::simd::eq_bytes_14(&it.value, b"Not Applicable")
            && it.attribute_id == "0"
        {
            if let Some(default) = template.default(it.created_on) {
                cursor.push_bytes(default);
                continue;
            }
        }
        cursor.push_bytes(&template.before_value);
        cursor.push_string(&it.value);
        cursor.push_bytes(&template.before_attribute);
        cursor.push_string(&it.attribute_id);
        cursor.push_bytes(&template.before_source);
        cursor.push_string(&it.source);
        if null_provenance {
            cursor.push_bytes(NULL_PROVENANCE);
            cursor.push_opt_i64(it.created_on);
            cursor.push_bytes(NULL_WMI);
            continue;
        }
        cursor.push_bytes(b",\"pattern_id\":");
        cursor.push_opt_i32(it.pattern_id);
        cursor.push_bytes(b",\"vin_schema_id\":");
        cursor.push_opt_i32(it.vin_schema_id);
        cursor.push_bytes(b",\"keys\":");
        cursor.push_string(&it.keys);
        cursor.push_bytes(b",\"created_on\":");
        cursor.push_opt_i64(it.created_on);
        cursor.push_bytes(b",\"wmi_id\":");
        cursor.push_opt_i32(it.wmi_id);
        cursor.push_bytes(b",\"to_be_qced\":");
        cursor.push_bool(it.to_be_qced);
        cursor.push_byte(b'}');
    }
    cursor.push_bytes(b"]}");
}

#[cold]
#[inline(never)]
fn encode_flat_fallback(db: &Db, result: &DecodeResult<'_>, out: &mut Vec<u8>) {
    serde_json::to_writer(out, &db.flatten(result)).expect("FlatResult is infallibly serializable");
}

/// Append `result` to `out` in the [`FlatResult`](crate::FlatResult) JSON shape
/// without allocating intermediate `FlatResult` strings or running `serde_json`.
pub(crate) fn encode_flat_into(db: &Db, result: &DecodeResult<'_>, out: &mut Vec<u8>) {
    if !db.unique_public_variables() {
        encode_flat_fallback(db, result, out);
        return;
    }
    let templates = db.json_elements();
    let elements = &result.elements[..];
    out.reserve(elements.len() * 48 + 256);
    write_header(result, out);
    out.extend_from_slice(b",\"attributes\":{");
    let mut i = 0;
    let mut first_attr = true;
    while i < elements.len() {
        let e = &elements[i];
        let id = e.element_id;
        if !first_attr {
            out.push(b',');
        }
        first_attr = false;
        let template = templates[id as usize]
            .as_ref()
            .expect("projected element has JSON template");
        if crate::tables::is_exempt(id) {
            out.extend_from_slice(&template.flat_key);
            out.push(b'[');
            string(out, &e.value);
            i += 1;
            while i < elements.len() && elements[i].element_id == id {
                out.push(b',');
                string(out, &elements[i].value);
                i += 1;
            }
            out.push(b']');
        } else {
            if crate::simd::eq_bytes_14(&e.value, b"Not Applicable") {
                out.extend_from_slice(&template.flat_not_applicable);
            } else {
                out.extend_from_slice(&template.flat_key);
                string(out, &e.value);
            }
            i += 1;
            while i < elements.len() && elements[i].element_id == id {
                i += 1;
            }
        }
    }
    out.extend_from_slice(b"}}");
}

/// Pre-render a single flat JSON attribute fragment (`"<var>":<value>` or
/// `"<var>":[<value>]` for exempt elements) for cached default records.
pub(crate) fn precompute_flat_fragment(variable: &str, element_id: i32, val: &str) -> Box<[u8]> {
    let mut out = Vec::with_capacity(variable.len() + val.len() + 8);
    string(&mut out, variable);
    out.push(b':');
    if crate::tables::is_exempt(element_id) {
        out.push(b'[');
        string(&mut out, val);
        out.push(b']');
    } else {
        string(&mut out, val);
    }
    out.into_boxed_slice()
}

/// Pre-render one complete full-JSON element object for a cached default record.
pub(crate) fn precompute_full_element(el: &crate::DecodedElement<'_>) -> Box<[u8]> {
    serde_json::to_vec(el)
        .expect("DecodedElement is infallibly serializable")
        .into_boxed_slice()
}

/// Zero-cost byte sink shared by [`JsonCursor`] (growable `Vec<u8>`),
/// [`CountSink`] (exact byte sizing), and [`FixedCursor`] (direct writes into
/// precomputed exact offsets).
trait JsonSink {
    fn push_byte(&mut self, b: u8);
    fn push_bytes(&mut self, bytes: &[u8]);
    fn push_string(&mut self, text: &str);
    fn push_u64_multi(&mut self, n: u64);

    #[inline]
    fn push_u64(&mut self, n: u64) {
        if n < 10 {
            self.push_byte(b'0' + n as u8);
        } else if n < 100 {
            let d = (n as usize) * 2;
            self.push_bytes(&DECIMAL_PAIRS[d..d + 2]);
        } else if n < 1000 {
            let hi = (n / 100) as u8;
            let lo = ((n % 100) as usize) * 2;
            self.push_bytes(&[b'0' + hi, DECIMAL_PAIRS[lo], DECIMAL_PAIRS[lo + 1]]);
        } else if n < 10_000 {
            let hi = ((n / 100) as usize) * 2;
            let lo = ((n % 100) as usize) * 2;
            self.push_bytes(&[
                DECIMAL_PAIRS[hi],
                DECIMAL_PAIRS[hi + 1],
                DECIMAL_PAIRS[lo],
                DECIMAL_PAIRS[lo + 1],
            ]);
        } else {
            self.push_u64_multi(n);
        }
    }

    #[inline]
    fn push_i64(&mut self, n: i64) {
        if n < 0 {
            self.push_byte(b'-');
        }
        self.push_u64(n.unsigned_abs());
    }

    #[inline]
    fn push_i32(&mut self, n: i32) {
        self.push_i64(i64::from(n));
    }

    #[inline]
    fn push_opt_i32(&mut self, v: Option<i32>) {
        match v {
            Some(n) => self.push_i32(n),
            None => self.push_bytes(b"null"),
        }
    }

    #[inline]
    fn push_opt_i64(&mut self, v: Option<i64>) {
        match v {
            Some(n) => self.push_i64(n),
            None => self.push_bytes(b"null"),
        }
    }

    #[inline]
    fn push_bool(&mut self, v: bool) {
        self.push_bytes(if v { b"true" } else { b"false" });
    }

    #[inline]
    fn push_i32_slice(&mut self, values: &[i32]) {
        self.push_byte(b'[');
        for (i, &n) in values.iter().enumerate() {
            if i != 0 {
                self.push_byte(b',');
            }
            self.push_i32(n);
        }
        self.push_byte(b']');
    }

    #[allow(clippy::too_many_arguments)]
    #[inline]
    fn write_header_cursor(
        &mut self,
        vin: &str,
        wmi: &str,
        descriptor: &str,
        model_year: Option<i32>,
        error_codes: &[i32],
        check_digit_valid: bool,
        corrected_vin: &str,
    ) {
        self.push_bytes(VIN_KEY);
        self.push_string(vin);
        self.push_bytes(b",\"wmi\":");
        self.push_string(wmi);
        self.push_bytes(b",\"descriptor\":");
        self.push_string(descriptor);
        self.push_bytes(b",\"model_year\":");
        self.push_opt_i32(model_year);
        self.push_bytes(b",\"error_codes\":");
        self.push_i32_slice(error_codes);
        self.push_bytes(b",\"check_digit_valid\":");
        self.push_bool(check_digit_valid);
        self.push_bytes(b",\"corrected_vin\":");
        self.push_string(corrected_vin);
    }
}

/// Counting `std::io::Write` used by [`CountSink`] so escaped strings match
/// `serde_json::to_writer` byte-for-byte.
struct CountWriter(usize);

impl std::io::Write for CountWriter {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0 += buf.len();
        Ok(buf.len())
    }

    #[inline]
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Byte-counting [`JsonSink`] for Pass 1 of the two-pass full JSON encoder.
struct CountSink {
    len: usize,
}

impl CountSink {
    #[cold]
    #[inline(never)]
    fn push_escaped_string(&mut self, text: &str) {
        let mut w = CountWriter(self.len);
        serde_json::to_writer(&mut w, text).expect("decode fields are infallibly serializable");
        self.len = w.0;
    }
}

impl JsonSink for CountSink {
    #[inline]
    fn push_byte(&mut self, _b: u8) {
        self.len += 1;
    }

    #[inline]
    fn push_bytes(&mut self, bytes: &[u8]) {
        self.len += bytes.len();
    }

    #[inline]
    fn push_string(&mut self, text: &str) {
        let bytes = text.as_bytes();
        if crate::simd::needs_json_escape(bytes) {
            self.push_escaped_string(text);
        } else {
            self.len += bytes.len() + 2;
        }
    }

    #[inline]
    fn push_u64_multi(&mut self, n: u64) {
        // Exact decimal width for `n >= 10`.
        self.len += (n.ilog10() as usize) + 1;
    }
}

/// Direct-write `std::io::Write` used by [`FixedCursor`] for escaped strings.
struct SliceWriter {
    cur: *mut u8,
    #[cfg(debug_assertions)]
    end: *mut u8,
}

impl std::io::Write for SliceWriter {
    #[inline]
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let len = buf.len();
        #[cfg(debug_assertions)]
        assert!(
            self.end as usize - self.cur as usize >= len,
            "FixedCursor overflow"
        );
        // SAFETY: Pass 1 computed exact output size, so `buf` fits in the row's span.
        unsafe {
            std::ptr::copy_nonoverlapping(buf.as_ptr(), self.cur, len);
            self.cur = self.cur.add(len);
        }
        Ok(len)
    }

    #[inline]
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Unchecked direct-write cursor over an exact-sized disjoint span owned solely
/// by one row during Pass 2 of the two-pass full JSON encoder.
struct FixedCursor {
    start: *mut u8,
    cur: *mut u8,
    #[cfg(debug_assertions)]
    end: *mut u8,
}

impl FixedCursor {
    /// # Safety
    /// `start` must be uniquely writable for `_cap` bytes for the cursor's lifetime.
    #[inline]
    unsafe fn new(start: *mut u8, _cap: usize) -> Self {
        Self {
            start,
            cur: start,
            #[cfg(debug_assertions)]
            end: start.add(_cap),
        }
    }

    #[inline]
    fn written(&self) -> usize {
        // SAFETY: `self.cur` advances monotonically from `self.start`.
        unsafe { self.cur.offset_from(self.start) as usize }
    }

    #[cold]
    #[inline(never)]
    fn push_escaped_string(&mut self, text: &str) {
        let mut w = SliceWriter {
            cur: self.cur,
            #[cfg(debug_assertions)]
            end: self.end,
        };
        serde_json::to_writer(&mut w, text).expect("decode fields are infallibly serializable");
        self.cur = w.cur;
    }
}

impl JsonSink for FixedCursor {
    #[inline]
    fn push_byte(&mut self, b: u8) {
        #[cfg(debug_assertions)]
        assert!(self.cur < self.end, "FixedCursor overflow");
        // SAFETY: Pass 1 reserved the exact row byte length.
        unsafe {
            *self.cur = b;
            self.cur = self.cur.add(1);
        }
    }

    #[inline]
    fn push_bytes(&mut self, bytes: &[u8]) {
        let len = bytes.len();
        #[cfg(debug_assertions)]
        assert!(
            self.end as usize - self.cur as usize >= len,
            "FixedCursor overflow"
        );
        // SAFETY: Pass 1 reserved the exact row byte length; `bytes` does not alias `self.cur`.
        unsafe {
            copy_json_bytes(bytes.as_ptr(), self.cur, len);
            self.cur = self.cur.add(len);
        }
    }

    #[inline]
    fn push_string(&mut self, text: &str) {
        let bytes = text.as_bytes();
        if crate::simd::needs_json_escape(bytes) {
            self.push_escaped_string(text);
        } else {
            let len = bytes.len();
            #[cfg(debug_assertions)]
            assert!(
                self.end as usize - self.cur as usize >= len + 2,
                "FixedCursor overflow"
            );
            // SAFETY: Pass 1 reserved the exact row byte length.
            unsafe {
                *self.cur = b'"';
                crate::simd::copy_short_nonoverlapping(bytes.as_ptr(), self.cur.add(1), len);
                *self.cur.add(len + 1) = b'"';
                self.cur = self.cur.add(len + 2);
            }
        }
    }

    #[inline]
    fn push_u64_multi(&mut self, n: u64) {
        let mut buf = [std::mem::MaybeUninit::uninit(); 20];
        let i = format_u64_multi(n, &mut buf);
        let len = 20 - i;
        #[cfg(debug_assertions)]
        assert!(
            self.end as usize - self.cur as usize >= len,
            "FixedCursor overflow"
        );
        // SAFETY: Pass 1 reserved exact byte length; `format_u64_multi` initialized `buf[i..20]`.
        unsafe {
            copy_le20_nonoverlapping(buf.as_ptr().add(i).cast::<u8>(), self.cur, len);
            self.cur = self.cur.add(len);
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn write_header_cursor(
        &mut self,
        vin: &str,
        wmi: &str,
        descriptor: &str,
        model_year: Option<i32>,
        error_codes: &[i32],
        check_digit_valid: bool,
        corrected_vin: &str,
    ) {
        const TAIL_TRUE: &[u8] =
            b",\"error_codes\":[0],\"check_digit_valid\":true,\"corrected_vin\":\"\"";
        const TAIL_FALSE: &[u8] =
            b",\"error_codes\":[0],\"check_digit_valid\":false,\"corrected_vin\":\"\"";
        let vb = vin.as_bytes();
        let wb = wmi.as_bytes();
        let db = descriptor.as_bytes();
        if vb.len() == 17
            && wb.len() == 3
            && db.len() == 5
            && ((wb[0] ^ vb[0]) | (wb[1] ^ vb[1]) | (wb[2] ^ vb[2])) == 0
            && (u32::from_ne_bytes([db[0], db[1], db[2], db[3]])
                == u32::from_ne_bytes([vb[3], vb[4], vb[5], vb[6]]))
            && db[4] == vb[7]
            && !crate::simd::needs_json_escape(vb)
        {
            if let Some(yr) = model_year {
                if (1000..=9999).contains(&yr) && error_codes == [0] && corrected_vin.is_empty() {
                    let yr = yr as usize;
                    let hi = (yr / 100) * 2;
                    let lo = (yr % 100) * 2;
                    let tail = if check_digit_valid {
                        TAIL_TRUE
                    } else {
                        TAIL_FALSE
                    };
                    #[cfg(debug_assertions)]
                    assert!(
                        self.end as usize - self.cur as usize >= 77 + tail.len(),
                        "FixedCursor overflow"
                    );
                    // SAFETY: Pass 1 reserved exact byte length; `vb` is 17 B clean.
                    unsafe {
                        let p = self.cur;
                        std::ptr::copy_nonoverlapping(b"{\"vin\":\"".as_ptr(), p, 8);
                        std::ptr::copy_nonoverlapping(vb.as_ptr(), p.add(8), 16);
                        *p.add(24) = vb[16];
                        std::ptr::copy_nonoverlapping(b"\",\"wmi\":\"".as_ptr(), p.add(25), 9);
                        std::ptr::copy_nonoverlapping(vb.as_ptr(), p.add(34), 3);
                        std::ptr::copy_nonoverlapping(
                            b"\",\"descriptor\":\"".as_ptr(),
                            p.add(37),
                            16,
                        );
                        std::ptr::copy_nonoverlapping(vb.as_ptr().add(3), p.add(53), 5);
                        std::ptr::copy_nonoverlapping(
                            b"\",\"model_year\":".as_ptr(),
                            p.add(58),
                            15,
                        );
                        *p.add(73) = DECIMAL_PAIRS[hi];
                        *p.add(74) = DECIMAL_PAIRS[hi + 1];
                        *p.add(75) = DECIMAL_PAIRS[lo];
                        *p.add(76) = DECIMAL_PAIRS[lo + 1];
                        std::ptr::copy_nonoverlapping(tail.as_ptr(), p.add(77), tail.len());
                        self.cur = p.add(77 + tail.len());
                    }
                    return;
                }
            }
            #[cfg(debug_assertions)]
            assert!(
                self.end as usize - self.cur as usize >= 73,
                "FixedCursor overflow"
            );
            // SAFETY: Pass 1 reserved exact byte length; `vb` has length 17 and needs no escaping.
            unsafe {
                let p = self.cur;
                std::ptr::copy_nonoverlapping(b"{\"vin\":\"".as_ptr(), p, 8);
                std::ptr::copy_nonoverlapping(vb.as_ptr(), p.add(8), 16);
                *p.add(24) = vb[16];
                std::ptr::copy_nonoverlapping(b"\",\"wmi\":\"".as_ptr(), p.add(25), 9);
                std::ptr::copy_nonoverlapping(vb.as_ptr(), p.add(34), 3);
                std::ptr::copy_nonoverlapping(b"\",\"descriptor\":\"".as_ptr(), p.add(37), 16);
                std::ptr::copy_nonoverlapping(vb.as_ptr().add(3), p.add(53), 5);
                std::ptr::copy_nonoverlapping(b"\",\"model_year\":".as_ptr(), p.add(58), 15);
                self.cur = p.add(73);
            }
            self.push_opt_i32(model_year);
            match *error_codes {
                [0] => self.push_bytes(b",\"error_codes\":[0]"),
                [code] => {
                    self.push_bytes(b",\"error_codes\":[");
                    self.push_i32(code);
                    self.push_byte(b']');
                }
                _ => {
                    self.push_bytes(b",\"error_codes\":");
                    self.push_i32_slice(error_codes);
                }
            }
            if corrected_vin.is_empty() {
                if check_digit_valid {
                    self.push_bytes(b",\"check_digit_valid\":true,\"corrected_vin\":\"\"");
                } else {
                    self.push_bytes(b",\"check_digit_valid\":false,\"corrected_vin\":\"\"");
                }
            } else {
                if check_digit_valid {
                    self.push_bytes(b",\"check_digit_valid\":true,\"corrected_vin\":");
                } else {
                    self.push_bytes(b",\"check_digit_valid\":false,\"corrected_vin\":");
                }
                self.push_string(corrected_vin);
            }
            return;
        }
        write_header_cursor_slow(
            self,
            vin,
            wmi,
            descriptor,
            model_year,
            error_codes,
            check_digit_valid,
            corrected_vin,
        );
    }
}

/// Fast append cursor over a `Vec<u8>` that keeps `cur`/`end` in registers so
/// consecutive JSON writes avoid reloading `len`/`cap` or calling libc `memmove`.
struct JsonCursor<'a> {
    out: &'a mut Vec<u8>,
    cur: *mut u8,
    end: *mut u8,
}

impl<'a> JsonCursor<'a> {
    #[inline]
    fn new(out: &'a mut Vec<u8>) -> Self {
        let len = out.len();
        let cap = out.capacity();
        // SAFETY: `ptr.add(len)` and `ptr.add(cap)` stay within `out`'s allocation.
        let (cur, end) = unsafe {
            let ptr = out.as_mut_ptr();
            (ptr.add(len), ptr.add(cap))
        };
        Self { out, cur, end }
    }

    #[cold]
    #[inline(never)]
    fn grow(&mut self, additional: usize) {
        self.flush();
        self.out.reserve(additional);
        let len = self.out.len();
        let cap = self.out.capacity();
        unsafe {
            let ptr = self.out.as_mut_ptr();
            self.cur = ptr.add(len);
            self.end = ptr.add(cap);
        }
    }

    #[inline]
    fn ensure(&mut self, need: usize) {
        // SAFETY: `self.end >= self.cur` is an invariant.
        if (self.end as usize - self.cur as usize) < need {
            self.grow(need);
        }
    }

    #[inline(always)]
    unsafe fn push_byte_unchecked(&mut self, b: u8) {
        *self.cur = b;
        self.cur = self.cur.add(1);
    }

    #[inline(always)]
    unsafe fn push_bytes_unchecked(&mut self, bytes: &[u8]) {
        let len = bytes.len();
        copy_json_bytes(bytes.as_ptr(), self.cur, len);
        self.cur = self.cur.add(len);
    }

    #[inline(always)]
    unsafe fn push_string_unchecked(&mut self, text: &str) {
        let bytes = text.as_bytes();
        if crate::simd::needs_json_escape(bytes) {
            self.push_escaped_string(text);
        } else {
            let len = bytes.len();
            *self.cur = b'"';
            crate::simd::copy_short_nonoverlapping(bytes.as_ptr(), self.cur.add(1), len);
            *self.cur.add(len + 1) = b'"';
            self.cur = self.cur.add(len + 2);
        }
    }

    #[cold]
    #[inline(never)]
    fn push_escaped_string(&mut self, text: &str) {
        self.flush();
        value(self.out, text);
        let len = self.out.len();
        let cap = self.out.capacity();
        unsafe {
            let ptr = self.out.as_mut_ptr();
            self.cur = ptr.add(len);
            self.end = ptr.add(cap);
        }
    }

    #[inline]
    fn flush(&mut self) {
        // SAFETY: every byte in `[out.as_ptr()..self.cur)` is initialized.
        unsafe {
            let new_len = self.cur.offset_from(self.out.as_ptr()) as usize;
            self.out.set_len(new_len);
        }
    }
}

impl JsonSink for JsonCursor<'_> {
    #[inline]
    fn push_byte(&mut self, b: u8) {
        self.ensure(1);
        // SAFETY: `ensure(1)` guarantees at least 1 writable byte at `self.cur`.
        unsafe {
            *self.cur = b;
            self.cur = self.cur.add(1);
        }
    }

    #[inline]
    fn push_bytes(&mut self, bytes: &[u8]) {
        let len = bytes.len();
        self.ensure(len);
        // SAFETY: `ensure(len)` guarantees `len` writable bytes; `bytes` does not alias `self.out`.
        unsafe {
            copy_json_bytes(bytes.as_ptr(), self.cur, len);
            self.cur = self.cur.add(len);
        }
    }

    #[inline]
    fn push_string(&mut self, text: &str) {
        let bytes = text.as_bytes();
        if crate::simd::needs_json_escape(bytes) {
            self.push_escaped_string(text);
        } else {
            let len = bytes.len();
            self.ensure(len + 2);
            // SAFETY: `ensure(len + 2)` guarantees room for `"`, `bytes`, and `"`.
            unsafe {
                *self.cur = b'"';
                crate::simd::copy_short_nonoverlapping(bytes.as_ptr(), self.cur.add(1), len);
                *self.cur.add(len + 1) = b'"';
                self.cur = self.cur.add(len + 2);
            }
        }
    }

    #[inline]
    fn push_u64_multi(&mut self, n: u64) {
        self.ensure(20);
        let mut buf = [std::mem::MaybeUninit::uninit(); 20];
        let i = format_u64_multi(n, &mut buf);
        let len = 20 - i;
        // SAFETY: `ensure(20)` guarantees >= 20 >= `len` writable bytes at `self.cur`,
        // `format_u64_multi` initialized `buf[i..20]`, and `buf` does not alias `self.out`.
        unsafe {
            copy_le20_nonoverlapping(buf.as_ptr().add(i).cast::<u8>(), self.cur, len);
            self.cur = self.cur.add(len);
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn write_header_cursor(
        &mut self,
        vin: &str,
        wmi: &str,
        descriptor: &str,
        model_year: Option<i32>,
        error_codes: &[i32],
        check_digit_valid: bool,
        corrected_vin: &str,
    ) {
        const TAIL_TRUE: &[u8] =
            b",\"error_codes\":[0],\"check_digit_valid\":true,\"corrected_vin\":\"\"";
        const TAIL_FALSE: &[u8] =
            b",\"error_codes\":[0],\"check_digit_valid\":false,\"corrected_vin\":\"\"";
        let vb = vin.as_bytes();
        let wb = wmi.as_bytes();
        let db = descriptor.as_bytes();
        if vb.len() == 17
            && wb.len() == 3
            && db.len() == 5
            && ((wb[0] ^ vb[0]) | (wb[1] ^ vb[1]) | (wb[2] ^ vb[2])) == 0
            && (u32::from_ne_bytes([db[0], db[1], db[2], db[3]])
                == u32::from_ne_bytes([vb[3], vb[4], vb[5], vb[6]]))
            && db[4] == vb[7]
            && !crate::simd::needs_json_escape(vb)
        {
            self.ensure(144);
            if let Some(yr) = model_year {
                if (1000..=9999).contains(&yr) && error_codes == [0] && corrected_vin.is_empty() {
                    let yr = yr as usize;
                    let hi = (yr / 100) * 2;
                    let lo = (yr % 100) * 2;
                    let tail = if check_digit_valid {
                        TAIL_TRUE
                    } else {
                        TAIL_FALSE
                    };
                    debug_assert!(77 + tail.len() <= 144);
                    // SAFETY: `ensure(144)` guarantees room for the full clean header (<= 140 B).
                    unsafe {
                        let p = self.cur;
                        std::ptr::copy_nonoverlapping(b"{\"vin\":\"".as_ptr(), p, 8);
                        std::ptr::copy_nonoverlapping(vb.as_ptr(), p.add(8), 16);
                        *p.add(24) = vb[16];
                        std::ptr::copy_nonoverlapping(b"\",\"wmi\":\"".as_ptr(), p.add(25), 9);
                        std::ptr::copy_nonoverlapping(vb.as_ptr(), p.add(34), 3);
                        std::ptr::copy_nonoverlapping(
                            b"\",\"descriptor\":\"".as_ptr(),
                            p.add(37),
                            16,
                        );
                        std::ptr::copy_nonoverlapping(vb.as_ptr().add(3), p.add(53), 5);
                        std::ptr::copy_nonoverlapping(
                            b"\",\"model_year\":".as_ptr(),
                            p.add(58),
                            15,
                        );
                        *p.add(73) = DECIMAL_PAIRS[hi];
                        *p.add(74) = DECIMAL_PAIRS[hi + 1];
                        *p.add(75) = DECIMAL_PAIRS[lo];
                        *p.add(76) = DECIMAL_PAIRS[lo + 1];
                        std::ptr::copy_nonoverlapping(tail.as_ptr(), p.add(77), tail.len());
                        self.cur = p.add(77 + tail.len());
                    }
                    return;
                }
            }
            // SAFETY: `ensure(144)` guarantees room for the 73-byte burst;
            // `vb` has length 17 and needs no escaping.
            unsafe {
                let p = self.cur;
                std::ptr::copy_nonoverlapping(b"{\"vin\":\"".as_ptr(), p, 8);
                std::ptr::copy_nonoverlapping(vb.as_ptr(), p.add(8), 16);
                *p.add(24) = vb[16];
                std::ptr::copy_nonoverlapping(b"\",\"wmi\":\"".as_ptr(), p.add(25), 9);
                std::ptr::copy_nonoverlapping(vb.as_ptr(), p.add(34), 3);
                std::ptr::copy_nonoverlapping(b"\",\"descriptor\":\"".as_ptr(), p.add(37), 16);
                std::ptr::copy_nonoverlapping(vb.as_ptr().add(3), p.add(53), 5);
                std::ptr::copy_nonoverlapping(b"\",\"model_year\":".as_ptr(), p.add(58), 15);
                self.cur = p.add(73);
            }
            self.push_opt_i32(model_year);
            match *error_codes {
                [0] => self.push_bytes(b",\"error_codes\":[0]"),
                [code] => {
                    self.push_bytes(b",\"error_codes\":[");
                    self.push_i32(code);
                    self.push_byte(b']');
                }
                _ => {
                    self.push_bytes(b",\"error_codes\":");
                    self.push_i32_slice(error_codes);
                }
            }
            if corrected_vin.is_empty() {
                if check_digit_valid {
                    self.push_bytes(b",\"check_digit_valid\":true,\"corrected_vin\":\"\"");
                } else {
                    self.push_bytes(b",\"check_digit_valid\":false,\"corrected_vin\":\"\"");
                }
            } else {
                if check_digit_valid {
                    self.push_bytes(b",\"check_digit_valid\":true,\"corrected_vin\":");
                } else {
                    self.push_bytes(b",\"check_digit_valid\":false,\"corrected_vin\":");
                }
                self.push_string(corrected_vin);
            }
            return;
        }
        write_header_cursor_slow(
            self,
            vin,
            wmi,
            descriptor,
            model_year,
            error_codes,
            check_digit_valid,
            corrected_vin,
        );
    }
}

#[cold]
#[inline(never)]
#[allow(clippy::too_many_arguments)]
fn write_header_cursor_slow<S: JsonSink + ?Sized>(
    sink: &mut S,
    vin: &str,
    wmi: &str,
    descriptor: &str,
    model_year: Option<i32>,
    error_codes: &[i32],
    check_digit_valid: bool,
    corrected_vin: &str,
) {
    sink.push_bytes(VIN_KEY);
    sink.push_string(vin);
    sink.push_bytes(b",\"wmi\":");
    sink.push_string(wmi);
    sink.push_bytes(b",\"descriptor\":");
    sink.push_string(descriptor);
    sink.push_bytes(b",\"model_year\":");
    sink.push_opt_i32(model_year);
    sink.push_bytes(b",\"error_codes\":");
    sink.push_i32_slice(error_codes);
    sink.push_bytes(b",\"check_digit_valid\":");
    sink.push_bool(check_digit_valid);
    sink.push_bytes(b",\"corrected_vin\":");
    sink.push_string(corrected_vin);
}

impl Drop for JsonCursor<'_> {
    #[inline]
    fn drop(&mut self) {
        self.flush();
    }
}

/// Encode a [`crate::RawResult`] directly in flat JSON shape, bypassing
/// `DecodedElement` construction and `project_into` on the common unique-element path.
pub(crate) fn encode_raw_flat_into<'a>(
    db: &'a Db,
    mut raw: crate::RawResult<'a>,
    out: &mut Vec<u8>,
    workspace: &mut crate::DecodeWorkspace<'a>,
) {
    if !db.unique_public_variables() {
        let result = raw.full_into_workspace(Vec::new(), workspace);
        encode_flat_fallback(db, &result, out);
        return;
    }
    let defaults = raw.default_records();
    const RANK_WORDS: usize = 4;
    const MAX_INLINE_DUPS: usize = 8;
    let mut ranked = [0u64; RANK_WORDS];
    let mut item_at = [std::mem::MaybeUninit::<u16>::uninit(); RANK_WORDS * 64];
    let mut dups = [(0u16, 0u16); MAX_INLINE_DUPS];
    let mut dup_len = 0usize;
    let ranks = db.output_ranks();
    let mut placed_count = 0usize;
    let placed = raw.items.len() <= usize::from(u16::MAX)
        && raw.items.iter().enumerate().all(|(index, it)| {
            let rank = usize::try_from(it.element_id)
                .ok()
                .and_then(|id| ranks.get(id).copied())
                .unwrap_or(u16::MAX);
            if rank == u16::MAX {
                return true;
            }
            let (word, bit) = (usize::from(rank / 64), rank % 64);
            if word >= RANK_WORDS {
                return false;
            }
            if ranked[word] >> bit & 1 != 0 {
                if dup_len >= MAX_INLINE_DUPS {
                    return false;
                }
                dups[dup_len] = (rank, index as u16);
                dup_len += 1;
                return true;
            }
            ranked[word] |= 1 << bit;
            // SAFETY: word < RANK_WORDS implies rank < RANK_WORDS * 64.
            unsafe { item_at.get_unchecked_mut(usize::from(rank)) }.write(index as u16);
            placed_count += 1;
            true
        });
    if !placed {
        let result = raw.full_with_defaults_into_workspace(defaults, Vec::new(), workspace);
        encode_flat_into(db, &result, out);
        return;
    }
    let (keys, flat_json, mask) = match defaults {
        Some((group, mask)) => (&*group.keys, &*group.flat_json, mask),
        None => (&[][..], &[][..], 0),
    };
    let templates = db.json_elements();
    let lookup = db.lookup_resolver();
    let mut items = raw.items;
    let est_bytes = (placed_count + mask.count_ones() as usize) * 48 + 256;
    if out.capacity() - out.len() < est_bytes {
        out.reserve(est_bytes);
    }
    let mut ec_buf = [0i32; 16];
    let mut cursor = JsonCursor::new(out);
    cursor.write_header_cursor(
        &raw.vin,
        &raw.wmi,
        &raw.descriptor,
        raw.model_year,
        raw.error_codes.write_to(&mut ec_buf),
        raw.check_digit_valid,
        &raw.corrected_vin,
    );
    cursor.push_bytes(b",\"attributes\":{");
    let mut first_attr = true;
    let mut next = 0usize;
    #[inline(always)]
    fn write_pair_cursor(
        cursor: &mut JsonCursor<'_>,
        templates: &[Option<ElementJson>],
        first_attr: &mut bool,
        id: i32,
        val: &str,
    ) {
        let Some(template) = templates.get(id as usize).and_then(Option::as_ref) else {
            return;
        };
        let comma = usize::from(!*first_attr);
        *first_attr = false;
        if crate::tables::is_exempt(id) {
            cursor.ensure(comma + template.flat_key.len() + val.len() + 5);
            // SAFETY: `ensure` reserves exact non-escaped length; `push_string_unchecked`
            // flushes and reloads pointers on the cold escaped path.
            unsafe {
                if comma != 0 {
                    cursor.push_byte_unchecked(b',');
                }
                cursor.push_bytes_unchecked(&template.flat_key);
                cursor.push_byte_unchecked(b'[');
                cursor.push_string_unchecked(val);
                cursor.push_byte_unchecked(b']');
            }
        } else if crate::simd::eq_bytes_14(val, b"Not Applicable") {
            cursor.ensure(comma + template.flat_not_applicable.len());
            unsafe {
                if comma != 0 {
                    cursor.push_byte_unchecked(b',');
                }
                cursor.push_bytes_unchecked(&template.flat_not_applicable);
            }
        } else {
            cursor.ensure(comma + template.flat_key.len() + val.len() + 2);
            unsafe {
                if comma != 0 {
                    cursor.push_byte_unchecked(b',');
                }
                cursor.push_bytes_unchecked(&template.flat_key);
                cursor.push_string_unchecked(val);
            }
        }
    }
    for (word, mut bits) in ranked.into_iter().enumerate() {
        while bits != 0 {
            let rank = (word * 64 + bits.trailing_zeros() as usize) as u32;
            bits &= bits - 1;
            while next < keys.len() && keys[next].0 < rank {
                if mask & keys[next].1 != 0 {
                    let comma = usize::from(!first_attr);
                    first_attr = false;
                    let frag = &flat_json[next];
                    cursor.ensure(comma + frag.len());
                    unsafe {
                        if comma != 0 {
                            cursor.push_byte_unchecked(b',');
                        }
                        cursor.push_bytes_unchecked(frag);
                    }
                }
                next += 1;
            }
            // SAFETY: bit set in `ranked` guarantees `item_at[rank]` was written with `< items.len()`.
            let index = usize::from(unsafe { *item_at[rank as usize].assume_init_ref() });
            let id = items[index].element_id;
            if let Some(template) = templates.get(id as usize).and_then(Option::as_ref) {
                let first = {
                    let it = &mut items[index];
                    if crate::simd::eq_bytes_3(&it.value, b"XXX") {
                        crate::resolve::felement_attribute_value_with_lookup(
                            &lookup,
                            id,
                            std::mem::take(&mut it.attribute_id),
                        )
                    } else {
                        crate::scrub_value(std::mem::take(&mut it.value))
                    }
                };
                if crate::tables::is_exempt(id) && dup_len != 0 {
                    if !first_attr {
                        cursor.push_byte(b',');
                    }
                    first_attr = false;
                    cursor.push_bytes(&template.flat_key);
                    cursor.push_byte(b'[');
                    cursor.push_string(first.as_ref());
                    for &(dup_rank, dup_idx) in &dups[..dup_len] {
                        if u32::from(dup_rank) == rank {
                            let dit = &mut items[usize::from(dup_idx)];
                            let dval = if crate::simd::eq_bytes_3(&dit.value, b"XXX") {
                                crate::resolve::felement_attribute_value_with_lookup(
                                    &lookup,
                                    id,
                                    std::mem::take(&mut dit.attribute_id),
                                )
                            } else {
                                crate::scrub_value(std::mem::take(&mut dit.value))
                            };
                            cursor.push_byte(b',');
                            cursor.push_string(dval.as_ref());
                        }
                    }
                    cursor.push_byte(b']');
                } else {
                    write_pair_cursor(&mut cursor, templates, &mut first_attr, id, first.as_ref());
                }
            }
        }
    }
    while next < keys.len() {
        if mask & keys[next].1 != 0 {
            let comma = usize::from(!first_attr);
            first_attr = false;
            let frag = &flat_json[next];
            cursor.ensure(comma + frag.len());
            unsafe {
                if comma != 0 {
                    cursor.push_byte_unchecked(b',');
                }
                cursor.push_bytes_unchecked(frag);
            }
        }
        next += 1;
    }
    cursor.push_bytes(b"}}");
    drop(cursor);
    workspace.put_items(items);
    workspace.put_str_bufs(raw.vin, raw.wmi, raw.descriptor);
}

/// Encode a [`crate::RawResult`] directly in full JSON shape, bypassing
/// `DecodedElement` construction and `project_into` on the common path.
pub(crate) fn encode_raw_full_into<'a>(
    db: &'a Db,
    raw: crate::RawResult<'a>,
    out: &mut Vec<u8>,
    workspace: &mut crate::DecodeWorkspace<'a>,
) {
    if out.is_empty() {
        let est = raw.items.len().saturating_add(70);
        out.reserve(est * 320 + 256);
    }
    let mut cursor = JsonCursor::new(out);
    encode_raw_full_into_sink(db, raw, &mut cursor, workspace);
}

/// Compact 4-byte-per-element length summary used by Pass 1 full-JSON byte
/// counting without touching the 32 KiB [`ElementJson`] table or `OnceLock`.
#[derive(Clone, Copy)]
struct ElementJsonLen {
    /// `before_value.len() + before_attribute.len() + before_source.len() + 1`
    /// (includes the array separator `,`). `0` means unprojected / no template.
    fixed_len: u16,
    /// Fixed byte length for a `"Default"` / `"Not Applicable"` / `"0"` item
    /// with null provenance, excluding only `opt_i64(created_on)` (includes
    /// the array separator `,`).
    default_fixed_len: u16,
}

const NULL_PROVENANCE_FIXED_LEN: usize = NULL_PROVENANCE.len() + NULL_WMI.len();
const NON_NULL_PROVENANCE_FIXED_LEN: usize = b",\"pattern_id\":".len()
    + b",\"vin_schema_id\":".len()
    + b",\"keys\":".len()
    + b",\"created_on\":".len()
    + b",\"wmi_id\":".len()
    + b",\"to_be_qced\":".len()
    + 1; // '}'

fn build_element_json_lens(db: &Db) -> Option<Box<[ElementJsonLen]>> {
    let templates = db.json_elements();
    let ranks = db.output_ranks();
    let mut lens = Vec::with_capacity(templates.len());
    for (id, slot) in templates.iter().enumerate() {
        let rank = ranks.get(id).copied().unwrap_or(u16::MAX);
        let Some(t) = slot.as_ref().filter(|_| rank != u16::MAX) else {
            lens.push(ElementJsonLen {
                fixed_len: 0,
                default_fixed_len: 0,
            });
            continue;
        };
        let fixed = t
            .before_value
            .len()
            .checked_add(t.before_attribute.len())?
            .checked_add(t.before_source.len())?
            .checked_add(1)?; // array separator ','
        let default_fixed = fixed
            .checked_add(b"\"Not Applicable\"".len())?
            .checked_add(b"\"0\"".len())?
            .checked_add(b"\"Default\"".len())?
            .checked_add(NULL_PROVENANCE_FIXED_LEN)?;
        let fixed_len = u16::try_from(fixed).ok()?;
        let default_fixed_len = u16::try_from(default_fixed).ok()?;
        lens.push(ElementJsonLen {
            fixed_len,
            default_fixed_len,
        });
    }
    Some(lens.into_boxed_slice())
}

/// Precomputed length table for the embedded database, or `None` for other
/// databases or when any template overflows `u16`.
fn element_json_lens(db: &Db) -> Option<&'static [ElementJsonLen]> {
    static EMBEDDED_LENS: std::sync::OnceLock<Option<Box<[ElementJsonLen]>>> =
        std::sync::OnceLock::new();
    let embedded = Db::embedded_raw();
    if !std::ptr::eq(db, embedded) {
        return None;
    }
    EMBEDDED_LENS
        .get_or_init(|| build_element_json_lens(embedded))
        .as_deref()
}

fn encode_raw_full_into_sink<'a, S: JsonSink>(
    db: &'a Db,
    mut raw: crate::RawResult<'a>,
    cursor: &mut S,
    workspace: &mut crate::DecodeWorkspace<'a>,
) {
    let defaults = raw.default_records();
    encode_raw_full_with_defaults_into_sink(db, raw, defaults, cursor, workspace);
}

fn encode_raw_full_with_defaults_into_sink<'a, S: JsonSink>(
    db: &'a Db,
    raw: crate::RawResult<'a>,
    defaults: crate::DefaultRecords,
    cursor: &mut S,
    workspace: &mut crate::DecodeWorkspace<'a>,
) {
    const RANK_WORDS: usize = 4;
    const MAX_INLINE_DUPS: usize = 8;
    let mut ranked = [0u64; RANK_WORDS];
    let mut item_at = [std::mem::MaybeUninit::<u16>::uninit(); RANK_WORDS * 64];
    let mut dups = [(0u16, 0u16); MAX_INLINE_DUPS];
    let mut dup_len = 0usize;
    let ranks = db.output_ranks();
    let placed = raw.items.len() <= usize::from(u16::MAX)
        && raw.items.iter().enumerate().all(|(index, it)| {
            let rank = usize::try_from(it.element_id)
                .ok()
                .and_then(|id| ranks.get(id).copied())
                .unwrap_or(u16::MAX);
            if rank == u16::MAX {
                return true;
            }
            let (word, bit) = (usize::from(rank / 64), rank % 64);
            if word >= RANK_WORDS {
                return false;
            }
            if ranked[word] >> bit & 1 != 0 {
                if dup_len >= MAX_INLINE_DUPS {
                    return false;
                }
                dups[dup_len] = (rank, index as u16);
                dup_len += 1;
                return true;
            }
            ranked[word] |= 1 << bit;
            // SAFETY: word < RANK_WORDS implies rank < RANK_WORDS * 64.
            unsafe { item_at.get_unchecked_mut(usize::from(rank)) }.write(index as u16);
            true
        });
    if !placed {
        let result = raw.full_with_defaults_into_workspace(defaults, Vec::new(), workspace);
        encode_into_sink(db, &result, cursor);
        return;
    }
    let (keys, full_json, mask) = match defaults {
        Some((group, mask)) => (&*group.keys, &*group.full_json, mask),
        None => (&[][..], &[][..], 0),
    };
    let templates = db.json_elements();
    let lookup = db.lookup_resolver();
    let items = raw.items;
    let mut ec_buf = [0i32; 16];
    cursor.write_header_cursor(
        &raw.vin,
        &raw.wmi,
        &raw.descriptor,
        raw.model_year,
        raw.error_codes.write_to(&mut ec_buf),
        raw.check_digit_valid,
        &raw.corrected_vin,
    );
    cursor.push_bytes(b",\"elements\":[");
    let mut first_elem = true;
    let mut next = 0usize;
    #[inline(always)]
    fn write_item_cursor<S: JsonSink>(
        lookup: &crate::db::LookupResolver<'_>,
        cursor: &mut S,
        template: &ElementJson,
        it: &crate::decode::DecodingItem<'_>,
    ) {
        let val = if crate::simd::eq_bytes_3(&it.value, b"XXX") {
            crate::resolve::felement_attribute_value_with_lookup(
                lookup,
                it.element_id,
                it.attribute_id.clone(),
            )
        } else {
            crate::scrub_value(std::borrow::Cow::Borrowed(it.value.as_ref()))
        };
        let pattern_id = crate::opt_i32(it.pattern_id);
        let vin_schema_id = crate::opt_i32(it.vin_schema_id);
        let wmi_id = crate::opt_i32(it.wmi_id);
        let created_on = crate::opt_i64(it.created_on);
        let null_provenance = pattern_id.is_none()
            && vin_schema_id.is_none()
            && wmi_id.is_none()
            && it.keys.is_empty()
            && !it.to_be_qced;
        // Match `projected_item`'s deferred correction `attribute_id` rule.
        let attribute_id = if it.attribute_id.is_empty()
            && !val.is_empty()
            && it.source_kind == crate::decode::SourceKind::Corrections
        {
            val.as_ref()
        } else {
            it.attribute_id.as_ref()
        };
        if null_provenance
            && it.source_kind == crate::decode::SourceKind::Default
            && crate::simd::eq_bytes_14(&val, b"Not Applicable")
            && attribute_id == "0"
        {
            if let Some(default) = template.default(created_on) {
                cursor.push_bytes(default);
                return;
            }
        }
        cursor.push_bytes(&template.before_value);
        cursor.push_string(&val);
        cursor.push_bytes(&template.before_attribute);
        cursor.push_string(attribute_id);
        cursor.push_bytes(&template.before_source);
        cursor.push_string(&it.source);
        if null_provenance {
            cursor.push_bytes(NULL_PROVENANCE);
            cursor.push_opt_i64(created_on);
            cursor.push_bytes(NULL_WMI);
            return;
        }
        cursor.push_bytes(b",\"pattern_id\":");
        cursor.push_opt_i32(pattern_id);
        cursor.push_bytes(b",\"vin_schema_id\":");
        cursor.push_opt_i32(vin_schema_id);
        cursor.push_bytes(b",\"keys\":");
        cursor.push_string(&it.keys);
        cursor.push_bytes(b",\"created_on\":");
        cursor.push_opt_i64(created_on);
        cursor.push_bytes(b",\"wmi_id\":");
        cursor.push_opt_i32(wmi_id);
        cursor.push_bytes(b",\"to_be_qced\":");
        cursor.push_bool(it.to_be_qced);
        cursor.push_byte(b'}');
    }
    for (word, mut bits) in ranked.into_iter().enumerate() {
        while bits != 0 {
            let rank = (word * 64 + bits.trailing_zeros() as usize) as u32;
            bits &= bits - 1;
            while next < keys.len() && keys[next].0 < rank {
                if mask & keys[next].1 != 0 {
                    if !first_elem {
                        cursor.push_byte(b',');
                    }
                    first_elem = false;
                    cursor.push_bytes(&full_json[next]);
                }
                next += 1;
            }
            // SAFETY: bit set in `ranked` guarantees `item_at[rank]` was written with `< items.len()`.
            let index = usize::from(unsafe { *item_at[rank as usize].assume_init_ref() });
            let it = &items[index];
            if let Some(template) = templates
                .get(it.element_id as usize)
                .and_then(Option::as_ref)
            {
                if !first_elem {
                    cursor.push_byte(b',');
                }
                first_elem = false;
                write_item_cursor(&lookup, cursor, template, it);
                if dup_len != 0 {
                    for &(dup_rank, dup_idx) in &dups[..dup_len] {
                        if u32::from(dup_rank) == rank {
                            cursor.push_byte(b',');
                            write_item_cursor(
                                &lookup,
                                cursor,
                                template,
                                &items[usize::from(dup_idx)],
                            );
                        }
                    }
                }
            }
        }
    }
    while next < keys.len() {
        if mask & keys[next].1 != 0 {
            if !first_elem {
                cursor.push_byte(b',');
            }
            first_elem = false;
            cursor.push_bytes(&full_json[next]);
        }
        next += 1;
    }
    cursor.push_bytes(b"]}");
    workspace.put_items(items);
    workspace.put_str_bufs(raw.vin, raw.wmi, raw.descriptor);
}

/// Compute the exact serialized byte length of `encode_raw_full_into_sink`
/// without rank-sorting `raw.items`, interleaving default fat pointers, or
/// touching the 32 KiB [`ElementJson`] table / `OnceLock`.
fn count_raw_full_with_lens<'a>(
    db: &'a Db,
    mut raw: crate::RawResult<'a>,
    elem_lens: Option<&[ElementJsonLen]>,
    workspace: &mut crate::DecodeWorkspace<'a>,
) -> usize {
    let defaults = raw.default_records();
    let Some(elem_lens) = elem_lens else {
        let mut sink = CountSink { len: 0 };
        encode_raw_full_with_defaults_into_sink(db, raw, defaults, &mut sink, workspace);
        return sink.len;
    };
    if raw.items.len() > usize::from(u16::MAX)
        || matches!(defaults, Some((group, _)) if !group.full_json_lens_ok)
    {
        let mut sink = CountSink { len: 0 };
        encode_raw_full_with_defaults_into_sink(db, raw, defaults, &mut sink, workspace);
        return sink.len;
    }

    let mut header_sink = CountSink { len: 0 };
    let mut ec_buf = [0i32; 16];
    header_sink.write_header_cursor(
        &raw.vin,
        &raw.wmi,
        &raw.descriptor,
        raw.model_year,
        raw.error_codes.write_to(&mut ec_buf),
        raw.check_digit_valid,
        &raw.corrected_vin,
    );
    // `,"elements":[` is 13 bytes.
    let mut total = header_sink.len + 13;
    let mut any_elem = false;

    if let Some((group, mask)) = defaults {
        let mut bits = mask & group.valid_bits;
        if bits != 0 {
            any_elem = true;
            while bits != 0 {
                let idx = bits.trailing_zeros() as usize;
                bits &= bits - 1;
                total += usize::from(group.full_json_lens[idx]);
            }
        }
    }

    let lookup = db.lookup_resolver();
    for it in &raw.items {
        let Some(lens) = usize::try_from(it.element_id)
            .ok()
            .and_then(|id| elem_lens.get(id))
        else {
            continue;
        };
        if lens.fixed_len == 0 {
            continue;
        }
        any_elem = true;
        let pattern_id = crate::opt_i32(it.pattern_id);
        let vin_schema_id = crate::opt_i32(it.vin_schema_id);
        let wmi_id = crate::opt_i32(it.wmi_id);
        let created_on = crate::opt_i64(it.created_on);
        let null_provenance = pattern_id.is_none()
            && vin_schema_id.is_none()
            && wmi_id.is_none()
            && it.keys.is_empty()
            && !it.to_be_qced;
        if null_provenance
            && it.source_kind == crate::decode::SourceKind::Default
            && crate::simd::eq_bytes_14(&it.value, b"Not Applicable")
            && it.attribute_id == "0"
        {
            let mut item_sink = CountSink {
                len: total + usize::from(lens.default_fixed_len),
            };
            item_sink.push_opt_i64(created_on);
            total = item_sink.len;
            continue;
        }
        let val = if crate::simd::eq_bytes_3(&it.value, b"XXX") {
            crate::resolve::felement_attribute_value_with_lookup(
                &lookup,
                it.element_id,
                it.attribute_id.clone(),
            )
        } else {
            crate::scrub_value(std::borrow::Cow::Borrowed(it.value.as_ref()))
        };
        let attribute_id = if it.attribute_id.is_empty()
            && !val.is_empty()
            && it.source_kind == crate::decode::SourceKind::Corrections
        {
            val.as_ref()
        } else {
            it.attribute_id.as_ref()
        };
        let mut item_sink = CountSink {
            len: total + usize::from(lens.fixed_len),
        };
        item_sink.push_string(&val);
        item_sink.push_string(attribute_id);
        item_sink.push_string(&it.source);
        if null_provenance {
            item_sink.len += NULL_PROVENANCE_FIXED_LEN;
            item_sink.push_opt_i64(created_on);
        } else {
            item_sink.len += NON_NULL_PROVENANCE_FIXED_LEN;
            item_sink.push_opt_i32(pattern_id);
            item_sink.push_opt_i32(vin_schema_id);
            item_sink.push_string(&it.keys);
            item_sink.push_opt_i64(created_on);
            item_sink.push_opt_i32(wmi_id);
            item_sink.push_bool(it.to_be_qced);
        }
        total = item_sink.len;
    }

    // Each emitted element included 1 byte for `,`. For K >= 1 we need
    // (K - 1) commas + 2 bytes for `]}` = K + 1; for K == 0 we need 2 bytes.
    total += 1 + usize::from(!any_elem);
    workspace.put_items(raw.items);
    workspace.put_str_bufs(raw.vin, raw.wmi, raw.descriptor);
    total
}

/// [`count_raw_full_with_lens`] using the cached embedded-db length table.
#[cfg(test)]
fn count_raw_full<'a>(
    db: &'a Db,
    raw: crate::RawResult<'a>,
    workspace: &mut crate::DecodeWorkspace<'a>,
) -> usize {
    count_raw_full_with_lens(db, raw, element_json_lens(db), workspace)
}

/// Encode a low-locality full-JSON batch directly into one exact-sized output
/// buffer using two passes (Pass 1 counts exact byte lengths with zero chunk
/// buffers; Pass 2 decodes again at the same fixed clock and writes directly
/// into precomputed disjoint offsets).
///
/// Returns the serialized JSON and, when `track_encoding` is `true`, its exact
/// maximum UTF-8 width (`0` = ASCII, `1` = Latin-1, `2` = wider UTF-8).
pub(crate) fn encode_batch_full_two_pass<S: AsRef<str> + Sync>(
    db: &Db,
    inputs: &[S],
    years: Option<&[Option<i32>]>,
    now_micros: i64,
    order: Option<&[u32]>,
    jsonl: bool,
    track_encoding: bool,
) -> (String, u8) {
    use rayon::prelude::*;

    let n = inputs.len();
    if n == 0 {
        return (if jsonl { String::new() } else { "[]".into() }, 0);
    }
    let current_year = crate::current_year_at(now_micros);
    let open = usize::from(!jsonl);
    let chunk_size = crate::DIRECT_FULL_CHUNK;
    let cached_lens = element_json_lens(db);
    let owned_lens;
    let elem_lens = match cached_lens {
        Some(lens) => Some(lens),
        None => {
            owned_lens = build_element_json_lens(db);
            owned_lens.as_deref()
        }
    };

    let (offsets, total_len) = if let Some(ord) = order {
        assert_eq!(ord.len(), n, "locality order length must match inputs");
        // Pass 1: count exact byte length (+1 delimiter) in WMI-sorted order.
        let mut row_lens = vec![0usize; n];
        crate::install_batch_work(|| {
            ord.par_chunks(chunk_size)
                .zip(row_lens.par_chunks_mut(chunk_size))
                .for_each_init(
                    crate::DecodeWorkspace::default,
                    |workspace, (idxs, lens)| {
                        for (&idx_u32, len_out) in idxs.iter().zip(lens.iter_mut()) {
                            let index = idx_u32 as usize;
                            let raw = crate::decode_items_with_workspace(
                                db,
                                inputs[index].as_ref(),
                                now_micros,
                                current_year,
                                crate::year_at(years, index),
                                workspace,
                            );
                            let len = count_raw_full_with_lens(db, raw, elem_lens, workspace);
                            *len_out = len.checked_add(1).expect("JSON row size overflow");
                        }
                    },
                );
        });
        // Scatter into input order, proving `ord` is a bijection on `0..n` so
        // Pass 2's direct writes cover strictly disjoint slices of `open..total_len`.
        let mut offsets = vec![usize::MAX; n];
        for (&idx_u32, &row_len) in ord.iter().zip(&row_lens) {
            let index = idx_u32 as usize;
            assert_eq!(offsets[index], usize::MAX, "input {index} has two rows");
            offsets[index] = row_len;
        }
        let mut total_len = open;
        for slot in &mut offsets {
            let row_len = std::mem::replace(slot, total_len);
            total_len = total_len
                .checked_add(row_len)
                .expect("JSON output size overflow");
        }
        (offsets, total_len)
    } else {
        // Already sorted by locality prefix: count directly in input order.
        let mut offsets = vec![0usize; n];
        crate::install_batch_work(|| {
            inputs
                .par_chunks(chunk_size)
                .zip(offsets.par_chunks_mut(chunk_size))
                .enumerate()
                .for_each_init(
                    crate::DecodeWorkspace::default,
                    |workspace, (chunk_idx, (chunk, lens))| {
                        let start_index = chunk_idx * chunk_size;
                        for (pos, (input, len_out)) in chunk.iter().zip(lens.iter_mut()).enumerate()
                        {
                            let index = start_index + pos;
                            let raw = crate::decode_items_with_workspace(
                                db,
                                input.as_ref(),
                                now_micros,
                                current_year,
                                crate::year_at(years, index),
                                workspace,
                            );
                            let len = count_raw_full_with_lens(db, raw, elem_lens, workspace);
                            *len_out = len.checked_add(1).expect("JSON row size overflow");
                        }
                    },
                );
        });
        let mut total_len = open;
        for slot in &mut offsets {
            let row_len = std::mem::replace(slot, total_len);
            total_len = total_len
                .checked_add(row_len)
                .expect("JSON output size overflow");
        }
        (offsets, total_len)
    };

    let mut out = Vec::<u8>::with_capacity(total_len);
    if !jsonl {
        out.spare_capacity_mut()[0].write(b'[');
    }
    let base = Base(out.spare_capacity_mut().as_mut_ptr().cast::<u8>());

    // Pass 2: decode at the same fixed clock and write inside contiguous
    // destination chunks. Sorting indices only within each chunk keeps writes
    // local to one core while recovering DB/schema cache locality.
    let sort_intra_chunk = order.is_some();
    let max_kind = crate::install_batch_work(|| {
        inputs
            .par_chunks(chunk_size)
            .enumerate()
            .map_init(
                || (crate::DecodeWorkspace::default(), Vec::<(u64, u32)>::new()),
                |(workspace, local_order), (chunk_idx, chunk)| {
                    let start_index = chunk_idx * chunk_size;
                    let mut kind = 0u8;
                    if sort_intra_chunk && chunk.len() >= 16 {
                        local_order.clear();
                        local_order.reserve(chunk.len());
                        for (pos, input) in chunk.iter().enumerate() {
                            let bytes = input.as_ref().as_bytes();
                            let key = if bytes.len() >= 8 {
                                // SAFETY: `bytes.len() >= 8`.
                                u64::from_be(unsafe {
                                    bytes.as_ptr().cast::<u64>().read_unaligned()
                                })
                            } else {
                                let mut k = 0u64;
                                for &b in bytes {
                                    k = (k << 8) | u64::from(b);
                                }
                                if !bytes.is_empty() {
                                    k <<= 8 * (8 - bytes.len());
                                }
                                k
                            };
                            local_order.push((key, pos as u32));
                        }
                        local_order.sort_unstable_by_key(|&(k, _)| k);
                        for &(_, pos_u32) in local_order.iter() {
                            let index = start_index + pos_u32 as usize;
                            let start = offsets[index];
                            let end = if index + 1 == n {
                                total_len
                            } else {
                                offsets[index + 1]
                            };
                            let expected_len = end - start;
                            let ptr = base.at(start);
                            let raw = crate::decode_items_with_workspace(
                                db,
                                inputs[index].as_ref(),
                                now_micros,
                                current_year,
                                crate::year_at(years, index),
                                workspace,
                            );
                            // SAFETY: `0..n` partitions `open..total_len` with zero overlap.
                            let mut cursor = unsafe { FixedCursor::new(ptr, expected_len) };
                            encode_raw_full_into_sink(db, raw, &mut cursor, workspace);
                            let end_byte = match (jsonl, index + 1 == n) {
                                (true, _) => b'\n',
                                (false, false) => b',',
                                (false, true) => b']',
                            };
                            cursor.push_byte(end_byte);
                            debug_assert_eq!(cursor.written(), expected_len);
                            if track_encoding && kind < 2 {
                                // SAFETY: `cursor` just initialized `[ptr..ptr + expected_len)`.
                                let written =
                                    unsafe { std::slice::from_raw_parts(ptr, expected_len) };
                                kind = kind.max(classify_utf8(written));
                            }
                        }
                    } else {
                        for (pos, input) in chunk.iter().enumerate() {
                            let index = start_index + pos;
                            let start = offsets[index];
                            let end = if index + 1 == n {
                                total_len
                            } else {
                                offsets[index + 1]
                            };
                            let expected_len = end - start;
                            let ptr = base.at(start);
                            let raw = crate::decode_items_with_workspace(
                                db,
                                input.as_ref(),
                                now_micros,
                                current_year,
                                crate::year_at(years, index),
                                workspace,
                            );
                            // SAFETY: `0..n` partitions `open..total_len` with zero overlap.
                            let mut cursor = unsafe { FixedCursor::new(ptr, expected_len) };
                            encode_raw_full_into_sink(db, raw, &mut cursor, workspace);
                            let end_byte = match (jsonl, index + 1 == n) {
                                (true, _) => b'\n',
                                (false, false) => b',',
                                (false, true) => b']',
                            };
                            cursor.push_byte(end_byte);
                            debug_assert_eq!(cursor.written(), expected_len);
                            if track_encoding && kind < 2 {
                                // SAFETY: `cursor` just initialized `[ptr..ptr + expected_len)`.
                                let written =
                                    unsafe { std::slice::from_raw_parts(ptr, expected_len) };
                                kind = kind.max(classify_utf8(written));
                            }
                        }
                    }
                    kind
                },
            )
            .reduce(|| 0, u8::max)
    });

    // SAFETY: every byte in `0..total_len` was initialized above.
    unsafe { out.set_len(total_len) };
    debug_assert!(std::str::from_utf8(&out).is_ok());
    // SAFETY: every row and framing byte is valid UTF-8.
    let text = unsafe { String::from_utf8_unchecked(out) };
    (text, max_kind)
}

/// [`encode_into`] a new string.
pub(crate) fn encode(db: &Db, result: &DecodeResult<'_>) -> String {
    let mut out = Vec::with_capacity(result.elements.len() * 400 + 512);
    encode_into(db, result, &mut out);
    String::from_utf8(out).expect("JSON strings and literals are UTF-8")
}

/// [`encode_flat_into`] a new string.
pub(crate) fn encode_flat(db: &Db, result: &DecodeResult<'_>) -> String {
    let mut out = Vec::with_capacity(result.elements.len() * 48 + 256);
    encode_flat_into(db, result, &mut out);
    String::from_utf8(out).expect("JSON strings and literals are UTF-8")
}

/// Byte length of `{"vin":"<17-byte-ascii-vin>"` for a clean cached VIN.
pub(crate) const FLAT_VIN_PREFIX_LEN: usize = 26;

/// Write `{"vin":"<17-byte-ascii-vin>"<tail>` (and optional trailing `delim`)
/// directly into `out`.
#[inline]
pub(crate) fn append_flat_cached_row(out: &mut Vec<u8>, vin: &str, tail: &[u8], delim: Option<u8>) {
    debug_assert_eq!(vin.len(), 17);
    debug_assert!(crate::simd::is_clean_vin_ascii_17(
        vin.as_bytes().try_into().expect("17 bytes")
    ));
    let extra = usize::from(delim.is_some());
    let need = FLAT_VIN_PREFIX_LEN + tail.len() + extra;
    out.reserve(need);
    let old = out.len();
    // SAFETY: `reserve(need)` guarantees `FLAT_VIN_PREFIX_LEN + tail.len() + extra`
    // writable bytes at `out.as_mut_ptr().add(old)`.
    unsafe {
        let dst = out.as_mut_ptr().add(old);
        std::ptr::copy_nonoverlapping(b"{\"vin\":\"".as_ptr(), dst, 8);
        crate::simd::copy_short_nonoverlapping(vin.as_ptr(), dst.add(8), 17);
        *dst.add(25) = b'"';
        copy_json_bytes(tail.as_ptr(), dst.add(FLAT_VIN_PREFIX_LEN), tail.len());
        if let Some(d) = delim {
            *dst.add(FLAT_VIN_PREFIX_LEN + tail.len()) = d;
        }
        out.set_len(old + need);
    }
}

/// How every JSON object of a result begins, full or flat.
const VIN_KEY: &[u8] = b"{\"vin\":";

/// Result ids whose text a stream worker remembers across its batches.
const REMEMBERED: usize = 256;

/// One cached row's text held in a worker's memo table across batches.
struct CachedRow {
    text: Arc<Vec<u8>>,
    rest: usize,
    end: usize,
}

/// One batch's JSON rows, sharing a small table of text chunks (`texts`) so
/// individual rows carry no `Arc` and incur zero atomic refcount traffic during
/// `Rows::of` and `join`.
pub(crate) struct BatchRows {
    texts: Vec<Arc<Vec<u8>>>,
    rows: Vec<(usize, RowEntry)>,
    /// Total serialized bytes including one trailing delimiter byte per row.
    total_bytes: usize,
    /// Number of logical rows represented by this batch.
    row_count: usize,
    /// When all rows occupy a contiguous input range `start..start+row_count`
    /// in order, `Some(start)` lets `join` skip per-row offset scatter/scan.
    contiguous_start: Option<usize>,
    /// True when `texts[0]` already contains `[row0][delim][row1][delim]...`
    /// ready to copy in a single `memcpy`.
    contiguous_blob: bool,
}

impl BatchRows {
    /// Wrap pre-delimited contiguous rows as a single bulk-copyable `BatchRows`.
    pub(crate) fn from_contiguous_bytes(
        start_index: usize,
        row_count: usize,
        buf: Vec<u8>,
    ) -> Self {
        let total_bytes = buf.len();
        Self {
            texts: vec![Arc::new(buf)],
            rows: Vec::new(),
            total_bytes,
            row_count,
            contiguous_start: Some(start_index),
            contiguous_blob: true,
        }
    }

    /// Wrap independently encoded direct-path rows as a single `BatchRows`.
    pub(crate) fn from_spans(buf: Vec<u8>, spans: Vec<(usize, std::ops::Range<usize>)>) -> Self {
        let row_count = spans.len();
        let mut entries = Vec::with_capacity(row_count);
        let mut total_bytes = 0usize;
        let first = spans.first().map(|&(idx, _)| idx);
        let mut contiguous = first.is_some();
        for (pos, (index, span)) in spans.into_iter().enumerate() {
            if let Some(start) = first {
                if index != start + pos {
                    contiguous = false;
                }
            }
            total_bytes += (span.end - span.start) + 1;
            entries.push((
                index,
                RowEntry {
                    vin: None,
                    text_idx: 0,
                    start: span.start,
                    rest: span.start,
                    end: span.end,
                },
            ));
        }
        Self {
            texts: vec![Arc::new(buf)],
            rows: entries,
            total_bytes,
            row_count,
            contiguous_start: contiguous.then_some(first).flatten(),
            contiguous_blob: false,
        }
    }

    pub(crate) fn from_whole(rows: Vec<(usize, Vec<u8>)>) -> Self {
        let row_count = rows.len();
        let mut texts = Vec::with_capacity(row_count);
        let mut entries = Vec::with_capacity(row_count);
        let mut total_bytes = 0usize;
        let first = rows.first().map(|&(idx, _)| idx);
        let mut contiguous = first.is_some();
        for (pos, (index, bytes)) in rows.into_iter().enumerate() {
            if let Some(start) = first {
                if index != start + pos {
                    contiguous = false;
                }
            }
            let text_idx = texts.len();
            let end = bytes.len();
            total_bytes += end + 1;
            texts.push(Arc::new(bytes));
            entries.push((
                index,
                RowEntry {
                    vin: None,
                    text_idx,
                    start: 0,
                    rest: 0,
                    end,
                },
            ));
        }
        Self {
            texts,
            rows: entries,
            total_bytes,
            row_count,
            contiguous_start: contiguous.then(|| first.unwrap()),
            contiguous_blob: false,
        }
    }

    fn len(&self) -> usize {
        self.row_count
    }
}

/// One object in a [`BatchRows`]: either `texts[text_idx][start..end]` directly,
/// or `vin.prefixed()` (`{"vin":` + quoted `vin`) + `texts[text_idx][rest..end]`
/// when sharing another vehicle's encoded body.
struct RowEntry {
    vin: Option<Vin>,
    text_idx: usize,
    start: usize,
    rest: usize,
    end: usize,
}

impl RowEntry {
    #[inline]
    fn len(&self) -> usize {
        match &self.vin {
            None => self.end - self.start,
            Some(vin) => vin.prefixed().len() + self.end - self.rest,
        }
    }

    #[inline]
    fn source_bytes<'a>(&self, texts: &'a [Arc<Vec<u8>>]) -> &'a [u8] {
        let start = if self.vin.is_none() {
            self.start
        } else {
            self.rest
        };
        &texts[self.text_idx][start..self.end]
    }

    /// Write the row and then `end_byte` into `dst`, returning the pointer
    /// immediately past `end_byte`. Caller must guarantee at least
    /// `self.len() + 1` writable bytes at `dst`.
    #[inline]
    unsafe fn write_to(&self, texts: &[Arc<Vec<u8>>], dst: *mut u8, end_byte: u8) -> *mut u8 {
        let text = texts[self.text_idx].as_slice();
        match &self.vin {
            None => {
                let slice = &text[self.start..self.end];
                std::ptr::copy_nonoverlapping(slice.as_ptr(), dst, slice.len());
                let after = dst.add(slice.len());
                *after = end_byte;
                after.add(1)
            }
            Some(vin) => {
                let prefix = vin.prefixed();
                crate::simd::copy_short_nonoverlapping(prefix.as_ptr(), dst, prefix.len());
                let cur = dst.add(prefix.len());
                let tail = &text[self.rest..self.end];
                std::ptr::copy_nonoverlapping(tail.as_ptr(), cur, tail.len());
                let after = cur.add(tail.len());
                *after = end_byte;
                after.add(1)
            }
        }
    }
}

/// `{"vin":` followed by a JSON-quoted `vin`, stored inline for ordinary ASCII lengths.
enum Vin {
    Short(u8, [std::mem::MaybeUninit<u8>; 36]),
    Long(Box<[u8]>),
}

impl Vin {
    fn new(vin: &str) -> Self {
        let bytes = vin.as_bytes();
        if bytes.len() <= 27 && crate::simd::is_clean_json_ascii(bytes) {
            let mut short = [std::mem::MaybeUninit::<u8>::uninit(); 36];
            // SAFETY: `VIN_KEY.len() == 7`, `bytes.len() <= 27`, so `8 + bytes.len() + 1 <= 36`.
            unsafe {
                let dst = short.as_mut_ptr().cast::<u8>();
                std::ptr::copy_nonoverlapping(VIN_KEY.as_ptr(), dst, 7);
                *dst.add(7) = b'"';
                crate::simd::copy_short_nonoverlapping(bytes.as_ptr(), dst.add(8), bytes.len());
                *dst.add(8 + bytes.len()) = b'"';
            }
            return Self::Short((bytes.len() + 9) as u8, short);
        }
        let mut prefixed = Vec::with_capacity(VIN_KEY.len() + bytes.len() + 2);
        prefixed.extend_from_slice(VIN_KEY);
        string(&mut prefixed, vin);
        Self::Long(prefixed.into_boxed_slice())
    }

    #[inline]
    fn prefixed(&self) -> &[u8] {
        match self {
            // SAFETY: `Vin::new` initializes the first `*len` bytes of `bytes`.
            Self::Short(len, bytes) => unsafe {
                std::slice::from_raw_parts(bytes.as_ptr().cast::<u8>(), usize::from(*len))
            },
            Self::Long(bytes) => bytes,
        }
    }
}

/// Whether `result` is one the result cache stores, so its id can recur.
fn reusable(result: &DecodeResult<'_>) -> bool {
    result.error_codes == [0] && result.corrected_vin.is_empty()
}

/// The JSON a stream's workers write, once per result id they see: two rows
/// with one id differ only in `vin` ([`NativeBatch::result_ids`]), so a row
/// whose id appeared earlier in its batch, or that its worker remembers from
/// an earlier batch, copies that row's text after the `vin` instead of
/// encoding again. Each worker takes a [`Memo`] for its batch and puts it
/// back after.
#[derive(Default)]
pub(crate) struct Rows {
    memos: Mutex<Vec<Memo>>,
}

/// A worker's text of [`REMEMBERED`] result ids, and a buffer to encode in.
struct Memo {
    table: Box<[Option<(u64, CachedRow)>]>,
    scratch: Vec<u8>,
    last_len: usize,
}

/// Where a batch row's text comes from.
enum Source {
    /// A row of an earlier batch with its id (`text_idx` into `BatchRows::texts`).
    Earlier {
        text_idx: usize,
        rest: usize,
        end: usize,
    },
    /// Encoded by this row, at this span of the batch's text.
    Encoded(Range<usize>),
    /// The same as this earlier row of the batch.
    Repeat(usize),
}

/// A scratch buffer larger than this is not kept for the next batch.
pub(crate) const MAX_SCRATCH: usize = 16 << 20;

fn intern_text(texts: &mut Vec<Arc<Vec<u8>>>, text: &Arc<Vec<u8>>) -> usize {
    if let Some(pos) = texts
        .iter()
        .rposition(|existing| Arc::ptr_eq(existing, text))
    {
        pos
    } else {
        let idx = texts.len();
        texts.push(Arc::clone(text));
        idx
    }
}

impl Rows {
    fn take(&self) -> Memo {
        let pooled = self.memos.lock().unwrap_or_else(|p| p.into_inner()).pop();
        pooled.unwrap_or_else(|| Memo {
            table: (0..REMEMBERED).map(|_| None).collect(),
            scratch: Vec::new(),
            last_len: 0,
        })
    }

    fn put(&self, mut memo: Memo) {
        memo.scratch.clear();
        if memo.scratch.capacity() > MAX_SCRATCH {
            memo.scratch = Vec::new();
        }
        self.memos
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(memo);
    }

    /// Each row of `batch` with its input index; `encode` appends a whole
    /// object, `vin` first. The batch's new text is one allocation of its
    /// own size that its rows share without per-row `Arc` clones.
    pub(crate) fn of(
        &self,
        batch: &NativeBatch<'_, '_>,
        encode: impl Fn(&DecodeResult<'_>, &mut Vec<u8>),
    ) -> BatchRows {
        let ids = batch.result_ids();
        let mut memo = self.take();
        if memo.scratch.capacity() == 0 && memo.last_len > 0 {
            memo.scratch.reserve(memo.last_len);
        }
        // The ids this batch encoded, each with its row.
        let mut here = [(u64::MAX, 0); 64];
        let mut texts: Vec<Arc<Vec<u8>>> = Vec::new();
        let mut sources = Vec::with_capacity(batch.len());
        let mut encoded_any = false;
        for (row, result) in batch.iter().enumerate() {
            let id = ids.get(row).copied();
            let repeat = id.and_then(|id| Some(here[id as usize % 64]).filter(|h| h.0 == id));
            let source = if let Some(earlier) = id.and_then(|id| remembered(&memo.table, id)) {
                let text_idx = intern_text(&mut texts, &earlier.text);
                Source::Earlier {
                    text_idx,
                    rest: earlier.rest,
                    end: earlier.end,
                }
            } else if let Some((_, first)) = repeat {
                Source::Repeat(first)
            } else {
                let start = memo.scratch.len();
                encode(result, &mut memo.scratch);
                if let Some(id) = id {
                    here[id as usize % 64] = (id, row);
                }
                encoded_any = true;
                Source::Encoded(start..memo.scratch.len())
            };
            sources.push(source);
        }
        // Move the scratch buffer directly when slack is low instead of copying
        // the whole batch a second time before `join`.
        let own_idx = if encoded_any {
            let len = memo.scratch.len();
            memo.last_len = len;
            let buf = if memo.scratch.capacity() <= len + len / 4 {
                std::mem::take(&mut memo.scratch)
            } else {
                memo.scratch.clone()
            };
            let idx = texts.len();
            texts.push(Arc::new(buf));
            idx
        } else {
            0
        };
        let mut out: Vec<(usize, RowEntry)> = Vec::with_capacity(batch.len());
        let mut total_bytes = 0usize;
        let mut first_index: Option<usize> = None;
        let mut contiguous = true;
        let rows = batch.input_indices().zip(batch.iter()).zip(sources);
        for (row, ((index, result), source)) in rows.enumerate() {
            match first_index {
                None => first_index = Some(index),
                Some(start) if index != start + row => contiguous = false,
                Some(_) => {}
            }
            let built = match source {
                Source::Earlier {
                    text_idx,
                    rest,
                    end,
                } => RowEntry {
                    vin: Some(Vin::new(&result.vin)),
                    text_idx,
                    start: 0,
                    rest,
                    end,
                },
                Source::Repeat(first) => {
                    let first_entry = &out[first].1;
                    RowEntry {
                        vin: Some(Vin::new(&result.vin)),
                        text_idx: first_entry.text_idx,
                        start: 0,
                        rest: first_entry.rest,
                        end: first_entry.end,
                    }
                }
                Source::Encoded(span) => {
                    let vin_bytes = Vin::new(&result.vin);
                    let rest = span.start + vin_bytes.prefixed().len();
                    debug_assert_eq!(&texts[own_idx][span.start..rest], vin_bytes.prefixed());
                    if let Some(&id) = ids.get(row) {
                        if reusable(result) {
                            memo.table[id as usize % REMEMBERED] = Some((
                                id,
                                CachedRow {
                                    text: Arc::clone(&texts[own_idx]),
                                    rest,
                                    end: span.end,
                                },
                            ));
                        }
                    }
                    RowEntry {
                        vin: None,
                        text_idx: own_idx,
                        start: span.start,
                        rest,
                        end: span.end,
                    }
                }
            };
            total_bytes += built.len() + 1;
            out.push((index, built));
        }
        self.put(memo);
        let row_count = out.len();
        BatchRows {
            texts,
            rows: out,
            total_bytes,
            row_count,
            contiguous_start: contiguous.then_some(first_index).flatten(),
            contiguous_blob: false,
        }
    }
}

/// Append the JSON Lines of `batch` to `out`, each object made by `encode`
/// (`vin` first) and ended by a newline. A row whose id appeared earlier in
/// the batch is `{"vin":`, its own `vin`, then that row's text after its
/// `vin`, with no encoding. Ids are not remembered across batches: on sorted
/// input that measured 13% slower than within a batch alone.
pub(crate) fn lines_into(
    batch: &NativeBatch<'_, '_>,
    encode: impl Fn(&DecodeResult<'_>, &mut Vec<u8>),
    out: &mut Vec<u8>,
) {
    let ids = batch.result_ids();
    // Each id this batch encoded, with its text after the `vin`.
    let mut here = [(u64::MAX, 0, 0); 64];
    for (row, result) in batch.iter().enumerate() {
        let Some(&id) = ids.get(row) else {
            encode(result, out);
            out.push(b'\n');
            continue;
        };
        let slot = &mut here[id as usize % 64];
        let vin = Vin::new(&result.vin);
        if slot.0 == id {
            let (rest, end) = (slot.1, slot.2);
            out.extend_from_slice(vin.prefixed());
            out.extend_from_within(rest..end);
        } else {
            let start = out.len();
            encode(result, out);
            let rest = start + vin.prefixed().len();
            debug_assert_eq!(&out[start..rest], vin.prefixed());
            *slot = (id, rest, out.len());
        }
        out.push(b'\n');
    }
}

/// The text `table` remembers for `id`.
fn remembered(table: &[Option<(u64, CachedRow)>], id: u64) -> Option<&CachedRow> {
    match &table[id as usize % REMEMBERED] {
        Some((seen, row)) if *seen == id => Some(row),
        _ => None,
    }
}

/// The rows of `batches`, each with its input index, as a JSON array in
/// input order, or with `lines` as one object per line, each ending in a
/// newline. Every index below the row count must appear exactly once. The
/// decoder pool copies a batch's rows into place, then frees their text.
pub(crate) fn join(mut batches: Vec<BatchRows>, lines: bool) -> String {
    use rayon::prelude::*;

    batches.retain(|b| b.len() > 0);
    let rows = batches.iter().map(BatchRows::len).sum::<usize>();
    if rows == 0 {
        return if lines { String::new() } else { "[]".into() };
    }
    let open = usize::from(!lines);

    // Zero-copy fast path for a single contiguous JSONL blob.
    if batches.len() == 1 && batches[0].contiguous_blob && lines {
        let arc = batches.pop().unwrap().texts.pop().unwrap();
        let out = Arc::try_unwrap(arc).unwrap_or_else(|a| (*a).clone());
        debug_assert!(std::str::from_utf8(&out).is_ok());
        // SAFETY: every row and delimiter is valid UTF-8.
        return unsafe { String::from_utf8_unchecked(out) };
    }

    // Fast path: when input was already sorted or chunks stayed contiguous,
    // sort the ~200 batches by start index and compute batch offsets in
    // O(num_batches) instead of allocating and prefix-summing a per-row table.
    if (batches.len() > 1 || batches[0].contiguous_blob)
        && batches.iter().all(|b| b.contiguous_start.is_some())
    {
        batches.sort_unstable_by_key(|b| b.contiguous_start.unwrap());
        let mut cursor = 0usize;
        let mut tiles = true;
        for b in &batches {
            if b.contiguous_start != Some(cursor) {
                tiles = false;
                break;
            }
            cursor += b.len();
        }
        if tiles && cursor == rows {
            let mut batch_starts = Vec::with_capacity(batches.len());
            let mut len = open;
            for b in &batches {
                batch_starts.push(len);
                len += b.total_bytes;
            }
            let mut out = Vec::<u8>::with_capacity(len);
            let base = Base(out.spare_capacity_mut().as_mut_ptr().cast::<u8>());
            crate::install_batch_work(|| {
                batches
                    .into_par_iter()
                    .zip(batch_starts.into_par_iter())
                    .for_each(|(batch, start_off)| {
                        let mut dst = base.at(start_off);
                        if batch.contiguous_blob {
                            let bytes = batch.texts[0].as_slice();
                            // SAFETY: batches tile `0..rows` with disjoint byte spans
                            // `start_off..start_off + batch.total_bytes` inside `open..len`.
                            unsafe {
                                std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
                            }
                            return;
                        }
                        for (index, row) in &batch.rows {
                            let end = match (lines, *index + 1 == rows) {
                                (true, _) => b'\n',
                                (false, false) => b',',
                                (false, true) => b']',
                            };
                            // SAFETY: batches tile `0..rows` with disjoint byte spans
                            // `start_off..start_off + batch.total_bytes` inside `open..len`.
                            dst = unsafe { row.write_to(&batch.texts, dst, end) };
                        }
                    });
            });
            if !lines {
                out.spare_capacity_mut()[0].write(b'[');
            }
            // SAFETY: every byte in `0..len` was written above.
            unsafe { out.set_len(len) };
            debug_assert!(std::str::from_utf8(&out).is_ok());
            // SAFETY: every row and delimiter is valid UTF-8.
            return unsafe { String::from_utf8_unchecked(out) };
        }
    }

    // General path (unsorted input or single batch): compute exact offset per row.
    let mut at = vec![usize::MAX; rows];
    let mut total_bytes = open;
    for batch in &batches {
        for &(index, ref row) in &batch.rows {
            assert_eq!(at[index], usize::MAX, "input {index} has two rows");
            let row_len = row.len() + 1;
            at[index] = row_len;
            total_bytes += row_len;
        }
    }
    let destination_partitioned = batches.len() > 1 && total_bytes >= rows.saturating_mul(6_000);
    let mut row_map = if destination_partitioned {
        let mut map = vec![(0u32, 0u32); rows];
        for (bi, batch) in batches.iter().enumerate() {
            for (ei, &(index, _)) in batch.rows.iter().enumerate() {
                map[index] = (bi as u32, ei as u32);
            }
        }
        map
    } else {
        Vec::new()
    };
    let mut len = open;
    for offset in &mut at {
        len += std::mem::replace(offset, len);
    }
    let mut out = Vec::<u8>::with_capacity(len);
    let base = Base(out.spare_capacity_mut().as_mut_ptr().cast::<u8>());
    crate::install_batch_work(|| {
        if batches.len() == 1 {
            let batch = &batches[0];
            batch.rows.par_chunks(64).for_each(|chunk| {
                for (index, row) in chunk {
                    let end = match (lines, *index + 1 == rows) {
                        (true, _) => b'\n',
                        (false, false) => b',',
                        (false, true) => b']',
                    };
                    // SAFETY: every index below `rows` has one row (checked above),
                    // so spans tile `open..len` without overlap.
                    let _ = unsafe { row.write_to(&batch.texts, base.at(at[*index]), end) };
                }
            });
        } else if destination_partitioned {
            // Destination-partitioned writes win on large full-JSON rows where
            // scattered writes across gigabyte buffers thrash TLB/DRAM.
            const DST_CHUNK: usize = 2_048;
            row_map
                .par_chunks_mut(DST_CHUNK)
                .enumerate()
                .for_each(|(chunk_idx, chunk)| {
                    let start_index = chunk_idx * DST_CHUNK;
                    let mut dst = base.at(at[start_index]);
                    for (offset, &(bi, ei)) in chunk.iter().enumerate() {
                        if let Some(&(nbi, nei)) = chunk.get(offset + 1) {
                            let next_batch = &batches[nbi as usize];
                            prefetch_row_source(
                                &next_batch.rows[nei as usize].1,
                                &next_batch.texts,
                            );
                        }
                        let index = start_index + offset;
                        let end = match (lines, index + 1 == rows) {
                            (true, _) => b'\n',
                            (false, false) => b',',
                            (false, true) => b']',
                        };
                        let batch = &batches[bi as usize];
                        let row = &batch.rows[ei as usize].1;
                        // SAFETY: `start_index..start_index + chunk.len()` owns a
                        // disjoint contiguous byte span inside `open..len`.
                        dst = unsafe { row.write_to(&batch.texts, dst, end) };
                    }
                });
        } else {
            // Smaller flat-JSON rows prefer sequential source reads per batch.
            batches.into_par_iter().for_each(|batch| {
                for (index, row) in &batch.rows {
                    let end = match (lines, *index + 1 == rows) {
                        (true, _) => b'\n',
                        (false, false) => b',',
                        (false, true) => b']',
                    };
                    // SAFETY: every index below `rows` has one row (checked above),
                    // so spans tile `open..len` without overlap.
                    let _ = unsafe { row.write_to(&batch.texts, base.at(at[*index]), end) };
                }
            });
        }
    });
    if !lines {
        out.spare_capacity_mut()[0].write(b'[');
    }
    // SAFETY: the rows and the opening bracket wrote all of `0..len`.
    unsafe { out.set_len(len) };
    debug_assert!(std::str::from_utf8(&out).is_ok());
    // SAFETY: every row is UTF-8 (a quoted `str`, and a UTF-8 object cut
    // after the ASCII quote that ends its `vin`), as are the framing bytes.
    unsafe { String::from_utf8_unchecked(out) }
}

/// Encoding classification of a JSON batch built for Python, letting the Python
/// binding route pure-ASCII and Latin-1 outputs straight to CPython's
/// `PyUnicode_DecodeASCII` / `PyUnicode_DecodeLatin1` fast paths instead of
/// single-threaded UTF-8 decoding.
#[doc(hidden)]
pub enum JsonEncoding {
    Ascii(String),
    Latin1(Vec<u8>),
    Utf8(String),
}

/// Classify a valid UTF-8 byte slice: `0` = ASCII (`<= 0x7F`), `1` = Latin-1
/// (`<= 0xFF`), `2` = contains code points `> 0xFF`.
pub(crate) fn classify_utf8(bytes: &[u8]) -> u8 {
    crate::simd::classify_utf8(bytes)
}

/// Transcode valid UTF-8 whose code points are all `<= 0xFF` into Latin-1 bytes
/// (`1 byte == 1 code point`), in parallel across the decoder pool.
fn utf8_to_latin1_parallel(text: &str) -> Vec<u8> {
    use rayon::prelude::*;

    let bytes = text.as_bytes();
    const CHUNK: usize = 2 << 20;
    if bytes.len() <= CHUNK {
        let mut out = Vec::with_capacity(bytes.len());
        transcode_latin1_slice(bytes, &mut out);
        return out;
    }
    // Split on UTF-8 codepoint boundaries.
    let mut bounds = Vec::with_capacity(bytes.len() / CHUNK + 2);
    bounds.push(0);
    let mut pos = CHUNK;
    while pos < bytes.len() {
        while pos < bytes.len() && (bytes[pos] & 0xC0) == 0x80 {
            pos += 1;
        }
        if pos < bytes.len() {
            bounds.push(pos);
        }
        pos = pos.saturating_add(CHUNK);
    }
    bounds.push(bytes.len());
    let spans: Vec<&[u8]> = bounds.windows(2).map(|w| &bytes[w[0]..w[1]]).collect();
    let chunks: Vec<Vec<u8>> = crate::install_batch_work(|| {
        spans
            .into_par_iter()
            .map(|slice| {
                let mut part = Vec::with_capacity(slice.len());
                transcode_latin1_slice(slice, &mut part);
                part
            })
            .collect()
    });
    let total: usize = chunks.iter().map(Vec::len).sum();
    let mut starts = Vec::with_capacity(chunks.len());
    let mut cursor = 0usize;
    for chunk in &chunks {
        starts.push(cursor);
        cursor += chunk.len();
    }
    let mut out = Vec::<u8>::with_capacity(total);
    let base = Base(out.spare_capacity_mut().as_mut_ptr().cast::<u8>());
    crate::install_batch_work(|| {
        chunks
            .into_par_iter()
            .zip(starts.into_par_iter())
            .for_each(|(part, start)| {
                // SAFETY: each chunk owns its disjoint slice `start..start + part.len()`.
                unsafe {
                    std::ptr::copy_nonoverlapping(part.as_ptr(), base.at(start), part.len());
                }
            });
    });
    // SAFETY: every byte in `0..total` was written above.
    unsafe { out.set_len(total) };
    out
}

fn transcode_latin1_slice(bytes: &[u8], out: &mut Vec<u8>) {
    // Each Latin-1 output byte is produced from 1 ASCII byte or 2 UTF-8 bytes,
    // so `bytes.len()` is an exact upper bound on output bytes written.
    out.reserve(bytes.len());
    let base_len = out.len();
    let mut written = 0usize;
    let mut i = 0usize;
    // SAFETY: `out.reserve(bytes.len())` guarantees `bytes.len()` writable bytes
    // past `base_len`, and every step advances `i` by at least `written`.
    unsafe {
        let dst = out.as_mut_ptr().add(base_len);
        while i < bytes.len() {
            let run = crate::simd::first_non_ascii(&bytes[i..]);
            if run > 0 {
                std::ptr::copy_nonoverlapping(bytes.as_ptr().add(i), dst.add(written), run);
                written += run;
                i += run;
            }
            if i < bytes.len() {
                let b0 = bytes[i];
                let b1 = bytes[i + 1];
                debug_assert!(b0 == 0xC2 || b0 == 0xC3);
                *dst.add(written) = ((b0 & 0x03) << 6) | (b1 & 0x3F);
                written += 1;
                i += 2;
            }
        }
        out.set_len(base_len + written);
    }
}

impl BatchRows {
    /// Maximum UTF-8 encoding width among the bytes this batch can emit:
    /// `0` = ASCII, `1` = Latin-1, `2` = wider UTF-8. Only inspects the
    /// deduplicated `texts` buffers and any non-inline `Vin::Long` values.
    fn max_encoding_kind(&self) -> u8 {
        let mut kind = 0u8;
        for text in &self.texts {
            kind = kind.max(classify_utf8(text));
            if kind == 2 {
                return 2;
            }
        }
        for (_, row) in &self.rows {
            if let Some(Vin::Long(bytes)) = &row.vin {
                kind = kind.max(classify_utf8(bytes));
                if kind == 2 {
                    return 2;
                }
            }
        }
        kind
    }
}

/// Wrap `text` in [`JsonEncoding`] using its precomputed maximum UTF-8 width.
pub(crate) fn into_json_encoding(text: String, kind: u8) -> JsonEncoding {
    match kind {
        0 => JsonEncoding::Ascii(text),
        1 => JsonEncoding::Latin1(utf8_to_latin1_parallel(&text)),
        _ => JsonEncoding::Utf8(text),
    }
}

/// [`join`] paired with its [`JsonEncoding`] for Python, avoiding an extra pass
/// over the joined output buffer when pure ASCII.
pub(crate) fn join_for_python(batches: Vec<BatchRows>, lines: bool) -> JsonEncoding {
    use rayon::prelude::*;

    let kind = if batches.len() <= 1 {
        batches.first().map_or(0, BatchRows::max_encoding_kind)
    } else {
        crate::install_batch_work(|| {
            batches
                .par_iter()
                .map(BatchRows::max_encoding_kind)
                .reduce(|| 0, u8::max)
        })
    };
    let text = join(batches, lines);
    into_json_encoding(text, kind)
}

/// The start of an output buffer the decoder pool writes rows into.
#[derive(Clone, Copy)]
struct Base(*mut u8);

// SAFETY: threads write through it only to disjoint spans (see `join`).
unsafe impl Send for Base {}
unsafe impl Sync for Base {}

impl Base {
    /// The byte at `offset`, whose span the caller writes alone.
    #[inline]
    fn at(self, offset: usize) -> *mut u8 {
        self.0.wrapping_add(offset)
    }
}

/// Copy 64 non-overlapping bytes from `src` to `dst` in one 4-load, 4-store burst.
///
/// # Safety
/// `src` must be readable for 64 bytes, `dst` must be writable for 64 bytes,
/// and the regions must not overlap.
#[inline(always)]
unsafe fn copy_64_bytes(src: *const u8, dst: *mut u8) {
    #[cfg(target_arch = "aarch64")]
    {
        use std::arch::aarch64::{vld1q_u8, vst1q_u8};
        let a = vld1q_u8(src);
        let b = vld1q_u8(src.add(16));
        let c = vld1q_u8(src.add(32));
        let d = vld1q_u8(src.add(48));
        vst1q_u8(dst, a);
        vst1q_u8(dst.add(16), b);
        vst1q_u8(dst.add(32), c);
        vst1q_u8(dst.add(48), d);
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        let a = std::ptr::read_unaligned(src.cast::<u128>());
        let b = std::ptr::read_unaligned(src.add(16).cast::<u128>());
        let c = std::ptr::read_unaligned(src.add(32).cast::<u128>());
        let d = std::ptr::read_unaligned(src.add(48).cast::<u128>());
        std::ptr::write_unaligned(dst.cast::<u128>(), a);
        std::ptr::write_unaligned(dst.add(16).cast::<u128>(), b);
        std::ptr::write_unaligned(dst.add(32).cast::<u128>(), c);
        std::ptr::write_unaligned(dst.add(48).cast::<u128>(), d);
    }
}

/// Copy `len` non-overlapping bytes from `src` to `dst`, keeping 33..=512 byte
/// JSON template/literal copies inline instead of falling back to libc `memmove`.
///
/// # Safety
/// `src` must be readable for `len` bytes, `dst` must be writable for `len`
/// bytes, and the regions must not overlap.
#[inline]
unsafe fn copy_json_bytes(src: *const u8, dst: *mut u8, len: usize) {
    debug_assert!((src as usize).abs_diff(dst as usize) >= len);
    if len <= 32 {
        crate::simd::copy_short_nonoverlapping(src, dst, len);
    } else if len <= 64 {
        // Overlapping 4x16-byte loads/stores; read all before writing.
        #[cfg(target_arch = "aarch64")]
        {
            use std::arch::aarch64::{vld1q_u8, vst1q_u8};
            let a = vld1q_u8(src);
            let b = vld1q_u8(src.add(16));
            let c = vld1q_u8(src.add(len - 32));
            let d = vld1q_u8(src.add(len - 16));
            vst1q_u8(dst, a);
            vst1q_u8(dst.add(16), b);
            vst1q_u8(dst.add(len - 32), c);
            vst1q_u8(dst.add(len - 16), d);
        }
        #[cfg(not(target_arch = "aarch64"))]
        {
            let a = std::ptr::read_unaligned(src.cast::<u128>());
            let b = std::ptr::read_unaligned(src.add(16).cast::<u128>());
            let c = std::ptr::read_unaligned(src.add(len - 32).cast::<u128>());
            let d = std::ptr::read_unaligned(src.add(len - 16).cast::<u128>());
            std::ptr::write_unaligned(dst.cast::<u128>(), a);
            std::ptr::write_unaligned(dst.add(16).cast::<u128>(), b);
            std::ptr::write_unaligned(dst.add(len - 32).cast::<u128>(), c);
            std::ptr::write_unaligned(dst.add(len - 16).cast::<u128>(), d);
        }
    } else if len <= 512 {
        // 64-byte unrolled loop + overlapping 64-byte tail.
        let mut off = 0usize;
        let body = len - 64;
        while off < body {
            copy_64_bytes(src.add(off), dst.add(off));
            off += 64;
        }
        copy_64_bytes(src.add(body), dst.add(body));
    } else {
        std::ptr::copy_nonoverlapping(src, dst, len);
    }
}

/// Copy `len` non-overlapping bytes from `src` to `dst` using an inline
/// 64-byte unrolled loop + overlapping 64-byte tail for `len >= 64` (falling
/// back to [`copy_json_bytes`] for `< 64`). For `len >= 80`, writes an
/// overlapping 16-byte head to 16-byte-align `dst` for the main store loop.
///
/// # Safety
/// `src` must be readable for `len` bytes, `dst` must be writable for `len`
/// bytes, and the regions must not overlap.
#[inline(always)]
pub(crate) unsafe fn copy_large_json_bytes(src: *const u8, dst: *mut u8, len: usize) {
    debug_assert!((src as usize).abs_diff(dst as usize) >= len);
    if len < 64 {
        copy_json_bytes(src, dst, len);
        return;
    }
    let body = len - 64;
    let mut s = src;
    let mut d = dst;
    let d_end = dst.add(body);
    if len >= 80 {
        let misalign = (dst as usize) & 15;
        if misalign != 0 {
            #[cfg(target_arch = "aarch64")]
            {
                use std::arch::aarch64::*;
                vst1q_u8(dst, vld1q_u8(src));
            }
            #[cfg(not(target_arch = "aarch64"))]
            {
                std::ptr::copy_nonoverlapping(src, dst, 16);
            }
            let skip = 16 - misalign;
            s = src.add(skip);
            d = dst.add(skip);
        }
    }
    if len >= 128 {
        let d_end128 = dst.add(len - 128);
        while d < d_end128 {
            #[cfg(target_arch = "aarch64")]
            std::arch::asm!(
                "prfm pldl1strm, [{p}]",
                p = in(reg) s.wrapping_add(256),
                options(nostack, readonly, preserves_flags),
            );
            copy_64_bytes(s, d);
            copy_64_bytes(s.add(64), d.add(64));
            s = s.add(128);
            d = d.add(128);
        }
        if d < d_end {
            copy_64_bytes(s, d);
        }
    } else if d < d_end {
        copy_64_bytes(s, d);
    }
    copy_64_bytes(src.add(body), d_end);
}

/// Issue a non-faulting L1 read prefetch hint for `ptr`.
///
/// # Safety
/// `ptr` must point within a live allocation (hardware ignores prefetch faults,
/// but callers keep pointer provenance valid).
#[inline(always)]
pub(crate) unsafe fn prefetch_read(ptr: *const u8) {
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

#[inline]
fn prefetch_row_source(row: &RowEntry, texts: &[Arc<Vec<u8>>]) {
    let slice = row.source_bytes(texts);
    if !slice.is_empty() {
        let ptr = slice.as_ptr();
        // SAFETY: `ptr` is valid for `slice.len() > 0` bytes, and `ptr.add(64)`
        // is only issued when `slice.len() > 64`. `prefetch_read` is a read hint.
        unsafe {
            prefetch_read(ptr);
            if slice.len() > 64 {
                prefetch_read(ptr.add(64));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::DecodingItem;
    use crate::tables::{serialize_artifact, Element, VpicData, NULL_I32, NULL_I64};
    use crate::RawResult;
    use std::borrow::Cow;

    fn fixture(name: &str) -> Db {
        let strings = ["", name, "Group\"\\\n日本語", "text\t", "Y\"", "code\\"];
        let mut arena_bytes = Vec::new();
        let mut arena_offsets = vec![0];
        for s in strings {
            arena_bytes.extend_from_slice(s.as_bytes());
            arena_offsets.push(arena_bytes.len() as u32);
        }
        let data = VpicData {
            arena_bytes,
            arena_offsets,
            element: [1, 2, 3, 114, 5000]
                .into_iter()
                .map(|id| Element {
                    id,
                    name: 1,
                    code: 5,
                    groupname: 2,
                    datatype: 3,
                    decode: if id == 3 { 0 } else { 4 },
                    decode_present: true,
                    isprivate: id == 2,
                    weight: 0,
                })
                .collect(),
            wmi: vec![],
            wmi_vinschema: vec![],
            vinschema: vec![],
            pattern: vec![],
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
    }

    fn raw(db: &Db) -> RawResult<'_> {
        RawResult {
            db,
            vin: "\"\\\0\n日本語".into(),
            wmi: "é\t".into(),
            descriptor: "\r\n".into(),
            model_year: Some(-1980),
            error_codes: crate::errors::ErrorCodes::from_codes(&[1, 7, 400]),
            check_digit_valid: false,
            corrected_vin: "\u{2028}".into(),
            items: [114, 5000, -1, 1, 2, 3, 114, 114]
                .into_iter()
                .enumerate()
                .map(|(i, id)| {
                    let mut item = DecodingItem {
                        created_on: if i % 2 == 0 { NULL_I64 } else { i64::MAX },
                        pattern_id: if i % 2 == 0 { NULL_I32 } else { -5 },
                        keys: Cow::Borrowed("key\"\\\0\n"),
                        vin_schema_id: i32::MAX,
                        wmi_id: NULL_I32,
                        element_id: id,
                        attribute_id: Cow::Borrowed("attr\t\r\n\"\\é"),
                        value: Cow::Owned(format!("value {i}\t\r\n\"\\\0\u{001f}日本語")),
                        source: Cow::Borrowed("source\"\\\n"),
                        priority: 0,
                        to_be_qced: i % 2 == 0,
                        source_kind: crate::decode::SourceKind::Other,
                        used_mask: 0,
                    };
                    if matches!(i, 0 | 6 | 7) {
                        item.pattern_id = NULL_I32;
                        item.vin_schema_id = NULL_I32;
                        item.keys = Cow::Borrowed("");
                        item.to_be_qced = false;
                        item.source = Cow::Borrowed("Default");
                        item.source_kind = crate::decode::SourceKind::Default;
                        if i != 6 {
                            item.value = Cow::Borrowed("Not Applicable");
                            item.attribute_id = Cow::Borrowed("0");
                        }
                    }
                    item
                })
                .collect(),
            defaults: None,
        }
    }

    #[test]
    fn encode_raw_flat_into_matches_encode_flat_into_across_diverse_vins() {
        let Some(db) = Db::try_embedded() else {
            eprintln!("skip: artifact not built");
            return;
        };
        let now = 1_767_139_200_000_000;
        let cy = crate::current_year_at(now);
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
                let mut ws = crate::DecodeWorkspace::default();
                let raw = crate::decode_items_with_workspace(db, vin, now, cy, year, &mut ws);
                let mut got = Vec::new();
                encode_raw_flat_into(db, raw, &mut got, &mut ws);

                let full = crate::decode_full(db, vin, now, cy, year);
                let mut want = Vec::new();
                encode_flat_into(db, &full, &mut want);
                assert_eq!(
                    String::from_utf8(got).unwrap(),
                    String::from_utf8(want).unwrap(),
                    "vin={vin:?} year={year:?}"
                );
            }
        }
    }

    #[test]
    fn encode_raw_full_into_matches_encode_into_across_diverse_vins() {
        let Some(db) = Db::try_embedded() else {
            eprintln!("skip: artifact not built");
            return;
        };
        let now = 1_767_139_200_000_000;
        let cy = crate::current_year_at(now);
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
                let mut ws = crate::DecodeWorkspace::default();
                let raw = crate::decode_items_with_workspace(db, vin, now, cy, year, &mut ws);
                let mut got = Vec::new();
                encode_raw_full_into(db, raw, &mut got, &mut ws);

                let full = crate::decode_full(db, vin, now, cy, year);
                let mut want = Vec::new();
                encode_into(db, &full, &mut want);
                assert_eq!(
                    String::from_utf8(got).unwrap(),
                    String::from_utf8(want).unwrap(),
                    "full vin={vin:?} year={year:?}"
                );
            }
        }
        // Also verify duplicate-heavy fallback (> 8 inline duplicates) and fixture escaping.
        let fix = fixture("dup fixture");
        let make_dup_raw = || {
            let mut r = raw(&fix);
            for _ in 0..10 {
                let mut extra = r.items[0].clone();
                extra.element_id = 114;
                extra.value = Cow::Borrowed("dup");
                extra.attribute_id = Cow::Borrowed("");
                extra.source = Cow::Borrowed("Corrections");
                r.items.push(extra);
            }
            r
        };
        let expected = encode(&fix, &make_dup_raw().full());
        let mut ws = crate::DecodeWorkspace::default();
        let mut got = Vec::new();
        encode_raw_full_into(&fix, make_dup_raw(), &mut got, &mut ws);
        assert_eq!(String::from_utf8(got).unwrap(), expected);
    }

    #[test]
    fn word_scan_matches_byte_scan() {
        let mut word = 20260910u64;
        for _ in 0..100_000 {
            word ^= word << 13;
            word ^= word >> 7;
            word ^= word << 17;
            assert_eq!(
                crate::simd::needs_escape_word(word),
                word.to_ne_bytes()
                    .iter()
                    .any(|&b| b < 0x20 || b == b'"' || b == b'\\')
            );
        }
    }

    #[test]
    fn string_writer_preserves_serde_escaping_at_every_word_boundary() {
        for c in (0..=127)
            .map(char::from)
            .chain("é日本語\u{2028}\u{1f600}".chars())
        {
            for position in 0..24 {
                let text = format!("{}{c}日本語tail", "x".repeat(position));
                let mut out = Vec::new();
                string(&mut out, &text);
                assert_eq!(out, serde_json::to_vec(&text).unwrap(), "{text:?}");
            }
        }
    }

    #[test]
    fn escaping_order_filtering_and_nullable_fields_match_serde() {
        let a = fixture("variable\"\\\0\n日本語");
        let b = fixture("a different database");
        // Repeated ids, private/absent elements, sparse ids, control characters,
        // extreme integers and different databases sharing the same element ids.
        for db in [&a, &b, &a] {
            assert_eq!(
                encode(db, &raw(db).full()),
                serde_json::to_string(&raw(db).full()).unwrap()
            );
        }
        let mut empty = raw(&a);
        empty.items.clear();
        empty.error_codes.clear();
        empty.model_year = None;
        let actual = encode(&a, &empty.full());
        assert!(actual.ends_with("\"elements\":[]}"));
        assert!(actual.contains("\"model_year\":null,\"error_codes\":[]"));
    }

    #[test]
    fn full_json_matches_serde_at_a_fixed_clock() {
        let Some(db) = Db::try_embedded() else {
            return;
        };
        let mut vins = db.cover();
        vins.extend(
            [
                "",
                "é",
                "\"\\\0\t\n",
                "1HGCM82633A004352extra",
                "1HGCM82633A004352",
            ]
            .map(String::from),
        );
        vins.push("#".repeat(200));
        for vin in vins {
            for year in [None, Some(1980), Some(2003), Some(2026), Some(0)] {
                let decode = || crate::decode_items(db, &vin, 1_788_739_200_000_000, 2026, year);
                let full = decode().full();
                assert_eq!(
                    encode(db, &full),
                    serde_json::to_string(&full).unwrap(),
                    "{vin:?}, {year:?}"
                );
                assert_eq!(
                    encode_flat(db, &full),
                    serde_json::to_string(&db.flatten(&full)).unwrap(),
                    "flat {vin:?}, {year:?}"
                );
            }
        }
    }

    #[test]
    fn templates_are_shared_safely_across_threads() {
        let db = fixture("a shared database");
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..20 {
                        assert_eq!(
                            encode(&db, &raw(&db).full()),
                            serde_json::to_string(&raw(&db).full()).unwrap()
                        );
                    }
                });
            }
        });
    }

    #[test]
    fn batch_json_preserves_exact_bytes_input_order_and_caller_years() {
        if Db::try_embedded().is_none() {
            return;
        }
        let inputs: Vec<String> = [
            "1HGCM82633A004352",
            "é\"\\\n",
            "1FTFW1ET5DFC10312",
            "1HGCM82633A004352",
            "",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let years = [None, Some(1980), Some(1995), Some(2026)];
        let parts: Vec<_> = inputs
            .iter()
            .enumerate()
            .map(|(i, vin)| crate::decode_json(vin, years.get(i).copied().flatten()))
            .collect();
        assert_eq!(
            crate::decode_batch_json(&inputs, Some(&years)),
            format!("[{}]", parts.join(","))
        );
        assert_eq!(crate::decode_batch_json(&[], None), "[]");
    }

    #[test]
    fn classify_and_transcode_latin1_handles_all_code_points_and_chunk_boundaries() {
        assert_eq!(classify_utf8(b""), 0);
        assert_eq!(classify_utf8(b"1HGCM82633A004352"), 0);
        assert_eq!(classify_utf8("Ü".as_bytes()), 1);
        assert_eq!(classify_utf8("1234567890½".as_bytes()), 1);
        assert_eq!(classify_utf8("hello – world".as_bytes()), 2);
        assert_eq!(classify_utf8("😀".as_bytes()), 2);

        let all_latin1: String = (0u8..=255u8).map(char::from).collect();
        assert_eq!(classify_utf8(all_latin1.as_bytes()), 1);
        let transcoded = utf8_to_latin1_parallel(&all_latin1);
        assert_eq!(transcoded, (0u8..=255u8).collect::<Vec<u8>>());

        // Exercise parallel chunk splitting across a 2-byte UTF-8 boundary (> 2 MiB).
        let mut big = "a".repeat((2 << 20) - 1);
        big.push('Ü');
        big.push_str(&"b".repeat(1024));
        big.push('½');
        assert_eq!(classify_utf8(big.as_bytes()), 1);
        let big_latin1 = utf8_to_latin1_parallel(&big);
        let expected: Vec<u8> = big.chars().map(|c| c as u8).collect();
        assert_eq!(big_latin1, expected);
    }

    #[test]
    fn u64_and_i64_formatters_match_decimal_at_boundaries() {
        let u64_cases = [
            0u64,
            1,
            9,
            10,
            11,
            99,
            100,
            999,
            1000,
            99_999,
            1_767_139_200_000,
            9_999_999_999_999_999,
            10_000_000_000_000_000,
            999_999_999_999_999_999,
            1_000_000_000_000_000_000,
            10_000_000_000_000_000_000,
            u64::MAX,
        ];
        for n in u64_cases {
            let expected = n.to_string();
            let mut w = Vec::new();
            write_u64(&mut w, n);
            assert_eq!(String::from_utf8(w).unwrap(), expected, "write_u64({n})");

            let mut c = Vec::new();
            JsonCursor::new(&mut c).push_u64(n);
            assert_eq!(String::from_utf8(c).unwrap(), expected, "push_u64({n})");
        }
        for n in [i64::MIN, -100, -10, -1, 0, 1, 10, 100, i64::MAX] {
            let expected = n.to_string();
            let mut w = Vec::new();
            write_i64(&mut w, n);
            assert_eq!(String::from_utf8(w).unwrap(), expected, "write_i64({n})");

            let mut c = Vec::new();
            JsonCursor::new(&mut c).push_i64(n);
            assert_eq!(String::from_utf8(c).unwrap(), expected, "push_i64({n})");
        }
    }

    #[test]
    fn copy_json_bytes_preserves_bytes_and_canaries() {
        let src: Vec<u8> = (0..640usize)
            .map(|i| (i as u8).wrapping_mul(37).wrapping_add(13))
            .collect();
        for len in 0..=640 {
            let mut dst = vec![0xCCu8; len + 16];
            // SAFETY: `src` has 640 >= `len` bytes; `dst[8..8 + len]` is writable
            // and disjoint from `src`.
            unsafe {
                copy_json_bytes(src.as_ptr(), dst.as_mut_ptr().add(8), len);
            }
            assert!(dst[..8].iter().all(|&b| b == 0xCC), "len={len} head");
            assert_eq!(&dst[8..8 + len], &src[..len], "len={len} body");
            assert!(dst[8 + len..].iter().all(|&b| b == 0xCC), "len={len} tail");
        }
    }

    #[test]
    fn copy_large_json_bytes_preserves_bytes_and_canaries() {
        let src: Vec<u8> = (0..4096usize)
            .map(|i| (i as u8).wrapping_mul(37).wrapping_add(13))
            .collect();
        for head in [8usize, 16, 26] {
            for len in 0..=4096 {
                let mut dst = vec![0xCCu8; len + head + 8];
                // SAFETY: `src` has 4096 >= `len` bytes; `dst[head..head + len]` is
                // writable and disjoint from `src`.
                unsafe {
                    copy_large_json_bytes(src.as_ptr(), dst.as_mut_ptr().add(head), len);
                }
                assert!(
                    dst[..head].iter().all(|&b| b == 0xCC),
                    "head={head} len={len}"
                );
                assert_eq!(
                    &dst[head..head + len],
                    &src[..len],
                    "head={head} len={len} body"
                );
                assert!(
                    dst[head + len..].iter().all(|&b| b == 0xCC),
                    "head={head} len={len} tail"
                );
            }
        }
    }

    #[test]
    fn count_sink_and_fixed_cursor_match_json_cursor_boundaries() {
        let u64_cases = [
            0u64,
            1,
            9,
            10,
            11,
            99,
            100,
            999,
            1_000,
            9_999,
            10_000,
            999_999_999,
            1_000_000_000,
            9_999_999_999_999_999,
            10_000_000_000_000_000,
            999_999_999_999_999_999,
            1_000_000_000_000_000_000,
            10_000_000_000_000_000_000,
            u64::MAX,
        ];
        for n in u64_cases {
            let mut expected = Vec::new();
            JsonCursor::new(&mut expected).push_u64(n);
            let mut count = CountSink { len: 0 };
            count.push_u64(n);
            assert_eq!(count.len, expected.len(), "count u64({n})");
            let mut fixed_buf = vec![0u8; count.len];
            // SAFETY: `fixed_buf` has exact length `count.len`.
            let mut fixed = unsafe { FixedCursor::new(fixed_buf.as_mut_ptr(), count.len) };
            fixed.push_u64(n);
            assert_eq!(fixed.written(), count.len);
            assert_eq!(fixed_buf, expected, "fixed u64({n})");
        }
        let str_cases = [
            "",
            "1HGCM82633A004352",
            "\"\\\0\x01\x08\x0c\n\r\t\x1f",
            "éÜ½",
            "日本語\u{2028}\u{1f600}",
            "mixed \"quote\" \\slash\\ \t\n é 😀",
        ];
        for s in str_cases {
            let mut expected = Vec::new();
            JsonCursor::new(&mut expected).push_string(s);
            let mut count = CountSink { len: 0 };
            count.push_string(s);
            assert_eq!(count.len, expected.len(), "count str({s:?})");
            let mut fixed_buf = vec![0u8; count.len];
            // SAFETY: `fixed_buf` has exact length `count.len`.
            let mut fixed = unsafe { FixedCursor::new(fixed_buf.as_mut_ptr(), count.len) };
            fixed.push_string(s);
            assert_eq!(fixed.written(), count.len);
            assert_eq!(fixed_buf, expected, "fixed str({s:?})");
        }
    }

    #[test]
    fn count_raw_full_matches_count_sink_byte_for_byte() {
        let Some(db) = Db::try_embedded() else {
            eprintln!("skip: artifact not built");
            return;
        };
        let now = 1_767_139_200_000_000;
        let cy = crate::current_year_at(now);
        // Clean, invalid, escaped/unicode, all-default/empty, and built-in cover VINs.
        let mut vins: Vec<String> = [
            "1HGCM82633A004352",
            "SAL00000000000000",
            "ZZZCM82633A004352",
            "5UXWX7C5XBA123456",
            "1FTFW1ET5DFC10312",
            "JH4KA8260MC000000",
            "SCFAAAAA7BA111111",
            "1HGCM82633A00435é",
            "\"\\\0\t\r\n日本語😀",
            "",
            "11111111111111111",
            "00000000000000000",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        vins.extend(db.cover());

        for vin in &vins {
            for year in [None, Some(1980), Some(2003), Some(2028)] {
                let mut ws1 = crate::DecodeWorkspace::default();
                let mut ws2 = crate::DecodeWorkspace::default();
                let raw_fast = crate::decode_items_with_workspace(db, vin, now, cy, year, &mut ws1);
                let raw_ref = crate::decode_items_with_workspace(db, vin, now, cy, year, &mut ws2);
                let fast_len = count_raw_full(db, raw_fast, &mut ws1);
                let mut sink = CountSink { len: 0 };
                encode_raw_full_into_sink(db, raw_ref, &mut sink, &mut ws2);
                assert_eq!(
                    fast_len, sink.len,
                    "count_raw_full mismatch vin={vin:?} year={year:?}"
                );
            }
        }

        // Also verify fixture with escaping, multi-valued/duplicate items (> 8 inline dups),
        // empty items (0 elements), and non-embedded ElementJsonLen path.
        let fix = fixture("count fixture\"\\\n");
        let fix_lens = build_element_json_lens(&fix);
        assert!(fix_lens.is_some());
        let make_dup_raw = || {
            let mut r = raw(&fix);
            for i in 0..10 {
                let mut extra = r.items[0].clone();
                extra.element_id = 114;
                extra.value = Cow::Owned(format!("dup-{i}\t\"\\日本語"));
                extra.attribute_id = Cow::Borrowed("");
                extra.source = Cow::Borrowed("Corrections");
                r.items.push(extra);
            }
            r
        };
        let mut ws1 = crate::DecodeWorkspace::default();
        let mut ws2 = crate::DecodeWorkspace::default();
        let got_dup = count_raw_full_with_lens(&fix, make_dup_raw(), fix_lens.as_deref(), &mut ws1);
        let mut sink_dup = CountSink { len: 0 };
        encode_raw_full_into_sink(&fix, make_dup_raw(), &mut sink_dup, &mut ws2);
        assert_eq!(got_dup, sink_dup.len, "multi-valued/dup fixture mismatch");

        let mut empty = raw(&fix);
        empty.items.clear();
        empty.error_codes.clear();
        empty.model_year = None;
        let got_empty = count_raw_full_with_lens(&fix, empty, fix_lens.as_deref(), &mut ws1);
        let mut empty_ref = raw(&fix);
        empty_ref.items.clear();
        empty_ref.error_codes.clear();
        empty_ref.model_year = None;
        let mut sink_empty = CountSink { len: 0 };
        encode_raw_full_into_sink(&fix, empty_ref, &mut sink_empty, &mut ws2);
        assert_eq!(got_empty, sink_empty.len, "empty fixture mismatch");

        // All-default VIN check: craft a raw result with defaults only and zero items.
        if let Some(defaults_map) = crate::default_elements(db) {
            if let Some((&vt, group)) = defaults_map.iter().next() {
                assert!(group.full_json_lens_ok);
                assert_ne!(group.valid_bits, 0);
                let make_default_only = || crate::RawResult {
                    db,
                    vin: "1HGCM82633A004352".into(),
                    wmi: "1HG".into(),
                    descriptor: "CM8263".into(),
                    model_year: Some(2003),
                    error_codes: crate::errors::ErrorCodes::from_codes(&[0]),
                    check_digit_valid: true,
                    corrected_vin: String::new(),
                    items: Vec::new(),
                    defaults: Some(crate::Defaults {
                        vehicle_type: vt,
                        mask: group.valid_bits,
                        at: 0,
                    }),
                };
                let got_def = count_raw_full(db, make_default_only(), &mut ws1);
                let mut sink_def = CountSink { len: 0 };
                encode_raw_full_into_sink(db, make_default_only(), &mut sink_def, &mut ws2);
                assert_eq!(got_def, sink_def.len, "all-default raw mismatch vt={vt}");
            }
        }

        // Verify fallback when `elem_lens` is `None` still preserves defaults.
        let mut ws1 = crate::DecodeWorkspace::default();
        let mut ws2 = crate::DecodeWorkspace::default();
        let raw_fb =
            crate::decode_items_with_workspace(db, "1HGCM82633A004352", now, cy, None, &mut ws1);
        let raw_fb_ref =
            crate::decode_items_with_workspace(db, "1HGCM82633A004352", now, cy, None, &mut ws2);
        let fb_len = count_raw_full_with_lens(db, raw_fb, None, &mut ws1);
        let mut sink_fb = CountSink { len: 0 };
        encode_raw_full_into_sink(db, raw_fb_ref, &mut sink_fb, &mut ws2);
        assert_eq!(fb_len, sink_fb.len, "None elem_lens fallback mismatch");
    }

    #[test]
    fn encode_batch_full_two_pass_matches_single_pass_join() {
        let Some(db) = Db::try_embedded() else {
            eprintln!("skip: artifact not built");
            return;
        };
        let now = 1_767_139_200_000_000;
        let cy = crate::current_year_at(now);

        let single_pass = |inputs: &[String],
                           years: Option<&[Option<i32>]>,
                           order: Option<&[u32]>,
                           jsonl: bool|
         -> (String, u8) {
            let rows: Vec<(usize, Vec<u8>)> = crate::batch_at(db, inputs, years, now, |i, r| {
                let mut buf = Vec::new();
                let mut ws = crate::DecodeWorkspace::default();
                encode_raw_full_into(db, r, &mut buf, &mut ws);
                (i, buf)
            });
            let _ = (cy, order);
            let batch = BatchRows::from_whole(rows);
            let text = join(vec![batch], jsonl);
            let kind = classify_utf8(text.as_bytes());
            (text, kind)
        };

        // Empty batch.
        for jsonl in [false, true] {
            let empty: [String; 0] = [];
            let (got, kind) = encode_batch_full_two_pass(db, &empty, None, now, None, jsonl, true);
            assert_eq!(got, if jsonl { "" } else { "[]" });
            assert_eq!(kind, 0);
        }

        // Single VINs: valid ASCII, invalid ASCII, Latin-1, wider UTF-8.
        for vin in ["1HGCM82633A004352", "", "1HGCM82633A00435é", "日本語\"\\\n"] {
            let inputs = vec![vin.to_string()];
            for years in [None, Some(&[Some(2003)][..])] {
                for jsonl in [false, true] {
                    let (want, want_kind) = single_pass(&inputs, years, None, jsonl);
                    let (got, got_kind) =
                        encode_batch_full_two_pass(db, &inputs, years, now, None, jsonl, true);
                    assert_eq!(got, want, "single vin={vin:?} jsonl={jsonl}");
                    assert_eq!(got_kind, want_kind, "single kind vin={vin:?} jsonl={jsonl}");
                }
            }
        }

        // Mixed valid, invalid, unicode, escaped, repeating (high-locality) and diverse (low-locality) batches.
        let mut mixed: Vec<String> = [
            "ZZZCM82633A004352",
            "1HGCM82633A004352",
            "é\"\\\n",
            "5UXWX7C5XBA123456",
            "1HGCM82633A004352",
            "",
            "1FTFW1ET5DFC10312",
            "日本語\t\r\n",
            "JH4KA8260MC000000",
            "SCFAAAAA7BA111111",
            "SAL00000000000000",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        mixed.extend(db.cover().into_iter().take(64));

        // Partial years slice intentionally shorter than `mixed.len()`.
        let partial_years: Vec<Option<i32>> = (0..mixed.len() / 2)
            .map(|i| (i % 3 == 0).then_some(1990 + (i as i32 % 35)))
            .collect();
        let sorted_mixed = {
            let mut v = mixed.clone();
            v.sort_by_key(|s| crate::locality_key(s));
            v
        };
        let high_locality: Vec<String> = (0..40)
            .map(|i| {
                if i % 2 == 0 {
                    "1HGCM82633A004352".to_string()
                } else {
                    "1FTFW1ET5DFC10312".to_string()
                }
            })
            .collect();

        for (label, inputs) in [
            ("mixed", &mixed),
            ("sorted_mixed", &sorted_mixed),
            ("high_locality", &high_locality),
        ] {
            let order = crate::locality_order(inputs);
            for years in [None, Some(partial_years.as_slice())] {
                for jsonl in [false, true] {
                    let (want, want_kind) = single_pass(inputs, years, order.as_deref(), jsonl);
                    let (got, got_kind) = encode_batch_full_two_pass(
                        db,
                        inputs,
                        years,
                        now,
                        order.as_deref(),
                        jsonl,
                        true,
                    );
                    assert_eq!(got, want, "label={label} jsonl={jsonl}");
                    assert_eq!(got_kind, want_kind, "kind label={label} jsonl={jsonl}");
                    let (got_no_kind, no_kind) = encode_batch_full_two_pass(
                        db,
                        inputs,
                        years,
                        now,
                        order.as_deref(),
                        jsonl,
                        false,
                    );
                    assert_eq!(got_no_kind, want, "no_kind label={label} jsonl={jsonl}");
                    assert_eq!(no_kind, 0);
                }
            }
        }

        // Also verify `encoding` classification matches single-pass output across
        // ASCII, Latin-1, and wider UTF-8 databases.
        let ascii_only = vec![
            "1HGCM82633A004352".to_string(),
            "SAL00000000000000".to_string(),
        ];
        let (got_ascii, k_ascii) =
            encode_batch_full_two_pass(db, &ascii_only, None, now, None, false, true);
        let (want_ascii, want_k_ascii) = single_pass(&ascii_only, None, None, false);
        assert_eq!(got_ascii, want_ascii);
        assert_eq!(k_ascii, want_k_ascii);

        let latin1_in = vec!["1HGCM82633A00435é".to_string()];
        let (got_latin1, k_latin1) =
            encode_batch_full_two_pass(db, &latin1_in, None, now, None, false, true);
        let (want_latin1, want_k_latin1) = single_pass(&latin1_in, None, None, false);
        assert_eq!(got_latin1, want_latin1);
        assert_eq!(k_latin1, want_k_latin1);

        let utf8_in = vec!["1HGCM82633A00435😀".to_string()];
        let (got_utf8, k_utf8) =
            encode_batch_full_two_pass(db, &utf8_in, None, now, None, false, true);
        let (want_utf8, want_k_utf8) = single_pass(&utf8_in, None, None, false);
        assert_eq!(got_utf8, want_utf8);
        assert_eq!(k_utf8, want_k_utf8);

        // Verify `classify_utf8` tracking in Pass 2 directly reports `1` (Latin-1)
        // and `2` (wider UTF-8) when non-ASCII bytes are emitted (e.g. from archive text).
        let latin1_text = "é";
        assert_eq!(classify_utf8(latin1_text.as_bytes()), 1);
        let utf8_text = "日本語";
        assert_eq!(classify_utf8(utf8_text.as_bytes()), 2);
        // Exercise `into_json_encoding` across all three widths.
        assert!(matches!(
            into_json_encoding("[]".into(), 0),
            JsonEncoding::Ascii(_)
        ));
        assert!(matches!(
            into_json_encoding("[\"é\"]".into(), 1),
            JsonEncoding::Latin1(_)
        ));
        assert!(matches!(
            into_json_encoding("[\"日本語\"]".into(), 2),
            JsonEncoding::Utf8(_)
        ));
    }

    #[test]
    fn join_destination_partitioned_preserves_exact_bytes() {
        let make_row = |tag: u8, pad: usize| -> String {
            let mut s = format!("{{\"vin\":\"V{tag}\",\"p\":\"");
            s.extend(std::iter::repeat_n((b'a' + (tag % 26)) as char, pad));
            s.push_str("\"}");
            s
        };
        let r0 = make_row(0, 6_200);
        let r1 = make_row(1, 6_300);
        let r2 = make_row(2, 6_100);
        let r3 = make_row(3, 6_400);

        let mut buf_a = Vec::new();
        let s2 = buf_a.len();
        buf_a.extend_from_slice(r2.as_bytes());
        let e2 = buf_a.len();
        let s0 = buf_a.len();
        buf_a.extend_from_slice(r0.as_bytes());
        let e0 = buf_a.len();

        let mut buf_b = Vec::new();
        let s3 = buf_b.len();
        buf_b.extend_from_slice(r3.as_bytes());
        let e3 = buf_b.len();
        let s1 = buf_b.len();
        buf_b.extend_from_slice(r1.as_bytes());
        let e1 = buf_b.len();

        // Interleaved unsorted indices across 2 batches with >= 6,000 B/row forces
        // `join` down the `destination_partitioned` prefetch path.
        let batch_a = BatchRows::from_spans(buf_a, vec![(2, s2..e2), (0, s0..e0)]);
        let batch_b = BatchRows::from_spans(buf_b, vec![(3, s3..e3), (1, s1..e1)]);

        let joined = join(vec![batch_a, batch_b], false);
        let expected = format!("[{r0},{r1},{r2},{r3}]");
        assert_eq!(joined, expected);
    }

    #[test]
    fn fixed_cursor_header_and_u64_fast_paths_match_reference() {
        // Verify `push_u64` across 0..=10_005, powers of 10, and u64::MAX.
        let mut buf = vec![0u8; 64];
        for n in (0..=10_005u64).chain([99_999, 1_000_000, 123_456_789_012, u64::MAX]) {
            let mut count = CountSink { len: 0 };
            count.push_u64(n);
            // SAFETY: 64 bytes easily holds any u64 decimal representation.
            let mut fixed = unsafe { FixedCursor::new(buf.as_mut_ptr(), buf.len()) };
            fixed.push_u64(n);
            let mut vec_out = Vec::new();
            let mut cursor = JsonCursor::new(&mut vec_out);
            cursor.push_u64(n);
            drop(cursor);
            let expected = n.to_string();
            assert_eq!(count.len, expected.len());
            assert_eq!(
                std::str::from_utf8(&buf[..fixed.written()]).expect("ascii"),
                expected
            );
            assert_eq!(std::str::from_utf8(&vec_out).expect("ascii"), expected);
        }

        // Verify `FixedCursor::write_header_cursor` matches `JsonCursor` byte-for-byte.
        let cases = [
            (
                "1HGCM82633A004352",
                "1HG",
                "CM826",
                Some(2003),
                &[0][..],
                true,
                "",
            ),
            (
                "1HGCM82633A004352",
                "1HG",
                "CM826",
                None,
                &[1, 4][..],
                false,
                "",
            ),
            (
                "1HGCM82633A004352",
                "1HG",
                "CM826",
                Some(-5),
                &[][..],
                false,
                "1HGCM82633A004352",
            ),
            (
                "1HGCM82633A004352",
                "1HG",
                "CM826",
                Some(2003),
                &[5][..],
                true,
                "1HGCM82633A00435X",
            ),
            (
                "1HGCM\"2633A004352",
                "1HG",
                "CM\"26",
                Some(2026),
                &[0][..],
                true,
                "",
            ),
            ("1HGCM826", "1HG", "CM826", Some(1999), &[0][..], true, ""),
        ];
        let mut hbuf = vec![0u8; 512];
        for (vin, wmi, desc, year, errs, valid, corr) in cases {
            let mut expected = Vec::new();
            let mut jc = JsonCursor::new(&mut expected);
            jc.write_header_cursor(vin, wmi, desc, year, errs, valid, corr);
            drop(jc);

            let mut count = CountSink { len: 0 };
            count.write_header_cursor(vin, wmi, desc, year, errs, valid, corr);
            assert_eq!(count.len, expected.len());

            // SAFETY: 512 bytes holds every test header.
            let mut fc = unsafe { FixedCursor::new(hbuf.as_mut_ptr(), hbuf.len()) };
            fc.write_header_cursor(vin, wmi, desc, year, errs, valid, corr);
            assert_eq!(
                std::str::from_utf8(&hbuf[..fc.written()]).expect("utf8"),
                std::str::from_utf8(&expected).expect("utf8")
            );
        }
    }
}
