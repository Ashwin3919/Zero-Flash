//! The chat interface: the conversation scrolls in the terminal as usual, with a live area pinned under it:
//! what is running (the model, the current command, every subagent), the input box, and a footer with context use,
//! compaction point, tokens and cost. Everything printed goes through `print_above`, which lifts the live area,
//! prints, and puts it back, so the terminal keeps its own scrollback and selection.

#[macro_export]
macro_rules! out {
    () => { $crate::tui::line("") };
    ($($t:tt)*) => { $crate::tui::line(&format!($($t)*)) };
}

use crossterm::cursor::{MoveToColumn, MoveUp};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal::{self, Clear, ClearType};
use crossterm::{execute, queue};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

// ---- colours ------------------------------------------------------------------------------------------------------ //

fn rgb(r: u8, g: u8, b: u8) -> String {
    format!("\x1b[38;2;{r};{g};{b}m")
}
const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
fn accent() -> String {
    rgb(88, 166, 255)
}
fn border() -> String {
    rgb(58, 92, 140)
}
fn dim() -> String {
    rgb(130, 140, 155)
}
fn warn() -> String {
    rgb(240, 190, 90)
}
fn good() -> String {
    rgb(120, 210, 150)
}
fn bad() -> String {
    rgb(240, 110, 110)
}

/// A colour from cyan to blue to violet, for position `t` in 0..=1.
fn gradient(t: f32) -> String {
    let stops = [(80.0, 220.0, 255.0), (70.0, 140.0, 255.0), (150.0, 110.0, 255.0)];
    let t = t.clamp(0.0, 1.0) * 2.0;
    let (a, b, f) = if t < 1.0 { (stops[0], stops[1], t) } else { (stops[1], stops[2], t - 1.0) };
    let mix = |x: f32, y: f32| (x + (y - x) * f) as u8;
    rgb(mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

const LOGO: [&str; 3] = ["┏━╸╻  ┏━┓┏━┓╻ ╻", "┣╸ ┃  ┣━┫┗━┓┣━┫", "╹  ┗━╸╹ ╹┗━┛╹ ╹"];
const SPIN: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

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
fn fit(s: &str, max: usize) -> String {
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
        if w + cw > max {
            out.push('…');
            break;
        }
        w += cw;
        out.push(c);
    }
    out + RESET
}

fn short(s: &str, n: usize) -> String {
    let one: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one.chars().count() > n {
        one.chars().take(n.saturating_sub(1)).collect::<String>() + "…"
    } else {
        one
    }
}

fn human(n: u64) -> String {
    match n {
        n if n >= 1_000_000 => format!("{:.1}M", n as f64 / 1e6),
        n if n >= 10_000 => format!("{:.0}K", n as f64 / 1e3),
        n if n >= 1_000 => format!("{:.1}K", n as f64 / 1e3),
        n => n.to_string(),
    }
}

fn secs(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 60 { format!("{}m{:02}s", s / 60, s % 60) } else { format!("{s}s") }
}

// ---- state -------------------------------------------------------------------------------------------------------- //

#[derive(Clone, Default)]
pub struct Stats {
    pub model: String,
    pub context: u64,
    pub window: Option<u64>,
    pub compact_at: Option<u64>,
    pub input: u64,
    pub output: u64,
    pub cost: Option<f64>,
    pub permissions: String,
    pub sandbox: String,
    pub subagents: u64,
}

pub struct SubRow {
    pub dir: String,
    pub task: String,
    pub started: f64,
    pub turn: u64,
    pub last: String,
}

#[derive(Default)]
struct Pane {
    input: Vec<char>,
    cursor: usize,
    working: Option<Instant>,
    turn: u64,
    tool: Option<(String, Instant)>,
    subs: Vec<SubRow>,
    stats: Stats,
    popup: Vec<(String, String)>,
    popup_sel: usize,
    ask: Option<Vec<String>>,
    queued: Vec<String>,
    hint: Option<(String, Instant)>,
    running_dir: Option<PathBuf>,
    drawn: usize,
    cursor_row: usize,
    frame: usize,
    partial: String,
    /// The selected subagent row (↓ in an empty input), to open with Enter.
    sub_sel: Option<usize>,
    /// While a subagent is open, the main session's output waits here.
    holding: bool,
    held: String,
    /// The footer while a subagent is open.
    viewing: Option<String>,
}

static SCREEN: Mutex<Option<Pane>> = Mutex::new(None);

pub fn active() -> bool {
    SCREEN.lock().map(|g| g.is_some()).unwrap_or(false)
}

fn cols() -> usize {
    terminal::size().map(|(w, _)| w as usize).unwrap_or(80).max(30)
}

/// Raw mode on, the pane drawn. Off again with `stop` (also on panic).
pub fn start(running_dir: Option<PathBuf>) -> std::io::Result<()> {
    terminal::enable_raw_mode()?;
    let mut out = std::io::stdout();
    let _ = execute!(out, event::EnableBracketedPaste);
    if terminal::supports_keyboard_enhancement().unwrap_or(false) {
        let _ = execute!(out, event::PushKeyboardEnhancementFlags(event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES));
    }
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        stop();
        prev(info);
    }));
    *SCREEN.lock().unwrap() = Some(Pane { running_dir, ..Default::default() });
    redraw();
    Ok(())
}

