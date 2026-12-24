#!/usr/bin/env python3
"""Regression tests for the watcher (scripts/pm_watch.py).

Run from the package (skill) folder:
    python3 -B -m unittest tests.test_watch -v

No test waits for real time: PM_NOW moves the clock. Every external program the
watcher calls is a fake on a temporary PATH, and every home folder is temporary.
"""
from __future__ import annotations

import fcntl
import functools
import json
import os
import shlex
import shutil
import subprocess
import sys
import time
import unittest
from datetime import datetime, timedelta, timezone
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from test_pm import Sandbox, pm

FAKE = f"""#!{sys.executable}
import json, os, sys
from pathlib import Path

name, args = Path(sys.argv[0]).name, sys.argv[1:]
folder = Path(os.environ["FAKE_DIR"])
with (folder / "calls.jsonl").open("a") as handle:
    handle.write(json.dumps([name, *args]) + "\\n")
if name == "systemd-run":
    unit = next(a.split("=", 1)[1] for a in args if a.startswith("--unit="))
    (folder / ("unit-" + unit)).write_text("active")
if name == "systemctl" and "is-active" in args:
    path = folder / ("unit-" + args[-1])
    print(path.read_text() if path.is_file() else "inactive")
if name == "systemctl" and "stop" in args:
    (folder / ("unit-" + args[-1])).write_text("inactive")
"""
PROGRAMS = ("codex", "claude", "agy", "systemctl", "systemd-run", "notify-send", "powershell.exe", "crontab")
SESSION = "sess-0001"


class Watch(Sandbox):
    """A sandbox with fake programs, temporary homes, a movable clock and a Codex session record."""

    def __init__(self, case: unittest.TestCase, opened: bool = True, worker: str | None = "codex", **watch):
        self.clock = datetime.now(timezone.utc)
        self.minute = 0.0
        super().__init__(case, opened=False)
        self.fake = self.tmp / "fake"
        self.fake.mkdir()
        for name in PROGRAMS:
            (self.fake / name).write_text(FAKE, encoding="utf-8")
            (self.fake / name).chmod(0o755)
        environment = {
            "PATH": f"{self.fake}:/usr/bin:/bin", "FAKE_DIR": str(self.fake), "HOME": str(self.tmp / "home"),
            "CODEX_HOME": str(self.tmp / "codex"), "CLAUDE_CONFIG_DIR": str(self.tmp / "claude"),
            "XDG_CONFIG_HOME": str(self.tmp / "config"), "PM_NOW": self.clock.isoformat(),
        }
        patched = mock.patch.dict(os.environ, environment)
        patched.start()
        case.addCleanup(patched.stop)
        for name in ("PM_WORKER", "CODEX_THREAD_ID", "CLAUDE_CODE_SESSION_ID", "PM_CAMPAIGNS_DIR"):
            os.environ.pop(name, None)
        root = mock.patch.object(pm, "REPO", self.tmp)
        root.start()
        case.addCleanup(root.stop)
        if worker:
            watch.setdefault("worker", {"harness": worker})
        watch.setdefault("tick_minutes", 60)          # tests jump the clock; a jump past twice this is a sleep gap
        self.edit_decl(lambda d: d.update(watch=watch))
        self.window = None
        self.record = self.tmp / "codex" / "sessions" / f"rollout-{SESSION}.jsonl"
        if opened:
            self.ok("open")

    def at(self, minute: float) -> None:
        self.minute = minute
        os.environ["PM_NOW"] = (self.clock + timedelta(minutes=minute)).isoformat()

    def tick(self, minute: float | None = None) -> dict:
        if minute is not None:
            self.at(minute)
        return self.ok("watch", "tick")

    def watch(self) -> dict:
        return self.read(self.inst / "watch.json")

    def calls(self, name: str) -> list[list[str]]:
        path = self.fake / "calls.jsonl"
        lines = path.read_text(encoding="utf-8").splitlines() if path.is_file() else []
        return [call for call in map(json.loads, lines) if call[0] == name]

    def workers(self) -> list[list[str]]:
        return self.calls("systemd-run")

    def alerts(self) -> list[list[str]]:
        return self.calls("powershell.exe") + self.calls("notify-send")

    def ledger(self) -> list[dict]:
        return [json.loads(line) for line in (self.inst / "watch.jsonl").read_text(encoding="utf-8").splitlines()]

    def states(self) -> list[str]:
        return [entry["state"] for entry in self.ledger() if "state" in entry]

    def finish_worker(self, output: str = "", code: int = 0) -> None:
        worker = self.watch()["worker"]
        (self.inst / "logs").mkdir(exist_ok=True)
        (self.inst / worker["log"]).write_text(output, encoding="utf-8")
        (self.inst / worker["exit"]).write_text(f"{code}\n", encoding="utf-8")
        (self.fake / f"unit-{worker['unit']}").write_text("inactive", encoding="utf-8")

    # -- the chat session
    def bind(self, turn: str = "idle") -> None:
        self.record.parent.mkdir(parents=True, exist_ok=True)
        self.record.write_text("", encoding="utf-8")
        self.turn("task_started")
        if turn == "idle":
            self.turn("task_complete")
        with self.record.open(encoding="utf-8") as held:          # an open Codex window keeps its rollout open
            self.window = subprocess.Popen(["sleep", "300"], stdin=held)
        self.case.addCleanup(self.close_window)
        self.ok("watch", "bind", "--harness", "codex", "--session", SESSION, "--pid", str(self.window.pid))

    def close_window(self) -> None:
        self.window.kill()
        self.window.wait()

    def append(self, entry: dict) -> None:
        with self.record.open("a", encoding="utf-8") as handle:
            handle.write(json.dumps(entry, ensure_ascii=False) + "\n")

    def turn(self, kind: str) -> None:
        self.append({"type": "event_msg", "payload": {"type": kind}})

    def say(self, role: str, text: str) -> None:
        self.append({"type": "response_item",
                     "payload": {"type": "message", "role": role, "content": [{"text": text}]}})

    def answer_queued(self) -> None:
        """The session takes the last queued message and replies to it."""
        self.turn("task_started")
        self.say("user", self.calls("codex")[-1][-1])
        self.say("assistant", "brief")
        self.turn("task_complete")


class ProgressTests(unittest.TestCase):
    def test_blocked_text_does_not_stop(self):
        sb = Watch(self)
        sb.tick(0)
        (sb.inst / "logs").mkdir(exist_ok=True)
        (sb.inst / "logs" / "report.log").write_text("BLOCKED: cannot go on\n", encoding="utf-8")
        with (sb.inst / "cells" / "a1" / "cell.md").open("a", encoding="utf-8") as handle:
            handle.write("BLOCKED\n")
        out = sb.tick(25)
        self.assertEqual((out["state"], [a["type"] for a in out["actions"]]), ("resume-requested", ["start-worker"]))
        self.assertEqual(sb.events("hitl"), [])

    def test_artifacts_give_progress_and_nothing_else_does(self):
        sb = Watch(self, artifacts=["extra"])
        self.assertEqual(sb.tick(0)["state"], "unproven")
        (sb.target / "alpha" / "new.txt").write_text("x\n", encoding="utf-8")
        self.assertEqual(sb.tick(5)["state"], "progressing")
        (sb.tmp / "extra").mkdir()
        (sb.tmp / "extra" / "out.bin").write_text("x", encoding="utf-8")
        out = sb.tick(30)
        self.assertEqual((out["state"], datetime.fromisoformat(out["progress_at"])),
                         ("progressing", sb.clock + timedelta(minutes=30)))
        sb.ok("phase", "start", "a1", "prepare")
        self.assertEqual(sb.tick(55)["state"], "resume-requested")

    def test_resumed_only_after_a_new_artifact(self):
        sb = Watch(self)
        sb.tick(0)
        sb.tick(25)
        self.assertEqual(sb.tick(26)["state"], "resume-requested")
        sb.commit("alpha/done.txt", "work\n")
        self.assertEqual(sb.tick(27)["state"], "resumed")
        self.assertEqual(sb.tick(28)["state"], "progressing")

    def test_watch_runs_no_checks(self):
        sb = Watch(self)
        sb.finish("b1")
        before = (len(sb.receipts()), len(sb.events("check")), len(sb.events("gate")))
        for minute in (0, 25, 50):
            sb.tick(minute)
        self.assertEqual((len(sb.receipts()), len(sb.events("check")), len(sb.events("gate"))), before)

    def test_metrics_idle_time(self):
        sb = Watch(self)
        sb.tick(0)
        sb.tick(25)
        sb.tick(40)
        metrics = sb.ok("metrics")
        self.assertEqual((metrics["idle_seconds"], metrics["stalls"], metrics["worker_runs"]), (2400.0, 1, 1))
        sb.commit("alpha/done.txt", "work\n")
        sb.tick(45)
        metrics = sb.ok("metrics")
        self.assertEqual((metrics["idle_seconds"], metrics["recoveries"], metrics["recovery_seconds"]),
                         (2400.0, 1, 1200.0))

    def test_dry_run_writes_nothing(self):
        sb = Watch(self)
        sb.tick(0)
        sb.at(25)
        before = sb.watch()
        out = sb.ok("watch", "tick", "--dry-run")
        self.assertEqual((out["state"], out["dry_run"]), ("resume-requested", True))
        self.assertEqual((sb.watch(), sb.workers()), (before, []))

    def test_watch_follows_campaign_lifecycle(self):
        sb = Watch(self, opened=False)
        self.assertEqual(sb.ok("watch", "tick")["skipped"], "not-open")
        self.assertFalse((sb.inst / "watch.json").exists())
        sb.ok("open")
        sb.tick(0)
        sb.tick(25)
        unit = sb.watch()["worker"]["unit"]
        sb.ok("pause", "--reason", "later")
        self.assertIn(["systemctl", "--user", "stop", unit], sb.calls("systemctl"))
        kept = sb.watch()
        sb.at(90)
        self.assertEqual(sb.ok("watch", "tick", "--instance", "camp")["skipped"], "inactive")
        self.assertEqual((sb.watch(), len(sb.workers())), (kept, 1))
        sb.ok("resume", "camp", "--reason", "back")
        self.assertEqual(sb.tick(91)["state"], "unproven")
        (sb.base / "ACTIVE").unlink()
        self.assertEqual(sb.ok("watch", "tick", "--instance", "camp")["skipped"], "inactive")

    def test_status_shows_watch_only_after_opting_in(self):
        sb = Watch(self)
        self.assertNotIn("watch", sb.ok("status"))
        sb.tick(0)
        self.assertEqual(sb.ok("status")["watch"]["state"], "unproven")
        sb.at(150)
        self.assertEqual(len(sb.ok("status")["watch"]["warnings"]), 1)


