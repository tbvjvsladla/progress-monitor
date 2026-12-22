//! What the watcher makes of the machine it runs on, with the answers of the machine given
//! by the test: the library is called in this process, with another `/proc` or another [`Host`].

mod common;

use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use common::chat::Delegating;
use common::watch::{Watch, SESSION};
use common::{pluck, s, ModeGuard, Sandbox, Sleeper, PM};
use progress_monitor::campaign::Campaign;
use progress_monitor::commands::{HeldPlace, Out};
use progress_monitor::error::{PmError, Res};
use progress_monitor::paths::Paths;
use progress_monitor::proc::ProcTree;
use progress_monitor::watch::hooks::refresh_binding;
use progress_monitor::watch::host::{transcript_held, Host};
use progress_monitor::watch::subagents::codex_subagents;
use progress_monitor::watch::tick::run_tick;
use serde_json::{json, Value};

/// The variables of this process belong to one test at a time.
fn own_environment() -> MutexGuard<'static, ()> {
    static OWNER: Mutex<()> = Mutex::new(());
    OWNER.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The sandbox's campaign, opened in this process at the time of its clock.
fn open_here(sb: &Watch) -> Campaign {
    sb.export_env();
    let paths = Paths {
        exe: PathBuf::from(PM),
        skill_dir: PathBuf::from(env!("CARGO_MANIFEST_DIR")),
        repo: sb.tmp.clone(),
    };
    Campaign::open(&sb.base, "test", &paths).unwrap()
}

/// A `/proc` whose first process has this name.
fn proc_tree(folder: &Path, first: &str) -> ProcTree {
    let root = folder.join("proc");
    fs::create_dir_all(root.join("1/fd")).unwrap();
    fs::write(root.join("1/comm"), format!("{first}\n")).unwrap();
    ProcTree { root }
}

// -- Processes

#[test]
fn host_pid_is_found_through_nspid() {
    let sb = Sandbox::new();
    let processes = proc_tree(&sb.tmp, "init");
    let folder = processes.root.join("4242");
    fs::create_dir_all(folder.join("ns")).unwrap();
    symlink("pid:[111]", folder.join("ns/pid")).unwrap();
    fs::write(folder.join("status"), "Name:\tx\nNSpid:\t4242\t7\n").unwrap();
    let before_start = "1 ".repeat(18);
    fs::write(
        folder.join("stat"),
        format!("4242 (x) S {before_start}555 0"),
    )
    .unwrap();
    let alive = |record: Value| processes.record_alive(record.as_object()).unwrap();
    let here = json!({"pid": 7, "pid_ns": "pid:[111]", "pid_start": "555"});
    assert_eq!(alive(here), Some(true));
    let reused = json!({"pid": 7, "pid_ns": "pid:[111]", "pid_start": "556"});
    assert_eq!(alive(reused), Some(false));
    let unknown = json!({"pid": 8, "pid_ns": "pid:[111]"});
    assert_eq!(alive(unknown), None);
}

#[test]
fn a_process_reaped_while_it_is_read_does_not_fail_the_tick() {
    let sb = Sandbox::new();
    let processes = proc_tree(&sb.tmp, "init");
    let files = processes.root.join("4242/fd"); // its name is gone, its files are not ours to read
    fs::create_dir_all(&files).unwrap();
    let _closed = ModeGuard::set(&files, 0o000);
    let record = s(&sb.tmp.join("rollout-x.jsonl"));
    assert_eq!(
        transcript_held(&processes, &record, None).unwrap(),
        Some(false)
    );
}

#[test]
fn a_sandboxed_observer_does_not_call_the_window_closed() {
    for (first, held) in [("bwrap", None), ("codex", None), ("init", Some(false))] {
        let sb = Sandbox::new();
        let processes = proc_tree(&sb.tmp, first);
        let record = s(&sb.tmp.join("x"));
        let found = transcript_held(&processes, &record, None).unwrap();
        assert_eq!(found, held, "{first}");
    }
}

// -- Hand-overs that die half way

