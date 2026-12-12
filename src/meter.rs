//! Token and cost accounting, and the status line the model sees after every turn.

use crate::config::Config;
use crate::provider::Usage;
use serde_json::Value;

const LONG_CONTEXT_ABOVE: u64 = 272_000;

#[derive(Clone, Copy, Debug)]
pub struct Rate {
    pub input: f64,
    pub cached: f64,
    pub write: f64,
    pub output: f64,
}

#[derive(Clone, Copy, Debug)]
pub struct Price {
    pub base: Rate,
    pub long: Option<(Rate, u64)>,
}

const fn m(i: f64, c: f64, w: f64, o: f64) -> Rate {
    Rate { input: i / 1e6, cached: c / 1e6, write: w / 1e6, output: o / 1e6 }
}
const fn flat(r: Rate) -> Price {
    Price { base: r, long: None }
}
const fn long(r: Rate, l: Rate) -> Price {
    Price { base: r, long: Some((l, LONG_CONTEXT_ABOVE)) }
}
const fn long_at(r: Rate, l: Rate, above: u64) -> Price {
    Price { base: r, long: Some((l, above)) }
}

/// USD per token: Freehand's built-in table (input, cached input, cache write, output).
pub const PRICING: &[(&str, Price)] = &[
    ("gpt-6.2-astra", long(m(8., 0.40, 10., 40.), m(16., 0.80, 20., 60.))),
    ("gpt-6.2-sol", long(m(2., 0.10, 2.50, 10.), m(4., 0.20, 5., 15.))),
    ("gpt-6.1-sol", long(m(2., 0.10, 2.50, 10.), m(4., 0.20, 5., 15.))),
    ("gpt-6.1-terra", long(m(1., 0.05, 1.25, 5.), m(2., 0.10, 2.50, 7.50))),
    ("gpt-6-astra", long(m(10., 1., 12.50, 50.), m(20., 2., 25., 75.))),
    ("gpt-6-sol", long(m(2., 0.20, 2.50, 10.), m(4., 0.40, 5., 15.))),
    ("gpt-6-luna", long(m(0.10, 0.01, 0.125, 0.50), m(0.20, 0.02, 0.25, 0.75))),
    ("gpt-5.6-sol", long(m(4., 0.40, 5., 20.), m(8., 0.80, 10., 30.))),
    ("gpt-5.6-terra", long(m(2., 0.20, 2.50, 12.), m(4., 0.40, 5., 18.))),
    ("gpt-5.6-luna", long(m(0.20, 0.02, 0.25, 1.20), m(0.40, 0.04, 0.50, 1.80))),
    ("claude-fable-5-2", flat(m(8., 0.20, 10., 40.))),
    ("claude-fable-5-1", flat(m(10., 0.25, 12.50, 50.))),
    ("claude-fable-5", flat(m(10., 1., 12.50, 50.))),
    ("claude-opus-5-5", flat(m(4., 0.20, 5., 20.))),
    ("claude-opus-5", flat(m(5., 0.50, 6.25, 25.))),
    ("claude-opus-4-8", flat(m(5., 0.50, 6.25, 25.))),
    ("claude-opus-4-7", flat(m(5., 0.50, 6.25, 25.))),
    ("claude-opus-4-6", flat(m(5., 0.50, 6.25, 25.))),
    ("claude-sonnet-4-6", flat(m(3., 0.30, 3.75, 15.))),
    ("claude-sonnet-5-5", flat(m(2., 0.20, 2.50, 10.))),
    ("claude-sonnet-5", flat(m(2., 0.20, 2.50, 10.))),
    ("claude-haiku-5-5", long_at(m(0.10, 0.01, 0.125, 0.50), m(0.50, 0.05, 0.625, 2.50), 100_000)),
    ("claude-haiku-4-5", flat(m(1., 0.10, 1.25, 5.))),
    ("claude-sonnet-4-5", flat(m(3., 0.30, 3.75, 15.))),
    ("claude-opus-4-5", flat(m(5., 0.50, 6.25, 25.))),
    ("gemini-4-neon", flat(m(3.00, 0.15, 3.00, 15.00))),
    ("gemini-4-hydrogen", flat(m(1.50, 0.075, 1.50, 7.50))),
    ("gemini-4-carbon", flat(m(2.00, 0.10, 2.00, 10.00))),
    ("gemini-4-argon", flat(m(2.00, 0.10, 2.00, 10.00))),
    ("gemini-2.5-pro", long_at(m(1.25, 0.125, 1.25, 10.), m(2.50, 0.25, 2.50, 15.), 200_000)),
    ("gemini-2.5-flash", flat(m(0.30, 0.03, 0.30, 2.50))),
    ("gemini-2.5-flash-lite", flat(m(0.10, 0.01, 0.10, 0.40))),
    ("deepseek-v4-pro", flat(m(0.66, 0.022, 0.66, 1.98))),
    ("deepseek-v4.1-flash", flat(m(0.15, 0.003, 0.15, 0.60))),
    ("deepseek-v4-flash", flat(m(0.15, 0.003, 0.15, 0.60))),
    ("deepseek-chat", flat(m(0.28, 0.028, 0.28, 0.42))),
    ("deepseek-reasoner", flat(m(0.28, 0.028, 0.28, 0.42))),
    ("kimi-k3.1-pro", flat(m(2.00, 0.20, 2.00, 10.00))),
    ("kimi-k3", flat(m(2.00, 0.20, 3.00, 10.00))),
    ("kimi-k2.7-code", flat(m(0.60, 0.10, 0.60, 3.50))),
    ("kimi-k2.6", flat(m(0.60, 0.10, 0.60, 3.00))),
    ("qwen3.8-max", flat(m(2.00, 0.25, 2.50, 6.00))),
    ("qwen3.8-flash", flat(m(0.15, 0.016, 0.20, 0.47))),
    ("glm-5.3", flat(m(1.40, 0.26, 1.40, 4.40))),
    ("glm-5", flat(m(1.00, 0.20, 1.00, 3.20))),
    ("glm-4.7", flat(m(0.60, 0.11, 0.60, 2.20))),
    ("minimax-m3", long_at(m(0.30, 0.06, 0.30, 1.20), m(0.60, 0.12, 0.60, 2.40), 512_000)),
    ("minimax-m3.1-flash", flat(m(0.15, 0.015, 0.15, 0.60))),
    ("mistral-large-4", flat(m(0.70, 0.07, 0.70, 2.10))),
    ("gpt-oss-120b", flat(m(0.15, 0.075, 0.15, 0.60))),
    ("grok-4.7", long_at(m(2.00, 0.50, 2.00, 6.00), m(4.00, 1.00, 4.00, 12.00), 200_000)),
    ("grok-4", flat(m(3.00, 0.75, 3.00, 15.00))),
];

