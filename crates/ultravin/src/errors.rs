//! Error-code accumulation and the suggested-VIN / error-bytes machinery.
//!
//! Ports `vpic.spvindecode_errorcode` (codes 2/3/4/5/6/14, corrected VIN, error
//! bytes, unused positions) plus the `spvindecode_core` error assembly that
//! layers on codes 0/1/6/7/8/9/10/11/12/400 and builds AdditionalDecodingInfo
//! (element 156). Every intentional bug is preserved (see comments).

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use crate::checkdigit::{check_digit_v1, check_digit_with_flag, is_default_char, is_my_char};
use crate::db::Db;
use crate::decode::CoreResult;
#[cfg(test)]
use crate::tables::ArchivedWmi;
use crate::tables::NULL_I32;

/// The "possible values" payload for element 144, in the reference's order.
///
/// vPIC ships SQL Server, whose database collation is
/// `SQL_Latin1_General_CP1_CI_AS` (verified from `RESTORE HEADERONLY` on
/// VPICList_lite_2026_06.bak). Under it `_` sorts *before* the digits, so the
/// reference emits `(6:_123456789)`. A `BTreeSet` iterates in codepoint order
/// and puts `_` last, which is what ultravin did and is wrong.
///
/// The characters vPIC actually uses here are exactly `_|0-9A-Z`, and over that
/// closed alphabet this key reproduces SQL Server's order exactly. It is not a
/// general implementation of that collation: a non-ASCII letter would sort with
/// the punctuation here and after `Z` in the real thing. `|` never reaches this
/// payload — it only ever occupies VIN position 9, which is skipped before the
/// charset is consulted — so `_` is the only non-alphanumeric that arrives.
#[derive(Debug, Default, Clone)]
pub(crate) struct ValidChars {
    ascii: u128,
    other: std::collections::BTreeSet<char>,
}

impl ValidChars {
    fn insert(&mut self, c: char) {
        if c.is_ascii() {
            self.ascii |= 1 << (c as u32);
        } else {
            self.other.insert(c);
        }
    }

    /// Renders in the reference's order — the only way to turn this into a
    /// string. Deliberately not `Deref`, and the inner set is private: a caller
    /// that could reach `.iter()` would get codepoint order, which is the bug
    /// this type exists to make unrepresentable.
    fn rendered(&self) -> String {
        const ALNUM_MASK: u128 = {
            let mut mask = 0u128;
            let mut b = b'0';
            while b <= b'9' {
                mask |= 1u128 << b;
                b += 1;
            }
            let mut b = b'A';
            while b <= b'Z' {
                mask |= 1u128 << b;
                b += 1;
            }
            let mut b = b'a';
            while b <= b'z' {
                mask |= 1u128 << b;
                b += 1;
            }
            mask
        };
        let mut out = String::with_capacity(self.ascii.count_ones() as usize + self.other.len());
        let mut bits = self.ascii & !ALNUM_MASK;
        while bits != 0 {
            let b = bits.trailing_zeros() as u8;
            bits &= bits - 1;
            out.push(char::from(b));
        }
        for &c in &self.other {
            out.push(c);
        }
        let mut bits = self.ascii & ALNUM_MASK;
        while bits != 0 {
            let b = bits.trailing_zeros() as u8;
            bits &= bits - 1;
            out.push(char::from(b));
        }
        out
    }

    #[cfg(test)]
    fn contains(&self, c: char) -> bool {
        if c.is_ascii() {
            self.ascii & (1 << (c as u32)) != 0
        } else {
            self.other.contains(&c)
        }
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.ascii == 0 && self.other.is_empty()
    }
}

const fn id_bitmask<const N: usize>(ids: [u8; N]) -> u128 {
    let mut mask = 0u128;
    let mut i = 0;
    while i < N {
        mask |= 1u128 << ids[i];
        i += 1;
    }
    mask
}

/// element-5 attribute ids that flag an off-road PIN (code 10).
const OFF_ROAD_MASK: u128 = id_bitmask([69, 84, 86, 88, 97, 105, 113, 124, 126, 127]);

/// element-5 attribute ids that flag an incomplete vehicle (156 warning).
const INCOMPLETE_MASK: u128 = id_bitmask([
    62, 63, 64, 65, 67, 70, 71, 72, 74, 75, 76, 77, 78, 107, 112, 116,
]);

#[inline]
fn parse_elem5_id(s: &str) -> Option<u8> {
    let b = s.as_bytes();
    match b.len() {
        2 => {
            let d0 = b[0].wrapping_sub(b'0');
            let d1 = b[1].wrapping_sub(b'0');
            if (1..=9).contains(&d0) && d1 < 10 {
                Some(d0 * 10 + d1)
            } else {
                None
            }
        }
        3 if b[0] == b'1' => {
            let d1 = b[1].wrapping_sub(b'0');
            let d2 = b[2].wrapping_sub(b'0');
            if d1 < 10 && d2 < 10 {
                let v = 100 + d1 * 10 + d2;
                (v < 128).then_some(v)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// `vpic.errorcode.additionalerrortext` for id 4 (verbatim).
const ADDL_ERR_4: &str = "In the Possible values section, the Numeric value before the : indicates the position in error and the values after the : indicate the possible values that are allowed in this position.";
/// `vpic.errorcode.additionalerrortext` for id 5 (verbatim, no trailing period).
const ADDL_ERR_5: &str = "The error positions are indicated by ! in Suggested VIN. In the Possible values section, each pair of parenthesis indicate information about each error position in VIN . The Numeric value before the : indicates the position in error and the values after the : indicate the possible values that are allowed in this position";

/// Computed error state for one decode pass.
#[derive(Debug, PartialEq, Eq)]
pub struct ErrorState {
    /// Sorted error codes packed as a `u16` bitmask (bits `0..=14` -> `0..=14`, bit `15` -> `400`).
    pub(crate) codes: ErrorCodes,
    /// element 142 (suggested/corrected VIN), after the invalid-char `!` stamp.
    pub corrected_vin: String,
    /// element 144 (error bytes, e.g. `(5:M)`).
    pub error_bytes: String,
    /// element 156 (AdditionalDecodingInfo).
    pub additional_info: Cow<'static, str>,
    pub is_off_road: bool,
    pub is_vin_exception: bool,
    pub check_digit_valid: bool,
}

/// Body-style/start-position context used by both the scan and check digit.
/// Low-volume VINs use their six-character WMI form regardless of the WMI row's
/// vehicle type, so they deliberately suppress the car/light-truck flag.
fn start_context(vin: &str, is_car_mpv_lt: bool) -> (usize, bool) {
    if vin.as_bytes().get(2) == Some(&b'9') {
        (15, false)
    } else if is_car_mpv_lt {
        (13, true)
    } else {
        (14, false)
    }
}

fn class1(c: u8) -> bool {
    is_default_char(c) || c == b'*'
}
fn class_digit(c: u8) -> bool {
    c.is_ascii_digit() || c == b'*'
}
fn class_cd(c: u8) -> bool {
    c.is_ascii_digit() || c == b'X' || c == b'*'
}
fn class_my(c: u8) -> bool {
    is_my_char(c)
}

const VALIDCHARS: &str = "ABCDEFGHJKLMNPRSTUVWXYZ0123456789";

const fn ascii_mask(chars: &str) -> u128 {
    let bytes = chars.as_bytes();
    let mut mask = 0u128;
    let mut i = 0;
    while i < bytes.len() {
        mask |= 1u128 << bytes[i];
        i += 1;
    }
    mask
}

const VALIDCHARS_MASK: u128 = ascii_mask(VALIDCHARS);
const DIGITS_MASK: u128 = ascii_mask("0123456789");

/// Port of `vpic.fValidCharsInRegEx`: the set of `validchars` that match a
/// bracket pattern. No `-`/`^` means a literal char list (brackets stripped).
fn valid_chars_in_regex(s: &str) -> String {
    let up = s.to_ascii_uppercase();
    if !up.contains('-') && !up.contains('^') {
        return up.replace([']', '['], "");
    }
    let bytes = s.as_bytes();
    if bytes.first() == Some(&b'[') && bytes.last() == Some(&b']') && bytes.len() >= 2 {
        if let Some(mask) = range_class_mask(&bytes[1..bytes.len() - 1]) {
            return VALIDCHARS
                .chars()
                .filter(|&c| ((mask >> (c as u32)) & 1) != 0)
                .collect();
        }
    }
    let pattern = format!("^{up}$");
    match regex::Regex::new(&pattern) {
        Ok(re) => VALIDCHARS
            .chars()
            .filter(|c| re.is_match(&c.to_string()))
            .collect(),
        Err(_) => String::new(),
    }
}

/// Port of `vpic.fValidCharsInKey` (strict mode). Returns `(ind, char)` pairs
/// where `ind` is the 1-based index over the key body; `#` expands to 0-9, `*`
/// yields nothing (strict), brackets expand via [`valid_chars_in_regex`].
pub fn valid_chars_in_key(key: &str) -> Vec<(i32, char)> {
    let chars: Vec<char> = key.chars().collect();
    let n = chars.len();
    let mut out: Vec<(i32, char)> = Vec::new();
    let mut inside = false;
    let mut ind: i32 = 0;
    let mut start0 = 0usize;
    let mut i = 0usize;
    while i < n {
        let s = chars[i];
        i += 1; // i is now the 1-based position of s
        if s == '[' && !inside {
            inside = true;
            start0 = i - 1;
            continue;
        }
        if !inside {
            ind += 1;
            match s {
                '#' => {
                    for d in '0'..='9' {
                        out.push((ind, d));
                    }
                }
                '*' => { /* strict mode: nothing */ }
                _ => out.push((ind, s)),
            }
            continue;
        }
        if s == ']' {
            ind += 1;
            let pat: String = chars[start0..i].iter().collect();
            for c in valid_chars_in_regex(&pat).chars() {
                if c != '*' && c != '|' {
                    out.push((ind, c));
                }
            }
            inside = false;
        }
    }
    out
}

/// The correction charset for VIN positions 4..14 (the only ones the helper
/// consults; the public recomputation still returns every position), frozen
/// for lookups: ASCII masks inline and every position's rendering in one
/// string, a few cache lines instead of eleven sets and their separate texts.
pub(crate) struct Charset {
    ascii: [u128; 11],
    /// Non-ASCII members per position; absent when there are none (the norm).
    other: Option<Box<[std::collections::BTreeSet<char>; 11]>>,
    rendered: Box<str>,
    /// Position `i` renders as `rendered[ends[i - 1]..ends[i]]`.
    ends: [u32; 11],
}

impl Charset {
    fn freeze(sets: [ValidChars; 11]) -> Self {
        let mut rendered = String::new();
        let mut ends = [0; 11];
        for (end, set) in ends.iter_mut().zip(&sets) {
            rendered.push_str(&set.rendered());
            *end = rendered.len() as u32;
        }
        let other = sets
            .iter()
            .any(|set| !set.other.is_empty())
            .then(|| Box::new(sets.each_ref().map(|set| set.other.clone())));
        Self {
            ascii: sets.each_ref().map(|set| set.ascii),
            other,
            rendered: rendered.into_boxed_str(),
            ends,
        }
    }

    pub(crate) fn is_empty(&self, i: usize) -> bool {
        self.ascii[i] == 0 && self.other.as_ref().is_none_or(|other| other[i].is_empty())
    }

    fn contains(&self, i: usize, c: char) -> bool {
        if c.is_ascii() {
            self.ascii[i] & (1 << (c as u32)) != 0
        } else {
            self.other
                .as_ref()
                .is_some_and(|other| other[i].contains(&c))
        }
    }

    pub(crate) fn rendered(&self, i: usize) -> &str {
        let start = if i == 0 { 0 } else { self.ends[i - 1] };
        &self.rendered[start as usize..self.ends[i] as usize]
    }
}

pub(crate) struct ValidCharsetCache {
    /// Positional slots parallel to `db.wmis()`; indexed via `db.wmi_row_index`
    /// with zero string hashing or copying.
    slots: Box<[OnceLock<Box<[CharsetInterval]>>]>,
}

struct CharsetInterval {
    start: i64,
    end: i64,
    charset: OnceLock<Option<Box<Charset>>>,
}

impl ValidCharsetCache {
    pub(crate) fn new(db: &Db) -> Self {
        let slots = (0..db.wmis().len()).map(|_| OnceLock::new()).collect();
        Self { slots }
    }

    fn get<'a>(&'a self, db: &Db, wmi: &str, year: i32) -> Option<&'a Charset> {
        let row = db.wmi_any(wmi)?;
        let idx = db.wmi_row_index(row)?;
        self.get_by_row(db, wmi, idx, year)
    }

    fn get_by_row<'a>(&'a self, db: &Db, wmi: &str, idx: usize, year: i32) -> Option<&'a Charset> {
        let intervals = self.slots[idx].get_or_init(|| charset_intervals(db, wmi));
        let year = i64::from(year);
        let interval = intervals.get(intervals.partition_point(|interval| interval.end <= year))?;
        if year < interval.start {
            return None;
        }
        interval
            .charset
            .get_or_init(|| build_charset(db, wmi, interval.start as i32).map(Box::new))
            .as_deref()
    }
}

