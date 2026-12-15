//! Snapshots of the working directory before each message, for /undo and /diff (as Freehand's snapshots.py).
//!
//! Every folder gets one private git repository under ~/.flash/snapshots/<hash>/ whose work tree is the folder.
//! Before each message the files are committed there; /undo compares that checkpoint with the files now and puts
//! back what changed. Nothing is written to the project's own repository, index or branches; in a git repository
//! the private one borrows the project's object store, so committed files are not stored twice. Files the
//! project's .gitignore excludes are left out (and so not restored), and so are files over 1 MB.
//!
//! Some folders get no snapshots: the home folder, the root folder, and a folder outside any git repository with
//! more than MAX_FILES files. Copying one of those before each message took minutes and gigabytes, and the chat
//! looked frozen while it ran.

use crate::config::flash_home;
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

const LEFT_OUT: &str = "node_modules/\n.venv/\nvenv/\n__pycache__/\n*.pyc\n.mypy_cache/\n.pytest_cache/\n.ruff_cache/\n.tox/\n.DS_Store\ntarget/\n";
const MAX_FILE_BYTES: u64 = 1024 * 1024;
/// A folder outside any git repository with more files than this gets no snapshots.
const MAX_FILES: usize = 20_000;

/// Why snapshots are off in a folder (None: they are on) and whether the person was told.
type Off = (Option<String>, bool);
/// `Off` for each folder, worked out once per folder per run.
static OFF: Mutex<Option<HashMap<PathBuf, Off>>> = Mutex::new(None);

/// Why this folder gets no snapshots, or None when it does.
pub fn off_here(work: &Path) -> Option<String> {
    with_off(work, |e| e.0.clone())
}

/// Like `off_here`, but only the first time it is asked for this folder: for a one-time notice.
pub fn off_notice(work: &Path) -> Option<String> {
    with_off(work, |e| if e.1 { None } else { e.1 = true; e.0.clone() })
}

fn with_off<R>(work: &Path, f: impl FnOnce(&mut Off) -> R) -> R {
    let work = std::fs::canonicalize(work).unwrap_or_else(|_| work.to_path_buf());
    let home = std::env::var_os("HOME").and_then(|h| std::fs::canonicalize(h).ok());
    let mut g = OFF.lock().unwrap_or_else(|e| e.into_inner());
    let entry = g.get_or_insert_with(HashMap::new).entry(work.clone()).or_insert_with(|| (reason(&work, home.as_deref(), MAX_FILES), false));
    f(entry)
}

fn reason(work: &Path, home: Option<&Path>, max_files: usize) -> Option<String> {
    if work.parent().is_none() {
        return Some("this is the root folder".into());
    }
    if home == Some(work) {
        return Some("this is your home folder".into());
    }
    // A git repository's .gitignore already keeps out what is not the project's own.
    let in_git = Command::new("git").arg("-C").arg(work).args(["rev-parse", "--is-inside-work-tree"])
        .env_remove("GIT_DIR").env_remove("GIT_WORK_TREE").output().is_ok_and(|o| o.status.success());
    if in_git {
        return None;
    }
    (count_files(work, max_files + 1) > max_files).then(|| format!("this folder has more than {max_files} files"))
}

/// Files under `root`, without the folders LEFT_OUT names; stops counting at `stop_at`. Links are not followed.
fn count_files(root: &Path, stop_at: usize) -> usize {
    let skip: Vec<&str> = LEFT_OUT.lines().filter_map(|l| l.strip_suffix('/')).chain([".git"]).collect();
    let mut n = 0;
    let mut dirs = vec![root.to_path_buf()];
    while let Some(d) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            let Ok(t) = e.file_type() else { continue };
            if t.is_dir() {
                if !skip.iter().any(|s| e.file_name() == *s) {
                    dirs.push(e.path());
                }
            } else {
                n += 1;
                if n >= stop_at {
                    return n;
                }
            }
        }
    }
    n
}

/// A path as a pattern in a git exclude file that matches only itself.
fn exclude_line(path: &str) -> String {
    let mut s = String::from("/");
    for c in path.chars() {
        if matches!(c, '*' | '?' | '[' | '\\' | ' ') {
            s.push('\\');
        }
        s.push(c);
    }
    s.push('\n');
    s
}

pub struct Snapshots {
    git_dir: PathBuf,
    work: PathBuf,
    list: PathBuf, // <session>/snapshots.json
}

