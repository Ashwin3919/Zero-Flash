//! Interactive chat: `flash` with no task opens a session in the current directory. Inline (the terminal keeps
//! its scrollback and selection): a prompt, the model's streamed reply, tool lines, a status line per turn, and
//! Freehand's slash commands.

use crate::agent::Agent;
use crate::commands;
use crate::keys::Key;
use crate::permissions::Approval;
use crate::ui::Theme;
use crate::{start_session, submit};
use anyhow::Result;
use rustyline::error::ReadlineError;
use rustyline::completion::{Completer, FilenameCompleter, Pair};
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::history::DefaultHistory;
use rustyline::validate::Validator;
use rustyline::{CompletionType, Config as RlConfig, Context, EditMode, Editor, Helper};
use std::borrow::Cow;

type Rl = Editor<Complete, DefaultHistory>;

/// Tab completion: /commands, their arguments, session ids for /resume, and file paths anywhere else.
/// A grey hint shows the rest of the one command a prefix matches.
pub struct Complete {
    files: FilenameCompleter,
    sessions: Vec<String>,
}

const ALIASES: &[&str] = &["/exit", "/clear", "/branch"];

fn command_names() -> Vec<&'static str> {
    let mut v: Vec<&str> = HELP.iter().flat_map(|(_, c)| c.iter().map(|(n, _)| *n)).collect();
    v.extend(ALIASES);
    v.sort();
    v
}

fn args_for(cmd: &str) -> &'static [&'static str] {
    match cmd {
        "/effort" => &["low", "medium", "high", "xhigh", "max", "none"],
        "/theme" => &["dark", "light", "mono"],
        "/thinking" => &["on", "off"],
        "/diff" => &["all"],
        "/copy" => &["code", "2", "3"],
        "/permissions" => &["auto", "ask", "yolo"],
        "/context" => &["edit"],
        "/memory" => &["project", "user"],
        "/goal" => &["clear"],
        "/subtask" => &["--write"],
        "/sandbox" => &["off", "workspace-write", "read-only"],
        _ => &[],
    }
}

impl Completer for Complete {
    type Candidate = Pair;
    fn complete(&self, line: &str, pos: usize, ctx: &Context<'_>) -> rustyline::Result<(usize, Vec<Pair>)> {
        let head = &line[..pos];
        let pair = |s: &str, d: String| Pair { display: d, replacement: s.to_string() };
        if head.starts_with('/') && !head.contains(' ') {
            let found = command_names().into_iter().filter(|c| c.starts_with(head)).map(|c| {
                let about = HELP.iter().flat_map(|(_, cs)| cs.iter()).find(|(n, _)| *n == c).map(|(_, a)| *a).unwrap_or("");
                pair(&format!("{c} "), format!("{c:<10} {}", about.chars().take(60).collect::<String>()))
            }).collect();
            return Ok((0, found));
        }
        if let Some((cmd, arg)) = head.split_once(' ') {
            if cmd.starts_with('/') && !arg.contains(' ') {
                let start = cmd.len() + 1;
                let mut opts: Vec<String> = args_for(cmd).iter().map(|s| s.to_string()).collect();
                if cmd == "/resume" {
                    opts.extend(self.sessions.iter().cloned());
                }
                if !opts.is_empty() {
                    return Ok((start, opts.iter().filter(|o| o.starts_with(arg)).map(|o| pair(o, o.clone())).collect()));
                }
            }
        }
        let word_start = head.rfind(char::is_whitespace).map(|i| i + 1).unwrap_or(0);
        if let Some(w) = head[word_start..].strip_prefix('@') {
            let wd = std::env::current_dir().unwrap_or_default();
            return Ok((word_start, complete_at(w, &wd).into_iter().map(|c| pair(&c, c.clone())).collect()));
        }
        self.files.complete(line, pos, ctx)
    }
}

impl Hinter for Complete {
    type Hint = String;
    fn hint(&self, line: &str, pos: usize, _: &Context<'_>) -> Option<String> {
        if pos != line.len() || !line.starts_with('/') || line.contains(' ') || line.len() < 2 {
            return None;
        }
        let m: Vec<&str> = command_names().into_iter().filter(|c| c.starts_with(line)).collect();
        (m.len() == 1 && m[0] != line).then(|| m[0][line.len()..].to_string())
    }
}

impl Highlighter for Complete {
    fn highlight_hint<'h>(&self, hint: &'h str) -> Cow<'h, str> {
        Cow::Owned(format!("\x1b[2m{hint}\x1b[0m"))
    }
}
impl Validator for Complete {}
impl Helper for Complete {}
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const HELP: &[(&str, &[(&str, &str)])] = &[
    ("Conversation", &[
        ("/diff", "file changes since your last message (/diff all: since the first; /diff PATH: one file)"),
        ("/undo", "put the files back as they were before your last message"),
        ("/copy", "copy the model's last reply (/copy 2: the one before it; /copy code: a code block in it)"),
        ("/fork", "copy this conversation into a new session and go on there (also /branch)"),
        ("/btw", "a side question: answered from the conversation, not added to it"),
        ("/rewind", "go back to before one of your messages: the conversation, the files, or both (also /checkpoint)"),
        ("/compact", "summarize older messages now (/compact FOCUS steers the summary)"),
        ("/context", "what fills the context, by kind (/context edit: open the transcript in $EDITOR)"),
        ("/recap", "a one-line summary of this session"),
        ("/focus", "hide tool details: your messages and the answers only (again: show them)"),
        ("/thinking", "show the model's reasoning as it streams, or leave it out"),
        ("/export", "save this session as a web page (or Markdown: /export notes.md)"),
        ("/plan", "plan first: the model looks around read-only and proposes steps; you approve before it acts"),
        ("/goal", "a standing goal: it keeps working until the goal is met (/goal clear)"),
    ]),
    ("Agents", &[
        ("/subtask", "a helper agent works on TASK in the background; its answer comes back here (--write to let it edit)"),
        ("/tasks", "helper agents of this session: running and finished (also /bashes)"),
        ("/enter", "open a helper agent's session: watch it live and message it; esc comes back (also /agents)"),
    ]),
    ("Project", &[
        ("/init", "write or improve AGENTS.md: how to build, test and work in this repository"),
        ("/commit", "commit the changes with a message the model writes (/commit HINT to steer it)"),
        ("/pr", "push the branch and open a pull request with gh (asks before pushing)"),
        ("/review", "review the current changes for bugs (read-only; /review PATH|BRANCH)"),
        ("/security-review", "review the current changes for security problems (read-only)"),
        ("/memory", "edit AGENTS.md: this project's (default) or yours (/memory user)"),
        ("/add-dir", "another folder the model may work in (and write to, with a sandbox)"),
        ("/cd", "move this session to another folder, keeping the conversation"),
    ]),
    ("Session", &[
        ("/new", "start a new session in this directory (also /clear)"),
        ("/resume", "switch to an earlier session (/resume ID; no ID lists this folder's)"),
        ("/rename", "give this session a title"),
        ("/status", "model, key, context and cost of this session"),
        ("/session", "where this session is saved"),
        ("/config", "this session's settings (/config KEY=VALUE changes one; also /settings)"),
        ("/quit", "leave (Ctrl+D also works; also /exit)"),
    ]),
    ("Model", &[
        ("/model", "switch the model (/model NAME; no name lists what the service offers)"),
        ("/effort", "reasoning effort: low | medium | high | xhigh | max | none"),
        ("/usage", "this session's tokens and cost"),
        ("/chores", "the cheaper model for compaction, /commit and subagents (/chores MODEL, /chores off)"),
    ]),
    ("Setup", &[
        ("/permissions", "which commands ask first: auto | ask | yolo; and what is always allowed here"),
        ("/sandbox", "run bash in a sandbox: off | workspace-write | read-only [network on|off]"),
        ("/mcp", "your MCP servers and their tools"),
        ("/hooks", "your hooks"),
        ("/doctor", "check the setup: config, key, tools, folders"),
        ("/skills", "the skills a new session here is told about"),
        ("/theme", "dark, light or mono colours"),
        ("/vim", "vim keys in the input, or back to the usual ones"),
        ("/help", "commands and keys"),
    ]),
];

pub struct Repl {
    agent: Agent,
    overrides: Map<String, Value>,
    cancel: Arc<AtomicBool>,
    rl: Rl,
    vim: bool,
    /// Commands typed while a turn ran: they run when it ends.
    later: Vec<String>,
    /// Finished /subtask runs waiting to be shown: (task, answer).
    subtasks: Arc<std::sync::Mutex<Vec<(String, String)>>>,
}

fn editor(vim: bool) -> Result<Rl> {
    let cfg = RlConfig::builder()
        .edit_mode(if vim { EditMode::Vi } else { EditMode::Emacs })
        .completion_type(CompletionType::List)
        .auto_add_history(false)
        .build();
    let mut rl: Rl = Editor::with_config(cfg)?;
    let sessions = commands::all_sessions().iter().take(50).filter_map(|d| d.file_name().map(|n| n.to_string_lossy().into_owned())).collect();
    rl.set_helper(Some(Complete { files: FilenameCompleter::new(), sessions }));
    let _ = rl.load_history(&crate::config::flash_home().join("history"));
    Ok(rl)
}

fn user_pref(key: &str) -> Option<Value> {
    crate::config::read_object(&crate::config::flash_home().join("config.json")).ok().and_then(|c| c.get(key).cloned())
}

pub fn run(dir: PathBuf, resuming: bool, overrides: Map<String, Value>, first: Option<String>, cancel: Arc<AtomicBool>) -> Result<i32> {
    let mut agent = start_session(&dir, resuming, &overrides, true, false, cancel.clone())?.agent;
    let vim = user_pref("vim").and_then(|v| v.as_bool()).unwrap_or(false);
    apply_prefs(&mut agent);
    let classic = overrides.get("ui").and_then(|v| v.as_str()) == Some("classic")
        || user_pref("ui").and_then(|v| v.as_str().map(|s| s == "classic")).unwrap_or(false)
        || std::env::var("TERM").map(|t| t == "dumb").unwrap_or(false);
    let mut r = Repl { rl: editor(vim)?, agent, overrides, cancel, vim, later: vec![], subtasks: Arc::new(std::sync::Mutex::new(vec![])) };
    if !classic {
        return r.run_tui(resuming, first);
    }
    r.banner(resuming);
    let mut pending = first;
    loop {
        if pending.is_none() && !r.later.is_empty() {
            pending = Some(r.later.remove(0));
        }
        let _ = r.collect_subtasks();
        let line = match pending.take() {
            Some(t) => {
                println!("› {t}");
                t
            }
            None => match r.read_message("› ") {
                Some(l) => l,
                None => break,
            },
        };
        let text = line.trim().to_string();
        if text.is_empty() {
            continue;
        }
        let _ = r.rl.add_history_entry(&text);
        if text.starts_with('/') && !text.starts_with("//") {
            match r.command(&text) {
                Ok(true) => continue,
                Ok(false) => break,
                Err(e) => {
                    let s = r.agent.ui.warn(&format!("{e:#}"));
                    crate::out!("{s}");
                    continue;
                }
            }
        }
        if let Some(cmd) = text.strip_prefix('!') {
            if let Err(e) = r.bang(cmd.trim()) {
                crate::out!("{}", r.agent.ui.warn(&format!("{e:#}")));
            }
            continue;
        }
        r.turn(&text)?;
    }
    let _ = r.rl.save_history(&crate::config::flash_home().join("history"));
    idle(&mut r.agent);
    if r.agent.s.n("turn") > 0 {
        let cost = crate::cost_text(&r.agent);
        let s = r.agent.ui.dim(&format!("{} turns · {cost} · continue with: flash -c", r.agent.s.n("turn")));
        crate::out!("{s}");
    }
    Ok(0)
}