class LadderTests(unittest.TestCase):
    def test_phantom_resume_escalates(self):
        sb = Watch(self)
        sb.tick(0)
        sb.tick(25)
        sb.finish_worker("nothing to show\n")
        sb.tick(26)
        self.assertIn("nothing to show", " ".join(sb.workers()[1]))
        sb.finish_worker()
        out = sb.tick(27)
        self.assertEqual([a["type"] for a in out["actions"]][:2], ["hitl", "start-worker"])
        self.assertEqual(len(sb.alerts()), 1)
        self.assertEqual([(h["kind"], h["cell"]) for h in sb.events("hitl")], [("hang", "a1")])
        self.assertEqual(sb.watch()["worker"]["identity"], "phase:a2/prepare")
        self.assertNotIn("resumed", sb.states())

    def test_state_churn_is_not_progress(self):
        sb = Watch(self)
        sb.tick(0)
        sb.tick(25)
        sb.ok("phase", "start", "a1", "prepare")
        sb.finish_worker()
        sb.tick(26)
        self.assertEqual(sb.watch()["metrics"]["worker_no_output"], 1)
        other = Watch(self)
        other.tick(0)
        other.tick(25)
        other.ok("hitl", "open", "--cell", "a1", "--kind", "placement", "--question", "where?")
        other.finish_worker()
        other.tick(26)
        self.assertEqual(other.watch()["metrics"]["worker_no_output"], 0)
        self.assertNotIn("resumed", sb.states() + other.states())

    def test_worker_handles_gate_and_asks(self):
        sb = Watch(self)
        sb.finish("b1")
        sb.tick(0)
        sb.tick(25)
        prompt = " ".join(sb.workers()[0])
        self.assertIn("gate run g-b", prompt)
        self.assertIn("hitl open", prompt)
        sb.ok("gate", "run", "g-b")
        sb.ok("hitl", "open", "--group", "g-a", "--kind", "scope", "--question", "may alpha change its format?")
        sb.finish_worker()
        self.assertEqual(sb.tick(26)["state"], "waiting-human")
        self.assertEqual(len(sb.receipts("beta-unit")), 1)
        self.assertIn("may alpha change its format?", [h["question"] for h in sb.ok("status")["waiting"]])

    def test_executor_failure_backs_off(self):
        sb = Watch(self)
        sb.tick(0)
        sb.tick(25)
        limit = json.dumps({"type": "error", "message": "You've hit your usage limit"}) + "\n"
        minute, waits = 25, []
        for _ in range(5):
            sb.finish_worker(limit, code=1)
            minute += 1
            self.assertEqual(sb.tick(minute)["state"], "executor-down")
            retry = datetime.fromisoformat(sb.watch()["executor"]["retry_at"])
            waits.append(round((retry - sb.clock).total_seconds() / 60 - minute))
            self.assertEqual(sb.tick(minute + waits[-1] - 1)["actions"], [])
            minute += waits[-1]
            sb.tick(minute)
        self.assertEqual(waits, [10, 20, 40, 60, 60])
        self.assertEqual((len(sb.workers()), len(sb.events("hitl")), len(sb.alerts())), (6, 0, 1))
        self.assertEqual(sb.watch()["metrics"]["worker_no_output"], 0)

    def test_auth_failure_is_not_retried(self):
        sb = Watch(self)
        sb.tick(0)
        sb.tick(25)
        sb.finish_worker(json.dumps({"type": "turn.failed", "error": {"message": "unexpected status 401"}}), code=1)
        sb.tick(26)
        self.assertEqual((sb.tick(600)["state"], len(sb.workers())), ("executor-down", 1))
        sb.ok("watch", "resume", "--reason", "logged in again")
        sb.tick(601)
        sb.tick(625)
        self.assertEqual(len(sb.workers()), 2)

    def test_hung_worker_and_silent_turn(self):
        sb = Watch(self)
        sb.tick(0)
        sb.tick(25)
        unit = sb.watch()["worker"]["unit"]
        out = sb.tick(46)
        self.assertIn({"type": "stop-worker", "unit": unit}, out["actions"])
        self.assertEqual([c[-1] for c in sb.calls("systemctl") if "stop" in c], [unit])
        sb.tick(47)
        self.assertEqual(sb.watch()["metrics"]["worker_no_output"], 1)
        chat = Watch(self)
        chat.bind(turn="open")
        chat.tick(0)
        self.assertEqual(chat.tick(25)["state"], "turn-silent")
        chat.tick(50)
        self.assertEqual((len(chat.alerts()), chat.workers()), (1, []))

    def test_quiet_gate_is_not_killed(self):
        sb = Watch(self)
        sb.tick(0)
        sb.tick(25)
        running = subprocess.Popen(["sleep", "300"])
        self.addCleanup(running.wait)
        self.addCleanup(running.kill)
        (sb.inst / "gates").mkdir(exist_ok=True)
        sb.write(sb.inst / "gates" / "g-b.status.json", {
            "schema_version": 2, "group": "g-b", "state": "pending", "runs": 1, "members": [], "checks": [],
            "started": os.environ["PM_NOW"], "ended": None, "pid": running.pid})
        out = sb.tick(50)
        self.assertEqual((out["state"], out["actions"]), ("waiting-live", []))
        self.assertIsNone(sb.hook())

    def test_registered_wait_silences_the_stop_hook(self):
        sb = Watch(self)
        job = subprocess.Popen(["sleep", "300"])
        self.addCleanup(job.wait)
        self.addCleanup(job.kill)
        until = (sb.clock + timedelta(minutes=60)).isoformat()
        sb.ok("watch", "wait", "--until", until, "--pid", str(job.pid), "--reason", "build")
        sb.tick(0)
        self.assertEqual(sb.tick(30)["state"], "waiting-live")
        self.assertIsNone(sb.hook())
        self.assertEqual(sb.tick(59)["state"], "waiting-live")
        self.assertEqual(sb.tick(61)["state"], "unproven")
        self.assertIsNotNone(sb.hook())

    def test_phase_close_checks_the_attempt(self):
        sb = Watch(self)
        sb.ok("phase", "start", "a1", "prepare")
        self.assertEqual(sb.no("phase", "close", "a1", "prepare", "--attempt", "2")["refused"], "attempt-mismatch")
        sb.ok("phase", "close", "a1", "prepare", "--attempt", "1")


class ChatTests(unittest.TestCase):
    def test_periodic_briefing_is_delivered_only_by_a_reply(self):
        sb = Watch(self)
        sb.ok("briefing", "set", "--every-minutes", "10", "--ref", "chat")
        sb.bind()
        sb.tick(0)
        for count, minute in enumerate((10, 20, 30), 1):
            sb.tick(minute)
            self.assertEqual(len(sb.calls("codex")), count)
            self.assertIn("변화 없음", sb.calls("codex")[-1][-1])
            sb.answer_queued()
            sb.tick(minute + 1)
        self.assertEqual(len(sb.events("brief")), 3)

    def test_queue_exit_zero_is_not_delivery(self):
        sb = Watch(self)
        sb.bind()
        sb.tick(0)
        sb.tick(25)
        self.assertEqual(sb.calls("codex")[0][1:4], ["queue", "--thread", SESSION])
        sb.close_window()
        sb.tick(30)
        self.assertEqual((sb.watch()["message"]["status"], sb.events("brief")), ("queued", []))
        sb.tick(46)
        self.assertEqual((len(sb.calls("codex")), len(sb.workers())), (1, 1))

    def test_closed_window_is_not_queued(self):
        sb = Watch(self)
        sb.bind()
        sb.tick(0)
        sb.close_window()
        sb.tick(25)
        self.assertEqual((sb.calls("codex"), len(sb.workers())), ([], 1))

    def test_user_interrupt_is_respected(self):
        sb = Watch(self)
        sb.bind(turn="open")
        sb.turn("turn_aborted")
        sb.tick(0)
        self.assertEqual(sb.tick(25)["state"], "user-stopped")
        sb.tick(90)
        self.assertEqual((sb.workers(), sb.calls("codex"), len(sb.alerts())), ([], [], 1))

    def test_closed_mid_turn_resumes(self):
        sb = Watch(self)
        sb.bind(turn="open")
        sb.tick(0)
        sb.close_window()
        sb.tick(25)
        sb.tick(26)
        self.assertEqual(len(sb.workers()), 1)

    def test_watch_pause_stops_only_the_resume(self):
        sb = Watch(self)
        sb.ok("watch", "pause", "--reason", "hands off")
        sb.tick(0)
        self.assertEqual((sb.tick(25)["state"], sb.workers()), ("user-stopped", []))

    def test_single_writer(self):
        sb = Watch(self)
        sb.ok("briefing", "set", "--every-minutes", "10", "--ref", "chat")
        sb.bind()
        sb.tick(0)
        with (sb.inst / "watch.lock").open("a+") as held:
            fcntl.flock(held, fcntl.LOCK_EX)
            self.assertEqual(sb.ok("watch", "tick")["skipped"], "lock-busy")
        sb.tick(25)
        asked = sb.watch()["attempt"]["tick"]
        self.assertIn(f"watch claim {asked}", sb.calls("codex")[-1][-1])
        self.assertEqual(sb.no("watch", "claim", str(asked + 7))["refused"], "claim-expired")
        sb.answer_queued()
        sb.tick(36)
        self.assertEqual(len(sb.workers()), 1)
        self.assertEqual(sb.no("watch", "claim", str(asked))["refused"], "worker-running")
        self.assertIsNone(sb.hook(SESSION, "codex"))
        sb.answer_queued()
        sb.tick(46)
        self.assertEqual(len(sb.workers()), 1)
        self.assertIn("작업자가 도는 중", sb.calls("codex")[-1][-1])
        self.assertNotIn("이어 간다", sb.calls("codex")[-1][-1])

    def test_claim_holds_the_campaign_until_the_turn_ends(self):
        sb = Watch(self)
        sb.bind()
        sb.tick(0)
        sb.tick(25)
        asked = sb.watch()["attempt"]["tick"]
        sb.turn("task_started")
        sb.say("user", sb.calls("codex")[-1][-1])
        sb.say("assistant", "on it")
        sb.ok("watch", "claim", str(asked))
        sb.tick(50)
        self.assertEqual(sb.workers(), [])
        sb.turn("task_complete")
        sb.tick(51)
        self.assertEqual((sb.watch()["writer"], len(sb.workers())), (None, 1))
        self.assertEqual(sb.no("watch", "claim", str(asked))["refused"], "worker-running")

    def test_expired_claim_is_refused(self):
        sb = Watch(self)
        sb.bind()
        sb.tick(0)
        sb.tick(25)
        asked = sb.watch()["attempt"]["tick"]
        sb.at(50)
        self.assertEqual(sb.no("watch", "claim", str(asked))["refused"], "claim-expired")

    def test_long_turn_gets_the_briefing_from_the_post_tool_hook(self):
        sb = Watch(self)
        sb.ok("briefing", "set", "--every-minutes", "10", "--ref", "chat")
        sb.bind(turn="open")
        sb.tick(0)
        sb.say("assistant", "working")
        sb.tick(11)
        payload = json.dumps({"session_id": SESSION, "transcript_path": str(sb.record)})
        code, data = sb.pm("post-tool-hook", "--harness", "codex", stdin=payload)
        self.assertEqual(code, 0)
        text = data["hookSpecificOutput"]["additionalContext"]
        self.assertIn("progress-monitor 점검 #2", text)
        self.assertEqual(sb.pm("post-tool-hook", "--harness", "codex", stdin=payload), (0, None))
        self.assertEqual(sb.calls("codex"), [])
        sb.say("developer", text)
        sb.say("assistant", "brief")
        sb.tick(12)
        self.assertEqual([e["channel"] for e in sb.events("brief")], ["hook"])

    def test_listen_prints_the_message_for_a_claude_session(self):
        sb = Watch(self)
        window = subprocess.Popen(["sleep", "300"])
        self.addCleanup(window.wait)
        self.addCleanup(window.kill)
        record = sb.tmp / "claude" / "projects" / "p" / f"{SESSION}.jsonl"
        record.parent.mkdir(parents=True)
        record.write_text(json.dumps({"type": "assistant", "message": {"stop_reason": "end_turn"}}) + "\n",
                          encoding="utf-8")
        sb.ok("watch", "bind", "--harness", "claude", "--session", SESSION, "--pid", str(window.pid))
        self.assertEqual(sb.ok("watch", "listen", "--timeout-s", "0")["ended"], "timeout")
        state = sb.watch()
        state["listener"] = {"pid": window.pid, "pid_start": None}
        sb.write(sb.inst / "watch.json", state)
        sb.tick(0)
        sb.tick(25)
        out = sb.ok("watch", "listen", "--timeout-s", "0")
        self.assertIn("watch listen", out["message"])
        self.assertEqual(sb.workers(), [])

    def test_worker_session_not_bound(self):
        sb = Watch(self)
        sb.bind()
        with mock.patch.dict(os.environ, {"PM_WORKER": "1"}):
            self.assertIsNone(sb.hook("worker-session", "codex"))
        self.assertEqual(sb.monitor()["session"], SESSION)
        fresh = Watch(self)
        with mock.patch.dict(os.environ, {"PM_WORKER": "1"}):
            fresh.hook("worker-session", "codex")
        self.assertIsNone(fresh.monitor()["session"])


class FailureTests(unittest.TestCase):
    def test_worker_without_a_harness_is_reported_once(self):
        sb = Watch(self, worker=None)
        sb.tick(0)
        self.assertEqual(sb.tick(25)["errors"][0].split(":")[0], "start-worker")
        self.assertEqual((sb.tick(60)["state"], len(sb.alerts()), sb.workers()), ("executor-down", 1, []))

    def test_worker_command_per_harness(self):
        for harness, expected in (("claude", "stream-json"), ("agy", "agy"), ("codex", "--json")):
            with self.subTest(harness=harness):
                sb = Watch(self, worker=harness)
                sb.tick(0)
                sb.tick(25)
                self.assertIn(expected, " ".join(sb.workers()[0]))
                self.assertNotIn("bypass", " ".join(sb.workers()[0]))

    def test_gap_and_completion(self):
        sb = Watch(self)
        sb.finish("a1", "a2", "b1")
        sb.ok("gate", "run", "g-a")
        sb.ok("gate", "run", "g-b")
        sb.ok("final", "run")
        sb.tick(0)
        self.assertEqual(sb.watch()["state"], "complete")
        self.assertEqual(sb.ok("watch", "tick")["skipped"], "complete")
        other = Watch(self)
        other.tick(0)
        other.tick(180)
        self.assertEqual(other.ledger()[-1]["gap_seconds"], 10800.0)


def sleeper(case: unittest.TestCase) -> subprocess.Popen:
    process = subprocess.Popen(["sleep", "300"])
    case.addCleanup(process.wait)
    case.addCleanup(process.kill)
    return process


def script(sb: Watch, name: str, body: str) -> None:
    """Replace a fake program by one that also runs `body` (names of the fake are in scope)."""
    (sb.fake / name).write_text(FAKE + body, encoding="utf-8")


