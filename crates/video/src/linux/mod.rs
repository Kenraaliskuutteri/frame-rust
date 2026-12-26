//! Linux video backend: libmpv render API drawing through EGL into a Wayland wallpaper window.
//!
//! Wayland has no `wid` embedding, so mpv runs with `vo=libmpv` and a render context
//! ([`render`]) that draws into an EGL surface ([`egl`]). Plasma compositors without GPU
//! buffer import can receive hardware-rendered frames via shared memory ([`shm`]).

mod ao_watch;
mod egl;
mod hwdec;
mod loop_guard;
mod render;
mod shm;
mod software;
mod still;

use std::ffi::c_void;
use std::path::Path;
use std::sync::Arc;

use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};

pub(crate) use hwdec::set_high_performance;
pub(crate) use render::RenderThread;
pub use software::SoftwareVideo;
pub use still::{StillPicture, render_still_picture};

use crate::error::{Result, VideoError};
use crate::mpv_ffi::{MpvHandle, MpvLibrary};
use crate::player::{MpvRenderBackend, VideoPlayerConfig};

/// Pre-init mpv options shared with the Windows player (minimal RAM, CPU and startup latency).
/// Each is non-fatal if an older libmpv rejects it.
const TUNING_OPTIONS: [(&str, &str); 20] = [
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
    ("interpolation", "no"),
    ("cache", "no"),
    ("demuxer-max-bytes", "8MiB"),
    ("demuxer-max-back-bytes", "2MiB"),
    ("hr-seek", "no"),
    ("sub", "no"),
    ("audio-display", "no"),
    ("deband", "no"),
];

/// mpv's built-in Lua scripts (statistics overlay, console, selection menus and the like). No
/// wallpaper can reach them without input or an OSD, but each one costs a Lua state and they
/// start a subtitle renderer: about 6 MB of private memory in every player.
const BUILTIN_SCRIPT_OPTIONS: [(&str, &str); 8] = [
    ("load-stats-overlay", "no"),
    ("load-console", "no"),
    ("load-osd-console", "no"),
    ("load-auto-profiles", "no"),
    ("load-select", "no"),
    ("load-positioning", "no"),
    ("load-commands", "no"),
    ("load-context-menu", "no"),
];

/// Backend options for the render API. Decoding starts off: [`attach`] picks the decoders once
/// it knows which GPU renders (see [`hwdec`]).
const BACKEND_OPTIONS: [(&str, &str); 2] = [("vo", "libmpv"), ("hwdec", "no")];

/// Most frame threads of a software decoder. mpv would use one per core up to 16, and every
/// thread holds frames: a 4K HEVC player took 612 MiB with 16 and 339 MiB with 6, which still
/// decodes it at about 180 frames a second on an i7-12650H.
const MAX_DECODER_THREADS: usize = 6;

/// Frame threads of a VA-API decoder. mpv's default is 4, and FFmpeg keeps side data for one
/// more picture per thread (6 MB each for 4K HEVC). The GPU decodes, so the threads add no
/// speed: a 4K60 clip played at full rate with one.
const VAAPI_DECODER_THREADS: &str = "1";

/// The `vd-lavc-threads` value on a machine with `cores` logical processors.
fn decoder_threads(cores: usize) -> String {
    cores.clamp(1, MAX_DECODER_THREADS).to_string()
}

/// The `ao` list. Neither mpv's `pipewire` output nor ALSA's default PCM on a PipeWire system is
/// safe without a server: `libpipewire` can then deadlock in `pw_thread_loop_stop` while it
/// gives up, hanging the player. With `pipewire-pulse` installed only `pulse`, which fails
/// cleanly, is used; elsewhere `alsa` is the fallback for systems without a sound server.
const fn audio_outputs(has_pipewire_pulse: bool) -> &'static str {
    if has_pipewire_pulse {
        "pulse"
    } else {
        "pulse,alsa"
    }
}

/// Whether `program` is in one of the directories of `PATH`.
fn installed(program: &str) -> bool {
    std::env::var_os("PATH")
        .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(program).is_file()))
}

/// First libmpv client API major version whose `mpv_opengl_init_params` has exactly two fields.
///
/// mpv 0.34.x (client API 1.109) still declared a third, deprecated `extra_exts` field that libmpv
/// reads; mpv 0.35.0 (client API 2.0) removed it, which is the layout declared in `mpv_ffi`. The
/// loader already rejects other majors, so this guard documents and enforces the requirement of
/// the render path itself.
const MIN_RENDER_API_MAJOR: u64 = 2;

