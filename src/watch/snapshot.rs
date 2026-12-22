//! Everything one tick looks at, read once.

use crate::campaign::Campaign;
use crate::error::Res;
use crate::py::{as_obj, need, py_str, Obj};
use crate::status::actionable;
use crate::watch::artifacts::{strong_tokens, weak_signature};
use crate::watch::host::{record_alive, Host};
use crate::watch::live::{live_gates, live_waits};
use crate::watch::session::{bound_session, Session};
use crate::watch::state::{config, Config, Fields};
use crate::watch::subagents::running_subagents;
use crate::watch::worker::{probe_worker, Probe};

/// The events after which a phase briefing is due.
const BRIEF_EVENTS: [&str; 3] = ["phase-close", "gate", "final"];

/// One thing the main agent can do without a person.
#[derive(Clone, Debug)]
pub struct Item {
    pub kind: String,
    pub text: String,
    pub command: String,
    pub cell: Option<String>,
    pub phase: Option<String>,
    pub group: Option<String>,
    /// The thing a resume ladder counts; it stays the same while the kind of work on it changes.
    pub identity: String,
}

impl Item {
    fn of(item: &Obj) -> Res<Item> {
        let given = |key: &str| item.get(key).filter(|value| !value.is_null()).map(py_str);
        let named = |key: &str| need(item, key).map(py_str);
        let kind = named("kind")?;
        let identity = if kind.starts_with("phase-") {
            format!("phase:{}/{}", named("cell")?, named("phase")?)
        } else if kind.starts_with("gate-") {
            format!("gate:{}", named("group")?)
        } else if kind == "final" {
            "final".to_string()
        } else {
            format!("cell:{}", named("cell")?)
        };
        Ok(Item {
            kind,
            text: named("text")?,
            command: named("command")?,
            cell: given("cell"),
            phase: given("phase"),
            group: given("group"),
            identity,
        })
    }
}

pub struct Snapshot {
    pub now: String,
    pub campaign_id: String,
    pub plan_ref: String,
    pub config: Config,
    /// What to remember about the records of the chat's subagents.
    pub subagents: Obj,
    pub items: Vec<Item>,
    /// The hand-overs nobody has answered yet.
    pub waiting: Vec<Obj>,
    pub signature: Obj,
    pub tokens: Vec<String>,
    /// How many events so far ask for a phase briefing.
    pub brief_events: i64,
    pub session: Option<Session>,
    /// A `watch listen` is waiting for a message.
    pub listener: bool,
    /// The live work the campaign waits for.
    pub live: Vec<String>,
    pub worker: Option<Probe>,
}

pub fn gather(camp: &mut Campaign, state: &Obj, moment: &str, host: &dyn Host) -> Res<Snapshot> {
    let limits = config(camp)?;
    let (mut session, mut subagents) = (None, Obj::new());
    if let Some(bound) = state.part("bound") {
        let tick = state.part("message").map(|message| message.count("tick"));
        let earlier: Vec<i64> = state
            .list("earlier")
            .iter()
            .map(|old| Ok(as_obj(old)?.count("tick")))
            .collect::<Res<_>>()?;
        let mut found = bound_session(bound, tick, &earlier, host)?;
        let tracked = state.part("subagents").cloned().unwrap_or_default();
        (found.running, subagents) =
            running_subagents(bound, found.alive, &tracked, moment, &limits, host)?;
        session = Some(found);
    }
    let items = actionable(camp)?.iter().map(Item::of).collect::<Res<_>>()?;
    let mut waiting = camp.hitls()?;
    waiting.retain(|hitl| hitl["answer"].is_null());
    let signature = weak_signature(camp)?;
    let tokens = strong_tokens(camp)?;
    let asks_briefing = |event: &&Obj| {
        event
            .text("event")
            .is_some_and(|name| BRIEF_EVENTS.contains(&name))
    };
    let brief_events = camp.events()?.iter().filter(asks_briefing).count() as i64;
    let mut live: Vec<String> = live_gates(camp, moment)?
        .iter()
        .map(|name| format!("gate {name}"))
        .collect();
    for wait in live_waits(state, moment)? {
        live.push(format!("wait: {}", py_str(&wait["reason"])));
    }
    let declared = |key: &str| camp.decl.get(key).map_or("None".to_string(), py_str);
    Ok(Snapshot {
        now: moment.to_string(),
        campaign_id: declared("id"),
        plan_ref: declared("plan_ref"),
        config: limits,
        subagents,
        items,
        waiting,
        signature,
        tokens,
        brief_events,
        session,
        listener: record_alive(state.part("listener"))? == Some(true),
        live,
        worker: match state.part("worker") {
            Some(worker) => Some(probe_worker(camp, worker)?),
            None => None,
        },
    })
}
