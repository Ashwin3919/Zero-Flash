//! OpenAI-compatible Chat Completions (OpenRouter, DeepSeek, Kimi, Qwen, vLLM, Ollama, gateways, ...). The
//! transcript is the `messages` list without the system message, which comes from prompt.md.

use super::{post_stream, read_sse, Call, Provider, Reply, Request, SendError, Usage};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::sync::OnceLock;

pub struct Chat;

const INTERLEAVED_HOSTS: &[&str] = &[
    "deepseek.com", "moonshot.ai", "moonshot.cn", "kimi.ai", "kimi.com", "bigmodel.cn", "z.ai", "minimax.io",
    "minimax.cn", "minimaxi.com", "aliyuncs.com", "qwencloud.com",
];
const REASONING_KEYS: &[&str] = &["reasoning_content", "reasoning", "reasoning_details"];

fn role(m: &Value) -> &str {
    m.get("role").and_then(|r| r.as_str()).unwrap_or("")
}

fn target(api_base: &str, model: &str) -> (String, String) {
    let host = api_base
        .split("://")
        .nth(1)
        .unwrap_or(api_base)
        .split(['/', ':'])
        .next()
        .unwrap_or("")
        .to_lowercase();
    let raw = model.to_lowercase();
    let slug = raw.rsplit('/').next().unwrap_or("").split('@').next().unwrap_or("").to_string();
    (host, slug)
}

/// (send earlier reasoning back, fill an empty reasoning_content on tool-call turns)
fn sends_reasoning(setting: Option<&Value>, host: &str, slug: &str, items: &[Value]) -> (bool, bool) {
    static INTER: OnceLock<Regex> = OnceLock::new();
    static FILL: OnceLock<Regex> = OnceLock::new();
    let inter_re = INTER.get_or_init(|| {
        Regex::new(r"(?i)^(?:deepseek-(?:reasoner|r\d|v3\.2|v[4-9]|flash)|kimi-k[2-9]|glm-(?:4\.[5-9]|[5-9])|minimax-m[2-9]|qwen[3-9]|qwq)").unwrap()
    });
    let fill_re = FILL.get_or_init(|| Regex::new(r"^(?:deepseek-(?:reasoner|r\d|v[4-9])|kimi-k[2-9]|glm-)").unwrap());
    let interleaved = INTERLEAVED_HOSTS.iter().any(|h| host.ends_with(h))
        || inter_re.is_match(slug)
        || items.iter().any(|i| i.get("reasoning_details").map(|v| !v.is_null()).unwrap_or(false));
    let fill = ["deepseek.com", "moonshot.ai", "moonshot.cn", "kimi.ai", "kimi.com", "bigmodel.cn", "z.ai"]
        .iter()
        .any(|h| host.ends_with(h))
        || fill_re.is_match(slug);
    match setting {
        Some(Value::Bool(true)) => (true, fill),
        Some(Value::Bool(false)) => (false, false),
        Some(Value::String(s)) if matches!(s.as_str(), "on" | "true" | "always") => (true, fill),
        Some(Value::String(s)) if matches!(s.as_str(), "off" | "false" | "never") => (false, false),
        _ => (interleaved || host.contains("openrouter.ai"), fill),
    }
}

/// The effort field for the common services (Freehand's _chat_effort, main cases).
fn effort_fields(effort: Option<String>, host: &str, slug: &str) -> Map<String, Value> {
    let mut out = Map::new();
    let Some(eff) = effort else { return out };
    let off = eff == "none" || eff == "off";
    if host.contains("openrouter.ai") {
        out.insert("reasoning".into(), json!({"effort": if off { "none" } else { &eff }}));
    } else if host.ends_with("deepseek.com") || slug.starts_with("deepseek-reasoner") || slug.starts_with("deepseek-v3.2") || slug.starts_with("deepseek-v4") {
        if off {
            out.insert("thinking".into(), json!({"type": "disabled"}));
        } else {
            out.insert("thinking".into(), json!({"type": "enabled"}));
            if slug.starts_with("deepseek-v4") || slug.starts_with("deepseek-flash") {
                out.insert("reasoning_effort".into(), json!(eff));
            }
        }
    } else if (["o1", "o3", "o4", "gpt-5", "gpt-6", "gemini-2.5", "gemini-3", "gemini-4", "grok-4", "qwen3", "qwen4"]
        .iter()
        .any(|p| slug.starts_with(p))
        || host.contains("generativelanguage.googleapis.com"))
        && !(off && host.contains("generativelanguage.googleapis.com")) {
            out.insert("reasoning_effort".into(), json!(eff));
        }
    out
}

