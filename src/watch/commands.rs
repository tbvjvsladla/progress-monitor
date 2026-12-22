//! `pm watch bind|tick|alert|claim|listen|wait|pause|resume`, and what pausing and resuming
//! a campaign mean for its watcher.

use std::fs;
use std::path::Path;
use std::thread;
use std::time::Duration;

use serde_json::Value;

use crate::campaign::Campaign;
use crate::cli::Args;
use crate::commands::{parse_float, parse_int, Out};
use crate::error::{PmError, Res};
use crate::jsonio::{os_text, read_json};
use crate::paths::Paths;
use crate::proc::ProcTree;
use crate::py::{as_obj, is_plain_name, obj, Obj};
use crate::time::{parse_time, stamp_now};
use crate::watch::hooks::window_opened;
use crate::watch::host::{record_alive, Host, System};
use crate::watch::live::{live_waits, stop_unit, wait_alive};
use crate::watch::message::RELISTEN;
use crate::watch::notice::notify;
use crate::watch::session::{bound_session, find_transcript, read_session};
use crate::watch::state::{
    config, current_name, drop_outbox, editing, ledger, load_state, save_state, seconds_between,
    watched, Fields, OUTBOX_FILE,
};
use crate::watch::tick::{run_tick, skip_reason};
use crate::watch::verdict::stopped_by_user;

/// How often `watch listen` looks for a message.
const LISTEN_EVERY_S: u64 = 2;

/// The process fields of a record: number, start time, namespace.
fn process_fields(pid: Option<i64>) -> Res<[(&'static str, Value); 3]> {
    let processes = ProcTree::default();
    let start = match pid {
        Some(pid) => processes.process_start(&pid.to_string())?,
        None => None,
    };
    Ok([
        ("pid", Value::from(pid)),
        ("pid_start", Value::from(start)),
        ("pid_ns", Value::from(processes.pid_namespace()?)),
    ])
}

/// `--pid`, where zero means none.
fn given_pid(args: &Args) -> Res<Option<i64>> {
    let pid = args.opt("--pid").map(parse_int).transpose()?;
    Ok(pid.filter(|pid| *pid != 0))
}

/// The session id the harness gives its own child processes.
fn own_session(harness: &str) -> Option<String> {
    let variable = match harness {
        "codex" => "CODEX_THREAD_ID",
        "claude" => "CLAUDE_CODE_SESSION_ID",
        _ => return None,
    };
    std::env::var(variable).ok()
}

pub fn cmd_bind(camp: &mut Campaign, args: &Args) -> Out {
    let harness = args.opt("--harness").unwrap_or("");
    let given = args.opt("--session").map(String::from);
    let session = given
        .filter(|session| !session.is_empty())
        .or_else(|| own_session(harness))
        .filter(|session| !session.is_empty())
        .ok_or_else(|| {
            PmError::usage(
                "watch bind needs --session (or run it inside the session, which sets CODEX_THREAD_ID for \
                 Codex and CLAUDE_CODE_SESSION_ID for Claude Code)",
            )
        })?;
    let pid = match given_pid(args)? {
        None => System.harness_process(harness)?,
        pid => pid,
    };
    let mut bound = obj([
        ("harness", Value::from(harness)),
        ("session", Value::from(session.as_str())),
        (
            "transcript",
            Value::from(find_transcript(harness, &session)?),
        ),
    ]);
    bound.extend(obj(process_fields(pid)?));
    bound.set("since", stamp_now()?);
    editing(camp, |camp, state| {
        let opened = window_opened(state.part("bound"), &bound, &System)?;
        bound.set("opened", opened);
        state.set("bound", bound.clone());
        state.unset(&["message", "transcript", "writer", "nudge", "last_delivery"]);
        state.set("resumed_interrupts", 0);
        state.unset(&["chat"]);
        state.set("dry", Vec::<Value>::new());
        state.set("subagents", Obj::new());
        state.set("earlier", Vec::<Value>::new());
        save_state(camp, state)?;
        drop_outbox(camp)?;
        let mut monitor = camp.monitor()?;
        monitor.set("session", session);
        camp.save_monitor(&monitor)
    })?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("bound", Value::Object(bound)),
    ]))
}