fn apply_prefs(agent: &mut Agent) {
    if let Some(t) = user_pref("theme").and_then(|t| t.as_str().and_then(Theme::parse)) {
        agent.ui.theme = t;
    }
    agent.ui.show_thinking = user_pref("show_thinking").and_then(|v| v.as_bool()).unwrap_or(false);
}

fn idle(agent: &mut Agent) {
    agent.s.set("status", json!("idle"));
    let _ = agent.s.save_meta();
}

impl Repl {
    fn say(&self, s: &str) {
        crate::out!("{}", self.agent.ui.dim(s));
    }

    fn banner(&self, resuming: bool) {
        let a = &self.agent;
        let head = format!("{} {} · {} · {}", a.ui.accent("flash"), env!("CARGO_PKG_VERSION"), a.cfg.model(), a.cfg.workdir().display());
        crate::out!("{head}");
        self.say(&if resuming {
            format!("continuing “{}” ({} items) · /help for commands", commands::title(&a.s.dir), a.items.len())
        } else {
            "/help for commands · Ctrl+C stops a turn · Ctrl+D quits".into()
        });
    }

    /// One message; a line ending in a backslash continues on the next. None at Ctrl+D.
    fn read_message(&mut self, prompt: &str) -> Option<String> {
        let mut buf = String::new();
        loop {
            let p = if buf.is_empty() { prompt } else { "  " };
            match self.rl.readline(p) {
                Ok(line) => {
                    if let Some(stripped) = line.strip_suffix('\\') {
                        buf.push_str(stripped);
                        buf.push('\n');
                        continue;
                    }
                    buf.push_str(&line);
                    return Some(buf);
                }
                Err(ReadlineError::Interrupted) => {
                    buf.clear();
                    continue;
                }
                Err(_) => return None,
            }
        }
    }

    fn confirm(&mut self, q: &str) -> bool {
        if crate::tui::active() {
            return crate::tui::choose(vec![format!("\x1b[1m{q}\x1b[0m"), "[y] yes   [n] no".into()], &['y', 'n']) == 'y';
        }
        matches!(self.rl.readline(&format!("{q} [y/N] ")).map(|a| a.trim().to_lowercase()).as_deref(), Ok("y" | "yes"))
    }

    /// One message to the model: @mentions expanded, images attached, the turn run on a worker thread while
    /// this one watches the keyboard (Esc stops; Enter queues what was typed; approvals are answered here).
    fn turn(&mut self, text: &str) -> Result<String> {
        let wd = self.agent.cfg.workdir();
        let (full, mentioned) = expand_mentions(text, &wd);
        if !mentioned.is_empty() {
            self.say(&format!("including {}", mentioned.join(", ")));
        }
        let images = find_images(text, &wd);
        let max = self.agent.cfg.u64("image_max_bytes").unwrap_or(4_000_000);
        let mut loaded = vec![];
        for p in &images {
            match crate::provider::load_image(&p.display().to_string(), &wd, max) {
                Ok(i) => {
                    self.say(&format!("attaching {}", p.display()));
                    loaded.push(i);
                }
                Err(e) => self.say(&format!("not attached: {e}")),
            }
        }
        submit(&mut self.agent, &full, &loaded)?;
        let mut reply = String::new();
        loop {
            self.cancel.store(false, Ordering::SeqCst);
            let (tx, rx) = std::sync::mpsc::channel::<(String, String, std::sync::mpsc::Sender<Approval>)>();
            self.agent.approver = Some(Box::new(move |cmd: &str, why: &str| {
                let (rtx, rrx) = std::sync::mpsc::channel();
                if tx.send((cmd.to_string(), why.to_string(), rtx)).is_err() {
                    return Approval::Deny;
                }
                rrx.recv().unwrap_or(Approval::Deny)
            }));
            let inbox = self.agent.inbox.clone();
            let cancel = self.cancel.clone();
            let workdir = wd.clone();
            let later = &mut self.later;
            let agent = &mut self.agent;
            let result = std::thread::scope(|scope| {
                let worker = scope.spawn(move || agent.run_turn());
                let raw = crate::keys::Raw::new();
                let mut typed = String::new();
                while !worker.is_finished() {
                    if let Ok((cmd, why, answer)) = rx.try_recv() {
                        answer.send(ask_approval(&cmd, &why, &workdir)).ok();
                        continue;
                    }
                    if raw.is_none() {
                        std::thread::sleep(std::time::Duration::from_millis(50));
                        continue;
                    }
                    match crate::keys::next(std::time::Duration::from_millis(50)) {
                        Some(Key::Esc) => {
                            if !cancel.swap(true, Ordering::SeqCst) {
                                let pg = crate::tool::RUNNING_PGID.load(Ordering::SeqCst);
                                if pg > 0 {
                                    unsafe { libc::killpg(pg, libc::SIGKILL) };
                                }
                                crate::out!("\x1b[2m⏹ stopping…\x1b[0m");
                            }
                        }
                        Some(Key::Enter) if !typed.trim().is_empty() => {
                            let msg = std::mem::take(&mut typed).trim().to_string();
                            if msg.starts_with('/') || msg.starts_with('!') {
                                crate::out!("\x1b[2m↳ {msg} runs when this turn ends (Esc stops it now)\x1b[0m");
                                later.push(msg);
                            } else {
                                crate::out!("\x1b[2m↳ queued for the next step: {msg}\x1b[0m");
                                inbox.lock().unwrap().push(msg);
                            }
                        }
                        Some(Key::Char(c)) => {
                            if typed.is_empty() {
                                eprint!("\x1b[2m(typing a message for the model; Enter queues it, Esc stops the turn)\x1b[0m\n");
                            }
                            typed.push(c);
                        }
                        Some(Key::Backspace) => {
                            typed.pop();
                        }
                        _ => {}
                    }
                }
                drop(raw);
                worker.join().unwrap_or(Err(()))
            });
            self.agent.approver = None;
            match result {
                Ok(out) => {
                    reply = out.summary.clone();
                    if out.status != "done" {
                        let s = self.agent.ui.warn(&format!("{}: {}", out.status, out.summary));
                        crate::out!("{s}");
                    }
                }
                Err(()) => {
                    self.agent.interrupted()?;
                    self.say("turn stopped");
                }
            }
            // messages queued after the model's last step start the next turn
            let left: Vec<String> = std::mem::take(&mut *self.agent.inbox.lock().unwrap());
            if left.is_empty() || self.cancel.load(Ordering::SeqCst) {
                if !left.is_empty() {
                    self.agent.inbox.lock().unwrap().extend(left);
                }
                break;
            }
            submit(&mut self.agent, &left.join("\n\n"), &[])?;
        }
        self.cancel.store(false, Ordering::SeqCst);
        idle(&mut self.agent);
        self.show_turn_diff();
        println!();
        Ok(reply)
    }

    /// A side question, streamed like a reply.
    fn side(&mut self, q: &str) -> Result<String, String> {
        self.cancel.store(false, Ordering::SeqCst);
        if crate::tui::active() {
            crate::tui::set_working(true);
        }
        let r = self.agent.side_question(q);
        if crate::tui::active() {
            crate::tui::set_working(false);
            crate::tui::set_stats(self.agent.tui_stats());
        }
        r
    }

    /// What fills the context: estimated tokens per kind, as a bar and a list.
    fn context_view(&self) {
        use crate::compaction::estimate;
        let a = &self.agent;
        let mut kinds: Vec<(&str, u64, (u8, u8, u8))> = vec![
            ("system prompt", estimate(&json!(a.prompt)), (120, 120, 220)),
            ("tool definition", estimate(&crate::tool::spec("user")), (100, 150, 200)),
        ];
        let (mut user, mut text, mut calls, mut results, mut thinking, mut notes, mut images) = (0, 0, 0, 0, 0, 0, 0);
        for m in &a.items {
            let role = m["role"].as_str().unwrap_or("");
            if let Some(s) = m["content"].as_str() {
                let n = estimate(&json!(s));
                match role {
                    "tool" => results += n,
                    "assistant" => text += n,
                    _ if s.starts_with("[harness]") => notes += n,
                    "system" => notes += n,
                    _ => user += n,
                }
            }
            for b in m["content"].as_array().into_iter().flatten() {
                let n = estimate(b);
                match b["type"].as_str().unwrap_or("") {
                    "tool_use" => calls += n,
                    "tool_result" => results += n,
                    "thinking" | "redacted_thinking" => thinking += n,
                    "image" | "image_url" => images += n,
                    "text" if b["text"].as_str().unwrap_or("").starts_with("[harness]") => notes += n,
                    "text" if role == "assistant" => text += n,
                    _ => user += n,
                }
            }
            if let Some(tc) = m.get("tool_calls") {
                calls += estimate(tc);
            }
            for k in ["reasoning_content", "reasoning"] {
                if let Some(r) = m.get(k) {
                    thinking += estimate(r);
                }
            }
        }
        kinds.extend([("your messages", user, (88, 166, 255)), ("model replies", text, (150, 110, 255)), ("tool calls", calls, (240, 190, 90)),
                      ("tool results", results, (240, 130, 90)), ("reasoning", thinking, (120, 120, 140)), ("harness notes", notes, (90, 180, 140)),
                      ("images", images, (220, 110, 180))]);
        let total: u64 = kinds.iter().map(|k| k.1).sum::<u64>().max(1);
        let window = a.window();
        let cells = 48usize;
        let scale = window.unwrap_or(total).max(total) as f64;
        let mut bar = String::new();
        let mut used = 0;
        for (_, n, (r, g, b)) in &kinds {
            let c = (((*n as f64 / scale) * cells as f64).round() as usize).max(usize::from(*n > 0));
            bar += &format!("\x1b[38;2;{r};{g};{b}m{}", "█".repeat(c));
            used += c;
        }
        bar += &format!("\x1b[38;2;60;70;85m{}\x1b[0m", "░".repeat(cells.saturating_sub(used)));
        let head = match window {
            Some(w) => format!("context ≈ {} of {} tokens ({:.0}%)", crate::meter::commas(total), crate::meter::commas(w), total as f64 / w as f64 * 100.0),
            None => format!("context ≈ {} tokens", crate::meter::commas(total)),
        };
        crate::out!("  {head}");
        crate::out!("  {bar}");
        for (name, n, (r, g, b)) in &kinds {
            if *n > 0 {
                crate::out!("  \x1b[38;2;{r};{g};{b}m■\x1b[0m {name:<16} {:>8}  {:>4.1}%", crate::meter::commas(*n), *n as f64 / total as f64 * 100.0);
            }
        }
        let at = crate::compaction::threshold(window, &crate::compaction::settings(&a.cfg));
        self.say(&format!("last request: {} tokens · {} · /compact frees space · the model can also edit its transcript",
            crate::meter::commas(a.s.n("last_context_tokens")),
            at.map(|t| format!("compaction starts at {}", crate::meter::commas(t))).unwrap_or_else(|| "no compaction point (window unknown)".into())));
    }

