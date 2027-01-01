//! XXX resolution: a port of `fElementAttributeValue`. Every `value == "XXX"`
//! item is rewritten to its looked-up name (or the raw attribute id when the
//! element has no lookup table or the id is absent), and every value leaves
//! with tabs and line breaks replaced, as each output shape shows it.

use std::borrow::Cow;

use crate::db::Db;
use crate::decode::DecodingItem;
use crate::tables::element_lookup_tag;

#[cold]
#[inline(never)]
fn parse_id_slow(s: &str) -> Option<i32> {
    s.parse::<i32>().ok()
}

/// Fast ASCII-digits-only parser for non-negative ids, falling back to
/// `str::parse::<i32>` for signs, long inputs, or non-digit bytes so behavior
/// matches standard parsing exactly.
#[inline(always)]
pub(crate) fn parse_id(s: &str) -> Option<i32> {
    let bytes = s.as_bytes();
    if !bytes.is_empty() && bytes.len() <= 9 {
        let mut n: u32 = 0;
        for &b in bytes {
            let d = b.wrapping_sub(b'0');
            if d > 9 {
                return parse_id_slow(s);
            }
            n = n * 10 + u32::from(d);
        }
        return Some(n as i32);
    }
    parse_id_slow(s)
}

/// Resolve one (element, attribute) pair to a display value, mirroring
/// `fElementAttributeValue`: a known lookup element does `select name into v`, so
/// it yields the looked-up name on a hit and NULL (-> empty) on a miss — never
/// the raw id. Only the proc's ELSE branch (an element with no lookup table)
/// returns the raw attribute id. Either way tabs and line breaks leave as spaces.
pub fn felement_attribute_value<'a>(
    db: &'a Db,
    element_id: i32,
    attribute_id: Cow<'a, str>,
) -> Cow<'a, str> {
    let lookup = db.lookup_resolver();
    felement_attribute_value_with_lookup(&lookup, element_id, attribute_id)
}

#[inline(always)]
pub(crate) fn felement_attribute_value_with_lookup<'a>(
    lookup: &crate::db::LookupResolver<'a>,
    element_id: i32,
    attribute_id: Cow<'a, str>,
) -> Cow<'a, str> {
    match element_lookup_tag(element_id) {
        Some(tag) => parse_id(&attribute_id)
            .and_then(|id| lookup.scrubbed(tag, id))
            .unwrap_or_default(),
        None => crate::scrub_value(attribute_id),
    }
}

/// Resolve and scrub an item already known to carry the `"XXX"` sentinel.
#[cfg(feature = "parquet")]
#[inline(always)]
pub(crate) fn resolve_xxx_value<'a, 'b>(
    lookup: &crate::db::LookupResolver<'a>,
    element_id: i32,
    attribute_id: &'b str,
) -> Cow<'b, str>
where
    'a: 'b,
{
    match element_lookup_tag(element_id) {
        Some(tag) => parse_id(attribute_id)
            .and_then(|id| lookup.scrubbed(tag, id))
            .unwrap_or_default(),
        None => crate::scrub_value(Cow::Borrowed(attribute_id)),
    }
}

/// Resolve and scrub one item's value without writing back into `it.value`.
/// Owned non-`"XXX"` values are moved out via [`crate::take_cow_fast`];
/// `"XXX"` values leave `it.value` borrowed so clearing the item vec is free.
#[inline(always)]
pub(crate) fn resolve_item_value<'a>(
    lookup: &crate::db::LookupResolver<'a>,
    it: &mut DecodingItem<'a>,
) -> Cow<'a, str> {
    if crate::simd::eq_bytes_3(&it.value, b"XXX") {
        match element_lookup_tag(it.element_id) {
            Some(tag) => parse_id(&it.attribute_id)
                .and_then(|id| lookup.scrubbed(tag, id))
                .unwrap_or_default(),
            None => crate::scrub_value(it.attribute_id.clone()),
        }
    } else {
        crate::scrub_value(crate::take_cow_fast(&mut it.value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_id_matches_std_parse_edge_cases() {
        for s in [
            "",
            "0",
            "7",
            "1234",
            "999999999",
            "2147483647",
            "2147483648",
            "99999999999999999",
            "-0",
            "-1",
            "-2147483648",
            "-2147483649",
            "+1",
            "+0",
            "0000000001",
            "12a",
            "a12",
            " 1",
            "1 ",
            "1_000",
            "é",
        ] {
            assert_eq!(parse_id(s), s.parse::<i32>().ok(), "mismatch for {s:?}");
        }
    }
}
