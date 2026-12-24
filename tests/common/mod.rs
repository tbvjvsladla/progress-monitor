//! Shared fixture for the executor regression tests.
//!
//! Each test builds a small Git target and a campaign instance in a temporary
//! directory, then calls the `pm` binary as a child process. "Rule N" is the order
//! in references/gate.md ("검사 하나를 돌리는 규칙").
//!
//! Each test crate uses a different part of this module, so unused helpers are
//! expected in any one crate.
#![allow(dead_code)]

pub mod chat;
pub mod watch;

use std::cell::RefCell;
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Map, Value};

pub const SECTIONS: [&str; 6] = [
    "목표",
    "확인된 사실",
    "적용한 변경",
    "검증",
    "막다른 길",
    "남은 계획",
];

pub const PM: &str = env!("CARGO_BIN_EXE_pm");
pub const LINT: &str = env!("CARGO_BIN_EXE_check_campaign");

static COUNTER: AtomicUsize = AtomicUsize::new(0);

/// A path as a string argument.
pub fn s(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// A command with every `PM_*` variable removed from the inherited environment.
pub fn clean_command(program: &str) -> Command {
    let mut command = Command::new(program);
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("PM_") {
            command.env_remove(&key);
        }
    }
    command
}

/// A fresh empty directory under the system temporary directory.
fn make_temp_dir() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let n = COUNTER.fetch_add(1, Ordering::SeqCst);
    let path = std::env::temp_dir().join(format!("pm-test-{}-{n}-{nanos}", std::process::id()));
    fs::create_dir(&path).expect("create the temporary directory");
    path
}

/// The current UTC time in microseconds since the epoch.
pub fn now_us() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("clock after 1970")
        .as_micros() as i128
}

/// The current UTC time minus `hours`, in ISO 8601 with microseconds and `+00:00`.
pub fn utc_iso_hours_ago(hours: u64) -> String {
    utc_iso(now_us() - (hours as i128) * 3_600_000_000)
}

/// `minutes` before `moment_us`, in ISO 8601 with microseconds and `+00:00`.
pub fn utc_iso_minutes_before(moment_us: i128, minutes: i64) -> String {
    utc_iso(moment_us - i128::from(minutes) * 60_000_000)
}

/// Microseconds since the epoch in ISO 8601 with microseconds and `+00:00`. Every
/// text has the same width, so texts sort in time order.
pub fn utc_iso(micros_total: i128) -> String {
    let secs = micros_total.div_euclid(1_000_000) as i64;
    let micros = micros_total.rem_euclid(1_000_000) as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let (y, m, d) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{micros:06}+00:00",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

/// Days since 1970-01-01 to a proleptic Gregorian (year, month, day).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn check(ident: &str, cmd: &str, expect: &str, inputs: &[&str], covers: &[&str]) -> Value {
    json!({"id": ident, "cmd": cmd, "cwd": ".", "expect": expect, "inputs": inputs, "env": [],
           "covers": covers})
}

fn cell_entry(name: &str, group: &str) -> Value {
    json!({"cell": name, "goal": format!("work on {name}"), "group": group, "needs": [],
           "review": "none", "origin": "plan", "parent": null, "state": "open"})
}

/// Merge `fields` into `target` like `dict.update`: existing keys keep their place.
fn update(target: &mut Value, fields: Value) {
    let obj = target.as_object_mut().expect("an object to update");
    for (key, value) in fields.as_object().expect("an object of fields").clone() {
        obj.insert(key, value);
    }
}

fn find_mut<'a>(list: &'a mut Value, key: &str, name: &str) -> &'a mut Value {
    list.as_array_mut()
        .expect("a list")
        .iter_mut()
        .find(|item| item[key] == name)
        .unwrap_or_else(|| panic!("no entry with {key} = {name}"))
}

