"""Read-only maintenance dashboard (`make todo`).

Runs every GitHub and local maintenance check without failing fast, prints
one-line `[OK]` / `[SKIP]` statuses and concise trimmed details only for
`[FAIL]` items, and exits non-zero if any check fails.
"""

from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import tempfile
import time
from collections.abc import Callable, Sequence
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Literal

import typer

from scripts.wheel_smoke import CANARY_VIN, CONTRACT_VINS

ROOT = Path(__file__).resolve().parent.parent
WORKFLOWS_DIR = ROOT / ".github" / "workflows"

Status = Literal["OK", "SKIP", "FAIL"]

ANSI_RE = re.compile(r"(?:\x1b|\^\[)(?:\[[0-?]*[ -/]*[@-~]|\][^\x07]*(?:\x07|\x1b\\))")
TIMESTAMP_RE = re.compile(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?Z\s?")
HTTP_STATUS_RE = re.compile(r"\bHTTP\s+(403|404)\b", re.IGNORECASE)

DISABLED_PHRASES = (
    "disabled",
    "not enabled",
    "no analysis found",
    "must be enabled",
    "advanced security",
)

BOILERPLATE_EXACT = frozenset(
    {
        "Prepare workflow directory",
        "Prepare all required actions",
        "Getting action download info",
        "Evaluate and set job outputs",
        "Cleaning up orphan processes",
        "Post job cleanup",
        "No artifacts will be uploaded.",
    }
)

BOILERPLATE_PREFIXES = (
    "Download action repository ",
    "Complete job name:",
    "Secret source:",
    "Cache mode:",
    "Worker ID:",
    "Requested labels:",
    "Job defined at:",
    "Waiting for a runner",
    "Job is about to start",
    "Current runner version:",
    "rehash: warning: skipping ca-certificates.crt",
    "Multiple search paths detected.",
    "The least common ancestor is ",
    "No files were found with the provided path:",
)

SEVERITY_RANK = {
    "critical": 0,
    "high": 1,
    "medium": 2,
    "moderate": 2,
    "error": 2,
    "low": 3,
    "warning": 4,
    "note": 5,
}

app = typer.Typer(add_completion=False, help="Run read-only maintenance checks without failing fast.")


@dataclass(frozen=True)
class CheckResult:
    name: str
    status: Status
    summary: str
    details: tuple[str, ...] = ()
    elapsed_s: float = 0.0


@dataclass(frozen=True)
class WorkflowSpec:
    filename: str
    name: str
    triggers: tuple[str, ...]


def strip_ansi(text: str) -> str:
    return ANSI_RE.sub("", text.replace("\ufeff", ""))


def _truncate_line(line: str, max_width: int) -> str:
    if len(line) <= max_width:
        return line
    if max_width <= 3:
        return line[:max_width]
    return line[: max_width - 3] + "..."


def trim_lines(
    lines: Sequence[str],
    *,
    max_lines: int = 25,
    max_width: int = 180,
    keep_tail: bool = False,
) -> tuple[str, ...]:
    cleaned = [_truncate_line(strip_ansi(line).rstrip(), max_width) for line in lines]
    if len(cleaned) <= max_lines:
        return tuple(cleaned)
    omitted = len(cleaned) - max_lines
    marker = f"... ({omitted} lines omitted)"
    if keep_tail:
        return (marker, *cleaned[-max_lines:])
    return (*cleaned[:max_lines], marker)


def format_result(result: CheckResult) -> str:
    tag = f"[{result.status}]".ljust(6)
    show_time = result.status != "SKIP" and result.elapsed_s > 0.0
    suffix = f" ({result.elapsed_s:.1f}s)" if show_time else ""
    header = f"{tag} {result.name}: {result.summary}{suffix}"
    if result.status != "FAIL" or not result.details:
        return header
    body = "\n".join(f"  {line}" for line in result.details)
    return f"{header}\n{body}"


def run_cmd(
    cmd: list[str],
    *,
    timeout: float = 60.0,
    cwd: Path = ROOT,
    env: dict[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        cmd,
        cwd=cwd,
        env=env,
        capture_output=True,
        text=True,
        stdin=subprocess.DEVNULL,
        timeout=timeout,
        check=False,
    )


def _strip_yaml_comment(line: str) -> str:
    in_single = False
    in_double = False
    for idx, ch in enumerate(line):
        if ch == "'" and not in_double:
            in_single = not in_single
        elif ch == '"' and not in_single:
            in_double = not in_double
        elif ch == "#" and not in_single and not in_double and (idx == 0 or line[idx - 1].isspace()):
            return line[:idx].rstrip()
    return line.rstrip()


def _unquote(value: str) -> str:
    value = value.strip()
    if len(value) >= 2 and value[0] == value[-1] and value[0] in {"'", '"'}:
        return value[1:-1]
    return value


def _parse_inline_list(value: str) -> list[str]:
    inner = value.strip()[1:-1].strip()
    if not inner:
        return []
    return [_unquote(part) for part in inner.split(",") if part.strip()]


def _branch_matches(pattern: str, default_branch: str) -> bool:
    pattern = pattern.strip()
    if pattern == default_branch:
        return True
    if "*" in pattern:
        regex = "^" + re.escape(pattern).replace(r"\*\*", ".*").replace(r"\*", "[^/]*") + "$"
        return re.match(regex, default_branch) is not None
    return False


def _push_triggers_default_branch(push_lines: Sequence[str], default_branch: str) -> bool:
    if not push_lines:
        return True

    subkeys: dict[str, list[str]] = {}
    current_key: str | None = None
    base_indent = min(len(raw) - len(raw.lstrip(" ")) for raw in push_lines)

    for raw in push_lines:
        indent = len(raw) - len(raw.lstrip(" "))
        stripped = raw.strip()
        if indent == base_indent and ":" in stripped and not stripped.startswith("-"):
            key, rest = stripped.split(":", 1)
            key = key.strip()
            rest = rest.strip()
            current_key = key
            subkeys[key] = _parse_inline_list(rest) if rest.startswith("[") and rest.endswith("]") else []
            if rest and not (rest.startswith("[") and rest.endswith("]")):
                subkeys[key].append(_unquote(rest))
        elif current_key is not None and stripped.startswith("-"):
            subkeys[current_key].append(_unquote(stripped[1:].strip()))

    if "branches" in subkeys:
        return any(_branch_matches(branch, default_branch) for branch in subkeys["branches"])
    if "branches-ignore" in subkeys:
        return not any(_branch_matches(branch, default_branch) for branch in subkeys["branches-ignore"])
    return not ("tags" in subkeys or "tags-ignore" in subkeys)


def _parse_workflow_spec(path: Path, default_branch: str) -> WorkflowSpec | None:
    text = path.read_text(encoding="utf-8")
    workflow_name = path.name
    lines = text.splitlines()

    on_index: int | None = None
    on_inline = ""
    for idx, raw in enumerate(lines):
        cleaned = _strip_yaml_comment(raw)
        if not cleaned.strip():
            continue
        if cleaned[0].isspace():
            continue
        if cleaned.startswith("name:"):
            workflow_name = _unquote(cleaned.split(":", 1)[1])
        elif cleaned.startswith("on:"):
            on_index = idx
            on_inline = cleaned.split(":", 1)[1].strip()

    if on_index is None:
        return None

    triggers: list[str] = []
    if on_inline:
        if on_inline.startswith("[") and on_inline.endswith("]"):
            inline_triggers = _parse_inline_list(on_inline)
            if "schedule" in inline_triggers:
                triggers.append("schedule")
            if "push" in inline_triggers:
                triggers.append("push")
        elif on_inline in {"schedule", "push"}:
            triggers.append(on_inline)
    else:
        events: dict[str, list[str]] = {}
        event_order: list[str] = []
        event_indent: int | None = None
        current_event: str | None = None

        for raw in lines[on_index + 1 :]:
            cleaned = _strip_yaml_comment(raw)
            if not cleaned.strip():
                continue
            indent = len(cleaned) - len(cleaned.lstrip(" "))
            if indent == 0:
                break
            if event_indent is None:
                event_indent = indent
            if indent == event_indent and ":" in cleaned.strip():
                key = cleaned.strip().split(":", 1)[0].strip()
                current_event = key
                events.setdefault(key, [])
                event_order.append(key)
            elif current_event is not None and indent > event_indent:
                events[current_event].append(cleaned)

        if "schedule" in event_order:
            triggers.append("schedule")
        if "push" in event_order and _push_triggers_default_branch(events.get("push", []), default_branch):
            triggers.append("push")

    if not triggers:
        return None
    return WorkflowSpec(filename=path.name, name=workflow_name, triggers=tuple(triggers))


def discover_monitored_workflows(workflows_dir: Path, default_branch: str) -> list[WorkflowSpec]:
    if not workflows_dir.is_dir():
        return []
    paths = sorted(
        (*workflows_dir.glob("*.yaml"), *workflows_dir.glob("*.yml")),
        key=lambda p: p.name,
    )
    specs: list[WorkflowSpec] = []
    for path in paths:
        spec = _parse_workflow_spec(path, default_branch)
        if spec is not None:
            specs.append(spec)
    return specs


def _is_boilerplate(line: str) -> bool:
    stripped = line.strip()
    if stripped in BOILERPLATE_EXACT:
        return True
    return any(stripped.startswith(prefix) for prefix in BOILERPLATE_PREFIXES)


def extract_failed_log_excerpt(
    raw: str,
    *,
    max_lines_per_job: int = 12,
    max_total_lines: int = 30,
) -> tuple[str, ...]:
    cleaned_raw = strip_ansi(raw)
    job_lines: dict[str, list[str]] = {}
    job_order: list[str] = []
    in_group: dict[str, bool] = {}
    pending_run_header: dict[str, str | None] = {}
    emitted_in_step: dict[str, bool] = {}
    last_job = "log"

    def add_line(job: str, text: str) -> None:
        if job not in job_lines:
            job_lines[job] = []
            job_order.append(job)
        bucket = job_lines[job]
        if not text and (not bucket or not bucket[-1]):
            return
        bucket.append(text)

    for raw_line in cleaned_raw.splitlines():
        parts = raw_line.split("\t", 2)
        if len(parts) == 3:
            job = parts[0].strip() or last_job
            body = parts[2]
            last_job = job
        else:
            job = last_job
            body = raw_line

        body = TIMESTAMP_RE.sub("", body.lstrip("\ufeff")).rstrip()
        if not body.strip():
            if not in_group.get(job, False):
                add_line(job, "")
            continue

        if body.startswith("##[group]"):
            in_group[job] = True
            header = body.removeprefix("##[group]").strip()
            if header.startswith("Run "):
                pending_run_header[job] = _truncate_line(header, 160)
                emitted_in_step[job] = False
            continue
        if body.startswith("##[endgroup]"):
            in_group[job] = False
            continue
        if in_group.get(job, False):
            continue
        if body.startswith(("##[command]", "##[debug]")):
            continue
        if _is_boilerplate(body):
            continue

        if body.startswith("##[error]"):
            if not emitted_in_step.get(job, False) and pending_run_header.get(job):
                add_line(job, str(pending_run_header[job]))
                emitted_in_step[job] = True
            pending_run_header[job] = None
            add_line(job, "ERROR: " + body.removeprefix("##[error]").strip())
            emitted_in_step[job] = True
            continue
        if body.startswith("##[warning]"):
            add_line(job, "WARN: " + body.removeprefix("##[warning]").strip())
            emitted_in_step[job] = True
            continue

        add_line(job, body)
        emitted_in_step[job] = True

    output: list[str] = []
    for job in job_order:
        lines = list(job_lines[job])
        while lines and not lines[0]:
            lines.pop(0)
        while lines and not lines[-1]:
            lines.pop()
        if not lines:
            continue
        output.append(f"=== {job} ===")
        if len(lines) <= max_lines_per_job:
            selected = lines
        else:
            error_idx = next((i for i in range(len(lines) - 1, -1, -1) if lines[i].startswith("ERROR:")), None)
            if error_idx is not None:
                start = max(0, error_idx - max_lines_per_job + 1)
                end = min(len(lines), start + max_lines_per_job)
                selected = lines[start:end]
                omitted = len(lines) - len(selected)
                if start > 0:
                    selected = [f"... ({start} lines omitted)", *selected]
                if end < len(lines):
                    selected.append(f"... ({omitted - start} lines omitted)")
            else:
                omitted = len(lines) - max_lines_per_job
                selected = [f"... ({omitted} lines omitted)", *lines[-max_lines_per_job:]]
        output.extend(_truncate_line(line, 180) for line in selected)

    if len(output) > max_total_lines:
        omitted = len(output) - max_total_lines
        return (*output[:max_total_lines], f"... ({omitted} lines omitted)")
    return tuple(output)


def is_security_feature_disabled(output: str) -> bool:
    lower = output.lower()
    has_status = HTTP_STATUS_RE.search(output) is not None or "403" in lower or "404" in lower
    if not has_status:
        return False
    return any(phrase in lower for phrase in DISABLED_PHRASES)


def _is_gh_unauthenticated(output: str) -> bool:
    lower = output.lower()
    return any(
        phrase in lower
        for phrase in (
            "gh auth login",
            "not logged into",
            "no oauth token",
            "authentication required",
        )
    )


def _flatten_slurped_pages(raw: str) -> list[dict[str, Any]]:
    data = json.loads(raw)
    if not isinstance(data, list):
        return []
    if data and isinstance(data[0], list):
        out: list[dict[str, Any]] = []
        for page in data:
            if isinstance(page, list):
                out.extend(item for item in page if isinstance(item, dict))
        return out
    return [item for item in data if isinstance(item, dict)]


def _alert_severity(kind: str, alert: dict[str, Any]) -> str:
    if kind == "dependabot":
        advisory = alert.get("security_advisory") or {}
        return str(advisory.get("severity") or "unknown").lower()
    if kind == "code-scanning":
        rule = alert.get("rule") or {}
        return str(rule.get("security_severity_level") or rule.get("severity") or "unknown").lower()
    return "high"


def _format_alert(kind: str, alert: dict[str, Any]) -> str:
    number = alert.get("number", "?")
    if kind == "dependabot":
        advisory = alert.get("security_advisory") or {}
        dep = alert.get("dependency") or {}
        pkg = dep.get("package") or {}
        severity = str(advisory.get("severity") or "unknown").lower()
        name = pkg.get("name") or "unknown"
        ecosystem = pkg.get("ecosystem") or "unknown"
        summary = str(advisory.get("summary") or "").strip()
        return _truncate_line(f"#{number} [{severity}] {name} ({ecosystem}): {summary}", 180)
    if kind == "code-scanning":
        tool = (alert.get("tool") or {}).get("name") or "unknown"
        rule = alert.get("rule") or {}
        rule_id = rule.get("id") or "unknown"
        severity = str(rule.get("security_severity_level") or rule.get("severity") or "unknown").lower()
        instance = alert.get("most_recent_instance") or {}
        loc = instance.get("location") or {}
        path = loc.get("path") or "no-file"
        line = loc.get("start_line")
        where = f"{path}:{line}" if line else path
        return _truncate_line(f"#{number} [{severity}] {tool} {rule_id} @ {where}", 180)
    secret_type = alert.get("secret_type_display_name") or alert.get("secret_type") or "secret"
    created = str(alert.get("created_at") or "")[:10]
    return _truncate_line(f"#{number} {secret_type} ({created})", 180)


def check_gh_workflow(repo: str, default_branch: str, spec: WorkflowSpec) -> CheckResult:
    name = f"gh-workflow:{spec.filename}"
    t0 = time.monotonic()
    cmd = [
        "gh",
        "run",
        "list",
        "--repo",
        repo,
        "--workflow",
        spec.filename,
        "--branch",
        default_branch,
        "--limit",
        "5",
        "--json",
        "databaseId,workflowName,event,status,conclusion,createdAt,url,displayTitle",
    ]
    try:
        proc = run_cmd(cmd, timeout=20.0)
    except (OSError, subprocess.TimeoutExpired) as exc:
        return CheckResult(name, "FAIL", f"failed to query runs ({exc})", elapsed_s=time.monotonic() - t0)

    if proc.returncode != 0:
        err = (proc.stderr or proc.stdout).strip()
        return CheckResult(
            name,
            "FAIL",
            "gh run list failed",
            details=trim_lines(err.splitlines(), max_lines=10),
            elapsed_s=time.monotonic() - t0,
        )

    try:
        runs = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        return CheckResult(name, "FAIL", f"invalid JSON from gh ({exc})", elapsed_s=time.monotonic() - t0)

    if not runs:
        return CheckResult(name, "SKIP", f"no runs on {default_branch}", elapsed_s=time.monotonic() - t0)

    latest = runs[0]
    completed = next((r for r in runs if r.get("status") == "completed"), None)
    newer_note = ""
    if latest.get("status") != "completed":
        newer_note = f", newer #{latest.get('databaseId')} {latest.get('status')}"

    if completed is None:
        return CheckResult(
            name,
            "SKIP",
            f"run #{latest.get('databaseId')} {latest.get('status')}, no completed run yet",
            elapsed_s=time.monotonic() - t0,
        )

    run_id = completed.get("databaseId")
    conclusion = str(completed.get("conclusion") or "unknown")
    event = str(completed.get("event") or "unknown")
    created = str(completed.get("createdAt") or "")[:10]
    summary = f"{conclusion} on {event} {created} #{run_id}{newer_note}"

    if conclusion in {"success", "neutral", "skipped"}:
        return CheckResult(name, "OK", summary, elapsed_s=time.monotonic() - t0)

    details: tuple[str, ...] = ()
    try:
        log_proc = run_cmd(["gh", "run", "view", str(run_id), "--repo", repo, "--log-failed"], timeout=25.0)
        if log_proc.returncode == 0:
            details = extract_failed_log_excerpt(log_proc.stdout)
        else:
            err = (log_proc.stderr or log_proc.stdout).strip()
            details = trim_lines(err.splitlines(), max_lines=10)
    except (OSError, subprocess.TimeoutExpired) as exc:
        details = (f"could not fetch failed logs: {exc}",)

    return CheckResult(name, "FAIL", summary, details=details, elapsed_s=time.monotonic() - t0)


def check_gh_alerts(repo: str, kind: str) -> CheckResult:
    name = f"gh-alerts:{kind}"
    endpoint = f"repos/{repo}/{kind}/alerts?state=open&per_page=100"
    t0 = time.monotonic()
    try:
        proc = run_cmd(["gh", "api", "--paginate", "--slurp", endpoint], timeout=20.0)
    except (OSError, subprocess.TimeoutExpired) as exc:
        return CheckResult(name, "FAIL", f"query failed ({exc})", elapsed_s=time.monotonic() - t0)

    if proc.returncode != 0:
        combined = f"{proc.stdout}\n{proc.stderr}".strip()
        if is_security_feature_disabled(combined):
            return CheckResult(name, "SKIP", "disabled on repository", elapsed_s=time.monotonic() - t0)
        return CheckResult(
            name,
            "FAIL",
            "API request failed",
            details=trim_lines(combined.splitlines(), max_lines=10),
            elapsed_s=time.monotonic() - t0,
        )

    try:
        alerts = _flatten_slurped_pages(proc.stdout)
    except json.JSONDecodeError as exc:
        return CheckResult(name, "FAIL", f"invalid JSON ({exc})", elapsed_s=time.monotonic() - t0)

    if not alerts:
        return CheckResult(name, "OK", "0 open", elapsed_s=time.monotonic() - t0)

    alerts_sorted = sorted(
        alerts,
        key=lambda a: (SEVERITY_RANK.get(_alert_severity(kind, a), 9), int(a.get("number") or 0)),
    )
    shown = [_format_alert(kind, a) for a in alerts_sorted[:10]]
    extra = len(alerts_sorted) - len(shown)
    if extra > 0:
        shown.append(f"... (+{extra} more)")
    return CheckResult(name, "FAIL", f"{len(alerts)} open", details=tuple(shown), elapsed_s=time.monotonic() - t0)


def check_gh_prs(repo: str) -> CheckResult:
    name = "gh-prs"
    t0 = time.monotonic()
    cmd = [
        "gh",
        "pr",
        "list",
        "--repo",
        repo,
        "--state",
        "open",
        "--limit",
        "100",
        "--json",
        "number,title,headRefName,isDraft,updatedAt",
    ]
    try:
        proc = run_cmd(cmd, timeout=20.0)
    except (OSError, subprocess.TimeoutExpired) as exc:
        return CheckResult(name, "FAIL", f"query failed ({exc})", elapsed_s=time.monotonic() - t0)

    if proc.returncode != 0:
        err = (proc.stderr or proc.stdout).strip()
        return CheckResult(
            name,
            "FAIL",
            "gh pr list failed",
            details=trim_lines(err.splitlines(), max_lines=10),
            elapsed_s=time.monotonic() - t0,
        )

    try:
        prs = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        return CheckResult(name, "FAIL", f"invalid JSON ({exc})", elapsed_s=time.monotonic() - t0)

    if not prs:
        return CheckResult(name, "OK", "0 open", elapsed_s=time.monotonic() - t0)

    shown = []
    for pr in prs[:10]:
        draft = "draft " if pr.get("isDraft") else ""
        line = f"#{pr.get('number')} {draft}{pr.get('title')} ({pr.get('headRefName')})"
        shown.append(_truncate_line(line, 180))
    extra = len(prs) - len(shown)
    if extra > 0:
        shown.append(f"... (+{extra} more)")
    return CheckResult(name, "FAIL", f"{len(prs)} open", details=tuple(shown), elapsed_s=time.monotonic() - t0)


def check_gh_issues(repo: str) -> CheckResult:
    name = "gh-issues"
    t0 = time.monotonic()
    cmd = [
        "gh",
        "issue",
        "list",
        "--repo",
        repo,
        "--state",
        "open",
        "--limit",
        "100",
        "--json",
        "number,title,labels,updatedAt",
    ]
    try:
        proc = run_cmd(cmd, timeout=20.0)
    except (OSError, subprocess.TimeoutExpired) as exc:
        return CheckResult(name, "FAIL", f"query failed ({exc})", elapsed_s=time.monotonic() - t0)

    if proc.returncode != 0:
        err = (proc.stderr or proc.stdout).strip()
        return CheckResult(
            name,
            "FAIL",
            "gh issue list failed",
            details=trim_lines(err.splitlines(), max_lines=10),
            elapsed_s=time.monotonic() - t0,
        )

    try:
        issues = json.loads(proc.stdout)
    except json.JSONDecodeError as exc:
        return CheckResult(name, "FAIL", f"invalid JSON ({exc})", elapsed_s=time.monotonic() - t0)

    if not issues:
        return CheckResult(name, "OK", "0 open", elapsed_s=time.monotonic() - t0)

    shown = []
    for issue in issues[:10]:
        labels = [str(lbl.get("name")) for lbl in (issue.get("labels") or []) if lbl.get("name")]
        label_str = f" [{', '.join(labels)}]" if labels else ""
        shown.append(_truncate_line(f"#{issue.get('number')} {issue.get('title')}{label_str}", 180))
    extra = len(issues) - len(shown)
    if extra > 0:
        shown.append(f"... (+{extra} more)")
    return CheckResult(name, "FAIL", f"{len(issues)} open", details=tuple(shown), elapsed_s=time.monotonic() - t0)


def run_github_checks(workflows_dir: Path = WORKFLOWS_DIR) -> list[CheckResult]:
    if shutil.which("gh") is None:
        return [CheckResult("gh", "SKIP", "gh CLI not installed")]

    t0 = time.monotonic()
    try:
        probe = run_cmd(["gh", "repo", "view", "--json", "nameWithOwner,defaultBranchRef"], timeout=15.0)
    except (OSError, subprocess.TimeoutExpired) as exc:
        return [CheckResult("gh", "FAIL", f"gh preflight failed ({exc})", elapsed_s=time.monotonic() - t0)]

    if probe.returncode != 0:
        combined = f"{probe.stdout}\n{probe.stderr}".strip()
        if _is_gh_unauthenticated(combined):
            return [CheckResult("gh", "SKIP", "gh CLI not authenticated")]
        return [
            CheckResult(
                "gh",
                "FAIL",
                "gh repo view failed",
                details=trim_lines(combined.splitlines(), max_lines=10),
                elapsed_s=time.monotonic() - t0,
            )
        ]

    try:
        info = json.loads(probe.stdout)
        repo = str(info["nameWithOwner"])
        default_branch = str(info["defaultBranchRef"]["name"])
    except (json.JSONDecodeError, KeyError, TypeError) as exc:
        return [CheckResult("gh", "FAIL", f"invalid repo metadata ({exc})", elapsed_s=time.monotonic() - t0)]

    workflows = discover_monitored_workflows(workflows_dir, default_branch)
    tasks: list[Callable[[], CheckResult]] = [
        *(lambda spec=spec: check_gh_workflow(repo, default_branch, spec) for spec in workflows),
        lambda: check_gh_alerts(repo, "dependabot"),
        lambda: check_gh_alerts(repo, "code-scanning"),
        lambda: check_gh_alerts(repo, "secret-scanning"),
        lambda: check_gh_prs(repo),
        lambda: check_gh_issues(repo),
    ]

    with ThreadPoolExecutor(max_workers=6) as pool:
        futures = [pool.submit(task) for task in tasks]
        return [future.result() for future in futures]


def _run_simple_cmd(
    name: str,
    cmd: list[str],
    *,
    ok_summary: str = "passed",
    timeout: float = 60.0,
    keep_tail: bool = False,
    max_lines: int = 25,
    require_bin: str | None = None,
    detail_filter: Callable[[str], tuple[str, ...]] | None = None,
) -> CheckResult:
    if require_bin is not None and shutil.which(require_bin) is None:
        return CheckResult(name, "SKIP", f"{require_bin} not installed")
    t0 = time.monotonic()
    try:
        proc = run_cmd(cmd, timeout=timeout)
    except subprocess.TimeoutExpired:
        return CheckResult(name, "FAIL", f"timed out after {timeout:.0f}s", elapsed_s=time.monotonic() - t0)
    except OSError as exc:
        return CheckResult(name, "FAIL", f"failed to run ({exc})", elapsed_s=time.monotonic() - t0)

    elapsed = time.monotonic() - t0
    if proc.returncode == 0:
        return CheckResult(name, "OK", ok_summary, elapsed_s=elapsed)

    combined = "\n".join(part for part in (proc.stdout, proc.stderr) if part).strip()
    if detail_filter is not None:
        details = detail_filter(combined)
    else:
        details = trim_lines(combined.splitlines(), max_lines=max_lines, keep_tail=keep_tail)
    return CheckResult(name, "FAIL", f"exit {proc.returncode}", details=details, elapsed_s=elapsed)


def _filter_cargo_test_failures(output: str) -> tuple[str, ...]:
    lines = strip_ansi(output).splitlines()
    marker = next((i for i, line in enumerate(lines) if line.strip() == "failures:" or "FAILED" in line), None)
    if marker is not None:
        return trim_lines(lines[max(0, marker - 2) :], max_lines=25, keep_tail=True)
    return trim_lines(lines, max_lines=25, keep_tail=True)


def _filter_pytest_failures(output: str) -> tuple[str, ...]:
    lines = strip_ansi(output).splitlines()
    for heading in ("=== FAILURES ===", "=== short test summary info ==="):
        marker = next((i for i, line in enumerate(lines) if heading in line), None)
        if marker is not None:
            return trim_lines(lines[marker:], max_lines=25, keep_tail=True)
    return trim_lines(lines, max_lines=25, keep_tail=True)


def check_clippy_rust() -> CheckResult:
    name = "clippy-rust"
    matrices = [
        (
            "all-features",
            ["cargo", "clippy", "--locked", "--workspace", "--all-targets", "--all-features", "--", "-D", "warnings"],
        ),
        ("default", ["cargo", "clippy", "--locked", "-p", "ultravin", "--all-targets", "--", "-D", "warnings"]),
        (
            "no-default-features",
            [
                "cargo",
                "clippy",
                "--locked",
                "-p",
                "ultravin",
                "--all-targets",
                "--no-default-features",
                "--",
                "-D",
                "warnings",
            ],
        ),
        (
            "arrow-only",
            [
                "cargo",
                "clippy",
                "--locked",
                "-p",
                "ultravin",
                "--all-targets",
                "--no-default-features",
                "--features",
                "arrow",
                "--",
                "-D",
                "warnings",
            ],
        ),
    ]
    t0 = time.monotonic()
    failed_labels: list[str] = []
    details: list[str] = []
    for label, cmd in matrices:
        try:
            proc = run_cmd(cmd, timeout=60.0)
        except subprocess.TimeoutExpired:
            failed_labels.append(label)
            details.append(f"=== {label} === timed out after 60s")
            continue
        except OSError as exc:
            failed_labels.append(label)
            details.append(f"=== {label} === failed to run ({exc})")
            continue
        if proc.returncode != 0:
            failed_labels.append(label)
            combined = "\n".join(part for part in (proc.stdout, proc.stderr) if part).strip()
            details.append(f"=== {label} (exit {proc.returncode}) ===")
            details.extend(trim_lines(combined.splitlines(), max_lines=10, keep_tail=True))

    elapsed = time.monotonic() - t0
    if not failed_labels:
        return CheckResult(name, "OK", f"{len(matrices)} feature sets clean", elapsed_s=elapsed)
    return CheckResult(
        name,
        "FAIL",
        f"failed: {', '.join(failed_labels)}",
        details=trim_lines(details, max_lines=30),
        elapsed_s=elapsed,
    )


def check_audit_python() -> CheckResult:
    name = "audit-python"
    if shutil.which("uvx") is None:
        return CheckResult(name, "SKIP", "uvx not installed")
    t0 = time.monotonic()
    with tempfile.TemporaryDirectory(prefix="ultravin-todo-audit-") as tmp_dir:
        req_path = Path(tmp_dir) / "requirements.txt"
        export_cmd = [
            "uv",
            "export",
            "--frozen",
            "--all-extras",
            "--no-emit-project",
            "--format",
            "requirements-txt",
            "-o",
            str(req_path),
        ]
        try:
            exp = run_cmd(export_cmd, timeout=30.0)
        except (OSError, subprocess.TimeoutExpired) as exc:
            return CheckResult(name, "FAIL", f"uv export failed ({exc})", elapsed_s=time.monotonic() - t0)
        if exp.returncode != 0:
            err = (exp.stderr or exp.stdout).strip()
            return CheckResult(
                name,
                "FAIL",
                f"uv export exit {exp.returncode}",
                details=trim_lines(err.splitlines(), max_lines=15),
                elapsed_s=time.monotonic() - t0,
            )

        audit_cmd = ["uvx", "pip-audit", "-r", str(req_path), "--disable-pip", "--progress-spinner", "off"]
        try:
            proc = run_cmd(audit_cmd, timeout=45.0)
        except (OSError, subprocess.TimeoutExpired) as exc:
            return CheckResult(name, "FAIL", f"pip-audit failed ({exc})", elapsed_s=time.monotonic() - t0)

    elapsed = time.monotonic() - t0
    if proc.returncode == 0:
        return CheckResult(name, "OK", "no known vulnerabilities", elapsed_s=elapsed)
    combined = "\n".join(part for part in (proc.stdout, proc.stderr) if part).strip()
    return CheckResult(
        name,
        "FAIL",
        f"exit {proc.returncode}",
        details=trim_lines(combined.splitlines(), max_lines=25),
        elapsed_s=elapsed,
    )


def check_smoke_data_pin(root: Path = ROOT) -> CheckResult:
    name = "smoke-data-pin"
    t0 = time.monotonic()
    repo_manifest_path = root / "vpic" / "manifest.json"
    crate_manifest_path = root / "crates" / "ultravin" / "data" / "manifest.json"
    answerkey_path = root / "tests" / "answerkey.json"
    artifact_path = root / "crates" / "ultravin" / "data" / "vpic.rkyv"

    problems: list[str] = []
    repo_bytes: bytes | None = None
    manifest: dict[str, Any] = {}

    if not repo_manifest_path.is_file():
        problems.append("missing vpic/manifest.json")
    else:
        repo_bytes = repo_manifest_path.read_bytes()
        try:
            manifest = json.loads(repo_bytes.decode("utf-8"))
        except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
            problems.append(f"invalid vpic/manifest.json: {exc}")

    if not crate_manifest_path.is_file():
        problems.append("missing crates/ultravin/data/manifest.json")
    elif repo_bytes is not None and crate_manifest_path.read_bytes() != repo_bytes:
        problems.append("crates/ultravin/data/manifest.json drifted from vpic/manifest.json")

    if not answerkey_path.is_file():
        problems.append("missing tests/answerkey.json")
    elif manifest:
        try:
            key = json.loads(answerkey_path.read_text(encoding="utf-8"))
            for field in ("month", "dump_sha256", "artifact_blake3"):
                if key.get(field) != manifest.get(field):
                    problems.append(
                        f"tests/answerkey.json {field}={key.get(field)!r} != manifest {manifest.get(field)!r}"
                    )
        except (OSError, json.JSONDecodeError) as exc:
            problems.append(f"invalid tests/answerkey.json: {exc}")

    if not artifact_path.is_file():
        problems.append("missing crates/ultravin/data/vpic.rkyv")
    elif manifest:
        expected_bytes = manifest.get("artifact_bytes")
        actual_bytes = artifact_path.stat().st_size
        if expected_bytes is not None and actual_bytes != expected_bytes:
            problems.append(f"vpic.rkyv size {actual_bytes} != manifest artifact_bytes {expected_bytes}")

    elapsed = time.monotonic() - t0
    if problems:
        return CheckResult(name, "FAIL", f"{len(problems)} mismatch(es)", details=tuple(problems), elapsed_s=elapsed)
    return CheckResult(name, "OK", f"month {manifest.get('month', '?')} pinned & verified", elapsed_s=elapsed)


def check_smoke_decode() -> CheckResult:
    name = "smoke-decode"
    t0 = time.monotonic()
    py_script = (
        "import json, ultravin as uv; "
        f"canary = {CANARY_VIN!r}; "
        f"vins = {CONTRACT_VINS!r}; "
        "res = uv.decode(canary); "
        "attrs = res['attributes']; "
        "assert len(attrs) >= 20, f'{len(attrs)} attributes (looks like empty stub)'; "
        "assert attrs.get('Make') == 'HONDA', f\"Make={attrs.get('Make')!r}\"; "
        "assert attrs.get('Model Year') == '2003', f\"Model Year={attrs.get('Model Year')!r}\"; "
        "assert res.get('model_year') == 2003, f\"model_year={res.get('model_year')!r}\"; "
        "assert all(json.loads(uv.decode_json(v)) == uv.decode(v) for v in vins), 'decode_json mismatch'; "
        "assert all(uv.decode_batch([v]*3) == [uv.decode(v)]*3 for v in vins), 'decode_batch mismatch'"
    )
    problems: list[str] = []
    try:
        py_proc = run_cmd(["uv", "run", "--frozen", "--no-sync", "--", "python", "-c", py_script], timeout=15.0)
        if py_proc.returncode != 0:
            err = "\n".join(p for p in (py_proc.stdout, py_proc.stderr) if p).strip()
            problems.append("python decode contract failed:")
            problems.extend(trim_lines(err.splitlines(), max_lines=10))
    except (OSError, subprocess.TimeoutExpired) as exc:
        problems.append(f"python decode smoke failed: {exc}")

    try:
        cli_proc = run_cmd(
            ["uv", "run", "--frozen", "--no-sync", "--", "ultravin", "decode", CANARY_VIN],
            timeout=15.0,
        )
        if cli_proc.returncode != 0:
            err = (cli_proc.stderr or cli_proc.stdout).strip()
            problems.append(f"cli decode exit {cli_proc.returncode}: {err[:160]}")
        else:
            parsed = json.loads(cli_proc.stdout)
            if parsed.get("model_year") != 2003 or (parsed.get("attributes") or {}).get("Make") != "HONDA":
                problems.append("cli decode output did not match expected Honda 2003")
    except (OSError, subprocess.TimeoutExpired, json.JSONDecodeError) as exc:
        problems.append(f"cli decode smoke failed: {exc}")

    elapsed = time.monotonic() - t0
    if problems:
        return CheckResult(name, "FAIL", "decode smoke failed", details=tuple(problems), elapsed_s=elapsed)
    return CheckResult(name, "OK", f"python + CLI decode ({len(CONTRACT_VINS)} contract VINs)", elapsed_s=elapsed)


def run_local_checks() -> list[CheckResult]:
    return [
        _run_simple_cmd(
            "fmt-python",
            ["uv", "run", "--frozen", "--no-sync", "--", "ruff", "format", "--check", "."],
            ok_summary="formatted",
            timeout=30.0,
        ),
        _run_simple_cmd(
            "fmt-rust",
            ["cargo", "fmt", "--all", "--", "--check"],
            ok_summary="formatted",
            timeout=30.0,
        ),
        _run_simple_cmd(
            "lint-python",
            ["uv", "run", "--frozen", "--no-sync", "--", "ruff", "check", "."],
            ok_summary="clean",
            timeout=30.0,
        ),
        _run_simple_cmd(
            "lint-workflows",
            ["uv", "run", "--frozen", "--only-group", "workflow-lint", "--", "actionlint"],
            ok_summary="clean",
            timeout=45.0,
        ),
        _run_simple_cmd(
            "typecheck-python",
            ["uv", "run", "--frozen", "--no-sync", "--", "ty", "check"],
            ok_summary="clean",
            timeout=30.0,
        ),
        check_clippy_rust(),
        _run_simple_cmd(
            "test-rust",
            ["cargo", "test", "--locked", "--workspace", "--exclude", "ultravin-py", "--all-features"],
            ok_summary="passed",
            timeout=90.0,
            keep_tail=True,
            detail_filter=_filter_cargo_test_failures,
        ),
        _run_simple_cmd(
            "test-python",
            ["uv", "run", "--frozen", "--no-sync", "--", "pytest", "-n", "auto", "--tb=short", "-q"],
            ok_summary="passed",
            timeout=90.0,
            keep_tail=True,
            detail_filter=_filter_pytest_failures,
        ),
        _run_simple_cmd(
            "audit-cargo",
            ["cargo", "audit"],
            ok_summary="clean",
            timeout=45.0,
            require_bin="cargo-audit",
        ),
        _run_simple_cmd(
            "audit-cargo-deny",
            ["cargo", "deny", "check"],
            ok_summary="clean",
            timeout=45.0,
            require_bin="cargo-deny",
        ),
        check_audit_python(),
        _run_simple_cmd(
            "audit-osv",
            ["osv-scanner", "scan", "source", "--recursive", "."],
            ok_summary="clean",
            timeout=45.0,
            require_bin="osv-scanner",
        ),
        check_smoke_data_pin(),
        check_smoke_decode(),
    ]


def run_all_checks(
    github_runner: Callable[[], list[CheckResult]] = run_github_checks,
    local_runner: Callable[[], list[CheckResult]] = run_local_checks,
) -> tuple[list[CheckResult], float]:
    t0 = time.monotonic()
    with ThreadPoolExecutor(max_workers=2) as pool:
        gh_future = pool.submit(github_runner)
        local_results = local_runner()
        gh_results = gh_future.result()
    return [*gh_results, *local_results], time.monotonic() - t0


def summarize_and_print(results: Sequence[CheckResult], total_s: float) -> int:
    ok_count = 0
    skip_count = 0
    fail_count = 0
    for result in results:
        print(format_result(result))
        if result.status == "OK":
            ok_count += 1
        elif result.status == "SKIP":
            skip_count += 1
        else:
            fail_count += 1
    print(f"Summary: {ok_count} ok, {skip_count} skipped, {fail_count} failed ({total_s:.1f}s)")
    return 1 if fail_count > 0 else 0


@app.command()
def main() -> None:
    """Run all read-only GitHub and local maintenance checks."""
    os.environ.setdefault("UV_FROZEN", "1")
    results, total_s = run_all_checks()
    raise typer.Exit(code=summarize_and_print(results, total_s))


if __name__ == "__main__":
    app()
