//! The element list of a [`DecodeResult`](crate::DecodeResult).

use std::borrow::Cow;
use std::sync::Arc;

use crate::DecodedElement;

/// Sentinel stored in `owned_len` when the exact set of elements holding
/// `Cow::Owned` strings is unknown (or exceeds [`OWNED_INLINE_CAP`]).
pub(crate) const OWNED_UNKNOWN: u8 = u8::MAX;
pub(crate) const OWNED_INLINE_CAP: usize = 3;

/// Up to [`OWNED_INLINE_CAP`] indices of elements that may own heap strings,
/// packed into the trailing padding bytes of `Repr::Owned`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct OwnedInline {
    pub(crate) idx: [u16; OWNED_INLINE_CAP],
    pub(crate) len: u8,
}

impl OwnedInline {
    pub(crate) const EMPTY: Self = Self {
        idx: [0; OWNED_INLINE_CAP],
        len: 0,
    };
    pub(crate) const UNKNOWN: Self = Self {
        idx: [0; OWNED_INLINE_CAP],
        len: OWNED_UNKNOWN,
    };

    #[inline(always)]
    pub(crate) fn record(&mut self, index: usize) {
        let len = usize::from(self.len);
        if len < OWNED_INLINE_CAP {
            if let Ok(i) = u16::try_from(index) {
                self.idx[len] = i;
                self.len += 1;
                return;
            }
        }
        self.len = OWNED_UNKNOWN;
    }
}

/// Indices of elements in a [`SharedElements`] list that may hold `Cow::Owned`
/// strings, so dropping the last reference skips scanning borrowed records.
#[derive(Clone, Debug, PartialEq, Eq)]
enum OwnedSet {
    Inline {
        len: u8,
        idx: [u16; OWNED_INLINE_CAP],
    },
    Heap(Box<[u16]>),
    Unknown,
}

impl OwnedSet {
    fn from_inline(idx: [u16; OWNED_INLINE_CAP], len: u8) -> Self {
        if len == OWNED_UNKNOWN || usize::from(len) > OWNED_INLINE_CAP {
            Self::Unknown
        } else {
            Self::Inline { len, idx }
        }
    }

    fn from_elements(elements: &[DecodedElement<'_>]) -> Self {
        if elements.is_empty() {
            return Self::Inline {
                len: 0,
                idx: [0; OWNED_INLINE_CAP],
            };
        }
        if elements.len() > usize::from(u16::MAX) {
            return Self::Unknown;
        }
        let mut inline = [0u16; OWNED_INLINE_CAP];
        let mut count = 0usize;
        let mut heap: Option<Vec<u16>> = None;
        for (i, el) in elements.iter().enumerate() {
            if !has_owned_text(el) {
                continue;
            }
            let idx = i as u16;
            if let Some(vec) = &mut heap {
                vec.push(idx);
            } else if count < OWNED_INLINE_CAP {
                inline[count] = idx;
                count += 1;
            } else {
                let mut vec = Vec::with_capacity(OWNED_INLINE_CAP + 4);
                vec.extend_from_slice(&inline);
                vec.push(idx);
                heap = Some(vec);
            }
        }
        match heap {
            Some(vec) => Self::Heap(vec.into_boxed_slice()),
            None => Self::Inline {
                len: count as u8,
                idx: inline,
            },
        }
    }
}

#[inline(always)]
pub(crate) fn has_owned_text(el: &DecodedElement<'_>) -> bool {
    matches!(el.value, Cow::Owned(_))
        || matches!(el.attribute_id, Cow::Owned(_))
        || matches!(el.source, Cow::Owned(_))
        || matches!(el.keys, Cow::Owned(_))
}

#[inline(always)]
fn clear_with_owned_indices(elements: &mut Vec<DecodedElement<'_>>, indices: &[u16]) {
    let len = elements.len();
    if len == 0 {
        return;
    }
    // SAFETY: `len` is zeroed first so each element is dropped at most once
    // even if a drop panics; callers guarantee `indices` are distinct, `< len`,
    // and cover every element holding `Cow::Owned` strings.
    unsafe {
        elements.set_len(0);
        let base = elements.as_mut_ptr();
        for &idx in indices {
            let i = usize::from(idx);
            debug_assert!(i < len);
            if i < len {
                std::ptr::drop_in_place(base.add(i));
            }
        }
    }
}

#[inline(always)]
fn clear_with_owned_inline(
    elements: &mut Vec<DecodedElement<'_>>,
    owned: [u16; OWNED_INLINE_CAP],
    owned_len: u8,
) {
    if elements.is_empty() {
        return;
    }
    if owned_len == OWNED_UNKNOWN || usize::from(owned_len) > OWNED_INLINE_CAP {
        crate::clear_elements(elements);
        return;
    }
    clear_with_owned_indices(elements, &owned[..usize::from(owned_len)]);
}

#[inline(always)]
fn clear_with_owned(elements: &mut Vec<DecodedElement<'_>>, owned: &OwnedSet) {
    if elements.is_empty() {
        return;
    }
    match owned {
        OwnedSet::Inline { len, idx } => clear_with_owned_inline(elements, *idx, *len),
        OwnedSet::Heap(idx) => clear_with_owned_indices(elements, idx),
        OwnedSet::Unknown => crate::clear_elements(elements),
    }
}

/// A result's elements: a list of its own, or one shared with other results.
///
/// A native stream's result cache gives every VIN that hits an entry the
/// entry's list instead of a copy. Either way it reads as a slice of
/// [`DecodedElement`] and compares, prints and serializes like a `Vec`;
/// like [`Cow`](std::borrow::Cow), [`Elements::to_mut`] and
/// [`Elements::into_vec`] copy a shared list first.
#[derive(Clone, Default)]
pub struct Elements<'a>(Repr<'a>);

