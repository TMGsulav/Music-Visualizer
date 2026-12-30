//! The terminal app: capture -> analyze -> render, with the lyrics and the cover.
//!
//! Screen, on a wide terminal:
//!
//! ```text
//!  ╭──────────╮
//!  │  cover   │     sung line                (glass lyrics)
//!  ╰──────────╯     next line
//!  Title            line after
//!  artist
//!  ━━━━━━──────
//!  1:23    -2:10
//!  ▂▃▅▇▆▄▃▂▁▂▃▅▆▇▅▃▂▁▂▃▄▆▇▆▄▃  (visualizer strip, coloured after the cover)
//!  m mode  l lyrics  ...                     (key hints)
//! ```
//!
//! Narrower terminals get a small cover strip above the lyrics, small ones just the
//! lyrics with a title row. Audio capture runs on its own thread (see
//! [`crate::capture`]); this loop reads the newest samples at a capped frame rate. When
//! no new audio arrives the bars decay to rest and redraws stop, so an idle visualizer
//! costs almost no CPU.

use std::fmt::Write as _;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::art::{self, ArtState, ArtWatch, Protocol};
#[cfg(not(windows))]
use crate::capture::CaptureCommand;
use crate::capture::{Capture, SampleBuffer};
use crate::config::Config;
use crate::dsp::{analyze, Smoother};
use crate::error::VisualizerError;
use crate::lyrics::LyricsWatch;
use crate::lyricsview::{self, Align, Tones};
use crate::nowview::{NowView, Place};
use crate::player::PlayerWatch;
use crate::render::{project, Mode, ALL};
use crate::scenes::Scene;
use crate::sys::{spawn_keys, terminal_size, TerminalGuard};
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
    /// Draw the key hint line.
    pub show_status: bool,
    /// Show the synced lyrics of the playing track (`l` toggles).
    pub lyrics: bool,
    /// Capture audio and draw the visualizer (off for `lyrics`; `v` toggles the strip).
    pub visualizer: bool,
    /// How the cover is drawn (`a` toggles it).
    pub art: Protocol,
    /// Large lyrics and title (kitty text sizing; `b` toggles).
    pub big: bool,
}

/// True when the terminal draws text at other sizes (kitty 0.40+, OSC 66).
pub fn text_sizing() -> bool {
    let var = |k: &str| std::env::var(k).unwrap_or_default();
    var("TMUX").is_empty() && (!var("KITTY_WINDOW_ID").is_empty() || var("TERM") == "xterm-kitty")
}

/// A rectangle on screen: (column, row, width, height), 0-based.
type Rect = (usize, usize, usize, usize);

/// Where the "now playing" info goes.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Info {
    /// A column left of the lyrics.
    Card(Rect),
    /// A strip above the lyrics.
    Strip(Rect),
    /// A title row inside the lyrics view.
    Inline,
}

/// Where everything goes.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Layout {
    vis: Option<Rect>,
    lyrics: Option<Rect>,
    info: Info,
}

