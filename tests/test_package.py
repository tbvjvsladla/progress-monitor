#!/usr/bin/env python3
"""Tests for the distribution side: project root detection, init, hygiene, manifest, install smoke.

Run from the package (skill) folder:
    python3 -B -m unittest discover -s tests -v
"""
from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

PACKAGE = Path(__file__).resolve().parents[1]
SCRIPTS = PACKAGE / "scripts"
SKIP = {".git", "__pycache__", ".cache"}


def run(args: list[str], cwd: Path, env: dict | None = None) -> subprocess.CompletedProcess:
    base = {k: v for k, v in os.environ.items() if not k.startswith("PM_")}
    return subprocess.run(args, cwd=str(cwd), capture_output=True, text=True, env={**base, **(env or {})},
                          timeout=300)


class Installed:
    """A temporary project with the package copied to <root>/<place>/progress-monitor."""

    def __init__(self, case: unittest.TestCase, place: str = ".claude/skills"):
        self.tmp = Path(tempfile.mkdtemp(prefix="pm-pkg-"))
        case.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.root = self.tmp / "project"
        self.skill = self.root / place / "progress-monitor"
        shutil.copytree(PACKAGE, self.skill, ignore=lambda _d, names: {n for n in names if n in SKIP})

    def pm(self, *args: str, cwd: Path | None = None) -> tuple[int, dict]:
        done = run([sys.executable, "-B", str(self.skill / "scripts" / "pm.py"), *args], cwd or self.root)
        return done.returncode, json.loads(done.stdout)


class RootDetection(unittest.TestCase):
    def test_root_for_each_install_place(self):
        for place in (".claude/skills", ".agents/skills", "skills"):
            with self.subTest(place=place):
                inst = Installed(self, place)
                code, out = inst.pm("init", cwd=inst.tmp)
                self.assertEqual(code, 0, out)
                self.assertEqual(Path(out["root"]), inst.root.resolve())
                self.assertEqual(out["campaigns"], "campaigns")

    def test_env_overrides_root(self):
        inst = Installed(self)
        other = inst.tmp / "other"
        other.mkdir()
        done = run([sys.executable, "-B", str(inst.skill / "scripts" / "pm.py"), "init"], inst.root,
                   {"PM_PROJECT_ROOT": str(other)})
        self.assertEqual(Path(json.loads(done.stdout)["root"]), other.resolve())


