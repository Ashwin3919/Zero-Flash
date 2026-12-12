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
    "subagent_max_depth", "deny_commands", "allow_commands", "context_window", "pricing_per_token",
];

/// How deep in a chain of helpers this process is (0: started by a person).
pub fn depth() -> u64 {
    std::env::var("FLASH_SUB_DEPTH").ok().and_then(|d| d.parse().ok()).unwrap_or(0)
}

pub fn run(args: &[String], overrides: &Map<String, Value>) -> Result<i32> {
    let write = args.iter().any(|a| a == "--write");
    let task = read_question(args)?;
    let parent = std::env::var("FLASH_SESSION").ok().filter(|p| Path::new(p).join(".state").is_dir());
    let mut ov = inherit(overrides, parent.as_deref());
    let user = commands::user_config(&ov);
    let depth = depth();
    let max = user.u64("subagent_max_depth").unwrap_or(2);
    if depth >= max {
        println!("[subagent refused: subagents may not start more subagents beyond depth {max}; answer this yourself]");
        return Ok(2);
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
        restrict_to_reading(&mut ov, &cwd);
    }
    std::env::set_var("FLASH_SUB_DEPTH", (depth + 1).to_string());

    let dir = commands::sessions_dir().join(session::new_session_id());
    let launch = Launch { dir: &dir, resuming: false, overrides: &ov, interactive: false };
    let mut agent = app::open_session(&launch, ui::Display::new(true), Arc::new(AtomicBool::new(false)))?;
    agent.session.set(Meta::Parent, json!(parent));
    agent.session.set(Meta::Subagent, json!(true));
    agent.session.set(Meta::Title, json!(format!("[sub] {}", task.lines().next().unwrap_or("").chars().take(60).collect::<String>())));

    let heartbeat = parent.as_deref().map(|p| Heartbeat::start(Path::new(p), &dir, &task));
    let access = if write { "" } else { " You have read-only access: do not try to change files." };
    app::submit(&mut agent, &format!("{PREFACE}{access}\n\n{task}"), &[])?;
    let (status, answer) = match agent.run_turn() {
        Ok(o) => (o.status, o.summary),
        Err(Interrupted) => (Status::Interrupted, String::new()),
    };
    agent.finish(status, &answer)?;
    drop(heartbeat);

    let m = &agent.session;
    println!("{}", answer.trim_end());
    println!(
        "[subagent {}: {status} · {} turns · in {} out {} · {}]",
        file_name(&dir),
        m.n(Meta::Turn),
        meter::commas(m.n(Meta::InputTokens)),
        meter::commas(m.n(Meta::OutputTokens)),
        cost_text(&agent)
    );
    if let Some(p) = parent {
        report_to_parent(Path::new(&p), &agent, &task, status);
    }
    Ok(if status == Status::Done { 0 } else { 1 })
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
fn report_to_parent(parent: &Path, agent: &Agent, task: &str, status: Status) {
    let m = &agent.session;
    let rec = json!({"session": file_name(&m.dir), "task": task.chars().take(120).collect::<String>(),
        "status": status.as_str(), "model": agent.cfg.model(), "turns": m.n(Meta::Turn), "input_tokens": m.n(Meta::InputTokens),
        "cached_tokens": m.n(Meta::CachedTokens), "output_tokens": m.n(Meta::OutputTokens), "cost_usd": m.f(Meta::CostUsd),
        "cost_known": agent.cost_known()});
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(parent.join(".state/subagents.jsonl")) {
        let _ = writeln!(f, "{rec}");
    }
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// While a helper works, the parent's interface shows it: <parent>/.state/running/<id>.json, refreshed every
/// second with its turn and current step. Dropping the heartbeat stops it and removes the file.
struct Heartbeat {
    alive: Arc<AtomicBool>,
    file: PathBuf,
}

impl Heartbeat {
    fn start(parent: &Path, own: &Path, task: &str) -> Heartbeat {
        let file = parent.join(".state/running").join(format!("{}.json", file_name(own)));
        if let Some(d) = file.parent() {
            let _ = std::fs::create_dir_all(d);
        }
        let alive = Arc::new(AtomicBool::new(true));
        let (alive1, file1, own, task) = (alive.clone(), file.clone(), own.to_path_buf(), task.to_string());
        let started = session::now();
        std::thread::spawn(move || {
            while alive1.load(Ordering::SeqCst) {
                let rec = json!({"task": task.lines().next().unwrap_or(""), "started": started, "pid": std::process::id(),
                                 "turn": commands::meta(&own)["turn"], "last": last_step(&own), "dir": own.display().to_string()});
                let _ = std::fs::write(&file1, rec.to_string());
                std::thread::sleep(std::time::Duration::from_millis(1000));
            }
            let _ = std::fs::remove_file(&file1);
        });
        Heartbeat { alive, file }
    }
}

impl Drop for Heartbeat {
    fn drop(&mut self) {
        self.alive.store(false, Ordering::SeqCst);
        let _ = std::fs::remove_file(&self.file);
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
