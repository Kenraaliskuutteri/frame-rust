#!/usr/bin/env bash
# Run on the host as the desktop user, once per installation or plugin update.
set -euo pipefail
plugin=io.github.frame_rust.wallpaper
src="$(dirname "$0")/../plasma/wallpapers/$plugin"
dest="${XDG_DATA_HOME:-$HOME/.local/share}/plasma/wallpapers/$plugin"
config="${XDG_CONFIG_HOME:-$HOME/.config}/user-tmpfiles.d/frame-rust-plasma.conf"
# Keep a copy of any different user plugin before updating it.
if [[ -d "$dest" ]] && ! diff -qr "$src" "$dest" >/dev/null; then
    backup=$(mktemp -d "${XDG_DATA_HOME:-$HOME/.local/share}/frame-rust-plugin.XXXXXXXX")
    cp -a "$dest/." "$backup/"
    echo "Previous user plugin saved in $backup"
fi
mkdir -p "$(dirname "$config")" "$dest"
echo 'd %t/frame-rust-plasma 0700 - - -' > "$config"
# tmpfiles handles future logins. Prepare the current session too.
install -d -m700 "${XDG_RUNTIME_DIR:?Run this from your Plasma session}/frame-rust-plasma"
cp -R "$src/." "$dest/"
echo 'Select Frame in Desktop and Wallpaper settings on each display. If already selected, log out and back in.'