/// Partition all i32 years at this WMI's archive range changes. The topology is
/// bounded by archive links; reversed ranges contribute no intervals.
fn charset_intervals(db: &Db, wmi: &str) -> Box<[CharsetInterval]> {
    let mut boundaries = vec![i64::from(i32::MIN), i64::from(i32::MAX) + 1];
    for wmiid in db.wmi_ids_for_str(wmi) {
        for row in db.wmi_vinschema_for(wmiid) {
            let start = i64::from(row.yearfrom.to_native());
            let end = i64::from(row.yearto_or(2999));
            if start <= end {
                boundaries.push(start);
                boundaries.push(end + 1);
            }
        }
    }
    boundaries.sort_unstable();
    boundaries.dedup();
    boundaries
        .windows(2)
        .map(|bounds| CharsetInterval {
            start: bounds[0],
            end: bounds[1],
            charset: OnceLock::new(),
        })
        .collect()
}

/// The distinct pattern keys covering `wmi` in `year` — the cursor body of
/// `vpic.fExtractValidCharsPerWmiYear`.
fn charset_keys(db: &Db, wmi: &str, year: i32) -> BTreeSet<String> {
    let mut keys: BTreeSet<String> = BTreeSet::new();
    for wmiid in db.wmi_ids_for_str(wmi) {
        for wvs in db.wmi_vinschema_for(wmiid) {
            if year < wvs.yearfrom.to_native() || year > wvs.yearto_or(2999) {
                continue;
            }
            for p in db.patterns_for(wvs.vinschemaid.to_native()) {
                keys.insert(db.s(p.keys.to_native()).to_string());
            }
        }
    }
    keys
}

/// [`valid_charset`] as plain data: VIN position -> allowed chars, ascending.
///
/// The shipped `vpic.WMIYearValidChars` table is a stale snapshot of this same
/// function, so `ultravin-build --stale-cache-report` diffs a dump's cache
/// against this. Not on the decode path; no memo.
pub fn recompute_valid_chars(db: &Db, wmi: &str, year: i32) -> BTreeMap<i32, BTreeSet<char>> {
    let mut map: BTreeMap<i32, BTreeSet<char>> = BTreeMap::new();
    for key in &charset_keys(db, wmi, year) {
        for (kpos, c) in valid_chars_in_key(key) {
            map.entry(kpos + 3).or_default().insert(c);
        }
    }
    map
}

/// Fold one pattern key directly into `map` without allocating per-key strings
/// or compiling regexes for standard alphanumeric bracket ranges.
fn add_key_to_charset(key: &str, map: &mut [ValidChars; 11], any: &mut bool) {
    if !key.is_ascii() {
        for (kpos, c) in valid_chars_in_key(key) {
            *any = true;
            if let Some(chars) = map.get_mut((kpos - 1) as usize) {
                chars.insert(c);
            }
        }
        return;
    }
    let bytes = key.as_bytes();
    let mut i = 0usize;
    let mut ind = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            let Some(rel) = memchr::memchr(b']', &bytes[i + 1..]) else {
                break;
            };
            let open = i;
            let close = i + 1 + rel;
            let body = &bytes[open + 1..close];
            ind += 1;
            i = close + 1;
            if !body.contains(&b'-') && !body.contains(&b'^') {
                for &b in body {
                    let u = b.to_ascii_uppercase();
                    if !matches!(u, b'[' | b']' | b'*' | b'|') {
                        *any = true;
                        if ind <= 11 {
                            map[ind - 1].ascii |= 1u128 << u;
                        }
                    }
                }
            } else if let Some(mask) = range_class_mask(body) {
                let m = mask & VALIDCHARS_MASK;
                if m != 0 {
                    *any = true;
                    if ind <= 11 {
                        map[ind - 1].ascii |= m;
                    }
                }
            } else {
                for c in valid_chars_in_regex(&key[open..=close]).chars() {
                    if c != '*' && c != '|' {
                        *any = true;
                        if ind <= 11 {
                            map[ind - 1].insert(c);
                        }
                    }
                }
            }
        } else {
            let b = bytes[i];
            i += 1;
            ind += 1;
            match b {
                b'#' => {
                    *any = true;
                    if ind <= 11 {
                        map[ind - 1].ascii |= DIGITS_MASK;
                    }
                }
                b'*' => {}
                _ => {
                    *any = true;
                    if ind <= 11 {
                        map[ind - 1].ascii |= 1u128 << b;
                    }
                }
            }
        }
    }
}

/// Port of `vpic.fExtractValidCharsPerWmiYear`, byte-equal to that function:
/// VIN-position -> allowed chars, where the VIN position is the key index + 3.
/// Empty when `model_year` is `None`. The stored proc prefers the derived
/// `WMIYearValidChars` cache and only calls the function on an empty cell, and
/// the shipped cache is stale for ~2% of (wmi, year) cells — see
/// `docs/KNOWN_DEVIATIONS.md` and the `--stale-cache-report` scan.
fn build_charset(db: &Db, wmi: &str, year: i32) -> Option<Charset> {
    let mut map: [ValidChars; 11] = std::array::from_fn(|_| ValidChars::default());
    let mut any = false;
    let mut seen_schemas = crate::hash::IntSet::default();
    let mut seen_keys = crate::hash::IntSet::default();
    for wmiid in db.wmi_ids_for_str(wmi) {
        for wvs in db.wmi_vinschema_for(wmiid) {
            if year < wvs.yearfrom.to_native() || year > wvs.yearto_or(2999) {
                continue;
            }
            let sid = wvs.vinschemaid.to_native();
            if !seen_schemas.insert(sid) {
                continue;
            }
            for p in db.patterns_for(sid) {
                let key_id = p.keys.to_native();
                if seen_keys.insert(key_id) {
                    add_key_to_charset(db.s(key_id), &mut map, &mut any);
                }
            }
        }
    }
    any.then(|| Charset::freeze(map))
}

pub(crate) fn valid_charset<'a>(
    db: &'a Db,
    wmi: &str,
    model_year: Option<i32>,
) -> Option<&'a Charset> {
    let year = model_year?;
    db.valid_charset_cache().get(db, wmi, year)
}

pub(crate) fn valid_charset_by_row<'a>(
    db: &'a Db,
    wmi: &str,
    wmi_row_idx: Option<usize>,
    model_year: Option<i32>,
) -> Option<&'a Charset> {
    let year = model_year?;
    let idx = wmi_row_idx?;
    db.valid_charset_cache().get_by_row(db, wmi, idx, year)
}

/// Zero-allocation check matching `errorcode`'s E1/E2 scan: returns `true` iff
/// at least one position in `4..=min(n, vlen)` (skipping 9 and 10) fails the
/// WMI/year correction charset, guaranteeing ErrorValue <= -100 (code 2/3/4/5).
pub(crate) fn has_charset_error(
    db: &Db,
    vin: &str,
    var_wmi: &str,
    wmi_row_idx: Option<usize>,
    model_year: Option<i32>,
) -> bool {
    let wmi_len = if var_wmi.is_ascii() {
        var_wmi.len()
    } else {
        var_wmi.chars().count()
    };
    if wmi_len < 3 {
        return false;
    }
    let Some(chars) = valid_charset_by_row(db, var_wmi, wmi_row_idx, model_year) else {
        return false;
    };
    let vin_ascii = vin.is_ascii();
    let vbytes = vin.as_bytes();
    let vin_chars = (!vin_ascii).then(|| VinChars::new(vin));
    let vlen = if vin_ascii {
        vbytes.len() as i32
    } else {
        vin_chars
            .as_ref()
            .expect("initialized for non-ASCII")
            .as_slice()
            .len() as i32
    };
    let n: i32 = if wmi_len == 6 { 11 } else { 14 };
    let mut i = 3i32;
    while i < n && i < vlen {
        i += 1;
        if i == 9 || i == 10 {
            continue;
        }
        let slot = (i - 4) as usize;
        if slot < 11 && !chars.is_empty(slot) {
            let var_c = if vin_ascii {
                char::from(vbytes[(i - 1) as usize])
            } else {
                vin_chars
                    .as_ref()
                    .expect("initialized for non-ASCII")
                    .as_slice()[(i - 1) as usize]
            };
            if !chars.contains(slot, var_c) {
                return true;
            }
        }
    }
    false
}

/// `substring(vin,1,pos-1) || rep || substring(vin, pos+1, 17-pos)`.
fn build_replace(vb: &[char], pos: i32, rep: &str) -> String {
    let p = pos as usize;
    let mut out = String::with_capacity(17 + rep.len());
    out.extend(vb.iter().take(p.saturating_sub(1)));
    out.push_str(rep);
    out.extend(vb.iter().skip(p).take((17 - pos).max(0) as usize));
    out
}

/// VIN characters without a heap allocation for the supported 17-character case.
/// Longer malformed inputs retain the complete character sequence in the fallback.
enum VinChars {
    Stack { chars: [char; 17], len: usize },
    Owned(Vec<char>),
}

impl VinChars {
    fn new(vin: &str) -> Self {
        let bytes = vin.as_bytes();
        if bytes.len() <= 17 && vin.is_ascii() {
            let mut chars = ['\0'; 17];
            for (dst, &b) in chars.iter_mut().zip(bytes) {
                *dst = char::from(b);
            }
            return Self::Stack {
                chars,
                len: bytes.len(),
            };
        }
        let mut input = vin.chars();
        let mut chars = ['\0'; 17];
        let mut len = 0;
        while len < chars.len() {
            let Some(value) = input.next() else {
                return Self::Stack { chars, len };
            };
            chars[len] = value;
            len += 1;
        }
        let Some(next) = input.next() else {
            return Self::Stack { chars, len };
        };
        let mut owned = Vec::with_capacity(18 + input.size_hint().0);
        owned.extend_from_slice(&chars);
        owned.push(next);
        owned.extend(input);
        Self::Owned(owned)
    }

