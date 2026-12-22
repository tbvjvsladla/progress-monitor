//! Messages to the chat: what one says, when it is due, and whether it was answered.

use serde_json::Value;

use crate::py::{obj, py_str, Obj};
use crate::watch::action::{Action, Channel, Outgoing};
use crate::watch::ladder::delegated;
use crate::watch::session::Turn;
use crate::watch::snapshot::Snapshot;
use crate::watch::state::{seconds_between, Fields};
use crate::watch::MARK;

/// What a chat that only hears through `watch listen` has to do first.
pub const RELISTEN: &str =
    "먼저 `watch listen`을 백그라운드 명령으로 다시 띄운다. 다음 브리핑과 재개 지시가 그 통로로만 온다.";
/// How many replaced messages are still looked for in the session.
const KEPT_EARLIER: usize = 5;
/// A message nobody answered is given up after this time, or three periods if that is longer.
const LOST_AFTER_S: f64 = 3600.0;

/// How a message can reach the bound chat now, or None.
pub fn channel_of(snap: &Snapshot) -> Option<Channel> {
    let session = snap.session.as_ref().filter(|session| session.present())?;
    match (session.turn, session.harness.as_str()) {
        (Turn::Open, "codex" | "claude") => Some(Channel::Hook),
        (Turn::Open, _) => None,
        (_, "codex") => Some(Channel::Queue),
        _ => snap.listener.then_some(Channel::Listen),
    }
}

/// Whose work this is: the plan the person approved, said without speaking as the person.
pub fn opening(campaign: &str, plan_ref: &str) -> String {
    format!(
        "사용자가 캠페인 {campaign}을 열 때 승인한 계획({plan_ref})의 남은 일을 잇는 자동 점검이다. \
         그 범위를 넓히거나 새로 승인하지 않는다."
    )
}

/// What the message asks of the chat.
fn instructions(
    state: &Obj,
    snap: &Snapshot,
    tick: i64,
    resume: bool,
    channel: Channel,
    worker: bool,
) -> String {
    if state.text("state") == Some("user-stopped") {
        "사용자가 멈춘 상태다. 현황만 보고한다. 캠페인 파일과 대상을 고치지 않고 어떤 일도 시작하지 않는다."
            .to_string()
    } else if worker {
        "백그라운드 작업자가 도는 중이다. 캠페인 파일과 대상을 고치지 말고 현황만 전한다."
            .to_string()
    } else if state.part("nudge").is_some() && channel != Channel::Hook {
        "서브에이전트가 산출물 없이 돌고 있다. 지금 방법을 멈추게 하고 다른 방법을 고른다. \
         살아 있는 작업을 기다리는 중이면 `watch wait`로 등록한다."
            .to_string()
    } else if resume {
        format!(
            "그 뒤 `watch claim {tick}`을 부르고 성공했을 때만 일을 이어 간다. 거절되면 고치지 않는다.\n\
             성공하면 한 항목에서 끝내지 않는다. `status`의 actionable이 비거나 사람의 결정만 남을 때까지 \
             항목을 차례로 이어 가고, 단계·수행자 규칙은 그대로 따른다. 오래 기다릴 일은 턴을 끝내기 전에 \
             `watch wait`로 등록한다."
        )
    } else if channel == Channel::Hook && !snap.items.is_empty() {
        // only a turn already running is already the writer
        "브리핑한 뒤 하던 일을 계속한다.".to_string()
    } else {
        "현황만 보고한다. 이 메시지로는 일을 시작하지 않는다.".to_string()
    }
}

fn joined(items: Vec<String>, none: &str) -> String {
    if items.is_empty() {
        none.to_string()
    } else {
        items.join(", ")
    }
}

fn compose(
    state: &Obj,
    snap: &Snapshot,
    tick: i64,
    resume: bool,
    channel: Channel,
    worker: bool,
) -> String {
    let asked = |hitl: &Obj| {
        let shown = |key: &str| hitl.get(key).map_or("None".to_string(), py_str);
        format!("{}({}) {}", shown("id"), shown("kind"), shown("question"))
    };
    let waiting = joined(snap.waiting.iter().map(asked).collect(), "없음");
    let changes = joined(
        state.list("changes").iter().map(py_str).collect(),
        "변화 없음",
    );
    let word = |key: &str, none| state.text(key).unwrap_or(none);
    let next = snap.items.first().map_or("없음", |item| item.text.as_str());
    let mut lines = vec![
        format!(
            "[{MARK} #{tick}] {}",
            opening(&snap.campaign_id, &snap.plan_ref)
        ),
        format!(
            "상태: {} ({})",
            word("state", "None"),
            word("reason", "None")
        ),
        format!("마지막 진척: {}", word("progress_at", "확인된 산출물 없음")),
        format!("직전 브리핑 뒤 변화: {changes}"),
        format!("기다리는 결정: {waiting}"),
        format!("다음 일: {next}"),
        "지시: 변화가 없어도 위 상태를 채팅에 브리핑으로 남긴다. 상태 값을 바꿔 쓰지 않는다."
            .to_string(),
        instructions(state, snap, tick, resume, channel, worker),
    ];
    let listens = |harness: &str| harness != "codex";
    if snap.session.as_ref().is_some_and(|s| listens(&s.harness)) {
        lines.insert(1, RELISTEN.to_string());
    }
    lines.join("\n")
}

fn field(record: &Obj, key: &str) -> Value {
    record.get(key).cloned().unwrap_or(Value::Null)
}

