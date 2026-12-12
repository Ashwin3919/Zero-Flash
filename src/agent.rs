//! The Loop block: send the transcript, run the tool calls, append the results, repeat until the model replies
//! without a tool call. A port of Freehand's Agent.run_turn / call_model, with compaction, the call trace,
//! progress reminders and the person's hooks.

use crate::compaction;
use crate::config::Config;
use crate::hooks;
use crate::meter;
use crate::provider::{self, Provider, Reply, Request};
use crate::retry::{self, unpaired, Decision};
pub use crate::retry::ModelError;
use crate::session::{Loaded, Session, Meta};
use crate::tool::{self, BashError};
use crate::trace::Trace;
use crate::ui::Display;
use anyhow::Result;
use regex::Regex;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const NO_RESULT: &str = "[harness] this tool call has no result: the agent process stopped before it returned";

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

pub enum Fail {
    Model(ModelError),
    Cancelled,
}

/// The model gets this many empty replies in a row before the turn ends with an error.
const MAX_EMPTY_REPLIES: u32 = 3;

/// After a model API error: try again (the transcript was repaired), or end the turn with this outcome.
enum Recovery {
    Retry,
    Stop(Outcome),
}

/// The person stopped the turn (Esc / Ctrl+C). The caller runs `Agent::interrupted` to close it cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interrupted;

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("interrupted")
    }
}

impl std::error::Error for Interrupted {}

pub struct Agent {
    /// The session on disk: meta, journal, transcript files.
    pub session: Session,
    pub cfg: Config,
    /// The transcript sent with every request (the model may edit it on disk; see adopt_edits).
    items: Vec<Value>,
    provider: Box<dyn Provider + Send>,
    prompt: String,
    notes: Vec<String>,
    user: String,
    cancel: Arc<AtomicBool>,
    /// Where progress goes: the terminal, or a sink for the ACP and web front ends.
    pub ui: Display,
    trace: Trace,
    /// Asks the person about a command that needs approval; None: nobody to ask (refused).
    approver: Option<crate::permissions::Approver>,
    /// Prefixes the person allowed for this session ("allow" answers without "always").
    session_allow: Vec<String>,
    /// Messages the person sent while a turn runs; delivered before the next model call.
    inbox: Arc<std::sync::Mutex<Vec<String>>>,
    /// Plan mode: commands run in a read-only sandbox.
    plan_mode: bool,
}

/// How a run ended. The names (`as_str`) are what meta.json, the journal, hooks and the web/ACP front ends see.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Done,
    Error,
    ContextFull,
    StoppedMaxTurns,
    StoppedMaxCost,
    StoppedRefusal,
    Interrupted,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Done => "done",
            Status::Error => "error",
            Status::ContextFull => "context_full",
            Status::StoppedMaxTurns => "stopped_max_turns",
            Status::StoppedMaxCost => "stopped_max_cost",
            Status::StoppedRefusal => "stopped_refusal",
            Status::Interrupted => "interrupted",
        }
    }

    /// `flash -p` / `flash sub` exit code: 0 done, 1 error, 2 stopped by a limit, 130 interrupted.
    pub fn exit_code(self) -> i32 {
        match self {
            Status::Done => 0,
            Status::Error => 1,
            Status::Interrupted => 130,
            Status::ContextFull | Status::StoppedMaxTurns | Status::StoppedMaxCost | Status::StoppedRefusal => 2,
        }
    }
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

pub struct Outcome {
    pub status: Status,
    pub summary: String,
}

impl Outcome {
    fn new(status: Status, summary: impl Into<String>) -> Outcome {
        Outcome { status, summary: summary.into() }
    }
}

impl Agent {
    pub fn new(s: Session, cfg: Config, prompt_template: &str, cancel: Arc<AtomicBool>, ui: Display) -> Result<Agent> {
        let provider = provider::get(&cfg.str("provider").unwrap_or_else(|| "anthropic".into()))?;
        let mut prompt = prompt_template
            .replace("{transcript_path}", &s.transcript_path().display().to_string())
            .replace("{image_part}", provider.image_part());
        if cfg.get("progress_updates").and_then(|v| v.as_bool()) == Some(true) {
            prompt.push_str(PROGRESS_PROMPT);
        }
        let user = std::env::var("USER").unwrap_or_else(|_| "the current user".into());
        let trace = Trace::new(&s.dir);
        Ok(Agent { session: s, cfg, items: vec![], provider, prompt, notes: vec![], user, cancel, ui, trace, approver: None,
                   session_allow: vec![], inbox: Arc::new(std::sync::Mutex::new(vec![])), plan_mode: false })
    }

