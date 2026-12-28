#!/usr/bin/env bash
# Build musicvisualizer and install it for the current user (no root needed):
#   ~/.local/bin/musicvisualizer and a menu entry for the GPU window.
#   ./install.sh            install
#   ./install.sh uninstall  remove it again
set -euo pipefail
cd "$(dirname "$0")"
bin="${PREFIX:-$HOME/.local}/bin"
apps="${XDG_DATA_HOME:-$HOME/.local/share}/applications"

if [[ ${1:-} == uninstall ]]; then
  rm -f "$bin/musicvisualizer" "$apps/musicvisualizer.desktop"
  echo "removed (lyrics cache stays in ${XDG_CACHE_HOME:-$HOME/.cache}/musicvisualizer)"
  exit 0
fi

for tool in cargo pw-record playerctl; do
  command -v "$tool" >/dev/null || missing+=" $tool"
done
if [[ -n ${missing:-} ]]; then
  echo "missing:$missing"
  echo "on Arch:  sudo pacman -S --needed rust pipewire playerctl"
  [[ $missing == *cargo* ]] && exit 1
fi

cargo build --release --locked
install -Dm755 target/release/musicvisualizer "$bin/musicvisualizer"
install -Dm644 musicvisualizer.desktop "$apps/musicvisualizer.desktop"
sed -i "s|^Exec=.*|Exec=$bin/musicvisualizer window|" "$apps/musicvisualizer.desktop"
echo "installed: $bin/musicvisualizer"
case ":$PATH:" in *":$bin:"*) ;; *) echo "note: add $bin to your PATH" ;; esac