def pm_call(sb: Watch, *args: str) -> str:
    """Source of a subprocess call to the real executor, for use inside a fake program."""
    command = [sys.executable, "-B", str(HERE.parent / "scripts" / "pm.py"), "--campaigns", str(sb.base), *args]
    return (f"import subprocess\nsubprocess.run({command!r}, check=True, capture_output=True, "
            f"env={{**os.environ, 'PM_PROJECT_ROOT': {str(sb.tmp)!r}}})\n")


def periodic(sb: Watch, turn: str = "idle") -> None:
    sb.ok("briefing", "set", "--every-minutes", "10", "--ref", "chat")
    sb.bind(turn=turn)
    sb.tick(0)


class StoppedChatTests(unittest.TestCase):
    def test_interrupted_chat_gets_reports_only_and_stays_stopped(self):
        sb = Watch(self)
        periodic(sb, turn="open")
        sb.turn("turn_aborted")
        self.assertEqual(sb.tick(10)["state"], "user-stopped")
        text = sb.calls("codex")[-1][-1]
        self.assertIn("현황만 보고", text)
        for word in ("계속한다", "watch claim", "이어 간다"):
            self.assertNotIn(word, text)
        sb.answer_queued()
        self.assertIsNone(sb.hook(SESSION, "codex"))
        for minute in (15, 40, 70):
            self.assertEqual(sb.tick(minute)["state"], "user-stopped")
        self.assertEqual((sb.workers(), len(sb.alerts())), ([], 1))
        sb.turn("task_started")
        sb.say("user", "<environment_context>cwd</environment_context>")
        self.assertEqual(sb.tick(71)["state"], "user-stopped")
        sb.say("user", "go on please")
        sb.turn("task_complete")
        self.assertNotEqual(sb.tick(72)["state"], "user-stopped")

    def test_watch_resume_lifts_an_interrupt(self):
        sb = Watch(self)
        sb.bind(turn="open")
        sb.turn("turn_aborted")
        sb.tick(0)
        sb.ok("watch", "resume", "--reason", "carry on")
        sb.tick(1)
        self.assertNotEqual(sb.tick(30)["state"], "user-stopped")

    def test_watch_pause_refuses_claim_and_holds_the_stop_hook(self):
        sb = Watch(self)
        periodic(sb)
        sb.tick(25)
        asked = sb.watch()["attempt"]["tick"]
        sb.ok("watch", "pause", "--reason", "stop")
        self.assertEqual(sb.no("watch", "claim", str(asked))["refused"], "watch-paused")
        self.assertIsNone(sb.hook(SESSION, "codex"))
        sb.answer_queued()
        sb.tick(40)
        self.assertNotIn("계속한다", sb.calls("codex")[-1][-1])
        self.assertIn("현황만 보고", sb.calls("codex")[-1][-1])


class WorkerControlTests(unittest.TestCase):
    def test_pause_during_the_launch_stops_the_new_worker(self):
        for command in (("watch", "pause", "--reason", "x"), ("pause", "--reason", "x")):
            with self.subTest(command=command[0]):
                sb = Watch(self)
                sb.tick(0)
                script(sb, "systemd-run", pm_call(sb, *command))
                sb.tick(25)
                unit = sb.workers()[0][3].split("=", 1)[1]
                self.assertEqual((sb.fake / f"unit-{unit}").read_text(), "inactive")
                self.assertIsNone(sb.watch()["worker"])

    def test_a_hanging_queue_does_not_lose_the_worker(self):
        sb = Watch(self)
        periodic(sb)
        sb.tick(25)
        sb.answer_queued()
        script(sb, "codex", "import time\ntime.sleep(20)\n")
        sb.at(46)
        with mock.patch.object(sys.modules["pm_watch"], "CALL_TIMEOUT_S", 1.5):
            code, out = sb.pm("watch", "tick")
        self.assertEqual(code, 0, out)
        self.assertIn("TimeoutExpired", " ".join(out["errors"]))
        self.assertIn("errors", sb.ledger()[-1])
        self.assertIsNone(sb.watch()["message"])
        self.assertEqual(sb.watch()["worker"]["unit"], sb.workers()[0][3].split("=", 1)[1])
        script(sb, "codex", "")
        sb.tick(47)
        sb.tick(48)
        self.assertEqual(len(sb.workers()), 1)

    def test_a_launch_that_times_out_is_asked_about_not_repeated(self):
        sb = Watch(self)
        sb.tick(0)
        script(sb, "systemd-run", "import time\ntime.sleep(20)\n")
        sb.at(25)
        with mock.patch.object(sys.modules["pm_watch"], "CALL_TIMEOUT_S", 1.5):
            code, out = sb.pm("watch", "tick")
        self.assertEqual(code, 0, out)
        self.assertTrue(sb.watch()["worker"]["intent"])
        sb.tick(26)
        self.assertEqual((len(sb.workers()), sb.watch()["worker"]["intent"]), (1, False))

    def test_a_worker_that_cannot_be_stopped_keeps_the_campaign(self):
        sb = Watch(self)
        sb.tick(0)
        sb.tick(25)
        unit = sb.watch()["worker"]["unit"]
        script(sb, "systemctl", "if 'stop' in args:\n    (folder / ('unit-' + args[-1])).write_text('active')\n"
                                "    sys.exit(1)\n")
        for minute in (50, 75, 100):
            sb.tick(minute)
        self.assertEqual((sb.watch()["worker"]["unit"], len(sb.workers()), len(sb.alerts())), (unit, 1, 1))
        self.assertEqual(sb.no("watch", "claim", "1")["refused"], "worker-running")
        script(sb, "systemctl", "")
        sb.tick(101)
        sb.tick(102)
        self.assertNotEqual((sb.watch()["worker"] or {}).get("unit"), unit)

    def test_weak_only_workers_are_handed_over(self):
        sb = Watch(self)
        sb.tick(0)
        minute = 0
        for count in range(150):
            minute += 5
            sb.tick(minute)
            if sb.watch()["worker"]:
                (sb.target / "alpha" / "scratch.tmp").write_text("x" * (count + 1), encoding="utf-8")
                sb.finish_worker()
            if sb.events("hitl"):
                break
        self.assertEqual([(h["kind"], h["cell"]) for h in sb.events("hitl")], [("hang", "a1")])
        self.assertEqual(len(sb.workers()), 3)

    def test_each_attempt_gets_its_own_budget_window(self):
        sb = Watch(self, tick_minutes=200)          # long enough that only the budget clock can call it stalled
        sb.tick(0)
        starts = []
        for count in range(60):
            minute = 5 * (count + 1)
            (sb.target / "alpha" / "scratch.tmp").write_text("x" * (count + 1), encoding="utf-8")
            sb.tick(minute)
            if sb.watch()["worker"]:
                starts.append(minute)
                sb.finish_worker()
        self.assertGreaterEqual(starts[1] - starts[0], 90)

    def test_output_does_not_extend_the_phase_budget(self):
        sb = Watch(self)
        sb.edit_decl(lambda d: d["budgets"].update(phase_minutes=30))
        sb.tick(0)
        sb.tick(25)
        unit = sb.watch()["worker"]["unit"]
        log = sb.inst / sb.watch()["worker"]["log"]
        for count, minute in enumerate((35, 45, 55), 1):
            log.parent.mkdir(exist_ok=True)
            log.write_text("line\n" * count, encoding="utf-8")
            out = sb.tick(minute)
        self.assertIn({"type": "stop-worker", "unit": unit}, out["actions"])

    def test_sleep_gap_counts_for_no_clock(self):
        sb = Watch(self)
        sb.tick(0)
        sb.tick(25)
        out = sb.tick(400)
        self.assertNotIn("stop-worker", [a["type"] for a in out["actions"]])
        self.assertEqual((sb.watch()["worker"]["active_s"], sb.watch()["metrics"]["idle_seconds"]), (0.0, 1500.0))

    def test_worker_handles_gate_and_asks_for_real(self):
        sb = Watch(self)
        sb.finish("b1")
        sb.tick(0)
        script(sb, "codex", r"""
import shlex, subprocess
lines = dict(l[2:].split(": ", 1) for l in args[-1].splitlines() if l.startswith("- ") and ": " in l)
subprocess.run(shlex.split(lines["명령"]), check=True)
subprocess.run(shlex.split(lines["실행기"]) + ["hitl", "open", "--group", "g-a", "--kind", "scope",
                                             "--question", "may alpha change its format?"], check=True)
""")
        script(sb, "systemd-run", """
import subprocess
env = dict(a[len('--setenv='):].split('=', 1) for a in args if a.startswith('--setenv='))
cwd = next(a.split('=', 1)[1] for a in args if a.startswith('--working-directory='))
subprocess.run(args[args.index('/bin/sh'):], env={**os.environ, **env}, cwd=cwd, check=True)
(folder / ('unit-' + unit)).write_text('inactive')
""")
        # the printed command is relative to the project the package was imported in; point it at this copy
        with mock.patch.object(pm, "PM", f"python3 -B {HERE.parent / 'scripts' / 'pm.py'}"):
            sb.tick(25)
        self.assertEqual((sb.inst / "logs" / "worker-2.exit").read_text().strip(), "0")
        self.assertEqual(len(sb.receipts("beta-unit")), 1)
        self.assertIn("may alpha change its format?", [h["question"] for h in sb.ok("status")["waiting"]])

    def test_task_failure_text_is_not_an_executor_failure(self):
        sb = Watch(self)
        sb.tick(0)
        sb.tick(25)
        lines = [{"type": "item.completed", "item": {"type": "error", "message": "usage limit in test output"}},
                 {"type": "turn.failed", "error": {"message": "tests failed: connection refused, 401"}}]
        sb.finish_worker("\n".join(map(json.dumps, lines)), code=1)
        sb.tick(26)
        self.assertEqual((sb.watch()["executor"], sb.watch()["metrics"]["worker_no_output"]), (None, 1))

    def test_claude_terminal_event_fields(self):
        kind = sys.modules["pm_watch"].failure_kind
        def result(**fields):
            return json.dumps({"type": "result", "is_error": True, **fields})
        self.assertEqual(kind("claude", result(api_error_status=429, result="x"))["kind"], "transient")
        self.assertEqual(kind("claude", result(api_error_status=401, result="x"))["kind"], "auth")
        code = json.dumps({"type": "assistant", "error": "rate_limit"})
        self.assertEqual(kind("claude", code + "\n" + result(result="x"))["kind"], "transient")
        self.assertIsNone(kind("claude", result(result="the build failed: connection refused")))
        self.assertIsNone(kind("agy", "usage limit"))

    def test_artifact_clears_the_executor_backoff(self):
        sb = Watch(self)
        sb.tick(0)
        sb.tick(25)
        sb.finish_worker(json.dumps({"type": "error", "message": "You've hit your usage limit"}), code=1)
        sb.tick(26)
        (sb.target / "alpha" / "n.txt").write_text("1", encoding="utf-8")
        sb.tick(27)
        self.assertIsNone(sb.watch()["executor"])
        self.assertEqual(sb.tick(40)["actions"], [])


class PermissionTests(unittest.TestCase):
    def command(self, sb: Watch) -> list[str]:
        sb.tick(0)
        sb.tick(25)
        return shlex.split(sb.workers()[-1][-3])

    def added(self, command: list[str]) -> set[str]:
        return {command[i + 1] for i, word in enumerate(command) if word == "--add-dir"}

    def test_codex_worker_may_write_the_campaign_target_and_git(self):
        sb = Watch(self)
        target = sb.target.resolve()
        folders = {str(sb.base.resolve()), str(target), str(target / ".git")}
        self.assertEqual(self.added(self.command(sb)), folders)
        chosen = Watch(self)
        chosen.edit_decl(lambda d: d["watch"].update(worker={"harness": "codex", "permission": "workspace-write"}))
        command = self.command(chosen)
        self.assertEqual(command[command.index("--sandbox") + 1], "workspace-write")
        self.assertEqual(len(self.added(command)), 3)

    def test_codex_worker_follows_the_project_settings_by_default(self):
        self.assertNotIn("--sandbox", self.command(Watch(self)))
        out = Watch(self).ok("watch", "install")
        self.assertEqual(out["worker_permission"], {"harness": "codex", "value": "harness-default"})

    def test_a_chosen_read_only_worker_gets_no_folders(self):
        sb = Watch(self)
        sb.ok("policy", "set", "--worker-permission", "read-only", "--ref", "chat: look only")
        command = self.command(sb)
        self.assertEqual(command[command.index("--sandbox") + 1], "read-only")
        self.assertEqual(self.added(command), set())

    def test_wide_permission_needs_a_recorded_policy(self):
        sb = Watch(self, worker=None)
        sb.edit_decl(lambda d: d["watch"].update(worker={"harness": "codex", "permission": "danger-full-access"}))
        sb.tick(0)
        self.assertIn("policy set", sb.tick(25)["errors"][0])
        self.assertEqual(sb.workers(), [])
        sb.no("policy", "set", "--worker-permission", "danger-full-access", "--ref", " ", code=2)
        allowed = Watch(self)
        allowed.ok("policy", "set", "--worker-permission", "danger-full-access", "--ref", "chat: yes")
        self.assertIn("danger-full-access", self.command(allowed))

    def test_install_warns_when_the_worker_may_not_write(self):
        sb = Watch(self, worker="claude")
        out = sb.ok("watch", "install")
        self.assertEqual(out["worker_permission"], {"harness": "claude", "value": "harness-default"})
        self.assertIn("warning", out)
        self.assertNotIn("warning", Watch(self).ok("watch", "install"))


