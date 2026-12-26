//! Still pictures without a running player: libmpv's software render API
//! (`MPV_RENDER_API_TYPE_SW`) draws the file once at the size of the display, and a `wl_shm`
//! buffer shows it.
//!
//! A player keeps the decoded picture, its GPU copy, a GL context and FFmpeg's libraries in
//! memory for as long as it lives, about 250 MB for a 4K picture. [`render_still_picture`] is
//! meant for a helper process that ends right away; the worker then holds only [`StillPicture`].

use std::io::Read;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use smithay_client_toolkit::shm::{
    Shm,
    slot::{Buffer, SlotPool},
};
use wayland_client::Proxy;
use wayland_client::protocol::wl_shm::Format;

use super::shm::Target;
use super::software::{ALIGN, RenderContext};
use crate::error::{Result, VideoError};
use crate::mpv_ffi::{MpvEventKind, MpvHandle, MpvLibrary};
use crate::scaling::VideoScaleMode;

/// How long decoding the file may take.
const LOAD_TIMEOUT: Duration = Duration::from_secs(10);

/// Options of the core that decodes the picture; each one is non-fatal on an older libmpv,
/// except `vo`.
const OPTIONS: [(&str, &str); 15] = [
    ("vo", "libmpv"),
    ("config", "no"),
    ("load-scripts", "no"),
    ("ytdl", "no"),
    ("terminal", "no"),
    ("osd-level", "0"),
    ("hwdec", "no"),
    ("ao", "null"),
    ("aid", "no"),
    ("sid", "no"),
    ("audio-display", "no"),
    ("idle", "yes"),
    ("image-display-duration", "inf"),
    ("video-timing-offset", "0"),
    // zimg, the default, also converts the brightness curve of JPEG and grey pictures, which the
    // GPU player shows as they are.
    ("sws-allow-zimg", "no"),
];

fn declined(why: &str) -> VideoError {
    VideoError::Render(format!("not drawn as a still picture: {why}"))
}