/// A Git target with alpha/ and beta/, and an instance with groups g-a (a1, a2) and g-b (b1).
pub struct Sandbox {
    pub tmp: PathBuf,
    pub target: PathBuf,
    pub base: PathBuf,
    pub inst: PathBuf,
    /// Extra variables given to each `pm` call after the `PM_*` removal.
    env: RefCell<Vec<(String, String)>>,
    /// The window whose children the `pm` calls are; without one they are children of the test.
    window: RefCell<Option<Rc<Window>>>,
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.tmp);
    }
}

impl Sandbox {
    pub fn new() -> Self {
        Self::with(json!({}), true, &[])
    }

    pub fn with(budgets: Value, opened: bool, open_args: &[&str]) -> Self {
        let tmp = make_temp_dir();
        let sb = Sandbox {
            target: tmp.join("target"),
            base: tmp.join("campaigns"),
            inst: tmp.join("campaigns").join("camp"),
            tmp,
            env: RefCell::new(Vec::new()),
            window: RefCell::new(None),
        };
        fs::create_dir(&sb.target).unwrap();
        sb.git(&["init", "-q", "."]);
        fs::write(sb.target.join(".gitignore"), "scratch/\n").unwrap();
        sb.commit("alpha/state.txt", "alpha-ok\n", "init alpha");
        sb.commit("beta/state.txt", "beta-ok\n", "init beta");
        sb.flag("flag-ok");
        sb.make_instance(budgets);
        if opened {
            let mut args = vec!["open"];
            args.extend_from_slice(open_args);
            sb.ok(&args);
        }
        sb
    }

    /// Set a variable for the following `pm` calls (and the checks they run).
    pub fn set_env(&self, key: &str, value: &str) {
        let mut env = self.env.borrow_mut();
        env.retain(|(k, _)| k != key);
        env.push((key.to_string(), value.to_string()));
    }

    /// Take a variable of [`Self::set_env`] back.
    pub fn unset_env(&self, key: &str) {
        self.env.borrow_mut().retain(|(k, _)| k != key);
    }

    /// Give this process the variables of the `pm` calls, for a test that calls the library itself.
    pub fn export_env(&self) {
        let pm_vars: Vec<OsString> = std::env::vars_os()
            .filter_map(|(key, _)| key.to_string_lossy().starts_with("PM_").then_some(key))
            .collect();
        for key in pm_vars {
            std::env::remove_var(&key);
        }
        for key in ["CODEX_THREAD_ID", "CLAUDE_CODE_SESSION_ID"] {
            std::env::remove_var(key);
        }
        for (key, value) in self.env.borrow().iter() {
            std::env::set_var(key, value);
        }
    }

    /// Run the following `pm` calls as children of this window.
    pub fn enter(&self, window: Rc<Window>) {
        *self.window.borrow_mut() = Some(window);
    }

    // -- target
    pub fn git(&self, args: &[&str]) -> String {
        self.git_in(args, &self.target)
    }

