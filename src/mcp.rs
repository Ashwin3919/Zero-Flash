//! MCP servers, reached from bash as in Freehand: the first message names them, and the model runs
//! `flash mcp tools <server>` and `flash mcp call <server> <tool> '<json>'`. The person manages them with
//! `flash mcp add|remove|list`. Servers live in ~/.flash/config.json under "mcp_servers":
//!   {"files": {"command": "npx", "args": ["-y", "@modelcontextprotocol/server-filesystem", "/tmp"], "env": {}},
//!    "docs":  {"url": "https://example.com/mcp", "headers": {"Authorization": "Bearer ${TOKEN}"}}}
//! A server reached by URL either takes a token (`--token` or a header, as "docs" above) or signs you in with the
//! browser (OAuth): `flash mcp login NAME`, see auth.rs.

mod auth;

use crate::config::{flash_home, read_object};
use anyhow::{anyhow, bail, Result};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{channel, Receiver};
use std::time::Duration;

const PROTOCOL: &str = "2025-06-18";
const TIMEOUT: Duration = Duration::from_secs(120);

pub fn servers() -> Map<String, Value> {
    let cfg = read_object(&flash_home().join("config.json")).unwrap_or_default();
    match cfg.get("mcp_servers") {
        Some(Value::Object(m)) => m
            .iter()
            .filter(|(_, v)| v.get("command").is_some() || v.get("url").is_some())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        _ => Map::new(),
    }
}

pub fn server_names() -> Vec<String> {
    servers().keys().cloned().collect()
}

pub fn note(names: &[String], command: &str) -> String {
    format!(
        "<mcp_servers>\nMCP servers the person has set up, reached from bash: `{command} tools <server>` lists a server's tools, \
`{command} tools <server> <tool>` shows one with its input schema, and `{command} call <server> <tool> '<JSON arguments>'` calls it.\n{}\n</mcp_servers>",
        names.iter().map(|n| format!("- {n}")).collect::<Vec<_>>().join("\n")
    )
}