fn layout(w: usize, h: usize, status_rows: usize, lyrics: bool, vis: bool, art: bool) -> Layout {
    let avail = h.saturating_sub(status_rows).max(1);
    let full = (0, 0, w, avail);
    if !lyrics || (avail < 10 && vis) {
        return Layout {
            vis: Some(full),
            lyrics: None,
            info: Info::Inline,
        };
    }
    let vh = match (vis, avail) {
        (false, _) => 0,
        (true, 0..=17) => (avail / 4).max(3),
        (true, _) => (avail * 28 / 100).clamp(5, 14),
    };
    let top = avail - vh;
    let vis = (vh > 0).then_some((0, top, w, vh));
    if art && w >= 96 && top >= 16 {
        let cw = (w * 30 / 100).clamp(34, 54);
        return Layout {
            vis,
            lyrics: Some((cw + 2, 1, w - cw - 5, top - 1)),
            info: Info::Card((0, 0, cw, top)),
        };
    }
    if art && w >= 50 && top >= 15 {
        return Layout {
            vis,
            lyrics: Some((2, 8, w - 4, top - 8)),
            info: Info::Strip((0, 0, w, 7)),
        };
    }
    Layout {
        vis,
        lyrics: Some((1, 0, w.saturating_sub(2).max(1), top)),
        info: Info::Inline,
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
    let i = ALL.iter().position(|m| *m == mode).unwrap_or(0);
    ALL[(i + 1) % ALL.len()]
}

/// The key hint line: keys on the left, mode and capture on the right.
fn hint_line(width: usize, keys: bool, vis: bool, lyrics: bool, right: &str, t: &Tones) -> String {
    let mut items: Vec<(&str, &str)> = Vec::new();
    if keys {
        if vis {
            items.push(("m", "mode"));
            items.push(("v", "bars"));
        }
        if lyrics {
            items.push(("l", "lyrics"));
            items.push(("a", "cover"));
            items.push(("b", "size"));
            items.push(("+/-", "sync"));
        }
        items.push(("q", "quit"));
    }
    // Narrow terminals: drop the right part first, then keys from the end (quit stays).
    let len = |items: &[(&str, &str)]| -> usize {
        1 + items
            .iter()
            .map(|(k, w)| k.chars().count() + w.chars().count() + 4)
            .sum::<usize>()
    };
    while items.len() > 1 && len(&items) > width {
        items.remove(items.len() - 2);
    }
    // The right part keeps its end (mode and capture) when it does not fit.
    let room = width.saturating_sub(len(&items) + 1);
    let n = right.chars().count();
    let right: String = if n > room {
        right.chars().skip(n - room).collect()
    } else {
        right.to_string()
    };
    let mut c = lyricsview::cells(" ", t.at(0.3), false);
    for (k, what) in items {
        c.extend(lyricsview::cells(k, t.at(0.55), true));
        c.extend(lyricsview::cells(&format!(" {what}   "), t.at(0.3), false));
    }
    let used = c.len();
    let gap = width.saturating_sub(used + right.chars().count());
    c.extend(lyricsview::cells(&" ".repeat(gap), t.at(0.3), false));
    c.extend(lyricsview::cells(&right, t.at(0.3), false));
    lyricsview::row_string(&c, width, Align::Left, 1)
}

/// Capture what the computer plays: PipeWire/PulseAudio tools on Linux, WASAPI
/// loopback on Windows.
pub fn start_capture(cfg: &Config, buffer: Arc<SampleBuffer>) -> Result<Capture, VisualizerError> {
    #[cfg(windows)]
    {
        let _ = cfg;
        Capture::system(buffer)
    }
    #[cfg(not(windows))]
    {
        Capture::start(
            CaptureCommand::for_backend(cfg.capture, cfg.sample_rate),
            buffer,
        )
    }
}

/// Run the live app until `q`/Ctrl-C (or `frames` ticks). Returns the frames drawn.
pub fn run(opts: Options) -> Result<u64, VisualizerError> {
    let mut cfg = opts.config;
    let buffer = Arc::new(SampleBuffer::new(cfg.fft_size * 4));
    let mut capture = if !opts.visualizer {
        None
    } else if opts.stdin {
        Some(Capture::from_reader(io::stdin(), buffer.clone(), "stdin")?)
    } else {
        Some(start_capture(&cfg, buffer.clone())?)
    };
    // On Windows the device decides the rate; the bands need to know it.
    if let Some(rate) = capture.as_ref().and_then(Capture::rate) {
        cfg.sample_rate = rate;
    }
    let interactive = !opts.stdin && io::stdin().is_terminal() && io::stdout().is_terminal();
    let guard = TerminalGuard::enter(interactive);
    let stop_keys = Arc::new(AtomicBool::new(false));
    let keys = if guard.raw {
        spawn_keys(stop_keys.clone())
    } else {
        None
    };
    let mut theme = ThemeWatcher::new(opts.theme.or_else(default_palette_path));
    let (mut show_lyrics, mut show_vis) = (opts.lyrics, opts.visualizer);
    let mut show_art = opts.art != Protocol::Off;
    let mut big = opts.big;
    let player = opts
        .lyrics
        .then(|| PlayerWatch::start(Duration::from_millis(400)));
    let mut lyrics = opts.lyrics.then(LyricsWatch::start);
    let mut covers = (opts.lyrics && opts.art != Protocol::Off).then(ArtWatch::start);
    let mut offset: i64 = 0;
    let mut view = lyricsview::View::new();
    let mut now_view = NowView::new();
    let mut scene = Scene::new();
    let mut smoother = Smoother::new(cfg.bands);
    let zeros = vec![0.0; cfg.fft_size];
    let frame_time = Duration::from_secs_f64(1.0 / f64::from(cfg.refresh_hz));

    let mut size = terminal_size();
    let mut last_written = buffer.written();
    let mut quiet = 0u32;
    let mut settled = true;
    let mut analysis = analyze(&zeros, &cfg, &mut smoother)?;
    let mut shown = theme.palette();
    // Rows of everything but the visualizer, as drawn last: (row, col, text). Only rows
    // that changed are sent again (big text and the cover cost the terminal most).
    let mut last_ui: Vec<(usize, usize, String)> = Vec::new();
    let mut last_layout: Option<Layout> = None;
    // The picture on screen (kitty): (image id, absolute 1-based col, row, cols, rows).
    let mut placed: Option<(u32, usize, usize, usize, usize)> = None;
    let mut dirty = true;
    let (mut drawn, mut ticks) = (0u64, 0u64);
    let mut out = io::stdout().lock();

    let result = loop {
        let started = Instant::now();
        let mut clear = false;
        if let Some(rx) = &keys {
            let mut quit = false;
            while let Ok(key) = rx.try_recv() {
                match key {
                    b'q' | b'Q' | 0x03 => quit = true,
                    0x1b if !opts.visualizer => quit = true,
                    b'm' | b'M' if show_vis => {
                        cfg.mode = next_mode(cfg.mode);
                        dirty = true;
                    }
                    b'v' | b'V' if opts.visualizer && lyrics.is_some() => {
                        show_vis = !show_vis;
                        clear = true;
                    }
                    b'l' | b'L' if lyrics.is_some() && opts.visualizer => {
                        show_lyrics = !show_lyrics;
                        clear = true;
                    }
                    b'a' | b'A' if covers.is_some() => {
                        show_art = !show_art;
                        clear = true;
                    }
                    b'b' | b'B' => {
                        big = !big;
                        clear = true;
                    }
                    k => dirty |= offset_key(k, &mut offset),
                }
            }
            if quit {
                break Ok(drawn);
            }
        }
        let now = Instant::now();
        let now_playing = player.as_ref().and_then(PlayerWatch::now);
        if let Some(l) = lyrics.as_mut() {
            l.update(now_playing.as_ref());
        }
        if let Some(c) = covers.as_mut() {
            c.update(now_playing.as_ref().map_or("", |n| n.art_url.as_str()));
        }
        let cover = covers.as_ref().map_or(ArtState::None, ArtWatch::state);
        theme.poll();
        // Colours follow the cover, gliding over a few frames.
        let target = match &cover {
            ArtState::Ready(c) if show_art => c
                .tint
                .map_or(theme.palette(), |t| theme.palette().tinted(t)),
            _ => theme.palette(),
        };
        if shown != target {
            shown = shown.towards(target, 0.12);
            dirty = true;
        }
        let tones = Tones::new(&shown);

        let ws = terminal_size();
        if (ws.0, ws.1) != (size.0, size.1) {
            clear = true;
        }
        size = ws;
        let (w, h) = (size.0, size.1);
        let place = layout(
            w,
            h,
            usize::from(opts.show_status),
            show_lyrics && lyrics.is_some(),
            show_vis,
            show_art && covers.is_some(),
        );
        if last_layout != Some(place) {
            clear = true;
            last_layout = Some(place);
        }
        if clear {
            let _ = out.write_all(b"\x1b[2J");
            if let Some((id, ..)) = placed.take() {
                let _ = out.write_all(art::kitty_delete(id).as_bytes());
            }
            last_ui.clear();
            dirty = true;
        }

        // Everything but the visualizer: lyrics, the card, the hints.
        let pos = now_playing
            .as_ref()
            .map_or(0, |n| (n.position_now() as i64 + offset).max(0) as u64);
        let mut ui: Vec<(usize, usize, String)> = Vec::new();
        let mut picture: Option<Place> = None;
        let mut picture_at = (0, 0);
        let protocol = if show_art { opts.art } else { Protocol::Off };
        let aspect = size.2;
        match place.info {
            Info::Card((x, y, cw, ch)) => {
                let (rows, p) = now_view.card(
                    now_playing.as_ref(),
                    pos,
                    &cover,
                    protocol,
                    (cw, ch),
                    aspect,
                    &tones,
                    big && text_sizing(),
                );
                for (i, r) in rows.iter().enumerate() {
                    ui.push((y + i + 1, x + 1, r.clone()));
                }
                picture = p;
                picture_at = (x, y);
            }
            Info::Strip((x, y, sw, sh)) => {
                let (rows, p) = now_view.strip(
                    now_playing.as_ref(),
                    pos,
                    &cover,
                    protocol,
                    (sw, sh),
                    aspect,
                    &tones,
                );
                for (i, r) in rows.iter().enumerate() {
                    ui.push((y + i + 1, x + 1, r.clone()));
                }
                picture = p;
                picture_at = (x, y);
            }
            Info::Inline => {}
        }
        if let (Some(l), Some((lx, ly, lw, lh))) = (&lyrics, place.lyrics) {
            view.header = place.info == Info::Inline;
            view.align = if matches!(place.info, Info::Card(_)) {
                Align::Left
            } else {
                Align::Centre
            };
            view.scale = if big && text_sizing() { 2 } else { 1 };
            let level = project(&analysis, &cfg).level;
            let rows = view.draw(
                &l.state(),
                now_playing.as_ref(),
                lw,
                lh,
                &shown,
                offset,
                level,
                now,
            );
            for (i, r) in rows.iter().enumerate() {
                ui.push((ly + i + 1, lx + 1, r.clone()));
            }
        }
        if opts.show_status && h > 1 {
            let mut right = String::new();
            if place.info == Info::Inline || place.lyrics.is_none() {
                if let Some(n) = &now_playing {
                    right = lyricsview::track_label(n);
                }
            }
            if show_vis {
                if !right.is_empty() {
                    right.push_str("  ·  ");
                }
                right.push_str(&cfg.mode.to_string());
                if let Some(c) = &capture {
                    let _ = write!(right, "  ·  {}", c.status());
                }
            }
            if offset != 0 {
                let _ = write!(right, "  ·  lyrics {:+.2}s", offset as f64 / 1000.0);
            }
            right.push(' ');
            let line = hint_line(
                w,
                keys.is_some(),
                show_vis,
                lyrics.is_some(),
                &right,
                &tones,
            );
            ui.push((h, 1, line));
        }
        if ui != last_ui {
            dirty = true;
        }

        // Audio.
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
            dirty |= show_vis;
        }

        if dirty {
            let mut screen = String::with_capacity(w * h * 12);
            if let Some((vx, vy, vw, vh)) = place.vis {
                let frame = project(&analysis, &cfg);
                for (i, row) in scene.render(&frame, vw, vh, &shown).iter().enumerate() {
                    let _ = write!(screen, "\x1b[{};{}H{row}", vy + i + 1, vx + 1);
                }
            }
            let all = last_ui.len() != ui.len();
            for (i, (row, col, text)) in ui.iter().enumerate() {
                if all || last_ui[i].2 != *text || (last_ui[i].0, last_ui[i].1) != (*row, *col) {
                    let _ = write!(screen, "\x1b[{row};{col}H{text}");
                }
            }
            // The cover picture (kitty): sent again only when it or its place changes.
            let want = match (&cover, picture) {
                (ArtState::Ready(c), Some(p)) => Some((
                    c.id,
                    picture_at.0 + p.col + 1,
                    picture_at.1 + p.row + 1,
                    p.cols,
                    p.rows,
                )),
                _ => None,
            };
            if want != placed {
                if let Some((id, ..)) = placed {
                    screen.push_str(&art::kitty_delete(id));
                }
                if let (Some((_, col, row, cols, rows)), ArtState::Ready(c)) = (want, &cover) {
                    screen.push_str(&art::kitty_show(c, col, row, cols, rows));
                }
                placed = want;
            }
            if out
                .write_all(screen.as_bytes())
                .and_then(|()| out.flush())
                .is_err()
            {
                break Ok(drawn); // e.g. broken pipe
            }
            last_ui = ui;
            drawn += 1;
            dirty = false;
        }

        ticks += 1;
        if opts.frames.is_some_and(|n| ticks >= n) {
            break Ok(drawn);
        }
        // Without audio (lyrics only) ~30 fps is plenty for the animations.
        let tick = if show_vis {
            frame_time
        } else {
            frame_time.max(Duration::from_millis(33))
        };
        if let Some(rest) = tick.checked_sub(started.elapsed()) {
            thread::sleep(rest);
        }
    };

    stop_keys.store(true, Ordering::Relaxed);
    if let Some((id, ..)) = placed {
        let _ = out.write_all(art::kitty_delete(id).as_bytes());
        let _ = out.flush();
    }
    drop(out);
    drop(guard);
    if let Some(c) = capture.as_mut() {
        c.stop();
    }
    result
}

