//! The Loop block: send the transcript, run the tool calls, append the results, repeat until the model replies
//! without a tool call. A port of Freehand's Agent.run_turn / call_model, with compaction, the call trace,
//! progress reminders and the person's hooks.
//!
//! This file holds the `Agent` and its transcript; the rest is one file per job:
//! `turn` (the loop and error recovery), `model` (calls, retries, accounting), `bash` (permission gate and runs),
//! `compact` (compaction driver), `usage` (status line, footer, subagent costs), `outcome` (how a turn ends).

mod bash;
mod compact;
mod model;
mod outcome;
mod turn;
mod usage;

pub use crate::retry::ModelError;
pub use model::{Aside, AsideAnswer};
pub use outcome::{Fail, Interrupted, Outcome, Status};
use turn::PROGRESS_PROMPT;

use crate::compaction;
use crate::config::Config;
use crate::provider::{self, Provider};
use crate::session::{Loaded, Session, Meta};
use crate::trace::Trace;
use crate::ui::Display;
use anyhow::Result;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const NO_RESULT: &str = "[harness] this tool call has no result: the agent process stopped before it returned";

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
    /// Stop the run before a model call once the session's tokens (in + out) reach this (a front end's budget).
    token_limit: Option<u64>,
    /// The main model failed during this message: calls go to `backup_model` until the next one.
    on_backup: bool,
    last_bash_failure: Option<String>,
    /// The judge's verdicts in this session, by exact command: (allowed, reason).
    judged: std::collections::HashMap<String, (bool, String)>,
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
                   session_allow: vec![], inbox: Arc::new(std::sync::Mutex::new(vec![])), plan_mode: false, token_limit: None, on_backup: false,
                   last_bash_failure: None, judged: Default::default() })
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
    /// In plan mode: commands cannot change files.
    pub fn plan_mode(&self) -> bool {
        self.plan_mode
    }
    /// The flag that stops this session's work (Esc, a cancel from the editor).
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }
    /// Stop runs before a model call once the session's input + output tokens reach `limit` (None: no limit). The
    /// run ends as stopped_max_cost, its summary naming the token budget.
    pub fn set_token_limit(&mut self, limit: Option<u64>) {
        self.token_limit = limit;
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
        self.ingest_subagents();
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

    /// A harness note for the model, sent with the next request.
    pub fn queue_note(&mut self, text: &str) {
        self.notes.push(text.to_string());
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
                let t = compaction::without_context(&t).to_string();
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

    // ---- compaction ------------------------------------------------------------------------------------------ //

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

    pub fn finish(&mut self, status: Status, summary: &str) -> Result<()> {
        self.session.set(Meta::Status, json!(status.as_str()));
        self.session.set(Meta::FinishSummary, json!(summary));
        std::fs::write(self.session.log_dir.join("result.md"), format!("# {status}\n\n{summary}\n"))?;
        let short: String = summary.chars().take(2000).collect();
        self.session.journal("finish", json!({"status": status.as_str(), "summary": short}));
        self.save()?;
        let cost = if self.cost_known() { format!("${:.2}", self.session.f(Meta::CostUsd)) } else { "cost not reported".into() };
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
