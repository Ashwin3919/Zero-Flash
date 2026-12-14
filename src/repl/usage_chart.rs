//! The token chart under /status. For every message the person sent, four touching bars: new input, cached
//! input, output, and the context after it. Up to 10 messages show one by one; more are split into 5 groups,
//! and ⏎ zooms into a group (Esc zooms back out), so even a session of hundreds of messages reads at a glance.
//!
//! Read from the session's log/journal.jsonl one line at a time, keeping only a few numbers per message: cheap
//! in memory for any length of session, and it works for old sessions too.

use crate::tui::width;
use serde_json::Value;
use std::io::BufRead;
use std::path::Path;

/// Up to this many messages show one by one; more are split into `GROUPS` groups.
const SINGLES: usize = 10;
const GROUPS: usize = 5;
/// The plot's height in rows; the y-axis is labelled every quarter.
const HEIGHT: usize = 12;
const VERTICAL: [&str; 9] = [" ", "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];
/// The four bars, as patterns for a terminal without colour.
const PATTERN: [&str; 4] = ["█", "▒", "▓", "░"];
const NAMES: [&str; 4] = ["new input", "cached input", "output", "context after it"];

/// 1.2K, 42K, 1M: short, without a needless ".0".
fn human(n: u64) -> String {
    crate::tui::human(n).replace(".0M", "M").replace(".0K", "K")
}

/// What answering one message took.
#[derive(Debug, Default, Clone, PartialEq)]
pub(super) struct Msg {
    pub text: String,
    pub calls: u64,
    /// Input the service had not cached (it includes what was written to the cache).
    pub new: u64,
    pub cached: u64,
    pub output: u64,
    /// Tokens in the context after the last answer to it.
    pub context: Option<u64>,
    pub helpers: u64,
    pub helper_input: u64,
    /// The context was compacted while it was answered.
    pub compacted: bool,
}

/// The journal entries the chart reads; every other line is skipped before it is parsed.
const KINDS: [&str; 4] = [r#""kind":"user""#, r#""kind":"model_call""#, r#""kind":"subagent""#, r#""kind":"compaction""#];

/// Every message the person sent that the model answered, oldest first. Queued messages and context notes
/// belong to the message before them.
pub(super) fn messages(lines: impl Iterator<Item = String>) -> Vec<Msg> {
    let mut out: Vec<Msg> = vec![];
    for line in lines {
        if !KINDS.iter().any(|k| line.contains(k)) {
            continue;
        }
        let Ok(ev) = serde_json::from_str::<Value>(&line) else { continue };
        let n = |k: &str| ev[k].as_u64().unwrap_or(0);
        match ev["kind"].as_str().unwrap_or("") {
            "user" if ev["context_only"] != Value::Bool(true) && ev["queued"] != Value::Bool(true) => {
                out.push(Msg { text: ev["text"].as_str().unwrap_or("").to_string(), ..Msg::default() });
            }
            "model_call" => {
                if out.is_empty() {
                    out.push(Msg { text: "(start)".into(), ..Msg::default() });
                }
                let m = out.last_mut().unwrap();
                m.calls += 1;
                m.new += n("input_tokens").saturating_sub(n("cached_tokens"));
                m.cached += n("cached_tokens");
                m.output += n("output_tokens");
                if ev["purpose"] == "turn" {
                    m.context = Some(n("input_tokens") + n("output_tokens"));
                }
            }
            "subagent" => {
                if let Some(m) = out.last_mut() {
                    m.helpers += 1;
                    m.helper_input += n("input_tokens");
                }
            }
            "compaction" => {
                if let Some(m) = out.last_mut() {
                    m.compacted = true;
                }
            }
            _ => {}
        }
    }
    out.retain(|m| m.calls > 0);
    out
}

/// The messages of a session's journal, read one line at a time.
pub(super) fn read(journal: &Path) -> Vec<Msg> {
    match std::fs::File::open(journal) {
        Ok(f) => messages(std::io::BufReader::new(f).lines().map_while(Result::ok)),
        Err(_) => vec![],
    }
}

/// Messages `.0` to `.1` (not included), counted from 0.
pub(super) type Range = (usize, usize);

/// What a view of `range` shows: its messages one by one when there are few, else `GROUPS` groups as even as
/// can be (the first ones take one more when it does not divide).
pub(super) fn split((from, to): Range) -> Vec<Range> {
    let n = to.saturating_sub(from);
    if n <= SINGLES {
        return (from..to).map(|i| (i, i + 1)).collect();
    }
    let (base, extra) = (n / GROUPS, n % GROUPS);
    let mut at = from;
    (0..GROUPS)
        .map(|g| {
            let r = (at, at + base + usize::from(g < extra));
            at = r.1;
            r
        })
        .collect()
}

/// "#5" for one message, "#41–60" for a group (numbered from 1).
fn name((a, b): Range) -> String {
    if b - a == 1 { format!("#{}", a + 1) } else { format!("#{}–{b}", a + 1) }
}

/// What a range adds up to: its tokens summed, the context as it was at its end.
#[derive(Debug, Default)]
struct Sum {
    new: u64,
    cached: u64,
    output: u64,
    context: Option<u64>,
    helpers: u64,
    helper_input: u64,
    compacted: bool,
}

impl Sum {
    fn of(msgs: &[Msg], (a, b): Range) -> Sum {
        msgs[a..b].iter().fold(Sum::default(), |s, m| Sum {
            new: s.new + m.new,
            cached: s.cached + m.cached,
            output: s.output + m.output,
            context: m.context.or(s.context),
            helpers: s.helpers + m.helpers,
            helper_input: s.helper_input + m.helper_input,
            compacted: s.compacted || m.compacted,
        })
    }
    fn bars(&self) -> [u64; 4] {
        [self.new, self.cached, self.output, self.context.unwrap_or(0)]
    }
}

/// The colours the chart is drawn in.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Ink {
    New,
    Cached,
    Output,
    Context,
    Dim,
    Strong,
}

const BAR_INK: [Ink; 4] = [Ink::New, Ink::Cached, Ink::Output, Ink::Context];

pub(super) struct Style<'a> {
    /// The terminal shows colour: bars are told apart by colour and rise by eighths of a row; without it, by
    /// pattern, in whole rows.
    pub color: bool,
    pub ink: &'a dyn Fn(Ink, &str) -> String,
}

