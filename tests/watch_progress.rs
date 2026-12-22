//! The watcher's verdicts: what counts as progress, and the ladder from a stall to a worker
//! and then to a person.

mod common;

use std::fs::{self, OpenOptions};
use std::io::Write;

use common::watch::{action_types, Watch};
use common::{pluck, Sandbox, Sleeper};
use serde_json::{json, Value};

// -- Progress

#[test]
fn blocked_text_does_not_stop() {
    let sb = Watch::new();
    sb.tick(0);
    fs::create_dir_all(sb.inst.join("logs")).unwrap();
    fs::write(sb.inst.join("logs/report.log"), "BLOCKED: cannot go on\n").unwrap();
    let mut cell = OpenOptions::new()
        .append(true)
        .open(sb.inst.join("cells/a1/cell.md"))
        .unwrap();
    cell.write_all(b"BLOCKED\n").unwrap();
    let out = sb.tick(25);
    assert_eq!(out["state"], "resume-requested");
    assert_eq!(action_types(&out), ["start-worker"]);
    assert_eq!(sb.events("hitl"), Vec::<Value>::new());
}

#[test]
fn artifacts_give_progress_and_nothing_else_does() {
    let sb = Watch::with_fields(json!({"artifacts": ["extra"]}));
    assert_eq!(sb.tick(0)["state"], "unproven");
    sb.scratch("new.txt", "x\n");
    assert_eq!(sb.tick(5)["state"], "progressing");
    fs::create_dir(sb.tmp.join("extra")).unwrap();
    fs::write(sb.tmp.join("extra/out.bin"), "x").unwrap();
    let out = sb.tick(30);
    assert_eq!(out["state"], "progressing");
    assert_eq!(out["progress_at"], json!(sb.iso(30)));
    sb.ok(&["phase", "start", "a1", "prepare"]);
    assert_eq!(sb.tick(55)["state"], "resume-requested");
}

#[test]
fn resumed_only_after_a_new_artifact() {
    let sb = Watch::new();
    sb.tick(0);
    sb.tick(25);
    assert_eq!(sb.tick(26)["state"], "resume-requested");
    sb.commit("alpha/done.txt", "work\n", "change");
    assert_eq!(sb.tick(27)["state"], "resumed");
    assert_eq!(sb.tick(28)["state"], "progressing");
}

#[test]
fn watch_runs_no_checks() {
    let sb = Watch::new();
    sb.finish(&["b1"]);
    let counts = || {
        (
            sb.all_receipts().len(),
            sb.events("check").len(),
            sb.events("gate").len(),
        )
    };
    let before = counts();
    for minute in [0, 25, 50] {
        sb.tick(minute);
    }
    assert_eq!(counts(), before);
}

#[test]
fn metrics_idle_time() {
    let sb = Watch::new();
    sb.tick(0);
    sb.tick(25);
    sb.tick(40);
    let metrics = sb.ok(&["metrics"]);
    assert_eq!(metrics["idle_seconds"], json!(2400.0));
    assert_eq!(metrics["stalls"], 1);
    assert_eq!(metrics["worker_runs"], 1);
    sb.commit("alpha/done.txt", "work\n", "change");
    sb.tick(45);
    let metrics = sb.ok(&["metrics"]);
    assert_eq!(metrics["idle_seconds"], json!(2400.0));
    assert_eq!(metrics["recoveries"], 1);
    assert_eq!(metrics["recovery_seconds"], json!(1200.0));
}

#[test]
fn dry_run_writes_nothing() {
    let sb = Watch::new();
    sb.tick(0);
    sb.at(25);
    let before = sb.watch();
    let out = sb.ok(&["watch", "tick", "--dry-run"]);
    assert_eq!(out["state"], "resume-requested");
    assert_eq!(out["dry_run"], true);
    assert_eq!(sb.watch(), before);
    assert!(sb.workers().is_empty());
}

#[test]
fn watch_follows_campaign_lifecycle() {
    let sb = Watch::make(false, Some("codex"), json!({}));
    assert_eq!(sb.ok(&["watch", "tick"])["skipped"], "not-open");
    assert!(!sb.inst.join("watch.json").exists());
    sb.ok(&["open"]);
    sb.tick(0);
    sb.tick(25);
    let unit = sb.watch()["worker"]["unit"].as_str().unwrap().to_string();
    sb.ok(&["pause", "--reason", "later"]);
    assert!(sb.calls("systemctl").contains(
        &["systemctl", "--user", "stop", &unit]
            .map(String::from)
            .to_vec()
    ));
    let kept = sb.watch();
    sb.at(90);
    let tick = ["watch", "tick", "--instance", "camp"];
    assert_eq!(sb.ok(&tick)["skipped"], "inactive");
    assert_eq!(sb.watch(), kept);
    assert_eq!(sb.workers().len(), 1);
    sb.ok(&["resume", "camp", "--reason", "back"]);
    assert_eq!(sb.tick(91)["state"], "unproven");
    fs::remove_file(sb.base.join("ACTIVE")).unwrap();
    assert_eq!(sb.ok(&tick)["skipped"], "inactive");
}

