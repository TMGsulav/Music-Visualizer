//! Drawing lyrics in the terminal, in a "glass" style (after Apple Music / BetterLyrics):
//!
//! * the current line sits in the upper third, bold; each word lights up from a soft
//!   grey to white as it is sung (word timings from enhanced LRC, else spread over the
//!   line), the word being sung brightens with the music;
//! * the lines below fade out step by step (like a blur cascade), sung lines fade away;
//! * long lines wrap instead of being cut; the text scrolls smoothly to the next line
//!   (cubic-bezier easing) and the colours cross-fade;
//! * in kitty the lyrics can be drawn at double size (text sizing protocol, OSC 66);
//! * three dots fill up during the intro and instrumental breaks.
//!
//! [`View::draw`] returns rows of exactly the requested width; `app` places them.
//! With double size, the row under a big row is left to it (an empty string, or a
//! cursor move when the width is odd).

use std::fmt::Write as _;
use std::time::{Duration, Instant};

use crate::lyrics::{Lyrics, State};
use crate::player::{NowPlaying, Status};
use crate::theme::{lerp, Palette, Rgb};

/// Time the text takes to scroll to the next line.
const SCROLL: Duration = Duration::from_millis(700);
/// Time the colours take to cross-fade when the line changes.
const FADE: Duration = Duration::from_millis(450);
/// Time one word takes to light up.
const WORD_FADE_MS: f32 = 260.0;
/// Brightness of the not yet sung words of the current line.
const UNSUNG: f32 = 0.42;

/// How lyric rows are aligned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    /// Left, next to the cover.
    Left,
    /// Centred (lyrics only, or a narrow terminal).
    Centre,
}

/// One styled character: (char, colour, bold).
pub type Cell = (char, Rgb, bool);

fn blank(width: usize) -> String {
    " ".repeat(width)
}

