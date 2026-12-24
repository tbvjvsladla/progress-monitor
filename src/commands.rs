//! The commands that change an instance: open, pause, resume, phases, gates, the
//! final run, explorations, cells, reviews, hand-overs and free events.

use std::fs;
use std::path::Path;

use serde_json::Value;

use crate::campaign::{pm_prefix, Campaign, EmitError};
use crate::checks::{
    covered_inputs, decide, force_cap, gate_blockers, gate_state_of, member_attempts, reopen_gate,
    reset_final, run_check, run_checks, run_record, running_elsewhere, skip_check, Action,
};
use crate::cli::Args;
use crate::decisions;
use crate::error::{os_error_name, PmError, Res};
use crate::flow::{misplaced, misplaced_cells, missing_environments, phase_blockers};
use crate::jsonio::{os_text, read_json, write_json};
use crate::paths::Paths;
use crate::pause::{campaign_state, json_list};
use crate::proc::execute_with_env;
use crate::py::{
    as_list, as_obj, as_obj_mut, eq_str, is_int, is_plain_name, list_or_empty, need, obj, plus_one,
    py_eq, py_repr, py_str, repr_str, strip, truthy, Num, Obj,
};
use crate::time::{now, parse_time, seconds_between, stamp, stamp_now};
use crate::{FINAL, RESERVED_EVENTS, SCHEMA, SECTIONS, TOOL};

pub type Out = Res<Obj>;

fn v(text: &str) -> Value {
    Value::from(text)
}

fn opt_v(text: Option<&str>) -> Value {
    text.map_or(Value::Null, Value::from)
}

fn list_str(items: &[String]) -> Value {
    Value::Array(items.iter().map(|s| Value::from(s.as_str())).collect())
}

/// A refusal carrying a result object minus its `ok`.
fn refuse_with(name: String, out: &Obj) -> PmError {
    let detail: Vec<(&str, Value)> = out
        .iter()
        .filter(|(k, _)| k.as_str() != "ok")
        .map(|(k, val)| (k.as_str(), val.clone()))
        .collect();
    PmError::refused(name, detail)
}

fn state_of(map: &Obj) -> Res<Value> {
    Ok(need(map, "state")?.clone())
}

fn is_state(map: &Obj, state: &str) -> Res<bool> {
    Ok(eq_str(Some(need(map, "state")?), state))
}

pub fn cmd_open(camp: &mut Campaign, args: &Args) -> Out {
    let bind_harness = args.opt("--harness");
    let bind_session_id = args.opt("--session");
    let bind_pid = args.opt("--pid").map(parse_int).transpose()?;
    if bind_session_id.is_some() && bind_harness.is_none() {
        return Err(PmError::usage("open --session requires --harness"));
    }
    let resolved_session = match bind_harness {
        Some(h) => Some(crate::multi::session_from_env(h, bind_session_id)?),
        None => None,
    };
    let inst_name = camp
        .dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let _root = crate::lock::take_root(&camp.base, None)?;
    let _guard = camp.lock(None)?;
    if camp
        .events()?
        .iter()
        .any(|e| eq_str(e.get("event"), "campaign-open"))
    {
        return Err(PmError::refused("already-open", vec![]));
    }
    crate::multi::check_target_exclusivity(&camp.base, &camp.paths, &inst_name, &camp.decl)?;
    if let (Some(h), Some(ref s)) = (bind_harness, &resolved_session) {
        crate::multi::validate_session_bind(&camp.base, &camp.paths, &inst_name, h, s)?;
    }
    let groups = camp.group_names()?;
    let mut ids = Vec::new();
    for c in camp.check_entries() {
        ids.push(need(as_obj(c)?, "id")?.clone());
    }
    if camp
        .decl
        .get("type_enforced")
        .is_some_and(|v| !v.is_boolean())
    {
        return Err(PmError::usage(
            "campaign.json: type_enforced must be a boolean",
        ));
    }
    let phases = camp.phases();
    for cell in camp.cells()? {
        let group = need(&cell, "group")?;
        if !groups.iter().any(|g| eq_str(Some(group), g)) {
            return Err(PmError::usage(format!(
                "cell {} is in unknown group {}",
                py_repr(need(&cell, "cell")?),
                py_repr(group)
            )));
        }
        if let Some(cell_type) = cell.get("type").filter(|v| !v.is_null()) {
            let valid = cell_type
                .as_str()
                .is_some_and(|s| crate::CELL_TYPES.contains(&s));
            if !valid {
                return Err(PmError::usage(format!(
                    "cell {} type must be one of {}",
                    py_repr(need(&cell, "cell")?),
                    crate::CELL_TYPES.join(", ")
                )));
            }
        }
        let name = py_str(need(&cell, "cell")?);
        for phase in &phases {
            camp.phase(&name, phase)?;
        }
    }
    for group in camp.group_entries() {
        let group = as_obj(group)?;
        for name in as_list(need(group, "checks")?)? {
            if !crate::py::contains(&ids, name) {
                return Err(PmError::usage(format!(
                    "group {} names unknown check {}",
                    py_repr(need(group, "group")?),
                    py_repr(name)
                )));
            }
        }
        if !names_only(group.get("provides"))? {
            return Err(PmError::usage(format!(
                "group {}: provides must be a list of names",
                py_repr(need(group, "group")?)
            )));
        }
    }
    for cell in camp.cells()? {
        if !names_only(cell.get("requires"))? {
            return Err(PmError::usage(format!(
                "cell {}: requires must be a list of names",
                py_repr(need(&cell, "cell")?)
            )));
        }
    }
    let wrong = misplaced_cells(&Value::Object(camp.decl.clone()))?;
    if !wrong.is_empty() {
        let cells = wrong
            .into_iter()
            .map(|(name, missing)| (py_str(&name), Value::Array(missing)))
            .collect();
        return Err(PmError::refused(
            "environment-unavailable",
            vec![
                ("cells", Value::Object(cells)),
                (
                    "hint",
                    v("each requirement belongs in the first group that provides it"),
                ),
            ],
        ));
    }
    let mut briefing = obj([
        ("on_phase", Value::Bool(true)),
        ("every_hours", Value::Null),
    ]);
    match camp.decl.get("briefing") {
        Some(Value::Object(b)) => {
            for (k, val) in b {
                briefing.insert(k.clone(), val.clone());
            }
        }
        Some(other) if truthy(other) => {
            return Err(PmError::Internal(
                "TypeError: 'briefing' must be a mapping".into(),
            ))
        }
        _ => {}
    }
    let mut source = "default";
    if let Some(on) = args.opt("--briefing-on-phase") {
        briefing.insert("on_phase".into(), Value::Bool(on == "true"));
        source = "user";
    }
    if let Some(hours) = args.opt("--briefing-every-hours") {
        briefing.insert("every_hours".into(), positive_or_null(hours)?);
        source = "user";
    }
    if let Some(minutes) = args.opt("--briefing-every-minutes") {
        briefing.insert("every_minutes".into(), positive_or_null(minutes)?);
        source = "user";
    }
    camp.decl
        .insert("briefing".into(), Value::Object(briefing.clone()));
    camp.save_decl()?;
    for folder in ["gates", "receipts", "logs"] {
        let path = camp.dir.join(folder);
        if !path.is_dir() {
            fs::create_dir(&path).map_err(|e| PmError::os(&e))?;
        }
    }
    let monitor = camp.monitor()?;
    camp.save_monitor(&monitor)?;
    crate::multi::add_active(&camp.base, &inst_name)?;
    let mut cells = Vec::new();
    for c in camp.cells()? {
        cells.push(Value::Object(obj([
            ("cell", need(&c, "cell")?.clone()),
            ("group", need(&c, "group")?.clone()),
        ])));
    }
    camp.emit(
        "campaign-open",
        vec![
            ("cells", Value::Array(cells)),
            ("groups", list_str(&groups)),
            ("briefing", Value::Object(briefing.clone())),
            ("briefing_source", v(source)),
        ],
    )?;
    let binding = if let (Some(h), Some(ref s)) = (bind_harness, &resolved_session) {
        let base = camp.base.clone();
        let paths = camp.paths.clone();
        let executor = camp.executor.clone();
        let (b, _) = crate::multi::bind_session(
            &base,
            &paths,
            &inst_name,
            h,
            s,
            crate::multi::BindOptions {
                pid: bind_pid,
                sync_watch: true,
                executor: &executor,
                camp_locked: true,
            },
            Some(camp),
        )?;
        Some(b)
    } else {
        None
    };
    let mut result = obj([
        ("ok", Value::Bool(true)),
        (
            "campaign",
            camp.decl.get("id").cloned().unwrap_or(Value::Null),
        ),
        ("briefing", Value::Object(briefing)),
        ("briefing_source", v(source)),
    ]);
    if let Some(b) = binding {
        result.insert("binding".into(), Value::Object(b));
    }
    Ok(result)
}

/// Close the campaign: stop any watcher worker, emit `campaign-close`, unbind session, remove from `ACTIVE`.
pub fn cmd_close(camp: &mut Campaign, args: &Args) -> Out {
    let reason = args
        .opt("--reason")
        .map(strip)
        .filter(|s| !s.is_empty())
        .map(String::from);
    let inst_name = camp
        .dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let _root = crate::lock::take_root(&camp.base, None)?;
    let _guard = camp.lock(None)?;
    let events = camp.events()?.clone();
    if !events
        .iter()
        .any(|e| eq_str(e.get("event"), "campaign-open"))
    {
        return Err(PmError::refused("not-open", vec![]));
    }
    let final_gate = camp.gate(FINAL)?;
    if !eq_str(final_gate.get("state"), "passed") && reason.is_none() {
        return Err(PmError::refused(
            "final-not-passed",
            vec![
                (
                    "state",
                    final_gate.get("state").cloned().unwrap_or(Value::Null),
                ),
                (
                    "hint",
                    v("run final run first, or close anyway with --reason <why>"),
                ),
            ],
        ));
    }
    let mut groups = camp.group_names()?;
    groups.push(FINAL.to_string());
    let mut running = Vec::new();
    for name in groups {
        if running_elsewhere(&camp.gate(&name)?)? {
            running.push(name);
        }
    }
    if !running.is_empty() {
        return Err(PmError::refused(
            "gate-running",
            vec![
                ("groups", list_str(&running)),
                ("hint", v("close after the run ends")),
            ],
        ));
    }
    let state = campaign_state(&json_list(&events))?;
    crate::watch::commands::on_pause(camp)?;
    if state != Some("closed") {
        let mut fields = Vec::new();
        if let Some(ref r) = reason {
            fields.push(("reason", Value::from(r.as_str())));
        }
        camp.emit("campaign-close", fields)?;
    }
    crate::multi::remove_active(&camp.base, &inst_name)?;
    crate::multi::unbind_session(&camp.base, &inst_name)?;
    let mut result = obj([("ok", Value::Bool(true)), ("closed", v(&inst_name))]);
    if state == Some("closed") {
        result.insert(
            "note".into(),
            v("the campaign was already closed; only ACTIVE was cleared"),
        );
    }
    Ok(result)
}

