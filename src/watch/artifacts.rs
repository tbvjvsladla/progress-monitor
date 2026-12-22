//! What counts as progress: changed files (weak) and executor records of real work (strong).

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use crate::campaign::Campaign;
use crate::error::{PmError, Res};
use crate::jsonio::{os_text, path_text};
use crate::paths::{join, resolve};
use crate::proc::git;
use crate::py::{eq_str, list_or_empty, need, py_str, repr_str, Obj};
use crate::watch::host::{call, owned, shown_words, CALL_TIMEOUT};
use crate::watch::state::watch_settings;

/// Files of a campaign that change without any work being done.
const EXCLUDED: [&str; 4] = ["cell.md", "journey.jsonl", "monitor.json", "briefing.md"];

/// Everything below a folder, sorted by path; links to folders are not entered, and a
/// missing folder holds nothing.
pub fn tree(folder: &Path) -> Res<Vec<PathBuf>> {
    let mut found = Vec::new();
    let mut open = vec![folder.to_path_buf()];
    while let Some(folder) = open.pop() {
        let entries = match fs::read_dir(&folder) {
            Ok(entries) => entries,
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::NotFound | ErrorKind::NotADirectory | ErrorKind::PermissionDenied
                ) =>
            {
                continue
            }
            Err(err) => return Err(PmError::os(&err)),
        };
        for entry in entries {
            let entry = entry.map_err(|e| PmError::os(&e))?;
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                open.push(entry.path());
            }
            found.push(entry.path());
        }
    }
    found.sort();
    Ok(found)
}

fn is_excluded(rel: &Path) -> bool {
    let name = rel.file_name().unwrap_or_default().to_string_lossy();
    EXCLUDED.contains(&&*name)
        || name.starts_with("watch")
        || rel.components().any(|part| {
            part == Component::Normal("logs".as_ref())
                || part == Component::Normal("__pycache__".as_ref())
        })
}

/// Size and modification time of files, by path.
#[derive(Default)]
struct Marks(BTreeMap<String, Value>);

impl Marks {
    /// A file that is gone leaves no mark.
    fn add(&mut self, path: &Path) -> Res<()> {
        match fs::symlink_metadata(path) {
            Ok(info) => {
                let modified = info.mtime() * 1_000_000_000 + info.mtime_nsec();
                let mark = vec![Value::from(info.size()), Value::from(modified)];
                self.0.insert(path_text(path), Value::Array(mark));
                Ok(())
            }
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
            Err(err) => Err(PmError::os(&err)),
        }
    }
}

/// The changed and untracked files of the target's repository, outside the campaigns folder.
fn add_target_changes(camp: &Campaign, marks: &mut Marks) -> Res<()> {
    let (code, top) = git(&camp.root, &["rev-parse", "--show-toplevel"])?;
    if code != 0 {
        return Ok(());
    }
    let root = path_text(&camp.root);
    let command = owned(&[
        "git",
        "-C",
        &root,
        "status",
        "--porcelain",
        "-z",
        "--no-renames",
        "--untracked-files=all",
    ]);
    let done = call(&command, None, CALL_TIMEOUT)?;
    if done.code != 0 {
        return Err(PmError::Internal(format!(
            "CalledProcessError: Command '{}' returned non-zero exit status {}.",
            shown_words(&command),
            done.code
        )));
    }
    let base = resolve(&camp.base).map_err(PmError::Internal)?;
    for entry in done.stdout.split('\0') {
        let Some(name) = entry.get(3..).filter(|name| !name.is_empty()) else {
            continue;
        };
        let path = join(Path::new(&top), name);
        if !resolve(&path)
            .map_err(PmError::Internal)?
            .starts_with(&base)
        {
            marks.add(&path)?;
        }
    }
    Ok(())
}

/// The paths the campaign declares as signs of progress (`watch.artifacts`).
fn add_declared(camp: &Campaign, marks: &mut Marks) -> Res<()> {
    let project = camp.base.parent().unwrap_or(Path::new("/"));
    for declared in list_or_empty(watch_settings(camp)?.get("artifacts"))? {
        let start = join(project, &os_text(&py_str(&declared)));
        let paths = if start.is_file() {
            vec![start]
        } else {
            tree(&start)?
        };
        for path in paths.into_iter().filter(|path| path.is_file()) {
            let rel = path.strip_prefix(project).map_err(|_| {
                PmError::Internal(format!(
                    "ValueError: {} is not in the subpath of {}",
                    repr_str(&path_text(&path)),
                    repr_str(&path_text(project))
                ))
            })?;
            if !is_excluded(rel) {
                marks.add(&path)?;
            }
        }
    }
    Ok(())
}

/// Size and modification time of every file whose change counts as weak progress.
pub fn weak_signature(camp: &mut Campaign) -> Res<Obj> {
    let mut marks = Marks::default();
    add_target_changes(camp, &mut marks)?;
    for cell in camp.cells()? {
        let name = py_str(need(&cell, "cell")?);
        let folder = camp.dir.join("cells").join(os_text(&name));
        for path in tree(&folder)?.into_iter().filter(|path| path.is_file()) {
            let rel = path.strip_prefix(&folder).unwrap_or(&path);
            if !is_excluded(rel) && !rel.starts_with("phases") {
                marks.add(&path)?;
            }
        }
    }
    add_declared(camp, &mut marks)?;
    Ok(marks.0.into_iter().collect())
}

/// Records of work that was really done: passed phases, executed checks, reviews, commits.
pub fn strong_tokens(camp: &mut Campaign) -> Res<Vec<String>> {
    let mut tokens = Vec::new();
    let shown = |record: &Obj, key: &str| record.get(key).map_or("None".to_string(), py_str);
    for cell in camp.cells()? {
        let name = py_str(need(&cell, "cell")?);
        for phase in camp.phases() {
            let data = camp.phase(&name, &phase)?;
            if eq_str(Some(need(&data, "state")?), "done") {
                tokens.push(format!("phase:{name}/{phase}/{}", shown(&data, "attempt")));
            }
        }
    }
    for receipt in camp.all_receipts()? {
        if eq_str(receipt.get("result"), "PASS") || eq_str(receipt.get("result"), "FAIL") {
            tokens.push(format!("receipt:{}", shown(&receipt, "_path")));
        }
    }
    for review in camp.events_named("review")? {
        tokens.push(format!(
            "review:{}:{}",
            shown(&review, "cell"),
            shown(&review, "utc")
        ));
    }
    let (code, head) = git(&camp.root, &["rev-parse", "--verify", "--quiet", "HEAD"])?;
    if code == 0 && !head.is_empty() {
        tokens.push(format!("commit:{head}"));
    }
    tokens.sort();
    Ok(tokens)
}
