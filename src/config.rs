//! Settings: built-in defaults < ~/.flash/config.json < the session's config.json < command-line flags.
//! Kept as a JSON object (same keys as Freehand's config.json) so a session directory is readable by both.

use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};

pub fn defaults() -> Map<String, Value> {
    let v = json!({
        "provider": "anthropic",
        "model": "claude-opus-5-5",
        "api_base": null,
        "api_key_env": null,
        "reasoning_effort": "high",
        "max_output_tokens": null,
        "parallel_tool_calls": true,
        "keep_reasoning_items": true,
        "workdir": null,
        "bash_timeout_s": 120,
        "tool_output_max_chars": 40000,
        "status_line": true,
        "max_turns": 1000,
        "max_cost_usd": null,
        "cache_warning": 4,
        "context_window": null,
        "send_reasoning": "auto",
        "request_extra": null,
        "max_retries": 6,
        "stream_idle_timeout_ms": 300000,
        "chore_model": null,
        "subagents": true,
        "subagent_model": null,
        "subagent_max_depth": 2,
        "permissions_judge": true
    });
    match v {
        Value::Object(m) => m,
        _ => unreachable!(),
    }
}

#[derive(Clone, Debug)]
pub struct Config(Map<String, Value>);

impl Default for Config {
    fn default() -> Config {
        Config(defaults())
    }
}

impl Config {
    pub fn set(&mut self, key: &str, value: Value) {
        self.0.insert(key.into(), value);
    }
    /// Every setting with a value, sorted by name (for /config).
    pub fn entries(&self) -> Vec<(&String, &Value)> {
        let mut v: Vec<(&String, &Value)> = self.0.iter().filter(|(k, v)| !v.is_null() && !k.starts_with('_')).collect();
        v.sort_by(|a, b| a.0.cmp(b.0));
        v
    }
    /// The settings as written to a session's config.json.
    pub fn to_json(&self) -> Value {
        Value::Object(self.0.clone())
    }
    pub fn get(&self, key: &str) -> Option<&Value> {
        self.0.get(key).filter(|v| !v.is_null())
    }
    pub fn str(&self, key: &str) -> Option<String> {
        self.get(key).and_then(|v| v.as_str()).filter(|s| !s.is_empty()).map(String::from)
    }
    pub fn f64(&self, key: &str) -> Option<f64> {
        self.get(key).and_then(|v| v.as_f64().or_else(|| v.as_str().and_then(|s| s.parse().ok())))
    }
    pub fn u64(&self, key: &str) -> Option<u64> {
        self.f64(key).filter(|x| *x >= 0.0).map(|x| x as u64)
    }
    pub fn bool(&self, key: &str, default: bool) -> bool {
        self.get(key).and_then(|v| v.as_bool()).unwrap_or(default)
    }
    pub fn model(&self) -> String {
        self.str("model").unwrap_or_default()
    }
    pub fn workdir(&self) -> PathBuf {
        self.str("workdir")
            .map(PathBuf::from)
            .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")))
    }
    pub fn merge(&mut self, other: &Map<String, Value>) {
        for (k, v) in other {
            if k.starts_with('_') {
                continue;
            }
            self.0.insert(k.clone(), v.clone());
        }
    }
}

pub fn flash_home() -> PathBuf {
    if let Ok(h) = std::env::var("FLASH_HOME") {
        if !h.is_empty() {
            return PathBuf::from(h);
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    Path::new(&home).join(".flash")
}

/// Read a JSON object file; a missing file is an empty object, a broken one is an error with the reason.
pub fn read_object(path: &Path) -> anyhow::Result<Map<String, Value>> {
    match std::fs::read(path) {
        Ok(raw) => match serde_json::from_slice::<Value>(&raw)? {
            Value::Object(m) => Ok(m),
            _ => anyhow::bail!("{} must be a JSON object", path.display()),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(e.into()),
    }
}

/// Set one key in ~/.flash/config.json, keeping the rest.
pub fn save_setting(key: &str, value: Value) -> anyhow::Result<()> {
    let path = flash_home().join("config.json");
    let mut cfg = read_object(&path)?;
    cfg.insert(key.into(), value);
    std::fs::create_dir_all(flash_home())?;
    crate::session::write_json(&path, &Value::Object(cfg))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typed_reads_and_merge() {
        let mut c = Config::default();
        assert_eq!(c.model(), "claude-opus-5-5");
        let mut other = Map::new();
        other.insert("model".into(), json!("m2"));
        other.insert("_comment".into(), json!("ignored"));
        other.insert("max_cost_usd".into(), json!("1.5"));
        other.insert("api_base".into(), json!(""));
        c.merge(&other);
        assert_eq!(c.model(), "m2");
        assert!(c.get("_comment").is_none(), "keys starting with _ are comments");
        assert_eq!(c.f64("max_cost_usd"), Some(1.5), "numbers given as strings are read");
        assert_eq!(c.str("api_base"), None, "an empty string is no value");
        assert_eq!(c.u64("bash_timeout_s"), Some(120));
        assert!(c.bool("subagents", false));
        c.set("max_turns", json!(-3));
        assert_eq!(c.u64("max_turns"), None, "a negative count is no value");
    }

    #[test]
    fn entries_are_sorted_and_skip_nulls() {
        let c = Config::default();
        let keys: Vec<&String> = c.entries().into_iter().map(|(k, _)| k).collect();
        assert!(keys.windows(2).all(|w| w[0] <= w[1]));
        assert!(!keys.iter().any(|k| *k == "api_base"), "null settings are not listed");
    }
}
