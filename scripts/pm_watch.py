"""The watcher: a timer outside the model calls `pm watch tick` for an open campaign.

A tick gathers one snapshot from files and processes, `decide` turns it into a
verdict, a new watch state and a list of actions, and `apply` performs the
actions. `decide` and the message builders read nothing but their arguments, so
the same snapshot gives the same verdict in every edition.

A tick never runs a check, opens a campaign or adds a goal or a cell. Progress is
a changed artifact or an executor record of real work; process liveness, log
growth and what an agent says are not progress.
"""
from __future__ import annotations

import argparse
import contextlib
import copy
import fcntl
import json
import os
import re
import shlex
import shutil
import subprocess
import threading
from datetime import datetime, timedelta, timezone
from pathlib import Path

import pm

STATE_FILE = "watch.json"
LEDGER_FILE = "watch.jsonl"
OUTBOX_FILE = "watch-outbox.json"
HOOK_EVIDENCE_FILE = "watch-hooks.json"
MARK = "progress-monitor 점검"
HARNESSES = ("codex", "claude", "agy")
STALL_MINUTES = 20
TICK_MINUTES = 5
BACKOFF_MINUTES = (10, 20, 40, 60)
NOOP_LIMIT = 2
CALL_TIMEOUT_S = 20
HOOK_FRESH_HOURS = 24
ARTIFACT_EXCLUDED = ("cell.md", "journey.jsonl", "monitor.json", "briefing.md")
QUIET_STATES = ("waiting-live", "user-stopped", "waiting-human", "complete")
BRIEF_EVENTS = ("phase-close", "gate", "final")
TRY_LIMIT = 3
CHAT_LIMIT = 3          # chat resumes of one item that end without strong progress before a worker takes it
DRY_ITEMS = 2           # different items in a row the chat ended dry on before later ones skip it
NOTIFIED_RE = re.compile(r"<task-id>([^<]+)</task-id>(?:(?!</task-notification>).)*?<status>([^<]+)</status>", re.DOTALL)
ENDED_STATUSES = ("completed", "failed", "killed", "stopped", "cancelled", "error")
RELISTEN = "먼저 `watch listen`을 백그라운드 명령으로 다시 띄운다. 다음 브리핑과 재개 지시가 그 통로로만 온다."
WATCHED_BLOCK_CAP = 2   # stop-hook blocks without a state change when a live watcher takes over anyway
IDLE_SLACK = 0.9          # a timer fires a little early or late; this much of a tick counts as one
SANDBOX_INITS = ("bwrap", "codex")          # as pid 1: /proc shows the sandbox only, not the chat window
PERMISSIONS = {"codex": ("read-only", "workspace-write", "danger-full-access"),
               "claude": ("default", "acceptEdits", "auto", "bypassPermissions"), "agy": ()}
WIDE_PERMISSIONS = ("danger-full-access", "bypassPermissions")
# Executor failures a harness names in its terminal error event: by code first, else by the start of its message.
CODEX_CODES = {"usage_limit_exceeded": "transient", "server_overloaded": "transient",
               "http_connection_failed": "transient", "response_stream_connection_failed": "transient",
               "unauthorized": "auth"}
CLAUDE_CODES = {"rate_limit": "transient", "server_error": "transient", "overloaded": "transient",
                "authentication_failed": "auth"}
STATUS_KINDS = {401: "auth", 403: "auth", 408: "transient", 429: "transient", 500: "transient", 502: "transient",
                503: "transient", 504: "transient", 529: "transient"}
CODEX_MESSAGES = (
    ("transient", re.compile(r"(You[\u2019']ve hit your usage limit|Selected model is at capacity|"
                             r"We[\u2019']re currently experiencing high demand|stream disconnected before completion|"
                             r"exceeded retry limit, last status: (429|5\d\d))")),
    ("auth", re.compile(r"(unexpected status 40[13]|exceeded retry limit, last status: 40[13])")),
)
CLAUDE_MESSAGES = (
    ("transient", re.compile(r"(Claude AI usage limit reached|You[\u2019']ve hit your|"
                             r"API Error: (Connection error|Request timed out))")),
    ("auth", re.compile(r"(Invalid API key|Not logged in)")),
)
EMPTY_STATE = {
    "tick": 0, "last_tick": None, "baseline": None, "floor": None, "signature": None, "seen": None,
    "progress_at": None, "strong_at": None, "changes": [], "had_work": False, "state": None, "reason": None,
    "bound": None, "paused": None, "message": None, "attempt": None, "worker": None, "writer": None,
    "ladder": {}, "executor": None, "waits": [], "listener": None, "transcript": None, "brief_at": None,
    "events_seen": None, "notified": {}, "stalled_since": None, "last_delivery": None, "tick_minutes": None,
    "attempt_floor": None, "idle": None, "chat": None, "dry": [], "subagents": {}, "earlier": [], "nudge": None, "notices": [], "resumed_interrupts": 0,
    "metrics": {"idle_seconds": 0.0, "stalls": 0, "recoveries": 0, "recovery_seconds": 0.0, "worker_runs": 0,
                "worker_no_output": 0},
}


def load_state(camp: pm.Campaign) -> dict:
    data = pm.read_json(camp.dir / STATE_FILE, {})
    if not isinstance(data, dict):
        raise pm.Usage(f"{STATE_FILE}: malformed")
    state = copy.deepcopy(EMPTY_STATE)
    state.update(data)
    state["metrics"] = {**EMPTY_STATE["metrics"], **state["metrics"]}
    return state


def save_state(camp: pm.Campaign, state: dict) -> None:
    pm.write_json(camp.dir / STATE_FILE, state)


def watched(camp: pm.Campaign) -> bool:
    """True once the campaign has opted into the watcher."""
    return (camp.dir / STATE_FILE).is_file()


def ledger(instance: Path, entry: dict) -> None:
    with (instance / LEDGER_FILE).open("a", encoding="utf-8") as handle:
        handle.write(json.dumps({"utc": pm.stamp(), **entry}, ensure_ascii=False) + "\n")


def config(camp: pm.Campaign) -> dict:
    watch = camp.decl.get("watch") or {}
    briefing = camp.decl.get("briefing") or {}
    if not isinstance(watch, dict):
        raise pm.Usage("campaign.json: watch must be an object")

    def positive(value: object) -> float | None:
        number = isinstance(value, (int, float)) and not isinstance(value, bool)
        return value if number and value > 0 else None

    hours = positive(briefing.get("every_hours"))
    period = positive(briefing.get("every_minutes")) or (hours * 60 if hours else None)
    stall = positive(watch.get("stall_minutes")) or STALL_MINUTES
    return {
        "period_s": period * 60 if period else None,
        "on_phase": bool(briefing.get("on_phase")),
        "stall_s": stall * 60,
        "budget_s": camp.budget("phase_minutes") * 60,
        "tick_s": (positive(watch.get("tick_minutes")) or min(period or TICK_MINUTES, TICK_MINUTES)) * 60,
    }


@contextlib.contextmanager
def editing(camp: pm.Campaign):
    """Read, change and save the watch state under the campaign lock."""
    with camp.lock():
        state = load_state(camp)
        yield state
        save_state(camp, state)


def drop_outbox(camp: pm.Campaign) -> None:
    (camp.dir / OUTBOX_FILE).unlink(missing_ok=True)


def seconds_between(earlier: str | None, later: str) -> float:
    start, end = pm.parse_time(earlier), pm.parse_time(later)
    return (end - start).total_seconds() if start and end else 0.0


# Processes and session records

def harness_process(harness: str) -> int | None:
    """The nearest ancestor of this process that is the harness program."""
    pid = os.getppid()
    while pid > 1:
        try:
            command = Path(f"/proc/{pid}/cmdline").read_bytes().split(b"\0")
            status = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8")
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            return None
        if any(Path(part.decode("utf-8", "replace")).name == harness for part in command[:2] if part):
            return pid
        pid = int(status.rsplit(")", 1)[1].split()[1])
    return None


def find_transcript(harness: str, session: str) -> str | None:
    if not pm.NAME.match(session):
        raise pm.Usage(f"not a session id: {session!r}")
    if harness == "codex":
        root = Path(os.environ.get("CODEX_HOME") or Path.home() / ".codex") / "sessions"
        pattern = f"*{session}.jsonl"
    elif harness == "claude":
        root = Path(os.environ.get("CLAUDE_CONFIG_DIR") or Path.home() / ".claude") / "projects"
        pattern = f"{session}.jsonl"
    else:
        return None
    found = sorted(root.rglob(pattern)) if root.is_dir() else []
    return str(found[-1]) if found else None


def user_text(harness: str, entry: dict) -> str | None:
    """The text of an entry a person (or a queued message) put into the chat; None for everything else."""
    if harness == "codex":
        payload = entry.get("payload") or {}
        item = payload.get("item") or {}
        if entry.get("type") == "event_msg" and item.get("type") == "UserMessage":
            return " ".join(str(part.get("text", "")) for part in item.get("content") or [])
        if entry.get("type") == "response_item" and payload.get("type") == "message" and payload.get("role") == "user":
            text = " ".join(str(part.get("text", "")) for part in payload.get("content") or [])
            return None if text.startswith(("<", "# AGENTS.md")) else text    # context the harness adds itself
        return None
    if entry.get("type") != "user" or entry.get("isMeta") or entry.get("isSidechain"):
        return None
    content = (entry.get("message") or {}).get("content")
    if isinstance(content, list):
        content = " ".join(str(p.get("text", "")) for p in content if isinstance(p, dict) and p.get("type") == "text")
    if not content or content.startswith("[Request interrupted"):
        return None
    return None if content.startswith("<") and not content.startswith("<command-") else content


def record_kind(harness: str, entry: dict) -> tuple[str | None, str | None]:
    """(role of the entry, turn state it leaves the session in)."""
    if harness == "codex":
        payload = entry.get("payload") or {}
        if entry.get("type") == "event_msg":
            turns = {"task_started": "open", "task_complete": "idle", "turn_aborted": "interrupted"}
            return None, turns.get(payload.get("type"))
        if entry.get("type") == "response_item" and payload.get("type") == "message":
            return ("agent" if payload.get("role") == "assistant" else "input"), None
        return None, None
    if harness == "claude":
        if entry.get("type") == "assistant":
            reason = (entry.get("message") or {}).get("stop_reason")
            return "agent", "idle" if reason in ("end_turn", "stop_sequence") else "open"
        if entry.get("type") == "user":
            content = (entry.get("message") or {}).get("content")
            texts = [content] if isinstance(content, str) else \
                [p.get("text") for p in content or [] if isinstance(p, dict) and p.get("type") == "text"]
            interrupted = any(str(t).startswith("[Request interrupted by user") for t in texts)
            return "input", "interrupted" if interrupted else "open"
        return "input", None
    return None, None


def read_session(harness: str, path: str | None, tick: int | None, earlier: tuple = ()) -> dict:
    """What the session record shows: size, turn state, an unlifted interrupt and whether `tick` was answered."""
    found = {"size": None, "turn": "unknown", "delivered": False, "stopped": False, "interrupts": 0, "inputs": 0,
             "answered": []}
    if not path or not Path(path).is_file():
        return found
    mark = f"[{MARK} #{tick}]" if tick is not None else None
    asked = False
    waiting = {t: False for t in earlier}          # replaced messages: has each been read in the session
    with Path(path).open(encoding="utf-8", errors="replace") as handle:
        for line in handle:
            try:
                entry = json.loads(line)
            except json.JSONDecodeError:
                continue          # a line the harness has not finished writing
            if not isinstance(entry, dict):
                continue
            role, turn = record_kind(harness, entry)
            text = user_text(harness, entry) if harness in ("codex", "claude") else None
            if turn:
                found["turn"] = turn
            if turn == "interrupted":
                found.update(stopped=True, interrupts=found["interrupts"] + 1)
            elif text is not None and f"[{MARK} #" not in text:
                found["stopped"] = False          # a person spoke after the interrupt
                found["inputs"] += 1
            if mark and role == "input" and mark in json.dumps(entry, ensure_ascii=False):
                asked = True
            elif asked and role == "agent":
                found["delivered"] = True
            for old, read in waiting.items():
                if role == "input" and f"[{MARK} #{old}]" in json.dumps(entry, ensure_ascii=False):
                    waiting[old] = True
                elif read and role == "agent" and old not in found["answered"]:
                    found["answered"].append(old)
    found["size"] = Path(path).stat().st_size
    return found