class NamespaceTests(unittest.TestCase):
    def gate(self, sb: Watch, **fields) -> None:
        (sb.inst / "gates").mkdir(exist_ok=True)
        sb.write(sb.inst / "gates" / "g-b.status.json", {
            "schema_version": 2, "group": "g-b", "state": "pending", "runs": 1, "members": [], "checks": [],
            "started": os.environ["PM_NOW"], "ended": None, **fields})

    def test_a_gate_in_an_unresolvable_namespace_is_not_dead(self):
        sb = Watch(self)
        sb.tick(0)
        sb.at(25)
        self.gate(sb, pid=3999999, pid_ns="pid:[1]")
        self.assertEqual(sb.ok("watch", "tick")["state"], "waiting-live")

    def test_host_pid_is_found_through_nspid(self):
        sb = Watch(self)
        proc = sb.tmp / "proc"
        (proc / "4242" / "ns").mkdir(parents=True)
        os.symlink("pid:[111]", proc / "4242" / "ns" / "pid")
        (proc / "4242" / "status").write_text("Name:\tx\nNSpid:\t4242\t7\n", encoding="utf-8")
        (proc / "4242" / "stat").write_text("4242 (x) S " + " ".join(["1"] * 18 + ["555"]), encoding="utf-8")
        with mock.patch.object(pm, "PROC", proc):
            self.assertTrue(pm.record_alive({"pid": 7, "pid_ns": "pid:[111]", "pid_start": "555"}))
            self.assertIsNone(pm.record_alive({"pid": 8, "pid_ns": "pid:[111]"}))

    def test_records_carry_the_namespace(self):
        sb = Watch(self)
        sb.bind()
        self.assertEqual(sb.watch()["bound"]["pid_ns"], os.readlink("/proc/self/ns/pid"))


class EvidenceTests(unittest.TestCase):
    def test_doctor_ignores_other_sessions_and_earlier_bindings(self):
        sb = Watch(self)
        hooks = sb.tmp / ".codex" / "hooks.json"
        hooks.parent.mkdir()
        sb.write(hooks, pm.hook_snippet("codex"))
        sb.ok("briefing", "set", "--every-minutes", "10", "--ref", "c")
        sb.bind()
        sb.tick(0)
        sb.tick(10)
        sb.answer_queued()
        sb.tick(11)
        sb.hook(SESSION, "codex")
        sb.hook("other-session", "codex")
        checks = sb.no("watch", "doctor")["checks"]
        self.assertEqual((checks["stop_hook"]["state"], checks["delivery"]["state"]), ("ok", "ok"))
        sb.at(12)
        sb.ok("session", "unbind")
        sb.ok("watch", "bind", "--harness", "codex", "--session", "other-session", "--pid", str(sb.window.pid))
        checks = sb.no("watch", "doctor")["checks"]
        self.assertEqual((checks["stop_hook"]["state"], checks["delivery"]["state"]), ("unproven", "unproven"))
        sb.at(20)
        sb.ok("session", "unbind")
        sb.ok("watch", "bind", "--harness", "codex", "--session", SESSION, "--pid", str(sb.window.pid))
        self.assertEqual(sb.no("watch", "doctor")["checks"]["stop_hook"]["state"], "unproven")

    def test_doctor_timer_needs_an_active_unit(self):
        sb = Watch(self)
        sb.ok("watch", "install", "--apply")
        self.assertEqual(sb.no("watch", "doctor")["checks"]["timer"]["state"], "unproven")
        timer = next(Path(sb.ok("watch", "install")["folder"]).glob("*.timer")).name
        (sb.fake / f"unit-{timer}").write_text("active", encoding="utf-8")
        self.assertEqual(sb.no("watch", "doctor")["checks"]["timer"]["state"], "ok")


class MessageTests(unittest.TestCase):
    def listener(self, sb: Watch) -> subprocess.Popen:
        window = sleeper(self)
        record = sb.tmp / "claude" / "projects" / "p" / f"{SESSION}.jsonl"
        record.parent.mkdir(parents=True)
        record.write_text(json.dumps({"type": "assistant", "message": {"stop_reason": "end_turn"}}) + "\n",
                          encoding="utf-8")
        sb.ok("watch", "bind", "--harness", "claude", "--session", SESSION, "--pid", str(window.pid))
        state = sb.watch()
        state["listener"] = {"pid": window.pid, "pid_start": None}
        sb.write(sb.inst / "watch.json", state)
        sb.tick(0)
        sb.tick(25)
        self.assertTrue((sb.inst / "watch-outbox.json").is_file())
        return window

    def test_a_dropped_message_leaves_no_outbox(self):
        sb = Watch(self)
        window = self.listener(sb)
        window.kill()
        window.wait()
        sb.tick(26)
        self.assertIsNone(sb.ok("watch", "listen", "--timeout-s", "0").get("message"))

    def test_bind_and_pause_remove_the_outbox(self):
        for command in (("watch", "pause", "--reason", "x"), ("pause", "--reason", "x"),
                        ("watch", "bind", "--harness", "claude", "--session", SESSION, "--pid", "1")):
            with self.subTest(command=command[:2]):
                sb = Watch(self)
                self.listener(sb)
                sb.ok(*command)
                self.assertFalse((sb.inst / "watch-outbox.json").exists())

    def test_listen_prints_only_the_current_message(self):
        sb = Watch(self)
        self.listener(sb)
        state = sb.watch()
        state["message"] = None
        sb.write(sb.inst / "watch.json", state)
        self.assertIsNone(sb.ok("watch", "listen", "--timeout-s", "0").get("message"))

    def test_failed_queue_keeps_the_briefing(self):
        sb = Watch(self)
        periodic(sb)
        script(sb, "codex", "sys.exit(1)\n")
        before = sb.watch()["brief_at"]
        sb.tick(10)
        self.assertEqual((sb.watch()["brief_at"], sb.watch()["message"]), (before, None))
        script(sb, "codex", "")
        sb.tick(11)
        self.assertEqual(sb.watch()["message"]["status"], "queued")

    def test_failed_notification_is_retried_and_shown(self):
        sb = Watch(self)
        sb.bind(turn="open")
        sb.tick(0)
        script(sb, "powershell.exe", "sys.exit(1)\n")
        sb.tick(25)
        self.assertEqual(len(sb.ok("status")["watch"]["notices"]), 1)
        script(sb, "powershell.exe", "")
        sb.tick(26)
        self.assertEqual(sb.watch()["notices"], [])
        self.assertEqual(len(sb.calls("powershell.exe")), 2)


class WriterTests(unittest.TestCase):
    def test_a_claim_blocks_workers_when_the_turn_cannot_be_read(self):
        sb = Watch(self)
        window = sleeper(self)
        sb.ok("watch", "bind", "--harness", "agy", "--session", SESSION, "--pid", str(window.pid))
        state = sb.watch()
        state["listener"] = {"pid": window.pid, "pid_start": None}
        sb.write(sb.inst / "watch.json", state)
        sb.tick(0)
        sb.tick(25)
        sb.ok("watch", "claim", str(sb.watch()["attempt"]["tick"]))
        sb.tick(30)
        sb.tick(44)          # inside stall_minutes of the claim: it still holds
        self.assertEqual(sb.workers(), [])

    def test_an_open_turn_blocks_every_resume(self):
        sb = Watch(self)
        sb.bind(turn="open")
        sb.tick(0)
        for minute in (25, 50):
            sb.say("assistant", f"still at it {minute}")
            self.assertEqual(sb.tick(minute)["state"], "stalled")
        self.assertEqual((sb.workers(), sb.watch()["attempt"], sb.watch()["message"]), ([], None, None))

    def test_live_chat_without_artifacts_is_nudged_once_then_reported(self):
        sb = Watch(self)
        sb.bind(turn="open")
        sb.tick(0)
        payload = json.dumps({"session_id": SESSION, "transcript_path": str(sb.record)})
        nudges = []
        for minute in (25, 30, 50, 60):
            sb.say("assistant", f"trying again {minute}")
            sb.tick(minute)
            data = sb.pm("post-tool-hook", "--harness", "codex", stdin=payload)[1]
            nudges += [minute] if data and "watch wait" in data["hookSpecificOutput"]["additionalContext"] else []
        self.assertEqual((nudges, len(sb.alerts())), ([25], 1))


def open_window(sb: Watch, held: bool = True) -> subprocess.Popen:
    """A Codex chat bound from inside its sandbox: no pid, and a pid namespace the watcher does not share."""
    sb.record.parent.mkdir(parents=True, exist_ok=True)
    sb.record.write_text("", encoding="utf-8")
    sb.turn("task_started")
    sb.turn("task_complete")
    with sb.record.open(encoding="utf-8") as handle:
        window = subprocess.Popen(["sleep", "300"], stdin=handle if held else subprocess.DEVNULL)
    sb.case.addCleanup(window.wait)
    sb.case.addCleanup(window.kill)
    sb.ok("watch", "bind", "--harness", "codex", "--session", SESSION)
    state = sb.watch()
    state["bound"].update(pid=None, pid_start=None, pid_ns="pid:[1]")
    sb.write(sb.inst / "watch.json", state)
    return window


def queued(sb: Watch) -> list[str]:
    return [call[-1] for call in sb.calls("codex") if call[1] == "queue"]


class HandOverTests(unittest.TestCase):
    def run_until_spent(self) -> Watch:
        sb = Watch(self)
        sb.tick(0)
        sb.tick(25)
        sb.finish_worker()
        sb.tick(26)
        sb.finish_worker()
        return sb

    def test_a_crash_before_the_hitl_exists_is_retried(self):
        sb = self.run_until_spent()
        sb.at(27)
        with mock.patch.object(pm, "cmd_hitl_open", side_effect=RuntimeError("died")):
            sb.pm("watch", "tick")
        self.assertEqual(sb.events("hitl"), [])
        sb.tick(28)
        sb.tick(29)
        self.assertEqual([h["cell"] for h in sb.events("hitl")], ["a1"])
        self.assertEqual(len(sb.alerts()), 1)

    def test_a_crash_after_the_record_makes_no_second_hitl(self):
        sb = self.run_until_spent()

        def half(camp, args):
            camp.open_hitl(args.kind, args.question, cell=args.cell)
            raise RuntimeError("died before the cell was marked waiting")

        sb.at(27)
        with mock.patch.object(pm, "cmd_hitl_open", side_effect=half):
            sb.pm("watch", "tick")
        for minute in (28, 29, 55):
            sb.tick(minute)
        self.assertEqual(len(sb.events("hitl")), 1)
        self.assertEqual(sb.watch()["worker"]["identity"], "phase:a2/prepare")


class OneWriterMessageTests(unittest.TestCase):
    def test_the_briefing_beside_a_new_worker_is_report_only(self):
        sb = Watch(self)
        periodic(sb)
        state = sb.watch()
        state["ladder"] = {"phase:a1/prepare": {"chat_failed": True, "noop": 0, "tries": 0, "previous": None}}
        sb.write(sb.inst / "watch.json", state)
        sb.tick(25)
        self.assertEqual(len(sb.workers()), 1)
        text = queued(sb)[-1]
        self.assertIn("작업자가 도는 중", text)
        self.assertNotIn("계속한다", text)
        self.assertNotIn("watch claim", text)

    def test_a_queued_briefing_never_starts_work(self):
        sb = Watch(self)
        periodic(sb)
        sb.tick(10)
        self.assertNotIn("계속한다", queued(sb)[-1])
        self.assertIn("일을 시작하지 않는다", queued(sb)[-1])


