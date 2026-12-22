//! The verdict of one tick, from the prior state and a snapshot.

use std::collections::BTreeSet;
use std::path::Path;

use serde_json::Value;

use crate::error::Res;
use crate::py::{float_value, obj, py_str, Num, Obj};
use crate::watch::action::Action;
use crate::watch::ladder::{
    chat_working, claimed_turn_open, counted_seconds, delegated, judge_attempt, plan_resume,
    settle_chat, Progress, REQUESTED,
};
use crate::watch::message::{plan_message, settle_message};
use crate::watch::session::{Session, Turn};
use crate::watch::snapshot::Snapshot;
use crate::watch::state::{add_metric, seconds_between, Fields};

/// States in which nobody is expected to deliver.
const QUIET_STATES: [&str; 4] = ["waiting-live", "user-stopped", "waiting-human", "complete"];
/// A timer fires a little early or late; this much of a tick counts as one.
const IDLE_SLACK: f64 = 0.9;
/// How many changes the next briefing names.
const KEPT_CHANGES: usize = 20;

fn is_quiet(state: &Obj) -> bool {
    state
        .text("state")
        .is_some_and(|word| QUIET_STATES.contains(&word))
}

fn add_changes(state: &mut Obj, new: impl IntoIterator<Item = String>) {
    let mut changes = state.list("changes").to_vec();
    changes.extend(new.into_iter().map(Value::from));
    changes.drain(..changes.len().saturating_sub(KEPT_CHANGES));
    state.set("changes", changes);
}

/// The files whose mark differs from the last tick's; none on the first look.
fn changed_files<'a>(state: &Obj, snap: &'a Snapshot) -> Vec<&'a String> {
    let Some(before) = state.part("signature") else {
        return Vec::new();
    };
    snap.signature
        .iter()
        .filter(|(path, mark)| before.get(*path) != Some(*mark))
        .map(|(path, _)| path)
        .collect()
}

/// Record new artifacts and idle time.
fn account_progress(state: &mut Obj, snap: &Snapshot) -> Res<Progress> {
    let moment = snap.now.as_str();
    let elapsed = seconds_between(state.text("last_tick"), Some(moment));
    let weak = changed_files(state, snap);
    let first_look = state["seen"].is_null();
    let mut seen: BTreeSet<String> = state.list("seen").iter().map(py_str).collect();
    let strong: Vec<String> = snap
        .tokens
        .iter()
        .filter(|token| !first_look && !seen.contains(*token))
        .cloned()
        .collect();
    let progress = Progress {
        artifact: !weak.is_empty() || !strong.is_empty(),
        strong: !strong.is_empty(),
    };
    if state.flag("had_work") && !progress.artifact && !is_quiet(state) {
        let idle = Num::Float(counted_seconds(state, snap));
        add_metric(state, "idle_seconds", idle)?;
    }
    state.set("signature", snap.signature.clone());
    seen.extend(snap.tokens.iter().cloned());
    state.set("seen", seen.into_iter().collect::<Vec<_>>());
    if !state.flag("baseline") {
        state.set("baseline", moment);
    }
    if state["events_seen"].is_null() {
        state.set("events_seen", snap.brief_events);
    }
    if progress.artifact {
        state.set("progress_at", moment);
        let files = weak.iter().map(|path| {
            let name = Path::new(path.as_str()).file_name().unwrap_or_default();
            format!("파일 {}", name.to_string_lossy())
        });
        add_changes(state, strong.into_iter().chain(files));
        state.unset(&["executor", "nudge"]);
        credit_chat(state, progress.strong);
        if let Some(since) = state.text("stalled_since") {
            let lost = seconds_between(Some(since), Some(moment));
            add_metric(state, "recoveries", Num::Int(1))?;
            add_metric(state, "recovery_seconds", Num::Float(lost))?;
            state.unset(&["stalled_since"]);
        }
    }
    if progress.strong {
        state.set("strong_at", moment);
    }
    if snap.config.is_gap(elapsed) {
        let minutes = (elapsed / 60.0).floor() as i64;
        add_changes(state, [format!("점검 공백 {minutes}분")]);
    }
    Ok(progress)
}

/// Without a worker the artifacts are the chat's or a person's: the chat may be woken again.
fn credit_chat(state: &mut Obj, strong: bool) {
    if state.part("worker").is_some() {
        return;
    }
    if let Some(ladder) = state.part_mut("ladder") {
        for entry in ladder.values_mut().filter_map(Value::as_object_mut) {
            entry.set("chat_failed", false);
        }
    }
    if strong {
        state.set("dry", Vec::<Value>::new());
    }
}

