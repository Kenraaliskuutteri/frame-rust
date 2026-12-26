//! Hardware-accelerated, efficiency-tuned `libmpv` video wallpaper player.

#[cfg(windows)]
use std::cell::Cell;
use std::path::Path;
use std::sync::Arc;

#[cfg(windows)]
use raw_window_handle::RawWindowHandle;
use raw_window_handle::{HasDisplayHandle, HasWindowHandle};

use crate::error::{Result, VideoError};
use crate::mpv_ffi::{MpvEventKind, MpvHandle, MpvLibrary};
use crate::scaling::VideoScaleMode;

/// Rendering & hardware decoding profile for `libmpv` on Windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MpvRenderBackend {
    /// `vo=gpu-next` + `gpu-api=d3d11` + `hwdec=d3d11va` + `d3d11va-zero-copy=yes`: samples the
    /// decoder's own surface, whose padding can show as a green line along the right or bottom
    /// edge (#222).
    GpuNextD3d11ZeroCopy,
    /// **Default**: the same with `d3d11va-zero-copy=no`, which copies each decoded frame on the
    /// GPU into a picture of the video's size. Memory and GPU load measured the same.
    #[default]
    GpuNextD3d11Copy,
    /// Legacy `vo=gpu` + `gpu-api=d3d11` + `hwdec=d3d11va` fallback for older `libmpv` builds.
    GpuD3d11,
    /// Diagnostic software decode fallback (`vo=gpu`, `hwdec=no`).
    SoftwareFallback,
}

impl MpvRenderBackend {
    /// Parses CLI backend selector string.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "gpu-next-zero-copy" | "zero-copy" => Some(Self::GpuNextD3d11ZeroCopy),
            "gpu-next-copy" | "copy" | "auto" => Some(Self::GpuNextD3d11Copy),
            "gpu-d3d11" | "gpu" => Some(Self::GpuD3d11),
            "software" | "sw" => Some(Self::SoftwareFallback),
            _ => None,
        }
    }

    /// Returns the exact `(option, value)` pairs applied before `mpv_initialize`.
    #[must_use]
    pub fn mpv_backend_options(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::GpuNextD3d11ZeroCopy => &[
                ("vo", "gpu-next"),
                ("gpu-api", "d3d11"),
                ("hwdec", "d3d11va"),
                ("d3d11va-zero-copy", "yes"),
                ("d3d11-flip", "yes"),
                ("hwdec-codecs", "all"),
            ],
            Self::GpuNextD3d11Copy => &[
                ("vo", "gpu-next"),
                ("gpu-api", "d3d11"),
                ("hwdec", "d3d11va"),
                ("d3d11va-zero-copy", "no"),
                ("d3d11-flip", "yes"),
                ("hwdec-codecs", "all"),
            ],
            Self::GpuD3d11 => &[
                ("vo", "gpu"),
                ("gpu-api", "d3d11"),
                ("hwdec", "d3d11va"),
                ("d3d11-flip", "yes"),
                ("hwdec-codecs", "all"),
            ],
            Self::SoftwareFallback => &[("vo", "gpu"), ("hwdec", "no")],
        }
    }
}

/// GPU scaling filter & dithering quality for `libmpv` video playback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VideoScalingQuality {
    /// Hardware-cheap `bilinear` scaling and `dither-depth=no` (default).
    /// Keeps integrated GPU 3D load ~3× lower on HiDPI/1440p/4K panels (#82).
    #[default]
    Fast,
    /// Higher-tap `spline36`/`mitchell` scaling with `dither-depth=auto`
    /// (used only for the `Ultra` quality preset or explicit `--hq-scaling`).
    High,
}

impl VideoScalingQuality {
    /// Returns the `(option, value)` pairs passed to `libmpv` before initialization.
    #[must_use]
    pub const fn mpv_scaling_options(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Fast => &[
                ("scale", "bilinear"),
                ("cscale", "bilinear"),
                ("dscale", "bilinear"),
                ("dither-depth", "no"),
            ],
            Self::High => &[
                ("scale", "spline36"),
                ("cscale", "spline36"),
                ("dscale", "mitchell"),
                ("dither-depth", "auto"),
            ],
        }
    }
}

/// Configuration for creating a [`VideoPlayer`] bound to an embedded monitor `HWND`.
#[derive(Debug, Clone)]
pub struct VideoPlayerConfig {
    /// Hardware decode & D3D11 presentation backend.
    pub backend: MpvRenderBackend,
    /// Video aspect-ratio scaling mode (`fill`, `fit`, `stretch`, `center`).
    pub scale_mode: VideoScaleMode,
    /// GPU scaling filter & dithering tier (`Fast` = `bilinear` default, `High` = `spline36`).
    pub scaling_quality: VideoScalingQuality,
    /// Start muted (`true` by default for wallpapers).
    pub muted: bool,
    /// Initial volume (`0.0..=100.0`).
    pub volume: f64,
    /// Playback speed multiplier (`1.0` = normal).
    pub speed: f64,
    /// GPU color brightness adjustment in mpv scale (`-100.0..=100.0`, default `0.0`).
    pub brightness: f64,
    /// GPU color contrast adjustment in mpv scale (`-100.0..=100.0`, default `0.0`).
    pub contrast: f64,
    /// GPU color saturation adjustment in mpv scale (`-100.0..=100.0`, default `0.0`).
    pub saturation: f64,
    /// GPU color hue shift in mpv scale (`-100.0..=100.0`, mapping `-180°..+180°`, default `0.0`).
    pub hue: f64,
    /// GPU color gamma adjustment in mpv scale (`-100.0..=100.0`, default `0.0`).
    pub gamma: f64,
    /// Mirror video horizontally via `vf=hflip` (#93).
    pub flip_x: bool,
    /// Mirror video vertically via `vf=vflip` (#93).
    pub flip_y: bool,
    /// Which part stays in view when the picture is cut to fill the display, from `0.0` (left or
    /// top edge) to `1.0`; `0.5` is the middle.
    pub position: (f32, f32),
    /// Loop file seamlessly forever (`true` by default for wallpapers).
    pub loop_file: bool,
    /// Optional explicit D3D11 adapter name (e.g. `"AMD Radeon 780M Graphics"`) to keep
    /// laptop discrete GPUs asleep during video playback.
    pub d3d11_adapter: Option<String>,
    /// Enables bounded HTTPS streaming cache, strict `protocol_whitelist`, and silent
    /// `terminal=no`/`msg-level=all=no` logging so signed stream URLs never leak to stderr.
    pub stream_mode: bool,
    /// When `stream_mode` is true and this is `false`, disables audio track decoding (`aid=no`).
    pub stream_include_audio: bool,
    /// Draw into a composition swapchain of this size instead of into a window, for the host to
    /// show (Windows only, #85). See [`VideoPlayer::compose`].
    pub composition_size: Option<(u32, u32)>,
    /// Nested Plasma compositor with shared-memory-only presentation.
    #[cfg(target_os = "linux")]
    pub plasma_shm: Option<(
        wayland_client::protocol::wl_surface::WlSurface,
        wayland_client::protocol::wl_shm::WlShm,
    )>,
}

