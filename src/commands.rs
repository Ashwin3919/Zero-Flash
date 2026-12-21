//! Subcommands: sessions, trace, stats, models, doctor, check, gc, update (mcp, acp and web have their own files).

use crate::config::{flash_home, read_object, Config};
use crate::meter::commas;
use crate::provider::{self, Request};
use anyhow::{anyhow, bail, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

pub fn sessions_dir() -> PathBuf {
    flash_home().join("sessions")
}

/// All sessions, newest first.
pub fn all_sessions() -> Vec<PathBuf> {
    let mut v: Vec<PathBuf> = std::fs::read_dir(sessions_dir())
        .map(|d| d.flatten().map(|e| e.path()).filter(|p| p.join("transcript.json").exists()).collect())
        .unwrap_or_default();
    v.sort();
    v.reverse();
    v
}

/// A session by path, full id or id prefix (newest match).
pub fn find_session(id: &str) -> Result<PathBuf> {
    let p = PathBuf::from(id);
    if p.join("transcript.json").exists() {
        return Ok(p);
    }
    let matches: Vec<PathBuf> = all_sessions()
        .into_iter()
        .filter(|s| s.file_name().map(|n| n.to_string_lossy().starts_with(id) || n.to_string_lossy().ends_with(id)).unwrap_or(false))
        .collect();
    matches.into_iter().next().ok_or_else(|| anyhow!("no session matches {id:?} (see `flash sessions`)"))
}

pub fn is_sub(dir: &Path) -> bool {
    let m = meta(dir);
    m["subagent"] == json!(true) || m.get("parent").map(|p| !p.is_null()).unwrap_or(false)
}

pub fn meta(dir: &Path) -> Value {
    std::fs::read(dir.join(".state/meta.json")).ok().and_then(|r| serde_json::from_slice(&r).ok()).unwrap_or(json!({}))
}

pub fn workdir_of(dir: &Path) -> String {
    read_object(&dir.join("config.json")).ok().and_then(|c| c.get("workdir").and_then(|w| w.as_str()).map(String::from)).unwrap_or_default()
}

/// The session's title: the one given with /rename, else the start of its first message.
pub fn title(dir: &Path) -> String {
    if let Some(t) = meta(dir)["title"].as_str() {
        return t.to_string();
    }
    let task = std::fs::read_to_string(dir.join("task.md")).unwrap_or_default();
    let line = task.lines().find(|l| !l.trim().is_empty()).unwrap_or("(no message yet)");
    line.chars().take(70).collect()
}

fn cost_of(m: &Value) -> String {
    if m["cost_known"] == json!(false) || m["model_calls"].as_u64().unwrap_or(0) == 0 { "-".into() } else { format!("${:.2}", m["cost_usd"].as_f64().unwrap_or(0.0)) }
}

pub fn session_line(d: &Path) -> String {
    let m = meta(d);
    format!("{}  {:>3} turns  {:>8}  {}", d.file_name().unwrap().to_string_lossy(), m["turn"].as_u64().unwrap_or(0), cost_of(&m), title(d))
}

// ---- sessions --------------------------------------------------------------------------------------------------- //

pub fn cmd_sessions(args: &[String]) -> Result<i32> {
    let action = args.iter().find(|a| !a.starts_with('-')).map(|s| s.as_str()).unwrap_or("list");
    match action {
        "list" => {
            let all = args.iter().any(|a| a == "--all" || a == "-a");
            let subs = args.iter().any(|a| a == "--subagents");
            let cwd = std::env::current_dir()?.display().to_string();
            let list: Vec<PathBuf> = all_sessions().into_iter().filter(|d| (all || workdir_of(d) == cwd) && (subs || !is_sub(d))).collect();
            if list.is_empty() {
                println!("No sessions{}. `flash sessions --all` lists every folder's.", if all { "" } else { " in this folder" });
            }
            for d in list.iter().take(200) {
                println!("{}{}", session_line(d), if all { format!("  [{}]", workdir_of(d)) } else { String::new() });
            }
            Ok(0)
        }
        "show" => {
            let d = find_session(args.get(1).ok_or_else(|| anyhow!("usage: flash sessions show ID"))?)?;
            let m = meta(&d);
            println!("{}\n  title     {}\n  folder    {}\n  status    {}\n  turns     {}\n  tokens    in {} (cached {}) out {}\n  cost      {}\n  path      {}",
                d.file_name().unwrap().to_string_lossy(), title(&d), workdir_of(&d), m["status"].as_str().unwrap_or("?"),
                m["turn"].as_u64().unwrap_or(0), commas(m["input_tokens"].as_u64().unwrap_or(0)), commas(m["cached_tokens"].as_u64().unwrap_or(0)),
                commas(m["output_tokens"].as_u64().unwrap_or(0)), cost_of(&m), d.display());
            Ok(0)
        }
        "export" => {
            let d = find_session(args.get(1).ok_or_else(|| anyhow!("usage: flash sessions export ID [FILE.md|FILE.html]"))?)?;
            let out = args.get(2).map(PathBuf::from).unwrap_or_else(|| PathBuf::from(format!("{}.html", d.file_name().unwrap().to_string_lossy())));
            export(&d, &out)?;
            println!("Saved {}", out.display());
            Ok(0)
        }
        "delete" | "rm" => {
            let d = find_session(args.get(1).ok_or_else(|| anyhow!("usage: flash sessions delete ID"))?)?;
            if !d.starts_with(sessions_dir()) {
                bail!("only sessions under {} are deleted here", sessions_dir().display());
            }
            std::fs::remove_dir_all(&d)?;
            let _ = std::fs::remove_dir_all(crate::trace::dir_for(&d));
            println!("Deleted {}", d.file_name().unwrap().to_string_lossy());
            Ok(0)
        }
        other => bail!("unknown sessions action {other:?}: list [--all] [--subagents], show, export, delete"),
    }
}

// ---- export ----------------------------------------------------------------------------------------------------- //

/// The conversation as (role, text) pairs, tool calls with their command and output.
pub fn conversation(items: &[Value]) -> Vec<(String, String)> {
    let mut out = vec![];
    for m in items {
        let role = m["role"].as_str().unwrap_or("");
        let mut push = |r: &str, t: String| {
            if !t.trim().is_empty() {
                out.push((r.to_string(), t));
            }
        };
        match role {
            "tool" => push("tool", m["content"].as_str().unwrap_or("").to_string()),
            "system" => {}
            _ => {
                if let Some(s) = m["content"].as_str() {
                    if !s.starts_with("[harness]") {
                        push(role, s.to_string());
                    }
                }
                for b in m["content"].as_array().into_iter().flatten() {
                    match b["type"].as_str() {
                        Some("text") => {
                            let t = b["text"].as_str().unwrap_or("");
                            if !t.starts_with("[harness]") {
                                push(role, t.to_string());
                            }
                        }
                        Some("tool_use") => push("call", format!("{}\n$ {}", b["input"]["description"].as_str().unwrap_or(""), b["input"]["command"].as_str().unwrap_or(""))),
                        Some("tool_result") => push("tool", crate::compaction::text(&b["content"]) + b["content"].as_str().unwrap_or("")),
                        Some("image") => push(role, "[image]".into()),
                        _ => {}
                    }
                }
                for c in m["tool_calls"].as_array().into_iter().flatten() {
                    let a: Value = serde_json::from_str(c["function"]["arguments"].as_str().unwrap_or("{}")).unwrap_or(json!({}));
                    push("call", format!("{}\n$ {}", a["description"].as_str().unwrap_or(""), a["command"].as_str().unwrap_or("")));
                }
            }
        }
    }
    // the context block in front of the first message is setup, not conversation
    if let Some((r, t)) = out.first_mut() {
        if r == "user" && t.starts_with("<context>") {
            if let Some(i) = t.find("</context>") {
                *t = t[i + 10..].trim_start().to_string();
            }
        }
    }
    out
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

pub fn export(dir: &Path, out: &Path) -> Result<()> {
    let items = crate::session::parse_items(&std::fs::read(dir.join("transcript.json"))?)?;
    let conv = conversation(&items);
    let m = meta(dir);
    let t = title(dir);
    let html = out.extension().map(|e| e == "html" || e == "htm").unwrap_or(false);
    let mut s = String::new();
    if html {
        s += &format!("<!doctype html><meta charset=utf-8><meta name=viewport content=\"width=device-width,initial-scale=1\"><title>{}</title>\
<style>:root{{--bg:#fff;--fg:#1d1d1f;--mute:#6e6e73;--card:#f5f5f7;--acc:#0a7ea4}}@media(prefers-color-scheme:dark){{:root{{--bg:#111;--fg:#eee;--mute:#999;--card:#1c1c1e;--acc:#4fc3f7}}}}\
body{{background:var(--bg);color:var(--fg);font:15px/1.55 -apple-system,system-ui,sans-serif;max-width:860px;margin:0 auto;padding:24px 16px}}\
.m{{margin:14px 0;white-space:pre-wrap;word-wrap:break-word}}.user{{background:var(--card);padding:10px 14px;border-radius:10px}}\
.call,.tool{{font:12.5px/1.45 ui-monospace,Menlo,monospace;color:var(--mute);border-left:2px solid var(--acc);padding-left:10px;max-height:340px;overflow:auto}}\
small{{color:var(--mute)}}</style><h1>{}</h1><small>{} · {} turns · {}</small>", esc(&t), esc(&t), esc(&workdir_of(dir)), m["turn"].as_u64().unwrap_or(0), cost_of(&m));
        for (r, text) in conv {
            let shown: String = if r == "tool" && text.chars().count() > 4000 { text.chars().take(4000).collect::<String>() + "\n…" } else { text };
            s += &format!("<div class=\"m {r}\">{}</div>", esc(&shown));
        }
    } else {
        s += &format!("# {t}\n\n{} · {} turns · {}\n\n", workdir_of(dir), m["turn"].as_u64().unwrap_or(0), cost_of(&m));
        for (r, text) in conv {
            match r.as_str() {
                "user" => s += &format!("## You\n\n{text}\n\n"),
                "assistant" => s += &format!("## Model\n\n{text}\n\n"),
                "call" => s += &format!("```bash\n# {text}\n```\n\n"),
                _ => {
                    let shown: String = text.chars().take(2000).collect();
                    s += &format!("```\n{shown}\n```\n\n");
                }
            }
        }
    }
    std::fs::write(out, s)?;
    Ok(())
}

// ---- trace ------------------------------------------------------------------------------------------------------ //

pub fn cmd_trace(args: &[String]) -> Result<i32> {
    let d = match args.first() {
        Some(id) => find_session(id)?,
        None => all_sessions().into_iter().next().ok_or_else(|| anyhow!("no sessions yet"))?,
    };
    let tdir = crate::trace::dir_for(&d);
    if let Some(n) = args.get(1) {
        let n: u64 = n.parse().map_err(|_| anyhow!("usage: flash trace [SESSION] [N]"))?;
        for kind in ["request", "response"] {
            let p = tdir.join(format!("{n:04}.{kind}.json"));
            let text = if kind == "request" && p.exists() {
                serde_json::to_string_pretty(&crate::trace::read_request(&tdir, n)?)?
            } else {
                std::fs::read_to_string(&p).unwrap_or_else(|_| "(none)".into())
            };
            println!("=== {kind} {}\n{text}", p.display());
        }
        return Ok(0);
    }
    println!("{}  ({})", d.file_name().unwrap().to_string_lossy(), tdir.display());
    let mut files: Vec<PathBuf> = std::fs::read_dir(&tdir).map(|r| r.flatten().map(|e| e.path()).collect()).unwrap_or_default();
    files.retain(|p| p.to_string_lossy().ends_with(".request.json"));
    files.sort();
    for f in files {
        let req: Value = serde_json::from_slice(&std::fs::read(&f)?).unwrap_or(json!({}));
        let n = req["n"].as_u64().unwrap_or(0);
        let resp: Value = std::fs::read(tdir.join(format!("{n:04}.response.json"))).ok().and_then(|r| serde_json::from_slice(&r).ok()).unwrap_or(json!({}));
        let msgs = req["body"]["messages"].as_array().map_or(0, Vec::len) as u64 + req["previous_messages"].as_u64().unwrap_or(0);
        let detail = if resp["ok"] == json!(true) {
            format!("ok  in {:>8}  cached {:>8}  out {:>6}  {:5.1}s", commas(resp["usage"]["input"].as_u64().unwrap_or(0)),
                commas(resp["usage"]["cached"].as_u64().unwrap_or(0)), commas(resp["usage"]["output"].as_u64().unwrap_or(0)), resp["latency_s"].as_f64().unwrap_or(0.0))
        } else {
            let e = resp["error"].as_str().map(String::from).unwrap_or_else(|| resp["error"].to_string());
            format!("failed {}{}", resp["status"].as_u64().map(|s| format!("HTTP {s} ")).unwrap_or_default(), e.chars().take(90).collect::<String>())
        };
        println!("{n:>4}  turn {:>3}  {:<10} {msgs:>4} msgs  {detail}", req["turn"].as_u64().unwrap_or(0), req["purpose"].as_str().unwrap_or(""));
    }
    Ok(0)
}

// ---- stats ------------------------------------------------------------------------------------------------------ //

pub fn cmd_stats(args: &[String]) -> Result<i32> {
    let mut days = 7.0;
    let by_model = args.iter().any(|a| a == "--by-model");
    if let Some(i) = args.iter().position(|a| a == "--days") {
        days = args.get(i + 1).and_then(|d| d.parse().ok()).ok_or_else(|| anyhow!("--days takes a number"))?;
    }
    let since = crate::session::now() - days * 86400.0;
    let mut groups: std::collections::BTreeMap<String, [f64; 7]> = Default::default();
    for d in all_sessions() {
        let m = meta(&d);
        if m["t0"].as_f64().unwrap_or(0.0) < since {
            continue;
        }
        let key = if by_model {
            read_object(&d.join("config.json")).ok().and_then(|c| c.get("model").and_then(|v| v.as_str()).map(String::from)).unwrap_or_default()
        } else {
            "all models".into()
        };
        let g = groups.entry(key).or_default();
        let n = |k: &str| m[k].as_f64().unwrap_or(0.0);
        for (i, v) in [1.0, n("turn"), n("input_tokens"), n("cached_tokens"), n("output_tokens"), if m["cost_known"] == json!(false) { 0.0 } else { n("cost_usd") }, n("tool_calls")].iter().enumerate() {
            g[i] += v;
        }
    }
    println!("Token use in the last {days} days (flash sessions)");
    if groups.is_empty() {
        println!("Nothing recorded in this period.");
    }
    for (k, g) in groups {
        let c = |x: f64| commas(x as u64);
        println!("  {k}\n    {} sessions · {} turns · {} tool calls\n    input {} (cached {}, {:.0}%) · output {}\n    cost ${:.4} (only what the service reported)",
            c(g[0]), c(g[1]), c(g[6]), c(g[2]), c(g[3]), if g[2] > 0.0 { g[3] / g[2] * 100.0 } else { 0.0 }, c(g[4]), g[5]);
    }
    Ok(0)
}

// ---- models / check --------------------------------------------------------------------------------------------- //

pub fn user_config(overrides: &serde_json::Map<String, Value>) -> Config {
    let mut cfg = Config::default();
    cfg.merge(&read_object(&flash_home().join("config.json")).unwrap_or_default());
    cfg.merge(overrides);
    cfg
}

pub fn list_models(cfg: &Config) -> Result<Vec<String>> {
    let p = provider::get(&cfg.str("provider").unwrap_or_else(|| "anthropic".into()))?;
    let base = provider::api_base(cfg, p.as_ref());
    let key = provider::key_env(cfg, p.as_ref()).and_then(|e| provider::key_value(&e));
    let agent = ureq::AgentBuilder::new().timeout(std::time::Duration::from_secs(30)).try_proxy_from_env(true).build();
    let (url, mut r) = if p.name() == "anthropic" {
        let url = format!("{}/v1/models?limit=1000", base.trim_end_matches('/'));
        let r = agent.get(&url).set("anthropic-version", "2023-06-01");
        (url.clone(), if let Some(k) = &key { r.set("x-api-key", k) } else { r })
    } else {
        let url = format!("{}/models", base.trim_end_matches('/'));
        (url.clone(), agent.get(&url))
    };
    if p.name() != "anthropic" {
        if let Some(k) = &key {
            r = r.set("Authorization", &format!("Bearer {k}"));
        }
    }
    let body: Value = match r.call() {
        Ok(resp) => serde_json::from_str(&resp.into_string()?)?,
        Err(ureq::Error::Status(c, resp)) => bail!("{url}: HTTP {c}: {}", provider::error_message(&resp.into_string().unwrap_or_default())),
        Err(e) => bail!("{url}: {e}"),
    };
    let mut ids: Vec<String> = body["data"].as_array().into_iter().flatten().filter_map(|m| m["id"].as_str().map(String::from)).collect();
    ids.sort();
    Ok(ids)
}

pub fn cmd_models(args: &[String], overrides: &serde_json::Map<String, Value>) -> Result<i32> {
    let cfg = user_config(overrides);
    let ids = list_models(&cfg)?;
    let filter = args.iter().find(|a| !a.starts_with('-')).map(|s| s.to_lowercase());
    for id in ids.iter().filter(|i| filter.as_ref().map(|f| i.to_lowercase().contains(f)).unwrap_or(true)) {
        let mark = if *id == cfg.model() { "  ← default" } else { "" };
        println!("{id}{mark}");
    }
    Ok(0)
}

/// A tiny live run: one request without tools.
pub fn cmd_check(overrides: &serde_json::Map<String, Value>) -> Result<i32> {
    let cfg = user_config(overrides);
    let p = provider::get(&cfg.str("provider").unwrap_or_else(|| "anthropic".into()))?;
    println!("provider {} · model {} · {}", p.name(), cfg.model(), provider::api_base(&cfg, p.as_ref()));
    println!("key: {}", match provider::key_env(&cfg, p.as_ref()) {
        Some(e) => format!("{e} {}", provider::key_state(&e)),
        None => "none (no api_key_env for this address)".into(),
    });
    match check_connection(&cfg) {
        Ok(line) => {
            println!("{line}");
            Ok(0)
        }
        Err(msg) => {
            println!("FAILED: {msg}");
            Ok(1)
        }
    }
}

/// One live request to the configured model: "ok in 1.2s · reply ..." or why it failed.
pub fn check_connection(cfg: &Config) -> std::result::Result<String, String> {
    let mut p = provider::get(&cfg.str("provider").unwrap_or_else(|| "anthropic".into())).map_err(|e| e.to_string())?;
    let key = provider::key_env(cfg, p.as_ref()).and_then(|e| provider::key_value(&e));
    let items = vec![p.user("Reply with exactly: OK")];
    let cancel = AtomicBool::new(false);
    let mut text = String::new();
    let mut on = |thinking: bool, t: &str| {
        if !thinking {
            text.push_str(t)
        }
    };
    let t0 = std::time::Instant::now();
    let mut req = Request { cfg, prompt: "You are a connectivity check.", items: &items, tools: &[], key: key.as_deref(), cancel: &cancel, on_text: &mut on, sent: None };
    match p.send(&mut req) {
        Ok(r) => Ok(format!("ok in {:.1}s · reply {:?} · {} in / {} out tokens", t0.elapsed().as_secs_f64(), text.trim(), r.usage.input, r.usage.output)),
        Err(e) => Err(match e {
            provider::SendError::Http { status, body, .. } => format!("HTTP {status}: {}", provider::error_message(&body)),
            provider::SendError::Stream { body, .. } => provider::error_message(&body),
            provider::SendError::Interrupted(m) | provider::SendError::Network(m) => m,
            provider::SendError::Cancelled => "cancelled".into(),
        }),
    }
}

// ---- doctor ----------------------------------------------------------------------------------------------------- //

/// One line of `flash doctor`: whether it passed, what was checked, and how to fix it when it did not.
pub struct Check {
    pub ok: bool,
    pub what: String,
    pub fix: String,
}

/// The offline checks of `flash doctor`, in order.
pub fn doctor_checks(overrides: &serde_json::Map<String, Value>) -> Vec<Check> {
    let mut v = vec![];
    let mut line = |ok: bool, what: String, fix: &str| v.push(Check { ok, what, fix: fix.to_string() });
    let home = flash_home();
    let cfg_path = home.join("config.json");
    match read_object(&cfg_path) {
        Ok(_) => line(true, format!("{} is valid JSON", cfg_path.display()), ""),
        Err(e) => line(false, format!("{}: {e}", cfg_path.display()),
            "Fix the JSON in that file by hand (a missing comma or quote is the usual cause), or move it away and run /config to write a new one."),
    }
    let cfg = user_config(overrides);
    let pname = cfg.str("provider").unwrap_or_else(|| "anthropic".into());
    match provider::get(&pname) {
        Ok(p) => {
            line(true, format!("provider {pname}, model {}", cfg.model()), "");
            let base = provider::api_base(&cfg, p.as_ref());
            line(!base.is_empty(), format!("api_base {}", if base.is_empty() { "(not set: openai-chat needs one)" } else { &base }),
                "Run /config, choose Endpoint, and pick your service (or enter the endpoint's URL).");
            match provider::key_env(&cfg, p.as_ref()) {
                Some(e) => {
                    let fix = format!("Run /config and choose API key to save it, or set it in your shell: export {e}=…");
                    line(provider::key_value(&e).is_some(), format!("API key {e} {}", provider::key_state(&e)), &fix)
                }
                None => line(true, "no API key variable for this address (sent without a key)".into(), ""),
            }
        }
        Err(e) => line(false, e.to_string(), "Run /config and choose Endpoint: it sets a provider flash knows."),
    }
    for tool in ["bash", "git"] {
        let found = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).any(|d| d.join(tool).is_file())).unwrap_or(false);
        let fix = format!("Install {tool} (macOS: `xcode-select --install`; Linux: your package manager) and make sure it is on PATH.");
        line(found, format!("{tool} {}", if found { "found" } else { "not found on PATH" }), &fix);
    }
    let probe = home.join(".doctor-probe");
    let writable = std::fs::create_dir_all(&home).and_then(|_| std::fs::write(&probe, b"x")).is_ok();
    let _ = std::fs::remove_file(&probe);
    let fix = format!("Make {} writable by you: `chmod u+rwx {}` (or check who owns it).", home.display(), home.display());
    line(writable, format!("{} is writable", home.display()), &fix);
    let n = all_sessions().len();
    line(true, format!("{n} sessions in {}", sessions_dir().display()), "");
    let mcp = crate::mcp::server_names();
    line(true, format!("MCP servers: {}", if mcp.is_empty() { "none".into() } else { mcp.join(", ") }), "");
    let hooks = read_object(&cfg_path).ok().and_then(|c| c.get("hooks").cloned());
    line(true, format!("hooks: {}", hooks.and_then(|h| h.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>().join(", "))).filter(|s| !s.is_empty()).unwrap_or_else(|| "none".into())), "");
    let skills = std::env::current_dir().map(|d| crate::context::skills(&d)).unwrap_or_default();
    line(true, format!("skills here: {}", if skills.is_empty() { "none".into() } else { skills.iter().map(|s| s.name.clone()).collect::<Vec<_>>().join(", ") }), "");
    v
}

