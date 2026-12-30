//! CLI for musicvisualizer.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use musicvisualizer::app::{self, Options};
#[cfg(target_os = "linux")]
use musicvisualizer::beam::Layout;
use musicvisualizer::config::{Config, DEFAULT_CONFIG};
use musicvisualizer::dsp::{analyze, Smoother};
use musicvisualizer::error::VisualizerError;
#[cfg(target_os = "linux")]
use musicvisualizer::gpu::{self, GpuOptions, Surface};
use musicvisualizer::render::project;

fn usage() -> &'static str {
    "\
musicvisualizer - GPU and terminal music visualizer with synced lyrics
usage: musicvisualizer [--config <path>] [command] [options]

commands:
  run        (default) live visualizer in the terminal, with the lyrics of what is
             playing underneath (any MPRIS player: Spotify, browsers, mpv, ...)
  lyrics     lyrics only, full screen, karaoke style
  lyrics --dump   print the lyrics of the playing track (LRC) and exit
  window     GPU visualizer window (glowing beams)
  desktop    GPU visualizer on the desktop: a click-through strip along the bottom,
             under the windows (Wayland compositors with layer-shell: Hyprland, Sway, ...)
  demo       synthesize a test tone and exercise the DSP pipeline
  config     print the default configuration
  version    show version

run options:
  --mode <spectrum_bars|spectrum_mirror|waveform|retro|star|spectrogram|ring|ripples|peaks|terrain>
  --no-lyrics              visualizer only
  --art <auto|kitty|blocks|off>   the cover: a real picture (kitty, Ghostty, WezTerm),
                           half blocks (any true-colour terminal) or none; default auto
  --text <big|normal>      lyrics and title size (big needs kitty 0.40+); default: big
                           in kitty
  --capture <auto|pipewire|pulse>
  --theme <file>           palette (key=#rrggbb) or pywal colors.json; default:
                           ~/.config/musicvisualizer/palette, else ~/.cache/wal/colors.json
  --stdin                  read raw f32le stereo audio from stdin
  --frames <n>             exit after n ticks (testing)
  --no-status              no key hint line

window / desktop options:
  --layout <beams|scope|mirror|ring>   (default: window beams, desktop scope; keys in the
                                        window: m / Tab next, f fullscreen, q / Esc quit)
  --height <px>            desktop strip height (default 280)
  --capture, --theme, --stdin, --frames   as for run

keys (terminal): m next mode, v bars on/off, l lyrics on/off, a cover on/off,
  b big / normal text, + / - lyrics earlier / later, 0 reset, q quit

Lyrics come from a .lrc file next to a local song, the cache
(~/.cache/musicvisualizer/lyrics) or LRCLIB (lrclib.net; only artist, title, album and
length are sent). The beams are a Rust port of bradleybauer/music_visualizer (GPL-3.0).

config search: --config, $XDG_CONFIG_HOME/musicvisualizer/config,
               ~/.config/musicvisualizer/config
"
}

/// Locate the configuration file (explicit path must exist).
fn load_config(explicit: Option<PathBuf>) -> Result<Config, VisualizerError> {
    if let Some(path) = explicit {
        return Config::load(&path);
    }
    let mut candidates = Vec::new();
    if let Some(dir) = musicvisualizer::sys::config_home() {
        candidates.push(dir.join("musicvisualizer/config"));
    }
    match candidates.iter().find(|p| Path::new(p).is_file()) {
        Some(path) => Config::load(path),
        None => Ok(Config::default()),
    }
}

fn need<'a>(
    it: &mut impl Iterator<Item = &'a String>,
    flag: &str,
) -> Result<String, VisualizerError> {
    it.next()
        .cloned()
        .ok_or_else(|| VisualizerError::Config(format!("{flag} requires a value")))
}