/// Lyrics only, full screen, no audio capture (`musicvisualizer lyrics`).
/// Returns the number of frames drawn.
pub fn run_lyrics(theme: Option<PathBuf>, frames: Option<u64>) -> Result<u64, VisualizerError> {
    run(Options {
        config: Config::default(),
        stdin: false,
        frames,
        theme,
        show_status: true,
        lyrics: true,
        visualizer: false,
        art: Protocol::detect(),
        big: text_sizing(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::Palette;

    #[test]
    fn layouts() {
        // Wide: card left, lyrics right, visualizer strip at the bottom.
        let wide = layout(160, 45, 1, true, true, true);
        assert_eq!(wide.vis, Some((0, 32, 160, 12)));
        assert_eq!(wide.info, Info::Card((0, 0, 48, 32)));
        assert_eq!(wide.lyrics, Some((50, 1, 107, 31)));
        // Medium: a cover strip above the lyrics.
        let mid = layout(80, 40, 1, true, true, true);
        assert_eq!(mid.info, Info::Strip((0, 0, 80, 7)));
        assert_eq!(mid.lyrics, Some((2, 8, 76, 21)));
        // No cover: lyrics with their own title row.
        let plain = layout(80, 30, 1, true, true, false);
        assert_eq!(plain.info, Info::Inline);
        assert_eq!(plain.lyrics, Some((1, 0, 78, 21)));
        // Lyrics off or tiny: the visualizer alone.
        assert_eq!(layout(80, 8, 1, true, true, true).lyrics, None);
        assert_eq!(
            layout(160, 40, 1, false, true, true).vis,
            Some((0, 0, 160, 39))
        );
        // Visualizer off: the lyrics take the height.
        let novis = layout(160, 45, 1, true, false, true);
        assert_eq!(novis.vis, None);
        assert_eq!(novis.info, Info::Card((0, 0, 48, 44)));
    }

    #[test]
    fn hint_line_fills_the_width() {
        let t = Tones::new(&Palette::default());
        let s = hint_line(100, true, true, true, "spectrum_bars ", &t);
        let text = crate::lyricsview::tests::strip(&s);
        assert_eq!(text.chars().count(), 100);
        assert!(text.contains("m mode") && text.contains("q quit"));
        assert!(text.trim_end().ends_with("spectrum_bars"));
        let narrow = crate::lyricsview::tests::strip(&hint_line(
            40,
            true,
            true,
            true,
            "long right part",
            &t,
        ));
        assert_eq!(narrow.chars().count(), 40);
        assert!(
            narrow.contains("q quit") && !narrow.contains("long"),
            "{narrow}"
        );
    }

    #[test]
    fn cycles_through_all_modes() {
        let mut m = Mode::SpectrumBars;
        let mut seen = vec![m];
        for _ in 0..ALL.len() - 1 {
            m = next_mode(m);
            seen.push(m);
        }
        assert_eq!(next_mode(m), Mode::SpectrumBars);
        seen.dedup();
        assert_eq!(seen.len(), ALL.len());
    }
}
