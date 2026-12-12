//! Colours, widths and the small text helpers the interface draws with.

use crossterm::terminal;
use std::time::Duration;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(super) fn rgb(r: u8, g: u8, b: u8) -> String {
    format!("\x1b[38;2;{r};{g};{b}m")
}
pub(super) const RESET: &str = "\x1b[0m";
pub(super) const BOLD: &str = "\x1b[1m";
pub(super) fn accent() -> String {
    rgb(88, 166, 255)
}
pub(super) fn border() -> String {
    rgb(58, 92, 140)
}
pub(super) fn dim() -> String {
    rgb(130, 140, 155)
}
pub(super) fn warn() -> String {
    rgb(240, 190, 90)
}
pub(super) fn good() -> String {
    rgb(120, 210, 150)
}
pub(super) fn bad() -> String {
    rgb(240, 110, 110)
}

/// A colour from cyan to blue to violet, for position `t` in 0..=1.
pub(super) fn gradient(t: f32) -> String {
    let stops = [(80.0, 220.0, 255.0), (70.0, 140.0, 255.0), (150.0, 110.0, 255.0)];
    let t = t.clamp(0.0, 1.0) * 2.0;
    let (a, b, f) = if t < 1.0 { (stops[0], stops[1], t) } else { (stops[1], stops[2], t - 1.0) };
    let mix = |x: f32, y: f32| (x + (y - x) * f) as u8;
    rgb(mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

pub(super) const LOGO: [&str; 3] = ["┏━╸╻  ┏━┓┏━┓╻ ╻", "┣╸ ┃  ┣━┫┗━┓┣━┫", "╹  ┗━╸╹ ╹┗━┛╹ ╹"];
pub(super) const SPIN: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

pub fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            if it.peek() == Some(&'[') {
                it.next();
                for c in it.by_ref() {
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// The screen's width in columns.
pub fn screen_cols() -> usize {
    cols()
}

pub fn width(s: &str) -> usize {
    UnicodeWidthStr::width(strip_ansi(s).as_str())
}

/// Cut a coloured line to `max` columns.
/// `s` cut to `max` visible columns (escape codes kept), ending in "…" when cut; never wider than `max`.
pub(super) fn fit(s: &str, max: usize) -> String {
    if width(s) <= max {
        return s.to_string() + RESET;
    }
    let room = max.saturating_sub(1); // one column for the ellipsis
    let mut out = String::new();
    let mut w = 0;
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            out.push(c);
            if it.peek() == Some(&'[') {
                out.push(it.next().unwrap());
                for c in it.by_ref() {
                    out.push(c);
                    if ('@'..='~').contains(&c) {
                        break;
                    }
                }
            }
            continue;
        }
        let cw = c.width().unwrap_or(0);
        if w + cw > room {
            break;
        }
        w += cw;
        out.push(c);
    }
    if max > 0 {
        out.push('…');
    }
    out + RESET
}

pub(super) fn short(s: &str, n: usize) -> String {
    let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() > n {
        one.chars().take(n.saturating_sub(1)).collect::<String>() + "…"
    } else {
        one
    }
}

pub(super) fn human(n: u64) -> String {
    match n {
        n if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1e6),
        n if n >= 10_000 => format!("{:.0}K", n as f64 / 1e3),
        n if n >= 1_000 => format!("{:.1}K", n as f64 / 1e3),
        n => n.to_string(),
    }
}

pub(super) fn secs(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 60 { format!("{}m{:02}s", s / 60, s % 60) } else { format!("{s}s") }
}

/// The terminal's width in columns (at least 30).
pub(super) fn cols() -> usize {
    terminal::size().map(|(w, _)| w as usize).unwrap_or(80).max(30)
}
