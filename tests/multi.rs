//! Multi-campaign orchestration, 1:1 session bindings & handover, shared resource leases,
//! coordination decisions, PreToolUse isolation, watch overview, and `check_campaign --cross`.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;

use common::{clean_command, copy_tree, s, Sandbox, Sleeper, LINT, PM};
use serde_json::{json, Value};

/// Add a second campaign instance pointing at its own Git repository under `sb.tmp/<target_name>`.
fn add_campaign(sb: &Sandbox, name: &str, target_name: &str) -> PathBuf {
    let target_dir = sb.tmp.join(target_name);
    if !target_dir.exists() {
        fs::create_dir_all(&target_dir).expect("create second target dir");
        sb.git_in(&["init", "-q", "."], &target_dir);
        sb.commit_in("alpha/state.txt", "alpha-ok\n", "init alpha", &target_dir);
        sb.commit_in("beta/state.txt", "beta-ok\n", "init beta", &target_dir);
    }
    let inst = sb.base.join(name);
    copy_tree(&sb.inst, &inst);
    let mut decl = Sandbox::read(&inst.join("campaign.json"));
    decl["id"] = json!(name);
    decl["target"]["root"] = json!(target_name);
    Sandbox::write(&inst.join("campaign.json"), &decl);
    fs::write(inst.join("journey.jsonl"), "").expect("reset journey");
    for folder in ["gates", "receipts", "logs"] {
        let p = inst.join(folder);
        if p.is_dir() {
            fs::remove_dir_all(&p).expect("clean copied dir");
        }
    }
    for file in [
        "monitor.json",
        "watch.json",
        "watch.jsonl",
        "watch-hooks.json",
        "watch-outbox.json",
    ] {
        let p = inst.join(file);
        if p.exists() {
            fs::remove_file(&p).expect("clean copied file");
        }
    }
    inst
}

fn active_lines(base: &Path) -> Vec<String> {
    let path = base.join("ACTIVE");
    if !path.is_file() {
        return Vec::new();
    }
    fs::read_to_string(path)
        .expect("read ACTIVE")
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(String::from)
        .collect()
}

fn run_cross(base: &Path) -> (i32, Value) {
    let done = clean_command(LINT)
        .args(["--cross", "--campaigns", &s(base)])
        .output()
        .expect("run check_campaign --cross");
    let code = done.status.code().unwrap_or(-1);
    let out = String::from_utf8_lossy(&done.stdout).into_owned();
    let val: Value = serde_json::from_str(&out).unwrap_or_else(|e| panic!("not JSON ({e}): {out}"));
    (code, val)
}

#[test]
fn parallel_active_instance_selection_close_and_env_injection() {
    let sb = Sandbox::new();
    let inst_b = add_campaign(&sb, "camp-b", "target-b");
    sb.ok(&["--instance", "camp-b", "open"]);
    assert_eq!(active_lines(&sb.base), vec!["camp", "camp-b"]);

    // Ambiguous without --instance / PM_INSTANCE
    let amb = sb.no_code(&["status"], 2);
    assert!(amb["error"]
        .as_str()
        .expect("error string")
        .contains("multiple active campaigns"));

    // Explicit --instance and PM_INSTANCE both work
    let st_a = sb.ok(&["--instance", "camp", "status"]);
    assert_eq!(st_a["campaign"], "camp");
    assert_eq!(st_a["active"], true);
    sb.set_env("PM_INSTANCE", "camp-b");
    let st_b = sb.ok(&["status"]);
    assert_eq!(st_b["campaign"], "camp-b");
    sb.unset_env("PM_INSTANCE");

    // status --all and watch overview show both
    let all = sb.ok(&["status", "--all"]);
    assert_eq!(all["active"], json!(["camp", "camp-b"]));
    assert!(all["campaigns"]["camp"]["ok"] == true);
    assert!(all["campaigns"]["camp-b"]["ok"] == true);

    let ov = sb.ok(&["watch", "overview"]);
    assert_eq!(ov["active"], json!(["camp", "camp-b"]));
    assert_eq!(ov["campaigns"].as_array().expect("campaigns").len(), 2);

    // Proof check receives PM_INSTANCE and PM_CAMPAIGNS_DIR
    let phase_path = inst_b
        .join("cells")
        .join("a1")
        .join("phases")
        .join("prepare.status.json");
    let mut ph = Sandbox::read(&phase_path);
    ph["proof"]["check"] = json!("echo INST=$PM_INSTANCE DIR=$PM_CAMPAIGNS_DIR");
    ph["proof"]["expect"] = json!("INST=camp-b");
    Sandbox::write(&phase_path, &ph);
    sb.ok(&["--instance", "camp-b", "phase", "start", "a1", "prepare"]);
    let closed_phase = sb.ok(&["--instance", "camp-b", "phase", "close", "a1", "prepare"]);
    assert_eq!(closed_phase["state"], "done");

    // close refuses without --reason when final not passed, succeeds with --reason
    assert_eq!(
        sb.no(&["--instance", "camp-b", "close"])["refused"],
        "final-not-passed"
    );
    let closed = sb.ok(&["--instance", "camp-b", "close", "--reason", "done early"]);
    assert_eq!(closed["closed"], "camp-b");
    assert_eq!(active_lines(&sb.base), vec!["camp"]);

    // Pausing closed campaign is refused
    assert_eq!(
        sb.no(&["--instance", "camp-b", "pause", "--reason", "no"])["refused"],
        "already-closed"
    );
}

