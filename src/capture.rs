//! Audio capture from PipeWire, decoupled from rendering.
//!
//! Capture runs on its own thread and feeds a shared [`SampleBuffer`]; the
//! renderer only reads the newest samples. Two backends are supported:
//!
//! * `pipewire` – native `pw-record` capturing the default sink monitor;
//! * `pulse` – `parec` against `@DEFAULT_MONITOR@` (works through
//!   pipewire-pulse or a real PulseAudio server).
//!
//! If the capture tool exits (device change, server restart) it is restarted
//! after a short delay; with `auto`, a backend that produced no audio is
//! skipped in favour of the next one.
//!
//! On Windows, [`Capture::system`] records what the speakers play (WASAPI loopback,
//! through `cpal`) instead.

use std::collections::VecDeque;
use std::fmt;
use std::io::{ErrorKind, Read};
use std::process::{Child, Command, Stdio};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::error::VisualizerError;

/// Channels requested from the capture tools (downmixed to mono).
pub const CHANNELS: usize = 2;

/// Lock a mutex, recovering the data if another thread panicked.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Audio capture backend selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// Try PipeWire first, then the PulseAudio-compatible tool.
    Auto,
    /// Native PipeWire (`pw-record`).
    PipeWire,
    /// PulseAudio protocol (`parec`, e.g. via pipewire-pulse).
    Pulse,
}

impl fmt::Display for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Auto => "auto",
            Self::PipeWire => "pipewire",
            Self::Pulse => "pulse",
        })
    }
}

impl FromStr for Backend {
    type Err = VisualizerError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "auto" => Ok(Self::Auto),
            "pipewire" => Ok(Self::PipeWire),
            "pulse" => Ok(Self::Pulse),
            other => Err(VisualizerError::Config(format!(
                "unknown capture backend: {other} (expected auto, pipewire or pulse)"
            ))),
        }
    }
}

/// A capture program and its arguments. It must write interleaved
/// little-endian f32 stereo frames to stdout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureCommand {
    /// Executable name or path.
    pub program: String,
    /// Arguments.
    pub args: Vec<String>,
}

impl CaptureCommand {
    /// Commands to try, in order, for a backend.
    pub fn for_backend(backend: Backend, sample_rate: u32) -> Vec<CaptureCommand> {
        let pipewire = CaptureCommand {
            program: "pw-record".into(),
            args: vec![
                "--rate".into(),
                sample_rate.to_string(),
                "--channels".into(),
                CHANNELS.to_string(),
                "--format".into(),
                "f32".into(),
                "-P".into(),
                "{ stream.capture.sink = true }".into(),
                "-".into(),
            ],
        };
        let pulse = CaptureCommand {
            program: "parec".into(),
            args: vec![
                "--raw".into(),
                "--format=float32le".into(),
                format!("--rate={sample_rate}"),
                format!("--channels={CHANNELS}"),
                "--device=@DEFAULT_MONITOR@".into(),
                "--client-name=musicvisualizer".into(),
            ],
        };
        match backend {
            Backend::Auto => vec![pipewire, pulse],
            Backend::PipeWire => vec![pipewire],
            Backend::Pulse => vec![pulse],
        }
    }
}

/// Decode interleaved little-endian f32 frames and average channels to mono.
///
/// Bytes that do not form a complete frame are ignored; non-finite samples
/// are treated as silence.
pub fn downmix_f32le(bytes: &[u8], channels: usize) -> Vec<f32> {
    let channels = channels.max(1);
    bytes
        .chunks_exact(4 * channels)
        .map(|frame| {
            let sum: f32 = frame
                .as_chunks::<4>()
                .0
                .iter()
                .map(|b| {
                    let v = f32::from_le_bytes(*b);
                    if v.is_finite() {
                        v
                    } else {
                        0.0
                    }
                })
                .sum();
            (sum / channels as f32).clamp(-1.0, 1.0)
        })
        .collect()
}

