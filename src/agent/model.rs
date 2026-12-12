//! Model calls: one request with retries (the policy is `retry::decide`), token and cost accounting, and
//! side questions that leave the transcript as it is.

use super::{Agent, Fail};
use crate::config::Config;
use crate::meter;
use crate::provider::{self, Reply, Request};
use crate::retry::{self, Decision, ModelError};
use crate::session::Meta;
use crate::tool;
use anyhow::Result;
use serde_json::{json, Value};
use std::time::{Duration, Instant};

impl Agent {
    pub(super) fn account(&mut self, r: &Reply, latency: f64, purpose: &str, cfg: &Config) {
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

    pub(super) fn sleep(&self, secs: f64) -> bool {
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
    pub(super) fn call(&mut self, cfg: &Config, prompt: &str, items: Option<&[Value]>, tools: &[Value], purpose: &str) -> Result<(Reply, f64), Fail> {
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
}
