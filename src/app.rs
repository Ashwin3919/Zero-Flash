//! The application layer every front end shares (chat, `-p`, ACP, web, `flash sub`): open a session and build its
//! agent, and put the person's messages into it. Front ends call these; they never assemble an agent themselves.

use crate::agent::Agent;
use crate::config::{flash_home, read_object, Config};
use crate::session::{self, Meta};
use crate::{context, hooks, snapshots, ui};
use anyhow::{Context, Result};
use serde_json::{json, Map, Value};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

/// Added to the prompt in an interactive session, as Freehand does.
const INTERACTIVE: &str = "\n\nThis is an interactive session with a person. A reply without a tool call ends your turn \
and is shown to them; their next message continues the session.";

/// Keys of ~/.flash/config.json that describe the person, not a session: never copied into one.
pub const PERSONAL_KEYS: &[&str] = &["hooks", "mcp_servers", "theme", "vim", "show_thinking", "projects"];

/// Which session to open and how.
pub struct Launch<'a> {
    pub dir: &'a Path,
    /// Continue the session saved in `dir` (its own config.json only) instead of starting one.
    pub resuming: bool,
    /// Command-line settings: they win over every file.
    pub overrides: &'a Map<String, Value>,
    /// A person is there to answer: the interactive prompt, and progress updates unless turned off.
    pub interactive: bool,
}

/// Open (or create) a session directory and build its agent.
pub fn open_session(launch: &Launch, ui: ui::Display, cancel: Arc<AtomicBool>) -> Result<Agent> {
    std::fs::create_dir_all(launch.dir)?;
    let mut s = session::Session::open(launch.dir)?;
    s.lock()?;
    let cfg = session_config(&s.dir, launch)?;
    session::write_json(&s.dir.join("config.json"), &cfg.to_json())?;
    let workdir = cfg.workdir();
    let (prompt, waiting) = session_prompt(&s.dir, &workdir, launch.interactive)?;
    let mut agent = Agent::new(s, cfg, &prompt, cancel, ui)?;
    if let Some(note) = crate::prompts::unapproved_note(&waiting) {
        agent.ui.info(&note);
    }
    if launch.resuming {
        agent.resume()?;
    } else {
        agent.session.log(&format!(
            "start: model={} provider={} effort={}",
            agent.cfg.model(),
            agent.provider_name(),
            agent.cfg.str("reasoning_effort").unwrap_or_default()
        ));
        hooks::run(
            "on_session_start",
            json!({"session": agent.session.dir.display().to_string(), "cwd": workdir.display().to_string(), "model": agent.cfg.model()}),
            &workdir,
            false,
        );
    }
    Ok(agent)
}

/// Settings: defaults < ~/.flash/config.json (new sessions only) < the session's config.json < flags.
fn session_config(dir: &Path, launch: &Launch) -> Result<Config> {
    let mut cfg = Config::default();
    if !launch.resuming {
        let mut user = read_object(&flash_home().join("config.json")).context("~/.flash/config.json")?;
        for k in PERSONAL_KEYS {
            user.remove(*k);
        }
        cfg.merge(&user);
        // progress updates (a sentence before and during the work) are off unless the person turns them on: the
        // chat already shows each step as it runs
    }
    cfg.merge(&read_object(&dir.join("config.json")).context("the session's config.json")?);
    cfg.merge(launch.overrides);
    if cfg.str("workdir").is_none() {
        cfg.set("workdir", json!(std::env::current_dir()?.display().to_string()));
    }
    Ok(cfg)
}

/// The session's prompt.md (on first use: this folder's approved prompt, your global one, or the built-in one),
/// plus the interactive note. Also a folder prompt waiting for approval, to mention once.
fn session_prompt(dir: &Path, workdir: &Path, interactive: bool) -> Result<(String, Vec<std::path::PathBuf>)> {
    let path = dir.join("prompt.md");
    let mut waiting = vec![];
    if !path.exists() {
        waiting = crate::prompts::refresh_session(dir, workdir)?.unapproved;
    }
    let mut prompt = std::fs::read_to_string(&path)?;
    if interactive {
        prompt.push_str(INTERACTIVE);
    }
    Ok((prompt, waiting))
}