fn run(args: &[String]) -> Result<String, VisualizerError> {
    let mut config_path: Option<PathBuf> = None;
    let (mut mode, mut capture, mut theme) = (None, None, None);
    let (mut layout, mut height) = (None, 280u32);
    let (mut stdin, mut frames, mut show_status) = (false, None, true);
    let (mut lyrics, mut dump) = (true, false);
    let mut art = musicvisualizer::art::Protocol::detect();
    let mut big = app::text_sizing();
    let mut positional: Vec<String> = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--config" => config_path = Some(PathBuf::from(need(&mut iter, arg)?)),
            "--mode" => mode = Some(need(&mut iter, arg)?),
            "--layout" => layout = Some(need(&mut iter, arg)?),
            "--height" => {
                height = need(&mut iter, arg)?
                    .parse::<u32>()
                    .ok()
                    .filter(|h| (40..=2000).contains(h))
                    .ok_or_else(|| VisualizerError::Config("--height requires 40..2000".into()))?
            }
            "--capture" => capture = Some(need(&mut iter, arg)?),
            "--theme" => theme = Some(PathBuf::from(need(&mut iter, arg)?)),
            "--stdin" => stdin = true,
            "--no-status" => show_status = false,
            "--no-lyrics" => lyrics = false,
            "--dump" => dump = true,
            "--art" => {
                let v = need(&mut iter, arg)?;
                art = musicvisualizer::art::Protocol::parse(&v).ok_or_else(|| {
                    VisualizerError::Config(format!(
                        "unknown --art: {v} (auto, kitty, blocks, off)"
                    ))
                })?
            }
            "--text" => {
                big = match need(&mut iter, arg)?.as_str() {
                    "big" => true,
                    "normal" => false,
                    v => {
                        return Err(VisualizerError::Config(format!(
                            "unknown --text: {v} (big, normal)"
                        )))
                    }
                }
            }
            "--frames" => {
                frames =
                    Some(need(&mut iter, arg)?.parse::<u64>().map_err(|_| {
                        VisualizerError::Config("--frames requires a number".into())
                    })?)
            }
            "--help" | "-h" => return Ok(usage().into()),
            s if s.starts_with('-') => {
                return Err(VisualizerError::Config(format!("unknown option: {s}")));
            }
            s => positional.push(s.into()),
        }
    }
    match positional.first().map(String::as_str) {
        Some("version") => Ok(format!("musicvisualizer {}", env!("CARGO_PKG_VERSION"))),
        Some("lyrics") if dump => {
            let np = musicvisualizer::player::Reader::new()
                .read()
                .ok_or_else(|| VisualizerError::Backend("nothing is playing".into()))?;
            let (artist, title) = musicvisualizer::lyrics::clean(&np.artist, &np.title);
            let mut text = format!("# {artist} — {title}\n");
            match musicvisualizer::lyrics::find(&np).map_err(VisualizerError::Backend)? {
                None => {
                    return Err(VisualizerError::Backend(format!(
                        "no lyrics found for {artist} — {title}"
                    )))
                }
                Some(l) => {
                    text.push_str(&format!("# source: {}\n", l.source));
                    for (ms, line) in &l.synced {
                        text.push_str(&format!(
                            "[{:02}:{:02}.{:02}] {line}\n",
                            ms / 60_000,
                            ms / 1000 % 60,
                            ms % 1000 / 10
                        ));
                    }
                    for line in &l.plain {
                        text.push_str(line);
                        text.push('\n');
                    }
                    if l.instrumental {
                        text.push_str("(instrumental)\n");
                    }
                }
            }
            Ok(text.trim_end().into())
        }
        Some("lyrics") => {
            app::run(Options {
                config: Config::default(),
                stdin: false,
                frames,
                theme,
                show_status,
                lyrics: true,
                visualizer: false,
                art,
                big,
            })?;
            Ok(String::new())
        }
        Some("config") => Ok(DEFAULT_CONFIG.trim_end().into()),
        #[cfg(not(target_os = "linux"))]
        Some("window" | "desktop") => {
            let _ = (layout, height);
            Err(VisualizerError::Backend(
                "the GPU window and desktop layer need Linux (Wayland); run \
                 `musicvisualizer` for the terminal visualizer"
                    .into(),
            ))
        }
        #[cfg(target_os = "linux")]
        Some(kind @ ("window" | "desktop")) => {
            let mut cfg = load_config(config_path)?;
            if let Some(c) = capture {
                cfg.capture = c.parse()?;
            }
            let layout = match layout.as_deref() {
                // The desktop strip shows one beam (the waveform); the window starts with both.
                None if kind == "desktop" => Layout::Scope,
                None => Layout::Beams,
                Some(l) => Layout::parse(l).ok_or_else(|| {
                    VisualizerError::Config(format!(
                        "unknown layout: {l} (beams, scope, mirror, ring)"
                    ))
                })?,
            };
            let surface = if kind == "window" {
                Surface::Window
            } else {
                Surface::Desktop(height)
            };
            let drawn = gpu::run(GpuOptions {
                surface,
                layout,
                config: cfg,
                theme,
                stdin,
                frames,
            })?;
            Ok(format!("drew {drawn} frames"))
        }
        Some("demo") => {
            let cfg = load_config(config_path)?;
            let mut smoother = Smoother::new(cfg.bands);
            let mut summary = Vec::new();
            for frame in 0..3 {
                let samples: Vec<f32> = (0..cfg.fft_size)
                    .map(|i| {
                        0.5 * (2.0
                            * std::f32::consts::PI
                            * 440.0
                            * (frame * cfg.fft_size + i) as f32
                            / cfg.sample_rate as f32)
                            .sin()
                    })
                    .collect();
                let analysis = analyze(&samples, &cfg, &mut smoother)?;
                let rendered = project(&analysis, &cfg);
                let max = rendered.values.iter().copied().fold(0.0_f32, f32::max);
                summary.push(format!(
                    "frame {}: mode={} level={:.3} peak={:.3} max_value={:.3}",
                    frame + 1,
                    rendered.mode,
                    rendered.level,
                    analysis.peak,
                    max
                ));
            }
            Ok(summary.join("\n"))
        }
        Some("run") | None => {
            let mut cfg = load_config(config_path)?;
            if let Some(m) = mode {
                cfg.mode = m.parse()?;
            }
            if let Some(c) = capture {
                cfg.capture = c.parse()?;
            }
            cfg.validate()?;
            app::run(Options {
                config: cfg,
                stdin,
                frames,
                theme,
                show_status,
                lyrics,
                visualizer: true,
                art,
                big,
            })?;
            Ok(String::new())
        }
        Some(other) => Err(VisualizerError::Config(format!(
            "unknown command: {other}\n{}",
            usage()
        ))),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(output) => {
            if !output.is_empty() {
                println!("{output}");
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("musicvisualizer: {err}");
            ExitCode::FAILURE
        }
    }
}
