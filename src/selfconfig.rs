//! `flash config`: read and change ~/.flash/config.json, so the agent can change its own settings when asked.
//! Keys are in two groups:
//!   self-service  how Flash works (model, effort, timeouts, ...): the agent may change these without asking
//!   guarded       what Flash is allowed to do (permissions, sandbox, deny lists, cost caps, hooks, ...) and any key
//!                 not listed: the bash gate asks the person every time, in every permissions mode, and never
//!                 remembers an "always allow" for it.
//! A self-service change made by the agent also applies to the running session at once.

use crate::config::{defaults, flash_home, read_object, save_setting, Config};
use anyhow::{bail, Result};
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;

/// Settings the agent may change on its own, with what a value must look like.
pub const SELF_SERVICE: &[(&str, &str)] = &[
    ("model", "a model name"),
    ("reasoning_effort", "low, medium, high, xhigh or max"),
    ("subagent_model", "a model name, or null"),
    ("chore_model", "a model name, or null"),
    ("status_line", "true or false"),
    ("progress_updates", "true or false"),
    ("parallel_tool_calls", "true or false"),
    ("bash_timeout_s", "seconds, 1 to 3600"),
    ("tool_output_max_chars", "1000 to 200000"),
    ("max_retries", "0 to 20"),
];

/// Short names people and models use for a key.
pub fn canonical(key: &str) -> &str {
    match key {
        "effort" => "reasoning_effort",
        "timeout" | "bash_timeout" => "bash_timeout_s",
        other => other,
    }
}

pub fn is_self_service(key: &str) -> bool {
    SELF_SERVICE.iter().any(|(k, _)| *k == key)
}

/// Why `value` is not allowed for a self-service `key`, or None.
pub fn invalid(key: &str, value: &Value) -> Option<String> {
    let int_in = |lo: u64, hi: u64| value.as_u64().filter(|n| (lo..=hi).contains(n)).is_some();
    let ok = match key {
        "model" => value.as_str().map(|s| !s.trim().is_empty() && !s.contains(char::is_whitespace)).unwrap_or(false),
        "subagent_model" | "chore_model" => value.is_null() || value.as_str().map(|s| !s.trim().is_empty()).unwrap_or(false),
        "reasoning_effort" => value.as_str().map(|s| ["low", "medium", "high", "xhigh", "max"].contains(&s)).unwrap_or(false),
        "status_line" | "parallel_tool_calls" | "progress_updates" => value.is_boolean(),
        "bash_timeout_s" => int_in(1, 3600),
        "tool_output_max_chars" => int_in(1000, 200_000),
        "max_retries" => int_in(0, 20),
        _ => true,
    };
    if ok {
        return None;
    }
    let want = SELF_SERVICE.iter().find(|(k, _)| *k == key).map(|(_, w)| *w).unwrap_or("a valid value");
    Some(format!("{key} must be {want}, got {value}"))
}

/// A value as typed: JSON when it parses (true, 30, null, "x"), otherwise the text itself.
pub fn parse_value(raw: &str) -> Value {
    serde_json::from_str(raw).unwrap_or_else(|_| json!(raw))
}

fn config_call() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r#"^(?:\S*/)?flash\s+config\s+(set|unset)\s+["']?([A-Za-z0-9_.-]+)["']?\s*(.*)$"#).unwrap())
}

/// For one command segment that is `flash config set|unset KEY [VALUE]`: (key, value; Null for unset).
pub fn parse_call(segment: &str) -> Option<(String, Value)> {
    let c = config_call().captures(segment.trim())?;
    let key = canonical(&c[2]).to_string();
    let raw = c[3].trim().trim_matches(|ch| ch == '\'' || ch == '"');
    let value = if &c[1] == "unset" { Value::Null } else { parse_value(raw) };
    Some((key, value))
}

/// Why this command must be approved by the person whatever the permissions mode, or None.
/// Covers `flash config set` on a guarded key and any write to a Flash config.json (see permissions::guard).
pub fn guarded_call(segment: &str) -> Option<String> {
    let (key, value) = parse_call(segment)?;
    if !is_self_service(&key) {
        return Some(format!("changes the guarded setting `{key}` (it limits what Flash may do)"));
    }
    if !value.is_null() {
        if let Some(why) = invalid(&key, &value) {
            return Some(format!("sets {why}"));
        }
    }
    None
}

/// After a command ran successfully: apply the self-service settings it saved to the running session.
/// Returns the keys applied.
pub fn apply_live(segments: &[String], cfg: &mut Config) -> Vec<String> {
    let saved = read_object(&flash_home().join("config.json")).unwrap_or_default();
    let mut applied = vec![];
    for seg in segments {
        let Some((key, _)) = parse_call(seg) else { continue };
        if !is_self_service(&key) {
            continue; // guarded keys take effect in the next session
        }
        let v = saved.get(&key).cloned().unwrap_or_else(|| defaults().get(&key).cloned().unwrap_or(Value::Null));
        cfg.set(&key, v);
        applied.push(key);
    }
    applied
}

