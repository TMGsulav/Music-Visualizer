# musicvisualizer

A music visualizer for Linux that shows the **synced lyrics** of whatever is playing,
right in your terminal. Written in Rust.

- **Terminal:** just run `musicvisualizer` to get the visualizer and the lyrics together:
  side by side on a wide terminal, stacked on a narrow one. Five modes in true colour
  (spectrum bars, mirror, waveform, circular, pulse).
- **Karaoke lyrics:** the current line fills from left to right as it is sung, word by
  word when the lyrics have word timings (enhanced LRC). The sung part glows a little with
  the music, lines glide up and cross-fade when the line changes, three dots fill up
  during the intro and instrumental breaks, and a header shows the title, the artist and a
  progress bar.
- **Lyrics:** works with any MPRIS player (Spotify, Firefox, Chrome, Brave, mpv, VLC, ...).
  Lyrics come from a `.lrc` file next to a local song, the local cache, or
  [LRCLIB](https://lrclib.net) (free, no account). YouTube titles like
  "Artist - Song (Official Video)" are cleaned before the lookup.
- **GPU:** glowing beams in a Wayland window, or as a click-through strip along the bottom
  of your desktop, behind your windows (Hyprland, Sway and other wlroots compositors).
- **Light:** about 2% of one core while idle, and it stops redrawing when there is no sound.
  It uses your existing PipeWire, with no extra audio server.

## Install

Needs PipeWire (`pw-record`, or `parec` from pipewire-pulse), `playerctl` for lyrics,
and Rust to build. On Arch:

```bash
sudo pacman -S --needed rust pipewire playerctl
git clone https://github.com/TMGsulav/Music-Visualizer.git && cd musicvisualizer
./install.sh              # installs ~/.local/bin/musicvisualizer (no root)
```

## Use

```bash
musicvisualizer                     # visualizer + karaoke lyrics in the terminal
musicvisualizer lyrics              # lyrics only, full screen
musicvisualizer lyrics --dump       # print the current song's lyrics (LRC) and exit
musicvisualizer --no-lyrics         # visualizer only
musicvisualizer --mode circular_spectrum
musicvisualizer window              # GPU window (m / Tab: layout, f: fullscreen, q: quit)
musicvisualizer desktop             # GPU strip on the desktop, behind windows
```

Keys in the terminal: `m` next mode, `l` lyrics on/off, `+` / `-` move the lyrics
earlier / later by 0.25 s (if a player reports its position late), `0` reset, `q` quit.

Hyprland, for example:

```ini
bind = $mainMod, V, exec, kitty --class musicvisualizer -e musicvisualizer
bind = $mainMod SHIFT, V, exec, musicvisualizer window
exec-once = musicvisualizer desktop --height 240
```

## Configure

`musicvisualizer config > ~/.config/musicvisualizer/config` writes the defaults (mode, bands,
smoothing, sensitivity, frequency range, capture backend).

Colours: `~/.config/musicvisualizer/palette` with `primary=#rrggbb`, `foreground=`,
`accent=`, `background=` lines. If you use pywal, its `~/.cache/wal/colors.json` is used
automatically. Either file is watched, so a theme change recolours a running visualizer.

## Privacy

Lyrics lookups send only the artist, title, album and track length to lrclib.net. Results
(and "not found") are cached in `~/.cache/musicvisualizer/lyrics`, so each song is looked
up once. Put an `.lrc` file next to a local song to skip the lookup. Audio never leaves
your machine.

## How it works

| Module | What it does |
|---|---|
| `capture` | Records the default output through `pw-record` (or `parec`), on its own thread, and restarts it when devices change |
| `fft`, `dsp` | FFT, Hann window, log-spaced bands, smoothing, waveform |
| `render`, `term` | The five terminal modes, ANSI true colour |
| `player` | The playing track and its position (`playerctl`), smoothed between reads |
| `lyrics` | LRC parsing, title cleanup, local files, cache, LRCLIB |
| `lyricsview` | Karaoke view: the fill sweep, glide and fade, break dots, header and progress bar |
| `beam`, `gpu` | GPU beams: Wayland (xdg-shell window, wlr layer-shell desktop), EGL, OpenGL ES 3 |
| `theme` | Palette file / pywal colours, reloaded live |

```bash
cargo test && cargo clippy --all-targets -- -D warnings
```

## Credits and license

The GPU beams are a Rust port of
[bradleybauer/music_visualizer](https://github.com/bradleybauer/music_visualizer) by
Bradley Bauer: the beam and phosphor shaders and the audio processing. Synced lyrics
come from [LRCLIB](https://lrclib.net).

GPL-3.0-or-later (see `LICENSE`), the same as the project it ports.
