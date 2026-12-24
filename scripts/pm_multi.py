#!/usr/bin/env python3
"""Multi-campaign orchestration for progress-monitor.

Manages multi-line ACTIVE, target repository exclusivity, 1:1 session bindings
and explicit cross-harness handover with fencing, shared resource leases with
safe TTL reclamation, append-only coordination decisions, and PreToolUse
optional-skill / MCP runtime isolation.

Standard library only. Imported by pm.py, pm_watch.py, and check_campaign.py.
"""
from __future__ import annotations

import argparse
import contextlib
import fcntl
import json
import os
import re
import sys
import threading
import time
from datetime import datetime, timedelta
from pathlib import Path

import pm

HARNESSES = ("claude", "codex", "agy")
SESSIONS_FILE = "_sessions.json"
RESOURCES_DIR = "_resources"
COORD_DIR = "_coord"
COORD_FILE = "decisions.jsonl"
COORD_KINDS = ("conflict", "yield", "preempt", "handover-request", "decision")
DEFAULT_LEASE_TTL_S = 1800
SKILL_KNOB_FILE = "skill-activation.yaml"

_SKILL_LINE_RE = re.compile(r"^  ([A-Za-z0-9][A-Za-z0-9._-]*)\s*:")
_MCP_SERVER_RE = re.compile(r"^    server\s*:\s*([A-Za-z0-9][A-Za-z0-9._-]*)\s*(?:#.*)?$")
_SKILL_PATH_RE = re.compile(
    r"(?:^|[\s\"'`(=:,/;])skills/([A-Za-z0-9][A-Za-z0-9._-]*)(?:/|$|[\s\"'`)},;:])"
)
_HELD_ROOT_LOCKS: dict[Path, int] = {}


def _wait_briefly(seconds: float) -> None:
    threading.Event().wait(seconds)


def _merge_instance(args: argparse.Namespace) -> str | None:
    return getattr(args, "sub_instance", None) or getattr(args, "instance", None)


@contextlib.contextmanager
def root_lock(base: Path, wait: float | None = None):
    """Hold the campaigns root lock. Always acquire before any Campaign.lock()."""
    resolved = base.resolve()
    if _HELD_ROOT_LOCKS.get(resolved, 0) > 0:
        _HELD_ROOT_LOCKS[resolved] += 1
        try:
            yield
        finally:
            _HELD_ROOT_LOCKS[resolved] -= 1
        return
    timeout = float(os.environ.get("PM_LOCK_WAIT_S", "30")) if wait is None else wait
    base.mkdir(parents=True, exist_ok=True)
    lock_path = base / ".lock"
    handle = lock_path.open("a+")
    deadline = time.monotonic() + timeout
    acquired = False
    try:
        while True:
            try:
                fcntl.flock(handle, fcntl.LOCK_EX | fcntl.LOCK_NB)
                acquired = True
                break
            except OSError:
                if time.monotonic() >= deadline:
                    raise pm.Usage(f"{lock_path}: could not take the root lock in {timeout:g}s") from None
                _wait_briefly(0.05)
        _HELD_ROOT_LOCKS[resolved] = 1
        yield
    finally:
        if acquired:
            _HELD_ROOT_LOCKS.pop(resolved, None)
            try:
                fcntl.flock(handle, fcntl.LOCK_UN)
            except OSError:
                sys.stderr.write(f"[{pm.TOOL}] warning: failed to unlock {lock_path}\n")
        handle.close()


def active_instances(base: Path) -> list[str]:
    """Return deduplicated active instance names from multi-line ACTIVE."""
    active_path = base / "ACTIVE"
    if not active_path.is_file():
        return []
    names: list[str] = []
    seen: set[str] = set()
    for raw in active_path.read_text(encoding="utf-8").splitlines():
        name = raw.strip()
        if not name:
            continue
        if not pm.NAME.match(name):
            raise pm.Usage(f"{active_path}: not an instance name")
        if name not in seen:
            seen.add(name)
            names.append(name)
    return names


def write_active(base: Path, names: list[str]) -> None:
    """Atomically write multi-line ACTIVE, or remove it when empty."""
    deduped: list[str] = []
    seen: set[str] = set()
    for name in names:
        cleaned = name.strip()
        if not cleaned:
            continue
        if not pm.NAME.match(cleaned):
            raise pm.Usage(f"not an instance name: {cleaned!r}")
        if cleaned not in seen:
            seen.add(cleaned)
            deduped.append(cleaned)
    active_path = base / "ACTIVE"
    if not deduped:
        active_path.unlink(missing_ok=True)
        return
    base.mkdir(parents=True, exist_ok=True)
    temp = base / f".ACTIVE.{os.getpid()}.{time.monotonic_ns()}.tmp"
    temp.write_text("\n".join(deduped) + "\n", encoding="utf-8")
    os.replace(temp, active_path)


def add_active(base: Path, name: str) -> list[str]:
    """Idempotently add an instance name to ACTIVE under root_lock."""
    if not pm.NAME.match(name):
        raise pm.Usage(f"not an instance name: {name!r}")
    with root_lock(base):
        current = active_instances(base)
        if name not in current:
            current.append(name)
        write_active(base, current)
        return current


def remove_active(base: Path, name: str) -> list[str]:
    """Remove a single instance name from ACTIVE under root_lock."""
    with root_lock(base):
        current = [entry for entry in active_instances(base) if entry != name]
        write_active(base, current)
        return current


def resolve_instance(base: Path, instance: str | None = None) -> str:
    """Resolve the target instance: explicit flag > PM_INSTANCE > single-line ACTIVE."""
    chosen = instance or os.environ.get("PM_INSTANCE")
    if chosen:
        chosen = chosen.strip()
        if not pm.NAME.match(chosen):
            raise pm.Usage(f"not an instance name: {chosen!r}")
        return chosen
    names = active_instances(base)
    if len(names) == 1:
        return names[0]
    active_path = base / "ACTIVE"
    if not names:
        paused = pm.paused_instances(base)
        hint = (
            f"; paused: {', '.join(paused)} (resume one: {pm.pm_prefix(base)} resume <name> --reason <why>)"
            if paused
            else ""
        )
        raise pm.Usage(f"{active_path}: no active campaign{hint}")
    raise pm.Usage(
        f"{active_path}: multiple active campaigns ({', '.join(names)}); pass --instance <name> or set PM_INSTANCE"
    )


def _is_external_or_untracked(workspace: Path, resolved: Path) -> bool:
    """True when resolved is outside workspace, a nested git repo, or untracked/ignored in workspace."""
    if resolved == workspace:
        return False
    try:
        rel = resolved.relative_to(workspace)
    except ValueError:
        return True
    if (resolved / ".git").exists():
        return True
    if not (workspace / ".git").exists():
        return True
    rc, tracked = pm.git(workspace, "ls-files", "--", rel.as_posix())
    if rc == 0 and tracked:
        return False
    return True


def _canonicalize_path(base: Path, raw: str, *, allow_nested_non_git: bool = False) -> str:
    """Normalize a target path to its git toplevel or realpath."""
    workspace = Path(os.path.realpath(str(base.parent)))
    candidate = Path(raw)
    resolved = Path(os.path.realpath(str(candidate if candidate.is_absolute() else (base.parent / candidate))))
    probe = resolved if resolved.is_dir() else (resolved.parent if resolved.parent.is_dir() else None)
    if probe is not None:
        rc, out = pm.git(probe, "rev-parse", "--show-toplevel")
        if rc == 0 and out:
            top = Path(os.path.realpath(out))
            if allow_nested_non_git and top == workspace and resolved != workspace:
                if _is_external_or_untracked(workspace, resolved):
                    return str(resolved)
            return str(top)
    return str(resolved)