class Init(unittest.TestCase):
    def test_dry_run_writes_nothing(self):
        inst = Installed(self)
        code, out = inst.pm("init")
        self.assertEqual((code, out["mode"]), (0, "dry-run"))
        self.assertIn("campaigns/README.md", out["created"])
        self.assertIn("campaigns/_template/campaign.json", out["created"])
        self.assertFalse((inst.root / "campaigns").exists())
        self.assertFalse((inst.root / ".claude" / "settings.local.json").exists())

    def test_apply_then_again_keeps_everything(self):
        inst = Installed(self)
        _, first = inst.pm("init", "--apply")
        for rel in first["created"]:
            source = inst.skill / "assets" / rel
            self.assertEqual((inst.root / rel).read_bytes(), source.read_bytes(), rel)
        self.assertEqual({h["state"] for h in first["hooks"]}, {"created"})
        self.assertEqual({h["pre_tool"] for h in first["hooks"]}, {"created"})
        self.assertEqual({h["post_tool"] for h in first["hooks"]}, {"created"})
        (inst.root / "campaigns" / "README.md").write_text("mine\n", encoding="utf-8")
        _, second = inst.pm("init", "--apply")
        self.assertEqual(second["created"], [])
        self.assertEqual(sorted(second["kept"]), sorted(first["created"]))
        self.assertEqual({h["state"] for h in second["hooks"]}, {"present"})
        self.assertEqual({h["pre_tool"] for h in second["hooks"]}, {"present"})
        self.assertEqual({h["post_tool"] for h in second["hooks"]}, {"present"})
        self.assertEqual((inst.root / "campaigns" / "README.md").read_text(encoding="utf-8"), "mine\n")

    def test_existing_hook_file_is_not_modified(self):
        inst = Installed(self)
        settings = inst.root / ".claude" / "settings.local.json"
        settings.parent.mkdir(parents=True, exist_ok=True)
        settings.write_text('{"permissions": {"allow": []}}\n', encoding="utf-8")
        _, out = inst.pm("init", "--apply", "--harness", "claude")
        self.assertEqual(settings.read_text(encoding="utf-8"), '{"permissions": {"allow": []}}\n')
        hook = out["hooks"][0]
        self.assertEqual(hook["state"], "exists-not-modified")
        self.assertEqual(hook["post_tool"], "missing")
        self.assertEqual(hook["pre_tool"], "missing")
        command = hook["snippet"]["hooks"]["Stop"][0]["hooks"][0]["command"]
        self.assertIn("${CLAUDE_PROJECT_DIR}/.claude/skills/progress-monitor/scripts/pm.py", command)
        self.assertTrue(command.endswith("stop-hook --harness claude"))
        pre = hook["snippet"]["hooks"]["PreToolUse"][0]
        self.assertEqual(pre["matcher"], "*")
        self.assertTrue(pre["hooks"][0]["command"].endswith("pre-tool-hook --harness claude"))

    def test_codex_hook_points_at_the_skill(self):
        inst = Installed(self, ".agents/skills")
        _, out = inst.pm("init", "--apply", "--harness", "codex")
        data = json.loads((inst.root / ".codex" / "hooks.json").read_text(encoding="utf-8"))
        command = data["hooks"]["Stop"][0]["hooks"][0]["command"]
        self.assertEqual(command, "python3 -B .agents/skills/progress-monitor/scripts/pm.py stop-hook --harness codex")
        post_cmd = data["hooks"]["PostToolUse"][0]["hooks"][0]["command"]
        self.assertEqual(post_cmd, "python3 -B .agents/skills/progress-monitor/scripts/pm.py post-tool-hook --harness codex")
        pre = data["hooks"]["PreToolUse"][0]
        self.assertEqual(pre["matcher"], "*")
        self.assertEqual(pre["hooks"][0]["command"], "python3 -B .agents/skills/progress-monitor/scripts/pm.py pre-tool-hook --harness codex")
        self.assertEqual([h["harness"] for h in out["hooks"]], ["codex"])
        self.assertEqual(out["hooks"][0]["pre_tool"], "created")

    def test_agy_hook_points_at_the_skill(self):
        inst = Installed(self, ".agents/skills")
        _, out = inst.pm("init", "--apply", "--harness", "agy")
        data = json.loads((inst.root / ".agents" / "hooks.json").read_text(encoding="utf-8"))
        command = data["progress-monitor"]["Stop"][0]["command"]
        self.assertEqual(command, "python3 -B skills/progress-monitor/scripts/pm.py stop-hook --harness agy")
        pre = data["progress-monitor"]["PreToolUse"][0]
        self.assertEqual(pre["matcher"], "*")
        self.assertEqual(pre["hooks"][0]["command"], "python3 -B skills/progress-monitor/scripts/pm.py pre-tool-hook --harness agy")
        self.assertEqual([h["harness"] for h in out["hooks"]], ["agy"])
        self.assertEqual(out["hooks"][0]["pre_tool"], "created")
        self.assertNotIn("post_tool", out["hooks"][0])

    def test_all_harness_lays_three_hooks_while_both_stays_two(self):
        inst_both = Installed(self)
        _, out_both = inst_both.pm("init", "--apply")
        self.assertEqual([h["harness"] for h in out_both["hooks"]], ["claude", "codex"])
        self.assertFalse((inst_both.root / ".agents" / "hooks.json").exists())

        inst_all = Installed(self)
        _, out_all = inst_all.pm("init", "--apply", "--harness", "all")
        self.assertEqual([h["harness"] for h in out_all["hooks"]], ["claude", "codex", "agy"])
        self.assertEqual({h["state"] for h in out_all["hooks"]}, {"created"})
        self.assertEqual({h["pre_tool"] for h in out_all["hooks"]}, {"created"})
        agy_data = json.loads((inst_all.root / ".agents" / "hooks.json").read_text(encoding="utf-8"))
        self.assertEqual(
            agy_data["progress-monitor"]["Stop"][0]["command"],
            "python3 -B ../.claude/skills/progress-monitor/scripts/pm.py stop-hook --harness agy",
        )
        agy_pre = agy_data["progress-monitor"]["PreToolUse"][0]
        self.assertEqual(agy_pre["matcher"], "*")
        self.assertEqual(
            agy_pre["hooks"][0]["command"],
            "python3 -B ../.claude/skills/progress-monitor/scripts/pm.py pre-tool-hook --harness agy",
        )

    def test_existing_stop_only_hook_reports_missing_pre_tool(self):
        inst = Installed(self, ".agents/skills")
        hooks_file = inst.root / ".agents" / "hooks.json"
        hooks_file.parent.mkdir(parents=True, exist_ok=True)
        stop_only = {
            "progress-monitor": {
                "Stop": [{"type": "command", "command": "python3 -B skills/progress-monitor/scripts/pm.py stop-hook --harness agy", "timeout": 30}]
            }
        }
        original = json.dumps(stop_only, indent=2) + "\n"
        hooks_file.write_text(original, encoding="utf-8")
        _, out = inst.pm("init", "--apply", "--harness", "agy")
        self.assertEqual(hooks_file.read_text(encoding="utf-8"), original)
        hook = out["hooks"][0]
        self.assertEqual((hook["state"], hook["pre_tool"]), ("present", "missing"))
        self.assertEqual(hook["snippet"]["progress-monitor"]["PreToolUse"][0]["matcher"], "*")

    def test_laid_template_passes_lint(self):
        inst = Installed(self)
        inst.pm("init", "--apply")
        done = run([sys.executable, "-B", str(inst.skill / "scripts" / "check_campaign.py")], inst.root)
        self.assertEqual(done.returncode, 0, done.stdout)
        out = json.loads(done.stdout)
        self.assertEqual((out["status"], out["mode"], out["target"]), ("PASS", "template", "campaigns/_template"))


