//! The resume ladder: per item, the chat is asked first, then a worker, then a person.

use serde_json::Value;

use crate::error::{PmError, Res};
use crate::py::{float_value, obj, Num, Obj};
use crate::time::{parse_time, stamp};
use crate::watch::action::{Action, Channel, WorkerOrder};
use crate::watch::message::channel_of;
use crate::watch::session::{Session, Turn};
use crate::watch::snapshot::{Item, Snapshot};
use crate::watch::state::{add_metric, seconds_between, Fields};
use crate::watch::worker::{Failure, FailureKind, Probe};

const BACKOFF_MINUTES: [i64; 4] = [10, 20, 40, 60];
/// Worker attempts without any artifact before a person is asked.
const NOOP_LIMIT: i64 = 2;
/// Worker attempts without strong progress before a person is asked.
const TRY_LIMIT: i64 = 3;
/// Chat resumes of one item that end without strong progress before a worker takes it.
const CHAT_LIMIT: i64 = 3;
/// Different items in a row the chat ended dry on before later ones skip it.
const DRY_ITEMS: usize = 2;
const DETAIL_CHARS: usize = 120;

/// The state word and reason of a running resume request.
pub const REQUESTED: (&str, &str) = ("resume-requested", "재개를 요청했고 새 산출물은 아직 없다");

/// The ladder's account of one item, started when there is none.
pub fn ladder_entry<'a>(state: &'a mut Obj, key: &str) -> Res<&'a mut Obj> {
    state
        .part_mut("ladder")
        .map(|ladder| {
            ladder.entry(key).or_insert_with(|| {
                Value::Object(obj([
                    ("chat_failed", Value::Bool(false)),
                    ("noop", Value::from(0)),
                    ("tries", Value::from(0)),
                    ("previous", Value::Null),
                ]))
            })
        })
        .and_then(Value::as_object_mut)
        .ok_or_else(|| PmError::usage("watch.json: malformed ladder"))
}

fn forget(state: &mut Obj, key: &str) {
    if let Some(ladder) = state.part_mut("ladder") {
        ladder.shift_remove(key);
    }
}

/// Record an executor failure; the person is told about the first one of a row.
pub fn back_off(
    state: &mut Obj,
    moment: &str,
    failure: &Failure,
    actions: &mut Vec<Action>,
) -> Res<()> {
    let previous = state.part("executor").map(|down| down.count("failures"));
    let count = previous.unwrap_or(0) + 1;
    let step = (count.max(1) as usize).min(BACKOFF_MINUTES.len()) - 1;
    let retry = match failure.kind {
        FailureKind::Auth | FailureKind::Config => Value::Null,
        FailureKind::Transient => {
            let now = parse_time(moment)
                .ok_or_else(|| PmError::usage(format!("not a time: {moment}")))?;
            Value::from(stamp(now.plus_us(BACKOFF_MINUTES[step] * 60_000_000)))
        }
    };
    state.set(
        "executor",
        obj([
            ("kind", Value::from(failure.kind.as_str())),
            ("failures", Value::from(count)),
            ("retry_at", retry),
            ("detail", Value::from(failure.detail.as_str())),
        ]),
    );
    if previous.is_none() {
        let detail: String = failure.detail.chars().take(DETAIL_CHARS).collect();
        actions.push(Action::Notify(format!(
            "실행자를 쓸 수 없다({}): {detail}",
            failure.kind.as_str()
        )));
    }
    Ok(())
}

/// Whether subagents of the chat run, whatever its own turn says.
pub fn delegated(session: Option<&Session>) -> bool {
    session.is_some_and(|session| session.present() && !session.running.is_empty())
}

pub fn chat_working(session: Option<&Session>) -> bool {
    delegated(session)
        || session.is_some_and(|session| session.present() && session.turn == Turn::Open)
}

/// Whether the chat that claimed the running attempt is still at work.
pub fn claimed_turn_open(state: &Obj, session: Option<&Session>) -> bool {
    match (state.part("attempt"), state.part("writer")) {
        (Some(attempt), Some(writer)) => {
            writer.count("tick") == attempt.count("tick") && chat_working(session)
        }
        _ => false,
    }
}