fn delivered(state: &mut Obj, snap: &Snapshot, message: &Obj, actions: &mut Vec<Action>) {
    let (tick, channel) = (field(message, "tick"), field(message, "channel"));
    let bound = |key: &str| {
        state
            .part("bound")
            .map_or(Value::Null, |bound| field(bound, key))
    };
    let delivery = obj([
        ("tick", tick.clone()),
        ("utc", Value::from(snap.now.as_str())),
        ("channel", channel.clone()),
        ("harness", bound("harness")),
        ("session", bound("session")),
    ]);
    state.set("last_delivery", delivery);
    actions.push(Action::Delivered { tick, channel });
}

fn dropped(message: &Obj) -> Action {
    Action::MessageDropped {
        tick: field(message, "tick"),
        channel: field(message, "channel"),
    }
}

/// Close the messages that were answered or can no longer be.
pub fn settle_message(state: &mut Obj, snap: &Snapshot, actions: &mut Vec<Action>) {
    let session = snap.session.as_ref();
    let answered = session.map_or(&[][..], |session| &session.answered);
    let is_answered = |old: &Value| {
        old.as_object()
            .is_some_and(|old| answered.contains(&old.count("tick")))
    };
    let (done, open): (Vec<Value>, Vec<Value>) =
        state.list("earlier").iter().cloned().partition(is_answered);
    for old in done.iter().filter_map(Value::as_object) {
        delivered(state, snap, old, actions);
    }
    if !done.is_empty() {
        state.set("earlier", open);
    }
    let Some(message) = state.part("message").cloned() else {
        return;
    };
    let age = seconds_between(message.text("created"), Some(&snap.now));
    let lost_after = (3.0 * snap.config.period_s.unwrap_or(0.0)).max(LOST_AFTER_S);
    let unreachable =
        message.text("channel") != Some("queue") && !session.is_some_and(|s| s.present());
    if session.is_some_and(|session| session.delivered) {
        delivered(state, snap, &message, actions);
        state.unset(&["message"]);
    } else if age >= lost_after || unreachable {
        actions.push(dropped(&message));
        state.unset(&["message"]);
    }
}

/// Whether a regular or a phase briefing is due.
fn briefing_due(state: &Obj, snap: &Snapshot) -> bool {
    let briefed = state.text("brief_at").or(state.text("baseline"));
    let by_period = snap
        .config
        .period_s
        .is_some_and(|period| seconds_between(briefed, Some(&snap.now)) >= period);
    by_period || (snap.config.on_phase && snap.brief_events > state.count("events_seen"))
}

/// Send a briefing that is due or the resume request `resume`, one message at a time.
pub fn plan_message(
    state: &mut Obj,
    snap: &Snapshot,
    tick: i64,
    mut resume: bool,
    actions: &mut Vec<Action>,
) {
    let moment = snap.now.as_str();
    let channel = channel_of(snap);
    let report_only = state.text("state") == Some("user-stopped");
    let mut message = state.part("message").cloned();
    if let Some(old) = message.as_ref().filter(|old| {
        report_only && !old.flag("report_only") && old.text("channel") != Some("queue")
    }) {
        // it told the chat to go on
        actions.push(dropped(old));
        state.unset(&["message"]);
        message = None;
    }
    let nudged = channel != Some(Channel::Hook)
        && delegated(snap.session.as_ref())
        && state
            .part("nudge")
            .is_some_and(|nudge| !nudge.flag("injected"));
    let due = briefing_due(state, snap) || nudged;
    let Some(channel) = channel else {
        return;
    };
    let pending = message
        .as_ref()
        .filter(|old| old.text("status") != Some("handed"));
    if let Some(old) = pending {
        let old_channel = old.text("channel");
        let moved = old_channel == Some("hook") && channel != Channel::Hook;
        let replace = old_channel == Some("listen") && (due || resume);
        if !(moved || replace) {
            return;
        }
        resume = resume || old.text("kind") == Some("resume");
    } else if !(due || resume) {
        return;
    }
    if nudged {
        if let Some(nudge) = state.part_mut("nudge") {
            nudge.set("injected", moment);
        }
    }
    if let Some(old) = message.filter(|old| old.text("status") == Some("handed")) {
        // it may still be answered: keep looking for it
        let mut earlier = state.list("earlier").to_vec();
        let kept = ["tick", "channel"].map(|key| (key, field(&old, key)));
        earlier.push(Value::Object(obj(kept)));
        earlier.drain(..earlier.len().saturating_sub(KEPT_EARLIER));
        state.set("earlier", earlier);
    }
    let resume = resume && !report_only;
    let kind = if resume { "resume" } else { "brief" };
    let worker = state.part("worker").is_some()
        || actions
            .iter()
            .any(|action| matches!(action, Action::StartWorker(_)));
    let text = compose(state, snap, tick, resume, channel, worker);
    state.set(
        "message",
        obj([
            ("tick", Value::from(tick)),
            ("kind", Value::from(kind)),
            ("channel", Value::from(channel.as_str())),
            ("created", Value::from(moment)),
            ("text", Value::from(text.as_str())),
            ("status", Value::from("pending")),
            ("injected", Value::Null),
            ("report_only", Value::Bool(report_only)),
        ]),
    );
    let undo = obj(["brief_at", "events_seen", "changes"].map(|key| (key, field(state, key))));
    state.set("brief_at", moment);
    state.set("events_seen", snap.brief_events);
    state.set("changes", Vec::<Value>::new());
    actions.push(Action::Send(Outgoing {
        channel,
        tick,
        kind,
        text,
        undo,
        report_only,
    }));
}
