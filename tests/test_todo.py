from __future__ import annotations

import json
import subprocess
from pathlib import Path

from scripts import todo


def _proc(stdout: str = "", stderr: str = "", returncode: int = 0) -> subprocess.CompletedProcess[str]:
    return subprocess.CompletedProcess(args=[], returncode=returncode, stdout=stdout, stderr=stderr)


def test_discover_monitored_workflows_filters_triggers(tmp_path: Path) -> None:
    wf_dir = tmp_path / "workflows"
    wf_dir.mkdir()

    (wf_dir / "ci.yaml").write_text(
        "name: CI\non:\n  pull_request:\n  push:\n    branches:\n      - master\n",
        encoding="utf-8",
    )
    (wf_dir / "sched.yaml").write_text(
        "name: Scheduled\non:\n  schedule:\n    - cron: '0 9 * * *'\n",
        encoding="utf-8",
    )
    (wf_dir / "release.yaml").write_text(
        "name: Release\non:\n  push:\n    tags:\n      - 'v*'\n  workflow_dispatch:\n",
        encoding="utf-8",
    )
    (wf_dir / "review.yaml").write_text(
        "name: Review\non:\n  pull_request_target:\n    types: [opened]\n",
        encoding="utf-8",
    )
    (wf_dir / "manual.yaml").write_text(
        "name: Manual\non:\n  workflow_dispatch:\n",
        encoding="utf-8",
    )

    found = todo.discover_monitored_workflows(wf_dir, "master")
    assert [w.filename for w in found] == ["ci.yaml", "sched.yaml"]
    assert found[0].triggers == ("push",)
    assert found[1].triggers == ("schedule",)

    real_workflows = todo.discover_monitored_workflows(todo.WORKFLOWS_DIR, "master")
    assert [w.filename for w in real_workflows] == [
        "answer-key.yaml",
        "ci.yaml",
        "data-refresh.yaml",
        "nightly.yaml",
        "security.yaml",
    ]


def test_extract_failed_log_excerpt_strips_noise_and_keeps_errors() -> None:
    raw = (
        "actions (zizmor)\tAudit workflows\t\ufeff2027-01-02T03:16:32.7895175Z ##[group]Run set -euo pipefail\n"
        "actions (zizmor)\tAudit workflows\t2027-01-02T03:16:32.7895535Z \x1b[36;1muvx zizmor==1.29.0\x1b[0m\n"
        "actions (zizmor)\tAudit workflows\t2027-01-02T03:16:32.7949390Z ##[endgroup]\n"
        "actions (zizmor)\tAudit workflows\t2027-01-02T03:16:33.0000000Z Prepare workflow directory\n"
        "actions (zizmor)\tAudit workflows\t2027-01-02T03:16:33.1000000Z ##[command]/usr/bin/docker run -e SECRET\n"
        "actions (zizmor)\tAudit workflows\t2027-01-02T03:16:33.3320803Z \x1b[32m155\x1b[39m findings: 1 high\n"
        "actions (zizmor)\tAudit workflows\t2027-01-02T03:16:33.3330000Z ^[[1m^[[94m297^[[0m ^[[1m^[[94m|^[[0m sccache: true\n"
        "actions (zizmor)\tAudit workflows\t2027-01-02T03:16:33.3383477Z ##[error]Process completed with exit code 14.\n"
        "deps-fix\tUNKNOWN STEP\t2027-01-01T17:03:05.0492118Z Complete job name: deps-fix\n"
        'deps-fix\tUNKNOWN STEP\t2027-01-01T17:03:07.0362897Z ##[group]Run echo "no GEMINI_API_KEY configured"\n'
        "deps-fix\tUNKNOWN STEP\t2027-01-01T17:03:07.0391612Z shell: /usr/bin/bash -e {0}\n"
        "deps-fix\tUNKNOWN STEP\t2027-01-01T17:03:07.0393000Z ##[endgroup]\n"
        "deps-fix\tUNKNOWN STEP\t2027-01-01T17:03:07.0442143Z ##[error]Process completed with exit code 1.\n"
        "deps-fix\tUNKNOWN STEP\t2027-01-01T17:03:07.1633850Z Multiple search paths detected. Calculating the least common ancestor of all paths\n"
        "deps-fix\tUNKNOWN STEP\t2027-01-01T17:03:07.1785856Z Cleaning up orphan processes"
    )
    excerpt = todo.extract_failed_log_excerpt(raw)
    text = "\n".join(excerpt)

    assert "2027-01-02" not in text
    assert "\x1b[" not in text
    assert "^[[" not in text
    assert "##[group]" not in text
    assert "##[command]" not in text
    assert "Prepare workflow directory" not in text
    assert "Multiple search paths detected." not in text
    assert "Cleaning up orphan processes" not in text
    assert "Complete job name:" not in text
    assert "=== actions (zizmor) ===" in excerpt
    assert "155 findings: 1 high" in excerpt
    assert "297 | sccache: true" in excerpt
    assert "ERROR: Process completed with exit code 14." in excerpt
    assert "=== deps-fix ===" in excerpt
    assert 'Run echo "no GEMINI_API_KEY configured"' in excerpt
    assert "ERROR: Process completed with exit code 1." in excerpt


