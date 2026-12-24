//! Performing the actions of a tick. Each takes the campaign lock for itself, because
//! programs outside this process are called between the steps.

use serde_json::Value;

use crate::campaign::Campaign;
use crate::commands::HeldPlace;
use crate::error::{PmError, Res};
use crate::jsonio::write_json;
use crate::py::{float_value, obj, py_str, Num, Obj};
use crate::watch::action::{Action, Channel, Outgoing, WorkerOrder};
use crate::watch::host::{call, has_program, owned, Host};
use crate::watch::ladder::{back_off, ladder_entry};
use crate::watch::live::stop_unit;
use crate::watch::notice::tell;
use crate::watch::snapshot::Item;
use crate::watch::state::{
    add_metric, drop_outbox, editing, load_state, save_state, Fields, OUTBOX_FILE,
};
use crate::watch::tick::skip_reason;
use crate::watch::units::unit_slug;
use crate::watch::worker::{
    chosen_harness, start_worker, worker_permission, worker_prompt, Failure, FailureKind,
};
use crate::watch::HARNESSES;

/// Why an action did not succeed, or None.
type Trouble = Option<String>;

pub(crate) fn queue_message(
    camp: &Campaign,
    session: &str,
    text: &str,
    host: &dyn Host,
) -> Res<Trouble> {
    if !has_program("codex") {
        return Ok(Some("codex is missing".to_string()));
    }
    let command = owned(&["codex", "queue", "--thread", session, "--message", text]);
    let done = call(&command, Some(&camp.root), host.call_timeout())?;
    let error = format!("codex queue exit {}: {}", done.code, done.stderr.trim());
    Ok((done.code != 0).then_some(error))
}

/// Open the human decision for an item the workers could not move.
fn hand_over(camp: &mut Campaign, item: &Item, tries: i64, host: &dyn Host) -> Res<Trouble> {
    let named = |name: &Option<String>| name.clone().unwrap_or_default();
    let (cell, group) = (named(&item.cell), named(&item.group));
    let place = if item.kind == "final" {
        HeldPlace::Final
    } else if item.kind.starts_with("gate-") {
        HeldPlace::Group(&group)
    } else {
        HeldPlace::Cell(&cell)
    };
    let question = format!(
        "자동 재개 {tries}회가 강한 진척 없이 끝났다: {}. 어떻게 할 것인가?",
        item.text
    );
    match host.ask_person(camp, &question, place) {
        Ok(_) => Ok(None),
        Err(PmError::Refused(payload)) => Ok(payload.get("refused").map(py_str)),
        Err(err) => Err(err),
    }
}

/// The record of a worker about to start, and what it is told.
fn prepare_worker(camp: &mut Campaign, state: &Obj, order: &WorkerOrder) -> Res<(Obj, String)> {
    let item = &order.item;
    let harness = match chosen_harness(camp)?.or_else(|| order.harness.clone()) {
        Some(harness) if HARNESSES.contains(&harness.as_str()) => harness,
        _ => {
            return Err(PmError::usage(
                "watch.worker.harness must be set when no chat session is bound",
            ))
        }
    };
    worker_permission(camp, &harness)?; // a refused permission must stop the launch before any record
    let attempt = match (&item.cell, &item.phase) {
        (Some(cell), Some(phase)) => {
            let data = camp.phase(cell, phase)?;
            Some((phase.as_str(), py_str(&data["attempt"])))
        }
        _ => None,
    };
    let n = order.tick;
    let started = state.get("last_tick").cloned().unwrap_or(Value::Null);
    let worker = obj([
        (
            "unit",
            Value::from(format!("pm-worker-{}-{n}", unit_slug(camp))),
        ),
        ("identity", Value::from(item.identity.as_str())),
        ("harness", Value::from(harness)),
        ("log", Value::from(format!("logs/worker-{n}.log"))),
        ("exit", Value::from(format!("logs/worker-{n}.exit"))),
        ("started", started),
        ("active_s", float_value(0.0)),
        ("silent_s", float_value(0.0)),
        ("log_size", Value::from(0)),
        ("produced", Value::Bool(false)),
        ("strong", Value::Bool(false)),
        ("stopping", Value::Bool(false)),
        ("intent", Value::Bool(true)),
    ]);
    let prompt = worker_prompt(camp, item, order.previous.as_deref(), attempt);
    Ok((worker, prompt))
}

