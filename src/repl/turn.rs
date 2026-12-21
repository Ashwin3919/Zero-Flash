//! Running a turn from the chat. The agent works on a scoped worker thread while this thread keeps the keyboard:
//! Esc stops the turn, typed messages are queued for the model's next step (commands wait for the turn's end),
//! and approval requests from the worker are answered here. The two interfaces differ only in how they read keys
//! and ask; that part is a `TurnView`.

use super::{idle, short_line, view_session, Ask, Repl};
use crate::agent::{Aside, AsideAnswer, Interrupted, Outcome, Status};
use crate::session::Meta;
use crate::app::submit;
use crate::keys::Key;
use crate::permissions::Approval;
use crate::tui::{Editor, Input};
use anyhow::Result;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::Mutex;
use std::time::Duration;

/// What the keyboard side can do while the worker runs.
pub(super) struct Watch<'a> {
    pub approvals: &'a Receiver<Ask>,
    pub workdir: &'a Path,
    cancel: &'a AtomicBool,
    goal_active: bool,
    inbox: &'a Mutex<Vec<String>>,
    later: &'a mut Vec<String>,
    /// /btw while the turn runs: answered on its own thread, shown as soon as it arrives.
    aside: Aside,
    asides: &'a Sender<AsideDone>,
    answers: &'a Receiver<AsideDone>,
    pending: &'a mut usize,
    /// Side answers that arrived during the turn, counted in the session's cost once the turn ends.
    answered: &'a mut Vec<AsideAnswer>,
    theme: crate::ui::Theme,
}

/// A side question and its answer.
pub(super) type AsideDone = (String, Result<AsideAnswer, String>);

/// Where a message typed during a turn went.
pub(super) enum Queued {
    Pausing,
    /// A /command or !command: it runs when the turn ends.
    Later,
    /// A message: the model gets it before its next step.
    Inbox,
    /// /btw: answered now, beside the running turn.
    Aside,
}

impl Watch<'_> {
    /// Stop the turn and the command it is running. True the first time it is asked.
    pub fn stop(&self) -> bool {
        // the running command watches this flag and kills its own process group
        !self.cancel.swap(true, Ordering::SeqCst)
    }

    /// Show side answers that have arrived.
    pub fn show_answers(&mut self) {
        while let Ok((q, r)) = self.answers.try_recv() {
            *self.pending = self.pending.saturating_sub(1);
            print_aside(&q, &r, self.theme);
            if let Ok(a) = r {
                self.answered.push(a);
            }
        }
    }

    pub fn queue(&mut self, msg: String) -> Queued {
        if self.goal_active && msg.trim() == "/goal pause" {
            self.stop();
            return Queued::Pausing;
        }
        if let Some(q) = msg.strip_prefix("/btw ").map(str::trim).filter(|q| !q.is_empty()) {
            let (q, aside, tx) = (q.to_string(), self.aside.clone(), self.asides.clone());
            *self.pending += 1;
            std::thread::spawn(move || {
                let r = aside.ask(&q);
                let _ = tx.send((q, r));
            });
            return Queued::Aside;
        }
        if msg.starts_with('/') || msg.starts_with('!') {
            self.later.push(msg);
            Queued::Later
        } else {
            self.inbox.lock().unwrap().push(msg);
            Queued::Inbox
        }
    }
}

/// How one interface watches a running turn.
pub(super) trait TurnView {
    /// The worker is starting (true) or has finished (false).
    fn working(&mut self, _on: bool) {}
    /// Handle the keyboard and approvals for a moment; called until the worker is done.
    fn poll(&mut self, w: &mut Watch);
    /// Messages queued after the model's last step are about to start another turn.
    fn resubmitting(&mut self, _text: &str) {}
}

