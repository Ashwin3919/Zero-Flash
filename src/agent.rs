//! The Loop block: send the transcript, run the tool calls, append the results, repeat until the model replies
//! without a tool call. A port of Freehand's Agent.run_turn / call_model, with compaction, the call trace,
//! progress reminders and the person's hooks.

use crate::compaction;
use crate::config::Config;
use crate::hooks;
use crate::meter;
use crate::provider::{self, Provider, Reply, Request, SendError};
use crate::session::{Loaded, Session};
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
const NON_RETRYABLE: &[&str] = &[
    "insufficient_quota", "quota_exceeded", "usage_limit_reached", "billing_hard_limit_reached", "invalid_api_key",
    "authentication_error", "permission_error", "invalid_request_error", "context_length_exceeded",
    "model_not_found", "content_policy_violation", "not_found_error",
];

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

#[derive(Debug)]
pub struct ModelError {
    pub status: u16, // 0: no answer at all
    pub body: String,
    pub code: Option<String>,
}

impl ModelError {
    fn new(status: u16, body: String) -> Self {
        let code = provider::error_code(&body);
        ModelError { status, body, code }
    }
    pub fn text(&self) -> String {
        let msg = provider::error_message(&self.body);
        if self.status == 0 { msg } else { format!("HTTP {}: {msg}", self.status) }
    }
    fn rejects_transcript_edit(&self) -> bool {
        self.status == 400
            || (self.status == 200
                && matches!(self.code.as_deref(), Some("validation_error" | "invalid_request_error"))
                && unpaired().is_match(&self.body))
    }
    fn overflow(&self) -> bool {
        compaction::overflow(self.status, self.code.as_deref(), &self.body)
    }
}

fn unpaired() -> &'static Regex {
    static RE: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)`tool_use` ids were found without `tool_result` blocks|No tool output found for function call|must be followed by tool messages responding to each|no tool call found for function call output").unwrap()
    })
}

pub enum Fail {
    Model(ModelError),
    Cancelled,
}

pub struct Agent {
    pub s: Session,
    pub cfg: Config,
    pub items: Vec<Value>,
    provider: Box<dyn Provider + Send>,
    pub prompt: String,
    notes: Vec<String>,
    user: String,
    pub cancel: Arc<AtomicBool>,
    pub ui: Display,
    trace: Trace,
    /// Asks the person about a command that needs approval; None: nobody to ask (refused).
    pub approver: Option<crate::permissions::Approver>,
    /// Prefixes the person allowed for this session ("allow" answers without "always").
    pub session_allow: Vec<String>,
    /// Messages the person sent while a turn runs; delivered before the next model call.
    pub inbox: Arc<std::sync::Mutex<Vec<String>>>,
    /// Plan mode: commands run in a read-only sandbox.
    pub plan_mode: bool,
}