def quoted_text(markdown: str) -> list[str]:
    """Every fenced line and inline code span of a document."""
    quoted, prose, fenced = [], [], False
    for line in markdown.splitlines():
        if line.lstrip().startswith("```"):
            fenced = not fenced
        elif fenced:
            quoted.append(line.split("  #")[0])
        else:
            prose.append(line)
    return quoted + re.findall(r"`([^`\n]+)`", "\n".join(prose))


def subcommands(parser: argparse.ArgumentParser) -> dict:
    return next((a.choices for a in parser._actions if isinstance(a, argparse._SubParsersAction)), {})


def all_flags(parser: argparse.ArgumentParser) -> set:
    found = set(parser._option_string_actions)
    for child in subcommands(parser).values():
        found |= all_flags(child)
    return found


def command_words(text: str) -> list[str]:
    text = text.replace("\\|", "|")
    if "pm.py" in text:
        text = text.split("pm.py", 1)[1].lstrip('"')
    text = re.sub(r"<[^>]*>", "<>", text).translate(str.maketrans("[]()", "    "))
    words = text.split()
    return words[1:] if words[:1] in (["pm"], ["PM"]) else words


class DocumentedCommands(unittest.TestCase):
    """A command or flag a reader copies from the skill must exist in the parser."""

    def check(self, parser: argparse.ArgumentParser, words: list[str], where: str, seen: set) -> None:
        path = []
        chain = [parser]
        rest = list(words)
        while rest and subcommands(chain[-1]):
            if rest[0].startswith("--"):          # a global flag and its value
                if len(chain) > 1:
                    break
                self.assertIn(rest[0], parser._option_string_actions, where)
                rest = rest[2:]
                continue
            if rest[0] == "<>":
                return
            names = rest.pop(0).split("|")
            for name in names:
                self.assertIn(name, subcommands(chain[-1]), where)
            for name in names[1:]:
                seen.add(" ".join([*path, name]))
            path.append(names[0])
            chain.append(subcommands(chain[-1])[names[0]])
        seen.add(" ".join(path))
        for index, word in enumerate(rest):
            if not word.startswith("--"):
                continue
            actions = [p._option_string_actions.get(word) for p in chain]
            action = next((a for a in reversed(actions) if a), None)
            self.assertIsNotNone(action, f"{where}: {word}")
            value = rest[index + 1] if index + 1 < len(rest) else ""
            if action.choices and value and value != "<>" and not value.startswith("--"):
                for choice in value.split("|"):
                    self.assertIn(choice, action.choices, f"{where}: {word}")

    def test_commands_and_flags_of_the_skill_exist(self):
        sys.path.insert(0, str(SCRIPTS))
        import pm
        parser = pm.build_parser()
        seen: set = set()
        for rel in ("SKILL.md", "references/watch.md"):
            for text in quoted_text((PACKAGE / rel).read_text(encoding="utf-8")):
                words = command_words(text)
                where = f"{rel}: {text}"
                if not words:
                    continue
                if words[0] in subcommands(parser) or "pm.py" in text:
                    self.check(parser, words, where, seen)
                elif words[0].startswith("--"):
                    self.assertIn(words[0], all_flags(parser), where)
        for name in ("open", "close", "watch bind", "watch install", "watch doctor", "watch claim", "watch wait",
                     "watch uninstall", "watch overview", "hitl open", "policy set", "approval add", "briefing set",
                     "session bind", "session unbind", "session list", "session bind-delegate", "session yield",
                     "session handover", "resource lease", "resource heartbeat", "resource release", "resource yield",
                     "resource list", "resource status", "coord add", "coord ack", "coord list", "pre-tool-hook"):
            self.assertIn(name, seen)