class CodexWindowTests(unittest.TestCase):
    def test_a_sandbox_bound_window_is_judged_by_its_open_record(self):
        sb = Watch(self)
        window = open_window(sb)
        sb.tick(0)
        sb.tick(25)
        self.assertEqual((len(queued(sb)), sb.workers()), (1, []))
        window.kill()
        window.wait()
        sb.tick(50)
        sb.tick(90)
        self.assertEqual((len(queued(sb)), len(sb.workers())), (1, 1))

    def test_a_closed_window_with_an_open_turn_is_not_stuck(self):
        sb = Watch(self)
        window = open_window(sb)
        sb.turn("task_started")
        window.kill()
        window.wait()
        sb.tick(0)
        states = [sb.tick(minute)["state"] for minute in (25, 50)]
        self.assertNotIn("turn-silent", states)
        self.assertEqual(len(sb.workers()), 1)

    def test_another_record_held_open_is_not_this_window(self):
        sb = Watch(self)
        open_window(sb, held=False)
        other = sb.record.with_name("rollout-other.jsonl")
        other.write_text("", encoding="utf-8")
        with other.open(encoding="utf-8") as handle:
            worker = subprocess.Popen(["sleep", "300"], stdin=handle)
        self.addCleanup(worker.wait)
        self.addCleanup(worker.kill)
        sb.tick(0)
        sb.tick(25)
        self.assertEqual((queued(sb), len(sb.workers())), ([], 1))

    def test_a_process_reaped_while_it_is_read_does_not_fail_the_tick(self):
        module = sys.modules["pm_watch"]
        real = Path.read_text

        def reaped(path, *args, **kwargs):
            if path.name == "comm" and path.parent.name != "1":
                raise ProcessLookupError(3, "No such process")
            return real(path, *args, **kwargs)

        with mock.patch.object(Path, "read_text", reaped), \
                mock.patch.object(Path, "iterdir", side_effect=PermissionError):
            self.assertFalse(module.transcript_held(__file__))

    def test_a_sandboxed_observer_does_not_call_the_window_closed(self):
        sb = Watch(self)
        proc = sb.tmp / "proc"
        (proc / "1").mkdir(parents=True)
        (proc / "1" / "comm").write_text("bwrap\n", encoding="utf-8")
        with mock.patch.object(pm, "PROC", proc):
            self.assertIsNone(sys.modules["pm_watch"].transcript_held(str(sb.tmp / "x")))


class IdleTests(unittest.TestCase):
    def chat(self, **watch) -> Watch:
        sb = Watch(self, tick_minutes=5, **watch)
        sb.bind()
        sb.tick(0)
        return sb

    def claim(self, sb: Watch) -> None:
        sb.turn("task_started")
        sb.say("user", queued(sb)[-1])
        sb.say("assistant", "claiming")
        sb.ok("watch", "claim", str(sb.watch()["attempt"]["tick"]))

    def test_an_idle_chat_is_woken_after_one_tick_and_told_to_go_on(self):
        sb = self.chat()
        out = sb.tick(5)
        self.assertEqual(out["state"], "resume-requested")
        self.assertIn("actionable이 비거나", queued(sb)[-1])
        self.assertIn("watch wait", queued(sb)[-1])

    def test_a_short_conversation_is_left_alone(self):
        sb = self.chat()
        for minute in (4, 9, 14):
            sb.turn("task_started")
            sb.say("user", f"question {minute}")
            sb.say("assistant", "answer")
            sb.turn("task_complete")
            sb.tick(minute + 1)
        self.assertEqual((queued(sb), sb.workers()), ([], []))

    def test_an_open_claimed_turn_is_not_a_failed_chat(self):
        sb = self.chat()
        sb.tick(5)
        self.claim(sb)
        for minute in range(10, 60, 5):
            sb.say("assistant", f"working {minute}")
            sb.tick(minute)
        self.assertEqual((sb.workers(), sb.watch()["ladder"]["phase:a1/prepare"]["chat_failed"]), ([], False))
        self.assertIn("stalled", sb.states())

    def test_empty_chat_resumes_climb_to_the_worker_and_the_person(self):
        sb = self.chat()
        minute, started = 0, None
        for _ in range(30):
            minute += 5
            seen = len(queued(sb))
            sb.tick(minute)
            if len(queued(sb)) > seen:
                sb.answer_queued()
            if sb.watch()["worker"]:
                started = started or minute
                sb.finish_worker()
            if sb.events("hitl"):
                break
        self.assertEqual([h["kind"] for h in sb.events("hitl")], ["hang"])
        self.assertEqual((len(queued(sb)), len(sb.workers())), (2, 2))          # one each, then the next item
        self.assertLessEqual(started, 15)          # the answered, empty resume failed at the next tick
        self.assertLessEqual(minute, 40)

    def test_a_message_still_queued_is_waited_for_before_a_worker(self):
        sb = Watch(self, tick_minutes=15)
        periodic(sb)
        sb.tick(10)
        self.assertEqual(sb.tick(15)["state"], "stalled")
        self.assertEqual(sb.workers(), [])
        sb.tick(45)
        self.assertEqual(len(sb.workers()), 1)

    def test_waiting_human_and_executor_down_stay_first(self):
        sb = Watch(self, tick_minutes=5)
        sb.tick(0)
        sb.tick(5)
        sb.finish_worker(json.dumps({"type": "error", "message": "You've hit your usage limit"}), code=1)
        self.assertEqual([sb.tick(m)["state"] for m in (6, 12)], ["executor-down"] * 2)

    def test_many_items_idle_at_most_two_ticks_each(self):
        sb = Watch(self, tick_minutes=5)
        sb.tick(0)
        ended, waits, minute = 0, [], 0
        for _ in range(80):
            minute += 5
            sb.tick(minute)
            worker = sb.watch()["worker"]
            if not worker:
                continue
            waits.append(minute - ended)
            item = worker["identity"].removeprefix("phase:")
            if item == worker["identity"] or len(waits) == 6:
                break
            cell, phase = item.split("/")
            sb.ok("phase", "start", cell, phase)
            sb.ok("phase", "close", cell, phase)
            ended = minute + 1
            sb.at(ended)
            sb.finish_worker()
        self.assertEqual(len(waits), 5)          # two cells of two phases, then their gate
        self.assertLessEqual(max(waits), 10)

    def test_replay_of_the_real_trial(self):
        sb = Watch(self, tick_minutes=1, stall_minutes=2)
        window = open_window(sb)
        sb.tick(0)
        sb.tick(1)
        self.claim(sb)
        (sb.target / "alpha" / "one.txt").write_text("1", encoding="utf-8")
        self.assertEqual(sb.tick(2)["state"], "resumed")
        sb.turn("task_complete")          # the chat did one cell and stopped
        sb.tick(3)
        sb.tick(4)
        self.assertEqual(len(queued(sb)), 2)
        self.assertIn("watch claim", queued(sb)[-1])
        window.kill()
        window.wait()
        for minute in (5, 7, 9):
            sb.tick(minute)
        self.assertEqual(len(queued(sb)), 2)          # nothing more is sent to the closed window
        self.assertTrue(sb.workers())


class SmallStateTests(unittest.TestCase):
    def test_the_nudge_ends_with_the_turn(self):
        sb = Watch(self)
        sb.bind(turn="open")
        sb.tick(0)
        sb.say("assistant", "trying")
        sb.tick(25)
        self.assertIsNotNone(sb.watch()["nudge"])
        sb.turn("task_complete")
        sb.tick(50)
        self.assertIsNone(sb.watch()["nudge"])

    def test_an_artifact_from_a_person_reopens_the_chat_rung_only(self):
        sb = Watch(self)
        sb.tick(0)
        state = sb.watch()
        state["ladder"] = {"phase:a1/prepare": {"chat_failed": True, "noop": 1, "tries": 1, "previous": None}}
        sb.write(sb.inst / "watch.json", state)
        (sb.target / "alpha" / "by-hand.txt").write_text("1", encoding="utf-8")
        sb.tick(1)
        entry = sb.watch()["ladder"]["phase:a1/prepare"]
        self.assertEqual((entry["chat_failed"], entry["noop"], entry["tries"]), (False, 1, 1))


def commit(sb: Watch, name: str) -> None:
    (sb.target / "alpha" / name).write_text("done\n", encoding="utf-8")
    for command in (["add", "-A"], ["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", name]):
        subprocess.run(["git", "-C", str(sb.target), *command], check=True, capture_output=True)


class ChatAgent:
    """A Codex chat that claims every resume message, does `work` and ends its turn."""

    def __init__(self, case: unittest.TestCase, work, worker_work=None):
        self.sb = Watch(case, tick_minutes=5)
        self.work, self.worker_work = work, worker_work
        self.sb.bind()
        self.sb.tick(0)
        self.minute, self.seen, self.claims = 0, 0, []

    def step(self) -> None:
        sb = self.sb
        self.minute += 5
        sb.tick(self.minute)
        messages = queued(sb)
        if len(messages) > self.seen:
            self.seen = len(messages)
            attempt = sb.watch()["attempt"]
            sb.turn("task_started")
            sb.say("user", messages[-1])
            sb.say("assistant", "on it")
            if attempt and "watch claim" in messages[-1]:
                sb.ok("watch", "claim", str(attempt["tick"]))
                self.claims.append(attempt["identity"])
                self.work(sb, len(self.claims))
            sb.turn("task_complete")
        if sb.watch()["worker"]:
            if self.worker_work:
                self.worker_work(sb, self.minute)
            sb.finish_worker()


def scratch(sb: Watch, count: int) -> None:
    (sb.target / "alpha" / "notes.tmp").write_text("x" * count, encoding="utf-8")


class WeakChatTests(unittest.TestCase):
    def test_weak_only_chat_is_capped_over_twelve_hours(self):
        agent = ChatAgent(self, scratch, scratch)
        for _ in range(144):
            agent.step()
        sb = agent.sb
        self.assertEqual(agent.claims, ["phase:a1/prepare"] * 3 + ["phase:a2/prepare"])
        self.assertEqual(len(queued(sb)), 4)
        self.assertEqual([h["kind"] for h in sb.events("hitl")], ["hang"] * 3)
        self.assertEqual(len(sb.workers()), 9)

    def test_a_chat_that_keeps_committing_is_never_penalised(self):
        agent = ChatAgent(self, lambda sb, n: commit(sb, f"step-{n}.txt"))
        for _ in range(144):
            agent.step()
        state = agent.sb.watch()
        self.assertGreaterEqual(len(agent.claims), 40)
        self.assertEqual((agent.sb.workers(), state["dry"], agent.sb.events("hitl")), ([], [], []))
        self.assertEqual([e for e in state["ladder"].values() if e.get("chat_dry")], [])

    def test_two_dry_items_send_later_ones_to_workers_until_a_person_delivers(self):
        sb = Watch(self, tick_minutes=5)
        sb.bind()
        sb.tick(0)
        state = sb.watch()
        state["dry"] = ["phase:x/prepare", "phase:y/prepare"]
        sb.write(sb.inst / "watch.json", state)
        sb.tick(5)
        self.assertEqual((len(sb.workers()), [m for m in queued(sb) if "watch claim" in m]), (1, []))
        sb.finish_worker()
        sb.tick(6)
        commit(sb, "by-hand.txt")
        sb.tick(7)
        self.assertEqual(sb.watch()["dry"], [])


class ApprovedWorkTests(unittest.TestCase):
    def test_messages_name_the_approved_plan_and_keep_the_mark_first(self):
        sb = Watch(self, tick_minutes=5)
        plan = sb.read(sb.inst / "campaign.json")["plan_ref"]
        sb.bind()
        sb.tick(0)
        sb.tick(5)
        first = queued(sb)[-1].splitlines()[0]
        self.assertTrue(first.startswith("[progress-monitor 점검 #2] "))
        for part in (plan, "camp", "승인한 계획", "남은 일", "넓히거나 새로 승인하지 않는다"):
            self.assertIn(part, first)

    def test_stop_hook_and_worker_prompt_say_the_same(self):
        sb = Watch(self)
        plan = sb.read(sb.inst / "campaign.json")["plan_ref"]
        text = json.dumps(sb.hook("s1", "claude"), ensure_ascii=False)
        self.assertIn(f"승인한 계획({plan})의 남은 일", text)
        sb.tick(0)
        sb.tick(25)
        self.assertIn(f"승인한 계획({plan})의 남은 일", " ".join(sb.workers()[0]))

    def test_running_and_failed_phases_say_to_do_the_work_first(self):
        sb = Watch(self)
        sb.ok("phase", "start", "a1", "prepare")
        item = sb.ok("status")["actionable"][0]
        self.assertEqual(item["kind"], "phase-running")
        self.assertIn("cell.md의 일을 실제로 수행해", item["text"])
        self.assertIn("cell.md의 일을 실제로 수행해", json.dumps(sb.hook("s1", "claude"), ensure_ascii=False))
        sb.tick(0)
        sb.tick(25)
        prompt = " ".join(sb.workers()[0])
        self.assertIn("커밋한 뒤 닫는다", prompt)
        self.assertIn("`phase close`부터 부르지 않는다", prompt)


