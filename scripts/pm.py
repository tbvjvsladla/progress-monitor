#!/usr/bin/env python3
"""progress-monitor executor for a two-layer campaign.

It runs only the checks the campaign declares, and writes phase states, gate
records, receipts and journey events. It also decides whether a Stop hook should
keep the main agent going. It never judges acceptance, and it is not a trust
boundary: the owner of the files can still edit them by hand.

Usage: pm.py [--campaigns <dir>] [--executor <who>] <command> ...
       pm.py init [--harness claude|codex|agy|both|all] [--apply]   lay campaigns/ and the Stop hook
Exit codes: 0 ok, 1 a check failed or the request was refused, 2 usage or
unreadable input. `stop-hook` always exits 0.

The rules this file implements are written in ../references/ (gate.md,
monitor.md, direction.md). File formats are in campaigns/README.md (the package
copy is assets/campaigns/README.md).
"""
from __future__ import annotations

import argparse
import contextlib
import fcntl
import hashlib
import json
import os
import platform
import re
import signal
import subprocess
import sys
import tarfile
import time
from datetime import datetime, timedelta, timezone
from pathlib import Path

sys.modules.setdefault("pm", sys.modules[__name__])     # pm_watch imports this module as `pm`, also under __main__

SKILL_DIR = Path(__file__).resolve().parents[1]
HARNESS_DIRS = (".claude", ".agents", ".codex")


def project_root() -> Path:
    """The project the skill is installed in.

    PM_PROJECT_ROOT wins. Otherwise a skill folder at <root>/skills/<name>,
    <root>/.claude/skills/<name> or <root>/.agents/skills/<name> gives <root>.
    A folder anywhere else (a checkout of the package itself) uses the current
    directory.
    """
    env = os.environ.get("PM_PROJECT_ROOT")
    if env:
        return Path(env).resolve()
    parent = SKILL_DIR.parent
    if parent.name == "skills":
        root = parent.parent
        return root.parent if root.name in HARNESS_DIRS else root
    return Path.cwd().resolve()


REPO = project_root()


def skill_command() -> str:
    """The pm.py command as a project-relative path when the skill lives inside the project."""
    script = SKILL_DIR / "scripts" / "pm.py"
    try:
        shown = script.relative_to(REPO).as_posix()
    except ValueError:
        shown = str(script)
    return f"python3 -B {shown}"


TOOL = "progress-monitor"
SCHEMA = 2
SUFFIX = ".status.json"
FINAL = "_final"
PM = skill_command()
NAME = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*$")
SECTIONS = ("목표", "확인된 사실", "적용한 변경", "검증", "막다른 길", "남은 계획")
REVIEW = ("none", "user-request", "high-impact", "judgment")
CELL_TYPES = ("build", "verify", "diagnose", "measure")
DIAG_NAME_RE = re.compile(r"(?:^|[-_])(diag|diagnose|debug|probe|investigate)(?:[-_]|$)", re.IGNORECASE)
HUNK_RE = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")
SHA256_LINE_RE = re.compile(r"^([0-9a-fA-F]{64})\s+\*?(.+)$")
DEFAULT_BUDGETS = {
    "stall_stops": 2, "stop_block_cap": 6, "stall_retries": 1, "phase_minutes": 90,
    "auto_cells": 5, "forced_reruns_per_check": 1, "forced_reruns_total": 3,
    "exec_retries": 2, "check_timeout_s": 1800, "explore_candidates": 3, "explore_rounds": 6,
}
DEFAULT_MONITOR = {
    "session": None, "digest": None, "unchanged": 0, "blocks": 0, "released": False,
    "stalls": {}, "refused_since": 0, "total_blocks": 0, "last_block_utc": None, "last_brief_utc": None,
}
# Events only the executor may write; `event` refuses them.
RESERVED_EVENTS = {
    "campaign-open", "phase-start", "phase-retry", "phase-close", "check", "gate", "final",
    "gate-reopen", "cell-add", "cell-cancel", "regroup", "cell-reopen", "cell-stop", "cell-resume",
    "cell-close", "review", "review-accept", "hitl", "hitl-answer", "invalidate", "explore-open", "hang",
    "monitor-release", "brief", "campaign-close", "campaign-pause", "campaign-resume",
    "cell-type-set", "type-backfill", "verify-plan", "verify-close", "receipts-import",
    "briefing-set", "policy-set", "approval", "approval-revoke",
    "session-handover", "session-handover-request", "session-yield", "resource-reclaimed",
}
# Decisions a person may approve in advance. Every other kind, and `hang`, always goes to the person.
APPROVAL_KINDS = ("attempt-budget", "forced-rerun", "cell-resume", "approach")
# The events that move a whole campaign; the last one says whether it is open, paused or closed.
CAMPAIGN_EVENTS = ("campaign-open", "campaign-pause", "campaign-resume", "campaign-close")
GROUP_CANCELLED, GROUP_STOPPED, GROUP_WAITING = "취소", "멈춤", "기다림"
GROUP_PASSED, GROUP_FAILED, GROUP_ACTIVE = "통과", "실패", "진행"


class Refused(Exception):
    """The request is understood but not allowed now (exit 1)."""

    def __init__(self, refused: str, **detail):
        super().__init__(refused)
        self.payload = {"ok": False, "refused": refused, **detail}


class Usage(Exception):
    """Bad arguments or unreadable input (exit 2)."""


# --- small helpers --------------------------------------------------------------

def now() -> datetime:
    """The present time; PM_NOW (an ISO time with a zone) fixes it for tests and replays."""
    fixed = os.environ.get("PM_NOW")
    if not fixed:
        return datetime.now(timezone.utc)
    moment = parse_time(fixed)
    if moment is None:
        raise Usage("PM_NOW must be an ISO time with a time zone")
    return moment


def stamp(moment: datetime | None = None) -> str:
    return (moment or now()).isoformat(timespec="microseconds")


def parse_time(text: object) -> datetime | None:
    if not isinstance(text, str):
        return None
    try:
        moment = datetime.fromisoformat(text.replace("Z", "+00:00"))
    except ValueError:
        return None
    return moment if moment.tzinfo else None


def read_json(path: Path, default: object = None) -> object:
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        if default is not None:
            return json.loads(json.dumps(default))
        raise Usage(f"{path}: missing") from None
    except (json.JSONDecodeError, UnicodeDecodeError) as exc:
        raise Usage(f"{path}: not JSON ({exc})") from None


def write_json(path: Path, data: object) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    temp = path.with_name(path.name + ".tmp")
    temp.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    os.replace(temp, path)


def alive(pid: object) -> bool:
    if not isinstance(pid, int) or pid <= 0:
        return False
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    except PermissionError:
        return True
    return True


PROC = Path("/proc")


def pid_namespace() -> str | None:
    """The pid namespace of this process; a sandbox has its own, where the numbers mean something else."""
    try:
        return os.readlink(PROC / "self" / "ns" / "pid")
    except FileNotFoundError:
        return None


def process_start(pid: int) -> str | None:
    """The kernel's start time of a process, which tells a reused pid from the original one."""
    try:
        text = (PROC / str(pid) / "stat").read_text(encoding="utf-8")
    except (FileNotFoundError, ProcessLookupError):
        return None
    return text.rsplit(")", 1)[1].split()[19]


def process_age(started: str) -> float:
    """Seconds since a process started, from the start time `process_start` gave."""
    uptime = float((PROC / "uptime").read_text(encoding="utf-8").split()[0])
    return max(0.0, uptime - int(started) / os.sysconf("SC_CLK_TCK"))


def host_pid(pid: int, namespace: str) -> int | None:
    """This process's number for a pid recorded inside another namespace, or None when it cannot be found."""
    for folder in PROC.glob("[0-9]*"):
        try:
            if os.readlink(folder / "ns" / "pid") != namespace:
                continue
            status = (folder / "status").read_text(encoding="utf-8")
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            continue          # it ended meanwhile, or belongs to someone else
        numbers = next((line.split()[1:] for line in status.splitlines() if line.startswith("NSpid:")), [])
        if numbers and numbers[-1] == str(pid):
            return int(folder.name)
    return None


def record_alive(record: dict | None) -> bool | None:
    """Whether a recorded process runs: True, False, or None when nobody can tell (which is not dead)."""
    if not record or not record.get("pid"):
        return None
    pid, namespace = record["pid"], record.get("pid_ns")
    if namespace and namespace != pid_namespace():
        pid = host_pid(pid, namespace)
        if pid is None:
            return None
    start = process_start(pid)
    return start is not None and record.get("pid_start") in (None, start)


def git(root: Path, *args: str) -> tuple[int, str]:
    try:
        done = subprocess.run(["git", "-C", str(root), *args], capture_output=True, text=True, timeout=120)
    except (OSError, subprocess.TimeoutExpired) as exc:
        return 1, str(exc)
    return done.returncode, done.stdout.strip()


def key_sha256(data: object) -> str:
    """Deterministic cache/state key identifier for a JSON-serializable object."""
    encoded = json.dumps(data, sort_keys=True, ensure_ascii=False).encode("utf-8")
    return hashlib.sha256(encoded).hexdigest()


def file_sha256(path: Path) -> str:
    """SHA-256 hex digest of a file for external sha256sum manifest verification."""
    hasher = hashlib.sha256()
    with path.open("rb") as handle:
        while True:
            chunk = handle.read(65536)
            if not chunk:
                break
            hasher.update(chunk)
    return hasher.hexdigest()


def git_blob_id(data: bytes) -> str:
    """Compute a Git blob object ID from bytes via git hash-object."""
    done = subprocess.run(["git", "hash-object", "--stdin"], input=data, capture_output=True, timeout=60)
    if done.returncode != 0:
        raise Usage(f"git hash-object failed: {done.stderr.decode('utf-8', errors='replace').strip()}")
    return done.stdout.decode("utf-8").strip()


def execute(cmd: str, cwd: Path, timeout: float, log_path: Path, env: dict[str, str] | None = None) -> dict:
    """Run one shell command, keep its output in log_path, and classify the end."""
    log_path.parent.mkdir(parents=True, exist_ok=True)
    started = now()
    code, error = None, None
    run_env = {**os.environ, **env} if env else None
    try:
        with log_path.open("wb") as log:
            proc = subprocess.Popen(cmd, shell=True, cwd=str(cwd), stdout=log, stderr=subprocess.STDOUT,
                                    stdin=subprocess.DEVNULL, start_new_session=True, env=run_env)
            try:
                code = proc.wait(timeout=timeout)
            except subprocess.TimeoutExpired:
                with contextlib.suppress(ProcessLookupError, PermissionError):
                    os.killpg(proc.pid, signal.SIGKILL)
                proc.wait()
                error = "timeout"
    except OSError as exc:
        error = "spawn"
        with log_path.open("ab") as log:
            log.write(f"[{TOOL}] could not start the command: {exc}\n".encode())
    ended = now()
    if error is None and code is not None:
        if code < 0 or 128 < code <= 128 + 64:
            error = "signal"      # the shell reports 128+N for a command killed by signal N
        elif code in (126, 127):
            error = "not-found"
    try:
        output = log_path.read_text(encoding="utf-8", errors="replace")
    except OSError:
        output = ""
    return {"exit_code": None if error == "timeout" else code, "error": error, "output": output,
            "started": stamp(started), "ended": stamp(ended),
            "seconds": round((ended - started).total_seconds(), 3)}


# --- campaign state -------------------------------------------------------------

def pm_prefix(base: Path, instance: str | None = None) -> str:
    """The command prefix to print in guidance, with --campaigns and --instance when needed."""
    if base == (REPO / "campaigns").resolve():
        prefix = PM
    else:
        try:
            shown = base.relative_to(REPO.resolve()).as_posix()
        except ValueError:
            shown = str(base)
        prefix = f"{PM} --campaigns {shown}"
    if instance:
        import pm_multi
        if len(pm_multi.active_instances(base)) > 1:
            return f"{prefix} --instance {instance}"
    return prefix


def read_events(path: Path) -> list[dict]:
    """The journey's events in order; lines that are not JSON objects are skipped."""
    found = []
    if path.is_file():
        for line in path.read_text(encoding="utf-8").splitlines():
            try:
                event = json.loads(line)
            except json.JSONDecodeError:
                continue
            if isinstance(event, dict):
                found.append(event)
    return found


def campaign_state(events: list[dict]) -> str | None:
    """"open", "paused" or "closed" by the last campaign-level event, or None before the campaign is opened."""
    state = None
    for event in events:
        name = event.get("event")
        if name in CAMPAIGN_EVENTS:
            state = {"campaign-pause": "paused", "campaign-close": "closed"}.get(name, "open")
    return state


def paused_instances(base: Path) -> list[str]:
    """Instances in this campaigns folder whose last campaign-level event is a pause."""
    if not base.is_dir():
        return []
    return [d.name for d in sorted(base.iterdir())
            if d.is_dir() and NAME.match(d.name) and campaign_state(read_events(d / "journey.jsonl")) == "paused"]


class Campaign:
    def __init__(self, base: Path, executor: str, instance: str | None = None):
        import pm_multi
        self.base = base
        self.executor = executor
        name = pm_multi.resolve_instance(base, instance)
        self.dir = base / name
        if not self.dir.is_dir():
            raise Usage(f"{self.dir}: instance folder missing")
        self._probe: dict[str, dict] = {}
        self._ids: dict[tuple, object] = {}
        self._events: list[dict] | None = None
        self.reload()

    # -- declaration
    def reload(self) -> None:
        decl = read_json(self.dir / "campaign.json")
        if not isinstance(decl, dict) or decl.get("schema_version") != SCHEMA:
            raise Usage(f"campaign.json: schema_version must be {SCHEMA}")
        for key, kind in (("target", dict), ("phases", list), ("checks", list), ("groups", list),
                          ("final", dict), ("cells", list)):
            if not isinstance(decl.get(key), kind):
                raise Usage(f"campaign.json: {key} is missing or malformed")
        self.decl = decl
        self._events = None
        self._ids = {}
        root = Path(str(decl["target"].get("root", "")))
        self.root = root if root.is_absolute() else (self.base.parent / root)

    @property
    def pm(self) -> str:
        return pm_prefix(self.base, self.dir.name)

    def save_decl(self) -> None:
        write_json(self.dir / "campaign.json", self.decl)

    def budget(self, name: str) -> int:
        value = (self.decl.get("budgets") or {}).get(name, DEFAULT_BUDGETS[name])
        return value if isinstance(value, int) and not isinstance(value, bool) else DEFAULT_BUDGETS[name]

    @property
    def phases(self) -> list[str]:
        return self.decl["phases"]

    def cell(self, name: str) -> dict:
        for entry in self.decl["cells"]:
            if entry.get("cell") == name:
                entry.setdefault("state", "open")
                entry.setdefault("origin", "plan")
                entry.setdefault("parent", None)
                entry.setdefault("review", "none")
                entry.setdefault("needs", [])
                return entry
        raise Usage(f"unknown cell {name!r}")

    def cells(self) -> list[dict]:
        return [self.cell(entry["cell"]) for entry in self.decl["cells"]]

    def group(self, name: str) -> dict:
        for entry in self.decl["groups"]:
            if entry.get("group") == name:
                return entry
        raise Usage(f"unknown group {name!r}")

    def has_group(self, name: str) -> bool:
        return any(entry.get("group") == name for entry in self.decl["groups"])

    def check(self, name: str) -> dict:
        for entry in self.decl["checks"]:
            if entry.get("id") == name:
                return entry
        raise Usage(f"unknown check {name!r}")

    def members(self, group: str, live: bool = True) -> list[dict]:
        return [c for c in self.cells() if c["group"] == group and (not live or c["state"] != "cancelled")]

    # -- lock
    @contextlib.contextmanager
    def lock(self, wait: float | None = None):
        """Hold the instance lock while state is read and written. Never held while a check runs."""
        wait = float(os.environ.get("PM_LOCK_WAIT_S", "30")) if wait is None else wait
        handle = (self.dir / ".lock").open("a+")
        deadline = time.monotonic() + wait
        try:
            while True:
                try:
                    fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    break
                except OSError:
                    if time.monotonic() >= deadline:
                        raise Usage(f"{self.dir / '.lock'}: could not take the lock in {wait:g}s") from None
                    time.sleep(0.05)
            self.reload()
            yield
        finally:
            with contextlib.suppress(OSError):
                fcntl.flock(handle, fcntl.LOCK_UN)
            handle.close()

    # -- journey
    def events(self) -> list[dict]:
        if self._events is None:
            self._events = read_events(self.dir / "journey.jsonl")
        return self._events

    def emit(self, name: str, **fields) -> dict:
        events = self.events()
        moment = now()
        last = parse_time(events[-1].get("utc")) if events else None
        if last is not None and moment < last:
            moment = last
        event = {"utc": stamp(moment), "event": name, **fields}
        with (self.dir / "journey.jsonl").open("a", encoding="utf-8") as handle:
            handle.write(json.dumps(event, ensure_ascii=False) + "\n")
        events.append(event)
        return event

    # -- phase files
    def phase_path(self, cell: str, phase: str) -> Path:
        return self.dir / "cells" / cell / "phases" / f"{phase}{SUFFIX}"

    def phase(self, cell: str, phase: str) -> dict:
        if phase not in self.phases:
            raise Usage(f"unknown phase {phase!r}")
        data = read_json(self.phase_path(cell, phase))
        if not isinstance(data, dict) or not isinstance(data.get("proof"), dict):
            raise Usage(f"{self.phase_path(cell, phase)}: malformed phase file")
        data.setdefault("attempt", 1)
        data.setdefault("retries", 0)
        return data

    def save_phase(self, cell: str, phase: str, data: dict) -> None:
        write_json(self.phase_path(cell, phase), data)

    # -- gates
    def gate(self, group: str) -> dict:
        blank = {"schema_version": SCHEMA, "group": group, "state": "pending", "runs": 0, "started": None,
                 "ended": None, "members": [], "hitl": None, "checks": []}
        data = read_json(self.dir / "gates" / f"{group}{SUFFIX}", blank)
        if not isinstance(data, dict):
            raise Usage(f"gates/{group}{SUFFIX}: malformed gate record")
        return data

    def save_gate(self, group: str, data: dict) -> None:
        write_json(self.dir / "gates" / f"{group}{SUFFIX}", data)

    def group_state(self, group: str) -> str:
        cells = self.members(group)
        if not cells:
            return GROUP_CANCELLED
        if any(c["state"] == "stopped" for c in cells):
            return GROUP_STOPPED
        gate = self.gate(group)["state"]
        if gate == "waiting" or any(c["state"] == "waiting" for c in cells):
            return GROUP_WAITING
        return {"passed": GROUP_PASSED, "failed": GROUP_FAILED}.get(gate, GROUP_ACTIVE)

    # -- monitor
    def monitor(self) -> dict:
        data = read_json(self.dir / "monitor.json", DEFAULT_MONITOR)
        if not isinstance(data, dict):
            raise Usage("monitor.json: malformed")
        return {**json.loads(json.dumps(DEFAULT_MONITOR)), **data}

    def save_monitor(self, data: dict) -> None:
        write_json(self.dir / "monitor.json", data)

    # -- receipts
    def receipts(self, check: str) -> list[dict]:
        folder = self.dir / "receipts" / check
        found = []
        for path in folder.glob("*.json") if folder.is_dir() else []:
            if path.stem.isdigit():
                data = read_json(path)
                if isinstance(data, dict):
                    data["_path"] = f"receipts/{check}/{path.name}"
                    found.append(data)
        return sorted(found, key=lambda r: r.get("n", 0))

    def all_receipts(self) -> list[dict]:
        folder = self.dir / "receipts"
        names = sorted(p.name for p in folder.iterdir() if p.is_dir()) if folder.is_dir() else []
        return [receipt for name in names for receipt in self.receipts(name)]

    def invalidated_at(self, check: str) -> datetime | None:
        path = self.dir / "receipts" / check / "invalidated.json"
        if not path.is_file():
            return None
        data = read_json(path)
        return parse_time(data.get("utc")) if isinstance(data, dict) else None

    def usable(self, receipt: dict, check: str | None = None) -> bool:
        """A receipt (or its covers entry for `check`) written before an invalidation is not used."""
        cut = self.invalidated_at(check or receipt.get("check", ""))
        ended = parse_time(receipt.get("ended"))
        return cut is None or (ended is not None and ended >= cut)

    # -- fingerprints
    def input_ids(self, root: Path, inputs: list) -> dict:
        ids = {}
        for item in inputs:
            path = str(item).strip().strip("/") or "."
            key = (str(root), path)
            if key not in self._ids:
                code, out = git(root, "rev-parse", "--verify", "--quiet", "HEAD:./" + ("" if path == "." else path))
                self._ids[key] = out if code == 0 and out else None
            ids[str(item)] = self._ids[key]
        return ids

    def probe(self, root: Path) -> dict:
        key = str(root)
        if key not in self._probe:
            outputs = {}
            for cmd in self.decl["target"].get("env_probe") or []:
                try:
                    done = subprocess.run(str(cmd), shell=True, cwd=str(root), capture_output=True, text=True,
                                          timeout=60, stdin=subprocess.DEVNULL)
                    outputs[str(cmd)] = (done.stdout + done.stderr).strip() if done.returncode == 0 \
                        else f"exit {done.returncode}: {(done.stdout + done.stderr).strip()}"
                except (OSError, subprocess.TimeoutExpired) as exc:
                    outputs[str(cmd)] = f"error: {type(exc).__name__}"
            self._probe[key] = outputs
        return self._probe[key]

    def fingerprint(self, check: dict, root: Path) -> dict:
        """Rule 1: say whether a result at this input can be reused, and give the key."""
        inputs = list(check.get("inputs") or [])
        why = None
        if not inputs:
            why = "no-inputs"
        elif git(root, "rev-parse", "--is-inside-work-tree")[0] != 0:
            why = "not-git"
        else:
            code, out = git(root, "status", "--porcelain", "--", *[str(item) for item in inputs])
            if code != 0 or out:
                why = "uncommitted-input"
            elif any(value is None for value in self.input_ids(root, inputs).values()):
                why = "unresolved-input"  # not in HEAD: a glob, a missing or ignored path, a folder of another repo
        key = {"cmd": check["cmd"], "cwd": check.get("cwd", "."), "expect": check["expect"],
               "env": {str(name): os.environ.get(str(name)) for name in check.get("env") or []},
               "inputs": self.input_ids(root, inputs) if why != "not-git" else {str(i): None for i in inputs},
               "host": platform.node(), "env_probe": self.probe(root) if root.is_dir() else {}}
        digest = key_sha256(key)
        return {"key": key, "sha": digest, "reusable": why is None, "why": why}

    # -- hitl bookkeeping
    def hitls(self) -> list[dict]:
        answers = {e.get("id"): e for e in self.events() if e.get("event") == "hitl-answer"}
        return [{**e, "answer": answers.get(e.get("id"))} for e in self.events() if e.get("event") == "hitl"]

    def open_hitl(self, kind: str, question: str, **target) -> str:
        for item in self.hitls():
            if item["answer"] is None and item.get("kind") == kind and all(item.get(k) == v for k, v in target.items()):
                return item["id"]
        ident = f"h{sum(1 for e in self.events() if e.get('event') == 'hitl') + 1}"
        self.emit("hitl", id=ident, kind=kind, question=question, **target)
        return ident

    def allows(self, kind: str, **target) -> int:
        return sum(1 for item in self.hitls() if item.get("kind") == kind and item["answer"] is not None
                   and item["answer"].get("allow") is True and all(item.get(k) == v for k, v in target.items()))


# --- deciding and running one check ---------------------------------------------

