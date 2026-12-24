//! Installing the watcher, what `watch doctor` can prove, and the decisions a person records:
//! cell changes, approvals and the briefing period.

mod common;

use std::fs;
use std::path::PathBuf;

use common::watch::{Watch, SESSION};
use common::{pluck, s};
use serde_json::{json, Value};

/// The hook entries for Codex, as `init` lays them.
fn install_codex_hooks(sb: &Watch) {
    sb.ok(&["init", "--apply", "--harness", "codex"]);
    assert!(sb.tmp.join(".codex/hooks.json").is_file());
}

/// The checks of a `watch doctor` that could not prove everything.
fn doctor(sb: &Watch) -> Value {
    sb.no(&["watch", "doctor"])["checks"].clone()
}

fn unit_folder(sb: &Watch) -> PathBuf {
    let out = sb.ok(&["watch", "install"]);
    let folder = PathBuf::from(out["folder"].as_str().unwrap());
    assert!(folder.starts_with(&sb.tmp), "{out}");
    folder
}

fn file_names(folder: &PathBuf) -> Vec<String> {
    fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect()
}

fn ask_before_cell_changes(sb: &Watch) {
    sb.ok(&["policy", "set", "--cell-changes", "ask", "--ref", "chat"]);
}

// -- Evidence

#[test]
fn doctor_ignores_other_sessions_and_earlier_bindings() {
    let sb = Watch::new();
    install_codex_hooks(&sb);
    sb.brief_every_ten();
    sb.bind();
    sb.tick(0);
    sb.tick(10);
    sb.answer_queued();
    sb.tick(11);
    sb.hook_with(SESSION, "codex", json!({}));
    sb.hook_with("other-session", "codex", json!({}));
    let proven = |checks: &Value| {
        ["stop_hook", "delivery"].map(|name| checks[name]["state"].as_str().unwrap().to_string())
    };
    assert_eq!(proven(&doctor(&sb)), ["ok", "ok"]);
    sb.at(12);
    sb.ok(&["session", "unbind"]);
    sb.bind_to("codex", "other-session", sb.window_pid());
    assert_eq!(proven(&doctor(&sb)), ["unproven", "unproven"]);
    sb.at(20);
    sb.ok(&["session", "unbind"]);
    sb.bind_to("codex", SESSION, sb.window_pid());
    assert_eq!(doctor(&sb)["stop_hook"]["state"], "unproven");
}

#[test]
fn doctor_timer_needs_an_active_unit() {
    let sb = Watch::new();
    sb.ok(&["watch", "install", "--apply"]);
    assert_eq!(doctor(&sb)["timer"]["state"], "unproven");
    let timer = file_names(&unit_folder(&sb))
        .into_iter()
        .find(|name| name.ends_with(".timer"))
        .expect("a timer unit");
    sb.set_unit(&timer, "active");
    assert_eq!(doctor(&sb)["timer"]["state"], "ok");
}

// -- Setup

#[test]
fn doctor_reports_unproven_hook() {
    let sb = Watch::new();
    install_codex_hooks(&sb);
    sb.bind();
    sb.tick(0);
    let out = sb.no(&["watch", "doctor"]);
    assert_eq!(out["refused"], "unproven");
    assert_eq!(out["checks"]["stop_hook"]["state"], "unproven");
    sb.hook_with(SESSION, "codex", json!({}));
    let checks = doctor(&sb);
    assert_eq!(checks["stop_hook"]["state"], "ok");
    assert_eq!(checks["post_tool_hook"]["state"], "unproven");
}

#[test]
fn hook_failure_is_recorded() {
    let sb = Watch::new();
    fs::write(sb.inst.join("monitor.json"), "{").unwrap();
    assert_eq!(sb.hook(), None);
    let last = sb.ledger().pop().unwrap();
    assert!(last["error"].as_str().unwrap().contains("monitor.json"));
}

#[test]
fn install_previews_then_writes_and_removes_units() {
    let sb = Watch::new();
    let preview = sb.ok(&["watch", "install"]);
    assert_eq!(preview["mode"], "dry-run");
    assert_eq!(preview["units"].as_object().unwrap().len(), 3);
    let folder = unit_folder(&sb);
    assert!(!folder.exists());
    let out = sb.ok(&["watch", "install", "--apply"]);
    assert_eq!(out["units"].as_array().unwrap().len(), 3);
    let service = file_names(&folder)
        .into_iter()
        .find(|name| name.ends_with(".service") && !name.ends_with("-alert.service"))
        .expect("the tick's service");
    let text = fs::read_to_string(folder.join(service)).unwrap();
    assert!(
        text.contains("\"watch\" \"tick\" \"--instance\" \"camp\""),
        "{text}"
    );
    assert!(text.contains("OnFailure="), "{text}");
    sb.ok(&["watch", "uninstall", "--apply"]);
    assert_eq!(file_names(&folder), Vec::<String>::new());
}

#[test]
fn a_finished_campaign_keeps_its_last_tick_fresh() {
    let sb = Watch::with_fields(json!({"tick_minutes": 5}));
    sb.tick(0);
    sb.edit_watch(|state| {
        state["state"] = json!("complete");
        state["message"] = Value::Null;
    });
    sb.finish(&["a1", "a2", "b1"]);
    sb.ok(&["gate", "run", "g-a"]);
    sb.ok(&["gate", "run", "g-b"]);
    sb.ok(&["final", "run"]);
    sb.at(60);
    assert_eq!(sb.ok(&["watch", "tick"])["skipped"], "complete");
    assert_eq!(sb.warnings(), Vec::<String>::new());
}

// -- Cell changes a person decides

