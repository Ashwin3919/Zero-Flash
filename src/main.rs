//! flash: a Rust port of the Freehand agent harness.
//! One loop, one bash tool, and a transcript file the model can edit to manage its own context.

mod acp;
mod agent;
mod commands;
mod compaction;
mod config;
mod keys;
mod context;
mod hooks;
mod mcp;
mod meter;
mod permissions;
mod provider;
mod render;
mod repl;
mod sandbox;
mod session;
mod snapshots;
mod tool;
mod tui;
mod trace;
mod ui;
mod web;

use anyhow::{bail, Context, Result};
use config::{flash_home, read_object, Config};
use serde_json::{json, Map, Value};
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const PROMPT: &str = include_str!("prompt.md");
/// Added to the prompt in an interactive session, as Freehand does.
const INTERACTIVE: &str = "\n\nThis is an interactive session with a person. A reply without a tool call ends your turn \
and is shown to them; their next message continues the session.";

const SUBCOMMANDS: &[&str] = &["sub", "sessions", "trace", "stats", "models", "doctor", "check", "gc", "update", "mcp", "acp", "web"];

const HELP: &str = "flash: an agent harness that leaves the decisions to the model (a Rust port of Freehand)

USAGE:
    flash                                  chat in the current directory
    flash [OPTIONS] \"<TASK>\"               chat, starting with TASK
    flash -p \"<TASK>\"                      run TASK once without chatting and exit
    flash -c                               continue the last session in this directory
    flash --resume <SESSION>               continue a session (id, id prefix or path)
    flash <COMMAND> ...

COMMANDS:
    sub \"<QUESTION>\" [--write]           a helper agent (what the model uses): read-only unless --write; prints its answer
    sessions [--all] [--subagents] [show|export|delete]   your sessions
    trace [SESSION] [N]                    what each model call was sent and got back
    stats [--days N] [--by-model]          token use and cost
    models [FILTER]                        the models your service offers
    doctor                                 offline self-check
    check                                  one live request to the model
    gc [--older-than DAYS] [--dry-run]     reclaim disk space under ~/.flash
    update                                 rebuild and reinstall flash from its source
    mcp [list|add|remove|tools|call]       MCP servers (the model reaches them through bash)
    acp                                    Agent Client Protocol over stdio, for editors
    web [--port N] [--no-open]             the chat in a browser page (this machine only)