def decide(camp: Campaign, check: dict, root: Path, scope: str, force: bool) -> dict:
    """Apply the rule table (first match). Returns action run|skip|refuse with the outcome."""
    fp = camp.fingerprint(check, root)
    if not fp["reusable"]:
        return {"action": "run", "outcome": "ran", "rule": 1, "fp": fp, "reason": fp["why"]}
    if force:
        return {"action": "run", "outcome": "forced", "rule": 2, "fp": fp}
    same = [r for r in camp.receipts(check["id"])
            if r.get("reusable") and r.get("key_sha256") == fp["sha"] and camp.usable(r)
            and (scope != "final" or r.get("scope") == "final")]
    verdicts = [r for r in same if r.get("result") in ("PASS", "FAIL")]
    if verdicts:
        last = verdicts[-1]
        if last["result"] == "PASS":
            return {"action": "skip", "outcome": "reused", "rule": 3, "fp": fp, "receipt": last["_path"]}
        return {"action": "refuse", "outcome": "refused", "rule": 4, "fp": fp, "receipt": last["_path"],
                "reason": "same-input-fail"}
    cap = camp.budget("exec_retries") + 1 + camp.allows("exec-retry-cap", check=check["id"])
    if len(same) >= cap:
        return {"action": "refuse", "outcome": "refused", "rule": 5, "fp": fp, "receipt": same[-1]["_path"],
                "reason": "exec-retry-cap"}
    if scope != "final":
        for wider in camp.decl["checks"]:
            if check["id"] not in (wider.get("covers") or []) or wider["id"] == check["id"]:
                continue
            wide_fp = camp.fingerprint(wider, root)
            if not wide_fp["reusable"]:
                continue
            wide = [r for r in camp.receipts(wider["id"])
                    if r.get("reusable") and r.get("key_sha256") == wide_fp["sha"] and camp.usable(r)
                    and r.get("result") in ("PASS", "FAIL")]
            if not wide or wide[-1]["result"] != "PASS":
                continue
            entry = (wide[-1].get("covers") or {}).get(check["id"])
            if isinstance(entry, dict) and entry.get("inputs") == fp["key"]["inputs"] \
                    and camp.usable(wide[-1], check["id"]):
                return {"action": "skip", "outcome": "covered", "rule": 6, "fp": fp, "via": wide[-1]["_path"]}
    return {"action": "run", "outcome": "ran", "rule": 7, "fp": fp}


def covered_inputs(camp: Campaign, check: dict, root: Path) -> dict:
    """The inputs of the checks this one covers, as they are before the run starts."""
    covers = {}
    for narrow in check.get("covers") or []:
        with contextlib.suppress(Usage):
            fp = camp.fingerprint(camp.check(narrow), root)
            if fp["reusable"]:      # uncommitted or unresolved inputs cannot be said to be covered
                covers[narrow] = {"inputs": fp["key"]["inputs"]}
    return covers


def run_check(camp: Campaign, check: dict, root: Path, scope: str, plan: dict,
              reason: str | None = None, explore: str | None = None) -> dict:
    """Run a check without the lock, then write its receipt and event under the lock."""
    cwd = root / str(check.get("cwd", "."))
    timeout = check.get("timeout_s") or camp.budget("check_timeout_s")
    temp = camp.dir / "logs" / f".{check['id']}-{os.getpid()}-{time.monotonic_ns()}.tmp"
    run_env = {"PM_INSTANCE": camp.dir.name, "PM_CAMPAIGNS_DIR": str(camp.base)}
    done = execute(check["cmd"], cwd, timeout, temp, env=run_env)
    if done["error"]:
        result = "ERROR"
    else:
        result = "PASS" if done["exit_code"] == 0 and check["expect"] in done["output"] else "FAIL"
    with camp.lock():
        number = max([r.get("n", 0) for r in camp.receipts(check["id"])] + [0]) + 1
        log = f"logs/{check['id']}-{number}.log"
        if temp.exists():
            os.replace(temp, camp.dir / log)
        else:
            (camp.dir / log).write_text("", encoding="utf-8")
        covers = plan.get("covers") or {}
        reusable, note = plan["fp"]["reusable"], plan.get("reason")
        if reusable and camp.fingerprint(check, root)["sha"] != plan["fp"]["sha"]:
            reusable, note, covers = False, "input-changed-during-run", {}   # nobody knows which input it read
        forced = plan["outcome"] == "forced"
        receipt = {
            "schema_version": SCHEMA, "check": check["id"], "n": number, "scope": scope,
            "key": plan["fp"]["key"], "key_sha256": plan["fp"]["sha"], "reusable": reusable,
            "result": result, "exit_code": done["exit_code"], "error": done["error"], "log": log,
            "started": done["started"], "ended": done["ended"], "seconds": done["seconds"],
            "executor": camp.executor, "forced": forced, "reason": reason if forced else note,
            "target": str(root), "explore": explore, "covers": covers,
        }
        path = f"receipts/{check['id']}/{number}.json"
        write_json(camp.dir / path, receipt)
        outcome = "error" if result == "ERROR" else plan["outcome"]
        camp.emit("check", check=check["id"], outcome=outcome, scope=scope, receipt=path,
                  reason=receipt["reason"])
    return {"check": check["id"], "outcome": outcome, "result": result, "receipt": path, "via": None,
            "reason": receipt["reason"]}


def skip_check(camp: Campaign, check: dict, scope: str, plan: dict) -> dict:
    """Record a check that was not run (reused, covered or refused). The lock is held by the caller."""
    pointer = plan.get("via") or plan.get("receipt")
    camp.emit("check", check=check["id"], outcome=plan["outcome"], scope=scope, receipt=pointer,
              reason=plan.get("reason"))
    if plan.get("reason") == "same-input-fail":
        monitor = camp.monitor()
        monitor["refused_since"] += 1
        camp.save_monitor(monitor)
    result = {"reused": "PASS", "covered": None}.get(plan["outcome"], "FAIL" if plan.get("rule") == 4 else None)
    return {"check": check["id"], "outcome": plan["outcome"], "result": result,
            "receipt": plan.get("receipt"), "via": plan.get("via"), "reason": plan.get("reason")}


def ordered(camp: Campaign, names: list[str]) -> list[dict]:
    """Checks of one gate, covering checks before the checks they cover."""
    checks = [camp.check(name) for name in dict.fromkeys(names)]
    placed: list[dict] = []
    waiting = list(checks)
    while waiting:
        ready = [c for c in waiting
                 if not any(c["id"] in (w.get("covers") or []) for w in waiting if w is not c)]
        for item in ready or waiting[:1]:
            placed.append(item)
            waiting.remove(item)
    return placed


def force_cap(camp: Campaign, check: str) -> str | None:
    """Return which forced-rerun cap is reached, or None."""
    forced = [r for r in camp.all_receipts() if r.get("forced")]
    per_check = sum(1 for r in forced if r.get("check") == check)
    if per_check >= camp.budget("forced_reruns_per_check") + camp.allows("forced-rerun-cap", check=check, cap="per-check"):
        return "per-check"
    if len(forced) >= camp.budget("forced_reruns_total") + camp.allows("forced-rerun-cap", cap="total"):
        return "total"
    return None


def gate_state(results: list[dict]) -> str:
    if any(r.get("reason") == "exec-retry-cap" for r in results):
        return "waiting"
    if any(r["result"] == "FAIL" or r.get("reason") == "same-input-fail" for r in results):
        return "failed"
    if any(r["outcome"] == "error" for r in results):
        return "pending"
    return "passed"


def run_checks(camp: Campaign, names: list[str], scope: str, force: str | None,
               reason: str | None, hitl_target: dict) -> tuple[list[dict], str | None]:
    """Evaluate every check of a gate in order; a failure does not stop the rest."""
    results, hitl = [], None
    for check in ordered(camp, names):
        with camp.lock():
            plan = decide(camp, check, camp.root, scope, force == check["id"])
            if plan["action"] == "run":
                plan["covers"] = covered_inputs(camp, check, camp.root)
            else:
                results.append(skip_check(camp, check, scope, plan))
                if plan.get("reason") == "exec-retry-cap":
                    hitl = camp.open_hitl("exec-retry-cap",
                                          f"검사 {check['id']}의 실행이 같은 입력에서 거듭 실패했다. 환경을 고친 뒤 "
                                          f"다시 돌려도 되는가?", check=check["id"], cap="per-check", **hitl_target)
                continue
        results.append(run_check(camp, check, camp.root, scope, plan, reason=reason))
    return results, hitl


def reset_final(camp: Campaign) -> None:
    gate = camp.gate(FINAL)
    if gate["state"] in ("passed", "failed"):
        gate["state"] = "pending"
        camp.save_gate(FINAL, gate)


def reopen_gate(camp: Campaign, group: str, reason: str, states: tuple = ("passed",)) -> bool:
    """Leave a settled gate: gate to pending, closed members back to open."""
    gate = camp.gate(group)
    if gate["state"] not in states:
        return False
    gate["state"] = "pending"
    camp.save_gate(group, gate)
    for cell in camp.members(group):
        if cell["state"] == "closed":
            cell["state"] = "open"
    camp.save_decl()
    camp.emit("gate-reopen", group=group, reason=reason)
    return True


def gate_blockers(camp: Campaign, group: str) -> list[str]:
    cells = camp.members(group)
    if not cells:
        return ["the group has no live member"]
    last = camp.phases[-1]
    problems = [f"{c['cell']} is {c['state']}" for c in cells if c["state"] != "open"]
    problems += [f"{c['cell']}/{last} is {camp.phase(c['cell'], last)['state']}" for c in cells
                 if camp.phase(c["cell"], last)["state"] != "done"]
    return problems


def member_attempts(camp: Campaign, group: str) -> dict:
    last = camp.phases[-1]
    return {c["cell"]: camp.phase(c["cell"], last)["attempt"] for c in camp.members(group)}


def running_elsewhere(gate: dict) -> bool:
    if not gate.get("started") or gate.get("ended"):
        return False
    namespace = gate.get("pid_ns")
    if not namespace or namespace == pid_namespace():
        return gate.get("pid") != os.getpid() and alive(gate.get("pid"))
    state = record_alive(gate)
    if state is None:          # cannot tell: it counts as running until its checks' time limit is over
        started = parse_time(gate.get("started"))
        return started is not None and (now() - started).total_seconds() <= gate.get("limit_s", 0)
    return state


def run_record(camp: Campaign, names: list[str]) -> dict:
    """What a starting gate records about itself, so that another process can tell whether it still runs."""
    limit = sum(camp.check(n).get("timeout_s") or camp.budget("check_timeout_s") for n in names)
    return {"pid": os.getpid(), "pid_ns": pid_namespace(), "limit_s": limit or camp.budget("check_timeout_s")}


# --- commands: open, pause, resume, phases --------------------------------------

def cmd_open(camp: Campaign, args) -> dict:
    import pm_multi
    bind_harness = getattr(args, "harness", None)
    bind_session_id = getattr(args, "session", None)
    bind_pid = getattr(args, "pid", None)
    if bind_session_id and not bind_harness:
        raise Usage("open --session requires --harness")
    resolved_session = pm_multi.session_from_env(bind_harness, bind_session_id) if bind_harness else None
    with pm_multi.root_lock(camp.base), camp.lock():
        if any(e.get("event") == "campaign-open" for e in camp.events()):
            raise Refused("already-open")
        pm_multi.check_target_exclusivity(camp.base, camp.dir.name, camp.decl)
        if bind_harness and resolved_session:
            pm_multi.validate_session_bind(camp.base, camp.dir.name, bind_harness, resolved_session)
        groups = [g["group"] for g in camp.decl["groups"]]
        ids = [c["id"] for c in camp.decl["checks"]]
        if "type_enforced" in camp.decl and not isinstance(camp.decl["type_enforced"], bool):
            raise Usage("campaign.json: type_enforced must be a boolean")
        for cell in camp.cells():
            if cell["group"] not in groups:
                raise Usage(f"cell {cell['cell']!r} is in unknown group {cell['group']!r}")
            cell_type = cell.get("type")
            if cell_type is not None and cell_type not in CELL_TYPES:
                raise Usage(f"cell {cell['cell']!r} type must be one of {', '.join(CELL_TYPES)}")
            for phase in camp.phases:
                camp.phase(cell["cell"], phase)
        for group in camp.decl["groups"]:
            for name in group["checks"]:
                if name not in ids:
                    raise Usage(f"group {group['group']!r} names unknown check {name!r}")
            if not all(isinstance(v, str) and v for v in group.get("provides") or []):
                raise Usage(f"group {group['group']!r}: provides must be a list of names")
        for cell in camp.cells():
            if not all(isinstance(v, str) and v for v in cell.get("requires") or []):
                raise Usage(f"cell {cell['cell']!r}: requires must be a list of names")
        wrong = misplaced_cells(camp.decl)
        if wrong:
            raise Refused("environment-unavailable", cells=wrong,
                          hint="each requirement belongs in the first group that provides it")
        briefing = {"on_phase": True, "every_hours": None, **(camp.decl.get("briefing") or {})}
        source = "default"
        if args.briefing_on_phase is not None:
            briefing["on_phase"] = args.briefing_on_phase == "true"
            source = "user"
        if args.briefing_every_hours is not None:
            briefing["every_hours"] = args.briefing_every_hours if args.briefing_every_hours > 0 else None
            source = "user"
        if args.briefing_every_minutes is not None:
            briefing["every_minutes"] = args.briefing_every_minutes if args.briefing_every_minutes > 0 else None
            source = "user"
        camp.decl["briefing"] = briefing
        camp.save_decl()
        for folder in ("gates", "receipts", "logs"):
            (camp.dir / folder).mkdir(exist_ok=True)
        camp.save_monitor(camp.monitor())
        pm_multi.add_active(camp.base, camp.dir.name)
        camp.emit("campaign-open", cells=[{"cell": c["cell"], "group": c["group"]} for c in camp.cells()],
                  groups=groups, briefing=briefing, briefing_source=source)
        binding = None
        if bind_harness and resolved_session:
            binding, _ = pm_multi.bind_session(
                camp.base, camp.dir.name, bind_harness, resolved_session,
                pid=bind_pid, sync_watch=True, executor=camp.executor, camp=camp, camp_locked=True,
            )
        result = {"ok": True, "campaign": camp.decl.get("id"), "briefing": briefing, "briefing_source": source}
        if binding is not None:
            result["binding"] = binding
        return result


def cmd_close(camp: Campaign, args) -> dict:
    """Close the campaign: stop any watcher worker, emit campaign-close, unbind session, remove from ACTIVE."""
    import pm_multi
    import pm_watch
    reason = args.reason.strip() if isinstance(args.reason, str) and args.reason.strip() else None
    with pm_multi.root_lock(camp.base), camp.lock():
        events = camp.events()
        if not any(e.get("event") == "campaign-open" for e in events):
            raise Refused("not-open")
        final = camp.gate(FINAL)
        if final.get("state") != "passed" and not reason:
            raise Refused("final-not-passed", state=final.get("state"),
                          hint="run final run first, or close anyway with --reason <why>")
        groups = [g["group"] for g in camp.decl["groups"]] + [FINAL]
        running = [name for name in groups if running_elsewhere(camp.gate(name))]
        if running:
            raise Refused("gate-running", groups=running, hint="close after the run ends")
        state = campaign_state(events)
        pm_watch.on_pause(camp)
        if state != "closed":
            camp.emit("campaign-close", **({"reason": reason} if reason else {}))
        pm_multi.remove_active(camp.base, camp.dir.name)
        pm_multi.unbind_session(camp.base, camp.dir.name)
        result = {"ok": True, "closed": camp.dir.name}
        if state == "closed":
            result["note"] = "the campaign was already closed; only ACTIVE was cleared"
        return result


def cmd_pause(camp: Campaign, args) -> dict:
    """Step the campaign aside without closing it: write campaign-pause, then remove this instance from ACTIVE."""
    import pm_multi
    import pm_watch
    if not args.reason.strip():
        raise Usage("pause needs a --reason")
    with pm_multi.root_lock(camp.base), camp.lock():
        state = campaign_state(camp.events())
        if state is None:
            raise Refused("not-open")
        if state == "closed":
            raise Refused("already-closed")
        groups = [g["group"] for g in camp.decl["groups"]] + [FINAL]
        running = [name for name in groups if running_elsewhere(camp.gate(name))]
        if running:
            raise Refused("gate-running", groups=running, hint="pause after the run ends")
        name = camp.dir.name
        result = {"ok": True, "paused": name, "resume": f"{pm_prefix(camp.base)} resume {name} --reason <why>"}
        pm_watch.on_pause(camp)
        if state == "open":
            camp.emit("campaign-pause", reason=args.reason)
        else:                               # a pause that stopped after its event only needs ACTIVE cleared
            result["note"] = "the campaign was already paused; only ACTIVE was cleared"
        pm_multi.remove_active(camp.base, name)
        pm_multi.unbind_session(camp.base, name)
        return result


def cmd_resume(base: Path, executor: str, args) -> dict:
    """Make a paused campaign active again: check target exclusivity, add to ACTIVE, write campaign-resume."""
    import pm_multi
    import pm_watch
    name = args.instance
    if not NAME.match(name):
        raise Usage(f"not an instance name: {name!r}")
    if not args.reason.strip():
        raise Usage("resume needs a --reason")
    decl_path = base / name / "campaign.json"
    if not decl_path.is_file():
        raise Usage(f"{base / name}: not a campaign instance")
    with pm_multi.root_lock(base):
        decl = read_json(decl_path)
        if not isinstance(decl, dict):
            raise Usage(f"{decl_path}: must be a JSON object")
        pm_multi.check_target_exclusivity(base, name, decl)
        camp = Campaign(base, executor, instance=name)
        with camp.lock():
            events = camp.events()
            state = campaign_state(events)
            if state != "paused":
                raise Refused("not-paused", state=state)
            paused_at = parse_time(next(e for e in reversed(events) if e.get("event") == "campaign-pause").get("utc"))
            seconds = round((now() - paused_at).total_seconds(), 3) if paused_at else None
            pm_multi.add_active(base, name)
            try:
                camp.emit("campaign-resume", reason=args.reason, paused_seconds=seconds)
            except OSError as exc:
                raise Usage(f"resume stopped before writing its event ({type(exc).__name__}: {exc}); "
                            f"run the same resume again to write its event") from exc
            reset_monitor(camp)
            pm_watch.on_resume(camp)
    return {"ok": True, "resumed": name, "paused_seconds": seconds, "next": f"{camp.pm} status"}


def cmd_briefing_set(camp: Campaign, args) -> dict:
    if args.every_minutes is None and args.on_phase is None:
        raise Usage("briefing set needs --every-minutes or --on-phase")
    with camp.lock():
        briefing = {"on_phase": True, "every_hours": None, **(camp.decl.get("briefing") or {})}
        if args.every_minutes is not None:
            briefing["every_minutes"] = args.every_minutes if args.every_minutes > 0 else None
            if not briefing["every_minutes"]:
                briefing["every_hours"] = None
        if args.on_phase is not None:
            briefing["on_phase"] = args.on_phase == "true"
        camp.decl["briefing"] = briefing
        camp.save_decl()
        camp.emit("briefing-set", briefing=briefing, ref=args.ref)
        return {"ok": True, "briefing": briefing}


def cmd_policy_set(camp: Campaign, args) -> dict:
    if not args.ref.strip():
        raise Usage("policy set needs --ref (where the user's decision is recorded)")
    changes = {key: value for key, value in (("cell_changes", args.cell_changes),
                                             ("worker_permission", args.worker_permission)) if value}
    if not changes:
        raise Usage("policy set needs --cell-changes or --worker-permission")
    with camp.lock():
        camp.decl["decisions"] = {**(camp.decl.get("decisions") or {}), **changes}
        camp.save_decl()
        camp.emit("policy-set", ref=args.ref, **changes)
        return {"ok": True, "decisions": camp.decl["decisions"]}


def declared_cell(decl: dict, name: str) -> dict:
    """The cell's entry in the declaration; a name the declaration lacks is an error."""
    for entry in decl["cells"]:
        if entry.get("cell") == name:
            return entry
    raise ValueError(f"unknown cell {name!r}")


def group_environments(decl: dict, groups: list[str]) -> list[str]:
    """What cells of these groups can count on, sorted: the provides of each group and of every group it waits
    for through the needs of its live members. Names the declaration lacks are passed over."""
    seen: set[str] = set()
    found: set[str] = set()
    todo = list(groups)
    while todo:
        name = todo.pop()
        if name in seen:
            continue
        group = next((g for g in decl["groups"] if g.get("group") == name), None)
        if group is None:
            continue
        seen.add(name)
        found.update(group.get("provides") or [])
        for member in decl["cells"]:
            if member.get("group") == name and member.get("state", "open") != "cancelled":
                todo += [declared_cell(decl, need).get("group") for need in member.get("needs") or []]
    return sorted(found)


def missing_environments(decl: dict, group: str, needs: list[str], requires: list[str]) -> list[str]:
    """The required environments that neither the group nor anything it waits for provides: a hidden cycle."""
    if not requires:
        return []
    have = group_environments(decl, [group] + [declared_cell(decl, need).get("group") for need in needs])
    return [env for env in requires if env not in have]


def misplaced(decl: dict, cell: dict) -> list[str]:
    """What the declared cell requires and its place cannot have."""
    return missing_environments(decl, cell.get("group"), cell.get("needs") or [], cell.get("requires") or [])


def misplaced_cells(decl: dict) -> dict[str, list[str]]:
    """Every declared cell, in declaration order, that requires what its place cannot have, with what is missing."""
    wrong = {}
    for entry in decl["cells"]:
        missing = misplaced(decl, entry)
        if missing:
            wrong[entry.get("cell")] = missing
    return wrong


def held_groups(decl: dict, gates: dict[str, str]) -> dict[str, list[str]]:
    """The groups a person's decision holds, in declaration order. "gates" lists the groups whose gate is held
    (a live member is stopped or waiting, or the gate waits); "members" lists those whose members are held as
    well (a live member is stopped, or the gate waits). gates maps a group to its gate state (pending when absent)."""
    held: dict[str, list[str]] = {"gates": [], "members": []}
    for group in decl["groups"]:
        name = group.get("group")
        states = [c.get("state", "open") for c in decl["cells"]
                  if c.get("group") == name and c.get("state", "open") != "cancelled"]
        if not states:
            continue
        if "stopped" in states or gates.get(name, "pending") == "waiting":
            held["gates"].append(name)
            held["members"].append(name)
        elif "waiting" in states:
            held["gates"].append(name)
    return held


def phase_blockers(decl: dict, phases: dict[str, dict[str, str]], gates: dict[str, str], cell: str,
                   phase: str) -> list[str]:
    """Why the cell's phase cannot start, go on or close. phases maps a cell to {phase: state} and gates maps a
    group to its gate state (pending when absent); they need only hold what the answer looks at."""
    entry = declared_cell(decl, cell)
    state = entry.get("state", "open")
    if state != "open":
        return [f"cell is {state}"]
    order = decl["phases"]
    own = phases.get(cell, {})
    problems = [f"{earlier} is not done" for earlier in order[:order.index(phase)] if own.get(earlier) != "done"]
    if phase == order[-1]:
        group = entry.get("group")
        for need in entry.get("needs") or []:
            other = declared_cell(decl, need)
            if other.get("state", "open") == "cancelled":
                continue
            if other.get("group") == group:
                if phases.get(need, {}).get(phase) != "done":
                    problems.append(f"needs {need}: its {phase} is not done")
            elif gates.get(other.get("group"), "pending") != "passed":
                problems.append(f"needs {need}: gate {other.get('group')} is not passed")
        for env in misplaced(decl, entry):
            problems.append(f"requires {env}: no group up to {group} provides it")
    return problems


