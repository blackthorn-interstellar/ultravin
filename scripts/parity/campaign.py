"""Comprehensive, resumable, detached parity campaign across the 5-oracle pool.

Two engines, run as separate chunked processes (one `run --engine` each):
  - systematic: backward model-year march YEAR_HI -> YEAR_LO, 3 years in flight,
    exhaustive per year (every WMI x schema x distinct keys). Hard-complete.
  - covfuzz:    coverage-guided fuzzer (ultravin is the coverage signal, includes
    truncation so it subsumes plain fuzz); only coverage-expanding VINs reach the
    oracle; runs until coverage saturates.

Each `run` works for --max-seconds, then checkpoints and exits: 0 = more to do,
42 = engine done. A supervisor restarts it, so it resumes after any kill. State,
per-engine fail logs (JSONL), and status-<engine>.json live under --dir.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import random
import re
import tempfile
import time
from multiprocessing import Pool, Queue
from pathlib import Path
from typing import Any

import ultravin

from scripts.parity import brutal, generator, normalize, oracle

YEAR_HI = 2027  # current model year + 2 (decode cap)
YEAR_LO = 1980  # earliest yearfrom in the data
COV_SATURATE = 2_000_000  # covfuzz done after this many consecutive no-new-coverage tries
INFRA_STREAK_ABORT = 25  # consecutive connection errors = the oracle is down, stop logging a dead socket

INFRA_ERROR_RE = re.compile(
    r"connection is closed|server closed the connection|consuming input failed|connection refused",
    re.IGNORECASE,
)


def is_infra_error(record: dict[str, Any]) -> bool:
    """A dead-oracle artifact (socket/connection failure), not a parity signal."""
    return bool(INFRA_ERROR_RE.search(record.get("error") or ""))


# --------------------------------------------------------------------------- #
# Worker: each holds one oracle connection (round-robin over the engine's ports)
# --------------------------------------------------------------------------- #
_conn: Any = None


def _winit(q: Queue) -> None:
    import psycopg  # noqa: PLC0415  (lazy: keep optional deps optional)
    from psycopg.rows import dict_row  # noqa: PLC0415  (lazy: keep optional deps optional)

    global _conn
    _conn = psycopg.connect(q.get(), row_factory=dict_row, autocommit=True)  # ty: ignore[invalid-argument-type]


def _check(case: dict[str, Any]) -> tuple[str, dict[str, Any] | None]:
    vin, eng = case["vin"], case["engine"]
    try:
        o = [normalize.from_oracle(r) for r in oracle.decode(_conn, vin)]
        m = normalize.ultravin_rows(ultravin.decode(vin, full=True))
        d = normalize.diff_rows(o, m)
    except Exception as e:  # noqa: BLE001
        return (vin, {"vin": vin, "engine": eng, "error": repr(e)[:200]})
    if d["ok"]:
        return (vin, None)
    try:
        fp: dict[str, Any] | None = normalize.fingerprint(d)
    except TypeError:
        fp = None
    return (
        vin,
        {
            "vin": vin,
            "engine": eng,
            "fingerprint": fp,
            "field_diffs": d["field_diffs"][:30],
            "missing": [r["element_id"] for r in d["missing"]],
            "extra": [r["element_id"] for r in d["extra"]],
        },
    )


def _pool(ports: list[int], workers: int):
    q: Queue = Queue()
    for i in range(workers):
        q.put(f"host=localhost port={ports[i % len(ports)]} dbname=vpic user=postgres password=postgres")
    return Pool(workers, initializer=_winit, initargs=(q,))


# --------------------------------------------------------------------------- #
# systematic engine: 3-year-concurrent backward march
# --------------------------------------------------------------------------- #
def _year_rows(conn: Any, year: int) -> list[dict[str, Any]]:
    """All (wmi, keys) for a model year, deterministic order. ~80-230k rows."""
    with conn.cursor() as cur:
        cur.execute(
            "select w.wmi as wmi, p.keys as keys from vpic.wmi w "
            "join vpic.wmi_vinschema wvs on wvs.wmiid=w.id "
            "  and %s between wvs.yearfrom and coalesce(wvs.yearto,2999) "
            "join (select distinct vinschemaid, keys from vpic.pattern) p "
            "  on p.vinschemaid=wvs.vinschemaid "
            "order by w.id, wvs.vinschemaid, p.keys",
            (year,),
        )
        return cur.fetchall()


def systematic_producer(state: dict[str, Any], enum_conn: Any, deadline: float):
    active = state["active"]

    def ensure() -> None:
        while len(active) < 3 and state["next_year"] >= YEAR_LO:
            active.append({"year": state["next_year"], "offset": 0})
            state["next_year"] -= 1

    ensure()
    rows = {a["year"]: _year_rows(enum_conn, a["year"]) for a in active}
    while active:
        if time.time() > deadline:
            return
        for a in list(active):
            r = rows[a["year"]]
            if a["offset"] >= len(r):
                state["done_years"].append(a["year"])
                active.remove(a)
                rows.pop(a["year"], None)
                ensure()
                for na in active:
                    if na["year"] not in rows:
                        rows[na["year"]] = _year_rows(enum_conn, na["year"])
                continue
            row = r[a["offset"]]
            a["offset"] += 1
            vin = generator.build_vin(row["wmi"], row["keys"], a["year"])
            if vin is None:  # the WMI or keys force an I/O/Q: not a VIN
                continue
            yield {"vin": vin, "engine": "systematic"}


# --------------------------------------------------------------------------- #
# covfuzz engine: coverage-guided (with truncation), persists coverage to resume
# --------------------------------------------------------------------------- #
def _edge_key(edge: tuple) -> int:
    """Stable 64-bit id for a coverage edge. Deliberately not built-in hash(): str hashing is
    randomized per process by PYTHONHASHSEED, and these keys are persisted and compared across runs."""
    return int.from_bytes(hashlib.blake2b(repr(edge).encode(), digest_size=8).digest(), "big")


def _load_cov(covf: Path) -> dict[str, Any]:
    """The covfuzz resume cache: private to this script, in the gitignored campaign/ dir."""
    saved = json.loads(covf.read_text()) if covf.exists() else {"seen": [], "corpus": []}
    return {"seen": set(saved["seen"]), "corpus": saved["corpus"]}


def _atomic_write(path: Path, text: str) -> None:
    """Write via sibling temp file + os.replace so a mid-write kill cannot corrupt checkpoints."""
    fd, tmp_name = tempfile.mkstemp(dir=path.parent, prefix=f".{path.name}.", suffix=".tmp")
    tmp = Path(tmp_name)
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as fh:
            fh.write(text)
            fh.flush()
        os.replace(tmp, path)
    except BaseException:
        tmp.unlink(missing_ok=True)
        raise


def _save_cov(covf: Path, cov: dict[str, Any]) -> None:
    _atomic_write(covf, json.dumps({"seen": sorted(cov["seen"]), "corpus": cov["corpus"]}))


def covfuzz_producer(state: dict[str, Any], cov: dict[str, Any], pending: dict[str, set[int]], deadline: float):
    rng = random.Random(98765 + state["counter"])
    if not cov["corpus"]:
        cov["corpus"] = brutal._seed_corpus(800)
    vds = [3, 4, 5, 6, 7]
    while True:
        if time.time() > deadline or state["saturated"]:
            return
        state["counter"] += 1
        base = rng.choice(cov["corpus"])
        if rng.random() < 0.15:
            cand = base[: rng.choice([8, 11, 14, 16])]  # truncation -> subsumes plain fuzz
        else:
            vinl = list(base)
            for _ in range(rng.choice([1, 1, 2])):
                vinl[rng.choice([*vds, 9])] = rng.choice(brutal.VIN_ALPHABET)
            if rng.random() < 0.2:
                vinl[rng.randrange(17)] = rng.choice(brutal.ALL_CHARS)
            elif rng.random() < 0.5:
                vinl[8] = "0"
                vinl[8] = generator.check_digit(vinl)
            cand = "".join(vinl)
        try:
            edges = brutal.ultravin_coverage(cand)
        except ValueError:  # a bad candidate must not kill the loop
            continue
        new = {_edge_key(e) for e in edges} - cov["seen"]
        if new:
            cov["seen"] |= new
            pending[cand] = new
            if len(cand) == 17:
                cov["corpus"].append(cand)
                if len(cov["corpus"]) > 60000:
                    cov["corpus"].pop(rng.randrange(len(cov["corpus"])))
            state["since_new"] = 0
            yield {"vin": cand, "engine": "covfuzz"}
        else:
            state["since_new"] += 1
            if state["since_new"] > COV_SATURATE:
                state["saturated"] = True
                return


# --------------------------------------------------------------------------- #
def _status(
    eng: str, state: dict[str, Any], cov: dict[str, Any] | None, chunk_tested: int, elapsed: float
) -> dict[str, Any]:
    base = {
        "engine": eng,
        "total_tested": state["tested"],
        "total_failures": state["failures"],
        "chunk_tested": chunk_tested,
        "chunk_rate_per_s": round(chunk_tested / elapsed, 1) if elapsed > 0 else 0,
    }
    if eng == "systematic":
        base |= {
            "years_done": len(state["done_years"]),
            "active_years": [a["year"] for a in state["active"]],
            "next_year": state["next_year"],
        }
    else:
        base |= {
            "candidates_tried": state["counter"],
            "since_new_coverage": state["since_new"],
            "coverage_edges": len(cov["seen"]) if cov else 0,
            "saturated": state["saturated"],
        }
    return base


def cmd_run(args: argparse.Namespace) -> int:
    d = Path(args.dir)
    d.mkdir(parents=True, exist_ok=True)
    eng = args.engine
    statef = d / f"state-{eng}.json"
    faill = d / f"fails-{eng}.jsonl"
    ports = [int(p) for p in args.ports.split(",")]
    deadline = time.time() + args.max_seconds

    cov: dict[str, Any] | None = None
    enum_conn: Any = None
    # Edges of VINs yielded but not yet answered: Pool.imap drains the producer far
    # ahead of the oracle, so these are not checkpointed as seen until a result lands.
    pending: dict[str, set[int]] = {}
    state: dict[str, Any]
    if eng == "systematic":
        enum_dsn = f"host=localhost port={ports[0]} dbname=vpic user=postgres password=postgres"
        enum_conn = oracle.connect(dsn=enum_dsn)
        state = (
            json.loads(statef.read_text())
            if statef.exists()
            else {
                "next_year": oracle.current_year(enum_conn) + 2,
                "active": [],
                "done_years": [],
                "tested": 0,
                "failures": 0,
            }
        )
        prod = systematic_producer(state, enum_conn, deadline)
        done_fn = lambda: state["next_year"] < YEAR_LO and not state["active"]  # noqa: E731
    else:
        state = (
            json.loads(statef.read_text())
            if statef.exists()
            else {"counter": 0, "since_new": 0, "saturated": False, "tested": 0, "failures": 0}
        )
        # Saturation holds for one run: the checkpoint outlives decoder changes,
        # which can open coverage the previous decoder lacked.
        if state["saturated"]:
            state |= {"saturated": False, "since_new": 0}
        covf = d / "coverage.json"
        cov = _load_cov(covf)
        prod = covfuzz_producer(state, cov, pending, deadline)
        done_fn = lambda: state["saturated"]  # noqa: E731

    def persist() -> None:
        _atomic_write(statef, json.dumps(state))
        if cov is not None:
            _save_cov(d / "coverage.json", {**cov, "seen": cov["seen"].difference(*pending.values())})
        _atomic_write(d / f"status-{eng}.json", json.dumps(_status(eng, state, cov, tested, time.time() - t0)))

    fh = open(faill, "a")  # noqa: SIM115
    t0 = last = time.time()
    tested = 0
    infra_streak = 0
    try:
        with _pool(ports, args.workers) as pool:
            for vin, fail in pool.imap_unordered(_check, prod, chunksize=4):
                tested += 1
                state["tested"] += 1
                if fail is None or not is_infra_error(fail):
                    pending.pop(vin, None)
                if fail is not None:
                    state["failures"] += 1
                    fh.write(json.dumps(fail) + "\n")
                    infra_streak = infra_streak + 1 if is_infra_error(fail) else 0
                    if infra_streak >= INFRA_STREAK_ABORT:
                        print(
                            f"[campaign:{eng}] aborting chunk: {infra_streak} consecutive oracle "
                            "connection errors — the oracle is down, not diverging",
                            flush=True,
                        )
                        break
                else:
                    infra_streak = 0
                now = time.time()
                if now - last > 30:
                    fh.flush()
                    persist()
                    last = now
                if now > deadline:
                    break
    finally:
        fh.flush()
        fh.close()
        if enum_conn is not None:
            enum_conn.close()
        persist()
    done = done_fn()
    print(
        f"[campaign:{eng}] chunk tested={tested} total={state['tested']} fails={state['failures']} done={done}",
        flush=True,
    )
    return 42 if done else 0


def main(argv: list[str] | None = None) -> int:
    ap = argparse.ArgumentParser(description="Comprehensive resumable parity campaign.")
    sub = ap.add_subparsers(dest="cmd", required=True)
    r = sub.add_parser("run", help="run one chunk of one engine")
    r.add_argument("--engine", required=True, choices=["systematic", "covfuzz"])
    r.add_argument("--ports", required=True, help="comma list of oracle ports for this engine")
    r.add_argument("--workers", type=int, default=6)
    r.add_argument("--max-seconds", type=int, default=1800, dest="max_seconds")
    r.add_argument("--dir", default="campaign")
    args = ap.parse_args(argv)
    if args.cmd == "run":
        return cmd_run(args)
    return 1


if __name__ == "__main__":
    raise SystemExit(main())
