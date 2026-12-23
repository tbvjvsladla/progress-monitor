//! The background workers: launching and stopping them, what they may do, how their failures
//! are read, and processes in other pid namespaces.

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::Duration;

use common::watch::{action_types, Watch};
use common::{pluck, quoted, s, Sandbox, PM};
use serde_json::{json, Value};

/// A watched campaign with a stalled item and its running worker.
fn stalled(sb: &Watch) {
    sb.tick(0);
    sb.tick(25);
}

fn canonical(path: &Path) -> String {
    s(&fs::canonicalize(path).unwrap())
}

/// The words of a command quoted for a POSIX shell.
fn shell_words(line: &str) -> Vec<String> {
    let done = Command::new("sh")
        .args([
            "-c",
            "eval \"set -- $1\"; printf '%s\\0' \"$@\"",
            "sh",
            line,
        ])
        .output()
        .unwrap();
    assert!(done.status.success(), "{line}");
    String::from_utf8(done.stdout)
        .unwrap()
        .split_terminator('\0')
        .map(String::from)
        .collect()
}

/// The command line of the last worker launched.
fn last_command(sb: &Watch) -> Vec<String> {
    let call = sb.workers().pop().expect("a worker");
    let script = &call[call.len() - 3];
    let command = script
        .strip_suffix(" </dev/null >\"$0\" 2>&1; echo $? >\"$1\"")
        .unwrap_or_else(|| panic!("the worker's log and exit code: {script}"));
    shell_words(command)
}

// -- Worker control

#[test]
fn pause_during_the_launch_stops_the_new_worker() {
    for command in ["watch pause", "pause"] {
        let sb = Watch::new();
        sb.tick(0);
        sb.script(
            "systemd-run",
            &format!(
                "{} --campaigns {} {command} --reason x >/dev/null || exit 1\n",
                quoted(PM),
                quoted(&s(&sb.base))
            ),
        );
        sb.tick(25);
        assert_eq!(sb.unit(&sb.worker_unit(0)), "inactive", "{command}");
        assert_eq!(sb.watch()["worker"], Value::Null, "{command}");
    }
}

/// Waits for the real limit of a call to an outside program, 20 seconds.
#[test]
fn a_hanging_queue_does_not_lose_the_worker() {
    let sb = Watch::new();
    sb.brief_every_ten();
    sb.bind();
    sb.tick(0);
    sb.tick(25);
    sb.answer_queued();
    sb.script("codex", "exec sleep 60\n");
    let out = sb.tick(46);
    let errors = out["errors"].to_string();
    assert!(errors.contains("TimeoutExpired"), "{out}");
    assert!(sb.ledger().last().unwrap().get("errors").is_some());
    assert_eq!(sb.watch()["message"], Value::Null);
    assert_eq!(sb.watch()["worker"]["unit"], json!(sb.worker_unit(0)));
    sb.script("codex", "");
    sb.tick(47);
    sb.tick(48);
    assert_eq!(sb.workers().len(), 1);
}

/// Waits for the real limit of a call to an outside program, 20 seconds.
#[test]
fn a_launch_that_times_out_is_asked_about_not_repeated() {
    let sb = Watch::new();
    sb.tick(0);
    sb.script("systemd-run", "exec sleep 60\n");
    sb.tick(25);
    assert_eq!(sb.watch()["worker"]["intent"], true);
    sb.tick(26);
    assert_eq!(sb.workers().len(), 1);
    assert_eq!(sb.watch()["worker"]["intent"], false);
}

#[test]
fn a_worker_that_cannot_be_stopped_keeps_the_campaign() {
    let sb = Watch::new();
    stalled(&sb);
    let unit = sb.watch()["worker"]["unit"].clone();
    sb.script(
        "systemctl",
        "if [ \"$verb\" = stop ]; then printf active >\"$FAKE_DIR/unit-$last\"; exit 1; fi\n",
    );
    for minute in [50, 75, 100] {
        sb.tick(minute);
    }
    assert_eq!(sb.watch()["worker"]["unit"], unit);
    assert_eq!((sb.workers().len(), sb.alerts().len()), (1, 1));
    assert_eq!(sb.no(&["watch", "claim", "1"])["refused"], "worker-running");
    sb.script("systemctl", "");
    sb.tick(101);
    sb.tick(102);
    assert_ne!(sb.watch()["worker"]["unit"], unit);
}