def canonical_targets(base: Path, decl: dict) -> list[str]:
    """Compute canonical repository target keys for a campaign declaration."""
    target = decl.get("target") or {}
    projects = target.get("projects")
    if isinstance(projects, list) and projects:
        raw_list = [str(p).strip() for p in projects if isinstance(p, str) and p.strip()]
        if raw_list:
            keys = [_canonicalize_path(base, item, allow_nested_non_git=True) for item in raw_list]
            return list(dict.fromkeys(keys))
    root_raw = str(target.get("root") or ".").strip() or "."
    workspace = Path(os.path.realpath(str(base.parent)))
    root_resolved = Path(
        os.path.realpath(str(Path(root_raw) if Path(root_raw).is_absolute() else (base.parent / root_raw)))
    )
    owns = decl.get("owns") if isinstance(decl.get("owns"), list) else target.get("owns")
    if root_resolved == workspace and isinstance(owns, list) and owns:
        raw_owns = [str(p).strip() for p in owns if isinstance(p, str) and p.strip()]
        if raw_owns:
            resolved_owns = [
                Path(os.path.realpath(str(Path(p) if Path(p).is_absolute() else (base.parent / p))))
                for p in raw_owns
            ]
            if all(_is_external_or_untracked(workspace, item) for item in resolved_owns):
                keys = [_canonicalize_path(base, item, allow_nested_non_git=True) for item in raw_owns]
                return list(dict.fromkeys(keys))
    return [_canonicalize_path(base, root_raw, allow_nested_non_git=False)]


def check_target_exclusivity(base: Path, instance: str, decl: dict) -> None:
    """Refuse when another active campaign already targets an overlapping repository."""
    mine = set(canonical_targets(base, decl))
    for other in active_instances(base):
        if other == instance:
            continue
        other_decl_path = base / other / "campaign.json"
        if not other_decl_path.is_file():
            continue
        other_decl = pm.read_json(other_decl_path)
        if not isinstance(other_decl, dict):
            continue
        overlap = sorted(mine & set(canonical_targets(base, other_decl)))
        if overlap:
            raise pm.Refused(
                "target-already-active",
                target=overlap[0],
                targets=overlap,
                active_campaign=other,
                campaign=other,
                hint=f"pause or close {other} first: {pm.pm_prefix(base)} --instance {other} pause --reason <why>",
            )


def _empty_sessions() -> dict:
    return {"schema_version": 1, "bindings": {}, "delegates": {}, "fenced": []}


def read_sessions(base: Path) -> dict:
    """Read campaigns/_sessions.json, returning an empty schema_version 1 ledger if absent."""
    path = base / SESSIONS_FILE
    if not path.is_file():
        return _empty_sessions()
    data = pm.read_json(path)
    if not isinstance(data, dict) or data.get("schema_version") != 1:
        raise pm.Usage(f"{path}: schema_version must be 1")
    bindings = data.get("bindings")
    delegates = data.get("delegates", {})
    fenced = data.get("fenced", [])
    if not isinstance(bindings, dict) or not isinstance(delegates, dict) or not isinstance(fenced, list):
        raise pm.Usage(f"{path}: malformed bindings, delegates, or fenced")
    return {"schema_version": 1, "bindings": bindings, "delegates": delegates, "fenced": fenced}


def write_sessions(base: Path, data: dict) -> None:
    pm.write_json(base / SESSIONS_FILE, data)


def session_from_env(harness: str, session: str | None) -> str:
    """Resolve session ID from argument or harness environment variable."""
    variable = {"codex": "CODEX_THREAD_ID", "claude": "CLAUDE_CODE_SESSION_ID"}.get(harness)
    resolved = session or (os.environ.get(variable) if variable else None)
    if not resolved or not str(resolved).strip():
        raise pm.Usage(
            "session bind needs --session (or run inside the session, which sets CODEX_THREAD_ID for "
            "Codex and CLAUDE_CODE_SESSION_ID for Claude Code)"
        )
    resolved = str(resolved).strip()
    if not pm.NAME.match(resolved):
        raise pm.Usage(f"not a session id: {resolved!r}")
    return resolved


def is_fenced(data: dict, harness: str, session: str, campaign: str | None = None) -> dict | None:
    """Return the fence record if (harness, session) was fenced off from campaign (or any campaign)."""
    if not session:
        return None
    for entry in data.get("fenced") or []:
        if not isinstance(entry, dict):
            continue
        if entry.get("harness") != harness or entry.get("session") != session:
            continue
        if campaign is not None and entry.get("campaign") != campaign:
            continue
        current = (data.get("bindings") or {}).get(entry.get("campaign", ""))
        if current and current.get("harness") == harness and current.get("session") == session:
            continue
        return entry
    return None


def is_session_fenced(base: Path, instance: str, harness: str, session: str) -> bool:
    return is_fenced(read_sessions(base), harness, session, campaign=instance) is not None


def _caller_session_env() -> tuple[str | None, str | None]:
    """Detect caller (harness, session) from environment variables when present."""
    pm_sess = os.environ.get("PM_SESSION")
    pm_harness = os.environ.get("PM_HARNESS")
    if pm_sess:
        return pm_harness, pm_sess.strip()
    claude_sid = os.environ.get("CLAUDE_CODE_SESSION_ID")
    if claude_sid:
        return "claude", claude_sid.strip()
    codex_sid = os.environ.get("CODEX_THREAD_ID")
    if codex_sid:
        return "codex", codex_sid.strip()
    return None, None


def check_session_fence(
    base: Path,
    instance: str,
    harness: str | None = None,
    session: str | None = None,
) -> None:
    """Refuse writes from a fenced session or stale PM_FENCING_TOKEN."""
    path = base / SESSIONS_FILE
    if not path.is_file():
        return
    data = read_sessions(base)
    binding = data["bindings"].get(instance)
    env_token = os.environ.get("PM_FENCING_TOKEN")
    if env_token and binding:
        try:
            given_token = int(env_token)
        except ValueError:
            raise pm.Refused("session-fenced", campaign=instance, reason="invalid-fencing-token") from None
        if given_token != int(binding.get("fencing_token") or 0):
            raise pm.Refused(
                "session-fenced",
                campaign=instance,
                given_token=given_token,
                current_token=binding.get("fencing_token"),
            )
    if session is None:
        env_harness, env_session = _caller_session_env()
        harness = harness or env_harness
        session = env_session
    if not session:
        return
    for entry in data.get("fenced") or []:
        if not isinstance(entry, dict) or entry.get("campaign") != instance:
            continue
        if entry.get("session") != session:
            continue
        if harness and entry.get("harness") != harness:
            continue
        if binding and binding.get("session") == session and (not harness or binding.get("harness") == harness):
            continue
        raise pm.Refused(
            "session-fenced",
            campaign=instance,
            harness=entry.get("harness"),
            session=session,
            current_token=binding.get("fencing_token") if binding else None,
        )


def validate_session_bind(base: Path, instance: str, harness: str, session: str) -> None:
    """Validate 1:1 session-to-campaign invariant without mutating state."""
    data = read_sessions(base)
    fenced = is_fenced(data, harness, session, campaign=instance)
    if fenced:
        raise pm.Refused("session-fenced", campaign=instance, harness=harness, session=session)
    actives = set(active_instances(base))
    for other_camp, other_binding in data["bindings"].items():
        if other_camp == instance:
            continue
        if other_binding.get("harness") == harness and other_binding.get("session") == session:
            if other_camp in actives or pm.campaign_state(pm.read_events(base / other_camp / "journey.jsonl")) == "open":
                raise pm.Refused(
                    "session-already-bound",
                    harness=harness,
                    session=session,
                    campaign=other_camp,
                )
    existing = data["bindings"].get(instance)
    if existing and (existing.get("harness") != harness or existing.get("session") != session):
        raise pm.Refused(
            "campaign-already-bound",
            campaign=instance,
            current={
                "harness": existing.get("harness"),
                "session": existing.get("session"),
                "fencing_token": existing.get("fencing_token"),
            },
            hint=(
                f"use explicit handover: {pm.pm_prefix(base)} --instance {instance} "
                f"session handover --harness {harness} --session {session} --ref <approval>"
            ),
        )