/// Whether the last delivery was the message of this request.
fn was_delivered(state: &Obj, request: &Obj) -> bool {
    state
        .part("last_delivery")
        .is_some_and(|delivery| delivery.count("tick") == request.count("tick"))
}

/// Whether a chat ended its turn on registered live work; the same item may do so [`CHAT_LIMIT`] times.
fn left_waiting(state: &mut Obj, snap: &Snapshot, key: &str) -> Res<bool> {
    if snap.live.is_empty() {
        return Ok(false);
    }
    let entry = ladder_entry(state, key)?;
    let waits = entry.count("chat_waits") + 1;
    entry.set("chat_waits", waits);
    Ok(waits <= CHAT_LIMIT)
}

/// Count how a chat resume ended: without strong progress it is held against the item and the chat.
fn close_chat(state: &mut Obj, chat: &Obj) -> Res<()> {
    state.unset(&["chat"]);
    let key = chat.text("identity").unwrap_or("");
    if chat.flag("strong") {
        forget(state, key);
        state.set("dry", Vec::<Value>::new());
        return Ok(());
    }
    let entry = ladder_entry(state, key)?;
    entry.set("chat_dry", entry.count("chat_dry") + 1);
    let mut dry = state.list("dry").to_vec();
    if !dry.contains(&Value::from(key)) {
        dry.push(Value::from(key));
        state.set("dry", dry);
    }
    Ok(())
}

/// Follow a chat resume to the end of its turn; weak artifacts on the way do not end the account.
pub fn settle_chat(state: &mut Obj, snap: &Snapshot, strong: bool) -> Res<()> {
    let Some(mut chat) = state.part("chat").cloned() else {
        return Ok(());
    };
    chat.set("strong", chat.flag("strong") || strong);
    state.set("chat", chat.clone());
    let session = snap
        .session
        .as_ref()
        .filter(|session| session.present() && session.turn != Turn::Interrupted);
    let Some(session) = session else {
        state.unset(&["chat"]); // a closed or stopped window says nothing about the work
        return Ok(());
    };
    if delegated(Some(session)) {
        return Ok(());
    }
    let claimed = chat.flag("claimed");
    let over = (claimed || was_delivered(state, &chat)) && session.turn == Turn::Idle;
    let working = claimed && session.turn == Turn::Open;
    let key = chat.text("identity").unwrap_or("");
    if over && !chat.flag("strong") && left_waiting(state, snap, key)? {
        state.unset(&["chat"]);
        let attempt = state.part("attempt");
        if attempt.is_some_and(|attempt| attempt.count("tick") == chat.count("tick")) {
            state.unset(&["attempt"]);
        }
        return Ok(());
    }
    let waited = seconds_between(chat.text("at"), Some(&snap.now));
    if over || (!working && waited >= snap.config.patience_s()) {
        close_chat(state, &chat)?;
    }
    Ok(())
}

/// What changed since the last tick.
#[derive(Clone, Copy, Debug)]
pub struct Progress {
    /// Any artifact at all.
    pub artifact: bool,
    /// Work that was really done, as an executor record or a commit shows.
    pub strong: bool,
}

/// Close or keep the running resume attempt; true when work resumed after a request.
pub fn judge_attempt(
    state: &mut Obj,
    snap: &Snapshot,
    progress: Progress,
    actions: &mut Vec<Action>,
) -> Res<bool> {
    if let Some(attempt) = state.part("attempt").cloned() {
        if attempt.text("rung") == Some("chat") {
            return judge_chat_attempt(state, snap, progress, &attempt);
        }
        if state.part("worker").is_none() {
            state.unset(&["attempt"]); // the tick that asked for it ended before the worker started
        }
    }
    match (state.part("worker").cloned(), &snap.worker) {
        (Some(worker), Some(probe)) => judge_worker(state, snap, progress, worker, probe, actions),
        _ => Ok(false),
    }
}

