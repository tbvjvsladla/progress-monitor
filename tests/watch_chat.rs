//! The watcher and the bound chat: briefings, resume messages, claims, and a chat that was
//! stopped or closed.

mod common;

use std::fs::{self, File};
use std::os::fd::AsRawFd;

use common::watch::{append_line, context, Watch, SESSION};
use common::{pluck, Sleeper};
use serde_json::{json, Value};

/// A briefing every ten minutes and a bound chat between turns, one tick in.
fn periodic() -> Watch {
    let sb = Watch::new();
    sb.brief_every_ten();
    sb.bind();
    sb.tick(0);
    sb
}

/// A bound chat between turns with these `watch` fields, one tick in.
fn idle_chat(fields: Value) -> Watch {
    let sb = Watch::with_fields(fields);
    sb.bind();
    sb.tick(0);
    sb
}

/// The chat takes the queued resume in a new turn and claims it.
fn claim(sb: &Watch) {
    sb.turn("task_started");
    sb.say("user", sb.queued().last().unwrap());
    sb.say("assistant", "claiming");
    sb.claim_attempt();
}

/// A Codex chat bound from inside its sandbox: no pid, and a pid namespace the watcher does
/// not share. The returned process is the window; it keeps the record open when `held`.
fn open_window(sb: &Watch, held: bool) -> Sleeper {
    sb.start_record(&["task_started", "task_complete"]);
    let window = if held {
        Sleeper::holding(&[&sb.record])
    } else {
        Sleeper::start()
    };
    sb.ok(&["watch", "bind", "--harness", "codex", "--session", SESSION]);
    sb.edit_watch(|state| {
        state["bound"]["pid"] = Value::Null;
        state["bound"]["pid_start"] = Value::Null;
        state["bound"]["pid_ns"] = json!("pid:[1]");
    });
    window
}

/// A bound Claude chat between turns with a listener, and a resume message in its outbox.
fn listening(sb: &Watch) -> Sleeper {
    let window = claude_window(sb);
    sb.set_listener(window.pid());
    sb.tick(0);
    sb.tick(25);
    assert!(sb.inst.join("watch-outbox.json").is_file());
    window
}

fn claude_window(sb: &Watch) -> Sleeper {
    let window = Sleeper::start();
    append_line(
        &sb.tmp
            .join("claude/projects/p")
            .join(format!("{SESSION}.jsonl")),
        &json!({"type": "assistant", "message": {"stop_reason": "end_turn"}}),
    );
    sb.bind_to("claude", SESSION, window.pid());
    window
}

fn listen(sb: &Watch) -> Value {
    sb.ok(&["watch", "listen", "--timeout-s", "0"])
}

// -- Chat

#[test]
fn periodic_briefing_is_delivered_only_by_a_reply() {
    let sb = periodic();
    for (count, minute) in [(1, 10), (2, 20), (3, 30)] {
        sb.tick(minute);
        assert_eq!(sb.calls("codex").len(), count);
        assert!(sb.last_text("codex").contains("변화 없음"));
        sb.answer_queued();
        sb.tick(minute + 1);
    }
    assert_eq!(sb.events("brief").len(), 3);
}

#[test]
fn queue_exit_zero_is_not_delivery() {
    let sb = idle_chat(json!({}));
    sb.tick(25);
    assert_eq!(sb.calls("codex")[0][1..4], ["queue", "--thread", SESSION]);
    sb.close_window();
    sb.tick(30);
    assert_eq!(sb.watch()["message"]["status"], "queued");
    assert_eq!(sb.events("brief"), Vec::<Value>::new());
    sb.tick(46);
    assert_eq!((sb.calls("codex").len(), sb.workers().len()), (1, 1));
}

#[test]
fn closed_window_is_not_queued() {
    let sb = idle_chat(json!({}));
    sb.close_window();
    sb.tick(25);
    assert_eq!((sb.calls("codex").len(), sb.workers().len()), (0, 1));
}

#[test]
fn user_interrupt_is_respected() {
    let sb = Watch::new();
    sb.bind_open();
    sb.turn("turn_aborted");
    sb.tick(0);
    assert_eq!(sb.tick(25)["state"], "user-stopped");
    sb.tick(90);
    assert!(sb.workers().is_empty() && sb.calls("codex").is_empty());
    assert_eq!(sb.alerts().len(), 1);
}

