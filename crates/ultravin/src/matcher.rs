//! Key matching: the plain SQL-`LIKE` branch and the bracket-class branch.
//!
//! `var_keys` (e.g. `CM826|3A004352`) is matched against a pattern's `keys`.
//! Plain keys use `LIKE replace(keys,'*','_') || '%'`; bracket keys use the
//! Postgres `~` regex produced by [`sqlwild_to_regex`] (a port of the SQL of
//! the same name, since the stored `keys_regex` column is absent from the dump).
//!
//! Those bracket regexes are not general regexes: `sqlwild_to_regex` only ever
//! emits `^<body>.*`, where every body token consumes exactly one character —
//! a literal, an escaped literal (`\X`), a `.` (any char), or a positive class
//! `[...]`. So a match is just an anchored, fixed-length prefix check, which a
//! tiny token matcher does without the lazy-DFA machinery (~8% of decode time).
//! Anything the parser doesn't fully recognise falls back to the real `regex`
//! engine, so behaviour is identical to compiling the pattern fresh every call.

use regex::Regex;

use crate::hash::IntMap;
use crate::{db::Db, tables::ArchivedPattern};

/// Match each distinct key once, then expand it to its eligible pattern rows.
/// Owned by its database, so string ids cannot alias another loaded artifact.
pub(crate) struct PatternIndex {
    groups: Vec<KeyGroup>,
    literals: LiteralTable,
    positions: Box<[(u8, u8)]>,
    fallback: Vec<u32>,
    pub(crate) formula_rows: Vec<u32>,
}

struct KeyGroup {
    matcher: GroupMatcher,
    rows: Box<[u32]>,
}

const _: () = assert!(std::mem::size_of::<KeyGroup>() <= 64);

struct Bracket16Data {
    pat: [u8; 16],
    mask: [u8; 16],
    any_mask: u16,
    min_len: u8,
    classes: Box<[(u8, ByteSet)]>,
}

enum GroupMatcher {
    Plain16 {
        pat: [u8; 16],
        mask: [u8; 16],
        min_len: u8,
    },
    PlainLong(u32),
    Bracket16(Box<Bracket16Data>),
    Sets(Box<[ByteSet]>),
    Fallback(Option<Regex>),
}

impl GroupMatcher {
    fn compile_plain(key: u32, bytes: &[u8]) -> Self {
        if bytes.len() <= 16 {
            let mut pat = [0u8; 16];
            let mut mask = [0u8; 16];
            for (i, &b) in bytes.iter().enumerate() {
                if !matches!(b, b'*' | b'_') {
                    pat[i] = b;
                    mask[i] = 0xFF;
                }
            }
            Self::Plain16 {
                pat,
                mask,
                min_len: bytes.len() as u8,
            }
        } else {
            Self::PlainLong(key)
        }
    }

    fn compile_bracket(regex: &str) -> Self {
        match parse_tokens(regex) {
            Some(tokens) if tokens.len() <= 16 => {
                let mut pat = [0u8; 16];
                let mut mask = [0u8; 16];
                let mut any_mask = 0u16;
                let mut classes = Vec::new();
                for (pos, token) in tokens.iter().enumerate() {
                    match token {
                        Token::Any => any_mask |= 1 << pos,
                        Token::Lit(c) => {
                            pat[pos] = *c;
                            mask[pos] = 0xFF;
                        }
                        Token::Class(_) => {
                            let set = token.byte_set();
                            if set.iter().map(|w| w.count_ones()).sum::<u32>() == 1 {
                                let word = set.iter().position(|&w| w != 0).unwrap();
                                pat[pos] = (word * 64 + set[word].trailing_zeros() as usize) as u8;
                                mask[pos] = 0xFF;
                            } else {
                                classes.push((pos as u8, set));
                            }
                        }
                    }
                }
                Self::Bracket16(Box::new(Bracket16Data {
                    pat,
                    mask,
                    any_mask,
                    min_len: tokens.len() as u8,
                    classes: classes.into_boxed_slice(),
                }))
            }
            Some(tokens) => Self::Sets(tokens.iter().map(Token::byte_set).collect()),
            None => Self::Fallback(Regex::new(regex).ok()),
        }
    }