impl Repl {
    /// One message to the model, in whichever interface is showing. How it ended (status and last reply): a
    /// workflow (/plan, /goal, /commit) acts on the status, never on the reply's words alone.
    pub(super) fn turn(&mut self, text: &str) -> Result<Outcome> {
        if crate::tui::active() {
            let mut ed = Editor::new(vec![], Box::new(|_| vec![]));
            self.turn_tui(&mut ed, text)
        } else {
            let reply = self.drive(text, &mut Classic::default());
            println!();
            reply
        }
    }

    /// One message from the interface's own input box (its history and menus stay live during the turn).
    pub(super) fn turn_tui(&mut self, ed: &mut Editor, text: &str) -> Result<Outcome> {
        self.drive(text, &mut Tui { ed })
    }

    /// Submit the message (with @mentions and images), run turns until no queued message is left, then show what
    /// changed. Returns how the last turn ended; Interrupted when the person stopped any of them.
    fn drive(&mut self, text: &str, view: &mut dyn TurnView) -> Result<Outcome> {
        crate::tui::clear_finished(&self.agent.session.state_dir.join("running"));
        let started = std::time::Instant::now();
        let m = &self.agent.session;
        let before = (m.n(Meta::Turn), m.n(Meta::InputTokens), m.n(Meta::OutputTokens), m.n(Meta::ToolCalls));
        let mut stopped = false;
        let (full, images) = self.prepare_message(text);
        // under the watch: a wait for another turn in this folder can be stopped with Esc
        let mut snapshots = self.submit_watched(view, &full, &images)?;
        let mut last;
        loop {
            match self.watch(view, crate::agent::Agent::run_turn).unwrap_or(Err(Interrupted)) {
                Ok(out) => {
                    if out.status != Status::Done {
                        crate::out!("{}", self.agent.ui.warn(&format!("{}: {}", out.status, out.summary)));
                    }
                    if out.status == Status::Error {
                        self.last_error = Some(out.summary.clone());
                    }
                    last = out;
                }
                Err(Interrupted) => {
                    self.agent.interrupted()?;
                    self.say("turn stopped");
                    stopped = true;
                    last = Outcome::new(Status::Interrupted, "");
                }
            }
            // messages queued after the model's last step start the next turn; a stopped turn keeps them queued
            let left = self.agent.take_queued();
            if left.is_empty() || self.cancel.load(Ordering::SeqCst) || crate::tui::quit_requested() {
                self.agent.requeue(left);
                break;
            }
            let next = left.join("\n\n");
            view.resubmitting(&next);
            drop(snapshots);
            match self.submit_watched(view, &next, &[]) {
                Ok(s) => snapshots = s,
                Err(e) => {
                    // not sent: the typed messages stay queued for the next message
                    self.agent.requeue(left);
                    crate::out!("{}", self.agent.ui.warn(&format!("{e:#}")));
                    snapshots = None;
                    break;
                }
            }
        }
        stopped |= self.cancel.swap(false, Ordering::SeqCst);
        // the classic chat has no idle loop to show late side answers: wait for them here
        if !crate::tui::active() && self.asides_pending > 0 {
            crate::out!("\x1b[2m(waiting for the side answer…)\x1b[0m");
            self.collect_asides(true);
        }
        idle(&mut self.agent);
        if let Some(snaps) = snapshots {
            self.show_turn_diff(&snaps);
        }
        let m = &self.agent.session;
        let ran = m.n(Meta::ToolCalls) > before.3 && crate::tui::active();
        let line = turn_summary(started.elapsed(), m.n(Meta::Turn).saturating_sub(before.0),
            m.n(Meta::InputTokens).saturating_sub(before.1), m.n(Meta::OutputTokens).saturating_sub(before.2),
            &crate::session::local_stamp("%l:%M %p"), stopped, ran);
        // with colours off (or the mono theme) dim() leaves the text as is: drop the hint's colour too
        let painted = self.agent.ui.dim(&line);
        crate::out!("\n{}", if painted == line { crate::tui::strip_ansi(&line) } else { painted });
        if stopped {
            last.status = Status::Interrupted;
        }
        Ok(last)
    }

