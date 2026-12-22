//! The watch state of one campaign (`watch.json`), its ledger, and the watch settings.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use serde_json::Value;

use crate::campaign::Campaign;
use crate::decisions::declared;
use crate::error::{PmError, Res};
use crate::jsonio::{compact, encode, parse, read_json, write_json};
use crate::py::{num, opt_truthy, strip, truthy, Num, Obj};
use crate::status::positive;
use crate::time::{parse_time, stamp_now, total_seconds};

const STATE_FILE: &str = "watch.json";
const LEDGER_FILE: &str = "watch.jsonl";
/// The message `watch listen` takes.
pub const OUTBOX_FILE: &str = "watch-outbox.json";

const STALL_MINUTES: f64 = 20.0;
const TICK_MINUTES: f64 = 5.0;

/// A state nobody has written yet, in the order its file keeps.
const EMPTY_STATE: &str = r#"{
    "tick": 0, "last_tick": null, "baseline": null, "floor": null, "signature": null, "seen": null,
    "progress_at": null, "strong_at": null, "changes": [], "had_work": false, "state": null, "reason": null,
    "bound": null, "paused": null, "message": null, "attempt": null, "worker": null, "writer": null,
    "ladder": {}, "executor": null, "waits": [], "listener": null, "transcript": null, "brief_at": null,
    "events_seen": null, "notified": {}, "stalled_since": null, "last_delivery": null, "tick_minutes": null,
    "attempt_floor": null, "idle": null, "chat": null, "dry": [], "subagents": {}, "earlier": [],
    "nudge": null, "notices": [], "resumed_interrupts": 0,
    "metrics": {"idle_seconds": 0.0, "stalls": 0, "recoveries": 0, "recovery_seconds": 0.0, "worker_runs": 0,
                "worker_no_output": 0}
}"#;

/// The parts that are an object once there is something to say.
const RECORDS: [&str; 14] = [
    "signature",
    "bound",
    "paused",
    "message",
    "attempt",
    "worker",
    "writer",
    "executor",
    "listener",
    "transcript",
    "last_delivery",
    "idle",
    "chat",
    "nudge",
];

/// Reading and changing the parts of a state that [`load_state`] has checked.
pub trait Fields {
    /// The object under this key; None when it is null or absent.
    fn part(&self, key: &str) -> Option<&Obj>;
    fn part_mut(&mut self, key: &str) -> Option<&mut Obj>;
    fn list(&self, key: &str) -> &[Value];
    fn text(&self, key: &str) -> Option<&str>;
    /// The truth value of the field.
    fn flag(&self, key: &str) -> bool;
    /// The whole number under this key, zero when there is none.
    fn count(&self, key: &str) -> i64;
    /// The number under this key, zero when there is none.
    fn number(&self, key: &str) -> f64;
    fn set(&mut self, key: &str, value: impl Into<Value>);
    /// Make these fields null.
    fn unset(&mut self, keys: &[&str]);
}

impl Fields for Obj {
    fn part(&self, key: &str) -> Option<&Obj> {
        self.get(key).and_then(Value::as_object)
    }

    fn part_mut(&mut self, key: &str) -> Option<&mut Obj> {
        self.get_mut(key).and_then(Value::as_object_mut)
    }

    fn list(&self, key: &str) -> &[Value] {
        self.get(key)
            .and_then(Value::as_array)
            .map_or(&[], Vec::as_slice)
    }

    fn text(&self, key: &str) -> Option<&str> {
        self.get(key).and_then(Value::as_str)
    }

    fn flag(&self, key: &str) -> bool {
        opt_truthy(self.get(key))
    }

    fn count(&self, key: &str) -> i64 {
        self.get(key).and_then(Value::as_i64).unwrap_or(0)
    }

    fn number(&self, key: &str) -> f64 {
        self.get(key).and_then(Num::of).map_or(0.0, Num::as_f64)
    }

    fn set(&mut self, key: &str, value: impl Into<Value>) {
        self.insert(key.to_string(), value.into());
    }

    fn unset(&mut self, keys: &[&str]) {
        for key in keys {
            self.set(key, Value::Null);
        }
    }
}

fn empty_state() -> Obj {
    match parse(EMPTY_STATE) {
        Ok(Value::Object(state)) => state,
        _ => unreachable!("EMPTY_STATE is a JSON object"),
    }
}

/// Every field has the kind of value the empty state gives it.
fn well_formed(state: &Obj) -> bool {
    let records = RECORDS
        .iter()
        .all(|key| state[*key].is_null() || state[*key].is_object());
    let rest = empty_state().iter().all(|(key, blank)| match blank {
        Value::Object(_) => state[key].is_object(),
        Value::Array(_) => state[key].is_array(),
        Value::Number(_) => state[key].is_number(),
        _ => true,
    });
    records && rest
}

pub fn load_state(camp: &Campaign) -> Res<Obj> {
    let malformed = || PmError::usage(format!("{STATE_FILE}: malformed"));
    let blank = Value::Object(Obj::new());
    let Value::Object(data) = read_json(&camp.dir.join(STATE_FILE), Some(&blank))? else {
        return Err(malformed());
    };
    let mut state = empty_state();
    let mut metrics = state["metrics"].clone();
    state.extend(data);
    if let (Some(known), Some(kept)) = (metrics.as_object_mut(), state.part("metrics")) {
        known.extend(kept.clone());
        state.set("metrics", metrics);
    }
    if !well_formed(&state) {
        return Err(malformed());
    }
    Ok(state)
}

