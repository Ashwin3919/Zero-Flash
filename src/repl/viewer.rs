//! Inside a helper agent's session: its conversation replayed in full, then followed live. Messages typed here go
//! to it; a helper that has finished is continued with them (`flash sub --follow-up`), so the conversation goes on.

use super::Ask;
use crate::commands;
use crate::permissions::Approval;
use crate::session::Meta;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Inside a helper agent's session: its conversation so far, then live as it works. Typed messages go to it
/// (continuing it if it has finished); Esc comes back. The main session's output waits meanwhile; its approval
/// requests are still answered here.
pub(super) fn view_session(dir: &Path, approvals: Option<&std::sync::mpsc::Receiver<Ask>>) {
    let title = commands::meta(dir)["title"].as_str().unwrap_or("subagent").trim_start_matches("[sub] ").to_string();
    let short: String = title.chars().take(40).collect();
    let id = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    crate::tui::hold(true, Some(format!("subagent: {short}")));
    let bar = |s: &str| format!("\x1b[38;2;88;166;255m── {s} {}\x1b[0m\n", "─".repeat(crate::tui::screen_cols().saturating_sub(s.chars().count() + 5).min(90)));
    crate::tui::print_view(&format!("\n{}", bar(&format!("◆ entered subagent {id}"))));
    let mut follow = Follow { dir: dir.to_path_buf(), offset: 0, md: crate::render::Markdown::new(), child: None, sent: false };
    let mut ed = crate::tui::Editor::new(vec![], Box::new(|_| vec![]));
    let mut last_poll = Instant::now() - Duration::from_secs(1);
    loop {
        if last_poll.elapsed() > Duration::from_millis(250) {
            last_poll = Instant::now();
            follow.read_journal();
            follow.keep_going();
            crate::tui::set_viewing(&follow.label(&short));
        }
        if let Some(rx) = approvals {
            if let Ok((cmd, why, answer)) = rx.try_recv() {
                // the main session needs an answer: show it here, the person stays inside
                let k = crate::tui::choose(vec![format!("\x1b[1m? the main session asks to run:\x1b[0m  {why}"),
                    format!("\x1b[2m$ {}\x1b[0m", cmd.lines().next().unwrap_or("")), "[y] yes   [n] no".into()], &['y', 'n']);
                answer.send(if k == 'y' { Approval::Allow } else { Approval::Deny }).ok();
            }
        }
        match crate::tui::next_event(Duration::from_millis(90)) {
            Some(ev) => match ed.handle(ev, true) {
                crate::tui::Input::Interrupt | crate::tui::Input::Quit => break, // Esc / Ctrl+C: back; Ctrl+X: quit
                crate::tui::Input::Submit(msg) => follow.send(&msg),
                _ => {}
            },
            None => crate::tui::tick(),
        }
    }
    let rest = follow.md.flush(crate::ui::Theme::Dark);
    if !rest.is_empty() {
        crate::tui::print_view(&format!("{rest}\n"));
    }
    if let Some(mut c) = follow.child.take() {
        // it keeps working in the background (its row shows in the main session); reap it when it ends
        std::thread::spawn(move || { let _ = c.wait(); });
    }
    crate::tui::print_view(&bar("◆ back to the main session"));
    crate::tui::hold(false, None);
}

/// The helper being watched: how far its journal has been shown, and the process continuing it, if any.
struct Follow {
    dir: PathBuf,
    offset: usize,
    md: crate::render::Markdown,
    child: Option<std::process::Child>,
    /// The person has written to it from here.
    sent: bool,
}

impl Follow {
    fn running(&self) -> bool {
        commands::meta(&self.dir)["status"] == json!("running")
    }

    /// Our own continuation is still alive.
    fn continuing(&mut self) -> bool {
        match &mut self.child {
            Some(c) => matches!(c.try_wait(), Ok(None)),
            None => false,
        }
    }

    /// Show journal lines written since the last look.
    fn read_journal(&mut self) {
        let Ok(text) = std::fs::read_to_string(self.dir.join("log/journal.jsonl")) else { return };
        let fresh = &text[self.offset.min(text.len())..];
        let Some(end) = fresh.rfind('\n') else { return };
        let mut out = String::new();
        for line in fresh[..=end].lines() {
            if let Ok(ev) = serde_json::from_str::<Value>(line) {
                out += &render_event(&ev, &self.dir, &mut self.md);
            }
        }
        self.offset += end + 1;
        if !out.is_empty() {
            crate::tui::print_view(&out);
        }
    }

    /// Messages in its inbox that it has not read yet.
    fn unread(&self) -> usize {
        let lines = std::fs::read_to_string(self.dir.join(".state/inbox.jsonl")).map(|t| t.lines().count()).unwrap_or(0);
        lines.saturating_sub(commands::meta(&self.dir)[Meta::InboxFileLines.key()].as_u64().unwrap_or(0) as usize)
    }

    /// A message for the helper: into its inbox; if it is not working, continue it so it reads the message.
    fn send(&mut self, msg: &str) {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(self.dir.join(".state/inbox.jsonl")) {
            let _ = writeln!(f, "{}", json!({"text": msg, "ts": crate::session::now()}));
        }
        self.sent = true;
        let note = if self.running() || self.continuing() { "sent: it reads it before its next step" } else { "sent: continuing it" };
        crate::tui::print_view(&format!("\x1b[38;2;88;166;255m›\x1b[0m \x1b[1m{msg}\x1b[0m  \x1b[2m({note})\x1b[0m\n"));
        self.keep_going();
    }

