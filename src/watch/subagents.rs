//! Subagents of the chat: work that goes on after the chat's own turn ended.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::error::{PmError, Res};
use crate::jsonio::{os_text, parse_or_skip};
use crate::py::{obj, py_str, splitlines, Obj};
use crate::time::{parse_time, Moment};
use crate::watch::artifacts::tree;
use crate::watch::host::{is_rollout, Host};
use crate::watch::session::{
    for_entries, harness_home, message_content, read_session, text_parts, Turn,
};
use crate::watch::state::{seconds_between, Config, Fields};

const ENDED_STATUSES: [&str; 6] = [
    "completed",
    "failed",
    "killed",
    "stopped",
    "cancelled",
    "error",
];

/// Subagents by name, with the record each one writes.
type Records = BTreeMap<String, PathBuf>;

/// The `<task-notification>` a Claude Code record entry carries, or an empty string.
fn notification_text(entry: &Obj) -> String {
    let content = match entry.text("type") {
        Some("queue-operation") => entry.get("content"),
        Some("user") => message_content(entry),
        _ => None,
    };
    let text = match content {
        Some(Value::String(text)) => text.clone(),
        Some(Value::Array(parts)) => text_parts(parts).collect::<Vec<_>>().join("\n"),
        _ => String::new(),
    };
    if text.trim_start().starts_with("<task-notification>") {
        text
    } else {
        String::new()
    }
}

/// The text of the element `tag` that opens at the start of `text`, and what follows the element.
fn element<'a>(text: &'a str, tag: &str) -> Option<(&'a str, &'a str)> {
    let inner = text.strip_prefix(&format!("<{tag}>"))?;
    let (value, rest) = inner.split_at(inner.find('<')?);
    let rest = rest.strip_prefix(&format!("</{tag}>"))?;
    (!value.is_empty()).then_some((value, rest))
}

/// The task ids of a notification text, each with the first status before the end mark.
fn notices(mut text: &str) -> Vec<(&str, &str)> {
    let mut found = Vec::new();
    while let Some(start) = text.find("<task-id>") {
        let here = &text[start..];
        let notice = element(here, "task-id").and_then(|(task, rest)| {
            let body = &rest[..rest.find("</task-notification>").unwrap_or(rest.len())];
            let mut opens = body.match_indices("<status>");
            let (status, after) = opens.find_map(|(at, _)| element(&rest[at..], "status"))?;
            Some((task, status, after))
        });
        text = match notice {
            Some((task, status, after)) => {
                found.push((task, status));
                after
            }
            None => &here["<task-id>".len()..],
        };
    }
    found
}

/// The time of the last complete entry of a record.
fn last_time(record: &Path) -> Res<Option<Moment>> {
    if !record.is_file() {
        return Ok(None);
    }
    let raw = fs::read(record).map_err(|e| PmError::os(&e))?;
    for line in splitlines(&String::from_utf8_lossy(&raw)).into_iter().rev() {
        if let Some(Value::Object(entry)) = parse_or_skip(line)? {
            if entry.flag("timestamp") {
                return Ok(entry.text("timestamp").and_then(parse_time));
            }
        }
    }
    Ok(None)
}

/// Background agents launched by this session with no terminal notification since their last record.
pub fn claude_subagents(transcript: &str) -> Res<Records> {
    let mut launched: BTreeSet<String> = BTreeSet::new();
    let mut ended: BTreeMap<String, Option<String>> = BTreeMap::new();
    let transcript = PathBuf::from(os_text(transcript));
    for_entries(
        &transcript,
        |line| line.contains("async_launched") || line.contains("<task-notification>"),
        |entry| {
            if let Some(result) = entry.part("toolUseResult") {
                if result.text("status") == Some("async_launched") && result.flag("agentId") {
                    let agent = py_str(&result["agentId"]);
                    ended.remove(&agent);
                    launched.insert(agent);
                }
            }
            let text = notification_text(entry);
            for (task, status) in notices(&text) {
                if ENDED_STATUSES.contains(&status) {
                    let at = entry.text("timestamp").map(String::from);
                    ended.insert(task.to_string(), at);
                }
            }
        },
    )?;
    let folder = transcript.with_extension("").join("subagents");
    let mut running = Records::new();
    for agent in launched {
        let record = folder.join(os_text(&format!("agent-{agent}.jsonl")));
        if let Some(end) = ended.get(&agent) {
            let end = end.as_deref().and_then(parse_time);
            // later records: it was resumed
            let resumed =
                matches!((last_time(&record)?, end), (Some(last), Some(end)) if last > end);
            if !resumed {
                continue;
            }
        }
        running.insert(agent, record);
    }
    Ok(running)
}