#[test]
fn closed_mid_turn_resumes() {
    let sb = Watch::new();
    sb.bind_open();
    sb.tick(0);
    sb.close_window();
    sb.tick(25);
    sb.tick(26);
    assert_eq!(sb.workers().len(), 1);
}

#[test]
fn watch_pause_stops_only_the_resume() {
    let sb = Watch::new();
    sb.ok(&["watch", "pause", "--reason", "hands off"]);
    sb.tick(0);
    assert_eq!(sb.tick(25)["state"], "user-stopped");
    assert!(sb.workers().is_empty());
}

#[test]
fn single_writer() {
    let sb = periodic();
    {
        let held = File::options()
            .create(true)
            .append(true)
            .read(true)
            .open(sb.inst.join("watch.lock"))
            .unwrap();
        assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);
        assert_eq!(sb.ok(&["watch", "tick"])["skipped"], "lock-busy");
        // a child another test forks just now may still have a copy of the descriptor
        assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_UN) }, 0);
    }
    sb.tick(25);
    let asked = sb.attempt_tick();
    assert!(sb
        .last_text("codex")
        .contains(&format!("watch claim {asked}")));
    let later = (asked.parse::<i64>().unwrap() + 7).to_string();
    assert_eq!(
        sb.no(&["watch", "claim", &later])["refused"],
        "claim-expired"
    );
    sb.answer_queued();
    sb.tick(36);
    assert_eq!(sb.workers().len(), 1);
    assert_eq!(
        sb.no(&["watch", "claim", &asked])["refused"],
        "worker-running"
    );
    assert_eq!(sb.hook_with(SESSION, "codex", json!({})), None);
    sb.answer_queued();
    sb.tick(46);
    assert_eq!(sb.workers().len(), 1);
    let text = sb.last_text("codex");
    assert!(text.contains("작업자가 도는 중"), "{text}");
    assert!(!text.contains("이어 간다"), "{text}");
}

#[test]
fn claim_holds_the_campaign_until_the_turn_ends() {
    let sb = idle_chat(json!({}));
    sb.tick(25);
    let asked = sb.attempt_tick();
    claim(&sb);
    sb.tick(50);
    assert!(sb.workers().is_empty());
    sb.turn("task_complete");
    sb.tick(51);
    assert_eq!(sb.watch()["writer"], Value::Null);
    assert_eq!(sb.workers().len(), 1);
    assert_eq!(
        sb.no(&["watch", "claim", &asked])["refused"],
        "worker-running"
    );
}

#[test]
fn expired_claim_is_refused() {
    let sb = idle_chat(json!({}));
    sb.tick(25);
    let asked = sb.attempt_tick();
    sb.at(50);
    assert_eq!(
        sb.no(&["watch", "claim", &asked])["refused"],
        "claim-expired"
    );
}

#[test]
fn long_turn_gets_the_briefing_from_the_post_tool_hook() {
    let sb = Watch::new();
    sb.brief_every_ten();
    sb.bind_open();
    sb.tick(0);
    sb.say("assistant", "working");
    sb.tick(11);
    let (code, data) = sb.post_tool();
    assert_eq!(code, 0);
    let text = context(&data);
    assert!(text.contains("progress-monitor 점검 #2"), "{text}");
    assert_eq!(sb.post_tool(), (0, None));
    assert!(sb.calls("codex").is_empty());
    sb.say("developer", &text);
    sb.say("assistant", "brief");
    sb.tick(12);
    assert_eq!(pluck(&sb.events("brief"), "channel"), json!(["hook"]));
}

#[test]
fn listen_prints_the_message_for_a_claude_session() {
    let sb = Watch::new();
    let window = claude_window(&sb);
    assert_eq!(listen(&sb)["ended"], "timeout");
    sb.set_listener(window.pid());
    sb.tick(0);
    sb.tick(25);
    let out = listen(&sb);
    assert!(out["message"].as_str().unwrap().contains("watch listen"));
    assert!(sb.workers().is_empty());
}

#[test]
fn worker_session_not_bound() {
    let sb = Watch::new();
    sb.bind();
    sb.set_env("PM_WORKER", "1");
    assert_eq!(sb.hook_with("worker-session", "codex", json!({})), None);
    assert_eq!(sb.monitor()["session"], SESSION);
    let fresh = Watch::new();
    fresh.set_env("PM_WORKER", "1");
    fresh.hook_with("worker-session", "codex", json!({}));
    assert_eq!(fresh.monitor().get("session"), Some(&Value::Null));
}

// -- A chat the person stopped