#[test]
fn status_shows_watch_only_after_opting_in() {
    let sb = Watch::new();
    assert_eq!(sb.ok(&["status"]).get("watch"), None);
    sb.tick(0);
    assert_eq!(sb.ok(&["status"])["watch"]["state"], "unproven");
    sb.at(150);
    assert_eq!(sb.warnings().len(), 1);
}

// -- Ladder

#[test]
fn phantom_resume_escalates() {
    let sb = Watch::new();
    sb.tick(0);
    sb.tick(25);
    sb.finish_worker_with("nothing to show\n", 0);
    sb.tick(26);
    assert!(sb.worker_text(1).contains("nothing to show"));
    sb.finish_worker();
    let out = sb.tick(27);
    assert_eq!(action_types(&out)[..2], ["hitl", "start-worker"]);
    assert_eq!(sb.alerts().len(), 1);
    let hitls = sb.events("hitl");
    assert_eq!(pluck(&hitls, "kind"), json!(["hang"]));
    assert_eq!(pluck(&hitls, "cell"), json!(["a1"]));
    assert_eq!(sb.watch()["worker"]["identity"], "phase:a2/prepare");
    assert!(!sb.states().contains(&"resumed".to_string()));
}

#[test]
fn state_churn_is_not_progress() {
    let sb = Watch::new();
    sb.tick(0);
    sb.tick(25);
    sb.ok(&["phase", "start", "a1", "prepare"]);
    sb.finish_worker();
    sb.tick(26);
    assert_eq!(sb.watch()["metrics"]["worker_no_output"], 1);
    let other = Watch::new();
    other.tick(0);
    other.tick(25);
    other.ok(&[
        "hitl",
        "open",
        "--cell",
        "a1",
        "--kind",
        "placement",
        "--question",
        "where?",
    ]);
    other.finish_worker();
    other.tick(26);
    assert_eq!(other.watch()["metrics"]["worker_no_output"], 0);
    for run in [sb, other] {
        assert!(!run.states().contains(&"resumed".to_string()));
    }
}

#[test]
fn worker_handles_gate_and_asks() {
    let sb = Watch::new();
    sb.finish(&["b1"]);
    sb.tick(0);
    sb.tick(25);
    let prompt = sb.worker_text(0);
    assert!(prompt.contains("gate run g-b"), "{prompt}");
    assert!(prompt.contains("hitl open"), "{prompt}");
    sb.ok(&["gate", "run", "g-b"]);
    let question = "may alpha change its format?";
    sb.ok(&[
        "hitl",
        "open",
        "--group",
        "g-a",
        "--kind",
        "scope",
        "--question",
        question,
    ]);
    sb.finish_worker();
    assert_eq!(sb.tick(26)["state"], "waiting-human");
    assert_eq!(sb.receipts("beta-unit").len(), 1);
    let status = sb.ok(&["status"]);
    let asked = pluck(status["waiting"].as_array().unwrap(), "question");
    assert!(asked.as_array().unwrap().contains(&json!(question)));
}

#[test]
fn executor_failure_backs_off() {
    let sb = Watch::new();
    sb.tick(0);
    sb.tick(25);
    let limit = json!({"type": "error", "message": "You've hit your usage limit"}).to_string();
    let mut minute = 25;
    for wait in [10, 20, 40, 60, 60] {
        sb.finish_worker_with(&(limit.clone() + "\n"), 1);
        minute += 1;
        assert_eq!(sb.tick(minute)["state"], "executor-down");
        let retry_at = sb.watch()["executor"]["retry_at"].clone();
        assert_eq!(retry_at, json!(sb.iso(minute + wait)));
        assert_eq!(sb.tick(minute + wait - 1)["actions"], json!([]));
        minute += wait;
        sb.tick(minute);
    }
    assert_eq!(sb.workers().len(), 6);
    assert_eq!(sb.events("hitl").len(), 0);
    assert_eq!(sb.alerts().len(), 1);
    assert_eq!(sb.watch()["metrics"]["worker_no_output"], 0);
}

#[test]
fn auth_failure_is_not_retried() {
    let sb = Watch::new();
    sb.tick(0);
    sb.tick(25);
    let failed = json!({"type": "turn.failed", "error": {"message": "unexpected status 401"}});
    sb.finish_worker_with(&failed.to_string(), 1);
    sb.tick(26);
    assert_eq!(sb.tick(600)["state"], "executor-down");
    assert_eq!(sb.workers().len(), 1);
    sb.ok(&["watch", "resume", "--reason", "logged in again"]);
    sb.tick(601);
    sb.tick(625);
    assert_eq!(sb.workers().len(), 2);
}