/// Repair content parts on the wire: input_text -> text, an image given by local path or Anthropic source ->
/// image_url. The transcript keeps what was written.
fn normalize_parts(m: &Value, workdir: &std::path::Path, max: u64) -> Value {
    let Some(parts) = m.get("content").and_then(|c| c.as_array()) else { return m.clone() };
    let fixed: Vec<Value> = parts
        .iter()
        .map(|p| {
            let t = p.get("type").and_then(|t| t.as_str()).unwrap_or("");
            match t {
                "input_text" | "output_text" => json!({"type": "text", "text": p.get("text").cloned().unwrap_or(json!(""))}),
                "image_url" if p["image_url"]["url"].is_string() => p.clone(),
                "image_url" | "input_image" | "image" => {
                    let path = p.get("path").and_then(|x| x.as_str());
                    let src = &p["source"];
                    let url = if src["type"] == "base64" {
                        Some(format!("data:{};base64,{}", src["media_type"].as_str().unwrap_or("image/png"), src["data"].as_str().unwrap_or("")))
                    } else { p["image_url"].as_str().map(|u| u.to_string()) };
                    match (url, path) {
                        (Some(u), _) => json!({"type": "image_url", "image_url": {"url": u}}),
                        (None, Some(path)) => match super::load_image(path, workdir, max) {
                            Ok((mime, data)) => json!({"type": "image_url", "image_url": {"url": format!("data:{mime};base64,{data}")}}),
                            Err(e) => json!({"type": "text", "text": format!("[harness] image not sent: {e}")}),
                        },
                        _ => json!({"type": "text", "text": "[harness] image not sent: missing or invalid image URL or source."}),
                    }
                }
                _ => p.clone(),
            }
        })
        .collect();
    let mut out = m.clone();
    out["content"] = Value::Array(fixed);
    out
}

fn plain(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter(|p| matches!(p.get("type").and_then(|t| t.as_str()), Some("text" | "input_text" | "output_text")))
            .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
            .collect(),
        _ => String::new(),
    }
}

/// Replace tool-call arguments that are not a JSON object (a reply cut off mid-call leaves "" or a fragment)
/// with "{}", so the message can be sent again. The call itself is reported to the model as not run.
fn repair_arguments(msg: &mut Value) {
    let Some(calls) = msg.get_mut("tool_calls").and_then(|c| c.as_array_mut()) else { return };
    for c in calls {
        let ok = c["function"]["arguments"]
            .as_str()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .map(|v| v.is_object())
            .unwrap_or(false);
        if !ok && c.get("function").map(|f| f.is_object()).unwrap_or(false) {
            c["function"]["arguments"] = json!("{}");
        }
    }
}

