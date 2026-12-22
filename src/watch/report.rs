//! `watch doctor`, and what `status` and `metrics` say about the watcher.

use std::path::Path;

use serde_json::Value;

use crate::campaign::Campaign;
use crate::cli::Args;
use crate::commands::Out;
use crate::error::{PmError, Res};
use crate::init::{hook_file, names_hook};
use crate::jsonio::os_text;
use crate::py::{float_value, obj, py_str, round3, Num, Obj};
use crate::time::{parse_time, stamp, stamp_now};
use crate::watch::commands::needs_listener;
use crate::watch::hooks::hook_evidence;
use crate::watch::live::{unit_state, UnitState};
use crate::watch::state::{config, load_state, seconds_between, Fields};
use crate::watch::units::{timer_name, unit_folder};

/// A hook that last fired longer ago than this proves nothing.
const HOOK_FRESH_HOURS: f64 = 24.0;

/// What a field holds, as the details of a check show it.
fn shown(record: Option<&Obj>, key: &str) -> String {
    record
        .and_then(|record| record.get(key))
        .map_or("None".to_string(), py_str)
}

/// The checks of `watch doctor`: each part and whether a trace proves it.
struct Checks {
    found: Obj,
    unproven: Vec<String>,
}

impl Checks {
    fn judge(&mut self, name: &str, ok: bool, detail: String) {
        let word = if ok { "ok" } else { "unproven" };
        let check = obj([
            ("state", Value::from(word)),
            ("detail", Value::from(detail)),
        ]);
        self.found.set(name, check);
        if !ok {
            self.unproven.push(name.to_string());
        }
    }
}

/// Each part of the watch path judged by a trace it really left; no trace means unproven.
fn doctor_checks(camp: &Campaign) -> Res<Checks> {
    let (state, moment) = (load_state(camp)?, stamp_now()?);
    let bound = state.part("bound");
    let harness = bound.and_then(|bound| bound.text("harness"));
    let session = shown(bound, "session");
    let fired = hook_evidence(camp)?;
    let of_this_binding = |utc: Option<&str>| {
        utc.is_some() && bound.is_some_and(|bound| seconds_between(bound.text("since"), utc) >= 0.0)
    };
    let mut checks = Checks {
        found: Obj::new(),
        unproven: Vec::new(),
    };
    for (name, hook, key) in [
        ("stop_hook", "stop-hook", "stop"),
        ("post_tool_hook", "post-tool-hook", "post_tool"),
    ] {
        if name == "post_tool_hook" && harness == Some("agy") {
            continue;
        }
        let installed = match harness {
            Some(harness) => {
                let path = camp.paths.repo.join(hook_file(harness));
                path.is_file() && names_hook(&path, hook, harness)?
            }
            None => false,
        };
        let last = harness.and_then(|harness| {
            let sessions = fired.get(key)?.as_object()?;
            sessions.text(&format!("{harness}:{session}"))
        });
        let fresh = of_this_binding(last)
            && seconds_between(last, Some(&moment)) <= HOOK_FRESH_HOURS * 3600.0;
        let detail = format!(
            "file entry: {}, last fired in this session: {}",
            py_str(&Value::Bool(installed)),
            last.unwrap_or("None")
        );
        checks.judge(name, installed && fresh, detail);
    }
    let timer = timer_name(camp);
    let active = unit_folder().join(&timer).is_file() && unit_state(&timer) == UnitState::Running;
    checks.judge("timer", active, timer);
    let last_tick = state.text("last_tick");
    let ticking =
        last_tick.is_some() && !config(camp)?.is_gap(seconds_between(last_tick, Some(&moment)));
    checks.judge("last_tick", ticking, shown(Some(&state), "last_tick"));
    let record = bound
        .and_then(|bound| bound.text("transcript"))
        .is_some_and(|record| !record.is_empty() && Path::new(&os_text(record)).is_file());
    checks.judge("session", record, format!("bound: {session}"));
    let delivery = state.part("last_delivery");
    let proven = delivery.is_some_and(|delivery| {
        of_this_binding(delivery.text("utc"))
            && delivery.text("harness") == harness
            && shown(Some(delivery), "session") == session
    });
    let detail = shown(Some(&state), "last_delivery");
    checks.judge("delivery", proven, detail);
    Ok(checks)
}

pub fn cmd_doctor(camp: &mut Campaign, _args: &Args) -> Out {
    let Checks {
        found,
        mut unproven,
    } = doctor_checks(camp)?;
    if unproven.is_empty() {
        return Ok(obj([
            ("ok", Value::Bool(true)),
            ("checks", Value::Object(found)),
        ]));
    }
    unproven.sort();
    Err(PmError::refused(
        "unproven",
        vec![
            ("unproven", Value::from(unproven)),
            ("checks", Value::Object(found)),
        ],
    ))
}

/// The named fields of a record, null where it has none.
fn picked(record: &Obj, keys: &[&str]) -> Obj {
    let field = |key: &str| record.get(key).cloned().unwrap_or(Value::Null);
    obj(keys.iter().map(|key| (*key, field(key))))
}

/// The `watch` part of `status`.
pub fn status_block(camp: &Campaign) -> Res<Obj> {
    let (state, moment) = (load_state(camp)?, stamp_now()?);
    let interval = if state.flag("tick_minutes") {
        state.number("tick_minutes") * 60.0
    } else {
        config(camp)?.tick_s
    };
    let last_tick = state.text("last_tick");
    let next_tick = last_tick.and_then(parse_time).map(|last| {
        let interval_us = (interval * 1e6).round_ties_even() as i64;
        stamp(last.plus_us(interval_us))
    });
    let mut warnings = Vec::new();
    if seconds_between(last_tick, Some(&moment)) > 2.0 * interval {
        warnings.push("최근 점검이 주기의 2배보다 오래됐다");
    }
    if needs_listener(&state)? {
        warnings.push("살아 있는 `watch listen`이 없어 채팅에 브리핑과 재개 지시를 보낼 수 없다");
    }
    let ladder: Obj = state
        .part("ladder")
        .into_iter()
        .flatten()
        .filter_map(|(key, entry)| {
            let mut kept = picked(entry.as_object()?, &["noop", "tries", "chat_failed"]);
            let dry = entry.get("chat_dry").cloned();
            kept.set("chat_dry", dry.unwrap_or(Value::from(0)));
            Some((key.clone(), Value::Object(kept)))
        })
        .collect();
    let message = state
        .part("message")
        .map(|message| picked(message, &["tick", "kind", "channel", "status"]));
    let resume = state
        .part("attempt")
        .and_then(|attempt| attempt.text("rung"));
    let mut block = picked(&state, &["state", "reason", "last_tick"]);
    block.set("next_tick", next_tick);
    block.extend(picked(&state, &["progress_at", "worker"]));
    block.set("resume", resume);
    block.set("ladder", ladder);
    block.set("message", message.map_or(Value::Null, Value::Object));
    block.extend(picked(
        &state,
        &["last_delivery", "paused", "executor", "notices"],
    ));
    block.set("warnings", warnings);
    Ok(block)
}

/// The watcher's running totals, fractions rounded to three places.
pub fn metrics_block(camp: &Campaign) -> Res<Obj> {
    let state = load_state(camp)?;
    let rounded = |value: &Value| match Num::of(value) {
        Some(Num::Float(total)) => float_value(round3(total)),
        _ => value.clone(),
    };
    Ok(state
        .part("metrics")
        .into_iter()
        .flatten()
        .map(|(key, value)| (key.clone(), rounded(value)))
        .collect())
}