def phase_problems(camp: Campaign, cell: dict, phase: str) -> list[str]:
    """phase_blockers over the phase files and gate records it looks at, read in its order and no others."""
    name = cell["cell"]
    phases: dict[str, dict[str, str]] = {name: {}}
    gates: dict[str, str] = {}
    if cell["state"] == "open":
        phases[name] = {p: camp.phase(name, p)["state"] for p in camp.phases[:camp.phases.index(phase)]}
        if phase == camp.phases[-1]:
            for need in cell.get("needs") or []:
                other = camp.cell(need)
                if other["state"] == "cancelled":
                    continue
                if other["group"] == cell["group"]:
                    phases.setdefault(need, {})[phase] = camp.phase(need, phase)["state"]
                else:
                    gates[other["group"]] = camp.gate(other["group"])["state"]
    return phase_blockers(camp.decl, phases, gates, name, phase)


def placement_refusal(cell: str, group: str, missing: list[str]) -> Refused:
    return Refused("environment-unavailable", cell=cell, group=group, missing=missing,
                   hint="move the requirement to the first group that provides it, or hand the placement "
                        "to a person (hitl open --kind placement); a retry cannot make it appear")


def cmd_phase_start(camp: Campaign, args) -> dict:
    with camp.lock():
        cell = camp.cell(args.cell)
        data = camp.phase(args.cell, args.phase)
        if data["state"] != "pending":
            raise Refused("phase-not-pending", state=data["state"])
        problems = phase_problems(camp, cell, args.phase)
        if problems:
            raise Refused("conditions-unmet", problems=problems)
        data.update(state="running", started=stamp(), ended=None)
        camp.save_phase(args.cell, args.phase, data)
        camp.emit("phase-start", cell=args.cell, phase=args.phase, attempt=data["attempt"])
        return {"ok": True, "cell": args.cell, "phase": args.phase, "state": "running", "attempt": data["attempt"]}


def cmd_phase_retry(camp: Campaign, args) -> dict:
    with camp.lock():
        cell = camp.cell(args.cell)
        data = camp.phase(args.cell, args.phase)
        if cell["state"] != "open" or data["state"] != "running":
            raise Refused("phase-not-running", cell_state=cell["state"], state=data["state"])
        problems = phase_problems(camp, cell, args.phase)
        if problems:
            raise Refused("conditions-unmet", problems=problems)
        if data["retries"] >= camp.budget("stall_retries"):
            raise Refused("stall-retries-spent", retries=data["retries"])
        data.update(attempt=data["attempt"] + 1, retries=data["retries"] + 1, started=stamp(), ended=None)
        camp.save_phase(args.cell, args.phase, data)
        camp.emit("phase-retry", cell=args.cell, phase=args.phase, attempt=data["attempt"])
        return {"ok": True, "cell": args.cell, "phase": args.phase, "state": "running", "attempt": data["attempt"]}


def cmd_phase_close(camp: Campaign, args) -> dict:
    with camp.lock():
        cell = camp.cell(args.cell)
        data = camp.phase(args.cell, args.phase)
        if cell["state"] != "open":
            raise Refused("cell-not-open", state=cell["state"])
        if args.attempt is not None and data["attempt"] != args.attempt:
            raise Refused("attempt-mismatch", attempt=data["attempt"], given=args.attempt)
        if data["state"] not in ("running", "failed"):
            raise Refused("phase-not-running", state=data["state"],
                          hint="phase start first" if data["state"] == "pending" else None)
        problems = phase_problems(camp, cell, args.phase)
        if problems:
            raise Refused("conditions-unmet", problems=problems)
        proof = data["proof"]
        if not str(proof.get("check") or "").strip() or not str(proof.get("expect") or "").strip():
            raise Usage("proof.check and proof.expect must be filled")
        index, log = 0, f"logs/{args.cell}-{args.phase}-{data['attempt']}.log"
        while (camp.dir / log).exists():
            index += 1
            log = f"logs/{args.cell}-{args.phase}-{data['attempt']}-{index}.log"
        (camp.dir / "logs").mkdir(exist_ok=True)
        (camp.dir / log).write_text("", encoding="utf-8")
        attempt = data["attempt"]
    run_env = {"PM_INSTANCE": camp.dir.name, "PM_CAMPAIGNS_DIR": str(camp.base)}
    done = execute(proof["check"], camp.root, camp.budget("check_timeout_s"), camp.dir / log, env=run_env)
    ok = done["error"] is None and done["exit_code"] == 0 and proof["expect"] in done["output"]
    with camp.lock():
        data = camp.phase(args.cell, args.phase)
        if data["attempt"] != attempt or data["state"] not in ("running", "failed"):
            raise Refused("phase-changed-meanwhile", state=data["state"], attempt=data["attempt"])
        data.update(state="done" if ok else "failed", ended=done["ended"])
        data["proof"].update(ok=ok, source=log)
        data["by"] = {"tool": TOOL, "log": log, "executor": camp.executor}
        if done["error"]:
            data["by"]["error"] = done["error"]
        camp.save_phase(args.cell, args.phase, data)
        camp.emit("phase-close", cell=args.cell, phase=args.phase, ok=ok, log=log)
    result = {"ok": ok, "cell": args.cell, "phase": args.phase, "state": data["state"], "log": log,
              "exit_code": done["exit_code"], "error": done["error"]}
    if not ok:
        raise Refused("proof-failed", **{k: v for k, v in result.items() if k != "ok"})
    return result


# --- commands: gates ------------------------------------------------------------

def check_force(camp: Campaign, names: list[str], force: str | None, reason: str | None, **target) -> None:
    if force is None:
        return
    if force not in names:
        raise Usage(f"--force names {force!r}, which this run does not include")
    if not reason or not reason.strip():
        raise Usage("--force needs --reason")
    if not camp.fingerprint(camp.check(force), camp.root)["reusable"]:
        return  # rule 1 runs it anyway; that is not a forced rerun
    cap = force_cap(camp, force)
    if cap:
        ident = camp.open_hitl("forced-rerun-cap",
                               f"검사 {force}의 강제 재실행이 상한({cap})에 닿았다. 한 번 더 허용하는가?",
                               check=force, cap=cap)
        raise Refused("forced-rerun-cap", check=force, cap=cap, hitl=ident)


def cmd_gate_run(camp: Campaign, args) -> dict:
    group = args.group
    with camp.lock():
        names = camp.group(group)["checks"]
        gate = camp.gate(group)
        if gate["state"] not in ("pending", "failed"):
            raise Refused(f"gate-{gate['state']}",
                          hint="gate reopen first" if gate["state"] == "passed" else "hitl answer first")
        if running_elsewhere(gate):
            raise Refused("gate-running", pid=gate.get("pid"))
        problems = gate_blockers(camp, group)
        if problems:
            raise Refused("members-not-done", problems=problems)
        verify_cells = [c for c in camp.members(group) if is_verify_plan_cell(camp, c)]
        if not names and not verify_cells:
            raise Refused("no-checks")
        check_force(camp, names, args.force, args.reason)
        members = member_attempts(camp, group)
        gate.update(started=stamp(), ended=None, runs=gate.get("runs", 0) + 1, **run_record(camp, names))
        camp.save_gate(group, gate)
    results, hitl = run_checks(camp, names, "gate", args.force, args.reason, {"group": group}) if names else ([], None)
    for vcell in verify_cells:
        results.append(run_gate_verify_cell(camp, group, vcell))
    with camp.lock():
        gate = camp.gate(group)
        state = gate_state(results)
        note = None
        if gate_blockers(camp, group) or member_attempts(camp, group) != members:
            state, note = "pending", "members-changed"
        ended = now()
        seconds = round((ended - (parse_time(gate.get("started")) or ended)).total_seconds(), 3)
        gate.update(state=state, ended=stamp(ended), checks=results, hitl=hitl if state == "waiting" else None)
        for key in ("pid", "pid_ns", "limit_s"):
            gate.pop(key, None)
        closed = []
        if state == "passed":
            gate["members"] = list(members)
            for cell in camp.members(group):
                if cell["review"] == "none" or standing_review(camp, cell["cell"])[0] in CLOSABLE:
                    cell["state"] = "closed"
                    closed.append(cell["cell"])
            camp.save_decl()
        camp.save_gate(group, gate)
        for name in closed:
            camp.emit("cell-close", cell=name)
        camp.emit("gate", group=group, state=state, seconds=seconds, note=note,
                  checks=[{"check": r["check"], "outcome": r["outcome"]} for r in results])
    out = {"ok": state == "passed", "group": group, "state": state, "checks": results, "closed": closed,
           "hitl": hitl, "note": note}
    if state != "passed":
        raise Refused(f"gate-{state}", **{k: v for k, v in out.items() if k != "ok"})
    return out


def cmd_gate_reopen(camp: Campaign, args) -> dict:
    with camp.lock():
        camp.group(args.group)
        if camp.gate(args.group)["state"] != "passed":
            raise Refused("gate-not-passed", state=camp.gate(args.group)["state"])
        reopen_gate(camp, args.group, args.reason)
        reset_final(camp)
        return {"ok": True, "group": args.group, "state": "pending"}


def final_settled(camp: Campaign) -> list[str]:
    return [f"{g['group']} is {camp.group_state(g['group'])}" for g in camp.decl["groups"]
            if camp.group_state(g["group"]) not in (GROUP_PASSED, GROUP_STOPPED, GROUP_CANCELLED)]


def final_current(camp: Campaign, gate: dict) -> bool:
    """True when every result of a passed final run still stands for the present input."""
    names = list(dict.fromkeys(camp.decl["final"]["checks"]))
    entries = {item.get("check"): item for item in gate.get("checks") or []}
    for name in names:
        item = entries.get(name)
        if not item or not item.get("receipt"):
            return False
        path = camp.dir / item["receipt"]
        if not path.is_file():
            return False
        receipt = read_json(path)
        fp = camp.fingerprint(camp.check(name), camp.root)
        if not (receipt.get("reusable") and fp["reusable"] and receipt.get("key_sha256") == fp["sha"]
                and receipt.get("result") == "PASS" and camp.usable(receipt)):
            return False
    return True


def cmd_final_run(camp: Campaign, args) -> dict:
    with camp.lock():
        names = camp.decl["final"]["checks"]
        gate = camp.gate(FINAL)
        if gate["state"] == "waiting":
            raise Refused("final-waiting", hint="hitl answer first")
        if running_elsewhere(gate):
            raise Refused("final-running", pid=gate.get("pid"))
        unsettled = final_settled(camp)
        if unsettled:
            raise Refused("groups-not-settled", problems=unsettled)
        if not names:
            raise Refused("no-checks")
        if gate["state"] == "passed" and args.force is None and final_current(camp, gate):
            return {"ok": True, "state": "passed", "note": "already-passed", "checks": gate.get("checks")}
        check_force(camp, names, args.force, args.reason)
        gate.update(started=stamp(), ended=None, runs=gate.get("runs", 0) + 1, **run_record(camp, names))
        camp.save_gate(FINAL, gate)
    results, hitl = run_checks(camp, names, "final", args.force, args.reason, {"final": True})
    with camp.lock():
        gate = camp.gate(FINAL)
        state = gate_state(results)
        note = None
        if final_settled(camp):
            state, note = "pending", "groups-changed"
        ended = now()
        seconds = round((ended - (parse_time(gate.get("started")) or ended)).total_seconds(), 3)
        gate.update(state=state, ended=stamp(ended), checks=results, hitl=hitl if state == "waiting" else None)
        for key in ("pid", "pid_ns", "limit_s"):
            gate.pop(key, None)
        gate.pop("members", None)
        camp.save_gate(FINAL, gate)
        camp.emit("final", state=state, seconds=seconds, note=note,
                  checks=[{"check": r["check"], "outcome": r["outcome"]} for r in results])
    out = {"ok": state == "passed", "state": state, "checks": results, "hitl": hitl, "note": note}
    if state != "passed":
        raise Refused(f"final-{state}", **{k: v for k, v in out.items() if k != "ok"})
    return out


def cmd_check_invalidate(camp: Campaign, args) -> dict:
    with camp.lock():
        camp.check(args.check)
        event = camp.emit("invalidate", check=args.check, reason=args.reason)
        write_json(camp.dir / "receipts" / args.check / "invalidated.json",
                   {"utc": event["utc"], "reason": args.reason})
        return {"ok": True, "check": args.check, "utc": event["utc"]}


# --- commands: exploration ------------------------------------------------------

def explorations(camp: Campaign) -> dict[str, dict]:
    found = {e["id"]: {**e, "open": True} for e in camp.events() if e.get("event") == "explore-open" and e.get("id")}
    for event in camp.events():
        if event.get("event") == "direction" and event.get("id") in found:
            found[event["id"]]["open"] = False
    return found


def cmd_explore_open(camp: Campaign, args) -> dict:
    with camp.lock():
        cell = camp.cell(args.cell)
        if cell["state"] != "open":
            raise Refused("cell-not-open", state=cell["state"])
        known = explorations(camp)
        if len(known) >= camp.budget("explore_rounds"):
            raise Refused("explore-rounds-spent", rounds=len(known))
        ident = f"x{len(known) + 1}"
        camp.emit("explore-open", id=ident, cell=args.cell, reason=args.reason)
        return {"ok": True, "id": ident, "cell": args.cell}


def cmd_check_run(camp: Campaign, args) -> dict:
    target = Path(args.target).resolve()
    with camp.lock():
        check = camp.check(args.check)
        found = explorations(camp).get(args.explore)
        if not found or not found["open"]:
            raise Refused("no-open-exploration", explore=args.explore)
        cell = camp.cell(found["cell"])
        if args.check not in camp.group(cell["group"])["checks"]:
            raise Refused("check-not-in-group", group=cell["group"])
        if not target.is_dir():
            raise Usage(f"{target}: not a directory")
        base = camp.root.resolve()
        seen = {r.get("target") for r in camp.all_receipts() if r.get("explore") == args.explore}
        seen.discard(str(base))
        if target != base and str(target) not in seen and len(seen) >= camp.budget("explore_candidates"):
            raise Refused("explore-candidates-spent", candidates=sorted(seen))
        plan = decide(camp, check, target, "explore", False)
        if plan["action"] == "run":
            plan["covers"] = covered_inputs(camp, check, target)
        else:
            result = skip_check(camp, check, "explore", plan)
    if plan["action"] == "run":
        result = run_check(camp, check, target, "explore", plan, explore=args.explore)
    ok = result["outcome"] in ("reused", "covered") or result["result"] == "PASS"
    out = {"ok": ok, "explore": args.explore, "target": str(target), **result}
    if not ok:
        raise Refused(f"check-{result['outcome']}", **{k: v for k, v in out.items() if k != "ok"})
    return out


def cmd_explore_close(camp: Campaign, args) -> dict:
    with camp.lock():
        found = explorations(camp).get(args.id)
        if not found or not found["open"]:
            raise Refused("no-open-exploration", explore=args.id)
        camp.emit("direction", id=args.id, cell=found["cell"], selected=args.selected, ref=args.ref, note=args.note)
        return {"ok": True, "id": args.id, "selected": args.selected, "ref": args.ref}


# --- commands: cells ------------------------------------------------------------

def review_round(camp: Campaign, cell: dict) -> int:
    rounds = [e.get("round", 0) for e in camp.events() if e.get("event") == "review" and e.get("cell") == cell["cell"]]
    return max([int(cell.get("review_base") or 0)] + [r for r in rounds if isinstance(r, int)])


def settled_at(camp: Campaign, name: str) -> datetime | None:
    """When the cell last finished changing: the latest end of its phases, None while one is not done."""
    moments = []
    for phase in camp.phases:
        data = camp.phase(name, phase)
        moment = parse_time(data.get("ended"))
        if data["state"] != "done" or moment is None:
            return None
        moments.append(moment)
    return max(moments) if moments else None


def standing_review(camp: Campaign, name: str) -> tuple[str, dict | None]:
    """The review that still speaks for the cell as it is now, with its standing.

    Standing is 'none', 'not-run', 'clean', 'blocking' or 'accepted' (a person accepted the blocking
    findings with `cell close --accept-ref`). A review stands when it was recorded after the cell last
    finished changing. A gate re-run caused by another cell does not unseat it, so a cell closed without
    blocking findings, or with findings a person accepted, is not reviewed again."""
    settled = settled_at(camp, name)
    events = [e for e in camp.events() if e.get("cell") == name and e.get("event") in ("review", "review-accept")]
    reviews = [i for i, e in enumerate(events) if e["event"] == "review"]
    latest = events[reviews[-1]] if reviews else None
    when = parse_time(latest.get("utc")) if latest else None
    if latest is None or settled is None or when is None or when <= settled:
        return "none", None
    if latest.get("ran") is not True:
        return "not-run", latest
    if latest.get("clean") is True:
        return "clean", latest
    accepted = any(e["event"] == "review-accept" for e in events[reviews[-1] + 1:])
    return ("accepted" if accepted else "blocking"), latest


CLOSABLE = ("clean", "accepted")


def ensure_group(camp: Campaign, group: str, checks: list[str] | None, allow_empty: bool = False) -> list[str] | None:
    if camp.has_group(group):
        return None
    if not NAME.match(group):
        raise Usage(f"group name {group!r} is not a plain file name")
    if not checks and not allow_empty:
        raise Usage(f"group {group!r} is not declared; give its checks")
    for name in checks or []:
        camp.check(name)
    camp.decl["groups"].append({"group": group, "checks": list(checks or [])})
    return list(checks or [])


def clear_stalls(camp: Campaign, cell: str | None = None, group: str | None = None, final: bool = False) -> None:
    monitor = camp.monitor()
    keep = {}
    for key, count in monitor["stalls"].items():
        kind, key_cell, _phase, key_group = (key.split("|") + ["", "", "", ""])[:4]
        if (cell and key_cell == cell) or (group and key_group == group) or (final and kind == "final"):
            continue
        keep[key] = count
    if keep != monitor["stalls"]:
        monitor["stalls"] = keep
        camp.save_monitor(monitor)


def require_cell_decision(camp: Campaign, change: str, question: str, ref: str | None) -> None:
    """Under `decisions.cell_changes: ask`, a cell change needs the reference of the person's answer."""
    if (camp.decl.get("decisions") or {}).get("cell_changes") != "ask":
        return
    asked = [h for h in camp.hitls() if h.get("kind") == "cell-change" and h.get("change") == change]
    given = (ref or "").strip()
    last = asked[-1] if asked else None
    answer = last["answer"] if last else None
    denied = any(h["answer"] is not None and h["answer"].get("allow") is not True for h in asked)
    if not denied and given:
        return
    if denied:          # after a no, only the ref of a later yes counts
        if answer is not None and answer.get("allow") is True and given == str(answer.get("ref")).strip():
            return
        if answer is not None and answer.get("allow") is not True and not given:
            raise Refused("cell-change-denied", change=change, hitl=last["id"])
        if answer is None or answer.get("allow") is True:
            raise Refused("cell-change-needs-user", change=change, hitl=last["id"], actionable=public_actionable(camp),
                          hint="repeat with the --ref of the person's --allow answer to this question")
    ident = camp.open_hitl("cell-change", question, change=change)
    raise Refused("cell-change-needs-user", change=change, hitl=ident, actionable=public_actionable(camp),
                  hint="ask the person, then repeat with --ref; go on with the other work meanwhile")


def cmd_cell_add(camp: Campaign, args) -> dict:
    spec = read_json(Path(args.spec))
    if not isinstance(spec, dict):
        raise Usage("the spec must be a JSON object")
    name, goal, group = spec.get("cell"), spec.get("goal"), spec.get("group")
    if not isinstance(name, str) or not NAME.match(name) or name.startswith("_"):
        raise Usage("spec.cell must be a plain folder name")
    for key, value in (("goal", goal), ("group", group), ("reason", spec.get("reason"))):
        if not isinstance(value, str) or not value.strip():
            raise Usage(f"spec.{key} must be a non-empty string")
    with camp.lock():
        if any(c["cell"] == name for c in camp.decl["cells"]):
            raise Refused("cell-exists", cell=name)
        for phase in camp.phases:
            proof = spec.get(phase)
            if not isinstance(proof, dict) or not all(isinstance(proof.get(k), str) and proof[k].strip()
                                                      for k in ("check", "expect")):
                raise Usage(f"spec.{phase} needs check and expect")
        parent = spec.get("parent")
        needs = spec.get("needs") or []
        for other in ([parent] if parent else []) + list(needs):
            camp.cell(other)
        requires = spec.get("requires") or []
        if not isinstance(requires, list) or not all(isinstance(v, str) and v for v in requires):
            raise Usage("spec.requires must be a list of names")
        missing = missing_environments(camp.decl, group, list(needs), requires)
        if missing:
            raise placement_refusal(name, group, missing)
        require_cell_decision(camp, f"add:{name}", f"cell {name}을 추가해도 되는가? 묶음 {group}, 목표: {goal}, "
                                                   f"이유: {spec['reason']}", args.ref)
        approved = (camp.decl.get("decisions") or {}).get("cell_changes") == "ask"
        autos = sum(1 for c in camp.cells() if c["origin"] == "auto")
        if not approved and autos >= camp.budget("auto_cells") + camp.allows("auto-cell-cap"):
            ident = camp.open_hitl("auto-cell-cap", "스스로 만드는 cell이 상한에 닿았다. 하나 더 허용하는가?")
            raise Refused("auto-cell-cap", autos=autos, hitl=ident)
        cell_type = spec.get("type")
        if cell_type is not None:
            if not isinstance(cell_type, str) or cell_type not in CELL_TYPES:
                raise Usage(f"spec.type must be one of {', '.join(CELL_TYPES)}")
        elif bool(camp.decl.get("type_enforced", False)):
            raise Usage("cell-type-required: spec.type is required when type_enforced is true")
        run_cfg = spec.get("run")
        if run_cfg is not None and not isinstance(run_cfg, dict):
            raise Usage("spec.run must be a JSON object")
        dest_checks = list(camp.group(group)["checks"]) if camp.has_group(group) else list(spec.get("group_checks") or [])
        contradiction = cell_type_contradiction(cell_type, run_cfg, dest_checks)
        if contradiction:
            raise Refused("cell-type-contradiction", cell=name, type=cell_type, reason=contradiction)
        allow_empty = cell_type == "verify" and isinstance(run_cfg, dict) and isinstance(run_cfg.get("plan"), dict)
        created = ensure_group(camp, group, spec.get("group_checks"), allow_empty=allow_empty)
        review, base = "none", 0
        if parent:
            review = camp.cell(parent)["review"]
            base = review_round(camp, camp.cell(parent))
        folder = camp.dir / "cells" / name
        (folder / "phases").mkdir(parents=True, exist_ok=True)
        body = [f"# {name}", "", "이 파일만 읽고 이 cell을 이어갈 수 있게 쓴다. 항목이 비면 \"없음\"이라고 적는다.", ""]
        for section in SECTIONS:
            body += [f"## {section}", "", goal if section == "목표" else "없음", ""]
        (folder / "cell.md").write_text("\n".join(body), encoding="utf-8")
        for phase in camp.phases:
            camp.save_phase(name, phase, {
                "schema_version": SCHEMA, "cell": name, "phase": phase, "state": "pending", "attempt": 1,
                "started": None, "ended": None,
                "proof": {"check": spec[phase]["check"], "expect": spec[phase]["expect"], "ok": False, "source": None},
                "by": None})
        entry = {"cell": name, "goal": goal, "group": group, "needs": list(needs), "review": review,
                 "origin": "plan" if approved else "auto", "parent": parent, "state": "open"}
        if approved:
            entry["approved_ref"] = args.ref
        if cell_type is not None:
            entry["type"] = cell_type
        if run_cfg is not None:
            entry["run"] = run_cfg
        if requires:
            entry["requires"] = list(requires)
        if base:
            entry["review_base"] = base
        camp.decl["cells"].append(entry)
        camp.save_decl()
        fields = {"cell": name, "group": group, "parent": parent, "review": review, "reason": spec["reason"]}
        if cell_type is not None:
            fields["type"] = cell_type
        if created:
            fields["group_checks"] = created
        if approved:
            fields["ref"] = args.ref
        camp.emit("cell-add", **fields)
        reopened = reopen_gate(camp, group, f"member added: {name}")
        reset_final(camp)
        out = {"ok": True, "cell": name, "group": group, "review": review, "group_created": bool(created),
               "gate_reopened": reopened}
        if cell_type is not None:
            out["type"] = cell_type
        return out