    #[inline]
    fn is_match(&self, db: &Db, keys: &str, key_bytes: &[u8], key_vec: u128, nl_mask: u16) -> bool {
        match self {
            Self::Plain16 { pat, mask, min_len } => {
                key_bytes.len() >= usize::from(*min_len)
                    && ((key_vec ^ u128::from_ne_bytes(*pat)) & u128::from_ne_bytes(*mask)) == 0
            }
            Self::PlainLong(key) => like_match(key_bytes, db.s(*key).as_bytes()),
            Self::Bracket16(b) => {
                key_bytes.len() >= usize::from(b.min_len)
                    && ((key_vec ^ u128::from_ne_bytes(b.pat)) & u128::from_ne_bytes(b.mask)) == 0
                    && (nl_mask & b.any_mask) == 0
                    && b.classes
                        .iter()
                        .all(|(pos, set)| set_contains(set, key_bytes[usize::from(*pos)]))
            }
            Self::Sets(sets) => {
                if key_bytes.len() < sets.len() {
                    return false;
                }
                sets.iter().zip(key_bytes).all(|(s, &c)| set_contains(s, c))
            }
            Self::Fallback(re) => re.as_ref().is_some_and(|r| r.is_match(keys)),
        }
    }
}

impl PatternIndex {
    pub(crate) fn build(db: &Db, start: u32, patterns: &[ArchivedPattern]) -> Self {
        let mut groups: Vec<(GroupMatcher, Vec<u32>)> = Vec::new();
        let mut by_key: IntMap<u64, usize> = IntMap::default();
        let eligible = db.pattern_element_ok();
        let mut formula_rows = Vec::new();
        for (i, p) in patterns.iter().enumerate() {
            if db.s(p.keys.to_native()).contains('#') {
                formula_rows.push(start + i as u32);
            }
            if !eligible
                .get(p.elementid.to_native() as usize)
                .copied()
                .unwrap_or(false)
            {
                continue;
            }
            let key = if p.has_bracket {
                p.keys_regex.to_native()
            } else {
                p.keys.to_native()
            };
            let identity = u64::from(key) * 2 + u64::from(p.has_bracket);
            let group = *by_key.entry(identity).or_insert_with(|| {
                let index = groups.len();
                let matcher = if p.has_bracket {
                    GroupMatcher::compile_bracket(db.s(key))
                } else {
                    GroupMatcher::compile_plain(key, db.s(key).as_bytes())
                };
                groups.push((matcher, Vec::new()));
                index
            });
            groups[group].1.push(start + i as u32);
        }
        let groups: Vec<KeyGroup> = groups
            .into_iter()
            .map(|(matcher, rows)| KeyGroup {
                matcher,
                rows: rows.into_boxed_slice(),
            })
            .collect();
        let mut literals: IntMap<u32, Vec<u32>> = IntMap::default();
        let mut positions = Vec::new();
        let mut fallback = Vec::new();
        for (i, group) in groups.iter().enumerate() {
            let required: Vec<_> = match &group.matcher {
                GroupMatcher::Plain16 { pat, mask, .. } => (0..14)
                    .filter(|&pos| mask[pos] == 0xFF)
                    .map(|pos| (pos, pat[pos]))
                    .collect(),
                GroupMatcher::PlainLong(key) => db
                    .s(*key)
                    .bytes()
                    .enumerate()
                    .filter(|(pos, b)| *pos < 14 && !matches!(b, b'*' | b'_'))
                    .collect(),
                GroupMatcher::Bracket16(b) => (0..14)
                    .filter(|&pos| b.mask[pos] == 0xFF)
                    .map(|pos| (pos, b.pat[pos]))
                    .collect(),
                GroupMatcher::Sets(sets) => sets
                    .iter()
                    .enumerate()
                    .filter_map(|(pos, set)| {
                        if set.iter().map(|word| word.count_ones()).sum::<u32>() != 1 {
                            return None;
                        }
                        let word = set.iter().position(|word| *word != 0).unwrap();
                        Some((pos, (word * 64 + set[word].trailing_zeros() as usize) as u8))
                    })
                    .filter(|(pos, _)| *pos < 14)
                    .collect(),
                GroupMatcher::Fallback(_) => Vec::new(),
            };
            // Two required bytes reject entire candidate buckets before matching.
            // A single-literal key repeats its position; other patterns fall back.
            if let (Some(&(first, a)), Some(&(last, b))) = (required.first(), required.last()) {
                literals
                    .entry(literal_pair(first, last, a, b))
                    .or_default()
                    .push(i as u32);
                positions.push((first as u8, last as u8));
            } else {
                fallback.push(i as u32);
            }
        }
        positions.sort_unstable();
        positions.dedup();
        Self {
            groups,
            literals: LiteralTable::new(literals),
            positions: positions.into_boxed_slice(),
            fallback,
            formula_rows,
        }
    }

