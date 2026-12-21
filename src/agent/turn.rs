//! The turn loop: call the model, run its tool calls, repeat until it answers without one; and what to do
//! when a call fails.

use super::{Agent, Fail, Interrupted, Outcome, Status};
use crate::hooks;
use crate::meter;
use crate::provider;
use crate::retry::{unpaired, ModelError};
use crate::session::Meta;
use crate::tool;
use anyhow::Result;
use regex::Regex;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

pub const PROGRESS_PROMPT: &str = "
## Progress updates
Before your first tool call, state in one sentence what you are about to do. While working, give short updates at
key moments: when you find something, change direction, or hit a blocker. Brief is good; silent is not. One sentence
per update is almost always enough. Use the person's language.
Share useful findings, decisions and next steps, not your internal deliberation. Group related operations into one
update rather than narrating each tool call. Do not invent progress or repeat an update when nothing has changed.
Before a lengthy operation, briefly say what you are doing and why. If work remains, include your update with the
next tool call in the same response: a reply without a tool call ends your turn. Finish with the result, not a promise
to keep working.
";

const REMINDER: &str = "[harness] The user hasn't heard from you in a while. As you continue, keep them updated when there's \
something to tell: a finding, a change of plan, or a blocker. One short sentence is enough; don't \
narrate internal deliberation or invent progress. If work remains, include the update with your next \
tool call in the same response.";

/// One user turn's silence budget (Freehand's progress.Reminder): 5 silent replies or 60 s, at most 3 reminders.
struct Reminder {
    since: Instant,
    silent: u32,
    sent: u32,
}

impl Reminder {
    fn new() -> Self {
        Reminder { since: Instant::now(), silent: 0, sent: 0 }
    }
    fn observe(&mut self, text: &str) {
        if text.trim().is_empty() {
            self.silent += 1;
        } else {
            self.since = Instant::now();
            self.silent = 0;
            self.sent = 0;
        }
    }
    fn note(&mut self) -> Option<&'static str> {
        if self.silent == 0 || self.sent >= 3 || (self.silent < 5 && self.since.elapsed() < Duration::from_secs(60)) {
            return None;
        }
        self.sent += 1;
        self.silent = 0;
        self.since = Instant::now();
        Some(REMINDER)
    }
}

/// A 400 caused by reasoning items the API no longer accepts.
fn reasoning_rejected() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)reasoning|encrypted|thinking|signature|thought").unwrap())
}

/// The model gets this many empty replies in a row before the turn ends with an error.
const MAX_EMPTY_REPLIES: u32 = 3;

/// After a model API error: try again (the transcript was repaired), or end the turn with this outcome.
enum Recovery {
    Retry,
    Stop(Outcome),
}

impl Agent {
    /// Run until the model replies without a tool call, or a stop condition. Err only when stopped (Ctrl+C).
    pub fn run_turn(&mut self) -> Result<Outcome, Interrupted> {
        let out = self.run_turn_inner();
        crate::give_back_memory();
        if let Ok(o) = &out {
            let summary: String = o.summary.chars().take(2000).collect();
            hooks::run("post_turn", json!({"status": o.status.as_str(), "summary": summary, "turn": self.session.n(Meta::Turn),
                "session": self.session.dir.display().to_string(), "cost_usd": self.session.f(Meta::CostUsd)}), &self.cfg.workdir(), false);
        }
        out
    }