/// Ease out (fast start, soft landing).
fn ease(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

/// CSS-style `cubic-bezier(x1, y1, x2, y2)` at time `t` (0..1).
pub fn bezier(x1: f32, y1: f32, x2: f32, y2: f32, t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    let curve = |a: f32, b: f32, s: f32| {
        let m = 1.0 - s;
        3.0 * m * m * s * a + 3.0 * m * s * s * b + s * s * s
    };
    // Solve x(s) = t by bisection (x is monotonic for 0 <= x1, x2 <= 1).
    let (mut lo, mut hi) = (0.0f32, 1.0f32);
    for _ in 0..24 {
        let mid = (lo + hi) / 2.0;
        if curve(x1, x2, mid) < t {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    curve(y1, y2, (lo + hi) / 2.0)
}

/// `m:ss`.
pub fn mmss(ms: u64) -> String {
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
#[derive(Debug, Clone, Copy)]
pub struct Tones {
    bg: Rgb,
    /// Near-white: sung words, titles.
    pub bright: Rgb,
    /// The (cover-tinted) accent.
    pub accent: Rgb,
}

impl Tones {
    /// Tones of a palette.
    pub fn new(p: &Palette) -> Self {
        Self {
            bg: p.background,
            bright: lerp(p.foreground, Rgb(255, 255, 255), 0.5),
            accent: p.primary,
        }
    }

    /// Text at "opacity" `o` (0 = background, 1 = bright).
    pub fn at(&self, o: f32) -> Rgb {
        lerp(self.bg, self.bright, o)
    }
}

/// Brightness of a line `d` lines after (+) or before (-) the current one.
fn opacity(d: i64) -> f32 {
    match d {
        0 => 1.0,
        1 => 0.34,
        2 => 0.25,
        3 => 0.19,
        4.. => 0.14,
        -1 => 0.16,
        -2 => 0.09,
        _ => 0.05,
    }
}

/// Greedy word wrap of `chars` into rows of at most `cap` chars: char ranges, without
/// the spaces at the breaks. Words longer than a row are split.
pub fn wrap(chars: &[char], cap: usize) -> Vec<(usize, usize)> {
    let cap = cap.max(1);
    let n = chars.len();
    let mut rows = Vec::new();
    let mut start = 0;
    loop {
        while start < n && chars[start] == ' ' {
            start += 1;
        }
        if start >= n {
            break;
        }
        let (row, next) = if n - start <= cap {
            ((start, n), n)
        } else {
            let limit = start + cap;
            match (start + 1..=limit).rev().find(|&i| chars[i] == ' ') {
                Some(b) => ((start, b), b + 1),
                None => ((start, limit), limit),
            }
        };
        let mut end = row.1;
        while end > row.0 && chars[end - 1] == ' ' {
            end -= 1;
        }
        rows.push((row.0, end));
        start = next;
    }
    if rows.is_empty() {
        rows.push((0, 0));
    }
    rows
}

/// A row of styled cells, `width` terminal cells wide, at `scale` 1 or 2.
pub fn row_string(cells: &[Cell], width: usize, align: Align, scale: usize) -> String {
    let scale = scale.max(1);
    let cap = width / scale;
    let mut cells = cells.to_vec();
    if cells.len() > cap {
        cells.truncate(cap.saturating_sub(1));
        let c = cells
            .last()
            .map_or((' ', Rgb(128, 128, 128), false), |c| ('…', c.1, c.2));
        cells.push(c);
    }
    let pad = match align {
        Align::Left => 0,
        Align::Centre => (cap - cells.len()) / 2,
    };
    let tail = cap - pad - cells.len();
    let text = |out: &mut String, s: &str| {
        if scale == 1 {
            out.push_str(s);
        } else if !s.is_empty() {
            let _ = write!(out, "\x1b]66;s={scale};{s}\x1b\\");
        }
    };
    let mut out = String::new();
    text(&mut out, &" ".repeat(pad));
    let mut i = 0;
    while i < cells.len() {
        let (color, bold) = (cells[i].1, cells[i].2);
        let mut run = String::new();
        while i < cells.len() && cells[i].1 == color && cells[i].2 == bold {
            run.push(cells[i].0);
            i += 1;
        }
        let _ = write!(
            out,
            "\x1b[0;{}38;2;{};{};{}m",
            if bold { "1;" } else { "" },
            color.0,
            color.1,
            color.2
        );
        text(&mut out, &run);
    }
    out.push_str("\x1b[0m");
    text(&mut out, &" ".repeat(tail));
    out.push_str(&" ".repeat(width - cap * scale));
    out
}

/// The row under a double-size row: left to the big text (the last column, when the
/// width is odd, is cleared).
pub fn under_row(width: usize, scale: usize) -> String {
    match width - (width / scale) * scale {
        0 => String::new(),
        n => format!("\x1b[{}C{}", width - n, " ".repeat(n)),
    }
}

/// What a block of the lyrics shows.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    /// Synced line `i` (or plain line `i`).
    Line(usize),
    /// Dots for the intro (before line 0) or for the empty line `i` (a break).
    Dots(Option<usize>),
}

/// The lyrics view; keeps the little state the animations need.
#[derive(Debug)]
pub struct View {
    /// Draw a title and progress row on top (when no cover card shows them).
    pub header: bool,
    /// Alignment of the lyric rows.
    pub align: Align,
    /// Text size: 1, or 2 (kitty text sizing; falls back to 1 when there is no room).
    pub scale: usize,
    key: String,
    shape: (usize, usize),
    active: usize,
    prev: Option<usize>,
    from: f32,
    to: f32,
    changed: Instant,
}

impl Default for View {
    fn default() -> Self {
        Self::new()
    }
}

impl View {
    /// A new view: header on, centred, normal size.
    pub fn new() -> Self {
        Self {
            header: true,
            align: Align::Centre,
            scale: 1,
            key: String::new(),
            shape: (0, 0),
            active: 0,
            prev: None,
            from: 0.0,
            to: 0.0,
            changed: Instant::now() - SCROLL,
        }
    }

    /// True while an animation is running.
    pub fn animating(&self) -> bool {
        self.changed.elapsed() < SCROLL
    }

    fn scroll_at(&self, now: Instant) -> f32 {
        let t = now.saturating_duration_since(self.changed).as_secs_f32() / SCROLL.as_secs_f32();
        self.from + (self.to - self.from) * bezier(0.45, 0.0, 0.15, 1.0, t)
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
        let t = Tones::new(palette);
        let mut out = Vec::with_capacity(rows);
        let pos = np.map_or(0, |n| (n.position_now() as i64 + offset_ms).max(0) as u64);
        if self.header && rows >= 8 {
            out.push(title_row(np, width, &t));
            out.push(progress_row(np, pos, width, &t, offset_ms));
            out.push(blank(width));
        }
        let body = rows - out.len();
        let scale = if self.scale >= 2 && width >= 24 && body >= 10 {
            2
        } else {
            1
        };
        let message = |m: &str, out: &mut Vec<String>| {
            for r in 0..body {
                out.push(if r == body / 2 {
                    row_string(&cells(m, t.at(0.45), false), width, Align::Centre, 1)
                } else {
                    blank(width)
                });
            }
        };
        match state {
            State::Idle => message("nothing playing", &mut out),
            State::Loading(_) => message("searching for lyrics…", &mut out),
            State::Missing(_, why) => message(why, &mut out),
            State::Found(_, l) if l.is_empty() => {
                let p = np
                    .filter(|n| n.length_ms > 0)
                    .map_or(0.0, |n| pos as f32 / n.length_ms as f32);
                for r in 0..body {
                    out.push(if r == body / 2 {
                        let mut c = dots(p, &t, 1.0);
                        c.extend(cells("     instrumental", t.at(0.4), false));
                        row_string(&c, width, Align::Centre, 1)
                    } else {
                        blank(width)
                    });
                }
            }
            State::Found(key, l) => {
                out.extend(self.flow(l, key, pos, np, width, body, scale, &t, level, now));
            }
        }
        out.truncate(rows);
        out
    }

    /// The scrolling lyrics.
    #[allow(clippy::too_many_arguments)]
    fn flow(
        &mut self,
        l: &Lyrics,
        key: &str,
        pos: u64,
        np: Option<&NowPlaying>,
        width: usize,
        body: usize,
        scale: usize,
        t: &Tones,
        level: f32,
        now: Instant,
    ) -> Vec<String> {
        let synced = !l.synced.is_empty();
        let cap = width / scale;
        // The blocks: intro dots, then one block per line.
        let first = l.synced.first().map_or(0, |f| f.0);
        let intro = synced && first > 2500;
        let mut blocks: Vec<(Kind, Vec<char>)> = Vec::new();
        if intro {
            blocks.push((Kind::Dots(None), Vec::new()));
        }
        let base = blocks.len();
        if synced {
            for (i, (_, text)) in l.synced.iter().enumerate() {
                let text = text.trim();
                if text.is_empty() || text == "♪" {
                    blocks.push((Kind::Dots(Some(i)), Vec::new()));
                } else {
                    blocks.push((Kind::Line(i), text.chars().collect()));
                }
            }
        } else {
            for (i, text) in l.plain.iter().enumerate() {
                if !text.trim().is_empty() {
                    blocks.push((Kind::Line(i), text.trim().chars().collect()));
                }
            }
        }
        if blocks.is_empty() {
            return vec![blank(width); body];
        }
        // Which block is current.
        let (active, current) = if synced {
            match l.line_at(pos) {
                Some(i) => (base + i, true),
                None => (0, intro),
            }
        } else {
            let frac = np
                .filter(|n| n.length_ms > 0)
                .map_or(0.0, |n| pos as f64 / n.length_ms as f64);
            (
                ((frac * blocks.len() as f64) as usize).min(blocks.len() - 1),
                true,
            )
        };
        let wrapped: Vec<Vec<(usize, usize)>> = blocks
            .iter()
            .map(|(k, chars)| match k {
                Kind::Dots(_) => vec![(0, 0)],
                Kind::Line(_) => wrap(chars, cap),
            })
            .collect();
        let gap = if body >= 10 { 1.0 } else { 0.0 };
        let mut tops = Vec::with_capacity(blocks.len());
        let mut y = 0.0f32;
        for w in &wrapped {
            tops.push(y);
            y += (w.len() * scale) as f32 + gap;
        }
        // Scroll and fade state.
        if key != self.key || self.shape != (width, scale) {
            self.key = key.to_string();
            self.shape = (width, scale);
            self.active = active;
            self.prev = None;
            self.from = tops[active];
            self.to = tops[active];
            self.changed = now - SCROLL;
        } else if active != self.active {
            self.from = self.scroll_at(now);
            self.to = tops[active];
            self.prev = Some(self.active);
            self.active = active;
            self.changed = now;
        }
        let scroll = self.scroll_at(now);
        let fade =
            ease(now.saturating_duration_since(self.changed).as_secs_f32() / FADE.as_secs_f32());
        let active_h = (wrapped[active].len() * scale) as f32;
        let anchor = if body < 12 {
            ((body as f32 - active_h) / 2.0).max(0.0).floor()
        } else {
            (body as f32 * 0.3).round()
        };
        let mut grid: Vec<Option<String>> = vec![None; body];
        for (k, (kind, chars)) in blocks.iter().enumerate() {
            let y0 = (tops[k] - scroll + anchor).round() as i64;
            let h = (wrapped[k].len() * scale) as i64;
            if y0 + h <= 0 || y0 >= body as i64 {
                continue;
            }
            let d = k as i64 - active as i64;
            let was = self.prev.map_or(d, |p| k as i64 - p as i64);
            let o_now = if d == 0 && !current {
                opacity(1)
            } else {
                opacity(d)
            };
            let o = opacity(was) + (o_now - opacity(was)) * fade;
            let lit = d == 0 && current;
            let line_cells: Vec<Cell> = match kind {
                Kind::Dots(at) if lit => {
                    let p = match at {
                        None => pos as f32 / first.max(1) as f32,
                        Some(i) => {
                            let s = l.synced[*i].0;
                            let e = l.synced.get(i + 1).map_or(s + 4000, |n| n.0);
                            pos.saturating_sub(s) as f32 / e.saturating_sub(s).max(1) as f32
                        }
                    };
                    dots(p, t, 1.0)
                }
                Kind::Dots(_) => dots(0.0, t, o),
                Kind::Line(i) if lit && synced => {
                    let unsung = opacity(was) + (UNSUNG - opacity(was)) * fade;
                    sing(l, *i, chars, pos, t, level, unsung)
                }
                Kind::Line(_) if lit => chars.iter().map(|&c| (c, t.at(0.9), true)).collect(),
                Kind::Line(_) => chars.iter().map(|&c| (c, t.at(o), false)).collect(),
            };
            for (r, &(a, b)) in wrapped[k].iter().enumerate() {
                let y = y0 + (r * scale) as i64;
                if y < 0 || y as usize + scale > body {
                    continue;
                }
                let part = if matches!(kind, Kind::Dots(_)) {
                    &line_cells[..]
                } else {
                    &line_cells[a.min(line_cells.len())..b.min(line_cells.len())]
                };
                grid[y as usize] = Some(row_string(part, width, self.align, scale));
                for under in 1..scale {
                    grid[y as usize + under] = Some(under_row(width, scale));
                }
            }
        }
        grid.into_iter()
            .map(|g| g.unwrap_or_else(|| blank(width)))
            .collect()
    }
}

/// Cells of one colour.
pub fn cells(s: &str, color: Rgb, bold: bool) -> Vec<Cell> {
    s.chars().map(|c| (c, color, bold)).collect()
}

/// The current line: each word lights up when it is sung; the word being sung now is
/// the brightest, lifted by the music.
fn sing(
    l: &Lyrics,
    i: usize,
    chars: &[char],
    pos: u64,
    t: &Tones,
    level: f32,
    unsung: f32,
) -> Vec<Cell> {
    let start = l.synced[i].0;
    let next = l.synced.get(i + 1).map(|n| n.0);
    // The line text is trimmed: word char indices are shifted by the leading spaces.
    let lead = l.synced[i]
        .1
        .chars()
        .take_while(|c| c.is_whitespace())
        .count();
    let words = word_times(
        chars,
        l.words.get(i).map_or(&[][..], Vec::as_slice),
        lead,
        start,
        next,
    );
    let hot = lerp(
        t.bright,
        Rgb(255, 255, 255),
        0.4 + 0.6 * level.clamp(0.0, 1.0),
    );
    let mut out: Vec<Cell> = chars.iter().map(|&c| (c, t.at(unsung), true)).collect();
    for &(wt, end, c0, c1) in &words {
        if pos < wt {
            continue;
        }
        let f = ((pos - wt) as f32 / WORD_FADE_MS.min((end - wt).max(1) as f32)).clamp(0.0, 1.0);
        let lit = lerp(t.at(unsung), t.bright, ease(f));
        let color = if pos < end {
            lerp(lit, hot, ease(f))
        } else {
            lit
        };
        // The space after a word goes with it (fewer colour changes).
        let c1 = if chars.get(c1) == Some(&' ') {
            c1 + 1
        } else {
            c1
        };
        for cell in out.iter_mut().take(c1).skip(c0) {
            cell.1 = color;
        }
    }
    out
}

/// Word timings of a line: (start ms, end ms, first char, end char). From the LRC word
/// tags when there are some; else the line's time is spread over its words by length
/// (not longer than singing would take: long gaps are breaks, not slow singing).
fn word_times(
    chars: &[char],
    tags: &[(u64, usize)],
    lead: usize,
    start: u64,
    next: Option<u64>,
) -> Vec<(u64, u64, usize, usize)> {
    let n = chars.len();
    if !tags.is_empty() {
        return tags
            .iter()
            .enumerate()
            .map(|(k, &(wt, ci))| {
                let c0 = ci.saturating_sub(lead).min(n);
                let c1 = tags
                    .get(k + 1)
                    .map_or(n, |w| w.1.saturating_sub(lead).min(n));
                let end = tags
                    .get(k + 1)
                    .map_or_else(|| next.unwrap_or(wt + 800).min(wt + 1500), |w| w.0);
                (wt, end.max(wt + 1), c0, c1)
            })
            .collect();
    }
    let natural = 600.0 + 95.0 * n as f32;
    let span = next.map_or(natural, |nx| nx.saturating_sub(start) as f32 * 0.92);
    let total = span.min(natural).max(1.0);
    let mut out = Vec::new();
    let mut c = 0;
    while c < n {
        while c < n && chars[c] == ' ' {
            c += 1;
        }
        let c0 = c;
        while c < n && chars[c] != ' ' {
            c += 1;
        }
        if c > c0 {
            let ts = start + (total * c0 as f32 / n as f32) as u64;
            let te = start + (total * c as f32 / n as f32) as u64;
            out.push((ts, te.max(ts + 1), c0, c));
        }
    }
    out
}

/// "●  ●  ●" filling up with `p` (0..1) and breathing softly, at brightness `o`.
fn dots(p: f32, t: &Tones, o: f32) -> Vec<Cell> {
    let breath = 0.5 + 0.5 * (epoch_secs() * 2.4).sin();
    let mut out = Vec::new();
    for k in 0..3 {
        let lit = (p * 3.0 - k as f32).clamp(0.0, 1.0) * o.min(1.0);
        let base = lerp(t.at(0.2 * o.max(0.4)), t.bright, lit);
        let c = lerp(base, t.accent, 0.3 * breath * lit);
        out.push((if lit > 0.0 { '●' } else { '•' }, c, false));
        if k < 2 {
            out.extend(cells("  ", c, false));
        }
    }
    out
}

/// Seconds on the wall clock (for animations that should not depend on a start time).
fn epoch_secs() -> f32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0.0, |d| (d.as_millis() % 1_000_000) as f32 / 1000.0)
}

fn title_row(np: Option<&NowPlaying>, width: usize, t: &Tones) -> String {
    let Some(np) = np else { return blank(width) };
    let (artist, title) = crate::lyrics::clean(&np.artist, &np.title);
    let mut c = Vec::new();
    if np.status != Status::Playing {
        c.extend(cells("⏸  ", t.at(0.5), false));
    }
    c.extend(cells(&title, t.bright, true));
    if !artist.is_empty() {
        c.extend(cells("  ·  ", t.at(0.25), false));
        c.extend(cells(&artist, t.at(0.55), false));
    }
    row_string(&c, width, Align::Centre, 1)
}

/// A thin progress bar `width` cells wide: the played part in the accent colour.
pub fn bar(frac: f32, width: usize, t: &Tones) -> Vec<Cell> {
    let filled = (frac.clamp(0.0, 1.0) * width as f32).round() as usize;
    let mut c = cells(&"━".repeat(filled), t.accent, false);
    c.extend(cells(&"─".repeat(width - filled), t.at(0.18), false));
    c
}

/// "1:23  ━━━━━━━━──────────  3:33".
fn progress_row(
    np: Option<&NowPlaying>,
    pos: u64,
    width: usize,
    t: &Tones,
    offset_ms: i64,
) -> String {
    let Some(np) = np.filter(|n| n.length_ms > 0) else {
        return blank(width);
    };
    let len = width.saturating_sub(16).min(46);
    if len < 6 {
        return blank(width);
    }
    let mut c = cells(
        &format!("{}  ", mmss(pos.min(np.length_ms))),
        t.at(0.45),
        false,
    );
    c.extend(bar(pos as f32 / np.length_ms as f32, len, t));
    c.extend(cells(
        &format!("  {}", mmss(np.length_ms)),
        t.at(0.45),
        false,
    ));
    if offset_ms != 0 {
        c.extend(cells(
            &format!("   {:+.2}s", offset_ms as f64 / 1000.0),
            t.at(0.3),
            false,
        ));
    }
    row_string(&c, width, Align::Centre, 1)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::lyrics::parse_lrc;

    /// Visible text: SGR dropped, OSC 66 text kept, cursor moves dropped.
    pub(crate) fn strip(s: &str) -> String {
        let mut out = String::new();
        let mut it = s.chars();
        while let Some(c) = it.next() {
            if c != '\x1b' {
                out.push(c);
                continue;
            }
            match it.next() {
                Some('[') => {
                    for c in it.by_ref() {
                        if c.is_ascii_alphabetic() {
                            break;
                        }
                    }
                }
                Some(']') | Some('_') => {
                    let mut body = String::new();
                    while let Some(c) = it.next() {
                        if c == '\x1b' {
                            it.next();
                            break;
                        }
                        body.push(c);
                    }
                    if let Some(text) = body.strip_prefix("66;s=2;") {
                        out.push_str(text);
                    }
                }
                _ => {}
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
            art_url: String::new(),
            read_at: Instant::now(),
        }
    }

    fn song() -> State {
        State::Found(
            "k".into(),
            parse_lrc(
                "[00:01.00]one\n[00:02.00]two two\n[00:03.00]three\n[00:04.00]four\n[00:05.00]five\n",
            ),
        )
    }

    fn later() -> Instant {
        Instant::now() + Duration::from_secs(5) // animations finished
    }

    #[test]
    fn eases_like_css() {
        assert!(bezier(0.45, 0.0, 0.15, 1.0, 0.0).abs() < 1e-3);
        assert!((bezier(0.45, 0.0, 0.15, 1.0, 1.0) - 1.0).abs() < 1e-3);
        let mid = bezier(0.45, 0.0, 0.15, 1.0, 0.5);
        assert!(mid > 0.5 && mid < 1.0, "{mid}");
        assert!(
            (bezier(0.0, 0.0, 1.0, 1.0, 0.3) - 0.3).abs() < 0.01,
            "linear"
        );
    }

    #[test]
    fn wraps_on_spaces() {
        let c: Vec<char> = "the quick brown fox".chars().collect();
        assert_eq!(wrap(&c, 10), vec![(0, 9), (10, 19)]);
        assert_eq!(wrap(&c, 40), vec![(0, 19)]);
        let long: Vec<char> = "abcdefghij".chars().collect();
        assert_eq!(wrap(&long, 4), vec![(0, 4), (4, 8), (8, 10)]);
        assert_eq!(wrap(&[], 4), vec![(0, 0)]);
    }

    #[test]
    fn current_line_in_the_upper_part_and_rows_fill_the_width() {
        let p = Palette::default();
        let mut v = View::new();
        v.header = false;
        let rows = v.draw(&song(), Some(&np(2500)), 30, 9, &p, 0, 0.0, later());
        let plain: Vec<String> = rows.iter().map(|r| strip(r).trim().to_string()).collect();
        assert_eq!(
            plain,
            ["", "", "", "one", "two two", "three", "four", "five", ""]
        );
        for r in &rows {
            assert_eq!(
                strip(r).chars().count(),
                30,
                "every row fills the width: {r:?}"
            );
        }
        // The offset moves the lyrics: +1 s makes "three" current.
        let mut v2 = View::new();
        v2.header = false;
        let ahead = v2.draw(&song(), Some(&np(2500)), 30, 9, &p, 1000, 0.0, later());
        assert_eq!(strip(&ahead[4]).trim(), "three");
        assert_eq!(strip(&ahead[3]).trim(), "two two");
        // Tall area: the current line sits in the upper third, lines spaced.
        let mut v3 = View::new();
        v3.header = false;
        let tall = v3.draw(&song(), Some(&np(2500)), 30, 20, &p, 0, 0.0, later());
        assert_eq!(strip(&tall[6]).trim(), "two two");
        assert_eq!(strip(&tall[4]).trim(), "one");
        assert_eq!(strip(&tall[8]).trim(), "three");
    }

    #[test]
    fn words_light_up_one_after_another() {
        let p = Palette::default();
        let t = Tones::new(&p);
        let l = parse_lrc("[00:00.00]<00:00.00>hello <00:05.00>world\n[00:09.00]next\n");
        let chars: Vec<char> = "hello world".chars().collect();
        let c = sing(&l, 0, &chars, 4000, &t, 0.0, UNSUNG);
        assert_ne!(c[0].1, t.at(UNSUNG), "first word being sung");
        assert_eq!(c[6].1, t.at(UNSUNG), "second word not yet");
        let c = sing(&l, 0, &chars, 9500, &t, 0.0, UNSUNG);
        assert_eq!(c[6].1, t.bright);
        // Without word tags the words are spread over the line.
        let l = parse_lrc("[00:00.00]aaaa bbbb\n[00:10.00]x\n");
        let chars: Vec<char> = "aaaa bbbb".chars().collect();
        let early = sing(&l, 0, &chars, 300, &t, 0.0, UNSUNG);
        assert_ne!(early[0].1, t.at(UNSUNG));
        assert_eq!(early[5].1, t.at(UNSUNG));
        assert!(early.iter().all(|c| c.2), "the current line is bold");
    }

    #[test]
    fn long_lines_wrap_and_lines_fade_with_distance() {
        let p = Palette::default();
        let l = State::Found(
            "w".into(),
            parse_lrc(
                "[00:01.00]a fairly long line that wraps\n[00:30.00]b\n[00:40.00]c\n[00:50.00]d\n",
            ),
        );
        let mut v = View::new();
        v.header = false;
        let rows = v.draw(&l, Some(&np(1500)), 16, 12, &p, 0, 0.0, later());
        let text: Vec<String> = rows.iter().map(|r| strip(r).trim().to_string()).collect();
        assert!(text.contains(&"a fairly long".to_string()), "{text:?}");
        assert!(text.contains(&"line that wraps".to_string()), "{text:?}");
        let t = Tones::new(&p);
        let row_of = |s: &str| rows.iter().find(|r| strip(r).trim() == s).unwrap().clone();
        let col = |c: Rgb| format!("38;2;{};{};{}m", c.0, c.1, c.2);
        assert!(row_of("b").contains(&col(t.at(opacity(1)))));
        assert!(row_of("c").contains(&col(t.at(opacity(2)))));
    }

    #[test]
    fn double_size_uses_text_sizing() {
        let p = Palette::default();
        let mut v = View::new();
        v.header = false;
        v.scale = 2;
        let rows = v.draw(&song(), Some(&np(2950)), 41, 20, &p, 0, 0.0, later());
        let big = rows
            .iter()
            .position(|r| strip(r).trim() == "two two")
            .unwrap();
        assert!(
            rows[big].contains("\x1b]66;s=2;two two\x1b\\"),
            "{:?}",
            rows[big]
        );
        assert_eq!(
            rows[big + 1],
            "\x1b[40C ",
            "row under it left to the big text"
        );
        assert_eq!(strip(&rows[big]).chars().count(), 21, "20 big cells + 1");
        // Too narrow: normal size.
        let mut v2 = View::new();
        v2.scale = 2;
        let small = v2.draw(&song(), Some(&np(2500)), 20, 20, &p, 0, 0.0, later());
        assert!(small.iter().all(|r| !r.contains("\x1b]66")));
    }

    #[test]
    fn header_messages_and_dots() {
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
        v3.header = false;
        let r = v3.draw(&intro, Some(&np(10_000)), 40, 5, &p, 0, 0.0, later());
        let s: String = r.iter().map(|x| strip(x)).collect();
        assert!(
            s.contains('●') && s.contains('•'),
            "intro dots half full: {s:?}"
        );
        let plain = State::Found("p".into(), parse_lrc("a\nb\nc\nd\n"));
        let mut v4 = View::new();
        v4.header = false;
        let pr = v4.draw(&plain, Some(&np(99_000)), 10, 3, &p, 0, 0.0, later());
        assert!(pr.iter().any(|r| strip(r).trim() == "d"));
    }

    #[test]
    fn labels() {
        let mut n = np(0);
        n.artist = String::new();
        n.title = "Queen - Bohemian Rhapsody (Official Video)".into();
        assert_eq!(track_label(&n), "⏸ Queen — Bohemian Rhapsody");
    }
}
