//! Windowless video decoding through libmpv's software render API
//! (`MPV_RENDER_API_TYPE_SW`), used for MP4 textures embedded in scene packages.
//!
//! The MP4 bytes are handed to mpv through an anonymous `memfd_create` file, so nothing is
//! written to disk. Frames come out as `rgb0` rows, top to bottom; no audio is decoded.

use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::hwdec;
use crate::error::{Result, VideoError};
use crate::mpv_ffi::{
    MPV_RENDER_UPDATE_FRAME, MpvEventKind, MpvHandle, MpvLibrary, MpvRenderParam,
    RENDER_API_TYPE_SW, RawRenderContext, RenderApi, render_param,
};

/// How long loading the file may take.
const LOAD_TIMEOUT: Duration = Duration::from_secs(10);
/// Largest frame edge; larger videos are scaled down, as the Windows decoder clamps.
const MAX_EDGE: u32 = 4096;
/// Frames with more pixels than this (1080p, in coded macroblocks) are worth a hardware decoder.
const SOFTWARE_PIXELS: i64 = 1920 * 1088;
/// Row and buffer alignment recommended by `render.h` for the software renderer.
pub(super) const ALIGN: usize = 64;

/// `MFD_CLOEXEC`.
const MFD_CLOEXEC: c_uint = 1;

unsafe extern "C" {
    fn memfd_create(name: *const c_char, flags: c_uint) -> c_int;
}

/// Options every software video is created with.
const OPTIONS: [(&str, &str); 24] = [
    ("config", "no"),
    ("load-scripts", "no"),
    ("ytdl", "no"),
    ("terminal", "no"),
    ("vo", "libmpv"),
    // Changed after loading for videos above 1080p: a hardware decoder costs far more memory
    // than it saves below that, as every frame is copied back to CPU memory anyway.
    ("hwdec", "no"),
    ("ao", "null"),
    ("aid", "no"),
    ("sid", "no"),
    ("audio-display", "no"),
    // The payload is untrusted: only the MP4/MOV demuxer may read it, so it can never be taken
    // for a playlist or reference other files.
    ("demuxer", "lavf"),
    ("demuxer-lavf-format", "mov"),
    ("access-references", "no"),
    ("loop-file", "inf"),
    ("pause", "yes"),
    ("idle", "yes"),
    ("cache", "no"),
    ("demuxer-max-bytes", "8MiB"),
    ("demuxer-max-back-bytes", "2MiB"),
    ("video-timing-offset", "0"),
    ("video-rotate", "no"),
    ("keepaspect", "no"),
    // Frames are converted to RGB, and reduced, on the CPU: swscale's fast path takes half the
    // time of mpv's default (zimg) and the difference is not visible.
    ("sws-allow-zimg", "no"),
    ("sws-fast", "yes"),
];

/// The callback run by mpv when a new frame may be ready.
type Wake = Box<dyn Fn() + Send + Sync>;

unsafe extern "C" fn on_update(ctx: *mut c_void) {
    // SAFETY: `ctx` is the boxed `Wake` owned by the `RenderContext`, which clears the callback
    // before the box is dropped.
    let wake = unsafe { &*ctx.cast::<Wake>() };
    wake();
}

/// An `mpv_render_context` of the software API.
pub(super) struct RenderContext {
    api: RenderApi,
    raw: *mut RawRenderContext,
    _wake: Box<Wake>,
}

impl RenderContext {
    /// Creates the context for the initialized core `handle`; `wake` is called from mpv's threads.
    pub(super) fn create(
        lib: &Arc<MpvLibrary>,
        api: RenderApi,
        handle: &MpvHandle,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        let mut params = [
            MpvRenderParam {
                kind: render_param::API_TYPE,
                data: RENDER_API_TYPE_SW.as_ptr().cast_mut().cast(),
            },
            MpvRenderParam {
                kind: render_param::INVALID,
                data: std::ptr::null_mut(),
            },
        ];
        let mut raw = std::ptr::null_mut();
        // SAFETY: `handle` is initialized and `params` is INVALID-terminated.
        let code = unsafe { (api.create)(&mut raw, handle.as_raw(), params.as_mut_ptr()) };
        if code < 0 || raw.is_null() {
            return Err(VideoError::Render(format!(
                "mpv software render context failed: {}",
                lib.error_string(code)
            )));
        }
        let wake: Box<Wake> = Box::new(Box::new(wake));
        // SAFETY: the callback argument is the heap allocation kept alive by `RenderContext`.
        unsafe {
            (api.set_update_callback)(
                raw,
                Some(on_update),
                std::ptr::from_ref::<Wake>(&wake).cast_mut().cast(),
            );
        }
        Ok(Self {
            api,
            raw,
            _wake: wake,
        })
    }

