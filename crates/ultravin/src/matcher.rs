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

/// Sentinel meaning E6 `used_key_positions` cannot be taken directly from the
/// precomputed bitmask and must inspect `it.keys` against the VIN.
pub(crate) const USED_MASK_UNKNOWN: u8 = 0xFF;

const DEFAULT_CHAR_MASK: u128 = {
    let mut mask = 0u128;
    let mut c = 0u8;
    while c < 128 {
        if crate::checkdigit::is_default_char(c) {
            mask |= 1u128 << c;
        }
        c += 1;
    }
    mask
};

/// Pack E6 coverage bits for VIN key positions `{0, 1, 2, 3, 4, 7}` into 7 bits
/// (`0x40` = unknown). Plain ASCII uppercase keys composed strictly of `0-9`,
/// `A-Z`, `*`, and `|` are precomputed; non-fallback bracket keys whose classes
/// match `errors::class_allows` unconditionally for every regex-matched ASCII
/// uppercase VIN byte are also precomputed. Anything else returns `0x40`.
#[inline]
pub(crate) fn pack_used_mask(has_bracket: bool, bytes: &[u8], is_fallback: bool) -> u8 {
    if !has_bracket {
        for &b in bytes {
            if !(b.is_ascii_digit() || b.is_ascii_uppercase() || b == b'*' || b == b'|') {
                return 0x40;
            }
        }
        let mut mask = 0u8;
        for (out_bit, &pos) in [0usize, 1, 2, 3, 4, 7].iter().enumerate() {
            if let Some(&b) = bytes.get(pos) {
                if b != b'*' && b != b'|' {
                    mask |= 1 << out_bit;
                }
            }
        }
        return mask;
    }
    if is_fallback {
        return 0x40;
    }
    let mut mask = 0u8;
    let mut pos = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        let covered = if b == b'[' {
            let Some(rel) = memchr::memchr(b']', &bytes[i + 1..]) else {
                return 0x40;
            };
            let body = &bytes[i + 1..i + 1 + rel];
            if body.is_empty() {
                return 0x40;
            }
            let mut has_dash = false;
            for &c in body {
                if c == b'-' {
                    has_dash = true;
                } else if c == b'[' || c == b'\\' || c == b'^' || c == b'*' || c == b'|' {
                    return 0x40;
                }
            }
            if has_dash {
                let Some(class_mask) = crate::errors::range_class_mask(body) else {
                    return 0x40;
                };
                if (class_mask & !DEFAULT_CHAR_MASK) != 0 {
                    return 0x40;
                }
            } else {
                for &c in body {
                    if !(c.is_ascii_digit() || c.is_ascii_uppercase()) {
                        return 0x40;
                    }
                }
            }
            i += rel + 2;
            true
        } else if b.is_ascii_digit() || b.is_ascii_uppercase() {
            i += 1;
            true
        } else if b == b'*' || b == b'|' {
            i += 1;
            false
        } else {
            return 0x40;
        };
        if covered {
            let out_bit = match pos {
                0..=4 => Some(pos),
                7 => Some(5),
                _ => None,
            };
            if let Some(bit) = out_bit {
                mask |= 1 << bit;
            }
        }
        pos += 1;
    }
    mask
}

#[inline(always)]
pub(crate) fn unpack_used_mask(packed7: u8) -> u8 {
    if packed7 & 0x40 != 0 {
        USED_MASK_UNKNOWN
    } else {
        (packed7 & 0x1F) | ((packed7 & 0x20) << 2)
    }
}

/// Match each distinct key once, then expand it to its eligible pattern rows.
/// Owned by its database, so string ids cannot alias another loaded artifact.
pub(crate) struct PatternIndex {
    groups: Vec<KeyGroup>,
    /// Row indices for every group, padded with 3 trailing `0u32` sentinels so
    /// `emit_bitset_mask` can copy short spans (`2..=4`) with one 16-byte op.
    rows: Box<[u32]>,
    plan: MatchPlan,
    pub(crate) formula_rows: Vec<u32>,
    pub(crate) rows_sorted_by_id: bool,
    pub(crate) keys_has_lowercase: bool,
}

enum MatchPlan {
    Bitset(BitsetIndex),
    Literals {
        literals: LiteralTable,
        positions: Box<[(u8, u8)]>,
        fallback: Vec<u32>,
    },
}

const NUM_CLASSES: usize = 39;
const MAX_BITSET_GROUPS: usize = 256;

const fn build_char_class() -> [u8; 256] {
    let mut table = [38u8; 256];
    let mut i = 0;
    while i < 10 {
        table[(b'0' as usize) + i] = i as u8;
        i += 1;
    }
    let mut i = 0;
    while i < 26 {
        table[(b'A' as usize) + i] = (10 + i) as u8;
        i += 1;
    }
    table[b'|' as usize] = 36;
    table[b'\n' as usize] = 37;
    table
}

const fn build_class_byte() -> [u8; 37] {
    let mut bytes = [0u8; 37];
    let mut i = 0;
    while i < 10 {
        bytes[i] = b'0' + i as u8;
        i += 1;
    }
    let mut i = 0;
    while i < 26 {
        bytes[10 + i] = b'A' + i as u8;
        i += 1;
    }
    bytes[36] = b'|';
    bytes
}

const fn build_vin_byteset() -> ByteSet {
    let mut set = [0u64; 4];
    let mut i = 0;
    while i < CLASS_BYTE.len() {
        let b = CLASS_BYTE[i];
        set[(b >> 6) as usize] |= 1u64 << (b & 63);
        i += 1;
    }
    set
}