def cmd_cell_cancel(camp: Campaign, args) -> dict:
    with camp.lock():
        cell = camp.cell(args.cell)
        if cell["state"] != "open":
            raise Refused("cell-not-open", state=cell["state"])
        require_cell_decision(camp, f"cancel:{args.cell}", f"cell {args.cell}(목표: {cell.get('goal')})을 취소해도 "
                                                           f"되는가? 이유: {args.reason}", args.ref)
        cell["state"] = "cancelled"
        camp.save_decl()
        camp.emit("cell-cancel", cell=args.cell, reason=args.reason, **({"ref": args.ref} if args.ref else {}))
        return {"ok": True, "cell": args.cell, "state": "cancelled"}


def cmd_cell_move(camp: Campaign, args) -> dict:
    with camp.lock():
        cell = camp.cell(args.cell)
        if cell["state"] != "open":
            raise Refused("cell-not-open", state=cell["state"],
                          hint="gate reopen first" if cell["state"] == "closed" else None)
        source = cell["group"]
        if source == args.group:
            raise Refused("same-group")
        missing = missing_environments(camp.decl, args.group, cell.get("needs") or [], cell.get("requires") or [])
        if missing:
            raise placement_refusal(args.cell, args.group, missing)
        created = ensure_group(camp, args.group, args.checks.split(",") if args.checks else None)
        cell["group"] = args.group
        camp.save_decl()
        fields = {"cell": args.cell, "from": source, "to": args.group, "reason": args.reason}
        if created:
            fields["group_checks"] = created
        camp.emit("regroup", **fields)
        reopened = [g for g in (source, args.group) if reopen_gate(camp, g, f"member moved: {args.cell}")]
        reset_final(camp)
        return {"ok": True, "cell": args.cell, "from": source, "to": args.group, "gates_reopened": reopened}


def cmd_cell_reopen(camp: Campaign, args) -> dict:
    with camp.lock():
        cell = camp.cell(args.cell)
        last = camp.phases[-1]
        data = camp.phase(args.cell, last)
        if cell["state"] not in ("open", "closed"):
            raise Refused("cell-not-reopenable", state=cell["state"])
        if data["state"] != "done":
            raise Refused("phase-not-done", phase=last, state=data["state"])
        data.update(state="pending", attempt=data["attempt"] + 1, retries=0, started=None, ended=None, by=None)
        data["proof"].update(ok=False, source=None)
        camp.save_phase(args.cell, last, data)
        cell["state"] = "open"
        camp.save_decl()
        camp.emit("cell-reopen", cell=args.cell, reason=args.reason)
        reopened = reopen_gate(camp, cell["group"], f"cell reopened: {args.cell}", ("passed", "failed"))
        reset_final(camp)
        return {"ok": True, "cell": args.cell, "phase": last, "attempt": data["attempt"], "gate_reopened": reopened}


def cmd_cell_stop(camp: Campaign, args) -> dict:
    with camp.lock():
        cell = camp.cell(args.cell)
        if cell["state"] != "open":
            raise Refused("cell-not-open", state=cell["state"])
        cell["state"] = "stopped"
        camp.save_decl()
        camp.emit("cell-stop", cell=args.cell, reason=args.reason)
        return {"ok": True, "cell": args.cell, "state": "stopped", "group": cell["group"],
                "group_state": camp.group_state(cell["group"])}


def cmd_cell_resume(camp: Campaign, args) -> dict:
    if not args.ref or not args.ref.strip():
        raise Usage("cell resume needs --ref (where the user's approval is recorded)")
    with camp.lock():
        cell = camp.cell(args.cell)
        if cell["state"] != "stopped":
            raise Refused("cell-not-stopped", state=cell["state"])
        cell["state"] = "open"
        camp.save_decl()
        for phase in camp.phases:
            data = camp.phase(args.cell, phase)
            if data["retries"]:
                data["retries"] = 0
                camp.save_phase(args.cell, phase, data)
        camp.emit("cell-resume", cell=args.cell, ref=args.ref)
        clear_stalls(camp, cell=args.cell)
        return {"ok": True, "cell": args.cell, "state": "open"}


CLOSE_HINTS = {"none": "record a review of the cell as it is now", "not-run": "record a review that ran",
               "blocking": "fix it (cell reopen), or close --accept-ref once a person accepts the findings"}


def cmd_cell_close(camp: Campaign, args) -> dict:
    accept = getattr(args, "accept_ref", None)
    if accept is not None and not accept.strip():
        raise Usage("cell close --accept-ref needs where the person's acceptance is recorded")
    with camp.lock():
        cell = camp.cell(args.cell)
        gate = camp.gate(cell["group"])
        if cell["review"] == "none":
            raise Refused("cell-not-marked", hint="an unmarked cell closes when its gate passes")
        allowed = ("open", "stopped") if accept else ("open",)
        if cell["state"] not in allowed or (gate["state"] != "passed" and not accept):
            raise Refused("conditions-unmet", cell_state=cell["state"], gate_state=gate["state"])
        standing, review = standing_review(camp, args.cell)
        fields: dict = {}
        if accept:
            if standing != "blocking":
                raise Refused("nothing-to-accept", standing=standing,
                              hint="close without --accept-ref" if standing in CLOSABLE else CLOSE_HINTS[standing])
            fields = {"accepted_ref": accept, "round": review.get("round"), "residual": review.get("blocking")}
            camp.emit("review-accept", cell=args.cell, **fields)
            if gate["state"] != "passed":                      # e.g. stopped at the cap while the gate was pending
                cell["state"] = "open"
                camp.save_decl()
                clear_stalls(camp, cell=args.cell)
                return {"ok": True, "cell": args.cell, "state": "open", **fields,
                        "note": "accepted; the cell closes when its gate passes"}
        elif standing not in CLOSABLE:
            raise Refused("no-standing-clean-review", standing=standing,
                          round=review.get("round") if review else None, hint=CLOSE_HINTS[standing])
        cell["state"] = "closed"
        if args.cell not in gate["members"]:
            gate["members"].append(args.cell)
            camp.save_gate(cell["group"], gate)
        camp.save_decl()
        camp.emit("cell-close", cell=args.cell, **fields)
        return {"ok": True, "cell": args.cell, "state": "closed", **fields}


def cmd_review_record(camp: Campaign, args) -> dict:
    review = read_json(Path(args.review))
    if not isinstance(review, dict):
        raise Usage("the review must be a JSON object")
    for key, kind in (("round", int), ("ran", bool), ("blocking", list), ("non_blocking", list), ("clean", bool)):
        if not isinstance(review.get(key), kind) or (kind is int and isinstance(review.get(key), bool)):
            raise Usage(f"review.{key} must be {kind.__name__}")
    with camp.lock():
        cell = camp.cell(args.cell)
        if cell["state"] != "open":
            raise Refused("cell-not-open", state=cell["state"])
        if settled_at(camp, args.cell) is None:
            raise Refused("cell-not-settled", hint="a review looks at a finished change: close its phases first")
        standing, current = standing_review(camp, args.cell)
        if standing in CLOSABLE:
            raise Refused("review-not-needed", round=current.get("round"), standing=standing, hint="cell close")
        if standing == "blocking":
            raise Refused("fix-first", round=current.get("round"), hint=CLOSE_HINTS["blocking"])
        expected = review_round(camp, cell) + 1
        if review["round"] != expected:
            raise Refused("round-out-of-order", expected=expected)
        cap = (camp.decl.get("review") or {}).get("round_cap", 3)
        if not isinstance(cap, int) or isinstance(cap, bool) or cap < 1:
            raise Usage("campaign.json: review.round_cap must be a positive integer")
        camp.emit("review", cell=args.cell, round=review["round"], ran=review["ran"],
                  blocking=review["blocking"], non_blocking=review["non_blocking"], clean=review["clean"])
        stopped = False
        if review["round"] >= cap and review["blocking"] and not review["clean"]:
            cell["state"] = "stopped"
            camp.save_decl()
            camp.emit("cell-stop", cell=args.cell, reason="review-cap")
            stopped = True
        return {"ok": True, "cell": args.cell, "round": review["round"], "stopped": stopped}


# --- commands: handing over to a person -----------------------------------------

def active_approvals(camp: Campaign) -> list[dict]:
    revoked = {e.get("id") for e in camp.events() if e.get("event") == "approval-revoke"}
    return [e for e in camp.events() if e.get("event") == "approval" and e.get("id") not in revoked]


def public_actionable(camp: Campaign) -> list[dict]:
    return [{k: v for k, v in item.items() if k != "key"} for item in actionable(camp)]


def cmd_approval_add(camp: Campaign, args) -> dict:
    kinds = [k.strip() for k in args.kinds.split(",") if k.strip()]
    unknown = sorted(set(kinds) - set(APPROVAL_KINDS))
    if not kinds or unknown:
        raise Refused("kind-not-approvable", kinds=unknown, allowed=list(APPROVAL_KINDS))
    if not args.ref.strip():
        raise Usage("approval add needs --ref (where the user's approval is recorded)")
    with camp.lock():
        for name in args.cell:
            camp.cell(name)
        ident = f"a{sum(1 for e in camp.events() if e.get('event') == 'approval') + 1}"
        camp.emit("approval", id=ident, kinds=kinds, cells=args.cell, ref=args.ref)
        return {"ok": True, "id": ident, "kinds": kinds, "cells": args.cell}


def cmd_approval_revoke(camp: Campaign, args) -> dict:
    with camp.lock():
        if not any(a["id"] == args.id for a in active_approvals(camp)):
            raise Refused("no-active-approval", id=args.id)
        camp.emit("approval-revoke", id=args.id, reason=args.reason)
        return {"ok": True, "id": args.id, "revoked": True}


def cmd_hitl_open(camp: Campaign, args) -> dict:
    with camp.lock():
        if args.cell and args.kind in APPROVAL_KINDS:
            camp.cell(args.cell)
            for approval in active_approvals(camp):
                if args.kind in approval["kinds"] and args.cell in approval["cells"]:
                    return {"ok": True, "already_approved": True, "approval": approval["id"],
                            "ref": approval["ref"], "cell": args.cell, "actionable": public_actionable(camp)}
        if args.cell:
            cell = camp.cell(args.cell)
            if cell["state"] != "open":
                raise Refused("cell-not-open", state=cell["state"])
            ident = camp.open_hitl(args.kind, args.question, cell=args.cell)
            cell["state"] = "waiting"
            camp.save_decl()
            return {"ok": True, "id": ident, "cell": args.cell, "state": "waiting",
                    "actionable": public_actionable(camp)}
        group = FINAL if args.final else args.group
        if not args.final:
            camp.group(group)
        gate = camp.gate(group)
        if running_elsewhere(gate):
            raise Refused("gate-running", pid=gate.get("pid"))
        allowed = ("pending", "failed", "passed") if args.final else ("pending", "failed")
        if gate["state"] not in allowed:
            raise Refused(f"gate-{gate['state']}",
                          hint="use --cell for a passed gate" if gate["state"] == "passed" else None)
        target = {"final": True} if args.final else {"group": group}
        ident = camp.open_hitl(args.kind, args.question, **target)
        gate.update(state="waiting", hitl=ident)
        camp.save_gate(group, gate)
        return {"ok": True, "id": ident, **target, "state": "waiting", "actionable": public_actionable(camp)}


def cmd_hitl_answer(camp: Campaign, args) -> dict:
    if not args.ref or not args.ref.strip():
        raise Usage("hitl answer needs --ref (where the user's answer is recorded)")
    with camp.lock():
        item = next((h for h in camp.hitls() if h.get("id") == args.id), None)
        if item is None:
            raise Usage(f"unknown hitl id {args.id!r}")
        if item["answer"] is not None:
            raise Refused("already-answered")
        camp.emit("hitl-answer", id=args.id, ref=args.ref, allow=bool(args.allow))
        released = {}
        if item.get("group"):
            gate = camp.gate(item["group"])
            if gate["state"] == "waiting":
                gate.update(state="pending", hitl=None)
                camp.save_gate(item["group"], gate)
                released["group"] = item["group"]
            clear_stalls(camp, group=item["group"])
        elif item.get("final"):
            gate = camp.gate(FINAL)
            if gate["state"] == "waiting":
                gate.update(state="pending", hitl=None)
                camp.save_gate(FINAL, gate)
                released["final"] = True
            clear_stalls(camp, final=True)
        elif item.get("cell"):
            cell = camp.cell(item["cell"])
            if cell["state"] == "waiting":
                cell["state"] = "open"
                camp.save_decl()
                released["cell"] = item["cell"]
            clear_stalls(camp, cell=item["cell"])
        return {"ok": True, "id": args.id, "allow": bool(args.allow), "released": released}


def cmd_event(camp: Campaign, args) -> dict:
    try:
        data = json.loads(args.json)
    except json.JSONDecodeError as exc:
        raise Usage(f"the event is not JSON ({exc})") from None
    if not isinstance(data, dict) or not isinstance(data.get("event"), str) or not data["event"].strip():
        raise Usage("the event needs an event name")
    if data["event"] in RESERVED_EVENTS:
        raise Usage(f"the executor writes {data['event']!r} itself")
    data.pop("utc", None)
    name = data.pop("event")
    with camp.lock():
        return {"ok": True, "event": camp.emit(name, **data)}


# cell types, verify plan/close, coverage, overlay, index, history, import

def cell_type_contradiction(cell_type: str | None, run_cfg: object, group_checks: list[str]) -> str | None:
    """Return a contradiction message from the closed list, or None if consistent."""
    if cell_type is None:
        return None
    has_run = isinstance(run_cfg, dict) and bool(run_cfg)
    has_plan = isinstance(run_cfg, dict) and run_cfg.get("plan") is not None
    if cell_type == "verify":
        if not has_run and not group_checks:
            return "verify cell has neither run nor group checks"
    elif cell_type == "measure":
        if run_cfg is not None:
            if not isinstance(run_cfg, dict) or run_cfg.get("kind") != "measure" or has_plan:
                return "measure cell run must have kind 'measure' and no run.plan"
    elif cell_type == "diagnose":
        if has_plan:
            return "diagnose cell cannot declare run.plan"
    return None


def is_verify_eligible(camp: Campaign, cell: dict) -> bool:
    """True when the cell is eligible for verify plan/close."""
    run_cfg = cell.get("run")
    has_plan = isinstance(run_cfg, dict) and isinstance(run_cfg.get("plan"), dict)
    if cell.get("type") == "verify":
        return True
    return not bool(camp.decl.get("type_enforced", False)) and cell.get("type") is None and has_plan


def is_verify_plan_cell(camp: Campaign, cell: dict) -> bool:
    """True when the cell is verify-eligible and declares run.plan."""
    run_cfg = cell.get("run")
    return is_verify_eligible(camp, cell) and isinstance(run_cfg, dict) and isinstance(run_cfg.get("plan"), dict)


def cmd_type_set(camp: Campaign, args) -> dict:
    if not args.reason or not args.reason.strip():
        raise Usage("type set needs a non-empty --reason")
    if args.type not in CELL_TYPES:
        raise Usage(f"cell type must be one of {', '.join(CELL_TYPES)}")
    with camp.lock():
        cell = camp.cell(args.cell)
        group_checks = list(camp.group(cell["group"])["checks"])
        problem = cell_type_contradiction(args.type, cell.get("run"), group_checks)
        if problem:
            raise Refused("cell-type-contradiction", cell=args.cell, type=args.type, reason=problem)
        previous = cell.get("type")
        cell["type"] = args.type
        camp.save_decl()
        camp.emit("cell-type-set", cell=args.cell, **{"from": previous, "to": args.type}, reason=args.reason)
        return {"ok": True, "cell": args.cell, "from": previous, "to": args.type}


def cmd_type_backfill(camp: Campaign, args) -> dict:
    with camp.lock():
        proposed: list[dict] = []
        review_candidates: list[dict] = []
        for cell in camp.cells():
            if cell.get("type"):
                continue
            name = cell["cell"]
            run_cfg = cell.get("run")
            group_checks = list(camp.group(cell["group"])["checks"])
            if isinstance(run_cfg, dict) and run_cfg.get("kind") == "measure":
                if run_cfg.get("plan") is not None:
                    review_candidates.append({"cell": name, "suggested": "measure", "reason": "measure-with-plan"})
                else:
                    proposed.append({"cell": name, "type": "measure", "reason": "run.kind == measure"})
            elif isinstance(run_cfg, dict) and (run_cfg.get("kind") == "functional" or run_cfg.get("plan") is not None):
                proposed.append({"cell": name, "type": "verify", "reason": "run.kind == functional or run.plan"})
            elif not run_cfg:
                if DIAG_NAME_RE.search(name):
                    review_candidates.append({"cell": name, "suggested": "diagnose", "reason": "diagnostic-name-pattern"})
                else:
                    proposed.append({"cell": name, "type": "build", "reason": "no-run-default-build"})
            else:
                problem = cell_type_contradiction("verify", run_cfg, group_checks)
                review_candidates.append({"cell": name, "suggested": None,
                                          "reason": problem or "ambiguous-run"})
        if args.apply:
            by_name = {c["cell"]: c for c in camp.decl["cells"]}
            for item in proposed:
                by_name[item["cell"]]["type"] = item["type"]
            camp.save_decl()
            camp.emit("type-backfill",
                      applied=[{"cell": p["cell"], "type": p["type"]} for p in proposed],
                      review_candidates=[r["cell"] for r in review_candidates])
        return {"ok": True, "mode": "apply" if args.apply else "dry-run", "proposed": proposed,
                "review_candidates": review_candidates, "applied": len(proposed) if args.apply else 0}


def normalize_rel_path(path: str) -> str:
    cleaned = path.replace("\\", "/").strip()
    while cleaned.startswith("./"):
        cleaned = cleaned[2:]
    return cleaned.lstrip("/")


def git_raw(root: Path, *args: str) -> tuple[int, str]:
    try:
        done = subprocess.run(["git", "-C", str(root), *args], capture_output=True, text=True, timeout=120)
    except (OSError, subprocess.TimeoutExpired) as exc:
        return 1, str(exc)
    return done.returncode, done.stdout


def resolve_commit(root: Path, rev: str) -> str:
    code, out = git(root, "rev-parse", "--verify", f"{rev}^{{commit}}")
    if code != 0 or not out:
        raise Usage(f"cannot resolve git commit {rev!r} in {root}")
    return out


def git_object_id(camp: Campaign, root: Path, commit: str, rel_path: str) -> str | None:
    rel = normalize_rel_path(rel_path) or "."
    key = ("obj", str(root), commit, rel)
    if key not in camp._ids:
        spec = f"{commit}:./" + ("" if rel == "." else rel)
        code, out = git(root, "rev-parse", "--verify", "--quiet", spec)
        camp._ids[key] = out if code == 0 and out else None
    value = camp._ids[key]
    return value if isinstance(value, str) else None


def load_catalog(root: Path, harness_commit: str, catalog_ref: str) -> list[dict]:
    if not isinstance(catalog_ref, str) or not catalog_ref.strip():
        raise Usage("run.plan.catalog must be a non-empty path")
    path = Path(catalog_ref)
    if path.is_absolute():
        raw = read_json(path)
    else:
        rel = normalize_rel_path(catalog_ref)
        code, content = git_raw(root, "show", f"{harness_commit}:{rel}")
        if code == 0:
            try:
                raw = json.loads(content)
            except json.JSONDecodeError as exc:
                raise Usage(f"{harness_commit}:{rel}: not JSON ({exc})") from None
        else:
            raw = read_json(root / rel)
    items = raw.get("items") if isinstance(raw, dict) else raw
    if not isinstance(items, list):
        raise Usage(f"catalog {catalog_ref!r}: expected list or object with 'items' list")
    validated: list[dict] = []
    for entry in items:
        if not isinstance(entry, dict) or not isinstance(entry.get("id"), str) or not entry["id"].strip():
            raise Usage(f"catalog {catalog_ref!r}: each item needs a non-empty string 'id'")
        validated.append(entry)
    return validated


def filter_catalog_items(items: list[dict], plan_cfg: dict) -> tuple[list[dict], set[str]]:
    """Filter catalog items by active, layer, applies/version, and axis_filters.

    Returns (selected_items, filter_collection_keys_in_common_axes).
    """
    layer = plan_cfg.get("layer")
    version = plan_cfg.get("version")
    common_axes = plan_cfg.get("common_axes") or {}
    if not isinstance(common_axes, dict):
        raise Usage("run.plan.common_axes must be a JSON object")
    axis_filters = plan_cfg.get("axis_filters") or {}
    if not isinstance(axis_filters, dict):
        raise Usage("run.plan.axis_filters must be a JSON object")

    filter_keys: set[str] = set()
    resolved_filters: dict[str, set] = {}
    for field, spec in axis_filters.items():
        if isinstance(spec, str) and spec in common_axes:
            raw_allowed = common_axes[spec]
            if isinstance(raw_allowed, list):
                filter_keys.add(spec)
                resolved_filters[field] = set(raw_allowed)
            else:
                resolved_filters[field] = {raw_allowed}
        elif isinstance(spec, list):
            resolved_filters[field] = set(spec)
        else:
            resolved_filters[field] = {spec}

    selected: list[dict] = []
    for item in items:
        if item.get("active") is False:
            continue
        if layer is not None:
            item_layer = item.get("layer")
            if isinstance(item_layer, list):
                if layer not in item_layer:
                    continue
            elif item_layer != layer:
                continue
        if version is not None and "applies" in item and item["applies"] is not None:
            applies = item["applies"]
            if applies == "any":
                pass
            elif isinstance(applies, str):
                if applies != version:
                    continue
            elif isinstance(applies, list):
                if "any" not in applies and version not in applies:
                    continue
            else:
                continue
        matched = True
        for field, allowed in resolved_filters.items():
            if field in item and item[field] is not None:
                val = item[field]
                if isinstance(val, list):
                    if not any(v in allowed for v in val):
                        matched = False
                        break
                elif val not in allowed:
                    matched = False
                    break
        if matched:
            selected.append(item)
    return selected, filter_keys


def plan_arms(plan_cfg: dict) -> list[dict]:
    arms = plan_cfg.get("arms")
    if arms is None:
        return [{"arm": "default", "axes": {}}]
    if not isinstance(arms, list) or not arms:
        raise Usage("run.plan.arms must be a non-empty list")
    normalized: list[dict] = []
    seen: set[str] = set()
    for entry in arms:
        if not isinstance(entry, dict) or not isinstance(entry.get("arm"), str) or not entry["arm"].strip():
            raise Usage("each entry in run.plan.arms needs a non-empty string 'arm'")
        arm_id = entry["arm"].strip()
        if not NAME.match(arm_id):
            raise Usage(f"arm name {arm_id!r} must be a plain file name")
        if arm_id in seen:
            raise Usage(f"duplicate arm name {arm_id!r}")
        seen.add(arm_id)
        axes = entry.get("axes") or {}
        if not isinstance(axes, dict):
            raise Usage(f"arm {arm_id!r}: axes must be a JSON object")
        normalized.append({"arm": arm_id, "axes": dict(axes)})
    return normalized


