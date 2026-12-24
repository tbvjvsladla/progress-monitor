//! The Stop hook: whether to keep the main agent going, and with what text.
//! The PostToolUse hook: what the watcher adds to a running turn.

use std::io::{Read, Write};
use std::path::Path;

use serde_json::{json, Value};

use crate::campaign::Campaign;
use crate::error::{PmError, Res};
use crate::jsonio::{compact, digest};
use crate::paths::Paths;
use crate::pause::{answered_waits, campaign_state, json_list, pause_spans, phase_overdue};
use crate::py::{
    eq_str, ge_num, need, num, obj, opt_truthy, plus_one, py_eq, py_str, strip, Num, Obj,
};
use crate::status::{actionable, approved_work, briefing_due, DO_THE_WORK};
use crate::time::stamp_now;
use crate::watch::hooks::{hook_seen, live_watcher, post_tool, refresh_binding, stop_hook_holds};
use crate::watch::host::System;
use crate::watch::notice::{note_notice, notify};
use crate::watch::state::{ledger, load_state, save_state, watched};
use crate::watch::subagents::subagent_call;
use crate::{FINAL, TOOL};

/// Stop-hook blocks without a state change when a live watcher takes over anyway.
const WATCHED_BLOCK_CAP: Num = Num::Int(2);
/// A hook gives up on the campaign lock sooner than a command does.
const HOOK_LOCK_WAIT_S: f64 = 5.0;

pub fn state_digest(camp: &mut Campaign) -> Res<String> {
    let phases = camp.phases();
    let mut cells = Obj::new();
    let mut table = Obj::new();
    for c in camp.cells()? {
        let name = py_str(need(&c, "cell")?);
        cells.insert(name.clone(), c["state"].clone());
        let mut row = Obj::new();
        for p in &phases {
            let data = camp.phase(&name, p)?;
            row.insert(
                p.clone(),
                Value::Array(vec![need(&data, "state")?.clone(), data["attempt"].clone()]),
            );
        }
        table.insert(name, Value::Object(row));
    }
    let mut gates = Obj::new();
    let mut names = camp.group_names()?;
    names.push(FINAL.to_string());
    for name in names {
        let state = camp.gate_state(&name)?;
        gates.insert(name, state);
    }
    let executed = camp
        .all_receipts()?
        .iter()
        .filter(|r| eq_str(r.get("result"), "PASS") || eq_str(r.get("result"), "FAIL"))
        .count();
    let reviews = camp.events_named("review")?.len();
    let view = Value::Object(obj([
        ("cells", Value::Object(cells)),
        ("phases", Value::Object(table)),
        ("gates", Value::Object(gates)),
        ("executed", Value::from(executed)),
        ("reviews", Value::from(reviews)),
    ]));
    digest(&view)
}

fn directive(pm: &str, item: &Obj, count: Num, retries: Num) -> Res<(&'static str, String)> {
    let kind = py_str(need(item, "kind")?);
    if kind == "misplaced" {
        // a retry cannot provide a missing environment
        return Ok((
            "bypass",
            format!(
                "다시 시도하지 않고 사람에게 넘긴다: {pm} hitl open --cell {} --kind placement \
                 --question <물음>",
                py_str(need(item, "cell")?)
            ),
        ));
    }
    let spent =
        kind == "phase-running" && ge_num(item.get("retries").unwrap_or(&Value::from(0)), retries)?;
    let text = |k: &str| item.get(k).map_or("None".to_string(), py_str);
    if retries.ge(count) && !spent {
        if kind == "phase-running" {
            return Ok((
                "retry",
                format!(
                    "새 수행자로 다시 시작한다: {pm} phase retry {} {} 그 뒤 {DO_THE_WORK}",
                    text("cell"),
                    text("phase")
                ),
            ));
        }
        if kind == "phase-failed" {
            return Ok((
                "retry",
                format!("{DO_THE_WORK} 닫는 명령: {}", text("command")),
            ));
        }
        return Ok((
            "retry",
            format!("그 일을 한 번 더 시도한다: {}", text("command")),
        ));
    }
    if [
        "phase-running",
        "review",
        "close",
        "fix",
        "phase-failed",
        "phase-start",
    ]
    .contains(&kind.as_str())
    {
        return Ok((
            "bypass",
            format!(
                "이 cell을 멈추고 다음 일로 넘어간다: {pm} cell stop {} --reason hang",
                text("cell")
            ),
        ));
    }
    if kind == "gate-run" || kind == "gate-failed" {
        return Ok((
            "bypass",
            format!(
                "사람에게 넘기고 다음 일로 넘어간다: {pm} hitl open --group {} --kind hang --question <물음>",
                text("group")
            ),
        ));
    }
    Ok((
        "bypass",
        format!("사람에게 넘긴다: {pm} hitl open --final --kind hang --question <물음>"),
    ))
}