#[test]
fn target_exclusivity_same_repo_dot_projects_and_owns() {
    let sb = Sandbox::new();
    // Same repo target refused
    add_campaign(&sb, "camp-dup", "target");
    let refused = sb.no(&["--instance", "camp-dup", "open"]);
    assert_eq!(refused["refused"], "target-already-active");
    assert_eq!(refused["active_campaign"], "camp");

    // target.projects distinct subprojects allowed, overlapping refused
    let p1 = add_campaign(&sb, "camp-p1", "proj-1");
    let p2 = add_campaign(&sb, "camp-p2", "proj-2");
    for (dir, proj) in [(&p1, "proj-1"), (&p2, "proj-2")] {
        let mut decl = Sandbox::read(&dir.join("campaign.json"));
        decl["target"]["root"] = json!(".");
        decl["target"]["projects"] = json!([proj]);
        Sandbox::write(&dir.join("campaign.json"), &decl);
    }
    sb.ok(&["--instance", "camp-p1", "open"]);
    sb.ok(&["--instance", "camp-p2", "open"]);

    let p3 = add_campaign(&sb, "camp-p3", "proj-1");
    let mut decl3 = Sandbox::read(&p3.join("campaign.json"));
    decl3["target"]["root"] = json!(".");
    decl3["target"]["projects"] = json!(["proj-1"]);
    Sandbox::write(&p3.join("campaign.json"), &decl3);
    let overlap = sb.no(&["--instance", "camp-p3", "open"]);
    assert_eq!(overlap["refused"], "target-already-active");
    assert_eq!(overlap["active_campaign"], "camp-p1");

    let (code, cross) = run_cross(&sb.base);
    assert_eq!(code, 0, "{cross}");
    assert_eq!(cross["summary"], "CROSS_LINT OK");
}

