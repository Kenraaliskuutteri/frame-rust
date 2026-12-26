# frame-rust on GNOME (Wayland)

frame-rust renders live wallpapers behind all windows on every monitor of a GNOME Shell session
on Wayland. GNOME's compositor (Mutter) has no `wlr-layer-shell`, so frame-rust uses two parts:

- the **worker** (`frame-tools run-color`, `run-scene`, `run-live2d`), which opens one ordinary
  Wayland window per monitor and draws into it with Vulkan;
- a small **GNOME Shell extension** (`linux/gnome-shell-extension/frame-rust@zamiul-rashid.github.io`)
  that moves those windows behind everything, hides them from Alt-Tab, the overview and the dash,
  and tells the worker where the cursor and the monitors are and which windows cover them.

Without the extension the worker refuses to start (it would otherwise show up as a normal window).

## Prerequisites

- Ubuntu 26.04 (GNOME Shell 50) on Wayland is the primary target. The extension declares GNOME
  46 to 51. GNOME 46 (Ubuntu 24.04) is the floor and works with documented limits. GNOME 51
  (Ubuntu 26.10) passed tests in a virtual machine with software rendering, with one open
  problem (see "Known limits"). GNOME 47–49 are untested. X11 sessions are out of scope.
- A Vulkan-capable GPU and driver (`vulkaninfo --summary` lists a device).
- The `gnome-extensions` tool (package `gnome-shell`, normally preinstalled).
- To build from source: see [Build prerequisites](MANUAL_TESTS.md#build-prerequisites) (`libwayland-dev` is needed for the Wayland client).

## Install the extension

The `.deb` package already contains the extension. After installing it, log out and back in, then
press **Enable** in the app's notice (or use `gnome-extensions enable` below). See the
[user guide](USER_GUIDE.md#install).

To install it by hand from a source checkout instead, run from the repository root:

```bash
gnome-extensions pack --extra-source=LICENSE linux/gnome-shell-extension/frame-rust@zamiul-rashid.github.io
gnome-extensions install --force frame-rust@zamiul-rashid.github.io.shell-extension.zip
```

Then **log out and log back in**. On Wayland the shell cannot load a newly installed extension
into a running session. After logging in:

```bash
gnome-extensions enable frame-rust@zamiul-rashid.github.io
gnome-extensions info frame-rust@zamiul-rashid.github.io   # State: ACTIVE
```

The extension is enabled in the `user` and `unlock-dialog` session modes (see "Owner questions").

## Run a wallpaper

```bash
cargo run -p frame-tools --release -- run-color --seconds 30
cargo run -p frame-tools --release -- run-scene <scene folder or .pkg>
```

`run-live2d` works the same way. The worker starts one window per monitor and stops cleanly on
Ctrl-C. Press Ctrl-C (or close the terminal) to remove the wallpaper.

### What the worker and the extension do (and why they register)

1. The worker checks that the extension owns `io.github.frame_rust.Wallpaper` on the session bus
   and speaks protocol version 1. If not, it exits with `GnomeExtensionMissing` **before** creating
   any window.
2. It calls `Register()` on `io.github.frame_rust.Wallpaper1`. The extension then adopts only
   windows that belong to a registered worker process (it binds the window's process ID to the
   caller). **Why:** any other program can set the same app id and title, and without this check it
   could make the extension pin, resize or hide an arbitrary window.
3. The extension sends `CursorMoved` (at most 30 per second), `MonitorsChanged` and
   `StateChanged` **only** to registered workers, not to every program on the session bus, and
   `GetState` answers only them. **This is not access control:** any program on your session
   bus can call `Register()` and then read, from `GetState`, which monitors have maximized or
   fullscreen windows, whether the screen is locked, and the focused window's process ID, monitor
   and whether it is maximized, fullscreen or covers the monitor. No titles or geometry are sent. The first two are not sent while the
   screen is locked (`MonitorsChanged` is withheld too; the worker re-reads the layout with
   `GetMonitors` when it needs it).
4. The worker keeps the same D-Bus connection for its whole life, since the registration belongs
   to that connection. When the worker exits, the registration goes away.
5. **Extension restarts are handled.** The registration lives only as long as the extension
   instance. If you disable and enable the extension (or the shell restarts), the extension
   releases the wallpaper windows and forgets the worker; the worker watches the owner of
   `io.github.frame_rust.Wallpaper`, and when the extension returns it checks `Version` and calls
   `Register()` again. The extension re-scans existing windows on enable, so the same windows are
   adopted again without restarting the worker. Without the extension a wallpaper window is an
   ordinary window that covers the desktop and applications, so after one second the worker removes
   its windows (and stops decoding and rendering) until the extension is back; videos then start
   from the beginning. During that second, or a shorter restart, the windows can be seen above
   other windows. No call to the extension waits longer than 5 seconds, and it is tried three
   times.

Wallpaper clicks are received but ignored, as on Windows.

## Auto-pause

The worker uses the same pause settings and rules as on Windows:

| Trigger | Source on Linux |
|---|---|
| Maximized or fullscreen window (per monitor or all) | the extension: windows on the active workspace that are not minimized |
| Screen lock | the extension, and logind `LockedHint` of the session |
| Battery Saver | power-profiles-daemon profile `power-saver` **while** UPower reports `OnBattery` |
| On battery | UPower `OnBattery` |
| App rules (pause, keep running, mute) | the focused window's process; `vlc` and `vlc.exe` both match `/usr/bin/vlc` |

A missing service simply never pauses. The logind session watched is the one of `XDG_SESSION_ID`
if it is graphical, else the user's display session, so a worker started over SSH follows the
desktop's lock. The worker logs state changes at `info` level
(`FRAME_LOG=info`). There is also a diagnostic, built with the tests:

```bash
FRAME_PAUSE_SECONDS=30 cargo test -p frame-desktop-host --lib \
    linux::host::tests::print_pause_states -- --ignored --exact --nocapture
```

Windows hidden by "Show Desktop" (Super+D on Ubuntu) do not count. The extension side can be
checked in an isolated shell, without building frame-rust:

```bash
linux/scripts/headless-gnome.sh start wstate
linux/scripts/headless-gnome.sh run wstate -- python3 linux/scripts/check-window-state.py
linux/scripts/headless-gnome.sh stop wstate
```

The window state is an addition to the D-Bus interface (`StateVersion`, `GetState`,
`StateChanged`); `Version` stays 1. An older extension that is still loaded keeps working, but
windows and the shell's lock screen then do not pause the wallpaper (the worker logs a warning).
**After updating the extension, log out and in.**

Differences from Windows:

- A window counts as maximized only when it is maximized in both directions. A window that a
  tiling extension stretches over the work area pauses only if it is focused and covers the
  whole monitor.
- There is no "exclusive fullscreen" on Wayland.
- **Hyprland**: the layer-shell backend reads compositor IPC window modes and monitor workspaces.
  Visible fullscreen and explicitly maximized windows count on their own outputs, including
  when they are unfocused. App rules match the window class. Locking requires the locker to set
  logind `LockedHint`.
- **Other wlr-layer-shell compositors** (or Hyprland with unavailable IPC): the foreign-toplevel
  protocol cannot reliably identify hidden workspaces. Only a focused fullscreen window pauses;
  maximized windows do not pause. App rules match the Wayland `app_id`.
- A paused worker checks for changes every 50 ms (8 ms while rendering).
- Once loaded, the worker lowers its own priority (nice 5). Linux applies this within one
  cgroup only, so it does not make the wallpaper yield to an application in another systemd scope.

## Video and image wallpapers

```bash
sudo apt install libmpv2      # runtime requirement, loaded at run time (libmpv.so.2)
cargo run -p frame-tools --release -- run-video path/to/loop.mp4
cargo run -p frame-tools --release -- run-video path/to/anim.gif
cargo run -p frame-tools --release -- run-video path/to/picture.png --seconds 30
```

- Videos play through libmpv's render API into the wallpaper window (OpenGL on EGL). GIFs go through the same player and loop. A plain still picture is drawn once by a helper process (`still-frame`) and shown from shared memory without a player; an animated, transparent, rotated, HDR or adjusted one uses the player.
- `--monitor <connector>` plays on one monitor, `--scale fill|fit|stretch|center` picks the scaling, `--unmute` and `--volume` control audio (muted by default).
- **Hardware decoding:** video is decoded on the GPU that draws the wallpaper. On Intel and AMD that is VA-API only, so a laptop's NVIDIA GPU is left alone; when NVIDIA draws the wallpaper, or high performance mode is on, NVDEC is used. Without a usable decoder the video is decoded on the CPU and one warning names the package to install (`intel-media-va-driver`, or `intel-media-va-driver-non-free` for AV1; AMD's driver is in `mesa-libgallium`). Check the `hwdec=...` value in the line printed after start (`vaapi`, `nvdec`, `nvdec-copy`, or `no`). `--backend software` forces CPU decoding. The other `--backend` values are Windows-only and ignored.
- If `libmpv.so.2` cannot be loaded, `run-video` exits with status 1 and lists the places it searched. `FRAME_MPV_DLL=<path>` or `--mpv-dll <path>` points at a specific library.
- Known limits: the 32 px GNOME 46 strip and the overview limits above apply.

## Uninstall

A packaged install is removed with `sudo apt remove frame-rust`. A copy installed by hand is in
your home folder and takes precedence over the package's copy. Remove a hand-installed copy with:

```bash
gnome-extensions disable frame-rust@zamiul-rashid.github.io
gnome-extensions uninstall frame-rust@zamiul-rashid.github.io
```

Log out and in to unload it from a running session.

## Troubleshooting

| Symptom | Cause and fix |
|---|---|
| `frame-rust GNOME Shell extension is not ready: missing, switched off, waiting for a new login, or not made for this GNOME version` (`GnomeExtensionMissing`) | The extension is not installed, not enabled, does not support this GNOME version (46 to 51 are supported), was installed after the session started (log out and in), runs a different protocol version, or the worker could not call `Register()`. Check `gnome-extensions info frame-rust@zamiul-rashid.github.io` and `journalctl --user -b /usr/bin/gnome-shell`. |
| A normal window titled `frame-rust-wallpaper@<monitor>` is visible, in Alt-Tab or on the dash | The extension is off, was restarted and the worker has not re-registered yet, or it did not adopt the window (for example, it is not registered). Check `gnome-extensions info`, stop the worker, enable the extension, and run it again. |
| `Wayland error: ...` on start | No reachable Wayland display. frame-rust needs `WAYLAND_DISPLAY` from a GNOME Wayland session; X11 sessions are not supported. |
| `this Wayland compositor is not supported on Linux yet` | The compositor has no `wlr-layer-shell` and `XDG_CURRENT_DESKTOP` does not contain `GNOME`. |
| `--span` shows one copy of the wallpaper per monitor | Span is not implemented on Linux yet; the worker logs a warning and uses one window per monitor. |

## Known limits

- The wallpaper is **hidden in the Activities overview**, which shows the default GNOME background.
- The GNOME **desktop right-click menu is lost** where nothing else covers the desktop, because
  the wallpaper sits where the background normally receives clicks. With Ubuntu's desktop icons
  enabled, its menu is there as usual.
- The extension moves the wallpaper's actor into the shell's background group, above the stock
  background, so everything else (desktop icons, dock, windows) is painted above it. This relies
  on a shell internal (`Main.layoutManager._backgroundGroup`) that may change.
- **GNOME 46:** `Meta.Window.set_type` does not exist, so the extension fakes `skip_taskbar` and
  filters the app list instead. The wallpaper is still hidden from Alt-Tab, the overview and the
  dash (verified in the headless 46 shell), but the window is constrained to the work area: it is
  1920x1048 on a 1080p monitor and a 32 px strip of the default background stays visible at the
  bottom.
- **Monitor hotplug can stall the wallpaper for up to 5 s.** When a monitor is added, the worker
  creates its window and waits for the first configure before drawing anything again; the wait is
  capped at 5 seconds, and the wallpaper on the other monitors does not update during it.
- **`Register()` is spoofing protection, not a security boundary.** Any process of the same user
  can register itself and then have a window with the right app id and title adopted. The check
  stops an *unrelated* program from reusing the app id and title, nothing more. **Flatpak and other
  sandboxed workers are not supported** (the process ID the bus reports differs from the one the
  shell sees).
- **Desktop icons and other Ubuntu extensions:** verified in a headless GNOME 50 shell with two
  monitors, with the real desktop icons (`ding`), `ubuntu-dock`, `tiling-assistant` and
  `ubuntu-appindicators`. The icons stay above the wallpaper whichever of the two extensions or
  the worker comes first, across desktop icons restarts, worker hand-off, monitor, scale and
  workspace changes, the overview, Show Desktop and new files on the desktop; they can be
  clicked, dragged and right-clicked, and focusing them does not pause the wallpaper. Not
  verified on real hardware or on GNOME 46 with desktop icons.
- GNOME 47–49 are untested. NVIDIA and real KMS (non-virtual) outputs are untested.
- While rendering, the worker wakes about 125 times per second (it waits for Wayland events in 8 ms slices so it never competes with the Vulkan presenter for the socket); 20 times while every monitor is paused.
- Span (one wallpaper stretched over all monitors) is not implemented.

## Owner questions

- **Licence of the extension directory:** GPL-3.0-only like the rest of the project; `LICENSE` next to
  `extension.js` is a copy of the project's.
- **extensions.gnome.org (EGO) submission:** the extension is written to be submittable (no
  subprocesses, no unsafe mode, no eval), but nobody has submitted it. EGO requires a GPL-compatible
  licence and a review that may question the `unlock-dialog` mode and the D-Bus name.
- **`unlock-dialog` justification:** the extension declares `session-modes: ["user", "unlock-dialog"]`
  so the wallpaper keeps running (and the windows stay pinned) while the lock screen is shown,
  instead of the extension being disabled and the windows jumping into the normal window layer.
  It sends no cursor reports while locked. If the owner prefers a stricter review profile,
  drop `unlock-dialog` and accept the wallpaper disappearing on lock.