pub fn save_state(camp: &Campaign, state: &Obj) -> Res<()> {
    write_json(&camp.dir.join(STATE_FILE), &Value::Object(state.clone()))
}

/// Whether the campaign has opted into the watcher.
pub fn watched(camp: &Campaign) -> bool {
    camp.dir.join(STATE_FILE).is_file()
}

/// Read, change and save the watch state under the campaign lock.
pub fn editing<T>(
    camp: &mut Campaign,
    change: impl FnOnce(&mut Campaign, &mut Obj) -> Res<T>,
) -> Res<T> {
    let _guard = camp.lock(None)?;
    let mut state = load_state(camp)?;
    let result = change(camp, &mut state)?;
    save_state(camp, &state)?;
    Ok(result)
}

/// Add to a running total of the watcher.
pub fn add_metric(state: &mut Obj, key: &str, amount: Num) -> Res<()> {
    if let Some(metrics) = state.part_mut("metrics") {
        let total = num(metrics.get(key).unwrap_or(&Value::from(0)))?.plus(amount);
        metrics.set(key, total.to_value());
    }
    Ok(())
}

/// Append one line about what the watcher did to the instance's ledger.
pub fn ledger(instance: &Path, entry: Obj) -> Res<()> {
    let mut line = Obj::new();
    line.set("utc", stamp_now()?);
    line.extend(entry);
    let line = encode(&(compact(&Value::Object(line)) + "\n"))?;
    OpenOptions::new()
        .append(true)
        .create(true)
        .open(instance.join(LEDGER_FILE))
        .and_then(|mut file| file.write_all(line.as_bytes()))
        .map_err(|e| PmError::os(&e))
}

pub fn drop_outbox(camp: &Campaign) -> Res<()> {
    crate::commands::remove_if_present(&camp.dir.join(OUTBOX_FILE))
}

/// The instance ACTIVE names; an ACTIVE that is not there is an error.
pub fn active_name(base: &Path) -> Res<String> {
    let raw = fs::read(base.join("ACTIVE")).map_err(|e| PmError::os(&e))?;
    let text = String::from_utf8(raw).map_err(|e| {
        PmError::Internal(format!(
            "UnicodeDecodeError: {}",
            crate::py::decode_error(&e)
        ))
    })?;
    Ok(strip(&text).to_string())
}

/// The instance ACTIVE names, or an empty string while no campaign is active.
pub fn current_name(base: &Path) -> Res<String> {
    if base.join("ACTIVE").is_file() {
        active_name(base)
    } else {
        Ok(String::new())
    }
}

/// Seconds from one recorded time to another; zero when either cannot be read.
pub fn seconds_between(earlier: Option<&str>, later: Option<&str>) -> f64 {
    match (earlier.and_then(parse_time), later.and_then(parse_time)) {
        (Some(start), Some(end)) => total_seconds(end.utc_us - start.utc_us),
        _ => 0.0,
    }
}

/// The watch and briefing settings of a campaign, in seconds.
#[derive(Clone, Copy, Debug)]
pub struct Config {
    /// The briefing period; None when the person asked for no regular briefing.
    pub period_s: Option<f64>,
    pub on_phase: bool,
    pub stall_s: f64,
    pub budget_s: f64,
    pub tick_s: f64,
}

impl Config {
    /// How long a request to the chat may stay without an effect.
    pub fn patience_s(&self) -> f64 {
        self.period_s.unwrap_or(self.stall_s)
    }

    /// The stall limit in whole minutes, as texts name it.
    pub fn stall_minutes(&self) -> i64 {
        (self.stall_s / 60.0).floor() as i64
    }

    /// Whether so many seconds without a tick mean that ticks were missed.
    pub fn is_gap(&self, seconds: f64) -> bool {
        seconds > 2.0 * self.tick_s
    }
}

pub fn config(camp: &Campaign) -> Res<Config> {
    let watch = watch_settings(camp)?;
    let briefing = declared(camp, "briefing")?;
    let minutes = |settings: &Obj, key: &str| -> Res<Option<f64>> {
        positive(settings.get(key))?
            .map(crate::py::seconds_of)
            .transpose()
    };
    let period = match minutes(&briefing, "every_minutes")? {
        None => minutes(&briefing, "every_hours")?.map(|hours| hours * 60.0),
        period => period,
    };
    let tick = minutes(&watch, "tick_minutes")?
        .unwrap_or_else(|| period.unwrap_or(TICK_MINUTES).min(TICK_MINUTES));
    Ok(Config {
        period_s: period.map(|minutes| minutes * 60.0),
        on_phase: briefing.flag("on_phase"),
        stall_s: minutes(&watch, "stall_minutes")?.unwrap_or(STALL_MINUTES) * 60.0,
        budget_s: camp.budget("phase_minutes").as_f64() * 60.0,
        tick_s: tick * 60.0,
    })
}

/// The `watch` part of the declaration.
pub fn watch_settings(camp: &Campaign) -> Res<Obj> {
    match camp.decl.get("watch") {
        Some(Value::Object(watch)) => Ok(watch.clone()),
        Some(other) if truthy(other) => {
            Err(PmError::usage("campaign.json: watch must be an object"))
        }
        _ => Ok(Obj::new()),
    }
}
