# Known deviations from the oracle

ultravin is **byte-for-byte identical** to the official Postgres
`vpic.spvindecode` except where the reference itself is defective: the VINs
registered in `scripts/known_problems.json` and the cache cells enumerated in
`scripts/stale_cache_cells.json`. On those, and only those, ultravin
deliberately does not reproduce the defect.

**This file is the evidence companion to that registry, and both halves are
mandatory.** `scripts/known_problems.json` says which VINs and why, one line
each; the section here that an entry's `doc` anchor names carries the proof —
the defective upstream artifact, named, and how it is shown to be defective. A
registry entry with no section, or a section no entry points at, is a defect in
the list itself, and `tests/test_known_problems.py` fails on either. An output
diff is never evidence: it is the observation being explained, not the
explanation.

Each entry records a `scope`. `error-fields` means the defect is confined to the
oracle's error-correction machinery — `spvindecode_errorcode` and the five
elements only it produces (142/143/144/156/191) — including the case where that
machinery aborts and takes the whole call down with it. `clean-decode` means the
divergence changes what a clean full-VIN decode resolves to: a different vehicle,
not a different possible-values string. Both are admissible; scope is recorded so
the blast radius is visible, not as a bar to clear — the bar is the evidence. It
is load-bearing in exactly one place: the machine-enumerated cell list of §2 may
excuse only `error-fields` divergences, so that class's `clean-decode` members
stay registered per VIN (`tests/test_known_problems.py`).

The policy that governs *how* a divergence earns a place here, and how the gates
adjudicate one, is `docs/ACCEPTANCE.md`.

**Entries expire.** Every data refresh re-decodes every registered VIN against
the new oracle (`scripts/parity/known_problems.py`) and the **known-problems**
gate fails the run if one stopped reproducing — a crash VIN the oracle now
answers, or a deviation VIN ultravin now matches. Upstream does fix things, and
a stale excuse is worse than no excuse: it silently forgives the next real
regression on that VIN. When the gate names one, verify it against the section's
evidence below, then retire it from `scripts/known_problems.json`, and retire
the section here once its last VIN is gone.

---

## 1. Healed in 2026_09: oracle crashes on a malformed pattern regex — WMI `7T0`

**Healed in dump 2026_09.** The dump no longer carries the uncompilable
`[1-A-JT]` pattern key, and every previously registered 7T0 crash VIN now
decodes in exact field-for-field parity with the oracle. The intake predicate
in `scripts/parity/regex_crash.py` remains so a return of the rows would still
be recognised; there is no live registry class for this defect.

The rest of this section is the 2026_08 evidence, kept as history.

The oracle aborts with a Postgres error inside `vpic.fvalidcharsinregex`:

```
ERROR:  invalid regular expression: invalid character range
CONTEXT:  PL/pgSQL function vpic.fvalidcharsinregex(character varying) line 22 at IF
          PL/pgSQL function vpic.fvalidcharsinkey(character varying) line 68 at assignment
          SQL statement "insert into tbl_spVinDecode_ErrorCode1
                         select * from vpic.fValidCharsInKey(key) where return_chr <> '|'"
          PL/pgSQL function vpic.spvindecode_errorcode(character varying,integer) line 165
```

`spvindecode` raises and returns **nothing** — not a partial row set, no rows at
all — so there is no oracle answer to have parity *with*. ultravin decodes the
VIN normally.

**The offending datum.** Two rows of the `pattern` table (1,674,161 rows in
dump 2026_08, `vpic/manifest.json`) carry a character class Postgres cannot
compile:

```sql
select id, vinschemaid, keys, elementid, attributeid
  from vpic.pattern where keys like '%[1-A-JT]%';
```

```
  id    | vinschemaid |      keys       | elementid | attributeid
--------+-------------+-----------------+-----------+-------------
1827686 |       24522 | *****|*[1-A-JT] |        77 | INDIANA
1827685 |       24522 | *****|*[1-A-JT] |        75 | 6
```

`vinschema` 24522 is *BRINKLEY RV, LLC Trailer Schema for 7T0 MY(2023-2025)*, so
the blast radius is WMI `7T0`, model years 2023-2025 (`wmi_vinschema.yearfrom /
yearto`) — the year codes `P`, `R`, `S`. A 7T0 VIN outside that range decodes
fine; it matches schema 28060, whose keys are well-formed.

**The mechanism.** `spvindecode_errorcode` feeds every matched item's `Keys` to
`fValidCharsInKey`, which hands each bracket group to `fValidCharsInRegEx`, which
builds `'^' || str || '$'` and evaluates `s ~ pattern` in its loop
(`vpic/procs/fvalidcharsinregex.sql`). For this key that is `^[1-A-JT]$`, and
Postgres rejects the class outright:

```
vpic=# select '1' ~ '^[1-A-JT]$';
ERROR:  invalid regular expression: invalid character range
```

The failure is in the *error-correction* path, not the matching path — which is
what makes it a defect rather than a rule. **The dump contradicts itself here.**
`vpic.sqlwild_to_regex`, which the matching path uses on the same key text, ends
with a hand-written escape hatch for this exact string:

```sql
  out = REPLACE(out, '1-A', '1A');
```

So the translation to Postgres already knew `1-A` was hostile to its regex engine
and patched it in one of the two places the key is compiled. `fValidCharsInRegEx`
never got the same treatment, so half the proc tolerates the key and the other
half aborts the entire decode.

The abort is unconditional for a schema-24522 match: a synthesized
check-digit-valid 7T0 MY2024 VIN that ultravin decodes with error code 0 aborts
the oracle just the same, so clean decodes are lost too, not only the error
path's outputs — these entries are `error-fields` because the defect sits in the
error-correction machinery, not because the damage stops there. The same VIN
moved to MY2026 (schema 28060) decodes on the oracle in exact field-for-field
parity with ultravin.

**Closure is checkable, not assumed.** Registering a crash VIN on resemblance
would defeat the gate, so the question "can any other datum in this dump raise
that error?" is answered by compiling every distinct bracket group the `pattern`
table carries with the engine that decodes:

```sql
do $$
declare g text;
begin
  for g in select distinct (regexp_matches(keys, '\[[^]]*\]', 'g'))[1] from vpic.pattern
  loop
    begin
      perform 'A' ~ ('^' || g || '$');
    exception when others then
      raise notice 'uncompilable: %', g;
    end;
  end loop;
end $$;
```

That scan returns exactly one group, `[1-A-JT]`, carried by exactly the two rows
above. Nothing takes that on faith, though: the refresh gate
below fails on any crash VIN that is not already registered, so a second
uncompilable group would surface as a gate failure, not as a silent pass.

**What ultravin does.** `errors.rs::valid_chars_in_regex` compiles the class with
the Rust `regex` crate, which accepts it — `1-A` is an ascending range, and the
trailing `-` before `J` is a literal — and yields the valid characters
`AJT123456789`. That is also what the class means to the SQL Server engine vPIC
is authored on, where `LIKE '[1-A-JT]'` reads the same range, literal `-`, `J`,
`T`. Nothing about the VIN is special; only Postgres' stricter class parser is.
ultravin therefore decodes and returns an answer where the oracle returns none.
`errors.rs` pins the tolerated expansion in a unit test, so if the class ever
starts resolving to something else, that is a change in ultravin, not a
rediscovery of this defect.

