//! What differs between Linux and Windows: folders, file URLs, and the terminal
//! (size, raw keyboard, escape sequences).

use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc::Receiver;
use std::sync::Arc;

/// Cache folder of the app (`$XDG_CACHE_HOME/musicvisualizer`, `~/.cache/...`; on
/// Windows `%LOCALAPPDATA%\musicvisualizer`).
pub fn cache_dir() -> Option<PathBuf> {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    let base = if cfg!(windows) {
        var("LOCALAPPDATA").or_else(|| var("APPDATA"))
    } else {
        var("XDG_CACHE_HOME").or_else(|| var("HOME").map(|h| h.join(".cache")))
    };
    Some(base?.join("musicvisualizer"))
}

/// Config folder of the user (`$XDG_CONFIG_HOME`, `~/.config`; on Windows
/// `%APPDATA%`). The app's files live in `musicvisualizer/` inside it.
pub fn config_home() -> Option<PathBuf> {
    let var = |k: &str| {
        std::env::var_os(k)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
    };
    if cfg!(windows) {
        var("APPDATA")
    } else {
        var("XDG_CONFIG_HOME").or_else(|| var("HOME").map(|h| h.join(".config")))
    }
}

/// `file:///a%20b.png` -> `/a b.png`; on Windows `file:///C:/a.png` -> `C:/a.png`.
pub fn file_url_path(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("file://")?;
    let b = rest.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Some(v) = std::str::from_utf8(&b[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    let path = String::from_utf8(out).ok()?;
    Some(PathBuf::from(strip_drive_slash(&path)))
}

/// `/C:/x` -> `C:/x` (Windows file URLs); other paths unchanged.
fn strip_drive_slash(p: &str) -> &str {
    let b = p.as_bytes();
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        &p[1..]
    } else {
        p
    }
}

/// A `file://` URL for a local path.
pub fn file_url(path: &std::path::Path) -> String {
    let s = path.to_string_lossy().replace('\\', "/");
    if s.starts_with('/') {
        format!("file://{s}")
    } else {
        format!("file:///{s}")
    }
}

/// Alternate screen + raw keyboard mode, restored on drop (also on errors).
pub struct TerminalGuard {
    alt: bool,
    saved: Option<imp::Saved>,
    /// Keys can be read one by one.
    pub raw: bool,
}

impl TerminalGuard {
    /// Enter the alternate screen; with `interactive`, also raw keyboard mode.
    pub fn enter(interactive: bool) -> Self {
        let alt = io::stdout().is_terminal();
        if alt {
            imp::enable_escapes();
            let mut o = io::stdout();
            let _ = o.write_all(b"\x1b[?1049h\x1b[?25l\x1b[2J");
            let _ = o.flush();
        }
        let saved = if interactive { imp::raw_on() } else { None };
        Self {
            alt,
            raw: saved.is_some(),
            saved,
        }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if let Some(saved) = self.saved.take() {
            imp::raw_off(saved);
        }
        if self.alt {
            let mut o = io::stdout();
            let _ = o.write_all(b"\x1b[0m\x1b[?25h\x1b[?1049l");
            let _ = o.flush();
        }
    }
}

/// Terminal size: (columns, rows, cell height / width).
pub fn terminal_size() -> (usize, usize, f32) {
    if let Some(s) = imp::size() {
        return s;
    }
    let env = |k: &str, d: usize| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|v| *v > 0)
            .unwrap_or(d)
    };
    (env("COLUMNS", 80), env("LINES", 24), 2.1)
}

/// Read single key presses on a background thread, as bytes (`q`, `m`, 3 for Ctrl-C).
pub fn spawn_keys(stop: Arc<AtomicBool>) -> Option<Receiver<u8>> {
    imp::spawn_keys(stop)
}