/// Bounded buffer of the most recent mono samples shared between threads.
#[derive(Debug)]
pub struct SampleBuffer {
    samples: Mutex<VecDeque<f32>>,
    capacity: usize,
    written: AtomicU64,
}

impl SampleBuffer {
    /// Create a buffer keeping at most `capacity` samples.
    pub fn new(capacity: usize) -> Self {
        Self {
            samples: Mutex::new(VecDeque::with_capacity(capacity)),
            capacity: capacity.max(1),
            written: AtomicU64::new(0),
        }
    }

    /// Append samples, discarding the oldest when full.
    pub fn push(&self, data: &[f32]) {
        let mut q = lock(&self.samples);
        for &s in data {
            if q.len() == self.capacity {
                q.pop_front();
            }
            q.push_back(s);
        }
        self.written.fetch_add(data.len() as u64, Ordering::Release);
    }

    /// Total number of samples ever pushed (used to detect new audio).
    pub fn written(&self) -> u64 {
        self.written.load(Ordering::Acquire)
    }

    /// The newest `n` samples, oldest first, or `None` if fewer are buffered.
    pub fn latest(&self, n: usize) -> Option<Vec<f32>> {
        let q = lock(&self.samples);
        if q.len() < n {
            return None;
        }
        Some(q.iter().skip(q.len() - n).copied().collect())
    }
}

/// Read raw f32 stereo audio from `reader` into `buffer` until EOF or stop.
/// `on_first_data` runs once, when the first bytes arrive. Returns the number
/// of bytes read.
pub fn pump<R: Read>(
    reader: &mut R,
    buffer: &SampleBuffer,
    stop: &AtomicBool,
    mut on_first_data: impl FnMut(),
) -> u64 {
    let frame = 4 * CHANNELS;
    let mut chunk = vec![0u8; 8192];
    let mut carry: Vec<u8> = Vec::with_capacity(8192 + frame);
    let mut total = 0u64;
    while !stop.load(Ordering::Relaxed) {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if total == 0 {
                    on_first_data();
                }
                total += n as u64;
                carry.extend_from_slice(&chunk[..n]);
                let usable = carry.len() / frame * frame;
                buffer.push(&downmix_f32le(&carry[..usable], CHANNELS));
                carry.drain(..usable);
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    total
}

/// A running capture thread.
#[derive(Debug)]
pub struct Capture {
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
    status: Arc<Mutex<String>>,
    handle: Option<JoinHandle<()>>,
    /// Supervised child processes always end once killed, so the thread can
    /// be joined; reader threads (stdin) may block and are detached instead.
    supervised: bool,
    /// Sample rate of the device when the capture picks it (0: the requested rate).
    rate: Arc<AtomicU32>,
}

impl Capture {
    /// Supervise external capture commands, restarting them if they exit.
    pub fn start(
        commands: Vec<CaptureCommand>,
        buffer: Arc<SampleBuffer>,
    ) -> Result<Self, VisualizerError> {
        if commands.is_empty() {
            return Err(VisualizerError::Backend("no capture command".into()));
        }
        let stop = Arc::new(AtomicBool::new(false));
        let child = Arc::new(Mutex::new(None));
        let status = Arc::new(Mutex::new("starting capture".to_string()));
        let handle = {
            let (stop, child, status) = (stop.clone(), child.clone(), status.clone());
            thread::Builder::new()
                .name("mv-capture".into())
                .spawn(move || supervise(&commands, &buffer, &stop, &child, &status))
                .map_err(|e| VisualizerError::Backend(format!("capture thread: {e}")))?
        };
        Ok(Self {
            stop,
            child,
            status,
            handle: Some(handle),
            supervised: true,
            rate: Arc::new(AtomicU32::new(0)),
        })
    }

    /// Read audio from an arbitrary reader (e.g. stdin) on a capture thread.
    pub fn from_reader<R: Read + Send + 'static>(
        mut reader: R,
        buffer: Arc<SampleBuffer>,
        label: &str,
    ) -> Result<Self, VisualizerError> {
        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(format!("capturing from {label}")));
        let handle = {
            let (stop, status) = (stop.clone(), status.clone());
            thread::Builder::new()
                .name("mv-capture".into())
                .spawn(move || {
                    pump(&mut reader, &buffer, &stop, || {});
                    *lock(&status) = "input ended".into();
                })
                .map_err(|e| VisualizerError::Backend(format!("capture thread: {e}")))?
        };
        Ok(Self {
            stop,
            child: Arc::new(Mutex::new(None)),
            status,
            handle: Some(handle),
            supervised: false,
            rate: Arc::new(AtomicU32::new(0)),
        })
    }

    /// The device's sample rate, when the capture uses the device's own rate.
    pub fn rate(&self) -> Option<u32> {
        Some(self.rate.load(Ordering::Acquire)).filter(|r| *r > 0)
    }

    /// Human-readable capture status.
    pub fn status(&self) -> String {
        lock(&self.status).clone()
    }

    /// Stop capturing and wait for the capture thread.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.kill_child();
        if let Some(handle) = self.handle.take() {
            if self.supervised || handle.is_finished() {
                let _ = handle.join();
            }
        }
        // The supervisor may have stored a new child just before stopping.
        self.kill_child();
    }

    fn kill_child(&self) {
        if let Some(mut child) = lock(&self.child).take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(windows)]