/// Whether the subagent's record has a tool call with no result yet, as while it waits for a permission.
fn open_call(harness: &str, record: &Path) -> Res<bool> {
    if !record.is_file() {
        return Ok(false);
    }
    let id_of = |part: &Obj, key: &str| part.get(key).map_or("None".to_string(), py_str);
    let mut pending: BTreeSet<String> = BTreeSet::new();
    let codex_entry = |entry: &Obj, pending: &mut BTreeSet<String>| {
        let Some(payload) = entry.part("payload") else {
            return;
        };
        let kind = payload.text("type").unwrap_or("");
        if kind == "task_started" {
            pending.clear(); // calls of an earlier turn or of the forked parent
        } else if kind.ends_with("_call") {
            pending.insert(id_of(payload, "call_id"));
        } else if kind.ends_with("_call_output") {
            pending.remove(&id_of(payload, "call_id"));
        }
    };
    let claude_entry = |entry: &Obj, pending: &mut BTreeSet<String>| {
        match message_content(entry) {
            Some(Value::String(_)) => pending.clear(), // a new instruction: the agent was resumed
            Some(Value::Array(parts)) => {
                for part in parts.iter().filter_map(Value::as_object) {
                    match part.text("type") {
                        Some("tool_use") => {
                            pending.insert(id_of(part, "id"));
                        }
                        Some("tool_result") => {
                            pending.remove(&id_of(part, "tool_use_id"));
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    };
    for_entries(
        record,
        |_| true,
        |entry| {
            if harness == "codex" {
                codex_entry(entry, &mut pending);
            } else {
                claude_entry(entry, &mut pending);
            }
        },
    )?;
    Ok(!pending.is_empty())
}

/// The `session_meta` of a Codex rollout, its first line; empty while it is not written yet.
pub(crate) fn session_meta(rollout: &Path) -> Res<Obj> {
    if !rollout.is_file() {
        return Ok(Obj::new());
    }
    let file = fs::File::open(rollout).map_err(|e| PmError::os(&e))?;
    let mut raw = Vec::new();
    BufReader::new(file)
        .read_until(b'\n', &mut raw)
        .map_err(|e| PmError::os(&e))?;
    let text = String::from_utf8_lossy(&raw);
    Ok(
        match parse_or_skip(text.split('\r').next().unwrap_or(""))? {
            Some(Value::Object(entry)) if entry.text("type") == Some("session_meta") => {
                entry.part("payload").cloned().unwrap_or_default()
            }
            _ => Obj::new(),
        },
    )
}

/// The rollouts in the day folders from the day before the binding (folders use local dates) on.
fn day_rollouts(since: Option<&str>, moment: &str) -> Res<Vec<PathBuf>> {
    let (Some(first), Some(last)) = (since.and_then(parse_time), parse_time(moment)) else {
        return Err(PmError::usage("the binding has no readable time"));
    };
    let root = harness_home("CODEX_HOME", ".codex").join("sessions");
    let mut found = Vec::new();
    for shift in -1..=last.days_after(first) + 1 {
        let day = root.join(first.day_folder(shift));
        let direct = tree(&day)?.into_iter();
        found.extend(direct.filter(|path| path.parent() == Some(&day) && is_rollout(path)));
    }
    Ok(found)
}

/// Threads spawned from this session whose turn is open.
pub fn codex_subagents(bound: &Obj, moment: &str, host: &dyn Host) -> Res<Records> {
    let transcript = bound.text("transcript").unwrap_or("");
    let session = bound.text("session");
    let mut held = BTreeSet::new();
    let candidates = if host.transcript_held(transcript, Some(&mut held))? == Some(true) {
        held.iter()
            .map(|path| PathBuf::from(os_text(path)))
            .collect()
    } else {
        day_rollouts(bound.text("since"), moment)?
    };
    let mut running = Records::new();
    for path in candidates {
        let meta = session_meta(&path)?;
        let Some(child) = meta.text("id").filter(|id| !id.is_empty()) else {
            continue;
        };
        let spawned = Some(child) != session
            && (meta.text("session_id") == session || meta.text("parent_thread_id") == session);
        if spawned
            && read_session("codex", Some(&crate::jsonio::path_text(&path)), None, &[])?.turn
                == Turn::Open
        {
            running.insert(child.to_string(), path);
        }
    }
    Ok(running)
}

/// `datetime.fromtimestamp(st_mtime, utc).isoformat()`: whole seconds are written without a fraction.
fn written_at(info: &fs::Metadata) -> String {
    let seconds = info.mtime() as f64 + 1e-9 * info.mtime_nsec() as f64;
    let whole = seconds.trunc();
    let micros = ((seconds - whole) * 1e6).round_ties_even();
    let text = crate::time::stamp(Moment {
        utc_us: whole as i64 * 1_000_000 + micros as i64,
        offset_us: 0,
    });
    text.replace(".000000", "")
}

/// The subagents that count as the chat working, and what to remember about their records.
///
/// One whose record has not grown for the stall limit no longer counts, unless a tool call of
/// it has no result yet (`blocked`), which counts until the phase budget: the record of a dead
/// subagent looks the same, and it must not hold the campaign for good. None counts once the
/// window is closed. A record not seen at this size is aged by its file time, so a subagent
/// nobody has tracked (the watcher is dead) ages too. A record last written before the window
/// process started belongs to a process that is gone.
pub fn running_subagents(
    bound: &Obj,
    alive: Option<bool>,
    tracked: &Obj,
    moment: &str,
    limits: &Config,
    host: &dyn Host,
) -> Res<(Vec<String>, Obj)> {
    let (mut running, mut seen) = (Vec::new(), Obj::new());
    let transcript = bound.text("transcript").unwrap_or("");
    if alive == Some(false) || !Path::new(&os_text(transcript)).is_file() {
        return Ok((running, seen));
    }
    let harness = bound.text("harness").unwrap_or("");
    let found = match harness {
        "claude" => claude_subagents(transcript)?,
        "codex" => codex_subagents(bound, moment, host)?,
        _ => return Ok((running, seen)),
    };
    for (name, record) in found {
        let info = match fs::metadata(&record) {
            Ok(info) => Some(info).filter(fs::Metadata::is_file),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(PmError::os(&err)),
        };
        let size = info.as_ref().map_or(0, fs::Metadata::len);
        let written = info.as_ref().map_or(moment.to_string(), written_at);
        if seconds_between(Some(&written), bound.text("opened")) > 0.0 {
            continue;
        }
        let grown_at = tracked
            .part(&name)
            .filter(|known| known.get("size") == Some(&Value::from(size)))
            .and_then(|known| known.text("grown_at"))
            .map_or(written, String::from);
        let age = seconds_between(Some(&grown_at), Some(moment));
        let quiet = age >= limits.stall_s;
        let blocked = quiet && age < limits.budget_s && open_call(harness, &record)?;
        seen.set(
            &name,
            obj([
                ("size", Value::from(size)),
                ("grown_at", Value::from(grown_at)),
                ("blocked", Value::Bool(blocked)),
            ]),
        );
        if blocked || !quiet {
            running.push(name);
        }
    }
    Ok((running, seen))
}

/// Whether a hook was called inside a subagent, which is not the chat.
pub fn subagent_call(payload: &Obj, harness: &str) -> Res<bool> {
    if payload.flag("agent_id") {
        return Ok(true);
    }
    let Some(path) = payload
        .text("transcript_path")
        .filter(|path| !path.is_empty())
    else {
        return Ok(false);
    };
    if harness != "codex" {
        return Ok(false);
    }
    let path = PathBuf::from(os_text(path));
    let session = payload.get("session_id").map_or("None".to_string(), py_str);
    let own = path.file_name().is_some_and(|name| {
        name.to_string_lossy()
            .ends_with(&format!("{session}.jsonl"))
    });
    Ok(!own || session_meta(&path)?.flag("parent_thread_id"))
}
