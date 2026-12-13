//! `flash setup` (also the first run, and `/config` in the chat): the service, its API key, and the default,
//! backup and cheap models, chosen in the interface and saved to ~/.flash/config.json (the key to keys.json).

use crate::commands;
use crate::config::{flash_home, read_object, save_setting, Config};
use crate::provider;
use crate::tui;
use anyhow::Result;
use serde_json::{json, Value};

/// A service the setup knows how to reach.
struct Service {
    id: &'static str,
    label: &'static str,
    provider: &'static str,
    api_base: &'static str,
    key_env: &'static str,
}

const SERVICES: &[Service] = &[
    Service { id: "anthropic", label: "Anthropic (Claude)", provider: "anthropic", api_base: "", key_env: "ANTHROPIC_API_KEY" },
    Service { id: "openrouter", label: "OpenRouter (many models with one key)", provider: "openai-chat",
              api_base: "https://openrouter.ai/api/v1", key_env: "OPENROUTER_API_KEY" },
    Service { id: "openai", label: "OpenAI", provider: "openai-chat", api_base: "https://api.openai.com/v1", key_env: "OPENAI_API_KEY" },
    Service { id: "ollama", label: "Ollama on this computer (no key)", provider: "openai-chat",
              api_base: "http://localhost:11434/v1", key_env: "" },
    Service { id: "custom", label: "another OpenAI-compatible endpoint (a gateway, vLLM, DeepSeek …)", provider: "openai-chat",
              api_base: "", key_env: "FLASH_API_KEY" },
];

/// What setup saves.
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    pub provider: String,
    pub api_base: Option<String>,
    pub key_env: Option<String>,
    pub model: String,
    pub backup: Option<String>,
    pub cheap: Option<String>,
}

/// Setup has never run here: no ~/.flash/config.json yet.
pub fn first_run() -> bool {
    !flash_home().join("config.json").exists()
}

/// The command line: `flash setup`, in its own interface.
pub fn cmd_setup() -> Result<i32> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        anyhow::bail!("flash setup needs a terminal; or edit ~/.flash/config.json");
    }
    tui::start(None)?;
    let r = run(true);
    tui::stop();
    match r {
        Ok(Some(c)) => {
            println!("{}", summary(&c));
            println!("saved to ~/.flash/config.json · start with: flash");
            Ok(0)
        }
        Ok(None) => {
            println!("setup cancelled; nothing changed");
            Ok(1)
        }
        Err(e) => Err(e),
    }
}

/// The steps, in the running interface. `first`: offered at first start (it can be skipped).
/// Returns what was saved, or None when cancelled.
pub fn run(first: bool) -> Result<Option<Choice>> {
    let saved = read_object(&flash_home().join("config.json")).unwrap_or_default();
    let mut cur = Config::default();
    cur.merge(&saved);
    let say = |s: &str| tui::print_above(&format!("{s}\n"));
    if first {
        say("\x1b[1mWelcome to flash.\x1b[0m Let's connect it to a model: about a minute. (Esc skips; `flash setup` or /config later.)");
    }

    // 1. the service
    let labels: Vec<String> = SERVICES.iter().map(|s| s.label.to_string()).collect();
    let at = Some(current_service(&cur));
    let Some(si) = tui::pick("1/5 · which service?", &labels, at, if first { None } else { at }) else {
        if first {
            save_setting("model", json!(cur.model()))?; // do not ask again at every start
            say("skipped setup: using the defaults (Anthropic, ANTHROPIC_API_KEY); `flash setup` or /config any time");
        }
        return Ok(None);
    };
    let svc = &SERVICES[si];
    let same_service = si == current_service(&cur);
    let api_base = match svc.id {
        "anthropic" => None,
        "custom" => {
            let def = if same_service { cur.str("api_base").unwrap_or_default() } else { String::new() };
            let Some(b) = tui::prompt("the endpoint's address", "the base URL, ending before /chat/completions, e.g. https://host/v1", &def, false) else { return Ok(None) };
            if b.is_empty() {
                say("no address given; nothing changed");
                return Ok(None);
            }
            Some(b.trim_end_matches('/').to_string())
        }
        _ => Some(svc.api_base.to_string()),
    };

    // 2. the key
    let key_env = if svc.key_env.is_empty() {
        None
    } else {
        let def = if same_service { cur.str("api_key_env").unwrap_or_else(|| svc.key_env.to_string()) } else { svc.key_env.to_string() };
        let env = if svc.id == "custom" {
            match tui::prompt("the name of the key's variable", "flash keeps keys by name; an environment variable of that name wins", &def, false) {
                Some(e) if !e.is_empty() => e,
                _ => return Ok(None),
            }
        } else {
            def
        };
        if !ask_key(&env, &say)? {
            return Ok(None);
        }
        Some(env)
    };

    // 3–5. the models: what the service lists, or typed by hand
    let mut probe = Config::default();
    probe.set("provider", json!(svc.provider));
    if let Some(b) = &api_base {
        probe.set("api_base", json!(b));
    }
    if let Some(e) = &key_env {
        probe.set("api_key_env", json!(e));
    }
    tui::hint("asking the service for its models…");
    let listed = match commands::list_models(&probe) {
        Ok(ids) if !ids.is_empty() => {
            say(&format!("\x1b[32m✓\x1b[0m connected: {} models offered", ids.len()));
            ids
        }
        Ok(_) => {
            say("connected, but the service lists no models: type their names");
            vec![]
        }
        Err(e) => {
            say(&format!("\x1b[33m! could not list the models: {e:#}\x1b[0m\n  (check the address and key; you can still type model names)"));
            vec![]
        }
    };
    let keep = |k: &str| if same_service { cur.str(k) } else { None };
    let default_model = keep("model").or_else(|| (svc.id == "anthropic").then(|| "claude-opus-5-5".to_string()));
    let Some(model) = choose_model("3/5 · your main model", &listed, default_model, None)? else { return Ok(None) };
    let Some(backup) = choose_model("4/5 · a backup model, used when the main one fails", &listed, keep("backup_model"),
        Some("none: no backup"))? else { return Ok(None) };
    let Some(cheap) = choose_model("5/5 · a cheap model for chores: compaction, /commit, subagents", &listed, keep("chore_model"),
        Some("none: the main model does them"))? else { return Ok(None) };

    let choice = Choice { provider: svc.provider.into(), api_base, key_env, model,
                          backup: (!backup.is_empty()).then_some(backup), cheap: (!cheap.is_empty()).then_some(cheap) };
    let confirm = vec!["save these as your defaults".to_string(), "cancel: change nothing".to_string()];
    say(&summary(&choice));
    if tui::pick("save?", &confirm, Some(0), None) != Some(0) {
        return Ok(None);
    }
    save(&choice)?;
    Ok(Some(choice))
}