**How it is handled.** You cannot snapshot a crash, so these VINs are **excluded**
from the regression corpus: `freeze.py` skips any VIN the oracle errors on and
surfaces new skips in the refresh report. `scripts/parity/sweep.py` records them
under `oracle_errors`, and `refresh.sweep_gate` **fails** on any crash VIN not
registered in `scripts/known_problems.json` under kind `oracle-crash` — the
VINs registered there. That list is a sample of an unbounded class, so a new 7T0
MY2023-2025 VIN reaching a sweep fails that gate until a human re-verifies it
against this section.

**Machine-classified at covfuzz intake.** The gate is not where the fuzzer meets
this class. Every night covfuzz re-finds fresh members — exact-VIN dedupe cannot
see that two 7T0 VINs are one defect — and each one used to cost an agent PR that
appended one more sample of an unbounded class. `scripts/parity/regex_crash.py`
adjudicates them instead, and nightly.yaml drops a covfuzz failure record only
when all three hold: it is a **crash** record (an `error`, no `field_diffs` or
`fingerprint`), that error carries both the `InvalidRegularExpression` and the
`vpic.fvalidcharsinregex` markers this defect raises, and ultravin's own full
decode of the VIN actually selects the defective pattern — some element's `keys`
contains the literal `[1-A-JT]`. It keys on the defect, not on WMI `7T0` and not
on `vin_schema_id = 24522`, so it survives the renumbering each monthly dump
brings. Fail any axis and the record is filed; fail to be judged at all and it is
filed with a `::warning::`.

**Intake suppression is not gate suppression.** Nothing above changes what the
gates do: `refresh.sweep_gate` still fails on any crash VIN that reaches a sweep
unregistered, `freeze.py` still excludes them from the corpus, and
`scripts/known_problems.json` remains the human-verified record of this class.
What the predicate buys is only that the fuzzer stops re-filing work already
explained here. A genuine ultravin decoder bug cannot hide behind it: a decoder
bug moves ultravin's *output values* on VINs the oracle answers, which surfaces
as a divergence record carrying `field_diffs` — the first condition refuses that
shape outright, whatever the VIN.

<a id="stale-wmiyearvalidchars-cache"></a>

## 2. Stale `WMIYearValidChars` cache — the dump contradicts itself

`spvindecode_errorcode` does not compute the per-position valid characters that
drive its suggested-VIN / error-byte / unused-position logic. It **reads them from
the precomputed `WMIYearValidChars` cache**, and computes them only when the cache
has no row at all for that WMI-year:

```sql
INSERT INTO tbl_spVinDecode_ErrorCode(p, c)
    SELECT DISTINCT position, "char" FROM vpic.WMIYearValidChars
    WHERE wmi = var_wmi AND year = modelYear
      AND var_wmi NOT IN (SELECT DISTINCT wmi FROM vpic.WMIYearValidChars_CacheExceptions);

SELECT COUNT(*) INTO tmpRowCount FROM tbl_spVinDecode_ErrorCode;
if tmpRowCount = 0 then
    insert into tbl_spVinDecode_ErrorCode(p, c)
        select distinct p, c from vpic.fExtractValidCharsPerWmiYear(var_wmi, ...);
end if;
```

The two branches are supposed to be the same answer: the cache *is* a materialised
`fExtractValidCharsPerWmiYear`, which is itself `SELECT DISTINCT p.Keys` over the
`pattern` rows of every schema covering that WMI-year, expanded through
`fValidCharsInKey`. ultravin computes the second (`errors.rs::valid_charset`, a
port verified byte-equal to that function); the oracle reads the first. **When
they disagree, the dump contradicts itself** — and only one of the two answers is
consistent with the `pattern` rows the same file ships.

The disagreement takes **three shapes**, and every registered member of this class
is one of them. They differ only in which side of the diff the deciding position
sits on, so the cell list enumerates all three identically — but the direction
decides *which* year's cell is the defective one, so an entry's evidence has to
name its shape:

| shape | at the deciding position | effect on the oracle | defective cell keyed by |
|---|---|---|---|
| **permissive** | cache lists a character the recompute does not | accepts a character the pattern rows reject, so that pass takes no correction code | the oracle's model year |
| **restrictive** | cache is missing a character the recompute has | penalizes a pass the pattern rows say is clean, so that pass loses | ultravin's model year |
| **omitted-row** | cache has no row for the position at all | validates nothing there — an absent charset is not an empty one | the oracle's model year |

The omitted-row shape is the one worth pausing on: `spvindecode_errorcode`'s scan
does `if allowed then ... end if`, so a position the cache never wrote is not
checked, which makes an absent row strictly *more* permissive than any extra
character. The cell list records those positions on its `only_in_recompute` side,
so they are enumerated exactly like the other two.

(The exceptions subquery does not do what it reads like. The only WMI-named
column of `WMIYearValidChars_CacheExceptions` is the quoted, upper-case `"WMI"`,
so the unquoted `wmi` in the subquery matches nothing in its own `FROM` and
resolves outward to `WMIYearValidChars.wmi` — and that column is array-typed
(`character varying(6)[]`, `vpic/schema/tables/wmiyearvalidchars_cacheexceptions.sql`),
a second independent reason the `NOT IN` cannot mean what it reads like. A single
row in the table would therefore switch *every* WMI to the fallback. It ships
empty. The scan below always runs: it skips the cells of any listed WMI and
records how many WMIs it saw in `summary.cache_exception_wmis`, and the refresh
gate — control 3 further down — rejects the month when that counter is non-zero.)

**The class is enumerated, not sampled.** `vpic-import --stale-cache-report`
(`crates/ultravin-build/src/stalecache.rs`) diffs every `(wmi, year)` cell of the
dump's cache against the recompute from that same dump's pattern rows — the
decoder's own `ultravin::recompute_valid_chars` — and **`scripts/stale_cache_cells.json`
is the resulting `[wmi, year, positions]` list**: **7,062 stale cells in dump
2026_11** (`summary.stale_cells`; 5,706 in 2026_10). That file is the authoritative membership list
for this class. Every monthly refresh reruns the scan and rewrites the file from
it — `scripts/refresh.py` invokes `vpic-import --stale-cache-report` and hands the
report to `stale_cache.write_cells`, and the `stale-cache` gate then validates the
result — so the list is always this month's dump; the full report rides out as the
run's `data-refresh-report` artifact. A month-over-month change in the list is the
expected signal, not a failure — it self-documents in the refresh PR diff.

Six cells worked through, the ones seven still-registered `clean-decode` VINs
land on. (Dump 2026_09 rebuilt the Honda `MLH`/`JH2` cache cells that this
section originally walked through; dump 2026_10 rebuilt the Kawasaki
`JKA`/`JKB` cells — the 23 restrictive and omitted-row members now match the
oracle and were retired.)