    /// If the person has written and the helper stopped before reading it, continue it.
    fn keep_going(&mut self) {
        if !self.sent || self.running() || self.continuing() || self.unread() == 0 {
            return;
        }
        let workdir = crate::config::read_object(&self.dir.join("config.json")).ok()
            .and_then(|c| c.get("workdir").and_then(|w| w.as_str()).map(PathBuf::from))
            .filter(|w| w.is_dir());
        let Ok(exe) = std::env::current_exe() else { return };
        let mut cmd = std::process::Command::new(exe);
        cmd.arg("sub").arg("--follow-up").arg(&self.dir)
            .stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
        if let Some(w) = workdir {
            cmd.current_dir(w);
        }
        match cmd.spawn() {
            Ok(c) => self.child = Some(c),
            Err(e) => crate::tui::print_view(&format!("\x1b[33mcould not continue it: {e}\x1b[0m\n")),
        }
    }

    /// The footer: what it is doing now.
    fn label(&mut self, title: &str) -> String {
        let m = commands::meta(&self.dir);
        if self.running() || self.continuing() {
            let step = last_step(&self.dir);
            let step = if step.is_empty() { "thinking".into() } else { step.chars().take(40).collect::<String>() };
            format!("subagent: {title} · working, turn {} · {step}", m["turn"].as_u64().unwrap_or(0))
        } else {
            format!("subagent: {title} · {} · type to continue it", m["status"].as_str().unwrap_or("finished"))
        }
    }
}

/// The description of the session's latest bash call.
fn last_step(dir: &Path) -> String {
    let journal = std::fs::read_to_string(dir.join("log/journal.jsonl")).unwrap_or_default();
    journal.lines().rev().filter_map(|l| serde_json::from_str::<Value>(l).ok()).find(|r| r["kind"] == "tool_call")
        .and_then(|r| serde_json::from_str::<Value>(r["args"].as_str().unwrap_or("{}")).ok())
        .and_then(|a| a["description"].as_str().map(String::from))
        .unwrap_or_default()
}

/// One journal line of a session, as it would have looked on screen.
fn render_event(ev: &Value, dir: &Path, md: &mut crate::render::Markdown) -> String {
    let dim = |s: &str| format!("\x1b[2m{s}\x1b[0m");
    let cols = crate::tui::screen_cols().saturating_sub(8);
    let theme = crate::ui::Theme::Dark;
    match ev["kind"].as_str().unwrap_or("") {
        "user" if ev["context_only"] != json!(true) => {
            let t = ev["text"].as_str().unwrap_or("");
            // the helper's own instructions come first; show the question
            let t = if t.starts_with("[subagent]") { t.split_once("\n\n").map(|x| x.1).unwrap_or(t) } else { t };
            let t = t.strip_prefix("[a message from the person, who is watching this session] ").unwrap_or(t);
            let mut lines = t.trim().lines();
            let mut s = format!("\n\x1b[38;2;88;166;255m›\x1b[0m \x1b[1m{}\x1b[0m\n", lines.next().unwrap_or(""));
            let rest: Vec<&str> = lines.collect();
            for l in rest.iter().take(20) {
                s += &format!("  \x1b[1m{l}\x1b[0m\n");
            }
            if rest.len() > 20 {
                s += &dim(&format!("  … {} more lines", rest.len() - 20));
                s.push('\n');
            }
            s
        }
        "assistant" => {
            let mut s = md.feed(&format!("{}\n", ev["text"].as_str().unwrap_or("")), theme);
            s += &md.flush(theme);
            s
        }
        "tool_call" => {
            let a: Value = serde_json::from_str(ev["args"].as_str().unwrap_or("{}")).unwrap_or_default();
            let cmd = a["command"].as_str().unwrap_or("");
            let mut s = format!("\x1b[38;2;88;166;255m●\x1b[0m {}\n", a["description"].as_str().unwrap_or("bash"));
            for l in cmd.lines().take(3) {
                s += &dim(&format!("  $ {}", l.chars().take(cols).collect::<String>()));
                s.push('\n');
            }
            s
        }
        "tool_result" => {
            let mut s = dim(&format!("  └ exit {}, {}s", ev["exit_code"], ev["duration_s"])) + "\n";
            if let Some(f) = ev["output"].as_str() {
                let out = std::fs::read_to_string(f).unwrap_or_default();
                let body: Vec<&str> = out.lines().skip(1).filter(|l| !l.trim().is_empty()).collect();
                for l in body.iter().take(10) {
                    s += &dim(&format!("    {}", l.chars().take(cols).collect::<String>()));
                    s.push('\n');
                }
                if body.len() > 10 {
                    s += &dim(&format!("    … {} more lines", body.len() - 10));
                    s.push('\n');
                }
            }
            s
        }
        "tool_blocked" => dim(&format!("  └ refused: {}", ev["reason"].as_str().unwrap_or(""))) + "\n",
        "compaction" => dim("  ✎ compacted its context") + "\n",
        "retry" => dim(&format!("  ↻ {}", ev["reason"].as_str().unwrap_or(""))) + "\n",
        "finish" => format!("\x1b[38;2;120;210;150m✓ finished: {}\x1b[0m {}\n", ev["status"].as_str().unwrap_or(""),
                            dim(&format!("· {} turns · type a message to continue it", commands::meta(dir)["turn"]))),
        _ => String::new(),
    }
}