    /// /rewind: list your messages, or go back to before one of them.
    fn rewind(&mut self, arg: &str) -> Result<()> {
        let turns = self.agent.user_turns();
        if turns.is_empty() {
            self.say("nothing to rewind yet");
            return Ok(());
        }
        let Ok(n) = arg.parse::<usize>() else {
            for (k, (_, t)) in turns.iter().rev().enumerate().take(12) {
                crate::out!("  {}  {}", self.agent.ui.accent(&format!("{:>2}", k + 1)), t.lines().next().unwrap_or("").chars().take(90).collect::<String>());
            }
            self.say("/rewind N goes back to before message N (1 = your last)");
            return Ok(());
        };
        if n == 0 || n > turns.len() {
            anyhow::bail!("pick 1..{}", turns.len());
        }
        let (index, text) = turns[turns.len() - n].clone();
        let first = text.lines().next().unwrap_or("").chars().take(70).collect::<String>();
        let key = if crate::tui::active() {
            crate::tui::choose(vec![format!("\x1b[1mRewind to before “{first}”?\x1b[0m"),
                "[c] the conversation   [f] the files   [b] both   [n] cancel".into()], &['c', 'f', 'b', 'n'])
        } else {
            let a = self.rl.readline("rewind [c]onversation, [f]iles, [b]oth, [n]o? ").unwrap_or_default();
            a.trim().chars().next().unwrap_or('n')
        };
        if key == 'n' {
            self.say("kept");
            return Ok(());
        }
        if key == 'f' || key == 'b' {
            let snaps = crate::snapshots::Snapshots::open(&self.agent.cfg.workdir(), &self.agent.s.dir)?;
            let entries = snaps.entries();
            let label: String = text.chars().take(80).collect();
            let found = entries.iter().rposition(|e| e["label"].as_str().map(|l| label.starts_with(l) || l.starts_with(&label[..label.len().min(40)])).unwrap_or(false));
            match found {
                Some(i) => {
                    let commit = entries[i]["commit"].as_str().unwrap_or("").to_string();
                    let changes = snaps.changes_since(&commit)?;
                    let k = snaps.restore(&commit, &changes)?;
                    let kept: Vec<Value> = entries[..i].to_vec();
                    crate::session::write_json(&self.agent.s.dir.join("snapshots.json"), &Value::Array(kept))?;
                    self.say(&format!("files: {k} restored to how they were before that message"));
                }
                None => self.say("files: no snapshot found for that message (snapshots start with flash 0.1 sessions); files unchanged"),
            }
        }
        if key == 'c' || key == 'b' {
            self.agent.rewind_to(index, &text)?;
            self.say(&format!("conversation: back to before “{first}” · the message is in the input box to edit"));
            if crate::tui::active() {
                crate::tui::set_input(&text);
                crate::tui::set_stats(self.agent.tui_stats());
            }
        }
        Ok(())
    }

    /// /goal: turns until the reply says the goal is met (at most 6 more), or the person stops it.
    fn goal_turns(&mut self, goal: &str) -> Result<()> {
        let mut msg = format!("Standing goal: {goal}\n\nWork toward it until it is met, and verify it. When it is met and verified, \
end your reply with the line GOAL MET. If it cannot be met, end with GOAL BLOCKED and why.");
        for _ in 0..7 {
            let reply = if crate::tui::active() {
                let mut ed = crate::tui::Editor::new(vec![], Box::new(|_| vec![]));
                self.turn_tui(&mut ed, &msg)?
            } else {
                self.turn(&msg)?
            };
            if reply.contains("GOAL MET") || reply.contains("GOAL BLOCKED") || self.cancel.load(Ordering::SeqCst) || reply.is_empty() {
                if reply.contains("GOAL MET") {
                    self.agent.s.meta.remove("goal");
                    let _ = self.agent.s.save_meta();
                    self.say("goal met ✓");
                }
                return Ok(());
            }
            msg = format!("[harness] The standing goal is not met yet: {goal}. Continue; end with GOAL MET once it is met and verified.");
        }
        self.say("goal: stopped after 7 turns without GOAL MET; /goal again to continue");
        Ok(())
    }

