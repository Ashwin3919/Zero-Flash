//! What the live area looks like: pure functions from the pane state (and the screen width) to lines.

use super::style::*;
use super::Pane;
use std::time::Duration;
use unicode_width::UnicodeWidthChar;

/// Lines of the live area for a screen `w` columns wide, and where the cursor goes (line, column).
pub(super) fn render(p: &Pane, w: usize) -> (Vec<String>, usize, usize) {
    let mut lines: Vec<String> = vec![];
    activity(p, w, &mut lines);
    ask_box(p, w, &mut lines);
    menu(p, w, &mut lines);
    let (crow, ccol) = input_box(p, w, &mut lines);
    lines.push(footer(p, w));
    (lines, crow, ccol)
}

/// Queued messages, subagent rows, the running command and the "Working" line.
fn activity(p: &Pane, w: usize, lines: &mut Vec<String>) {
    let spin = SPIN[p.frame % SPIN.len()];
    let now = crate::session::now();
    for q in &p.queued {
        lines.push(fit(&format!("  {}↳ queued{}  {}", dim(), RESET, short(q, w.saturating_sub(14))), w - 1));
    }
    for (i, s) in p.subs.iter().take(6).enumerate() {
        let el = secs(Duration::from_secs_f64((now - s.started).max(0.0)));
        let last = if s.last.is_empty() { String::new() } else { format!(" · {}", short(&s.last, 40)) };
        let selected = p.sub_sel == Some(i);
        let mark = if selected { format!("{}{BOLD}›{RESET}", accent()) } else { " ".into() };
        let open = if selected { format!("  {}⏎ open{RESET}", accent()) } else { String::new() };
        let line = match &s.finished {
            Some(how) => format!(" {mark}\x1b[38;2;120;210;150m✓{RESET} {}subagent{RESET}  {}  {}· {how} · {} turns{RESET}{open}",
                BOLD, short(&s.task, 48), dim(), s.turn),
            None => format!(" {mark}{}{spin}{RESET} {}subagent{RESET}  {}  {}· turn {} {el}{last}{RESET}{open}",
                accent(), BOLD, short(&s.task, 48), dim(), s.turn),
        };
        lines.push(fit(&line, w - 1));
    }
    if p.subs.len() > 6 {
        lines.push(format!("  {}… {} more subagents{RESET}", dim(), p.subs.len() - 6));
    }
    if let Some((d, t)) = &p.tool {
        lines.push(fit(&format!("  {}{spin}{RESET} {}  {}{}{RESET}", accent(), short(d, w.saturating_sub(20)), dim(), secs(t.elapsed())), w - 1));
    }
    if let Some(t) = p.working {
        let word = "Working";
        let shimmer: String = word.chars().enumerate().map(|(i, c)| {
            let d = ((i as i64 - (p.frame as i64 % 14)).abs()) as f32;
            let lift = (1.0 - (d / 3.0)).max(0.0);
            let base = 150.0 + 105.0 * lift;
            format!("{}{c}", rgb((base * 0.55) as u8, (base * 0.8) as u8, base.min(255.0) as u8))
        }).collect();
        lines.push(fit(&format!("  {}⚡{RESET} {BOLD}{shimmer}{RESET}{}  ({} · turn {} · esc to interrupt){RESET}",
            accent(), dim(), secs(t.elapsed()), p.turn.max(1)), w - 1));
    }
}

/// A question waiting for one key (an approval or a confirmation).
fn ask_box(p: &Pane, w: usize, lines: &mut Vec<String>) {
    if let Some(ask) = &p.ask {
        lines.push(format!("{}╭{}╮{RESET}", warn(), "─".repeat(w.saturating_sub(3))));
        for a in ask {
            let body = fit(a, w.saturating_sub(5));
            let pad = w.saturating_sub(5).saturating_sub(width(&body));
            lines.push(format!("{}│{RESET} {body}{} {}│{RESET}", warn(), " ".repeat(pad), warn()));
        }
        lines.push(format!("{}╰{}╯{RESET}", warn(), "─".repeat(w.saturating_sub(3))));
    }
}

