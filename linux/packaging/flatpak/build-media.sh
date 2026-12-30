#!/usr/bin/env bash
# Runs inside the Freedesktop SDK. Only the source directory and /app are writable.
set -euo pipefail

for module in glad-2.0.8 fast_float-8.0.2 jinja-3.1.6; do
    rmdir "libplacebo-7.351.0/3rdparty/${module%-*}"
    ln -sfnT "/src/$module" "libplacebo-7.351.0/3rdparty/${module%-*}"
done

build() {
    local src=$1
    shift
    meson setup "$src/build" "$src" --prefix=/app --libdir=lib --buildtype=release \
        --wrap-mode=nodownload -Dauto_features=disabled "$@"
    meson install -C "$src/build" --strip
}

build libass-0.17.4 -Dfontconfig=enabled
build libplacebo-7.351.0 -Ddemos=false -Dopengl=enabled
build libdisplay-info-0.3.0
build mpv-0.41.0 -Dcplayer=false -Dlibmpv=true -Dplain-gl=enabled -Degl=enabled \
    -Ddrm=enabled -Dvaapi=enabled -Dvaapi-drm=enabled -Dpulse=enabled