/// Returns `true` when a libmpv with this client API version can take our render parameters.
fn render_api_version_supported(major: u64, _minor: u64) -> bool {
    major >= MIN_RENDER_API_MAJOR
}

/// Extracts the `wl_display*` and `wl_surface*` from raw window handles.
fn wayland_pointers<W>(window: &W) -> Result<(*mut c_void, *mut c_void)>
where
    W: HasWindowHandle + HasDisplayHandle + ?Sized,
{
    let display = window
        .display_handle()
        .map_err(|e| VideoError::Render(format!("no display handle: {e}")))?
        .as_raw();
    let surface = window
        .window_handle()
        .map_err(|e| VideoError::Render(format!("no window handle: {e}")))?
        .as_raw();
    match (display, surface) {
        (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(surface)) => {
            Ok((display.display.as_ptr(), surface.surface.as_ptr()))
        }
        _ => Err(VideoError::Unsupported("non-Wayland window handle")),
    }
}

/// Sets every pre-init option of the Linux player on `handle`. `d3d11_adapter` has no meaning
/// here and is ignored.
fn configure(handle: &MpvHandle, config: &VideoPlayerConfig) -> Result<()> {
    for (opt, val) in TUNING_OPTIONS.into_iter().chain(BUILTIN_SCRIPT_OPTIONS) {
        if let Err(err) = handle.set_option_string(opt, val) {
            tracing::debug!(option = opt, value = val, error = %err, "optional mpv tuning skipped");
        }
    }
    let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    if let Err(error) = handle.set_option_string("vd-lavc-threads", &decoder_threads(cores)) {
        tracing::debug!(%error, "keeping mpv's decoder thread count");
    }
    if config.stream_mode {
        crate::stream_options::apply(handle, config.stream_include_audio)?;
    }
    for (opt, val) in BACKEND_OPTIONS {
        handle.set_option_string(opt, val)?;
    }
    for &(opt, val) in config.scaling_quality.mpv_scaling_options() {
        if let Err(error) = handle.set_option_string(opt, val) {
            tracing::debug!(option = opt, value = val, %error, "optional mpv scaling option skipped");
        }
    }
    let outputs = audio_outputs(installed("pipewire-pulse"));
    if let Err(error) = handle.set_option_string("ao", outputs) {
        tracing::debug!(%error, "keeping mpv's default audio outputs");
    }
    if let Some(vf) = crate::player::mpv_flip_vf(config.flip_x, config.flip_y) {
        let _ = handle.set_option_string("vf", vf);
    }
    handle.set_option_string("loop-file", if config.loop_file { "inf" } else { "no" })?;
    handle.set_option_string("mute", if config.muted { "yes" } else { "no" })?;
    let scale = config.scale_mode.mpv_properties();
    handle.set_option_string("keepaspect", scale.keepaspect)?;
    handle.set_option_string("panscan", scale.panscan)?;
    handle.set_option_string("video-unscaled", scale.video_unscaled)?;
    Ok(())
}