/// A command-line int (checked by the parser already).
pub fn parse_int(text: &str) -> Res<i64> {
    strip(text)
        .parse()
        .map_err(|_| PmError::usage(format!("invalid int value: {}", repr_str(text))))
}

/// A command-line period: its value, or null for zero and below, which turn it off.
pub fn positive_or_null(text: &str) -> Res<Value> {
    let period = parse_float(text)?;
    Ok(if period > 0.0 {
        crate::py::float_value(period)
    } else {
        Value::Null
    })
}

/// Step the campaign aside without closing it: write campaign-pause, then remove this instance from ACTIVE.
pub fn cmd_pause(camp: &mut Campaign, args: &Args) -> Out {
    let why = args.opt("--reason").unwrap_or("");
    if strip(why).is_empty() {
        return Err(PmError::usage("pause needs a --reason"));
    }
    let _root = crate::lock::take_root(&camp.base, None)?;
    let _guard = camp.lock(None)?;
    let Some(state) = campaign_state(&json_list(camp.events()?))? else {
        return Err(PmError::refused("not-open", vec![]));
    };
    if state == "closed" {
        return Err(PmError::refused("already-closed", vec![]));
    }
    let mut groups = camp.group_names()?;
    groups.push(FINAL.to_string());
    let mut running = Vec::new();
    for name in groups {
        if running_elsewhere(&camp.gate(&name)?)? {
            running.push(name);
        }
    }
    if !running.is_empty() {
        return Err(PmError::refused(
            "gate-running",
            vec![
                ("groups", list_str(&running)),
                ("hint", v("pause after the run ends")),
            ],
        ));
    }
    let name = camp
        .dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut result = obj([
        ("ok", Value::Bool(true)),
        ("paused", v(&name)),
        (
            "resume",
            Value::from(format!(
                "{} resume {name} --reason <why>",
                pm_prefix(&camp.paths, &camp.base, None)
            )),
        ),
    ]);
    crate::watch::commands::on_pause(camp)?;
    if state == "open" {
        camp.emit("campaign-pause", vec![("reason", v(why))])?;
    } else {
        // a pause that stopped after its event only needs ACTIVE cleared
        result.insert(
            "note".into(),
            v("the campaign was already paused; only ACTIVE was cleared"),
        );
    }
    crate::multi::remove_active(&camp.base, &name)?;
    crate::multi::unbind_session(&camp.base, &name)?;
    Ok(result)
}

/// `path.unlink(missing_ok=True)`.
pub fn remove_if_present(path: &Path) -> Res<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(PmError::os(&e)),
        _ => Ok(()),
    }
}

/// Make a paused campaign active again: check target exclusivity, add to ACTIVE, write campaign-resume.
pub fn cmd_resume(base: &Path, executor: &str, paths: &Paths, args: &Args) -> Out {
    let name = args.pos(0);
    if !is_plain_name(name) {
        return Err(PmError::usage(format!(
            "not an instance name: {}",
            repr_str(name)
        )));
    }
    let why = args.opt("--reason").unwrap_or("");
    if strip(why).is_empty() {
        return Err(PmError::usage("resume needs a --reason"));
    }
    let dir = base.join(os_text(name));
    let decl_path = dir.join("campaign.json");
    if !decl_path.is_file() {
        return Err(PmError::usage(format!(
            "{}: not a campaign instance",
            dir.display()
        )));
    }
    let _root = crate::lock::take_root(base, None)?;
    let Value::Object(decl) = read_json(&decl_path, None)? else {
        return Err(PmError::usage(format!(
            "{}: must be a JSON object",
            decl_path.display()
        )));
    };
    crate::multi::check_target_exclusivity(base, paths, name, &decl)?;
    let mut camp = Campaign::open_instance(base, executor, paths, Some(name))?;
    let _guard = camp.lock(None)?;
    let events = camp.events()?.clone();
    let state = campaign_state(&json_list(&events))?;
    if state != Some("paused") {
        return Err(PmError::refused(
            "not-paused",
            vec![("state", state.map_or(Value::Null, Value::from))],
        ));
    }
    let paused_at = events
        .iter()
        .rev()
        .find(|e| eq_str(e.get("event"), "campaign-pause"))
        .and_then(|e| e.get("utc"))
        .and_then(Value::as_str)
        .and_then(parse_time);
    let seconds = match paused_at {
        Some(at) => crate::py::float_value(seconds_between(at, now()?)),
        None => Value::Null,
    };
    crate::multi::add_active(base, name)?;
    let fields = vec![("reason", v(why)), ("paused_seconds", seconds.clone())];
    match camp.try_emit("campaign-resume", fields) {
        Ok(_) => {}
        Err(EmitError::Os(err)) => {
            return Err(PmError::usage(format!(
                "resume stopped before writing its event ({}: {err}); \
                 run the same resume again to write its event",
                os_error_name(&err)
            )))
        }
        Err(EmitError::Other(err)) => return Err(err),
    }
    reset_monitor(&camp)?;
    crate::watch::commands::on_resume(&camp)?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("resumed", v(name)),
        ("paused_seconds", seconds),
        ("next", Value::from(format!("{} status", camp.pm_prefix()))),
    ]))
}

/// A command-line float (checked by the parser already).
pub fn parse_float(text: &str) -> Res<f64> {
    crate::py::py_float(text)
        .ok_or(())
        .map_err(|_| PmError::usage(format!("invalid float value: {}", repr_str(text))))
}

/// [`phase_blockers`] over the phase files and gate records it looks at, read in its
/// order and no others.
pub fn phase_problems(camp: &mut Campaign, cell: &Obj, phase: &str) -> Res<Vec<String>> {
    let name = need(cell, "cell")?.clone();
    let open = is_state(cell, "open")?;
    let order = camp.phases();
    let mut own = Obj::new();
    if open {
        let index = order.iter().position(|p| p == phase).ok_or_else(|| {
            PmError::Internal(format!("ValueError: {} is not in list", repr_str(phase)))
        })?;
        for earlier in &order[..index] {
            own.insert(earlier.clone(), camp.phase_state(&py_str(&name), earlier)?);
        }
    }
    let mut phases = obj([(py_str(&name), Value::Object(own))]);
    let mut gates = Obj::new();
    if open && order.last().map(String::as_str) == Some(phase) {
        for need_name in list_or_empty(cell.get("needs"))? {
            let i = camp.cell_index(&need_name)?;
            let other = camp.cell_at(i).clone();
            if is_state(&other, "cancelled")? {
                continue;
            }
            let other_group = need(&other, "group")?;
            if py_eq(other_group, need(cell, "group")?) {
                let state = camp.phase_state(&py_str(&need_name), phase)?;
                // a cell that needs itself keeps the phases read for it above
                let theirs = phases
                    .entry(py_str(&need_name))
                    .or_insert_with(|| Value::Object(Obj::new()));
                as_obj_mut(theirs)?.insert(phase.to_string(), state);
            } else {
                let group = py_str(other_group);
                gates.insert(group.clone(), camp.gate_state(&group)?);
            }
        }
    }
    phase_blockers(
        &Value::Object(camp.decl.clone()),
        &Value::Object(phases),
        &Value::Object(gates),
        &name,
        &v(phase),
    )
}

fn require_conditions(camp: &mut Campaign, cell: &Obj, phase: &str) -> Res<()> {
    let problems = phase_problems(camp, cell, phase)?;
    if problems.is_empty() {
        return Ok(());
    }
    Err(PmError::refused(
        "conditions-unmet",
        vec![("problems", list_str(&problems))],
    ))
}

fn placement_refusal(cell: &str, group: &str, missing: Vec<Value>) -> PmError {
    PmError::refused(
        "environment-unavailable",
        vec![
            ("cell", v(cell)),
            ("group", v(group)),
            ("missing", Value::Array(missing)),
            (
                "hint",
                v(
                    "move the requirement to the first group that provides it, or hand the \
                     placement to a person (hitl open --kind placement); a retry cannot make it \
                     appear",
                ),
            ),
        ],
    )
}

fn is_name(value: &Value) -> bool {
    matches!(value, Value::String(s) if !s.is_empty())
}

/// `all(isinstance(v, str) and v for v in value or [])`.
fn names_only(value: Option<&Value>) -> Res<bool> {
    Ok(list_or_empty(value)?.iter().all(is_name))
}

pub fn cmd_phase_start(camp: &mut Campaign, args: &Args) -> Out {
    let (name, phase) = (args.pos(0), args.pos(1));
    let _guard = camp.lock(None)?;
    let cell = camp.cell(name)?;
    let mut data = camp.phase(name, phase)?;
    if !is_state(&data, "pending")? {
        return Err(PmError::refused(
            "phase-not-pending",
            vec![("state", state_of(&data)?)],
        ));
    }
    require_conditions(camp, &cell, phase)?;
    data.insert("state".into(), v("running"));
    data.insert("started".into(), Value::from(stamp_now()?));
    data.insert("ended".into(), Value::Null);
    camp.save_phase(name, phase, &data)?;
    let attempt = data["attempt"].clone();
    camp.emit(
        "phase-start",
        vec![
            ("cell", v(name)),
            ("phase", v(phase)),
            ("attempt", attempt.clone()),
        ],
    )?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("cell", v(name)),
        ("phase", v(phase)),
        ("state", v("running")),
        ("attempt", attempt),
    ]))
}

