//! The input box: keys and paste edit it; history, the menu, and the subagent rows are moved through here.

use super::{redraw, screen, Pane};
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{Clear, ClearType};
use std::time::{Duration, Instant};

pub enum Input {
    Submit(String),
    Quit,
    /// Esc or Ctrl+C while working; Ctrl+C with an empty box when idle shows a hint first.
    Interrupt,
    /// Enter on a selected subagent row: its session folder.
    Open(String),
    /// Ctrl+O: show what the last answer did.
    Steps,
    None,
}

pub struct Editor {
    pub history: Vec<String>,
    hist_pos: Option<usize>,
    draft: Vec<char>,
    last_ctrl_c: Option<Instant>,
    pub complete: Completer,
}

/// Suggests (completion, description) pairs for the text before the cursor.
pub type Completer = Box<dyn Fn(&str) -> Vec<(String, String)> + Send>;

impl Editor {
    pub fn new(history: Vec<String>, complete: Completer) -> Editor {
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
    /// Ctrl+C: stop a running turn; else clear the input; twice on an empty input: quit.
    fn ctrl_c(&mut self, p: &mut Pane, working: bool) -> Input {
        if working {
            return Input::Interrupt;
        }
        if !p.input.is_empty() {
            p.input.clear();
            p.cursor = 0;
        } else if self.last_ctrl_c.is_some_and(|t| t.elapsed() < Duration::from_secs(2)) {
            return Input::Quit;
        } else {
            self.last_ctrl_c = Some(Instant::now());
            p.hint = Some(("press Ctrl+C again to quit".into(), Instant::now()));
        }
        Input::None
    }

    /// Enter: send the message (a selected /command completes first); a trailing backslash continues it instead.
    /// While the menu shows @paths, Enter puts the selected one in the message and does not send it yet.
    fn enter(&mut self, p: &mut Pane, working: bool) -> Input {
        if !p.popup.is_empty() && p.input.first() == Some(&'/') && !p.input.contains(&' ') {
            let choice = p.popup[p.popup_sel].0.clone();
            p.input = choice.chars().collect();
        } else if let Some((choice, _)) = p.popup.get(p.popup_sel).cloned() {
            let before: String = p.input[..p.cursor].iter().collect();
            let word = before.rsplit(char::is_whitespace).next().unwrap_or("");
            if word.starts_with('@') && word != choice.as_str() {
                self.accept(p);
                return Input::None;
            }
        }
        let text: String = p.input.iter().collect();
        if text.ends_with('\\') && !working {
            p.input.pop();
            p.input.push('\n');
            p.cursor = p.input.len();
            return Input::None;
        }
        if text.trim().is_empty() {
            return Input::None;
        }
        if self.history.last() != Some(&text) {
            self.history.push(text.clone());
        }
        self.hist_pos = None;
        p.input.clear();
        p.cursor = 0;
        p.popup.clear();
        Input::Submit(text)
    }

    /// Up: the line above in a multi-line message, else the previous message in the history.
    fn up(&mut self, p: &mut Pane) {
        let ls = line_start(&p.input, p.cursor);
        if ls > 0 {
            p.cursor = ls - 1; // the line above (its end)
            return;
        }
        if self.history.is_empty() {
            return;
        }
        let pos = match self.hist_pos {
            None => {
                self.draft = p.input.clone();
                self.history.len() - 1
            }
            Some(i) => i.saturating_sub(1),
        };
        self.hist_pos = Some(pos);
        p.input = self.history[pos].chars().collect();
        p.cursor = p.input.len();
    }

    /// Down: the line below, else the next message in the history, and past the newest the unsent draft.
    fn down(&mut self, p: &mut Pane) {
        let le = line_end(&p.input, p.cursor);
        if le < p.input.len() {
            p.cursor = line_end(&p.input, le + 1);
            return;
        }
        let Some(i) = self.hist_pos else { return };
        if i + 1 < self.history.len() {
            self.hist_pos = Some(i + 1);
            p.input = self.history[i + 1].chars().collect();
        } else {
            self.hist_pos = None;
            p.input = std::mem::take(&mut self.draft);
        }
        p.cursor = p.input.len();
    }

    pub fn handle(&mut self, ev: Event, working: bool) -> Input {
        let mut result = Input::None;
        let mut g = screen();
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
                    KeyCode::Char('c') if ctrl => result = self.ctrl_c(p, working),
                    KeyCode::Char('d') if ctrl && p.input.is_empty() && !working => result = Input::Quit,
                    KeyCode::Char('x') if ctrl => {
                        super::request_quit();
                        result = Input::Quit;
                    }
                    KeyCode::Char('o') if ctrl && !working => result = Input::Steps,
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
                        let s = word_start(&p.input, p.cursor);
                        p.input.drain(s..p.cursor);
                        p.cursor = s;
                    }
                    KeyCode::Char('l') if ctrl => {
                        drop(g);
                        let mut out = std::io::stdout();
                        let _ = execute!(out, Clear(ClearType::All), crossterm::cursor::MoveTo(0, 0));
                        if let Some(p) = screen().as_mut() {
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
                    KeyCode::Enter => result = self.enter(p, working),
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
                    KeyCode::Up => self.up(p),
                    KeyCode::Down => self.down(p),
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

/// Where Ctrl+W deletes back to: the start of the word before the cursor (and the spaces after it).
pub(super) fn word_start(input: &[char], cursor: usize) -> usize {
    let mut s = cursor;
    while s > 0 && input[s - 1] == ' ' {
        s -= 1;
    }
    while s > 0 && input[s - 1] != ' ' && input[s - 1] != '\n' {
        s -= 1;
    }
    s
}

pub(super) fn line_start(input: &[char], cursor: usize) -> usize {
    input[..cursor].iter().rposition(|&c| c == '\n').map(|i| i + 1).unwrap_or(0)
}
pub(super) fn line_end(input: &[char], cursor: usize) -> usize {
    input[cursor..].iter().position(|&c| c == '\n').map(|i| cursor + i).unwrap_or(input.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pane(text: &str, popup: &[&str]) -> Pane {
        Pane {
            input: text.chars().collect(),
            cursor: text.chars().count(),
            popup: popup.iter().map(|c| (c.to_string(), String::new())).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn enter_takes_the_selected_path_and_does_not_send() {
        let mut e = Editor::new(vec![], Box::new(|_| vec![]));
        let mut p = pane("need help with @", &["@Cargo.toml", "@src/"]);
        p.popup_sel = 0;
        assert!(matches!(e.enter(&mut p, false), Input::None), "a bare @ is not sent");
        assert_eq!(p.input.iter().collect::<String>(), "need help with @Cargo.toml ");
        assert!(p.popup.is_empty());
        let mut p = pane("look at @sr", &["@src/"]);
        assert!(matches!(e.enter(&mut p, false), Input::None));
        assert_eq!(p.input.iter().collect::<String>(), "look at @src/", "a folder stays open to pick inside it");
        let mut p = pane("read @Cargo.toml", &["@Cargo.toml"]);
        match e.enter(&mut p, false) {
            Input::Submit(t) => assert_eq!(t, "read @Cargo.toml", "a path typed in full is sent"),
            _ => panic!("not sent"),
        }
        let mut p = pane("/di", &["/diff"]);
        match e.enter(&mut p, false) {
            Input::Submit(t) => assert_eq!(t, "/diff"),
            _ => panic!("the command did not run"),
        }
    }
}