def build_item_key(camp: Campaign, harness_commit: str, catalog_item: dict, merged_axes: dict,
                   plan_cfg: dict) -> tuple[dict, str]:
    raw_test_code = catalog_item.get("test_code")
    if isinstance(raw_test_code, str) and raw_test_code.strip():
        tc_paths = [raw_test_code]
    elif isinstance(raw_test_code, list):
        tc_paths = [str(p) for p in raw_test_code if str(p).strip()]
    else:
        tc_paths = []
    test_code = {p: git_object_id(camp, camp.root, harness_commit, p) for p in tc_paths}
    harness = {str(p): git_object_id(camp, camp.root, harness_commit, str(p))
               for p in (plan_cfg.get("harness_paths") or [])}
    materials = {str(p): git_object_id(camp, camp.root, harness_commit, str(p))
                 for p in (plan_cfg.get("materials") or [])}
    key_obj = {
        "id": catalog_item["id"],
        "axes": merged_axes,
        "catalog_item": catalog_item,
        "test_code": test_code,
        "harness": harness,
        "materials": materials,
    }
    return key_obj, key_sha256(key_obj)


def match_accepted(plan_cfg: dict, item_id: str, axes: dict) -> dict | None:
    for entry in plan_cfg.get("accepted") or []:
        if not isinstance(entry, dict) or entry.get("item") != item_id:
            continue
        req_axes = entry.get("axes") or {}
        if isinstance(req_axes, dict) and all(axes.get(k) == v for k, v in req_axes.items()):
            return {"quote": str(entry.get("quote") or ""), "ref": str(entry.get("ref") or "")}
    return None


def compress_lines(lines: object) -> list[list[int]]:
    """Compress line numbers or [start, end] pairs into sorted non-overlapping [start, end] ranges."""
    expanded = sorted(expand_ranges(lines))
    if not expanded:
        return []
    ranges: list[list[int]] = []
    start = end = expanded[0]
    for line_no in expanded[1:]:
        if line_no <= end + 1:
            end = max(end, line_no)
        else:
            ranges.append([start, end])
            start = end = line_no
    ranges.append([start, end])
    return ranges


def expand_ranges(ranges: object) -> set[int]:
    """Expand a list of ints or [start, end] pairs into a set of positive line numbers."""
    result: set[int] = set()
    if not isinstance(ranges, list):
        return result
    for entry in ranges:
        if isinstance(entry, int) and not isinstance(entry, bool) and entry > 0:
            result.add(entry)
        elif (isinstance(entry, list) and len(entry) == 2
              and all(isinstance(v, int) and not isinstance(v, bool) for v in entry)):
            low, high = entry
            if low > 0 and high >= low:
                result.update(range(low, high + 1))
    return result


def parse_diff_changes(root: Path, prev_commit: str, curr_commit: str,
                       deps_root: str | None) -> tuple[list[str], dict[str, set[int]]]:
    """Return (added_or_deleted_files, modified_old_lines_by_file) between two commits."""
    norm_root = normalize_rel_path(deps_root) if isinstance(deps_root, str) and deps_root.strip() else ""
    path_args = ("--", norm_root) if norm_root and norm_root != "." else ()
    code, status_out = git_raw(root, "-c", "core.quotepath=false", "diff", "--name-status", "-M",
                               prev_commit, curr_commit, *path_args)
    if code != 0:
        raise Usage(f"git diff --name-status failed between {prev_commit} and {curr_commit}")
    added_or_deleted: list[str] = []
    for line in status_out.splitlines():
        parts = line.split("\t")
        if len(parts) < 2:
            continue
        status = parts[0]
        if status.startswith("A") or status.startswith("D"):
            added_or_deleted.append(normalize_rel_path(parts[1]))
    code, diff_out = git_raw(root, "-c", "core.quotepath=false", "-c", "diff.noprefix=false",
                             "diff", "-U0", "--no-color", "-M", prev_commit, curr_commit, *path_args)
    if code != 0:
        raise Usage(f"git diff -U0 failed between {prev_commit} and {curr_commit}")
    modified: dict[str, set[int]] = {}
    current_old: str | None = None
    in_header = False
    for line in diff_out.splitlines():
        if line.startswith("diff --git "):
            in_header = True
            current_old = None
        elif in_header and line.startswith("--- "):
            raw_path = line[4:].split("\t", 1)[0].strip()
            if raw_path == "/dev/null":
                current_old = None
            elif raw_path.startswith("a/"):
                current_old = normalize_rel_path(raw_path[2:])
            else:
                current_old = normalize_rel_path(raw_path)
        elif line.startswith("@@ "):
            in_header = False
            if current_old is None:
                continue
            match = HUNK_RE.match(line)
            if not match:
                continue
            old_start = int(match.group(1))
            old_count = 1 if match.group(2) is None else int(match.group(2))
            bucket = modified.setdefault(current_old, set())
            if old_count == 0:
                for adj in (old_start, old_start + 1):
                    if adj > 0:
                        bucket.add(adj)
            else:
                bucket.update(range(old_start, old_start + old_count))
    return sorted(set(added_or_deleted)), modified


def evaluate_code_change(
    camp: Campaign,
    prev_commit: str,
    curr_commit: str,
    catalog_item: dict,
    plan_cfg: dict,
    arm: str,
    origin_coverage: str | None,
    diff_cache: dict[tuple[str, str, str | None], tuple[list[str], dict[str, set[int]]]],
    cov_cache: dict[str, dict],
) -> tuple[bool, list[str]]:
    """3-tier code change detection: (1) line coverage ∩ diff, (2) catalog deps, (3) deps_root tree."""
    if prev_commit == curr_commit:
        return False, []
    deps_root = plan_cfg.get("deps_root")
    item_id = catalog_item["id"]

    cov_entry = None
    if origin_coverage:
        if origin_coverage not in cov_cache:
            cov_path = camp.dir / origin_coverage
            cov_cache[origin_coverage] = read_json(cov_path) if cov_path.is_file() else {}
        cov_doc = cov_cache[origin_coverage]
        cov_items = cov_doc.get("items") if isinstance(cov_doc, dict) else None
        if isinstance(cov_items, dict):
            cov_entry = cov_items.get(f"{arm}::{item_id}")
    if isinstance(cov_entry, dict) and cov_entry.get("status") == "complete":
        cache_key = (prev_commit, curr_commit, deps_root)
        if cache_key not in diff_cache:
            diff_cache[cache_key] = parse_diff_changes(camp.root, prev_commit, curr_commit, deps_root)
        added_or_deleted, modified = diff_cache[cache_key]
        if added_or_deleted:
            return True, [f"file-added-or-deleted: {p}" for p in added_or_deleted[:3]]
        cov_files_raw = cov_entry.get("files") or {}
        cov_files = {normalize_rel_path(k): expand_ranges(v) for k, v in cov_files_raw.items()}
        hits: list[str] = []
        for path in sorted(modified):
            covered = cov_files.get(path)
            if not covered:
                continue
            for line_no in sorted(modified[path] & covered):
                hits.append(f"covered-line: {path}:{line_no}")
                if len(hits) >= 3:
                    return True, hits
        if hits:
            return True, hits
        return False, []

    deps = catalog_item.get("deps")
    if isinstance(deps, list) and deps:
        changed_deps: list[str] = []
        for dep in deps:
            dep_str = str(dep)
            prev_id = git_object_id(camp, camp.root, prev_commit, dep_str)
            curr_id = git_object_id(camp, camp.root, curr_commit, dep_str)
            if prev_id is None or curr_id is None or prev_id != curr_id:
                changed_deps.append(f"dep-changed: {dep_str}")
        if changed_deps:
            return True, changed_deps[:3]
        return False, []

    if isinstance(deps_root, str) and deps_root.strip():
        prev_tree = git_object_id(camp, camp.root, prev_commit, deps_root)
        curr_tree = git_object_id(camp, camp.root, curr_commit, deps_root)
        if prev_tree is None or curr_tree is None or prev_tree != curr_tree:
            return True, [f"deps-root-changed: {deps_root}"]
        return False, []

    return True, ["no-change-basis"]


def strip_dotted_path(obj: object, dotted: str) -> None:
    parts = [p for p in dotted.split(".") if p]
    if not parts:
        return
    cur = obj
    for part in parts[:-1]:
        if isinstance(cur, dict) and part in cur:
            cur = cur[part]
        else:
            return
    if isinstance(cur, dict):
        cur.pop(parts[-1], None)


def normalize_ignore_fields(raw: object) -> dict[str, list[str]]:
    if not isinstance(raw, dict):
        return {}
    out: dict[str, list[str]] = {}
    for key, fields in raw.items():
        if isinstance(fields, list):
            out[normalize_rel_path(str(key))] = [str(f) for f in fields if str(f).strip()]
    return out


def normalize_overlay_bytes(rel_path: str, raw: bytes, ignore_fields: dict[str, list[str]]) -> bytes:
    fields = ignore_fields.get(rel_path)
    if not fields:
        return raw
    try:
        parsed = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError):
        return raw
    for dotted in fields:
        strip_dotted_path(parsed, dotted)
    return json.dumps(parsed, sort_keys=True, ensure_ascii=False, separators=(",", ":")).encode("utf-8")


def resolve_overlay_path(ref: str | Path, base: Path) -> Path:
    path = Path(ref)
    if path.is_absolute():
        return path
    candidate = base / path
    if candidate.exists():
        return candidate
    return path.resolve()


def load_overlay_raw(ref: Path) -> dict[str, bytes]:
    if ref.is_dir():
        found: dict[str, bytes] = {}
        for item in sorted(ref.rglob("*")):
            if item.is_file():
                rel = normalize_rel_path(item.relative_to(ref).as_posix())
                found[rel] = item.read_bytes()
        return found
    if ref.is_file() and tarfile.is_tarfile(str(ref)):
        found = {}
        with tarfile.open(ref, "r:*") as archive:
            for member in sorted(archive.getmembers(), key=lambda m: m.name):
                if not member.isfile():
                    continue
                rel = normalize_rel_path(member.name)
                if not rel or ".." in Path(rel).parts:
                    continue
                extracted = archive.extractfile(member)
                if extracted is not None:
                    found[rel] = extracted.read()
        return found
    raise Usage(f"overlay_ref not found or unsupported: {ref}")


def overlay_snapshot(ref: Path, ignore_fields: dict[str, list[str]]) -> tuple[dict[str, str], dict[str, bytes]]:
    raw_map = load_overlay_raw(ref)
    norm_map = {rel: normalize_overlay_bytes(rel, data, ignore_fields) for rel, data in sorted(raw_map.items())}
    oid_map = {rel: git_blob_id(data) for rel, data in norm_map.items()}
    return oid_map, norm_map


def compare_overlays(
    curr_ref: Path | None,
    curr_norm: dict[str, bytes] | None,
    curr_oids: dict[str, str] | None,
    prev_overlay: dict | None,
    ignore_fields: dict[str, list[str]],
) -> list[str]:
    """Compare current overlay against a prior overlay; direct bytes when both originals stand, else Git blob OIDs."""
    curr_oids = curr_oids or {}
    if not isinstance(prev_overlay, dict):
        return sorted(curr_oids)
    prev_files = prev_overlay.get("files") if isinstance(prev_overlay.get("files"), dict) else None
    prev_ref_str = prev_overlay.get("ref")
    if isinstance(prev_ref_str, str) and prev_ref_str and curr_ref is not None and curr_norm is not None:
        prev_path = Path(prev_ref_str)
        if prev_path.exists() and prev_path.resolve() != curr_ref.resolve():
            prev_raw = load_overlay_raw(prev_path)
            prev_norm = {rel: normalize_overlay_bytes(rel, data, ignore_fields) for rel, data in sorted(prev_raw.items())}
            if prev_files is None or {rel: git_blob_id(data) for rel, data in prev_norm.items()} == prev_files:
                return [p for p in sorted(set(curr_norm) | set(prev_norm)) if curr_norm.get(p) != prev_norm.get(p)]
    if prev_files is None:
        return sorted(curr_oids)
    return [p for p in sorted(set(curr_oids) | set(prev_files)) if curr_oids.get(p) != prev_files.get(p)]


def find_arm_overlay(out_root: Path, arm_id: str, single_arm: bool) -> Path | None:
    bases = [out_root / arm_id] + ([out_root] if single_arm else [])
    names = ("overlay", "overlay.tar", "overlay.tar.gz", "overlay.tgz")
    for base in bases:
        for name in names:
            candidate = base / name
            if candidate.exists():
                return candidate
    return None


def verify_manifest(manifest_path: Path, manifest_root: Path) -> list[dict]:
    if not manifest_path.is_file():
        raise Usage(f"manifest file missing: {manifest_path}")
    root_resolved = manifest_root.resolve()
    mismatches: list[dict] = []
    for line_no, raw_line in enumerate(manifest_path.read_text(encoding="utf-8").splitlines(), 1):
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        match = SHA256_LINE_RE.match(line)
        if not match:
            raise Usage(f"{manifest_path}:{line_no}: malformed sha256sum line")
        expected = match.group(1).lower()
        rel = match.group(2).strip()
        target = (root_resolved / rel).resolve()
        if not target.is_relative_to(root_resolved) or not target.is_file():
            mismatches.append({"path": rel, "expected": expected, "actual": None, "reason": "missing"})
            continue
        actual = file_sha256(target)
        if actual != expected:
            mismatches.append({"path": rel, "expected": expected, "actual": actual, "reason": "digest-mismatch"})
    return mismatches


def all_verify_receipts(camp: Campaign) -> list[dict]:
    """All verify-items receipts sorted chronologically."""
    min_dt = datetime.min.replace(tzinfo=timezone.utc)
    found = [r for r in camp.all_receipts() if r.get("kind") == "verify-items"]
    return sorted(found, key=lambda r: (parse_time(r.get("ended")) or min_dt, str(r.get("cell") or ""), int(r.get("n") or 0)))


def latest_prior_item(camp: Campaign, arm: str, item_id: str, item_key_sha: str,
                      receipts: list[dict]) -> tuple[dict, dict] | None:
    """Latest non-invalidated, non-extra item result for (arm, item_id, item_key_sha256)."""
    for receipt in reversed(receipts):
        cell_name = str(receipt.get("cell") or receipt.get("check") or "")
        if not camp.usable(receipt, cell_name):
            continue
        for entry in receipt.get("items") or []:
            if not isinstance(entry, dict) or entry.get("extra") is True:
                continue
            if (entry.get("arm") == arm and entry.get("item") == item_id
                    and entry.get("item_key_sha256") == item_key_sha):
                return receipt, entry
    return None


def aggregate_verify_result(items: list[dict], extra_items: list[dict], pass_equiv: set[str]) -> str:
    """FAIL (unaccepted) > ERROR (unaccepted) > PASS."""
    has_error = False
    for entry in items + extra_items:
        if entry.get("accepted"):
            continue
        res = entry.get("result")
        if res == "FAIL":
            return "FAIL"
        if res != "PASS" and res not in pass_equiv:
            has_error = True
    return "ERROR" if has_error else "PASS"


def index_entries_for_receipt(receipt: dict) -> list[dict]:
    if receipt.get("kind") != "verify-items":
        return []
    entries: list[dict] = []
    base = {
        "utc": receipt.get("ended"),
        "cell": receipt.get("cell") or receipt.get("check"),
        "n": receipt.get("n"),
        "receipt": receipt.get("_path") or f"receipts/{receipt.get('cell') or receipt.get('check')}/{receipt.get('n')}.json",
        "source_commit": receipt.get("source_commit"),
        "harness_commit": receipt.get("harness_commit"),
        "imported": bool(receipt.get("imported", False)),
    }
    for extra_flag, bucket in ((False, receipt.get("items") or []), (True, receipt.get("extra_items") or [])):
        for item in bucket:
            if not isinstance(item, dict):
                continue
            entries.append({
                **base,
                "arm": item.get("arm"),
                "item": item.get("item"),
                "axes": item.get("axes") or {},
                "item_key_sha256": item.get("item_key_sha256"),
                "disposition": item.get("disposition"),
                "result": item.get("result"),
                "accepted": item.get("accepted"),
                "extra": extra_flag or bool(item.get("extra", False)),
            })
    return entries


def rebuild_receipts_index(camp: Campaign) -> dict:
    """Deterministically rebuild <instance>/receipts-index.jsonl from all verify-items receipts."""
    receipts = all_verify_receipts(camp)
    lines: list[str] = []
    for receipt in receipts:
        for entry in index_entries_for_receipt(receipt):
            lines.append(json.dumps(entry, ensure_ascii=False, sort_keys=True) + "\n")
    path = camp.dir / "receipts-index.jsonl"
    temp = path.with_name(path.name + ".tmp")
    temp.write_text("".join(lines), encoding="utf-8")
    os.replace(temp, path)
    return {"ok": True, "index": "receipts-index.jsonl", "entries": len(lines), "receipts": len(receipts)}


def append_receipts_index(camp: Campaign, receipt: dict) -> None:
    path = camp.dir / "receipts-index.jsonl"
    if not path.is_file():
        rebuild_receipts_index(camp)
        return
    entries = index_entries_for_receipt(receipt)
    if not entries:
        return
    with path.open("a", encoding="utf-8") as handle:
        for entry in entries:
            handle.write(json.dumps(entry, ensure_ascii=False, sort_keys=True) + "\n")


def next_numbered(folder: Path, *, dirs: bool = False) -> int:
    if not folder.is_dir():
        return 1
    nums = []
    for p in folder.iterdir():
        if dirs and p.is_dir() and p.name.isdigit():
            nums.append(int(p.name))
        elif not dirs and p.is_file() and p.suffix == ".json" and p.stem.isdigit():
            nums.append(int(p.stem))
    return max(nums, default=0) + 1


def create_verify_plan(
    camp: Campaign,
    cell_name: str,
    *,
    full: bool = False,
    reason: str | None = None,
    overlay_ref: str | None = None,
    source_commit: str | None = None,
    harness_commit: str | None = None,
) -> dict:
    if full and (not reason or not reason.strip()):
        raise Usage("verify plan --full needs --reason")
    with camp.lock():
        cell = camp.cell(cell_name)
        if not is_verify_eligible(camp, cell):
            raise Refused("cell-not-verify", cell=cell_name, type=cell.get("type"))
        run_cfg = cell.get("run")
        plan_cfg = run_cfg.get("plan") if isinstance(run_cfg, dict) else None
        if not isinstance(plan_cfg, dict):
            raise Usage(f"cell {cell_name!r} has no run.plan declaration")

        src_commit = resolve_commit(camp.root, source_commit or str(plan_cfg.get("source_commit") or "HEAD"))
        hrn_commit = resolve_commit(camp.root, harness_commit or str(plan_cfg.get("harness_commit") or src_commit))
        catalog_items = load_catalog(camp.root, hrn_commit, str(plan_cfg.get("catalog") or ""))
        selected_items, filter_keys = filter_catalog_items(catalog_items, plan_cfg)
        arms = plan_arms(plan_cfg)
        common_axes = {k: v for k, v in (plan_cfg.get("common_axes") or {}).items() if k not in filter_keys}
        ignore_fields = normalize_ignore_fields(plan_cfg.get("overlay_ignore_fields"))
        pass_equiv = {str(v) for v in (plan_cfg.get("pass_equivalents") or [])}
        plan_flaky = {str(v) for v in (plan_cfg.get("flaky") or [])}

        eff_overlay_ref = overlay_ref if overlay_ref is not None else plan_cfg.get("overlay_ref")
        curr_overlay_path: Path | None = None
        curr_overlay_oids: dict[str, str] | None = None
        curr_overlay_norm: dict[str, bytes] | None = None
        plan_overlay_record: dict | None = None
        if eff_overlay_ref is not None:
            curr_overlay_path = resolve_overlay_path(eff_overlay_ref, camp.root)
            curr_overlay_oids, curr_overlay_norm = overlay_snapshot(curr_overlay_path, ignore_fields)
            plan_overlay_record = {"ref": str(curr_overlay_path), "files": curr_overlay_oids}

        prior_receipts = all_verify_receipts(camp)
        diff_cache: dict[tuple[str, str, str | None], tuple[list[str], dict[str, set[int]]]] = {}
        cov_cache: dict[str, dict] = {}
        rows: list[dict] = []
        counts = {"run": 0, "flaky-run": 0, "reused": 0, "inherited-fail": 0}

        for arm_entry in arms:
            arm_id = arm_entry["arm"]
            merged_axes = {**common_axes, **arm_entry["axes"]}
            for catalog_item in selected_items:
                item_id = catalog_item["id"]
                _key_obj, item_key_sha = build_item_key(camp, hrn_commit, catalog_item, merged_axes, plan_cfg)
                accepted = match_accepted(plan_cfg, item_id, merged_axes)
                is_flaky = (catalog_item.get("flaky") is True or item_id in plan_flaky
                            or f"{arm_id}:{item_id}" in plan_flaky)

                prior = latest_prior_item(camp, arm_id, item_id, item_key_sha, prior_receipts)
                prior_receipt_path = None
                prior_result = None
                origin_receipt = None
                origin_source_commit = None
                origin_coverage = None
                origin_overlay = None
                if prior is not None:
                    p_rec, p_item = prior
                    prior_receipt_path = p_rec["_path"]
                    prior_result = p_item.get("result")
                    origin_receipt = p_item.get("origin_receipt") or p_rec["_path"]
                    origin_source_commit = p_item.get("origin_source_commit") or p_rec.get("source_commit")
                    origin_coverage = (p_item["origin_coverage"] if "origin_coverage" in p_item
                                       else p_rec.get("coverage_sidecar"))
                    origin_overlay = (p_item["origin_overlay"] if "origin_overlay" in p_item
                                      else p_rec.get("overlay"))

                if full:
                    disposition = "run"
                    why = [f"forced-full: {reason}"]
                elif is_flaky:
                    disposition = "flaky-run"
                    why = ["flaky-marked"]
                elif prior is None:
                    disposition = "run"
                    why = ["no-prior-result"]
                elif prior_result == "ERROR" or (prior_result != "PASS" and prior_result != "FAIL"
                                                 and prior_result not in pass_equiv):
                    disposition = "run"
                    err_tag = prior[1].get("error")
                    why = [f"prior-error: {err_tag}" if err_tag else "prior-error"]
                else:
                    overlay_diff = (compare_overlays(curr_overlay_path, curr_overlay_norm, curr_overlay_oids,
                                                     origin_overlay, ignore_fields)
                                    if curr_overlay_path is not None else [])
                    if overlay_diff:
                        disposition = "run"
                        why = [f"overlay-changed: {p}" for p in overlay_diff[:3]]
                    else:
                        changed, change_why = evaluate_code_change(
                            camp, str(origin_source_commit or ""), src_commit, catalog_item,
                            plan_cfg, arm_id, origin_coverage, diff_cache, cov_cache)
                        if changed:
                            disposition = "run"
                            why = change_why[:3]
                        elif prior_result == "PASS" or prior_result in pass_equiv:
                            disposition = "reused"
                            why = [f"reused-from: {origin_receipt}"]
                        else:
                            disposition = "inherited-fail"
                            why = [f"inherited-fail-from: {origin_receipt}"]

                counts[disposition] += 1
                row = {
                    "arm": arm_id,
                    "item": item_id,
                    "axes": merged_axes,
                    "item_key_sha256": item_key_sha,
                    "disposition": disposition,
                    "why": why[:3],
                    "accepted": accepted,
                    "prior_receipt": prior_receipt_path,
                    "prior_result": prior_result,
                    "origin_receipt": origin_receipt,
                    "origin_source_commit": origin_source_commit,
                    "origin_coverage": origin_coverage,
                    "origin_overlay": origin_overlay,
                }
                rows.append(row)

        to_run = counts["run"] + counts["flaky-run"]
        reused_all = to_run == 0
        counts_summary = {**counts, "total": len(rows), "to_run": to_run}
        plan_n = next_numbered(camp.dir / "plans" / cell_name, dirs=True)
        plan_dir = camp.dir / "plans" / cell_name / str(plan_n)
        plan_rel = f"plans/{cell_name}/{plan_n}/plan.json"
        plan_doc = {
            "schema_version": SCHEMA,
            "cell": cell_name,
            "n": plan_n,
            "created": stamp(),
            "source_commit": src_commit,
            "harness_commit": hrn_commit,
            "full": bool(full),
            "reason": reason if full else None,
            "deps_root": plan_cfg.get("deps_root"),
            "overlay": plan_overlay_record,
            "overlay_ignore_fields": ignore_fields,
            "pass_equivalents": sorted(pass_equiv),
            "arms": arms,
            "items": rows,
            "counts": counts_summary,
            "reused_all": reused_all,
        }
        write_json(plan_dir / "plan.json", plan_doc)
        arm_files: dict[str, str] = {}
        for arm_entry in arms:
            arm_id = arm_entry["arm"]
            arm_run = [
                {"id": r["item"], "axes": r["axes"], "disposition": r["disposition"],
                 "item_key_sha256": r["item_key_sha256"]}
                for r in rows if r["arm"] == arm_id and r["disposition"] in ("run", "flaky-run")
            ]
            arm_rel = f"plans/{cell_name}/{plan_n}/{arm_id}.items.json"
            write_json(plan_dir / f"{arm_id}.items.json", {
                "schema_version": SCHEMA, "cell": cell_name, "plan": plan_n, "arm": arm_id,
                "source_commit": src_commit, "harness_commit": hrn_commit, "items": arm_run,
            })
            arm_files[arm_id] = arm_rel
        camp.emit("verify-plan", cell=cell_name, n=plan_n, source_commit=src_commit,
                  harness_commit=hrn_commit, to_run=to_run, reused_all=reused_all, plan=plan_rel)
        return {
            "ok": True, "cell": cell_name, "n": plan_n, "plan": plan_rel, "arm_files": arm_files,
            "source_commit": src_commit, "harness_commit": hrn_commit, "counts": counts_summary,
            "reused_all": reused_all, "items": rows,
        }


