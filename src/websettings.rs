//! The settings page of `flash web`: what `flash setup` and `/config` change, from the browser. Everything goes to
//! ~/.flash/config.json (keys to keys.json, mode 600) through the same helpers the terminal uses. A saved key is
//! never sent back to the page, only whether it is there and its last four characters.

use crate::commands::{check_connection, list_models, user_config};
use crate::config::{save_setting, Config};
use crate::{provider, selfconfig, setup};
use anyhow::{bail, Result};
use serde_json::{json, Map, Value};

pub const PERMISSIONS: &[&str] = &["auto", "ask", "yolo"];
pub const SANDBOX: &[&str] = &["off", "workspace-write", "read-only"];
pub const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

/// "••••a4f2" for a key long enough to keep secret, "••••" otherwise.
pub fn mask(key: &str) -> String {
    let n = key.chars().count();
    if n >= 12 {
        format!("••••{}", key.chars().skip(n - 4).collect::<String>())
    } else {
        "••••".into()
    }
}

/// A variable name for a key: letters, digits and underscores, not starting with a digit.
pub fn valid_env(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !name.starts_with(|c: char| c.is_ascii_digit())
}

fn key_info(env: Option<&str>) -> Value {
    match env {
        None => json!({"env": null, "state": "not needed", "hint": null}),
        Some(e) => json!({"env": e, "state": provider::key_state(e), "hint": provider::key_value(e).map(|k| mask(&k))}),
    }
}

/// The settings now in effect (defaults plus ~/.flash/config.json), and the choices the page offers.
pub fn state() -> Value {
    let cfg = user_config(&Map::new());
    let p = provider::get(&cfg.str("provider").unwrap_or_else(|| "anthropic".into())).ok();
    let env = p.as_ref().and_then(|p| provider::key_env(&cfg, p.as_ref()));
    json!({
        "services": setup::services(),
        "efforts": EFFORTS, "permissions_modes": PERMISSIONS, "sandbox_modes": SANDBOX,
        "current": {
            "service": setup::service_id(&cfg),
            "api_base": cfg.str("api_base"),
            "key": key_info(env.as_deref()),
            "model": cfg.model(),
            "backup_model": cfg.str("backup_model"),
            "chore_model": cfg.str("chore_model"),
            "reasoning_effort": cfg.str("reasoning_effort"),
            "permissions": cfg.str("permissions").unwrap_or_else(|| "auto".into()),
            "sandbox": cfg.str("sandbox").unwrap_or_else(|| "off".into()),
        }
    })
}

/// Save a key under its variable name. The answer says where it is and its masked form, never the key.
pub fn save_key(v: &Value) -> Result<Value> {
    let env = v["env"].as_str().unwrap_or("").trim();
    let key = v["key"].as_str().unwrap_or("").trim();
    if !valid_env(env) {
        bail!("the key's name must be letters, digits and underscores, e.g. MY_API_KEY");
    }
    if key.is_empty() || key.contains(char::is_whitespace) {
        bail!("paste the key itself: one word, no spaces");
    }
    provider::save_key(env, key)?;
    Ok(key_info(Some(env)))
}

/// The connection a request describes: its service, endpoint and key name, checked.
struct Connection {
    provider: &'static str,
    api_base: Option<String>,
    key_env: Option<String>,
}

fn connection(v: &Value) -> Result<Connection> {
    let id = v["service"].as_str().unwrap_or("");
    let Some(svc) = setup::services().into_iter().find(|s| s["id"] == id) else { bail!("unknown service {id:?}") };
    let provider = if svc["provider"] == "anthropic" { "anthropic" } else { "openai-chat" };
    let api_base = match id {
        "anthropic" => None,
        "custom" => {
            let b = v["api_base"].as_str().unwrap_or("").trim().trim_end_matches('/').to_string();
            if !(b.starts_with("http://") || b.starts_with("https://")) || b.contains(char::is_whitespace) {
                bail!("the endpoint must be an http:// or https:// address, e.g. https://host/v1");
            }
            Some(b)
        }
        _ => svc["api_base"].as_str().map(String::from),
    };
    let default_env = svc["key_env"].as_str().unwrap_or("");
    let key_env = if default_env.is_empty() {
        None
    } else {
        let e = v["api_key_env"].as_str().map(str::trim).filter(|e| !e.is_empty()).unwrap_or(default_env);
        if !valid_env(e) {
            bail!("the key's name must be letters, digits and underscores, e.g. MY_API_KEY");
        }
        Some(e.to_string())
    };
    Ok(Connection { provider, api_base, key_env })
}

