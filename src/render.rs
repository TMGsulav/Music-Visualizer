//! Mode definitions and backend-independent frame projection.

use std::fmt;
use std::str::FromStr;

use crate::config::Config;
use crate::dsp::Analysis;
use crate::error::VisualizerError;

/// Supported visualization modes. The last seven are terminal versions of example
/// shaders of bradleybauer/music_visualizer (see [`crate::scenes`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Vertical frequency spectrum bars.
    SpectrumBars,
    /// Spectrum bars growing up and down from the middle (with a dim reflection).
    SpectrumMirror,
    /// Time-domain waveform.
    Waveform,
    /// A grid of dots lit by the waveform, with a trail (after `retrowave`).
    Retro,
    /// A spinning star of spiral waves from the spectrum (after `star`).
    Star,
    /// The spectrum scrolling by over time (after `spectrogram`).
    Spectrogram,
    /// The waveform against itself a moment later: a noisy ring (phase scope).
    Ring,
    /// Wavy rings growing out of the middle, shaped by the waveform.
    Ripples,
    /// Spectrum lines with fading ghosts of the last frames.
    Peaks,
    /// The spectrum's last moments as a 3D landscape (after `fftPlane`).
    Terrain,
}

/// Every mode, in the order the `m` key cycles them.
pub const ALL: [Mode; 10] = [
    Mode::SpectrumBars,
    Mode::SpectrumMirror,
    Mode::Waveform,
    Mode::Retro,
    Mode::Star,
    Mode::Spectrogram,
    Mode::Ring,
    Mode::Ripples,
    Mode::Peaks,
    Mode::Terrain,
];

impl fmt::Display for Mode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Self::SpectrumBars => "spectrum_bars",
            Self::SpectrumMirror => "spectrum_mirror",
            Self::Waveform => "waveform",
            Self::Retro => "retro",
            Self::Star => "star",
            Self::Spectrogram => "spectrogram",
            Self::Ring => "ring",
            Self::Ripples => "ripples",
            Self::Peaks => "peaks",
            Self::Terrain => "terrain",
        };
        f.write_str(s)
    }
}

impl FromStr for Mode {
    type Err = VisualizerError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            // The old circle and pulse modes were replaced; old configs keep working.
            "circular_spectrum" => Ok(Self::Star),
            "minimal_pulse" => Ok(Self::Ring),
            other => ALL
                .iter()
                .copied()
                .find(|m| m.to_string() == other)
                .ok_or_else(|| VisualizerError::Config(format!("unknown mode: {other}"))),
        }
    }
}

/// Normalized visual primitives ready for any rendering backend.
#[derive(Debug, Clone, PartialEq)]
pub struct RenderFrame {
    /// Active mode.
    pub mode: Mode,
    /// Values in `[0.0, 1.0]`: bar heights, or waveform points (silence at 0.5).
    pub values: Vec<f32>,
    /// Peak caps for the bar modes (empty otherwise).
    pub caps: Vec<f32>,
    /// Overall frame loudness in `[0.0, 1.0]`.
    pub level: f32,
    /// Spectrum bands in `[0.0, 1.0]` (every mode).
    pub bands: Vec<f32>,
    /// Signed waveform points in `[-1.0, 1.0]`, averaged (every mode).
    pub wave: Vec<f32>,
}

impl RenderFrame {
    /// A frame for `mode` with the same data in every field (tests, demos).
    pub fn simple(mode: Mode, values: Vec<f32>, level: f32) -> Self {
        Self {
            mode,
            caps: Vec::new(),
            level,
            bands: values.clone(),
            wave: values.iter().map(|v| v * 2.0 - 1.0).collect(),
            values,
        }
    }
}

/// Project an `Analysis` into backend-independent visual primitives.
pub fn project(analysis: &Analysis, config: &Config) -> RenderFrame {
    let level = ((20.0 * analysis.rms.max(1e-9).log10() - config.min_db)
        / (config.max_db - config.min_db))
        .clamp(0.0, 1.0);
    let values = match config.mode {
        // Map signed [-1, 1] samples to [0, 1] with silence at 0.5.
        Mode::Waveform => analysis
            .waveform
            .iter()
            .map(|s| ((s + 1.0) / 2.0).clamp(0.0, 1.0))
            .collect(),
        _ => analysis.bands.clone(),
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
        bands: analysis.bands.clone(),
        wave: analysis.scope.clone(),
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
            scope: vec![-0.5, 0.0, 0.25],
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
        cfg.mode = Mode::Waveform;
        assert_eq!(project(&analysis(), &cfg).values, vec![0.0, 0.5, 0.75]);
        assert!(project(&analysis(), &cfg).caps.is_empty());
        cfg.mode = Mode::Star;
        let f = project(&analysis(), &cfg);
        assert_eq!(f.bands, vec![0.1, 0.5, 0.9]);
        assert_eq!(f.wave, vec![-0.5, 0.0, 0.25]);
    }

    #[test]
    fn parses_all_modes_and_old_names() {
        for mode in ALL {
            assert_eq!(Mode::from_str(&mode.to_string()).unwrap(), mode);
        }
        assert_eq!(Mode::from_str("circular_spectrum").unwrap(), Mode::Star);
        assert_eq!(Mode::from_str("minimal_pulse").unwrap(), Mode::Ring);
        assert!(Mode::from_str("cava").is_err());
    }
}