fn remove_setting(key: &str) -> Result<bool> {
    let path = flash_home().join("config.json");
    let mut cfg = read_object(&path)?;
    let had = cfg.remove(key).is_some();
    if had {
        crate::session::write_json(&path, &Value::Object(cfg))?;
    }
    Ok(had)
}

const USAGE: &str = "usage: flash config [list | keys | get KEY | set KEY VALUE | unset KEY]";

/// `flash config ...`
pub fn cmd_config(words: &[String]) -> Result<i32> {
    let mut w: Vec<&str> = words.iter().map(String::as_str).collect();
    if w.len() >= 2 && ["get", "set", "unset"].contains(&w[0]) {
        w[1] = canonical(w[1]);
    }
    let path = flash_home().join("config.json");
    match w.as_slice() {
        [] | ["list"] => {
            let saved = read_object(&path)?;
            println!("{}", path.display());
            if saved.is_empty() {
                println!("  (nothing saved; built-in defaults apply)");
            }
            let mut keys: Vec<&String> = saved.keys().collect();
            keys.sort();
            for k in keys {
                let tag = if is_self_service(k) { "" } else { "  [guarded]" };
                println!("  {k} = {}{tag}", saved[k]);
            }
            Ok(0)
        }
        ["keys"] => {
            println!("Flash may change these itself when you ask:");
            for (k, want) in SELF_SERVICE {
                println!("  {k:<22} {want}");
            }
            println!("Every other key is guarded: Flash asks you before each change (permissions, deny_commands, sandbox,");
            println!("sandbox_network, extra_dirs, allow_commands, projects, hooks, max_cost_usd, max_turns, provider, ...).");
            Ok(0)
        }
        ["get", key] => {
            let saved = read_object(&path)?;
            let defaults = defaults();
            match (saved.get(*key), defaults.get(*key).filter(|v| !v.is_null())) {
                (Some(v), _) => println!("{v}"),
                (None, Some(v)) => println!("{v} (built-in default)"),
                (None, None) => println!("null (not set)"),
            }
            Ok(0)
        }
        ["set", key, rest @ ..] if !rest.is_empty() => {
            let value = parse_value(&rest.join(" "));
            if is_self_service(key) {
                if let Some(why) = invalid(key, &value) {
                    bail!("{why}; nothing was changed");
                }
            }
            let old = read_object(&path)?.get(*key).cloned().unwrap_or(Value::Null);
            save_setting(key, value.clone())?;
            let note = if is_self_service(key) { "" } else { " (guarded; applies to new sessions)" };
            println!("{key}: {old} -> {value}{note}");
            Ok(0)
        }
        ["unset", key] => {
            let had = remove_setting(key)?;
            println!("{key}: {}", if had { "removed; the default applies" } else { "was not set" });
            Ok(0)
        }
        _ => bail!("{USAGE}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_calls() {
        assert_eq!(guarded_call("flash config set model claude-sonnet-5-5"), None);
        assert_eq!(guarded_call("flash config set reasoning_effort low"), None);
        assert_eq!(guarded_call("/x/target/debug/flash config set status_line false"), None);
        assert_eq!(guarded_call("flash config unset model"), None);
        assert!(guarded_call("flash config set permissions yolo").is_some());
        assert!(guarded_call("flash config set 'deny_commands' []").is_some());
        assert!(guarded_call("flash config unset sandbox").is_some());
        assert!(guarded_call("flash config set made_up_key 1").is_some());
        assert!(guarded_call("flash config set reasoning_effort turbo").is_some()); // invalid value: ask
        assert!(guarded_call("flash config set bash_timeout_s 99999").is_some());
        assert_eq!(guarded_call("flash config list"), None);
        assert_eq!(guarded_call("ls"), None);
    }

    #[test]
    fn parses_values() {
        assert_eq!(parse_call("flash config set status_line false"), Some(("status_line".into(), json!(false))));
        assert_eq!(parse_call("flash config set bash_timeout_s 300"), Some(("bash_timeout_s".into(), json!(300))));
        assert_eq!(parse_call("flash config set model 'claude-haiku-5-5'"), Some(("model".into(), json!("claude-haiku-5-5"))));
        assert_eq!(parse_call("flash config set effort medium"), Some(("reasoning_effort".into(), json!("medium"))));
        assert_eq!(guarded_call("flash config set effort medium"), None);
        assert_eq!(parse_call("flash config unset model"), Some(("model".into(), Value::Null)));
        assert!(invalid("model", &json!("two words")).is_some());
        assert!(invalid("subagent_model", &Value::Null).is_none());
    }
}
