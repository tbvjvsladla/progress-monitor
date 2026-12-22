//! The systemd user units that call the watcher, and the cron line for a machine without systemd.

use std::fs;
use std::path::PathBuf;

use serde_json::Value;

use crate::campaign::Campaign;
use crate::cli::Args;
use crate::commands::Out;
use crate::error::{PmError, Res};
use crate::jsonio::{os_text, path_text};
use crate::py::{obj, Obj};
use crate::watch::host::has_program;
use crate::watch::live::systemctl;
use crate::watch::session::user_home;
use crate::watch::state::{config, editing, load_state, Fields};
use crate::watch::tick::skip_reason;
use crate::watch::worker::{
    chosen_harness, passed_environment, shell_joined, shell_quoted, worker_permission,
};
use crate::watch::HARNESSES;

/// How much of the end of an instance's path a unit name keeps.
const SLUG_CHARS: usize = 200;

/// The instance's full path as a unit name part, so two projects never share a unit.
pub fn unit_slug(camp: &Campaign) -> String {
    let path = path_text(&camp.dir);
    let words: Vec<&str> = path
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .collect();
    let slug = words.join("-");
    slug[slug.len().saturating_sub(SLUG_CHARS)..].to_string()
}

fn unit_base(camp: &Campaign) -> String {
    format!("pm-watch-{}", unit_slug(camp))
}

/// The name of the timer unit of this campaign.
pub fn timer_name(camp: &Campaign) -> String {
    format!("{}.timer", unit_base(camp))
}

pub fn unit_folder() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .filter(|folder| !folder.is_empty())
        .map_or_else(|| user_home().join(".config"), PathBuf::from)
        .join("systemd/user")
}

fn tick_command(camp: &Campaign, action: &str) -> Vec<String> {
    let instance = camp.dir.file_name().unwrap_or_default();
    vec![
        path_text(&camp.paths.exe),
        "--campaigns".to_string(),
        path_text(&camp.base),
        "watch".to_string(),
        action.to_string(),
        "--instance".to_string(),
        path_text(instance.as_ref()),
    ]
}

/// Words quoted for a systemd unit file.
fn unit_quoted(words: &[String]) -> String {
    let quoted: Vec<String> = words
        .iter()
        .map(|word| {
            let escaped = word
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('%', "%%");
            format!("\"{escaped}\"")
        })
        .collect();
    quoted.join(" ")
}

/// The unit files of this campaign: `(name, text)`.
fn unit_files(camp: &Campaign) -> Res<[(String, String); 3]> {
    let name = unit_base(camp);
    let repo = path_text(&camp.paths.repo);
    let mut environment: Vec<String> = passed_environment()
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    environment.push(format!("PM_PROJECT_ROOT={repo}"));
    let common = format!(
        "Type=oneshot\nEnvironment={}\nWorkingDirectory={repo}\n",
        unit_quoted(&environment)
    );
    let start = |action: &str| unit_quoted(&tick_command(camp, action));
    let seconds = config(camp)?.tick_s as i64;
    Ok([
        (
            format!("{name}.service"),
            format!(
                "[Unit]\nDescription=progress-monitor tick\nOnFailure={name}-alert.service\n\n\
                 [Service]\n{common}ExecStart={}\nTimeoutStartSec=60\n",
                start("tick")
            ),
        ),
        (
            format!("{name}-alert.service"),
            format!(
                "[Unit]\nDescription=progress-monitor tick failed\n\n\
                 [Service]\n{common}ExecStart={}\n",
                start("alert")
            ),
        ),
        (
            format!("{name}.timer"),
            format!(
                "[Unit]\nDescription=progress-monitor timer\n\n[Timer]\nOnActiveSec=1min\n\
                 OnUnitActiveSec={seconds}s\nAccuracySec=15s\n\n[Install]\nWantedBy=timers.target\n"
            ),
        ),
    ])
}

fn cron_line(camp: &Campaign) -> Res<String> {
    let minutes = ((config(camp)?.tick_s / 60.0).floor() as i64).max(1);
    Ok(format!(
        "*/{minutes} * * * * PM_PROJECT_ROOT={} {}",
        shell_quoted(&path_text(&camp.paths.repo)),
        shell_joined(&tick_command(camp, "tick"))
    ))
}

