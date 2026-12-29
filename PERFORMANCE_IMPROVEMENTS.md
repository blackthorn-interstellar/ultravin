# Performance improvements

This is the engineering history of ultravin's performance work through September
11, 2026: what was expensive, what changed, what we measured, and what must remain
true when changing it again. It covers the decoder, Python output, Arrow/parquet,
corpus generation, build resources, and the SQL oracle used for differential
testing. Each dated optimization round has its own section.

Measurements below are historical observations, not new benchmarks of the current
checkout. Different dates used different toolchains, artifacts, worker counts,
output shapes, and timing methods. Compare each before/after pair on its own;
do not multiply successive speedups or divide unrelated historical rates to
claim a cumulative improvement. A change without an isolated measurement is
identified as such.

- [June: loading, matching, allocation, and Python output](#june-loading-matching-allocation-and-python-output)
- [July and August: reuse, locality, and columnar output](#july-and-august-reuse-locality-and-columnar-output)
- [September batch 1: index candidates and defer copies](#september-batch-1-index-candidates-and-defer-copies)
- [September batch 2: remove remaining work and output allocations](#september-batch-2-remove-remaining-work-and-output-allocations)
- [September 9 follow-up: index joins and narrow matching](#september-9-follow-up-index-joins-and-narrow-matching)
- [September 10: direct full JSON output](#september-10-direct-full-json-output)
- [September 11: check digits and result projection](#september-11-check-digits-and-result-projection)
- [September 22-23: deferred defaults and retuned slot plans](#september-22-23-deferred-defaults-and-retuned-slot-plans)
- [September 25: sorted-input instruction cuts](#september-25-sorted-input-instruction-cuts)
- [November 11: key positions checked in place](#november-11-key-positions-checked-in-place)
- [November 13: native stream wakes only the worker that can go on](#november-13-native-stream-wakes-only-the-worker-that-can-go-on)
- [November 13: cache hits share the element list](#november-13-cache-hits-share-the-element-list)
- [November 13: batch calls run on the native stream](#november-13-batch-calls-run-on-the-native-stream)
- [November 13: flat results are flattened full results](#november-13-flat-results-are-flattened-full-results)
- [November 14: compact output writes each vehicle once](#november-14-compact-output-writes-each-vehicle-once)
- [November 14: batch JSON and dicts reuse each vehicle's output](#november-14-batch-json-and-dicts-reuse-each-vehicles-output)
- [November 14: wide columns decode each vehicle once and encode in parallel](#november-14-wide-columns-decode-each-vehicle-once-and-encode-in-parallel)
- [November 15: the JSONL writer writes each vehicle once per batch](#november-15-the-jsonl-writer-writes-each-vehicle-once-per-batch)
- [November 28: by-output sweep across Arrow, Parquet, JSON, CLI, and Python](#november-28-by-output-sweep-across-arrow-parquet-json-cli-and-python)
- [November 29: eliminate pattern-lookup contention, lazy Arrow builders, parallel concat, and async Parquet writes](#november-29-eliminate-pattern-lookup-contention-lazy-arrow-builders-parallel-concat-and-async-parquet-writes)
- [December 27–28: SIMD kernels, regex-free error charsets, Arrow/JSON/cache-key/matcher/projection optimizations](#december-2728-simd-kernels-regex-free-error-charsets-arrowjsoncache-keymatcherprojection-optimizations)
- [Experiments we rejected or replaced](#experiments-we-rejected-or-replaced)
- [SQL oracle and development resources](#sql-oracle-and-development-resources)
- [Correctness and measurement rules](#correctness-and-measurement-rules)
- [Evidence and reproduction](#evidence-and-reproduction)

## June: loading, matching, allocation, and Python output

### Read the archive directly and amortize compilation

Commit `7fe2379` (June 27) replaced deserialize-to-owned loading with direct
access to the archived rkyv data. Strings and tables can be read from the archive
without first constructing an owned copy of the database. The same round cached
compiled bracket-pattern regexes per thread, stored generated regex text only
for bracket patterns, and added Rayon batch decoding with the Python GIL released.

The commit records load plus first decode falling from **29.3 to 1.26 ms**, warm
decode from **4.20 ms to 203 µs**, and gzip artifact size from **20.0 to 19.25 MB**.
Its batch example improved from **325 to 4,342 VIN/s/core**. These are the original
June workloads, not the later 60-second corpus benchmark. Validation included
226 checks and a 500-VIN live parity sweep.

Current implementation: [db.rs](crates/ultravin/src/db.rs),
[matcher.rs](crates/ultravin/src/matcher.rs), and
[batch decoding](crates/ultravin/src/lib.rs). The matcher representation evolved
further below; regex remains the fallback for unsupported specialized shapes.

### Memoize correction data, specialize matching, and borrow strings

Commit `aad9a34` (June 29) contains **two rounds** in its message and diff:

- **Cache the suggested-VIN character sets by WMI and model year.** Rebuilding
  them walked WMI → schema → pattern and compiled regexes on every decode/pass,
  consuming about 60% of the profiled hot path. Per-thread `Rc` values make hits
  cheap. Unknown WMIs with no charset are not cached, so arbitrary garbage WMI
  strings do not each create a cache entry. The original commit records
  **3.5k → 8.9k VIN/s** single-stream and **19.5k → 40.9k** batch; later historical
  reruns in [BENCHMARKS.md](docs/BENCHMARKS.md#earlier-throughput-optimization-rounds)
  recorded different absolute rates. These are separate observations.
- **Use a fixed-length matcher for recognized bracket keys.** Those generated
  patterns consume one character per token, so a small prefix matcher replaces
  the general regex engine. Unrecognized shapes still use regex. This also
  removes large per-thread DFA caches from the common path. The commit records
  equivalence over 43,852 real patterns and 307 million checks.
- **Validate archive strings at the loading boundary, then borrow them.** Arena
  access avoids repeated UTF-8 validation; untrusted archives still require
  validation. `Cow` values keep static source labels and literals borrowed until
  ownership is needed. Pre-sized vectors and unstable sorting where the key is
  already total reduce allocation and sorting work.
- **Index element metadata and use inexpensive integer hashing.** A dense
  element-ID table replaces repeated metadata searches; FxHash replaces SipHash
  in internal integer maps/sets. Python result dictionary keys are interned.
- **Reuse the extracted WMI and borrow cache lookup keys.** This avoids repeated
  extraction and string allocation within one decode.

The second round's paired 60-second measurements were **9,717 → 14,291 VIN/s**
single-core and **43,608 → 54,801 VIN/s** with ten batch workers. The full output
digest for the 5,000-VIN corpus and the frozen parity corpus were unchanged.

### Reduce heap traffic and contention

Commit `06d5868` (June 29) borrowed immutable metadata in `DecodedElement`, moved
item values instead of cloning them, and built scrubbed text, error CSVs, and
messages directly into buffers instead of allocating pieces and joining them.
Lookup searches were narrowed to a lazily indexed table band; repeated lowercasing,
schema-year scans, and scoring were removed.

The Python wheel and throughput example also adopted **mimalloc** on mainstream
64-bit targets. Its sharded allocation reduces contention between Rayon workers.
This is an allocator choice in those binaries; a Rust library consumer controls
its own global allocator. Other targets retain the system allocator. Commit
`1ab7eeb` subsequently pinned mimalloc v2 with TLS suitable for dynamically loaded
wheels; allocator startup behavior is part of compatibility, not just throughput.

Commit `0e011de` cached the five immutable Python metadata strings per element
and pre-sized element lists. The commit records about **23% higher Python batch
throughput** and **4% higher single-call throughput**. It also changed release LTO
from thin to fat to inline small accessors across crate boundaries.

The combined allocator/marshalling round in the historical benchmark report
recorded **14,291 → 19,331 VIN/s** single-core and **54,801 → 111,496 VIN/s** with
ten workers, plus warm single-decode latency **202.8 → 44.8 µs**. Those combined
figures do not isolate the allocator, metadata cache, or LTO individually.

### Serialize JSON in Rust

Commit `9d93ca1` (June 29) added `decode_json` and `decode_batch_json`. Building
hundreds of Python dictionary entries per VIN serialized much of the end-to-end
work under the GIL even after Rust decoding became parallel. Rust serialization
hands Python one string and avoids constructing the intermediate Python object
tree. The CLI also stopped serializing that tree again with `json.dumps`.

The commit records approximately **83k VIN/s** for batch JSON versus **29k** for
batch dictionaries on that workload. Parsed JSON matched the dictionary API over
the benchmark corpus. This is a choice of representation for consumers that want
JSON; parsing it back into Python objects incurs another cost.

## July and August: reuse, locality, and columnar output

### Memoize pattern-key expansion

Commit `a791a67` (July 25) cached `valid_chars_in_key`. The unused-position error
scan had expanded each matched key on every pass, compiling a fresh regex for
bracket keys. The expansion depends only on immutable key text. A **16,384-entry
per-thread cap** limits memory growth when many schemas are visited.

Historical throughput moved **19,331 → 25,175 VIN/s** single-core and
**111,496 → 121,359 VIN/s** with ten workers; full JSON checksums matched over
7,900 decodes. Later fixed-position scans avoid needing the full expansion for
some questions, but correction charset construction still uses the helper.

### Make compact Python output available

Commit `3e86461` (July 25) introduced the flat attributes shape. About 41 elements
with 15 fields each meant roughly 615 GIL-serial dictionary stores per VIN. An
attributes dictionary needs about 41 stores. Four-worker measurements recorded
**30.9 → 15.7 µs/VIN** for dictionary batches and **41.2 → 20.9 µs/VIN** for a
decode-to-Pydantic pipeline.

This **changes the requested representation**: attributes omit per-element
provenance, while full results retain it. Repeated note elements remain lists,
including single-entry lists. Static `ELEMENTS` and `MULTI_VALUED` metadata were
made lazy so importing the package does not load the artifact unnecessarily.

Commit `1f2999e` (August 24) made attributes the default and replaced the old
`flat=True` option with `full=True` for provenance. That was an explicit API
redesign. The September optimizations preserve each existing output shape.

### Avoid quadratic correction and repeated generation setup

- **Invalid-character stamping:** `7c4a36d` (August 10) replaced rebuilding the
  entire corrected VIN for each invalid character with an in-place stamp or
  append. The scan's monotonically increasing positions preserve the original
  result while removing quadratic work on long malformed input. The same commit
  capped untrusted artifact element IDs before allocating the dense index.
  These have regression coverage; no ordinary-corpus throughput gain was isolated.
- **Corpus generation:** `1ac7513` (August 23) removed a per-iteration vector and
  two per-VIN allocations, consolidated WMI lookup structures into one index per
  entry point, and stopped rebuilding one inside the vehicle-spec schema loop.
  It also reads the default clock once. Seeded, pairwise, sweep, and cover outputs
  were checked by hash. No isolated throughput figure was recorded.

### Reuse scans and improve memory locality

Commit `220be20` (August 23) made three immutable facts reusable:

- `Db::pattern_element_ok` precomputes whether each element can contribute a
  pattern, replacing metadata lookup and flag checks inside the pattern loop.
- `PatternScan` computes a schema's key hits once per VIN and replays them for
  candidate model years; matching the key itself is year-independent.
- `ValidChars` caches its rendered text so repeated invalid inputs do not sort
  and format the same correction set again.

Interleaved historical trials measured **40.3 → 39.7 µs/VIN** single-core and
about **1% higher four-worker throughput**. Those used min-of-N timing, not the
September median methodology.

Commit `2f4e59b` (August 24) sorts batch input indices by the first eight VIN
bytes before decoding, then restores input order. Nearby WMIs and descriptor
prefixes share archive pages and pattern keys. Caller years stay attached to
their original input indices. It recorded gains of about **11%, 7%, and 3.4%**
with one, two, and four workers. The columnar path was deliberately excluded
because permuting its flat buffer would require extra storage.

Commit `d84ccc9` replaced the bracket matcher's nested token/range vectors with
one contiguous array of **256-bit allowed-byte sets**, one per position. A
shift-and-mask membership test avoids pointer chasing. Parsing and regex fallback
semantics remain intact. Its trials recorded **37.7 → 36.0 µs/VIN** single-core
and about **80.7k → 86.5k VIN/s** with four workers. The complete corpus JSON
digest matched, with additional comparisons against regex.

### Keep columnar work in Rust

Commit `4bb75a3` (August 21) introduced a bounded parquet pipeline: read a row
group, decode projected element IDs in Rust with the GIL released, and write
Arrow/parquet without per-VIN Python dictionaries. Commit `c767059` projected
parquet input down to the required VIN/year columns, avoiding decoding unrelated
file columns.

Commit `1f2999e` generalized this into `decode_stream`: Arrow C-stream input and
output, parquet sources/sinks, typed selected columns, and stable element-ID
metadata. Arrow interchange avoids conversion through Python row objects; it
does not mean decoding or every buffer operation is zero-copy. Memory is bounded
by batch size and selected columns. The September direct-builder change below
removed further intermediate allocations. No isolated before/after speedup is
recorded here for introducing these APIs.

## September batch 1: index candidates and defer copies

Implementation: **`58be09d`**, September 7. Benchmark refreshes: `f2913e8` and
`50261f1`, September 8. The target was **2× throughput with identical answers**;
the measured improvement fell short of that target.

### What changed and why it works

1. **Match a distinct key once per schema.** Many pattern rows share a key.
   The index groups those rows, tests each key once, then expands a hit back to
   every original row. Restoring global pattern order preserves duplicate and
   tie behavior; grouping must not silently deduplicate result rows.
2. **Choose candidates by one required literal character.** A key containing a
   required literal can be placed in a position/character bucket. A VIN only
   tests the matching bucket plus keys that have no usable literal. The existing
   matcher, including regex fallback, remains the final authority.
3. **Retain global pattern row indices.** Later passes address matches directly
   instead of searching the 1.67-million-row pattern table again. Formula rows
   have a separate index because their eligibility differs, including rows with
   orphan schema IDs.
4. **Index vehicle-spec schemas by make and model.** The join starts from the
   relevant candidates instead of scanning every spec schema. Archive order,
   year, vehicle type, QC, and key-pattern checks still apply.
5. **Delay string copies until the winning pass is projected.** Pattern keys
   and attribute IDs stay borrowed. Losing years and discarded duplicate rows
   never need owned copies.
6. **Use fixed flags for fixed questions.** Error code 14 asks six character
   membership questions; it does not need a set containing every possible
   character. Fixed flags answer exactly those questions.

The new indexes belong to each `Db`, initialize lazily with `OnceLock`, and are
shared by workers. They are derived from that database, preventing archive string
IDs from one artifact from being interpreted against another. Neither the
artifact format nor public result types changed.

Source: [matcher.rs](crates/ultravin/src/matcher.rs),
[db.rs](crates/ultravin/src/db.rs), [decode.rs](crates/ultravin/src/decode.rs),
[errors.rs](crates/ultravin/src/errors.rs), and
[result selection/projection](crates/ultravin/src/lib.rs).

### Results and costs

The September 8 rerun compared `3eafb62` with `f2913e8`: three alternating
60-second windows per build/mode, a warmed 5,000-VIN corpus, the same release
settings, artifact, lockfile, allocator, and Apple M1 Max host. Values are median
VIN/s with all-sample ranges in parentheses.

| Path | Before | After | Speedup |
|---|---:|---:|---:|
| Single core | 29,293 (28,021–30,480) | 45,376 (44,857–46,849) | 1.55× |
| Four-worker batch | 91,206 (90,039–94,582) | 130,381 (125,445–131,708) | 1.43× |

The initial September 7 run used 20-second windows and profiling line tables:
**24,627 → 38,587 VIN/s** single-core and **77,849 → 109,190 VIN/s** batch. It was
more contended; neither these rates nor the later rerun establish the precise
cause of the absolute-rate difference. Both complete sample sets are committed.

The initial run also measured an index cost: median fresh-process load plus
first Honda decode rose **0.675 → 1.597 ms**. Peak RSS rose **95.4 → 129.9 MiB**
single-core and **230.2 → 252.6 MiB** with four workers. Index memory depends on
visited schemas. These resource measurements were not repeated in the September
8 throughput rerun.

All **1,862,306 complete serialized-result fingerprints** matched at a fixed
clock. Tests also compared indexed matching with a row scan, archive spec joins,
duplicate/excluded elements, wildcards/fallbacks, separate databases, concurrent
initialization, and the original error-position algorithm.

## September batch 2: remove remaining work and output allocations

Seventeen performance commits on September 9 followed baseline **`50261f1`
(v2.1.2)**. The overnight target was **3× on both existing Rust throughput paths**,
with unchanged answers, or the morning cutoff. The cutoff was reached; the main
throughput target was not. Faster singleton calls and Arrow streams are separate
workloads and do not satisfy that target.

### Scoring, temporary storage, and conservative pass skipping

- **`682b299`: remove redundant allocation and scoring.** Copy bounded warning
  text at UTF-8 boundaries, skip scoring when there is only one candidate,
  score each competing candidate once, and append formula/default rows directly
  instead of staging another collection.
- **`846737e`: keep common element membership and winner indices inline.**
  Small element IDs use stack storage; larger or negative IDs retain a hash
  fallback. Empty conversion/spec work avoids allocating bookkeeping. The fast
  representation must not silently narrow the explicit-database API's IDs.
- **`a3cd036`: skip only passes that cannot win.** The best completed pass's
  error score provides a floor. Missing-WMI/no-pattern passes have a conservative
  ceiling from errors 7 and 8. Skip only when that ceiling is **strictly below**
  the floor, checking both before core work and after it when necessary. Equal
  error scores still need element weights, pattern counts, model year, and pass
  order to break ties. QC filtering stays after scoring. Correction strings also
  move into the winning result where possible.

### Database lookups without paying for the entire database on first use

- **`5b9afc5`: index WMI row ranges with packed integer keys.** Store the range
  of original rows, including duplicates, instead of repeatedly comparing WMI
  strings. Packing includes length so short strings and embedded NULs cannot
  alias. Publication-date eligibility remains a per-call check.
- **`ffb9914`: initialize WMI indexes by two-character manufacturer prefix.**
  A first decode should not build every manufacturer's index. There are bounded
  alphanumeric prefix slots; only the used prefix initializes. Unusual/long
  strings retain the original search.
- **`5df4f30`: index lookup values and borrow already-uppercase text.** Repeated
  `(table, numeric ID)` name resolution is indexed. ASCII names with no lowercase
  bytes are borrowed; other names use the full Unicode uppercase operation,
  including expansions.
- **`e885313`: replace the initial global lookup map with lazy per-table indexes.**
  Dense ID ranges use array access; sparse tables use bounded binary search.
  Dense allocation is capped and proportional to table rows. First-duplicate
  selection, negative IDs, empty-string values, missing IDs, and custom table
  tags retain their prior behavior. This refinement removes the startup cost
  of indexing every lookup table for one VIN.

### Corrections and scans that do only the required work

- **`e66103d`: delay the mutable corrected-VIN buffer.** Clean VINs do not build
  the character vector used for invalid-character stamping. The first invalid
  character initializes it; subsequent stamps mutate it in place.
- **`00461df`: compact correction character sets.** ASCII membership is a
  `u128` bitset, with a general character-set fallback for non-ASCII data. Cached
  rendering preserves the reference's character order, including underscore
  before digits; bit order is not used as public output order.
- **`ddc6ee3`: index the queried correction positions directly.** The helper
  reads VIN positions 4–14, so an eleven-slot array replaces position-map lookup.
  Missing years/unknown schemas avoid allocating a shared empty map. Schema
  existence checks stop after the first hit. Isolated paired 20-second trials
  recorded about **1.6% single-core** and **0.8% four-worker** improvement.
- **`981186c`: prepare formula keys lazily and stop completed position scans.**
  Substitute formula keys only after finding an eligible formula row. Stream
  matched keys into the unused-position check and stop once every relevant
  position is covered. The commit records approximately **1.5% throughput** from
  lazy formula preparation in both Rust paths, and **0.9% single-core** from the
  shorter position scan, measured as separate incremental experiments.

### Construct the output the caller requested

- **`4aa9328`: select the winning year before output-specific projection.**
  `RawResult` separates decode/scoring from full, flat, and selected-column
  projection. Flat and column consumers avoid building provenance objects they
  would discard. Column projection resolves only requested values after the
  winner is selected; it does not drop scoring inputs early.
- **`d45a4de`: group adjacent flat values when public variable names are unique.**
  Stable element ordering makes adjacent grouping sufficient for the usual
  archive. Databases with duplicate variable names retain name-based grouping.
  First values and repeated-note ordering remain intact. Incremental wheel
  medians were **59,181 → 63,840 VIN/s** single-flat and **127,271 → 131,206**
  batch-flat.
- **`5013273`: write borrowed values directly into Arrow builders.** Decode into
  bounded 256-row typed chunks, then assemble one output column at a time.
  Avoid a whole-batch row-major enum matrix and intermediate owned strings.
  The column path preserves first-occurrence behavior even when that first value
  is null, plus row order, types, metadata, and batch boundaries. Full results
  sort small element keys before constructing the larger projected records.

### Reduce Python work under the GIL

- **`a28ebb3`: reuse the finite set of Python variable-name strings** across flat
  dictionaries rather than allocating the same keys for every VIN.
- **`0bdb8ea`: copy private full-result dictionary templates.** Each element has
  a fixed 15-key layout and immutable metadata. Copy it, then fill changing fields.
  Returned dictionaries are independent, and insertion order is preserved.
  Release cache borrows before Python allocations can invoke reentrant callbacks.
  Incremental wheel medians were **33,150 → 38,208 VIN/s** single-full and
  **34,646 → 40,979 VIN/s** batch-full. These thread-local Python-object caches
  carry the binding's existing subinterpreter limitations; they are not evidence
  of support for independent interpreter GILs.
- **`0711a23`: bypass Rayon dispatch for one-VIN Python batches** using the
  existing single decoder. Year validation, GIL release, and list/JSON-array
  return shapes remain the same. Private templates also reuse fixed source
  labels. Against the immediate preceding candidate, flat dictionary calls fell
  **50.31 → 16.05 µs**, and JSON calls **46.72 → 15.52 µs**. The whole-batch
  before/after measurements below have a different baseline.

Source: [core and projection](crates/ultravin/src/lib.rs),
[inline sets/indexes](crates/ultravin/src/hash.rs),
[database indexes](crates/ultravin/src/db.rs),
[correction handling](crates/ultravin/src/errors.rs),
[column decoding](crates/ultravin/src/ids.rs),
[Arrow builders](crates/ultravin/src/arrow_io.rs), and
[Python bindings](crates/ultravin-py/src/lib.rs).

### Rust results: two separately paired measurement sessions

Both sessions used three alternating 60-second windows per build/mode on the
same 5,000-VIN corpus and Apple M1 Max. Values are median VIN/s and ranges.

| Session / path | Baseline | Candidate | Speedup |
|---|---:|---:|---:|
| Overnight / single | 46,626 (46,414–46,666) | 73,209 (72,842–73,646) | 1.570× |
| Overnight / four workers | 130,604 (130,213–130,914) | 177,788 (177,138–178,401) | 1.361× |
| Later rerun / single | 45,990 (45,120–46,192) | 76,581 (75,860–77,093) | 1.67× |
| Later rerun / four workers | 128,998 (128,573–130,517) | 181,135 (180,951–182,849) | 1.40× |

The overnight report identifies candidate `e4e35c27c1fad7ea5335038c40ba660ccbc0276a`
before the changes were rebased into the commit IDs listed above, using Rust
1.90.0. The later committed rerun identifies `ddc6ee3` plus the FxHasher
`as_chunks` adjustment subsequently committed as `2b56fbf`, using Rust 1.98.1.
Both used baseline `50261f1` and matched the toolchain, artifact, harness,
allocator, and release profile within their own pair. The later rates are not a
controlled measurement of the compiler change alone.

In the later run, median process CPU cost fell **21.91 → 13.16 µs/VIN** single
and **24.68 → 16.09 µs/VIN** batch. Process CPU includes startup, warmup, and
teardown; it is not single-call latency. The overnight run's median peak RSS
fell **130.0 → 128.0 MiB** single and **252.3 → 241.2 MiB** with four workers.

### Overnight Python and Arrow results

Separate release wheels, CPython 3.13.5, PyArrow 25.0.0, and three alternating
20-second trials per build/mode. Ordinary batches contain 5,000 VINs. Arrow
streams contain 65,536 rows with either six fields or all 140 public fields.
Values are median VIN/s with ranges; RSS is median process peak in MiB.

| Path | Before | After | Speedup | RSS before → after |
|---|---:|---:|---:|---:|
| Single flat dict | 34,747 (33,988–34,867) | 64,408 (64,268–64,891) | 1.854× | 153.7 → 151.7 |
| Single full dict | 25,780 (25,250–25,972) | 39,908 (39,137–39,982) | 1.548× | 153.6 → 151.9 |
| Single flat JSON | 36,606 (35,996–36,816) | 65,979 (65,110–67,411) | 1.802× | 154.1 → 151.7 |
| Single full JSON | 27,809 (27,594–27,811) | 35,760 (35,679–35,945) | 1.286× | 154.5 → 152.9 |
| Batch flat dict | 75,286 (74,229–76,426) | 130,207 (130,102–130,594) | 1.729× | 245.8 → 214.5 |
| Batch full dict | 32,315 (30,437–32,520) | 42,980 (42,838–43,286) | 1.330× | 421.5 → 402.4 |
| Batch flat JSON | 131,845 (130,984–132,214) | 224,711 (224,431–225,697) | 1.704× | 234.0 → 221.8 |
| Batch full JSON | 77,248 (76,962–77,715) | 92,034 (91,683–92,137) | 1.191× | 535.8 → 535.5 |
| Arrow, six fields | 175,406 (174,594–175,840) | 382,182 (380,151–382,611) | 2.179× | 241.7 → 208.9 |
| Arrow, 140 fields | 121,698 (117,240–122,033) | 272,407 (267,861–274,281) | 2.238× | 696.3 → 566.1 |

Small Python batches used three alternating three-second trials, cycling through
the corpus. These measure **µs per call**, not VIN/s:

| Shape / VINs per call | Before median (range) | After median (range) | Speedup |
|---|---:|---:|---:|
| Flat dict / 1 | 67.01 (64.50–67.36) | 15.85 (15.81–15.90) | 4.227× |
| Flat dict / 2 | 105.94 (104.39–109.34) | 77.78 (76.96–78.23) | 1.362× |
| Flat dict / 4 | 142.28 (141.39–143.73) | 105.32 (104.62–106.06) | 1.351× |
| Flat dict / 16 | 293.62 (291.90–303.21) | 208.85 (207.12–210.48) | 1.406× |
| Flat JSON / 1 | 61.49 (61.41–61.97) | 15.33 (15.29–15.39) | 4.012× |
| Flat JSON / 2 | 96.18 (95.42–96.49) | 63.32 (61.66–63.46) | 1.519× |
| Flat JSON / 4 | 115.75 (114.70–120.32) | 83.44 (82.90–84.16) | 1.387× |
| Flat JSON / 16 | 230.84 (230.80–234.08) | 153.27 (152.74–158.25) | 1.506× |

### Worker count, broader input, and startup costs

Worker-count trials used three alternating 55-second windows and the same
5,000-VIN Rust batch corpus. The broader test used three alternating 60-second
windows on 100,000 distinct, 17-byte ASCII VINs without CR/LF, sampled
deterministically from compatibility cases without caller-supplied years. It is
a stress corpus, not a model of production traffic.

| Workload | Before VIN/s (range) | After VIN/s (range) | Speedup | Peak RSS MiB before → after |
|---|---:|---:|---:|---:|
| Batch, 1 worker | 43,170 (43,118–43,657) | 63,877 (63,557–64,366) | 1.480× | 199.5 → 194.4 |
| Batch, 8 workers | 192,578 (192,319–198,243) | 251,293 (242,664–260,078) | 1.305× | 316.0 → 296.5 |
| Batch, 10 workers | 199,506 (194,923–202,194) | 255,235 (254,886–256,450) | 1.279× | 349.9 → 316.6 |
| Broader corpus, single | 46,979 (46,873–47,204) | 71,934 (71,328–72,282) | 1.531× | 197.0 → 191.2 |
| Broader corpus, 4 workers | 141,487 (140,125–142,298) | 185,706 (184,932–186,102) | 1.313× | 1714.2 → 1673.9 |

First-decode tests used eleven alternating fresh processes per VIN. Filesystem
caches were not flushed. Both Rust startup binaries used the system allocator;
throughput binaries used mimalloc. Rust load/first-result medians and ranges:

| VIN | Before ms (range) | After ms (range) |
|---|---:|---:|
| Ford `1FTFW1ET5DFC10312` | 3.210 (3.086–25.769) | 3.152 (3.087–5.290) |
| Honda `1HGCM82633A004352` | 1.545 (1.401–42.154) | 1.552 (1.447–5.225) |
| Unknown WMI `ZZZCM82633A004352` | 0.150 (0.127–3.229) | 0.069 (0.059–0.189) |

Python's first Honda call **after import** became about 0.1 ms slower: flat
**1.425 (1.396–1.775) → 1.541 (1.498–1.891) ms** and full
**1.437 (1.397–1.480) → 1.542 (1.481–1.728) ms**. Separate measurements including
package import but excluding interpreter startup were **4.200 → 4.135 ms** flat
and **4.176 → 4.269 ms** full. These are different timing boundaries; neither
establishes cold-storage latency. The steady-state improvements have a small
first-call cost on this case.

## September 9 follow-up: index joins and narrow matching

Commit **`54cbf7f`** compares against the starting September 9 revision
**`d536710`**. The additional **2× throughput target was not reached**.

- Compact, bounded indexes replace repeated schema-position, WMI/schema and
  model/make searches. Sparse IDs retain the original searches; duplicate rows
  retain their original selection and order. Normalized engine names are
  indexed once per database, keeping the first match.
- Pattern buckets use the first and last required literal bytes to narrow
  candidates before the existing matcher checks them.
- Plain ASCII correction keys use direct character membership checks; bracket
  and Unicode keys keep their expansion. Public output sort keys are precomputed.

Three alternating 60-second windows per build/mode used the unchanged 5,000-VIN
corpus, Apple M1 Max, Rust 1.98.1, artifact, allocator, lockfile and release
settings. Values are median VIN/s with all-sample ranges.

| Path | Before | After | Speedup |
|---|---:|---:|---:|
| Single core | 71,556 (70,903–74,751) | 84,822 (84,806–87,979) | 1.19× |
| Four-worker batch | 178,083 (174,951–179,079) | 195,203 (194,519–195,458) | 1.10× |

A separate 100,000-VIN stress sample measured **1.16× single-core and 1.08×
batch** gains in two alternating 20-second windows per build/mode. It is not a
fleet distribution. All **1,862,306 complete serialized-result fingerprints**
matched the starting revision. `make check checku` passed with 160 Rust tests and
825 Python tests.

The indexes add about **0.3 ms** to the first decode on the two registered WMIs
measured: Honda **1.459 → 1.755 ms**, Ford **3.082 → 3.367 ms**. These are medians
of seven alternating fresh processes per VIN/build using the system allocator;
filesystem caches were not flushed. A 64-pattern bitmap matcher and copied
output-metadata templates were rejected because they did not establish a useful
batch improvement. Hash indexes that added about 1.3 ms to startup were replaced
with the compact arrays.

The [follow-up report](docs/THROUGHPUT_2026_09_09_FOLLOWUP.md) records the full
methodology, reproduction commands and limits. These gains are relative to this
round's baseline; they must not be multiplied by earlier incremental results.

## September 10: direct full JSON output

Commit **`4117c1a`**, against **`8bce73a`**, improves the existing full JSON APIs
by **1.98× single-core** and **1.67× with four workers**.
These are medians of three alternating 60-second windows on the same 5,000 VINs,
with matched artifact, compiler, allocator, lockfile and release settings.
The roughly 2× gain describes full JSON decoding, including encoding, rather
than every output representation.

The JSON writer copies fixed, pre-escaped element metadata into a correctly sized
buffer and writes variable values directly from the winning decode items.
Matching, year selection, errors, corrections, output order and all provenance
remain identical. WMI string preparation and fixed source-label checks also
reduce work in the common decode path. No new public API or decoded-VIN cache
was added.

All 1,862,306 complete-result fingerprints match the baseline, and all 1,862,306
JSON outputs match serde byte-for-byte. `make check checku` passed with 168 Rust
and 825 Python tests. The [full report](docs/THROUGHPUT_2026_09_10_JSON.md) records
ordinary-struct controls, the broader stress sample, peak RSS, startup, rejected
experiments, exact samples and reproduction commands.

## September 11: check digits and result projection

Against `38fb2ff`, precomputed check-digit contributions, vectorized text cleanup
and direct movement of output fields improved full Rust-result throughput by
**6.3% single-core** and **5.3% with four workers**. The **2× target was not met**.
Three alternating 60-second windows per build and mode measured medians of
**80,768 → 85,847 VIN/s** and **178,326 → 187,707 VIN/s**, respectively.

The 100,000-distinct-VIN stress corpus improved **4.5% single-core** and **1.7%
batch**. All **1,862,306 complete-result fingerprints** matched the baseline;
`make check checku` passed with 170 Rust tests and 825 Python tests. Public APIs
and output ownership remain unchanged. The
[September 11 report](docs/THROUGHPUT_2026_09_11.md) records the measurements,
startup/memory checks, rejected experiments and reproduction commands, with
[raw evidence](scripts/bench/throughput_2026_09_11.json).

## September 22-23: deferred defaults and retuned slot plans

Commits `6712776` through `5750746`, against `35ff816`. The target was 2× on
the headline benchmark; it was not reached. The [September 23
headline](docs/BENCHMARKS.md#headline-throughput-september-23-2026) measures
1.57× on one worker, 1.79× on four, and 1.61× on twelve.

- **Defaults leave the passes.** 44 of 58 output elements per headline VIN are
  vehicle-type defaults. When no default row targets an element that errors,
  scoring, or corrections read (checked once per database), passes carry only
  the vehicle type: scoring adds the applicable rows' element weights, and the
  winner copies finished default records bitwise (embedded database, full
  results) or inserts the items exactly where the core pass would have (every
  other output shape). A unit test compares both paths over the built-in cover.
- **Shared texts.** AdditionalDecodingInfo without invalid characters is a
  function of five flags and the unused-position set, so it is built once per
  combination; make id text and uppercase names come from a per-database table.
- **Waste removed.** ASCII truncation by byte instead of `char_indices().nth`;
  word-at-a-time tab/CR/LF scrub; projection by a precomputed per-element output
  rank bitmap instead of a sort; records written into reserved capacity; one
  scan for error item facts; a hash prefilter for check-digit exception VINs.
- **Compact lookups.** Pattern literal buckets in one open-addressed table;
  correction charsets frozen into inline ASCII masks plus one rendered string
  (peak RSS 398 → 378 MiB on 2M VINs).
- **Slot plans re-measured.** On the faster decoder, plans with ~64-96
  in-flight rows per worker lead; the table now picks 32×3 at four workers
  (+10%), 16×4 at eight (+20%), and 24×4 at twelve (+2%, within noise).
  [Raw runs](scripts/bench/native_plan_grid_2026_09_23.json).

Steady-state instructions per VIN on the native path fell from 62.6k to about
33k. About a third of the remaining single-core time is cache misses in
database lookups: the same build runs ~1.5× faster when each VIN repeats four
times in a row. Rejected as within noise: flattening per-schema key groups into
one allocation, probing all literal buckets before matching, a per-database
conversion-source prefilter, presizing error-byte buffers, a larger key
expansion memo, and unchecked projection-order writes. Correctness: all
1,862,306 full-result fingerprints and 298,507 headline-corpus fingerprints
matched the baseline after every change; `make check` passed on each commit.

## September 25: sorted-input instruction cuts

Commits `03b82d3` through `56cf2e9`, against `c7cea32`. Sorted input decodes
at about 3.5 instructions per cycle, so instruction cuts show up there almost
one for one; shuffled input also waits on memory, which these changes do not
address.

- **Output projection.** Each vehicle type's default records are stored in
  output-rank order with their mask bits, and items are ordered by rank (a
  bitmap, or a small sort when notes repeat). A full result is a plain merge of
  the two, including results with repeated elements, which previously sorted
  items and default records together.
- **Table lookups instead of searches.** Default masks are one OR per item over
  a per-type element-to-row-bits table; element lookup tags come from an array
  instead of comparing table names; each WMI row's make lists are computed
  once; items no conversion reads skip the conversion scan.
- **Scrub once.** Dense lookup indexes mark names holding a tab or line break,
  and value resolution scrubs every value, so full results skip a second scan.
- **Smaller costs.** Recycled native slots skip the drop checks of default
  record copies (recognized by a uniquely addressed static source text); the
  pattern-scan pool and the var-keys text avoid redundant clearing and UTF-8
  validation.

Steady-state instructions per VIN on the native path fell from 33.1k to 26.8k.
Paired runs on 2M- and 8M-VIN slices of the realistic corpus, Apple M2 Max,
one-minute load 3-5 from other work:

| workers | input | before VIN/s | after VIN/s | ratio |
|---:|---|---:|---:|---:|
| 1 | sorted | 369,519 | 466,631 | 1.26× |
| 1 | shuffled | 220,864 | 262,075 | 1.19× |
| 4 | sorted | 1,413,126 | 1,769,212 | 1.25× |
| 4 | shuffled | 840,795 | 959,682 | 1.14× |
| 12 | sorted | 12.35k cycles/VIN | 10.42k cycles/VIN | 1.19× |
| 12 | shuffled | 20.39k cycles/VIN | 18.29k cycles/VIN | 1.11× |

Twelve-worker throughput swung with host load during the run, so that row
compares cycles per VIN. All 1,862,306 compatibility fingerprints, 298,507
headline-corpus fingerprints and 200,000 realistic-corpus fingerprints matched
the baseline after every change; `make check` passed on each commit. The
full 20M-VIN [headline rerun](docs/BENCHMARKS.md#headline-throughput-september-25-2026-commit-56cf2e9)
paired this build with the previous decoder: 1.12–1.30× fewer cycles per VIN.

## November 11: key positions checked in place

- **E6 unused-position check without the key memo.** On shuffled input the
  check spent its time in a per-thread `HashMap<String, Rc<[(i32, char)]>>`
  of expanded pattern keys: a string-keyed probe about 1.2 times per VIN, and
  a regex compile on each of ~93k misses per 4M VINs, because every job starts
  on a fresh worker thread. The memo is gone. Literal keys still index their
  bytes; a key with `[...]` groups is walked in place, a group admitting the
  VIN character by list membership or, for `-` ranges, by comparing against
  the ranges over `VALIDCHARS`, which is the answer the regex gave. Any other
  class shape (`^`, a stray `-`, reversed ranges; the archive has none) still
  goes to the regex. No new tables, no load-time work, and no per-thread
  memory. A unit test checks the walk against the `fValidCharsInKey`
  expansion for all 74,849 distinct archive keys, at every E6 position and
  for 129 probe characters. All 1,862,306 compatibility fingerprints, 298,507
  headline-corpus fingerprints and 200,000 realistic-corpus fingerprints
  matched the baseline. Paired run on a 2M-VIN shuffled slice, one worker,
  four alternating runs each, Apple M2 Max, load about 2: 270.5k → 282.2k
  VIN/s (+4.3%), 12.37k → 11.85k cycles/VIN (−4.2%), 28.24k → 27.52k
  instructions/VIN (−2.5%). Every candidate run beat every baseline run.

## November 12: result reuse cache

- **Bottleneck.** Real fleets repeat: in New York's 11.9M-VIN registration
  file about 320k keys occur and 97% of VINs share theirs with an earlier
  VIN, yet every VIN paid a full decode (~21k cycles in file order).
- **Mechanism.** Each native stream owns one direct-mapped table
  ([result_cache.rs](crates/ultravin/src/result_cache.rs)) of clean full
  results, shared by all its workers and dropped when the stream ends. A hit
  copies the stored result into the recycled output slot and patches `vin`.
  Entries are immutable once published; each slot is an `arc-swap`
  `ArcSwapOption`, so a probe borrows the entry through a thread-local debt
  and a hit writes no shared cache line, while a store swaps in a fresh entry
  (the displaced one is freed when its last reader lets go). Two workers
  missing the same key both decode and both store; the last one wins and
  nobody waits. Table size comes from `ULTRAVIN_RESULT_CACHE` (total entries,
  rounded to a power of two, 0 disables), default 16,384. The slot array
  (8 bytes per slot) allocates on the first probe, entries as they are stored.
- **Key.** The sanitized VIN with position 9 masked; positions 12-17 with
  digits collapsed to `#`, except positions 12-14 of a `9` WMI and any
  position up to `Db::wmi_key_depth` (the deepest position any pattern key of
  any schema of any row of that WMI constrains, computed lazily per WMI;
  53 WMIs reach 12-14, none reach 15-17); the caller year. A table serves one
  stream, so one database and one clock. Only 17 valid characters, a valid
  check digit (computed without the car flag: a car WMI with a letter at 13
  is never clean, so never stored) and not a check-digit exception are
  probed; only results with codes exactly `[0]` are stored.
- **Admission.** Per worker, as are the WMI depth memo and the hit counters.
  A store costs about a fifth of a decode. While fewer than a quarter of the
  worker's recent stores paid off, only every 64th VIN is probed. Sharing
  needed no retuning: a worker's hits count entries any worker stored, so the
  ratio tracks the shared table, and on shuffled NY at 12 workers and 16,384
  entries the policy hits 49.5% against 50.7% with it disabled.
- **Correctness.** Debug builds re-decode every hit and assert equality, so
  the Rust suite is a differential test (unit tests stream cover VINs and
  serial siblings at 1, 2 and 16,384 entries, four workers overwrite a
  1- and 2-entry table sixteen times over, and recycled rows alternate
  uncopied hits, copies, errors and malformed input). Release whole-corpus equality
  (`examples/result_cache_check.rs`) against uncached `decode_full`: zero
  mismatches over sorted and shuffled NY and 5M realistic VINs at 1 and 12
  workers and 1, 2, 64 and 16,384 entries, plus the admission policy
  disabled at 12 workers and 2 entries (constant overwrite under readers:
  10.2M hits on sorted NY) and 65,536 entries (8.97M hits on shuffled NY).
  Fingerprints unchanged.
- **Results.** New York registrations, one run per cell. "Per worker" rows
  are the previous design (64 entries, or 65,536, per worker), rerun back to
  back with the shared table; "none" rows are the build before the cache:

  | workers | input | entries | VIN/s | cycles/VIN | instr/VIN | hits | peak RSS |
  |---:|---|---:|---:|---:|---:|---:|---:|
  | 1 | sorted | none | 159,869 | 21.0k | | | 1.2 GB |
  | 1 | sorted | 64 per worker | 1,132,301 | 3.0k | 10.3k | 94.0% | 1.2 GB |
  | 1 | sorted | 1,024 | 1,155,605 | 3.0k | 10.0k | 94.7% | 1.2 GB |
  | 1 | sorted | **16,384** | 1,130,883 | 3.0k | 9.9k | 94.8% | 1.4 GB |
  | 1 | sorted | 65,536 | 1,109,827 | 3.1k | 10.0k | 94.8% | 2.3 GB |
  | 1 | shuffled | none | 102,890 | 32.5k | | | 1.2 GB |
  | 1 | shuffled | 1,024 | 102,445 | 32.6k | 79.4k | 0.4% | 1.2 GB |
  | 1 | shuffled | **16,384** | 150,186 | 22.3k | 45.1k | 50.1% | 1.2 GB |
  | 1 | shuffled | 65,536 | 242,569 | 13.8k | 25.5k | 74.4% | 1.8 GB |
  | 12 | sorted | none | 1,310,992 | 25.4k | 79.5k | | 1.3 GB |
  | 12 | sorted | 64 per worker | 4,061,914 | 7.7k | 13.5k | 89.9% | 1.4 GB |
  | 12 | sorted | 1,024 | 4,320,316 | 7.3k | 10.8k | 94.0% | 1.4 GB |
  | 12 | sorted | **16,384** | 4,169,419 | 7.4k | 10.7k | 94.1% | 1.9 GB |
  | 12 | sorted | 65,536 | 4,151,626 | 7.3k | 10.7k | 94.1% | 2.8 GB |
  | 12 | shuffled | none | 790,892 | 40.5k | | | 1.3 GB |
  | 12 | shuffled | 65,536 per worker | 1,249,963 | 26.3k | 39.1k | 55.8% | 11.6 GB |
  | 12 | shuffled | 1,024 | 830,023 | 40.3k | 80.0k | 0.2% | 1.4 GB |
  | 12 | shuffled | **16,384** | 887,614 | 34.6k | 46.7k | 49.5% | 1.7 GB |
  | 12 | shuffled | 65,536 | 1,535,066 | 21.6k | 26.3k | 73.6% | 2.3 GB |

  Sharing lifts twelve workers on sorted input from 90% to 94% hits, the
  one-worker rate, and cuts 20% of instructions; cycles fall only 5%, because
  at twelve workers a hit is bound by copying 14 KB through the memory
  system (7.4k cycles per VIN against 3.0k on one worker). On shuffled input
  one shared table of 65,536 entries beats twelve private ones of 65,536 at a
  fifth of the memory. The default is 16,384 entries: sorted input saturates
  by 1,024, shuffled input needs tens of thousands, and 16,384 caps the table
  near 230 MB while taking a third off shuffled cycles on one worker and a
  seventh on twelve. On the synthetic 2M slice, where nothing repeats, 16,384
  entries cost +1.9% cycles (four alternating pairs, +1.4% to +2.6%) and
  1,024 about +1%.
- **Memory.** About 13-15 KB per entry (56-66 elements of 224 bytes; their
  owned text is interned, see below): 16,384 entries ≈ 230 MB per stream, 65,536 ≈ 0.9 GB,
  whatever the worker count. Peak RSS runs above that at twelve workers
  (+0.5 GB at 16,384 on sorted NY): entries are freed on threads other than
  the one that allocated them, and each pass of the benchmark is a new stream
  with new threads, so the allocator holds some freed pages.
- **Hit cost.** About 2k cycles on one worker: element clone ~50%, dropping
  the slot's old elements ~15%, probe and bookkeeping ~10%, allocation ~5%,
  the `arc-swap` load under 1%. Both copies (into the output slot and into a
  new entry) must go through `extend_from_slice`: building the entry with
  `Vec::clone` made the copy loop call `DecodedElement::clone` per element
  (+1.4k instructions per VIN). The next two bullets take out most of the
  rest.
- **Uncopied hits.** Output slots are recycled, so a row often already holds
  the very result a hit would copy into it. Each entry gets an id that is
  never reused, and each row of a worker's slots remembers the id it was last
  filled from (or stored as, after a miss); a hit on that id writes only
  `vin`. Recycling leaves such rows intact, and every other write (a decode,
  a cleared slot, a fresh `None` row) forgets the id. The id is compared, not
  a pointer, so nothing holds or bumps a shared refcount. Debug builds still
  compare every hit's whole row with a full decode. On sorted NY 35% of hits
  skip the copy at one worker but only 11% at twelve: a worker's three slots
  come back after about 36 batches (1,152 VINs) instead of 3 (96), so a row
  has usually moved on to another key. Same host, one run per cell, back to
  back with the build before:

  | workers | input | VIN/s | cycles/VIN | instr/VIN | uncopied share of hits |
  |---:|---|---:|---:|---:|---:|
  | 1 | sorted | 1,138,308 → 1,453,707 | 3,006 → 2,390 (−20%) | 9.93k → 7.62k | 35.0% |
  | 12 | sorted | 4,251,676 → 4,196,910 | 7,370 → 7,372 | 10.72k → 10.01k | 10.9% |
  | 1 | shuffled | 151,416 → 152,295 | 22.1k → 22.0k | 45.1k → 45.1k | 0.02% |
  | 12 | shuffled | 945,892 → 1,012,612 | 34.1k → 33.3k | 46.6k → 46.4k | 0.02% |
  | 12 | shuffled, 65,536 | 1,475,617 → 1,543,946 | 21.8k → 21.5k | 26.5k → 26.3k | 0.01% |

  Twelve sorted workers save 7% of instructions but no cycles: what remains
  there is still the copy's memory traffic. The no-repeat overhead on the
  synthetic 2M slice is unchanged within noise (+13 instructions per VIN;
  two alternating pairs +2.6%/+2.3% cycles against +2.1%/+0.8% before).
- **Bitwise entries.** A stored result owned 8-11 strings, so every copy
  allocated and every recycled row walked its elements to free them. A store
  now swaps each owned string in the decoded row for an equal interned one
  (a process-wide, append-only, deduplicated set of leaked strings, like the
  default records' scrubbed values, behind a per-worker memo so the lock is
  taken once per new text per worker), then copies the row into the entry
  bitwise. A hit copies the entry's elements with one `memcpy`, and a row
  holding such a copy (marked in its remembered id) empties with
  `set_len(0)` instead of a drop walk ([replaced the next day](#november-13-cache-hits-share-the-element-list)
  by sharing the list, which needs neither). Two small `unsafe` blocks in
  `result_cache.rs`, both relying on one invariant: every text of an entry
  is borrowed. The interner caps at 32 MB counting 32 bytes of overhead per
  text; at the cap a result needing new text is simply not stored. Nearly
  all interned text is one descriptor value per key: sorted NY interns
  233,693 texts (217,970 of 11 bytes, 11,373 of 14), 2.7 MB of text, 10.2 MB
  with overhead; shuffled NY the same; the synthetic 2M slice, where nothing
  repeats, 26k texts per 60k stores. Building the entry element by element
  while interning cost +1.4k instructions per VIN on shuffled input (more
  than the hits saved); interning in place and copying the row bitwise made
  stores cheaper than before. Same host, one run per cell, back to back with
  the previous step:

  | workers | input | VIN/s | cycles/VIN | instr/VIN |
  |---:|---|---:|---:|---:|
  | 1 | sorted | 1,454,146 → 1,901,587 | 2,393 → 1,903 (−20%) | 7.62k → 5.30k |
  | 12 | sorted | 4,139,484 → 4,099,105 | 7,401 → 6,942 (−6%) | 10.02k → 7.26k |
  | 1 | shuffled | 153,023 → 155,624 | 21.9k → 21.5k | 45.1k → 43.4k |
  | 12 | shuffled | 921,897 → 1,082,756 | 34.1k → 30.6k | 46.5k → 44.7k |
  | 12 | shuffled, 65,536 | 1,490,184 → 1,774,319 | 21.6k → 18.5k | 26.4k → 23.6k |

  Against the shared table before both steps: one sorted worker 3.0k → 1.9k
  cycles per VIN (−37%), twelve 7.4k → 6.9k. The no-repeat overhead on the
  synthetic 2M slice: +2.4%/+2.2% cycles in two alternating pairs (+102-108
  instructions per VIN, against +85-88 before either step).
- **Slot plans.** Hits made a 24-row batch about 15 µs, so the per-batch
  hand-off (a worker waking and sleeping; kernel time) became the cost: at
  twelve workers on sorted NY the September plan (24 rows × 4 slots) spent
  11 s of system CPU per pass and 6.7k cycles per VIN. A grid at 1, 4, 8 and
  12 workers, cache hitting (sorted NY) and missing (a synthetic slice that
  never repeats), two alternating rounds per cell
  ([raw runs](scripts/bench/native_plan_grid_2026_11_12.json)), found no
  plan within 3% of the best in both regimes: small batches lose up to half
  the hit rate, large ones up to 13% of the miss rate (their in-flight
  results fall out of cache). 64 rows × 4 slots has the best worst case
  (95-96% of each regime's peak at 8 and 12 workers, within about 1% of the
  best at 1 and 4), so the predictor now uses it at every worker count
  ([predictor.rs](crates/ultravin/src/predictor.rs)); the September plan
  table and its interpolation are gone, and the memory budget only drops
  slots, then rows (at 17,408 bytes per row 64×4 fits 512 MiB up to 120
  workers). The trade: up to ~5-6% slower on never-repeating synthetic input
  at twelve workers in exchange for ~1.7× on repeating input (1.9× at eight
  in the grid). `throughput ... full auto` (calibration and prediction
  included), one run each, back to back with 0c212a2:

  | workers | input | VIN/s | cycles/VIN | busy cores | system CPU s |
  |---:|---|---:|---:|---:|---:|
  | 12 | NY sorted | 4,262,010 → **7,292,891** | 6,787 → 4,302 | 9.5 → 10.4 | 45.9 → 13.1 |
  | 12 | NY shuffled | 1,105,344 → 1,097,599 | 30.6k → 30.8k | 11.3 → 11.3 | 2.7 → 2.2 |
  | 12 | synthetic 2M | 1,959,442 → 1,836,453 | 16,962 → 18,136 | 11.1 → 11.1 | 3.0 → 2.1 |
  | 1 | NY sorted | 1,978,981 → 1,864,874 | 1,787 → 1,894 | 1.1 → 1.1 | 1.6 → 1.4 |
  | 1 | NY shuffled | 155,495 → 156,584 | 21.5k → 21.4k | 1.0 → 1.0 | 2.4 → 1.7 |
  | 1 | synthetic 2M | 276,316 → 277,082 | 12,108 → 12,101 | 1.0 → 1.0 | 0.5 → 0.4 |

  One sorted worker is the open question: two more pairs gave 1.97M/1.94M
  for 32×3 against 1.84M/1.91M for 64×4 (32×3 has more uncopied hits, 35%
  against 25%, because its slots come back sooner), while the grid had 64×4
  ahead by 1-3%. One plan everywhere was kept. Peak RSS is unchanged at one
  worker and +0.06-0.12 GB at twelve on NY.

## November 13: native stream wakes only the worker that can go on

- **Bottleneck.** With cache hits a 64-row batch takes ~100 µs, so twelve
  sorted-NY workers hand off ~100k batches a second, and every hand-off
  went through one mutex: a claim, a cancel check, the permit drop (with a
  `notify_all`), and the consumer's per-batch `notify_all`. A `sample`
  profile put 16% of worker wall time in `psynch_mutexwait`/`cvwait`/
  `mutexdrop` and 17% of the consumer's in `mutexwait`; the process spent
  12-13 s of system CPU per 10 s pass. Temporary counters over one run
  (1.06M batches): workers slept 182k times on their own four full slots,
  0 times on the row cap, and the consumer slept in `recv` on 9.4% of
  batches; each sleeper woke about once, but on any event, not its own.
- **Mechanism** ([native_stream.rs](crates/ultravin/src/native_stream.rs)).
  Each worker has its own wake token (a `Mutex<bool>` + `Condvar`, padded to
  a cache line, `park`-like: a wake sent before the wait makes the wait
  return), and waits only on that. The consumer marking a slot reusable wakes
  that slot's owner; cancellation wakes all. `cancelled` is an `AtomicBool`,
  in-flight rows an `AtomicUsize` that only grows under the claim lock (so
  claims still reserve rows in batch order and the cap holds) and shrinks
  lock-free when a permit drops. A worker blocked on the cap registers in a
  waiter count and re-checks before it sleeps; a dropped permit wakes workers
  only while that count is non-zero. The claim lock is the one shared lock
  left, taken once per batch.
- **Correctness.** `result_cache_check` at 12 workers: 0 mismatches over
  all of sorted and shuffled NY (11.9M rows each). A new test has the
  consumer panic while the other workers are asleep on full slots and on
  the row cap (it hangs if cancellation does not wake everyone). The
  native-stream tests passed 200 consecutive runs at 12 test threads.
- **Results.** `throughput ... full auto`, Apple Silicon 8P+4E, shared host,
  back to back with b784805 (12-worker sorted: three alternating pairs, all
  candidate runs above all baseline runs; shuffled 12: four pairs):

  | workers | input | VIN/s | cycles/VIN | busy cores | system CPU s |
  |---:|---|---:|---:|---:|---:|
  | 12 | NY sorted 2M | 6.47-6.51M → **7.05-7.16M** (+10%) | 4,578-4,597 → 4,198-4,206 | 9.8-9.9 → 9.9-10.0 | 12.4-13.0 → 4.7-5.1 |
  | 12 | NY shuffled | 1.095-1.106M → 1.088-1.102M | 30.7k → 30.7k | 11.2-11.3 → 11.1-11.3 | 2.1-2.2 → 2.1 |
  | 12 | synthetic 2M | 1,869,512 → 1,864,204 | 17,903 → 17,954 | 11.2 → 11.2 | 1.9 → 1.8 |
  | 1 | NY sorted 2M | 1,735,654/1,734,533 → 1,724,701/1,733,160 | 1,974 → 1,960-1,971 | 1.0 | 0.8 |
  | 1 | NY shuffled | 157,088 → 156,790 | 21.3k → 21.4k | 1.0 | 1.6 → 1.8 |
  | 1 | synthetic 2M | 277,489/280,191 → 274,854/281,190 | 12.0-12.1k → 12.0-12.2k | 1.0 | 0.3-0.5 |

  One shuffled 12-worker candidate run under a load spike (1.02M) is left
  out of the range; its three reruns matched the baseline.
- **Shared slot pool (rejected).** After the change workers still slept on
  their own full slots after 9% of batches while about 11 of the other 44
  slots were free, so one pool of the same 48 slots that any worker takes
  from was tried on top. Workers got busier (10.1-10.2 cores) and the
  uncopied-hit share held (4.4% against 4.2%), but cycles rose to ~4,520
  per VIN and throughput fell to 6.72-6.75M, below targeted wakes alone:
  a slot last written on another core (often the other cluster) costs more
  than the stalls it fills.

## November 13: cache hits share the element list

- **Bottleneck.** A result-cache hit still copied the entry's 56-66
  elements (13-15 KB) into the output row. At twelve sorted-NY workers that
  is ~100 GB/s of copying: 4.2k cycles per VIN against 2.0k on one worker,
  and eight workers already as fast as twelve (7.2M VIN/s).
- **Mechanism.** `DecodeResult::elements` is now an `Elements` list
  ([elements.rs](crates/ultravin/src/elements.rs)): an owned `Vec`, or an
  `Arc<Vec>` shared with other results. It derefs to the element slice and
  compares, prints and serializes exactly like the `Vec` it replaces;
  `to_mut`/`into_vec` copy a shared list first, like `Cow`. A store moves
  the decoded row's list into an `Arc` the row and the entry both hold (into
  an exact-size list first when the row's reused buffer has more than an
  eighth to spare, so a full table holds no slack); a hit clones that `Arc`
  into the row and patches the header. A row whose list is the entry's
  (`Arc::ptr_eq`) already holds the whole result and gets only `vin`, which
  replaces the per-row entry ids. Entries own their text again, so the
  process-wide interner (32 MB cap, leaked), the bitwise copy, the
  `set_len(0)` emptying and both `unsafe` blocks in `result_cache.rs` are
  gone, as is `result_cache_interned()`. A list lives as long as any row,
  entry or caller clone holding it.
- **Buffer reuse.** A decode into a row whose list is shared takes the list
  back if the row is its last holder (`Arc::into_inner`), else a spare from
  the worker's pool (at most 8 lists of at most 256 elements), else
  allocates. A hit parks the row's displaced list there, as does a store
  that moved its row into an exact-size list.
- **Correctness.** Debug builds still re-decode every hit and assert
  equality. `result_cache_check` at 12 workers against uncached
  `decode_full`, holding up to 32k cloned rows past their batch: 0 mismatches
  over all of sorted and shuffled NY (11.9M rows each, 11.2M and 6.0M hits),
  again at 2 entries (9.1M hits on sorted NY with entries evicted under rows
  that still share them), and over the synthetic 2M slice. The
  native-stream tests passed 100 consecutive runs at 12 test threads.
- **Results.** `throughput ... full auto`, back to back with c6cd0d3,
  alternating, ranges over pairs (12-worker sorted: three pairs; 12-worker
  synthetic: three; shuffled 12 and 1-worker sorted and synthetic: two):

  | workers | input | VIN/s | cycles/VIN | busy cores | system CPU s |
  |---:|---|---:|---:|---:|---:|
  | 12 | NY sorted 2M | 7.14-7.21M → **10.55-10.56M** (+47%) | 4,186-4,196 → 2,630-2,641 | 9.9-10.0 → 9.2 | 4.8-5.2 → 5.2-5.4 |
  | 8 | NY sorted 2M | 7.17M → 9.83M (+37%) | 3,330 → 2,268 | 7.4 → 7.0 | 5.3 → 5.9 |
  | 1 | NY sorted 2M | 1.730-1.733M → **2.833-2.839M** (+64%) | 1,962-1,966 → 1,224-1,226 | 1.0 → 1.1 | 0.8 → 1.2 |
  | 12 | NY shuffled | 1.091-1.100M → 1.219-1.267M (+11-16%) | 30.7k → 26.7-26.8k | 11.2 → 10.9-11.3 | 2.1-2.2 → 1.8-3.1 |
  | 1 | NY shuffled | 156,979 → 177,334 (+13%) | 21.3k → 18.9k | 1.0 | 1.8 → 1.7 |
  | 12 | synthetic 2M | 1.869-1.875M → 1.827-1.859M (−1.5%) | 17.86-17.92k → 18.04-18.20k | 11.2 → 11.1-11.2 | 1.8-1.9 → 1.8-2.0 |
  | 1 | synthetic 2M | 276,555-281,331 → 272,726-276,004 (−1.5%) | 11.97-12.12k → 12.15-12.30k | 1.0 | 0.3-0.4 → 0.4-0.5 |

  Instructions per VIN fell everywhere (sorted 12: 6.72k → 4.65k; synthetic:
  −90). The synthetic slice, where nothing repeats, pays ~1% more cycles:
  with the cache disabled the two builds match within 0.5%, and a `sample`
  diff shows the same decode work, inlined differently, plus 0.4% freeing
  evicted entries' text, which the interner used to leak. Moving every
  stored row into an exact-size list (so no later miss allocates) measured
  the same. Peak RSS falls at twelve workers on NY (sorted 0.98-1.01 →
  0.70-0.72 GB, shuffled 1.83 → 1.64-1.68 GB) and holds within about
  0.08 GB on synthetic input. Twelve workers now keep only ~9.2 cores busy
  on sorted input: the per-batch hand-off, not the hit, is what they wait on.
- **A consumer that reads the data.** The benchmark consumer only
  `black_box`es each batch. With a temporary harness change that sums every
  element's value length and id, twelve sorted workers go from 3.50-3.52M
  (5,232 cycles/VIN, 5.8 busy cores) to 9.42-9.43M VIN/s (2,825-2,829, 8.8
  cores), two pairs. Most likely the consumer thread on master read 13 KB
  of elements freshly written on another core per VIN, while now
  consecutive sorted rows mostly point at the same few lists, which stay
  in its cache.
- **Refcount traffic.** A hit that changes the row's list increments the
  entry list's count and decrements the old one, counters every worker on
  that key shares. A `sample` at twelve sorted workers puts
  `DecodeWorkspace::park_elements` (where the displaced list's decrement
  lands) at 4.7% of busy samples against 0.4% on one worker, and the
  worker loop, where the clone is inlined, at 19.9% against 16.5%: roughly
  5-8% of twelve-worker hit time, measurable but not the limit. The fix, if
  wanted, is a per-worker handle: each worker wraps an entry's list once in
  an `Arc` only it touches and hands its rows that, so the shared count
  moves once per worker per entry instead of once per hit.

## November 13: batch calls run on the native stream

- **What changed.** `decode_batch(_at)`, `decode_batch_json(_at)` and full
  JSON lines (so Python's `decode_batch(full=True)`, `decode_batch_json(full=True)`
  and the JSON-lines CLI) no longer have rayon drivers of their own. They are
  thin consumers of the native stream and its result reuse cache
  ([native_stream.rs](crates/ultravin/src/native_stream.rs)):
  `Db::decode_batch_stream_at` lends batches, `decode_batch_at` moves each
  result to its input position, JSON writes each row's text on the workers
  (a per-batch converter whose output travels with the batch) and the caller
  joins them once, and Python builds each batch's dicts as it arrives, taking
  the GIL per batch while the workers go on. The stream gained a caller year
  per row, an optional visiting order and the converter. The full JSON
  encoder now reads a `DecodeResult`, so single and batch JSON share it.
  `decode_batch_managed(_at)` and its `Db` methods are gone; the flat and
  columnar paths are unchanged.
- **Three things the first version got wrong.** Measured on the synthetic
  2M slice, one worker, before they were fixed:
  - *Locality.* The old drivers sorted the whole call by VIN prefix; the
    stream sorted only within 64-row batches. Never-repeating input decoded
    at 205k VIN/s in input order against 276k presorted (cache off). Batch calls now visit their inputs in the old drivers'
    `locality_order` and place results by `NativeBatch::input_indices`.
    On shuffled NY this also makes repeats adjacent: 2.5× at twelve workers.
  - *Thread lifetime.* The stream spawned fresh threads per call. Results
    that outlive the call (a returned `Vec`) were then freed into the
    abandoned mimalloc heaps of exited threads, so every call faulted in
    fresh pages: 171k against 203k VIN/s with `MIMALLOC_PURGE_DELAY=-1`.
    Workers now run on the pid-aware decoder pool (`batch_pool`, the same
    `RAYON_NUM_THREADS` threads as before), which also keeps them fork-safe.
    `NativeStreamError::Spawn` is gone with the spawning.
  - *Short calls.* A 100-VIN call built and tore down a 16,384-slot table
    (each slot's drop walks `arc-swap`'s debt list) and used two of twelve
    workers. The table is now capped at the input length and short calls
    split their rows evenly across the workers.
  The handed-over JSON was first one string per batch, appended by the
  caller as it arrived; that left the output in input order only without
  the global sort, and the caller's growing string copied each batch again
  on every doubling (12-worker synthetic −34%). One string per row and one
  exact-size join, as the old driver did, matches it.
- **Correctness.** Output hashed per 200k-VIN call (full results as
  `serde_json` per row, JSON and JSON lines as text) equals 0f4fe7d over all
  of sorted and shuffled NY (11.9M rows each), the synthetic 2M slice with
  and without per-row years (every third row `None`), 2M shuffled NY with
  years, sorted NY in 777-row calls with years, and shuffled NY in 1-, 7- and
  50-row calls; JSON lines on synthetic with years and sorted NY. Python:
  identical `repr` of the dicts and identical JSON, JSON-lines and flat JSON
  strings between the two wheels for empty input, one VIN with and without a
  year, invalid, non-ASCII, lowercase and padded VINs, and 5,000 shuffled NY
  VINs with mixed years. New tests: batch calls against single decodes over
  serial siblings, errors and messy input with per-row years and a short year
  list; a reversed visiting order with a converter; converter panics at the
  first, a middle and the last batch propagate and the stream runs again;
  the result-cache differential tests now stream mixed per-row years.
- **Results.** Rust, `ULTRAVIN_NOW_MICROS` fixed, 200k-VIN calls over 2M
  VINs, back to back with 0f4fe7d, two alternating rounds (JSON one at one
  worker); peak RSS from `time -l`:

  | call | workers | input | VIN/s before → after | peak RSS GB |
  |---|---:|---|---:|---:|
  | `decode_batch_at` | 12 | NY sorted | 623-625k → **5.29-5.37M** (8.5×) | 3.6 → 0.7 |
  | `decode_batch_at` | 1 | NY sorted | 124-125k → **2.09-2.11M** (17×) | 3.2 → 0.6 |
  | `decode_batch_at` | 12 | NY shuffled | 553-554k → **1.41M** (2.5×) | 3.9 → 1.2 |
  | `decode_batch_at` | 1 | NY shuffled | 118-119k → 121-122k | 3.2 → 3.1 |
  | `decode_batch_at` | 12 | synthetic | 699-708k → 694-696k (−0.4%, −2.0%) | 5.1 → 4.5 |
  | `decode_batch_at` | 1 | synthetic | 240-243k → 251k (+4%) | 4.1 → 4.0 |
  | `decode_batch_json_at` | 12 | NY sorted | 357-358k → **487-494k** (+37%) | 9.7 → 9.7 |
  | `decode_batch_json_at` | 1 | NY sorted | 76k → **167k** (2.2×) | 9.4 → 9.5 |
  | `decode_batch_json_at` | 12 | NY shuffled | 302k → 345k (+14%) | 9.2 → 9.6 |
  | `decode_batch_json_at` | 1 | NY shuffled | 72.5k → 76.1k (+5%) | 8.9 → 8.9 |
  | `decode_batch_json_at` | 12 | synthetic | 318-322k → 315-319k (−0.9%) | 11.0 → 11.3 |
  | `decode_batch_json_at` | 1 | synthetic | 106k → 121k (+14%) | 10.3 → 10.4 |

  Twelve-worker JSON is now bound by the one serial join of ~3.5 GB of text
  per call (~8 GB/s); one worker by serialization (about 6 µs a VIN against
  0.5 µs for a cached decode on sorted NY). Caching each entry's encoded body
  would only help the second, so it was not built.

  Python, release wheels, 200k VINs, 12 cores, best of three in each of two
  processes per wheel:

  | call | input | VIN/s before → after |
  |---|---|---:|
  | `decode_batch(full=True)` | NY sorted | 61.6-61.9k → 68.6-70.0k (+12%) |
  | `decode_batch(full=True)` | NY shuffled | 53.4-53.6k → 59.3-59.9k (+11%) |
  | `decode_batch_json(full=True)` | NY sorted | 241k → 266-280k (+10-16%) |
  | `decode_batch_json(full=True)` | NY shuffled | 108-118k → 110-124k (noisy) |

  Dict building under the GIL still dominates the dict call, and the
  conversion of the Rust string to a Python one the JSON call.
- **Short calls decode directly.** On the stream, 12-worker calls of 100
  and 1,000 never-repeating VINs ran 9-42% slower than before, 4,096 VINs 5%
  and 8,192 VINs 3%: worker start-up and per-batch hand-offs dominate a call
  of a millisecond, and in a short call nearly every row is a store (each
  worker may store 16 before hits must pay). Tried and dropped: scaling the
  free stores to the call's length, fewer workers, a serial sort, chained
  worker starts, workers leaving without waiting for their last slots; the
  best combination still left 100-VIN calls 11% behind. Calls under
  `STREAM_MIN_ROWS` (8,192) now take the old driver's path (rayon over the
  uncached full decode in prefix order, JSON likewise), and only the longer
  ones stream. A stream's table also now makes a slot's `ArcSwapOption` on
  its first store: dropping one walks every thread's `arc-swap` debt list,
  and a 16,384-slot table paid that per slot on every call (8,192-VIN calls
  −8% → −3%, 10,000-VIN sorted NY 2.6M → 5.2M VIN/s). One run per cell, 12
  workers, before (0f4fe7d) / streaming every call (568e5ba) / now:

  | VINs per call | synthetic | NY shuffled | NY sorted |
  |---:|---:|---:|---:|
  | 100 | 515k / 299k / 529k | 354k / 228k / 337k | 492k / 520k / 491k |
  | 1,000 | 743k / 630k / 773k | 513k / 427k / 514k | 736k / 2.19M / 731k |
  | 10,000 | 649k / 558k / 620k | 509k / 483k / 527k | 644k / 2.65M / 5.21M |
  | 200,000 | 706k / 697k / 702k | 562k / 1.43M / 1.42M | 652k / 5.27M / 5.54M |

  One worker, 1,000-VIN synthetic calls: 240k / 237k / 235k.
- **Flat derived from full results (measured, not built).** A temporary
  converter built each `FlatResult` from the stream's full result
  (`flatten_unique_variables` over its elements) on the workers. Its
  `serde_json` output equals `decode_batch_flat_at`'s on the synthetic and
  sorted NY 2M slices, with and without per-row years. 200k-VIN calls, two
  alternating rounds:

  | workers | input | `decode_batch_flat_at` today → from full | 
  |---:|---|---:|
  | 12 | NY sorted | 748-769k → 1.56-1.57M (2.1×) |
  | 1 | NY sorted | 121k → 631-636k (5.2×) |
  | 12 | synthetic | 448-484k → 471-506k (+3%) |
  | 1 | synthetic | 136-139k → 186k (+35%) |

  Today's flat path is slower than the full one on never-repeating input
  (139k against 251k VIN/s on one worker): it allocates every value and
  never reuses buffers, which costs more than the projection it skips.

## November 13: native batches lengthen while they hit

- **Bottleneck.** A cache hit costs ~1.2k cycles, so a 64-row batch of
  hits is ~25 µs of work and each hand-off costs a large share of it: on
  sorted NY at twelve workers only ~9.4 cores were busy at 2.67k cycles per
  VIN. Fixed longer batches helped there (1024×8: ~15M VIN/s) but cost ~10%
  on never-repeating input, where every in-flight row owns ~15 KB.
- **Mechanism** ([native_stream.rs](crates/ultravin/src/native_stream.rs)).
  Workers claim a row range from a cursor instead of a fixed-size batch
  number, and the consumer delivers by claim number. Each worker reads its
  result-cache hit count around a batch: if at most a quarter of the rows
  missed, its next batch doubles, up to `batch_size + max_inflight_rows /
  workers` (64 → 320 rows for the shipped plan); otherwise it is back to
  `batch_size`. The in-flight cap now counts misses: a claim reserves at
  most `batch_size` rows, and once decoded the permit settles to the batch's
  miss count (a hit shares its element list with the cache). Settling up
  never waits, so the claim-order argument for deadlock freedom stands.
  Slots grow to a long batch on first use; on recycle, rows past
  `batch_size` keep their small strings but drop their element list, owned
  or shared, so retained buffers are what fixed batches retained.
- **Memory.** Input that misses never lengthens a batch: same rows, same
  cap, same slots as before. Worst case for mixed input: every worker's long
  batch, claimed after one that mostly hit, misses throughout, so missed
  rows held can reach `max_inflight_rows + workers × (max − base)` =
  `2 × max_inflight_rows` (6,144 rows, ~107 MB at 17 KB a row, at twelve
  workers). Hit rows in flight (≤ 48 × 320) add their own strings, an
  estimated ~0.3 KB each, and keep alive a shared list the table may have
  evicted meanwhile, as hit rows already did. Measured peak RSS:
  +35-45 MB on the sorted 2M run, unchanged elsewhere.
- **Correctness.** `result_cache_check` at 12 workers: 0 mismatches over all
  of sorted and shuffled NY (11.9M rows each). New tests: exact lengths
  growing and falling back on one worker, order and results across four
  workers on input that alternates hits and misses, all-miss input never
  lengthening a batch, the cap's reserve-and-settle accounting, and consumer
  and mid-decode panics inside long batches. Native-stream tests passed 100
  consecutive runs at 12 test threads.
- **Visible change.** `decode_native_stream*` batches are no longer all
  `batch_size` long; `start_index` and `batch_index` still place them. No
  caller in the repo assumed fixed lengths.
- **Results.** `throughput ... full auto`, back to back with 7d33d19,
  alternating pairs, shared host (other agents compiling during the
  shuffled pairs):

  | workers | input | VIN/s | cycles/VIN | busy cores | peak RSS MB |
  |---:|---|---:|---:|---:|---:|
  | 12 | NY sorted 2M | 10.46-10.81M → **12.66-13.22M** (+21-23%) | 2,667-2,678 → 2,042-2,107 | 9.3-9.6 → 8.8-8.9 | 639-653 → 677-686 |
  | 1 | NY sorted 2M | 2.59-2.60M → **2.83-2.84M** (+9%) | 1,268-1,272 → 1,150-1,155 | 1.0 | 557-559 → 557-559 |
  | 12 | NY shuffled | 1.24-1.27M → 1.20-1.26M | 26.5-26.8k → 26.6-26.9k | 11.2-11.3 → 11.0-11.3 | 1,272-1,289 → 1,278-1,290 |
  | 1 | NY shuffled | 0.18-0.19M → 0.18M | 18.4-18.7k → 18.7-18.8k | 1.0 | 1,212 → 1,212 |
  | 12 | synthetic 2M | 1.83-1.85M → 1.79-1.86M | 18.0-18.2k → 18.1-18.3k | 11.0-11.1 → 10.9-11.2 | 636-641 → 633-638 |
  | 1 | synthetic 2M | 0.27-0.28M → 0.28M | 12.17-12.20k → 12.11-12.12k | 1.0 | 519 → 519-520 |

  Shuffled NY (50% hits) keeps 99.99% of its rows in 64-row batches and
  synthetic 100%, so their plan is unchanged; the spread is host noise.
  200k-VIN batch calls, 12 workers, three pairs: `decode_batch_at` sorted
  5.45-5.59M → 5.92-6.56M (+15%, RSS 755-761 → 763-771 MB), synthetic
  687-700k → 698-699k; `decode_batch_json_at` sorted 480-482k → 479-488k,
  synthetic 315-318k → 315-320k.
- **Tried and dropped.** Dropping rows past `batch_size` entirely on
  recycle cost the one-worker sorted run 4.5% (2.53M against 2.66M); keeping
  their strings recovers it. Longer maxima (64 + 3 or 7 × 256 rows) reached
  13.5-13.7M but added 90-190 MB of peak RSS and a 4-8× worst case. A stricter
  growth rule (one miss in eight) gained less (12.5M). Eight slots per worker
  (13.5M at 832 rows) would have needed a bigger cap or no buffer retention
  for input that misses.

## November 13: flat results are flattened full results

- **What changed.** The flat shape has no decode path of its own. A flat
  result is a full result collapsed by `Db::flatten`
  ([lib.rs](crates/ultravin/src/lib.rs)): `decode_flat(_at)`,
  `decode_batch_flat(_at)`, flat JSON and flat JSON lines, and so Python's
  default `decode_batch` dicts and `decode_batch_json`. Batch calls of
  65,536 VINs or more run on the native stream and its result cache through
  `Db::decode_batch_map_at`, which runs a per-result converter on the
  workers (flatten, or flatten and serialize) and hands each batch's values
  over with their input positions; Python builds each batch's flat dicts as
  it arrives, as the full-dict path does. Shorter calls decode directly:
  rayon over the uncached full decode, then flatten. Full JSON still
  streams from 8,192 rows. Deleted: the item-level flat projection
  (`RawResult::flat`), the fused flat JSON driver and its in-place
  reorder, and `BatchResults` with `decode_batch_flat_managed(_at)` and
  their `Db` methods (no caller in the repo; the full-shape managed calls
  went earlier today).
- **Why it is faster.** The old flat path allocated every value, sorted
  them, and reused no buffer. A full decode reuses its workspace, copies
  the default records instead of materializing them, and on the stream is
  shared outright when the result cache hits.
- **A second threshold.** On the stream, flat Rust and JSON calls of
  10,000-50,000 VINs ran 1-20% slower than decoding directly (12 workers;
  synthetic 10,000-VIN `decode_batch_flat_at` 544k → 499k, shuffled NY
  473k → 375k), though flattening on the workers and dropping the result
  there ran at 1.27M on synthetic. The cost is handing every row's owned
  values back to the caller in input order (placing and later freeing
  ~45 small allocations per row, ~1 µs a row on one thread); the full calls
  hand over shared element lists. The direct path wins up to ~50,000 rows
  on never-repeating input and the stream above, so flat calls stream from
  `FLAT_STREAM_MIN_ROWS` (65,536). `STREAM_MIN_ROWS` is unchanged, and
  Python's flat dicts stream from it, where dict building overlaps the
  decode.
- **Correctness.** Output hashed per call (flat as `serde_json` per row,
  JSON and JSON lines as text) equals e7f26ba's: 200k-VIN calls over the
  sorted NY, shuffled NY and synthetic 2M slices with and without mixed
  per-row years (every third `None`); JSON lines on synthetic with years;
  shuffled NY in 1-, 7-, 100-, 4,096-, 8,191-, 8,192-, 8,193-, 65,535-,
  65,536- and 65,537-row calls with years; single `decode_flat_at` and
  `decode_json_flat_at` over 50k shuffled VINs with years; empty, one-VIN,
  invalid, lowercase, padded, tab-wrapped, short, long and non-ASCII
  inputs. Python: identical `repr` of the flat and full dicts and
  identical JSON, JSON-lines and single-VIN output between the two wheels
  for the same edge cases and 5,000 and 20,000 shuffled NY VINs with mixed
  years. New test: flat calls either side of their threshold.
- **Results.** Rust, `ULTRAVIN_NOW_MICROS` fixed, 200k-VIN calls over 2M
  VINs, alternating with e7f26ba, two rounds; `decode_batch_flat_at`
  includes dropping the returned `Vec`; peak RSS from `time -l`:

  | call | workers | input | VIN/s before → after | peak RSS GB |
  |---|---:|---|---:|---:|
  | `decode_batch_flat_at` | 12 | NY sorted | 750-788k → **1.83-1.94M** (2.4×) | 1.37-1.42 → 1.31-1.33 |
  | `decode_batch_flat_at` | 12 | NY shuffled | 443-460k → 539-542k (+19%) | 1.42-1.55 → 1.66 |
  | `decode_batch_flat_at` | 12 | synthetic | 483-487k → 534-541k (+11%) | 1.65-1.76 → 1.63 |
  | `decode_batch_flat_at` | 1 | NY sorted | 115-122k → **620-647k** (5.3×) | 1.17 → 1.17 |
  | `decode_batch_flat_at` | 1 | NY shuffled | 98-103k → 105-109k (+6%) | 1.19 → 1.20 |
  | `decode_batch_flat_at` | 1 | synthetic | 133-142k → 183-189k (+36%) | 1.37 → 1.39 |
  | `decode_batch_json_flat_at` | 12 | NY sorted | 751-787k → **1.88-1.94M** (2.5×) | 1.55-1.66 → 1.74 |
  | `decode_batch_json_flat_at` | 12 | NY shuffled | 636-641k → 877-902k (+39%) | 1.71-1.75 → 2.00-2.07 |
  | `decode_batch_json_flat_at` | 12 | synthetic | 796-798k → 815-840k (+3%) | 1.87-1.88 → 2.04-2.08 |
  | `decode_batch_json_flat_at` | 1 | NY sorted | 102-106k → **336-356k** (3.3×) | 1.45 → 1.48 |
  | `decode_batch_json_flat_at` | 1 | NY shuffled | 93-98k → 99-104k (+6%) | 1.43 → 1.50 |
  | `decode_batch_json_flat_at` | 1 | synthetic | 122-129k → 155-163k (+27%) | 1.77 → 1.84 |

  Twelve-worker JSON peaks 0.2-0.3 GB higher: the stream's result table
  and rows in flight, a fixed cost per call that the full calls already
  pay. Short calls, direct before and after, VIN/s over the first 200k
  VINs, two rounds:

  | VINs per call | workers | synthetic flat | synthetic JSON | NY shuffled flat | NY shuffled JSON |
  |---:|---:|---:|---:|---:|---:|
  | 100 | 12 | 258-278k → 277-289k | 422-425k → 453-456k | 242k → 244-247k | 321-325k → 331k |
  | 1,000 | 12 | 473-478k → 513-518k | 670-675k → 760-771k | 399k → 397-404k | 508-510k → 517-520k |
  | 4,096 | 12 | 530-546k → 591-613k | 727-739k → 864-866k | 451-453k → 460-461k | 572-579k → 594-596k |
  | 10,000 | 12 | 529k → 594k | 712k → 838k | 468k → 489k | 597k → 610k |
  | 100 | 1 | 97-98k → 146-147k | 82k → 97k | 64k → 68-69k | 58k → 60k |
  | 1,000 | 1 | 118-119k → 146-147k | 86k → 117k | 72k → 75k | 64-65k → 67k |
  | 4,096 | 1 | 120-121k → 151k | 89k → 122k | 80-81k → 83-85k | 73-74k → 75k |
  | 10,000 | 1 | 127k → 168k | 107k → 133k | — | — |

  Single `decode_flat_at`, one thread: synthetic 145k → 191k, shuffled NY
  80k → 84k VIN/s.

  Python, release wheels, 200k VINs, 12 cores, best of three in each of two
  processes per wheel:

  | call | input | VIN/s before → after |
  |---|---|---:|
  | `decode_batch` (flat dicts) | NY sorted | 196-200k → 229-235k (+16%) |
  | `decode_batch` (flat dicts) | NY shuffled | 154-155k → 170-174k (+11%) |
  | `decode_batch_json` (flat) | NY sorted | 685-690k → **1.17-1.23M** (+74%) |
  | `decode_batch_json` (flat) | NY shuffled | 488-494k → 599-602k (+22%) |

- **Columnar path, measured only.** `decode_batch_ids_at` with every public
  column, 200k-VIN calls, 12 workers: sorted NY 553k VIN/s (2.1 GB peak),
  synthetic 425k (2.3 GB). It decodes items without projecting them and
  writes typed columns per 256-row chunk in input order. On the stream it
  would read cached full results instead, and its batches would arrive
  grouped by prefix, so each batch's rows would be scattered into the
  columns, or the columns built per batch and permuted once. Sorted and
  repeating input should gain the most, as the flat calls did; on
  never-repeating input the full projection it now skips would cost about
  what workspace reuse saves.

## November 13: columnar output on the native stream (rejected)

- **What was tried.** `decode_batch_ids(_at)` and `ArrowDecoder::decode_batch`
  (so the Parquet jobs and Python's `decode_stream`) decoding on the native
  stream through `Db::batch_stream_at`: a converter on the workers projects
  each batch's full results into typed column chunks; the caller scatters
  them to their input positions (`decode_batch_ids`) or gathers each Arrow
  column from the chunks with one `interleave` (columns in parallel). Calls
  under 8,192 rows decoded directly (rayon, full decode into a reused
  workspace, 256-row runs in input order). The item-level projection went.
  Output was identical: the same hashes for every `decode_batch_ids_at`
  case (three 2M corpora with and without mixed years, column subsets,
  edge input at 1-70,001-row calls around 4,096, 8,192, 16,384, 32,768 and
  65,536), and byte-identical Parquet for every fixed-batch Arrow and
  Parquet job (adaptive jobs are not byte-deterministic even on master;
  read back, they were equal). Candidate:
  [columnar_stream_candidate_2026_11_13.patch](scripts/bench/columnar_stream_candidate_2026_11_13.patch).
- **Why it was rejected.** Never-repeating input at twelve workers got
  slower at every call size, and the candidate was not smaller (+233 −154
  lines: the direct path stays for short calls, and assembly is new).
  `decode_batch_ids_at`, 200k-VIN calls over 2M, 12 workers, two rounds,
  peak RSS from `time -l`:

  | input | columns | VIN/s before → stream | peak RSS GB |
  |---|---|---:|---:|
  | NY sorted | all | 571-616k → 1.13-1.18M | 2.11 → 1.29 |
  | NY sorted | Make, Model, year | 1.44-1.45M → 6.79-6.83M | 0.33 → 0.47 |
  | NY shuffled | all | 375-434k → 510-513k | 1.88 → 1.59 |
  | NY shuffled | Make, Model, year | 945-985k → 1.67-1.69M | 0.39 → 0.74 |
  | synthetic | all | 434-526k → 429-449k | 2.23 → 1.40 |
  | synthetic | Make, Model, year | 1.98M → **1.52-1.55M (−22%)** | 0.43 → 0.55 |

  Parquet to Parquet, 2M rows, 65,536-row batches:

  | workers | input | columns | VIN/s before → stream | peak RSS MB |
  |---:|---|---|---:|---:|
  | 12 | NY sorted | all | 481k → 772-800k | 494-508 → 571-596 |
  | 12 | NY sorted | Make, Model, year | 1.23-1.26M → 3.57-3.69M | 156 → 290 |
  | 12 | NY shuffled | all | 269-276k → 289-296k | 563-570 → 835-849 |
  | 12 | synthetic | all | 312-332k → 298-303k | 663-695 → 814-838 |
  | 12 | synthetic | Make, Model, year | 1.39-1.44M → **1.09-1.15M (−20%)** | 274 → 393-395 |
  | 1 | synthetic | all | 121k → **107k (−12%)** | 591 → 661 |
  | 1 | synthetic | Make, Model, year | 227-228k → 258k (+13%) | 261 → 283 |
- **Where the time goes.** Same binary, warmed, synthetic, Make/Model/year,
  12 workers, 65,536- / 200,000-row calls: direct path 2.11-2.14M /
  2.16-2.18M; stream 1.57-1.58M / 1.68M; stream with a converter that does
  nothing 1.74-1.77M / 1.87M; that again with the result cache off 1.88M /
  2.01M. So on input that never repeats, the stream itself (coordination,
  per-call start-up and teardown) costs ~10%, the cache's probes ~8%, and
  projecting after the batch, once its results have left the core's cache,
  ~10%. A direct driver has none of these; the stream only wins once rows
  repeat, or at one worker, where its locality order is worth 7-13%. A
  threshold on call size cannot separate the two cases. Getting there
  would need either a cheaper stream on misses, or a per-job switch on the
  observed hit share (a hit shares its element list, so a converter can
  count them).

## November 14: compact output writes each vehicle once

- **Bottleneck.** The native stream decodes sorted NY at ~13M VIN/s because
  97% of VINs share a cached result, but every output format re-materialised
  the ~140-column row for each VIN: `decode_parquet_to_file` ran at ~470k
  VIN/s on it, and the rejected columnar stream at ~0.8M.
- **Mechanism** ([parquet_io.rs](crates/ultravin/src/parquet_io.rs)
  `decode_compact`, CLI `ultravin decode-compact`). The result cache now
  names results: every row a worker decodes takes a process-unique id (from
  per-worker blocks of 4,096 off one counter), a stored entry keeps its row's
  id, and a hit returns it. The stream hands each batch's ids and which rows
  it decoded fresh to the converter (`NativeBatch::result_ids`/`fresh`,
  crate-private). Output is two files: `vins.parquet` (the input VIN column
  as given, plus `vehicle_id`, in input order) and `vehicles.parquet` (one
  row per fresh row: `vehicle_id` and every other column the wide output
  has). Joining them on `vehicle_id` is the wide output. A cached result
  equals a full decode in everything but `vin`: a hit copies the header and
  shares the element list, only results with codes `[0]` and no
  `corrected_vin` are stored, and debug builds assert equality on every hit;
  the caller year is part of the key, so its passthrough column goes with the
  vehicle.
  - Input is streamed in 512Ki-row chunks, each one native stream (locality
    order inside it) and one `vins.parquet` row group; a reader thread casts
    the next chunk meanwhile. Parquet input reuses the column sniffing; any
    other file is one VIN per line.
  - Workers project fresh results into Arrow columns (the projection of the
    rejected columnar patch, read off `DecodeResult`), gathered in a pool of
    2,048-row builders: building one small record batch per stream batch
    cost 4.5 µs per vehicle row in per-column builder overhead, plus 0.5 s
    of concatenation per 12M VINs on the writer.
  - Each file has a writer thread; row groups (32Ki rows for vehicles) are
    encoded a column at a time on a per-call rayon pool of as many threads as
    decode workers (`ArrowColumnWriter`). With one `ArrowWriter` thread
    synthetic input was capped at ~510k VIN/s by encoding.
  - `vins.parquet`: Snappy, no dictionary on the VIN column. Measured on 2M
    VINs single-threaded: PLAIN+Snappy 106 ms / 16.1 MB sorted NY, 114 ms /
    35.6 MB synthetic; uncompressed 50 ms but 43 MB for both;
    DELTA_BYTE_ARRAY+Snappy 106 ms / 10.7 MB and 87 ms / 35.2 MB (kept PLAIN
    for reader compatibility); LZ4 no better than Snappy. `vehicle_id` keeps
    the default dictionary, which RLE makes ~free on sorted input.
- **Correctness.** A Rust test joins the pair back for a mixed corpus (clean
  VINs with up to 60 serial siblings, cover and generated VINs, wrong check
  digits, padded lowercase, short, garbage, nulls, per-VIN years in and out
  of range) at one chunk and at 1,000-row chunks, and compares it with the
  wide output column for column; another streams repeats across four workers
  and checks each id is fresh exactly once and names one result but for
  `vin`. Release, DuckDB `EXCEPT ALL` both ways on the join keyed by row
  number: 0 differing rows over sorted NY 2M, sorted NY 2M with a year on
  every third row, and synthetic 2M with years (143-144 columns; a mismatched
  pair as control differs in all 2M rows).
- **Results.** Disk to disk, parquet in, all public columns, release
  `examples/decode_files.rs`, `ULTRAVIN_NOW_MICROS` fixed, two runs at twelve
  workers (one at one), peak RSS from `time -l`, output size on disk:

  | workers | input | `decode_parquet_to_file` VIN/s | compact VIN/s | RSS MB wide → compact | output MB wide → compact |
  |---:|---|---:|---:|---:|---:|
  | 12 | NY sorted 2M | 472-475k | **6.35-6.56M** (13.6×) | 482-487 → 594-611 | 23.9 → 18.3 |
  | 12 | NY sorted 11.9M | 461k | **7.66-7.82M** (16.8×) | 664 → 951-1,028 | 145 → 112 |
  | 12 | synthetic 2M | 320-333k | **1.03-1.09M** (3.2×) | 947-972 → 930-973 | 208 → 173 |
  | 1 | NY sorted 2M | 116-119k | **1.79-1.84M** (15×) | 387 → 445-450 | 24.0 → 18.6 |
  | 1 | synthetic 2M | 123-127k | **196-198k** (1.6×) | 661 → 523 | 208 → 173 |

  Text input (one VIN per line) runs as fast as parquet: 6.50-6.76M on
  sorted NY 2M, 1.05-1.10M on synthetic at twelve workers. A release wheel
  gives the same from Python (`decode_compact` 6.16M against
  `decode_stream(...).to_parquet` 449k on sorted NY 2M; 1.02M against 319k
  on synthetic). Peak RSS levels off: 0.95, 1.10, 1.15-1.20 and 1.22 GB on
  sorted NY repeated 1, 2, 4 and 8 times (95M VINs); with both writers off it
  is 0.63-0.72 GB, so the stream and reader account for most of it.
- **Where the time goes.** CPU seconds by stage, twelve workers, from
  temporary timers:

  | input | wall s | total CPU s | read | decode | vehicle rows | encode + write |
  |---|---:|---:|---:|---:|---:|---:|
  | NY sorted 11.9M | 1.53 | 12.3 | 0.25 | ~9.2 | 1.11 | 1.72 |
  | NY sorted 2M | 0.31 | 2.2 | 0.04 | ~1.8 | 0.15 | 0.26 |
  | synthetic 2M | 1.99 | 19.1 | 0.05 | ~9.9 | 4.30 | 4.89 |

  On sorted NY the stream itself is the limit (~8 of 12 cores busy, as in the
  bare stream: its per-batch hand-off), and the first chunk's read and the
  last chunk's encode are serial (~40 ms). On never-repeating input every row
  is a vehicle row: building and encoding it costs about what decoding it
  does.
- **No cost to the stream.** `throughput ... batch full auto`, alternating
  with 4427a36, two pairs each:

  | workers | input | VIN/s before → after | cycles/VIN |
  |---:|---|---:|---:|
  | 12 | NY sorted 2M | 12.77-12.79M → 12.88-12.93M | 2,099-2,104 → 2,071-2,076 |
  | 12 | synthetic 2M | 2.04-2.09M → 2.04-2.07M | 16,492-16,508 → 16,513-16,587 |
  | 1 | NY sorted 2M | 2.68-2.69M → 2.83M | 1,217-1,224 → 1,154-1,157 |
  | 1 | synthetic 2M | 278-301k → 279-299k | 11,247-11,777 → 11,275-11,764 |

## November 14: batch JSON and dicts reuse each vehicle's output

- **Bottleneck.** On sorted NY the stream serves ~97% of rows from the
  result cache, but every output path but `decode-compact` still rebuilt
  its whole output per VIN: ~14 KB of full JSON, ~2 KB of flat JSON, ~45
  dict stores (flat) or ~66 element dicts (full) under the GIL.
- **JSON** ([json.rs](crates/ultravin/src/json.rs) `Rows`, `join`; full,
  flat and JSON lines from `decode_batch_json*`/`decode_batch_jsonl_at`,
  so Python's `decode_batch_json` too). Rows with one result id differ only
  in `vin` (`NativeBatch::result_ids`), and every object starts with
  `{"vin":`. A worker encodes a batch's new rows into a reused scratch
  buffer, then makes one exact-size copy that the batch's rows share; a row
  whose id appeared earlier in the batch, or that the worker's table
  remembers (256 ids, direct-mapped, taken from a per-call pool like
  compact's builders), is `{"vin":` + its own quoted `vin` + the shared
  text after the first row's `vin`, with no encoding. Remembering costs a
  slot only: the rows hold the text until the join anyway. The caller no
  longer places rows in input order: it keeps each batch's rows, sums
  their lengths into input-order offsets, and the decoder pool copies each
  batch's rows into one exact-size output, freeing a batch's text once
  written (one `unsafe` write through a raw pointer; every input index has
  exactly one row, asserted, so the spans tile the output). Calls below
  the stream thresholds keep their per-row allocation.
- **Why full JSON peaked at 9.5 GB.** Each row's `String` was allocated
  with room for 400 bytes per element (~27-30 KB for 14-21 KB of text), all
  200k of them alive while the joined output was built: about three times
  the output. Exact batch texts and shared rows remove that; what remains
  on sorted NY is the output and the previous call's freed output.
  Python's `decode_batch_json` still holds the Rust string and its Python
  copy at once; under `abi3` the extension cannot write into a `str`'s
  buffer, so that copy stays.
- **Python dicts** ([lib.rs](crates/ultravin-py/src/lib.rs) `Dicts::build`).
  A row whose id an earlier row of the call had is a copy of that row's
  dict with the new `vin`: `PyDict_Copy` of the dict, a new `error_codes`
  list, and for flat a copied `attributes` dict with every list value
  copied; for full a new element list of copied element dicts. Every other
  value is an immutable `str`, `int`, `bool` or `None`, so no dict or list
  is shared between two results. The source dict is one this call built
  and has not returned, so nothing can have changed it. The index of the
  first dict per id is a `HashMap` (one entry per distinct id, beside dicts
  of kilobytes). A flat row repeating an id earlier in its batch is not
  even flattened on the worker (`Db::decode_batch_map_ids_at`).
- **Crate boundary.** `NativeBatch::result_ids` is `pub` but
  `#[doc(hidden)]`, as is the new `Db::decode_batch_map_ids_at`; neither
  is in the documented API.
- **Correctness.** Output hashed per call against 66dd299's wheel (sha256
  of the JSON text, of each JSON-lines and JSONL-writer stream, and of the
  `repr` of every dict, so key order counts): 118 cases, 0 differences.
  They cover the first 200k sorted NY and 200k synthetic VINs and a 90k
  mixed corpus (half NY, half synthetic, with wrong check digits, padded
  lowercase, short, long, non-ASCII and empty inputs, and 30k shuffled
  repeats), each with and without per-row years, full and flat, as one
  JSON call, JSON lines, the JSONL writer at two budgets, dicts in 10k-row
  (streamed), 5k-row (direct) and 100k-row calls, and JSON calls of 1, 7,
  8,191-8,193 and 65,535-65,537 rows. New tests: streamed full and flat
  JSON, JSON lines and the JSONL writer equal the direct path byte for byte
  on a 68,536-row corpus of serial siblings, cover VINs and messy input
  with per-row years (run at 1, 2 and 12 threads); repeated results in
  streamed Python dicts equal single decodes, in key order, share no dict
  or list (checked by `id`), and survive clearing every other result. That
  test fails if the copies share the flat lists or the element dicts.
- **Results.** `scripts/bench/api_compare.py`, 2M VINs, two alternating
  rounds against 66dd299 (ranges are the two rounds); peak RSS from the
  harness:

  | path | input | workers | VIN/s before → after | peak RSS GB before → after |
  |---|---|---:|---:|---:|
  | Rust full JSON | NY sorted | 1 | 158k → **538-544k** (3.4×) | 9.48 → 4.67 |
  | Rust full JSON | NY sorted | 8 | 463-466k → **1.70-1.73M** (3.7×) | 9.61-9.64 → 4.90 |
  | Rust full JSON | synthetic | 1 | 127-128k → 132k (+3%) | 9.42 → 8.78 |
  | Rust full JSON | synthetic | 8 | 329k → 628-631k (1.9×) | 9.76-9.78 → 9.00 |
  | Rust flat JSON | NY sorted | 1 | 345-346k → **1.64M** (4.7×) | 1.43 → 0.92 |
  | Rust flat JSON | NY sorted | 8 | 1.83M → **6.20-6.30M** (3.4×) | 1.53-1.57 → 1.34-1.39 |
  | Rust flat JSON | synthetic | 1 | 157-158k → 163-164k (+4%) | 1.77 → 1.71 |
  | Rust flat JSON | synthetic | 8 | 769-771k → 1.02M (+32%) | 1.83-1.87 → 1.82 |
  | Rust JSON lines (flat) | NY sorted | 1 | 344-346k → 1.63-1.70M | 1.42 → 0.92 |
  | Rust JSON lines (flat) | NY sorted | 8 | 1.82-1.83M → 6.16-6.25M | 1.53-1.57 → 1.37-1.40 |
  | Rust JSON lines (flat) | synthetic | 1 | 157-158k → 162k | 1.77 → 1.72 |
  | Rust JSON lines (flat) | synthetic | 8 | 770-772k → 1.01-1.04M | 1.83-1.89 → 1.80-1.90 |
  | Python `decode_batch_json` | NY sorted | 1 | 316-323k → 1.13-1.15M (3.5×) | 4.31 → 3.79 |
  | Python `decode_batch_json` | NY sorted | 8 | 1.21M → 2.34-2.38M (1.9×) | 4.35 → 3.90-3.92 |
  | Python `decode_batch_json` | synthetic | 1 | 142-143k → 145k | 5.53 → 5.50 |
  | Python `decode_batch_json` | synthetic | 8 | 503-509k → 589-592k (+16%) | 5.66-5.67 → 5.64 |
  | Python flat dicts | NY sorted | 1 | 210k → **469-470k** (2.2×) | 0.281 → 0.256 |
  | Python flat dicts | NY sorted | 8 | 216k → **504-507k** (2.3×) | 0.369 → 0.311-0.313 |
  | Python flat dicts | synthetic | 1 | 130-131k → 129-130k (−0.2%, −1.1%) | 0.336 → 0.337 |
  | Python flat dicts | synthetic | 8 | 167-168k → 165k (−1.6%, −0.8%) | 0.386 → 0.387 |
  | Python full dicts | NY sorted | 1 | 41-42k → 77k (1.9×) | 1.114 → 0.908 |
  | Python full dicts | NY sorted | 8 | 43-44k → 82-83k (1.9×) | 1.160 → 0.957-0.961 |
  | Python full dicts | synthetic | 1 | 33.0-33.5k → 33.4-33.5k | 1.024 → 1.025 |
  | Python full dicts | synthetic | 8 | 34.9-35.2k → 35.2-35.3k | 1.073 → 1.074 |

  The bare stream (`rust-native-discard`) is unchanged: NY 2.83-2.86M →
  2.80-2.86M (1 worker), 12.05-12.09M → 12.03-12.08M (8); synthetic
  289-295k → 290-291k, 1.85-1.91M → 1.90-1.91M. Python dict cells call
  `decode_batch` in 10k-row slices, so a vehicle is built once per slice.
- **Tried and dropped.**
  - *An exact-size copy per row* (encode into a scratch buffer, copy each
    row out): synthetic full JSON at one worker 3-5% slower than before
    (121k against 127k VIN/s, three pairs). One copy per batch is cheaper
    than one per row and than any spare capacity.
  - *Encoding straight into an allocation sized from the previous row or
    batch* (no copy): as fast as the batch copy, but synthetic full JSON
    peaked 0.5-0.8 GB higher (9.75-10.05 against 8.6-8.9 GB): the guessed
    room is touched memory once an allocator reuses pages.
  - *Placing rows in input order as batches arrive, then a parallel join*:
    flat JSON on synthetic peaked ~60 MB higher than writing each batch's
    rows into place and freeing its text (every batch text stayed alive
    until the end of the join).
  - *The same reuse in the `decode-batch --jsonl` writer*
    (`write_batch_jsonl_at`): a row repeating an id earlier in its batch
    copied that row's text. Identical bytes; the CLI cell on sorted NY ran
    2.8-3.1× faster at one worker (342-366k → 1.03-1.07M VIN/s, same RSS),
    but at eight workers it peaked 24-26 MB higher (266-268 → 291-292 MB;
    speed within the cell's noise), and a pure-Rust probe of the writer
    peaked 10-14 MB higher (375-383 → 387-392 MB) at 2.3× the speed.
    Without pooling the written buffers it was +50 MB: freeing them on the
    caller's thread while the workers seldom allocate leaves them held.
    Remembering ids across batches as well was 13% slower than within a
    batch alone on sorted input. Not shipped then: it trades memory for
    speed. Shipped on November 15 once that memory was accepted (below).

## November 14: wide columns decode each vehicle once and encode in parallel

- **Where the time went.** `decode_parquet_to_file` at 8 workers, 2M VINs,
  timed apart (temporary probe): sorted NY spent 2.84 s decoding and 1.84 s
  encoding, synthetic 2.63 s and 4.04 s. Encoding ran on the calling thread,
  one column after another, while the decoder pool idled; Snappy was 5-12%
  of it (1.75 s and 3.57 s uncompressed) and no column more than 7%. The
  wide Arrow path (`ArrowDecoder::decode_batch`, so Python's
  `decode_stream`) decoded every row although ~97% of sorted NY rows repeat
  a vehicle another row of their batch has.
- **Parallel encoding** ([parquet_io.rs](crates/ultravin/src/parquet_io.rs)
  `RowGroups`, behind `ParquetSink::write_all`, so `decode_parquet_to_file`,
  `decode-parquet` and `DecodeStream.to_parquet`). It does what
  `ArrowWriter::write`/`flush` do, splitting batches at the row-group limit
  the same way, but writes each batch's columns to their
  `ArrowColumnWriter`s on the decoder pool (decoding is not running then).
  Every column writer sees the writes it saw before, in the same order, so
  the file is byte-identical. Column `i` always runs on pool thread
  `i % threads` (`rayon::broadcast`): with work stealing, columns moved
  between threads and each thread's allocator kept its own high-water mark
  (+34-36 MiB peak RSS on synthetic at 8 workers; a dedicated pool of 8, 4
  or 2 encoders cost +125, +62 and +26 MiB, and 2 ran at 418k VIN/s).
  The peak live heap was the same in every variant (313 MiB, counted by a
  wrapping allocator), and so was macOS's physical footprint; `ru_maxrss`
  counts the allocator's spread. Pinned, synthetic at 8 workers peaked
  678-679 MiB against 674-676 at cd7874f, ~3% slower than stealing.
- **Each vehicle decoded once** ([arrow_io.rs](crates/ultravin/src/arrow_io.rs)
  `Repeats`). Before decoding, a batch of 2,048+ rows samples 16 runs of 16
  neighbouring rows and computes their result-cache keys (`result_cache::Keys`,
  the cache's own key, now shared with it; the VIN is sanitized as a decode
  would). Fewer than 8 of the 256 repeating an earlier sampled key, it
  decodes row by row exactly as before. Otherwise every row's key is
  computed (in parallel), rows are grouped by key, and if under 90% of the
  rows are distinct the first row of each group is decoded on the direct
  path. A group whose first row decoded clean (codes `[0]`, no corrected
  VIN, the results the cache stores) is equal but for `vin` in every row,
  as the cache relies on; any other group's rows are each decoded too.
  Rows with no key (bad check digit, unknown WMI, garbage, check-digit
  exceptions) are their own group. The columns are then gathered a run of
  rows at a time (neighbours mostly copy one vehicle): a primitive run is
  one fill, a text run one copy then doubling copies within the buffer, and
  a null run one bit range. The buffers are sized and allocated on the
  calling thread and filled on the pool: allocated on the pool's threads
  and freed on the caller's, they left each thread's allocator holding old
  batches (+25-30% peak RSS for Arrow at 8 workers).
  - Why not the native stream: it costs ~18% on input that never repeats
    (November 13). A per-batch decision on the direct path costs that input
    one 256-key sample per batch. Synthetic input never repeats in a
    sample; shuffled NY repeats in 13-15 of 256 rows although three
    quarters of a batch's rows repeat (two sampled rows match with the
    square of a vehicle's share), which is why the bar is 1 in 32, not 1 in 4.
  - Arrow `take` with one index per row was the first gather: NY sorted
    1.53M / 5.43M VIN/s at 1 / 8 workers with 876 MiB peak at 8; half of
    the time went to `take_bits` and per-value `memmove`. The run gather
    does 1.6-1.7M / 7.1-7.2M at 535-540 MiB.
- **Correctness.** Byte-identical files against cd7874f's `decode_files
  wide` (fixed 65,536-row batches): sorted NY 2M, sorted NY with a year on
  every third row, synthetic 2M, synthetic with years (each at 1, 8 and 12
  workers) and shuffled NY 2M (1 and 8). `decode_stream(...).to_parquet`
  with automatic batches, against cd7874f's wheel at a fixed clock: equal
  schema with metadata and equal rows read back for both year corpora and
  shuffled NY (row groups differ, as between two runs of cd7874f: adaptive
  batches are timed). Tests: the grouped decode equals the row-by-row one
  column for column on a mixed input (common VINs with 300 serial siblings,
  generated VINs, many of which decode with errors, cover VINs, wrong check
  digits, padded lowercase, short cuts, 3,000 VINs that share nothing,
  garbage, the repeating part again reversed, per-row years), with and
  without years, in four ranges, and the input is checked to exercise both
  copied and re-decoded groups; `decode_batch` equals the row-by-row decode
  in 2,500-, 4,096- and 9,000-row batches; only repeating batches take the
  grouped path; `RowGroups` writes `ArrowWriter`'s bytes for batches that
  fill, straddle and overrun row groups with flushes between, flat and with
  a nested column. Run at 1, 2 and 12 threads. Breaking the re-decode of
  unclean groups fails two of them.
- **Results.** `scripts/bench/api_compare.py`, 2M VINs, two alternating
  rounds against cd7874f (ranges are the rounds); CLI cells use automatic
  batches and the system clock:

  | path | input | workers | VIN/s before → after | peak RSS MiB before → after |
  |---|---|---:|---:|---:|
  | Rust `ArrowDecoder::decode_batch` ×65,536 | NY sorted | 1 | 132k → **1.60-1.69M** (12×) | 566-567 → 491-520 |
  | Rust `ArrowDecoder::decode_batch` ×65,536 | NY sorted | 8 | 764-774k → **7.07-7.23M** (9.3×) | 636-654 → 535-540 |
  | Rust `ArrowDecoder::decode_batch` ×65,536 | synthetic | 1 | 193-203k → 191-201k | 792 → 791 |
  | Rust `ArrowDecoder::decode_batch` ×65,536 | synthetic | 8 | 879-938k → 890-933k | 801-819 → 802-810 |
  | Rust `decode_parquet_to_file` | NY sorted | 1 | 117k → **636-676k** (5.6×) | 420-421 → 346-349 |
  | Rust `decode_parquet_to_file` | NY sorted | 8 | 448-449k → **2.90-2.99M** (6.6×) | 477-480 → 374-376 |
  | Rust `decode_parquet_to_file` | synthetic | 1 | 137-145k → 135-144k | 661-663 → 628 |
  | Rust `decode_parquet_to_file` | synthetic | 8 | 319-334k → **660-683k** (2.1×) | 671-683 → 679-684 |
  | Python `decode_stream` into pyarrow | NY sorted | 1 | 133-134k → **1.62-1.71M** (12×) | 286-291 → 291-308 |
  | Python `decode_stream` into pyarrow | NY sorted | 8 | 760-765k → **4.34-4.46M** (5.8×) | 361-364 → 341-369 |
  | Python `decode_stream` into pyarrow | synthetic | 1 | 192-204k → 194-206k | 395-410 → 380-399 |
  | Python `decode_stream` into pyarrow | synthetic | 8 | 888-889k → 882-897k | 416-428 → 432-435 |
  | CLI `decode-parquet` | NY sorted | 1 | 116-117k → **562-623k** (5.1×) | 259-267 → 229-232 |
  | CLI `decode-parquet` | NY sorted | 8 | 441k → **1.88-1.95M** (4.3×) | 299-301 → 283-286 |
  | CLI `decode-parquet` | synthetic | 1 | 122-127k → 120-124k | 379-384 → 368-371 |
  | CLI `decode-parquet` | synthetic | 8 | 286-295k → **549-560k** (1.9×) | 406 → 409 |

  The same 2M sorted NY VINs shuffled (one round; not part of the bar):

  | path | workers | VIN/s before → after | peak RSS MiB before → after |
  |---|---:|---:|---:|
  | Rust `ArrowDecoder::decode_batch` ×65,536 | 1 | 90k → 279k (3.1×) | 559 → 473 |
  | Rust `ArrowDecoder::decode_batch` ×65,536 | 8 | 554k → 1.53M (2.8×) | 596 → 500 |
  | Rust `decode_parquet_to_file` | 1 | 76k → 187k (2.5×) | 397 → 324 |
  | Rust `decode_parquet_to_file` | 8 | 288k → 994k (3.5×) | 434 → 373 |
  | Python `decode_stream` into pyarrow | 1 | 88k → 142k (1.6×) | 227 → **283** |
  | Python `decode_stream` into pyarrow | 8 | 541k → 839k (1.6×) | 312 → **345** |
  | CLI `decode-parquet` | 1 | 76k → 114k (1.5×) | 248 → **274** |
  | CLI `decode-parquet` | 8 | 270k → 607k (2.2×) | 296 → **305** |

  With automatic batches the tuner now finds that larger batches are faster
  on shuffled input (more of a batch repeats) and grows them from ~5k to
  ~19.5k rows, inside the same `batch_memory_mb` budget; that is the higher
  peak. On sorted NY the sizes barely move (~18.6k, probing ~22k instead of
  ~18.7k, as exact-size gathered columns fit more rows into the budget), and
  the Python cells' peak moves with them and with allocator spread: six
  more alternating pairs gave 286-291 → 273-287 MiB (NY, 1 worker) and
  414-444 → 413-427 MiB (synthetic, 8 workers). A Rust probe decoding sorted
  NY in fixed 8,192- to 32,768-row Arrow batches at one worker peaked within
  ±4 MiB of cd7874f; Python `decode_stream` at a fixed 65,536 rows peaked
  531 → 434 MiB. Synthetic Arrow at 8 workers, five more
  alternating pairs: 896-904k → 881-901k VIN/s (−0.8%), 808-810 → 807-811
  MiB. The bare stream (`rust-native-discard`, which now takes its key from
  `Keys`) is unchanged: NY 12.06-12.12M → 12.03-12.11M (8 workers),
  2.83M → 2.79-2.83M (1); synthetic 1.91M → 1.86-1.91M (8).
- **What is left.** At one worker sorted NY's Parquet output is bound by
  encoding (1.84 s of ~3.1 s for 2M rows): the writer interns every value
  of every row into its dictionaries, repeated or not, so repeats cannot
  make it cheaper without writing our own encoder. In the grouped decode
  the gather is ~45% of the time and the keys ~7%.

## November 14: Python dicts copy what other vehicles already built

- **Where the time went.** `decode_batch` builds dicts on one thread under
  the GIL; at 8 workers that thread is the ceiling. Sampled (macOS `sample`,
  synthetic 200k, 10k-row calls), its time on flat dicts went to SipHash
  lookups of attribute names in `FLAT_KEYS`, freeing the workers'
  `FlatResult` strings (~45 cross-thread frees per row), dict inserts and
  resizes, new value strings, and CPython's cyclic GC (sampling inflates
  the hashing: fixing it alone measured +8-9%). On full dicts it was the 9 stores and new values per element dict, GC
  (~28%: since 3.14 every dict is GC-tracked, even one holding only
  strings), and freeing.
- **What changed** ([lib.rs](crates/ultravin-py/src/lib.rs) `Memo`,
  `FlatText`). Each batch call keeps a memo of dicts it has built and not
  yet returned; a single `decode()` does not use it.
  - *Full:* an element dict equal to one built earlier in the call (same
    element id, value, attribute id, source, pattern, schema, keys,
    created-on, WMI id, QC flag; text compared by address first) is a
    `dict.copy()` of it instead of a template copy and nine stores. The key
    hashes borrowed database text by address and owned text by content;
    every hit is checked field by field, so a collision only costs a
    rebuild.
  - *Flat:* an `attributes` dict whose names (by address: `'static`
    database text) and order match an earlier one is a copy of it, already
    sized, with only the values that differ stored again (a value equal to
    the earlier dict's keeps its `str`).
  - *Both:* a result dict starts as a copy of the call's first, so it is
    sized and ordered before its eight stores.
  - *Flat rows* are built on the worker as one text buffer plus spans
    (`FlatText`, from the new hidden `Db::flatten_map`, which `Db::flatten`
    now uses too) instead of a `FlatResult` of ~45 `String`s: the
    dict-building thread frees two or three allocations per row. An
    experiment that leaked the rows instead of freeing them bounded this at
    +24% on synthetic flat at 8 workers; it measured +16% there and +9% at
    1 worker, where the worker itself now allocates less.
  - `FLAT_KEYS` hashes with FxHash: +8-9% on synthetic flat by itself.
  - Copies are always new dicts and lists; only `str`, `int`, `bool` and
    `None` are ever shared between results. The memo holds one reference
    per distinct shape or element and dies with the call, so it is bounded
    by that call's output; nothing new is process-wide.
- **Correctness.** sha256 of a typed `repr` (every value with its type
  name, in key order) of every dict, against 1a72a29's wheel: 90 hashes, 0
  differences. They cover the first 200k sorted NY and 200k synthetic VINs
  and a 90k mixed corpus (half NY, half synthetic, wrong check digits,
  padded lowercase, short, long, non-ASCII and empty inputs, 30k shuffled
  repeats), each with and without per-row years, full and flat, in 10k-row
  calls, plus 5k-, 1,000- and 10-row calls on the mixed corpus, 100k-row
  flat calls, calls of 1, 2, 7 and 8,191-8,193 rows, 3,000 single
  `decode()`s per corpus, and flat JSON, JSON lines and the JSONL writer
  (which go through the reworked `Db::flatten`). New test: 4,000- (direct)
  and 8,192-row (streamed) calls of generated VINs that share names and
  elements but few results equal single decodes by `repr`, share no dict or
  list by `id`, survive clearing every other result, and a later call is
  unaffected. Handing out a remembered element dict instead of a copy fails
  it (and the older repeated-results test) on the `id` check; sharing an
  attributes dict or a list fails it on the values.
- **Results.** `scripts/bench/api_compare.py`, 200k-VIN cells in 10k-row
  calls, two alternating rounds against 1a72a29 (ranges are the rounds):

  | path | input | workers | VIN/s before → after | peak RSS MiB before → after |
  |---|---|---:|---:|---:|
  | Python flat dicts | NY sorted | 1 | 460-473k → **528-533k** (+14%) | 256-257 → 252-253 |
  | Python flat dicts | NY sorted | 8 | 505-509k → **588-593k** (+16%) | 311-313 → 301-303 |
  | Python flat dicts | synthetic | 1 | 129-130k → **153k** (+18%) | 337 → 328-329 |
  | Python flat dicts | synthetic | 8 | 164-165k → **234-236k** (+43%) | 386-387 → 376-377 |
  | Python full dicts | NY sorted | 1 | 76.8-78.0k → **84.3-85.4k** (+10%) | 908 → 881 |
  | Python full dicts | NY sorted | 8 | 77.1-77.2k → **83.2-84.1k** (+8%) | 960-961 → 933-934 |
  | Python full dicts | synthetic | 1 | 32.7-33.2k → **43.4k** (+32%) | 1,025 → 988 |
  | Python full dicts | synthetic | 8 | 34.6k → **45.3-45.5k** (+31%) | 1,074-1,075 → 1,020-1,021 |

  One 50k-row call of synthetic VINs (where the memo is largest), two
  pairs: full 39.7-40.1k → 53.4-53.9k VIN/s peaking at 2,010 → 1,924 MiB;
  flat 160k → 196-199k at 427 → 405 MiB. Shared values outweigh the memo.

  Small calls, best-of-7 medians, µs per call, 8 workers, two alternating
  runs (synthetic VINs; sorted NY in parentheses):

  | call | synthetic before → after | sorted NY before → after |
  |---|---:|---:|
  | `decode` flat | 6.82-7.19 → 6.41-6.79 | 6.38-6.41 → 5.84-5.92 |
  | `decode_batch` ×1 flat | 7.01-7.38 → 6.77-7.21 | 6.58-6.62 → 6.01-6.09 |
  | `decode_batch` ×10 flat | 117-124 → 112-113 | 109-110 → 91 |
  | `decode_batch` ×1,000 flat | 4,810-5,032 → 3,637-3,667 | 4,157-4,199 → 2,201-2,229 |
  | `decode` full | 16.9-18.9 → 17.3-17.7 | 15.5-16.2 → 14.9-15.5 |
  | `decode_batch` ×1 full | 16.7-18.6 → 17.4-17.7 | 15.6-16.0 → 14.7-15.3 |
  | `decode_batch` ×10 full | 230-237 → 199-204 | 222-231 → 168-169 |
  | `decode_batch` ×1,000 full | 22,866-24,596 → 17,719-18,281 | 22,501-22,638 → 13,864-13,970 |

  (Three runs for synthetic, two for NY.)

  The Rust flat paths, which now build `FlatResult` through
  `Db::flatten_map`, two alternating rounds:

  `rust-batch-flat-read`, `rust-json-flat` and `rust-jsonl-flat` at 1 and 8
  workers on both inputs are within ±2% and their noise; synthetic
  `decode_batch_flat_at` at 8 workers is bimodal there (280-312k on either
  side), and four more pairs gave 287-312k → 294-312k. Peak RSS unchanged.

- **Tried and dropped.**
  - *Sharing value strings across a call* (a map from content hash to the
    `str`, checked against the text): no faster on synthetic flat (191-195k
    against 196-197k VIN/s). Hashing and probing a ~47k-entry map costs what
    allocating a short `str` does. Only the template's equal values are
    shared now, which needs no map.
  - *`PyGC_Disable` while a batch's dicts are built*: flat unchanged, full
    2% slower over three pairs (34.9-35.1k against 35.7-36.0k VIN/s): the
    deferred collection does the same work at once.
  - *Untracking element dicts* (`PyObject_GC_UnTrack`; they hold only
    immutable values) was not tried, though GC is about a quarter of the
    full path: from 3.14 CPython never re-tracks an untracked dict (checked
    on 3.14 and 3.15; 3.13 does), so a caller who stored a container in
    one could leak a cycle, and `gc.is_tracked` would change.

## November 15: the JSONL writer writes each vehicle once per batch

- **Bottleneck.** `decode-batch --jsonl` (`Db::write_batch_jsonl_at`)
  still encoded every row, though ~97% of sorted NY rows share a cached
  result: 338-360k VIN/s at one worker, against 1.6M for the in-memory
  JSON lines of the same rows.
- **Mechanism** ([json.rs](crates/ultravin/src/json.rs) `lines_into`,
  [jsonl_write.rs](crates/ultravin/src/jsonl_write.rs)). The experiment
  dropped on November 14, rebuilt on the batch JSON reuse: a row whose
  result id appeared earlier in its batch is `{"vin":`, its own quoted
  `vin`, then the earlier row's line after its `vin`, copied within the
  batch's buffer (a 64-slot direct-mapped table of id, start and end).
  Ids are not remembered across batches (13% slower on sorted input on
  November 14). Written buffers go back to a per-call pool for the
  workers; one over 16 MiB is freed.
- **Accepted cost.** About 25 MiB more peak RSS at 8 workers on sorted
  NY, for ~3× at one worker; never-repeating input is unchanged.
- **Correctness.** The streamed-JSON test (direct path against JSON,
  JSON lines and the writer, full and flat, per-row years, at 1, 2 and 12
  threads) covers it; writing the shared text one byte short fails it at 1
  and 12 threads. CLI stdout sha256, stderr and exit code against
  6a557a9's wheel at 1 and 8 workers: 29 cases each, 0 differences.
  They cover sorted NY 2M, synthetic 2M, full on 200k of each, a 180k
  mixed corpus (wrong check digits, padded lowercase, short, long,
  non-ASCII and empty lines, 35% `VIN,year` lines, 60k shuffled repeats)
  flat and full, from a file and stdin, with `\r\n`/`\r`/`\n` endings,
  `-u`, `--batch-size 5000`, budgets of 1 and 64 MiB, and a bad year or
  invalid UTF-8 line three quarters through (the same 131,072 rows, then
  the same message and exit code 2).
- **Results.** `scripts/bench/api_compare.py --cells cli-decode-batch`,
  2M VINs, alternating against 6a557a9's wheel: two rounds for every
  cell, three more 10-second ones for sorted NY at 4 and 8 workers
  (ranges are the rounds; RSS is the harness's peak over each cell's
  passes):

  | input | workers | VIN/s before → after | peak RSS MiB before → after |
  |---|---:|---:|---:|
  | NY sorted | 1 | 353-360k → **966k-1.05M** (2.8×) | 219-221 → 219 |
  | NY sorted | 4 | 1.04-1.13M → 0.99-1.48M (four of five 1.24M+) | 245-251 → 264-271 |
  | NY sorted | 8 | 1.19-1.54M → 1.14-1.43M | 262-269 → 287-299 |
  | synthetic | 1 | 129-130k → 130-132k | 273 → 271-272 |
  | synthetic | 4 | 446-447k → 449k | 296 → 294-298 |
  | synthetic | 8 | 753-755k → 753-757k | 326 → 324 |

  At 8 workers sorted NY is held by the calling thread (`write` under the
  GIL, ~3 GB/s of lines), and both sides swing ±15% between rounds. Six
  alternating single runs at 8 workers (`time -l`): sorted NY 261-268 →
  285-295 MiB, synthetic 325-327 → 325-328 MiB.

## November 28: by-output sweep across Arrow, Parquet, JSON, CLI, and Python

- **Bottlenecks.** Profiling every cell in `README.md#by-output` on the full
  11,926,226 sorted New York VINs (macOS `sample`) surfaced six distinct
  hotspots across the output paths:
  1. `Db::wmi_key_depth` rescanned the 1.67M-row pattern table across every
     shared schema on WMI misses (~35% of `rust-arrow`, #1 frame in
     `py-dicts-flat`), and `result_cache::Keys::key` ran a branchy character
     loop + 8.7 KB table per VIN.
  2. Columnar gather (`arrow_io::Runs::gather`) allocated separate buffers for
     ~90 all-null columns per batch, indexed `offsets[s]` indirectly across
     every run to sum byte lengths, used `BooleanBufferBuilder::append_n` even
     for sparse null runs, and underutilized 8 cores when deduped distinct VINs
     were split into fixed 256-row chunks (`ids::decode_chunks_at`).
  3. Parquet writers (`parquet_io.rs`) left dictionary encoding enabled on the
     all-distinct `vin` column in `ParquetSink::open`, computed per-page
     min/max statistics (`EnabledStatistics::Page`, burning hundreds of
     `memcmp` samples per batch), used two barriers per row group, and pinned
     columns by raw `i % threads` rather than balancing active vs all-null
     columns.
  4. Flat JSON (`json.rs`) built an intermediate `FlatResult` and called
     `serde_json` per unique vehicle, and `Rows::join` cloned one
     `Arc<Vec<u8>>` per row; CLI JSONL (`cli.rs`) created a fresh result cache
     per 65k chunk and used a tiny default `BufReader`.
  5. Rust batch APIs (`lib.rs`) copied decoded outputs into a reorder buffer
     instead of writing directly into final input-order slots, and sorted
     already-sorted inputs.
  6. Python bindings (`ultravin-py/src/lib.rs`) allocated one Rust `String` per
     input VIN under the GIL, scanned every flat attributes dict via
     `PyDict_Next` + `isinstance(PyList)` on repeat copies, round-tripped full
     element lists through a Rust `Vec`, and repeated TLS lookups for interned
     keys.
- **Mechanisms.**
  - **Key depth & cache key** ([db.rs](crates/ultravin/src/db.rs),
    [result_cache.rs](crates/ultravin/src/result_cache.rs)): per-schema
    `OnceLock<Box<[AtomicU8]>>` cache in `Db::wmi_key_depth` (deduplicating
    consecutive keys and short-circuiting at 17); 256-byte branchless
    `KEY_TRANSLIT` table in `Keys::key`.
  - **Arrow & columnar decode** ([arrow_io.rs](crates/ultravin/src/arrow_io.rs),
    [ids.rs](crates/ultravin/src/ids.rs)): dynamic chunk sizing
    `inputs.len().div_ceil(workers * 4).clamp(32, 256)` in `decode_chunks_at`;
    shared zero buffers (`NullTemplates`) for all-null columns; per-decoded-row
    `counts` vector for sequential SIMD byte-length summation; direct
    `spare_capacity_mut()` linear offset fill, `ptr::copy_nonoverlapping`
    doubling byte fill (plus `write_bytes` for 1-byte values), constant-column
    fast paths for strings and primitives, and a zeroed validity bitmap helper
    (`set_bits`) that skips null runs; zero-copy `DataType::Utf8` passthrough
    and `BatchKeys::key` clean-ASCII fast path; deduplicated shared buffer
    pointers in `batch_working_bytes`.
  - **Parquet** ([parquet_io.rs](crates/ultravin/src/parquet_io.rs)): disabled
    dictionary encoding on column 0 (`vin`) in `ParquetSink::open`; switched
    from `EnabledStatistics::Page` to `EnabledStatistics::Chunk` (keeping
    row-group min/max statistics for predicate pushdown while dropping per-page
    `memcmp`); fused single-barrier `write_single_row_group` with deterministic
    active/null column load balancing (`by_column_balanced`); raised adaptive
    `reader_batch_size` to `65_536`; shared a 2,048-entry capped
    `result_cache::Table` across `compact_chunks`.
  - **JSON, JSONL, CLI** ([json.rs](crates/ultravin/src/json.rs),
    [jsonl_write.rs](crates/ultravin/src/jsonl_write.rs),
    [cli.rs](crates/ultravin/src/cli.rs)): direct flat JSON encoder
    (`encode_flat_into` + stack integer formatters, zero `FlatResult` or
    `serde_json`); `Arc`-free `BatchRows` + direct `ptr::copy_nonoverlapping`
    join; shared 2,048-entry capped `result_cache::Table` across CLI JSONL
    chunks, 1 MiB `BufReader`, and zero-copy ASCII line fast path in
    `Rows::chunk`.
  - **Rust batch & stream** ([lib.rs](crates/ultravin/src/lib.rs),
    [native_stream.rs](crates/ultravin/src/native_stream.rs)): panic-safe
    `DirectOut<T>` writing directly into input-order slots; `locality_order`
    skips allocation/sort when input is already sorted; internal `&[&str]`
    slice entry points for `ultravin-py`.
  - **Python bindings** ([crates/ultravin-py/src/lib.rs](crates/ultravin-py/src/lib.rs)):
    contiguous `PyVins` extraction (borrowing `PyList`/`PyTuple` items via
    `PyList_GetItem`/`PyTuple_GetItem`, retaining clean input `Py<PyString>` to
    reuse via `Py_INCREF`); pre-sized output `PyList` populated directly via
    `PyList_SetItem`; `FxMap`-stored `FlatTemplate`/`FullTemplate` (storing
    multi-valued `(key, list)` pairs so repeat copies skip `PyDict_Next`
    scans); per-batch `BatchKeys` eliminating per-VIN TLS intern lookups;
    fast `[0]` error-code list construction; shared `STATIC_STRS` metadata.
- **Benchmark harness.** Updated `api_compare` to run single-pass time-bounded
  60-second runs over the full 11,926,226-VIN `ny-sorted` corpus (removing the
  2M slice and 200k Python dict cap) so fast paths finish the full corpus and
  slow paths stop cleanly between chunks at 60 seconds.
- **Correctness.** All 300 Rust tests (including flat JSON byte-for-byte
  `serde_json` parity, `set_bits` vs `BooleanBufferBuilder`,
  `fill_repeated_bytes`, and `Repeats` equivalence) and 1,050 Python tests pass
  (`make lint typecheck rust test`), plus exact per-cell output checksums match
  across 1, 4, and 8 workers and against the pre-change baseline.
- **Results (same-host paired 5s `ny-sorted` baseline → Round 2, plus final 60s
  run in `scripts/bench/api_compare_2026_11_28.json`).**

  | cell | 1c baseline → Round 2 | 8c baseline → Round 2 | 8c 60s final (peak RSS) |
  |---|---:|---:|---:|
  | `cli-decode-compact` | 1,686k → **2,185k** (+30%) | 3,834k → **8,235k** (+115%) | **8,158,552** (0.7 GB) |
  | `rust-arrow` | 1,209k → **1,802k** (+49%) | 3,235k → **7,137k** (+121%) | **7,385,574** (1.6 GB) |
  | `rust-json-flat` | 1,205k → **1,637k** (+36%) | 3,073k → **6,333k** (+106%) | **6,317,137** (2.4 GB) |
  | `py-stream-arrow` | 1,145k → **1,888k** (+65%) | 2,062k → **4,990k** (+142%) | **4,871,476** (0.4 GB) |
  | `cli-decode-parquet` | 512k → **628k** (+23%) | 951k → **2,086k** (+119%) | **2,005,285** (0.4 GB) |
  | `py-json-flat` | 710k → **1,038k** (+46%) | 1,127k → **1,742k** (+55%) | **1,744,895** (11.4 GB) |
  | `rust-json-full` | 435k → **521k** (+20%) | 981k → **1,499k** (+53%) | **1,635,001** (7.3 GB) |
  | `cli-decode-batch` | 384k → **830k** (+116%) | 283k → **881k** (+211%) | **1,177,865** (0.4 GB) |
  | `py-dicts-flat` | 352k → **784k** (+123%) | 566k → **1,036k** (+83%) | **994,541** (1.4 GB) |
  | `rust-batch-flat-read` | 434k → **526k** (+21%) | 1,004k → **1,043k** (+4%) | **947,395** (2.0 GB) |
  | `rust-native-read` | 474k → **679k** (+43%) | 778k → **784k** (+1%) | **759,260** (1.2 GB) |
  | `rust-batch-full-read` | 510k → **594k** (+16%) | 722k → **737k** (+2%) | **693,453** (2.1 GB) |
  | `py-dicts-full` | 69.8k → **97.3k** (+39%) | 87.9k → **94.6k** (+8%) | **104,914** (2.1 GB) |

  Never-repeating 2M `synthetic` regression check (8c): `rust-json-flat`
  1.22M, `cli-decode-compact` 964k, `cli-decode-batch` 891k, `rust-arrow`
  836k, `py-stream-arrow` 736k, `py-json-flat` 592k, `cli-decode-parquet`
  540k, `py-dicts-flat` 243k VIN/s (zero regressions).

## November 29: eliminate pattern-lookup contention, lazy Arrow builders, parallel concat, and async Parquet writes

- **Bottlenecks.** Re-profiling the November 28 release binaries with macOS
  `sample` at 8 workers exposed four remaining hotspots:
  1. `Db::schema_key_depth` still burned 1,489 samples (~50% of worker CPU) in
     `cli-decode-compact` and 538 samples (#1 frame) in `rust-arrow`: bare
     `AtomicU8` caches let all 8 workers race on cold WMIs/schemas, and
     disassembly of `schema_key_depth` showed its remaining 513 samples were
     100% inside `patterns_for`'s two 21-step binary searches across the 67 MiB
     `pattern` table (random cache misses + 8-thread macOS soft page-fault
     contention).
  2. `arrow_io::ArrowColumn` eagerly allocated builders for all ~140 columns in
     every worker chunk (~90 all-null columns allocated, null-filled, finished,
     and concatenated single-threaded in `decode_rows` only to be discarded),
     and `Runs::strings` still checked capacity per run.
  3. `ParquetSink::write_all` wrote compressed row groups to disk synchronously
     between parallel decode/encode passes, and `ParquetChunkIter` computed
     `batch_working_bytes` twice per batch.
  4. `json::join` allocated and prefix-summed a 200k-element per-row offset
     array single-threaded even when batches already tiled `0..rows`
     contiguously, `result_cache::Worker::store` issued redundant
     `ArcSwapOption::store` calls on concurrent cold misses, and `Db::flatten`
     built an intermediate `Vec<(&str, Flat<String>)>` before copying to
     `Vec<(&str, FlatValue)>`.
- **Mechanisms.**
  - **Pattern range index & `OnceLock` key depths** ([db.rs](crates/ultravin/src/db.rs),
    [result_cache.rs](crates/ultravin/src/result_cache.rs)): replaced
    `wmi_key_depths` / `schema_key_depths` `AtomicU8` slots with `OnceLock<u8>`
    (plus an orphan-schema cache and 64-slot `seen` table); replaced
    `slice_eq`'s second `partition_point` with exponential upper-bound search;
    added a lazily-triggered O(1) `pattern_ranges` `RowIndex` built once after
    64 `patterns_for` calls (zero overhead on cold single-VIN decodes); skipped
    redundant `ArcSwapOption::store` in `Worker::store` when a concurrent
    worker already stored the same key.
  - **Lazy Arrow builders & parallel `decode_rows`** ([arrow_io.rs](crates/ultravin/src/arrow_io.rs)):
    made `ArrowColumn` start as `Empty` until its first non-null value; served
    all-null columns directly via `NullTemplates` in `decode_rows` and
    `ResultColumns::finish`; parallelized active-column `finish` + `concat` in
    `decode_rows`; sorted `Runs::gather` active columns widest-first; wrote
    `Runs::strings` directly into pre-reserved buffers.
  - **Pipelined Parquet file writes & direct text chunks** ([parquet_io.rs](crates/ultravin/src/parquet_io.rs)):
    removed duplicate `batch_working_bytes`; flushed compressed row groups
    (`mpsc::sync_channel(1)` of `Vec<ArrowColumnChunk>`) on a scoped
    background thread in `ParquetSink::write_all`; built `TextLines::next`
    directly with `StringArray::new_unchecked`.
  - **Contiguous JSON join & direct `Db::flatten`** ([json.rs](crates/ultravin/src/json.rs),
    [lib.rs](crates/ultravin/src/lib.rs)): fused `{"vin":` + quoted VIN in
    `Vin::Short` with 8-byte SWAR checking; added an O(num_batches) contiguous
    fast path in `json::join`; built `FlatResult::attributes` in a single pass.
  - **Python JSON fast decoders & GIL-batching cleanup**
    ([json.rs](crates/ultravin/src/json.rs),
    [crates/ultravin-py/src/lib.rs](crates/ultravin-py/src/lib.rs),
    [api_compare.py](scripts/bench/api_compare.py)):
    classified deduplicated batch JSON texts as ASCII / Latin-1 / UTF-8
    (`JsonEncoding`) and routed ASCII/Latin-1 batches straight to
    `PyUnicode_DecodeASCII` / `PyUnicode_DecodeLatin1` (2.3× faster than
    `PyUnicode_FromStringAndSize` on ASCII/Latin-1 chunks, lifting
    `py-json-flat` 8c from 1.52M to 1.74M VIN/s with clean 1 → 4 → 8 scaling);
    hoisted `OwnedBatchKeys` out of the per-64-row loop, eliminated 11.5M
    cross-thread repeat VIN `String` clones (`FlatRow::RepeatClean`), and
    collected moderate flat batches (`<= 65,536`) in one GIL-released pass to
    stop 8-worker GIL lock-stepping (`py-dicts-flat` now scales cleanly to
    968k VIN/s at 8c); cleaned up per-cell temp outputs immediately in
    `api_compare.py` so 28.2 GB JSONL stdout files no longer linger and
    exhaust NVMe SLC cache (`cli-decode-batch` 8c recovered from 574k to
    1.19M VIN/s).
- **Tried and dropped.** A per-batch 64-slot `FlatResult` template cache in
  `decode_batch_flat_at` slowed 8-core `rust-batch-flat-read` by ~7% because
  storing the template cloned all ~45 heap `String`s an extra time on every
  distinct vehicle; keeping only the single-pass `Db::flatten` was faster.
- **Correctness.** All 315 Rust tests (including byte-for-byte `RowGroups` vs
  `ArrowWriter` parity) and 1,050 Python tests pass, and all per-cell checksums
  match across 1, 4, and 8 cores and against `api_compare_2026_11_28.json`.
- **Results (`api_compare_2026_11_28.json` → `api_compare_2026_11_29.json` 60s
  runs on 11.9M `ny-sorted`, plus 2M `synthetic` 8c comparison).**

  | cell | ny-sorted 8c (Nov 28 → Nov 29) | ny-sorted 1c (Nov 28 → Nov 29) | synthetic 8c (Nov 28 → Nov 29) |
  |---|---:|---:|---:|
  | `rust-arrow` | 7,386k → **8,474k** (+15%) | 1,906k → **1,994k** (+5%) | 836k → **1,176k** (+41%) |
  | `rust-parquet` | 2,954k → **3,196k** (+8%) | 669k → **677k** (+1%) | 596k → **782k** (+31%) |
  | `py-stream-arrow` | 4,871k → **5,218k** (+7%, 5.74M warm) | 1,953k → **2,003k** (+3%) | 736k → **946k** (+29%) |
  | `cli-decode-parquet` | 2,005k → **2,206k** (+10%, 2.34M warm) | 628k → **650k** (+3%) | 540k → **691k** (+28%) |
  | `rust-json-flat` | 6,317k → **6,489k** (+3%) | 1,768k → **1,801k** (+2%) | 1,224k → 1,203k |
  | `cli-decode-compact` | 8,159k → 7,656k (8.25M warm) | 2,196k → **2,237k** (+2%) | 964k → **1,034k** (+7%) |
  | `py-json-flat` | 1,745k → 1,524k (1.72M warm) | 1,024k → 1,027k | 592k → **661k** (+12%) |
  | `rust-native-discard` | 8,792k → **9,070k** (+3%) | 2,512k → **2,575k** (+3%) | 1,616k → 1,617k |

## December 27–28: SIMD kernels, regex-free error charsets, Arrow/JSON/cache-key/matcher/projection optimizations

Four rounds stacked on `a268886`, each validated with `make check`,
`make coverage`, `make answerkey-verify` (1,821,719 frozen answers), and
interleaved ABBAAB paired benchmarks (3 pairs per cell on 11.9M `ny-sorted` and
2M `synthetic`):

1. **`b927965` — cross-platform pure-Rust SIMD kernels** (`crates/ultravin/src/simd.rs`):
   NEON / SSE2+SSSE3+AVX2 / scalar kernels for VIN check-digit validation,
   matcher newline masks, JSON escaping/ASCII classification, and Arrow gather
   byte tiling & linear offset fills. All 12 ABBAAB cells improved (+0.5% to +6.0%).
2. **`72c5b90` — regex-free error charset parsing** (`crates/ultravin/src/errors.rs`):
   replaced runtime `regex::Regex::new` compilation and `BTreeSet<String>`
   allocation in `build_charset` / `valid_chars_in_regex` with direct bracket
   range bitmask parsing. Eliminated `regex_automata` from hot profiles (+3.3%
   to +33.7% across cells).
3. **`2d5f268` — Arrow defaults, in-place scrubbing, shared drop, ASCII error path**:
   reused chunk-local `DecodeWorkspace` and read prebuilt `default_records()`
   directly in `ids.rs::decode_chunks_at` (skipping `materialize_defaults()` and
   double scrubbing), added `SharedElements` fast drop on cache eviction, added
   `#[cold] scrub_owned` + `scrub_value_in_place`, and added an ASCII fast path
   in `VinChars::new` (+5.3% to +22.9% on Arrow, 12/12 ABBAAB cells positive).
4. **`052668c` — Arrow gather, cache keys, matcher, flat JSON, and projection**:
   - Inline `simd::copy_short_nonoverlapping` (<= 32 bytes), `RawStringColumn`
     (pre-sized bytes, lazy zeroed null bitmap, `fill_linear_offsets` for gaps),
     and fused validity-bitmap writes in `Runs::strings`.
   - `Db::wmi_has_vinexception_17` 3-byte prefix `IntSet` packed into bit `0x80`
     of `result_cache::Keys::depths`, 1-slot `last_wmi` memo, and branchless
     8-byte SWAR serial masking directly into `Key([w0, w1, w2])`.
   - Compact `PatternIndex::positions` (`Box<[(u8, u8)]>`) and
     `LiteralTable::slots` (`Box<[(u32, u16, u16)]>`), inline `<= 4` hit pushes,
     and conditional `matched_patterns` sorting.
   - Pre-escaped `ElementJson::flat_not_applicable`, single-reserve `json::string`,
     and move-instead-of-clone in `json::Rows::of` when slack is low.
   - SoA `DefaultGroup` and stack rank-bitmap iteration directly inside
     `project_into` (skipping `ProjectionOrderScratch` TLS on non-repeating VINs).
   - 12/12 ABBAAB cells improved over `2d5f268` (+1.1% to +15.1%); cumulative
     throughput vs `a268886` rose **+15.9% to +56.2%**.

- **Rejected after ABBAAB benchmarking (reverted):**
  - `result_cache::Worker::last` (`Arc<Entry>` cache): **-11.2%** on 8-core
    `ny-11.9m native-discard` due to `Arc` refcount cache-line bouncing across
    8 cores (breaking `arc_swap`'s zero-shared-write hit path).
  - `impl Drop for Elements`, `ElementIndex` `[u16; 256]`, `simd::has_line_control`
    `<16B` branch, `PatternScan` extra `raw_hits` copy, element-196 `.rev().find`,
    and `project_into` `reserve`: **-1.1% to -3.1%** on cache-hit/short-string paths.
- **Full suite (`headline_2026_12_28.json`, `api_compare_2026_12_28.json`):**
  disk-to-disk `cli-decode-compact` reached **10,771,473 VIN/s** sorted (8c,
  +29.0% vs Nov 29) and **1,389,142 VIN/s** random (8c, +11.5%); `rust-arrow`
  8c jumped to **11,808,893 VIN/s** (+62.5%); `rust-json-flat` 8c reached
  **8,021,031 VIN/s** (+42.9%); `rust-native-discard` 8c reached
  **13,116,447 VIN/s** (+45.2%).

## Experiments we rejected or replaced

Keeping these failures is part of preserving the performance work. A compatible
rewrite with no established end-to-end benefit did not qualify for retention.

| Experiment | Outcome and lesson |
|---|---|
| Disable correction/error machinery | Earlier ablation gained about 1.20× but changed attributes for 0.8% of VINs because errors affect year selection. Reuse its work; do not omit it. |
| Disable the ambiguous fourth year pass | Earlier ablation gained about 1.42× but changed model year for 13.3% of VINs. September pruning instead requires a strict proof that a particular pass cannot win. |
| Intern all value/attribute-ID/source Python strings | Earlier experiment gained only 2–3% and was reverted; dictionary stores remained the dominant cost. September's fixed source labels and copied layouts are narrower changes with separate measurements. |
| Force contiguous WMI-sorted worker chunks | Lost load balance: the August experiment recorded about 79k versus 86k VIN/s. Sorting for locality was retained without forcing those worker boundaries. |
| Reuse truncated warning buffers | No useful gain; long malformed inputs left oversized allocations retained. Keep bounded copies instead. |
| Typed Arrow chunks alone | Increased peak memory. Retained only as part of the direct-builder implementation that eliminated other intermediate storage. |
| Deduplicate error keys with a per-pass hash set | Slower than streaming the keys through the existing checks. |
| Choose rare-literal pattern buckets | Slower than the simpler required-literal index. More selective indexing was not automatically cheaper overall. |
| Decimal parser and checked-integer arithmetic rewrite | Passed compatibility cases but established no end-to-end speedup; not retained. |
| Extra VIN buffers, stack correction prefixes, bounded conversion-source writers, early conversion filters | No useful measured improvement in the combined candidate; not retained. |
| Build all lookup/WMI indexes at first use | Startup regressed. Replaced with lazy per-table and per-prefix initialization. |
| Inline schema maps with hash-map overflow | Final isolated experiment slowed single-core throughput 0.46% and four-worker throughput 0.76%; simpler maps remain. |
| Compact per-schema pattern rows (September 25) | Copying each row's id, element, date and text spans into the lazy index kept hits out of the pattern table but added instructions and gained nothing on shuffled input. |
| Bracket-key position masks for the unused-position check (September 25) | No instruction change: the regex-backed bracket keys are not where that check spends its time. |
| Drop recycled elements as they are overwritten (September 25) | Cost 2.6k more instructions per VIN than dropping them in one pass. |
| O(1) indexes for engine-model and vehicle-spec joins (September 25) | About 1%, below the bar for the extra indexes. |
| Warm upcoming batch rows to overlap cache misses (November 11) | Lookahead of 1-8 rows and staged passes across the batch, with real loads down the WMI, schema and pattern-index chain. Warming cost as many cycles (0.5-0.8k per VIN, mostly the lookups needed to find the index) as the misses it hid; pattern-index misses are only about a sixth of the ~6k-cycle shuffled penalty. Best variant: +0.3% cycles at one worker, -1.6% at four, +5% on sorted input. |
| Memoize results by structure instead of by VIN (November 11, measured, not built) | The headline corpus fills descriptor positions at random, so choices multiply. Over 20M VINs a result keyed by positions 1-8, 10, 11 or by the set of matched patterns repeats only 22-26% of the time late in the run. Splitting off independent per-pattern records, keyed by pattern and WMI row (exact, 0 mismatches in 5M), leaves a remainder that still misses 35% on regular WMIs and 12% on small-volume ones and needs 4.4 GB at 5M VINs. Only the WMI-and-year context (99.6%) and single output records repeat. Input with repeated descriptors, such as a real fleet, is a different case and was not measured. |
| Batch JSON handed over as one string per stream batch (November 13) | The caller appended each batch as it arrived, so the text stayed in input order only without the global locality sort, and the growing output was copied again on every doubling: −34% at twelve workers on never-repeating input. One string per row and one exact-size join replaced it. |
| Flat batch calls of 8,192-65,535 VINs on the native stream (November 13) | Handing every row's owned values back in input order cost ~1 µs a row on the calling thread: 10,000-50,000-VIN calls ran 1-20% slower than decoding directly at twelve workers. They decode directly; flat calls stream from 65,536 VINs. |
| Native stream workers on threads spawned per call (November 13) | Results that outlive the call were freed into the abandoned allocator heaps of exited threads, so each call faulted in fresh pages: −16% for a one-worker batch call. Workers now run on the decoder pool. |
| Columnar output on the native stream (November 13) | Identical output and 1.6-4.7× on repeating input, but never-repeating input lost 3-22% at twelve workers at every call size (the stream's coordination and cache probes cost ~18% before any conversion) and 12% for all columns at one worker. A size threshold cannot tell repeating input from not; the columnar path keeps its own driver. Replaced by a per-batch sample on the direct path (November 14). |
| Parquet columns encoded on rayon's work-stealing pool, or on a dedicated encoder pool (November 14) | Same bytes, ~3% faster than pinned columns on synthetic at 8 workers, but columns moved between threads and every thread's allocator kept a high-water mark: +34-36 MiB peak RSS on synthetic at 8 workers stealing, +26 to +125 MiB with 2 to 8 dedicated encoders. Pinning column `i` to thread `i % threads` keeps RSS flat. |
| Gathering repeated rows with Arrow `take` (November 14) | One index per row: `take_bits` and per-value `memmove` were half the grouped decode, and output allocated on pool threads but freed by the caller raised peak RSS 25-30% at 8 workers. Replaced by run-at-a-time copies into buffers the caller allocates. |

The earlier ablations and Python interning experiment are recorded in
[BENCHMARKS.md](docs/BENCHMARKS.md). The September experiment outcomes above were
transcribed from the overnight report/journal so they survive deletion of local
build artifacts.

## SQL oracle and development resources

### Make bulk differential testing cheaper

This work accelerated the **reference database used to test ultravin**. It is
separate from the Rust decoder speedups. Commit `8b1fd0b` (July 27) applied the
Postgres tuning ladder; [ORACLE_TUNING.md](docs/ORACLE_TUNING.md) records the
Postgres and SQL Server experiments and reproduction details.

The July experiments used dedicated eight-vCPU AMD EPYC `c7a.2xlarge` hosts,
5,000 VINs, warmup, and 60-second windows. Historical final paired rates:

| Engine | Single connection, before → after VIN/s | Eight connections, before → after VIN/s |
|---|---:|---:|
| Postgres 16 | 13.1 → 52.4 (4.0×) | 76.9 → 413.6 (5.4×) |
| SQL Server 2022 | 38.9 → 40.3 (1.04×) | 194.2 → 285.2 (1.5×) |

The Postgres techniques were:

- **Debian/glibc instead of Alpine/musl:** the image swap alone improved the
  measured allocation-heavy PL/pgSQL workload about 72% on that x86 host.
- **Reuse temporary tables:** stock procedures create/drop 9–20 per decode,
  causing catalog writes, invalidations, and replanning. The mechanical load-time
  rewrite uses `ON COMMIT DELETE ROWS` and explicit `DELETE` instead of drop,
  preserving table identity and cached plans. The measured step improved single
  throughput about 75% and eight-connection throughput about 124%.
- **Batch ten decodes per transaction:** amortize commit overhead after applying
  the temp-table rewrite. Ten helped; 100 was slower and caused more ordering
  differences among tied rows. Lock capacity was increased for batching.
- **Tune the disposable oracle's storage/configuration:** relaxed durability
  and tmpfs supplied smaller gains. Unix sockets measured approximately no gain
  and were not applied locally. Oversubscribing past eight connections on the
  eight-vCPU host reduced throughput.

Current repository configuration uses `postgres:16`, relaxed durability,
1 GB shared buffers, a 2 GB WAL cap, and tmpfs only on the primary oracle.
**Autovacuum remains enabled**: disabling it during the initial ladder caused
catalog growth and disk exhaustion in bulk runs. The configuration is for
reloadable test data; primary-oracle data is lost on container restart.
`ULTRAVIN_ORACLE_FAST_PROCS=1` enables the procedure transform at load time;
`ULTRAVIN_ORACLE_BATCH=10` enables transaction batching. Both are opt-in in the
general scripts. Later answer-key automation explicitly enabled the rewrite
behind an equivalence gate (`effcfec`), so the old tuning document's blanket
statement that answer-key builds use untouched procedures is historical.

The rewritten and stock procedures had **zero content mismatches over 5,292
VINs**, with nine order-only differences among tied rows. This is canonical
content equivalence, not the strict serialized-byte agreement required of the
September Rust optimizations. A local 399-VIN check also passed. Local Docker
Desktop gains were smaller: **10.0 → 17.6 VIN/s** single and **25.5 → 52.3** with
four connections. Do not transfer the cloud multipliers to the Mac.

For SQL Server, the experimental recipe kept delayed durability, tmpfs/sizing
for tempdb, a warmed memory limit, trace flag 8008 to stabilize scheduler
assignment, and compatibility level 160. Memory-optimized tempdb metadata
regressed, whole-database tmpfs did not help, and host networking had no material
effect. These are recorded experiments, not changes to ultravin's decoder or a
claim that the current local SQL Server uses that recipe. The stored procedures
were unchanged; the experiment's restart checks covered only three canonical
VINs, a much narrower correctness sample than the Postgres equivalence test.

### Keep development artifacts smaller

Commit `07b7974` (August 8) set development debug information to
`line-tables-only`, retaining file/line backtraces without full type and variable
debug information. It reduces development artifact storage; no isolated build
time or decoder speedup is claimed. Release optimization remains level 3, fat
LTO, and one codegen unit. The i686 wheel later received a separate release-build
resource exception (`1101bc8`); it is not evidence of faster decoding.

## Correctness and measurement rules

The September batches optimize the existing behavior. They do not add a
whole-VIN result cache, remove errors, omit scoring inputs, change the embedded
artifact format, or change requested output shapes.

- **Compare the complete result at a fixed clock.** The 1,862,306-case suite
  includes original VINs, malformed/Unicode/partial/overlong inputs, deterministic
  mutations, and caller-year hints. Serialize row order, provenance, errors, and
  corrections as well as values. No normalization or upstream-defect exemptions
  are used for that comparison. It establishes equality on those cases, not all
  possible inputs or a fresh SQL-oracle comparison.
- **Validate each public representation.** The overnight batch additionally
  matched Python dictionaries and raw JSON over 277,315 cases, Arrow over
  277,316 rows including a null VIN, and singleton batches over 5,043 VIN/year
  cases in all four dict/JSON shapes. Arrow comparison canonicalized only
  metadata-map order, which varied between unchanged baseline processes;
  field order, types, entries, values, and batch boundaries stayed fixed.
- **Check sharing and mutation.** A 2,048-case comparison used one and eight
  concurrent Python callers and mutated returned dictionaries before repeated
  calls. Private cached layouts must never become shared mutable caller results.
- **Keep general fallbacks.** Dense/ASCII/unique-name specializations must keep
  behavior for sparse and negative IDs, Unicode, duplicate variable names,
  unusual WMI strings, duplicate rows, and publication dates.
- **Time paired release builds.** Use the same artifact, harness, lockfile,
  allocator, worker count, and compiler within a pair. Warm the whole corpus,
  alternate order, retain every sample, and report medians and ranges. Stop
  builds, tests, and profilers while timing; report that the host is shared.
- **Measure the cost moved elsewhere.** Check startup and peak RSS as well as
  throughput; separate Rust work from Python output and Arrow/parquet I/O. Time
  Python release wheels in separate environments, not the development extension.
- **Run the repository checks.** The documented rounds passed `make check checku` in their
  recorded final states. The overnight result included 825 passing Python tests
  plus Rust tests, feature configurations, formatting, lints, and type checking.

## Evidence and reproduction

The committed sources of historical measurements are:

| Evidence | Contents |
|---|---|
| [BENCHMARKS.md](docs/BENCHMARKS.md) | Earlier rounds, API tradeoffs, ablations, and benchmark methodology |
| [THROUGHPUT_2026_09.md](docs/THROUGHPUT_2026_09.md) | Both September Rust batches, resource costs, and exact reproduction commands |
| [throughput_2026_09.json](scripts/bench/throughput_2026_09.json) | Initial September 7 samples, resources, and correctness digests |
| [throughput_2026_09_08.json](scripts/bench/throughput_2026_09_08.json) | Batch 1's later paired 60-second rerun |
| [throughput_2026_09_09.json](scripts/bench/throughput_2026_09_09.json) | Batch 2's later paired 60-second rerun, build/input hashes, and CPU measurements |
| [THROUGHPUT_2026_09_09_FOLLOWUP.md](docs/THROUGHPUT_2026_09_09_FOLLOWUP.md) | Follow-up changes, paired results, startup costs, and reproduction commands |
| [throughput_2026_09_09_followup.json](scripts/bench/throughput_2026_09_09_followup.json) | Follow-up raw samples, broader-corpus results, startup measurements, hashes, and correctness evidence |
| [THROUGHPUT_2026_09_10_JSON.md](docs/THROUGHPUT_2026_09_10_JSON.md) | Direct full JSON encoding, controls, correctness and resource measurements |
| [throughput_2026_09_10_json.json](scripts/bench/throughput_2026_09_10_json.json) | Full JSON raw samples, input/build identities, controls and correctness digests |
| [ORACLE_TUNING.md](docs/ORACLE_TUNING.md) | SQL tuning ladders, rejected steps, equivalence limits, and local application |

The original overnight `REPORT.md`, `STATUS.md`, trial JSON, Python/Arrow runners,
and `final-provenance.json` remain in the **ignored local directory**
`target/overnight-20260909/`. They are not available from a fresh clone. This file
preserves their optimization rationale, rejected experiments, and principal
measurements; it does not archive all raw logs or executables. Overnight numbers
are labeled separately from the later committed rerun for that reason.

The overnight report records these SHA-256 identities:

```text
2026_08 artifact:
2d555d4db3fde3867f41e415ec6e848285a286b2fe5fb45f0bdcb88245bd7787
5,000-VIN speed corpus:
b45ad4472c202ee176f86e8bc3c39609c76b6258df963ea04e08439aa3a1eb09
Matching complete-result fingerprint file:
e985b2617222a111cb2444b02af3fa62e0f7bfb18345170dbd6829e9e047ba52
100,000-VIN broader corpus:
f3f4211f9faf9048736ac9a76f20ee72bb8ae85c1738814bcbe024f94762f1df
```

Use the matching dated reproduction section in
[the September report](docs/THROUGHPUT_2026_09.md) to rebuild a historical pair.
The committed [comparison runner](scripts/bench/compare.py) and
[fingerprint case generator](scripts/bench/fingerprint_cases.py) are the starting
points for a new experiment. Do not substitute a development build, change
worker count between sides, or treat this document's old measurements as a new
benchmark of later code.

Commit IDs throughout this document are searchable with `git show <commit>`.
Some early paths were named `crates/ultravin-core`; current source links use the
renamed `crates/ultravin` directory. When adding another optimization, record the
bottleneck, mechanism, correctness boundary, paired measurement, startup/memory
cost, rejected alternatives, and commit/evidence pointers here.
