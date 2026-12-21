//! `flash sub "QUESTION"`: a helper agent the model starts through bash. It runs in the current directory,
//! read-only unless `--write`, prints only its answer and a one-line summary, shows itself in the parent's
//! interface while it works, and reports its tokens and cost to the session that started it ($FLASH_SESSION).

use crate::agent::{Agent, Interrupted, Status};
use crate::app::{self, cost_text, Launch};
use crate::config::{read_object, Config};
use crate::session::{self, Meta};
use crate::{commands, meter, sandbox, ui};
use anyhow::{bail, Result};
use serde_json::{json, Map, Value};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const PREFACE: &str = "[subagent] You are a helper agent started by another agent to answer one question. Your final reply \
goes back to it word for word and is all it will see, so make it complete but concise: the findings, with file paths and line \
numbers, and nothing about your process. Work in the current directory.";

/// The parent's settings a helper inherits, so it uses the same service and limits.
const INHERITED: &[&str] = &[
    "provider", "api_base", "api_key_env", "model", "reasoning_effort", "chore_model", "subagent_model",
    "subagent_max_depth", "deny_commands", "allow_commands", "context_window", "backup_model", "max_turns",
];

/// How deep in a chain of helpers this process is (0: started by a person).
pub fn depth() -> u64 {
    std::env::var("FLASH_SUB_DEPTH").ok().and_then(|d| d.parse().ok()).unwrap_or(0)
}

/// Whether a background helper wrote its answer to the parent's inbox, and why it stopped early if it did not.
static DELIVERED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static EARLY: std::sync::Mutex<String> = std::sync::Mutex::new(String::new());

fn refuse(why: &str) -> Result<i32> {
    println!("[subagent refused: {why}]");
    *EARLY.lock().unwrap_or_else(|e| e.into_inner()) = format!("refused: {why}");
    Ok(2)
}

pub fn run(args: &[String], overrides: &Map<String, Value>) -> Result<i32> {
    if let Some(i) = args.iter().position(|a| a == "--follow-up") {
        return resume(args, i);
    }
    // Only the interactive /subtask has a parent that may quit before the answer is ready.
    let background = std::env::var_os("FLASH_BACKGROUND_TASK").is_some();
    std::env::remove_var("FLASH_BACKGROUND_TASK");
    let r = run_new(args, overrides, background);
    // a background helper that stopped before its answer: its session still hears of it, exactly once
    let parent = std::env::var("FLASH_SESSION").ok().filter(|p| Path::new(p).join(".state").is_dir());
    if let (true, Some(p), false) = (background, parent, DELIVERED.load(std::sync::atomic::Ordering::SeqCst)) {
        let why = match &r {
            Err(e) => format!("{e:#}"),
            Ok(code) => Some(EARLY.lock().unwrap_or_else(|e| e.into_inner()).clone()).filter(|w| !w.is_empty())
                .unwrap_or_else(|| format!("it ended early (exit {code})")),
        };
        let task = read_question(args).unwrap_or_default();
        let _ = to_inbox(Path::new(&p), &format!("[a background subtask the person started failed]\nTask: {task}\nWhy: {why}"));
    }
    r
}

/// One record in a session's inbox, read at its next model step (one write: readers skip partial lines).
fn to_inbox(session: &Path, text: &str) -> Result<()> {
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(session.join(".state/inbox.jsonl"))?;
    file.write_all(format!("{}\n", json!({"subtask": text})).as_bytes())?;
    Ok(())
}