# Artifacts

def process_name(folder: Path) -> str:
    """The program name of a /proc entry, or an empty string once the process has ended."""
    try:
        return (folder / "comm").read_text(encoding="utf-8")
    except (FileNotFoundError, ProcessLookupError):
        return ""


def transcript_held(path: str, others: set[str] | None = None) -> bool | None:
    """Whether a process of this user keeps the session record open; None when this process cannot tell.

    When `others` is given, the other rollouts those processes hold are added to it.
    """
    try:
        if (pm.PROC / "1" / "comm").read_text(encoding="utf-8").startswith(SANDBOX_INITS):
            return None
    except OSError:
        return None
    target, hidden, held = os.path.realpath(path), False, False
    for folder in pm.PROC.glob("[0-9]*"):
        links = []
        try:
            if folder.stat().st_uid != os.getuid():
                continue
            for link in (folder / "fd").iterdir():
                try:
                    links.append(os.readlink(link))
                except FileNotFoundError:
                    continue          # closed while we looked
        except (FileNotFoundError, ProcessLookupError):
            continue          # the process ended while we looked
        except PermissionError:
            hidden = hidden or process_name(folder).startswith("codex")
            continue
        if target not in links:
            continue
        held = True
        if others is None:
            break
        others.update(link for link in links if link != target and Path(link).match("rollout-*.jsonl"))
    if held:
        return True
    return None if hidden else False


def session_alive(bound: dict) -> bool | None:
    """Whether the bound chat window is still open. Codex keeps its rollout open even when idle."""
    record = bound.get("transcript")
    if bound["harness"] == "codex" and record and Path(record).is_file():
        held = transcript_held(record)
        if held is not None:
            return held
    return pm.record_alive(bound)


# Subagents of the chat: work that goes on after the chat's own turn ended

def notification_text(entry: dict) -> str:
    """The `<task-notification>` a Claude Code record entry carries, or an empty string."""
    content = entry.get("content") if entry.get("type") == "queue-operation" else None
    if entry.get("type") == "user":
        content = (entry.get("message") or {}).get("content")
    if isinstance(content, list):
        content = "\n".join(str(p.get("text", "")) for p in content if isinstance(p, dict) and p.get("type") == "text")
    return content if isinstance(content, str) and content.lstrip().startswith("<task-notification>") else ""


def last_time(path: Path) -> str | None:
    """The time of the last complete entry of a record."""
    if not path.is_file():
        return None
    for line in reversed(path.read_text(encoding="utf-8", errors="replace").splitlines()):
        try:
            entry = json.loads(line)
        except json.JSONDecodeError:
            continue          # a line the harness has not finished writing
        if isinstance(entry, dict) and entry.get("timestamp"):
            return entry["timestamp"]
    return None


def claude_subagents(transcript: str) -> dict[str, Path]:
    """Background agents launched by this session with no terminal notification since their last record."""
    launched: set[str] = set()
    ended: dict[str, str | None] = {}
    with Path(transcript).open(encoding="utf-8", errors="replace") as handle:
        for line in handle:
            if "async_launched" not in line and "<task-notification>" not in line:
                continue
            try:
                entry = json.loads(line)
            except json.JSONDecodeError:
                continue          # a line the harness has not finished writing
            result = entry.get("toolUseResult")
            if isinstance(result, dict) and result.get("status") == "async_launched" and result.get("agentId"):
                launched.add(result["agentId"])
                ended.pop(result["agentId"], None)
            for task, status in NOTIFIED_RE.findall(notification_text(entry)):
                if status in ENDED_STATUSES:
                    ended[task] = entry.get("timestamp")
    running = {}
    for agent in launched:
        record = Path(transcript).with_suffix("") / "subagents" / f"agent-{agent}.jsonl"
        if agent in ended:
            latest, end = pm.parse_time(last_time(record)), pm.parse_time(ended[agent])
            if not (latest and end and latest > end):          # later records: it was resumed
                continue
        running[agent] = record
    return running


def open_call(harness: str, record: Path) -> bool:
    """True when the subagent's record has a tool call with no result yet, as while it waits for a permission."""
    pending: set[str] = set()
    if not record.is_file():
        return False
    with record.open(encoding="utf-8", errors="replace") as handle:
        for line in handle:
            try:
                entry = json.loads(line)
            except json.JSONDecodeError:
                continue          # a line the harness has not finished writing
            if harness == "codex":
                payload = entry.get("payload") or {}
                kind = str(payload.get("type"))
                if kind == "task_started":
                    pending.clear()          # calls of an earlier turn or of the forked parent
                elif kind.endswith("_call"):
                    pending.add(str(payload.get("call_id")))
                elif kind.endswith("_call_output"):
                    pending.discard(str(payload.get("call_id")))
                continue
            content = (entry.get("message") or {}).get("content")
            if isinstance(content, str):
                pending.clear()          # a new instruction: the agent was resumed
                continue
            for part in content or []:
                if isinstance(part, dict) and part.get("type") == "tool_use":
                    pending.add(str(part.get("id")))
                elif isinstance(part, dict) and part.get("type") == "tool_result":
                    pending.discard(str(part.get("tool_use_id")))
    return bool(pending)


def session_meta(path: Path) -> dict:
    """The `session_meta` of a Codex rollout, its first line."""
    if not path.is_file():
        return {}
    with path.open(encoding="utf-8", errors="replace") as handle:
        line = handle.readline()
    try:
        entry = json.loads(line)
    except json.JSONDecodeError:
        return {}          # not written yet
    return entry.get("payload") or {} if entry.get("type") == "session_meta" else {}


def day_rollouts(since: str, moment: str) -> list[Path]:
    """The rollouts in the day folders from the day before the binding (folders use local dates) on."""
    root = Path(os.environ.get("CODEX_HOME") or Path.home() / ".codex") / "sessions"
    day, last = pm.parse_time(since).date() - timedelta(days=1), pm.parse_time(moment).date() + timedelta(days=1)
    found = []
    while day <= last:
        found += (root / f"{day:%Y}" / f"{day:%m}" / f"{day:%d}").glob("rollout-*.jsonl")
        day += timedelta(days=1)
    return found


def codex_subagents(bound: dict, moment: str) -> dict[str, Path]:
    """Threads spawned from this session whose turn is open."""
    held: set[str] = set()
    if transcript_held(bound["transcript"], held):
        candidates = [Path(path) for path in held]
    else:
        candidates = day_rollouts(bound["since"], moment)
    running = {}
    for path in candidates:
        meta = session_meta(path)
        child = meta.get("id")
        if child and child != bound["session"] \
                and bound["session"] in (meta.get("session_id"), meta.get("parent_thread_id")) \
                and read_session("codex", str(path), None)["turn"] == "open":
            running[child] = path
    return running


def running_subagents(bound: dict, alive: bool | None, tracked: dict, moment: str,
                      limits: dict) -> tuple[list[str], dict]:
    """The subagents that count as the chat working, and what to remember about their records.

    One whose record has not grown for `stall_s` no longer counts, unless a tool call of it has no result yet
    (`blocked`), which counts until `budget_s`: the record of a dead subagent looks the same, and it must not
    hold the campaign for good. None counts once the window is closed. A record not seen at this size is aged by its file time,
    so a subagent nobody has tracked (the watcher is dead) ages too. A record last written before the window
    process started belongs to a process that is gone.
    """
    transcript = bound.get("transcript")
    if alive is False or not transcript or not Path(transcript).is_file():
        return [], {}
    if bound["harness"] == "claude":
        found = claude_subagents(transcript)
    elif bound["harness"] == "codex":
        found = codex_subagents(bound, moment)
    else:
        return [], {}
    running, seen = [], {}
    for name, record in sorted(found.items()):
        info = record.stat() if record.is_file() else None
        size = info.st_size if info else 0
        written = datetime.fromtimestamp(info.st_mtime, timezone.utc).isoformat() if info else moment
        if bound.get("opened") and seconds_between(written, bound["opened"]) > 0:
            continue
        known = tracked.get(name)
        if known and known["size"] == size:
            grown_at = known["grown_at"]
        else:
            grown_at = written
        age = seconds_between(grown_at, moment)
        quiet = age >= limits["stall_s"]
        blocked = quiet and age < limits["budget_s"] and open_call(bound["harness"], record)
        seen[name] = {"size": size, "grown_at": grown_at, "blocked": blocked}
        if blocked or not quiet:
            running.append(name)
    return running, seen


def subagent_call(payload: dict, harness: str) -> bool:
    """True for a hook called inside a subagent, which is not the chat."""
    if payload.get("agent_id"):
        return True
    path = payload.get("transcript_path")
    if harness != "codex" or not path:
        return False
    session = str(payload.get("session_id"))
    meta = session_meta(Path(path))
    return not Path(path).name.endswith(f"{session}.jsonl") or bool(meta.get("parent_thread_id"))


def excluded(rel: Path) -> bool:
    return rel.name in ARTIFACT_EXCLUDED or rel.name.startswith("watch") or "logs" in rel.parts \
        or "__pycache__" in rel.parts


def file_mark(path: Path) -> list[int] | None:
    try:
        info = path.lstat()
    except FileNotFoundError:
        return None
    return [info.st_size, info.st_mtime_ns]


def weak_signature(camp: pm.Campaign) -> dict:
    """Size and modification time of every file whose change counts as weak progress."""
    found: dict[str, list[int]] = {}

    def add(path: Path) -> None:
        mark = file_mark(path)
        if mark:
            found[str(path)] = mark

    code, top = pm.git(camp.root, "rev-parse", "--show-toplevel")
    if code == 0:
        done = subprocess.run(["git", "-C", str(camp.root), "status", "--porcelain", "-z", "--no-renames",
                               "--untracked-files=all"], capture_output=True, text=True, timeout=CALL_TIMEOUT_S,
                              check=True)
        base = camp.base.resolve()
        for entry in done.stdout.split("\0"):
            path = Path(top) / entry[3:]
            if entry and not path.resolve().is_relative_to(base):
                add(path)
    for cell in camp.cells():
        folder = camp.dir / "cells" / cell["cell"]
        for path in folder.rglob("*"):
            rel = path.relative_to(folder)
            if path.is_file() and not excluded(rel) and rel.parts[0] != "phases":
                add(path)
    for declared in (camp.decl.get("watch") or {}).get("artifacts") or []:
        start = camp.base.parent / str(declared)
        for path in [start] if start.is_file() else sorted(start.rglob("*")):
            if path.is_file() and not excluded(path.relative_to(camp.base.parent)):
                add(path)
    return dict(sorted(found.items()))


def strong_tokens(camp: pm.Campaign) -> list[str]:
    """Records of work that was really done: passed phases, executed checks, reviews, commits."""
    tokens = []
    for cell in camp.cells():
        for phase in camp.phases:
            data = camp.phase(cell["cell"], phase)
            if data["state"] == "done":
                tokens.append(f"phase:{cell['cell']}/{phase}/{data['attempt']}")
    tokens += [f"receipt:{r['_path']}" for r in camp.all_receipts() if r.get("result") in ("PASS", "FAIL")]
    tokens += [f"review:{e.get('cell')}:{e.get('utc')}" for e in camp.events() if e.get("event") == "review"]
    code, head = pm.git(camp.root, "rev-parse", "--verify", "--quiet", "HEAD")
    if code == 0 and head:
        tokens.append(f"commit:{head}")
    return sorted(tokens)


# Live work the campaign is waiting for

def live_gates(camp: pm.Campaign, moment: str) -> list[str]:
    """Running gates whose process is not known to be dead and that are inside the time limit of their checks."""
    live = []
    for name in [g["group"] for g in camp.decl["groups"]] + [pm.FINAL]:
        gate = camp.gate(name)
        if not gate.get("started") or gate.get("ended") or pm.record_alive(gate) is False or not gate.get("pid"):
            continue
        checks = camp.decl["final"]["checks"] if name == pm.FINAL else camp.group(name)["checks"]
        limit = sum(camp.check(c).get("timeout_s") or camp.budget("check_timeout_s") for c in checks)
        if seconds_between(gate["started"], moment) <= (limit or camp.budget("check_timeout_s")):
            live.append(name)
    return live


