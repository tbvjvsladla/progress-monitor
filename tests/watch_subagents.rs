//! A chat that handed its work to a background subagent: the subagent counts as the chat
//! working while it lives, waits for a permission or was resumed, and no longer.

mod common;

use std::fs::OpenOptions;
use std::io::Write;

use common::chat::Delegating;
use common::watch::{Watch, SESSION};
use common::{s, Sleeper};
use serde_json::{json, Value};

const HARNESSES: [&str; 2] = ["claude", "codex"];

// -- Subagents

#[test]
fn replay_of_the_fifth_trial_starts_no_worker() {
    for harness in HARNESSES {
        let chat = Delegating::delegated(harness);
        let sb = &chat.sb;
        for minute in (10..40).step_by(5) {
            chat.works("kid1", minute);
            chat.tick(minute);
        }
        assert!(!chat.has_workers(), "{harness}");
        let state = sb.watch();
        assert_eq!(state["writer"]["kind"], "chat", "{harness}");
        assert_eq!(state["attempt"]["rung"], "chat", "{harness}");
        let entry = &state["ladder"]["phase:a1/prepare"];
        assert!(entry.is_object(), "{harness}");
        let dry = entry.get("chat_dry").and_then(Value::as_i64).unwrap_or(0);
        assert_eq!(dry, 0, "{harness}");
        sb.ok(&["phase", "start", "a1", "prepare"]);
        sb.ok(&["phase", "close", "a1", "prepare"]);
        sb.commit("alpha/by-subagent.txt", "done\n", "by subagent");
        chat.finishes("kid1", 41);
        chat.tick(42); // idle again with the subagent gone: not yet one tick
        if harness == "claude" {
            chat.assistant("tool_use"); // the notification opens the next turn
        } else {
            sb.turn("task_started");
        }
        sb.ok(&["phase", "start", "a1", "change"]);
        chat.tick(48);
        assert!(!chat.has_workers(), "{harness}");
        assert_eq!(sb.watch()["dry"], json!([]), "{harness}");
    }
}

#[test]
fn a_dead_subagent_does_not_hold_the_ladder() {
    for harness in HARNESSES {
        let chat = Delegating::delegated(harness);
        chat.tick(10);
        chat.tick(15);
        assert!(!chat.has_workers(), "{harness}");
        chat.ticks(20, 60);
        assert!(chat.has_workers(), "{harness}");
    }
}

#[test]
fn a_resumed_claude_agent_counts_again() {
    let chat = Delegating::delegated("claude");
    chat.finishes("kid1", 6);
    chat.tick(7);
    assert!(chat.tracked().is_empty());
    chat.works("kid1", 8);
    chat.tick(9);
    assert_eq!(chat.tracked(), ["kid1"]);
}

#[test]
fn a_very_long_end_notice_is_read() {
    let chat = Delegating::delegated("claude");
    let stamp = chat.at(6);
    let notice = format!(
        "<task-notification><task-id>kid1</task-id>{}<status>completed</status></task-notification>",
        "가나 ".repeat(400_000)
    );
    chat.line(json!({"type": "user", "timestamp": stamp, "message": {"content": notice}}));
    chat.assistant("end_turn");
    chat.tick(7);
    assert!(chat.tracked().is_empty());
}

#[test]
fn a_record_line_may_end_in_a_bare_carriage_return() {
    let sb = Watch::with_fields(json!({"tick_minutes": 5}));
    sb.bind();
    sb.tick(0);
    let started = json!({"type": "event_msg", "payload": {"type": "task_started"}});
    let mut record = OpenOptions::new().append(true).open(&sb.record).unwrap();
    writeln!(record, "{{\"a\": 1}}\r{started}").unwrap();
    let tick = sb.tick(5);
    assert_ne!(
        tick["state"], "resume-requested",
        "the turn is open: {tick}"
    );
}

#[test]
fn a_delegated_chat_is_briefed_and_nudged_through_its_queue() {
    for harness in HARNESSES {
        let chat = Delegating::delegated(harness);
        let mut seen = Vec::new();
        for minute in (10..80).step_by(5) {
            chat.works("kid1", minute);
            chat.tick(minute);
            if let Some(text) = chat.messages().pop() {
                if text.contains("산출물 없이 돌고 있다") && !seen.contains(&text) {
                    seen.push(text);
                }
            }
        }
        assert_eq!(seen.len(), 1, "{harness}: {seen:?}");
        assert_eq!(chat.sb.alerts().len(), 1, "{harness}");
        assert!(!chat.has_workers(), "{harness}");
    }
}

