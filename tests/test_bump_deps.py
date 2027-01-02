import io
import json
from datetime import datetime, timedelta, timezone

import pytest

# bump_deps is nightly-CI tooling and runs on a current python there; the
# library floor (3.10) predates tomllib, so skip rather than fail collection.
pytest.importorskip("tomllib")

from scripts import bump_deps  # noqa: E402
from scripts.bump_deps import (  # noqa: E402
    advisories,
    deps,
    fix_notes,
    markdown_moves,
    moves,
    only_metadata_changed,
    plan,
    uv_exemptions,
    versions,
)

NOW = datetime(2026, 8, 7, tzinfo=timezone.utc)
CUTOFF = NOW - timedelta(days=7)
OLD_AGE = NOW - timedelta(days=90)
YOUNG_AGE = NOW - timedelta(days=2)

LOCK_OLD = """
[[package]]
name = "serde"
version = "1.0.100"

[[package]]
name = "libc"
version = "0.2.1"

[[package]]
name = "syn"
version = "1.0.0"

[[package]]
name = "syn"
version = "2.0.0"
"""

LOCK_NEW = """
[[package]]
name = "serde"
version = "1.0.200"

[[package]]
name = "libc"
version = "0.2.1"

[[package]]
name = "syn"
version = "1.0.0"

[[package]]
name = "syn"
version = "2.0.5"

[[package]]
name = "brandnew"
version = "0.1.0"
"""


def test_versions_collects_duplicate_names():
    v = versions(LOCK_OLD)
    assert v["syn"] == {"1.0.0", "2.0.0"}
    assert v["serde"] == {"1.0.100"}


def test_versions_skips_the_versionless_editable_root():
    v = versions('[[package]]\nname = "ultravin"\nsource = { editable = "." }\n')
    assert v == {}


def test_moves_splits_clean_from_unclean():
    clean, unclean = moves(versions(LOCK_OLD), versions(LOCK_NEW))
    assert ("serde", "1.0.100", "1.0.200") in clean
    assert ("syn", "2.0.0", "2.0.5") in clean  # one left, one arrived — still clean
    assert ("brandnew", {"0.1.0"}) in unclean
    assert all(name != "libc" for name, *_ in clean)  # unchanged pin is not a move


def test_plan_reverts_young_and_unknown_clean_moves():
    clean = [("serde", "1.0.100", "1.0.200"), ("syn", "2.0.0", "2.0.5")]
    ages: dict[tuple[str, str], datetime | None] = {("serde", "1.0.200"): YOUNG_AGE, ("syn", "2.0.5"): OLD_AGE}
    reverts, pinned, blockers = plan(clean, [], ages, CUTOFF, {})
    assert reverts == [("serde", "1.0.100", "1.0.200")]
    assert (pinned, blockers) == ({}, [])

    reverts, _, blockers = plan(clean, [], {("syn", "2.0.5"): OLD_AGE}, CUTOFF, {})
    assert reverts == [("serde", "1.0.100", "1.0.200")]  # unknown age fails closed
    assert blockers == []


def test_plan_blocks_on_young_or_unknown_unclean_arrivals():
    unclean = [("brandnew", {"0.1.0"})]
    *_, blockers = plan([], unclean, {("brandnew", "0.1.0"): YOUNG_AGE}, CUTOFF, {})
    assert blockers == [("brandnew", "0.1.0")]
    *_, blockers = plan([], unclean, {}, CUTOFF, {})
    assert blockers == [("brandnew", "0.1.0")]
    *_, blockers = plan([], unclean, {("brandnew", "0.1.0"): OLD_AGE}, CUTOFF, {})
    assert blockers == []


def test_plan_still_abandons_when_no_mover_can_withdraw_the_young_crate():
    """The fallback: nothing in the tree bumped into `brandnew`, so nothing can drop it."""
    clean, unclean = moves(versions(LOCK_OLD), versions(LOCK_NEW))
    ages: dict[tuple[str, str], datetime | None] = {
        ("serde", "1.0.200"): OLD_AGE,
        ("syn", "2.0.5"): OLD_AGE,
        ("brandnew", "0.1.0"): YOUNG_AGE,
    }
    reverts, pinned, blockers = plan(clean, unclean, ages, CUTOFF, deps(LOCK_NEW))
    assert blockers == [("brandnew", "0.1.0")]
    assert (reverts, pinned) == ([], {})