| cell (`wmi`, `year`) | position | cache | recomputed from `pattern` | stale extras / missing |
|---|---:|---|---|---|
| `10T`, 2024 | 6, 8 | digits leftover | no digits | extra `0123456789` at 6, `12345` at 8 |
| `10T`, 2020 | 7, 11 | leftover digits / `CDP` | no digits / no `CDP` | extra `0123456789` at 7, `CDP` at 11 |
| `10T`, 2026 | 7 | leftover digits | no digits | extra `0123456789` at 7 |
| `10T`, 1988 | 7 | missing `8` | `89ABCDEFGHJKLMNPRS` | missing `8` |

Both columns come out of the same loaded dump, one query apart:

```sql
select position, string_agg("char", '' order by "char")
  from vpic.wmiyearvalidchars where wmi = '10T' and year = 2024 group by position;
select p, string_agg(distinct c, '' order by c)
  from vpic.fextractvalidcharsperwmiyear('10T', 2024::smallint) group by p;
```

**The cache is what makes the oracle's answer, demonstrably.** Deleting a stale
cell inside a transaction takes `tmpRowCount` to 0, so the proc runs its own
`fExtractValidCharsPerWmiYear` fallback over the same dump — and the oracle then
reproduces ultravin **byte-for-byte** on every probe VIN reaching that cell,
including the five whose whole decode changes:

```
10TAK8H20RSAA0000  delete cache rows for (10T,2024) -> oracle MY=1994  parity_now=True
10T2CE2A?LPY1111S  delete 111 cache rows for (10T,2020) -> oracle MY=1990 codes='5,14,400'  parity_now=True
1HFTKS3B?RD1111I1  delete 80 cache rows for (1HF,2024) -> oracle MY=1994 codes='5,14,400'  parity_now=True
10TAFZ9F?TS1691BA  delete 104 cache rows for (10T,2026) -> oracle MY=1996 codes='4,14,400'  parity_now=True
10TAA68Y6J1111111  delete 91 cache rows for (10T,1988) -> oracle MY=1988 codes='3,14'  parity_now=True
10TAA68L0J1111111  delete 91 cache rows for (10T,1988) -> oracle MY=1988 codes='3,14'  parity_now=True
```

Rolled back afterwards; the cache is left at its shipped row count
(`vpic/manifest.json`).

**How far the defect reaches** depends on which position the stale characters sit
at, and the registry records it as each entry's `scope`:

1. **Element 144 only** (`error-fields`, the common case). The position is
   already in error for another reason, so the only difference is the possible-
   values list printed for it: the oracle prints the cache's characters for that
   position, ultravin the recompute's. `(SCF, 2025)`, listed stale at position 7,
   is one such cell.

2. **The correction ladder** (`error-fields`). A probe VIN on `(JH2, 2024)` with
   `A` at position 11: the cache lists `A`, so the oracle sees nothing wrong and
   returns codes `0,14` with no SuggestedVIN; the pattern source does not, so
   ultravin flags one error, lets the check digit pick the single surviving
   candidate `J`, and returns codes `3,14` with error bytes `(11:J)`. When the
   cache's extra characters and the pattern source's singleton then collapse to
   the same surviving character after the check-digit filter, Suggested VIN and
   Possible Values match and only the error-code number differs (2 vs 3). That
   observation names no VIN position, so the cell list cannot excuse it; those
   VINs are registered individually (see §4).

