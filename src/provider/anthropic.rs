//! Claude through the Messages API, streamed over raw HTTP. The transcript is the `messages` list; assistant
//! turns are kept exactly as returned (thinking blocks and signatures included), as in Freehand.

use super::{post_stream, read_sse, Call, Provider, Reply, Request, SendError, Usage};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

const MAX_TOKENS: u64 = 128_000;
const CACHE_BREAKPOINTS: usize = 4;
const SYSTEM_MESSAGES: &[&str] = &[
    "claude-opus-5-5", "claude-opus-5", "claude-opus-4-8", "claude-sonnet-5-5", "claude-haiku-5-5",
    "claude-fable-5-2", "claude-fable-5-1", "claude-fable-5", "claude-mythos",
];
const NO_ADAPTIVE_THINKING: &[&str] = &[
    "claude-haiku-4-5", "claude-sonnet-4-5", "claude-opus-4-5", "claude-opus-4-1", "claude-opus-4-0",
    "claude-sonnet-4-0", "claude-3",
];

#[derive(Default)]
pub struct Anthropic {
    /// Message counts where the last three requests ended: prompt-cache breakpoints survive edits near the end.
    request_ends: Vec<usize>,
}

fn claude_name(model: &str) -> &str {
    model.find("claude-").map(|i| &model[i..]).unwrap_or(model)
}

/// The output limit sent when `max_output_tokens` is unset. Also used for Claude models reached through an
/// OpenAI-compatible gateway, whose own default (often 4,096) cuts long tool calls short.
pub fn default_max_tokens(model: &str) -> u64 {
    if NO_ADAPTIVE_THINKING.iter().any(|p| claude_name(model).starts_with(p)) { 64_000 } else { MAX_TOKENS }
}

pub fn takes_system(model: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let name = claude_name(model).to_lowercase();
    SYSTEM_MESSAGES.iter().any(|p| name.starts_with(p))
        || RE.get_or_init(|| Regex::new(r"^claude-(?:opus|sonnet|haiku|fable)-(?:[6-9]|\d{2,})").unwrap()).is_match(&name)
}

fn blocks(m: &Value) -> Option<&Vec<Value>> {
    m.get("content").and_then(|c| c.as_array())
}
fn role(m: &Value) -> &str {
    m.get("role").and_then(|r| r.as_str()).unwrap_or("")
}
fn kind(b: &Value) -> &str {
    b.get("type").and_then(|t| t.as_str()).unwrap_or("")
}

/// Image blocks that name a local file ({"type": "image", "path": ...}, how the model views an image) are read
/// only on the wire, so a bad path never poisons the transcript.
fn materialize(messages: Vec<Value>, workdir: &std::path::Path, max: u64) -> Vec<Value> {
    fn fix(b: &Value, workdir: &std::path::Path, max: u64) -> Value {
        match kind(b) {
            "image" if b.get("source").map(|s| s.is_object()).unwrap_or(false) => b.clone(),
            "image" => {
                let cache = b.get("cache_control").cloned();
                let mut out = match b.get("path").and_then(|p| p.as_str()) {
                    Some(p) => match super::load_image(p, workdir, max) {
                        Ok((mime, data)) => json!({"type": "image", "source": {"type": "base64", "media_type": mime, "data": data}}),
                        Err(e) => json!({"type": "text", "text": format!("[harness] image not sent: {e}")}),
                    },
                    None => json!({"type": "text", "text": "[harness] image not sent: missing source and no local image path."}),
                };
                if let Some(c) = cache {
                    out["cache_control"] = c;
                }
                out
            }
            "tool_result" if b.get("content").map(|c| c.is_array()).unwrap_or(false) => {
                let mut o = b.clone();
                o["content"] = Value::Array(b["content"].as_array().unwrap().iter().map(|x| fix(x, workdir, max)).collect());
                o
            }
            _ => b.clone(),
        }
    }
    messages
        .into_iter()
        .map(|mut m| {
            if let Some(c) = m.get("content").and_then(|c| c.as_array()) {
                let fixed: Vec<Value> = c.iter().map(|b| fix(b, workdir, max)).collect();
                m["content"] = Value::Array(fixed);
            }
            m
        })
        .collect()
}