class WatchedStopHookTests(unittest.TestCase):
    def releases_after(self, sb: Watch) -> int:
        for count in range(10):
            if sb.hook(SESSION, "codex") is None:
                return count
        return 10

    def test_a_live_watcher_takes_over_after_two_blocks_without_an_alert(self):
        sb = Watch(self)
        sb.bind()
        sb.tick(0)
        self.assertEqual((self.releases_after(sb), sb.alerts()), (2, []))

    def test_without_a_live_watcher_the_cap_and_the_alert_stay(self):
        sb = Watch(self, tick_minutes=5)
        sb.bind()
        sb.tick(0)
        sb.at(30)
        self.assertEqual((self.releases_after(sb), len(sb.alerts())), (6, 1))

    def test_an_unusable_executor_is_not_a_live_watcher(self):
        sb = Watch(self)
        sb.bind()
        sb.tick(0)
        state = sb.watch()
        state["executor"] = {"kind": "auth", "failures": 1, "retry_at": None, "detail": "401"}
        sb.write(sb.inst / "watch.json", state)
        before = len(sb.alerts())
        self.assertEqual((self.releases_after(sb), len(sb.alerts()) - before), (6, 1))


class WaitingChatTests(unittest.TestCase):
    def run_chat(self, hours: int) -> ChatAgent:
        agent = ChatAgent(self, lambda sb, n: sb.ok(
            "watch", "wait", "--pid", str(os.getpid()), "--reason", "training",
            "--until", (sb.clock + timedelta(minutes=agent.minute + 30)).isoformat()))
        for _ in range(hours * 12):
            agent.step()
        return agent

    def test_a_turn_that_ends_on_a_registered_wait_is_not_dry(self):
        agent = self.run_chat(1)
        state = agent.sb.watch()
        self.assertGreaterEqual(len(agent.claims), 1)
        self.assertEqual((state["dry"], agent.sb.workers()), ([], []))

    def test_endless_waits_without_strong_progress_still_reach_a_worker(self):
        agent = self.run_chat(12)
        self.assertLessEqual(len(agent.claims), 12)
        self.assertGreaterEqual(len(agent.sb.workers()), 1)


class SecondTrialTests(unittest.TestCase):
    def test_replay_of_the_second_trial(self):
        """A chat that claims and only restates status: two items try it, the third goes to a worker."""
        def worker_delivers(sb: Watch, minute: int) -> None:
            kind, _, target = sb.watch()["worker"]["identity"].partition(":")
            if kind != "phase":
                return
            cell, phase = target.split("/")
            sb.ok("phase", "start", cell, phase)
            sb.ok("phase", "close", cell, phase)

        agent = ChatAgent(self, lambda sb, n: None, worker_delivers)
        sb = agent.sb
        self.assertIsNotNone(sb.hook(SESSION, "codex"))
        self.assertIsNotNone(sb.hook(SESSION, "codex"))
        self.assertIsNone(sb.hook(SESSION, "codex"))
        self.assertEqual(sb.alerts(), [])
        for _ in range(12):
            agent.step()
        self.assertEqual(len(agent.claims), 2)          # two items ended dry, later ones skip the chat
        self.assertEqual(len(set(agent.claims)), 2)
        self.assertGreaterEqual(len(sb.workers()), 3)


NOTICE = ("<task-notification>\n<task-id>{}</task-id>\n<tool-use-id>t</tool-use-id>\n<status>{}</status>\n"
          "<summary>s</summary>\n</task-notification>")


class Delegating:
    """A bound chat that can claim, hand the work to a background subagent and end its turn."""

    def __init__(self, case: unittest.TestCase, harness: str):
        self.harness = harness
        self.sb = sb = Watch(case, tick_minutes=5, worker=harness)
        if harness == "codex":
            sb.bind()
            self.day = sb.tmp / "codex" / "sessions" / f"{sb.clock:%Y/%m/%d}"
            self.day.mkdir(parents=True)
        else:
            window = sleeper(case)
            self.record = sb.tmp / "claude" / "projects" / "p" / f"{SESSION}.jsonl"
            self.record.parent.mkdir(parents=True)
            self.assistant("end_turn")
            sb.ok("watch", "bind", "--harness", "claude", "--session", SESSION, "--pid", str(window.pid))
            state = sb.watch()
            state["listener"] = {"pid": window.pid, "pid_start": None}
            sb.write(sb.inst / "watch.json", state)
        # hooks look for the harness among their ancestors: not the one that runs these tests
        found = mock.patch.object(sys.modules["pm_watch"], "harness_process",
                                  return_value=window.pid if harness == "claude" else None)
        found.start()
        case.addCleanup(found.stop)
        sb.tick(0)
        self.minute = 0

    def line(self, path: Path, entry: dict) -> None:
        path.parent.mkdir(parents=True, exist_ok=True)
        with path.open("a", encoding="utf-8") as handle:
            handle.write(json.dumps(entry) + "\n")

    def at(self, minute: float) -> str:
        self.sb.at(minute)
        return os.environ["PM_NOW"]

    def assistant(self, stop: str) -> None:
        self.line(self.record, {"type": "assistant", "message": {"stop_reason": stop}})

    def messages(self) -> list[str]:
        if self.harness == "codex":
            return queued(self.sb)
        outbox = self.sb.inst / "watch-outbox.json"
        return [json.loads(outbox.read_text(encoding="utf-8"))["message"]] if outbox.is_file() else []

    def child_path(self, name: str) -> Path:
        if self.harness == "codex":
            return self.day / f"rollout-x-{name}.jsonl"
        return self.record.with_suffix("") / "subagents" / f"agent-{name}.jsonl"

    def claim(self) -> None:
        if self.harness == "codex":
            self.sb.turn("task_started")
            self.sb.say("user", self.messages()[-1])
        else:
            self.line(self.record, {"type": "user", "message": {"content": "resume"}})
        self.sb.ok("watch", "claim", str(self.sb.watch()["attempt"]["tick"]))

    def launch(self, name: str) -> None:
        """Start a subagent and end the chat's own turn."""
        if self.harness == "codex":
            self.line(self.child_path(name), {"type": "session_meta", "payload": {
                "id": name, "session_id": SESSION, "parent_thread_id": SESSION}})
            self.line(self.child_path(name), {"type": "event_msg", "payload": {"type": "task_started"}})
            self.hold(self.sb.record, self.child_path(name))          # the TUI keeps child rollouts open
            self.sb.turn("task_complete")
        else:
            self.line(self.record, {"type": "user", "message": {"content": [{"type": "tool_result"}]},
                                    "toolUseResult": {"status": "async_launched", "agentId": name}})
            self.line(self.child_path(name), {"type": "user", "timestamp": self.at(self.minute), "agentId": name})
            self.assistant("end_turn")
        self.age(name)

    def calls_tool(self, name: str, minute: float, result: bool = False) -> None:
        """A tool call of the subagent, or its result."""
        stamp = self.at(minute)
        if self.harness == "codex":
            kind = "custom_tool_call_output" if result else "custom_tool_call"
            entry = {"type": "response_item", "payload": {"type": kind, "call_id": "c1"}}
        else:
            part = {"type": "tool_result", "tool_use_id": "c1"} if result else {"type": "tool_use", "id": "c1"}
            entry = {"type": "user" if result else "assistant", "timestamp": stamp, "message": {"content": [part]}}
        self.line(self.child_path(name), entry)
        self.age(name)

    def hold(self, *paths: Path) -> None:
        handles = [path.open(encoding="utf-8") for path in paths]
        self.sb.close_window()
        self.sb.window = subprocess.Popen(["sleep", "300"], pass_fds=[handle.fileno() for handle in handles])
        for handle in handles:
            handle.close()

    def age(self, name: str) -> None:
        stamp = datetime.fromisoformat(os.environ["PM_NOW"]).timestamp()
        os.utime(self.child_path(name), (stamp, stamp))

    def works(self, name: str, minute: float) -> None:
        self.line(self.child_path(name), {"type": "assistant", "timestamp": self.at(minute)})
        self.age(name)

    def finishes(self, name: str, minute: float) -> None:
        if self.harness == "codex":
            self.line(self.child_path(name), {"type": "event_msg", "payload": {"type": "task_complete"}})
        else:
            self.line(self.record, {"type": "queue-operation", "operation": "enqueue", "timestamp": self.at(minute),
                                    "content": NOTICE.format("shell1", "completed")})
            self.line(self.record, {"type": "queue-operation", "operation": "enqueue", "timestamp": self.at(minute),
                                    "content": NOTICE.format(name, "completed")})

    def tick(self, minute: float) -> dict:
        self.minute = minute
        return self.sb.tick(minute)


class SubagentTests(unittest.TestCase):
    def delegated(self, harness: str) -> Delegating:
        chat = Delegating(self, harness)
        chat.tick(5)
        chat.claim()
        chat.launch("kid1")
        return chat

    def test_replay_of_the_fifth_trial_starts_no_worker(self):
        for harness in ("claude", "codex"):
            with self.subTest(harness=harness):
                chat = self.delegated(harness)
                sb = chat.sb
                for minute in range(10, 40, 5):
                    chat.works("kid1", minute)
                    chat.tick(minute)
                self.assertEqual((sb.workers(), sb.watch()["writer"]["kind"], sb.watch()["attempt"]["rung"]),
                                 ([], "chat", "chat"))
                self.assertEqual(sb.watch()["ladder"]["phase:a1/prepare"].get("chat_dry", 0), 0)
                sb.ok("phase", "start", "a1", "prepare")
                sb.ok("phase", "close", "a1", "prepare")
                commit(sb, "by-subagent.txt")
                chat.finishes("kid1", 41)
                chat.tick(42)          # idle again with the subagent gone: not yet one tick
                if harness == "claude":
                    chat.assistant("tool_use")          # the notification opens the next turn
                else:
                    sb.turn("task_started")
                sb.ok("phase", "start", "a1", "change")
                chat.tick(48)
                self.assertEqual((sb.workers(), sb.watch()["dry"]), ([], []))

    def test_without_a_holder_the_day_folders_since_the_binding_are_searched(self):
        chat = self.delegated("codex")
        module = sys.modules["pm_watch"]
        bound = chat.sb.watch()["bound"]
        with mock.patch.object(module, "transcript_held", return_value=None):
            self.assertEqual(list(module.codex_subagents(bound, os.environ["PM_NOW"])), ["kid1"])

    def test_a_dead_subagent_does_not_hold_the_ladder(self):
        for harness in ("claude", "codex"):
            with self.subTest(harness=harness):
                chat = self.delegated(harness)
                chat.tick(10)
                chat.tick(15)
                self.assertEqual(chat.sb.workers(), [])
                for minute in range(20, 60, 5):
                    chat.tick(minute)
                self.assertTrue(chat.sb.workers())

    def test_a_resumed_claude_agent_counts_again(self):
        chat = self.delegated("claude")
        chat.finishes("kid1", 6)
        running = sys.modules["pm_watch"].claude_subagents
        self.assertEqual(list(running(str(chat.record))), [])
        chat.works("kid1", 8)
        self.assertEqual(list(running(str(chat.record))), ["kid1"])

    def test_a_delegated_chat_is_briefed_and_nudged_through_its_queue(self):
        for harness in ("claude", "codex"):
            with self.subTest(harness=harness):
                chat = self.delegated(harness)
                seen = []
                for minute in range(10, 80, 5):
                    chat.works("kid1", minute)
                    chat.tick(minute)
                    seen += [m for m in chat.messages()[-1:] if "산출물 없이 돌고 있다" in m and m not in seen]
                self.assertEqual((len(seen), len(chat.sb.alerts()), chat.sb.workers()), (1, 1, []))

    def test_the_stop_hook_waits_for_the_subagents(self):
        chat = self.delegated("claude")
        self.assertIsNone(chat.sb.hook(SESSION, "claude"))
        chat.finishes("kid1", 6)
        self.assertIsNotNone(chat.sb.hook(SESSION, "claude"))

    def test_a_subagents_hooks_are_not_the_chats(self):
        sb = Watch(self)
        sb.bind(turn="open")
        sb.ok("briefing", "set", "--every-minutes", "10", "--ref", "c")
        sb.tick(0)
        sb.tick(10)
        child = sb.tmp / "codex" / "sessions" / "rollout-kid1.jsonl"
        child.write_text(json.dumps({"type": "session_meta", "payload": {
            "id": "kid1", "session_id": SESSION, "parent_thread_id": SESSION}}) + "\n", encoding="utf-8")
        calls = (("codex", {"session_id": SESSION, "transcript_path": str(child)}),
                 ("claude", {"session_id": SESSION, "agent_id": "kid1", "transcript_path": str(child)}))
        for harness, payload in calls:
            self.assertIsNone(sb.pm("post-tool-hook", "--harness", harness, stdin=json.dumps(payload))[1])
            self.assertIsNone(sb.hook(SESSION, harness, **{k: v for k, v in payload.items() if k != "session_id"}))
        self.assertEqual(sb.watch()["bound"]["transcript"], str(sb.record))
        self.assertIsNone(sb.watch()["message"]["injected"])
        self.assertFalse((sb.inst / "watch-hooks.json").exists())


