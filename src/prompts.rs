//! The system prompt a session starts with, and the person's own versions of it:
//!   <project>/.flash/prompt.md   this folder (the repository root, or the folder itself outside a repository)
//!   ~/.flash/prompt.md           every folder
//!   the built-in prompt          otherwise
//! The first that exists and is approved wins. A prompt file is used only once the person approved its exact text:
//! `/prompt trust`, editing it with `/prompt edit`, or approving the model's command that changed it. A folder prompt
//! can arrive with a cloned repository, and the model could change a file in ways the command check does not see,
//! so a file changed any other way is not used until approved. The hashes are kept in ~/.flash/config.json: under
//! "projects" -> <folder> -> "prompt_sha", and "global_prompt_sha".
//! A session keeps its own copy (prompt.md in the session folder); `/restart` takes the current one again.

use crate::config::{flash_home, read_object};
use anyhow::Result;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub const BUILT_IN: &str = include_str!("prompt.md");

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Source {
    BuiltIn,
    Global(PathBuf),
    Folder(PathBuf),
}

impl Source {
    pub fn describe(&self) -> String {
        match self {
            Source::BuiltIn => "the built-in prompt".into(),
            Source::Global(p) => format!("your global prompt ({})", p.display()),
            Source::Folder(p) => format!("this folder's prompt ({})", p.display()),
        }
    }
}

/// The prompt a new session here would get, and the prompt files waiting for approval.
pub struct Resolved {
    pub source: Source,
    pub text: String,
    pub unapproved: Vec<PathBuf>,
}

/// The folder a prompt belongs to: the repository root, or the folder itself outside a repository.
pub fn project_root(workdir: &Path) -> PathBuf {
    std::process::Command::new("git")
        .arg("-C")
        .arg(workdir)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim()))
        .unwrap_or_else(|| workdir.to_path_buf())
}

pub fn folder_path(workdir: &Path) -> PathBuf {
    project_root(workdir).join(".flash").join("prompt.md")
}

pub fn global_path() -> PathBuf {
    flash_home().join("prompt.md")
}

// The functions below take Flash's home folder, so tests never change FLASH_HOME for the whole process.

fn hash(text: &str) -> String {
    crate::session::sha(text.as_bytes())
}

fn approved_sha(home: &Path, workdir: &Path, global: bool) -> Option<String> {
    let cfg = read_object(&home.join("config.json")).ok()?;
    if global {
        return cfg.get("global_prompt_sha")?.as_str().map(String::from);
    }
    cfg.get("projects")?.get(project_root(workdir).display().to_string())?.get("prompt_sha")?.as_str().map(String::from)
}

fn file_of(home: &Path, workdir: &Path, global: bool) -> PathBuf {
    if global { home.join("prompt.md") } else { folder_path(workdir) }
}

/// Whether a prompt file's current text is the one the person approved.
pub fn approved(workdir: &Path, global: bool) -> bool {
    approved_in(&flash_home(), workdir, global)
}

fn approved_in(home: &Path, workdir: &Path, global: bool) -> bool {
    match std::fs::read_to_string(file_of(home, workdir, global)) {
        Ok(text) => approved_sha(home, workdir, global).as_deref() == Some(hash(&text).as_str()),
        Err(_) => false,
    }
}

/// Approve a prompt file as it reads now.
pub fn approve(workdir: &Path, global: bool) -> Result<()> {
    approve_in(&flash_home(), workdir, global)
}

fn approve_in(home: &Path, workdir: &Path, global: bool) -> Result<()> {
    let text = std::fs::read_to_string(file_of(home, workdir, global))?;
    let path = home.join("config.json");
    let mut cfg = read_object(&path)?;
    if global {
        cfg.insert("global_prompt_sha".into(), json!(hash(&text)));
    } else {
        let projects = cfg.entry("projects").or_insert_with(|| json!({}));
        if !projects.is_object() {
            *projects = json!({});
        }
        let entry = projects.as_object_mut().unwrap().entry(project_root(workdir).display().to_string()).or_insert_with(|| json!({}));
        if !entry.is_object() {
            *entry = json!({});
        }
        entry.as_object_mut().unwrap().insert("prompt_sha".into(), json!(hash(&text)));
    }
    std::fs::create_dir_all(home)?;
    crate::session::write_json(&path, &Value::Object(cfg))?;
    Ok(())
}

/// The prompt files' current hashes (folder, global), to see whether a command changed one.
pub fn fingerprint(workdir: &Path) -> (Option<String>, Option<String>) {
    let h = |p: PathBuf| std::fs::read_to_string(p).ok().map(|t| hash(&t));
    (h(folder_path(workdir)), h(global_path()))
}

/// The prompt for a new session in `workdir`.
pub fn resolve(workdir: &Path) -> Resolved {
    resolve_in(&flash_home(), workdir)
}