#[test]
fn refs_are_recorded_and_a_new_ref_overrides_a_no() {
    let sb = Watch::new();
    ask_before_cell_changes(&sb);
    let cancel = ["cell", "cancel", "a2", "--reason", "x"];
    let again = [&cancel[..], &["--ref", "asked again: yes"]].concat();
    sb.no(&cancel);
    sb.ok(&["hitl", "answer", "h1", "--ref", "said no"]);
    sb.no(&again);
    sb.ok(&[
        "hitl",
        "answer",
        "h2",
        "--ref",
        "asked again: yes",
        "--allow",
    ]);
    sb.ok(&again);
    let spec = sb.spec("c9", "g-b", json!({}));
    sb.ok(&["cell", "add", &spec, "--ref", "said yes"]);
    let mut changes = sb.events("cell-cancel");
    changes.extend(sb.events("cell-add"));
    assert_eq!(
        pluck(&changes, "ref"),
        json!(["asked again: yes", "said yes"])
    );
}

#[test]
fn after_a_no_only_the_ref_of_a_later_yes_counts() {
    let sb = Watch::new();
    ask_before_cell_changes(&sb);
    let cancel = ["cell", "cancel", "a2", "--reason", "x"];
    let with_ref = |text: &'static str| [&cancel[..], &["--ref", text]].concat();
    sb.no(&cancel);
    sb.ok(&["hitl", "answer", "h1", "--ref", "said no"]);
    for text in ["said no ", "anything else"] {
        let out = sb.no(&with_ref(text));
        assert_eq!(out["refused"], "cell-change-needs-user", "{text}");
        assert_eq!(out["hitl"], "h2", "{text}");
    }
    assert_eq!(sb.events("hitl").len(), 2);
    sb.ok(&["hitl", "answer", "h2", "--ref", "said yes", "--allow"]);
    sb.no(&with_ref("said yes, honest"));
    sb.ok(&with_ref(" said yes "));
}

#[test]
fn agy_is_not_told_to_set_a_policy_that_does_nothing() {
    let out = Watch::with_worker("agy").ok(&["watch", "install"]);
    let warning = out["warning"].as_str().expect("a warning");
    assert!(!warning.contains("policy set"), "{warning}");
}

#[test]
fn cell_change_asks_and_others_continue() {
    let sb = Watch::new();
    ask_before_cell_changes(&sb);
    let before = sb.ok(&["status"])["actionable"].clone();
    let spec = sb.spec("c9", "g-b", json!({}));
    for _ in 0..2 {
        let out = sb.no(&["cell", "add", &spec]);
        assert_eq!(out["refused"], "cell-change-needs-user");
    }
    sb.no(&["cell", "cancel", "a2", "--reason", "not needed"]);
    assert_eq!(
        pluck(&sb.events("hitl"), "change"),
        json!(["add:c9", "cancel:a2"])
    );
    assert_eq!(sb.ok(&["status"])["actionable"], before);
    sb.ok(&["cell", "add", &spec, "--ref", "user said yes"]);
    assert_eq!(sb.cell("c9")["origin"], "plan");
    sb.ok(&["hitl", "answer", "h2", "--ref", "user said no"]);
    let out = sb.no(&["cell", "cancel", "a2", "--reason", "x"]);
    assert_eq!(out["refused"], "cell-change-denied");
}

#[test]
fn approval_closed_kinds() {
    let sb = Watch::new();
    let approve = |kind: &'static str, text: &'static str| {
        [
            "approval", "add", "--kinds", kind, "--cell", "a1", "--ref", text,
        ]
    };
    let ask = |cell: &'static str, kind: &'static str| {
        sb.ok(&[
            "hitl",
            "open",
            "--cell",
            cell,
            "--kind",
            kind,
            "--question",
            "which way?",
        ])
    };
    for kind in ["hang", "destructive", "scope"] {
        let out = sb.no(&approve(kind, "r"));
        assert_eq!(out["refused"], "kind-not-approvable", "{kind}");
    }
    let approval = sb.ok(&approve("approach", "plan.md"));
    let out = ask("a1", "approach");
    assert_eq!(out["already_approved"], true);
    assert_eq!(out["ref"], "plan.md");
    assert_eq!(sb.cell("a1")["state"], "open");
    let other = ask("a2", "approach");
    assert_eq!(other["state"], "waiting");
    assert!(!other["actionable"].as_array().unwrap().is_empty());
    assert_eq!(ask("a1", "hang")["state"], "waiting");
    let ident = approval["id"].as_str().unwrap();
    sb.ok(&["approval", "revoke", ident, "--reason", "done"]);
    assert_eq!(ask("b1", "approach").get("already_approved"), None);
}

#[test]
fn briefing_minutes_win_over_hours() {
    let sb = Watch::make(false, Some("codex"), json!({}));
    let out = sb.ok(&[
        "open",
        "--briefing-every-hours",
        "1",
        "--briefing-every-minutes",
        "10",
    ]);
    assert_eq!(out["briefing"]["every_minutes"], json!(10.0));
    sb.at(11);
    assert_eq!(
        sb.ok(&["status"])["briefing_due"],
        json!({"on_phase": false, "hours": false, "minutes": true})
    );
}

/// The tick and the alert are run by the executable that installed them.
#[test]
fn units_run_this_executable() {
    let sb = Watch::new();
    let units = sb.ok(&["watch", "install"])["units"].clone();
    let program = format!("ExecStart=\"{}\" ", common::PM);
    let services: Vec<&str> = units
        .as_object()
        .unwrap()
        .iter()
        .filter(|(name, _)| name.ends_with(".service"))
        .map(|(_, text)| text.as_str().unwrap())
        .collect();
    assert_eq!(services.len(), 2);
    for text in services {
        assert!(text.contains(&program), "{text}");
        assert!(text.contains(&format!("PM_PROJECT_ROOT={}", s(&sb.tmp))));
    }
}