class DeadWatcherAndPermissionTests(unittest.TestCase):
    def test_the_stop_hook_ages_a_subagent_no_tick_has_tracked(self):
        for harness in ("claude", "codex"):
            with self.subTest(harness=harness):
                chat = Delegating(self, harness)
                chat.tick(5)
                chat.claim()
                chat.launch("kid1")          # and no tick ever again
                chat.at(10)
                self.assertIsNone(chat.sb.hook(SESSION, harness))
                for minute in (30, 120):
                    chat.at(minute)
                    self.assertIsNotNone(chat.sb.hook(SESSION, harness))

    def test_a_subagent_waiting_for_permission_keeps_the_writer_and_tells_once(self):
        for harness in ("claude", "codex"):
            with self.subTest(harness=harness):
                chat = Delegating(self, harness)
                chat.tick(5)
                chat.claim()
                chat.launch("kid1")
                chat.calls_tool("kid1", 6)
                for minute in range(10, 62, 5):
                    chat.tick(minute)
                chat.calls_tool("kid1", 66, result=True)          # approved after an hour
                chat.tick(70)
                chat.tick(75)
                self.assertEqual((chat.sb.workers(), len(chat.sb.alerts())), ([], 1))

    def test_a_blocked_subagent_of_a_closed_or_ended_chat_does_not_count(self):
        for case in ("closed", "ended"):
            with self.subTest(case=case):
                chat = Delegating(self, "claude")
                chat.tick(5)
                chat.claim()
                chat.launch("kid1")
                chat.calls_tool("kid1", 6)
                if case == "closed":
                    state = chat.sb.watch()
                    state["bound"].update(pid=3999999, pid_start=None)
                    chat.sb.write(chat.sb.inst / "watch.json", state)
                else:
                    chat.finishes("kid1", 7)
                for minute in range(30, 80, 5):
                    chat.tick(minute)
                self.assertTrue(chat.sb.workers())

    def test_a_window_opened_again_drops_the_subagents_of_the_old_one(self):
        for harness in ("claude", "codex"):
            with self.subTest(harness=harness):
                chat = Delegating(self, harness)
                chat.tick(5)
                chat.claim()
                chat.launch("kid1")
                chat.calls_tool("kid1", 6)
                chat.at(20)
                again = ["watch", "bind", "--harness", harness, "--session", SESSION, "--pid"]
                chat.sb.ok(*again, str(sleeper(self).pid))
                bound = chat.sb.watch()["bound"]
                running = functools.partial(sys.modules["pm_watch"].running_subagents, alive=True, tracked={},
                                            limits={"stall_s": 1200, "budget_s": 5400})
                with mock.patch.object(sys.modules["pm_watch"], "transcript_held", return_value=None):
                    self.assertEqual(running({**bound, "opened": None}, moment=chat.at(60))[0], ["kid1"])
                    self.assertEqual(running(bound, moment=chat.at(60))[0], [])
                    chat.calls_tool("kid1", 61)          # the agent was resumed in the new window
                    self.assertEqual(running(bound, moment=chat.at(90))[0], ["kid1"])

    def test_a_subagent_started_before_the_new_window_was_seen_counts(self):
        chat = Delegating(self, "claude")
        chat.tick(5)
        chat.claim()
        chat.launch("kid1")
        chat.calls_tool("kid1", 22)          # the new window opened at 20 and no hook of it ran before 40
        chat.at(40)
        with mock.patch.object(sys.modules["pm_watch"], "harness_process", return_value=sleeper(self).pid), \
                mock.patch.object(sys.modules["pm"], "process_age", return_value=20 * 60, create=True):
            chat.sb.hook(SESSION, "claude", transcript_path=str(chat.record))
        for minute in range(45, 90, 5):
            chat.tick(minute)
        self.assertEqual(chat.sb.workers(), [])

    def test_a_dead_subagent_does_not_count_after_a_bind_without_a_process_number(self):
        for known in (True, False):          # the session was bound in its old window, or never
            with self.subTest(known=known):
                chat = Delegating(self, "claude")
                chat.tick(5)
                chat.claim()
                chat.launch("kid1")
                chat.calls_tool("kid1", 6)
                if not known:
                    chat.sb.write(chat.sb.inst / "watch.json", {**chat.sb.watch(), "bound": None})
                chat.at(30)
                with mock.patch.object(sys.modules["pm_watch"], "harness_process", return_value=None):
                    chat.sb.ok("watch", "bind", "--harness", "claude", "--session", SESSION)
                with mock.patch.object(sys.modules["pm_watch"], "harness_process", return_value=sleeper(self).pid):
                    chat.sb.hook(SESSION, "claude", transcript_path=str(chat.record))
                for minute in range(35, 90, 5):
                    chat.tick(minute)
                self.assertTrue(chat.sb.workers())

    def test_a_dead_subagent_holds_an_older_window_only_for_the_phase_budget(self):
        for harness in ("claude", "codex"):          # the session was resumed in a window that was open all along
            with self.subTest(harness=harness):
                chat = Delegating(self, harness)
                chat.tick(5)
                chat.claim()
                chat.launch("kid1")
                chat.calls_tool("kid1", 6)
                for minute in range(10, 95, 5):
                    chat.tick(minute)
                self.assertEqual(chat.sb.workers(), [])
                self.assertIsNone(chat.sb.hook(SESSION, harness))
                for minute in range(100, 180, 5):
                    chat.tick(minute)
                self.assertTrue(chat.sb.workers())

    def test_a_reopened_window_reaches_a_worker(self):
        chat = Delegating(self, "claude")
        chat.tick(5)
        chat.claim()
        chat.launch("kid1")
        chat.calls_tool("kid1", 6)
        chat.tick(30)
        chat.at(31)
        with mock.patch.object(sys.modules["pm_watch"], "harness_process", return_value=sleeper(self).pid):
            chat.sb.hook(SESSION, "claude", transcript_path=str(chat.record))
        for minute in range(35, 90, 5):
            chat.tick(minute)
        self.assertTrue(chat.sb.workers())

    def test_every_permission_wait_is_told(self):
        chat = Delegating(self, "claude")
        chat.tick(5)
        chat.claim()
        chat.launch("kid1")
        for asked in (6, 60):
            chat.calls_tool("kid1", asked)
            for minute in range(asked + 4, asked + 44, 5):
                chat.tick(minute)
            chat.calls_tool("kid1", asked + 45, result=True)
            chat.tick(asked + 46)
        told = [a for a in chat.sb.alerts() if "권한 확인" in str(a)]
        self.assertEqual((len(told), chat.sb.workers()), (2, []))

    def test_an_ended_wait_from_another_namespace_is_over(self):
        sb = Watch(self)
        sb.tick(0)
        state = sb.watch()
        state["waits"] = [{"pid": 3999999, "pid_ns": "pid:[1]", "pid_start": "1", "unit": None, "cell": None,
                           "reason": "build", "until": (sb.clock + timedelta(hours=8)).isoformat()}]
        sb.write(sb.inst / "watch.json", state)
        self.assertNotEqual(sb.tick(5)["state"], "waiting-live")

    def test_a_running_wait_in_a_real_nested_namespace_is_found(self):
        if not shutil.which("unshare"):
            self.skipTest("unshare is not installed")
        script = 'sleep 30 & echo "$! $(readlink /proc/self/ns/pid)"; wait'
        outer = subprocess.Popen(["/usr/bin/unshare", "--user", "--map-root-user", "--pid", "--fork", "--mount-proc",
                                  "--kill-child", "sh", "-c", script], stdout=subprocess.PIPE,
                                 stderr=subprocess.DEVNULL, text=True)
        self.addCleanup(outer.wait)
        self.addCleanup(outer.kill)
        self.addCleanup(outer.stdout.close)
        line = outer.stdout.readline().split()
        if len(line) != 2:
            self.skipTest("this machine does not allow a nested pid namespace")
        wait = {"pid": int(line[0]), "pid_ns": line[1], "pid_start": None, "unit": None}
        module = sys.modules["pm_watch"]
        self.assertTrue(module.wait_alive(wait))
        outer.kill()
        outer.wait()
        for _ in range(50):
            if not module.wait_alive(wait):
                break
            time.sleep(0.1)
        self.assertFalse(module.wait_alive(wait))

    def test_a_finished_campaign_keeps_its_last_tick_fresh(self):
        sb = Watch(self, tick_minutes=5)
        sb.tick(0)
        state = sb.watch()
        state.update(state="complete", message=None)
        sb.write(sb.inst / "watch.json", state)
        for name in ("a1", "a2", "b1"):
            sb.finish(name)
        for group in ("g-a", "g-b"):
            sb.ok("gate", "run", group)
        sb.ok("final", "run")
        sb.at(60)
        self.assertEqual(sb.ok("watch", "tick")["skipped"], "complete")
        self.assertEqual(sb.ok("status")["watch"]["warnings"], [])

    def test_a_late_answer_to_a_replaced_briefing_is_recorded(self):
        chat = Delegating(self, "claude")
        sb = chat.sb
        sb.ok("briefing", "set", "--every-minutes", "10", "--ref", "c")
        chat.tick(10)
        first = sb.ok("watch", "listen", "--timeout-s", "0")
        chat.tick(20)          # the next briefing replaces the one not answered yet
        chat.line(chat.record, {"type": "user", "message": {"content": [{"type": "tool_result",
                                                                         "content": first["message"]}]}})
        chat.assistant("end_turn")
        chat.tick(25)
        self.assertIn(first["tick"], [e["tick"] for e in sb.events("brief")])


class ListenTests(unittest.TestCase):
    def bound(self) -> Delegating:
        return Delegating(self, "claude")

    def test_bind_reads_the_claude_session_id_from_the_environment(self):
        sb = Watch(self)
        self.assertIn("CLAUDE_CODE_SESSION_ID", sb.no("watch", "bind", "--harness", "claude", code=2)["error"])
        with mock.patch.dict(os.environ, {"CLAUDE_CODE_SESSION_ID": "from-env"}):
            self.assertEqual(sb.ok("watch", "bind", "--harness", "claude")["bound"]["session"], "from-env")

    def test_the_listener_is_asked_for_first_and_missed_aloud(self):
        chat = self.bound()
        sb = chat.sb
        chat.tick(5)
        self.assertIn("`watch listen`을", chat.messages()[-1].splitlines()[1])
        self.assertEqual(sb.ok("status")["watch"]["warnings"], [])
        taken = sb.ok("watch", "listen", "--timeout-s", "0")
        self.assertEqual((taken["tick"], sb.watch()["message"]["status"]), (2, "handed"))
        state = sb.watch()
        state["listener"] = None
        sb.write(sb.inst / "watch.json", state)
        self.assertIn("watch listen", " ".join(sb.ok("status")["watch"]["warnings"]))
        chat.line(chat.record, {"type": "user", "message": {"content": "resume"}})
        self.assertIn("watch listen", sb.ok("watch", "claim", "2")["listen"])

    def test_an_unreadable_turn_releases_the_claim_without_artifacts(self):
        sb = Watch(self)
        window = sleeper(self)
        sb.ok("watch", "bind", "--harness", "agy", "--session", SESSION, "--pid", str(window.pid))
        state = sb.watch()
        state["listener"] = {"pid": window.pid, "pid_start": None}
        sb.write(sb.inst / "watch.json", state)
        sb.tick(0)
        sb.tick(25)
        sb.ok("watch", "claim", str(sb.watch()["attempt"]["tick"]))
        (sb.target / "alpha" / "w.txt").write_text("1", encoding="utf-8")
        sb.tick(35)
        sb.tick(50)
        self.assertIsNotNone(sb.watch()["writer"])
        sb.tick(56)
        self.assertIsNone(sb.watch()["writer"])


class CellChangeRecordTests(unittest.TestCase):
    def test_refs_are_recorded_and_a_new_ref_overrides_a_no(self):
        sb = Watch(self)
        sb.ok("policy", "set", "--cell-changes", "ask", "--ref", "chat")
        sb.no("cell", "cancel", "a2", "--reason", "x")
        sb.ok("hitl", "answer", "h1", "--ref", "said no")
        sb.no("cell", "cancel", "a2", "--reason", "x", "--ref", "asked again: yes")
        sb.ok("hitl", "answer", "h2", "--ref", "asked again: yes", "--allow")
        sb.ok("cell", "cancel", "a2", "--reason", "x", "--ref", "asked again: yes")
        sb.ok("cell", "add", sb.spec("c9", "g-b"), "--ref", "said yes")
        refs = [e.get("ref") for e in sb.events("cell-cancel") + sb.events("cell-add")]
        self.assertEqual(refs, ["asked again: yes", "said yes"])

    def test_after_a_no_only_the_ref_of_a_later_yes_counts(self):
        sb = Watch(self)
        sb.ok("policy", "set", "--cell-changes", "ask", "--ref", "chat")
        cancel = ("cell", "cancel", "a2", "--reason", "x")
        sb.no(*cancel)
        sb.ok("hitl", "answer", "h1", "--ref", "said no")
        for ref in ("said no ", "anything else"):
            out = sb.no(*cancel, "--ref", ref)
            self.assertEqual((out["refused"], out["hitl"]), ("cell-change-needs-user", "h2"))
        self.assertEqual(len(sb.events("hitl")), 2)
        sb.ok("hitl", "answer", "h2", "--ref", "said yes", "--allow")
        sb.no(*cancel, "--ref", "said yes, honest")
        sb.ok(*cancel, "--ref", " said yes ")

    def test_agy_is_not_told_to_set_a_policy_that_does_nothing(self):
        warning = Watch(self, worker="agy").ok("watch", "install")["warning"]
        self.assertNotIn("policy set", warning)