def unit_state(unit: str) -> str:
    """"running", "ended" or "unknown" (systemd could not be asked) for a systemd user unit."""
    if not shutil.which("systemctl"):
        return "unknown"
    try:
        done = subprocess.run(["systemctl", "--user", "is-active", unit], capture_output=True, text=True,
                              timeout=CALL_TIMEOUT_S, check=False)
    except (OSError, subprocess.TimeoutExpired):
        return "unknown"          # unknown is treated as running: nothing is started or released on it
    word = done.stdout.strip()
    if word in ("active", "activating", "reloading", "deactivating"):
        return "running"
    return "ended" if word in ("inactive", "failed", "unknown") else "unknown"


def stop_unit(unit: str) -> str | None:
    """Stop a unit this watcher started; an error text unless it is confirmed not running."""
    try:
        error = systemctl("stop", unit)
    except (OSError, subprocess.TimeoutExpired) as exc:
        error = f"{type(exc).__name__}: {exc}"
    state = unit_state(unit)
    return None if state == "ended" else f"{unit} is {state} after stop: {error or 'no error reported'}"


def wait_alive(wait: dict) -> bool:
    if wait.get("unit"):
        return unit_state(wait["unit"]) == "running"
    alive = pm.record_alive(wait)
    if alive is not None:
        return alive
    # not found: ended, unless this process sits in a sandbox whose /proc cannot show other namespaces
    return process_name(pm.PROC / "1").startswith(SANDBOX_INITS)


def live_waits(state: dict, moment: str) -> list[dict]:
    return [w for w in state["waits"] if seconds_between(moment, w["until"]) > 0 and wait_alive(w)]


# Background workers

def anchored(message: object, patterns: tuple) -> str | None:
    return next((kind for kind, pattern in patterns if isinstance(message, str) and pattern.match(message)), None)


def failure_kind(harness: str, log: str) -> dict | None:
    """The executor-side failure named by the harness's terminal event; None when it names none."""
    events = []
    for line in log.splitlines():
        try:
            entry = json.loads(line)
        except json.JSONDecodeError:
            continue          # plain output between the events
        if isinstance(entry, dict):
            events.append(entry)
    kind, detail = None, None
    if harness == "codex":
        last = next((e for e in reversed(events) if e.get("type") in ("turn.completed", "turn.failed", "error")), None)
        if last and last["type"] != "turn.completed":
            error = last.get("error") if isinstance(last.get("error"), dict) else last
            detail = error.get("message")
            code = error.get("codex_error_info")
            kind = CODEX_CODES.get(code) if isinstance(code, str) else None
            kind = kind or anchored(detail, CODEX_MESSAGES)
    elif harness == "claude":
        last = next((e for e in reversed(events) if e.get("type") == "result"), None)
        if last and last.get("is_error") is True:
            detail = last.get("result")
            code = next((e["error"] for e in reversed(events)
                         if e.get("type") == "assistant" and isinstance(e.get("error"), str)), None)
            kind = STATUS_KINDS.get(last.get("api_error_status")) or CLAUDE_CODES.get(code) \
                or anchored(detail, CLAUDE_MESSAGES)
    return {"kind": kind, "detail": str(detail)[:300]} if kind else None


def probe_worker(camp: pm.Campaign, worker: dict) -> dict:
    log = camp.dir / worker["log"]
    exit_file = camp.dir / worker["exit"]
    text = log.read_text(encoding="utf-8", errors="replace") if log.is_file() else ""
    never_started = False
    if exit_file.is_file():
        running, code = False, exit_file.read_text(encoding="utf-8").strip()
    else:
        running, code = unit_state(worker["unit"]) != "ended", None
        never_started = bool(worker.get("intent")) and not running and not log.is_file()
    failure = None if running or code == "0" else failure_kind(worker["harness"], text)
    return {"running": running, "exit": code, "log_size": len(text), "failure": failure, "tail": text[-600:],
            "never_started": never_started}


def worker_permission(camp: pm.Campaign, harness: str) -> str | None:
    """What a worker of this harness may do, or None to leave it to the settings of the harness.

    A wide value here needs the recorded `policy set` of the person."""
    recorded = next((e["worker_permission"] for e in reversed(camp.events())
                     if e.get("event") == "policy-set" and e.get("worker_permission")), None)
    if recorded in PERMISSIONS[harness]:
        return recorded
    chosen = ((camp.decl.get("watch") or {}).get("worker") or {}).get("permission")
    if chosen:
        if chosen not in PERMISSIONS[harness]:
            raise pm.Usage(f"watch.worker.permission {chosen!r} is not one of {', '.join(PERMISSIONS[harness])}")
        if chosen in WIDE_PERMISSIONS:
            raise pm.Usage(f"watch.worker.permission {chosen!r} needs `policy set --worker-permission` with --ref")
        return chosen
    return None


def writable_folders(camp: pm.Campaign) -> list[str]:
    """What a sandboxed worker must be able to write besides its working folder, git metadata included."""
    folders = [str(camp.base.resolve()), str(camp.root.resolve())]
    for option in ("--git-dir", "--git-common-dir"):
        code, path = pm.git(camp.root, "rev-parse", "--path-format=absolute", option)
        if code == 0 and path:
            folders.append(path)
    return list(dict.fromkeys(folders))


def worker_command(camp: pm.Campaign, harness: str, prompt: str) -> list[str]:
    chosen = (camp.decl.get("watch") or {}).get("worker") or {}
    model, effort = chosen.get("model"), chosen.get("effort")
    permission = worker_permission(camp, harness)
    if harness == "codex":
        command = ["codex", "exec", "--json"]
        command += ["-m", model] if model else []
        command += ["-c", f"model_reasoning_effort={effort}"] if effort else []
        command += ["--sandbox", permission] if permission else []
        if permission in (None, "workspace-write"):      # a project without settings gets the same folders
            command += [word for folder in writable_folders(camp) for word in ("--add-dir", folder)]
        return [*command, prompt]
    command = [harness, "-p", prompt]
    command += ["--model", model] if model else []
    if harness == "claude":
        command += ["--output-format", "stream-json", "--verbose"]
        command += ["--effort", effort] if effort else []
        command += ["--permission-mode", permission] if permission else []
    return command


def worker_prompt(camp: pm.Campaign, item: dict, previous: str | None, attempts: dict) -> str:
    lines = [
        "너는 멈춘 캠페인의 할 일 하나를 이어받은 재개 작업자다. 이 글이 네가 받는 지시의 전부다.",
        opening({"campaign": {key: camp.decl.get(key) for key in ("id", "plan_ref")}}),
        "",
        f"- 캠페인 폴더: {camp.base}",
        f"- 실행기: {camp.pm}",
        f"- 할 일: {item['text']}",
        f"- 명령: {item['command']}",
    ]
    if item.get("cell"):
        lines.append(f"- 먼저 읽을 것: {camp.dir / 'cells' / item['cell'] / 'cell.md'}")
    for phase, attempt in attempts.items():
        lines.append(f"- {phase} 단계는 `phase close ... --attempt {attempt}`로 닫는다")
    lines += [
        "",
        "규칙",
        "- 이 할 일 하나만 한다. 단계, gate, 마지막 검증, 실패 원인 가르기 가운데 어느 것이든 끝까지 한다.",
        f"- 단계 항목은 {pm.DO_THE_WORK} `phase close`부터 부르지 않는다.",
        "- gate의 재사용·덮임·재실행 거절과 cell 종류의 규칙을 그대로 따른다. 강제 재실행을 하지 않는다.",
        "- 통과한 단계를 다시 하지 않는다. 푸시하지 않는다.",
        "- 검토 항목은 대화 이력이 없는 새 맥락 검토로 수행한다.",
        "- 사용자 결정이 필요하면 실제 물음을 `hitl open`으로 직접 남긴다. BLOCKED라고 적는 것은 아무것도 바꾸지 않는다.",
        "- 긴 대기는 sleep으로 하지 않고 `watch wait`로 등록한다.",
    ]
    if previous:
        lines += ["", "직전 시도는 새 산출물 없이 끝났다. 같은 방법을 되풀이하지 않는다. 직전 출력의 끝:", previous]
    return "\n".join(lines) + "\n"


def start_worker(camp: pm.Campaign, worker: dict) -> str | None:
    """Launch the worker as its own user unit; returns an error text when it could not start."""
    if not shutil.which("systemd-run"):
        return "systemd-run is missing"
    command = worker_command(camp, worker["harness"], worker["prompt"])
    script = f'{shlex.join(command)} </dev/null >"$0" 2>&1; echo $? >"$1"'
    args = ["systemd-run", "--user", "--collect", f"--unit={worker['unit']}", f"--working-directory={pm.REPO}",
            "--setenv=PM_WORKER=1", f"--setenv=PM_INSTANCE={camp.dir.name}", f"--setenv=PM_CAMPAIGNS_DIR={camp.base}",
            f"--setenv=PM_PROJECT_ROOT={pm.REPO}", f"--setenv=PM_EXECUTOR=pm-watch/{worker['harness']}"]
    args += [f"--setenv={name}={os.environ[name]}"
             for name in ("PATH", "HOME", "CODEX_HOME", "CLAUDE_CONFIG_DIR") if os.environ.get(name)]
    args += ["/bin/sh", "-c", script, str(camp.dir / worker["log"]), str(camp.dir / worker["exit"])]
    (camp.dir / "logs").mkdir(exist_ok=True)
    done = subprocess.run(args, capture_output=True, text=True, timeout=CALL_TIMEOUT_S, check=False)
    return None if done.returncode == 0 else f"systemd-run exit {done.returncode}: {done.stderr.strip()}"


def notify(instance: Path, text: str) -> bool:
    """Tell the person: a Windows toast from WSL, else notify-send. The result goes to the ledger."""
    if shutil.which("powershell.exe"):
        quoted = text.replace("'", "''")
        script = ("Add-Type -AssemblyName System.Windows.Forms; $n = New-Object System.Windows.Forms.NotifyIcon; "
                  "$n.Icon = [System.Drawing.SystemIcons]::Information; $n.Visible = $true; "
                  f"$n.ShowBalloonTip(10000, 'progress-monitor', '{quoted}', 'Info'); Start-Sleep -Seconds 5")
        command = ["powershell.exe", "-NoProfile", "-Command", script]
    elif shutil.which("notify-send"):
        command = ["notify-send", "progress-monitor", text]
    else:
        ledger(instance, {"notify": text, "sent": False, "error": "no notifier"})
        return False
    try:
        done = subprocess.run(command, capture_output=True, text=True, timeout=CALL_TIMEOUT_S, check=False)
    except (OSError, subprocess.TimeoutExpired) as exc:
        ledger(instance, {"notify": text, "sent": False, "error": str(exc)})
        return False
    ledger(instance, {"notify": text, "sent": done.returncode == 0})
    return done.returncode == 0


def note_notice(state: dict, text: str, sent: bool) -> None:
    """Keep a notification that did not go out, so the next tick sends it again."""
    others = [kept for kept in state["notices"] if kept != text]
    state["notices"] = others if sent else [*others, text][-10:]


# Snapshot and verdict

def identity(item: dict) -> str:
    """The thing a resume ladder counts; it stays the same while the kind of work on it changes."""
    if item["kind"].startswith("phase-"):
        return f"phase:{item['cell']}/{item['phase']}"
    if item["kind"].startswith("gate-"):
        return f"gate:{item['group']}"
    return "final" if item["kind"] == "final" else f"cell:{item['cell']}"


