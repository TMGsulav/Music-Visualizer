//! Live visualizer loop: capture -> analyze -> project -> render.
//!
//! Audio capture runs on its own thread (see [`crate::capture`]); this loop
//! only reads the newest samples at a capped frame rate. When no new audio
//! arrives the bars decay to rest and then redraws stop entirely, so an idle
//! visualizer costs almost no CPU.

use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::capture::{Capture, CaptureCommand, SampleBuffer};
use crate::config::Config;
use crate::dsp::{analyze, Smoother};
use crate::error::VisualizerError;
use crate::lyrics::LyricsWatch;
use crate::lyricsview;
use crate::player::PlayerWatch;
use crate::render::{project, Mode};
use crate::term::render_lines;
use crate::theme::{default_palette_path, ThemeWatcher};

/// Options for a live run.
#[derive(Debug, Clone)]
pub struct Options {
    /// Validated configuration.
    pub config: Config,
    /// Read raw f32le stereo audio from stdin instead of PipeWire.
    pub stdin: bool,
    /// Stop after this many loop ticks (for scripted tests).
    pub frames: Option<u64>,
    /// Palette file to watch (defaults to the theme engine's output).
    pub theme: Option<PathBuf>,
    /// Draw the status line (off for the desktop visualizer).
    pub show_status: bool,
    /// Show synced lyrics of the playing track under the visualizer (`l` toggles).
    pub lyrics: bool,
}

/// A rectangle on screen: (column, row, width, height), 0-based.
type Rect = (usize, usize, usize, usize);

/// Where the visualizer and the lyrics go. Wide terminals: side by side (bars left,
/// lyrics right, a faint line between). Otherwise stacked, lyrics below.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Layout {
    vis: Rect,
    lyrics: Option<Rect>,
    divider: Option<usize>,
}

fn layout(w: usize, h: usize, status_rows: usize, lyrics: bool) -> Layout {
    let avail = h.saturating_sub(status_rows).max(1);
    let full = Layout {
        vis: (0, 0, w, avail),
        lyrics: None,
        divider: None,
    };
    if !lyrics {
        return full;
    }
    if w >= 110 && avail >= 12 {
        let vw = w * 11 / 20;
        return Layout {
            vis: (0, 0, vw, avail),
            lyrics: Some((vw + 2, 0, w - vw - 3, avail)),
            divider: Some(vw),
        };
    }
    let lh = match avail {
        0..=8 => return full,
        9..=13 => 5,
        14..=23 => avail / 2,
        _ => avail * 9 / 20,
    };
    Layout {
        vis: (0, 0, w, avail - lh),
        lyrics: Some((0, avail - lh, w, lh)),
        divider: None,
    }
}

/// Handle the lyrics timing keys; returns true when the offset changed.
fn offset_key(key: u8, offset: &mut i64) -> bool {
    match key {
        b'+' | b'=' => *offset += 250,
        b'-' | b'_' => *offset -= 250,
        b'0' => *offset = 0,
        _ => return false,
    }
    true
}

/// The mode after `mode` when cycling with the `m` key.
pub fn next_mode(mode: Mode) -> Mode {
    match mode {
        Mode::SpectrumBars => Mode::SpectrumMirror,
        Mode::SpectrumMirror => Mode::Waveform,
        Mode::Waveform => Mode::CircularSpectrum,
        Mode::CircularSpectrum => Mode::MinimalPulse,
        Mode::MinimalPulse => Mode::SpectrumBars,
    }
}

