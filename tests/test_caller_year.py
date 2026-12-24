"""The caller-supplied model year (vPIC's `modelyear`) must thread through every
decode entry point and change results exactly as the oracle does.

Expected values are oracle-verified against `vpic.spvindecode(vin, false, year)`
on the pinned 2026_07 dump; the chosen years keep their in/out-of-window status
forever (the window is [1980, current_year + 2] and only grows).
"""

from __future__ import annotations

import json

import pytest
import ultravin as uv

VIN = "1HGCM82633A004352"  # decodes to model year 2003 with no hint


def test_matching_year_changes_nothing() -> None:
    assert uv.decode(VIN, year=2003) == uv.decode(VIN)


def test_batch_years_thread_per_vin() -> None:
    batch = uv.decode_batch([VIN, VIN], years=[None, 1995])
    assert batch[0] == uv.decode(VIN)
    assert batch[1] == uv.decode(VIN, year=1995)
    json_batch = json.loads(uv.decode_batch_json([VIN, VIN], years=[None, 1995]))
    assert json_batch == batch
    # The hint threads through the provenance shape too, not just the default.
    full = uv.decode_batch([VIN, VIN], years=[None, 1995], full=True)
    assert full[1] == uv.decode(VIN, year=1995, full=True)
    assert json.loads(uv.decode_batch_json([VIN, VIN], years=[None, 1995], full=True)) == full


def test_a_pinned_descriptor_overrides_the_caller_year() -> None:
    # vpic.VinDescriptor pins KNDJH741*85 to 2009, though position 10 says 2008.
    # Verified on the 2026_12 dump, the first whose spvindecode reads that table.
    vin = "KNDJH741X85000000"
    assert (uv.decode(vin)["model_year"], uv.decode(vin)["error_codes"]) == (
        2009,
        uv.decode(vin, year=2009)["error_codes"],
    )
    hinted = uv.decode(vin, year=2008, full=True)
    assert hinted["model_year"] == 2009
    assert 12 in hinted["error_codes"]
    assert [e["keys"] for e in hinted["elements"] if e["element_id"] == 29] == ["KNDJH741*85"]


def test_batch_years_length_mismatch_raises() -> None:
    with pytest.raises(ValueError, match=r"one entry .* per VIN"):
        uv.decode_batch([VIN], years=[2003, 1995])
    with pytest.raises(ValueError, match=r"one entry .* per VIN"):
        uv.decode_batch_json([VIN, VIN], years=[2003])


@pytest.mark.parametrize("full", [False, True])
@pytest.mark.parametrize("years", [None, [None], [1995], [1979]])
def test_singleton_batch_preserves_year_and_shape(years: list[int | None] | None, full: bool) -> None:
    year = years[0] if years is not None else None
    expected = uv.decode(VIN, year=year, full=full)
    assert uv.decode_batch([VIN], years=years, full=full) == [expected]
    assert uv.decode_batch_json([VIN], years=years, full=full) == f"[{uv.decode_json(VIN, year=year, full=full)}]"
