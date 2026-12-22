//! Chats that act on the watcher's messages: one that works in its own turns and one that
//! hands the work to a background subagent.

use std::cell::{Cell, RefCell};
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, UNIX_EPOCH};

use serde_json::{json, Value};

use super::watch::{append_line, Watch, SESSION};
use super::{s, Sandbox, Sleeper, Window};

/// What a chat does with a claimed resume, given the number of claims so far.
type Work<'a> = Box<dyn Fn(&Watch, usize) + 'a>;

/// A Codex chat that claims every resume message, does `work` and ends its turn.
pub struct ChatAgent<'a> {
    pub sb: Watch,
    work: Work<'a>,
    /// What each background worker does before it ends.
    worker_work: Box<dyn Fn(&Watch) + 'a>,
    seen: usize,
    pub claims: Vec<String>,
}

impl<'a> ChatAgent<'a> {
    pub fn new(work: impl Fn(&Watch, usize) + 'a, worker_work: impl Fn(&Watch) + 'a) -> Self {
        let sb = Watch::with_fields(json!({"tick_minutes": 5}));
        sb.bind();
        sb.tick(0);
        ChatAgent {
            sb,
            work: Box::new(work),
            worker_work: Box::new(worker_work),
            seen: 0,
            claims: Vec::new(),
        }
    }

    /// Five minutes: a tick, then what the chat and a worker do about it.
    pub fn step(&mut self) {
        let sb = &self.sb;
        sb.tick(sb.minute() + 5);
        let messages = sb.queued();
        if messages.len() > self.seen {
            self.seen = messages.len();
            let message = messages.last().unwrap();
            let attempt = sb.watch()["attempt"].clone();
            sb.turn("task_started");
            sb.say("user", message);
            sb.say("assistant", "on it");
            if !attempt.is_null() && message.contains("watch claim") {
                sb.ok(&["watch", "claim", &attempt["tick"].to_string()]);
                self.claims
                    .push(attempt["identity"].as_str().unwrap().to_string());
                (self.work)(sb, self.claims.len());
            }
            sb.turn("task_complete");
        }
        if !sb.watch()["worker"].is_null() {
            (self.worker_work)(sb);
            sb.finish_worker();
        }
    }

    pub fn steps(&mut self, count: usize) {
        for _ in 0..count {
            self.step();
        }
    }
}

/// A bound chat that can claim, hand the work to a background subagent and end its turn.
///
/// The hooks of a Claude chat find its window among their ancestors; those of a Codex chat
/// find none and go by the open session record.
pub struct Delegating {
    pub sb: Watch,
    claude: bool,
    /// The session record of the chat.
    pub record: PathBuf,
    /// The Claude window; empty for Codex, whose window is `sb`'s.
    window: Option<Rc<Window>>,
    /// Windows that stay open next to it.
    others: RefCell<Vec<Rc<Window>>>,
    minute: Cell<i64>,
}

impl Delegating {
    pub fn new(harness: &str) -> Self {
        let sb = Watch::make(true, Some(harness), json!({"tick_minutes": 5}));
        let claude = harness == "claude";
        let (record, window) = if claude {
            let record = sb
                .tmp
                .join("claude/projects/p")
                .join(format!("{SESSION}.jsonl"));
            append_line(&record, &assistant_entry("end_turn"));
            let window = sb.enter_new("claude");
            sb.bind_to("claude", SESSION, window.pid());
            sb.set_listener(window.pid());
            (record, Some(window))
        } else {
            sb.bind();
            (sb.record.clone(), None)
        };
        sb.tick(0);
        Delegating {
            sb,
            claude,
            record,
            window,
            others: RefCell::new(Vec::new()),
            minute: Cell::new(0),
        }
    }

    /// A chat that took the resume of minute 5 and handed it to the subagent `kid1`.
    pub fn delegated(harness: &str) -> Self {
        let chat = Self::new(harness);
        chat.tick(5);
        chat.claim();
        chat.launch("kid1");
        chat
    }

