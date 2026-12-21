//! The `flash` command: parse the arguments and hand off to a front end. Everything else lives in the library.

use anyhow::{bail, Context, Result};
use flash::agent::{Agent, Status};
use flash::app::{self, cost_text, Launch};
use flash::config::flash_home;
use flash::session::{self, Meta};
use flash::{acp, commands, keys, mcp, repl, subagent, ui, web};
use serde_json::{json, Map, Value};
use std::io::{IsTerminal, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const SUBCOMMANDS: &[&str] = &["setup", "sub", "sessions", "trace", "stats", "models", "doctor", "check", "gc", "update", "mcp", "acp", "web", "config", "prompt"];

/// Flags that set one setting to the value that follows them. They also apply after a subcommand.
const SETTING_FLAGS: &[(&[&str], &str)] = &[
    (&["-m", "--model"], "model"),
    (&["--provider"], "provider"),
    (&["--api-base"], "api_base"),
    (&["--api-key-env"], "api_key_env"),
    (&["-e", "--effort"], "reasoning_effort"),
];

fn setting_flag(arg: &str) -> Option<&'static str> {
    SETTING_FLAGS.iter().find(|(names, _)| names.contains(&arg)).map(|(_, key)| *key)
}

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
    config [list|keys|get|set|unset]       read or change ~/.flash/config.json (flash may change safe keys itself)
    prompt [show|path [--global]|print]    where the system prompt comes from: this folder's, yours, or built in
    mcp [list|add|remove|login|tools|call] MCP servers (the model reaches them through bash)
    acp                                    Agent Client Protocol over stdio, for editors
    web [--port N] [--no-open]             the chat in a browser page (this machine only)

OPTIONS:
    -p, --print <TASK>        run TASK headless: activity on stderr, the answer on stdout, then exit
    -q, --quiet               with -p: print only the final answer
        --json                run headless; stdout is one JSON event per line, ending with a \"result\" line
        --set <KEY=VALUE>     any setting for this run (VALUE is JSON, or else text), e.g. --set backup_model=x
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

EXIT CODES (-p, --json): 0 done, 1 error, 2 stopped by a limit, 130 interrupted";

#[derive(Default, Debug)]
struct Args {
    overrides: Map<String, Value>,
    task: Vec<String>,
    print: Option<String>,
    task_file: Option<PathBuf>,
    resume: Option<String>,
    cont: bool,
    session_dir: Option<PathBuf>,
    quiet: bool,
    /// --json: events and the result as JSON lines on stdout.
    json: bool,
    /// A subcommand and its own words.
    sub: Option<(String, Vec<String>)>,
}

#[derive(Debug)]
enum Parsed {
    Run(Box<Args>),
    Help,
    Version,
}

/// One of `choices`, or an error naming them.
fn one_of(flag: &str, value: String, choices: &[&str]) -> Result<Value> {
    if !choices.contains(&value.as_str()) {
        let (last, rest) = choices.split_last().expect("choices");
        bail!("{flag} is {} or {last}", rest.join(", "));
    }
    Ok(json!(value))
}