#[derive(Clone)]
struct SharedElements<'a> {
    elements: Vec<DecodedElement<'a>>,
    owned: OwnedSet,
}

impl Drop for SharedElements<'_> {
    fn drop(&mut self) {
        clear_with_owned(&mut self.elements, &self.owned);
    }
}

#[derive(Clone)]
enum Repr<'a> {
    Owned {
        elements: Vec<DecodedElement<'a>>,
        owned: [u16; OWNED_INLINE_CAP],
        owned_len: u8,
    },
    Shared(Arc<SharedElements<'a>>),
}

// `owned` ([u16; 3], 6 B) + `owned_len` (u8, 1 B) fit inside the 7 trailing
// padding bytes of `Repr::Owned` next to `Vec` (24 B) + enum tag (1 B).
const _: () = assert!(std::mem::size_of::<Elements<'_>>() == 32);

impl Default for Repr<'_> {
    fn default() -> Self {
        Self::Owned {
            elements: Vec::new(),
            owned: [0; OWNED_INLINE_CAP],
            owned_len: 0,
        }
    }
}

impl Drop for Elements<'_> {
    fn drop(&mut self) {
        if let Repr::Owned {
            elements,
            owned,
            owned_len,
        } = &mut self.0
        {
            clear_with_owned_inline(elements, *owned, *owned_len);
        }
    }
}

impl<'a> Elements<'a> {
    /// Wrap a vector together with the tracked inline owned-element indices.
    pub(crate) fn from_vec_with_owned(
        elements: Vec<DecodedElement<'a>>,
        owned: OwnedInline,
    ) -> Self {
        #[cfg(debug_assertions)]
        if owned.len != OWNED_UNKNOWN {
            let n = usize::from(owned.len);
            assert!(n <= OWNED_INLINE_CAP);
            let mut cursor = 0usize;
            let mut prev: Option<usize> = None;
            for &idx in &owned.idx[..n] {
                let i = usize::from(idx);
                assert!(i < elements.len());
                assert!(prev.is_none_or(|p| i > p));
                assert!(has_owned_text(&elements[i]));
                for el in &elements[cursor..i] {
                    assert!(!has_owned_text(el));
                }
                prev = Some(i);
                cursor = i + 1;
            }
            for el in &elements[cursor..] {
                assert!(!has_owned_text(el));
            }
        }
        Self(Repr::Owned {
            elements,
            owned: owned.idx,
            owned_len: owned.len,
        })
    }