/// `watch tick` and `watch alert` as a timer calls them: a paused or closed campaign is not an error.
pub fn scheduled(base: &Path, executor: &str, paths: &Paths, args: &Args, alert: bool) -> Out {
    let current = current_name(base)?;
    let name = args
        .opt("--instance")
        .filter(|name| !name.is_empty())
        .unwrap_or(&current);
    if alert {
        let instance = base.join(os_text(name));
        if !is_plain_name(name) || !instance.is_dir() {
            return Err(PmError::usage(
                "watch alert: no campaign instance to report about",
            ));
        }
        let sent = notify(&instance, &format!("감시 점검이 실패했다: {name}"))?;
        return Ok(obj([
            ("ok", Value::Bool(sent)),
            ("alerted", Value::from(name)),
        ]));
    }
    if current.is_empty() || name != current {
        return Ok(obj([
            ("ok", Value::Bool(true)),
            ("skipped", Value::from("inactive")),
        ]));
    }
    let mut camp = Campaign::open(base, executor, paths)?;
    run_tick(&mut camp, args.flag("--dry-run"), &System)
}

/// A paused campaign has no worker: stop the unit this watcher started. The campaign lock is held.
pub fn on_pause(camp: &Campaign) -> Res<()> {
    if !watched(camp) {
        return Ok(());
    }
    let mut state = load_state(camp)?;
    if let Some(worker) = state.part("worker") {
        if let Some(error) = stop_unit(worker.text("unit").unwrap_or("")) {
            return Err(PmError::refused(
                "worker-not-stopped",
                vec![("error", Value::from(error))],
            ));
        }
    }
    state.unset(&[
        "worker", "attempt", "writer", "message", "nudge", "idle", "chat",
    ]);
    save_state(camp, &state)?;
    drop_outbox(camp)
}

/// Time spent paused is neither a stall nor idle time. The campaign lock is held.
pub fn on_resume(camp: &Campaign) -> Res<()> {
    if !watched(camp) {
        return Ok(());
    }
    let mut state = load_state(camp)?;
    state.set("floor", stamp_now()?);
    state.set("had_work", false);
    state.unset(&["last_tick", "idle"]);
    save_state(camp, &state)
}

/// Whether the bound chat only hears through `watch listen` and none is waiting.
pub fn needs_listener(state: &Obj) -> Res<bool> {
    let only_listens = state
        .part("bound")
        .is_some_and(|bound| bound.text("harness") != Some("codex"));
    Ok(only_listens && record_alive(state.part("listener"))? != Some(true))
}

pub fn cmd_claim(camp: &mut Campaign, args: &Args) -> Out {
    let tick = parse_int(args.pos(0))?;
    let unheard = editing(camp, |camp, state| {
        if let Some(paused) = state.part("paused") {
            let reason = paused.get("reason").cloned().unwrap_or(Value::Null);
            return Err(PmError::refused("watch-paused", vec![("reason", reason)]));
        }
        if let Some(bound) = state.part("bound") {
            let session = bound_session(bound, None, &[], &System)?;
            if stopped_by_user(state, Some(&session)) {
                let hint = Value::from("a person's input or `watch resume` lifts it");
                return Err(PmError::refused("user-stopped", vec![("hint", hint)]));
            }
        }
        if let Some(worker) = state.part("worker") {
            let unit = worker.get("unit").cloned().unwrap_or(Value::Null);
            return Err(PmError::refused("worker-running", vec![("unit", unit)]));
        }
        let limits = config(camp)?;
        let valid_for = limits.period_s.unwrap_or(0.0).max(limits.stall_s);
        let moment = stamp_now()?;
        let asked = state.part("attempt").is_some_and(|attempt| {
            attempt.text("rung") == Some("chat")
                && attempt.count("tick") == tick
                && seconds_between(attempt.text("at"), Some(&moment)) < valid_for
        });
        if !asked {
            let expired = vec![("tick", Value::from(tick))];
            return Err(PmError::refused("claim-expired", expired));
        }
        let writer = obj([
            ("kind", Value::from("chat")),
            ("tick", Value::from(tick)),
            ("since", Value::from(stamp_now()?)),
        ]);
        state.set("writer", writer);
        if let Some(chat) = state
            .part_mut("chat")
            .filter(|chat| chat.count("tick") == tick)
        {
            chat.set("claimed", true);
        }
        needs_listener(state)
    })?;
    let mut reply = obj([
        ("ok", Value::Bool(true)),
        ("writer", Value::from("chat")),
        ("tick", Value::from(tick)),
    ]);
    if unheard {
        reply.set("listen", RELISTEN);
    }
    Ok(reply)
}

/// Take the message in the outbox if it is the current one; a stale one is thrown away.
fn take_message(camp: &mut Campaign) -> Res<Option<Obj>> {
    let outbox = camp.dir.join(OUTBOX_FILE);
    let _guard = camp.lock(None)?;
    let data = read_json(&outbox, None)?;
    let data = as_obj(&data)?;
    let mut state = load_state(camp)?;
    fs::remove_file(&outbox).map_err(|e| PmError::os(&e))?;
    let Some(message) = state.part_mut("message").filter(|message| {
        message.text("channel") == Some("listen") && message.get("tick") == data.get("tick")
    }) else {
        return Ok(None);
    };
    // taken, not yet seen in the session: the next due briefing may go out
    message.set("status", "handed");
    save_state(camp, &state)?;
    Ok(Some(data.clone()))
}