    /// The message with @mentions expanded, and the images it names loaded.
    fn prepare_message(&self, text: &str) -> (String, Vec<(String, String)>) {
        let wd = self.agent.cfg.workdir();
        let (full, mentioned) = super::expand_mentions(text, &wd);
        if !mentioned.is_empty() {
            self.say(&format!("including {}", mentioned.join(", ")));
        }
        let max = self.agent.cfg.u64("image_max_bytes").unwrap_or(4_000_000);
        let mut loaded = vec![];
        for p in super::find_images(text, &wd) {
            match crate::provider::load_image(&p.display().to_string(), &wd, max) {
                Ok(i) => {
                    self.say(&format!("attaching {}", p.display()));
                    loaded.push(i);
                }
                Err(e) => self.say(&format!("not attached: {e}")),
            }
        }
        (full, loaded)
    }

    /// Keep the same stop controls during a goal check as during the model turn.
    pub(super) fn verify(&mut self, run: &crate::tool::BashRun, cmd: &str) -> Result<crate::tool::BashOutcome, crate::tool::BashError> {
        let job = |_: &mut crate::agent::Agent| crate::tool::run_bash(&serde_json::json!({"command": cmd}), run);
        let result = if crate::tui::active() {
            let mut ed = Editor::new(vec![], Box::new(|_| vec![]));
            self.watch(&mut Tui { ed: &mut ed }, job)
        } else {
            self.watch(&mut Classic::default(), job)
        };
        result.unwrap_or(Err(crate::tool::BashError::Cancelled))
    }

    /// Submit a message while the keys are watched. Stopped while waiting for the folder: the message is not sent.
    fn submit_watched(&mut self, view: &mut dyn TurnView, text: &str, images: &[(String, String)])
        -> Result<Option<crate::snapshots::Snapshots>> {
        let r = self.watch(view, |agent| submit(agent, text, images))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("the message could not be sent")));
        if r.is_err() {
            self.cancel.store(false, Ordering::SeqCst);
        }
        r
    }

    fn watch<T: Send>(&mut self, view: &mut dyn TurnView, job: impl FnOnce(&mut crate::agent::Agent) -> T + Send) -> std::thread::Result<T> {
        let goal_active = super::goal::load(self).is_some_and(|g| g.status == "active");
        let (tx, approvals) = channel::<Ask>();
        self.agent.set_approver(Some(Box::new(move |cmd: &str, why: &str| {
            let (rtx, rrx) = channel();
            if tx.send((cmd.to_string(), why.to_string(), rtx)).is_err() {
                return Approval::Deny;
            }
            rrx.recv().unwrap_or(Approval::Deny)
        })));
        let workdir = self.agent.cfg.workdir();
        let inbox = self.agent.inbox();
        let cancel = self.cancel.clone();
        let aside = self.agent.aside();
        let theme = self.agent.ui.theme;
        let mut answered = vec![];
        let later = &mut self.later;
        let agent = &mut self.agent;
        let (asides, answers, pending) = (&self.asides.0, &self.asides.1, &mut self.asides_pending);
        view.working(true);
        let result = std::thread::scope(|scope| {
            let worker = scope.spawn(move || job(agent));
            let mut w = Watch { approvals: &approvals, workdir: &workdir, cancel: &cancel, goal_active, inbox: &inbox, later,
                                aside, asides, answers, pending, answered: &mut answered, theme };
            while !worker.is_finished() {
                w.show_answers();
                view.poll(&mut w);
            }
            w.show_answers();
            worker.join()
        });
        view.working(false);
        self.agent.set_approver(None);
        for a in &answered {
            self.agent.record_aside(a);
        }
        result
    }
}

// ---- the classic chat: raw keys on the terminal ---------------------------------------------------------------- //

#[derive(Default)]
struct Classic {
    raw: Option<crate::keys::Raw>,
    typed: String,
}

impl TurnView for Classic {
    fn working(&mut self, on: bool) {
        self.typed.clear();
        self.raw = if on { crate::keys::Raw::new() } else { None };
    }