    /// The list, copied first if another result shares it.
    pub fn to_mut(&mut self) -> &mut Vec<DecodedElement<'a>> {
        if let Repr::Shared(shared) = &self.0 {
            self.0 = Repr::Owned {
                elements: shared.elements.clone(),
                owned: [0; OWNED_INLINE_CAP],
                owned_len: OWNED_UNKNOWN,
            };
        }
        match &mut self.0 {
            Repr::Owned {
                elements,
                owned,
                owned_len,
            } => {
                *owned = [0; OWNED_INLINE_CAP];
                *owned_len = OWNED_UNKNOWN;
                elements
            }
            Repr::Shared(_) => unreachable!("made owned above"),
        }
    }

    /// The list, copied if another result shares it.
    pub fn into_vec(mut self) -> Vec<DecodedElement<'a>> {
        match std::mem::take(&mut self.0) {
            Repr::Owned { elements, .. } => elements,
            Repr::Shared(shared) => match Arc::try_unwrap(shared) {
                Ok(mut inner) => std::mem::take(&mut inner.elements),
                Err(shared) => shared.elements.clone(),
            },
        }
    }

    /// How many elements the list has room for, shared or not.
    pub fn capacity(&self) -> usize {
        match &self.0 {
            Repr::Owned { elements, .. } => elements.capacity(),
            Repr::Shared(shared) => shared.elements.capacity(),
        }
    }

    pub(crate) fn is_shared(&self) -> bool {
        matches!(self.0, Repr::Shared(_))
    }

    /// Whether both share one list.
    pub(crate) fn shares(&self, other: &Self) -> bool {
        matches!((&self.0, &other.0), (Repr::Shared(a), Repr::Shared(b)) if Arc::ptr_eq(a, b))
    }

    /// Share the list without copying it, and return another handle to it.
    pub(crate) fn share(&mut self) -> Self {
        if let Repr::Owned {
            elements,
            owned,
            owned_len,
        } = &mut self.0
        {
            let elements = std::mem::take(elements);
            let owned_set = if *owned_len == OWNED_UNKNOWN {
                OwnedSet::from_elements(&elements)
            } else {
                OwnedSet::from_inline(*owned, *owned_len)
            };
            self.0 = Repr::Shared(Arc::new(SharedElements {
                elements,
                owned: owned_set,
            }));
        }
        self.clone()
    }

    /// Deep-copy the element list into a brand-new `Arc<SharedElements>` so
    /// the returned handle never shares a refcount cache line with `self`.
    pub(crate) fn clone_private(&self) -> Self {
        let (elements, owned) = match &self.0 {
            Repr::Shared(shared) => (shared.elements.clone(), shared.owned.clone()),
            Repr::Owned {
                elements,
                owned,
                owned_len,
            } => {
                let cloned = elements.clone();
                let owned_set = if *owned_len == OWNED_UNKNOWN {
                    OwnedSet::from_elements(&cloned)
                } else {
                    OwnedSet::from_inline(*owned, *owned_len)
                };
                (cloned, owned_set)
            }
        };
        Self(Repr::Shared(Arc::new(SharedElements { elements, owned })))
    }

    /// Empty the list for reuse, preserving its allocation unless capacity
    /// exceeds [`crate::MAX_RETAINED_ELEMENTS`].
    pub(crate) fn clear_for_reuse(&mut self) {
        match &mut self.0 {
            Repr::Owned {
                elements,
                owned,
                owned_len,
            } => {
                clear_with_owned_inline(elements, *owned, *owned_len);
                *owned = [0; OWNED_INLINE_CAP];
                *owned_len = 0;
                if elements.capacity() > crate::MAX_RETAINED_ELEMENTS {
                    *elements = Vec::new();
                }
            }
            Repr::Shared(_) => {
                self.0 = Repr::default();
            }
        }
    }

    /// If owned and holding >12.5% spare capacity, move the elements into a
    /// right-sized buffer (preserving tracked owned indices) and return the
    /// emptied excess buffer for reuse.
    pub(crate) fn shrink_if_excess(&mut self) -> Option<Vec<DecodedElement<'a>>> {
        let Repr::Owned { elements, .. } = &mut self.0 else {
            return None;
        };
        if elements.capacity() <= elements.len() + elements.len() / 8 {
            return None;
        }
        let exact = Vec::with_capacity(elements.len());
        let mut spare = std::mem::replace(elements, exact);
        elements.append(&mut spare);
        Some(spare)
    }

    /// The list emptied for reuse, unless another result still shares it.
    pub(crate) fn into_buffer(mut self) -> Option<Vec<DecodedElement<'a>>> {
        let (mut elements, owned) = match std::mem::take(&mut self.0) {
            Repr::Owned {
                elements,
                owned,
                owned_len,
            } => (elements, OwnedSet::from_inline(owned, owned_len)),
            Repr::Shared(shared) => {
                let mut inner = Arc::into_inner(shared)?;
                (
                    std::mem::take(&mut inner.elements),
                    std::mem::replace(&mut inner.owned, OwnedSet::Unknown),
                )
            }
        };
        clear_with_owned(&mut elements, &owned);
        Some(elements)
    }
}