#[test]
fn session_1to1_handover_paths_fencing_and_r1_regressions() {
    let sb = Sandbox::new();
    add_campaign(&sb, "camp-b", "target-b");
    sb.ok(&["--instance", "camp-b", "open"]);

    // R1-5: invalid/missing campaign does not pollute _sessions.json
    let missing = sb.no_code(
        &[
            "session",
            "bind",
            "--instance",
            "no-such-camp",
            "--harness",
            "claude",
            "--session",
            "orphan-1",
        ],
        2,
    );
    assert!(missing["error"]
        .as_str()
        .expect("error")
        .contains("missing"));
    assert!(!sb.base.join("_sessions.json").exists());

    // Bind camp to claude:s-a with a live sleeper pid
    let live_proc = Sleeper::start();
    let pid_str = live_proc.pid().to_string();
    let bound = sb.ok(&[
        "session",
        "bind",
        "--instance",
        "camp",
        "--harness",
        "claude",
        "--session",
        "s-a",
        "--pid",
        &pid_str,
    ]);
    assert_eq!(bound["binding"]["fencing_token"], 1);

    // 1:1 invariants (session-already-bound and campaign-already-bound)
    assert_eq!(
        sb.no(&[
            "session",
            "bind",
            "--instance",
            "camp-b",
            "--harness",
            "claude",
            "--session",
            "s-a",
        ])["refused"],
        "session-already-bound"
    );
    assert_eq!(
        sb.no(&[
            "session",
            "bind",
            "--instance",
            "camp",
            "--harness",
            "codex",
            "--session",
            "s-other",
        ])["refused"],
        "campaign-already-bound"
    );
    // watch bind also protects against unverified overwrite
    assert_eq!(
        sb.no(&[
            "--instance",
            "camp",
            "watch",
            "bind",
            "--harness",
            "codex",
            "--session",
            "s-other",
        ])["refused"],
        "campaign-already-bound"
    );

    // bind-delegate rejects wildcards, accepts explicit id
    assert!(sb.no_code(
        &[
            "session",
            "bind-delegate",
            "--instance",
            "camp",
            "--harness",
            "agy",
            "--session",
            "conv-*",
        ],
        2,
    )["error"]
        .as_str()
        .expect("err")
        .contains("no wildcards"));
    let del = sb.ok(&[
        "session",
        "bind-delegate",
        "--instance",
        "camp",
        "--harness",
        "agy",
        "--session",
        "child-conv-1",
    ]);
    assert_eq!(del["delegate"]["campaign"], "camp");

    // Handover requires --ref
    assert_eq!(
        sb.no(&[
            "session",
            "handover",
            "--instance",
            "camp",
            "--harness",
            "agy",
            "--session",
            "agy-1",
        ])["refused"],
        "handover-approval-required"
    );

    // Path B (live): auto handover requests yield while old pid is alive
    let req = sb.ok(&[
        "session",
        "handover",
        "--instance",
        "camp",
        "--harness",
        "agy",
        "--session",
        "agy-1",
        "--ref",
        "user-ok",
    ]);
    assert_eq!(req["outcome"], "handover-requested");

    // Complete refused until yield
    assert_eq!(
        sb.no(&[
            "session",
            "handover",
            "complete",
            "--instance",
            "camp",
            "--harness",
            "agy",
            "--session",
            "agy-1",
            "--ref",
            "user-ok",
        ])["refused"],
        "handover-waiting-yield"
    );

    // post-tool-hook and watch listen deliver immediate stop-and-yield notice
    let (pt_code, pt_out) = sb.pm_stdin(
        &["post-tool-hook", "--harness", "claude"],
        &json!({"session_id": "s-a", "tool_name": "Read"}).to_string(),
    );
    assert_eq!(pt_code, 0);
    assert!(
        pt_out.expect("post-tool out")["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .expect("ctx")
            .contains("session yield")
    );
    let heard = sb.ok(&["--instance", "camp", "watch", "listen", "--timeout-s", "0"]);
    assert_eq!(heard["kind"], "handover-request");

    // Old session yields, then complete succeeds
    let yielded = sb.ok(&[
        "session",
        "yield",
        "--instance",
        "camp",
        "--harness",
        "claude",
        "--session",
        "s-a",
    ]);
    assert_eq!(yielded["outcome"], "yielded");

    let done = sb.ok(&[
        "session",
        "handover",
        "complete",
        "--instance",
        "camp",
        "--harness",
        "agy",
        "--session",
        "agy-1",
        "--ref",
        "user-ok",
    ]);
    assert_eq!(done["outcome"], "handed-over");
    assert_eq!(done["fencing_token"], 2);

    // Stale token & fenced session blocked on camp
    sb.set_env("PM_FENCING_TOKEN", "1");
    assert_eq!(
        sb.no(&["--instance", "camp", "phase", "start", "a1", "prepare"])["refused"],
        "session-fenced"
    );
    sb.unset_env("PM_FENCING_TOKEN");

    // R1-4: fenced session can legitimately rebind to camp-b
    sb.ok(&[
        "session",
        "bind",
        "--instance",
        "camp-b",
        "--harness",
        "claude",
        "--session",
        "s-a",
    ]);
    sb.set_env("PM_SESSION", "s-a");
    sb.set_env("PM_HARNESS", "claude");
    assert_eq!(
        sb.no(&["--instance", "camp", "phase", "start", "a1", "prepare"])["refused"],
        "session-fenced"
    );
    sb.ok(&["--instance", "camp-b", "phase", "start", "a1", "prepare"]);
    sb.unset_env("PM_SESSION");
    sb.unset_env("PM_HARNESS");

    // Path A (dead): agy-1 has no live pid -> direct handover succeeds
    let done_dead = sb.ok(&[
        "session",
        "handover",
        "--instance",
        "camp",
        "--harness",
        "codex",
        "--session",
        "codex-1",
        "--ref",
        "dead-ok",
        "--mode",
        "dead",
    ]);
    assert_eq!(done_dead["outcome"], "handed-over");
    assert_eq!(done_dead["fencing_token"], 3);
}

#[test]
fn resources_ttl_safety_priority_queue_coord_and_concurrency() {
    let sb = Sandbox::new();
    add_campaign(&sb, "camp-b", "target-b");
    add_campaign(&sb, "camp-c", "target-c");
    sb.ok(&["--instance", "camp-b", "open"]);
    sb.ok(&["--instance", "camp-c", "open"]);

    let live_proc = Sleeper::start();
    let pid_str = live_proc.pid().to_string();

    // Lease at t0 with live pid
    sb.set_env("PM_NOW", "2026-05-02T00:00:00+00:00");
    let leased = sb.ok(&[
        "resource",
        "lease",
        "gpu-0",
        "--instance",
        "camp",
        "--cell",
        "a1",
        "--ttl-seconds",
        "60",
        "--pid",
        &pid_str,
    ]);
    assert_eq!(leased["outcome"], "leased");

    // Contention before expiry -> resource-busy + priority queue ordering
    let busy_b = sb.no(&[
        "resource",
        "lease",
        "gpu-0",
        "--instance",
        "camp-b",
        "--cell",
        "a1",
        "--priority",
        "1",
    ]);
    assert_eq!(busy_b["refused"], "resource-busy");
    assert_eq!(busy_b["queue_pos"], 1);
    let busy_c = sb.no(&[
        "resource",
        "lease",
        "gpu-0",
        "--instance",
        "camp-c",
        "--cell",
        "a1",
        "--priority",
        "10",
    ]);
    assert_eq!(busy_c["refused"], "resource-busy");
    assert_eq!(busy_c["queue_pos"], 1);

    // After TTL expiry, holder is STILL ALIVE -> refuse auto-reclaim
    sb.set_env("PM_NOW", "2026-05-02T00:05:00+00:00");
    let live_refused = sb.no(&[
        "resource",
        "lease",
        "gpu-0",
        "--instance",
        "camp-b",
        "--cell",
        "a1",
    ]);
    assert_eq!(live_refused["refused"], "resource-expired-but-live");

    // Stop live process -> reclaim succeeds
    drop(live_proc);
    let reclaimed = sb.ok(&[
        "resource",
        "lease",
        "gpu-0",
        "--instance",
        "camp-c",
        "--cell",
        "a1",
        "--ttl-seconds",
        "120",
    ]);
    assert_eq!(reclaimed["outcome"], "reclaimed-and-leased");
    assert_eq!(reclaimed["reclaimed_from"]["campaign"], "camp");

    // Heartbeat, yield, and force-ref release
    let hb = sb.ok(&[
        "resource",
        "heartbeat",
        "gpu-0",
        "--instance",
        "camp-c",
        "--ttl-seconds",
        "300",
    ]);
    assert_eq!(hb["outcome"], "renewed");

    let yielded = sb.ok(&[
        "resource",
        "yield",
        "gpu-0",
        "--instance",
        "camp-c",
        "--to",
        "camp-b",
        "--reason",
        "higher urgency",
    ]);
    assert_eq!(yielded["outcome"], "yielded");
    assert_eq!(yielded["decision"]["kind"], "yield");

    // Force-ref release after re-lease
    sb.ok(&[
        "resource",
        "lease",
        "gpu-0",
        "--instance",
        "camp-b",
        "--cell",
        "a1",
        "--remote-ref",
        "remote-job-42",
    ]);
    let forced = sb.ok(&[
        "resource",
        "release",
        "gpu-0",
        "--force-ref",
        "user-override",
        "--reason",
        "manual",
    ]);
    assert_eq!(forced["outcome"], "released");
    assert_eq!(forced["force_ref"], "user-override");
    sb.unset_env("PM_NOW");

    // Coord add / ack / list
    let d = sb.ok(&[
        "coord",
        "add",
        "--instance",
        "camp",
        "--to",
        "all",
        "--kind",
        "decision",
        "--text",
        "camp-b runs first",
        "--ref",
        "plan.md",
    ]);
    let did = d["decision"]["id"].as_str().expect("id").to_string();
    sb.ok(&["coord", "ack", &did, "--instance", "camp-b"]);
    let unacked_b = sb.ok(&["coord", "list", "--campaign", "camp-b", "--unacked"]);
    assert!(unacked_b["decisions"]
        .as_array()
        .expect("list")
        .iter()
        .all(|item| item["id"] != did));

    // Concurrent lease race across 4 threads: exactly 1 winner
    let base_str = s(&sb.base);
    let mut handles = Vec::new();
    for inst in ["camp", "camp-b", "camp-c"] {
        let base_c = base_str.clone();
        let inst_s = inst.to_string();
        handles.push(thread::spawn(move || {
            let done = clean_command(PM)
                .args([
                    "--campaigns",
                    &base_c,
                    "resource",
                    "lease",
                    "shared-lock",
                    "--instance",
                    &inst_s,
                    "--cell",
                    "a1",
                ])
                .output()
                .expect("spawn concurrent lease");
            done.status.code().unwrap_or(-1)
        }));
    }
    let codes: Vec<i32> = handles
        .into_iter()
        .map(|h| h.join().expect("join"))
        .collect();
    assert_eq!(codes.iter().filter(|&&c| c == 0).count(), 1, "{codes:?}");
    assert_eq!(codes.iter().filter(|&&c| c == 1).count(), 2, "{codes:?}");
}

#[test]
fn pre_tool_hook_skill_and_mcp_isolation_all_harnesses() {
    let sb = Sandbox::new();
    add_campaign(&sb, "camp-b", "target-b");
    sb.ok(&["--instance", "camp-b", "open"]);
    fs::write(
        sb.tmp.join("skill-activation.yaml"),
        concat!(
            "schema_version: 1\n",
            "skills:\n",
            "  code-review: off\n",
            "  anti-code-slop: off\n",
            "  deepeval-pack: off\n",
            "mcp:\n",
            "  deepeval-pack:\n",
            "    server: deepeval\n",
        ),
    )
    .expect("write knob");
    Sandbox::write(
        &sb.base.join("camp").join("activation.json"),
        &json!({
            "mode": "manifest",
            "state": "open",
            "requested": ["code-review"],
            "manifest": {"code-review": {"entrypoint": "skills/code-review/SKILL.md"}},
        }),
    );
    // v1.5.0 backward compatible activation.json (state=open, no mode)
    Sandbox::write(
        &sb.base.join("camp-b").join("activation.json"),
        &json!({
            "state": "open",
            "requested": ["deepeval-pack"],
        }),
    );

    sb.ok(&[
        "session",
        "bind",
        "--instance",
        "camp",
        "--harness",
        "claude",
        "--session",
        "cl-1",
    ]);
    sb.ok(&[
        "session",
        "bind",
        "--instance",
        "camp-b",
        "--harness",
        "agy",
        "--session",
        "agy-conv-b",
    ]);
    sb.ok(&[
        "session",
        "bind-delegate",
        "--instance",
        "camp",
        "--harness",
        "agy",
        "--session",
        "agy-sub-a",
    ]);

    // Claude bound to camp: code-review allowed, anti-code-slop & deepeval MCP denied
    let (c1, o1) = sb.pm_stdin(
        &["pre-tool-hook", "--harness", "claude"],
        &json!({
            "session_id": "cl-1",
            "tool_name": "Read",
            "tool_input": {"file_path": "skills/code-review/SKILL.md"},
        })
        .to_string(),
    );
    assert_eq!((c1, o1), (0, None));

    let (c2, o2) = sb.pm_stdin(
        &["pre-tool-hook", "--harness", "claude"],
        &json!({
            "session_id": "cl-1",
            "tool_name": "Bash",
            "tool_input": {"command": "cat skills/anti-code-slop/SKILL.md"},
        })
        .to_string(),
    );
    assert_eq!(c2, 0);
    assert_eq!(
        o2.expect("deny")["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );

    let (c3, o3) = sb.pm_stdin(
        &["pre-tool-hook", "--harness", "claude"],
        &json!({
            "session_id": "cl-1",
            "tool_name": "mcp__deepeval__evaluate",
            "tool_input": {},
        })
        .to_string(),
    );
    assert_eq!(c3, 0);
    assert_eq!(
        o3.expect("deny")["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );

    // agy bound to camp-b (deepeval-pack allowed, code-review denied)
    let (c4, o4) = sb.pm_stdin(
        &["pre-tool-hook", "--harness", "agy"],
        &json!({
            "conversationId": "agy-conv-b",
            "tool_name": "CORTEX_STEP_TYPE_MCP_TOOL",
            "tool_input": {"ServerName": "deepeval", "ToolName": "eval"},
        })
        .to_string(),
    );
    assert_eq!(c4, 0);
    assert_eq!(o4.expect("allow")["decision"], "allow");

    let (c5, o5) = sb.pm_stdin(
        &["pre-tool-hook", "--harness", "agy"],
        &json!({
            "conversationId": "agy-conv-b",
            "tool_name": "read_file",
            "tool_input": {"Path": "skills/code-review/SKILL.md"},
        })
        .to_string(),
    );
    assert_eq!(c5, 0);
    assert_eq!(o5.expect("deny")["decision"], "deny");

    // agy delegate of camp: code-review allowed, deepeval call_mcp_tool denied
    let (c6, o6) = sb.pm_stdin(
        &["pre-tool-hook", "--harness", "agy"],
        &json!({
            "conversationId": "agy-sub-a",
            "tool_name": "call_mcp_tool",
            "tool_input": {"ServerName": "deepeval", "ToolName": "eval"},
        })
        .to_string(),
    );
    assert_eq!(c6, 0);
    assert_eq!(o6.expect("deny")["decision"], "deny");

    // Unbound agy session denies unselected optional skill
    let (c7, o7) = sb.pm_stdin(
        &["pre-tool-hook", "--harness", "agy"],
        &json!({
            "conversationId": "unbound-conv",
            "tool_name": "Skill",
            "tool_input": {"skill": "code-review"},
        })
        .to_string(),
    );
    assert_eq!(c7, 0);
    assert_eq!(o7.expect("deny")["decision"], "deny");

    // Codex subagent parent_thread_id inheritance
    sb.ok(&["session", "unbind", "--instance", "camp"]);
    sb.ok(&[
        "session",
        "bind",
        "--instance",
        "camp",
        "--harness",
        "codex",
        "--session",
        "codex-parent",
    ]);
    let rollout = sb.tmp.join("child-rollout.jsonl");
    fs::write(
        &rollout,
        json!({"type": "session_meta", "payload": {"id": "codex-child", "parent_thread_id": "codex-parent"}})
            .to_string()
            + "\n",
    )
    .expect("write rollout");
    let (c8, o8) = sb.pm_stdin(
        &["pre-tool-hook", "--harness", "codex"],
        &json!({
            "session_id": "codex-child",
            "transcript_path": s(&rollout),
            "tool_name": "exec_command",
            "tool_input": {"cmd": "cat skills/code-review/SKILL.md"},
        })
        .to_string(),
    );
    assert_eq!((c8, o8), (0, None));
    let (c9, o9) = sb.pm_stdin(
        &["pre-tool-hook", "--harness", "codex"],
        &json!({
            "session_id": "codex-child",
            "transcript_path": s(&rollout),
            "tool_name": "deepeval:run",
            "tool_input": {},
        })
        .to_string(),
    );
    assert_eq!(c9, 0);
    assert_eq!(
        o9.expect("deny")["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );

    // PM_WORKER=1 + PM_INSTANCE inherits campaign's allowed skills
    sb.set_env("PM_WORKER", "1");
    sb.set_env("PM_INSTANCE", "camp");
    let (c10, o10) = sb.pm_stdin(
        &["pre-tool-hook", "--harness", "codex"],
        &json!({
            "session_id": "worker-headless",
            "tool_name": "Read",
            "tool_input": {"file_path": "skills/code-review/SKILL.md"},
        })
        .to_string(),
    );
    assert_eq!((c10, o10), (0, None));
    sb.unset_env("PM_WORKER");
    sb.unset_env("PM_INSTANCE");
}

#[test]
fn stop_hook_unopened_guard_multi_routing_and_cross_lint_negatives() {
    let sb = Sandbox::with(json!({}), false, &[]);
    // Unopened campaign -> stop-hook stays silent
    assert_eq!(sb.hook_s("s1"), None);

    sb.ok(&["open"]);
    add_campaign(&sb, "camp-b", "target-b");
    sb.ok(&["--instance", "camp-b", "open"]);
    sb.ok(&[
        "session",
        "bind",
        "--instance",
        "camp",
        "--harness",
        "claude",
        "--session",
        "s-a",
    ]);
    sb.ok(&[
        "session",
        "bind",
        "--instance",
        "camp-b",
        "--harness",
        "claude",
        "--session",
        "s-b",
    ]);

    // Each session routes only to its own campaign; unbound session gets None
    let h_a = sb.hook_s("s-a").expect("routed to camp");
    assert!(h_a["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .expect("ctx")
        .contains("camp"));
    let h_b = sb.hook_s("s-b").expect("routed to camp-b");
    assert!(h_b["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .expect("ctx")
        .contains("camp-b"));
    assert_eq!(sb.hook_s("s-unbound"), None);

    // Positive cross lint
    let (ok_code, ok_doc) = run_cross(&sb.base);
    assert_eq!(ok_code, 0, "{ok_doc}");
    assert_eq!(ok_doc["summary"], "CROSS_LINT OK");

    // Missing directory returns exit 2
    let missing_done = Command::new(LINT)
        .args(["--cross", "--campaigns", &s(&sb.tmp.join("does-not-exist"))])
        .output()
        .expect("run lint");
    assert_eq!(missing_done.status.code(), Some(2));

    // Negative controls: duplicate active, session duplicate, delegate invalid, resource invalid, coord invalid
    fs::write(sb.base.join("ACTIVE"), "camp\ncamp\ncamp-b\n").expect("write dup ACTIVE");
    Sandbox::write(
        &sb.base.join("_sessions.json"),
        &json!({
            "schema_version": 1,
            "bindings": {
                "camp": {"campaign": "camp", "harness": "claude", "session": "dup-s", "fencing_token": 1},
                "camp-b": {"campaign": "camp-b", "harness": "claude", "session": "dup-s", "fencing_token": 1},
            },
            "delegates": {
                "agy:*": {"campaign": "camp", "harness": "agy", "session": "*"},
            },
            "fenced": [],
        }),
    );
    fs::create_dir_all(sb.base.join("_resources")).expect("mkdir _resources");
    Sandbox::write(
        &sb.base.join("_resources").join("bad.lease.json"),
        &json!({
            "schema_version": 1,
            "resource": "wrong-name",
            "holder": {"campaign": "camp", "cell": "a1"},
            "expires_utc": "not-a-date",
            "queue": [],
        }),
    );
    fs::create_dir_all(sb.base.join("_coord")).expect("mkdir _coord");
    fs::write(
        sb.base.join("_coord").join("decisions.jsonl"),
        "not json\n{\"id\":\"d1\",\"utc\":\"naive\"}\n",
    )
    .expect("write bad coord");

    let (fail_code, fail_doc) = run_cross(&sb.base);
    assert_eq!(fail_code, 1, "{fail_doc}");
    assert_eq!(fail_doc["summary"], "CROSS_LINT FAIL");
    let rules: Vec<&str> = fail_doc["findings"]
        .as_array()
        .expect("findings")
        .iter()
        .filter_map(|f| f["rule"].as_str())
        .collect();
    for expected in [
        "active-duplicate",
        "session-duplicate",
        "delegate-invalid",
        "resource-invalid",
        "coord-invalid",
    ] {
        assert!(rules.contains(&expected), "missing {expected} in {rules:?}");
    }
}

#[test]
fn resource_lease_and_heartbeat_reject_non_finite_and_overflow_ttl() {
    let sb = Sandbox::new();
    sb.set_env("PM_NOW", "2026-05-02T00:00:00+00:00");

    let bad_ttls: [(&str, &str); 7] = [
        ("--ttl-seconds", "nan"),
        ("--ttl-seconds", "inf"),
        ("--ttl-seconds", "1e15"),
        ("--ttl-seconds", "252000000000"),
        ("--ttl-minutes", "nan"),
        ("--ttl-minutes", "inf"),
        ("--ttl-minutes", "1e308"),
    ];

    let bad_lease_path = sb.base.join("_resources").join("gpu-bad.lease.json");
    for (flag, raw) in bad_ttls {
        let out = sb.no_code(
            &[
                "resource",
                "lease",
                "gpu-bad",
                "--instance",
                "camp",
                "--cell",
                "a1",
                flag,
                raw,
            ],
            2,
        );
        assert!(
            out["error"].as_str().is_some_and(|msg| !msg.is_empty()),
            "expected usage error for lease {flag} {raw}: {out}"
        );
        assert!(
            !bad_lease_path.exists(),
            "lease file must not be written for {flag} {raw}"
        );
    }

    sb.ok(&[
        "resource",
        "lease",
        "gpu-hb",
        "--instance",
        "camp",
        "--cell",
        "a1",
        "--ttl-seconds",
        "60",
    ]);
    let hb_lease_path = sb.base.join("_resources").join("gpu-hb.lease.json");
    let before = Sandbox::read(&hb_lease_path);

    for (flag, raw) in bad_ttls {
        let out = sb.no_code(
            &[
                "resource",
                "heartbeat",
                "gpu-hb",
                "--instance",
                "camp",
                flag,
                raw,
            ],
            2,
        );
        assert!(
            out["error"].as_str().is_some_and(|msg| !msg.is_empty()),
            "expected usage error for heartbeat {flag} {raw}: {out}"
        );
        assert_eq!(
            Sandbox::read(&hb_lease_path),
            before,
            "lease file must not be modified for heartbeat {flag} {raw}"
        );
    }

    let renewed = sb.ok(&[
        "resource",
        "heartbeat",
        "gpu-hb",
        "--instance",
        "camp",
        "--ttl-seconds",
        "120",
    ]);
    assert_eq!(renewed["outcome"], "renewed");
    assert_eq!(
        renewed["lease"]["expires_utc"],
        "2026-05-02T00:02:00.000000+00:00"
    );
    sb.unset_env("PM_NOW");
}

#[test]
fn pre_tool_hook_live_agy_tool_call_payloads() {
    let sb = Sandbox::new();
    add_campaign(&sb, "camp-b", "target-b");
    sb.ok(&["--instance", "camp-b", "open"]);
    fs::write(
        sb.tmp.join("skill-activation.yaml"),
        concat!(
            "schema_version: 1\n",
            "skills:\n",
            "  code-review: off\n",
            "  anti-code-slop: off\n",
            "  deepeval-pack: off\n",
            "mcp:\n",
            "  deepeval-pack:\n",
            "    server: deepeval\n",
        ),
    )
    .expect("write knob");
    Sandbox::write(
        &sb.base.join("camp").join("activation.json"),
        &json!({
            "mode": "manifest",
            "state": "open",
            "requested": ["code-review"],
            "manifest": {"code-review": {"entrypoint": "skills/code-review/SKILL.md"}},
        }),
    );
    Sandbox::write(
        &sb.base.join("camp-b").join("activation.json"),
        &json!({
            "mode": "manifest",
            "state": "open",
            "requested": ["deepeval-pack"],
            "manifest": {"deepeval-pack": {"entrypoint": "skills/deepeval-pack/SKILL.md"}},
        }),
    );

    let live_proc = Sleeper::start();
    let pid_str = live_proc.pid().to_string();
    sb.ok(&[
        "session",
        "bind",
        "--instance",
        "camp",
        "--harness",
        "agy",
        "--session",
        "agy-live-a",
        "--pid",
        &pid_str,
    ]);
    sb.ok(&[
        "session",
        "bind",
        "--instance",
        "camp-b",
        "--harness",
        "agy",
        "--session",
        "agy-live-b",
    ]);

    // read_file: selected skill path allowed, unselected skill path denied
    let (c1, o1) = sb.pm_stdin(
        &["pre-tool-hook", "--harness", "agy"],
        &json!({
            "conversationId": "agy-live-a",
            "toolCall": {
                "id": "tc-1",
                "name": "read_file",
                "args": {"Path": "skills/code-review/SKILL.md"},
            },
        })
        .to_string(),
    );
    assert_eq!(c1, 0);
    assert_eq!(o1.expect("allow")["decision"], "allow");

    let (c2, o2) = sb.pm_stdin(
        &["pre-tool-hook", "--harness", "agy"],
        &json!({
            "conversationId": "agy-live-a",
            "toolCall": {
                "id": "tc-2",
                "name": "read_file",
                "args": {"Path": "skills/anti-code-slop/SKILL.md"},
            },
        })
        .to_string(),
    );
    assert_eq!(c2, 0);
    assert_eq!(o2.expect("deny")["decision"], "deny");

    // call_mcp_tool: deepeval denied on camp, allowed on camp-b, and JSON-string args handled
    let (c3, o3) = sb.pm_stdin(
        &["pre-tool-hook", "--harness", "agy"],
        &json!({
            "conversationId": "agy-live-a",
            "toolCall": {
                "id": "tc-3",
                "name": "call_mcp_tool",
                "args": {"ServerName": "deepeval", "ToolName": "eval"},
            },
        })
        .to_string(),
    );
    assert_eq!(c3, 0);
    assert_eq!(o3.expect("deny")["decision"], "deny");

    let (c4, o4) = sb.pm_stdin(
        &["pre-tool-hook", "--harness", "agy"],
        &json!({
            "conversationId": "agy-live-b",
            "toolCall": {
                "id": "tc-4",
                "name": "call_mcp_tool",
                "args": {"ServerName": "deepeval", "ToolName": "eval"},
            },
        })
        .to_string(),
    );
    assert_eq!(c4, 0);
    assert_eq!(o4.expect("allow")["decision"], "allow");

    let (c5, o5) = sb.pm_stdin(
        &["pre-tool-hook", "--harness", "agy"],
        &json!({
            "conversationId": "agy-live-a",
            "toolCall": {
                "id": "tc-5",
                "toolName": "call_mcp_tool",
                "args": "{\"ServerName\": \"deepeval\", \"ToolName\": \"eval\"}",
            },
        })
        .to_string(),
    );
    assert_eq!(c5, 0);
    assert_eq!(o5.expect("deny")["decision"], "deny");

    // Handover requested on camp: non-yield run_command denied, session yield allowed
    let req = sb.ok(&[
        "session",
        "handover",
        "--instance",
        "camp",
        "--harness",
        "claude",
        "--session",
        "cl-next",
        "--ref",
        "user-ok",
    ]);
    assert_eq!(req["outcome"], "handover-requested");

    let (c6, o6) = sb.pm_stdin(
        &["pre-tool-hook", "--harness", "agy"],
        &json!({
            "conversationId": "agy-live-a",
            "toolCall": {
                "id": "tc-6",
                "name": "run_command",
                "args": {"CommandLine": "git status"},
            },
        })
        .to_string(),
    );
    assert_eq!(c6, 0);
    assert_eq!(o6.expect("deny")["decision"], "deny");

    let (c7, o7) = sb.pm_stdin(
        &["pre-tool-hook", "--harness", "agy"],
        &json!({
            "conversationId": "agy-live-a",
            "toolCall": {
                "id": "tc-7",
                "name": "run_command",
                "args": {
                    "CommandLine": "pm session yield --instance camp --harness agy --session agy-live-a"
                },
            },
        })
        .to_string(),
    );
    assert_eq!(c7, 0);
    assert_eq!(o7.expect("allow")["decision"], "allow");
}
