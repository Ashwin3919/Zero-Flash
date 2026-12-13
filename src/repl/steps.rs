//! Ctrl+O (or /steps): what the last answer did. Every command the model ran since your last message, with its
//! exit code and time; Enter shows a command's full output, Esc goes back. Read from the session's journal, so
//! it costs nothing and works for any earlier answer of the session too.

use super::Repl;
use serde_json::Value;
use std::path::PathBuf;
#[cfg(test)]
use std::path::Path;

/// One command the model ran.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Step {
    pub description: String,
    pub command: String,
    /// None while it has no result (still running, or the session stopped).
    pub exit_code: Option<i64>,
    pub duration_s: Option<f64>,
    /// The file that holds its full output.
    pub output: Option<PathBuf>,
    /// Why it was not run, when it was refused.
    pub blocked: Option<String>,
}

impl Step {
    fn label(&self, n: usize) -> String {
        let (mark, how) = match (&self.blocked, self.exit_code) {
            (Some(_), _) => ("\x1b[33m⊘\x1b[0m", "refused".to_string()),
            (None, Some(0)) => ("\x1b[32m✓\x1b[0m", format!("{:.1}s", self.duration_s.unwrap_or(0.0))),
            (None, Some(c)) => ("\x1b[31m✗\x1b[0m", format!("exit {c} · {:.1}s", self.duration_s.unwrap_or(0.0))),
            (None, None) => ("\x1b[2m…\x1b[0m", "no result".to_string()),
        };
        let cmd = self.command.lines().next().unwrap_or("").chars().take(60).collect::<String>();
        format!("{n:>2}. {mark} {:<34} \x1b[2m$ {cmd}   {how}\x1b[0m", self.description.chars().take(34).collect::<String>())
    }
}

/// The commands run since the last message the person sent (queued messages and context notes do not count as a
/// new message): read from a session's log/journal.jsonl.
pub(super) fn last_steps(journal: &str) -> Vec<Step> {
    let mut steps: Vec<Step> = vec![];
    for line in journal.lines() {
        let Ok(ev) = serde_json::from_str::<Value>(line) else { continue };
        match ev["kind"].as_str().unwrap_or("") {
            "user" if ev["context_only"] != Value::Bool(true) && ev["queued"] != Value::Bool(true) => steps.clear(),
            "tool_call" => {
                let a: Value = serde_json::from_str(ev["args"].as_str().unwrap_or("{}")).unwrap_or_default();
                steps.push(Step {
                    description: a["description"].as_str().unwrap_or("bash").to_string(),
                    command: a["command"].as_str().unwrap_or("").to_string(),
                    exit_code: None,
                    duration_s: None,
                    output: None,
                    blocked: None,
                });
            }
            "tool_result" => {
                if let Some(s) = steps.iter_mut().rev().find(|s| s.exit_code.is_none() && s.blocked.is_none()) {
                    s.exit_code = ev["exit_code"].as_i64().or(Some(-1));
                    s.duration_s = ev["duration_s"].as_f64();
                    s.output = ev["output"].as_str().map(PathBuf::from);
                }
            }
            "tool_blocked" => {
                if let Some(s) = steps.iter_mut().rev().find(|s| s.exit_code.is_none() && s.blocked.is_none()) {
                    s.blocked = Some(ev["reason"].as_str().unwrap_or("refused").to_string());
                }
            }
            _ => {}
        }
    }
    steps
}

/// A step's full output, as saved (the first line is the command itself); long outputs are cut with a pointer to
/// the file.
fn full_output(step: &Step, max_lines: usize) -> Vec<String> {
    if let Some(why) = &step.blocked {
        return vec![format!("not run: {why}")];
    }
    let Some(path) = &step.output else { return vec!["(no output saved)".into()] };
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| format!("(could not read {}: {e})", path.display()));
    let lines: Vec<&str> = text.lines().skip(1).collect();
    let mut out: Vec<String> = lines.iter().take(max_lines).map(|l| l.to_string()).collect();
    if lines.is_empty() {
        out.push("(no output)".into());
    }
    if lines.len() > max_lines {
        out.push(format!("… {} more lines in {}", lines.len() - max_lines, path.display()));
    }
    out
}