/// Returns the `libmpv` video filter (`vf`) string for requested horizontal/vertical flip (#93).
#[must_use]
pub const fn mpv_flip_vf(flip_x: bool, flip_y: bool) -> Option<&'static str> {
    match (flip_x, flip_y) {
        (true, true) => Some("hflip,vflip"),
        (true, false) => Some("hflip"),
        (false, true) => Some("vflip"),
        (false, false) => None,
    }
}

/// Options applied when loading a remote HTTPS stream URL into [`VideoPlayer`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamLoadOptions {
    /// `true` for livestreams (`loop-file=no`), `false` for VODs (`loop-file=inf`).
    pub is_live: bool,
    /// `true` when an audio track should be decoded (`aid=auto`), `false` for video-only (`aid=no`).
    pub include_audio: bool,
}

impl Default for VideoPlayerConfig {
    fn default() -> Self {
        Self {
            backend: MpvRenderBackend::default(),
            scale_mode: VideoScaleMode::Fill,
            scaling_quality: VideoScalingQuality::Fast,
            muted: true,
            volume: 50.0,
            speed: 1.0,
            brightness: 0.0,
            contrast: 0.0,
            saturation: 0.0,
            hue: 0.0,
            gamma: 0.0,
            flip_x: false,
            flip_y: false,
            position: (0.5, 0.5),
            loop_file: true,
            d3d11_adapter: None,
            stream_mode: false,
            stream_include_audio: false,
            composition_size: None,
            #[cfg(target_os = "linux")]
            plasma_shm: None,
        }
    }
}

/// The mpv property counting frames the video output dropped; mpv 0.41 and newer no longer have
/// the older name `vo-drop-frame-count`.
const DROPPED_FRAMES_PROPERTY: &str = "frame-drop-count";

/// Live runtime telemetry reported by `libmpv` (used by benchmarks and diagnostics).
#[derive(Debug, Clone, Default)]
pub struct VideoPlaybackStats {
    /// Active hardware decoder reported by mpv (e.g. `"d3d11va"`, `"no"`).
    pub active_hwdec: Option<String>,
    /// Active video output driver (e.g. `"gpu-next"`).
    pub active_vo: Option<String>,
    /// Decoded video width in pixels.
    pub video_width: Option<i64>,
    /// Decoded video height in pixels.
    pub video_height: Option<i64>,
    /// Estimated displayed video frame rate.
    pub estimated_fps: Option<f64>,
    /// Dropped frame count since playback started.
    pub dropped_frames: Option<i64>,
    /// Live network download speed into mpv's demuxer cache in bytes/sec.
    pub cache_speed_bps: Option<i64>,
    /// Seconds of stream buffered ahead in mpv's demuxer cache.
    pub cache_duration_secs: Option<f64>,
    /// Decoded video stream bitrate in bits/sec.
    pub video_bitrate_bps: Option<f64>,
    /// Decoded audio stream bitrate in bits/sec.
    pub audio_bitrate_bps: Option<f64>,
    /// Active video codec reported by mpv (e.g. `"vp9"`, `"h264"`, `"av1"`).
    pub video_codec: Option<String>,
}

/// One hardware-accelerated `libmpv` video player attached to a monitor's embedded `HWND`.
///
/// On Linux the player draws from its own thread into the Wayland window it was attached to
/// (`VideoPlayer::attach_to_window`): that window must outlive the player, so always drop the
/// player before the window or the desktop host. Dropping the player joins its render thread.
pub struct VideoPlayer {
    // Linux only: declared before `handle` so that dropping it (which stops and joins the render
    // thread, freeing the mpv render context) happens before the mpv core is destroyed.
    #[cfg(target_os = "linux")]
    render: Option<crate::linux::RenderThread>,
    handle: MpvHandle,
    paused: bool,
    muted: bool,
    volume: f64,
    scale_mode: VideoScaleMode,
    backend: MpvRenderBackend,
    /// Mirrored by a filter, which the video processor scaler cannot be combined with.
    #[cfg(windows)]
    flipped: bool,
    /// The size the video is shown at, once [`Self::fit_to_display`] has said it.
    #[cfg(windows)]
    display: Cell<Option<(u32, u32)>>,
    /// The factor of the scaler now in the filter chain.
    #[cfg(windows)]
    shrunk_by: Cell<Option<f64>>,
    /// The largest size of a composed picture; `None` when drawing into a window.
    #[cfg(windows)]
    composition: Option<(u32, u32)>,
    /// The size the composed picture has now.
    #[cfg(windows)]
    picture: Cell<Option<(u32, u32)>>,
    /// Whether the compositor may enlarge the picture: it does so like the `Fast` tier, and a
    /// stream may change its size while it plays.
    #[cfg(windows)]
    compositor_enlarges: bool,
}

