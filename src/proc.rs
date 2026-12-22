//! Child processes: Git queries, the environment probe, and the check runner.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;

use std::sync::mpsc;

use crate::error::{os_error_name, PmError, Res};
use crate::py::{
    eq_str, py_str, repr_str, strip, truthy, universal_newlines, utf8_error_text, Obj,
};
use crate::time::{now, seconds_between, stamp};
use crate::TOOL;

/// Whether a process with this id exists (a non-int or non-positive id does not).
pub fn alive(pid: Option<&Value>) -> bool {
    let Some(Value::Number(n)) = pid else {
        return false;
    };
    let Some(pid) = n.as_i64() else {
        return false;
    };
    if pid <= 0 || pid > i64::from(i32::MAX) {
        return false;
    }
    // SAFETY: kill with signal 0 only checks for the process; it sends nothing.
    let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
    if rc == 0 {
        return true;
    }
    std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Whether the error says that the process has ended.
pub fn is_gone(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::NotFound || err.raw_os_error() == Some(libc::ESRCH)
}

/// The `/proc` tree the process questions are put to.
#[derive(Clone, Debug)]
pub struct ProcTree {
    pub root: PathBuf,
}

impl Default for ProcTree {
    fn default() -> Self {
        ProcTree {
            root: PathBuf::from("/proc"),
        }
    }
}

impl ProcTree {
    /// The folders of the processes visible here.
    pub fn processes(&self) -> Res<Vec<PathBuf>> {
        let mut found = Vec::new();
        for entry in fs::read_dir(&self.root).map_err(|e| PmError::os(&e))? {
            let entry = entry.map_err(|e| PmError::os(&e))?;
            if entry
                .file_name()
                .as_encoded_bytes()
                .first()
                .is_some_and(u8::is_ascii_digit)
            {
                found.push(entry.path());
            }
        }
        Ok(found)
    }

    /// The pid namespace of this process; a sandbox has its own, where the numbers mean something else.
    pub fn pid_namespace(&self) -> Res<Option<String>> {
        match fs::read_link(self.root.join("self/ns/pid")) {
            Ok(link) => Ok(Some(link.to_string_lossy().into_owned())),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(PmError::os(&err)),
        }
    }

    /// The kernel's start time of a process, which tells a reused pid from the original one.
    pub fn process_start(&self, pid: &str) -> Res<Option<String>> {
        let text = match fs::read_to_string(self.root.join(pid).join("stat")) {
            Ok(text) => text,
            Err(err) if is_gone(&err) => return Ok(None),
            Err(err) => return Err(PmError::os(&err)),
        };
        let start = stat_field(&text, 19)
            .ok_or_else(|| PmError::Internal(format!("ValueError: {pid}: malformed stat")))?;
        Ok(Some(start.to_string()))
    }

    /// Seconds since a process started, from the start time [`ProcTree::process_start`] gave.
    pub fn process_age(&self, started: &str) -> Res<f64> {
        let malformed = |what: &str| PmError::Internal(format!("ValueError: malformed {what}"));
        let text = fs::read_to_string(self.root.join("uptime")).map_err(|e| PmError::os(&e))?;
        let uptime: f64 = text
            .split_whitespace()
            .next()
            .and_then(|word| word.parse().ok())
            .ok_or_else(|| malformed("uptime"))?;
        let ticks: f64 = started.parse().map_err(|_| malformed("start time"))?;
        // SAFETY: sysconf only reads a system constant.
        let per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) } as f64;
        Ok((uptime - ticks / per_second).max(0.0))
    }

    /// This process's number for a pid recorded inside another namespace, or None when it cannot be found.
    fn host_pid(&self, pid: &str, namespace: &str) -> Res<Option<String>> {
        for folder in self.processes()? {
            let status = fs::read_link(folder.join("ns/pid")).and_then(|link| {
                if link.as_os_str() == namespace {
                    fs::read_to_string(folder.join("status")).map(Some)
                } else {
                    Ok(None)
                }
            });
            let status = match status {
                Ok(Some(status)) => status,
                Ok(None) => continue,
                // it ended meanwhile, or belongs to someone else
                Err(err) if is_gone(&err) || err.kind() == std::io::ErrorKind::PermissionDenied => {
                    continue
                }
                Err(err) => return Err(PmError::os(&err)),
            };
            let innermost = status
                .lines()
                .find_map(|line| line.strip_prefix("NSpid:"))
                .and_then(|numbers| numbers.split_whitespace().last());
            if innermost == Some(pid) {
                return Ok(folder
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned()));
            }
        }
        Ok(None)
    }

    /// Whether a recorded process runs, or None when nobody can tell (which is not dead).
    pub fn record_alive(&self, record: Option<&Obj>) -> Res<Option<bool>> {
        let Some((record, pid)) =
            record.and_then(|r| Some((r, r.get("pid").filter(|pid| truthy(pid))?)))
        else {
            return Ok(None);
        };
        let mut pid = py_str(pid);
        if let Some(namespace) = record.get("pid_ns").and_then(Value::as_str) {
            if !namespace.is_empty() && self.pid_namespace()?.as_deref() != Some(namespace) {
                let Some(here) = self.host_pid(&pid, namespace)? else {
                    return Ok(None);
                };
                pid = here;
            }
        }
        let start = self.process_start(&pid)?;
        Ok(Some(start.is_some_and(
            |start| match record.get("pid_start") {
                None | Some(Value::Null) => true,
                recorded => eq_str(recorded, &start),
            },
        )))
    }
}