    fn poll(&mut self, w: &mut Watch) {
        if let Ok((cmd, why, answer)) = w.approvals.try_recv() {
            answer.send(ask_classic(&cmd, &why, w.workdir)).ok();
            return;
        }
        if self.raw.is_none() {
            std::thread::sleep(Duration::from_millis(50));
            return;
        }
        match crate::keys::next(Duration::from_millis(50)) {
            Some(Key::Esc) => {
                if w.stop() {
                    crate::out!("\x1b[2m⏹ stopping…\x1b[0m");
                }
            }
            Some(Key::Quit) => {
                crate::tui::request_quit();
                if w.stop() {
                    crate::out!("\x1b[2m⏹ quitting…\x1b[0m");
                }
            }
            Some(Key::Enter) if !self.typed.trim().is_empty() => {
                eprintln!();
                let msg = std::mem::take(&mut self.typed).trim().to_string();
                match w.queue(msg.clone()) {
                    Queued::Pausing => crate::out!("pausing the goal…"),
                    Queued::Later => crate::out!("\x1b[2m↳ {msg} runs when this turn ends (Esc stops it now)\x1b[0m"),
                    Queued::Inbox => crate::out!("\x1b[2m↳ queued for the next step: {msg}\x1b[0m"),
                    Queued::Aside => crate::out!("\x1b[2m↳ asking on the side; the answer shows here when it is ready\x1b[0m"),
                }
            }
            // The terminal does not echo in key mode, so show what is typed ourselves.
            Some(Key::Char(c)) => {
                if self.typed.is_empty() {
                    eprint!("\n\x1b[2m(typing a message for the model; Enter queues it, Esc stops the turn)\n› \x1b[0m");
                }
                self.typed.push(c);
                eprint!("\x1b[2m{c}\x1b[0m");
            }
            Some(Key::Backspace) if self.typed.pop().is_some() => eprint!("\x08 \x08"),
            _ => {}
        }
    }
}

/// Ask at the keyboard about a command (the terminal is already in key mode while a turn runs).
fn ask_classic(cmd: &str, why: &str, workdir: &Path) -> Approval {
    let prefix = crate::permissions::asked_prefix(&crate::config::Config::default(), cmd, workdir);
    let shown: String = cmd.chars().take(300).collect();
    crate::out!("\x1b[33m? allow this command?\x1b[0m {why}\n\x1b[2m  $ {shown}\x1b[0m");
    eprint!("  [y] yes   [a] always allow `{prefix}` in this project   [n] no : ");
    loop {
        match crate::keys::next(Duration::from_millis(200)) {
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
            None => {}
            // Any other key: say again what is wanted, so a question that scrolled away is not mistaken for a hang.
            _ => eprint!("\n\x1b[33mwaiting for your answer:\x1b[0m [y] yes   [a] always allow `{prefix}`   [n] no : "),
        }
    }
}

// ---- the interface: its input box stays live ------------------------------------------------------------------- //

struct Tui<'e> {
    ed: &'e mut Editor,
}

impl TurnView for Tui<'_> {
    fn working(&mut self, on: bool) {
        crate::tui::set_working(on);
    }

    fn poll(&mut self, w: &mut Watch) {
        if let Ok((cmd, why, answer)) = w.approvals.try_recv() {
            answer.send(ask_tui(&cmd, &why, w.workdir)).ok();
            return;
        }
        let Some(ev) = crate::tui::next_event(Duration::from_millis(90)) else {
            crate::tui::tick();
            return;
        };
        match self.ed.handle(ev, true) {
            Input::Open(dir) => {
                view_session(Path::new(&dir), Some(w.approvals));
                if crate::tui::quit_requested() && w.stop() {
                    crate::tui::hint("quitting…");
                }
            }
            Input::Quit => {
                if w.stop() {
                    crate::tui::hint("quitting…");
                }
            }
            Input::Submit(msg) => {
                let line = short_line(&msg);
                match w.queue(msg.clone()) {
                    Queued::Pausing => crate::tui::hint("pausing the goal…"),
                    Queued::Later => crate::tui::hint(&format!("{line} runs when this turn ends")),
                    Queued::Inbox => crate::tui::queued(&msg),
                    Queued::Aside => crate::tui::hint("asking on the side…"),
                }
            }
            Input::Interrupt if w.stop() => {
                crate::tui::hint("stopping…");
            }
            _ => {}
        }
    }

    fn resubmitting(&mut self, text: &str) {
        crate::tui::print_above(&crate::tui::echo_user(text));
    }
}

