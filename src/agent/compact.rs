//! Compaction driver: when the context passes the threshold (or on /compact), older messages are replaced by a
//! summary from the chore model. The cut point and prompt are in `crate::compaction`.

use super::{Agent, Fail};
use crate::compaction;
use crate::meter;
use crate::session::Meta;
use crate::tool;
use anyhow::Result;
use serde_json::{json, Value};

impl Agent {
    pub(super) fn fingerprint(items: &[Value]) -> String {
        crate::session::sha_json(items) // the same hash, without a text copy of the conversation
    }

    pub(super) fn request_key(&self) -> String {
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
        let reason = if force { "overflow" } else if opts.enabled || opts.threshold_percent.is_some() { "threshold" } else { "fallback" };
        self.ui.info(&format!("compacting the context ({} tokens, {reason})…", meter::commas(before)));
        let original_sha = self.session.transcript_sha();
        let mut parts = vec![];
        // In one long tool loop there may be only the old summary and more steps of
        // the same task. Update them together instead of summarizing the summary alone.
        let tasks = if prep.history.is_empty() && !prep.previous.is_empty() {
            vec![(prep.prefix, prep.previous, false)]
        } else {
            vec![(prep.history, prep.previous, false), (prep.prefix, String::new(), true)]
        };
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
        // The context block (environment, AGENTS.md, skills) rode in the first message, which is now summarized:
        // put it back, read afresh, in front of the summary, so instructions never depend on the summary keeping them.
        let context = crate::context::block(&self.cfg.workdir(), &self.cfg);
        let mut replacement = vec![self.provider.user(&format!("{context}{}{summary}{}", compaction::PREFIX, compaction::SUFFIX))];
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
        let _ = crate::session::write_json(&archive, &crate::session::Keyed("items", &old));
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
}