pub fn stop() {
    let mut g = match SCREEN.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if let Some(p) = g.as_mut() {
        let mut out = std::io::stdout();
        erase(p, &mut out);
        let _ = out.flush();
    }
    *g = None;
    let mut out = std::io::stdout();
    if terminal::supports_keyboard_enhancement().unwrap_or(false) {
        let _ = execute!(out, event::PopKeyboardEnhancementFlags);
    }
    let _ = execute!(out, event::DisableBracketedPaste);
    let _ = terminal::disable_raw_mode();
}

/// Off for a while (an editor takes the terminal), then `resume`.
pub fn suspend() -> Option<PathBuf> {
    let dir = SCREEN.lock().ok().and_then(|g| g.as_ref().and_then(|p| p.running_dir.clone()));
    stop();
    dir
}

pub fn resume(dir: Option<PathBuf>) {
    let _ = start(dir);
}

fn erase(p: &mut Pane, out: &mut impl Write) {
    if p.drawn > 0 {
        if p.cursor_row > 0 {
            let _ = queue!(out, MoveUp(p.cursor_row as u16));
        }
        let _ = queue!(out, MoveToColumn(0), Clear(ClearType::FromCursorDown));
    }
    p.drawn = 0;
    p.cursor_row = 0;
}

fn draw(p: &mut Pane, out: &mut impl Write) {
    let (lines, crow, ccol) = render(p);
    for (i, l) in lines.iter().enumerate() {
        let _ = write!(out, "{l}");
        if i + 1 < lines.len() {
            let _ = write!(out, "\r\n");
        }
    }
    let up = lines.len().saturating_sub(1) - crow.min(lines.len().saturating_sub(1));
    if up > 0 {
        let _ = queue!(out, MoveUp(up as u16));
    }
    let _ = queue!(out, MoveToColumn(ccol as u16));
    p.drawn = lines.len();
    p.cursor_row = crow;
}

pub fn redraw() {
    let mut g = SCREEN.lock().unwrap();
    if let Some(p) = g.as_mut() {
        let mut out = std::io::stdout();
        let _ = queue!(out, crossterm::cursor::Hide);
        erase(p, &mut out);
        draw(p, &mut out);
        let _ = queue!(out, crossterm::cursor::Show);
        let _ = out.flush();
    }
}

/// Print whole lines above the live area (a partial last line waits for its newline).
pub fn print_above(text: &str) {
    {
        let mut g = SCREEN.lock().unwrap();
        if let Some(p) = g.as_mut() {
            if p.holding {
                p.held.push_str(text);
                return;
            }
        }
    }
    print_view(text);
}

/// While a subagent is open: the main session's output waits (`hold(true)`); `hold(false)` prints it.
pub fn hold(on: bool, viewing: Option<String>) {
    let held = {
        let mut g = SCREEN.lock().unwrap();
        let Some(p) = g.as_mut() else { return };
        p.holding = on;
        p.viewing = viewing;
        p.sub_sel = None;
        if on { String::new() } else { std::mem::take(&mut p.held) }
    };
    if !held.is_empty() {
        print_view(&held);
    }
    redraw();
}

/// Print above the live area even while holding (the open subagent's lines).
pub fn print_view(text: &str) {
    let mut g = SCREEN.lock().unwrap();
    let Some(p) = g.as_mut() else {
        print!("{text}");
        let _ = std::io::stdout().flush();
        return;
    };
    p.partial.push_str(text);
    let Some(end) = p.partial.rfind('\n') else { return };
    let ready: String = p.partial.drain(..=end).collect();
    let mut out = std::io::stdout();
    let _ = queue!(out, crossterm::cursor::Hide);
    erase(p, &mut out);
    let _ = write!(out, "{}", ready.replace('\n', "\r\n"));
    draw(p, &mut out);
    let _ = queue!(out, crossterm::cursor::Show);
    let _ = out.flush();
}

