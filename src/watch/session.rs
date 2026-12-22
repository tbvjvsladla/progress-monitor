//! What the record of a chat session shows.

use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::error::{PmError, Res};
use crate::jsonio::{compact, os_text, parse_or_skip, path_text};
use crate::py::{is_plain_name, py_str, repr_str, Obj};
use crate::watch::artifacts::tree;
use crate::watch::host::{record_alive, Host};
use crate::watch::state::Fields;
use crate::watch::MARK;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Turn {
    Open,
    Idle,
    Interrupted,
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Agent,
    Input,
}

/// The bound chat as its record and process show it.
#[derive(Clone, Debug)]
pub struct Session {
    pub harness: String,
    /// Whether the chat window is open; None when nobody can tell.
    pub alive: Option<bool>,
    /// The subagents that count as the chat working.
    pub running: Vec<String>,
    pub size: Option<u64>,
    pub turn: Turn,
    /// The message asked about was answered.
    pub delivered: bool,
    /// The last turn was interrupted and nobody has spoken since.
    pub stopped: bool,
    pub interrupts: i64,
    /// How often a person spoke.
    pub inputs: i64,
    /// The earlier messages that were answered.
    pub answered: Vec<i64>,
}

impl Session {
    /// Whether the window may still be open.
    pub fn present(&self) -> bool {
        self.alive != Some(false)
    }
}

/// The folder a harness keeps its files in: its variable, else a folder in the home folder.
pub fn harness_home(variable: &str, folder: &str) -> PathBuf {
    match std::env::var_os(variable).filter(|value| !value.is_empty()) {
        Some(home) => PathBuf::from(home),
        None => user_home().join(folder),
    }
}

pub fn user_home() -> PathBuf {
    PathBuf::from(std::env::var_os("HOME").unwrap_or_default())
}

/// The record file of a session, the last one by path when there are several.
pub fn find_transcript(harness: &str, session: &str) -> Res<Option<String>> {
    if !is_plain_name(session) {
        return Err(PmError::usage(format!(
            "not a session id: {}",
            repr_str(session)
        )));
    }
    let (root, exact) = match harness {
        "codex" => (harness_home("CODEX_HOME", ".codex").join("sessions"), false),
        "claude" => (
            harness_home("CLAUDE_CONFIG_DIR", ".claude").join("projects"),
            true,
        ),
        _ => return Ok(None),
    };
    let wanted = format!("{session}.jsonl");
    let found = tree(&root)?.into_iter().rfind(|path| {
        let name = path.file_name().map(|name| name.to_string_lossy());
        name.is_some_and(|name| name == wanted || (!exact && name.ends_with(&wanted)))
    });
    Ok(found.map(|path| path_text(&path)))
}

/// Read every complete JSON object of a record whose line is `wanted`. A line ends in a line feed,
/// a carriage return or both. A line the harness has not finished writing is left out.
pub fn for_entries(
    record: &Path,
    wanted: impl Fn(&str) -> bool,
    mut each: impl FnMut(&Obj),
) -> Res<()> {
    let mut reader = BufReader::new(File::open(record).map_err(|e| PmError::os(&e))?);
    let mut raw = Vec::new();
    loop {
        raw.clear();
        if reader
            .read_until(b'\n', &mut raw)
            .map_err(|e| PmError::os(&e))?
            == 0
        {
            return Ok(());
        }
        let text = String::from_utf8_lossy(&raw);
        for line in text.split('\r').filter(|line| wanted(line)) {
            if let Some(Value::Object(entry)) = parse_or_skip(line)? {
                each(&entry);
            }
        }
    }
}

/// The content of the message an entry of a Claude Code record holds.
pub fn message_content(entry: &Obj) -> Option<&Value> {
    entry.part("message")?.get("content")
}

/// The texts of the `text` parts of a message.
pub fn text_parts(parts: &[Value]) -> impl Iterator<Item = String> + '_ {
    parts
        .iter()
        .filter_map(Value::as_object)
        .filter(|part| part.text("type") == Some("text"))
        .map(|part| part.get("text").map_or(String::new(), py_str))
}

/// The texts of all parts, with a space between them.
fn joined_parts(parts: &[Value]) -> String {
    let texts: Vec<String> = parts
        .iter()
        .filter_map(Value::as_object)
        .map(|part| part.get("text").map_or(String::new(), py_str))
        .collect();
    texts.join(" ")
}

/// The text of an entry a person (or a queued message) put into the chat; None for everything else.
fn user_text(harness: &str, entry: &Obj) -> Option<String> {
    if harness == "codex" {
        let payload = entry.part("payload")?;
        if entry.text("type") == Some("event_msg") {
            let item = payload.part("item")?;
            return (item.text("type") == Some("UserMessage"))
                .then(|| joined_parts(item.list("content")));
        }
        let spoken = entry.text("type") == Some("response_item")
            && payload.text("type") == Some("message")
            && payload.text("role") == Some("user");
        // context the harness adds itself starts with a tag or the project's instructions
        return spoken
            .then(|| joined_parts(payload.list("content")))
            .filter(|text| !text.starts_with('<') && !text.starts_with("# AGENTS.md"));
    }
    if harness != "claude"
        || entry.text("type") != Some("user")
        || entry.flag("isMeta")
        || entry.flag("isSidechain")
    {
        return None;
    }
    let text = match message_content(entry)? {
        Value::String(text) => text.clone(),
        Value::Array(parts) => text_parts(parts).collect::<Vec<_>>().join(" "),
        _ => return None,
    };
    let own_context = text.starts_with('<') && !text.starts_with("<command-");
    (!text.is_empty() && !text.starts_with("[Request interrupted") && !own_context).then_some(text)
}

