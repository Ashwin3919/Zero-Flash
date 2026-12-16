//! What a session has used so far: the status line the model sees, the interface footer, and the tokens and
//! cost reported by subagents.

use super::Agent;
use crate::compaction;
use crate::meter;
use crate::session::Meta;
use serde_json::{json, Value};

impl Agent {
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

    /// The service reported the cost of every call so far (and there was at least one): only then is a cost shown.
    pub fn cost_known(&self) -> bool {
        self.session.flag(Meta::CostKnown, true) && (self.session.n(Meta::ModelCalls) > 0 || self.session.n(Meta::Subagents) > 0)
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

    /// The session's numbers now: what `Event::Usage` carries and the interface's footer shows.
    pub fn stats(&self) -> crate::ui::Stats {
        let window = self.window();
        crate::ui::Stats {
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
}