pub fn cmd_phase_retry(camp: &mut Campaign, args: &Args) -> Out {
    let (name, phase) = (args.pos(0), args.pos(1));
    let _guard = camp.lock(None)?;
    let cell = camp.cell(name)?;
    let mut data = camp.phase(name, phase)?;
    if !is_state(&cell, "open")? || !is_state(&data, "running")? {
        return Err(PmError::refused(
            "phase-not-running",
            vec![
                ("cell_state", state_of(&cell)?),
                ("state", state_of(&data)?),
            ],
        ));
    }
    require_conditions(camp, &cell, phase)?;
    if crate::py::ge_num(&data["retries"], camp.budget("stall_retries"))? {
        return Err(PmError::refused(
            "stall-retries-spent",
            vec![("retries", data["retries"].clone())],
        ));
    }
    let attempt = plus_one(&data["attempt"])?;
    let retries = plus_one(&data["retries"])?;
    data.insert("attempt".into(), attempt.clone());
    data.insert("retries".into(), retries);
    data.insert("started".into(), Value::from(stamp_now()?));
    data.insert("ended".into(), Value::Null);
    camp.save_phase(name, phase, &data)?;
    camp.emit(
        "phase-retry",
        vec![
            ("cell", v(name)),
            ("phase", v(phase)),
            ("attempt", attempt.clone()),
        ],
    )?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("cell", v(name)),
        ("phase", v(phase)),
        ("state", v("running")),
        ("attempt", attempt),
    ]))
}

pub fn cmd_phase_close(camp: &mut Campaign, args: &Args) -> Out {
    let (name, phase) = (args.pos(0), args.pos(1));
    let (log, attempt, check, expect) = {
        let _guard = camp.lock(None)?;
        let cell = camp.cell(name)?;
        let data = camp.phase(name, phase)?;
        if !is_state(&cell, "open")? {
            return Err(PmError::refused(
                "cell-not-open",
                vec![("state", state_of(&cell)?)],
            ));
        }
        if let Some(given) = args.opt("--attempt") {
            let given = Value::from(parse_int(given)?);
            if !py_eq(&data["attempt"], &given) {
                return Err(PmError::refused(
                    "attempt-mismatch",
                    vec![("attempt", data["attempt"].clone()), ("given", given)],
                ));
            }
        }
        if !is_state(&data, "running")? && !is_state(&data, "failed")? {
            let hint = if is_state(&data, "pending")? {
                v("phase start first")
            } else {
                Value::Null
            };
            return Err(PmError::refused(
                "phase-not-running",
                vec![("state", state_of(&data)?), ("hint", hint)],
            ));
        }
        require_conditions(camp, &cell, phase)?;
        let proof = data["proof"].as_object().cloned().unwrap_or_default();
        let text = |key: &str| match proof.get(key) {
            Some(val) if truthy(val) => py_str(val),
            _ => String::new(),
        };
        let (check, expect) = (text("check"), text("expect"));
        if strip(&check).is_empty() || strip(&expect).is_empty() {
            return Err(PmError::usage(
                "proof.check and proof.expect must be filled",
            ));
        }
        let attempt = data["attempt"].clone();
        let a = py_str(&attempt);
        let mut index = 0;
        let mut log = format!("logs/{name}-{phase}-{a}.log");
        while camp.dir.join(crate::jsonio::os_text(&log)).exists() {
            index += 1;
            log = format!("logs/{name}-{phase}-{a}-{index}.log");
        }
        let logs = camp.dir.join("logs");
        if !logs.is_dir() {
            fs::create_dir(&logs).map_err(|e| PmError::os(&e))?;
        }
        fs::write(camp.dir.join(crate::jsonio::os_text(&log)), "").map_err(|e| PmError::os(&e))?;
        (log, attempt, check, expect)
    };
    let timeout = camp.budget_value("check_timeout_s");
    let root = camp.root.clone();
    let inst_name = camp
        .dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let base_text = crate::jsonio::path_text(&camp.base);
    let run_env = [
        ("PM_INSTANCE", inst_name.as_str()),
        ("PM_CAMPAIGNS_DIR", base_text.as_str()),
    ];
    let done = execute_with_env(
        &check,
        &root,
        &timeout,
        &camp.dir.join(crate::jsonio::os_text(&log)),
        Some(&run_env),
    )?;
    let ok = done.error.is_none() && done.exit_code == Some(0) && done.output.contains(&expect);
    let state = {
        let _guard = camp.lock(None)?;
        let mut data = camp.phase(name, phase)?;
        if !py_eq(&data["attempt"], &attempt)
            || (!is_state(&data, "running")? && !is_state(&data, "failed")?)
        {
            return Err(PmError::refused(
                "phase-changed-meanwhile",
                vec![
                    ("state", state_of(&data)?),
                    ("attempt", data["attempt"].clone()),
                ],
            ));
        }
        data.insert("state".into(), v(if ok { "done" } else { "failed" }));
        data.insert("ended".into(), Value::from(done.ended.as_str()));
        if let Some(Value::Object(proof)) = data.get_mut("proof") {
            proof.insert("ok".into(), Value::Bool(ok));
            proof.insert("source".into(), v(&log));
        }
        let mut by = obj([
            ("tool", v(TOOL)),
            ("log", v(&log)),
            ("executor", v(&camp.executor)),
        ]);
        if let Some(err) = done.error {
            by.insert("error".into(), v(err));
        }
        data.insert("by".into(), Value::Object(by));
        camp.save_phase(name, phase, &data)?;
        camp.emit(
            "phase-close",
            vec![
                ("cell", v(name)),
                ("phase", v(phase)),
                ("ok", Value::Bool(ok)),
                ("log", v(&log)),
            ],
        )?;
        data["state"].clone()
    };
    let result = obj([
        ("ok", Value::Bool(ok)),
        ("cell", v(name)),
        ("phase", v(phase)),
        ("state", state),
        ("log", v(&log)),
        ("exit_code", done.exit_code.map_or(Value::Null, Value::from)),
        ("error", opt_v(done.error)),
    ]);
    if !ok {
        return Err(refuse_with("proof-failed".into(), &result));
    }
    Ok(result)
}

fn check_force(
    camp: &mut Campaign,
    names: &[String],
    force: Option<&str>,
    reason: Option<&str>,
) -> Res<()> {
    let Some(force) = force else {
        return Ok(());
    };
    if !names.iter().any(|n| n == force) {
        return Err(PmError::usage(format!(
            "--force names {}, which this run does not include",
            repr_str(force)
        )));
    }
    if reason.is_none_or(|r| strip(r).is_empty()) {
        return Err(PmError::usage("--force needs --reason"));
    }
    let check = camp.check(force)?;
    let root = camp.root.clone();
    if !camp.fingerprint(&check, &root)?.reusable {
        return Ok(()); // rule 1 runs it anyway; that is not a forced rerun
    }
    if let Some(cap) = force_cap(camp, force)? {
        let ident = camp.open_hitl(
            "forced-rerun-cap",
            &format!("검사 {force}의 강제 재실행이 상한({cap})에 닿았다. 한 번 더 허용하는가?"),
            vec![("check", v(force)), ("cap", v(cap))],
        )?;
        return Err(PmError::refused(
            "forced-rerun-cap",
            vec![("check", v(force)), ("cap", v(cap)), ("hitl", ident)],
        ));
    }
    Ok(())
}

/// The fields of a run in progress, gone once it has ended.
const RUN_FIELDS: [&str; 3] = ["pid", "pid_ns", "limit_s"];

fn begin_run(camp: &Campaign, gate: &mut Obj, names: &[String]) -> Res<()> {
    let runs = plus_one(gate.get("runs").unwrap_or(&Value::from(0)))?;
    gate.insert("started".into(), Value::from(stamp_now()?));
    gate.insert("ended".into(), Value::Null);
    gate.insert("runs".into(), runs);
    gate.extend(run_record(camp, names)?);
    Ok(())
}

fn end_run(gate: &mut Obj) {
    for field in RUN_FIELDS {
        gate.shift_remove(field);
    }
}

fn outcomes(results: &[Obj]) -> Value {
    Value::Array(
        results
            .iter()
            .map(|r| {
                Value::Object(obj([
                    ("check", r["check"].clone()),
                    ("outcome", r["outcome"].clone()),
                ]))
            })
            .collect(),
    )
}

fn elapsed_since(gate: &Obj) -> Res<(String, f64)> {
    let ended = now()?;
    let started = gate
        .get("started")
        .and_then(Value::as_str)
        .and_then(parse_time)
        .unwrap_or(ended);
    Ok((stamp(ended), seconds_between(started, ended)))
}

pub fn cmd_gate_run(camp: &mut Campaign, args: &Args) -> Out {
    let group = args.pos(0);
    let force = args.opt("--force");
    let reason = args.opt("--reason");
    let (names, verify_cells, members) = {
        let _guard = camp.lock(None)?;
        let names = camp.group_checks(group)?;
        let mut gate = camp.gate(group)?;
        let state = py_str(need(&gate, "state")?);
        if state != "pending" && state != "failed" {
            let hint = if state == "passed" {
                "gate reopen first"
            } else {
                "hitl answer first"
            };
            return Err(PmError::refused(
                format!("gate-{state}"),
                vec![("hint", v(hint))],
            ));
        }
        if running_elsewhere(&gate)? {
            return Err(PmError::refused(
                "gate-running",
                vec![("pid", gate.get("pid").cloned().unwrap_or(Value::Null))],
            ));
        }
        let problems = gate_blockers(camp, group)?;
        if !problems.is_empty() {
            return Err(PmError::refused(
                "members-not-done",
                vec![("problems", list_str(&problems))],
            ));
        }
        let verify_cells: Vec<Obj> = camp
            .members(group)?
            .into_iter()
            .filter(|c| crate::verify::is_verify_plan_cell(camp, c))
            .collect();
        if names.is_empty() && verify_cells.is_empty() {
            return Err(PmError::refused("no-checks", vec![]));
        }
        check_force(camp, &names, force, reason)?;
        let members = member_attempts(camp, group)?;
        begin_run(camp, &mut gate, &names)?;
        camp.save_gate(group, &gate)?;
        (names, verify_cells, members)
    };
    let (mut results, hitl) = if !names.is_empty() {
        run_checks(
            camp,
            &names,
            "gate",
            force,
            reason,
            vec![("group", v(group))],
        )?
    } else {
        (Vec::new(), Value::Null)
    };
    for vcell in &verify_cells {
        results.push(crate::verify::run_gate_verify_cell(camp, group, vcell)?);
    }
    let (state, note, closed) = {
        let _guard = camp.lock(None)?;
        let mut gate = camp.gate(group)?;
        let mut state = gate_state_of(&results);
        let mut note = Value::Null;
        if !gate_blockers(camp, group)?.is_empty()
            || !py_eq(
                &Value::Object(member_attempts(camp, group)?),
                &Value::Object(members.clone()),
            )
        {
            state = "pending";
            note = v("members-changed");
        }
        let (ended, seconds) = elapsed_since(&gate)?;
        gate.insert("state".into(), v(state));
        gate.insert("ended".into(), Value::from(ended));
        gate.insert(
            "checks".into(),
            Value::Array(results.iter().cloned().map(Value::Object).collect()),
        );
        gate.insert(
            "hitl".into(),
            if state == "waiting" {
                hitl.clone()
            } else {
                Value::Null
            },
        );
        end_run(&mut gate);
        let mut closed = Vec::new();
        if state == "passed" {
            gate.insert(
                "members".into(),
                Value::Array(members.keys().map(|k| v(k)).collect()),
            );
            for i in camp.member_indices(group, true)? {
                let unmarked = eq_str(camp.cell_at(i).get("review"), "none");
                let name = py_str(&camp.cell_at(i)["cell"]);
                if unmarked || closable(standing_review(camp, &name)?.0) {
                    camp.cell_at_mut(i).insert("state".into(), v("closed"));
                    closed.push(name);
                }
            }
            camp.save_decl()?;
        }
        camp.save_gate(group, &gate)?;
        for name in &closed {
            camp.emit("cell-close", vec![("cell", v(name))])?;
        }
        camp.emit(
            "gate",
            vec![
                ("group", v(group)),
                ("state", v(state)),
                ("seconds", crate::py::float_value(seconds)),
                ("note", note.clone()),
                ("checks", outcomes(&results)),
            ],
        )?;
        (state, note, closed)
    };
    let out = obj([
        ("ok", Value::Bool(state == "passed")),
        ("group", v(group)),
        ("state", v(state)),
        (
            "checks",
            Value::Array(results.into_iter().map(Value::Object).collect()),
        ),
        ("closed", list_str(&closed)),
        ("hitl", hitl),
        ("note", note),
    ]);
    if state != "passed" {
        return Err(refuse_with(format!("gate-{state}"), &out));
    }
    Ok(out)
}