/// Whether the campaign or the watcher was paused or closed since the tick decided. The lock is held.
fn closed_meanwhile(camp: &mut Campaign, state: &Obj) -> Res<bool> {
    let inst_name = camp
        .dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let is_active = crate::multi::active_instances(&camp.base)?
        .iter()
        .any(|name| name == &inst_name);
    Ok(state.part("paused").is_some() || !is_active || skip_reason(camp)?.is_some())
}

fn is_of_tick(record: Option<&Obj>, tick: i64) -> bool {
    record.is_some_and(|record| record.count("tick") == tick)
}

/// A message that did not leave: give back what it consumed, and leave the chat rung for the worker.
fn undo_message(state: &mut Obj, message: &Outgoing) -> Res<()> {
    if is_of_tick(state.part("message"), message.tick) {
        state.unset(&["message"]);
        state.extend(message.undo.clone());
    }
    if is_of_tick(state.part("chat"), message.tick) {
        state.unset(&["chat"]);
    }
    let attempt = state
        .part("attempt")
        .filter(|attempt| attempt.text("rung") == Some("chat"));
    if is_of_tick(attempt, message.tick) {
        let key = attempt.and_then(|attempt| attempt.text("identity"));
        let key = key.unwrap_or("").to_string();
        ladder_entry(state, &key)?.set("chat_failed", true);
        state.unset(&["attempt"]);
    }
    Ok(())
}

fn send(camp: &mut Campaign, message: &Outgoing, host: &dyn Host) -> Res<Trouble> {
    let state = {
        let _guard = camp.lock(None)?;
        let mut state = load_state(camp)?;
        if closed_meanwhile(camp, &state)? && !message.report_only {
            undo_message(&mut state, message)?;
            save_state(camp, &state)?;
            return Ok(None);
        }
        state
    };
    match message.channel {
        Channel::Hook => return Ok(None), // the hook reads it from the state
        Channel::Listen => {
            let outbox = obj([
                ("tick", Value::from(message.tick)),
                ("message", Value::from(message.text.as_str())),
            ]);
            write_json(&camp.dir.join(OUTBOX_FILE), &Value::Object(outbox))?;
            return Ok(None);
        }
        Channel::Queue => {}
    }
    let bound = state.part("bound");
    let session = bound.and_then(|bound| bound.text("session")).unwrap_or("");
    let error = queue_message(camp, session, &message.text, host)?;
    editing(camp, |_, state| {
        if error.is_some() {
            return undo_message(state, message);
        }
        if let Some(sent) = state
            .part_mut("message")
            .filter(|sent| sent.count("tick") == message.tick)
        {
            sent.set("status", "queued");
        }
        Ok(())
    })?;
    Ok(error)
}

/// Record the intent, start the worker, record it; stop it again if the campaign closed meanwhile.
fn launch(camp: &mut Campaign, order: &WorkerOrder, host: &dyn Host) -> Res<Trouble> {
    let prepared = {
        let _guard = camp.lock(None)?;
        let mut state = load_state(camp)?;
        if closed_meanwhile(camp, &state)? {
            state.unset(&["attempt"]);
            save_state(camp, &state)?;
            return Ok(None);
        }
        let prepared = prepare_worker(camp, &state, order);
        if let Ok((worker, _)) = &prepared {
            state.set("worker", worker.clone());
            add_metric(&mut state, "worker_runs", Num::Int(1))?;
            save_state(camp, &state)?;
        }
        prepared
    };
    let (worker, prompt) = match prepared {
        Ok(prepared) => prepared,
        Err(PmError::Usage(refused)) => {
            return launch_failed(camp, FailureKind::Config, refused).map(Some)
        }
        Err(err) => return Err(err),
    };
    // a timeout here leaves the intent for the next tick to resolve
    if let Some(error) = start_worker(camp, &worker, &prompt, host.call_timeout())? {
        editing(camp, |_, state| {
            state.unset(&["worker"]);
            add_metric(state, "worker_runs", Num::Int(-1))
        })?;
        return launch_failed(camp, FailureKind::Transient, error).map(Some);
    }
    editing(camp, |camp, state| {
        let unit = worker.text("unit").unwrap_or("");
        if closed_meanwhile(camp, state)? {
            let error = stop_unit(unit);
            if error.is_some() {
                // still running: keep it on record, so later ticks stop it and start nothing
                let mut record = state.part("worker").unwrap_or(&worker).clone();
                record.set("intent", false);
                record.set("stopping", true);
                state.set("worker", record);
            } else {
                state.unset(&["worker", "attempt"]);
            }
            return Ok(error);
        }
        if let Some(current) = state
            .part_mut("worker")
            .filter(|current| current.text("unit") == Some(unit))
        {
            current.set("intent", false);
        }
        Ok(None)
    })
}

