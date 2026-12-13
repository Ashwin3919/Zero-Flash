//! `flash web`: the chat in a browser page, served to this machine only (127.0.0.1) and guarded by a random token
//! in the URL. One session; the page streams events over server-sent events. The page's settings view uses
//! /api/settings/* (see websettings.rs).

use crate::session::Meta;
use crate::agent::Agent;
use crate::ui::{Display, Event};
use crate::app::{self, submit, Launch};
use anyhow::Result;
use serde_json::{json, Map, Value};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tiny_http::{Header, Method, Response, Server};

const PAGE: &str = include_str!("web.html");

struct Shared {
    agent: Mutex<Option<Agent>>,
    cancel: Arc<AtomicBool>,
    busy: AtomicBool,
    history: Arc<Mutex<Vec<Value>>>,
    subs: Arc<Mutex<Vec<Sender<String>>>>,
    info: Mutex<Value>,
    overrides: Map<String, Value>,
    asks: Arc<Mutex<std::collections::HashMap<u64, Sender<String>>>>,
}

fn broadcast(history: &Arc<Mutex<Vec<Value>>>, subs: &Arc<Mutex<Vec<Sender<String>>>>, ev: Value) {
    history.lock().unwrap().push(ev.clone());
    let line = format!("data: {ev}\n\n");
    subs.lock().unwrap().retain(|s| s.send(line.clone()).is_ok());
}

fn info_of(a: &Agent) -> Value {
    json!({"session": a.session.dir.file_name().unwrap().to_string_lossy(), "model": a.cfg.model(), "workdir": a.cfg.workdir().display().to_string(),
           "status": a.status_line().get(10..).unwrap_or(""), "title": crate::commands::title(&a.session.dir),
           "effort": a.cfg.str("reasoning_effort"), "permissions": a.cfg.str("permissions").unwrap_or_else(|| "auto".into()),
           "sandbox": a.cfg.str("sandbox").unwrap_or_else(|| "off".into())})
}

fn open_agent(sh: &Shared, dir: &std::path::Path, resuming: bool) -> Result<()> {
    let (h, s) = (sh.history.clone(), sh.subs.clone());
    let ui = Display::headless(Box::new(move |e: &Event| broadcast(&h, &s, e.to_json())));
    let mut agent = app::open_session(&Launch { dir, resuming, overrides: &sh.overrides, interactive: true }, ui, sh.cancel.clone())?;
    // approvals: an event to the page, the answer from POST /api/approve
    let (h, s, asks, cancel) = (sh.history.clone(), sh.subs.clone(), sh.asks.clone(), sh.cancel.clone());
    let mut n = 0u64;
    agent.set_approver(Some(Box::new(move |cmd: &str, why: &str| {
        use crate::permissions::Approval;
        n += 1;
        let (tx, rx) = channel();
        asks.lock().unwrap().insert(n, tx);
        broadcast(&h, &s, json!({"type": "permission", "id": n, "command": cmd, "reason": why}));
        let answer = loop {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(a) => break a,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) if !cancel.load(Ordering::SeqCst) => continue,
                _ => break "deny".to_string(),
            }
        };
        asks.lock().unwrap().remove(&n);
        broadcast(&h, &s, json!({"type": "permission_answered", "id": n, "answer": answer}));
        match answer.as_str() { "allow" => Approval::Allow, "always" => Approval::AllowAlways, _ => Approval::Deny }
    })));
    let mut hist = vec![];
    for (role, text) in crate::commands::conversation(agent.items()) {
        hist.push(json!({"type": "history", "role": role, "text": text}));
    }
    *sh.history.lock().unwrap() = hist;
    *sh.info.lock().unwrap() = info_of(&agent);
    *sh.agent.lock().unwrap() = Some(agent);
    broadcast(&sh.history, &sh.subs, json!({"type": "reload"}));
    Ok(())
}

/// A JSON request body (at most `limit` bytes); anything else is an empty object.
fn body_json(req: &mut tiny_http::Request, limit: u64) -> Value {
    let mut body = String::new();
    let _ = req.as_reader().take(limit).read_to_string(&mut body);
    serde_json::from_str(&body).unwrap_or(json!({}))
}

