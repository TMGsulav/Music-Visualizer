//! Beam visualizer core: a Rust port of the default "fft_and_wave" shader of
//! bradleybauer/music_visualizer (GPL-3.0, Bradley Bauer), with its audio processing:
//!
//! * the waveform is kept still by cross-correlating each new window with the last one
//!   (the original's `xcorr_sync`) and normalised to a steady height;
//! * the spectrum is a Hann-windowed FFT of the 2x downsampled signal, shown on a
//!   log-magnitude scale with a cubic frequency axis (`sample_freq` in the original);
//! * both become 2048-segment polylines drawn as glowing "beams" (gaussian line
//!   profile, the original's `A.frag`) on the GPU ([`crate::gpu`]).
//!
//! Everything here is plain math on slices (no GL), so it is unit-tested.

use crate::fft::magnitude_spectrum;

/// Segments per line (the original's `geom_iters`).
pub const SEGMENTS: usize = 2048;
/// Samples shown by the waveform (about 43 ms at 48 kHz).
pub const WAVE_WINDOW: usize = 2048;
/// How far back (in samples) the waveform may shift to line up with the last frame.
pub const SYNC_RANGE: usize = 1024;
/// FFT length after 2x downsampling (the original's FFTLEN).
pub const FFT_LEN: usize = 4096;
/// Samples needed per frame.
pub const INPUT_LEN: usize = FFT_LEN * 2;

/// Visualizer layouts (all drawn with the same beams).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layout {
    /// Spectrum along the bottom, waveform above it (the original's look).
    Beams,
    /// Big centred oscilloscope line.
    Scope,
    /// Spectrum mirrored left/right and top/bottom.
    Mirror,
    /// Spectrum around a circle with the waveform as an inner ring.
    Ring,
}

impl Layout {
    /// All layouts, in the order the "m" key cycles through them.
    pub const ALL: [Layout; 4] = [Layout::Beams, Layout::Scope, Layout::Mirror, Layout::Ring];

    /// Parse a layout name.
    pub fn parse(s: &str) -> Option<Layout> {
        match s {
            "beams" | "fft_and_wave" => Some(Layout::Beams),
            "scope" | "wave" => Some(Layout::Scope),
            "mirror" => Some(Layout::Mirror),
            "ring" | "circle" => Some(Layout::Ring),
            _ => None,
        }
    }

    /// The next layout.
    pub fn next(self) -> Layout {
        let i = Self::ALL.iter().position(|l| *l == self).unwrap_or(0);
        Self::ALL[(i + 1) % Self::ALL.len()]
    }

    /// Name for messages.
    pub fn name(self) -> &'static str {
        match self {
            Layout::Beams => "beams",
            Layout::Scope => "scope",
            Layout::Mirror => "mirror",
            Layout::Ring => "ring",
        }
    }
}

/// Audio -> waveform and spectrum, frame after frame.
#[derive(Debug, Clone)]
pub struct AudioProcessor {
    /// Displayed waveform, about -0.66..0.66 (SEGMENTS + 1 points).
    pub wave: Vec<f32>,
    /// Smoothed spectrum magnitudes (FFT_LEN / 2 bins, the original's scale).
    pub freq: Vec<f32>,
    /// Smoothed loudness 0..1 (fades the desktop beams out in silence).
    pub level: f32,
    last_window: Vec<f32>,
    channel_max: f32,
}

impl Default for AudioProcessor {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioProcessor {
    /// Silent start.
    pub fn new() -> Self {
        Self {
            wave: vec![0.0; SEGMENTS + 1],
            freq: vec![0.0; FFT_LEN / 2],
            level: 0.0,
            last_window: Vec::new(),
            channel_max: 0.0,
        }
    }

