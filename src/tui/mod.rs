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
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

mod editor;
mod render;
mod style;

pub use editor::{Completer, Editor, Input};
pub use render::{banner, echo_user};
pub use style::{human, screen_cols, secs, strip_ansi, width};
use render::render;
use style::cols;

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
    /// How it ended, once it has (the row stays until the person's next message).
    pub finished: Option<String>,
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
    /// How the live area was last drawn: each line's width, the cursor's column, and the screen width then.
    /// A narrower window re-wraps those lines onto more rows, and `erase` has to go up that many.
    widths: Vec<usize>,
    cursor_col: usize,
    drawn_cols: usize,
    /// The lines last drawn: a redraw that would draw the same again writes nothing (an idle chat redrew
    /// itself ten times a second, which flickers in a terminal left in the background).
    shown: Vec<String>,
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

/// The one terminal this process draws on. It is shared by the thread reading keys and the worker streaming the
/// model's output, so every access goes through `screen()`; nothing else touches the mutex.
static SCREEN: Mutex<Option<Pane>> = Mutex::new(None);

/// The live area's state, or None while the interface is off. A panic elsewhere while drawing does not poison
/// it for good: the state is still usable and the terminal still has to be restored.
fn screen() -> MutexGuard<'static, Option<Pane>> {
    SCREEN.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn active() -> bool {
    screen().is_some()
}

/// Raw mode on, the pane drawn. Off again with `stop` (also when the main thread panics).
pub fn start(running_dir: Option<PathBuf>) -> std::io::Result<()> {
    terminal::enable_raw_mode()?;
    let mut out = std::io::stdout();
    let _ = execute!(out, event::EnableBracketedPaste);
    if terminal::supports_keyboard_enhancement().unwrap_or(false) {
        let _ = execute!(out, event::PushKeyboardEnhancementFlags(event::KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES));
    }
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        // Only the main thread's panic ends the chat. A panic on a worker or helper thread is reported where it
        // is joined; taking the pane down for it would leave the chat running with no input box. Its message goes
        // above the live area, since a raw write would land on top of the input box.
        if std::thread::current().name() == Some("main") {
            stop();
            prev(info);
        } else if !note_above(&format!("flash: a background task failed: {info}")) {
            prev(info);
        }
    }));
    *screen() = Some(Pane { running_dir, ..Default::default() });
    redraw();
    Ok(())
}

pub fn stop() {
    let mut g = screen();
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

/// For the panic hook: a line above the live area, without waiting for the screen (the panicking thread may hold
/// it). False when the screen is busy or off.
fn note_above(s: &str) -> bool {
    let mut g = match SCREEN.try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::Poisoned(e)) => e.into_inner(),
        Err(std::sync::TryLockError::WouldBlock) => return false,
    };
    let Some(p) = g.as_mut() else { return false };
    let mut out = std::io::stdout();
    erase(p, &mut out);
    let _ = write!(out, "\x1b[33m{}\x1b[0m\r\n", s.replace('\n', "\r\n"));
    draw(p, &mut out);
    let _ = out.flush();
    true
}

/// Off for a while (an editor takes the terminal), then `resume`.
pub fn suspend() -> Option<PathBuf> {
    let dir = screen().as_ref().and_then(|p| p.running_dir.clone());
    stop();
    dir
}

pub fn resume(dir: Option<PathBuf>) {
    let _ = start(dir);
}

fn erase(p: &mut Pane, out: &mut impl Write) {
    if p.drawn > 0 {
        let up = rows_above_cursor(p, cols());
        if up > 0 {
            let _ = queue!(out, MoveUp(up as u16));
        }
        let _ = queue!(out, MoveToColumn(0), Clear(ClearType::FromCursorDown));
    }
    p.drawn = 0;
    p.cursor_row = 0;
}

fn draw(p: &mut Pane, out: &mut impl Write) {
    let frame = render(p, cols());
    draw_frame(p, out, frame);
}

fn draw_frame(p: &mut Pane, out: &mut impl Write, (lines, crow, ccol): (Vec<String>, usize, usize)) {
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
    p.widths = lines.iter().map(|l| width(l)).collect();
    p.cursor_col = ccol;
    p.drawn_cols = cols();
    p.shown = lines;
}

