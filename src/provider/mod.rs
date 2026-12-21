//! The Provider block: one trait, one implementation per API. The transcript is kept in the provider's own
//! message format (as in Freehand), so a provider also knows how to build user messages, notes and tool results.

pub mod anthropic;
pub mod chat;

use crate::config::Config;
use serde_json::Value;
use std::io::BufRead;
use std::sync::mpsc::{sync_channel, RecvTimeoutError};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[derive(Clone, Debug, Default)]
pub struct Usage {
    pub input: u64, // all input tokens, cached and cache-written included
    pub cached: u64,
    pub cache_write: u64,
    pub output: u64,
    pub reasoning: u64,
    pub cost_usd: Option<f64>, // reported by the service (OpenRouter), used when the price is unknown
}

#[derive(Clone, Debug)]
pub struct Reply {
    pub output: Value, // anthropic: content blocks; chat: the assistant message
    pub usage: Usage,
    pub model: Option<String>,
    pub incomplete: Option<Value>, // the reply was cut off (output limit): the model gets another call
    pub refusal: bool,
}

#[derive(Clone, Debug)]
pub struct Call {
    pub id: String,
    pub name: String,
    pub arguments: String,
    pub invalid: Option<String>,
}

#[derive(Debug)]
pub enum SendError {
    /// The service answered with an error status.
    Http { status: u16, body: String, retry_after: Option<f64> },
    /// An error event inside a 200 stream.
    Stream { code: Option<String>, body: String },
    /// The stream broke or ended early: retry.
    Interrupted(String),
    /// No answer at all (DNS, refused, TLS): retry with a longer wait.
    Network(String),
    Cancelled,
}

/// What the agent hands a provider for one request.
pub struct Request<'a> {
    pub cfg: &'a Config,
    pub prompt: &'a str,
    pub items: &'a [Value],
    pub tools: &'a [Value],
    pub key: Option<&'a str>,
    pub cancel: &'a AtomicBool,
    /// (is_thinking, delta) as the reply streams in.
    pub on_text: &'a mut dyn FnMut(bool, &str),
    /// The provider puts the request body here as it goes out (for the call trace).
    pub sent: Option<Value>,
}

pub trait Provider {
    fn name(&self) -> &'static str;
    fn default_api_base(&self) -> &'static str;
    fn default_key_env(&self) -> &'static str;
    /// How the prompt names an image in this format.
    fn image_part(&self) -> &'static str;
    fn user(&self, text: &str) -> Value;
    /// A user message with images: (mime, base64) pairs after the text.
    fn user_with_images(&self, text: &str, images: &[(String, String)]) -> Value;
    fn add_note(&self, items: &mut Vec<Value>, model: &str, text: &str);
    fn tool_result(&self, call_id: &str, output: &str) -> Value;
    fn open_calls(&self, items: &[Value]) -> Vec<String>;
    /// Give calls left without a result an error result; returns how many were added.
    fn pair_calls(&self, items: &mut Vec<Value>, text: &str) -> usize;
    fn strip_reasoning(&self, items: &mut [Value]) -> usize;
    /// (items to append, tool calls, reply text)
    fn digest(&self, reply: &Reply, keep_reasoning: bool) -> (Vec<Value>, Vec<Call>, String);
    fn send(&mut self, req: &mut Request) -> Result<Reply, SendError>;
}

pub fn get(name: &str) -> anyhow::Result<Box<dyn Provider + Send>> {
    match name {
        "anthropic" => Ok(Box::new(anthropic::Anthropic::default())),
        "openai-chat" | "chat" => Ok(Box::new(chat::Chat)),
        other => anyhow::bail!("unknown provider {other:?}; flash supports: anthropic, openai-chat"),
    }
}

/// The variable holding the key: the one the config names, else the provider's own at the provider's own address.
pub fn key_env(cfg: &Config, p: &dyn Provider) -> Option<String> {
    if let Some(n) = cfg.str("api_key_env") {
        return Some(n);
    }
    let own = p.default_api_base().trim_end_matches('/');
    let base = cfg.str("api_base").unwrap_or_else(|| own.to_string());
    (!own.is_empty() && base.trim_end_matches('/') == own).then(|| p.default_key_env().to_string())
}

/// ~/.flash/keys.json: keys saved by `flash setup`, by variable name; readable only by the person.
pub fn keys_file() -> std::path::PathBuf {
    crate::config::flash_home().join("keys.json")
}

/// The key a variable names: the environment first, then the saved keys.
pub fn key_value(env: &str) -> Option<String> {
    std::env::var(env).ok().filter(|k| !k.is_empty()).or_else(|| {
        let saved = crate::config::read_object(&keys_file()).ok()?;
        saved.get(env).and_then(|v| v.as_str()).filter(|k| !k.is_empty()).map(String::from)
    })
}

/// Where a key comes from, for doctor and status: "is set", "is saved", or "is NOT set".
pub fn key_state(env: &str) -> &'static str {
    if std::env::var(env).map(|v| !v.is_empty()).unwrap_or(false) {
        "is set in the environment"
    } else if key_value(env).is_some() {
        "is saved in ~/.flash/keys.json"
    } else {
        "is NOT set"
    }
}