def _sync_campaign_binding(
    camp: pm.Campaign,
    binding: dict,
    *,
    sync_watch: bool,
    hold_camp_lock: bool = True,
) -> dict | None:
    """Sync monitor.json and optionally watch.json with the canonical binding."""
    import pm_watch

    watch_bound: dict | None = None

    def apply_sync() -> None:
        nonlocal watch_bound
        monitor = camp.monitor()
        monitor["session"] = binding["session"]
        camp.save_monitor(monitor)
        if sync_watch:
            state = pm_watch.load_state(camp)
            candidate = {
                "harness": binding["harness"],
                "session": binding["session"],
                "transcript": pm_watch.find_transcript(binding["harness"], binding["session"]),
                "pid": binding["pid"],
                "pid_start": binding["pid_start"],
                "pid_ns": binding["pid_ns"],
                "since": binding["updated_utc"],
            }
            candidate["opened"] = pm_watch.window_opened(state["bound"], candidate)
            state.update(
                bound=candidate,
                message=None,
                transcript=None,
                writer=None,
                nudge=None,
                last_delivery=None,
                resumed_interrupts=0,
                chat=None,
                dry=[],
                subagents={},
                earlier=[],
            )
            pm_watch.save_state(camp, state)
            pm_watch.drop_outbox(camp)
            watch_bound = candidate

    if hold_camp_lock:
        with camp.lock():
            apply_sync()
    else:
        apply_sync()
    return watch_bound


def bind_session(
    base: Path,
    instance: str,
    harness: str,
    session: str,
    pid: int | None = None,
    *,
    sync_watch: bool = True,
    executor: str = "unknown",
    camp: pm.Campaign | None = None,
    camp_locked: bool = False,
) -> tuple[dict, dict | None]:
    """Bind (harness, session) to instance with strict 1:1 invariant enforcement."""
    if harness not in HARNESSES:
        raise pm.Usage(f"unknown harness: {harness!r}")
    if not pm.NAME.match(session):
        raise pm.Usage(f"not a session id: {session!r}")
    import pm_watch

    with root_lock(base):
        target_camp = camp if camp is not None else pm.Campaign(base, executor, instance=instance)
        validate_session_bind(base, instance, harness, session)
        data = read_sessions(base)
        moment = pm.stamp()
        resolved_pid = pid if pid is not None else pm_watch.harness_process(harness)
        pid_start = pm.process_start(resolved_pid) if resolved_pid else None
        pid_ns = pm.pid_namespace()
        existing = data["bindings"].get(instance)
        if existing:
            binding = {
                **existing,
                "pid": resolved_pid,
                "pid_ns": pid_ns,
                "pid_start": pid_start,
                "updated_utc": moment,
            }
        else:
            prev_tokens = [
                int(entry.get("fencing_token") or 0)
                for entry in data["fenced"]
                if isinstance(entry, dict) and entry.get("campaign") == instance
            ]
            token = max(prev_tokens, default=0) + 1
            binding = {
                "campaign": instance,
                "harness": harness,
                "session": session,
                "pid": resolved_pid,
                "pid_ns": pid_ns,
                "pid_start": pid_start,
                "fencing_token": token,
                "bound_utc": moment,
                "updated_utc": moment,
                "handover": None,
            }
        data["bindings"][instance] = binding
        write_sessions(base, data)
        watch_bound = _sync_campaign_binding(
            target_camp, binding, sync_watch=sync_watch, hold_camp_lock=not camp_locked
        )
        return binding, watch_bound


def unbind_session(base: Path, instance: str) -> dict | None:
    """Remove instance binding and its delegates from _sessions.json."""
    with root_lock(base):
        path = base / SESSIONS_FILE
        if not path.is_file():
            return None
        data = read_sessions(base)
        removed = data["bindings"].pop(instance, None)
        remaining_delegates = {
            key: val for key, val in data["delegates"].items() if val.get("campaign") != instance
        }
        changed = removed is not None or len(remaining_delegates) != len(data["delegates"])
        data["delegates"] = remaining_delegates
        if changed:
            write_sessions(base, data)
        return removed


def session_work_active(camp: pm.Campaign, binding: dict) -> dict:
    """Check whether the bound session process or campaign background work is still active."""
    import pm_watch

    state = pm_watch.load_state(camp) if pm_watch.watched(camp) else None
    watch_bound = state["bound"] if state and state.get("bound") else None
    proc_alive = False
    if watch_bound and watch_bound.get("session") == binding.get("session"):
        if watch_bound.get("harness") == "codex" and watch_bound.get("transcript"):
            held = pm_watch.transcript_held(watch_bound["transcript"])
            if held is True:
                proc_alive = True
        if not proc_alive and watch_bound.get("pid"):
            proc_alive = pm.record_alive(watch_bound) is not False
    if not proc_alive and binding.get("pid"):
        proc_alive = pm.record_alive(binding) is not False
    listener_alive = bool(state and pm.record_alive(state.get("listener")) is True)
    groups = [g["group"] for g in camp.decl["groups"]] + [pm.FINAL]
    running_gates = [name for name in groups if pm.running_elsewhere(camp.gate(name))]
    worker_running = False
    waits_count = 0
    if state:
        worker = state.get("worker")
        if worker:
            worker_running = bool(worker.get("intent")) or pm_watch.probe_worker(camp, worker)["running"]
        waits_count = len(pm_watch.live_waits(state, pm.stamp()))
    session_live = proc_alive or listener_alive
    return {
        "active": bool(session_live or running_gates or worker_running or waits_count),
        "session_alive": session_live,
        "running_gates": running_gates,
        "worker_running": worker_running,
        "live_waits": waits_count,
    }


def _handover_yield_text(base: Path, instance: str, binding: dict) -> str:
    handover = binding.get("handover") or {}
    to_h = handover.get("to_harness", "?")
    to_s = handover.get("to_session", "?")
    ref = handover.get("ref", "")
    return (
        f"[{pm.TOOL}] 캠페인 {instance}의 소유권 인계 요청({to_h}:{to_s}, 근거: {ref})이 접수되었다. "
        f"진행 중 작업을 즉시 멈추고 `{pm.pm_prefix(base, instance)} session yield "
        f"--harness {binding['harness']} --session {binding['session']}`를 실행해 양보한다."
    )


def handover_notice(base: Path, instance: str, harness: str, session: str) -> str | None:
    """Return immediate stop-and-yield text if (harness, session) has a pending handover request."""
    path = base / SESSIONS_FILE
    if not path.is_file() or not session:
        return None
    data = read_sessions(base)
    binding = data["bindings"].get(instance)
    if not binding or binding.get("harness") != harness or binding.get("session") != session:
        return None
    handover = binding.get("handover")
    if isinstance(handover, dict) and handover.get("status") == "requested":
        return _handover_yield_text(base, instance, binding)
    return None


def cmd_session_bind(base: Path, executor: str, args: argparse.Namespace) -> dict:
    instance = resolve_instance(base, _merge_instance(args))
    session = session_from_env(args.harness, args.session)
    binding, _ = bind_session(
        base,
        instance,
        args.harness,
        session,
        pid=args.pid,
        sync_watch=True,
        executor=executor,
    )
    return {"ok": True, "binding": binding}


def cmd_session_unbind(base: Path, executor: str, args: argparse.Namespace) -> dict:
    instance = resolve_instance(base, _merge_instance(args))
    removed = unbind_session(base, instance)
    return {"ok": True, "unbound": instance, "previous": removed}


def cmd_session_list(base: Path, executor: str, args: argparse.Namespace) -> dict:
    data = read_sessions(base)
    return {
        "ok": True,
        "active": active_instances(base),
        "bindings": data["bindings"],
        "delegates": data["delegates"],
        "fenced": data["fenced"],
    }


def cmd_session_bind_delegate(base: Path, executor: str, args: argparse.Namespace) -> dict:
    instance = resolve_instance(base, _merge_instance(args))
    session = (args.session or "").strip()
    if not session or "*" in session or not pm.NAME.match(session):
        raise pm.Usage(f"delegate session must be an explicit session id (no wildcards): {session!r}")
    with root_lock(base):
        data = read_sessions(base)
        parent = data["bindings"].get(instance)
        if not parent:
            raise pm.Refused("campaign-not-bound", campaign=instance, hint="bind the parent session first")
        actives = set(active_instances(base))
        for other_camp, other_binding in data["bindings"].items():
            if other_camp != instance and other_camp in actives:
                if other_binding.get("harness") == args.harness and other_binding.get("session") == session:
                    raise pm.Refused(
                        "session-already-bound",
                        harness=args.harness,
                        session=session,
                        campaign=other_camp,
                    )
        key = f"{args.harness}:{session}"
        existing_del = data["delegates"].get(key)
        if existing_del and existing_del.get("campaign") != instance and existing_del.get("campaign") in actives:
            raise pm.Refused(
                "delegate-already-bound",
                harness=args.harness,
                session=session,
                campaign=existing_del.get("campaign"),
            )
        record = {
            "campaign": instance,
            "harness": args.harness,
            "session": session,
            "parent_session": parent["session"],
            "bound_utc": pm.stamp(),
        }
        data["delegates"][key] = record
        write_sessions(base, data)
    return {"ok": True, "delegate": record}