/// Run the live visualizer until `q`/Ctrl-C (or `frames` ticks).
/// Returns the number of frames drawn.
pub fn run(opts: Options) -> Result<u64, VisualizerError> {
    let mut cfg = opts.config;
    let buffer = Arc::new(SampleBuffer::new(cfg.fft_size * 4));
    let mut capture = if opts.stdin {
        Capture::from_reader(io::stdin(), buffer.clone(), "stdin")?
    } else {
        Capture::start(
            CaptureCommand::for_backend(cfg.capture, cfg.sample_rate),
            buffer.clone(),
        )?
    };
    let interactive = !opts.stdin && io::stdin().is_terminal() && io::stdout().is_terminal();
    let guard = TerminalGuard::enter(interactive);
    let stop_keys = Arc::new(AtomicBool::new(false));
    let keys = if guard.raw {
        spawn_keys(stop_keys.clone())
    } else {
        None
    };
    let mut theme = ThemeWatcher::new(opts.theme.or_else(default_palette_path));
    let mut show_lyrics = opts.lyrics;
    let player = opts
        .lyrics
        .then(|| PlayerWatch::start(Duration::from_millis(400)));
    let mut lyrics = opts.lyrics.then(LyricsWatch::start);
    let mut offset: i64 = 0;
    let mut last_panel = String::new();
    let mut view = lyricsview::View::new();
    let mut smoother = Smoother::new(cfg.bands);
    let zeros = vec![0.0; cfg.fft_size];
    let frame_time = Duration::from_secs_f64(1.0 / f64::from(cfg.refresh_hz));

    let mut size = terminal_size();
    let mut size_checked = Instant::now();
    let mut last_written = buffer.written();
    let mut quiet = 0u32;
    let mut settled = true;
    let mut analysis = analyze(&zeros, &cfg, &mut smoother)?;
    let mut last_status = String::new();
    let mut dirty = true;
    let (mut drawn, mut ticks) = (0u64, 0u64);
    let mut out = io::stdout().lock();

    let result = loop {
        let started = Instant::now();
        if let Some(rx) = &keys {
            let mut quit = false;
            while let Ok(key) = rx.try_recv() {
                match key {
                    b'q' | b'Q' | 0x03 => quit = true,
                    b'm' | b'M' => {
                        cfg.mode = next_mode(cfg.mode);
                        dirty = true;
                    }
                    b'l' | b'L' if lyrics.is_some() => {
                        show_lyrics = !show_lyrics;
                        dirty = true;
                        let _ = out.write_all(b"\x1b[2J");
                    }
                    k => dirty |= offset_key(k, &mut offset),
                }
            }
            if quit {
                break Ok(drawn);
            }
        }
        let now_playing = player.as_ref().and_then(PlayerWatch::now);
        if let Some(l) = lyrics.as_mut() {
            l.update(now_playing.as_ref());
        }
        let place = layout(
            size.0,
            size.1,
            usize::from(opts.show_status),
            show_lyrics && lyrics.is_some(),
        );
        let panel = match (&lyrics, place.lyrics) {
            (Some(l), Some((_, _, lw, lh))) => {
                let level = project(&analysis, &cfg).level;
                view.draw(
                    &l.state(),
                    now_playing.as_ref(),
                    lw,
                    lh,
                    &theme.palette(),
                    offset,
                    level,
                    Instant::now(),
                )
                .join("\n")
            }
            _ => String::new(),
        };
        if panel != last_panel {
            last_panel.clone_from(&panel);
            dirty = true;
        }
        if theme.poll() {
            dirty = true;
        }
        if size_checked.elapsed() >= Duration::from_secs(1) {
            size_checked = Instant::now();
            let now = terminal_size();
            if now != size {
                size = now;
                dirty = true;
                let _ = out.write_all(b"\x1b[2J");
            }
        }

        let written = buffer.written();
        let input = if written != last_written {
            last_written = written;
            quiet = 0;
            buffer.latest(cfg.fft_size)
        } else {
            quiet = quiet.saturating_add(1);
            // No new audio: let the display decay to rest, then stop drawing.
            (quiet >= 3 && !settled).then(|| zeros.clone())
        };
        if let Some(samples) = input {
            analysis = analyze(&samples, &cfg, &mut smoother)?;
            settled = analysis.peak < 1e-4
                && smoother.values().iter().all(|v| *v < 0.01)
                && smoother.caps().iter().all(|v| *v < 0.01);
            dirty = true;
        }

        let hint = match (keys.is_some(), lyrics.is_some()) {
            (true, true) => "  │  m: mode  l: lyrics  +/-: lyrics timing  q: quit",
            (true, false) => "  │  m: mode  q: quit",
            _ => "",
        };
        let track = now_playing
            .as_ref()
            .map(|n| format!("{}  │  ", lyricsview::track_label(n)))
            .unwrap_or_default();
        let status = if opts.show_status {
            format!(" {track}{}  │  {}{hint}", cfg.mode, capture.status())
        } else {
            String::new()
        };
        if status != last_status {
            last_status.clone_from(&status);
            dirty = true;
        }

        if dirty {
            let frame = project(&analysis, &cfg);
            let pal = theme.palette();
            let mut screen = String::with_capacity(size.0 * size.1 * 12);
            let (vx, vy, vw, vh) = place.vis;
            for (i, row) in render_lines(&frame, vw, vh, &pal).iter().enumerate() {
                let _ = write!(screen, "\x1b[{};{}H{row}", vy + i + 1, vx + 1);
            }
            if let Some(col) = place.divider {
                let c = crate::theme::lerp(pal.background, pal.foreground, 0.16);
                for y in 1..vh.saturating_sub(1) {
                    let _ = write!(
                        screen,
                        "\x1b[{};{}H\x1b[38;2;{};{};{}m│\x1b[0m",
                        y + 1,
                        col + 1,
                        c.0,
                        c.1,
                        c.2
                    );
                }
            }
            if let Some((lx, ly, _, _)) = place.lyrics {
                for (i, row) in panel.lines().enumerate() {
                    let _ = write!(screen, "\x1b[{};{}H{row}", ly + i + 1, lx + 1);
                }
            }
            if !status.is_empty() {
                let fg = theme.palette().foreground;
                let line: String = status.chars().take(size.0).collect();
                screen.push_str(&format!(
                    "\x1b[{};1H\x1b[38;2;{};{};{}m{line:<w$}\x1b[0m",
                    size.1,
                    fg.0,
                    fg.1,
                    fg.2,
                    w = size.0
                ));
            }
            if out
                .write_all(screen.as_bytes())
                .and_then(|()| out.flush())
                .is_err()
            {
                break Ok(drawn); // e.g. broken pipe
            }
            drawn += 1;
            dirty = false;
        }

        ticks += 1;
        if opts.frames.is_some_and(|n| ticks >= n) {
            break Ok(drawn);
        }
        if let Some(rest) = frame_time.checked_sub(started.elapsed()) {
            thread::sleep(rest);
        }
    };

    stop_keys.store(true, Ordering::Relaxed);
    drop(out);
    drop(guard);
    capture.stop();
    result
}