pub fn cmd_gate_reopen(camp: &mut Campaign, args: &Args) -> Out {
    let group = args.pos(0);
    let _guard = camp.lock(None)?;
    camp.group(group)?;
    let state = camp.gate_state(group)?;
    if !eq_str(Some(&state), "passed") {
        return Err(PmError::refused("gate-not-passed", vec![("state", state)]));
    }
    reopen_gate(camp, group, args.opt("--reason").unwrap_or(""), &["passed"])?;
    reset_final(camp)?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("group", v(group)),
        ("state", v("pending")),
    ]))
}

pub fn final_settled(camp: &mut Campaign) -> Res<Vec<String>> {
    let mut out = Vec::new();
    for name in camp.group_names()? {
        let state = camp.group_state(&name)?;
        if ![
            crate::GROUP_PASSED,
            crate::GROUP_STOPPED,
            crate::GROUP_CANCELLED,
        ]
        .contains(&state)
        {
            out.push(format!("{name} is {state}"));
        }
    }
    Ok(out)
}

/// True when every result of a passed final run still stands for the present input.
fn final_current(camp: &mut Campaign, gate: &Obj) -> Res<bool> {
    let mut names: Vec<String> = Vec::new();
    for n in camp.final_names()? {
        if !names.contains(&n) {
            names.push(n);
        }
    }
    let entries = list_or_empty(gate.get("checks"))?;
    for name in names {
        let item = entries
            .iter()
            .rev()
            .find(|i| i.as_object().is_some_and(|o| eq_str(o.get("check"), &name)));
        let Some(Value::Object(item)) = item else {
            return Ok(false);
        };
        let pointer = match item.get("receipt") {
            Some(p) if truthy(p) => py_str(p),
            _ => return Ok(false),
        };
        let path = camp.dir.join(crate::jsonio::os_text(&pointer));
        if !path.is_file() {
            return Ok(false);
        }
        let receipt = read_json(&path, None)?;
        let receipt = as_obj(&receipt)?.clone();
        let check = camp.check(&name)?;
        let root = camp.root.clone();
        let fp = camp.fingerprint(&check, &root)?;
        if !(crate::py::opt_truthy(receipt.get("reusable"))
            && fp.reusable
            && eq_str(receipt.get("key_sha256"), &fp.sha)
            && eq_str(receipt.get("result"), "PASS")
            && camp.usable(&receipt, None)?)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn cmd_final_run(camp: &mut Campaign, args: &Args) -> Out {
    let force = args.opt("--force");
    let reason = args.opt("--reason");
    let names = {
        let _guard = camp.lock(None)?;
        let names = camp.final_names()?;
        let mut gate = camp.gate(FINAL)?;
        if is_state(&gate, "waiting")? {
            return Err(PmError::refused(
                "final-waiting",
                vec![("hint", v("hitl answer first"))],
            ));
        }
        if running_elsewhere(&gate)? {
            return Err(PmError::refused(
                "final-running",
                vec![("pid", gate.get("pid").cloned().unwrap_or(Value::Null))],
            ));
        }
        let unsettled = final_settled(camp)?;
        if !unsettled.is_empty() {
            return Err(PmError::refused(
                "groups-not-settled",
                vec![("problems", list_str(&unsettled))],
            ));
        }
        if names.is_empty() {
            return Err(PmError::refused("no-checks", vec![]));
        }
        if is_state(&gate, "passed")? && force.is_none() && final_current(camp, &gate)? {
            return Ok(obj([
                ("ok", Value::Bool(true)),
                ("state", v("passed")),
                ("note", v("already-passed")),
                ("checks", gate.get("checks").cloned().unwrap_or(Value::Null)),
            ]));
        }
        check_force(camp, &names, force, reason)?;
        begin_run(camp, &mut gate, &names)?;
        camp.save_gate(FINAL, &gate)?;
        names
    };
    let (results, hitl) = run_checks(
        camp,
        &names,
        "final",
        force,
        reason,
        vec![("final", Value::Bool(true))],
    )?;
    let (state, note) = {
        let _guard = camp.lock(None)?;
        let mut gate = camp.gate(FINAL)?;
        let mut state = gate_state_of(&results);
        let mut note = Value::Null;
        if !final_settled(camp)?.is_empty() {
            state = "pending";
            note = v("groups-changed");
        }
        let (ended, seconds) = elapsed_since(&gate)?;
        gate.insert("state".into(), v(state));
        gate.insert("ended".into(), Value::from(ended));
        gate.insert(
            "checks".into(),
            Value::Array(results.iter().cloned().map(Value::Object).collect()),
        );
        gate.insert(
            "hitl".into(),
            if state == "waiting" {
                hitl.clone()
            } else {
                Value::Null
            },
        );
        end_run(&mut gate);
        gate.shift_remove("members");
        camp.save_gate(FINAL, &gate)?;
        camp.emit(
            "final",
            vec![
                ("state", v(state)),
                ("seconds", crate::py::float_value(seconds)),
                ("note", note.clone()),
                ("checks", outcomes(&results)),
            ],
        )?;
        (state, note)
    };
    let out = obj([
        ("ok", Value::Bool(state == "passed")),
        ("state", v(state)),
        (
            "checks",
            Value::Array(results.into_iter().map(Value::Object).collect()),
        ),
        ("hitl", hitl),
        ("note", note),
    ]);
    if state != "passed" {
        return Err(refuse_with(format!("final-{state}"), &out));
    }
    Ok(out)
}

pub fn cmd_check_invalidate(camp: &mut Campaign, args: &Args) -> Out {
    let check = args.pos(0);
    let reason = args.opt("--reason").unwrap_or("");
    let _guard = camp.lock(None)?;
    camp.check(check)?;
    let event = camp.emit(
        "invalidate",
        vec![("check", v(check)), ("reason", v(reason))],
    )?;
    let utc = event["utc"].clone();
    write_json(
        &camp
            .dir
            .join("receipts")
            .join(crate::jsonio::os_text(check))
            .join("invalidated.json"),
        &Value::Object(obj([("utc", utc.clone()), ("reason", v(reason))])),
    )?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("check", v(check)),
        ("utc", utc),
    ]))
}

/// Every exploration by id, with whether it is still open.
fn explorations(camp: &mut Campaign) -> Res<Obj> {
    let events = camp.events()?.clone();
    let mut found = Obj::new();
    for e in events
        .iter()
        .filter(|e| eq_str(e.get("event"), "explore-open"))
    {
        let Some(id) = e.get("id").filter(|i| truthy(i)) else {
            continue;
        };
        let mut item = e.clone();
        item.insert("open".into(), Value::Bool(true));
        found.insert(py_str(id), Value::Object(item));
    }
    for e in events
        .iter()
        .filter(|e| eq_str(e.get("event"), "direction"))
    {
        if let Some(Value::String(id)) = e.get("id") {
            if let Some(Value::Object(item)) = found.get_mut(id) {
                item.insert("open".into(), Value::Bool(false));
            }
        }
    }
    Ok(found)
}

fn open_exploration(camp: &mut Campaign, id: &str) -> Res<Option<Obj>> {
    Ok(match explorations(camp)?.get(id) {
        Some(Value::Object(item)) if crate::py::opt_truthy(item.get("open")) => Some(item.clone()),
        _ => None,
    })
}

pub fn cmd_explore_open(camp: &mut Campaign, args: &Args) -> Out {
    let cell_name = args.opt("--cell").unwrap_or("");
    let reason = args.opt("--reason").unwrap_or("");
    let _guard = camp.lock(None)?;
    let cell = camp.cell(cell_name)?;
    if !is_state(&cell, "open")? {
        return Err(PmError::refused(
            "cell-not-open",
            vec![("state", state_of(&cell)?)],
        ));
    }
    let known = explorations(camp)?.len() as i64;
    if Num::Int(i128::from(known)).ge(camp.budget("explore_rounds")) {
        return Err(PmError::refused(
            "explore-rounds-spent",
            vec![("rounds", Value::from(known))],
        ));
    }
    let ident = format!("x{}", known + 1);
    camp.emit(
        "explore-open",
        vec![
            ("id", v(&ident)),
            ("cell", v(cell_name)),
            ("reason", v(reason)),
        ],
    )?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("id", v(&ident)),
        ("cell", v(cell_name)),
    ]))
}

