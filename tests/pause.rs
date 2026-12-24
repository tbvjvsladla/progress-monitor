//! pause and resume: a campaign steps aside without closing, another one opens, and it comes back.

mod common;

use std::fs;
use std::path::PathBuf;

use common::{
    copy_tree, now_us, pluck, utc_iso, utc_iso_minutes_before, ModeGuard, Sandbox, Sleeper,
};
use serde_json::{json, Value};

/// A sandbox that is not opened yet, with a second unopened instance `camp2` beside `camp`.
fn sandbox() -> Sandbox {
    let sb = Sandbox::with(json!({}), false, &[]);
    let second = sb.base.join("camp2");
    copy_tree(&sb.inst, &second);
    let mut decl = Sandbox::read(&second.join("campaign.json"));
    decl["id"] = json!("camp2");
    Sandbox::write(&second.join("campaign.json"), &decl);
    sb
}

fn active(sb: &Sandbox) -> Option<String> {
    let path = sb.base.join("ACTIVE");
    path.exists()
        .then(|| fs::read_to_string(&path).unwrap().trim().to_string())
}

fn make_active(sb: &Sandbox, name: &str) {
    fs::write(sb.base.join("ACTIVE"), format!("{name}\n")).unwrap();
}

/// A gate record that looks like a run another live process has started. The process
/// lives as long as the returned guard.
fn running(sb: &Sandbox, group: &str) -> (PathBuf, Sleeper) {
    let sleeper = Sleeper::start();
    let path = sb.inst.join("gates").join(format!("{group}.status.json"));
    Sandbox::write(
        &path,
        &json!({"schema_version": 2, "group": group, "state": "pending", "runs": 1,
                "started": utc_iso(now_us()), "ended": null, "members": [],
                "hitl": null, "checks": [], "pid": sleeper.pid()}),
    );
    (path, sleeper)
}

fn phase_file(sb: &Sandbox) -> PathBuf {
    sb.inst
        .join("cells")
        .join("a1")
        .join("phases")
        .join("prepare.status.json")
}

/// Set the start of a1/prepare to `minutes` before `moment_us`.
fn started(sb: &Sandbox, moment_us: i128, minutes: i64) {
    let path = phase_file(sb);
    let mut state = Sandbox::read(&path);
    state["started"] = json!(utc_iso_minutes_before(moment_us, minutes));
    Sandbox::write(&path, &state);
}

fn text(value: &Value) -> &str {
    value
        .as_str()
        .unwrap_or_else(|| panic!("not a text: {value}"))
}

fn tasks() -> Value {
    json!({"background_tasks": [{"id": "t1", "type": "shell", "status": "running"}]})
}

#[test]
fn pause_lets_another_campaign_open() {
    let sb = sandbox();
    sb.ok(&["open"]);
    let out = sb.ok(&["pause", "--reason", "another campaign goes first"]);
    assert_eq!(out["paused"], "camp");
    assert!(text(&out["resume"]).contains("resume camp --reason"));
    assert!(out.get("skills").is_none());
    assert_eq!(active(&sb), None);
    assert_eq!(
        pluck(&sb.events("campaign-pause"), "reason"),
        json!(["another campaign goes first"])
    );
    sb.assert_lint();

    make_active(&sb, "camp2");
    assert_eq!(sb.ok(&["open"])["campaign"], "camp2");
    fs::remove_file(sb.base.join("ACTIVE")).unwrap(); // camp2 ends by clearing ACTIVE

    let out = sb.ok(&["resume", "camp", "--reason", "back to the first campaign"]);
    assert_eq!(out["resumed"], "camp");
    assert_eq!(active(&sb).as_deref(), Some("camp"));
    let resumed = sb.events("campaign-resume");
    assert_eq!(resumed.len(), 1);
    assert!(resumed[0]["paused_seconds"].is_f64());
    assert!(resumed[0]["paused_seconds"].as_f64().unwrap() >= 0.0);
    assert_eq!(resumed[0]["paused_seconds"], out["paused_seconds"]);
    sb.ok(&["status"]);
    sb.assert_lint();
}