/// The / and @ menu under the input.
fn menu(p: &Pane, w: usize, lines: &mut Vec<String>) {
    for (i, (name, about)) in p.popup.iter().enumerate().take(8) {
        let sel = i == p.popup_sel;
        let mark = if sel { format!("{}›{RESET}", accent()) } else { " ".into() };
        let n = if sel { format!("{}{BOLD}{name}{RESET}", accent()) } else { name.clone() };
        let pad = " ".repeat(14usize.saturating_sub(width(name)));
        lines.push(fit(&format!("  {mark} {n:<0}{pad}  {}{about}{RESET}", dim()), w - 1));
    }
}

/// The input box; returns where the cursor goes (line in `lines`, column).
fn input_box(p: &Pane, w: usize, lines: &mut Vec<String>) -> (usize, usize) {
    let inner = w.saturating_sub(4).max(10);
    let b = border();
    lines.push(format!("{b}╭{}╮{RESET}", "─".repeat(w.saturating_sub(3))));
    let (rows, crow, ccol) = wrap_input(&p.input, p.cursor, inner.saturating_sub(2));
    let box_top = lines.len();
    for (i, r) in rows.iter().enumerate() {
        let prefix = if i == 0 { format!("{}›{RESET} ", accent()) } else { "  ".into() };
        let text = if p.input.is_empty() && i == 0 {
            format!("{}Ask flash anything · / for commands · @ for files{RESET}", dim())
        } else {
            r.clone()
        };
        let text = fit(&text, inner.saturating_sub(2));
        let pad = inner.saturating_sub(2).saturating_sub(width(&text));
        lines.push(format!("{b}│{RESET} {prefix}{text}{}{b}│{RESET}", " ".repeat(pad)));
    }
    lines.push(format!("{b}╰{}╯{RESET}", "─".repeat(w.saturating_sub(3))));
    (box_top + crow, 4 + ccol)
}

/// Left: the permission mode and keys (or a hint); right: context use and spend. Narrow screens drop the key
/// hints first, then shorten the right side.
fn footer(p: &Pane, w: usize) -> String {
    // footer: left the mode and keys, right the context and spend
    let s = &p.stats;
    let left = match (&p.hint, &p.viewing) {
        (None, Some(v)) => format!("  {}{BOLD}◆ {v}{RESET}{}  ⏎ message it · esc back{RESET}", accent(), dim()),
        (h, _) => match h {
        Some((h, _)) => format!("  {}{h}{RESET}", warn()),
        None => {
            let perm = match s.permissions.as_str() {
                "yolo" => format!("{}yolo{RESET}", bad()),
                "ask" => format!("{}ask{RESET}", good()),
                _ => format!("{}auto{RESET}", good()),
            };
            let sb = if s.sandbox == "off" || s.sandbox.is_empty() { String::new() } else { format!(" · sandbox {}{}{RESET}", good(), s.sandbox) };
            let keys = if p.working.is_some() { "esc stop · ⏎ queue" } else { "⏎ send · ⇧⏎ newline" };
            let keys = if !p.subs.is_empty() && p.input.is_empty() { format!("↓ open subagent · {keys}") } else { keys.to_string() };
            format!("{}  {perm}{}{sb} · {keys}{RESET}", dim(), dim())
        }
    }};
    let pct = s.window.map(|win| (s.context as f64 / win as f64 * 100.0).min(100.0));
    let ctx = match (pct, s.window) {
        (Some(pc), Some(win)) => {
            let c = if pc > 80.0 { bad() } else if pc > 60.0 { warn() } else { accent() };
            let at = s.compact_at.map(|a| format!(" · compacts at {:.0}%", a as f64 / win as f64 * 100.0)).unwrap_or_default();
            format!("{c}ctx {pc:.0}%{RESET}{}{at}", dim())
        }
        _ => format!("ctx {}", human(s.context)),
    };
    let cost = s.cost.map(|c| format!(" · ${c:.2}")).unwrap_or_default();
    let subs = if s.subagents > 0 { format!(" · {} sub", s.subagents) } else { String::new() };
    let model = s.model.rsplit('/').next().unwrap_or("").to_string();
    let right = if p.viewing.is_some() {
        format!("{ctx}{RESET}  ")
    } else {
        format!("{ctx}{} · ↑{} ↓{}{cost}{subs} · {model}{RESET}  ", dim(), human(s.input), human(s.output))
    };
    // narrow screens: drop the key hints first, then shorten the right side
    let mut left = left;
    if width(&left) + width(&right) + 1 >= w && p.viewing.is_none() {
        if let Some(i) = left.rfind(" · ") {
            if p.hint.is_none() {
                left = left[..i].to_string() + RESET;
            }
        }
    }
    let right = if width(&left) + width(&right) + 1 >= w { format!("{ctx}{}{cost} · {model}{RESET}  ", dim()) } else { right };
    let gap = w.saturating_sub(1).saturating_sub(width(&left) + width(&right));
    let footer = if gap >= 1 { format!("{left}{}{right}", " ".repeat(gap)) } else { fit(&right, w - 1) };
    footer
}