/// Save a key under its variable name in ~/.flash/keys.json (mode 600).
pub fn save_key(env: &str, key: &str) -> anyhow::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let path = keys_file();
    let mut all = crate::config::read_object(&path).unwrap_or_default();
    all.insert(env.to_string(), serde_json::json!(key));
    if let Some(d) = path.parent() {
        std::fs::create_dir_all(d)?;
    }
    let body = serde_json::to_string_pretty(&serde_json::Value::Object(all))?;
    let mut f = std::fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&path)?;
    std::io::Write::write_all(&mut f, body.as_bytes())?;
    std::fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    Ok(())
}

pub fn api_base(cfg: &Config, p: &dyn Provider) -> String {
    cfg.str("api_base").unwrap_or_else(|| p.default_api_base().to_string())
}

// ---- HTTP + SSE ------------------------------------------------------------------------------------------------ //

pub(super) fn post_stream(
    cfg: &Config,
    url: &str,
    headers: &[(&str, String)],
    body: &Value,
    cancel: &AtomicBool,
    mut f: impl FnMut(Option<&str>, &str) -> Result<bool, SendError>,
) -> Result<(), SendError> {
    if cancel.load(Ordering::SeqCst) {
        return Err(SendError::Cancelled);
    }
    let idle = cfg.u64("stream_idle_timeout_ms").unwrap_or(300_000);
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(30))
        .timeout_read(Duration::from_millis(idle))
        .try_proxy_from_env(true)
        .build();
    let mut r = agent.post(url);
    for (k, v) in headers {
        r = r.set(k, v);
    }
    // ureq blocks on both headers and body. Keep the reader independent so stopping a turn
    // never waits for a silent server. Dropping the receiver stops delivery, including on retry.
    let body = body.to_string();
    let (tx, rx) = sync_channel(16);
    std::thread::spawn(move || {
        let response = match r.send_string(&body) {
            Ok(resp) => resp,
            Err(ureq::Error::Status(status, resp)) => {
                let retry_after = resp.header("retry-after").and_then(|s| s.trim().parse::<f64>().ok());
                let body = resp.into_string().unwrap_or_default();
                let _ = tx.send(Err(SendError::Http { status, body, retry_after }));
                return;
            }
            Err(ureq::Error::Transport(t)) => {
                let _ = tx.send(Err(SendError::Network(t.to_string())));
                return;
            }
        };
        let reader = std::io::BufReader::new(response.into_reader());
        for line in reader.split(b'\n') {
            let line = line.map_err(|e| SendError::Interrupted(format!("the stream broke: {e}")));
            let failed = line.is_err();
            if tx.send(line).is_err() || failed {
                break;
            }
        }
    });
    let mut event: Option<String> = None;
    let mut data: Vec<String> = Vec::new();
    loop {
        if cancel.load(Ordering::SeqCst) {
            return Err(SendError::Cancelled);
        }
        let buf = match rx.recv_timeout(Duration::from_millis(40)) {
            Ok(line) => line?,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                if !data.is_empty() {
                    f(event.as_deref(), &data.join("\n"))?;
                }
                return Ok(());
            }
        };
        let line = String::from_utf8_lossy(&buf);
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            if !data.is_empty() && !f(event.as_deref(), &data.join("\n"))? {
                return Ok(());
            }
            event = None;
            data.clear();
            continue;
        }
        if line.starts_with(':') {
            continue;
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => event = Some(value.to_string()),
            "data" => data.push(value.to_string()),
            _ => {}
        }
    }
}

/// The `error.type` or `error.code` of an error body.
pub fn error_code(body: &str) -> Option<String> {
    let v: Value = serde_json::from_str(body).ok()?;
    let e = v.get("error").unwrap_or(&v);
    e.get("code")
        .and_then(|c| c.as_str())
        .or_else(|| e.get("type").and_then(|c| c.as_str()))
        .map(String::from)
}

pub fn error_message(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| {
            let e = v.get("error").cloned().unwrap_or(v);
            e.get("message").and_then(|m| m.as_str()).map(String::from)
        })
        .unwrap_or_else(|| body.chars().take(500).collect())
}

// ---- images ---------------------------------------------------------------------------------------------------- //

pub fn image_mime(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if data.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if data.len() >= 12 && &data[..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// Read a local image for the wire: (mime, base64), or why it cannot be sent.
pub fn load_image(raw: &str, workdir: &std::path::Path, max_bytes: u64) -> Result<(String, String), String> {
    let path = std::path::PathBuf::from(raw);
    let path = if path.is_absolute() { path } else { workdir.join(path) };
    if !path.is_file() {
        return Err(format!("{raw:?} does not exist or is not a regular file."));
    }
    let size = path.metadata().map(|m| m.len()).unwrap_or(0);
    if size > max_bytes {
        return Err(format!("{raw:?} is {size} bytes, more than image_max_bytes ({max_bytes})."));
    }
    let data = std::fs::read(&path).map_err(|e| format!("could not read {raw:?}: {e}"))?;
    let mime = image_mime(&data).ok_or_else(|| format!("{raw:?} is not a supported PNG, JPEG, GIF or WEBP image."))?;
    Ok((mime.to_string(), b64(&data)))
}

pub fn b64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}