3. **The whole decode** (`clean-decode`, 7 VINs still registered individually
   after 2026_09 healed 160 Honda/Yamaha/JYA members and 2026_10 healed 23
   Kawasaki `JKA`/`JKB` members; the seven worked through here are
   `10TAK8H20RSAA0000`, `10T2CE2A?LPY1111S`, `10TAFZ9F?TS1691BA`,
   `10TAA68Y6J1111111`, `10TAA68L0J1111111`,
   `10RL66F68TAAA0000` and `1VRG000A8MFAA0000`). Same cells, but these
   VINs have an *inconclusive* model year — `fVinModelYear2` cannot choose
   between the two halves of position 10's 30-year cycle, so both years get a
   decode pass and the best-of scoring picks one. Running the oracle's own
   `spvindecode_errorcode` per candidate year shows the cache deciding that race.

   `10TAK8H20RSAA0000` is the **permissive** shape on `(10T, 2024)`: leftover
   digits at positions 6 and 8 make the oracle's 2024 pass look clean (codes
   `0,14`), so it beats 1994; the pattern source flags those positions (code 4)
   and the 1994-schema vehicle wins.

   The **restrictive** shape on `(JKA, 2025)` (healed in dump 2026_10, when
   NHTSA rebuilt the `JKA`/`JKB` cells so they match the recompute) was: the
   cache missing `D` at position 11 (`ABJT` vs recomputed `ABDJT`), so the
   oracle penalized its own 2025 pass and fell back to 1995 while ultravin
   kept 2025. A live member of this shape is argued below on `(10T, 1988)`.

   Note what is *not* different: both engines consider exactly the same two
   candidate years and run a pass for each. Only the error code one of those
   passes earns differs, and that comes from the charset.

   The 2026_08 answer key made the size of this sub-class visible for the first
   time: **182 further `clean-decode` VINs**, spread over **19 cells**, every one
   of them a position-10 30-year ambiguity resolved by the cache. All three
   shapes are represented:

   - **permissive**, 159 VINs over 16 cells — `(JH2, 2019…2026)`, `(MLH, 2025)`,
     `(MLH, 2026)`, `(10T, 2024)`, `(2HJ, 2025)`, `(3H1, 2025)`, `(5J7, 2025)`,
     `(JH1, 2025)`, `(JYA, 2027)`. The MLH/JH2 walkthrough above is this shape.
     The 2026-08-28 backlog drain added two more of this shape, not in that
     census: `(10T, 2020)` and `(1HF, 2024)`, argued below.
   - **restrictive**, 18 VINs over `(JKA, 2025)` and `(JKB, 2025)`, both stale at
     position 11 with cache `ABJT` against recompute `ABDJT`. Each VIN carries
     `D` there, so the oracle penalizes its own 2025 pass and falls back to 1995
     while ultravin keeps 2025 — the flip runs the *other* way, and the
     defective cell is the one keyed by ultravin's year. **Healed in dump
     2026_10:** those cells are gone from `scripts/stale_cache_cells.json` and
     the 18 VINs now decode in exact parity.
   - **omitted-row**, 5 VINs on `(JKA, 2021)`, whose 69 rows cover only positions
     4–8. The recompute yields `ABDJ` at position 11; each VIN carries `C`, which
     ultravin rejects and the oracle never looks at. **Healed in dump 2026_10**
     with the same `JKA`/`JKB` rebuild.

   Each was admitted only after a machine check appropriate to its shape — the
   deciding position's character on the expected side of the cache/recompute
   diff, and the cell on `scripts/stale_cache_cells.json` — and each entry's
   `evidence` names its shape, its cell, its position, and the charsets. The
   decisive test is shape-independent and was run on every one: emptying the
   cell in a rolled-back transaction made the oracle reproduce ultravin
   byte-for-byte on **182/182**, cache restored to its shipped 8,809,229 rows.

   The 2026-08-28 backlog drain found two more permissive members of the same
   mechanism. Both have an inconclusive position-10 year, so both halves of the
   30-year cycle get a pass and the cache decides the race. Emptying each cell
   in a rolled-back transaction made the oracle reproduce ultravin
   byte-for-byte; the cache was left at its shipped 8,809,229 rows.

   `10T2CE2A?LPY1111S` lands on `(10T, 2020)`, already on the cell list, stale
   at positions 4, 5, 6, 7, 8, 11. Position 7's leftover digits make the VIN's
   `2` look valid and position 11's leftover `CDP` make its `P` look valid, so
   the oracle's 2020 pass flags only position 4 (code 4, weight −200) and beats
   the 1990 pass; the pattern source flags 4, 7, and 11 (code 5, weight −300)
   and the 1990-schema vehicle wins. Same dump, one query apart:

   ```
    source  | position | chars
   ---------+----------+----------------------------
    cache   |        7 | 0123456789ABCDFGHJK
    extract |        7 | ABCDFGHJK
    cache   |       11 | ABCDGKPSVWX
    extract |       11 | ABGKSVWX
   ```

   Deleting the cell's 111 rows → oracle MY=1990 codes=`5,14,400` parity_now=True.

   `1HFTKS3B?RD1111I1` lands on `(1HF, 2024)`, stale at position 11 only. The
   leftover `1ACDFM` includes `D`, which is the character sitting there, so the
   oracle's 2024 pass flags only position 6 (code 4) and beats 1994; the pattern
   source flags 6 and 11 (code 5) and the 1994-schema vehicle wins (Honda de
   Mexico plant rows the 2024 schema does not carry). This VIN cannot go in
   `scripts/known_problems.json`: position 16 is `I`, and the registry forbids
   I/O/Q. It does not need to. Pinning ultravin to the oracle's 2024 dissolves
   the vehicle-level residue (`stale_cache.repin_verdict` = `collapsed`), which
   is the one clean-decode shape the answer key machine-excuses without a
   per-VIN entry.

   ```
    source  | position | chars
   ---------+----------+----------------
    cache   |       11 | 1345ACDEFJKMRY
    extract |       11 | 345EJKRY
   ```

   Deleting the cell's 80 rows → oracle MY=1994 codes=`5,14,400` parity_now=True.

   The 2026-11-09 backlog drain found a live **restrictive** member of the same
   mechanism. Both probe VINs have an inconclusive position-10 year (`J`), so
   both halves of the 30-year cycle get a pass and the cache decides the race.
   Emptying the cell in a rolled-back transaction made the oracle reproduce
   ultravin byte-for-byte; the cache was left at its shipped row count.

   `10TAA68Y6J1111111` and `10TAA68L0J1111111` land on `(10T, 1988)`, already on
   the cell list, stale at position 7 only. Schema 12403 (*Oshkosh Corporation
   (Truck) Schema for 10T (1980-1994 )*) key `***8` contributes `8` at key
   index 4 (VIN position 7); `fExtractValidCharsPerWmiYear` therefore includes
   `8` in that position's charset, and the cache dropped it. Each VIN carries
   `8` there, so the oracle's 1988 pass flags positions 4 and 7 (code 5) and
   loses to 2018; the pattern source flags only position 4 (code 3, check-digit
   auto-correct to `1`) and the 1988-schema A-Series vehicle wins. The flip
   runs the other way from the permissive 10T members above, and the defective
   cell is the one keyed by ultravin's year. Same dump, one query apart:

   ```
    source  | position | chars
   ---------+----------+--------------------
    cache   |        7 | 9ABCDEFGHJKLMNPR + S
    extract |        7 | 89ABCDEFGHJKLMNPRS
   ```

   Deleting the cell's 91 rows → oracle MY=1988 codes=`3,14` parity_now=True
   on both VINs.

   `10RL66F68TAAA0000` and `1VRG000A8MFAA0000` joined in 2026_12, both with an
   inconclusive year and a cell the cache left short. `(10R, 2026)` lacks `6` at
   positions 5 and 8, which schema 29597 keys `*6` and `****[6S]` contribute;
   `(1VR, 2021)` lacks `G` at position 4, which schema 10056 key `G***1`
   contributes. The oracle penalizes its own 2026 and 2021 passes and falls back
   to 1996 and 1991; ultravin keeps the later year. Emptying each cell in a
   rolled-back transaction made the oracle answer as ultravin does:

   ```
    cell        | position | cache         | extract
   -------------+----------+---------------+----------------
    (10R, 2026) |        5 | 459AEH        | 45679AEH
    (10R, 2026) |        8 | 245HLW        | 2456HLRSW
    (1VR, 2021) |        4 | 24679ABCNTVYZ | 24679ABCGNTVYZ
   ```

   The 2026-11-18 backlog drain found a live **permissive** member of the same
   mechanism. The probe VIN has an inconclusive position-10 year (`T`), so
   both halves of the 30-year cycle get a pass and the cache decides the race.
   Emptying the cell in a rolled-back transaction made the oracle reproduce
   ultravin byte-for-byte; the cache was left at its shipped row count.

   `10TAFZ9F?TS1691BA` lands on `(10T, 2026)`, already on the cell list, stale
   at positions 4, 5, 6, 7, 8, 11. Position 7's leftover digits make the VIN's
   `9` look valid, so the oracle's 2026 pass flags only position 6 (code 4,
   weight −200) and beats the 1996 pass; the pattern source flags 6 and 7
   (code 5, weight −300) and the 1996-schema H Series vehicle wins. No 2026
   10T pattern key contains `9` at all — schemas 26784
   (`Oshkosh Corporation Truck (NGDV) Schema for 10T (MY2024-`) and 27467
   (`Oshkosh Corporation Truck Schema for 10T/4P1 (MY2024-`). Same dump, one
   query apart:

   ```
    source  | position | chars
   ---------+----------+----------------------------
    cache   |        7 | 0123456789ABCDFGHJK
    extract |        7 | ABCDFGHJK
   ```

   Deleting the cell's 104 rows → oracle MY=1996 codes=`4,14,400` parity_now=True.