impl Chat {
    fn body(&self, req: &Request, api_base: &str) -> Value {
        let cfg = req.cfg;
        let model = cfg.model();
        let (host, slug) = target(api_base, &model);
        let (send_reasoning, fill_empty) = sends_reasoning(cfg.get("send_reasoning"), &host, &slug, req.items);
        let mut messages = vec![json!({"role": "system", "content": req.prompt})];
        let max_img = cfg.u64("image_max_bytes").unwrap_or(4_000_000);
        let wd = cfg.workdir();
        let normalized: Vec<Value> = req.items.iter().map(|m| normalize_parts(m, &wd, max_img)).collect();
        for it in &normalized {
            match role(it) {
                "assistant" => {
                    let mut m = it.clone();
                    if !send_reasoning {
                        if let Some(o) = m.as_object_mut() {
                            for k in REASONING_KEYS {
                                o.remove(*k);
                            }
                        }
                    }
                    let truthy = |v: Option<&Value>| match v {
                        None | Some(Value::Null) => false,
                        Some(Value::String(s)) => !s.is_empty(),
                        Some(Value::Array(a)) => !a.is_empty(),
                        _ => true,
                    };
                    let has_reasoning = REASONING_KEYS.iter().any(|k| truthy(m.get(*k)));
                    if !(truthy(m.get("content")) || truthy(m.get("tool_calls")) || send_reasoning && has_reasoning) {
                        continue; // nothing to send (a cut-off reply)
                    }
                    if m.get("content").map(|c| c.is_null()).unwrap_or(true) {
                        m["content"] = json!("");
                    }
                    repair_arguments(&mut m); // a transcript saved before this fix may hold cut-off arguments
                    if send_reasoning && fill_empty && truthy(m.get("tool_calls")) && m.get("reasoning_content").is_none() {
                        let r = m.get("reasoning").and_then(|r| r.as_str()).unwrap_or("").to_string();
                        m["reasoning_content"] = json!(r);
                    }
                    messages.push(m);
                }
                "tool" => {
                    let mut m = it.clone();
                    m["content"] = json!(plain(it.get("content").unwrap_or(&Value::Null)));
                    messages.push(m);
                }
                _ => messages.push(it.clone()),
            }
        }
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| json!({"type": "function", "function": {"name": t["name"], "description": t["description"],
                                                            "parameters": t["parameters"]}}))
            .collect();
        let mut body = json!({"model": model, "messages": messages, "tools": tools, "stream": true,
                              "stream_options": {"include_usage": true}});
        if req.tools.is_empty() {
            body.as_object_mut().unwrap().remove("tools");
        }
        // Claude through a gateway: without a limit the gateway's default (often 4,096) cuts long tool calls.
        let default_cap = slug.starts_with("claude-").then(|| super::anthropic::default_max_tokens(&slug));
        if let Some(n) = cfg.u64("max_output_tokens").or(default_cap) {
            let key = if ["o1", "o3", "o4", "gpt-5", "gpt-6"].iter().any(|p| slug.starts_with(p)) {
                "max_completion_tokens"
            } else {
                "max_tokens"
            };
            body[key] = json!(n);
        }
        if !cfg.bool("parallel_tool_calls", true) && !req.tools.is_empty() {
            body["parallel_tool_calls"] = json!(false);
        }
        for (k, v) in effort_fields(cfg.str("reasoning_effort"), &host, &slug) {
            body[k] = v;
        }
        if let Some(Value::Object(extra)) = cfg.get("request_extra") {
            for (k, v) in extra {
                body[k] = v.clone();
            }
        }
        body
    }

    fn usage(u: &Value) -> Usage {
        let g = |v: &Value| v.as_u64().unwrap_or(0);
        let details = &u["prompt_tokens_details"];
        let cached = details.get("cached_tokens").map(g).filter(|x| *x > 0).unwrap_or_else(|| g(&u["prompt_cache_hit_tokens"]));
        Usage {
            input: g(&u["prompt_tokens"]),
            cached,
            cache_write: g(&details["cache_write_tokens"]),
            output: g(&u["completion_tokens"]),
            reasoning: g(&u["completion_tokens_details"]["reasoning_tokens"]),
            cost_usd: u.get("cost").and_then(|c| c.as_f64()),
        }
    }
}