    fn as_slice(&self) -> &[char] {
        match self {
            Self::Stack { chars, len } => &chars[..*len],
            Self::Owned(chars) => chars,
        }
    }
}

/// Positions 4 through 14 contribute at most eleven characters.
struct CorrectedChars {
    chars: [char; 11],
    len: usize,
}

impl CorrectedChars {
    fn new() -> Self {
        Self {
            chars: ['\0'; 11],
            len: 0,
        }
    }

    fn push(&mut self, value: char) {
        debug_assert!(self.len < self.chars.len());
        self.chars[self.len] = value;
        self.len += 1;
    }

    fn iter(&self) -> impl Iterator<Item = char> + '_ {
        self.chars[..self.len].iter().copied()
    }
}

/// Output of the `spvindecode_errorcode` helper.
struct ErrorCodeOut {
    codes: ErrorCodes,
    corrected_vin: String,
    error_bytes: String,
    /// `None` mirrors the SQL OUT param left NULL (no unused positions); bit
    /// `k` stands for position `UNUSED_CHECKED[k]`.
    unused_positions: Option<u8>,
}

fn correction_position_text(position: i32) -> &'static str {
    match position {
        4 => "4",
        5 => "5",
        6 => "6",
        7 => "7",
        8 => "8",
        9 => "9",
        10 => "10",
        11 => "11",
        12 => "12",
        13 => "13",
        14 => "14",
        _ => unreachable!("correction position is bounded to 4..=14"),
    }
}

fn push_replacement(out: &mut String, position: i32, replacements: &str) {
    let position = correction_position_text(position);
    out.reserve(position.len() + replacements.len() + 3);
    out.push('(');
    out.push_str(position);
    out.push(':');
    out.push_str(replacements);
    out.push(')');
}

/// Port of `vpic.spvindecode_errorcode` (E0-E6). `matched_keys` are the
/// non-empty `Keys` of the pass's pattern rows (Source ILIKE '%pattern%').
fn errorcode<'a>(
    db: &Db,
    vin: &str,
    var_wmi: &str,
    wmi_row_idx: Option<usize>,
    model_year: Option<i32>,
    precomputed_used: Option<[bool; 8]>,
    matched_keys: impl Iterator<Item = &'a str>,
) -> ErrorCodeOut {
    let vin_ascii = vin.is_ascii();
    let vbytes = vin.as_bytes();
    let mut vin_chars_opt: Option<VinChars> = None;
    let vlen = if vin_ascii {
        vbytes.len() as i32
    } else {
        let vc = vin_chars_opt.insert(VinChars::new(vin));
        vc.as_slice().len() as i32
    };
    let mut codes = ErrorCodes::default();
    let mut corrected_vin = String::new();
    let mut error_bytes = String::new();
    let mut unused_positions: Option<u8> = None;

    let wmi_len = if var_wmi.is_ascii() {
        var_wmi.len()
    } else {
        var_wmi.chars().count()
    };
    if wmi_len < 3 {
        // 2026_09: spvindecode_errorcode appends code 6 and returns, skipping
        // the charset scan and the unused-position walk.
        codes.insert(6);
        return ErrorCodeOut {
            codes,
            corrected_vin,
            error_bytes,
            unused_positions,
        };
    }

    // E1/E2: scan positions 4..min(n,len) against the correction charset.
    let charset = valid_charset_by_row(db, var_wmi, wmi_row_idx, model_year);
    let n: i32 = if wmi_len == 6 { 11 } else { 14 };
    let mut error_mask = 0u16;
    let mut replacements = String::new();
    let mut cnt_errors = 0;
    let mut last_error_pos = 0i32;
    let mut last_replacements = "";
    let mut i = 3i32;
    while i < n && i < vlen {
        i += 1;
        if i == 9 || i == 10 {
            continue;
        }
        let slot = (i - 4) as usize;
        if let Some(chars) = charset.filter(|chars| slot < 11 && !chars.is_empty(slot)) {
            let var_c = if vin_ascii {
                char::from(vbytes[(i - 1) as usize])
            } else {
                vin_chars_opt
                    .as_ref()
                    .expect("initialized for non-ASCII")
                    .as_slice()[(i - 1) as usize]
            };
            if !chars.contains(slot, var_c) {
                let x = chars.rendered(slot);
                push_replacement(&mut replacements, i, x);
                cnt_errors += 1;
                last_error_pos = i;
                last_replacements = x;
                error_mask |= 1u16 << slot;
            }
        }
    }

    if cnt_errors > 0 {
        let vc = vin_chars_opt.get_or_insert_with(|| VinChars::new(vin));
        let vb = vc.as_slice();
        let compose_corrected = || {
            let mut corrected = CorrectedChars::new();
            let mut j = 3i32;
            while j < n && j < vlen {
                j += 1;
                if j != 9 && j != 10 && (error_mask & (1u16 << (j - 4))) != 0 {
                    corrected.push('!');
                } else {
                    corrected.push(vb[(j - 1) as usize]);
                }
            }
            let mut out = String::with_capacity(17);
            if wmi_len == 3 {
                out.push_str(var_wmi);
                out.extend(corrected.iter());
            } else {
                out.extend(var_wmi.chars().take(3));
                out.extend(corrected.iter());
                out.extend(var_wmi.chars().skip(wmi_len.saturating_sub(3)));
            }
            let len = out.chars().count();
            if (vlen as usize) > len {
                out.extend(vb.iter().skip(len).take(3));
            }
            out
        };

        if cnt_errors == 1 {
            if last_replacements.chars().count() == 1 {
                // E4(a): single candidate -> auto-correct (code 2).
                corrected_vin = build_replace(vb, last_error_pos, last_replacements);
                codes.insert(2);
                error_bytes = replacements;
            } else {
                // E4(b): check digit disambiguates among the candidates.
                let mut good = 0;
                let mut new_repl = String::new();
                let mut corrected1 = String::new();
                for var_c in last_replacements.chars() {
                    let tmp = build_replace(vb, last_error_pos, &var_c.to_string());
                    if let Some(cd) = check_digit_v1(&tmp) {
                        if tmp.chars().nth(8) == Some(cd) {
                            good += 1;
                            new_repl.push(var_c);
                            corrected1 = tmp;
                        }
                    }
                }
                if good == 1 {
                    codes.insert(3);
                    corrected_vin = corrected1;
                    push_replacement(&mut error_bytes, last_error_pos, &new_repl);
                } else {
                    codes.insert(4);
                    corrected_vin = compose_corrected();
                    push_replacement(&mut error_bytes, last_error_pos, last_replacements);
                }
            }
        } else {
            codes.insert(5);
            corrected_vin = compose_corrected();
            error_bytes = replacements;
        }
    }

    // E6 only asks whether the VIN's own character is present at six positions.
    // Keep those membership answers, rather than allocating a set containing
    // every possible character from every matched key.
    let used = match precomputed_used {
        Some(used) => used,
        None if vin_ascii => used_key_positions(vbytes, matched_keys),
        None => used_key_positions(
            vin_chars_opt
                .as_ref()
                .expect("initialized for non-ASCII")
                .as_slice(),
            matched_keys,
        ),
    };
    let ubound = 11.min(vlen);
    let unused = UNUSED_CHECKED
        .iter()
        .enumerate()
        .filter(|&(_, &i)| i <= ubound && !used[(i - 4) as usize])
        .fold(0u8, |mask, (k, _)| mask | 1 << k);
    if unused != 0 {
        codes.insert(14);
        unused_positions = Some(unused);
    }

    ErrorCodeOut {
        codes,
        corrected_vin,
        error_bytes,
        unused_positions,
    }
}

/// Whether the single key character `s` admits VIN character `c`: `#` is any
/// digit, and `*` and `|` admit nothing.
fn literal_allows(s: char, c: char) -> bool {
    match s {
        '#' => c.is_ascii_digit(),
        '*' | '|' => false,
        _ => s == c,
    }
}

/// Whether bracket group `[body]` admits `c`, exactly as E6 filters the
/// [`valid_chars_in_regex`] expansion — without building it.
fn class_allows(body: &str, c: char) -> bool {
    if c == '*' || c == '|' {
        return false;
    }
    let bytes = body.as_bytes();
    if !bytes.iter().any(|&b| b == b'-' || b == b'^') {
        return c != '[' && body.chars().any(|k| k.to_ascii_uppercase() == c);
    }
    // A regex class only ever yields `VALIDCHARS`.
    let Ok(c) = u8::try_from(c) else { return false };
    if !is_default_char(c) {
        return false;
    }
    range_class_allows(bytes, c)
        .unwrap_or_else(|| valid_chars_in_regex(&format!("[{body}]")).contains(char::from(c)))
}

/// The `-` classes the archive holds: single alphanumerics or ascending `X-Y`
/// ranges. `None` for any other shape (a `^`, a stray `-`, punctuation), which
/// keeps the regex.
pub(crate) fn range_class_mask(mut items: &[u8]) -> Option<u128> {
    let mut mask = 0u128;
    while let [lo, rest @ ..] = items {
        let (hi, rest) = match rest {
            [b'-', hi, rest @ ..] => (hi, rest),
            _ => (lo, rest),
        };
        let (lo, hi) = (lo.to_ascii_uppercase(), hi.to_ascii_uppercase());
        if !lo.is_ascii_alphanumeric() || !hi.is_ascii_alphanumeric() || lo > hi {
            return None;
        }
        mask |= ((1u128 << (hi - lo + 1)) - 1) << lo;
        items = rest;
    }
    Some(mask)
}

fn range_class_allows(items: &[u8], c: u8) -> Option<bool> {
    range_class_mask(items).map(|mask| (mask >> c) & 1 != 0)
}

/// The VIN positions E6 reports as unused, in report order.
const UNUSED_CHECKED: [i32; 6] = [4, 5, 6, 7, 8, 11];

/// Comma-joined unused positions. The SQL accumulates " N" and then trims +
/// replaces ' ' with ',', which yields exactly this: every part is a bare
/// decimal, so there is no interior space to convert.
fn unused_positions_text(mask: u8) -> String {
    let mut text = String::new();
    for (k, &i) in UNUSED_CHECKED.iter().enumerate() {
        if mask >> k & 1 != 0 {
            if !text.is_empty() {
                text.push(',');
            }
            text.push_str(correction_position_text(i));
        }
    }
    text
}

trait VinSeq {
    fn char_at(&self, idx: usize) -> char;
    fn has_pos(&self, idx: usize) -> bool;
}

impl VinSeq for [u8] {
    #[inline]
    fn char_at(&self, idx: usize) -> char {
        char::from(self[idx])
    }

    #[inline]
    fn has_pos(&self, idx: usize) -> bool {
        idx < self.len()
    }
}

impl VinSeq for [char] {
    #[inline]
    fn char_at(&self, idx: usize) -> char {
        self[idx]
    }

    #[inline]
    fn has_pos(&self, idx: usize) -> bool {
        idx < self.len()
    }
}

/// Build the bitmask of E6 positions (`4..=8, 11`) present in a VIN of `len`.
#[inline]
fn init_used_remaining(len: usize) -> u8 {
    let mut remaining = 0u8;
    for i in [0, 1, 2, 3, 4, 7] {
        if i + 3 < len {
            remaining |= 1 << i;
        }
    }
    remaining
}