    /// Returns `true` when a new frame should be rendered.
    pub(super) fn update(&self) -> bool {
        // SAFETY: `raw` is a live render context used from its owning thread.
        unsafe { (self.api.update)(self.raw) & MPV_RENDER_UPDATE_FRAME != 0 }
    }

    /// Renders the current frame into `target`, `height` rows of `stride` bytes, and returns
    /// mpv's status code. The unused byte of a pixel is left undefined.
    pub(super) fn render(
        &self,
        (width, height): (u32, u32),
        format: &CStr,
        stride: usize,
        target: &mut [u8],
    ) -> c_int {
        assert!(target.len() >= stride * height as usize && stride >= width as usize * 4);
        let mut size: [c_int; 2] = [width as c_int, height as c_int];
        let mut stride = stride;
        let mut block: c_int = 0;
        let mut params = [
            MpvRenderParam {
                kind: render_param::SW_SIZE,
                data: size.as_mut_ptr().cast(),
            },
            MpvRenderParam {
                kind: render_param::SW_FORMAT,
                data: format.as_ptr().cast_mut().cast(),
            },
            MpvRenderParam {
                kind: render_param::SW_STRIDE,
                data: std::ptr::from_mut(&mut stride).cast(),
            },
            MpvRenderParam {
                kind: render_param::SW_POINTER,
                data: target.as_mut_ptr().cast(),
            },
            MpvRenderParam {
                kind: render_param::BLOCK_FOR_TARGET_TIME,
                data: std::ptr::from_mut(&mut block).cast(),
            },
            MpvRenderParam {
                kind: render_param::INVALID,
                data: std::ptr::null_mut(),
            },
        ];
        // SAFETY: `params` is INVALID-terminated, its payloads live across the call, and
        // `target` holds `height * stride` writable bytes.
        unsafe { (self.api.render)(self.raw, params.as_mut_ptr()) }
    }
}

impl Drop for RenderContext {
    fn drop(&mut self) {
        // SAFETY: `raw` is live and owned here; clearing the callback first guarantees `_wake`
        // is no longer used when it is dropped.
        unsafe {
            (self.api.set_update_callback)(self.raw, None, std::ptr::null_mut());
            (self.api.free)(self.raw);
        }
    }
}

/// A looping, initially paused video decoded into CPU memory.
///
/// Not `Send`: create and use it on one thread. The frame size is fixed when it is opened.
pub struct SoftwareVideo {
    // Field order matters: the render context must be freed before the core, and the core
    // closes before the file it reads.
    context: RenderContext,
    handle: MpvHandle,
    file: Arc<File>,
    width: u32,
    height: u32,
    stride: usize,
    buffer: Vec<u8>,
}

impl SoftwareVideo {
    /// Loads `mp4_bytes`, paused on the first frame. `wake` is called from mpv's threads when
    /// [`Self::update`] should be checked; it must only signal.
    ///
    /// # Errors
    ///
    /// Fails when the render API is missing or the bytes are not a decodable MP4 video.
    pub fn open(
        lib: &Arc<MpvLibrary>,
        mp4_bytes: &[u8],
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        Self::open_source(lib, Self::buffer(mp4_bytes)?, None, wake)
    }

    /// Copies `mp4_bytes` into an anonymous memory file that [`Self::open_source`] can open any
    /// number of times.
    ///
    /// # Errors
    ///
    /// Fails when the memory file cannot be created.
    pub fn buffer(mp4_bytes: &[u8]) -> Result<Arc<File>> {
        memory_file(mp4_bytes).map(Arc::new)
    }

