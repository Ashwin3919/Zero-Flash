//! Interactive chat: `flash` with no task opens a session in the current directory. Inline (the terminal keeps
//! its scrollback and selection): a prompt, the model's streamed reply, tool lines, a status line per turn, and
//! Freehand's slash commands.

mod complete;
mod goal;
mod mentions;
mod plan;
mod settings;
mod slash;
mod steps;
mod turn;
mod usage_chart;
mod viewer;

use crate::agent::Agent;
use crate::commands;
use crate::permissions::Approval;
use crate::session::Meta;
use crate::ui::Theme;
use crate::app::{self, add_context, cost_text, Launch};
use anyhow::Result;
use complete::{popup_for, Complete};
use goal::{goal_verdict, GoalVerdict};
use mentions::{expand_mentions, short_line};
use rustyline::completion::FilenameCompleter;
use rustyline::error::ReadlineError;
use rustyline::history::DefaultHistory;
use rustyline::{CompletionType, Config as RlConfig, EditMode, Editor};
use serde_json::{json, Map, Value};
use slash::Flow;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use viewer::view_session;

pub use mentions::find_images;

/// A pending approval: (command, why it needs one, where to send the answer).
type Ask = (String, String, std::sync::mpsc::Sender<Approval>);

type Rl = Editor<Complete, DefaultHistory>;


pub struct Repl {
    agent: Agent,
    overrides: Map<String, Value>,
    cancel: Arc<AtomicBool>,
    rl: Rl,
    vim: bool,
    /// Commands typed while a turn ran: they run when it ends.
    later: Vec<String>,
    /// Finished /subtask runs waiting to be shown: (task, answer, the session that started it).
    subtasks: Arc<std::sync::Mutex<Vec<(String, String, PathBuf)>>>,
    /// Side questions asked during a turn: where their answers arrive, and how many are still out.
    asides: (std::sync::mpsc::Sender<turn::AsideDone>, std::sync::mpsc::Receiver<turn::AsideDone>),
    asides_pending: usize,
    /// The last turn that ended in an error, for /issue.
    last_error: Option<String>,
}

/// Ctrl+X in the classic chat: quit, whatever is typed.
struct QuitKey;

impl rustyline::ConditionalEventHandler for QuitKey {
    fn handle(&self, _: &rustyline::Event, _: rustyline::RepeatCount, _: bool, _: &rustyline::EventContext) -> Option<rustyline::Cmd> {
        crate::tui::request_quit();
        Some(rustyline::Cmd::Interrupt)
    }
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
    rl.bind_sequence(rustyline::KeyEvent::ctrl('X'), rustyline::EventHandler::Conditional(Box::new(QuitKey)));
    Ok(rl)
}

/// The chat's sessions: interactive, output on this terminal.
fn open(dir: &Path, resuming: bool, overrides: &Map<String, Value>, cancel: Arc<AtomicBool>) -> Result<Agent> {
    app::open_session(&Launch { dir, resuming, overrides, interactive: true }, crate::ui::Display::new(false), cancel)
}

fn user_pref(key: &str) -> Option<Value> {
    crate::config::read_object(&crate::config::flash_home().join("config.json")).ok().and_then(|c| c.get(key).cloned())
}