fn expand(v: &Value) -> String {
    let s = v.as_str().map(String::from).unwrap_or_else(|| v.to_string());
    static VAR: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    VAR.get_or_init(|| Regex::new(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}").unwrap()).replace_all(&s, |c: &regex::Captures| std::env::var(&c[1]).unwrap_or_default()).into_owned()
}

fn describe(spec: &Value) -> String {
    if let Some(u) = spec["url"].as_str() {
        return u.to_string();
    }
    let mut parts = vec![spec["command"].as_str().unwrap_or("").to_string()];
    parts.extend(spec["args"].as_array().into_iter().flatten().map(|a| a.as_str().unwrap_or("").to_string()));
    parts.join(" ")
}

enum Transport {
    Stdio { child: Child, stdin: ChildStdin, rx: Receiver<Option<Value>>, stderr: std::sync::Arc<std::sync::Mutex<Vec<String>>> },
    /// `sent`: the kind of credential sent, "oauth" (a saved sign-in) or "token" (a header from config.json).
    Http { url: String, headers: Vec<(String, String)>, session: Option<String>, version: Option<String>, inbox: Vec<Value>, sent: Option<&'static str> },
}

fn has_auth(headers: &[(String, String)]) -> bool {
    headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("authorization"))
}

fn set_bearer(headers: &mut Vec<(String, String)>, token: &str) {
    headers.retain(|(k, _)| !k.eq_ignore_ascii_case("authorization"));
    headers.push(("Authorization".into(), format!("Bearer {token}")));
}

pub struct Client {
    t: Transport,
    n: u64,
}

impl Client {
    pub fn open(spec: &Value) -> Result<Client> {
        let t = if let Some(url) = spec["url"].as_str() {
            let mut headers: Vec<(String, String)> = spec["headers"].as_object().map(|h| h.iter().map(|(k, v)| (k.clone(), expand(v))).collect()).unwrap_or_default();
            let mut sent = has_auth(&headers).then_some("token");
            if sent.is_none() {
                if let Some(t) = auth::bearer(url)? {
                    set_bearer(&mut headers, &t);
                    sent = Some("oauth");
                }
            }
            Transport::Http { url: url.to_string(), headers, session: None, version: None, inbox: vec![], sent }
        } else {
            let cmd = spec["command"].as_str().ok_or_else(|| anyhow!("the server has no command"))?;
            let args: Vec<String> = spec["args"].as_array().into_iter().flatten().map(|a| a.as_str().unwrap_or("").to_string()).collect();
            let mut c = Command::new(cmd);
            c.args(&args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
            for (k, v) in spec["env"].as_object().into_iter().flatten() {
                c.env(k, expand(v));
            }
            if let Some(d) = spec["cwd"].as_str() {
                c.current_dir(d);
            }
            let mut child = c.spawn().map_err(|e| anyhow!("could not start `{cmd} {}` ({e})", args.join(" ")))?;
            let stdin = child.stdin.take().unwrap();
            let stdout = child.stdout.take().unwrap();
            let stderr_pipe = child.stderr.take().unwrap();
            let (tx, rx) = channel();
            std::thread::spawn(move || {
                for line in BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    if let Ok(v) = serde_json::from_str::<Value>(line.trim()) {
                        if v.is_object() && tx.send(Some(v)).is_err() {
                            return;
                        }
                    }
                }
                let _ = tx.send(None);
            });
            let stderr = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let e2 = stderr.clone();
            std::thread::spawn(move || {
                for line in BufReader::new(stderr_pipe).lines().map_while(|l| l.ok()) {
                    let mut v = e2.lock().unwrap();
                    v.push(line);
                    if v.len() > 40 {
                        v.remove(0);
                    }
                }
            });
            Transport::Stdio { child, stdin, rx, stderr }
        };
        let mut c = Client { t, n: 0 };
        let hello = c.request("initialize", json!({"protocolVersion": PROTOCOL, "capabilities": {},
            "clientInfo": {"name": "flash", "version": env!("CARGO_PKG_VERSION")}}))?;
        if let Transport::Http { version, .. } = &mut c.t {
            *version = Some(hello["protocolVersion"].as_str().unwrap_or(PROTOCOL).to_string());
        }
        c.send(json!({"jsonrpc": "2.0", "method": "notifications/initialized"}))?;
        Ok(c)
    }

    fn said(&self) -> String {
        if let Transport::Stdio { stderr, .. } = &self.t {
            let tail = stderr.lock().unwrap().join("\n");
            if !tail.trim().is_empty() {
                return format!("; it said:\n{}", tail.chars().rev().take(2000).collect::<String>().chars().rev().collect::<String>());
            }
        }
        String::new()
    }

    fn send(&mut self, msg: Value) -> Result<()> {
        match &mut self.t {
            Transport::Stdio { stdin, .. } => {
                writeln!(stdin, "{msg}").map_err(|_| anyhow!("the server stopped"))?;
                stdin.flush()?;
            }
            Transport::Http { url, headers, session, version, inbox, sent } => {
                let agent = ureq::AgentBuilder::new().timeout(TIMEOUT).try_proxy_from_env(true).build();
                let mut renewed = false;
                let resp = loop {
                    let mut r = agent.post(url).set("Content-Type", "application/json").set("Accept", "application/json, text/event-stream");
                    for (k, v) in headers.iter() {
                        r = r.set(k, v);
                    }
                    if let Some(s) = session {
                        r = r.set("Mcp-Session-Id", s);
                    }
                    if let Some(v) = version {
                        r = r.set("MCP-Protocol-Version", v);
                    }
                    match r.send_string(&msg.to_string()) {
                        Ok(r) => break r,
                        // a saved sign-in the server no longer takes: renew it once and ask again
                        Err(ureq::Error::Status(401, _)) if *sent == Some("oauth") && !renewed => {
                            renewed = true;
                            set_bearer(headers, &auth::refresh(url)?);
                        }
                        Err(ureq::Error::Status(401, _)) => bail!("{}", auth::refused(url, *sent)),
                        Err(ureq::Error::Status(code, r)) => bail!("the server answered HTTP {code}: {}", r.into_string().unwrap_or_default().chars().take(500).collect::<String>()),
                        Err(e) => bail!("could not reach {url} ({e})"),
                    }
                };
                if let Some(s) = resp.header("Mcp-Session-Id") {
                    *session = Some(s.to_string());
                }
                let sse = resp.content_type() == "text/event-stream";
                let body = resp.into_string().unwrap_or_default();
                let mut take = |text: &str| match serde_json::from_str::<Value>(text) {
                    Ok(Value::Array(a)) => inbox.extend(a.into_iter().filter(|m| m.is_object())),
                    Ok(v @ Value::Object(_)) => inbox.push(v),
                    _ => {}
                };
                if sse {
                    let mut data: Vec<&str> = vec![];
                    for line in body.lines() {
                        if let Some(d) = line.strip_prefix("data:") {
                            data.push(d.trim_start());
                        } else if line.trim().is_empty() && !data.is_empty() {
                            take(&data.join("\n"));
                            data.clear();
                        }
                    }
                    if !data.is_empty() {
                        take(&data.join("\n"));
                    }
                } else if !body.trim().is_empty() {
                    take(&body);
                }
            }
        }
        Ok(())
    }

    fn receive(&mut self) -> Result<Value> {
        let said = self.said();
        match &mut self.t {
            Transport::Stdio { rx, child, .. } => match rx.recv_timeout(TIMEOUT) {
                Ok(Some(v)) => Ok(v),
                Ok(None) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    let st = child.try_wait().ok().flatten().map(|s| format!(" (exit status {})", s.code().unwrap_or(-1))).unwrap_or_default();
                    bail!("the server stopped{st}{said}")
                }
                Err(_) => bail!("no answer from the server in {} seconds{said}", TIMEOUT.as_secs()),
            },
            Transport::Http { inbox, .. } => {
                if inbox.is_empty() {
                    bail!("the server's answer did not hold the reply that was asked for");
                }
                Ok(inbox.remove(0))
            }
        }
    }

    pub fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        self.n += 1;
        let id = self.n;
        let mut msg = json!({"jsonrpc": "2.0", "id": id, "method": method});
        if !params.is_null() {
            msg["params"] = params;
        }
        self.send(msg)?;
        loop {
            let m = self.receive()?;
            if m.get("method").is_some() {
                // the server's own request or notification
                if let Some(rid) = m.get("id") {
                    let reply = if m["method"] == "ping" { json!({"result": {}}) } else { json!({"error": {"code": -32601, "message": "not supported by this client"}}) };
                    let mut r = json!({"jsonrpc": "2.0", "id": rid});
                    r.as_object_mut().unwrap().extend(reply.as_object().unwrap().clone());
                    self.send(r)?;
                }
                continue;
            }
            if m["id"] != json!(id) {
                continue;
            }
            if let Some(e) = m.get("error").filter(|e| !e.is_null()) {
                bail!("{}", e["message"].as_str().map(String::from).unwrap_or_else(|| e.to_string()));
            }
            return Ok(m.get("result").cloned().unwrap_or(json!({})));
        }
    }

    pub fn tools(&mut self) -> Result<Vec<Value>> {
        let mut found = vec![];
        let mut cursor: Option<String> = None;
        for _ in 0..50 {
            let page = self.request("tools/list", cursor.as_ref().map(|c| json!({"cursor": c})).unwrap_or(Value::Null))?;
            found.extend(page["tools"].as_array().into_iter().flatten().filter(|t| t["name"].is_string()).cloned());
            match page["nextCursor"].as_str() {
                Some(c) if Some(c) != cursor.as_deref() => cursor = Some(c.to_string()),
                _ => return Ok(found),
            }
        }
        bail!("the server's tool list exceeded 50 pages")
    }

    pub fn call(&mut self, tool: &str, args: Value) -> Result<Value> {
        self.request("tools/call", json!({"name": tool, "arguments": args}))
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        if let Transport::Stdio { child, .. } = &mut self.t {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// A tool result as text: text parts; images and audio saved to files; resources by text or URI.
pub fn result_text(r: &Value) -> String {
    let mut out = vec![];
    for part in r["content"].as_array().into_iter().flatten() {
        match part["type"].as_str() {
            Some("text") => out.push(part["text"].as_str().unwrap_or("").to_string()),
            Some(k @ ("image" | "audio")) if part["data"].is_string() => {
                let mime = part["mimeType"].as_str().unwrap_or("application/octet-stream");
                let ext = mime.split('/').nth(1).unwrap_or("bin").split(['+', ';']).next().unwrap_or("bin");
                let path = std::env::temp_dir().join(format!("flash-mcp-{}-{}.{ext}", std::process::id(), out.len() + 1));
                match b64decode(part["data"].as_str().unwrap()).and_then(|b| std::fs::write(&path, b).ok()) {
                    Some(()) => out.push(format!("[{k} ({mime}) saved to {}]", path.display())),
                    None => out.push(format!("[{k} ({mime}) could not be saved]")),
                }
            }
            Some("resource") => out.push(part["resource"]["text"].as_str().map(String::from)
                .unwrap_or_else(|| format!("[resource {}]", part["resource"]["uri"].as_str().unwrap_or("")))),
            Some("resource_link") => out.push(format!("[resource {}]", part["uri"].as_str().unwrap_or(""))),
            _ => out.push(part.to_string()),
        }
    }
    if out.is_empty() && !r["structuredContent"].is_null() {
        out.push(serde_json::to_string_pretty(&r["structuredContent"]).unwrap_or_default());
    }
    out.join("\n")
}

/// Whether a server reached by URL refuses flash until someone signs in (it answers 401 to a first hello).
fn asks_to_sign_in(url: &str) -> bool {
    let agent = ureq::AgentBuilder::new().timeout(Duration::from_secs(10)).try_proxy_from_env(true).build();
    let hello = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": PROTOCOL, "capabilities": {},
        "clientInfo": {"name": "flash", "version": env!("CARGO_PKG_VERSION")}}});
    matches!(agent.post(url).set("Content-Type", "application/json").set("Accept", "application/json, text/event-stream")
        .send_string(&hello.to_string()), Err(ureq::Error::Status(401, _)))
}

