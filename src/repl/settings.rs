//! `/config` in the interface: one screen with every setting. Connection (the endpoint, its key, and the three
//! models it offers) and Behaviour (how flash works). Enter on a row changes it, with the same picker its own
//! command uses; Esc leaves.

use super::slash::{model_choices, setup_here, Flow};
use super::Repl;
use crate::config::save_setting;
use crate::tui::HEADING;
use anyhow::Result;
use serde_json::{json, Value};

/// A row of the screen: what Enter does.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Row {
    Heading,
    Endpoint,
    Key,
    Main,
    Backup,
    Chores,
    /// A behaviour setting: the command whose picker changes it.
    Command(&'static str),
    CacheWarning,
    CompactAt,
}

/// The slider's stops for the compaction point: 30% to 95% of the window, then the window's edge.
const COMPACT_STOPS: &[u64] = &[30, 35, 40, 45, 50, 55, 60, 65, 70, 75, 80, 85, 90, 95];

const BEHAVIOUR: &[(&str, &str)] = &[
    ("Effort", "/effort"),
    ("Permissions", "/permissions"),
    ("Sandbox", "/sandbox"),
    ("Thinking", "/thinking"),
    ("Focus", "/focus"),
    ("Theme", "/theme"),
    ("Vim keys", "/vim"),
];

/// After how many replies without a cache read flash warns (0: never).
fn cache_warning(cfg: &crate::config::Config) -> u64 {
    match cfg.get("cache_warning") {
        Some(Value::Bool(false)) => 0,
        Some(v) => v.as_u64().unwrap_or(4),
        None => 4,
    }
}

impl Repl {
    /// Where compaction starts, in words: "80% · ≈800K tokens", or the window's edge.
    pub(super) fn compact_point_text(&self) -> String {
        let s = crate::compaction::settings(&self.agent.cfg);
        let window = self.agent.window();
        let at = crate::compaction::threshold(window, &s);
        match (s.threshold_percent, window, at) {
            (Some(p), _, Some(t)) => format!("{p}% \x1b[2m· ≈{} tokens\x1b[0m", crate::tui::human(t)),
            (None, Some(w), Some(t)) => format!("the edge \x1b[2m· {:.0}%, ≈{} tokens\x1b[0m", t as f64 / w as f64 * 100.0, crate::tui::human(t)),
            (_, _, Some(t)) => format!("≈{} tokens", crate::tui::human(t)),
            _ => "the edge \x1b[2m(window unknown)\x1b[0m".into(),
        }
    }

    /// The compaction point, with ← →: a percent of the window, or the window's edge. Saved as your default and
    /// used in this session now.
    pub(super) fn compact_point_setting(&mut self) -> Result<()> {
        let window = self.agent.window();
        let edge = crate::compaction::threshold(window, &crate::compaction::Settings { threshold_percent: None, enabled: false,
            ..crate::compaction::settings(&self.agent.cfg) });
        let mut stops: Vec<String> = COMPACT_STOPS.iter().map(|p| match window {
            Some(w) => format!("{p}%   ≈{} tokens", crate::tui::human(w * p / 100)),
            None => format!("{p}%"),
        }).collect();
        stops.push(match (window, edge) {
            (Some(w), Some(t)) => format!("the edge   {:.0}%, ≈{} tokens", t as f64 / w as f64 * 100.0, crate::tui::human(t)),
            _ => "the edge of the window".into(),
        });
        let now = crate::compaction::settings(&self.agent.cfg).threshold_percent;
        let at = now.and_then(|p| COMPACT_STOPS.iter().position(|s| *s >= p)).unwrap_or(COMPACT_STOPS.len());
        let help = "lower: smaller, cheaper and faster replies, but older details become a summary sooner";
        let Some(i) = crate::tui::slide("compact automatically at", help, &stops, at) else { return Ok(()) };
        let pct = COMPACT_STOPS.get(i).copied();
        let mut obj = self.agent.cfg.get("compaction").and_then(|c| c.as_object()).cloned().unwrap_or_default();
        let mut user = crate::config::read_object(&crate::config::flash_home().join("config.json")).ok()
            .and_then(|c| c.get("compaction").and_then(|c| c.as_object()).cloned()).unwrap_or_default();
        for o in [&mut obj, &mut user] {
            match pct {
                Some(p) => o.insert("threshold_percent".into(), json!(p)),
                None => o.remove("threshold_percent"),
            };
        }
        self.agent.cfg.set("compaction", Value::Object(obj));
        self.agent.save_config()?;
        save_setting("compaction", Value::Object(user))?;
        self.say(&format!("compacts at → {}", crate::tui::strip_ansi(&self.compact_point_text())));
        crate::tui::set_stats(self.agent.tui_stats());
        Ok(())
    }

    /// The settings screen; changes are confirmed one line each, and the screen comes back until Esc.
    pub(super) fn settings(&mut self) -> Result<Flow> {
        let mut at = None;
        loop {
            let rows = self.settings_rows();
            let labels: Vec<String> = rows.iter().map(|(_, l)| l.clone()).collect();
            let Some(i) = crate::tui::pick("settings", &labels, at, None) else {
                self.say("settings closed");
                return Ok(Flow::Continue);
            };
            at = Some(i);
            if let Err(e) = self.change_setting(rows[i].0) {
                crate::out!("{}", self.agent.ui.warn(&format!("{e:#}")));
            }
            self.refresh_menu_values();
        }
    }

