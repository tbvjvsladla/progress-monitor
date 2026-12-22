//! One check of an open campaign: gather, decide, save, act, and write the ledger line.

use serde_json::Value;

use crate::campaign::Campaign;
use crate::error::Res;
use crate::lock::try_take;
use crate::pause::{campaign_state, json_list};
use crate::py::{float_value, obj, Obj};
use crate::status::actionable;
use crate::time::stamp_now;
use crate::watch::action::Action;
use crate::watch::apply::apply;
use crate::watch::host::Host;
use crate::watch::live::live_waits;
use crate::watch::snapshot::gather;
use crate::watch::state::{ledger, load_state, save_state, seconds_between, Fields};
use crate::watch::verdict::decide;

fn tick_report(state: &Obj, actions: &[Action], dry_run: bool) -> Obj {
    let field = |key: &str| state.get(key).cloned().unwrap_or(Value::Null);
    obj([
        ("ok", Value::Bool(true)),
        ("tick", field("tick")),
        ("dry_run", Value::Bool(dry_run)),
        ("state", field("state")),
        ("reason", field("reason")),
        ("progress_at", field("progress_at")),
        ("actions", actions.iter().map(Action::shown).collect()),
    ])
}

fn skipped(why: &str) -> Obj {
    obj([("ok", Value::Bool(true)), ("skipped", Value::from(why))])
}

/// Why nothing may be done for this campaign now, or None while it is open.
pub fn skip_reason(camp: &mut Campaign) -> Res<Option<&'static str>> {
    Ok(match campaign_state(&json_list(camp.events()?))? {
        Some("open") => None,
        other => Some(other.unwrap_or("not-open")),
    })
}

/// One tick. When another one holds the watch lock it leaves a note and ends.
pub fn run_tick(camp: &mut Campaign, dry_run: bool, host: &dyn Host) -> Res<Obj> {
    if let Some(why) = skip_reason(camp)? {
        return Ok(skipped(why));
    }
    let Some(_watching) = try_take(&camp.dir.join("watch.lock"))? else {
        let note = obj([("skipped", Value::from("another tick is running"))]);
        ledger(&camp.dir, note)?;
        return Ok(skipped("lock-busy"));
    };
    let guard = camp.lock(None)?;
    let moment = stamp_now()?;
    let mut prior = load_state(camp)?;
    let complete = prior.text("state") == Some("complete") && prior.part("message").is_none();
    if complete && actionable(camp)?.is_empty() {
        if !dry_run {
            prior.set("last_tick", moment); // a finished campaign is not a dead watcher
            save_state(camp, &prior)?;
        }
        return Ok(skipped("complete"));
    }
    let snap = gather(camp, &prior, &moment, host)?;
    let (mut state, actions) = decide(&prior, &snap)?;
    let waits = live_waits(&state, &moment)?;
    state.set("waits", waits);
    if dry_run {
        return Ok(tick_report(&state, &actions, true));
    }
    save_state(camp, &state)?;
    drop(guard);
    let errors = apply(camp, &actions, host)?;
    let mut entry = Obj::new();
    for key in ["tick", "state", "reason"] {
        entry.set(key, state[key].clone());
    }
    let kinds: Vec<&str> = actions.iter().map(Action::kind).collect();
    entry.set("actions", kinds);
    entry.set("errors", errors.clone());
    let gap = seconds_between(prior.text("last_tick"), Some(&moment));
    if snap.config.is_gap(gap) {
        entry.set("gap_seconds", float_value(gap));
    }
    ledger(&camp.dir, entry)?;
    let mut report = tick_report(&state, &actions, false);
    if !errors.is_empty() {
        report.set("errors", errors);
    }
    Ok(report)
}