pub enum Decision {
    Guide(String),
    Block(String),
}

fn inc(map: &mut Obj, key: &str) -> Res<()> {
    let next = plus_one(need(map, key)?)?;
    map.insert(key.to_string(), next);
    Ok(())
}

/// Keep the agent going (guide or block), or let it stop (None).
pub fn hook_decision(camp: &mut Campaign, payload: &Obj, harness: &str) -> Res<Option<Decision>> {
    if campaign_state(&json_list(camp.events()?))? != Some("open") {
        return Ok(None);
    }
    if harness == "agy" {
        let term = payload
            .get("terminationReason")
            .filter(|v| crate::py::truthy(v))
            .map(|v| strip(&py_str(v)).to_string())
            .unwrap_or_default();
        if !term.is_empty() && term != "NO_TOOL_CALL" {
            return Ok(None);
        }
    }
    let session = match payload
        .get("session_id")
        .filter(|v| crate::py::truthy(v))
        .or_else(|| {
            payload
                .get("conversationId")
                .filter(|v| crate::py::truthy(v))
        }) {
        Some(s) => py_str(s),
        None => "unknown".to_string(),
    };
    if subagent_call(payload, harness)? {
        return Ok(None); // a subagent ending is not the chat stopping
    }
    let inst_name = camp
        .dir
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if let Some(notice) =
        crate::multi::handover_notice(&camp.base, &camp.paths, &inst_name, harness, &session)?
    {
        return Ok(Some(Decision::Block(notice)));
    }
    let sessions = crate::multi::read_sessions(&camp.base)?;
    if let Some(binding) = sessions
        .get("bindings")
        .and_then(Value::as_object)
        .and_then(|b| b.get(&inst_name))
        .and_then(Value::as_object)
    {
        if eq_str(binding.get("harness"), harness)
            && eq_str(binding.get("session"), &session)
            && binding
                .get("handover")
                .and_then(Value::as_object)
                .is_some_and(|h| eq_str(h.get("status"), "yielded"))
        {
            return Ok(None);
        }
    }
    hook_seen(camp, "stop", harness, &session)?;
    let mut monitor = camp.monitor()?;
    let current = monitor["session"].clone();
    if crate::py::truthy(&current) && !eq_str(Some(&current), &session) {
        return Ok(None); // rule 2
    }
    if !crate::py::truthy(&current) {
        monitor.insert("session".into(), Value::from(session.as_str()));
        camp.save_monitor(&monitor)?;
    }
    refresh_binding(camp, payload, &System)?;
    let items = actionable(camp)?;
    if items.is_empty() || stop_hook_holds(camp, &System)? {
        return Ok(None); // rule 3
    }
    // the phase budget leaves out the cell's answered waits and the campaign's pauses
    let budget = crate::py::seconds_of(&camp.budget_value("phase_minutes"))? * 60.0;
    let moment = stamp_now()?;
    let pauses = pause_spans(&json_list(camp.events()?), &moment)?;
    let hitls = json_list(&camp.hitls()?);
    let mut overdue = None;
    for item in &items {
        if !eq_str(item.get("kind"), "phase-running") {
            continue;
        }
        let mut spans = pauses.clone();
        spans.extend(answered_waits(&hitls, &py_str(need(item, "cell")?))?);
        let started = item.get("started").and_then(Value::as_str);
        if phase_overdue(started, &moment, budget, &Value::Array(spans))? {
            overdue = Some(item);
            break;
        }
    }
    let has_bg = opt_truthy(payload.get("background_tasks"))
        || (harness == "agy" && payload.get("fullyIdle") == Some(&Value::Bool(false)));
    if has_bg && overdue.is_none() {
        return Ok(None); // rule 4
    }
    let digest = state_digest(camp)?;
    let changed = !py_eq(&monitor["digest"], &Value::from(digest.as_str()));
    if changed {
        monitor.insert("digest".into(), Value::from(digest));
        monitor.insert("unchanged".into(), Value::from(0));
        monitor.insert("blocks".into(), Value::from(0));
        monitor.insert("released".into(), Value::Bool(false));
    } else {
        inc(&mut monitor, "unchanged")?;
    }
    let refused = num(&monitor["refused_since"])?.gt(Num::Int(0)) && !changed;
    monitor.insert("refused_since".into(), Value::from(0));
    if crate::py::truthy(&monitor["released"]) {
        camp.save_monitor(&monitor)?;
        return Ok(None); // rule 5
    }
    let live = live_watcher(camp, &session)?;
    let mut cap = camp.budget("stop_block_cap");
    if live && cap.gt(WATCHED_BLOCK_CAP) {
        cap = WATCHED_BLOCK_CAP;
    }
    if ge_num(&monitor["blocks"], cap)? {
        camp.emit(
            "monitor-release",
            vec![("blocks", monitor["blocks"].clone())],
        )?;
        monitor.insert("released".into(), Value::Bool(true));
        camp.save_monitor(&monitor)?;
        if watched(camp) && !live {
            // a live watcher carries on by itself
            let text = "종료 훅이 연속 차단 상한에 닿아 세션을 놓아주었다";
            let mut state = load_state(camp)?;
            let sent = notify(&camp.dir, text)?;
            note_notice(&mut state, text, sent);
            save_state(camp, &state)?;
        }
        return Ok(None); // rule 6
    }
    inc(&mut monitor, "blocks")?;
    inc(&mut monitor, "total_blocks")?;
    monitor.insert("last_block_utc".into(), Value::from(stamp_now()?));
    let head = format!(
        "[{TOOL}] 캠페인 {}",
        camp.decl.get("id").map_or("None".to_string(), py_str)
    );
    let pm = camp.pm_prefix();
    if ge_num(&monitor["unchanged"], camp.budget("stall_stops"))? || overdue.is_some() || refused {
        let item = overdue.unwrap_or(&items[0]).clone(); // rule 7
        let key = py_str(&item["key"]);
        let stalls = match monitor.get_mut("stalls") {
            Some(Value::Object(s)) => s,
            _ => {
                return Err(PmError::Internal(
                    "TypeError: 'stalls' is not a mapping".into(),
                ))
            }
        };
        let count = plus_one(stalls.get(&key).unwrap_or(&Value::from(0)))?;
        stalls.insert(key.clone(), count.clone());
        monitor.insert("unchanged".into(), Value::from(0));
        let (name, text) = directive(&pm, &item, num(&count)?, camp.budget("stall_retries"))?;
        camp.emit(
            "hang",
            vec![
                ("item", Value::from(key)),
                ("count", count.clone()),
                ("directive", Value::from(name)),
            ],
        )?;
        camp.save_monitor(&monitor)?;
        let why = if overdue.is_some() {
            "시간 예산을 넘겼다"
        } else if refused {
            "같은 입력으로 실패한 검사를 다시 돌리려 했다"
        } else {
            "상태 변화 없이 종료 시도가 이어졌다"
        };
        return Ok(Some(Decision::Block(format!(
            "{head}: {} 정체다({why}, 이 항목 {}회째). 항목: {}. 지시: {text}",
            approved_work(camp),
            py_str(&count),
            py_str(&item["text"])
        ))));
    }
    camp.save_monitor(&monitor)?;
    let item = &items[0]; // rule 8
    let mut text = format!(
        "{head}: {} 스스로 할 수 있는 일이 {}건 남아 있다. 다음 일: {}. 명령: {}. 전체 목록은 {pm} status로 본다.",
        approved_work(camp),
        items.len(),
        py_str(&item["text"]),
        py_str(&item["command"])
    );
    let due = briefing_due(camp)?;
    if opt_truthy(due.get("hours")) || opt_truthy(due.get("minutes")) {
        let unit = if due.contains_key("minutes") {
            "분"
        } else {
            "시간"
        };
        text.push_str(&format!(
            " {unit} 단위 브리핑 때가 됐다. 브리핑 지시문으로 브리핑을 만든다."
        ));
    }
    Ok(Some(Decision::Guide(text)))
}

