//! Drawing lyrics in the terminal, karaoke style:
//!
//! * the current line fills from left to right as it is sung (per word with enhanced
//!   LRC timings, else spread over the line), with a soft edge where the fill is;
//! * lines glide up through the spacing rows and cross-fade when the line changes;
//! * the sung part glows a little brighter with the music;
//! * three dots fill up during the intro and instrumental breaks;
//! * a header with the title, the artist and a progress bar.
//!
//! [`View::draw`] returns rows of exactly the requested width; `app` places them.

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use crate::lyrics::{Lyrics, State};
use crate::player::{NowPlaying, Status};
use crate::theme::{lerp, Palette, Rgb};

/// How long a line change takes to glide and fade.
const GLIDE: Duration = Duration::from_millis(320);

/// A run of text in one colour.
#[derive(Debug, Clone, PartialEq)]
struct Span {
    text: String,
    color: Rgb,
    bold: bool,
}

fn span(text: impl Into<String>, color: Rgb, bold: bool) -> Span {
    Span {
        text: text.into(),
        color,
        bold,
    }
}

/// Cells of one coloured character each (for the karaoke sweep).
type Cells = Vec<(char, Rgb, bool)>;

/// Centre spans in `width` cells (cutting with an ellipsis when too long).
fn centred(spans: &[Span], width: usize) -> String {
    let cells: Cells = spans
        .iter()
        .flat_map(|s| s.text.chars().map(move |c| (c, s.color, s.bold)))
        .collect();
    centred_cells(&cells, width)
}

fn centred_cells(cells: &[(char, Rgb, bool)], width: usize) -> String {
    let mut cells = cells.to_vec();
    if cells.len() > width {
        cells.truncate(width.saturating_sub(1));
        let last = cells
            .last()
            .map_or((' ', Rgb(128, 128, 128), false), |c| ('…', c.1, c.2));
        cells.push(last);
    }
    let pad = (width - cells.len()) / 2;
    let mut out = " ".repeat(pad);
    let mut cur: Option<(Rgb, bool)> = None;
    for (ch, color, bold) in &cells {
        if cur != Some((*color, *bold)) {
            let _ = write!(
                out,
                "\x1b[0;{}38;2;{};{};{}m",
                if *bold { "1;" } else { "" },
                color.0,
                color.1,
                color.2
            );
            cur = Some((*color, *bold));
        }
        out.push(*ch);
    }
    out.push_str("\x1b[0m");
    out.push_str(&" ".repeat(width - pad - cells.len()));
    out
}

fn blank(width: usize) -> String {
    " ".repeat(width)
}