/// Remember when the session record last grew.
fn track_transcript(state: &mut Obj, snap: &Snapshot) {
    let Some(session) = &snap.session else {
        return;
    };
    let size = session.size.map_or(Value::Null, Value::from);
    let known = state
        .part("transcript")
        .and_then(|transcript| transcript.get("size"));
    if known.unwrap_or(&Value::Null) != &size {
        let grown_at = Value::from(snap.now.as_str());
        state.set("transcript", obj([("size", size), ("grown_at", grown_at)]));
    }
}

/// End the claim of a chat that is gone or has finished its turn.
fn settle_writer(state: &mut Obj, snap: &Snapshot) {
    let Some(writer) = state.part("writer") else {
        return;
    };
    let session = snap.session.as_ref();
    let at_work = session.is_some_and(|session| {
        session.present()
            && (matches!(session.turn, Turn::Open | Turn::Unknown) || delegated(Some(session)))
    });
    // a turn that cannot be read (agy): the claim ends after the stall limit without any artifact
    let claimed_at = writer.text("since");
    let progress_at = state.text("progress_at");
    let since = if seconds_between(claimed_at, progress_at) > 0.0 {
        progress_at
    } else {
        claimed_at
    };
    let unseen = session.is_some_and(|session| session.turn == Turn::Unknown)
        && seconds_between(since, Some(&snap.now)) >= snap.config.stall_s;
    if !at_work || unseen {
        state.unset(&["writer"]);
    }
}

/// An interrupt in a live chat that neither a person's later input nor `watch resume` has lifted.
pub fn stopped_by_user(state: &Obj, session: Option<&Session>) -> bool {
    session.is_some_and(|session| {
        session.present()
            && session.stopped
            && session.interrupts > state.count("resumed_interrupts")
    })
}

/// Seconds since the last progress of a kind, counted from the latest of the floors after it.
fn quiet_since(state: &Obj, moment: &str, progress: &str, floors: &[&str]) -> f64 {
    let mut anchor = state.text(progress).or(state.text("baseline"));
    for floor in floors {
        let floor = state.text(floor);
        if seconds_between(anchor, floor) > 0.0 {
            anchor = floor;
        }
    }
    seconds_between(anchor, Some(moment))
}

/// Seconds without any artifact.
fn without_artifact(state: &Obj, moment: &str) -> f64 {
    quiet_since(state, moment, "progress_at", &["floor"])
}

/// Why nobody can work on the campaign now, or that there is nothing to do.
fn held(state: &Obj, snap: &Snapshot) -> Option<(&'static str, String)> {
    let shown = |record: &Obj, key: &str| record.get(key).map_or("None".to_string(), py_str);
    if let Some(paused) = state.part("paused") {
        let why = format!("watch pause: {}", shown(paused, "reason"));
        return Some(("user-stopped", why));
    }
    if stopped_by_user(state, snap.session.as_ref()) {
        let why = "마지막 턴이 중단됐고 그 뒤 사용자의 입력이 없다";
        return Some(("user-stopped", why.to_string()));
    }
    if let Some(executor) = state.part("executor") {
        let retry_at = executor.text("retry_at");
        if retry_at.is_none() || seconds_between(Some(&snap.now), retry_at) > 0.0 {
            let why = format!(
                "{} 실패 {}회, 다음 시도 {}",
                shown(executor, "kind"),
                shown(executor, "failures"),
                retry_at.unwrap_or("없음(사람이 고쳐야 한다)")
            );
            return Some(("executor-down", why));
        }
    }
    if !snap.live.is_empty() {
        return Some(("waiting-live", snap.live.join(", ")));
    }
    if !snap.items.is_empty() || state.part("worker").is_some() {
        return None;
    }
    Some(if snap.waiting.is_empty() {
        ("complete", "남은 할 일이 없다".to_string())
    } else {
        let why = format!("결정 {}건을 기다린다", snap.waiting.len());
        ("waiting-human", why)
    })
}

