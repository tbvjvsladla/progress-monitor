//! What the watcher asks the machine: processes, the files they hold, other programs.

use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::campaign::Campaign;
use crate::commands::{open_hand_over, HeldPlace, Out};
use crate::error::{PmError, Res};
use crate::jsonio::os_text;
use crate::proc::{capture, exit_code, is_gone, spawn_error, stat_field, Captured, ProcTree};
use crate::py::{py_repr, Obj};

pub const CALL_TIMEOUT: Duration = Duration::from_secs(20);
/// As pid 1: `/proc` shows the sandbox only, not the chat window.
const SANDBOX_INITS: [&str; 2] = ["bwrap", "codex"];

/// The answers that depend on where the watcher runs. Tests give their own.
pub trait Host {
    /// The nearest ancestor of this process that is the harness program.
    fn harness_process(&self, harness: &str) -> Res<Option<i64>> {
        harness_ancestor(harness)
    }

    /// Whether a process of this user keeps the session record open; None when this process
    /// cannot tell. The other rollouts those processes hold are added to `others`.
    fn transcript_held(
        &self,
        path: &str,
        others: Option<&mut BTreeSet<String>>,
    ) -> Res<Option<bool>> {
        transcript_held(&ProcTree::default(), path, others)
    }

    /// Seconds since the process with this start time started.
    fn process_age(&self, started: &str) -> Res<f64> {
        ProcTree::default().process_age(started)
    }

    /// How long a program the watcher starts may take.
    fn call_timeout(&self) -> Duration {
        CALL_TIMEOUT
    }

    /// Ask a person about an item the workers could not move.
    fn ask_person(&self, camp: &mut Campaign, question: &str, place: HeldPlace<'_>) -> Out {
        open_hand_over(camp, "hang", question, place)
    }
}

/// The machine this process runs on.
pub struct System;

impl Host for System {}

fn harness_ancestor(harness: &str) -> Res<Option<i64>> {
    // SAFETY: getppid only reads the parent's process id.
    let mut pid = i64::from(unsafe { libc::getppid() });
    while pid > 1 {
        let folder = PathBuf::from(format!("/proc/{pid}"));
        let read = fs::read(folder.join("cmdline"))
            .and_then(|command| Ok((command, fs::read_to_string(folder.join("stat"))?)));
        let (command, status) = match read {
            Ok(found) => found,
            Err(err) if is_gone(&err) || err.kind() == ErrorKind::PermissionDenied => {
                return Ok(None)
            }
            Err(err) => return Err(PmError::os(&err)),
        };
        let names_harness = command.split(|byte| *byte == 0).take(2).any(|part| {
            Path::new(std::ffi::OsStr::from_bytes(part)).file_name() == Some(harness.as_ref())
        });
        if names_harness {
            return Ok(Some(pid));
        }
        pid = stat_field(&status, 1)
            .and_then(|parent| parent.parse().ok())
            .ok_or_else(|| PmError::Internal(format!("ValueError: {pid}: malformed stat")))?;
    }
    Ok(None)
}

/// The program name of a `/proc` entry, or an empty string once the process has ended.
fn process_name(folder: &Path) -> Res<String> {
    match fs::read(folder.join("comm")) {
        Ok(name) => Ok(String::from_utf8_lossy(&name).into_owned()),
        Err(err) if is_gone(&err) => Ok(String::new()),
        Err(err) => Err(PmError::os(&err)),
    }
}

/// Whether this process sits in a sandbox whose `/proc` cannot show other namespaces.
pub fn sandboxed(processes: &ProcTree) -> Res<bool> {
    let first = process_name(&processes.root.join("1"))?;
    Ok(SANDBOX_INITS.iter().any(|init| first.starts_with(init)))
}