    /// /subtask: a helper agent in the background; its answer is added to the context when it finishes.
    fn start_subtask(&mut self, task: &str, write: bool) -> Result<()> {
        let exe = std::env::current_exe()?;
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("sub");
        if write {
            cmd.arg("--write");
        }
        cmd.arg(task).current_dir(self.agent.cfg.workdir()).env("FLASH_SESSION", &self.agent.s.dir)
            .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null());
        let child = cmd.spawn()?;
        let done = self.subtasks.clone();
        let t = task.to_string();
        std::thread::spawn(move || {
            let out = child.wait_with_output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_else(|e| e.to_string());
            done.lock().unwrap().push((t, out));
        });
        self.say(&format!("subtask started{}: {} · its row shows below while it works; /tasks lists them",
            if write { " (may edit files)" } else { " (read-only)" }, task.chars().take(60).collect::<String>()));
        Ok(())
    }

    /// Subtasks that finished since the last look: shown, and added to the model's context.
    fn collect_subtasks(&mut self) -> Result<()> {
        let done: Vec<(String, String)> = std::mem::take(&mut *self.subtasks.lock().unwrap());
        for (task, out) in done {
            crate::out!("{}", self.agent.ui.accent(&format!("● subtask done: {}", task.chars().take(70).collect::<String>())));
            crate::tui::print_above(&format!("{}\n", out.trim_end()));
            crate::add_context(&mut self.agent, &format!("[a background subtask the person started has finished]\nTask: {task}\nResult:\n{}", out.trim_end()))?;
            self.agent.ingest_subagents();
        }
        if crate::tui::active() {
            crate::tui::set_stats(self.agent.tui_stats());
        }
        Ok(())
    }

    /// This session's helper agents, running first, then finished: (session folder, label).
    fn helper_sessions(&self) -> Vec<(String, String)> {
        let st = &self.agent.s.state_dir;
        let mut out = vec![];
        for e in std::fs::read_dir(st.join("running")).map(|d| d.flatten().collect::<Vec<_>>()).unwrap_or_default() {
            let v: Value = std::fs::read(e.path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
            if let Some(d) = v["dir"].as_str() {
                out.push((d.to_string(), format!("⠿ running  {}", v["task"].as_str().unwrap_or("").chars().take(70).collect::<String>())));
            }
        }
        for line in std::fs::read_to_string(st.join("subagents.jsonl")).unwrap_or_default().lines().rev() {
            let v: Value = serde_json::from_str(line).unwrap_or_default();
            let dir = commands::sessions_dir().join(v["session"].as_str().unwrap_or(""));
            let d = dir.display().to_string();
            if dir.is_dir() && !out.iter().any(|(x, _)| *x == d) {
                out.push((d, format!("✓ {}  {}", v["status"].as_str().unwrap_or(""), v["task"].as_str().unwrap_or("").chars().take(70).collect::<String>())));
            }
        }
        out
    }

    /// /tasks: this session's helper agents.
    fn tasks_view(&self) {
        let st = &self.agent.s.state_dir;
        let now = crate::session::now();
        let mut any = false;
        for e in std::fs::read_dir(st.join("running")).map(|d| d.flatten().collect::<Vec<_>>()).unwrap_or_default() {
            let v: Value = std::fs::read(e.path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
            crate::out!("  {} {}  {}", self.agent.ui.accent("⠿ running"), v["task"].as_str().unwrap_or(""),
                self.agent.ui.dim(&format!("turn {} · {:.0}s · {}", v["turn"].as_u64().unwrap_or(0), now - v["started"].as_f64().unwrap_or(now), v["last"].as_str().unwrap_or(""))));
            any = true;
        }
        for line in std::fs::read_to_string(st.join("subagents.jsonl")).unwrap_or_default().lines() {
            let v: Value = serde_json::from_str(line).unwrap_or_default();
            crate::out!("  {} {}  {}", if v["status"] == "done" { "✓ done   " } else { "✗ ended  " }, v["task"].as_str().unwrap_or("").chars().take(60).collect::<String>(),
                self.agent.ui.dim(&format!("{} turns · in {} out {} · {}", v["turns"], crate::meter::commas(v["input_tokens"].as_u64().unwrap_or(0)),
                    crate::meter::commas(v["output_tokens"].as_u64().unwrap_or(0)), v["session"].as_str().unwrap_or(""))));
            any = true;
        }
        if !any {
            self.say("no helper agents in this session yet (/subtask TASK starts one; the model starts them with `flash sub`)");
        }
    }

    /// The chat with the live area: the input box, what runs, and the footer.
    fn run_tui(mut self, resuming: bool, first: Option<String>) -> Result<i32> {
        let running = self.agent.s.state_dir.join("running");
        let _ = std::fs::remove_dir_all(&running);
        let _ = std::fs::create_dir_all(&running);
        let a = &self.agent;
        let home = std::env::var("HOME").unwrap_or_default();
        let folder = a.cfg.workdir().display().to_string().replacen(&home, "~", 1);
        let model = format!("{} · effort {}", a.cfg.model(), a.cfg.str("reasoning_effort").unwrap_or_default());
        let session = if resuming {
            format!("continuing “{}” · {} items", commands::title(&a.s.dir), a.items.len())
        } else {
            format!("new · {}", a.s.dir.file_name().unwrap().to_string_lossy())
        };
        print!("{}", crate::tui::banner(&model, &folder, &session,
            "/ commands · @ files · ! shell · tab completes · esc stops · ⇧⏎ new line"));
        crate::tui::start(Some(running.clone()))?;
        crate::tui::set_stats(self.agent.tui_stats());
        let history = load_history();
        let sessions: Vec<String> = commands::all_sessions().iter().take(50).filter_map(|d| d.file_name().map(|n| n.to_string_lossy().into_owned())).collect();
        let wd = self.agent.cfg.workdir();
        let mut ed = crate::tui::Editor::new(history, Box::new(move |before: &str| popup_for(before, &wd, &sessions)));
        let mut pending = first;
        let code = loop {
            if pending.is_none() && !self.later.is_empty() {
                pending = Some(self.later.remove(0));
            }
            let text = match pending.take() {
                Some(t) => t,
                None => {
                    let mut got = None;
                    loop {
                        match crate::tui::next_event(std::time::Duration::from_millis(120)) {
                            Some(ev) => match ed.handle(ev, false) {
                                crate::tui::Input::Open(dir) => view_session(Path::new(&dir), None),
                                crate::tui::Input::Submit(t) => { got = Some(t); break; }
                                crate::tui::Input::Quit => break,
                                _ => {}
                            },
                            None => {
                                crate::tui::tick();
                                if !self.subtasks.lock().unwrap().is_empty() {
                                    let _ = self.collect_subtasks();
                                }
                            }
                        }
                    }
                    match got { Some(t) => t, None => break 0 }
                }
            };
            let text = text.trim().to_string();
            if text.is_empty() {
                continue;
            }
            crate::tui::print_above(&crate::tui::echo_user(&text));
            if text.starts_with('/') && !text.starts_with("//") {
                match self.command(&text) {
                    Ok(true) => {}
                    Ok(false) => break 0,
                    Err(e) => crate::out!("{}", self.agent.ui.warn(&format!("{e:#}"))),
                }
            } else if let Some(cmd) = text.strip_prefix('!') {
                if let Err(e) = self.bang(cmd.trim()) {
                    crate::out!("{}", self.agent.ui.warn(&format!("{e:#}")));
                }
            } else if let Err(e) = self.turn_tui(&mut ed, &text) {
                crate::out!("{}", self.agent.ui.warn(&format!("{e:#}")));
            }
            crate::tui::set_stats(self.agent.tui_stats());
        };
        save_history(&ed.history);
        idle(&mut self.agent);
        crate::tui::stop();
        if self.agent.s.n("turn") > 0 {
            eprintln!("{}", self.agent.ui.dim(&format!("{} turns · {} · continue with: flash -c", self.agent.s.n("turn"), crate::cost_text(&self.agent))));
        }
        Ok(code)
    }

    /// One message, with the turn on a worker thread while this one keeps the input box live.
    fn turn_tui(&mut self, ed: &mut crate::tui::Editor, text: &str) -> Result<String> {
        let wd = self.agent.cfg.workdir();
        let (full, mentioned) = expand_mentions(text, &wd);
        if !mentioned.is_empty() {
            self.say(&format!("including {}", mentioned.join(", ")));
        }
        let max = self.agent.cfg.u64("image_max_bytes").unwrap_or(4_000_000);
        let mut loaded = vec![];
        for p in find_images(text, &wd) {
            match crate::provider::load_image(&p.display().to_string(), &wd, max) {
                Ok(i) => {
                    self.say(&format!("attaching {}", p.display()));
                    loaded.push(i);
                }
                Err(e) => self.say(&format!("not attached: {e}")),
            }
        }
        submit(&mut self.agent, &full, &loaded)?;
        let mut reply = String::new();
        loop {
            self.cancel.store(false, Ordering::SeqCst);
            let (tx, rx) = std::sync::mpsc::channel::<(String, String, std::sync::mpsc::Sender<Approval>)>();
            self.agent.approver = Some(Box::new(move |cmd: &str, why: &str| {
                let (rtx, rrx) = std::sync::mpsc::channel();
                if tx.send((cmd.to_string(), why.to_string(), rtx)).is_err() {
                    return Approval::Deny;
                }
                rrx.recv().unwrap_or(Approval::Deny)
            }));
            let inbox = self.agent.inbox.clone();
            let cancel = self.cancel.clone();
            let workdir = wd.clone();
            let later = &mut self.later;
            let agent = &mut self.agent;
            crate::tui::set_working(true);
            let result = std::thread::scope(|scope| {
                let worker = scope.spawn(move || agent.run_turn());
                while !worker.is_finished() {
                    if let Ok((cmd, why, answer)) = rx.try_recv() {
                        let cfg = crate::config::Config(crate::config::defaults());
                        let prefix = crate::permissions::asked_prefix(&cfg, &cmd, &workdir);
                        let shown: String = cmd.chars().take(400).collect();
                        let key = crate::tui::choose(vec![
                            format!("\x1b[1m? allow this command?\x1b[0m  {why}"),
                            format!("\x1b[2m$ {}\x1b[0m", shown.lines().next().unwrap_or("")),
                            format!("[y] yes   [a] always allow `{prefix}` in this project   [n] no"),
                        ], &['y', 'a', 'n']);
                        let a = match key { 'y' => Approval::Allow, 'a' => Approval::AllowAlways, _ => Approval::Deny };
                        crate::out!("  \x1b[2m{} `{}`\x1b[0m", match key { 'y' => "allowed", 'a' => "always allowed", _ => "refused" }, prefix);
                        answer.send(a).ok();
                        continue;
                    }
                    match crate::tui::next_event(std::time::Duration::from_millis(90)) {
                        Some(ev) => match ed.handle(ev, true) {
                            crate::tui::Input::Open(dir) => view_session(Path::new(&dir), Some(&rx)),
                            crate::tui::Input::Submit(msg) => {
                                if msg.starts_with('/') || msg.starts_with('!') {
                                    crate::tui::hint(&format!("{} runs when this turn ends", short_line(&msg)));
                                    later.push(msg);
                                } else {
                                    crate::tui::queued(&msg);
                                    inbox.lock().unwrap().push(msg);
                                }
                            }
                            crate::tui::Input::Interrupt => {
                                if !cancel.swap(true, Ordering::SeqCst) {
                                    let pg = crate::tool::RUNNING_PGID.load(Ordering::SeqCst);
                                    if pg > 0 {
                                        unsafe { libc::killpg(pg, libc::SIGKILL) };
                                    }
                                    crate::tui::hint("stopping…");
                                }
                            }
                            _ => {}
                        },
                        None => crate::tui::tick(),
                    }
                }
                worker.join().unwrap_or(Err(()))
            });
            crate::tui::set_working(false);
            self.agent.approver = None;
            match result {
                Ok(out) => {
                    reply = out.summary.clone();
                    if out.status != "done" {
                        crate::out!("{}", self.agent.ui.warn(&format!("{}: {}", out.status, out.summary)));
                    }
                }
                Err(()) => {
                    self.agent.interrupted()?;
                    self.say("turn stopped");
                }
            }
            let left: Vec<String> = std::mem::take(&mut *self.agent.inbox.lock().unwrap());
            if left.is_empty() || self.cancel.load(Ordering::SeqCst) {
                break;
            }
            crate::tui::print_above(&crate::tui::echo_user(&left.join("\n\n")));
            submit(&mut self.agent, &left.join("\n\n"), &[])?;
        }
        self.cancel.store(false, Ordering::SeqCst);
        idle(&mut self.agent);
        self.show_turn_diff();
        Ok(reply)
    }

    /// The files this message changed, as a short coloured diff (config "show_diffs": false turns it off).
    fn show_turn_diff(&self) {
        if !self.agent.cfg.bool("show_diffs", true) {
            return;
        }
        let Ok(snaps) = crate::snapshots::Snapshots::open(&self.agent.cfg.workdir(), &self.agent.s.dir) else { return };
        let Some(last) = snaps.entries().last().cloned() else { return };
        let commit = last["commit"].as_str().unwrap_or("").to_string();
        let Ok(changes) = snaps.changes_since(&commit) else { return };
        if changes.is_empty() {
            return;
        }
        let list: Vec<String> = changes.iter().map(|c| format!("{} {}", c.status, c.path)).collect();
        crate::out!("{}", self.agent.ui.accent(&format!("changed: {}", list.join(", "))));
        let diff = snaps.diff_since(&commit, None).unwrap_or_default();
        let lines: Vec<&str> = diff.lines().filter(|l| !l.starts_with("diff --git") && !l.starts_with("index ")).collect();
        for l in lines.iter().take(40) {
            crate::out!("{}", self.paint_diff(l));
        }
        if lines.len() > 40 {
            self.say(&format!("… {} more lines (/diff shows all, /undo puts the files back)", lines.len() - 40));
        }
    }

    fn paint_diff(&self, l: &str) -> String {
        if l.starts_with('+') && !l.starts_with("+++") {
            format!("\x1b[32m{l}\x1b[0m")
        } else if l.starts_with('-') && !l.starts_with("---") {
            format!("\x1b[31m{l}\x1b[0m")
        } else {
            self.agent.ui.dim(l)
        }
    }

    /// `!command`: run it here and put its output in the model's context (no turn starts).
    fn bang(&mut self, cmd: &str) -> Result<()> {
        let out = std::process::Command::new("bash").arg("-lc").arg(cmd).current_dir(self.agent.cfg.workdir()).output()?;
        let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
        crate::tui::print_above(&text);
        if !text.ends_with('\n') && !text.is_empty() {
            crate::tui::print_above("\n");
        }
        let code = out.status.code().unwrap_or(-1);
        self.say(&format!("exit {code} · added to the model's context"));
        let shown = crate::tool::truncate_middle(&text, 20000, None);
        crate::add_context(&mut self.agent, &format!("[the person ran `{cmd}` themselves; exit {code}]\n```\n{}\n```", shown.trim_end()))?;
        Ok(())
    }

    fn switch_to(&mut self, dir: &Path, resuming: bool) -> Result<()> {
        idle(&mut self.agent);
        let new = start_session(dir, resuming, &self.overrides, true, false, self.cancel.clone())?.agent;
        let theme = self.agent.ui.theme;
        let think = self.agent.ui.show_thinking;
        self.agent = new;
        self.agent.ui.theme = theme;
        self.agent.ui.show_thinking = think;
        Ok(())
    }

    /// Ok(false) quits.
    fn command(&mut self, line: &str) -> Result<bool> {
        let (cmd, arg) = line.split_once(char::is_whitespace).map(|(c, a)| (c, a.trim())).unwrap_or((line, ""));
        let cmd = match cmd {
            "/exit" | "/q" => "/quit",
            "/clear" => "/new",
            "/branch" => "/fork",
            "/?" | "/keybindings" | "/keys" => "/help",
            "/reset" => "/new",
            "/continue" => "/resume",
            "/checkpoint" => "/rewind",
            "/bashes" => "/tasks",
            "/settings" => "/config",
            "/cost" | "/stats" => "/usage",
            c => c,
        };
        match cmd {
            "/quit" => return Ok(false),
            "/help" => {
                for (group, cmds) in HELP {
                    crate::out!("{}", self.agent.ui.accent(group));
                    for (c, about) in *cmds {
                        crate::out!("  {c:<10} {}", self.agent.ui.dim(about));
                    }
                }
                self.say("While it works: Esc stops the turn; type and press Enter to queue a message for its next step.\n\
Keys: Tab completes commands, @paths and files; Ctrl+D quits; end a line with \\ to continue it.\n\
@path adds a file's text (or a folder's listing) to the message; image files named in a message are attached.\n\
!command runs a shell command yourself and adds its output to the model's context.");
            }
            "/status" | "/usage" => {
                let a = &self.agent;
                let key = crate::provider::key_env(&a.cfg, crate::provider::get(a.provider_name())?.as_ref());
                let key_state = key.map(|k| format!("{k} {}", if std::env::var(&k).map(|v| !v.is_empty()).unwrap_or(false) { "set" } else { "NOT set" })).unwrap_or_else(|| "none".into());
                let m = &a.s;
                crate::out!("{}", a.ui.dim(&format!(
                    "session   {} ({})\nmodel     {} via {} · effort {}\nkey       {key_state}\ncontext   {} tokens{}\ntokens    in {} (cached {}) · out {} (reasoning {})\ncalls     {} model · {} tool\ncost      {}\nelapsed   {:.1} min",
                    commands::title(&a.s.dir), a.s.dir.file_name().unwrap().to_string_lossy(), a.cfg.model(), a.provider_name(),
                    a.cfg.str("reasoning_effort").unwrap_or_default(), crate::meter::commas(a.context_tokens()),
                    a.window().map(|w| format!(" of {}", crate::meter::commas(w))).unwrap_or_default(),
                    crate::meter::commas(m.n("input_tokens")), crate::meter::commas(m.n("cached_tokens")),
                    crate::meter::commas(m.n("output_tokens")), crate::meter::commas(m.n("reasoning_tokens")),
                    m.n("model_calls"), m.n("tool_calls"), crate::cost_text(a), (crate::session::now() - m.f("t0")) / 60.0)));
                if m.n("subagents") > 0 {
                    self.say(&format!("subagents {} · in {} out {} (included above)", m.n("subagents"),
                        crate::meter::commas(m.n("subagent_input_tokens")), crate::meter::commas(m.n("subagent_output_tokens"))));
                }
            }
            "/session" => self.say(&self.agent.s.dir.display().to_string()),
            "/new" => {
                let d = commands::sessions_dir().join(crate::session::new_session_id());
                self.switch_to(&d, false)?;
                self.say("new session");
            }
            "/resume" => {
                if arg.is_empty() {
                    let here = self.agent.cfg.workdir().display().to_string();
                    let list: Vec<PathBuf> = commands::all_sessions().into_iter().filter(|d| commands::workdir_of(d) == here && *d != self.agent.s.dir && !commands::is_sub(d)).take(20).collect();
                    if list.is_empty() {
                        self.say("no other sessions in this folder");
                    }
                    for d in list {
                        self.say(&commands::session_line(&d));
                    }
                    self.say("/resume ID switches to one");
                } else {
                    let d = commands::find_session(arg)?;
                    self.switch_to(&d, true)?;
                    self.say(&format!("resumed “{}” ({} items)", commands::title(&d), self.agent.items.len()));
                }
            }
            "/rename" => {
                if arg.is_empty() {
                    anyhow::bail!("usage: /rename TITLE");
                }
                self.agent.s.set("title", json!(arg));
                self.agent.s.save_meta()?;
                self.say(&format!("renamed to “{arg}”"));
            }
            "/model" => {
                if arg.is_empty() {
                    let ids = commands::list_models(&self.agent.cfg)?;
                    for id in ids.iter().take(300) {
                        let mark = if *id == self.agent.cfg.model() { "  ← now" } else { "" };
                        crate::out!("  {id}{}", self.agent.ui.dim(mark));
                    }
                    self.say(&format!("{} models · /model NAME switches (a part of a name works if it matches one)", ids.len()));
                } else {
                    let (provider, name) = match arg.split_once(' ') {
                        Some((n, p)) if p.starts_with("--provider=") => (Some(p.trim_start_matches("--provider=")), n),
                        _ => (None, arg),
                    };
                    let name = if provider.is_none() {
                        match commands::list_models(&self.agent.cfg) {
                            Ok(ids) if !ids.iter().any(|i| i == name) => {
                                let m: Vec<&String> = ids.iter().filter(|i| i.to_lowercase().contains(&name.to_lowercase())).collect();
                                match m.len() {
                                    1 => m[0].clone(),
                                    0 => name.to_string(),
                                    _ => anyhow::bail!("{} models match: {}", m.len(), m.iter().take(8).map(|s| s.as_str()).collect::<Vec<_>>().join(", ")),
                                }
                            }
                            _ => name.to_string(),
                        }
                    } else {
                        name.to_string()
                    };
                    self.agent.switch_model(&name, provider)?;
                    self.say(&format!("model: {name}"));
                }
            }
            "/effort" => {
                if arg.is_empty() {
                    self.say(&format!("effort: {} (low | medium | high | xhigh | max | none)", self.agent.cfg.str("reasoning_effort").unwrap_or_default()));
                } else if ["low", "medium", "high", "xhigh", "max", "none"].contains(&arg) {
                    self.agent.cfg.0.insert("reasoning_effort".into(), json!(arg));
                    self.agent.save_config()?;
                    self.say(&format!("effort: {arg}"));
                } else {
                    anyhow::bail!("effort is low, medium, high, xhigh, max or none");
                }
            }
            "/thinking" => {
                let on = match arg {
                    "on" | "full" | "show" => true,
                    "off" | "hide" => false,
                    _ => !self.agent.ui.show_thinking,
                };
                self.agent.ui.show_thinking = on;
                crate::config::save_setting("show_thinking", json!(on))?;
                self.say(if on { "reasoning is shown as it streams" } else { "reasoning is left out" });
            }
            "/theme" => {
                let t = Theme::parse(if arg.is_empty() { "dark" } else { arg }).ok_or_else(|| anyhow::anyhow!("theme is dark, light or mono"))?;
                self.agent.ui.theme = t;
                crate::config::save_setting("theme", json!(t.name()))?;
                crate::out!("theme: {} · {} · {}", self.agent.ui.accent("accent"), self.agent.ui.dim("dim"), self.agent.ui.warn("warning"));
            }
            "/vim" if crate::tui::active() => {
                self.say("vim keys are in the classic chat: start it with `flash --classic`");
            }
            "/vim" => {
                self.vim = !self.vim;
                let _ = self.rl.save_history(&crate::config::flash_home().join("history"));
                self.rl = editor(self.vim)?;
                crate::config::save_setting("vim", json!(self.vim))?;
                self.say(if self.vim { "vim keys on (Esc for normal mode)" } else { "vim keys off" });
            }
            "/diff" => {
                let snaps = crate::snapshots::Snapshots::open(&self.agent.cfg.workdir(), &self.agent.s.dir)?;
                let entries = snaps.entries();
                let base = if arg == "all" { entries.first() } else { entries.last() };
                let Some(base) = base else {
                    self.say("no checkpoint yet: one is taken before each message");
                    return Ok(true);
                };
                let path = if arg.is_empty() || arg == "all" { None } else { Some(arg) };
                let diff = snaps.diff_since(base["commit"].as_str().unwrap_or(""), path)?;
                if diff.trim().is_empty() {
                    self.say("no file changes");
                } else {
                    for l in diff.lines() {
                        let s = if l.starts_with('+') && !l.starts_with("+++") {
                            self.agent.ui.accent(l)
                        } else if l.starts_with('-') && !l.starts_with("---") {
                            self.agent.ui.warn(l)
                        } else {
                            self.agent.ui.dim(l)
                        };
                        crate::out!("{s}");
                    }
                }
            }
            "/undo" => {
                let snaps = crate::snapshots::Snapshots::open(&self.agent.cfg.workdir(), &self.agent.s.dir)?;
                loop {
                    let entries = snaps.entries();
                    let Some(last) = entries.last().cloned() else {
                        self.say("nothing to undo in this session");
                        break;
                    };
                    let commit = last["commit"].as_str().unwrap_or("").to_string();
                    let label = last["label"].as_str().unwrap_or("").to_string();
                    let changes = snaps.changes_since(&commit)?;
                    if changes.is_empty() {
                        snaps.drop_last()?;
                        self.say(&format!("no file changes since before “{label}”; looking one message further back"));
                        continue;
                    }
                    crate::out!("Restore the files to how they were before “{label}”:");
                    for c in changes.iter().take(30) {
                        let what = match c.status { 'A' => "remove (added)", 'D' => "restore (deleted)", _ => "restore" };
                        crate::out!("  {}{}", self.agent.ui.dim(&format!("{what:<18}")), c.path);
                    }
                    if changes.len() > 30 {
                        self.say(&format!("  … {} more", changes.len() - 30));
                    }
                    if self.confirm("Undo these changes?") {
                        let n = snaps.restore(&commit, &changes)?;
                        snaps.drop_last()?;
                        self.agent.s.journal("undo", json!({"files": n, "label": label}));
                        self.say(&format!("restored {n} file(s); the conversation is unchanged (tell the model if it matters)"));
                    } else {
                        self.say("kept");
                    }
                    break;
                }
            }
            "/copy" => {
                let replies = self.agent.replies();
                let (n, code) = match arg {
                    "code" => (0, true),
                    a => (a.parse::<usize>().unwrap_or(1).saturating_sub(1), false),
                };
                let Some(text) = replies.get(n) else {
                    self.say("no reply to copy");
                    return Ok(true);
                };
                let text = if code {
                    let blocks: Vec<&str> = text.split("```").collect();
                    blocks.get(1).map(|b| b.split_once('\n').map(|(_, rest)| rest).unwrap_or(b).to_string()).ok_or_else(|| anyhow::anyhow!("that reply has no code block"))?
                } else {
                    text.clone()
                };
                if copy_to_clipboard(&text) {
                    self.say(&format!("copied {} characters", text.chars().count()));
                } else {
                    crate::out!("{text}");
                    self.say("no clipboard tool found (pbcopy, wl-copy, xclip); printed instead");
                }
            }
            "/fork" => {
                let d = commands::sessions_dir().join(crate::session::new_session_id());
                std::fs::create_dir_all(d.join(".state"))?;
                for f in ["transcript.json", "config.json", "prompt.md", "task.md"] {
                    let _ = std::fs::copy(self.agent.s.dir.join(f), d.join(f));
                }
                let mut m = self.agent.s.meta.clone();
                m.insert("session_id".into(), json!(crate::session::new_session_id()));
                m.insert("forked_from".into(), json!(self.agent.s.dir.display().to_string()));
                crate::session::write_json(&d.join(".state/meta.json"), &Value::Object(m))?;
                let from = self.agent.s.dir.file_name().unwrap().to_string_lossy().into_owned();
                self.switch_to(&d, true)?;
                self.say(&format!("forked {from} → {} (the original is unchanged)", d.file_name().unwrap().to_string_lossy()));
            }
            "/context" if arg != "edit" => self.context_view(),
            "/context" => {
                let paused = crate::tui::active().then(crate::tui::suspend);
                let editor = std::env::var("VISUAL").or_else(|_| std::env::var("EDITOR")).unwrap_or_else(|_| "vi".into());
                self.agent.save()?;
                let st = std::process::Command::new("sh").arg("-c").arg(format!("{editor} \"$1\"")).arg("sh").arg(self.agent.s.transcript_path()).status();
                if let Some(dir) = paused {
                    crate::tui::resume(dir);
                }
                let st = st?;
                if st.success() {
                    let before = self.agent.items.len();
                    self.agent.adopt_edits("between turns");
                    self.say(&format!("transcript: {before} -> {} items (sent as edited next turn)", self.agent.items.len()));
                }
            }
            "/export" => {
                let out = if arg.is_empty() { PathBuf::from(format!("{}.html", self.agent.s.dir.file_name().unwrap().to_string_lossy())) } else { PathBuf::from(arg) };
                self.agent.save()?;
                commands::export(&self.agent.s.dir, &out)?;
                self.say(&format!("saved {}", out.display()));
            }
            "/init" => {
                self.turn("Read this repository and write AGENTS.md at its root (improve it if it exists): what the project is, \
how to install, build, run and test it (exact commands, which you should try), the layout of the main folders, and conventions \
a coding agent must follow here. Keep it under 150 lines, facts only, no filler. Reply with a short summary of what you wrote.")?;
            }
            "/commit" => {
                // a chore: the cheaper chore_model for this turn, if one is set
                let main = self.agent.cfg.model();
                let chore = self.agent.cfg.str("chore_model");
                if let Some(c) = &chore {
                    self.agent.cfg.0.insert("model".into(), json!(c));
                    self.say(&format!("using the chore model {c}"));
                }
                let hint = if arg.is_empty() { String::new() } else { format!(" Guidance from the person: {arg}.") };
                let r = self.turn(&format!("Commit the current changes in this git repository. Look at `git status` and `git diff` (staged \
and unstaged) first. Stage what belongs together (not build output, secrets or unrelated files), write a concise commit message \
in the style of this repository's recent `git log`, and commit. Do not push. Reply with the commit's hash and message.{hint}"));
                self.agent.cfg.0.insert("model".into(), json!(main));
                r?;
            }
            "/pr" => {
                let hint = if arg.is_empty() { String::new() } else { format!(" Guidance from the person: {arg}.") };
                self.turn(&format!("Open a pull request for the current branch with the gh CLI. If there are uncommitted changes, \
commit them first. If the branch is the default branch, create a new descriptively named branch. Push it and run `gh pr create` \
with a clear title and a body that summarizes the change and how it was tested. Reply with the pull request's URL.{hint}"))?;
            }
            "/plan" => {
                if arg.is_empty() {
                    anyhow::bail!("usage: /plan TASK — the model investigates read-only and proposes a plan before acting");
                }
                self.agent.plan_mode = true;
                let r = self.turn(&format!("[plan mode] Plan this task before doing it: {arg}\n\nInvestigate as much as you need, \
but do not change anything: your commands run in a read-only sandbox this turn. Reply with a short numbered plan (the files \
to change and how to verify), and any question you need answered first."));
                self.agent.plan_mode = false;
                r?;
                if self.confirm("Carry out this plan?") {
                    self.turn("Go ahead and carry out the plan above, then verify it as planned.")?;
                } else {
                    self.say("not carried out; say what to change, or /plan again");
                }
            }
            "/chores" => {
                if !arg.is_empty() {
                    let v = if arg == "off" || arg == "none" { Value::Null } else { json!(arg) };
                    self.agent.cfg.0.insert("chore_model".into(), v);
                    self.agent.save_config()?;
                }
                let m = &self.agent.s;
                self.say(&format!("chore model: {} (compaction summaries, /commit, subagents)\nsubagents: {} · {} run · in {} out {} · {}\n\
(\"chore_model\" and \"subagent_model\" in ~/.flash/config.json set the defaults; /chores off uses the main model)",
                    self.agent.cfg.str("chore_model").unwrap_or_else(|| format!("none: the main model, {}", self.agent.cfg.model())),
                    if self.agent.cfg.bool("subagents", true) { "on" } else { "off" }, m.n("subagents"),
                    crate::meter::commas(m.n("subagent_input_tokens")), crate::meter::commas(m.n("subagent_output_tokens")),
                    if self.agent.cost_known() { format!("${:.4}", m.f("subagent_cost_usd")) } else { "cost unknown".into() }));
            }
            "/permissions" => {
                if !arg.is_empty() {
                    if !["auto", "ask", "yolo"].contains(&arg) {
                        anyhow::bail!("permissions is auto, ask or yolo");
                    }
                    self.agent.cfg.0.insert("permissions".into(), json!(arg));
                    self.agent.save_config()?;
                }
                let wd = self.agent.cfg.workdir();
                let always = crate::permissions::allowed_here(&wd);
                self.say(&format!("permissions: {} (auto: ask before risky commands · ask: before any that is not read-only · yolo: never)\n\
always allowed in this project: {}\nthis session: {}\n(\"permissions\" in ~/.flash/config.json sets the default)",
                    crate::permissions::mode(&self.agent.cfg),
                    if always.is_empty() { "nothing".into() } else { always.join(", ") },
                    if self.agent.session_allow.is_empty() { "nothing more".into() } else { self.agent.session_allow.join(", ") }));
            }
            "/sandbox" => {
                for word in arg.split_whitespace() {
                    match word {
                        "off" | "workspace-write" | "read-only" => { self.agent.cfg.0.insert("sandbox".into(), json!(word)); }
                        "network" => {}
                        "on" => { self.agent.cfg.0.insert("sandbox_network".into(), json!(true)); }
                        "no-network" | "offline" => { self.agent.cfg.0.insert("sandbox_network".into(), json!(false)); }
                        w => anyhow::bail!("unknown {w:?}: /sandbox off | workspace-write | read-only [network on | no-network]"),
                    }
                }
                if arg.contains("network off") {
                    self.agent.cfg.0.insert("sandbox_network".into(), json!(false));
                }
                self.agent.save_config()?;
                let sb = crate::sandbox::Sandbox::from_config(&self.agent.cfg, &self.agent.cfg.workdir(), &self.agent.s.dir, false);
                self.say(&format!("sandbox: {} (\"sandbox\" in ~/.flash/config.json sets the default)", sb.describe()));
            }
            "/btw" | "/recap" => {
                let q = if cmd == "/recap" {
                    "Summarize this whole session in one line: what was asked, what was done, what is open.".to_string()
                } else if arg.is_empty() {
                    anyhow::bail!("usage: /btw QUESTION");
                } else {
                    arg.to_string()
                };
                let was_focus = self.agent.ui.focus;
                match self.side(&q) {
                    Ok(_) => {}
                    Err(e) => crate::out!("{}", self.agent.ui.warn(&e)),
                }
                self.agent.ui.focus = was_focus;
                self.say("(side answer: not added to the conversation)");
            }
            "/compact" => {
                let before = self.agent.context_tokens();
                match self.agent.compact_with(true, (!arg.is_empty()).then_some(arg)) {
                    Ok(true) => self.say(&format!("compacted: about {} -> {} tokens", crate::meter::commas(before), crate::meter::commas(self.agent.context_tokens()))),
                    Ok(false) => self.say("nothing to compact yet (the recent messages are all kept)"),
                    Err(_) => self.say("stopped"),
                }
                if crate::tui::active() {
                    crate::tui::set_stats(self.agent.tui_stats());
                }
            }
            "/rewind" => self.rewind(arg)?,
            "/focus" => {
                self.agent.ui.focus = !self.agent.ui.focus;
                self.say(if self.agent.ui.focus { "focus view: tool details hidden (/focus shows them again)" } else { "tool details shown" });
            }
            "/goal" => {
                match arg {
                    "" => {
                        let g = self.agent.s.meta.get("goal").and_then(|g| g.as_str()).map(String::from);
                        self.say(&match g { Some(g) => format!("goal: {g}  (/goal clear removes it)"), None => "no goal; /goal CONDITION sets one".into() });
                    }
                    "clear" | "off" => {
                        self.agent.s.meta.remove("goal");
                        self.agent.s.save_meta()?;
                        self.agent.queue_note("[harness] the person cleared the standing goal.");
                        self.say("goal cleared");
                    }
                    g => {
                        self.agent.s.set("goal", json!(g));
                        self.agent.s.save_meta()?;
                        self.say(&format!("goal set: {g}"));
                        self.goal_turns(g)?;
                    }
                }
            }
            "/subtask" => {
                let write = arg.starts_with("--write");
                let task = arg.trim_start_matches("--write").trim();
                if task.is_empty() {
                    anyhow::bail!("usage: /subtask [--write] TASK");
                }
                self.start_subtask(task, write)?;
            }
            "/tasks" => self.tasks_view(),
            "/enter" | "/agents" | "/open" => {
                let list = self.helper_sessions();
                if list.is_empty() {
                    self.say("no helper agents in this session yet");
                } else if let Ok(n) = arg.parse::<usize>() {
                    let (dir, _) = list.get(n.wrapping_sub(1)).cloned().ok_or_else(|| anyhow::anyhow!("pick 1..{}", list.len()))?;
                    if crate::tui::active() {
                        view_session(Path::new(&dir), None);
                    } else {
                        self.say(&format!("open it in the interface, or continue it as a chat: /resume {}", Path::new(&dir).file_name().unwrap().to_string_lossy()));
                    }
                } else {
                    for (k, (dir, label)) in list.iter().enumerate() {
                        crate::out!("  {}  {label}  {}", self.agent.ui.accent(&format!("{:>2}", k + 1)), self.agent.ui.dim(&Path::new(dir).file_name().unwrap().to_string_lossy()));
                    }
                    self.say("/enter N opens one (while they run: ↓ selects a row, ⏎ opens it)");
                }
            }
            "/review" | "/security-review" => {
                let target = if arg.is_empty() { "the uncommitted changes (`git diff HEAD` and untracked files)".to_string() } else { format!("`{arg}`") };
                let what = if cmd == "/review" {
                    "correctness bugs: wrong logic, unhandled cases, broken error handling, races, resource leaks, API misuse"
                } else {
                    "security problems: injection, path traversal, unsafe deserialization, secrets in code, missing authorization, unsafe defaults"
                };
                self.agent.plan_mode = true;
                let r = self.turn(&format!("Review {target} in this repository for {what}. Read the surrounding code where needed. \
Report only real findings, most severe first, each with file:line, what goes wrong and a concrete failing scenario; say \
plainly if there are none. No style comments. Do not change any files: your commands run read-only this turn."));
                self.agent.plan_mode = false;
                r?;
            }
            "/memory" => {
                let wd = self.agent.cfg.workdir();
                let file = if arg == "user" {
                    crate::config::flash_home().join("AGENTS.md")
                } else {
                    let root = std::process::Command::new("git").arg("-C").arg(&wd).args(["rev-parse", "--show-toplevel"]).output().ok()
                        .filter(|o| o.status.success()).map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim())).unwrap_or(wd.clone());
                    if root.join("CLAUDE.md").exists() && !root.join("AGENTS.md").exists() { root.join("CLAUDE.md") } else { root.join("AGENTS.md") }
                };
                let before = std::fs::read_to_string(&file).unwrap_or_default();
                let paused = crate::tui::active().then(crate::tui::suspend);
                let editor = std::env::var("VISUAL").or_else(|_| std::env::var("EDITOR")).unwrap_or_else(|_| "vi".into());
                let st = std::process::Command::new("sh").arg("-c").arg(format!("{editor} \"$1\"")).arg("sh").arg(&file).status();
                if let Some(dir) = paused {
                    crate::tui::resume(dir);
                }
                st?;
                let after = std::fs::read_to_string(&file).unwrap_or_default();
                if after != before {
                    let shown: String = after.chars().take(20000).collect();
                    self.agent.queue_note(&format!("[harness] the person updated {}; it now reads:\n{shown}", file.display()));
                    self.say(&format!("saved {} · the model gets the new text with your next message", file.display()));
                } else {
                    self.say("no changes");
                }
            }
            "/add-dir" => {
                if arg.is_empty() {
                    let dirs: Vec<String> = self.agent.cfg.get("extra_dirs").and_then(|d| d.as_array()).into_iter().flatten().filter_map(|d| d.as_str().map(String::from)).collect();
                    self.say(&if dirs.is_empty() { "no extra folders; /add-dir PATH adds one".into() } else { format!("extra folders: {}", dirs.join(", ")) });
                } else {
                    let p = std::fs::canonicalize(expand_tilde(arg)).map_err(|e| anyhow::anyhow!("{arg}: {e}"))?;
                    let mut dirs = self.agent.cfg.get("extra_dirs").and_then(|d| d.as_array()).cloned().unwrap_or_default();
                    if !dirs.contains(&json!(p.display().to_string())) {
                        dirs.push(json!(p.display().to_string()));
                    }
                    self.agent.cfg.0.insert("extra_dirs".into(), Value::Array(dirs));
                    self.agent.save_config()?;
                    self.agent.queue_note(&format!("[harness] the person added the folder {} to this session: you may read and change files there.", p.display()));
                    self.say(&format!("added {} (writable in the workspace sandbox too)", p.display()));
                }
            }
            "/cd" => {
                if arg.is_empty() {
                    anyhow::bail!("usage: /cd PATH");
                }
                let p = std::fs::canonicalize(expand_tilde(arg)).map_err(|e| anyhow::anyhow!("{arg}: {e}"))?;
                if !p.is_dir() {
                    anyhow::bail!("{} is not a folder", p.display());
                }
                self.agent.cfg.0.insert("workdir".into(), json!(p.display().to_string()));
                self.agent.save_config()?;
                self.agent.queue_note(&format!("[harness] the person moved this session to the folder {}: your commands now run there.", p.display()));
                self.say(&format!("now working in {}", p.display()));
            }
            "/config" => {
                if let Some((k, v)) = arg.split_once('=') {
                    let (k, v) = (k.trim(), v.trim());
                    let val: Value = serde_json::from_str(v).unwrap_or_else(|_| json!(v));
                    self.agent.cfg.0.insert(k.into(), val.clone());
                    self.agent.save_config()?;
                    self.say(&format!("{k} = {val} (this session; ~/.flash/config.json for every new one)"));
                    if ["provider", "api_base", "api_key_env"].contains(&k) {
                        self.say("the service changes take effect in a /new session");
                    }
                } else {
                    let mut keys: Vec<(&String, &Value)> = self.agent.cfg.0.iter().filter(|(k, v)| !v.is_null() && !k.starts_with('_') && (arg.is_empty() || k.contains(arg))).collect();
                    keys.sort_by(|a, b| a.0.cmp(b.0));
                    for (k, v) in keys {
                        crate::out!("  {}{}", self.agent.ui.accent(&format!("{k:<24}")), v);
                    }
                    self.say("/config KEY=VALUE changes one for this session");
                }
            }
            "/hooks" => {
                let cfg = crate::config::read_object(&crate::config::flash_home().join("config.json")).unwrap_or_default();
                match cfg.get("hooks").and_then(|h| h.as_object()) {
                    Some(h) if !h.is_empty() => {
                        for (event, list) in h {
                            crate::out!("  {}  {}", self.agent.ui.accent(&format!("{event:<17}")), list);
                        }
                    }
                    _ => self.say("no hooks; they go in ~/.flash/config.json under \"hooks\" (pre_bash, post_bash, post_turn, on_session_start)"),
                }
            }
            "/doctor" => {
                let _ = commands::cmd_doctor(&self.overrides);
            }
            "/mcp" if crate::tui::active() => {
                let servers = crate::mcp::servers();
                if servers.is_empty() {
                    self.say("no MCP servers; add one with `flash mcp add NAME -- COMMAND [ARGS...]`");
                }
                for (name, spec) in servers {
                    crate::out!("{}", self.agent.ui.accent(&name));
                    match crate::mcp::Client::open(&spec).and_then(|mut c| c.tools()) {
                        Ok(tools) => {
                            for t in tools {
                                let d = t["description"].as_str().unwrap_or("").lines().next().unwrap_or("").to_string();
                                crate::out!("  {}  {}", t["name"].as_str().unwrap_or(""), self.agent.ui.dim(&d));
                            }
                        }
                        Err(e) => crate::out!("  {}", self.agent.ui.warn(&e.to_string())),
                    }
                }
            }
            "/mcp" => {
                let names = crate::mcp::server_names();
                if names.is_empty() {
                    self.say("no MCP servers; add one with `flash mcp add NAME -- COMMAND [ARGS...]`");
                }
                for n in names {
                    crate::out!("{}", self.agent.ui.accent(&n));
                    let _ = crate::mcp::cmd(&["tools".into(), n.clone()]);
                }
            }
            "/skills" => {
                let skills = crate::context::skills(&self.agent.cfg.workdir());
                if skills.is_empty() {
                    self.say("no skills: a skill is a folder with a SKILL.md in ~/.flash/skills or the repository's .agents/skills");
                }
                for s in skills {
                    crate::out!("  {} {}", self.agent.ui.accent(&s.name), self.agent.ui.dim(&format!("{} ({})", s.description, s.path.display())));
                }
            }
            other => anyhow::bail!("unknown command {other}; /help lists them"),
        }
        Ok(true)
    }
}