    fn run_turn_inner(&mut self) -> Result<Outcome, Interrupted> {
        self.last_bash_failure = None;
        self.on_backup = false; // each message tries the main model first
        let start_turn = self.session.n(Meta::Turn);
        let mut empty = 0;
        let mut progress = (self.cfg.get("progress_updates").and_then(|v| v.as_bool()) == Some(true)).then(Reminder::new);
        let mut overflow_compacted = false;
        let tools = vec![tool::spec(&self.user)];
        loop {
            if let Some(stop) = self.limit_reached(start_turn) {
                return Ok(stop);
            }
            if self.cancelled() {
                return Err(Interrupted);
            }
            self.adopt_edits("before the call");
            crate::give_back_memory(); // what the last step's output and request freed
            self.flush_notes();
            self.deliver_queued();
            self.session.add(Meta::Turn, 1);
            if !overflow_compacted {
                if let Err(Fail::Cancelled) = self.compact(false) {
                    return Err(Interrupted);
                }
            }
            if let Some(p) = progress.as_mut() {
                self.remind_progress(p);
            }
            self.ui.turn(self.session.n(Meta::Turn));
            let checkpoint = (self.items.len(), Self::fingerprint(&self.items));

            let cfg = self.cfg.clone();
            let prompt = self.prompt.clone();
            let (reply, latency) = match self.call(&cfg, &prompt, None, &tools, "turn") {
                Ok(r) => r,
                Err(Fail::Cancelled) => return Err(Interrupted),
                Err(Fail::Model(e)) => match self.recover(&e, &mut overflow_compacted) {
                    Recovery::Retry => continue,
                    Recovery::Stop(o) => return Ok(o),
                },
            };
            self.session.edited_pending = false;
            self.account(&reply, latency, "turn", &cfg);
            overflow_compacted = false;
            let key = self.request_key();
            let tokens = self.session.n(Meta::LastContextTokens);
            self.session.set(Meta::CompactionUsage, json!({"count": checkpoint.0, "prefix": checkpoint.1, "tokens": tokens, "request": key}));
            if reply.refusal {
                let _ = self.save();
                return Ok(Outcome::new(
                    Status::StoppedRefusal,
                    "the model's safety classifier declined this turn; nothing from that response was kept or run",
                ));
            }
            let (new_items, calls, text) = self.provider.digest(&reply, self.cfg.bool("keep_reasoning_items", true));
            if calls.is_empty() && text.trim().is_empty() && reply.incomplete.is_none() {
                empty += 1;
                let _ = self.save();
                if empty >= MAX_EMPTY_REPLIES {
                    return Ok(Outcome::new(
                        Status::Error,
                        "the model returned no assistant text or tool calls in 3 consecutive responses; no final answer was received",
                    ));
                }
                self.ui.retry("the model sent an empty reply", 0.2, empty, MAX_EMPTY_REPLIES - 1);
                if !self.sleep(0.2) {
                    return Err(Interrupted);
                }
                continue;
            }
            empty = 0;
            if let Some(p) = progress.as_mut() {
                p.observe(&text);
            }
            self.items.extend(new_items);
            if let Some(d) = &reply.incomplete {
                self.notes.push(format!("[harness] the model response was cut off: {d}"));
            }
            if !text.is_empty() {
                self.session.journal("assistant", json!({"text": text}));
            }
            self.run_calls(&calls)?;
            self.end_step(calls.len());
            if calls.is_empty() && reply.incomplete.is_none() {
                return Ok(Outcome::new(Status::Done, text));
            }
        }
    }

    /// max_turns for this run, a front end's token limit, or max_cost_usd for the session.
    fn limit_reached(&self, start_turn: u64) -> Option<Outcome> {
        let max_turns = self.cfg.u64("max_turns").unwrap_or(u64::MAX);
        if self.session.n(Meta::Turn) - start_turn >= max_turns {
            return Some(Outcome::new(Status::StoppedMaxTurns, format!("max_turns={max_turns} reached")));
        }
        if let Some(limit) = self.token_limit {
            if self.session.n(Meta::InputTokens) + self.session.n(Meta::OutputTokens) >= limit {
                return Some(Outcome::new(Status::StoppedMaxCost, "the token budget is used up"));
            }
        }
        let cap = self.cfg.f64("max_cost_usd")?;
        (self.session.f(Meta::CostUsd) >= cap).then(|| Outcome::new(Status::StoppedMaxCost, format!("max_cost_usd={cap} reached")))
    }

    /// Messages the person sent while the model worked: typed here (the inbox), or written to .state/inbox.jsonl
    /// from another session that is watching this one. They go in as user messages before the next call.
    fn deliver_queued(&mut self) {
        let mut queued: Vec<String> = std::mem::take(&mut *self.inbox.lock().unwrap());
        if let Ok(text) = std::fs::read_to_string(self.session.state_dir.join("inbox.jsonl")) {
            let seen = self.session.n(Meta::InboxFileLines) as usize;
            let lines = whole_lines(&text);
            for l in lines.iter().skip(seen) {
                let Ok(record) = serde_json::from_str::<Value>(l) else { continue };
                if let Some(t) = record["subtask"].as_str() {
                    queued.push(t.to_string());
                } else if let Some(t) = record["text"].as_str() {
                    queued.push(format!("[a message from the person, who is watching this session] {t}"));
                }
            }
            if lines.len() > seen {
                self.session.set(Meta::InboxFileLines, json!(lines.len()));
                self.ingest_subagents();
            }
        }
        for text in queued {
            let m = self.provider.user(&text);
            self.items.push(m);
            self.session.journal("user", json!({"text": text, "queued": true}));
            self.ui.delivered(&text);
        }
    }

    fn remind_progress(&mut self, p: &mut Reminder) {
        if let Some(n) = p.note() {
            self.note(n);
            self.session.journal("progress_reminder", json!({"count": p.sent}));
            let _ = self.save();
        }
    }

