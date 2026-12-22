//! A [`Sandbox`] for the watcher tests: fake programs, temporary homes, a movable clock and
//! a Codex session record.
//!
//! No test waits for real time: `PM_NOW` moves the clock. Every external program the watcher
//! calls is `tests/fixtures/fake_program.sh` on a temporary PATH, and every home folder is
//! temporary.

use std::cell::{Cell, RefCell};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::ops::Deref;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use serde_json::{json, Value};

use super::{now_us, s, utc_iso, Sandbox, Sleeper, Window};

pub const SESSION: &str = "sess-0001";
const FAKE: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/fake_program.sh"
);
const PROGRAMS: [&str; 8] = [
    "codex",
    "claude",
    "agy",
    "systemctl",
    "systemd-run",
    "notify-send",
    "powershell.exe",
    "crontab",
];
/// A window that is no harness.
const PLAIN: &str = "terminal";

pub struct Watch {
    sandbox: Sandbox,
    pub fake: PathBuf,
    clock: i128,
    minute: Cell<i64>,
    /// The Codex window bound by [`Watch::bind`], which keeps its rollout open.
    window: RefCell<Option<Sleeper>>,
    pub record: PathBuf,
}

impl Deref for Watch {
    type Target = Sandbox;

    fn deref(&self) -> &Sandbox {
        &self.sandbox
    }
}

/// One JSON line at the end of a file, whose folder is made when missing.
pub fn append_line(path: &Path, entry: &Value) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap();
    writeln!(file, "{entry}").unwrap();
}

impl Watch {
    /// An open campaign with a Codex worker.
    pub fn new() -> Self {
        Self::make(true, Some("codex"), json!({}))
    }

    pub fn with_worker(harness: &str) -> Self {
        Self::make(true, Some(harness), json!({}))
    }

    /// An open campaign with a Codex worker and these fields in the declaration's `watch`.
    pub fn with_fields(fields: Value) -> Self {
        Self::make(true, Some("codex"), fields)
    }

    pub fn make(opened: bool, worker: Option<&str>, mut fields: Value) -> Self {
        let sandbox = Sandbox::with(json!({}), false, &[]);
        let fake = sandbox.tmp.join("fake");
        fs::create_dir(&fake).unwrap();
        for name in PROGRAMS {
            symlink(FAKE, fake.join(name)).unwrap();
        }
        let sb = Watch {
            clock: now_us(),
            minute: Cell::new(0),
            window: RefCell::new(None),
            record: sandbox
                .tmp
                .join("codex/sessions")
                .join(format!("rollout-{SESSION}.jsonl")),
            fake,
            sandbox,
        };
        sb.set_env("PATH", &format!("{}:/usr/bin:/bin", s(&sb.fake)));
        sb.set_env("FAKE_DIR", &s(&sb.fake));
        for (name, folder) in [
            ("HOME", "home"),
            ("CODEX_HOME", "codex"),
            ("CLAUDE_CONFIG_DIR", "claude"),
            ("XDG_CONFIG_HOME", "config"),
        ] {
            sb.set_env(name, &s(&sb.tmp.join(folder)));
        }
        sb.set_env("PM_PROJECT_ROOT", &s(&sb.tmp));
        sb.at(0);
        sb.enter_plain();
        let watch = fields.as_object_mut().expect("an object of fields");
        if let Some(harness) = worker {
            watch
                .entry("worker")
                .or_insert_with(|| json!({ "harness": harness }));
        }
        // tests jump the clock; a jump past twice this is a sleep gap
        watch.entry("tick_minutes").or_insert(json!(60));
        sb.edit_decl(|d| d["watch"] = fields);
        if opened {
            sb.ok(&["open"]);
        }
        sb
    }

    // -- the clock
    pub fn at(&self, minute: i64) {
        self.minute.set(minute);
        self.set_env("PM_NOW", &self.iso(minute));
    }

    /// The minute the clock stands at.
    pub fn minute(&self) -> i64 {
        self.minute.get()
    }

    /// Microseconds since the epoch at a minute of the test's clock.
    pub fn moment_us(&self, minute: i64) -> i128 {
        self.clock + i128::from(minute) * 60_000_000
    }

