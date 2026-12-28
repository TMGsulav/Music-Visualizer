//! What is playing: artist, title, position, from any MPRIS player (Spotify, browsers,
//! mpv, ...) through `playerctl`.
//!
//! A background thread asks `playerctl` a few times a second; between answers the
//! position is extrapolated from the clock, so lyrics move smoothly.

use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// Field separator in the playerctl format (ASCII unit separator: never in titles).
const SEP: char = '\u{1f}';

/// Playback state of one player.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Playing.
    Playing,
    /// Paused.
    Paused,
    /// Stopped, or no player at all.
    Stopped,
}

/// The current track, as last reported.
#[derive(Debug, Clone)]
pub struct NowPlaying {
    /// MPRIS player name (`spotify`, `brave`, `mpv`, ...).
    pub player: String,
    /// Playback state.
    pub status: Status,
    /// Artist (may be empty, e.g. for browser videos).
    pub artist: String,
    /// Title.
    pub title: String,
    /// Album (may be empty).
    pub album: String,
    /// Track length in milliseconds (0 when unknown).
    pub length_ms: u64,
    /// Position in milliseconds when it was read.
    pub position_ms: u64,
    /// `xesam:url` (a `file://` URL for local files).
    pub url: String,
    /// When `position_ms` was read.
    pub read_at: Instant,
}

impl NowPlaying {
    /// Identity of the track (changes when the song changes).
    pub fn key(&self) -> String {
        format!("{}\n{}\n{}", self.artist, self.title, self.album)
    }

    /// Position now, extrapolated while playing.
    pub fn position_now(&self) -> u64 {
        let mut p = self.position_ms;
        if self.status == Status::Playing {
            p += self.read_at.elapsed().as_millis() as u64;
        }
        if self.length_ms > 0 {
            p = p.min(self.length_ms);
        }
        p
    }
}

/// playerctl format: one line per player.
pub fn format_arg() -> String {
    [
        "{{playerName}}",
        "{{status}}",
        "{{artist}}",
        "{{title}}",
        "{{album}}",
        "{{mpris:length}}",
        "{{position}}",
        "{{xesam:url}}",
    ]
    .join(&SEP.to_string())
}

/// Parse playerctl's output (one line per player) and pick the player to follow:
/// the first one playing, else the first paused one.
pub fn parse(text: &str, now: Instant) -> Option<NowPlaying> {
    let mut best: Option<NowPlaying> = None;
    for line in text.lines() {
        let f: Vec<&str> = line.split(SEP).collect();
        if f.len() < 8 {
            continue;
        }
        let status = match f[1].trim() {
            "Playing" => Status::Playing,
            "Paused" => Status::Paused,
            _ => Status::Stopped,
        };
        let us = |s: &str| {
            s.trim()
                .parse::<f64>()
                .ok()
                .filter(|v| *v > 0.0)
                .map_or(0, |v| (v / 1000.0) as u64)
        };
        let np = NowPlaying {
            player: f[0].trim().to_string(),
            status,
            artist: f[2].trim().to_string(),
            title: f[3].trim().to_string(),
            album: f[4].trim().to_string(),
            length_ms: us(f[5]),
            position_ms: us(f[6]),
            url: f[7].trim().to_string(),
            read_at: now,
        };
        if np.title.is_empty() {
            continue;
        }
        let rank = |s: &Status| match s {
            Status::Playing => 0,
            Status::Paused => 1,
            Status::Stopped => 2,
        };
        if best
            .as_ref()
            .is_none_or(|b| rank(&np.status) < rank(&b.status))
        {
            best = Some(np);
        }
    }
    best
}

/// Follows the active player on a background thread.
pub struct PlayerWatch {
    state: Arc<Mutex<Option<NowPlaying>>>,
    stop: Arc<AtomicBool>,
}

impl PlayerWatch {
    /// Start polling `playerctl` every `every`.
    pub fn start(every: Duration) -> Self {
        let state = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let (s, st) = (state.clone(), stop.clone());
        let fmt = format_arg();
        let _ = thread::Builder::new()
            .name("mv-player".into())
            .spawn(move || {
                while !st.load(Ordering::Relaxed) {
                    let out = Command::new("playerctl")
                        .args(["--all-players", "metadata", "--format", &fmt])
                        .stdin(Stdio::null())
                        .stderr(Stdio::null())
                        .output();
                    let now = match out {
                        Ok(o) => parse(&String::from_utf8_lossy(&o.stdout), Instant::now()),
                        Err(_) => None, // playerctl not installed
                    };
                    if let Ok(mut g) = s.lock() {
                        *g = now;
                    }
                    thread::sleep(every);
                }
            });
        Self { state, stop }
    }

    /// The latest snapshot.
    pub fn now(&self) -> Option<NowPlaying> {
        self.state.lock().ok().and_then(|g| g.clone())
    }
}

impl Drop for PlayerWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(fields: [&str; 8]) -> String {
        fields.join(&SEP.to_string())
    }

    #[test]
    fn picks_the_playing_player() {
        let text = [
            line(["mpv", "Paused", "A", "Old", "", "1000000", "5000", ""]),
            line([
                "spotify",
                "Playing",
                "Daft Punk",
                "One More Time",
                "Discovery",
                "320000000",
                "61500000",
                "https://x",
            ]),
        ]
        .join("\n");
        let np = parse(&text, Instant::now()).unwrap();
        assert_eq!(np.player, "spotify");
        assert_eq!(np.status, Status::Playing);
        assert_eq!(np.length_ms, 320_000);
        assert_eq!(np.position_ms, 61_500);
        assert_eq!(np.key(), "Daft Punk\nOne More Time\nDiscovery");
    }

    #[test]
    fn handles_missing_fields_and_paused_position() {
        let text = line(["brave", "Paused", "", "Some Video", "", "", "", ""]);
        let np = parse(&text, Instant::now()).unwrap();
        assert_eq!(np.length_ms, 0);
        assert_eq!(np.position_now(), 0);
        assert!(parse("garbage\n", Instant::now()).is_none());
        assert!(parse(
            &line(["x", "Playing", "a", "", "", "", "", ""]),
            Instant::now()
        )
        .is_none());
    }
}