const CHAR_CLASS: [u8; 256] = build_char_class();
const CLASS_BYTE: [u8; 37] = build_class_byte();
const VIN_BYTESET: ByteSet = build_vin_byteset();

const _: () = {
    let mut i = 0;
    while i < 256 {
        assert!((CHAR_CLASS[i] as usize) < NUM_CLASSES);
        i += 1;
    }
};

#[inline(always)]
fn char_class(b: u8) -> usize {
    usize::from(CHAR_CLASS[usize::from(b)])
}

#[inline(always)]
fn append_rows(hits: &mut Vec<u32>, rows: &[u32]) {
    let n = rows.len();
    hits.reserve(n);
    let len = hits.len();
    // SAFETY: `reserve(n)` guarantees `len + n <= hits.capacity()`.
    unsafe {
        let dst = hits.as_mut_ptr().add(len);
        match n {
            0 => {}
            1 => dst.write(rows[0]),
            2 => {
                dst.write(rows[0]);
                dst.add(1).write(rows[1]);
            }
            3 => {
                dst.write(rows[0]);
                dst.add(1).write(rows[1]);
                dst.add(2).write(rows[2]);
            }
            4 => {
                dst.write(rows[0]);
                dst.add(1).write(rows[1]);
                dst.add(2).write(rows[2]);
                dst.add(3).write(rows[3]);
            }
            _ => std::ptr::copy_nonoverlapping(rows.as_ptr(), dst, n),
        }
        hits.set_len(len + n);
    }
}

const MAX_BITSET_OVERFLOW: usize = 16;

#[inline]
fn has_non_vin_byte(bytes: &[u8]) -> bool {
    bytes.iter().any(|&b| char_class(b) >= 37)
}

fn group_fits_bitset(matcher: &GroupMatcher, active: &mut [bool; 14]) -> bool {
    match matcher {
        GroupMatcher::Plain16 { pat, mask, min_len } => {
            if *min_len > 14 {
                return false;
            }
            for pos in 0..usize::from(*min_len) {
                if mask[pos] == 0xFF {
                    if char_class(pat[pos]) >= 37 {
                        return false;
                    }
                    active[pos] = true;
                }
            }
            true
        }
        GroupMatcher::Bracket16(b) => {
            if b.min_len > 14 {
                return false;
            }
            for (pos, slot) in active.iter_mut().enumerate().take(usize::from(b.min_len)) {
                if b.mask[pos] == 0xFF {
                    if char_class(b.pat[pos]) >= 37 {
                        return false;
                    }
                    *slot = true;
                } else if b.any_mask & (1 << pos) != 0 {
                    *slot = true;
                }
            }
            for &(pos, set) in &*b.classes {
                if pos >= 14 {
                    return false;
                }
                if (0..4).any(|w| (set[w] & !VIN_BYTESET[w]) != 0) {
                    return false;
                }
                active[usize::from(pos)] = true;
            }
            true
        }
        GroupMatcher::PlainLong(_) | GroupMatcher::Sets(_) | GroupMatcher::Fallback(_) => false,
    }
}

/// Returns true only when matching this group requires at least one byte
/// outside `[0-9A-Z|]` (so clean VIN keys can skip overflow entirely).
fn group_requires_non_vin(matcher: &GroupMatcher) -> bool {
    match matcher {
        GroupMatcher::Plain16 { pat, mask, min_len } => {
            (0..usize::from(*min_len)).any(|pos| mask[pos] == 0xFF && char_class(pat[pos]) >= 37)
        }
        GroupMatcher::Bracket16(b) => {
            (0..usize::from(b.min_len))
                .any(|pos| b.mask[pos] == 0xFF && char_class(b.pat[pos]) >= 37)
                || b.classes
                    .iter()
                    .any(|&(_, set)| (0..4).all(|w| (set[w] & VIN_BYTESET[w]) == 0))
        }
        GroupMatcher::PlainLong(_) | GroupMatcher::Sets(_) | GroupMatcher::Fallback(_) => false,
    }
}

/// Exact position-character bitset intersection for schemas with up to 256
/// key groups constrained only over `[0-9A-Z|]` (and regex `.` excluding `\n`),
/// plus up to 16 overflow groups checked out-of-line.
struct BitsetIndex {
    words: usize,
    active_positions: Box<[u8]>,
    /// `15 * words` length-eligibility masks indexed by `key_bytes.len().min(14)`.
    len_masks: Box<[u64]>,
    /// `active_positions.len() * NUM_CLASSES * words` masks.
    pos_masks: Box<[u64]>,
    /// `(row_or_start, row_len)` per bitset group, 8 B/entry instead of 64 B `KeyGroup`.
    /// When `row_len == 1`, the first element stores `rows[row_start]` directly.
    spans: Box<[(u32, u32)]>,
    /// Non-VIN/long/fallback groups split out so schemas stay on the bitset path.
    overflow: Box<[KeyGroup]>,
    /// True iff every overflow group requires at least one byte outside `[0-9A-Z|]`.
    overflow_requires_non_vin: bool,
}

#[cold]
#[inline(never)]
unsafe fn grow_hits(hits: &mut Vec<u32>, len: usize, need: usize) -> (*mut u32, usize) {
    // SAFETY: caller guarantees elements `hits.len()..len` are initialized and
    // `len <= hits.capacity()`. Syncing before reserving keeps `hits` consistent
    // on reallocation or abort.
    hits.set_len(len);
    hits.reserve(need);
    (hits.as_mut_ptr(), hits.capacity())
}