fn judge_chat_attempt(
    state: &mut Obj,
    snap: &Snapshot,
    progress: Progress,
    attempt: &Obj,
) -> Res<bool> {
    let key = attempt.text("identity").unwrap_or("");
    if progress.artifact {
        if progress.strong {
            forget(state, key);
        }
        state.unset(&["attempt"]);
        return Ok(true);
    }
    let session = snap.session.as_ref();
    let turn = session
        .filter(|session| session.present())
        .map(|session| session.turn);
    let gone = matches!(turn, None | Some(Turn::Interrupted));
    // it ended with nothing
    let answered = was_delivered(state, attempt) && turn == Some(Turn::Idle);
    let late = seconds_between(attempt.text("at"), Some(&snap.now)) >= snap.config.patience_s();
    let busy = claimed_turn_open(state, session) || delegated(session);
    if gone || (!busy && (answered || late)) {
        ladder_entry(state, key)?.set("chat_failed", true);
        state.unset(&["attempt"]);
    }
    Ok(false)
}

fn judge_worker(
    state: &mut Obj,
    snap: &Snapshot,
    progress: Progress,
    mut worker: Obj,
    probe: &Probe,
    actions: &mut Vec<Action>,
) -> Res<bool> {
    let limits = &snap.config;
    let unit = worker.text("unit").unwrap_or("").to_string();
    if probe.never_started {
        state.unset(&["worker", "attempt"]);
        add_metric(state, "worker_runs", Num::Int(-1))?;
        let failure = Failure {
            kind: FailureKind::Transient,
            detail: format!("{unit} never started"),
        };
        back_off(state, &snap.now, &failure, actions)?;
        return Ok(false);
    }
    worker.set("intent", false);
    let resumed = progress.artifact && !worker.flag("produced");
    worker.set("produced", worker.flag("produced") || progress.artifact);
    worker.set("strong", worker.flag("strong") || progress.strong);
    if worker.flag("produced") {
        // the request is answered; the worker keeps the campaign until it ends
        state.unset(&["attempt"]);
    }
    if !probe.running {
        close_worker(state, snap, &worker, probe, actions)?;
        return Ok(resumed);
    }
    let elapsed = counted_seconds(state, snap);
    let add = |worker: &mut Obj, key: &str| {
        let total = worker.number(key) + elapsed;
        worker.set(key, float_value(total));
    };
    if worker.count("log_size") != probe.log_size as i64 || progress.artifact {
        worker.set("log_size", probe.log_size);
        worker.set("silent_s", float_value(0.0));
    } else if snap.live.is_empty() {
        add(&mut worker, "silent_s");
    }
    if snap.live.is_empty() {
        add(&mut worker, "active_s");
    }
    let over =
        worker.number("active_s") >= limits.budget_s || worker.number("silent_s") >= limits.stall_s;
    if over || worker.flag("stopping") {
        worker.set("stopping", true); // it keeps the campaign until the unit is confirmed gone
        actions.push(Action::StopWorker { unit });
    }
    state.set("worker", worker);
    Ok(resumed)
}

/// Settle the account of a worker that has ended.
fn close_worker(
    state: &mut Obj,
    snap: &Snapshot,
    worker: &Obj,
    probe: &Probe,
    actions: &mut Vec<Action>,
) -> Res<()> {
    state.unset(&["worker", "attempt", "writer", "idle"]); // it worked until now
    let key = worker.text("identity").unwrap_or("");
    if worker.flag("strong") {
        forget(state, key);
        state.unset(&["executor"]);
        return Ok(());
    }
    if let Some(failure) = &probe.failure {
        return back_off(state, &snap.now, failure, actions);
    }
    state.unset(&["executor"]);
    if !snap.items.iter().any(|item| item.identity == key) {
        forget(state, key);
        return Ok(());
    }
    let produced = worker.flag("produced");
    let entry = ladder_entry(state, key)?;
    let noop = if produced { 0 } else { entry.count("noop") + 1 };
    entry.set("chat_failed", true);
    entry.set("noop", noop);
    entry.set("tries", entry.count("tries") + 1);
    entry.set("previous", probe.tail.as_str());
    add_metric(state, "worker_no_output", Num::Int(i128::from(!produced)))
}

/// Seconds since the last tick that clocks may count; a gap (the machine slept) counts as none.
pub fn counted_seconds(state: &Obj, snap: &Snapshot) -> f64 {
    let elapsed = seconds_between(state.text("last_tick"), Some(&snap.now));
    if snap.config.is_gap(elapsed) {
        0.0
    } else {
        elapsed
    }
}