/// The hook's input; text that is not a JSON object counts as an empty one.
pub(crate) fn read_payload() -> Res<Obj> {
    let mut raw = Vec::new();
    std::io::stdin()
        .read_to_end(&mut raw)
        .map_err(|e| PmError::os(&e))?;
    let raw = String::from_utf8(raw).map_err(|e| {
        PmError::Internal(format!(
            "UnicodeDecodeError: {}",
            crate::py::decode_error(&e)
        ))
    })?;
    if strip(&raw).is_empty() {
        return Ok(Obj::new());
    }
    Ok(match crate::jsonio::parse_or_skip(&raw)? {
        Some(Value::Object(payload)) => payload,
        _ => Obj::new(),
    })
}

/// A resume worker never takes over the main session's binding, and no hook speaks to it.
fn inside_worker() -> bool {
    std::env::var_os("PM_WORKER").is_some_and(|value| !value.is_empty())
}

/// Resolve `(instance, fenced)` for `stop-hook` and `post-tool-hook` across multi-line `ACTIVE`.
fn route_hook_instance(base: &Path, harness: &str, payload: &Obj) -> Res<(Option<String>, bool)> {
    let actives = crate::multi::active_instances(base)?;
    if actives.is_empty() {
        return Ok((None, false));
    }
    let (camp_id, _binding, fence) =
        crate::multi::resolve_session_campaign(base, harness, payload)?;
    if fence.is_some() {
        return Ok((None, true));
    }
    if camp_id.is_some() {
        return Ok((camp_id, false));
    }
    if actives.len() == 1 {
        let sessions = crate::multi::read_sessions(base)?;
        let only = &actives[0];
        if let Some(existing) = sessions
            .get("bindings")
            .and_then(Value::as_object)
            .and_then(|b| b.get(only))
            .and_then(Value::as_object)
        {
            let session = payload
                .get("session_id")
                .filter(|v| crate::py::truthy(v))
                .or_else(|| {
                    payload
                        .get("conversationId")
                        .filter(|v| crate::py::truthy(v))
                })
                .map(|v| strip(&py_str(v)).to_string())
                .unwrap_or_default();
            if !eq_str(existing.get("harness"), harness)
                || !eq_str(existing.get("session"), &session)
            {
                return Ok((None, false));
            }
        }
        return Ok((Some(only.clone()), false));
    }
    Ok((None, false))
}