#[test]
fn weak_only_workers_are_handed_over() {
    let sb = Watch::new();
    sb.tick(0);
    for count in 1..=150 {
        sb.tick(5 * count);
        if !sb.watch()["worker"].is_null() {
            sb.scratch("scratch.tmp", &"x".repeat(count as usize));
            sb.finish_worker();
        }
        if !sb.events("hitl").is_empty() {
            break;
        }
    }
    let hitls = sb.events("hitl");
    assert_eq!(pluck(&hitls, "kind"), json!(["hang"]));
    assert_eq!(pluck(&hitls, "cell"), json!(["a1"]));
    assert_eq!(sb.workers().len(), 3);
}

#[test]
fn each_attempt_gets_its_own_budget_window() {
    // long enough that only the budget clock can call it stalled
    let sb = Watch::with_fields(json!({"tick_minutes": 200}));
    sb.tick(0);
    let mut starts = Vec::new();
    for count in 1..=60 {
        sb.scratch("scratch.tmp", &"x".repeat(count as usize));
        sb.tick(5 * count);
        if !sb.watch()["worker"].is_null() {
            starts.push(5 * count);
            sb.finish_worker();
        }
    }
    assert!(starts[1] - starts[0] >= 90, "{starts:?}");
}

#[test]
fn output_does_not_extend_the_phase_budget() {
    let sb = Watch::new();
    sb.edit_decl(|d| d["budgets"]["phase_minutes"] = json!(30));
    stalled(&sb);
    let worker = sb.watch()["worker"].clone();
    let log = sb.inst.join(worker["log"].as_str().unwrap());
    let mut out = Value::Null;
    for (count, minute) in [(1, 35), (2, 45), (3, 55)] {
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(&log, "line\n".repeat(count)).unwrap();
        out = sb.tick(minute);
    }
    let stop = json!({"type": "stop-worker", "unit": worker["unit"]});
    assert!(out["actions"].as_array().unwrap().contains(&stop), "{out}");
}

#[test]
fn sleep_gap_counts_for_no_clock() {
    let sb = Watch::new();
    stalled(&sb);
    let out = sb.tick(400);
    assert!(!action_types(&out).contains(&"stop-worker".to_string()));
    let state = sb.watch();
    assert_eq!(state["worker"]["active_s"], json!(0.0));
    assert_eq!(state["metrics"]["idle_seconds"], json!(1500.0));
}

#[test]
fn worker_handles_gate_and_asks_for_real() {
    let sb = Watch::new();
    sb.finish(&["b1"]);
    sb.tick(0);
    // the worker runs the command of its prompt, then asks with the executor named there
    sb.script(
        "codex",
        r#"field() { printf '%s\n' "$last" | sed -n "s/^- $1: //p"; }
eval "$(field 명령)" || exit 1
eval "$(field 실행기) hitl open --group g-a --kind scope --question 'may alpha change its format?'" || exit 1
"#,
    );
    sb.script(
        "systemd-run",
        r#"while [ "$1" != /bin/sh ]; do
    case $1 in
    --setenv=*) export "${1#--setenv=}" ;;
    --working-directory=*) cd "${1#--working-directory=}" || exit 1 ;;
    esac
    shift
done
"$@" || exit 1
printf inactive >"$FAKE_DIR/unit-$unit"
"#,
    );
    sb.tick(25);
    let code = fs::read_to_string(sb.inst.join("logs/worker-2.exit")).unwrap();
    let log = fs::read_to_string(sb.inst.join("logs/worker-2.log")).unwrap_or_default();
    assert_eq!(code.trim(), "0", "{log}");
    assert_eq!(sb.receipts("beta-unit").len(), 1);
    let status = sb.ok(&["status"]);
    let asked = pluck(status["waiting"].as_array().unwrap(), "question");
    assert!(asked
        .as_array()
        .unwrap()
        .contains(&json!("may alpha change its format?")));
}