    /// Process the newest INPUT_LEN mono samples (oldest first). Shorter input is padded
    /// with silence at the front.
    pub fn process(&mut self, input: &[f32]) {
        let mut samples = vec![0.0f32; INPUT_LEN.saturating_sub(input.len())];
        samples.extend_from_slice(&input[input.len().saturating_sub(INPUT_LEN)..]);

        // ---- waveform, lined up with the previous frame (xcorr sync)
        let end = samples.len() - WAVE_WINDOW;
        let start = self.sync_start(&samples, end.saturating_sub(SYNC_RANGE), end);
        let window = &samples[start..start + WAVE_WINDOW];
        let peak = window.iter().fold(0.0f32, |m, s| m.max(s.abs()));
        // Up at once (never taller than 0.66), down smoothly (the original's mix .3).
        if peak > self.channel_max {
            self.channel_max = peak;
        } else {
            self.channel_max += (peak - self.channel_max) * 0.3;
        }
        // A floor keeps silence (and hiss) flat instead of blowing it up to full height.
        let scale = 0.66 / self.channel_max.max(0.03);
        for (i, w) in self.wave.iter_mut().enumerate() {
            let x = i as f32 / SEGMENTS as f32 * (WAVE_WINDOW - 1) as f32;
            let (j, f) = (x as usize, x.fract());
            let s = window[j] + (window[(j + 1).min(WAVE_WINDOW - 1)] - window[j]) * f;
            *w = 0.5 * *w + 0.5 * s * scale;
        }
        self.last_window = window.to_vec();

        // ---- spectrum: 2x downsample, Hann FFT, |X| / sqrt(N) like the original
        let down: Vec<f32> = samples
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| 0.5 * (p[0] + p[1]))
            .collect();
        if let Ok(mags) = magnitude_spectrum(&down) {
            // magnitude_spectrum divides by N/4; the original divides by sqrt(N).
            let k = (FFT_LEN as f32).sqrt() / 4.0;
            let raw: Vec<f32> = mags.iter().map(|m| m * k).collect();
            for (i, f) in self.freq.iter_mut().enumerate() {
                // triangle smoothing over +-2 bins
                let mut sum = 0.0;
                let mut weight = 0.0;
                for d in -2i32..=2 {
                    let j = i as i32 + d;
                    if j >= 0 && (j as usize) < raw.len() {
                        let wgt = 3.0 - d.abs() as f32;
                        sum += raw[j as usize] * wgt;
                        weight += wgt;
                    }
                }
                *f = 0.5 * *f + 0.5 * sum / weight;
            }
        }

        let rms = (window.iter().map(|s| s * s).sum::<f32>() / WAVE_WINDOW as f32).sqrt();
        let target = (rms * 30.0).min(1.0);
        self.level += (target - self.level) * if target > self.level { 0.5 } else { 0.05 };
    }

    /// Start of the window in [lo, hi] that best matches the last frame's window.
    fn sync_start(&self, samples: &[f32], lo: usize, hi: usize) -> usize {
        if self.last_window.len() != WAVE_WINDOW || self.last_window.iter().all(|s| *s == 0.0) {
            return hi;
        }
        let mut best = (f32::MIN, hi);
        let mut s = hi as i64;
        while s >= lo as i64 {
            let st = s as usize;
            let score: f32 = (0..WAVE_WINDOW)
                .step_by(4)
                .map(|j| self.last_window[j] * samples[st + j])
                .sum();
            if score > best.0 {
                best = (score, st);
            }
            s -= 2;
        }
        best.1
    }

    /// Spectrum height at x in 0..1 (the original's `sample_freq`): -1 (bottom) .. ~0.3.
    pub fn sample_freq(&self, x: f32) -> f32 {
        let u = 0.5 * (x.clamp(0.0, 1.0) * 0.87 + 0.13).powi(3);
        let v = interp(&self.freq, u);
        (0.1 * (8.0 * v).ln() - 0.4).max(-1.0)
    }

    /// Spectrum height averaged over +-6 segments (`smooth_freq`).
    pub fn smooth_freq(&self, x: f32) -> f32 {
        let n = SEGMENTS as f32;
        (-6..=6)
            .map(|i| self.sample_freq(x + i as f32 / n))
            .sum::<f32>()
            / 13.0
    }

    /// Waveform at x in 0..1 averaged over +-7 segments (`smooth_wave` without its offset).
    pub fn smooth_wave(&self, x: f32) -> f32 {
        let n = SEGMENTS as f32;
        (-7..=7)
            .map(|i| {
                let t = (x + i as f32 / n).clamp(0.0, 1.0) * SEGMENTS as f32;
                interp_index(&self.wave, t)
            })
            .sum::<f32>()
            / 15.0
    }
}

fn interp(v: &[f32], u: f32) -> f32 {
    interp_index(v, u.clamp(0.0, 1.0) * (v.len() - 1) as f32)
}

fn interp_index(v: &[f32], x: f32) -> f32 {
    if v.is_empty() {
        return 0.0;
    }
    let x = x.clamp(0.0, (v.len() - 1) as f32);
    let (i, f) = (x as usize, x.fract());
    let a = v[i];
    let b = v[(i + 1).min(v.len() - 1)];
    a + (b - a) * f
}

