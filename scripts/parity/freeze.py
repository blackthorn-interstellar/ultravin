"""Freeze a representative parity corpus the regression test can run WITHOUT the oracle.

Generates a diverse VIN sample (spread across manufacturers), decodes each with
the live oracle (the source of truth), snapshots the canonical oracle rows AND
the *current* ultravin-vs-oracle diff fingerprint, and writes
tests/parity_corpus.json. tests/test_parity_corpus.py then re-derives the diff
offline and asserts it equals the frozen fingerprint: a NEW divergence (regression)
fails the test; closing a divergence (W2 progress) means re-running this freezer.
"""

from __future__ import annotations

import argparse
import json
from datetime import datetime
from pathlib import Path
from typing import Any

import ultravin as uv

from scripts.parity import generator, normalize, oracle

CORPUS = Path(__file__).resolve().parents[2] / "tests" / "parity_corpus.json"


def _exact(fp: dict[str, Any]) -> bool:
    return not fp["field_diffs"] and not fp["missing"] and not fp["extra"] and fp["order_ok"]


def select(target: int) -> list[generator.VinCase]:
    """A deterministic, manufacturer-diverse sample of ~`target` pattern VINs + error cases."""
    with oracle.connect() as conn:
        every = generator._fetch_schema_patterns(conn, shard=0, shards=1, sample=1)
        errs = generator.error_cases(conn)
    step = max(1, len(every) // target)
    sample = every[::step][:target]
    return sample + errs


class OracleDiedError(RuntimeError):
    """The oracle connection closed mid-freeze, so no later VIN can be answered."""


def _recover(conn: Any, error: Exception) -> None:
    """Clear a failed decode off the connection, as sweep.py and known_problems.py do.

    A raised decode poisons its transaction: on a batched (autocommit-off) oracle
    every later decode then fails with `InFailedSqlTransaction` and the whole
    corpus would come back "skipped" from one crash VIN. Autocommit connections —
    the default — end the transaction themselves and need nothing.

    A *closed* connection is not a skippable VIN but a dead oracle (its tmpfs
    filling up PANICs the backend, docs/NIGHTLY.md): every remaining VIN would
    be "skipped" and the corpus would shrink behind a green exit, so stop."""
    if conn.closed:
        msg = f"oracle connection closed mid-freeze: {error!r}"
        raise OracleDiedError(msg) from error
    if not conn.autocommit:
        conn.rollback()
        conn.uv_pending = 0


def _entry(conn: Any, vin: str, kind: str, note: str | None, now: datetime | None = None) -> dict[str, Any]:
    oracle_rows = [normalize.from_oracle(r) for r in oracle.decode(conn, vin)]
    mine = normalize.ultravin_rows(uv.decode(vin, full=True, now=now))
    diff = normalize.diff_rows(oracle_rows, mine)
    return {
        "vin": vin,
        "kind": kind,
        "note": note,
        "oracle_rows": oracle_rows,
        "expected_diff": normalize.fingerprint(diff),
    }


def build(
    target: int, add_vins: str | None = None, vins_file: str | None = None
) -> tuple[dict[str, Any], list[tuple[str, str]]]:
    """Build the corpus, optionally merging specific VINs (e.g.
    tests/brutal_repros.json). VINs the oracle itself errors on are skipped
    (recorded as deviations) since they can't be snapshotted.

    With `vins_file`, the corpus is exactly that list rather than a fresh
    diverse sample — the way to freeze a corpus chosen for coverage instead of
    for spread."""
    # Lazy like oracle.connect: no scripts.parity module may import psycopg at
    # module load (test_import guards it; psycopg is absent on Python 3.15+).
    import psycopg  # noqa: PLC0415  (lazy: keep optional deps optional)

    if vins_file:
        lines = [ln.strip() for ln in Path(vins_file).read_text().splitlines() if ln.strip()]
        cases = [generator.VinCase(vin=ln, kind="cover", note=None) for ln in lines]
    else:
        cases = select(target)
    entries: dict[str, dict[str, Any]] = {}
    skipped: list[tuple[str, str]] = []
    with oracle.connect() as conn:
        oracle_now = oracle.now(conn)
        cur_year = oracle_now.year
        for c in cases:
            try:
                entries[c.vin] = _entry(conn, c.vin, c.kind, c.note, now=oracle_now)
            except psycopg.Error as e:  # the oracle raises on malformed-regex patterns
                # Documented deviation: `vpic.fvalidcharsinregex` rejects a
                # reversed bracket range and spvindecode returns nothing, so
                # there is no oracle answer to snapshot. See KNOWN_DEVIATIONS.md.
                skipped.append((c.vin, repr(e)[:90]))
                _recover(conn, e)
        if add_vins:
            data = json.loads(Path(add_vins).read_text())
            vins = [v["vin"] for v in data["vins"]] if isinstance(data, dict) else list(data)
            for vin in vins:
                if vin in entries:
                    continue
                try:
                    entries[vin] = _entry(conn, vin, "brutal-repro", "brutal", now=oracle_now)
                except psycopg.Error as e:  # oracle crashes on some malformed-regex VINs
                    skipped.append((vin, repr(e)[:90]))
                    _recover(conn, e)
    corpus = {
        "_about": "Frozen oracle snapshot + current ultravin-diff baseline. Regenerate with "
        "`uv run python -m scripts.parity.freeze` after intentional decode changes.",
        "oracle_now": oracle_now.isoformat(),
        "oracle_current_year": cur_year,
        "ultravin_version": uv.__version__,
        "count": len(entries),
        "entries": list(entries.values()),
    }
    return corpus, skipped


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Freeze the committed parity regression corpus.")
    ap.add_argument("--target", type=int, default=220, help="approx number of pattern VINs")
    ap.add_argument(
        "--vins",
        default=None,
        dest="vins_file",
        help="freeze exactly these VINs (one per line) instead of a fresh sample",
    )
    ap.add_argument(
        "--add-vins",
        default=None,
        dest="add_vins",
        help="merge VINs from a JSON file (e.g. tests/brutal_repros.json); oracle-erroring VINs are skipped",
    )
    args = ap.parse_args(argv)
    corpus, skipped = build(args.target, args.add_vins, args.vins_file)
    # One compact line per entry: small + still git-diffable (one changed VIN = one line).
    head = {k: v for k, v in corpus.items() if k != "entries"}
    lines = [json.dumps(head, default=str)[:-1] + ', "entries": [']
    last = len(corpus["entries"]) - 1
    for i, e in enumerate(corpus["entries"]):
        lines.append(json.dumps(e, default=str, separators=(",", ":")) + ("," if i != last else ""))
    lines.append("]}")
    CORPUS.write_text("\n".join(lines) + "\n")
    diverged = sum(1 for e in corpus["entries"] if not _exact(e["expected_diff"]))
    print(f"wrote {CORPUS} ({corpus['count']} VINs, {diverged} currently diverging)")
    for vin, err in skipped:
        print(f"  skipped (oracle error, documented deviation): {vin}: {err}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