#[test]
fn hung_worker_and_silent_turn() {
    let sb = Watch::new();
    sb.tick(0);
    sb.tick(25);
    let unit = sb.watch()["worker"]["unit"].clone();
    let out = sb.tick(46);
    let stop = json!({"type": "stop-worker", "unit": unit});
    assert!(out["actions"].as_array().unwrap().contains(&stop), "{out}");
    let stopped: Vec<Value> = sb
        .calls("systemctl")
        .iter()
        .filter(|call| call.contains(&"stop".to_string()))
        .map(|call| json!(call.last()))
        .collect();
    assert_eq!(stopped, [unit]);
    sb.tick(47);
    assert_eq!(sb.watch()["metrics"]["worker_no_output"], 1);
    let chat = Watch::new();
    chat.bind_open();
    chat.tick(0);
    assert_eq!(chat.tick(25)["state"], "turn-silent");
    chat.tick(50);
    assert_eq!(chat.alerts().len(), 1);
    assert!(chat.workers().is_empty());
}

#[test]
fn quiet_gate_is_not_killed() {
    let sb = Watch::new();
    sb.tick(0);
    sb.tick(25);
    let running = Sleeper::start();
    fs::create_dir_all(sb.inst.join("gates")).unwrap();
    Sandbox::write(
        &sb.inst.join("gates/g-b.status.json"),
        &json!({"schema_version": 2, "group": "g-b", "state": "pending", "runs": 1, "members": [],
                "checks": [], "started": sb.iso(25), "ended": null, "pid": running.pid()}),
    );
    let out = sb.tick(50);
    assert_eq!(out["state"], "waiting-live");
    assert_eq!(out["actions"], json!([]));
    assert_eq!(sb.hook(), None);
}

#[test]
fn registered_wait_silences_the_stop_hook() {
    let sb = Watch::new();
    let job = Sleeper::start();
    let (until, pid) = (sb.iso(60), job.pid().to_string());
    sb.ok(&[
        "watch", "wait", "--until", &until, "--pid", &pid, "--reason", "build",
    ]);
    sb.tick(0);
    assert_eq!(sb.tick(30)["state"], "waiting-live");
    assert_eq!(sb.hook(), None);
    assert_eq!(sb.tick(59)["state"], "waiting-live");
    assert_eq!(sb.tick(61)["state"], "unproven");
    assert!(sb.hook().is_some());
}

#[test]
fn phase_close_checks_the_attempt() {
    let sb = Watch::new();
    sb.ok(&["phase", "start", "a1", "prepare"]);
    let close = ["phase", "close", "a1", "prepare", "--attempt"];
    let refused = sb.no(&[&close[..], &["2"]].concat());
    assert_eq!(refused["refused"], "attempt-mismatch");
    sb.ok(&[&close[..], &["1"]].concat());
}

// -- Failures

#[test]
fn worker_without_a_harness_is_reported_once() {
    let sb = Watch::make(true, None, json!({}));
    sb.tick(0);
    let out = sb.tick(25);
    let error = out["errors"][0].as_str().unwrap();
    assert_eq!(error.split(':').next(), Some("start-worker"));
    assert_eq!(sb.tick(60)["state"], "executor-down");
    assert_eq!(sb.alerts().len(), 1);
    assert!(sb.workers().is_empty());
}

#[test]
fn worker_command_per_harness() {
    for (harness, expected) in [
        ("claude", "stream-json"),
        ("agy", "agy"),
        ("codex", "--json"),
    ] {
        let sb = Watch::with_worker(harness);
        sb.tick(0);
        sb.tick(25);
        let text = sb.worker_text(0);
        assert!(text.contains(expected), "{harness}: {text}");
        assert!(!text.contains("bypass"), "{harness}: {text}");
    }
}

#[test]
fn gap_and_completion() {
    let sb = Watch::new();
    sb.finish(&["a1", "a2", "b1"]);
    sb.ok(&["gate", "run", "g-a"]);
    sb.ok(&["gate", "run", "g-b"]);
    sb.ok(&["final", "run"]);
    sb.tick(0);
    assert_eq!(sb.watch()["state"], "complete");
    assert_eq!(sb.ok(&["watch", "tick"])["skipped"], "complete");
    let other = Watch::new();
    other.tick(0);
    other.tick(180);
    let last = other.ledger().pop().unwrap();
    assert_eq!(last["gap_seconds"], json!(10800.0));
}

// -- Small state

#[test]
fn the_nudge_ends_with_the_turn() {
    let sb = Watch::new();
    sb.bind_open();
    sb.tick(0);
    sb.say("assistant", "trying");
    sb.tick(25);
    assert!(!sb.watch()["nudge"].is_null());
    sb.turn("task_complete");
    sb.tick(50);
    assert_eq!(sb.watch()["nudge"], Value::Null);
}

#[test]
fn an_artifact_from_a_person_reopens_the_chat_rung_only() {
    let sb = Watch::new();
    sb.tick(0);
    sb.edit_watch(|state| {
        state["ladder"] = json!({"phase:a1/prepare": {"chat_failed": true, "noop": 1, "tries": 1,
                                                      "previous": null}});
    });
    sb.scratch("by-hand.txt", "1");
    sb.tick(1);
    let entry = sb.watch()["ladder"]["phase:a1/prepare"].clone();
    assert_eq!(
        (&entry["chat_failed"], &entry["noop"], &entry["tries"]),
        (&json!(false), &json!(1), &json!(1))
    );
}