/// The id of the unanswered `hang` decision that covers this item.
fn open_hang(item: &Item, waiting: &[Obj]) -> Option<Value> {
    let covers = |hitl: &&Obj| {
        if item.kind == "final" {
            hitl.flag("final")
        } else if item.kind.starts_with("gate-") {
            hitl.text("group") == item.group.as_deref()
        } else {
            hitl.text("cell") == item.cell.as_deref()
        }
    };
    waiting
        .iter()
        .filter(|hitl| hitl.text("kind") == Some("hang"))
        .find(covers)
        .and_then(|hitl| hitl.get("id").cloned())
}

/// Ask a person about items out of attempts until the decision really exists; return the items left to resume.
fn reconcile_hangs<'a>(
    state: &mut Obj,
    snap: &'a Snapshot,
    actions: &mut Vec<Action>,
) -> Vec<&'a Item> {
    let mut free = Vec::new();
    for item in &snap.items {
        let key = item.identity.as_str();
        let entry = state
            .part_mut("ladder")
            .and_then(|ladder| ladder.part_mut(key));
        if let Some(hang) = open_hang(item, &snap.waiting) {
            if let Some(entry) = entry {
                entry.set("hitl", hang);
            }
            continue;
        }
        match entry {
            Some(entry) if entry.flag("hitl") => forget(state, key), // answered: it starts over
            Some(entry)
                if entry.count("noop") >= NOOP_LIMIT || entry.count("tries") >= TRY_LIMIT =>
            {
                actions.push(Action::AskPerson {
                    item: item.clone(),
                    tries: entry.count("tries"),
                });
                continue;
            }
            _ => {}
        }
        free.push(item);
    }
    free
}

/// Start the next rung of the ladder when a single writer is free; true when the chat is to be asked.
pub fn plan_resume(
    state: &mut Obj,
    snap: &Snapshot,
    tick: i64,
    actions: &mut Vec<Action>,
) -> Res<bool> {
    let (moment, session) = (snap.now.as_str(), snap.session.as_ref());
    let free = reconcile_hangs(state, snap, actions);
    let word = state.text("state").unwrap_or("");
    let retry_due =
        state.part("executor").is_some() && matches!(word, "stalled" | "unproven" | "progressing");
    let busy = ["attempt", "worker", "writer"]
        .iter()
        .any(|key| state.part(key).is_some());
    if busy || chat_working(session) || !(word == "stalled" || retry_due) {
        return Ok(false);
    }
    let Some(item) = free.first() else {
        return Ok(false);
    };
    let key = item.identity.as_str();
    let entry = ladder_entry(state, key)?.clone();
    let reachable = channel_of(snap).is_some();
    let queued = state
        .part("message")
        .filter(|message| message.text("channel") == Some(Channel::Queue.as_str()));
    let pending = queued.is_some();
    let just_queued = queued.is_some_and(|message| {
        seconds_between(message.text("created"), Some(moment)) < 2.0 * snap.config.tick_s
    });
    if reachable && just_queued && !entry.flag("chat_failed") {
        return Ok(false); // the chat is about to run a queued message
    }
    let (word, reason) = REQUESTED;
    state.set("state", word);
    state.set("reason", reason);
    state.set("attempt_floor", moment); // each attempt gets its own full budget window
    let request = |rung: &str| {
        obj([
            ("rung", Value::from(rung)),
            ("identity", Value::from(key)),
            ("tick", Value::from(tick)),
            ("at", Value::from(moment)),
        ])
    };
    let wake = !entry.flag("chat_failed")
        && entry.count("chat_dry") < CHAT_LIMIT
        && state.list("dry").len() < DRY_ITEMS;
    if reachable && wake && !pending {
        if let Some(chat) = state.part("chat").cloned() {
            close_chat(state, &chat)?;
        }
        state.set("attempt", request("chat"));
        state.set(
            "chat",
            obj([
                ("identity", Value::from(key)),
                ("tick", Value::from(tick)),
                ("at", Value::from(moment)),
                ("claimed", Value::Bool(false)),
                ("strong", Value::Bool(false)),
            ]),
        );
        return Ok(true);
    }
    actions.push(Action::StartWorker(WorkerOrder {
        item: (*item).clone(),
        previous: entry.text("previous").map(String::from),
        harness: session.map(|session| session.harness.clone()),
        tick,
    }));
    state.set("attempt", request("worker"));
    Ok(false)
}