/// Polylines for a layout, in pixels (origin bottom left) for a w x h surface.
pub fn polylines(a: &AudioProcessor, layout: Layout, w: f32, h: f32) -> Vec<Vec<[f32; 2]>> {
    let n = SEGMENTS;
    let ts = (0..=n).map(move |i| i as f32 / n as f32);
    // NDC (-1..1) -> pixels
    let px = |x: f32, y: f32| [(x + 1.0) * 0.5 * w, (y + 1.0) * 0.5 * h];
    match layout {
        Layout::Beams => {
            let spec = ts
                .clone()
                .map(|t| px(t * 2.0 - 1.0, a.smooth_freq(t)))
                .collect();
            let wave = ts
                .map(|t| px(t * 2.0 - 1.0, 0.55 * a.smooth_wave(t) + 0.5))
                .collect();
            vec![spec, wave]
        }
        Layout::Scope => vec![ts
            .map(|t| px(t * 2.0 - 1.0, 1.2 * a.smooth_wave(t)))
            .collect()],
        Layout::Mirror => {
            let f: Vec<f32> = ts
                .clone()
                .map(|t| (a.smooth_freq(t) + 1.0) * 0.75)
                .collect();
            let mut out = Vec::new();
            for (sx, sy) in [(1.0, 1.0), (-1.0, 1.0), (1.0, -1.0), (-1.0, -1.0)] {
                out.push(
                    ts.clone()
                        .zip(&f)
                        .map(|(t, v)| px(sx * t, sy * v.max(0.004)))
                        .collect(),
                );
            }
            out
        }
        Layout::Ring => {
            let (cx, cy) = (w * 0.5, h * 0.5);
            let r0 = 0.3 * w.min(h);
            let ring = |r: f32, th: f32| [cx + r * th.sin(), cy + r * th.cos()];
            let pi = std::f32::consts::PI;
            // spectrum: low notes at the top, high at the bottom, mirrored so the ring closes
            let f: Vec<f32> = ts
                .clone()
                .map(|t| r0 * (1.0 + 0.55 * (a.smooth_freq(t) + 1.0)))
                .collect();
            let right = ts.clone().zip(&f).map(|(t, r)| ring(*r, pi * t)).collect();
            let left = ts.clone().zip(&f).map(|(t, r)| ring(*r, -pi * t)).collect();
            let wave = ts
                .map(|t| ring(r0 * (0.72 + 0.22 * a.smooth_wave(t)), 2.0 * pi * t))
                .collect();
            vec![right, left, wave]
        }
    }
}

/// Floats per vertex: position (x, y in pixels), then uvl (along, across, length).
pub const VERTEX_FLOATS: usize = 5;

/// Two triangles per segment around a line of half width `t` (the original's `A.geom`).
/// Appends to `out`; segments shorter than a thousandth of a pixel are skipped.
pub fn segment_quads(line: &[[f32; 2]], t: f32, out: &mut Vec<f32>) {
    for p in line.windows(2) {
        let (p0, p1) = (p[0], p[1]);
        let (dx, dy) = (p1[0] - p0[0], p1[1] - p0[1]);
        let dl = (dx * dx + dy * dy).sqrt();
        if dl < 1e-3 {
            continue;
        }
        let (ux, uy) = (dx / dl, dy / dl);
        let (nx, ny) = (-uy, ux);
        let corner = |p: [f32; 2], a: f32, b: f32| {
            [p[0] + (ux * a + nx * b) * t, p[1] + (uy * a + ny * b) * t]
        };
        let v0 = (corner(p0, -1.0, -1.0), [-t, -t]);
        let v1 = (corner(p0, -1.0, 1.0), [-t, t]);
        let v2 = (corner(p1, 1.0, -1.0), [dl + t, -t]);
        let v3 = (corner(p1, 1.0, 1.0), [dl + t, t]);
        for (pos, uv) in [v0, v1, v2, v2, v1, v3] {
            out.extend_from_slice(&[pos[0], pos[1], uv[0], uv[1], dl]);
        }
    }
}

/// Beam half width in pixels for a surface (the original's 0.005 of half the height,
/// kept between 2 and 4 px).
pub fn beam_width(w: f32, h: f32) -> f32 {
    (0.005 * 0.5 * w.min(h).max(1.0) * 2.0).clamp(2.0, 4.0)
}