fn expand_tilde(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest),
        None if p == "~" => PathBuf::from(std::env::var("HOME").unwrap_or_default()),
        None => PathBuf::from(p),
    }
}

fn short_line(s: &str) -> String {
    let l = s.lines().next().unwrap_or("");
    if l.chars().count() > 40 { l.chars().take(39).collect::<String>() + "…" } else { l.to_string() }
}

fn load_history() -> Vec<String> {
    std::fs::read_to_string(crate::config::flash_home().join("history"))
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.starts_with("#V"))
        .map(|l| l.replace("\\n", "\n"))
        .collect()
}

fn save_history(h: &[String]) {
    let start = h.len().saturating_sub(1000);
    let body: String = h[start..].iter().map(|e| e.replace('\n', "\\n") + "\n").collect();
    let _ = std::fs::write(crate::config::flash_home().join("history"), format!("#V2\n{body}"));
}

/// The menu under the input: /commands, their arguments, @paths.
fn popup_for(before: &str, workdir: &Path, sessions: &[String]) -> Vec<(String, String)> {
    let word_start = before.rfind(char::is_whitespace).map(|i| i + 1).unwrap_or(0);
    let word = &before[word_start..];
    if let Some(w) = word.strip_prefix('@') {
        return complete_at(w, workdir).into_iter().take(8).map(|c| (c, String::new())).collect();
    }
    if !before.starts_with('/') {
        return vec![];
    }
    match before.split_once(' ') {
        None => command_names().into_iter().filter(|c| c.starts_with(before)).map(|c| {
            let about = HELP.iter().flat_map(|(_, cs)| cs.iter()).find(|(n, _)| *n == c).map(|(_, a)| *a).unwrap_or("");
            (c.to_string(), about.to_string())
        }).collect(),
        Some((cmd, arg)) if !arg.contains(' ') => {
            let mut opts: Vec<String> = args_for(cmd).iter().map(|s| s.to_string()).collect();
            if cmd == "/resume" {
                opts.extend(sessions.iter().cloned());
            }
            opts.into_iter().filter(|o| o.starts_with(arg) && o != arg).map(|o| (o, String::new())).collect()
        }
        _ => vec![],
    }
}