def cmd_verify_plan(camp: Campaign, args) -> dict:
    return create_verify_plan(
        camp, args.cell, full=args.full, reason=args.reason, overlay_ref=args.overlay_ref,
        source_commit=args.source_commit, harness_commit=args.harness_commit,
    )


def load_arm_items_file(out_root: Path, arm_id: str, single_arm: bool) -> tuple[list[dict] | None, dict]:
    candidates = [out_root / arm_id / "items.json"] + ([out_root / "items.json"] if single_arm else [])
    target = next((p for p in candidates if p.is_file()), None)
    if target is None:
        return None, {}
    raw = read_json(target)
    env = raw.get("env") if isinstance(raw, dict) and isinstance(raw.get("env"), dict) else {}
    entries = raw.get("items") if isinstance(raw, dict) else raw
    if not isinstance(entries, list):
        raise Usage(f"{target}: expected list or object with 'items' list")
    parsed: list[dict] = []
    for entry in entries:
        if not isinstance(entry, dict):
            raise Usage(f"{target}: each item result must be a JSON object")
        ident = entry.get("item") or entry.get("id")
        if not isinstance(ident, str) or not ident.strip():
            raise Usage(f"{target}: each item result needs 'item' or 'id'")
        if not isinstance(entry.get("result"), str) or not entry["result"].strip():
            raise Usage(f"{target}: item {ident!r} needs a string 'result'")
        parsed.append({"item": ident, **{k: v for k, v in entry.items() if k not in ("item", "id")}})
    return parsed, env


def load_arm_coverage_file(out_root: Path, arm_id: str, single_arm: bool) -> dict[str, dict]:
    candidates = [out_root / arm_id / "coverage.json"] + ([out_root / "coverage.json"] if single_arm else [])
    target = next((p for p in candidates if p.is_file()), None)
    if target is None:
        return {}
    raw = read_json(target)
    if not isinstance(raw, dict):
        raise Usage(f"{target}: coverage.json must be a JSON object")
    source = raw.get("items") if "items" in raw else raw
    out: dict[str, dict] = {}
    if isinstance(source, dict):
        for item_id, entry in source.items():
            if isinstance(entry, dict):
                status = str(entry.get("status") or "complete")
                files_raw = entry.get("files") if isinstance(entry.get("files"), dict) else {}
                files = {normalize_rel_path(str(k)): compress_lines(v) for k, v in files_raw.items()}
                out[str(item_id)] = {"status": status, "files": files}
    elif isinstance(source, list):
        for entry in source:
            if not isinstance(entry, dict):
                continue
            ident = entry.get("item") or entry.get("id")
            if isinstance(ident, str) and ident.strip():
                status = str(entry.get("status") or "complete")
                files_raw = entry.get("files") if isinstance(entry.get("files"), dict) else {}
                files = {normalize_rel_path(str(k)): compress_lines(v) for k, v in files_raw.items()}
                out[ident] = {"status": status, "files": files}
    return out


def load_arm_summary_file(out_root: Path, arm_id: str, single_arm: bool) -> dict:
    candidates = [out_root / arm_id / "summary.json"] + ([out_root / "summary.json"] if single_arm else [])
    target = next((p for p in candidates if p.is_file()), None)
    if target is None:
        return {}
    raw = read_json(target)
    return raw if isinstance(raw, dict) else {}


def close_verify_run(
    camp: Campaign,
    cell_name: str,
    *,
    out: str | None,
    ref: str,
    plan_n: int | None = None,
    manifest: str | None = None,
    manifest_root: str | None = None,
    stats: str | None = None,
    allow_extra: bool = False,
) -> dict:
    if not ref or not ref.strip():
        raise Usage("verify close needs a non-empty --ref")
    with camp.lock():
        camp.cell(cell_name)
        plans_root = camp.dir / "plans" / cell_name
        if plan_n is None:
            nums = [int(p.name) for p in plans_root.iterdir() if p.is_dir() and p.name.isdigit()] if plans_root.is_dir() else []
            if not nums:
                raise Refused("no-verify-plan", cell=cell_name)
            plan_n = max(nums)
        plan_rel = f"plans/{cell_name}/{plan_n}/plan.json"
        plan_path = camp.dir / plan_rel
        if not plan_path.is_file():
            raise Usage(f"{plan_path}: plan file missing")
        plan_doc = read_json(plan_path)
        if not isinstance(plan_doc, dict) or not isinstance(plan_doc.get("items"), list):
            raise Usage(f"{plan_path}: malformed plan file")

        if manifest:
            m_path = Path(manifest)
            m_root = Path(manifest_root) if manifest_root else (Path(out) if out else m_path.parent)
            mismatches = verify_manifest(m_path, m_root)
            if mismatches:
                raise Refused("manifest-mismatch", mismatches=mismatches)

        stats_data = read_json(Path(stats)) if stats else None
        reused_all = bool(plan_doc.get("reused_all"))
        out_root: Path | None = None
        if out is not None:
            out_root = Path(out)
            if not out_root.is_dir():
                raise Usage(f"{out_root}: --out directory missing")
        elif not reused_all:
            raise Usage("verify close needs --out unless plan.reused_all is true")

        arms = plan_doc.get("arms") or [{"arm": "default", "axes": {}}]
        single_arm = len(arms) == 1
        ignore_fields = normalize_ignore_fields(plan_doc.get("overlay_ignore_fields"))
        pass_equiv = {str(v) for v in (plan_doc.get("pass_equivalents") or [])}
        plan_overlay = plan_doc.get("overlay")

        number = next_numbered(camp.dir / "receipts" / cell_name, dirs=False)
        receipt_rel = f"receipts/{cell_name}/{number}.json"
        cov_rel = f"receipts/{cell_name}/{number}.coverage.json"

        rows_by_arm: dict[str, list[dict]] = {a["arm"]: [] for a in arms}
        for row in plan_doc["items"]:
            rows_by_arm.setdefault(row["arm"], []).append(row)

        arm_observed: dict[str, dict[str, dict]] = {}
        arm_coverage: dict[str, dict[str, dict]] = {}
        arm_env: dict[str, dict] = {}
        arm_overlay_rec: dict[str, dict] = {}
        arm_overlay_norm: dict[str, dict[str, bytes]] = {}
        arm_overlay_path: dict[str, Path] = {}
        unexpected: list[dict] = []
        extra_items: list[dict] = []

        for arm_entry in arms:
            arm_id = arm_entry["arm"]
            arm_rows = rows_by_arm.get(arm_id) or []
            expected_run = {r["item"] for r in arm_rows if r["disposition"] in ("run", "flaky-run")}
            observed_map: dict[str, dict] = {}
            if out_root is not None:
                loaded_items, items_env = load_arm_items_file(out_root, arm_id, single_arm)
                if loaded_items is None and expected_run:
                    raise Usage(f"missing items.json for arm {arm_id!r} under {out_root}")
                summary = load_arm_summary_file(out_root, arm_id, single_arm)
                merged_env = {**(summary.get("env") if isinstance(summary.get("env"), dict) else {}), **items_env}
                if merged_env:
                    arm_env[arm_id] = merged_env
                arm_coverage[arm_id] = load_arm_coverage_file(out_root, arm_id, single_arm)
                ov_path = find_arm_overlay(out_root, arm_id, single_arm)
                if ov_path is not None:
                    oids, norm = overlay_snapshot(ov_path, ignore_fields)
                    arm_overlay_rec[arm_id] = {"ref": str(ov_path), "files": oids}
                    arm_overlay_norm[arm_id] = norm
                    arm_overlay_path[arm_id] = ov_path
                for obs in loaded_items or []:
                    item_id = obs["item"]
                    if item_id not in expected_run:
                        unexpected.append({"arm": arm_id, "item": item_id, "result": obs["result"]})
                        if allow_extra:
                            extra_items.append({
                                "arm": arm_id, "item": item_id, "axes": arm_entry.get("axes") or {},
                                "item_key_sha256": None, "disposition": "extra", "result": obs["result"],
                                "reusable": False, "extra": True, "accepted": None,
                                "detail": obs.get("detail"), "error": obs.get("error"),
                            })
                    else:
                        observed_map[item_id] = obs
            arm_observed[arm_id] = observed_map

        if unexpected and not allow_extra:
            raise Refused("unexpected-items", cell=cell_name, items=unexpected)

        receipt_items: list[dict] = []
        cov_sidecar_items: dict[str, dict] = {}
        result_counts = {"PASS": 0, "FAIL": 0, "ERROR": 0, "other_pass_equiv": 0}

        for row in plan_doc["items"]:
            arm_id = row["arm"]
            item_id = row["item"]
            disp = row["disposition"]
            if disp in ("run", "flaky-run"):
                obs = arm_observed.get(arm_id, {}).get(item_id)
                eff_overlay = plan_overlay if plan_overlay is not None else arm_overlay_rec.get(arm_id)
                if obs is None:
                    item_rec = {
                        "arm": arm_id, "item": item_id, "axes": row["axes"],
                        "item_key_sha256": row["item_key_sha256"], "disposition": disp,
                        "why": row["why"], "result": "ERROR", "error": "missing-from-output",
                        "accepted": row.get("accepted"), "reusable": False, "extra": False,
                        "origin_receipt": receipt_rel, "origin_source_commit": plan_doc["source_commit"],
                        "origin_coverage": None, "origin_overlay": eff_overlay,
                    }
                else:
                    cov_info = arm_coverage.get(arm_id, {}).get(item_id)
                    item_cov_ref = None
                    cov_status = "none"
                    if cov_info is not None:
                        cov_status = cov_info["status"]
                        cov_sidecar_items[f"{arm_id}::{item_id}"] = {
                            "arm": arm_id, "item": item_id, "status": cov_status, "files": cov_info["files"],
                        }
                        item_cov_ref = cov_rel
                    item_rec = {
                        "arm": arm_id, "item": item_id, "axes": row["axes"],
                        "item_key_sha256": row["item_key_sha256"], "disposition": disp,
                        "why": row["why"], "result": obs["result"], "error": obs.get("error"),
                        "detail": obs.get("detail"), "seconds": obs.get("seconds"),
                        "accepted": row.get("accepted"), "reusable": True, "extra": False,
                        "coverage_status": cov_status,
                        "origin_receipt": receipt_rel, "origin_source_commit": plan_doc["source_commit"],
                        "origin_coverage": item_cov_ref, "origin_overlay": eff_overlay,
                    }
            else:
                res = row.get("prior_result")
                err = None
                why = list(row.get("why") or [])
                if plan_overlay is None and arm_id in arm_overlay_rec:
                    diff_files = compare_overlays(
                        arm_overlay_path[arm_id], arm_overlay_norm[arm_id],
                        arm_overlay_rec[arm_id]["files"], row.get("origin_overlay"), ignore_fields,
                    )
                    if diff_files:
                        res = "ERROR"
                        err = "overlay-mismatch"
                        why = [f"overlay-mismatch: {p}" for p in diff_files[:3]]
                item_rec = {
                    "arm": arm_id, "item": item_id, "axes": row["axes"],
                    "item_key_sha256": row["item_key_sha256"], "disposition": disp,
                    "why": why, "result": res, "error": err,
                    "accepted": row.get("accepted"), "reusable": True, "extra": False,
                    "origin_receipt": row.get("origin_receipt"),
                    "origin_source_commit": row.get("origin_source_commit"),
                    "origin_coverage": row.get("origin_coverage"),
                    "origin_overlay": row.get("origin_overlay"),
                }
            receipt_items.append(item_rec)
            r_val = item_rec["result"]
            if r_val in ("PASS", "FAIL", "ERROR"):
                result_counts[r_val] += 1
            elif r_val in pass_equiv:
                result_counts["other_pass_equiv"] += 1
            else:
                result_counts["ERROR"] += 1

        written_cov: str | None = None
        if cov_sidecar_items:
            write_json(camp.dir / cov_rel, {
                "schema_version": SCHEMA, "cell": cell_name, "n": number, "items": cov_sidecar_items,
            })
            written_cov = cov_rel

        cell_result = aggregate_verify_result(receipt_items, extra_items, pass_equiv)
        ended_at = stamp()
        receipt_overlay = plan_overlay if plan_overlay is not None else (arm_overlay_rec if arm_overlay_rec else None)
        receipt = {
            "schema_version": SCHEMA,
            "kind": "verify-items",
            "check": cell_name,
            "cell": cell_name,
            "n": number,
            "scope": "verify",
            "plan": plan_rel,
            "ref": ref,
            "source_commit": plan_doc["source_commit"],
            "harness_commit": plan_doc["harness_commit"],
            "result": cell_result,
            "reusable": True,
            "imported": False,
            "started": plan_doc.get("created") or ended_at,
            "ended": ended_at,
            "executor": camp.executor,
            "overlay": receipt_overlay,
            "env": arm_env,
            "stats": stats_data,
            "coverage_sidecar": written_cov,
            "items": receipt_items,
            "extra_items": extra_items,
        }
        write_json(camp.dir / receipt_rel, receipt)
        receipt["_path"] = receipt_rel
        append_receipts_index(camp, receipt)
        camp.emit("verify-close", cell=cell_name, n=number, result=cell_result, receipt=receipt_rel,
                  plan=plan_rel, ref=ref, counts=result_counts, extra_items=len(extra_items))
        return {
            "ok": True, "cell": cell_name, "n": number, "result": cell_result, "receipt": receipt_rel,
            "coverage_sidecar": written_cov, "counts": result_counts, "extra_items": len(extra_items),
        }


def cmd_verify_close(camp: Campaign, args) -> dict:
    return close_verify_run(
        camp, args.cell, out=args.out, ref=args.ref, plan_n=args.plan, manifest=args.manifest,
        manifest_root=args.manifest_root, stats=args.stats, allow_extra=args.allow_extra,
    )


def cmd_index_rebuild(camp: Campaign, args) -> dict:
    with camp.lock():
        return rebuild_receipts_index(camp)


def cmd_history(camp: Campaign, args) -> dict:
    if not args.item or not args.item.strip():
        raise Usage("history needs a non-empty --item")
    axis_filters: dict[str, str] = {}
    for raw in args.axis or []:
        if "=" not in raw:
            raise Usage(f"invalid --axis {raw!r}: expected key=value")
        key, value = raw.split("=", 1)
        if not key.strip():
            raise Usage(f"invalid --axis {raw!r}: empty key")
        axis_filters[key.strip()] = value
    index_path = camp.dir / "receipts-index.jsonl"
    if not index_path.is_file():
        with camp.lock():
            if not index_path.is_file():
                rebuild_receipts_index(camp)
    matched: list[dict] = []
    for entry in read_events(index_path):
        if entry.get("item") != args.item:
            continue
        if args.cell and entry.get("cell") != args.cell:
            continue
        axes = entry.get("axes") or {}
        if any(str(axes.get(k)) != v for k, v in axis_filters.items()):
            continue
        matched.append(entry)
    min_dt = datetime.min.replace(tzinfo=timezone.utc)
    matched.sort(key=lambda e: (parse_time(e.get("utc")) or min_dt, str(e.get("cell") or ""), int(e.get("n") or 0)))
    return {"ok": True, "item": args.item, "filters": {"cell": args.cell, "axes": axis_filters},
            "entries": matched, "count": len(matched)}


def cmd_receipts_import(camp: Campaign, args) -> dict:
    if not args.ref or not args.ref.strip():
        raise Usage("receipts import needs a non-empty --ref")
    out_root = Path(args.out)
    if not out_root.is_dir():
        raise Usage(f"{out_root}: --out directory missing")
    with camp.lock():
        cell = camp.cell(args.cell)
        if args.manifest:
            m_path = Path(args.manifest)
            m_root = Path(args.manifest_root) if args.manifest_root else out_root
            mismatches = verify_manifest(m_path, m_root)
            if mismatches:
                raise Refused("manifest-mismatch", mismatches=mismatches)

        run_cfg = cell.get("run")
        plan_cfg = run_cfg.get("plan") if isinstance(run_cfg, dict) and isinstance(run_cfg.get("plan"), dict) else None
        src_rev = args.source_commit or (str(plan_cfg.get("source_commit")) if plan_cfg and plan_cfg.get("source_commit") else "HEAD")
        src_commit = resolve_commit(camp.root, src_rev)
        hrn_rev = args.harness_commit or (str(plan_cfg.get("harness_commit")) if plan_cfg and plan_cfg.get("harness_commit") else src_commit)
        hrn_commit = resolve_commit(camp.root, hrn_rev)

        ignore_fields = normalize_ignore_fields(plan_cfg.get("overlay_ignore_fields")) if plan_cfg else {}
        pass_equiv = {str(v) for v in (plan_cfg.get("pass_equivalents") or [])} if plan_cfg else set()
        arms = plan_arms(plan_cfg) if plan_cfg else [{"arm": "default", "axes": {}}]
        single_arm = len(arms) == 1

        catalog_by_id: dict[str, dict] = {}
        common_axes: dict = {}
        if plan_cfg and plan_cfg.get("catalog"):
            cat_items = load_catalog(camp.root, hrn_commit, str(plan_cfg["catalog"]))
            selected, filter_keys = filter_catalog_items(cat_items, plan_cfg)
            catalog_by_id = {it["id"]: it for it in selected}
            for it in cat_items:
                catalog_by_id.setdefault(it["id"], it)
            common_axes = {k: v for k, v in (plan_cfg.get("common_axes") or {}).items() if k not in filter_keys}

        number = next_numbered(camp.dir / "receipts" / args.cell, dirs=False)
        receipt_rel = f"receipts/{args.cell}/{number}.json"
        imported_items: list[dict] = []
        arm_env: dict[str, dict] = {}
        arm_overlay_rec: dict[str, dict] = {}

        for arm_entry in arms:
            arm_id = arm_entry["arm"]
            merged_axes = {**common_axes, **arm_entry["axes"]}
            loaded, items_env = load_arm_items_file(out_root, arm_id, single_arm)
            summary = load_arm_summary_file(out_root, arm_id, single_arm)
            merged_env = {**(summary.get("env") if isinstance(summary.get("env"), dict) else {}), **items_env}
            if merged_env:
                arm_env[arm_id] = merged_env
            ov_path = find_arm_overlay(out_root, arm_id, single_arm)
            arm_ov = None
            if ov_path is not None:
                oids, _norm = overlay_snapshot(ov_path, ignore_fields)
                arm_ov = {"ref": str(ov_path), "files": oids}
                arm_overlay_rec[arm_id] = arm_ov
            for obs in loaded or []:
                item_id = obs["item"]
                cat_item = catalog_by_id.get(item_id)
                if plan_cfg is not None and cat_item is not None:
                    _key_obj, item_key_sha = build_item_key(camp, hrn_commit, cat_item, merged_axes, plan_cfg)
                    item_axes = merged_axes
                    accepted = match_accepted(plan_cfg, item_id, merged_axes)
                else:
                    item_axes = obs.get("axes") if isinstance(obs.get("axes"), dict) else merged_axes
                    item_key_sha = str(obs.get("item_key_sha256") or key_sha256({"id": item_id, "axes": item_axes}))
                    accepted = match_accepted(plan_cfg, item_id, item_axes) if plan_cfg else None
                imported_items.append({
                    "arm": arm_id, "item": item_id, "axes": item_axes, "item_key_sha256": item_key_sha,
                    "disposition": "imported", "why": ["imported-seed"], "result": obs["result"],
                    "error": obs.get("error"), "detail": obs.get("detail"), "accepted": accepted,
                    "reusable": True, "extra": False, "coverage_status": "none",
                    "origin_receipt": receipt_rel, "origin_source_commit": src_commit,
                    "origin_coverage": None, "origin_overlay": arm_ov,
                })

        if not imported_items:
            raise Usage(f"no items found to import under {out_root}")
        cell_result = aggregate_verify_result(imported_items, [], pass_equiv)
        ended_at = stamp()
        receipt = {
            "schema_version": SCHEMA,
            "kind": "verify-items",
            "check": args.cell,
            "cell": args.cell,
            "n": number,
            "scope": "import",
            "plan": None,
            "ref": args.ref,
            "source_commit": src_commit,
            "harness_commit": hrn_commit,
            "result": cell_result,
            "reusable": True,
            "imported": True,
            "started": ended_at,
            "ended": ended_at,
            "executor": camp.executor,
            "overlay": arm_overlay_rec if arm_overlay_rec else None,
            "env": arm_env,
            "stats": None,
            "coverage_sidecar": None,
            "items": imported_items,
            "extra_items": [],
        }
        write_json(camp.dir / receipt_rel, receipt)
        receipt["_path"] = receipt_rel
        append_receipts_index(camp, receipt)
        camp.emit("receipts-import", cell=args.cell, n=number, result=cell_result, receipt=receipt_rel,
                  ref=args.ref, items=len(imported_items))
        return {
            "ok": True, "cell": args.cell, "n": number, "result": cell_result,
            "receipt": receipt_rel, "imported": True, "items": len(imported_items),
        }