#[test]
fn task_failure_text_is_not_an_executor_failure() {
    let sb = Watch::new();
    stalled(&sb);
    let lines = [
        json!({"type": "item.completed",
               "item": {"type": "error", "message": "usage limit in test output"}}),
        json!({"type": "turn.failed",
               "error": {"message": "tests failed: connection refused, 401"}}),
    ];
    sb.finish_worker_with(&format!("{}\n{}", lines[0], lines[1]), 1);
    sb.tick(26);
    let state = sb.watch();
    assert_eq!(state["executor"], Value::Null);
    assert_eq!(state["metrics"]["worker_no_output"], 1);
}

#[test]
fn claude_terminal_event_fields() {
    let kind = |harness: &str, log: &str| {
        let sb = Watch::with_worker(harness);
        stalled(&sb);
        sb.finish_worker_with(log, 1);
        sb.tick(26);
        sb.watch()["executor"]["kind"].clone()
    };
    let result = |fields: Value| {
        let mut entry = json!({"type": "result", "is_error": true});
        for (key, value) in fields.as_object().unwrap() {
            entry[key] = value.clone();
        }
        entry.to_string()
    };
    let limited = result(json!({"api_error_status": 429, "result": "x"}));
    assert_eq!(kind("claude", &limited), "transient");
    let refused = result(json!({"api_error_status": 401, "result": "x"}));
    assert_eq!(kind("claude", &refused), "auth");
    let code = json!({"type": "assistant", "error": "rate_limit"});
    let coded = format!("{code}\n{}", result(json!({"result": "x"})));
    assert_eq!(kind("claude", &coded), "transient");
    let task = result(json!({"result": "the build failed: connection refused"}));
    assert_eq!(kind("claude", &task), Value::Null);
    assert_eq!(kind("agy", "usage limit"), Value::Null);
}

#[test]
fn artifact_clears_the_executor_backoff() {
    let sb = Watch::new();
    stalled(&sb);
    let limit = json!({"type": "error", "message": "You've hit your usage limit"});
    sb.finish_worker_with(&limit.to_string(), 1);
    sb.tick(26);
    sb.scratch("n.txt", "1");
    sb.tick(27);
    assert_eq!(sb.watch()["executor"], Value::Null);
    assert_eq!(sb.tick(40)["actions"], json!([]));
}

// -- Permission

/// The values the last worker command gives to one option.
fn given(sb: &Watch, option: &str) -> BTreeSet<String> {
    last_command(sb)
        .windows(2)
        .filter(|pair| pair[0] == option)
        .map(|pair| pair[1].clone())
        .collect()
}

#[test]
fn codex_worker_may_write_the_campaign_target_and_git() {
    let folders = |sb: &Watch| {
        let target = canonical(&sb.target);
        let git = format!("{target}/.git");
        BTreeSet::from([canonical(&sb.base), target, git])
    };
    let sb = Watch::new();
    stalled(&sb);
    assert_eq!(given(&sb, "--add-dir"), folders(&sb));
    let worker = json!({"harness": "codex", "permission": "workspace-write"});
    let chosen = Watch::make(true, None, json!({"worker": worker}));
    stalled(&chosen);
    assert_eq!(
        given(&chosen, "--sandbox"),
        BTreeSet::from(["workspace-write".to_string()])
    );
    assert_eq!(given(&chosen, "--add-dir"), folders(&chosen));
}

#[test]
fn codex_worker_follows_the_project_settings_by_default() {
    let sb = Watch::new();
    stalled(&sb);
    assert!(!last_command(&sb).contains(&"--sandbox".to_string()));
    let out = Watch::new().ok(&["watch", "install"]);
    assert_eq!(
        out["worker_permission"],
        json!({"harness": "codex", "value": "harness-default"})
    );
}

#[test]
fn a_chosen_read_only_worker_gets_no_folders() {
    let sb = Watch::new();
    let set = ["policy", "set", "--worker-permission", "read-only"];
    sb.ok(&[&set[..], &["--ref", "chat: look only"]].concat());
    stalled(&sb);
    assert_eq!(
        given(&sb, "--sandbox"),
        BTreeSet::from(["read-only".to_string()])
    );
    assert_eq!(given(&sb, "--add-dir"), BTreeSet::new());
}

