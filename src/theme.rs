//! Colour palette.
//!
//! A palette file holds `key=#rrggbb` lines (`primary`, `foreground`, `accent`,
//! `background`); pywal's `colors.json` works too. The visualizer polls the file's
//! modification time and applies new colours without restarting, so a theme script
//! (or `wal`) can recolour it live.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// An sRGB colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

/// Parse `#rrggbb` (the leading `#` is optional).
pub fn parse_hex(s: &str) -> Option<Rgb> {
    let h = s.trim().trim_start_matches('#');
    if h.len() != 6 || !h.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let byte = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).ok();
    Some(Rgb(byte(0)?, byte(2)?, byte(4)?))
}

/// Linear interpolation between two colours, `t` clamped to `[0, 1]`.
pub fn lerp(a: Rgb, b: Rgb, t: f32) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let mix = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Rgb(mix(a.0, b.0), mix(a.1, b.1), mix(a.2, b.2))
}

/// Colours used by the visualizer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Palette {
    /// Main accent (peaks); crimson by default.
    pub primary: Rgb,
    /// Foreground (low levels, text); silver by default.
    pub foreground: Rgb,
    /// Deep accent (rings, baseline).
    pub accent: Rgb,
    /// Desktop background (the GPU window's backdrop).
    pub background: Rgb,
}

impl Default for Palette {
    fn default() -> Self {
        Self {
            primary: Rgb(0xe6, 0x0f, 0x34),
            foreground: Rgb(0xc8, 0xd2, 0xdc),
            accent: Rgb(0x8b, 0x0a, 0x20),
            background: Rgb(0x0d, 0x0d, 0x10),
        }
    }
}

impl Palette {
    /// Parse a palette file; unknown keys and invalid colours are ignored and
    /// missing colours keep their defaults.
    pub fn parse(text: &str) -> Self {
        let mut p = Self::default();
        for line in text.lines() {
            let line = line.trim();
            if line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                continue;
            };
            let Some(color) = parse_hex(value) else {
                continue;
            };
            match key.trim() {
                "primary" => p.primary = color,
                "foreground" => p.foreground = color,
                "accent" => p.accent = color,
                "background" => p.background = color,
                _ => {}
            }
        }
        p
    }
}

impl Palette {
    /// The palette coloured after a cover: `tint` becomes the main colour, a deep shade
    /// of it the accent (text colours stay).
    pub fn tinted(self, tint: Rgb) -> Self {
        Self {
            primary: tint,
            accent: lerp(Rgb(0, 0, 0), tint, 0.5),
            ..self
        }
    }

    /// Move `t` (0..1) of the way towards `to`: colours glide when the song changes.
    pub fn towards(self, to: Self, t: f32) -> Self {
        let step = |a: Rgb, b: Rgb| {
            let c = lerp(a, b, t);
            // Always make progress, so the glide ends exactly on `to`.
            let near = |x: u8, y: u8| if x.abs_diff(y) <= 2 { y } else { x };
            Rgb(near(c.0, b.0), near(c.1, b.1), near(c.2, b.2))
        };
        Self {
            primary: step(self.primary, to.primary),
            foreground: step(self.foreground, to.foreground),
            accent: step(self.accent, to.accent),
            background: step(self.background, to.background),
        }
    }
}

/// Default palette: `$XDG_CONFIG_HOME/musicvisualizer/palette` if it exists, else
/// pywal's `~/.cache/wal/colors.json` if that exists, else the palette path (watched,
/// so creating it later recolours a running visualizer).
pub fn default_palette_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let own = crate::sys::config_home()?.join("musicvisualizer/palette");
    if own.is_file() {
        return Some(own);
    }
    let wal = std::env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| home.map(|h| h.join(".cache")))
        .map(|c| c.join("wal/colors.json"));
    match wal {
        Some(w) if w.is_file() => Some(w),
        _ => Some(own),
    }
}