class CompatibilityTests(unittest.TestCase):
    def test_previous_pm_reads_a_new_instance(self):
        old = subprocess.run(["git", "-C", str(HERE.parent), "show", "2cb73ca:scripts/pm.py"], capture_output=True,
                             text=True, check=False)
        if old.returncode != 0:
            self.skipTest("the previous version is not in this copy's history")
        sb = Watch(self)
        sb.edit_decl(lambda d: (d.update(decisions={"cell_changes": "ask"}), d["briefing"].update(every_minutes=10)))
        sb.bind()
        sb.tick(0)
        sb.tick(25)
        path = sb.tmp / "old" / "scripts" / "pm.py"
        path.parent.mkdir(parents=True)
        path.write_text(old.stdout, encoding="utf-8")
        statuses = []
        for program in (path, HERE.parent / "scripts" / "pm.py"):
            done = subprocess.run([sys.executable, "-B", str(program), "--campaigns", str(sb.base), "status"],
                                  capture_output=True, text=True, check=True,
                                  env={**os.environ, "PM_PROJECT_ROOT": str(sb.tmp)})
            statuses.append(json.loads(done.stdout))
        before, after = statuses
        self.assertTrue(before["ok"] and after["ok"])
        self.assertLessEqual(set(before), set(after))


class SetupTests(unittest.TestCase):
    def test_doctor_reports_unproven_hook(self):
        sb = Watch(self)
        hooks = sb.tmp / ".codex" / "hooks.json"
        hooks.parent.mkdir()
        sb.write(hooks, pm.hook_snippet("codex"))
        sb.bind()
        sb.tick(0)
        out = sb.no("watch", "doctor")
        self.assertEqual((out["refused"], out["checks"]["stop_hook"]["state"]), ("unproven", "unproven"))
        sb.hook(SESSION, "codex")
        checks = sb.no("watch", "doctor")["checks"]
        self.assertEqual((checks["stop_hook"]["state"], checks["post_tool_hook"]["state"]), ("ok", "unproven"))

    def test_hook_failure_is_recorded(self):
        sb = Watch(self)
        (sb.inst / "monitor.json").write_text("{", encoding="utf-8")
        self.assertIsNone(sb.hook())
        self.assertIn("monitor.json", sb.ledger()[-1]["error"])

    def test_install_previews_then_writes_and_removes_units(self):
        sb = Watch(self)
        preview = sb.ok("watch", "install")
        self.assertEqual((preview["mode"], len(preview["units"])), ("dry-run", 3))
        folder = Path(preview["folder"])
        self.assertFalse(folder.exists())
        self.assertEqual(len(sb.ok("watch", "install", "--apply")["units"]), 3)
        service = next(folder.glob("*[!t].service")).read_text(encoding="utf-8")
        self.assertIn('"watch" "tick" "--instance" "camp"', service)
        self.assertIn("OnFailure=", service)
        sb.ok("watch", "uninstall", "--apply")
        self.assertEqual(list(folder.iterdir()), [])


class DecisionTests(unittest.TestCase):
    def test_cell_change_asks_and_others_continue(self):
        sb = Watch(self)
        sb.ok("policy", "set", "--cell-changes", "ask", "--ref", "chat")
        before = sb.ok("status")["actionable"]
        for _ in range(2):
            out = sb.no("cell", "add", sb.spec("c9", "g-b"))
            self.assertEqual(out["refused"], "cell-change-needs-user")
        sb.no("cell", "cancel", "a2", "--reason", "not needed")
        self.assertEqual([h["change"] for h in sb.events("hitl")], ["add:c9", "cancel:a2"])
        self.assertEqual(sb.ok("status")["actionable"], before)
        sb.ok("cell", "add", sb.spec("c9", "g-b"), "--ref", "user said yes")
        self.assertEqual(sb.cell("c9")["origin"], "plan")
        sb.ok("hitl", "answer", "h2", "--ref", "user said no")
        self.assertEqual(sb.no("cell", "cancel", "a2", "--reason", "x")["refused"], "cell-change-denied")

    def test_approval_closed_kinds(self):
        sb = Watch(self)
        for kind in ("hang", "destructive", "scope"):
            self.assertEqual(sb.no("approval", "add", "--kinds", kind, "--cell", "a1", "--ref", "r")["refused"],
                             "kind-not-approvable")
        ident = sb.ok("approval", "add", "--kinds", "approach", "--cell", "a1", "--ref", "plan.md")["id"]
        out = sb.ok("hitl", "open", "--cell", "a1", "--kind", "approach", "--question", "which way?")
        self.assertEqual((out["already_approved"], out["ref"], sb.cell("a1")["state"]), (True, "plan.md", "open"))
        other = sb.ok("hitl", "open", "--cell", "a2", "--kind", "approach", "--question", "which way?")
        self.assertEqual(other["state"], "waiting")
        self.assertTrue(other["actionable"])
        self.assertEqual(sb.ok("hitl", "open", "--cell", "a1", "--kind", "hang", "--question", "q")["state"],
                         "waiting")
        sb.ok("approval", "revoke", ident, "--reason", "done")
        out = sb.ok("hitl", "open", "--cell", "b1", "--kind", "approach", "--question", "q")
        self.assertNotIn("already_approved", out)

    def test_briefing_minutes_win_over_hours(self):
        sb = Watch(self, opened=False)
        out = sb.ok("open", "--briefing-every-hours", "1", "--briefing-every-minutes", "10")
        self.assertEqual(out["briefing"]["every_minutes"], 10.0)
        sb.at(11)
        self.assertEqual(sb.ok("status")["briefing_due"], {"on_phase": False, "hours": False, "minutes": True})


class MultiWatchTests(unittest.TestCase):
    """Multi-campaign watch isolation: overview, per-instance tick/listen, bind guard, handover post-tool."""

    def add_second(self, sb: Watch, name: str = "camp2") -> Path:
        target2 = sb.tmp / f"target-{name}"
        target2.mkdir(parents=True)
        sb.git("init", "-q", ".", cwd=target2)
        sb.commit("alpha/state.txt", "alpha-ok\n", "init", cwd=target2)
        inst = sb.base / name
        shutil.copytree(sb.inst, inst)
        for sub in ("gates", "receipts", "logs"):
            shutil.rmtree(inst / sub, ignore_errors=True)
        for fname in ("monitor.json", "watch.json", "watch-outbox.json"):
            (inst / fname).unlink(missing_ok=True)
        (inst / "journey.jsonl").write_text("", encoding="utf-8")
        decl = sb.read(inst / "campaign.json")
        decl["id"] = name
        decl["target"] = {"root": f"target-{name}", "env_probe": []}
        sb.write(inst / "campaign.json", decl)
        return inst

    def test_watch_overview_multi_tick_bind_guard_and_handover_post_tool(self):
        sb = Watch(self)
        sb.bind()
        self.add_second(sb, "camp2")
        sb.ok("--instance", "camp2", "open")
        w2 = sleeper(self)
        sb.ok("--instance", "camp2", "watch", "bind", "--harness", "claude", "--session", "claude-2",
              "--pid", str(w2.pid))

        # watch bind refuses unverified overwrite and cross-campaign session reuse
        self.assertEqual(
            sb.no("--instance", "camp2", "watch", "bind", "--harness", "claude", "--session", "other")["refused"],
            "campaign-already-bound",
        )
        self.assertEqual(
            sb.no("--instance", "camp2", "watch", "bind", "--harness", "codex", "--session", SESSION)["refused"],
            "session-already-bound",
        )

        # Independent ticks per instance
        self.assertEqual(sb.ok("watch", "tick", "--instance", "camp")["ok"], True)
        self.assertEqual(sb.ok("watch", "tick", "--instance", "camp2")["ok"], True)

        # watch overview lists both active campaigns distinctly
        ov = sb.ok("watch", "overview")
        self.assertEqual(ov["active"], ["camp", "camp2"])
        self.assertEqual({c["instance"]: c["session_binding"]["harness"] for c in ov["campaigns"]},
                         {"camp": "codex", "camp2": "claude"})

        # Handover request delivers immediate stop-and-yield notice via post-tool-hook and listen
        sb.ok("session", "handover", "request", "--instance", "camp2",
              "--harness", "agy", "--session", "agy-new", "--ref", "handover-ref")
        code, pt = sb.pm("post-tool-hook", "--harness", "claude",
                         stdin=json.dumps({"session_id": "claude-2", "tool_name": "Read"}))
        self.assertEqual(code, 0)
        self.assertIn("session yield", pt["hookSpecificOutput"]["additionalContext"])
        heard = sb.ok("--instance", "camp2", "watch", "listen", "--timeout-s", "0")
        self.assertEqual(heard["kind"], "handover-request")
        self.assertIn("session yield", heard["message"])

    def test_r1_1_closed_meanwhile_allows_send_and_launch_with_multi_active(self):
        sb = Watch(self)
        sb.bind()
        self.add_second(sb, "camp2")
        sb.ok("--instance", "camp2", "open")
        self.assertEqual((sb.base / "ACTIVE").read_text(encoding="utf-8").splitlines(), ["camp", "camp2"])

        # Bound camp triggers send() (codex queue) while ACTIVE has 2 lines
        sb.ok("watch", "tick", "--instance", "camp")
        sb.at(25)
        out_send = sb.ok("watch", "tick", "--instance", "camp")
        self.assertEqual(out_send["state"], "resume-requested")
        self.assertEqual(len(sb.calls("codex")), 1)
        self.assertEqual(sb.watch()["message"]["status"], "queued")

        # Unbound camp2 triggers launch() (systemd-run) while ACTIVE has 2 lines
        sb.ok("watch", "tick", "--instance", "camp2")
        sb.at(50)
        out_launch = sb.ok("watch", "tick", "--instance", "camp2")
        self.assertEqual(out_launch["state"], "resume-requested")
        self.assertEqual(len(sb.workers()), 1)
        w2_state = sb.read(sb.base / "camp2" / "watch.json")
        self.assertIsNotNone(w2_state["worker"])
        self.assertFalse(w2_state["worker"]["intent"])

    def test_r1_2_start_worker_sets_pm_instance_for_pre_tool_hook(self):
        sb = Watch(self)
        self.add_second(sb, "camp2")
        sb.ok("--instance", "camp2", "open")
        (sb.tmp / "skill-activation.yaml").write_text(
            "schema_version: 1\n"
            "skills:\n"
            "  code-review: off\n"
            "  anti-code-slop: off\n",
            encoding="utf-8",
        )
        sb.write(sb.base / "camp2" / "activation.json", {
            "mode": "manifest", "state": "open", "requested": ["code-review"],
        })

        sb.ok("watch", "tick", "--instance", "camp2")
        sb.at(25)
        sb.ok("watch", "tick", "--instance", "camp2")
        self.assertEqual(len(sb.workers()), 1)
        worker_args = sb.workers()[0]
        self.assertIn("--setenv=PM_WORKER=1", worker_args)
        self.assertIn("--setenv=PM_INSTANCE=camp2", worker_args)
        self.assertIn(f"--setenv=PM_CAMPAIGNS_DIR={sb.base}", worker_args)

        # Worker env passed by systemd-run resolves camp2 in pre-tool-hook for headless worker
        setenv = dict(
            arg[len("--setenv="):].split("=", 1)
            for arg in worker_args
            if arg.startswith("--setenv=") and "=" in arg[len("--setenv="):]
        )
        with mock.patch.dict(os.environ, {"PM_WORKER": setenv["PM_WORKER"], "PM_INSTANCE": setenv["PM_INSTANCE"]}):
            code, ok_res = sb.pm("pre-tool-hook", "--harness", "codex", stdin=json.dumps({
                "session_id": "headless-worker-sess", "tool_name": "Read",
                "tool_input": {"file_path": "skills/code-review/SKILL.md"},
            }))
            self.assertEqual((code, ok_res), (0, None))
            code, deny_res = sb.pm("pre-tool-hook", "--harness", "codex", stdin=json.dumps({
                "session_id": "headless-worker-sess", "tool_name": "Read",
                "tool_input": {"file_path": "skills/anti-code-slop/SKILL.md"},
            }))
            self.assertEqual(code, 0)
            self.assertEqual(deny_res["hookSpecificOutput"]["permissionDecision"], "deny")


if __name__ == "__main__":
    unittest.main()