    pub fn git_in(&self, args: &[&str], cwd: &Path) -> String {
        let done = Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .current_dir(cwd)
            .output()
            .expect("run git");
        assert!(
            done.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&done.stderr)
        );
        String::from_utf8_lossy(&done.stdout).trim().to_string()
    }

    pub fn commit(&self, rel: &str, text: &str, message: &str) {
        let target = self.target.clone();
        self.commit_in(rel, text, message, &target);
    }

    pub fn commit_in(&self, rel: &str, text: &str, message: &str, cwd: &Path) {
        let path = cwd.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        self.git_in(&["add", "-A"], cwd);
        self.git_in(&["commit", "-q", "-m", message], cwd);
    }

    /// An ignored file read by the check `flaky`: it changes the result without changing the key.
    pub fn flag(&self, text: &str) {
        let path = self.target.join("scratch").join("flag.txt");
        let _ = fs::create_dir(path.parent().unwrap());
        fs::write(path, format!("{text}\n")).unwrap();
    }

    // -- instance
    fn make_instance(&self, budgets: Value) {
        let decl = json!({
            "schema_version": 2, "id": "camp", "goal": "regression", "plan_ref": "plan.md",
            "checklist_ref": "plan.md", "declared": "2026-01-01T00:00:00+00:00",
            "target": {"root": "target", "env_probe": []}, "phases": ["prepare", "change"],
            "review": {"round_cap": 3}, "budgets": budgets,
            "briefing": {"on_phase": true, "every_hours": null},
            "checks": [
                check("alpha-suite", "cat alpha/state.txt", "alpha-ok", &["alpha"], &["alpha-unit"]),
                check("alpha-unit", "cat alpha/state.txt; echo unit", "alpha-ok", &["alpha"], &[]),
                check("beta-unit", "cat beta/state.txt", "beta-ok", &["beta"], &[]),
                check("flaky", "cat scratch/flag.txt", "flag-ok", &["beta"], &[]),
                check("full", "cat alpha/state.txt beta/state.txt | tr -d '\\n'", "alpha-okbeta-ok",
                      &["."], &[]),
            ],
            "groups": [{"group": "g-a", "checks": ["alpha-suite", "alpha-unit"]},
                       {"group": "g-b", "checks": ["beta-unit"]}],
            "final": {"checks": ["full"]},
            "cells": [cell_entry("a1", "g-a"), cell_entry("a2", "g-a"), cell_entry("b1", "g-b")],
        });
        fs::create_dir_all(&self.inst).unwrap();
        fs::write(self.base.join("ACTIVE"), "camp\n").unwrap();
        Self::write(&self.inst.join("campaign.json"), &decl);
        Self::write(
            &self.inst.join("evidence_pointers.json"),
            &json!({"schema_version": 1, "pointers": []}),
        );
        fs::write(self.inst.join("journey.jsonl"), "").unwrap();
        for entry in decl["cells"].as_array().unwrap() {
            let name = entry["cell"].as_str().unwrap();
            let folder = self.inst.join("cells").join(name).join("phases");
            fs::create_dir_all(&folder).unwrap();
            let mut body = vec![format!("# {name}"), String::new()];
            for section in SECTIONS {
                body.extend([
                    format!("## {section}"),
                    String::new(),
                    "없음".to_string(),
                    String::new(),
                ]);
            }
            fs::write(folder.parent().unwrap().join("cell.md"), body.join("\n")).unwrap();
            for phase in decl["phases"].as_array().unwrap() {
                let phase = phase.as_str().unwrap();
                Self::write(
                    &folder.join(format!("{phase}.status.json")),
                    &json!({
                        "schema_version": 2, "cell": name, "phase": phase, "state": "pending",
                        "attempt": 1, "started": null, "ended": null,
                        "proof": {"check": "echo ready", "expect": "ready", "ok": false, "source": null},
                        "by": null}),
                );
            }
        }
    }

    pub fn write(path: &Path, data: &Value) {
        let text = serde_json::to_string_pretty(data).unwrap();
        fs::write(path, text + "\n").unwrap();
    }

    pub fn read(path: &Path) -> Value {
        let text =
            fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
    }

    pub fn edit_decl(&self, change: impl FnOnce(&mut Value)) {
        let path = self.inst.join("campaign.json");
        let mut decl = Self::read(&path);
        change(&mut decl);
        Self::write(&path, &decl);
    }

    pub fn set_check(&self, ident: &str, fields: Value) {
        self.edit_decl(|d| update(find_mut(&mut d["checks"], "id", ident), fields));
    }

    pub fn set_cell(&self, name: &str, fields: Value) {
        self.edit_decl(|d| update(find_mut(&mut d["cells"], "cell", name), fields));
    }

    pub fn set_group(&self, name: &str, checks: &[&str]) {
        self.edit_decl(|d| {
            update(
                find_mut(&mut d["groups"], "group", name),
                json!({ "checks": checks }),
            )
        });
    }

    // -- executor
    pub fn pm_stdin(&self, args: &[&str], stdin: &str) -> (i32, Option<Value>) {
        let base = s(&self.base);
        let mut words = vec!["--campaigns", base.as_str(), "--executor", "test"];
        words.extend_from_slice(args);
        let (code, text) = match &*self.window.borrow() {
            Some(window) => window.run(&words, &self.env.borrow(), stdin),
            None => self.spawn_pm(&words, stdin),
        };
        let data = if text.trim().is_empty() {
            None
        } else {
            Some(
                serde_json::from_str(&text)
                    .unwrap_or_else(|e| panic!("{args:?}: stdout is not JSON ({e}): {text}")),
            )
        };
        (code, data)
    }

    /// `pm` as a child of the test: its exit code and stdout.
    fn spawn_pm(&self, words: &[&str], stdin: &str) -> (i32, String) {
        let mut command = clean_command(PM);
        command
            .args(words)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (key, value) in self.env.borrow().iter() {
            command.env(key, value);
        }
        let mut child = command.spawn().expect("spawn pm");
        {
            let mut input = child.stdin.take().unwrap();
            input.write_all(stdin.as_bytes()).expect("write pm stdin");
        }
        let done = child.wait_with_output().expect("wait for pm");
        let code = done
            .status
            .code()
            .unwrap_or_else(|| panic!("{words:?}: pm ended by a signal"));
        let text = String::from_utf8(done.stdout).expect("pm stdout is UTF-8");
        (code, text)
    }

    pub fn pm(&self, args: &[&str]) -> (i32, Option<Value>) {
        self.pm_stdin(args, "")
    }

    pub fn ok(&self, args: &[&str]) -> Value {
        let (code, data) = self.pm(args);
        let data = data.unwrap_or(Value::Null);
        assert_eq!(code, 0, "{args:?}: {data}");
        data
    }

    pub fn no(&self, args: &[&str]) -> Value {
        self.no_code(args, 1)
    }

    pub fn no_code(&self, args: &[&str], code: i32) -> Value {
        let (got, data) = self.pm(args);
        let data = data.unwrap_or(Value::Null);
        assert_eq!(got, code, "{args:?}: {data}");
        data
    }

    /// The Stop hook with `{"session_id", "hook_event_name": "Stop", ..payload}` on stdin.
    pub fn hook_with(&self, session: &str, harness: &str, payload: Value) -> Option<Value> {
        let mut event = Map::new();
        event.insert("session_id".into(), json!(session));
        event.insert("hook_event_name".into(), json!("Stop"));
        if let Value::Object(extra) = payload {
            for (key, value) in extra {
                event.insert(key, value);
            }
        }
        let stdin = serde_json::to_string(&Value::Object(event)).unwrap();
        let (code, data) = self.pm_stdin(&["stop-hook", "--harness", harness], &stdin);
        assert_eq!(code, 0);
        data
    }

    pub fn hook(&self) -> Option<Value> {
        self.hook_with("s1", "claude", json!({}))
    }

    pub fn hook_s(&self, session: &str) -> Option<Value> {
        self.hook_with(session, "claude", json!({}))
    }

    pub fn finish(&self, cells: &[&str]) {
        for name in cells {
            for phase in ["prepare", "change"] {
                self.ok(&["phase", "start", name, phase]);
                self.ok(&["phase", "close", name, phase]);
            }
        }
    }

    /// Reopen a cell for a fix, finish the change again and, if given, pass its gate again.
    pub fn refix(&self, name: &str, gate: Option<&str>) {
        self.ok(&[
            "cell",
            "reopen",
            name,
            "--reason",
            "fix the blocking findings",
        ]);
        self.ok(&["phase", "start", name, "change"]);
        self.ok(&["phase", "close", name, "change"]);
        if let Some(group) = gate {
            self.ok(&["gate", "run", group]);
        }
    }

    // -- reading state
    pub fn cell(&self, name: &str) -> Value {
        let decl = Self::read(&self.inst.join("campaign.json"));
        decl["cells"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["cell"] == name)
            .cloned()
            .unwrap_or_else(|| panic!("no cell {name}"))
    }

    pub fn phase(&self, name: &str, phase: &str) -> Value {
        Self::read(
            &self
                .inst
                .join("cells")
                .join(name)
                .join("phases")
                .join(format!("{phase}.status.json")),
        )
    }

    pub fn gate(&self, group: &str) -> Value {
        Self::read(&self.inst.join("gates").join(format!("{group}.status.json")))
    }

    /// Receipts under `receipts/<check or *>/<digits>.json`, sorted by (check, n).
    pub fn receipts_of(&self, check: Option<&str>) -> Vec<Value> {
        let root = self.inst.join("receipts");
        let mut folders = Vec::new();
        match check {
            Some(name) => folders.push(root.join(name)),
            None => {
                if let Ok(entries) = fs::read_dir(&root) {
                    for entry in entries.flatten() {
                        if entry.path().is_dir() {
                            folders.push(entry.path());
                        }
                    }
                }
            }
        }
        let mut out = Vec::new();
        for folder in folders {
            let Ok(entries) = fs::read_dir(&folder) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                if stem.is_empty() || !stem.chars().all(|c| c.is_ascii_digit()) {
                    continue;
                }
                out.push(Self::read(&path));
            }
        }
        out.sort_by(|a, b| {
            let ka = (
                a["check"].as_str().unwrap_or("").to_string(),
                a["n"].as_i64(),
            );
            let kb = (
                b["check"].as_str().unwrap_or("").to_string(),
                b["n"].as_i64(),
            );
            ka.cmp(&kb)
        });
        out
    }

    pub fn receipts(&self, check: &str) -> Vec<Value> {
        self.receipts_of(Some(check))
    }

    pub fn all_receipts(&self) -> Vec<Value> {
        self.receipts_of(None)
    }

    pub fn events_of(&self, name: Option<&str>) -> Vec<Value> {
        let text = fs::read_to_string(self.inst.join("journey.jsonl")).unwrap();
        text.lines()
            .map(|line| {
                serde_json::from_str::<Value>(line)
                    .unwrap_or_else(|e| panic!("journey line is not JSON ({e}): {line}"))
            })
            .filter(|e| name.is_none_or(|n| e["event"] == n))
            .collect()
    }

    pub fn events(&self, name: &str) -> Vec<Value> {
        self.events_of(Some(name))
    }

    pub fn all_events(&self) -> Vec<Value> {
        self.events_of(None)
    }

    /// Rewrite the journey: `change` sees each event in order.
    pub fn edit_journey(&self, mut change: impl FnMut(&mut Value)) {
        let mut events = self.all_events();
        events.iter_mut().for_each(&mut change);
        self.write_journey(&events);
    }

    /// Move the events `minutes_ago` gives a number for to that many minutes before
    /// `moment_us`, and keep the journey in time order (a stable sort).
    pub fn retime(&self, moment_us: i128, minutes_ago: impl Fn(&Value) -> Option<i64>) {
        let mut events = self.all_events();
        for event in &mut events {
            if let Some(minutes) = minutes_ago(event) {
                event["utc"] = json!(utc_iso_minutes_before(moment_us, minutes));
            }
        }
        events.sort_by(|a, b| a["utc"].as_str().cmp(&b["utc"].as_str()));
        self.write_journey(&events);
    }

    fn write_journey(&self, events: &[Value]) {
        let text: String = events
            .iter()
            .map(|e| serde_json::to_string(e).unwrap() + "\n")
            .collect();
        fs::write(self.inst.join("journey.jsonl"), text).unwrap();
    }

    pub fn monitor(&self) -> Value {
        Self::read(&self.inst.join("monitor.json"))
    }

    pub fn outcome(&self, data: &Value, check: &str) -> Value {
        data["checks"]
            .as_array()
            .unwrap_or_else(|| panic!("no checks in {data}"))
            .iter()
            .find(|item| item["check"] == check)
            .cloned()
            .unwrap_or_else(|| panic!("no outcome for {check} in {data}"))
    }

    pub fn group_state(&self, group: &str) -> Value {
        let status = self.ok(&["status"]);
        status["groups"]
            .as_array()
            .unwrap()
            .iter()
            .find(|g| g["group"] == group)
            .unwrap_or_else(|| panic!("no group {group}"))["state"]
            .clone()
    }

    pub fn kinds(&self) -> Vec<String> {
        self.ok(&["status"])["actionable"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["kind"].as_str().unwrap().to_string())
            .collect()
    }

    /// The actionable kinds of one cell.
    pub fn kinds_of(&self, cell: &str) -> Vec<String> {
        self.ok(&["status"])["actionable"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["cell"] == cell)
            .map(|item| item["kind"].as_str().unwrap().to_string())
            .collect()
    }

    /// The lint of the instance passes; its report.
    pub fn assert_lint(&self) -> Value {
        self.assert_lint_code(0)
    }

    /// The lint of the instance ends with `code`; its report.
    pub fn assert_lint_code(&self, code: i32) -> Value {
        assert!(Path::new(LINT).is_file(), "lint binary is missing: {LINT}");
        let done = clean_command(LINT)
            .arg(&self.inst)
            .arg("--root")
            .arg(&self.tmp)
            .output()
            .expect("run check_campaign");
        let stdout = String::from_utf8_lossy(&done.stdout);
        assert_eq!(done.status.code(), Some(code), "{stdout}");
        serde_json::from_str(&stdout)
            .unwrap_or_else(|e| panic!("lint output is not JSON ({e}): {stdout}"))
    }

    pub fn spec(&self, name: &str, group: &str, extra: Value) -> String {
        let path = self.tmp.join(format!("spec-{name}.json"));
        let mut data = json!({"cell": name, "goal": format!("work on {name}"), "group": group,
                              "parent": null, "needs": [], "reason": "found on the way",
                              "prepare": {"check": "echo ready", "expect": "ready"},
                              "change": {"check": "echo ready", "expect": "ready"}});
        update(&mut data, extra);
        Self::write(&path, &data);
        s(&path)
    }

    pub fn review(&self, round_number: u32, clean: bool) -> String {
        let path = self.tmp.join(format!("review-{round_number}.json"));
        let blocking = if clean {
            json!([])
        } else {
            json!([{"id": format!("r{round_number}-1"), "where": "alpha/state.txt:1", "settled": false}])
        };
        Self::write(
            &path,
            &json!({"round": round_number, "ran": true, "blocking": blocking, "non_blocking": [],
                    "clean": clean}),
        );
        s(&path)
    }
}