/// Creates and initializes an mpv core in render-API mode and starts its render thread.
///
/// # Safety
///
/// The window behind `window` (its `wl_surface` and `wl_display`) must outlive the returned
/// thread handle, which is also true of the mpv handle: both must be dropped before the window.
pub(crate) unsafe fn attach<W>(
    lib: &Arc<MpvLibrary>,
    window: &W,
    width: u32,
    height: u32,
    config: &VideoPlayerConfig,
) -> Result<(MpvHandle, RenderThread)>
where
    W: HasWindowHandle + HasDisplayHandle + ?Sized,
{
    let (api_major, api_minor) = lib.api_version();
    if !render_api_version_supported(api_major, api_minor) {
        return Err(VideoError::Unsupported("libmpv older than client API 2.0"));
    }
    if lib.render_api().is_none() {
        return Err(VideoError::Unsupported("libmpv render API"));
    }
    let (wl_display, wl_surface) = wayland_pointers(window)?;
    let handle = lib.create_handle()?;
    configure(&handle, config)?;
    handle.initialize()?;

    let _ = handle.set_property_f64("volume", config.volume.clamp(0.0, 100.0));
    let speed = config.speed.clamp(0.1, 4.0);
    if (speed - 1.0).abs() > f64::EPSILON {
        let _ = handle.set_property_f64("speed", speed);
    }
    for (property, value) in [
        ("brightness", config.brightness),
        ("contrast", config.contrast),
        ("saturation", config.saturation),
        ("hue", config.hue),
        ("gamma", config.gamma),
    ] {
        if value.abs() > 0.01 {
            let _ = handle.set_property_f64(property, value.clamp(-100.0, 100.0));
        }
    }

    // Decoding is chosen on the render thread, between creating the GL context (which tells the
    // GPU) and the mpv render context (which loads the decoder interops).
    // The Windows-only D3D11 variants of `MpvRenderBackend` are ignored here.
    let software = config.backend == MpvRenderBackend::SoftwareFallback;
    // The flip filter needs the frames back in memory.
    let flipped = crate::player::mpv_flip_vf(config.flip_x, config.flip_y).is_some();
    let (chosen_tx, chosen_rx) = std::sync::mpsc::channel();
    // SAFETY: the closure runs and is dropped on the render thread, which is joined before
    // `handle` is dropped (see below).
    let core = unsafe { handle.borrow() };
    let prepare = Box::new(move |node| {
        if software {
            let _ = core.set_property_string("gpu-hwdec-interop", "no");
            return;
        }
        let (gpu, decoders) = hwdec::for_window(node);
        tracing::debug!(?gpu, hwdec = decoders.window, "video decoders");
        if let Some(node) = &decoders.vaapi_device {
            let _ = core.set_property_string("vaapi-device", &node.to_string_lossy());
            if let Err(error) = core.set_property_string("hwdec-threads", VAAPI_DECODER_THREADS) {
                tracing::debug!(%error, "keeping mpv's hardware decoder thread count");
            }
        }
        for (name, value) in [
            ("gpu-hwdec-interop", decoders.interop),
            (
                "hwdec",
                if flipped {
                    "auto-copy"
                } else {
                    decoders.window
                },
            ),
        ] {
            if let Err(error) = core.set_property_string(name, value) {
                tracing::warn!(name, value, %error, "cannot choose the video decoder");
            }
        }
        let _ = chosen_tx.send(gpu.map(|gpu| gpu.vendor));
    });
    // SAFETY: `handle` is initialized. The render thread is joined when the `RenderThread` value
    // is dropped, including on `start`'s error paths (`Drop`), and `handle` is dropped after it:
    // here on error (locals drop in reverse order of declaration) and in `VideoPlayer` through its
    // field order (`render` before `handle`). The Wayland pointers come from the caller's window,
    // which must outlive both (see this function's contract).
    let mut render = unsafe {
        RenderThread::start(
            lib,
            handle.as_raw(),
            wl_display,
            wl_surface,
            (width, height),
            config.plasma_shm.clone(),
            prepare,
        )
    }?;
    if let Ok(vendor) = chosen_rx.try_recv() {
        // SAFETY: the watch is owned by `render`, which is dropped before `handle` (see above).
        render.decoder_watch = hwdec::watch_decoder(unsafe { handle.borrow() }, vendor);
    }
    if config.loop_file && !config.stream_mode {
        // SAFETY: the watch is owned by `render`, which is dropped before `handle` (see above).
        render.loop_guard = loop_guard::spawn(unsafe { handle.borrow() });
    }
    // A stream asked for without sound has its audio track off on purpose.
    if !config.stream_mode || config.stream_include_audio {
        // SAFETY: the watch is owned by `render`, which is dropped before `handle` (see above).
        render.audio_watch = ao_watch::Watch::audio(unsafe { handle.borrow() });
    }
    Ok((handle, render))
}

/// Picture formats that libmpv decodes to RGB.
const RGB_EXTENSIONS: [&str; 8] = ["gif", "png", "bmp", "webp", "tif", "tiff", "tga", "qoi"];