pub fn cmd_check_run(camp: &mut Campaign, args: &Args) -> Out {
    let name = args.pos(0);
    let explore = args.opt("--explore").unwrap_or("");
    let target = crate::paths::resolve(&crate::paths::normalise(&crate::jsonio::os_text(
        args.opt("--target").unwrap_or(""),
    )))
    .map_err(|e| PmError::Internal(format!("RuntimeError: {e}")))?;
    let (check, plan, skipped) = {
        let _guard = camp.lock(None)?;
        let check = camp.check(name)?;
        let Some(found) = open_exploration(camp, explore)? else {
            return Err(PmError::refused(
                "no-open-exploration",
                vec![("explore", v(explore))],
            ));
        };
        let cell = camp.cell(&py_str(need(&found, "cell")?))?;
        let group = py_str(need(&cell, "group")?);
        if !camp.group_checks(&group)?.iter().any(|c| c == name) {
            return Err(PmError::refused(
                "check-not-in-group",
                vec![("group", v(&group))],
            ));
        }
        if !target.is_dir() {
            return Err(PmError::usage(format!(
                "{}: not a directory",
                target.display()
            )));
        }
        let base = crate::paths::resolve(&camp.root).unwrap_or_else(|_| camp.root.clone());
        let mut seen: Vec<String> = Vec::new();
        for r in camp.all_receipts()? {
            if eq_str(r.get("explore"), explore) {
                let t = r.get("target").map_or("None".to_string(), py_str);
                if !seen.contains(&t) {
                    seen.push(t);
                }
            }
        }
        seen.retain(|t| *t != crate::jsonio::path_text(&base));
        let target_text = crate::jsonio::path_text(&target);
        if target != base
            && !seen.contains(&target_text)
            && Num::Int(seen.len() as i128).ge(camp.budget("explore_candidates"))
        {
            seen.sort();
            return Err(PmError::refused(
                "explore-candidates-spent",
                vec![("candidates", list_str(&seen))],
            ));
        }
        let mut plan = decide(camp, &check, &target, "explore", false)?;
        let mut skipped = None;
        if plan.action == Action::Run {
            plan.covers = covered_inputs(camp, &check, &target)?;
        } else {
            skipped = Some(skip_check(camp, &check, "explore", &plan)?);
        }
        (check, plan, skipped)
    };
    let result = match skipped {
        Some(r) => r,
        None => run_check(camp, &check, &target, "explore", &plan, None, Some(explore))?,
    };
    let outcome = py_str(&result["outcome"]);
    let ok = outcome == "reused" || outcome == "covered" || eq_str(result.get("result"), "PASS");
    let mut out = obj([
        ("ok", Value::Bool(ok)),
        ("explore", v(explore)),
        ("target", Value::from(crate::jsonio::path_text(&target))),
    ]);
    for (k, val) in result {
        out.insert(k, val);
    }
    if !ok {
        return Err(refuse_with(format!("check-{outcome}"), &out));
    }
    Ok(out)
}

pub fn cmd_explore_close(camp: &mut Campaign, args: &Args) -> Out {
    let id = args.pos(0);
    let selected = args.opt("--selected").unwrap_or("");
    let reference = args.opt("--ref").unwrap_or("");
    let _guard = camp.lock(None)?;
    let Some(found) = open_exploration(camp, id)? else {
        return Err(PmError::refused(
            "no-open-exploration",
            vec![("explore", v(id))],
        ));
    };
    camp.emit(
        "direction",
        vec![
            ("id", v(id)),
            ("cell", need(&found, "cell")?.clone()),
            ("selected", v(selected)),
            ("ref", v(reference)),
            ("note", opt_v(args.opt("--note"))),
        ],
    )?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("id", v(id)),
        ("selected", v(selected)),
        ("ref", v(reference)),
    ]))
}

/// The latest review round of a cell: `max` of `int(review_base or 0)` and the
/// int (or bool) rounds of its review events, the value itself as the baseline kept it.
pub fn review_round(camp: &mut Campaign, cell: &Obj) -> Res<Value> {
    let name = need(cell, "cell")?.clone();
    let base = match cell.get("review_base") {
        Some(b) if truthy(b) => crate::py::py_int(b)?.to_value(),
        _ => Value::from(0),
    };
    let mut rounds = vec![base];
    for e in camp.events()?.iter() {
        if eq_str(e.get("event"), "review") && e.get("cell").is_some_and(|c| py_eq(c, &name)) {
            match e.get("round") {
                None => rounds.push(Value::from(0)),
                Some(r @ Value::Bool(_)) => rounds.push(r.clone()),
                Some(r) if is_int(r) => rounds.push(r.clone()),
                _ => {}
            }
        }
    }
    Ok(crate::py::py_max(&rounds)?.unwrap_or(Value::from(0)))
}

/// When the cell last finished changing: the latest `ended` of its phases, None while
/// one is not done.
pub fn settled_at(camp: &Campaign, name: &str) -> Res<Option<crate::time::Moment>> {
    let mut latest: Option<crate::time::Moment> = None;
    for phase in camp.phases() {
        let data = camp.phase(name, &phase)?;
        let done = is_state(&data, "done")?;
        let moment = data
            .get("ended")
            .and_then(Value::as_str)
            .and_then(parse_time);
        match moment {
            Some(m) if done => {
                if latest.is_none_or(|l| m > l) {
                    latest = Some(m);
                }
            }
            _ => return Ok(None),
        }
    }
    Ok(latest)
}

/// The review that still speaks for the cell as it is now, with its standing: "none",
/// "not-run", "clean", "blocking" or "accepted" (a person accepted the blocking findings
/// with `cell close --accept-ref`). A review stands when it was recorded after the cell
/// last finished changing. A gate re-run caused by another cell does not unseat it, so a
/// cell closed without blocking findings, or with findings a person accepted, is not
/// reviewed again.
pub fn standing_review(camp: &mut Campaign, name: &str) -> Res<(&'static str, Option<Obj>)> {
    let settled = settled_at(camp, name)?;
    let events: Vec<Obj> = camp
        .events()?
        .iter()
        .filter(|e| {
            eq_str(e.get("cell"), name)
                && (eq_str(e.get("event"), "review") || eq_str(e.get("event"), "review-accept"))
        })
        .cloned()
        .collect();
    let Some(last) = events
        .iter()
        .rposition(|e| eq_str(e.get("event"), "review"))
    else {
        return Ok(("none", None));
    };
    let latest = events[last].clone();
    let when = latest
        .get("utc")
        .and_then(Value::as_str)
        .and_then(parse_time);
    match (settled, when) {
        (Some(s), Some(w)) if w > s => {}
        _ => return Ok(("none", None)),
    }
    if latest.get("ran") != Some(&Value::Bool(true)) {
        return Ok(("not-run", Some(latest)));
    }
    if latest.get("clean") == Some(&Value::Bool(true)) {
        return Ok(("clean", Some(latest)));
    }
    let accepted = events[last + 1..]
        .iter()
        .any(|e| eq_str(e.get("event"), "review-accept"));
    Ok((if accepted { "accepted" } else { "blocking" }, Some(latest)))
}

/// Standings a cell closes on: a clean review, or blocking findings a person accepted.
pub fn closable(standing: &str) -> bool {
    standing == "clean" || standing == "accepted"
}

fn close_hint(standing: &str) -> &'static str {
    match standing {
        "none" => "record a review of the cell as it is now",
        "not-run" => "record a review that ran",
        _ => "fix it (cell reopen), or close --accept-ref once a person accepts the findings",
    }
}

fn round_of(review: &Option<Obj>) -> Value {
    review
        .as_ref()
        .and_then(|r| r.get("round").cloned())
        .unwrap_or(Value::Null)
}

fn ensure_group(
    camp: &mut Campaign,
    group: &str,
    checks: Option<Vec<String>>,
    allow_empty: bool,
) -> Res<Option<Vec<String>>> {
    if camp.has_group(group)? {
        return Ok(None);
    }
    if !is_plain_name(group) {
        return Err(PmError::usage(format!(
            "group name {} is not a plain file name",
            repr_str(group)
        )));
    }
    let checks = match checks {
        Some(c) if !c.is_empty() => c,
        _ if allow_empty => Vec::new(),
        _ => {
            return Err(PmError::usage(format!(
                "group {} is not declared; give its checks",
                repr_str(group)
            )))
        }
    };
    for name in &checks {
        camp.check(name)?;
    }
    if let Some(Value::Array(groups)) = camp.decl.get_mut("groups") {
        groups.push(Value::Object(obj([
            ("group", v(group)),
            ("checks", list_str(&checks)),
        ])));
    }
    Ok(Some(checks))
}

pub fn clear_stalls(
    camp: &Campaign,
    cell: Option<&str>,
    group: Option<&str>,
    final_: bool,
) -> Res<()> {
    let mut monitor = camp.monitor()?;
    let stalls = match need(&monitor, "stalls")? {
        Value::Object(m) => m.clone(),
        _ => {
            return Err(PmError::Internal(
                "AttributeError: 'stalls' has no attribute 'items'".into(),
            ))
        }
    };
    let mut keep = Obj::new();
    for (key, count) in &stalls {
        let mut parts: Vec<&str> = key.split('|').collect();
        parts.extend(["", "", "", ""]);
        let (kind, key_cell, key_group) = (parts[0], parts[1], parts[3]);
        if cell.is_some_and(|c| !c.is_empty() && key_cell == c)
            || group.is_some_and(|g| !g.is_empty() && key_group == g)
            || (final_ && kind == "final")
        {
            continue;
        }
        keep.insert(key.clone(), count.clone());
    }
    if keep.len() != stalls.len() {
        monitor.insert("stalls".into(), Value::Object(keep));
        camp.save_monitor(&monitor)?;
    }
    Ok(())
}

fn nonempty_str(value: Option<&Value>) -> bool {
    matches!(value, Some(Value::String(s)) if !strip(s).is_empty())
}

/// The cap on cells the campaign makes by itself; past it a person allows one more.
fn require_auto_room(camp: &mut Campaign) -> Res<()> {
    let autos = camp
        .cells()?
        .iter()
        .filter(|c| eq_str(c.get("origin"), "auto"))
        .count() as i128;
    let allowed = camp.allows("auto-cell-cap", vec![])?;
    if !Num::Int(autos).ge(camp.budget("auto_cells").plus(allowed)) {
        return Ok(());
    }
    let ident = camp.open_hitl(
        "auto-cell-cap",
        "스스로 만드는 cell이 상한에 닿았다. 하나 더 허용하는가?",
        vec![],
    )?;
    Err(PmError::refused(
        "auto-cell-cap",
        vec![("autos", Num::Int(autos).to_value()), ("hitl", ident)],
    ))
}

