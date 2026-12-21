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
//!
//! A Windows drive under WSL (/mnt/c, ...) reads every file through the bridge to Windows, so the first snapshot
//! (which reads and hashes every file) took half a minute. There, git compares only size and modified time (what
//! Windows gives reliably), and the first snapshot starts from the project's own index, so only changed files are
//! read. Elsewhere nothing changes.

use crate::config::flash_home;
use anyhow::{bail, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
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
    if home == Some(work) || windows_home(work) {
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

/// Whether this runs under WSL (Windows Subsystem for Linux).
fn wsl() -> bool {
    cfg!(target_os = "linux")
        && (std::env::var_os("WSL_DISTRO_NAME").is_some()
            || std::fs::read_to_string("/proc/sys/kernel/osrelease").is_ok_and(|r| r.to_lowercase().contains("microsoft")))
}

/// Whether `work` is on a Windows drive seen from WSL (/mnt/c, a 9p or drvfs mount), where each file read is slow.
fn windows_drive(work: &Path) -> bool {
    wsl() && std::fs::read_to_string("/proc/self/mounts").is_ok_and(|m| windows_mount(&m, work))
}

/// Whether the mount holding `work` in a /proc/self/mounts listing is a Windows drive (9p or drvfs).
fn windows_mount(mounts: &str, work: &Path) -> bool {
    mounts
        .lines()
        .filter_map(|l| {
            let mut f = l.split(' ');
            let (_, at, kind) = (f.next()?, f.next()?, f.next()?);
            Some((at.replace("\\040", " "), kind))
        })
        .filter(|(at, _)| work.starts_with(at))
        .max_by_key(|(at, _)| at.len())
        .is_some_and(|(_, kind)| kind == "9p" || kind == "drvfs")
}

/// A Windows user folder seen from WSL (/mnt/c/Users/NAME): a home folder, though $HOME is elsewhere.
fn windows_home(work: &Path) -> bool {
    work.parent().and_then(|p| p.file_name()).is_some_and(|n| n == "Users") && windows_drive(work)
}

/// Marks a private index started from the project's, until a snapshot has been made with it.
const SEEDED: &str = "seeded";

/// Whether a file looks like text, as git decides: no NUL byte in its first 8000 bytes. One without a line end is
/// left out too: line-ending conversion cannot show in it.
fn is_text(path: &Path) -> bool {
    use std::io::Read;
    let mut head = vec![0u8; 8000];
    let Ok(n) = std::fs::File::open(path).and_then(|mut f| f.read(&mut head)) else { return false };
    let head = &head[..n];
    head.contains(&b'\n') && !head.contains(&0)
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
    // Held from the checkpoint through the final diff. A Git index lock alone cannot
    // prevent another session's edits from appearing in this turn's result.
    // None when opened only to look (/diff).
    lock: Option<std::fs::File>,
    git_dir: PathBuf,
    work: PathBuf,
    list: PathBuf, // <session>/snapshots.json
    slow: bool,    // a Windows drive under WSL: see the module note
}

#[derive(Debug)]
pub struct Change {
    pub status: char, // A added since the checkpoint (undo removes it), M modified, D deleted
    pub path: String,
}

/// Shown while a turn waits for another Flash turn in the same folder.
pub const WAITING: &str = "waiting for the other flash in this folder to finish its turn… (Esc stops)";
/// The error when the person stops that wait.
pub const STOPPED_WAITING: &str = "stopped while waiting for the other flash in this folder";
const BUSY: &str = "another flash is running a turn in this folder; try again when it finishes";

/// How to take the folder's turn lock.
enum Take<'a> {
    /// Fail at once if it is taken.
    Now,
    /// Wait for it; the flag stops the wait, the function says it is waiting.
    Wait(&'a AtomicBool, &'a dyn Fn()),
    /// Do not take it: only looking.
    Never,
}

impl Drop for Snapshots {
    fn drop(&mut self) {
        // Another thread may be spawning a process that briefly inherits the file.
        // Release ownership now so the next turn can start immediately.
        if let Some(lock) = &self.lock {
            let _ = lock.unlock();
        }
    }
}

impl Snapshots {
    /// Open for a turn or an undo: waits while another Flash turn holds this folder. `waiting` is called once
    /// when it starts to wait; `cancel` (Esc) stops the wait.
    pub fn open(work: &Path, session_dir: &Path, cancel: &AtomicBool, waiting: &dyn Fn()) -> Result<Snapshots> {
        if let Some(why) = off_here(work) {
            bail!("snapshots are off here: {why}");
        }
        Self::open_with(work, session_dir, windows_drive(work), &flash_home(), Take::Wait(cancel, waiting))
    }

    /// Open to change files outside a turn (/undo, /rewind): fails at once while another Flash turn holds this
    /// folder, since nothing watches Esc there.
    pub fn open_now(work: &Path, session_dir: &Path) -> Result<Snapshots> {
        if let Some(why) = off_here(work) {
            bail!("snapshots are off here: {why}");
        }
        Self::open_with(work, session_dir, windows_drive(work), &flash_home(), Take::Now)
    }

    /// Open only to look (/diff): no folder lock, so it works while another turn runs.
    pub fn view(work: &Path, session_dir: &Path) -> Result<Snapshots> {
        if let Some(why) = off_here(work) {
            bail!("snapshots are off here: {why}");
        }
        Self::open_with(work, session_dir, windows_drive(work), &flash_home(), Take::Never)
    }

    /// `open`, told whether the folder is a slow (Windows) drive.
    #[cfg(test)]
    fn open_as(work: &Path, session_dir: &Path, slow: bool, home: &Path) -> Result<Snapshots> {
        Self::open_with(work, session_dir, slow, home, Take::Now)
    }

    fn open_with(work: &Path, session_dir: &Path, slow: bool, home: &Path, take: Take) -> Result<Snapshots> {
        let work = std::fs::canonicalize(work)?;
        let key = &crate::session::sha(work.display().to_string().as_bytes())[..16];
        let git_dir = home.join("snapshots").join(key);
        std::fs::create_dir_all(&git_dir)?;
        let lock = match take {
            Take::Never => None,
            Take::Now | Take::Wait(..) => {
                let lock = std::fs::OpenOptions::new().create(true).append(true).open(git_dir.join("turn.lock"))?;
                let mut told = false;
                loop {
                    match lock.try_lock() {
                        Ok(()) => break,
                        Err(std::fs::TryLockError::WouldBlock) => match &take {
                            Take::Wait(cancel, waiting) => {
                                if cancel.load(Ordering::SeqCst) {
                                    bail!("{STOPPED_WAITING}");
                                }
                                if !told {
                                    waiting();
                                    told = true;
                                }
                                std::thread::sleep(std::time::Duration::from_millis(100));
                            }
                            _ => bail!("{BUSY}"),
                        },
                        Err(std::fs::TryLockError::Error(e)) => return Err(e.into()),
                    }
                }
                Some(lock)
            }
        };
        let s = Snapshots { lock, git_dir, work, list: session_dir.join("snapshots.json"), slow };
        if !s.git_dir.join("HEAD").exists() {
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
        if s.slow && !s.git_dir.join("index").exists() {
            s.seed_index();
        }
        Ok(s)
    }

    /// Start the index from the project's own, so the first snapshot reads only the files changed since the
    /// project's last `git status` or commit instead of every file. Kept only if a sample of its entries hash the
    /// same here: a Windows clone that converts line endings would otherwise snapshot the wrong bytes.
    fn seed_index(&self) {
        let ours = self.git_dir.join("index");
        let theirs = Command::new("git").arg("-C").arg(&self.work).args(["rev-parse", "--path-format=absolute", "--git-path", "index"])
            .env_remove("GIT_DIR").env_remove("GIT_WORK_TREE").env_remove("GIT_INDEX_FILE").output();
        let Ok(theirs) = theirs else { return };
        let theirs = PathBuf::from(String::from_utf8_lossy(&theirs.stdout).trim());
        if !theirs.is_file() || std::fs::copy(&theirs, &ours).is_err() {
            return;
        }
        if self.seed_matches() {
            let _ = std::fs::write(self.git_dir.join(SEEDED), "");
        } else {
            let _ = std::fs::remove_file(&ours);
        }
    }

    /// Whether the seeded index can be trusted here. Every object it names must be reachable through the borrowed
    /// object store (a sparse or partial clone names some that are not, and no tree could be written), and up to 16
    /// text files from it must hash here to the ids it records (a Windows clone that converts line endings records
    /// other bytes than are on disk; only text files show it, so only they are sampled).
    fn seed_matches(&self) -> bool {
        let Ok(listing) = self.git(&["ls-files", "-s", "-z"]) else { return false };
        let entries: Vec<(&str, &str)> = listing
            .split('\0')
            .filter_map(|l| l.split_once('\t'))
            .filter_map(|(meta, path)| Some((meta.split(' ').nth(1)?, path)))
            .collect();
        if entries.is_empty() {
            return true;
        }
        let ids: Vec<&str> = entries.iter().map(|(id, _)| *id).collect();
        if !self.git_in(&["cat-file", "--batch-check"], &ids.join("\n")).is_ok_and(|o| !o.contains(" missing")) {
            return false;
        }
        let mut sample: Vec<(&str, &str)> = vec![];
        for &(id, p) in entries.iter().step_by((entries.len() / 256).max(1)) {
            if sample.len() == 16 {
                break;
            }
            let path = self.work.join(p);
            if !p.contains('\n') && path.metadata().is_ok_and(|m| m.is_file() && m.len() <= MAX_FILE_BYTES) && is_text(&path) {
                sample.push((id, p));
            }
        }
        if sample.is_empty() {
            return false; // nothing to compare: start from scratch
        }
        let paths: Vec<&str> = sample.iter().map(|(_, p)| *p).collect();
        let Ok(hashed) = self.git_in(&["hash-object", "--stdin-paths"], &paths.join("\n")) else { return false };
        hashed.lines().count() == sample.len() && hashed.lines().zip(&sample).all(|(id, (want, _))| id.trim() == *want)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut c = Command::new("git");
        c.args(["-c", "core.fsmonitor=false", "-c", "core.quotePath=false", "-c", "user.name=flash",
                "-c", "user.email=flash@localhost", "-c", "commit.gpgsign=false"]);
        if self.slow {
            // Windows gives no stable inode, owner or change time, and every file looks executable.
            c.args(["-c", "core.checkStat=minimal", "-c", "core.trustctime=false", "-c", "core.filemode=false"]);
        }
        c.env("GIT_DIR", &self.git_dir)
            .env("GIT_WORK_TREE", &self.work)
            .env("GIT_INDEX_FILE", self.git_dir.join("index"))
            .current_dir(&self.work)
            .args(args);
        c
    }

    fn git(&self, args: &[&str]) -> Result<String> {
        self.git_in(args, "")
    }

    /// `git` with `input` on its standard input, written from another thread: a long input to a command that answers
    /// as it reads (cat-file) would otherwise fill both pipes and stall.
    fn git_in(&self, args: &[&str], input: &str) -> Result<String> {
        use std::io::Write;
        let mut child = self.command(args).stdin(std::process::Stdio::piped()).stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped()).spawn()?;
        let stdin = child.stdin.take();
        let out = std::thread::scope(|scope| {
            scope.spawn(move || {
                if let Some(mut w) = stdin {
                    let _ = w.write_all(input.as_bytes());
                }
            });
            child.wait_with_output()
        })?;
        if !out.status.success() {
            bail!("git {}: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// Each NUL-terminated record `git` prints, read as it comes: a big repository's file list is never held whole.
    fn each_path(&self, args: &[&str], mut f: impl FnMut(&str)) -> Result<()> {
        use std::io::BufRead;
        // Its errors are not read: a pipe nobody empties while stdout is read could stall it.
        let mut child = self.command(args).stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null()).spawn()?;
        let mut out = std::io::BufReader::new(child.stdout.take().expect("piped"));
        let mut rec = Vec::new();
        while out.read_until(0, &mut rec)? > 0 {
            if rec.last() == Some(&0) {
                rec.pop();
            }
            if !rec.is_empty() {
                f(&String::from_utf8_lossy(&rec));
            }
            rec.clear();
        }
        let status = child.wait()?;
        if !status.success() {
            bail!("git {} failed ({status})", args.join(" "));
        }
        Ok(())
    }

    /// Stage the work tree as it is now (big files left out) and return its tree id.
    fn tree_now(&self) -> Result<String> {
        // Big new files are excluded before adding: `git add` would otherwise copy each into the store first.
        let mut exclude = LEFT_OUT.to_string();
        self.each_path(&["ls-files", "-o", "--exclude-standard", "-z"], |path| {
            if self.work.join(path).metadata().is_ok_and(|m| m.len() > MAX_FILE_BYTES) {
                exclude.push_str(&exclude_line(path));
            }
        })?;
        std::fs::write(self.git_dir.join("info/exclude"), exclude)?;
        self.git(&["add", "-A", "."])?;
        let mut big = vec![];
        self.each_path(&["ls-files", "-s", "-z"], |entry| {
            if let Some((_, path)) = entry.split_once('\t') {
                if self.work.join(path).metadata().is_ok_and(|m| m.len() > MAX_FILE_BYTES) {
                    big.push(path.to_string());
                }
            }
        })?;
        for path in big {
            let _ = self.git(&["rm", "-q", "--cached", "--", &path]);
        }
        Ok(self.git(&["write-tree"])?.trim().to_string())
    }

    pub fn entries(&self) -> Vec<Value> {
        std::fs::read(&self.list).ok().and_then(|r| serde_json::from_slice::<Value>(&r).ok())
            .and_then(|v| v.as_array().cloned()).unwrap_or_default()
    }

    fn save(&self, entries: &[Value]) -> Result<()> {
        crate::session::write_json(&self.list, entries)?;
        Ok(())
    }

    /// Commit the files as they are, before a message `label` is worked on.
    pub fn checkpoint(&self, label: &str) -> Result<String> {
        self.checkpoint_for(label, "")
    }

    /// A checkpoint that also records `before`, a fingerprint of the conversation just before the message, so
    /// /rewind finds it even when the same words were sent twice (see `find_for`).
    pub fn checkpoint_for(&self, label: &str, before: &str) -> Result<String> {
        let seeded = self.git_dir.join(SEEDED);
        let tree = match self.tree_now() {
            // A seeded index the checks let through but git cannot use: drop it and read every file instead.
            Err(_) if seeded.exists() => {
                let _ = std::fs::remove_file(self.git_dir.join("index"));
                let _ = std::fs::remove_file(&seeded);
                self.tree_now()?
            }
            other => other?,
        };
        let _ = std::fs::remove_file(&seeded); // it worked: from now on the index is our own
        let commit = self.git(&["commit-tree", &tree, "-m", label])?.trim().to_string();
        self.git(&["update-ref", &format!("refs/flash/{}", &commit[..12]), &commit])?; // keep it from gc
        let mut e = self.entries();
        let mut entry = json!({"commit": commit, "label": label.chars().take(80).collect::<String>(), "ts": crate::session::now()});
        if !before.is_empty() {
            entry["before"] = json!(before);
        }
        e.push(entry);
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

/// The snapshot taken before a message: the one whose `before` fingerprint is the conversation up to that message.
/// When none has it (an older session, or the conversation was compacted or edited since), a snapshot whose label
/// is the message's start, only if exactly one has it: the same words sent twice give no answer rather than the
/// wrong files. The error says why nothing was found.
pub fn find_for(entries: &[Value], before: &str, message: &str) -> std::result::Result<usize, &'static str> {
    if let Some(i) = entries.iter().rposition(|e| e["before"].as_str() == Some(before)) {
        return Ok(i);
    }
    let label: String = message.chars().take(80).collect();
    let start: String = label.chars().take(40).collect();
    let same: Vec<usize> = (0..entries.len())
        .filter(|&i| entries[i]["label"].as_str().is_some_and(|l| !l.is_empty() && (label.starts_with(l) || l.starts_with(&start))))
        .collect();
    match same.as_slice() {
        [i] => Ok(*i),
        [] => Err("no snapshot found for that message"),
        _ => Err("more than one snapshot has that message's words, and the conversation changed since, so which one is not known"),
    }
}

#[cfg(test)]
mod find_tests {
    use super::find_for;
    use serde_json::json;

    #[test]
    fn the_same_words_twice_find_their_own_snapshot() {
        let entries = vec![
            json!({"commit": "c1", "label": "repeat", "before": "k0"}),
            json!({"commit": "c2", "label": "repeat", "before": "k1"}),
        ];
        assert_eq!(find_for(&entries, "k0", "repeat"), Ok(0), "the first message, not the last with those words");
        assert_eq!(find_for(&entries, "k1", "repeat"), Ok(1));
        // the conversation changed (compaction): the words alone are ambiguous, so nothing is restored
        assert!(find_for(&entries, "other", "repeat").is_err());
        // an older session without fingerprints: a label found once is used
        let old = vec![json!({"commit": "c1", "label": "make a file"}), json!({"commit": "c2", "label": "edit it"})];
        assert_eq!(find_for(&old, "x", "edit it"), Ok(1));
        assert_eq!(find_for(&old, "x", "ünïcödé ".repeat(10).as_str()), Err("no snapshot found for that message"));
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
        std::fs::write(work.join("a.txt"), "one").unwrap();
        std::fs::write(work.join("gone.txt"), "keep me").unwrap();
        let s = Snapshots::open_as(&work, &base, false, &base.join("home")).unwrap();
        let c = s.checkpoint("edit a").unwrap();
        assert!(Snapshots::open_as(&work.join("."), &base.join("other"), false, &base.join("home")).is_err());
        // /diff only looks: it opens while a turn holds the folder
        assert!(Snapshots::open_with(&work, &base.join("other"), false, &base.join("home"), Take::Never).is_ok());
        // a turn waits; Esc ends the wait, after saying once that it waits
        let (stop, said) = (AtomicBool::new(false), std::cell::Cell::new(0));
        let waiting = || {
            said.set(said.get() + 1);
            stop.store(true, Ordering::SeqCst);
        };
        let e = Snapshots::open_with(&work, &base.join("other"), false, &base.join("home"), Take::Wait(&stop, &waiting)).err().unwrap();
        assert_eq!((e.to_string().as_str(), said.get()), (STOPPED_WAITING, 1));
        drop(s);
        let s = Snapshots::open_as(&work, &base, false, &base.join("home")).unwrap();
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
        std::fs::write(work.join("small.txt"), "small").unwrap();
        std::fs::write(work.join("big [1] *.bin"), vec![7u8; (MAX_FILE_BYTES + 1) as usize]).unwrap();
        let s = Snapshots::open_as(&work, &base, false, &base.join("home")).unwrap();
        s.checkpoint("first").unwrap();
        let blob = |f: &str| s.git(&["hash-object", "--", f]).unwrap().trim().to_string();
        let stored = |id: &str| s.git(&["cat-file", "-e", id]).is_ok();
        assert!(stored(&blob("small.txt")));
        assert!(!stored(&blob("big [1] *.bin")), "the big file was copied into the snapshot store");
        // A file already in a snapshot that grows too big, under a name git would quote, is dropped from the next.
        std::fs::write(work.join("say \"hi\".txt"), "small").unwrap();
        s.checkpoint("second").unwrap();
        std::fs::write(work.join("say \"hi\".txt"), vec![8u8; (MAX_FILE_BYTES + 1) as usize]).unwrap();
        let c = s.checkpoint("third").unwrap();
        let files = s.git(&["ls-tree", "-r", "--name-only", &c]).unwrap();
        assert!(!files.contains("hi"), "{files}");
    }

    fn project(name: &str, files: &[(&str, &[u8])], config: &[(&str, &str)]) -> (PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("flash-snap-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let work = base.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let git = |args: &[&str]| {
            let o = Command::new("git").arg("-C").arg(&work).args(["-c", "user.name=t", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
                .args(args).env_remove("GIT_DIR").env_remove("GIT_WORK_TREE").env_remove("GIT_INDEX_FILE").output().unwrap();
            assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        };
        git(&["init", "-q"]);
        for (k, v) in config {
            git(&["config", k, v]);
        }
        for (f, body) in files {
            std::fs::write(work.join(f), body).unwrap();
        }
        git(&["add", "-A"]);
        git(&["commit", "-q", "-m", "first"]);
        (base, work)
    }

    #[test]
    fn a_slow_drive_starts_from_the_projects_index() {
        let (base, work) = project("seed", &[("a.txt", b"one\n"), ("b.txt", b"two\n")], &[]);
        let s = Snapshots::open_as(&work, &base, true, &base.join("home")).unwrap();
        assert!(s.git_dir.join("index").exists(), "the project's index was not used");
        let c = s.checkpoint("first").unwrap();
        std::fs::write(work.join("a.txt"), "changed\n").unwrap();
        let ch = s.changes_since(&c).unwrap();
        assert_eq!(ch.len(), 1, "{ch:?}");
        s.restore(&c, &ch).unwrap();
        assert_eq!(std::fs::read_to_string(work.join("a.txt")).unwrap(), "one\n");
    }

    #[test]
    fn a_seed_with_other_line_endings_is_dropped() {
        // The project stores LF for a CRLF file (as a Windows clone does); a snapshot must keep the bytes on disk.
        let crlf: &[u8] = b"one\r\ntwo\r\n";
        let (base, work) = project("crlf", &[("a.txt", crlf)], &[("core.autocrlf", "true")]);
        let s = Snapshots::open_as(&work, &base, true, &base.join("home")).unwrap();
        assert!(!s.git_dir.join("index").exists(), "a seed that hashes differently was kept");
        let c = s.checkpoint("first").unwrap();
        let stored = s.git(&["cat-file", "blob", &format!("{c}:a.txt")]).unwrap();
        assert_eq!(stored.as_bytes(), crlf);
    }

    #[test]
    fn line_ending_check_looks_past_binary_files() {
        // Old sampling (every other entry, 16 of them) saw only these binaries and kept the seed.
        let bin: Vec<(String, Vec<u8>)> = (0..40).map(|i| (format!("bin{i:02}"), vec![0u8, 1, 2, i as u8, b'\n'])).collect();
        let mut files: Vec<(&str, &[u8])> = bin.iter().map(|(n, b)| (n.as_str(), b.as_slice())).collect();
        let crlf: &[u8] = b"one\r\ntwo\r\n";
        files.push(("z.txt", crlf));
        let (base, work) = project("bin", &files, &[("core.autocrlf", "true")]);
        let s = Snapshots::open_as(&work, &base, true, &base.join("home")).unwrap();
        assert!(!s.git_dir.join("index").exists(), "a seed that stores other line endings was kept");
        let c = s.checkpoint("first").unwrap();
        assert_eq!(s.git(&["cat-file", "blob", &format!("{c}:z.txt")]).unwrap().as_bytes(), crlf);
    }

    /// An object id whose object is stored nowhere.
    fn missing_id(s: &Snapshots) -> String {
        s.git_in(&["hash-object", "--stdin"], "stored nowhere").unwrap().trim().to_string()
    }

    #[test]
    fn a_seed_naming_objects_not_here_is_dropped() {
        // As a sparse or partial clone: the index names a file whose object is not stored locally.
        let (base, work) = project("sparse", &[("a.txt", b"one\n")], &[]);
        let probe = Snapshots::open_as(&work, &base.join("probe"), false, &base.join("home")).unwrap();
        let ghost = missing_id(&probe);
        let o = Command::new("git").arg("-C").arg(&work).args(["update-index", "--add", "--cacheinfo", &format!("100644,{ghost},ghost.txt")])
            .env_remove("GIT_DIR").env_remove("GIT_WORK_TREE").env_remove("GIT_INDEX_FILE").output().unwrap();
        assert!(o.status.success());
        let git_dir = probe.git_dir.clone();
        drop(probe);
        let _ = std::fs::remove_dir_all(git_dir);
        let s = Snapshots::open_as(&work, &base, true, &base.join("home")).unwrap();
        assert!(!s.git_dir.join("index").exists(), "a seed naming a missing object was kept");
        s.checkpoint("first").unwrap();
    }

    #[test]
    fn a_seed_git_cannot_use_is_dropped_and_the_snapshot_still_made() {
        let (base, work) = project("heal", &[("a.txt", b"one\n")], &[]);
        let s = Snapshots::open_as(&work, &base, true, &base.join("home")).unwrap();
        assert!(s.git_dir.join(SEEDED).exists());
        let ghost = missing_id(&s);
        s.git(&["update-index", "--add", "--cacheinfo", &format!("100644,{ghost},ghost.txt")]).unwrap();
        let c = s.checkpoint("first").unwrap();
        assert!(!s.git_dir.join(SEEDED).exists());
        assert_eq!(s.git(&["ls-tree", "-r", "--name-only", &c]).unwrap().trim(), "a.txt");
    }

    #[test]
    fn windows_drives_are_told_by_their_mount() {
        let mounts = "/dev/sdc / ext4 rw 0 0\nC:\\134 /mnt/c 9p rw 0 0\nD: /mnt/my\\040drive drvfs rw 0 0\n";
        assert!(windows_mount(mounts, Path::new("/mnt/c/Users/me/project")));
        assert!(windows_mount(mounts, Path::new("/mnt/my drive/x")));
        assert!(!windows_mount(mounts, Path::new("/home/me/project")));
        assert!(!windows_mount(mounts, Path::new("/mnt/cdrom")), "a prefix of a name is not the mount");
    }
}