    pub fn iso(&self, minute: i64) -> String {
        utc_iso(self.moment_us(minute))
    }

    pub fn tick(&self, minute: i64) -> Value {
        self.at(minute);
        self.ok(&["watch", "tick"])
    }

    // -- the windows
    /// Run the following `pm` calls in a new window of this name.
    pub fn enter_new(&self, name: &str) -> Rc<Window> {
        let window = Window::open(&self.tmp, name);
        self.enter(Rc::clone(&window));
        window
    }

    /// Run the following `pm` calls where no harness is among their ancestors.
    pub fn enter_plain(&self) {
        self.enter_new(PLAIN);
    }

    // -- reading state
    pub fn watch(&self) -> Value {
        Sandbox::read(&self.inst.join("watch.json"))
    }

    pub fn edit_watch(&self, change: impl FnOnce(&mut Value)) {
        let mut state = self.watch();
        change(&mut state);
        Sandbox::write(&self.inst.join("watch.json"), &state);
    }

    /// The calls of one fake program, each with the program's name first.
    pub fn calls(&self, name: &str) -> Vec<Vec<String>> {
        let path = self.fake.join("calls");
        if !path.is_file() {
            return Vec::new();
        }
        let text = fs::read_to_string(path).unwrap();
        text.split_terminator("\u{1d}\0")
            .map(|call| call.split_terminator('\0').map(String::from).collect())
            .filter(|call: &Vec<String>| call[0] == name)
            .collect()
    }

    /// The last argument of the last call of a program.
    pub fn last_text(&self, name: &str) -> String {
        let calls = self.calls(name);
        let call = calls
            .last()
            .unwrap_or_else(|| panic!("{name} was not called"));
        call.last().unwrap().clone()
    }

    pub fn workers(&self) -> Vec<Vec<String>> {
        self.calls("systemd-run")
    }

    /// All arguments of one worker launch as one text.
    pub fn worker_text(&self, index: usize) -> String {
        self.workers()[index].join(" ")
    }

    /// The unit name of one worker launch.
    pub fn worker_unit(&self, index: usize) -> String {
        self.workers()[index][3]
            .strip_prefix("--unit=")
            .expect("the unit argument")
            .to_string()
    }

    pub fn alerts(&self) -> Vec<Vec<String>> {
        let mut calls = self.calls("powershell.exe");
        calls.extend(self.calls("notify-send"));
        calls
    }

    /// The messages put into the Codex queue.
    pub fn queued(&self) -> Vec<String> {
        self.calls("codex")
            .into_iter()
            .filter(|call| call[1] == "queue")
            .map(|call| call.last().unwrap().clone())
            .collect()
    }

