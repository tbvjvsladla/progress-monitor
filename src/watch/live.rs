//! Live work the campaign is waiting for: running gates and registered waits.

use serde_json::Value;

use crate::campaign::Campaign;
use crate::checks::check_limit;
use crate::error::Res;
use crate::proc::ProcTree;
use crate::py::{Num, Obj};
use crate::watch::host::{call, has_program, owned, record_alive, sandboxed, CALL_TIMEOUT};
use crate::watch::state::{seconds_between, Fields};
use crate::FINAL;

/// Running gates whose process is not known to be dead and that are inside the time limit of their checks.
pub fn live_gates(camp: &Campaign, moment: &str) -> Res<Vec<String>> {
    let mut names = camp.group_names()?;
    names.push(FINAL.to_string());
    let mut live = Vec::new();
    for name in names {
        let gate = camp.gate(&name)?;
        let running = gate.flag("started") && !gate.flag("ended") && gate.flag("pid");
        if !running || record_alive(Some(&gate))? == Some(false) {
            continue;
        }
        let checks = if name == FINAL {
            camp.final_names()?
        } else {
            camp.group_checks(&name)?
        };
        let elapsed = seconds_between(gate.text("started"), Some(moment));
        if check_limit(camp, &checks)?.ge(Num::Float(elapsed)) {
            live.push(name);
        }
    }
    Ok(live)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UnitState {
    Running,
    Ended,
    /// systemd could not be asked. It is treated as running: nothing is started or released on it.
    Unknown,
}

impl UnitState {
    fn as_str(self) -> &'static str {
        match self {
            UnitState::Running => "running",
            UnitState::Ended => "ended",
            UnitState::Unknown => "unknown",
        }
    }
}

/// The state of a systemd user unit.
pub fn unit_state(unit: &str) -> UnitState {
    if !has_program("systemctl") {
        return UnitState::Unknown;
    }
    let command = owned(&["systemctl", "--user", "is-active", unit]);
    let Ok(done) = call(&command, None, CALL_TIMEOUT) else {
        return UnitState::Unknown;
    };
    match done.stdout.trim() {
        "active" | "activating" | "reloading" | "deactivating" => UnitState::Running,
        "inactive" | "failed" | "unknown" => UnitState::Ended,
        _ => UnitState::Unknown,
    }
}

/// `systemctl --user <args>`: an error text unless it succeeded.
pub fn systemctl(args: &[&str]) -> Res<Option<String>> {
    let mut command = owned(&["systemctl", "--user"]);
    command.extend(owned(args));
    let done = call(&command, None, CALL_TIMEOUT)?;
    Ok((done.code != 0).then(|| format!("systemctl {}: {}", args.join(" "), done.stderr.trim())))
}

/// Stop a unit this watcher started; an error text unless it is confirmed not running.
pub fn stop_unit(unit: &str) -> Option<String> {
    let error = systemctl(&["stop", unit]).unwrap_or_else(|err| Some(err.described()));
    let state = unit_state(unit);
    (state != UnitState::Ended).then(|| {
        format!(
            "{unit} is {} after stop: {}",
            state.as_str(),
            error.as_deref().unwrap_or("no error reported")
        )
    })
}

/// Whether what a registered wait names still runs.
pub fn wait_alive(wait: &Obj) -> Res<bool> {
    if let Some(unit) = wait.text("unit").filter(|unit| !unit.is_empty()) {
        return Ok(unit_state(unit) == UnitState::Running);
    }
    match record_alive(Some(wait))? {
        Some(alive) => Ok(alive),
        // not found: ended, unless this process sits in a sandbox
        None => sandboxed(&ProcTree::default()),
    }
}

/// The registered waits that are neither over nor past their time.
pub fn live_waits(state: &Obj, moment: &str) -> Res<Vec<Value>> {
    let mut live = Vec::new();
    for wait in state.list("waits") {
        let Some(entry) = wait.as_object() else {
            continue;
        };
        if seconds_between(Some(moment), entry.text("until")) > 0.0 && wait_alive(entry)? {
            live.push(wait.clone());
        }
    }
    Ok(live)
}
