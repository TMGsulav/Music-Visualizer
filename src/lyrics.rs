//! Lyrics for the current track.
//!
//! Where they come from, in order:
//! 1. a `.lrc` file next to a local song (`song.mp3` -> `song.lrc`);
//! 2. the cache (`$XDG_CACHE_HOME/musicvisualizer/lyrics`);
//! 3. [LRCLIB](https://lrclib.net), a free lyrics database with time-synced lyrics
//!    (no account or key). Only the artist, title, album and length are sent.
//!
//! Browser titles are cleaned first ("Artist - Song (Official Video)" -> artist
//! "Artist", title "Song").

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, SystemTime};

use crate::player::NowPlaying;

/// Lyrics of one track.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Lyrics {
    /// Time-synced lines: (start in ms, text), sorted by time.
    pub synced: Vec<(u64, String)>,
    /// Word timings of each synced line (enhanced LRC `<mm:ss.xx>` tags):
    /// (start in ms, char index in the line). Empty when the line has none.
    pub words: Vec<Vec<(u64, usize)>>,
    /// Plain lines (used when there are no synced ones).
    pub plain: Vec<String>,
    /// The track is marked instrumental.
    pub instrumental: bool,
    /// Where they came from ("lrclib", "cache", "local file").
    pub source: String,
}

impl Lyrics {
    /// Index of the synced line being sung at `ms` (None before the first line).
    pub fn line_at(&self, ms: u64) -> Option<usize> {
        let n = self.synced.partition_point(|(t, _)| *t <= ms);
        n.checked_sub(1)
    }

    /// True when there is nothing to show.
    pub fn is_empty(&self) -> bool {
        self.synced.is_empty() && self.plain.is_empty()
    }
}

/// Parse LRC text: `[mm:ss.xx]text` lines (several stamps per line allowed),
/// `[offset:+/-ms]`; other tags are skipped. Text without any stamp becomes plain lyrics.
pub fn parse_lrc(text: &str) -> Lyrics {
    let mut offset: i64 = 0;
    let mut synced = Vec::new();
    let mut plain = Vec::new();
    for raw in text.lines() {
        let mut rest = raw.trim();
        let mut stamps = Vec::new();
        while let Some(body) = rest.strip_prefix('[') {
            let Some(end) = body.find(']') else { break };
            let tag = &body[..end];
            if let Some(v) = tag.strip_prefix("offset:") {
                offset = v.trim().parse().unwrap_or(0);
            } else if let Some(ms) = parse_stamp(tag) {
                stamps.push(ms);
            }
            rest = body[end + 1..].trim_start();
        }
        if stamps.is_empty() {
            if !raw.trim_start().starts_with('[') {
                plain.push(raw.trim().to_string());
            }
            continue;
        }
        let (text, words) = split_words(rest.trim());
        // A positive offset shows lyrics earlier (LRC convention).
        let shift = |ms: u64| (ms as i64 - offset).max(0) as u64;
        for ms in stamps {
            let w: Vec<(u64, usize)> = words.iter().map(|&(t, i)| (shift(t), i)).collect();
            synced.push((shift(ms), text.clone(), w));
        }
    }
    synced.sort_by_key(|(t, _, _)| *t);
    let words: Vec<Vec<(u64, usize)>> = synced.iter().map(|(_, _, w)| w.clone()).collect();
    let mut synced: Vec<(u64, String)> = synced.into_iter().map(|(t, s, _)| (t, s)).collect();
    while plain.first().is_some_and(String::is_empty) {
        plain.remove(0);
    }
    while plain.last().is_some_and(String::is_empty) {
        plain.pop();
    }
    if !synced.is_empty() {
        plain.clear();
    }
    let words = if synced.is_empty() { Vec::new() } else { words };
    synced.shrink_to_fit();
    Lyrics {
        synced,
        words,
        plain,
        instrumental: false,
        source: String::new(),
    }
}

/// Enhanced LRC: `<00:12.30>Never <00:12.80>gonna` -> ("Never gonna", [(12300, 0), (12800, 6)]).
fn split_words(line: &str) -> (String, Vec<(u64, usize)>) {
    let mut text = String::new();
    let mut words = Vec::new();
    let mut rest = line;
    while let Some(i) = rest.find('<') {
        let Some(j) = rest[i..].find('>').map(|j| i + j) else {
            break;
        };
        let Some(ms) = parse_stamp(&rest[i + 1..j]) else {
            text.push_str(&rest[..=i]);
            rest = &rest[i + 1..];
            continue;
        };
        text.push_str(&rest[..i]);
        words.push((ms, text.trim_start().chars().count()));
        rest = &rest[j + 1..];
    }
    text.push_str(rest);
    let text = text.trim().to_string();
    let n = text.chars().count();
    words.retain(|&(_, i)| i < n);
    (text, words)
}