fn b64decode(s: &str) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return None,
        } as u32)
    };
    let bytes: Vec<u8> = s.bytes().filter(|c| !c.is_ascii_whitespace() && *c != b'=').collect();
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    for chunk in bytes.chunks(4) {
        let mut n = 0u32;
        for (i, c) in chunk.iter().enumerate() {
            n |= val(*c)? << (18 - 6 * i);
        }
        out.push((n >> 16) as u8);
        if chunk.len() > 2 {
            out.push((n >> 8) as u8);
        }
        if chunk.len() > 3 {
            out.push(n as u8);
        }
    }
    Some(out)
}

/// `flash mcp ...`
pub fn cmd(args: &[String]) -> Result<i32> {
    let action = args.first().map(|s| s.as_str()).unwrap_or("list");
    let known = servers();
    match action {
        "list" => {
            for (name, spec) in &known {
                let how = match spec["url"].as_str() {
                    Some(_) if spec["headers"].as_object().is_some_and(|h| h.keys().any(|k| k.eq_ignore_ascii_case("authorization"))) => " · token",
                    Some(u) => auth::status(u).map(|s| if s == "signed in" { " · signed in" } else { " · sign-in ran out" }).unwrap_or(""),
                    None => "",
                };
                println!("{name}  {}{how}", describe(spec));
            }
            if known.is_empty() {
                println!("No MCP servers. Add one with `flash mcp add NAME -- COMMAND [ARGS...]` or `flash mcp add NAME --url URL`.");
            }
            Ok(0)
        }
        "add" => {
            let name = args.get(1).ok_or_else(|| anyhow!("usage: flash mcp add NAME [--env K=V] -- COMMAND [ARGS...] | --url URL [--token T] [--header K=V]"))?;
            if !Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]*$").unwrap().is_match(name) {
                bail!("a server's name is letters, digits, `_`, `.` and `-`");
            }
            let (mut url, mut env, mut headers, mut argv) = (None, Map::new(), Map::new(), vec![]);
            let mut i = 2;
            while i < args.len() {
                match args[i].as_str() {
                    "--url" => { url = args.get(i + 1).cloned(); i += 2; }
                    "--token" => {
                        let t = args.get(i + 1).ok_or_else(|| anyhow!("--token needs the token, or '${{ENV_VAR}}' to read it from the environment"))?;
                        headers.insert("Authorization".into(), json!(format!("Bearer {t}")));
                        i += 2;
                    }
                    "--env" | "--header" => {
                        let kv = args.get(i + 1).ok_or_else(|| anyhow!("{} needs NAME=VALUE", args[i]))?;
                        let (k, v) = kv.split_once('=').ok_or_else(|| anyhow!("{kv:?} is not NAME=VALUE"))?;
                        if args[i] == "--env" { env.insert(k.into(), json!(v)); } else { headers.insert(k.into(), json!(v)); }
                        i += 2;
                    }
                    "--" => { argv = args[i + 1..].to_vec(); break; }
                    other => bail!("unexpected {other:?}; put the server's command after `--`"),
                }
            }
            if url.is_some() != argv.is_empty() {
                bail!("give either --url URL or, after `--`, the command that starts the server");
            }
            let spec = match url {
                Some(u) => { let mut s = json!({"url": u}); if !headers.is_empty() { s["headers"] = Value::Object(headers); } s }
                None => { let mut s = json!({"command": argv[0], "args": argv[1..]}); if !env.is_empty() { s["env"] = Value::Object(env); } s }
            };
            let mut all = known.clone();
            all.insert(name.clone(), spec.clone());
            crate::config::save_setting("mcp_servers", Value::Object(all))?;
            println!("Added {name}: {}\nNew sessions are told about it; `flash mcp tools {name}` checks that it answers.", describe(&spec));
            if let (Some(u), None) = (spec["url"].as_str(), spec.get("headers")) {
                if asks_to_sign_in(u) {
                    println!("{name} asks you to sign in: run `flash mcp login {name}` (it opens the browser).");
                }
            }
            Ok(0)
        }
        "remove" => {
            let name = args.get(1).ok_or_else(|| anyhow!("usage: flash mcp remove NAME"))?;
            if !known.contains_key(name) {
                bail!("no MCP server is called {name:?}");
            }
            let mut all = known.clone();
            let spec = all.remove(name);
            crate::config::save_setting("mcp_servers", Value::Object(all))?;
            if let Some(u) = spec.as_ref().and_then(|s| s["url"].as_str()) {
                if !known.iter().any(|(n, s)| n != name && s["url"].as_str() == Some(u)) {
                    auth::forget(u)?;
                }
            }
            println!("Removed {name}.");
            Ok(0)
        }
        "login" | "logout" => {
            let name = args.get(1).ok_or_else(|| anyhow!("usage: flash mcp {action} NAME"))?;
            let spec = known.get(name).ok_or_else(|| anyhow!("no MCP server is called {name:?}"))?;
            let url = spec["url"].as_str().ok_or_else(|| anyhow!("{name} is started with a command, not reached by URL: it needs no sign-in"))?;
            if action == "login" {
                auth::login(name, spec)?;
                println!("Check it with `flash mcp tools {name}`.");
            } else if auth::forget(url)? {
                println!("Signed out of {name}.");
            } else {
                println!("{name} was not signed in.");
            }
            Ok(0)
        }
        "tools" | "call" => {
            let name = args.get(1).ok_or_else(|| anyhow!("usage: flash mcp {action} SERVER ..."))?;
            let spec = known.get(name).ok_or_else(|| {
                let list = known.keys().cloned().collect::<Vec<_>>().join(", ");
                anyhow!("no MCP server is called {name:?}{}", if list.is_empty() { "; none is set up (`flash mcp add`)".into() } else { format!("; there are: {list}") })
            })?;
            let mut c = Client::open(spec)?;
            if action == "tools" {
                let tools = c.tools()?;
                match args.get(2) {
                    Some(t) => {
                        let tool = tools.iter().find(|x| x["name"] == json!(t)).ok_or_else(|| anyhow!("{name} has no tool {t:?}"))?;
                        println!("{}", serde_json::to_string_pretty(tool)?);
                    }
                    None => {
                        for t in &tools {
                            let d = t["description"].as_str().unwrap_or("").lines().next().unwrap_or("");
                            println!("{}  {}", t["name"].as_str().unwrap_or(""), d.chars().take(160).collect::<String>());
                        }
                        if tools.is_empty() {
                            println!("{name} offers no tools.");
                        }
                    }
                }
                return Ok(0);
            }
            let tool = args.get(2).ok_or_else(|| anyhow!("usage: flash mcp call SERVER TOOL '<JSON arguments>'"))?;
            let raw = match args.get(3).map(|s| s.as_str()) {
                Some("-") => { let mut s = String::new(); std::io::Read::read_to_string(&mut std::io::stdin(), &mut s)?; s }
                Some(s) => s.to_string(),
                None => "{}".into(),
            };
            let arguments: Value = serde_json::from_str(&raw).map_err(|e| anyhow!("the arguments are not JSON ({e})"))?;
            let r = c.call(tool, arguments)?;
            println!("{}", result_text(&r));
            Ok(if r["isError"] == json!(true) { 1 } else { 0 })
        }
        other => bail!("unknown mcp action {other:?}: list, add, remove, login, logout, tools, call"),
    }
}