    pub fn ledger(&self) -> Vec<Value> {
        fs::read_to_string(self.inst.join("watch.jsonl"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    pub fn states(&self) -> Vec<String> {
        self.ledger()
            .iter()
            .filter_map(|entry| entry.get("state"))
            .map(|state| state.as_str().unwrap().to_string())
            .collect()
    }

    /// The warnings `status` shows about the watcher.
    pub fn warnings(&self) -> Vec<String> {
        self.ok(&["status"])["watch"]["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|text| text.as_str().unwrap().to_string())
            .collect()
    }

    // -- the fake programs
    /// Shell source a fake program runs after its own; `unit`, `verb` and `last` are set.
    pub fn script(&self, name: &str, body: &str) {
        fs::write(self.fake.join(format!("{name}.body")), body).unwrap();
    }

    pub fn set_unit(&self, unit: &str, state: &str) {
        fs::write(self.fake.join(format!("unit-{unit}")), state).unwrap();
    }

    pub fn unit(&self, unit: &str) -> String {
        fs::read_to_string(self.fake.join(format!("unit-{unit}"))).unwrap()
    }

    pub fn finish_worker(&self) {
        self.finish_worker_with("", 0);
    }

    pub fn finish_worker_with(&self, output: &str, code: i32) {
        let worker = self.watch()["worker"].clone();
        let text = |key: &str| worker[key].as_str().expect("a running worker").to_string();
        fs::create_dir_all(self.inst.join("logs")).unwrap();
        fs::write(self.inst.join(text("log")), output).unwrap();
        fs::write(self.inst.join(text("exit")), format!("{code}\n")).unwrap();
        self.set_unit(&text("unit"), "inactive");
    }

    // -- the target
    /// An untracked file in alpha/: a weak sign of progress.
    pub fn scratch(&self, name: &str, text: &str) {
        fs::write(self.target.join("alpha").join(name), text).unwrap();
    }

    // -- the Codex chat session
    /// Bind an open window whose last turn has ended.
    pub fn bind(&self) {
        self.bind_turn(&["task_started", "task_complete"]);
    }

    /// Bind an open window in the middle of a turn.
    pub fn bind_open(&self) {
        self.bind_turn(&["task_started"]);
    }

    fn bind_turn(&self, turns: &[&str]) {
        self.start_record(turns);
        let window = Sleeper::holding(&[&self.record]); // an open Codex window keeps its rollout open
        self.bind_to("codex", SESSION, window.pid());
        self.set_window(window);
    }

    /// A new session record with these turn events.
    pub fn start_record(&self, turns: &[&str]) {
        fs::create_dir_all(self.record.parent().unwrap()).unwrap();
        fs::write(&self.record, "").unwrap();
        for kind in turns {
            self.turn(kind);
        }
    }

    pub fn bind_to(&self, harness: &str, session: &str, pid: u32) {
        let pid = pid.to_string();
        self.ok(&[
            "watch",
            "bind",
            "--harness",
            harness,
            "--session",
            session,
            "--pid",
            &pid,
        ]);
    }

    pub fn window_pid(&self) -> u32 {
        self.window.borrow().as_ref().expect("a window").pid()
    }

    /// Replace the Codex window; the old one is closed.
    pub fn set_window(&self, window: Sleeper) {
        *self.window.borrow_mut() = Some(window);
    }

    pub fn close_window(&self) {
        *self.window.borrow_mut() = None;
    }

    pub fn turn(&self, kind: &str) {
        append_line(
            &self.record,
            &json!({"type": "event_msg", "payload": {"type": kind}}),
        );
    }

    pub fn say(&self, role: &str, text: &str) {
        append_line(
            &self.record,
            &json!({"type": "response_item",
                    "payload": {"type": "message", "role": role, "content": [{"text": text}]}}),
        );
    }

    /// The session takes the last queued message and replies to it.
    pub fn answer_queued(&self) {
        self.turn("task_started");
        self.say("user", &self.last_text("codex"));
        self.say("assistant", "brief");
        self.turn("task_complete");
    }

    /// `watch claim` with the tick of the present attempt.
    pub fn claim_attempt(&self) -> Value {
        let asked = self.attempt_tick();
        self.ok(&["watch", "claim", &asked])
    }

    pub fn attempt_tick(&self) -> String {
        self.watch()["attempt"]["tick"].to_string()
    }

    /// Ask for a briefing every ten minutes.
    pub fn brief_every_ten(&self) {
        self.ok(&["briefing", "set", "--every-minutes", "10", "--ref", "chat"]);
    }

    /// The post-tool hook of a Codex turn of the bound session.
    pub fn post_tool(&self) -> (i32, Option<Value>) {
        let payload = json!({"session_id": SESSION, "transcript_path": s(&self.record)});
        self.pm_stdin(
            &["post-tool-hook", "--harness", "codex"],
            &payload.to_string(),
        )
    }

    /// A process that listens for the bound Claude session's messages.
    pub fn set_listener(&self, pid: u32) {
        self.edit_watch(|state| state["listener"] = json!({"pid": pid, "pid_start": null}));
    }
}

/// The text a hook adds to a turn.
pub fn context(data: &Option<Value>) -> String {
    data.as_ref().expect("a hook output")["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .expect("a context text")
        .to_string()
}

/// The `type` of each action of a tick.
pub fn action_types(out: &Value) -> Vec<String> {
    out["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|action| action["type"].as_str().unwrap().to_string())
        .collect()
}
