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
pub use style::{screen_cols, strip_ansi, width};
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
        if p.cursor_row > 0 {
            let _ = queue!(out, MoveUp(p.cursor_row as u16));
        }
        let _ = queue!(out, MoveToColumn(0), Clear(ClearType::FromCursorDown));
    }
    p.drawn = 0;
    p.cursor_row = 0;
}

fn draw(p: &mut Pane, out: &mut impl Write) {
    let (lines, crow, ccol) = render(p, cols());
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
    let mut g = screen();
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