impl Capture {
    /// Record what Windows plays (the default output device, WASAPI loopback). Follows
    /// device changes: when the stream fails it is opened again on the new default.
    pub fn system(buffer: Arc<SampleBuffer>) -> Result<Self, VisualizerError> {
        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new("starting capture".to_string()));
        // The device's own rate, known before the first frame (the bands need it).
        let first = {
            use cpal::traits::{DeviceTrait, HostTrait};
            cpal::default_host()
                .default_output_device()
                .and_then(|d| d.default_output_config().ok())
                .map_or(0, |c| c.sample_rate().0)
        };
        let rate = Arc::new(AtomicU32::new(first));
        let handle = {
            let (stop, status, rate) = (stop.clone(), status.clone(), rate.clone());
            thread::Builder::new()
                .name("mv-capture".into())
                .spawn(move || loopback(&buffer, &stop, &status, &rate))
                .map_err(|e| VisualizerError::Backend(format!("capture thread: {e}")))?
        };
        Ok(Self {
            stop,
            child: Arc::new(Mutex::new(None)),
            status,
            handle: Some(handle),
            supervised: true,
            rate,
        })
    }
}

/// Mono samples from interleaved frames of any channel count.
#[cfg_attr(not(windows), allow(dead_code))]
fn downmix(data: &[f32], channels: usize) -> Vec<f32> {
    let ch = channels.max(1);
    data.chunks_exact(ch)
        .map(|f| {
            let s = f.iter().sum::<f32>() / ch as f32;
            if s.is_finite() {
                s
            } else {
                0.0
            }
        })
        .collect()
}