**Per-VIN registration for this class covers only the `clean-decode` members.** A
divergence is adjudicated against the cell list by `scripts/parity/stale_cache.py`
and counts as this defect only when **all three** hold: its field diffs touch
**only** the error/correction elements (142/143/144/156/191 — all
`spvindecode_errorcode`, the cache's sole consumer, can reach); the `(wmi, year)`
cell that decode reads — `fVinWMI` plus the model year the decode chose — is on
the list; **and** the difference points at a VIN position that cell is actually
stale at. Each entry is `[wmi, year, positions]` for exactly that reason — a cell
stale at position 11 explains nothing about a wrong charset printed for position
5. The positions come from the difference itself: element 144 renders one
`(position:charset)` group per flagged position, and element 142 is the whole VIN
with the flagged positions rewritten, so the two SuggestedVINs compare character
by character. Elements 143/156/191 are per-decode summaries with no position of
their own and can only ride along. A divergence whose evidence names no position
at all is **not** this class. The corpus and sweep gates count the ones that
qualify as the known class; the nightly covfuzz intake drops them instead of
filing backlog work. Everything else fails exactly as before.

**Containment is the intake's first pass, not its only one.** Containment reads
the *printed* evidence, and a stale cell does more with a charset than print it:
it can flip the error **count** — moving `spvindecode_errorcode` between its
single- and multi-error rungs (§5, and the 2-vs-3 shape in §4) — or move the
model year the decode settles on (§2.3). Both re-render positions that are not
themselves stale, so no containment test can ever pass them, and every night's
covfuzz probe re-found them and filed them as fresh backlog work. Since 2026-09
the intake puts what containment refuses to the same experiment
`answerkey.classify` runs — `stale_cache.counterfactual_verdicts`: freshen the
stale cells in a rolled-back transaction, re-decode, and drop the record only if
the freshened oracle reproduces ultravin byte for byte, with the same policy
scope on top (error elements only, or a year flip that collapses on the oracle's
year via `stale_cache.repin_verdict`). A cache-caused divergence that reaches the
vehicle and does not collapse is still filed — that is a clean-decode deviation
for a human to register.

The evidence is taken **only from the oracle running the experiment**, never
from the record that reported the divergence: the probe that produced it runs
against a separate fast-procs oracle, so the byte-faithful one is asked to
decode the VIN itself and must disagree with ultravin before any excuse is
possible, and the scope gate reads *its* diff. That precondition is also what
keeps a cell that is not stale from excusing anything — freshening it is a no-op,
so a "reproduction" there would mean the two never disagreed, and forgiving that
would launder an unrelated difference into this class. Two deliberate
differences from the answer key: the intake **files and warns** where `classify`
exits 2 on cell-list drift (drift disables the excuse for the whole run, and
bricking the lane would throw away the agent's night over a fact that only ever
excuses less), and it examines at most 500 VINs across 100 WMIs a night, filing
the rest unexamined.

**What keeps a decoder bug out of the list — and what does not.** The list is
computed from the dump alone, never from an observed ultravin-vs-oracle
difference, so no output the decoder prints can put a cell on it. That is *not*
the same as independence from the decoder: the recompute half of the diff is
`ultravin::recompute_valid_chars`, the decoder's own charset code, so a bug
there would move the list and the decode together and the cell would look
legitimately stale. Three controls stand against that, none of them this list:

1. **`answerkey verify`** re-checks the *whole* decode of every VIN in
   `tests/answerkey.json` against the frozen oracle answer. It never consults the
   cell list, so a charset bug shows up there as a plain mismatch. What that gate
   is and when it runs is `docs/ACCEPTANCE.md`.
2. **The frozen unit tests in `crates/ultravin/src/errors.rs`** pin the charset
   extraction and the element-144 rendering directly, independent of any dump.
3. **The refresh's `stale-cache` jump gate** inspects a month whose newly-stale
   cell count exceeds `refresh.STALE_CACHE_JUMP_LIMIT` (500). A charset
   regression leaps `rows_only_in_recompute` (recompute contents moved on cells
   that still have schema coverage) or doubles the stale-cell count (recompute
   emptied globally). Schema-drop cache lag — 2026_09 added 900 newly stale
   cells, 871 of them recompute-empty, while Honda `JH2`/`MLH` cells healed —
   does not invent recompute-only characters and is reported, not rejected.

What the list itself contributes is narrowness, not proof: the excuse it buys is
bounded to the five elements the cache feeds, on the one cell that VIN's decode
reads, at a VIN position that cell is actually stale at. A defect that reaches
further is outside the class by construction. That is why the `clean-decode`
members stay registered individually: their whole decode changes, which no cell
list may excuse.

**Decision: keep ultravin's source-consistent computation.** Matching the oracle
here would mean shipping the 8.8M-row cache — or its delta — purely to reproduce
characters the dump's own `pattern` table contradicts, on a defect that
self-heals whenever NHTSA rebuilds the cache.

---

## 3. The Postgres dump mis-collates element 144

Element 144 ("possible values") prints a position's valid-character set as a
string, e.g. `(6:_123456789)`. That string is a *sort*, so its order is decided by
the collation of whatever server produced it — and the reference exists on two
different servers that disagree.

NHTSA authors vPIC on **SQL Server**. Its database collation is
`SQL_Latin1_General_CP1_CI_AS`, read directly out of `RESTORE HEADERONLY` on
`VPICList_lite_2026_06.bak`. Under that collation `_` sorts *before* the digits,
so NHTSA's own service returns `(6:_123456789)`. The Postgres dump we test against
is a translation, and no Postgres collation reproduces SQL Server on both of the
places `spvindecode` sorts text:

| | element 143 key tiebreak | element 144 charset |
|---|---|---|
| SQL Server (`SQL_Latin1_General_CP1_CI_AS`) | reference | reference |
| Postgres `C` | ✅ matches | ❌ `_` sorts last |
| Postgres `en_US.utf8` | ❌ key order diverges | ✅ matches |

We pin the oracle to `C` (`docker-compose.yml`) because the tiebreak governs
*which rows come back* while the charset governs only how one field prints, and
because every key pair in the data orders identically under SQL Server and `C`
(`docs/ACCEPTANCE.md`). ultravin then emits SQL Server's order at both sites, so
it matches NHTSA and differs from our own Postgres oracle on element 144 alone.

The order can only differ where a charset mixes `_` with alphanumerics.
Everything else is alphanumeric-only, where `C` and SQL Server agree. That the
byte order is the *host's* and not the *data's* is directly demonstrable on the
oracle itself — same rows, same server, two collations:

```sql
select string_agg(c,'' order by c collate "C")           -- HJKLMNPRSTVWX_  (the oracle)
     , string_agg(c,'' order by c collate "en_US.utf8")  -- _HJKLMNPRSTVWX  (ultravin)
from unnest(string_to_array('H,J,K,L,M,N,P,R,S,T,V,W,X,_', ',')) as c;
```

`spvindecode_errorcode` builds the payload with `ORDER BY c` over
`tbl_spVinDecode_ErrorCode` (`vpic/procs/spvindecode_errorcode.sql`), so the sort
happens at decode time on the oracle host — it is not a stored string that came
from NHTSA. Dump 2026_09 changed that `ORDER BY` to
`CASE WHEN c = '_' THEN 0 ELSE 1 END, c`, which is SQL Server's `_`-first order
expressed in Postgres, so mixed charsets now print the same on both engines. The
neutralization below still applies; the host-collation split is no longer the
observation.

**ultravin's print order is enforced by a type, not a call site.** `errors.rs`
holds valid-character sets in `ValidChars`, whose inner `BTreeSet` is private and
which implements only `Display`, in reference order. There is no `.iter()` to
reach, so `set.iter().collect::<String>()` — the codepoint-ordered version, which
is the bug — cannot be written. The `collation_tests` in `errors.rs` pin the order
against the full vPIC alphabet.

**The deviation is neutralized on both comparison paths, so it needs no registry
entries and carries no anchor.** Any VIN reaching one of those mixed charsets
diverges the same way, so enumerating today's members would only invite
tomorrow's. Instead: the answer key hashes element 144 as a character *set*
(`normalize.collation_agnostic`), and the differential runners (`sweep.py`,
`campaign.py`, `brutal.py`, `freeze.py`) inherit the same rule because
`normalize.diff_rows` applies it before comparing. The neutralization is narrow —
charset *contents*, the position each charset is bound to, and the group order are
all still compared byte-for-byte, so a genuine element-144 regression still
diverges (`tests/test_normalize.py` pins exactly that boundary).

---

## 4. Healed in 2026_09: stale cache picks the check-digit correction rung — WMI `ZDM`

**Healed in dump 2026_09.** NHTSA rebuilt the `(ZDM, 2018)` cache cell; the
registered VIN now decodes in exact parity and the class was retired. The rest
of this section is the 2026_08 evidence, kept as history.

The same defective artifact as §2 — the shipped `vpic.WMIYearValidChars` cell —
can move the correction *rung* without moving Suggested VIN or Possible Values.
`spvindecode_errorcode` chooses error code 2 when the flagged position has
exactly one replacement character, and error code 3 when it has several and the
check digit leaves exactly one. When the cache is a strict superset of the
pattern table at that position and the extra characters fail the check digit,
both engines correct to the same VIN and print the same `(pos:char)` group; only
elements 143 and 191 differ. The machine-enumerated class in §2 fails closed on
that observation — `stale_cache.diff_positions` is empty, so
`is_expected_divergence` is false — and the VIN has to be registered here.

**The offending datum.** Cell `(ZDM, 2018)` is already on the §2 list, stale at
positions 5, 6, and 7 (`scripts/stale_cache_cells.json`). Position 5 is the one
this VIN trips. Both columns come out of the same loaded dump:

```sql
select position, string_agg("char", '' order by "char")
  from vpic.wmiyearvalidchars where wmi = 'ZDM' and year = 2018
  and position = 5 group by position;
select p, string_agg(distinct c, '' order by c)
  from vpic.fextractvalidcharsperwmiyear('ZDM', 2018::smallint)
  where p = 5 group by p;
```

```
 source  | position | chars
---------+----------+-------
 cache   |        5 | AB
 extract |        5 | A
```

The extract is the pattern table speaking. Schema 20037 (*Ducati Motorcycle
Schema for ZDM/ML0 (2018)*) is the only schema covering that cell; the only key
that writes a character into key index 2 (VIN position 5) is `[ABDGHKMV]A`,
which contributes `A`. No 2018 key contributes `B` there. `B` is a leftover in
the cache, not a current rule.

**The mechanism.** `ZDMA1ENT2JB011111` is invalid at position 5 (`1` is in
neither charset). The rest of the VDS is on-charset, so `cntErrors = 1` and the
rung is decided by `length(lastReplacements)`:

| charset read | `lastReplacements` | rung | codes |
|---|---|---|---|
| cache `AB` | length 2 | check-digit filter (`fVINCheckDigit`) | 3, then 14 |
| extract `A` | length 1 | auto-correct | 2, then 14 |

The filter is what makes 142/144 agree. Position 9 of the input is `2`:

```
vpic=# select vpic.fvincheckdigit(<same VIN with pos 5 = A>);  -- 2  (kept)
vpic=# select vpic.fvincheckdigit(<same VIN with pos 5 = B>);  -- 6  (dropped)
```

So the oracle's `NewReplacements` collapses to `A`, `err_errorbytes` becomes
`(5:A)`, and `err_correctedvin` is the input with position 5 rewritten to `A` —
the same pair ultravin emits from the single-candidate rung. Elements 143/191
then print "3 - VIN corrected, error in one position (assuming Check Digit is
correct)" versus "2 - VIN corrected, error in one position".