/// Field `index` of a `/proc/<pid>/stat` line, counted after the program name.
pub fn stat_field(text: &str, index: usize) -> Option<&str> {
    text.rsplit_once(')')?.1.split_whitespace().nth(index)
}

/// Host name as `uname().nodename`.
pub fn node_name() -> String {
    // SAFETY: uname fills the zeroed struct; the fields are NUL-terminated C strings.
    unsafe {
        let mut info: libc::utsname = std::mem::zeroed();
        if libc::uname(&mut info) != 0 {
            return String::new();
        }
        std::ffi::CStr::from_ptr(info.nodename.as_ptr())
            .to_string_lossy()
            .into_owned()
    }
}

pub enum Captured {
    Done {
        status: ExitStatus,
        stdout: String,
        stderr: String,
    },
    Timeout,
    Failed(std::io::Error),
}

/// What [`capture_bytes`] saw: the undecoded output.
pub enum CapturedBytes {
    Done {
        status: ExitStatus,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    Timeout,
    Failed(std::io::Error),
}

fn read_all(
    mut source: impl Read + Send + 'static,
    done: mpsc::Sender<()>,
) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = source.read_to_end(&mut buf);
        let _ = done.send(());
        buf
    })
}

/// The moment `seconds` from now, as the baseline's `monotonic() + seconds`
/// limit behaved: none for NaN, for infinity and past what an `Instant` holds
/// (the limit is never reached), now for zero and below.
pub fn deadline_after(seconds: f64) -> Option<Instant> {
    let start = Instant::now();
    if seconds.is_nan() {
        return None;
    }
    if seconds <= 0.0 {
        return Some(start);
    }
    Duration::try_from_secs_f64(seconds)
        .ok()
        .and_then(|d| start.checked_add(d))
}

fn wait_until(child: &mut Child, deadline: Option<Instant>) -> std::io::Result<Option<ExitStatus>> {
    let mut pause = Duration::from_millis(1);
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if let Some(limit) = deadline {
            if Instant::now() >= limit {
                return Ok(None);
            }
        }
        thread::sleep(pause);
        pause = (pause * 2).min(Duration::from_millis(50));
    }
}

/// Run a command with stdout and stderr captured; on timeout kill the child (not its group).
pub fn capture(command: Command, timeout: Duration) -> Captured {
    capture_input(command, None, timeout)
}