/// `mm:ss`, `mm:ss.xx` or `mm:ss.xxx` -> milliseconds.
fn parse_stamp(tag: &str) -> Option<u64> {
    let (m, s) = tag.split_once(':')?;
    let m: u64 = m.trim().parse().ok()?;
    let (sec, frac) = s.split_once(['.', ':']).unwrap_or((s, "0"));
    let sec: u64 = sec.trim().parse().ok()?;
    if sec >= 60 || frac.is_empty() || !frac.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let frac_ms = match frac.len() {
        1 => frac.parse::<u64>().ok()? * 100,
        2 => frac.parse::<u64>().ok()? * 10,
        _ => frac[..3].parse::<u64>().ok()?,
    };
    Some(m * 60_000 + sec * 1000 + frac_ms)
}

/// Words that mark a bracketed part of a video title as noise.
const NOISE: [&str; 16] = [
    "official",
    "video",
    "audio",
    "lyric",
    "lyrics",
    "visualizer",
    "visualiser",
    "hd",
    "hq",
    "4k",
    "mv",
    "m/v",
    "remaster",
    "remastered",
    "explicit",
    "clip",
];

/// Clean up a title and artist as players (especially browsers) report them.
/// Returns (artist, title).
pub fn clean(artist: &str, title: &str) -> (String, String) {
    let mut artist = artist.trim().to_string();
    for suffix in [" - Topic", "VEVO", " Official", " - Official"] {
        if let Some(a) = artist.strip_suffix(suffix) {
            artist = a.trim().to_string();
        }
    }
    let mut t = strip_noise(title);
    // "Title | Channel" / "Title // something"
    for sep in [" | ", " // "] {
        if let Some((a, _)) = t.split_once(sep) {
            t = a.trim().to_string();
        }
    }
    // "Artist - Title" (browsers): take the artist from the title.
    for sep in [" - ", " – ", " — "] {
        if let Some((a, b)) = t.split_once(sep) {
            let a = a.trim();
            let (na, nb) = (norm(a), norm(&artist));
            let channel_like = artist.is_empty() || na.contains(&nb) || nb.contains(&na);
            if channel_like && !a.is_empty() && !b.trim().is_empty() {
                artist = a.to_string();
                t = b.trim().to_string();
            }
            break;
        }
    }
    // "Song ft. X" / "Song feat. X"
    let lower = t.to_lowercase();
    for marker in [" feat. ", " ft. ", " feat ", " featuring "] {
        if let Some(i) = lower.find(marker) {
            t.truncate(i);
        }
    }
    (
        artist,
        t.trim().trim_matches(['"', '\'']).trim().to_string(),
    )
}

