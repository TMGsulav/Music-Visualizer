//! Mode definitions and backend-independent frame projection.

use std::fmt;
use std::str::FromStr;

use crate::config::Config;
use crate::dsp::Analysis;
use crate::error::VisualizerError;

/// Supported visualization modes (TRD §4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Vertical frequency spectrum bars.
    SpectrumBars,
    /// Spectrum bars growing up and down from the middle (with a dim reflection).
    SpectrumMirror,
    /// Time-domain waveform.
    Waveform,
    /// Circular radial spectrum.
    CircularSpectrum,
    /// Single calm pulse driven by overall loudness.
    MinimalPulse,
}

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::SpectrumBars => "spectrum_bars",
            Self::SpectrumMirror => "spectrum_mirror",
            Self::Waveform => "waveform",
            Self::CircularSpectrum => "circular_spectrum",
            Self::MinimalPulse => "minimal_pulse",
        };
        f.write_str(s)
    }
}

impl FromStr for Mode {
    type Err = VisualizerError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "spectrum_bars" => Ok(Self::SpectrumBars),
            "spectrum_mirror" => Ok(Self::SpectrumMirror),
            "waveform" => Ok(Self::Waveform),
            "circular_spectrum" => Ok(Self::CircularSpectrum),
            "minimal_pulse" => Ok(Self::MinimalPulse),
            other => Err(VisualizerError::Config(format!("unknown mode: {other}"))),
        }
    }
}

/// Normalized visual primitives ready for any rendering backend.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderFrame {
    /// Active mode.
    pub mode: Mode,
    /// Values in `[0.0, 1.0]`: bar heights, radial amplitudes, waveform points, or pulse.
    pub values: Vec<f32>,
    /// Peak caps for the bar modes (empty otherwise).
    pub caps: Vec<f32>,
    /// Overall frame loudness in `[0.0, 1.0]`.
    pub level: f32,
}

/// Project an `Analysis` into backend-independent visual primitives.
pub fn project(analysis: &Analysis, config: &Config) -> RenderFrame {
    let level = ((20.0 * analysis.rms.max(1e-9).log10() - config.min_db)
        / (config.max_db - config.min_db))
        .clamp(0.0, 1.0);
    let values = match config.mode {
        Mode::SpectrumBars | Mode::SpectrumMirror | Mode::CircularSpectrum => {
            analysis.bands.clone()
        }
        // Map signed [-1, 1] samples to [0, 1] with silence at 0.5.
        Mode::Waveform => analysis
            .waveform
            .iter()
            .map(|s| ((s + 1.0) / 2.0).clamp(0.0, 1.0))
            .collect(),
        Mode::MinimalPulse => vec![level],
    };
    let caps = match config.mode {
        Mode::SpectrumBars | Mode::SpectrumMirror => analysis.caps.clone(),
        _ => Vec::new(),
    };
    RenderFrame {
        mode: config.mode,
        values,
        caps,
        level,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dsp::Analysis;

    fn analysis() -> Analysis {
        Analysis {
            bands: vec![0.1, 0.5, 0.9],
            caps: vec![0.2, 0.6, 0.9],
            waveform: vec![-1.0, 0.0, 0.5],
            peak: 0.9,
            rms: 0.2,
        }
    }

    #[test]
    fn selects_values_per_mode() {
        let mut cfg = Config {
            bands: 3,
            ..Config::default()
        };
        cfg.mode = Mode::SpectrumBars;
        assert_eq!(project(&analysis(), &cfg).values, vec![0.1, 0.5, 0.9]);
        assert_eq!(project(&analysis(), &cfg).caps, vec![0.2, 0.6, 0.9]);
        cfg.mode = Mode::SpectrumMirror;
        assert_eq!(project(&analysis(), &cfg).values, vec![0.1, 0.5, 0.9]);
        cfg.mode = Mode::Waveform;
        assert_eq!(project(&analysis(), &cfg).values, vec![0.0, 0.5, 0.75]);
        assert!(project(&analysis(), &cfg).caps.is_empty());
        cfg.mode = Mode::CircularSpectrum;
        assert_eq!(project(&analysis(), &cfg).values, vec![0.1, 0.5, 0.9]);
        cfg.mode = Mode::MinimalPulse;
        assert_eq!(project(&analysis(), &cfg).values.len(), 1);
    }

    #[test]
    fn parses_all_modes() {
        for mode in [
            "spectrum_bars",
            "spectrum_mirror",
            "waveform",
            "circular_spectrum",
            "minimal_pulse",
        ] {
            assert_eq!(Mode::from_str(mode).unwrap().to_string(), mode);
        }
        assert!(Mode::from_str("cava").is_err());
    }
}
