"""Fresh-process worker for :mod:`scripts.bench.api_compare`'s Python cells.

Runs as ``python -I _api_compare_worker.py CELL INPUT SECONDS MAX_ROWS`` in the
release-wheel venv, so ``ultravin`` is the installed wheel, never the source
tree. Needs only the standard library, ultravin and pyarrow. Same protocol as
the Rust ``api_compare`` example: one brief untimed warm-up chunk, then a single
pass through INPUT stopping between chunks once SECONDS have elapsed (at least
one chunk) or when INPUT runs out, then one JSON line on stdout.

Dict cells call ``decode_batch`` in ``DICT_CALL_ROWS`` slices and touch every
row (its key count, and its attribute or element count); they do not walk every
value, which would time a Python loop rather than ultravin.
"""

from __future__ import annotations

import json
import os
import sys
import time
from collections.abc import Callable, Iterator
from datetime import datetime, timezone
from pathlib import Path

#: One ``decode_batch`` call: a full-shape 200,000-row list of dicts would hold
#: gigabytes of Python objects at once.
DICT_CALL_ROWS = 10_000
#: One ``decode_batch_json`` call, the same size as the Rust batch cells.
JSON_CALL_ROWS = 200_000


def _chunks(vins: list[str], size: int) -> Iterator[list[str]]:
    for start in range(0, len(vins), size):
        yield vins[start : start + size]


def _chunks_for(cell: str, source: Path, max_rows: int, now: datetime) -> Callable[[], Iterator[tuple[int, int]]]:
    """Return a factory yielding ``(rows, checksum)`` for each chunk of one pass."""
    import ultravin as uv  # noqa: PLC0415

    if cell == "py-stream-arrow":
        import pyarrow as pa  # noqa: PLC0415

        def stream() -> Iterator[tuple[int, int]]:
            # Null counts, unlike buffer sizes, do not move with the adaptive batch size.
            for batch in pa.RecordBatchReader.from_stream(uv.decode_stream(source, now=now)):
                yield batch.num_rows, sum(column.null_count for column in batch.columns)

        return stream

    vins = source.read_text().splitlines()
    if max_rows:
        vins = vins[:max_rows]
    if cell == "py-json-flat":

        def json_chunks() -> Iterator[tuple[int, int]]:
            for chunk in _chunks(vins, JSON_CALL_ROWS):
                yield len(chunk), len(uv.decode_batch_json(chunk, now=now))

        return json_chunks
    if cell in {"py-dicts-flat", "py-dicts-full"}:
        full = cell == "py-dicts-full"
        nested = "elements" if full else "attributes"

        def dict_chunks() -> Iterator[tuple[int, int]]:
            for chunk in _chunks(vins, DICT_CALL_ROWS):
                results = uv.decode_batch(chunk, full=full, now=now)
                yield len(results), sum(len(r) + len(r[nested]) for r in results)

        return dict_chunks
    message = f"unknown cell {cell}"
    raise ValueError(message)


def measure(make_chunks: Callable[[], Iterator[tuple[int, int]]], seconds: float) -> dict[str, float | int | str]:
    # Warm up on one chunk so DB, pool, and caches are hot without burning the budget.
    warm_iter = make_chunks()
    next(warm_iter, None)
    del warm_iter

    rows = checksum = 0
    started = time.perf_counter()
    for count, part in make_chunks():
        rows += count
        checksum += part
        if time.perf_counter() - started >= seconds:
            break
    elapsed = time.perf_counter() - started
    return {
        "rows": rows,
        "passes": 1,
        "timed_seconds": elapsed,
        "rows_per_second": rows / elapsed,
        "checksum": f"{checksum:016x}",
    }


def main() -> None:
    cell, source, seconds, max_rows = sys.argv[1:]
    now = datetime.fromtimestamp(int(os.environ["ULTRAVIN_NOW_MICROS"]) / 1_000_000, tz=timezone.utc)
    result = measure(_chunks_for(cell, Path(source), int(max_rows), now), float(seconds))
    print(json.dumps({"cell": cell, **result}))


if __name__ == "__main__":
    main()