/// Flags anywhere; a first word that is a subcommand picks the command (its words are kept apart).
fn parse_args(argv: Vec<String>) -> Result<Parsed> {
    let mut a = Args::default();
    let mut it = argv.into_iter();
    let mut rest_is_task = false;
    while let Some(arg) = it.next() {
        let mut val = |name: &str| it.next().with_context(|| format!("{name} needs a value"));
        if let Some((_, words)) = a.sub.as_mut() {
            // the subcommand's own words; model/provider flags and session choice still apply
            match arg.as_str() {
                f if setting_flag(f).is_some() => {
                    a.overrides.insert(setting_flag(f).unwrap().into(), json!(val(f)?));
                }
                "-c" | "--continue" => a.cont = true,
                "-r" | "--resume" => a.resume = it.next(),
                _ => words.push(arg),
            }
            continue;
        }
        if rest_is_task {
            a.task.push(arg);
            continue;
        }
        if a.task.is_empty() && a.print.is_none() && SUBCOMMANDS.contains(&arg.as_str()) {
            a.sub = Some((arg, vec![]));
            continue;
        }
        let mut set = |key: &str, v: Value| {
            a.overrides.insert(key.into(), v);
        };
        match arg.as_str() {
            "-h" | "--help" => return Ok(Parsed::Help),
            "-V" | "--version" => return Ok(Parsed::Version),
            f if setting_flag(f).is_some() => set(setting_flag(f).unwrap(), json!(val(f)?)),
            "--permissions" => set("permissions", one_of(&arg, val(&arg)?, &["auto", "ask", "yolo"])?),
            "--yolo" => set("permissions", json!("yolo")),
            "--sandbox" => set("sandbox", one_of(&arg, val(&arg)?, &["off", "workspace-write", "read-only"])?),
            "--no-network" => set("sandbox_network", json!(false)),
            "--chore-model" => set("chore_model", json!(val(&arg)?)),
            "--classic" => set("ui", json!("classic")),
            "-C" | "--workdir" => {
                let d = PathBuf::from(val(&arg)?);
                let d = std::fs::canonicalize(&d).with_context(|| format!("workdir {}", d.display()))?;
                set("workdir", json!(d.display().to_string()));
            }
            "--max-turns" => set("max_turns", json!(val(&arg)?.parse::<u64>().context("--max-turns takes a number")?)),
            "--max-cost" => set("max_cost_usd", json!(val(&arg)?.parse::<f64>().context("--max-cost takes a number")?)),
            "-p" | "--print" => a.print = Some(val(&arg)?),
            "-f" | "--task-file" => a.task_file = Some(PathBuf::from(val(&arg)?)),
            "-r" | "--resume" => a.resume = Some(val(&arg)?),
            "-c" | "--continue" => a.cont = true,
            "--session-dir" => a.session_dir = Some(PathBuf::from(val(&arg)?)),
            "-q" | "--quiet" => a.quiet = true,
            "--json" => a.json = true,
            "--set" => {
                let (key, value) = parse_set(&val(&arg)?)?;
                set(&key, value);
            }
            "--" => rest_is_task = true,
            s if s.starts_with('-') && s.len() > 1 => bail!("unknown option {s} (see flash --help)"),
            _ => a.task.push(arg),
        }
    }
    Ok(Parsed::Run(Box::new(a)))
}

/// `--set KEY=VALUE`: VALUE as JSON when it parses (numbers, true, lists), else as text. The keys that describe the
/// person (hooks, MCP servers, ...) are read from FLASH_HOME/config.json by every process, so they cannot be set here.
fn parse_set(arg: &str) -> Result<(String, Value)> {
    let Some((key, raw)) = arg.split_once('=').filter(|(k, _)| !k.trim().is_empty()) else {
        bail!("--set takes KEY=VALUE, e.g. --set backup_model=claude-haiku-5-5");
    };
    let key = key.trim().to_string();
    if app::PERSONAL_KEYS.contains(&key.as_str()) {
        bail!("{key} cannot be set with --set: put it in FLASH_HOME/config.json (default ~/.flash/config.json)");
    }
    Ok((key, flash::selfconfig::parse_value(raw)))
}

fn read_stdin() -> Result<String> {
    let mut s = String::new();
    std::io::stdin().read_to_string(&mut s)?;
    Ok(s)
}