# The shape that stalled the lane: an eligible parent (regex) bumps and pins a
# young transitive (regex-automata) that therefore cannot be reverted alone,
# while two unrelated eligible crates wait behind it.
DEPS_LOCK_OLD = """
[[package]]
name = "serde"
version = "1.0.100"

[[package]]
name = "clap"
version = "4.0.0"

[[package]]
name = "regex"
version = "1.12.4"
dependencies = [
 "regex-automata",
]

[[package]]
name = "regex-automata"
version = "0.4.14"
dependencies = [
 "regex-syntax 0.8.7",
]

[[package]]
name = "regex-syntax"
version = "0.8.7"
"""

DEPS_LOCK_NEW = """
[[package]]
name = "serde"
version = "1.0.200"

[[package]]
name = "clap"
version = "4.1.0"

[[package]]
name = "regex"
version = "1.13.1"
dependencies = [
 "regex-automata",
]

[[package]]
name = "regex-automata"
version = "0.4.18"
dependencies = [
 "regex-syntax 0.8.9",
]

[[package]]
name = "regex-syntax"
version = "0.8.9"
"""

DEPS_AGES: dict[tuple[str, str], datetime | None] = {
    ("serde", "1.0.200"): OLD_AGE,
    ("clap", "4.1.0"): OLD_AGE,
    ("regex", "1.13.1"): OLD_AGE,
    ("regex-automata", "0.4.18"): OLD_AGE,
    ("regex-syntax", "0.8.9"): OLD_AGE,
}


def test_deps_reads_name_level_edges():
    graph = deps(DEPS_LOCK_NEW)
    assert graph["regex"] == {"regex-automata"}
    assert graph["regex-automata"] == {"regex-syntax"}  # the "name version" entry loses its version
    assert graph["serde"] == set()


def test_deps_unions_the_edges_of_every_version_of_a_name():
    lock = """
[[package]]
name = "syn"
version = "1.0.0"
dependencies = ["quote"]

[[package]]
name = "syn"
version = "2.0.0"
dependencies = ["proc-macro2"]
"""
    assert deps(lock)["syn"] == {"quote", "proc-macro2"}


def test_plan_reverts_the_parent_that_pins_a_young_transitive():
    clean, unclean = moves(versions(DEPS_LOCK_OLD), versions(DEPS_LOCK_NEW))
    ages = DEPS_AGES | {("regex-automata", "0.4.18"): YOUNG_AGE}
    reverts, pinned, blockers = plan(clean, unclean, ages, CUTOFF, deps(DEPS_LOCK_NEW))
    assert blockers == []  # no abandon: the parent is revertible
    assert pinned == {"regex": ["regex-automata 0.4.18"]}
    assert reverts == [("regex", "1.12.4", "1.13.1"), ("regex-automata", "0.4.14", "0.4.18")]
    # the eligible crates — including a sibling that merely moved — still ship
    assert {"serde", "clap", "regex-syntax"}.isdisjoint({n for n, *_ in reverts})


def test_plan_walks_dependents_transitively():
    clean, unclean = moves(versions(DEPS_LOCK_OLD), versions(DEPS_LOCK_NEW))
    ages = DEPS_AGES | {("regex-syntax", "0.8.9"): YOUNG_AGE}
    reverts, pinned, blockers = plan(clean, unclean, ages, CUTOFF, deps(DEPS_LOCK_NEW))
    assert blockers == []
    assert pinned == {"regex": ["regex-syntax 0.8.9"], "regex-automata": ["regex-syntax 0.8.9"]}
    assert [n for n, *_ in reverts] == ["regex", "regex-automata", "regex-syntax"]  # dependents first


def test_plan_withdraws_a_young_new_crate_by_reverting_the_parent_that_pulled_it():
    """A young *unclean* arrival is not a blocker when a mover above it can drop it."""
    new = DEPS_LOCK_NEW.replace(' "regex-automata",\n', ' "regex-automata",\n "memchr",\n')
    new += '\n[[package]]\nname = "memchr"\nversion = "2.7.6"\n'
    clean, unclean = moves(versions(DEPS_LOCK_OLD), versions(new))
    assert unclean == [("memchr", {"2.7.6"})]
    ages = DEPS_AGES | {("memchr", "2.7.6"): YOUNG_AGE}
    reverts, pinned, blockers = plan(clean, unclean, ages, CUTOFF, deps(new))
    assert blockers == []
    assert pinned == {"regex": ["memchr 2.7.6"]}
    assert reverts == [("regex", "1.12.4", "1.13.1")]


UV_LOCK_HEAD = """
version = 1
revision = 3
requires-python = ">=3.10"

[[package]]
name = "ruff"
version = "0.16.1"
"""

