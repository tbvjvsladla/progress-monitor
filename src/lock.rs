//! The instance lock: `flock` on `<instance>/.lock`, retried every 50 ms until a deadline.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use crate::error::{PmError, Res};
use crate::py::g_format;

thread_local! {
    static HELD_ROOT_LOCKS: RefCell<HashMap<PathBuf, (usize, LockGuard)>> =
        RefCell::new(HashMap::new());
}

/// Held while cross-campaign state is read and written; re-entrant on the same thread.
pub struct RootLockGuard {
    key: PathBuf,
}

impl Drop for RootLockGuard {
    fn drop(&mut self) {
        HELD_ROOT_LOCKS.with(|held| {
            let mut map = held.borrow_mut();
            let remove = match map.get_mut(&self.key) {
                Some((count, _)) => {
                    *count = count.saturating_sub(1);
                    *count == 0
                }
                None => false,
            };
            if remove {
                map.remove(&self.key);
            }
        });
    }
}

/// Take the campaigns root lock (`<base>/.lock`). Always acquire before any `Campaign::lock()`.
pub fn take_root(base: &Path, wait: Option<f64>) -> Res<RootLockGuard> {
    let key = crate::paths::resolve(base).unwrap_or_else(|_| base.to_path_buf());
    let reentered = HELD_ROOT_LOCKS.with(|held| {
        let mut map = held.borrow_mut();
        if let Some((count, _)) = map.get_mut(&key) {
            *count += 1;
            true
        } else {
            false
        }
    });
    if reentered {
        return Ok(RootLockGuard { key });
    }
    let wait = wait_seconds(wait)?;
    fs::create_dir_all(base).map_err(|e| PmError::os(&e))?;
    let path = base.join(".lock");
    let file = open(&path)?;
    let deadline = crate::proc::deadline_after(wait);
    loop {
        // SAFETY: the descriptor belongs to `file`, which outlives this call.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            let guard = LockGuard { file };
            HELD_ROOT_LOCKS.with(|held| {
                held.borrow_mut().insert(key.clone(), (1, guard));
            });
            return Ok(RootLockGuard { key });
        }
        if deadline.is_some_and(|limit| Instant::now() >= limit) {
            return Err(PmError::usage(format!(
                "{}: could not take the root lock in {}s",
                path.display(),
                g_format(wait)
            )));
        }
        thread::sleep(Duration::from_millis(50));
    }
}

/// Held while state is read and written; released when dropped.
pub struct LockGuard {
    file: File,
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        // SAFETY: the descriptor is owned by `self.file` and still open.
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

/// Seconds to wait: the argument, else `PM_LOCK_WAIT_S` (default 30) read as
/// the baseline's `float()` reads a string.
pub fn wait_seconds(wait: Option<f64>) -> Res<f64> {
    if let Some(w) = wait {
        return Ok(w);
    }
    let text = std::env::var("PM_LOCK_WAIT_S").unwrap_or_else(|_| "30".to_string());
    crate::py::py_float(&text).ok_or_else(|| {
        PmError::Internal(format!(
            "ValueError: could not convert string to float: {}",
            crate::py::repr_str(&text)
        ))
    })
}

fn open(path: &Path) -> Res<File> {
    OpenOptions::new()
        .append(true)
        .read(true)
        .create(true)
        .open(path)
        .map_err(|e| PmError::os(&e))
}

/// The lock on this file if nobody holds it now.
pub fn try_take(path: &Path) -> Res<Option<LockGuard>> {
    let file = open(path)?;
    // SAFETY: the descriptor belongs to `file`, which outlives this call.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
        return Ok(Some(LockGuard { file }));
    }
    let err = std::io::Error::last_os_error();
    if err.kind() == std::io::ErrorKind::WouldBlock {
        Ok(None)
    } else {
        Err(PmError::os(&err))
    }
}

pub fn take(dir: &Path, wait: Option<f64>) -> Res<LockGuard> {
    let wait = wait_seconds(wait)?;
    let path = dir.join(".lock");
    let file = open(&path)?;
    let deadline = crate::proc::deadline_after(wait);
    loop {
        // SAFETY: the descriptor belongs to `file`, which outlives this call.
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            return Ok(LockGuard { file });
        }
        if deadline.is_some_and(|limit| Instant::now() >= limit) {
            return Err(PmError::usage(format!(
                "{}: could not take the lock in {}s",
                path.display(),
                g_format(wait)
            )));
        }
        thread::sleep(Duration::from_millis(50));
    }
}