/// A y-axis step (a quarter of the plot's height) at or above a quarter of `max`, that reads well.
fn quarter(max: u64) -> u64 {
    let want = max.div_ceil(4).max(1) as f64;
    let mut p = 1.0;
    while p * 10.0 <= want {
        p *= 10.0;
    }
    let m = [1.0, 1.5, 2.0, 2.5, 3.0, 4.0, 5.0, 6.0, 8.0, 10.0].into_iter().find(|m| m * p >= want).unwrap_or(10.0);
    (m * p) as u64
}

/// One bar's cell in `row` (1 is the bottom).
fn cell(value: u64, top: u64, row: usize, bar_w: usize, bar: usize, st: &Style) -> String {
    let eighths = if value == 0 { 0 } else { ((value as f64 / top as f64) * (HEIGHT * 8) as f64).round().max(1.0) as usize };
    let below = (row - 1) * 8;
    if st.color {
        if eighths <= below {
            return " ".repeat(bar_w);
        }
        (st.ink)(BAR_INK[bar], &VERTICAL[(eighths - below).min(8)].repeat(bar_w))
    } else {
        let rows = if eighths == 0 { 0 } else { ((eighths as f64) / 8.0).round().max(1.0) as usize };
        if rows >= row { PATTERN[bar].repeat(bar_w) } else { " ".repeat(bar_w) }
    }
}