#[inline(always)]
#[allow(clippy::too_many_arguments)]
unsafe fn emit_bitset_mask(
    mut mask: u64,
    base_gi: usize,
    spans: &[(u32, u32)],
    rows: &[u32],
    hits: &mut Vec<u32>,
    mut ptr: *mut u32,
    mut len: usize,
    mut cap: usize,
) -> (*mut u32, usize, usize) {
    if mask == 0 {
        return (ptr, len, cap);
    }
    let mut gi = base_gi + mask.trailing_zeros() as usize;
    mask &= mask - 1;
    debug_assert!(gi < spans.len());
    let mut cur = *spans.get_unchecked(gi);
    loop {
        let next = if mask != 0 {
            gi = base_gi + mask.trailing_zeros() as usize;
            mask &= mask - 1;
            debug_assert!(gi < spans.len());
            Some(*spans.get_unchecked(gi))
        } else {
            None
        };
        let (start_or_row, span_len) = cur;
        let n = span_len as usize;
        debug_assert!(n >= 1);
        // SAFETY: `BitsetIndex::try_build` skips zero-length spans, stores
        // `rows[row_start]` inline for `n == 1`, guarantees
        // `start + 4 <= rows.len()` for `2..=4` (always satisfied by
        // `PatternIndex::build`'s 3 trailing sentinel words), and guarantees
        // `start + n <= rows.len()` for `n > 4`. Each branch ensures enough
        // spare capacity in `hits` before writing. `src` borrows `rows` and
        // `dst` writes into `hits`'s spare capacity, so they cannot overlap.
        if n == 1 {
            if len == cap {
                (ptr, cap) = grow_hits(hits, len, 1);
            }
            ptr.add(len).write(start_or_row);
        } else if n <= 4 {
            if 4 > cap - len {
                (ptr, cap) = grow_hits(hits, len, 4);
            }
            let start = start_or_row as usize;
            debug_assert!(start.checked_add(4).is_some_and(|end| end <= rows.len()));
            // Single 16-byte copy; trailing sentinel/adjacent words land
            // harmlessly in spare capacity past `len + n` before `len += n`.
            std::ptr::copy_nonoverlapping(rows.as_ptr().add(start), ptr.add(len), 4);
        } else {
            if n > cap - len {
                (ptr, cap) = grow_hits(hits, len, n);
            }
            let start = start_or_row as usize;
            debug_assert!(start.checked_add(n).is_some_and(|end| end <= rows.len()));
            std::ptr::copy_nonoverlapping(rows.as_ptr().add(start), ptr.add(len), n);
        }
        len += n;
        let Some(next_span) = next else {
            break;
        };
        cur = next_span;
    }
    (ptr, len, cap)
}

impl BitsetIndex {
    fn try_build(groups: &[KeyGroup], rows: &[u32]) -> Option<Self> {
        let mut active = [false; 14];
        let mut bitset_groups: Vec<&KeyGroup> = Vec::new();
        let mut overflow_groups: Vec<KeyGroup> = Vec::new();
        for group in groups {
            let start = usize::try_from(group.row_start).ok()?;
            let len = usize::try_from(group.row_len).ok()?;
            if start.checked_add(len).is_none_or(|end| end > rows.len()) {
                return None;
            }
            if len == 0 {
                continue;
            }
            if (2..=4).contains(&len) && start.checked_add(4).is_none_or(|end| end > rows.len()) {
                return None;
            }
            let mut candidate_active = active;
            if group_fits_bitset(&group.matcher, &mut candidate_active) {
                active = candidate_active;
                bitset_groups.push(group);
                if bitset_groups.len() > MAX_BITSET_GROUPS {
                    return None;
                }
            } else {
                if overflow_groups.len() >= MAX_BITSET_OVERFLOW {
                    return None;
                }
                overflow_groups.push(group.clone());
            }
        }
        let n = bitset_groups.len();
        if n == 0 {
            return None;
        }
        let words = n.div_ceil(64);
        let active_positions: Box<[u8]> = (0..14u8)
            .filter(|&p| active[usize::from(p)])
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let mut len_masks = vec![0u64; 15 * words].into_boxed_slice();
        let mut pos_masks =
            vec![0u64; active_positions.len() * NUM_CLASSES * words].into_boxed_slice();

        for (gi, group) in bitset_groups.iter().enumerate() {
            let (word, bit) = (gi / 64, 1u64 << (gi & 63));
            let min_len = match &group.matcher {
                GroupMatcher::Plain16 { min_len, .. } => usize::from(*min_len),
                GroupMatcher::Bracket16(b) => usize::from(b.min_len),
                _ => unreachable!("validated above"),
            };
            for len in min_len..=14 {
                len_masks[len * words + word] |= bit;
            }
            for (pi, &pos_u8) in active_positions.iter().enumerate() {
                let pos = usize::from(pos_u8);
                let base = pi * NUM_CLASSES * words + word;
                if pos >= min_len {
                    for cls in 0..NUM_CLASSES {
                        pos_masks[base + cls * words] |= bit;
                    }
                    continue;
                }
                match &group.matcher {
                    GroupMatcher::Plain16 { pat, mask, .. } => {
                        if mask[pos] == 0xFF {
                            pos_masks[base + char_class(pat[pos]) * words] |= bit;
                        } else {
                            for cls in 0..NUM_CLASSES {
                                pos_masks[base + cls * words] |= bit;
                            }
                        }
                    }
                    GroupMatcher::Bracket16(b) => {
                        if b.mask[pos] == 0xFF {
                            pos_masks[base + char_class(b.pat[pos]) * words] |= bit;
                        } else if b.any_mask & (1 << pos) != 0 {
                            for cls in 0..NUM_CLASSES {
                                if cls != 37 {
                                    pos_masks[base + cls * words] |= bit;
                                }
                            }
                        } else if let Some(&(_, set)) =
                            b.classes.iter().find(|&&(p, _)| usize::from(p) == pos)
                        {
                            for (cls, &ch) in CLASS_BYTE.iter().enumerate() {
                                if set_contains(&set, ch) {
                                    pos_masks[base + cls * words] |= bit;
                                }
                            }
                        } else {
                            for cls in 0..NUM_CLASSES {
                                pos_masks[base + cls * words] |= bit;
                            }
                        }
                    }
                    _ => unreachable!("validated above"),
                }
            }
        }
        let spans: Box<[(u32, u32)]> = bitset_groups
            .iter()
            .map(|g| {
                let first = if g.row_len == 1 {
                    rows[g.row_start as usize]
                } else {
                    g.row_start
                };
                (first, g.row_len)
            })
            .collect();
        let overflow_requires_non_vin = !overflow_groups.is_empty()
            && overflow_groups
                .iter()
                .all(|g| group_requires_non_vin(&g.matcher));
        Some(Self {
            words,
            active_positions,
            len_masks,
            pos_masks,
            spans,
            overflow: overflow_groups.into_boxed_slice(),
            overflow_requires_non_vin,
        })
    }

