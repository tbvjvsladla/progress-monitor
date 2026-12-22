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
import copy
import fcntl
import json
import os
import re
import shlex
import shutil
import subprocess
import threading
from datetime import timedelta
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
PERMISSIONS = {"codex": ("read-only", "workspace-write"), "claude": ("default", "acceptEdits", "auto"), "agy": ()}
TRANSIENT_RE = re.compile(r"usage limit|rate.?limit|\b429\b|quota|capacity|overloaded|\b529\b|\b503\b|"
                          r"connection|network|timed out|ECONN", re.IGNORECASE)
AUTH_RE = re.compile(r"\b401\b|\b403\b|authenticat|unauthorized|not logged in|invalid api key", re.IGNORECASE)
EMPTY_STATE = {
    "tick": 0, "last_tick": None, "baseline": None, "floor": None, "signature": None, "seen": None,
    "progress_at": None, "strong_at": None, "changes": [], "had_work": False, "state": None, "reason": None,
    "bound": None, "paused": None, "message": None, "attempt": None, "worker": None, "writer": None,
    "ladder": {}, "executor": None, "waits": [], "listener": None, "transcript": None, "brief_at": None,
    "events_seen": None, "notified": {}, "stalled_since": None, "last_delivery": None, "tick_minutes": None,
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


def seconds_between(earlier: str | None, later: str) -> float:
    start, end = pm.parse_time(earlier), pm.parse_time(later)
    return (end - start).total_seconds() if start and end else 0.0


# Processes and session records

def process_start(pid: int) -> str | None:
    """The kernel's start time of a process, which tells a reused pid from the original one."""
    try:
        text = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8")
    except (FileNotFoundError, ProcessLookupError):
        return None
    return text.rsplit(")", 1)[1].split()[19]


def process_alive(record: dict | None) -> bool | None:
    """True or False for a recorded process; None when no process was recorded."""
    if not record or not record.get("pid"):
        return None
    start = process_start(record["pid"])
    return start is not None and record.get("pid_start") in (None, start)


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
            interrupted = "[Request interrupted by user" in json.dumps(entry.get("message"), ensure_ascii=False)
            return "input", "interrupted" if interrupted else "open"
        return "input", None
    return None, None


def read_session(harness: str, path: str | None, tick: int | None) -> dict:
    """What the session record shows: its size, the turn state and whether message `tick` was answered."""
    found = {"size": None, "turn": "unknown", "delivered": False}
    if not path or not Path(path).is_file():
        return found
    mark = f"[{MARK} #{tick}]" if tick is not None else None
    asked = False
    with Path(path).open(encoding="utf-8", errors="replace") as handle:
        for line in handle:
            try:
                entry = json.loads(line)
            except json.JSONDecodeError:
                continue          # a line the harness has not finished writing
            if not isinstance(entry, dict):
                continue
            role, turn = record_kind(harness, entry)
            if turn:
                found["turn"] = turn
            if mark and role == "input" and mark in json.dumps(entry, ensure_ascii=False):
                asked = True
            elif asked and role == "agent":
                found["delivered"] = True
    found["size"] = Path(path).stat().st_size
    return found


# Artifacts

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
    """Running gates whose process is alive and inside the time limit of their checks."""
    live = []
    for name in [g["group"] for g in camp.decl["groups"]] + [pm.FINAL]:
        gate = camp.gate(name)
        if not gate.get("started") or gate.get("ended") or not pm.alive(gate.get("pid")):
            continue
        checks = camp.decl["final"]["checks"] if name == pm.FINAL else camp.group(name)["checks"]
        limit = sum(camp.check(c).get("timeout_s") or camp.budget("check_timeout_s") for c in checks)
        if seconds_between(gate["started"], moment) <= (limit or camp.budget("check_timeout_s")):
            live.append(name)
    return live


def unit_state(unit: str) -> str:
    """"running", "ended" or "unknown" for a systemd user unit."""
    if not shutil.which("systemctl"):
        return "unknown"
    done = subprocess.run(["systemctl", "--user", "is-active", unit], capture_output=True, text=True,
                          timeout=CALL_TIMEOUT_S, check=False)
    word = done.stdout.strip()
    if word in ("active", "activating", "reloading", "deactivating"):
        return "running"
    return "ended" if word in ("inactive", "failed", "unknown") else "unknown"


def wait_alive(wait: dict) -> bool:
    if wait.get("unit"):
        return unit_state(wait["unit"]) == "running"
    return bool(process_alive(wait))


def live_waits(state: dict, moment: str) -> list[dict]:
    return [w for w in state["waits"] if seconds_between(moment, w["until"]) > 0 and wait_alive(w)]


# Background workers

def failure_kind(log: str) -> dict | None:
    """An executor-side failure named by a structured error line of a worker's output."""
    for line in reversed(log.splitlines()):
        try:
            entry = json.loads(line)
        except json.JSONDecodeError:
            continue
        if not isinstance(entry, dict):
            continue
        is_error = entry.get("is_error") is True or str(entry.get("type", "")).endswith(("error", "failed"))
        if not is_error:
            continue
        text = json.dumps(entry, ensure_ascii=False)
        if AUTH_RE.search(text):
            return {"kind": "auth", "detail": text[:300]}
        if TRANSIENT_RE.search(text):
            return {"kind": "transient", "detail": text[:300]}
    return None


def probe_worker(camp: pm.Campaign, worker: dict) -> dict:
    log = camp.dir / worker["log"]
    exit_file = camp.dir / worker["exit"]
    text = log.read_text(encoding="utf-8", errors="replace") if log.is_file() else ""
    if exit_file.is_file():
        running, code = False, exit_file.read_text(encoding="utf-8").strip()
    else:
        running, code = unit_state(worker["unit"]) != "ended", None
    failure = None if running or code == "0" else failure_kind(text)
    return {"running": running, "exit": code, "log_size": len(text), "failure": failure, "tail": text[-600:]}


def worker_command(camp: pm.Campaign, harness: str, prompt: str) -> list[str]:
    chosen = (camp.decl.get("watch") or {}).get("worker") or {}
    model, effort, permission = chosen.get("model"), chosen.get("effort"), chosen.get("permission")
    if permission and permission not in PERMISSIONS[harness]:
        raise pm.Usage(f"watch.worker.permission {permission!r} is not one of {', '.join(PERMISSIONS[harness])}")
    if harness == "codex":
        command = ["codex", "exec", "--json"]
        command += ["-m", model] if model else []
        command += ["-c", f"model_reasoning_effort={effort}"] if effort else []
        command += ["--sandbox", permission] if permission else []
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
        "자동 점검이 띄웠으며 새 승인이 아니다.",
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
            "--setenv=PM_WORKER=1", f"--setenv=PM_CAMPAIGNS_DIR={camp.base}", f"--setenv=PM_PROJECT_ROOT={pm.REPO}",
            f"--setenv=PM_EXECUTOR=pm-watch/{worker['harness']}"]
    args += [f"--setenv={name}={os.environ[name]}"
             for name in ("PATH", "HOME", "CODEX_HOME", "CLAUDE_CONFIG_DIR") if os.environ.get(name)]
    args += ["/bin/sh", "-c", script, str(camp.dir / worker["log"]), str(camp.dir / worker["exit"])]
    (camp.dir / "logs").mkdir(exist_ok=True)
    done = subprocess.run(args, capture_output=True, text=True, timeout=CALL_TIMEOUT_S, check=False)
    return None if done.returncode == 0 else f"systemd-run exit {done.returncode}: {done.stderr.strip()}"