type Ask = (String, String, std::sync::mpsc::Sender<Approval>);

/// Inside a helper agent's session: its conversation so far, then live as it works. Typed messages go to its
/// inbox for its next step; Esc comes back. The main session's output waits meanwhile; its approval requests are
/// still answered here.
fn view_session(dir: &Path, approvals: Option<&std::sync::mpsc::Receiver<Ask>>) {
    let meta = commands::meta(dir);
    let title = meta["title"].as_str().unwrap_or("subagent").trim_start_matches("[sub] ").to_string();
    let id = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    crate::tui::hold(true, Some(format!("subagent: {}", title.chars().take(40).collect::<String>())));
    let bar = |s: &str| format!("\x1b[38;2;88;166;255m── {s} {}\x1b[0m\n", "─".repeat(crate::tui::screen_cols().saturating_sub(s.chars().count() + 5).min(90)));
    crate::tui::print_view(&format!("\n{}", bar(&format!("◆ entered subagent {id}"))));
    let journal = dir.join("log/journal.jsonl");
    let mut offset = 0usize;
    let mut md = crate::render::Markdown::new();
    let mut ed = crate::tui::Editor::new(vec![], Box::new(|_| vec![]));
    let mut last_poll = std::time::Instant::now() - std::time::Duration::from_secs(1);
    loop {
        if last_poll.elapsed() > std::time::Duration::from_millis(250) {
            last_poll = std::time::Instant::now();
            if let Ok(text) = std::fs::read_to_string(&journal) {
                let fresh = &text[offset.min(text.len())..];
                if let Some(end) = fresh.rfind('\n') {
                    for line in fresh[..=end].lines() {
                        if let Ok(ev) = serde_json::from_str::<Value>(line) {
                            let out = render_event(&ev, dir, &mut md);
                            if !out.is_empty() {
                                crate::tui::print_view(&out);
                            }
                        }
                    }
                    offset += end + 1;
                }
            }
        }
        if let Some(rx) = approvals {
            if let Ok((cmd, why, answer)) = rx.try_recv() {
                // the main session needs an answer: show it here, the person stays inside
                let k = crate::tui::choose(vec![format!("\x1b[1m? the main session asks to run:\x1b[0m  {why}"),
                    format!("\x1b[2m$ {}\x1b[0m", cmd.lines().next().unwrap_or("")), "[y] yes   [n] no".into()], &['y', 'n']);
                answer.send(if k == 'y' { Approval::Allow } else { Approval::Deny }).ok();
            }
        }
        match crate::tui::next_event(std::time::Duration::from_millis(90)) {
            Some(ev) => match ed.handle(ev, true) {
                crate::tui::Input::Interrupt => break, // Esc / Ctrl+C: back to the main session
                crate::tui::Input::Submit(msg) => {
                    let running = commands::meta(dir)["status"] == json!("running");
                    if running {
                        use std::io::Write;
                        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(dir.join(".state/inbox.jsonl")) {
                            let _ = writeln!(f, "{}", json!({"text": msg, "ts": crate::session::now()}));
                        }
                        crate::tui::print_view(&format!("\x1b[38;2;88;166;255m›\x1b[0m \x1b[1m{msg}\x1b[0m  \x1b[2m(sent: it reads it before its next step)\x1b[0m\n"));
                    } else {
                        crate::tui::print_view(&format!("\x1b[2mthis subagent has finished; continue it as a chat with /resume {id}\x1b[0m\n"));
                    }
                }
                _ => {}
            },
            None => crate::tui::tick(),
        }
    }
    let rest = md.flush(crate::ui::Theme::Dark);
    if !rest.is_empty() {
        crate::tui::print_view(&format!("{rest}\n"));
    }
    crate::tui::print_view(&bar("◆ back to the main session"));
    crate::tui::hold(false, None);
}