/// Ease out (fast start, soft landing).
fn ease(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

fn mmss(ms: u64) -> String {
    format!("{}:{:02}", ms / 60_000, ms / 1000 % 60)
}

/// Short "Artist — Title" for the status line.
pub fn track_label(np: &NowPlaying) -> String {
    let (artist, title) = crate::lyrics::clean(&np.artist, &np.title);
    let mark = if np.status == Status::Playing {
        "♪"
    } else {
        "⏸"
    };
    if artist.is_empty() {
        format!("{mark} {title}")
    } else {
        format!("{mark} {artist} — {title}")
    }
}

/// Colours derived from the palette.
struct Tones {
    hot: Rgb,
    warm: Rgb,
    text: Rgb,
    dim: Rgb,
    faint: Rgb,
}

impl Tones {
    fn new(p: &Palette) -> Self {
        Self {
            hot: p.primary,
            warm: lerp(p.primary, p.foreground, 0.45),
            text: lerp(p.background, p.foreground, 0.62),
            dim: lerp(p.background, p.foreground, 0.38),
            faint: lerp(p.background, p.foreground, 0.2),
        }
    }
}

/// The lyrics view; keeps the little state the animations need.
#[derive(Debug)]
pub struct View {
    line: Option<usize>,
    prev: Option<usize>,
    changed: Instant,
    key: String,
}

impl Default for View {
    fn default() -> Self {
        Self::new()
    }
}

impl View {
    /// A new view.
    pub fn new() -> Self {
        Self {
            line: None,
            prev: None,
            changed: Instant::now() - GLIDE,
            key: String::new(),
        }
    }

    /// True while an animation is running (redraw every frame).
    pub fn animating(&self) -> bool {
        self.changed.elapsed() < GLIDE
    }

    /// Draw `rows` lines of `width` cells. `level` (0..1) is the music's loudness,
    /// `offset_ms` moves the lyrics earlier (+) or later (-).
    #[allow(clippy::too_many_arguments)]
    pub fn draw(
        &mut self,
        state: &State,
        np: Option<&NowPlaying>,
        width: usize,
        rows: usize,
        palette: &Palette,
        offset_ms: i64,
        level: f32,
        now: Instant,
    ) -> Vec<String> {
        let width = width.max(1);
        let tones = Tones::new(palette);
        let mut out = Vec::with_capacity(rows);
        let pos = np.map_or(0, |n| (n.position_now() as i64 + offset_ms).max(0) as u64);
        if rows >= 8 {
            out.push(self.title_row(np, width, &tones));
            out.push(progress_row(np, pos, width, &tones, palette, offset_ms));
            out.push(blank(width));
        }
        let body = rows - out.len();
        let mid = body / 2;
        let message = |m: &str, out: &mut Vec<String>| {
            for r in 0..body {
                out.push(if r == mid {
                    centred(&[span(m, tones.dim, false)], width)
                } else {
                    blank(width)
                });
            }
        };
        match state {
            State::Idle => message("nothing playing", &mut out),
            State::Loading(_) => message("· · ·  finding lyrics", &mut out),
            State::Missing(_, why) => message(why, &mut out),
            State::Found(_, l) if l.is_empty() => {
                let p = np
                    .filter(|n| n.length_ms > 0)
                    .map_or(0.0, |n| pos as f32 / n.length_ms as f32);
                for r in 0..body {
                    out.push(if r == mid {
                        dots(p, width, &tones, "instrumental")
                    } else {
                        blank(width)
                    });
                }
            }
            State::Found(key, l) if !l.synced.is_empty() => {
                if *key != self.key {
                    self.key.clone_from(key);
                    self.line = None;
                    self.prev = None;
                }
                let cur = l.line_at(pos);
                if cur != self.line {
                    self.prev = self.line;
                    self.line = cur;
                    self.changed = now;
                }
                out.extend(self.synced_rows(l, cur, pos, width, body, &tones, level, now));
            }
            State::Found(_, l) => out.extend(plain_rows(l, np, pos, width, body, &tones)),
        }
        out.truncate(rows);
        out
    }

    fn title_row(&self, np: Option<&NowPlaying>, width: usize, t: &Tones) -> String {
        let Some(np) = np else { return blank(width) };
        let (artist, title) = crate::lyrics::clean(&np.artist, &np.title);
        let mut spans = vec![span(title, t.warm, true)];
        if !artist.is_empty() {
            spans.push(span("  ·  ", t.faint, false));
            spans.push(span(artist, t.dim, false));
        }
        if np.status != Status::Playing {
            spans.insert(0, span("⏸  ", t.dim, false));
        }
        centred(&spans, width)
    }

    #[allow(clippy::too_many_arguments)]
    fn synced_rows(
        &self,
        l: &Lyrics,
        cur: Option<usize>,
        pos: u64,
        width: usize,
        body: usize,
        t: &Tones,
        level: f32,
        now: Instant,
    ) -> Vec<String> {
        let gap = if body >= 9 { 2 } else { 1 };
        let mid = body / 2;
        let a =
            ease(now.saturating_duration_since(self.changed).as_secs_f32() / GLIDE.as_secs_f32());
        // Glide: the new line starts one slot lower and moves up into the centre.
        let moving_up = matches!((self.prev, cur), (Some(p), Some(c)) if c == p + 1)
            || (self.prev.is_none() && cur == Some(0));
        let shift = if moving_up {
            ((1.0 - a) * gap as f32).round() as i64
        } else {
            0
        };
        let centre = cur.map_or(-1, |c| c as i64);
        let mut rows = Vec::with_capacity(body);
        for r in 0..body {
            let rel = r as i64 - mid as i64 - shift;
            if rel.rem_euclid(gap as i64) != 0 {
                rows.push(blank(width));
                continue;
            }
            let slot = rel.div_euclid(gap as i64);
            let idx = centre + slot;
            if idx < 0 || idx as usize >= l.synced.len() {
                // Before the first line: the intro dots in the centre slot.
                if slot == 0 && idx < 0 {
                    let first = l.synced.first().map_or(0, |f| f.0);
                    rows.push(if first > 2500 && pos < first {
                        dots(pos as f32 / first as f32, width, t, "")
                    } else {
                        blank(width)
                    });
                } else {
                    rows.push(blank(width));
                }
                continue;
            }
            let i = idx as usize;
            let (start, text) = (&l.synced[i].0, l.synced[i].1.as_str());
            let next = l.synced.get(i + 1).map(|n| n.0);
            if slot == 0 {
                if text.trim().is_empty() || text.trim() == "♪" {
                    let p = next.map_or(1.0, |n| (pos - start) as f32 / (n - start).max(1) as f32);
                    rows.push(dots(p, width, t, ""));
                } else {
                    rows.push(karaoke(
                        text,
                        l.words.get(i).map_or(&[][..], Vec::as_slice),
                        *start,
                        next,
                        pos,
                        width,
                        t,
                        level,
                        a,
                    ));
                }
                continue;
            }
            let text = if text.trim().is_empty() { "♪" } else { text };
            let dist = slot.unsigned_abs() as f32;
            let mut color = lerp(t.text, t.faint, ((dist - 1.0) / 3.0).clamp(0.0, 1.0));
            if slot < 0 {
                color = lerp(color, t.faint, 0.25); // already sung: a touch dimmer
            }
            // The line that just left the centre fades down from the highlight.
            if Some(i) == self.prev && a < 1.0 {
                color = lerp(t.warm, color, a);
            }
            rows.push(centred(&[span(text, color, false)], width));
        }
        rows
    }
}

/// The current line: the sung part bright (glowing with the music), a soft edge,
/// the rest in plain text colour. `appear` fades the line in when it becomes current.
#[allow(clippy::too_many_arguments)]
fn karaoke(
    text: &str,
    words: &[(u64, usize)],
    start: u64,
    next: Option<u64>,
    pos: u64,
    width: usize,
    t: &Tones,
    level: f32,
    appear: f32,
) -> String {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len().max(1) as f32;
    let elapsed = pos.saturating_sub(start) as f32;
    // How far the fill is, in characters.
    let edge = if words.is_empty() {
        // No word timings: spread over the time the line takes, but not longer than
        // singing it would (long gaps are breaks, not slow singing).
        let natural = 600.0 + 95.0 * n;
        let until_next = next.map_or(natural, |nx| (nx - start) as f32 * 0.92);
        n * (elapsed / until_next.min(natural).max(1.0)).clamp(0.0, 1.0)
    } else {
        let mut e = 0.0;
        for (k, &(wt, ci)) in words.iter().enumerate() {
            if pos < wt {
                break;
            }
            let end_ci = words.get(k + 1).map_or(chars.len(), |w| w.1);
            let end_t = words
                .get(k + 1)
                .map_or_else(|| next.unwrap_or(wt + 800).min(wt + 1500), |w| w.0);
            let f = ((pos - wt) as f32 / (end_t.saturating_sub(wt)).max(1) as f32).clamp(0.0, 1.0);
            e = ci as f32 + f * (end_ci - ci) as f32;
        }
        e
    };
    let glow = (level * 0.5).clamp(0.0, 0.35);
    let mut cells: Cells = Vec::with_capacity(chars.len());
    for (i, &c) in chars.iter().enumerate() {
        // Sung text: a gradient from the accent towards a lighter tone along the line,
        // lifted by the music.
        let along = i as f32 / n;
        let sung = lerp(
            lerp(t.hot, t.warm, along * 0.6),
            Rgb(255, 255, 255),
            glow * 0.5,
        );
        let x = i as f32 + 0.5;
        let k = ((edge - x) / 1.6 + 0.5).clamp(0.0, 1.0); // soft edge, ~2 cells wide
        let mut color = lerp(t.text, sung, k);
        color = lerp(t.dim, color, appear.max(0.35));
        cells.push((c, color, k > 0.5));
    }
    // Keep the fill visible on lines wider than the screen.
    if cells.len() > width && width > 2 {
        let start = ((edge as usize).saturating_sub(width * 2 / 3)).min(cells.len() - width + 1);
        let mut view: Cells = cells[start..start + width - 1].to_vec();
        if start > 0 {
            view[0].0 = '…';
        }
        view.push(('…', t.dim, false));
        return centred_cells(&view, width);
    }
    centred_cells(&cells, width)
}

/// "●  ●  ●" filling up with `p` (0..1), breathing softly.
fn dots(p: f32, width: usize, t: &Tones, label: &str) -> String {
    let breath = 0.5 + 0.5 * (epoch_secs() * 2.4).sin();
    let mut spans = Vec::new();
    for k in 0..3 {
        let lit = (p * 3.0 - k as f32).clamp(0.0, 1.0);
        let base = lerp(t.faint, t.hot, lit);
        let c = lerp(base, t.warm, 0.25 * breath * lit);
        spans.push(span(if lit > 0.0 { "●" } else { "○" }, c, false));
        if k < 2 {
            spans.push(span("   ", t.faint, false));
        }
    }
    if !label.is_empty() {
        spans.push(span(format!("     {label}"), t.dim, false));
    }
    centred(&spans, width)
}

/// Seconds on the wall clock (for animations that should not depend on a start time).
fn epoch_secs() -> f32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| (d.as_millis() % 1_000_000) as f32 / 1000.0)
}