/// The input broken into rows that fit; where the cursor lands (row, column within the row).
pub(super) fn wrap_input(input: &[char], cursor: usize, max: usize) -> (Vec<String>, usize, usize) {
    let mut rows = vec![String::new()];
    let mut wcur = 0;
    let (mut crow, mut ccol) = (0, 0);
    for (i, &c) in input.iter().enumerate() {
        if i == cursor {
            crow = rows.len() - 1;
            ccol = wcur;
        }
        if c == '\n' {
            rows.push(String::new());
            wcur = 0;
            continue;
        }
        let cw = c.width().unwrap_or(0);
        if wcur + cw > max {
            rows.push(String::new());
            wcur = 0;
        }
        rows.last_mut().unwrap().push(c);
        wcur += cw;
    }
    if cursor >= input.len() {
        crow = rows.len() - 1;
        ccol = wcur;
    }
    if rows.len() > 12 {
        // a long message: show the rows around the cursor
        let start = crow.saturating_sub(10);
        let r: Vec<String> = rows[start..(start + 12).min(rows.len())].to_vec();
        return (r, crow - start, ccol);
    }
    (rows, crow, ccol)
}

// ---- the banner --------------------------------------------------------------------------------------------------- //

pub fn banner(model: &str, folder: &str, session: &str, extra: &str) -> String {
    let w = cols().min(78);
    let mut s = String::from("\n");
    let logo_w = LOGO[0].chars().count();
    for (row, l) in LOGO.iter().enumerate() {
        let colored: String = l.chars().enumerate().map(|(i, c)| format!("{}{c}", gradient(i as f32 / logo_w as f32))).collect();
        let bolt = if row == 1 { format!("{}{BOLD}⚡{RESET}", rgb(255, 214, 90)) } else { "  ".into() };
        let tail = match row {
            1 => format!("   {}v{}{RESET}", dim(), env!("CARGO_PKG_VERSION")),
            2 => format!("   {}an agent harness that leaves the decisions to the model{RESET}", dim()),
            _ => String::new(),
        };
        s += &format!("  {bolt} {BOLD}{colored}{RESET}{tail}\n");
    }
    s.push('\n');
    let b = border();
    let rows = [("model", model.to_string()), ("folder", folder.to_string()), ("session", session.to_string())];
    s += &format!("  {b}╭{}╮{RESET}\n", "─".repeat(w.saturating_sub(5)));
    for (k, v) in rows {
        let body = fit(&format!("{}{k:<8}{RESET} {v}", dim()), w.saturating_sub(8));
        let pad = w.saturating_sub(8).saturating_sub(width(&body));
        s += &format!("  {b}│{RESET} {body}{} {b}│{RESET}\n", " ".repeat(pad));
    }
    s += &format!("  {b}╰{}╯{RESET}\n", "─".repeat(w.saturating_sub(5)));
    s += &format!("  {}{extra}{RESET}\n\n", dim());
    s
}