/// One journal line of a session, as it would have looked on screen.
fn render_event(ev: &Value, dir: &Path, md: &mut crate::render::Markdown) -> String {
    let dim = |s: &str| format!("\x1b[2m{s}\x1b[0m");
    let theme = crate::ui::Theme::Dark;
    match ev["kind"].as_str().unwrap_or("") {
        "user" => {
            let t = ev["text"].as_str().unwrap_or("");
            // the helper's own instructions come first; show the question
            let t = if t.starts_with("[subagent]") { t.split_once("\n\n").map(|x| x.1).unwrap_or(t) } else { t };
            let t = t.strip_prefix("[a message from the person, who is watching this session] ").unwrap_or(t);
            format!("\x1b[38;2;88;166;255m›\x1b[0m \x1b[1m{}\x1b[0m\n", t.lines().next().unwrap_or(""))
        }
        "assistant" => {
            let mut s = md.feed(&format!("{}\n", ev["text"].as_str().unwrap_or("")), theme);
            s += &md.flush(theme);
            s
        }
        "tool_call" => {
            let a: Value = serde_json::from_str(ev["args"].as_str().unwrap_or("{}")).unwrap_or_default();
            let cmd = a["command"].as_str().unwrap_or("");
            let first: String = cmd.lines().next().unwrap_or("").chars().take(crate::tui::screen_cols().saturating_sub(8)).collect();
            format!("\x1b[38;2;88;166;255m●\x1b[0m {}\n{}\n", a["description"].as_str().unwrap_or("bash"), dim(&format!("  $ {first}")))
        }
        "tool_result" => {
            let mut s = dim(&format!("  └ exit {}, {}s", ev["exit_code"], ev["duration_s"])) + "\n";
            if let Some(f) = ev["output"].as_str() {
                let out = std::fs::read_to_string(f).unwrap_or_default();
                let body: Vec<&str> = out.lines().skip(1).filter(|l| !l.trim().is_empty()).collect();
                for l in body.iter().take(4) {
                    s += &dim(&format!("    {}", l.chars().take(crate::tui::screen_cols().saturating_sub(8)).collect::<String>()));
                    s.push('\n');
                }
                if body.len() > 4 {
                    s += &dim(&format!("    … {} more lines", body.len() - 4));
                    s.push('\n');
                }
            }
            s
        }
        "tool_blocked" => dim(&format!("  └ refused: {}", ev["reason"].as_str().unwrap_or(""))) + "\n",
        "compaction" => dim("  ✎ compacted its context") + "\n",
        "retry" => dim(&format!("  ↻ {}", ev["reason"].as_str().unwrap_or(""))) + "\n",
        "finish" => format!("\x1b[38;2;120;210;150m✓ finished: {}\x1b[0m {}\n", ev["status"].as_str().unwrap_or(""),
                            dim(&format!("· {} turns", commands::meta(dir)["turn"]))),
        _ => String::new(),
    }
}