    pub(crate) fn hits_into(&self, db: &Db, keys: &str, hits: &mut Vec<u32>) {
        hits.clear();
        if hits.capacity() < 64 {
            hits.reserve(64);
        }
        let key_bytes = keys.as_bytes();
        let copy_len = key_bytes.len().min(16);
        let mut padded = [0u8; 16];
        padded[..copy_len].copy_from_slice(&key_bytes[..copy_len]);
        let key_vec = u128::from_ne_bytes(padded);
        let nl_mask = crate::simd::newline_mask_16(&padded);
        let candidates = self
            .positions
            .iter()
            .filter_map(|&(first, last)| {
                let a = *key_bytes.get(usize::from(first))?;
                let b = *key_bytes.get(usize::from(last))?;
                Some(
                    self.literals
                        .get(literal_pair(usize::from(first), usize::from(last), a, b)),
                )
            })
            .flatten()
            .chain(&self.fallback);
        for &i in candidates {
            let group = &self.groups[i as usize];
            if group
                .matcher
                .is_match(db, keys, key_bytes, key_vec, nl_mask)
            {
                let rows = &group.rows;
                if rows.len() <= 4 {
                    hits.reserve(rows.len());
                    for &r in rows {
                        hits.push(r);
                    }
                } else {
                    hits.extend_from_slice(rows);
                }
            }
        }
    }

    #[cfg(test)]
    fn diagnostic_signature_layout(&self, db: &Db) -> (bool, Vec<usize>) {
        let mut full = false;
        let mut positions = Vec::new();
        for group in &self.groups {
            match &group.matcher {
                GroupMatcher::Plain16 { mask, .. } => {
                    for (pos, &m) in mask.iter().enumerate() {
                        if m == 0xFF {
                            positions.push(pos);
                        }
                    }
                }
                GroupMatcher::PlainLong(key) => {
                    positions.extend(db.s(*key).bytes().enumerate().filter_map(
                        |(position, byte)| (!matches!(byte, b'*' | b'_')).then_some(position),
                    ));
                }
                GroupMatcher::Bracket16(b) => {
                    for (pos, &m) in b.mask.iter().enumerate() {
                        if m == 0xFF {
                            positions.push(pos);
                        }
                    }
                    for (pos, set) in &*b.classes {
                        let accepts_every_corpus_byte = (0..=u8::MAX)
                            .filter(|&byte| byte != b'\n')
                            .all(|byte| set_contains(set, byte));
                        if !accepts_every_corpus_byte {
                            positions.push(usize::from(*pos));
                        }
                    }
                }
                GroupMatcher::Sets(sets) => {
                    for (position, set) in sets.iter().enumerate() {
                        let accepts_every_corpus_byte = (0..=u8::MAX)
                            .filter(|&byte| byte != b'\n')
                            .all(|byte| set_contains(set, byte));
                        if !accepts_every_corpus_byte {
                            positions.push(position);
                        }
                    }
                }
                GroupMatcher::Fallback(_) => full = true,
            }
        }
        positions.sort_unstable();
        positions.dedup();
        (full, positions)
    }

    #[cfg(test)]
    fn hits(&self, db: &Db, keys: &str) -> Vec<u32> {
        let mut hits = Vec::new();
        self.hits_into(db, keys, &mut hits);
        hits
    }
}

/// Literal-pair buckets in one open-addressed table and one candidate array:
/// a lookup touches about two cache lines instead of a hash map's control
/// bytes, bucket and separately allocated vector.
struct LiteralTable {
    /// `(pair, start, len)` into `candidates`; `EMPTY` pairs mark free slots.
    slots: Box<[(u32, u16, u16)]>,
    candidates: Box<[u32]>,
}