/// The person's message as it goes into the conversation.
pub fn echo_user(text: &str) -> String {
    let mut s = String::from("\n");
    for (i, l) in text.lines().enumerate() {
        let mark = if i == 0 { format!("{}›{RESET}", accent()) } else { " ".into() };
        s += &format!("{mark} {BOLD}{l}{RESET}\n");
    }
    s + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::style::{fit, strip_ansi, width};
    use super::super::{Stats, SubRow};
    use std::time::Instant;
    #[test]
    fn wraps_and_places_cursor() {
        let input: Vec<char> = "hello world\nsecond".chars().collect();
        let (rows, r, c) = wrap_input(&input, input.len(), 8);
        assert_eq!(rows, vec!["hello wo", "rld", "second"]);
        assert_eq!((r, c), (2, 6));
        let (_, r, c) = wrap_input(&input, 3, 8);
        assert_eq!((r, c), (0, 3));
        assert_eq!(width("\x1b[1mab\x1b[0m⚡"), 4);
        assert_eq!(strip_ansi(&fit("\x1b[31mabcdef", 3)), "ab…", "the ellipsis counts toward the width");
        assert_eq!(strip_ansi(&fit("abc", 3)), "abc", "a line that fits is not cut");
        assert_eq!(width(&fit("⚡⚡⚡⚡", 5)), 5, "wide characters are not split");
    }

    fn plain(lines: &[String]) -> Vec<String> {
        lines.iter().map(|l| strip_ansi(l)).collect()
    }

    /// A pane with something in every section.
    fn busy() -> Pane {
        Pane {
            input: "fix the failing test in the parser please, and then run the whole suite".chars().collect(),
            cursor: 3,
            working: Some(Instant::now()),
            turn: 4,
            tool: Some(("cargo test --workspace".into(), Instant::now())),
            subs: vec![SubRow { dir: "/s/1".into(), task: "look at the lexer".into(), started: 0.0, turn: 2, last: "grep".into(), finished: None }],
            queued: vec!["also check the docs".into()],
            ask: Some(vec!["? allow this command?".into(), "$ rm -rf build".into()]),
            popup: vec![("/diff".into(), "file changes".into()), ("/doctor".into(), "check the setup".into())],
            stats: Stats { model: "vendor/model-x".into(), context: 50_000, window: Some(200_000), permissions: "auto".into(), ..Default::default() },
            ..Default::default()
        }
    }

    #[test]
    fn an_idle_pane_is_the_input_box_and_footer() {
        let (lines, row, col) = render(&Pane::default(), 80);
        let text = plain(&lines);
        assert_eq!(lines.len(), 4, "box top, one input row, box bottom, footer: {text:?}");
        assert!(text[1].contains("Ask flash anything"));
        assert_eq!((row, col), (1, 4), "the cursor sits at the start of the input row");
        assert!(text[3].contains("auto") && text[3].contains("⏎ send"));
    }

    #[test]
    fn sections_come_in_order_and_fit_every_width() {
        for w in [30, 50, 80, 160] {
            let (lines, row, _) = render(&busy(), w);
            let text = plain(&lines);
            for l in &lines {
                assert!(width(l) < w, "{w} columns: {:?} is {} wide", strip_ansi(l), width(l));
            }
            let at = |needle: &str| text.iter().position(|l| l.contains(needle)).unwrap_or_else(|| panic!("{needle} missing at {w}: {text:?}"));
            assert!(at("queued") < at("subagent"));
            assert!(at("subagent") < at("Working"));
            assert!(at("Working") < at("allow this command"));
            assert!(at("allow this command") < at("/diff"));
            assert!(at("/diff") < row && row < lines.len() - 1, "the cursor is inside the input box");
        }
    }

    #[test]
    fn the_footer_shows_context_use_and_drops_key_hints_when_narrow() {
        let p = busy();
        let wide = strip_ansi(&footer(&p, 160));
        assert!(wide.contains("ctx 25%") && wide.contains("model-x") && wide.contains("esc stop"), "{wide}");
        let narrow = strip_ansi(&footer(&p, 50));
        assert!(narrow.contains("ctx 25%"), "{narrow}");
        assert!(wide.contains("⏎ queue"), "{wide}");
        assert!(!narrow.contains("⏎ queue"), "the last key hint goes first on a narrow screen: {narrow}");
    }
}