#[cfg(unix)]
mod imp {
    use std::fs::File;
    use std::io::{self, Read};
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver};
    use std::sync::Arc;
    use std::thread;

    pub type Saved = String;

    pub fn enable_escapes() {}

    /// Run `stty` against the controlling terminal.
    fn stty(args: &[&str]) -> io::Result<String> {
        let tty = File::open("/dev/tty")?;
        let out = Command::new("stty")
            .args(args)
            .stdin(tty)
            .stderr(Stdio::null())
            .output()?;
        if !out.status.success() {
            return Err(io::Error::other("stty failed"));
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    pub fn raw_on() -> Option<Saved> {
        let saved = stty(&["-g"]).ok()?;
        // -isig: Ctrl-C arrives as a key so the terminal is always restored.
        stty(&["-icanon", "-echo", "-isig", "min", "0", "time", "1"])
            .ok()
            .map(|_| saved)
    }

    pub fn raw_off(saved: Saved) {
        let _ = stty(&[saved.as_str()]);
    }

    pub fn size() -> Option<(usize, usize, f32)> {
        let mut ws = libc::winsize {
            ws_row: 0,
            ws_col: 0,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        for fd in [libc::STDOUT_FILENO, libc::STDIN_FILENO, libc::STDERR_FILENO] {
            // SAFETY: TIOCGWINSZ writes a `winsize` into the struct we pass.
            let ok = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut ws) } == 0;
            if ok && ws.ws_col > 0 && ws.ws_row > 0 {
                let (c, r) = (usize::from(ws.ws_col), usize::from(ws.ws_row));
                let aspect = if ws.ws_xpixel > 0 && ws.ws_ypixel > 0 {
                    (f32::from(ws.ws_ypixel) / r as f32) / (f32::from(ws.ws_xpixel) / c as f32)
                } else {
                    2.1
                };
                return Some((c, r, aspect.clamp(1.2, 3.0)));
            }
        }
        None
    }

    pub fn spawn_keys(stop: Arc<AtomicBool>) -> Option<Receiver<u8>> {
        let mut tty = File::open("/dev/tty").ok()?;
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("mv-keys".into())
            .spawn(move || {
                let mut buf = [0u8; 16];
                while !stop.load(Ordering::Relaxed) {
                    match tty.read(&mut buf) {
                        // With `min 0 time 1` reads time out every 100 ms.
                        Ok(0) => {}
                        Ok(n) => {
                            if buf[..n].iter().any(|b| tx.send(*b).is_err()) {
                                return;
                            }
                        }
                        Err(_) => return,
                    }
                }
            })
            .ok()?;
        Some(rx)
    }
}

#[cfg(windows)]
mod imp {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver};
    use std::sync::Arc;
    use std::thread;
    use std::time::Duration;

    use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};

    pub struct Saved;

    /// Let the console understand escape sequences (Windows Terminal always does; the
    /// old console host needs this flag).
    pub fn enable_escapes() {
        use windows::Win32::System::Console::{
            GetConsoleMode, GetStdHandle, SetConsoleMode, CONSOLE_MODE,
            ENABLE_VIRTUAL_TERMINAL_PROCESSING, STD_OUTPUT_HANDLE,
        };
        // SAFETY: plain console API calls on our own standard output handle.
        unsafe {
            if let Ok(h) = GetStdHandle(STD_OUTPUT_HANDLE) {
                let mut mode = CONSOLE_MODE(0);
                if GetConsoleMode(h, &mut mode).is_ok() {
                    let _ = SetConsoleMode(h, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
                }
            }
        }
    }

    pub fn raw_on() -> Option<Saved> {
        crossterm::terminal::enable_raw_mode().ok().map(|_| Saved)
    }

    pub fn raw_off(_: Saved) {
        let _ = crossterm::terminal::disable_raw_mode();
    }

    pub fn size() -> Option<(usize, usize, f32)> {
        let (c, r) = crossterm::terminal::size().ok()?;
        (c > 0 && r > 0).then(|| (usize::from(c), usize::from(r), 2.1))
    }

    pub fn spawn_keys(stop: Arc<AtomicBool>) -> Option<Receiver<u8>> {
        let (tx, rx) = mpsc::channel();
        thread::Builder::new()
            .name("mv-keys".into())
            .spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    if !event::poll(Duration::from_millis(100)).unwrap_or(false) {
                        continue;
                    }
                    let Ok(Event::Key(k)) = event::read() else {
                        continue;
                    };
                    if k.kind == KeyEventKind::Release {
                        continue;
                    }
                    let byte = match k.code {
                        KeyCode::Char('c') if k.modifiers.contains(KeyModifiers::CONTROL) => 3,
                        KeyCode::Char(c) if c.is_ascii() => c as u8,
                        KeyCode::Esc => 27,
                        KeyCode::Enter => b'\r',
                        _ => continue,
                    };
                    if tx.send(byte).is_err() {
                        return;
                    }
                }
            })
            .ok()?;
        Some(rx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_urls_on_both_systems() {
        assert_eq!(
            file_url_path("file:///music/a%20b.mp3").unwrap(),
            PathBuf::from("/music/a b.mp3")
        );
        assert_eq!(
            file_url_path("file:///C:/Users/x/a.png").unwrap(),
            PathBuf::from("C:/Users/x/a.png")
        );
        assert!(file_url_path("https://x").is_none());
        assert_eq!(
            file_url(std::path::Path::new("/a/b.png")),
            "file:///a/b.png"
        );
        assert_eq!(
            file_url(std::path::Path::new(r"C:\a\b.png")),
            "file:///C:/a/b.png"
        );
    }
}