/// The answer of a settings call: the value, or {"ok": false, "error"} with status 400.
fn settings_reply(r: Result<Value>) -> Response<std::io::Cursor<Vec<u8>>> {
    let (v, code) = match r {
        Ok(v) => (json!({"ok": true, "data": v}), 200),
        Err(e) => (json!({"ok": false, "error": format!("{e:#}")}), 400),
    };
    Response::from_string(v.to_string()).with_header(header("Content-Type", "application/json")).with_status_code(code)
}

fn header(k: &str, v: &str) -> Header {
    Header::from_bytes(k.as_bytes(), v.as_bytes()).unwrap()
}

pub fn run(dir: PathBuf, resuming: bool, overrides: Map<String, Value>, port: u16, open: bool) -> Result<i32> {
    let token = &crate::session::sha(format!("{}{}", crate::session::now(), std::process::id()).as_bytes())[..32];
    let server = Server::http(("127.0.0.1", port)).map_err(|e| anyhow::anyhow!("could not listen on 127.0.0.1:{port}: {e}"))?;
    let addr = server.server_addr().to_ip().map(|a| a.port()).unwrap_or(port);
    let sh = Arc::new(Shared {
        agent: Mutex::new(None),
        cancel: Arc::new(AtomicBool::new(false)),
        busy: AtomicBool::new(false),
        history: Arc::new(Mutex::new(vec![])),
        subs: Arc::new(Mutex::new(vec![])),
        info: Mutex::new(json!({})),
        overrides,
        asks: Arc::new(Mutex::new(Default::default())),
    });
    open_agent(&sh, &dir, resuming)?;
    let url = format!("http://127.0.0.1:{addr}/?t={token}");
    eprintln!("flash web: {url}\nsettings: {url}#settings\n(served to this machine only; Ctrl+C stops it)");
    if open {
        let _ = std::process::Command::new(if cfg!(target_os = "macos") { "open" } else { "xdg-open" }).arg(&url).spawn();
    }
    for mut req in server.incoming_requests() {
        let full = req.url().to_string();
        let (path, query) = full.split_once('?').unwrap_or((&full, ""));
        let path = path.to_string();
        let given = query.split('&').find_map(|kv| kv.strip_prefix("t=")).map(String::from)
            .or_else(|| req.headers().iter().find(|h| h.field.equiv("X-Token")).map(|h| h.value.to_string()));
        if given.as_deref() != Some(token) {
            let _ = req.respond(Response::from_string("forbidden: open the link flash printed").with_status_code(403));
            continue;
        }
        let json_resp = |v: Value| Response::from_string(v.to_string()).with_header(header("Content-Type", "application/json"));
        match (req.method(), path.as_str()) {
            (Method::Get, "/") => {
                let page = PAGE.replace("__TOKEN__", token);
                let _ = req.respond(Response::from_string(page).with_header(header("Content-Type", "text/html; charset=utf-8")));
            }
            (Method::Get, "/api/state") => {
                let v = json!({"info": *sh.info.lock().unwrap(), "busy": sh.busy.load(Ordering::SeqCst), "history": *sh.history.lock().unwrap()});
                let _ = req.respond(json_resp(v));
            }
            (Method::Get, "/api/events") => {
                let (tx, rx) = channel();
                sh.subs.lock().unwrap().push(tx);
                std::thread::spawn(move || {
                    // Written by hand and flushed per event: a chunked Response would sit in an 8 KB buffer.
                    let mut w = req.into_writer();
                    let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n\r\n";
                    if w.write_all(head.as_bytes()).and_then(|_| w.flush()).is_err() {
                        return;
                    }
                    loop {
                        let chunk = match rx.recv_timeout(Duration::from_secs(15)) {
                            Ok(s) => s,
                            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => ": keep-alive\n\n".into(),
                            Err(_) => return,
                        };
                        if w.write_all(chunk.as_bytes()).and_then(|_| w.flush()).is_err() {
                            return; // the page went away
                        }
                    }
                });
            }
            (Method::Post, "/api/send") => {
                let mut body = String::new();
                let _ = req.as_reader().take(1 << 20).read_to_string(&mut body);
                let text = serde_json::from_str::<Value>(&body).ok().and_then(|v| v["text"].as_str().map(String::from)).unwrap_or_default();
                if text.trim().is_empty() || sh.busy.swap(true, Ordering::SeqCst) {
                    let _ = req.respond(json_resp(json!({"ok": false, "error": "busy or empty"})).with_status_code(409));
                    continue;
                }
                broadcast(&sh.history, &sh.subs, json!({"type": "user", "text": text}));
                let sh2 = sh.clone();
                std::thread::spawn(move || {
                    sh2.cancel.store(false, Ordering::SeqCst);
                    let mut guard = sh2.agent.lock().unwrap();
                    let agent = guard.as_mut().unwrap();
                    let images = crate::repl::find_images(&text, &agent.cfg.workdir())
                        .iter().filter_map(|p| crate::provider::load_image(&p.display().to_string(), &agent.cfg.workdir(), 4_000_000).ok()).collect::<Vec<_>>();
                    let done = match submit(agent, &text, &images) {
                        Err(e) => json!({"type": "done", "status": "error", "summary": e.to_string()}),
                        Ok(()) => match agent.run_turn() {
                            Ok(o) => json!({"type": "done", "status": o.status.as_str(), "summary": o.summary}),
                            Err(crate::agent::Interrupted) => {
                                let _ = agent.interrupted();
                                json!({"type": "done", "status": crate::agent::Status::Interrupted.as_str(), "summary": ""})
                            }
                        },
                    };
                    agent.session.set(Meta::Status, json!("idle"));
                    let _ = agent.session.save_meta();
                    *sh2.info.lock().unwrap() = info_of(agent);
                    drop(guard);
                    sh2.busy.store(false, Ordering::SeqCst);
                    broadcast(&sh2.history, &sh2.subs, done);
                });
                let _ = req.respond(json_resp(json!({"ok": true})));
            }
            (Method::Post, "/api/approve") => {
                let mut body = String::new();
                let _ = req.as_reader().take(4096).read_to_string(&mut body);
                let v: Value = serde_json::from_str(&body).unwrap_or(json!({}));
                let id = v["id"].as_u64().unwrap_or(0);
                let answer = v["answer"].as_str().unwrap_or("deny").to_string();
                let ok = sh.asks.lock().unwrap().get(&id).map(|tx| tx.send(answer).is_ok()).unwrap_or(false);
                let _ = req.respond(json_resp(json!({"ok": ok})));
            }
            (Method::Post, "/api/stop") => {
                sh.cancel.store(true, Ordering::SeqCst);
                crate::tool::kill_running();
                let _ = req.respond(json_resp(json!({"ok": true})));
            }
            (Method::Get, "/api/settings") => {
                let _ = req.respond(settings_reply(Ok(crate::websettings::state())));
            }
            (Method::Post, "/api/settings") => {
                let v = body_json(&mut req, 1 << 16);
                let _ = req.respond(settings_reply(crate::websettings::save(&v)));
            }
            (Method::Post, "/api/settings/key") => {
                let v = body_json(&mut req, 1 << 14);
                let _ = req.respond(settings_reply(crate::websettings::save_key(&v)));
            }
            // These two reach the service: answered on their own thread so the page stays responsive.
            (Method::Post, "/api/settings/models") => {
                let v = body_json(&mut req, 1 << 14);
                std::thread::spawn(move || { let _ = req.respond(settings_reply(crate::websettings::models(&v))); });
            }
            (Method::Post, "/api/settings/check") => {
                std::thread::spawn(move || { let _ = req.respond(settings_reply(Ok(crate::websettings::check()))); });
            }
            (Method::Post, "/api/new") => {
                if sh.busy.load(Ordering::SeqCst) {
                    let _ = req.respond(json_resp(json!({"ok": false, "error": "a turn is running"})).with_status_code(409));
                    continue;
                }
                let d = crate::commands::sessions_dir().join(crate::session::new_session_id());
                *sh.agent.lock().unwrap() = None;
                let r = open_agent(&sh, &d, false);
                let _ = req.respond(json_resp(json!({"ok": r.is_ok()})));
            }
            _ => {
                let _ = req.respond(Response::from_string("not found").with_status_code(404));
            }
        }
    }
    Ok(0)
}