    #[cold]
    #[inline(never)]
    fn match_overflow(
        &self,
        db: &Db,
        keys: &str,
        rows: &[u32],
        key_bytes: &[u8],
        hits: &mut Vec<u32>,
    ) {
        let copy_len = key_bytes.len().min(16);
        let mut padded = [0u8; 16];
        // SAFETY: copy_len <= 16 == padded.len() and copy_len <= key_bytes.len().
        unsafe {
            crate::simd::copy_short_nonoverlapping(
                key_bytes.as_ptr(),
                padded.as_mut_ptr(),
                copy_len,
            );
        }
        let key_vec = u128::from_ne_bytes(padded);
        let nl_mask = crate::simd::newline_mask_16(&padded);
        for group in &*self.overflow {
            if group
                .matcher
                .is_match(db, keys, key_bytes, key_vec, nl_mask)
            {
                let start = group.row_start as usize;
                append_rows(hits, &rows[start..start + group.row_len as usize]);
            }
        }
    }

    #[inline]
    fn hits_into(&self, db: &Db, keys: &str, rows: &[u32], key_bytes: &[u8], hits: &mut Vec<u32>) {
        let klen = key_bytes.len();
        let lidx = klen.min(14);
        'bitset: {
            if self.words == 1 {
                let mut mask = self.len_masks[lidx];
                if mask == 0 {
                    break 'bitset;
                }
                debug_assert_eq!(
                    self.pos_masks.len(),
                    self.active_positions.len() * NUM_CLASSES
                );
                let (pos_rows, _) = self.pos_masks.as_chunks::<NUM_CLASSES>();
                for (&pos, row) in self.active_positions.iter().zip(pos_rows) {
                    let p = usize::from(pos);
                    if p >= klen {
                        break;
                    }
                    let cls = char_class(key_bytes[p]);
                    // SAFETY: the compile-time assertion above proves every
                    // CHAR_CLASS entry is strictly less than NUM_CLASSES.
                    mask &= unsafe { *row.get_unchecked(cls) };
                    if mask == 0 {
                        break 'bitset;
                    }
                }
                let ptr = hits.as_mut_ptr();
                let len = hits.len();
                let cap = hits.capacity();
                // SAFETY: `ptr`, `len`, `cap` stay in sync with `hits` via
                // `grow_hits`, and `hits.set_len(len)` commits the final length
                // once after the loop. `len_masks`/`pos_masks` only set bits
                // `< self.spans.len()`, and `try_build` validated every span
                // against `rows.len()`.
                unsafe {
                    let (_, len, _) =
                        emit_bitset_mask(mask, 0, &self.spans, rows, hits, ptr, len, cap);
                    hits.set_len(len);
                }
                break 'bitset;
            }
            if self.words == 2 {
                let mut m0 = self.len_masks[lidx * 2];
                let mut m1 = self.len_masks[lidx * 2 + 1];
                if (m0 | m1) == 0 {
                    break 'bitset;
                }
                debug_assert_eq!(
                    self.pos_masks.len(),
                    self.active_positions.len() * NUM_CLASSES * 2
                );
                let (pos_rows, _) = self.pos_masks.as_chunks::<{ NUM_CLASSES * 2 }>();
                for (&pos, row) in self.active_positions.iter().zip(pos_rows) {
                    let p = usize::from(pos);
                    if p >= klen {
                        break;
                    }
                    let cls = char_class(key_bytes[p]);
                    // SAFETY: the compile-time assertion above proves every
                    // CHAR_CLASS entry is strictly less than NUM_CLASSES.
                    m0 &= unsafe { *row.get_unchecked(cls * 2) };
                    m1 &= unsafe { *row.get_unchecked(cls * 2 + 1) };
                    if (m0 | m1) == 0 {
                        break 'bitset;
                    }
                }
                let ptr = hits.as_mut_ptr();
                let len = hits.len();
                let cap = hits.capacity();
                // SAFETY: `ptr`, `len`, `cap` stay in sync with `hits` via
                // `grow_hits`, and `hits.set_len(len)` commits the final length
                // once after both loops. `len_masks`/`pos_masks` only set bits
                // `< self.spans.len()`, and `try_build` validated every span
                // against `rows.len()`.
                unsafe {
                    let (ptr, len, cap) =
                        emit_bitset_mask(m0, 0, &self.spans, rows, hits, ptr, len, cap);
                    let (_, len, _) =
                        emit_bitset_mask(m1, 64, &self.spans, rows, hits, ptr, len, cap);
                    hits.set_len(len);
                }
                break 'bitset;
            }
            let words = self.words;
            let mut masks = [0u64; 4];
            let lbase = lidx * words;
            let mut any = 0u64;
            for (dst, &src) in masks[..words]
                .iter_mut()
                .zip(&self.len_masks[lbase..lbase + words])
            {
                *dst = src;
                any |= src;
            }
            if any == 0 {
                break 'bitset;
            }
            for (pi, &pos) in self.active_positions.iter().enumerate() {
                let p = usize::from(pos);
                if p >= klen {
                    break;
                }
                let cls = char_class(key_bytes[p]);
                let base = (pi * NUM_CLASSES + cls) * words;
                any = 0;
                for (slot, &word_mask) in masks[..words]
                    .iter_mut()
                    .zip(&self.pos_masks[base..base + words])
                {
                    *slot &= word_mask;
                    any |= *slot;
                }
                if any == 0 {
                    break 'bitset;
                }
            }
            let mut ptr = hits.as_mut_ptr();
            let mut len = hits.len();
            let mut cap = hits.capacity();
            // SAFETY: same invariants as the `words == 1` and `words == 2` arms.
            unsafe {
                for (w, &word_mask) in masks[..words].iter().enumerate() {
                    if word_mask != 0 {
                        (ptr, len, cap) = emit_bitset_mask(
                            word_mask,
                            w * 64,
                            &self.spans,
                            rows,
                            hits,
                            ptr,
                            len,
                            cap,
                        );
                    }
                }
                hits.set_len(len);
            }
        }
        if !self.overflow.is_empty()
            && (!self.overflow_requires_non_vin || has_non_vin_byte(key_bytes))
        {
            self.match_overflow(db, keys, rows, key_bytes, hits);
        }
    }
}

