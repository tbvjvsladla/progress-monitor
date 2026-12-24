#!/usr/bin/env python3
"""Regression tests for the progress-monitor executor.

Run from the package (skill) folder:
    python3 -B -m unittest discover -s tests -v

Each test builds a small Git target and a campaign instance in a temporary
directory. "Rule N" is the order in references/gate.md ("검사 하나를 돌리는 규칙").
"""
from __future__ import annotations

import contextlib
import io
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
from datetime import datetime, timedelta, timezone
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve()
SCRIPT = HERE.parents[1] / "scripts" / "pm.py"
sys.path.insert(0, str(SCRIPT.parent))
import pm  # noqa: E402

LINT = HERE.parents[1] / "scripts" / "check_campaign.py"
SECTIONS = ("목표", "확인된 사실", "적용한 변경", "검증", "막다른 길", "남은 계획")


class Sandbox:
    """A Git target with alpha/ and beta/, and an instance with groups g-a (a1, a2) and g-b (b1)."""

    def __init__(self, case: unittest.TestCase, budgets: dict | None = None, opened: bool = True,
                 open_args: tuple = ()):
        self.case = case
        patched = mock.patch.dict(os.environ)
        patched.start()
        case.addCleanup(patched.stop)
        for key in [k for k in os.environ if k.startswith("PM_") or k in ("CODEX_THREAD_ID", "CLAUDE_CODE_SESSION_ID")]:
            os.environ.pop(key, None)
        self.tmp = Path(tempfile.mkdtemp(prefix="pm-test-"))
        case.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.target = self.tmp / "target"
        self.base = self.tmp / "campaigns"
        self.inst = self.base / "camp"
        self.target.mkdir()
        self.git("init", "-q", ".")
        (self.target / ".gitignore").write_text("scratch/\n", encoding="utf-8")
        self.commit("alpha/state.txt", "alpha-ok\n", "init alpha")
        self.commit("beta/state.txt", "beta-ok\n", "init beta")
        self.flag("flag-ok")
        self.make_instance(budgets or {})
        if opened:
            self.ok("open", *open_args)

    # -- target
    def git(self, *args: str, cwd: Path | None = None) -> str:
        done = subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@example.invalid", *args],
                              cwd=cwd or self.target, check=True, capture_output=True, text=True)
        return done.stdout.strip()

    def commit(self, rel: str, text: str, message: str = "change", cwd: Path | None = None) -> None:
        path = (cwd or self.target) / rel
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text, encoding="utf-8")
        self.git("add", "-A", cwd=cwd)
        self.git("commit", "-q", "-m", message, cwd=cwd)

    def flag(self, text: str) -> None:
        """An ignored file read by the check `flaky`: it changes the result without changing the key."""
        path = self.target / "scratch" / "flag.txt"
        path.parent.mkdir(exist_ok=True)
        path.write_text(text + "\n", encoding="utf-8")

    # -- instance
    def make_instance(self, budgets: dict) -> None:
        def check(ident, cmd, expect, inputs, covers=()):
            return {"id": ident, "cmd": cmd, "cwd": ".", "expect": expect, "inputs": list(inputs), "env": [],
                    "covers": list(covers)}

        def cell(name, group):
            return {"cell": name, "goal": f"work on {name}", "group": group, "needs": [], "review": "none",
                    "origin": "plan", "parent": None, "state": "open"}

        decl = {
            "schema_version": 2, "id": "camp", "goal": "regression", "plan_ref": "plan.md",
            "checklist_ref": "plan.md", "declared": "2026-01-01T00:00:00+00:00",
            "target": {"root": "target", "env_probe": []}, "phases": ["prepare", "change"],
            "review": {"round_cap": 3}, "budgets": budgets, "briefing": {"on_phase": True, "every_hours": None},
            "checks": [
                check("alpha-suite", "cat alpha/state.txt", "alpha-ok", ["alpha"], ["alpha-unit"]),
                check("alpha-unit", "cat alpha/state.txt; echo unit", "alpha-ok", ["alpha"]),
                check("beta-unit", "cat beta/state.txt", "beta-ok", ["beta"]),
                check("flaky", "cat scratch/flag.txt", "flag-ok", ["beta"]),
                check("full", "cat alpha/state.txt beta/state.txt | tr -d '\\n'", "alpha-okbeta-ok", ["."]),
            ],
            "groups": [{"group": "g-a", "checks": ["alpha-suite", "alpha-unit"]},
                       {"group": "g-b", "checks": ["beta-unit"]}],
            "final": {"checks": ["full"]},
            "cells": [cell("a1", "g-a"), cell("a2", "g-a"), cell("b1", "g-b")],
        }
        self.inst.mkdir(parents=True)
        (self.base / "ACTIVE").write_text("camp\n", encoding="utf-8")
        self.write(self.inst / "campaign.json", decl)
        self.write(self.inst / "evidence_pointers.json", {"schema_version": 1, "pointers": []})
        (self.inst / "journey.jsonl").write_text("", encoding="utf-8")
        for entry in decl["cells"]:
            folder = self.inst / "cells" / entry["cell"] / "phases"
            folder.mkdir(parents=True)
            body = [f"# {entry['cell']}", ""]
            for section in SECTIONS:
                body += [f"## {section}", "", "없음", ""]
            (folder.parent / "cell.md").write_text("\n".join(body), encoding="utf-8")
            for phase in decl["phases"]:
                self.write(folder / f"{phase}.status.json", {
                    "schema_version": 2, "cell": entry["cell"], "phase": phase, "state": "pending", "attempt": 1,
                    "started": None, "ended": None,
                    "proof": {"check": "echo ready", "expect": "ready", "ok": False, "source": None}, "by": None})

    @staticmethod
    def write(path: Path, data: object) -> None:
        path.write_text(json.dumps(data, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")

    @staticmethod
    def read(path: Path) -> dict:
        return json.loads(path.read_text(encoding="utf-8"))

    def edit_decl(self, change) -> None:
        decl = self.read(self.inst / "campaign.json")
        change(decl)
        self.write(self.inst / "campaign.json", decl)

    def set_check(self, ident: str, **fields) -> None:
        self.edit_decl(lambda d: next(c for c in d["checks"] if c["id"] == ident).update(fields))

    def set_cell(self, name: str, **fields) -> None:
        self.edit_decl(lambda d: next(c for c in d["cells"] if c["cell"] == name).update(fields))

    def set_group(self, name: str, checks: list[str]) -> None:
        self.edit_decl(lambda d: next(g for g in d["groups"] if g["group"] == name).update(checks=checks))

    # -- executor
    def pm(self, *args: str, stdin: str = "") -> tuple[int, object]:
        out = io.StringIO()
        old = sys.stdin
        sys.stdin = io.StringIO(stdin)
        try:
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
                code = pm.main(["--campaigns", str(self.base), "--executor", "test", *args])
        finally:
            sys.stdin = old
        text = out.getvalue()
        return code, (json.loads(text) if text.strip() else None)

    def ok(self, *args: str) -> dict:
        code, data = self.pm(*args)
        self.case.assertEqual(code, 0, f"{args}: {data}")
        return data

    def no(self, *args: str, code: int = 1) -> dict:
        got, data = self.pm(*args)
        self.case.assertEqual(got, code, f"{args}: {data}")
        return data

    def hook(self, session: str = "s1", harness: str = "claude", **payload) -> dict | None:
        code, data = self.pm("stop-hook", "--harness", harness,
                             stdin=json.dumps({"session_id": session, "hook_event_name": "Stop", **payload}))
        self.case.assertEqual(code, 0)
        return data

    def finish(self, *cells: str) -> None:
        for name in cells:
            for phase in ("prepare", "change"):
                self.ok("phase", "start", name, phase)
                self.ok("phase", "close", name, phase)

    def refix(self, name: str, gate: str | None = None) -> None:
        """Reopen a cell for a fix, finish the change again and, if given, pass its gate again."""
        self.ok("cell", "reopen", name, "--reason", "fix the blocking findings")
        self.ok("phase", "start", name, "change")
        self.ok("phase", "close", name, "change")
        if gate:
            self.ok("gate", "run", gate)

    # -- reading state
    def cell(self, name: str) -> dict:
        return next(c for c in self.read(self.inst / "campaign.json")["cells"] if c["cell"] == name)

    def phase(self, name: str, phase: str) -> dict:
        return self.read(self.inst / "cells" / name / "phases" / f"{phase}.status.json")

    def gate(self, group: str) -> dict:
        return self.read(self.inst / "gates" / f"{group}.status.json")

    def receipts(self, check: str | None = None) -> list[dict]:
        pattern = f"receipts/{check or '*'}/*.json"
        return sorted((self.read(p) for p in self.inst.glob(pattern) if p.stem.isdigit()),
                      key=lambda r: (r["check"], r["n"]))

    def events(self, name: str | None = None) -> list[dict]:
        lines = (self.inst / "journey.jsonl").read_text(encoding="utf-8").splitlines()
        return [e for e in map(json.loads, lines) if name is None or e["event"] == name]

    def monitor(self) -> dict:
        return self.read(self.inst / "monitor.json")

    def outcome(self, data: dict, check: str) -> dict:
        return next(item for item in data["checks"] if item["check"] == check)

    def group_state(self, group: str) -> str:
        return next(g for g in self.ok("status")["groups"] if g["group"] == group)["state"]

    def kinds(self, cell: str | None = None) -> list[str]:
        return [item["kind"] for item in self.ok("status")["actionable"] if cell is None or item.get("cell") == cell]

    def assert_lint(self, code: int = 0) -> dict:
        self.case.assertTrue(LINT.is_file(), f"lint script is missing: {LINT}")
        done = subprocess.run([sys.executable, "-B", str(LINT), str(self.inst), "--root", str(self.tmp)],
                              capture_output=True, text=True)
        self.case.assertEqual(done.returncode, code, done.stdout)
        return json.loads(done.stdout)

    def spec(self, name: str, group: str, **extra) -> str:
        path = self.tmp / f"spec-{name}.json"
        self.write(path, {"cell": name, "goal": f"work on {name}", "group": group, "parent": None, "needs": [],
                          "reason": "found on the way", "prepare": {"check": "echo ready", "expect": "ready"},
                          "change": {"check": "echo ready", "expect": "ready"}, **extra})
        return str(path)

    def review(self, round_number: int, clean: bool) -> str:
        path = self.tmp / f"review-{round_number}.json"
        blocking = [] if clean else [{"id": f"r{round_number}-1", "where": "alpha/state.txt:1", "settled": False}]
        self.write(path, {"round": round_number, "ran": True, "blocking": blocking, "non_blocking": [],
                          "clean": clean})
        return str(path)


class RuleTests(unittest.TestCase):
    """One check: when it runs, when it is reused, covered or refused."""

    def test_uncommitted_input_always_runs(self):
        sb = Sandbox(self)
        sb.finish("b1")
        (sb.target / "beta" / "state.txt").write_text("beta-ok\nedited, not committed\n", encoding="utf-8")
        self.assertEqual(sb.outcome(sb.ok("gate", "run", "g-b"), "beta-unit")["outcome"], "ran")
        sb.ok("gate", "reopen", "g-b", "--reason", "again")
        self.assertEqual(sb.outcome(sb.ok("gate", "run", "g-b"), "beta-unit")["outcome"], "ran")
        self.assertEqual([r["reusable"] for r in sb.receipts("beta-unit")], [False, False])

    def test_empty_inputs_always_runs(self):
        sb = Sandbox(self)
        sb.set_check("beta-unit", inputs=[])
        sb.finish("b1")
        sb.ok("gate", "run", "g-b")
        sb.ok("gate", "reopen", "g-b", "--reason", "again")
        self.assertEqual(sb.outcome(sb.ok("gate", "run", "g-b"), "beta-unit")["outcome"], "ran")
        self.assertEqual([r["reusable"] for r in sb.receipts("beta-unit")], [False, False])

    def test_ignored_files_do_not_dirty(self):
        sb = Sandbox(self)
        sb.finish("b1")
        (sb.target / "beta" / "scratch").mkdir()
        (sb.target / "beta" / "scratch" / "cache.bin").write_text("ignored\n", encoding="utf-8")
        sb.ok("gate", "run", "g-b")
        self.assertTrue(sb.receipts("beta-unit")[0]["reusable"])
        (sb.target / "beta" / "new.txt").write_text("untracked, not ignored\n", encoding="utf-8")
        sb.ok("gate", "reopen", "g-b", "--reason", "again")
        sb.ok("gate", "run", "g-b")
        self.assertFalse(sb.receipts("beta-unit")[1]["reusable"])

    def test_unresolved_input_always_runs(self):
        for inputs in (["beta/*.txt"], ["beta/typo.txt"], ["scratch"]):   # a glob, a missing path, an ignored path
            sb = Sandbox(self)
            sb.set_check("beta-unit", inputs=inputs)
            sb.finish("b1")
            sb.ok("gate", "run", "g-b")
            sb.commit("beta/state.txt", "broken\n")
            sb.ok("gate", "reopen", "g-b", "--reason", "again")
            data = sb.no("gate", "run", "g-b")                          # must run and fail, not be reused
            self.assertEqual((sb.outcome(data, "beta-unit")["outcome"], sb.outcome(data, "beta-unit")["result"]),
                             ("ran", "FAIL"), inputs)
            self.assertEqual([r["reusable"] for r in sb.receipts("beta-unit")], [False, False], inputs)
        nested = Sandbox(self)                                          # a plain folder inside another repository
        inner = nested.target / "scratch" / "inner"
        (inner / "beta").mkdir(parents=True)
        (inner / "beta" / "state.txt").write_text("beta-ok\n", encoding="utf-8")
        nested.edit_decl(lambda d: d["target"].update(root="target/scratch/inner"))
        nested.finish("b1")
        nested.ok("gate", "run", "g-b")
        (inner / "beta" / "state.txt").write_text("broken\n", encoding="utf-8")
        nested.ok("gate", "reopen", "g-b", "--reason", "again")
        self.assertEqual(nested.outcome(nested.no("gate", "run", "g-b"), "beta-unit")["result"], "FAIL")

    def test_input_changed_during_run_is_not_reusable(self):
        sb = Sandbox(self)
        sb.set_check("beta-unit", cmd="echo more >> beta/state.txt; git add -A; "
                                      "git -c user.name=t -c user.email=t@example.invalid commit -q -m during; "
                                      "cat beta/state.txt")
        sb.finish("b1")
        sb.ok("gate", "run", "g-b")                                     # the check's own input moved while it ran
        receipt = sb.receipts("beta-unit")[0]
        self.assertEqual((receipt["reusable"], receipt["reason"]), (False, "input-changed-during-run"))
        covering = Sandbox(self)                                        # a narrow check with uncommitted input
        covering.set_check("alpha-unit", inputs=["beta"])
        covering.finish("a1", "a2")
        (covering.target / "beta" / "state.txt").write_text("not committed\n", encoding="utf-8")
        data = covering.ok("gate", "run", "g-a")
        self.assertEqual(covering.outcome(data, "alpha-unit")["outcome"], "ran")
        self.assertEqual(covering.receipts("alpha-suite")[0]["covers"], {})

    def test_same_key_pass_is_reused(self):
        sb = Sandbox(self)
        sb.finish("b1")
        sb.ok("gate", "run", "g-b")
        sb.ok("gate", "reopen", "g-b", "--reason", "again")
        entry = sb.outcome(sb.ok("gate", "run", "g-b"), "beta-unit")
        self.assertEqual((entry["outcome"], entry["receipt"]), ("reused", "receipts/beta-unit/1.json"))
        self.assertEqual(len(sb.receipts("beta-unit")), 1)
        self.assertEqual(sb.gate("g-b")["state"], "passed")

    def test_same_key_fail_is_refused(self):
        sb = Sandbox(self)
        sb.commit("beta/state.txt", "broken\n")
        sb.finish("b1")
        first = sb.no("gate", "run", "g-b")
        self.assertEqual((sb.outcome(first, "beta-unit")["outcome"], sb.outcome(first, "beta-unit")["result"]),
                         ("ran", "FAIL"))
        self.assertEqual(sb.gate("g-b")["state"], "failed")
        second = sb.no("gate", "run", "g-b")
        self.assertEqual(sb.outcome(second, "beta-unit")["outcome"], "refused")
        self.assertEqual(len(sb.receipts()), 1)

    def test_latest_verdict_wins(self):
        sb = Sandbox(self, budgets={"forced_reruns_per_check": 5, "forced_reruns_total": 5})
        sb.set_group("g-b", ["flaky"])
        sb.finish("b1")
        sb.ok("gate", "run", "g-b")                                     # PASS
        sb.ok("gate", "reopen", "g-b", "--reason", "doubt")
        sb.flag("bad")
        forced = sb.no("gate", "run", "g-b", "--force", "flaky", "--reason", "doubt")
        self.assertEqual((sb.outcome(forced, "flaky")["outcome"], sb.outcome(forced, "flaky")["result"]),
                         ("forced", "FAIL"))
        again = sb.no("gate", "run", "g-b")                             # the old PASS must not be reused
        self.assertEqual(sb.outcome(again, "flaky")["outcome"], "refused")
        sb.flag("flag-ok")
        fixed = sb.ok("gate", "run", "g-b", "--force", "flaky", "--reason", "environment fixed")
        self.assertEqual(sb.outcome(fixed, "flaky")["result"], "PASS")
        sb.ok("gate", "reopen", "g-b", "--reason", "again")
        self.assertEqual(sb.outcome(sb.ok("gate", "run", "g-b"), "flaky")["outcome"], "reused")
        self.assertEqual(len(sb.receipts("flaky")), 3)

    def test_own_fail_beats_cover(self):
        sb = Sandbox(self)
        sb.set_check("alpha-unit", cmd="cat scratch/flag.txt")
        sb.set_check("alpha-unit", expect="flag-ok")
        sb.set_group("g-a", ["alpha-unit"])
        sb.flag("bad")
        sb.finish("a1", "a2")
        sb.no("gate", "run", "g-a")                                     # alpha-unit fails on its own key
        sb.set_group("g-a", ["alpha-suite", "alpha-unit"])
        data = sb.no("gate", "run", "g-a")
        self.assertEqual((sb.outcome(data, "alpha-suite")["outcome"], sb.outcome(data, "alpha-suite")["result"]),
                         ("ran", "PASS"))
        self.assertEqual(sb.outcome(data, "alpha-unit")["outcome"], "refused")
        self.assertEqual(sb.gate("g-a")["state"], "failed")

    def test_cover_requires_same_inputs(self):
        sb = Sandbox(self)
        sb.set_check("alpha-unit", inputs=["alpha", "beta"])
        sb.finish("a1", "a2")
        first = sb.ok("gate", "run", "g-a")
        self.assertEqual(sb.outcome(first, "alpha-unit")["outcome"], "covered")
        self.assertEqual(sb.outcome(first, "alpha-unit")["via"], "receipts/alpha-suite/1.json")
        sb.commit("beta/state.txt", "beta-ok\nmore\n")
        sb.ok("gate", "reopen", "g-a", "--reason", "input changed")
        second = sb.ok("gate", "run", "g-a")
        self.assertEqual(sb.outcome(second, "alpha-suite")["outcome"], "reused")
        self.assertEqual(sb.outcome(second, "alpha-unit")["outcome"], "ran")

    def test_cover_ignores_command_difference(self):
        sb = Sandbox(self)
        sb.finish("a1", "a2")
        sb.ok("gate", "run", "g-a")
        sb.ok("gate", "reopen", "g-a", "--reason", "again")
        sb.set_check("alpha-unit", cmd="cat alpha/state.txt; echo another build")
        data = sb.ok("gate", "run", "g-a")
        self.assertEqual(sb.outcome(data, "alpha-unit")["outcome"], "covered")
        self.assertEqual(len(sb.receipts("alpha-unit")), 0)

    def test_error_is_not_fail(self):
        sb = Sandbox(self)
        sb.set_check("beta-unit", cmd="sleep 5", timeout_s=1)
        sb.finish("b1")
        data = sb.no("gate", "run", "g-b")
        self.assertEqual(sb.outcome(data, "beta-unit")["outcome"], "error")
        sb.set_check("beta-unit", cmd="exit 127")
        sb.no("gate", "run", "g-b")
        sb.set_check("beta-unit", cmd="python3 -c 'import os, signal; os.kill(os.getpid(), signal.SIGKILL)'")
        sb.no("gate", "run", "g-b")
        got = [(r["result"], r["error"]) for r in sb.receipts("beta-unit")]
        self.assertEqual(got, [("ERROR", "timeout"), ("ERROR", "not-found"), ("ERROR", "signal")])
        self.assertEqual(sb.gate("g-b")["state"], "pending")

    def test_expect_marker_required(self):
        sb = Sandbox(self)
        sb.set_check("beta-unit", cmd="echo hello")
        sb.finish("b1")
        data = sb.no("gate", "run", "g-b")
        self.assertEqual(sb.outcome(data, "beta-unit")["result"], "FAIL")
        self.assertEqual(sb.receipts("beta-unit")[0]["exit_code"], 0)

    def test_exec_retry_cap(self):
        sb = Sandbox(self)
        sb.set_check("beta-unit", cmd="exit 127")
        sb.finish("b1")
        for _ in range(3):
            data = sb.no("gate", "run", "g-b")
            self.assertEqual(sb.outcome(data, "beta-unit")["outcome"], "error")
            self.assertEqual(sb.gate("g-b")["state"], "pending")
        data = sb.no("gate", "run", "g-b")
        self.assertEqual(sb.outcome(data, "beta-unit")["outcome"], "refused")
        self.assertEqual(len(sb.receipts("beta-unit")), 3)
        self.assertEqual([e["kind"] for e in sb.events("hitl")], ["exec-retry-cap"])
        self.assertEqual(sb.gate("g-b")["state"], "waiting")
        self.assertEqual([r for r in sb.receipts() if r["result"] == "FAIL"], [])

    def test_forced_rerun_caps(self):
        sb = Sandbox(self)                                              # per check 1, total 3
        sb.set_group("g-b", ["flaky"])
        sb.flag("bad")
        sb.finish("b1")
        sb.no("gate", "run", "g-b")
        self.assertEqual(sb.outcome(sb.no("gate", "run", "g-b", "--force", "flaky", "--reason", "r1"),
                                    "flaky")["outcome"], "forced")
        refused = sb.no("gate", "run", "g-b", "--force", "flaky", "--reason", "r2")
        self.assertEqual((refused["refused"], refused["cap"]), ("forced-rerun-cap", "per-check"))
        self.assertEqual(sb.gate("g-b")["state"], "failed")             # a refused run leaves the gate alone
        self.assertEqual(len(sb.receipts("flaky")), 2)
        self.assertEqual([e["kind"] for e in sb.events("hitl")], ["forced-rerun-cap"])
        sb.no("gate", "run", "g-b", "--force", "flaky", "--reason", "r2")
        self.assertEqual(len(sb.events("hitl")), 1)                     # the open question is not repeated
        sb.ok("hitl", "answer", refused["hitl"], "--ref", "docs/answer.md", "--allow")
        sb.no("gate", "run", "g-b", "--force", "flaky", "--reason", "r3")
        self.assertEqual(len(sb.receipts("flaky")), 3)
        self.assertEqual(sb.no("gate", "run", "g-b", "--force", "flaky", "--reason", "r4")["cap"], "per-check")

        total = Sandbox(self, budgets={"forced_reruns_per_check": 9, "forced_reruns_total": 2})
        total.set_group("g-b", ["flaky"])
        total.flag("bad")
        total.finish("b1")
        total.no("gate", "run", "g-b")
        for _ in range(2):
            total.no("gate", "run", "g-b", "--force", "flaky", "--reason", "r")
        refused = total.no("gate", "run", "g-b", "--force", "flaky", "--reason", "r")
        self.assertEqual(refused["cap"], "total")
        total.ok("hitl", "answer", refused["hitl"], "--ref", "docs/answer.md", "--allow")
        total.no("gate", "run", "g-b", "--force", "flaky", "--reason", "r")
        self.assertEqual(len(total.receipts("flaky")), 4)
        self.assertEqual(total.no("gate", "run", "g-b", "--force", "flaky", "--reason", "r")["cap"], "total")

    def test_invalidate_blocks_reuse_and_cover(self):
        sb = Sandbox(self)
        sb.finish("a1", "a2")
        sb.ok("gate", "run", "g-a")
        sb.ok("check", "invalidate", "alpha-unit", "--reason", "an input was missing")
        sb.ok("gate", "reopen", "g-a", "--reason", "invalidated")
        data = sb.ok("gate", "run", "g-a")
        self.assertEqual(sb.outcome(data, "alpha-suite")["outcome"], "reused")
        self.assertEqual(sb.outcome(data, "alpha-unit")["outcome"], "ran")   # the earlier cover is not used
        sb.ok("check", "invalidate", "alpha-suite", "--reason", "an input was missing")
        sb.ok("gate", "reopen", "g-a", "--reason", "invalidated")
        data = sb.ok("gate", "run", "g-a")
        self.assertEqual(sb.outcome(data, "alpha-suite")["outcome"], "ran")  # the earlier PASS is not reused
        self.assertEqual(sb.outcome(data, "alpha-unit")["outcome"], "reused")

    def test_env_value_changes_key(self):
        sb = Sandbox(self)
        sb.set_check("beta-unit", env=["PM_TEST_FLAVOR"])
        self.addCleanup(os.environ.pop, "PM_TEST_FLAVOR", None)
        os.environ["PM_TEST_FLAVOR"] = "one"
        sb.finish("b1")
        sb.ok("gate", "run", "g-b")
        sb.ok("gate", "reopen", "g-b", "--reason", "again")
        self.assertEqual(sb.outcome(sb.ok("gate", "run", "g-b"), "beta-unit")["outcome"], "reused")
        os.environ["PM_TEST_FLAVOR"] = "two"
        sb.ok("gate", "reopen", "g-b", "--reason", "again")
        self.assertEqual(sb.outcome(sb.ok("gate", "run", "g-b"), "beta-unit")["outcome"], "ran")
        self.assertEqual([r["key"]["env"]["PM_TEST_FLAVOR"] for r in sb.receipts("beta-unit")], ["one", "two"])

    def test_expect_changes_key(self):
        sb = Sandbox(self)
        sb.finish("b1")
        sb.ok("gate", "run", "g-b")
        sb.ok("gate", "reopen", "g-b", "--reason", "criterion changed")
        sb.set_check("beta-unit", expect="beta")
        self.assertEqual(sb.outcome(sb.ok("gate", "run", "g-b"), "beta-unit")["outcome"], "ran")
        self.assertEqual(len({r["key_sha256"] for r in sb.receipts("beta-unit")}), 2)

    def test_stale_display(self):
        sb = Sandbox(self)
        sb.finish("b1")
        sb.ok("gate", "run", "g-b")
        group = next(g for g in sb.ok("status")["groups"] if g["group"] == "g-b")
        self.assertIsNone(group["stale"])
        sb.commit("beta/state.txt", "beta-ok\nchanged elsewhere\n")
        group = next(g for g in sb.ok("status")["groups"] if g["group"] == "g-b")
        self.assertEqual((group["stale"], group["gate"], group["stale_checks"]), ("STALE", "passed", ["beta-unit"]))
        self.assertEqual(sb.gate("g-b")["state"], "passed")


class FinalTests(unittest.TestCase):
    def settle(self, sb: Sandbox) -> None:
        sb.ok("cell", "cancel", "a1", "--reason", "out of scope")
        sb.ok("cell", "cancel", "a2", "--reason", "out of scope")

    def test_final_ignores_gate_receipts(self):
        sb = Sandbox(self)
        self.settle(sb)
        sb.edit_decl(lambda d: d["final"].update(checks=["beta-unit"]))
        sb.finish("b1")
        sb.ok("gate", "run", "g-b")
        data = sb.ok("final", "run")
        self.assertEqual(sb.outcome(data, "beta-unit")["outcome"], "ran")       # the gate PASS is not reused
        self.assertEqual([r["scope"] for r in sb.receipts("beta-unit")], ["gate", "final"])

        other = Sandbox(self)
        self.settle(other)
        other.set_group("g-b", ["flaky"])
        other.edit_decl(lambda d: d["final"].update(checks=["flaky"]))
        other.flag("bad")
        other.finish("b1")
        other.no("gate", "run", "g-b")                                          # FAIL in the gate
        other.ok("cell", "stop", "b1", "--reason", "handed over")
        other.flag("flag-ok")
        data = other.ok("final", "run")                                         # not refused by the gate FAIL
        self.assertEqual((other.outcome(data, "flaky")["outcome"], other.outcome(data, "flaky")["result"]),
                         ("ran", "PASS"))

    def test_final_already_passed(self):
        sb = Sandbox(self)
        self.settle(sb)
        sb.finish("b1")
        sb.ok("gate", "run", "g-b")
        first = sb.ok("final", "run")
        self.assertEqual(sb.outcome(first, "full")["outcome"], "ran")
        second = sb.ok("final", "run")
        self.assertEqual(second["note"], "already-passed")
        self.assertEqual(len(sb.receipts("full")), 1)
        sb.commit("beta/state.txt", "beta-ok\nlater change\n")
        third = sb.ok("final", "run")
        self.assertEqual(sb.outcome(third, "full")["outcome"], "ran")
        self.assertEqual(len(sb.receipts("full")), 2)

    def test_final_requires_groups_settled(self):
        sb = Sandbox(self)
        self.assertEqual(sb.no("final", "run")["refused"], "groups-not-settled")   # groups in progress
        self.settle(sb)
        sb.set_group("g-b", ["flaky"])
        sb.flag("bad")
        sb.finish("b1")
        sb.no("gate", "run", "g-b")
        self.assertEqual(sb.group_state("g-b"), "실패")
        self.assertEqual(sb.no("final", "run")["refused"], "groups-not-settled")
        sb.ok("cell", "stop", "b1", "--reason", "handed over")
        self.assertEqual((sb.group_state("g-a"), sb.group_state("g-b")), ("취소", "멈춤"))
        self.assertEqual(sb.ok("final", "run")["state"], "passed")

    def test_final_reset_on_gate_reopen(self):
        sb = Sandbox(self)
        self.settle(sb)
        sb.finish("b1")
        sb.ok("gate", "run", "g-b")
        sb.ok("final", "run")
        self.assertEqual(sb.gate("_final")["state"], "passed")
        sb.ok("gate", "reopen", "g-b", "--reason", "look again")
        self.assertEqual(sb.gate("_final")["state"], "pending")
        sb.ok("gate", "run", "g-b")
        self.assertIn("final", sb.kinds())
        asked = sb.ok("hitl", "open", "--final", "--kind", "criteria", "--question", "is this enough?")
        self.assertEqual(sb.gate("_final")["state"], "waiting")
        self.assertNotIn("final", sb.kinds())
        sb.ok("hitl", "answer", asked["id"], "--ref", "docs/answer.md")
        sb.ok("final", "run")
        sb.commit("beta/state.txt", "beta-ok\nlater change\n")           # passed, but the input moved on
        self.assertIn("final", sb.kinds())
        sb.ok("hitl", "open", "--final", "--kind", "hang", "--question", "?")   # the bypass the hook asks for
        self.assertEqual(sb.gate("_final")["state"], "waiting")


class TransitionTests(unittest.TestCase):
    """Cell, gate and group states."""

    def test_needs_cross_group_requires_gate(self):
        sb = Sandbox(self)
        sb.set_cell("a2", needs=["a1"])
        sb.set_cell("b1", needs=["a1"])
        for name in ("a2", "b1"):
            sb.ok("phase", "start", name, "prepare")
            sb.ok("phase", "close", name, "prepare")
        self.assertEqual(sb.no("phase", "start", "a2", "change")["refused"], "conditions-unmet")
        sb.finish("a1")
        sb.ok("phase", "start", "a2", "change")                         # same group: a1's change is done
        sb.ok("phase", "close", "a2", "change")
        self.assertEqual(sb.no("phase", "start", "b1", "change")["refused"], "conditions-unmet")
        sb.ok("gate", "run", "g-a")
        sb.ok("phase", "start", "b1", "change")                         # other group: its gate has passed

    def test_gate_requires_members_done(self):
        sb = Sandbox(self)
        sb.finish("a1")
        self.assertEqual(sb.no("gate", "run", "g-a")["refused"], "members-not-done")
        self.assertEqual(sb.receipts(), [])
        self.assertEqual(sb.ok("status")["groups"][0]["gate"], "pending")

    def test_running_change_waits_for_a_newly_declared_dependency(self):
        sb = Sandbox(self)
        sb.ok("phase", "start", "a2", "prepare")
        sb.ok("phase", "close", "a2", "prepare")
        sb.ok("phase", "start", "a2", "change")
        sb.set_cell("a2", needs=["a1"])

        status = sb.ok("status")
        a2 = next(cell for cell in status["cells"] if cell["cell"] == "a2")
        self.assertEqual(a2["phases"]["change"]["blocked_by"], ["needs a1: its change is not done"])
        self.assertFalse(any(item.get("cell") == "a2" for item in status["actionable"]))
        self.assertEqual(sb.no("phase", "close", "a2", "change")["refused"], "conditions-unmet")
        phase = sb.phase("a2", "change")                                # refused before the proof ran
        self.assertEqual((phase["state"], phase["attempt"], phase["proof"]["source"]), ("running", 1, None))
        self.assertEqual(sorted((sb.inst / "logs").glob("a2-change-*")), [])
        self.assertEqual(sb.no("phase", "retry", "a2", "change")["refused"], "conditions-unmet")

        sb.finish("a1")
        sb.ok("phase", "close", "a2", "change")
        self.assertEqual(sb.phase("a2", "change")["attempt"], 1)

    def test_needs_left_null_or_naming_the_cell_itself(self):
        sb = Sandbox(self)
        sb.edit_decl(lambda d: next(g for g in d["groups"] if g["group"] == "g-b").update(provides=["multi"]))
        sb.set_cell("a1", needs=None, requires=["multi"])               # a hand-edited declaration
        sb.ok("cell", "move", "a1", "g-b", "--reason", "multi exists only from g-b")
        sb.ok("phase", "start", "a1", "prepare")
        sb.ok("phase", "close", "a1", "prepare")
        sb.ok("phase", "start", "a1", "change")
        a1 = next(cell for cell in sb.ok("status")["cells"] if cell["cell"] == "a1")
        self.assertNotIn("blocked_by", a1["phases"]["change"])
        sb.ok("phase", "close", "a1", "change")

        sb.ok("phase", "start", "a2", "prepare")
        sb.ok("phase", "close", "a2", "prepare")
        sb.ok("phase", "start", "a2", "change")
        sb.set_cell("a2", needs=["a2"])                                 # its own prepare stays done
        a2 = next(cell for cell in sb.ok("status")["cells"] if cell["cell"] == "a2")
        self.assertEqual(a2["phases"]["change"]["blocked_by"], ["needs a2: its change is not done"])
        self.assertEqual(sb.no("phase", "close", "a2", "change")["problems"], ["needs a2: its change is not done"])

    def test_gate_pass_closes_unmarked_only(self):
        sb = Sandbox(self)
        sb.set_cell("a2", review="judgment")
        sb.finish("a1", "a2")
        sb.ok("gate", "run", "g-a")
        self.assertEqual((sb.cell("a1")["state"], sb.cell("a2")["state"]), ("closed", "open"))
        self.assertEqual(sb.gate("g-a")["members"], ["a1", "a2"])

    def test_gate_reopen_keeps_invariant(self):
        sb = Sandbox(self)
        sb.finish("a1", "a2")
        sb.ok("gate", "run", "g-a")
        sb.assert_lint()
        sb.ok("gate", "reopen", "g-a", "--reason", "another group touched alpha")
        self.assertEqual((sb.cell("a1")["state"], sb.cell("a2")["state"], sb.gate("g-a")["state"]),
                         ("open", "open", "pending"))
        sb.assert_lint()
        sb.ok("gate", "run", "g-a")
        self.assertEqual((sb.cell("a1")["state"], sb.cell("a2")["state"]), ("closed", "closed"))
        sb.assert_lint()

    def test_cell_reopen_after_gate_fail(self):
        sb = Sandbox(self)
        sb.commit("alpha/state.txt", "broken\n")
        sb.finish("a1", "a2")
        sb.no("gate", "run", "g-a")
        self.assertEqual(sb.gate("g-a")["state"], "failed")
        sb.ok("cell", "reopen", "a1", "--reason", "a1 broke alpha")
        change = sb.phase("a1", "change")
        self.assertEqual((change["state"], change["attempt"], change["by"]), ("pending", 2, None))
        self.assertEqual(sb.gate("g-a")["state"], "pending")
        sb.assert_lint()

    def test_member_added_to_passed_group_reopens(self):
        sb = Sandbox(self)
        sb.finish("a1", "a2")
        sb.ok("gate", "run", "g-a")
        self.assertEqual(sb.no("cell", "move", "a1", "g-b", "--reason", "x")["refused"], "cell-not-open")
        sb.ok("cell", "add", sb.spec("a3", "g-a"))
        self.assertEqual((sb.gate("g-a")["state"], sb.cell("a1")["state"]), ("pending", "open"))
        sb.finish("a3")
        sb.ok("gate", "run", "g-a")
        self.assertEqual(sb.cell("a3")["state"], "closed")
        sb.ok("cell", "move", "b1", "g-a", "--reason", "it changes alpha too")
        self.assertEqual((sb.gate("g-a")["state"], sb.cell("a1")["state"], sb.cell("b1")["group"]),
                         ("pending", "open", "g-a"))
        sb.assert_lint()

    def test_clean_review_before_the_gate_closes_with_the_gate(self):
        sb = Sandbox(self)
        sb.set_cell("a1", review="judgment")
        sb.finish("a1", "a2")
        sb.ok("review", "record", "a1", sb.review(1, clean=True))       # before the gate passes
        self.assertEqual(sb.no("cell", "close", "a1")["refused"], "conditions-unmet")
        self.assertEqual(sb.ok("gate", "run", "g-a")["closed"], ["a1", "a2"])
        self.assertEqual(len(sb.events("review")), 1)
        sb.assert_lint()

    def test_next_round_only_after_a_fixed_blocking_finding(self):
        sb = Sandbox(self)
        sb.set_cell("a1", review="judgment")
        self.assertEqual(sb.no("review", "record", "a1", sb.review(1, clean=True))["refused"], "cell-not-settled")
        sb.finish("a1", "a2")
        sb.ok("gate", "run", "g-a")
        self.assertEqual(sb.kinds("a1"), ["review"])
        sb.ok("review", "record", "a1", sb.review(1, clean=False))
        self.assertEqual(sb.kinds("a1"), ["fix"])
        refused = sb.no("cell", "close", "a1")
        self.assertEqual((refused["refused"], refused["standing"]), ("no-standing-clean-review", "blocking"))
        self.assertEqual(sb.no("review", "record", "a1", sb.review(2, clean=True))["refused"], "fix-first")
        sb.ok("cell", "reopen", "a1", "--reason", "fix r1-1")
        sb.ok("phase", "start", "a1", "change")
        sb.ok("phase", "close", "a1", "change")
        self.assertEqual(sb.ok("gate", "run", "g-a")["closed"], ["a2"])   # a1 has no review of the fix yet
        sb.ok("review", "record", "a1", sb.review(2, clean=True))
        self.assertEqual(sb.kinds("a1"), ["close"])
        self.assertEqual(sb.no("review", "record", "a1", sb.review(3, clean=True))["refused"], "review-not-needed")
        sb.ok("cell", "close", "a1")
        self.assertEqual(sb.cell("a1")["state"], "closed")
        sb.assert_lint()

    def test_gate_rerun_by_another_cell_keeps_a_standing_review(self):
        sb = Sandbox(self)
        sb.set_cell("a1", review="judgment")
        sb.finish("a1", "a2")
        sb.ok("gate", "run", "g-a")
        sb.ok("review", "record", "a1", sb.review(1, clean=True))
        sb.ok("cell", "close", "a1")
        sb.ok("cell", "reopen", "a2", "--reason", "a2 changes again")
        self.assertEqual(sb.cell("a1")["state"], "open")
        sb.ok("phase", "start", "a2", "change")
        sb.ok("phase", "close", "a2", "change")
        self.assertEqual(sb.ok("gate", "run", "g-a")["closed"], ["a1", "a2"])
        self.assertEqual(len(sb.events("review")), 1)                   # no second review of the unchanged a1
        sb.assert_lint()

    def test_person_accepts_blocking_findings(self):
        sb = Sandbox(self)
        sb.set_cell("a1", review="judgment")
        sb.finish("a1", "a2")
        sb.ok("gate", "run", "g-a")
        self.assertEqual(sb.no("cell", "close", "a1", "--accept-ref", "docs/x.md")["refused"], "nothing-to-accept")
        sb.ok("review", "record", "a1", sb.review(1, clean=False))
        sb.no("cell", "close", "a1", "--accept-ref", " ", code=2)
        closed = sb.ok("cell", "close", "a1", "--accept-ref", "docs/decision.md")
        self.assertEqual((closed["state"], closed["round"]), ("closed", 1))
        event = sb.events("cell-close")[-1]
        self.assertEqual((event["accepted_ref"], [f["id"] for f in event["residual"]]), ("docs/decision.md", ["r1-1"]))
        self.assertEqual(len(sb.events("review-accept")), 1)
        sb.refix("a2")                                                  # another cell re-runs the gate
        self.assertEqual(sb.no("review", "record", "a1", sb.review(2, clean=True))["refused"], "review-not-needed")
        self.assertEqual(sb.ok("gate", "run", "g-a")["closed"], ["a1", "a2"])
        sb.assert_lint()

    def test_accept_a_cell_stopped_while_its_gate_is_pending(self):
        sb = Sandbox(self)
        sb.set_cell("a1", review="judgment")
        sb.finish("a1", "a2")
        for number in (1, 2):
            sb.ok("review", "record", "a1", sb.review(number, clean=False))
            sb.refix("a1")                                              # no gate run in between
        self.assertTrue(sb.ok("review", "record", "a1", sb.review(3, clean=False))["stopped"])
        self.assertEqual(next(g for g in sb.ok("status")["groups"] if g["group"] == "g-a")["gate"], "pending")
        accepted = sb.ok("cell", "close", "a1", "--accept-ref", "docs/accept.md")
        self.assertEqual((accepted["state"], accepted["round"]), ("open", 3))
        self.assertEqual(sb.ok("gate", "run", "g-a")["closed"], ["a1", "a2"])
        sb.assert_lint()

    def test_review_cap_stops_only_if_blocking(self):
        sb = Sandbox(self)
        sb.set_cell("a1", review="judgment")
        sb.finish("a1", "a2")
        sb.ok("gate", "run", "g-a")
        for number in (1, 2):
            self.assertFalse(sb.ok("review", "record", "a1", sb.review(number, clean=False))["stopped"])
            sb.refix("a1", "g-a")
        self.assertTrue(sb.ok("review", "record", "a1", sb.review(3, clean=False))["stopped"])
        self.assertEqual(sb.cell("a1")["state"], "stopped")
        sb.ok("cell", "resume", "a1", "--ref", "docs/approval.md")
        sb.refix("a1", "g-a")
        self.assertTrue(sb.ok("review", "record", "a1", sb.review(4, clean=False))["stopped"])
        sb.ok("cell", "close", "a1", "--accept-ref", "docs/accept.md")  # a stopped cell a person accepts
        self.assertEqual(sb.cell("a1")["state"], "closed")
        sb.assert_lint()

        clean = Sandbox(self)
        clean.set_cell("a1", review="judgment")
        clean.finish("a1", "a2")
        clean.ok("gate", "run", "g-a")
        for number in (1, 2):
            clean.ok("review", "record", "a1", clean.review(number, clean=False))
            clean.refix("a1", "g-a")
        self.assertFalse(clean.ok("review", "record", "a1", clean.review(3, clean=True))["stopped"])
        self.assertEqual(clean.cell("a1")["state"], "open")

    def test_auto_cell_cap_hands_over(self):
        sb = Sandbox(self, budgets={"auto_cells": 1})
        sb.ok("cell", "add", sb.spec("x1", "g-a"))
        refused = sb.no("cell", "add", sb.spec("x2", "g-a"))
        self.assertEqual(refused["refused"], "auto-cell-cap")
        self.assertEqual([e["kind"] for e in sb.events("hitl")], ["auto-cell-cap"])
        self.assertFalse((sb.inst / "cells" / "x2").exists())

    def test_parentless_cell_review_is_none(self):
        sb = Sandbox(self)
        sb.set_cell("a1", review="judgment")
        sb.finish("a1")
        sb.ok("review", "record", "a1", sb.review(1, clean=False))
        self.assertEqual(sb.ok("cell", "add", sb.spec("orphan", "g-a"))["review"], "none")
        self.assertEqual(sb.ok("cell", "add", sb.spec("child", "g-a", parent="a1"))["review"], "judgment")
        sb.finish("child")
        self.assertEqual(sb.no("review", "record", "child", sb.review(1, clean=True))["expected"], 2)
        sb.ok("review", "record", "child", sb.review(2, clean=True))
        self.assertEqual(sb.cell("child")["origin"], "auto")

    def test_cancel_rules(self):
        sb = Sandbox(self)
        sb.ok("cell", "stop", "a1", "--reason", "handed over")
        sb.ok("hitl", "open", "--cell", "a2", "--kind", "criteria", "--question", "which way?")
        self.assertEqual(sb.no("cell", "cancel", "a1", "--reason", "x")["state"], "stopped")
        self.assertEqual(sb.no("cell", "cancel", "a2", "--reason", "x")["state"], "waiting")
        sb.ok("cell", "cancel", "b1", "--reason", "not needed")
        self.assertEqual(sb.cell("b1")["state"], "cancelled")
        self.assertTrue((sb.inst / "cells" / "b1" / "cell.md").is_file())
        self.assertEqual(sb.group_state("g-b"), "취소")

    def test_regroup_keeps_counts(self):
        sb = Sandbox(self)
        sb.set_group("g-b", ["flaky"])
        sb.flag("bad")
        sb.finish("b1")
        sb.no("gate", "run", "g-b")
        sb.no("gate", "run", "g-b", "--force", "flaky", "--reason", "once")
        sb.ok("cell", "move", "b1", "g-c", "--reason", "verified separately", "--checks", "flaky")
        self.assertEqual(sb.cell("b1")["group"], "g-c")
        refused = sb.no("gate", "run", "g-c", "--force", "flaky", "--reason", "twice")
        self.assertEqual(refused["refused"], "forced-rerun-cap")        # the count followed the check
        sb.assert_lint()

    def test_waiting_cell_does_not_block_others(self):
        sb = Sandbox(self)
        sb.ok("phase", "start", "a2", "prepare")
        asked = sb.ok("hitl", "open", "--cell", "a1", "--kind", "criteria", "--question", "which way?")
        self.assertEqual(sb.cell("a1")["state"], "waiting")
        actions = {(item["kind"], item.get("cell")) for item in sb.ok("status")["actionable"]}
        self.assertIn(("phase-running", "a2"), actions)
        self.assertNotIn(("phase-start", "a1"), actions)
        sb.ok("phase", "close", "a2", "prepare")
        self.assertTrue(any(item["kind"] == "phase-start" and item.get("cell") == "a2"
                            for item in sb.ok("status")["actionable"]))
        refused = sb.no("gate", "run", "g-a")
        self.assertEqual(refused["refused"], "members-not-done")
        self.assertIn("a1 is waiting", refused["problems"])
        sb.finish("b1")
        sb.ok("gate", "run", "g-b")
        self.assertEqual((sb.group_state("g-a"), sb.group_state("g-b")), ("기다림", "통과"))
        sb.ok("hitl", "answer", asked["id"], "--ref", "docs/answer.md")
        self.assertEqual(sb.cell("a1")["state"], "open")

    def test_cell_resume_requires_ref(self):
        sb = Sandbox(self)
        sb.ok("cell", "stop", "a1", "--reason", "handed over")
        sb.no("cell", "resume", "a1", code=2)
        self.assertEqual(sb.cell("a1")["state"], "stopped")
        sb.ok("cell", "resume", "a1", "--ref", "docs/approval.md")
        self.assertEqual(sb.cell("a1")["state"], "open")

    def test_explore_caps(self):
        sb = Sandbox(self, budgets={"explore_candidates": 1, "explore_rounds": 1})
        self.assertEqual(sb.no("check", "run", "beta-unit", "--explore", "x1", "--target", str(sb.target))["refused"],
                         "no-open-exploration")
        opened = sb.ok("explore", "open", "--cell", "b1", "--reason", "two ways to do it")
        trees = []
        for name in ("one", "two"):
            tree = sb.tmp / "worktrees" / name
            sb.git("worktree", "add", "-q", "--detach", str(tree))
            sb.commit("beta/state.txt", f"beta-ok {name}\n", f"candidate {name}", cwd=tree)
            trees.append(tree)
        sb.ok("check", "run", "beta-unit", "--explore", opened["id"], "--target", str(sb.target))   # baseline
        sb.ok("check", "run", "beta-unit", "--explore", opened["id"], "--target", str(trees[0]))
        refused = sb.no("check", "run", "beta-unit", "--explore", opened["id"], "--target", str(trees[1]))
        self.assertEqual(refused["refused"], "explore-candidates-spent")
        self.assertEqual([r["scope"] for r in sb.receipts("beta-unit")], ["explore", "explore"])
        sb.commit("beta/state.txt", "broken\n", "candidate two, broken", cwd=trees[0])
        failed = sb.no("check", "run", "beta-unit", "--explore", opened["id"], "--target", str(trees[0]))
        self.assertEqual((failed["refused"], failed["result"]), ("check-ran", "FAIL"))      # exit 1, not a crash
        again = sb.no("check", "run", "beta-unit", "--explore", opened["id"], "--target", str(trees[0]))
        self.assertEqual(again["refused"], "check-refused")
        sb.ok("explore", "close", opened["id"], "--selected", "one", "--ref", "notes/explore.md")
        self.assertEqual(sb.no("explore", "open", "--cell", "b1", "--reason", "again")["refused"],
                         "explore-rounds-spent")
        self.assertEqual(sb.events("direction")[0]["selected"], "one")

    def test_hitl_group_refused_on_passed_gate(self):
        sb = Sandbox(self)
        sb.set_cell("a2", review="judgment")
        sb.finish("a1", "a2")
        sb.ok("gate", "run", "g-a")
        refused = sb.no("hitl", "open", "--group", "g-a", "--kind", "hang", "--question", "?")
        self.assertEqual(refused["refused"], "gate-passed")
        sb.ok("cell", "stop", "a2", "--reason", "hang")                 # the stalled review stops its cell
        self.assertEqual((sb.cell("a1")["state"], sb.gate("g-a")["state"], sb.group_state("g-a")),
                         ("closed", "passed", "멈춤"))
        sb.assert_lint()
        asked = sb.ok("hitl", "open", "--group", "g-b", "--kind", "hang", "--question", "?")
        self.assertEqual(sb.gate("g-b")["state"], "waiting")
        sb.finish("b1")
        self.assertEqual(sb.no("gate", "run", "g-b")["refused"], "gate-waiting")
        sb.ok("hitl", "answer", asked["id"], "--ref", "docs/answer.md")
        self.assertEqual(sb.gate("g-b")["state"], "pending")
        sb.ok("gate", "run", "g-b")
        sb.assert_lint()

    def test_gate_error_keeps_pending(self):
        sb = Sandbox(self)
        sb.set_check("beta-unit", cmd="exit 127")
        sb.finish("b1")
        self.assertEqual(sb.no("gate", "run", "g-b")["state"], "pending")
        sb.commit("alpha/state.txt", "broken\n")
        sb.finish("a1", "a2")
        data = sb.no("gate", "run", "g-a")
        got = [(item["check"], item["outcome"], item["result"]) for item in data["checks"]]
        self.assertEqual(got, [("alpha-suite", "ran", "FAIL"), ("alpha-unit", "ran", "FAIL")])
        self.assertEqual(data["state"], "failed")

    def test_dead_gate_run_recovers(self):
        sb = Sandbox(self)
        sb.finish("b1")
        dead = subprocess.Popen([sys.executable, "-c", "pass"])
        dead.wait()
        record = {"schema_version": 2, "group": "g-b", "state": "pending", "runs": 1,
                  "started": "2026-01-01T00:00:00+00:00", "ended": None, "members": [], "hitl": None,
                  "checks": [], "pid": 1}
        (sb.inst / "gates").mkdir(exist_ok=True)
        sb.write(sb.inst / "gates" / "g-b.status.json", record)
        self.assertEqual(sb.no("gate", "run", "g-b")["refused"], "gate-running")    # pid 1 is alive
        sb.write(sb.inst / "gates" / "g-b.status.json", {**record, "pid": dead.pid})
        holder = subprocess.Popen([sys.executable, "-c",
                                   "import fcntl, sys, time; handle = open(sys.argv[1], 'a+'); "
                                   "fcntl.flock(handle, fcntl.LOCK_EX); print('held', flush=True); time.sleep(60)",
                                   str(sb.inst / ".lock")], stdout=subprocess.PIPE, text=True)
        self.addCleanup(holder.kill)
        self.assertEqual(holder.stdout.readline().strip(), "held")
        holder.kill()                                                   # the process dies holding the lock
        holder.wait()
        holder.stdout.close()
        self.assertEqual(sb.ok("gate", "run", "g-b")["state"], "passed")
        self.assertEqual(sb.gate("g-b").get("pid"), None)

    def test_allow_raises_cap(self):
        sb = Sandbox(self, budgets={"auto_cells": 1})
        sb.ok("cell", "add", sb.spec("x1", "g-a"))
        refused = sb.no("cell", "add", sb.spec("x2", "g-a"))
        sb.ok("hitl", "answer", refused["hitl"], "--ref", "docs/answer.md", "--allow")
        sb.ok("cell", "add", sb.spec("x2", "g-a"))
        self.assertEqual(sb.no("cell", "add", sb.spec("x3", "g-a"))["refused"], "auto-cell-cap")
        sb.assert_lint()                                                # auto-cap-exceeded counts the answer


class HookTests(unittest.TestCase):
    """The Stop hook: when it keeps the agent going and when it lets go."""

    def test_hook_no_action_when_nothing_actionable(self):
        sb = Sandbox(self)
        sb.set_cell("b1", needs=["a1"])
        sb.ok("cell", "cancel", "a2", "--reason", "out of scope")
        sb.ok("hitl", "open", "--cell", "a1", "--kind", "criteria", "--question", "which way?")
        sb.ok("phase", "start", "b1", "prepare")
        sb.ok("phase", "close", "b1", "prepare")
        self.assertEqual(sb.ok("status")["actionable"], [])
        self.assertIsNone(sb.hook())
        self.assertEqual(sb.events("hang"), [])

    def test_hook_never_exits_nonzero(self):
        sb = Sandbox(self)
        sb.ok("phase", "start", "a1", "prepare")
        (sb.inst / "monitor.json").write_text("{not json", encoding="utf-8")
        self.assertIsNone(sb.hook())
        done = subprocess.run([sys.executable, "-B", str(SCRIPT), "--campaigns", str(sb.base), "stop-hook",
                               "--harness", "codex"], input="not json either", capture_output=True, text=True)
        self.assertEqual((done.returncode, done.stdout), (0, ""))
        done = subprocess.run([sys.executable, "-B", str(SCRIPT), "--campaigns", str(sb.base), "stop-hook"],
                              input="{}", capture_output=True, text=True)
        self.assertEqual((done.returncode, done.stdout), (0, ""))
        loop = sb.tmp / "loop"
        loop.symlink_to(loop)                                           # a campaigns path that cannot be resolved
        done = subprocess.run([sys.executable, "-B", str(SCRIPT), "--campaigns", str(loop), "stop-hook",
                               "--harness", "claude"], input="{}", capture_output=True, text=True)
        self.assertEqual((done.returncode, done.stdout), (0, ""))
        (sb.inst / "monitor.json").unlink()
        with open("/dev/full", "w") as full:                            # the output cannot be written
            done = subprocess.run([sys.executable, "-B", str(SCRIPT), "--campaigns", str(sb.base), "stop-hook",
                                   "--harness", "claude"], input=json.dumps({"session_id": "s1"}), stdout=full,
                                  stderr=subprocess.PIPE, text=True)
        self.assertEqual(done.returncode, 0)

    def test_hook_ignores_other_session(self):
        sb = Sandbox(self)
        sb.ok("phase", "start", "a1", "prepare")
        self.assertIn("additionalContext", sb.hook("s1")["hookSpecificOutput"])
        before = sb.monitor()
        self.assertEqual((before["session"], before["blocks"]), ("s1", 1))
        self.assertIsNone(sb.hook("s2"))
        self.assertEqual(sb.monitor(), before)
        sb.ok("monitor", "reset")
        self.assertIsNotNone(sb.hook("s2"))
        self.assertEqual((sb.monitor()["session"], sb.monitor()["total_blocks"]), ("s2", 2))

    def test_hook_background_tasks_not_counted(self):
        sb = Sandbox(self)
        sb.ok("phase", "start", "a1", "prepare")
        tasks = [{"id": "t1", "type": "shell", "status": "running"}]
        self.assertIsNone(sb.hook(background_tasks=tasks))
        self.assertEqual(sb.monitor()["blocks"], 0)
        path = sb.inst / "cells" / "a1" / "phases" / "prepare.status.json"
        data = sb.read(path)
        data["started"] = (datetime.now(timezone.utc) - timedelta(hours=3)).isoformat()
        sb.write(path, data)
        out = sb.hook(background_tasks=tasks)                           # over the phase budget
        self.assertEqual(out["decision"], "block")
        self.assertIn("phase retry a1 prepare", out["reason"])
        self.assertEqual([e["directive"] for e in sb.events("hang")], ["retry"])

    def test_hook_excludes_answered_cell_wait_from_phase_budget(self):
        sb = Sandbox(self, budgets={"phase_minutes": 60})
        sb.ok("phase", "start", "a1", "prepare")
        question = sb.ok("hitl", "open", "--cell", "a1", "--kind", "decision", "--question", "Choose a path")
        sb.ok("hitl", "answer", question["id"], "--ref", "plan.md")
        moment = datetime.now(timezone.utc)
        path = sb.inst / "cells" / "a1" / "phases" / "prepare.status.json"
        state = sb.read(path)
        state["started"] = (moment - timedelta(hours=3, minutes=5)).isoformat()
        sb.write(path, state)
        journey = sb.inst / "journey.jsonl"
        events = [json.loads(line) for line in journey.read_text(encoding="utf-8").splitlines()]
        for event in events:
            if event.get("id") == question["id"]:
                minutes_ago = 165 if event["event"] == "hitl" else 25
                event["utc"] = (moment - timedelta(minutes=minutes_ago)).isoformat()
        journey.write_text("".join(json.dumps(event) + "\n" for event in events), encoding="utf-8")
        tasks = [{"id": "t1", "type": "shell", "status": "running"}]
        self.assertIsNone(sb.hook(background_tasks=tasks))
        self.assertEqual(sb.events("hang"), [])

        state["started"] = (moment - timedelta(hours=4)).isoformat()
        sb.write(path, state)
        result = sb.hook(background_tasks=tasks)
        self.assertIn("phase retry a1 prepare", result["reason"])

    def test_hook_refused_fail_is_stall(self):
        sb = Sandbox(self)
        sb.ok("cell", "cancel", "a1", "--reason", "out of scope")
        sb.ok("cell", "cancel", "a2", "--reason", "out of scope")
        sb.commit("beta/state.txt", "broken\n")
        sb.finish("b1")
        sb.no("gate", "run", "g-b")
        self.assertIn("hookSpecificOutput", sb.hook())
        sb.no("gate", "run", "g-b")                                     # refused: same input, already FAIL
        out = sb.hook()
        self.assertEqual(out["decision"], "block")
        self.assertEqual([(e["count"], e["directive"]) for e in sb.events("hang")], [(1, "retry")])

    def test_hook_release_stays_until_change(self):
        sb = Sandbox(self, budgets={"stop_block_cap": 2})
        sb.ok("phase", "start", "a1", "prepare")
        self.assertIsNotNone(sb.hook())
        self.assertIsNotNone(sb.hook())
        self.assertIsNone(sb.hook())
        self.assertEqual([e["blocks"] for e in sb.events("monitor-release")], [2])
        self.assertIsNone(sb.hook())
        self.assertEqual(len(sb.events("monitor-release")), 1)
        sb.ok("phase", "close", "a1", "prepare")
        self.assertIsNotNone(sb.hook())

    def test_hook_bypasses_when_retries_spent(self):
        sb = Sandbox(self)
        sb.ok("phase", "start", "a1", "prepare")
        for _ in range(2):
            sb.hook("s1")
        self.assertIn("phase retry a1 prepare", sb.hook("s1")["reason"])
        self.assertIn(f"--campaigns {sb.base}", sb.hook("s1")["hookSpecificOutput"]["additionalContext"])
        sb.ok("phase", "retry", "a1", "prepare")
        sb.ok("monitor", "reset")                                       # a new session takes over
        for _ in range(2):
            sb.hook("s2")
        out = sb.hook("s2")                                             # the retry is spent: do not ask for it again
        self.assertIn("cell stop a1", out["reason"])
        self.assertEqual([e["directive"] for e in sb.events("hang")], ["retry", "bypass"])

    def test_briefing_due_by_hours(self):
        sb = Sandbox(self, open_args=("--briefing-every-hours", "1"))
        self.assertEqual(sb.events("campaign-open")[0]["briefing_source"], "user")
        self.assertFalse(sb.ok("status")["briefing_due"]["hours"])
        opened = sb.events()[0]
        opened["utc"] = (datetime.now(timezone.utc) - timedelta(hours=2)).isoformat()
        (sb.inst / "journey.jsonl").write_text(json.dumps(opened, ensure_ascii=False) + "\n", encoding="utf-8")
        self.assertTrue(sb.ok("status")["briefing_due"]["hours"])
        sb.ok("phase", "start", "a1", "prepare")
        self.assertIn("브리핑", sb.hook()["hookSpecificOutput"]["additionalContext"])
        sb.ok("brief", "--done", "briefing.md")
        self.assertFalse(sb.ok("status")["briefing_due"]["hours"])


class PauseTests(unittest.TestCase):
    """pause and resume: a campaign steps aside without closing, another one opens, and it comes back."""

    def setUp(self):
        self.sb = Sandbox(self, opened=False)
        second = self.sb.base / "camp2"                                 # a second, unopened instance
        shutil.copytree(self.sb.inst, second)
        decl = Sandbox.read(second / "campaign.json")
        decl["id"] = "camp2"
        Sandbox.write(second / "campaign.json", decl)

    def active(self) -> str | None:
        path = self.sb.base / "ACTIVE"
        return path.read_text(encoding="utf-8").strip() if path.exists() else None

    def make_active(self, name: str) -> None:
        (self.sb.base / "ACTIVE").write_text(name + "\n", encoding="utf-8")

    def running(self, group: str) -> Path:
        """A gate record that looks like a run another live process has started."""
        sleeper = subprocess.Popen(["sleep", "60"])
        self.addCleanup(sleeper.wait)
        self.addCleanup(sleeper.kill)
        path = self.sb.inst / "gates" / f"{group}.status.json"
        Sandbox.write(path, {"schema_version": 2, "group": group, "state": "pending", "runs": 1,
                             "started": datetime.now(timezone.utc).isoformat(), "ended": None, "members": [],
                             "hitl": None, "checks": [], "pid": sleeper.pid})
        return path

    def read_only(self, path: Path, mode: int) -> int:
        """Set a mode that keeps this user from writing there; the old mode comes back when the test ends."""
        old = path.stat().st_mode & 0o7777
        os.chmod(path, mode)
        self.addCleanup(os.chmod, path, old)
        return old

    def test_pause_lets_another_campaign_open(self):
        sb = self.sb
        sb.ok("open")
        out = sb.ok("pause", "--reason", "another campaign goes first")
        self.assertEqual(out["paused"], "camp")
        self.assertIn("resume camp --reason", out["resume"])
        self.assertNotIn("skills", out)
        self.assertIsNone(self.active())
        self.assertEqual([e["reason"] for e in sb.events("campaign-pause")], ["another campaign goes first"])
        sb.assert_lint()

        self.make_active("camp2")
        self.assertEqual(sb.ok("open")["campaign"], "camp2")
        (sb.base / "ACTIVE").unlink()                                   # camp2 ends by clearing ACTIVE

        out = sb.ok("resume", "camp", "--reason", "back to the first campaign")
        self.assertEqual(out["resumed"], "camp")
        self.assertEqual(self.active(), "camp")
        resumed = sb.events("campaign-resume")
        self.assertEqual(len(resumed), 1)
        self.assertIsInstance(resumed[0]["paused_seconds"], float)
        self.assertGreaterEqual(resumed[0]["paused_seconds"], 0)
        self.assertEqual(resumed[0]["paused_seconds"], out["paused_seconds"])
        sb.ok("status")
        sb.assert_lint()

    def test_refusals_leave_active_alone(self):
        sb = self.sb
        self.make_active("camp2")                                       # not opened yet
        self.assertEqual(sb.no("pause", "--reason", "step aside")["refused"], "not-open")
        self.assertEqual(self.active(), "camp2")
        self.assertEqual((sb.base / "camp2" / "journey.jsonl").read_text(encoding="utf-8"), "")

        self.make_active("camp")
        sb.ok("open")
        self.assertIn("--reason", sb.no("pause", "--reason", " ", code=2)["error"])
        running = self.running("g-a")
        out = sb.no("pause", "--reason", "step aside")
        self.assertEqual((out["refused"], out["groups"]), ("gate-running", ["g-a"]))
        self.assertEqual(self.active(), "camp")
        self.assertEqual(sb.events("campaign-pause"), [])
        running.unlink()
        sb.ok("pause", "--reason", "step aside")
        self.assertIsNone(self.active())

    def test_pause_waits_for_a_running_final_check(self):
        sb = self.sb
        sb.ok("open")
        self.running("_final")
        out = sb.no("pause", "--reason", "step aside")
        self.assertEqual((out["refused"], out["groups"]), ("gate-running", ["_final"]))
        self.assertEqual(self.active(), "camp")

    def test_resume_refuses_same_target_active_and_unpaused(self):
        sb = self.sb
        sb.ok("open")
        out = sb.no("resume", "camp", "--reason", "come back")
        self.assertEqual((out["refused"], out["state"]), ("not-paused", "open"))
        self.assertEqual(self.active(), "camp")

        sb.ok("pause", "--reason", "step aside")
        self.make_active("camp2")
        out = sb.no("resume", "camp", "--reason", "come back")
        self.assertEqual((out["refused"], out["active_campaign"]), ("target-already-active", "camp2"))
        self.assertIn("pause --reason", out["hint"])
        self.assertEqual(self.active(), "camp2")

        (sb.base / "ACTIVE").unlink()
        out = sb.no("resume", "camp2", "--reason", "it was never opened")
        self.assertEqual(out["refused"], "not-paused")
        self.assertNotIn("state", out)
        self.assertIsNone(self.active(), "the ACTIVE this resume wrote is taken back")

        self.assertIn("not a campaign instance", sb.no("resume", "nope", "--reason", "come back", code=2)["error"])
        self.assertIsNone(self.active())
        self.assertEqual(sb.events("campaign-resume"), [])

    def test_paused_time_is_not_counted_against_the_phase_budget(self):
        sb = self.sb
        sb.ok("open")
        sb.ok("phase", "start", "a1", "prepare")
        moment = datetime.now(timezone.utc)
        tasks = [{"id": "t1", "type": "shell", "status": "running"}]
        path = sb.inst / "cells" / "a1" / "phases" / "prepare.status.json"
        journey = sb.inst / "journey.jsonl"

        def started(minutes_ago: int) -> None:
            state = sb.read(path)
            state["started"] = (moment - timedelta(minutes=minutes_ago)).isoformat()
            sb.write(path, state)

        def retime(minutes_ago) -> None:
            """Move the events minutes_ago(event) gives a number for, and keep the journey in time order."""
            events = [json.loads(line) for line in journey.read_text(encoding="utf-8").splitlines()]
            for event in events:
                minutes = minutes_ago(event)
                if minutes is not None:
                    event["utc"] = (moment - timedelta(minutes=minutes)).isoformat()
            events.sort(key=lambda event: datetime.fromisoformat(event["utc"]))
            journey.write_text("".join(json.dumps(event) + "\n" for event in events), encoding="utf-8")

        started(120)
        self.assertIsNotNone(sb.hook(background_tasks=tasks), "no pause: 120 is over the 90 minutes")

        sb.ok("pause", "--reason", "step aside")
        sb.ok("resume", "camp", "--reason", "come back")
        pause_minutes = {"campaign-pause": 110, "campaign-resume": 20}
        retime(lambda event: pause_minutes.get(event["event"], 130))
        self.assertIsNone(sb.hook(background_tasks=tasks), "120 - 90 paused = 30")

        started(181)
        out = sb.hook(background_tasks=tasks)
        self.assertIsNotNone(out, "181 - 90 paused = 91")
        self.assertIn("phase retry a1 prepare", out["reason"])

        question = sb.ok("hitl", "open", "--cell", "a1", "--kind", "decision", "--question", "Choose a path")
        sb.ok("hitl", "answer", question["id"], "--ref", "plan.md")
        wait_minutes = {"hitl": 100, "hitl-answer": 70}
        retime(lambda event: wait_minutes[event["event"]] if event.get("id") == question["id"] else None)
        out = sb.hook(background_tasks=tasks)
        self.assertIsNotNone(out, "the answered wait inside the pause is not taken off twice")
        self.assertEqual(out["decision"], "block")

    def test_hook_is_silent_while_paused_and_starts_fresh_after_resume(self):
        sb = self.sb
        sb.ok("open")
        sb.ok("phase", "start", "a1", "prepare")
        self.assertIn("additionalContext", sb.hook("s1")["hookSpecificOutput"])
        self.assertEqual(sb.monitor()["session"], "s1")
        sb.ok("pause", "--reason", "step aside")
        before = sb.monitor()
        self.assertIsNone(sb.hook("s1"))
        self.assertIsNone(sb.hook("s2"))
        self.assertEqual(sb.monitor(), before)
        sb.ok("resume", "camp", "--reason", "come back")
        after = sb.monitor()
        self.assertEqual((after["session"], after["blocks"], after["total_blocks"]), (None, 0, before["total_blocks"]))
        self.assertIsNotNone(sb.hook("s2"), "a new session can take the campaign over")
        sb.assert_lint()

    def test_status_names_the_paused_campaign(self):
        sb = self.sb
        sb.ok("open")
        sb.ok("pause", "--reason", "step aside")
        code, data = sb.pm("status")
        self.assertEqual(code, 2)
        self.assertIn("no active campaign", data["error"])
        self.assertIn("paused: camp ", data["error"])
        self.assertIn("resume <name> --reason", data["error"])

    def test_event_refuses_the_campaign_level_events(self):
        sb = self.sb
        sb.ok("open")
        for name in ("campaign-pause", "campaign-resume"):
            self.assertIn("executor writes", sb.no("event", json.dumps({"event": name}), code=2)["error"])
        self.assertEqual(sb.events("campaign-pause") + sb.events("campaign-resume"), [])

    def test_pause_again_finishes_a_pause_that_stopped_half_way(self):
        sb = self.sb
        sb.ok("open")
        old = self.read_only(sb.base, 0o555)                            # ACTIVE cannot be removed
        sb.no("pause", "--reason", "step aside", code=2)
        os.chmod(sb.base, old)
        self.assertEqual((len(sb.events("campaign-pause")), self.active()), (1, "camp"))
        out = sb.ok("pause", "--reason", "finish the pause")
        self.assertIn("already paused", out["note"])
        self.assertIsNone(self.active())
        self.assertEqual(len(sb.events("campaign-pause")), 1)
        sb.ok("resume", "camp", "--reason", "come back")
        self.assertEqual((self.active(), len(sb.events("campaign-resume"))), ("camp", 1))

    def test_pausing_again_does_not_write_a_second_event(self):
        sb = self.sb
        sb.ok("open")
        sb.ok("pause", "--reason", "step aside")
        self.make_active("camp")                                        # as if ACTIVE could not be removed
        out = sb.ok("pause", "--reason", "finish the pause")
        self.assertIn("already paused", out["note"])
        self.assertEqual((len(sb.events("campaign-pause")), self.active()), (1, None))

    def test_resume_keeps_active_when_only_its_event_failed(self):
        sb = self.sb
        sb.ok("open")
        sb.ok("pause", "--reason", "step aside")
        journey = sb.inst / "journey.jsonl"
        old = self.read_only(journey, 0o444)                            # the event cannot be written
        code, data = sb.pm("resume", "camp", "--reason", "come back")
        self.assertEqual(code, 2)
        self.assertIn("run the same resume again", data["error"])
        self.assertEqual(self.active(), "camp")
        self.assertEqual(sb.events("campaign-resume"), [])
        os.chmod(journey, old)
        sb.ok("resume", "camp", "--reason", "come back")
        self.assertEqual(len(sb.events("campaign-resume")), 1)
        sb.assert_lint()

    def test_pause_and_resume_round_trip(self):
        sb = self.sb
        sb.ok("open")
        sb.ok("phase", "start", "a1", "prepare")
        self.assertNotIn("skills", sb.ok("pause", "--reason", "step aside"))
        out = sb.ok("resume", "camp", "--reason", "come back")
        self.assertLessEqual({"resumed", "paused_seconds", "next"}, set(out))
        self.assertNotIn("skills", out)
        sb.ok("phase", "close", "a1", "prepare")                        # the work goes on after the resume
        sb.ok("pause", "--reason", "step aside again")
        sb.ok("resume", "camp", "--reason", "come back again")
        self.assertEqual([e["event"] for e in sb.events() if e["event"].startswith("campaign-")],
                         ["campaign-open", "campaign-pause", "campaign-resume", "campaign-pause", "campaign-resume"])
        self.assertEqual(self.active(), "camp")
        sb.assert_lint()


class PlacementTests(unittest.TestCase):
    """A cell that requires an environment its group cannot have: refused up front, never retried."""

    def placed(self, opened: bool = True) -> Sandbox:
        sb = Sandbox(self, opened=False)
        sb.edit_decl(lambda d: next(g for g in d["groups"] if g["group"] == "g-b").update(provides=["multi"]))
        if opened:
            sb.ok("open")
        return sb

    def test_open_refuses_a_requirement_no_earlier_group_provides(self):
        sb = self.placed(opened=False)
        sb.set_cell("a1", requires=["multi"])                           # g-a does not wait for g-b
        data = sb.no("open")
        self.assertEqual((data["refused"], data["cells"]), ("environment-unavailable", {"a1": ["multi"]}))
        sb.set_cell("a1", requires=["multi"], needs=["b1"])             # now it waits for the group that provides
        sb.ok("open")

    def test_running_change_is_not_retried_but_handed_over(self):
        sb = self.placed()
        sb.ok("phase", "start", "a1", "prepare")
        sb.ok("phase", "close", "a1", "prepare")
        sb.ok("phase", "start", "a1", "change")
        sb.set_cell("a1", requires=["multi"])                           # the hidden dependency surfaces mid-run
        self.assertIn("requires multi", " ".join(sb.no("phase", "close", "a1", "change")["problems"]))
        self.assertEqual(sb.no("phase", "retry", "a1", "change")["refused"], "conditions-unmet")
        kinds = sb.kinds("a1")
        self.assertEqual(kinds, ["misplaced"])                           # no phase-running, so no retry
        cell = next(c for c in sb.ok("status")["cells"] if c["cell"] == "a1")
        self.assertEqual(cell["missing_environments"], ["multi"])
        for _ in range(8):
            sb.hook()
        hangs = [e["directive"] for e in sb.events("hang") if e["item"].startswith("misplaced")]
        self.assertTrue(hangs)
        self.assertEqual(set(hangs), {"bypass"})
        sb.ok("hitl", "open", "--cell", "a1", "--kind", "placement", "--question", "where does it go?")
        self.assertNotIn("misplaced", sb.kinds())

    def test_add_and_move_check_the_destination(self):
        sb = self.placed()
        data = sb.no("cell", "add", sb.spec("a3", "g-a", requires=["multi"]))
        self.assertEqual((data["refused"], data["missing"]), ("environment-unavailable", ["multi"]))
        sb.ok("cell", "add", sb.spec("b2", "g-b", requires=["multi"]))
        self.assertEqual(sb.cell("b2")["requires"], ["multi"])
        sb.set_cell("a1", requires=["multi"])
        sb.ok("cell", "move", "a1", "g-b", "--reason", "multi exists only from g-b")
        self.assertEqual(sb.no("cell", "move", "b2", "g-a", "--reason", "back")["refused"],
                         "environment-unavailable")
        sb.assert_lint()


class LintTests(unittest.TestCase):
    """Campaign lint."""

    def test_lint_skips_delegated_scratch_trees(self):
        sb = Sandbox(self)
        scratch = sb.inst / "cells" / "a1" / "delegate" / "1" / "tmp" / "cache" / "note.md"
        scratch.parent.mkdir(parents=True)
        scratch.write_text("<<FILL>>\n", encoding="utf-8")
        sb.assert_lint()                                                # the delegated scratch tree is skipped
        (sb.inst / "cells" / "a1" / "note.md").write_text("<<FILL>>\n", encoding="utf-8")
        report = sb.assert_lint(code=1)                                 # the same text in the cell folder is caught
        self.assertEqual([(f["rule"], f["path"]) for f in report["findings"]],
                         [("placeholder-left", "cells/a1/note.md")])


class CellTypeTests(unittest.TestCase):
    """Cell types, type_enforced, type set/backfill, and check_campaign type rules."""

    def test_type_enforced_cell_add_and_contradictions(self):
        sb = Sandbox(self)
        sb.edit_decl(lambda d: (d.update(type_enforced=True),
                                [c.update(type="build") for c in d["cells"]]))
        err = sb.no("cell", "add", sb.spec("a3", "g-a"), code=2)
        self.assertIn("cell-type-required", err["error"])
        bad = sb.no("cell", "add", sb.spec("a3", "g-a", type="bogus"), code=2)
        self.assertIn("spec.type", bad["error"])

        diag_bad = sb.no("cell", "add", sb.spec("d1", "g-a", type="diagnose",
                                                run={"plan": {"catalog": "cat.json"}}))
        self.assertEqual(diag_bad["refused"], "cell-type-contradiction")
        meas_bad = sb.no("cell", "add", sb.spec("m1", "g-a", type="measure",
                                                run={"kind": "functional"}))
        self.assertEqual(meas_bad["refused"], "cell-type-contradiction")

        added = sb.ok("cell", "add", sb.spec("a3", "g-a", type="verify"))
        self.assertEqual(added["type"], "verify")
        self.assertEqual(sb.cell("a3")["type"], "verify")
        self.assertEqual(sb.events("cell-add")[-1]["type"], "verify")
        status_cell = next(c for c in sb.ok("status")["cells"] if c["cell"] == "a3")
        self.assertEqual(status_cell["type"], "verify")
        sb.assert_lint()

    def test_type_set_and_backfill(self):
        sb = Sandbox(self)
        sb.ok("cell", "add", sb.spec("diag-net", "g-a"))
        sb.ok("cell", "add", sb.spec("perf-1", "g-b", run={"kind": "measure"}))
        sb.ok("cell", "add", sb.spec("func-1", "g-b", run={"kind": "functional"}))

        dry = sb.ok("type", "backfill")
        self.assertEqual(dry["mode"], "dry-run")
        self.assertEqual(dry["applied"], 0)
        proposed_map = {p["cell"]: p["type"] for p in dry["proposed"]}
        self.assertEqual(proposed_map["a1"], "build")
        self.assertEqual(proposed_map["perf-1"], "measure")
        self.assertEqual(proposed_map["func-1"], "verify")
        self.assertNotIn("diag-net", proposed_map)
        self.assertEqual([r["cell"] for r in dry["review_candidates"]], ["diag-net"])
        self.assertNotIn("type", sb.cell("a1"))

        applied = sb.ok("type", "backfill", "--apply")
        self.assertEqual(applied["mode"], "apply")
        self.assertEqual(applied["applied"], len(proposed_map))
        self.assertEqual(sb.cell("a1")["type"], "build")
        self.assertEqual(sb.cell("perf-1")["type"], "measure")
        self.assertEqual(sb.cell("func-1")["type"], "verify")
        self.assertNotIn("type", sb.cell("diag-net"))
        self.assertEqual(len(sb.events("type-backfill")), 1)

        sb.ok("type", "set", "diag-net", "diagnose", "--reason", "confirmed diagnostic cell")
        self.assertEqual(sb.cell("diag-net")["type"], "diagnose")
        self.assertEqual(sb.events("cell-type-set")[-1]["to"], "diagnose")

        sb.set_group("g-b", [])
        refused = sb.no("type", "set", "b1", "verify", "--reason", "no checks or run")
        self.assertEqual(refused["refused"], "cell-type-contradiction")

        sb.edit_decl(lambda d: d.update(type_enforced=True))
        sb.assert_lint()


class VerifyPlanCloseTests(unittest.TestCase):
    """verify plan/close, 3-tier coverage/deps, overlay comparison, unexpected-items, accepted/flaky."""

    def setup_verify_sandbox(self) -> tuple[Sandbox, dict]:
        sb = Sandbox(self)
        sb.commit("src/mod_a.py", "def f1():\n    return 1\n\ndef f2():\n    return 2\n", "add mod_a")
        sb.commit("src/mod_b.py", "def g1():\n    return 10\n", "add mod_b")
        sb.commit("src/mod_c.py", "def h1():\n    return 100\n", "add mod_c")
        sb.commit("tests/test_a.py", "assert True\n", "add test_a")
        sb.commit("harness/runner.py", "print('runner')\n", "add runner")
        catalog = {
            "items": [
                {"id": "item.cov", "layer": "core", "applies": ["1.0", "2.0"], "mode": "fast",
                 "test_code": "tests/test_a.py"},
                {"id": "item.dep", "layer": "core", "applies": "any", "mode": "fast",
                 "deps": ["src/mod_b.py"], "test_code": "tests/test_a.py"},
                {"id": "item.root", "layer": "core", "applies": "any", "mode": "fast"},
                {"id": "item.flaky", "layer": "core", "applies": "any", "flaky": True},
                {"id": "item.inactive", "layer": "core", "applies": "any", "active": False},
                {"id": "item.wrong_layer", "layer": "other", "applies": "any"},
                {"id": "item.wrong_ver", "layer": "core", "applies": ["3.0"]},
                {"id": "item.filtered_mode", "layer": "core", "applies": "any", "mode": "slow"},
            ]
        }
        sb.commit("catalog.json", json.dumps(catalog, indent=2) + "\n", "add catalog")
        plan_cfg = {
            "catalog": "catalog.json",
            "layer": "core",
            "version": "1.0",
            "deps_root": "src",
            "harness_paths": ["harness/runner.py"],
            "common_axes": {"suite": "smoke", "allowed_modes": ["fast"]},
            "axis_filters": {"mode": "allowed_modes"},
            "arms": [{"arm": "arm1", "axes": {"profile": "p1"}}],
            "pass_equivalents": ["EQUIV_OK"],
            "accepted": [{"item": "item.dep", "axes": {"profile": "p1"}, "quote": "known issue", "ref": "plan §2"}],
        }
        sb.set_cell("b1", type="verify", run={"kind": "functional", "plan": plan_cfg})
        sb.set_cell("a1", type="build")
        return sb, plan_cfg

    def test_verify_eligibility_and_filtering(self):
        sb, _ = self.setup_verify_sandbox()
        refused = sb.no("verify", "plan", "a1")
        self.assertEqual(refused["refused"], "cell-not-verify")

        res = sb.ok("verify", "plan", "b1")
        self.assertFalse(res["reused_all"])
        item_ids = [r["item"] for r in res["items"]]
        self.assertEqual(item_ids, ["item.cov", "item.dep", "item.root", "item.flaky"])
        by_id = {r["item"]: r for r in res["items"]}
        self.assertEqual(by_id["item.cov"]["axes"], {"suite": "smoke", "profile": "p1"})
        self.assertEqual(by_id["item.flaky"]["disposition"], "flaky-run")
        self.assertEqual(by_id["item.cov"]["disposition"], "run")
        self.assertEqual(by_id["item.cov"]["why"], ["no-prior-result"])
        self.assertEqual(by_id["item.dep"]["accepted"], {"quote": "known issue", "ref": "plan §2"})

        arm_file = sb.read(sb.inst / res["arm_files"]["arm1"])
        self.assertEqual([i["id"] for i in arm_file["items"]], item_ids)

    def test_three_tier_reuse_coverage_insertion_add_delete_and_full(self):
        sb, _ = self.setup_verify_sandbox()
        sb.edit_decl(lambda d: next(c for c in d["cells"] if c["cell"] == "b1")["run"]["plan"].update(
            accepted=[], flaky=[]))
        # Remove item.flaky by marking it inactive in a new commit for deterministic reused_all test
        cat = json.loads((sb.target / "catalog.json").read_text(encoding="utf-8"))
        for entry in cat["items"]:
            if entry["id"] == "item.flaky":
                entry["active"] = False
        sb.commit("catalog.json", json.dumps(cat, indent=2) + "\n", "disable flaky for tier test")

        p1 = sb.ok("verify", "plan", "b1")
        self.assertEqual(p1["counts"]["to_run"], 3)

        out1 = sb.tmp / "out1"
        out1.mkdir()
        sb.write(out1 / "items.json", {
            "env": {"host": "node-1", "driver": "1.0"},
            "items": [
                {"item": "item.cov", "result": "EQUIV_OK"},
                {"item": "item.dep", "result": "PASS"},
                {"item": "item.root", "result": "FAIL"},
            ],
        })
        sb.write(out1 / "coverage.json", {
            "items": {
                "item.cov": {"status": "complete", "files": {"src/mod_a.py": [1, 2]}},
                "item.dep": {"status": "partial", "files": {"src/mod_b.py": [1]}},
            }
        })
        c1 = sb.ok("verify", "close", "b1", "--out", str(out1), "--ref", "runs/r1.md")
        self.assertEqual(c1["result"], "FAIL")
        self.assertIsNotNone(c1["coverage_sidecar"])
        cov_doc = sb.read(sb.inst / c1["coverage_sidecar"])
        self.assertEqual(cov_doc["items"]["arm1::item.cov"]["files"]["src/mod_a.py"], [[1, 2]])

        # Edit uncovered line 5 of src/mod_a.py: item.cov reused (Tier 1), item.dep reused (Tier 2),
        # item.root runs (Tier 3 deps_root changed)
        sb.commit("src/mod_a.py", "def f1():\n    return 1\n\ndef f2():\n    return 222\n", "edit uncovered line")
        p2 = sb.ok("verify", "plan", "b1")
        by_id = {r["item"]: r for r in p2["items"]}
        self.assertEqual(by_id["item.cov"]["disposition"], "reused")
        self.assertEqual(by_id["item.dep"]["disposition"], "reused")
        self.assertEqual(by_id["item.root"]["disposition"], "run")
        self.assertTrue(by_id["item.root"]["why"][0].startswith("deps-root-changed:"))

        # Close p2 (only item.root runs and passes now)
        out2 = sb.tmp / "out2"
        out2.mkdir()
        sb.write(out2 / "items.json", {"items": [{"item": "item.root", "result": "PASS"}]})
        c2 = sb.ok("verify", "close", "b1", "--out", str(out2), "--ref", "runs/r2.md")
        self.assertEqual(c2["result"], "PASS")

        # Same commit -> reused_all: true, can close without --out
        p3 = sb.ok("verify", "plan", "b1")
        self.assertTrue(p3["reused_all"])
        self.assertEqual({r["disposition"] for r in p3["items"]}, {"reused"})
        c3 = sb.ok("verify", "close", "b1", "--ref", "runs/r3-reused.md")
        self.assertEqual(c3["result"], "PASS")

        # Pure insertion right after line 2 (old_count == 0, adjacent to covered line 2) -> item.cov must run!
        sb.commit("src/mod_a.py", "def f1():\n    return 1\n    # inserted\n\ndef f2():\n    return 222\n",
                  "pure insertion adjacent to covered line 2")
        p4 = sb.ok("verify", "plan", "b1")
        by_id4 = {r["item"]: r for r in p4["items"]}
        self.assertEqual(by_id4["item.cov"]["disposition"], "run")
        self.assertTrue(by_id4["item.cov"]["why"][0].startswith("covered-line: src/mod_a.py:"))
        self.assertEqual(by_id4["item.dep"]["disposition"], "reused")

        # Edit src/mod_b.py -> Tier 2 dep-changed triggers item.dep
        sb.commit("src/mod_b.py", "def g1():\n    return 99\n", "edit mod_b")
        p5 = sb.ok("verify", "plan", "b1")
        by_id5 = {r["item"]: r for r in p5["items"]}
        self.assertEqual(by_id5["item.dep"]["disposition"], "run")
        self.assertEqual(by_id5["item.dep"]["why"], ["dep-changed: src/mod_b.py"])

        # Add new file under src -> Tier 1 conservatively triggers file-added-or-deleted
        sb.commit("src/new_file.py", "X = 1\n", "add new file under deps_root")
        p6 = sb.ok("verify", "plan", "b1")
        by_id6 = {r["item"]: r for r in p6["items"]}
        self.assertEqual(by_id6["item.cov"]["disposition"], "run")
        self.assertEqual(by_id6["item.cov"]["why"], ["file-added-or-deleted: src/new_file.py"])

        # --full forces all items to run
        p_full = sb.ok("verify", "plan", "b1", "--full", "--reason", "release check")
        self.assertEqual(p_full["counts"]["run"], 3)
        self.assertEqual(p_full["items"][0]["why"], ["forced-full: release check"])

    def test_overlay_dir_and_tar_ignore_fields_and_close_mismatch(self):
        sb, _ = self.setup_verify_sandbox()
        cat = {"items": [{"id": "item.ov", "layer": "core", "applies": "any", "deps": ["src/mod_a.py"]}]}
        sb.commit("catalog.json", json.dumps(cat, indent=2) + "\n", "single item catalog")
        sb.edit_decl(lambda d: next(c for c in d["cells"] if c["cell"] == "b1")["run"]["plan"].update(
            overlay_ignore_fields={"meta/info.json": ["label", "build.stamp"]}, accepted=[]))

        ov1 = sb.tmp / "ov1"
        (ov1 / "meta").mkdir(parents=True)
        (ov1 / "meta" / "info.json").write_text(
            json.dumps({"label": "rc1", "build": {"stamp": "t1", "abi": 1}}), encoding="utf-8")
        (ov1 / "bin.dat").write_bytes(b"\x00\x01\x02")

        p1 = sb.ok("verify", "plan", "b1", "--overlay-ref", str(ov1))
        self.assertEqual(p1["counts"]["to_run"], 1)
        out1 = sb.tmp / "out_ov1"
        out1.mkdir()
        sb.write(out1 / "items.json", {"items": [{"item": "item.ov", "result": "PASS"}]})
        sb.ok("verify", "close", "b1", "--out", str(out1), "--ref", "runs/ov1.md")

        # Tar archive with only ignored fields changed -> reused!
        ov2_dir = sb.tmp / "ov2_src"
        (ov2_dir / "meta").mkdir(parents=True)
        (ov2_dir / "meta" / "info.json").write_text(
            json.dumps({"label": "rc2", "build": {"stamp": "t2", "abi": 1}}), encoding="utf-8")
        (ov2_dir / "bin.dat").write_bytes(b"\x00\x01\x02")
        ov2_tar = sb.tmp / "ov2.tar.gz"
        with tarfile.open(ov2_tar, "w:gz") as tf:
            tf.add(ov2_dir / "meta" / "info.json", arcname="meta/info.json")
            tf.add(ov2_dir / "bin.dat", arcname="bin.dat")

        p2 = sb.ok("verify", "plan", "b1", "--overlay-ref", str(ov2_tar))
        self.assertTrue(p2["reused_all"])
        self.assertEqual(p2["items"][0]["disposition"], "reused")

        # Non-ignored binary change -> run with overlay-changed
        ov3 = sb.tmp / "ov3"
        (ov3 / "meta").mkdir(parents=True)
        (ov3 / "meta" / "info.json").write_text(
            json.dumps({"label": "rc3", "build": {"stamp": "t3", "abi": 1}}), encoding="utf-8")
        (ov3 / "bin.dat").write_bytes(b"\x00\x01\xff")
        p3 = sb.ok("verify", "plan", "b1", "--overlay-ref", str(ov3))
        self.assertFalse(p3["reused_all"])
        self.assertEqual(p3["items"][0]["why"], ["overlay-changed: bin.dat"])

        # Plan without overlay_ref, then close with mismatched overlay -> ERROR (overlay-mismatch),
        # and next plan schedules run!
        p4 = sb.ok("verify", "plan", "b1")
        self.assertTrue(p4["reused_all"])
        out4 = sb.tmp / "out_ov4"
        shutil.copytree(ov3, out4 / "overlay")
        c4 = sb.ok("verify", "close", "b1", "--out", str(out4), "--ref", "runs/ov4.md")
        self.assertEqual(c4["result"], "ERROR")
        rec4 = sb.read(sb.inst / c4["receipt"])
        self.assertEqual(rec4["items"][0]["error"], "overlay-mismatch")
        p5 = sb.ok("verify", "plan", "b1")
        self.assertFalse(p5["reused_all"])
        self.assertEqual(p5["items"][0]["disposition"], "run")
        self.assertIn("overlay-mismatch", p5["items"][0]["why"][0])

    def test_unexpected_items_refused_and_allow_extra_and_accepted_verdict(self):
        sb, _ = self.setup_verify_sandbox()
        cat = {"items": [{"id": "item.dep", "layer": "core", "applies": "any", "deps": ["src/mod_b.py"]}]}
        sb.commit("catalog.json", json.dumps(cat, indent=2) + "\n", "single dep catalog")
        sb.ok("verify", "plan", "b1")

        out = sb.tmp / "out_extra"
        out.mkdir()
        sb.write(out / "items.json", {"items": [
            {"item": "item.dep", "result": "FAIL"},
            {"item": "item.rogue", "result": "PASS"},
        ]})
        refused = sb.no("verify", "close", "b1", "--out", str(out), "--ref", "runs/e1.md")
        self.assertEqual(refused["refused"], "unexpected-items")

        # --allow-extra succeeds; item.dep FAIL is accepted -> cell PASS; item.rogue is extra (reusable=False)
        closed = sb.ok("verify", "close", "b1", "--out", str(out), "--ref", "runs/e1.md", "--allow-extra")
        self.assertEqual(closed["result"], "PASS")
        self.assertEqual(closed["extra_items"], 1)
        rec = sb.read(sb.inst / closed["receipt"])
        self.assertFalse(rec["extra_items"][0]["reusable"])

        # Subsequent plan inherits FAIL on item.dep (still with accepted overlay)
        p2 = sb.ok("verify", "plan", "b1")
        self.assertEqual(p2["items"][0]["disposition"], "inherited-fail")
        self.assertIsNotNone(p2["items"][0]["accepted"])

    def test_multi_arm_distinct_harness_commit_and_no_change_basis(self):
        sb = Sandbox(self)
        sb.commit("src/mod.py", "X = 1\n", "init src")
        sb.commit("tests/t1.py", "assert 1\n", "init test")
        cat = {"items": [{"id": "it.nb", "layer": "core", "applies": "any", "test_code": "tests/t1.py"}]}
        sb.commit("catalog.json", json.dumps(cat, indent=2) + "\n", "add catalog")
        harness_rev = sb.git("rev-parse", "HEAD")

        plan_cfg = {
            "catalog": "catalog.json",
            "layer": "core",
            "harness_commit": harness_rev,
            "arms": [
                {"arm": "arm-a", "axes": {"variant": "a"}},
                {"arm": "arm-b", "axes": {"variant": "b"}},
            ],
            "flaky": ["arm-b:it.nb"],
        }
        sb.set_cell("b1", type="verify", run={"kind": "functional", "plan": plan_cfg})
        p1 = sb.ok("verify", "plan", "b1")
        by_arm = {r["arm"]: r for r in p1["items"]}
        self.assertEqual(by_arm["arm-a"]["disposition"], "run")
        self.assertEqual(by_arm["arm-b"]["disposition"], "flaky-run")

        out1 = sb.tmp / "multi_out1"
        for arm in ("arm-a", "arm-b"):
            (out1 / arm).mkdir(parents=True)
            sb.write(out1 / arm / "items.json", {"items": [{"item": "it.nb", "result": "PASS"}]})
        c1 = sb.ok("verify", "close", "b1", "--out", str(out1), "--ref", "runs/m1.md")
        self.assertEqual(c1["result"], "PASS")

        # Same source commit: arm-a reused (no items.json needed for arm-a on close!), arm-b flaky-run
        p2 = sb.ok("verify", "plan", "b1")
        by_arm2 = {r["arm"]: r for r in p2["items"]}
        self.assertEqual(by_arm2["arm-a"]["disposition"], "reused")
        self.assertEqual(by_arm2["arm-b"]["disposition"], "flaky-run")
        out2 = sb.tmp / "multi_out2"
        (out2 / "arm-b").mkdir(parents=True)
        sb.write(out2 / "arm-b" / "items.json", {"items": [{"item": "it.nb", "result": "PASS"}]})
        c2 = sb.ok("verify", "close", "b1", "--out", str(out2), "--ref", "runs/m2.md")
        self.assertEqual(c2["result"], "PASS")

        # Move source_commit forward while harness_commit stays pinned: no coverage/deps/deps_root -> no-change-basis
        sb.commit("src/mod.py", "X = 2\n", "change src")
        p3 = sb.ok("verify", "plan", "b1")
        by_arm3 = {r["arm"]: r for r in p3["items"]}
        self.assertEqual(by_arm3["arm-a"]["disposition"], "run")
        self.assertEqual(by_arm3["arm-a"]["why"], ["no-change-basis"])
        self.assertEqual(p3["harness_commit"], harness_rev)
        self.assertNotEqual(p3["source_commit"], harness_rev)

        # Updating harness_commit after modifying test_code changes item_key_sha256 -> no-prior-result
        sb.commit("tests/t1.py", "assert 2\n", "change test code")
        p4 = sb.ok("verify", "plan", "b1", "--harness-commit", "HEAD")
        by_arm4 = {r["arm"]: r for r in p4["items"]}
        self.assertEqual(by_arm4["arm-a"]["why"], ["no-prior-result"])

    def test_diff_deleted_double_dash_line_does_not_clobber_header(self):
        sb = Sandbox(self)
        sb.commit("a/query.sql", "-- header comment\nSELECT 1;\nSELECT 2;\nSELECT 3;\n", "add sql")
        cat = {"items": [{"id": "item.sql", "layer": "core", "applies": "any"}]}
        sb.commit("catalog.json", json.dumps(cat, indent=2) + "\n", "add catalog")
        plan_cfg = {
            "catalog": "catalog.json",
            "layer": "core",
            "deps_root": "a",
            "arms": [{"arm": "arm1", "axes": {}}],
        }
        sb.set_cell("b1", type="verify", run={"kind": "functional", "plan": plan_cfg})
        sb.ok("verify", "plan", "b1")

        out1 = sb.tmp / "out_sql1"
        out1.mkdir()
        sb.write(out1 / "items.json", {"items": [{"item": "item.sql", "result": "PASS"}]})
        sb.write(out1 / "coverage.json", {
            "items": {"item.sql": {"status": "complete", "files": {"a/query.sql": [4]}}}
        })
        sb.ok("verify", "close", "b1", "--out", str(out1), "--ref", "runs/sql1.md")

        sb.git("config", "diff.noprefix", "true")
        sb.commit("a/query.sql", "SELECT 1;\nSELECT 2;\nSELECT 4;\n", "delete -- line and edit covered line 4")
        p2 = sb.ok("verify", "plan", "b1")
        self.assertFalse(p2["reused_all"])
        self.assertEqual(p2["items"][0]["disposition"], "run")
        self.assertEqual(p2["items"][0]["why"], ["covered-line: a/query.sql:4"])


class VerifyIntegrationTests(unittest.TestCase):
    """index rebuild, history, receipts import + manifest, and gate run integration."""

    def setup_repo(self) -> Sandbox:
        sb = Sandbox(self)
        sb.commit("src/core.py", "VAL = 1\n", "add core")
        cat = {"items": [{"id": "it.one", "layer": "core", "applies": "any", "deps": ["src/core.py"]}]}
        sb.commit("catalog.json", json.dumps(cat, indent=2) + "\n", "add catalog")
        return sb

    def test_receipts_import_manifest_index_rebuild_and_history(self):
        sb = self.setup_repo()
        plan_cfg = {
            "catalog": "catalog.json", "layer": "core", "deps_root": "src",
            "arms": [{"arm": "a", "axes": {"runner": "v2"}}],
        }
        sb.set_cell("b1", type="verify", run={"kind": "functional", "plan": plan_cfg})

        seed_out = sb.tmp / "seed_out"
        seed_out.mkdir()
        items_path = seed_out / "items.json"
        sb.write(items_path, {"items": [{"item": "it.one", "result": "PASS"}]})
        manifest = sb.tmp / "MANIFEST.sha256"
        manifest.write_text(f"{pm.file_sha256(items_path)}  items.json\n", encoding="utf-8")

        imp = sb.ok("receipts", "import", "b1", "--out", str(seed_out), "--ref", "runs/seed.md",
                    "--manifest", str(manifest), "--manifest-root", str(seed_out))
        self.assertTrue(imp["imported"])
        self.assertEqual(imp["result"], "PASS")

        # Tampered manifest is refused
        manifest.write_text("0" * 64 + "  items.json\n", encoding="utf-8")
        bad = sb.no("receipts", "import", "b1", "--out", str(seed_out), "--ref", "runs/seed2.md",
                    "--manifest", str(manifest), "--manifest-root", str(seed_out))
        self.assertEqual(bad["refused"], "manifest-mismatch")

        # Subsequent verify plan reuses imported seed result via Tier 2 deps!
        p1 = sb.ok("verify", "plan", "b1")
        self.assertTrue(p1["reused_all"])
        self.assertEqual(p1["items"][0]["disposition"], "reused")

        # Delete index, history auto-rebuilds and filters by axis and cell
        idx = sb.inst / "receipts-index.jsonl"
        self.assertTrue(idx.is_file())
        idx.unlink()
        hist = sb.ok("history", "--item", "it.one", "--axis", "runner=v2", "--cell", "b1")
        self.assertEqual(hist["count"], 1)
        self.assertTrue(hist["entries"][0]["imported"])
        self.assertTrue(idx.is_file())

        rebuilt = sb.ok("index", "rebuild")
        self.assertEqual(rebuilt["entries"], 1)

    def test_gate_run_local_verify_cmd_and_external_verify_cell(self):
        sb = self.setup_repo()
        counter = sb.tmp / "run_count.txt"
        runner_script = sb.tmp / "local_runner.py"
        runner_script.write_text(
            "import json, os\n"
            "from pathlib import Path\n"
            f"cnt = Path({str(counter)!r})\n"
            "cnt.write_text(str(int(cnt.read_text()) + 1 if cnt.exists() else 1))\n"
            "out = Path(os.environ['PM_VERIFY_OUT'])\n"
            "plan = json.loads(Path(os.environ['PM_VERIFY_PLAN']).read_text())\n"
            "to_run = [r['item'] for r in plan['items'] if r['disposition'] in ('run', 'flaky-run')]\n"
            "(out / 'items.json').write_text(json.dumps({'items': [{'item': i, 'result': 'PASS'} for i in to_run]}))\n",
            encoding="utf-8",
        )
        plan_cfg = {"catalog": "catalog.json", "layer": "core", "deps_root": "src",
                    "arms": [{"arm": "a", "axes": {}}]}
        sb.set_group("g-b", [])
        sb.set_cell("b1", type="verify", run={"kind": "functional",
                                              "cmd": f"{sys.executable} -B {runner_script}",
                                              "plan": plan_cfg})
        sb.finish("b1")

        # First gate run executes local runner once and passes even with empty group.checks
        g1 = sb.ok("gate", "run", "g-b")
        self.assertEqual(g1["state"], "passed")
        self.assertEqual(counter.read_text(), "1")
        self.assertEqual(sb.cell("b1")["state"], "closed")
        sb.assert_lint()

        # Reopen gate and run again with unchanged code -> reused-all skips local runner!
        sb.ok("gate", "reopen", "g-b", "--reason", "recheck")
        g2 = sb.ok("gate", "run", "g-b")
        self.assertEqual(g2["state"], "passed")
        self.assertEqual(counter.read_text(), "1")
        self.assertEqual(g2["checks"][0]["reason"], "reused-all")
        sb.assert_lint()

        # External runner cell (no run.cmd): missing receipt keeps gate pending, standing receipt passes
        sb.ok("gate", "reopen", "g-b", "--reason", "switch external")
        sb.set_cell("b1", type="verify", run={"kind": "functional", "plan": plan_cfg})
        sb.commit("src/core.py", "VAL = 2\n", "move head so old receipt does not match")
        pending = sb.no("gate", "run", "g-b")
        self.assertEqual(pending["refused"], "gate-pending")
        self.assertEqual(pending["checks"][0]["reason"], "no-verify-receipt")

        sb.ok("verify", "plan", "b1")
        ext_out = sb.tmp / "ext_out"
        ext_out.mkdir()
        sb.write(ext_out / "items.json", {"items": [{"item": "it.one", "result": "PASS"}]})
        sb.ok("verify", "close", "b1", "--out", str(ext_out), "--ref", "runs/ext.md")
        g3 = sb.ok("gate", "run", "g-b")
        self.assertEqual(g3["state"], "passed")
        sb.assert_lint()


class AgyHookTests(unittest.TestCase):
    """Antigravity CLI stop-hook contract and init --harness agy|all."""

    def test_agy_stop_hook_contract(self):
        sb = Sandbox(self)
        # Non-NO_TOOL_CALL termination does not bind session and emits {}
        code, data = sb.pm("stop-hook", "--harness", "agy",
                           stdin=json.dumps({"conversationId": "c1", "terminationReason": "USER_CANCELED"}))
        self.assertEqual((code, data), (0, {}))
        self.assertIsNone(sb.monitor()["session"])

        # fullyIdle: false treated as background work -> {}
        code, data = sb.pm("stop-hook", "--harness", "agy",
                           stdin=json.dumps({"conversationId": "c1", "terminationReason": "NO_TOOL_CALL",
                                             "fullyIdle": False}))
        self.assertEqual((code, data), (0, {}))
        self.assertEqual(sb.monitor()["session"], "c1")

        # Idle with actionable work -> continue
        code, data = sb.pm("stop-hook", "--harness", "agy",
                           stdin=json.dumps({"conversationId": "c1", "terminationReason": "NO_TOOL_CALL",
                                             "fullyIdle": True}))
        self.assertEqual(code, 0)
        self.assertEqual(data["decision"], "continue")
        self.assertIn("phase start", data["reason"])

        # Other conversationId -> {}
        code, data = sb.pm("stop-hook", "--harness", "agy",
                           stdin=json.dumps({"conversationId": "c2", "terminationReason": "NO_TOOL_CALL"}))
        self.assertEqual((code, data), (0, {}))

        # No ACTIVE -> {}
        (sb.base / "ACTIVE").unlink()
        code, data = sb.pm("stop-hook", "--harness", "agy",
                           stdin=json.dumps({"conversationId": "c1"}))
        self.assertEqual((code, data), (0, {}))

    def test_init_agy_both_and_all(self):
        project = Path(tempfile.mkdtemp(prefix="pm-init-agy-"))
        self.addCleanup(shutil.rmtree, project, ignore_errors=True)
        env = {k: v for k, v in os.environ.items() if not k.startswith("PM_")}
        env["PM_PROJECT_ROOT"] = str(project)
        # both keeps claude+codex only
        res_both = subprocess.run([sys.executable, "-B", str(SCRIPT), "init", "--harness", "both"],
                                  capture_output=True, text=True, env=env, check=True)
        both_data = json.loads(res_both.stdout)
        self.assertEqual([h["harness"] for h in both_data["hooks"]], ["claude", "codex"])

        # all creates claude, codex, and agy (.agents/hooks.json)
        res_all = subprocess.run([sys.executable, "-B", str(SCRIPT), "init", "--harness", "all", "--apply"],
                                 capture_output=True, text=True, env=env, check=True)
        all_data = json.loads(res_all.stdout)
        self.assertEqual([h["harness"] for h in all_data["hooks"]], ["claude", "codex", "agy"])
        agy_file = project / ".agents" / "hooks.json"
        self.assertTrue(agy_file.is_file())
        agy_cfg = json.loads(agy_file.read_text(encoding="utf-8"))
        self.assertIn("progress-monitor", agy_cfg)
        stop_entry = agy_cfg["progress-monitor"]["Stop"][0]
        self.assertEqual(stop_entry["type"], "command")
        self.assertIn("stop-hook --harness agy", stop_entry["command"])
        pre_group = agy_cfg["progress-monitor"]["PreToolUse"][0]
        self.assertEqual(pre_group["matcher"], "*")
        self.assertIn("pre-tool-hook --harness agy", pre_group["hooks"][0]["command"])
        claude_cfg = json.loads((project / ".claude" / "settings.local.json").read_text(encoding="utf-8"))
        self.assertIn("pre-tool-hook --harness claude", claude_cfg["hooks"]["PreToolUse"][0]["hooks"][0]["command"])
        codex_cfg = json.loads((project / ".codex" / "hooks.json").read_text(encoding="utf-8"))
        self.assertIn("pre-tool-hook --harness codex", codex_cfg["hooks"]["PreToolUse"][0]["hooks"][0]["command"])


class MultiCampaignTests(unittest.TestCase):
    """Multi-line ACTIVE, --instance, target exclusivity, 1:1 sessions, handover, resources, coord, pre-tool-hook."""

    def add_campaign(self, sb: Sandbox, name: str, target_rel: str, *, git_init: bool = True,
                     extra_target: dict | None = None, owns: list[str] | None = None) -> Path:
        target_dir = sb.tmp / target_rel
        if not target_dir.exists():
            target_dir.mkdir(parents=True)
            if git_init:
                sb.git("init", "-q", ".", cwd=target_dir)
                sb.commit("alpha/state.txt", "alpha-ok\n", "init", cwd=target_dir)
                sb.commit("beta/state.txt", "beta-ok\n", "init", cwd=target_dir)
            else:
                (target_dir / "alpha").mkdir(parents=True, exist_ok=True)
                (target_dir / "alpha" / "state.txt").write_text("alpha-ok\n", encoding="utf-8")
        inst = sb.base / name
        shutil.copytree(sb.inst, inst)
        for sub in ("gates", "receipts", "logs"):
            shutil.rmtree(inst / sub, ignore_errors=True)
        for fname in ("monitor.json", "watch.json", "watch-outbox.json", "activation.json"):
            (inst / fname).unlink(missing_ok=True)
        (inst / "journey.jsonl").write_text("", encoding="utf-8")
        decl = sb.read(inst / "campaign.json")
        decl["id"] = name
        decl["target"] = {"root": target_rel, "env_probe": [], **(extra_target or {})}
        if owns is not None:
            decl["owns"] = owns
        sb.write(inst / "campaign.json", decl)
        return inst

    def test_parallel_active_instance_selection_and_env_injection(self):
        sb = Sandbox(self)
        self.add_campaign(sb, "camp-b", "target-b")
        sb.ok("--instance", "camp-b", "open")
        lines = (sb.base / "ACTIVE").read_text(encoding="utf-8").splitlines()
        self.assertEqual(lines, ["camp", "camp-b"])

        # Ambiguous without --instance or PM_INSTANCE -> exit 2
        err = sb.no("status", code=2)
        self.assertIn("--instance", err["error"])

        # Explicit --instance and PM_INSTANCE select cleanly
        self.assertEqual(sb.ok("--instance", "camp", "status")["campaign"], "camp")
        self.assertEqual(sb.ok("--instance", "camp-b", "status")["campaign"], "camp-b")
        old_env = os.environ.get("PM_INSTANCE")
        os.environ["PM_INSTANCE"] = "camp-b"
        try:
            self.assertEqual(sb.ok("status")["campaign"], "camp-b")
        finally:
            if old_env is None:
                os.environ.pop("PM_INSTANCE", None)
            else:
                os.environ["PM_INSTANCE"] = old_env

        # status --all lists both
        summary = sb.ok("status", "--all")
        self.assertEqual(summary["active"], ["camp", "camp-b"])
        self.assertEqual(set(summary["campaigns"]), {"camp", "camp-b"})

        # PM_INSTANCE and PM_CAMPAIGNS_DIR are injected into phase proof.check
        proof_path = sb.base / "camp-b" / "cells" / "a1" / "phases" / "prepare.status.json"
        pdata = sb.read(proof_path)
        pdata["proof"] = {
            "check": 'printf "%s|%s" "$PM_INSTANCE" "$PM_CAMPAIGNS_DIR"',
            "expect": f"camp-b|{sb.base}",
            "ok": False,
            "source": None,
        }
        sb.write(proof_path, pdata)
        sb.ok("--instance", "camp-b", "phase", "start", "a1", "prepare")
        sb.ok("--instance", "camp-b", "phase", "close", "a1", "prepare")

        # pause/resume/close isolate ACTIVE lines
        sb.ok("--instance", "camp-b", "pause", "--reason", "hold b")
        self.assertEqual((sb.base / "ACTIVE").read_text(encoding="utf-8").splitlines(), ["camp"])
        sb.ok("resume", "camp-b", "--reason", "back to b")
        self.assertEqual((sb.base / "ACTIVE").read_text(encoding="utf-8").splitlines(), ["camp", "camp-b"])
        self.assertEqual(sb.no("--instance", "camp-b", "close")["refused"], "final-not-passed")
        closed = sb.ok("--instance", "camp-b", "close", "--reason", "done early")
        self.assertEqual(closed["closed"], "camp-b")
        self.assertEqual((sb.base / "ACTIVE").read_text(encoding="utf-8").splitlines(), ["camp"])

    def test_target_exclusivity_same_repo_dot_and_projects(self):
        sb = Sandbox(self)
        # Same target repo -> refused
        self.add_campaign(sb, "camp-dup", "target")
        refused = sb.no("--instance", "camp-dup", "open")
        self.assertEqual((refused["refused"], refused["active_campaign"]), ("target-already-active", "camp"))

        # target.root == "." without projects/owns -> exclusive
        self.add_campaign(sb, "camp-dot-1", ".", git_init=False)
        self.add_campaign(sb, "camp-dot-2", ".", git_init=False)
        sb.ok("--instance", "camp-dot-1", "open")
        dot_refused = sb.no("--instance", "camp-dot-2", "open")
        self.assertEqual((dot_refused["refused"], dot_refused["active_campaign"]),
                         ("target-already-active", "camp-dot-1"))
        sb.ok("--instance", "camp-dot-1", "close", "--reason", "cleanup")

        # target.root == "." with disjoint target.projects -> allowed in parallel
        proj_a = sb.tmp / "repack_target" / "proj-a"
        proj_b = sb.tmp / "repack_target" / "proj-b"
        proj_a.mkdir(parents=True)
        proj_b.mkdir(parents=True)
        self.add_campaign(sb, "camp-pa", ".", git_init=False, extra_target={"projects": ["repack_target/proj-a"]})
        self.add_campaign(sb, "camp-pb", ".", git_init=False, extra_target={"projects": ["repack_target/proj-b"]})
        self.add_campaign(sb, "camp-pa2", ".", git_init=False, extra_target={"projects": ["repack_target/proj-a"]})
        sb.ok("--instance", "camp-pa", "open")
        sb.ok("--instance", "camp-pb", "open")
        overlap = sb.no("--instance", "camp-pa2", "open")
        self.assertEqual((overlap["refused"], overlap["active_campaign"]), ("target-already-active", "camp-pa"))

    def test_session_1to1_handover_paths_and_fencing(self):
        sb = Sandbox(self)
        self.add_campaign(sb, "camp-b", "target-b")
        sb.ok("--instance", "camp-b", "open", "--harness", "codex", "--session", "codex-b")

        # 1:1 invariant
        sb.ok("session", "bind", "--instance", "camp", "--harness", "claude", "--session", "claude-a")
        # Idempotent rebind allowed
        sb.ok("session", "bind", "--instance", "camp", "--harness", "claude", "--session", "claude-a")
        # Same session on another campaign -> refused
        self.assertEqual(
            sb.no("session", "bind", "--instance", "camp-b", "--harness", "claude", "--session", "claude-a")["refused"],
            "session-already-bound",
        )
        # Different session on already bound campaign -> refused
        self.assertEqual(
            sb.no("session", "bind", "--instance", "camp", "--harness", "agy", "--session", "agy-new")["refused"],
            "campaign-already-bound",
        )

        # Missing --ref -> handover-approval-required
        self.assertEqual(
            sb.no("session", "handover", "--instance", "camp", "--harness", "agy", "--session", "agy-1")["refused"],
            "handover-approval-required",
        )

        # Path A (dead / no live pid): immediate handover, fencing_token increments
        ho_a = sb.ok("session", "handover", "--instance", "camp", "--harness", "agy", "--session", "agy-1",
                     "--ref", "user-approved-a")
        self.assertEqual((ho_a["outcome"], ho_a["fencing_token"]), ("handed-over", 2))
        self.assertEqual(len(sb.events("session-handover")), 1)

        # Fenced old session blocked on CLI write and pre-tool-hook
        old_sess = os.environ.get("PM_SESSION")
        os.environ["PM_SESSION"] = "claude-a"
        try:
            self.assertEqual(sb.no("--instance", "camp", "phase", "start", "a1", "prepare")["refused"],
                             "session-fenced")
        finally:
            if old_sess is None:
                os.environ.pop("PM_SESSION", None)
            else:
                os.environ["PM_SESSION"] = old_sess

        code, pre_deny = sb.pm("pre-tool-hook", "--harness", "claude",
                               stdin=json.dumps({"session_id": "claude-a", "tool_name": "Bash",
                                                 "tool_input": {"command": "echo hi"}}))
        self.assertEqual(code, 0)
        self.assertEqual(pre_deny["hookSpecificOutput"]["permissionDecision"], "deny")
        self.assertIn("session-fenced", pre_deny["hookSpecificOutput"]["permissionDecisionReason"])

        # Path B (live old session): request -> outbox/hook notice -> yield -> complete
        live = subprocess.Popen(["sleep", "60"])
        self.addCleanup(live.wait)
        self.addCleanup(live.kill)
        sb.ok("session", "bind", "--instance", "camp", "--harness", "agy", "--session", "agy-1",
              "--pid", str(live.pid))
        ho_req = sb.ok("session", "handover", "--instance", "camp", "--harness", "claude", "--session", "claude-2",
                       "--ref", "user-approved-b")
        self.assertEqual(ho_req["outcome"], "handover-requested")
        self.assertTrue((sb.inst / "watch-outbox.json").is_file())
        # Complete before yield is refused
        self.assertEqual(
            sb.no("session", "handover", "complete", "--instance", "camp", "--harness", "claude",
                  "--session", "claude-2", "--ref", "user-approved-b")["refused"],
            "handover-waiting-yield",
        )
        # Old session stop-hook instructs yield (not next cell)
        code, stop_msg = sb.pm("stop-hook", "--harness", "agy",
                               stdin=json.dumps({"conversationId": "agy-1", "terminationReason": "NO_TOOL_CALL"}))
        self.assertEqual(code, 0)
        self.assertIn("session yield", stop_msg["reason"])
        # Old session pre-tool-hook denies regular tool, allows session yield
        _, deny_work = sb.pm("pre-tool-hook", "--harness", "agy",
                             stdin=json.dumps({"conversationId": "agy-1", "tool_name": "run_command",
                                               "tool_input": {"CommandLine": "echo work"}}))
        self.assertEqual(deny_work["decision"], "deny")
        _, allow_yield = sb.pm("pre-tool-hook", "--harness", "agy",
                               stdin=json.dumps({"conversationId": "agy-1", "tool_name": "run_command",
                                                 "tool_input": {"CommandLine": "pm.py session yield --harness agy"}}))
        self.assertEqual(allow_yield["decision"], "allow")

        sb.ok("session", "yield", "--instance", "camp", "--harness", "agy", "--session", "agy-1")
        ho_done = sb.ok("session", "handover", "complete", "--instance", "camp", "--harness", "claude",
                        "--session", "claude-2", "--ref", "user-approved-b")
        self.assertEqual((ho_done["outcome"], ho_done["fencing_token"]), ("handed-over", 3))

    def test_resources_ttl_safety_priority_queue_coord_and_concurrency(self):
        sb = Sandbox(self)
        self.add_campaign(sb, "camp-b", "target-b")
        self.add_campaign(sb, "camp-c", "target-c")
        sb.ok("--instance", "camp-b", "open")
        sb.ok("--instance", "camp-c", "open")

        live = subprocess.Popen(["sleep", "60"])
        self.addCleanup(live.wait)
        self.addCleanup(live.kill)

        t0 = datetime(2026, 5, 1, 0, 0, 0, tzinfo=timezone.utc)
        old_now = os.environ.get("PM_NOW")
        try:
            os.environ["PM_NOW"] = t0.isoformat()
            leased = sb.ok("resource", "lease", "gpu-worker", "--instance", "camp", "--cell", "a1",
                           "--ttl-seconds", "60", "--pid", str(live.pid))
            self.assertEqual(leased["outcome"], "leased")
            # Heartbeat by holder succeeds, non-holder refused
            self.assertEqual(sb.ok("resource", "heartbeat", "gpu-worker", "--instance", "camp",
                                   "--ttl-seconds", "60")["outcome"], "renewed")
            self.assertEqual(sb.no("resource", "heartbeat", "gpu-worker", "--instance", "camp-b")["refused"],
                             "not-resource-holder")
            # Busy -> queued with priority ordering
            b_busy = sb.no("resource", "lease", "gpu-worker", "--instance", "camp-b", "--cell", "a1", "--priority", "1")
            c_busy = sb.no("resource", "lease", "gpu-worker", "--instance", "camp-c", "--cell", "a1", "--priority", "5")
            self.assertEqual((b_busy["refused"], b_busy["queue_pos"]), ("resource-busy", 1))
            self.assertEqual((c_busy["refused"], c_busy["queue_pos"]), ("resource-busy", 1))

            # Expired + live holder -> refused (no unsafe auto-reclaim)
            os.environ["PM_NOW"] = (t0 + timedelta(seconds=120)).isoformat()
            exp_live = sb.no("resource", "lease", "gpu-worker", "--instance", "camp-c", "--cell", "a1")
            self.assertEqual(exp_live["refused"], "resource-expired-but-live")

            # Kill holder -> expired + dead -> safe reclaim!
            live.kill()
            live.wait()
            reclaimed = sb.ok("resource", "lease", "gpu-worker", "--instance", "camp-c", "--cell", "a1",
                              "--ttl-seconds", "60")
            self.assertEqual(reclaimed["outcome"], "reclaimed-and-leased")
            self.assertEqual(reclaimed["reclaimed_from"]["campaign"], "camp")

            # Yield records coord decision & releases
            yd = sb.ok("resource", "yield", "gpu-worker", "--instance", "camp-c",
                       "--to", "camp-b", "--reason", "urgent")
            self.assertEqual(yd["outcome"], "yielded")
            dec_id = yd["decision"]["id"]
            sb.ok("coord", "ack", dec_id, "--instance", "camp-b")
            listed = sb.ok("coord", "list", "--campaign", "camp-b", "--kind", "yield")["decisions"]
            self.assertEqual(len(listed), 1)
            self.assertEqual(listed[0]["acks"][0]["campaign"], "camp-b")
        finally:
            if old_now is None:
                os.environ.pop("PM_NOW", None)
            else:
                os.environ["PM_NOW"] = old_now

        # Multi-process concurrency: 6 processes race for one resource -> exactly 1 wins
        procs = []
        for idx, inst in enumerate(("camp", "camp-b", "camp-c", "camp", "camp-b", "camp-c")):
            if idx >= 3:
                self.add_campaign(sb, f"camp-r{idx}", f"target-r{idx}")
                sb.ok("--instance", f"camp-r{idx}", "open")
                inst = f"camp-r{idx}"
            procs.append(subprocess.Popen(
                [sys.executable, "-B", str(SCRIPT), "--campaigns", str(sb.base),
                 "resource", "lease", "race-res", "--instance", inst, "--cell", "a1", "--ttl-seconds", "60"],
                stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
            ))
        results = [(p.wait(), json.loads(p.communicate()[0])) for p in procs]
        winners = [data for code, data in results if code == 0]
        losers = [data for code, data in results if code == 1]
        self.assertEqual(len(winners), 1)
        self.assertEqual(len(losers), 5)
        self.assertTrue(all(d["refused"] == "resource-busy" for d in losers))

    def test_pre_tool_hook_skill_and_mcp_isolation_all_harnesses(self):
        sb = Sandbox(self)
        self.add_campaign(sb, "camp-b", "target-b")
        sb.ok("--instance", "camp-b", "open")
        (sb.tmp / "skill-activation.yaml").write_text(
            "schema_version: 1\n"
            "skills:\n"
            "  code-review: off\n"
            "  anti-code-slop: off\n"
            "  deepeval-pack: off\n"
            "mcp:\n"
            "  deepeval-pack:\n"
            "    server: deepeval\n",
            encoding="utf-8",
        )
        # camp: manifest format {code-review, anti-code-slop}; camp-b: legacy open format {anti-code-slop, deepeval-pack}
        sb.write(sb.inst / "activation.json", {
            "mode": "manifest", "state": "open", "requested": ["code-review", "anti-code-slop"],
            "manifest": {"code-review": {"entrypoint": "skills/code-review/SKILL.md"}},
        })
        sb.write(sb.base / "camp-b" / "activation.json", {
            "state": "open", "requested": ["anti-code-slop", "deepeval-pack"],
        })

        # Unbound session denied for optional skill & MCP, allowed for base skill
        _, u_deny = sb.pm("pre-tool-hook", "--harness", "claude", stdin=json.dumps({
            "session_id": "unbound-1", "tool_name": "Read", "tool_input": {"file_path": "skills/code-review/SKILL.md"}
        }))
        self.assertEqual(u_deny["hookSpecificOutput"]["permissionDecision"], "deny")
        _, u_base = sb.pm("pre-tool-hook", "--harness", "claude", stdin=json.dumps({
            "session_id": "unbound-1", "tool_name": "Read",
            "tool_input": {"file_path": "skills/progress-monitor/SKILL.md"}
        }))
        self.assertIsNone(u_base)

        # Same-session immediate activation without restart
        sb.ok("session", "bind", "--instance", "camp", "--harness", "claude", "--session", "unbound-1")
        _, now_ok = sb.pm("pre-tool-hook", "--harness", "claude", stdin=json.dumps({
            "session_id": "unbound-1", "tool_name": "Read", "tool_input": {"file_path": "skills/code-review/SKILL.md"}
        }))
        self.assertIsNone(now_ok)
        # camp still denied deepeval MCP
        _, deny_mcp = sb.pm("pre-tool-hook", "--harness", "claude", stdin=json.dumps({
            "session_id": "unbound-1", "tool_name": "mcp__deepeval__run_eval", "tool_input": {}
        }))
        self.assertEqual(deny_mcp["hookSpecificOutput"]["permissionDecision"], "deny")

        # camp-b bound to agy: allowed deepeval MCP, denied code-review
        sb.ok("session", "bind", "--instance", "camp-b", "--harness", "agy", "--session", "agy-b")
        _, agy_ok = sb.pm("pre-tool-hook", "--harness", "agy", stdin=json.dumps({
            "conversationId": "agy-b", "stepType": "CORTEX_STEP_TYPE_MCP_TOOL",
            "tool_input": {"ServerName": "deepeval", "ToolName": "eval"}
        }))
        self.assertEqual(agy_ok["decision"], "allow")
        _, agy_deny = sb.pm("pre-tool-hook", "--harness", "agy", stdin=json.dumps({
            "conversationId": "agy-b", "tool_name": "read_file",
            "tool_input": {"Path": "/repo/skills/code-review/SKILL.md"}
        }))
        self.assertEqual(agy_deny["decision"], "deny")
        # agy delegate inherits camp-b, other unbound agy session denied
        sb.ok("session", "bind-delegate", "--instance", "camp-b", "--harness", "agy", "--session", "agy-child")
        self.assertIn("no wildcards", sb.no("session", "bind-delegate", "--instance", "camp-b",
                                            "--harness", "agy", "--session", "*", code=2)["error"])
        _, child_ok = sb.pm("pre-tool-hook", "--harness", "agy", stdin=json.dumps({
            "conversationId": "agy-child", "tool_name": "call_mcp_tool",
            "tool_input": {"ServerName": "deepeval", "ToolName": "eval"}
        }))
        self.assertEqual(child_ok["decision"], "allow")
        _, other_agy = sb.pm("pre-tool-hook", "--harness", "agy", stdin=json.dumps({
            "conversationId": "agy-stranger", "tool_name": "call_mcp_tool",
            "tool_input": {"ServerName": "deepeval", "ToolName": "eval"}
        }))
        self.assertEqual(other_agy["decision"], "deny")

        # Codex subagent inherits parent via session_meta.parent_thread_id
        self.add_campaign(sb, "camp-c", "target-c")
        sb.ok("--instance", "camp-c", "open", "--harness", "codex", "--session", "codex-parent")
        sb.write(sb.base / "camp-c" / "activation.json", {"mode": "manifest", "state": "open", "requested": ["code-review"]})
        child_rollout = sb.tmp / "rollout-codex-child.jsonl"
        child_rollout.write_text(json.dumps({
            "type": "session_meta",
            "payload": {"id": "codex-child", "parent_thread_id": "codex-parent"},
        }) + "\n", encoding="utf-8")
        _, codex_sub_ok = sb.pm("pre-tool-hook", "--harness", "codex", stdin=json.dumps({
            "session_id": "codex-child", "transcript_path": str(child_rollout),
            "tool_name": "Skill", "tool_input": {"skill": "code-review"},
        }))
        self.assertIsNone(codex_sub_ok)
        _, codex_sub_deny = sb.pm("pre-tool-hook", "--harness", "codex", stdin=json.dumps({
            "session_id": "codex-child", "transcript_path": str(child_rollout),
            "tool_name": "Skill", "tool_input": {"skill": "deepeval-pack"},
        }))
        self.assertEqual(codex_sub_deny["hookSpecificOutput"]["permissionDecision"], "deny")

    def test_stop_hook_unopened_guard_and_multi_active_routing(self):
        # Unopened campaign must not block Stop (fixes v1.5.0 HITL skill-selection deadlock)
        unopened = Sandbox(self, opened=False)
        self.assertIsNone(unopened.hook("s1", "claude"))

        # Two active campaigns route strictly 1:1 with zero cross-interference
        sb = Sandbox(self)
        self.add_campaign(sb, "camp-b", "target-b")
        sb.ok("--instance", "camp-b", "open", "--harness", "codex", "--session", "s-b")
        sb.ok("session", "bind", "--instance", "camp", "--harness", "claude", "--session", "s-a")
        out_a = sb.hook("s-a", "claude")
        self.assertIn("camp", out_a["hookSpecificOutput"]["additionalContext"])
        self.assertEqual(sb.read(sb.base / "camp-b" / "monitor.json")["total_blocks"], 0)
        out_b = sb.hook("s-b", "codex")
        self.assertIn("camp-b", out_b["reason"])
        # Unbound third session is completely ignored
        self.assertIsNone(sb.hook("s-other", "claude"))

    def test_check_campaign_cross_positive_and_negative(self):
        sb = Sandbox(self)
        self.add_campaign(sb, "camp-b", "target-b")
        sb.ok("--instance", "camp-b", "open", "--harness", "codex", "--session", "s-b")
        sb.ok("session", "bind", "--instance", "camp", "--harness", "claude", "--session", "s-a")
        sb.ok("resource", "lease", "worker-1", "--instance", "camp", "--cell", "a1", "--ttl-seconds", "300")

        # Positive control
        done = subprocess.run([sys.executable, "-B", str(LINT), "--cross", "--campaigns", str(sb.base)],
                              capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stdout)
        self.assertIn("CROSS_LINT OK", done.stdout)
        self.assertEqual(json.loads(done.stdout)["findings"], [])

        # Negative: duplicate session in _sessions.json
        sdata = sb.read(sb.base / "_sessions.json")
        sdata["bindings"]["camp-b"]["harness"] = "claude"
        sdata["bindings"]["camp-b"]["session"] = "s-a"
        sdata["delegates"]["agy:*"] = {"campaign": "camp", "harness": "agy", "session": "*"}
        sb.write(sb.base / "_sessions.json", sdata)
        bad = subprocess.run([sys.executable, "-B", str(LINT), "--cross", "--campaigns", str(sb.base)],
                             capture_output=True, text=True)
        self.assertEqual(bad.returncode, 1, bad.stdout)
        self.assertIn("CROSS_LINT FAIL", bad.stdout)
        rules = {f["rule"] for f in json.loads(bad.stdout)["findings"]}
        self.assertIn("session-duplicate", rules)
        self.assertIn("delegate-invalid", rules)

    def test_r1_3_resource_unit_unknown_state_refuses_reclaim(self):
        import pm_watch

        sb = Sandbox(self)
        self.add_campaign(sb, "camp-b", "target-b")
        sb.ok("--instance", "camp-b", "open")

        t0 = datetime(2026, 5, 2, 0, 0, 0, tzinfo=timezone.utc)
        with mock.patch.dict(os.environ, {"PM_NOW": t0.isoformat()}):
            leased = sb.ok(
                "resource", "lease", "gpu-unit", "--instance", "camp", "--cell", "a1",
                "--ttl-seconds", "60", "--unit", "pm-worker-unknown.service",
            )
            self.assertEqual(leased["outcome"], "leased")

        with mock.patch.dict(os.environ, {"PM_NOW": (t0 + timedelta(seconds=120)).isoformat()}):
            with mock.patch.object(pm_watch, "unit_state", return_value="unknown"):
                refused = sb.no("resource", "lease", "gpu-unit", "--instance", "camp-b", "--cell", "a1")
                self.assertEqual(refused["refused"], "resource-expired-but-live")
            with mock.patch.object(pm_watch, "unit_state", return_value="ended"):
                reclaimed = sb.ok(
                    "resource", "lease", "gpu-unit", "--instance", "camp-b", "--cell", "a1", "--ttl-seconds", "60"
                )
                self.assertEqual(reclaimed["outcome"], "reclaimed-and-leased")
                self.assertEqual(reclaimed["reclaimed_from"]["campaign"], "camp")

    def test_r1_4_fenced_session_rebound_to_other_campaign_allowed(self):
        sb = Sandbox(self)
        self.add_campaign(sb, "camp-b", "target-b")
        sb.ok("--instance", "camp-b", "open")
        (sb.tmp / "skill-activation.yaml").write_text(
            "schema_version: 1\n"
            "skills:\n"
            "  code-review: off\n"
            "  anti-code-slop: off\n",
            encoding="utf-8",
        )
        sb.write(sb.base / "camp-b" / "activation.json", {
            "mode": "manifest", "state": "open", "requested": ["code-review"],
        })

        # Bind claude-a to camp, then hand camp over to agy-1 (fencing claude-a on camp)
        sb.ok("session", "bind", "--instance", "camp", "--harness", "claude", "--session", "claude-a")
        sb.ok("session", "handover", "--instance", "camp", "--harness", "agy", "--session", "agy-1",
              "--ref", "approved-ho")

        # Rebind claude-a legitimately to camp-b
        sb.ok("session", "bind", "--instance", "camp-b", "--harness", "claude", "--session", "claude-a")

        # Hooks resolve to active binding camp-b before fenced camp
        code, allowed = sb.pm("pre-tool-hook", "--harness", "claude", stdin=json.dumps({
            "session_id": "claude-a", "tool_name": "Read", "tool_input": {"file_path": "skills/code-review/SKILL.md"},
        }))
        self.assertEqual((code, allowed), (0, None))
        code, denied_unselected = sb.pm("pre-tool-hook", "--harness", "claude", stdin=json.dumps({
            "session_id": "claude-a", "tool_name": "Read",
            "tool_input": {"file_path": "skills/anti-code-slop/SKILL.md"},
        }))
        self.assertEqual(code, 0)
        self.assertEqual(denied_unselected["hookSpecificOutput"]["permissionDecision"], "deny")
        self.assertNotIn("session-fenced", denied_unselected["hookSpecificOutput"]["permissionDecisionReason"])

        # Direct CLI write to camp remains fenced
        with mock.patch.dict(os.environ, {"PM_SESSION": "claude-a", "PM_HARNESS": "claude"}):
            self.assertEqual(
                sb.no("--instance", "camp", "phase", "start", "a1", "prepare")["refused"],
                "session-fenced",
            )

    def test_r1_5_bind_invalid_or_missing_campaign_does_not_pollute_sessions(self):
        sb = Sandbox(self)
        # Missing instance folder
        missing = sb.no("session", "bind", "--instance", "no-such-camp",
                        "--harness", "claude", "--session", "orphan-1", code=2)
        self.assertIn("missing", missing["error"])
        self.assertFalse((sb.base / "_sessions.json").exists())

        # Malformed campaign.json
        broken = sb.base / "broken-camp"
        broken.mkdir()
        (broken / "campaign.json").write_text("{", encoding="utf-8")
        sb.no("session", "bind", "--instance", "broken-camp",
              "--harness", "claude", "--session", "orphan-2", code=2)
        self.assertFalse((sb.base / "_sessions.json").exists())

        # --cross stays clean
        done = subprocess.run([sys.executable, "-B", str(LINT), "--cross", "--campaigns", str(sb.base)],
                              capture_output=True, text=True)
        self.assertEqual(done.returncode, 0, done.stdout)
        self.assertIn("CROSS_LINT OK", done.stdout)

    def test_agy_pre_tool_use_live_tool_call_payload(self):
        sb = Sandbox(self)
        self.add_campaign(sb, "camp-b", "target-b")
        sb.ok("--instance", "camp-b", "open")
        (sb.tmp / "skill-activation.yaml").write_text(
            "schema_version: 1\n"
            "skills:\n"
            "  code-review: off\n"
            "  deepeval-pack: off\n"
            "mcp:\n"
            "  deepeval-pack:\n"
            "    server: deepeval\n",
            encoding="utf-8",
        )
        sb.write(sb.inst / "activation.json", {
            "mode": "manifest",
            "state": "open",
            "requested": ["code-review"],
            "manifest": {"code-review": {"entrypoint": "skills/code-review/SKILL.md"}},
        })
        sb.write(sb.base / "camp-b" / "activation.json", {
            "mode": "manifest",
            "state": "open",
            "requested": ["deepeval-pack"],
        })

        sb.ok("session", "bind", "--instance", "camp", "--harness", "agy", "--session", "agy-a")
        sb.ok("session", "bind", "--instance", "camp-b", "--harness", "agy", "--session", "agy-b")

        # read_file via live agy toolCall.args.Path: allowed on camp, denied on camp-b
        code, read_ok = sb.pm("pre-tool-hook", "--harness", "agy", stdin=json.dumps({
            "conversationId": "agy-a",
            "toolCall": {
                "id": "tc-read-ok",
                "name": "read_file",
                "args": {"Path": "/repo/skills/code-review/SKILL.md"},
            },
        }))
        self.assertEqual((code, read_ok["decision"]), (0, "allow"))

        code, read_deny = sb.pm("pre-tool-hook", "--harness", "agy", stdin=json.dumps({
            "conversationId": "agy-b",
            "toolCall": {
                "id": "tc-read-deny",
                "name": "read_file",
                "args": {"Path": "/repo/skills/code-review/SKILL.md"},
            },
        }))
        self.assertEqual((code, read_deny["decision"]), (0, "deny"))
        self.assertIn("skills/code-review/", read_deny["reason"])

        # call_mcp_tool via live agy toolCall.args.{ServerName,ToolName}: denied on camp, allowed on camp-b
        code, mcp_deny = sb.pm("pre-tool-hook", "--harness", "agy", stdin=json.dumps({
            "conversationId": "agy-a",
            "toolCall": {
                "id": "tc-mcp-deny",
                "name": "call_mcp_tool",
                "args": {"ServerName": "deepeval", "ToolName": "ping_deepeval"},
            },
        }))
        self.assertEqual((code, mcp_deny["decision"]), (0, "deny"))
        self.assertIn("deepeval", mcp_deny["reason"])

        code, mcp_ok = sb.pm("pre-tool-hook", "--harness", "agy", stdin=json.dumps({
            "conversationId": "agy-b",
            "toolCall": {
                "id": "tc-mcp-ok",
                "name": "call_mcp_tool",
                "args": {"ServerName": "deepeval", "ToolName": "ping_deepeval"},
            },
        }))
        self.assertEqual((code, mcp_ok["decision"]), (0, "allow"))

        # run_command handover yield vs non-yield via live agy toolCall payload
        live = subprocess.Popen(["sleep", "60"])
        self.addCleanup(live.wait)
        self.addCleanup(live.kill)
        sb.ok("session", "bind", "--instance", "camp", "--harness", "agy", "--session", "agy-a",
              "--pid", str(live.pid))
        ho = sb.ok("session", "handover", "--instance", "camp", "--harness", "claude", "--session", "claude-next",
                   "--ref", "approved-agy-live")
        self.assertEqual(ho["outcome"], "handover-requested")

        code, cmd_deny = sb.pm("pre-tool-hook", "--harness", "agy", stdin=json.dumps({
            "conversationId": "agy-a",
            "toolCall": {
                "id": "tc-cmd-work",
                "name": "run_command",
                "args": {"CommandLine": "echo still working"},
            },
        }))
        self.assertEqual((code, cmd_deny["decision"]), (0, "deny"))
        self.assertIn("session yield", cmd_deny["reason"])

        code, cmd_yield = sb.pm("pre-tool-hook", "--harness", "agy", stdin=json.dumps({
            "conversationId": "agy-a",
            "toolCall": {
                "id": "tc-cmd-yield",
                "name": "run_command",
                "args": {"CommandLine": "python3 -B pm.py session yield --harness agy --session agy-a"},
            },
        }))
        self.assertEqual((code, cmd_yield["decision"]), (0, "allow"))


if __name__ == "__main__":
    unittest.main()