def gather(camp: pm.Campaign, state: dict, moment: str) -> dict:
    bound = state["bound"]
    message = state["message"]
    session = None
    if bound:
        session = read_session(bound["harness"], bound.get("transcript"), message["tick"] if message else None,
                               tuple(old["tick"] for old in state["earlier"]))
        session.update(harness=bound["harness"], alive=session_alive(bound))
    limits, tracked = config(camp), {}
    if session:
        session["running"], tracked = running_subagents(bound, session["alive"], state["subagents"], moment, limits)
    items = [{**{k: item.get(k) for k in ("kind", "text", "command", "cell", "phase", "group")},
              "identity": identity(item)} for item in pm.actionable(camp)]
    return {
        "now": moment,
        "campaign": {key: camp.decl.get(key) for key in ("id", "plan_ref")},
        "config": limits,
        "subagents": tracked,
        "items": items,
        "waiting": [{**{k: h.get(k) for k in ("cell", "group", "final", "question")}, "id": h["id"],
                     "kind": h.get("kind")}
                    for h in camp.hitls() if h["answer"] is None],
        "signature": weak_signature(camp),
        "tokens": strong_tokens(camp),
        "brief_events": sum(1 for e in camp.events() if e.get("event") in BRIEF_EVENTS),
        "session": session,
        "listener": bool(pm.record_alive(state["listener"])),
        "live": [f"gate {name}" for name in live_gates(camp, moment)]
        + [f"wait: {w['reason']}" for w in live_waits(state, moment)],
        "worker": probe_worker(camp, state["worker"]) if state["worker"] else None,
    }


def channel_of(state: dict, snap: dict) -> str | None:
    """How a message can reach the bound chat now, or None."""
    session = snap["session"]
    if not session or session["alive"] is False:
        return None
    if session["turn"] == "open":
        return "hook" if session["harness"] in ("codex", "claude") else None
    if session["harness"] == "codex":
        return "queue"
    return "listen" if snap["listener"] else None


def opening(snap: dict) -> str:
    """Whose work this is: the plan the person approved, said without speaking as the person."""
    campaign = snap["campaign"]
    return (f"사용자가 캠페인 {campaign['id']}을 열 때 승인한 계획({campaign['plan_ref']})의 남은 일을 잇는 자동 점검이다. "
            "그 범위를 넓히거나 새로 승인하지 않는다.")


def compose(state: dict, snap: dict, tick: int, resume: bool, channel: str, worker: bool) -> str:
    waiting = ", ".join(f"{h['id']}({h['kind']}) {h['question']}" for h in snap["waiting"]) or "없음"
    changes = ", ".join(state["changes"]) or "변화 없음"
    lines = [
        f"[{MARK} #{tick}] {opening(snap)}",
        f"상태: {state['state']} ({state['reason']})",
        f"마지막 진척: {state['progress_at'] or '확인된 산출물 없음'}",
        f"직전 브리핑 뒤 변화: {changes}",
        f"기다리는 결정: {waiting}",
        f"다음 일: {snap['items'][0]['text'] if snap['items'] else '없음'}",
        "지시: 변화가 없어도 위 상태를 채팅에 브리핑으로 남긴다. 상태 값을 바꿔 쓰지 않는다.",
    ]
    if state["state"] == "user-stopped":
        lines.append("사용자가 멈춘 상태다. 현황만 보고한다. 캠페인 파일과 대상을 고치지 않고 어떤 일도 시작하지 않는다.")
    elif worker:
        lines.append("백그라운드 작업자가 도는 중이다. 캠페인 파일과 대상을 고치지 말고 현황만 전한다.")
    elif state["nudge"] and channel != "hook":
        lines.append("서브에이전트가 산출물 없이 돌고 있다. 지금 방법을 멈추게 하고 다른 방법을 고른다. "
                     "살아 있는 작업을 기다리는 중이면 `watch wait`로 등록한다.")
    elif resume:
        lines.append(f"그 뒤 `watch claim {tick}`을 부르고 성공했을 때만 일을 이어 간다. 거절되면 고치지 않는다.")
        lines.append("성공하면 한 항목에서 끝내지 않는다. `status`의 actionable이 비거나 사람의 결정만 남을 때까지 "
                     "항목을 차례로 이어 가고, 단계·수행자 규칙은 그대로 따른다. 오래 기다릴 일은 턴을 끝내기 전에 "
                     "`watch wait`로 등록한다.")
    elif channel == "hook" and snap["items"]:          # only a turn already running is already the writer
        lines.append("브리핑한 뒤 하던 일을 계속한다.")
    else:
        lines.append("현황만 보고한다. 이 메시지로는 일을 시작하지 않는다.")
    if snap["session"] and snap["session"]["harness"] != "codex":
        lines.insert(1, RELISTEN)
    return "\n".join(lines)


def counted_seconds(state: dict, snap: dict) -> float:
    """Seconds since the last tick that clocks may count; a gap (the machine slept) counts as none."""
    elapsed = seconds_between(state["last_tick"], snap["now"])
    return 0.0 if elapsed > 2 * snap["config"]["tick_s"] else elapsed


def account_progress(state: dict, snap: dict) -> tuple[bool, bool]:
    """Record new artifacts and idle time; returns (anything new, anything strong)."""
    moment = snap["now"]
    elapsed = seconds_between(state["last_tick"], moment)
    weak = [] if state["signature"] is None else [
        path for path, mark in snap["signature"].items() if state["signature"].get(path) != mark]
    seen = state["seen"]
    strong = [] if seen is None else [token for token in snap["tokens"] if token not in seen]
    if state["had_work"] and not (weak or strong) and state["state"] not in QUIET_STATES:
        state["metrics"]["idle_seconds"] += counted_seconds(state, snap)
    state["signature"] = snap["signature"]
    state["seen"] = sorted(set(seen or []) | set(snap["tokens"]))
    state["baseline"] = state["baseline"] or moment
    if state["events_seen"] is None:
        state["events_seen"] = snap["brief_events"]
    artifact = bool(weak or strong)
    if artifact:
        state["progress_at"] = moment
        state["changes"] = (state["changes"] + strong + [f"파일 {Path(path).name}" for path in weak])[-20:]
        state["executor"] = state["nudge"] = None
        if not state["worker"]:          # the chat's or a person's work: the chat may be woken again
            for entry in state["ladder"].values():
                entry["chat_failed"] = False
        if state["stalled_since"]:
            state["metrics"]["recoveries"] += 1
            state["metrics"]["recovery_seconds"] += seconds_between(state["stalled_since"], moment)
            state["stalled_since"] = None
    if strong:
        state["strong_at"] = moment
        if not state["worker"]:          # the chat or a person delivers again
            state["dry"] = []
    if elapsed > 2 * snap["config"]["tick_s"]:
        state["changes"] = [*state["changes"], f"점검 공백 {int(elapsed // 60)}분"][-20:]
    return artifact, bool(strong)


def delivered(state: dict, snap: dict, message: dict, actions: list) -> None:
    bound = state["bound"]
    state["last_delivery"] = {"tick": message["tick"], "utc": snap["now"], "channel": message["channel"],
                              "harness": bound["harness"], "session": bound["session"]}
    actions.append({"type": "delivered", "tick": message["tick"], "channel": message["channel"]})


def settle_message(state: dict, snap: dict, actions: list) -> None:
    message, session = state["message"], snap["session"]
    answered = session["answered"] if session else []
    for old in [m for m in state["earlier"] if m["tick"] in answered]:
        delivered(state, snap, old, actions)
        state["earlier"].remove(old)
    if not message:
        return
    age = seconds_between(message["created"], snap["now"])
    lost_after = max(3 * (snap["config"]["period_s"] or 0), 3600)
    if session and session["delivered"]:
        delivered(state, snap, message, actions)
        state["message"] = None
    elif age >= lost_after or (message["channel"] != "queue" and (not session or session["alive"] is False)):
        actions.append({"type": "message-dropped", "tick": message["tick"], "channel": message["channel"]})
        state["message"] = None


def ladder_entry(state: dict, key: str) -> dict:
    return state["ladder"].setdefault(key, {"chat_failed": False, "noop": 0, "tries": 0, "previous": None})


def back_off(state: dict, moment: str, failure: dict, actions: list) -> None:
    previous = state["executor"]
    count = previous["failures"] + 1 if previous else 1
    minutes = BACKOFF_MINUTES[min(count, len(BACKOFF_MINUTES)) - 1]
    retry = None if failure["kind"] in ("auth", "config") else \
        pm.stamp(pm.parse_time(moment) + timedelta(minutes=minutes))
    state["executor"] = {"kind": failure["kind"], "failures": count, "retry_at": retry, "detail": failure["detail"]}
    if not previous:
        actions.append({"type": "notify", "text": f"실행자를 쓸 수 없다({failure['kind']}): {failure['detail'][:120]}"})


def delegated(session: dict | None) -> bool:
    """True while subagents of the chat run, whatever its own turn says."""
    return bool(session) and session["alive"] is not False and bool(session["running"])


def chat_working(session: dict | None) -> bool:
    return delegated(session) or bool(session) and session["alive"] is not False and session["turn"] == "open"


def claimed_turn_open(state: dict, session: dict | None) -> bool:
    """True while the chat that claimed the running attempt is still at work."""
    attempt, writer = state["attempt"], state["writer"]
    return bool(attempt and writer) and writer["tick"] == attempt["tick"] and chat_working(session)


def left_waiting(state: dict, snap: dict, key: str) -> bool:
    """True when a chat ended its turn on registered live work; the same item may do so CHAT_LIMIT times."""
    if not snap["live"]:
        return False
    entry = ladder_entry(state, key)
    entry["chat_waits"] = entry.get("chat_waits", 0) + 1
    return entry["chat_waits"] <= CHAT_LIMIT


def close_chat(state: dict) -> None:
    """Count how a chat resume ended: without strong progress it is held against the item and the chat."""
    chat, state["chat"] = state["chat"], None
    key = chat["identity"]
    if chat["strong"]:
        state["ladder"].pop(key, None)
        state["dry"] = []
        return
    entry = ladder_entry(state, key)
    entry["chat_dry"] = entry.get("chat_dry", 0) + 1
    if key not in state["dry"]:
        state["dry"].append(key)


def settle_chat(state: dict, snap: dict, strong: bool) -> None:
    """Follow a chat resume to the end of its turn; weak artifacts on the way do not end the account."""
    chat, session = state["chat"], snap["session"]
    if not chat:
        return
    chat["strong"] = chat["strong"] or strong
    if not session or session["alive"] is False or session["turn"] == "interrupted":
        state["chat"] = None          # a closed or stopped window says nothing about the work
        return
    delivered = (state["last_delivery"] or {}).get("tick") == chat["tick"]
    if delegated(session):
        return
    over = (chat["claimed"] or delivered) and session["turn"] == "idle"
    period = snap["config"]["period_s"] or snap["config"]["stall_s"]
    working = chat["claimed"] and session["turn"] == "open"
    if over and not chat["strong"] and left_waiting(state, snap, chat["identity"]):
        state["chat"] = None
        if state["attempt"] and state["attempt"]["tick"] == chat["tick"]:
            state["attempt"] = None
    elif over or (not working and seconds_between(chat["at"], snap["now"]) >= period):
        close_chat(state)