/// Lowercase letters and digits only ("Rick Astley" == "RickAstley").
fn norm(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

/// Drop (...) and [...] parts that only say "official video" and the like, or "feat. X".
fn strip_noise(title: &str) -> String {
    let mut out = String::new();
    let mut rest = title;
    while let Some(i) = rest.find(['(', '[']) {
        let close = if rest.as_bytes()[i] == b'(' { ')' } else { ']' };
        let Some(j) = rest[i..].find(close).map(|j| i + j) else {
            break;
        };
        let inner = rest[i + 1..j].to_lowercase();
        let noisy = inner.starts_with("feat")
            || inner.starts_with("ft.")
            || inner
                .split(|c: char| !c.is_alphanumeric() && c != '/')
                .any(|w| NOISE.contains(&w));
        out.push_str(&rest[..i]);
        if !noisy {
            out.push_str(&rest[i..=j]);
        }
        rest = &rest[j + 1..];
    }
    out.push_str(rest);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// State of the lyrics for the current track.
#[derive(Debug, Clone, PartialEq)]
pub enum State {
    /// Nothing is playing.
    Idle,
    /// Looking them up for this track key.
    Loading(String),
    /// Found.
    Found(String, Lyrics),
    /// Not found (or the lookup failed: the message says why).
    Missing(String, String),
}

/// Looks lyrics up on a background thread whenever the track changes.
pub struct LyricsWatch {
    state: Arc<Mutex<State>>,
    tx: Sender<NowPlaying>,
    current: String,
    stop: Arc<AtomicBool>,
}

impl LyricsWatch {
    /// Start the lookup thread.
    pub fn start() -> Self {
        let state = Arc::new(Mutex::new(State::Idle));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel::<NowPlaying>();
        let (s, st) = (state.clone(), stop.clone());
        let _ = thread::Builder::new()
            .name("mv-lyrics".into())
            .spawn(move || {
                while let Ok(mut np) = rx.recv() {
                    // Only the newest request matters (skipping through tracks).
                    while let Ok(newer) = rx.try_recv() {
                        np = newer;
                    }
                    if st.load(Ordering::Relaxed) {
                        return;
                    }
                    let key = np.key();
                    let result = match find(&np) {
                        Ok(Some(l)) => State::Found(key.clone(), l),
                        Ok(None) => State::Missing(key.clone(), "no lyrics found".into()),
                        Err(e) => State::Missing(key.clone(), e),
                    };
                    if let Ok(mut g) = s.lock() {
                        // Keep it only if the track has not changed meanwhile.
                        if matches!(&*g, State::Loading(k) if *k == key) {
                            *g = result;
                        }
                    }
                }
            });
        Self {
            state,
            tx,
            current: String::new(),
            stop,
        }
    }

    /// Tell the watcher what is playing now (cheap: only a track change starts a lookup).
    pub fn update(&mut self, now: Option<&NowPlaying>) {
        let key = now.map(NowPlaying::key).unwrap_or_default();
        if key == self.current {
            return;
        }
        self.current.clone_from(&key);
        if let Ok(mut g) = self.state.lock() {
            *g = match now {
                Some(np) => {
                    let _ = self.tx.send(np.clone());
                    State::Loading(key)
                }
                None => State::Idle,
            };
        }
    }

    /// Current state.
    pub fn state(&self) -> State {
        self.state.lock().map(|g| g.clone()).unwrap_or(State::Idle)
    }
}

impl Drop for LyricsWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Find lyrics: local .lrc, cache, then LRCLIB.
pub fn find(np: &NowPlaying) -> Result<Option<Lyrics>, String> {
    if let Some(l) = local_lrc(&np.url) {
        return Ok(Some(l));
    }
    let (artist, title) = clean(&np.artist, &np.title);
    if title.is_empty() {
        return Ok(None);
    }
    let cache = cache_file(&artist, &title);
    if let Some(path) = &cache {
        if let Some(l) = read_cache(path) {
            return Ok(l);
        }
    }
    let found = lrclib(&artist, &title, &np.album, np.length_ms)?;
    if let Some(path) = &cache {
        write_cache(path, found.as_ref());
    }
    Ok(found)
}

/// `file:///music/a%20b.mp3` -> `/music/a b.lrc`, if that file exists.
fn local_lrc(url: &str) -> Option<Lyrics> {
    let path = url.strip_prefix("file://")?;
    let path = PathBuf::from(percent_decode(path)).with_extension("lrc");
    let text = fs::read_to_string(&path).ok()?;
    let mut l = parse_lrc(&text);
    l.source = "local file".into();
    (!l.is_empty()).then_some(l)
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Some(v) = std::str::from_utf8(&b[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
            {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn cache_dir() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(base.join("musicvisualizer/lyrics"))
}

fn cache_file(artist: &str, title: &str) -> Option<PathBuf> {
    let name: String = format!("{artist} - {title}")
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || " -_.,'&".contains(c) {
                c
            } else {
                '_'
            }
        })
        .take(150)
        .collect();
    Some(cache_dir()?.join(format!("{}.lrc", name.trim())))
}

/// Cached lyrics: Some(Some) found, Some(None) known missing (retried after a day), None not cached.
fn read_cache(path: &Path) -> Option<Option<Lyrics>> {
    let text = fs::read_to_string(path).ok()?;
    if text.trim() == "[mv:none]" {
        let age = fs::metadata(path).and_then(|m| m.modified()).ok()?;
        let fresh =
            SystemTime::now().duration_since(age).unwrap_or_default() < Duration::from_secs(86_400);
        return fresh.then_some(None);
    }
    let mut l = parse_lrc(&text);
    l.instrumental = text.contains("[mv:instrumental]");
    l.source = "cache".into();
    Some(Some(l))
}

fn write_cache(path: &Path, l: Option<&Lyrics>) {
    let text = match l {
        None => "[mv:none]\n".to_string(),
        Some(l) => {
            let mut t = String::new();
            if l.instrumental {
                t.push_str("[mv:instrumental]\n");
            }
            for (ms, line) in &l.synced {
                t.push_str(&format!(
                    "[{:02}:{:02}.{:02}]{line}\n",
                    ms / 60_000,
                    ms / 1000 % 60,
                    ms % 1000 / 10
                ));
            }
            for line in &l.plain {
                t.push_str(line);
                t.push('\n');
            }
            t
        }
    };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let _ = fs::write(path, text);
}

fn agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(12)))
            .user_agent(concat!("musicvisualizer/", env!("CARGO_PKG_VERSION")))
            .http_status_as_error(false)
            .build()
            .into()
    })
}

