# ultravin benchmarks

The README uses the [January 1 (round 60) disk-to-disk
headline](#headline-disk-to-disk-january-1-2027-round-60):
**38,027,976 VIN/s on eight workers**, **29,615,920 on four** and **9,273,177 on
one** over New York's sorted registrations (39,776,472 on twelve workers, 0.30 s),
and 5,164,521, 2,811,336 and 776,639 over twenty million random synthetic VINs
(5,582,507 on twelve workers, 3.58 s). Unlike the earliest headlines, these time
a whole job a customer can run, file in to file out; the earlier ones timed the
Rust batch call and discarded its results.
[By output](#by-output-january-1-2027) compares every output path the same way
(from the January 1, 2027 session at commit `a9c1e7b`).

The previous headline was the [earlier January 1 (round 40) disk-to-disk
benchmark](#headline-disk-to-disk-january-1-2027-round-40):
35,701,113 VIN/s on eight workers, 26,162,206 on four and 8,381,066 on one over
New York's sorted registrations, and 4,721,383, 2,675,837 and 721,786 over twenty
million random synthetic VINs (5,028,434 on twelve workers). Before that was the
[earlier January 1 (round 20) disk-to-disk
benchmark](#headline-disk-to-disk-january-1-2027):
28,034,471 VIN/s on eight workers, 22,378,888 on four and 7,433,055 on one over
New York's sorted registrations, and 3,459,951, 2,096,814 and 561,377 over twenty
million random synthetic VINs. Before that was the [December 31 disk-to-disk
benchmark](#headline-disk-to-disk-december-31-2026):
25,798,265 VIN/s on eight workers, 20,961,819 on four and 7,239,728 on one over
New York's sorted registrations, and 2,842,607, 2,052,749 and 582,938 over twenty
million random synthetic VINs. Before that was the [December 28 disk-to-disk
benchmark](#headline-disk-to-disk-december-28-2026):
10,771,473 VIN/s on eight workers, 7,911,694 on four and 3,020,351 on one over
New York's sorted registrations, and 1,389,142, 907,828 and 251,617 over twenty
million random synthetic VINs. Before that was the [November 29 disk-to-disk
benchmark](#headline-disk-to-disk-november-29-2026):
8,352,664 VIN/s on eight workers, 5,964,441 on four, and 2,228,699 on one over
New York's sorted registrations, and 1,245,910, 820,746, and 231,148 over twenty
million random synthetic VINs. Before that was the [September 25 benchmark at commit
`56cf2e9`](#headline-throughput-september-25-2026-commit-56cf2e9):
**1,439,568 VIN/s on twelve workers**, **891,536 VIN/s on four**, and
**226,265 VIN/s on one**, all with automatic batching over twenty million unique
VINs, ~95% of them valid, on an Apple M2 Max. That section compares every engine
against one baseline — NHTSA MSSQL `spVinDecode` at 22.5 VIN/s — so one ultravin
core is **~10,056× the baseline** and twelve are **~63,981×**. The same VINs
sorted reach 2,375,066 VIN/s on twelve workers. It replaces the [earlier
September 25 headline](#headline-throughput-september-25-2026) at `c54a2ee`
(1,464,108, 795,694 and 205,035 VIN/s), measured on a quieter host; run back to
back on this session's host, that decoder needed 1.12–1.30× more CPU cycles per
VIN. The [September 23
headline](#headline-throughput-september-23-2026) before that measured
1,853,346, 935,066, and 257,709 VIN/s, but ~99.5% of that corpus's VINs were
invalid, so it timed the decoder's error path rather than real traffic.
The [September 15
headline](#headline-throughput-september-15-2026) before that measured
1,147,742, 521,234, and 164,316 VIN/s on the same corpus and host. The [September 14 multicore
session](MULTICORE_OPTIMIZATION_2026_09_14.md) is the headline before that —
400,843 VIN/s on four workers and 105,372 on one, with 656,900 at eight workers
and 630,092 at twelve; its [coordination
follow-up](COORDINATION_EXPERIMENTS_2026_09_14.md) added a further 3.3% at eight
workers by writing decoded results into input-order slots. The historical
sessions below retain their original inputs, hardware, and engine builds.

The [September 13 consolidated report](PERFORMANCE_2026_09_13.md) measures the
then-current Rust, Python dictionary, direct JSON, and Parquet output paths together,
including startup and peak memory. Reproduce it with
`uv run --frozen python -m scripts.bench.end_to_end`.
The [batch-scaling report](PERFORMANCE_SCALING_2026_09_13.md) sweeps 100 through
50,000 rows and 1 through 12 workers, including the CLI JSONL path. It supports
the former fixed 1,000-row JSONL default and recommends 1,000 rows with four workers to
reduce process memory; direct JSON and Parquet can use 10,000
rows when throughput matters more than memory. Reproduce the sweep with
`uv run --frozen python -m scripts.bench.scaling`.
The [adaptive sizing follow-up](ADAPTIVE_BATCHING_2026_09_13.md) measures the
automatic 64 MiB Parquet and 8 MiB JSONL working-buffer targets over single
200,000-row jobs, including the chosen batch sizes and exact child RSS.
The [shipped predictor](BATCH_PREDICTOR.md) adds worker-count and single-core
calibration, batch-size and memory heatmaps, and a separate validation of the
current automatic defaults at 4, 8, and 12 workers.
The comparison tables below preserve their dated measurement sessions.

## Headline: disk to disk (January 1, 2027, round 60)

`ultravin decode-compact SRC DST_DIR` from a release wheel built at commit
`6784d33`: read a Parquet file of VINs, write `vins.parquet` and
`vehicles.parquet`. Each figure is rows divided by the wall time of a fresh CLI
process, startup included, over the full corpus (Apple M2 Max, eight
performance + four efficiency cores). The ratio is against NHTSA MSSQL
`spVinDecode` at 22.5 VIN/s.

| corpus | workers | VIN/s | vs NHTSA MSSQL | timed s | peak RSS MiB |
|---|---:|---:|---:|---:|---:|
| sorted New York, 11,926,226 | 1 | 9,273,177 | 412,141× | 1.29 | 435 |
| sorted New York, 11,926,226 | 4 | 29,615,920 | 1,316,263× | 0.40 | 573 |
| sorted New York, 11,926,226 | 8 | 38,027,976 | 1,690,132× | 0.31 | 607 |
| sorted New York, 11,926,226 | 12 | 39,776,472 | 1,767,843× | 0.30 | 648 |
| random synthetic, 20,000,000 | 1 | 776,639 | 34,517× | 25.75 | 602 |
| random synthetic, 20,000,000 | 4 | 2,811,336 | 124,948× | 7.11 | 727 |
| random synthetic, 20,000,000 | 8 | 5,164,521 | 229,534× | 3.87 | 821 |
| random synthetic, 20,000,000 | 12 | 5,582,507 | 248,111× | 3.58 | 996 |

Raw records are in
[`scripts/bench/headline_2027_01_01_r60.json`](../scripts/bench/headline_2027_01_01_r60.json)
(and summary figures in [`scripts/bench/results.json`](../scripts/bench/results.json)).

## By output (January 1, 2027)

Every public output path over the full 11,926,226 sorted New York VINs
(`target/bench/ny/ny-corpus-sorted.txt`) at commit `a9c1e7b` (Round 60 plus the
`decode_batch_flat_rows_slice_at` result-cache threshold fix), each cell in a
fresh process, one untimed warm-up chunk then a single timed pass stopping
between chunks once 60 seconds have elapsed or when the corpus runs out. Fast
paths finish all 11,926,226 VINs well inside 60 seconds; slower paths stop after
60 seconds. Raw records are in
[`scripts/bench/api_compare_2027_01_01.json`](../scripts/bench/api_compare_2027_01_01.json),
which also holds the stream with its results discarded (6,892,762, 14,744,430
and 25,896,246 VIN/s at 1, 4 and 8 cores), `Rust decode_batch_jsonl_at`
(5,545,191, 15,585,035 and 21,075,731 VIN/s), and `Rust decode_parquet_to_file`
(825,880, 2,574,454 and 4,122,388 VIN/s).

| output | 1 core | 4 cores | 8 cores | rows (8c) | timed s (8c) | peak RSS (8c) |
|---|---:|---:|---:|---:|---:|---:|
| `ultravin decode-compact` — `vins.parquet` + `vehicles.parquet` on disk | 9,663,695 | 28,788,653 | 32,217,707 | 11,926,226 | 0.37 | 0.6 GB |
| Rust `decode_batch_json_at`, flat — one JSON string | 5,594,672 | 15,362,809 | 19,603,567 | 11,926,226 | 0.61 | 2.4 GB |
| Rust `ArrowDecoder::decode_batch` — all columns in memory | 5,232,626 | 13,920,201 | 19,322,279 | 11,926,226 | 0.62 | 1.5 GB |
| Python `decode_stream` — Arrow batches into pyarrow | 3,842,221 | 9,179,709 | 9,133,718 | 11,926,226 | 1.31 | 0.4 GB |
| `ultravin decode-parquet` — one wide Parquet file on disk | 773,997 | 2,250,141 | 2,382,987 | 11,926,226 | 5.00 | 0.5 GB |
| Rust `decode_batch_json_at`, full — one JSON string | 509,180 | 1,199,859 | 1,576,503 | 11,926,226 | 7.56 | 7.3 GB |
| Python `decode_batch_json` — one JSON string | 1,046,154 | 1,292,805 | 1,407,300 | 11,926,226 | 8.47 | 7.7 GB |
| Python `decode_batch` — a dict per VIN | 968,272 | 1,045,393 | 1,079,561 | 11,926,226 | 11.05 | 1.4 GB |
| Rust `decode_batch_flat_at` — flat results, every field read | 548,083 | 912,722 | 1,007,169 | 11,926,226 | 11.84 | 2.0 GB |
| Rust `decode_batch_stream_at` — full results, every field read on the calling thread | 771,798 | 735,281 | 763,494 | 11,926,226 | 15.62 | 1.3 GB |
| Rust `decode_batch_at` — full results, every field read | 657,344 | 702,784 | 721,131 | 11,926,226 | 16.54 | 2.1 GB |
| `ultravin decode-batch --jsonl` — JSON lines on disk | 255,460 | 224,658 | 299,744 | 11,926,226 | 39.79 | 0.4 GB |
| Python `decode_batch(full=True)` — a dict per VIN with every element | 96,600 | 104,222 | 99,482 | 5,980,000 | 60.11 | 2.1 GB |

Notes on memory and measurement:

- `cli-decode-batch --jsonl` writes 28.2 GB to disk per cell (84.6 GB across 1,
  4, and 8 cores) and was heavily NVMe write-throttled in this session (~0.7 GB/s
  sustained vs ~1.9 GB/s on December 28 and ~2.8 GB/s SLC-cached on November
  29). The in-memory `Rust decode_batch_jsonl_at` encoder improved 2.65× over
  December 28 (7.95M → 21.08M VIN/s at 8 cores).
- `cli-decode-compact` (8c: 32.22M, 0.37 s) ran directly after the heavy
  28.2 GB `--jsonl` write wave; the dedicated Round 60 headline run above
  measured 38.03M (0.31 s) on 8 cores and 39.78M (0.30 s) on 12 cores.
- `Python decode_batch_json` spends most of its wall time allocating and
  widening 200k-VIN UTF-8/UCS-2 strings inside CPython on a single thread.
- In-memory driver cells preload the full 11.9M-VIN input file before timing
  (~0.5 GB in Rust `Vec<String>`, ~1.1 GB as a Python `list[str]`), which adds to
  reported `peak RSS`. Streaming Parquet and CLI paths stay at 0.4–0.6 GB.
- Running this sweep surfaced a regression in `decode_batch_flat_rows_slice_at`
  (commit `44474d6` checked `FLAT_STREAM_MIN_ROWS` = 65,536 instead of
  `STREAM_MIN_ROWS` = 8,192, bypassing result-cache and `FlatTemplate` reuse on
  10k Python batches); fixed in `a9c1e7b` (257k/433k/473k → 968k/1,045k/1,080k
  VIN/s).

## Headline: disk to disk (January 1, 2027, round 40)

`ultravin decode-compact SRC DST_DIR` from a release wheel built at commit
`9d02b4c` (with rustfmt-only diff in `arrow_io.rs`): read a Parquet file of
VINs, write `vins.parquet` and `vehicles.parquet`. Each figure is rows divided
by the wall time of a fresh CLI process, startup included, over the full corpus
(Apple M2 Max, eight performance + four efficiency cores). The ratio is against
NHTSA MSSQL `spVinDecode` at 22.5 VIN/s.

| corpus | workers | VIN/s | vs NHTSA MSSQL | timed s | peak RSS MiB |
|---|---:|---:|---:|---:|---:|
| sorted New York, 11,926,226 | 1 | 8,381,066 | 372,492× | 1.42 | 413 |
| sorted New York, 11,926,226 | 4 | 26,162,206 | 1,162,765× | 0.46 | 550 |
| sorted New York, 11,926,226 | 8 | 35,701,113 | 1,586,716× | 0.33 | 611 |
| sorted New York, 11,926,226 | 12 | 31,075,202 | 1,381,120× | 0.38 | 685 |
| random synthetic, 20,000,000 | 1 | 721,786 | 32,079× | 27.71 | 593 |
| random synthetic, 20,000,000 | 4 | 2,675,837 | 118,926× | 7.47 | 719 |
| random synthetic, 20,000,000 | 8 | 4,721,383 | 209,839× | 4.24 | 888 |
| random synthetic, 20,000,000 | 12 | 5,028,434 | 223,486× | 3.98 | 1,059 |

Raw records are in
[`scripts/bench/headline_2027_01_01_r40.json`](../scripts/bench/headline_2027_01_01_r40.json)
(and summary figures in [`scripts/bench/results.json`](../scripts/bench/results.json)).

## Headline: disk to disk (January 1, 2027)

`ultravin decode-compact SRC DST_DIR` from a release wheel built at commit
`8532f1a`: read a Parquet file of VINs, write `vins.parquet` and
`vehicles.parquet`. Each figure is rows divided by the wall time of a fresh CLI
process, startup included, over the full corpus (Apple M2 Max, eight
performance + four efficiency cores). The ratio is against NHTSA MSSQL
`spVinDecode` at 22.5 VIN/s.

| corpus | workers | VIN/s | vs NHTSA MSSQL | timed s | peak RSS MiB |
|---|---:|---:|---:|---:|---:|
| sorted New York, 11,926,226 | 1 | 7,433,055 | 330,358× | 1.60 | 578 |
| sorted New York, 11,926,226 | 4 | 22,378,888 | 994,617× | 0.53 | 774 |
| sorted New York, 11,926,226 | 8 | 28,034,471 | 1,245,976× | 0.43 | 977 |
| sorted New York, 11,926,226 | 12 | 28,090,644 | 1,248,473× | 0.42 | 1,259 |
| random synthetic, 20,000,000 | 1 | 561,377 | 24,950× | 35.63 | 735 |
| random synthetic, 20,000,000 | 4 | 2,096,814 | 93,192× | 9.54 | 1,033 |
| random synthetic, 20,000,000 | 8 | 3,459,951 | 153,776× | 5.78 | 1,410 |
| random synthetic, 20,000,000 | 12 | 3,528,028 | 156,801× | 5.67 | 1,696 |

Raw records are in
[`scripts/bench/headline_2027_01_01.json`](../scripts/bench/headline_2027_01_01.json).

## Headline: disk to disk (December 31, 2026)

`ultravin decode-compact SRC DST_DIR` from a release wheel built at commit
`d3353b6`: read a Parquet file of VINs, write `vins.parquet` and
`vehicles.parquet`. Each figure is rows divided by the wall time of a fresh CLI
process, startup included, over the full corpus (Apple M2 Max, eight
performance + four efficiency cores). The ratio is against NHTSA MSSQL
`spVinDecode` at 22.5 VIN/s.

| corpus | workers | VIN/s | vs NHTSA MSSQL | timed s | peak RSS MiB |
|---|---:|---:|---:|---:|---:|
| sorted New York, 11,926,226 | 1 | 7,239,728 | 321,766× | 1.65 | 515 |
| sorted New York, 11,926,226 | 4 | 20,961,819 | 931,636× | 0.57 | 629 |
| sorted New York, 11,926,226 | 8 | 25,798,265 | 1,146,590× | 0.46 | 819 |
| sorted New York, 11,926,226 | 12 | 25,842,958 | 1,148,576× | 0.46 | 1,064 |
| random synthetic, 20,000,000 | 1 | 582,938 | 25,908× | 34.31 | 672 |
| random synthetic, 20,000,000 | 4 | 2,052,749 | 91,233× | 9.74 | 831 |
| random synthetic, 20,000,000 | 8 | 2,842,607 | 126,338× | 7.04 | 1,228 |
| random synthetic, 20,000,000 | 12 | 2,696,470 | 119,843× | 7.42 | 1,548 |

Raw records are in
[`scripts/bench/headline_2026_12_31.json`](../scripts/bench/headline_2026_12_31.json).

## Headline: disk to disk (December 28, 2026)

`ultravin decode-compact SRC DST_DIR` from a release wheel built at commit
`052668c`: read a Parquet file of VINs, write `vins.parquet` and
`vehicles.parquet`. Each figure is rows divided by the wall time of a fresh CLI
process, startup included, over the full corpus (Apple M2 Max, eight
performance + four efficiency cores). The ratio is against NHTSA MSSQL
`spVinDecode` at 22.5 VIN/s.

| corpus | workers | VIN/s | vs NHTSA MSSQL | timed s | peak RSS MiB |
|---|---:|---:|---:|---:|---:|
| sorted New York, 11,926,226 | 1 | 3,020,351 | 134,238× | 3.95 | 542 |
| sorted New York, 11,926,226 | 4 | 7,911,694 | 351,631× | 1.51 | 617 |
| sorted New York, 11,926,226 | 8 | 10,771,473 | 478,732× | 1.11 | 691 |
| sorted New York, 11,926,226 | 12 | 10,690,778 | 475,146× | 1.12 | 826 |
| random synthetic, 20,000,000 | 1 | 251,617 | 11,183× | 79.49 | 714 |
| random synthetic, 20,000,000 | 4 | 907,828 | 40,348× | 22.03 | 815 |
| random synthetic, 20,000,000 | 8 | 1,389,142 | 61,740× | 14.40 | 935 |
| random synthetic, 20,000,000 | 12 | 1,351,212 | 60,054× | 14.80 | 1,100 |

Raw records are in
[`scripts/bench/headline_2026_12_28.json`](../scripts/bench/headline_2026_12_28.json).

## By output (December 28, 2026)

Every public output path over the full 11,926,226 sorted New York VINs
(`target/bench/ny/ny-corpus-sorted.txt`), each cell in a fresh process, one
untimed warm-up chunk then a single timed pass stopping between chunks once
60 seconds have elapsed or when the corpus runs out. Fast paths finish all
11,926,226 VINs well inside 60 seconds; slower paths stop after 60 seconds. Raw
records are in
[`scripts/bench/api_compare_2026_12_28.json`](../scripts/bench/api_compare_2026_12_28.json),
which also holds the stream with its results discarded (3,526,423, 8,602,606
and 13,116,447 VIN/s at 1, 4 and 8 cores), `Rust decode_batch_jsonl_at`
(2,344,866, 5,886,838 and 7,950,252 VIN/s), and `Rust decode_parquet_to_file`
(744,336, 2,282,532 and 3,505,323 VIN/s).

| output | 1 core | 4 cores | 8 cores | rows (8c) | timed s (8c) | peak RSS (8c) |
|---|---:|---:|---:|---:|---:|---:|
| Rust `ArrowDecoder::decode_batch` — all columns in memory | 2,898,005 | 8,247,756 | 11,808,893 | 11,926,226 | 1.01 | 1.7 GB |
| `ultravin decode-compact` — `vins.parquet` + `vehicles.parquet` on disk | 2,912,154 | 7,990,278 | 10,464,987 | 11,926,226 | 1.14 | 0.7 GB |
| Rust `decode_batch_json_at`, flat — one JSON string | 2,326,271 | 5,709,452 | 8,021,031 | 11,926,226 | 1.49 | 2.4 GB |
| Python `decode_stream` — Arrow batches into pyarrow | 2,876,617 | 4,943,922 | 5,652,715 | 11,926,226 | 2.11 | 0.4 GB |
| `ultravin decode-parquet` — one wide Parquet file on disk | 702,575 | 1,966,651 | 2,730,486 | 11,926,226 | 4.37 | 0.4 GB |
| Python `decode_batch_json` — one JSON string | 954,178 | 1,623,294 | 1,799,929 | 11,926,226 | 6.63 | 11.8 GB |
| Rust `decode_batch_json_at`, full — one JSON string | 498,784 | 1,163,330 | 1,518,360 | 11,926,226 | 7.85 | 7.3 GB |
| Python `decode_batch` — a dict per VIN | 844,342 | 976,412 | 982,021 | 11,926,226 | 12.14 | 1.5 GB |
| Rust `decode_batch_flat_at` — flat results, every field read | 489,976 | 837,775 | 951,206 | 11,926,226 | 12.54 | 2.0 GB |
| `ultravin decode-batch --jsonl` — JSON lines on disk | 326,071 | 548,664 | 799,525 | 11,926,226 | 14.92 | 0.4 GB |
| Rust `decode_batch_stream_at` — full results, every field read on the calling thread | 687,345 | 747,697 | 755,374 | 11,926,226 | 15.79 | 1.2 GB |
| Rust `decode_batch_at` — full results, every field read | 592,148 | 671,717 | 695,026 | 11,926,226 | 17.16 | 2.0 GB |
| Python `decode_batch(full=True)` — a dict per VIN with every element | 102,262 | 103,009 | 102,180 | 6,140,000 | 60.09 | 2.1 GB |

Notes on memory and measurement:

- `py-stream-arrow` and `py-json-flat` (1, 4, and 8 cores) were re-run in an
  isolated wave after the 12 GB `py-json-flat` run triggered transient memory
  reclaim pressure on the immediately following `py-stream-arrow` 8-core cell;
  checksums matched across runs.
- `cli-decode-batch --jsonl` writes 28.2 GB to disk and is SSD write-bandwidth
  bound (~1.9 GB/s in this session vs ~2.8 GB/s SLC-cached on November 29); the
  in-memory `Rust decode_batch_jsonl_at` encoder improved +31.7% (6.03M → 7.95M
  VIN/s at 8 cores).
- In-memory driver cells preload the full 11.9M-VIN input file before timing
  (~0.5 GB in Rust `Vec<String>`, ~1.1 GB as a Python `list[str]`), which adds to
  reported `peak RSS`. Streaming Parquet and CLI paths stay at 0.4–0.7 GB.

## Headline: disk to disk (November 29, 2026)

`ultravin decode-compact SRC DST_DIR` from a release wheel: read a Parquet file
of VINs, write `vins.parquet` and `vehicles.parquet`. Each figure is rows divided
by the wall time of a fresh CLI process, startup included, over the full corpus
(Apple M2 Max, eight performance + four efficiency cores). The ratio is against
NHTSA MSSQL `spVinDecode` at 22.5 VIN/s.

| corpus | workers | VIN/s | vs NHTSA MSSQL | timed s | peak RSS MiB |
|---|---:|---:|---:|---:|---:|
| sorted New York, 11,926,226 | 1 | 2,228,699 | 99,053× | 5.35 | 560 |
| sorted New York, 11,926,226 | 4 | 5,964,441 | 265,086× | 2.00 | 646 |
| sorted New York, 11,926,226 | 8 | 8,352,664 | 371,229× | 1.43 | 736 |
| sorted New York, 11,926,226 | 12 | 8,648,807 | 384,391× | 1.38 | 824 |
| random synthetic, 20,000,000 | 1 | 231,148 | 10,273× | 86.52 | 751 |
| random synthetic, 20,000,000 | 4 | 820,746 | 36,478× | 24.37 | 841 |
| random synthetic, 20,000,000 | 8 | 1,245,910 | 55,374× | 16.05 | 974 |
| random synthetic, 20,000,000 | 12 | 1,228,556 | 54,602× | 16.28 | 1,134 |

Raw records are in
[`scripts/bench/headline_2026_11_29.json`](../scripts/bench/headline_2026_11_29.json)
(and summary figures in [`scripts/bench/results.json`](../scripts/bench/results.json)).

## By output (November 29, 2026)

Every public output path over the full 11,926,226 sorted New York VINs
(`target/bench/ny/ny-corpus-sorted.txt`), each cell in a fresh process, one
untimed warm-up chunk then a single timed pass stopping between chunks once
60 seconds have elapsed or when the corpus runs out. Fast paths finish all
11,926,226 VINs well inside 60 seconds; slower paths stop after 60 seconds
instead of imposing a small fixed row cap. Raw records are in
[`scripts/bench/api_compare_2026_11_29.json`](../scripts/bench/api_compare_2026_11_29.json),
which also holds the stream with its results discarded (2,554,208, 6,528,043
and 9,034,389 VIN/s at 1, 4 and 8 cores) and `Rust decode_parquet_to_file`
(640,836, 2,029,849 and 2,927,188 VIN/s).

| output | 1 core | 4 cores | 8 cores | rows (8c) | timed s (8c) | peak RSS (8c) |
|---|---:|---:|---:|---:|---:|---:|
| `ultravin decode-compact` — `vins.parquet` + `vehicles.parquet` on disk | 2,173,951 | 6,016,138 | 8,521,109 | 11,926,226 | 1.40 | 0.7 GB |
| Rust `ArrowDecoder::decode_batch` — all columns in memory | 1,669,849 | 5,830,411 | 7,265,024 | 11,926,226 | 1.64 | 1.7 GB |
| Rust `decode_batch_json_at`, flat — one JSON string | 1,509,940 | 4,514,547 | 5,613,951 | 11,926,226 | 2.12 | 2.4 GB |
| Python `decode_stream` — Arrow batches into pyarrow | 1,938,919 | 4,370,424 | 5,535,313 | 11,926,226 | 2.15 | 0.5 GB |
| `ultravin decode-parquet` — one wide Parquet file on disk | 659,947 | 1,775,326 | 2,530,365 | 11,926,226 | 4.71 | 0.5 GB |
| Python `decode_batch_json` — one JSON string | 1,025,940 | 1,568,364 | 1,739,952 | 11,926,226 | 6.85 | 11.9 GB |
| Rust `decode_batch_json_at`, full — one JSON string | 423,557 | 1,060,646 | 1,497,738 | 11,926,226 | 7.96 | 7.3 GB |
| `ultravin decode-batch --jsonl` — JSON lines on disk | 871,646 | 889,275 | 1,189,391 | 11,926,226 | 10.03 | 0.4 GB |
| Python `decode_batch` — a dict per VIN | 772,245 | 933,604 | 968,096 | 11,926,226 | 12.32 | 1.5 GB |
| Rust `decode_batch_flat_at` — flat results, every field read | 409,174 | 809,330 | 919,864 | 11,926,226 | 12.97 | 2.0 GB |
| Rust `decode_batch_stream_at` — full results, every field read on the calling thread | 659,720 | 744,245 | 741,039 | 11,926,226 | 16.09 | 1.2 GB |
| Rust `decode_batch_at` — full results, every field read | 554,571 | 651,985 | 665,690 | 11,926,226 | 17.92 | 2.0 GB |
| Python `decode_batch(full=True)` — a dict per VIN with every element | 100,794 | 103,052 | 103,293 | 6,210,000 | 60.12 | 2.1 GB |

Notes on memory and limits:

- In-memory driver cells preload the full 11.9M-VIN input file before timing
  (~0.5 GB in Rust `Vec<String>`, ~1.1 GB in Python `list[str]`), which adds to
  reported `peak RSS`. Streaming Parquet and CLI paths stay at 0.4–0.7 GB.

## Headline: disk to disk (November 14, 2026, commit 5ab93e6)

`ultravin decode-compact SRC DST_DIR` from a release wheel: read a Parquet file
of VINs, write `vins.parquet` and `vehicles.parquet`. Each figure is rows divided
by the wall time of whole fresh processes, startup included, repeated until ten
seconds have passed. One run per cell, Apple M2 Max, one-minute load average 3.0
at the start. The ratio is against NHTSA MSSQL `spVinDecode` at 22.5 VIN/s.

| corpus | workers | VIN/s | vs NHTSA MSSQL | passes | peak RSS MiB |
|---|---:|---:|---:|---:|---:|
| sorted New York, 11,926,226 | 1 | 1,963,445 | 87,264× | 2 | 747 |
| sorted New York, 11,926,226 | 4 | 5,142,356 | 228,549× | 5 | 814 |
| sorted New York, 11,926,226 | 8 | 6,906,661 | 306,963× | 6 | 897 |
| sorted New York, 11,926,226 | 12 | 7,338,780 | 326,168× | 7 | 989 |
| random synthetic, 20,000,000 | 1 | 234,846 | 10,438× | 1 | 798 |
| random synthetic, 20,000,000 | 4 | 827,139 | 36,762× | 1 | 905 |
| random synthetic, 20,000,000 | 8 | 1,197,917 | 53,241× | 1 | 1,026 |
| random synthetic, 20,000,000 | 12 | 1,113,817 | 49,503× | 1 | 1,198 |

Twelve workers add 6% over eight on the sorted corpus and lose 7% on the random
one: the last four cores are efficiency cores. The README therefore reports one,
four and eight. Raw records are in
[`scripts/bench/headline_2026_11_14.json`](../scripts/bench/headline_2026_11_14.json).

```bash
uv run --frozen python -m scripts.bench.api_compare --cells cli-decode-compact \
  --workers 1 --workers 4 --workers 8 --workers 12 --seconds 10 \
  --corpus ny-sorted=target/bench/ny/ny-corpus-sorted.txt \
  --corpus synthetic-20m=target/bench/realistic-corpus.txt
```
- `decode-batch --jsonl` writes 28.2 GB of JSONL per run (84.6 GB across 1, 4,
  and 8 cores back-to-back), so its 8-core figure reflects sustained NVMe
  SLC-cache write throttling (~1.4–2.8 GB/s depending on prior write load;
  1,003,344–1,177,865 VIN/s on a cool drive).
- `Python decode_batch_json` produces 200k-VIN JSON chunks that include a few
  non-ASCII characters (`Ü`, `–`), causing CPython to widen the 373 MB UTF-8
  chunk to UCS-2 (746 MB) while macOS `ru_maxrss` retains freed `MADV_FREE`
  pages across varying chunk sizes.

```bash
uv run --frozen python -m scripts.bench.api_compare \
  --corpus ny-sorted=target/bench/ny/ny-corpus-sorted.txt \
  --workers 1 --workers 4 --workers 8 --seconds 60
```

## By output (November 14, 2026, commit 73e464d)

Every public output path on the same input, each cell a fresh process, one
untimed pass then whole passes for at least three seconds. Rust result cells
read every field of every result into a checksum; JSON cells sum the output
length; Arrow cells build every column; file cells write real files and include
process startup. Python dict cells are capped at 200,000 VINs. Raw records are in
[`scripts/bench/api_compare_2026_11_14.json`](../scripts/bench/api_compare_2026_11_14.json),
which also holds the stream with its results discarded (the method of the
headlines below): 2,779,019, 7,951,029 and 12,089,567 VIN/s
sorted, 293,728, 1,061,022 and 1,878,385 synthetic.
The `decode-batch --jsonl` rows were re-measured at commit `f35e97b` over ten
seconds, after that command began writing each vehicle once per batch.

First 2,000,000 sorted New York VINs: the table is in the
[README](../README.md#by-output). First 2,000,000 synthetic VINs, where nothing
repeats:

| output | 1 core | 4 cores | 8 cores | peak memory |
|---|---:|---:|---:|---:|
| Rust `ArrowDecoder::decode_batch` — all columns in memory | 191,999 | 585,217 | 937,853 | 0.8 GB |
| Rust `decode_batch_json_at`, flat — one JSON string | 161,742 | 587,122 | 1,075,586 | 1.8 GB |
| `ultravin decode-compact` — `vins.parquet` + `vehicles.parquet` on disk | 196,867 | 684,730 | 1,019,684 | 0.8 GB |
| Python `decode_stream` — Arrow batches into pyarrow | 194,655 | 591,891 | 904,317 | 0.4 GB |
| Python `decode_batch_json` — one JSON string | 146,461 | 417,092 | 615,753 | 5.5 GB |
| `ultravin decode-parquet` — one wide Parquet file on disk | 120,816 | 366,435 | 557,520 | 0.4 GB |
| Rust `decode_batch_json_at`, full — one JSON string | 132,618 | 410,066 | 626,977 | 8.8 GB |
| `ultravin decode-batch --jsonl` — JSON lines on disk | 126,567 | 443,531 | 744,035 | 0.3 GB |
| Rust `decode_batch_flat_at` — flat results, every field read | 145,075 | 272,304 | 291,513 | 1.4 GB |
| Rust `decode_batch_stream_at` — full results, every field read on the calling thread | 248,639 | 595,557 | 571,505 | 0.5 GB |
| Rust `decode_batch_at` — full results, every field read | 163,501 | 263,901 | 300,206 | 3.2 GB |
| Python `decode_batch` — a dict per VIN | 153,238 | 244,572 | 236,765 | 0.4 GB |
| Python `decode_batch(full=True)` — a dict per VIN with every element | 43,125 | 45,595 | 48,443 | 1.0 GB |

Reading a full result on the calling thread caps the stream near 800,000 VIN/s
on sorted input however many workers decode; work that can run per batch on the
workers (`Db::decode_batch_map_at`) is not bound by that.

```bash
uv run --frozen python -m scripts.bench.api_compare --workers 1 --workers 4 --workers 8
```

## Real fleet: New York registrations (November 12, 2026, commit a758e6d)

The headline corpus below is synthetic: one random vehicle per VIN, 78% of them
from low-volume makers. A real fleet looks different, so this corpus is every
17-character VIN in New York's public [Vehicle, Snowmobile, and Boat
Registrations](https://data.ny.gov/d/w4pv-hbkt)
file: **11,926,226 unique VINs**, 0.5% from low-volume makers, 0.3% with a wrong
check digit. Only 317,515 distinct combinations of positions 1-8, 10 and 11
occur (plus 12-14 for low-volume makers), so 97% of the VINs describe a
vehicle the decoder has already seen; 4,153 combinations cover half the fleet.

Real VINs are also dearer to decode. They come from large manufacturers with
large schemas: about 79.5k instructions per VIN against 27.5k on the synthetic
corpus. Same host and command as the headline, one run per cell, load average
2-3 before the twelve-worker runs:

| workers | input | VIN/s | cycles/VIN |
|---:|---|---:|---:|
| 12 | published order | 1,410,887 | 24.8k |
| 12 | sorted | 1,382,942 | 25.0k |
| 12 | shuffled | 881,072 | 39.6k |
| 4 | published order | 619,707 | 21.5k |
| 4 | sorted | 620,870 | 21.5k |
| 4 | shuffled | 397,427 | 33.2k |
| 1 | published order | 158,115 | 21.2k |
| 1 | sorted | 159,869 | 21.0k |
| 1 | shuffled | 102,890 | 32.5k |

Each stream now [reuses results across VINs that differ only by
serial](../PERFORMANCE_IMPROVEMENTS.md#november-12-result-reuse-cache): one
table of 16,384 entries (about 230 MB when full) shared by all its workers.
A hit hands the output row the entry's element list by reference instead of
copying it, and a hit on the entry a recycled output row already shares
writes only the VIN. With hits that cheap a worker batch takes microseconds, so the
stream now sizes batches at 64 VINs × 4 slots per worker instead of 24 × 4
(otherwise twelve sorted workers spend over 40% of their CPU time in the kernel handing
batches over; [slot plans](../PERFORMANCE_IMPROVEMENTS.md#november-12-result-reuse-cache)).
Same corpus and command, one run per cell, load average 2-9:

| workers | input | before VIN/s | with reuse VIN/s | cycles/VIN, before → with |
|---:|---|---:|---:|---:|
| 12 | sorted | 1,310,992 | **7,292,891** | 25.4k → 4.3k (5.9×) |
| 12 | shuffled | 790,892 | 1,097,599 | 40.5k → 30.8k |
| 1 | sorted | 159,869 | **1,864,874** | 21.0k → 1.9k (11×) |
| 1 | shuffled | 102,890 | 156,584 | 32.5k → 21.4k |

Shuffled input hits 50% at the default; with `ULTRAVIN_RESULT_CACHE=65536`
(about 0.9 GB, whatever the worker count) it hits 74% and reaches 242,569
VIN/s on one worker and 1,774,319 on twelve.

The file is published nearly sorted, so the first two orders match. Build the
corpus (a 12.5M-row download) and run one cell:

```bash
uv run -- python -m scripts.bench.ny_corpus
cargo build -p ultravin --release --locked --example throughput
RAYON_NUM_THREADS=1 ULTRAVIN_NOW_MICROS=1788220800000000 \
  target/release/examples/throughput target/bench/ny/ny-corpus.txt 10 batch full auto
```

The dataset is refreshed by the state, so a later download differs; the
manifest written beside the corpus records its SHA-256 (this run:
`be72f287…03d7` for the published order).

## Headline throughput (September 25, 2026, commit 56cf2e9)

Commit `56cf2e9` (the [September 25 instruction
cuts](../PERFORMANCE_IMPROVEMENTS.md#september-25-sorted-input-instruction-cuts)),
the same host, corpus, command and method as the section below. Each worker
count and input order ran this build and the previous headline's decoder
(`c7cea32`, the same decoder as `c54a2ee`) back to back, twice: 1/4/12, then
12/4/1 with the order reversed. Medians of the two trials:

| workers | input | previous VIN/s | this build VIN/s | cycles/VIN, previous → this | vs NHTSA MSSQL |
|---:|---|---:|---:|---:|---:|
| 12 | sorted | 2,078,726 | **2,375,066** | 11.96k → 10.34k (1.16×) | ~105,558× faster |
| 12 | random | 1,111,145 | **1,439,568** | 21.39k → 19.15k (1.12×) | ~63,981× faster |
| 4 | sorted | 1,405,328 | **1,606,742** | 9.31k → 7.92k (1.18×) | ~71,411× faster |
| 4 | random | 709,574 | **891,536** | 17.34k → 14.51k (1.19×) | ~39,624× faster |
| 1 | sorted | 329,203 | **473,698** | 9.21k → 7.06k (1.30×) | ~21,053× faster |
| 1 | random | 203,475 | **226,265** | 16.30k → 14.16k (1.15×) | ~10,056× faster |

Instructions per VIN fell from about 33.6k to 27.3k in every run. The host was
busier than in the earlier September 25 session: the unchanged previous decoder
reached only 1,111,145 VIN/s at twelve workers here against 1,464,108 then, so
this build's twelve-worker figures sit just below the earlier headline's. Other
work swung single trials widely (the previous decoder's sorted twelve-worker
trials were 2,543,365 and 1,614,086), so the throughput ratios are noisy; the
cycle ratios are the steadier comparison. Each run waited up to five minutes for
a one-minute load average of at most 3.5; this build's runs started at 2.9–3.5. Each
process times complete passes until at least ten seconds have elapsed; both of
this build's sorted twelve-worker trials, and the previous decoder's first,
finished a pass sooner and timed two. Throughput is total timed rows divided by
elapsed time.

Trials, this build, in run order: random 214,162 / 238,368 (one worker),
858,497 / 924,576 (four), 1,546,341 / 1,332,796 (twelve); sorted 460,210 /
487,186, 1,507,617 / 1,705,866, 2,280,257 / 2,469,875. Binary SHA-256
`883e5795…9f73`. Raw runs:
[`scripts/bench/headline_2026_09_25.json`](../scripts/bench/headline_2026_09_25.json).

## Headline throughput (September 25, 2026)

Commit `c54a2ee`, Apple M2 Max (eight performance and four efficiency cores),
**20,000,000 unique synthetic VINs**, automatic batching, decode clock frozen at
`2026-09-01T00:00:00Z`. About 95% of the VINs are valid; 5% carry one
realistic defect (a mistyped character, a wrong check digit, or two adjacent
characters swapped).

| engine | VIN/s | vs NHTSA MSSQL |
|---|---:|---:|
| **ultravin** — 12 cores, sorted input | **2,452,450** | ~108,998× faster |
| **ultravin** — 12 cores | **1,464,108** | ~65,072× faster |
| **ultravin** — 4 cores, sorted input | **1,379,018** | ~61,290× faster |
| **ultravin** — 4 cores | **795,694** | ~35,364× faster |
| **ultravin** — 1 core, sorted input | **374,492** | ~16,644× faster |
| **ultravin** — 1 core | **205,035** | ~9,113× faster |

### Why the corpus changed

The September 23 corpus came from `ultravin.generate()`, which from August 26
pinned only the one or two positions of a single drawn pattern and filled every
other VDS/plant position from the whole alphabet. Real VINs choose every
position from the manufacturer's scheme, so ~99.5% of those VINs decoded with
errors 5 and 14 ("errors in a few positions", "unused positions"). The
generator now draws open positions from the characters the WMI's patterns
accept, decodes every candidate, and keeps a VIN only if it has no penalized
error code; `invalid_rate` (default 5%) adds realistic broken VINs.

### Paired comparison with the old corpus

Every worker count ran the old corpus, the new corpus and the new corpus sorted
back to back, twice (1/4/12, then 12/4/1 in reverse corpus order), on one binary
(SHA-256 `033f9118…`). Medians of the two trials:

| workers | old corpus | new corpus | new / old | new, sorted |
|---:|---:|---:|---:|---:|
| 12 | 1,336,194 | 1,464,108 | 1.10× | 2,452,450 |
| 4 | 890,074 | 795,694 | 0.89× | 1,379,018 |
| 1 | 231,524 | 205,035 | 0.89× | 374,492 |

Valid VINs cost about 11% more to decode than the old, mostly invalid ones at one
and four workers. The twelve-worker old-corpus trials split widely (1,491,364
and 1,181,023), so that ratio is noise. The host was busier than on September 23:
other work kept the one-minute load average at 2.9–3.5 when trials started (one
at 6.0), so each trial waited at most five minutes for a load of 3.5 or less.
That depresses every row, including the old corpus, which ran 5–28% below its
September 23 figures. Sorting gains ~1.7–1.8× on the new corpus, against
~1.5–1.7× on the old one.

Trials, in run order per row: new corpus 214,913 / 195,157 (one worker), 827,598
/ 763,791 (four), 1,465,817 / 1,462,398 (twelve); sorted 374,740 / 374,243,
1,396,814 / 1,361,221, 2,535,811 / 2,369,090. Raw runs:
[`scripts/bench/realistic_corpus_2026_09_25.json`](../scripts/bench/realistic_corpus_2026_09_25.json).

```sh
cargo build -p ultravin --release --example throughput
UV_FROZEN=1 uv run --frozen maturin develop --uv --release --locked
UV_FROZEN=1 uv run python -m scripts.bench.large_corpus --count 20000000 \
  --out target/bench/realistic-corpus.txt \
  --manifest target/bench/realistic-corpus.manifest.json
LC_ALL=C sort target/bench/realistic-corpus.txt > target/bench/realistic-corpus-sorted.txt
RAYON_NUM_THREADS=12 ULTRAVIN_NOW_MICROS=1788220800000000 \
  target/release/examples/throughput \
  target/bench/realistic-corpus.txt 10 batch full auto
```

The corpus (SHA-256 `03b610da…5ea9`) is built from the `2026_09` data month;
its manifest records the generator call, invalid rate, check-digit failures
(925,618) and diversity counts.

## Headline throughput (September 23, 2026)

~99.5% of this corpus's VINs are invalid (see [why the corpus
changed](#why-the-corpus-changed)); kept for history.

Commit `5750746`, Apple M2 Max (eight performance and four efficiency cores),
**20,000,000 unique synthetic VINs**, automatic batching, decode clock frozen at
`2026-09-01T00:00:00Z`.

| engine | VIN/s | vs NHTSA MSSQL | vs September 15 |
|---|---:|---:|---:|
| **ultravin** — 12 cores | **1,853,346** | ~82,371× faster | 1.61× |
| **ultravin** — 4 cores | **935,066** | ~41,558× faster | 1.79× |
| **ultravin** — 1 core | **257,709** | ~11,454× faster | 1.57× |

Each figure is the median of two fresh-process trials, run 1/4/12 then 12/4/1,
with the September 15 method: one untimed unique warm pass, then one timed
unique pass including calibration, live tuning, full native results, order
restoration, and synchronous cleanup. Trials were 260,117 / 255,301 (one
worker), 932,712 / 937,420 (four), and 1,842,584 / 1,864,109 (twelve). The host
is shared with other work, so each trial waited until the one-minute load
average was at most 2.5 (2.2–2.5 at start). Automatic batching chose 32 rows ×
3 slots on one and four workers and 24 rows × 4 slots on twelve. The timed
binary is SHA-256 `f7490705…9468`.

The gain comes from the September 22 decoder work: vehicle-type defaults leave
the per-year passes and are copied as prebuilt records into the winning
result; repeated correction texts and make names are shared instead of
rebuilt; several scans, a sort, and a character-by-character truncation are
gone; and the correction charsets and pattern-literal buckets are compact.
Steady-state instructions per VIN on the native path fall from 62.6k to about
33k. All 1,862,306 full-result fingerprints, plus 298,507 fingerprints of this
corpus, match the previous build byte for byte. The native slot plans were
then re-measured on the faster decoder
([raw runs](../scripts/bench/native_plan_grid_2026_09_23.json)); smaller plans
that keep each worker's in-flight results in cache add about 10% at four
workers and 20% at eight, and match the old pick within noise at twelve.
Reproduce with the commands in the September 15 section below.

## Sorted input (September 23, 2026)

The same twenty million VINs, byte-sorted (`LC_ALL=C sort`, SHA-256
`5a4ee330…381f`), decode ~1.5–1.7× faster. Commit `25bec64`, same host,
command, and warm-then-time method as the headline; binary SHA-256
`61afde15…6afa`. Each worker count ran shuffled and sorted back to back, in
the order 1/4/12 then 12/4/1 with the pair reversed, on a busier host (one-minute
load 2.1–3.0 at start) than the headline.

| workers | shuffled VIN/s | sorted VIN/s | sorted / shuffled | sorted vs NHTSA MSSQL |
|---:|---:|---:|---:|---:|
| 12 | 1,764,776 | **2,616,845** | 1.48× | ~116,304× faster |
| 4 | 935,584 | **1,475,034** | 1.58× | ~65,557× faster |
| 1 | 224,828 | **381,362** | 1.70× | ~16,949× faster |

Trials: shuffled 215,416 / 234,239, 927,208 / 943,960, and 1,756,375 /
1,773,178; sorted 391,814 / 370,910, 1,479,174 / 1,470,895, and 2,450,886 /
2,782,804. Instructions per VIN are the same for both orders (27.4k–28.3k).
Cycles per VIN fall from about 14.2k–17.9k to 8.7k–11.7k. Sorting groups each
manufacturer's VINs together, so their pattern tables stay in cache. Twelve
sorted workers finish the corpus in about eight seconds, under the ten-second
window, so that row timed two passes over the corpus. The warm pass had already
touched every VIN, so the second timed pass repeats the same work rather than a
cheaper one.

The chart and README keep the headline's quieter-host shuffled rows and add
these sorted rows, so sorted-versus-shuffled gains read from the chart
understate the paired ratios above. Raw runs:
[`scripts/bench/sorted_corpus_2026_09_23.json`](../scripts/bench/sorted_corpus_2026_09_23.json).

```sh
LC_ALL=C sort target/bench/independent-sink-corpus.txt \
  > target/bench/independent-sink-corpus-sorted.txt
RAYON_NUM_THREADS=12 ULTRAVIN_NOW_MICROS=1788220800000000 \
  target/release/examples/throughput \
  target/bench/independent-sink-corpus-sorted.txt 10 batch full auto
```

## Headline throughput (September 15, 2026)

Commit `66b5622`, Apple M2 Max (eight performance and four efficiency cores),
**20,000,000 unique synthetic VINs**, automatic batching, decode clock frozen at
`2026-09-01T00:00:00Z`.

| engine | VIN/s | vs NHTSA MSSQL |
|---|---:|---:|
| **ultravin** — automatic batches, 12 cores | **1,147,742** | ~51,011× faster |
| **ultravin** — automatic batches, 4 cores | **521,234** | ~23,166× faster |
| **ultravin** — automatic batches, 1 core | **164,316** | ~7,303× faster |
| corgi v3 (binary index, published) | ~83 | ~3.7× faster |
| corgi v2 (SQLite, published) | ~33 | ~1.5× faster |
| NHTSA MSSQL (`spVinDecode`, SQL Server) | 22.5 | 1× (baseline) |
| NHTSA Postgres (`spvindecode`) | 19.5 | ~1.2× slower |
| NHTSA vPIC web API (public rate limit) | ~10 | ~2.3× slower |

The right-hand column divides each rate by the NHTSA MSSQL rate of 22.5 VIN/s.
ultravin's core scaling is a separate fact about the same three rows: four cores
reach ~3.2× and twelve cores ~7.0× of its single-core rate.

Each ultravin figure is the median of two fresh-process trials, run 1/4/12 and
then reversed to 12/4/1. Every process loads the corpus and completes one
untimed unique warm pass, then times one complete unique pass; calibration, live
batch tuning, full native result construction, input-order restoration, and
synchronous cleanup are all inside the timer. The individual trials were
163,359 / 165,273 VIN/s (one worker), 524,792 / 517,676 (four), and
1,128,545 / 1,166,940 (twelve). The one-minute load average was 1.2–2.0 when each
trial started; the host is shared but was otherwise idle.

The input is the hashed twenty-million-VIN corpus
(`target/bench/independent-sink-corpus.txt`, SHA-256 `0d6224e9…bd9a`) and the
timed binary is SHA-256 `0a1fd680…ec58`. Twenty million rows are required, not
decorative: the [corpus-size
gate](LARGE_CORPUS_BENCHMARK_2026_09_14.md#corpus-size-requirement) wants at
least ten seconds of unique input at the fastest observed rate, and the previous
ten-million corpus yields only 8.6 seconds at 1,166,940 VIN/s. The `throughput`
example does not enforce that gate itself — given a corpus too small for the
requested window it loops and repeats VINs — so size the corpus before timing.

Twelve workers beat the September 14 session's 630,092 VIN/s by 82%. That gap is
shipped native-stream work rather than a measurement artifact: this exact binary
is the confirmed candidate in the [twelve-worker native
report](NATIVE_MILLION_2026_09_15.md), which measured 1,037,755 VIN/s on a
busier host. The single-core rise from the September 14 session's 105,372 VIN/s
is corroborated independently: the [native worker
auto](NATIVE_WORKER_AUTO_2026_09_15.md) session records a reference serial rate
of 174,387 VIN/s — the median of four production calibration observations
ranging from 158,408 to 181,678 VIN/s — so 164,316 sits inside an independently
measured range.
The corgi and NHTSA rows are their earlier published or measured figures, were
not re-run here, and are compared against the NHTSA MSSQL baseline like every
other row.

These figures and their provenance live together in
[`scripts/bench/results.json`](../scripts/bench/results.json); `make chart`
renders `assets/benchmark.svg` from that file, caption included. Reproduce:

```sh
cargo build -p ultravin --release --example throughput
RAYON_NUM_THREADS=12 ULTRAVIN_NOW_MICROS=1788220800000000 \
  target/release/examples/throughput \
  target/bench/independent-sink-corpus.txt 10 batch full auto
```

Set `RAYON_NUM_THREADS` to 1 or 4 for the other ultravin rows. Regenerating the
corpus needs the native extension, because `scripts/bench/large_corpus.py`
imports `ultravin` to drive its VIN generator, so a fresh checkout builds first:

```sh
UV_FROZEN=1 uv run --frozen maturin develop --uv --release --locked
UV_FROZEN=1 uv run python -m scripts.bench.large_corpus --count 20000000 \
  --out target/bench/independent-sink-corpus.txt \
  --manifest target/bench/independent-sink-corpus.manifest.json
```

The generated bytes depend on the embedded vPIC data month, which the manifest
records as `data_month: 2026_08`; a different month regenerates a different
corpus and a different hash. The manifest
(`target/bench/independent-sink-corpus.manifest.json`) also carries the full
SHA-256 abbreviated above, alongside the database identity and diversity counts.

## Earlier throughput (random corpus, September 9, 2026)

Measured September 9, 2026: the Rust engine decodes **84,822 VIN/s on one core** and **195,203 VIN/s in
four-core batches** over the random 5,000-VIN corpus. Both are medians of three
60-second windows after warming the entire corpus; the starting September 9
build (`d536710`) and candidate (`54cbf7f`) ran in alternating order on the same
Apple M1 Max.

| engine | VIN/s | vs ultravin (1 core) |
|---|---|---|
| **ultravin** — batched, 4 cores | **195,203** | ~2.3× faster |
| **ultravin** — 1 core | **84,822** | 1× |
| corgi v3 (binary index, published) | ~83 | ~1,022× slower |
| corgi v2 (SQLite, published) | ~33 | ~2,570× slower |
| NHTSA MSSQL (`spVinDecode`, SQL Server) | 22.5 | ~3,770× slower |
| NHTSA Postgres (`spvindecode`) | 19.5 | ~4,350× slower |
| NHTSA vPIC web API (public rate limit) | ~10 | ~8,482× slower |

The paired baseline measured 71,556 VIN/s single-core and 178,083 VIN/s batched:
**1.19× and 1.10× improvements**, respectively. The 2× target remains unmet.
Both builds produced identical output over all **1,862,306 full-result
fingerprints** in the compatibility suite derived from the `2026_08` answer key;
this was not a new SQL-oracle comparison. The
[follow-up report](THROUGHPUT_2026_09_09_FOLLOWUP.md) includes reproduction
commands, broader-corpus results and startup costs;
[the raw report](../scripts/bench/throughput_2026_09_09_followup.json) retains
every sample and build/input hash.

The [earlier September report](THROUGHPUT_2026_09.md) preserves the separate
comparison against v2.1.2. Compare each paired session on its own; do not multiply
successive speedups. An older 121,359 VIN/s result used ten cores, not four.

Measurement notes:

- The host was shared. Current samples ranged from 84,806–87,979 VIN/s
  single-core and 194,519–195,458 VIN/s batched. These measure the Rust engine;
  Python dictionary construction and parquet I/O have separate costs.
- Batches use `RAYON_NUM_THREADS=4`; the machine has 10 physical cores. Batched
  throughput is about 2.3× the single-core rate.
- The September 9 follow-up used the release profile (`opt-level=3`, `lto="fat"`,
  `codegen-units=1`) without debug information, with the same artifact,
  allocator, lockfile, harness and Rust 1.98.1 compiler in both builds.
- On a separate 100,000-VIN stress corpus, two alternating 20-second windows
  per build/mode measured 1.16× single-core and 1.08× batch improvement. That
  synthetic compatibility sample is not a fleet distribution.
- Median first-decode time increased from 1.459 to 1.755 ms for the Honda VIN
  and from 3.082 to 3.367 ms for the Ford VIN: about 0.3 ms extra for the new
  indexes. These used seven alternating fresh processes per build/VIN, the
  system allocator and an unflushed filesystem cache; see the follow-up report.
- corgi figures are derived from previously published latency (~12 ms v3,
  ~30 ms v2), not re-measured here. SQL-oracle figures are carried forward from
  earlier runs over the shared corpus; neither SQL engine was re-run in September.
- MSSQL ran SQL Server 2022 under amd64 emulation on Apple Silicon with the
  `2026_06` dump. That understates its performance on native hardware.
- The vPIC API row is the previously cited [~10 requests/s rate limit](https://cardog.app/blog/corgi-vin-decoder), not a
  decode-latency measurement. Ratios use the rounded comparison rates shown.

## Earlier latency and artifact measurements (2026-08-24)

Re-measured 2026-08-24 on the same Apple Silicon host, against the
`2026_08` artifact — no benchmark-motivated code change in this round, so the
gains are the accumulated effect of the API redesign and the newer toolchain,
not a targeted optimization. Criterion's own stored baseline scores the warm
decode 6.2% faster and the fixed-work batch 12.6% faster (both p = 0.00).

The prior round's context still applies: memoizing `valid_chars_in_key` (the E6
unused-position scan in `errors.rs` re-expanded every matched pattern key on
every pass, compiling a regex per bracket key) is byte-identical output —
verified by checksumming the full JSON of 7,900 decodes before and after — and
is worth ~1.4× on decode; the attributes shape is worth ~2× on the Python
`decode_batch` path (2.4× on 10 cores), which is marshalling-bound rather than
decode-bound. These August measurements used a contended host (load average
5–9); their methodology differs from the September throughput runs above.

These measurements predate the September optimization. Warm single-VIN latency
and the Criterion corpus were not re-measured in September. The latest
first-decode measurements are summarized above; the tables below preserve the
August results.

### Acceptance targets (August snapshot)

| metric | target | baseline | August 24 | met? |
|---|---|---|---|---|
| warm single-decode | < 50 us | 4204 us | **38.4 us** | **yes** |
| cold-start (fresh process, load + 1 decode) | < 5 ms | 29.3 ms | **0.753 ms** (median, n=11) | **yes** |
| batch throughput (1 core) | > 100k VIN/s | 325 VIN/s | **31.4k VIN/s** | no |
| artifact download (compressed) | <= ~21 MB | 20.0 MB gzip | **19.42 MB** gzip-9 / 14.26 MB zstd-19 | **yes** |

3 of 4 acceptance targets met (warm decode, cold-start, download). Single-core
batch (31.4k VIN/s, up from 27.4k) is the one remaining miss — the > 100k
VIN/s/core target needs a deeper compute rewrite that risks parity and was not
attempted. Cold-start is unchanged in substance (it is dominated by the artifact
load, which this round did not touch); the 0.670 → 0.753 ms difference is host
load and a slightly larger artifact, not a regression. The artifact grew with the
`2026_08` data refresh (82.9 → 83.4 MB on disk), which is why the compressed
sizes ticked up while staying well inside the 21 MB target.

### Where the remaining decode time goes

A stage ablation (each stage disabled in turn, fixed work, min-of-9 over the
5,000-VIN corpus) after the memo, for anyone tempted to add a "fast mode":

| stage disabled | speedup | what it costs |
|---|---|---|
| suggested-VIN repair (`errorcode`) | 1.20× | codes 2/3/4/5/14, Suggested VIN, Possible Values; 0.8% of VINs decode different attributes, because error weight is the top key of the best-pass scorer |
| 4th decode pass (ambiguous model year) | 1.42× | 13.3% of VINs get a different model year |
| vehicle specs / defaults / formula patterns / conversions | 1.01–1.09× each | the corresponding elements |

The memo already captured ~70% of what disabling the error machinery outright
would have bought, with identical output — which is why no fast-mode flag
exists. Everything below 1.1× is not worth an API surface.

### ultravin vs corgi vs Postgres (identical "decode one VIN" task)

| engine | single decode (warm) | cold-start | artifact (download) | notes |
|---|---|---|---|---|
| **ultravin** (Rust, in-proc) | **38.4 us** | **0.753 ms** | **19.42 MB** gzip | zero-copy embedded rkyv; multi-core batch ~94k VIN/s @4 cores |
| corgi v2 (SQLite, published) | ~30 ms | n/a | ~21 MB gzip | `@cardog/corgi` 2.0.1, ISC/TS |
| corgi v3 (binary index, published) | ~12 ms | n/a | ~21 MB gzip | blog/roadmap figure |
| Postgres oracle (`spvindecode`) | ~61.5 ms | n/a (server) | n/a | full SQL round-trip over localhost TCP |

ultravin warm decode is ~312x faster than corgi v3 (published), ~781x faster
than corgi v2, and ~1,601x faster than the Postgres round-trip oracle, on the
same VIN, with a smaller compressed download.

## Earlier throughput optimization rounds

Before the September optimization, four rounds improved throughput with
byte-identical output:

- the per-thread `(wmi, model_year)` memoization of the suggested-VIN correction
  charset (`valid_charset`), which removed ~60% of the hot path: single-core
  3,756 → 10,339 VIN/s, batch 22,338 → 47,990 VIN/s; then
- an allocation + matching rewrite (custom fixed-length token matcher for
  bracket keys in place of the regex engine, `from_utf8_unchecked` arena reads
  validated once at load, `Cow<'static, str>` decode items, an O(1) `element_by_id`
  index, FxHash for the integer-keyed sets, interned PyDict keys), which raised
  single-core **9,717 → 14,291 VIN/s** and batch **43,608 → 54,801 VIN/s**; then
- an allocator + marshalling round (cut the remaining per-decode allocations, a
  sharded `mimalloc` global allocator so the parallel batch path stops
  serializing on the global heap lock, and interned element-metadata PyStrings),
  which raised single-core **14,291 → 19,331 VIN/s** and batch **54,801 →
  111,496 VIN/s**, and cut warm single-decode 202.8 → 44.8 us (same host, same
  60 s methodology, before/after measured together); then
- a per-thread memo of `valid_chars_in_key`, the key expansion the E6
  unused-position scan re-ran for every matched pattern key on every pass
  (compiling a fresh regex per bracket key), which raised single-core **19,331 →
  25,175 VIN/s**, and batch **111,496 → 121,359 VIN/s** measured across all 10
  cores as the earlier rounds were. Verified identical by checksumming the full
  JSON output of 7,900 decodes with and without the memo. These 10-core numbers
  are historical and use a different core count from the current headline table.

## Earlier Python output-shape measurements (`full=True`)

Past a certain point the Rust decode stops being the cost and **marshalling into
Python does**. The `full=True` shape returns ~41 elements per VIN as 15-key dicts
— about 615 `PyDict_SetItem` calls, all GIL-serial, after the parallel decode has
already finished. Measured at 22.6 ns per dict store, that is ~13.9 us/VIN, i.e.
most of the wall clock. The default `attributes` shape replaces the element list
with one `variable -> value` dict: ~41 stores instead of ~615.

These figures are why the cheap shape is the default: the columns below were
measured when `elements` still was, so read `full=True` as "what you used to get
for free" and `default` as the shape a caller now gets without asking.

Earlier measurements over the 5,000-VIN corpus, four cores, min-of-15, release
wheel. These were not re-run in September:

| path | `full=True` | default |
|---|---|---|
| `decode_batch` → `list[dict]` | 30.9 us/VIN | **15.7 us/VIN** (2.0×) |
| `decode_batch_json` → str | 16.4 us/VIN | **11.9 us/VIN** (1.4×) |
| realistic pipeline: decode → 40-field pydantic model | 41.2 us/VIN | **20.9 us/VIN** (2.0×) |

(On all 10 cores the same comparison reads 26.9 → 11.0 us/VIN, a 2.4× gain: the
more cores the parallel decode gets, the larger a share the GIL-serial
marshalling is, so the shape matters *more* on bigger machines, not less.)

The pipeline row is the one that matters: with `full=True` the caller pays us to
build 615 dict entries, then pays Python again to collapse them to the ~41 it
wanted. Pydantic validation of 40 fields is only 4.0 us of that total — the
decoder's output shape, not the consumer's validation, was the bottleneck.

Two things the default shape is *not*: it is not a decode-time saving (identical
work happens in Rust), and it is not lossless — it keeps `variable -> value` and
drops the 13 provenance columns, including `source`, which distinguishes a value
the VIN encodes from a vehicle-type default (53.6% of all rows are `Default`).
That is what `full=True` is for.

An earlier attempt at the same target — interning the `value`/`attribute_id`/
`source`/`keys` `PyString`s — was measured at **+2–3%** and reverted: CPython
already interns much of that text, and the cost is the dict stores themselves,
not the string allocation. Recorded here so nobody re-tries it.

### Reproduce the earlier 60-second comparison

For the current three-run, 20-second medians, use the
[September reproduction commands](THROUGHPUT_2026_09.md#reproduce).

```sh
# 1. Postgres oracle (parity dump already loaded) + corpus
make oracle-up
uv run -- python -m scripts.bench.build_corpus            # writes scripts/bench/corpus.txt

# 2. ultravin (in-process engine): single-stream + batched, 60 s each
RAYON_NUM_THREADS=4 cargo run -p ultravin --example throughput --release -- scripts/bench/corpus.txt 60

# 3. NHTSA Postgres
uv run -- python -m scripts.bench.throughput postgres --seconds 60

# 4. NHTSA MSSQL: SQL Server 2022 (amd64 emulation) + restore the .bak
uv pip install pymssql                                     # optional client, not a project dep
make download-bak MONTH=2026_06
docker run -d --name ultravin-mssql --platform linux/amd64 \
  -e ACCEPT_EULA=Y -e MSSQL_SA_PASSWORD='Ultravin!2026' -e MSSQL_PID=Developer \
  -p 1433:1433 -v "$PWD/downloads:/bak:ro" mcr.microsoft.com/mssql/server:2022-latest
uv run -- python -m scripts.bench.mssql_setup --bak /bak/VPICList_lite_2026_06.bak
uv run -- python -m scripts.bench.throughput mssql --seconds 60

# 5. Regenerate assets/benchmark.svg from scripts/bench/results.json
make chart
```

The MSSQL steps pin `2026_06` while the Postgres oracle runs the current dump.
That one-month skew is deliberate and irrelevant for throughput — the row counts
are near-identical, and the two engines are never compared row-for-row here (see
[ORACLE_TUNING.md](ORACLE_TUNING.md)).

## Earlier measurement methodology (August snapshot)

### Warm single-decode & batch (criterion)
`crates/ultravin/benches/decode.rs` (criterion, `harness = false`).
Run: `cargo bench -p ultravin --bench decode`.

- `warm_single`: `decode_with(db, "1HGCM82633A004352", fixed_clock, 2026)` with the
  db already loaded (`Db::embedded()`); fixed clock so the number is stable.
  → **time: [38.282 µs 38.410 µs 38.545 µs]**.
- `batch/corpus`: single-thread loop over the 223 valid 17-char VINs from the
  frozen parity corpus (`benches/vins.txt`).
  → **thrpt: [31.118k 31.411k 31.697k elem/s]** ≈ 31.4k VIN/s/core
  (7.10 ms median for 223 VINs).
- `warm_single_sysclock`: same as `warm_single` but via the system-clock
  `decode()` entry point → 38.8 µs (clock read is negligible).

### Cold-start
`crates/ultravin/examples/cold.rs` — a fresh process that times from `main`
entry to first decode complete (this captures the artifact load: `AlignedVec`
copy of the ~79 MB body + `rkyv::access` validation — zero-copy, no
deserialize-to-owned — then one decode).
Run: `cargo build -p ultravin --example cold --release && target/release/examples/cold <VIN>`.

- In-process (Rust engine, load + first decode), 11 fresh runs, median: **0.753 ms**
  (min 0.647, with one 6.76 ms cold-cache outlier on the first run).
- External wall-clock (process spawn + exit, `time`): below the `time` 10 ms
  resolution — the in-process load + decode is 0.6 ms; the rest is OS process setup.
- Python fresh process `uv run python -c "import ultravin; ultravin.decode(VIN)"`,
  median **~20 ms** wall-clock — essentially the interpreter + uv startup
  (`import ultravin` alone is also ~20 ms; the zero-copy engine load + decode adds
  under 1 ms on top). Python warm decode (second call, same process) ≈ **0.058 ms**,
  matching the Rust criterion warm number.

### Artifact size
`crates/ultravin/data/vpic.rkyv`.

| measure | bytes | MB |
|---|---|---|
| on-disk (uncompressed) | 83,372,856 | 79.5 |
| gzip -9 (wheel-download proxy) | 20,367,633 | 19.42 |
| zstd -19 | 14,954,343 | 14.26 |

### Postgres oracle baseline
`vpic.spvindecode('1HGCM82633A004352')` via psycopg over localhost TCP
(`host=localhost port=55432 db=vpic`), 25 calls after a warm-up, fetching all
rows: **median 61.5 ms** (min 55.4, max 74.0). This is full SQL round-trip incl.
client/server marshalling — the closest apples-to-apples "decode service" number.

### corgi (`@cardog/corgi`)
`npx -y @cardog/corgi decode <VIN>` runs but emits no decode output and `--help`
is empty; the package is a library that decodes against a separately-downloaded
SQLite/binary index, so a clean CLI timing wasn't obtainable here. **Published
numbers cited**: ~30 ms (v2, SQLite) / ~12 ms (v3, binary index), ~21 MB gzip
artifact (ISC, TypeScript).

### MS SQL
Now measured — see [Earlier throughput (random
corpus)](#earlier-throughput-random-corpus-september-9-2026).
The unmodified `dbo.spVinDecode` from `vPICList_lite_2026_06.bak` restored into
SQL Server 2022 decodes **~22.5 VIN/s** (amd64 emulation on Apple Silicon).

## Reproduce

```sh
cargo bench -p ultravin --bench decode
cargo build -p ultravin --example cold --release
for i in $(seq 1 9); do target/release/examples/cold 1HGCM82633A004352; done | sort -n
ls -l crates/ultravin/data/vpic.rkyv
gzip -9 -c crates/ultravin/data/vpic.rkyv | wc -c
zstd -19 -c crates/ultravin/data/vpic.rkyv | wc -c
```

## Parity fence (must stay green after every change)
- `make check` — full suite green, including the frozen parity corpus (no oracle).
- `uv run -- python -m scripts.parity.sweep --sample 2 --limit 500` — 500/500
  exact, 0 diverged (live oracle).
