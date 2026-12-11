//! `flash acp`: an Agent Client Protocol (v1) agent over newline-delimited JSON-RPC on stdio, for editors (Zed and
//! others). Same loop and tools; the editor gets the model's text, reasoning and each bash call as session updates.

use crate::agent::Agent;
use crate::ui::{Display, Event};
use crate::{start_session_with, submit};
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

pub fn run(overrides: Map<String, Value>) -> Result<i32> {
    let out: Out = Arc::new(Mutex::new(std::io::stdout()));
    let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
    let mut sessions: HashMap<String, Arc<Conv>> = HashMap::new();
    let mut initialized = false;
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => {
                write(&out, json!({"jsonrpc": "2.0", "id": null, "error": err(-32700, "Parse error")}));
                continue;
            }
        };
        // an answer to one of our requests (a permission)
        if msg.get("method").is_none() {
            if let Some(id) = msg["id"].as_str() {
                if let Some(tx) = pending.lock().unwrap().get(id) {
                    let _ = tx.send(msg.get("result").cloned().unwrap_or(json!({})));
                }
            }
            continue;
        }
        let method = msg["method"].as_str().unwrap_or("").to_string();
        let id = msg.get("id").cloned();
        let params = msg.get("params").cloned().unwrap_or(json!({}));
        let reply = |r: std::result::Result<Value, Value>| {
            if let Some(id) = &id {
                let m = match r {
                    Ok(res) => json!({"jsonrpc": "2.0", "id": id, "result": res}),
                    Err(e) => json!({"jsonrpc": "2.0", "id": id, "error": e}),
                };
                write(&out, m);
            }
        };
        match method.as_str() {
            "initialize" => {
                initialized = true;
                reply(Ok(json!({"protocolVersion": 1, "agentInfo": {"name": "flash", "version": env!("CARGO_PKG_VERSION")},
                    "agentCapabilities": {"loadSession": true, "promptCapabilities": {"image": true, "embeddedContext": true},
                                          "mcpCapabilities": {"http": false, "sse": false}}, "authMethods": []})));
            }
            _ if !initialized => reply(Err(err(-32600, "Initialize the connection first."))),
            "session/new" | "session/load" => {
                let cwd = PathBuf::from(params["cwd"].as_str().unwrap_or(""));
                if !cwd.is_absolute() || !cwd.is_dir() {
                    reply(Err(err(-32602, "cwd must be an existing absolute directory.")));
                    continue;
                }
                let load = method == "session/load";
                let (dir, sid) = if load {
                    let sid = params["sessionId"].as_str().unwrap_or("").to_string();
                    match crate::commands::find_session(&sid) {
                        Ok(d) if crate::commands::workdir_of(&d) == std::fs::canonicalize(&cwd).unwrap_or(cwd.clone()).display().to_string() => (d, sid),
                        Ok(_) => { reply(Err(err(-32602, "cwd does not match the saved session directory."))); continue; }
                        Err(_) => { reply(Err(err(-32602, "Session not found."))); continue; }
                    }
                } else {
                    let sid = crate::session::new_session_id();
                    (crate::commands::sessions_dir().join(&sid), sid)
                };
                if let Some(old) = sessions.get(&sid) {
                    if old.busy.load(Ordering::SeqCst) {
                        reply(Err(err(-32000, "Cannot load a session while a prompt is running.")));
                        continue;
                    }
                }
                let mut ov = overrides.clone();
                ov.insert("workdir".into(), json!(std::fs::canonicalize(&cwd)?.display().to_string()));
                let cancel = Arc::new(AtomicBool::new(false));
                let ui = Display::headless(sink(out.clone(), sid.clone()));
                match start_session_with(&dir, load, &ov, true, ui, cancel.clone()) {
                    Ok(mut agent) => {
                        agent.approver = Some(approver(out.clone(), pending.clone(), sid.clone(), cancel.clone()));
                        if load {
                            for (role, text) in crate::commands::conversation(&agent.items) {
                                let kind = match role.as_str() { "user" => "user_message_chunk", "assistant" => "agent_message_chunk", _ => continue };
                                update(&out, &sid, json!({"sessionUpdate": kind, "content": {"type": "text", "text": text}}));
                            }
                        }
                        sessions.insert(sid.clone(), Arc::new(Conv { agent: Mutex::new(agent), cancel, busy: AtomicBool::new(false) }));
                        reply(Ok(if load { json!({}) } else { json!({"sessionId": sid}) }));
                    }
                    Err(e) => reply(Err(err(-32000, &format!("could not open the session: {e}")))),
                }
            }
            "session/cancel" => {
                if let Some(c) = sessions.get(params["sessionId"].as_str().unwrap_or("")) {
                    c.cancel.store(true, Ordering::SeqCst);
                    let pg = crate::tool::RUNNING_PGID.load(Ordering::SeqCst);
                    if pg > 0 && c.busy.load(Ordering::SeqCst) {
                        unsafe { libc::killpg(pg, libc::SIGKILL) };
                    }
                }
                reply(Ok(json!({})));
            }
            "session/prompt" => {
                let sid = params["sessionId"].as_str().unwrap_or("").to_string();
                let Some(conv) = sessions.get(&sid).cloned() else {
                    reply(Err(err(-32602, "Unknown sessionId; create or load the session first.")));
                    continue;
                };
                if conv.busy.swap(true, Ordering::SeqCst) {
                    reply(Err(err(-32000, "A prompt is already running in this session.")));
                    continue;
                }
                let (text, images) = prompt_parts(&params["prompt"]);
                let out2 = out.clone();
                let id2 = id.clone();
                std::thread::spawn(move || {
                    conv.cancel.store(false, Ordering::SeqCst);
                    let mut agent = conv.agent.lock().unwrap();
                    let result = submit(&mut agent, &text, &images).map_err(|e| e.to_string()).map(|_| agent.run_turn());
                    let stop = match result {
                        Ok(Ok(o)) => {
                            if o.status != "done" {
                                update(&out2, &sid, json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": format!("\n[{}: {}]", o.status, o.summary)}}));
                            }
                            match o.status { "stopped_max_turns" | "stopped_max_cost" => "max_turn_requests", "stopped_refusal" => "refusal", _ => "end_turn" }
                        }
                        Ok(Err(())) => {
                            let _ = agent.interrupted();
                            "cancelled"
                        }
                        Err(e) => {
                            update(&out2, &sid, json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": format!("[error: {e}]")}}));
                            "end_turn"
                        }
                    };
                    let mut a = agent;
                    a.s.set("status", json!("idle"));
                    let _ = a.s.save_meta();
                    drop(a);
                    conv.busy.store(false, Ordering::SeqCst);
                    if let Some(id) = id2 {
                        write(&out2, json!({"jsonrpc": "2.0", "id": id, "result": {"stopReason": stop}}));
                    }
                });
            }
            _ => reply(Err(err(-32601, "Method not found"))),
        }
    }
    // stdin closed: let running prompts stop
    for c in sessions.values() {
        c.cancel.store(true, Ordering::SeqCst);
    }
    Ok(0)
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