#[test]
fn refusals_leave_active_alone() {
    let sb = sandbox();
    make_active(&sb, "camp2"); // not opened yet
    assert_eq!(
        sb.no(&["pause", "--reason", "step aside"])["refused"],
        "not-open"
    );
    assert_eq!(active(&sb).as_deref(), Some("camp2"));
    assert_eq!(
        fs::read_to_string(sb.base.join("camp2").join("journey.jsonl")).unwrap(),
        ""
    );

    make_active(&sb, "camp");
    sb.ok(&["open"]);
    assert!(text(&sb.no_code(&["pause", "--reason", " "], 2)["error"]).contains("--reason"));
    let (gate, _sleeper) = running(&sb, "g-a");
    let out = sb.no(&["pause", "--reason", "step aside"]);
    assert_eq!(
        (out["refused"].clone(), out["groups"].clone()),
        (json!("gate-running"), json!(["g-a"]))
    );
    assert_eq!(active(&sb).as_deref(), Some("camp"));
    assert_eq!(sb.events("campaign-pause"), Vec::<Value>::new());
    fs::remove_file(gate).unwrap();
    sb.ok(&["pause", "--reason", "step aside"]);
    assert_eq!(active(&sb), None);
}

#[test]
fn pause_waits_for_a_running_final_check() {
    let sb = sandbox();
    sb.ok(&["open"]);
    let _running = running(&sb, "_final");
    let out = sb.no(&["pause", "--reason", "step aside"]);
    assert_eq!(
        (out["refused"].clone(), out["groups"].clone()),
        (json!("gate-running"), json!(["_final"]))
    );
    assert_eq!(active(&sb).as_deref(), Some("camp"));
}

#[test]
fn resume_refuses_another_active_and_unpaused() {
    let sb = sandbox();
    sb.ok(&["open"]);
    let out = sb.no(&["resume", "camp", "--reason", "come back"]);
    assert_eq!(
        (out["refused"].clone(), out["state"].clone()),
        (json!("not-paused"), json!("open"))
    );
    assert_eq!(active(&sb).as_deref(), Some("camp"));

    sb.ok(&["pause", "--reason", "step aside"]);
    make_active(&sb, "camp2");
    let out = sb.no(&["resume", "camp", "--reason", "come back"]);
    assert_eq!(
        (out["refused"].clone(), out["active_campaign"].clone()),
        (json!("target-already-active"), json!("camp2"))
    );
    assert_eq!(out["campaign"], json!("camp2"));
    assert!(text(&out["hint"]).contains("pause --reason"));
    assert_eq!(active(&sb).as_deref(), Some("camp2"));

    fs::remove_file(sb.base.join("ACTIVE")).unwrap();
    let out = sb.no(&["resume", "camp2", "--reason", "it was never opened"]);
    assert_eq!(out["refused"], "not-paused");
    assert!(out.get("state").is_none());
    assert_eq!(
        active(&sb),
        None,
        "the ACTIVE this resume wrote is taken back"
    );

    assert!(
        text(&sb.no_code(&["resume", "nope", "--reason", "come back"], 2)["error"])
            .contains("not a campaign instance")
    );
    assert_eq!(active(&sb), None);
    assert_eq!(sb.events("campaign-resume"), Vec::<Value>::new());
}

#[test]
fn paused_time_is_not_counted_against_the_phase_budget() {
    let sb = sandbox();
    sb.ok(&["open"]);
    sb.ok(&["phase", "start", "a1", "prepare"]);
    let moment = now_us();

    started(&sb, moment, 120);
    assert!(
        sb.hook_with("s1", "claude", tasks()).is_some(),
        "no pause: 120 is over the 90 minutes"
    );

    sb.ok(&["pause", "--reason", "step aside"]);
    sb.ok(&["resume", "camp", "--reason", "come back"]);
    sb.retime(moment, |event| match event["event"].as_str() {
        Some("campaign-pause") => Some(110),
        Some("campaign-resume") => Some(20),
        _ => Some(130),
    });
    assert!(
        sb.hook_with("s1", "claude", tasks()).is_none(),
        "120 - 90 paused = 30"
    );

    started(&sb, moment, 181);
    let out = sb
        .hook_with("s1", "claude", tasks())
        .expect("181 - 90 paused = 91");
    assert!(text(&out["reason"]).contains("phase retry a1 prepare"));

    let question = sb.ok(&[
        "hitl",
        "open",
        "--cell",
        "a1",
        "--kind",
        "decision",
        "--question",
        "Choose a path",
    ]);
    sb.ok(&["hitl", "answer", text(&question["id"]), "--ref", "plan.md"]);
    sb.retime(moment, |event| {
        (event.get("id") == Some(&question["id"])).then(|| match event["event"].as_str() {
            Some("hitl") => 100,
            _ => 70,
        })
    });
    let out = sb
        .hook_with("s1", "claude", tasks())
        .expect("the answered wait inside the pause is not taken off twice");
    assert_eq!(out["decision"], "block");
}