/// `s` cut to `w` columns (with … when cut) and padded to exactly `w`.
fn fit(s: &str, w: usize) -> String {
    let one = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut cut = String::new();
    if width(&one) <= w {
        cut = one;
    } else {
        for c in one.chars() {
            if width(&cut) + width(&c.to_string()) + 1 > w {
                break;
            }
            cut.push(c);
        }
        cut.push('…');
    }
    let pad = w.saturating_sub(width(&cut));
    cut + &" ".repeat(pad)
}

/// The legend: each bar's colour (or pattern) and name.
fn legend(st: &Style) -> String {
    let swatch = |i: usize| if st.color { (st.ink)(BAR_INK[i], "██") } else { PATTERN[i].repeat(2) };
    let parts: Vec<String> = (0..4).map(|i| format!("{} {}", swatch(i), (st.ink)(Ink::Dim, NAMES[i]))).collect();
    format!("{}   {}", parts.join("   "), (st.ink)(Ink::Dim, "↓ compacted"))
}

/// The plot of `groups`, `cols` wide at most: the y-axis, four touching bars per group, and under each group
/// its name and either its message or how many messages it holds. `sel`: the group to highlight.
fn plot(msgs: &[Msg], groups: &[Range], sel: Option<usize>, cols: usize, st: &Style) -> Vec<String> {
    let sums: Vec<Sum> = groups.iter().map(|g| Sum::of(msgs, *g)).collect();
    let max = sums.iter().flat_map(|s| s.bars()).max().unwrap_or(0);
    let q = quarter(max);
    let top = q * 4;
    let fits = |bar_w: usize, gap: usize| 7 + groups.len() * (4 * bar_w + gap) <= cols;
    let (bar_w, gap) = if fits(2, 3) { (2, 3) } else if fits(1, 3) { (1, 3) } else { (1, 2) };
    let slot = 4 * bar_w + gap;
    let dim = |s: &str| (st.ink)(Ink::Dim, s);

    let mut lines = vec![];
    for row in (1..=HEIGHT).rev() {
        let label = if row % (HEIGHT / 4) == 0 { human(q * (row / (HEIGHT / 4)) as u64) } else { String::new() };
        let mut s = format!("{} ", dim(&format!("{label:>5} ┤")));
        for sum in &sums {
            for (i, v) in sum.bars().iter().enumerate() {
                s += &cell(*v, top, row, bar_w, i, st);
            }
            s += &" ".repeat(gap);
        }
        lines.push(s);
    }
    lines.push(dim(&format!("{:>5} ┼{}", "0", "─".repeat(1 + groups.len() * slot))));

    let mut names = " ".repeat(8);
    let mut about = " ".repeat(8);
    for (k, (g, sum)) in groups.iter().zip(&sums).enumerate() {
        let n = format!("{}{}", name(*g), if sum.compacted { " ↓" } else { "" });
        if sel == Some(k) {
            names += &(st.ink)(Ink::Strong, &fit(&format!("▸{n}"), slot));
        } else {
            names += &fit(&n, slot);
        }
        let what = if g.1 - g.0 == 1 { msgs[g.0].text.clone() } else { format!("{} messages", g.1 - g.0) };
        about += &dim(&fit(&what, slot.saturating_sub(1)));
        about.push(' ');
    }
    lines.push(names);
    lines.push(about);
    lines
}

/// The exact numbers of `groups`, one row each.
fn table(msgs: &[Msg], groups: &[Range], sel: Option<usize>, st: &Style) -> Vec<String> {
    let dim = |s: &str| (st.ink)(Ink::Dim, s);
    let num = |n: u64| if n == 0 { "—".to_string() } else { human(n) };
    let mut lines = vec![dim(&format!("  {:<9}{}  {:>7}  {:>7}  {:>7}  {:>7}  helpers", "", fit("message", 28), "new", "cached", "output", "context"))];
    for (k, g) in groups.iter().enumerate() {
        let s = Sum::of(msgs, *g);
        let what = if g.1 - g.0 == 1 { msgs[g.0].text.clone() } else { format!("{} messages", g.1 - g.0) };
        let helpers = if s.helpers == 0 { String::new() } else { format!("{} · {} in", s.helpers, human(s.helper_input)) };
        let row = format!(
            "{:<9}{}  {:>7}  {:>7}  {:>7}  {:>7}  {}",
            name(*g),
            fit(&what, 28),
            num(s.new),
            num(s.cached),
            num(s.output),
            s.context.map(human).unwrap_or_else(|| "—".into()),
            dim(&helpers)
        );
        lines.push(if sel == Some(k) { format!("{} {}", (st.ink)(Ink::Strong, "▸"), row) } else { format!("  {row}") });
    }
    lines
}