/// A video is shrunk only if it is at least this much larger than the display needs.
const SHRINK_AT: f64 = 0.75;

/// Codecs GPUs decode. Others end up in system memory, where the video processor scaler would
/// only add a copy.
#[cfg(windows)]
const SHRINKABLE_CODECS: [&str; 4] = ["h264", "hevc", "vp9", "av1"];

/// The factor a `video` sized picture can be shrunk by and still have a pixel for every pixel of
/// a `display` it fills, or `None` to leave it as it is.
#[must_use]
pub fn shrink_factor(video: (u32, u32), display: (u32, u32), mode: VideoScaleMode) -> Option<f64> {
    if video.0 == 0 || video.1 == 0 || display.0 == 0 || display.1 == 0 {
        return None;
    }
    let across = f64::from(display.0) / f64::from(video.0);
    let down = f64::from(display.1) / f64::from(video.1);
    let factor = match mode {
        VideoScaleMode::Fill | VideoScaleMode::Stretch => across.max(down),
        VideoScaleMode::Fit => across.min(down),
        // Shown pixel for pixel.
        VideoScaleMode::Center => return None,
    };
    // Rounded up, so that the scaler's truncation never leaves a row or column short.
    (factor <= SHRINK_AT).then(|| (factor * 1e6).ceil() / 1e6)
}

/// The size to draw a `video` at when the picture is composed for a `display`: shaped like the
/// display, but no larger than the video has pixels for. Enlarging is left to the compositor,
/// which draws the picture onto every display anyway (#85).
#[must_use]
pub fn picture_size(video: (u32, u32), display: (u32, u32), mode: VideoScaleMode) -> (u32, u32) {
    if video.0 == 0 || video.1 == 0 {
        return display;
    }
    let across = f64::from(display.0) / f64::from(video.0);
    let down = f64::from(display.1) / f64::from(video.1);
    let enlarged = match mode {
        VideoScaleMode::Fill => across.max(down),
        // Stretched unevenly, the side enlarged least decides, so that no detail is lost.
        VideoScaleMode::Fit | VideoScaleMode::Stretch => across.min(down),
        // Shown pixel for pixel.
        VideoScaleMode::Center => return display,
    };
    if enlarged <= 1.0 {
        return display;
    }
    let side = |pixels: u32| ((f64::from(pixels) / enlarged).round() as u32).max(1);
    (side(display.0), side(display.1))
}

impl VideoPlayer {
    /// Creates a player drawing into `window`, sized `width` x `height` physical pixels.
    ///
    /// On Windows the Win32 handle is forwarded to [`Self::attach_to_hwnd`] (the size is unused:
    /// mpv follows the window). On Linux, Wayland handles select the libmpv render API on EGL:
    /// a render thread draws into the window's `wl_surface`.
    ///
    /// **Window lifetime (a documented contract, not enforced by the type system):** on Linux the
    /// player keeps raw pointers to the window's `wl_surface` and `wl_display` in its render
    /// thread, so the window (and the connection it belongs to) must outlive the player. Drop
    /// the player first; dropping it stops and joins the render thread.
    ///
    /// # Errors
    ///
    /// [`VideoError::Unsupported`] for window handle kinds the platform cannot use, and the usual
    /// mpv and render-backend errors otherwise.
    pub fn attach_to_window<W>(
        lib: &Arc<MpvLibrary>,
        window: &W,
        width: u32,
        height: u32,
        config: VideoPlayerConfig,
    ) -> Result<Self>
    where
        W: HasWindowHandle + HasDisplayHandle,
    {
        #[cfg(windows)]
        {
            let _ = (width, height);
            let raw = window
                .window_handle()
                .map_err(|e| VideoError::Render(format!("no window handle: {e}")))?
                .as_raw();
            match raw {
                RawWindowHandle::Win32(handle) => {
                    Self::attach_to_hwnd(lib, handle.hwnd.get(), config)
                }
                _ => Err(VideoError::Unsupported("non-Win32 window handle")),
            }
        }
        #[cfg(target_os = "linux")]
        {
            // SAFETY: The documented contract of this function requires `window` (and its
            // connection) to outlive the player. Dropping the player joins its render thread
            // before the mpv core is destroyed (field order), so nothing touches the window's
            // surface after the player is gone.
            let (handle, render) =
                unsafe { crate::linux::attach(lib, window, width, height, &config) }?;
            Ok(Self {
                render: Some(render),
                handle,
                paused: false,
                muted: config.muted,
                volume: config.volume.clamp(0.0, 100.0),
                scale_mode: config.scale_mode,
                backend: config.backend,
            })
        }
        #[cfg(not(any(windows, target_os = "linux")))]
        {
            let _ = (lib, window, width, height, config);
            Err(VideoError::Unsupported("video playback"))
        }
    }

    /// Returns `true` once the first video frame has been swapped into the Wayland window, which
    /// is when the window becomes visible with picture content.
    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn first_frame_presented(&self) -> bool {
        self.render
            .as_ref()
            .is_some_and(crate::linux::RenderThread::first_frame_presented)
    }

    /// Returns `true` once a stream connection was refused because its TLS certificate could not
    /// be verified. Updated while events are drained.
    ///
    /// libmpv routes FFmpeg's messages to only one of the cores in a process, so with several
    /// players only one of them reports this.
    #[cfg(target_os = "linux")]
    #[must_use]
    pub fn certificate_failed(&self) -> bool {
        self.handle.certificate_failed()
    }