    // ---- what front ends may see and set ------------------------------------------------------------------ //

    pub fn items(&self) -> &[Value] {
        &self.items
    }
    /// Append one transcript item (a user message built with `user_message*`).
    pub fn push_item(&mut self, item: Value) {
        self.items.push(item);
    }
    pub fn prompt(&self) -> &str {
        &self.prompt
    }
    /// Who answers approval requests; None: nobody (commands that need one are refused).
    pub fn set_approver(&mut self, approver: Option<crate::permissions::Approver>) {
        self.approver = approver;
    }
    /// Command prefixes the person allowed for this session only.
    pub fn session_allowed(&self) -> &[String] {
        &self.session_allow
    }
    /// Plan mode: commands run in a read-only sandbox.
    pub fn set_plan_mode(&mut self, on: bool) {
        self.plan_mode = on;
    }
    /// The queue of messages typed while a turn runs (shared with the thread that reads the keyboard).
    pub fn inbox(&self) -> Arc<std::sync::Mutex<Vec<String>>> {
        self.inbox.clone()
    }
    /// Messages still queued after a turn; they are no longer queued.
    pub fn take_queued(&self) -> Vec<String> {
        std::mem::take(&mut *self.inbox.lock().unwrap())
    }
    /// Put messages back in the queue (a stopped turn keeps them for later).
    pub fn requeue(&self, messages: Vec<String>) {
        self.inbox.lock().unwrap().extend(messages);
    }

    /// Continue a saved session: its transcript, with any tool call left without a result closed.
    pub fn resume(&mut self) -> Result<()> {
        self.items = self.session.load_state()?.unwrap_or_default();
        self.session.add(Meta::Restarts, 1);
        self.repair_tool_pairs()?;
        self.session.log(&format!("resumed at turn {} ({} items)", self.session.n(Meta::Turn), self.items.len()));
        Ok(())
    }

    /// Change the model (and provider) between turns (/model). Moving between transcript formats is not supported.
    pub fn switch_model(&mut self, model: &str, provider_name: Option<&str>) -> Result<()> {
        if let Some(p) = provider_name {
            let new = provider::get(p)?;
            if new.name() != self.provider.name() && !self.items.is_empty() {
                anyhow::bail!("this session's transcript is in the {} format; start a /new session to use {p}", self.provider.name());
            }
            self.provider = new;
            self.cfg.set("provider", json!(p));
        }
        let before = self.cfg.model();
        self.cfg.set("model", json!(model));
        if !self.items.is_empty() && before != model {
            self.notes.push(format!("[harness] the person switched the model from {before} to {model}."));
        }
        self.save_config()
    }

    pub fn save_config(&self) -> Result<()> {
        crate::session::write_json(&self.session.dir.join("config.json"), &self.cfg.to_json())?;
        Ok(())
    }

    /// The settings for chores (compaction summaries, /commit): the cheaper "chore_model" when one is set.
    pub fn chore_cfg(&self) -> Config {
        let mut cfg = self.cfg.clone();
        if let Some(m) = self.cfg.str("chore_model") {
            cfg.set("model", json!(m));
        }
        cfg
    }

    /// Take up what subagents this session started have finished (they append to .state/subagents.jsonl): their
    /// tokens and cost count toward this session's, so the status line and max_cost_usd see them.
    pub fn ingest_subagents(&mut self) {
        let path = self.session.state_dir.join("subagents.jsonl");
        let Ok(text) = std::fs::read_to_string(&path) else { return };
        let seen = self.session.n(Meta::SubagentLines) as usize;
        let lines: Vec<&str> = text.lines().collect();
        if lines.len() <= seen {
            return;
        }
        for line in &lines[seen..] {
            let Ok(r) = serde_json::from_str::<Value>(line) else { continue };
            let n = |k: &str| r[k].as_u64().unwrap_or(0);
            self.session.add(Meta::Subagents, 1);
            self.session.add(Meta::SubagentInputTokens, n("input_tokens"));
            self.session.add(Meta::SubagentCachedTokens, n("cached_tokens"));
            self.session.add(Meta::SubagentOutputTokens, n("output_tokens"));
            match r["cost_usd"].as_f64() {
                Some(c) if r["cost_known"] != json!(false) => {
                    let sub = ((self.session.f(Meta::SubagentCostUsd) + c) * 1e6).round() / 1e6;
                    let total = ((self.session.f(Meta::CostUsd) + c) * 1e6).round() / 1e6;
                    self.session.set(Meta::SubagentCostUsd, json!(sub));
                    self.session.set(Meta::CostUsd, json!(total));
                }
                _ => self.session.set(Meta::CostKnown, json!(false)),
            }
            self.session.journal("subagent", r.clone());
        }
        self.session.set(Meta::SubagentLines, json!(lines.len()));
    }

