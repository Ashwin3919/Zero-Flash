//! `flash acp`: an Agent Client Protocol (v1) agent over newline-delimited JSON-RPC on stdio, for editors (Zed and
//! others). Same loop and tools; the editor gets the model's text, reasoning and each bash call as session updates.

use crate::session::Meta;
use crate::agent::{Agent, Interrupted, Status};
use crate::ui::{Display, Event};
use crate::app::{self, submit, Launch};
use anyhow::Result;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

type Out = Arc<Mutex<std::io::Stdout>>;

fn write(out: &Out, v: Value) {
    let mut o = out.lock().unwrap();
    let _ = writeln!(o, "{v}");
    let _ = o.flush();
}

struct Conv {
    agent: Mutex<Agent>,
    cancel: Arc<AtomicBool>,
    busy: AtomicBool,
}

fn update(out: &Out, sid: &str, u: Value) {
    write(out, json!({"jsonrpc": "2.0", "method": "session/update", "params": {"sessionId": sid, "update": u}}));
}

/// Session events as ACP updates.
fn sink(out: Out, sid: String) -> crate::ui::Sink {
    let mut tool: Option<String> = None;
    let mut n = 0u64;
    Box::new(move |e: &Event| match e {
        Event::Text(t) => update(&out, &sid, json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": t}})),
        Event::Thinking(t) => update(&out, &sid, json!({"sessionUpdate": "agent_thought_chunk", "content": {"type": "text", "text": t}})),
        Event::ToolStart { description, command } => {
            n += 1;
            let id = format!("{sid}-{n}");
            update(&out, &sid, json!({"sessionUpdate": "tool_call", "toolCallId": id,
                "title": if description.is_empty() { "bash".to_string() } else { description.clone() },
                "kind": "execute", "status": "in_progress", "rawInput": {"command": command, "description": description}}));
            tool = Some(id);
        }
        Event::ToolEnd { exit, killed, output, .. } => {
            if let Some(id) = tool.take() {
                let status = if *exit == 0 && !killed { "completed" } else { "failed" };
                update(&out, &sid, json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": status,
                    "content": [{"type": "content", "content": {"type": "text", "text": output}}]}));
            }
        }
        _ => {}
    })
}

fn err(code: i64, msg: &str) -> Value {
    json!({"code": code, "message": msg})
}

type Pending = Arc<Mutex<HashMap<String, std::sync::mpsc::Sender<Value>>>>;

/// Ask the editor (session/request_permission) and wait for its answer.
fn approver(out: Out, pending: Pending, sid: String, cancel: Arc<AtomicBool>) -> crate::permissions::Approver {
    let mut n = 0u64;
    Box::new(move |cmd: &str, why: &str| {
        use crate::permissions::Approval;
        n += 1;
        let id = format!("perm-{sid}-{n}");
        let (tx, rx) = std::sync::mpsc::channel();
        pending.lock().unwrap().insert(id.clone(), tx);
        write(&out, json!({"jsonrpc": "2.0", "id": id, "method": "session/request_permission", "params": {
            "sessionId": sid,
            "toolCall": {"toolCallId": format!("{sid}-ask-{n}"), "title": format!("Run: {}", cmd.chars().take(120).collect::<String>()),
                         "kind": "execute", "status": "pending", "rawInput": {"command": cmd, "reason": why}},
            "options": [{"optionId": "allow", "name": "Allow", "kind": "allow_once"},
                        {"optionId": "always", "name": "Always allow", "kind": "allow_always"},
                        {"optionId": "deny", "name": "Reject", "kind": "reject_once"}]}}));
        let answer = loop {
            match rx.recv_timeout(std::time::Duration::from_millis(200)) {
                Ok(v) => break v,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) if !cancel.load(Ordering::SeqCst) => continue,
                _ => break json!({}),
            }
        };
        pending.lock().unwrap().remove(&id);
        match answer["outcome"]["optionId"].as_str() {
            Some("allow") => Approval::Allow,
            Some("always") => Approval::AllowAlways,
            _ => Approval::Deny,
        }
    })
}

/// A JSON-RPC answer: a result or an error object.
type Answer = std::result::Result<Value, Value>;

/// The agent side of one ACP connection.
struct Server {
    out: Out,
    /// Our own requests (permissions) waiting for the editor's answer, by request id.
    pending: Pending,
    sessions: HashMap<String, Arc<Conv>>,
    overrides: Map<String, Value>,
    initialized: bool,
}

