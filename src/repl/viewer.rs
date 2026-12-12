//! Inside a helper agent's session: its journal replayed as it would have looked on screen, then followed live.

use super::Ask;
use crate::commands;
use crate::permissions::Approval;
use serde_json::{json, Value};
use std::path::Path;

/// Inside a helper agent's session: its conversation so far, then live as it works. Typed messages go to its
/// inbox for its next step; Esc comes back. The main session's output waits meanwhile; its approval requests are
/// still answered here.
pub(super) fn view_session(dir: &Path, approvals: Option<&std::sync::mpsc::Receiver<Ask>>) {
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
