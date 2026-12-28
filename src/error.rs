//! Error types for musicvisualizer.

use std::fmt;

/// Errors returned by visualizer components.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisualizerError {
    /// Invalid configuration value.
    Config(String),
    /// Invalid audio frame or FFT size.
    Signal(String),
    /// Audio capture or rendering backend is not yet available.
    Backend(String),
}

impl fmt::Display for VisualizerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(msg) => write!(f, "configuration error: {msg}"),
            Self::Signal(msg) => write!(f, "signal error: {msg}"),
            Self::Backend(msg) => write!(f, "backend error: {msg}"),
        }
    }
}

impl std::error::Error for VisualizerError {}
