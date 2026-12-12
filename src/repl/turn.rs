//! Running a turn from the chat. The agent works on a scoped worker thread while this thread keeps the keyboard:
//! Esc stops the turn, typed messages are queued for the model's next step (commands wait for the turn's end),
//! and approval requests from the worker are answered here. The two interfaces differ only in how they read keys
//! and ask; that part is a `TurnView`.

use super::{idle, short_line, view_session, Ask, Repl};
use crate::agent::{Interrupted, Status};
use crate::app::submit;
use crate::keys::Key;
use crate::permissions::Approval;
use crate::tui::{Editor, Input};
use anyhow::Result;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver};
use std::sync::Mutex;
use std::time::Duration;

/// What the keyboard side can do while the worker runs.
pub(super) struct Watch<'a> {
    pub approvals: &'a Receiver<Ask>,
    pub workdir: &'a Path,
    cancel: &'a AtomicBool,
    inbox: &'a Mutex<Vec<String>>,
    later: &'a mut Vec<String>,
}

/// Where a message typed during a turn went.
pub(super) enum Queued {
    /// A /command or !command: it runs when the turn ends.
    Later,
    /// A message: the model gets it before its next step.
    Inbox,
}

impl Watch<'_> {
    /// Stop the turn and the command it is running. True the first time it is asked.
    pub fn stop(&self) -> bool {
        if self.cancel.swap(true, Ordering::SeqCst) {
            return false;
        }
        crate::tool::kill_running();
        true
    }

    pub fn queue(&mut self, msg: String) -> Queued {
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
    /// One message to the model, in whichever interface is showing.
    pub(super) fn turn(&mut self, text: &str) -> Result<String> {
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
    pub(super) fn turn_tui(&mut self, ed: &mut Editor, text: &str) -> Result<String> {
        self.drive(text, &mut Tui { ed })
    }

    /// Submit the message (with @mentions and images), run turns until no queued message is left, then show what
    /// changed. Returns the last reply.
    fn drive(&mut self, text: &str, view: &mut dyn TurnView) -> Result<String> {
        let (full, images) = self.prepare_message(text);
        submit(&mut self.agent, &full, &images)?;
        let mut reply = String::new();
        loop {
            match self.watch_one(view) {
                Ok(out) => {
                    if out.status != Status::Done {
                        crate::out!("{}", self.agent.ui.warn(&format!("{}: {}", out.status, out.summary)));
                    }
                    reply = out.summary;
                }
                Err(Interrupted) => {
                    self.agent.interrupted()?;
                    self.say("turn stopped");
                }
            }
            // messages queued after the model's last step start the next turn; a stopped turn keeps them queued
            let left = self.agent.take_queued();
            if left.is_empty() || self.cancel.load(Ordering::SeqCst) {
                self.agent.requeue(left);
                break;
            }
            let next = left.join("\n\n");
            view.resubmitting(&next);
            submit(&mut self.agent, &next, &[])?;
        }
        self.cancel.store(false, Ordering::SeqCst);
        idle(&mut self.agent);
        self.show_turn_diff();
        Ok(reply)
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

    /// Run one turn on a worker thread while `view` watches the keyboard.
    fn watch_one(&mut self, view: &mut dyn TurnView) -> Result<crate::agent::Outcome, Interrupted> {
        self.cancel.store(false, Ordering::SeqCst);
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
        let later = &mut self.later;
        let agent = &mut self.agent;
        view.working(true);
        let result = std::thread::scope(|scope| {
            let worker = scope.spawn(move || agent.run_turn());
            let mut w = Watch { approvals: &approvals, workdir: &workdir, cancel: &cancel, inbox: &inbox, later };
            while !worker.is_finished() {
                view.poll(&mut w);
            }
            worker.join().unwrap_or(Err(Interrupted))
        });
        view.working(false);
        self.agent.set_approver(None);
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
            Some(Key::Enter) if !self.typed.trim().is_empty() => {
                let msg = std::mem::take(&mut self.typed).trim().to_string();
                match w.queue(msg.clone()) {
                    Queued::Later => crate::out!("\x1b[2m↳ {msg} runs when this turn ends (Esc stops it now)\x1b[0m"),
                    Queued::Inbox => crate::out!("\x1b[2m↳ queued for the next step: {msg}\x1b[0m"),
                }
            }
            Some(Key::Char(c)) => {
                if self.typed.is_empty() {
                    eprintln!("\x1b[2m(typing a message for the model; Enter queues it, Esc stops the turn)\x1b[0m");
                }
                self.typed.push(c);
            }
            Some(Key::Backspace) => {
                self.typed.pop();
            }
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
            _ => {}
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
            Input::Open(dir) => view_session(Path::new(&dir), Some(w.approvals)),
            Input::Submit(msg) => {
                let line = short_line(&msg);
                match w.queue(msg.clone()) {
                    Queued::Later => crate::tui::hint(&format!("{line} runs when this turn ends")),
                    Queued::Inbox => crate::tui::queued(&msg),
                }
            }
            Input::Interrupt => {
                if w.stop() {
                    crate::tui::hint("stopping…");
                }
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
