//! What the loop reports while it works. The terminal prints it (the model's text on stdout, the rest on stderr);
//! other front ends (ACP, the web page) take the same events through a sink.

use serde_json::{json, Value};
use std::io::Write;

#[derive(Clone, Debug)]
pub enum Event {
    Text(String),
    Thinking(String),
    Turn(u64),
    ToolStart { description: String, command: String },
    ToolEnd { exit: i32, duration: f64, killed: bool, output: String },
    Status(String),
    Retry(String),
    Edit { before: usize, after: usize },
    Info(String),
}

impl Event {
    pub fn to_json(&self) -> Value {
        match self {
            Event::Text(t) => json!({"type": "text", "delta": t}),
            Event::Thinking(t) => json!({"type": "thinking", "delta": t}),
            Event::Turn(n) => json!({"type": "turn", "turn": n}),
            Event::ToolStart { description, command } => json!({"type": "tool_start", "description": description, "command": command}),
            Event::ToolEnd { exit, duration, killed, output } => {
                json!({"type": "tool_end", "exit": exit, "duration_s": duration, "killed": killed, "output": output})
            }
            Event::Status(s) => json!({"type": "status", "line": s}),
            Event::Retry(s) => json!({"type": "retry", "message": s}),
            Event::Edit { before, after } => json!({"type": "context_edit", "before": before, "after": after}),
            Event::Info(s) => json!({"type": "info", "message": s}),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Theme {
    Dark,
    Light,
    Mono,
}

impl Theme {
    pub fn parse(s: &str) -> Option<Theme> {
        match s {
            "dark" | "auto" => Some(Theme::Dark),
            "light" => Some(Theme::Light),
            "mono" | "none" | "plain" => Some(Theme::Mono),
            _ => None,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Theme::Dark => "dark",
            Theme::Light => "light",
            Theme::Mono => "mono",
        }
    }
}

pub type Sink = Box<dyn FnMut(&Event) + Send>;

pub struct Display {
    color: bool,
    quiet: bool,
    terminal: bool,
    pub theme: Theme,
    pub show_thinking: bool,
    at_line_start: bool,
    in_thinking: bool,
    sink: Option<Sink>,
    md: crate::render::Markdown,
    /// Render replies as Markdown (a colour terminal only).
    pub markdown: bool,
    /// Focus view: tool calls are not printed (the live area still shows what runs).
    pub focus: bool,
}

impl Display {
    pub fn new(quiet: bool) -> Display {
        let color = unsafe { libc::isatty(2) } == 1 && std::env::var_os("NO_COLOR").is_none();
        let markdown = color && unsafe { libc::isatty(1) } == 1;
        Display { color, quiet, terminal: true, theme: Theme::Dark, show_thinking: false, at_line_start: true, in_thinking: false,
                  sink: None, md: crate::render::Markdown::new(), markdown, focus: false }
    }

    /// No terminal output: everything goes to `sink` (ACP, web).
    pub fn headless(sink: Sink) -> Display {
        let mut d = Display::new(true);
        d.terminal = false;
        d.sink = Some(sink);
        d
    }

    fn on(&self) -> bool {
        self.terminal && !self.quiet
    }

    /// `s` in a colour of the theme: an SGR code for dark terminals and one for light; plain when colour is off.
    pub fn paint(&self, code_dark: &str, code_light: &str, s: &str) -> String {
        if !self.color {
            return s.to_string();
        }
        match self.theme {
            Theme::Mono => s.to_string(),
            Theme::Dark => format!("\x1b[{code_dark}m{s}\x1b[0m"),
            Theme::Light => format!("\x1b[{code_light}m{s}\x1b[0m"),
        }
    }
    pub fn dim(&self, s: &str) -> String {
        self.paint("2", "90", s)
    }
    pub fn accent(&self, s: &str) -> String {
        self.paint("36", "34", s)
    }
    pub fn warn(&self, s: &str) -> String {
        self.paint("33", "31", s)
    }

    fn emit(&mut self, e: Event) {
        if let Some(s) = self.sink.as_mut() {
            s(&e);
        }
    }

    fn err(&mut self, line: &str) {
        if !self.on() {
            return;
        }
        if crate::tui::active() {
            self.end_thinking();
            crate::tui::line(line);
            return;
        }
        self.end_thinking();
        if !self.at_line_start {
            println!();
            self.at_line_start = true;
        }
        let _ = std::io::stdout().flush();
        eprintln!("{line}");
    }

    fn end_thinking(&mut self) {
        if self.in_thinking {
            self.in_thinking = false;
            if self.on() {
                if crate::tui::active() {
                    crate::tui::print_above("\n");
                } else {
                    eprintln!();
                }
            }
        }
    }

    pub fn text(&mut self, t: &str) {
        if t.is_empty() {
            return;
        }
        self.emit(Event::Text(t.to_string()));
        if !self.on() {
            return;
        }
        self.end_thinking();
        if crate::tui::active() {
            let out = self.md.feed(t, self.theme);
            if !out.is_empty() {
                crate::tui::print_above(&out);
            }
            return;
        }
        if self.markdown {
            let out = self.md.feed(t, self.theme);
            if !out.is_empty() {
                print!("{out}");
                let _ = std::io::stdout().flush();
                self.at_line_start = true;
            }
            return;
        }
        print!("{t}");
        let _ = std::io::stdout().flush();
        self.at_line_start = t.ends_with('\n');
    }

    pub fn thinking(&mut self, t: &str) {
        if t.is_empty() {
            return;
        }
        self.emit(Event::Thinking(t.to_string()));
        if !self.on() || !self.show_thinking {
            return;
        }
        if crate::tui::active() {
            if !self.in_thinking {
                self.in_thinking = true;
                crate::tui::print_above(&self.dim("thinking: "));
            }
            crate::tui::print_above(&self.dim(t));
            return;
        }
        if !self.in_thinking {
            self.in_thinking = true;
            eprint!("{}", self.dim("thinking: "));
        }
        eprint!("{}", self.dim(t));
    }

    pub fn end_text(&mut self) {
        self.end_thinking();
        if crate::tui::active() {
            let rest = self.md.flush(self.theme);
            if !rest.is_empty() {
                crate::tui::print_above(&format!("{rest}\n"));
            }
            return;
        }
        if self.markdown && self.terminal {
            let rest = self.md.flush(self.theme);
            if !rest.is_empty() {
                print!("{rest}");
                let _ = std::io::stdout().flush();
                self.at_line_start = false;
            }
        }
        if !self.at_line_start && self.terminal {
            println!();
            self.at_line_start = true;
        }
    }

    pub fn turn(&mut self, turn: u64) {
        self.emit(Event::Turn(turn));
        if crate::tui::active() {
            crate::tui::set_turn(turn);
            return;
        }
        let s = self.dim(&format!("· turn {turn}"));
        self.err(&s);
    }

    pub fn tool_start(&mut self, description: &str, command: &str) {
        self.emit(Event::ToolStart { description: description.into(), command: command.into() });
        if crate::tui::active() {
            let label = if description.is_empty() { command.lines().next().unwrap_or("bash").to_string() } else { description.to_string() };
            crate::tui::set_tool(Some(label));
        }
        if self.focus {
            return;
        }
        let first_line = command.lines().next().unwrap_or("");
        let limit = if crate::tui::active() { crate::tui::screen_cols().saturating_sub(8) } else { 160 };
        let first: String = first_line.chars().take(limit).collect();
        let more = if command.lines().count() > 1 || first.len() < first_line.len() { " …" } else { "" };
        let head = if description.is_empty() { "bash".to_string() } else { description.to_string() };
        let line = format!("{} {head}\n{}", self.accent("●"), self.dim(&format!("  $ {first}{more}")));
        self.err(&line);
    }

    pub fn tool_end(&mut self, rc: i32, dur: f64, killed: bool, output: &str) {
        self.emit(Event::ToolEnd { exit: rc, duration: dur, killed, output: output.into() });
        if crate::tui::active() {
            crate::tui::set_tool(None);
        }
        if self.focus {
            return;
        }
        let s = if killed { format!("  └ killed after timeout ({dur:.1}s)") } else { format!("  └ exit {rc}, {dur:.1}s") };
        let s = if rc != 0 || killed { self.warn(&s) } else { self.dim(&s) };
        self.err(&s);
    }

    pub fn status(&mut self, line: &str) {
        self.emit(Event::Status(line.into()));
        if crate::tui::active() {
            return; // the footer shows it
        }
        let s = self.dim(line);
        self.err(&s);
    }

    pub fn retry(&mut self, reason: &str, wait: f64, attempt: u32, max: u32) {
        let msg = format!("↻ {reason}; retrying in {wait:.1}s ({attempt}/{max})");
        self.emit(Event::Retry(msg.clone()));
        let s = self.dim(&msg);
        self.err(&s);
    }

    pub fn edit(&mut self, before: usize, after: usize) {
        self.emit(Event::Edit { before, after });
        let s = self.dim(&format!("✎ the model edited its transcript: {before} -> {after} items"));
        self.err(&s);
    }

    /// A warning for the person (not the model), in the warning colour.
    pub fn caution(&mut self, msg: &str) {
        self.emit(Event::Info(msg.into()));
        let s = self.warn(msg);
        self.err(&s);
    }

    pub fn info(&mut self, msg: &str) {
        self.emit(Event::Info(msg.into()));
        let s = self.dim(msg);
        self.err(&s);
    }

    /// A queued message reached the model.
    pub fn delivered(&mut self, text: &str) {
        if crate::tui::active() {
            crate::tui::delivered();
        }
        self.info(&format!("↳ delivered: {}", text.chars().take(80).collect::<String>()));
    }

    /// Always shown on a terminal, even with --quiet.
    pub fn final_line(&mut self, msg: &str) {
        if !self.terminal {
            return;
        }
        self.end_text();
        eprintln!("{}", self.dim(msg));
    }
}
