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
        // a call the backup model answered is logged as the backup's
        let backup = if self.on_backup { self.backup_cfg(cfg) } else { None };
        let cfg = backup.as_ref().unwrap_or(cfg);
        let u = &r.usage;
        let c = meter::cost(u);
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
        if purpose == "turn" {
            self.check_cache(cfg, u.input, u.cached);
        }
    }

    /// Warn the person when the cache stopped working: `cache_warning` (default on) replies in a row that read
    /// nothing from it. Off for helper agents and for endpoints on this computer (they rarely report caching).
    fn check_cache(&mut self, cfg: &Config, input: u64, cached: u64) {
        let after = match cfg.get("cache_warning") {
            Some(Value::Bool(false)) => 0,
            Some(v) => v.as_u64().unwrap_or(4),
            None => 4,
        };
        let base = cfg.str("api_base").unwrap_or_default();
        let local = ["localhost", "127.0.0.1", "[::1]", "0.0.0.0"].iter().any(|h| base.contains(h));
        if after == 0 || local || self.session.flag(Meta::Subagent, false) {
            return;
        }
        let (misses, warn) = meter::cache_check(self.session.n(Meta::CacheMisses), self.session.n(Meta::Turn), input, cached, after);
        self.session.set(Meta::CacheMisses, json!(misses));
        if warn {
            self.ui.caution(&format!(
                "⚠ cache: no cached tokens read in the last {after} replies — each one pays full price for the whole context. \
Check your provider's prompt caching. (\"cache_warning\": false in ~/.flash/config.json, or /config, turns this off)"
            ));
            self.session.journal("cache_warning", json!({"misses": misses, "input_tokens": input}));
        }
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

    /// `cfg` with `backup_model` in place of the model, when one is set and differs.
    fn backup_cfg(&self, cfg: &Config) -> Option<Config> {
        let b = cfg.str("backup_model").or_else(|| self.cfg.str("backup_model")).filter(|b| !b.is_empty() && *b != cfg.model())?;
        let mut c = cfg.clone();
        c.set("model", json!(b));
        Some(c)
    }

    /// One model call with retries. `items` None means the session's transcript. When the main model fails in a way
    /// another model may not (down, overloaded, rate-limited, unknown), the call goes to `backup_model`, and so do the
    /// rest of this message's calls.
    pub(super) fn call(&mut self, cfg: &Config, prompt: &str, items: Option<&[Value]>, tools: &[Value], purpose: &str) -> Result<(Reply, f64), Fail> {
        if self.on_backup {
            if let Some(b) = self.backup_cfg(cfg) {
                return self.call_once(&b, prompt, items, tools, purpose);
            }
        }
        match self.call_once(cfg, prompt, items, tools, purpose) {
            Err(Fail::Model(e)) if backup_helps(&e) => {
                let Some(b) = self.backup_cfg(cfg) else { return Err(Fail::Model(e)) };
                let why: String = e.text().lines().next().unwrap_or("").chars().take(120).collect();
                self.ui.info(&format!("{} failed ({why}); using the backup model {} for the rest of this message", cfg.model(), b.model()));
                self.session.journal("backup_model", json!({"from": cfg.model(), "to": b.model(), "status": e.status, "error": why}));
                self.on_backup = true;
                let r = self.call_once(&b, prompt, items, tools, purpose);
                if r.is_err() {
                    self.on_backup = false;
                }
                r
            }
            r => r,
        }
    }

    pub(super) fn call_once(&mut self, cfg: &Config, prompt: &str, items: Option<&[Value]>, tools: &[Value], purpose: &str) -> Result<(Reply, f64), Fail> {
        let max = cfg.u64("max_retries").unwrap_or(6) as u32;
        let key = provider::key_env(cfg, self.provider.as_ref()).and_then(|e| provider::key_value(&e));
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
        let note = format!("{SIDE_NOTE}\n\n{question}");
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

impl Agent {
    /// One short request outside the conversation to the chore model (else the main one), as the judge makes:
    /// /issue drafts its report with it. Counted in the session's usage under `purpose`.
    pub fn chore_text(&mut self, system: &str, text: &str, purpose: &str) -> Result<String, String> {
        let mut cfg = crate::judge::judge_cfg(&self.cfg);
        cfg.set("max_output_tokens", serde_json::json!(1500));
        let items = vec![self.provider.user(text)];
        match self.call_once(&cfg, system, Some(&items), &[], purpose) {
            Ok((r, lat)) => {
                self.account(&r, lat, purpose, &cfg);
                let (_, _, answer) = self.provider.digest(&r, false);
                let _ = self.session.save_meta();
                Ok(answer)
            }
            Err(Fail::Cancelled) => Err("stopped".into()),
            Err(Fail::Model(e)) => Err(e.text()),
        }
    }
}

/// Failures a different model may not have: no answer, timeouts, overload, rate limits, server errors, an unknown
/// model, an error inside the stream. Not: a bad key or a request the service rejects as such (those would fail
/// the backup too, or are repaired by the turn).
fn backup_helps(e: &crate::retry::ModelError) -> bool {
    matches!(e.status, 0 | 200 | 404 | 408 | 409 | 429) || e.status >= 500
}

const SIDE_NOTE: &str = "[harness] A side question from the person. Answer it briefly from what you know so far, in plain \
text, without calling any tool; it is not part of the task and is not kept in the conversation.";

/// Everything a side question needs, copied out of the agent so it can be answered on another thread while a turn
/// runs (the turn holds the agent). The conversation is read from the session's transcript.json at question time.
#[derive(Clone)]
pub struct Aside {
    cfg: Config,
    prompt: String,
    user: String,
    transcript: std::path::PathBuf,
    fallback: Vec<Value>,
}

/// A side answer: its text, and the reply and latency for the session's accounting.
pub struct AsideAnswer {
    pub text: String,
    pub reply: Reply,
    pub latency: f64,
}

impl Aside {
    /// Ask one side question with its own provider, a few retries, and no streaming.
    pub fn ask(&self, question: &str) -> Result<AsideAnswer, String> {
        let mut p = provider::get(&self.cfg.str("provider").unwrap_or_else(|| "anthropic".into())).map_err(|e| e.to_string())?;
        let mut items = std::fs::read(&self.transcript).ok()
            .and_then(|raw| serde_json::from_slice::<Value>(&raw).ok())
            .and_then(|v| v.get("items").and_then(|i| i.as_array()).cloned())
            .unwrap_or_else(|| self.fallback.clone());
        // a reply saved mid-round may end in tool calls whose results are not in yet
        p.pair_calls(&mut items, "[harness] still running");
        p.add_note(&mut items, &self.cfg.model(), &format!("{SIDE_NOTE}\n\n{question}"));
        let tools = vec![tool::spec(&self.user)];
        let key = provider::key_env(&self.cfg, p.as_ref()).and_then(|e| provider::key_value(&e));
        let cancel = std::sync::atomic::AtomicBool::new(false);
        let mut tries = 0u32;
        loop {
            let t0 = Instant::now();
            let mut on_text = |_: bool, _: &str| {};
            let mut req = Request { cfg: &self.cfg, prompt: &self.prompt, items: &items, tools: &tools, key: key.as_deref(),
                                    cancel: &cancel, on_text: &mut on_text, sent: None };
            let err = match p.send(&mut req) {
                Ok(reply) => {
                    let (_, _, text) = p.digest(&reply, false);
                    return Ok(AsideAnswer { text, reply, latency: t0.elapsed().as_secs_f64() });
                }
                Err(e) => e,
            };
            let wait = match retry::decide(err, tries, false) {
                Decision::Retry { wait_s, .. } => wait_s,
                Decision::Reconnect(_) => retry::reconnect_wait(tries + 1),
                Decision::GiveUp(e) => return Err(e.text()),
                Decision::Cancelled => return Err("stopped".into()),
            };
            tries += 1;
            if tries > 3 {
                return Err("the side question failed after 3 retries".into());
            }
            std::thread::sleep(Duration::from_secs_f64(wait.min(10.0)));
        }
    }
}

impl Agent {
    /// What a side question asked during a turn needs (see `Aside`).
    pub fn aside(&self) -> Aside {
        Aside { cfg: self.cfg.clone(), prompt: self.prompt.clone(), user: self.user.clone(),
                transcript: self.session.transcript_path(), fallback: self.items.clone() }
    }

    /// Count a side answer given while a turn ran in the session's tokens and cost.
    pub fn record_aside(&mut self, a: &AsideAnswer) {
        let cfg = self.cfg.clone();
        self.account(&a.reply, a.latency, "side", &cfg);
        let _ = self.session.save_meta();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A side question reads the saved transcript, closes a tool call still running, and gets its own answer.
    #[test]
    fn aside_answers_from_the_saved_transcript() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", server.server_addr().to_ip().unwrap());
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Value::Null));
        let keep = seen.clone();
        std::thread::spawn(move || {
            let mut req = server.recv().unwrap();
            let mut body = String::new();
            let _ = req.as_reader().read_to_string(&mut body);
            *keep.lock().unwrap() = serde_json::from_str(&body).unwrap();
            let sse = [
                json!({"model": "mock", "choices": [{"delta": {"content": "It is fixing the parser."}}]}),
                json!({"choices": [{"delta": {}, "finish_reason": "stop"}], "usage": {"prompt_tokens": 50, "completion_tokens": 6}}),
            ].iter().map(|c| format!("data: {c}\n\n")).collect::<String>() + "data: [DONE]\n\n";
            let _ = req.respond(tiny_http::Response::from_string(sse)
                .with_header("Content-Type: text/event-stream".parse::<tiny_http::Header>().unwrap()));
        });
        let dir = std::env::temp_dir().join(format!("flash-aside-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let transcript = dir.join("transcript.json");
        std::fs::write(&transcript, json!({"items": [
            {"role": "user", "content": "fix the parser"},
            {"role": "assistant", "content": null, "tool_calls": [{"id": "call_1", "type": "function",
                "function": {"name": "bash", "arguments": "{\"command\":\"cargo test\",\"description\":\"run tests\"}"}}]},
        ]}).to_string()).unwrap();
        let mut cfg = Config::default();
        cfg.set("provider", json!("openai-chat"));
        cfg.set("api_base", json!(base));
        cfg.set("api_key_env", json!("FLASH_ASIDE_TEST_KEY"));
        cfg.set("model", json!("mock"));
        std::env::set_var("FLASH_ASIDE_TEST_KEY", "k");
        let aside = Aside { cfg, prompt: "prompt".into(), user: "me".into(), transcript, fallback: vec![] };

        let a = aside.ask("what is it doing?").unwrap();
        assert_eq!(a.text, "It is fixing the parser.");
        assert_eq!(a.reply.usage.output, 6);
        let body = seen.lock().unwrap().clone();
        let msgs = body["messages"].as_array().unwrap();
        assert!(msgs.iter().any(|m| m["role"] == "tool" && m["tool_call_id"] == "call_1"), "open call closed");
        let last = msgs.last().unwrap().to_string();
        assert!(last.contains("what is it doing?") && last.contains("side question"), "{last}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