const API: &str = "https://lrclib.net/api";

/// Ask LRCLIB: the exact lookup first, then a search (best match by length).
fn lrclib(
    artist: &str,
    title: &str,
    album: &str,
    length_ms: u64,
) -> Result<Option<Lyrics>, String> {
    let secs = (length_ms / 1000).to_string();
    let mut req = agent()
        .get(format!("{API}/get"))
        .query("track_name", title)
        .query("artist_name", artist);
    if !album.is_empty() {
        req = req.query("album_name", album);
    }
    if length_ms > 0 {
        req = req.query("duration", &secs);
    }
    if !artist.is_empty() {
        if let Some(v) = get_json(req)? {
            if let Some(l) = from_record(&v) {
                return Ok(Some(l));
            }
        }
    }
    let req = if artist.is_empty() {
        agent().get(format!("{API}/search")).query("q", title)
    } else {
        agent()
            .get(format!("{API}/search"))
            .query("track_name", title)
            .query("artist_name", artist)
    };
    let mut results = match get_json(req)? {
        Some(serde_json::Value::Array(a)) => a,
        _ => Vec::new(),
    };
    if results.is_empty() && !artist.is_empty() {
        let req = agent()
            .get(format!("{API}/search"))
            .query("q", format!("{artist} {title}"));
        if let Some(serde_json::Value::Array(a)) = get_json(req)? {
            results = a;
        }
    }
    Ok(best_match(&results, length_ms).and_then(from_record))
}

fn get_json(
    req: ureq::RequestBuilder<ureq::typestate::WithoutBody>,
) -> Result<Option<serde_json::Value>, String> {
    let mut resp = req
        .call()
        .map_err(|e| format!("lyrics lookup failed: {e}"))?;
    match resp.status().as_u16() {
        200 => {}
        404 => return Ok(None),
        code => return Err(format!("lyrics lookup failed: HTTP {code}")),
    }
    let body = resp
        .body_mut()
        .read_to_string()
        .map_err(|e| format!("lyrics lookup failed: {e}"))?;
    serde_json::from_str(&body)
        .map(Some)
        .map_err(|e| format!("bad reply from lrclib: {e}"))
}

/// Prefer synced lyrics, then the closest length.
fn best_match(results: &[serde_json::Value], length_ms: u64) -> Option<&serde_json::Value> {
    let want = length_ms as f64 / 1000.0;
    results
        .iter()
        .filter(|r| from_record(r).is_some())
        .min_by_key(|r| {
            let synced = r
                .get("syncedLyrics")
                .and_then(|v| v.as_str())
                .is_some_and(|s| !s.is_empty());
            let dur = r
                .get("duration")
                .and_then(serde_json::Value::as_f64)
                .unwrap_or(0.0);
            let off = if want > 0.0 {
                ((dur - want).abs() * 10.0) as u64
            } else {
                0
            };
            (u64::from(!synced), off)
        })
}