def test_security_alerts_skip_when_disabled(monkeypatch) -> None:
    monkeypatch.setattr(
        todo,
        "run_cmd",
        lambda cmd, **kwargs: _proc(
            stdout='{"message":"Secret scanning is disabled on this repository.","status":"404"}',
            stderr="gh: Secret scanning is disabled on this repository. (HTTP 404)",
            returncode=1,
        ),
    )
    skipped = todo.check_gh_alerts("org/repo", "secret-scanning")
    assert skipped.status == "SKIP"
    assert skipped.details == ()

    monkeypatch.setattr(
        todo,
        "run_cmd",
        lambda cmd, **kwargs: _proc(stderr="gh: Internal Server Error (HTTP 500)", returncode=1),
    )
    errored = todo.check_gh_alerts("org/repo", "code-scanning")
    assert errored.status == "FAIL"
    assert "HTTP 500" in errored.details[0]

    monkeypatch.setattr(todo, "run_cmd", lambda cmd, **kwargs: _proc(stdout="[[]]"))
    clean = todo.check_gh_alerts("org/repo", "dependabot")
    assert clean.status == "OK"
    assert clean.summary == "0 open"

    payload = [
        [
            {
                "number": 5,
                "security_advisory": {"severity": "low", "summary": "minor"},
                "dependency": {"package": {"name": "foo", "ecosystem": "pip"}},
            },
            {
                "number": 2,
                "security_advisory": {"severity": "critical", "summary": "boom"},
                "dependency": {"package": {"name": "pyarrow", "ecosystem": "pip"}},
            },
        ]
    ]
    monkeypatch.setattr(todo, "run_cmd", lambda cmd, **kwargs: _proc(stdout=json.dumps(payload)))
    found = todo.check_gh_alerts("org/repo", "dependabot")
    assert found.status == "FAIL"
    assert found.summary == "2 open"
    assert found.details[0].startswith("#2 [critical] pyarrow (pip): boom")
    assert found.details[1].startswith("#5 [low] foo (pip): minor")