/// "1:23  ━━━━━━━━╸──────────  3:33".
fn progress_row(
    np: Option<&NowPlaying>,
    pos: u64,
    width: usize,
    t: &Tones,
    p: &Palette,
    offset_ms: i64,
) -> String {
    let Some(np) = np.filter(|n| n.length_ms > 0) else {
        return blank(width);
    };
    let bar = width.saturating_sub(16).min(46);
    if bar < 6 {
        return blank(width);
    }
    let frac = (pos as f32 / np.length_ms as f32).clamp(0.0, 1.0);
    let filled = (frac * bar as f32) as usize;
    let mut spans = vec![span(
        format!("{}  ", mmss(pos.min(np.length_ms))),
        t.dim,
        false,
    )];
    spans.push(span(
        "━".repeat(filled),
        lerp(p.accent, p.primary, 0.6),
        false,
    ));
    if filled < bar {
        spans.push(span("╸", t.hot, false));
        spans.push(span("─".repeat(bar - filled - 1), t.faint, false));
    }
    spans.push(span(format!("  {}", mmss(np.length_ms)), t.dim, false));
    if offset_ms != 0 {
        spans.push(span(
            format!("   {:+.2}s", offset_ms as f64 / 1000.0),
            t.faint,
            false,
        ));
    }
    centred(&spans, width)
}