fn lookup(name: &str) -> Option<Price> {
    PRICING.iter().find(|(k, _)| *k == name).map(|(_, p)| *p)
}

/// The model's own name without a gateway or provider prefix: gw-gpt-6-astra -> gpt-6-astra.
pub fn base_model(model: &str) -> String {
    let name = model.split('@').next().unwrap_or("");
    let slug = name.rsplit('/').next().unwrap_or("").split(':').next().unwrap_or("");
    let low = slug.to_lowercase();
    if lookup(&low).is_some() {
        return low;
    }
    for fam in ["claude-", "gemini-", "deepseek-", "kimi-", "qwen", "glm-", "minimax-", "grok-"] {
        if let Some(i) = low.find(fam) {
            return low[i..].to_string();
        }
    }
    PRICING
        .iter()
        .map(|(k, _)| *k)
        .filter(|k| low.ends_with(&format!("-{k}")))
        .max_by_key(|k| k.len())
        .map(String::from)
        .unwrap_or_else(|| slug.to_string())
}

fn rate_from(v: &Value) -> Option<Rate> {
    let f = |k: &str| v.get(k).and_then(|x| x.as_f64());
    let input = f("input")?;
    Some(Rate { input, cached: f("cached_input").unwrap_or(0.0), write: f("cache_write").unwrap_or(input), output: f("output").unwrap_or(0.0) })
}

pub fn price_for(cfg: &Config) -> Option<Price> {
    if let Some(v) = cfg.get("pricing_per_token") {
        let base = rate_from(v)?;
        let long = v.get("long").and_then(rate_from).map(|l| {
            (l, v.get("long_above").and_then(|x| x.as_u64()).unwrap_or(LONG_CONTEXT_ABOVE))
        });
        return Some(Price { base, long });
    }
    lookup(&base_model(&cfg.model()))
}

/// The cost of one call, or None when the price is unknown.
pub fn cost(price: Option<Price>, u: &Usage) -> Option<f64> {
    match price {
        Some(p) => {
            let r = match p.long {
                Some((l, above)) if u.input > above => l,
                _ => p.base,
            };
            let plain = u.input.saturating_sub(u.cached + u.cache_write) as f64;
            Some(plain * r.input + u.cached as f64 * r.cached + u.cache_write as f64 * r.write + u.output as f64 * r.output)
        }
        None => u.cost_usd,
    }
}

/// 12345 -> "12,345" (Python's {:,}).
pub fn commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_and_commas() {
        assert_eq!(base_model("gw-gpt-6-astra"), "gpt-6-astra");
        assert_eq!(base_model("my-gateway-claude-opus-5-5"), "claude-opus-5-5");
        assert_eq!(base_model("nebius/deepseek-ai/DeepSeek-V4.1-Flash-1017"), "deepseek-v4.1-flash-1017");
        assert_eq!(commas(0), "0");
        assert_eq!(commas(1234567), "1,234,567");
    }
    #[test]
    fn cost_math() {
        let u = Usage { input: 1_000_000, cached: 500_000, cache_write: 0, output: 100_000, reasoning: 0, cost_usd: None };
        let c = cost(lookup("claude-opus-5-5"), &u).unwrap();
        assert!((c - (0.5 * 4.0 + 0.5 * 0.20 + 0.1 * 20.0)).abs() < 1e-9);
    }
}