def test_workflow_status_handles_in_progress_and_failed(monkeypatch) -> None:
    spec = todo.WorkflowSpec("ci.yaml", "Python Checks", ("push",))

    # No runs
    monkeypatch.setattr(todo, "run_cmd", lambda cmd, **kwargs: _proc(stdout="[]"))
    assert todo.check_gh_workflow("org/repo", "master", spec).status == "SKIP"

    # Only in-progress
    only_running = [
        {
            "databaseId": 10,
            "status": "in_progress",
            "conclusion": "",
            "event": "push",
            "createdAt": "2027-01-01T00:00:00Z",
        }
    ]
    monkeypatch.setattr(todo, "run_cmd", lambda cmd, **kwargs: _proc(stdout=json.dumps(only_running)))
    res = todo.check_gh_workflow("org/repo", "master", spec)
    assert res.status == "SKIP"
    assert "no completed run yet" in res.summary

    # Newer in-progress + completed success
    running_over_ok = [
        {
            "databaseId": 11,
            "status": "in_progress",
            "conclusion": "",
            "event": "push",
            "createdAt": "2027-01-02T00:00:00Z",
        },
        {
            "databaseId": 10,
            "status": "completed",
            "conclusion": "success",
            "event": "push",
            "createdAt": "2027-01-01T00:00:00Z",
        },
    ]
    monkeypatch.setattr(todo, "run_cmd", lambda cmd, **kwargs: _proc(stdout=json.dumps(running_over_ok)))
    res = todo.check_gh_workflow("org/repo", "master", spec)
    assert res.status == "OK"
    assert "newer #11 in_progress" in res.summary

    # Completed failure triggers --log-failed
    failed_runs = [
        {
            "databaseId": 12,
            "status": "completed",
            "conclusion": "failure",
            "event": "schedule",
            "createdAt": "2027-01-02T00:00:00Z",
        }
    ]

    def fake_run(cmd: list[str], **kwargs):
        if "list" in cmd:
            return _proc(stdout=json.dumps(failed_runs))
        return _proc(stdout="job\tstep\t2027-01-02T00:00:00Z ##[error]boom\n")

    monkeypatch.setattr(todo, "run_cmd", fake_run)
    res = todo.check_gh_workflow("org/repo", "master", spec)
    assert res.status == "FAIL"
    assert "ERROR: boom" in res.details


def test_open_prs_and_issues_formatting(monkeypatch) -> None:
    monkeypatch.setattr(todo, "run_cmd", lambda cmd, **kwargs: _proc(stdout="[]"))
    assert todo.check_gh_prs("org/repo").status == "OK"
    assert todo.check_gh_issues("org/repo").status == "OK"

    prs = [{"number": 152, "title": "bump actions", "headRefName": "dependabot/actions", "isDraft": True}]
    monkeypatch.setattr(todo, "run_cmd", lambda cmd, **kwargs: _proc(stdout=json.dumps(prs)))
    pr_res = todo.check_gh_prs("org/repo")
    assert pr_res.status == "FAIL"
    assert pr_res.summary == "1 open"
    assert pr_res.details == ("#152 draft bump actions (dependabot/actions)",)

    issues = [{"number": 7, "title": "Fix bug", "labels": [{"name": "bug"}]}]
    monkeypatch.setattr(todo, "run_cmd", lambda cmd, **kwargs: _proc(stdout=json.dumps(issues)))
    issue_res = todo.check_gh_issues("org/repo")
    assert issue_res.status == "FAIL"
    assert issue_res.summary == "1 open"
    assert issue_res.details == ("#7 Fix bug [bug]",)


def test_gh_missing_or_unauthenticated_skips_cleanly(monkeypatch) -> None:
    monkeypatch.setattr(todo.shutil, "which", lambda name: None)
    results = todo.run_github_checks()
    assert len(results) == 1
    assert results[0].status == "SKIP"

    monkeypatch.setattr(todo.shutil, "which", lambda name: "/usr/bin/gh")
    monkeypatch.setattr(
        todo,
        "run_cmd",
        lambda cmd, **kwargs: _proc(
            stderr="You are not logged into any GitHub hosts. To log in, run: gh auth login", returncode=1
        ),
    )
    results = todo.run_github_checks()
    assert len(results) == 1
    assert results[0].status == "SKIP"