/// The one state word of this tick and why; only artifacts ever give a progress word.
fn classify(state: &Obj, snap: &Snapshot, resumed: bool) -> (&'static str, String) {
    if let Some(verdict) = held(state, snap) {
        return verdict;
    }
    if resumed {
        let why = "재개 요청 뒤에 새 산출물이 생겼다";
        return ("resumed", why.to_string());
    }
    let (moment, limits) = (Some(snap.now.as_str()), &snap.config);
    let session = snap.session.as_ref();
    let long_claim = claimed_turn_open(state, session)
        && state.part("attempt").is_some_and(|attempt| {
            seconds_between(attempt.text("at"), moment) >= limits.patience_s()
        });
    let unanswered_worker = state
        .part("worker")
        .is_some_and(|worker| !worker.flag("produced"));
    if (state.part("attempt").is_some() && !long_claim) || unanswered_worker {
        let (word, why) = REQUESTED;
        return (word, why.to_string());
    }
    let stall_minutes = limits.stall_minutes();
    let grown_at = state
        .part("transcript")
        .and_then(|transcript| transcript.text("grown_at"));
    let in_turn = session.is_some_and(|session| session.present() && session.turn == Turn::Open);
    if in_turn && seconds_between(grown_at, moment) >= limits.stall_s {
        let why = format!("채팅의 턴이 열린 채 {stall_minutes}분 넘게 기록이 늘지 않았다");
        return ("turn-silent", why);
    }
    let idle = state.part("idle").is_some_and(|idle| {
        seconds_between(idle.text("since"), moment) >= IDLE_SLACK * limits.tick_s
    });
    if idle {
        let why = "아무도 일하고 있지 않다(채팅의 턴이 끝났거나 창이 없고, 작업자와 살아 있는 대기가 없다)";
        return ("stalled", why.to_string());
    }
    if without_artifact(state, &snap.now) >= limits.stall_s {
        let why = format!("{stall_minutes}분 넘게 새 산출물이 없다");
        return ("stalled", why);
    }
    let without_strong = quiet_since(state, &snap.now, "strong_at", &["floor", "attempt_floor"]);
    if without_strong >= limits.budget_s {
        let why = "단계 예산 동안 통과한 단계·검사·커밋이 없다";
        return ("stalled", why.to_string());
    }
    let progress_at = state.text("progress_at");
    if progress_at.is_some() && seconds_between(progress_at, moment) < limits.stall_s {
        let why = "정체 기준 안에 산출물이 바뀌었다";
        return ("progressing", why.to_string());
    }
    ("unproven", "아직 확인된 산출물이 없다".to_string())
}

/// Since when nobody has been working; a turn, a worker, a wait, a stop or a person's input restarts it.
fn track_idle(state: &mut Obj, snap: &Snapshot) {
    let session = snap.session.as_ref();
    let in_turn = session.is_some_and(|session| {
        session.present() && matches!(session.turn, Turn::Open | Turn::Unknown)
    });
    let working = in_turn
        || delegated(session)
        || state.part("worker").is_some()
        || !snap.live.is_empty()
        || state.part("paused").is_some()
        || stopped_by_user(state, session);
    let inputs = session.map_or(0, |session| session.inputs);
    let same_idle = state
        .part("idle")
        .is_some_and(|idle| idle.count("inputs") == inputs);
    if working || snap.items.is_empty() {
        state.unset(&["idle"]);
    } else if !same_idle {
        let since = Value::from(snap.now.as_str());
        let idle = obj([("since", since), ("inputs", Value::from(inputs))]);
        state.set("idle", idle);
    }
}

/// Tell the person once about subagents that seem to wait for a permission; true while there are any.
fn report_blocked(state: &mut Obj, snap: &Snapshot, actions: &mut Vec<Action>) -> bool {
    let is_blocked = |seen: &Value| seen.as_object().is_some_and(|seen| seen.flag("blocked"));
    let blocked: Vec<Value> = snap
        .subagents
        .iter()
        .filter(|(_, seen)| is_blocked(seen))
        .map(|(name, _)| Value::from(name.as_str()))
        .collect();
    let any = !blocked.is_empty();
    if let Some(notified) = state.part_mut("notified") {
        let told = notified.list("blocked");
        if blocked.iter().any(|name| !told.contains(name)) {
            actions.push(Action::Notify(format!(
                "서브에이전트의 도구 호출이 {}분 넘게 결과가 없다. 권한 확인을 기다리는지 채팅창을 확인한다",
                snap.config.stall_minutes()
            )));
        }
        notified.set("blocked", blocked);
    }
    any
}