def cmd_session_yield(base: Path, executor: str, args: argparse.Namespace) -> dict:
    instance = resolve_instance(base, _merge_instance(args))
    session = session_from_env(args.harness, args.session)
    with root_lock(base):
        data = read_sessions(base)
        binding = data["bindings"].get(instance)
        if not binding or (binding.get("harness"), binding.get("session")) != (args.harness, session):
            raise pm.Refused("not-session-owner", campaign=instance, harness=args.harness, session=session)
        moment = pm.stamp()
        handover = binding.get("handover")
        if isinstance(handover, dict):
            handover["yielded_utc"] = moment
            handover["yielded_by"] = f"{args.harness}:{session}"
            handover["status"] = "yielded"
        else:
            binding["handover"] = {
                "status": "yielded",
                "yielded_utc": moment,
                "yielded_by": f"{args.harness}:{session}",
            }
        binding["updated_utc"] = moment
        write_sessions(base, data)
        camp = pm.Campaign(base, executor, instance=instance)
        with camp.lock():
            camp.emit("session-yield", harness=args.harness, session=session)
    return {
        "ok": True,
        "outcome": "yielded",
        "campaign": instance,
        "harness": args.harness,
        "session": session,
        "handover": binding["handover"],
    }


def _deliver_handover_notice(camp: pm.Campaign, old_binding: dict, notice: str) -> str | None:
    """Deliver a handover stop-and-yield notice to the old session's harness channel."""
    import pm_watch

    if old_binding["harness"] == "codex":
        try:
            return pm_watch.queue_message(camp, old_binding["session"], notice)
        except (OSError, pm.Usage) as exc:
            return f"{type(exc).__name__}: {exc}"
    pm.write_json(
        camp.dir / pm_watch.OUTBOX_FILE,
        {"tick": 0, "kind": "handover-request", "message": notice, "utc": pm.stamp()},
    )
    return None


def cmd_session_handover(base: Path, executor: str, args: argparse.Namespace) -> dict:
    ref = (args.ref or "").strip()
    if not ref:
        raise pm.Refused("handover-approval-required", hint="explicit handover requires --ref <approval>")
    instance = resolve_instance(base, _merge_instance(args))
    new_harness = args.harness
    new_session = session_from_env(new_harness, args.session)
    subaction = args.subaction
    mode = args.mode
    import pm_watch

    with root_lock(base):
        data = read_sessions(base)
        old = data["bindings"].get(instance)
        if not old:
            raise pm.Refused("campaign-not-bound", campaign=instance, hint="use `session bind` for an unbound campaign")
        actives = set(active_instances(base))
        for other_camp, other_binding in data["bindings"].items():
            if other_camp != instance and other_camp in actives:
                if other_binding.get("harness") == new_harness and other_binding.get("session") == new_session:
                    raise pm.Refused(
                        "session-already-bound",
                        harness=new_harness,
                        session=new_session,
                        campaign=other_camp,
                    )
        camp = pm.Campaign(base, executor, instance=instance)
        work = session_work_active(camp, old)
        pending = old.get("handover") if isinstance(old.get("handover"), dict) else None
        yielded = bool(pending and pending.get("status") == "yielded")

        wants_request = (
            subaction == "request"
            or (subaction is None and mode == "live")
            or (subaction is None and mode == "auto" and work["active"] and not yielded)
        )
        if wants_request:
            moment = pm.stamp()
            old["handover"] = {
                "to_harness": new_harness,
                "to_session": new_session,
                "to_pid": args.pid,
                "ref": ref,
                "requested_utc": moment,
                "yielded_utc": None,
                "yielded_by": None,
                "status": "requested",
            }
            old["updated_utc"] = moment
            write_sessions(base, data)
            notice = _handover_yield_text(base, instance, old)
            decision = append_coord_decision(
                base,
                executor,
                to=instance,
                kind="handover-request",
                text=(
                    f"handover requested for {instance}: "
                    f"{old['harness']}:{old['session']} -> {new_harness}:{new_session}"
                ),
                ref=ref,
                from_campaign=instance,
            )
            delivery_error = _deliver_handover_notice(camp, old, notice)
            with camp.lock():
                camp.emit(
                    "session-handover-request",
                    from_harness=old["harness"],
                    from_session=old["session"],
                    to_harness=new_harness,
                    to_session=new_session,
                    ref=ref,
                )
            return {
                "ok": True,
                "outcome": "handover-requested",
                "campaign": instance,
                "from": {"harness": old["harness"], "session": old["session"]},
                "to": {"harness": new_harness, "session": new_session},
                "work": work,
                "handover": old["handover"],
                "decision": decision,
                "delivery_error": delivery_error,
            }

        if subaction == "complete":
            if pending and pending.get("to_harness") and (
                pending.get("to_harness") != new_harness or pending.get("to_session") != new_session
            ):
                raise pm.Refused(
                    "handover-target-mismatch",
                    expected={"harness": pending.get("to_harness"), "session": pending.get("to_session")},
                    given={"harness": new_harness, "session": new_session},
                )
            if work["session_alive"] and not yielded:
                raise pm.Refused(
                    "handover-waiting-yield",
                    campaign=instance,
                    work=work,
                    hint="old session must run `session yield` or exit first",
                )
        elif mode == "dead" and work["active"]:
            raise pm.Refused(
                "handover-work-active",
                campaign=instance,
                work=work,
                hint="old session or work is still active; run `session handover request`",
            )
        if work["running_gates"] or work["worker_running"] or work["live_waits"]:
            raise pm.Refused(
                "handover-work-active",
                campaign=instance,
                work=work,
                hint="wait for active gate, worker, or wait targets to finish",
            )

        old_token = int(old.get("fencing_token") or 1)
        new_token = old_token + 1
        moment = pm.stamp()
        if (old["harness"], old["session"]) != (new_harness, new_session):
            data["fenced"].append(
                {
                    "campaign": instance,
                    "harness": old["harness"],
                    "session": old["session"],
                    "fencing_token": old_token,
                    "fenced_utc": moment,
                }
            )
        data["fenced"] = [
            entry
            for entry in data["fenced"]
            if not (
                isinstance(entry, dict)
                and entry.get("campaign") == instance
                and entry.get("harness") == new_harness
                and entry.get("session") == new_session
            )
        ]
        data["delegates"] = {
            key: val for key, val in data["delegates"].items() if val.get("campaign") != instance
        }
        resolved_pid = args.pid if args.pid is not None else pm_watch.harness_process(new_harness)
        new_binding = {
            "campaign": instance,
            "harness": new_harness,
            "session": new_session,
            "pid": resolved_pid,
            "pid_ns": pm.pid_namespace(),
            "pid_start": pm.process_start(resolved_pid) if resolved_pid else None,
            "fencing_token": new_token,
            "bound_utc": moment,
            "updated_utc": moment,
            "handover": None,
        }
        data["bindings"][instance] = new_binding
        write_sessions(base, data)
        with camp.lock():
            _sync_campaign_binding(camp, new_binding, sync_watch=True, hold_camp_lock=False)
            camp.emit(
                "session-handover",
                from_harness=old["harness"],
                from_session=old["session"],
                to_harness=new_harness,
                to_session=new_session,
                fencing_token=new_token,
                ref=ref,
                path="live" if yielded else "dead",
            )
        return {
            "ok": True,
            "outcome": "handed-over",
            "campaign": instance,
            "fencing_token": new_token,
            "from": {"harness": old["harness"], "session": old["session"]},
            "to": {"harness": new_harness, "session": new_session},
            "binding": new_binding,
        }