class Distribution(unittest.TestCase):
    def test_sanitize_has_no_hits(self):
        done = run([sys.executable, "-B", str(SCRIPTS / "sanitize_check.py")], PACKAGE)
        self.assertEqual(done.returncode, 0, done.stdout)
        self.assertIn("SANITIZE OK (0 hits)", done.stdout)

    def test_sanitize_catches_planted_identifiers(self):
        tmp = Path(tempfile.mkdtemp(prefix="pm-san-"))
        self.addCleanup(shutil.rmtree, tmp, ignore_errors=True)
        # Built from pieces so the hygiene scan of this file stays clean.
        planted = [
            "/" + "home/someone/x",
            "10." + "1.2.3",
            "me" + "@" + "corp.io",
            "val" + "_agent",
            "ve" + "la",
            "r9" + "a-act",
            "Muse" + "-Glimmer",
            "VELA_" + "TF_SD_METHODS",
            "okf" + "_check",
        ]
        (tmp / "a.md").write_text("\n".join(planted) + "\n", encoding="utf-8")
        done = run([sys.executable, "-B", str(SCRIPTS / "sanitize_check.py"), str(tmp)], PACKAGE)
        self.assertEqual(done.returncode, 1)
        for name in ("home_path", "private_ip", "email", "project_identifier"):
            self.assertIn(name, done.stdout)
        for line_no in range(4, len(planted) + 1):
            self.assertIn(f"a.md:{line_no}: project_identifier", done.stdout)

    def test_manifest_matches_tree(self):
        if not (PACKAGE / "PACKAGE_MANIFEST.json").is_file():
            self.skipTest("PACKAGE_MANIFEST.json is written at release time")
        done = run([sys.executable, "-B", str(SCRIPTS / "package_manifest.py"), "--check"], PACKAGE)
        self.assertEqual(done.returncode, 0, done.stdout)

    def test_versions_agree(self):
        sys.path.insert(0, str(SCRIPTS))
        import package_manifest  # noqa: E402
        version = package_manifest.package_version(PACKAGE)
        self.assertRegex(version, r"^\d+\.\d+\.\d+$")
        readme = (PACKAGE / "README.md").read_text(encoding="utf-8")
        self.assertIn(f"배포 버전 **{version}**", readme)
        manifest = PACKAGE / "PACKAGE_MANIFEST.json"
        if manifest.is_file():
            self.assertEqual(json.loads(manifest.read_text(encoding="utf-8"))["version"], version)

    def test_install_smoke(self):
        done = run([sys.executable, "-B", str(SCRIPTS / "smoke_install.py")], PACKAGE)
        self.assertEqual(done.returncode, 0, done.stdout[-3000:])
        self.assertEqual(done.stdout.strip().splitlines()[-1], "SMOKE-PASS")


if __name__ == "__main__":
    unittest.main()
