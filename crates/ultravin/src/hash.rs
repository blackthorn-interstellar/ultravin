//! A tiny FxHash-style hasher for the decode hot path's small integer-keyed
//! maps and sets (element ids, attribute pairs). The default `HashMap` uses
//! SipHash — DoS-resistant but ~10× slower than needed for trusted, tiny integer
//! keys. Every use here is membership or an order-independent/explicitly-sorted
//! reduction, so the weaker hash never changes decode output, only its speed.
//!
//! This is the well-known FxHash (rustc's own internal hasher), inlined to avoid
//! a dependency.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::mem::MaybeUninit;

const SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

#[derive(Default)]
pub struct FxHasher {
    hash: u64,
}

impl FxHasher {
    #[inline]
    fn add(&mut self, i: u64) {
        self.hash = (self.hash.rotate_left(5) ^ i).wrapping_mul(SEED);
    }
}

impl Hasher for FxHasher {
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let (words, mut rest) = bytes.as_chunks::<8>();
        for word in words {
            self.add(u64::from_ne_bytes(*word));
        }
        if rest.len() >= 4 {
            let (head, tail) = rest.split_at(4);
            self.add(u32::from_ne_bytes(head.try_into().unwrap()) as u64);
            rest = tail;
        }
        if rest.len() >= 2 {
            let (head, tail) = rest.split_at(2);
            self.add(u16::from_ne_bytes(head.try_into().unwrap()) as u64);
            rest = tail;
        }
        if let Some(&b) = rest.first() {
            self.add(b as u64);
        }
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add(i as u64);
    }
    #[inline]
    fn write_i32(&mut self, i: i32) {
        self.add(i as u32 as u64);
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }
    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }
}

pub type FxBuildHasher = BuildHasherDefault<FxHasher>;
/// `HashMap` with the fast integer hasher.
pub type IntMap<K, V> = HashMap<K, V, FxBuildHasher>;
/// `HashSet` with the fast integer hasher.
pub type IntSet<K> = HashSet<K, FxBuildHasher>;

/// Element ids in vPIC fit in a small dense range. Keep those memberships on
/// the stack; an ordinary set preserves behavior for future or external ids.
#[derive(Clone, Default)]
pub(crate) struct ElementSet {
    bits: [u64; 4],
    other: IntSet<i32>,
}

impl ElementSet {
    #[inline]
    pub(crate) fn insert(&mut self, id: i32) -> bool {
        if let Some(word) = self.bits.get_mut(id as usize / 64) {
            let mask = 1 << (id as u32 % 64);
            let fresh = *word & mask == 0;
            *word |= mask;
            fresh
        } else {
            self.other.insert(id)
        }
    }

    #[inline]
    pub(crate) fn contains(&self, id: &i32) -> bool {
        if let Some(word) = self.bits.get(*id as usize / 64) {
            *word & (1 << (*id as u32 % 64)) != 0
        } else {
            self.other.contains(id)
        }
    }

    #[inline]
    pub(crate) fn contains_mask(&self, mask: &[u64; 4]) -> bool {
        ((mask[0] & !self.bits[0])
            | (mask[1] & !self.bits[1])
            | (mask[2] & !self.bits[2])
            | (mask[3] & !self.bits[3]))
            == 0
    }

    #[inline]
    pub(crate) fn intersects_bits(&self, bits: &[u64; 4]) -> bool {
        ((self.bits[0] & bits[0])
            | (self.bits[1] & bits[1])
            | (self.bits[2] & bits[2])
            | (self.bits[3] & bits[3]))
            != 0
    }

    #[inline]
    pub(crate) fn has_other(&self) -> bool {
        !self.other.is_empty()
    }

    #[inline]
    pub(crate) fn from_bits(bits: [u64; 4]) -> Self {
        Self {
            bits,
            other: IntSet::default(),
        }
    }

    #[inline]
    pub(crate) fn without_mask(&self, mask: &[u64; 4]) -> Self {
        Self {
            bits: [
                self.bits[0] & !mask[0],
                self.bits[1] & !mask[1],
                self.bits[2] & !mask[2],
                self.bits[3] & !mask[3],
            ],
            other: self.other.clone(),
        }
    }
}

impl FromIterator<i32> for ElementSet {
    fn from_iter<T: IntoIterator<Item = i32>>(iter: T) -> Self {
        let mut set = Self::default();
        for id in iter {
            set.insert(id);
        }
        set
    }
}

/// Best item index per element. A 32-byte `present` bitmap guards the
/// uninitialized 256-slot table so creating an index clears 32 bytes instead of
/// 512. `u16::MAX` marks a slot whose index lives in `other`. Larger or
/// negative element ids use the fallback rather than aliasing a slot.
pub(crate) struct ElementIndex {
    present: [u64; 4],
    slots: [MaybeUninit<u16>; 256],
    other: IntMap<i32, usize>,
}