/// A snapshot before a message. If it takes more than a moment (a big folder's first one), say so, so the chat
/// is not taken for frozen.
fn checkpoint_telling(work: &Path, session_dir: &Path, label: &str, before: &str, ui: &ui::Display,
                      cancel: &std::sync::atomic::AtomicBool, nested: bool) -> Result<snapshots::Snapshots> {
    // another Flash turn in this folder: wait for it (its changes must not show up in this turn's diff or undo).
    // Not when this flash runs inside a flash command: the turn holding the folder is waiting for this one.
    let snaps = if nested {
        snapshots::Snapshots::open_now(work, session_dir)?
    } else {
        snapshots::Snapshots::open(work, session_dir, cancel, &|| ui.note(snapshots::WAITING))?
    };
    std::thread::scope(|scope| {
        let job = scope.spawn(|| {
            snaps.checkpoint_for(label, before)?;
            Ok(())
        });
        let started = std::time::Instant::now();
        let mut told = false;
        while !job.is_finished() {
            if !told && started.elapsed() > std::time::Duration::from_millis(800) {
                ui.hint("saving a snapshot of the files for /undo…");
                told = true;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        job.join().unwrap_or_else(|_| Err(anyhow::anyhow!("the snapshot failed")))
    })?;
    Ok(snaps)
}

/// The person's message: a snapshot of the files first (for /undo), the context block in front of a session's
/// first message, images attached, then saved so the session holds it even if the turn is stopped.
/// Keep the returned snapshot alive until the turn and its file reporting finish.
pub fn submit(agent: &mut Agent, text: &str, images: &[(String, String)]) -> Result<Option<snapshots::Snapshots>> {
    agent.adopt_edits("between turns");
    let checkpoint = checkpoint(agent, text)?;
    let first = agent.items().is_empty();
    if first && !agent.session.dir.join("task.md").exists() {
        std::fs::write(agent.session.dir.join("task.md"), text)?;
    }
    let full = with_context_block(agent, text);
    let m = agent.user_message_with_images(&full, images);
    agent.push_item(m);
    agent.session.journal("user", json!({"text": text, "images": images.len()}));
    agent.session.set(Meta::Status, json!("running"));
    agent.save()?;
    Ok(checkpoint)
}

pub fn checkpoint(agent: &mut Agent, text: &str) -> Result<Option<snapshots::Snapshots>> {
    if !agent.cfg.bool("snapshots", true) {
        return Ok(None);
    }
    // a read-only turn (plan mode) changes no files: no checkpoint, and no waiting for another turn in this folder
    if agent.plan_mode() {
        return Ok(None);
    }
    let work = agent.cfg.workdir();
    if snapshots::off_here(&work).is_some() {
        if let Some(why) = snapshots::off_notice(&work) {
            agent.ui.note(&format!("snapshots are off ({why}), so /undo and /diff won't work. Start flash in a project folder to have them."));
        }
        return Ok(None);
    }
    let before = session::sha_json(agent.items());
    let cancel = agent.cancel_flag();
    let nested = std::env::var_os("FLASH_SANDBOXED").is_some() || std::env::var_os("FLASH_UNSANDBOXED").is_some();
    match checkpoint_telling(&work, &agent.session.dir, text, &before, &agent.ui, &cancel, nested) {
        Ok(snaps) => Ok(Some(snaps)),
        Err(e) if e.to_string() == snapshots::STOPPED_WAITING => Err(e),
        Err(e) => {
            // the turn goes on without a checkpoint: a broken snapshot store must not stop all work
            agent.session.journal("snapshot_failed", json!({"error": e.to_string()}));
            let why = if nested && e.to_string() == snapshots::BUSY { "the flash that ran this command holds the folder".to_string() } else { e.to_string() };
            agent.ui.note(&format!("no /undo checkpoint for this message ({why})"));
            Ok(None)
        }
    }
}

/// Something the person shares without asking for a turn (`!command` output): added to the context.
pub fn add_context(agent: &mut Agent, text: &str) -> Result<()> {
    agent.adopt_edits("between turns");
    let full = with_context_block(agent, text);
    let m = agent.user_message(&full);
    agent.push_item(m);
    agent.session.journal("user", json!({"text": text, "context_only": true}));
    agent.save()
}

/// The first message of a session carries the environment block in front of it.
fn with_context_block(agent: &Agent, text: &str) -> String {
    if agent.items().is_empty() {
        context::block(&agent.cfg.workdir(), &agent.cfg) + text
    } else {
        text.to_string()
    }
}

pub fn cost_text(agent: &Agent) -> String {
    if agent.cost_known() { format!("${:.2}", agent.session.f(Meta::CostUsd)) } else { "cost not reported".into() }
}