def judge_attempt(state: dict, snap: dict, artifact: bool, strong: bool, actions: list) -> bool:
    """Close or keep the running resume attempt; True when work resumed after a request."""
    attempt, moment, limits = state["attempt"], snap["now"], snap["config"]
    session = snap["session"]
    if attempt and attempt["rung"] == "worker" and not state["worker"]:
        state["attempt"] = attempt = None           # the tick that asked for it ended before the worker started
    if attempt and attempt["rung"] == "chat":
        period = limits["period_s"] or limits["stall_s"]
        gone = not session or session["alive"] is False or session["turn"] == "interrupted"
        if artifact:
            if strong:
                state["ladder"].pop(attempt["identity"], None)
            state["attempt"] = None
            return True
        delivered = (state["last_delivery"] or {}).get("tick") == attempt["tick"]
        answered = delivered and session is not None and session["turn"] == "idle"          # it ended with nothing
        late = seconds_between(attempt["at"], moment) >= period
        busy = claimed_turn_open(state, session) or delegated(session)
        if gone or (not busy and (answered or late)):
            ladder_entry(state, attempt["identity"])["chat_failed"] = True
            state["attempt"] = None
        return False
    worker, probe = state["worker"], snap["worker"]
    if not worker:
        return False
    if probe["never_started"]:
        state["worker"] = state["attempt"] = None
        state["metrics"]["worker_runs"] -= 1
        back_off(state, moment, {"kind": "transient", "detail": f"{worker['unit']} never started"}, actions)
        return False
    worker["intent"] = False
    resumed = artifact and not worker["produced"]
    worker["produced"] = worker["produced"] or artifact
    worker["strong"] = worker["strong"] or strong
    if worker["produced"]:
        state["attempt"] = None          # the request is answered; the worker keeps the campaign until it ends
    elapsed = counted_seconds(state, snap)
    if probe["running"]:
        if probe["log_size"] != worker["log_size"] or artifact:
            worker.update(log_size=probe["log_size"], silent_s=0.0)
        elif not snap["live"]:
            worker["silent_s"] += elapsed
        if not snap["live"]:
            worker["active_s"] += elapsed
        over = worker["active_s"] >= limits["budget_s"] or worker["silent_s"] >= limits["stall_s"]
        if over or worker["stopping"]:
            worker["stopping"] = True        # it keeps the campaign until the unit is confirmed gone
            actions.append({"type": "stop-worker", "unit": worker["unit"]})
        return resumed
    state["worker"] = state["attempt"] = state["writer"] = state["idle"] = None          # it worked until now
    key = worker["identity"]
    if worker["strong"]:
        state["ladder"].pop(key, None)
        state["executor"] = None
    elif probe["failure"]:
        back_off(state, moment, probe["failure"], actions)
    else:
        state["executor"] = None
        if any(item["identity"] == key for item in snap["items"]):
            entry = ladder_entry(state, key)
            noop = 0 if worker["produced"] else entry["noop"] + 1
            entry.update(chat_failed=True, noop=noop, tries=entry["tries"] + 1, previous=probe["tail"])
            state["metrics"]["worker_no_output"] += 0 if worker["produced"] else 1
        else:
            state["ladder"].pop(key, None)
    return resumed


def stopped_by_user(state: dict, session: dict | None) -> bool:
    """An interrupt in a live chat that neither a person's later input nor `watch resume` has lifted."""
    return bool(session) and session["alive"] is not False and session["stopped"] \
        and session["interrupts"] > state["resumed_interrupts"]


def quiet_since(state: dict, moment: str, progress: str | None, *floors: str | None) -> float:
    anchor = progress or state["baseline"]
    for floor in (state["floor"], *floors):
        if floor and seconds_between(anchor, floor) > 0:
            anchor = floor
    return seconds_between(anchor, moment)