    /// The same, and the subagent has waited for the result of a tool call since minute 6.
    pub fn waiting_on_a_tool(harness: &str) -> Self {
        let chat = Self::delegated(harness);
        chat.calls_tool("kid1", 6);
        chat
    }

    pub fn tick(&self, minute: i64) -> Value {
        self.minute.set(minute);
        self.sb.tick(minute)
    }

    /// A tick every five minutes from `first` to before `end`.
    pub fn ticks(&self, first: i64, end: i64) {
        for minute in (first..end).step_by(5) {
            self.tick(minute);
        }
    }

    /// Put the clock at a minute; its time as a text.
    pub fn at(&self, minute: i64) -> String {
        self.sb.at(minute);
        self.sb.iso(minute)
    }

    /// The Stop hook of the chat itself.
    pub fn stop_hook(&self) -> Option<Value> {
        let harness = if self.claude { "claude" } else { "codex" };
        self.sb.hook_with(SESSION, harness, json!({}))
    }

    /// The Stop hook of the session in a Claude window opened just now.
    pub fn stop_hook_in_new_window(&self) -> Option<Value> {
        let window = self.sb.enter_new("claude");
        let pid = window.pid();
        self.others.borrow_mut().push(window);
        let out = self.sb.hook_with(
            SESSION,
            "claude",
            json!({"transcript_path": s(&self.record)}),
        );
        assert_eq!(self.sb.watch()["bound"]["pid"], json!(pid));
        self.sb
            .enter(Rc::clone(self.window.as_ref().expect("a Claude chat")));
        out
    }

    /// `pm` where no window is among its ancestors, as inside a sandbox.
    pub fn ok_without_window(&self, args: &[&str]) -> Value {
        self.sb.enter_plain();
        let out = self.sb.ok(args);
        if let Some(window) = &self.window {
            self.sb.enter(Rc::clone(window));
        }
        out
    }

    pub fn line(&self, entry: Value) {
        append_line(&self.record, &entry);
    }

    pub fn assistant(&self, stop: &str) {
        self.line(assistant_entry(stop));
    }

    /// The messages the watcher left for the chat.
    pub fn messages(&self) -> Vec<String> {
        if !self.claude {
            return self.sb.queued();
        }
        let outbox = self.sb.inst.join("watch-outbox.json");
        if !outbox.is_file() {
            return Vec::new();
        }
        vec![Sandbox::read(&outbox)["message"]
            .as_str()
            .unwrap()
            .to_string()]
    }

    pub fn last_message(&self) -> String {
        self.messages().pop().expect("a message for the chat")
    }

    pub fn child_path(&self, name: &str) -> PathBuf {
        if self.claude {
            return self
                .record
                .with_extension("")
                .join("subagents")
                .join(format!("agent-{name}.jsonl"));
        }
        let day = self.sb.iso(0)[..10].replace('-', "/");
        self.sb
            .tmp
            .join("codex/sessions")
            .join(day)
            .join(format!("rollout-x-{name}.jsonl"))
    }

    pub fn claim(&self) {
        if self.claude {
            self.line(json!({"type": "user", "message": {"content": "resume"}}));
        } else {
            self.sb.turn("task_started");
            self.sb.say("user", &self.last_message());
        }
        self.sb.claim_attempt();
    }

    /// Start a subagent and end the chat's own turn.
    pub fn launch(&self, name: &str) {
        let child = self.child_path(name);
        if self.claude {
            self.line(
                json!({"type": "user", "message": {"content": [{"type": "tool_result"}]},
                       "toolUseResult": {"status": "async_launched", "agentId": name}}),
            );
            let stamp = self.at(self.minute.get());
            append_line(
                &child,
                &json!({"type": "user", "timestamp": stamp, "agentId": name}),
            );
            self.assistant("end_turn");
        } else {
            append_line(
                &child,
                &json!({"type": "session_meta", "payload": {
                    "id": name, "session_id": SESSION, "parent_thread_id": SESSION}}),
            );
            append_line(
                &child,
                &json!({"type": "event_msg", "payload": {"type": "task_started"}}),
            );
            // the TUI keeps child rollouts open
            self.sb.close_window();
            self.sb
                .set_window(Sleeper::holding(&[&self.record, &child]));
            self.sb.turn("task_complete");
        }
        self.age(&child);
    }