def notify(instance: Path, text: str) -> None:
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
        return
    try:
        done = subprocess.run(command, capture_output=True, text=True, timeout=CALL_TIMEOUT_S, check=False)
    except (OSError, subprocess.TimeoutExpired) as exc:
        ledger(instance, {"notify": text, "sent": False, "error": str(exc)})
        return
    ledger(instance, {"notify": text, "sent": done.returncode == 0})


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
        session = read_session(bound["harness"], bound.get("transcript"), message["tick"] if message else None)
        session.update(harness=bound["harness"], alive=process_alive(bound))
    items = [{**{k: item.get(k) for k in ("kind", "text", "command", "cell", "phase", "group")},
              "identity": identity(item)} for item in pm.actionable(camp)]
    return {
        "now": moment,
        "config": config(camp),
        "items": items,
        "waiting": [{"id": h["id"], "kind": h.get("kind"), "question": h.get("question")}
                    for h in camp.hitls() if h["answer"] is None],
        "signature": weak_signature(camp),
        "tokens": strong_tokens(camp),
        "brief_events": sum(1 for e in camp.events() if e.get("event") in BRIEF_EVENTS),
        "session": session,
        "listener": bool(process_alive(state["listener"])),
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


def compose(state: dict, snap: dict, tick: int, resume: bool) -> str:
    waiting = ", ".join(f"{h['id']}({h['kind']}) {h['question']}" for h in snap["waiting"]) or "없음"
    changes = ", ".join(state["changes"]) or "변화 없음"
    lines = [
        f"[{MARK} #{tick}] 자동 점검이며 새 승인이 아니다.",
        f"상태: {state['state']} ({state['reason']})",
        f"마지막 진척: {state['progress_at'] or '확인된 산출물 없음'}",
        f"직전 브리핑 뒤 변화: {changes}",
        f"기다리는 결정: {waiting}",
        f"다음 일: {snap['items'][0]['text'] if snap['items'] else '없음'}",
        "지시: 변화가 없어도 위 상태를 채팅에 브리핑으로 남긴다. 상태 값을 바꿔 쓰지 않는다.",
    ]
    if state["worker"]:
        lines.append("백그라운드 작업자가 도는 중이다. 캠페인 파일과 대상을 고치지 말고 현황만 전한다.")
    elif resume:
        lines.append(f"그 뒤 `watch claim {tick}`을 부르고 성공했을 때만 다음 일을 이어 간다. 거절되면 고치지 않는다.")
    elif snap["items"]:
        lines.append("브리핑한 뒤 하던 일을 계속한다.")
    if snap["session"] and snap["session"]["harness"] != "codex":
        lines.append("브리핑한 뒤 `watch listen`을 백그라운드 명령으로 다시 띄운다.")
    return "\n".join(lines)


def account_progress(state: dict, snap: dict) -> bool:
    """Record new artifacts and the time since the last tick; returns whether anything is new."""
    moment = snap["now"]
    elapsed = seconds_between(state["last_tick"], moment)
    weak = [] if state["signature"] is None else [
        path for path, mark in snap["signature"].items() if state["signature"].get(path) != mark]
    seen = state["seen"]
    strong = [] if seen is None else [token for token in snap["tokens"] if token not in seen]
    state["signature"] = snap["signature"]
    state["seen"] = sorted(set(seen or []) | set(snap["tokens"]))
    state["baseline"] = state["baseline"] or moment
    if state["events_seen"] is None:
        state["events_seen"] = snap["brief_events"]
    artifact = bool(weak or strong)
    if artifact:
        state["progress_at"] = moment
        state["changes"] = (state["changes"] + strong + [f"파일 {Path(path).name}" for path in weak])[-20:]
        if state["stalled_since"]:
            state["metrics"]["recoveries"] += 1
            state["metrics"]["recovery_seconds"] += seconds_between(state["stalled_since"], moment)
            state["stalled_since"] = None
    if strong:
        state["strong_at"] = moment
    if elapsed > 2 * snap["config"]["tick_s"]:
        state["changes"] = [*state["changes"], f"점검 공백 {int(elapsed // 60)}분"][-20:]
    if state["had_work"] and not artifact and state["state"] not in QUIET_STATES:
        state["metrics"]["idle_seconds"] += elapsed
    return artifact


def settle_message(state: dict, snap: dict, actions: list) -> None:
    message, session = state["message"], snap["session"]
    if not message:
        return
    age = seconds_between(message["created"], snap["now"])
    lost_after = max(3 * (snap["config"]["period_s"] or 0), 3600)
    if session and session["delivered"]:
        state["last_delivery"] = {"tick": message["tick"], "utc": snap["now"], "channel": message["channel"]}
        actions.append({"type": "delivered", "tick": message["tick"], "channel": message["channel"]})
        state["message"] = None
    elif age >= lost_after or (message["channel"] != "queue" and (not session or session["alive"] is False)):
        actions.append({"type": "message-dropped", "tick": message["tick"], "channel": message["channel"]})
        state["message"] = None


def ladder_entry(state: dict, key: str) -> dict:
    return state["ladder"].setdefault(key, {"chat_failed": False, "noop": 0, "previous": None})


def back_off(state: dict, moment: str, failure: dict, actions: list) -> None:
    previous = state["executor"]
    count = previous["failures"] + 1 if previous else 1
    minutes = BACKOFF_MINUTES[min(count, len(BACKOFF_MINUTES)) - 1]
    retry = None if failure["kind"] in ("auth", "config") else \
        pm.stamp(pm.parse_time(moment) + timedelta(minutes=minutes))
    state["executor"] = {"kind": failure["kind"], "failures": count, "retry_at": retry, "detail": failure["detail"]}
    if not previous:
        actions.append({"type": "notify", "text": f"실행자를 쓸 수 없다({failure['kind']}): {failure['detail'][:120]}"})


def judge_attempt(state: dict, snap: dict, artifact: bool, actions: list) -> bool:
    """Close or keep the running resume attempt; True when work resumed after a request."""
    attempt, moment, limits = state["attempt"], snap["now"], snap["config"]
    session = snap["session"]
    if attempt and attempt["rung"] == "worker" and not state["worker"]:
        state["attempt"] = attempt = None           # the tick that asked for it ended before the worker started
    if attempt and attempt["rung"] == "chat":
        period = limits["period_s"] or limits["stall_s"]
        gone = not session or session["alive"] is False or session["turn"] == "interrupted"
        if artifact:
            state["ladder"].pop(attempt["identity"], None)
            state["attempt"] = None
            return True
        if gone or seconds_between(attempt["at"], moment) >= period:
            ladder_entry(state, attempt["identity"])["chat_failed"] = True
            state["attempt"] = None
        return False
    worker, probe = state["worker"], snap["worker"]
    if not worker:
        return False
    resumed = artifact and not worker["produced"]
    worker["produced"] = worker["produced"] or artifact
    if worker["produced"]:
        state["attempt"] = None          # the request is answered; the worker keeps the campaign until it ends
    elapsed = seconds_between(state["last_tick"], moment)
    if probe["running"]:
        if probe["log_size"] != worker["log_size"] or artifact:
            worker.update(log_size=probe["log_size"], silent_s=0.0)
        elif not snap["live"]:
            worker["silent_s"] += elapsed
        if not snap["live"]:
            worker["active_s"] += elapsed
        if worker["active_s"] < limits["budget_s"] and worker["silent_s"] < limits["stall_s"]:
            return resumed
        actions.append({"type": "stop-worker", "unit": worker["unit"]})
    state["worker"] = state["attempt"] = None
    state["writer"] = None
    key = worker["identity"]
    if worker["produced"]:
        state["ladder"].pop(key, None)
        state["executor"] = None
    elif probe["failure"]:
        back_off(state, moment, probe["failure"], actions)
    else:
        state["executor"] = None
        if any(item["identity"] == key for item in snap["items"]):
            entry = ladder_entry(state, key)
            entry.update(chat_failed=True, noop=entry["noop"] + 1, previous=probe["tail"])
            state["metrics"]["worker_no_output"] += 1
        else:
            state["ladder"].pop(key, None)
    return resumed


def classify(state: dict, snap: dict, resumed: bool) -> tuple[str, str]:
    """The one state word of this tick and why; only artifacts ever give a progress word."""
    moment, limits, session = snap["now"], snap["config"], snap["session"]
    executor = state["executor"]
    stall_minutes = int(limits["stall_s"] // 60)
    present = bool(session) and session["alive"] is not False
    if state["paused"]:
        return "user-stopped", f"watch pause: {state['paused']['reason']}"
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
    if state["attempt"] or (state["worker"] and not state["worker"]["produced"]):
        return "resume-requested", "재개를 요청했고 새 산출물은 아직 없다"
    if present and session["turn"] == "interrupted":
        return "user-stopped", "마지막 턴이 중단됐다"
    silent = seconds_between((state["transcript"] or {}).get("grown_at"), moment)
    if present and session["turn"] == "open" and silent >= limits["stall_s"]:
        return "turn-silent", f"채팅의 턴이 열린 채 {stall_minutes}분 넘게 기록이 늘지 않았다"

    def quiet_since(progress: str | None) -> float:
        anchor = progress or state["baseline"]
        if state["floor"] and seconds_between(anchor, state["floor"]) > 0:
            anchor = state["floor"]
        return seconds_between(anchor, moment)

    if quiet_since(state["progress_at"]) >= limits["stall_s"]:
        return "stalled", f"{stall_minutes}분 넘게 새 산출물이 없다"
    if quiet_since(state["strong_at"]) >= limits["budget_s"]:
        return "stalled", "단계 예산 동안 통과한 단계·검사·커밋이 없다"
    if state["progress_at"] and seconds_between(state["progress_at"], moment) < limits["stall_s"]:
        return "progressing", "정체 기준 안에 산출물이 바뀌었다"
    return "unproven", "아직 확인된 산출물이 없다"


def plan_resume(state: dict, snap: dict, tick: int, actions: list) -> bool:
    """Start the next rung of the ladder when a single writer is free; True when a chat message was made."""
    moment, session = snap["now"], snap["session"]
    for item in snap["items"]:
        entry = state["ladder"].get(item["identity"])
        if entry and entry["noop"] >= NOOP_LIMIT and not entry.get("handed"):
            entry["handed"] = True
            actions.append({"type": "hitl", "identity": item["identity"], "item": item})
            actions.append({"type": "notify", "text": f"자동 재개를 멈췄다: {item['text']}"})
    retry_due = bool(state["executor"]) and state["state"] in ("stalled", "unproven", "progressing")
    busy = state["attempt"] or state["worker"] or state["writer"]
    chatting = bool(session) and session["turn"] == "open" and session["alive"] is not False
    if busy or chatting or not (state["state"] == "stalled" or retry_due):
        return False
    item = next((i for i in snap["items"] if not (state["ladder"].get(i["identity"]) or {}).get("handed")), None)
    if item is None:
        return False
    key = item["identity"]
    entry = ladder_entry(state, key)
    channel = channel_of(state, snap)
    pending = state["message"] and state["message"]["channel"] == "queue"
    state["state"], state["reason"] = "resume-requested", "재개를 요청했고 새 산출물은 아직 없다"
    if channel and not entry["chat_failed"] and not pending:
        state["attempt"] = {"rung": "chat", "identity": key, "tick": tick, "at": moment}
        return True
    harness = session["harness"] if session else None
    actions.append({"type": "start-worker", "identity": key, "item": item, "previous": entry["previous"],
                    "harness": harness, "tick": tick})
    state["attempt"] = {"rung": "worker", "identity": key, "tick": tick, "at": moment}
    return False


def plan_message(state: dict, snap: dict, tick: int, resume: bool, actions: list) -> None:
    moment, limits = snap["now"], snap["config"]
    channel = channel_of(state, snap)
    message = state["message"]
    period = limits["period_s"]
    due = (period is not None and seconds_between(state["brief_at"] or state["baseline"], moment) >= period) \
        or (limits["on_phase"] and snap["brief_events"] > state["events_seen"])
    if channel is None:
        return
    if message:
        moved = message["channel"] == "hook" and channel != "hook"
        replace = message["channel"] == "listen" and (due or resume)
        if not (moved or replace):
            return
        resume = resume or message["kind"] == "resume"
    elif not (due or resume):
        return
    kind = "resume" if resume else "brief"
    text = compose(state, snap, tick, resume)
    state["message"] = {"tick": tick, "kind": kind, "channel": channel, "created": moment, "text": text,
                        "status": "pending", "injected": None}
    state.update(brief_at=moment, events_seen=snap["brief_events"], changes=[])
    actions.append({"type": channel, "tick": tick, "kind": kind, "text": text})


def decide(prior: dict, snap: dict) -> tuple[dict, list[dict]]:
    """The next watch state and the actions of one tick, from the prior state and a snapshot."""
    state = copy.deepcopy(prior)
    moment, session = snap["now"], snap["session"]
    actions: list[dict] = []
    tick = state["tick"] + 1
    artifact = account_progress(state, snap)
    if session and (state["transcript"] or {}).get("size") != session["size"]:
        state["transcript"] = {"size": session["size"], "grown_at": moment}
    settle_message(state, snap, actions)
    writer = state["writer"]
    if writer:
        gone = not session or session["alive"] is False or session["turn"] in ("idle", "interrupted")
        unseen = session and session["turn"] == "unknown" \
            and seconds_between(writer["since"], moment) >= snap["config"]["budget_s"]
        if gone or unseen:
            state["writer"] = None
    resumed = judge_attempt(state, snap, artifact, actions)
    known = {item["identity"] for item in snap["items"]}
    active = (state["attempt"] or state["worker"] or {}).get("identity")
    state["ladder"] = {k: v for k, v in state["ladder"].items() if k in known or k == active}
    state["state"], state["reason"] = classify(state, snap, resumed)
    if state["state"] in ("waiting-live", "user-stopped", "waiting-human"):
        state["floor"] = moment
    if state["state"] == "stalled" and state["stalled_since"] is None:
        state["stalled_since"] = moment
        state["metrics"]["stalls"] += 1
    resume = False
    if not state["paused"] and state["state"] != "executor-down":
        resume = plan_resume(state, snap, tick, actions)
    if state["state"] in ("turn-silent", "user-stopped") and not state["paused"]:
        mark = f"{state['state']}:{(state['transcript'] or {}).get('size')}"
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


def hand_over(camp: pm.Campaign, item: dict) -> str | None:
    """Open the human decision for an item the workers could not move."""
    where = {"cell": None, "group": None, "final": False}
    if item["kind"] == "final":
        where["final"] = True
    elif item["kind"].startswith("gate-"):
        where["group"] = item["group"]
    else:
        where["cell"] = item["cell"]
    question = f"자동 재개 {NOOP_LIMIT}회가 새 산출물 없이 끝났다: {item['text']}. 어떻게 할 것인가?"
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
    attempts = {}
    if item.get("phase"):
        data = camp.phase(item["cell"], item["phase"])
        attempts[item["phase"]] = data["attempt"]
    n = action["tick"]
    state["metrics"]["worker_runs"] += 1
    return {"unit": f"pm-worker-{unit_slug(camp)}-{n}", "identity": action["identity"], "harness": harness,
            "log": f"logs/worker-{n}.log", "exit": f"logs/worker-{n}.exit", "started": state["last_tick"],
            "active_s": 0.0, "silent_s": 0.0, "log_size": 0, "produced": False,
            "prompt": worker_prompt(camp, item, action["previous"], attempts)}


def launch(camp: pm.Campaign, state: dict, action: dict) -> str | None:
    """Start the planned worker; on failure record it as an executor failure and tell the person once."""
    kind = "transient"
    try:
        worker = prepare_worker(camp, state, action)
        error = start_worker(camp, worker)
    except pm.Usage as exc:
        kind, error = "config", str(exc)
    if not error:
        worker.pop("prompt")
        state["worker"] = worker
        return None
    state["attempt"] = None
    notes: list[dict] = []
    back_off(state, state["last_tick"], {"kind": kind, "detail": error}, notes)
    for note in notes:
        notify(camp.dir, note["text"])
    return error


def apply(camp: pm.Campaign, state: dict, actions: list[dict]) -> list[str]:
    """Perform the actions of a tick; returns the errors. The caller saves the state again."""
    errors = []
    for action in actions:
        kind = action["type"]
        error = None
        if kind == "queue":
            error = queue_message(camp, state["bound"]["session"], action["text"])
            if error:
                state["message"] = None
                if state["attempt"] and state["attempt"]["tick"] == action["tick"]:
                    ladder_entry(state, state["attempt"]["identity"])["chat_failed"] = True
                    state["attempt"] = None
            else:
                state["message"]["status"] = "queued"
        elif kind == "listen":
            pm.write_json(camp.dir / OUTBOX_FILE, {"tick": action["tick"], "message": action["text"]})
        elif kind == "delivered":
            with camp.lock():
                event = camp.emit("brief", tick=action["tick"], channel=action["channel"])
                monitor = camp.monitor()
                monitor["last_brief_utc"] = event["utc"]
                camp.save_monitor(monitor)
        elif kind == "start-worker":
            error = launch(camp, state, action)
        elif kind == "stop-worker":
            done = subprocess.run(["systemctl", "--user", "stop", action["unit"]], capture_output=True, text=True,
                                  timeout=CALL_TIMEOUT_S, check=False)
            error = None if done.returncode == 0 else f"systemctl stop: {done.stderr.strip()}"
        elif kind == "hitl":
            error = hand_over(camp, action["item"])
            if error:
                ladder_entry(state, action["identity"])["handed"] = False      # try again at the next tick
        elif kind == "notify":
            notify(camp.dir, action["text"])
        if error:
            errors.append(f"{kind}: {error}")
    return errors


def tick_report(state: dict, actions: list[dict], dry_run: bool) -> dict:
    shown = [{k: v for k, v in action.items() if k not in ("text", "item", "previous")} for action in actions]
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
                return {"ok": True, "skipped": "complete"}
            snap = gather(camp, prior, moment)
            gap = seconds_between(prior["last_tick"], moment)
            state, actions = decide(prior, snap)
            state["waits"] = live_waits(state, moment)
            if dry_run:
                return tick_report(state, actions, True)
            save_state(camp, state)
        errors = apply(camp, state, actions)
        with camp.lock():
            merge_and_save(camp, state)
        entry = {"tick": state["tick"], "state": state["state"], "reason": state["reason"],
                 "actions": [a["type"] for a in actions], "errors": errors}
        if gap > 2 * snap["config"]["tick_s"]:
            entry["gap_seconds"] = gap
        ledger(camp.dir, entry)
        report = tick_report(state, actions, False)
        if errors:
            report["errors"] = errors
        return report


def merge_and_save(camp: pm.Campaign, state: dict) -> None:
    """Save the tick's state while keeping what a claim, listener, wait or pause wrote meanwhile."""
    current = load_state(camp)
    for key in ("bound", "paused", "writer", "listener", "waits"):
        state[key] = current[key]
    message = current["message"]
    if state["message"] and message and message["tick"] == state["message"]["tick"]:
        state["message"]["injected"] = message["injected"]
    save_state(camp, state)


# Hooks

def hook_seen(camp: pm.Campaign, name: str) -> None:
    path = camp.dir / HOOK_EVIDENCE_FILE
    data = pm.read_json(path, {})
    data[name] = pm.stamp()
    pm.write_json(path, data)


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
        fresh.update(pid=pid, pid_start=process_start(pid))
    if fresh != bound:
        state["bound"] = fresh
        save_state(camp, state)


def stop_hook_holds(camp: pm.Campaign) -> bool:
    """True while the stop hook must stay quiet: a worker holds the campaign, or live work is awaited."""
    moment = pm.stamp()
    if live_gates(camp, moment):
        return True
    if not watched(camp):
        return False
    state = load_state(camp)
    working = bool(state["worker"]) and probe_worker(camp, state["worker"])["running"]
    return working or bool(live_waits(state, moment))


def post_tool(camp: pm.Campaign, payload: dict) -> str | None:
    """Text to add to a long turn: a due briefing, or that a worker is running."""
    hook_seen(camp, "post_tool")
    refresh_binding(camp, payload)
    if not watched(camp):
        return None
    state = load_state(camp)
    bound, message, worker = state["bound"], state["message"], state["worker"]
    if not bound or bound["session"] != str(payload.get("session_id")):
        return None
    if message and message["channel"] == "hook" and not message["injected"]:
        message["injected"] = pm.stamp()
        save_state(camp, state)
        return message["text"]
    if worker and state["notified"].get("worker") != worker["unit"]:
        state["notified"]["worker"] = worker["unit"]
        save_state(camp, state)
        return f"[progress-monitor] 백그라운드 작업자({worker['identity']})가 도는 중이다. 같은 항목을 고치지 않는다."
    return None


# Commands

def cmd_bind(camp: pm.Campaign, args: argparse.Namespace) -> dict:
    session = args.session or (os.environ.get("CODEX_THREAD_ID") if args.harness == "codex" else None)
    if not session:
        raise pm.Usage("watch bind needs --session (Codex: run it inside the session, which sets CODEX_THREAD_ID)")
    pid = args.pid or harness_process(args.harness)
    bound = {"harness": args.harness, "session": session, "transcript": find_transcript(args.harness, session),
             "pid": pid, "pid_start": process_start(pid) if pid else None}
    with camp.lock():
        state = load_state(camp)
        state.update(bound=bound, message=None, transcript=None, writer=None)
        save_state(camp, state)
        monitor = camp.monitor()
        monitor["session"] = session
        camp.save_monitor(monitor)
    return {"ok": True, "bound": bound}


def scheduled(base: Path, executor: str, args: argparse.Namespace) -> dict:
    """`watch tick` and `watch alert` as a timer calls them: a paused or closed campaign is not an error."""
    active = base / "ACTIVE"
    current = active.read_text(encoding="utf-8").strip() if active.is_file() else ""
    name = args.instance or current
    if args.action == "alert":
        if not name or not pm.NAME.match(name) or not (base / name).is_dir():
            raise pm.Usage("watch alert: no campaign instance to report about")
        notify(base / name, f"감시 점검이 실패했다: {name}")
        return {"ok": True, "alerted": name}
    if not current or name != current:
        return {"ok": True, "skipped": "inactive"}
    return run_tick(pm.Campaign(base, executor), args.dry_run)


def on_pause(camp: pm.Campaign) -> None:
    """A paused campaign has no worker: stop the unit this watcher started. The campaign lock is held."""
    if not watched(camp):
        return
    state = load_state(camp)
    if state["worker"]:
        error = systemctl("stop", state["worker"]["unit"])
        if error:
            raise pm.Refused("worker-not-stopped", error=error)
    state.update(worker=None, attempt=None, writer=None, message=None)
    save_state(camp, state)


def on_resume(camp: pm.Campaign) -> None:
    """Time spent paused is neither a stall nor idle time."""
    if watched(camp):
        state = load_state(camp)
        state.update(floor=pm.stamp(), had_work=False, last_tick=None)
        save_state(camp, state)


def cmd_claim(camp: pm.Campaign, args: argparse.Namespace) -> dict:
    with camp.lock():
        state = load_state(camp)
        if state["worker"]:
            raise pm.Refused("worker-running", unit=state["worker"]["unit"])
        attempt, limits = state["attempt"], config(camp)
        valid_for = max(limits["period_s"] or 0, limits["stall_s"])
        if not attempt or attempt["rung"] != "chat" or attempt["tick"] != args.tick \
                or seconds_between(attempt["at"], pm.stamp()) >= valid_for:
            raise pm.Refused("claim-expired", tick=args.tick)
        state["writer"] = {"kind": "chat", "tick": args.tick, "since": pm.stamp()}
        save_state(camp, state)
    return {"ok": True, "writer": "chat", "tick": args.tick}


def cmd_listen(camp: pm.Campaign, args: argparse.Namespace) -> dict:
    """Wait until a message for this session is there, print it and end."""
    pid = os.getpid()
    with camp.lock():
        state = load_state(camp)
        state["listener"] = {"pid": pid, "pid_start": process_start(pid)}
        save_state(camp, state)
    outbox = camp.dir / OUTBOX_FILE
    pause = threading.Event()
    waited = 0.0
    while True:
        if outbox.is_file():
            with camp.lock():
                data = pm.read_json(outbox)
                outbox.unlink()
            return {"ok": True, **data}
        closed = skip_reason(camp) if (camp.base / "ACTIVE").is_file() else "inactive"
        if closed or (args.timeout_s is not None and waited >= args.timeout_s):
            return {"ok": True, "message": None, "ended": closed or "timeout"}
        pause.wait(2)
        waited += 2
        camp.reload()


def cmd_wait(camp: pm.Campaign, args: argparse.Namespace) -> dict:
    if pm.parse_time(args.until) is None:
        raise pm.Usage("watch wait --until needs an ISO time with a time zone")
    entry = {"until": args.until, "reason": args.reason, "cell": args.cell, "unit": args.unit, "pid": args.pid,
             "pid_start": process_start(args.pid) if args.pid else None}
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
        save_state(camp, state)
    ledger(camp.dir, {"watch": "paused", "reason": args.reason})
    return {"ok": True, "watch": "paused"}


def cmd_resume_watch(camp: pm.Campaign, args: argparse.Namespace) -> dict:
    with camp.lock():
        state = load_state(camp)
        state.update(paused=None, executor=None, ladder={}, floor=pm.stamp())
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


def cmd_install(camp: pm.Campaign, args: argparse.Namespace) -> dict:
    if not shutil.which("systemctl"):
        return {"ok": True, "mode": "manual", "cron": cron_line(camp),
                "note": "systemd가 없다. 이 줄을 crontab에 직접 더한다. 백그라운드 작업자는 뜨지 않는다."}
    folder, files = unit_folder(), unit_files(camp)
    timer = f"{unit_names(camp)}.timer"
    if not args.apply:
        return {"ok": True, "mode": "dry-run", "folder": str(folder), "units": files}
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
    return {"ok": True, "mode": "apply", "folder": str(folder), "units": sorted(files)}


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

    for name, flag in (("stop_hook", "stop-hook"), ("post_tool_hook", "post-tool-hook")):
        key = "stop" if name == "stop_hook" else "post_tool"
        if name == "post_tool_hook" and harness == "agy":
            continue
        path = pm.REPO / pm.HOOK_FILES[harness] if harness else None
        installed = bool(path) and path.is_file() \
            and f"{flag} --harness {harness}" in path.read_text(encoding="utf-8")
        last = fired.get(key)
        fresh = bool(last) and seconds_between(last, moment) <= HOOK_FRESH_HOURS * 3600
        judge(name, installed and fresh, f"file entry: {installed}, last fired: {last}")
    timer = f"{unit_names(camp)}.timer"
    active = (unit_folder() / timer).is_file() and unit_state(timer) == "running"
    judge("timer", active, timer)
    age = seconds_between(state["last_tick"], moment) if state["last_tick"] else None
    judge("last_tick", age is not None and age <= 2 * config(camp)["tick_s"], str(state["last_tick"]))
    record = bool(bound) and bool(bound.get("transcript")) and Path(bound["transcript"]).is_file()
    judge("session", record, f"bound: {bound['session'] if bound else None}")
    delivery = state["last_delivery"]
    judge("delivery", bool(delivery), str(delivery))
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
    attempt = state["attempt"]
    return {
        "state": state["state"], "reason": state["reason"], "last_tick": state["last_tick"],
        "next_tick": pm.stamp(last + timedelta(seconds=interval)) if last else None,
        "progress_at": state["progress_at"], "worker": state["worker"],
        "resume": attempt["rung"] if attempt else None, "ladder": {
            k: {"noop": v["noop"], "chat_failed": v["chat_failed"]} for k, v in state["ladder"].items()},
        "message": {k: state["message"][k] for k in ("tick", "kind", "channel", "status")}
        if state["message"] else None,
        "last_delivery": state["last_delivery"], "paused": state["paused"], "executor": state["executor"],
        "warnings": warnings,
    }


def metrics_block(camp: pm.Campaign) -> dict:
    values = load_state(camp)["metrics"]
    return {key: round(value, 3) if isinstance(value, float) else value for key, value in values.items()}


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
