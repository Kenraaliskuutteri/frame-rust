#!/usr/bin/env bash
# Build a local x86_64 bundle. Frame uses the native build dependencies, while
# libmpv and its missing dependencies are built against the runtime's FFmpeg.
set -euo pipefail
# shellcheck source=common.sh
source "$(dirname "${BASH_SOURCE[0]}")/common.sh"

[[ $(uname -m) == x86_64 ]] || die "Flatpak packaging requires x86_64"
out="${1:-$REPO_DIR/dist}"
cache="$TARGET_DIR/flatpak-cache"
mkdir -p "$cache" "$out"
work=$(mktemp -d "$(realpath "$TARGET_DIR")/flatpak.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
app="$work/app"
files="$app/files"
src="$work/src"
mkdir "$src"
flatpak build-init "$app" "$APP_ID" org.freedesktop.Sdk//26.08 org.gnome.Platform//51

while read -r hash url; do
    if [[ ! -f "$cache/$hash" ]]; then
        curl --fail --location --retry 3 "$url" -o "$work/archive"
        echo "$hash  $work/archive" | sha256sum --check
        mv "$work/archive" "$cache/$hash"
    fi
    echo "$hash  $cache/$hash" | sha256sum --check
    tar -xf "$cache/$hash" -C "$src"
done < "$PACKAGING_DIR/flatpak/sources"
cp "$PACKAGING_DIR/flatpak/build-media.sh" "$src/"
flatpak build --bind-mount="/src=$src" --build-dir=/src "$app" bash build-media.sh
rm -rf "$files/include" "$files/lib/pkgconfig" "$files/share"
rm -f "$files/lib/libass.a"

build_binaries
install_tree "$files"
# Only the manager is exported. The worker runs inside the same sandbox.
rm "$files/share/applications/io.github.frame_rust.Wallpaper.desktop"
sed -i '/^describes third-party components/,+1c\describes third-party components. Bundled libraries have licenses under /app/share/licenses.' \
    "$files/share/doc/frame-rust/copyright"
install -Dm755 "$PACKAGING_DIR/flatpak/setup-plasma.sh" "$files/share/frame-rust/setup-plasma.sh"
install -Dm644 "$REPO_DIR/LICENSE" "$files/share/licenses/frame-rust/LICENSE"
for license in "$src"/*/{LICENSE,LICENSE.txt,LICENSE-MIT,LICENSE.GPL,LICENSE.LGPL,COPYING}; do
    [[ -f "$license" ]] || continue
    install -Dm644 "$license" "$files/share/licenses/${license#"$src/"}"
done

steam=()
# Flatpak resolves the tilde for the user who installs the bundle.
# shellcheck disable=SC2088
for root in '~/.local/share/Steam' '~/.var/app/com.valvesoftware.Steam/.local/share/Steam'; do
    for path in libraryfolders.vdf workshop/content/431960 common/wallpaper_engine; do
        steam+=("--filesystem=$root/steamapps/$path:ro")
    done
done
flatpak build-finish --command=frame-rust --share=network --device=dri \
    --socket=wayland --socket=pulseaudio --filesystem=xdg-run/frame-rust-plasma:ro \
    --filesystem=xdg-download:ro --filesystem=xdg-videos:ro "${steam[@]}" \
    --talk-name=io.github.frame_rust.Wallpaper \
    --talk-name=org.kde.StatusNotifierWatcher --talk-name='org.mpris.MediaPlayer2.*' \
    --system-talk-name=org.freedesktop.login1 --system-talk-name=org.freedesktop.UPower "$app"
flatpak build-export "$work/repo" "$app" stable
bundle="$out/frame-rust-$(workspace_version)-x86_64.flatpak"
flatpak build-bundle "$work/repo" "$bundle" "$APP_ID" stable
echo "Built $bundle"