/// Whether drawing `frame` now would only repeat what is on the screen.
fn unchanged(p: &Pane, frame: &(Vec<String>, usize, usize), cols: usize) -> bool {
    p.drawn > 0 && p.drawn_cols == cols && p.shown == frame.0 && (p.cursor_row, p.cursor_col) == (frame.1, frame.2)
}

/// Rows from the top of the live area down to the cursor. When the window got narrower since the last draw,
/// the terminal wrapped each line that no longer fits onto more rows (and the cursor with it).
fn rows_above_cursor(p: &Pane, now: usize) -> usize {
    if now == 0 || now >= p.drawn_cols {
        return p.cursor_row;
    }
    let rows = |w: usize| w.max(1).div_ceil(now);
    p.widths.iter().take(p.cursor_row).map(|&w| rows(w)).sum::<usize>() + p.cursor_col / now
}

pub fn redraw() {
    let mut g = screen();
    if let Some(p) = g.as_mut() {
        let cols = cols();
        let frame = render(p, cols);
        if unchanged(p, &frame, cols) {
            return;
        }
        let mut out = std::io::stdout();
        let _ = queue!(out, crossterm::cursor::Hide);
        erase(p, &mut out);
        draw_frame(p, &mut out, frame);
        let _ = queue!(out, crossterm::cursor::Show);
        let _ = out.flush();
    }
}