/// [`capture`] with `input` written to the child's stdin (then closed) when given.
/// Output is decoded leniently (invalid UTF-8 becomes U+FFFD).
pub fn capture_input(command: Command, input: Option<&str>, timeout: Duration) -> Captured {
    match capture_bytes(command, input, timeout) {
        CapturedBytes::Done {
            status,
            stdout,
            stderr,
        } => {
            let text = |b: &[u8]| universal_newlines(&String::from_utf8_lossy(b));
            Captured::Done {
                status,
                stdout: text(&stdout),
                stderr: text(&stderr),
            }
        }
        CapturedBytes::Timeout => Captured::Timeout,
        CapturedBytes::Failed(err) => Captured::Failed(err),
    }
}

/// `subprocess.run(..., capture_output=True, timeout=...)`: the time limit covers
/// the child's exit and the end of both pipes (a background grandchild holding a
/// pipe open runs into it). On timeout the child is killed and reaped; the
/// grandchildren are left alone, as the baseline left them.
pub fn capture_bytes(command: Command, input: Option<&str>, timeout: Duration) -> CapturedBytes {
    capture_bytes_input(command, input.map(str::as_bytes), timeout)
}

/// Like [`capture_bytes`], accepting arbitrary raw bytes on stdin.
pub fn capture_bytes_input(
    mut command: Command,
    input: Option<&[u8]>,
    timeout: Duration,
) -> CapturedBytes {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    if input.is_some() {
        command.stdin(Stdio::piped());
    }
    let deadline = Instant::now().checked_add(timeout);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) => return CapturedBytes::Failed(err),
    };
    let feeder = match (child.stdin.take(), input) {
        (Some(mut stdin), Some(raw)) => {
            let bytes = raw.to_vec();
            Some(thread::spawn(move || {
                let _ = stdin.write_all(&bytes);
            }))
        }
        _ => None,
    };
    let (tx, rx) = mpsc::channel();
    let out = child.stdout.take().map(|s| read_all(s, tx.clone()));
    let err = child.stderr.take().map(|s| read_all(s, tx.clone()));
    drop(tx);
    let mut open_pipes = usize::from(out.is_some()) + usize::from(err.is_some());
    let mut timed_out = false;
    while open_pipes > 0 {
        let waited = match deadline {
            Some(limit) => rx.recv_timeout(limit.saturating_duration_since(Instant::now())),
            None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
        };
        match waited {
            Ok(()) => open_pipes -= 1,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                timed_out = true;
                break;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    let waited = if timed_out {
        Ok(None)
    } else {
        wait_until(&mut child, deadline)
    };
    if let Some(feeder) = feeder {
        if !matches!(waited, Ok(Some(_))) {
            let _ = child.kill();
        }
        if !timed_out {
            let _ = feeder.join();
        }
    }
    match waited {
        Ok(Some(status)) => {
            let bytes = |h: Option<thread::JoinHandle<Vec<u8>>>| {
                h.and_then(|h| h.join().ok()).unwrap_or_default()
            };
            CapturedBytes::Done {
                status,
                stdout: bytes(out),
                stderr: bytes(err),
            }
        }
        Ok(None) => {
            let _ = child.kill();
            let _ = child.wait();
            CapturedBytes::Timeout // the reader threads end with the last writer
        }
        Err(err) => CapturedBytes::Failed(err),
    }
}

/// `text=True` decoding of captured output: strict UTF-8 with universal newlines,
/// stdout first; a bad byte is the baseline's uncaught `UnicodeDecodeError`.
fn decode_strict(bytes: &[u8]) -> Res<String> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Ok(universal_newlines(text)),
        Err(err) => Err(PmError::Internal(format!(
            "UnicodeDecodeError: {}",
            utf8_error_text(bytes, err)
        ))),
    }
}

/// A program that could not be started, named like the baseline's exception.
pub fn spawn_error(err: &std::io::Error, program: &str) -> PmError {
    let name = crate::error::os_error_name(err);
    PmError::Internal(format!("{name}: {}", spawn_error_text(err, program)))
}