impl<'a> From<Vec<DecodedElement<'a>>> for Elements<'a> {
    fn from(elements: Vec<DecodedElement<'a>>) -> Self {
        Self(Repr::Owned {
            elements,
            owned: [0; OWNED_INLINE_CAP],
            owned_len: OWNED_UNKNOWN,
        })
    }
}

impl<'a> std::ops::Deref for Elements<'a> {
    type Target = [DecodedElement<'a>];

    fn deref(&self) -> &Self::Target {
        match &self.0 {
            Repr::Owned { elements, .. } => elements,
            Repr::Shared(shared) => &shared.elements,
        }
    }
}

impl<'s, 'a> IntoIterator for &'s Elements<'a> {
    type Item = &'s DecodedElement<'a>;
    type IntoIter = std::slice::Iter<'s, DecodedElement<'a>>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a> IntoIterator for Elements<'a> {
    type Item = DecodedElement<'a>;
    type IntoIter = std::vec::IntoIter<DecodedElement<'a>>;

    fn into_iter(self) -> Self::IntoIter {
        self.into_vec().into_iter()
    }
}

impl PartialEq for Elements<'_> {
    fn eq(&self, other: &Self) -> bool {
        self[..] == other[..]
    }
}

impl Eq for Elements<'_> {}

impl std::fmt::Debug for Elements<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self[..].fmt(f)
    }
}