impl Anthropic {
    /// Drop what the API rejects (unsigned thinking, empty text, empty messages); the transcript keeps everything.
    fn sendable(items: &[Value]) -> Vec<Value> {
        let ok = |b: &Value| match kind(b) {
            "thinking" => b.get("signature").and_then(|s| s.as_str()).map(|s| !s.is_empty()).unwrap_or(false),
            "redacted_thinking" => b.get("data").and_then(|s| s.as_str()).map(|s| !s.is_empty()).unwrap_or(false),
            "text" => b.get("text").and_then(|s| s.as_str()).map(|s| !s.is_empty()).unwrap_or(false),
            _ => true,
        };
        let mut out = Vec::new();
        for m in items {
            match m.get("content") {
                Some(Value::Array(c)) => {
                    let kept: Vec<Value> = c.iter().filter(|b| !b.is_object() || ok(b)).cloned().collect();
                    if kept.is_empty() {
                        continue;
                    }
                    let mut m = m.clone();
                    m["content"] = Value::Array(kept);
                    out.push(m);
                }
                Some(Value::String(s)) if !s.is_empty() => out.push(m.clone()),
                _ => continue,
            }
        }
        out
    }

    /// Consecutive user messages made only of tool results go out as one.
    fn joined_results(messages: Vec<Value>) -> Vec<Value> {
        let results = |m: &Value| {
            role(m) == "user" && blocks(m).map(|c| !c.is_empty() && c.iter().all(|b| kind(b) == "tool_result")).unwrap_or(false)
        };
        let mut out: Vec<Value> = Vec::new();
        for m in messages {
            if let Some(last) = out.last_mut() {
                if results(&m) && results(last) {
                    let extra = blocks(&m).cloned().unwrap_or_default();
                    last["content"].as_array_mut().unwrap().extend(extra);
                    continue;
                }
            }
            out.push(m);
        }
        out
    }

    fn cache_points(ends: &[usize], messages: &[Value]) -> Vec<usize> {
        let cacheable = |m: &Value| {
            let r = role(m);
            let Some(c) = blocks(m) else { return false };
            if !(r == "user" || r == "assistant") || c.is_empty() {
                return false;
            }
            let last = c.last().unwrap();
            last.is_object()
                && !matches!(kind(last), "thinking" | "redacted_thinking")
                && !(kind(last) == "text" && last.get("text").and_then(|t| t.as_str()).unwrap_or("").is_empty())
                && last.get("cache_control").is_none()
        };
        let used = messages
            .iter()
            .filter_map(blocks)
            .flatten()
            .filter(|b| b.get("cache_control").is_some())
            .count();
        let mut uniq: Vec<usize> = ends.iter().copied().collect::<HashSet<_>>().into_iter().collect();
        uniq.sort_unstable_by(|a, b| b.cmp(a));
        let mut points: Vec<usize> = Vec::new();
        for end in uniq {
            if points.len() + used + 1 >= CACHE_BREAKPOINTS {
                break;
            }
            if messages.len() < 2 || end == 0 {
                continue;
            }
            let mut i = (end - 1).min(messages.len() - 2) as isize;
            while i >= 0 && !cacheable(&messages[i as usize]) {
                i -= 1;
            }
            if i >= 0 && !points.contains(&(i as usize)) {
                points.push(i as usize);
            }
        }
        points.sort_unstable();
        points
    }