impl Default for ElementIndex {
    #[inline]
    fn default() -> Self {
        Self {
            present: [0; 4],
            slots: [const { MaybeUninit::uninit() }; 256],
            other: IntMap::default(),
        }
    }
}

impl ElementIndex {
    const OVERFLOW: u16 = u16::MAX;

    #[cold]
    #[inline(never)]
    fn get_overflow(&self, id: &i32) -> Option<usize> {
        self.other.get(id).copied()
    }

    #[inline]
    pub(crate) fn get(&self, id: &i32) -> Option<usize> {
        let idx = *id as usize;
        if let Some(&word) = self.present.get(idx / 64) {
            if word & (1u64 << (idx % 64)) == 0 {
                return None;
            }
            // SAFETY: bit `idx` is set in `self.present`, so `self.slots[idx]`
            // was initialized by `insert`.
            let slot = unsafe { self.slots[idx].assume_init() };
            if slot == Self::OVERFLOW {
                self.get_overflow(id)
            } else {
                Some(usize::from(slot))
            }
        } else {
            self.get_overflow(id)
        }
    }

    #[cold]
    #[inline(never)]
    fn remove_overflow(&mut self, id: i32) {
        self.other.remove(&id);
    }

    /// Fast insert when the caller guarantees `index < Self::OVERFLOW` (e.g.
    /// `items.len() <= 256` during `dedup_per_element`). Returns `Some(old)`
    /// if `id` was already present, or `None` on first insert.
    #[inline]
    pub(crate) fn insert_inline(&mut self, id: i32, index: usize) -> Option<usize> {
        debug_assert!(index < usize::from(Self::OVERFLOW));
        let idx = id as usize;
        if let Some(word) = self.present.get_mut(idx / 64) {
            let mask = 1u64 << (idx % 64);
            if *word & mask != 0 {
                // SAFETY: present bit guarantees `self.slots[idx]` was initialized.
                return Some(usize::from(unsafe { self.slots[idx].assume_init() }));
            }
            *word |= mask;
            self.slots[idx].write(index as u16);
            None
        } else {
            self.other.insert(id, index)
        }
    }

    /// Overwrite an existing entry known to hold a non-overflow inline slot
    /// (caller guarantees `index < Self::OVERFLOW`).
    #[inline]
    pub(crate) fn replace_inline(&mut self, id: i32, index: usize) {
        debug_assert!(index < usize::from(Self::OVERFLOW));
        let idx = id as usize;
        if idx < 256 {
            debug_assert!(self.present[idx / 64] & (1u64 << (idx % 64)) != 0);
            self.slots[idx].write(index as u16);
        } else {
            self.other.insert(id, index);
        }
    }

    #[inline]
    pub(crate) fn insert(&mut self, id: i32, index: usize) {
        let idx = id as usize;
        if let Some(word) = self.present.get_mut(idx / 64) {
            let mask = 1u64 << (idx % 64);
            let was_present = *word & mask != 0;
            *word |= mask;
            if index < usize::from(Self::OVERFLOW) {
                if was_present {
                    // SAFETY: `was_present` means `self.slots[idx]` was
                    // initialized by an earlier `insert`.
                    if unsafe { self.slots[idx].assume_init() } == Self::OVERFLOW {
                        self.remove_overflow(id);
                    }
                }
                self.slots[idx].write(index as u16);
            } else {
                self.slots[idx].write(Self::OVERFLOW);
                self.other.insert(id, index);
            }
        } else {
            self.other.insert(id, index);
        }
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = usize> + '_ {
        (0..4)
            .flat_map(move |word_idx| {
                let mut bits = self.present[word_idx];
                std::iter::from_fn(move || {
                    if bits == 0 {
                        return None;
                    }
                    let tz = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    let idx = word_idx * 64 + tz;
                    // SAFETY: bit `idx` is set in `self.present`, so
                    // `self.slots[idx]` was initialized by `insert`.
                    Some(unsafe { self.slots[idx].assume_init() })
                })
            })
            .filter(|&slot| slot != Self::OVERFLOW)
            .map(usize::from)
            .chain(self.other.values().copied())
    }
}

/// Flat single-load element-id -> column-index lookup for batch-scoped tables
/// such as `ids::decode_chunks_at` (built once per batch, queried per item).
/// Keeps per-row `ElementIndex` on the 32-byte bitmap path.
pub(crate) struct DenseElementLookup {
    slots: [u16; 256],
    other: IntMap<i32, usize>,
}

impl Default for DenseElementLookup {
    #[inline]
    fn default() -> Self {
        Self {
            slots: [Self::EMPTY; 256],
            other: IntMap::default(),
        }
    }
}

impl DenseElementLookup {
    const EMPTY: u16 = u16::MAX;
    const OVERFLOW: u16 = u16::MAX - 1;

    #[cold]
    #[inline(never)]
    fn get_overflow(&self, id: i32) -> Option<usize> {
        self.other.get(&id).copied()
    }