/// What a worker of this campaign may do, with a warning when it may not write.
fn permission_report(camp: &mut Campaign) -> Res<Obj> {
    let state = load_state(camp)?;
    let bound = state.part("bound").and_then(|bound| bound.text("harness"));
    let harness = match chosen_harness(camp)?.or_else(|| bound.map(String::from)) {
        Some(harness) if HARNESSES.contains(&harness.as_str()) => harness,
        _ => {
            let warning = "작업자의 하네스가 정해지지 않았다(watch bind 또는 watch.worker.harness)";
            return Ok(obj([
                ("worker_permission", Value::Null),
                ("warning", Value::from(warning)),
            ]));
        }
    };
    let value = worker_permission(camp, &harness)?;
    let cannot_write = match (harness.as_str(), value.as_deref()) {
        ("agy", _) | (_, Some("read-only")) => true,
        ("claude", value) => matches!(value, None | Some("default")),
        _ => false,
    };
    let fix = if harness == "agy" {
        "agy는 실행기가 권한을 정하지 못하니 agy의 설정에서 쓰기를 허용한다"
    } else {
        "`policy set --worker-permission`으로 정한다"
    };
    let permission = obj([
        ("harness", Value::from(harness)),
        (
            "value",
            Value::from(value.unwrap_or("harness-default".into())),
        ),
    ]);
    let mut report = obj([("worker_permission", Value::Object(permission))]);
    if cannot_write {
        report.set(
            "warning",
            format!("이 권한으로는 작업자가 파일을 쓰지 못할 수 있다. {fix}"),
        );
    }
    Ok(report)
}

/// `systemctl --user <args>`, refusing the command when it fails.
fn run_systemctl(args: &[&str], refusal: &str) -> Res<()> {
    match systemctl(args)? {
        None => Ok(()),
        Some(error) => Err(PmError::refused(
            refusal,
            vec![("error", Value::from(error))],
        )),
    }
}

pub fn cmd_install(camp: &mut Campaign, args: &Args) -> Out {
    if !has_program("systemctl") {
        let note =
            "systemd가 없다. 이 줄을 crontab에 직접 더한다. 백그라운드 작업자는 뜨지 않는다.";
        return Ok(obj([
            ("ok", Value::Bool(true)),
            ("mode", Value::from("manual")),
            ("cron", Value::from(cron_line(camp)?)),
            ("note", Value::from(note)),
        ]));
    }
    let (folder, files) = (unit_folder(), unit_files(camp)?);
    let permission = permission_report(camp)?;
    let report = |mode: &str, units: Value| {
        let mut report = obj([
            ("ok", Value::Bool(true)),
            ("mode", Value::from(mode)),
            ("folder", Value::from(path_text(&folder))),
            ("units", units),
        ]);
        report.extend(permission);
        report
    };
    if !args.flag("--apply") {
        let texts = files.map(|(name, text)| (name, Value::from(text)));
        return Ok(report("dry-run", Value::Object(obj(texts))));
    }
    if skip_reason(camp)?.is_some() {
        return Err(PmError::refused("not-open", vec![]));
    }
    fs::create_dir_all(&folder).map_err(|e| PmError::os(&e))?;
    for (name, text) in &files {
        fs::write(folder.join(name), os_text(text)).map_err(|e| PmError::os(&e))?;
    }
    run_systemctl(&["daemon-reload"], "install-failed")?;
    run_systemctl(&["enable", "--now", &timer_name(camp)], "install-failed")?;
    editing(camp, |_, _| Ok(()))?; // from now on the campaign has a watch state
    let mut names = files.map(|(name, _)| name);
    names.sort();
    Ok(report("apply", Value::from(names.to_vec())))
}

pub fn cmd_uninstall(camp: &mut Campaign, args: &Args) -> Out {
    let folder = unit_folder();
    let mut present: Vec<String> = unit_files(camp)?
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| folder.join(name).is_file())
        .collect();
    present.sort();
    if !args.flag("--apply") {
        return Ok(obj([
            ("ok", Value::Bool(true)),
            ("mode", Value::from("dry-run")),
            ("folder", Value::from(path_text(&folder))),
            ("units", Value::from(present)),
        ]));
    }
    if !present.is_empty() {
        run_systemctl(&["disable", "--now", &timer_name(camp)], "uninstall-failed")?;
        for name in &present {
            fs::remove_file(folder.join(name)).map_err(|e| PmError::os(&e))?;
        }
        run_systemctl(&["daemon-reload"], "uninstall-failed")?;
    }
    Ok(obj([
        ("ok", Value::Bool(true)),
        ("mode", Value::from("apply")),
        ("removed", Value::from(present)),
    ]))
}