# What `uv lock --upgrade --exclude-newer` writes on a night nothing resolved
# differently: the same pins, plus the cutoff it was handed.
UV_LOCK_STANZA_ONLY = UV_LOCK_HEAD.replace(
    'requires-python = ">=3.10"\n',
    'requires-python = ">=3.10"\n\n[options]\nexclude-newer = "2026-08-01T09:19:41Z"\n',
)


def test_only_metadata_changed_spots_the_exclude_newer_stanza():
    assert only_metadata_changed(UV_LOCK_HEAD, UV_LOCK_STANZA_ONLY)


def test_only_metadata_changed_lets_a_real_pin_move_through():
    bumped = UV_LOCK_STANZA_ONLY.replace('version = "0.16.1"', 'version = "0.16.2"')
    assert not only_metadata_changed(UV_LOCK_HEAD, bumped)


def test_only_metadata_changed_ignores_an_untouched_lockfile():
    assert not only_metadata_changed(UV_LOCK_HEAD, UV_LOCK_HEAD)


def test_only_metadata_changed_spots_a_dropped_package():
    dropped = UV_LOCK_HEAD.replace('name = "ruff"\nversion = "0.16.1"\n', "")
    assert not only_metadata_changed(UV_LOCK_HEAD, dropped)


def test_uv_exemptions_reads_per_package_cooldown_overrides():
    assert uv_exemptions(UV_LOCK_HEAD) == {}
    with_override = UV_LOCK_STANZA_ONLY + '[options.exclude-newer-package]\npyarrow = "2026-12-31T00:00:00Z"\n'
    assert uv_exemptions(with_override) == {"pyarrow": "2026-12-31T00:00:00Z"}


def test_cmd_cooldown_relocks_to_drop_unearned_uv_exemptions(monkeypatch, tmp_path):
    monkeypatch.setattr(bump_deps, "ROOT", tmp_path)
    (tmp_path / "Cargo.lock").write_text("")
    lock = (
        UV_LOCK_HEAD
        + '[options.exclude-newer-package]\npyarrow = "2026-12-31T00:00:00Z"\njinja2 = "2026-12-31T00:00:00Z"\n'
    )
    (tmp_path / "uv.lock").write_text(lock)
    monkeypatch.setattr(
        bump_deps,
        "lock_moves",
        lambda path: ([("jinja2", "3.1.2", "3.1.3")], []) if path == "uv.lock" else ([], []),
    )
    monkeypatch.setattr(bump_deps, "cleared", lambda eco, clean: {"jinja2": ["GHSA-1"]} if eco == "PyPI" else {})
    monkeypatch.setattr(bump_deps, "yanked", lambda clean: {})
    ran: list[list[str]] = []

    def fake_sh(cmd, *, capture=False):
        ran.append(cmd)

        class _Res:
            stdout = UV_LOCK_HEAD

        return _Res()

    monkeypatch.setattr(bump_deps, "sh", fake_sh)
    report = tmp_path / "report.md"
    assert bump_deps.cmd_cooldown(bump_deps.argparse.Namespace(days=7, report=str(report))) == 0
    assert ["uv", "lock", "--upgrade", "--exclude-newer-package=jinja2=2026-12-31T00:00:00Z"] in ran


def test_cmd_cooldown_keeps_uv_lock_when_only_earned_exemptions_exist(monkeypatch, tmp_path):
    monkeypatch.setattr(bump_deps, "ROOT", tmp_path)
    (tmp_path / "Cargo.lock").write_text("")
    lock = UV_LOCK_HEAD + '[options.exclude-newer-package]\njinja2 = "2026-12-31T00:00:00Z"\n'
    (tmp_path / "uv.lock").write_text(lock)
    monkeypatch.setattr(
        bump_deps,
        "lock_moves",
        lambda path: ([("jinja2", "3.1.2", "3.1.3")], []) if path == "uv.lock" else ([], []),
    )
    monkeypatch.setattr(bump_deps, "cleared", lambda eco, clean: {"jinja2": ["GHSA-1"]} if eco == "PyPI" else {})
    monkeypatch.setattr(bump_deps, "yanked", lambda clean: {})
    ran: list[list[str]] = []

    def fake_sh(cmd, *, capture=False):
        ran.append(cmd)

        class _Res:
            stdout = UV_LOCK_HEAD

        return _Res()

    monkeypatch.setattr(bump_deps, "sh", fake_sh)
    report = tmp_path / "report.md"
    assert bump_deps.cmd_cooldown(bump_deps.argparse.Namespace(days=7, report=str(report))) == 0
    assert all(cmd[:2] != ["uv", "lock"] for cmd in ran)