#[test]
fn interrupted_chat_gets_reports_only_and_stays_stopped() {
    let sb = Watch::new();
    sb.brief_every_ten();
    sb.bind_open();
    sb.tick(0);
    sb.turn("turn_aborted");
    assert_eq!(sb.tick(10)["state"], "user-stopped");
    let text = sb.last_text("codex");
    assert!(text.contains("현황만 보고"), "{text}");
    for word in ["계속한다", "watch claim", "이어 간다"] {
        assert!(!text.contains(word), "{word}: {text}");
    }
    sb.answer_queued();
    assert_eq!(sb.hook_with(SESSION, "codex", json!({})), None);
    for minute in [15, 40, 70] {
        assert_eq!(sb.tick(minute)["state"], "user-stopped");
    }
    assert_eq!((sb.workers().len(), sb.alerts().len()), (0, 1));
    sb.turn("task_started");
    sb.say("user", "<environment_context>cwd</environment_context>");
    assert_eq!(sb.tick(71)["state"], "user-stopped");
    sb.say("user", "go on please");
    sb.turn("task_complete");
    assert_ne!(sb.tick(72)["state"], "user-stopped");
}

#[test]
fn watch_resume_lifts_an_interrupt() {
    let sb = Watch::new();
    sb.bind_open();
    sb.turn("turn_aborted");
    sb.tick(0);
    sb.ok(&["watch", "resume", "--reason", "carry on"]);
    sb.tick(1);
    assert_ne!(sb.tick(30)["state"], "user-stopped");
}

#[test]
fn watch_pause_refuses_claim_and_holds_the_stop_hook() {
    let sb = periodic();
    sb.tick(25);
    let asked = sb.attempt_tick();
    sb.ok(&["watch", "pause", "--reason", "stop"]);
    assert_eq!(
        sb.no(&["watch", "claim", &asked])["refused"],
        "watch-paused"
    );
    assert_eq!(sb.hook_with(SESSION, "codex", json!({})), None);
    sb.answer_queued();
    sb.tick(40);
    let text = sb.last_text("codex");
    assert!(!text.contains("계속한다"), "{text}");
    assert!(text.contains("현황만 보고"), "{text}");
}

// -- Messages

#[test]
fn a_dropped_message_leaves_no_outbox() {
    let sb = Watch::new();
    let window = listening(&sb);
    drop(window);
    sb.tick(26);
    assert_eq!(listen(&sb).get("message"), None);
}

#[test]
fn bind_and_pause_remove_the_outbox() {
    let commands: [&[&str]; 3] = [
        &["watch", "pause", "--reason", "x"],
        &["pause", "--reason", "x"],
        &[
            "watch",
            "bind",
            "--harness",
            "claude",
            "--session",
            SESSION,
            "--pid",
            "1",
        ],
    ];
    for command in commands {
        let sb = Watch::new();
        let _window = listening(&sb);
        sb.ok(command);
        assert!(!sb.inst.join("watch-outbox.json").exists(), "{command:?}");
    }
}

#[test]
fn listen_prints_only_the_current_message() {
    let sb = Watch::new();
    let _window = listening(&sb);
    sb.edit_watch(|state| state["message"] = Value::Null);
    assert_eq!(listen(&sb).get("message"), None);
}

#[test]
fn failed_queue_keeps_the_briefing() {
    let sb = periodic();
    sb.script("codex", "exit 1\n");
    let before = sb.watch()["brief_at"].clone();
    sb.tick(10);
    assert_eq!(sb.watch()["brief_at"], before);
    assert_eq!(sb.watch()["message"], Value::Null);
    sb.script("codex", "");
    sb.tick(11);
    assert_eq!(sb.watch()["message"]["status"], "queued");
}

#[test]
fn failed_notification_is_retried_and_shown() {
    let sb = Watch::new();
    sb.bind_open();
    sb.tick(0);
    sb.script("powershell.exe", "exit 1\n");
    sb.tick(25);
    let status = sb.ok(&["status"]);
    assert_eq!(status["watch"]["notices"].as_array().unwrap().len(), 1);
    sb.script("powershell.exe", "");
    sb.tick(26);
    assert_eq!(sb.watch()["notices"], json!([]));
    assert_eq!(sb.calls("powershell.exe").len(), 2);
}

// -- One writer

