//! ANSI true-colour terminal renderer for all visualization modes.
//!
//! Rendering is a pure function from a [`RenderFrame`] to a string, so it is
//! unit-testable and independent of the terminal setup in `app`. Empty cells
//! are plain spaces with no background colour, so the visualizer is see-through
//! in a transparent terminal (the desktop visualizer).

use std::fmt::Write as _;

use crate::render::{Mode, RenderFrame};
use crate::theme::{lerp, Palette, Rgb};

/// Eighth-height block characters, empty to full.
const BLOCKS: [char; 9] = [' ', '▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];

/// Resample `values` to `n` points with linear interpolation.
pub fn resample(values: &[f32], n: usize) -> Vec<f32> {
    if n == 0 {
        return Vec::new();
    }
    match values.len() {
        0 => vec![0.0; n],
        1 => vec![values[0]; n],
        len => (0..n)
            .map(|i| {
                let pos = if n == 1 {
                    0.0
                } else {
                    i as f32 * (len - 1) as f32 / (n - 1) as f32
                };
                let lo = pos.floor() as usize;
                let hi = (lo + 1).min(len - 1);
                let t = pos - lo as f32;
                values[lo] * (1.0 - t) + values[hi] * t
            })
            .collect(),
    }
}

/// A grid of optional coloured characters.
struct Canvas {
    w: usize,
    h: usize,
    cells: Vec<Option<(char, Rgb)>>,
}

impl Canvas {
    fn new(w: usize, h: usize) -> Self {
        Self {
            w,
            h,
            cells: vec![None; w * h],
        }
    }

    fn set(&mut self, x: usize, y: usize, ch: char, color: Rgb) {
        if x < self.w && y < self.h {
            self.cells[y * self.w + x] = Some((ch, color));
        }
    }

    fn get(&self, x: usize, y: usize) -> Option<(char, Rgb)> {
        self.cells.get(y * self.w + x).copied().flatten()
    }

    /// Each row as an ANSI string of exactly `w` cells.
    fn rows_ansi(&self) -> Vec<String> {
        (0..self.h)
            .map(|y| {
                let mut out = String::new();
                let mut current: Option<Rgb> = None;
                for x in 0..self.w {
                    match self.get(x, y) {
                        Some((ch, color)) => {
                            if current != Some(color) {
                                let _ =
                                    write!(out, "\x1b[38;2;{};{};{}m", color.0, color.1, color.2);
                                current = Some(color);
                            }
                            out.push(ch);
                        }
                        None => out.push(' '),
                    }
                }
                out.push_str("\x1b[0m");
                out
            })
            .collect()
    }

    fn write_ansi(&self, out: &mut String, last_newline: bool) {
        for y in 0..self.h {
            let mut current: Option<Rgb> = None;
            for x in 0..self.w {
                match self.get(x, y) {
                    Some((ch, color)) => {
                        if current != Some(color) {
                            let _ = write!(out, "\x1b[38;2;{};{};{}m", color.0, color.1, color.2);
                            current = Some(color);
                        }
                        out.push(ch);
                    }
                    None => out.push(' '),
                }
            }
            out.push_str("\x1b[0m");
            if y + 1 < self.h || last_newline {
                out.push_str("\r\n");
            }
        }
    }
}

/// Braille dot canvas: every cell holds 2 x 4 dots, for smooth lines.
struct Braille {
    w: usize,
    h: usize,
    bits: Vec<u8>,
    color: Vec<Option<Rgb>>,
}

impl Braille {
    fn new(cells_w: usize, cells_h: usize) -> Self {
        Self {
            w: cells_w,
            h: cells_h,
            bits: vec![0; cells_w * cells_h],
            color: vec![None; cells_w * cells_h],
        }
    }

    /// Set dot (x, y) in dot coordinates (2 per cell across, 4 down).
    fn dot(&mut self, x: usize, y: usize, c: Rgb) {
        let (cx, cy) = (x / 2, y / 4);
        if cx >= self.w || cy >= self.h {
            return;
        }
        const MAP: [[u8; 4]; 2] = [[0x01, 0x02, 0x04, 0x40], [0x08, 0x10, 0x20, 0x80]];
        let i = cy * self.w + cx;
        self.bits[i] |= MAP[x % 2][y % 4];
        self.color[i] = Some(c);
    }

    fn line(&mut self, (x0, y0): (i64, i64), (x1, y1): (i64, i64), c: Rgb) {
        let steps = (x1 - x0).abs().max((y1 - y0).abs()).max(1);
        for s in 0..=steps {
            let x = x0 + (x1 - x0) * s / steps;
            let y = y0 + (y1 - y0) * s / steps;
            if x >= 0 && y >= 0 {
                self.dot(x as usize, y as usize, c);
            }
        }
    }

    fn blit(&self, canvas: &mut Canvas) {
        for y in 0..self.h {
            for x in 0..self.w {
                let i = y * self.w + x;
                if self.bits[i] != 0 {
                    if let (Some(ch), Some(c)) = (
                        char::from_u32(0x2800 + u32::from(self.bits[i])),
                        self.color[i],
                    ) {
                        canvas.set(x, y, ch, c);
                    }
                }
            }
        }
    }
}

/// Three-stop gradient: deep accent at the bottom, crimson in the middle, silver tips.
fn gradient(p: &Palette, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    if t < 0.55 {
        lerp(p.accent, p.primary, t / 0.55)
    } else {
        lerp(p.primary, p.foreground, (t - 0.55) / 0.45)
    }
}

fn dim(c: Rgb, k: f32) -> Rgb {
    lerp(Rgb(0, 0, 0), c, k)
}

fn draw(frame: &RenderFrame, width: usize, rows: usize, palette: &Palette) -> Canvas {
    let mut canvas = Canvas::new(width, rows);
    match frame.mode {
        Mode::SpectrumBars => draw_bars(&mut canvas, &frame.values, &frame.caps, palette),
        Mode::SpectrumMirror => draw_mirror(&mut canvas, &frame.values, &frame.caps, palette),
        Mode::Waveform => draw_wave(&mut canvas, &frame.values, palette),
        Mode::CircularSpectrum => draw_circle(&mut canvas, &frame.values, palette),
        Mode::MinimalPulse => draw_pulse(&mut canvas, frame.level, palette),
    }
    canvas
}

/// The visualization as `height` rows of exactly `width` cells (for placing it
/// anywhere on screen, e.g. next to the lyrics).
pub fn render_lines(
    frame: &RenderFrame,
    width: usize,
    height: usize,
    palette: &Palette,
) -> Vec<String> {
    draw(frame, width.max(1), height.max(1), palette).rows_ansi()
}

/// Render a full screen (`width` x `height` cells) starting from the top-left
/// corner. The last row is the status line; with an empty `status` the
/// visualization uses every row.
pub fn render(
    frame: &RenderFrame,
    width: usize,
    height: usize,
    palette: &Palette,
    status: &str,
) -> String {
    let width = width.max(1);
    let with_status = !status.is_empty();
    let rows = if with_status {
        height.saturating_sub(1).max(1)
    } else {
        height.max(1)
    };
    let canvas = draw(frame, width, rows, palette);
    let mut out = String::with_capacity(width * height * 8 + 32);
    out.push_str("\x1b[H");
    canvas.write_ansi(&mut out, with_status);
    if with_status {
        let fg = palette.foreground;
        let line: String = status.chars().take(width).collect();
        let _ = write!(
            out,
            "\x1b[38;2;{};{};{}m{line:<width$}\x1b[0m",
            fg.0, fg.1, fg.2
        );
    }
    out
}

/// Bar layout: (number of bars, bar width, gap, left margin).
fn layout(width: usize) -> (usize, usize, usize, usize) {
    let (bw, gap) = if width >= 120 { (2, 1) } else { (1, 1) };
    let n = ((width + gap) / (bw + gap)).max(1);
    let used = n * (bw + gap) - gap;
    (n, bw, gap, width.saturating_sub(used) / 2)
}

fn draw_bars(c: &mut Canvas, values: &[f32], caps: &[f32], p: &Palette) {
    let (n, bw, gap, left) = layout(c.w);
    let h = c.h;
    let vals = resample(values, n);
    let caps = if caps.is_empty() {
        Vec::new()
    } else {
        resample(caps, n)
    };
    for (i, v) in vals.iter().enumerate() {
        let x0 = left + i * (bw + gap);
        let eighths = (v.clamp(0.0, 1.0) * (h * 8) as f32).round() as usize;
        for r in 0..h {
            let fill = eighths.saturating_sub(r * 8).min(8);
            if fill == 0 {
                break;
            }
            let t = if h > 1 {
                r as f32 / (h - 1) as f32
            } else {
                1.0
            };
            for dx in 0..bw {
                c.set(x0 + dx, h - 1 - r, BLOCKS[fill], gradient(p, t));
            }
        }
        // Peak cap: a thin line that hangs above the bar for a moment.
        if let Some(cap) = caps.get(i) {
            let cap_row = (cap.clamp(0.0, 1.0) * h as f32) as usize;
            if *cap > 0.02 && cap_row < h && cap_row * 8 >= eighths {
                for dx in 0..bw {
                    c.set(x0 + dx, h - 1 - cap_row, '▁', p.foreground);
                }
            }
        }
    }
}

fn draw_mirror(c: &mut Canvas, values: &[f32], caps: &[f32], p: &Palette) {
    let (n, bw, gap, left) = layout(c.w);
    let half = (c.h / 2).max(1);
    let up = c.h - half; // rows above (and including) the middle line
    let vals = resample(values, n);
    let caps = if caps.is_empty() {
        Vec::new()
    } else {
        resample(caps, n)
    };
    for (i, v) in vals.iter().enumerate() {
        let x0 = left + i * (bw + gap);
        let eighths = (v.clamp(0.0, 1.0) * (up * 8) as f32).round() as usize;
        for r in 0..up {
            let fill = eighths.saturating_sub(r * 8).min(8);
            if fill == 0 {
                break;
            }
            let t = if up > 1 {
                r as f32 / (up - 1) as f32
            } else {
                1.0
            };
            for dx in 0..bw {
                c.set(x0 + dx, up - 1 - r, BLOCKS[fill], gradient(p, t));
            }
        }
        // Reflection below the middle: whole cells (or a half cell), fading out.
        let down = (v.clamp(0.0, 1.0) * (half * 2) as f32 * 0.6).round() as usize;
        for r in 0..half {
            let fill = down.saturating_sub(r * 2).min(2);
            if fill == 0 {
                break;
            }
            let fade = 0.55 * (1.0 - r as f32 / half as f32);
            let t = if half > 1 {
                r as f32 / (half - 1) as f32
            } else {
                1.0
            };
            for dx in 0..bw {
                c.set(
                    x0 + dx,
                    up + r,
                    if fill == 2 { '█' } else { '▀' },
                    dim(gradient(p, t), fade),
                );
            }
        }
        if let Some(cap) = caps.get(i) {
            let cap_row = (cap.clamp(0.0, 1.0) * up as f32) as usize;
            if *cap > 0.02 && cap_row < up && cap_row * 8 >= eighths {
                for dx in 0..bw {
                    c.set(x0 + dx, up - 1 - cap_row, '▁', p.foreground);
                }
            }
        }
    }
}

fn draw_wave(c: &mut Canvas, values: &[f32], p: &Palette) {
    let (w, h) = (c.w, c.h);
    let (dw, dh) = (w * 2, h * 4);
    let mut b = Braille::new(w, h);
    let mid = (dh / 2) as i64;
    for x in (0..dw).step_by(4) {
        b.dot(x, mid as usize, dim(p.accent, 0.8));
    }
    let pts = resample(values, dw);
    // Light smoothing so the line flows instead of jittering.
    let smooth: Vec<f32> = (0..pts.len())
        .map(|i| {
            let a = pts[i.saturating_sub(1)];
            let z = pts[(i + 1).min(pts.len() - 1)];
            (a + 2.0 * pts[i] + z) / 4.0
        })
        .collect();
    let row = |v: f32| ((1.0 - v.clamp(0.0, 1.0)) * (dh - 1) as f32).round() as i64;
    let mut prev: Option<(i64, i64)> = None;
    for (x, v) in smooth.iter().enumerate() {
        let y = row(*v);
        let t = ((v - 0.5).abs() * 2.0).clamp(0.0, 1.0);
        let color = gradient(p, 0.35 + 0.65 * t);
        let here = (x as i64, y);
        match prev {
            Some(pr) => b.line(pr, here, color),
            None => b.dot(x, y as usize, color),
        }
        prev = Some(here);
    }
    b.blit(c);
}

/// Geometry for radial modes; terminal cells are about twice as tall as wide,
/// so horizontal distances are halved.
struct Radial {
    cx: f32,
    cy: f32,
    rmax: f32,
}

impl Radial {
    fn new(c: &Canvas) -> Self {
        let cx = (c.w as f32 - 1.0) / 2.0;
        let cy = (c.h as f32 - 1.0) / 2.0;
        let rmax = (c.w as f32 / 4.0).min(c.h as f32 / 2.0).max(1.0) - 0.5;
        Self { cx, cy, rmax }
    }

    /// Distance and normalized angle (0 at the top, clockwise) of a cell.
    fn polar(&self, x: usize, y: usize) -> (f32, f32) {
        let dx = (x as f32 - self.cx) / 2.0;
        let dy = y as f32 - self.cy;
        let angle = dx.atan2(-dy) / std::f32::consts::TAU;
        ((dx * dx + dy * dy).sqrt(), angle.rem_euclid(1.0))
    }
}

fn draw_circle(c: &mut Canvas, values: &[f32], p: &Palette) {
    let g = Radial::new(c);
    let r0 = g.rmax * 0.45;
    let n = values.len().max(1);
    for y in 0..c.h {
        for x in 0..c.w {
            let (dist, a) = g.polar(x, y);
            // Mirror left/right so bass sits at the top and the shape is symmetric.
            let t = if a <= 0.5 { a * 2.0 } else { (1.0 - a) * 2.0 };
            let pos = t * (n - 1) as f32;
            let lo = pos.floor() as usize;
            let hi = (lo + 1).min(n - 1);
            let f = pos - lo as f32;
            let v = values.get(lo).copied().unwrap_or(0.0) * (1.0 - f)
                + values.get(hi).copied().unwrap_or(0.0) * f;
            let limit = r0 + v.clamp(0.0, 1.0) * (g.rmax - r0);
            if dist >= r0 && dist <= limit {
                let k = (dist - r0) / (g.rmax - r0).max(0.1);
                c.set(x, y, '█', gradient(p, k));
            } else if (dist - r0).abs() < 0.5 {
                c.set(x, y, '·', p.accent);
            }
        }
    }
}

fn draw_pulse(c: &mut Canvas, level: f32, p: &Palette) {
    let g = Radial::new(c);
    let level = level.clamp(0.0, 1.0);
    let radius = g.rmax * (0.2 + 0.8 * level);
    for y in 0..c.h {
        for x in 0..c.w {
            let (dist, _) = g.polar(x, y);
            if dist <= radius {
                c.set(x, y, '█', lerp(p.accent, p.primary, level));
            } else if (dist - g.rmax).abs() < 0.5 {
                c.set(x, y, '·', p.foreground);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(mode: Mode, values: Vec<f32>, level: f32) -> RenderFrame {
        RenderFrame {
            mode,
            values,
            caps: Vec::new(),
            level,
        }
    }

    fn visible(s: &str) -> String {
        // Strip ANSI escape sequences.
        let mut out = String::new();
        let mut chars = s.chars();
        while let Some(ch) = chars.next() {
            if ch == '\x1b' {
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                out.push(ch);
            }
        }
        out
    }

    #[test]
    fn resamples() {
        assert_eq!(resample(&[0.0, 1.0], 3), vec![0.0, 0.5, 1.0]);
        assert_eq!(resample(&[], 2), vec![0.0, 0.0]);
        assert_eq!(resample(&[0.3], 2), vec![0.3, 0.3]);
        assert!(resample(&[1.0], 0).is_empty());
    }

    #[test]
    fn bars_have_expected_heights() {
        let out = render(
            &frame(Mode::SpectrumBars, vec![0.0, 1.0], 0.0),
            3,
            5,
            &Palette::default(),
            "s",
        );
        let text = visible(&out);
        let lines: Vec<&str> = text.split("\r\n").collect();
        assert_eq!(lines.len(), 5);
        // Bar 0 (column 0) is empty, bar 1 (column 2) is full height.
        for line in &lines[..4] {
            assert_eq!(line.chars().next(), Some(' '));
            assert_eq!(line.chars().nth(2), Some('█'));
        }
        assert!(lines[4].starts_with('s'));
    }

    #[test]
    fn caps_float_above_bars() {
        let f = RenderFrame {
            mode: Mode::SpectrumBars,
            values: vec![0.25],
            caps: vec![0.75],
            level: 0.0,
        };
        let text = visible(&render(&f, 1, 9, &Palette::default(), ""));
        let lines: Vec<&str> = text.split("\r\n").collect();
        assert_eq!(lines.len(), 9, "no status line: every row is used");
        assert!(lines[2].contains('▁'), "cap missing: {lines:?}");
        assert!(lines[8].contains('█'));
    }

    #[test]
    fn every_mode_renders_exact_grid() {
        let p = Palette::default();
        for mode in [
            Mode::SpectrumBars,
            Mode::SpectrumMirror,
            Mode::Waveform,
            Mode::CircularSpectrum,
            Mode::MinimalPulse,
        ] {
            let out = render(
                &frame(mode, vec![0.2, 0.9, 0.5, 0.7], 0.6),
                40,
                12,
                &p,
                "status",
            );
            let text = visible(&out);
            let lines: Vec<&str> = text.split("\r\n").collect();
            assert_eq!(lines.len(), 12, "{mode}");
            assert!(lines.iter().all(|l| l.chars().count() == 40), "{mode}");
            assert!(
                text.chars()
                    .any(|c| c == '█' || ('\u{2801}'..='\u{28ff}').contains(&c)),
                "{mode} drew nothing"
            );
        }
    }

    #[test]
    fn mirror_reflects_below_the_middle() {
        let text = visible(&render(
            &frame(Mode::SpectrumMirror, vec![1.0; 4], 0.0),
            8,
            10,
            &Palette::default(),
            "",
        ));
        let lines: Vec<&str> = text.split("\r\n").collect();
        assert!(lines[0].contains('█') && lines[4].contains('█'));
        assert!(lines[5].contains('█') || lines[5].contains('▀'));
        assert!(
            !lines[9].contains('█'),
            "reflection should fade before the bottom"
        );
    }

    #[test]
    fn silent_waveform_is_flat_and_pulse_grows() {
        let p = Palette::default();
        let flat = visible(&render(
            &frame(Mode::Waveform, vec![0.5; 8], 0.0),
            20,
            9,
            &p,
            "",
        ));
        let lines: Vec<&str> = flat.split("\r\n").collect();
        let braille = |l: &str| l.chars().any(|c| ('\u{2801}'..='\u{28ff}').contains(&c));
        let rows: Vec<usize> = (0..lines.len()).filter(|i| braille(lines[*i])).collect();
        assert_eq!(rows.len(), 1, "flat line expected on one row: {rows:?}");

        let count = |level| {
            visible(&render(
                &frame(Mode::MinimalPulse, vec![], level),
                40,
                20,
                &p,
                "",
            ))
            .matches('█')
            .count()
        };
        assert!(count(0.9) > count(0.1));
    }

    #[test]
    fn uses_palette_colours() {
        let p = Palette::default();
        let out = render(&frame(Mode::SpectrumBars, vec![1.0], 1.0), 2, 9, &p, "");
        // A full bar runs from the deep accent at the bottom to silver at the top.
        assert!(out.contains("\x1b[38;2;200;210;220m"), "silver tip missing");
        assert!(
            out.contains("\x1b[38;2;139;10;32m"),
            "deep crimson base missing"
        );
    }
}