/// `str(OSError)` as the baseline wrote it for a failed spawn: `[Errno N] text: 'program'`.
fn spawn_error_text(err: &std::io::Error, program: &str) -> String {
    match err.raw_os_error() {
        Some(code) => {
            // SAFETY: strerror returns a NUL-terminated static or thread-local message.
            let text = unsafe { std::ffi::CStr::from_ptr(libc::strerror(code)) }
                .to_string_lossy()
                .into_owned();
            format!("[Errno {code}] {text}: {}", repr_str(program))
        }
        None => err.to_string(),
    }
}

/// Exit code as the baseline reported it: a signal N is -N.
pub fn exit_code(status: ExitStatus) -> i64 {
    match status.code() {
        Some(code) => i64::from(code),
        None => -i64::from(status.signal().unwrap_or(0)),
    }
}

/// `git -C <root> <args>`: (exit code, unstripped stdout); a failure to run or a
/// timeout is (1, the exception text). Output that is not UTF-8 is an error.
pub fn git_raw(root: &Path, args: &[&str]) -> Res<(i64, String)> {
    let mut command = Command::new("git");
    command
        .arg("-C")
        .arg(root)
        .args(args.iter().map(|a| crate::jsonio::os_text(a)));
    match capture_bytes_input(command, None, Duration::from_secs(120)) {
        CapturedBytes::Done {
            status,
            stdout,
            stderr,
        } => {
            let out = decode_strict(&stdout)?;
            decode_strict(&stderr)?;
            Ok((exit_code(status), out))
        }
        CapturedBytes::Timeout => {
            let root = root.display().to_string();
            let argv: Vec<String> = ["git", "-C", root.as_str()]
                .into_iter()
                .chain(args.iter().copied())
                .map(repr_str)
                .collect();
            Ok((
                1,
                format!(
                    "Command '[{}]' timed out after 120 seconds",
                    argv.join(", ")
                ),
            ))
        }
        CapturedBytes::Failed(err) => Ok((1, spawn_error_text(&err, "git"))),
    }
}

/// `git -C <root> <args>`: (exit code, stripped stdout); a failure to run or a
/// timeout is (1, the exception text). Output that is not UTF-8 is an error.
pub fn git(root: &Path, args: &[&str]) -> Res<(i64, String)> {
    let (code, out) = git_raw(root, args)?;
    Ok((code, strip(&out).to_string()))
}

/// Compute a Git blob object ID from bytes via `git hash-object --stdin`.
pub fn git_blob_id(data: &[u8]) -> Res<String> {
    let mut command = Command::new("git");
    command.args(["hash-object", "--stdin"]);
    match capture_bytes_input(command, Some(data), Duration::from_secs(60)) {
        CapturedBytes::Done {
            status,
            stdout,
            stderr,
        } => {
            if !status.success() {
                let err_text = String::from_utf8_lossy(&stderr).trim().to_string();
                return Err(PmError::usage(format!(
                    "git hash-object failed: {err_text}"
                )));
            }
            let out = String::from_utf8_lossy(&stdout).trim().to_string();
            Ok(out)
        }
        CapturedBytes::Timeout => Err(PmError::usage("git hash-object timed out")),
        CapturedBytes::Failed(err) => Err(PmError::usage(format!("git hash-object failed: {err}"))),
    }
}

/// One environment probe line: its output, `exit <code>: <output>`, or `error: <name>`.
/// Output that is not UTF-8 is the baseline's uncaught `UnicodeDecodeError`.
pub fn probe(cmd: &str, cwd: &Path) -> Res<String> {
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(crate::jsonio::os_text(cmd))
        .current_dir(cwd)
        .stdin(Stdio::null());
    Ok(
        match capture_bytes(command, None, Duration::from_secs(60)) {
            CapturedBytes::Done {
                status,
                stdout,
                stderr,
            } => {
                let both = decode_strict(&stdout)? + &decode_strict(&stderr)?;
                let both = strip(&both);
                if status.success() {
                    both.to_string()
                } else {
                    format!("exit {}: {}", exit_code(status), both)
                }
            }
            CapturedBytes::Timeout => "error: TimeoutExpired".to_string(),
            CapturedBytes::Failed(err) => format!("error: {}", os_error_name(&err)),
        },
    )
}