fn resolve_in(home: &Path, workdir: &Path) -> Resolved {
    let mut unapproved = vec![];
    for global in [false, true] {
        let file = file_of(home, workdir, global);
        let Ok(text) = std::fs::read_to_string(&file) else { continue };
        if text.trim().is_empty() {
            continue;
        }
        if approved_in(home, workdir, global) {
            let source = if global { Source::Global(file) } else { Source::Folder(file) };
            return Resolved { source, text, unapproved };
        }
        unapproved.push(file);
    }
    Resolved { source: Source::BuiltIn, text: BUILT_IN.to_string(), unapproved }
}

/// Write the session's copy of the prompt from what is in effect now; says where it came from.
pub fn refresh_session(session_dir: &Path, workdir: &Path) -> Result<Resolved> {
    write_session(session_dir, resolve(workdir))
}

fn write_session(session_dir: &Path, r: Resolved) -> Result<Resolved> {
    std::fs::write(session_dir.join("prompt.md"), &r.text)?;
    std::fs::write(session_dir.join("prompt.source"), r.source.describe())?;
    Ok(r)
}

/// Where the session's prompt came from, as recorded when it was written.
pub fn session_source(session_dir: &Path) -> String {
    std::fs::read_to_string(session_dir.join("prompt.source")).unwrap_or_else(|_| "the built-in prompt".into())
}

/// The note shown when prompt files are waiting for approval.
pub fn unapproved_note(paths: &[PathBuf]) -> Option<String> {
    let list: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
    (!list.is_empty()).then(|| format!("not approved, so not used: {} · read it, then /prompt trust (or /prompt trust global) \
        and /restart to use it", list.join(", ")))
}

/// `flash prompt [show | path [--global]]`: for the person and for the model.
pub fn cmd(words: &[String]) -> Result<i32> {
    let workdir = std::env::current_dir()?;
    let global = words.iter().any(|w| w == "--global");
    match words.first().map(String::as_str) {
        None | Some("show") => {
            let r = resolve(&workdir);
            println!("in use for new sessions here: {}", r.source.describe());
            for (name, file, g) in [("this folder's prompt", folder_path(&workdir), false), ("global prompt", global_path(), true)] {
                let state = if !file.exists() { " (none)" } else if approved(&workdir, g) { " (approved)" } else { " (NOT approved: not used)" };
                println!("{name}: {}{state}", file.display());
            }
            println!("to change it: edit one of these files (start from `flash prompt print`), then /restart in the chat");
            Ok(0)
        }
        Some("path") => {
            println!("{}", if global { global_path() } else { folder_path(&workdir) }.display());
            Ok(0)
        }
        Some("print") => {
            print!("{}", resolve(&workdir).text);
            Ok(0)
        }
        Some(other) => anyhow::bail!("unknown: flash prompt {other}\nusage: flash prompt [show | path [--global] | print]"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_approved_prompt_files_are_used() {
        let base = std::env::temp_dir().join(format!("flash-prompts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (home, work) = (base.join("home"), base.join("work"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(work.join(".flash")).unwrap();

        assert_eq!(resolve_in(&home, &work).source, Source::BuiltIn);
        std::fs::write(home.join("prompt.md"), "global prompt").unwrap();
        let r = resolve_in(&home, &work);
        assert_eq!((r.source, r.unapproved.len()), (Source::BuiltIn, 1), "an unapproved global prompt is not used");
        approve_in(&home, &work, true).unwrap();
        assert_eq!(resolve_in(&home, &work).text, "global prompt");

        std::fs::write(work.join(".flash/prompt.md"), "folder prompt").unwrap();
        let r = resolve_in(&home, &work);
        assert_eq!(r.text, "global prompt", "an unapproved folder prompt is not used");
        assert_eq!(r.unapproved, vec![folder_path(&work)]);
        approve_in(&home, &work, false).unwrap();
        let r = resolve_in(&home, &work);
        assert_eq!((r.text.as_str(), r.unapproved.len()), ("folder prompt", 0));

        std::fs::write(work.join(".flash/prompt.md"), "folder prompt, changed").unwrap();
        assert_eq!(resolve_in(&home, &work).text, "global prompt", "a changed folder prompt needs approving again");
        std::fs::write(home.join("prompt.md"), "global prompt, changed").unwrap();
        assert_eq!(resolve_in(&home, &work).source, Source::BuiltIn, "so does a changed global one");

        let session = base.join("session");
        std::fs::create_dir_all(&session).unwrap();
        approve_in(&home, &work, false).unwrap();
        write_session(&session, resolve_in(&home, &work)).unwrap();
        assert_eq!(std::fs::read_to_string(session.join("prompt.md")).unwrap(), "folder prompt, changed");
        assert!(session_source(&session).starts_with("this folder's prompt"));
        let _ = std::fs::remove_dir_all(&base);
    }
}