/// Record a worker that could not start as an executor failure and tell the person once.
fn launch_failed(camp: &mut Campaign, kind: FailureKind, error: String) -> Res<String> {
    let failure = Failure {
        kind,
        detail: error,
    };
    let notes = editing(camp, |_, state| {
        let mut notes = Vec::new();
        state.unset(&["attempt"]);
        let moment = state.text("last_tick").unwrap_or("").to_string();
        back_off(state, &moment, &failure, &mut notes)?;
        Ok(notes)
    })?;
    for note in notes {
        if let Action::Notify(text) = note {
            tell(camp, &text)?;
        }
    }
    Ok(failure.detail)
}

/// Stop a worker; the person is told once when it does not stop.
fn stop_worker(camp: &mut Campaign, unit: &str) -> Res<Trouble> {
    let Some(error) = stop_unit(unit) else {
        return Ok(None);
    };
    let first = editing(camp, |_, state| {
        let Some(notified) = state.part_mut("notified") else {
            return Ok(true);
        };
        let first = notified.text("stop") != Some(unit);
        notified.set("stop", unit);
        Ok(first)
    })?;
    if first {
        tell(camp, &format!("작업자를 멈추지 못했다: {unit}"))?;
    }
    Ok(Some(error))
}

fn record_delivery(camp: &mut Campaign, tick: &Value, channel: &Value) -> Res<()> {
    let _guard = camp.lock(None)?;
    let fields = vec![("tick", tick.clone()), ("channel", channel.clone())];
    let event = camp.emit("brief", fields)?;
    let mut monitor = camp.monitor()?;
    monitor.set("last_brief_utc", event["utc"].clone());
    camp.save_monitor(&monitor)
}

fn perform(camp: &mut Campaign, action: &Action, host: &dyn Host) -> Res<Trouble> {
    match action {
        Action::Send(message) => return send(camp, message, host),
        Action::StartWorker(order) => return launch(camp, order, host),
        Action::StopWorker { unit } => return stop_worker(camp, unit),
        Action::AskPerson { item, tries } => {
            let refused = hand_over(camp, item, *tries, host)?;
            if refused.is_some() {
                return Ok(refused); // no record exists, so the next tick asks again
            }
            tell(camp, &format!("자동 재개를 멈췄다: {}", item.text))?;
        }
        Action::Delivered { tick, channel } => record_delivery(camp, tick, channel)?,
        Action::MessageDropped { channel, .. } => {
            if channel.as_str() == Some(Channel::Listen.as_str()) {
                drop_outbox(camp)?;
            }
        }
        Action::Notify(text) => tell(camp, text)?,
    }
    Ok(None)
}

/// Perform each action on its own, workers last; a failing one does not stop the others.
pub fn apply(camp: &mut Campaign, actions: &[Action], host: &dyn Host) -> Res<Vec<String>> {
    let is_worker = |action: &&Action| matches!(action, Action::StartWorker(_));
    let (workers, others): (Vec<&Action>, Vec<&Action>) = actions.iter().partition(is_worker);
    let mut errors = Vec::new();
    for action in others.into_iter().chain(workers) {
        let error = match perform(camp, action, host) {
            Ok(error) => error,
            Err(err) => {
                if let Action::Send(message) = action {
                    if message.channel == Channel::Queue {
                        editing(camp, |_, state| undo_message(state, message))?;
                    }
                }
                Some(err.described())
            }
        };
        if let Some(error) = error {
            errors.push(format!("{}: {error}", action.kind()));
        }
    }
    Ok(errors)
}
