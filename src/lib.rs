//! musicvisualizer: a GPU and terminal music visualizer for Linux, with synced lyrics.
//!
//! Layers, from input to output:
//!
//! * [`capture`] – PipeWire / pipewire-pulse capture on its own thread;
//! * [`fft`], [`dsp`] – std-only signal processing;
//! * [`render`] – backend-independent frame projection for the four modes;
//! * [`term`], [`scenes`] – ANSI true-colour terminal renderer: bars, mirror, waveform and
//!   seven shader-style scenes (after bradleybauer/music_visualizer's examples);
//! * [`theme`] – live palette (own palette file or pywal colours);
//! * [`app`] – the live loop tying them together;
//! * [`player`], [`lyrics`], [`lyricsview`] – the playing track (MPRIS via playerctl),
//!   its lyrics (local .lrc, cache, LRCLIB) and drawing them in the terminal;
//! * [`art`], [`nowview`] – the cover (kitty pictures or half blocks) and the
//!   "now playing" card;
//! * [`beam`], [`gpu`] – the GPU beam visualizer (window and desktop layer), a port of
//!   bradleybauer/music_visualizer.

pub mod app;
pub mod art;
pub mod beam;
pub mod capture;
pub mod config;
pub mod dsp;
pub mod error;
pub mod fft;
#[cfg(target_os = "linux")]
pub mod gpu;
pub mod lyrics;
pub mod lyricsview;
pub mod nowview;
pub mod player;
pub mod render;
pub mod scenes;
pub mod sys;
pub mod term;
pub mod theme;
