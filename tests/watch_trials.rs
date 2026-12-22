//! Whole runs of a chat under the watcher: chats that deliver little, wait, or only restate
//! the status, and what the messages and the Stop hook tell them.

mod common;

use std::collections::BTreeSet;

use common::chat::{deliver_phase, scribble, ChatAgent};
use common::watch::{Watch, SESSION};
use common::{pluck, Sandbox};
use serde_json::{json, Value};

fn plan_ref(sb: &Watch) -> String {
    let decl = Sandbox::read(&sb.inst.join("campaign.json"));
    decl["plan_ref"].as_str().unwrap().to_string()
}

fn stop_hook(sb: &Watch) -> Option<Value> {
    sb.hook_with(SESSION, "codex", json!({}))
}

// -- Chats without strong progress

#[test]
fn weak_only_chat_is_capped_over_twelve_hours() {
    let mut agent = ChatAgent::new(scribble, |sb| scribble(sb, sb.minute() as usize));
    agent.steps(144);
    let a1 = "phase:a1/prepare";
    assert_eq!(agent.claims, [a1, a1, a1, "phase:a2/prepare"]);
    assert_eq!(agent.sb.queued().len(), 4);
    let hitls = agent.sb.events("hitl");
    assert_eq!(pluck(&hitls, "kind"), json!(["hang", "hang", "hang"]));
    assert_eq!(agent.sb.workers().len(), 9);
}

#[test]
fn a_chat_that_keeps_committing_is_never_penalised() {
    let commit = |sb: &Watch, n: usize| {
        let name = format!("step-{n}.txt");
        sb.commit(&format!("alpha/{name}"), "done\n", &name);
    };
    let mut agent = ChatAgent::new(commit, |_| {});
    agent.steps(144);
    let state = agent.sb.watch();
    assert!(agent.claims.len() >= 40, "{}", agent.claims.len());
    assert!(agent.sb.workers().is_empty());
    assert_eq!(state["dry"], json!([]));
    assert_eq!(agent.sb.events("hitl"), Vec::<Value>::new());
    for (item, entry) in state["ladder"].as_object().unwrap() {
        let dry = entry.get("chat_dry").and_then(Value::as_i64).unwrap_or(0);
        assert_eq!(dry, 0, "{item}");
    }
}

#[test]
fn two_dry_items_send_later_ones_to_workers_until_a_person_delivers() {
    let sb = Watch::with_fields(json!({"tick_minutes": 5}));
    sb.bind();
    sb.tick(0);
    sb.edit_watch(|state| state["dry"] = json!(["phase:x/prepare", "phase:y/prepare"]));
    sb.tick(5);
    assert_eq!(sb.workers().len(), 1);
    assert!(!sb.queued().iter().any(|text| text.contains("watch claim")));
    sb.finish_worker();
    sb.tick(6);
    sb.commit("alpha/by-hand.txt", "done\n", "by hand");
    sb.tick(7);
    assert_eq!(sb.watch()["dry"], json!([]));
}

/// A chat that registers a half-hour wait on this process each time it claims.
fn waiting_chat(hours: usize) -> ChatAgent<'static> {
    let wait = |sb: &Watch, _| {
        let (pid, until) = (std::process::id().to_string(), sb.iso(sb.minute() + 30));
        sb.ok(&[
            "watch", "wait", "--pid", &pid, "--reason", "training", "--until", &until,
        ]);
    };
    let mut agent = ChatAgent::new(wait, |_| {});
    agent.steps(hours * 12);
    agent
}

#[test]
fn a_turn_that_ends_on_a_registered_wait_is_not_dry() {
    let agent = waiting_chat(1);
    assert!(!agent.claims.is_empty());
    assert_eq!(agent.sb.watch()["dry"], json!([]));
    assert!(agent.sb.workers().is_empty());
}

#[test]
fn endless_waits_without_strong_progress_still_reach_a_worker() {
    let agent = waiting_chat(12);
    assert!(agent.claims.len() <= 12, "{}", agent.claims.len());
    assert!(!agent.sb.workers().is_empty());
}