#[cfg(windows)]
fn loopback(
    buffer: &Arc<SampleBuffer>,
    stop: &AtomicBool,
    status: &Mutex<String>,
    rate: &AtomicU32,
) {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    use cpal::SampleFormat;

    while !stop.load(Ordering::Relaxed) {
        let host = cpal::default_host();
        let opened = (|| -> Result<(cpal::Stream, String), String> {
            let device = host.default_output_device().ok_or("no output device")?;
            let name = device.name().unwrap_or_else(|_| "speakers".into());
            let supported = device.default_output_config().map_err(|e| e.to_string())?;
            let format = supported.sample_format();
            let config: cpal::StreamConfig = supported.into();
            let channels = usize::from(config.channels);
            rate.store(config.sample_rate.0, Ordering::Release);
            let failed = Arc::new(AtomicBool::new(false));
            let on_err = {
                let failed = failed.clone();
                move |_e: cpal::StreamError| failed.store(true, Ordering::Relaxed)
            };
            // An input stream on an output device is a loopback recording in cpal's
            // WASAPI host.
            let stream = match format {
                SampleFormat::F32 => {
                    let b = buffer.clone();
                    device.build_input_stream(
                        &config,
                        move |data: &[f32], _: &cpal::InputCallbackInfo| {
                            b.push(&downmix(data, channels));
                        },
                        on_err,
                        None,
                    )
                }
                SampleFormat::I16 => {
                    let b = buffer.clone();
                    device.build_input_stream(
                        &config,
                        move |data: &[i16], _: &cpal::InputCallbackInfo| {
                            let f: Vec<f32> =
                                data.iter().map(|s| f32::from(*s) / 32768.0).collect();
                            b.push(&downmix(&f, channels));
                        },
                        on_err,
                        None,
                    )
                }
                other => return Err(format!("unsupported sample format {other:?}")),
            }
            .map_err(|e| e.to_string())?;
            stream.play().map_err(|e| e.to_string())?;
            *lock(status) = format!("capturing {name} (loopback)");
            // Watch for errors and device changes while the stream runs.
            let start_name = name.clone();
            while !stop.load(Ordering::Relaxed) && !failed.load(Ordering::Relaxed) {
                thread::sleep(Duration::from_millis(250));
                let now = host.default_output_device().and_then(|d| d.name().ok());
                if now.is_some_and(|n| n != start_name) {
                    break;
                }
            }
            Ok((stream, name))
        })();
        match opened {
            Ok((stream, name)) => {
                drop(stream);
                if !stop.load(Ordering::Relaxed) {
                    *lock(status) = format!("{name} changed; reopening");
                }
            }
            Err(e) => *lock(status) = format!("loopback: {e}; retrying"),
        }
        for _ in 0..10 {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

/// Last non-empty line a failed capture tool wrote to stderr (bounded read).
fn last_error_line<R: Read>(reader: &mut R) -> String {
    let mut text = String::new();
    let _ = reader.take(16 * 1024).read_to_string(&mut text);
    text.lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| {
            l.strip_prefix("error: ")
                .unwrap_or(l)
                .chars()
                .take(80)
                .collect()
        })
        .unwrap_or_default()
}

fn supervise(
    commands: &[CaptureCommand],
    buffer: &SampleBuffer,
    stop: &AtomicBool,
    slot: &Mutex<Option<Child>>,
    status: &Mutex<String>,
) {
    let mut idx = 0;
    while !stop.load(Ordering::Relaxed) {
        let cmd = &commands[idx];
        let spawned = Command::new(&cmd.program)
            .args(&cmd.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn();
        let mut produced = 0;
        match spawned {
            Ok(mut child) => {
                if let Some(mut out) = child.stdout.take() {
                    let mut err = child.stderr.take();
                    // "capturing" only once audio actually flows: a tool that cannot
                    // reach the audio server starts fine and then exits.
                    *lock(status) = format!("connecting to {}", cmd.program);
                    *lock(slot) = Some(child);
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    produced = pump(&mut out, buffer, stop, || {
                        *lock(status) = format!("capturing via {}", cmd.program);
                    });
                    if let Some(mut c) = lock(slot).take() {
                        let _ = c.kill();
                        let _ = c.wait();
                    }
                    let reason = err.as_mut().map(last_error_line).unwrap_or_default();
                    *lock(status) = match (produced, reason.is_empty()) {
                        (0, true) => format!("{}: no audio; retrying", cmd.program),
                        (0, false) => format!("{}: {reason}; retrying", cmd.program),
                        _ => format!("{} stopped; restarting", cmd.program),
                    };
                } else {
                    let _ = child.kill();
                    let _ = child.wait();
                }
            }
            Err(e) => *lock(status) = format!("{}: {e}", cmd.program),
        }
        if produced == 0 {
            idx = (idx + 1) % commands.len();
        }
        // Back off before restarting (device change, server restart, missing tool).
        for _ in 0..10 {
            if stop.load(Ordering::Relaxed) {
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn frames(pairs: &[(f32, f32)]) -> Vec<u8> {
        pairs
            .iter()
            .flat_map(|(l, r)| l.to_le_bytes().into_iter().chain(r.to_le_bytes()))
            .collect()
    }

    #[test]
    fn downmixes_stereo_and_ignores_partial_frames() {
        let mut bytes = frames(&[(1.0, 0.0), (0.5, 0.5), (f32::NAN, -1.0)]);
        bytes.extend_from_slice(&[1, 2, 3]);
        assert_eq!(downmix_f32le(&bytes, 2), vec![0.5, 0.5, -0.5]);
    }

    #[test]
    fn buffer_keeps_newest_samples() {
        let buf = SampleBuffer::new(4);
        buf.push(&[1.0, 2.0, 3.0]);
        assert!(buf.latest(4).is_none());
        buf.push(&[4.0, 5.0]);
        assert_eq!(buf.latest(3).unwrap(), vec![3.0, 4.0, 5.0]);
        assert_eq!(buf.written(), 5);
    }

    #[test]
    fn pump_handles_split_frames() {
        let bytes = frames(&[(0.25, 0.25), (0.75, 0.75)]);
        let mut reader = std::io::Cursor::new(bytes);
        let buf = SampleBuffer::new(8);
        let mut first = 0;
        assert_eq!(
            pump(&mut reader, &buf, &AtomicBool::new(false), || first += 1),
            16
        );
        assert_eq!(first, 1);
        assert_eq!(buf.latest(2).unwrap(), vec![0.25, 0.75]);
    }

    #[test]
    fn reports_last_error_line_of_failed_tool() {
        let mut err =
            std::io::Cursor::new("warn: x\nerror: pw_context_connect() failed: Host is down\n\n");
        assert_eq!(
            last_error_line(&mut err),
            "pw_context_connect() failed: Host is down"
        );
        assert_eq!(last_error_line(&mut std::io::Cursor::new("")), "");
    }

    #[test]
    fn parses_backends_and_builds_commands() {
        assert_eq!("auto".parse::<Backend>().unwrap(), Backend::Auto);
        assert!("alsa".parse::<Backend>().is_err());
        let cmds = CaptureCommand::for_backend(Backend::Auto, 48000);
        assert_eq!(cmds[0].program, "pw-record");
        assert_eq!(cmds[1].program, "parec");
        assert!(cmds[1].args.contains(&"--rate=48000".to_string()));
    }

    #[test]
    fn downmixes_any_channel_count() {
        assert_eq!(downmix(&[1.0, 0.0, 0.5, 0.5, 9.0], 2), vec![0.5, 0.5]);
        assert_eq!(downmix(&[0.3, 0.3, 0.3], 3), vec![0.3]);
        assert_eq!(downmix(&[0.2, -0.2], 1), vec![0.2, -0.2]);
    }

    #[cfg(unix)]
    #[test]
    fn supervisor_falls_back_to_working_command() {
        let buffer = Arc::new(SampleBuffer::new(4096));
        let commands = vec![
            CaptureCommand {
                program: "/nonexistent/mv-capture-tool".into(),
                args: vec![],
            },
            CaptureCommand {
                program: "sh".into(),
                args: vec!["-c".into(), "head -c 16000 /dev/zero".into()],
            },
        ];
        let mut cap = Capture::start(commands, buffer.clone()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while buffer.written() < 2000 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        cap.stop();
        assert!(buffer.written() >= 2000, "got {}", buffer.written());
    }
}