def test_markdown_moves_renders_table_and_empty_case():
    md = markdown_moves([("serde", "1.0.100", "1.0.200")], [("brandnew", {"0.1.0"})])
    assert "| serde | 1.0.100 | 1.0.200 |" in md
    assert "| brandnew | — | 0.1.0 |" in md
    assert markdown_moves([], []) == "nothing to bump\n"


def test_plan_ships_a_young_security_fix_and_its_dependent():
    clean = [("rustls", "0.23.45", "0.23.46"), ("ureq", "3.4.1", "3.4.2")]
    ages: dict[tuple[str, str], datetime | None] = {("rustls", "0.23.46"): YOUNG_AGE, ("ureq", "3.4.2"): OLD_AGE}
    graph = {"ureq": {"rustls"}}
    reverts, pinned, _ = plan(clean, [], ages, CUTOFF, graph)
    assert {n for n, *_ in reverts} == {"rustls", "ureq"}  # without the exemption both wait
    reverts, pinned, blockers = plan(clean, [], ages, CUTOFF, graph, fixes={"rustls"})
    assert (reverts, pinned, blockers) == ([], {}, [])


def test_plan_does_not_blame_a_mover_for_a_young_crate_behind_an_unmoved_one():
    """2026-10-20: the rustls-webpki fix was held back for a young `cc` reached via `ring`, which never moved."""
    clean = [("rustls-webpki", "0.103.15", "0.103.16"), ("cc", "1.5.1", "1.9.0")]
    ages: dict[tuple[str, str], datetime | None] = {
        ("rustls-webpki", "0.103.16"): YOUNG_AGE,
        ("cc", "1.9.0"): YOUNG_AGE,
    }
    graph = {"rustls-webpki": {"ring"}, "ring": {"cc"}}
    reverts, pinned, blockers = plan(clean, [], ages, CUTOFF, graph, fixes={"rustls-webpki"})
    assert (reverts, pinned, blockers) == ([("cc", "1.5.1", "1.9.0")], {}, [])


def test_plan_ships_a_security_fix_that_merely_reaches_a_young_crate():
    """2026-11-26: parquet 59.3.3 (RUSTSEC-2026-0595) was reverted for nine nights as a
    dependent of a young `ahash` it never required."""
    clean = [("parquet", "59.3.2", "59.3.3"), ("ahash", "0.8.12", "0.8.14")]
    ages: dict[tuple[str, str], datetime | None] = {("parquet", "59.3.3"): OLD_AGE, ("ahash", "0.8.14"): YOUNG_AGE}
    graph = {"parquet": {"ahash"}}
    reverts, pinned, _ = plan(clean, [], ages, CUTOFF, graph)
    assert {n for n, *_ in reverts} == {"parquet", "ahash"}  # without the exemption both wait
    reverts, pinned, blockers = plan(clean, [], ages, CUTOFF, graph, fixes={"parquet"})
    assert (reverts, pinned, blockers) == ([("ahash", "0.8.12", "0.8.14")], {}, [])


def test_reapply_fixes_moves_only_the_fixes_the_cooldown_took_out(monkeypatch, tmp_path):
    (tmp_path / "Cargo.lock").write_text(
        '[[package]]\nname = "parquet"\nversion = "59.3.2"\n\n[[package]]\nname = "rustls"\nversion = "0.23.46"\n'
    )
    monkeypatch.setattr(bump_deps, "ROOT", tmp_path)
    ran: list[list[str]] = []
    monkeypatch.setattr(bump_deps, "sh", lambda cmd, **_: ran.append(cmd))
    bump_deps.reapply_fixes([("parquet", "59.3.2", "59.3.3"), ("rustls", "0.23.45", "0.23.46")])
    assert ran == [["cargo", "update", "-p", "parquet@59.3.2", "--precise", "59.3.3"]]


def _osv(monkeypatch: pytest.MonkeyPatch, payload: object) -> list[dict]:
    sent: list[dict] = []

    def urlopen(req, timeout):
        sent.append(json.loads(req.data))
        if isinstance(payload, Exception):
            raise payload
        return io.BytesIO(json.dumps(payload).encode())

    monkeypatch.setattr(bump_deps.urllib.request, "urlopen", urlopen)
    return sent


def test_advisories_names_only_the_vulnerable_pins(monkeypatch):
    sent = _osv(monkeypatch, {"results": [{"vulns": [{"id": "RUSTSEC-1"}, {"id": "RUSTSEC-2"}]}, {}]})
    found = advisories("crates.io", [("rustls", "0.23.45"), ("serde", "1.0.200")])
    assert found == {"rustls": ["RUSTSEC-1", "RUSTSEC-2"]}
    assert sent[0]["queries"][0] == {"package": {"name": "rustls", "ecosystem": "crates.io"}, "version": "0.23.45"}