    /// Resizes the drawing surface to `width` x `height` physical pixels.
    ///
    /// No-op on Windows (mpv follows its window); on Linux the render thread resizes the
    /// `wl_egl_window`.
    pub fn resize(&self, width: u32, height: u32) {
        #[cfg(target_os = "linux")]
        if let Some(render) = &self.render {
            render.resize(width, height);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (width, height);
    }

    /// Always returns `Err(Unsupported("window-id video embedding"))`: Wayland has no `wid`
    /// embedding, use [`Self::attach_to_window`].
    #[cfg(not(windows))]
    pub fn attach_to_hwnd(
        lib: &Arc<MpvLibrary>,
        hwnd: isize,
        config: VideoPlayerConfig,
    ) -> Result<Self> {
        let _ = (lib, hwnd, config);
        Err(VideoError::Unsupported("window-id video embedding"))
    }

    /// Creates and initializes a low-overhead `libmpv` instance attached directly to `hwnd`.
    #[cfg(windows)]
    pub fn attach_to_hwnd(
        lib: &Arc<MpvLibrary>,
        hwnd: isize,
        config: VideoPlayerConfig,
    ) -> Result<Self> {
        let handle = lib.create_handle()?;

        if let Some((width, height)) = config.composition_size {
            handle.set_option_string("d3d11-output-mode", "composition")?;
            handle.set_option_string("d3d11-composition-size", &format!("{width}x{height}"))?;
        } else {
            // Attach directly to our embedded monitor HWND (`wid`).
            handle.set_option_i64("wid", hwnd as i64)?;
        }

        // Strip all interactive player bloat for minimal RAM, CPU, and startup latency.
        for (opt, val) in [
            ("config", "no"),
            ("load-scripts", "no"),
            ("ytdl", "no"),
            ("osc", "no"),
            ("osd-level", "0"),
            ("input-default-bindings", "no"),
            ("input-vo-keyboard", "no"),
            ("input-cursor", "no"),
            ("cursor-autohide", "no"),
            ("keep-open", "yes"),
            ("image-display-duration", "inf"),
            ("idle", "yes"),
            // mpv inhibits screen savers and display sleep by default; disable that so looping
            // video wallpapers never block Windows display sleep (credit: @Nullzedz / PR #73).
            ("stop-screensaver", "no"),
            ("interpolation", "no"),
            // Small demuxer cache keeps local looping wallpaper RAM footprint tiny; stream mode
            // overrides these immediately below with bounded network buffering.
            ("cache", "no"),
            ("demuxer-max-bytes", "8MiB"),
            ("demuxer-max-back-bytes", "2MiB"),
            ("hr-seek", "no"),
            ("sub", "no"),
            ("audio-display", "no"),
            ("deband", "no"),
        ] {
            // Non-fatal if an older libmpv ignores a minor tuning option, log at debug.
            if let Err(err) = handle.set_option_string(opt, val) {
                tracing::debug!(option = opt, value = val, error = %err, "optional mpv tuning skipped");
            }
        }

        // Apply GPU scaling & dithering tier (`Fast` bilinear by default to keep iGPU 3D load low;
        // `High` spline36/mitchell only when Ultra preset or explicit `--hq-scaling` is selected).
        for &(opt, val) in config.scaling_quality.mpv_scaling_options() {
            if let Err(err) = handle.set_option_string(opt, val) {
                tracing::debug!(option = opt, value = val, error = %err, "optional mpv scaling option skipped");
            }
        }

        if config.stream_mode {
            for (opt, val) in [
                ("terminal", "no"),
                ("msg-level", "all=no"),
                ("cache", "yes"),
                ("demuxer-max-bytes", "64MiB"),
                ("demuxer-max-back-bytes", "16MiB"),
                ("demuxer-readahead-secs", "25"),
                (
                    "demuxer-lavf-o",
                    "protocol_whitelist=https,tls,tcp,hls,crypto",
                ),
                (
                    "stream-lavf-o",
                    "reconnect=1,reconnect_streamed=1,reconnect_delay_max=5",
                ),
            ] {
                if let Err(err) = handle.set_option_string(opt, val) {
                    tracing::debug!(option = opt, error = %err, "optional stream mpv option skipped");
                }
            }
            if !config.stream_include_audio {
                let _ = handle.set_option_string("aid", "no");
            }
        }

        // Apply selected D3D11 / hardware decoding backend options.
        for &(opt, val) in config.backend.mpv_backend_options() {
            handle.set_option_string(opt, val)?;
        }
        // An experiment for a freeze of the presented picture (#91): decode on the processor.
        #[cfg(windows)]
        if std::env::var("FRAME_RUST_HWDEC").is_ok_and(|v| v.eq_ignore_ascii_case("no")) {
            handle.set_option_string("hwdec", "no")?;
            eprintln!("hwdec=no (FRAME_RUST_HWDEC)");
        }

        if let Some(vf) = mpv_flip_vf(config.flip_x, config.flip_y) {
            // `d3d11va` zero-copy cannot run lavfi flip filters directly; switch to `d3d11va-copy`
            // only when the user explicitly requests horizontal/vertical flip (#93).
            let _ = handle.set_option_string("hwdec", "d3d11va-copy");
            let _ = handle.set_option_string("vf", vf);
        }

        if let Some(ref adapter) = config.d3d11_adapter
            && let Err(err) = handle.set_option_string("d3d11-adapter", adapter)
        {
            tracing::warn!(adapter, error = %err, "failed to pin mpv d3d11-adapter");
        }

        // Seamless infinite loop for wallpaper playback.
        handle.set_option_string("loop-file", if config.loop_file { "inf" } else { "no" })?;

        // Audio defaults.
        if config.muted {
            handle.set_option_string("mute", "yes")?;
            // Skip audio decoding work completely when muted if desired? Keep `mute=yes` so
            // live unmute works instantly without reloading the file.
        } else {
            handle.set_option_string("mute", "no")?;
        }

        // Apply initial scaling mode.
        let scale_opts = config.scale_mode.mpv_properties();
        handle.set_option_string("keepaspect", scale_opts.keepaspect)?;
        handle.set_option_string("panscan", scale_opts.panscan)?;
        // mpv counts from -1 (left, top) to 1.
        for (option, at) in [
            ("video-align-x", config.position.0),
            ("video-align-y", config.position.1),
        ] {
            let align = (f64::from(at.clamp(0.0, 1.0)) * 2.0 - 1.0).clamp(-1.0, 1.0);
            if align.abs() > 1e-3
                && let Err(err) = handle.set_option_string(option, &format!("{align:.3}"))
            {
                tracing::debug!(option, error = %err, "picture position not applied");
            }
        }
        handle.set_option_string("video-unscaled", scale_opts.video_unscaled)?;

        handle.initialize()?;

        let clamped_vol = config.volume.clamp(0.0, 100.0);
        let _ = handle.set_property_f64("volume", clamped_vol);
        let clamped_speed = config.speed.clamp(0.1, 4.0);
        if (clamped_speed - 1.0).abs() > f64::EPSILON {
            let _ = handle.set_property_f64("speed", clamped_speed);
        }
        for (prop, val) in [
            ("brightness", config.brightness),
            ("contrast", config.contrast),
            ("saturation", config.saturation),
            ("hue", config.hue),
            ("gamma", config.gamma),
        ] {
            let clamped = val.clamp(-100.0, 100.0);
            if clamped.abs() > 0.01 {
                let _ = handle.set_property_f64(prop, clamped);
            }
        }

        Ok(Self {
            handle,
            paused: false,
            muted: config.muted,
            volume: clamped_vol,
            scale_mode: config.scale_mode,
            backend: config.backend,
            flipped: config.flip_x || config.flip_y,
            display: Cell::new(None),
            shrunk_by: Cell::new(None),
            composition: config.composition_size,
            picture: Cell::new(config.composition_size),
            compositor_enlarges: config.scaling_quality == VideoScalingQuality::Fast
                && !config.stream_mode,
        })
    }

    /// Shrinks a video far larger than its display on the video processor, before the renderer
    /// sees it (#126): about 110 MB less graphics memory for a 4K video on a 1080p display, and
    /// less GPU time.
    ///
    /// Call it before loading a file, so that the scaler is in place before the decoder is
    /// created (the decoder keeps the memory of the chain it starts with), and then regularly:
    /// it takes the scaler out again where the decoded picture turns out not to suit it.
    #[cfg(windows)]
    pub fn fit_to_display(&self, width: u32, height: u32) {
        if self.display.replace(Some((width, height))).is_none() {
            // Without hooks the video is left as it is.
            self.handle.add_preload_hook();
        }
        let Some(factor) = self.shrunk_by.get() else {
            return;
        };
        // The picture's size is reported before the decoder is.
        if self.handle.get_property_string("hwdec-current").is_none() {
            return;
        }
        let size = |name| {
            self.handle
                .get_property_i64(name)
                .and_then(|v| u32::try_from(v).ok())
        };
        let (Some(video_width), Some(video_height)) =
            (size("video-params/w"), size("video-params/h"))
        else {
            return;
        };
        let wanted = self
            .decoded_picture_suits_the_scaler()
            .then(|| {
                shrink_factor(
                    (video_width, video_height),
                    (width, height),
                    self.scale_mode,
                )
            })
            .flatten();
        // Only ever to take it out, or to make it less: adding it while playing keeps the memory.
        if wanted != Some(factor) && wanted.is_none_or(|w| w > factor) {
            self.set_shrink(wanted);
        }
    }

    /// Called by mpv when a file is open and no decoder exists yet: what the file says about its
    /// video decides whether the scaler goes in.
    #[cfg(windows)]
    fn before_decoding(&self) {
        let factor = self.display.get().and_then(|display| {
            let video = self.video_of_the_file()?;
            shrink_factor(video, display, self.scale_mode)
        });
        if factor != self.shrunk_by.get() {
            self.set_shrink(factor);
        }
        self.size_picture();
    }

    /// Draws a composed picture no larger than the video, before mpv creates its swapchain.
    #[cfg(windows)]
    fn size_picture(&self) {
        let Some(largest) = self.composition else {
            return;
        };
        let (width, height) = self
            .compositor_enlarges
            .then(|| self.video_of_the_file())
            .flatten()
            .map_or(largest, |video| {
                picture_size(video, largest, self.scale_mode)
            });
        if self.picture.get() == Some((width, height)) {
            return;
        }
        match self
            .handle
            .set_property_string("d3d11-composition-size", &format!("{width}x{height}"))
        {
            Ok(()) => {
                self.picture.set(Some((width, height)));
                eprintln!("composed picture: {width}x{height}");
            }
            Err(err) => eprintln!("could not size the composed picture: {err}"),
        }
    }

    /// The size of the file's video, if its size on the display can be told from it: a codec the
    /// GPU decodes, upright, with square pixels, and not mirrored. The pixel format is not known
    /// yet; [`Self::decoded_picture_suits_the_scaler`] looks at it later.
    #[cfg(windows)]
    fn video_of_the_file(&self) -> Option<(u32, u32)> {
        if self.flipped {
            return None;
        }
        let count = self.handle.get_property_i64("track-list/count")?;
        for n in 0..count {
            let text = |field: &str| {
                self.handle
                    .get_property_string(&format!("track-list/{n}/{field}"))
            };
            if text("type").as_deref() != Some("video")
                || text("albumart").as_deref() == Some("yes")
            {
                continue;
            }
            let suits = text("codec").is_some_and(|c| SHRINKABLE_CODECS.contains(&&*c))
                && text("demux-rotation").is_none_or(|r| r == "0")
                && text("demux-par").is_none_or(|p| p.parse::<f64>() == Ok(1.0));
            let size = |field| text(field).and_then(|v| v.parse::<u32>().ok());
            return suits
                .then(|| size("demux-w").zip(size("demux-h")))
                .flatten();
        }
        None
    }

    /// Whether the GPU decoded the picture itself, without copying, as 8 bit SDR: what the file
    /// cannot say before the decoder exists.
    #[cfg(windows)]
    fn decoded_picture_suits_the_scaler(&self) -> bool {
        let text = |name| self.handle.get_property_string(name);
        text("hwdec-current").as_deref() == Some("d3d11va")
            && text("video-params/hw-pixelformat").as_deref() == Some("nv12")
            && !matches!(text("video-params/gamma").as_deref(), Some("pq" | "hlg"))
    }

    #[cfg(windows)]
    fn set_shrink(&self, factor: Option<f64>) {
        let filter = factor.map_or_else(String::new, |f| format!("d3d11vpp=scale={f:.6}"));
        match self.handle.set_property_string("vf", &filter) {
            Ok(()) => {
                self.shrunk_by.set(factor);
                eprintln!("video processor scaling: vf=`{filter}`");
            }
            Err(err) => eprintln!("could not scale the video on the video processor: {err}"),
        }
    }

    /// Loads and starts playing a local video file.
    pub fn load_file(&self, path: &Path) -> Result<()> {
        if !path.exists() {
            return Err(VideoError::MediaFileNotFound(path.to_path_buf()));
        }
        #[cfg(target_os = "linux")]
        crate::linux::prepare_colors(&self.handle, path);
        let path_str = path.to_string_lossy();
        self.handle.command(&["loadfile", &path_str, "replace"])
    }

    /// Sets the HTTP `User-Agent` header used for subsequent stream loads (sanitized to strip
    /// CR/LF control characters).
    pub fn set_user_agent(&self, user_agent: &str) -> Result<()> {
        let clean: String = user_agent
            .chars()
            .filter(|c| !c.is_control())
            .take(256)
            .collect();
        if clean.is_empty() {
            return Ok(());
        }
        self.handle.set_property_string("user-agent", &clean)
    }

    /// Loads and starts playing a validated remote `https://` video stream URL.
    ///
    /// Keeps `keep-open=yes` so reconnects/re-resolves hold the last frame instead of flashing
    /// black, and configures `loop-file=no` for livestreams vs `loop-file=inf` for VODs.
    /// Redacts the URL/query string from any returned error.
    pub fn load_stream(&self, video_url: &str, opts: &StreamLoadOptions) -> Result<()> {
        if !video_url.starts_with("https://") {
            return Err(VideoError::MpvApi {
                operation: "load_stream".to_string(),
                code: -1,
                message: "stream URL must start with https://".to_string(),
            });
        }
        let _ = self
            .handle
            .set_property_string("loop-file", if opts.is_live { "no" } else { "inf" });
        let _ = self.handle.set_property_string("keep-open", "yes");
        let _ = self
            .handle
            .set_property_string("aid", if opts.include_audio { "auto" } else { "no" });
        self.handle
            .command(&["loadfile", video_url, "replace"])
            .map_err(|err| match err {
                VideoError::MpvApi { code, message, .. } => VideoError::MpvApi {
                    operation: "load_stream(<redacted>)".to_string(),
                    code,
                    message,
                },
                other => other,
            })
    }

    /// Attaches a separate `https://` audio stream URL (used for split DASH YouTube streams
    /// after `MPV_EVENT_FILE_LOADED`). Safe with `;` in query strings (unlike `audio-files`).
    pub fn add_audio_track(&self, audio_url: &str) -> Result<()> {
        if !audio_url.starts_with("https://") {
            return Err(VideoError::MpvApi {
                operation: "add_audio_track".to_string(),
                code: -1,
                message: "audio stream URL must start with https://".to_string(),
            });
        }
        self.handle
            .command(&["audio-add", audio_url, "select"])
            .map_err(|err| match err {
                VideoError::MpvApi { code, message, .. } => VideoError::MpvApi {
                    operation: "add_audio_track(<redacted>)".to_string(),
                    code,
                    message,
                },
                other => other,
            })
    }

    /// Returns `true` when `libmpv` reports `eof-reached=yes` (important with `keep-open=yes`
    /// because clean EOF on a livestream does not emit `MPV_EVENT_END_FILE`).
    #[must_use]
    pub fn eof_reached(&self) -> bool {
        self.handle
            .get_property_flag("eof-reached")
            .unwrap_or(false)
    }

    /// Drains pending `libmpv` events without blocking, returning structured lifecycle events.
    #[must_use]
    pub fn drain_events_detailed(&self) -> Vec<MpvEventKind> {
        let events = self.handle.drain_events_detailed();
        #[cfg(windows)]
        for event in &events {
            if let MpvEventKind::Hook { id } = *event {
                self.before_decoding();
                self.handle.continue_hook(id);
            }
        }
        events
    }

    /// Pauses or resumes video decoding & presentation (no-op if state is unchanged).
    pub fn set_paused(&mut self, paused: bool) -> Result<()> {
        if self.paused == paused {
            return Ok(());
        }
        self.handle.set_property_flag("pause", paused)?;
        self.paused = paused;
        Ok(())
    }

    /// Turns looping on or off while the file plays; without it the last picture stays.
    pub fn set_looping(&self, looping: bool) -> Result<()> {
        self.handle
            .set_property_string("loop-file", if looping { "inf" } else { "no" })
    }

    /// Goes back to the first picture and plays, in the same window.
    pub fn rewind(&mut self) -> Result<()> {
        self.handle.command(&["seek", "0", "absolute"])?;
        self.set_paused(false)
    }

    /// Returns whether playback is currently paused.
    #[must_use]
    pub const fn is_paused(&self) -> bool {
        self.paused
    }

    /// Mutes or unmutes audio output.
    pub fn set_muted(&mut self, muted: bool) -> Result<()> {
        if self.muted == muted {
            return Ok(());
        }
        self.handle.set_property_flag("mute", muted)?;
        self.muted = muted;
        Ok(())
    }

    /// Sets volume in `0.0..=100.0`.
    pub fn set_volume(&mut self, volume: f64) -> Result<()> {
        let clamped = volume.clamp(0.0, 100.0);
        self.handle.set_property_f64("volume", clamped)?;
        self.volume = clamped;
        Ok(())
    }

    /// Updates the live aspect-ratio scaling mode (`fill`, `fit`, `stretch`, `center`).
    pub fn set_scale_mode(&mut self, mode: VideoScaleMode) -> Result<()> {
        if self.scale_mode == mode {
            return Ok(());
        }
        let opts = mode.mpv_properties();
        self.handle
            .set_property_string("keepaspect", opts.keepaspect)?;
        self.handle.set_property_string("panscan", opts.panscan)?;
        self.handle
            .set_property_string("video-unscaled", opts.video_unscaled)?;
        self.scale_mode = mode;
        Ok(())
    }

    /// Drains pending `libmpv` events without blocking. Returns `true` on shutdown.
    pub fn drain_events(&self) -> bool {
        self.drain_events_detailed()
            .contains(&MpvEventKind::Shutdown)
    }

    /// Creates a player that belongs to no window: it draws into a swapchain of
    /// `config.composition_size`, read with [`Self::display_swapchain`].
    #[cfg(windows)]
    pub fn compose(lib: &Arc<MpvLibrary>, config: VideoPlayerConfig) -> Result<Self> {
        if config.composition_size.is_none() {
            return Err(VideoError::Render("no composition size".to_string()));
        }
        Self::attach_to_hwnd(lib, 0, config)
    }

    /// The `IDXGISwapChain*` of a composing player, once its video output is up.
    #[must_use]
    pub fn display_swapchain(&self) -> Option<isize> {
        self.handle
            .get_property_i64("display-swapchain")
            .filter(|&ptr| ptr != 0)
            .map(|ptr| ptr as isize)
    }

    /// The size of a composing player's picture, which [`Self::display_swapchain`] holds: at most
    /// `composition_size`, smaller for a video with fewer pixels.
    #[cfg(windows)]
    #[must_use]
    pub fn composed_size(&self) -> Option<(u32, u32)> {
        self.picture.get()
    }

    /// Position in the file in seconds (`time-pos`), `None` before the first frame.
    #[must_use]
    pub fn position_secs(&self) -> Option<f64> {
        self.handle.get_property_f64("time-pos")
    }

    /// Length of the file in seconds, `None` when unknown or for still images.
    #[must_use]
    pub fn duration_secs(&self) -> Option<f64> {
        self.handle.get_property_f64("duration")
    }

    /// Returns `true` once mpv's video output (`vo-configured`) and decoded video dimensions are
    /// ready, meaning frame 1 is available for display (#91).
    #[must_use]
    pub fn is_video_ready(&self) -> bool {
        self.handle.get_property_flag("vo-configured") == Some(true)
            && self
                .handle
                .get_property_i64("video-params/w")
                .is_some_and(|w| w > 0)
    }

    /// Queries live hardware decoding, frame-rate, and network cache telemetry from `libmpv`.
    #[must_use]
    pub fn query_stats(&self) -> VideoPlaybackStats {
        VideoPlaybackStats {
            active_hwdec: self.handle.get_property_string("hwdec-current"),
            active_vo: self.handle.get_property_string("current-vo"),
            video_width: self.handle.get_property_i64("video-params/w"),
            video_height: self.handle.get_property_i64("video-params/h"),
            estimated_fps: self.handle.get_property_f64("estimated-vf-fps"),
            dropped_frames: self.handle.get_property_i64(DROPPED_FRAMES_PROPERTY),
            cache_speed_bps: self.handle.get_property_i64("cache-speed"),
            cache_duration_secs: self.handle.get_property_f64("demuxer-cache-duration"),
            video_bitrate_bps: self.handle.get_property_f64("video-bitrate"),
            audio_bitrate_bps: self.handle.get_property_f64("audio-bitrate"),
            video_codec: self.handle.get_property_string("video-codec"),
        }
    }

    /// Frames the decoder dropped, and frames the video output showed late or at the wrong time.
    #[must_use]
    pub fn late_frames(&self) -> [Option<i64>; 3] {
        [
            "decoder-frame-drop-count",
            "vo-delayed-frame-count",
            "mistimed-frame-count",
        ]
        .map(|name| self.handle.get_property_i64(name))
    }

    /// Returns the configured [`MpvRenderBackend`].
    #[must_use]
    pub const fn backend(&self) -> MpvRenderBackend {
        self.backend
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_much_larger_videos_are_shrunk_and_never_below_the_display() {
        let fill = VideoScaleMode::Fill;
        assert_eq!(shrink_factor((3840, 2160), (1920, 1080), fill), Some(0.5));
        // 4K on 1440p: rounded up, so the scaler's truncation still gives 2560.
        let factor = shrink_factor((3840, 2160), (2560, 1440), fill).unwrap();
        assert!(3840.0 * factor >= 2560.0 && 2160.0 * factor >= 1440.0);
        // Barely larger, equal or smaller than the display: left alone.
        assert_eq!(shrink_factor((2560, 1440), (2160, 1215), fill), None);
        assert_eq!(shrink_factor((1920, 1080), (1920, 1080), fill), None);
        assert_eq!(shrink_factor((1280, 720), (1920, 1080), fill), None);
        // Filling a portrait display needs the whole height; fitting into it does not.
        assert_eq!(shrink_factor((3840, 2160), (1080, 1920), fill), None);
        assert_eq!(
            shrink_factor((3840, 2160), (1080, 1920), VideoScaleMode::Fit),
            Some(0.28125)
        );
        // Stretching keeps enough for the axis that needs more.
        assert_eq!(
            shrink_factor((3840, 2160), (1920, 1200), VideoScaleMode::Stretch),
            Some(0.555556)
        );
        assert_eq!(
            shrink_factor((3840, 2160), (1920, 1080), VideoScaleMode::Center),
            None
        );
        assert_eq!(shrink_factor((0, 0), (1920, 1080), fill), None);
    }

    #[test]
    fn a_composed_picture_is_shaped_like_the_display_and_no_larger_than_the_video() {
        use VideoScaleMode::{Center, Fill, Fit, Stretch};
        let display = (2560, 1440);
        assert_eq!(picture_size((1920, 1080), display, Fill), (1920, 1080));
        assert_eq!(picture_size((1280, 720), display, Fit), (1280, 720));
        // Cut at the sides, or with bars above and below: one video pixel stays one pixel.
        assert_eq!(picture_size((2560, 1080), display, Fill), (1920, 1080));
        assert_eq!(picture_size((1920, 800), display, Fit), (1920, 1080));
        // Only the height is enlarged, so the width keeps every pixel.
        assert_eq!(picture_size((2560, 1080), display, Stretch), display);
        // Large enough already, shown pixel for pixel, or not known.
        assert_eq!(picture_size((2560, 1440), display, Fill), display);
        assert_eq!(picture_size((3840, 2160), display, Fill), display);
        assert_eq!(picture_size((1280, 720), display, Center), display);
        assert_eq!(picture_size((0, 0), display, Fill), display);
    }

    #[test]
    fn the_default_backend_copies_out_of_the_decoder_surface() {
        let opts = MpvRenderBackend::default().mpv_backend_options();
        assert!(opts.contains(&("vo", "gpu-next")));
        assert!(opts.contains(&("gpu-api", "d3d11")));
        assert!(opts.contains(&("hwdec", "d3d11va")));
        assert!(opts.contains(&("d3d11va-zero-copy", "no")));
        assert_eq!(
            MpvRenderBackend::parse("auto"),
            Some(MpvRenderBackend::default())
        );
    }

    /// Needs `libmpv`. An unknown name reads as `None`, which shows as "no frames dropped".
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_libmpv_has_the_dropped_frames_property() {
        let Ok(lib) = MpvLibrary::load(None) else {
            eprintln!("SKIPPED: libmpv is not installed");
            return;
        };
        let handle = lib.create_handle().unwrap();
        handle.initialize().unwrap();
        let properties = handle.get_property_string("property-list").unwrap();
        assert!(
            properties
                .split(',')
                .any(|name| name == DROPPED_FRAMES_PROPERTY)
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_attach_to_hwnd_is_unsupported() {
        // Without an installed libmpv there is nothing to call; with it, the stub must refuse
        // `wid` embedding.
        if let Ok(lib) = MpvLibrary::load(None) {
            let result = VideoPlayer::attach_to_hwnd(&lib, 0, VideoPlayerConfig::default());
            assert!(matches!(
                result,
                Err(VideoError::Unsupported("window-id video embedding"))
            ));
        }
    }

    #[test]
    fn backend_parser_accepts_all_documented_variants() {
        assert_eq!(
            MpvRenderBackend::parse("gpu-next-zero-copy"),
            Some(MpvRenderBackend::GpuNextD3d11ZeroCopy)
        );
        assert_eq!(
            MpvRenderBackend::parse("gpu-next-copy"),
            Some(MpvRenderBackend::GpuNextD3d11Copy)
        );
        assert_eq!(
            MpvRenderBackend::parse("gpu-d3d11"),
            Some(MpvRenderBackend::GpuD3d11)
        );
        assert_eq!(
            MpvRenderBackend::parse("software"),
            Some(MpvRenderBackend::SoftwareFallback)
        );
        assert_eq!(MpvRenderBackend::parse("unknown"), None);
    }

    #[test]
    fn default_scaling_quality_uses_low_power_bilinear_and_no_dither() {
        let cfg = VideoPlayerConfig::default();
        assert_eq!(cfg.scaling_quality, VideoScalingQuality::Fast);
        let fast = VideoScalingQuality::Fast.mpv_scaling_options();
        assert!(fast.contains(&("scale", "bilinear")));
        assert!(fast.contains(&("cscale", "bilinear")));
        assert!(fast.contains(&("dscale", "bilinear")));
        assert!(fast.contains(&("dither-depth", "no")));

        let high = VideoScalingQuality::High.mpv_scaling_options();
        assert!(high.contains(&("scale", "spline36")));
        assert!(high.contains(&("cscale", "spline36")));
        assert!(high.contains(&("dscale", "mitchell")));
        assert!(high.contains(&("dither-depth", "auto")));
    }

    #[test]
    fn mpv_flip_vf_maps_flip_flags_accurately() {
        assert_eq!(mpv_flip_vf(false, false), None);
        assert_eq!(mpv_flip_vf(true, false), Some("hflip"));
        assert_eq!(mpv_flip_vf(false, true), Some("vflip"));
        assert_eq!(mpv_flip_vf(true, true), Some("hflip,vflip"));
    }
}
