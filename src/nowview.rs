//! The "now playing" card: the cover, the title (large in kitty), the artist, a thin
//! progress line and the times. Two shapes:
//!
//! * [`NowView::card`] – a column next to the lyrics (wide terminals);
//! * [`NowView::strip`] – a small cover with the text beside it, above the lyrics.
//!
//! Both return rows of exactly the requested width, and where the cover goes when the
//! terminal shows real pictures (kitty protocol): `app` places it there.

use crate::art::{self, ArtState, Protocol};
use crate::lyricsview::{bar, cells, mmss, row_string, Align, Cell, Tones};
use crate::player::{NowPlaying, Status};

/// Where the cover picture goes, relative to the card (0-based cells).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Place {
    /// Column.
    pub col: usize,
    /// Row.
    pub row: usize,
    /// Width in cells.
    pub cols: usize,
    /// Height in cells.
    pub rows: usize,
}

/// Builds one row out of pieces of known width.
struct Row {
    s: String,
    w: usize,
}

impl Row {
    fn new() -> Self {
        Self {
            s: String::new(),
            w: 0,
        }
    }
    fn space(&mut self, n: usize) -> &mut Self {
        self.s.push_str(&" ".repeat(n));
        self.w += n;
        self
    }
    /// Move over `n` cells without writing (they belong to a picture or big text).
    fn skip(&mut self, n: usize) -> &mut Self {
        if n > 0 {
            self.s.push_str(&format!("\x1b[{n}C"));
            self.w += n;
        }
        self
    }
    fn text(&mut self, c: &[Cell], width: usize, align: Align, scale: usize) -> &mut Self {
        self.s.push_str(&row_string(c, width, align, scale));
        self.w += width;
        self
    }
    fn raw(&mut self, s: &str, width: usize) -> &mut Self {
        // `s` is `width` cells wide (escape sequences do not count).
        self.s.push_str(s);
        self.w += width;
        self
    }
    fn end(&mut self, width: usize) -> String {
        let rest = width.saturating_sub(self.w);
        self.space(rest);
        std::mem::take(&mut self.s)
    }
}

/// The card; caches the half-block rendering of the cover.
#[derive(Debug, Default)]
pub struct NowView {
    blocks: Option<(u32, usize, usize, Vec<String>)>,
}

/// What to draw for the cover box.
enum CoverRows<'a> {
    /// Leave it to the picture.
    Picture,
    /// Half-block rows.
    Blocks(&'a [String]),
    /// A frame with a note in it (no cover, or still loading).
    Frame,
}

impl NowView {
    /// A new view.
    pub fn new() -> Self {
        Self::default()
    }