fn run_new(args: &[String], overrides: &Map<String, Value>, background: bool) -> Result<i32> {
    let write = args.iter().any(|a| a == "--write");
    let task = read_question(args)?;
    let parent = std::env::var("FLASH_SESSION").ok().filter(|p| Path::new(p).join(".state").is_dir());
    let mut ov = inherit(overrides, parent.as_deref());
    if let Some(left) = parent.as_deref().and_then(|p| budget_left(Path::new(p))).filter(|_| !overrides.contains_key("max_cost_usd")) {
        if left <= 0.0 {
            return refuse("this session's max_cost_usd is spent; answer this yourself");
        }
        ov.insert("max_cost_usd".into(), json!(left));
    }
    let user = commands::user_config(&ov);
    let depth = depth();
    let max = user.u64("subagent_max_depth").unwrap_or(2);
    if depth >= max {
        return refuse(&format!("subagents may not start more subagents beyond depth {max}; answer this yourself"));
    }
    let cwd = std::env::current_dir()?;
    ov.insert("workdir".into(), json!(cwd.display().to_string()));
    ov.insert("progress_updates".into(), json!(false));
    if !overrides.contains_key("model") {
        if let Some(m) = user.str("subagent_model").or_else(|| user.str("chore_model")) {
            ov.insert("model".into(), json!(m));
        }
    }
    if !write {
        ov.insert("snapshots".into(), json!(false));
        restrict_to_reading(&mut ov, &cwd);
    }
    std::env::set_var("FLASH_SUB_DEPTH", (depth + 1).to_string());

    let dir = commands::sessions_dir().join(session::new_session_id());
    let launch = Launch { dir: &dir, resuming: false, overrides: &ov, interactive: false };
    let mut agent = app::open_session(&launch, ui::Display::new(true), Arc::new(AtomicBool::new(false)))?;
    // A synchronous helper invoked from the parent's bash tool is part of that turn.
    // The parent already owns its checkpoint. Independent background writers need their own.
    if write && !background && parent.is_some() && (std::env::var_os("FLASH_SANDBOXED").is_some() || std::env::var_os("FLASH_UNSANDBOXED").is_some()) {
        agent.cfg.set("snapshots", json!(false));
    }
    agent.session.set(Meta::Parent, json!(parent));
    agent.session.set(Meta::Subagent, json!(true));
    agent.session.set(Meta::Title, json!(format!("[sub] {}", task.lines().next().unwrap_or("").chars().take(60).collect::<String>())));

    let heartbeat = parent.as_deref().map(|p| Heartbeat::start(Path::new(p), &dir, &task));
    let before = Usage::default();
    let access = if write { "" } else { " You have read-only access: do not try to change files." };
    let _snapshots = app::submit(&mut agent, &format!("{PREFACE}{access}\n\n{task}"), &[])?;
    let (status, answer) = match agent.run_turn() {
        Ok(o) => (o.status, o.summary),
        Err(Interrupted) => (Status::Interrupted, String::new()),
    };
    agent.finish(status, &answer)?;
    if let Some(h) = heartbeat {
        h.finish(status);
    }

    let m = &agent.session;
    let output = format!(
        "{}\n[subagent {}: {status} · {} turns · in {} out {} · {}]",
        answer.trim_end(),
        file_name(&dir),
        m.n(Meta::Turn),
        meter::commas(m.n(Meta::InputTokens)),
        meter::commas(m.n(Meta::OutputTokens)),
        cost_text(&agent)
    );
    if let Some(p) = parent {
        report_to_parent(Path::new(&p), &agent, &task, status, &before);
        if background {
            to_inbox(Path::new(&p), &format!("[a background subtask the person started has finished]\nTask: {task}\nResult:\n{output}"))?;
            DELIVERED.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    // A closed parent's pipe can raise SIGPIPE. Persist the result and cost first.
    println!("{output}");
    Ok(if status == Status::Done { 0 } else { 1 })
}

/// `flash sub --follow-up DIR [MESSAGE]`: continue a finished helper with one more message from the person watching it
/// (its own config.json keeps it read-only if it was). Only this run's usage is reported to the parent.
fn resume(args: &[String], i: usize) -> Result<i32> {
    let Some(target) = args.get(i + 1) else { bail!("usage: flash sub --follow-up SESSION [MESSAGE]") };
    let dir = if Path::new(target).is_dir() { PathBuf::from(target) } else { commands::sessions_dir().join(target) };
    if !dir.join(".state").is_dir() {
        bail!("no helper session {target}");
    }
    // no message: only what the person wrote to its .state/inbox.jsonl, which the loop delivers before each call
    let message = args.iter().enumerate().filter(|(j, a)| *j != i && *j != i + 1 && !a.starts_with("--"))
        .map(|(_, a)| a.as_str()).collect::<Vec<_>>().join(" ");
    let meta = commands::meta(&dir);
    let parent = meta["parent"].as_str().map(String::from).filter(|p| Path::new(p).join(".state").is_dir());
    std::env::set_var("FLASH_SUB_DEPTH", (depth() + 1).to_string());
    let launch = Launch { dir: &dir, resuming: true, overrides: &Map::new(), interactive: false };
    let mut agent = app::open_session(&launch, ui::Display::new(true), Arc::new(AtomicBool::new(false)))?;
    let before = Usage::of(&agent);
    let task = meta["title"].as_str().unwrap_or("").trim_start_matches("[sub] ").to_string();
    let heartbeat = parent.as_deref().map(|p| Heartbeat::start(Path::new(p), &dir, &task));
    let _snapshots = if message.trim().is_empty() {
        agent.session.set(Meta::Status, json!("running"));
        agent.save()?;
        app::checkpoint(&mut agent, "follow-up")?
    } else {
        app::submit(&mut agent, &message, &[])?
    };
    let (status, answer) = match agent.run_turn() {
        Ok(o) => (o.status, o.summary),
        Err(Interrupted) => (Status::Interrupted, String::new()),
    };
    agent.finish(status, &answer)?;
    if let Some(h) = heartbeat {
        h.finish(status);
    }
    println!("{}", answer.trim_end());
    if let Some(p) = parent {
        report_to_parent(Path::new(&p), &agent, &format!("(follow-up) {task}"), status, &before);
    }
    Ok(if status == Status::Done { 0 } else { 1 })
}

/// A helper's counters at one moment, so a resumed run reports only what it added.
#[derive(Default)]
struct Usage {
    turns: u64,
    input: u64,
    cached: u64,
    output: u64,
    cost: f64,
}

impl Usage {
    fn of(agent: &Agent) -> Usage {
        let m = &agent.session;
        Usage { turns: m.n(Meta::Turn), input: m.n(Meta::InputTokens), cached: m.n(Meta::CachedTokens),
                output: m.n(Meta::OutputTokens), cost: m.f(Meta::CostUsd) }
    }
}

/// The question: the words after `flash sub`, or stdin for `-` / none.
fn read_question(args: &[String]) -> Result<String> {
    let mut task = args.iter().filter(|a| !a.starts_with("--")).map(String::as_str).collect::<Vec<_>>().join(" ");
    if task == "-" || task.is_empty() {
        task.clear();
        std::io::stdin().read_to_string(&mut task)?;
    }
    if task.trim().is_empty() {
        bail!("usage: flash sub \"QUESTION\" [--write]");
    }
    Ok(task)
}

/// The command-line overrides plus the parent session's service and limits (flags win).
fn inherit(overrides: &Map<String, Value>, parent: Option<&str>) -> Map<String, Value> {
    let mut ov = overrides.clone();
    let Some(p) = parent else { return ov };
    let pc = read_object(&Path::new(p).join("config.json")).unwrap_or_default();
    for k in INHERITED {
        match pc.get(*k) {
            Some(v) if !v.is_null() && !ov.contains_key(*k) => {
                ov.insert((*k).into(), v.clone());
            }
            _ => {}
        }
    }
    ov
}

/// What is left of the parent session's max_cost_usd (its cost already counts its helpers'); None: no cap.
fn budget_left(parent: &Path) -> Option<f64> {
    let cap = read_object(&parent.join("config.json")).ok()?.get("max_cost_usd")?.as_f64()?;
    let meta = read_object(&parent.join(".state").join("meta.json")).unwrap_or_default();
    Some(cap - meta.get(Meta::CostUsd.key()).and_then(|v| v.as_f64()).unwrap_or(0.0))
}

/// Read-only: a sandbox where one can be made (not inside the parent's own sandbox); else ask-mode permissions,
/// which refuse anything not plainly read-only since nobody can be asked here.
fn restrict_to_reading(ov: &mut Map<String, Value>, cwd: &Path) {
    let probe = sandbox::Sandbox::from_config(&Config::default(), cwd, cwd, true);
    if std::env::var_os("FLASH_SANDBOXED").is_none() && probe.wrap("bash", "true").is_ok() {
        ov.insert("sandbox".into(), json!("read-only"));
    } else {
        ov.insert("permissions".into(), json!("ask"));
    }
}

/// Append this run's usage to <parent>/.state/subagents.jsonl, which the parent adds to its own totals.
fn report_to_parent(parent: &Path, agent: &Agent, task: &str, status: Status, before: &Usage) {
    let now = Usage::of(agent);
    let rec = json!({"session": file_name(&agent.session.dir), "task": task.chars().take(120).collect::<String>(),
        "status": status.as_str(), "model": agent.cfg.model(), "turns": now.turns.saturating_sub(before.turns),
        "input_tokens": now.input.saturating_sub(before.input), "cached_tokens": now.cached.saturating_sub(before.cached),
        "output_tokens": now.output.saturating_sub(before.output),
        "cost_usd": (((now.cost - before.cost).max(0.0)) * 1e6).round() / 1e6, "cost_known": agent.cost_known()});
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(parent.join(".state/subagents.jsonl")) {
        let _ = writeln!(f, "{rec}");
    }
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// While a helper works, the parent's interface shows it: <parent>/.state/running/<id>.json, refreshed every
/// second with its turn and current step. `finish` leaves the file marked finished, so the row stays (with a ✓)
/// until the person's next message; dropping it without `finish` (an error) removes the file.
struct Heartbeat {
    alive: Arc<AtomicBool>,
    file: PathBuf,
    thread: Option<std::thread::JoinHandle<()>>,
    record: Arc<std::sync::Mutex<Value>>,
}

impl Heartbeat {
    fn start(parent: &Path, own: &Path, task: &str) -> Heartbeat {
        let file = parent.join(".state/running").join(format!("{}.json", file_name(own)));
        if let Some(d) = file.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let alive = Arc::new(AtomicBool::new(true));
        let record = Arc::new(std::sync::Mutex::new(Value::Null));
        let (alive1, file1, own, task, rec1) = (alive.clone(), file.clone(), own.to_path_buf(), task.to_string(), record.clone());
        let started = session::now();
        let thread = std::thread::spawn(move || {
            let mut n = 0u32;
            while alive1.load(Ordering::SeqCst) {
                if n.is_multiple_of(10) {
                    let rec = json!({"task": task.lines().next().unwrap_or(""), "started": started, "pid": std::process::id(),
                                     "turn": commands::meta(&own)["turn"], "last": last_step(&own), "dir": own.display().to_string()});
                    let _ = std::fs::write(&file1, rec.to_string());
                    *rec1.lock().unwrap() = rec;
                }
                n += 1;
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        });
        Heartbeat { alive, file, thread: Some(thread), record }
    }

    /// The helper is done: its row stays, marked with how it ended.
    fn finish(mut self, status: Status) {
        self.alive.store(false, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let mut rec = self.record.lock().unwrap().clone();
        if let Value::Object(m) = &mut rec {
            m.insert("finished".into(), json!(status.as_str()));
            m.insert("ended".into(), json!(session::now()));
            let _ = std::fs::write(&self.file, rec.to_string());
        }
        self.file = PathBuf::new(); // keep it: Drop must not remove it
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        if !self.file.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.file);
        }
    }
}

/// The description of the session's latest bash call.
fn last_step(dir: &Path) -> String {
    let journal = std::fs::read_to_string(dir.join("log/journal.jsonl")).unwrap_or_default();
    journal
        .lines()
        .rev()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|r| r["kind"] == "tool_call")
        .and_then(|r| serde_json::from_str::<Value>(r["args"].as_str().unwrap_or("{}")).ok())
        .and_then(|a| a["description"].as_str().map(String::from))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_helper_gets_what_is_left_of_the_parents_budget() {
        let d = std::env::temp_dir().join(format!("flash-sub-budget-{}", std::process::id()));
        std::fs::create_dir_all(d.join(".state")).unwrap();
        assert_eq!(budget_left(&d), None, "no config: no cap");
        std::fs::write(d.join("config.json"), r#"{"max_cost_usd": 1.0, "max_turns": 5}"#).unwrap();
        assert_eq!(budget_left(&d), Some(1.0));
        std::fs::write(d.join(".state").join("meta.json"), r#"{"cost_usd": 0.25}"#).unwrap();
        assert_eq!(budget_left(&d), Some(0.75));
        assert_eq!(inherit(&Map::new(), Some(d.to_str().unwrap()))["max_turns"], json!(5), "the turn limit is inherited");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn inherits_the_parents_service_but_flags_win() {
        let d = std::env::temp_dir().join(format!("flash-sub-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("config.json"), r#"{"model": "parent-model", "provider": "openai-chat", "theme": "light", "api_base": null}"#).unwrap();
        let mut flags = Map::new();
        flags.insert("model".into(), json!("flag-model"));
        let ov = inherit(&flags, Some(d.to_str().unwrap()));
        assert_eq!(ov["model"], json!("flag-model"));
        assert_eq!(ov["provider"], json!("openai-chat"));
        assert!(!ov.contains_key("theme"), "only the listed settings are inherited");
        assert!(!ov.contains_key("api_base"), "null settings are not inherited");
        assert_eq!(inherit(&flags, None), flags);
        let _ = std::fs::remove_dir_all(&d);
    }
}