/// Ask at the keyboard about a command (the terminal is already in key mode while a turn runs).
fn ask_approval(cmd: &str, why: &str, workdir: &Path) -> Approval {
    let cfg = crate::config::Config(crate::config::defaults());
    let prefix = crate::permissions::asked_prefix(&cfg, cmd, workdir);
    let shown: String = cmd.chars().take(300).collect();
    crate::out!("\x1b[33m? allow this command?\x1b[0m {why}\n\x1b[2m  $ {shown}\x1b[0m");
    eprint!("  [y] yes   [a] always allow `{prefix}` in this project   [n] no : ");
    loop {
        match crate::keys::next(std::time::Duration::from_millis(200)) {
            Some(Key::Char('y' | 'Y')) | Some(Key::Enter) => {
                crate::out!("yes");
                return Approval::Allow;
            }
            Some(Key::Char('a' | 'A')) => {
                crate::out!("always");
                return Approval::AllowAlways;
            }
            Some(Key::Char('n' | 'N')) | Some(Key::Esc) => {
                crate::out!("no");
                return Approval::Deny;
            }
            None if unsafe { libc::isatty(0) } != 1 => return Approval::Deny,
            _ => {}
        }
    }
}

/// `@path` mentions: a file's text is added to the message (up to 256 KB), a folder's listing; images are
/// attached by find_images. Returns the message and what was included.
pub fn expand_mentions(text: &str, workdir: &Path) -> (String, Vec<String>) {
    let re = regex::Regex::new(r"(^|\s)@([^\s]+)").unwrap();
    let mut extra = String::new();
    let mut names = vec![];
    for c in re.captures_iter(text) {
        let raw = c[2].trim_end_matches([',', '.', ')', ';', '?', '!', ':']);
        let p = workdir.join(raw);
        if names.contains(&raw.to_string()) {
            continue;
        }
        if p.is_dir() {
            let mut list: Vec<String> = std::fs::read_dir(&p).map(|d| d.flatten().map(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                if e.path().is_dir() { n + "/" } else { n }
            }).collect()).unwrap_or_default();
            list.sort();
            list.truncate(300);
            extra += &format!("\n\n<folder path=\"{raw}\">\n{}\n</folder>", list.join("\n"));
            names.push(raw.to_string());
        } else if p.is_file() {
            let low = raw.to_lowercase();
            if ["png", "jpg", "jpeg", "gif", "webp"].iter().any(|e| low.ends_with(&format!(".{e}"))) {
                continue; // attached as an image
            }
            let size = p.metadata().map(|m| m.len()).unwrap_or(0);
            match std::fs::read(&p).ok().and_then(|b| String::from_utf8(b).ok()) {
                Some(body) if size <= 256 * 1024 => {
                    extra += &format!("\n\n<file path=\"{raw}\">\n{}\n</file>", body.trim_end());
                    names.push(raw.to_string());
                }
                _ => {
                    extra += &format!("\n\n[{raw} is {size} bytes or not text; read it with bash if needed]");
                    names.push(format!("{raw} (path only)"));
                }
            }
        }
    }
    (format!("{text}{extra}"), names)
}

/// Completions for a path being typed after `@`.
fn complete_at(word: &str, workdir: &Path) -> Vec<String> {
    let (dir, prefix) = match word.rfind('/') {
        Some(i) => (&word[..=i], &word[i + 1..]),
        None => ("", word),
    };
    let base = workdir.join(dir);
    let mut out: Vec<String> = std::fs::read_dir(&base).map(|d| d.flatten().filter_map(|e| {
        let n = e.file_name().to_string_lossy().into_owned();
        if !n.starts_with(prefix) || (n.starts_with('.') && !prefix.starts_with('.')) {
            return None;
        }
        Some(format!("@{dir}{n}{}", if e.path().is_dir() { "/" } else { "" }))
    }).collect()).unwrap_or_default();
    out.sort();
    out
}

/// Image files a message names: plain or quoted paths, and paths with `\ ` escapes (a file dropped in a terminal).
pub fn find_images(text: &str, workdir: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    let mut tokens = vec![];
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match (c, quote) {
            ('\\', None) if chars.peek() == Some(&' ') => {
                cur.push(' ');
                chars.next();
            }
            ('"' | '\'', None) if cur.is_empty() => quote = Some(c),
            (q, Some(open)) if q == open => {
                quote = None;
                tokens.push(std::mem::take(&mut cur));
            }
            (c, None) if c.is_whitespace() => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            (c, _) => cur.push(c),
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    for t in tokens {
        let t = t.trim_end_matches([',', '.', ')', ';', '?', '!', ':', '"', '\'']);
        let low = t.to_lowercase();
        if !["png", "jpg", "jpeg", "gif", "webp"].iter().any(|e| low.ends_with(&format!(".{e}"))) {
            continue;
        }
        let p = if let Some(rest) = t.strip_prefix("~/") { PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(rest) } else { PathBuf::from(t) };
        let p = if p.is_absolute() { p } else { workdir.join(p) };
        if p.is_file() && !out.contains(&p) {
            out.push(p);
        }
    }
    out
}

fn copy_to_clipboard(text: &str) -> bool {
    use std::io::Write;
    for (cmd, args) in [("pbcopy", vec![]), ("wl-copy", vec![]), ("xclip", vec!["-selection", "clipboard"])] {
        if let Ok(mut c) = std::process::Command::new(cmd).args(&args).stdin(std::process::Stdio::piped()).spawn() {
            if let Some(mut i) = c.stdin.take() {
                let _ = i.write_all(text.as_bytes());
            }
            if c.wait().map(|s| s.success()).unwrap_or(false) {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completes_commands_and_args() {
        let c = Complete { files: FilenameCompleter::new(), sessions: vec!["20261211-000000-abcdef".into()] };
        let h = DefaultHistory::new();
        let ctx = Context::new(&h);
        let (start, m) = c.complete("/ef", 3, &ctx).unwrap();
        assert_eq!((start, m.iter().map(|p| p.replacement.as_str()).collect::<Vec<_>>()), (0, vec!["/effort "]));
        let (_, m) = c.complete("/di", 3, &ctx).unwrap();
        assert_eq!(m.len(), 1); // /diff
        let (_, m) = c.complete("/d", 2, &ctx).unwrap();
        assert_eq!(m.len(), 2); // /diff, /doctor
        let (start, m) = c.complete("/theme l", 8, &ctx).unwrap();
        assert_eq!((start, m[0].replacement.as_str()), (7, "light"));
        let (_, m) = c.complete("/resume 2026", 12, &ctx).unwrap();
        assert_eq!(m[0].replacement, "20261211-000000-abcdef");
        assert_eq!(c.hint("/und", 4, &ctx).as_deref(), Some("o"));
        assert_eq!(c.hint("/e", 2, &ctx), None); // /effort, /exit, /export: no single match
    }
    #[test]
    fn finds_dropped_images() {
        let d = std::env::temp_dir().join(format!("flash-img-{}", std::process::id()));
        std::fs::create_dir_all(d.join("my dir")).unwrap();
        std::fs::write(d.join("my dir/shot one.png"), b"\x89PNG\r\n\x1a\n").unwrap();
        std::fs::write(d.join("a.jpg"), b"\xff\xd8\xff").unwrap();
        let msg = format!("look at {}/my\\ dir/shot\\ one.png and what is a.jpg? not b.png", d.display());
        let found = find_images(&msg, &d);
        assert_eq!(found, vec![d.join("my dir/shot one.png"), d.join("a.jpg")]);
    }
}