/// What the Stop hook answers, or None to let the session stop.
fn stop_output(
    base: &Path,
    harness: &str,
    executor: &str,
    paths: &Paths,
    routed_slot: &mut Option<String>,
) -> Res<Option<Value>> {
    let payload = read_payload()?;
    if inside_worker() {
        return Ok(None);
    }
    let (routed, fenced) = match route_hook_instance(base, harness, &payload) {
        Ok(pair) => pair,
        Err(PmError::Usage(_)) => return Ok(None),
        Err(err) => return Err(err),
    };
    if fenced {
        return Ok(None);
    }
    let Some(inst) = routed else {
        return Ok(None);
    };
    *routed_slot = Some(inst.clone());
    let mut camp = match Campaign::open_instance(base, executor, paths, Some(&inst)) {
        Ok(camp) => camp, // rule 1
        Err(PmError::Usage(_)) => return Ok(None),
        Err(err) => return Err(err),
    };
    let _guard = camp.lock(Some(HOOK_LOCK_WAIT_S))?;
    let Some(decision) = hook_decision(&mut camp, &payload, harness)? else {
        return Ok(None);
    };
    Ok(Some(match (harness, decision) {
        ("agy", Decision::Guide(text) | Decision::Block(text)) => {
            json!({"decision": "continue", "reason": text})
        }
        ("claude", Decision::Guide(text)) => {
            json!({"hookSpecificOutput": {"hookEventName": "Stop", "additionalContext": text}})
        }
        (_, Decision::Guide(text) | Decision::Block(text)) => {
            json!({"decision": "block", "reason": text})
        }
    }))
}

