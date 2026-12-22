//! What a tick decides to do.

use serde_json::Value;

use crate::py::{obj, Obj};
use crate::watch::snapshot::Item;

/// How a message reaches the bound chat.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Channel {
    /// Queued into an idle Codex thread.
    Queue,
    /// Taken by a waiting `watch listen`.
    Listen,
    /// Added to the running turn by the PostToolUse hook.
    Hook,
}

impl Channel {
    pub fn as_str(self) -> &'static str {
        match self {
            Channel::Queue => "queue",
            Channel::Listen => "listen",
            Channel::Hook => "hook",
        }
    }
}

/// A message on its way to the chat.
#[derive(Clone, Debug)]
pub struct Outgoing {
    pub channel: Channel,
    pub tick: i64,
    pub kind: &'static str,
    pub text: String,
    /// The state fields the message consumed, given back when it does not leave.
    pub undo: Obj,
    /// It only tells how things stand, so it may go out while the campaign is held.
    pub report_only: bool,
}

/// A worker to start for an item.
#[derive(Clone, Debug)]
pub struct WorkerOrder {
    pub item: Item,
    /// The end of the previous attempt's output.
    pub previous: Option<String>,
    /// The harness of the bound chat, for a campaign that chose none.
    pub harness: Option<String>,
    pub tick: i64,
}

#[derive(Clone, Debug)]
pub enum Action {
    Notify(String),
    /// A message was answered in the session.
    Delivered {
        tick: Value,
        channel: Value,
    },
    /// A message can no longer be answered.
    MessageDropped {
        tick: Value,
        channel: Value,
    },
    StopWorker {
        unit: String,
    },
    AskPerson {
        item: Item,
        tries: i64,
    },
    StartWorker(WorkerOrder),
    Send(Outgoing),
}

impl Action {
    pub fn kind(&self) -> &'static str {
        match self {
            Action::Notify(_) => "notify",
            Action::Delivered { .. } => "delivered",
            Action::MessageDropped { .. } => "message-dropped",
            Action::StopWorker { .. } => "stop-worker",
            Action::AskPerson { .. } => "hitl",
            Action::StartWorker(_) => "start-worker",
            Action::Send(message) => message.channel.as_str(),
        }
    }

    /// The action as a tick reports it, without its texts.
    pub fn shown(&self) -> Value {
        let mut shown = obj([("type", Value::from(self.kind()))]);
        let fields = match self {
            Action::Notify(_) => vec![],
            Action::Delivered { tick, channel } | Action::MessageDropped { tick, channel } => {
                vec![("tick", tick.clone()), ("channel", channel.clone())]
            }
            Action::StopWorker { unit } => vec![("unit", Value::from(unit.as_str()))],
            Action::AskPerson { tries, .. } => vec![("tries", Value::from(*tries))],
            Action::StartWorker(order) => vec![
                ("identity", Value::from(order.item.identity.as_str())),
                ("harness", Value::from(order.harness.clone())),
                ("tick", Value::from(order.tick)),
            ],
            Action::Send(message) => vec![
                ("tick", Value::from(message.tick)),
                ("kind", Value::from(message.kind)),
                ("report_only", Value::Bool(message.report_only)),
            ],
        };
        shown.extend(obj(fields));
        Value::Object(shown)
    }
}
