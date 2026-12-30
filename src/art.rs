//! Album covers: fetched from the player's `mpris:artUrl` (`https://` or `file://`),
//! cropped to a square (YouTube's letterbox bars cut off), with rounded corners, cached
//! in `$XDG_CACHE_HOME/musicvisualizer/art`.
//!
//! Drawn either as a real picture through the kitty graphics protocol (kitty, Ghostty,
//! WezTerm) or with half blocks (two pixels per cell) anywhere else. The cover's most
//! vivid colour tints the visualizer and the progress bar.

use std::fmt::Write as _;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use image::imageops::FilterType;
#[cfg(test)]
use image::Rgba;
use image::{DynamicImage, ImageReader, RgbaImage};

use crate::theme::Rgb;

/// Covers larger than this are not downloaded.
const MAX_BYTES: u64 = 12 * 1024 * 1024;
/// Side of the cached cover in pixels.
const SIDE: u32 = 320;

/// How covers are drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    /// kitty graphics protocol: the real picture.
    Kitty,
    /// Half blocks in true colour (works in every true-colour terminal).
    Blocks,
    /// No cover.
    Off,
}

impl Protocol {
    /// Pick from the environment: kitty-protocol terminals get the picture (not inside
    /// tmux/screen, which do not pass it through).
    pub fn detect() -> Self {
        let var = |k: &str| std::env::var(k).unwrap_or_default();
        if !var("TMUX").is_empty() || var("TERM").starts_with("screen") {
            return Self::Blocks;
        }
        let kitty = !var("KITTY_WINDOW_ID").is_empty()
            || var("TERM") == "xterm-kitty"
            || var("TERM") == "xterm-ghostty"
            || matches!(var("TERM_PROGRAM").as_str(), "ghostty" | "WezTerm");
        if kitty {
            Self::Kitty
        } else {
            Self::Blocks
        }
    }

    /// Parse `--art <kitty|blocks|off|auto>`.
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "auto" => Some(Self::detect()),
            "kitty" => Some(Self::Kitty),
            "blocks" => Some(Self::Blocks),
            "off" | "none" => Some(Self::Off),
            _ => None,
        }
    }
}

/// A decoded cover.
#[derive(Debug)]
pub struct Cover {
    /// The URL it came from.
    pub url: String,
    /// Image id for the kitty protocol (new for every cover).
    pub id: u32,
    /// Square RGBA picture with rounded (transparent) corners.
    pub image: RgbaImage,
    /// The same picture as PNG (sent to kitty).
    pub png: Vec<u8>,
    /// Its most vivid colour (None for black-and-white covers).
    pub tint: Option<Rgb>,
}

/// Stable short name for a URL (FNV-1a, 64 bit).
pub fn key(url: &str) -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in url.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{h:016x}")
}

fn cache_dir() -> PathBuf {
    crate::sys::cache_dir()
        .unwrap_or_else(|| std::env::temp_dir().join("musicvisualizer"))
        .join("art")
}

/// `file:///a%20b.png` -> `/a b.png` (and `file:///C:/a.png` -> `C:/a.png`).
pub fn file_path(url: &str) -> Option<PathBuf> {
    crate::sys::file_url_path(url)
}

fn read_limited(r: impl Read, what: &str) -> Result<Vec<u8>, String> {
    let mut buf = Vec::new();
    r.take(MAX_BYTES)
        .read_to_end(&mut buf)
        .map_err(|e| format!("{what}: {e}"))?;
    Ok(buf)
}