pub struct Executed {
    pub exit_code: Option<i64>,
    pub error: Option<&'static str>,
    pub output: String,
    pub started: String,
    pub ended: String,
    pub seconds: f64,
}

fn spawn_in_session(
    cmd: &str,
    cwd: &Path,
    log: &File,
    extra_env: Option<&[(&str, &str)]>,
) -> std::io::Result<Child> {
    let mut command = Command::new("/bin/sh");
    command
        .arg("-c")
        .arg(crate::jsonio::os_text(cmd))
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone()?))
        .stderr(Stdio::from(log.try_clone()?));
    if let Some(vars) = extra_env {
        for (k, v) in vars {
            command.env(k, v);
        }
    }
    // SAFETY: runs in the forked child before exec; setsid is async-signal-safe and touches no
    // memory of the parent.
    unsafe {
        command.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    command.spawn()
}

/// Run one shell command in its own session, keep its output in `log_path`, and classify the end.
/// `timeout` is read as seconds once the command has started, as the baseline's
/// `wait(timeout)` did: a limit it could not read (an int beyond a float, a
/// non-number) is its error, and the started command is left running.
pub fn execute(
    cmd: &str,
    cwd: &Path,
    timeout: &serde_json::Value,
    log_path: &Path,
) -> crate::error::Res<Executed> {
    execute_with_env(cmd, cwd, timeout, log_path, None)
}

/// Like [`execute`], merging `extra_env` into the child process environment when given.
pub fn execute_with_env(
    cmd: &str,
    cwd: &Path,
    timeout: &serde_json::Value,
    log_path: &Path,
    extra_env: Option<&[(&str, &str)]>,
) -> crate::error::Res<Executed> {
    use crate::error::PmError;
    let os = |e: std::io::Error| PmError::os(&e);
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent).map_err(os)?;
    }
    let started = now()?;
    let mut code = None;
    let mut error = None;
    let log = File::create(log_path).map_err(os)?;
    match spawn_in_session(cmd, cwd, &log, extra_env) {
        Ok(mut child) => {
            let deadline = deadline_after(crate::py::seconds_of(timeout)?);
            match wait_until(&mut child, deadline).map_err(os)? {
                Some(status) => code = Some(exit_code(status)),
                None => {
                    // SAFETY: the child leads its own process group (setsid); kill only signals it.
                    unsafe {
                        libc::killpg(child.id() as libc::pid_t, libc::SIGKILL);
                    }
                    let _ = child.wait();
                    error = Some("timeout");
                }
            }
        }
        Err(err) => {
            drop(log);
            error = Some("spawn");
            let mut log = OpenOptions::new()
                .append(true)
                .create(true)
                .open(log_path)
                .map_err(os)?;
            writeln!(log, "[{TOOL}] could not start the command: {err}").map_err(os)?;
        }
    }
    let ended = now()?;
    if error.is_none() {
        if let Some(c) = code {
            if c < 0 || (128 < c && c <= 128 + 64) {
                error = Some("signal"); // the shell reports 128+N for a command killed by signal N
            } else if c == 126 || c == 127 {
                error = Some("not-found");
            }
        }
    }
    let output = fs::read(log_path)
        .map(|b| universal_newlines(&String::from_utf8_lossy(&b)))
        .unwrap_or_default();
    Ok(Executed {
        exit_code: if error == Some("timeout") { None } else { code },
        error,
        output,
        started: stamp(started),
        ended: stamp(ended),
        seconds: seconds_between(started, ended),
    })
}