    fn params(&self, req: &Request) -> Value {
        let cfg = req.cfg;
        let model = cfg.model();
        let old = NO_ADAPTIVE_THINKING.iter().any(|p| claude_name(&model).starts_with(p));
        let max_tokens = cfg.u64("max_output_tokens").unwrap_or_else(|| default_max_tokens(&model));
        let messages = Self::joined_results(Self::sendable(req.items));
        let max_img = cfg.u64("image_max_bytes").unwrap_or(4_000_000);
        let messages = materialize(messages, &cfg.workdir(), max_img);
        let system = takes_system(&model);
        // A system message goes as one only before an assistant message or at the end; otherwise as user text.
        let n = messages.len();
        let next_roles: Vec<String> = messages.iter().map(|m| role(m).to_string()).collect();
        let messages: Vec<Value> = messages
            .into_iter()
            .enumerate()
            .map(|(i, mut m)| {
                if role(&m) == "system" && !(system && (i + 1 == n || next_roles[i + 1] == "assistant")) {
                    m["role"] = json!("user");
                }
                m
            })
            .collect();
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| json!({"name": t["name"], "description": t["description"], "input_schema": t["parameters"],
                            "eager_input_streaming": true}))
            .collect();
        let mut p = json!({
            "model": model, "max_tokens": max_tokens, "system": req.prompt, "messages": messages,
            "tools": tools, "cache_control": {"type": "ephemeral"}, "stream": true,
        });
        if req.tools.is_empty() {
            p.as_object_mut().unwrap().remove("tools");
        }
        let effort = cfg.str("reasoning_effort").unwrap_or_else(|| "medium".into());
        if !old && (effort == "none" || effort == "off") {
            p["thinking"] = json!({"type": "disabled"});
        } else if !old {
            p["thinking"] = json!({"type": "adaptive"});
            p["output_config"] = json!({"effort": effort});
        }
        if !cfg.bool("parallel_tool_calls", true) {
            p["tool_choice"] = json!({"type": "auto", "disable_parallel_tool_use": true});
        }
        if let Some(Value::Object(extra)) = cfg.get("request_extra") {
            for (k, v) in extra {
                p[k] = v.clone();
            }
        }
        p
    }
}