/// Lyrics only, full screen, no audio capture (`musicvisualizer lyrics`).
/// Returns the number of frames drawn.
pub fn run_lyrics(theme: Option<PathBuf>, frames: Option<u64>) -> Result<u64, VisualizerError> {
    let interactive = io::stdin().is_terminal() && io::stdout().is_terminal();
    let guard = TerminalGuard::enter(interactive);
    let stop_keys = Arc::new(AtomicBool::new(false));
    let keys = if guard.raw {
        spawn_keys(stop_keys.clone())
    } else {
        None
    };
    let mut theme = ThemeWatcher::new(theme.or_else(default_palette_path));
    let player = PlayerWatch::start(Duration::from_millis(400));
    let mut lyrics = LyricsWatch::start();
    let mut offset: i64 = 0;
    let mut view = lyricsview::View::new();
    let (mut drawn, mut ticks) = (0u64, 0u64);
    let mut last = String::new();
    let mut size = terminal_size();
    let mut out = io::stdout().lock();
    loop {
        if let Some(rx) = &keys {
            let mut quit = false;
            while let Ok(k) = rx.try_recv() {
                match k {
                    b'q' | b'Q' | 0x03 | 0x1b => quit = true,
                    k => {
                        offset_key(k, &mut offset);
                    }
                }
            }
            if quit {
                break;
            }
        }
        theme.poll();
        if ticks % 30 == 0 {
            let now = terminal_size();
            if now != size {
                size = now;
                last.clear();
                let _ = out.write_all(b"\x1b[2J");
            }
        }
        let np = player.now();
        lyrics.update(np.as_ref());
        let state = lyrics.state();
        let p = theme.palette();
        let (w, h) = size;
        let rows = view.draw(
            &state,
            np.as_ref(),
            w.saturating_sub(4),
            h.saturating_sub(3),
            &p,
            offset,
            0.0,
            Instant::now(),
        );
        let mut screen = String::new();
        for (i, row) in rows.iter().enumerate() {
            let _ = write!(screen, "\x1b[{};3H{row}", i + 2);
        }
        if keys.is_some() && h > 4 {
            let hint = "+/-: lyrics earlier / later   0: reset   q: quit";
            let dim = lerp_dim(p);
            screen.push_str(&format!(
                "\x1b[{h};1H\x1b[38;2;{};{};{}m{hint:^w$}\x1b[0m",
                dim.0, dim.1, dim.2
            ));
        }
        if screen != last {
            if out
                .write_all(screen.as_bytes())
                .and_then(|()| out.flush())
                .is_err()
            {
                break;
            }
            last = screen;
            drawn += 1;
        }
        ticks += 1;
        if frames.is_some_and(|n| ticks >= n) {
            break;
        }
        thread::sleep(Duration::from_millis(33)); // ~30 fps for the animations
    }
    stop_keys.store(true, Ordering::Relaxed);
    drop(out);
    drop(guard);
    Ok(drawn)
}

