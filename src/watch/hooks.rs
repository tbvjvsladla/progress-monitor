//! What the harness hooks read and write in the watch state. The campaign lock is held.

use serde_json::Value;

use crate::campaign::Campaign;
use crate::error::Res;
use crate::jsonio::{read_json, write_json};
use crate::proc::ProcTree;
use crate::py::{as_obj_mut, opt_truthy, py_str, Obj};
use crate::time::{now, stamp, stamp_now};
use crate::watch::host::Host;
use crate::watch::live::{live_gates, live_waits};
use crate::watch::session::bound_session;
use crate::watch::state::{config, load_state, save_state, seconds_between, watched, Fields};
use crate::watch::subagents::{running_subagents, subagent_call};
use crate::watch::verdict::stopped_by_user;
use crate::watch::worker::probe_worker;

const HOOK_EVIDENCE_FILE: &str = "watch-hooks.json";
/// What tells one window process from another.
const PROCESS_KEYS: [&str; 3] = ["pid", "pid_start", "pid_ns"];

/// When each hook last fired, by hook and `<harness>:<session>`.
pub fn hook_evidence(camp: &Campaign) -> Res<Value> {
    let none = Value::Object(Obj::new());
    read_json(&camp.dir.join(HOOK_EVIDENCE_FILE), Some(&none))
}

/// Record that a hook fired in a session, which `watch doctor` looks for.
pub fn hook_seen(camp: &Campaign, name: &str, harness: &str, session: &str) -> Res<()> {
    let mut evidence = hook_evidence(camp)?;
    let fired = as_obj_mut(&mut evidence)?
        .entry(name)
        .or_insert_with(|| Value::Object(Obj::new()));
    as_obj_mut(fired)?.set(&format!("{harness}:{session}"), stamp_now()?);
    write_json(&camp.dir.join(HOOK_EVIDENCE_FILE), &evidence)
}

/// When the window process of the bound session started, worked out once per process so a
/// clock change cannot move it. Without a process number (a bind inside a sandbox) the time
/// of the window known before stays.
pub fn window_opened(old: Option<&Obj>, fresh: &Obj, host: &dyn Host) -> Res<Option<String>> {
    let old = old.filter(|old| old.get("session") == fresh.get("session"));
    let known = old.and_then(|old| old.text("opened")).map(String::from);
    let Some(started) = fresh.text("pid_start") else {
        return Ok(known);
    };
    let same_process = old.is_some_and(|old| {
        PROCESS_KEYS
            .iter()
            .all(|key| old.get(*key) == fresh.get(*key))
    });
    if known.is_some() && same_process {
        return Ok(known);
    }
    let age_us = (host.process_age(started)? * 1e6).round_ties_even() as i64;
    Ok(Some(stamp(now()?.plus_us(-age_us))))
}

/// The first of these fields of a hook's input that says something.
fn given<'a>(payload: &'a Obj, keys: [&str; 2]) -> Option<&'a Value> {
    keys.iter()
        .filter_map(|key| payload.get(*key))
        .find(|value| opt_truthy(Some(value)))
}

fn is_bound_to(bound: &Obj, session: Option<&Value>) -> bool {
    session.is_some_and(|session| bound.text("session") == Some(&py_str(session)))
}

/// Keep the session record and process of the bound session current from a hook's input.
pub fn refresh_binding(camp: &Campaign, payload: &Obj, host: &dyn Host) -> Res<()> {
    if !watched(camp) {
        return Ok(());
    }
    let mut state = load_state(camp)?;
    let session = given(payload, ["session_id", "conversationId"]);
    let Some(bound) = state
        .part("bound")
        .filter(|bound| is_bound_to(bound, session))
    else {
        return Ok(());
    };
    let mut fresh = bound.clone();
    let transcript = given(payload, ["transcript_path", "transcriptPath"])
        .or_else(|| bound.get("transcript"))
        .cloned();
    fresh.set("transcript", transcript.unwrap_or(Value::Null));
    if let Some(pid) = host.harness_process(bound.text("harness").unwrap_or(""))? {
        let processes = ProcTree::default();
        fresh.set("pid", pid);
        fresh.set("pid_start", processes.process_start(&pid.to_string())?);
        fresh.set("pid_ns", processes.pid_namespace()?);
        let opened = window_opened(Some(bound), &fresh, host)?;
        fresh.set("opened", opened);
    }
    if fresh != *bound {
        state.set("bound", fresh);
        save_state(camp, &state)?;
    }
    Ok(())
}

