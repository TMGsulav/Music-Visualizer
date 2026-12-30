//! Shader-style scenes for the terminal, after the example shaders of
//! [bradleybauer/music_visualizer](https://github.com/bradleybauer/music_visualizer)
//! (GPL-3.0): `retrowave`, `star`, `spectrogram`, a phase scope, `fftPlane`, plus wavy
//! ripples and fading spectrum lines.
//!
//! The scenes are drawn on the CPU at "pixel" resolution: half blocks (two square-ish
//! pixels per cell, true colour) or braille dots (2 x 4 per cell). Colours come from the
//! palette, so they follow the cover like the bars do. Empty cells stay spaces with no
//! background, so a transparent terminal shows through.
//!
//! [`Scene`] keeps what the effects need between frames: trails, history, gain.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::time::Instant;

use crate::render::{Mode, RenderFrame};
use crate::term::{gradient, render_lines, resample};
use crate::theme::{lerp, Palette, Rgb};

fn smoothstep(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Sample `v` (0..1 positions) with linear interpolation.
fn sample(v: &[f32], x: f32) -> f32 {
    if v.is_empty() {
        return 0.0;
    }
    let pos = x.clamp(0.0, 1.0) * (v.len() - 1) as f32;
    let lo = pos.floor() as usize;
    let hi = (lo + 1).min(v.len() - 1);
    v[lo] + (v[hi] - v[lo]) * (pos - lo as f32)
}

fn scale(c: Rgb, a: f32) -> Rgb {
    lerp(Rgb(0, 0, 0), c, a)
}

fn sgr(out: &mut String, fg: Option<Rgb>, bg: Option<Rgb>) {
    out.push_str("\x1b[0");
    if let Some(c) = fg {
        let _ = write!(out, ";38;2;{};{};{}", c.0, c.1, c.2);
    }
    if let Some(c) = bg {
        let _ = write!(out, ";48;2;{};{};{}", c.0, c.1, c.2);
    }
    out.push('m');
}

/// Half-block pixels: `w` x `2h` (colour, brightness 0..1) -> `h` rows of `w` cells.
fn pixel_rows(px: &[(Rgb, f32)], w: usize, h: usize) -> Vec<String> {
    const ON: f32 = 0.05;
    (0..h)
        .map(|r| {
            let mut out = String::new();
            let mut cur: (Option<Rgb>, Option<Rgb>) = (None, None);
            let mut plain = true;
            for c in 0..w {
                let (tc, ta) = px[2 * r * w + c];
                let (bc, ba) = px[(2 * r + 1) * w + c];
                let (ch, want) = match (ta > ON, ba > ON) {
                    (true, true) => ('▀', (Some(scale(tc, ta)), Some(scale(bc, ba)))),
                    (true, false) => ('▀', (Some(scale(tc, ta)), None)),
                    (false, true) => ('▄', (Some(scale(bc, ba)), None)),
                    (false, false) => (' ', (None, None)),
                };
                if want != cur || (ch == ' ' && !plain) {
                    if want == (None, None) {
                        out.push_str("\x1b[0m");
                        plain = true;
                    } else {
                        sgr(&mut out, want.0, want.1);
                        plain = false;
                    }
                    cur = want;
                }
                out.push(ch);
            }
            out.push_str("\x1b[0m");
            out
        })
        .collect()
}

/// Braille dots: `2w` x `4h` brightness values -> `h` rows of `w` cells; a cell takes the
/// colour of its brightest dot.
fn dot_rows(v: &[f32], w: usize, h: usize, color: &dyn Fn(f32) -> Rgb) -> Vec<String> {
    const ON: f32 = 0.08;
    const BIT: [[u32; 4]; 2] = [[0x01, 0x02, 0x04, 0x40], [0x08, 0x10, 0x20, 0x80]];
    let dw = 2 * w;
    (0..h)
        .map(|r| {
            let mut out = String::new();
            let mut cur: Option<Rgb> = None;
            for c in 0..w {
                let (mut bits, mut top) = (0u32, 0f32);
                for (dx, col) in BIT.iter().enumerate() {
                    for (dy, bit) in col.iter().enumerate() {
                        let a = v[(4 * r + dy) * dw + 2 * c + dx];
                        if a > ON {
                            bits |= bit;
                            top = top.max(a);
                        }
                    }
                }
                if bits == 0 {
                    if cur.is_some() {
                        out.push_str("\x1b[0m");
                        cur = None;
                    }
                    out.push(' ');
                    continue;
                }
                let col = color(top.min(1.0));
                if cur != Some(col) {
                    let _ = write!(out, "\x1b[38;2;{};{};{}m", col.0, col.1, col.2);
                    cur = Some(col);
                }
                out.push(char::from_u32(0x2800 + bits).unwrap_or(' '));
            }
            out.push_str("\x1b[0m");
            out
        })
        .collect()
}

/// The waveform, smoothed (a moving average over `k` points) and started at a rising
/// zero crossing like an oscilloscope's trigger, so it stands still instead of jittering.
/// Returns about half of the points.
fn steady_wave(wave: &[f32], k: usize) -> Vec<f32> {
    if wave.len() < 8 {
        return wave.to_vec();
    }
    let k = k.max(1);
    let smooth: Vec<f32> = (0..wave.len())
        .map(|i| {
            let lo = i.saturating_sub(k / 2);
            let hi = (i + k / 2 + 1).min(wave.len());
            wave[lo..hi].iter().sum::<f32>() / (hi - lo) as f32
        })
        .collect();
    let half = smooth.len() / 2;
    let start = (1..half)
        .find(|&i| smooth[i - 1] < 0.0 && smooth[i] >= 0.0)
        .unwrap_or(0);
    smooth[start..start + half].to_vec()
}

/// A brightness grid with lines drawn into it (dots or pixels).
struct Grid {
    w: usize,
    h: usize,
    v: Vec<f32>,
}

impl Grid {
    fn new(w: usize, h: usize) -> Self {
        Self {
            w,
            h,
            v: vec![0.0; w * h],
        }
    }

    fn fade(&mut self, k: f32) {
        for x in &mut self.v {
            *x *= k;
        }
    }

    fn put(&mut self, x: f32, y: f32, a: f32) {
        if x < 0.0 || y < 0.0 {
            return;
        }
        let (x, y) = (x as usize, y as usize);
        if x < self.w && y < self.h {
            let i = y * self.w + x;
            self.v[i] = self.v[i].max(a);
        }
    }

    fn line(&mut self, (x0, y0): (f32, f32), (x1, y1): (f32, f32), a: f32) {
        let n = (x1 - x0).abs().max((y1 - y0).abs()).ceil().max(1.0) as usize;
        for s in 0..=n {
            let t = s as f32 / n as f32;
            self.put(x0 + (x1 - x0) * t, y0 + (y1 - y0) * t, a);
        }
    }
}

/// State of the scenes between frames.
#[derive(Debug)]
pub struct Scene {
    key: (Mode, usize, usize),
    buf: Vec<f32>,
    history: VecDeque<Vec<f32>>,
    gain: f32,
    start: Instant,
    frames: u64,
}

impl Default for Scene {
    fn default() -> Self {
        Self::new()
    }
}

impl Scene {
    /// A fresh scene.
    pub fn new() -> Self {
        Self {
            key: (Mode::SpectrumBars, 0, 0),
            buf: Vec::new(),
            history: VecDeque::new(),
            gain: 1.0,
            start: Instant::now(),
            frames: 0,
        }
    }

    /// Draw `frame` as `h` rows of `w` cells.
    pub fn render(&mut self, f: &RenderFrame, w: usize, h: usize, p: &Palette) -> Vec<String> {
        let (w, h) = (w.max(1), h.max(1));
        if self.key != (f.mode, w, h) {
            self.key = (f.mode, w, h);
            self.buf.clear();
            self.history.clear();
        }
        self.frames += 1;
        // Waveform gain: follows the loudness, so quiet songs still fill the screen.
        let peak = f.wave.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        let target = 0.85 / peak.max(0.08);
        self.gain += (target - self.gain) * if target < self.gain { 0.3 } else { 0.05 };
        match f.mode {
            Mode::SpectrumBars | Mode::SpectrumMirror | Mode::Waveform => render_lines(f, w, h, p),
            Mode::Retro => self.retro(f, w, h, p),
            Mode::Star => self.star(f, w, h, p),
            Mode::Spectrogram => self.spectrogram(f, w, h, p),
            Mode::Ring => self.ring(f, w, h, p),
            Mode::Ripples => self.ripples(f, w, h, p),
            Mode::Peaks => self.peaks(f, w, h, p),
            Mode::Terrain => self.terrain(f, w, h, p),
        }
    }

    fn time(&self) -> f32 {
        self.start.elapsed().as_secs_f32()
    }

    /// `retrowave`: a grid of little squares lit where the waveform passes, with a
    /// trail; blue where faint, pink (the main colour) where bright; a vignette.
    fn retro(&mut self, f: &RenderFrame, w: usize, h: usize, p: &Palette) -> Vec<String> {
        if self.buf.len() != w * h {
            self.buf = vec![0.0; w * h];
        }
        let mut g = Grid {
            w,
            h,
            v: std::mem::take(&mut self.buf),
        };
        g.fade(0.7);
        let wave = resample(&steady_wave(&f.wave, 9), w);
        let mid = (h as f32 - 1.0) / 2.0;
        let amp = mid.max(1.0) * 0.95;
        let y = |s: f32| mid - (s * self.gain).clamp(-1.0, 1.0) * amp + 0.5;
        for x in 1..w {
            g.line(
                (x as f32 - 0.5, y(wave[x - 1])),
                (x as f32 + 0.5, y(wave[x])),
                1.0,
            );
        }
        let pink = lerp(p.primary, Rgb(255, 255, 255), 0.15);
        let blue = lerp(p.accent, p.foreground, 0.55);
        let mesh = lerp(p.background, p.foreground, 0.12);
        let rows = (0..h)
            .map(|r| {
                let mut out = String::new();
                let mut cur = None;
                for c in 0..w {
                    let (u, v) = ((c as f32 + 0.5) / w as f32, (r as f32 + 0.5) / h as f32);
                    let vignette = (16.0 * u * v * (1.0 - u) * (1.0 - v)).powf(0.3);
                    let x = g.v[r * w + c];
                    let (ch, col) = if x > 0.06 {
                        let base = lerp(Rgb(0, 0, 0), blue, smoothstep(0.0, 0.3, 0.8 * x));
                        (
                            '▪',
                            scale(lerp(base, pink, 0.7 * x), (1.6 * vignette).min(1.0)),
                        )
                    } else {
                        ('·', scale(mesh, vignette))
                    };
                    if cur != Some(col) {
                        let _ = write!(out, "\x1b[38;2;{};{};{}m", col.0, col.1, col.2);
                        cur = Some(col);
                    }
                    out.push(ch);
                }
                out.push_str("\x1b[0m");
                out
            })
            .collect();
        self.buf = g.v;
        rows
    }

    /// `star`: nine-legged star-shaped rings on a spiral, moving outwards; each ring is
    /// lit by the band at its distance (bass inside), the bass makes the legs jump.
    fn star(&mut self, f: &RenderFrame, w: usize, h: usize, p: &Palette) -> Vec<String> {
        use std::f32::consts::TAU;
        let (pw, ph) = (w, 2 * h);
        let t = self.time();
        let bass = sample(&f.bands, 0.03);
        let legs = 0.06 + 0.18 * bass + 0.05 * f.level;
        let spin = t * 0.25;
        let aspect = pw as f32 / ph as f32;
        // About ten pixels per ring, so a short strip stays clean (7 rings at most).
        let rings = (ph as f32 / 10.0).clamp(2.0, 7.0);
        let mut px = Vec::with_capacity(pw * ph);
        for y in 0..ph {
            for x in 0..pw {
                let u = ((x as f32 + 0.5) / pw as f32 * 2.0 - 1.0) * aspect;
                let v = 1.0 - (y as f32 + 0.5) / ph as f32 * 2.0;
                let theta = v.atan2(u);
                let len = (u * u + v * v).sqrt() / 0.95;
                let bend = 0.6 * (len * 3.0 - t * 0.7).sin();
                let star = 1.0 + legs * (9.0 * theta + spin + bend).sin();
                let d = len / star;
                // Spiral: one turn moves a ring outwards by one step.
                let phase = d * rings - t * 0.6 + theta / TAU;
                let ring = phase.rem_euclid(1.0) - 0.5;
                let line = (-(ring * ring) / 0.012).exp();
                let lit = (sample(&f.bands, (d * 0.9).min(1.0)) * 1.3).min(1.0);
                let edge = smoothstep(0.02, 0.15, d) * (1.0 - smoothstep(0.9, 1.25, d));
                let a = line * (0.2 + 0.8 * lit) * edge;
                px.push((gradient(p, 0.15 + 0.85 * lit), a));
            }
        }
        pixel_rows(&px, w, h)
    }

    /// `spectrogram`: the spectrum as a column on the right, scrolling left; bass at the
    /// bottom, brightness by loudness (log scaled).
    fn spectrogram(&mut self, f: &RenderFrame, w: usize, h: usize, p: &Palette) -> Vec<String> {
        let (pw, ph) = (w, 2 * h);
        if self.buf.len() != pw * ph {
            self.buf = vec![0.0; pw * ph];
        }
        for y in 0..ph {
            let row = &mut self.buf[y * pw..(y + 1) * pw];
            row.copy_within(1.., 0);
            let yn = 1.0 - y as f32 / (ph - 1).max(1) as f32;
            let x = ((yn / 1.5).exp2() - 1.0) / ((1.0f32 / 1.5).exp2() - 1.0);
            row[pw - 1] = (1.0 + 10.0 * sample(&f.bands, x)).ln() / 11f32.ln();
        }
        let px: Vec<(Rgb, f32)> = self
            .buf
            .iter()
            .map(|&v| {
                let a = smoothstep(0.3, 1.0, v);
                (gradient(p, 0.1 + 0.9 * a), a)
            })
            .collect();
        pixel_rows(&px, w, h)
    }

    /// A phase scope: each sample against the one a moment later, turned 45 degrees. A
    /// pure tone is a circle, music a noisy ring; it leaves a fading trail.
    fn ring(&mut self, f: &RenderFrame, w: usize, h: usize, p: &Palette) -> Vec<String> {
        let (dw, dh) = (2 * w, 4 * h);
        let mut g = self.trail(dw, dh, 0.78);
        let (cx, cy) = (dw as f32 / 2.0, dh as f32 / 2.0);
        let r = (dw as f32).min(dh as f32) * 0.46;
        let lag = 6;
        let s = &f.wave;
        let pt = |i: usize| {
            // Soft clipping: loud or clipped music stays a ring, not a square.
            let a = (s[i] * self.gain * 0.9).tanh();
            let b = (s[i + lag] * self.gain * 0.9).tanh();
            let (u, v) = ((a - b) * 0.707, (a + b) * 0.707);
            (cx + u * r, cy - v * r)
        };
        if s.len() > lag + 1 {
            for i in 1..s.len() - lag {
                g.line(pt(i - 1), pt(i), 1.0);
            }
        }
        let rows = dot_rows(&g.v, w, h, &|a| gradient(p, 0.35 + 0.65 * a));
        self.buf = g.v;
        rows
    }

    /// Wavy rings: every frame a ring starts in the middle, shaped by the waveform, and
    /// grows outwards while it fades.
    fn ripples(&mut self, f: &RenderFrame, w: usize, h: usize, p: &Palette) -> Vec<String> {
        use std::f32::consts::TAU;
        const RINGS: usize = 16;
        let (dw, dh) = (2 * w, 4 * h);
        if self.frames % 3 == 0 || self.history.is_empty() {
            let wave: Vec<f32> = resample(&steady_wave(&f.wave, 5), 96)
                .iter()
                .map(|s| (s * self.gain).clamp(-1.0, 1.0))
                .collect();
            self.history.push_front(wave);
            self.history.truncate(RINGS);
        }
        let mut g = Grid::new(dw, dh);
        let (cx, cy) = (dw as f32 / 2.0, dh as f32 / 2.0);
        let rmax = (dw as f32 / 2.0).min(dh as f32 / 2.0 * 1.15);
        let steps = 220;
        for (age, wave) in self.history.iter().enumerate() {
            let k = (age as f32 + 1.0) / RINGS as f32;
            let base = rmax * k;
            let amp = rmax * 0.12 * (1.0 - 0.5 * k);
            let a = (1.0 - k).powf(0.7);
            let pt = |s: usize| {
                let th = s as f32 / steps as f32 * TAU;
                // Mirror the waveform around the circle so the ring closes.
                let x = (s as f32 / steps as f32 * 2.0 - 1.0).abs();
                let rad = base + amp * sample(wave, x);
                (cx + rad * th.cos() * 1.0, cy + rad * th.sin())
            };
            for s in 1..=steps {
                g.line(pt(s - 1), pt(s), a);
            }
        }
        dot_rows(&g.v, w, h, &|a| gradient(p, 0.2 + 0.8 * a))
    }

    /// Spectrum lines: the spectrum drawn as a line each frame, the older ones fading.
    fn peaks(&mut self, f: &RenderFrame, w: usize, h: usize, p: &Palette) -> Vec<String> {
        let (dw, dh) = (2 * w, 4 * h);
        let mut g = self.trail(dw, dh, 0.86);
        let v = resample(&f.bands, dw);
        let y = |b: f32| (dh as f32 - 1.0) - b.clamp(0.0, 1.0) * (dh as f32 - 2.0) * 0.95;
        for x in 1..dw {
            // Silence draws nothing (no flat line along the bottom).
            if v[x - 1].max(v[x]) > 0.01 {
                g.line(((x - 1) as f32, y(v[x - 1])), (x as f32, y(v[x])), 1.0);
            }
        }
        let rows = dot_rows(&g.v, w, h, &|a| {
            lerp(
                gradient(p, 0.2),
                lerp(p.foreground, Rgb(255, 255, 255), 0.3),
                a,
            )
        });
        self.buf = g.v;
        rows
    }

    /// The last moments of the spectrum as a landscape seen from above and in front:
    /// the newest line in front, older ones further back and smaller; hidden lines removed.
    fn terrain(&mut self, f: &RenderFrame, w: usize, h: usize, p: &Palette) -> Vec<String> {
        let (dw, dh) = (2 * w, 4 * h);
        let depth = (h * 2).clamp(8, 36);
        if self.frames % 2 == 0 || self.history.is_empty() {
            // Mirrored: bass in the middle, highs to both sides.
            let half = resample(&f.bands, 48);
            let line: Vec<f32> = half.iter().rev().chain(half.iter()).copied().collect();
            self.history.push_front(line);
            self.history.truncate(depth);
        }
        let mut g = Grid::new(dw, dh);
        let mut horizon = vec![f32::MAX; dw];
        let (cx, n) = (dw as f32 / 2.0, 96usize);
        for (d, line) in self.history.iter().enumerate() {
            let k = d as f32 / depth as f32;
            let s = 1.0 - 0.55 * k;
            let base = dh as f32 * (0.96 - 0.55 * k);
            let shade = 1.0 - 0.8 * k;
            let mut prev: Option<(f32, f32)> = None;
            for i in 0..n {
                let x = cx + (i as f32 / (n - 1) as f32 - 0.5) * dw as f32 * 0.98 * s;
                let y = base - sample(line, i as f32 / (n - 1) as f32) * dh as f32 * 0.42 * s;
                if let Some((px0, py0)) = prev {
                    let steps = (x - px0).abs().max((y - py0).abs()).ceil().max(1.0) as usize;
                    for st in 0..=steps {
                        let t = st as f32 / steps as f32;
                        let (xx, yy) = (px0 + (x - px0) * t, py0 + (y - py0) * t);
                        let col = xx as usize;
                        if col < dw && yy < horizon[col] {
                            g.put(xx, yy, shade);
                        }
                    }
                    // The line hides what is behind it, below it.
                    for st in 0..=steps {
                        let t = st as f32 / steps as f32;
                        let (xx, yy) = (px0 + (x - px0) * t, py0 + (y - py0) * t);
                        let col = xx as usize;
                        if col < dw {
                            horizon[col] = horizon[col].min(yy - 1.0);
                        }
                    }
                }
                prev = Some((x, y));
            }
        }
        dot_rows(&g.v, w, h, &|a| gradient(p, 0.15 + 0.85 * a))
    }

    /// The trail buffer at `w` x `h`, faded by `k`.
    fn trail(&mut self, w: usize, h: usize, k: f32) -> Grid {
        if self.buf.len() != w * h {
            self.buf = vec![0.0; w * h];
        }
        let mut g = Grid {
            w,
            h,
            v: std::mem::take(&mut self.buf),
        };
        g.fade(k);
        g
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render::ALL;

    fn visible(s: &str) -> String {
        let mut out = String::new();
        let mut it = s.chars();
        while let Some(c) = it.next() {
            if c == '\x1b' {
                for c in it.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    fn music(mode: Mode, t: f32) -> RenderFrame {
        let bands: Vec<f32> = (0..64)
            .map(|i| (0.6 + 0.4 * (i as f32 * 0.3 + t).sin()) * (1.0 - i as f32 / 80.0))
            .collect();
        let wave: Vec<f32> = (0..256)
            .map(|i| 0.6 * (i as f32 * 0.19 + t).sin() + 0.2 * (i as f32 * 0.71).sin())
            .collect();
        RenderFrame {
            mode,
            values: bands.clone(),
            caps: Vec::new(),
            level: 0.6,
            bands,
            wave,
        }
    }

    #[test]
    fn every_mode_fills_the_grid_and_draws_something() {
        let p = Palette::default();
        for mode in ALL {
            let mut s = Scene::new();
            let mut rows = Vec::new();
            for k in 0..6 {
                rows = s.render(&music(mode, k as f32 * 0.4), 50, 14, &p);
            }
            assert_eq!(rows.len(), 14, "{mode}");
            for r in &rows {
                assert_eq!(visible(r).chars().count(), 50, "{mode}: {r:?}");
            }
            let ink = rows
                .iter()
                .map(|r| {
                    visible(r)
                        .chars()
                        .filter(|c| *c != ' ' && *c != '·')
                        .count()
                })
                .sum::<usize>();
            assert!(ink > 20, "{mode} drew almost nothing ({ink})");
        }
    }

    #[test]
    fn silence_fades_to_nothing() {
        let p = Palette::default();
        for mode in [Mode::Retro, Mode::Spectrogram, Mode::Ring, Mode::Peaks] {
            let mut s = Scene::new();
            s.render(&music(mode, 0.0), 40, 10, &p);
            let quiet = RenderFrame {
                mode,
                values: vec![0.0; 64],
                caps: Vec::new(),
                level: 0.0,
                bands: vec![0.0; 64],
                wave: vec![0.0; 256],
            };
            let mut rows = Vec::new();
            for _ in 0..200 {
                rows = s.render(&quiet, 40, 10, &p);
            }
            let ink: usize = rows
                .iter()
                .map(|r| visible(r).chars().filter(|c| !" ·".contains(*c)).count())
                .sum();
            // At most a flat line (the silent waveform) stays.
            assert!(ink <= 40, "{mode} still drawing after silence: {ink}");
        }
    }

    #[test]
    fn colours_follow_the_palette() {
        let mut p = Palette::default();
        let mut s = Scene::new();
        let a = s.render(&music(Mode::Star, 0.0), 40, 12, &p).join("");
        p = p.tinted(Rgb(40, 90, 250));
        let b = s.render(&music(Mode::Star, 0.0), 40, 12, &p).join("");
        assert_ne!(a, b, "a new palette recolours the scene");
    }

    #[test]
    fn a_sine_makes_a_round_ring() {
        // A tone whose quarter period is the ring's delay (6 points of 4 samples for this
        // 4096-sample frame) draws a circle: every lit dot about as far from the middle.
        let samples: Vec<f32> = (0..4096)
            .map(|i| 0.5 * (i as f32 * std::f32::consts::TAU / 96.0).sin())
            .collect();
        let wave = crate::dsp::scope_points(&samples);
        let f = RenderFrame {
            mode: Mode::Ring,
            values: Vec::new(),
            caps: Vec::new(),
            level: 0.5,
            bands: vec![0.0; 8],
            wave,
        };
        let mut s = Scene::new();
        for _ in 0..40 {
            s.render(&f, 40, 20, &Palette::default());
        }
        let (dw, dh) = (80usize, 80usize);
        let (cx, cy) = (dw as f32 / 2.0, dh as f32 / 2.0);
        let radii: Vec<f32> = (0..dw * dh)
            .filter(|i| s.buf[*i] > 0.5)
            .map(|i| {
                let (x, y) = ((i % dw) as f32 - cx, (i / dw) as f32 - cy);
                (x * x + y * y).sqrt()
            })
            .collect();
        assert!(radii.len() > 40, "ring drew {} dots", radii.len());
        let (lo, hi) = radii
            .iter()
            .fold((f32::MAX, 0f32), |(l, h), r| (l.min(*r), h.max(*r)));
        // A square (diamond) would spread from r to r * 1.41.
        assert!(hi / lo.max(1.0) < 1.25, "not round: {lo}..{hi}");
    }

    #[test]
    fn steady_wave_starts_at_a_rising_zero() {
        let w: Vec<f32> = (0..256).map(|i| (i as f32 * 0.2 + 1.0).sin()).collect();
        let s = steady_wave(&w, 1);
        assert_eq!(s.len(), 128);
        assert!(s[0] >= 0.0 && s[0] < 0.25 && s[1] > s[0], "{:?}", &s[..3]);
    }

    #[test]
    fn half_blocks_and_dots() {
        let red = Rgb(255, 0, 0);
        let px = vec![(red, 1.0), (red, 0.0), (red, 0.0), (red, 1.0)];
        let rows = pixel_rows(&px, 2, 1);
        assert_eq!(visible(&rows[0]), "▀▄");
        let mut v = vec![0.0; 2 * 4];
        v[0] = 1.0; // top-left dot
        let rows = dot_rows(&v, 1, 1, &|_| red);
        assert_eq!(visible(&rows[0]), "⠁");
    }
}