fn run_until_spent() -> Watch {
    let sb = Watch::new();
    sb.tick(0);
    sb.tick(25);
    sb.finish_worker();
    sb.tick(26);
    sb.finish_worker();
    sb.at(27);
    sb
}

fn tick_here(sb: &Watch, host: &dyn Host) -> Value {
    Value::Object(run_tick(&mut open_here(sb), false, host).unwrap())
}

#[test]
fn a_crash_before_the_hitl_exists_is_retried() {
    struct DiesFirst;
    impl Host for DiesFirst {
        fn ask_person(&self, _: &mut Campaign, _: &str, _: HeldPlace<'_>) -> Out {
            Err(PmError::Internal("RuntimeError: died".into()))
        }
    }
    let _environment = own_environment();
    let sb = run_until_spent();
    let out = tick_here(&sb, &DiesFirst);
    assert_eq!(out["errors"], json!(["hitl: RuntimeError: died"]));
    assert!(sb.events("hitl").is_empty());
    sb.tick(28);
    sb.tick(29);
    assert_eq!(pluck(&sb.events("hitl"), "cell"), json!(["a1"]));
    assert_eq!(sb.alerts().len(), 1);
}

#[test]
fn a_crash_after_the_record_makes_no_second_hitl() {
    struct DiesHalfWay;
    impl Host for DiesHalfWay {
        fn ask_person(&self, camp: &mut Campaign, question: &str, place: HeldPlace<'_>) -> Out {
            let HeldPlace::Cell(cell) = place else {
                panic!("the spent item is a phase of a cell: {place:?}");
            };
            camp.open_hitl("hang", question, vec![("cell", Value::from(cell))])?;
            Err(PmError::Internal(
                "RuntimeError: died before the cell was marked waiting".into(),
            ))
        }
    }
    let _environment = own_environment();
    let sb = run_until_spent();
    tick_here(&sb, &DiesHalfWay);
    for minute in [28, 29, 55] {
        sb.tick(minute);
    }
    assert_eq!(sb.events("hitl").len(), 1);
    assert_eq!(sb.watch()["worker"]["identity"], "phase:a2/prepare");
}

// -- Subagents

#[test]
fn without_a_holder_the_day_folders_since_the_binding_are_searched() {
    struct SeesNoWindow;
    impl Host for SeesNoWindow {
        fn transcript_held(&self, _: &str, _: Option<&mut BTreeSet<String>>) -> Res<Option<bool>> {
            Ok(None)
        }
    }
    let _environment = own_environment();
    let chat = Delegating::delegated("codex");
    chat.sb.export_env();
    let bound = chat.sb.watch()["bound"].as_object().unwrap().clone();
    let now = chat.sb.iso(chat.sb.minute());
    let found = codex_subagents(&bound, &now, &SeesNoWindow).unwrap();
    assert_eq!(found.keys().collect::<Vec<_>>(), ["kid1"]);
}

#[test]
fn a_subagent_started_before_the_new_window_was_seen_counts() {
    struct OpenedEarlier {
        pid: i64,
    }
    impl Host for OpenedEarlier {
        fn harness_process(&self, _: &str) -> Res<Option<i64>> {
            Ok(Some(self.pid))
        }
        fn process_age(&self, _: &str) -> Res<f64> {
            Ok(20.0 * 60.0)
        }
    }
    let _environment = own_environment();
    let chat = Delegating::delegated("claude");
    chat.calls_tool("kid1", 22); // the new window opened at 20 and no hook of it ran before 40
    chat.at(40);
    let window = Sleeper::start();
    let host = OpenedEarlier {
        pid: i64::from(window.pid()),
    };
    let payload = json!({"session_id": SESSION, "transcript_path": s(&chat.record)});
    refresh_binding(&open_here(&chat.sb), payload.as_object().unwrap(), &host).unwrap();
    assert_eq!(chat.sb.watch()["bound"]["opened"], json!(chat.sb.iso(20)));
    chat.ticks(45, 90);
    assert!(!chat.has_workers());
}