/// Draws the picture `path` once, scaled to `size` like a player with `scale` would, and returns
/// `width * 4` bytes per row, top to bottom, in the layout of `wl_shm`'s `xrgb8888`.
///
/// # Errors
///
/// Fails when the file cannot be decoded, and for everything the GPU player draws differently:
/// animations and videos, transparency, rotated photos and HDR.
pub fn render_still_picture(
    lib: &Arc<MpvLibrary>,
    path: &Path,
    size: (u32, u32),
    scale: VideoScaleMode,
) -> Result<Vec<u8>> {
    let api = *lib
        .render_api()
        .ok_or(VideoError::Unsupported("libmpv render API"))?;
    let handle = lib.create_handle()?;
    let scaling = scale.mpv_properties();
    let scaling = [
        ("keepaspect", scaling.keepaspect),
        ("panscan", scaling.panscan),
        ("video-unscaled", scaling.video_unscaled),
    ];
    for (name, value) in OPTIONS.into_iter().chain(scaling) {
        if let Err(error) = handle.set_option_string(name, value) {
            if name == "vo" {
                return Err(error);
            }
            tracing::debug!(option = name, %error, "optional mpv option skipped");
        }
    }
    handle.initialize()?;
    let context = RenderContext::create(lib, api, &handle, || {})?;
    handle.command(&["loadfile", &path.to_string_lossy()])?;

    let deadline = Instant::now() + LOAD_TIMEOUT;
    loop {
        for event in handle.drain_events_detailed() {
            if matches!(event, MpvEventKind::EndFile { .. } | MpvEventKind::Shutdown) {
                return Err(declined("it cannot be decoded"));
            }
        }
        if context.update() && handle.get_property_i64("video-params/w").is_some() {
            break;
        }
        if Instant::now() > deadline {
            return Err(declined("decoding takes too long"));
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    check_plain_picture(&handle)?;

    let (width, height) = (size.0.max(1) as usize, size.1.max(1) as usize);
    let row = width * 4;
    let stride = row.next_multiple_of(ALIGN);
    let mut buffer = vec![0u8; stride * height + ALIGN];
    let offset = buffer.as_ptr().align_offset(ALIGN);
    let target = &mut buffer[offset..offset + stride * height];
    let code = context.render(size, c"bgr0", stride, target);
    if code < 0 {
        return Err(declined("libmpv cannot render it"));
    }
    // Packed in place: the rows only move towards the start.
    for y in 0..height {
        buffer.copy_within(offset + y * stride..offset + y * stride + row, y * row);
    }
    buffer.truncate(row * height);
    Ok(buffer)
}

/// Accepts one opaque, upright SDR image; the software renderer draws the others differently.
fn check_plain_picture(handle: &MpvHandle) -> Result<()> {
    if handle.get_property_flag("current-tracks/video/image") != Some(true) {
        return Err(declined("it moves"));
    }
    let is = |name: &str, plain: &[&str]| {
        handle
            .get_property_string(name)
            .is_none_or(|value| value.is_empty() || plain.contains(&value.as_str()))
    };
    if !is("video-params/alpha", &["none", "no"]) {
        return Err(declined("it is transparent"));
    }
    if !is("video-params/rotate", &["0"]) {
        return Err(declined("it is rotated"));
    }
    if !is(
        "video-params/gamma",
        &["auto", "srgb", "bt.1886", "gamma2.2"],
    ) || !is(
        "video-params/primaries",
        &["auto", "bt.709", "bt.601-525", "bt.601-625"],
    ) {
        return Err(declined("its colors need converting"));
    }
    Ok(())
}

/// A picture shown on a wallpaper window from shared memory. The buffer must live as long as
/// the picture is to stay: keep this until the next one is shown or the window goes away.
#[derive(Debug)]
pub struct StillPicture {
    _buffer: Buffer,
    _pool: SlotPool,
}

impl StillPicture {
    /// Reads `width * height * 4` bytes of [`render_still_picture`] straight into a buffer
    /// and shows it on the surface of `target`, which no other renderer may use.
    ///
    /// # Errors
    ///
    /// Fails, leaving the surface as it was, when `pixels` ends early or the buffer cannot be
    /// made.
    pub fn show(
        (surface, shm): Target,
        (width, height): (u32, u32),
        pixels: &mut impl Read,
    ) -> Result<Self> {
        let error = |e: &dyn std::fmt::Display| VideoError::Render(format!("still picture: {e}"));
        let (stride, bytes) = super::shm::layout(width, height)?;
        let mut pool = SlotPool::new(bytes as usize, &Shm::from(shm)).map_err(|e| error(&e))?;
        let (buffer, canvas) = pool
            .create_buffer(width as i32, height as i32, stride, Format::Xrgb8888)
            .map_err(|e| error(&e))?;
        pixels
            .read_exact(&mut canvas[..bytes as usize])
            .map_err(|e| error(&e))?;
        buffer.attach_to(&surface).map_err(|e| error(&e))?;
        surface.damage(0, 0, i32::MAX, i32::MAX);
        surface.commit();
        // The host also flushes on its next poll if the socket is busy.
        if let Some(backend) = surface.backend().upgrade() {
            let _ = backend.flush();
        }
        Ok(Self {
            _buffer: buffer,
            _pool: pool,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEVELS: [u8; 4] = [0, 37, 128, 255];

    /// A grey picture of four vertical bars, which libmpv takes for an sRGB one.
    fn write_bars(path: &Path, width: usize, height: usize) {
        let row = (0..width).map(|x| LEVELS[x * LEVELS.len() / width]);
        let mut file = format!("P5\n{width} {height}\n255\n").into_bytes();
        file.extend(std::iter::repeat_n(row, height).flatten());
        std::fs::write(path, file).unwrap();
    }

    #[test]
    fn a_picture_keeps_its_brightness_and_fills_the_size_asked_for() {
        let Ok(lib) = MpvLibrary::load(None) else {
            eprintln!("SKIPPED: libmpv is not installed");
            return;
        };
        let path = std::env::temp_dir().join(format!("frame-still-{}.pgm", std::process::id()));
        write_bars(&path, 400, 100);
        // An odd width, so that the rows are not aligned the way libmpv wants them.
        let (width, height) = (202u32, 50u32);
        let pixels = render_still_picture(&lib, &path, (width, height), VideoScaleMode::Stretch);
        std::fs::write(&path, b"P5\n400 100\n").unwrap();
        let damaged = render_still_picture(&lib, &path, (width, height), VideoScaleMode::Stretch);
        std::fs::remove_file(&path).unwrap();
        assert!(damaged.is_err());

        let pixels = pixels.unwrap();
        assert_eq!(pixels.len(), (width * height * 4) as usize);
        for y in [0, height / 2, height - 1] {
            for (bar, level) in LEVELS.into_iter().enumerate() {
                let x = (bar as u32 * 2 + 1) * width / 8;
                let at = ((y * width + x) * 4) as usize;
                for channel in &pixels[at..at + 3] {
                    assert!(
                        channel.abs_diff(level) <= 1,
                        "{channel} for {level} at {x},{y}"
                    );
                }
            }
        }
    }
}
