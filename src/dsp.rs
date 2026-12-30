//! Audio signal processing, modelled on cava's pipeline:
//!
//! 1. Hann-windowed FFT magnitude spectrum ([`crate::fft`]);
//! 2. logarithmic bands between `low_freq` and `high_freq`: the mean magnitude of
//!    each band (interpolated where a band is narrower than one FFT bin) with a
//!    pink-noise equaliser so treble is as lively as bass;
//! 3. automatic sensitivity: the gain falls quickly when bars overshoot and
//!    creeps up while the music is quiet, so quiet and loud songs both fill the
//!    screen without clipping;
//! 4. gravity: bars fall with acceleration instead of snapping down;
//! 5. integral noise reduction (smooths flicker);
//! 6. "monstercat" smoothing: each bar lifts its neighbours a little, which
//!    turns the spectrum into soft hills instead of a comb;
//! 7. peak caps that hold for a moment and then drift down.

use crate::config::Config;
use crate::error::VisualizerError;
use crate::fft::magnitude_spectrum;

/// Result of analyzing one audio frame.
#[derive(Debug, Clone, PartialEq)]
pub struct Analysis {
    /// Band heights in `[0.0, 1.0]`, length `config.bands`.
    pub bands: Vec<f32>,
    /// Peak caps in `[0.0, 1.0]` (one per band, always >= the band).
    pub caps: Vec<f32>,
    /// Signed waveform points in `[-1.0, 1.0]` (see [`waveform_points`]).
    pub waveform: Vec<f32>,
    /// The same stretch of audio, averaged instead of peak-picked (see [`scope_points`]):
    /// the true shape of the wave, for the scenes that plot it against itself.
    pub scope: Vec<f32>,
    /// Peak absolute sample amplitude in the frame.
    pub peak: f32,
    /// Root-mean-square amplitude in the frame.
    pub rms: f32,
}

/// Frames a peak cap stays put before it starts to fall.
const CAP_HOLD: u32 = 18;
/// How far a cap falls per frame once released.
const CAP_FALL: f32 = 0.012;
/// Gravity step per frame (cava uses 0.028 at 60 fps).
const FALL_STEP: f32 = 0.028;

/// Per-band state carried across frames (gravity, noise reduction, caps,
/// automatic sensitivity).
#[derive(Debug, Clone)]
pub struct Smoother {
    values: Vec<f32>,
    mem: Vec<f32>,
    prev: Vec<f32>,
    peak: Vec<f32>,
    fall: Vec<f32>,
    caps: Vec<f32>,
    hold: Vec<u32>,
    sens: f32,
    sens_init: bool,
}

impl Smoother {
    /// Create state for `bands` channels.
    pub fn new(bands: usize) -> Self {
        Self {
            values: vec![0.0; bands],
            mem: vec![0.0; bands],
            prev: vec![0.0; bands],
            peak: vec![0.0; bands],
            fall: vec![0.0; bands],
            caps: vec![0.0; bands],
            hold: vec![0; bands],
            sens: 1.0,
            sens_init: true,
        }
    }

    fn resize(&mut self, n: usize) {
        if self.values.len() != n {
            *self = Self::new(n);
        }
    }

    /// Process raw band magnitudes in place into display heights in `[0, 1]`.
    /// `signal` tells whether the frame holds audio (the sensitivity only rises then).
    pub fn process(&mut self, bands: &mut [f32], cfg: &Config, signal: bool) {
        self.resize(bands.len());
        let gravity = cfg.gravity.max(0.0);
        let nr = cfg.noise_reduction.clamp(0.0, 0.99);
        let sens = if cfg.autosens { self.sens } else { 1.0 } * cfg.sensitivity;
        let mut overshoot = false;
        for (i, b) in bands.iter_mut().enumerate() {
            // Gain (autosens) and gravity.
            let mut x = *b * sens;
            if gravity > 0.0 && x < self.prev[i] {
                x = (self.peak[i] * (1.0 - self.fall[i] * self.fall[i] * gravity))
                    .max(x)
                    .max(0.0);
                self.fall[i] += FALL_STEP;
            } else {
                self.peak[i] = x;
                self.fall[i] = 0.0;
            }
            self.prev[i] = x;
            // Integral noise reduction (steady-state gain 1, smooths flicker).
            let y = self.mem[i] * nr + x * (1.0 - nr);
            self.mem[i] = y;
            if y > 1.0 {
                overshoot = true;
            }
            *b = y.clamp(0.0, 1.0);
        }
        if cfg.autosens {
            if overshoot {
                self.sens *= 0.98;
                self.sens_init = false;
            } else if signal {
                self.sens *= 1.002;
                if self.sens_init {
                    self.sens *= 1.1;
                }
            }
            self.sens = self.sens.clamp(1e-3, 1e5);
        }
        if cfg.monstercat > 1.0 {
            monstercat(bands, cfg.monstercat);
        }
        for (i, b) in bands.iter().enumerate() {
            if *b >= self.caps[i] {
                self.caps[i] = *b;
                self.hold[i] = CAP_HOLD;
            } else if self.hold[i] > 0 {
                self.hold[i] -= 1;
            } else {
                self.caps[i] = (self.caps[i] - CAP_FALL).max(*b);
            }
        }
        self.values.copy_from_slice(bands);
    }