**The cache is what makes the oracle's answer, demonstrably.** Deleting the
cell's 50 rows inside a transaction takes `tmpRowCount` to 0, so the proc runs
its own `fExtractValidCharsPerWmiYear` fallback — and the oracle then returns
codes `2,14` with that same Suggested VIN and Possible Values `(5:A)`,
byte-for-byte with ultravin. Rolled back afterwards; the cache is left at its
shipped 8,809,229 rows.

**Why this is not §2's enumerated class.** `scripts/parity/stale_cache.py`
excuses a divergence only when the difference *points at* a VIN position the
cell is stale at, and the only elements that name a position are 142 and 144.
A 143/191-only fingerprint has `diff_positions == {}`, and an empty set is a
verdict of *not* that class, not a free pass — otherwise any code-only bug
that happened to land on a stale cell would be laundered. The defect is still
the stale cell; the observation is just one the cell list is forbidden to
forgive. Matching the oracle here would mean teaching ultravin to read that
cell, which §2 already rejected.

**What ultravin does.** `errors.rs::valid_charset` recomputes from the pattern
rows, sees `{A}` at position 5, and takes the `cntErrors == 1 &&
last_replacements.len() == 1` branch (code 2). That is the source-consistent
answer, and it is what the oracle itself produces once the stale cell is gone.

<a id="stale-cache-code-3-vs-5"></a>

## 5. Stale cache extra error takes the multi-position rung — WMI `2AP`

**The `1GD`/`1GT` members healed in dump 2026_11.** NHTSA rebuilt the
`(1GD, 2023)`, `(1GT, 2023)`, and `(1GD, 2024)` cache cells; they are gone
from `scripts/stale_cache_cells.json` and the four registered VINs now
decode in exact parity and were retired. The live member of this class is
`2APCDT9R0TC111111` on `(2AP, 2026)`. The 1GD/1GT walkthrough below is
kept as history of the same rung.

The same defective artifact as §2 — the shipped `vpic.WMIYearValidChars` cell —
can add or hide a flagged position, which moves `spvindecode_errorcode` between
the single-error check-digit rung (error code 3) and the multi-error rung (error
code 5). Code 3 rewrites the one bad character; code 5 stamps `!` on every
flagged position. The Suggested VIN therefore differs at a position the cell is
*not* stale at, so the machine-enumerated class in §2 fails closed on
containment — `stale_cache.diff_positions` is a strict subset of the cell's
stale positions, and an extra named position is a verdict of *not* that class —
and the VIN has to be registered here.