/// The files a process holds open; a file closed while we look is left out.
fn open_files(folder: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut links = Vec::new();
    for entry in fs::read_dir(folder.join("fd"))? {
        match fs::read_link(entry?.path()) {
            Ok(link) => links.push(link),
            Err(err) if err.kind() == ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    Ok(links)
}

/// [`Host::transcript_held`] over the processes of this `/proc` tree.
pub fn transcript_held(
    processes: &ProcTree,
    path: &str,
    mut others: Option<&mut BTreeSet<String>>,
) -> Res<Option<bool>> {
    if fs::metadata(processes.root.join("1/comm")).is_err() || sandboxed(processes)? {
        return Ok(None);
    }
    let path = os_text(path);
    let target = fs::canonicalize(&path).unwrap_or_else(|_| PathBuf::from(&path));
    // SAFETY: getuid only reads the real user id.
    let me = unsafe { libc::getuid() };
    let (mut hidden, mut held) = (false, false);
    for folder in processes.processes()? {
        let links = match fs::metadata(&folder) {
            Ok(info) if info.uid() != me => continue,
            Ok(_) => open_files(&folder),
            Err(err) => Err(err),
        };
        let links = match links {
            Ok(links) => links,
            Err(err) if is_gone(&err) => continue, // the process ended while we looked
            Err(err) if err.kind() == ErrorKind::PermissionDenied => {
                hidden = hidden || process_name(&folder)?.starts_with("codex");
                continue;
            }
            Err(err) => return Err(PmError::os(&err)),
        };
        if !links.contains(&target) {
            continue;
        }
        held = true;
        let Some(others) = others.as_deref_mut() else {
            break;
        };
        others.extend(
            links
                .iter()
                .filter(|link| **link != target && is_rollout(link))
                .map(|link| crate::jsonio::path_text(link)),
        );
    }
    Ok(if held {
        Some(true)
    } else if hidden {
        None
    } else {
        Some(false)
    })
}

/// Whether the file is named like a Codex rollout (`rollout-*.jsonl`).
pub fn is_rollout(path: &Path) -> bool {
    path.file_name()
        .map(|name| name.to_string_lossy())
        .and_then(|name| {
            name.strip_prefix("rollout-")
                .map(|rest| rest.ends_with(".jsonl"))
        })
        .unwrap_or(false)
}

/// Whether a program of this name is on PATH.
pub fn has_program(name: &str) -> bool {
    std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|folder| {
            fs::metadata(folder.join(name))
                .is_ok_and(|info| info.is_file() && info.permissions().mode() & 0o111 != 0)
        })
    })
}

/// How a called program ended.
pub struct Finished {
    pub code: i64,
    pub stdout: String,
    pub stderr: String,
}

/// Run a program and wait for it; one that does not start or outlives `timeout` is an error.
pub fn call(words: &[String], folder: Option<&Path>, timeout: Duration) -> Res<Finished> {
    let [program, args @ ..] = words else {
        return Err(PmError::Internal("ValueError: an empty command".into()));
    };
    let mut command = Command::new(os_text(program));
    command.args(args.iter().map(|word| os_text(word)));
    if let Some(folder) = folder {
        command.current_dir(folder);
    }
    match capture(command, timeout) {
        Captured::Done {
            status,
            stdout,
            stderr,
        } => Ok(Finished {
            code: exit_code(status),
            stdout,
            stderr,
        }),
        Captured::Timeout => Err(PmError::Internal(format!(
            "TimeoutExpired: Command '{}' timed out after {} seconds",
            shown_words(words),
            timeout.as_secs_f64()
        ))),
        Captured::Failed(err) => Err(spawn_error(&err, program)),
    }
}

/// A command's words as the baseline's exceptions show them.
pub fn shown_words(words: &[String]) -> String {
    py_repr(&serde_json::Value::from(words.to_vec()))
}

/// `words` as owned strings, for [`call`].
pub fn owned(words: &[&str]) -> Vec<String> {
    words.iter().map(|word| (*word).to_string()).collect()
}

/// Whether the process of this record runs, None when nobody can tell.
pub fn record_alive(record: Option<&Obj>) -> Res<Option<bool>> {
    ProcTree::default().record_alive(record)
}