impl LiteralTable {
    /// A pair's first position is below 14, so its top byte is never 0xFF.
    const EMPTY: u32 = u32::MAX;

    fn new(buckets: IntMap<u32, Vec<u32>>) -> Self {
        let size = (buckets.len() * 2).next_power_of_two();
        let mut slots = vec![(Self::EMPTY, 0, 0); size].into_boxed_slice();
        let mut candidates = Vec::new();
        for (pair, groups) in buckets {
            let mut slot = Self::home(pair, size);
            while slots[slot].0 != Self::EMPTY {
                slot = (slot + 1) & (size - 1);
            }
            let start = u16::try_from(candidates.len()).expect("schema literal table fits in u16");
            let len = u16::try_from(groups.len()).expect("schema literal table fits in u16");
            slots[slot] = (pair, start, len);
            candidates.extend(groups);
        }
        Self {
            slots,
            candidates: candidates.into_boxed_slice(),
        }
    }

    fn home(pair: u32, size: usize) -> usize {
        (pair.wrapping_mul(0x9E37_79B9) as usize >> 7) & (size - 1)
    }

    fn get(&self, pair: u32) -> &[u32] {
        let size = self.slots.len();
        if size == 0 {
            return &[];
        }
        let mut slot = Self::home(pair, size);
        loop {
            let (key, start, len) = self.slots[slot];
            if key == pair {
                let start = usize::from(start);
                return &self.candidates[start..start + usize::from(len)];
            }
            if key == Self::EMPTY {
                return &[];
            }
            slot = (slot + 1) & (size - 1);
        }
    }
}

fn literal_pair(first: usize, last: usize, a: u8, b: u8) -> u32 {
    ((first as u32) << 24) | ((last as u32) << 16) | (u32::from(a) << 8) | u32::from(b)
}