That is a statement about *containment*, and it still holds: nothing below is
excused by the cell list, and the gates are unchanged. What did change is who
pays for the rediscovery. The nightly covfuzz intake re-found this shape every
night and filed it as fresh backlog work, because containment is all it had;
since 2026-09 it re-asks a freshened oracle instead (§2, *Containment is the
intake's first pass*) and drops what the experiment reproduces. The registration
here is what documents the class; the intake merely stops paying an agent night
to rediscover it.

Two shapes, same rung, opposite direction:

| shape | cache vs extract at the stale position | `cntErrors` | codes |
|---|---|---|---|
| **permissive** | cache leftover-lists the character sitting there | oracle 1, ultravin 2+ | oracle 3, ultravin 5 |
| **restrictive** | cache is missing a character the pattern rows allow | oracle 2+, ultravin 1 | oracle 5, ultravin 3 |

**The offending datum (healed in 2026_11).** Cells `(1GD, 2023)`, `(1GT, 2023)`,
and `(1GD, 2024)` were on the §2 list through dump 2026_10, each stale at
position 8 only. Dump 2026_11 rebuilt them so they match the recompute; the
walkthrough is the 2026_10 evidence. Position 11, which the Suggested VIN also
rewrote, was identical in both columns. Both columns came out of the same loaded
dump:

```sql
select wmi, year, position, string_agg("char", '' order by "char")
  from vpic.wmiyearvalidchars
  where (wmi, year) in (('1GD',2023),('1GT',2023),('1GD',2024))
    and position in (8, 11)
  group by wmi, year, position;
select '1GD' as wmi, 2023 as year, p, string_agg(distinct c, '' order by c)
  from vpic.fextractvalidcharsperwmiyear('1GD', 2023::smallint)
  where p in (8, 11) group by p;
-- and the same extract for ('1GT', 2023) and ('1GD', 2024)
```

```
 source  | wmi | year | position | chars
---------+-----+------+----------+--------------
 cache   | 1GD | 2023 |        8 | 178DFHKLPTY
 extract | 1GD | 2023 |        8 | 178DKLPTY
 cache   | 1GT | 2023 |        8 | 178ADFHKLPTY
 extract | 1GT | 2023 |        8 | 178ADKLPTY
 cache   | 1GD | 2024 |        8 | 178CDFHKLPTY
 extract | 1GD | 2024 |        8 | 178CDKLPY
 cache   | *   |    * |       11 | 1FZ / 1FUZ   -- identical to extract
```

The extract is the pattern table speaking. No 2023 or 2024 `1GD`/`1GT` key
contributes `F` or `H` at key index 5 (VIN position 8): `fValidCharsInKey` over
every pattern row of every schema covering those cells returns zero rows for
those two characters. They are leftovers in the cache, not a current rule. The
2024 `1GD` cell also leftover-lists `T` there.

**The mechanism.** Each probe VIN was on-charset everywhere in the VDS except
position 11 (plant; charset `1FZ` / `1FUZ`, input `A`) *and*, under the extract
only, position 8 (the cache's extra `F`/`H` is the character sitting there):

| cell | pos 8 | cache sees | extract sees |
|---|---|---|---|
| `(1GD, 2023)` | `F` | valid | invalid |
| `(1GT, 2023)` | `H` | valid | invalid |
| `(1GD, 2024)` | `F` | valid | invalid |

Position 11 is invalid on both sides, so the oracle's `cntErrors = 1` and
ultravin's `cntErrors = 2`. That is the rung:

| charset read | `cntErrors` | rung | codes | Suggested VIN |
|---|---|---|---|---|
| cache (pos 8 extra `F`/`H`) | 1 | check-digit filter of the pos-11 charset | 3, then 14 | pos 11 rewritten to the unique surviving candidate |
| extract (no `F`/`H`) | 2 | multi-position (`!` stamp) | 5, then 14 | `!` at pos 8 *and* pos 11 |

The filter is why Suggested VIN differs at a *fresh* position. Position 11's
charset is `1FZ` (or `1FUZ` on `1GT`) in both the cache and the extract, so it
is not a stale-charset disagreement. Substituting each candidate into the
2023 `1GD` probe and asking `vpic.fVINCheckDigit` keeps only `1` (matches
the input's `X` at position 9); `F` computes to `6` and `Z` to `8`. The oracle
therefore emits Possible Values `(11:1)` and a Suggested VIN with position 11
rewritten to `1`. Ultravin never enters that rung: two errors means code 5,
Possible Values `(8:178DKLPTY)(11:1FZ)`, and `!` in both slots. The same
split, with the `1GT` check digit keeping `Z` and the 2024 `1GD` check digit
keeping `1`, is the other two probes.

**The cache is what makes the oracle's answer, demonstrably.** Deleting each
cell inside a transaction takes `tmpRowCount` to 0, so the proc runs its own
`fExtractValidCharsPerWmiYear` fallback — and the oracle then returns codes
`5,14` (plus the pre-existing check-digit code 1 on the `1GT` VIN) with the
same `!`-stamped Suggested VIN and the same two-group Possible Values,
byte-for-byte with ultravin. 64 rows for `(1GD, 2023)`, 68 for `(1GT, 2023)`,
68 for `(1GD, 2024)`. Rolled back afterwards; the cache is left at its shipped
8,809,229 rows.

**The 2026-08-30 members — same rung, two more cells.** The 2026-08-28 drain
left this cluster; the backlog that night was exactly these two VINs. Both
land on cells already on the §2 list. Both columns come out of the same loaded
dump:

```sql
select wmi, year, position, string_agg("char", '' order by "char")
  from vpic.wmiyearvalidchars
  where (wmi, year) in (('2AP',2026),('ZDM',2018))
    and position in (6, 7, 8, 11)
  group by wmi, year, position;
select '2AP' as wmi, 2026 as year, p, string_agg(distinct c, '' order by c)
  from vpic.fextractvalidcharsperwmiyear('2AP', 2026::smallint)
  where p in (7, 8, 11) group by p;
select 'ZDM' as wmi, 2018 as year, p, string_agg(distinct c, '' order by c)
  from vpic.fextractvalidcharsperwmiyear('ZDM', 2018::smallint)
  where p in (6, 8) group by p;
```

```
 source  | wmi | year | position | chars
---------+-----+------+----------+-------------------
 cache   | 2AP | 2026 |        7 | ABCDEFGHK          -- identical to extract
 extract | 2AP | 2026 |        7 | ABCDEFGHK
 cache   | 2AP | 2026 |        8 | ABCDEFGHJKLMNPST + leftover R
 extract | 2AP | 2026 |        8 | ABCDEFGHJKLMNPST
 cache   | 2AP | 2026 |       11 | CEKRSV
 extract | 2AP | 2026 |       11 | ELR
 cache   | ZDM | 2018 |        6 | BCDEFG
 extract | ZDM | 2018 |        6 | ABCDEFGHJ
 cache   | ZDM | 2018 |        8 | MNPRSTVW           -- identical to extract
 extract | ZDM | 2018 |        8 | MNPRSTVW
```

`2APCDT9R0TC111111` is the permissive shape on `(2AP, 2026)`, already listed
stale at positions 8 and 11. Schema 29298 (*Advance Tank Production Trailer
Schema for 2AE/2AP (MY2026)*) is the only schema covering that cell. No 2026
`2AP` key contributes `R` at key index 5 (VIN position 8): the keys that write
there are `****B`, `****D`, `****G`, `****J`, `****L`, `****M`, `****N`,
`****P`, `****S`, `****T`, and the bracket groups `[AB]`, `[ACFM]`, `[CDE]`,
`[EHKT]`, `[FGH]`, `[JK]`, `[PS]` — `fValidCharsInKey` over every one of them
returns zero rows for `R`. Position 11's extract is `ELR` from `*****|*E` /
`*****|*L` / `*****|*R`; the cache leftover-lists `C`, `K`, `S`, `V` there.
The VIN carries `R` at 8 and `C` at 11, so the cache accepts both and the
extract rejects both. Position 7 (`9`, charset `ABCDEFGHK` on both sides) is
invalid either way. Oracle `cntErrors = 1` (code 3); ultravin `cntErrors = 3`
(code 5). Substituting each candidate of charset `ABCDEFGHK` into position 7
of `2APCDT9R0TC111111` and asking `vpic.fVINCheckDigit` keeps only `A`
(matches the input's `0` at position 9). The oracle therefore emits Possible
Values `(7:A)` and rewrites position 7 to `A`; ultravin never enters that
rung and stamps `!` at 7, 8, and 11. Element 142 differs at `{7, 8, 11}`,
which is not a subset of the cell's `{8, 11}`.

The 2026_08 `(ZDM, 2018)` restrictive members of this class healed in dump
2026_09 when NHTSA rebuilt that cache cell; they were retired.

**The 2026-09-08 member — same `(1GT, 2023)` cell, leftover `F` instead of
`H`.** A fourth probe of the same permissive shape: `F` at position 8, so the
cache accepted it and the extract rejected it. Position 11 (`9`, charset
`1FUZ` on both sides — not a stale position) is invalid either way. Oracle
`cntErrors = 1` (code 3); ultravin `cntErrors = 2` (code 5). Substituting
each candidate of charset `1FUZ` into position 11 and asking
`vpic.fVINCheckDigit` keeps only `Z` (matches the input's `0` at position 9).
The oracle therefore emitted Possible Values `(11:Z)` and rewrote position 11
to `Z`; ultravin never entered that rung and stamped `!` at 8 and 11. Element
142 differed at `{8, 11}`, which is not a subset of the cell's `{8}`. Deleting
the cell's 68 rows inside a transaction took `tmpRowCount` to 0, so the proc
ran its own `fExtractValidCharsPerWmiYear` fallback — and the oracle then
returned codes `5,14` with Suggested VIN rewritten `!` at 8 and 11 and Possible
Values `(8:178ADKLPTY)(11:1FUZ)`, byte-for-byte with ultravin. Rolled back
afterwards; the cache was left at its shipped 8,809,229 rows. **Healed in dump
2026_11** with the same `1GD`/`1GT` rebuild.

Deleting each cell inside a transaction takes `tmpRowCount` to 0, so the proc
runs its own `fExtractValidCharsPerWmiYear` fallback — and the oracle then
returns codes `1,5,14` with the three-`!` Suggested VIN on the `2AP` VIN (78
rows), byte-for-byte with ultravin. Rolled back afterwards; the cache is left
at its shipped row count.

**Why this is not §2's enumerated class.** `scripts/parity/stale_cache.py`
excuses a divergence only when **every** VIN position the difference points at
is one that cell is actually stale at. The healed `1GD`/`1GT` cells were stale
at position 8 only. Element 142 differed at positions 8 *and* 11, and element
144 printed a group for both, so `diff_positions == {8, 11}` which is not a
subset of `{8}`. A cell stale at 8 explains the extra error at 8 and nothing
about the Suggested VIN character printed for 11 — even though 11 moved only
because 8 did. The same containment refuses the live 2026-08-30 member:
`(2AP, 2026)` is stale at `{8, 11}` and the diff names `{7, 8, 11}`. It also
refused the 2026_08 `(ZDM, 2018)` members (stale at `{5, 6, 7}`, diff naming
`{6, 8}` and `{4, 6}`), healed in dump 2026_09, and the 2026-09-08
`(1GT, 2023)` leftover-`F` member (diff naming `{8, 11}`), healed in dump
2026_11. That containment is load-bearing: otherwise any bug that happened
to share a VIN with a stale cell would be laundered as soon as one overlapping
position appeared. The defect is still the stale cell; the observation is just
one the cell list is forbidden to forgive. Matching the oracle here would mean
teaching ultravin to read that cell, which §2 already rejected.

**What ultravin does.** `errors.rs::valid_charset` recomputes from the pattern
rows. On the permissive members it does not see the cache's leftover
character, so `cntErrors > 1` and it takes code 5. On the restrictive members
it does see `J` or `A` at position 6, so `cntErrors == 1` and it takes the
check-digit rung (code 3). Both are the source-consistent answer, and both
are what the oracle itself produces once the stale cell is gone.

---

## How the answer key carries these deviations

The monthly answer key (`scripts/parity/answerkey.py`, policy in
`docs/ACCEPTANCE.md`) freezes one hash per VIN and re-checks it on every PR with
no Postgres anywhere. That works only if the key has something to say about the
VINs on this page, where the oracle's answer is the defect. It says it with two
prefixes, neither of them a hex digit:

| marker | meaning | compared by `verify`? |
|---|---|---|
| `!` | the oracle raised instead of answering, so there is no answer to freeze | no — nothing to compare against |
| `~` | the two disagreed and the disagreement was proven to be the stale-cache class, so the frozen hash is **ultravin's own** | yes |

**A `~` is a pin, not a skip.** It is the easiest thing on this page to
misread. The marker does not mean "stop checking this VIN"; it means "stop
asserting the oracle was right about it". The frozen hash is ultravin's answer,
`verify` compares it like any other, and a later change to that VIN's decode
fails exactly as a plain mismatch would — the only difference is the report,
which says ultravin moved on a documented deviation rather than that it
disagrees with the oracle. A `~` is compared **even when the VIN is also
registered** in `scripts/known_problems.json`: the registry means "do not trust
the oracle here", and ultravin's own pinned answer is not the oracle's, so
skipping it would leave those VINs with no regression cover at all. Build time
is the only place the marker can be decided, because the classification needs
the field-level diff and `verify` deliberately has no oracle to diff against.

**Every `~` is earned by counterfactual, not by argument.** `answerkey.classify`
asks two questions in order, and a VIN must pass both:

1. *Is it caused by the stale cache?* Put the stale cells back to what the
   dump's own `pattern` rows say they hold — `stale_cache.counterfactual_rows`,
   the same rolled-back freshening the sections above use as evidence — ask the
   oracle again, and require its answer to be ultravin's byte for byte. Nothing
   that fails this is ever excused, whatever else is true of it.
2. *Is it in scope for a machine excuse?* Policy rather than physics. A
   divergence confined to the error/correction elements the cache feeds may be
   excused by machine, because that is the blast radius the class is defined
   over. One that reaches the **vehicle** may not.

The six verdicts that fall out, three of which earn a `~`:

| verdict | what it means |
|---|---|
| `error-fields, cache-caused` | the diff stays inside elements 142/143/144/156/191 — the machine excuse, and the common case |
| `year flip, collapses on the oracle's year` | the vehicle is not really in dispute; once both sides agree on the model year the residue sits inside one stale cell (`stale_cache.repin_verdict`) |
| `clean-decode, registered per VIN` | a different vehicle, argued for this VIN in `scripts/known_problems.json` |
| `clean-decode, cache-caused, NOT registered` | the same thing with nobody's name on it — fails `verify`, and says so by name |
| `not reproduced by a freshened cache` | the counterfactual did not hold, so this is not the class at all — fails `verify` |
| `registered, not pinned (not compared)` | registered, but the counterfactual did not hold, so there is no defensible answer to pin — kept out of the comparison rather than silently forgiven |

**The policy line is the third row.** A clean-decode change is excused by a
*human*, one VIN at a time, never by the machine — the cell list in
`scripts/stale_cache_cells.json` may forgive only what stays inside the five
elements the cache feeds (§2). The single exception is the second row, and it
is narrow for a reason: a flip that dissolves the moment both engines agree on
the year is not a disagreement about the car, only about which year's cell was
read. The registry is read live from `scripts/known_problems.json`, never
hardcoded, so registering a VIN is what moves it from the fourth row to the
third — and retiring one moves it back.
