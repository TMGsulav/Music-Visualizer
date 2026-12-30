//! Configuration for musicvisualizer (simple `key = value` format).

use std::fs;
use std::path::Path;
use std::str::FromStr;

use crate::capture::Backend;
use crate::error::VisualizerError;
use crate::render::Mode;

/// Default configuration written for new users.
pub const DEFAULT_CONFIG: &str = "\
# musicvisualizer configuration
# spectrum_bars | spectrum_mirror | waveform | retro | star | spectrogram | ring | ripples | peaks | terrain
mode = spectrum_bars
fft_size = 2048
sample_rate = 48000
# frequency bands analysed (the screen shows as many bars as fit)
bands = 64
refresh_hz = 60
# frequency range shown, in Hz
low_freq = 50
high_freq = 12000
# 0 = jumpy, 0.9 = very smooth
noise_reduction = 0.77
# how fast bars fall (0 = no gravity)
gravity = 1.0
# neighbour smoothing (1 = off, 1.5 = soft hills)
monstercat = 1.5
# automatic sensitivity; sensitivity multiplies the gain
autosens = true
sensitivity = 1.0
# loudness range (the music level), in dBFS
min_db = -60.0
max_db = -12.0
# auto | pipewire | pulse
capture = auto
";

/// Validated visualizer settings.
#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    /// FFT window size (power of two).
    pub fft_size: usize,
    /// Audio sample rate in Hz.
    pub sample_rate: u32,
    /// Number of analysed bands for spectrum modes.
    pub bands: usize,
    /// Active visualization mode.
    pub mode: Mode,
    /// Maximum frames per second.
    pub refresh_hz: u32,
    /// Lowest frequency shown (Hz).
    pub low_freq: f32,
    /// Highest frequency shown (Hz).
    pub high_freq: f32,
    /// Integral noise reduction in `[0.0, 1.0)`.
    pub noise_reduction: f32,
    /// Gravity of falling bars (0 disables it).
    pub gravity: f32,
    /// Monstercat neighbour smoothing factor (<= 1 disables it).
    pub monstercat: f32,
    /// Automatic sensitivity.
    pub autosens: bool,
    /// Gain multiplier.
    pub sensitivity: f32,
    /// Lower dB bound of the pulse level.
    pub min_db: f32,
    /// Upper dB bound of the pulse level.
    pub max_db: f32,
    /// Audio capture backend.
    pub capture: Backend,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            fft_size: 2048,
            sample_rate: 48000,
            bands: 64,
            mode: Mode::SpectrumBars,
            refresh_hz: 60,
            low_freq: 50.0,
            high_freq: 12000.0,
            noise_reduction: 0.77,
            gravity: 1.0,
            monstercat: 1.5,
            autosens: true,
            sensitivity: 1.0,
            min_db: -60.0,
            max_db: -12.0,
            capture: Backend::Auto,
        }
    }
}

fn num<T: FromStr>(key: &str, value: &str) -> Result<T, VisualizerError> {
    value
        .parse()
        .map_err(|_| VisualizerError::Config(format!("invalid {key}")))
}

impl Config {
    /// Load and validate a configuration file.
    pub fn load(path: &Path) -> Result<Self, VisualizerError> {
        let text = fs::read_to_string(path)
            .map_err(|e| VisualizerError::Config(format!("{}: {e}", path.display())))?;
        Self::parse(&text)
    }

    /// Parse and validate configuration text.
    pub fn parse(text: &str) -> Result<Self, VisualizerError> {
        let mut cfg = Self::default();
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                return Err(VisualizerError::Config(format!("invalid line: {line}")));
            };
            let (key, value) = (key.trim(), value.trim());
            match key {
                "fft_size" => cfg.fft_size = num(key, value)?,
                "sample_rate" => cfg.sample_rate = num(key, value)?,
                "bands" => cfg.bands = num(key, value)?,
                "mode" => cfg.mode = value.parse()?,
                "refresh_hz" => cfg.refresh_hz = num(key, value)?,
                "low_freq" => cfg.low_freq = num(key, value)?,
                "high_freq" => cfg.high_freq = num(key, value)?,
                // "smoothing" is the name older configs used.
                "noise_reduction" | "smoothing" => cfg.noise_reduction = num(key, value)?,
                "gravity" => cfg.gravity = num(key, value)?,
                "monstercat" => cfg.monstercat = num(key, value)?,
                "autosens" => cfg.autosens = num(key, value)?,
                "sensitivity" => cfg.sensitivity = num(key, value)?,
                "min_db" => cfg.min_db = num(key, value)?,
                "max_db" => cfg.max_db = num(key, value)?,
                "capture" => cfg.capture = value.parse()?,
                _ => return Err(VisualizerError::Config(format!("unknown option: {key}"))),
            }
        }
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validate cross-field constraints.
    pub fn validate(&self) -> Result<(), VisualizerError> {
        let bad = |m: &str| Err(VisualizerError::Config(m.into()));
        if !crate::fft::is_power_of_two(self.fft_size) || self.fft_size < 64 {
            return bad("fft_size must be a power of two >= 64");
        }
        if self.sample_rate == 0 {
            return bad("sample_rate must be positive");
        }
        if self.bands == 0 || self.bands > self.fft_size / 2 {
            return bad("bands must be in 1..=fft_size/2");
        }
        if self.refresh_hz == 0 || self.refresh_hz > 240 {
            return bad("refresh_hz must be in 1..=240");
        }
        if !(0.0..1.0).contains(&self.noise_reduction) {
            return bad("noise_reduction must be in [0.0, 1.0)");
        }
        if !self.low_freq.is_finite()
            || !self.high_freq.is_finite()
            || self.low_freq <= 0.0
            || self.low_freq >= self.high_freq
        {
            return bad("low_freq must be positive and below high_freq");
        }
        if !(0.0..=10.0).contains(&self.gravity) {
            return bad("gravity must be in [0, 10]");
        }
        if !(0.0..=10.0).contains(&self.monstercat) {
            return bad("monstercat must be in [0, 10]");
        }
        if !(self.sensitivity > 0.0 && self.sensitivity <= 100.0) {
            return bad("sensitivity must be in (0, 100]");
        }
        if !self.min_db.is_finite() || !self.max_db.is_finite() || self.min_db >= self.max_db {
            return bad("min_db must be less than max_db");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_default_config() {
        let cfg = Config::parse(DEFAULT_CONFIG).unwrap();
        assert_eq!(cfg.fft_size, 2048);
        assert_eq!(cfg.mode, Mode::SpectrumBars);
        assert_eq!(cfg.capture, Backend::Auto);
        assert_eq!(cfg, Config::default());
    }

    #[test]
    fn accepts_old_smoothing_key() {
        let cfg = Config::parse("smoothing = 0.5\n").unwrap();
        assert_eq!(cfg.noise_reduction, 0.5);
    }

    #[test]
    fn rejects_bad_values() {
        assert!(Config::parse("fft_size = 100\n").is_err());
        assert!(Config::parse("refresh_hz = 0\n").is_err());
        assert!(Config::parse("smoothing = 1.0\n").is_err());
        assert!(Config::parse("max_db = -70\n").is_err());
        assert!(Config::parse("unknown = 1\n").is_err());
        assert!(Config::parse("capture = alsa\n").is_err());
        assert!(Config::parse("bands = 2000\n").is_err());
        assert!(Config::parse("low_freq = 20000\n").is_err());
        assert!(Config::parse("autosens = maybe\n").is_err());
    }
}