def test_optional_local_scanners_skip_when_missing(monkeypatch) -> None:
    monkeypatch.setattr(todo.shutil, "which", lambda name: None)
    assert todo._run_simple_cmd("audit-cargo", ["cargo", "audit"], require_bin="cargo-audit").status == "SKIP"
    assert todo._run_simple_cmd("audit-cargo-deny", ["cargo", "deny"], require_bin="cargo-deny").status == "SKIP"
    assert todo._run_simple_cmd("audit-osv", ["osv-scanner"], require_bin="osv-scanner").status == "SKIP"
    assert todo.check_audit_python().status == "SKIP"


def test_smoke_data_pin_checks_drift_and_artifact_size(tmp_path: Path) -> None:
    manifest = {
        "month": "2026_12",
        "dump_sha256": "abc",
        "artifact_blake3": "def",
        "artifact_bytes": 4,
    }
    manifest_bytes = json.dumps(manifest).encode("utf-8")

    (tmp_path / "vpic").mkdir()
    (tmp_path / "crates" / "ultravin" / "data").mkdir(parents=True)
    (tmp_path / "tests").mkdir()

    (tmp_path / "vpic" / "manifest.json").write_bytes(manifest_bytes)
    (tmp_path / "crates" / "ultravin" / "data" / "manifest.json").write_bytes(manifest_bytes)
    (tmp_path / "tests" / "answerkey.json").write_text(
        json.dumps({"month": "2026_12", "dump_sha256": "abc", "artifact_blake3": "def"}),
        encoding="utf-8",
    )
    (tmp_path / "crates" / "ultravin" / "data" / "vpic.rkyv").write_bytes(b"1234")
    assert todo.check_smoke_data_pin(tmp_path).status == "OK"

    # Drift manifest
    (tmp_path / "crates" / "ultravin" / "data" / "manifest.json").write_bytes(b"{}")
    drifted = todo.check_smoke_data_pin(tmp_path)
    assert drifted.status == "FAIL"
    assert any("drifted" in d for d in drifted.details)

    # Restore manifest, break answerkey + artifact size
    (tmp_path / "crates" / "ultravin" / "data" / "manifest.json").write_bytes(manifest_bytes)
    (tmp_path / "tests" / "answerkey.json").write_text(
        json.dumps({"month": "2026_11", "dump_sha256": "abc", "artifact_blake3": "def"}),
        encoding="utf-8",
    )
    (tmp_path / "crates" / "ultravin" / "data" / "vpic.rkyv").write_bytes(b"12")
    broken = todo.check_smoke_data_pin(tmp_path)
    assert broken.status == "FAIL"
    assert any("month" in d for d in broken.details)
    assert any("vpic.rkyv size" in d for d in broken.details)


def test_runner_does_not_fail_fast_and_sets_exit_code(capsys) -> None:
    calls: list[str] = []

    def gh_runner() -> list[todo.CheckResult]:
        calls.append("gh")
        return [
            todo.CheckResult("gh-a", "FAIL", "boom", details=("line 1", "line 2"), elapsed_s=0.2),
            todo.CheckResult("gh-b", "SKIP", "disabled", details=("should not print",)),
        ]

    def local_runner() -> list[todo.CheckResult]:
        calls.append("local")
        return [todo.CheckResult("local-a", "OK", "clean", details=("should not print",), elapsed_s=0.1)]

    results, total_s = todo.run_all_checks(github_runner=gh_runner, local_runner=local_runner)
    assert set(calls) == {"gh", "local"}
    code = todo.summarize_and_print(results, total_s)
    out = capsys.readouterr().out
    assert code == 1
    assert "should not print" not in out
    assert "  line 1" in out
    assert "[OK]   local-a: clean (0.1s)" in out
    assert "[SKIP] gh-b: disabled" in out
    assert "Summary: 1 ok, 1 skipped, 1 failed" in out

    clean_code = todo.summarize_and_print(
        [todo.CheckResult("a", "OK", "clean"), todo.CheckResult("b", "SKIP", "n/a")],
        0.5,
    )
    assert clean_code == 0