    pub fn window(&self) -> Option<u64> {
        self.cfg.u64("context_window").or_else(|| crate::context::context_window(&self.cfg.model()))
    }

    pub fn provider_name(&self) -> &'static str {
        self.provider.name()
    }

    pub fn user_message(&self, text: &str) -> Value {
        self.provider.user(text)
    }

    pub fn user_message_with_images(&self, text: &str, images: &[(String, String)]) -> Value {
        if images.is_empty() { self.provider.user(text) } else { self.provider.user_with_images(text, images) }
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    fn note(&mut self, text: &str) {
        let model = self.cfg.model();
        self.provider.add_note(&mut self.items, &model, text);
    }

    fn flush_notes(&mut self) {
        if !self.notes.is_empty() {
            let text = self.notes.join("\n");
            self.notes.clear();
            self.note(&text);
        }
    }

    pub fn save(&mut self) -> Result<()> {
        self.session.save_transcript(&self.items, true)?;
        self.session.save_meta()
    }

    pub fn repair_tool_pairs(&mut self) -> Result<usize> {
        let added = self.provider.pair_calls(&mut self.items, NO_RESULT);
        if added > 0 {
            self.notes.push(format!(
                "[harness] {added} tool call(s) had no result because the agent process stopped before they returned; \
                 each got an error result. Re-run them if still needed."
            ));
            self.session.journal("tool_result_repair", json!({"added": added}));
            self.save()?;
        }
        Ok(added)
    }

    /// Take up an edit of transcript.json made by the model (through bash) or the person (/context).
    pub fn adopt_edits(&mut self, when: &str) {
        match self.session.load_if_edited(&mut self.items) {
            Loaded::Same => {}
            Loaded::Broken(e) => self.notes.push(format!(
                "[harness] transcript.json was edited but could not be loaded ({e}); the previous transcript is used."
            )),
            Loaded::Edited { before, after, tail } => {
                let kept = if tail > 0 {
                    format!("; the {tail} items of the current turn were appended after them")
                } else {
                    String::new()
                };
                self.notes.push(format!("[harness] loaded your edited transcript.json ({before} -> {after} items{kept})."));
                self.session.journal("transcript_edit", json!({"when": when, "items_before": before, "items_after": after, "tail": tail}));
                self.ui.edit(before, after);
            }
        }
    }

    pub fn cost_known(&self) -> bool {
        self.session.flag(Meta::CostKnown, true)
    }

    pub fn status_line(&self) -> String {
        let s = &self.session;
        let cost = if self.cost_known() { format!(" | ${:.2}", s.f(Meta::CostUsd)) } else { String::new() };
        let window = self.window().map(|w| format!(" / {}", meter::commas(w))).unwrap_or_default();
        let subs = match s.n(Meta::Subagents) {
            0 => String::new(),
            n => format!(" | {n} subagent{} (in {} out {})", if n == 1 { "" } else { "s" },
                         meter::commas(s.n(Meta::SubagentInputTokens)), meter::commas(s.n(Meta::SubagentOutputTokens))),
        };
        format!(
            "[harness] turn {} | context {}{window} tokens | total in {} (cached {}) out {}{cost}{subs} | {:.1} min elapsed",
            s.n(Meta::Turn),
            meter::commas(s.n(Meta::LastContextTokens)),
            meter::commas(s.n(Meta::InputTokens)),
            meter::commas(s.n(Meta::CachedTokens)),
            meter::commas(s.n(Meta::OutputTokens)),
            (crate::session::now() - s.f(Meta::T0)) / 60.0
        )
    }

    /// What the interface's footer shows.
    pub fn tui_stats(&self) -> crate::tui::Stats {
        let window = self.window();
        crate::tui::Stats {
            model: self.cfg.model(),
            context: if self.session.n(Meta::LastContextTokens) > 0 { self.session.n(Meta::LastContextTokens) } else { self.context_tokens() },
            window,
            compact_at: compaction::threshold(window, &compaction::settings(&self.cfg)),
            input: self.session.n(Meta::InputTokens),
            output: self.session.n(Meta::OutputTokens),
            cost: self.cost_known().then(|| self.session.f(Meta::CostUsd)),
            permissions: crate::permissions::mode(&self.cfg),
            sandbox: self.cfg.str("sandbox").unwrap_or_else(|| "off".into()),
            subagents: self.session.n(Meta::Subagents),
        }
    }

    /// A harness note for the model, sent with the next request.
    pub fn queue_note(&mut self, text: &str) {
        self.notes.push(text.to_string());
    }

    /// A side question (/btw, /recap): answered from the conversation so far with one request, and not added to it.
    pub fn side_question(&mut self, question: &str) -> Result<String, String> {
        let mut items = self.items.clone();
        let note = format!("[harness] A side question from the person. Answer it briefly from what you know so far, in plain \
text, without calling any tool; it is not part of the task and is not kept in the conversation.\n\n{question}");
        let model = self.cfg.model();
        self.provider.add_note(&mut items, &model, &note);
        let cfg = self.cfg.clone();
        let prompt = self.prompt.clone();
        let tools = vec![tool::spec(&self.user)]; // the history may hold tool calls, which some APIs require tools for
        match self.call(&cfg, &prompt, Some(&items), &tools, "side") {
            Ok((r, lat)) => {
                self.account(&r, lat, "side", &cfg);
                let (_, _, text) = self.provider.digest(&r, false);
                let _ = self.session.save_meta();
                Ok(text)
            }
            Err(Fail::Cancelled) => Err("stopped".into()),
            Err(Fail::Model(e)) => Err(e.text()),
        }
    }

    /// The person's messages in the transcript: (item index, text), oldest first.
    pub fn user_turns(&self) -> Vec<(usize, String)> {
        self.items
            .iter()
            .enumerate()
            .filter(|(_, m)| m["role"] == "user")
            .filter_map(|(i, m)| {
                let has_result = m["content"].as_array().map(|c| c.iter().any(|b| b["type"] == "tool_result")).unwrap_or(false);
                let t = compaction::text(&m["content"]);
                let t = match t.find("</context>") {
                    Some(k) if t.starts_with("<context>") => t[k + 10..].trim_start().to_string(),
                    _ => t,
                };
                (!has_result && !t.starts_with("[harness]") && !t.starts_with("[the person ran") && !t.starts_with(compaction::PREFIX) && !t.trim().is_empty())
                    .then_some((i, t))
            })
            .collect()
    }

    /// Cut the conversation back to before item `index` (a user message).
    pub fn rewind_to(&mut self, index: usize, label: &str) -> Result<()> {
        self.items.truncate(index);
        self.session.remove(Meta::CompactionUsage);
        self.notes.push(format!("[harness] the person rewound the conversation to before their message “{}”; what came after it is gone.",
                                label.chars().take(80).collect::<String>()));
        self.session.journal("rewind", json!({"to_item": index}));
        self.save()
    }

    pub fn is_subagent(&self) -> bool {
        self.session.get(Meta::Parent).is_some()
    }

    fn account(&mut self, r: &Reply, latency: f64, purpose: &str, cfg: &Config) {
        let u = &r.usage;
        let c = meter::cost(meter::price_for(cfg), u);
        let s = &mut self.session;
        s.add(Meta::ModelCalls, 1);
        s.add(Meta::InputTokens, u.input);
        s.add(Meta::CachedTokens, u.cached);
        s.add(Meta::CacheWriteTokens, u.cache_write);
        s.add(Meta::OutputTokens, u.output);
        s.add(Meta::ReasoningTokens, u.reasoning);
        match c {
            Some(c) => {
                let total = ((s.f(Meta::CostUsd) + c) * 1e6).round() / 1e6;
                s.set(Meta::CostUsd, json!(total));
            }
            None => s.set(Meta::CostKnown, json!(false)),
        }
        if purpose == "turn" {
            s.set(Meta::LastContextTokens, json!(u.input));
        }
        let lat = ((s.f(Meta::ModelLatencyS) + latency) * 10.0).round() / 10.0;
        s.set(Meta::ModelLatencyS, json!(lat));
        s.journal("model_call", json!({
            "purpose": purpose, "model": r.model, "request_model": cfg.model(), "input_tokens": u.input,
            "cached_tokens": u.cached, "cache_write_tokens": u.cache_write, "output_tokens": u.output,
            "reasoning_tokens": u.reasoning, "cost_usd": c.map(|c| (c * 1e6).round() / 1e6),
            "latency_s": (latency * 10.0).round() / 10.0, "incomplete": r.incomplete,
        }));
    }

    fn sleep(&self, secs: f64) -> bool {
        let end = Instant::now() + Duration::from_secs_f64(secs.max(0.0));
        while Instant::now() < end {
            if self.cancelled() {
                return false;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        true
    }

    /// One model call with retries. `items` None means the session's transcript.
    fn call(&mut self, cfg: &Config, prompt: &str, items: Option<&[Value]>, tools: &[Value], purpose: &str) -> Result<(Reply, f64), Fail> {
        let max = cfg.u64("max_retries").unwrap_or(6) as u32;
        let key = provider::key_env(cfg, self.provider.as_ref()).and_then(|e| std::env::var(e).ok()).filter(|k| !k.is_empty());
        let (mut tries, mut net_tries) = (0u32, 0u32);
        let show = purpose == "turn" || purpose == "side";
        loop {
            if self.cancelled() {
                return Err(Fail::Cancelled);
            }
            let t0 = Instant::now();
            let ui = &mut self.ui;
            let mut on_text = |thinking: bool, t: &str| {
                if show {
                    if thinking { ui.thinking(t) } else { ui.text(t) }
                }
            };
            let mut req = Request {
                cfg,
                prompt,
                items: items.unwrap_or(&self.items),
                tools,
                key: key.as_deref(),
                cancel: &self.cancel,
                on_text: &mut on_text,
                sent: None,
            };
            let result = self.provider.send(&mut req);
            let sent = req.sent.take();
            self.ui.end_text();
            let n = sent.map(|b| self.trace.request(self.session.n(Meta::Turn), purpose, &b));
            let latency = t0.elapsed().as_secs_f64();
            let err = match result {
                Ok(r) => {
                    if let Some(n) = n {
                        self.trace.response(n, true, json!({"latency_s": latency, "output": r.output,
                            "usage": {"input": r.usage.input, "cached": r.usage.cached, "output": r.usage.output}}));
                    }
                    return Ok((r, latency));
                }
                Err(e) => e,
            };
            if let Some(n) = n {
                self.trace.response(n, false, retry::trace_record(&err));
            }
            let (reason, wait, err) = match retry::decide(err, tries, self.session.edited_pending) {
                Decision::Cancelled => return Err(Fail::Cancelled),
                Decision::GiveUp(e) => return Err(Fail::Model(e)),
                Decision::Retry { reason, wait_s, err } => (reason, wait_s, err),
                Decision::Reconnect(msg) => {
                    net_tries += 1;
                    if net_tries > max + 4 {
                        return Err(Fail::Model(ModelError::new(0, msg)));
                    }
                    let wait = retry::reconnect_wait(net_tries);
                    self.ui.retry(&format!("connection problem: {msg}"), wait, net_tries, max + 4);
                    self.session.journal("retry", json!({"reason": msg, "wait_s": wait, "attempt": net_tries, "layer": "connection"}));
                    if !self.sleep(wait) {
                        return Err(Fail::Cancelled);
                    }
                    continue;
                }
            };
            if tries >= max {
                return Err(Fail::Model(err));
            }
            tries += 1;
            self.ui.retry(&reason, wait, tries, max);
            self.session.journal("retry", json!({"reason": reason, "status": err.status, "wait_s": wait, "attempt": tries,
                                           "detail": provider::error_message(&err.body)}));
            if !self.sleep(wait) {
                return Err(Fail::Cancelled);
            }
        }
    }

    // ---- compaction ------------------------------------------------------------------------------------------ //

    fn fingerprint(items: &[Value]) -> String {
        crate::session::sha(serde_json::to_string(items).unwrap_or_default().as_bytes())
    }

    fn request_key(&self) -> String {
        crate::session::sha(format!("{}{}", self.cfg.model(), self.prompt).as_bytes())
    }

    /// The context size now: the last request's real size plus an estimate of what was added since; an estimate of
    /// everything once the messages it counted have changed.
    pub fn context_tokens(&self) -> u64 {
        if let Some(b) = self.session.get(Meta::CompactionUsage) {
            let count = b["count"].as_u64().unwrap_or(0) as usize;
            let tokens = b["tokens"].as_u64().unwrap_or(0);
            if tokens > 0
                && count <= self.items.len()
                && b["prefix"].as_str() == Some(Self::fingerprint(&self.items[..count]).as_str())
                && b["request"].as_str() == Some(self.request_key().as_str())
            {
                return tokens + compaction::estimate(&Value::Array(self.items[count..].to_vec()));
            }
        }
        compaction::estimate(&json!(self.prompt))
            + compaction::estimate(&tool::spec(&self.user))
            + compaction::estimate(&Value::Array(self.items.clone()))
    }

    /// Summarize older messages when the context passes the threshold (or, with `force`, after an overflow).
    pub fn compact(&mut self, force: bool) -> Result<bool, Fail> {
        self.compact_with(force, None)
    }

    /// Compaction, with what the person wants the summary to focus on (/compact FOCUS).
    pub fn compact_with(&mut self, force: bool, focus: Option<&str>) -> Result<bool, Fail> {
        let opts = compaction::settings(&self.cfg);
        let before = self.context_tokens();
        let limit = compaction::threshold(self.window(), &opts);
        if !force && limit.map(|l| before <= l).unwrap_or(true) {
            return Ok(false);
        }
        let Some(prep) = compaction::prepare(&self.items, opts.keep_recent_tokens) else { return Ok(false) };
        let reason = if force { "overflow" } else if opts.enabled { "threshold" } else { "fallback" };
        self.ui.info(&format!("compacting the context ({} tokens, {reason})…", meter::commas(before)));
        let original_sha = self.session.transcript_sha();
        let mut parts = vec![];
        let mut tasks = vec![(prep.history.clone(), prep.previous.clone(), false)];
        if !prep.prefix.is_empty() {
            tasks.push((prep.prefix.clone(), String::new(), true));
        }
        for (messages, previous, split) in tasks {
            if messages.is_empty() && previous.is_empty() {
                continue;
            }
            let mut content = compaction::prompt(&messages, &previous, split);
            if let Some(f) = focus.filter(|f| !f.trim().is_empty()) {
                content += &format!("\n\nThe person asked this summary to focus on: {f}");
            }
            let items = vec![self.provider.user(&content)];
            let mut cap = self.cfg.u64("max_output_tokens").unwrap_or(16384);
            if let Some(w) = self.window() {
                let room = w as i64
                    - compaction::estimate(&Value::Array(items.clone())) as i64
                    - compaction::estimate(&json!(compaction::SYSTEM)) as i64
                    - 1024;
                cap = cap.min(room.max(0) as u64);
            }
            if cap < 256 {
                self.compaction_failed("not enough context space to generate a summary");
                return Ok(false);
            }
            let mut cfg = self.chore_cfg();
            cfg.set("max_output_tokens", json!(cap));
            let resp = match self.call(&cfg, compaction::SYSTEM, Some(&items), &[], "compaction") {
                Ok((r, lat)) => {
                    self.account(&r, lat, "compaction", &cfg);
                    r
                }
                Err(Fail::Cancelled) => return Err(Fail::Cancelled),
                Err(Fail::Model(e)) => {
                    self.compaction_failed(&e.text());
                    return Ok(false);
                }
            };
            let (_, calls, reply) = self.provider.digest(&resp, false);
            if resp.incomplete.is_some() || resp.refusal || !calls.is_empty() || reply.trim().is_empty() {
                self.compaction_failed("the summary was empty, incomplete, refused, or contained tool calls");
                return Ok(false);
            }
            parts.push(format!("{}{}", if split { "## Current Task (Early Messages)\n" } else { "" }, reply.trim()));
        }
        let summary = parts.join("\n\n");
        let mut replacement = vec![self.provider.user(&format!("{}{summary}{}", compaction::PREFIX, compaction::SUFFIX))];
        replacement.extend(prep.kept.iter().cloned());
        let old = Value::Array(self.items.clone());
        if summary.is_empty() || compaction::estimate(&Value::Array(replacement.clone())) >= compaction::estimate(&old) {
            self.compaction_failed("the summary would not reduce the context");
            return Ok(false);
        }
        // An edit made while summarizing wins over the summary of the old version.
        self.adopt_edits("before the call");
        if self.session.transcript_sha() != original_sha {
            self.compaction_failed("the transcript changed while summarizing; kept the edit");
            return Ok(false);
        }
        let tag = &crate::session::sha(format!("{}", crate::session::now()).as_bytes())[..8];
        let archive = self.session.out_dir.join(format!("compaction-{:04}-{tag}.json", self.session.n(Meta::Turn)));
        let _ = crate::session::write_json(&archive, &json!({"items": old}));
        let old_n = self.items.len();
        self.items = replacement;
        self.session.remove(Meta::CompactionUsage);
        self.session.edited_pending = true;
        let _ = self.save();
        let after = self.context_tokens();
        self.session.journal("compaction", json!({"tokens_before": before, "estimated_tokens_after": after, "old_items": old_n,
            "new_items": self.items.len(), "archive": archive.display().to_string(), "reason": reason}));
        self.ui.info(&format!(
            "compacted: {} -> about {} tokens ({old_n} -> {} items); the full history is in {}",
            meter::commas(before), meter::commas(after), self.items.len(), archive.display()
        ));
        Ok(true)
    }

    fn compaction_failed(&mut self, error: &str) {
        self.session.journal("compaction_failed", json!({"error": error}));
        self.ui.info(&format!("compaction failed: {error}"));
    }

    // ---- turns ----------------------------------------------------------------------------------------------- //

    pub fn interrupted(&mut self) -> Result<()> {
        for id in self.provider.open_calls(&self.items) {
            let r = self.provider.tool_result(&id, "[interrupted by the user before this finished]");
            self.items.push(r);
        }
        self.notes.push("[harness] the user interrupted your previous turn.".into());
        self.flush_notes();
        self.session.journal("interrupt", json!({}));
        self.session.set(Meta::Status, json!("idle"));
        self.cancel.store(false, Ordering::SeqCst);
        self.save()
    }

    /// Run until the model replies without a tool call, or a stop condition. Err only when stopped (Ctrl+C).
    pub fn run_turn(&mut self) -> Result<Outcome, Interrupted> {
        let out = self.run_turn_inner();
        if let Ok(o) = &out {
            let summary: String = o.summary.chars().take(2000).collect();
            hooks::run("post_turn", json!({"status": o.status.as_str(), "summary": summary, "turn": self.session.n(Meta::Turn),
                "session": self.session.dir.display().to_string(), "cost_usd": self.session.f(Meta::CostUsd)}), &self.cfg.workdir(), false);
        }
        out
    }

    fn run_turn_inner(&mut self) -> Result<Outcome, Interrupted> {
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

    /// max_turns for this run, or max_cost_usd for the session.
    fn limit_reached(&self, start_turn: u64) -> Option<Outcome> {
        let max_turns = self.cfg.u64("max_turns").unwrap_or(u64::MAX);
        if self.session.n(Meta::Turn) - start_turn >= max_turns {
            return Some(Outcome::new(Status::StoppedMaxTurns, format!("max_turns={max_turns} reached")));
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
            let lines: Vec<&str> = text.lines().collect();
            for l in lines.iter().skip(seen) {
                if let Some(t) = serde_json::from_str::<Value>(l).ok().and_then(|v| v["text"].as_str().map(String::from)) {
                    queued.push(format!("[a message from the person, who is watching this session] {t}"));
                }
            }
            if lines.len() > seen {
                self.session.set(Meta::InboxFileLines, json!(lines.len()));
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
        if crate::tui::active() {
            crate::tui::set_stats(self.tui_stats());
        }
    }

    fn context_full(&self) -> String {
        let w = self.window().map(|w| format!(" of {}", meter::commas(w))).unwrap_or_default();
        format!(
            "the context no longer fits the model's window{w} tokens (last request: {} tokens before this turn)",
            meter::commas(self.session.n(Meta::LastContextTokens))
        )
    }

    fn run_bash(&mut self, args: &Value, k: usize) -> Result<String, Interrupted> {
        let outfile = self.session.out_dir.join(format!("t{:03}_c{k}.txt", self.session.n(Meta::Turn)));
        let cmd = args["command"].as_str().unwrap_or("").to_string();
        let workdir = self.cfg.workdir();
        self.ui.tool_start(args["description"].as_str().unwrap_or(""), &cmd);
        let payload = json!({"command": cmd, "cwd": workdir.display().to_string(), "session": self.session.dir.display().to_string()});
        match crate::permissions::check(&self.cfg, &cmd, &workdir, &self.session_allow) {
            crate::permissions::Check::Allowed => {}
            crate::permissions::Check::Denied(why) => {
                self.session.journal("tool_blocked", json!({"reason": why}));
                self.ui.tool_end(1, 0.0, false, &format!("refused: {why}"));
                return Ok(format!("bash: refused: this command {why}; nothing was run"));
            }
            crate::permissions::Check::Ask(why) => {
                let answer = match self.approver.as_mut() {
                    Some(ask) => ask(&cmd, &why),
                    None => crate::permissions::Approval::Deny,
                };
                if self.cancelled() {
                    return Err(Interrupted);
                }
                match answer {
                    crate::permissions::Approval::Allow => {
                        self.session.journal("approved", json!({"command": cmd, "always": false}));
                    }
                    crate::permissions::Approval::AllowAlways => {
                        let p = crate::permissions::asked_prefix(&self.cfg, &cmd, &workdir);
                        let _ = crate::permissions::remember(&workdir, &p);
                        self.session_allow.push(p.clone());
                        self.session.journal("approved", json!({"command": cmd, "always": p}));
                    }
                    crate::permissions::Approval::Deny => {
                        let interactive = self.approver.is_some();
                        self.session.journal("tool_blocked", json!({"reason": why, "asked": interactive}));
                        self.ui.tool_end(1, 0.0, false, "not allowed");
                        return Ok(if interactive {
                            format!("bash: the person said no to this command ({why}); nothing was run. Respect that: do not reach the same \
result another way (another command, a script, a different tool). Continue without it, or stop and ask them.")
                        } else {
                            format!("bash: this command needs the person's approval ({why}) and nobody can be asked in this run \
(permissions mode {}); nothing was run. Do not reach the same result another way; finish what you can without it and \
say in your reply what needs to be run.", crate::permissions::mode(&self.cfg))
                        });
                    }
                }
            }
        }
        if let Some(reason) = hooks::run("pre_bash", payload, &workdir, true) {
            self.session.journal("tool_blocked", json!({"reason": reason}));
            self.ui.tool_end(1, 0.0, false, &format!("blocked by hook: {reason}"));
            return Ok(format!("bash: blocked by hook: {reason}"));
        }
        let sandbox = crate::sandbox::Sandbox::from_config(&self.cfg, &workdir, &self.session.dir, self.plan_mode);
        let r = tool::run_bash(args, &tool::BashRun {
            default_timeout: self.cfg.u64("bash_timeout_s").unwrap_or(120),
            workdir: &workdir,
            outfile: &outfile,
            session_dir: &self.session.dir,
            max_chars: self.cfg.u64("tool_output_max_chars").unwrap_or(40000) as usize,
            cancel: &self.cancel,
            sandbox: &sandbox,
        });
        match r {
            Ok(o) => {
                self.session.add(Meta::BashCalls, 1);
                self.session.journal("tool_result", json!({"tool": "bash", "exit_code": o.exit_code, "killed": o.killed,
                    "duration_s": (o.duration * 10.0).round() / 10.0, "chars": o.chars, "output": outfile.display().to_string()}));
                hooks::run("post_bash", json!({"command": cmd, "exit_code": o.exit_code, "duration_s": o.duration,
                    "session": self.session.dir.display().to_string()}), &workdir, false);
                self.ui.tool_end(o.exit_code, o.duration, o.killed, &o.text);
                Ok(o.text)
            }
            Err(BashError::Cancelled) => Err(Interrupted),
            Err(BashError::Usage(msg)) => Ok(msg),
            Err(BashError::Io(e)) => {
                let msg = format!("bash: the tool call failed ({e})");
                self.session.journal("tool_error", json!({"tool": "bash", "error": msg}));
                Ok(msg)
            }
        }
    }

    pub fn finish(&mut self, status: Status, summary: &str) -> Result<()> {
        self.session.set(Meta::Status, json!(status.as_str()));
        self.session.set(Meta::FinishSummary, json!(summary));
        std::fs::write(self.session.log_dir.join("result.md"), format!("# {status}\n\n{summary}\n"))?;
        let short: String = summary.chars().take(2000).collect();
        self.session.journal("finish", json!({"status": status.as_str(), "summary": short}));
        self.save()?;
        let cost = if self.cost_known() { format!("${:.2}", self.session.f(Meta::CostUsd)) } else { "cost unknown".into() };
        self.session.log(&format!("finished: {status} after {} turns, {cost}", self.session.n(Meta::Turn)));
        Ok(())
    }

    /// The model's replies, newest first (for /copy).
    pub fn replies(&self) -> Vec<String> {
        self.items
            .iter()
            .rev()
            .filter(|m| m["role"] == "assistant")
            .map(|m| compaction::text(&m["content"]))
            .filter(|t| !t.trim().is_empty())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_keep_their_names_and_exit_codes() {
        let all = [
            (Status::Done, "done", 0),
            (Status::Error, "error", 1),
            (Status::ContextFull, "context_full", 2),
            (Status::StoppedMaxTurns, "stopped_max_turns", 2),
            (Status::StoppedMaxCost, "stopped_max_cost", 2),
            (Status::StoppedRefusal, "stopped_refusal", 2),
            (Status::Interrupted, "interrupted", 130),
        ];
        for (s, name, code) in all {
            assert_eq!((s.as_str(), s.exit_code(), s.to_string()), (name, code, name.to_string()));
        }
    }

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