/// Port of `vpic.sqlwild_to_regex`: turn a wildcard key into an anchored regex.
pub fn sqlwild_to_regex(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len() + 4);
    for ch in pattern.chars() {
        match ch {
            '*' => out.push('.'),
            '[' | ']' => out.push(ch),
            '|' => out.push_str("\\|"),
            '\\' | '.' | '^' | '$' | '+' | '?' | '{' | '}' | '(' | ')' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    let out = out.replace("1-A", "1A");
    format!("^{out}.*")
}

/// SQL `var_keys LIKE replace(keys,'*','_') || '%'` for the plain (no-bracket)
/// branch: `*`/`_` match any single char, everything else is literal, and a
/// trailing `%` leaves the remainder of `var_keys` unconstrained.
pub fn like_match(var_keys: &[u8], keys: &[u8]) -> bool {
    if var_keys.len() < keys.len() {
        return false;
    }
    // `var_keys` is the longer/equal slice, so `zip` yields exactly `keys.len()`
    // pairs and the indexing bounds checks fall away.
    for (&v, &k) in var_keys.iter().zip(keys) {
        if k != b'*' && k != b'_' && v != k {
            return false;
        }
    }
    true
}

/// One token of a parsed bracket regex body; each matches exactly one byte.
enum Token {
    /// `.` — any byte (regex `.` excludes `\n`; honoured for exactness).
    Any,
    /// A literal byte (a plain char or an escaped `\X`).
    Lit(u8),
    /// A positive `[...]` class as inclusive `(lo, hi)` byte ranges (a single
    /// char is `(c, c)`).
    Class(Vec<(u8, u8)>),
}

impl Token {
    /// The token as a 256-bit "allowed byte" set — the form the matcher runs on.
    fn byte_set(&self) -> ByteSet {
        let mut set = [0u64; 4];
        let mut allow = |b: u8| set[(b >> 6) as usize] |= 1 << (b & 63);
        match self {
            // regex `.` excludes `\n`; honoured for exactness.
            Token::Any => (0..=u8::MAX).filter(|&b| b != b'\n').for_each(&mut allow),
            Token::Lit(c) => allow(*c),
            Token::Class(ranges) => ranges
                .iter()
                .flat_map(|&(lo, hi)| lo..=hi)
                .for_each(&mut allow),
        }
        set
    }
}

/// One key position's allowed bytes, one bit per byte value.
///
/// The bracket keys are 21% of the archive's patterns but the scan tests every
/// one of them on every decode, so the shape of this matters: a flat array of
/// these is one contiguous read per pattern, where the `Token` list it is built
/// from was a `Vec` of enums whose classes each owned another heap `Vec` — a
/// pointer chase per key position.
type ByteSet = [u64; 4];

#[inline]
fn set_contains(set: &ByteSet, b: u8) -> bool {
    set[(b >> 6) as usize] >> (b & 63) & 1 == 1
}

/// A compiled bracket matcher: the fast fixed-length-prefix token path, or the
/// real `regex` engine for anything the parser doesn't fully recognise (`None`
/// preserves the old "compile error => never match" behaviour).
#[cfg(test)]
enum Matcher {
    /// One allowed-byte set per key position, in one contiguous allocation.
    Sets(Box<[ByteSet]>),
    Fallback(Option<Regex>),
}

#[cfg(test)]
impl Matcher {
    fn compile(regex: &str) -> Matcher {
        match parse_tokens(regex) {
            Some(tokens) => Matcher::Sets(tokens.iter().map(Token::byte_set).collect()),
            None => Matcher::Fallback(Regex::new(regex).ok()),
        }
    }

    #[inline]
    fn is_match(&self, haystack: &str) -> bool {
        match self {
            Matcher::Sets(sets) => {
                let b = haystack.as_bytes();
                if b.len() < sets.len() {
                    return false;
                }
                sets.iter().zip(b).all(|(s, &c)| set_contains(s, c))
            }
            Matcher::Fallback(re) => re.as_ref().is_some_and(|r| r.is_match(haystack)),
        }
    }
}

/// Parse a `sqlwild_to_regex` output (`^<body>.*`) into single-byte tokens, or
/// `None` if it contains anything outside the expected grammar (then the caller
/// falls back to the real regex engine). ASCII-only by construction (VIN keys).
fn parse_tokens(regex: &str) -> Option<Vec<Token>> {
    let s = regex.as_bytes();
    // Must be `^` ... `.*`; sqlwild_to_regex always brackets the body this way.
    if s.len() < 3 || s[0] != b'^' || s[s.len() - 2] != b'.' || s[s.len() - 1] != b'*' {
        return None;
    }
    if !regex.is_ascii() {
        return None;
    }
    let body = &s[1..s.len() - 2];
    let mut tokens = Vec::with_capacity(body.len());
    let mut i = 0;
    while i < body.len() {
        match body[i] {
            b'\\' => {
                // Escaped literal: `\X` -> X.
                let c = *body.get(i + 1)?;
                tokens.push(Token::Lit(c));
                i += 2;
            }
            b'[' => {
                let (class, next) = parse_class(body, i)?;
                tokens.push(class);
                i = next;
            }
            b'.' => {
                tokens.push(Token::Any);
                i += 1;
            }
            // Bare regex metacharacters should never appear unescaped in a
            // sqlwild_to_regex body; if one does, defer to the real engine.
            b'$' | b'^' | b'*' | b'+' | b'?' | b'(' | b')' | b'{' | b'}' | b'|' | b']' => {
                return None;
            }
            c => {
                tokens.push(Token::Lit(c));
                i += 1;
            }
        }
    }
    Some(tokens)
}

/// Parse a positive `[...]` class starting at `body[start] == '['`, returning the
/// `Class` token and the index just past `]`. `None` (fall back) for negation,
/// escapes, nesting, an unterminated class, or an inverted range — cases the
/// real engine must adjudicate to stay byte-identical.
fn parse_class(body: &[u8], start: usize) -> Option<(Token, usize)> {
    let mut j = start + 1;
    if body.get(j) == Some(&b'^') {
        return None; // negation never occurs (sqlwild escapes '^'); defer if seen.
    }
    let mut ranges: Vec<(u8, u8)> = Vec::new();
    while j < body.len() && body[j] != b']' {
        let c = body[j];
        if c == b'\\' || c == b'[' {
            return None; // escapes / nesting: let the real engine decide.
        }
        // `c-d` is a range only when '-' is followed by a non-']' char; a '-' at
        // the end of the class is a literal '-'.
        if body.get(j + 1) == Some(&b'-') && body.get(j + 2).is_some_and(|&n| n != b']') {
            let hi = body[j + 2];
            if c > hi {
                return None; // inverted range => regex error; defer for parity.
            }
            ranges.push((c, hi));
            j += 3;
        } else {
            ranges.push((c, c));
            j += 1;
        }
    }
    if j >= body.len() {
        return None; // unterminated class.
    }
    Some((Token::Class(ranges), j + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct DirectCache {
        slots: Vec<Option<(i32, usize, Vec<u8>)>>,
        hits: usize,
        probes: usize,
    }

    impl DirectCache {
        fn with_slots(slots: usize) -> Self {
            Self {
                slots: (0..slots).map(|_| None).collect(),
                ..Self::default()
            }
        }

        fn probe(&mut self, schema: i32, key_len: usize, signature: &[u8]) {
            use std::hash::{Hash, Hasher};
            let mut hash = std::collections::hash_map::DefaultHasher::new();
            schema.hash(&mut hash);
            key_len.hash(&mut hash);
            signature.hash(&mut hash);
            let slot = hash.finish() as usize % self.slots.len();
            self.probes += 1;
            if self.slots[slot].as_ref().is_some_and(|entry| {
                entry.0 == schema && entry.1 == key_len && entry.2 == signature
            }) {
                self.hits += 1;
            } else {
                self.slots[slot] = Some((schema, key_len, signature.to_vec()));
            }
        }
    }

    fn indexed_db(definitions: &[(&str, Option<&str>, i32)]) -> Db {
        use crate::tables::{serialize_artifact, Element, Pattern, VinSchema, VpicData};

        let mut strings = vec![String::new()];
        let mut intern = |s: &str| -> u32 {
            if let Some(i) = strings.iter().position(|v| v == s) {
                return i as u32;
            }
            strings.push(s.into());
            (strings.len() - 1) as u32
        };
        let patterns = definitions
            .iter()
            .enumerate()
            .map(|(i, &(key, regex, element))| Pattern {
                id: i as i32,
                vinschemaid: 1,
                keys: intern(key),
                keys_regex: intern(regex.unwrap_or("")),
                elementid: element,
                attributeid: 0,
                createdon_key: 0,
                specificity: 0,
                has_bracket: regex.is_some(),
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
            pattern: patterns,
            vinschema: vec![VinSchema {
                id: 1,
                tobeqced: false,
            }],
            element: [1, 2, 3, 26, 114]
                .into_iter()
                .map(|id| Element {
                    id,
                    name: 0,
                    code: 0,
                    isprivate: id == 2,
                    groupname: 0,
                    datatype: 0,
                    decode: 0,
                    decode_present: id != 3,
                    weight: 0,
                })
                .collect(),
            wmi: vec![],
            wmi_vinschema: vec![],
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

    #[test]
    fn indexed_matches_equal_a_row_scan_including_duplicates_and_fallbacks() {
        let db = indexed_db(&[
            ("", None, 1),
            ("A*", None, 1),
            ("A*", None, 114),
            ("A*", None, 2),
            ("A*", None, 3),
            ("A*", None, 26),
            ("A*", None, 999),
            ("A_", None, 1),
            ("A[BC]", Some("^A[BC].*"), 1),
            ("[AB]*", Some("^[AB]..*"), 1),
            ("*[AB]X", Some("^.[AB]X.*"), 1),
            ("***", None, 1),
            ("ABC", None, 1),
            ("A|B", Some("^(A|B).*$"), 1),
            ("[", Some("["), 1),
            ("______________Z", None, 1),
            // Identical string ids in opposite matching modes must stay separate.
            ("^A.*", None, 1),
            ("A", Some("^A.*"), 1),
            ("A#", None, 2),
            ("##", None, 999),
        ]);
        let index = db.pattern_index(1).unwrap();
        assert_eq!(index.formula_rows, vec![18, 19]);
        let alphabet = b"ABCX_*!\n";
        let mut inputs = vec![String::new(), "______________Z".into(), "^A.*".into()];
        for &a in alphabet {
            inputs.push(String::from_utf8(vec![a]).unwrap());
            for &b in alphabet {
                inputs.push(String::from_utf8(vec![a, b]).unwrap());
                for &c in alphabet {
                    inputs.push(String::from_utf8(vec![a, b, c]).unwrap());
                }
            }
        }
        for input in inputs {
            let expected: Vec<u32> = db
                .patterns_for(1)
                .iter()
                .enumerate()
                .filter_map(|(i, p)| {
                    let eligible = db
                        .pattern_element_ok()
                        .get(p.elementid.to_native() as usize)
                        .copied()
                        .unwrap_or(false);
                    let matched = if p.has_bracket {
                        Regex::new(db.s(p.keys_regex.to_native()))
                            .ok()
                            .is_some_and(|re| re.is_match(&input))
                    } else {
                        like_match(input.as_bytes(), db.s(p.keys.to_native()).as_bytes())
                    };
                    (eligible && matched).then_some(i as u32)
                })
                .collect();
            let mut actual = vec![u32::MAX];
            index.hits_into(&db, &input, &mut actual);
            actual.sort_unstable();
            assert_eq!(actual, expected, "input {input:?}");
        }
    }

    #[test]
    fn indexes_belong_to_the_database_and_are_shared_between_threads() {
        let a = indexed_db(&[("[AB]", Some("^[AB].*"), 1)]);
        let b = indexed_db(&[("[XY]", Some("^[XY].*"), 1)]);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    assert_eq!(a.pattern_index(1).unwrap().hits(&a, "A"), vec![0]);
                    assert!(b.pattern_index(1).unwrap().hits(&b, "A").is_empty());
                    assert_eq!(b.pattern_index(1).unwrap().hits(&b, "X"), vec![0]);
                });
            }
        });
        assert!(a.pattern_index(999).is_none());
    }

    #[test]
    #[ignore = "diagnostic over the benchmark corpus"]
    fn report_exact_signature_reuse_on_benchmark_corpus() {
        use std::collections::BTreeMap;
        use std::io::BufRead;

        let db = Db::embedded();
        let input = std::fs::File::open(
            std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../target/bench/independent-sink-corpus.txt"),
        )
        .expect("benchmark corpus");
        let mut caches = [DirectCache::with_slots(1024), DirectCache::with_slots(4096)];
        let mut masks: BTreeMap<(bool, usize), usize> = BTreeMap::new();
        let mut layouts: BTreeMap<i32, (bool, Vec<usize>)> = BTreeMap::new();
        let mut rows = 0usize;
        for line in std::io::BufReader::new(input).lines().take(1_000_000) {
            let vin = line.expect("corpus row");
            if vin.len() < 3 {
                continue;
            }
            rows += 1;
            let wmi = crate::vin_wmi(&vin);
            let keys = crate::decode::build_var_keys_stack(&vin);
            let plan = crate::year::resolve_years(&vin, &wmi, db, 2026);
            let Some(wmi_row) = db.wmi_by_str(&wmi, 1_788_220_800_000_000) else {
                continue;
            };
            for link in db.wmi_vinschema_for(wmi_row.id.to_native()) {
                let eligible = plan.rmy.is_none()
                    || [plan.rmy, plan.omy].into_iter().flatten().any(|year| {
                        year >= link.yearfrom.to_native() && year <= link.yearto_or(2999)
                    });
                let schema = link.vinschemaid.to_native();
                if !eligible || db.vinschema_by_id(schema).is_none_or(|row| row.tobeqced) {
                    continue;
                }
                let Some(index) = db.pattern_index(schema) else {
                    continue;
                };
                let (full, positions) = layouts
                    .entry(schema)
                    .or_insert_with(|| index.diagnostic_signature_layout(db));
                let signature: Vec<u8> = if *full {
                    keys.as_str().as_bytes().to_vec()
                } else {
                    positions
                        .iter()
                        .map(|&position| {
                            keys.as_str().as_bytes().get(position).copied().unwrap_or(0)
                        })
                        .collect()
                };
                *masks.entry((*full, positions.len())).or_default() += 1;
                for cache in &mut caches {
                    cache.probe(schema, keys.as_str().len(), &signature);
                }
            }
        }
        eprintln!("rows={rows} weighted_masks={masks:?}");
        for cache in caches {
            eprintln!(
                "slots={} probes={} hits={} hit_rate={:.6}",
                cache.slots.len(),
                cache.probes,
                cache.hits,
                cache.hits as f64 / cache.probes.max(1) as f64
            );
        }
    }

    #[test]
    fn plain_like_prefix_and_wildcards() {
        assert!(like_match(b"CM826|3A004352", b"CM82*"));
        assert!(like_match(b"CM826|3A004352", b"*****|*A"));
        assert!(!like_match(b"CM826|3A004352", b"CN82*"));
        assert!(!like_match(b"CM8", b"CM826"));
    }

    #[test]
    fn bracket_regex_matches() {
        let re = sqlwild_to_regex("CM82[67]");
        assert_eq!(re, "^CM82[67].*");
        assert!(Matcher::compile(&re).is_match("CM826|3A004352"));
        assert!(!Matcher::compile(&re).is_match("CM825|3A004352"));
    }

    /// Every real bracket key of a spread of real WMIs must decide exactly what
    /// the regex engine decides. The byte-set form is a rewrite of the matching
    /// engine, so the archive's own keys — not just hand-written shapes — are the
    /// bar.
    #[test]
    fn byte_sets_agree_with_regex_over_archive_keys() {
        let db = crate::db::Db::embedded_raw();
        if !db.is_loaded() {
            eprintln!("skipping: artifact not built");
            return;
        }
        let inputs = [
            "CM826|3A004352",
            "WX7C5|BA123456",
            "A7561|PC008269",
            "TFW1E|DFC10312",
            "",
            "0",
        ];
        let mut checked = 0usize;
        // Schemas repeat across WMIs and years; a regex string needs checking once.
        let mut seen = std::collections::HashSet::new();
        for wmi in ["1HG", "5UX", "JH4", "1FT", "WBA", "3VW", "KMH"] {
            for wmiid in db.wmi_ids_for_str(wmi) {
                for wvs in db.wmi_vinschema_for(wmiid) {
                    for p in db.patterns_for(wvs.vinschemaid.to_native()) {
                        if !p.has_bracket {
                            continue;
                        }
                        let rs = db.s(p.keys_regex.to_native());
                        if !seen.insert(rs) {
                            continue;
                        }
                        let m = Matcher::compile(rs);
                        let re = Regex::new(rs).ok();
                        for inp in inputs {
                            assert_eq!(
                                m.is_match(inp),
                                re.as_ref().is_some_and(|r| r.is_match(inp)),
                                "mismatch for archive regex {rs} on {inp:?}"
                            );
                        }
                        checked += 1;
                    }
                }
            }
        }
        assert!(checked > 100, "expected real bracket keys, saw {checked}");
    }

    /// The token fast path must agree with the real engine on every shape the
    /// grammar produces — literals, escaped `|`, `.`, ranges, multi-ranges,
    /// trailing/leading `-`, and out-of-range inputs.
    #[test]
    fn token_path_agrees_with_regex() {
        let keys = [
            "CM82[67]",
            "*****|*[0-9]",
            "**[A-D]",
            "[0-9A-Z]",
            "[04-9]",
            "AB*[12]C",
            "[A-Z0-9]*|*",
            "1234*",
            "[01347BDE]",
            "*|*[0-9A-Z]",
        ];
        let inputs = [
            "CM826|3A004352",
            "CM825|3A004352",
            "12345|6789ABCD",
            "ABCDE|FGHIJKLM",
            "0",
            "",
            "A1B2C3|D4E5F6G7",
            "ZZZZZ|ZZZZZZZZ",
        ];
        for k in keys {
            let rs = sqlwild_to_regex(k);
            let re = Regex::new(&rs).unwrap();
            let m = Matcher::compile(&rs);
            // Force the fast path is actually exercised (not silently falling back).
            assert!(matches!(m, Matcher::Sets(_)), "expected fast path for {rs}");
            for inp in inputs {
                assert_eq!(
                    m.is_match(inp),
                    re.is_match(inp),
                    "mismatch for regex {rs} on input {inp:?}"
                );
            }
        }
    }
}