def _lease_path(base: Path, resource: str) -> Path:
    if not pm.NAME.match(resource):
        raise pm.Usage(f"not a resource name: {resource!r}")
    return base / RESOURCES_DIR / f"{resource}.lease.json"


def holder_live(holder: dict | None) -> bool:
    """True when the lease holder's process, systemd unit, or remote_ref is still active."""
    if not isinstance(holder, dict):
        return False
    if holder.get("pid"):
        if pm.record_alive(holder) is not False:
            return True
    if holder.get("unit"):
        import pm_watch

        if pm_watch.unit_state(str(holder["unit"])) != "ended":
            return True
    remote_ref = holder.get("remote_ref")
    if isinstance(remote_ref, str) and remote_ref.strip():
        ref = remote_ref.strip()
        looks_like_path = ref.startswith(("/", "./", "../")) or ("/" in ref and Path(ref).parent.exists())
        if looks_like_path:
            return Path(ref).exists()
        return True
    return False


def lease_expired(lease: dict, moment: datetime | None = None) -> bool:
    exp = pm.parse_time(lease.get("expires_utc"))
    if exp is None:
        return False
    return (moment or pm.now()) >= exp


def _lease_ttl_seconds(args: argparse.Namespace) -> float:
    if args.ttl_seconds is not None and args.ttl_minutes is not None:
        raise pm.Usage("use either --ttl-seconds or --ttl-minutes, not both")
    if args.ttl_seconds is not None:
        if args.ttl_seconds <= 0:
            raise pm.Usage("--ttl-seconds must be positive")
        return float(args.ttl_seconds)
    if args.ttl_minutes is not None:
        if args.ttl_minutes <= 0:
            raise pm.Usage("--ttl-minutes must be positive")
        return float(args.ttl_minutes) * 60.0
    return float(DEFAULT_LEASE_TTL_S)


def _queue_insert(
    queue: list[dict],
    campaign: str,
    cell: str,
    priority: int,
    requested_utc: str,
) -> tuple[list[dict], int]:
    cleaned = [entry for entry in queue if isinstance(entry, dict) and entry.get("campaign") != campaign]
    cleaned.append({"campaign": campaign, "cell": cell, "priority": priority, "requested_utc": requested_utc})
    cleaned.sort(key=lambda item: (-int(item.get("priority") or 0), str(item.get("requested_utc") or "")))
    position = next(idx for idx, item in enumerate(cleaned, 1) if item.get("campaign") == campaign)
    return cleaned, position


def _annotate_lease(lease: dict) -> dict:
    holder = lease.get("holder")
    return {
        **lease,
        "expired": lease_expired(lease) if holder else False,
        "holder_live": holder_live(holder) if holder else False,
    }


def list_resources(base: Path) -> list[dict]:
    folder = base / RESOURCES_DIR
    if not folder.is_dir():
        return []
    items = []
    for path in sorted(folder.glob("*.lease.json")):
        data = pm.read_json(path)
        if isinstance(data, dict):
            items.append(_annotate_lease(data))
    return items


def campaign_resources(base: Path, instance: str) -> dict:
    holding, queued = [], []
    for item in list_resources(base):
        holder = item.get("holder")
        if isinstance(holder, dict) and holder.get("campaign") == instance:
            holding.append(
                {
                    "resource": item.get("resource"),
                    "cell": holder.get("cell"),
                    "expires_utc": item.get("expires_utc"),
                    "expired": item.get("expired"),
                }
            )
        for pos, waiter in enumerate(item.get("queue") or [], 1):
            if isinstance(waiter, dict) and waiter.get("campaign") == instance:
                queued.append(
                    {
                        "resource": item.get("resource"),
                        "cell": waiter.get("cell"),
                        "priority": waiter.get("priority"),
                        "queue_pos": pos,
                    }
                )
    return {"holding": holding, "queued": queued}


def cmd_resource_lease(base: Path, executor: str, args: argparse.Namespace) -> dict:
    path = _lease_path(base, args.resource)
    instance = resolve_instance(base, _merge_instance(args))
    if not args.cell or not pm.NAME.match(args.cell):
        raise pm.Usage(f"not a cell name: {args.cell!r}")
    ttl_s = _lease_ttl_seconds(args)
    with root_lock(base):
        check_session_fence(base, instance)
        sessions = read_sessions(base)
        binding = sessions["bindings"].get(instance) or {}
        moment = pm.now()
        now_iso = pm.stamp(moment)
        exp_iso = pm.stamp(moment + timedelta(seconds=ttl_s))
        existing = pm.read_json(path) if path.is_file() else None
        new_holder = {
            "campaign": instance,
            "cell": args.cell,
            "harness": binding.get("harness"),
            "session": binding.get("session"),
            "pid": args.pid,
            "pid_ns": pm.pid_namespace() if args.pid else None,
            "pid_start": pm.process_start(args.pid) if args.pid else None,
            "unit": args.unit,
            "remote_ref": args.remote_ref,
        }
        if not isinstance(existing, dict) or not existing.get("holder"):
            queue = [
                q for q in ((existing or {}).get("queue") or [])
                if isinstance(q, dict) and q.get("campaign") != instance
            ]
            lease = {
                "schema_version": 1,
                "resource": args.resource,
                "holder": new_holder,
                "acquired_utc": now_iso,
                "heartbeat_utc": now_iso,
                "expires_utc": exp_iso,
                "queue": queue,
            }
            pm.write_json(path, lease)
            return {"ok": True, "outcome": "leased", "resource": args.resource, "lease": _annotate_lease(lease)}

        current_holder = existing["holder"]
        if current_holder.get("campaign") == instance:
            merged_holder = {
                **current_holder,
                "cell": args.cell,
                "harness": binding.get("harness") or current_holder.get("harness"),
                "session": binding.get("session") or current_holder.get("session"),
            }
            if args.pid is not None:
                merged_holder.update(
                    pid=args.pid,
                    pid_ns=pm.pid_namespace(),
                    pid_start=pm.process_start(args.pid),
                )
            if args.unit is not None:
                merged_holder["unit"] = args.unit
            if args.remote_ref is not None:
                merged_holder["remote_ref"] = args.remote_ref
            existing["holder"] = merged_holder
            existing["heartbeat_utc"] = now_iso
            existing["expires_utc"] = exp_iso
            pm.write_json(path, existing)
            return {"ok": True, "outcome": "renewed", "resource": args.resource, "lease": _annotate_lease(existing)}

        if not lease_expired(existing, moment):
            queue, pos = _queue_insert(existing.get("queue") or [], instance, args.cell, args.priority, now_iso)
            existing["queue"] = queue
            pm.write_json(path, existing)
            raise pm.Refused(
                "resource-busy",
                resource=args.resource,
                holder=current_holder,
                expires_utc=existing.get("expires_utc"),
                queue_pos=pos,
                queue=queue,
            )

        if holder_live(current_holder):
            queue, pos = _queue_insert(existing.get("queue") or [], instance, args.cell, args.priority, now_iso)
            existing["queue"] = queue
            pm.write_json(path, existing)
            raise pm.Refused(
                "resource-expired-but-live",
                resource=args.resource,
                holder=current_holder,
                expires_utc=existing.get("expires_utc"),
                queue_pos=pos,
                hint="holder is still alive; wait, ask holder to yield, or release with --force-ref <approval>",
            )

        queue = [q for q in (existing.get("queue") or []) if isinstance(q, dict) and q.get("campaign") != instance]
        lease = {
            "schema_version": 1,
            "resource": args.resource,
            "holder": new_holder,
            "acquired_utc": now_iso,
            "heartbeat_utc": now_iso,
            "expires_utc": exp_iso,
            "queue": queue,
        }
        pm.write_json(path, lease)
        if (base / instance / "campaign.json").is_file():
            camp = pm.Campaign(base, executor, instance=instance)
            with camp.lock():
                camp.emit(
                    "resource-reclaimed",
                    resource=args.resource,
                    from_campaign=current_holder.get("campaign"),
                    from_cell=current_holder.get("cell"),
                    to_campaign=instance,
                    to_cell=args.cell,
                )
        return {
            "ok": True,
            "outcome": "reclaimed-and-leased",
            "resource": args.resource,
            "reclaimed_from": current_holder,
            "lease": _annotate_lease(lease),
        }