/// One LRCLIB record -> lyrics.
fn from_record(r: &serde_json::Value) -> Option<Lyrics> {
    let s = |k: &str| {
        r.get(k)
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
    };
    let instrumental = r
        .get("instrumental")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let mut l = match (s("syncedLyrics"), s("plainLyrics")) {
        (Some(synced), _) => parse_lrc(synced),
        (None, Some(plain)) => parse_lrc(plain),
        (None, None) if instrumental => Lyrics::default(),
        _ => return None,
    };
    l.instrumental = instrumental;
    l.source = "lrclib".into();
    Some(l)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lrc() {
        let l = parse_lrc(
            "[ar:Someone]\n[00:12.50]First\n[00:05.00][01:00.123]Twice\n[00:20.5]Third\n",
        );
        assert_eq!(
            l.synced,
            vec![
                (5000, "Twice".into()),
                (12500, "First".into()),
                (20500, "Third".into()),
                (60123, "Twice".into())
            ]
        );
        assert!(l.plain.is_empty());
        assert_eq!(l.line_at(0), None);
        assert_eq!(l.line_at(5000), Some(0));
        assert_eq!(l.line_at(13000), Some(1));
        assert_eq!(l.line_at(999_999), Some(3));
    }

    #[test]
    fn parses_word_timings() {
        let l = parse_lrc(
            "[00:12.00]<00:12.30>Never <00:12.80>gonna <00:13.10>give\n[00:14.00]plain line\n",
        );
        assert_eq!(l.synced[0], (12_000, "Never gonna give".into()));
        assert_eq!(l.words[0], vec![(12_300, 0), (12_800, 6), (13_100, 12)]);
        assert!(l.words[1].is_empty());
        assert_eq!(split_words("a <b> c"), ("a <b> c".into(), vec![]));
    }

    #[test]
    fn lrc_offset_and_plain() {
        let l = parse_lrc("[offset:+500]\n[00:02.00]a\n");
        assert_eq!(l.synced, vec![(1500, "a".into())]);
        let p = parse_lrc("\nline one\nline two\n\n");
        assert!(p.synced.is_empty());
        assert_eq!(p.plain, vec!["line one", "line two"]);
        assert!(parse_stamp("1:75.00").is_none());
        assert_eq!(parse_stamp("02:03"), Some(123_000));
        assert_eq!(parse_stamp("02:03.4"), Some(123_400));
    }

    #[test]
    fn cleans_browser_titles() {
        assert_eq!(
            clean(
                "",
                "Rick Astley - Never Gonna Give You Up (Official Music Video)"
            ),
            ("Rick Astley".into(), "Never Gonna Give You Up".into())
        );
        assert_eq!(
            clean(
                "RickAstleyVEVO",
                "Rick Astley - Never Gonna Give You Up [4K Remaster]"
            ),
            ("Rick Astley".into(), "Never Gonna Give You Up".into())
        );
        assert_eq!(
            clean("Daft Punk", "One More Time"),
            ("Daft Punk".into(), "One More Time".into())
        );
        assert_eq!(
            clean("Queen - Topic", "Bohemian Rhapsody (Remastered 2011)"),
            ("Queen".into(), "Bohemian Rhapsody".into())
        );
        assert_eq!(
            clean("Artist", "Song (feat. Other) | Lyrics"),
            ("Artist".into(), "Song".into())
        );
        assert_eq!(
            clean("Linkin Park", "Numb (Live)"),
            ("Linkin Park".into(), "Numb (Live)".into())
        );
        // A dash in a real title with a different artist stays.
        assert_eq!(
            clean("Muse", "Exogenesis - Part 1"),
            ("Muse".into(), "Exogenesis - Part 1".into())
        );
    }

    #[test]
    fn reads_lrclib_records_and_picks_best() {
        let recs: Vec<serde_json::Value> = serde_json::from_str(
            r#"[{"duration":100,"plainLyrics":"plain only","syncedLyrics":null},
                {"duration":300,"plainLyrics":"x","syncedLyrics":"[00:01.00]far"},
                {"duration":212,"plainLyrics":"x","syncedLyrics":"[00:01.00]close"},
                {"duration":200,"instrumental":true,"plainLyrics":null,"syncedLyrics":null}]"#,
        )
        .unwrap();
        let best = from_record(best_match(&recs, 211_000).unwrap()).unwrap();
        assert_eq!(best.synced[0].1, "close");
        assert!(from_record(&recs[3]).unwrap().instrumental);
        assert!(from_record(&serde_json::json!({"plainLyrics": ""})).is_none());
    }

    #[test]
    fn cache_round_trip_and_local_files() {
        let dir = std::env::temp_dir().join(format!("mv-lyrics-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.lrc");
        let l = parse_lrc("[00:01.50]one\n[01:02.03]two\n");
        write_cache(&path, Some(&l));
        let back = read_cache(&path).unwrap().unwrap();
        assert_eq!(back.synced, l.synced);
        write_cache(&path, None);
        assert_eq!(read_cache(&path), Some(None));
        fs::write(dir.join("my song.lrc"), "[00:03.00]hello\n").unwrap();
        let url = format!("file://{}/my%20song.flac", dir.display());
        assert_eq!(
            local_lrc(&url).unwrap().synced,
            vec![(3000, "hello".into())]
        );
        assert_eq!(percent_decode("a%20b%zz%4"), "a b%zz%4");
        fs::remove_dir_all(&dir).unwrap();
    }
}