impl Provider for Chat {
    fn name(&self) -> &'static str {
        "openai-chat"
    }
    fn default_api_base(&self) -> &'static str {
        "" // no default: set api_base for the service you use
    }
    fn default_key_env(&self) -> &'static str {
        "OPENAI_API_KEY"
    }
    fn image_part(&self) -> &'static str {
        "an image_url part"
    }
    fn user(&self, text: &str) -> Value {
        json!({"role": "user", "content": text})
    }
    fn user_with_images(&self, text: &str, images: &[(String, String)]) -> Value {
        let mut content = vec![json!({"type": "text", "text": text})];
        for (mime, data) in images {
            content.push(json!({"type": "image_url", "image_url": {"url": format!("data:{mime};base64,{data}")}}));
        }
        json!({"role": "user", "content": content})
    }
    fn add_note(&self, items: &mut Vec<Value>, _model: &str, text: &str) {
        items.push(json!({"role": "user", "content": text}));
    }
    fn tool_result(&self, call_id: &str, output: &str) -> Value {
        json!({"role": "tool", "tool_call_id": call_id, "content": output})
    }

    fn open_calls(&self, items: &[Value]) -> Vec<String> {
        let answered: HashSet<&str> =
            items.iter().filter(|i| role(i) == "tool").filter_map(|i| i["tool_call_id"].as_str()).collect();
        items
            .iter()
            .filter(|i| role(i) == "assistant")
            .filter_map(|i| i.get("tool_calls").and_then(|c| c.as_array()))
            .flatten()
            .filter_map(|c| c["id"].as_str())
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
                items[i]
                    .get("tool_calls")
                    .and_then(|c| c.as_array())
                    .map(|c| c.iter().filter_map(|c| c["id"].as_str().map(String::from)).collect())
                    .unwrap_or_default()
            } else {
                vec![]
            };
            let new: Vec<Value> = ids
                .into_iter()
                .filter(|id| missing.contains(id))
                .map(|id| json!({"role": "tool", "tool_call_id": id, "content": text}))
                .collect();
            let k = new.len();
            for (j, m) in new.into_iter().enumerate() {
                items.insert(i + 1 + j, m);
            }
            added += k;
            i += 1 + k;
        }
        added
    }

    fn strip_reasoning(&self, items: &mut [Value]) -> usize {
        let mut removed = 0;
        for it in items.iter_mut() {
            if let Some(o) = it.as_object_mut() {
                for k in REASONING_KEYS {
                    if o.remove(*k).is_some() {
                        removed += 1;
                    }
                }
            }
        }
        removed
    }

    fn digest(&self, reply: &Reply, keep_reasoning: bool) -> (Vec<Value>, Vec<Call>, String) {
        let mut msg = reply.output.clone();
        if !keep_reasoning {
            if let Some(o) = msg.as_object_mut() {
                for k in REASONING_KEYS {
                    o.remove(*k);
                }
            }
        }
        let cut = reply.incomplete.is_some() || reply.refusal;
        let calls = msg
            .get("tool_calls")
            .and_then(|c| c.as_array())
            .map(|cs| {
                cs.iter()
                    .map(|c| Call {
                        id: c["id"].as_str().unwrap_or("").to_string(),
                        name: c["function"]["name"].as_str().unwrap_or("").to_string(),
                        arguments: c["function"]["arguments"].as_str().filter(|s| !s.is_empty()).unwrap_or("{}").to_string(),
                        invalid: cut.then(|| "the response was cut off before this call was complete; it was not run".into()),
                    })
                    .collect()
            })
            .unwrap_or_default();
        // Keep the transcript sendable: gateways reject a tool call whose arguments are not a JSON object.
        repair_arguments(&mut msg);
        let text = plain(msg.get("content").unwrap_or(&Value::Null));
        (vec![msg], calls, text)
    }

    fn send(&mut self, req: &mut Request) -> Result<Reply, SendError> {
        let api_base = super::api_base(req.cfg, self);
        if api_base.is_empty() {
            return Err(SendError::Http {
                status: 400,
                body: json!({"error": {"message": "openai-chat needs api_base, e.g. https://openrouter.ai/api/v1"}}).to_string(),
                retry_after: None,
            });
        }
        let mut headers = vec![("content-type", "application/json".to_string()), ("accept", "text/event-stream".to_string())];
        if let Some(k) = req.key {
            headers.push(("authorization", format!("Bearer {k}")));
        }
        let url = format!("{}/chat/completions", api_base.trim_end_matches('/'));
        let mut body = self.body(req, &api_base);
        let stream = match post_stream(req.cfg, &url, &headers, &body) {
            Err(SendError::Http { status: 400, body: b, .. }) if b.contains("stream_options") => {
                body.as_object_mut().unwrap().remove("stream_options");
                post_stream(req.cfg, &url, &headers, &body)
            }
            other => other,
        };
        req.sent = Some(body); // for the trace: moved, not copied
        let stream = stream?;

        let mut reply = Assembly::default();
        let on_text = &mut req.on_text;
        read_sse(stream, req.cancel, |_ev, data| reply.chunk(data, on_text))?;
        reply.finish()
    }
}

/// A Chat Completions reply put together from its stream chunks.
#[derive(Default)]
struct Assembly {
    content: String,
    reasoning: String,
    model: Option<String>,
    finish: Option<String>,
    calls: BTreeMap<u64, Value>,
    usage: Value,
    done: bool,
    refused: bool,
}