def cmd_resource_heartbeat(base: Path, executor: str, args: argparse.Namespace) -> dict:
    path = _lease_path(base, args.resource)
    instance = resolve_instance(base, _merge_instance(args))
    ttl_s = _lease_ttl_seconds(args)
    with root_lock(base):
        check_session_fence(base, instance)
        if not path.is_file():
            raise pm.Refused("not-resource-holder", resource=args.resource, campaign=instance, holder=None)
        lease = pm.read_json(path)
        holder = lease.get("holder") if isinstance(lease, dict) else None
        if not isinstance(holder, dict) or holder.get("campaign") != instance:
            raise pm.Refused("not-resource-holder", resource=args.resource, campaign=instance, holder=holder)
        moment = pm.now()
        lease["heartbeat_utc"] = pm.stamp(moment)
        lease["expires_utc"] = pm.stamp(moment + timedelta(seconds=ttl_s))
        pm.write_json(path, lease)
        return {"ok": True, "outcome": "renewed", "resource": args.resource, "lease": _annotate_lease(lease)}


def cmd_resource_release(base: Path, executor: str, args: argparse.Namespace) -> dict:
    path = _lease_path(base, args.resource)
    force_ref = args.force_ref.strip() if isinstance(args.force_ref, str) else None
    if args.force_ref is not None and not force_ref:
        raise pm.Usage("--force-ref must be non-empty")
    instance = _merge_instance(args)
    if not force_ref:
        instance = resolve_instance(base, instance)
    with root_lock(base):
        if instance:
            check_session_fence(base, instance)
        if not path.is_file():
            return {"ok": True, "outcome": "already-free", "resource": args.resource}
        lease = pm.read_json(path)
        holder = lease.get("holder") if isinstance(lease, dict) else None
        if not isinstance(holder, dict):
            return {"ok": True, "outcome": "already-free", "resource": args.resource}
        if not force_ref and holder.get("campaign") != instance:
            raise pm.Refused("not-resource-holder", resource=args.resource, campaign=instance, holder=holder)
        queue = lease.get("queue") or []
        next_waiter = queue[0] if queue else None
        if queue:
            lease["holder"] = None
            lease["acquired_utc"] = None
            lease["heartbeat_utc"] = None
            lease["expires_utc"] = None
            lease["last_released"] = {
                "by": holder.get("campaign"),
                "utc": pm.stamp(),
                "reason": args.reason,
                "force_ref": force_ref,
            }
            pm.write_json(path, lease)
        else:
            path.unlink(missing_ok=True)
        return {
            "ok": True,
            "outcome": "released",
            "resource": args.resource,
            "released_from": holder,
            "next_waiter": next_waiter,
            "reason": args.reason,
            "force_ref": force_ref,
        }


def cmd_resource_yield(base: Path, executor: str, args: argparse.Namespace) -> dict:
    path = _lease_path(base, args.resource)
    if not pm.NAME.match(args.to):
        raise pm.Usage(f"not a campaign name: {args.to!r}")
    reason = (args.reason or "").strip()
    if not reason:
        raise pm.Usage("resource yield needs --reason")
    instance = resolve_instance(base, _merge_instance(args))
    with root_lock(base):
        check_session_fence(base, instance)
        if not path.is_file():
            raise pm.Refused("not-resource-holder", resource=args.resource, campaign=instance, holder=None)
        lease = pm.read_json(path)
        holder = lease.get("holder") if isinstance(lease, dict) else None
        if not isinstance(holder, dict) or holder.get("campaign") != instance:
            raise pm.Refused("not-resource-holder", resource=args.resource, campaign=instance, holder=holder)
        decision = append_coord_decision(
            base,
            executor,
            to=args.to,
            kind="yield",
            text=f"yielded resource {args.resource} from {instance} to {args.to}: {reason}",
            ref=args.ref,
            from_campaign=instance,
            resource=args.resource,
        )
        queue = [q for q in (lease.get("queue") or []) if isinstance(q, dict)]
        target_entry = next((q for q in queue if q.get("campaign") == args.to), None)
        others = [q for q in queue if q.get("campaign") != args.to]
        if target_entry is not None:
            queue = [target_entry, *others]
        if queue:
            lease["holder"] = None
            lease["acquired_utc"] = None
            lease["heartbeat_utc"] = None
            lease["expires_utc"] = None
            lease["queue"] = queue
            lease["last_released"] = {
                "by": instance,
                "to": args.to,
                "utc": pm.stamp(),
                "reason": reason,
            }
            pm.write_json(path, lease)
        else:
            path.unlink(missing_ok=True)
        return {
            "ok": True,
            "outcome": "yielded",
            "resource": args.resource,
            "from": instance,
            "to": args.to,
            "reason": reason,
            "decision": decision,
        }


def cmd_resource_list(base: Path, executor: str, args: argparse.Namespace) -> dict:
    return {"ok": True, "resources": list_resources(base)}


def cmd_resource_status(base: Path, executor: str, args: argparse.Namespace) -> dict:
    if not args.resource:
        return {"ok": True, "resources": list_resources(base)}
    path = _lease_path(base, args.resource)
    if not path.is_file():
        return {"ok": True, "resource": args.resource, "state": "free", "lease": None}
    lease = pm.read_json(path)
    annotated = _annotate_lease(lease) if isinstance(lease, dict) else None
    state = "leased" if annotated and annotated.get("holder") else "free"
    return {"ok": True, "resource": args.resource, "state": state, "lease": annotated}


def coord_path(base: Path) -> Path:
    return base / COORD_DIR / COORD_FILE


def read_coord_decisions(base: Path) -> list[dict]:
    """Read append-only coordination decisions, folding ack records into each decision's acks list."""
    path = coord_path(base)
    if not path.is_file():
        return []
    decisions: list[dict] = []
    by_id: dict[str, dict] = {}
    for raw in path.read_text(encoding="utf-8").splitlines():
        if not raw.strip():
            continue
        try:
            entry = json.loads(raw)
        except json.JSONDecodeError:
            continue
        if not isinstance(entry, dict):
            continue
        if entry.get("type") == "ack":
            target = by_id.get(str(entry.get("id") or ""))
            if target is not None:
                target["acks"].append(
                    {
                        "campaign": entry.get("campaign"),
                        "by": entry.get("by"),
                        "utc": entry.get("utc"),
                    }
                )
            continue
        ident = str(entry.get("id") or "")
        if not ident:
            continue
        folded = {**entry, "acks": list(entry.get("acks") or [])}
        decisions.append(folded)
        by_id[ident] = folded
    return decisions


def append_coord_decision(
    base: Path,
    executor: str,
    to: str,
    kind: str,
    text: str,
    ref: str | None = None,
    *,
    from_campaign: str | None = None,
    resource: str | None = None,
) -> dict:
    if kind not in COORD_KINDS:
        raise pm.Usage(f"coord kind must be one of {', '.join(COORD_KINDS)}")
    if not text.strip():
        raise pm.Usage("coord add needs non-empty --text")
    if to != "all" and not pm.NAME.match(to):
        raise pm.Usage(f"invalid --to target: {to!r}")
    with root_lock(base):
        existing = read_coord_decisions(base)
        ident = f"d{len(existing) + 1}"
        entry: dict[str, object] = {
            "id": ident,
            "utc": pm.stamp(),
            "by": executor,
            "campaigns": ["all"] if to == "all" else [to],
            "kind": kind,
            "text": text.strip(),
            "refs": [ref.strip()] if isinstance(ref, str) and ref.strip() else [],
        }
        if from_campaign:
            entry["from"] = from_campaign
        if resource:
            entry["resource"] = resource
        path = coord_path(base)
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("a", encoding="utf-8") as handle:
            handle.write(json.dumps(entry, ensure_ascii=False) + "\n")
        return {**entry, "acks": []}


def cmd_coord_add(base: Path, executor: str, args: argparse.Namespace) -> dict:
    from_camp = _merge_instance(args)
    if not from_camp:
        actives = active_instances(base)
        from_camp = actives[0] if len(actives) == 1 else None
    entry = append_coord_decision(
        base,
        executor,
        to=args.to,
        kind=args.kind,
        text=args.text,
        ref=args.ref,
        from_campaign=from_camp,
    )
    return {"ok": True, "decision": entry}


