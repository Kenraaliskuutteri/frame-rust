# Flatpak for Linux

This experimental x86_64 bundle uses the same Wayland backends as native Frame.
The GNOME runtime supplies GTK and WebKitGTK on all desktops. Only the Plasma
setup has been tested on a live desktop with this bundle.

## Download a release

For releases that include a Flatpak, download `frame-rust-<version>-x86_64.flatpak`
and `SHA256SUMS-flatpak.txt` from the same
[GitHub release](https://github.com/aliumutidiz/frame-rust/releases).
Run `sha256sum --check SHA256SUMS-flatpak.txt` in the download directory before installing.
The release workflow also generates a GitHub build provenance attestation for the bundle.

## Download a GitHub Actions artifact

Open a successful **Flatpak** run for a pull request or a push to `main`. Download the
`frame-rust-flatpak` artifact within seven days and extract it. Follow the install
steps below using the path to the extracted bundle.

## Build locally

Start with the [native Linux build dependencies](../linux.md), Flatpak, curl and
a configured Flathub remote. From the repository root, run

```sh
flatpak install --user flathub org.freedesktop.Sdk//26.08 org.gnome.Platform//51
linux/packaging/build-flatpak.sh
```

The script compiles Frame on the host and builds libmpv and its dependencies in
the SDK. It verifies source archives against the hashes in `linux/packaging/flatpak/sources`
and caches them under `target/flatpak-cache`. Use a host with library versions compatible
with GNOME 51. Locally built bundles are unsigned.

## Install

Quit any running native Frame instance, including its tray icon. Run the following
as your desktop user, using the path to the bundle you downloaded or built.

```sh
flatpak install --user --bundle ./dist/frame-rust-3.7.0-x86_64.flatpak
app=io.github.frame_rust.Manager
```

Follow the section for your desktop, then launch with `flatpak run io.github.frame_rust.Manager`.
The sandbox has its own settings and library.

### Layer-shell compositors

On Hyprland and other compositors with `wlr-layer-shell`, launch Frame directly.
No desktop plugin is needed.

### GNOME Shell

Enable the matching Frame extension on the host. If it is already installed
by a native package, skip the copy. Otherwise, copy the bundled extension
from the same terminal. This command stops if a user copy already exists.

```sh
uuid=frame-rust@zamiul-rashid.github.io
extensions="${XDG_DATA_HOME:-$HOME/.local/share}/gnome-shell/extensions"
mkdir -p "$extensions" && mkdir "$extensions/$uuid" &&
    cp -R "$(flatpak info --user --show-location "$app")/files/share/gnome-shell/extensions/$uuid/." "$extensions/$uuid/"
```

After copying, log out and back in so GNOME discovers the extension. Enable it
on the host with `gnome-extensions enable frame-rust@zamiul-rashid.github.io`.
The sandbox can contact the Frame extension but cannot enable Shell extensions.

### KDE Plasma 6

Install the Qt Wayland Compositor and XdgShell QML modules on the host.
Run the plugin setup script from the same terminal as the install command.

```sh
bash "$(flatpak info --user --show-location "$app")/files/share/frame-rust/setup-plasma.sh"
```

The script installs a user copy of the wallpaper plugin that takes precedence
over a system package. It backs up a different user copy and prints its location.
It also creates a private socket directory and a systemd user tmpfiles rule to
recreate it on login. Run setup again after updating the plugin.

If Frame was already selected, log out and back in to reload the plugin.
Select **Frame** in **Desktop and Wallpaper** on each display.

## Testing and limits

Try an image or video in Downloads or Videos, then a scene. Check both displays,
the tray and switching wallpapers. The app can read these folders and the default
Steam Wallpaper Engine assets and Workshop folders. For a different library, grant
access only to the folder you need, for example

```sh
flatpak run --filesystem=/mnt/games/wallpapers:ro io.github.frame_rust.Manager
```

Web wallpapers need the Flatpak portal to start a nested WebKit sandbox. To check
the portal from inside Frame, run the following command. It should exit successfully.

```sh
flatpak run --command=flatpak-spawn io.github.frame_rust.Manager \
    --watch-bus --sandbox --no-network --sandbox-expose-path-ro-try=/this_path_doesnt_exist /usr/bin/true
```

Host autostart and external tools such as yt-dlp are outside
this first version.

## Remove

On Plasma, switch away from Frame first. Quit the app and run
`flatpak uninstall --user io.github.frame_rust.Manager`.

On GNOME, if you copied the extension above and no other installation needs it,
run `gnome-extensions uninstall frame-rust@zamiul-rashid.github.io`.

On Plasma, remove the user plugin
with `kpackagetool6 --type Plasma/Wallpaper --remove io.github.frame_rust.wallpaper`
if no other installation needs it. Restore any saved plugin directory to
`${XDG_DATA_HOME:-$HOME/.local/share}/plasma/wallpapers/io.github.frame_rust.wallpaper`.
Remove `${XDG_CONFIG_HOME:-$HOME/.config}/user-tmpfiles.d/frame-rust-plasma.conf`
when no longer using the Flatpak.