/// Wait until a message for this session is there, print it and end.
pub fn cmd_listen(camp: &mut Campaign, args: &Args) -> Out {
    let timeout = args.opt("--timeout-s").map(parse_float).transpose()?;
    let me = i64::from(std::process::id());
    let listener = obj(process_fields(Some(me))?);
    editing(camp, |_, state| {
        state.set("listener", listener);
        Ok(())
    })?;
    let mut waited = 0;
    loop {
        if camp.dir.join(OUTBOX_FILE).is_file() {
            if let Some(data) = take_message(camp)? {
                let mut reply = obj([("ok", Value::Bool(true))]);
                reply.extend(data);
                return Ok(reply);
            }
        }
        let closed = if camp.base.join("ACTIVE").is_file() {
            skip_reason(camp)?
        } else {
            Some("inactive")
        };
        let timed_out = timeout.is_some_and(|limit| waited as f64 >= limit);
        if closed.is_some() || timed_out {
            return Ok(obj([
                ("ok", Value::Bool(true)),
                ("message", Value::Null),
                ("ended", Value::from(closed.unwrap_or("timeout"))),
            ]));
        }
        thread::sleep(Duration::from_secs(LISTEN_EVERY_S));
        waited += LISTEN_EVERY_S;
        camp.reload()?;
    }
}

pub fn cmd_wait(camp: &mut Campaign, args: &Args) -> Out {
    let until = args.opt("--until").unwrap_or("");
    if parse_time(until).is_none() {
        return Err(PmError::usage(
            "watch wait --until needs an ISO time with a time zone",
        ));
    }
    let pid = args.opt("--pid").map(parse_int).transpose()?;
    let [number, start, namespace] = process_fields(pid)?;
    let entry = obj([
        ("until", Value::from(until)),
        ("reason", Value::from(args.opt("--reason"))),
        ("cell", Value::from(args.opt("--cell"))),
        ("unit", Value::from(args.opt("--unit"))),
        number,
        start,
        namespace,
    ]);
    if !wait_alive(&entry)? || seconds_between(Some(&stamp_now()?), Some(until)) <= 0.0 {
        let hint = Value::from("the process or unit must be running and --until ahead");
        return Err(PmError::refused(
            "wait-target-not-live",
            vec![("hint", hint)],
        ));
    }
    editing(camp, |_, state| {
        let mut waits = live_waits(state, &stamp_now()?)?;
        waits.push(Value::Object(entry.clone()));
        state.set("waits", waits);
        Ok(())
    })?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("wait", Value::Object(entry)),
    ]))
}

/// Write what a person decided about the watcher to its ledger, and the answer of the command.
fn switched(camp: &Campaign, word: &str, reason: &str) -> Out {
    let entry = obj([
        ("watch", Value::from(word)),
        ("reason", Value::from(reason)),
    ]);
    ledger(&camp.dir, entry)?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("watch", Value::from(word)),
    ]))
}

pub fn cmd_pause(camp: &mut Campaign, args: &Args) -> Out {
    let reason = args.opt("--reason").unwrap_or("");
    editing(camp, |camp, state| {
        let paused = obj([
            ("reason", Value::from(reason)),
            ("utc", Value::from(stamp_now()?)),
        ]);
        state.set("paused", paused);
        let is = |record: Option<&Obj>, key: &str, word: &str| {
            record.is_some_and(|record| record.text(key) == Some(word))
        };
        if !is(state.part("message"), "channel", "queue") {
            state.unset(&["message"]); // a queued one cannot be taken back; its claim is refused
        }
        if is(state.part("attempt"), "rung", "chat") {
            state.unset(&["attempt"]);
        }
        state.unset(&["writer", "nudge"]);
        save_state(camp, state)?;
        drop_outbox(camp)
    })?;
    switched(camp, "paused", reason)
}

pub fn cmd_resume(camp: &mut Campaign, args: &Args) -> Out {
    editing(camp, |_, state| {
        if let Some(bound) = state.part("bound") {
            let harness = bound.text("harness").unwrap_or("");
            let session = read_session(harness, bound.text("transcript"), None, &[])?;
            state.set("resumed_interrupts", session.interrupts);
        }
        state.unset(&["paused", "executor", "idle", "chat"]);
        state.set("ladder", Obj::new());
        state.set("floor", stamp_now()?);
        state.set("dry", Vec::<Value>::new());
        Ok(())
    })?;
    switched(camp, "resumed", args.opt("--reason").unwrap_or(""))
}