pub fn cmd_cell_add(camp: &mut Campaign, args: &Args) -> Out {
    let spec = read_json(
        &crate::paths::normalise(&crate::jsonio::os_text(args.pos(0))),
        None,
    )?;
    let Value::Object(spec) = spec else {
        return Err(PmError::usage("the spec must be a JSON object"));
    };
    let name = match spec.get("cell") {
        Some(Value::String(s)) if is_plain_name(s) && !s.starts_with('_') => s.clone(),
        _ => return Err(PmError::usage("spec.cell must be a plain folder name")),
    };
    for key in ["goal", "group", "reason"] {
        if !nonempty_str(spec.get(key)) {
            return Err(PmError::usage(format!(
                "spec.{key} must be a non-empty string"
            )));
        }
    }
    let goal = py_str(&spec["goal"]);
    let group = py_str(&spec["group"]);
    let _guard = camp.lock(None)?;
    let mut exists = false;
    for c in camp.decl["cells"].as_array().cloned().unwrap_or_default() {
        if eq_str(Some(need(as_obj(&c)?, "cell")?), &name) {
            exists = true;
        }
    }
    if exists {
        return Err(PmError::refused("cell-exists", vec![("cell", v(&name))]));
    }
    let phases = camp.phases();
    for phase in &phases {
        let ok = match spec.get(phase.as_str()) {
            Some(Value::Object(p)) => nonempty_str(p.get("check")) && nonempty_str(p.get("expect")),
            _ => false,
        };
        if !ok {
            return Err(PmError::usage(format!(
                "spec.{phase} needs check and expect"
            )));
        }
    }
    let parent = spec.get("parent").filter(|p| truthy(p)).cloned();
    let needs = list_or_empty(spec.get("needs"))?;
    for other in parent.iter().chain(needs.iter()) {
        camp.cell_index(other)?;
    }
    let requires = match spec.get("requires") {
        Some(value) if truthy(value) => match value {
            Value::Array(items) if items.iter().all(is_name) => items.clone(),
            _ => return Err(PmError::usage("spec.requires must be a list of names")),
        },
        _ => Vec::new(),
    };
    let missing = missing_environments(
        &Value::Object(camp.decl.clone()),
        &v(&group),
        &Value::Array(needs.clone()),
        &Value::Array(requires.clone()),
    )?;
    if !missing.is_empty() {
        return Err(placement_refusal(&name, &group, missing));
    }
    let reference = args.opt("--ref");
    decisions::require_cell_decision(
        camp,
        &format!("add:{name}"),
        &format!(
            "cell {name}을 추가해도 되는가? 묶음 {group}, 목표: {goal}, 이유: {}",
            py_str(&spec["reason"])
        ),
        reference,
    )?;
    let approved = decisions::asks_for_cell_changes(camp)?;
    if !approved {
        require_auto_room(camp)?;
    }
    let group_checks = match spec.get("group_checks") {
        Some(val) if truthy(val) => Some(list_or_empty(Some(val))?.iter().map(py_str).collect()),
        _ => None,
    };
    let cell_type: Option<String> = match spec.get("type") {
        Some(val) if !val.is_null() => match val.as_str() {
            Some(s) if crate::CELL_TYPES.contains(&s) => Some(s.to_string()),
            _ => {
                return Err(PmError::usage(format!(
                    "spec.type must be one of {}",
                    crate::CELL_TYPES.join(", ")
                )))
            }
        },
        _ => {
            if camp
                .decl
                .get("type_enforced")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                return Err(PmError::usage(
                    "cell-type-required: spec.type is required when type_enforced is true",
                ));
            }
            None
        }
    };
    let run_cfg = match spec.get("run") {
        None | Some(Value::Null) => None,
        Some(val @ Value::Object(_)) => Some(val.clone()),
        Some(_) => return Err(PmError::usage("spec.run must be a JSON object")),
    };
    let dest_checks = if camp.has_group(&group)? {
        camp.group_checks(&group)?
    } else {
        group_checks.clone().unwrap_or_default()
    };
    if let Some(problem) =
        crate::verify::cell_type_contradiction(cell_type.as_deref(), run_cfg.as_ref(), &dest_checks)
    {
        return Err(PmError::refused(
            "cell-type-contradiction",
            vec![
                ("cell", v(&name)),
                (
                    "type",
                    cell_type.as_deref().map_or(Value::Null, Value::from),
                ),
                ("reason", v(problem)),
            ],
        ));
    }
    let allow_empty = cell_type.as_deref() == Some("verify")
        && matches!(run_cfg.as_ref(), Some(Value::Object(m)) if matches!(m.get("plan"), Some(Value::Object(_))));
    let created = ensure_group(camp, &group, group_checks, allow_empty)?;
    let (mut review, mut base) = (v("none"), Value::from(0));
    if let Some(parent) = &parent {
        let i = camp.cell_index(parent)?;
        let parent_cell = camp.cell_at(i).clone();
        review = need(&parent_cell, "review")?.clone();
        base = review_round(camp, &parent_cell)?;
    }
    let folder = camp.dir.join("cells").join(crate::jsonio::os_text(&name));
    fs::create_dir_all(folder.join("phases")).map_err(|e| PmError::os(&e))?;
    let mut body = vec![
        format!("# {name}"),
        String::new(),
        "이 파일만 읽고 이 cell을 이어갈 수 있게 쓴다. 항목이 비면 \"없음\"이라고 적는다."
            .to_string(),
        String::new(),
    ];
    for section in SECTIONS {
        body.push(format!("## {section}"));
        body.push(String::new());
        body.push(if section == "목표" {
            goal.clone()
        } else {
            "없음".to_string()
        });
        body.push(String::new());
    }
    let body = match crate::jsonio::encode(&body.join("\n")) {
        Ok(body) => body,
        Err(err) => {
            // the baseline opened (emptied) the file before the encoding failed
            fs::write(folder.join("cell.md"), "").map_err(|e| PmError::os(&e))?;
            return Err(err);
        }
    };
    fs::write(folder.join("cell.md"), body).map_err(|e| PmError::os(&e))?;
    for phase in &phases {
        let proof = spec[phase.as_str()]
            .as_object()
            .cloned()
            .unwrap_or_default();
        let data = obj([
            ("schema_version", Value::from(SCHEMA)),
            ("cell", v(&name)),
            ("phase", v(phase)),
            ("state", v("pending")),
            ("attempt", Value::from(1)),
            ("started", Value::Null),
            ("ended", Value::Null),
            (
                "proof",
                Value::Object(obj([
                    ("check", proof["check"].clone()),
                    ("expect", proof["expect"].clone()),
                    ("ok", Value::Bool(false)),
                    ("source", Value::Null),
                ])),
            ),
            ("by", Value::Null),
        ]);
        camp.save_phase(&name, phase, &data)?;
    }
    let parent_v = parent
        .clone()
        .unwrap_or_else(|| spec.get("parent").cloned().unwrap_or(Value::Null));
    let mut entry = obj([
        ("cell", v(&name)),
        ("goal", v(&goal)),
        ("group", v(&group)),
        ("needs", Value::Array(needs.clone())),
        ("review", review.clone()),
        ("origin", v(if approved { "plan" } else { "auto" })),
        ("parent", parent_v.clone()),
        ("state", v("open")),
    ]);
    if approved {
        entry.insert("approved_ref".into(), opt_v(reference));
    }
    if let Some(ctype) = &cell_type {
        entry.insert("type".into(), v(ctype));
    }
    if let Some(rcfg) = run_cfg {
        entry.insert("run".into(), rcfg);
    }
    if !requires.is_empty() {
        entry.insert("requires".into(), Value::Array(requires));
    }
    if truthy(&base) {
        entry.insert("review_base".into(), base);
    }
    if let Some(Value::Array(cells)) = camp.decl.get_mut("cells") {
        cells.push(Value::Object(entry));
    }
    camp.save_decl()?;
    let mut fields = vec![
        ("cell", v(&name)),
        ("group", v(&group)),
        ("parent", parent_v),
        ("review", review.clone()),
        ("reason", spec["reason"].clone()),
    ];
    if let Some(ctype) = &cell_type {
        fields.push(("type", v(ctype)));
    }
    let created_nonempty = created.as_ref().is_some_and(|c| !c.is_empty());
    if let Some(c) = &created {
        if !c.is_empty() {
            fields.push(("group_checks", list_str(c)));
        }
    }
    if approved {
        fields.push(("ref", opt_v(reference)));
    }
    camp.emit("cell-add", fields)?;
    let reopened = reopen_gate(camp, &group, &format!("member added: {name}"), &["passed"])?;
    reset_final(camp)?;
    let mut out = obj([
        ("ok", Value::Bool(true)),
        ("cell", v(&name)),
        ("group", v(&group)),
        ("review", review),
        ("group_created", Value::Bool(created_nonempty)),
        ("gate_reopened", Value::Bool(reopened)),
    ]);
    if let Some(ctype) = cell_type {
        out.insert("type".into(), Value::from(ctype));
    }
    Ok(out)
}

fn set_cell_state(camp: &mut Campaign, name: &str, state: &str) -> Res<usize> {
    let i = camp.cell_index(&v(name))?;
    camp.cell_at_mut(i).insert("state".into(), v(state));
    Ok(i)
}

pub fn cmd_cell_cancel(camp: &mut Campaign, args: &Args) -> Out {
    let name = args.pos(0);
    let _guard = camp.lock(None)?;
    let cell = camp.cell(name)?;
    if !is_state(&cell, "open")? {
        return Err(PmError::refused(
            "cell-not-open",
            vec![("state", state_of(&cell)?)],
        ));
    }
    let reason = args.opt("--reason").unwrap_or("");
    let reference = args.opt("--ref");
    decisions::require_cell_decision(
        camp,
        &format!("cancel:{name}"),
        &format!(
            "cell {name}(목표: {})을 취소해도 되는가? 이유: {reason}",
            py_str(cell.get("goal").unwrap_or(&Value::Null))
        ),
        reference,
    )?;
    set_cell_state(camp, name, "cancelled")?;
    camp.save_decl()?;
    let mut fields = vec![("cell", v(name)), ("reason", v(reason))];
    if let Some(reference) = reference.filter(|text| !text.is_empty()) {
        fields.push(("ref", v(reference)));
    }
    camp.emit("cell-cancel", fields)?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("cell", v(name)),
        ("state", v("cancelled")),
    ]))
}