fn probe(c: &Connection) -> Config {
    let mut cfg = Config::default();
    cfg.set("provider", json!(c.provider));
    if let Some(b) = &c.api_base {
        cfg.set("api_base", json!(b));
    }
    if let Some(e) = &c.key_env {
        cfg.set("api_key_env", json!(e));
    }
    cfg
}

/// The models the service offers, for the pickers.
pub fn models(v: &Value) -> Result<Value> {
    let c = connection(v)?;
    let mut ids = list_models(&probe(&c))?;
    ids.sort();
    Ok(json!({"models": ids, "key": key_info(c.key_env.as_deref())}))
}

fn model_name(v: &Value, what: &str, optional: bool) -> Result<Option<String>> {
    let s = v.as_str().map(str::trim).unwrap_or("");
    if s.is_empty() {
        if optional {
            return Ok(None);
        }
        bail!("choose a {what}");
    }
    if s.contains(char::is_whitespace) {
        bail!("the {what} name has a space in it: {s:?}");
    }
    Ok(Some(s.to_string()))
}

fn one_of(v: &Value, what: &str, allowed: &[&str]) -> Result<String> {
    match v.as_str() {
        Some(s) if allowed.contains(&s) => Ok(s.to_string()),
        _ => bail!("{what} must be one of {}", allowed.join(", ")),
    }
}

/// Check everything first, then save it all as the defaults. Nothing is written when any value is wrong.
pub fn save(v: &Value) -> Result<Value> {
    let c = connection(v)?;
    let choice = setup::Choice {
        provider: c.provider.into(),
        api_base: c.api_base,
        key_env: c.key_env,
        model: model_name(&v["model"], "main model", false)?.unwrap_or_default(),
        backup: model_name(&v["backup_model"], "backup model", true)?,
        cheap: model_name(&v["chore_model"], "cheap model", true)?,
    };
    let effort = one_of(&v["reasoning_effort"], "effort", EFFORTS)?;
    if let Some(why) = selfconfig::invalid("reasoning_effort", &json!(effort)) {
        bail!(why);
    }
    let permissions = one_of(&v["permissions"], "permissions", PERMISSIONS)?;
    let sandbox = one_of(&v["sandbox"], "sandbox", SANDBOX)?;
    setup::save(&choice)?;
    save_setting("reasoning_effort", json!(effort))?;
    save_setting("permissions", json!(permissions))?;
    save_setting("sandbox", json!(sandbox))?;
    Ok(state())
}

/// One live request with the saved settings.
pub fn check() -> Value {
    let cfg = user_config(&Map::new());
    match check_connection(&cfg) {
        Ok(line) => json!({"ok": true, "message": line, "model": cfg.model()}),
        Err(msg) => json!({"ok": false, "message": msg, "model": cfg.model()}),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn masks_keys_and_checks_names() {
        assert_eq!(mask("sk-ant-0123456789abcd"), "••••abcd");
        assert_eq!(mask("short"), "••••", "a short key shows nothing of itself");
        assert!(valid_env("MY_API_KEY") && valid_env("_K2"));
        assert!(!valid_env("") && !valid_env("2KEY") && !valid_env("A B") && !valid_env("A;rm"));
    }

    #[test]
    fn connections_are_checked() {
        let c = connection(&json!({"service": "openrouter"})).unwrap();
        assert_eq!((c.provider, c.api_base.as_deref(), c.key_env.as_deref()),
                   ("openai-chat", Some("https://openrouter.ai/api/v1"), Some("OPENROUTER_API_KEY")));
        let c = connection(&json!({"service": "custom", "api_base": "https://gw.example/v1/", "api_key_env": "GW_KEY"})).unwrap();
        assert_eq!((c.api_base.as_deref(), c.key_env.as_deref()), (Some("https://gw.example/v1"), Some("GW_KEY")));
        assert!(connection(&json!({"service": "ollama"})).unwrap().key_env.is_none(), "Ollama needs no key");
        assert!(connection(&json!({"service": "custom", "api_base": "file:///etc"})).is_err());
        assert!(connection(&json!({"service": "custom", "api_base": "https://x", "api_key_env": "A B"})).is_err());
        assert!(connection(&json!({"service": "nope"})).is_err());
    }

    #[test]
    fn bad_values_are_refused() {
        assert!(model_name(&json!("a b"), "main model", false).is_err());
        assert!(model_name(&json!(""), "main model", false).is_err());
        assert_eq!(model_name(&json!(" "), "backup model", true).unwrap(), None);
        assert!(one_of(&json!("everything"), "sandbox", SANDBOX).is_err());
        assert_eq!(one_of(&json!("ask"), "permissions", PERMISSIONS).unwrap(), "ask");
    }
}