/// Everything one view shows: a title with where it is (`trail`: the ranges zoomed through), the legend, the
/// plot of `range`, and its table.
pub(super) fn view(msgs: &[Msg], trail: &[Range], range: Range, sel: Option<usize>, cols: usize, st: &Style) -> Vec<String> {
    let groups = split(range);
    let mut place = format!("all {} message{}", msgs.len(), if msgs.len() == 1 { "" } else { "s" });
    for r in trail.iter().skip(1).chain(std::iter::once(&range)).filter(|r| **r != (0, msgs.len())) {
        place += &format!(" › {}", name(*r));
    }
    let mut lines = vec![format!("{} {}", (st.ink)(Ink::Strong, "tokens per message"), (st.ink)(Ink::Dim, &format!("· {place}"))), legend(st), String::new()];
    lines.extend(plot(msgs, &groups, sel, cols, st));
    lines.push(String::new());
    lines.extend(table(msgs, &groups, sel, st));
    lines
}

/// The chart in the live area, to move through: ← → choose a group, ⏎ or ↓ zoom into it, Esc or ↑ zoom out
/// (Esc at the top closes it, as does q).
pub(super) fn explore(msgs: &[Msg], st: &Style) {
    use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
    let mut trail: Vec<(Range, usize)> = vec![];
    let mut range = (0, msgs.len());
    let mut sel = split(range).len().saturating_sub(1);
    loop {
        let groups = split(range);
        sel = sel.min(groups.len().saturating_sub(1));
        let cols = crate::tui::screen_cols().saturating_sub(6);
        let ranges: Vec<Range> = trail.iter().map(|(r, _)| *r).collect();
        let mut lines = view(msgs, &ranges, range, Some(sel), cols, st);
        let rows = crossterm::terminal::size().map(|(_, h)| h as usize).unwrap_or(50);
        if lines.len() + 8 > rows {
            lines.truncate(lines.len() - groups.len() - 2); // too short a terminal for the table
        }
        let zoom = if groups[sel].1 - groups[sel].0 > 1 { " · ⏎ zoom in" } else { "" };
        let back = if trail.is_empty() { "esc close" } else { "esc zoom out" };
        lines.push((st.ink)(Ink::Dim, &format!("← → choose{zoom} · {back}")));
        crate::tui::set_ask(Some(lines));
        match crate::tui::next_event(std::time::Duration::from_millis(100)) {
            Some(Event::Key(KeyEvent { code, modifiers, kind, .. })) if kind != KeyEventKind::Release => match code {
                KeyCode::Left | KeyCode::Char('h') => sel = sel.saturating_sub(1),
                KeyCode::Right | KeyCode::Char('l') => sel = (sel + 1).min(groups.len() - 1),
                KeyCode::Home => sel = 0,
                KeyCode::End => sel = groups.len() - 1,
                KeyCode::Enter | KeyCode::Down if groups[sel].1 - groups[sel].0 > 1 => {
                    trail.push((range, sel));
                    range = groups[sel];
                    sel = 0;
                }
                KeyCode::Esc | KeyCode::Up | KeyCode::Backspace => match trail.pop() {
                    Some((r, s)) => (range, sel) = (r, s),
                    None => break,
                },
                KeyCode::Char('q') => break,
                KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => break,
                _ => {}
            },
            None => crate::tui::tick(),
            _ => {}
        }
    }
    crate::tui::set_ask(None);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ev(v: Value) -> String {
        v.to_string()
    }

    fn call(purpose: &str, input: u64, cached: u64, output: u64) -> String {
        ev(json!({"kind": "model_call", "purpose": purpose, "input_tokens": input, "cached_tokens": cached, "output_tokens": output}))
    }

    fn user(t: &str) -> String {
        ev(json!({"kind": "user", "text": t}))
    }

    fn plain() -> Style<'static> {
        Style { color: false, ink: &|_, s: &str| s.to_string() }
    }

    /// Colour on, with each ink shown as a tag so tests can see it.
    fn tagged() -> Style<'static> {
        Style { color: true, ink: &|k, s: &str| if k == Ink::Dim || s.trim().is_empty() { s.to_string() } else { format!("<{k:?}>{s}") } }
    }

    fn session(n: u64) -> Vec<Msg> {
        let lines: Vec<String> = (1..=n).flat_map(|i| [user(&format!("m{i}")), call("turn", 1000 * i, 500 * i, 10 * i)]).collect();
        messages(lines.into_iter())
    }

    #[test]
    fn messages_add_up_their_calls_helpers_and_compactions() {
        let lines = vec![
            user("clone the repos"),
            call("turn", 2000, 0, 100),
            call("turn", 3000, 2000, 200),
            ev(json!({"kind": "user", "text": "ran ls", "context_only": true})),
            ev(json!({"kind": "user", "text": "also this", "queued": true})),
            call("judge", 500, 0, 20),
            ev(json!({"kind": "tool_result", "output": "x".repeat(10_000)})),
            user("/help"),
            user("what is in them"),
            call("turn", 9000, 3000, 400),
            ev(json!({"kind": "compaction", "tokens_before": 9000})),
            ev(json!({"kind": "subagent", "input_tokens": 400_000})),
            ev(json!({"kind": "subagent", "input_tokens": 100_000})),
        ];
        let m = messages(lines.into_iter());
        assert_eq!(m.len(), 2, "a message nothing answered is left out: {m:?}");
        assert_eq!((m[0].calls, m[0].new, m[0].cached, m[0].output), (3, 3500, 2000, 320));
        assert_eq!(m[0].context, Some(3200), "the context is the last answer's, not the judge's");
        assert!(!m[0].compacted && m[1].compacted);
        assert_eq!((m[1].helpers, m[1].helper_input, m[1].context), (2, 500_000, Some(9400)));
    }

    #[test]
    fn the_journal_is_read_from_its_file() {
        let dir = std::env::temp_dir().join(format!("flash-chart-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("journal.jsonl");
        std::fs::write(&f, [user("hi"), call("turn", 10, 0, 1)].join("\n")).unwrap();
        assert_eq!(read(&f).len(), 1);
        assert!(read(&dir.join("missing.jsonl")).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn up_to_ten_messages_show_one_by_one_and_more_split_into_five_groups() {
        assert_eq!(split((0, 3)), vec![(0, 1), (1, 2), (2, 3)]);
        assert_eq!(split((40, 50)).len(), 10);
        assert_eq!(split((0, 100)), vec![(0, 20), (20, 40), (40, 60), (60, 80), (80, 100)]);
        assert_eq!(split((0, 16)), vec![(0, 4), (4, 7), (7, 10), (10, 13), (13, 16)], "as even as can be");
        for n in [11, 37, 101, 999] {
            let g = split((0, n));
            assert_eq!(g.len(), 5);
            assert!(g.windows(2).all(|w| w[0].1 == w[1].0) && g[0].0 == 0 && g[4].1 == n, "no gaps: {g:?}");
        }
        assert_eq!((name((40, 60)), name((4, 5))), ("#41–60".to_string(), "#5".to_string()));
    }

    #[test]
    fn a_group_sums_its_tokens_and_keeps_the_context_at_its_end() {
        let m = session(4);
        let s = Sum::of(&m, (1, 3));
        assert_eq!((s.new, s.cached, s.output, s.context), (2500, 2500, 50, Some(3030)));
    }

    #[test]
    fn the_y_axis_steps_read_well() {
        assert_eq!(quarter(61_403), 20_000);
        assert_eq!(quarter(116_000), 30_000);
        assert_eq!(quarter(4_000), 1_000);
        assert_eq!(quarter(0), 1);
    }

    #[test]
    fn the_plot_has_four_touching_bars_per_group_drawn_to_scale() {
        let m = messages(vec![user("small"), call("turn", 10_000, 8_000, 1_000), user("big"), call("turn", 40_000, 0, 2_000)].into_iter());
        let lines = plot(&m, &split((0, 2)), None, 100, &plain());
        assert_eq!(lines.len(), HEIGHT + 3);
        let bottom = &lines[HEIGHT - 1];
        assert!(bottom.contains("██▒▒▓▓░░"), "the four bars touch: {bottom}");
        // rows filled at a column: the plot starts at column 8, and each group takes 4 bars of 2 and a gap of 3
        let height = |col: usize| lines[..HEIGHT].iter().filter(|l| l.chars().nth(col).is_some_and(|c| c != ' ')).count();
        assert!(height(8 + 11) > 3 * height(8), "the bigger new input is the taller bar:\n{}", lines.join("\n"));
        assert!(height(8 + 2) > height(8), "the first message's cached input is taller than its new input");
        assert!(lines[HEIGHT + 1].contains("#1") && lines[HEIGHT + 1].contains("#2"));
        assert!(lines[HEIGHT + 2].contains("small") && lines[HEIGHT + 2].contains("big"));
        assert!(lines[0].contains("60K ┤") && lines[HEIGHT].contains("0 ┼"), "{}", lines[0]);
    }

    #[test]
    fn in_colour_small_values_still_show_and_the_choice_is_highlighted() {
        let m = messages(vec![user("a"), call("turn", 100_000, 0, 100), user("b"), call("turn", 50_000, 0, 10)].into_iter());
        let lines = plot(&m, &split((0, 2)), Some(1), 100, &tagged());
        let bottom = &lines[HEIGHT - 1];
        assert!(bottom.contains("<Output>▁▁"), "a tiny output is a sliver, not nothing: {bottom}");
        assert!(lines[HEIGHT + 1].contains("<Strong>▸#2"), "{}", lines[HEIGHT + 1]);
    }

    #[test]
    fn many_messages_show_as_five_groups_and_the_view_says_where_it_is() {
        let m = session(100);
        let v = view(&m, &[], (0, 100), None, 100, &plain());
        assert!(v[0].contains("tokens per message · all 100 messages"));
        assert!(v.iter().any(|l| l.contains("#1–20") && l.contains("#81–100")), "{}", v.join("\n"));
        assert!(v.iter().any(|l| l.contains("20 messages")));
        let zoomed = view(&m, &[(0, 100), (40, 60)], (48, 52), Some(0), 100, &plain());
        assert!(zoomed[0].contains("all 100 messages › #41–60 › #49–52"), "{}", zoomed[0]);
        assert!(zoomed.iter().any(|l| l.contains("m49") && l.contains("m52")), "single messages show their text");
        let widths: Vec<usize> = zoomed[3..3 + HEIGHT].iter().map(|l| width(l)).collect();
        assert!(widths.windows(2).all(|w| w[0] == w[1]), "plot rows line up: {widths:?}");
    }

    #[test]
    fn the_plot_fits_a_narrow_terminal() {
        let m = session(10);
        for cols in [60, 80, 120] {
            let lines = plot(&m, &split((0, 10)), None, cols, &plain());
            assert!(lines.iter().all(|l| width(l) <= cols.max(77)), "{cols} columns:\n{}", lines.join("\n"));
        }
    }
}
