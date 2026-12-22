#!/usr/bin/env python3
"""Regression tests for the watcher (scripts/pm_watch.py).

Run from the package (skill) folder:
    python3 -B -m unittest tests.test_watch -v

No test waits for real time: PM_NOW moves the clock. Every external program the
watcher calls is a fake on a temporary PATH, and every home folder is temporary.
"""
from __future__ import annotations

import fcntl
import json
import os
import subprocess
import sys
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
        for name in ("PM_WORKER", "CODEX_THREAD_ID", "PM_CAMPAIGNS_DIR"):
            os.environ.pop(name, None)
        root = mock.patch.object(pm, "REPO", self.tmp)
        root.start()
        case.addCleanup(root.stop)
        if worker:
            watch.setdefault("worker", {"harness": worker})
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
        self.window = subprocess.Popen(["sleep", "300"])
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
        sb.at(30)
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
        self.assertEqual([a["type"] for a in out["actions"]][:3], ["hitl", "notify", "start-worker"])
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
        sb.finish_worker(json.dumps({"type": "result", "is_error": True, "result": "401 unauthorized"}), code=1)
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
        other.tick(120)
        self.assertEqual(other.ledger()[-1]["gap_seconds"], 7200.0)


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
        self.assertEqual(sb.no("cell", "cancel", "a2", "--reason", "x", "--ref", "r")["refused"],
                         "cell-change-denied")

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


if __name__ == "__main__":
    unittest.main()