/// The role of an entry and the turn state it leaves the session in.
fn record_kind(harness: &str, entry: &Obj) -> (Option<Role>, Option<Turn>) {
    let kind = entry.text("type");
    if harness == "codex" {
        let blank = Obj::new();
        let payload = entry.part("payload").unwrap_or(&blank);
        return match (kind, payload.text("type")) {
            (Some("event_msg"), Some("task_started")) => (None, Some(Turn::Open)),
            (Some("event_msg"), Some("task_complete")) => (None, Some(Turn::Idle)),
            (Some("event_msg"), Some("turn_aborted")) => (None, Some(Turn::Interrupted)),
            (Some("response_item"), Some("message")) => {
                let agent = payload.text("role") == Some("assistant");
                (Some(if agent { Role::Agent } else { Role::Input }), None)
            }
            _ => (None, None),
        };
    }
    if harness != "claude" {
        return (None, None);
    }
    match kind {
        Some("assistant") => {
            let reason = entry
                .part("message")
                .and_then(|message| message.text("stop_reason"));
            let ended = matches!(reason, Some("end_turn" | "stop_sequence"));
            let turn = if ended { Turn::Idle } else { Turn::Open };
            (Some(Role::Agent), Some(turn))
        }
        Some("user") => {
            let is_interrupt = |text: &str| text.starts_with("[Request interrupted by user");
            let interrupted = match message_content(entry) {
                Some(Value::String(text)) => is_interrupt(text),
                Some(Value::Array(parts)) => text_parts(parts).any(|text| is_interrupt(&text)),
                _ => false,
            };
            let turn = if interrupted {
                Turn::Interrupted
            } else {
                Turn::Open
            };
            (Some(Role::Input), Some(turn))
        }
        _ => (Some(Role::Input), None),
    }
}

/// What the session record shows: size, turn state, an unlifted interrupt, and whether the
/// message `tick` and the `earlier` ones it replaced were answered.
pub fn read_session(
    harness: &str,
    record: Option<&str>,
    tick: Option<i64>,
    earlier: &[i64],
) -> Res<Session> {
    let mut found = Session {
        harness: harness.to_string(),
        alive: None,
        running: Vec::new(),
        size: None,
        turn: Turn::Unknown,
        delivered: false,
        stopped: false,
        interrupts: 0,
        inputs: 0,
        answered: Vec::new(),
    };
    let record = PathBuf::from(os_text(record.unwrap_or("")));
    if !record.is_file() {
        return Ok(found);
    }
    let any_mark = format!("[{MARK} #");
    let mark_of = |tick: i64| format!("{any_mark}{tick}]");
    let mark = tick.map(mark_of);
    let mut asked = false;
    // the replaced messages, and whether each has been read in the session
    let mut waiting: Vec<(i64, String, bool)> = earlier
        .iter()
        .map(|tick| (*tick, mark_of(*tick), false))
        .collect();
    for_entries(
        &record,
        |_| true,
        |entry| {
            let (role, turn) = record_kind(harness, entry);
            if let Some(turn) = turn {
                found.turn = turn;
            }
            if turn == Some(Turn::Interrupted) {
                found.stopped = true;
                found.interrupts += 1;
            } else if user_text(harness, entry).is_some_and(|text| !text.contains(&any_mark)) {
                found.stopped = false; // a person spoke after the interrupt
                found.inputs += 1;
            }
            let input = match role {
                Some(Role::Input) if mark.is_some() || !waiting.is_empty() => {
                    compact(&Value::Object(entry.clone()))
                }
                _ => String::new(),
            };
            let agent = role == Some(Role::Agent);
            if mark.as_ref().is_some_and(|mark| input.contains(mark)) {
                asked = true;
            } else if asked && agent {
                found.delivered = true;
            }
            for (tick, mark, read) in &mut waiting {
                if input.contains(mark.as_str()) {
                    *read = true;
                } else if *read && agent && !found.answered.contains(tick) {
                    found.answered.push(*tick);
                }
            }
        },
    )?;
    let info = fs::metadata(&record).map_err(|e| PmError::os(&e))?;
    found.size = Some(info.len());
    Ok(found)
}

/// Whether the bound chat window is still open. Codex keeps its rollout open even when idle.
fn session_alive(bound: &Obj, host: &dyn Host) -> Res<Option<bool>> {
    if let (Some("codex"), Some(record)) = (bound.text("harness"), bound.text("transcript")) {
        if Path::new(&os_text(record)).is_file() {
            let held = host.transcript_held(record, None)?;
            if held.is_some() {
                return Ok(held);
            }
        }
    }
    record_alive(Some(bound))
}

/// The session of this binding, its window included; the subagents are left to the caller.
pub fn bound_session(
    bound: &Obj,
    tick: Option<i64>,
    earlier: &[i64],
    host: &dyn Host,
) -> Res<Session> {
    let harness = bound.text("harness").unwrap_or("");
    let mut session = read_session(harness, bound.text("transcript"), tick, earlier)?;
    session.alive = session_alive(bound, host)?;
    Ok(session)
}