impl Provider for Anthropic {
    fn name(&self) -> &'static str {
        "anthropic"
    }
    fn default_api_base(&self) -> &'static str {
        "https://api.anthropic.com"
    }
    fn default_key_env(&self) -> &'static str {
        "ANTHROPIC_API_KEY"
    }
    fn image_part(&self) -> &'static str {
        "an image block"
    }

    fn user(&self, text: &str) -> Value {
        json!({"role": "user", "content": [{"type": "text", "text": text}]})
    }

    fn user_with_images(&self, text: &str, images: &[(String, String)]) -> Value {
        let mut content = vec![json!({"type": "text", "text": text})];
        for (mime, data) in images {
            content.push(json!({"type": "image", "source": {"type": "base64", "media_type": mime, "data": data}}));
        }
        json!({"role": "user", "content": content})
    }

    fn add_note(&self, items: &mut Vec<Value>, model: &str, text: &str) {
        let system = takes_system(model);
        if let Some(last) = items.last_mut() {
            if system && role(last) == "system" {
                if let Some(s) = last.get("content").and_then(|c| c.as_str()) {
                    let joined = format!("{s}\n{text}");
                    last["content"] = json!(joined);
                    return;
                }
            }
            if system && role(last) == "user" {
                items.push(json!({"role": "system", "content": text}));
                return;
            }
        }
        items.push(json!({"role": "user", "content": [{"type": "text", "text": text}]}));
    }

    fn tool_result(&self, call_id: &str, output: &str) -> Value {
        json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": call_id, "content": output}]})
    }

    fn open_calls(&self, items: &[Value]) -> Vec<String> {
        let answered: HashSet<&str> = items
            .iter()
            .filter(|i| role(i) == "user")
            .filter_map(blocks)
            .flatten()
            .filter(|b| kind(b) == "tool_result")
            .filter_map(|b| b.get("tool_use_id").and_then(|x| x.as_str()))
            .collect();
        items
            .iter()
            .filter(|i| role(i) == "assistant")
            .filter_map(blocks)
            .flatten()
            .filter(|b| kind(b) == "tool_use")
            .filter_map(|b| b.get("id").and_then(|x| x.as_str()))
            .filter(|id| !answered.contains(id))
            .map(String::from)
            .collect()
    }

    fn pair_calls(&self, items: &mut Vec<Value>, text: &str) -> usize {
        let missing: HashSet<String> = self.open_calls(items).into_iter().collect();
        let mut added = 0;
        let mut i = 0;
        while i < items.len() {
            let ids: Vec<String> = if role(&items[i]) == "assistant" {
                blocks(&items[i])
                    .map(|c| c.iter().filter(|b| kind(b) == "tool_use").filter_map(|b| b["id"].as_str().map(String::from)).collect())
                    .unwrap_or_default()
            } else {
                vec![]
            };
            let new: Vec<Value> = ids
                .iter()
                .filter(|t| missing.contains(*t))
                .map(|t| json!({"type": "tool_result", "tool_use_id": t, "content": text, "is_error": true}))
                .collect();
            if !new.is_empty() {
                added += new.len();
                items.insert(i + 1, json!({"role": "user", "content": new}));
                i += 1;
            }
            i += 1;
        }
        added
    }

    fn strip_reasoning(&self, items: &mut [Value]) -> usize {
        let mut removed = 0;
        for it in items.iter_mut().filter(|i| role(i) == "assistant") {
            if let Some(c) = it.get_mut("content").and_then(|c| c.as_array_mut()) {
                let before = c.len();
                c.retain(|b| !matches!(kind(b), "thinking" | "redacted_thinking"));
                removed += before - c.len();
            }
        }
        removed
    }

    fn digest(&self, reply: &Reply, keep_reasoning: bool) -> (Vec<Value>, Vec<Call>, String) {
        let blocks: Vec<Value> = reply
            .output
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|b| keep_reasoning || !matches!(kind(b), "thinking" | "redacted_thinking"))
            .map(|b| match b {
                Value::Object(m) => Value::Object(m.into_iter().filter(|(_, v)| !v.is_null()).collect()),
                other => other,
            })
            .collect();
        let text: String = blocks.iter().filter(|b| kind(b) == "text").filter_map(|b| b["text"].as_str()).collect();
        let cut = reply.incomplete.is_some() || reply.refusal;
        let calls = blocks
            .iter()
            .filter(|b| kind(b) == "tool_use")
            .map(|b| Call {
                id: b["id"].as_str().unwrap_or("").to_string(),
                name: b["name"].as_str().unwrap_or("").to_string(),
                arguments: b.get("input").map(|i| i.to_string()).unwrap_or_else(|| "{}".into()),
                invalid: cut.then(|| "the response was cut off before this call was complete; it was not run".into()),
            })
            .collect();
        let items = if blocks.is_empty() { vec![] } else { vec![json!({"role": "assistant", "content": blocks})] };
        (items, calls, text)
    }

    fn send(&mut self, req: &mut Request) -> Result<Reply, SendError> {
        let Some(key) = req.key else {
            let env = super::key_env(req.cfg, self).unwrap_or_else(|| "api_key_env".into());
            return Err(SendError::Http {
                status: 401,
                body: json!({"error": {"type": "authentication_error", "message": format!("set {env}")}}).to_string(),
                retry_after: None,
            });
        };
        let mut params = self.params(req);
        let n_messages = params["messages"].as_array().map(|a| a.len()).unwrap_or(0);
        let points = Self::cache_points(&self.request_ends, params["messages"].as_array().unwrap());
        for i in points {
            if let Some(last) = params["messages"][i]["content"].as_array_mut().and_then(|c| c.last_mut()) {
                last["cache_control"] = json!({"type": "ephemeral"});
            }
        }
        let url = format!("{}/v1/messages", super::api_base(req.cfg, self).trim_end_matches('/'));
        let headers = [
            ("content-type", "application/json".to_string()),
            ("accept", "text/event-stream".to_string()),
            ("anthropic-version", "2023-06-01".to_string()),
            ("x-api-key", key.to_string()),
            ("user-agent", format!("flash/{}", env!("CARGO_PKG_VERSION"))),
        ];
        let stream = post_stream(req.cfg, &url, &headers, &params);
        req.sent = Some(params); // for the trace: moved, not copied
        let stream = stream?;

        let mut reply = Assembly::default();
        let on_text = &mut req.on_text;
        read_sse(stream, req.cancel, |event, data| {
            let Ok(ev) = serde_json::from_str::<Value>(data) else { return Ok(true) };
            reply.event(event, &ev, on_text)
        })?;
        let reply = reply.finish()?;
        self.request_ends.push(n_messages);
        if self.request_ends.len() > 3 {
            self.request_ends.remove(0);
        }
        Ok(reply)
    }
}