/// Update E6 position coverage for one matched key against `vin`.
#[inline]
fn update_used_key(
    vin: &(impl VinSeq + ?Sized),
    key: &str,
    used_bits: &mut u8,
    remaining: &mut u8,
) {
    // A key cannot cover more positions than its byte length. In
    // particular, common five-position keys cannot fill VIN position 11.
    if key.len() <= remaining.trailing_zeros() as usize {
        return;
    }
    let bytes = key.as_bytes();
    if bytes.is_ascii() {
        let mut pos = 0usize;
        let mut i = 0usize;
        while u32::from(*remaining) >> i != 0 {
            let Some(&b) = bytes.get(pos) else { break };
            let wanted = *remaining >> i & 1 != 0;
            let allowed = if b == b'[' {
                let Some(rel) = memchr::memchr(b']', &bytes[pos + 1..]) else {
                    break;
                };
                let body = &key[pos + 1..pos + 1 + rel];
                pos += rel + 2;
                wanted && class_allows(body, vin.char_at(i + 3))
            } else {
                pos += 1;
                wanted && literal_allows(char::from(b), vin.char_at(i + 3))
            };
            if allowed {
                let bit = 1u8 << i;
                *used_bits |= bit;
                *remaining &= !bit;
            }
            i += 1;
        }
    } else {
        // Walk the key as `fValidCharsInKey` does: index `i` covers VIN
        // position `i + 4`, a `[...]` group (closed by its first `]`) is
        // one index, and an unclosed group ends the key.
        let mut rest = key;
        let mut i = 0;
        while u32::from(*remaining) >> i != 0 {
            let Some(s) = rest.chars().next() else { break };
            let wanted = *remaining >> i & 1 != 0;
            let allowed = if s == '[' {
                let Some(end) = rest.find(']') else { break };
                let body = &rest[1..end];
                rest = &rest[end + 1..];
                wanted && class_allows(body, vin.char_at(i + 3))
            } else {
                rest = &rest[s.len_utf8()..];
                wanted && literal_allows(s, vin.char_at(i + 3))
            };
            if allowed {
                let bit = 1u8 << i;
                *used_bits |= bit;
                *remaining &= !bit;
            }
            i += 1;
        }
    }
}

#[inline(always)]
fn expand_used_bits(bits: u8) -> [bool; 8] {
    [
        bits & 1 != 0,
        bits & 2 != 0,
        bits & 4 != 0,
        bits & 8 != 0,
        bits & 16 != 0,
        bits & 32 != 0,
        bits & 64 != 0,
        bits & 128 != 0,
    ]
}

/// Update E6 key-position coverage for one matched key against an ASCII VIN.
#[inline]
fn update_used_key_ascii(vbytes: &[u8], key: &str, used_bits: &mut u8, remaining: &mut u8) {
    update_used_key(vbytes, key, used_bits, remaining);
}