fn ask_tui(cmd: &str, why: &str, workdir: &Path) -> Approval {
    let prefix = crate::permissions::asked_prefix(&crate::config::Config::default(), cmd, workdir);
    let shown: String = cmd.chars().take(400).collect();
    let key = crate::tui::choose(
        vec![
            format!("\x1b[1m? allow this command?\x1b[0m  {why}"),
            format!("\x1b[2m$ {}\x1b[0m", shown.lines().next().unwrap_or("")),
            format!("[y] yes   [a] always allow `{prefix}` in this project   [n] no"),
        ],
        &['y', 'a', 'n'],
    );
    let (answer, said) = match key {
        'y' => (Approval::Allow, "allowed"),
        'a' => (Approval::AllowAlways, "always allowed"),
        _ => (Approval::Deny, "refused"),
    };
    crate::out!("  \x1b[2m{said} `{prefix}`\x1b[0m");
    answer
}

/// A side answer, set apart from the turn's own output.
pub(super) fn print_aside(q: &str, r: &Result<AsideAnswer, String>, theme: crate::ui::Theme) {
    let head: String = q.lines().next().unwrap_or("").chars().take(80).collect();
    crate::out!("\x1b[38;2;200;160;255m◇ btw\x1b[0m \x1b[1m{head}\x1b[0m");
    match r {
        Ok(a) => {
            let mut md = crate::render::Markdown::new();
            let mut body = md.feed(&format!("{}\n", a.text.trim()), theme);
            body += &md.flush(theme);
            for l in body.trim_end().lines() {
                crate::out!("  {l}");
            }
        }
        Err(e) => crate::out!("  \x1b[33m{e}\x1b[0m"),
    }
    crate::out!("\x1b[2m  (side answer: not added to the conversation)\x1b[0m");
}

/// The dim line after a reply: how long it worked, how many model calls, the tokens it used, when it ended.
/// `hint`: it ran commands, so say (not dimmed) that Ctrl+O shows them.
fn turn_summary(took: Duration, steps: u64, input: u64, output: u64, clock: &str, stopped: bool, hint: bool) -> String {
    let what = if stopped { "Stopped after" } else { "Worked for" };
    let steps = match steps { 1 => "1 step".to_string(), n => format!("{n} steps") };
    let steps = if hint { format!("{steps} \x1b[22m\x1b[36m(ctrl+o to view)\x1b[0m\x1b[2m") } else { steps };
    format!("✻ {what} {} · {steps} · ↑{} ↓{} · done {}", crate::tui::secs(took), crate::tui::human(input),
            crate::tui::human(output), clock.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_summary_line() {
        assert_eq!(turn_summary(Duration::from_secs(38), 5, 42_100, 1_800, " 1:24 PM", false, false),
                   "✻ Worked for 38s · 5 steps · ↑42K ↓1.8K · done 1:24 PM");
        assert_eq!(crate::tui::strip_ansi(&turn_summary(Duration::from_secs(38), 5, 42_100, 1_800, " 1:24 PM", false, true)),
                   "✻ Worked for 38s · 5 steps (ctrl+o to view) · ↑42K ↓1.8K · done 1:24 PM", "the hint sits right after the steps");
        assert_eq!(turn_summary(Duration::from_secs(125), 1, 900, 12, "11:02 AM", true, false),
                   "✻ Stopped after 2m05s · 1 step · ↑900 ↓12 · done 11:02 AM");
    }
}