#[test]
fn the_stop_hook_waits_for_the_subagents() {
    let chat = Delegating::delegated("claude");
    assert_eq!(chat.stop_hook(), None);
    chat.finishes("kid1", 6);
    assert!(chat.stop_hook().is_some());
}

#[test]
fn a_subagents_hooks_are_not_the_chats() {
    let sb = Watch::new();
    sb.bind_open();
    sb.brief_every_ten();
    sb.tick(0);
    sb.tick(10);
    let child = sb.tmp.join("codex/sessions/rollout-kid1.jsonl");
    common::watch::append_line(
        &child,
        &json!({"type": "session_meta", "payload": {
            "id": "kid1", "session_id": SESSION, "parent_thread_id": SESSION}}),
    );
    let calls = [
        ("codex", json!({"transcript_path": s(&child)})),
        (
            "claude",
            json!({"agent_id": "kid1", "transcript_path": s(&child)}),
        ),
    ];
    for (harness, extra) in calls {
        let mut payload = extra.clone();
        payload["session_id"] = json!(SESSION);
        let (_, data) = sb.pm_stdin(
            &["post-tool-hook", "--harness", harness],
            &payload.to_string(),
        );
        assert_eq!(data, None, "{harness}");
        assert_eq!(sb.hook_with(SESSION, harness, extra), None, "{harness}");
    }
    let state = sb.watch();
    assert_eq!(state["bound"]["transcript"], json!(s(&sb.record)));
    assert_eq!(state["message"].get("injected"), Some(&Value::Null));
    assert!(!sb.inst.join("watch-hooks.json").exists());
}

// -- A dead watcher, permissions and windows opened again

#[test]
fn the_stop_hook_ages_a_subagent_no_tick_has_tracked() {
    for harness in HARNESSES {
        let chat = Delegating::delegated(harness); // and no tick ever again
        chat.at(10);
        assert_eq!(chat.stop_hook(), None, "{harness}");
        for minute in [30, 120] {
            chat.at(minute);
            assert!(chat.stop_hook().is_some(), "{harness} {minute}");
        }
    }
}

#[test]
fn a_subagent_waiting_for_permission_keeps_the_writer_and_tells_once() {
    for harness in HARNESSES {
        let chat = Delegating::waiting_on_a_tool(harness);
        chat.ticks(10, 62);
        chat.tool_returns("kid1", 66); // approved after an hour
        chat.tick(70);
        chat.tick(75);
        assert!(!chat.has_workers(), "{harness}");
        assert_eq!(chat.sb.alerts().len(), 1, "{harness}");
    }
}

#[test]
fn a_blocked_subagent_of_a_closed_or_ended_chat_does_not_count() {
    for case in ["closed", "ended"] {
        let chat = Delegating::waiting_on_a_tool("claude");
        if case == "closed" {
            chat.sb.edit_watch(|state| {
                state["bound"]["pid"] = json!(3999999);
                state["bound"]["pid_start"] = Value::Null;
            });
        } else {
            chat.finishes("kid1", 7);
        }
        chat.ticks(30, 80);
        assert!(chat.has_workers(), "{case}");
    }
}

#[test]
fn a_window_opened_again_drops_the_subagents_of_the_old_one() {
    for harness in HARNESSES {
        let chat = Delegating::waiting_on_a_tool(harness);
        chat.at(20);
        let child = chat.child_path("kid1");
        // the new Codex window has the old rollouts open as well: only their age tells
        let window = if harness == "codex" {
            Sleeper::holding(&[&chat.record, &child])
        } else {
            Sleeper::start()
        };
        chat.sb.close_window();
        chat.sb.bind_to(harness, SESSION, window.pid());
        let bound = chat.sb.watch();
        chat.sb
            .edit_watch(|state| state["bound"]["opened"] = Value::Null);
        chat.tick(60);
        assert_eq!(chat.tracked(), ["kid1"], "{harness}");
        chat.sb.edit_watch(|state| *state = bound);
        chat.tick(60);
        assert!(chat.tracked().is_empty(), "{harness}");
        chat.calls_tool("kid1", 61); // the agent was resumed in the new window
        chat.tick(90);
        assert_eq!(chat.tracked(), ["kid1"], "{harness}");
        assert_eq!(
            chat.sb.watch()["subagents"]["kid1"]["blocked"],
            true,
            "{harness}"
        );
    }
}