pub fn cmd_doctor(overrides: &serde_json::Map<String, Value>) -> Result<i32> {
    let checks = doctor_checks(overrides);
    for c in &checks {
        crate::tui::print_above(&format!("{} {}\n", if c.ok { "ok  " } else { "FAIL" }, c.what));
    }
    let bad = checks.iter().filter(|c| !c.ok).count();
    crate::tui::print_above(&format!("{}\n", if bad == 0 { "All checks passed (offline; `flash check` makes one live request)." } else { "Some checks failed." }));
    Ok(if bad == 0 { 0 } else { 1 })
}

// ---- gc / update ------------------------------------------------------------------------------------------------ //

fn dir_size(p: &Path) -> u64 {
    std::fs::read_dir(p).map(|r| r.flatten().map(|e| {
        let m = e.metadata();
        if m.as_ref().map(|m| m.is_dir()).unwrap_or(false) { dir_size(&e.path()) } else { m.map(|m| m.len()).unwrap_or(0) }
    }).sum()).unwrap_or(0)
}

pub fn cmd_gc(args: &[String]) -> Result<i32> {
    let older = match args.iter().position(|a| a == "--older-than") {
        Some(i) => Some(args.get(i + 1).and_then(|d| d.trim_end_matches('d').parse::<f64>().ok()).ok_or_else(|| anyhow!("--older-than takes days, e.g. 30"))?),
        None => None,
    };
    let dry = args.iter().any(|a| a == "--dry-run");
    let mut freed = 0;
    let mut removed = vec![];
    let mut remove = |p: &Path, why: &str, freed: &mut u64| {
        *freed += dir_size(p);
        removed.push(format!("{why}: {}", p.display()));
        if !dry {
            let _ = std::fs::remove_dir_all(p);
        }
    };
    if let Some(days) = older {
        let cut = crate::session::now() - days * 86400.0;
        for d in all_sessions() {
            if meta(&d)["t0"].as_f64().unwrap_or(f64::MAX) < cut && meta(&d)["status"] != json!("running") {
                remove(&d, "old session", &mut freed);
            }
        }
    }
    let live: std::collections::HashSet<String> = all_sessions().iter().filter_map(|d| d.file_name().map(|n| n.to_string_lossy().into_owned())).collect();
    for e in std::fs::read_dir(flash_home().join("trace")).map(|r| r.flatten().collect::<Vec<_>>()).unwrap_or_default() {
        let name = e.file_name().to_string_lossy().into_owned();
        // only traces named like a session under ~/.flash/sessions (a --session-dir session lives elsewhere)
        let ours = name.len() == 22 && name.as_bytes()[8] == b'-' && name[..8].bytes().all(|b| b.is_ascii_digit());
        if ours && !live.contains(&name) {
            remove(&e.path(), "trace of a deleted session", &mut freed);
        }
    }
    for e in std::fs::read_dir(flash_home().join("snapshots")).map(|r| r.flatten().collect::<Vec<_>>()).unwrap_or_default() {
        let work = std::fs::read_to_string(e.path().join("work-tree")).unwrap_or_default();
        if work.is_empty() || !Path::new(work.trim()).is_dir() {
            remove(&e.path(), "snapshots of a folder that is gone", &mut freed);
        }
    }
    for r in &removed {
        println!("{}{r}", if dry { "would remove " } else { "removed " });
    }
    println!("{} {:.1} MB{}", if dry { "Would free" } else { "Freed" }, freed as f64 / 1e6,
             if older.is_none() { " (add --older-than DAYS to remove old sessions too)" } else { "" });
    Ok(0)
}

pub fn cmd_update() -> Result<i32> {
    let src = Path::new(env!("CARGO_MANIFEST_DIR"));
    if !src.join("Cargo.toml").exists() {
        bail!("the source this flash was built from ({}) is gone; reinstall from a checkout with `cargo install --path <dir>`", src.display());
    }
    if src.join(".git").exists() {
        println!("$ git -C {} pull --ff-only", src.display());
        let _ = std::process::Command::new("git").arg("-C").arg(src).args(["pull", "--ff-only"]).status();
    }
    println!("$ cargo install --path {} --force", src.display());
    let st = std::process::Command::new("cargo").args(["install", "--path"]).arg(src).arg("--force").status()?;
    Ok(if st.success() { 0 } else { 1 })
}