    fn cover_rows(
        &mut self,
        state: &ArtState,
        protocol: Protocol,
        cols: usize,
        rows: usize,
    ) -> CoverRows<'_> {
        match (state, protocol) {
            (ArtState::Ready(_), Protocol::Kitty) => CoverRows::Picture,
            (ArtState::Ready(c), Protocol::Blocks) => {
                let fresh = !matches!(&self.blocks, Some((id, w, h, _)) if (*id, *w, *h) == (c.id, cols, rows));
                if fresh {
                    self.blocks = Some((c.id, cols, rows, art::blocks(&c.image, cols, rows)));
                }
                match &self.blocks {
                    Some((_, _, _, b)) => CoverRows::Blocks(b),
                    None => CoverRows::Frame,
                }
            }
            _ => CoverRows::Frame,
        }
    }

    /// The card column, `w` x `h` cells. `aspect` is a cell's height / width (so the
    /// cover is square), `big` draws the title at double size.
    #[allow(clippy::too_many_arguments)]
    pub fn card(
        &mut self,
        np: Option<&NowPlaying>,
        pos: u64,
        state: &ArtState,
        protocol: Protocol,
        (w, h): (usize, usize),
        aspect: f32,
        t: &Tones,
        big: bool,
    ) -> (Vec<String>, Option<Place>) {
        let m = 3;
        let inner = w.saturating_sub(2 * m).max(1);
        let big = big && inner >= 16;
        let title_h = if big { 2 } else { 1 };
        let info = title_h + 4;
        let show_cover = protocol != Protocol::Off;
        let mut cw = inner;
        let mut ch = if show_cover {
            (cw as f32 / aspect).round() as usize
        } else {
            0
        };
        let max_ch = h.saturating_sub(info + 3);
        if ch > max_ch {
            ch = max_ch;
            cw = ((ch as f32 * aspect).round() as usize).min(inner);
        }
        if ch < 4 {
            ch = 0;
            cw = inner;
        }
        let x = m + (inner - cw) / 2;
        let total = ch + usize::from(ch > 0) + info;
        let top = h.saturating_sub(total) / 2;
        let mut out = vec![" ".repeat(w); h];
        let mut place = None;
        if ch > 0 {
            let rows = self.cover_rows(state, protocol, cw, ch);
            for r in 0..ch {
                let mut row = Row::new();
                row.space(x);
                match &rows {
                    CoverRows::Picture => {
                        row.space(cw);
                    }
                    CoverRows::Blocks(b) => {
                        row.raw(b.get(r).map_or("", String::as_str), cw);
                    }
                    CoverRows::Frame => {
                        row.raw(&frame_row(r, ch, cw, t), cw);
                    }
                }
                out[top + r] = row.end(w);
            }
            if matches!(rows, CoverRows::Picture) {
                place = Some(Place {
                    col: x,
                    row: top,
                    cols: cw,
                    rows: ch,
                });
            }
        }
        let mut y = top + ch + usize::from(ch > 0);
        let (artist, title, frac, times) = text_of(np, pos);
        // Title (large) and artist.
        let scale = if big { 2 } else { 1 };
        out[y] = Row::new()
            .space(x)
            .text(&cells(&title, t.bright, true), cw, Align::Left, scale)
            .end(w);
        if big {
            // The row under the big title belongs to it.
            out[y + 1] = Row::new().space(x).skip(cw - cw % 2).space(cw % 2).end(w);
        }
        y += title_h;
        out[y] = Row::new()
            .space(x)
            .text(&cells(&artist, t.at(0.55), false), cw, Align::Left, 1)
            .end(w);
        y += 2;
        if let Some(f) = frac {
            out[y] = Row::new()
                .space(x)
                .text(&bar(f, cw, t), cw, Align::Left, 1)
                .end(w);
        }
        if let Some((a, b, mid)) = times {
            let mut c = cells(&a, t.at(0.4), false);
            let gap = cw.saturating_sub(a.chars().count() + b.chars().count());
            let lead = gap.saturating_sub(mid.chars().count()) / 2;
            c.extend(cells(&" ".repeat(lead), t.at(0.4), false));
            c.extend(cells(&mid, t.at(0.5), false));
            c.extend(cells(
                &" ".repeat(gap.saturating_sub(lead + mid.chars().count())),
                t.at(0.4),
                false,
            ));
            c.extend(cells(&b, t.at(0.4), false));
            out[y + 1] = Row::new().space(x).text(&c, cw, Align::Left, 1).end(w);
        }
        (out, place)
    }

    /// A strip `w` x `h` cells: small cover on the left, the text beside it.
    #[allow(clippy::too_many_arguments)]
    pub fn strip(
        &mut self,
        np: Option<&NowPlaying>,
        pos: u64,
        state: &ArtState,
        protocol: Protocol,
        (w, h): (usize, usize),
        aspect: f32,
        t: &Tones,
    ) -> (Vec<String>, Option<Place>) {
        let ch = if protocol == Protocol::Off {
            0
        } else {
            h.saturating_sub(2)
        };
        let cw = (ch as f32 * aspect).round() as usize;
        let x = 2;
        let mut out = vec![" ".repeat(w); h];
        let mut place = None;
        let tx = if ch > 0 { x + cw + 3 } else { x };
        let tw = w.saturating_sub(tx + 2).max(1);
        let (artist, title, frac, times) = text_of(np, pos);
        let rows = if ch > 0 {
            Some(self.cover_rows(state, protocol, cw, ch))
        } else {
            None
        };
        for (r, slot) in out.iter_mut().enumerate() {
            let mut row = Row::new();
            row.space(x);
            if let Some(rows) = &rows {
                if (1..=ch).contains(&r) {
                    match rows {
                        CoverRows::Picture => row.space(cw),
                        CoverRows::Blocks(b) => {
                            row.raw(b.get(r - 1).map_or("", String::as_str), cw)
                        }
                        CoverRows::Frame => row.raw(&frame_row(r - 1, ch, cw, t), cw),
                    };
                } else {
                    row.space(cw);
                }
                row.space(3);
            }
            let line: Vec<Cell> = match r {
                1 => cells(&title, t.bright, true),
                2 => cells(&artist, t.at(0.55), false),
                4 => match (frac, &times) {
                    (Some(f), Some((a, b, mid))) => {
                        let mut c = cells(&format!("{a}  "), t.at(0.4), false);
                        let bw = tw.saturating_sub(a.chars().count() + b.chars().count() + 4);
                        c.extend(bar(f, bw.min(48), t));
                        c.extend(cells(&format!("  {b}"), t.at(0.4), false));
                        if !mid.is_empty() {
                            c.extend(cells(&format!("   {mid}"), t.at(0.5), false));
                        }
                        c
                    }
                    _ => Vec::new(),
                },
                _ => Vec::new(),
            };
            row.text(&line, tw, Align::Left, 1);
            *slot = row.end(w);
        }
        if matches!(rows, Some(CoverRows::Picture)) {
            place = Some(Place {
                col: x,
                row: 1,
                cols: cw,
                rows: ch,
            });
        }
        (out, place)
    }
}

