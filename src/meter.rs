//! Cost (only what the service reports: flash keeps no price list) and number formatting.

use crate::provider::Usage;

/// The cost of one call as the service reported it, or None when it did not report one.
pub fn cost(u: &Usage) -> Option<f64> {
    u.cost_usd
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
    fn commas_and_reported_cost() {
        assert_eq!(commas(0), "0");
        assert_eq!(commas(1234567), "1,234,567");
        let u = Usage { input: 1_000_000, cached: 0, cache_write: 0, output: 100_000, reasoning: 0, cost_usd: None };
        assert_eq!(cost(&u), None, "no price is made up when the service reports none");
        assert_eq!(cost(&Usage { cost_usd: Some(0.25), ..u }), Some(0.25));
    }
}