/// `shutil.copytree`: a copy of a folder of folders and regular files.
pub fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir(to).unwrap_or_else(|e| panic!("create {}: {e}", to.display()));
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}

/// A `sleep 600` child, killed and waited for when dropped: a live process another
/// executor could be running a gate in, or a window that keeps files open.
pub struct Sleeper(Child);

impl Sleeper {
    pub fn start() -> Self {
        Sleeper(
            Command::new("sleep")
                .arg("600")
                .spawn()
                .expect("spawn sleep"),
        )
    }

    /// A sleeper that has these files open when this returns.
    pub fn holding(paths: &[&Path]) -> Self {
        let opened: String = (0..paths.len())
            .map(|i| format!(" {}<\"${}\"", i + 3, i + 1))
            .collect();
        let mut child = Command::new("sh")
            .arg("-c")
            .arg(format!(
                "exec{opened}; echo ready; exec sleep 600 >/dev/null"
            ))
            .arg("sh")
            .args(paths)
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn sleep");
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(line, "ready\n", "open {paths:?}");
        Sleeper(child)
    }

    pub fn pid(&self) -> u32 {
        self.0.id()
    }

    /// End the process now; nothing happens when it has ended.
    pub fn stop(&mut self) {
        self.0.kill().expect("kill the sleeper");
        self.0.wait().expect("wait for the sleeper");
    }
}