    #[inline]
    pub(crate) fn get(&self, id: i32) -> Option<usize> {
        if let Some(&slot) = self.slots.get(id as usize) {
            if slot == Self::EMPTY {
                None
            } else if slot != Self::OVERFLOW {
                Some(usize::from(slot))
            } else {
                self.get_overflow(id)
            }
        } else {
            self.get_overflow(id)
        }
    }

    #[inline]
    pub(crate) fn insert(&mut self, id: i32, index: usize) {
        if let Some(slot) = self.slots.get_mut(id as usize) {
            if index < usize::from(Self::OVERFLOW) {
                if *slot == Self::OVERFLOW {
                    self.other.remove(&id);
                }
                *slot = index as u16;
            } else {
                *slot = Self::OVERFLOW;
                self.other.insert(id, index);
            }
        } else {
            self.other.insert(id, index);
        }
    }
}

#[cfg(test)]
mod element_collection_tests {
    use super::*;

    #[test]
    fn dense_element_lookup_handles_inline_overwrite_overflow_and_bounds() {
        let mut table = DenseElementLookup::default();
        assert_eq!(table.get(0), None);
        assert_eq!(table.get(255), None);
        assert_eq!(table.get(256), None);
        assert_eq!(table.get(-1), None);

        table.insert(26, 3);
        table.insert(255, 70_000);
        table.insert(256, 4);
        table.insert(-5, 9);
        assert_eq!(table.get(26), Some(3));
        assert_eq!(table.get(255), Some(70_000));
        assert_eq!(table.get(256), Some(4));
        assert_eq!(table.get(-5), Some(9));

        table.insert(26, 70_001);
        assert_eq!(table.get(26), Some(70_001));
        table.insert(26, 12);
        assert_eq!(table.get(26), Some(12));
        assert!(!table.other.contains_key(&26));
    }

    #[test]
    fn string_keys_can_be_looked_up_through_borrowed_text() {
        let keys = [
            "",
            "a",
            "1234567",
            "12345678",
            "123456789",
            "0123456789abcdefg",
            "é日本語",
        ];
        let map: HashMap<String, usize, FxBuildHasher> = keys
            .iter()
            .enumerate()
            .map(|(i, key)| (key.to_string(), i))
            .collect();
        for (i, key) in keys.iter().enumerate() {
            assert_eq!(map.get(*key), Some(&i));
        }
        assert_eq!(map.get("1234567890"), None);
    }

    #[test]
    fn memberships_cover_inline_boundaries_and_external_ids() {
        let ids = [
            i32::MIN,
            -1,
            0,
            1,
            63,
            64,
            127,
            128,
            191,
            192,
            254,
            255,
            256,
            100_000,
            i32::MAX,
        ];
        let mut actual = ElementSet::default();
        let mut expected = IntSet::default();
        for id in ids.into_iter().chain(ids.into_iter().rev()) {
            assert_eq!(actual.insert(id), expected.insert(id));
            for probe in ids {
                assert_eq!(actual.contains(&probe), expected.contains(&probe));
            }
        }
        let collected: ElementSet = ids.into_iter().collect();
        for id in ids {
            assert!(collected.contains(&id));
        }
    }

    #[test]
    fn best_indices_preserve_replacements_and_fallback_values() {
        let ids = [i32::MIN, -1, 0, 63, 64, 255, 256, 100_000, i32::MAX];
        let mut actual = ElementIndex::default();
        let mut expected = IntMap::default();
        for (i, id) in ids.into_iter().chain(ids.into_iter().rev()).enumerate() {
            actual.insert(id, i);
            expected.insert(id, i);
            for probe in ids {
                assert_eq!(actual.get(&probe), expected.get(&probe).copied());
            }
        }
        let mut got: Vec<_> = actual.values().collect();
        let mut want: Vec<_> = expected.values().copied().collect();
        got.sort_unstable();
        want.sort_unstable();
        assert_eq!(got, want);
    }

    #[test]
    fn best_indices_handle_u16_overflow_and_overwrite_back_to_inline() {
        let mut actual = ElementIndex::default();
        let mut expected = IntMap::default();
        let ops = [
            (0, usize::from(u16::MAX - 2)),
            (1, usize::from(u16::MAX - 1)),
            (2, usize::from(u16::MAX)),
            (255, 1_000_000),
            (256, 2_000_000),
            (1, 42),
            (2, 7),
            (255, usize::from(u16::MAX - 1) + 5),
        ];
        for (id, index) in ops {
            actual.insert(id, index);
            expected.insert(id, index);
            for probe in [0, 1, 2, 3, 255, 256] {
                assert_eq!(actual.get(&probe), expected.get(&probe).copied());
            }
            let mut got: Vec<_> = actual.values().collect();
            let mut want: Vec<_> = expected.values().copied().collect();
            got.sort_unstable();
            want.sort_unstable();
            assert_eq!(got, want);
        }
    }
}