#[test]
fn wide_permission_needs_a_recorded_policy() {
    let wide = "danger-full-access";
    let sb = Watch::make(
        true,
        None,
        json!({"worker": {"harness": "codex", "permission": wide}}),
    );
    sb.tick(0);
    let out = sb.tick(25);
    assert!(
        out["errors"][0].as_str().unwrap().contains("policy set"),
        "{out}"
    );
    assert!(sb.workers().is_empty());
    let set = ["policy", "set", "--worker-permission", wide, "--ref"];
    sb.no_code(&[&set[..], &[" "]].concat(), 2);
    let allowed = Watch::new();
    allowed.ok(&[&set[..], &["chat: yes"]].concat());
    stalled(&allowed);
    assert!(last_command(&allowed).contains(&wide.to_string()));
}

#[test]
fn install_warns_when_the_worker_may_not_write() {
    let out = Watch::with_worker("claude").ok(&["watch", "install"]);
    assert_eq!(
        out["worker_permission"],
        json!({"harness": "claude", "value": "harness-default"})
    );
    assert!(out.get("warning").is_some());
    let out = Watch::new().ok(&["watch", "install"]);
    assert_eq!(out.get("warning"), None);
}

// -- Pid namespaces

#[test]
fn a_gate_in_an_unresolvable_namespace_is_not_dead() {
    let sb = Watch::new();
    sb.tick(0);
    fs::create_dir_all(sb.inst.join("gates")).unwrap();
    Sandbox::write(
        &sb.inst.join("gates/g-b.status.json"),
        &json!({"schema_version": 2, "group": "g-b", "state": "pending", "runs": 1, "members": [],
                "checks": [], "started": sb.iso(25), "ended": null, "pid": 3999999,
                "pid_ns": "pid:[1]"}),
    );
    assert_eq!(sb.tick(25)["state"], "waiting-live");
}

#[test]
fn records_carry_the_namespace() {
    let sb = Watch::new();
    sb.bind();
    let namespace = fs::read_link("/proc/self/ns/pid").unwrap();
    assert_eq!(sb.watch()["bound"]["pid_ns"], json!(s(&namespace)));
}

/// Put one registered wait on this process into the watch state.
fn set_wait(sb: &Watch, pid: u32, namespace: &str, start: Value) {
    let until = sb.iso(480);
    sb.edit_watch(|state| {
        state["waits"] = json!([{"pid": pid, "pid_ns": namespace, "pid_start": start,
                                 "unit": null, "cell": null, "reason": "build", "until": until}]);
    });
}

#[test]
fn an_ended_wait_from_another_namespace_is_over() {
    let sb = Watch::new();
    sb.tick(0);
    set_wait(&sb, 3999999, "pid:[1]", json!("1"));
    assert_ne!(sb.tick(5)["state"], "waiting-live");
}

#[test]
fn a_running_wait_in_a_real_nested_namespace_is_found() {
    if !Path::new("/usr/bin/unshare").is_file() {
        eprintln!("skipped: unshare is not installed");
        return;
    }
    let script = "sleep 600 & echo \"$! $(readlink /proc/self/ns/pid)\"; wait";
    let mut outer = Command::new("/usr/bin/unshare")
        .args(["--user", "--map-root-user", "--pid", "--fork"])
        .args(["--mount-proc", "--kill-child", "sh", "-c", script])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut line = String::new();
    BufReader::new(outer.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let sb = Watch::new();
    sb.tick(0);
    let Some((pid, namespace)) = line.trim().split_once(' ') else {
        outer.wait().unwrap();
        eprintln!("skipped: this machine does not allow a nested pid namespace");
        return;
    };
    let pid = pid.parse().unwrap();
    set_wait(&sb, pid, namespace, Value::Null);
    let running = sb.tick(5)["state"].clone();
    outer.kill().unwrap();
    outer.wait().unwrap();
    assert_eq!(running, "waiting-live");
    let ended = (0..50).any(|_| {
        sleep(Duration::from_millis(100));
        set_wait(&sb, pid, namespace, Value::Null);
        sb.tick(6)["state"] != "waiting-live"
    });
    assert!(ended);
}