impl Drop for Sleeper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// `text` as one word of a shell command.
pub fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', "'\\''"))
}

/// A shell script called `name` that runs `pm` calls as its children. A hook looks for its
/// harness among its ancestors: this process has no ancestor but the system's, so the hook
/// finds this window (when `name` is a harness) or nothing, never the harness that runs the tests.
pub struct Window {
    pid: u32,
    folder: PathBuf,
    jobs: RefCell<ChildStdin>,
    codes: RefCell<BufReader<ChildStdout>>,
}

impl Window {
    /// `folder` gets the script and the input and output of each call.
    pub fn open(folder: &Path, name: &str) -> Rc<Self> {
        let folder = folder.join(format!("window-{}", COUNTER.fetch_add(1, Ordering::SeqCst)));
        fs::create_dir_all(&folder).unwrap();
        let script = folder.join(name);
        fs::write(
            &script,
            "echo $$\nwhile read -r job; do sh \"$job\" </dev/null; echo $?; done\n",
        )
        .unwrap();
        let mut starter = clean_command("sh")
            .args(["-c", "exec 3<&0; sh \"$1\" <&3 3<&- &", "sh"])
            .arg(&script)
            .env_remove("CODEX_THREAD_ID")
            .env_remove("CLAUDE_CODE_SESSION_ID")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("spawn the window");
        let jobs = starter.stdin.take().unwrap();
        let mut codes = BufReader::new(starter.stdout.take().unwrap());
        assert!(starter.wait().unwrap().success());
        let mut line = String::new();
        codes.read_line(&mut line).unwrap();
        Rc::new(Window {
            pid: line.trim().parse().expect("the pid of the window"),
            folder,
            jobs: RefCell::new(jobs),
            codes: RefCell::new(codes),
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    fn run(&self, words: &[&str], env: &[(String, String)], stdin: &str) -> (i32, String) {
        let (job, input, output) = (
            self.folder.join("job"),
            self.folder.join("in"),
            self.folder.join("out"),
        );
        let mut text: String = env
            .iter()
            .map(|(key, value)| format!("export {key}={}\n", quoted(value)))
            .collect();
        text += &format!("exec {}", quoted(PM));
        for word in words {
            text += &format!(" {}", quoted(word));
        }
        text += &format!(
            " <{} >{} 2>/dev/null\n",
            quoted(&s(&input)),
            quoted(&s(&output))
        );
        fs::write(&input, stdin).unwrap();
        fs::write(&job, text).unwrap();
        writeln!(self.jobs.borrow_mut(), "{}", s(&job)).expect("the window is open");
        let mut line = String::new();
        self.codes.borrow_mut().read_line(&mut line).unwrap();
        let code = line
            .trim()
            .parse()
            .unwrap_or_else(|e| panic!("{words:?}: the window gave no exit code ({e})"));
        (code, fs::read_to_string(&output).unwrap())
    }
}

/// A permission mode set on a path, the old mode put back when dropped. Declare it after
/// the [`Sandbox`] so it drops first and the sandbox can still be removed.
pub struct ModeGuard {
    path: PathBuf,
    old: u32,
}

impl ModeGuard {
    pub fn set(path: &Path, mode: u32) -> Self {
        let old = fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        ModeGuard {
            path: path.to_path_buf(),
            old,
        }
    }
}

impl Drop for ModeGuard {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.old));
    }
}

/// `[item[key] for item in items]` as a JSON list.
pub fn pluck(items: &[Value], key: &str) -> Value {
    Value::Array(items.iter().map(|item| item[key].clone()).collect())
}