#[test]
fn hook_is_silent_while_paused_and_starts_fresh_after_resume() {
    let sb = sandbox();
    sb.ok(&["open"]);
    sb.ok(&["phase", "start", "a1", "prepare"]);
    assert!(sb.hook_s("s1").expect("a guide")["hookSpecificOutput"]
        .get("additionalContext")
        .is_some());
    assert_eq!(sb.monitor()["session"], "s1");
    sb.ok(&["pause", "--reason", "step aside"]);
    let before = sb.monitor();
    assert_eq!(sb.hook_s("s1"), None);
    assert_eq!(sb.hook_s("s2"), None);
    assert_eq!(sb.monitor(), before);
    sb.ok(&["resume", "camp", "--reason", "come back"]);
    let after = sb.monitor();
    assert_eq!(
        (
            after["session"].clone(),
            after["blocks"].clone(),
            after["total_blocks"].clone()
        ),
        (Value::Null, json!(0), before["total_blocks"].clone())
    );
    assert!(
        sb.hook_s("s2").is_some(),
        "a new session can take the campaign over"
    );
    sb.assert_lint();
}

#[test]
fn status_names_the_paused_campaign() {
    let sb = sandbox();
    sb.ok(&["open"]);
    sb.ok(&["pause", "--reason", "step aside"]);
    let (code, data) = sb.pm(&["status"]);
    assert_eq!(code, 2);
    let data = data.expect("a JSON error");
    let error = text(&data["error"]);
    assert!(error.contains("no active campaign"));
    assert!(error.contains("paused: camp "));
    assert!(error.contains("resume <name> --reason"));
}

#[test]
fn event_refuses_the_campaign_level_events() {
    let sb = sandbox();
    sb.ok(&["open"]);
    for name in ["campaign-pause", "campaign-resume"] {
        let event = json!({ "event": name }).to_string();
        assert!(text(&sb.no_code(&["event", &event], 2)["error"]).contains("executor writes"));
    }
    let mut both = sb.events("campaign-pause");
    both.extend(sb.events("campaign-resume"));
    assert_eq!(both, Vec::<Value>::new());
}

#[test]
fn pause_again_finishes_a_pause_that_stopped_half_way() {
    let sb = sandbox();
    sb.ok(&["open"]);
    let locked = ModeGuard::set(&sb.base, 0o555); // ACTIVE cannot be removed
    sb.no_code(&["pause", "--reason", "step aside"], 2);
    drop(locked);
    assert_eq!(
        (sb.events("campaign-pause").len(), active(&sb)),
        (1, Some("camp".to_string()))
    );
    let out = sb.ok(&["pause", "--reason", "finish the pause"]);
    assert!(text(&out["note"]).contains("already paused"));
    assert_eq!(active(&sb), None);
    assert_eq!(sb.events("campaign-pause").len(), 1);
    sb.ok(&["resume", "camp", "--reason", "come back"]);
    assert_eq!(
        (active(&sb), sb.events("campaign-resume").len()),
        (Some("camp".to_string()), 1)
    );
}

#[test]
fn pausing_again_does_not_write_a_second_event() {
    let sb = sandbox();
    sb.ok(&["open"]);
    sb.ok(&["pause", "--reason", "step aside"]);
    make_active(&sb, "camp"); // as if ACTIVE could not be removed
    let out = sb.ok(&["pause", "--reason", "finish the pause"]);
    assert!(text(&out["note"]).contains("already paused"));
    assert_eq!((sb.events("campaign-pause").len(), active(&sb)), (1, None));
}

