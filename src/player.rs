//! What is playing: artist, title, position, from any MPRIS player (Spotify, browsers,
//! mpv, ...) through `playerctl`; on Windows from the system media session (the media
//! overlay that Spotify, browsers and most players report to).
//!
//! A background thread asks a few times a second; between answers the position is
//! extrapolated from the clock, so lyrics move smoothly.

#[cfg(not(windows))]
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
    /// `mpris:artUrl`: the cover (`https://` or `file://`; may be empty).
    pub art_url: String,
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
        "{{mpris:artUrl}}",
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
            art_url: f.get(8).map_or(String::new(), |v| v.trim().to_string()),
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

/// Asks the system what is playing.
pub struct Reader {
    #[cfg(windows)]
    smtc: smtc::Reader,
}

impl Default for Reader {
    fn default() -> Self {
        Self::new()
    }
}

impl Reader {
    /// A reader (on Windows it keeps the media session manager between reads).
    pub fn new() -> Self {
        Self {
            #[cfg(windows)]
            smtc: smtc::Reader::new(),
        }
    }

    /// What is playing right now, if anything.
    pub fn read(&mut self) -> Option<NowPlaying> {
        #[cfg(windows)]
        {
            self.smtc.read()
        }
        #[cfg(not(windows))]
        {
            let out = Command::new("playerctl")
                .args(["--all-players", "metadata", "--format", &format_arg()])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .output()
                .ok()?; // playerctl not installed
            parse(&String::from_utf8_lossy(&out.stdout), Instant::now())
        }
    }
}

#[cfg(windows)]
mod smtc {
    //! The Windows media session (`GlobalSystemMediaTransportControlsSessionManager`).

    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    use windows::core::Interface;
    use windows::Foundation::IAsyncOperation;
    use windows::Media::Control::{
        GlobalSystemMediaTransportControlsSession as Session,
        GlobalSystemMediaTransportControlsSessionManager as Manager,
        GlobalSystemMediaTransportControlsSessionPlaybackStatus as Playback,
    };
    use windows::Storage::Streams::DataReader;

    use super::{NowPlaying, Status};

    /// 100 ns ticks between 1601-01-01 (Windows) and 1970-01-01 (Unix).
    const EPOCH_TICKS: i64 = 116_444_736_000_000_000;
    /// Largest cover read from a session.
    const MAX_COVER: u64 = 12 * 1024 * 1024;

    pub struct Reader {
        manager: Option<Manager>,
        cover_for: String,
        cover_url: String,
        cover_tries: u32,
    }

    impl Reader {
        pub fn new() -> Self {
            Self {
                manager: None,
                cover_for: String::new(),
                cover_url: String::new(),
                cover_tries: 0,
            }
        }

        pub fn read(&mut self) -> Option<NowPlaying> {
            if self.manager.is_none() {
                self.manager = Manager::RequestAsync().ok()?.get().ok();
            }
            let manager = self.manager.as_ref()?;
            // Prefer a session that is playing, else the one Windows calls current.
            let sessions = manager.GetSessions().ok()?;
            let mut chosen: Option<Session> = None;
            for i in 0..sessions.Size().unwrap_or(0) {
                let Ok(s) = sessions.GetAt(i) else { continue };
                if status(&s) == Status::Playing {
                    chosen = Some(s);
                    break;
                }
            }
            let session = match chosen {
                Some(s) => s,
                None => manager.GetCurrentSession().ok()?,
            };
            let props = session.TryGetMediaPropertiesAsync().ok()?.get().ok()?;
            let text = |r: windows::core::Result<windows::core::HSTRING>| {
                r.map(|h| h.to_string().trim().to_string())
                    .unwrap_or_default()
            };
            let title = text(props.Title());
            if title.is_empty() {
                return None;
            }
            let status = status(&session);
            let (mut position_ms, mut length_ms) = (0u64, 0u64);
            if let Ok(t) = session.GetTimelineProperties() {
                let ms = |ticks: i64| (ticks.max(0) / 10_000) as u64;
                let start = t.StartTime().map_or(0, |v| v.Duration);
                length_ms = t.EndTime().map_or(0, |v| ms(v.Duration - start));
                let mut pos = t.Position().map_or(0, |v| v.Duration - start);
                // The position is only updated now and then: add the time since.
                let updated = t.LastUpdatedTime().map_or(0, |v| v.UniversalTime);
                if status == Status::Playing && updated > 0 {
                    pos += (now_ticks() - updated).max(0);
                }
                position_ms = ms(pos);
            }
            let mut np = NowPlaying {
                player: text(session.SourceAppUserModelId()),
                status,
                artist: text(props.Artist()),
                title,
                album: text(props.AlbumTitle()),
                length_ms,
                position_ms,
                url: String::new(),
                art_url: String::new(),
                read_at: Instant::now(),
            };
            np.art_url = self.cover(&np, &props);
            Some(np)
        }