/// Persistence mix factor per frame for `dt` seconds: the original's 10/144 per frame at
/// 144 Hz, made independent of the frame rate.
pub fn persistence(dt: f32) -> f32 {
    1.0 - (1.0 - 10.0 / 144.0f32).powf((dt * 144.0).clamp(0.1, 30.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f32, amp: f32, n: usize, phase: usize) -> Vec<f32> {
        (0..n)
            .map(|i| amp * (2.0 * std::f32::consts::PI * freq * (i + phase) as f32 / 48000.0).sin())
            .collect()
    }

    #[test]
    fn layouts_cycle_and_parse() {
        assert_eq!(Layout::parse("beams"), Some(Layout::Beams));
        assert_eq!(Layout::parse("ring"), Some(Layout::Ring));
        assert_eq!(Layout::parse("nope"), None);
        let mut l = Layout::Beams;
        for _ in 0..4 {
            l = l.next();
        }
        assert_eq!(l, Layout::Beams);
    }

    #[test]
    fn silence_is_flat_and_dark() {
        let mut a = AudioProcessor::new();
        a.process(&vec![0.0; INPUT_LEN]);
        assert!(a.wave.iter().all(|w| *w == 0.0));
        assert_eq!(a.sample_freq(0.5), -1.0);
        assert!(a.level < 0.01);
    }

    #[test]
    fn a_tone_shows_up_in_wave_and_spectrum() {
        let mut a = AudioProcessor::new();
        for k in 0..6 {
            a.process(&sine(440.0, 0.5, INPUT_LEN, k * 800));
        }
        let wmax = a.wave.iter().fold(0.0f32, |m, w| m.max(w.abs()));
        assert!((0.4..=0.7).contains(&wmax), "wave height {wmax}");
        // 440 Hz -> bin 440 / (24000 / 4096) = 75 of 2048 -> u = 0.0367 -> x ~ 0.36
        let x_peak = (0..200)
            .map(|i| i as f32 / 200.0)
            .fold((0.0, -2.0), |best, x| {
                let v = a.sample_freq(x);
                if v > best.1 {
                    (x, v)
                } else {
                    best
                }
            });
        assert!((0.3..=0.42).contains(&x_peak.0), "peak at x {:?}", x_peak);
        assert!(x_peak.1 > -0.2, "peak height {:?}", x_peak);
        assert!(a.level > 0.9);
    }

    #[test]
    fn sync_keeps_a_steady_tone_still() {
        let mut a = AudioProcessor::new();
        a.process(&sine(220.0, 0.5, INPUT_LEN, 0));
        let first = a.last_window.clone();
        // the next frame arrives 801 samples later (not a whole number of periods)
        a.process(&sine(220.0, 0.5, INPUT_LEN, 801));
        let diff: f32 = first
            .iter()
            .zip(&a.last_window)
            .map(|(x, y)| (x - y).abs())
            .sum::<f32>()
            / WAVE_WINDOW as f32;
        assert!(diff < 0.02, "windows differ by {diff}");
    }

    #[test]
    fn polylines_fit_the_surface() {
        let mut a = AudioProcessor::new();
        a.process(&sine(330.0, 0.8, INPUT_LEN, 0));
        for layout in Layout::ALL {
            let lines = polylines(&a, layout, 800.0, 400.0);
            assert!(!lines.is_empty());
            for line in &lines {
                assert_eq!(line.len(), SEGMENTS + 1);
                for p in line {
                    assert!(p[0].is_finite() && p[1].is_finite());
                    assert!((-1.0..=801.0).contains(&p[0]), "{layout:?} x {}", p[0]);
                    assert!((-1.0..=401.0).contains(&p[1]), "{layout:?} y {}", p[1]);
                }
            }
        }
    }

    #[test]
    fn quads_have_six_vertices_per_segment() {
        let mut out = Vec::new();
        segment_quads(
            &[[0.0, 0.0], [10.0, 0.0], [10.0, 0.0], [10.0, 5.0]],
            2.0,
            &mut out,
        );
        assert_eq!(out.len(), 2 * 6 * VERTEX_FLOATS); // the zero-length segment is skipped
                                                      // first vertex: behind and below p0, uvl (-t, -t, len)
        assert_eq!(&out[..5], &[-2.0, -2.0, -2.0, -2.0, 10.0]);
    }

    #[test]
    fn persistence_matches_the_original_at_144_hz() {
        assert!((persistence(1.0 / 144.0) - 10.0 / 144.0).abs() < 1e-4);
        assert!(persistence(1.0 / 60.0) > persistence(1.0 / 144.0));
        assert!(beam_width(1920.0, 1080.0) >= 2.0 && beam_width(100.0, 100.0) == 2.0);
    }
}