#[test]
fn a_claim_blocks_workers_when_the_turn_cannot_be_read() {
    let sb = Watch::new();
    let window = Sleeper::start();
    sb.bind_to("agy", SESSION, window.pid());
    sb.set_listener(window.pid());
    sb.tick(0);
    sb.tick(25);
    sb.claim_attempt();
    sb.tick(30);
    sb.tick(44); // inside stall_minutes of the claim: it still holds
    assert!(sb.workers().is_empty());
}

#[test]
fn an_open_turn_blocks_every_resume() {
    let sb = Watch::new();
    sb.bind_open();
    sb.tick(0);
    for minute in [25, 50] {
        sb.say("assistant", &format!("still at it {minute}"));
        assert_eq!(sb.tick(minute)["state"], "stalled");
    }
    assert!(sb.workers().is_empty());
    let state = sb.watch();
    assert_eq!(
        (&state["attempt"], &state["message"]),
        (&Value::Null, &Value::Null)
    );
}

#[test]
fn live_chat_without_artifacts_is_nudged_once_then_reported() {
    let sb = Watch::new();
    sb.bind_open();
    sb.tick(0);
    let mut nudges = Vec::new();
    for minute in [25, 30, 50, 60] {
        sb.say("assistant", &format!("trying again {minute}"));
        sb.tick(minute);
        let (_, data) = sb.post_tool();
        if data.is_some() && context(&data).contains("watch wait") {
            nudges.push(minute);
        }
    }
    assert_eq!(nudges, [25]);
    assert_eq!(sb.alerts().len(), 1);
}

#[test]
fn the_briefing_beside_a_new_worker_is_report_only() {
    let sb = periodic();
    sb.edit_watch(|state| {
        state["ladder"] = json!({"phase:a1/prepare": {"chat_failed": true, "noop": 0, "tries": 0,
                                                      "previous": null}});
    });
    sb.tick(25);
    assert_eq!(sb.workers().len(), 1);
    let text = sb.queued().pop().unwrap();
    assert!(text.contains("작업자가 도는 중"), "{text}");
    assert!(!text.contains("계속한다"), "{text}");
    assert!(!text.contains("watch claim"), "{text}");
}

#[test]
fn a_queued_briefing_never_starts_work() {
    let sb = periodic();
    sb.tick(10);
    let text = sb.queued().pop().unwrap();
    assert!(!text.contains("계속한다"), "{text}");
    assert!(text.contains("일을 시작하지 않는다"), "{text}");
}

// -- The Codex window

#[test]
fn a_sandbox_bound_window_is_judged_by_its_open_record() {
    let sb = Watch::new();
    let window = open_window(&sb, true);
    sb.tick(0);
    sb.tick(25);
    assert_eq!((sb.queued().len(), sb.workers().len()), (1, 0));
    drop(window);
    sb.tick(50);
    sb.tick(90);
    assert_eq!((sb.queued().len(), sb.workers().len()), (1, 1));
}

#[test]
fn a_closed_window_with_an_open_turn_is_not_stuck() {
    let sb = Watch::new();
    let window = open_window(&sb, true);
    sb.turn("task_started");
    drop(window);
    sb.tick(0);
    for minute in [25, 50] {
        assert_ne!(sb.tick(minute)["state"], "turn-silent");
    }
    assert_eq!(sb.workers().len(), 1);
}

#[test]
fn another_record_held_open_is_not_this_window() {
    let sb = Watch::new();
    let _window = open_window(&sb, false);
    let other = sb.record.with_file_name("rollout-other.jsonl");
    fs::write(&other, "").unwrap();
    let _worker = Sleeper::holding(&[&other]);
    sb.tick(0);
    sb.tick(25);
    assert_eq!((sb.queued().len(), sb.workers().len()), (0, 1));
}

// -- An idle chat

#[test]
fn an_idle_chat_is_woken_after_one_tick_and_told_to_go_on() {
    let sb = idle_chat(json!({"tick_minutes": 5}));
    assert_eq!(sb.tick(5)["state"], "resume-requested");
    let text = sb.queued().pop().unwrap();
    assert!(text.contains("actionable이 비거나"), "{text}");
    assert!(text.contains("watch wait"), "{text}");
}

#[test]
fn a_short_conversation_is_left_alone() {
    let sb = idle_chat(json!({"tick_minutes": 5}));
    for minute in [4, 9, 14] {
        sb.turn("task_started");
        sb.say("user", &format!("question {minute}"));
        sb.say("assistant", "answer");
        sb.turn("task_complete");
        sb.tick(minute + 1);
    }
    assert!(sb.queued().is_empty() && sb.workers().is_empty());
}