fn lerp_dim(p: crate::theme::Palette) -> crate::theme::Rgb {
    crate::theme::lerp(p.background, p.foreground, 0.4)
}

/// Terminal size as `(columns, rows)`.
fn terminal_size() -> (usize, usize) {
    if io::stdout().is_terminal() {
        if let Ok(text) = stty(&["size"]) {
            let mut it = text
                .split_whitespace()
                .filter_map(|v| v.parse::<usize>().ok());
            if let (Some(rows), Some(cols)) = (it.next(), it.next()) {
                if rows > 0 && cols > 0 {
                    return (cols, rows);
                }
            }
        }
    }
    let env = |k: &str, d: usize| {
        std::env::var(k)
            .ok()
            .and_then(|v| v.parse().ok())
            .filter(|v| *v > 0)
            .unwrap_or(d)
    };
    (env("COLUMNS", 80), env("LINES", 24))
}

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

/// Alternate screen + raw keyboard mode, restored on drop (also on errors).
struct TerminalGuard {
    alt: bool,
    saved: Option<String>,
    raw: bool,
}

impl TerminalGuard {
    fn enter(interactive: bool) -> Self {
        let alt = io::stdout().is_terminal();
        if alt {
            let mut o = io::stdout();
            let _ = o.write_all(b"\x1b[?1049h\x1b[?25l\x1b[2J");
            let _ = o.flush();
        }
        let saved = if interactive {
            stty(&["-g"]).ok()
        } else {
            None
        };
        // -isig: Ctrl-C arrives as a key so the terminal is always restored.
        let raw = saved.is_some()
            && stty(&["-icanon", "-echo", "-isig", "min", "0", "time", "1"]).is_ok();
        Self { alt, saved, raw }
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        if let Some(saved) = &self.saved {
            let _ = stty(&[saved.as_str()]);
        }
        if self.alt {
            let mut o = io::stdout();
            let _ = o.write_all(b"\x1b[0m\x1b[?25h\x1b[?1049l");
            let _ = o.flush();
        }
    }
}

/// Read single key presses from the terminal on a background thread.
fn spawn_keys(stop: Arc<AtomicBool>) -> Option<Receiver<u8>> {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layouts() {
        let side = layout(160, 40, 1, true);
        assert_eq!(side.vis, (0, 0, 88, 39));
        assert_eq!(side.lyrics, Some((90, 0, 69, 39)));
        assert_eq!(side.divider, Some(88));
        let stacked = layout(80, 30, 1, true);
        assert_eq!(stacked.lyrics, Some((0, 16, 80, 13)));
        assert_eq!(stacked.vis, (0, 0, 80, 16));
        assert_eq!(layout(80, 8, 1, true).lyrics, None);
        assert_eq!(layout(160, 40, 1, false).vis, (0, 0, 160, 39));
    }

    #[test]
    fn cycles_through_all_modes() {
        let mut m = Mode::SpectrumBars;
        let mut seen = vec![m];
        for _ in 0..4 {
            m = next_mode(m);
            seen.push(m);
        }
        assert_eq!(next_mode(m), Mode::SpectrumBars);
        seen.dedup();
        assert_eq!(seen.len(), 5);
    }
}
