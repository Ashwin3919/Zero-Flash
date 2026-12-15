//! Keys while a turn runs: the terminal in non-canonical mode (no echo, no line buffering; Ctrl+C still sends
//! SIGINT), read with a timeout. The original settings come back when the guard drops, and on a hard exit.

use std::sync::Mutex;
use std::time::Duration;

static SAVED: Mutex<Option<libc::termios>> = Mutex::new(None);

pub enum Key {
    Char(char),
    Enter,
    Backspace,
    Esc,
    /// Ctrl+X: quit.
    Quit,
    Other,
}

pub struct Raw;

impl Raw {
    /// None when stdin is not a terminal.
    pub fn new() -> Option<Raw> {
        unsafe {
            if libc::isatty(0) != 1 {
                return None;
            }
            let mut t: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut t) != 0 {
                return None;
            }
            // Keep the first saved state: if a restore was missed, the terminal is already in key mode and
            // saving it again would make that the state we "restore" to.
            let mut saved = SAVED.lock().unwrap_or_else(|e| e.into_inner());
            let t = *saved.get_or_insert(t);
            drop(saved);
            let mut raw = t;
            raw.c_lflag &= !(libc::ICANON | libc::ECHO);
            raw.c_cc[libc::VMIN] = 0;
            raw.c_cc[libc::VTIME] = 0;
            libc::tcsetattr(0, libc::TCSANOW, &raw);
        }
        Some(Raw)
    }
}

impl Drop for Raw {
    fn drop(&mut self) {
        restore();
    }
}

/// Put the terminal back (also called from the Ctrl+C handler before exiting).
/// Always waits for the lock (held only for a moment), so a restore is never skipped.
pub fn restore() {
    let mut g = SAVED.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(t) = g.take() {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &t) };
    }
}

fn read_byte(timeout: Duration) -> Option<u8> {
    let mut fds = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
    let n = unsafe { libc::poll(&mut fds, 1, timeout.as_millis() as i32) };
    if n <= 0 {
        return None;
    }
    let mut b = [0u8; 1];
    let r = unsafe { libc::read(0, b.as_mut_ptr() as *mut libc::c_void, 1) };
    (r == 1).then_some(b[0])
}

/// The next key, or None after `timeout` with nothing typed.
pub fn next(timeout: Duration) -> Option<Key> {
    let b = read_byte(timeout)?;
    Some(match b {
        b'\r' | b'\n' => Key::Enter,
        0x7f | 0x08 => Key::Backspace,
        0x1b => {
            // Esc alone, or the start of an arrow/function key sequence (swallowed)
            match read_byte(Duration::from_millis(30)) {
                None => Key::Esc,
                Some(b'[') | Some(b'O') => {
                    while let Some(c) = read_byte(Duration::from_millis(10)) {
                        if (0x40..=0x7e).contains(&c) {
                            break;
                        }
                    }
                    Key::Other
                }
                Some(_) => Key::Other,
            }
        }
        0x18 => Key::Quit,
        b if b < 0x20 => Key::Other,
        b if b < 0x80 => Key::Char(b as char),
        b => {
            // a UTF-8 sequence
            let len = if b >= 0xf0 { 4 } else if b >= 0xe0 { 3 } else { 2 };
            let mut bytes = vec![b];
            for _ in 1..len {
                if let Some(c) = read_byte(Duration::from_millis(10)) {
                    bytes.push(c);
                }
            }
            String::from_utf8(bytes).ok().and_then(|s| s.chars().next()).map(Key::Char).unwrap_or(Key::Other)
        }
    })
}