pub fn run(overrides: Map<String, Value>) -> Result<i32> {
    let mut server = Server {
        out: Arc::new(Mutex::new(std::io::stdout())),
        pending: Arc::new(Mutex::new(HashMap::new())),
        sessions: HashMap::new(),
        overrides,
        initialized: false,
    };
    for line in std::io::stdin().lock().lines() {
        let Ok(line) = line else { break };
        if !line.trim().is_empty() {
            server.receive(&line);
        }
    }
    // stdin closed: let running prompts stop
    for c in server.sessions.values() {
        c.cancel.store(true, Ordering::SeqCst);
    }
    Ok(0)
}

impl Server {
    fn receive(&mut self, line: &str) {
        let Ok(msg) = serde_json::from_str::<Value>(line) else {
            write(&self.out, json!({"jsonrpc": "2.0", "id": null, "error": err(-32700, "Parse error")}));
            return;
        };
        let Some(method) = msg.get("method").and_then(|m| m.as_str()) else {
            // an answer to one of our requests (a permission)
            if let Some(tx) = msg["id"].as_str().and_then(|id| self.pending.lock().unwrap().get(id).cloned()) {
                let _ = tx.send(msg.get("result").cloned().unwrap_or(json!({})));
            }
            return;
        };
        let id = msg.get("id").cloned();
        let params = msg.get("params").cloned().unwrap_or(json!({}));
        let answer = match method {
            "initialize" => Some(self.initialize()),
            _ if !self.initialized => Some(Err(err(-32600, "Initialize the connection first."))),
            "session/new" => Some(self.open(&params, false)),
            "session/load" => Some(self.open(&params, true)),
            "session/cancel" => Some(self.cancel(&params)),
            "session/prompt" => self.prompt(id.clone(), &params),
            _ => Some(Err(err(-32601, "Method not found"))),
        };
        if let (Some(id), Some(a)) = (id, answer) {
            respond(&self.out, &id, a);
        }
    }

    fn initialize(&mut self) -> Answer {
        self.initialized = true;
        Ok(json!({"protocolVersion": 1, "agentInfo": {"name": "flash", "version": env!("CARGO_PKG_VERSION")},
            "agentCapabilities": {"loadSession": true, "promptCapabilities": {"image": true, "embeddedContext": true},
                                  "mcpCapabilities": {"http": false, "sse": false}}, "authMethods": []}))
    }