/// One line above the live area, or on stderr when the interface is off.
pub fn line(s: &str) {
    if active() {
        print_above(&format!("{s}\n"));
    } else {
        eprintln!("{s}");
    }
}

fn with<R>(f: impl FnOnce(&mut Pane) -> R) -> Option<R> {
    let r = SCREEN.lock().unwrap().as_mut().map(f);
    redraw();
    r
}

pub fn set_stats(s: Stats) {
    with(|p| p.stats = s);
}
pub fn set_working(on: bool) {
    with(|p| {
        p.working = on.then(Instant::now);
        p.tool = None;
        if !on {
            p.subs.clear();
            p.queued.clear();
        }
    });
}
pub fn set_turn(n: u64) {
    with(|p| p.turn = n);
}
pub fn set_tool(t: Option<String>) {
    with(|p| p.tool = t.map(|d| (d, Instant::now())));
}
pub fn queued(msg: &str) {
    with(|p| p.queued.push(msg.to_string()));
}
pub fn delivered() {
    with(|p| {
        if !p.queued.is_empty() {
            p.queued.remove(0);
        }
    });
}
pub fn hint(s: &str) {
    with(|p| p.hint = Some((s.to_string(), Instant::now())));
}
/// Put text in the input box (the person can edit and send it again).
pub fn set_input(text: &str) {
    with(|p| {
        p.input = text.chars().collect();
        p.cursor = p.input.len();
    });
}

pub fn set_ask(lines: Option<Vec<String>>) {
    with(|p| p.ask = lines);
}

/// Animate, and pick up subagents from <session>/.state/running/.
pub fn tick() {
    with(|p| {
        p.frame = p.frame.wrapping_add(1);
        if p.frame % 4 == 0 {
            if let Some(dir) = &p.running_dir {
                p.subs = read_running(dir);
            }
        }
        if p.hint.as_ref().map(|(_, t)| t.elapsed() > Duration::from_secs(4)).unwrap_or(false) {
            p.hint = None;
        }
    });
}

fn read_running(dir: &PathBuf) -> Vec<SubRow> {
    let mut rows = vec![];
    for e in std::fs::read_dir(dir).map(|d| d.flatten().collect::<Vec<_>>()).unwrap_or_default() {
        let Ok(v) = std::fs::read(e.path()).map(|b| serde_json::from_slice::<serde_json::Value>(&b).unwrap_or_default()) else { continue };
        let pid = v["pid"].as_i64().unwrap_or(0) as i32;
        if pid > 0 && unsafe { libc::kill(pid, 0) } != 0 {
            let _ = std::fs::remove_file(e.path()); // it died without cleaning up
            continue;
        }
        rows.push(SubRow {
            dir: v["dir"].as_str().unwrap_or("").to_string(),
            task: v["task"].as_str().unwrap_or("").to_string(),
            started: v["started"].as_f64().unwrap_or(0.0),
            turn: v["turn"].as_u64().unwrap_or(0),
            last: v["last"].as_str().unwrap_or("").to_string(),
        });
    }
    rows.sort_by(|a, b| a.started.partial_cmp(&b.started).unwrap_or(std::cmp::Ordering::Equal));
    rows
}

// ---- rendering ---------------------------------------------------------------------------------------------------- //

/// Lines of the live area, and where the cursor goes (line, column).
fn render(p: &Pane) -> (Vec<String>, usize, usize) {
    let w = cols();
    let inner = w.saturating_sub(4).max(10);
    let spin = SPIN[p.frame % SPIN.len()];
    let mut lines: Vec<String> = vec![];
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
        lines.push(fit(&format!(" {mark}{}{spin}{RESET} {}subagent{RESET}  {}  {}· turn {} {el}{last}{RESET}{open}",
            accent(), BOLD, short(&s.task, 48), dim(), s.turn), w - 1));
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
    if let Some(ask) = &p.ask {
        lines.push(format!("{}╭{}╮{RESET}", warn(), "─".repeat(w.saturating_sub(3))));
        for a in ask {
            let body = fit(a, w.saturating_sub(5));
            let pad = w.saturating_sub(5).saturating_sub(width(&body));
            lines.push(format!("{}│{RESET} {body}{} {}│{RESET}", warn(), " ".repeat(pad), warn()));
        }
        lines.push(format!("{}╰{}╯{RESET}", warn(), "─".repeat(w.saturating_sub(3))));
    }
    for (i, (name, about)) in p.popup.iter().enumerate().take(8) {
        let sel = i == p.popup_sel;
        let mark = if sel { format!("{}›{RESET}", accent()) } else { " ".into() };
        let n = if sel { format!("{}{BOLD}{name}{RESET}", accent()) } else { name.clone() };
        lines.push(fit(&format!("  {mark} {n:<0}{}  {}{RESET}", " ".repeat(14usize.saturating_sub(width(name))), format!("{}{about}", dim())), w - 1));
    }

    // the input box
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
    lines.push(footer);

    (lines, box_top + crow, 4 + ccol)
}