#[derive(Debug)]
pub struct Change {
    pub status: char, // A added since the checkpoint (undo removes it), M modified, D deleted
    pub path: String,
}

impl Snapshots {
    pub fn open(work: &Path, session_dir: &Path) -> Result<Snapshots> {
        if let Some(why) = off_here(work) {
            bail!("snapshots are off here: {why}");
        }
        let work = std::fs::canonicalize(work)?;
        let key = &crate::session::sha(work.display().to_string().as_bytes())[..16];
        let git_dir = flash_home().join("snapshots").join(key);
        let s = Snapshots { git_dir, work, list: session_dir.join("snapshots.json") };
        if !s.git_dir.join("HEAD").exists() {
            std::fs::create_dir_all(&s.git_dir)?;
            let init = Command::new("git").args(["init", "-q", "--bare"]).arg(&s.git_dir).env_remove("GIT_DIR").env_remove("GIT_WORK_TREE").output()?;
            if !init.status.success() {
                bail!("git init: {}", String::from_utf8_lossy(&init.stderr).trim());
            }
            s.git(&["config", "core.bare", "false"])?;
            std::fs::write(s.git_dir.join("work-tree"), s.work.display().to_string())?;
            // Borrow the project's objects: what it has committed is not stored again.
            if let Ok(o) = Command::new("git").arg("-C").arg(&s.work).args(["rev-parse", "--absolute-git-dir"]).output() {
                if o.status.success() {
                    let objects = PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()).join("objects");
                    std::fs::create_dir_all(s.git_dir.join("objects/info"))?;
                    std::fs::write(s.git_dir.join("objects/info/alternates"), format!("{}\n", objects.display()))?;
                }
            }
        }
        std::fs::create_dir_all(s.git_dir.join("info"))?;
        std::fs::write(s.git_dir.join("info/exclude"), LEFT_OUT)?;
        Ok(s)
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        let out = Command::new("git")
            .args(["-c", "core.fsmonitor=false", "-c", "core.quotePath=false", "-c", "user.name=flash",
                   "-c", "user.email=flash@localhost", "-c", "commit.gpgsign=false"])
            .env("GIT_DIR", &self.git_dir)
            .env("GIT_WORK_TREE", &self.work)
            .env("GIT_INDEX_FILE", self.git_dir.join("index"))
            .current_dir(&self.work)
            .args(args)
            .output()?;
        if !out.status.success() {
            bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Stage the work tree as it is now (big files left out) and return its tree id.
    fn tree_now(&self) -> Result<String> {
        // Big new files are excluded before adding: `git add` would otherwise copy each into the store first.
        let mut exclude = LEFT_OUT.to_string();
        for path in self.git(&["ls-files", "-o", "--exclude-standard", "-z"])?.split('\0').filter(|p| !p.is_empty()) {
            if self.work.join(path).metadata().is_ok_and(|m| m.len() > MAX_FILE_BYTES) {
                exclude.push_str(&exclude_line(path));
            }
        }
        std::fs::write(self.git_dir.join("info/exclude"), exclude)?;
        self.git(&["add", "-A", "."])?;
        let big = self.git(&["ls-files", "-s"])?;
        for line in big.lines() {
            if let Some((_, path)) = line.split_once('\t') {
                if self.work.join(path).metadata().map(|m| m.len() > MAX_FILE_BYTES).unwrap_or(false) {
                    let _ = self.git(&["rm", "-q", "--cached", "--", path]);
                }
            }
        }
        Ok(self.git(&["write-tree"])?.trim().to_string())
    }

    pub fn entries(&self) -> Vec<Value> {
        std::fs::read(&self.list).ok().and_then(|r| serde_json::from_slice::<Value>(&r).ok())
            .and_then(|v| v.as_array().cloned()).unwrap_or_default()
    }

    fn save(&self, entries: &[Value]) -> Result<()> {
        crate::session::write_json(&self.list, &Value::Array(entries.to_vec()))?;
        Ok(())
    }

    /// Commit the files as they are, before a message `label` is worked on.
    pub fn checkpoint(&self, label: &str) -> Result<String> {
        let tree = self.tree_now()?;
        let commit = self.git(&["commit-tree", &tree, "-m", label])?.trim().to_string();
        self.git(&["update-ref", &format!("refs/flash/{}", &commit[..12]), &commit])?; // keep it from gc
        let mut e = self.entries();
        e.push(json!({"commit": commit, "label": label.chars().take(80).collect::<String>(), "ts": crate::session::now()}));
        self.save(&e)?;
        Ok(commit)
    }

    pub fn changes_since(&self, commit: &str) -> Result<Vec<Change>> {
        let now = self.tree_now()?;
        let out = self.git(&["diff-tree", "-r", "--name-status", "--no-renames", commit, &now])?;
        Ok(out
            .lines()
            .filter_map(|l| l.split_once('\t'))
            .map(|(st, p)| Change { status: st.chars().next().unwrap_or('M'), path: p.to_string() })
            .collect())
    }

    pub fn diff_since(&self, commit: &str, path: Option<&str>) -> Result<String> {
        let now = self.tree_now()?;
        let mut args = vec!["diff-tree", "-r", "-p", "--no-renames", commit, now.as_str()];
        if let Some(p) = path {
            args.extend(["--", p]);
        }
        self.git(&args)
    }

    /// Put back the files a checkpoint had; remove those added since.
    pub fn restore(&self, commit: &str, changes: &[Change]) -> Result<usize> {
        let mut n = 0;
        for c in changes {
            if c.status == 'A' {
                let _ = std::fs::remove_file(self.work.join(&c.path));
            } else {
                self.git(&["checkout", commit, "--", &c.path])?;
            }
            n += 1;
        }
        Ok(n)
    }

    pub fn drop_last(&self) -> Result<()> {
        let mut e = self.entries();
        e.pop();
        self.save(&e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn undo_puts_files_back() {
        let base = std::env::temp_dir().join(format!("flash-snap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let work = base.join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::env::set_var("FLASH_HOME", base.join("home"));
        std::fs::write(work.join("a.txt"), "one").unwrap();
        std::fs::write(work.join("gone.txt"), "keep me").unwrap();
        let s = Snapshots::open(&work, &base).unwrap();
        let c = s.checkpoint("edit a").unwrap();
        std::fs::write(work.join("a.txt"), "two").unwrap();
        std::fs::write(work.join("new.txt"), "added").unwrap();
        std::fs::remove_file(work.join("gone.txt")).unwrap();
        let ch = s.changes_since(&c).unwrap();
        assert_eq!(ch.len(), 3);
        assert!(s.diff_since(&c, Some("a.txt")).unwrap().contains("+two"));
        s.restore(&c, &ch).unwrap();
        assert_eq!(std::fs::read_to_string(work.join("a.txt")).unwrap(), "one");
        assert_eq!(std::fs::read_to_string(work.join("gone.txt")).unwrap(), "keep me");
        assert!(!work.join("new.txt").exists());
        assert!(s.changes_since(&c).unwrap().is_empty());
    }

    #[test]
    fn no_snapshots_in_home_root_or_a_huge_folder() {
        let base = std::env::temp_dir().join(format!("flash-snap-off-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let small = base.join("small");
        std::fs::create_dir_all(small.join("node_modules")).unwrap();
        for i in 0..3 {
            std::fs::write(small.join(format!("{i}.txt")), "x").unwrap();
            std::fs::write(small.join("node_modules").join(format!("{i}.js")), "x").unwrap();
        }
        assert_eq!(reason(Path::new("/"), None, 5).as_deref(), Some("this is the root folder"));
        assert_eq!(reason(&small, Some(&small), 5).as_deref(), Some("this is your home folder"));
        assert_eq!(reason(&small, None, 5), None, "node_modules is not counted");
        assert_eq!(reason(&small, None, 2).as_deref(), Some("this folder has more than 2 files"));
    }

    #[test]
    fn big_files_are_never_copied() {
        let base = std::env::temp_dir().join(format!("flash-snap-big-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let work = base.join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::env::set_var("FLASH_HOME", base.join("home"));
        std::fs::write(work.join("small.txt"), "small").unwrap();
        std::fs::write(work.join("big [1] *.bin"), vec![7u8; (MAX_FILE_BYTES + 1) as usize]).unwrap();
        let s = Snapshots::open(&work, &base).unwrap();
        s.checkpoint("first").unwrap();
        let blob = |f: &str| s.git(&["hash-object", "--", f]).unwrap().trim().to_string();
        let stored = |id: &str| s.git(&["cat-file", "-e", id]).is_ok();
        assert!(stored(&blob("small.txt")));
        assert!(!stored(&blob("big [1] *.bin")), "the big file was copied into the snapshot store");
    }
}