/// Whether ticks are arriving for this chat session and an executor is usable, so the watcher takes over.
pub fn live_watcher(camp: &Campaign, session: &str) -> Res<bool> {
    if !watched(camp) {
        return Ok(false);
    }
    let state = load_state(camp)?;
    let bound_here = state
        .part("bound")
        .is_some_and(|bound| bound.text("session") == Some(session));
    let held = state.part("paused").is_some() || state.part("executor").is_some();
    let last = state.text("last_tick");
    if !bound_here || held || last.is_none() {
        return Ok(false);
    }
    let age = seconds_between(last, Some(&stamp_now()?));
    Ok(!config(camp)?.is_gap(age))
}

/// Whether the stop hook must stay quiet: live work, a worker, or a person who stopped the chat.
pub fn stop_hook_holds(camp: &Campaign, host: &dyn Host) -> Res<bool> {
    let moment = stamp_now()?;
    if !live_gates(camp, &moment)?.is_empty() {
        return Ok(true);
    }
    if !watched(camp) {
        return Ok(false);
    }
    let state = load_state(camp)?;
    let bound = state.part("bound");
    let session = bound
        .map(|bound| bound_session(bound, None, &[], host))
        .transpose()?;
    if state.part("paused").is_some() || stopped_by_user(&state, session.as_ref()) {
        return Ok(true);
    }
    if let (Some(bound), Some(session)) = (bound, &session) {
        let tracked = state.part("subagents").cloned().unwrap_or_default();
        let limits = config(camp)?;
        let (running, _) =
            running_subagents(bound, session.alive, &tracked, &moment, &limits, host)?;
        if !running.is_empty() {
            return Ok(true);
        }
    }
    if let Some(worker) = state.part("worker") {
        if worker.flag("intent") || probe_worker(camp, worker)?.running {
            return Ok(true);
        }
    }
    Ok(!live_waits(&state, &moment)?.is_empty())
}

/// Text to add to a long turn: handover notice, a due briefing, a stall nudge, or that a worker is running.
pub fn post_tool(
    camp: &mut Campaign,
    payload: &Obj,
    harness: &str,
    host: &dyn Host,
) -> Res<Option<String>> {
    if subagent_call(payload, harness)? {
        return Ok(None);
    }
    let session = given(payload, ["session_id", "conversationId"])
        .map(py_str)
        .unwrap_or_default();
    let inst_name = camp
        .dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if crate::multi::is_session_fenced(&camp.base, &inst_name, harness, &session)? {
        return Ok(Some(format!(
            "[{}] session-fenced: 이 세션의 캠페인 소유권이 종료되었다. 작업을 중단한다.",
            crate::TOOL
        )));
    }
    if let Some(notice) =
        crate::multi::handover_notice(&camp.base, &camp.paths, &inst_name, harness, &session)?
    {
        return Ok(Some(notice));
    }
    hook_seen(camp, "post_tool", harness, &session)?;
    refresh_binding(camp, payload, host)?;
    if !watched(camp) {
        return Ok(None);
    }
    let mut state = load_state(camp)?;
    if !state
        .part("bound")
        .is_some_and(|bound| bound.text("session") == Some(session.as_str()))
    {
        return Ok(None);
    }
    let mut texts = Vec::new();
    if let Some(message) = state
        .part_mut("message")
        .filter(|message| message.text("channel") == Some("hook") && !message.flag("injected"))
    {
        message.set("injected", stamp_now()?);
        texts.push(message.text("text").unwrap_or("").to_string());
    }
    if let Some(nudge) = state
        .part_mut("nudge")
        .filter(|nudge| !nudge.flag("injected"))
    {
        nudge.set("injected", stamp_now()?);
        texts.push(
            "[progress-monitor] 산출물 없이 정체다. 지금 방법을 멈추고 다른 방법을 고른다. \
             살아 있는 작업을 기다리는 중이면 `watch wait`로 등록한다."
                .to_string(),
        );
    }
    let worker = state.part("worker").map(|worker| {
        let field = |key: &str| worker.text(key).unwrap_or("").to_string();
        (field("unit"), field("identity"))
    });
    if let (Some((unit, identity)), Some(notified)) = (worker, state.part_mut("notified")) {
        if notified.text("worker") != Some(&unit) {
            notified.set("worker", unit);
            texts.push(format!(
                "[progress-monitor] 백그라운드 작업자({identity})가 도는 중이다. 같은 항목을 고치지 않는다."
            ));
        }
    }
    if texts.is_empty() {
        return Ok(None);
    }
    save_state(camp, &state)?;
    Ok(Some(texts.join("\n")))
}