/// A Messages API reply put together from its stream events.
#[derive(Default)]
struct Assembly {
    content: BTreeMap<usize, Value>,
    /// Tool inputs arrive as JSON text in pieces; parsed when the block stops.
    partial: BTreeMap<usize, String>,
    usage: Map<String, Value>,
    model: Option<String>,
    stop: Option<String>,
}

impl Assembly {
    /// Take one event. Ok(false): the message is complete.
    fn event(&mut self, name: Option<&str>, ev: &Value, on_text: &mut dyn FnMut(bool, &str)) -> Result<bool, SendError> {
        let index = || ev["index"].as_u64().unwrap_or(0) as usize;
        match ev.get("type").and_then(|t| t.as_str()).or(name).unwrap_or("") {
            "message_start" => {
                self.model = ev["message"]["model"].as_str().map(String::from);
                if let Some(Value::Object(u)) = ev["message"].get("usage") {
                    self.usage.extend(u.clone());
                }
            }
            "content_block_start" => {
                self.content.insert(index(), ev["content_block"].clone());
            }
            "content_block_delta" => self.delta(index(), &ev["delta"], on_text),
            "content_block_stop" => {
                let i = index();
                if let (Some(b), Some(js)) = (self.content.get_mut(&i), self.partial.remove(&i)) {
                    // A cut-off input stays as text: the call is then reported invalid instead of run.
                    b["input"] = if js.trim().is_empty() { json!({}) } else { serde_json::from_str(&js).unwrap_or(Value::String(js)) };
                }
            }
            "message_delta" => {
                if let Some(s) = ev["delta"]["stop_reason"].as_str() {
                    self.stop = Some(s.to_string());
                }
                if let Some(Value::Object(u)) = ev.get("usage") {
                    self.usage.extend(u.iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.clone(), v.clone())));
                }
            }
            "message_stop" => return Ok(false),
            "error" => {
                let err = ev.get("error").cloned().unwrap_or(ev.clone());
                let code = err.get("type").and_then(|c| c.as_str()).map(String::from);
                return Err(SendError::Stream { code, body: json!({"error": err}).to_string() });
            }
            _ => {}
        }
        Ok(true)
    }

    fn delta(&mut self, i: usize, d: &Value, on_text: &mut dyn FnMut(bool, &str)) {
        let Some(b) = self.content.get_mut(&i) else { return };
        let mut append = |field: &str, piece: &str| {
            let cur = b.get(field).and_then(|x| x.as_str()).unwrap_or("").to_string();
            b[field] = json!(cur + piece);
        };
        let text = |k: &str| d[k].as_str().unwrap_or("");
        match d["type"].as_str().unwrap_or("") {
            "text_delta" => {
                append("text", text("text"));
                on_text(false, text("text"));
            }
            "thinking_delta" => {
                append("thinking", text("thinking"));
                on_text(true, text("thinking"));
            }
            "signature_delta" => append("signature", text("signature")),
            "input_json_delta" => self.partial.entry(i).or_default().push_str(text("partial_json")),
            "citations_delta" => {
                if let Some(c) = d.get("citation") {
                    let mut list = b.get("citations").and_then(|x| x.as_array()).cloned().unwrap_or_default();
                    list.push(c.clone());
                    b["citations"] = Value::Array(list);
                }
            }
            _ => {}
        }
    }

    fn finish(self) -> Result<Reply, SendError> {
        let Some(stop) = self.stop else {
            return Err(SendError::Interrupted("the stream ended before message_stop (no stop_reason)".into()));
        };
        let g = |k: &str| self.usage.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
        let (read, written) = (g("cache_read_input_tokens"), g("cache_creation_input_tokens"));
        let incomplete = matches!(stop.as_str(), "max_tokens" | "model_context_window_exceeded").then(|| json!({"reason": stop}));
        Ok(Reply {
            usage: Usage {
                input: g("input_tokens") + read + written,
                cached: read,
                cache_write: written,
                output: g("output_tokens"),
                reasoning: 0,
                cost_usd: None,
            },
            output: Value::Array(self.content.into_values().collect()),
            model: self.model,
            incomplete,
            refusal: stop == "refusal",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notes_and_pairs() {
        let p = Anthropic::default();
        let mut items = vec![p.user("task")];
        p.add_note(&mut items, "claude-opus-5-5", "a");
        p.add_note(&mut items, "claude-opus-5-5", "b");
        assert_eq!(items.len(), 2);
        assert_eq!(items[1], json!({"role": "system", "content": "a\nb"}));
        let mut items = vec![p.user("task")];
        p.add_note(&mut items, "claude-sonnet-4-5", "a");
        assert_eq!(items[1]["role"], "user");

        let mut items = vec![
            p.user("t"),
            json!({"role": "assistant", "content": [{"type": "tool_use", "id": "x", "name": "bash", "input": {}},
                                                    {"type": "tool_use", "id": "y", "name": "bash", "input": {}}]}),
            p.tool_result("x", "ok"),
        ];
        assert_eq!(p.open_calls(&items), vec!["y"]);
        assert_eq!(p.pair_calls(&mut items, "gone"), 1);
        assert!(p.open_calls(&items).is_empty());
        assert_eq!(items[2]["content"][0]["tool_use_id"], "y");
    }

    #[test]
    fn wire_joins_results_and_drops_empty() {
        let msgs = vec![
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "a", "content": "1"}]}),
            json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": "b", "content": "2"}]}),
            json!({"role": "assistant", "content": [{"type": "thinking", "thinking": "x"}]}),
        ];
        let out = Anthropic::joined_results(Anthropic::sendable(&msgs));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn assembles_a_streamed_reply() {
        let events = [
            json!({"type": "message_start", "message": {"model": "m", "usage": {"input_tokens": 10, "cache_read_input_tokens": 90}}}),
            json!({"type": "content_block_start", "index": 0, "content_block": {"type": "text", "text": ""}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "hel"}}),
            json!({"type": "content_block_delta", "index": 0, "delta": {"type": "text_delta", "text": "lo"}}),
            json!({"type": "content_block_start", "index": 1, "content_block": {"type": "tool_use", "id": "t1", "name": "bash", "input": {}}}),
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "{\"command\": "}}),
            json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "\"ls\"}"}}),
            json!({"type": "content_block_stop", "index": 1}),
            json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 7}}),
        ];
        let mut a = Assembly::default();
        let mut streamed = String::new();
        for ev in &events {
            assert!(a.event(None, ev, &mut |_, t| streamed.push_str(t)).unwrap());
        }
        assert!(!a.event(None, &json!({"type": "message_stop"}), &mut |_, _| {}).unwrap());
        let r = a.finish().unwrap();
        assert_eq!(streamed, "hello");
        assert_eq!(r.output[0]["text"], json!("hello"));
        assert_eq!(r.output[1]["input"], json!({"command": "ls"}));
        assert_eq!((r.usage.input, r.usage.cached, r.usage.output), (100, 90, 7));
        assert_eq!(r.model.as_deref(), Some("m"));
        assert!(r.incomplete.is_none() && !r.refusal);
    }

    #[test]
    fn a_stream_without_a_stop_reason_is_interrupted() {
        assert!(matches!(Assembly::default().finish(), Err(SendError::Interrupted(_))));
        let mut a = Assembly::default();
        let err = a.event(None, &json!({"type": "error", "error": {"type": "overloaded_error"}}), &mut |_, _| {});
        assert!(matches!(err, Err(SendError::Stream { code: Some(c), .. }) if c == "overloaded_error"));
    }
}