/// What the PostToolUse hook adds to the running turn, if anything.
fn post_tool_output(
    base: &Path,
    harness: &str,
    executor: &str,
    paths: &Paths,
    routed_slot: &mut Option<String>,
) -> Res<Option<Value>> {
    let payload = read_payload()?;
    if inside_worker() || !base.join("ACTIVE").is_file() {
        return Ok(None);
    }
    let (routed, fenced) = route_hook_instance(base, harness, &payload)?;
    if fenced {
        return Ok(Some(json!({
            "hookSpecificOutput": {
                "hookEventName": "PostToolUse",
                "additionalContext": format!(
                    "[{TOOL}] session-fenced: 이 세션의 캠페인 소유권이 종료되었다. 작업을 중단한다."
                ),
            }
        })));
    }
    let Some(inst) = routed else {
        return Ok(None);
    };
    *routed_slot = Some(inst.clone());
    let mut camp = Campaign::open_instance(base, executor, paths, Some(&inst))?;
    let _guard = camp.lock(Some(HOOK_LOCK_WAIT_S))?;
    let text = post_tool(&mut camp, &payload, harness, &System)?;
    Ok(text.map(|text| {
        json!({"hookSpecificOutput": {"hookEventName": "PostToolUse", "additionalContext": text}})
    }))
}

/// Emit an empty JSON object for harnesses whose Stop hook expects valid JSON on stdout.
pub fn emit_hook_noop(harness: &str) {
    if harness == "agy" {
        let mut stdout = std::io::stdout().lock();
        if let Err(err) = stdout.write_all(b"{}\n").and_then(|()| stdout.flush()) {
            complain(&format!("stop-hook noop write error: {err}"));
        }
    }
}

/// One line on stderr; with stderr gone there is nobody left to tell.
fn complain(text: &str) {
    let _ = writeln!(std::io::stderr(), "[{TOOL}] {text}");
}

/// The hook fails open, but leaves the failure where the watcher's records are.
pub(crate) fn record_failure(base: &Path, hook: &str, message: &str, instance: Option<&str>) {
    complain(&format!("{hook} error, not blocking: {message}"));
    let recorded = (|| -> Res<()> {
        let target_name = match instance {
            Some(name) => Some(name.to_string()),
            None => crate::multi::active_instances(base)?.into_iter().next(),
        };
        if let Some(name) = target_name {
            let folder = base.join(&name);
            if folder.is_dir() {
                let entry = [("hook", Value::from(hook)), ("error", Value::from(message))];
                ledger(&folder, obj(entry))?;
            }
        }
        Ok(())
    })();
    if let Err(err) = recorded {
        complain(&format!(
            "{hook} failure could not be recorded: {}",
            err.described()
        ));
    }
}

/// Print what `work` answers; true when something was printed. A failure is recorded and
/// never returned: the harness would read a non-zero exit as a block.
fn answer(
    base: &Path,
    hook: &str,
    work: impl FnOnce(&mut Option<String>) -> Res<Option<Value>> + std::panic::UnwindSafe,
) -> bool {
    let mut routed = None;
    let printed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(out) = work(&mut routed)? else {
            return Ok(false);
        };
        let line = crate::jsonio::encode(&(compact(&out) + "\n"))?;
        let mut stdout = std::io::stdout().lock();
        stdout
            .write_all(line.as_bytes())
            .and_then(|()| stdout.flush())
            .map_err(|e| PmError::os(&e))?;
        Ok(true)
    }))
    .unwrap_or_else(|_| Err(PmError::Internal("panic".into())));
    printed.unwrap_or_else(|err: PmError| {
        record_failure(base, hook, &err.described(), routed.as_deref());
        false
    })
}

/// Never fails: a non-zero exit would be read by the harness as a block.
pub fn stop_hook(base: &Path, harness: &str, executor: &str, paths: &Paths) {
    if !answer(base, "stop-hook", |routed| {
        stop_output(base, harness, executor, paths, routed)
    }) {
        emit_hook_noop(harness);
    }
}

/// After a tool call: add a due briefing to the running turn. Never fails either.
pub fn post_tool_hook(base: &Path, harness: &str, executor: &str, paths: &Paths) {
    answer(base, "post-tool-hook", |routed| {
        post_tool_output(base, harness, executor, paths, routed)
    });
}