pub fn cmd_cell_move(camp: &mut Campaign, args: &Args) -> Out {
    let (name, group) = (args.pos(0), args.pos(1));
    let _guard = camp.lock(None)?;
    let cell = camp.cell(name)?;
    if !is_state(&cell, "open")? {
        let hint = if is_state(&cell, "closed")? {
            v("gate reopen first")
        } else {
            Value::Null
        };
        return Err(PmError::refused(
            "cell-not-open",
            vec![("state", state_of(&cell)?), ("hint", hint)],
        ));
    }
    let source = need(&cell, "group")?.clone();
    if eq_str(Some(&source), group) {
        return Err(PmError::refused("same-group", vec![]));
    }
    let mut moved = cell.clone();
    moved.insert("group".into(), v(group));
    let missing = misplaced(&Value::Object(camp.decl.clone()), &moved)?;
    if !missing.is_empty() {
        return Err(placement_refusal(name, group, missing));
    }
    let checks = args
        .opt("--checks")
        .filter(|c| !c.is_empty())
        .map(|c| c.split(',').map(str::to_string).collect());
    let created = ensure_group(camp, group, checks, false)?;
    let i = camp.cell_index(&v(name))?;
    camp.cell_at_mut(i).insert("group".into(), v(group));
    camp.save_decl()?;
    let mut fields = vec![
        ("cell", v(name)),
        ("from", source.clone()),
        ("to", v(group)),
        ("reason", opt_v(args.opt("--reason"))),
    ];
    if let Some(c) = &created {
        fields.push(("group_checks", list_str(c)));
    }
    camp.emit("regroup", fields)?;
    let mut reopened = Vec::new();
    for g in [py_str(&source), group.to_string()] {
        if reopen_gate(camp, &g, &format!("member moved: {name}"), &["passed"])? {
            reopened.push(g);
        }
    }
    reset_final(camp)?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("cell", v(name)),
        ("from", source),
        ("to", v(group)),
        ("gates_reopened", list_str(&reopened)),
    ]))
}

pub fn cmd_cell_reopen(camp: &mut Campaign, args: &Args) -> Out {
    let name = args.pos(0);
    let _guard = camp.lock(None)?;
    let cell = camp.cell(name)?;
    let last = camp.last_phase()?;
    let mut data = camp.phase(name, &last)?;
    if !is_state(&cell, "open")? && !is_state(&cell, "closed")? {
        return Err(PmError::refused(
            "cell-not-reopenable",
            vec![("state", state_of(&cell)?)],
        ));
    }
    if !is_state(&data, "done")? {
        return Err(PmError::refused(
            "phase-not-done",
            vec![("phase", v(&last)), ("state", state_of(&data)?)],
        ));
    }
    let attempt = plus_one(&data["attempt"])?;
    data.insert("state".into(), v("pending"));
    data.insert("attempt".into(), attempt.clone());
    data.insert("retries".into(), Value::from(0));
    data.insert("started".into(), Value::Null);
    data.insert("ended".into(), Value::Null);
    data.insert("by".into(), Value::Null);
    if let Some(Value::Object(proof)) = data.get_mut("proof") {
        proof.insert("ok".into(), Value::Bool(false));
        proof.insert("source".into(), Value::Null);
    }
    camp.save_phase(name, &last, &data)?;
    set_cell_state(camp, name, "open")?;
    camp.save_decl()?;
    camp.emit(
        "cell-reopen",
        vec![("cell", v(name)), ("reason", opt_v(args.opt("--reason")))],
    )?;
    let group = py_str(need(&cell, "group")?);
    let reopened = reopen_gate(
        camp,
        &group,
        &format!("cell reopened: {name}"),
        &["passed", "failed"],
    )?;
    reset_final(camp)?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("cell", v(name)),
        ("phase", v(&last)),
        ("attempt", attempt),
        ("gate_reopened", Value::Bool(reopened)),
    ]))
}

pub fn cmd_cell_stop(camp: &mut Campaign, args: &Args) -> Out {
    let name = args.pos(0);
    let _guard = camp.lock(None)?;
    let cell = camp.cell(name)?;
    if !is_state(&cell, "open")? {
        return Err(PmError::refused(
            "cell-not-open",
            vec![("state", state_of(&cell)?)],
        ));
    }
    set_cell_state(camp, name, "stopped")?;
    camp.save_decl()?;
    camp.emit(
        "cell-stop",
        vec![("cell", v(name)), ("reason", opt_v(args.opt("--reason")))],
    )?;
    let group = py_str(need(&cell, "group")?);
    let group_state = camp.group_state(&group)?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("cell", v(name)),
        ("state", v("stopped")),
        ("group", cell["group"].clone()),
        ("group_state", v(group_state)),
    ]))
}

pub fn cmd_cell_resume(camp: &mut Campaign, args: &Args) -> Out {
    let name = args.pos(0);
    let reference = args.opt("--ref").unwrap_or("");
    if strip(reference).is_empty() {
        return Err(PmError::usage(
            "cell resume needs --ref (where the user's approval is recorded)",
        ));
    }
    let _guard = camp.lock(None)?;
    let cell = camp.cell(name)?;
    if !is_state(&cell, "stopped")? {
        return Err(PmError::refused(
            "cell-not-stopped",
            vec![("state", state_of(&cell)?)],
        ));
    }
    set_cell_state(camp, name, "open")?;
    camp.save_decl()?;
    for phase in camp.phases() {
        let mut data = camp.phase(name, &phase)?;
        if truthy(&data["retries"]) {
            data.insert("retries".into(), Value::from(0));
            camp.save_phase(name, &phase, &data)?;
        }
    }
    camp.emit(
        "cell-resume",
        vec![("cell", v(name)), ("ref", v(reference))],
    )?;
    clear_stalls(camp, Some(name), None, false)?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("cell", v(name)),
        ("state", v("open")),
    ]))
}

pub fn cmd_cell_close(camp: &mut Campaign, args: &Args) -> Out {
    let name = args.pos(0);
    let accept = args.opt("--accept-ref");
    if accept.is_some_and(|a| strip(a).is_empty()) {
        return Err(PmError::usage(
            "cell close --accept-ref needs where the person's acceptance is recorded",
        ));
    }
    let _guard = camp.lock(None)?;
    let cell = camp.cell(name)?;
    let group = py_str(need(&cell, "group")?);
    let mut gate = camp.gate(&group)?;
    if eq_str(Some(need(&cell, "review")?), "none") {
        return Err(PmError::refused(
            "cell-not-marked",
            vec![("hint", v("an unmarked cell closes when its gate passes"))],
        ));
    }
    let allowed = is_state(&cell, "open")? || (accept.is_some() && is_state(&cell, "stopped")?);
    let passed = is_state(&gate, "passed")?;
    if !allowed || (!passed && accept.is_none()) {
        return Err(PmError::refused(
            "conditions-unmet",
            vec![
                ("cell_state", state_of(&cell)?),
                ("gate_state", state_of(&gate)?),
            ],
        ));
    }
    let (standing, review) = standing_review(camp, name)?;
    let mut fields: Vec<(&str, Value)> = Vec::new();
    if let Some(reference) = accept {
        if standing != "blocking" {
            let hint = if closable(standing) {
                "close without --accept-ref"
            } else {
                close_hint(standing)
            };
            return Err(PmError::refused(
                "nothing-to-accept",
                vec![("standing", v(standing)), ("hint", v(hint))],
            ));
        }
        let residual = review
            .as_ref()
            .and_then(|r| r.get("blocking").cloned())
            .unwrap_or(Value::Null);
        fields = vec![
            ("accepted_ref", v(reference)),
            ("round", round_of(&review)),
            ("residual", residual),
        ];
        let mut event = vec![("cell", v(name))];
        event.extend(fields.iter().cloned());
        camp.emit("review-accept", event)?;
        if !passed {
            // e.g. stopped at the cap while the gate was pending
            set_cell_state(camp, name, "open")?;
            camp.save_decl()?;
            clear_stalls(camp, Some(name), None, false)?;
            let mut out = vec![
                ("ok", Value::Bool(true)),
                ("cell", v(name)),
                ("state", v("open")),
            ];
            out.extend(fields);
            out.push(("note", v("accepted; the cell closes when its gate passes")));
            return Ok(obj(out));
        }
    } else if !closable(standing) {
        return Err(PmError::refused(
            "no-standing-clean-review",
            vec![
                ("standing", v(standing)),
                ("round", round_of(&review)),
                ("hint", v(close_hint(standing))),
            ],
        ));
    }
    set_cell_state(camp, name, "closed")?;
    let members = match gate.get_mut("members") {
        Some(Value::Array(m)) => m,
        _ => return Err(PmError::Internal("KeyError: 'members'".into())),
    };
    if !crate::py::contains(members, &v(name)) {
        members.push(v(name));
        camp.save_gate(&group, &gate)?;
    }
    camp.save_decl()?;
    let mut event = vec![("cell", v(name))];
    event.extend(fields.iter().cloned());
    camp.emit("cell-close", event)?;
    let mut out = vec![
        ("ok", Value::Bool(true)),
        ("cell", v(name)),
        ("state", v("closed")),
    ];
    out.extend(fields);
    Ok(obj(out))
}

pub fn cmd_review_record(camp: &mut Campaign, args: &Args) -> Out {
    let name = args.pos(0);
    let review = read_json(
        &crate::paths::normalise(&crate::jsonio::os_text(args.pos(1))),
        None,
    )?;
    let Value::Object(review) = review else {
        return Err(PmError::usage("the review must be a JSON object"));
    };
    for (key, kind) in [
        ("round", "int"),
        ("ran", "bool"),
        ("blocking", "list"),
        ("non_blocking", "list"),
        ("clean", "bool"),
    ] {
        let ok = match (kind, review.get(key)) {
            ("int", Some(val)) => is_int(val),
            ("bool", Some(Value::Bool(_))) => true,
            ("list", Some(Value::Array(_))) => true,
            _ => false,
        };
        if !ok {
            return Err(PmError::usage(format!("review.{key} must be {kind}")));
        }
    }
    let _guard = camp.lock(None)?;
    let cell = camp.cell(name)?;
    if !is_state(&cell, "open")? {
        return Err(PmError::refused(
            "cell-not-open",
            vec![("state", state_of(&cell)?)],
        ));
    }
    if settled_at(camp, name)?.is_none() {
        return Err(PmError::refused(
            "cell-not-settled",
            vec![(
                "hint",
                v("a review looks at a finished change: close its phases first"),
            )],
        ));
    }
    let (standing, current) = standing_review(camp, name)?;
    if closable(standing) {
        return Err(PmError::refused(
            "review-not-needed",
            vec![
                ("round", round_of(&current)),
                ("standing", v(standing)),
                ("hint", v("cell close")),
            ],
        ));
    }
    if standing == "blocking" {
        return Err(PmError::refused(
            "fix-first",
            vec![
                ("round", round_of(&current)),
                ("hint", v(close_hint("blocking"))),
            ],
        ));
    }
    let expected = plus_one(&review_round(camp, &cell)?)?;
    if !py_eq(&review["round"], &expected) {
        return Err(PmError::refused(
            "round-out-of-order",
            vec![("expected", expected)],
        ));
    }
    let cap = match camp.decl.get("review") {
        Some(Value::Object(r)) => r.get("round_cap").cloned().unwrap_or(Value::from(3)),
        Some(other) if truthy(other) => {
            return Err(PmError::Internal(
                "AttributeError: 'review' has no attribute 'get'".into(),
            ))
        }
        _ => Value::from(3),
    };
    let cap = match Num::of(&cap) {
        Some(c) if is_int(&cap) && c.ge(Num::Int(1)) => c,
        _ => {
            return Err(PmError::usage(
                "campaign.json: review.round_cap must be a positive integer",
            ))
        }
    };
    camp.emit(
        "review",
        vec![
            ("cell", v(name)),
            ("round", review["round"].clone()),
            ("ran", review["ran"].clone()),
            ("blocking", review["blocking"].clone()),
            ("non_blocking", review["non_blocking"].clone()),
            ("clean", review["clean"].clone()),
        ],
    )?;
    let mut stopped = false;
    // round equals the expected int here (checked above), so it is a number
    let round_reached = crate::py::Num::of(&review["round"]).is_some_and(|r| r.ge(cap));
    if round_reached && truthy(&review["blocking"]) && !truthy(&review["clean"]) {
        set_cell_state(camp, name, "stopped")?;
        camp.save_decl()?;
        camp.emit(
            "cell-stop",
            vec![("cell", v(name)), ("reason", v("review-cap"))],
        )?;
        stopped = true;
    }
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("cell", v(name)),
        ("round", review["round"].clone()),
        ("stopped", Value::Bool(stopped)),
    ]))
}