#[test]
fn a_dead_subagent_does_not_count_after_a_bind_without_a_process_number() {
    // the session was bound in its old window, or never
    for known in [true, false] {
        let chat = Delegating::waiting_on_a_tool("claude");
        if !known {
            chat.sb.edit_watch(|state| state["bound"] = Value::Null);
        }
        chat.at(30);
        let out =
            chat.ok_without_window(&["watch", "bind", "--harness", "claude", "--session", SESSION]);
        assert_eq!(out["bound"].get("pid"), Some(&Value::Null));
        chat.stop_hook_in_new_window();
        chat.ticks(35, 90);
        assert!(chat.has_workers(), "known: {known}");
    }
}

/// The session was resumed in a window that was open all along.
#[test]
fn a_dead_subagent_holds_an_older_window_only_for_the_phase_budget() {
    for harness in HARNESSES {
        let chat = Delegating::waiting_on_a_tool(harness);
        chat.ticks(10, 95);
        assert!(!chat.has_workers(), "{harness}");
        assert_eq!(chat.stop_hook(), None, "{harness}");
        chat.ticks(100, 180);
        assert!(chat.has_workers(), "{harness}");
    }
}

#[test]
fn a_reopened_window_reaches_a_worker() {
    let chat = Delegating::waiting_on_a_tool("claude");
    chat.tick(30);
    chat.at(31);
    chat.stop_hook_in_new_window();
    chat.ticks(35, 90);
    assert!(chat.has_workers());
}

#[test]
fn every_permission_wait_is_told() {
    let chat = Delegating::delegated("claude");
    for asked in [6, 60] {
        chat.calls_tool("kid1", asked);
        chat.ticks(asked + 4, asked + 44);
        chat.tool_returns("kid1", asked + 45);
        chat.tick(asked + 46);
    }
    let alerts = chat.sb.alerts();
    let told = alerts
        .iter()
        .filter(|call| call.join(" ").contains("권한 확인"));
    assert_eq!(told.count(), 2);
    assert!(!chat.has_workers());
}

#[test]
fn a_late_answer_to_a_replaced_briefing_is_recorded() {
    let chat = Delegating::new("claude");
    let sb = &chat.sb;
    sb.brief_every_ten();
    chat.tick(10);
    let first = sb.ok(&["watch", "listen", "--timeout-s", "0"]);
    chat.tick(20); // the next briefing replaces the one not answered yet
    chat.line(json!({"type": "user", "message": {"content": [
        {"type": "tool_result", "content": first["message"]}]}}));
    chat.assistant("end_turn");
    chat.tick(25);
    let ticks: Vec<Value> = sb
        .events("brief")
        .iter()
        .map(|e| e["tick"].clone())
        .collect();
    assert!(first["tick"].is_i64());
    assert!(ticks.contains(&first["tick"]), "{ticks:?}");
}

// -- The listener

#[test]
fn bind_reads_the_claude_session_id_from_the_environment() {
    let sb = Watch::new();
    let bind = ["watch", "bind", "--harness", "claude"];
    let error = sb.no_code(&bind, 2)["error"].to_string();
    assert!(error.contains("CLAUDE_CODE_SESSION_ID"), "{error}");
    sb.set_env("CLAUDE_CODE_SESSION_ID", "from-env");
    assert_eq!(sb.ok(&bind)["bound"]["session"], "from-env");
}

#[test]
fn the_listener_is_asked_for_first_and_missed_aloud() {
    let chat = Delegating::new("claude");
    let sb = &chat.sb;
    chat.tick(5);
    let text = chat.last_message();
    let second = text.lines().nth(1).unwrap();
    assert!(second.contains("`watch listen`을"), "{second}");
    assert_eq!(sb.warnings(), Vec::<String>::new());
    let taken = sb.ok(&["watch", "listen", "--timeout-s", "0"]);
    assert_eq!(taken["tick"], 2);
    assert_eq!(sb.watch()["message"]["status"], "handed");
    sb.edit_watch(|state| state["listener"] = Value::Null);
    let warnings = sb.warnings().join(" ");
    assert!(warnings.contains("watch listen"), "{warnings}");
    chat.line(json!({"type": "user", "message": {"content": "resume"}}));
    let claimed = sb.ok(&["watch", "claim", "2"]);
    assert!(claimed["listen"].as_str().unwrap().contains("watch listen"));
}

#[test]
fn an_unreadable_turn_releases_the_claim_without_artifacts() {
    let sb = Watch::new();
    let window = Sleeper::start();
    sb.bind_to("agy", SESSION, window.pid());
    sb.set_listener(window.pid());
    sb.tick(0);
    sb.tick(25);
    sb.claim_attempt();
    sb.scratch("w.txt", "1");
    sb.tick(35);
    sb.tick(50);
    assert!(!sb.watch()["writer"].is_null());
    sb.tick(56);
    assert_eq!(sb.watch()["writer"], Value::Null);
}