/// A chat that keeps talking without artifacts is told once to change course, then the person is told.
fn watch_live_chat(state: &mut Obj, snap: &Snapshot, actions: &mut Vec<Action>) {
    let moment = snap.now.as_str();
    let stall_s = snap.config.stall_s;
    let blocked = report_blocked(state, snap, actions);
    if blocked || !chat_working(snap.session.as_ref()) || is_quiet(state) {
        state.unset(&["nudge"]);
        return;
    }
    let stalled =
        state.text("state") == Some("stalled") && without_artifact(state, moment) >= stall_s;
    if let Some(nudge) = state.part_mut("nudge") {
        let waited = seconds_between(nudge.text("since"), Some(moment));
        if !nudge.flag("notified") && waited >= stall_s {
            nudge.set("notified", true);
            let text = "채팅의 턴이 산출물 없이 계속 돈다. 채팅창을 확인한다";
            actions.push(Action::Notify(text.to_string()));
        }
    } else if stalled {
        let nudge = obj([
            ("since", Value::from(moment)),
            ("injected", Value::Null),
            ("notified", Value::Bool(false)),
        ]);
        state.set("nudge", nudge);
    }
}

/// Tell the person once about a silent turn or an interrupt.
fn report_session(state: &mut Obj, snap: &Snapshot, actions: &mut Vec<Action>) {
    if state.part("paused").is_some() {
        return;
    }
    let seen = match state.text("state") {
        Some("user-stopped") => snap
            .session
            .as_ref()
            .map(|session| session.interrupts.to_string()),
        Some("turn-silent") => state
            .part("transcript")
            .and_then(|transcript| transcript.get("size"))
            .map(py_str),
        _ => return,
    };
    let word = state.text("state").unwrap_or("None");
    let mark = format!("{word}:{}", seen.as_deref().unwrap_or("None"));
    let text = format!("{word}: {}", state.text("reason").unwrap_or("None"));
    if let Some(notified) = state.part_mut("notified") {
        if notified.text("session") != Some(&mark) {
            notified.set("session", mark);
            actions.push(Action::Notify(text));
        }
    }
}

/// Keep the ladder's accounts of items that are still to do or being worked on.
fn drop_settled_items(state: &mut Obj, snap: &Snapshot) {
    let active = state
        .part("attempt")
        .or(state.part("worker"))
        .and_then(|request| request.text("identity"));
    let open = |key: &str| {
        active == Some(key) || snap.items.iter().any(|item| item.identity.as_str() == key)
    };
    let kept: Obj = state
        .part("ladder")
        .into_iter()
        .flatten()
        .filter(|(key, _)| open(key))
        .map(|(key, entry)| (key.clone(), entry.clone()))
        .collect();
    state.set("ladder", kept);
}

/// The next watch state and the actions of one tick.
pub fn decide(prior: &Obj, snap: &Snapshot) -> Res<(Obj, Vec<Action>)> {
    let mut state = prior.clone();
    let moment = snap.now.as_str();
    state.set("subagents", snap.subagents.clone());
    let mut actions: Vec<Action> = state
        .list("notices")
        .iter()
        .map(|text| Action::Notify(py_str(text)))
        .collect();
    let tick = state.count("tick") + 1;
    let progress = account_progress(&mut state, snap)?;
    track_transcript(&mut state, snap);
    settle_message(&mut state, snap, &mut actions);
    settle_writer(&mut state, snap);
    let by_others = progress.strong && state.part("worker").is_none();
    settle_chat(&mut state, snap, by_others)?;
    let resumed = judge_attempt(&mut state, snap, progress, &mut actions)?;
    drop_settled_items(&mut state, snap);
    track_idle(&mut state, snap);
    let (word, reason) = classify(&state, snap, resumed);
    state.set("state", word);
    state.set("reason", reason);
    let asked_chat = state
        .part("attempt")
        .is_some_and(|attempt| attempt.text("rung") == Some("chat"));
    if word == "user-stopped" && asked_chat {
        state.unset(&["attempt"]);
    }
    if matches!(word, "waiting-live" | "user-stopped" | "waiting-human") {
        state.set("floor", moment);
    }
    if word == "stalled" && state["stalled_since"].is_null() {
        state.set("stalled_since", moment);
        add_metric(&mut state, "stalls", Num::Int(1))?;
    }
    watch_live_chat(&mut state, snap, &mut actions);
    let resume = !matches!(word, "user-stopped" | "executor-down")
        && plan_resume(&mut state, snap, tick, &mut actions)?;
    report_session(&mut state, snap, &mut actions);
    plan_message(&mut state, snap, tick, resume, &mut actions);
    state.set("tick", tick);
    state.set("last_tick", moment);
    state.set("had_work", !snap.items.is_empty());
    let tick_minutes = snap.config.tick_s / 60.0;
    state.set("tick_minutes", float_value(tick_minutes));
    Ok((state, actions))
}