    /// Current band heights.
    pub fn values(&self) -> &[f32] {
        &self.values
    }

    /// Current peak caps.
    pub fn caps(&self) -> &[f32] {
        &self.caps
    }

    /// Current automatic sensitivity (gain).
    pub fn sensitivity(&self) -> f32 {
        self.sens
    }
}

/// Let every bar lift its neighbours: neighbour >= bar / factor^distance.
pub fn monstercat(bands: &mut [f32], factor: f32) {
    let src = bands.to_vec();
    for (z, &v) in src.iter().enumerate() {
        let mut d = v;
        for m in (0..z).rev() {
            d /= factor;
            if d < 0.002 {
                break;
            }
            if bands[m] < d {
                bands[m] = d;
            }
        }
        d = v;
        for item in bands.iter_mut().skip(z + 1) {
            d /= factor;
            if d < 0.002 {
                break;
            }
            if *item < d {
                *item = d;
            }
        }
    }
}

/// Analyze one mono PCM frame of `config.fft_size` samples.
pub fn analyze(
    samples: &[f32],
    config: &Config,
    smoother: &mut Smoother,
) -> Result<Analysis, VisualizerError> {
    if samples.len() != config.fft_size {
        return Err(VisualizerError::Signal(format!(
            "expected {} samples, got {}",
            config.fft_size,
            samples.len()
        )));
    }
    if samples.iter().any(|s| !s.is_finite()) {
        return Err(VisualizerError::Signal(
            "non-finite sample in audio frame".into(),
        ));
    }

    let peak = samples.iter().fold(0.0_f32, |acc, &s| acc.max(s.abs()));
    let rms = (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt();
    let spectrum = magnitude_spectrum(samples)?;
    let mut bands = band_magnitudes(&spectrum, config);
    smoother.process(&mut bands, config, rms > 1e-4);

    Ok(Analysis {
        caps: smoother.caps().to_vec(),
        bands,
        waveform: waveform_points(samples),
        scope: scope_points(samples),
        peak,
        rms,
    })
}

/// Maximum number of waveform points produced per frame.
pub const WAVEFORM_POINTS: usize = 256;

/// Oscilloscope view of the newest quarter of the frame (~10 ms at 48 kHz
/// with the default FFT size), reduced to at most [`WAVEFORM_POINTS`] points.
/// Each point is the largest-magnitude sample of its chunk with its sign kept,
/// so the shape of the wave is preserved.
pub fn waveform_points(samples: &[f32]) -> Vec<f32> {
    let window = &samples[samples.len() - samples.len() / 4..];
    let points = WAVEFORM_POINTS.min(window.len()).max(1);
    let step = (window.len() / points).max(1);
    window
        .chunks(step)
        .take(points)
        .map(|chunk| {
            chunk
                .iter()
                .copied()
                .fold(0.0_f32, |acc, s| if s.abs() > acc.abs() { s } else { acc })
                .clamp(-1.0, 1.0)
        })
        .collect()
}

/// The newest quarter of the frame reduced to at most [`WAVEFORM_POINTS`] points by
/// averaging each chunk (a gentle low-pass). Unlike [`waveform_points`], quiet parts of
/// the wave stay quiet, so a phase plot of it is round, not square.
pub fn scope_points(samples: &[f32]) -> Vec<f32> {
    let window = &samples[samples.len() - samples.len() / 4..];
    let points = WAVEFORM_POINTS.min(window.len()).max(1);
    let step = (window.len() / points).max(1);
    window
        .chunks(step)
        .take(points)
        .map(|c| (c.iter().sum::<f32>() / c.len() as f32).clamp(-1.0, 1.0))
        .collect()
}

/// Mean magnitude of each logarithmic band, with a pink-noise equaliser.
/// Values are raw (not normalised): the smoother's sensitivity scales them.
pub fn band_magnitudes(spectrum: &[f32], config: &Config) -> Vec<f32> {
    let bins = spectrum.len();
    let nyquist = config.sample_rate as f32 / 2.0;
    let hz_per_bin = nyquist / bins as f32;
    let low = config.low_freq.max(hz_per_bin);
    let high = config.high_freq.min(nyquist * 0.98).max(low * 2.0);
    let ratio = (high / low).ln();
    let n = config.bands;
    let at = |pos: f32| -> f32 {
        // Linear interpolation between neighbouring bins.
        let p = pos.clamp(0.0, (bins - 1) as f32);
        let i = p.floor() as usize;
        let j = (i + 1).min(bins - 1);
        let t = p - i as f32;
        spectrum[i] * (1.0 - t) + spectrum[j] * t
    };
    (0..n)
        .map(|b| {
            let lo = low * (ratio * b as f32 / n as f32).exp();
            let hi = low * (ratio * (b + 1) as f32 / n as f32).exp();
            let (flo, fhi) = (lo / hz_per_bin, hi / hz_per_bin);
            let value = if fhi - flo < 1.5 {
                at((flo + fhi) / 2.0)
            } else {
                let start = (flo.ceil() as usize).min(bins - 1);
                let end = (fhi.floor() as usize).min(bins - 1).max(start);
                let sum: f32 = spectrum[start..=end].iter().sum();
                sum / (end - start + 1) as f32
            };
            let centre = (lo * hi).sqrt();
            value * (centre / 1000.0).powf(0.6).max(0.05)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(cfg: &Config, freq: f32, amp: f32, frame: usize) -> Vec<f32> {
        (0..cfg.fft_size)
            .map(|i| {
                amp * (2.0 * std::f32::consts::PI * freq * (frame * cfg.fft_size + i) as f32
                    / cfg.sample_rate as f32)
                    .sin()
            })
            .collect()
    }

    fn max(v: &[f32]) -> f32 {
        v.iter().copied().fold(0.0, f32::max)
    }

    #[test]
    fn analyzes_silence_and_tone() {
        let cfg = Config {
            fft_size: 1024,
            bands: 24,
            ..Config::default()
        };
        let silence = vec![0.0; 1024];
        let a = analyze(&silence, &cfg, &mut Smoother::new(24)).unwrap();
        assert_eq!(a.bands.len(), 24);
        assert_eq!(a.caps.len(), 24);
        assert_eq!(a.peak, 0.0);
        assert_eq!(a.rms, 0.0);
        assert!(a.bands.iter().all(|v| *v < 0.01));

        let mut s = Smoother::new(24);
        let mut last = None;
        for f in 0..120 {
            last = Some(analyze(&tone(&cfg, 440.0, 0.5, f), &cfg, &mut s).unwrap());
        }
        let b = last.unwrap();
        assert!(b.rms > 0.3 && b.peak <= 0.51);
        // Autosens brings the loudest band near the top without clipping.
        let top = max(&b.bands);
        assert!(top > 0.6 && top <= 1.0, "max band {top}");
        // The 440 Hz band is the loudest one.
        let loudest = b
            .bands
            .iter()
            .enumerate()
            .max_by(|x, y| x.1.total_cmp(y.1))
            .unwrap()
            .0;
        let ratio = (cfg.high_freq / cfg.low_freq).ln();
        let expected = ((440.0_f32 / cfg.low_freq).ln() / ratio * cfg.bands as f32) as usize;
        assert!(
            loudest.abs_diff(expected) <= 1,
            "loudest {loudest}, expected {expected}"
        );
        assert!(b.caps.iter().zip(&b.bands).all(|(c, v)| c >= v));
        assert!(b.waveform.iter().any(|v| *v > 0.2));
        assert!(b.waveform.iter().any(|v| *v < -0.2));
        assert_eq!(waveform_points(&[0.5; 4096]).len(), WAVEFORM_POINTS);
    }

    #[test]
    fn quiet_and_loud_songs_both_fill_the_screen() {
        let cfg = Config {
            fft_size: 1024,
            bands: 16,
            ..Config::default()
        };
        let top = |amp: f32| {
            let mut s = Smoother::new(16);
            let mut m = 0.0;
            for f in 0..400 {
                m = max(&analyze(&tone(&cfg, 220.0, amp, f), &cfg, &mut s)
                    .unwrap()
                    .bands);
            }
            m
        };
        let (quiet, loud) = (top(0.02), top(0.9));
        assert!(quiet > 0.5 && loud > 0.5, "quiet {quiet}, loud {loud}");
    }

    #[test]
    fn bars_fall_with_gravity_and_caps_hold() {
        let cfg = Config {
            fft_size: 1024,
            bands: 8,
            ..Config::default()
        };
        let mut s = Smoother::new(8);
        for f in 0..60 {
            analyze(&tone(&cfg, 300.0, 0.5, f), &cfg, &mut s).unwrap();
        }
        let up = max(s.values());
        let silence = vec![0.0; 1024];
        let a1 = analyze(&silence, &cfg, &mut s).unwrap();
        let down1 = max(&a1.bands);
        assert!(down1 > 0.5 * up, "fell too fast: {up} -> {down1}");
        assert!(max(&a1.caps) >= down1);
        for _ in 0..120 {
            analyze(&silence, &cfg, &mut s).unwrap();
        }
        assert!(s.values().iter().all(|v| *v < 0.02), "bars did not settle");
        assert!(s.caps().iter().all(|v| *v < 0.05), "caps did not fall");
    }

    #[test]
    fn monstercat_lifts_neighbours() {
        let mut v = vec![0.0, 0.0, 1.0, 0.0, 0.0];
        monstercat(&mut v, 2.0);
        assert_eq!(v, vec![0.25, 0.5, 1.0, 0.5, 0.25]);
    }

    #[test]
    fn rejects_bad_frame_and_non_finite() {
        let cfg = Config::default();
        assert!(analyze(&[0.0; 10], &cfg, &mut Smoother::new(32)).is_err());
        let mut nan = vec![0.0; cfg.fft_size];
        nan[0] = f32::NAN;
        assert!(analyze(&nan, &cfg, &mut Smoother::new(32)).is_err());
    }
}