    /// session/new or session/load: open the session and, for a load, replay its conversation.
    fn open(&mut self, params: &Value, load: bool) -> Answer {
        let cwd = PathBuf::from(params["cwd"].as_str().unwrap_or(""));
        if !cwd.is_absolute() || !cwd.is_dir() {
            return Err(err(-32602, "cwd must be an existing absolute directory."));
        }
        let cwd = std::fs::canonicalize(&cwd).unwrap_or(cwd);
        let (dir, sid) = if load {
            let sid = params["sessionId"].as_str().unwrap_or("").to_string();
            let d = crate::commands::find_session(&sid).map_err(|_| err(-32602, "Session not found."))?;
            if crate::commands::workdir_of(&d) != cwd.display().to_string() {
                return Err(err(-32602, "cwd does not match the saved session directory."));
            }
            (d, sid)
        } else {
            let sid = crate::session::new_session_id();
            (crate::commands::sessions_dir().join(&sid), sid)
        };
        if self.sessions.get(&sid).is_some_and(|old| old.busy.load(Ordering::SeqCst)) {
            return Err(err(-32000, "Cannot load a session while a prompt is running."));
        }
        let mut ov = self.overrides.clone();
        ov.insert("workdir".into(), json!(cwd.display().to_string()));
        let cancel = Arc::new(AtomicBool::new(false));
        let ui = Display::headless(sink(self.out.clone(), sid.clone()));
        let launch = Launch { dir: &dir, resuming: load, overrides: &ov, interactive: true };
        let mut agent = app::open_session(&launch, ui, cancel.clone()).map_err(|e| err(-32000, &format!("could not open the session: {e}")))?;
        agent.set_approver(Some(approver(self.out.clone(), self.pending.clone(), sid.clone(), cancel.clone())));
        if load {
            for (role, text) in crate::commands::conversation(agent.items()) {
                let kind = match role.as_str() {
                    "user" => "user_message_chunk",
                    "assistant" => "agent_message_chunk",
                    _ => continue,
                };
                update(&self.out, &sid, json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}}));
            }
        }
        self.sessions.insert(sid.clone(), Arc::new(Conv { agent: Mutex::new(agent), cancel, busy: AtomicBool::new(false) }));
        Ok(if load { json!({}) } else { json!({"sessionId": sid}) })
    }

    fn cancel(&self, params: &Value) -> Answer {
        if let Some(c) = self.sessions.get(params["sessionId"].as_str().unwrap_or("")) {
            // this session's command watches its own flag: another session's keeps running
            c.cancel.store(true, Ordering::SeqCst);
        }
        Ok(json!({}))
    }

    /// session/prompt: the turn runs on its own thread, which answers when it ends (None: no answer yet).
    fn prompt(&self, id: Option<Value>, params: &Value) -> Option<Answer> {
        let sid = params["sessionId"].as_str().unwrap_or("").to_string();
        let Some(conv) = self.sessions.get(&sid).cloned() else {
            return Some(Err(err(-32602, "Unknown sessionId; create or load the session first.")));
        };
        if conv.busy.swap(true, Ordering::SeqCst) {
            return Some(Err(err(-32000, "A prompt is already running in this session.")));
        }
        let (text, images) = prompt_parts(&params["prompt"]);
        let out = self.out.clone();
        std::thread::spawn(move || {
            conv.cancel.store(false, Ordering::SeqCst);
            let stop = {
                let mut agent = conv.agent.lock().unwrap();
                let stop = run_prompt(&mut agent, &out, &sid, &text, &images);
                agent.session.set(Meta::Status, json!("idle"));
                let _ = agent.session.save_meta();
                stop
            };
            conv.busy.store(false, Ordering::SeqCst);
            if let Some(id) = id {
                respond(&out, &id, Ok(json!({"stopReason": stop})));
            }
        });
        None
    }
}

/// Run one prompt; returns the ACP stop reason.
fn run_prompt(agent: &mut Agent, out: &Out, sid: &str, text: &str, images: &[(String, String)]) -> &'static str {
    let say = |t: String| update(out, sid, json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": t}}));
    let _snapshots = match submit(agent, text, images) {
        Ok(snaps) => snaps,
        Err(e) => {
            say(format!("[error: {e}]"));
            return "end_turn";
        }
    };
    match agent.run_turn() {
        Ok(o) => {
            if o.status != Status::Done {
                say(format!("\n[{}: {}]", o.status, o.summary));
            }
            stop_reason(o.status)
        }
        Err(Interrupted) => {
            let _ = agent.interrupted();
            "cancelled"
        }
    }
}

fn stop_reason(status: Status) -> &'static str {
    match status {
        Status::StoppedMaxTurns | Status::StoppedMaxCost => "max_turn_requests",
        Status::StoppedRefusal => "refusal",
        Status::Interrupted => "cancelled",
        Status::Done | Status::Error | Status::ContextFull => "end_turn",
    }
}

fn respond(out: &Out, id: &Value, answer: Answer) {
    let m = match answer {
        Ok(res) => json!({"jsonrpc": "2.0", "id": id, "result": res}),
        Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": e}),
    };
    write(out, m);
}

/// An ACP prompt (content blocks) as text and images.
fn prompt_parts(p: &Value) -> (String, Vec<(String, String)>) {
    let mut text = String::new();
    let mut images = vec![];
    for b in p.as_array().into_iter().flatten() {
        match b["type"].as_str() {
            Some("text") => text.push_str(b["text"].as_str().unwrap_or("")),
            Some("image") => {
                if let (Some(m), Some(d)) = (b["mimeType"].as_str(), b["data"].as_str()) {
                    images.push((m.to_string(), d.to_string()));
                }
            }
            Some("resource") => {
                let r = &b["resource"];
                if let Some(t) = r["text"].as_str() {
                    text.push_str(&format!("\n<file uri=\"{}\">\n{t}\n</file>\n", r["uri"].as_str().unwrap_or("")));
                }
            }
            Some("resource_link") => text.push_str(&format!("\n[{}]({})", b["name"].as_str().unwrap_or("file"), b["uri"].as_str().unwrap_or(""))),
            _ => {}
        }
    }
    (text, images)
}