fn load(url: &str) -> Result<DynamicImage, String> {
    let bytes = if url.starts_with("http://") || url.starts_with("https://") {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .timeout_global(Some(Duration::from_secs(10)))
            .user_agent(concat!("musicvisualizer/", env!("CARGO_PKG_VERSION")))
            .build()
            .into();
        let mut resp = agent.get(url).call().map_err(|e| format!("cover: {e}"))?;
        read_limited(resp.body_mut().as_reader(), "cover")?
    } else if let Some(p) = file_path(url) {
        let f = fs::File::open(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        read_limited(f, &p.display().to_string())?
    } else {
        return Err(format!("unsupported cover url: {url}"));
    };
    decode(&bytes)
}

fn decode(bytes: &[u8]) -> Result<DynamicImage, String> {
    ImageReader::new(std::io::Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| format!("cover: {e}"))?
        .decode()
        .map_err(|e| format!("cover: {e}"))
}

/// Cut off letterbox bars (YouTube thumbnails are 4:3 with black bars around 16:9).
fn trim_bars(img: DynamicImage) -> DynamicImage {
    let rgb = img.to_rgb8();
    let (w, h) = rgb.dimensions();
    if w < 24 || h < 24 {
        return img;
    }
    let dark = |x: u32, y: u32| rgb.get_pixel(x, y).0.iter().all(|&c| c < 20);
    let dark_row = |y: u32| (0..w).step_by(4).all(|x| dark(x, y));
    let dark_col = |x: u32| (0..h).step_by(4).all(|y| dark(x, y));
    let (mut top, mut bottom, mut left, mut right) = (0, h, 0, w);
    while top < h / 3 && dark_row(top) {
        top += 1;
    }
    while bottom > h - h / 3 && dark_row(bottom - 1) {
        bottom -= 1;
    }
    while left < w / 3 && dark_col(left) {
        left += 1;
    }
    while right > w - w / 3 && dark_col(right - 1) {
        right -= 1;
    }
    // A side that is dark up to the limit is a dark picture, not a bar.
    if top >= h / 3 {
        top = 0;
    }
    if bottom <= h - h / 3 {
        bottom = h;
    }
    if left >= w / 3 {
        left = 0;
    }
    if right <= w - w / 3 {
        right = w;
    }
    if (top, bottom, left, right) == (0, h, 0, w) {
        return img;
    }
    img.crop_imm(left, top, right - left, bottom - top)
}

/// Square centre crop, scaled to `SIDE`, with rounded corners.
fn finish(img: DynamicImage) -> RgbaImage {
    let (w, h) = (img.width(), img.height());
    let s = w.min(h).max(1);
    let sq = img.crop_imm((w - s) / 2, (h - s) / 2, s, s);
    let mut out = sq.resize_exact(SIDE, SIDE, FilterType::Lanczos3).to_rgba8();
    round_corners(&mut out, SIDE as f32 * 0.07);
    out
}

/// Make the corners transparent (anti-aliased quarter circles of radius `r`).
fn round_corners(img: &mut RgbaImage, r: f32) {
    let (w, h) = img.dimensions();
    for y in 0..h {
        for x in 0..w {
            let cx = if (x as f32) < r {
                r
            } else if (x as f32) > w as f32 - 1.0 - r {
                w as f32 - 1.0 - r
            } else {
                continue;
            };
            let cy = if (y as f32) < r {
                r
            } else if (y as f32) > h as f32 - 1.0 - r {
                h as f32 - 1.0 - r
            } else {
                continue;
            };
            let d = ((x as f32 - cx).powi(2) + (y as f32 - cy).powi(2)).sqrt();
            let cover = (r + 0.5 - d).clamp(0.0, 1.0);
            let p = img.get_pixel_mut(x, y);
            p.0[3] = (f32::from(p.0[3]) * cover) as u8;
        }
    }
}

fn hsv(c: [u8; 3]) -> (f32, f32, f32) {
    let [r, g, b] = c.map(|v| f32::from(v) / 255.0);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    let d = max - min;
    let h = if d < 1e-6 {
        0.0
    } else if max == r {
        ((g - b) / d).rem_euclid(6.0)
    } else if max == g {
        (b - r) / d + 2.0
    } else {
        (r - g) / d + 4.0
    } / 6.0;
    (h, if max > 0.0 { d / max } else { 0.0 }, max)
}

fn from_hsv(h: f32, s: f32, v: f32) -> Rgb {
    let i = (h * 6.0).floor();
    let f = h * 6.0 - i;
    let (p, q, t) = (v * (1.0 - s), v * (1.0 - f * s), v * (1.0 - (1.0 - f) * s));
    let (r, g, b) = match (i as i32).rem_euclid(6) {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    };
    let u = |x: f32| (x * 255.0).round().clamp(0.0, 255.0) as u8;
    Rgb(u(r), u(g), u(b))
}

/// The cover's most vivid colour: hues weighted by saturation and brightness, the
/// strongest hue wins; brightened so it reads on a dark terminal. None for covers that
/// are (nearly) black and white.
pub fn tint(img: &RgbaImage) -> Option<Rgb> {
    const BINS: usize = 24;
    let mut weight = [0f32; BINS];
    let mut sat = [0f32; BINS];
    let mut total = 0f32;
    let mut n = 0f32;
    for p in img.pixels().step_by(3) {
        if p.0[3] < 128 {
            continue;
        }
        n += 1.0;
        let (h, s, v) = hsv([p.0[0], p.0[1], p.0[2]]);
        if v < 0.12 || s < 0.18 {
            continue;
        }
        let w = s * v;
        let bin = ((h * BINS as f32) as usize).min(BINS - 1);
        weight[bin] += w;
        sat[bin] += s * w;
        total += w;
    }
    if n == 0.0 || total / n < 0.04 {
        return None;
    }
    // Neighbouring bins together, so a hue split over two bins is not lost.
    let score = |i: usize| weight[(i + BINS - 1) % BINS] + 2.0 * weight[i] + weight[(i + 1) % BINS];
    let best = (0..BINS)
        .max_by(|a, b| score(*a).total_cmp(&score(*b)))
        .unwrap_or(0);
    let lo = (best + BINS - 1) % BINS;
    let hi = (best + 1) % BINS;
    // Weighted mean hue of the three bins (on the circle).
    let (mut sx, mut sy) = (0f32, 0f32);
    for (i, k) in [(lo, 1.0), (best, 2.0), (hi, 1.0)] {
        let a = (i as f32 + 0.5) / BINS as f32 * std::f32::consts::TAU;
        sx += a.cos() * weight[i] * k;
        sy += a.sin() * weight[i] * k;
    }
    let h = (sy.atan2(sx) / std::f32::consts::TAU).rem_euclid(1.0);
    let s = (sat[best] / weight[best].max(1e-6)).clamp(0.45, 0.8);
    Some(from_hsv(h, s, 0.95))
}

fn encode_png(img: &RgbaImage) -> Result<Vec<u8>, String> {
    let mut png = Vec::new();
    DynamicImage::ImageRgba8(img.clone())
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .map_err(|e| format!("cover: {e}"))?;
    Ok(png)
}

static NEXT_ID: AtomicU32 = AtomicU32::new(0);

fn cover(url: &str, image: RgbaImage, png: Vec<u8>) -> Cover {
    // kitty image ids: keep them in a range of our own (any u32 > 0 works).
    let id = 0x6d76_0000 + NEXT_ID.fetch_add(1, Ordering::Relaxed) % 0xffff + 1;
    let tint = tint(&image);
    Cover {
        url: url.to_string(),
        id,
        image,
        png,
        tint,
    }
}

/// Fetch (or reuse from the cache) the cover for `url`.
pub fn fetch(url: &str) -> Result<Cover, String> {
    let dir = cache_dir();
    let path = dir.join(format!("{}.png", key(url)));
    if let Ok(png) = fs::read(&path) {
        if let Ok(img) = decode(&png) {
            return Ok(cover(url, img.to_rgba8(), png));
        }
    }
    let img = finish(trim_bars(load(url)?));
    let png = encode_png(&img)?;
    if fs::create_dir_all(&dir).is_ok() {
        prune(&dir, 300);
        let tmp = dir.join(format!("{}.tmp", key(url)));
        if fs::write(&tmp, &png).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
    }
    Ok(cover(url, img, png))
}

/// Keep the cache small: drop the oldest files above `max`.
fn prune(dir: &Path, max: usize) {
    let Ok(rd) = fs::read_dir(dir) else { return };
    let mut files: Vec<_> = rd
        .flatten()
        .filter_map(|e| Some((e.metadata().ok()?.modified().ok()?, e.path())))
        .collect();
    if files.len() <= max {
        return;
    }
    files.sort();
    for (_, p) in files.iter().take(files.len() - max) {
        let _ = fs::remove_file(p);
    }
}

/// The cover as `rows` strings of `cols` half-block cells (top pixel in the foreground,
/// bottom pixel in the background). Transparent corners stay empty.
pub fn blocks(img: &RgbaImage, cols: usize, rows: usize) -> Vec<String> {
    if cols == 0 || rows == 0 {
        return Vec::new();
    }
    let small = image::imageops::resize(img, cols as u32, rows as u32 * 2, FilterType::Triangle);
    (0..rows)
        .map(|r| {
            let mut s = String::new();
            for c in 0..cols {
                let top = small.get_pixel(c as u32, r as u32 * 2).0;
                let bot = small.get_pixel(c as u32, r as u32 * 2 + 1).0;
                match (top[3] > 110, bot[3] > 110) {
                    (true, true) => {
                        let _ = write!(
                            s,
                            "\x1b[38;2;{};{};{};48;2;{};{};{}m▀",
                            top[0], top[1], top[2], bot[0], bot[1], bot[2]
                        );
                    }
                    (true, false) => {
                        let _ = write!(s, "\x1b[0;38;2;{};{};{}m▀", top[0], top[1], top[2]);
                    }
                    (false, true) => {
                        let _ = write!(s, "\x1b[0;38;2;{};{};{}m▄", bot[0], bot[1], bot[2]);
                    }
                    (false, false) => s.push_str("\x1b[0m "),
                }
            }
            s.push_str("\x1b[0m");
            s
        })
        .collect()
}

fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            chunk.get(1).copied().unwrap_or(0),
            chunk.get(2).copied().unwrap_or(0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for (i, shift) in [18, 12, 6, 0].into_iter().enumerate() {
            if i <= chunk.len() {
                out.push(T[(n >> shift) as usize & 63] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// kitty protocol: send the cover and show it at cell (`col`, `row`) (1-based), scaled to
/// `cols` x `rows` cells. The cursor does not move; replies are switched off (`q=2`).
pub fn kitty_show(c: &Cover, col: usize, row: usize, cols: usize, rows: usize) -> String {
    let data = base64(&c.png);
    let mut out = format!("\x1b7\x1b[{row};{col}H");
    let chunks: Vec<&str> = data
        .as_bytes()
        .chunks(4096)
        .map(|b| std::str::from_utf8(b).unwrap_or(""))
        .collect();
    for (i, chunk) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        if i == 0 {
            let _ = write!(
                out,
                "\x1b_Ga=T,f=100,t=d,i={},p=1,c={cols},r={rows},C=1,z=-1,q=2,m={more};{chunk}\x1b\\",
                c.id
            );
        } else {
            let _ = write!(out, "\x1b_Gm={more},q=2;{chunk}\x1b\\");
        }
    }
    out.push_str("\x1b8");
    out
}

/// kitty protocol: remove the picture with this id.
pub fn kitty_delete(id: u32) -> String {
    format!("\x1b_Ga=d,d=I,i={id},q=2\x1b\\")
}

/// What the watcher has for the current track.
#[derive(Debug, Clone)]
pub enum ArtState {
    /// No cover URL (or nothing playing).
    None,
    /// Being fetched.
    Loading,
    /// Ready.
    Ready(Arc<Cover>),
    /// Could not be loaded.
    Failed,
}

/// Fetches covers on a background thread whenever the URL changes.
pub struct ArtWatch {
    state: Arc<Mutex<(String, ArtState)>>,
    tx: Sender<String>,
    current: String,
    stop: Arc<AtomicBool>,
}

impl ArtWatch {
    /// Start the fetch thread.
    pub fn start() -> Self {
        let state = Arc::new(Mutex::new((String::new(), ArtState::None)));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel::<String>();
        let (s, st) = (state.clone(), stop.clone());
        let _ = thread::Builder::new().name("mv-art".into()).spawn(move || {
            while let Ok(mut url) = rx.recv() {
                while let Ok(newer) = rx.try_recv() {
                    url = newer;
                }
                if st.load(Ordering::Relaxed) {
                    return;
                }
                let result = match fetch(&url) {
                    Ok(c) => ArtState::Ready(Arc::new(c)),
                    Err(_) => ArtState::Failed,
                };
                if let Ok(mut g) = s.lock() {
                    if g.0 == url {
                        g.1 = result;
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

    /// Tell the watcher the cover URL of what is playing (cheap when unchanged).
    pub fn update(&mut self, url: &str) {
        if url == self.current {
            return;
        }
        self.current = url.to_string();
        if let Ok(mut g) = self.state.lock() {
            *g = if url.is_empty() {
                (String::new(), ArtState::None)
            } else {
                let _ = self.tx.send(url.to_string());
                (url.to_string(), ArtState::Loading)
            };
        }
    }

    /// Current state.
    pub fn state(&self) -> ArtState {
        self.state
            .lock()
            .map(|g| g.1.clone())
            .unwrap_or(ArtState::None)
    }
}

impl Drop for ArtWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// A small cover for tests elsewhere.
#[cfg(test)]
pub fn tests_cover() -> Arc<Cover> {
    Arc::new(cover(
        "test",
        RgbaImage::from_pixel(8, 8, Rgba([10, 20, 200, 255])),
        vec![0],
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_file_urls_and_keys() {
        assert_eq!(
            file_path("file:///tmp/a%20b.png"),
            Some(PathBuf::from("/tmp/a b.png"))
        );
        assert_eq!(file_path("https://x/y.png"), None);
        assert_eq!(key("abc"), key("abc"));
        assert_ne!(key("abc"), key("abd"));
    }

    #[test]
    fn base64_matches_the_rfc() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn trims_bars_crops_square_and_rounds_corners() {
        let mut im = RgbaImage::from_pixel(480, 360, Rgba([0, 0, 0, 255]));
        for y in 45..315 {
            for x in 0..480 {
                im.put_pixel(x, y, Rgba([40, 90, 220, 255]));
            }
        }
        let t = trim_bars(DynamicImage::ImageRgba8(im));
        assert_eq!((t.width(), t.height()), (480, 270));
        let f = finish(t);
        assert_eq!(f.dimensions(), (SIDE, SIDE));
        assert_eq!(f.get_pixel(0, 0).0[3], 0, "corner is transparent");
        assert_eq!(f.get_pixel(SIDE / 2, SIDE / 2).0[3], 255);
        let dark = DynamicImage::ImageRgba8(RgbaImage::from_pixel(50, 50, Rgba([0, 0, 0, 255])));
        assert_eq!(trim_bars(dark).width(), 50, "a dark picture keeps its size");
    }

    #[test]
    fn tint_finds_the_vivid_colour() {
        // Mostly dark grey with a blue figure: the tint is blue.
        let mut im = RgbaImage::from_pixel(60, 60, Rgba([30, 30, 34, 255]));
        for y in 10..50 {
            for x in 20..40 {
                im.put_pixel(x, y, Rgba([70, 90, 200, 255]));
            }
        }
        let Rgb(r, g, b) = tint(&im).expect("blue tint");
        assert!(b > 200 && b > r && b > g, "{r} {g} {b}");
        let grey = RgbaImage::from_pixel(40, 40, Rgba([128, 128, 128, 255]));
        assert_eq!(tint(&grey), None);
    }

    #[test]
    fn half_blocks_fill_the_box() {
        let im = RgbaImage::from_pixel(64, 64, Rgba([200, 10, 10, 255]));
        let rows = blocks(&im, 10, 5);
        assert_eq!(rows.len(), 5);
        assert!(rows.iter().all(|r| r.matches('▀').count() == 10));
    }

    #[test]
    fn kitty_commands() {
        let c = cover("x", RgbaImage::new(2, 2), vec![1, 2, 3, 4, 5]);
        let s = kitty_show(&c, 3, 2, 20, 10);
        assert!(s.starts_with("\x1b7\x1b[2;3H\x1b_Ga=T,f=100"));
        assert!(s.contains(",c=20,r=10,") && s.contains("q=2,m=0;AQIDBAU=\x1b\\"));
        assert!(s.ends_with("\x1b8"));
        assert!(kitty_delete(c.id).contains(&format!("i={}", c.id)));
    }

    #[test]
    fn fetches_and_caches_a_local_cover() {
        let dir = std::env::temp_dir().join(format!("mv-art-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let src = dir.join("c.png");
        RgbaImage::from_pixel(300, 200, Rgba([200, 100, 50, 255]))
            .save(&src)
            .unwrap();
        // Load directly (the cache dir is per user; this test must not touch it).
        let img = finish(trim_bars(load(&crate::sys::file_url(&src)).unwrap()));
        assert_eq!(img.dimensions(), (SIDE, SIDE));
        let png = encode_png(&img).unwrap();
        assert_eq!(decode(&png).unwrap().width(), SIDE);
        fs::remove_dir_all(&dir).unwrap();
    }
}