#[test]
fn resume_keeps_active_when_only_its_event_failed() {
    let sb = sandbox();
    sb.ok(&["open"]);
    sb.ok(&["pause", "--reason", "step aside"]);
    let journey = sb.inst.join("journey.jsonl");
    let locked = ModeGuard::set(&journey, 0o444); // the event cannot be written
    let (code, data) = sb.pm(&["resume", "camp", "--reason", "come back"]);
    assert_eq!(code, 2);
    assert!(text(&data.expect("a JSON error")["error"]).contains("run the same resume again"));
    assert_eq!(active(&sb).as_deref(), Some("camp"));
    assert_eq!(sb.events("campaign-resume"), Vec::<Value>::new());
    drop(locked);
    sb.ok(&["resume", "camp", "--reason", "come back"]);
    assert_eq!(sb.events("campaign-resume").len(), 1);
    sb.assert_lint();
}

#[test]
fn pause_and_resume_round_trip() {
    let sb = sandbox();
    sb.ok(&["open"]);
    sb.ok(&["phase", "start", "a1", "prepare"]);
    assert!(sb
        .ok(&["pause", "--reason", "step aside"])
        .get("skills")
        .is_none());
    let out = sb.ok(&["resume", "camp", "--reason", "come back"]);
    for key in ["resumed", "paused_seconds", "next"] {
        assert!(out.get(key).is_some(), "{key} in {out}");
    }
    assert!(out.get("skills").is_none());
    sb.ok(&["phase", "close", "a1", "prepare"]); // the work goes on after the resume
    sb.ok(&["pause", "--reason", "step aside again"]);
    sb.ok(&["resume", "camp", "--reason", "come back again"]);
    let names: Vec<Value> = sb
        .all_events()
        .iter()
        .filter(|e| text(&e["event"]).starts_with("campaign-"))
        .map(|e| e["event"].clone())
        .collect();
    assert_eq!(
        Value::Array(names),
        json!([
            "campaign-open",
            "campaign-pause",
            "campaign-resume",
            "campaign-pause",
            "campaign-resume"
        ])
    );
    assert_eq!(active(&sb).as_deref(), Some("camp"));
    sb.assert_lint();
}

/// After a resume that stopped before its event, ACTIVE names the campaign and its last
/// campaign-level event is the pause: the stop hook stays silent while paused, and
/// `pause_spans` runs an open pause up to `moment` (ignoring a pause whose time is unreadable).
#[test]
fn paused_time_runs_to_now_after_a_failed_resume() {
    let sb = sandbox();
    sb.ok(&["open"]);
    sb.ok(&["phase", "start", "a1", "prepare"]);
    sb.ok(&["pause", "--reason", "step aside"]);
    let journey = sb.inst.join("journey.jsonl");
    let locked = ModeGuard::set(&journey, 0o444);
    sb.no_code(&["resume", "camp", "--reason", "come back"], 2);
    drop(locked);
    assert_eq!(active(&sb).as_deref(), Some("camp"));
    assert_eq!(
        sb.all_events().last().map(|e| e["event"].clone()),
        Some(json!("campaign-pause"))
    );

    let moment = now_us();
    let moment_iso = utc_iso(moment);
    started(&sb, moment, 120);
    sb.retime(moment, |event| match event["event"].as_str() {
        Some("campaign-pause") => Some(110),
        _ => Some(130),
    });
    assert_eq!(
        sb.hook_with("s1", "claude", tasks()),
        None,
        "stop-hook stays silent while campaign state is paused"
    );
    let spans = progress_monitor::pause::pause_spans(&Value::Array(sb.all_events()), &moment_iso)
        .expect("pause_spans succeeds");
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0][1], json!(moment_iso));

    // a pause whose time cannot be read produces no span
    sb.edit_journey(|event| {
        if event["event"] == "campaign-pause" {
            event.as_object_mut().unwrap().remove("utc");
        }
    });
    let spans_no_utc =
        progress_monitor::pause::pause_spans(&Value::Array(sb.all_events()), &moment_iso)
            .expect("pause_spans succeeds");
    assert!(spans_no_utc.is_empty());
    assert_eq!(
        sb.hook_with("s1", "claude", tasks()),
        None,
        "stop-hook still stays silent while campaign state is paused"
    );
}