impl Assembly {
    /// Take one `data:` payload. Ok(false): the stream is complete.
    fn chunk(&mut self, data: &str, on_text: &mut dyn FnMut(bool, &str)) -> Result<bool, SendError> {
        if data.trim() == "[DONE]" {
            self.done = true;
            return Ok(false);
        }
        let Ok(chunk) = serde_json::from_str::<Value>(data) else { return Ok(true) };
        if let Some(err) = chunk.get("error").filter(|e| !e.is_null()) {
            let err = if err.is_object() { err.clone() } else { json!({"message": err.to_string()}) };
            let code = err.get("code").or(err.get("type")).and_then(|c| c.as_str()).map(String::from);
            return Err(SendError::Stream { code, body: json!({"error": err}).to_string() });
        }
        if let Some(m) = chunk["model"].as_str() {
            self.model = Some(m.to_string());
        }
        if chunk.get("usage").is_some_and(|u| u.is_object()) {
            self.usage = chunk["usage"].clone();
        }
        for choice in chunk["choices"].as_array().into_iter().flatten() {
            let d = &choice["delta"];
            self.refused |= d.get("refusal").is_some_and(|r| !r.is_null() && r != "");
            if let Some(r) = d["reasoning_content"].as_str().or(d["reasoning"].as_str()) {
                self.reasoning.push_str(r);
                on_text(true, r);
            }
            if let Some(c) = d["content"].as_str() {
                self.content.push_str(c);
                on_text(false, c);
            }
            for tc in d["tool_calls"].as_array().into_iter().flatten() {
                self.tool_call_piece(tc);
            }
            if let Some(f) = choice["finish_reason"].as_str() {
                self.finish = Some(f.to_string());
            }
        }
        Ok(true)
    }

    /// Tool calls stream in pieces keyed by index: the name and arguments are appended.
    fn tool_call_piece(&mut self, tc: &Value) {
        let idx = tc["index"].as_u64().unwrap_or(self.calls.len() as u64);
        let slot = self
            .calls
            .entry(idx)
            .or_insert_with(|| json!({"id": null, "type": "function", "function": {"name": "", "arguments": ""}}));
        if let Some(id) = tc["id"].as_str().filter(|s| !s.is_empty()) {
            slot["id"] = json!(id);
        }
        for f in ["name", "arguments"] {
            if let Some(piece) = tc["function"][f].as_str() {
                let cur = slot["function"][f].as_str().unwrap_or("").to_string();
                slot["function"][f] = json!(cur + piece);
            }
        }
        // Keep vendor tool-call fields (e.g. Gemini thought signatures).
        if let Some(o) = tc.as_object() {
            for (k, v) in o {
                if !matches!(k.as_str(), "index" | "id" | "type" | "function") && !v.is_null() {
                    slot[k] = v.clone();
                }
            }
        }
    }