/// E6 examines VIN positions 4..8 and 11. Stop visiting pattern rows once
/// all of those positions present in this VIN have a matching character.
fn used_key_positions<'a>(
    vin: &(impl VinSeq + ?Sized),
    matched_keys: impl Iterator<Item = &'a str>,
) -> [bool; 8] {
    let mut used_bits = 0u8;
    let mut remaining = 0u8;
    for i in [0, 1, 2, 3, 4, 7] {
        if vin.has_pos(i + 3) {
            remaining |= 1 << i;
        }
    }
    if remaining == 0 {
        return [false; 8];
    }
    for key in matched_keys {
        update_used_key(vin, key, &mut used_bits, &mut remaining);
        if remaining == 0 {
            break;
        }
    }
    expand_used_bits(used_bits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::IntSet;

    #[test]
    fn source_labels_preserve_the_case_insensitive_substring_rule() {
        for source in [
            "Pattern",
            "EngineModelPattern",
            "Formula Pattern",
            "pattern - model",
            "VehType",
            "Manu. Name",
            "Manu. Id",
            "ModelYear",
            "Make",
            "Vehicle Specs",
            "Default",
            "Corrections",
            "Conversion 1: PATTERN",
            "a pAtTeRn suffix",
            "",
            "日本語pattern",
        ] {
            assert_eq!(
                pattern_source(source),
                contains_ci(source, b"pattern"),
                "{source:?}"
            );
        }
    }

    #[test]
    fn compact_valid_chars_preserve_membership_and_render_order() {
        let mut actual = ValidChars::default();
        let mut expected = BTreeSet::new();
        assert!(actual.is_empty());
        for c in "_9Aé|日本\0Z0123\n".chars().chain("é_9".chars()) {
            actual.insert(c);
            expected.insert(c);
            assert!(!actual.is_empty());
            for probe in (0..=127u8).map(char::from).chain("é日本界".chars()) {
                assert_eq!(actual.contains(probe), expected.contains(&probe));
            }
            let mut ordered: Vec<_> = expected.iter().copied().collect();
            ordered.sort_by_key(|c| (c.is_ascii_alphanumeric(), *c));
            assert_eq!(actual.rendered(), ordered.iter().collect::<String>());
        }
    }

    #[test]
    fn frozen_charsets_answer_like_their_sets() {
        let texts = [
            "",
            "_9A",
            "é日",
            "",
            "0123456789",
            "Z|\n",
            "",
            "AB",
            "é",
            "",
            "X",
        ];
        let sets: [ValidChars; 11] = std::array::from_fn(|i| {
            let mut set = ValidChars::default();
            texts[i].chars().for_each(|c| set.insert(c));
            set
        });
        let frozen = Charset::freeze(sets.clone());
        for (i, set) in sets.iter().enumerate() {
            assert_eq!(frozen.is_empty(i), set.is_empty(), "{i}");
            assert_eq!(frozen.rendered(i), set.rendered(), "{i}");
            for probe in (0..=127u8).map(char::from).chain("é日本".chars()) {
                assert_eq!(
                    frozen.contains(i, probe),
                    set.contains(probe),
                    "{i} {probe:?}"
                );
            }
        }
    }

    #[test]
    fn stack_errorcode_buffers_preserve_character_sequences() {
        for vin in [
            "",
            "ABC",
            "1HGCM82633A004352",
            "é日本語abcdefghijkl",
            "é日本語abcdefghijklmnop",
            "a malformed input much longer than seventeen characters",
        ] {
            let expected: Vec<_> = vin.chars().collect();
            let actual = VinChars::new(vin);
            assert_eq!(actual.as_slice(), expected);
            assert_eq!(
                matches!(actual, VinChars::Stack { .. }),
                expected.len() <= 17
            );
        }

        for text in ["", "A", "CM8263A0043", "é日本語ABC"] {
            let mut actual = CorrectedChars::new();
            for value in text.chars() {
                actual.push(value);
            }
            assert_eq!(actual.iter().collect::<String>(), text);
        }
    }

    /// The key walk reproduces the `fValidCharsInKey` expansion for every
    /// distinct pattern key in the archive, at every E6 position.
    #[test]
    fn position_flags_equal_the_expansion_for_every_archive_key() {
        let Some(db) = Db::try_embedded() else { return };
        let keys: BTreeSet<&str> = db
            .patterns()
            .iter()
            .map(|p| db.s(p.keys.to_native()))
            .collect();
        let probes: Vec<char> = (0..=127u8).map(char::from).chain(['é']).collect();
        for key in keys {
            let expansion: IntSet<(i32, char)> = valid_chars_in_key(key).into_iter().collect();
            for &c in &probes {
                let actual = used_key_positions([c; 11].as_slice(), std::iter::once(key));
                for i in [0, 1, 2, 3, 4, 7] {
                    let expected = c != '|' && expansion.contains(&(i as i32 + 1, c));
                    assert_eq!(actual[i], expected, "key {key:?}, char {c:?}, position {i}");
                }
            }
        }
    }

    #[test]
    fn position_flags_equal_the_full_character_set() {
        let key_sets: &[&[&str]] = &[
            &[],
            &[""],
            &["CM82[67]", "CM82[67]", "*****|*A"],
            &["[A-Z][1-9]*", "#", "_______________"],
            &["|", "abc", "é"],
            &["#_]*|A#_", "AB#***|#"],
            &["[", "[ABC", "]_#", "***#***#"],
            &[
                "[1-A-JT]", "[^A-C]", "[C-A]", "[a-c]", "[-A]", "[A-]", "[^]", "[]",
            ],
            &[
                "[A[B]", "*[Z-A]", "[^Z9]", "[0-Z]", "[*|#]", "[ab^]", "[é]", "[\\D]",
            ],
        ];
        for keys in key_sets {
            let expected: IntSet<(i32, char)> = keys
                .iter()
                .flat_map(|key| valid_chars_in_key(key))
                .filter(|(_, c)| *c != '|')
                .collect();
            for vin in [
                "1HGCM82633A004352",
                "ABCZ1Z9|*1X",
                "123abc",
                "123é",
                "1239_]5|A9_",
                "123#*|_]2",
                "123IBQ0Z9AB",
                "123[*|#ab-é",
                "",
            ] {
                let vin: Vec<char> = vin.chars().collect();
                let actual = used_key_positions(vin.as_slice(), keys.iter().copied());
                for i in [0, 1, 2, 3, 4, 7] {
                    let used = actual[i];
                    assert_eq!(
                        used,
                        vin.get(i + 3)
                            .is_some_and(|c| expected.contains(&(i as i32 + 1, *c))),
                        "keys {keys:?}, VIN {vin:?}, position {i}"
                    );
                }
            }
        }
    }

    #[test]
    fn single_pass_ascii_used_key_matches_iter_and_handles_dedup_and_brackets() {
        let key_sets: &[&[&str]] = &[
            &["CM82[67]", "CM82[67]", "CM82633A"],
            &["", "A", "[A-Z][0-9]#**X", "[A-Z][0-9]#**X"],
            &["[*|#ab-é", "CM82[67]"],
        ];
        for keys in key_sets {
            for vin in ["1HGCM82633A004352", "1HGCM82", "1HG", "1HGé82633A004352"] {
                if vin.is_ascii() {
                    let vbytes = vin.as_bytes();
                    let mut used_bits = 0u8;
                    let mut remaining = init_used_remaining(vbytes.len());
                    let mut last_key: (*const u8, usize) = (std::ptr::null(), 0);
                    for &k in *keys {
                        if remaining == 0 {
                            break;
                        }
                        if k.is_empty() {
                            continue;
                        }
                        let tag = (k.as_ptr(), k.len());
                        if tag != last_key {
                            last_key = tag;
                            update_used_key_ascii(vbytes, k, &mut used_bits, &mut remaining);
                        }
                    }
                    assert_eq!(
                        expand_used_bits(used_bits),
                        used_key_positions(vbytes, keys.iter().copied()),
                        "ascii vin={vin:?} keys={keys:?}"
                    );
                } else {
                    let chars: Vec<char> = vin.chars().collect();
                    let expected = used_key_positions(chars.as_slice(), keys.iter().copied());
                    assert_eq!(expected.len(), 8);
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn trunc500(s: &str) -> String {
    let end = if s.len() <= 500 {
        s.len()
    } else {
        s.char_indices().nth(500).map_or(s.len(), |(i, _)| i)
    };
    s[..end].to_string()
}

fn trim_truncate500(mut value: String) -> String {
    let leading = value.len() - value.trim_start().len();
    if leading != 0 {
        value.drain(..leading);
    }
    let trailing_end = value.trim_end().len();
    value.truncate(trailing_end);
    if value.len() > 500 {
        // 500 ASCII bytes are 500 chars; skip decoding them one by one.
        if value.as_bytes()[..500].is_ascii() {
            value.truncate(500);
        } else if let Some((end, _)) = value.char_indices().nth(500) {
            value.truncate(end);
        }
    }
    value
}

fn append_info(info: Option<String>, parts: &[&str]) -> String {
    let mut value = info.unwrap_or_default();
    value.reserve(parts.iter().map(|part| part.len()).sum());
    for part in parts {
        value.push_str(part);
    }
    trim_truncate500(value)
}

/// AdditionalDecodingInfo (156). `info = None` mirrors a SQL NULL.
fn additional_info(
    raw: &ErrorCodes,
    unused_positions: Option<u8>,
    invalid_chars: Option<&str>,
    incomplete: bool,
    conclusive: bool,
) -> String {
    let mut info: Option<String> = None;
    if raw.contains(&4) {
        info = Some(ADDL_ERR_4.to_string());
    }
    if raw.contains(&5) {
        info = Some(ADDL_ERR_5.to_string());
    }
    if raw.contains(&14) {
        // `prev || ' Unused position(s): ' || UnUsedPositions || '. '`; a NULL
        // UnUsedPositions makes the whole concat NULL (no-model code-14 case).
        info = unused_positions.map(|mask| {
            append_info(
                info,
                &[" Unused position(s): ", &unused_positions_text(mask), ". "],
            )
        });
    }
    if let Some(stripped) = invalid_chars {
        info = Some(append_info(
            info,
            &[" Invalid character(s): ", stripped, ". "],
        ));
    }
    if incomplete {
        info = Some(append_info(
            info,
            &[" Incomplete Vehicle Warning - Please be advised that the vehicle may have been altered and may not be an accurate representation of the vehicle in its current condition. "],
        ));
    }
    if !conclusive {
        info = Some(append_info(
            info,
            &[" The Model Year decoded for this VIN may be incorrect. If you know the Model year, please enter it and decode again to get more accurate information. "],
        ));
    }
    info.unwrap_or_default()
}

/// ASCII case-insensitive substring test without allocating — the proc's
/// `Source ILIKE '%pattern%'` gate. `needle` must already be lowercase ASCII.
fn contains_ci(haystack: &str, needle: &[u8]) -> bool {
    let h = haystack.as_bytes();
    if needle.is_empty() {
        return true;
    }
    if h.len() < needle.len() {
        return false;
    }
    h.windows(needle.len())
        .any(|w| w.iter().zip(needle).all(|(a, b)| a.eq_ignore_ascii_case(b)))
}

/// Fixed source labels need no case-insensitive substring scan or PLT `memcmp`.
/// A conversion formula may itself contain "pattern", so dynamic sources retain the scan.
#[inline]
fn pattern_source(source: &str) -> bool {
    use crate::simd::{eq_bytes_18, eq_bytes_7, eq_bytes_9_to_16};
    match source.len() {
        7 => {
            if eq_bytes_7(source, b"Pattern") {
                return true;
            }
            if eq_bytes_7(source, b"Default") || eq_bytes_7(source, b"VehType") {
                return false;
            }
        }
        15 => {
            if eq_bytes_9_to_16(source, b"Formula Pattern")
                || eq_bytes_9_to_16(source, b"pattern - model")
            {
                return true;
            }
        }
        18 => {
            if eq_bytes_18(source, b"EngineModelPattern") {
                return true;
            }
        }
        4 if source.as_bytes() == b"Make" => return false,
        8 if source.as_bytes() == b"Manu. Id" => return false,
        9 if eq_bytes_9_to_16(source, b"ModelYear") => return false,
        10 if eq_bytes_9_to_16(source, b"Manu. Name") => return false,
        11 if eq_bytes_9_to_16(source, b"Corrections") => return false,
        13 if eq_bytes_9_to_16(source, b"Vehicle Specs") => return false,
        _ => {}
    }
    contains_ci(source, b"pattern")
}

/// Codes 0..14 and 400 are the entire error domain produced below.
/// One word preserves uniqueness and numeric order without a tree or Vec allocation.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ErrorCodes(u16);

impl ErrorCodes {
    #[inline(always)]
    pub(crate) fn bits(self) -> u16 {
        self.0
    }

    #[inline(always)]
    pub(crate) fn is_clean_zero(self) -> bool {
        self.0 == 1
    }

    #[cfg(test)]
    pub(crate) fn from_codes(codes: &[i32]) -> Self {
        let mut mask = Self::default();
        for &c in codes {
            mask.insert(c);
        }
        mask
    }

    #[inline]
    pub(crate) fn write_to(self, buf: &mut [i32; 16]) -> &[i32] {
        let mut bits = self.0;
        let mut len = 0usize;
        while bits != 0 {
            let bit = bits.trailing_zeros();
            bits &= bits - 1;
            buf[len] = if bit == 15 { 400 } else { bit as i32 };
            len += 1;
        }
        &buf[..len]
    }

    #[inline]
    pub(crate) fn to_vec(self) -> Vec<i32> {
        let mut out = Vec::with_capacity(self.0.count_ones() as usize);
        let mut bits = self.0;
        while bits != 0 {
            let bit = bits.trailing_zeros();
            bits &= bits - 1;
            out.push(if bit == 15 { 400 } else { bit as i32 });
        }
        out
    }

    fn insert(&mut self, code: i32) {
        debug_assert!((0..=14).contains(&code) || code == 400);
        self.0 |= 1 << if code == 400 { 15 } else { code };
    }

    #[cfg(test)]
    pub(crate) fn clear(&mut self) {
        self.0 = 0;
    }

    pub(crate) fn contains(&self, code: &i32) -> bool {
        self.0 & (1 << if *code == 400 { 15 } else { *code }) != 0
    }

    #[inline(always)]
    pub(crate) fn iter(self) -> ErrorCodesIter {
        ErrorCodesIter(self.0)
    }

    #[inline(always)]
    fn should_insert_clean_zero(&self) -> bool {
        const SPECIAL_OR_14: u16 = (1 << 9) | (1 << 10) | (1 << 12) | (1 << 14);
        (self.0 & !SPECIAL_OR_14) == 0
    }
}

pub(crate) struct ErrorCodesIter(u16);

impl Iterator for ErrorCodesIter {
    type Item = i32;

    #[inline(always)]
    fn next(&mut self) -> Option<i32> {
        if self.0 == 0 {
            return None;
        }
        let bit = self.0.trailing_zeros();
        self.0 &= self.0 - 1;
        Some(if bit == 15 { 400 } else { bit as i32 })
    }
}

/// Compute the full error state for a decode pass (the `spvindecode_core` error
/// assembly C1-C11). `var_wmi`/`model_year`/`error12`/`conclusive` are the
/// pass's inputs.
#[cfg(test)]
pub(crate) fn compute_errors(
    db: &Db,
    vin: &str,
    var_wmi: &str,
    core: &CoreResult,
    model_year: Option<i32>,
    error12: bool,
    conclusive: bool,
) -> ErrorState {
    let any_wmi = db.wmi_any(var_wmi);
    let wmi_row_idx = any_wmi.and_then(|row| db.wmi_row_index(row));
    compute_errors_with_context(
        db,
        vin,
        var_wmi,
        wmi_row_idx,
        core,
        model_year,
        pack_error_flags(
            error12,
            conclusive,
            any_wmi.map(ArchivedWmi::is_car_mpv_lt).unwrap_or(false),
            db.vinexception_checkdigit(vin),
        ),
    )
}

pub(crate) const ERR_FLAG_ERROR12: u8 = 1 << 0;
pub(crate) const ERR_FLAG_CONCLUSIVE: u8 = 1 << 1;
pub(crate) const ERR_FLAG_CAR_MPV_LT: u8 = 1 << 2;
pub(crate) const ERR_FLAG_VIN_EXCEPTION: u8 = 1 << 3;

#[inline(always)]
pub(crate) fn pack_error_flags(
    error12: bool,
    conclusive: bool,
    is_car_mpv_lt: bool,
    is_vin_exception: bool,
) -> u8 {
    u8::from(error12)
        | (u8::from(conclusive) << 1)
        | (u8::from(is_car_mpv_lt) << 2)
        | (u8::from(is_vin_exception) << 3)
}

pub(crate) type DefaultMaskEntry<'a> = (u64, i32, &'a [i32], &'a [u64]);
pub(crate) type CoreScore = (i32, i32, Option<i32>, u64);

pub(crate) struct ScoreInputs<'a> {
    pub(crate) element_weights: &'a [i32],
    pub(crate) mask_entry: Option<DefaultMaskEntry<'a>>,
    pub(crate) caller_year: Option<i32>,
}

#[inline(always)]
pub(crate) fn compute_errors_with_context(
    db: &Db,
    vin: &str,
    var_wmi: &str,
    wmi_row_idx: Option<usize>,
    core: &CoreResult,
    model_year: Option<i32>,
    flags: u8,
) -> ErrorState {
    compute_errors_inner::<false>(db, vin, var_wmi, wmi_row_idx, core, model_year, flags, None).0
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn compute_errors_and_score_with_context(
    db: &Db,
    vin: &str,
    var_wmi: &str,
    wmi_row_idx: Option<usize>,
    core: &CoreResult,
    model_year: Option<i32>,
    flags: u8,
    score_inputs: ScoreInputs<'_>,
) -> (ErrorState, CoreScore) {
    let (state, score) = compute_errors_inner::<true>(
        db,
        vin,
        var_wmi,
        wmi_row_idx,
        core,
        model_year,
        flags,
        Some(score_inputs),
    );
    (state, score.expect("WITH_SCORE always returns score"))
}

#[allow(clippy::too_many_arguments)]
fn compute_errors_inner<const WITH_SCORE: bool>(
    db: &Db,
    vin: &str,
    var_wmi: &str,
    wmi_row_idx: Option<usize>,
    core: &CoreResult,
    model_year: Option<i32>,
    flags: u8,
    score_inputs: Option<ScoreInputs<'_>>,
) -> (ErrorState, Option<CoreScore>) {
    let error12 = (flags & ERR_FLAG_ERROR12) != 0;
    let conclusive = (flags & ERR_FLAG_CONCLUSIVE) != 0;
    let is_car_mpv_lt = (flags & ERR_FLAG_CAR_MPV_LT) != 0;
    let is_vin_exception = (flags & ERR_FLAG_VIN_EXCEPTION) != 0;
    let items = &core.items;
    let mut raw = ErrorCodes::default();
    let mut corrected_vin = String::new();
    let mut error_bytes = String::new();
    let mut unused_positions: Option<u8> = None;

    // Score accumulators (compiled out completely when `WITH_SCORE == false`).
    let mut weighted = crate::hash::ElementSet::default();
    let mut item_weight = 0i32;
    let mut patterns = 0i32;
    let mut seen_year = false;
    let mut score_model_year: Option<i32> = None;
    let mut present = 0u64;
    let (score_weights, score_by_element, score_caller_year) = if WITH_SCORE {
        let si = score_inputs
            .as_ref()
            .expect("WITH_SCORE requires ScoreInputs");
        (
            si.element_weights,
            si.mask_entry.map_or(&[][..], |(_, _, _, by_el)| by_el),
            si.caller_year,
        )
    } else {
        (&[][..], &[][..], None)
    };

    // C1: code 7 (no WMI) / code 8 (no PatternId-bearing item) / else the
    // errorcode helper. Per spvindecode_core L380 the code-8 gate counts EVERY
    // DecodingItem with a non-null PatternId (regular/engine/formula patterns,
    // pattern-model make, propagated conversions, vehicle specs) — not just the
    // regular Pattern matches.
    // Every item-level fact below, gathered in one walk over the items.
    let mut has_pattern = false;
    let mut is_engine_off_road = false;
    let mut is_off_road = false;
    let mut has_incomplete_body = false;
    let mut has_model = false;
    let mut vehicle_type: Option<&str> = None;
    let vbytes = vin.as_bytes();
    let (vin_ascii, vin_ascii_upper, mut remaining) = if core.wmi_found {
        let ascii = vin.is_ascii();
        let upper = ascii && !crate::decode::has_ascii_lowercase(vbytes);
        let rem = if ascii {
            init_used_remaining(vbytes.len())
        } else {
            0
        };
        (ascii, upper, rem)
    } else {
        (false, false, 0)
    };
    let mut used_bits = 0u8;
    let mut last_key: (*const u8, usize) = (std::ptr::null(), 0);
    for it in items {
        has_pattern |= it.pattern_id != NULL_I32;
        if WITH_SCORE {
            let id = it.element_id;
            if let Some(&bits) = usize::try_from(id)
                .ok()
                .and_then(|idx| score_by_element.get(idx))
            {
                present |= bits;
            }
            let val = it.value.as_ref();
            let val_non_empty = !val.is_empty();
            if val_non_empty && weighted.insert(id) {
                if let Some(&w) = score_weights.get(id as usize) {
                    item_weight += w;
                }
            }
            if val_non_empty
                && it.source_kind == crate::decode::SourceKind::Pattern
                && !crate::simd::eq_bytes_14(val, b"Not Applicable")
            {
                patterns += 1;
            }
            if !seen_year && id == 29 {
                seen_year = true;
                score_model_year = crate::resolve::parse_id(val).map(|y| {
                    y + if score_caller_year == Some(y) {
                        10000
                    } else {
                        0
                    }
                });
            }
        }
        if remaining != 0 {
            let is_pat = match it.source_kind {
                crate::decode::SourceKind::Pattern | crate::decode::SourceKind::PatternModel => {
                    true
                }
                crate::decode::SourceKind::Dynamic => pattern_source(it.source.as_ref()),
                _ => false,
            };
            if is_pat {
                if vin_ascii_upper && it.used_mask != crate::decode::USED_MASK_UNKNOWN {
                    let hit = it.used_mask & remaining;
                    used_bits |= hit;
                    remaining &= !hit;
                } else if !it.keys.is_empty() {
                    let k = it.keys.as_ref();
                    let tag = (k.as_ptr(), k.len());
                    if tag != last_key {
                        last_key = tag;
                        update_used_key_ascii(vbytes, k, &mut used_bits, &mut remaining);
                    }
                }
            }
        }
        match it.element_id {
            5 => {
                if let Some(code) = parse_elem5_id(it.attribute_id.as_ref()) {
                    let bit = 1u128 << code;
                    is_engine_off_road |= code == 64;
                    is_off_road |= (OFF_ROAD_MASK & bit) != 0;
                    has_incomplete_body |= (INCOMPLETE_MASK & bit) != 0;
                }
            }
            28 => has_model = true,
            39 if vehicle_type.is_none() => vehicle_type = Some(it.attribute_id.as_ref()),
            _ => {}
        }
    }

    if !core.wmi_found {
        raw.insert(7);
    } else if !has_pattern {
        raw.insert(8);
    } else {
        let ec = if vin_ascii {
            errorcode(
                db,
                vin,
                var_wmi,
                wmi_row_idx,
                model_year,
                Some(expand_used_bits(used_bits)),
                std::iter::empty(),
            )
        } else {
            let matched_keys = items
                .iter()
                .filter(|it| {
                    !it.keys.is_empty()
                        && match it.source_kind {
                            crate::decode::SourceKind::Pattern
                            | crate::decode::SourceKind::PatternModel => true,
                            crate::decode::SourceKind::Dynamic => {
                                pattern_source(it.source.as_ref())
                            }
                            _ => false,
                        }
                })
                .map(|it| it.keys.as_ref());
            errorcode(
                db,
                vin,
                var_wmi,
                wmi_row_idx,
                model_year,
                None,
                matched_keys,
            )
        };
        raw.0 |= ec.codes.0;
        corrected_vin = ec.corrected_vin;
        error_bytes = ec.error_bytes;
        unused_positions = ec.unused_positions;
    }

    // C2: glider (9), off-road (10), missing model year (11).
    if is_engine_off_road {
        raw.insert(9);
    }
    if is_off_road {
        raw.insert(10);
    }
    if model_year.is_none() {
        raw.insert(11);
    }

    let (start_pos, is_car_mpv_lt) = start_context(vin, is_car_mpv_lt);

    // C5 + C7 fast path: on a 17-byte VIN whose NEON/SSSE3 weighted sum
    // succeeds, every character passes its C5 class check (once we confirm the
    // WMI-dependent positions 12/13 and check-digit slot 9) and we compute C7
    // from the same sum without running the scalar C5 loop.
    let vb = vin.as_bytes();
    let vlen = vb.len();
    let mut invalid_chars = String::new();
    let mut check_digit_valid = false;
    let fused_sum = <&[u8; 17]>::try_from(vb).ok().and_then(|b_arr| {
        let pos12_13_ok = b_arr[2] == b'9'
            || (b_arr[13].is_ascii_digit() && (!is_car_mpv_lt || b_arr[12].is_ascii_digit()));
        let pos9_ok = is_off_road || is_vin_exception || class_cd(b_arr[8]);
        if pos12_13_ok && pos9_ok {
            crate::simd::vin_weighted_sum_17(b_arr).map(|sum| (b_arr[8], sum))
        } else {
            None
        }
    });
    if let Some((cd_byte, sum)) = fused_sum {
        let rem = (sum % 11) as u8;
        let calc = if rem == 10 { b'X' } else { b'0' + rem };
        check_digit_valid = cd_byte == calc;
        if !check_digit_valid && !is_vin_exception {
            raw.insert(1);
        }
        if error12 {
            raw.insert(12);
        }
    } else {
        // C5: invalid-char scan; stamps `!` into the corrected VIN AFTER the helper.
        let mut invalid_chars_buf = String::new();
        let mut stamped: Option<Vec<char>> = None;
        let mut j = 0usize;
        while j < vlen {
            j += 1;
            if j == 9 && (is_off_road || is_vin_exception) {
                continue;
            }
            let c = vb[j - 1];
            // Mirrors the four-way OR in spvindecode_core verbatim (positions vs
            // char-class). Kept un-factored so it reads against the SQL.
            #[allow(clippy::nonminimal_bool)]
            let bad = (j != 9 && j < start_pos && !class1(c))
                || (j != 9 && j >= start_pos && !class_digit(c))
                || (j == 9 && !class_cd(c))
                || (j == 10 && !class_my(c));
            if bad {
                let cv = stamped.get_or_insert_with(|| {
                    if corrected_vin.is_empty() {
                        vin.chars().collect()
                    } else {
                        corrected_vin.chars().collect()
                    }
                });
                let _ = std::fmt::Write::write_fmt(
                    &mut invalid_chars_buf,
                    format_args!(", {}:{}", j, c as char),
                );
                // CorrectedVIN = left(cv, j-1) || '!' || substring(cv, j+1, 100).
                // For a monotonically increasing `j` that prefix+'!'+suffix rebuild is
                // exactly an in-place stamp of `!` at index j-1 — O(1) here instead of
                // rebuilding the whole Vec per bad char (which was O(vlen^2) on a long
                // all-invalid input). When j-1 is at or past the current end (a
                // corrected VIN shorter than the input), `left(cv, j-1)` caps at the
                // length, so the `!` lands at the end rather than at j-1 — an append.
                let idx = j - 1;
                if idx < cv.len() {
                    cv[idx] = '!';
                } else {
                    cv.push('!');
                }
            }
        }
        if let Some(cv) = stamped {
            corrected_vin = cv.into_iter().collect();
        }
        invalid_chars = invalid_chars_buf;

        // C6: invalid chars (400), caller-year mismatch (12).
        if !invalid_chars.is_empty() {
            raw.insert(400);
        }
        if error12 {
            raw.insert(12);
        }

        // C7: incomplete VIN (6) / check digit (1). DefaultValues already inserted.
        if vlen < 17 {
            raw.insert(6);
        } else if let Some(calc) = check_digit_with_flag(vin, is_car_mpv_lt) {
            // Bug-for-bug parity, NOT a bug (do not "fix"): `check_digit_with_flag`
            // (fVINCheckDigit2) returns '?' on any invalid char, so a VIN with a literal
            // '?' at position 9 compares '?' == '?' here and reads as *valid*. The oracle
            // does the same — spvindecode compares `cd <> calcCD`, '?' <> '?' is false, so
            // it emits no code 1. Rejecting the '?' sentinel would diverge from the oracle
            // (the spec) and force an answer-key rebuild. Frozen in the parity corpus.
            check_digit_valid = vb[8] as char == calc;
            if !check_digit_valid && !is_vin_exception {
                raw.insert(1);
            }
        }
    }

    // C8: code 0 (clean), then code 14 (clean but no Model element). Clean
    // means no codes outside {9,10,12}, or exactly {14} among them — i.e., no
    // bit set outside {9, 10, 12, 14}.
    if raw.should_insert_clean_zero() {
        raw.insert(0);
    }
    if raw.contains(&0) && !has_model {
        raw.insert(14);
    }

    // C9: AdditionalDecodingInfo (156). Without invalid characters the text is
    // a function of a few flags, so it is built once per combination.
    let incomplete = vehicle_type == Some("10") || has_incomplete_body;
    let info = if raw.contains(&400) {
        let stripped = if invalid_chars.len() > 2 {
            &invalid_chars[2..]
        } else {
            ""
        };
        Cow::Owned(additional_info(
            &raw,
            unused_positions,
            Some(stripped),
            incomplete,
            conclusive,
        ))
    } else {
        static CACHE: [OnceLock<Box<str>>; 1 << 12] = [const { OnceLock::new() }; 1 << 12];
        let key = usize::from(raw.contains(&4))
            | usize::from(raw.contains(&5)) << 1
            | usize::from(raw.contains(&14)) << 2
            | usize::from(incomplete) << 3
            | usize::from(conclusive) << 4
            | unused_positions.map_or(0, |mask| 1 << 5 | usize::from(mask) << 6);
        let text: &'static str = CACHE[key].get_or_init(|| {
            additional_info(&raw, unused_positions, None, incomplete, conclusive).into()
        });
        Cow::Borrowed(text)
    };

    let score = if WITH_SCORE {
        let si = score_inputs
            .as_ref()
            .expect("WITH_SCORE requires ScoreInputs");
        let (default_weight, default_mask) = match si.mask_entry {
            Some((all, all_weight, weights, _)) => {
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
                (w, mask)
            }
            None => (0, 0),
        };
        Some((
            item_weight + default_weight,
            patterns,
            score_model_year,
            default_mask,
        ))
    } else {
        None
    };

    (
        ErrorState {
            codes: raw,
            corrected_vin,
            error_bytes,
            additional_info: info,
            is_off_road,
            is_vin_exception,
            check_digit_valid,
        },
        score,
    )
}

#[cfg(test)]
mod malformed_class_tests {
    use super::*;

    #[test]
    fn low_volume_wmi_suppresses_car_flag_for_check_digit_context() {
        assert_eq!(start_context("1F9TC25FTAB123456", true), (15, false));
        assert_eq!(start_context("1HGCM82633A004352", true), (13, true));
        assert_eq!(start_context("ZZZCM82633A004352", false), (14, false));
    }

    #[test]
    fn compact_codes_keep_numeric_order_and_remove_duplicates() {
        let mut actual = ErrorCodes::default();
        let mut expected = BTreeSet::new();
        for code in [400, 14, 0, 4, 5, 2, 400, 1, 12, 3, 11, 10, 9, 8, 7, 6] {
            actual.insert(code);
            expected.insert(code);
            assert_eq!(
                actual.iter().collect::<Vec<_>>(),
                expected.iter().copied().collect::<Vec<_>>()
            );
            for probe in (0..=14).chain([400]) {
                assert_eq!(actual.contains(&probe), expected.contains(&probe));
            }
        }
    }

    #[test]
    fn clean_zero_bitmask_matches_iter_loop_for_all_u16() {
        for bits in 0..=u16::MAX {
            let raw = ErrorCodes(bits);
            let mut non_special = 0usize;
            let mut has_14 = false;
            for c in raw.iter() {
                if matches!(c, 9 | 10 | 12) {
                    continue;
                }
                non_special += 1;
                has_14 |= c == 14;
            }
            let expected = non_special == 0 || (non_special == 1 && has_14);
            assert_eq!(raw.should_insert_clean_zero(), expected, "bits={bits:#06x}");
        }
    }

    #[test]
    fn replacement_keeps_character_slices_and_the_seventeen_position_limit() {
        for vin in [
            "",
            "ABC",
            "1HGCM82633A004352",
            "é日本語abcdefghijklmnop",
            "a very long input string",
        ] {
            let chars: Vec<_> = vin.chars().collect();
            for pos in 1..=20 {
                for replacement in ["", "X", "é日本", "ABC"] {
                    let left: String = chars
                        .iter()
                        .take((pos as usize).saturating_sub(1))
                        .collect();
                    let right: String = chars
                        .iter()
                        .skip(pos as usize)
                        .take((17i32 - pos).max(0) as usize)
                        .collect();
                    assert_eq!(
                        build_replace(&chars, pos, replacement),
                        format!("{left}{replacement}{right}")
                    );
                }
            }
        }
    }

    #[test]
    fn truncation_preserves_character_boundaries() {
        for pattern in ["a", "é", "😀", "aé😀中"] {
            for len in [0, 1, 124, 125, 126, 249, 250, 251, 499, 500, 501, 999, 1000] {
                let value: String = pattern.chars().cycle().take(len).collect();
                let expected: String = value.chars().take(500).collect();
                assert_eq!(trunc500(&value), expected, "{pattern:?}, {len}");
            }
        }
    }

    #[test]
    fn static_replacement_positions_match_integer_formatting() {
        for position in 4..=14 {
            for replacements in ["", "A", "é日本", "ABCDEFGH"] {
                let mut actual = String::new();
                push_replacement(&mut actual, position, replacements);
                assert_eq!(actual, format!("({position}:{replacements})"));
            }
        }
    }

    #[test]
    fn in_place_info_append_matches_trimmed_truncation() {
        let values = [
            String::new(),
            "  existing  ".to_string(),
            "\u{2003}Unicode 日本\u{2003}".to_string(),
            "é".repeat(499),
            "😀".repeat(500),
            "中".repeat(501),
        ];
        let suffixes = [
            " Unused position(s): 4,11. ",
            " Invalid character(s): 2:I. ",
            " \u{2003}Unicode suffix\u{2003} ",
            " x",
        ];
        for value in &values {
            for suffix in suffixes {
                let expected = trunc500(format!("{value}{suffix}").trim());
                assert_eq!(
                    append_info(Some(value.clone()), &[suffix]),
                    expected,
                    "value chars={}, suffix={suffix:?}",
                    value.chars().count()
                );
            }
        }

        let mut actual = None;
        let mut expected = None;
        for suffix in suffixes.into_iter().cycle().take(12) {
            actual = Some(append_info(actual, &[suffix]));
            expected = Some(trunc500(
                format!("{}{suffix}", expected.unwrap_or_default()).trim(),
            ));
            assert_eq!(actual, expected);
        }
    }

    /// docs/KNOWN_DEVIATIONS.md #1. `pattern` rows 1827685/1827686 (vinschema
    /// 24522, WMI 7T0, MY 2023-2025) carry the key `*****|*[1-A-JT]`. Postgres
    /// refuses to compile that class ("invalid character range") and aborts the
    /// whole `spvindecode`, so the oracle has no answer for those VINs. We
    /// tolerate it: `1-A` is an ascending range and the second `-` is a literal,
    /// which is also how the SQL Server engine vPIC is authored on reads it.
    #[test]
    fn the_7t0_malformed_class_expands_instead_of_aborting() {
        assert_eq!(valid_chars_in_regex("[1-A-JT]"), "AJT123456789");
    }

    /// The whole key, as `fValidCharsInKey` walks it: `*` yields nothing in
    /// strict mode, the literal `|` keeps its index, and the bracket group lands
    /// on index 8. A crash here would mean we had adopted the oracle's defect.
    #[test]
    fn the_7t0_key_expands_at_the_bracket_index() {
        let got = valid_chars_in_key("*****|*[1-A-JT]");
        assert_eq!(got.first(), Some(&(6, '|')));
        let bracket: String = got
            .iter()
            .filter(|(i, _)| *i == 8)
            .map(|(_, c)| *c)
            .collect();
        assert_eq!(bracket, "AJT123456789");
    }

    /// A well-formed class from the same WMI's other schema (28060) is unaffected
    /// — this deviation is one malformed datum, not a change of rule.
    #[test]
    fn valid_chars_in_regex_fast_path_matches_regex_over_archive_and_edge_cases() {
        fn reference(s: &str) -> String {
            let up = s.to_ascii_uppercase();
            if !up.contains('-') && !up.contains('^') {
                return up.replace([']', '['], "");
            }
            let pattern = format!("^{up}$");
            match regex::Regex::new(&pattern) {
                Ok(re) => VALIDCHARS
                    .chars()
                    .filter(|c| re.is_match(&c.to_string()))
                    .collect(),
                Err(_) => String::new(),
            }
        }

        let mut classes: BTreeSet<String> = [
            "[1-A-JT]", "[^A-C]", "[C-A]", "[a-c]", "[0-Z]", "[-A]", "[A-]", "[^]", "[]", "[AA]",
            "[é]", "[*|#]",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        if let Some(db) = Db::try_embedded() {
            for p in db.patterns() {
                let key = db.s(p.keys.to_native());
                let mut rest = key;
                while let Some(open) = rest.find('[') {
                    let after = &rest[open..];
                    let Some(end) = after.find(']') else { break };
                    classes.insert(after[..=end].to_owned());
                    rest = &after[end + 1..];
                }
            }
        }
        for cls in classes {
            assert_eq!(valid_chars_in_regex(&cls), reference(&cls), "{cls:?}");
        }
    }

    #[test]
    fn build_charset_matches_reference_across_real_wmis() {
        let Some(db) = Db::try_embedded() else { return };
        let reference = |wmi: &str, year: i32| -> Option<Charset> {
            let mut map: [ValidChars; 11] = std::array::from_fn(|_| ValidChars::default());
            let mut any = false;
            for key in &charset_keys(db, wmi, year) {
                for (kpos, c) in valid_chars_in_key(key) {
                    any = true;
                    if let Some(chars) = map.get_mut((kpos - 1) as usize) {
                        chars.insert(c);
                    }
                }
            }
            any.then(|| Charset::freeze(map))
        };
        let mut wmis: Vec<String> = ["1HG", "1FT", "5UX", "WBA", "KMH", "7T0"]
            .into_iter()
            .map(String::from)
            .collect();
        wmis.extend(
            db.wmis()
                .iter()
                .map(|r| db.s(r.wmi.to_native()))
                .filter(|w| w.len() == 6)
                .take(5)
                .map(String::from),
        );
        for wmi in wmis {
            for year in [1995, 2003, 2015, 2024] {
                let actual = build_charset(db, &wmi, year);
                let expected = reference(&wmi, year);
                assert_eq!(actual.is_some(), expected.is_some(), "{wmi} {year}");
                if let (Some(a), Some(e)) = (actual, expected) {
                    for i in 0..11 {
                        assert_eq!(a.is_empty(i), e.is_empty(i), "{wmi} {year} {i}");
                        assert_eq!(a.rendered(i), e.rendered(i), "{wmi} {year} {i}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_well_formed_class_is_unchanged() {
        let got = valid_chars_in_key("*[ZAGR1]");
        let chars: String = got.iter().map(|(_, c)| *c).collect();
        assert_eq!(chars, "ZAGR1");
    }
}

#[cfg(test)]
mod collation_tests {
    use super::*;

    #[test]
    fn underscore_sorts_before_the_digits() {
        // SQL_Latin1_General_CP1_CI_AS, which is what vPIC ships, orders the
        // payload `_0129AZ`. Codepoint order would put `_` last.
        let mut set = ValidChars::default();
        "_0129AZ".chars().for_each(|c| set.insert(c));
        assert_eq!(set.rendered(), "_0129AZ");
    }

    #[test]
    fn an_alphanumeric_only_set_is_unchanged() {
        let mut set = ValidChars::default();
        "9A0Z".chars().for_each(|c| set.insert(c));
        assert_eq!(set.rendered(), "09AZ");
    }

    #[test]
    fn the_whole_vpic_alphabet_matches_the_reference() {
        // Every distinct character in vpic.WMIYearValidChars for 2026_07, in the
        // order SQL Server returns for it.
        let mut set = ValidChars::default();
        "_|0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ"
            .chars()
            .for_each(|c| set.insert(c));
        assert_eq!(set.rendered(), "_|0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ");
    }
}

#[cfg(test)]
mod shared_charset_tests {
    use super::*;
    use crate::tables::{serialize_artifact, Pattern, VpicData, Wmi, WmiVinSchema};

    fn test_db(first_key: &str, second_key: &str) -> Db {
        let strings = [
            "ABC",
            first_key,
            second_key,
            "E**********",
            "F**********",
            "Z**********",
        ];
        let mut arena_bytes = Vec::new();
        let mut arena_offsets = vec![0];
        for value in strings {
            arena_bytes.extend_from_slice(value.as_bytes());
            arena_offsets.push(arena_bytes.len() as u32);
        }
        let pattern = |id, schema, keys| Pattern {
            id,
            vinschemaid: schema,
            keys,
            keys_regex: 0,
            elementid: 1,
            attributeid: 0,
            createdon_key: 0,
            specificity: 0,
            has_bracket: false,
        };
        let wmi = |id| Wmi {
            id,
            wmi: 0,
            manufacturerid: 1,
            makeid: 1,
            vehicletypeid: 2,
            trucktypeid: 0,
            publicavailabilitydate: 0,
            createdon_key: 0,
        };
        let data = VpicData {
            arena_bytes,
            arena_offsets,
            wmi: vec![wmi(1), wmi(2)],
            wmi_vinschema: vec![
                WmiVinSchema {
                    id: 1,
                    wmiid: 1,
                    vinschemaid: 10,
                    yearfrom: 2000,
                    yearto: 2005,
                },
                WmiVinSchema {
                    id: 2,
                    wmiid: 2,
                    vinschemaid: 20,
                    yearfrom: 2000,
                    yearto: 2005,
                },
                WmiVinSchema {
                    id: 3,
                    wmiid: 2,
                    vinschemaid: 30,
                    yearfrom: 2006,
                    yearto: 2010,
                },
                WmiVinSchema {
                    id: 4,
                    wmiid: 2,
                    vinschemaid: 40,
                    yearfrom: 2998,
                    yearto: NULL_I32,
                },
                WmiVinSchema {
                    id: 5,
                    wmiid: 2,
                    vinschemaid: 50,
                    yearfrom: i32::MAX,
                    yearto: i32::MAX,
                },
                WmiVinSchema {
                    id: 6,
                    wmiid: 2,
                    vinschemaid: 60,
                    yearfrom: 2020,
                    yearto: 2019,
                },
            ],
            vinschema: vec![],
            pattern: vec![
                pattern(1, 10, 1),
                pattern(2, 20, 2),
                pattern(3, 30, 2),
                pattern(4, 40, 4),
                pattern(5, 50, 3),
                pattern(6, 60, 5),
            ],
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
        Db::from_bytes(&serialize_artifact(&data, 1)).expect("test database")
    }

    fn allows(db: &Db, year: i32, value: char) -> bool {
        valid_charset(db, "ABC", Some(year)).is_some_and(|charset| charset.contains(0, value))
    }

    #[test]
    fn cache_is_scoped_to_its_database() {
        let first = test_db("A**********", "B**********");
        let second = test_db("C**********", "D**********");
        assert!(allows(&first, 2000, 'A'));
        assert!(!allows(&first, 2000, 'C'));
        assert!(allows(&second, 2000, 'C'));
        assert!(!allows(&second, 2000, 'A'));
    }

    #[test]
    fn duplicate_wmis_share_inclusive_interval_boundaries() {
        let db = test_db("A**********", "B**********");
        assert!(!allows(&db, 1999, 'A'));
        assert!(allows(&db, 2000, 'A'));
        assert!(allows(&db, 2000, 'B'), "duplicate WMI ranges are unioned");
        assert!(allows(&db, 2005, 'A'));
        assert!(allows(&db, 2005, 'B'));
        assert!(allows(&db, 2006, 'B'));
        assert!(allows(&db, 2010, 'B'));
        assert!(valid_charset(&db, "ABC", Some(2011)).is_none());
        assert!(valid_charset(&db, "ABC", Some(2020)).is_none());
        assert!(allows(&db, 2998, 'F'));
        assert!(allows(&db, 2999, 'F'));
        assert!(valid_charset(&db, "ABC", Some(3000)).is_none());
        assert!(allows(&db, i32::MAX, 'E'));
        assert!(valid_charset(&db, "UNKNOWN", Some(2000)).is_none());

        let first = valid_charset(&db, "ABC", Some(2000)).expect("first interval");
        let last = valid_charset(&db, "ABC", Some(2005)).expect("same interval");
        assert!(std::ptr::eq(first, last));

        for year in [
            1999,
            2000,
            2005,
            2006,
            2010,
            2011,
            2998,
            2999,
            3000,
            i32::MAX,
        ] {
            let oracle = recompute_valid_chars(&db, "ABC", year);
            for value in "ABEFZ".chars() {
                let cached = valid_charset(&db, "ABC", Some(year))
                    .is_some_and(|charset| charset.contains(0, value));
                let recomputed = oracle.get(&4).is_some_and(|chars| chars.contains(&value));
                assert_eq!(cached, recomputed, "year={year}, value={value}");
            }
        }
    }
}

#[cfg(test)]
mod c5_stamp_tests {
    /// The original C5 corrected-VIN rebuild, kept verbatim as the oracle the
    /// shipped in-place stamp must reproduce byte-for-byte: for each bad position
    /// `j` (1-indexed, ascending) `cv = left(cv, j-1) || '!' || substring(cv, j+1)`.
    /// This is the O(vlen) rebuild-per-char that made a long invalid input O(vlen^2).
    fn stamp_rebuild(mut cv: Vec<char>, bad: &[usize]) -> Vec<char> {
        for &j in bad {
            let take_left = (j - 1).min(cv.len());
            let mut newcv: Vec<char> = cv[..take_left].to_vec();
            newcv.push('!');
            if j < cv.len() {
                newcv.extend_from_slice(&cv[j..]);
            }
            cv = newcv;
        }
        cv
    }

    /// The O(1)-per-stamp form now shipped in `compute_errors`.
    fn stamp_inplace(mut cv: Vec<char>, bad: &[usize]) -> Vec<char> {
        for &j in bad {
            let idx = j - 1;
            if idx < cv.len() {
                cv[idx] = '!';
            } else {
                cv.push('!');
            }
        }
        cv
    }

    #[test]
    fn elem5_bitmasks_match_expected_ids() {
        use super::{parse_elem5_id, INCOMPLETE_MASK, OFF_ROAD_MASK};
        let off_road = [
            "69", "84", "86", "88", "97", "105", "113", "124", "126", "127",
        ];
        let incomplete = [
            "65", "107", "70", "74", "63", "72", "112", "62", "64", "76", "78", "71", "77", "67",
            "116", "75",
        ];
        for id in off_road {
            let code = parse_elem5_id(id).expect("valid off-road id");
            assert_ne!(OFF_ROAD_MASK & (1u128 << code), 0, "off_road={id}");
        }
        for id in incomplete {
            let code = parse_elem5_id(id).expect("valid incomplete id");
            assert_ne!(INCOMPLETE_MASK & (1u128 << code), 0, "incomplete={id}");
        }
        for n in 0..=200 {
            let s = n.to_string();
            let parsed = parse_elem5_id(&s);
            let is_or = parsed.is_some_and(|c| OFF_ROAD_MASK & (1u128 << c) != 0);
            let is_inc = parsed.is_some_and(|c| INCOMPLETE_MASK & (1u128 << c) != 0);
            assert_eq!(is_or, off_road.contains(&s.as_str()), "n={n}");
            assert_eq!(is_inc, incomplete.contains(&s.as_str()), "n={n}");
            assert_eq!(parsed == Some(64), s == "64", "n={n}");
        }
        for bad in ["", "0", "069", "128", "69 ", " 69", "abc"] {
            assert_eq!(parse_elem5_id(bad), None, "bad={bad:?}");
        }
    }

    #[test]
    fn inplace_stamp_matches_the_rebuild() {
        // Covers in-range stamps, a stamp exactly at the last index, and the
        // grow-past-end edge where the corrected VIN is shorter than the bad
        // positions (the `!` must land at the end, not at j-1).
        let cases: &[(&str, &[usize])] = &[
            ("ABCDE", &[1]),
            ("ABCDE", &[3]),
            ("ABCDE", &[5]),
            ("ABCDE", &[1, 3, 5]),
            ("ABC", &[3]),    // stamp exactly at the end index -> replace last
            ("ABC", &[4]),    // one past the end -> append
            ("ABC", &[5]),    // two past the end -> still just appends at the end
            ("ABC", &[2, 5]), // in-range then grow-past-end
            ("ABC", &[4, 5, 6]),
            ("ABC", &[2, 4, 6, 8]),
            ("", &[1]), // degenerate empty start (transform still agrees)
        ];
        for (s, bad) in cases {
            let cv: Vec<char> = s.chars().collect();
            assert_eq!(
                stamp_inplace(cv.clone(), bad),
                stamp_rebuild(cv, bad),
                "mismatch for cv={s:?} bad={bad:?}"
            );
        }
    }

    #[test]
    fn bracket_pack_used_mask_matches_update_used_key_ascii() {
        use crate::matcher::{pack_used_mask, unpack_used_mask};

        let samples: &[(&str, bool, &str, bool)] = &[
            // (key, has_bracket, vin_17, expect_known)
            ("[A-H]1234", true, "111A1234000000000", true),
            ("[A-Z]1234", true, "111I1234000000000", false),
            ("[A-Z]1234", true, "111A1234000000000", false),
            ("[0-9]1234", true, "11171234000000000", true),
            ("[123]1*4", true, "11121X40000000000", true),
            ("[AI]1234", true, "111I1234000000000", true),
            ("[^A]1234", true, "111B1234000000000", false),
            ("[1-9]234567[A-H]", true, "1111234567A000000", true),
            ("[1-9]*|45[A-H]7[0-9]", true, "1111X|45A79000000", true),
            ("[1-9]234567[A-Z]", true, "1111234567Q000000", false),
            ("A[12]345", true, "111A2345000000000", true),
            ("A[12", true, "111A1200000000000", false),
            ("A[]345", true, "111A1345000000000", false),
            ("A[1*2]345", true, "111A1345000000000", false),
            ("A[1|2]345", true, "111A1345000000000", false),
            ("A[1-9]345", true, "111A5345000000000", true),
            ("[A-H]1234", true, "111A1234000000000", true),
            ("1234*678", false, "1111234X678000000", true),
        ];
        for &(key, has_bracket, vin, expect_known) in samples {
            let packed = pack_used_mask(has_bracket, key.as_bytes(), false);
            assert_eq!(packed & 0x40 == 0, expect_known, "key={key}");
            if expect_known {
                let unpacked = unpack_used_mask(packed);
                let mut used_bits = 0u8;
                let mut remaining = 0x9Fu8;
                super::update_used_key_ascii(vin.as_bytes(), key, &mut used_bits, &mut remaining);
                assert_eq!(unpacked, used_bits, "key={key} vin={vin}");
            }
        }
        // Fallback bracket keys stay unknown.
        assert_eq!(pack_used_mask(true, b"[A-H]1234", true), 0x40);

        // Sweep real archive bracket keys across a matching VIN built from the class.
        let db = crate::Db::embedded();
        let mut tested = 0usize;
        let mut known = 0usize;
        for p in db.patterns() {
            if !p.has_bracket {
                continue;
            }
            let key = db.s(p.keys.to_native());
            let packed = pack_used_mask(true, key.as_bytes(), false);
            tested += 1;
            if packed & 0x40 != 0 {
                continue;
            }
            known += 1;
            let unpacked = unpack_used_mask(packed);
            let mut vin = *b"11100000000000000";
            let bytes = key.as_bytes();
            let mut i = 0usize;
            let mut pos = 0usize;
            while i < bytes.len() && pos + 3 < vin.len() {
                if bytes[i] == b'[' {
                    let rel = memchr::memchr(b']', &bytes[i + 1..]).unwrap();
                    let body = &bytes[i + 1..i + 1 + rel];
                    let ch = if let Some(mask) = super::range_class_mask(body) {
                        mask.trailing_zeros() as u8
                    } else {
                        body[0]
                    };
                    vin[pos + 3] = ch;
                    i += rel + 2;
                } else {
                    if bytes[i] != b'*' && bytes[i] != b'|' {
                        vin[pos + 3] = bytes[i];
                    }
                    i += 1;
                }
                pos += 1;
            }
            let mut used_bits = 0u8;
            let mut remaining = 0x9Fu8;
            super::update_used_key_ascii(&vin, key, &mut used_bits, &mut remaining);
            assert_eq!(unpacked, used_bits, "archive key={key}");
        }
        assert!(tested > 0 && known > 0, "tested={tested} known={known}");
    }
}