pub fn run(dir: PathBuf, resuming: bool, overrides: Map<String, Value>, first: Option<String>, cancel: Arc<AtomicBool>) -> Result<i32> {
    let mut agent = open(&dir, resuming, &overrides, cancel.clone())?;
    let vim = user_pref("vim").and_then(|v| v.as_bool()).unwrap_or(false);
    apply_prefs(&mut agent);
    let classic = overrides.get("ui").and_then(|v| v.as_str()) == Some("classic")
        || user_pref("ui").and_then(|v| v.as_str().map(|s| s == "classic")).unwrap_or(false)
        || std::env::var("TERM").map(|t| t == "dumb").unwrap_or(false);
    let mut r = Repl { rl: editor(vim)?, agent, overrides, cancel, vim, later: vec![], subtasks: Arc::new(std::sync::Mutex::new(vec![])), last_error: None,
                       asides: std::sync::mpsc::channel(), asides_pending: 0 };
    if !classic {
        return r.run_tui(resuming, first);
    }
    r.banner(resuming);
    let mut pending = first;
    loop {
        if crate::tui::quit_requested() {
            break;
        }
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
                Ok(Flow::Continue) => continue,
                Ok(Flow::Quit) => break,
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
    if r.agent.session.n(Meta::Turn) > 0 {
        let cost = cost_text(&r.agent);
        let s = r.agent.ui.dim(&format!("{} turns · {cost} · continue with: flash -c", r.agent.session.n(Meta::Turn)));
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
    agent.session.set(Meta::Status, json!("idle"));
    let _ = agent.session.save_meta();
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
            format!("continuing “{}” ({} items) · /help for commands", commands::title(&a.session.dir), a.items().len())
        } else {
            "/help for commands · Ctrl+C stops a turn · Ctrl+X quits".into()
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
                Err(ReadlineError::Interrupted) if crate::tui::quit_requested() => return None,
                Err(ReadlineError::Interrupted) => {
                    buf.clear();
                    continue;
                }
                Err(_) => return None,
            }
        }
    }

    /// A line of text from the person, in the interface or the classic chat; None when left empty or cancelled.
    fn ask_line(&mut self, title: &str, help: &str) -> Option<String> {
        if crate::tui::active() {
            return crate::tui::prompt(title, help, "", false).filter(|s| !s.trim().is_empty());
        }
        self.rl.readline(&format!("{title} ({help}): ")).ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
    }

    fn confirm(&mut self, q: &str) -> bool {
        if crate::tui::active() {
            return crate::tui::choose(vec![format!("\x1b[1m{q}\x1b[0m"), "[⏎/y] yes   [esc/n] no".into()], &['y', 'n']) == 'y';
        }
        matches!(self.rl.readline(&format!("{q} [y/N] ")).map(|a| a.trim().to_lowercase()).as_deref(), Ok("y" | "yes"))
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
            crate::tui::set_stats(self.agent.stats());
        }
        r
    }

    /// Every part of the context: (kind, estimated tokens, the item's index in the transcript, a one-line preview).
    fn context_parts(&self) -> Vec<(&'static str, u64, Option<usize>, String)> {
        use crate::compaction::estimate;
        let a = &self.agent;
        let line = |s: &str| s.lines().find(|l| !l.trim().is_empty()).unwrap_or("").chars().take(90).collect::<String>();
        let mut v = vec![
            ("system prompt", estimate(&json!(a.prompt())), None, String::new()),
            ("tool definition", estimate(&crate::tool::spec("user")), None, "bash".to_string()),
        ];
        for (i, m) in a.items().iter().enumerate() {
            let role = m["role"].as_str().unwrap_or("");
            if let Some(s) = m["content"].as_str() {
                let kind = match role {
                    "tool" => "tool results",
                    "assistant" => "model replies",
                    _ if s.starts_with("[harness]") => "harness notes",
                    "system" => "harness notes",
                    _ => "your messages",
                };
                v.push((kind, estimate(&json!(s)), Some(i), line(s)));
            }
            for b in m["content"].as_array().into_iter().flatten() {
                let text = b["text"].as_str().unwrap_or("");
                let (kind, preview) = match b["type"].as_str().unwrap_or("") {
                    "tool_use" => ("tool calls", format!("$ {}", line(b["input"]["command"].as_str().unwrap_or("")))),
                    "tool_result" => ("tool results", line(&(crate::compaction::text(&b["content"]) + b["content"].as_str().unwrap_or("")))),
                    "thinking" | "redacted_thinking" => ("reasoning", line(b["thinking"].as_str().unwrap_or(""))),
                    "image" | "image_url" => ("images", "[image]".to_string()),
                    "text" if text.starts_with("[harness]") => ("harness notes", line(text)),
                    "text" if role == "assistant" => ("model replies", line(text)),
                    _ => ("your messages", line(text)),
                };
                v.push((kind, estimate(b), Some(i), preview));
            }
            if let Some(tc) = m.get("tool_calls") {
                let cmd = tc[0]["function"]["arguments"].as_str()
                    .and_then(|a| serde_json::from_str::<Value>(a).ok())
                    .and_then(|a| a["command"].as_str().map(|c| format!("$ {}", line(c))))
                    .unwrap_or_default();
                v.push(("tool calls", estimate(tc), Some(i), cmd));
            }
            for k in ["reasoning_content", "reasoning"] {
                if let Some(r) = m.get(k) {
                    v.push(("reasoning", estimate(r), Some(i), line(r.as_str().unwrap_or(""))));
                }
            }
        }
        v
    }

    /// Tokens per kind of context, in a fixed order.
    fn context_kinds(&self) -> Vec<(&'static str, u64)> {
        let parts = self.context_parts();
        CONTEXT_KINDS.iter().map(|(k, _)| (*k, parts.iter().filter(|p| p.0 == *k).map(|p| p.1).sum())).collect()
    }

    /// The largest parts of one kind: where they are in the transcript and how they start.
    fn context_kind(&self, kind: &str) {
        let mut parts: Vec<_> = self.context_parts().into_iter().filter(|p| p.0 == kind).collect();
        parts.sort_by_key(|a| std::cmp::Reverse(a.1));
        crate::out!("  {}", self.agent.ui.accent(&format!("{kind}: the largest of {}", parts.len())));
        for (_, n, i, preview) in parts.iter().take(10) {
            let at = i.map(|i| format!("item {i}")).unwrap_or_default();
            crate::out!("  {:>8}  {}  {preview}", crate::meter::commas(*n), self.agent.ui.dim(&format!("{at:<9}")));
        }
        self.say("/context edit opens the transcript: remove what is not needed any more · /compact summarizes");
    }

    /// What fills the context: estimated tokens per kind, as a bar and a list.
    fn context_view(&self) {
        let a = &self.agent;
        let kinds: Vec<(&str, u64, (u8, u8, u8))> = self.context_kinds().into_iter()
            .zip(CONTEXT_KINDS.iter()).map(|((k, n), (_, c))| (k, n, *c)).collect();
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
            crate::meter::commas(a.session.n(Meta::LastContextTokens)),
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
            let snaps = crate::snapshots::Snapshots::open(&self.agent.cfg.workdir(), &self.agent.session.dir)?;
            let entries = snaps.entries();
            let before = crate::session::sha_json(&self.agent.items()[..index]);
            match crate::snapshots::find_for(&entries, &before, &text) {
                Ok(i) => {
                    let commit = entries[i]["commit"].as_str().unwrap_or("").to_string();
                    let changes = snaps.changes_since(&commit)?;
                    let k = snaps.restore(&commit, &changes)?;
                    let kept: Vec<Value> = entries[..i].to_vec();
                    crate::session::write_json(&self.agent.session.dir.join("snapshots.json"), &Value::Array(kept))?;
                    self.say(&format!("files: {k} restored to how they were before that message"));
                }
                Err(why) => self.say(&format!("files: {why}; files unchanged")),
            }
        }
        if key == 'c' || key == 'b' {
            self.agent.rewind_to(index, &text)?;
            self.say(&format!("conversation: back to before “{first}” · the message is in the input box to edit"));
            if crate::tui::active() {
                crate::tui::set_input(&text);
                crate::tui::set_stats(self.agent.stats());
            }
        }
        Ok(())
    }

    /// /goal: turns until the last line of a reply says GOAL MET or GOAL BLOCKED (at most 7), a turn ends any other
    /// way than done (an error or a limit is not retried), or the person stops it.
    fn goal_turns(&mut self, goal: &str) -> Result<()> {
        let mut msg = format!("Standing goal: {goal}\n\nWork toward it until it is met, and verify it. When it is met and verified, \
end your reply with the line GOAL MET. If it cannot be met, end with GOAL BLOCKED and why.");
        for _ in 0..7 {
            let out = self.turn(&msg)?;
            if out.status != crate::agent::Status::Done {
                self.say(&format!("goal: stopped, the turn ended ({}); /goal again to continue", out.status));
                return Ok(());
            }
            match goal_verdict(&out.summary) {
                GoalVerdict::Met => {
                    self.agent.session.remove(Meta::Goal);
                    let _ = self.agent.session.save_meta();
                    self.say("goal met ✓");
                    return Ok(());
                }
                GoalVerdict::Blocked(why) => {
                    self.say(&format!("goal blocked: {why}"));
                    return Ok(());
                }
                GoalVerdict::Continue if out.summary.trim().is_empty() => return Ok(()),
                GoalVerdict::Continue => {}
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
        cmd.arg(task).current_dir(self.agent.cfg.workdir()).env("FLASH_SESSION", &self.agent.session.dir)
            .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::null());
        let child = cmd.spawn()?;
        let done = self.subtasks.clone();
        let t = task.to_string();
        let origin = self.agent.session.dir.clone();
        std::thread::spawn(move || {
            let out = child.wait_with_output().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()).unwrap_or_else(|e| e.to_string());
            done.lock().unwrap().push((t, out, origin));
        });
        self.say(&format!("subtask started{}: {} · its row shows below while it works; /tasks lists them",
            if write { " (may edit files)" } else { " (read-only)" }, task.chars().take(60).collect::<String>()));
        Ok(())
    }

    /// Show side answers that arrived after their turn ended; `wait`: block until every one is in.
    fn collect_asides(&mut self, wait: bool) {
        while self.asides_pending > 0 {
            let got = if wait { self.asides.1.recv().ok() } else { self.asides.1.try_recv().ok() };
            let Some((q, r)) = got else { break };
            self.asides_pending -= 1;
            turn::print_aside(&q, &r, self.agent.ui.theme);
            if let Ok(a) = r {
                self.agent.record_aside(&a);
                if crate::tui::active() {
                    crate::tui::set_stats(self.agent.stats());
                }
            }
        }
    }

    /// Subtasks that finished since the last look: shown, and added to the model's context.
    /// One started in another session (the person moved on with /new or /resume) is kept for that session instead,
    /// and added to its context when it is opened again.
    fn collect_subtasks(&mut self) -> Result<()> {
        let done: Vec<(String, String, PathBuf)> = std::mem::take(&mut *self.subtasks.lock().unwrap());
        for (task, out, origin) in done {
            let short: String = task.chars().take(70).collect();
            let text = format!("[a background subtask the person started has finished]\nTask: {task}\nResult:\n{}", out.trim_end());
            if origin != self.agent.session.dir {
                keep_for_later(&origin, &text)?;
                crate::out!("{}", self.agent.ui.accent(&format!("● subtask done: {short} · it belongs to the session “{}”; \
its answer is added there when you /resume it", commands::title(&origin))));
                continue;
            }
            crate::out!("{}", self.agent.ui.accent(&format!("● subtask done: {short}")));
            crate::tui::print_above(&format!("{}\n", out.trim_end()));
            add_context(&mut self.agent, &text)?;
            self.agent.ingest_subagents();
        }
        if crate::tui::active() {
            crate::tui::set_stats(self.agent.stats());
        }
        Ok(())
    }

    /// This session's helper agents, running first, then finished: (session folder, label).
    fn helper_sessions(&self) -> Vec<(String, String)> {
        let st = &self.agent.session.state_dir;
        let mut out = vec![];
        for e in std::fs::read_dir(st.join("running")).map(|d| d.flatten().collect::<Vec<_>>()).unwrap_or_default() {
            let v: Value = std::fs::read(e.path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
            if v["finished"].is_string() {
                continue; // listed below, from subagents.jsonl
            }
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

    /// The process of a helper agent that is still running, by its session folder.
    fn running_pid(&self, dir: &str) -> Option<i32> {
        let running = self.agent.session.state_dir.join("running");
        std::fs::read_dir(running).ok()?.flatten().find_map(|e| {
            let v: Value = std::fs::read(e.path()).ok().and_then(|b| serde_json::from_slice(&b).ok())?;
            (v["dir"].as_str() == Some(dir) && !v["finished"].is_string()).then(|| v["pid"].as_i64()).flatten().map(|p| p as i32).filter(|p| *p > 0)
        })
    }

    /// /tasks: this session's helper agents.
    fn tasks_view(&self) {
        let st = &self.agent.session.state_dir;
        let now = crate::session::now();
        let mut any = false;
        for e in std::fs::read_dir(st.join("running")).map(|d| d.flatten().collect::<Vec<_>>()).unwrap_or_default() {
            let v: Value = std::fs::read(e.path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
            if v["finished"].is_string() {
                continue;
            }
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
        let running = self.agent.session.state_dir.join("running");
        let _ = std::fs::remove_dir_all(&running);
        let _ = std::fs::create_dir_all(&running);
        let a = &self.agent;
        let home = std::env::var("HOME").unwrap_or_default();
        let folder = a.cfg.workdir().display().to_string().replacen(&home, "~", 1);
        let model = format!("{} · effort {}", a.cfg.model(), a.cfg.str("reasoning_effort").unwrap_or_default());
        let session = if resuming {
            format!("continuing “{}” · {} items", commands::title(&a.session.dir), a.items().len())
        } else {
            format!("new · {}", a.session.dir.file_name().unwrap().to_string_lossy())
        };
        print!("{}", crate::tui::banner(&model, &folder, &session,
            "/ commands · @ files · ! shell · tab completes · esc stops · ⇧⏎ new line"));
        crate::tui::start(Some(running.clone()))?;
        crate::tui::set_stats(self.agent.stats());
        let history = load_history();
        let sessions: Vec<String> = commands::all_sessions().iter().take(50).filter_map(|d| d.file_name().map(|n| n.to_string_lossy().into_owned())).collect();
        let wd = self.agent.cfg.workdir();
        let mut ed = crate::tui::Editor::new(history, Box::new(move |before: &str| popup_for(before, &wd, &sessions)));
        let mut pending = first;
        let code = loop {
            if crate::tui::quit_requested() {
                break 0;
            }
            if pending.is_none() && !self.later.is_empty() {
                pending = Some(self.later.remove(0));
            }
            self.refresh_menu_values();
            let text = match pending.take() {
                Some(t) => t,
                None => {
                    let mut got = None;
                    loop {
                        match crate::tui::next_event(std::time::Duration::from_millis(120)) {
                            Some(ev) => match ed.handle(ev, false) {
                                crate::tui::Input::Open(dir) => {
                                    view_session(Path::new(&dir), None);
                                    if crate::tui::quit_requested() {
                                        break;
                                    }
                                }
                                crate::tui::Input::Submit(t) => { got = Some(t); break; }
                                crate::tui::Input::Steps => self.steps_view(),
                                crate::tui::Input::Quit => break,
                                _ => {}
                            },
                            None => {
                                crate::tui::tick();
                                self.collect_asides(false);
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
                    Ok(Flow::Continue) => {}
                    Ok(Flow::Quit) => break 0,
                    Err(e) => crate::out!("{}", self.agent.ui.warn(&format!("{e:#}"))),
                }
            } else if let Some(cmd) = text.strip_prefix('!') {
                if let Err(e) = self.bang(cmd.trim()) {
                    crate::out!("{}", self.agent.ui.warn(&format!("{e:#}")));
                }
            } else if let Err(e) = self.turn_tui(&mut ed, &text) {
                crate::out!("{}", self.agent.ui.warn(&format!("{e:#}")));
            }
            crate::tui::set_stats(self.agent.stats());
        };
        save_history(&ed.history);
        idle(&mut self.agent);
        crate::tui::stop();
        if self.agent.session.n(Meta::Turn) > 0 {
            eprintln!("{}", self.agent.ui.dim(&format!("{} turns · {} · continue with: flash -c", self.agent.session.n(Meta::Turn), cost_text(&self.agent))));
        }
        Ok(code)
    }

    /// The files this message changed, on one line (config "show_diffs": false turns it off).
    fn show_turn_diff(&self) {
        if !self.agent.cfg.bool("show_diffs", true) {
            return;
        }
        let Ok(snaps) = crate::snapshots::Snapshots::open(&self.agent.cfg.workdir(), &self.agent.session.dir) else { return };
        let Some(last) = snaps.entries().last().cloned() else { return };
        let commit = last["commit"].as_str().unwrap_or("").to_string();
        let Ok(changes) = snaps.changes_since(&commit) else { return };
        if changes.is_empty() {
            return;
        }
        // One line, not the diff itself: the reply above often ends with something for the user to do, and a long
        // diff after it pushes that out of sight. /diff shows the lines.
        let diff = snaps.diff_since(&commit, None).unwrap_or_default();
        crate::out!("{}", self.agent.ui.accent(&changed_line(&changes, &diff)));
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
        add_context(&mut self.agent, &format!("[the person ran `{cmd}` themselves; exit {code}]\n```\n{}\n```", shown.trim_end()))?;
        Ok(())
    }

    /// Reopen this session with the prompt in effect now (this folder's, yours, or the built-in one), keeping the
    /// conversation. Returns where the prompt came from.
    fn restart(&mut self) -> Result<crate::prompts::Resolved> {
        idle(&mut self.agent);
        let dir = self.agent.session.dir.clone();
        let r = crate::prompts::refresh_session(&dir, &self.agent.cfg.workdir())?;
        self.agent.session.unlock();
        match open(&dir, true, &self.overrides, self.cancel.clone()) {
            Ok(new) => {
                let (theme, think) = (self.agent.ui.theme, self.agent.ui.show_thinking);
                self.agent = new;
                self.agent.ui.theme = theme;
                self.agent.ui.show_thinking = think;
                Ok(r)
            }
            Err(e) => {
                self.agent.session.lock()?;
                Err(e)
            }
        }
    }

    fn switch_to(&mut self, dir: &Path, resuming: bool) -> Result<()> {
        idle(&mut self.agent);
        let new = open(dir, resuming, &self.overrides, self.cancel.clone())?;
        let theme = self.agent.ui.theme;
        let think = self.agent.ui.show_thinking;
        self.agent = new;
        self.agent.ui.theme = theme;
        self.agent.ui.show_thinking = think;
        self.take_kept()
    }

    /// Subtask answers that finished while this session was not open: into its context now.
    fn take_kept(&mut self) -> Result<()> {
        let f = kept_file(&self.agent.session.dir);
        let Ok(text) = std::fs::read_to_string(&f) else { return Ok(()) };
        let _ = std::fs::remove_file(&f);
        for v in text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
            if let Some(t) = v["text"].as_str() {
                add_context(&mut self.agent, t)?;
                self.say("a subtask started in this session finished while it was closed: its answer is in the context");
            }
        }
        self.agent.ingest_subagents();
        Ok(())
    }
}

/// Where a session's subtask answers wait while it is not the open one.
fn kept_file(session: &Path) -> PathBuf {
    session.join(".state").join("kept-subtasks.jsonl")
}

fn keep_for_later(session: &Path, text: &str) -> Result<()> {
    use std::io::Write;
    let mut f = std::fs::OpenOptions::new().create(true).append(true).open(kept_file(session))?;
    writeln!(f, "{}", json!({"text": text}))?;
    Ok(())
}

/// The kinds /context counts, in order, with their colour.
const CONTEXT_KINDS: &[(&str, (u8, u8, u8))] = &[
    ("system prompt", (120, 120, 220)),
    ("tool definition", (100, 150, 200)),
    ("your messages", (88, 166, 255)),
    ("model replies", (150, 110, 255)),
    ("tool calls", (240, 190, 90)),
    ("tool results", (240, 130, 90)),
    ("reasoning", (120, 120, 140)),
    ("harness notes", (90, 180, 140)),
    ("images", (220, 110, 180)),
];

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

/// After a reply: which files changed and by how much, on one line.
/// "changed 2 files: src/a.rs +9 −5, notes.md (new) +3 · /diff shows them, /undo puts them back"
fn changed_line(changes: &[crate::snapshots::Change], diff: &str) -> String {
    let mut counts: Vec<(String, usize, usize)> = vec![];
    for l in diff.lines() {
        if let Some(rest) = l.strip_prefix("diff --git a/") {
            let path = rest.split_once(" b/").map(|(a, _)| a).unwrap_or(rest);
            counts.push((path.to_string(), 0, 0));
        } else if let Some(c) = counts.last_mut() {
            if l.starts_with('+') && !l.starts_with("+++") {
                c.1 += 1;
            } else if l.starts_with('-') && !l.starts_with("---") {
                c.2 += 1;
            }
        }
    }
    const SHOWN: usize = 6;
    let mut parts: Vec<String> = changes.iter().take(SHOWN).map(|ch| {
        let (add, del) = counts.iter().find(|c| c.0 == ch.path).map(|c| (c.1, c.2)).unwrap_or((0, 0));
        let tag = match ch.status { 'A' => " (new)", 'D' => " (deleted)", _ => "" };
        let mut s = format!("{}{tag}", ch.path);
        if add > 0 {
            s += &format!(" +{add}");
        }
        if del > 0 {
            s += &format!(" −{del}");
        }
        s
    }).collect();
    if changes.len() > SHOWN {
        parts.push(format!("and {} more", changes.len() - SHOWN));
    }
    let files = if changes.len() == 1 { "1 file".to_string() } else { format!("{} files", changes.len()) };
    format!("changed {files}: {} · /diff shows them, /undo puts them back", parts.join(", "))
}

#[cfg(test)]
mod changed_line_tests {
    use super::changed_line;
    use crate::snapshots::Change;

    #[test]
    fn one_line_with_counts_per_file() {
        let changes = vec![
            Change { status: 'M', path: "src/a.rs".into() },
            Change { status: 'A', path: "notes.md".into() },
        ];
        let diff = "diff --git a/src/a.rs b/src/a.rs\nindex 1..2 100644\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,2 +1,2 @@\n-old\n+new\n+more\n\
                    diff --git a/notes.md b/notes.md\nnew file mode 100644\n--- /dev/null\n+++ b/notes.md\n@@ -0,0 +1 @@\n+hi\n";
        let line = changed_line(&changes, diff);
        assert_eq!(line, "changed 2 files: src/a.rs +2 −1, notes.md (new) +1 · /diff shows them, /undo puts them back");
        assert!(!line.contains('\n'));
    }

    #[test]
    fn many_files_are_cut_short() {
        let changes: Vec<Change> = (0..9).map(|i| Change { status: 'M', path: format!("f{i}") }).collect();
        let line = changed_line(&changes, "");
        assert!(line.starts_with("changed 9 files: f0, f1"));
        assert!(line.contains("and 3 more"));
    }
}