/// The input broken into rows that fit; where the cursor lands (row, column within the row).
fn wrap_input(input: &[char], cursor: usize, max: usize) -> (Vec<String>, usize, usize) {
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

// ---- input -------------------------------------------------------------------------------------------------------- //

pub enum Input {
    Submit(String),
    Quit,
    /// Esc or Ctrl+C while working; Ctrl+C with an empty box when idle shows a hint first.
    Interrupt,
    /// Enter on a selected subagent row: its session folder.
    Open(String),
    None,
}

pub struct Editor {
    pub history: Vec<String>,
    hist_pos: Option<usize>,
    draft: Vec<char>,
    last_ctrl_c: Option<Instant>,
    pub complete: Box<dyn Fn(&str) -> Vec<(String, String)> + Send>,
}

impl Editor {
    pub fn new(history: Vec<String>, complete: Box<dyn Fn(&str) -> Vec<(String, String)> + Send>) -> Editor {
        Editor { history, hist_pos: None, draft: vec![], last_ctrl_c: None, complete }
    }

    fn refresh_popup(&self, p: &mut Pane) {
        let text: String = p.input.iter().collect();
        let before: String = p.input[..p.cursor].iter().collect();
        let word = before.rsplit(char::is_whitespace).next().unwrap_or("");
        p.popup = if (text.starts_with('/') && !text.contains(' ')) || word.starts_with('@') {
            (self.complete)(&before)
        } else {
            vec![]
        };
        if p.popup_sel >= p.popup.len() {
            p.popup_sel = 0;
        }
    }

    /// Apply the selected completion to the word at the cursor.
    fn accept(&self, p: &mut Pane) -> bool {
        let Some((choice, _)) = p.popup.get(p.popup_sel).cloned() else { return false };
        let before: String = p.input[..p.cursor].iter().collect();
        let start = before.rfind(char::is_whitespace).map(|i| before[..=i].chars().count()).unwrap_or(0);
        let after: Vec<char> = p.input[p.cursor..].to_vec();
        let mut new: Vec<char> = p.input[..start].to_vec();
        new.extend(choice.chars());
        if !choice.ends_with('/') {
            new.push(' ');
        }
        p.cursor = new.len();
        new.extend(after);
        p.input = new;
        p.popup.clear();
        true
    }

    /// Handle one event; `working`: a turn runs (Enter queues, Esc interrupts).
    pub fn handle(&mut self, ev: Event, working: bool) -> Input {
        let mut result = Input::None;
        let mut g = SCREEN.lock().unwrap();
        let Some(p) = g.as_mut() else { return Input::None };
        match ev {
            Event::Paste(s) => {
                let s = s.replace("\r\n", "\n").replace('\r', "\n");
                for c in s.chars() {
                    p.input.insert(p.cursor, c);
                    p.cursor += 1;
                }
            }
            Event::Key(KeyEvent { code, modifiers, kind, .. }) if kind != KeyEventKind::Release => {
                let ctrl = modifiers.contains(KeyModifiers::CONTROL);
                let alt = modifiers.contains(KeyModifiers::ALT);
                let shift = modifiers.contains(KeyModifiers::SHIFT);
                match code {
                    KeyCode::Char('c') if ctrl => {
                        if working {
                            result = Input::Interrupt;
                        } else if !p.input.is_empty() {
                            p.input.clear();
                            p.cursor = 0;
                        } else if self.last_ctrl_c.map(|t| t.elapsed() < Duration::from_secs(2)).unwrap_or(false) {
                            result = Input::Quit;
                        } else {
                            self.last_ctrl_c = Some(Instant::now());
                            p.hint = Some(("press Ctrl+C again to quit".into(), Instant::now()));
                        }
                    }
                    KeyCode::Char('d') if ctrl && p.input.is_empty() && !working => result = Input::Quit,
                    KeyCode::Char('j') if ctrl => {
                        p.input.insert(p.cursor, '\n');
                        p.cursor += 1;
                    }
                    KeyCode::Char('a') if ctrl => p.cursor = line_start(&p.input, p.cursor),
                    KeyCode::Char('e') if ctrl => p.cursor = line_end(&p.input, p.cursor),
                    KeyCode::Char('u') if ctrl => {
                        let s = line_start(&p.input, p.cursor);
                        p.input.drain(s..p.cursor);
                        p.cursor = s;
                    }
                    KeyCode::Char('k') if ctrl => {
                        let e = line_end(&p.input, p.cursor);
                        p.input.drain(p.cursor..e);
                    }
                    KeyCode::Char('w') if ctrl => {
                        let mut s = p.cursor;
                        while s > 0 && p.input[s - 1] == ' ' {
                            s -= 1;
                        }
                        while s > 0 && p.input[s - 1] != ' ' && p.input[s - 1] != '\n' {
                            s -= 1;
                        }
                        p.input.drain(s..p.cursor);
                        p.cursor = s;
                    }
                    KeyCode::Char('l') if ctrl => {
                        drop(g);
                        let mut out = std::io::stdout();
                        let _ = execute!(out, Clear(ClearType::All), crossterm::cursor::MoveTo(0, 0));
                        if let Some(p) = SCREEN.lock().unwrap().as_mut() {
                            p.drawn = 0;
                            p.cursor_row = 0;
                        }
                        redraw();
                        return Input::None;
                    }
                    KeyCode::Char(c) if !ctrl => {
                        p.sub_sel = None;
                        p.input.insert(p.cursor, c);
                        p.cursor += 1;
                        self.hist_pos = None;
                    }
                    KeyCode::Enter if shift || alt => {
                        p.input.insert(p.cursor, '\n');
                        p.cursor += 1;
                    }
                    KeyCode::Enter if p.sub_sel.is_some() && p.input.is_empty() => {
                        if let Some(s) = p.sub_sel.and_then(|i| p.subs.get(i)) {
                            result = Input::Open(s.dir.clone());
                        }
                        p.sub_sel = None;
                    }
                    KeyCode::Down if p.input.is_empty() && p.popup.is_empty() && !p.subs.is_empty() => {
                        p.sub_sel = Some(p.sub_sel.map(|i| (i + 1).min(p.subs.len().min(6) - 1)).unwrap_or(0));
                    }
                    KeyCode::Up if p.sub_sel.is_some() => {
                        p.sub_sel = match p.sub_sel { Some(0) | None => None, Some(i) => Some(i - 1) };
                    }
                    KeyCode::Esc if p.sub_sel.is_some() => p.sub_sel = None,
                    KeyCode::Enter => {
                        // a selected /command completes before it is sent
                        if !p.popup.is_empty() && p.input.first() == Some(&'/') && !p.input.contains(&' ') {
                            let choice = p.popup[p.popup_sel].0.clone();
                            p.input = choice.chars().collect();
                        }
                        let text: String = p.input.iter().collect();
                        // a trailing backslash continues the message on a new line
                        if text.ends_with('\\') && !working {
                            p.input.pop();
                            p.input.push('\n');
                            p.cursor = p.input.len();
                        } else if !text.trim().is_empty() {
                            if self.history.last() != Some(&text) {
                                self.history.push(text.clone());
                            }
                            self.hist_pos = None;
                            p.input.clear();
                            p.cursor = 0;
                            p.popup.clear();
                            result = Input::Submit(text);
                        }
                    }
                    KeyCode::Tab => {
                        if p.popup.is_empty() {
                            self.refresh_popup(p);
                        }
                        if p.popup.len() == 1 || (!p.popup.is_empty() && p.popup_sel > 0) {
                            self.accept(p);
                        } else if !p.popup.is_empty() {
                            // several: Tab moves through them
                            p.popup_sel = (p.popup_sel + 1) % p.popup.len();
                        }
                    }
                    KeyCode::BackTab if !p.popup.is_empty() => p.popup_sel = (p.popup_sel + p.popup.len() - 1) % p.popup.len(),
                    KeyCode::Backspace => {
                        if p.cursor > 0 {
                            p.cursor -= 1;
                            p.input.remove(p.cursor);
                        }
                    }
                    KeyCode::Delete => {
                        if p.cursor < p.input.len() {
                            p.input.remove(p.cursor);
                        }
                    }
                    KeyCode::Left => p.cursor = p.cursor.saturating_sub(1),
                    KeyCode::Right => p.cursor = (p.cursor + 1).min(p.input.len()),
                    KeyCode::Home => p.cursor = line_start(&p.input, p.cursor),
                    KeyCode::End => p.cursor = line_end(&p.input, p.cursor),
                    KeyCode::Up if !p.popup.is_empty() => p.popup_sel = p.popup_sel.saturating_sub(1),
                    KeyCode::Down if !p.popup.is_empty() => p.popup_sel = (p.popup_sel + 1).min(p.popup.len() - 1),
                    KeyCode::Up => {
                        let ls = line_start(&p.input, p.cursor);
                        if ls > 0 {
                            p.cursor = ls - 1; // the line above (its end)
                        } else if !self.history.is_empty() {
                            let pos = match self.hist_pos {
                                None => {
                                    self.draft = p.input.clone();
                                    self.history.len() - 1
                                }
                                Some(0) => 0,
                                Some(i) => i - 1,
                            };
                            self.hist_pos = Some(pos);
                            p.input = self.history[pos].chars().collect();
                            p.cursor = p.input.len();
                        }
                    }
                    KeyCode::Down => {
                        let le = line_end(&p.input, p.cursor);
                        if le < p.input.len() {
                            p.cursor = line_end(&p.input, le + 1);
                        } else if let Some(i) = self.hist_pos {
                            if i + 1 < self.history.len() {
                                self.hist_pos = Some(i + 1);
                                p.input = self.history[i + 1].chars().collect();
                            } else {
                                self.hist_pos = None;
                                p.input = std::mem::take(&mut self.draft);
                            }
                            p.cursor = p.input.len();
                        }
                    }
                    KeyCode::Esc => {
                        if !p.popup.is_empty() {
                            p.popup.clear();
                        } else if working {
                            result = Input::Interrupt;
                        }
                    }
                    _ => {}
                }
                if !matches!(code, KeyCode::Tab | KeyCode::BackTab | KeyCode::Up | KeyCode::Down | KeyCode::Esc) {
                    self.refresh_popup(p);
                }
            }
            Event::Resize(..) => {}
            _ => {}
        }
        drop(g);
        redraw();
        result
    }
}

fn line_start(input: &[char], cursor: usize) -> usize {
    input[..cursor].iter().rposition(|&c| c == '\n').map(|i| i + 1).unwrap_or(0)
}
fn line_end(input: &[char], cursor: usize) -> usize {
    input[cursor..].iter().position(|&c| c == '\n').map(|i| cursor + i).unwrap_or(input.len())
}

/// The next event within `timeout`.
pub fn next_event(timeout: Duration) -> Option<Event> {
    if event::poll(timeout).unwrap_or(false) { event::read().ok() } else { None }
}

/// A one-key choice in the live area: returns the key pressed among `keys` (Esc and Ctrl+C give 'n').
pub fn choose(lines: Vec<String>, keys: &[char]) -> char {
    set_ask(Some(lines));
    let answer = loop {
        match next_event(Duration::from_millis(100)) {
            Some(Event::Key(KeyEvent { code, modifiers, kind, .. })) if kind != KeyEventKind::Release => match code {
                KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => break 'n',
                KeyCode::Esc => break 'n',
                KeyCode::Enter if keys.contains(&'y') => break 'y',
                KeyCode::Char(c) if keys.contains(&c.to_ascii_lowercase()) => break c.to_ascii_lowercase(),
                _ => {}
            },
            None => tick(),
            _ => {}
        }
    };
    set_ask(None);
    answer
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wraps_and_places_cursor() {
        let input: Vec<char> = "hello world\nsecond".chars().collect();
        let (rows, r, c) = wrap_input(&input, input.len(), 8);
        assert_eq!(rows, vec!["hello wo", "rld", "second"]);
        assert_eq!((r, c), (2, 6));
        let (_, r, c) = wrap_input(&input, 3, 8);
        assert_eq!((r, c), (0, 3));
        assert_eq!(width("\x1b[1mab\x1b[0m⚡"), 4);
        assert_eq!(strip_ansi(&fit("\x1b[31mabcdef", 3)), "abc…");
    }
}
