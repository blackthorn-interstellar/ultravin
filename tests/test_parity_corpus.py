"""Self-contained parity regression test (no live oracle needed).

tests/parity_corpus.json freezes, per VIN, the canonical oracle rows (source of
truth) plus the current ultravin-vs-oracle diff fingerprint. Here we re-derive
the diff offline against the corpus's recorded oracle UTC timestamp
(`oracle_now`, falling back to end of `oracle_current_year`) so the gate runs
deterministically across calendar-year rollovers without skipping. A NEW
divergence (regression) fails; closing one (W2 progress) also fails and is the
cue to re-run `uv run python -m scripts.parity.freeze`.

The full live-oracle sweep is `scripts/parity/sweep.py`, NOT part of make check.
"""

from __future__ import annotations

import datetime as dt
import json
from pathlib import Path

import pytest
import ultravin as uv

from scripts.parity import normalize

CORPUS = Path(__file__).parent / "parity_corpus.json"
_DATA = json.loads(CORPUS.read_text())
_ENTRIES = _DATA["entries"]


def _corpus_now(data: dict) -> dt.datetime:
    if raw := data.get("oracle_now"):
        parsed = dt.datetime.fromisoformat(str(raw).replace("Z", "+00:00"))
        return parsed.replace(tzinfo=dt.timezone.utc) if parsed.tzinfo is None else parsed.astimezone(dt.timezone.utc)
    return dt.datetime(data["oracle_current_year"], 12, 31, 23, 59, 59, tzinfo=dt.timezone.utc)


_NOW = _corpus_now(_DATA)


def test_corpus_present() -> None:
    assert _ENTRIES, "parity_corpus.json is empty — run scripts.parity.freeze"


@pytest.mark.parametrize("entry", _ENTRIES, ids=[e["vin"] for e in _ENTRIES])
def test_parity_unchanged(entry: dict) -> None:
    mine = normalize.ultravin_rows(uv.decode(entry["vin"], full=True, now=_NOW))
    diff = normalize.diff_rows(entry["oracle_rows"], mine)
    got = normalize.fingerprint(diff)
    assert got == entry["expected_diff"], (
        f"parity baseline drift for {entry['vin']} ({entry['note']}); if intentional, re-run scripts.parity.freeze"
    )