/// (artist, title, progress, (elapsed, remaining, "paused")).
#[allow(clippy::type_complexity)]
fn text_of(
    np: Option<&NowPlaying>,
    pos: u64,
) -> (
    String,
    String,
    Option<f32>,
    Option<(String, String, String)>,
) {
    let Some(np) = np else {
        return (String::new(), "nothing playing".into(), None, None);
    };
    let (artist, title) = crate::lyrics::clean(&np.artist, &np.title);
    let mid = if np.status == Status::Playing {
        String::new()
    } else {
        "paused".into()
    };
    if np.length_ms == 0 {
        return (
            artist,
            title,
            None,
            Some((String::new(), String::new(), mid)),
        );
    }
    let pos = pos.min(np.length_ms);
    (
        artist,
        title,
        Some(pos as f32 / np.length_ms as f32),
        Some((mmss(pos), format!("-{}", mmss(np.length_ms - pos)), mid)),
    )
}

/// One row of a thin rounded frame with a note in the middle (no cover yet).
fn frame_row(r: usize, rows: usize, cols: usize, t: &Tones) -> String {
    let c = t.at(0.16);
    let line = if cols < 2 {
        " ".repeat(cols)
    } else if r == 0 {
        format!("╭{}╮", "─".repeat(cols - 2))
    } else if r + 1 == rows {
        format!("╰{}╯", "─".repeat(cols - 2))
    } else if r == rows / 2 {
        let left = (cols - 2) / 2;
        format!("│{}♪{}│", " ".repeat(left), " ".repeat(cols - 3 - left))
    } else {
        format!("│{}│", " ".repeat(cols - 2))
    };
    format!("\x1b[0;38;2;{};{};{}m{line}\x1b[0m", c.0, c.1, c.2)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lyricsview::tests::strip as visible;
    use crate::theme::Palette;
    use std::time::Instant;

    fn np() -> NowPlaying {
        NowPlaying {
            player: "spotify".into(),
            status: Status::Playing,
            artist: "brooklynbloodpop".into(),
            title: "cannibal".into(),
            album: String::new(),
            length_ms: 200_000,
            position_ms: 50_000,
            url: String::new(),
            art_url: "https://x".into(),
            read_at: Instant::now(),
        }
    }

    #[test]
    fn card_has_cover_title_artist_and_times() {
        let t = Tones::new(&Palette::default());
        let mut v = NowView::new();
        let (rows, place) = v.card(
            Some(&np()),
            50_000,
            &ArtState::Loading,
            Protocol::Blocks,
            (40, 34),
            2.0,
            &t,
            false,
        );
        assert_eq!(rows.len(), 34);
        let text: Vec<String> = rows.iter().map(|r| visible(r)).collect();
        assert!(text.iter().all(|r| r.chars().count() == 40), "{text:#?}");
        assert!(place.is_none(), "no picture while loading");
        let frame = text.iter().position(|r| r.contains('╭')).unwrap();
        let title = text.iter().position(|r| r.trim() == "cannibal").unwrap();
        assert!(title > frame + 10, "title under the cover");
        assert_eq!(text[title + 1].trim(), "brooklynbloodpop");
        assert!(text[title + 3].contains('━') && text[title + 3].contains('─'));
        assert!(text[title + 4].contains("0:50") && text[title + 4].contains("-2:30"));
        // Cover square: 34 cols wide, 17 rows high at aspect 2.
        assert_eq!(text.iter().filter(|r| r.contains('│')).count() + 2, 17);
    }

    #[test]
    fn card_places_the_picture_in_kitty() {
        let t = Tones::new(&Palette::default());
        let c = crate::art::tests_cover();
        let mut v = NowView::new();
        let (rows, place) = v.card(
            Some(&np()),
            0,
            &ArtState::Ready(c),
            Protocol::Kitty,
            (40, 20),
            2.0,
            &t,
            true,
        );
        let p = place.expect("picture placed");
        assert!(p.rows <= 20 - 9 && p.cols == (p.rows as f32 * 2.0).round() as usize);
        let big = rows
            .iter()
            .find(|r| r.contains("\x1b]66;s=2;cannibal"))
            .is_some();
        assert!(big, "title at double size");
    }

    #[test]
    fn strip_has_text_beside_the_cover() {
        let t = Tones::new(&Palette::default());
        let mut v = NowView::new();
        let (rows, place) = v.strip(
            Some(&np()),
            50_000,
            &ArtState::None,
            Protocol::Blocks,
            (80, 7),
            2.0,
            &t,
        );
        assert!(place.is_none());
        let text: Vec<String> = rows.iter().map(|r| visible(r)).collect();
        assert!(text[1].contains("╭") && text[1].contains("cannibal"));
        assert!(text[2].contains("brooklynbloodpop"));
        assert!(text[4].contains("0:50") && text[4].contains('━'));
        assert!(text.iter().all(|r| r.chars().count() == 80));
    }
}