def cmd_coord_ack(base: Path, executor: str, args: argparse.Namespace) -> dict:
    ident = args.id.strip()
    camp_id = _merge_instance(args)
    if not camp_id:
        actives = active_instances(base)
        camp_id = actives[0] if len(actives) == 1 else "unknown"
    with root_lock(base):
        existing = read_coord_decisions(base)
        if not any(item.get("id") == ident for item in existing):
            raise pm.Refused("unknown-decision", id=ident)
        ack = {"type": "ack", "id": ident, "utc": pm.stamp(), "by": executor, "campaign": camp_id}
        path = coord_path(base)
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("a", encoding="utf-8") as handle:
            handle.write(json.dumps(ack, ensure_ascii=False) + "\n")
    return {"ok": True, "acked": ident, "campaign": camp_id, "utc": ack["utc"]}


def cmd_coord_list(base: Path, executor: str, args: argparse.Namespace) -> dict:
    items = read_coord_decisions(base)
    if args.campaign:
        items = [
            d for d in items
            if "all" in (d.get("campaigns") or [])
            or args.campaign in (d.get("campaigns") or [])
            or d.get("from") == args.campaign
        ]
    if args.kind:
        items = [d for d in items if d.get("kind") == args.kind]
    if args.unacked:
        if args.campaign:
            items = [
                d for d in items
                if not any(a.get("campaign") == args.campaign for a in (d.get("acks") or []))
            ]
        else:
            items = [d for d in items if not (d.get("acks") or [])]
    return {"ok": True, "decisions": items}


def parse_skill_activation_yaml(root: Path) -> tuple[set[str], dict[str, str]]:
    """Parse skill-activation.yaml (skills set and mcp server map) using stdlib only."""
    path = root / SKILL_KNOB_FILE
    if not path.is_file():
        return set(), {}
    optional: set[str] = set()
    mcp_servers: dict[str, str] = {}
    section: str | None = None
    current_mcp_skill: str | None = None
    for line in path.read_text(encoding="utf-8").splitlines():
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        if not line.startswith(" "):
            key = line.split(":", 1)[0].strip()
            section = key if key in ("skills", "mcp") else None
            current_mcp_skill = None
            continue
        if section == "skills":
            match = _SKILL_LINE_RE.match(line)
            if match:
                optional.add(match.group(1))
        elif section == "mcp":
            skill_match = _SKILL_LINE_RE.match(line)
            if skill_match and not line.startswith("    "):
                current_mcp_skill = skill_match.group(1)
                continue
            if current_mcp_skill:
                srv_match = _MCP_SERVER_RE.match(line)
                if srv_match:
                    mcp_servers[current_mcp_skill] = srv_match.group(1)
    return optional, mcp_servers


def _knob_root(base: Path) -> Path:
    if (base.parent / SKILL_KNOB_FILE).is_file():
        return base.parent
    if base.resolve() == (pm.REPO / "campaigns").resolve() and (pm.REPO / SKILL_KNOB_FILE).is_file():
        return pm.REPO
    return base.parent


def campaign_allowed_skills(base: Path, instance: str) -> dict[str, dict]:
    """Read a campaign's activation.json (both 1.6.0 manifest and 1.5.0 open formats)."""
    path = base / instance / "activation.json"
    if not path.is_file():
        return {}
    data = pm.read_json(path, {})
    if not isinstance(data, dict):
        return {}
    state = data.get("state")
    mode = data.get("mode")
    if state in ("paused", "closed"):
        return {}
    if state != "open" and mode != "manifest":
        return {}
    requested = data.get("requested")
    if not isinstance(requested, list):
        return {}
    manifest = data.get("manifest") if isinstance(data.get("manifest"), dict) else {}
    result: dict[str, dict] = {}
    for skill in requested:
        if not isinstance(skill, str) or not pm.NAME.match(skill):
            continue
        entry = manifest.get(skill)
        if isinstance(entry, dict):
            result[skill] = entry
        else:
            result[skill] = {"entrypoint": str(base.parent / "skills" / skill / "SKILL.md")}
    return result


def resolve_session_campaign(
    base: Path,
    harness: str,
    payload: dict,
) -> tuple[str | None, dict | None, dict | None]:
    """Resolve (campaign_id, binding, fence_entry) for a hook payload."""
    actives = active_instances(base)
    active_set = set(actives)
    data = read_sessions(base)
    worker_inst = os.environ.get("PM_INSTANCE")
    if os.environ.get("PM_WORKER") and worker_inst and worker_inst in active_set:
        return worker_inst, data["bindings"].get(worker_inst), None

    session = str(payload.get("session_id") or payload.get("conversationId") or "").strip()
    if not session:
        return None, None, None

    for camp_id, binding in data["bindings"].items():
        if camp_id in active_set and binding.get("harness") == harness and binding.get("session") == session:
            return camp_id, binding, None

    delegate = data["delegates"].get(f"{harness}:{session}")
    if isinstance(delegate, dict) and delegate.get("campaign") in active_set:
        camp_id = str(delegate["campaign"])
        return camp_id, data["bindings"].get(camp_id), None

    if harness == "codex":
        import pm_watch

        transcript = payload.get("transcript_path") or payload.get("transcriptPath")
        if not transcript and pm.NAME.match(session):
            transcript = pm_watch.find_transcript("codex", session)
        if transcript:
            meta = pm_watch.session_meta(Path(str(transcript)))
            parent_sid = meta.get("parent_thread_id") or meta.get("session_id")
            if parent_sid and parent_sid != session:
                for camp_id, binding in data["bindings"].items():
                    if (
                        camp_id in active_set
                        and binding.get("harness") == "codex"
                        and binding.get("session") == parent_sid
                    ):
                        return camp_id, binding, None

    fenced = is_fenced(data, harness, session)
    if fenced and fenced.get("campaign") in active_set:
        return str(fenced["campaign"]), None, fenced

    return None, None, None


def _collect_strings(value: object, depth: int = 0) -> list[str]:
    if depth > 8:
        return []
    if isinstance(value, str):
        return [value]
    if isinstance(value, dict):
        found: list[str] = []
        for item in value.values():
            found.extend(_collect_strings(item, depth + 1))
        return found
    if isinstance(value, list):
        found = []
        for item in value:
            found.extend(_collect_strings(item, depth + 1))
        return found
    return []


def _extract_tool_name(payload: dict) -> str:
    tool_call = payload.get("toolCall") if isinstance(payload.get("toolCall"), dict) else {}
    tool_info = payload.get("tool_info") if isinstance(payload.get("tool_info"), dict) else {}
    raw = (
        payload.get("tool_name")
        or payload.get("toolName")
        or tool_call.get("name")
        or tool_call.get("toolName")
        or payload.get("tool")
        or payload.get("stepType")
        or tool_info.get("tool_name")
        or ""
    )
    name = str(raw).strip()
    lower = name.lower()
    if lower.startswith("cortex_step_type_"):
        return lower[len("cortex_step_type_") :]
    return lower


def _extract_tool_input(payload: dict) -> dict:
    candidates: list[object] = [
        payload.get(key) for key in ("tool_input", "toolInput", "input", "arguments", "tool_info")
    ]
    tool_call = payload.get("toolCall")
    if isinstance(tool_call, dict):
        candidates.extend([tool_call.get("args"), tool_call.get("input"), tool_call.get("arguments")])
    for val in candidates:
        if isinstance(val, dict):
            return val
        if isinstance(val, str) and val.strip():
            try:
                parsed = json.loads(val)
                if isinstance(parsed, dict):
                    return parsed
            except json.JSONDecodeError:
                return {"raw": val}
    return {}


def _extract_mcp_server(payload: dict, tool_input: dict) -> str | None:
    containers = [tool_input, payload]
    for nested_key in ("mcpTool", "mcp_tool", "mcp"):
        nested = tool_input.get(nested_key)
        if isinstance(nested, dict):
            containers.append(nested)
        top_nested = payload.get(nested_key)
        if isinstance(top_nested, dict):
            containers.append(top_nested)
    for box in containers:
        for key in ("ServerName", "serverName", "server_name", "server", "mcpServer", "mcp_server"):
            val = box.get(key)
            if isinstance(val, str) and val.strip():
                return val.strip().lower()
    return None