    /// A tool call of the subagent.
    pub fn calls_tool(&self, name: &str, minute: i64) {
        self.child_entry(
            name,
            minute,
            "custom_tool_call",
            "assistant",
            json!({"type": "tool_use", "id": "c1"}),
        );
    }

    /// The result of the subagent's tool call.
    pub fn tool_returns(&self, name: &str, minute: i64) {
        self.child_entry(
            name,
            minute,
            "custom_tool_call_output",
            "user",
            json!({"type": "tool_result", "tool_use_id": "c1"}),
        );
    }

    fn child_entry(&self, name: &str, minute: i64, codex: &str, claude: &str, part: Value) {
        let stamp = self.at(minute);
        let entry = if self.claude {
            json!({"type": claude, "timestamp": stamp, "message": {"content": [part]}})
        } else {
            json!({"type": "response_item", "payload": {"type": codex, "call_id": "c1"}})
        };
        let child = self.child_path(name);
        append_line(&child, &entry);
        self.age(&child);
    }

    /// Any other entry in the subagent's record.
    pub fn works(&self, name: &str, minute: i64) {
        let child = self.child_path(name);
        let stamp = self.at(minute);
        append_line(&child, &json!({"type": "assistant", "timestamp": stamp}));
        self.age(&child);
    }

    /// The subagent ends, for Claude after a background shell did.
    pub fn finishes(&self, name: &str, minute: i64) {
        if !self.claude {
            append_line(
                &self.child_path(name),
                &json!({"type": "event_msg", "payload": {"type": "task_complete"}}),
            );
            return;
        }
        let stamp = self.at(minute);
        for task in ["shell1", name] {
            let notice = format!(
                "<task-notification>\n<task-id>{task}</task-id>\n<tool-use-id>t</tool-use-id>\n\
                 <status>completed</status>\n<summary>s</summary>\n</task-notification>"
            );
            self.line(
                json!({"type": "queue-operation", "operation": "enqueue", "timestamp": stamp,
                       "content": notice}),
            );
        }
    }

    /// Give a record the clock's time as its file time.
    fn age(&self, path: &Path) {
        let micros = u64::try_from(self.sb.moment_us(self.sb.minute())).unwrap();
        let file = File::options().append(true).open(path).unwrap();
        file.set_modified(UNIX_EPOCH + Duration::from_micros(micros))
            .unwrap();
    }

    /// The subagents the last tick knew.
    pub fn tracked(&self) -> Vec<String> {
        self.sb.watch()["subagents"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect()
    }

    pub fn has_workers(&self) -> bool {
        !self.sb.workers().is_empty()
    }
}

fn assistant_entry(stop: &str) -> Value {
    json!({"type": "assistant", "message": {"stop_reason": stop}})
}

/// Start and close the phase a background worker was launched for; nothing for other items.
pub fn deliver_phase(sb: &Watch) {
    let watch = sb.watch();
    let item = watch["worker"]["identity"].as_str().unwrap();
    if let Some(target) = item.strip_prefix("phase:") {
        let (cell, phase) = target.split_once('/').unwrap();
        sb.ok(&["phase", "start", cell, phase]);
        sb.ok(&["phase", "close", cell, phase]);
    }
}

/// Grow an untracked file of the target.
pub fn scribble(sb: &Watch, size: usize) {
    fs::write(sb.target.join("alpha/notes.tmp"), "x".repeat(size)).unwrap();
}