/// Makes the saturation and hue settings of `handle` work for the file it is about to load.
///
/// libmpv applies both while it converts YUV to RGB, so on an RGB picture they do nothing. Such a
/// file is converted to YUV first, and only when one of the two is set.
pub(crate) fn prepare_colors(handle: &MpvHandle, path: &Path) {
    let is_rgb = path.extension().is_some_and(|extension| {
        RGB_EXTENSIONS
            .iter()
            .any(|rgb| extension.eq_ignore_ascii_case(rgb))
    });
    let is_set = |name| handle.get_property_f64(name).is_some_and(|v| v != 0.0);
    let filter = if is_rgb && (is_set("saturation") || is_set("hue")) {
        "lavfi=[format=yuva444p|yuv444p]"
    } else {
        ""
    };
    if let Err(error) = handle.set_property_string("vf", filter) {
        tracing::warn!(%error, "saturation and hue may not apply to this picture");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saturation_and_hue_convert_rgb_pictures_only() {
        let Ok(lib) = MpvLibrary::load(None) else {
            eprintln!("SKIPPED: libmpv is not installed");
            return;
        };
        let filters = |file: &str, saturation: f64, hue: f64| {
            let handle = lib.create_handle().unwrap();
            configure(&handle, &VideoPlayerConfig::default()).unwrap();
            handle.initialize().unwrap();
            handle.set_property_f64("saturation", saturation).unwrap();
            handle.set_property_f64("hue", hue).unwrap();
            prepare_colors(&handle, Path::new(file));
            handle.get_property_string("vf").unwrap_or_default()
        };
        for file in ["a.gif", "b.PNG"] {
            assert!(filters(file, -100.0, 0.0).contains("yuv444p"), "{file}");
            assert!(filters(file, 0.0, 50.0).contains("yuv444p"), "{file}");
            assert_eq!(filters(file, 0.0, 0.0), "", "{file}");
        }
        assert_eq!(filters("c.mp4", -100.0, 50.0), "");
        assert_eq!(filters("d.jpg", -100.0, 50.0), "");
    }

    #[test]
    fn render_api_needs_client_api_two() {
        assert!(!render_api_version_supported(1, 109));
        assert!(render_api_version_supported(2, 0));
        assert!(render_api_version_supported(2, 7));
    }

    #[test]
    fn backend_options_select_the_render_api_vo_and_defer_hwdec() {
        assert!(BACKEND_OPTIONS.contains(&("vo", "libmpv")));
        assert!(BACKEND_OPTIONS.contains(&("hwdec", "no")));
    }

    #[test]
    fn decoder_threads_follow_the_cores_up_to_the_cap() {
        assert_eq!(decoder_threads(2), "2");
        assert_eq!(decoder_threads(16), "6");
    }

    #[test]
    fn stream_mode_is_applied_to_the_linux_player() {
        let Ok(lib) = MpvLibrary::load(None) else {
            eprintln!("SKIPPED: libmpv is not installed");
            return;
        };
        for (stream_mode, whitelist, cache) in [
            (false, "", "no"),
            (true, "protocol_whitelist=https,tls,tcp,hls,crypto", "yes"),
        ] {
            let handle = lib.create_handle().unwrap();
            let config = VideoPlayerConfig {
                stream_mode,
                ..VideoPlayerConfig::default()
            };
            configure(&handle, &config).unwrap();
            handle.initialize().unwrap();
            let get = |name| handle.get_property_string(name).unwrap_or_default();
            // `httpproxy` is appended when the caller has a proxy configured.
            assert_eq!(get("demuxer-lavf-o").replace(",httpproxy", ""), whitelist);
            assert_eq!(get("cache"), cache);
            assert_eq!(get("aid") == "no", stream_mode);
        }
    }

    #[test]
    fn scaling_quality_is_applied_to_the_linux_player() {
        let Ok(lib) = MpvLibrary::load(None) else {
            eprintln!("SKIPPED: libmpv is not installed");
            return;
        };
        for (scaling_quality, scale) in [
            (crate::VideoScalingQuality::Fast, "bilinear"),
            (crate::VideoScalingQuality::High, "spline36"),
        ] {
            let handle = lib.create_handle().unwrap();
            let config = VideoPlayerConfig {
                scaling_quality,
                ..VideoPlayerConfig::default()
            };
            configure(&handle, &config).unwrap();
            handle.initialize().unwrap();
            assert_eq!(handle.get_property_string("scale").unwrap(), scale);
        }
    }

    #[test]
    fn no_output_can_load_libpipewire_where_pipewire_pulse_serves() {
        assert_eq!(audio_outputs(true), "pulse");
        assert_eq!(audio_outputs(false), "pulse,alsa");
    }
}