        /// The cover as a cached file (`file://` URL), read once per song. Players often
        /// send the picture a moment after the title, so a few reads are tried.
        fn cover(
            &mut self,
            np: &NowPlaying,
            props: &windows::Media::Control::GlobalSystemMediaTransportControlsSessionMediaProperties,
        ) -> String {
            let key = np.key();
            if key != self.cover_for {
                self.cover_for = key.clone();
                self.cover_url.clear();
                self.cover_tries = 0;
            }
            if self.cover_url.is_empty() && self.cover_tries < 8 {
                self.cover_tries += 1;
                if let Some(bytes) = thumbnail(props) {
                    if let Some(dir) = crate::sys::cache_dir().map(|d| d.join("art")) {
                        let path = dir.join(format!("session-{}.img", crate::art::key(&key)));
                        if std::fs::create_dir_all(&dir).is_ok()
                            && std::fs::write(&path, bytes).is_ok()
                        {
                            self.cover_url = crate::sys::file_url(&path);
                        }
                    }
                }
            }
            self.cover_url.clone()
        }
    }

    fn status(s: &Session) -> Status {
        match s.GetPlaybackInfo().and_then(|i| i.PlaybackStatus()) {
            Ok(p) if p == Playback::Playing => Status::Playing,
            Ok(p) if p == Playback::Paused => Status::Paused,
            _ => Status::Stopped,
        }
    }

    fn now_ticks() -> i64 {
        let d = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        EPOCH_TICKS + (d.as_nanos() / 100) as i64
    }

    fn thumbnail(
        props: &windows::Media::Control::GlobalSystemMediaTransportControlsSessionMediaProperties,
    ) -> Option<Vec<u8>> {
        let stream = props.Thumbnail().ok()?.OpenReadAsync().ok()?.get().ok()?;
        let size = stream.Size().ok()?;
        if size == 0 || size > MAX_COVER {
            return None;
        }
        let input = stream.GetInputStreamAt(0).ok()?;
        let reader = DataReader::CreateDataReader(&input).ok()?;
        let load: IAsyncOperation<u32> = reader.LoadAsync(size as u32).ok()?.cast().ok()?;
        let n = load.get().ok()?;
        let mut buf = vec![0u8; n as usize];
        reader.ReadBytes(&mut buf).ok()?;
        Some(buf)
    }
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
        let _ = thread::Builder::new()
            .name("mv-player".into())
            .spawn(move || {
                let mut reader = Reader::new();
                while !st.load(Ordering::Relaxed) {
                    let now = reader.read();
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

    fn line<const N: usize>(fields: [&str; N]) -> String {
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
                "https://i.scdn.co/image/ab",
            ]),
        ]
        .join("\n");
        let np = parse(&text, Instant::now()).unwrap();
        assert_eq!(np.player, "spotify");
        assert_eq!(np.status, Status::Playing);
        assert_eq!(np.length_ms, 320_000);
        assert_eq!(np.position_ms, 61_500);
        assert_eq!(np.key(), "Daft Punk\nOne More Time\nDiscovery");
        assert_eq!(np.art_url, "https://i.scdn.co/image/ab");
    }

    #[test]
    fn handles_missing_fields_and_paused_position() {
        let text = line(["brave", "Paused", "", "Some Video", "", "", "", ""]);
        let np = parse(&text, Instant::now()).unwrap();
        assert_eq!(np.length_ms, 0);
        assert!(
            np.art_url.is_empty(),
            "older playerctl output without the art field"
        );
        assert_eq!(np.position_now(), 0);
        assert!(parse("garbage\n", Instant::now()).is_none());
        assert!(parse(
            &line(["x", "Playing", "a", "", "", "", "", ""]),
            Instant::now()
        )
        .is_none());
    }
}
