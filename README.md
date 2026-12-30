# musicvisualizer

[![build](https://github.com/TMGsulav/Music-Visualizer/actions/workflows/build.yml/badge.svg)](https://github.com/TMGsulav/Music-Visualizer/actions/workflows/build.yml)
[![license: GPL-3.0-or-later](https://img.shields.io/badge/license-GPL--3.0--or--later-blue)](LICENSE)

A terminal music visualizer with synced lyrics and album covers, for Linux and Windows.
It follows whatever is playing (Spotify, a browser, mpv, ...), shows the cover, lights
up the lyrics word by word, and takes its colours from the cover. Written in Rust.

![Demo: cover, synced lyrics and the visualizer modes](docs/media/demo.gif)

<sub>[Full demo video (MP4, 56 s)](docs/media/demo.mp4)</sub>

| Full window | Floating window | Small window |
|---|---|---|
| ![Cover, lyrics and spectrum bars in a full kitty window](docs/media/card-layout.png) | ![Cover strip, lyrics and the visualizer in a floating window on the desktop](docs/media/desktop-window.png) | ![Compact layout with the terrain scene](docs/media/small-window.png) |

## Features

- **Synced lyrics** from a `.lrc` file next to the song, the local cache, or
  [LRCLIB](https://lrclib.net) (free, no account). Words light up as they are sung, the
  following lines fade out, and the text scrolls smoothly. Video titles such as
  "Artist - Song (Official Video)" are cleaned up before the lookup.
- **Album cover** drawn as a real picture in kitty, Ghostty and WezTerm, and with half
  blocks in other terminals. The interface takes its colours from the cover.
- **Ten visualizer modes:** spectrum bars, mirror and waveform, plus seven scenes based
  on the example shaders of
  [bradleybauer/music_visualizer](https://github.com/bradleybauer/music_visualizer):
  `retro`, `star`, `spectrogram`, `ring`, `ripples`, `peaks` and `terrain`.
- **Layouts that fit the window:** cover beside the lyrics when the terminal is wide,
  a compact strip when it is small, lyrics only with `musicvisualizer lyrics`.
- **Light on resources:** no extra audio server, and it stops redrawing when there is
  no sound.
- **Linux extras:** a GPU window with glowing beams, and a click-through strip behind
  your windows (Hyprland, Sway and other wlroots compositors).

## Install

### Linux

Needs PipeWire (`pw-record`, or `parec` from pipewire-pulse), `playerctl`, and Rust.
On Arch:

```bash
sudo pacman -S --needed rust pipewire playerctl
git clone https://github.com/TMGsulav/Music-Visualizer.git
cd Music-Visualizer
./install.sh        # installs ~/.local/bin/musicvisualizer, no root needed
```

### Windows

Download `musicvisualizer-windows-x64.exe` from
[Releases](https://github.com/TMGsulav/Music-Visualizer/releases) and run it in
Windows Terminal:

```powershell
.\musicvisualizer-windows-x64.exe
```

Nothing else is needed. It records what your speakers play (WASAPI loopback) and reads
the song, position and cover from the Windows media controls that Spotify, browsers and
most players report to. In Windows Terminal the cover is drawn with half blocks; WezTerm
shows the real picture. The GPU window and desktop strip are Linux only.

To build from source on either system, install Rust from <https://rustup.rs> and run
`cargo build --release`.

## Usage

```bash
musicvisualizer                  # visualizer, cover and lyrics
musicvisualizer lyrics           # lyrics only, full screen
musicvisualizer lyrics --dump    # print the current song's lyrics (LRC) and exit
musicvisualizer --no-lyrics      # visualizer only
musicvisualizer --mode terrain   # start in a given mode
musicvisualizer --art blocks     # cover as half blocks (--art off hides it)
musicvisualizer --text normal    # normal-size lyrics in kitty
musicvisualizer window           # Linux: GPU window
musicvisualizer desktop          # Linux: GPU strip on the desktop
```

| Key | Action |
|---|---|
| `m` | next mode |
| `v` | visualizer on / off |
| `l` | lyrics on / off |
| `a` | cover on / off |
| `b` | big / normal text (kitty) |
| `+` `-` | move the lyrics 0.25 s earlier / later; `0` resets |
| `q` | quit |

A Hyprland keybinding, for example:

```ini
bind = $mainMod, V, exec, kitty --class musicvisualizer -e musicvisualizer
```

## Configuration

`musicvisualizer config` prints the default settings (mode, bands, smoothing,
sensitivity, frequency range, capture backend). Save them to
`~/.config/musicvisualizer/config` on Linux or `%APPDATA%\musicvisualizer\config` on
Windows and edit them there.

Colours come from the album cover. Without a cover they come from
`~/.config/musicvisualizer/palette` (lines such as `primary=#rrggbb`, `foreground=`,
`accent=`, `background=`) or from pywal's `~/.cache/wal/colors.json`. Both files are
watched, so a theme change recolours a running visualizer.

## Privacy

Audio never leaves your computer. To find lyrics, only the artist, title, album and track
length are sent to lrclib.net. Covers are downloaded from the address the player gives.
Lyrics and covers are cached (`~/.cache/musicvisualizer`, or
`%LOCALAPPDATA%\musicvisualizer` on Windows), so each song is looked up once.

## Development

```bash
cargo test
cargo clippy --all-targets -- -D warnings
```

| Module | Purpose |
|---|---|
| `capture` | Audio capture on its own thread: `pw-record` / `parec` on Linux, WASAPI loopback on Windows |
| `fft`, `dsp` | FFT, frequency bands, smoothing, waveform |
| `render`, `term`, `scenes` | The terminal modes, in true colour with half blocks and braille |
| `player` | The playing track and its position: `playerctl` on Linux, the media controls on Windows |
| `lyrics`, `lyricsview` | LRC parsing, lookup and cache; the word-by-word lyrics view |
| `art`, `nowview` | Covers (download, crop, colour), kitty pictures or half blocks; the now-playing card |
| `beam`, `gpu` | The Linux GPU window and desktop strip (Wayland, EGL, OpenGL ES 3) |
| `theme`, `sys` | Colours; platform differences (folders, terminal, keys) |

Every push builds and tests on Linux and Windows (GitHub Actions); tagged versions
attach both builds to a release.

## Credits

- The GPU beams are a Rust port of
  [bradleybauer/music_visualizer](https://github.com/bradleybauer/music_visualizer) by
  Bradley Bauer, and the terminal scenes follow its example shaders.
- Synced lyrics come from [LRCLIB](https://lrclib.net).

## License

musicvisualizer shows the lyrics, cover and a live visualization of the song you are
playing, right in your terminal.
Copyright (C) 2026 Sulav Tamang

This program is free software: you can redistribute it and/or modify it under the terms
of the GNU General Public License as published by the Free Software Foundation, either
version 3 of the License, or (at your option) any later version.

This program is distributed in the hope that it will be useful, but WITHOUT ANY
WARRANTY; without even the implied warranty of MERCHANTABILITY or FITNESS FOR A
PARTICULAR PURPOSE. See the [GNU General Public License](LICENSE) for more details.

The parts ported from bradleybauer/music_visualizer remain copyright Bradley Bauer, under
the same license.