    /// [`Self::open`] on an already buffered video. `render_vendor` is the PCI vendor of the GPU
    /// that draws the frames, whose decoder is then used; `None` guesses it.
    ///
    /// # Errors
    ///
    /// As [`Self::open`].
    pub fn open_source(
        lib: &Arc<MpvLibrary>,
        file: Arc<File>,
        render_vendor: Option<u32>,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> Result<Self> {
        let api = *lib
            .render_api()
            .ok_or(VideoError::Unsupported("libmpv render API"))?;
        let handle = lib.create_handle()?;
        for (name, value) in OPTIONS {
            if let Err(error) = handle.set_option_string(name, value) {
                if matches!(name, "vo" | "demuxer" | "demuxer-lavf-format" | "pause") {
                    return Err(error);
                }
                tracing::debug!(option = name, %error, "optional mpv option skipped");
            }
        }
        handle.initialize()?;

        let context = RenderContext::create(lib, api, &handle, wake)?;

        let mut video = Self {
            context,
            handle,
            file,
            width: 0,
            height: 0,
            stride: 0,
            buffer: Vec::new(),
        };
        let path = format!("/proc/self/fd/{}", video.file.as_raw_fd());
        video.handle.command(&["loadfile", &path])?;
        video.wait_loaded()?;
        if wants_hardware(video.width, video.height) {
            video.use_hardware(render_vendor);
        }
        Ok(video)
    }

    /// Waits for the first frame and sizes the target buffer from it.
    fn wait_loaded(&mut self) -> Result<()> {
        let deadline = Instant::now() + LOAD_TIMEOUT;
        let failed = || VideoError::Render("the video could not be decoded".to_string());
        loop {
            for event in self.handle.drain_events_detailed() {
                if matches!(event, MpvEventKind::EndFile { .. } | MpvEventKind::Shutdown) {
                    return Err(failed());
                }
            }
            let size = self
                .handle
                .get_property_i64("video-params/w")
                .zip(self.handle.get_property_i64("video-params/h"));
            if let Some((width, height)) = size
                && self.update()
            {
                let clamp = |v: i64| v.clamp(2, i64::from(MAX_EDGE)) as u32;
                self.width = clamp(width);
                self.height = clamp(height);
                self.stride = (self.width as usize * 4).next_multiple_of(ALIGN);
                self.buffer = vec![0; self.stride * self.height as usize + ALIGN];
                return Ok(());
            }
            if Instant::now() > deadline {
                return Err(failed());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Switches to a hardware decoder of the GPU that renders the scene, keeping software
    /// decoding if none works.
    fn use_hardware(&mut self, render_vendor: Option<u32>) {
        let (gpu, decoders) = hwdec::for_software_frames(render_vendor);
        if let Some(node) = &decoders.vaapi_device {
            let _ = self
                .handle
                .set_property_string("vaapi-device", &node.to_string_lossy());
        }
        if let Err(error) = self.handle.set_property_string("hwdec", decoders.copy) {
            tracing::debug!(%error, "keeping software decoding");
            return;
        }
        // The decoder restarts; return to the first frame.
        self.seek(0.0);
        let deadline = Instant::now() + LOAD_TIMEOUT;
        let mut new_frame = false;
        while Instant::now() < deadline && !(new_frame && !self.is_seeking()) {
            if self.update() {
                new_frame = true;
                let _ = self.render();
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        if self.hardware_decoder().is_none() {
            let codec = self.handle.get_property_string("video-format");
            hwdec::warn_software(gpu.map(|gpu| gpu.vendor), &codec.unwrap_or_default());
        }
    }

    /// The hardware decoder in use, or `None` when decoding in software.
    #[must_use]
    pub fn hardware_decoder(&self) -> Option<String> {
        self.handle
            .get_property_string("hwdec-current")
            .filter(|name| !name.is_empty() && name != "no")
    }

    /// Makes mpv scale the frames to `width`x`height` from the next [`Self::render`] on.
    pub fn set_output_size(&mut self, width: u32, height: u32) {
        let (width, height) = (width.clamp(2, MAX_EDGE), height.clamp(2, MAX_EDGE));
        if (width, height) != (self.width, self.height) {
            self.width = width;
            self.height = height;
            self.stride = (width as usize * 4).next_multiple_of(ALIGN);
            self.buffer = vec![0; self.stride * height as usize + ALIGN];
        }
    }

    /// Frame width in pixels.
    #[must_use]
    pub const fn width(&self) -> u32 {
        self.width
    }

    /// Frame height in pixels.
    #[must_use]
    pub const fn height(&self) -> u32 {
        self.height
    }

    /// Bytes per row of the slice returned by [`Self::render`].
    #[must_use]
    pub const fn stride(&self) -> usize {
        self.stride
    }

    /// Duration in seconds, `0.0` when unknown.
    #[must_use]
    pub fn duration(&self) -> f64 {
        self.handle.get_property_f64("duration").unwrap_or(0.0)
    }

    /// Current playback position in seconds.
    #[must_use]
    pub fn position(&self) -> Option<f64> {
        self.handle.get_property_f64("time-pos")
    }

    /// Returns `true` while a seek is in progress.
    #[must_use]
    pub fn is_seeking(&self) -> bool {
        self.handle.get_property_flag("seeking").unwrap_or(false)
    }

    /// Pauses or resumes playback.
    pub fn set_paused(&self, paused: bool) {
        if let Err(error) = self.handle.set_property_flag("pause", paused) {
            tracing::debug!(%error, "cannot pause the video texture");
        }
    }

    /// Sets the playback speed.
    pub fn set_speed(&self, speed: f64) {
        let _ = self.handle.set_property_f64("speed", speed);
    }

    /// Seeks to the frame at `seconds`.
    pub fn seek(&self, seconds: f64) {
        if let Err(error) =
            self.handle
                .command(&["seek", &format!("{seconds:.4}"), "absolute+exact"])
        {
            tracing::debug!(%error, "cannot seek the video texture");
        }
    }

    /// Returns `true` when a new frame should be rendered. Also drains mpv's event queue.
    pub fn update(&self) -> bool {
        let _ = self.handle.drain_events_detailed();
        self.context.update()
    }

    /// Renders the current frame and returns it: `height` rows of [`Self::stride`] bytes, each
    /// starting with `width` RGBA pixels with opaque alpha. `None` if mpv fails to render.
    pub fn render(&mut self) -> Option<&[u8]> {
        let len = self.stride * self.height as usize;
        let offset = self.buffer.as_ptr().align_offset(ALIGN);
        let target = self.buffer.get_mut(offset..offset + len)?;
        let code = self.context.render(
            (self.width, self.height),
            c"rgb0",
            self.stride,
            &mut *target,
        );
        if code < 0 {
            tracing::debug!(code, "mpv software render failed");
            return None;
        }
        // The fourth byte of `rgb0` is undefined; make it opaque.
        for row in target.chunks_exact_mut(self.stride) {
            for pixel in row.as_chunks_mut::<4>().0 {
                pixel[3] = 255;
            }
        }
        Some(target)
    }
}

fn wants_hardware(width: u32, height: u32) -> bool {
    i64::from(width) * i64::from(height) > SOFTWARE_PIXELS
}

/// Copies `bytes` into an anonymous memory file.
fn memory_file(bytes: &[u8]) -> Result<File> {
    let error = |e: std::io::Error| VideoError::Render(format!("cannot buffer the video: {e}"));
    // SAFETY: the name is a NUL-terminated string and the flag is valid.
    let fd = unsafe { memfd_create(c"frame-video-texture".as_ptr(), MFD_CLOEXEC) };
    if fd < 0 {
        return Err(error(std::io::Error::last_os_error()));
    }
    // SAFETY: `fd` is a new descriptor owned by nothing else.
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(bytes).map_err(error)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_is_only_used_above_1080p() {
        assert!(!wants_hardware(1280, 720));
        assert!(!wants_hardware(1920, 1080));
        assert!(!wants_hardware(1080, 1920));
        assert!(wants_hardware(2560, 1440));
        assert!(wants_hardware(3840, 2160));
    }

    /// Needs the uncommitted fixtures in `tests/fixtures/linux/media` and `libmpv`.
    #[test]
    fn fixtures_decode_with_the_expected_decoder() {
        let Ok(lib) = MpvLibrary::load(None) else {
            eprintln!("SKIPPED: libmpv is not installed");
            return;
        };
        let dir = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../tests/fixtures/linux/media"
        );
        for (name, small) in [("loop-1080p.mp4", true), ("loop-4k.mp4", false)] {
            let Ok(mp4) = std::fs::read(format!("{dir}/{name}")) else {
                eprintln!("SKIPPED: {name} is missing");
                continue;
            };
            let begin = Instant::now();
            let mut video = SoftwareVideo::open(&lib, &mp4, || {}).unwrap();
            let decoder = video.hardware_decoder();
            eprintln!(
                "{name}: {}x{} decoder={decoder:?} opened in {:?}",
                video.width(),
                video.height(),
                begin.elapsed()
            );
            if small {
                assert_eq!(decoder, None);
            }
            let pixels = video.render().unwrap();
            assert!(pixels.chunks(4).any(|p| p[0] != pixels[0]), "flat frame");
        }
    }
}