/// Plain (unsynced) lyrics: scroll with the song's progress, centre line brightest.
fn plain_rows(
    l: &Lyrics,
    np: Option<&NowPlaying>,
    pos: u64,
    width: usize,
    body: usize,
    t: &Tones,
) -> Vec<String> {
    let n = l.plain.len();
    let frac = np
        .filter(|n| n.length_ms > 0)
        .map_or(0.0, |n| pos as f64 / n.length_ms as f64);
    let at = (frac * n as f64) as i64;
    let mid = body as i64 / 2;
    (0..body as i64)
        .map(|r| {
            let i = at + r - mid;
            match usize::try_from(i).ok().and_then(|i| l.plain.get(i)) {
                Some(text) => {
                    let d = (r - mid).unsigned_abs() as f32;
                    centred(
                        &[span(
                            text.as_str(),
                            lerp(t.text, t.faint, (d / 5.0).min(1.0)),
                            false,
                        )],
                        width,
                    )
                }
                None if r == 0 => centred(&[span("lyrics without timing", t.faint, false)], width),
                None => blank(width),
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lyrics::parse_lrc;

    fn strip(s: &str) -> String {
        let mut out = String::new();
        let mut esc = false;
        for c in s.chars() {
            match (esc, c) {
                (false, '\x1b') => esc = true,
                (true, 'm') => esc = false,
                (true, _) => {}
                (false, c) => out.push(c),
            }
        }
        out
    }

    fn np(pos_ms: u64) -> NowPlaying {
        NowPlaying {
            player: "test".into(),
            status: Status::Paused,
            artist: "A".into(),
            title: "T".into(),
            album: String::new(),
            length_ms: 100_000,
            position_ms: pos_ms,
            url: String::new(),
            read_at: Instant::now(),
        }
    }

    fn song() -> State {
        State::Found(
            "k".into(),
            parse_lrc("[00:01.00]one\n[00:02.00]two two\n[00:03.00]three\n[00:04.00]four\n[00:05.00]five\n"),
        )
    }

    #[test]
    fn current_line_in_the_middle_and_rows_fill_the_width() {
        let p = Palette::default();
        let mut v = View::new();
        let later = Instant::now() + Duration::from_secs(5); // animations finished
        let rows = v.draw(&song(), Some(&np(2500)), 30, 5, &p, 0, 0.0, later);
        let plain: Vec<String> = rows.iter().map(|r| strip(r).trim().to_string()).collect();
        assert_eq!(plain, ["", "one", "two two", "three", "four"]);
        for r in &rows {
            assert_eq!(
                strip(r).chars().count(),
                30,
                "every row fills the width: {r:?}"
            );
        }
        // The offset moves the lyrics: +1 s makes "three" current.
        let mut v2 = View::new();
        let ahead = v2.draw(&song(), Some(&np(2500)), 30, 5, &p, 1000, 0.0, later);
        assert_eq!(strip(&ahead[2]).trim(), "three");
    }

    #[test]
    fn karaoke_fills_from_the_left() {
        let t = Tones::new(&Palette::default());
        let start = karaoke("abcdefghij", &[], 0, Some(10_000), 0, 20, &t, 0.0, 1.0);
        let half = karaoke("abcdefghij", &[], 0, Some(10_000), 800, 20, &t, 0.0, 1.0);
        let done = karaoke("abcdefghij", &[], 0, Some(10_000), 9_000, 20, &t, 0.0, 1.0);
        assert!(!start.contains("\x1b[0;1;"), "nothing sung yet");
        assert!(
            half.contains("\x1b[0;1;") && half.contains("\x1b[0;38;2;"),
            "part sung, part not"
        );
        assert_eq!(strip(&done).trim(), "abcdefghij");
        let first_plain = done.find("\x1b[0;38;2;");
        assert!(first_plain.is_none(), "all sung: {done:?}");
        // Word timings: the second word is not lit before its time.
        let words = [(0, 0), (5_000, 6)];
        let w = karaoke(
            "hello world",
            &words,
            0,
            Some(9_000),
            4_000,
            20,
            &t,
            0.0,
            1.0,
        );
        let bold_chars: String = {
            let mut s = String::new();
            let mut bold = false;
            let mut esc = String::new();
            let mut in_esc = false;
            for c in w.chars() {
                if in_esc {
                    esc.push(c);
                    if c == 'm' {
                        in_esc = false;
                        bold = esc.starts_with("[0;1;");
                    }
                } else if c == '\x1b' {
                    in_esc = true;
                    esc.clear();
                } else if bold {
                    s.push(c);
                }
            }
            s
        };
        assert_eq!(bold_chars, "hello", "only the first word is sung at 4 s");
    }

    #[test]
    fn header_messages_dots_and_long_lines() {
        let p = Palette::default();
        let mut v = View::new();
        let now = Instant::now();
        let rows = v.draw(&song(), Some(&np(50_000)), 60, 12, &p, 0, 0.0, now);
        assert_eq!(rows.len(), 12);
        assert_eq!(strip(&rows[0]).trim(), "⏸  T  ·  A");
        assert!(strip(&rows[1]).contains("0:50") && strip(&rows[1]).contains("1:40"));
        let idle = v.draw(&State::Idle, None, 40, 3, &p, 0, 0.0, now);
        assert_eq!(strip(&idle[1]).trim(), "nothing playing");
        let intro = State::Found("i".into(), parse_lrc("[00:20.00]late start\n"));
        let mut v3 = View::new();
        let r = v3.draw(&intro, Some(&np(10_000)), 40, 3, &p, 0, 0.0, now);
        assert!(
            strip(&r[1]).contains('●') && strip(&r[1]).contains('○'),
            "intro dots half full: {:?}",
            strip(&r[1])
        );
        let t = Tones::new(&p);
        let long = karaoke(
            &"x".repeat(100),
            &[],
            0,
            Some(20_000),
            5_000,
            30,
            &t,
            0.0,
            1.0,
        );
        assert_eq!(strip(&long).chars().count(), 30);
        let plain = State::Found("p".into(), parse_lrc("a\nb\nc\nd\n"));
        let pr = View::new().draw(&plain, Some(&np(99_000)), 10, 3, &p, 0, 0.0, now);
        assert_eq!(strip(&pr[1]).trim(), "d");
    }

    #[test]
    fn labels() {
        let mut n = np(0);
        n.artist = String::new();
        n.title = "Queen - Bohemian Rhapsody (Official Video)".into();
        assert_eq!(track_label(&n), "⏸ Queen — Bohemian Rhapsody");
    }
}
