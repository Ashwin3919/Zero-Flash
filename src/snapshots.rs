//! Snapshots of the working directory before each message, for /undo and /diff (as Freehand's snapshots.py).
//!
//! Every folder gets one private git repository under ~/.flash/snapshots/<hash>/ whose work tree is the folder.
//! Before each message the files are committed there; /undo compares that checkpoint with the files now and puts
//! back what changed. Nothing is written to the project's own repository, index or branches; in a git repository
//! the private one borrows the project's object store, so committed files are not stored twice. Files the
//! project's .gitignore excludes are left out (and so not restored).

use crate::config::flash_home;
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

const LEFT_OUT: &str = "node_modules/\n.venv/\nvenv/\n__pycache__/\n*.pyc\n.mypy_cache/\n.pytest_cache/\n.ruff_cache/\n.tox/\n.DS_Store\ntarget/\n";
const MAX_FILE_BYTES: u64 = 1024 * 1024;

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
}