OPTIONS:
    -p, --print <TASK>        run TASK headless: activity on stderr, the answer on stdout, then exit
    -q, --quiet               with -p: print only the final answer
    -c, --continue            continue the most recent session in this directory
    -r, --resume <SESSION>    continue a session; a TASK given is its next message
    -m, --model <NAME>        model name sent to the API
        --provider <NAME>     anthropic | openai-chat
        --api-base <URL>      API base URL (openai-chat needs one, e.g. https://openrouter.ai/api/v1)
        --api-key-env <VAR>   environment variable holding the API key
    -e, --effort <LEVEL>      reasoning effort: low | medium | high | xhigh | max | none
    -C, --workdir <DIR>       where bash runs (default: the current directory)
        --permissions <MODE>  auto (ask before risky commands) | ask (before any non-read-only one) | yolo
        --yolo                the same as --permissions yolo
        --sandbox <MODE>      off | workspace-write | read-only (macOS Seatbelt, Linux bubblewrap)
        --no-network          with a sandbox: no network access
        --chore-model <NAME>  a cheaper model for compaction summaries, /commit and subagents
        --max-turns <N>       stop a run after N turns
        --max-cost <USD>      stop once the session cost passes USD
    -f, --task-file <FILE>    read the task from a file
        --session-dir <DIR>   create the session here (default ~/.flash/sessions/<id>)
        --classic             the plain line-by-line chat instead of the interface
    -h, --help                show this help
    -V, --version             show the version

IN A CHAT: /help lists the commands (/model, /effort, /diff, /undo, /copy, /fork, /context, /export, /resume, ...).
Ctrl+C stops the running turn; Ctrl+D quits. Image files named in a message are attached.

FILES:
    ~/.flash/config.json      your defaults; also hooks, mcp_servers, compaction, theme
    ~/.flash/AGENTS.md        your instructions for every session (AGENTS.md / CLAUDE.md in a repo too)
    ~/.flash/skills/*/SKILL.md  skills the model is told about
    <session>/transcript.json the model's editable context

EXIT CODES (-p): 0 done, 1 error, 2 stopped by a limit, 130 interrupted";

#[derive(Default)]
struct Args {
    overrides: Map<String, Value>,
    task: Vec<String>,
    print: Option<String>,
    task_file: Option<PathBuf>,
    resume: Option<String>,
    cont: bool,
    session_dir: Option<PathBuf>,
    quiet: bool,
}

/// Flags anywhere; a first word that is a subcommand picks the command (its words are returned apart).
fn parse_args(argv: Vec<String>) -> Result<(Args, Option<String>, Vec<String>)> {
    let mut a = Args::default();
    let mut sub: Option<String> = None;
    let mut sub_args = vec![];
    let mut it = argv.into_iter();
    let mut rest_is_task = false;
    while let Some(arg) = it.next() {
        if sub.is_some() {
            // the subcommand's own words; model/provider flags still apply
            let key = match arg.as_str() {
                "-m" | "--model" => Some("model"),
                "--provider" => Some("provider"),
                "--api-base" => Some("api_base"),
                "--api-key-env" => Some("api_key_env"),
                "-e" | "--effort" => Some("reasoning_effort"),
                _ => None,
            };
            match key {
                Some(k) => {
                    let v = it.next().with_context(|| format!("{arg} needs a value"))?;
                    a.overrides.insert(k.into(), json!(v));
                }
                None if arg == "-c" || arg == "--continue" => a.cont = true,
                None if arg == "-r" || arg == "--resume" => a.resume = it.next(),
                None => sub_args.push(arg),
            }
            continue;
        }
        if rest_is_task {
            a.task.push(arg);
            continue;
        }
        if a.task.is_empty() && a.print.is_none() && SUBCOMMANDS.contains(&arg.as_str()) {
            sub = Some(arg);
            continue;
        }
        let mut val = |name: &str| it.next().with_context(|| format!("{name} needs a value"));
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{HELP}");
                std::process::exit(0);
            }
            "-V" | "--version" => {
                println!("flash {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(0);
            }
            "-p" | "--print" => a.print = Some(val(&arg)?),
            "-m" | "--model" => { a.overrides.insert("model".into(), json!(val(&arg)?)); }
            "--provider" => { a.overrides.insert("provider".into(), json!(val(&arg)?)); }
            "--api-base" => { a.overrides.insert("api_base".into(), json!(val(&arg)?)); }
            "--api-key-env" => { a.overrides.insert("api_key_env".into(), json!(val(&arg)?)); }
            "-e" | "--effort" => { a.overrides.insert("reasoning_effort".into(), json!(val(&arg)?)); }
            "--permissions" => {
                let m = val(&arg)?;
                if !["auto", "ask", "yolo"].contains(&m.as_str()) {
                    bail!("--permissions is auto, ask or yolo");
                }
                a.overrides.insert("permissions".into(), json!(m));
            }
            "--yolo" => { a.overrides.insert("permissions".into(), json!("yolo")); }
            "--sandbox" => {
                let m = val(&arg)?;
                if !["off", "workspace-write", "read-only"].contains(&m.as_str()) {
                    bail!("--sandbox is off, workspace-write or read-only");
                }
                a.overrides.insert("sandbox".into(), json!(m));
            }
            "--no-network" => { a.overrides.insert("sandbox_network".into(), json!(false)); }
            "--chore-model" => { a.overrides.insert("chore_model".into(), json!(val(&arg)?)); }
            "--classic" => { a.overrides.insert("ui".into(), json!("classic")); }
            "-C" | "--workdir" => {
                let d = PathBuf::from(val(&arg)?);
                let d = std::fs::canonicalize(&d).with_context(|| format!("workdir {}", d.display()))?;
                a.overrides.insert("workdir".into(), json!(d.display().to_string()));
            }
            "--max-turns" => {
                let n: u64 = val(&arg)?.parse().context("--max-turns takes a number")?;
                a.overrides.insert("max_turns".into(), json!(n));
            }
            "--max-cost" => {
                let n: f64 = val(&arg)?.parse().context("--max-cost takes a number")?;
                a.overrides.insert("max_cost_usd".into(), json!(n));
            }
            "-f" | "--task-file" => a.task_file = Some(PathBuf::from(val(&arg)?)),
            "-r" | "--resume" => a.resume = Some(val(&arg)?),
            "-c" | "--continue" => a.cont = true,
            "--session-dir" => a.session_dir = Some(PathBuf::from(val(&arg)?)),
            "-q" | "--quiet" => a.quiet = true,
            "--" => rest_is_task = true,
            s if s.starts_with('-') && s.len() > 1 => bail!("unknown option {s} (see flash --help)"),
            _ => a.task.push(arg),
        }
    }
    Ok((a, sub, sub_args))
}

fn read_task(a: &Args) -> Result<Option<String>> {
    if let Some(t) = &a.print {
        if t == "-" {
            let mut s = String::new();
            std::io::stdin().read_to_string(&mut s)?;
            return Ok(Some(s));
        }
        return Ok(Some(t.clone()));
    }
    if let Some(f) = &a.task_file {
        return Ok(Some(std::fs::read_to_string(f).with_context(|| format!("reading {}", f.display()))?));
    }
    if !a.task.is_empty() {
        return Ok(Some(a.task.join(" ")));
    }
    if !std::io::stdin().is_terminal() {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        if !s.trim().is_empty() {
            return Ok(Some(s));
        }
    }
    Ok(None)
}

fn last_session_in(dir: &Path) -> Option<PathBuf> {
    let want = dir.display().to_string();
    commands::all_sessions().into_iter().find(|s| commands::workdir_of(s) == want && !commands::is_sub(s))
}

pub struct Started {
    pub agent: agent::Agent,
}

pub fn start_session(dir: &Path, resuming: bool, overrides: &Map<String, Value>, interactive: bool, quiet: bool, cancel: Arc<AtomicBool>) -> Result<Started> {
    Ok(Started { agent: start_session_with(dir, resuming, overrides, interactive, ui::Display::new(quiet), cancel)? })
}

/// Open (or create) a session directory and build its agent.
pub fn start_session_with(dir: &Path, resuming: bool, overrides: &Map<String, Value>, interactive: bool, ui: ui::Display, cancel: Arc<AtomicBool>) -> Result<agent::Agent> {
    let home = flash_home();
    std::fs::create_dir_all(dir)?;
    let mut s = session::Session::open(dir)?;
    s.lock()?;

    // Config: defaults < ~/.flash/config.json < session config.json < flags. Interactive sessions get progress
    // updates unless the person turned them off, as in Freehand.
    let mut cfg = Config(config::defaults());
    if !resuming {
        let mut user = read_object(&home.join("config.json")).context("~/.flash/config.json")?;
        for k in ["hooks", "mcp_servers", "theme", "vim", "show_thinking", "projects"] {
            user.remove(k); // the person's settings, not a session's
        }
        cfg.merge(&user);
        if interactive && cfg.get("progress_updates").is_none() {
            cfg.0.insert("progress_updates".into(), json!(true));
        }
    }
    cfg.merge(&read_object(&s.dir.join("config.json")).context("the session's config.json")?);
    cfg.merge(overrides);
    if cfg.str("workdir").is_none() {
        cfg.0.insert("workdir".into(), json!(std::env::current_dir()?.display().to_string()));
    }
    session::write_json(&s.dir.join("config.json"), &Value::Object(cfg.0.clone()))?;

    let prompt_path = s.dir.join("prompt.md");
    if !prompt_path.exists() {
        std::fs::write(&prompt_path, PROMPT)?;
    }
    let mut prompt = std::fs::read_to_string(&prompt_path)?;
    if interactive {
        prompt.push_str(INTERACTIVE);
    }
    let workdir = cfg.workdir();
    let mut agent = agent::Agent::new(s, cfg, &prompt, cancel, ui)?;
    if resuming {
        agent.items = agent.s.load_state()?.unwrap_or_default();
        agent.s.add("restarts", 1);
        agent.repair_tool_pairs()?;
        agent.s.log(&format!("resumed at turn {} ({} items)", agent.s.n("turn"), agent.items.len()));
    } else {
        agent.s.log(&format!(
            "start: model={} provider={} effort={}",
            agent.cfg.model(),
            agent.provider_name(),
            agent.cfg.str("reasoning_effort").unwrap_or_default()
        ));
        hooks::run(
            "on_session_start",
            json!({"session": agent.s.dir.display().to_string(), "cwd": workdir.display().to_string(), "model": agent.cfg.model()}),
            &workdir,
            false,
        );
    }
    Ok(agent)
}

/// The person's message: a snapshot of the files first (for /undo), the context block in front of a session's
/// first message, images attached, then saved so the session holds it even if the turn is stopped.
pub fn submit(agent: &mut agent::Agent, text: &str, images: &[(String, String)]) -> Result<()> {
    agent.adopt_edits("between turns");
    if agent.cfg.bool("snapshots", true) {
        if let Err(e) = snapshots::Snapshots::open(&agent.cfg.workdir(), &agent.s.dir).and_then(|s| s.checkpoint(text)) {
            agent.s.journal("snapshot_failed", json!({"error": e.to_string()}));
        }
    }
    let first = agent.items.is_empty();
    if first && !agent.s.dir.join("task.md").exists() {
        std::fs::write(agent.s.dir.join("task.md"), text)?;
    }
    let full = if first { context::block(&agent.cfg.workdir(), &agent.cfg) + text } else { text.to_string() };
    let m = agent.user_message_with_images(&full, images);
    agent.items.push(m);
    agent.s.journal("user", json!({"text": text, "images": images.len()}));
    agent.s.set("status", json!("running"));
    agent.save()
}

/// Something the person shares without asking for a turn (`!command` output): added to the context.
pub fn add_context(agent: &mut agent::Agent, text: &str) -> Result<()> {
    agent.adopt_edits("between turns");
    let full = if agent.items.is_empty() { context::block(&agent.cfg.workdir(), &agent.cfg) + text } else { text.to_string() };
    let m = agent.user_message(&full);
    agent.items.push(m);
    agent.s.journal("user", json!({"text": text, "context_only": true}));
    agent.save()
}

pub fn cost_text(agent: &agent::Agent) -> String {
    if agent.cost_known() { format!("${:.2}", agent.s.f("cost_usd")) } else { "cost unknown".into() }
}

pub fn sub_depth() -> u64 {
    std::env::var("FLASH_SUB_DEPTH").ok().and_then(|d| d.parse().ok()).unwrap_or(0)
}

const SUB_PREFACE: &str = "[subagent] You are a helper agent started by another agent to answer one question. Your final reply \
goes back to it word for word and is all it will see, so make it complete but concise: the findings, with file paths and line \
numbers, and nothing about your process. Work in the current directory.";

/// `flash sub "QUESTION"`: a helper agent in this directory, read-only unless --write; prints only its answer and
/// a one-line summary, and reports its tokens and cost to the session that started it ($FLASH_SESSION).
fn cmd_sub(args: &[String], overrides: &Map<String, Value>) -> Result<i32> {
    let write = args.iter().any(|a| a == "--write");
    let words: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
    let mut task = words.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(" ");
    if task == "-" || task.is_empty() {
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s)?;
        task = s;
    }
    if task.trim().is_empty() {
        bail!("usage: flash sub \"QUESTION\" [--write]");
    }
    let parent = std::env::var("FLASH_SESSION").ok().filter(|p| Path::new(p).join(".state").is_dir());
    // the parent session's model and service, so helpers match what it was started with
    let mut ov = overrides.clone();
    if let Some(p) = &parent {
        let pc = read_object(&Path::new(p).join("config.json")).unwrap_or_default();
        for k in ["provider", "api_base", "api_key_env", "model", "reasoning_effort", "chore_model", "subagent_model",
                  "subagent_max_depth", "deny_commands", "allow_commands", "context_window", "pricing_per_token"] {
            if let (Some(v), false) = (pc.get(k), ov.contains_key(k)) {
                if !v.is_null() {
                    ov.insert(k.into(), v.clone());
                }
            }
        }
    }
    let user = commands::user_config(&ov);
    let depth = sub_depth();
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
        // read-only: a sandbox where one can be made (not inside the parent's own sandbox); else ask-mode
        // permissions, which refuse anything not plainly read-only since nobody can be asked here
        let probe = sandbox::Sandbox::from_config(&Config(config::defaults()), &cwd, &cwd, true);
        if std::env::var_os("FLASH_SANDBOXED").is_none() && probe.wrap("bash", "true").is_ok() {
            ov.insert("sandbox".into(), json!("read-only"));
        } else {
            ov.insert("permissions".into(), json!("ask"));
        }
    }
    std::env::set_var("FLASH_SUB_DEPTH", (depth + 1).to_string());
    let dir = commands::sessions_dir().join(session::new_session_id());
    let cancel = Arc::new(AtomicBool::new(false));
    let mut agent = start_session_with(&dir, false, &ov, false, ui::Display::new(true), cancel)?;
    agent.s.set("parent", json!(parent));
    agent.s.set("subagent", json!(true));
    agent.s.set("title", json!(format!("[sub] {}", task.lines().next().unwrap_or("").chars().take(60).collect::<String>())));
    // while it works, the parent's interface shows it: <parent>/.state/running/<id>.json, refreshed every second
    let running = parent.as_ref().map(|p| Path::new(p).join(".state/running").join(format!("{}.json", dir.file_name().unwrap().to_string_lossy())));
    let beat = Arc::new(AtomicBool::new(true));
    if let Some(file) = running.clone() {
        let _ = std::fs::create_dir_all(file.parent().unwrap());
        let (b, own, task1) = (beat.clone(), dir.clone(), task.clone());
        let started = session::now();
        std::thread::spawn(move || {
            while b.load(Ordering::SeqCst) {
                let m = commands::meta(&own);
                let journal = std::fs::read_to_string(own.join("log/journal.jsonl")).unwrap_or_default();
                let last = journal.lines().rev()
                    .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                    .find(|r| r["kind"] == "tool_call")
                    .and_then(|r| serde_json::from_str::<Value>(r["args"].as_str().unwrap_or("{}")).ok())
                    .and_then(|a| a["description"].as_str().map(String::from))
                    .unwrap_or_default();
                let rec = json!({"task": task1.lines().next().unwrap_or(""), "started": started, "pid": std::process::id(),
                                 "turn": m["turn"], "last": last, "dir": own.display().to_string()});
                let _ = std::fs::write(&file, rec.to_string());
                std::thread::sleep(std::time::Duration::from_millis(1000));
            }
            let _ = std::fs::remove_file(&file);
        });
    }
    submit(&mut agent, &format!("{SUB_PREFACE}{}\n\n{task}", if write { "" } else { " You have read-only access: do not try to change files." }), &[])?;
    let (status, answer) = match agent.run_turn() {
        Ok(o) => (o.status, o.summary),
        Err(()) => ("interrupted", String::new()),
    };
    agent.finish(status, &answer)?;
    beat.store(false, Ordering::SeqCst);
    if let Some(f) = &running {
        let _ = std::fs::remove_file(f);
    }
    let m = &agent.s;
    println!("{}", answer.trim_end());
    println!("[subagent {}: {} · {} turns · in {} out {} · {}]", dir.file_name().unwrap().to_string_lossy(), status, m.n("turn"),
             meter::commas(m.n("input_tokens")), meter::commas(m.n("output_tokens")), cost_text(&agent));
    if let Some(p) = parent {
        let rec = json!({"session": dir.file_name().unwrap().to_string_lossy(), "task": task.chars().take(120).collect::<String>(),
            "status": status, "model": agent.cfg.model(), "turns": m.n("turn"), "input_tokens": m.n("input_tokens"),
            "cached_tokens": m.n("cached_tokens"), "output_tokens": m.n("output_tokens"), "cost_usd": m.f("cost_usd"),
            "cost_known": agent.cost_known()});
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(Path::new(&p).join(".state/subagents.jsonl")) {
            let _ = writeln!(f, "{rec}");
        }
    }
    Ok(if status == "done" { 0 } else { 1 })
}

fn install_ctrlc(cancel: Arc<AtomicBool>) -> Result<()> {
    ctrlc::set_handler(move || {
        if cancel.swap(true, Ordering::SeqCst) {
            keys::restore();
            eprintln!("\nflash: stopped");
            std::process::exit(130); // a second Ctrl+C: leave now
        }
        let pg = tool::RUNNING_PGID.load(Ordering::SeqCst);
        if pg > 0 {
            unsafe { libc::killpg(pg, libc::SIGKILL) };
        }
        eprintln!("\nflash: interrupting (Ctrl+C again to quit at once)");
    })?;
    Ok(())
}

fn run() -> Result<i32> {
    let (args, sub, sub_args) = parse_args(std::env::args().skip(1).collect())?;
    let home = flash_home();
    let cwd = match args.overrides.get("workdir").and_then(|w| w.as_str()) {
        Some(w) => PathBuf::from(w),
        None => std::env::current_dir()?,
    };

    if let Some(sub) = sub.as_deref() {
        return match sub {
            "sub" => cmd_sub(&sub_args, &args.overrides),
            "sessions" => commands::cmd_sessions(&sub_args),
            "trace" => commands::cmd_trace(&sub_args),
            "stats" => commands::cmd_stats(&sub_args),
            "models" => commands::cmd_models(&sub_args, &args.overrides),
            "doctor" => commands::cmd_doctor(&args.overrides),
            "check" => commands::cmd_check(&args.overrides),
            "gc" => commands::cmd_gc(&sub_args),
            "update" => commands::cmd_update(),
            "mcp" => mcp::cmd(&sub_args),
            "acp" => acp::run(args.overrides),
            "web" => {
                let port = sub_args.iter().position(|a| a == "--port").and_then(|i| sub_args.get(i + 1)).and_then(|p| p.parse().ok()).unwrap_or(0);
                let open = !sub_args.iter().any(|a| a == "--no-open");
                let (dir, resuming) = match (&args.resume, args.cont) {
                    (Some(r), _) => (commands::find_session(r)?, true),
                    (None, true) => (last_session_in(&cwd).with_context(|| format!("no flash session in {} to continue", cwd.display()))?, true),
                    _ => (home.join("sessions").join(session::new_session_id()), false),
                };
                web::run(dir, resuming, args.overrides, port, open)
            }
            _ => unreachable!(),
        };
    }

    let headless = args.print.is_some() || !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal();
    let task = read_task(&args)?;

    let (dir, resuming) = if let Some(r) = &args.resume {
        (commands::find_session(r)?, true)
    } else if args.cont {
        match last_session_in(&cwd) {
            Some(d) => (d, true),
            None => bail!("no flash session in {} to continue", cwd.display()),
        }
    } else {
        let d = args.session_dir.clone().unwrap_or_else(|| home.join("sessions").join(session::new_session_id()));
        if d.join("transcript.json").exists() {
            bail!("{} already holds a session; use --resume", d.display());
        }
        (d, false)
    };

    let cancel = Arc::new(AtomicBool::new(false));
    install_ctrlc(cancel.clone())?;

    if !headless {
        return repl::run(dir, resuming, args.overrides, task, cancel);
    }

    if !resuming && task.is_none() {
        bail!("give a task: flash -p \"fix the failing test\"");
    }
    let mut agent = start_session(&dir, resuming, &args.overrides, false, args.quiet, cancel)?.agent;
    match &task {
        Some(t) => submit(&mut agent, t, &[])?,
        None => agent.save()?,
    }
    let session_dir = agent.s.dir.display().to_string();
    match agent.run_turn() {
        Ok(out) => {
            agent.finish(out.status, &out.summary)?;
            if args.quiet && out.status == "done" {
                println!("{}", out.summary.trim_end());
            }
            let head = if out.status == "done" { "done".to_string() } else { format!("{}: {}", out.status, out.summary) };
            let line = format!("{head} · {} turns · {} · session {session_dir}", agent.s.n("turn"), cost_text(&agent));
            agent.ui.final_line(&line);
            Ok(match out.status {
                "done" => 0,
                "error" => 1,
                _ => 2,
            })
        }
        Err(()) => {
            agent.interrupted()?;
            agent.ui.final_line(&format!("interrupted · resume with: flash --resume {session_dir}"));
            Ok(130)
        }
    }
}

fn main() {
    // `flash sessions | head`: a closed pipe ends the program quietly instead of a panic
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    match run() {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("flash: {e:#}");
            std::process::exit(1);
        }
    }
}