    fn finish(self) -> Result<Reply, SendError> {
        if !self.done && self.finish.is_none() {
            return Err(SendError::Interrupted("the stream ended before its final chunk".into()));
        }
        let content = if self.content.is_empty() && self.calls.is_empty() { Value::Null } else { json!(self.content) };
        let mut msg = json!({"role": "assistant", "content": content});
        if !self.calls.is_empty() {
            let list: Vec<Value> = self
                .calls
                .into_values()
                .enumerate()
                .map(|(n, mut c)| {
                    if c["id"].is_null() {
                        c["id"] = json!(format!("call_{n}"));
                    }
                    c
                })
                .collect();
            msg["tool_calls"] = Value::Array(list);
        }
        if !self.reasoning.is_empty() {
            msg["reasoning_content"] = json!(self.reasoning);
        }
        let length = self.finish.as_deref() == Some("length");
        Ok(Reply {
            output: msg,
            usage: Chat::usage(&self.usage),
            model: self.model,
            incomplete: length.then(|| json!({"reason": "length"})),
            refusal: self.refused || self.finish.as_deref() == Some("content_filter"),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn targets_and_pairs() {
        assert_eq!(target("https://api.deepseek.com/v1", "deepseek-v4-pro").0, "api.deepseek.com");
        assert_eq!(target("http://127.0.0.1:8080/v1", "a/b@x").1, "b");
        let p = Chat;
        let mut items = vec![
            p.user("t"),
            json!({"role": "assistant", "content": "", "tool_calls": [{"id": "a"}, {"id": "b"}]}),
            p.tool_result("a", "ok"),
        ];
        assert_eq!(p.pair_calls(&mut items, "gone"), 1);
        assert_eq!(items[2]["tool_call_id"], "b");
        assert!(p.open_calls(&items).is_empty());
    }

    #[test]
    fn assembles_streamed_text_and_tool_calls() {
        let chunks = [
            r#"{"model": "m", "choices": [{"delta": {"reasoning_content": "think"}}]}"#,
            r#"{"choices": [{"delta": {"content": "ok"}}]}"#,
            r#"{"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "ba", "arguments": "{\"command\""}}]}}]}"#,
            r#"{"choices": [{"delta": {"tool_calls": [{"index": 0, "function": {"name": "sh", "arguments": ": \"ls\"}"}}]}}]}"#,
            r#"{"choices": [{"delta": {"tool_calls": [{"index": 1, "function": {"name": "bash", "arguments": "{}"}}]}, "finish_reason": "tool_calls"}]}"#,
            "[DONE]",
        ];
        let mut a = Assembly::default();
        let mut thinking = String::new();
        let more: Vec<bool> = chunks.iter().map(|c| a.chunk(c, &mut |t, s| if t { thinking.push_str(s) }).unwrap()).collect();
        assert_eq!(more, [true, true, true, true, true, false]);
        let r = a.finish().unwrap();
        assert_eq!(thinking, "think");
        assert_eq!(r.output["content"], json!("ok"));
        assert_eq!(r.output["reasoning_content"], json!("think"));
        assert_eq!(r.output["tool_calls"][0]["function"], json!({"name": "bash", "arguments": "{\"command\": \"ls\"}"}));
        assert_eq!(r.output["tool_calls"][1]["id"], json!("call_1"), "a call without an id gets one");
        assert_eq!(r.model.as_deref(), Some("m"));
    }

    #[test]
    fn cut_streams_and_errors() {
        let mut a = Assembly::default();
        a.chunk(r#"{"choices": [{"delta": {"content": "half"}}]}"#, &mut |_, _| {}).unwrap();
        assert!(matches!(a.finish(), Err(SendError::Interrupted(_))));
        let mut a = Assembly::default();
        assert!(matches!(a.chunk(r#"{"error": {"code": "server_error"}}"#, &mut |_, _| {}), Err(SendError::Stream { .. })));
        let mut a = Assembly::default();
        a.chunk(r#"{"choices": [{"delta": {"content": "x"}, "finish_reason": "length"}]}"#, &mut |_, _| {}).unwrap();
        assert!(a.finish().unwrap().incomplete.is_some());
    }

    #[test]
    fn a_tool_call_cut_off_by_the_output_limit_is_not_run_and_stays_sendable() {
        let mut a = Assembly::default();
        a.chunk(r#"{"choices": [{"delta": {"tool_calls": [{"index": 0, "id": "c1", "function": {"name": "bash", "arguments": "{\"command\": \"cat > f <<EOF"}}]}}]}"#, &mut |_, _| {}).unwrap();
        a.chunk(r#"{"choices": [{"delta": {}, "finish_reason": "length"}]}"#, &mut |_, _| {}).unwrap();
        let reply = a.finish().unwrap();
        let (items, calls, _) = Chat.digest(&reply, false);
        assert_eq!(calls.len(), 1);
        assert!(calls[0].invalid.is_some(), "a cut-off call must not be run");
        assert_eq!(items[0]["tool_calls"][0]["function"]["arguments"], json!("{}"), "saved arguments must be valid JSON");
    }

    #[test]
    fn repairs_arguments_saved_before_the_fix() {
        let mut m = json!({"role": "assistant", "content": "", "tool_calls": [
            {"id": "a", "type": "function", "function": {"name": "bash", "arguments": ""}},
            {"id": "b", "type": "function", "function": {"name": "bash", "arguments": "[1]"}},
            {"id": "c", "type": "function", "function": {"name": "bash", "arguments": "{\"command\": \"ls\"}"}}]});
        repair_arguments(&mut m);
        let args: Vec<&Value> = (0..3).map(|i| &m["tool_calls"][i]["function"]["arguments"]).collect();
        assert_eq!(args, [&json!("{}"), &json!("{}"), &json!("{\"command\": \"ls\"}")]);
    }

    #[test]
    fn claude_through_a_gateway_gets_a_large_output_limit() {
        assert_eq!(super::super::anthropic::default_max_tokens("claude-opus-5-5"), 128_000);
        assert_eq!(super::super::anthropic::default_max_tokens("claude-sonnet-4-5"), 64_000);
    }
}
