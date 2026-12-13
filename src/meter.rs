//! Cost (only what the service reports: flash keeps no price list) and number formatting.

use crate::provider::Usage;

/// The cost of one call as the service reported it, or None when it did not report one.
pub fn cost(u: &Usage) -> Option<f64> {
    u.cost_usd
}

/// Requests smaller than this are not counted by the cache check: providers do not cache them.
pub const CACHE_MIN_INPUT: u64 = 2048;

/// The cache check after a model call (no extra request). `misses`: replies in a row that read nothing from the
/// cache; `step`: the turn's step number (the first has nothing cached yet). Returns the new count of misses and
/// whether to warn now: once, when the count reaches `after`; a reply that reads the cache starts it again.
pub fn cache_check(misses: u64, step: u64, input: u64, cached: u64, after: u64) -> (u64, bool) {
    if step <= 1 || input < CACHE_MIN_INPUT {
        return (misses, false);
    }
    if cached > 0 {
        return (0, false);
    }
    (misses + 1, after > 0 && misses + 1 == after)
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

    #[test]
    fn cache_check_warns_once_after_four_misses() {
        let big = 50_000;
        assert_eq!(cache_check(0, 1, big, 0, 4), (0, false), "the first step has nothing cached yet");
        assert_eq!(cache_check(0, 5, 500, 0, 4), (0, false), "small requests are not counted");
        let mut m = 0;
        let mut warned = vec![];
        for step in 2..9 {
            let (n, w) = cache_check(m, step, big, 0, 4);
            m = n;
            warned.push(w);
        }
        assert_eq!(warned, vec![false, false, false, true, false, false, false], "warns once, on the 4th miss in a row");
        assert_eq!(cache_check(m, 9, big, 40_000, 4), (0, false), "a cache read starts the count again");
        assert_eq!(cache_check(3, 9, big, 0, 4), (4, true), "and it can warn again after a new run of misses");
        assert_eq!(cache_check(3, 9, big, 0, 0), (4, false), "0 turns it off");
    }
}