    /// What to do about an error the model API returned: repair the transcript and retry, or end the turn.
    fn recover(&mut self, e: &ModelError, overflow_compacted: &mut bool) -> Recovery {
        if e.overflow() {
            if !*overflow_compacted && matches!(self.compact(true), Ok(true)) {
                *overflow_compacted = true;
                return Recovery::Retry;
            }
            return Recovery::Stop(Outcome::new(Status::ContextFull, self.context_full()));
        }
        if self.session.edited_pending && e.rejects_transcript_edit() {
            if let Some(good) = self.session.last_good() {
                self.items = good;
                let body: String = e.body.chars().take(1500).collect();
                self.note(&format!("[harness] the API rejected your edited transcript (HTTP {}); the last accepted transcript was restored. Error: {body}", e.status));
                self.session.journal("transcript_revert", json!({"error": body}));
                self.ui.info("the API rejected the edited transcript; restored the last accepted one");
                self.session.edited_pending = false;
                let _ = self.save();
                return Recovery::Retry;
            }
        }
        if e.status == 400 && unpaired().is_match(&e.body) && self.repair_tool_pairs().unwrap_or(0) > 0 {
            return Recovery::Retry;
        }
        if e.status == 400 && reasoning_rejected().is_match(&e.body) && self.provider.strip_reasoning(&mut self.items) > 0 {
            let body: String = e.body.chars().take(1000).collect();
            self.note(&format!("[harness] the API rejected earlier reasoning items (HTTP 400), so they were removed from your transcript. Error: {body}"));
            self.session.journal("reasoning_strip", json!({"error": body}));
            let _ = self.save();
            return Recovery::Retry;
        }
        if e.code.as_deref() == Some("context_length_exceeded") {
            return Recovery::Stop(Outcome::new(Status::ContextFull, self.context_full()));
        }
        Recovery::Stop(Outcome::new(Status::Error, e.text()))
    }

    /// Run the reply's tool calls in order; each gets a result item (an argument error is a result too).
    fn run_calls(&mut self, calls: &[provider::Call]) -> Result<(), Interrupted> {
        for (k, call) in calls.iter().enumerate() {
            if self.cancelled() {
                return Err(Interrupted);
            }
            let (args, invalid) = match serde_json::from_str::<Value>(&call.arguments) {
                Ok(a) => {
                    let bad = call.invalid.clone().or_else(|| tool::invalid_arguments(&call.name, &a));
                    (a, bad)
                }
                Err(e) => (json!({}), Some(format!("{}: arguments are not valid JSON ({e})", call.name))),
            };
            self.session.add(Meta::ToolCalls, 1);
            self.session.journal("tool_call", json!({"tool": call.name, "args": args.to_string()}));
            let result = match invalid {
                Some(why) => why,
                None if call.name == "bash" => self.run_bash(&args, k + 1)?,
                None => format!("unknown tool {}", call.name),
            };
            let r = self.provider.tool_result(&call.id, &result);
            self.items.push(r);
        }
        Ok(())
    }

    /// After a step: subagent costs, the model's own transcript edits, the status line note, save, report.
    fn end_step(&mut self, calls: usize) {
        self.ingest_subagents();
        self.adopt_edits("mid-turn");
        self.flush_notes();
        if self.cfg.bool("status_line", true) {
            let line = self.status_line();
            self.note(&line);
        }
        let _ = self.save();
        let line = self.status_line();
        let short = line.get(10..).unwrap_or(&line);
        self.session.log(&format!("{short} | {calls} tool calls | {} items", self.items.len()));
        self.ui.status(short);
        let stats = self.stats();
        self.ui.stats(stats);
    }

    fn context_full(&self) -> String {
        let w = self.window().map(|w| format!(" of {}", meter::commas(w))).unwrap_or_default();
        format!(
            "the context no longer fits the model's window{w} tokens (last request: {} tokens before this turn)",
            meter::commas(self.session.n(Meta::LastContextTokens))
        )
    }
}

/// The lines that are complete: a record still being written (no newline yet) is read next time.
fn whole_lines(text: &str) -> Vec<&str> {
    text.split_inclusive('\n').filter(|l| l.ends_with('\n')).map(str::trim_end).collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_half_written_inbox_line_waits() {
        assert_eq!(super::whole_lines("{\"a\":1}\n{\"b\":"), ["{\"a\":1}"]);
        assert_eq!(super::whole_lines("x\ny\n"), ["x", "y"]);
        assert!(super::whole_lines("").is_empty());
    }

    use super::*;

    #[test]
    fn progress_reminders_wait_for_silence_and_stop_after_three() {
        let mut r = Reminder::new();
        assert_eq!(r.note(), None, "nothing to remind about yet");
        for round in 0..4 {
            for _ in 0..5 {
                r.observe("");
            }
            let expected = if round < 3 { Some(REMINDER) } else { None };
            assert_eq!(r.note(), expected, "round {round}");
        }
    }
}