def _is_yield_command(tool_input: dict) -> bool:
    for text in _collect_strings(tool_input):
        if "session" in text and "yield" in text:
            return True
    return False


def pre_tool_decision(base: Path, harness: str, payload: dict) -> dict | None:
    """Return {'deny': True, 'reason': ...} to block a tool call, or None to allow."""
    camp_id, binding, fence = resolve_session_campaign(base, harness, payload)
    tool_name = _extract_tool_name(payload)
    tool_input = _extract_tool_input(payload)

    if fence is not None:
        return {
            "deny": True,
            "reason": (
                f"[{pm.TOOL}] session-fenced: 캠페인 {camp_id}의 소유권이 다른 세션으로 이관되어 "
                f"이 세션의 도구 호출({tool_name or 'tool'})을 차단한다."
            ),
        }

    if binding and isinstance(binding.get("handover"), dict) and binding["handover"].get("status") == "requested":
        session = str(payload.get("session_id") or payload.get("conversationId") or "")
        if binding.get("session") == session and not _is_yield_command(tool_input):
            return {
                "deny": True,
                "reason": _handover_yield_text(base, str(camp_id), binding),
            }

    optional_skills, mcp_map = parse_skill_activation_yaml(_knob_root(base))
    if not optional_skills:
        return None

    allowed = set(campaign_allowed_skills(base, camp_id).keys()) if camp_id else set()
    denied = optional_skills - allowed
    if not denied:
        return None

    if tool_name in ("skill", "use_skill", "invoke_skill"):
        req = str(tool_input.get("skill") or tool_input.get("name") or tool_input.get("skill_name") or "").strip()
        short = req.split(":")[-1] if ":" in req else req
        if req in denied or short in denied:
            hit = req if req in denied else short
            return {
                "deny": True,
                "reason": (
                    f"[{pm.TOOL}] optional skill '{hit}' is not selected for this session "
                    f"(campaign={camp_id or 'unbound'})"
                ),
            }

    # Check direct canonical skill path references in file or shell tool arguments (Claude Bash / Codex exec_command / agy run_command).
    for text in _collect_strings(tool_input):
        for match in _SKILL_PATH_RE.finditer(text):
            skill_name = match.group(1)
            if skill_name in denied:
                return {
                    "deny": True,
                    "reason": (
                        f"[{pm.TOOL}] access to unselected optional skill path 'skills/{skill_name}/' "
                        f"is denied (campaign={camp_id or 'unbound'})"
                    ),
                }

    allowed_servers = {mcp_map[s].lower() for s in allowed if s in mcp_map}
    denied_servers = {
        mcp_map[s].lower(): s
        for s in denied
        if s in mcp_map and mcp_map[s].lower() not in allowed_servers
    }
    if denied_servers:
        for srv, skill_name in denied_servers.items():
            if tool_name.startswith(f"mcp__{srv}__") or tool_name.startswith(f"{srv}:"):
                return {
                    "deny": True,
                    "reason": (
                        f"[{pm.TOOL}] MCP server '{srv}' (optional skill '{skill_name}') "
                        f"is not selected for this session (campaign={camp_id or 'unbound'})"
                    ),
                }
        if tool_name in ("mcp_tool", "call_mcp_tool"):
            srv = _extract_mcp_server(payload, tool_input)
            if srv and srv in denied_servers:
                skill_name = denied_servers[srv]
                return {
                    "deny": True,
                    "reason": (
                        f"[{pm.TOOL}] MCP server '{srv}' (optional skill '{skill_name}') "
                        f"is not selected for this session (campaign={camp_id or 'unbound'})"
                    ),
                }

    return None


def pre_tool_hook(base: Path, harness: str, executor: str) -> None:
    """PreToolUse hook entry point. Fails open and always exits 0."""
    try:
        payload = pm.read_hook_payload()
        decision = pre_tool_decision(base, harness, payload)
        if decision and decision.get("deny"):
            reason = str(decision.get("reason") or "denied by progress-monitor")
            if harness == "agy":
                out: dict[str, object] = {"decision": "deny", "reason": reason}
            else:
                out = {
                    "hookSpecificOutput": {
                        "hookEventName": "PreToolUse",
                        "permissionDecision": "deny",
                        "permissionDecisionReason": reason,
                    }
                }
            sys.stdout.write(json.dumps(out, ensure_ascii=False) + "\n")
            sys.stdout.flush()
            return
        if harness == "agy":
            sys.stdout.write(json.dumps({"decision": "allow"}) + "\n")
            sys.stdout.flush()
    except BaseException as exc:
        pm.record_hook_failure(base, "pre-tool-hook", exc)
        if harness == "agy":
            try:
                sys.stdout.write(json.dumps({"decision": "allow"}) + "\n")
                sys.stdout.flush()
            except OSError as write_exc:
                sys.stderr.write(f"[{pm.TOOL}] pre-tool-hook allow write error: {write_exc}\n")


def add_commands(branch, leaf, arg) -> None:
    """Register session, resource, and coord subcommands on pm.py's parser."""
    inst_opt = arg("--instance", dest="sub_instance", default=None)

    session = branch("session")
    leaf(
        session,
        "bind",
        cmd_session_bind,
        inst_opt,
        arg("--harness", choices=HARNESSES, required=True),
        arg("--session", default=None),
        arg("--pid", type=int, default=None),
    )
    leaf(session, "unbind", cmd_session_unbind, inst_opt)
    leaf(session, "list", cmd_session_list)
    leaf(
        session,
        "bind-delegate",
        cmd_session_bind_delegate,
        inst_opt,
        arg("--harness", choices=HARNESSES, required=True),
        arg("--session", required=True),
    )
    leaf(
        session,
        "yield",
        cmd_session_yield,
        inst_opt,
        arg("--harness", choices=HARNESSES, required=True),
        arg("--session", default=None),
    )
    leaf(
        session,
        "handover",
        cmd_session_handover,
        arg("subaction", nargs="?", choices=("request", "complete"), default=None),
        inst_opt,
        arg("--harness", choices=HARNESSES, required=True),
        arg("--session", default=None),
        arg("--ref", default=None),
        arg("--mode", choices=("auto", "dead", "live"), default="auto"),
        arg("--pid", type=int, default=None),
    )

    resource = branch("resource")
    leaf(
        resource,
        "lease",
        cmd_resource_lease,
        arg("resource"),
        inst_opt,
        arg("--cell", required=True),
        arg("--ttl-seconds", type=float, default=None),
        arg("--ttl-minutes", type=float, default=None),
        arg("--pid", type=int, default=None),
        arg("--unit", default=None),
        arg("--remote-ref", default=None),
        arg("--priority", type=int, default=0),
    )
    leaf(
        resource,
        "heartbeat",
        cmd_resource_heartbeat,
        arg("resource"),
        inst_opt,
        arg("--ttl-seconds", type=float, default=None),
        arg("--ttl-minutes", type=float, default=None),
    )
    leaf(
        resource,
        "release",
        cmd_resource_release,
        arg("resource"),
        inst_opt,
        arg("--reason", default=None),
        arg("--force-ref", default=None),
    )
    leaf(
        resource,
        "yield",
        cmd_resource_yield,
        arg("resource"),
        inst_opt,
        arg("--to", required=True),
        arg("--reason", required=True),
        arg("--ref", default=None),
    )
    leaf(resource, "list", cmd_resource_list)
    leaf(resource, "status", cmd_resource_status, arg("resource", nargs="?", default=None))

    coord = branch("coord")
    leaf(
        coord,
        "add",
        cmd_coord_add,
        inst_opt,
        arg("--to", required=True),
        arg("--kind", choices=COORD_KINDS, required=True),
        arg("--text", required=True),
        arg("--ref", default=None),
    )
    leaf(coord, "ack", cmd_coord_ack, arg("id"), inst_opt)
    leaf(
        coord,
        "list",
        cmd_coord_list,
        arg("--campaign", default=None),
        arg("--kind", choices=COORD_KINDS, default=None),
        arg("--unacked", action="store_true"),
    )
