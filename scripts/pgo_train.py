#!/usr/bin/env python3
"""Train and merge an LLVM PGO profile against a freshly built ultravin wheel.

Installs the instrumented wheel into a throwaway venv, runs representative
library and CLI workloads with ``LLVM_PROFILE_FILE`` pointed at a temp
directory, and merges all emitted ``.profraw`` files via ``llvm-profdata``.

stdlib only, cross-platform (Linux, macOS, Windows).
"""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
import tempfile
import venv
from datetime import datetime, timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
DEFAULT_CORPUS = ROOT / "scripts" / "bench" / "corpus.txt"
FIXED_NOW = datetime(2026, 12, 31, tzinfo=timezone.utc)
FIXED_NOW_MICROS = str(int(FIXED_NOW.timestamp() * 1_000_000))

CONTRACT_VINS = [
    "1HGCM82633A004352",  # clean Honda
    "SAL00000000000000",  # single-WMI fallback
    "ZZZCM82633A004352",  # unknown WMI (error 7)
    "5UXWX7C5XBA123456",  # BMW
    "1FTFW1ET5DFC10312",  # Ford
    "JH4KA8260MC000000",  # Acura
    "SCFAAAAA7BA111111",  # correction errors (5, 14)
]


def _venv_bin(venv_dir: Path, name: str) -> Path:
    if os.name == "nt":
        return venv_dir / "Scripts" / f"{name}.exe"
    return venv_dir / "bin" / name


def _find_llvm_profdata() -> Path:
    sysroot = Path(subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip())
    exe = "llvm-profdata.exe" if os.name == "nt" else "llvm-profdata"
    matches = sorted((sysroot / "lib" / "rustlib").glob(f"*/bin/{exe}"))
    if not matches:
        msg = f"llvm-profdata not found under {sysroot / 'lib' / 'rustlib'} (install llvm-tools-preview)"
        raise FileNotFoundError(msg)
    return matches[0]


def _run_in_venv(corpus_path: Path) -> None:
    import ultravin  # noqa: PLC0415

    vins = [line.strip() for line in corpus_path.read_text(encoding="utf-8").splitlines() if line.strip()]
    if not vins:
        msg = f"empty training corpus: {corpus_path}"
        raise RuntimeError(msg)

    # Sanity-check that this wheel embeds real data, not build.rs's empty stub.
    for vin in CONTRACT_VINS:
        result = ultravin.decode(vin, now=FIXED_NOW)
        if not result.get("attributes") and vin != "ZZZCM82633A004352":
            msg = f"instrumented wheel returned empty attributes for {vin}"
            raise RuntimeError(msg)
        ultravin.decode(vin, full=True, now=FIXED_NOW)

    # Unique / cache-miss pass across all batch and JSON shapes.
    ultravin.decode_batch(vins, full=False, now=FIXED_NOW)
    ultravin.decode_batch(vins, full=True, now=FIXED_NOW)
    ultravin.decode_batch_json(vins, full=False, now=FIXED_NOW)
    ultravin.decode_batch_json(vins, full=True, now=FIXED_NOW)
    ultravin._decode_batch_jsonl(vins, full=False, now=FIXED_NOW)
    ultravin._decode_batch_jsonl(vins, full=True, now=FIXED_NOW)

    # Repeated / sorted cache-hit pass.
    hot = sorted(vins[:500]) * 20
    ultravin.decode_batch(hot, full=False, now=FIXED_NOW)
    ultravin.decode_batch(hot, full=True, now=FIXED_NOW)
    ultravin.decode_batch_json(hot, full=False, now=FIXED_NOW)
    ultravin._decode_batch_jsonl(hot, full=False, now=FIXED_NOW)


def _train_wheel(wheel: Path, out: Path, corpus: Path) -> None:
    if not wheel.is_file():
        msg = f"wheel not found: {wheel}"
        raise FileNotFoundError(msg)
    if not corpus.is_file():
        msg = f"corpus not found: {corpus}"
        raise FileNotFoundError(msg)

    llvm_profdata = _find_llvm_profdata()
    with tempfile.TemporaryDirectory(prefix="ultravin-pgo-") as tmp:
        tmp_dir = Path(tmp)
        venv_dir = tmp_dir / "venv"
        raw_dir = tmp_dir / "raw"
        raw_dir.mkdir()

        venv.EnvBuilder(with_pip=True).create(venv_dir)
        py = _venv_bin(venv_dir, "python")
        cli = _venv_bin(venv_dir, "ultravin")

        subprocess.run(
            [str(py), "-m", "pip", "install", "--quiet", "--no-deps", "--no-index", str(wheel.resolve())],
            check=True,
        )

        # Copy self into the temp dir so repo python/ultravin never shadows the installed wheel.
        driver_copy = tmp_dir / "pgo_train.py"
        shutil.copy2(Path(__file__).resolve(), driver_copy)

        prof_env = {
            **os.environ,
            "LLVM_PROFILE_FILE": f"{raw_dir.as_posix()}/pgo-%p-%m.profraw",
            "ULTRAVIN_NOW_MICROS": FIXED_NOW_MICROS,
        }

        subprocess.run(
            [str(py), str(driver_copy), "--in-venv", "--corpus", str(corpus.resolve())],
            cwd=tmp_dir,
            env=prof_env,
            check=True,
        )

        # Exercise the shipped Rust CLI entry point as well.
        cli_input = tmp_dir / "cli_vins.txt"
        lines = [line.strip() for line in corpus.read_text(encoding="utf-8").splitlines() if line.strip()][:1000]
        cli_input.write_text("\n".join(lines) + "\n", encoding="utf-8")
        subprocess.run(
            [str(cli), "decode-batch", "--jsonl", str(cli_input)],
            cwd=tmp_dir,
            env=prof_env,
            stdout=subprocess.DEVNULL,
            check=True,
        )
        subprocess.run(
            [str(cli), "decode-batch", str(cli_input)],
            cwd=tmp_dir,
            env=prof_env,
            stdout=subprocess.DEVNULL,
            check=True,
        )

        profraws = sorted(p for p in raw_dir.glob("*.profraw") if p.stat().st_size > 0)
        if not profraws:
            msg = f"no non-empty .profraw files produced in {raw_dir}"
            raise RuntimeError(msg)

        out.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(
            [str(llvm_profdata), "merge", "-o", str(out.resolve()), *(str(p) for p in profraws)],
            check=True,
        )
        if not out.is_file() or out.stat().st_size == 0:
            msg = f"merged profdata missing or empty: {out}"
            raise RuntimeError(msg)

        size_mib = out.stat().st_size / (1024 * 1024)
        print(f"pgo: merged {len(profraws)} profraw file(s) -> {out} ({size_mib:.2f} MiB)")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Train and merge an LLVM PGO profile for an ultravin wheel.")
    parser.add_argument("wheel", nargs="?", type=Path, help="Path to the instrumented .whl artifact.")
    parser.add_argument("--out", type=Path, help="Output path for the merged .profdata file.")
    parser.add_argument("--corpus", type=Path, default=DEFAULT_CORPUS, help="VIN training corpus (one per line).")
    parser.add_argument("--in-venv", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args(argv)

    if args.in_venv:
        _run_in_venv(args.corpus)
        return 0
    if args.wheel is None or args.out is None:
        parser.error("wheel and --out are required")
    _train_wheel(args.wheel, args.out, args.corpus)
    return 0


if __name__ == "__main__":
    sys.exit(main())