def test_advisories_keeps_the_cooldown_when_osv_is_down(monkeypatch):
    _osv(monkeypatch, OSError("unreachable"))
    assert advisories("PyPI", [("jinja2", "3.1.2")]) == {}


def test_cleared_exempts_only_a_move_that_drops_an_advisory(monkeypatch):
    """chrono's unmaintained notice covers every release: a new chrono clears nothing and must wait."""
    unmaintained = {"vulns": [{"id": "RUSTSEC-2026-0543"}]}
    sent = _osv(monkeypatch, {"results": [{"vulns": [{"id": "RUSTSEC-2026-0595"}]}, unmaintained, {}, unmaintained]})
    found = bump_deps.cleared("crates.io", [("parquet", "59.3.2", "59.3.3"), ("chrono", "0.4.45", "0.4.46")])
    assert found == {"parquet": ["RUSTSEC-2026-0595"]}
    assert [q["version"] for q in sent[0]["queries"]] == ["59.3.2", "0.4.45", "59.3.3", "0.4.46"]


def test_cleared_keeps_the_cooldown_when_osv_is_down(monkeypatch):
    _osv(monkeypatch, OSError("unreachable"))
    assert bump_deps.cleared("crates.io", [("parquet", "59.3.2", "59.3.3")]) == {}


def test_fix_notes_name_the_advisories_behind_each_exemption():
    notes = fix_notes({"rustls": ["RUSTSEC-1"]}, [("rustls", "0.23.45", "0.23.46"), ("serde", "1", "2")])
    assert notes == ["`rustls` 0.23.45 → 0.23.46 skipped the cooldown: it clears RUSTSEC-1"]


def test_uv_fixes_prints_one_flag_per_vulnerable_package(monkeypatch, tmp_path, capsys):
    (tmp_path / "uv.lock").write_text(
        '[[package]]\nname = "jinja2"\nversion = "3.1.2"\n\n[[package]]\nname = "ruff"\nversion = "0.17.0"\n'
    )
    monkeypatch.setattr(bump_deps, "ROOT", tmp_path)
    _osv(monkeypatch, {"results": [{"vulns": [{"id": "GHSA-x"}]}, {}]})
    assert bump_deps.main(["uv-fixes"]) == 0
    out = capsys.readouterr().out.splitlines()
    assert len(out) == 1
    assert out[0].startswith("--exclude-newer-package=jinja2=")


def _crates_io(monkeypatch: pytest.MonkeyPatch, versions: dict[str, list[dict]]) -> None:
    monkeypatch.setattr(bump_deps.time, "sleep", lambda _: None)

    def urlopen(req, timeout):
        name = req.full_url.split("/")[-2]
        if name not in versions:
            raise OSError("unreachable")
        return io.BytesIO(json.dumps({"versions": versions[name]}).encode())

    monkeypatch.setattr(bump_deps.urllib.request, "urlopen", urlopen)


def test_yanked_exempts_only_a_move_off_a_yanked_pin_onto_a_live_one(monkeypatch):
    _crates_io(
        monkeypatch,
        {
            "pin-project-lite": [{"num": "0.2.18", "yanked": True}, {"num": "0.2.19", "yanked": False}],
            "cc": [{"num": "1.5.1", "yanked": False}, {"num": "1.13.0", "yanked": False}],
            "bad": [{"num": "1.0.0", "yanked": True}, {"num": "1.0.1", "yanked": True}],
        },
    )
    found = bump_deps.yanked(
        [("pin-project-lite", "0.2.18", "0.2.19"), ("cc", "1.5.1", "1.13.0"), ("bad", "1.0.0", "1.0.1")]
    )
    assert found == {"pin-project-lite": ["the yank of 0.2.18"]}


def test_yanked_keeps_the_cooldown_when_crates_io_is_down(monkeypatch):
    _crates_io(monkeypatch, {})
    assert bump_deps.yanked([("pin-project-lite", "0.2.18", "0.2.19")]) == {}


def test_crates_io_ages_reads_publish_dates_and_fails_closed_on_unknown_versions(monkeypatch):
    _crates_io(monkeypatch, {"cc": [{"num": "1.13.0", "created_at": "2026-12-01T00:00:00+00:00"}]})
    ages = bump_deps.crates_io_ages([("cc", "1.13.0"), ("cc", "9.9.9"), ("gone", "1.0.0")])
    assert ages[("cc", "1.13.0")] == datetime(2026, 12, 1, tzinfo=timezone.utc)
    assert ages[("cc", "9.9.9")] is None
    assert ages[("gone", "1.0.0")] is None