/// Ask for the key (or keep the one there is). False: cancelled.
fn ask_key(env: &str, say: &dyn Fn(&str)) -> Result<bool> {
    if provider::key_value(env).is_some() {
        let opts = vec![format!("keep the key in {env} ({})", provider::key_state(env).trim_start_matches("is ")),
                        "enter a new key".to_string()];
        match tui::pick("2/5 · API key", &opts, Some(0), None) {
            Some(0) => return Ok(true),
            Some(_) => {}
            None => return Ok(false),
        }
    }
    let Some(k) = tui::prompt(&format!("2/5 · paste your API key ({env})"),
        "saved in ~/.flash/keys.json, readable only by you; empty: skip and set the variable yourself", "", true) else { return Ok(false) };
    if k.is_empty() {
        say(&format!("no key saved: set {env} in your shell before starting flash"));
    } else {
        provider::save_key(env, &k)?;
        say(&format!("\x1b[32m✓\x1b[0m key saved for {env}"));
    }
    Ok(true)
}

/// Pick a model from the list (or type one). `none`: an extra first choice meaning "no model" (gives "").
/// Returns None when cancelled.
fn choose_model(title: &str, listed: &[String], current: Option<String>, none: Option<&str>) -> Result<Option<String>> {
    const TYPE: &str = "✎ type a model name";
    let mut items: Vec<String> = vec![];
    if let Some(n) = none {
        items.push(n.to_string());
    }
    items.push(TYPE.to_string());
    let first_model = items.len();
    if let Some(c) = current.as_ref().filter(|c| !listed.contains(c)) {
        items.push(c.clone());
    }
    items.extend(listed.iter().cloned());
    let at = match &current {
        Some(c) => items.iter().position(|i| i == c),
        None if none.is_some() => Some(0),
        None => Some(first_model.min(items.len() - 1)),
    };
    let Some(i) = tui::pick(title, &items, at, current.as_ref().and_then(|c| items.iter().position(|i| i == c))) else { return Ok(None) };
    if none.is_some() && i == 0 {
        return Ok(Some(String::new()));
    }
    if items[i] == TYPE {
        return Ok(tui::prompt(title, "the exact model name the service expects", current.as_deref().unwrap_or(""), false)
            .filter(|m| !m.is_empty() || none.is_some()));
    }
    Ok(Some(items[i].clone()))
}

/// The services setup offers, for the browser's settings page.
pub fn services() -> Vec<Value> {
    SERVICES.iter().map(|s| json!({"id": s.id, "label": s.label, "provider": s.provider, "api_base": s.api_base,
                                    "key_env": s.key_env})).collect()
}

/// The id of the service a configuration points at ("anthropic", "openrouter", ..., "custom").
pub fn service_id(cur: &Config) -> &'static str {
    SERVICES[current_service(cur)].id
}

fn current_service(cur: &Config) -> usize {
    let base = cur.str("api_base").unwrap_or_default();
    let id = if cur.str("provider").as_deref().unwrap_or("anthropic") == "anthropic" { "anthropic" }
        else if base.contains("openrouter.ai") { "openrouter" }
        else if base.contains("api.openai.com") { "openai" }
        else if base.contains("localhost:11434") || base.contains("127.0.0.1:11434") { "ollama" }
        else { "custom" };
    SERVICES.iter().position(|s| s.id == id).unwrap_or(0)
}

/// Write the choice to ~/.flash/config.json (null removes a setting).
pub fn save(c: &Choice) -> Result<()> {
    let opt = |v: &Option<String>| v.as_ref().map(|s| json!(s)).unwrap_or(Value::Null);
    save_setting("provider", json!(c.provider))?;
    save_setting("api_base", opt(&c.api_base))?;
    save_setting("api_key_env", opt(&c.key_env))?;
    save_setting("model", json!(c.model))?;
    save_setting("backup_model", opt(&c.backup))?;
    save_setting("chore_model", opt(&c.cheap))?;
    Ok(())
}

pub fn summary(c: &Choice) -> String {
    let or = |v: &Option<String>, none: &str| v.clone().unwrap_or_else(|| none.to_string());
    format!("  service  {} {}\n  key      {}\n  model    {}\n  backup   {}\n  cheap    {}",
        c.provider, c.api_base.as_deref().unwrap_or("(Anthropic)"),
        c.key_env.as_ref().map(|e| format!("{e} {}", provider::key_state(e))).unwrap_or_else(|| "none".into()),
        c.model, or(&c.backup, "none"), or(&c.cheap, "none: the main model"))
}