impl Repl {
    /// Ctrl+O / /steps: the commands of the last answer; in the interface a list to open them from.
    pub(super) fn steps_view(&self) {
        let journal = std::fs::read_to_string(self.agent.session.dir.join("log/journal.jsonl")).unwrap_or_default();
        let steps = last_steps(&journal);
        if steps.is_empty() {
            self.say("no commands since your last message");
            return;
        }
        let labels: Vec<String> = steps.iter().enumerate().map(|(i, s)| s.label(i + 1)).collect();
        if !crate::tui::active() {
            for l in &labels {
                crate::out!("  {l}");
            }
            return;
        }
        let title = format!("what it did · {} command{} · ⏎ full output", steps.len(), if steps.len() == 1 { "" } else { "s" });
        let mut at = None;
        while let Some(i) = crate::tui::pick(&title, &labels, at, None) {
            at = Some(i);
            show_step(&steps[i], i + 1, &self.agent.ui);
        }
    }
}

fn show_step(s: &Step, n: usize, ui: &crate::ui::Display) {
    crate::out!("{}", ui.accent(&format!("── step {n}: {}", s.description)));
    for l in s.command.lines() {
        crate::out!("{}", ui.dim(&format!("$ {l}")));
    }
    for l in full_output(s, 400) {
        crate::out!("{l}");
    }
    crate::out!("{}", ui.dim(&match (&s.blocked, s.exit_code) {
        (Some(_), _) => "── refused".to_string(),
        (None, Some(c)) => format!("── exit {c} · {:.1}s", s.duration_s.unwrap_or(0.0)),
        (None, None) => "── no result".to_string(),
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(v: serde_json::Value) -> String {
        v.to_string() + "\n"
    }

    #[test]
    fn steps_are_the_commands_since_the_last_message() {
        use serde_json::json;
        let call = |d: &str, c: &str| ev(json!({"kind": "tool_call", "args": json!({"description": d, "command": c}).to_string()}));
        let journal = [
            ev(json!({"kind": "user", "text": "first"})),
            call("old", "ls"),
            ev(json!({"kind": "tool_result", "exit_code": 0, "duration_s": 0.1, "output": "/x/t001.txt"})),
            ev(json!({"kind": "user", "text": "second"})),
            call("Run tests", "cargo test"),
            ev(json!({"kind": "tool_result", "exit_code": 101, "duration_s": 4.2, "output": "/x/t002.txt"})),
            ev(json!({"kind": "user", "text": "also this", "queued": true})),
            ev(json!({"kind": "user", "text": "a note", "context_only": true})),
            call("Delete build", "rm -rf build"),
            ev(json!({"kind": "tool_blocked", "reason": "the person said no"})),
            call("Still running", "sleep 100"),
        ].concat();
        let s = last_steps(&journal);
        assert_eq!(s.len(), 3, "the old message's command is not listed; queued messages do not start over: {s:?}");
        assert_eq!((s[0].description.as_str(), s[0].exit_code, s[0].duration_s), ("Run tests", Some(101), Some(4.2)));
        assert_eq!(s[0].output.as_deref(), Some(Path::new("/x/t002.txt")));
        assert_eq!(s[1].blocked.as_deref(), Some("the person said no"));
        assert_eq!((s[2].exit_code, s[2].blocked.as_deref()), (None, None));
        assert!(crate::tui::strip_ansi(&s[0].label(1)).contains("exit 101"));
        assert!(crate::tui::strip_ansi(&s[1].label(2)).contains("refused"));
    }

    #[test]
    fn full_output_skips_the_command_line_and_cuts_long_outputs() {
        let dir = std::env::temp_dir().join(format!("flash-steps-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("out.txt");
        std::fs::write(&f, "$ seq 5\n1\n2\n3\n4\n5\n").unwrap();
        let s = Step { description: "count".into(), command: "seq 5".into(), exit_code: Some(0), duration_s: Some(0.0), output: Some(f), blocked: None };
        assert_eq!(full_output(&s, 10), vec!["1", "2", "3", "4", "5"]);
        let cut = full_output(&s, 2);
        assert_eq!(&cut[..2], &["1", "2"]);
        assert!(cut[2].starts_with("… 3 more lines"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