/// What a hand-over holds until a person answers.
#[derive(Clone, Copy, Debug)]
pub enum HeldPlace<'a> {
    Cell(&'a str),
    Group(&'a str),
    Final,
}

pub fn cmd_hitl_open(camp: &mut Campaign, args: &Args) -> Out {
    let place = match args.opt("--cell").filter(|c| !c.is_empty()) {
        Some(cell) => HeldPlace::Cell(cell),
        None if args.flag("--final") => HeldPlace::Final,
        None => HeldPlace::Group(args.opt("--group").unwrap_or("")),
    };
    let kind = args.opt("--kind").unwrap_or("");
    open_hand_over(camp, kind, args.opt("--question").unwrap_or(""), place)
}

/// Ask a person and hold the place, unless they approved this kind for the cell in advance.
pub fn open_hand_over(
    camp: &mut Campaign,
    kind: &str,
    question: &str,
    place: HeldPlace<'_>,
) -> Out {
    let _guard = camp.lock(None)?;
    if let HeldPlace::Cell(cell_name) = place {
        if let Some(standing) = decisions::already_approved(camp, kind, cell_name)? {
            return Ok(standing);
        }
        let cell = camp.cell(cell_name)?;
        if !is_state(&cell, "open")? {
            return Err(PmError::refused(
                "cell-not-open",
                vec![("state", state_of(&cell)?)],
            ));
        }
        let ident = camp.open_hitl(kind, question, vec![("cell", v(cell_name))])?;
        set_cell_state(camp, cell_name, "waiting")?;
        camp.save_decl()?;
        return Ok(obj([
            ("ok", Value::Bool(true)),
            ("id", ident),
            ("cell", v(cell_name)),
            ("state", v("waiting")),
            ("actionable", decisions::public_actionable(camp)?),
        ]));
    }
    let (group, final_) = match place {
        HeldPlace::Group(name) => (name, false),
        _ => (FINAL, true),
    };
    if !final_ {
        camp.group(group)?;
    }
    let mut gate = camp.gate(group)?;
    if running_elsewhere(&gate)? {
        return Err(PmError::refused(
            "gate-running",
            vec![("pid", gate.get("pid").cloned().unwrap_or(Value::Null))],
        ));
    }
    let state = py_str(need(&gate, "state")?);
    let allowed: &[&str] = if final_ {
        &["pending", "failed", "passed"]
    } else {
        &["pending", "failed"]
    };
    if !allowed.contains(&state.as_str()) {
        let hint = if state == "passed" {
            v("use --cell for a passed gate")
        } else {
            Value::Null
        };
        return Err(PmError::refused(
            format!("gate-{state}"),
            vec![("hint", hint)],
        ));
    }
    let target: Vec<(&str, Value)> = if final_ {
        vec![("final", Value::Bool(true))]
    } else {
        vec![("group", v(group))]
    };
    let ident = camp.open_hitl(kind, question, target.clone())?;
    gate.insert("state".into(), v("waiting"));
    gate.insert("hitl".into(), ident.clone());
    camp.save_gate(group, &gate)?;
    let mut out = obj([("ok", Value::Bool(true)), ("id", ident)]);
    for (k, val) in target {
        out.insert(k.to_string(), val);
    }
    out.insert("state".into(), v("waiting"));
    out.insert("actionable".into(), decisions::public_actionable(camp)?);
    Ok(out)
}

pub fn cmd_hitl_answer(camp: &mut Campaign, args: &Args) -> Out {
    let id = args.pos(0);
    let reference = args.opt("--ref").unwrap_or("");
    if strip(reference).is_empty() {
        return Err(PmError::usage(
            "hitl answer needs --ref (where the user's answer is recorded)",
        ));
    }
    let allow = args.flag("--allow");
    let _guard = camp.lock(None)?;
    let item = camp.hitls()?.into_iter().find(|h| eq_str(h.get("id"), id));
    let Some(item) = item else {
        return Err(PmError::usage(format!("unknown hitl id {}", repr_str(id))));
    };
    if !item["answer"].is_null() {
        return Err(PmError::refused("already-answered", vec![]));
    }
    camp.emit(
        "hitl-answer",
        vec![
            ("id", v(id)),
            ("ref", v(reference)),
            ("allow", Value::Bool(allow)),
        ],
    )?;
    let mut released = Obj::new();
    if crate::py::opt_truthy(item.get("group")) {
        let group = py_str(&item["group"]);
        let mut gate = camp.gate(&group)?;
        if is_state(&gate, "waiting")? {
            gate.insert("state".into(), v("pending"));
            gate.insert("hitl".into(), Value::Null);
            camp.save_gate(&group, &gate)?;
            released.insert("group".into(), item["group"].clone());
        }
        clear_stalls(camp, None, Some(&group), false)?;
    } else if crate::py::opt_truthy(item.get("final")) {
        let mut gate = camp.gate(FINAL)?;
        if is_state(&gate, "waiting")? {
            gate.insert("state".into(), v("pending"));
            gate.insert("hitl".into(), Value::Null);
            camp.save_gate(FINAL, &gate)?;
            released.insert("final".into(), Value::Bool(true));
        }
        clear_stalls(camp, None, None, true)?;
    } else if crate::py::opt_truthy(item.get("cell")) {
        let i = camp.cell_index(&item["cell"])?;
        if eq_str(camp.cell_at(i).get("state"), "waiting") {
            camp.cell_at_mut(i).insert("state".into(), v("open"));
            camp.save_decl()?;
            released.insert("cell".into(), item["cell"].clone());
        }
        clear_stalls(camp, Some(&py_str(&item["cell"])), None, false)?;
    }
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("id", v(id)),
        ("allow", Value::Bool(allow)),
        ("released", Value::Object(released)),
    ]))
}

pub fn cmd_event(camp: &mut Campaign, args: &Args) -> Out {
    // the argument is held text; the decoder reads its real characters
    let data = crate::jsonio::parse(&crate::jsonio::os_text(args.pos(0))).map_err(|e| match e {
        crate::jsonio::JsonError::Decode(text) => {
            PmError::usage(format!("the event is not JSON ({text})"))
        }
        crate::jsonio::JsonError::Other(text) => PmError::Internal(text),
    })?;
    let mut data = match data {
        Value::Object(m) if nonempty_str(m.get("event")) => m,
        _ => return Err(PmError::usage("the event needs an event name")),
    };
    let name = py_str(&data["event"]);
    if RESERVED_EVENTS.contains(&name.as_str()) {
        return Err(PmError::usage(format!(
            "the executor writes {} itself",
            repr_str(&name)
        )));
    }
    data.shift_remove("utc");
    data.shift_remove("event");
    for reserved in ["name", "self"] {
        if data.contains_key(reserved) {
            return Err(PmError::Internal(format!(
                "TypeError: emit() got multiple values for argument {}",
                repr_str(reserved)
            )));
        }
    }
    let _guard = camp.lock(None)?;
    let fields: Vec<(&str, Value)> = data
        .iter()
        .map(|(k, val)| (k.as_str(), val.clone()))
        .collect();
    let event = camp.emit(&name, fields)?;
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("event", Value::Object(event)),
    ]))
}

pub fn cmd_brief(camp: &mut Campaign, args: &Args) -> Out {
    if let Some(done) = args.opt("--done").filter(|d| !d.is_empty()) {
        let _guard = camp.lock(None)?;
        let event = camp.emit("brief", vec![("path", v(done))])?;
        let mut monitor = camp.monitor()?;
        monitor.insert("last_brief_utc".into(), event["utc"].clone());
        camp.save_monitor(&monitor)?;
        return Ok(obj([
            ("ok", Value::Bool(true)),
            ("brief", Value::Object(event)),
        ]));
    }
    let status = crate::status::build_status(camp)?;
    let metrics = crate::status::build_metrics(camp)?;
    let mut out = obj([("ok", Value::Bool(true))]);
    for key in [
        "campaign",
        "instance",
        "waiting",
        "cells",
        "groups",
        "final",
        "actionable",
    ] {
        out.insert(key.into(), status.get(key).cloned().unwrap_or(Value::Null));
    }
    out.insert("metrics".into(), Value::Object(metrics));
    out.insert(
        "write_to".into(),
        Value::from(crate::jsonio::path_text(&camp.dir.join("briefing.md"))),
    );
    Ok(out)
}

/// Clear the stall counters and the session; keep only the running total of blocks.
pub fn reset_monitor(camp: &Campaign) -> Res<()> {
    let total = match camp.monitor() {
        Ok(m) => need(&m, "total_blocks")?.clone(),
        Err(PmError::Usage(_)) => Value::from(0),
        Err(e) => return Err(e),
    };
    let mut fresh = crate::campaign::default_monitor();
    fresh.insert("total_blocks".into(), total);
    camp.save_monitor(&fresh)
}

pub fn cmd_monitor_reset(camp: &mut Campaign, _args: &Args) -> Out {
    let _guard = camp.lock(None)?;
    reset_monitor(camp)?;
    Ok(obj([("ok", Value::Bool(true)), ("monitor", v("reset"))]))
}