    fn settings_rows(&self) -> Vec<(Row, String)> {
        let a = &self.agent;
        let row = |name: &str, value: String| format!("{name:<14} {value}");
        let (endpoint, key) = match crate::provider::get(a.provider_name()) {
            Ok(p) => {
                let base = crate::provider::api_base(&a.cfg, p.as_ref());
                let key = match crate::provider::key_env(&a.cfg, p.as_ref()) {
                    Some(e) if crate::provider::key_value(&e).is_some() => format!("{e} \x1b[32m✓\x1b[0m"),
                    Some(e) => format!("{e} \x1b[31m✗ not set\x1b[0m"),
                    None => "none needed".into(),
                };
                (if base.is_empty() { "(not set)".into() } else { base }, key)
            }
            Err(e) => (format!("{e}"), "?".into()),
        };
        let none = |v: Option<String>| v.unwrap_or_else(|| "\x1b[2mnone\x1b[0m".into());
        let mut rows = vec![
            (Row::Heading, format!("{HEADING}Connection · saved as your defaults")),
            (Row::Endpoint, row("Endpoint", endpoint)),
            (Row::Key, row("API key", key)),
            (Row::Main, row("Main model", a.cfg.model())),
            (Row::Backup, row("Backup model", none(a.cfg.str("backup_model")))),
            (Row::Chores, row("Chores model", none(a.cfg.str("chore_model")))),
            (Row::Heading, format!("{HEADING}Behaviour")),
        ];
        let on = |b: bool| if b { "on" } else { "off" }.to_string();
        for (name, cmd) in BEHAVIOUR {
            let value = match *cmd {
                "/effort" => a.cfg.str("reasoning_effort").unwrap_or_default(),
                "/permissions" => crate::permissions::mode(&a.cfg),
                "/sandbox" => crate::sandbox::Sandbox::from_config(&a.cfg, &a.cfg.workdir(), &a.session.dir, false).describe(),
                "/thinking" => on(a.ui.show_thinking),
                "/focus" => on(a.ui.focus),
                "/theme" => a.ui.theme.name().to_string(),
                "/vim" => format!("{} \x1b[2m(classic chat)\x1b[0m", on(self.vim)),
                _ => String::new(),
            };
            rows.push((Row::Command(cmd), row(name, value)));
        }
        let cache = match cache_warning(&a.cfg) {
            0 => "off".to_string(),
            n => format!("on \x1b[2m(after {n} replies without a cache read)\x1b[0m"),
        };
        rows.push((Row::CompactAt, row("Compact at", self.compact_point_text())));
        rows.push((Row::CacheWarning, row("Cache warning", cache)));
        rows
    }

    fn change_setting(&mut self, row: Row) -> Result<()> {
        match row {
            Row::Heading => {}
            // the endpoint decides the key and which models exist, so changing either runs the setup steps
            Row::Endpoint | Row::Key => {
                setup_here(self)?;
            }
            Row::Main => {
                let before = self.agent.cfg.model();
                self.command("/model")?;
                let now = self.agent.cfg.model();
                if now != before {
                    save_setting("model", json!(now))?;
                }
            }
            Row::Backup => {
                let (ids, note) = model_choices(&self.agent.cfg);
                if let Some(n) = note {
                    self.say(&n);
                }
                let mut items = vec![("\u{1}none".to_string(), "none   \x1b[2mno backup: an error is an error\x1b[0m".to_string())];
                items.extend(ids.into_iter().map(|i| (i.clone(), i)));
                let labels: Vec<String> = items.iter().map(|(_, l)| l.clone()).collect();
                let cur = self.agent.cfg.str("backup_model").unwrap_or_else(|| "\u{1}none".into());
                let at = items.iter().position(|(v, _)| *v == cur);
                if let Some(i) = crate::tui::pick("backup model: used when the main one fails", &labels, at, at) {
                    let v = &items[i].0;
                    let value = if v.starts_with('\u{1}') { Value::Null } else { json!(v) };
                    self.agent.cfg.set("backup_model", value.clone());
                    self.agent.save_config()?;
                    save_setting("backup_model", value)?;
                    self.say(&format!("backup model → {}", if v.starts_with('\u{1}') { "none" } else { v }));
                }
            }
            Row::Chores => {
                let before = self.agent.cfg.str("chore_model");
                self.command("/chores")?;
                let now = self.agent.cfg.str("chore_model");
                if now != before {
                    save_setting("chore_model", now.map(Value::from).unwrap_or(Value::Null))?;
                }
            }
            Row::Command(c) => {
                self.command(c)?;
            }
            Row::CompactAt => self.compact_point_setting()?,
            Row::CacheWarning => {
                let items = [("4".to_string(), "on    \x1b[2mwarn after 4 replies in a row read nothing from the cache\x1b[0m".to_string()),
                             ("3".to_string(), "on    \x1b[2mwarn after 3\x1b[0m".to_string()),
                             ("off".to_string(), "off".to_string())];
                let labels: Vec<String> = items.iter().map(|(_, l)| l.clone()).collect();
                let cur = match cache_warning(&self.agent.cfg) { 0 => "off".to_string(), n => n.to_string() };
                let at = items.iter().position(|(v, _)| *v == cur);
                if let Some(i) = crate::tui::pick("cache warning", &labels, at, at) {
                    let value = match items[i].0.as_str() { "off" => json!(false), n => json!(n.parse::<u64>().unwrap_or(4)) };
                    self.agent.cfg.set("cache_warning", value.clone());
                    self.agent.save_config()?;
                    save_setting("cache_warning", value)?;
                    self.say(&format!("cache warning → {}", if items[i].0 == "off" { "off".into() } else { format!("after {} replies", items[i].0) }));
                }
            }
        }
        Ok(())
    }
}