pub struct Outcome {
    pub status: &'static str,
    pub summary: String,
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
        Ok(Agent { s, cfg, items: vec![], provider, prompt, notes: vec![], user, cancel, ui, trace, approver: None,
                   session_allow: vec![], inbox: Arc::new(std::sync::Mutex::new(vec![])), plan_mode: false })
    }

    /// Change the model (and provider) between turns (/model). Moving between transcript formats is not supported.
    pub fn switch_model(&mut self, model: &str, provider_name: Option<&str>) -> Result<()> {
        if let Some(p) = provider_name {
            let new = provider::get(p)?;
            if new.name() != self.provider.name() && !self.items.is_empty() {
                anyhow::bail!("this session's transcript is in the {} format; start a /new session to use {p}", self.provider.name());
            }
            self.provider = new;
            self.cfg.0.insert("provider".into(), json!(p));
        }
        let before = self.cfg.model();
        self.cfg.0.insert("model".into(), json!(model));
        if !self.items.is_empty() && before != model {
            self.notes.push(format!("[harness] the person switched the model from {before} to {model}."));
        }
        self.save_config()
    }

    pub fn save_config(&self) -> Result<()> {
        crate::session::write_json(&self.s.dir.join("config.json"), &Value::Object(self.cfg.0.clone()))?;
        Ok(())
    }

    /// The settings for chores (compaction summaries, /commit): the cheaper "chore_model" when one is set.
    pub fn chore_cfg(&self) -> Config {
        let mut cfg = self.cfg.clone();
        if let Some(m) = self.cfg.str("chore_model") {
            cfg.0.insert("model".into(), json!(m));
        }
        cfg
    }

    /// Take up what subagents this session started have finished (they append to .state/subagents.jsonl): their
    /// tokens and cost count toward this session's, so the status line and max_cost_usd see them.
    pub fn ingest_subagents(&mut self) {
        let path = self.s.state_dir.join("subagents.jsonl");
        let Ok(text) = std::fs::read_to_string(&path) else { return };
        let seen = self.s.n("subagent_lines") as usize;
        let lines: Vec<&str> = text.lines().collect();
        if lines.len() <= seen {
            return;
        }
        for line in &lines[seen..] {
            let Ok(r) = serde_json::from_str::<Value>(line) else { continue };
            let n = |k: &str| r[k].as_u64().unwrap_or(0);
            self.s.add("subagents", 1);
            self.s.add("subagent_input_tokens", n("input_tokens"));
            self.s.add("subagent_cached_tokens", n("cached_tokens"));
            self.s.add("subagent_output_tokens", n("output_tokens"));
            match r["cost_usd"].as_f64() {
                Some(c) if r["cost_known"] != json!(false) => {
                    let sub = ((self.s.f("subagent_cost_usd") + c) * 1e6).round() / 1e6;
                    let total = ((self.s.f("cost_usd") + c) * 1e6).round() / 1e6;
                    self.s.set("subagent_cost_usd", json!(sub));
                    self.s.set("cost_usd", json!(total));
                }
                _ => self.s.set("cost_known", json!(false)),
            }
            self.s.journal("subagent", r.clone());
        }
        self.s.set("subagent_lines", json!(lines.len()));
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
        self.s.save_transcript(&self.items, true)?;
        self.s.save_meta()
    }

    pub fn repair_tool_pairs(&mut self) -> Result<usize> {
        let added = self.provider.pair_calls(&mut self.items, NO_RESULT);
        if added > 0 {
            self.notes.push(format!(
                "[harness] {added} tool call(s) had no result because the agent process stopped before they returned; \
                 each got an error result. Re-run them if still needed."
            ));
            self.s.journal("tool_result_repair", json!({"added": added}));
            self.save()?;
        }
        Ok(added)
    }

    /// Take up an edit of transcript.json made by the model (through bash) or the person (/context).
    pub fn adopt_edits(&mut self, when: &str) {
        match self.s.load_if_edited(&mut self.items) {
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
                self.s.journal("transcript_edit", json!({"when": when, "items_before": before, "items_after": after, "tail": tail}));
                self.ui.edit(before, after);
            }
        }
    }

    pub fn cost_known(&self) -> bool {
        self.s.meta.get("cost_known").and_then(|v| v.as_bool()).unwrap_or(true)
    }

    pub fn status_line(&self) -> String {
        let s = &self.s;
        let cost = if self.cost_known() { format!(" | ${:.2}", s.f("cost_usd")) } else { String::new() };
        let window = self.window().map(|w| format!(" / {}", meter::commas(w))).unwrap_or_default();
        let subs = match s.n("subagents") {
            0 => String::new(),
            n => format!(" | {n} subagent{} (in {} out {})", if n == 1 { "" } else { "s" },
                         meter::commas(s.n("subagent_input_tokens")), meter::commas(s.n("subagent_output_tokens"))),
        };
        format!(
            "[harness] turn {} | context {}{window} tokens | total in {} (cached {}) out {}{cost}{subs} | {:.1} min elapsed",
            s.n("turn"),
            meter::commas(s.n("last_context_tokens")),
            meter::commas(s.n("input_tokens")),
            meter::commas(s.n("cached_tokens")),
            meter::commas(s.n("output_tokens")),
            (crate::session::now() - s.f("t0")) / 60.0
        )
    }

    /// What the interface's footer shows.
    pub fn tui_stats(&self) -> crate::tui::Stats {
        let window = self.window();
        crate::tui::Stats {
            model: self.cfg.model(),
            context: if self.s.n("last_context_tokens") > 0 { self.s.n("last_context_tokens") } else { self.context_tokens() },
            window,
            compact_at: compaction::threshold(window, &compaction::settings(&self.cfg)),
            input: self.s.n("input_tokens"),
            output: self.s.n("output_tokens"),
            cost: self.cost_known().then(|| self.s.f("cost_usd")),
            permissions: crate::permissions::mode(&self.cfg),
            sandbox: self.cfg.str("sandbox").unwrap_or_else(|| "off".into()),
            subagents: self.s.n("subagents"),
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
                let _ = self.s.save_meta();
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
        self.s.meta.remove("compaction_usage");
        self.notes.push(format!("[harness] the person rewound the conversation to before their message “{}”; what came after it is gone.",
                                label.chars().take(80).collect::<String>()));
        self.s.journal("rewind", json!({"to_item": index}));
        self.save()
    }

    pub fn is_subagent(&self) -> bool {
        self.s.meta.get("parent").map(|p| !p.is_null()).unwrap_or(false)
    }

    fn account(&mut self, r: &Reply, latency: f64, purpose: &str, cfg: &Config) {
        let u = &r.usage;
        let c = meter::cost(meter::price_for(cfg), u);
        let s = &mut self.s;
        s.add("model_calls", 1);
        s.add("input_tokens", u.input);
        s.add("cached_tokens", u.cached);
        s.add("cache_write_tokens", u.cache_write);
        s.add("output_tokens", u.output);
        s.add("reasoning_tokens", u.reasoning);
        match c {
            Some(c) => {
                let total = ((s.f("cost_usd") + c) * 1e6).round() / 1e6;
                s.set("cost_usd", json!(total));
            }
            None => s.set("cost_known", json!(false)),
        }
        if purpose == "turn" {
            s.set("last_context_tokens", json!(u.input));
        }
        let lat = ((s.f("model_latency_s") + latency) * 10.0).round() / 10.0;
        s.set("model_latency_s", json!(lat));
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
            let n = sent.map(|b| self.trace.request(self.s.n("turn"), purpose, &b));
            let trace = &self.trace;
            let outcome = |ok: bool, f: Value| {
                if let Some(n) = n {
                    trace.response(n, ok, f);
                }
            };
            let (reason, wait, err) = match result {
                Ok(r) => {
                    outcome(true, json!({"latency_s": t0.elapsed().as_secs_f64(), "output": r.output,
                        "usage": {"input": r.usage.input, "cached": r.usage.cached, "output": r.usage.output}}));
                    return Ok((r, t0.elapsed().as_secs_f64()));
                }
                Err(SendError::Cancelled) => {
                    outcome(false, json!({"error": "cancelled"}));
                    return Err(Fail::Cancelled);
                }
                Err(SendError::Http { status, body, retry_after }) => {
                    outcome(false, json!({"status": status, "error": body}));
                    let e = ModelError::new(status, body);
                    // A spent quota or a billing limit does not come back by waiting.
                    let quota = status == 429
                        && Regex::new(r"(?i)exceeded your current quota|insufficient_quota|billing|quota exceeded|usage limit").unwrap().is_match(&e.body);
                    let fatal = quota
                        || e.code.as_deref().map(|c| NON_RETRYABLE.contains(&c)).unwrap_or(false)
                        || !(matches!(status, 408 | 409 | 429) || status >= 500);
                    if fatal {
                        return Err(Fail::Model(e));
                    }
                    let base = if status == 429 { 2.0 } else { 0.5 };
                    let wait = retry_after.unwrap_or(base * 2f64.powi(tries as i32)).min(120.0);
                    (format!("HTTP {status}"), wait, e)
                }
                Err(SendError::Stream { code, body }) => {
                    outcome(false, json!({"status": 200, "error": body}));
                    let e = ModelError::new(200, body);
                    let retryable = matches!(code.as_deref(), Some("overloaded_error" | "api_error" | "server_error" | "rate_limit_error" | "rate_limit_exceeded"))
                        || code.is_none();
                    if !retryable || e.overflow() || (self.s.edited_pending && e.rejects_transcript_edit()) {
                        return Err(Fail::Model(e));
                    }
                    (format!("the stream failed ({})", code.unwrap_or_default()), 0.5 * 2f64.powi(tries as i32), e)
                }
                Err(SendError::Interrupted(msg)) => {
                    outcome(false, json!({"error": msg}));
                    (msg.clone(), 0.5 * 2f64.powi(tries as i32), ModelError::new(0, msg))
                }
                Err(SendError::Network(msg)) => {
                    outcome(false, json!({"error": msg}));
                    net_tries += 1;
                    if net_tries > max + 4 {
                        return Err(Fail::Model(ModelError::new(0, msg)));
                    }
                    let wait = (5.0 * 2f64.powi(net_tries.min(4) as i32 - 1)).min(60.0);
                    self.ui.retry(&format!("connection problem: {msg}"), wait, net_tries, max + 4);
                    self.s.journal("retry", json!({"reason": msg, "wait_s": wait, "attempt": net_tries, "layer": "connection"}));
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
            self.s.journal("retry", json!({"reason": reason, "status": err.status, "wait_s": wait, "attempt": tries,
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
        if let Some(b) = self.s.meta.get("compaction_usage") {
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
        let original_sha = self.s.transcript_sha();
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
            cfg.0.insert("max_output_tokens".into(), json!(cap));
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
        if self.s.transcript_sha() != original_sha {
            self.compaction_failed("the transcript changed while summarizing; kept the edit");
            return Ok(false);
        }
        let tag = &crate::session::sha(format!("{}", crate::session::now()).as_bytes())[..8];
        let archive = self.s.out_dir.join(format!("compaction-{:04}-{tag}.json", self.s.n("turn")));
        let _ = crate::session::write_json(&archive, &json!({"items": old}));
        let old_n = self.items.len();
        self.items = replacement;
        self.s.meta.remove("compaction_usage");
        self.s.edited_pending = true;
        let _ = self.save();
        let after = self.context_tokens();
        self.s.journal("compaction", json!({"tokens_before": before, "estimated_tokens_after": after, "old_items": old_n,
            "new_items": self.items.len(), "archive": archive.display().to_string(), "reason": reason}));
        self.ui.info(&format!(
            "compacted: {} -> about {} tokens ({old_n} -> {} items); the full history is in {}",
            meter::commas(before), meter::commas(after), self.items.len(), archive.display()
        ));
        Ok(true)
    }

    fn compaction_failed(&mut self, error: &str) {
        self.s.journal("compaction_failed", json!({"error": error}));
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
        self.s.journal("interrupt", json!({}));
        self.s.set("status", json!("idle"));
        self.cancel.store(false, Ordering::SeqCst);
        self.save()
    }

    /// Run until the model replies without a tool call, or a stop condition. Err only when stopped (Ctrl+C).
    pub fn run_turn(&mut self) -> Result<Outcome, ()> {
        let out = self.run_turn_inner();
        if let Ok(o) = &out {
            let summary: String = o.summary.chars().take(2000).collect();
            hooks::run("post_turn", json!({"status": o.status, "summary": summary, "turn": self.s.n("turn"),
                "session": self.s.dir.display().to_string(), "cost_usd": self.s.f("cost_usd")}), &self.cfg.workdir(), false);
        }
        out
    }

    fn run_turn_inner(&mut self) -> Result<Outcome, ()> {
        let start_turn = self.s.n("turn");
        let mut empty = 0;
        let mut progress = (self.cfg.get("progress_updates").and_then(|v| v.as_bool()) == Some(true)).then(Reminder::new);
        let mut overflow_compacted = false;
        let tools = vec![tool::spec(&self.user)];
        loop {
            let max_turns = self.cfg.u64("max_turns").unwrap_or(u64::MAX);
            if self.s.n("turn") - start_turn >= max_turns {
                return Ok(Outcome { status: "stopped_max_turns", summary: format!("max_turns={max_turns} reached") });
            }
            if let Some(cap) = self.cfg.f64("max_cost_usd") {
                if self.s.f("cost_usd") >= cap {
                    return Ok(Outcome { status: "stopped_max_cost", summary: format!("max_cost_usd={cap} reached") });
                }
            }
            if self.cancelled() {
                return Err(());
            }
            self.adopt_edits("before the call");
            self.flush_notes();
            let mut queued: Vec<String> = std::mem::take(&mut *self.inbox.lock().unwrap());
            // messages written to .state/inbox.jsonl (the person, watching this session from another one)
            if let Ok(text) = std::fs::read_to_string(self.s.state_dir.join("inbox.jsonl")) {
                let seen = self.s.n("inbox_file_lines") as usize;
                let lines: Vec<&str> = text.lines().collect();
                for l in lines.iter().skip(seen) {
                    if let Some(t) = serde_json::from_str::<Value>(l).ok().and_then(|v| v["text"].as_str().map(String::from)) {
                        queued.push(format!("[a message from the person, who is watching this session] {t}"));
                    }
                }
                if lines.len() > seen {
                    self.s.set("inbox_file_lines", json!(lines.len()));
                }
            }
            for text in queued {
                let m = self.provider.user(&text);
                self.items.push(m);
                self.s.journal("user", json!({"text": text, "queued": true}));
                self.ui.delivered(&text);
            }
            self.s.add("turn", 1);
            if !overflow_compacted {
                if let Err(Fail::Cancelled) = self.compact(false) {
                    return Err(());
                }
            }
            if let Some(p) = progress.as_mut() {
                if let Some(n) = p.note() {
                    let sent = p.sent;
                    self.note(n);
                    self.s.journal("progress_reminder", json!({"count": sent}));
                    let _ = self.save();
                }
            }
            self.ui.turn(self.s.n("turn"));
            let checkpoint = (self.items.len(), Self::fingerprint(&self.items));

            let cfg = self.cfg.clone();
            let prompt = self.prompt.clone();
            let (reply, latency) = match self.call(&cfg, &prompt, None, &tools, "turn") {
                Ok(r) => r,
                Err(Fail::Cancelled) => return Err(()),
                Err(Fail::Model(e)) => {
                    if e.overflow() {
                        if !overflow_compacted && matches!(self.compact(true), Ok(true)) {
                            overflow_compacted = true;
                            continue;
                        }
                        return Ok(Outcome { status: "context_full", summary: self.context_full() });
                    }
                    if self.s.edited_pending && e.rejects_transcript_edit() {
                        if let Some(good) = self.s.last_good() {
                            self.items = good;
                            let body: String = e.body.chars().take(1500).collect();
                            self.note(&format!("[harness] the API rejected your edited transcript (HTTP {}); the last accepted transcript was restored. Error: {body}", e.status));
                            self.s.journal("transcript_revert", json!({"error": body}));
                            self.ui.info("the API rejected the edited transcript; restored the last accepted one");
                            self.s.edited_pending = false;
                            let _ = self.save();
                            continue;
                        }
                    }
                    if e.status == 400 && unpaired().is_match(&e.body) && self.repair_tool_pairs().unwrap_or(0) > 0 {
                        continue;
                    }
                    if e.status == 400
                        && Regex::new(r"(?i)reasoning|encrypted|thinking|signature|thought").unwrap().is_match(&e.body)
                        && self.provider.strip_reasoning(&mut self.items) > 0
                    {
                        let body: String = e.body.chars().take(1000).collect();
                        self.note(&format!("[harness] the API rejected earlier reasoning items (HTTP 400), so they were removed from your transcript. Error: {body}"));
                        self.s.journal("reasoning_strip", json!({"error": body}));
                        let _ = self.save();
                        continue;
                    }
                    if e.code.as_deref() == Some("context_length_exceeded") {
                        return Ok(Outcome { status: "context_full", summary: self.context_full() });
                    }
                    return Ok(Outcome { status: "error", summary: e.text() });
                }
            };
            self.s.edited_pending = false;
            self.account(&reply, latency, "turn", &cfg);
            overflow_compacted = false;
            let key = self.request_key();
            let tokens = self.s.n("last_context_tokens");
            self.s.set("compaction_usage", json!({"count": checkpoint.0, "prefix": checkpoint.1, "tokens": tokens, "request": key}));
            if reply.refusal {
                let _ = self.save();
                return Ok(Outcome {
                    status: "stopped_refusal",
                    summary: "the model's safety classifier declined this turn; nothing from that response was kept or run".into(),
                });
            }
            let (new_items, calls, text) = self.provider.digest(&reply, self.cfg.bool("keep_reasoning_items", true));
            if calls.is_empty() && text.trim().is_empty() && reply.incomplete.is_none() {
                empty += 1;
                let _ = self.save();
                if empty >= 3 {
                    return Ok(Outcome {
                        status: "error",
                        summary: "the model returned no assistant text or tool calls in 3 consecutive responses; no final answer was received".into(),
                    });
                }
                self.ui.retry("the model sent an empty reply", 0.2, empty, 2);
                if !self.sleep(0.2) {
                    return Err(());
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
                self.s.journal("assistant", json!({"text": text}));
            }
            for (k, call) in calls.iter().enumerate() {
                if self.cancelled() {
                    return Err(());
                }
                let k = k + 1;
                let (args, mut result) = match serde_json::from_str::<Value>(&call.arguments) {
                    Ok(a) => {
                        let bad = call.invalid.clone().or_else(|| tool::invalid_arguments(&call.name, &a));
                        (a, bad)
                    }
                    Err(e) => (json!({}), Some(format!("{}: arguments are not valid JSON ({e})", call.name))),
                };
                self.s.add("tool_calls", 1);
                self.s.journal("tool_call", json!({"tool": call.name, "args": args.to_string()}));
                if result.is_none() {
                    result = Some(if call.name == "bash" { self.run_bash(&args, k)? } else { format!("unknown tool {}", call.name) });
                }
                let r = self.provider.tool_result(&call.id, result.as_deref().unwrap());
                self.items.push(r);
            }
            self.ingest_subagents();
            self.adopt_edits("mid-turn");
            self.flush_notes();
            if self.cfg.bool("status_line", true) {
                let line = self.status_line();
                self.note(&line);
            }
            let _ = self.save();
            let line = self.status_line();
            self.s.log(&format!("{} | {} tool calls | {} items", &line[10..], calls.len(), self.items.len()));
            self.ui.status(&line[10..]);
            if crate::tui::active() {
                crate::tui::set_stats(self.tui_stats());
            }
            if calls.is_empty() && reply.incomplete.is_none() {
                return Ok(Outcome { status: "done", summary: text });
            }
        }
    }

    fn context_full(&self) -> String {
        let w = self.window().map(|w| format!(" of {}", meter::commas(w))).unwrap_or_default();
        format!(
            "the context no longer fits the model's window{w} tokens (last request: {} tokens before this turn)",
            meter::commas(self.s.n("last_context_tokens"))
        )
    }

    fn run_bash(&mut self, args: &Value, k: usize) -> Result<String, ()> {
        let outfile = self.s.out_dir.join(format!("t{:03}_c{k}.txt", self.s.n("turn")));
        let cmd = args["command"].as_str().unwrap_or("").to_string();
        let workdir = self.cfg.workdir();
        self.ui.tool_start(args["description"].as_str().unwrap_or(""), &cmd);
        let payload = json!({"command": cmd, "cwd": workdir.display().to_string(), "session": self.s.dir.display().to_string()});
        match crate::permissions::check(&self.cfg, &cmd, &workdir, &self.session_allow) {
            crate::permissions::Check::Allowed => {}
            crate::permissions::Check::Denied(why) => {
                self.s.journal("tool_blocked", json!({"reason": why}));
                self.ui.tool_end(1, 0.0, false, &format!("refused: {why}"));
                return Ok(format!("bash: refused: this command {why}; nothing was run"));
            }
            crate::permissions::Check::Ask(why) => {
                let answer = match self.approver.as_mut() {
                    Some(ask) => ask(&cmd, &why),
                    None => crate::permissions::Approval::Deny,
                };
                if self.cancelled() {
                    return Err(());
                }
                match answer {
                    crate::permissions::Approval::Allow => {
                        self.s.journal("approved", json!({"command": cmd, "always": false}));
                    }
                    crate::permissions::Approval::AllowAlways => {
                        let p = crate::permissions::asked_prefix(&self.cfg, &cmd, &workdir);
                        let _ = crate::permissions::remember(&workdir, &p);
                        self.session_allow.push(p.clone());
                        self.s.journal("approved", json!({"command": cmd, "always": p}));
                    }
                    crate::permissions::Approval::Deny => {
                        let interactive = self.approver.is_some();
                        self.s.journal("tool_blocked", json!({"reason": why, "asked": interactive}));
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
            self.s.journal("tool_blocked", json!({"reason": reason}));
            self.ui.tool_end(1, 0.0, false, &format!("blocked by hook: {reason}"));
            return Ok(format!("bash: blocked by hook: {reason}"));
        }
        let r = tool::run_bash(
            args,
            self.cfg.u64("bash_timeout_s").unwrap_or(120),
            &workdir,
            &outfile,
            &self.s.dir,
            self.cfg.u64("tool_output_max_chars").unwrap_or(40000) as usize,
            &self.cancel,
            &crate::sandbox::Sandbox::from_config(&self.cfg, &workdir, &self.s.dir, self.plan_mode),
        );
        match r {
            Ok(o) => {
                self.s.add("bash_calls", 1);
                self.s.journal("tool_result", json!({"tool": "bash", "exit_code": o.exit_code, "killed": o.killed,
                    "duration_s": (o.duration * 10.0).round() / 10.0, "chars": o.chars, "output": outfile.display().to_string()}));
                hooks::run("post_bash", json!({"command": cmd, "exit_code": o.exit_code, "duration_s": o.duration,
                    "session": self.s.dir.display().to_string()}), &workdir, false);
                self.ui.tool_end(o.exit_code, o.duration, o.killed, &o.text);
                Ok(o.text)
            }
            Err(BashError::Cancelled) => Err(()),
            Err(BashError::Usage(msg)) => Ok(msg),
            Err(BashError::Io(e)) => {
                let msg = format!("bash: the tool call failed ({e})");
                self.s.journal("tool_error", json!({"tool": "bash", "error": msg}));
                Ok(msg)
            }
        }
    }

    pub fn finish(&mut self, status: &str, summary: &str) -> Result<()> {
        self.s.set("status", json!(status));
        self.s.set("finish_summary", json!(summary));
        std::fs::write(self.s.log_dir.join("result.md"), format!("# {status}\n\n{summary}\n"))?;
        let short: String = summary.chars().take(2000).collect();
        self.s.journal("finish", json!({"status": status, "summary": short}));
        self.save()?;
        let cost = if self.cost_known() { format!("${:.2}", self.s.f("cost_usd")) } else { "cost unknown".into() };
        self.s.log(&format!("finished: {status} after {} turns, {cost}", self.s.n("turn")));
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