#[derive(Clone)]
struct KeyGroup {
    matcher: GroupMatcher,
    row_start: u32,
    row_len: u32,
}

const _: () = assert!(std::mem::size_of::<KeyGroup>() <= 64);

#[derive(Clone)]
struct Bracket16Data {
    pat: [u8; 16],
    mask: [u8; 16],
    any_mask: u16,
    min_len: u8,
    classes: Box<[(u8, ByteSet)]>,
}

#[derive(Clone)]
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
        let mut matchers: Vec<GroupMatcher> = Vec::new();
        let mut group_counts: Vec<u32> = Vec::new();
        let mut assignments: Vec<(u32, u32)> = Vec::with_capacity(patterns.len());
        let mut by_key: IntMap<u64, usize> =
            IntMap::with_capacity_and_hasher(patterns.len().min(64), Default::default());
        let eligible = db.pattern_element_ok();
        let mut formula_rows = Vec::new();
        let mut rows_sorted_by_id = true;
        let mut keys_has_lowercase = false;
        let mut prev_id = i32::MIN;
        assert!(
            db.patterns().len() < (1 << 25),
            "pattern table exceeds 25-bit packed row index"
        );
        for (i, p) in patterns.iter().enumerate() {
            let raw_key = db.s(p.keys.to_native());
            if raw_key.as_bytes().contains(&b'#') {
                formula_rows.push(start + i as u32);
            }
            if !eligible
                .get(p.elementid.to_native() as usize)
                .copied()
                .unwrap_or(false)
            {
                continue;
            }
            keys_has_lowercase |= crate::decode::has_ascii_lowercase(raw_key.as_bytes());
            let id = p.id.to_native();
            if id < prev_id {
                rows_sorted_by_id = false;
            }
            prev_id = id;
            let key = if p.has_bracket {
                p.keys_regex.to_native()
            } else {
                p.keys.to_native()
            };
            let identity = u64::from(key) * 2 + u64::from(p.has_bracket);
            let group = *by_key.entry(identity).or_insert_with(|| {
                let index = matchers.len();
                let matcher = if p.has_bracket {
                    GroupMatcher::compile_bracket(db.s(key))
                } else {
                    GroupMatcher::compile_plain(key, raw_key.as_bytes())
                };
                matchers.push(matcher);
                group_counts.push(0);
                index
            });
            group_counts[group] += 1;
            let is_fallback = matches!(matchers[group], GroupMatcher::Fallback(_));
            let mask7 = u32::from(pack_used_mask(
                p.has_bracket,
                raw_key.as_bytes(),
                is_fallback,
            ));
            assignments.push((group as u32, ((start + i as u32) << 7) | mask7));
        }
        let mut groups: Vec<KeyGroup> = Vec::with_capacity(matchers.len());
        let mut cursors: Vec<usize> = Vec::with_capacity(matchers.len());
        let mut offset = 0u32;
        for (matcher, count) in matchers.into_iter().zip(group_counts) {
            cursors.push(offset as usize);
            groups.push(KeyGroup {
                matcher,
                row_start: offset,
                row_len: count,
            });
            offset += count;
        }
        // Pad with 3 trailing sentinel words so `emit_bitset_mask` can copy
        // any short span (`2..=4`) ending at the last real row as 4 `u32`s.
        let mut rows = vec![0u32; assignments.len() + 3].into_boxed_slice();
        for (g, row_idx) in assignments {
            let cursor = &mut cursors[g as usize];
            rows[*cursor] = row_idx;
            *cursor += 1;
        }
        #[cfg_attr(test, allow(unused_mut))]
        let mut groups = groups;
        let plan = if let Some(bitset) = BitsetIndex::try_build(&groups, &rows) {
            #[cfg(not(test))]
            {
                groups = Vec::new();
            }
            MatchPlan::Bitset(bitset)
        } else {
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
            MatchPlan::Literals {
                literals: LiteralTable::new(literals),
                positions: positions.into_boxed_slice(),
                fallback,
            }
        };
        Self {
            groups,
            rows,
            plan,
            formula_rows,
            rows_sorted_by_id,
            keys_has_lowercase,
        }
    }

    pub(crate) fn hits_into(&self, db: &Db, keys: &str, hits: &mut Vec<u32>) {
        hits.clear();
        if hits.capacity() < 64 {
            hits.reserve(64);
        }
        let key_bytes = keys.as_bytes();
        match &self.plan {
            MatchPlan::Bitset(bitset) => bitset.hits_into(db, keys, &self.rows, key_bytes, hits),
            MatchPlan::Literals {
                literals,
                positions,
                fallback,
            } => {
                let copy_len = key_bytes.len().min(16);
                let mut padded = [0u8; 16];
                // SAFETY: copy_len <= 16 == padded.len() and copy_len <= key_bytes.len();
                // padded is a fresh non-overlapping stack buffer.
                unsafe {
                    crate::simd::copy_short_nonoverlapping(
                        key_bytes.as_ptr(),
                        padded.as_mut_ptr(),
                        copy_len,
                    );
                }
                let key_vec = u128::from_ne_bytes(padded);
                let nl_mask = crate::simd::newline_mask_16(&padded);
                let candidates = positions
                    .iter()
                    .filter_map(|&(first, last)| {
                        let a = *key_bytes.get(usize::from(first))?;
                        let b = *key_bytes.get(usize::from(last))?;
                        Some(literals.get(literal_pair(
                            usize::from(first),
                            usize::from(last),
                            a,
                            b,
                        )))
                    })
                    .flatten()
                    .chain(fallback);
                for &i in candidates {
                    let group = &self.groups[i as usize];
                    if group
                        .matcher
                        .is_match(db, keys, key_bytes, key_vec, nl_mask)
                    {
                        let start = group.row_start as usize;
                        append_rows(hits, &self.rows[start..start + group.row_len as usize]);
                    }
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
        for h in &mut hits {
            *h >>= 7;
        }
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
            for h in &mut actual {
                *h >>= 7;
            }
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

    #[test]
    fn bitset_index_matches_bruteforce_across_sizes_and_edge_bytes() {
        let Some(db) = Db::try_embedded() else { return };
        let make_plain = |pat_str: &str, row: u32| KeyGroup {
            matcher: GroupMatcher::compile_plain(0, pat_str.as_bytes()),
            row_start: row,
            row_len: 1,
        };
        let make_bracket = |pat_str: &str, row: u32| KeyGroup {
            matcher: GroupMatcher::compile_bracket(&sqlwild_to_regex(pat_str)),
            row_start: row,
            row_len: 1,
        };
        let probes = [
            "",
            "A",
            "01234|6789ABCD",
            "A1B2C|D4E5F6G7",
            "CM826|3A004352",
            "CM82\n|3A004352",
            "CM82&|3A004352",
            "CM82é|3A004352",
            "00000|00000000",
            "ZZZZZ|ZZZZZZZZ",
        ];
        // Exercise 1..=4 word counts, overflow to None at 257, and non-VIN-alphabet rejection.
        for count in [1usize, 64, 65, 128, 256, 257] {
            let mut groups: Vec<KeyGroup> = Vec::with_capacity(count);
            for i in 0..count {
                let g = match i % 5 {
                    0 => make_plain(&format!("{}*", (b'A' + (i % 26) as u8) as char), i as u32),
                    1 => make_plain("CM82*", i as u32),
                    2 => make_bracket("CM82[67]*", i as u32),
                    3 => make_bracket("CM82*[67]", i as u32),
                    _ => make_bracket(
                        &format!("*[0-9]|*[{}]", (b'A' + (i % 26) as u8) as char),
                        i as u32,
                    ),
                };
                groups.push(g);
            }
            let rows: Vec<u32> = (0..count as u32).collect();
            let built = BitsetIndex::try_build(&groups, &rows);
            if count > MAX_BITSET_GROUPS {
                assert!(built.is_none());
                continue;
            }
            let bitset = built.expect("should build bitset index");
            let mut hits = Vec::new();
            for &key in &probes {
                hits.clear();
                bitset.hits_into(db, key, &rows, key.as_bytes(), &mut hits);
                hits.sort_unstable();
                let key_bytes = key.as_bytes();
                let mut padded = [0u8; 16];
                let n = key_bytes.len().min(16);
                padded[..n].copy_from_slice(&key_bytes[..n]);
                let key_vec = u128::from_ne_bytes(padded);
                let nl_mask = crate::simd::newline_mask_16(&padded);
                let mut want: Vec<u32> = groups
                    .iter()
                    .filter(|g| g.matcher.is_match(db, key, key_bytes, key_vec, nl_mask))
                    .flat_map(|g| {
                        let start = g.row_start as usize;
                        rows[start..start + g.row_len as usize].iter().copied()
                    })
                    .collect();
                want.sort_unstable();
                assert_eq!(hits, want, "count={count} key={key:?}");
            }
        }
        // Non-VIN literal rejects BitsetIndex cleanly.
        assert!(BitsetIndex::try_build(&[make_plain("AB-C*", 0)], &[0]).is_none());
        assert!(BitsetIndex::try_build(&[], &[]).is_none());
        // Out-of-bounds spans (and overflowing start + len) are rejected at build time.
        assert!(BitsetIndex::try_build(&[make_plain("AB*", 0)], &[]).is_none());
        let overflow_span = KeyGroup {
            matcher: GroupMatcher::compile_plain(0, b"AB*"),
            row_start: u32::MAX,
            row_len: 1,
        };
        assert!(BitsetIndex::try_build(&[overflow_span], &[0, 1, 2, 3]).is_none());
        // Check a broad slice of real schemas in the embedded DB.
        let mut checked_schemas = 0usize;
        let real_keys = [
            "CM826|3A004352",
            "1ET5D|FC10312",
            "3E1EA|7JF00000",
            "ABCDE|FGHIJKLM",
            "00000|00000000",
            "AAAAA|AAAAAAAA",
            "CM82\n|3A004352",
            "CM82&|3A004352",
        ];
        let mut seen_sids = crate::hash::IntSet::default();
        for wmi in db.wmis() {
            for link in db.wmi_vinschema_for(wmi.id.to_native()) {
                let sid = link.vinschemaid.to_native();
                if !seen_sids.insert(sid) {
                    continue;
                }
                let Some(index) = db.pattern_index(sid) else {
                    continue;
                };
                if !matches!(index.plan, MatchPlan::Bitset(_)) {
                    continue;
                }
                for &key in &real_keys {
                    let mut got = index.hits(db, key);
                    got.sort_unstable();
                    let key_bytes = key.as_bytes();
                    let mut padded = [0u8; 16];
                    let n = key_bytes.len().min(16);
                    padded[..n].copy_from_slice(&key_bytes[..n]);
                    let key_vec = u128::from_ne_bytes(padded);
                    let nl_mask = crate::simd::newline_mask_16(&padded);
                    let mut want: Vec<u32> = index
                        .groups
                        .iter()
                        .filter(|g| g.matcher.is_match(db, key, key_bytes, key_vec, nl_mask))
                        .flat_map(|g| {
                            let start = g.row_start as usize;
                            index.rows[start..start + g.row_len as usize]
                                .iter()
                                .map(|&packed| packed >> 7)
                        })
                        .collect();
                    want.sort_unstable();
                    assert_eq!(got, want, "schema={sid} key={key:?}");
                }
                checked_schemas += 1;
                if checked_schemas >= 128 {
                    break;
                }
            }
            if checked_schemas >= 128 {
                break;
            }
        }
        assert!(checked_schemas > 32, "expected real bitset schemas");
    }

    #[test]
    fn bitset_with_overflow_matches_normal_and_non_vin_keys() {
        let Some(db) = Db::try_embedded() else { return };
        let groups = vec![
            KeyGroup {
                matcher: GroupMatcher::compile_plain(0, b"AB12"),
                row_start: 0,
                row_len: 1,
            },
            KeyGroup {
                matcher: GroupMatcher::compile_plain(0, b"ZZ#9"),
                row_start: 1,
                row_len: 1,
            },
            KeyGroup {
                matcher: GroupMatcher::compile_plain(0, b"ab12"),
                row_start: 2,
                row_len: 1,
            },
        ];
        let rows = [10u32, 20, 30];
        let bitset = BitsetIndex::try_build(&groups, &rows).expect("splits into bitset + overflow");
        assert_eq!(bitset.overflow.len(), 2);
        assert!(bitset.overflow_requires_non_vin);
        let mut hits = Vec::new();
        for (key, expected) in [
            ("AB12|34", vec![10]),
            ("ZZ#9|00", vec![20]),
            ("ab12|34", vec![30]),
            ("NONE|00", vec![]),
        ] {
            hits.clear();
            bitset.hits_into(db, key, &rows, key.as_bytes(), &mut hits);
            hits.sort_unstable();
            assert_eq!(hits, expected, "key={key:?}");
        }
    }

    #[test]
    fn bitset_emit_inline_and_short_and_long_spans() {
        let Some(db) = Db::try_embedded() else { return };
        let rows: Vec<u32> = (0..15).map(|i| 100 + i).collect();
        let groups = vec![
            KeyGroup {
                matcher: GroupMatcher::compile_plain(0, b"AA"),
                row_start: 0,
                row_len: 1,
            },
            KeyGroup {
                matcher: GroupMatcher::compile_plain(0, b"BB"),
                row_start: 1,
                row_len: 2,
            },
            KeyGroup {
                matcher: GroupMatcher::compile_plain(0, b"CC"),
                row_start: 3,
                row_len: 3,
            },
            KeyGroup {
                matcher: GroupMatcher::compile_plain(0, b"DD"),
                row_start: 6,
                row_len: 4,
            },
            KeyGroup {
                matcher: GroupMatcher::compile_plain(0, b"EE"),
                row_start: 10,
                row_len: 5,
            },
            KeyGroup {
                matcher: GroupMatcher::compile_plain(0, b"FF"),
                row_start: 15,
                row_len: 0,
            },
        ];
        let bitset = BitsetIndex::try_build(&groups, &rows).expect("builds bitset index");
        assert_eq!(bitset.spans[0], (100, 1));
        let mut hits = Vec::new();
        for (key, expected) in [
            ("AA", vec![100]),
            ("BB", vec![101, 102]),
            ("CC", vec![103, 104, 105]),
            ("DD", vec![106, 107, 108, 109]),
            ("EE", vec![110, 111, 112, 113, 114]),
            ("FF", vec![]),
        ] {
            hits.clear();
            bitset.hits_into(db, key, &rows, key.as_bytes(), &mut hits);
            assert_eq!(hits, expected, "key={key:?}");
        }
        assert!(bitset.spans.iter().all(|&(_, len)| len >= 1));
    }

    #[test]
    fn keys_has_lowercase_tracks_eligible_schema_keys_and_embedded_db() {
        for (defs, expected) in [
            (
                &[("AB*", None, 1), ("CD[0-9]", Some("^CD[0-9].*"), 1)][..],
                false,
            ),
            (&[("", None, 1)][..], false),
            (&[("AB*", None, 1), ("Cd*", None, 1)][..], true),
            (&[("ab*", None, 1)][..], true),
            (&[("AB*", None, 1), ("ab*", None, 2)][..], false),
            (&[("0123456789ABCDEF", None, 1)][..], false),
            (&[("0123456789ABCDEf", None, 1)][..], true),
        ] {
            let db = indexed_db(defs);
            let index = db.pattern_index(1).unwrap();
            assert_eq!(index.keys_has_lowercase, expected, "defs={defs:?}");
        }
        let Some(db) = Db::try_embedded() else { return };
        let eligible = db.pattern_element_ok();
        let mut seen_sids = crate::hash::IntSet::default();
        let mut checked = 0usize;
        for wmi in db.wmis() {
            for link in db.wmi_vinschema_for(wmi.id.to_native()) {
                let sid = link.vinschemaid.to_native();
                if !seen_sids.insert(sid) {
                    continue;
                }
                let Some(index) = db.pattern_index(sid) else {
                    continue;
                };
                let expected = db.patterns_for(sid).iter().any(|p| {
                    eligible
                        .get(p.elementid.to_native() as usize)
                        .copied()
                        .unwrap_or(false)
                        && crate::decode::has_ascii_lowercase(db.s(p.keys.to_native()).as_bytes())
                });
                assert_eq!(index.keys_has_lowercase, expected, "schema={sid}");
                checked += 1;
            }
        }
        assert!(checked > 100, "expected real schemas, saw {checked}");
    }

    #[test]
    fn emit_bitset_mask_handles_sentinel_padding_and_exact_capacities() {
        // Reject unpadded short spans (2..=3) where reading 4 words would pass rows.len().
        for len in 2..=3u32 {
            let rows: Vec<u32> = (0..len).collect();
            let group = KeyGroup {
                matcher: GroupMatcher::compile_plain(0, b"AA"),
                row_start: 0,
                row_len: len,
            };
            assert!(
                BitsetIndex::try_build(&[group], &rows).is_none(),
                "unpadded len={len} must be rejected"
            );
        }
        // len=4 fits exactly in 4 words without trailing padding.
        let rows4: Vec<u32> = (0..4).collect();
        let group4 = KeyGroup {
            matcher: GroupMatcher::compile_plain(0, b"AA"),
            row_start: 0,
            row_len: 4,
        };
        assert!(BitsetIndex::try_build(&[group4], &rows4).is_some());

        // Single-span checks ending right at the 3 trailing sentinel words.
        for n in [1usize, 2, 3, 4, 5, 8, 20] {
            let mut rows: Vec<u32> = (0..n as u32).map(|i| 1000 + i).collect();
            rows.extend_from_slice(&[0, 0, 0]);
            let expected: Vec<u32> = rows[..n].to_vec();
            let span_entry = if n == 1 { (rows[0], 1) } else { (0, n as u32) };
            let spans = [(span_entry.0, span_entry.1)];
            for prefix_len in [0usize, 3] {
                for spare in [0usize, 1, 2, 3, 4, 5, n, n + 4] {
                    let mut hits = Vec::with_capacity(prefix_len + spare);
                    hits.extend((0..prefix_len as u32).map(|i| 500 + i));
                    let mut want = hits.clone();
                    want.extend_from_slice(&expected);
                    let ptr = hits.as_mut_ptr();
                    let len = hits.len();
                    let cap = hits.capacity();
                    // SAFETY: `spans` matches `rows` (with 3 trailing sentinel words),
                    // and `hits.set_len(new_len)` commits the initialized range.
                    unsafe {
                        let (_, new_len, new_cap) =
                            emit_bitset_mask(1, 0, &spans, &rows, &mut hits, ptr, len, cap);
                        hits.set_len(new_len);
                        assert_eq!(new_cap, hits.capacity());
                    }
                    assert_eq!(
                        hits.len(),
                        want.len(),
                        "n={n} prefix={prefix_len} spare={spare}"
                    );
                    assert!(hits.capacity() >= hits.len());
                    assert_eq!(hits, want, "n={n} prefix={prefix_len} spare={spare}");
                }
            }
        }

        // Multi-bit mask combining all span lengths (exercises next-span prefetch).
        let lengths = [1usize, 2, 3, 4, 5, 8, 20];
        let mut rows = Vec::new();
        let mut spans = Vec::new();
        let mut expected = Vec::new();
        let mut next_val = 10u32;
        for &n in &lengths {
            let start = rows.len() as u32;
            for _ in 0..n {
                rows.push(next_val);
                expected.push(next_val);
                next_val += 1;
            }
            if n == 1 {
                spans.push((rows[start as usize], 1));
            } else {
                spans.push((start, n as u32));
            }
        }
        rows.extend_from_slice(&[0, 0, 0]);
        let mask = (1u64 << lengths.len()) - 1;
        let mut hits = Vec::with_capacity(2);
        let ptr = hits.as_mut_ptr();
        let len = hits.len();
        let cap = hits.capacity();
        // SAFETY: all spans are valid with 3 trailing sentinel words on `rows`.
        unsafe {
            let (_, new_len, _) =
                emit_bitset_mask(mask, 0, &spans, &rows, &mut hits, ptr, len, cap);
            hits.set_len(new_len);
        }
        assert_eq!(hits, expected);
    }
}