def run_gate_verify_cell(camp: Campaign, group: str, cell: dict) -> dict:
    """Integrate a verify cell with run.plan into gate run (local run.cmd or standing external receipt)."""
    cell_name = cell["cell"]
    check_name = f"verify:{cell_name}"
    run_cfg = cell.get("run") or {}
    plan_cfg = run_cfg.get("plan") or {}
    run_cmd = run_cfg.get("cmd")

    if isinstance(run_cmd, str) and run_cmd.strip():
        plan_res = create_verify_plan(camp, cell_name)
        plan_n = plan_res["n"]
        if plan_res["reused_all"]:
            close_res = close_verify_run(camp, cell_name, out=None, ref=f"gate:{group}:reused-all", plan_n=plan_n)
            outcome = "reused" if close_res["result"] == "PASS" else ("error" if close_res["result"] == "ERROR" else "ran")
            return {"check": check_name, "outcome": outcome, "result": close_res["result"],
                    "receipt": close_res["receipt"], "via": None, "reason": "reused-all"}
        out_dir = camp.dir / "logs" / f"verify-{cell_name}-{plan_n}-out"
        out_dir.mkdir(parents=True, exist_ok=True)
        log_rel = f"logs/verify-{cell_name}-{plan_n}.log"
        plan_dir = camp.dir / "plans" / cell_name / str(plan_n)
        timeout = run_cfg.get("timeout_s") or camp.budget("check_timeout_s")
        done = execute(
            run_cmd, camp.root, timeout, camp.dir / log_rel,
            env={
                "PM_VERIFY_CELL": cell_name,
                "PM_VERIFY_PLAN": str(camp.dir / plan_res["plan"]),
                "PM_VERIFY_PLAN_DIR": str(plan_dir),
                "PM_VERIFY_OUT": str(out_dir),
            },
        )
        if done["error"]:
            return {"check": check_name, "outcome": "error", "result": "ERROR",
                    "receipt": None, "via": None, "reason": done["error"]}
        try:
            close_res = close_verify_run(camp, cell_name, out=str(out_dir), ref=log_rel, plan_n=plan_n)
        except (Refused, Usage) as exc:
            return {"check": check_name, "outcome": "ran", "result": "FAIL",
                    "receipt": None, "via": None, "reason": str(exc)}
        outcome = "error" if close_res["result"] == "ERROR" else "ran"
        return {"check": check_name, "outcome": outcome, "result": close_res["result"],
                "receipt": close_res["receipt"], "via": None, "reason": None}

    with camp.lock():
        src_commit = resolve_commit(camp.root, str(plan_cfg.get("source_commit") or "HEAD"))
        hrn_commit = resolve_commit(camp.root, str(plan_cfg.get("harness_commit") or src_commit))
        standing = [
            r for r in all_verify_receipts(camp)
            if (r.get("cell") or r.get("check")) == cell_name
            and camp.usable(r, cell_name)
            and r.get("source_commit") == src_commit
            and r.get("harness_commit") == hrn_commit
        ]
        if not standing:
            return {"check": check_name, "outcome": "error", "result": "ERROR",
                    "receipt": None, "via": None, "reason": "no-verify-receipt"}
        latest = standing[-1]
        res = latest.get("result")
        if res == "PASS":
            return {"check": check_name, "outcome": "reused", "result": "PASS",
                    "receipt": latest["_path"], "via": None, "reason": "standing-verify-receipt"}
        if res == "FAIL":
            return {"check": check_name, "outcome": "ran", "result": "FAIL",
                    "receipt": latest["_path"], "via": None, "reason": "standing-verify-fail"}
        return {"check": check_name, "outcome": "error", "result": "ERROR",
                "receipt": latest["_path"], "via": None, "reason": "standing-verify-error"}


# --- status, actionable list, metrics -------------------------------------------

def stale_checks(camp: Campaign, gate: dict) -> list[str]:
    """Checks of a passed gate whose recorded input differs from the present one."""
    stale = []
    for item in gate.get("checks") or []:
        pointer = item.get("via") if item.get("outcome") == "covered" else item.get("receipt")
        if not pointer or not (camp.dir / pointer).is_file():
            continue
        receipt = read_json(camp.dir / pointer)
        check_id = str(item.get("check") or "")
        if check_id.startswith("verify:") and receipt.get("kind") == "verify-items":
            cell_name = check_id[len("verify:"):]
            cell = next((c for c in camp.decl["cells"] if c.get("cell") == cell_name), None)
            plan_cfg = ((cell or {}).get("run") or {}).get("plan") if isinstance((cell or {}).get("run"), dict) else None
            if isinstance(plan_cfg, dict):
                s_code, src_commit = git(camp.root, "rev-parse", "--verify",
                                         f"{plan_cfg.get('source_commit') or 'HEAD'}^{{commit}}")
                h_rev = plan_cfg.get("harness_commit") or (src_commit if s_code == 0 else "HEAD")
                h_code, hrn_commit = git(camp.root, "rev-parse", "--verify", f"{h_rev}^{{commit}}")
                if s_code == 0 and h_code == 0 and (
                        receipt.get("source_commit") != src_commit or receipt.get("harness_commit") != hrn_commit):
                    stale.append(check_id)
            continue
        with contextlib.suppress(Usage):
            check = camp.check(item["check"])
            if not receipt.get("reusable"):
                continue
            current = camp.input_ids(camp.root, list(check.get("inputs") or []))
            recorded = ((receipt.get("covers") or {}).get(item["check"]) or {}).get("inputs") \
                if item.get("outcome") == "covered" else (receipt.get("key") or {}).get("inputs")
            if recorded != current:
                stale.append(item["check"])
    return stale


def uncommitted_checks(camp: Campaign, gate: dict) -> list[str]:
    """Checks of a passed gate whose inputs were changed and not committed. Display only, like STALE."""
    found = []
    for item in gate.get("checks") or []:
        with contextlib.suppress(Usage):
            inputs = [str(i) for i in camp.check(item["check"]).get("inputs") or []]
            code, out = git(camp.root, "status", "--porcelain", "--", *inputs) if inputs else (0, "")
            if code == 0 and out:
                found.append(item["check"])
    return found


def item_key(kind: str, cell: str = "", phase: str = "", group: str = "") -> str:
    return "|".join((kind, cell, phase, group))


DO_THE_WORK = "cell.md의 일을 실제로 수행해 산출물을 만들고, 대상이 바뀌었으면 커밋한 뒤 닫는다."


def approved_work(camp: Campaign) -> str:
    return (f"사용자가 캠페인을 열 때 승인한 계획({camp.decl.get('plan_ref')})의 남은 일이며, "
            "그 범위를 넓히거나 새로 승인하지 않는다.")


def actionable(camp: Campaign) -> list[dict]:
    """What the main agent can do without a person, in the order the skill gives."""
    items: list[dict] = []
    pm = camp.pm
    held = held_groups(camp.decl, {g["group"]: camp.gate(g["group"])["state"] for g in camp.decl["groups"]})
    cells = [c for c in camp.cells() if c["state"] == "open" and c["group"] not in held["members"]]
    phases = {c["cell"]: {p: camp.phase(c["cell"], p) for p in camp.phases} for c in cells}

    def add(order: int, kind: str, text: str, command: str, **where) -> None:
        items.append({"order": order, "kind": kind, "text": text, "command": command, **where,
                      "key": item_key(kind, where.get("cell", ""), where.get("phase", ""), where.get("group", ""))})

    for cell in cells:
        missing = misplaced(camp.decl, cell)
        if missing:
            add(0, "misplaced", f"cell {cell['cell']}는 묶음 {cell['group']}까지 없는 환경({', '.join(missing)})을 "
                                f"요구한다. 다시 시도하지 말고 그 환경이 생기는 묶음으로 옮기거나 사람에게 넘긴다",
                f"{pm} cell move {cell['cell']} <묶음> --reason <이유> 또는 "
                f"{pm} hitl open --cell {cell['cell']} --kind placement --question <물음>",
                cell=cell["cell"], missing=missing)
    for cell in cells:
        for phase in camp.phases:
            if phases[cell["cell"]][phase]["state"] == "running" and not phase_problems(camp, cell, phase):
                add(1, "phase-running", f"실행 중인 단계 {cell['cell']}/{phase}를 끝낸다: {DO_THE_WORK}",
                    f"{pm} phase close {cell['cell']} {phase}", cell=cell["cell"], phase=phase,
                    started=phases[cell["cell"]][phase].get("started"),
                    retries=phases[cell["cell"]][phase].get("retries", 0))
    for group in camp.decl["groups"]:
        name = group["group"]
        if name not in held["gates"] and camp.gate(name)["state"] == "pending" and not gate_blockers(camp, name):
            add(2, "gate-run", f"묶음 {name}의 gate를 돌린다", f"{pm} gate run {name}", group=name)
    for cell in cells:
        if cell["review"] != "none" and camp.gate(cell["group"])["state"] == "passed":
            name = cell["cell"]
            standing, _ = standing_review(camp, name)
            if standing in CLOSABLE:
                add(3, "close", f"cell {name}에 서 있는 검토가 {standing}이다. 닫는다", f"{pm} cell close {name}",
                    cell=name, group=cell["group"])
            elif standing == "blocking":
                add(3, "fix", f"cell {name}의 차단 지적을 고치거나 사람에게 넘긴다(다음 회차는 고친 뒤에만)",
                    f"{pm} cell reopen {name} --reason <고칠 차단> 또는 사람이 받아들이면 "
                    f"{pm} cell close {name} --accept-ref <근거>", cell=name, group=cell["group"])
            else:
                add(3, "review", f"cell {name}의 새 맥락 검토를 받는다(차단이 없으면 그 회차로 닫힌다)",
                    f"{pm} review record {name} <review.json>", cell=name, group=cell["group"])
    for group in camp.decl["groups"]:
        name = group["group"]
        if name not in held["gates"] and camp.gate(name)["state"] == "failed" and camp.members(name):
            add(4, "gate-failed", f"실패한 gate {name}의 원인을 가르고 지목한 cell을 다시 연다",
                f"{pm} cell reopen <cell> --reason <원인>", group=name)
    for cell in cells:
        for phase in camp.phases:
            if phases[cell["cell"]][phase]["state"] == "failed" and not phase_problems(camp, cell, phase):
                add(5, "phase-failed", f"실패한 단계 {cell['cell']}/{phase}를 고쳐 다시 닫는다: {DO_THE_WORK}",
                    f"{pm} phase close {cell['cell']} {phase}", cell=cell["cell"], phase=phase)
    for cell in cells:
        for phase in camp.phases:
            if phases[cell["cell"]][phase]["state"] == "pending":
                if not phase_problems(camp, cell, phase):
                    add(6, "phase-start", f"단계 {cell['cell']}/{phase}를 시작한다",
                        f"{pm} phase start {cell['cell']} {phase}", cell=cell["cell"], phase=phase)
                break
    final = camp.gate(FINAL)
    if camp.decl["final"]["checks"] and camp.decl["groups"] and not final_settled(camp):
        if final["state"] == "failed":
            add(7, "final", "마지막 전체 검증이 실패했다. 원인을 가려 그 묶음의 cell을 다시 연다",
                f"{pm} cell reopen <cell> --reason <원인>")
        elif final["state"] == "pending" or (final["state"] == "passed" and stale_checks(camp, final)):
            add(7, "final", "마지막 전체 검증을 돌린다", f"{pm} final run")
    return sorted(items, key=lambda item: item["order"])


def briefing_due(camp: Campaign) -> dict:
    events = camp.events()
    briefing = camp.decl.get("briefing") or {}
    opened = next((e for e in events if e.get("event") == "campaign-open"), None)
    last_index = max([i for i, e in enumerate(events) if e.get("event") == "brief"], default=-1)
    since = events[last_index + 1:]
    on_phase = bool(briefing.get("on_phase")) and any(e.get("event") in ("phase-close", "gate", "final") for e in since)
    by_hours = False
    hours = briefing.get("every_hours")
    anchor = parse_time(events[last_index].get("utc")) if last_index >= 0 else \
        (parse_time(opened.get("utc")) if opened else None)
    minutes = briefing.get("every_minutes")
    if isinstance(minutes, (int, float)) and not isinstance(minutes, bool) and minutes > 0:
        by_minutes = anchor is not None and now() - anchor >= timedelta(minutes=minutes)
        return {"on_phase": on_phase, "hours": False, "minutes": by_minutes}      # minutes win over hours
    if isinstance(hours, (int, float)) and not isinstance(hours, bool) and hours > 0 and anchor is not None:
        by_hours = now() - anchor >= timedelta(hours=hours)
    return {"on_phase": on_phase, "hours": by_hours}


def build_status(camp: Campaign) -> dict:
    cells = []
    for cell in camp.cells():
        phases = {}
        for phase in camp.phases:
            data = camp.phase(cell["cell"], phase)
            phases[phase] = {"state": data["state"], "attempt": data["attempt"]}
            if cell["state"] == "open" and data["state"] in ("running", "failed"):
                problems = phase_problems(camp, cell, phase)
                if problems:
                    phases[phase]["blocked_by"] = problems
        entry = {"cell": cell["cell"], "group": cell["group"], "state": cell["state"],
                 "review": cell["review"], "origin": cell["origin"], "phases": phases}
        if cell.get("type"):
            entry["type"] = cell["type"]
        if cell.get("requires"):
            entry["requires"] = cell["requires"]
            missing = misplaced(camp.decl, cell)
            if missing:
                entry["missing_environments"] = missing
        cells.append(entry)
    groups, stale_all = [], []
    for group in camp.decl["groups"]:
        name = group["group"]
        gate = camp.gate(name)
        stale = stale_checks(camp, gate) if gate["state"] == "passed" else []
        stale_all += [{"group": name, "check": check} for check in stale]
        groups.append({"group": name, "state": camp.group_state(name), "gate": gate["state"],
                       "stale": "STALE" if stale else None, "stale_checks": stale,
                       "uncommitted_checks": uncommitted_checks(camp, gate) if gate["state"] == "passed" else [],
                       "members": [c["cell"] for c in camp.members(name)],
                       "checks": [{"check": i.get("check"), "outcome": i.get("outcome"), "result": i.get("result"),
                                   "stale": "STALE" if i.get("check") in stale else None}
                                  for i in gate.get("checks") or []]})
    final = camp.gate(FINAL)
    final_stale = stale_checks(camp, final) if final["state"] == "passed" else []
    monitor = camp.monitor()
    import pm_multi
    import pm_watch
    watch = {"watch": pm_watch.status_block(camp)} if pm_watch.watched(camp) else {}
    sessions = pm_multi.read_sessions(camp.base)
    binding = sessions["bindings"].get(camp.dir.name)
    selected = pm_multi.campaign_allowed_skills(camp.base, camp.dir.name)
    return {
        **watch,
        "ok": True, "campaign": camp.decl.get("id"), "instance": str(camp.dir), "target": str(camp.root),
        "active": camp.dir.name in pm_multi.active_instances(camp.base),
        "session_binding": binding,
        "handover": binding.get("handover") if isinstance(binding, dict) else None,
        "resources": pm_multi.campaign_resources(camp.base, camp.dir.name),
        "selected_skills": selected,
        "cells": cells, "groups": groups,
        "final": {"state": final["state"], "stale": "STALE" if final_stale else None, "stale_checks": final_stale},
        "stale": stale_all,
        "actionable": [{k: v for k, v in item.items() if k != "key"} for item in actionable(camp)],
        "waiting": [{k: v for k, v in h.items() if k not in ("answer", "event")} for h in camp.hitls()
                    if h["answer"] is None],
        "briefing_due": briefing_due(camp),
        "monitor": {"session": monitor["session"], "total_blocks": monitor["total_blocks"],
                    "released": monitor["released"]},
    }


def build_metrics(camp: Campaign) -> dict:
    counts = {name: 0 for name in ("ran", "forced", "error", "reused", "covered", "refused")}
    for event in camp.events():
        if event.get("event") == "check" and event.get("outcome") in counts:
            counts[event["outcome"]] += 1
    executed = counts["ran"] + counts["forced"] + counts["error"]
    skipped = counts["reused"] + counts["covered"]
    gates: dict[str, dict] = {}
    for event in camp.events():
        if event.get("event") in ("gate", "final"):
            name = event.get("group") or FINAL
            entry = gates.setdefault(name, {"runs": 0, "seconds": 0.0})
            entry["runs"] += 1
            entry["seconds"] = round(entry["seconds"] + float(event.get("seconds") or 0), 3)
    receipts = camp.all_receipts()
    import pm_watch
    return {
        **pm_watch.metrics_block(camp),
        "ok": True, "checks": counts, "executed": executed, "skipped": skipped,
        "receipt_files": len(receipts),
        "forced_receipts": sum(1 for r in receipts if r.get("forced")),
        "reused_ratio": round(counts["reused"] / (executed + skipped), 3) if executed + skipped else 0.0,
        "covered_ratio": round(counts["covered"] / (executed + skipped), 3) if executed + skipped else 0.0,
        "check_seconds": round(sum(float(r.get("seconds") or 0) for r in receipts), 3),
        "gates": gates,
    }


def cmd_status(camp: Campaign, args) -> dict:
    return build_status(camp)


def cmd_status_all(base: Path, executor: str) -> dict:
    import pm_multi
    names = pm_multi.active_instances(base)
    campaigns = {}
    for name in names:
        camp = Campaign(base, executor, instance=name)
        campaigns[name] = build_status(camp)
    sessions = pm_multi.read_sessions(base)
    return {
        "ok": True,
        "active": names,
        "paused": paused_instances(base),
        "campaigns": campaigns,
        "sessions": sessions["bindings"],
        "resources": pm_multi.list_resources(base),
        "unacked_coord": [d for d in pm_multi.read_coord_decisions(base) if not d.get("acks")],
    }


def cmd_metrics(camp: Campaign, args) -> dict:
    return build_metrics(camp)


def cmd_brief(camp: Campaign, args) -> dict:
    if args.done:
        with camp.lock():
            event = camp.emit("brief", path=args.done)
            monitor = camp.monitor()
            monitor["last_brief_utc"] = event["utc"]
            camp.save_monitor(monitor)
            return {"ok": True, "brief": event}
    status = build_status(camp)
    return {"ok": True, "campaign": status["campaign"], "instance": status["instance"],
            "waiting": status["waiting"], "cells": status["cells"], "groups": status["groups"],
            "final": status["final"], "actionable": status["actionable"], "metrics": build_metrics(camp),
            "write_to": str(camp.dir / "briefing.md")}


def reset_monitor(camp: Campaign) -> None:
    """Clear the stall counters and the session; keep only the running total of blocks."""
    try:
        total = camp.monitor()["total_blocks"]
    except Usage:
        total = 0
    camp.save_monitor({**json.loads(json.dumps(DEFAULT_MONITOR)), "total_blocks": total})


def cmd_monitor_reset(camp: Campaign, args) -> dict:
    with camp.lock():
        reset_monitor(camp)
        return {"ok": True, "monitor": "reset"}


# --- stop hook ------------------------------------------------------------------

def state_digest(camp: Campaign) -> str:
    view = {
        "cells": {c["cell"]: c["state"] for c in camp.cells()},
        "phases": {c["cell"]: {p: [camp.phase(c["cell"], p)["state"], camp.phase(c["cell"], p)["attempt"]]
                               for p in camp.phases} for c in camp.cells()},
        "gates": {name: camp.gate(name)["state"] for name in [g["group"] for g in camp.decl["groups"]] + [FINAL]},
        "executed": sum(1 for r in camp.all_receipts() if r.get("result") in ("PASS", "FAIL")),
        "reviews": sum(1 for e in camp.events() if e.get("event") == "review"),
    }
    return key_sha256(view)


def directive(pm: str, item: dict, count: int, retries: int) -> tuple[str, str]:
    kind = item["kind"]
    if kind == "misplaced":                       # a retry cannot provide a missing environment
        return "bypass", (f"다시 시도하지 않고 사람에게 넘긴다: {pm} hitl open --cell {item['cell']} "
                          f"--kind placement --question <물음>")
    spent = kind == "phase-running" and item.get("retries", 0) >= retries   # phase retry would be refused
    if count <= retries and not spent:
        if kind == "phase-running":
            return "retry", (f"새 수행자로 다시 시작한다: {pm} phase retry {item['cell']} {item['phase']} "
                             f"그 뒤 {DO_THE_WORK}")
        if kind == "phase-failed":
            return "retry", f"{DO_THE_WORK} 닫는 명령: {item['command']}"
        return "retry", f"그 일을 한 번 더 시도한다: {item['command']}"
    if kind in ("phase-running", "review", "close", "fix", "phase-failed", "phase-start"):
        return "bypass", (f"이 cell을 멈추고 다음 일로 넘어간다: {pm} cell stop {item['cell']} --reason hang")
    if kind in ("gate-run", "gate-failed"):
        return "bypass", (f"사람에게 넘기고 다음 일로 넘어간다: {pm} hitl open --group {item['group']} "
                          f"--kind hang --question <물음>")
    return "bypass", f"사람에게 넘긴다: {pm} hitl open --final --kind hang --question <물음>"


def pause_spans(events: list[dict], moment: str) -> list[list[str]]:
    """Each pause of the campaign as [its campaign-pause time, the next campaign-resume time, or moment]."""
    spans, start = [], None
    for event in events:
        name, utc = event.get("event"), event.get("utc")
        if name == "campaign-pause":
            start = utc if parse_time(utc) is not None else None
        elif name == "campaign-resume" and start is not None:
            if parse_time(utc) is not None:
                spans.append([start, utc])
            start = None
    if start is not None:
        spans.append([start, moment])
    return spans


def answered_waits(hitls: list[dict], cell: str) -> list[list[str]]:
    """[asked, answered] for each answered human wait of the cell whose two times can be read."""
    spans = []
    for wait in hitls:
        answer = wait.get("answer")
        if wait.get("cell") != cell or not isinstance(answer, dict):
            continue
        asked, answered = wait.get("utc"), answer.get("utc")
        if parse_time(asked) is not None and parse_time(answered) is not None:
            spans.append([asked, answered])
    return spans


def covered_seconds(spans: list[list[str]], start: str, end: str) -> float:
    """The seconds inside [start, end] that any span covers, counting overlaps once."""
    first, last = parse_time(start), parse_time(end)
    if first is None or last is None:
        return 0.0
    clipped = []
    for low_text, high_text in spans:
        low, high = parse_time(low_text), parse_time(high_text)
        if low is not None and high is not None and min(high, last) > max(low, first):
            clipped.append((max(low, first), min(high, last)))
    total, reach = timedelta(), None
    for low, high in sorted(clipped):
        if reach is None or low >= reach:
            total += high - low
            reach = high
        elif high > reach:
            total += high - reach
            reach = high
    return total.total_seconds()


def phase_overdue(started: str | None, moment: str, budget_seconds: float, spans: list[list[str]]) -> bool:
    """Past the phase budget once the time the spans cover (answered waits, pauses) is taken off."""
    begun, current = parse_time(started), parse_time(moment)
    if begun is None or current is None:
        return False
    elapsed = (current - begun).total_seconds()
    if elapsed <= budget_seconds:
        return False
    return elapsed - covered_seconds(spans, started, moment) > budget_seconds