def classify(state: dict, snap: dict, resumed: bool) -> tuple[str, str]:
    """The one state word of this tick and why; only artifacts ever give a progress word."""
    moment, limits, session = snap["now"], snap["config"], snap["session"]
    executor = state["executor"]
    stall_minutes = int(limits["stall_s"] // 60)
    present = bool(session) and session["alive"] is not False
    if state["paused"]:
        return "user-stopped", f"watch pause: {state['paused']['reason']}"
    if stopped_by_user(state, session):
        return "user-stopped", "마지막 턴이 중단됐고 그 뒤 사용자의 입력이 없다"
    if executor and (executor["retry_at"] is None or seconds_between(moment, executor["retry_at"]) > 0):
        return "executor-down", f"{executor['kind']} 실패 {executor['failures']}회, 다음 시도 " \
                                f"{executor['retry_at'] or '없음(사람이 고쳐야 한다)'}"
    if snap["live"]:
        return "waiting-live", ", ".join(snap["live"])
    if not snap["items"] and not state["worker"]:
        if snap["waiting"]:
            return "waiting-human", f"결정 {len(snap['waiting'])}건을 기다린다"
        return "complete", "남은 할 일이 없다"
    if resumed:
        return "resumed", "재개 요청 뒤에 새 산출물이 생겼다"
    long_claim = claimed_turn_open(state, session) \
        and seconds_between(state["attempt"]["at"], moment) >= (limits["period_s"] or limits["stall_s"])
    if (state["attempt"] and not long_claim) or (state["worker"] and not state["worker"]["produced"]):
        return "resume-requested", "재개를 요청했고 새 산출물은 아직 없다"
    silent = seconds_between((state["transcript"] or {}).get("grown_at"), moment)
    if present and session["turn"] == "open" and silent >= limits["stall_s"]:
        return "turn-silent", f"채팅의 턴이 열린 채 {stall_minutes}분 넘게 기록이 늘지 않았다"
    if state["idle"] and seconds_between(state["idle"]["since"], moment) >= IDLE_SLACK * limits["tick_s"]:
        return "stalled", "아무도 일하고 있지 않다(채팅의 턴이 끝났거나 창이 없고, 작업자와 살아 있는 대기가 없다)"
    if quiet_since(state, moment, state["progress_at"]) >= limits["stall_s"]:
        return "stalled", f"{stall_minutes}분 넘게 새 산출물이 없다"
    if quiet_since(state, moment, state["strong_at"], state["attempt_floor"]) >= limits["budget_s"]:
        return "stalled", "단계 예산 동안 통과한 단계·검사·커밋이 없다"
    if state["progress_at"] and seconds_between(state["progress_at"], moment) < limits["stall_s"]:
        return "progressing", "정체 기준 안에 산출물이 바뀌었다"
    return "unproven", "아직 확인된 산출물이 없다"


def track_idle(state: dict, snap: dict) -> None:
    """Since when nobody has been working; a turn, a worker, a wait, a stop or a person's input restarts it."""
    session = snap["session"]
    in_turn = bool(session) and session["alive"] is not False and session["turn"] in ("open", "unknown")
    working = in_turn or delegated(session) or state["worker"] or snap["live"] or state["paused"] or stopped_by_user(state, session)
    inputs = session["inputs"] if session else 0
    if working or not snap["items"]:
        state["idle"] = None
    elif not state["idle"] or state["idle"]["inputs"] != inputs:
        state["idle"] = {"since": snap["now"], "inputs": inputs}


def watch_live_chat(state: dict, snap: dict, actions: list) -> None:
    """A chat that keeps talking without artifacts is told once to change course, then the person is told."""
    moment, limits, session = snap["now"], snap["config"], snap["session"]
    blocked = [name for name, seen in state["subagents"].items() if seen["blocked"]]
    told, state["notified"]["blocked"] = state["notified"].get("blocked", []), blocked
    if set(blocked) - set(told):
        actions.append({"type": "notify", "text": f"서브에이전트의 도구 호출이 {int(limits['stall_s'] // 60)}분 넘게 "
                                                  "결과가 없다. 권한 확인을 기다리는지 채팅창을 확인한다"})
    if blocked or not chat_working(session) or state["state"] in ("waiting-live", "user-stopped", "waiting-human", "complete"):
        state["nudge"] = None
        return
    nudge = state["nudge"]
    if nudge:
        if not nudge["notified"] and seconds_between(nudge["since"], moment) >= limits["stall_s"]:
            nudge["notified"] = True
            actions.append({"type": "notify", "text": "채팅의 턴이 산출물 없이 계속 돈다. 채팅창을 확인한다"})
    elif state["state"] == "stalled" and quiet_since(state, moment, state["progress_at"]) >= limits["stall_s"]:
        state["nudge"] = {"since": moment, "injected": None, "notified": False}


def open_hang(item: dict, waiting: list[dict]) -> str | None:
    """The id of the unanswered `hang` decision that covers this item."""
    for hitl in waiting:
        if hitl["kind"] != "hang":
            continue
        if item["kind"] == "final":
            same = bool(hitl["final"])
        elif item["kind"].startswith("gate-"):
            same = hitl["group"] == item["group"]
        else:
            same = hitl["cell"] == item["cell"]
        if same:
            return hitl["id"]
    return None


def spent(entry: dict) -> bool:
    return entry["noop"] >= NOOP_LIMIT or entry["tries"] >= TRY_LIMIT


def reconcile_hangs(state: dict, snap: dict, actions: list) -> list[dict]:
    """Ask a person about items out of attempts until the decision really exists; return the items left to resume."""
    free = []
    for item in snap["items"]:
        key = item["identity"]
        entry = state["ladder"].get(key)
        hang = open_hang(item, snap["waiting"])
        if entry and hang:
            entry["hitl"] = hang
        elif entry and entry.get("hitl"):
            del state["ladder"][key]          # answered: the item starts over
            entry = None
        if hang:
            continue
        if entry and spent(entry):
            actions.append({"type": "hitl", "item": item, "tries": entry["tries"]})
        else:
            free.append(item)
    return free


def plan_resume(state: dict, snap: dict, tick: int, actions: list) -> bool:
    """Start the next rung of the ladder when a single writer is free; True when a chat message was made."""
    moment, session = snap["now"], snap["session"]
    free = reconcile_hangs(state, snap, actions)
    retry_due = bool(state["executor"]) and state["state"] in ("stalled", "unproven", "progressing")
    busy = state["attempt"] or state["worker"] or state["writer"]
    if busy or chat_working(session) or not (state["state"] == "stalled" or retry_due):
        return False
    if not free:
        return False
    item = free[0]
    key = item["identity"]
    entry = ladder_entry(state, key)
    channel = channel_of(state, snap)
    pending = state["message"] and state["message"]["channel"] == "queue"
    if channel and pending and not entry["chat_failed"] \
            and seconds_between(state["message"]["created"], moment) < 2 * snap["config"]["tick_s"]:
        return False          # the chat is about to run a queued message
    state["state"], state["reason"] = "resume-requested", "재개를 요청했고 새 산출물은 아직 없다"
    state["attempt_floor"] = moment          # each attempt gets its own full budget window
    wake = not entry["chat_failed"] and entry.get("chat_dry", 0) < CHAT_LIMIT and len(state["dry"]) < DRY_ITEMS
    if channel and wake and not pending:
        if state["chat"]:
            close_chat(state)
        state["attempt"] = {"rung": "chat", "identity": key, "tick": tick, "at": moment}
        state["chat"] = {"identity": key, "tick": tick, "at": moment, "claimed": False, "strong": False}
        return True
    harness = session["harness"] if session else None
    actions.append({"type": "start-worker", "identity": key, "item": item, "previous": entry["previous"],
                    "harness": harness, "tick": tick})
    state["attempt"] = {"rung": "worker", "identity": key, "tick": tick, "at": moment}
    return False


def plan_message(state: dict, snap: dict, tick: int, resume: bool, actions: list) -> None:
    moment, limits = snap["now"], snap["config"]
    channel = channel_of(state, snap)
    report_only = state["state"] == "user-stopped"
    message = state["message"]
    if message and report_only and not message["report_only"] and message["channel"] != "queue":
        actions.append({"type": "message-dropped", "tick": message["tick"], "channel": message["channel"]})
        state["message"] = message = None          # it told the chat to go on
    period = limits["period_s"]
    due = (period is not None and seconds_between(state["brief_at"] or state["baseline"], moment) >= period) \
        or (limits["on_phase"] and snap["brief_events"] > state["events_seen"])
    nudge = state["nudge"]
    nudged = bool(nudge) and not nudge["injected"] and channel != "hook" and delegated(snap["session"])
    due = due or nudged
    if channel is None:
        return
    if message and message["status"] != "handed":
        moved = message["channel"] == "hook" and channel != "hook"
        replace = message["channel"] == "listen" and (due or resume)
        if not (moved or replace):
            return
        resume = resume or message["kind"] == "resume"
    elif not (due or resume):
        return
    if nudged:
        nudge["injected"] = moment
    old = state["message"]
    if old and old["status"] == "handed":          # it may still be answered: keep looking for it
        state["earlier"] = [*state["earlier"], {"tick": old["tick"], "channel": old["channel"]}][-5:]
    kind = "resume" if resume and not report_only else "brief"
    worker = bool(state["worker"]) or any(a["type"] == "start-worker" for a in actions)
    text = compose(state, snap, tick, kind == "resume", channel, worker)
    state["message"] = {"tick": tick, "kind": kind, "channel": channel, "created": moment, "text": text,
                        "status": "pending", "injected": None, "report_only": report_only}
    undo = {key: state[key] for key in ("brief_at", "events_seen", "changes")}
    state.update(brief_at=moment, events_seen=snap["brief_events"], changes=[])
    actions.append({"type": channel, "tick": tick, "kind": kind, "text": text, "undo": undo,
                    "report_only": report_only})


def decide(prior: dict, snap: dict) -> tuple[dict, list[dict]]:
    """The next watch state and the actions of one tick, from the prior state and a snapshot."""
    state = copy.deepcopy(prior)
    moment, session = snap["now"], snap["session"]
    state["subagents"] = snap["subagents"]
    actions: list[dict] = [{"type": "notify", "text": text} for text in state["notices"]]
    tick = state["tick"] + 1
    artifact, strong = account_progress(state, snap)
    if session and (state["transcript"] or {}).get("size") != session["size"]:
        state["transcript"] = {"size": session["size"], "grown_at": moment}
    settle_message(state, snap, actions)
    writer = state["writer"]
    if writer:
        gone = not session or session["alive"] is False \
            or (session["turn"] in ("idle", "interrupted") and not delegated(session))
        # a turn that cannot be read (agy): the claim ends after stall_minutes without any artifact
        since = state["progress_at"] if state["progress_at"] \
            and seconds_between(writer["since"], state["progress_at"]) > 0 else writer["since"]
        unseen = session and session["turn"] == "unknown" \
            and seconds_between(since, moment) >= snap["config"]["stall_s"]
        if gone or unseen:
            state["writer"] = None
    settle_chat(state, snap, strong and not state["worker"])
    resumed = judge_attempt(state, snap, artifact, strong, actions)
    known = {item["identity"] for item in snap["items"]}
    active = (state["attempt"] or state["worker"] or {}).get("identity")
    state["ladder"] = {k: v for k, v in state["ladder"].items() if k in known or k == active}
    track_idle(state, snap)
    state["state"], state["reason"] = classify(state, snap, resumed)
    if state["state"] == "user-stopped" and state["attempt"] and state["attempt"]["rung"] == "chat":
        state["attempt"] = None
    if state["state"] in ("waiting-live", "user-stopped", "waiting-human"):
        state["floor"] = moment
    if state["state"] == "stalled" and state["stalled_since"] is None:
        state["stalled_since"] = moment
        state["metrics"]["stalls"] += 1
    watch_live_chat(state, snap, actions)
    resume = False
    if state["state"] not in ("user-stopped", "executor-down"):
        resume = plan_resume(state, snap, tick, actions)
    if state["state"] in ("turn-silent", "user-stopped") and not state["paused"]:
        seen = session["interrupts"] if state["state"] == "user-stopped" else (state["transcript"] or {}).get("size")
        mark = f"{state['state']}:{seen}"
        if state["notified"].get("session") != mark:
            state["notified"]["session"] = mark
            actions.append({"type": "notify", "text": f"{state['state']}: {state['reason']}"})
    plan_message(state, snap, tick, resume, actions)
    state.update(tick=tick, last_tick=moment, had_work=bool(snap["items"]), tick_minutes=snap["config"]["tick_s"] / 60)
    return state, actions


# Performing the actions

def queue_message(camp: pm.Campaign, session: str, text: str) -> str | None:
    if not shutil.which("codex"):
        return "codex is missing"
    done = subprocess.run(["codex", "queue", "--thread", session, "--message", text], capture_output=True,
                          text=True, timeout=CALL_TIMEOUT_S, check=False, cwd=str(camp.root))
    return None if done.returncode == 0 else f"codex queue exit {done.returncode}: {done.stderr.strip()}"


def hand_over(camp: pm.Campaign, item: dict, tries: int) -> str | None:
    """Open the human decision for an item the workers could not move."""
    where = {"cell": None, "group": None, "final": False}
    if item["kind"] == "final":
        where["final"] = True
    elif item["kind"].startswith("gate-"):
        where["group"] = item["group"]
    else:
        where["cell"] = item["cell"]
    question = f"자동 재개 {tries}회가 강한 진척 없이 끝났다: {item['text']}. 어떻게 할 것인가?"
    try:
        pm.cmd_hitl_open(camp, argparse.Namespace(kind="hang", question=question, **where))
    except pm.Refused as exc:
        return str(exc)
    return None


def prepare_worker(camp: pm.Campaign, state: dict, action: dict) -> dict:
    item = action["item"]
    harness = ((camp.decl.get("watch") or {}).get("worker") or {}).get("harness") or action["harness"]
    if harness not in HARNESSES:
        raise pm.Usage("watch.worker.harness must be set when no chat session is bound")
    worker_permission(camp, harness)          # a refused permission must stop the launch before any record
    attempts = {}
    if item.get("phase"):
        data = camp.phase(item["cell"], item["phase"])
        attempts[item["phase"]] = data["attempt"]
    n = action["tick"]
    return {"unit": f"pm-worker-{unit_slug(camp)}-{n}", "identity": action["identity"], "harness": harness,
            "log": f"logs/worker-{n}.log", "exit": f"logs/worker-{n}.exit", "started": state["last_tick"],
            "active_s": 0.0, "silent_s": 0.0, "log_size": 0, "produced": False, "strong": False, "stopping": False,
            "intent": True, "prompt": worker_prompt(camp, item, action["previous"], attempts)}


def closed_meanwhile(camp: pm.Campaign, state: dict) -> bool:
    """True when the campaign or the watcher was paused or closed since the tick decided. The lock is held."""
    import pm_multi

    return (
        bool(state["paused"])
        or camp.dir.name not in pm_multi.active_instances(camp.base)
        or skip_reason(camp) is not None
    )


def tell(camp: pm.Campaign, text: str) -> None:
    sent = notify(camp.dir, text)
    with editing(camp) as state:
        note_notice(state, text, sent)


def undo_message(state: dict, action: dict) -> None:
    """A message that did not leave: give back what it consumed, and leave the chat rung for the worker."""
    if state["message"] and state["message"]["tick"] == action["tick"]:
        state["message"] = None
        state.update(action["undo"])
    if state["chat"] and state["chat"]["tick"] == action["tick"]:
        state["chat"] = None
    attempt = state["attempt"]
    if attempt and attempt["rung"] == "chat" and attempt["tick"] == action["tick"]:
        ladder_entry(state, attempt["identity"])["chat_failed"] = True
        state["attempt"] = None


def send(camp: pm.Campaign, action: dict) -> str | None:
    with camp.lock():
        state = load_state(camp)
        stale = closed_meanwhile(camp, state) and not action["report_only"]
        if stale:
            undo_message(state, action)
            save_state(camp, state)
            return None
    if action["type"] == "queue":
        error = queue_message(camp, state["bound"]["session"], action["text"])
    else:
        if action["type"] == "listen":
            pm.write_json(camp.dir / OUTBOX_FILE, {"tick": action["tick"], "message": action["text"]})
        return None
    with editing(camp) as state:
        if error:
            undo_message(state, action)
        elif state["message"] and state["message"]["tick"] == action["tick"]:
            state["message"]["status"] = "queued"
    return error


def launch(camp: pm.Campaign, action: dict) -> str | None:
    """Record the intent, start the worker, record it; stop it again if the campaign closed meanwhile."""
    with camp.lock():
        state = load_state(camp)
        if closed_meanwhile(camp, state):
            state["attempt"] = None
            save_state(camp, state)
            return None
        try:
            worker = prepare_worker(camp, state, action)
        except pm.Usage as exc:
            worker, refused = None, str(exc)
        else:
            state["worker"] = {k: v for k, v in worker.items() if k != "prompt"}
            state["metrics"]["worker_runs"] += 1
            save_state(camp, state)
    if worker is None:
        return launch_failed(camp, "config", refused)
    error = start_worker(camp, worker)          # a timeout here leaves the intent for the next tick to resolve
    if error:
        with editing(camp) as state:
            state["worker"] = None
            state["metrics"]["worker_runs"] -= 1
        return launch_failed(camp, "transient", error)
    with editing(camp) as state:
        current = state["worker"]
        if closed_meanwhile(camp, state):
            error = stop_unit(worker["unit"])
            if error:          # still running: keep it on record, so later ticks stop it and start nothing
                record = current or {k: v for k, v in worker.items() if k != "prompt"}
                state["worker"] = {**record, "intent": False, "stopping": True}
            else:
                state["worker"] = state["attempt"] = None
        elif current and current["unit"] == worker["unit"]:
            current["intent"] = False
    return error


def launch_failed(camp: pm.Campaign, kind: str, error: str) -> str:
    """Record a worker that could not start as an executor failure and tell the person once."""
    notes: list[dict] = []
    with editing(camp) as state:
        state["attempt"] = None
        back_off(state, state["last_tick"], {"kind": kind, "detail": error}, notes)
    for note in notes:
        tell(camp, note["text"])
    return error


def perform(camp: pm.Campaign, action: dict) -> str | None:
    kind = action["type"]
    if kind in ("queue", "listen", "hook"):
        return send(camp, action)
    if kind == "start-worker":
        return launch(camp, action)
    if kind == "stop-worker":
        error = stop_unit(action["unit"])
        if error:
            with camp.lock():
                state = load_state(camp)
                first = state["notified"].get("stop") != action["unit"]
                state["notified"]["stop"] = action["unit"]
                save_state(camp, state)
            if first:
                tell(camp, f"작업자를 멈추지 못했다: {action['unit']}")
        return error
    if kind == "delivered":
        with camp.lock():
            event = camp.emit("brief", tick=action["tick"], channel=action["channel"])
            monitor = camp.monitor()
            monitor["last_brief_utc"] = event["utc"]
            camp.save_monitor(monitor)
    elif kind == "message-dropped" and action["channel"] == "listen":
        drop_outbox(camp)
    elif kind == "hitl":
        error = hand_over(camp, action["item"], action["tries"])
        if error:
            return error          # no record exists, so the next tick asks again
        tell(camp, f"자동 재개를 멈췄다: {action['item']['text']}")
    elif kind == "notify":
        tell(camp, action["text"])
    return None


def apply(camp: pm.Campaign, actions: list[dict]) -> list[str]:
    """Perform each action on its own, workers last; a failing one does not stop the others."""
    errors = []
    for action in sorted(actions, key=lambda a: a["type"] == "start-worker"):
        try:
            error = perform(camp, action)
        except (OSError, subprocess.TimeoutExpired, pm.Usage, pm.Refused) as exc:
            error = f"{type(exc).__name__}: {exc}"
            if action["type"] == "queue":
                with editing(camp) as state:
                    undo_message(state, action)
        if error:
            errors.append(f"{action['type']}: {error}")
    return errors


def tick_report(state: dict, actions: list[dict], dry_run: bool) -> dict:
    hidden = ("text", "item", "previous", "undo")
    shown = [{k: v for k, v in action.items() if k not in hidden} for action in actions]
    return {"ok": True, "tick": state["tick"], "dry_run": dry_run, "state": state["state"],
            "reason": state["reason"], "progress_at": state["progress_at"], "actions": shown}


def skip_reason(camp: pm.Campaign) -> str | None:
    state = pm.campaign_state(camp.events())
    return None if state == "open" else (state or "not-open")


def run_tick(camp: pm.Campaign, dry_run: bool) -> dict:
    """One check of an open campaign. A tick that cannot take the watch lock leaves a note and ends."""
    skipped = skip_reason(camp)
    if skipped:
        return {"ok": True, "skipped": skipped}
    with (camp.dir / "watch.lock").open("a+") as handle:
        try:
            fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            ledger(camp.dir, {"skipped": "another tick is running"})
            return {"ok": True, "skipped": "lock-busy"}
        with camp.lock():
            moment = pm.stamp()
            prior = load_state(camp)
            if prior["state"] == "complete" and not prior["message"] and not pm.actionable(camp):
                if not dry_run:          # a finished campaign is not a dead watcher
                    prior["last_tick"] = moment
                    save_state(camp, prior)
                return {"ok": True, "skipped": "complete"}
            snap = gather(camp, prior, moment)
            gap = seconds_between(prior["last_tick"], moment)
            state, actions = decide(prior, snap)
            state["waits"] = live_waits(state, moment)
            if dry_run:
                return tick_report(state, actions, True)
            save_state(camp, state)
        errors = apply(camp, actions)
        entry = {"tick": state["tick"], "state": state["state"], "reason": state["reason"],
                 "actions": [a["type"] for a in actions], "errors": errors}
        if gap > 2 * snap["config"]["tick_s"]:
            entry["gap_seconds"] = gap
        ledger(camp.dir, entry)
        report = tick_report(state, actions, False)
        if errors:
            report["errors"] = errors
        return report


# Hooks

def hook_seen(camp: pm.Campaign, name: str, harness: str, session: str) -> None:
    path = camp.dir / HOOK_EVIDENCE_FILE
    data = pm.read_json(path, {})
    data.setdefault(name, {})[f"{harness}:{session}"] = pm.stamp()
    pm.write_json(path, data)


def window_opened(old: dict | None, fresh: dict) -> str | None:
    """When the window process of the bound session started, worked out once per process so a clock change cannot move it.

    Without a process number (a bind inside a sandbox) the time of the window known before stays.
    """
    if old and old["session"] != fresh["session"]:
        old = None
    process = ("pid", "pid_start", "pid_ns")
    if not fresh.get("pid_start"):
        return old.get("opened") if old else None
    if old and old.get("opened") and all(old.get(key) == fresh[key] for key in process):
        return old["opened"]
    return pm.stamp(pm.now() - timedelta(seconds=pm.process_age(fresh["pid_start"])))


def refresh_binding(camp: pm.Campaign, payload: dict) -> None:
    """Keep the session record and process of the bound session current from a hook's input."""
    if not watched(camp):
        return
    state = load_state(camp)
    bound = state["bound"]
    if not bound or bound["session"] != str(payload.get("session_id") or payload.get("conversationId")):
        return
    transcript = payload.get("transcript_path") or payload.get("transcriptPath")
    pid = harness_process(bound["harness"])
    fresh = {**bound, "transcript": transcript or bound.get("transcript")}
    if pid:
        fresh.update(pid=pid, pid_start=pm.process_start(pid), pid_ns=pm.pid_namespace())
        fresh["opened"] = window_opened(bound, fresh)
    if fresh != bound:
        state["bound"] = fresh
        save_state(camp, state)


def live_watcher(camp: pm.Campaign, session: str) -> bool:
    """True when ticks are arriving for this chat session and an executor is usable, so the watcher takes over."""
    if not watched(camp):
        return False
    state = load_state(camp)
    bound, last = state["bound"], state["last_tick"]
    if not bound or bound["session"] != session or state["paused"] or state["executor"] or not last:
        return False
    return seconds_between(last, pm.stamp()) <= 2 * config(camp)["tick_s"]


def stop_hook_holds(camp: pm.Campaign) -> bool:
    """True while the stop hook must stay quiet: live work, a worker, or a person who stopped the chat."""
    moment = pm.stamp()
    if live_gates(camp, moment):
        return True
    if not watched(camp):
        return False
    state = load_state(camp)
    bound, worker = state["bound"], state["worker"]
    session = None
    if bound:
        session = {**read_session(bound["harness"], bound.get("transcript"), None),
                   "alive": session_alive(bound)}
    if state["paused"] or stopped_by_user(state, session):
        return True
    if session and running_subagents(bound, session["alive"], state["subagents"], moment, config(camp))[0]:
        return True
    working = bool(worker) and (worker.get("intent") or probe_worker(camp, worker)["running"])
    return working or bool(live_waits(state, moment))


def post_tool(camp: pm.Campaign, payload: dict) -> str | None:
    """Text to add to a long turn: handover notice, a due briefing, a stall nudge, or that a worker is running."""
    import pm_multi
    if subagent_call(payload, payload["harness"]):
        return None
    session = str(payload.get("session_id") or payload.get("conversationId") or "")
    if pm_multi.is_session_fenced(camp.base, camp.dir.name, payload["harness"], session):
        return f"[{pm.TOOL}] session-fenced: 이 세션의 캠페인 소유권이 종료되었다. 작업을 중단한다."
    notice = pm_multi.handover_notice(camp.base, camp.dir.name, payload["harness"], session)
    if notice:
        return notice
    hook_seen(camp, "post_tool", payload["harness"], session)
    refresh_binding(camp, payload)
    if not watched(camp):
        return None
    state = load_state(camp)
    bound, message, worker, nudge = state["bound"], state["message"], state["worker"], state["nudge"]
    if not bound or bound["session"] != session:
        return None
    texts = []
    if message and message["channel"] == "hook" and not message["injected"]:
        message["injected"] = pm.stamp()
        texts.append(message["text"])
    if nudge and not nudge["injected"]:
        nudge["injected"] = pm.stamp()
        texts.append("[progress-monitor] 산출물 없이 정체다. 지금 방법을 멈추고 다른 방법을 고른다. "
                     "살아 있는 작업을 기다리는 중이면 `watch wait`로 등록한다.")
    if worker and state["notified"].get("worker") != worker["unit"]:
        state["notified"]["worker"] = worker["unit"]
        texts.append(f"[progress-monitor] 백그라운드 작업자({worker['identity']})가 도는 중이다. 같은 항목을 고치지 않는다.")
    if not texts:
        return None
    save_state(camp, state)
    return "\n".join(texts)


# Commands

def cmd_bind(camp: pm.Campaign, args: argparse.Namespace) -> dict:
    import pm_multi
    session = pm_multi.session_from_env(args.harness, args.session)
    _binding, watch_bound = pm_multi.bind_session(
        camp.base,
        camp.dir.name,
        args.harness,
        session,
        pid=args.pid,
        sync_watch=True,
        executor=camp.executor,
        camp=camp,
    )
    return {"ok": True, "bound": watch_bound}


def scheduled(base: Path, executor: str, args: argparse.Namespace) -> dict:
    """`watch tick` and `watch alert` as a timer calls them: a paused or closed campaign is not an error."""
    import pm_multi
    actives = pm_multi.active_instances(base)
    name = args.instance or (actives[0] if len(actives) == 1 else "")
    if args.action == "alert":
        if not name or not pm.NAME.match(name) or not (base / name).is_dir():
            raise pm.Usage("watch alert: no campaign instance to report about")
        return {"ok": notify(base / name, f"감시 점검이 실패했다: {name}"), "alerted": name}
    if not name or name not in actives:
        return {"ok": True, "skipped": "inactive"}
    return run_tick(pm.Campaign(base, executor, instance=name), args.dry_run)


def on_pause(camp: pm.Campaign) -> None:
    """A paused campaign has no worker: stop the unit this watcher started. The campaign lock is held."""
    if not watched(camp):
        return
    state = load_state(camp)
    if state["worker"]:
        error = stop_unit(state["worker"]["unit"])
        if error:
            raise pm.Refused("worker-not-stopped", error=error)
    state.update(worker=None, attempt=None, writer=None, message=None, nudge=None, idle=None, chat=None)
    save_state(camp, state)
    drop_outbox(camp)


def on_resume(camp: pm.Campaign) -> None:
    """Time spent paused is neither a stall nor idle time."""
    if watched(camp):
        state = load_state(camp)
        state.update(floor=pm.stamp(), had_work=False, last_tick=None, idle=None)
        save_state(camp, state)


def needs_listener(state: dict) -> bool:
    """True when the bound chat only hears through `watch listen` and none is waiting."""
    bound = state["bound"]
    return bool(bound) and bound["harness"] != "codex" and not pm.record_alive(state["listener"])


def cmd_claim(camp: pm.Campaign, args: argparse.Namespace) -> dict:
    with camp.lock():
        state = load_state(camp)
        if state["paused"]:
            raise pm.Refused("watch-paused", reason=state["paused"]["reason"])
        bound = state["bound"]
        if bound and stopped_by_user(state, {**read_session(bound["harness"], bound.get("transcript"), None),
                                             "alive": session_alive(bound)}):
            raise pm.Refused("user-stopped", hint="a person's input or `watch resume` lifts it")
        if state["worker"]:
            raise pm.Refused("worker-running", unit=state["worker"]["unit"])
        attempt, limits = state["attempt"], config(camp)
        valid_for = max(limits["period_s"] or 0, limits["stall_s"])
        if not attempt or attempt["rung"] != "chat" or attempt["tick"] != args.tick \
                or seconds_between(attempt["at"], pm.stamp()) >= valid_for:
            raise pm.Refused("claim-expired", tick=args.tick)
        state["writer"] = {"kind": "chat", "tick": args.tick, "since": pm.stamp()}
        if state["chat"] and state["chat"]["tick"] == args.tick:
            state["chat"]["claimed"] = True
        save_state(camp, state)
        unheard = needs_listener(state)
    reply = {"ok": True, "writer": "chat", "tick": args.tick}
    return {**reply, "listen": RELISTEN} if unheard else reply


def cmd_listen(camp: pm.Campaign, args: argparse.Namespace) -> dict:
    """Wait until a message for this session is there, print it and end."""
    pid = os.getpid()
    with camp.lock():
        state = load_state(camp)
        state["listener"] = {"pid": pid, "pid_start": pm.process_start(pid), "pid_ns": pm.pid_namespace()}
        save_state(camp, state)
    outbox = camp.dir / OUTBOX_FILE
    pause = threading.Event()
    waited = 0.0
    while True:
        if outbox.is_file():
            with camp.lock():
                data = pm.read_json(outbox)
                state = load_state(camp)
                message = state["message"]
                outbox.unlink()
                if isinstance(data, dict) and data.get("kind") == "handover-request":
                    return {"ok": True, **data}
                current = message and message["channel"] == "listen" and message["tick"] == data["tick"]
                if current:          # taken, not yet seen in the session: the next due briefing may go out
                    message["status"] = "handed"
                    save_state(camp, state)
            if current:
                return {"ok": True, **data}
        import pm_multi
        closed = skip_reason(camp) if camp.dir.name in pm_multi.active_instances(camp.base) else "inactive"
        if closed or (args.timeout_s is not None and waited >= args.timeout_s):
            return {"ok": True, "message": None, "ended": closed or "timeout"}
        pause.wait(2)
        waited += 2
        camp.reload()


def cmd_wait(camp: pm.Campaign, args: argparse.Namespace) -> dict:
    if pm.parse_time(args.until) is None:
        raise pm.Usage("watch wait --until needs an ISO time with a time zone")
    entry = {"until": args.until, "reason": args.reason, "cell": args.cell, "unit": args.unit, "pid": args.pid,
             "pid_start": pm.process_start(args.pid) if args.pid else None, "pid_ns": pm.pid_namespace()}
    if not wait_alive(entry) or seconds_between(pm.stamp(), args.until) <= 0:
        raise pm.Refused("wait-target-not-live", hint="the process or unit must be running and --until ahead")
    with camp.lock():
        state = load_state(camp)
        state["waits"] = [*live_waits(state, pm.stamp()), entry]
        save_state(camp, state)
    return {"ok": True, "wait": entry}


def cmd_pause_watch(camp: pm.Campaign, args: argparse.Namespace) -> dict:
    with camp.lock():
        state = load_state(camp)
        state["paused"] = {"reason": args.reason, "utc": pm.stamp()}
        if state["message"] and state["message"]["channel"] != "queue":
            state["message"] = None          # a queued one cannot be taken back; its claim is refused
        state.update(attempt=None if state["attempt"] and state["attempt"]["rung"] == "chat" else state["attempt"],
                     writer=None, nudge=None)
        save_state(camp, state)
        drop_outbox(camp)
    ledger(camp.dir, {"watch": "paused", "reason": args.reason})
    return {"ok": True, "watch": "paused"}


def cmd_resume_watch(camp: pm.Campaign, args: argparse.Namespace) -> dict:
    with camp.lock():
        state = load_state(camp)
        bound = state["bound"]
        if bound:
            session = read_session(bound["harness"], bound.get("transcript"), None)
            state["resumed_interrupts"] = session["interrupts"]
        state.update(paused=None, executor=None, ladder={}, floor=pm.stamp(), idle=None, chat=None, dry=[])
        save_state(camp, state)
    ledger(camp.dir, {"watch": "resumed", "reason": args.reason})
    return {"ok": True, "watch": "resumed"}


def unit_slug(camp: pm.Campaign) -> str:
    """The instance's full path as a unit name part, so two projects never share a unit."""
    return re.sub(r"[^A-Za-z0-9]+", "-", str(camp.dir)).strip("-")[-200:]


def unit_names(camp: pm.Campaign) -> str:
    return f"pm-watch-{unit_slug(camp)}"


def unit_folder() -> Path:
    return Path(os.environ.get("XDG_CONFIG_HOME") or Path.home() / ".config") / "systemd" / "user"


def tick_command(camp: pm.Campaign, action: str) -> list[str]:
    script = str(pm.SKILL_DIR / "scripts" / "pm.py")
    python = shutil.which("python3") or "/usr/bin/python3"
    return [python, "-B", script, "--campaigns", str(camp.base), "watch", action, "--instance", camp.dir.name]


def unit_files(camp: pm.Campaign) -> dict[str, str]:
    name, minutes = unit_names(camp), config(camp)["tick_s"] / 60

    def quoted(words: list[str]) -> str:
        return " ".join('"' + w.replace("\\", "\\\\").replace('"', '\\"').replace("%", "%%") + '"' for w in words)

    environment = [f"{key}={os.environ[key]}" for key in ("PATH", "HOME", "CODEX_HOME", "CLAUDE_CONFIG_DIR")
                   if os.environ.get(key)]
    environment.append(f"PM_PROJECT_ROOT={pm.REPO}")
    common = f"Type=oneshot\nEnvironment={quoted(environment)}\nWorkingDirectory={pm.REPO}\n"
    return {
        f"{name}.service": f"[Unit]\nDescription=progress-monitor tick\nOnFailure={name}-alert.service\n\n"
                           f"[Service]\n{common}ExecStart={quoted(tick_command(camp, 'tick'))}\n"
                           f"TimeoutStartSec=60\n",
        f"{name}-alert.service": f"[Unit]\nDescription=progress-monitor tick failed\n\n"
                                 f"[Service]\n{common}ExecStart={quoted(tick_command(camp, 'alert'))}\n",
        f"{name}.timer": f"[Unit]\nDescription=progress-monitor timer\n\n[Timer]\nOnActiveSec=1min\n"
                         f"OnUnitActiveSec={int(minutes * 60)}s\nAccuracySec=15s\n\n"
                         f"[Install]\nWantedBy=timers.target\n",
    }


def systemctl(*args: str) -> str | None:
    done = subprocess.run(["systemctl", "--user", *args], capture_output=True, text=True, timeout=CALL_TIMEOUT_S,
                          check=False)
    return None if done.returncode == 0 else f"systemctl {' '.join(args)}: {done.stderr.strip()}"


def cron_line(camp: pm.Campaign) -> str:
    minutes = max(1, int(config(camp)["tick_s"] // 60))
    return f"*/{minutes} * * * * PM_PROJECT_ROOT={shlex.quote(str(pm.REPO))} {shlex.join(tick_command(camp, 'tick'))}"


def permission_report(camp: pm.Campaign) -> dict:
    bound = load_state(camp)["bound"]
    harness = ((camp.decl.get("watch") or {}).get("worker") or {}).get("harness") \
        or (bound["harness"] if bound else None)
    if harness not in HARNESSES:
        return {"worker_permission": None, "warning": "작업자의 하네스가 정해지지 않았다(watch bind 또는 watch.worker.harness)"}
    value = worker_permission(camp, harness)
    report = {"worker_permission": {"harness": harness, "value": value or "harness-default"}}
    if value == "read-only" or (harness == "agy") or (harness == "claude" and value in (None, "default")):
        fix = "agy는 실행기가 권한을 정하지 못하니 agy의 설정에서 쓰기를 허용한다" if harness == "agy" \
            else "`policy set --worker-permission`으로 정한다"
        report["warning"] = f"이 권한으로는 작업자가 파일을 쓰지 못할 수 있다. {fix}"
    return report


def cmd_install(camp: pm.Campaign, args: argparse.Namespace) -> dict:
    if not shutil.which("systemctl"):
        return {"ok": True, "mode": "manual", "cron": cron_line(camp),
                "note": "systemd가 없다. 이 줄을 crontab에 직접 더한다. 백그라운드 작업자는 뜨지 않는다."}
    folder, files = unit_folder(), unit_files(camp)
    timer = f"{unit_names(camp)}.timer"
    permission = permission_report(camp)
    if not args.apply:
        return {"ok": True, "mode": "dry-run", "folder": str(folder), "units": files, **permission}
    if pm.campaign_state(camp.events()) != "open":
        raise pm.Refused("not-open")
    folder.mkdir(parents=True, exist_ok=True)
    for name, text in files.items():
        (folder / name).write_text(text, encoding="utf-8")
    for command in (("daemon-reload",), ("enable", "--now", timer)):
        error = systemctl(*command)
        if error:
            raise pm.Refused("install-failed", error=error)
    with camp.lock():
        save_state(camp, load_state(camp))
    return {"ok": True, "mode": "apply", "folder": str(folder), "units": sorted(files), **permission}


def cmd_uninstall(camp: pm.Campaign, args: argparse.Namespace) -> dict:
    folder = unit_folder()
    present = sorted(name for name in unit_files(camp) if (folder / name).is_file())
    if not args.apply:
        return {"ok": True, "mode": "dry-run", "folder": str(folder), "units": present}
    if present:
        error = systemctl("disable", "--now", f"{unit_names(camp)}.timer")
        if error:
            raise pm.Refused("uninstall-failed", error=error)
        for name in present:
            (folder / name).unlink()
        error = systemctl("daemon-reload")
        if error:
            raise pm.Refused("uninstall-failed", error=error)
    return {"ok": True, "mode": "apply", "removed": present}


def doctor_checks(camp: pm.Campaign) -> dict:
    """Each part of the watch path judged by a trace it really left; no trace means unproven."""
    state, moment = load_state(camp), pm.stamp()
    bound = state["bound"]
    harness = bound["harness"] if bound else None
    fired = pm.read_json(camp.dir / HOOK_EVIDENCE_FILE, {})
    found = {}

    def judge(name: str, ok: bool, detail: str) -> None:
        found[name] = {"state": "ok" if ok else "unproven", "detail": detail}

    def of_this_binding(utc: str | None) -> bool:
        return bool(utc) and bool(bound) and seconds_between(bound.get("since"), utc) >= 0

    for name, flag, key in (("stop_hook", "stop-hook", "stop"), ("post_tool_hook", "post-tool-hook", "post_tool")):
        if name == "post_tool_hook" and harness == "agy":
            continue
        path = pm.REPO / pm.HOOK_FILES[harness] if harness else None
        installed = bool(path) and path.is_file() \
            and f"{flag} --harness {harness}" in path.read_text(encoding="utf-8")
        last = (fired.get(key) or {}).get(f"{harness}:{bound['session']}") if bound else None
        fresh = of_this_binding(last) and seconds_between(last, moment) <= HOOK_FRESH_HOURS * 3600
        judge(name, installed and fresh, f"file entry: {installed}, last fired in this session: {last}")
    timer = f"{unit_names(camp)}.timer"
    active = (unit_folder() / timer).is_file() and unit_state(timer) == "running"
    judge("timer", active, timer)
    age = seconds_between(state["last_tick"], moment) if state["last_tick"] else None
    judge("last_tick", age is not None and age <= 2 * config(camp)["tick_s"], str(state["last_tick"]))
    record = bool(bound) and bool(bound.get("transcript")) and Path(bound["transcript"]).is_file()
    judge("session", record, f"bound: {bound['session'] if bound else None}")
    delivery = state["last_delivery"]
    proven = bool(delivery) and of_this_binding(delivery["utc"]) \
        and (delivery.get("harness"), delivery.get("session")) == (harness, bound["session"])
    judge("delivery", proven, str(delivery))
    return found


def cmd_doctor(camp: pm.Campaign, args: argparse.Namespace) -> dict:
    checks = doctor_checks(camp)
    unproven = sorted(name for name, check in checks.items() if check["state"] != "ok")
    if unproven:
        raise pm.Refused("unproven", unproven=unproven, checks=checks)
    return {"ok": True, "checks": checks}


def status_block(camp: pm.Campaign) -> dict:
    state, moment = load_state(camp), pm.stamp()
    interval = (state["tick_minutes"] or config(camp)["tick_s"] / 60) * 60
    last = pm.parse_time(state["last_tick"])
    warnings = []
    if last and seconds_between(state["last_tick"], moment) > 2 * interval:
        warnings.append("최근 점검이 주기의 2배보다 오래됐다")
    if needs_listener(state):
        warnings.append("살아 있는 `watch listen`이 없어 채팅에 브리핑과 재개 지시를 보낼 수 없다")
    attempt = state["attempt"]
    return {
        "state": state["state"], "reason": state["reason"], "last_tick": state["last_tick"],
        "next_tick": pm.stamp(last + timedelta(seconds=interval)) if last else None,
        "progress_at": state["progress_at"], "worker": state["worker"],
        "resume": attempt["rung"] if attempt else None, "ladder": {
            k: {"noop": v["noop"], "tries": v["tries"], "chat_failed": v["chat_failed"],
                "chat_dry": v.get("chat_dry", 0)}
            for k, v in state["ladder"].items()},
        "message": {k: state["message"][k] for k in ("tick", "kind", "channel", "status")}
        if state["message"] else None,
        "last_delivery": state["last_delivery"], "paused": state["paused"], "executor": state["executor"],
        "notices": state["notices"],
        "warnings": warnings,
    }


def metrics_block(camp: pm.Campaign) -> dict:
    values = load_state(camp)["metrics"]
    return {key: round(value, 3) if isinstance(value, float) else value for key, value in values.items()}


def cmd_overview(base: Path, executor: str, args: argparse.Namespace) -> dict:
    """Summarize all active campaigns with their session bindings, handover state, resources, and watch status."""
    import pm_multi
    names = pm_multi.active_instances(base)
    sessions = pm_multi.read_sessions(base)
    items = []
    for name in names:
        camp = pm.Campaign(base, executor, instance=name)
        binding = sessions["bindings"].get(name)
        items.append({
            "instance": name,
            "campaign": camp.decl.get("id"),
            "state": pm.campaign_state(camp.events()),
            "target": str(camp.root),
            "canonical_targets": pm_multi.canonical_targets(base, camp.decl),
            "session_binding": binding,
            "handover": binding.get("handover") if isinstance(binding, dict) else None,
            "resources": pm_multi.campaign_resources(base, name),
            "selected_skills": pm_multi.campaign_allowed_skills(base, name),
            "actionable_count": len(pm.actionable(camp)),
            "watch": status_block(camp) if watched(camp) else None,
        })
    return {
        "ok": True,
        "active": names,
        "paused": pm.paused_instances(base),
        "campaigns": items,
        "resources": pm_multi.list_resources(base),
        "unacked_coord": [d for d in pm_multi.read_coord_decisions(base) if not d.get("acks")],
    }


def add_commands(branch, leaf, arg) -> None:
    """Register `pm watch <action>` on the executor's parser."""
    watch = branch("watch")
    reason = arg("--reason", required=True)
    leaf(watch, "bind", cmd_bind, arg("--harness", choices=HARNESSES, required=True),
         arg("--session", default=None), arg("--pid", type=int, default=None))
    instance = arg("--instance", default=None)
    leaf(watch, "tick", None, arg("--dry-run", action="store_true"), instance)
    leaf(watch, "claim", cmd_claim, arg("tick", type=int))
    leaf(watch, "listen", cmd_listen, arg("--timeout-s", type=float, default=None))
    target = leaf(watch, "wait", cmd_wait, arg("--until", required=True), reason, arg("--cell", default=None))
    which = target.add_mutually_exclusive_group(required=True)
    which.add_argument("--pid", type=int, default=None)
    which.add_argument("--unit", default=None)
    leaf(watch, "pause", cmd_pause_watch, reason)
    leaf(watch, "resume", cmd_resume_watch, reason)
    leaf(watch, "install", cmd_install, arg("--apply", action="store_true"))
    leaf(watch, "uninstall", cmd_uninstall, arg("--apply", action="store_true"))
    leaf(watch, "doctor", cmd_doctor)
    leaf(watch, "alert", None, instance)
    leaf(watch, "overview", None)