#[test]
fn an_open_claimed_turn_is_not_a_failed_chat() {
    let sb = idle_chat(json!({"tick_minutes": 5}));
    sb.tick(5);
    claim(&sb);
    for minute in (10..60).step_by(5) {
        sb.say("assistant", &format!("working {minute}"));
        sb.tick(minute);
    }
    assert!(sb.workers().is_empty());
    assert_eq!(
        sb.watch()["ladder"]["phase:a1/prepare"]["chat_failed"],
        false
    );
    assert!(sb.states().contains(&"stalled".to_string()));
}

#[test]
fn empty_chat_resumes_climb_to_the_worker_and_the_person() {
    let sb = idle_chat(json!({"tick_minutes": 5}));
    let (mut minute, mut started) = (0, None);
    for _ in 0..30 {
        minute += 5;
        let seen = sb.queued().len();
        sb.tick(minute);
        if sb.queued().len() > seen {
            sb.answer_queued();
        }
        if !sb.watch()["worker"].is_null() {
            started.get_or_insert(minute);
            sb.finish_worker();
        }
        if !sb.events("hitl").is_empty() {
            break;
        }
    }
    assert_eq!(pluck(&sb.events("hitl"), "kind"), json!(["hang"]));
    // one each, then the next item
    assert_eq!((sb.queued().len(), sb.workers().len()), (2, 2));
    // the answered, empty resume failed at the next tick
    assert!(started.unwrap() <= 15, "{started:?}");
    assert!(minute <= 40, "{minute}");
}

#[test]
fn a_message_still_queued_is_waited_for_before_a_worker() {
    let sb = Watch::with_fields(json!({"tick_minutes": 15}));
    sb.brief_every_ten();
    sb.bind();
    sb.tick(0);
    sb.tick(10);
    assert_eq!(sb.tick(15)["state"], "stalled");
    assert!(sb.workers().is_empty());
    sb.tick(45);
    assert_eq!(sb.workers().len(), 1);
}

#[test]
fn waiting_human_and_executor_down_stay_first() {
    let sb = Watch::with_fields(json!({"tick_minutes": 5}));
    sb.tick(0);
    sb.tick(5);
    let limit = json!({"type": "error", "message": "You've hit your usage limit"});
    sb.finish_worker_with(&limit.to_string(), 1);
    for minute in [6, 12] {
        assert_eq!(sb.tick(minute)["state"], "executor-down");
    }
}

#[test]
fn many_items_idle_at_most_two_ticks_each() {
    let sb = Watch::with_fields(json!({"tick_minutes": 5}));
    sb.tick(0);
    let (mut ended, mut minute, mut waits) = (0, 0, Vec::new());
    for _ in 0..80 {
        minute += 5;
        sb.tick(minute);
        let worker = sb.watch()["worker"].clone();
        if worker.is_null() {
            continue;
        }
        waits.push(minute - ended);
        let item = worker["identity"].as_str().unwrap();
        let Some(target) = item.strip_prefix("phase:").filter(|_| waits.len() < 6) else {
            break;
        };
        let (cell, phase) = target.split_once('/').unwrap();
        sb.ok(&["phase", "start", cell, phase]);
        sb.ok(&["phase", "close", cell, phase]);
        ended = minute + 1;
        sb.at(ended);
        sb.finish_worker();
    }
    assert_eq!(waits.len(), 5, "{waits:?}"); // two cells of two phases, then their gate
    assert!(waits.iter().all(|wait| *wait <= 10), "{waits:?}");
}

#[test]
fn replay_of_the_real_trial() {
    let sb = Watch::with_fields(json!({"tick_minutes": 1, "stall_minutes": 2}));
    let window = open_window(&sb, true);
    sb.tick(0);
    sb.tick(1);
    claim(&sb);
    sb.scratch("one.txt", "1");
    assert_eq!(sb.tick(2)["state"], "resumed");
    sb.turn("task_complete"); // the chat did one cell and stopped
    sb.tick(3);
    sb.tick(4);
    let messages = sb.queued();
    assert_eq!(messages.len(), 2);
    assert!(messages[1].contains("watch claim"), "{}", messages[1]);
    drop(window);
    for minute in [5, 7, 9] {
        sb.tick(minute);
    }
    assert_eq!(sb.queued().len(), 2); // nothing more is sent to the closed window
    assert!(!sb.workers().is_empty());
}