def hook_decision(camp: Campaign, payload: dict, harness: str = "claude") -> dict | None:
    """Return {'mode': 'guide'|'block', 'text': ...} to keep the agent going, or None to let it stop."""
    if campaign_state(camp.events()) != "open":
        return None
    if harness == "agy":
        term = str(payload.get("terminationReason") or "").strip()
        if term and term != "NO_TOOL_CALL":
            return None
    import pm_multi
    import pm_watch
    if pm_watch.subagent_call(payload, harness):
        return None          # a subagent ending is not the chat stopping
    session = str(payload.get("session_id") or payload.get("conversationId") or "unknown")
    notice = pm_multi.handover_notice(camp.base, camp.dir.name, harness, session)
    if notice:
        return {"mode": "block", "text": notice}
    sessions = pm_multi.read_sessions(camp.base)
    binding = sessions["bindings"].get(camp.dir.name)
    if binding and (binding.get("harness"), binding.get("session")) == (harness, session):
        handover = binding.get("handover")
        if isinstance(handover, dict) and handover.get("status") == "yielded":
            return None
    pm_watch.hook_seen(camp, "stop", harness, session)
    monitor = camp.monitor()
    if monitor["session"] and monitor["session"] != session:
        return None                                                    # rule 2
    if not monitor["session"]:
        monitor["session"] = session
        camp.save_monitor(monitor)
    pm_watch.refresh_binding(camp, payload)
    items = actionable(camp)
    if not items or pm_watch.stop_hook_holds(camp):
        return None                                                    # rule 3
    budget = camp.budget("phase_minutes") * 60.0
    moment = stamp()
    pauses = pause_spans(camp.events(), moment)
    hitls = camp.hitls()
    overdue = next((item for item in items if item["kind"] == "phase-running" and phase_overdue(
        item.get("started"), moment, budget, pauses + answered_waits(hitls, item["cell"]))), None)
    has_bg = bool(payload.get("background_tasks")) or (harness == "agy" and payload.get("fullyIdle") is False)
    if has_bg and overdue is None:
        return None                                                    # rule 4
    digest = state_digest(camp)
    changed = monitor["digest"] != digest
    if changed:
        monitor.update(digest=digest, unchanged=0, blocks=0, released=False)
    else:
        monitor["unchanged"] += 1
    refused = monitor["refused_since"] > 0 and not changed
    monitor["refused_since"] = 0
    if monitor["released"]:
        camp.save_monitor(monitor)
        return None                                                    # rule 5
    live = pm_watch.live_watcher(camp, session)
    cap = camp.budget("stop_block_cap")
    if monitor["blocks"] >= (min(cap, pm_watch.WATCHED_BLOCK_CAP) if live else cap):
        camp.emit("monitor-release", blocks=monitor["blocks"])
        monitor["released"] = True
        camp.save_monitor(monitor)
        if pm_watch.watched(camp) and not live:          # a live watcher carries on by itself
            text = "종료 훅이 연속 차단 상한에 닿아 세션을 놓아주었다"
            state = pm_watch.load_state(camp)
            pm_watch.note_notice(state, text, pm_watch.notify(camp.dir, text))
            pm_watch.save_state(camp, state)
        return None                                                    # rule 6
    monitor["blocks"] += 1
    monitor["total_blocks"] += 1
    monitor["last_block_utc"] = stamp()
    head = f"[{TOOL}] 캠페인 {camp.decl.get('id')}"
    if monitor["unchanged"] >= camp.budget("stall_stops") or overdue is not None or refused:
        item = overdue or items[0]                                     # rule 7
        count = monitor["stalls"].get(item["key"], 0) + 1
        monitor["stalls"][item["key"]] = count
        monitor["unchanged"] = 0
        name, text = directive(camp.pm, item, count, camp.budget("stall_retries"))
        camp.emit("hang", item=item["key"], count=count, directive=name)
        camp.save_monitor(monitor)
        why = "시간 예산을 넘겼다" if overdue is not None else \
            ("같은 입력으로 실패한 검사를 다시 돌리려 했다" if refused else "상태 변화 없이 종료 시도가 이어졌다")
        return {"mode": "block", "text": f"{head}: {approved_work(camp)} 정체다({why}, 이 항목 {count}회째). 항목: {item['text']}. "
                                         f"지시: {text}"}
    camp.save_monitor(monitor)
    item = items[0]                                                    # rule 8
    text = (f"{head}: {approved_work(camp)} 스스로 할 수 있는 일이 {len(items)}건 남아 있다. 다음 일: {item['text']}. "
            f"명령: {item['command']}. 전체 목록은 {camp.pm} status로 본다.")
    due = briefing_due(camp)
    if due["hours"] or due.get("minutes"):
        text += f" {'분' if 'minutes' in due else '시간'} 단위 브리핑 때가 됐다. 브리핑 지시문으로 브리핑을 만든다."
    return {"mode": "guide", "text": text}


def _emit_hook_noop(harness: str) -> None:
    """Emit an empty JSON object for harnesses whose Stop hook expects valid JSON on stdout."""
    if harness == "agy":
        sys.stdout.write("{}\n")
        sys.stdout.flush()


def read_hook_payload() -> dict:
    raw = sys.stdin.read()
    try:
        payload = json.loads(raw) if raw.strip() else {}
    except json.JSONDecodeError:
        payload = {}
    return payload if isinstance(payload, dict) else {}


def record_hook_failure(base: Path, hook: str, exc: BaseException, instance: str | None = None) -> None:
    """The hook fails open, but leaves the failure where the watcher's records are."""
    message = f"{type(exc).__name__}: {exc}"
    sys.stderr.write(f"[{TOOL}] {hook} error, not blocking: {message}\n")
    try:
        import pm_multi
        import pm_watch
        target_name = instance
        if not target_name:
            names = pm_multi.active_instances(base)
            target_name = names[0] if names else None
        if target_name and (base / target_name).is_dir():
            pm_watch.ledger(base / target_name, {"hook": hook, "error": message})
    except (OSError, Usage) as write_exc:
        sys.stderr.write(f"[{TOOL}] {hook} failure could not be recorded: {write_exc}\n")


def _route_hook_instance(base: Path, harness: str, payload: dict) -> tuple[str | None, bool]:
    """Resolve (instance, fenced) for stop-hook and post-tool-hook across multi-line ACTIVE."""
    import pm_multi
    actives = pm_multi.active_instances(base)
    if not actives:
        return None, False
    camp_id, _binding, fence = pm_multi.resolve_session_campaign(base, harness, payload)
    if fence is not None:
        return None, True
    if camp_id is not None:
        return camp_id, False
    if len(actives) == 1:
        sessions = pm_multi.read_sessions(base)
        only = actives[0]
        existing = sessions["bindings"].get(only)
        session = str(payload.get("session_id") or payload.get("conversationId") or "").strip()
        if existing and (existing.get("harness"), existing.get("session")) != (harness, session):
            return None, False
        return only, False
    return None, False


def stop_hook(base: Path, harness: str, executor: str) -> None:
    """Never exits non-zero: exit code 2 would be read by the harness as a block."""
    routed: str | None = None
    try:
        payload = read_hook_payload()
        if os.environ.get("PM_WORKER"):         # a resume worker never takes over the main session's binding
            _emit_hook_noop(harness)
            return
        try:
            routed, fenced = _route_hook_instance(base, harness, payload)
            if fenced or routed is None:
                _emit_hook_noop(harness)
                return
            camp = Campaign(base, executor, instance=routed)           # rule 1
        except Usage:
            _emit_hook_noop(harness)
            return
        with camp.lock(wait=5):
            decision = hook_decision(camp, payload, harness)
        if decision is None:
            _emit_hook_noop(harness)
            return
        if harness == "agy":
            out = {"decision": "continue", "reason": decision["text"]}
        elif harness == "claude" and decision["mode"] == "guide":
            out = {"hookSpecificOutput": {"hookEventName": "Stop", "additionalContext": decision["text"]}}
        else:
            out = {"decision": "block", "reason": decision["text"]}
        sys.stdout.write(json.dumps(out, ensure_ascii=False) + "\n")
        sys.stdout.flush()
    except BaseException as exc:  # noqa: BLE001 - the hook must not block on its own failure
        record_hook_failure(base, "stop-hook", exc, instance=routed)
        try:
            _emit_hook_noop(harness)
        except OSError as write_exc:
            sys.stderr.write(f"[{TOOL}] stop-hook noop write error: {write_exc}\n")


def post_tool_hook(base: Path, harness: str, executor: str) -> None:
    """After a tool call: add a due briefing or handover notice to the running turn. Never exits non-zero."""
    routed: str | None = None
    try:
        payload = read_hook_payload()
        if os.environ.get("PM_WORKER") or not (base / "ACTIVE").is_file():
            return
        routed, fenced = _route_hook_instance(base, harness, payload)
        if fenced:
            out = {
                "hookSpecificOutput": {
                    "hookEventName": "PostToolUse",
                    "additionalContext": f"[{TOOL}] session-fenced: 이 세션의 캠페인 소유권이 종료되었다. 작업을 중단한다.",
                }
            }
            sys.stdout.write(json.dumps(out, ensure_ascii=False) + "\n")
            sys.stdout.flush()
            return
        if routed is None:
            return
        camp = Campaign(base, executor, instance=routed)
        with camp.lock(wait=5):
            import pm_watch
            text = pm_watch.post_tool(camp, {**payload, "harness": harness})
        if text:
            out = {"hookSpecificOutput": {"hookEventName": "PostToolUse", "additionalContext": text}}
            sys.stdout.write(json.dumps(out, ensure_ascii=False) + "\n")
            sys.stdout.flush()
    except BaseException as exc:          # fails open like the stop hook, and records why
        record_hook_failure(base, "post-tool-hook", exc, instance=routed)


# --- init --------------------------------------------------------------------------

HOOK_FILES = {
    "claude": Path(".claude") / "settings.local.json",
    "codex": Path(".codex") / "hooks.json",
    "agy": Path(".agents") / "hooks.json",
}
IGNORE_HINT = ("campaigns/*", "!campaigns/README.md", "!campaigns/_template/")


def hook_snippet(harness: str) -> dict:
    """The Stop, PostToolUse, and PreToolUse hook entries for one harness."""
    script = SKILL_DIR / "scripts" / "pm.py"
    if harness == "agy":
        try:
            script.relative_to(REPO)
            rel = Path(os.path.relpath(script, REPO / ".agents")).as_posix()
        except ValueError:
            rel = str(script)
        stop_cmd = f"python3 -B {rel} stop-hook --harness agy"
        pre_cmd = f"python3 -B {rel} pre-tool-hook --harness agy"
        return {
            TOOL: {
                "Stop": [{"type": "command", "command": stop_cmd, "timeout": 30}],
                "PreToolUse": [
                    {
                        "matcher": "*",
                        "hooks": [{"type": "command", "command": pre_cmd, "timeout": 30}],
                    }
                ],
            }
        }
    try:
        rel = script.relative_to(REPO).as_posix()
    except ValueError:
        rel = str(script)
    program = f'python3 -B "${{CLAUDE_PROJECT_DIR}}/{rel}"' if harness == "claude" else f"python3 -B {rel}"
    return {
        "hooks": {
            "Stop": [{"hooks": [{"type": "command", "command": f"{program} stop-hook --harness {harness}",
                                 "timeout": 30}]}],
            "PostToolUse": [{"hooks": [{"type": "command", "command": f"{program} post-tool-hook --harness {harness}",
                                        "timeout": 30}]}],
            "PreToolUse": [{"matcher": "*",
                            "hooks": [{"type": "command", "command": f"{program} pre-tool-hook --harness {harness}",
                                       "timeout": 30}]}],
        }
    }


def cmd_init(base: Path, args: argparse.Namespace) -> dict:
    """Lay the campaigns/ skeleton and the Stop hook into a project. Nothing is overwritten."""
    source = SKILL_DIR / "assets" / "campaigns"
    if not (source / "README.md").is_file() or not (source / "_template").is_dir():
        raise Usage(f"package assets are missing: {source}")
    created, kept = [], []
    for item in sorted(source.rglob("*")):
        if not item.is_file():
            continue
        dest = base / item.relative_to(source)
        shown = dest.relative_to(REPO).as_posix() if dest.is_relative_to(REPO) else str(dest)
        if dest.exists():
            kept.append(shown)
            continue
        created.append(shown)
        if args.apply:
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.write_bytes(item.read_bytes())
    if args.harness == "both":
        harnesses: tuple[str, ...] = ("claude", "codex")
    elif args.harness == "all":
        harnesses = ("claude", "codex", "agy")
    else:
        harnesses = (args.harness,)
    hooks = []
    for harness in harnesses:
        path = REPO / HOOK_FILES[harness]
        snippet = hook_snippet(harness)
        marker = f"stop-hook --harness {harness}"
        if not path.exists():
            state = "created" if args.apply else "would-create"
            if args.apply:
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(json.dumps(snippet, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
        elif marker in path.read_text(encoding="utf-8", errors="replace"):
            state = "present"
        else:
            state = "exists-not-modified"
        entry = {"harness": harness, "file": HOOK_FILES[harness].as_posix(), "state": state}
        content = path.read_text(encoding="utf-8", errors="replace") if path.is_file() else ""
        if harness != "agy":
            found = f"post-tool-hook --harness {harness}" in content
            entry["post_tool"] = ("present" if found else "missing") if state in ("present", "exists-not-modified") \
                else state
        pre_found = f"pre-tool-hook --harness {harness}" in content
        entry["pre_tool"] = ("present" if pre_found else "missing") if state in ("present", "exists-not-modified") \
            else state
        missing_extra = entry.get("post_tool") == "missing" or entry.get("pre_tool") == "missing"
        entry["snippet"] = snippet if state == "exists-not-modified" or missing_extra else None
        hooks.append(entry)
    manual = [h["file"] for h in hooks if h["snippet"]]
    next_steps = []
    if not args.apply:
        next_steps.append("다시 --apply로 부르면 위 created 목록을 만든다.")
    if manual:
        next_steps.append(f"기존 파일은 고치지 않았다. snippet의 빠진 항목을 직접 더한다: {', '.join(manual)}")
    next_steps.append("훅 파일은 Git이 무시하게 둔다. 캠페인 인스턴스를 추적하지 않으려면 .gitignore에 ignore_hint를 더한다.")
    next_steps.append(f"틀 검사: python3 -B {(SKILL_DIR / 'scripts' / 'check_campaign.py').relative_to(REPO).as_posix() if SKILL_DIR.is_relative_to(REPO) else SKILL_DIR / 'scripts' / 'check_campaign.py'}")
    return {"ok": True, "mode": "apply" if args.apply else "dry-run", "root": str(REPO),
            "campaigns": base.relative_to(REPO).as_posix() if base.is_relative_to(REPO) else str(base),
            "created": created, "kept": kept, "hooks": hooks, "ignore_hint": list(IGNORE_HINT),
            "next": next_steps}


# --- command line ---------------------------------------------------------------

def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="pm.py", description=__doc__,
                                     formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--campaigns", type=Path, default=None,
                        help="campaigns directory (default: PM_CAMPAIGNS_DIR or <repo>/campaigns)")
    parser.add_argument("--instance", default=None,
                        help="campaign instance name (default: PM_INSTANCE or single-line ACTIVE)")
    parser.add_argument("--executor", default=None, help="who runs this (default: PM_EXECUTOR or unknown)")
    top = parser.add_subparsers(dest="command", required=True)

    def leaf(parent, name, handler, *arguments):
        sub = parent.add_parser(name)
        for flags, options in arguments:
            sub.add_argument(*flags, **options)
        sub.set_defaults(handler=handler)
        return sub

    def branch(name):
        return top.add_parser(name).add_subparsers(dest="action", required=True)

    def arg(*flags, **options):
        return flags, options

    leaf(top, "open", cmd_open, arg("--briefing-on-phase", choices=("true", "false"), default=None),
         arg("--briefing-every-hours", type=float, default=None),
         arg("--briefing-every-minutes", type=float, default=None),
         arg("--harness", choices=("claude", "codex", "agy"), default=None),
         arg("--session", default=None),
         arg("--pid", type=int, default=None))
    leaf(top, "close", cmd_close, arg("--reason", default=None))
    leaf(branch("briefing"), "set", cmd_briefing_set, arg("--every-minutes", type=float, default=None),
         arg("--on-phase", choices=("true", "false"), default=None), arg("--ref", required=True))
    leaf(branch("policy"), "set", cmd_policy_set, arg("--cell-changes", choices=("ask", "auto"), default=None),
         arg("--worker-permission", default=None, choices=("read-only", "workspace-write", "danger-full-access",
                                                           "default", "acceptEdits", "auto", "bypassPermissions")),
         arg("--ref", required=True))
    approval = branch("approval")
    leaf(approval, "add", cmd_approval_add, arg("--kinds", required=True),
         arg("--cell", action="append", required=True), arg("--ref", required=True))
    leaf(approval, "revoke", cmd_approval_revoke, arg("id"), arg("--reason", required=True))
    leaf(top, "pause", cmd_pause, arg("--reason", required=True))
    leaf(top, "resume", None, arg("instance"), arg("--reason", required=True))
    leaf(top, "status", cmd_status, arg("--all", action="store_true", dest="all_campaigns"))
    leaf(top, "metrics", cmd_metrics)
    leaf(top, "brief", cmd_brief, arg("--done", default=None))
    leaf(top, "event", cmd_event, arg("json"))
    phase = branch("phase")
    for name, handler in (("start", cmd_phase_start), ("retry", cmd_phase_retry)):
        leaf(phase, name, handler, arg("cell"), arg("phase"))
    leaf(phase, "close", cmd_phase_close, arg("cell"), arg("phase"), arg("--attempt", type=int, default=None))
    gate = branch("gate")
    leaf(gate, "run", cmd_gate_run, arg("group"), arg("--force", default=None), arg("--reason", default=None))
    leaf(gate, "reopen", cmd_gate_reopen, arg("group"), arg("--reason", required=True))
    leaf(branch("final"), "run", cmd_final_run, arg("--force", default=None), arg("--reason", default=None))
    check = branch("check")
    leaf(check, "invalidate", cmd_check_invalidate, arg("check"), arg("--reason", required=True))
    leaf(check, "run", cmd_check_run, arg("check"), arg("--explore", required=True), arg("--target", required=True))
    explore = branch("explore")
    leaf(explore, "open", cmd_explore_open, arg("--cell", required=True), arg("--reason", required=True))
    leaf(explore, "close", cmd_explore_close, arg("id"), arg("--selected", required=True),
         arg("--ref", required=True), arg("--note", default=None))
    cell = branch("cell")
    leaf(cell, "add", cmd_cell_add, arg("spec"), arg("--ref", default=None))
    leaf(cell, "cancel", cmd_cell_cancel, arg("cell"), arg("--reason", required=True), arg("--ref", default=None))
    leaf(cell, "move", cmd_cell_move, arg("cell"), arg("group"), arg("--reason", required=True),
         arg("--checks", default=None))
    leaf(cell, "reopen", cmd_cell_reopen, arg("cell"), arg("--reason", required=True))
    leaf(cell, "stop", cmd_cell_stop, arg("cell"), arg("--reason", required=True))
    leaf(cell, "resume", cmd_cell_resume, arg("cell"), arg("--ref", default=None))
    leaf(cell, "close", cmd_cell_close, arg("cell"), arg("--accept-ref", default=None))
    leaf(branch("review"), "record", cmd_review_record, arg("cell"), arg("review"))
    hitl = branch("hitl")
    opened = leaf(hitl, "open", cmd_hitl_open, arg("--kind", required=True), arg("--question", required=True))
    target = opened.add_mutually_exclusive_group(required=True)
    target.add_argument("--cell", default=None)
    target.add_argument("--group", default=None)
    target.add_argument("--final", action="store_true")
    leaf(hitl, "answer", cmd_hitl_answer, arg("id"), arg("--ref", default=None), arg("--allow", action="store_true"))
    leaf(branch("monitor"), "reset", cmd_monitor_reset)
    cell_type = branch("type")
    leaf(cell_type, "set", cmd_type_set, arg("cell"), arg("type"), arg("--reason", required=True))
    leaf(cell_type, "backfill", cmd_type_backfill, arg("--apply", action="store_true"))
    verify = branch("verify")
    leaf(verify, "plan", cmd_verify_plan, arg("cell"), arg("--full", action="store_true"),
         arg("--reason", default=None), arg("--overlay-ref", default=None),
         arg("--source-commit", default=None), arg("--harness-commit", default=None))
    leaf(verify, "close", cmd_verify_close, arg("cell"), arg("--out", default=None),
         arg("--ref", required=True), arg("--plan", type=int, default=None),
         arg("--manifest", default=None), arg("--manifest-root", default=None),
         arg("--stats", default=None), arg("--allow-extra", action="store_true"))
    leaf(branch("index"), "rebuild", cmd_index_rebuild)
    leaf(top, "history", cmd_history, arg("--item", required=True),
         arg("--axis", action="append", default=[]), arg("--cell", default=None))
    receipts = branch("receipts")
    leaf(receipts, "import", cmd_receipts_import, arg("cell"), arg("--out", required=True),
         arg("--ref", required=True), arg("--source-commit", default=None),
         arg("--harness-commit", default=None), arg("--manifest", default=None),
         arg("--manifest-root", default=None))
    leaf(top, "stop-hook", None, arg("--harness", choices=("claude", "codex", "agy"), required=True))
    leaf(top, "post-tool-hook", None, arg("--harness", choices=("claude", "codex", "agy"), required=True))
    leaf(top, "pre-tool-hook", None, arg("--harness", choices=("claude", "codex", "agy"), required=True))
    leaf(top, "init", None, arg("--harness", choices=("claude", "codex", "agy", "both", "all"), default="both"),
         arg("--apply", action="store_true"))
    import pm_multi
    pm_multi.add_commands(branch, leaf, arg)
    import pm_watch
    pm_watch.add_commands(branch, leaf, arg)
    return parser


HOOK_COMMANDS = {"stop-hook", "post-tool-hook", "pre-tool-hook"}
READ_ONLY_COMMANDS = {"status", "metrics", "history"}


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    try:
        args = parser.parse_args(argv)
    except SystemExit as exc:
        if HOOK_COMMANDS.intersection(argv if argv is not None else sys.argv[1:]):
            return 0
        return 2 if exc.code not in (0, None) else 0
    executor = args.executor or os.environ.get("PM_EXECUTOR") or "unknown"
    try:
        base = (args.campaigns or Path(os.environ.get("PM_CAMPAIGNS_DIR") or REPO / "campaigns")).resolve()
    except (OSError, RuntimeError) as exc:
        if args.command in HOOK_COMMANDS:
            sys.stderr.write(f"[{TOOL}] {args.command}: campaigns directory: {exc}\n")
            return 0
        print(json.dumps({"ok": False, "error": f"campaigns directory: {exc}"}, ensure_ascii=False, indent=2))
        return 2
    if args.command == "stop-hook":
        stop_hook(base, args.harness, executor)
        return 0
    if args.command == "post-tool-hook":
        post_tool_hook(base, args.harness, executor)
        return 0
    if args.command == "pre-tool-hook":
        import pm_multi
        pm_multi.pre_tool_hook(base, args.harness, executor)
        return 0
    if args.command == "init":
        try:
            result, code = cmd_init(base, args), 0
        except Usage as exc:
            result, code = {"ok": False, "error": str(exc)}, 2
        print(json.dumps({k: v for k, v in result.items() if v is not None}, ensure_ascii=False, indent=2))
        return code
    try:
        import pm_multi
        if args.command == "resume":
            result = cmd_resume(base, executor, args)
        elif args.command == "status" and getattr(args, "all_campaigns", False):
            result = cmd_status_all(base, executor)
        elif args.command in ("session", "resource", "coord"):
            result = args.handler(base, executor, args)
        elif args.command == "watch" and args.action in ("tick", "alert"):
            import pm_watch
            result = pm_watch.scheduled(base, executor, args)
        elif args.command == "watch" and args.action == "overview":
            import pm_watch
            result = pm_watch.cmd_overview(base, executor, args)
        else:
            camp = Campaign(base, executor, instance=args.instance)
            if args.command not in READ_ONLY_COMMANDS and not (args.command == "watch" and args.action == "doctor"):
                pm_multi.check_session_fence(base, camp.dir.name)
            result = args.handler(camp, args)
        code = 0
    except Refused as exc:
        result, code = exc.payload, 1
    except Usage as exc:
        result, code = {"ok": False, "error": str(exc)}, 2
    except Exception as exc:  # noqa: BLE001 - malformed files end as unreadable input, not as a traceback
        result, code = {"ok": False, "error": f"{type(exc).__name__}: {exc}"}, 2
    print(json.dumps({k: v for k, v in result.items() if v is not None or k in ("hitl", "note")},
                     ensure_ascii=False, indent=2))
    return code


if __name__ == "__main__":
    if HOOK_COMMANDS.intersection(sys.argv[1:]):
        # The hook must end with 0 whatever happens, even when its output cannot be written.
        try:
            main()
            sys.stdout.flush()
        except BaseException:  # noqa: BLE001
            pass
        os._exit(0)
    sys.exit(main())