/// Print whole lines above the live area (a partial last line waits for its newline).
pub fn print_above(text: &str) {
    {
        let mut g = screen();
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
        let mut g = screen();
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

static QUIT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Ctrl+X: leave flash (a running turn is stopped first).
pub fn request_quit() {
    QUIT.store(true, std::sync::atomic::Ordering::SeqCst);
}
pub fn quit_requested() -> bool {
    QUIT.load(std::sync::atomic::Ordering::SeqCst)
}

/// Change the label of the session being viewed (its live state).
pub fn set_viewing(label: &str) {
    with(|p| if p.viewing.is_some() { p.viewing = Some(label.to_string()) });
}

/// Print above the live area even while holding (the open subagent's lines).
pub fn print_view(text: &str) {
    let mut g = screen();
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
    let r = screen().as_mut().map(f);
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

/// Rows of helpers that have finished are dropped: called when the person sends a new message.
pub fn clear_finished(dir: &std::path::Path) {
    for e in std::fs::read_dir(dir).map(|d| d.flatten().collect::<Vec<_>>()).unwrap_or_default() {
        let v: serde_json::Value = std::fs::read(e.path()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        if v["finished"].is_string() {
            let _ = std::fs::remove_file(e.path());
        }
    }
    with(|p| p.subs.retain(|s| s.finished.is_none()));
}

fn read_running(dir: &PathBuf) -> Vec<SubRow> {
    let mut rows = vec![];
    for e in std::fs::read_dir(dir).map(|d| d.flatten().collect::<Vec<_>>()).unwrap_or_default() {
        let Ok(v) = std::fs::read(e.path()).map(|b| serde_json::from_slice::<serde_json::Value>(&b).unwrap_or_default()) else { continue };
        let pid = v["pid"].as_i64().unwrap_or(0) as i32;
        let finished = v["finished"].as_str().map(String::from);
        if finished.is_none() && pid > 0 && unsafe { libc::kill(pid, 0) } != 0 {
            let _ = std::fs::remove_file(e.path()); // it died without cleaning up
            continue;
        }
        rows.push(SubRow {
            dir: v["dir"].as_str().unwrap_or("").to_string(),
            task: v["task"].as_str().unwrap_or("").to_string(),
            started: v["started"].as_f64().unwrap_or(0.0),
            turn: v["turn"].as_u64().unwrap_or(0),
            last: v["last"].as_str().unwrap_or("").to_string(),
            finished,
        });
    }
    rows.sort_by(|a, b| a.started.partial_cmp(&b.started).unwrap_or(std::cmp::Ordering::Equal));
    rows
}

/// The next event within `timeout`.
pub fn next_event(timeout: Duration) -> Option<Event> {
    if event::poll(timeout).unwrap_or(false) { event::read().ok() } else { None }
}

/// Ask for one line of text in the live area. `secret`: shown as dots. Enter accepts (an empty answer gives the
/// default), Esc cancels.
pub fn prompt(title: &str, help: &str, default: &str, secret: bool) -> Option<String> {
    let mut text = String::new();
    let answer = loop {
        let shown = if secret { "•".repeat(text.chars().count()) } else { text.clone() };
        let hint = if default.is_empty() || !text.is_empty() { String::new() } else { format!("\x1b[2m{default}\x1b[0m") };
        let mut lines = vec![format!("\x1b[1m{title}\x1b[0m")];
        if !help.is_empty() {
            lines.push(format!("\x1b[2m{help}\x1b[0m"));
        }
        lines.push(format!("› {shown}\x1b[7m \x1b[0m{hint}"));
        lines.push(format!("\x1b[2m⏎ {} · esc back\x1b[0m", if default.is_empty() { "ok" } else { "ok (empty keeps the grey value)" }));
        set_ask(Some(lines));
        match next_event(Duration::from_millis(100)) {
            Some(Event::Key(KeyEvent { code, modifiers, kind, .. })) if kind != KeyEventKind::Release => match code {
                KeyCode::Esc => break None,
                KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => break None,
                KeyCode::Enter => break Some(if text.trim().is_empty() { default.to_string() } else { text.trim().to_string() }),
                KeyCode::Backspace => {
                    text.pop();
                }
                KeyCode::Char('u') if modifiers.contains(KeyModifiers::CONTROL) => text.clear(),
                KeyCode::Char(c) if !modifiers.contains(KeyModifiers::CONTROL) => text.push(c),
                _ => {}
            },
            Some(Event::Paste(p)) => text.push_str(p.trim()),
            None => tick(),
            _ => {}
        }
    };
    set_ask(None);
    answer
}

/// Items whose text contains every word of `query` (any case), in their order.
pub fn filter_items<'a>(items: &'a [String], query: &str) -> Vec<(usize, &'a str)> {
    let words: Vec<String> = query.to_lowercase().split_whitespace().map(String::from).collect();
    items.iter().enumerate().filter(|(_, it)| {
        let l = it.to_lowercase();
        words.iter().all(|w| l.contains(w.as_str()))
    }).map(|(i, it)| (i, it.as_str())).collect()
}

/// An item of a picker that starts with this is a section heading: shown dim, never selected, hidden by a filter.
pub const HEADING: char = '\u{0}';

fn is_heading(s: &str) -> bool {
    s.starts_with(HEADING)
}

/// The rows a picker shows for `query`: everything with no query, else the matching items (no headings).
fn shown_items<'a>(items: &'a [String], query: &str) -> Vec<(usize, &'a str)> {
    if query.trim().is_empty() {
        return items.iter().enumerate().map(|(i, it)| (i, it.as_str())).collect();
    }
    filter_items(items, query).into_iter().filter(|(_, it)| !is_heading(it)).collect()
}

/// Move the selection by `by` rows, stepping over headings (back the other way at either end).
fn step(shown: &[(usize, &str)], sel: usize, by: isize) -> usize {
    if shown.is_empty() {
        return 0;
    }
    let last = shown.len() as isize - 1;
    let ok = |i: isize| !is_heading(shown[i as usize].1);
    let mut i = (sel as isize + by).clamp(0, last);
    let dir = if by < 0 { -1 } else { 1 };
    while (0..=last).contains(&i) && !ok(i) {
        i += dir;
    }
    if !(0..=last).contains(&i) {
        i = (sel as isize).clamp(0, last);
        while (0..=last).contains(&i) && !ok(i) {
            i -= dir;
        }
    }
    i.clamp(0, last) as usize
}

/// Choose one of `items` in the live area: ↑/↓ (PgUp/PgDn) move, typing filters, Enter picks, Esc goes back.
/// `start`: the item selected at first. Items starting with `HEADING` are section titles. Returns the index into `items`.
pub fn pick(title: &str, items: &[String], start: Option<usize>, mark: Option<usize>) -> Option<usize> {
    const ROWS: usize = 12;
    let mut query = String::new();
    let mut sel = step(&shown_items(items, ""), start.unwrap_or(0).min(items.len().saturating_sub(1)), 0);
    let answer = loop {
        let shown = shown_items(items, &query);
        sel = sel.min(shown.len().saturating_sub(1));
        let top = sel.saturating_sub(ROWS / 2).min(shown.len().saturating_sub(ROWS));
        let choosable = items.iter().filter(|i| !is_heading(i)).count();
        let found = shown.iter().filter(|(_, i)| !is_heading(i)).count();
        let mut lines = vec![format!("\x1b[1m{title}\x1b[0m  \x1b[2m{found} of {choosable}\x1b[0m"),
                             format!("filter: {query}\x1b[7m \x1b[0m")];
        for (row, (i, it)) in shown.iter().enumerate().skip(top).take(ROWS) {
            if is_heading(it) {
                lines.push(format!("\x1b[2m{}\x1b[0m", it.trim_start_matches(HEADING)));
                continue;
            }
            let now = if Some(*i) == mark { "  \x1b[2m← now\x1b[0m" } else { "" };
            lines.push(if row == sel { format!("\x1b[1m› {it}\x1b[0m{now}") } else { format!("  {it}{now}") });
        }
        if found == 0 {
            lines.push("\x1b[2m  no match\x1b[0m".into());
        }
        lines.push("\x1b[2m↑↓ move · type to filter · ⏎ choose · esc back\x1b[0m".into());
        set_ask(Some(lines));
        match next_event(Duration::from_millis(100)) {
            Some(Event::Key(KeyEvent { code, modifiers, kind, .. })) if kind != KeyEventKind::Release => match code {
                KeyCode::Esc => break None,
                KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => break None,
                KeyCode::Enter => match shown.get(sel) {
                    Some((i, it)) if !is_heading(it) => break Some(*i),
                    _ => {}
                },
                KeyCode::Up => sel = step(&shown, sel, -1),
                KeyCode::Down => sel = step(&shown, sel, 1),
                KeyCode::PageUp => sel = step(&shown, sel, -(ROWS as isize)),
                KeyCode::PageDown => sel = step(&shown, sel, ROWS as isize),
                KeyCode::Backspace => {
                    query.pop();
                    sel = step(&shown_items(items, &query), 0, 0);
                }
                KeyCode::Char(c) if !modifiers.contains(KeyModifiers::CONTROL) => {
                    query.push(c);
                    sel = step(&shown_items(items, &query), 0, 0);
                }
                _ => {}
            },
            None => tick(),
            _ => {}
        }
    };
    set_ask(None);
    answer
}

/// The slider's bar: `positions` cells, filled up to `at`.
fn slider_bar(at: usize, positions: usize) -> String {
    let cells = 30usize;
    let filled = if positions <= 1 { cells } else { (at * cells).div_ceil(positions - 1).min(cells) };
    format!("\x1b[36m{}\x1b[2m{}\x1b[0m", "█".repeat(filled.max(1)), "░".repeat(cells - filled.max(1)))
}

/// Choose one of `positions` with ← and → (Home/End jump to the ends), in the live area: Enter keeps it, Esc goes
/// back without a change. `at`: where it starts. Returns the chosen index.
pub fn slide(title: &str, help: &str, positions: &[String], at: usize) -> Option<usize> {
    let mut i = at.min(positions.len().saturating_sub(1));
    let start = i;
    let answer = loop {
        let mut lines = vec![format!("\x1b[1m{title}\x1b[0m")];
        if !help.is_empty() {
            lines.push(format!("\x1b[2m{help}\x1b[0m"));
        }
        let was = if i != start { format!("   \x1b[2m(was {})\x1b[0m", positions[start]) } else { String::new() };
        lines.push(format!("◀ {} ▶   \x1b[1m{}\x1b[0m{was}", slider_bar(i, positions.len()), positions[i]));
        lines.push("\x1b[2m← → change · ⏎ keep · esc back\x1b[0m".into());
        set_ask(Some(lines));
        match next_event(Duration::from_millis(100)) {
            Some(Event::Key(KeyEvent { code, modifiers, kind, .. })) if kind != KeyEventKind::Release => match code {
                KeyCode::Esc => break None,
                KeyCode::Char('c') if modifiers.contains(KeyModifiers::CONTROL) => break None,
                KeyCode::Enter => break Some(i),
                KeyCode::Left | KeyCode::Down | KeyCode::Char('h') => i = i.saturating_sub(1),
                KeyCode::Right | KeyCode::Up | KeyCode::Char('l') => i = (i + 1).min(positions.len().saturating_sub(1)),
                KeyCode::Home => i = 0,
                KeyCode::End => i = positions.len().saturating_sub(1),
                _ => {}
            },
            None => tick(),
            _ => {}
        }
    };
    set_ask(None);
    answer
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
mod pick_tests {
    use super::filter_items;

    #[test]
    fn filter_matches_every_word_in_any_case() {
        let items: Vec<String> = ["anthropic/claude-opus-5-5", "gemini/gemini-3.5-flash", "nebius/deepseek-ai/DeepSeek-V4.1-Flash-1017"]
            .iter().map(|s| s.to_string()).collect();
        assert_eq!(filter_items(&items, "").len(), 3);
        assert_eq!(filter_items(&items, "FLASH").iter().map(|(i, _)| *i).collect::<Vec<_>>(), vec![1, 2]);
        assert_eq!(filter_items(&items, "deep flash").iter().map(|(i, _)| *i).collect::<Vec<_>>(), vec![2]);
        assert!(filter_items(&items, "gpt").is_empty());
    }

    #[test]
    fn headings_are_skipped_and_hidden_by_a_filter() {
        use super::{shown_items, step, HEADING};
        let items: Vec<String> = [format!("{HEADING}Connection"), "Endpoint".into(), "Model".into(), format!("{HEADING}Behaviour"), "Effort".into()]
            .into_iter().collect();
        let all = shown_items(&items, "");
        assert_eq!(all.len(), 5);
        assert_eq!(step(&all, 0, 0), 1, "the first heading is not selected");
        assert_eq!(step(&all, 2, 1), 4, "down skips the Behaviour heading");
        assert_eq!(step(&all, 4, -1), 2, "up skips it too");
        assert_eq!(step(&all, 1, -1), 1, "up at the top stays on the first item");
        assert_eq!(step(&all, 4, 12), 4, "page down stops at the last item");
        let f = shown_items(&items, "o");
        assert!(f.iter().all(|(_, s)| !s.starts_with(HEADING)), "a filter hides headings: {f:?}");
    }
}

#[cfg(test)]
mod resize_tests {
    use super::*;

    fn drawn(widths: &[usize], cursor_row: usize, cursor_col: usize, cols: usize) -> Pane {
        Pane { widths: widths.to_vec(), drawn: widths.len(), cursor_row, cursor_col, drawn_cols: cols, ..Default::default() }
    }

    #[test]
    fn same_or_wider_window_goes_up_the_drawn_rows() {
        let p = drawn(&[79, 40, 79], 2, 10, 80);
        assert_eq!(rows_above_cursor(&p, 80), 2);
        assert_eq!(rows_above_cursor(&p, 120), 2);
    }

    #[test]
    fn narrower_window_counts_the_rewrapped_rows() {
        // at 40 columns: 79 wide takes 2 rows, 40 takes 1, and the cursor at column 50 sits on its line's 2nd row
        let p = drawn(&[79, 40, 79], 2, 50, 80);
        assert_eq!(rows_above_cursor(&p, 40), 2 + 1 + 1);
        // an empty line still takes a row
        let p = drawn(&[0, 0], 1, 0, 80);
        assert_eq!(rows_above_cursor(&p, 40), 1);
    }
}

#[cfg(test)]
mod redraw_tests {
    use super::*;

    #[test]
    fn an_idle_screen_is_not_drawn_again() {
        let mut p = Pane::default();
        let mut out = Vec::new();
        draw(&mut p, &mut out);
        let cols = p.drawn_cols;
        assert!(unchanged(&p, &render(&p, cols), cols), "nothing changed: nothing to write");
        p.frame += 1;
        assert!(unchanged(&p, &render(&p, cols), cols), "the frame counter alone does not show when idle");
        p.input = "hi".chars().collect();
        p.cursor = 2;
        assert!(!unchanged(&p, &render(&p, cols), cols), "typing shows");
        p.input.clear();
        p.cursor = 0;
        p.working = Some(Instant::now());
        let a = render(&p, cols);
        p.frame += 1;
        assert_ne!(a.0, render(&p, cols).0, "while working the spinner still moves");
        p.working = None;
        assert!(!unchanged(&p, &render(&p, cols + 10), cols + 10), "a resized window is drawn again");
        p.drawn = 0;
        assert!(!unchanged(&p, &render(&p, cols), cols), "after Ctrl+L (nothing drawn) it is drawn again");
    }
}