impl serde::Serialize for Elements<'_> {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self[..].serialize(serializer)
    }
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;

    use super::*;

    fn element(value: &str) -> DecodedElement<'_> {
        DecodedElement {
            group_name: "General",
            variable: "Make",
            value: Cow::Owned(value.to_owned()),
            element_id: 26,
            attribute_id: Cow::Borrowed("474"),
            code: "Make",
            data_type: "lookup",
            decode: "Pattern",
            source: Cow::Borrowed("Pattern"),
            pattern_id: Some(1),
            vin_schema_id: None,
            keys: Cow::Borrowed("CM8"),
            created_on: None,
            wmi_id: Some(2),
            to_be_qced: false,
        }
    }

    #[test]
    fn shared_and_owned_lists_read_print_and_serialize_like_a_vec() {
        let list = vec![element("HONDA"), element("ACURA")];
        let mut owned = Elements::from(list.clone());
        let shared = owned.share();
        assert!(owned.shares(&shared) && owned.is_shared());
        for elements in [&Elements::from(list.clone()), &shared] {
            assert_eq!(&elements[..], &list[..]);
            assert_eq!(format!("{elements:?}"), format!("{list:?}"));
            assert_eq!(
                serde_json::to_string(elements).expect("json"),
                serde_json::to_string(&list).expect("json")
            );
            assert_eq!(elements.into_iter().count(), 2);
        }
        assert_eq!(Elements::from(list.clone()), shared);
        assert!(!Elements::from(list.clone()).shares(&Elements::from(list.clone())));
        assert_eq!(shared.clone().into_iter().collect::<Vec<_>>(), list);
    }

    #[test]
    fn writes_and_buffers_never_touch_a_list_another_result_shares() {
        let mut first = Elements::from(vec![element("HONDA")]);
        let mut second = first.share();
        second.to_mut()[0].value = Cow::Borrowed("ACURA");
        assert!(!second.is_shared());
        assert_eq!(first[0].value, "HONDA");
        assert_eq!(second.into_vec()[0].value, "ACURA");

        let third = first.share();
        assert!(first.clone().into_buffer().is_none());
        assert_eq!(first.into_vec(), third.to_vec());
        let buffer = third.into_buffer().expect("the last handle");
        assert!(buffer.is_empty() && buffer.capacity() >= 1);
        assert_eq!(Elements::default().into_buffer(), Some(Vec::new()));
    }

    fn borrowed_element<'a>(value: &'a str) -> DecodedElement<'a> {
        DecodedElement {
            group_name: "General",
            variable: "Make",
            value: Cow::Borrowed(value),
            element_id: 26,
            attribute_id: Cow::Borrowed("474"),
            code: "Make",
            data_type: "lookup",
            decode: "Pattern",
            source: Cow::Borrowed("Default"),
            pattern_id: None,
            vin_schema_id: None,
            keys: Cow::Borrowed(""),
            created_on: None,
            wmi_id: None,
            to_be_qced: false,
        }
    }

    #[test]
    fn size_does_not_grow_and_owned_set_tracks_zero_one_three_and_four_plus() {
        assert_eq!(std::mem::size_of::<Elements<'_>>(), 32);

        for count in [0usize, 1, 3, 4, 6] {
            let mut list: Vec<DecodedElement<'_>> =
                (0..10).map(|_| borrowed_element("B")).collect();
            let mut inline = OwnedInline::EMPTY;
            let mut expected = Vec::new();
            for i in 0..count {
                let idx = i + 1;
                match i % 4 {
                    0 => list[idx].value = Cow::Owned(format!("v{i}")),
                    1 => list[idx].attribute_id = Cow::Owned(format!("a{i}")),
                    2 => list[idx].source = Cow::Owned(format!("s{i}")),
                    _ => list[idx].keys = Cow::Owned(format!("k{i}")),
                }
                inline.record(idx);
                expected.push(idx as u16);
            }
            if count <= OWNED_INLINE_CAP {
                assert_eq!(usize::from(inline.len), count);
                assert_eq!(&inline.idx[..count], &expected[..]);
            } else {
                assert_eq!(inline.len, OWNED_UNKNOWN);
            }

            let mut elements = Elements::from_vec_with_owned(list.clone(), inline);
            let shared = elements.share();
            match &shared.0 {
                Repr::Shared(inner) => {
                    if count <= OWNED_INLINE_CAP {
                        assert_eq!(
                            inner.owned,
                            OwnedSet::Inline {
                                len: count as u8,
                                idx: inline.idx
                            }
                        );
                    } else {
                        assert_eq!(inner.owned, OwnedSet::Heap(expected.into_boxed_slice()));
                    }
                }
                Repr::Owned { .. } => panic!("expected shared"),
            }
            let private = shared.clone_private();
            assert!(!private.shares(&shared));
            assert_eq!(private, elements);
            drop(elements);
            let buf = private.into_buffer().expect("unique private handle");
            assert!(buf.is_empty());
            drop(shared);
        }
    }

    #[test]
    fn to_mut_clear_for_reuse_and_shrink_if_excess_preserve_soundness() {
        let mut elements = Elements::from_vec_with_owned(
            vec![borrowed_element("A"), borrowed_element("B")],
            OwnedInline::EMPTY,
        );
        // `to_mut` must mark the owned set unknown before allowing mutation.
        elements.to_mut()[1].value = Cow::Owned(String::from("OWNED_AFTER_TO_MUT"));
        match &elements.0 {
            Repr::Owned { owned_len, .. } => assert_eq!(*owned_len, OWNED_UNKNOWN),
            Repr::Shared(_) => panic!("expected owned"),
        }
        elements.clear_for_reuse();
        assert!(elements.is_empty());
        assert!(elements.capacity() >= 2);
        match &elements.0 {
            Repr::Owned { owned_len, .. } => assert_eq!(*owned_len, 0),
            Repr::Shared(_) => panic!("expected owned"),
        }

        // Oversized capacity is dropped by `clear_for_reuse`.
        let mut big = Elements::from(Vec::with_capacity(crate::MAX_RETAINED_ELEMENTS + 16));
        big.clear_for_reuse();
        assert_eq!(big.capacity(), 0);

        // `shrink_if_excess` preserves tracked owned indices and returns spare.
        let mut list = Vec::with_capacity(32);
        list.push(borrowed_element("A"));
        list.push(element("HONDA"));
        let mut inline = OwnedInline::EMPTY;
        inline.record(1);
        let mut tracked = Elements::from_vec_with_owned(list, inline);
        let spare = tracked.shrink_if_excess().expect("excess capacity");
        assert!(spare.is_empty() && spare.capacity() >= 32);
        assert!(tracked.capacity() < 32);
        match &tracked.0 {
            Repr::Owned {
                owned, owned_len, ..
            } => {
                assert_eq!(*owned_len, 1);
                assert_eq!(owned[0], 1);
            }
            Repr::Shared(_) => panic!("expected owned"),
        }
        assert!(tracked.shrink_if_excess().is_none());
        let shared = tracked.share();
        assert!(tracked.shrink_if_excess().is_none());
        assert!(shared.is_shared());
    }
}