/// Palette from pywal's `colors.json` (color1 = primary, color4 = accent).
pub fn from_wal(text: &str) -> Option<Palette> {
    let v: serde_json::Value = serde_json::from_str(text).ok()?;
    let get = |section: &str, key: &str| v.get(section)?.get(key)?.as_str().and_then(parse_hex);
    let d = Palette::default();
    Some(Palette {
        primary: get("colors", "color1").unwrap_or(d.primary),
        foreground: get("special", "foreground").unwrap_or(d.foreground),
        accent: get("colors", "color4").unwrap_or(d.accent),
        background: get("special", "background").unwrap_or(d.background),
    })
}

/// Polls a palette file and reloads it when it changes.
#[derive(Debug)]
pub struct ThemeWatcher {
    path: Option<PathBuf>,
    modified: Option<SystemTime>,
    palette: Palette,
}

impl ThemeWatcher {
    /// Watch `path` (or use the built-in palette when `None`).
    pub fn new(path: Option<PathBuf>) -> Self {
        let mut w = Self {
            path,
            modified: None,
            palette: Palette::default(),
        };
        w.poll();
        w
    }

    /// Current palette.
    pub fn palette(&self) -> Palette {
        self.palette
    }

    /// Reload if the file changed; returns `true` when the palette changed.
    pub fn poll(&mut self) -> bool {
        let Some(path) = self.path.as_deref() else {
            return false;
        };
        let modified = mtime(path);
        if modified == self.modified {
            return false;
        }
        self.modified = modified;
        let is_json = path.extension().is_some_and(|e| e == "json");
        let next = match fs::read_to_string(path) {
            Ok(text) if is_json => from_wal(&text).unwrap_or_default(),
            Ok(text) => Palette::parse(&text),
            Err(_) => Palette::default(),
        };
        let changed = next != self.palette;
        self.palette = next;
        changed
    }
}

fn mtime(path: &Path) -> Option<SystemTime> {
    fs::metadata(path).and_then(|m| m.modified()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hex_and_lerps() {
        assert_eq!(parse_hex("#e60f34"), Some(Rgb(0xe6, 0x0f, 0x34)));
        assert_eq!(parse_hex("zzzzzz"), None);
        assert_eq!(parse_hex("#fff"), None);
        assert_eq!(lerp(Rgb(0, 0, 0), Rgb(200, 100, 50), 0.5), Rgb(100, 50, 25));
    }

    #[test]
    fn parses_palette_with_defaults() {
        let p = Palette::parse("# theme\nprimary=#112233\nbogus\naccent = #445566\nx=#000000\n");
        assert_eq!(p.primary, Rgb(0x11, 0x22, 0x33));
        assert_eq!(p.accent, Rgb(0x44, 0x55, 0x66));
        assert_eq!(p.foreground, Palette::default().foreground);
    }

    #[test]
    fn reads_pywal_colors() {
        let p = from_wal(r##"{"special":{"background":"#101010","foreground":"#eeeeee"},"colors":{"color1":"#aa0000","color4":"#0000aa"}}"##).unwrap();
        assert_eq!(p.primary, Rgb(0xaa, 0, 0));
        assert_eq!(p.accent, Rgb(0, 0, 0xaa));
        assert_eq!(p.background, Rgb(0x10, 0x10, 0x10));
        assert!(from_wal("not json").is_none());
    }

    #[test]
    fn watcher_reloads_on_change() {
        let dir = std::env::temp_dir().join(format!("mv-theme-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("palette");
        fs::write(&path, "primary=#010203\n").unwrap();
        let mut w = ThemeWatcher::new(Some(path.clone()));
        assert_eq!(w.palette().primary, Rgb(1, 2, 3));
        assert!(!w.poll());
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&path, "primary=#0a0b0c\n").unwrap();
        // Force a different mtime even on coarse-grained filesystems.
        let later = SystemTime::now() + std::time::Duration::from_secs(2);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(later)
            .unwrap();
        assert!(w.poll());
        assert_eq!(w.palette().primary, Rgb(10, 11, 12));
        fs::remove_dir_all(&dir).unwrap();
    }
}