fn read_task(a: &Args) -> Result<Option<String>> {
    if let Some(t) = &a.print {
        return Ok(Some(if t == "-" { read_stdin()? } else { t.clone() }));
    }
    if let Some(f) = &a.task_file {
        return Ok(Some(std::fs::read_to_string(f).with_context(|| format!("reading {}", f.display()))?));
    }
    if !a.task.is_empty() {
        return Ok(Some(a.task.join(" ")));
    }
    if !std::io::stdin().is_terminal() {
        let s = read_stdin()?;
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

/// The session to open: --resume ID, -c (the last one here), or a new one (in `new_dir` if given).
/// Returns (dir, resuming).
fn pick_session(a: &Args, new_dir: Option<&Path>, cwd: &Path) -> Result<(PathBuf, bool)> {
    if let Some(r) = &a.resume {
        return Ok((commands::find_session(r)?, true));
    }
    if a.cont {
        let d = last_session_in(cwd).with_context(|| format!("no flash session in {} to continue", cwd.display()))?;
        return Ok((d, true));
    }
    let d = new_dir.map(Path::to_path_buf).unwrap_or_else(|| flash_home().join("sessions").join(session::new_session_id()));
    if d.join("transcript.json").exists() {
        bail!("{} already holds a session; use --resume", d.display());
    }
    Ok((d, false))
}

fn install_ctrlc(cancel: Arc<AtomicBool>) -> Result<()> {
    ctrlc::set_handler(move || {
        if cancel.swap(true, Ordering::SeqCst) {
            keys::restore();
            eprintln!("\nflash: stopped");
            std::process::exit(130); // a second Ctrl+C: leave now
        }
        eprintln!("\nflash: interrupting (Ctrl+C again to quit at once)");
    })?;
    Ok(())
}

fn run_subcommand(name: &str, words: &[String], args: Args, cwd: &Path) -> Result<i32> {
    match name {
        "setup" => flash::setup::cmd_setup(),
        "sub" => subagent::run(words, &args.overrides),
        "sessions" => commands::cmd_sessions(words),
        "trace" => commands::cmd_trace(words),
        "stats" => commands::cmd_stats(words),
        "models" => commands::cmd_models(words, &args.overrides),
        "doctor" => commands::cmd_doctor(&args.overrides),
        "check" => commands::cmd_check(&args.overrides),
        "gc" => commands::cmd_gc(words),
        "update" => commands::cmd_update(),
        "config" => flash::selfconfig::cmd_config(words),
        "prompt" => flash::prompts::cmd(words),
        "mcp" => mcp::cmd(words),
        "acp" => acp::run(args.overrides),
        "web" => {
            let port = words.iter().position(|a| a == "--port").and_then(|i| words.get(i + 1)).and_then(|p| p.parse().ok()).unwrap_or(0);
            let open = !words.iter().any(|a| a == "--no-open");
            let (dir, resuming) = pick_session(&args, None, cwd)?;
            web::run(dir, resuming, args.overrides, port, open)
        }
        other => bail!("unknown command {other}"),
    }
}

/// One JSON line on stdout, flushed at once (a reader sees each event as it happens).
fn json_line(v: &Value) {
    use std::io::Write;
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "{v}");
    let _ = o.flush();
}

/// `--json`'s last line: how the run ended, the answer, the numbers, and the files changed since the message.
fn result_json(agent: &Agent, snaps: Option<&flash::snapshots::Snapshots>, status: Status, summary: &str) -> Value {
    let s = &agent.session;
    let mut result = json!({
        "type": "result",
        "status": status.as_str(),
        "exit_code": status.exit_code(),
        "summary": summary.trim_end(),
        "session": s.dir.display().to_string(),
        "turns": s.n(Meta::Turn),
        "input_tokens": s.n(Meta::InputTokens),
        "cached_tokens": s.n(Meta::CachedTokens),
        "output_tokens": s.n(Meta::OutputTokens),
        "cost_usd": agent.cost_known().then(|| s.f(Meta::CostUsd)),
        "duration_s": ((session::now() - s.f(Meta::T0)) * 10.0).round() / 10.0,
        "files_changed": [],
    });
    if let Some(snaps) = snaps {
        match files_changed(snaps) {
            Ok(changes) => result["files_changed"] = json!(changes),
            Err(e) => result["files_changed_error"] = json!(e.to_string()),
        }
    }
    result
}

fn files_changed(snaps: &flash::snapshots::Snapshots) -> Result<Vec<Value>> {
    let entries = snaps.entries();
    let commit = entries.last().and_then(|e| e["commit"].as_str()).ok_or_else(|| anyhow::anyhow!("missing checkpoint"))?;
    Ok(snaps.changes_since(commit)?.into_iter()
        .map(|c| json!({"status": c.status.to_string(), "path": c.path}))
        .collect())
}

/// `flash -p TASK` (and `--json`): one run, activity on stderr (or as JSON events on stdout), the outcome as the
/// exit code.
fn run_headless(dir: &Path, resuming: bool, args: &Args, task: Option<String>, cancel: Arc<AtomicBool>) -> Result<i32> {
    if !resuming && task.is_none() {
        bail!("give a task: flash -p \"fix the failing test\"");
    }
    let launch = Launch { dir, resuming, overrides: &args.overrides, interactive: false };
    let display = if args.json { ui::Display::headless(Box::new(|e: &ui::Event| json_line(&e.to_json()))) } else { ui::Display::new(args.quiet) };
    let mut agent = app::open_session(&launch, display, cancel)?;
    let start = match &task {
        Some(t) => app::submit(&mut agent, t, &[]),
        None => {
            agent.save()?;
            app::checkpoint(&mut agent, "resume")
        }
    };
    let snapshots = match start {
        Ok(snaps) => snaps,
        Err(e) if args.json => {
            json_line(&result_json(&agent, None, Status::Error, &e.to_string()));
            return Ok(Status::Error.exit_code());
        }
        Err(e) => return Err(e),
    };
    let session_dir = agent.session.dir.display().to_string();
    let Ok(out) = agent.run_turn() else {
        agent.interrupted()?;
        if args.json {
            json_line(&result_json(&agent, snapshots.as_ref(), Status::Interrupted, ""));
        }
        agent.ui.final_line(&format!("interrupted · resume with: flash --resume {session_dir}"));
        return Ok(Status::Interrupted.exit_code());
    };
    agent.finish(out.status, &out.summary)?;
    if args.json {
        json_line(&result_json(&agent, snapshots.as_ref(), out.status, &out.summary));
        return Ok(out.status.exit_code());
    }
    let done = out.status == Status::Done;
    if args.quiet && done {
        println!("{}", out.summary.trim_end());
    }
    let head = if done { "done".to_string() } else { format!("{}: {}", out.status, out.summary) };
    agent.ui.final_line(&format!("{head} · {} turns · {} · session {session_dir}", agent.session.n(Meta::Turn), cost_text(&agent)));
    Ok(out.status.exit_code())
}

fn run() -> Result<i32> {
    let mut args = match parse_args(std::env::args().skip(1).collect())? {
        Parsed::Run(a) => *a,
        Parsed::Help => {
            println!("{HELP}");
            return Ok(0);
        }
        Parsed::Version => {
            println!("flash {}", env!("CARGO_PKG_VERSION"));
            return Ok(0);
        }
    };
    let cwd = match args.overrides.get("workdir").and_then(|w| w.as_str()) {
        Some(w) => PathBuf::from(w),
        None => std::env::current_dir()?,
    };
    if let Some((name, words)) = args.sub.take() {
        return run_subcommand(&name, &words, args, &cwd);
    }

    let headless = args.print.is_some() || args.json || !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal();
    // the first start of the chat, with nothing set up and nothing given on the command line: set it up
    if !headless && flash::setup::first_run() && !args.overrides.contains_key("model") && !args.overrides.contains_key("provider") {
        flash::tui::start(None)?;
        let r = flash::setup::run(true);
        flash::tui::stop();
        if let Ok(Some(c)) = &r {
            println!("{}\nsaved to ~/.flash/config.json (change it any time: /config, or flash setup)\n", flash::setup::summary(c));
        }
        r?;
    }
    let task = read_task(&args)?;
    let (dir, resuming) = pick_session(&args, args.session_dir.as_deref(), &cwd)?;
    let cancel = Arc::new(AtomicBool::new(false));
    install_ctrlc(cancel.clone())?;
    if headless {
        run_headless(&dir, resuming, &args, task, cancel)
    } else {
        repl::run(dir, resuming, args.overrides, task, cancel)
    }
}

fn main() {
    // `flash sessions | head`: a closed pipe ends the program quietly instead of a panic
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_DFL) };
    flash::lean_allocator();
    match run() {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("flash: {e:#}");
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(words: &[&str]) -> Args {
        match parse_args(words.iter().map(|s| s.to_string()).collect()).unwrap() {
            Parsed::Run(a) => *a,
            other => panic!("expected a run, got {other:?}"),
        }
    }

    #[test]
    fn parses_flags_tasks_and_subcommands() {
        let a = parse(&["-m", "x", "--yolo", "fix", "it"]);
        assert_eq!(a.overrides["model"], json!("x"));
        assert_eq!(a.overrides["permissions"], json!("yolo"));
        assert_eq!(a.task, vec!["fix", "it"]);

        let a = parse(&["sub", "--write", "-m", "y", "what", "is", "this"]);
        let (name, words) = a.sub.unwrap();
        assert_eq!(name, "sub");
        assert_eq!(words, vec!["--write", "what", "is", "this"]);
        assert_eq!(a.overrides["model"], json!("y"));

        // a subcommand name later in a task is just a word
        assert_eq!(parse(&["fix", "sessions"]).task, vec!["fix", "sessions"]);
        assert_eq!(parse(&["--", "-p", "x"]).task, vec!["-p", "x"]);
    }

    #[test]
    fn rejects_bad_values_and_answers_help() {
        let p = |w: &[&str]| parse_args(w.iter().map(|s| s.to_string()).collect());
        assert!(p(&["--permissions", "maybe"]).is_err());
        assert!(p(&["--sandbox", "x"]).is_err());
        assert!(p(&["--max-turns", "many"]).is_err());
        assert!(p(&["-m"]).is_err());
        assert!(p(&["--bogus"]).is_err());
        assert!(matches!(p(&["-h"]).unwrap(), Parsed::Help));
        assert!(matches!(p(&["x", "-V"]).unwrap(), Parsed::Version));
    }
}