/// A chat that claims and only restates status: two items try it, the third goes to a worker.
#[test]
fn replay_of_the_second_trial() {
    let mut agent = ChatAgent::new(|_, _| {}, deliver_phase);
    assert!(stop_hook(&agent.sb).is_some());
    assert!(stop_hook(&agent.sb).is_some());
    assert_eq!(stop_hook(&agent.sb), None);
    assert!(agent.sb.alerts().is_empty());
    agent.steps(12);
    // two items ended dry, later ones skip the chat
    assert_eq!(agent.claims.len(), 2);
    assert_eq!(agent.claims.iter().collect::<BTreeSet<_>>().len(), 2);
    assert!(agent.sb.workers().len() >= 3);
}

// -- The approved work in every message

#[test]
fn messages_name_the_approved_plan_and_keep_the_mark_first() {
    let sb = Watch::with_fields(json!({"tick_minutes": 5}));
    sb.bind();
    sb.tick(0);
    sb.tick(5);
    let text = sb.queued().pop().unwrap();
    let first = text.lines().next().unwrap();
    assert!(first.starts_with("[progress-monitor 점검 #2] "), "{first}");
    for part in [
        plan_ref(&sb).as_str(),
        "camp",
        "승인한 계획",
        "남은 일",
        "넓히거나 새로 승인하지 않는다",
    ] {
        assert!(first.contains(part), "{part}: {first}");
    }
}

#[test]
fn stop_hook_and_worker_prompt_say_the_same() {
    let sb = Watch::new();
    let words = format!("승인한 계획({})의 남은 일", plan_ref(&sb));
    let text = sb.hook().expect("a block").to_string();
    assert!(text.contains(&words), "{text}");
    sb.tick(0);
    sb.tick(25);
    let prompt = sb.worker_text(0);
    assert!(prompt.contains(&words), "{prompt}");
}

#[test]
fn running_and_failed_phases_say_to_do_the_work_first() {
    let sb = Watch::new();
    sb.ok(&["phase", "start", "a1", "prepare"]);
    let item = sb.ok(&["status"])["actionable"][0].clone();
    assert_eq!(item["kind"], "phase-running");
    let words = "cell.md의 일을 실제로 수행해";
    assert!(item["text"].as_str().unwrap().contains(words), "{item}");
    let text = sb.hook().expect("a block").to_string();
    assert!(text.contains(words), "{text}");
    sb.tick(0);
    sb.tick(25);
    let prompt = sb.worker_text(0);
    assert!(prompt.contains("커밋한 뒤 닫는다"), "{prompt}");
    assert!(
        prompt.contains("`phase close`부터 부르지 않는다"),
        "{prompt}"
    );
}

// -- The Stop hook beside a watcher

/// How many times the Stop hook holds the chat before it lets go, ten at most.
fn releases_after(sb: &Watch) -> usize {
    (0..10).find(|_| stop_hook(sb).is_none()).unwrap_or(10)
}

fn watched_chat(fields: Value) -> Watch {
    let sb = Watch::with_fields(fields);
    sb.bind();
    sb.tick(0);
    sb
}

#[test]
fn a_live_watcher_takes_over_after_two_blocks_without_an_alert() {
    let sb = watched_chat(json!({}));
    assert_eq!((releases_after(&sb), sb.alerts().len()), (2, 0));
}

#[test]
fn without_a_live_watcher_the_cap_and_the_alert_stay() {
    let sb = watched_chat(json!({"tick_minutes": 5}));
    sb.at(30);
    assert_eq!((releases_after(&sb), sb.alerts().len()), (6, 1));
}

#[test]
fn an_unusable_executor_is_not_a_live_watcher() {
    let sb = watched_chat(json!({}));
    sb.edit_watch(|state| {
        state["executor"] = json!({"kind": "auth", "failures": 1, "retry_at": null,
                                   "detail": "401"});
    });
    let before = sb.alerts().len();
    assert_eq!((releases_after(&sb), sb.alerts().len() - before), (6, 1));
}
