//! Still pictures as wallpapers on Linux without a running player.
//!
//! The worker starts itself once more per display with `still-frame`, which draws the picture
//! with libmpv, writes the pixels to its standard output and ends. The worker puts them into a
//! `wl_shm` buffer and from then on only waits for events, so neither libmpv nor a GL context is
//! loaded while the picture is shown.

use std::collections::HashMap;
use std::io::{self, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use frame_audio::OtherAudioMonitor;
use frame_desktop_host::{DesktopHost, WallpaperWindow};
use frame_video::{MpvLibrary, StillPicture, VideoPlayerConfig, VideoScaleMode};

use crate::own_music::OwnMusic;
use crate::parse_str_flag;

/// What the worker does besides showing the picture.
pub(crate) struct Session<'a> {
    pub(crate) stop: &'a AtomicBool,
    pub(crate) max_seconds: Option<u64>,
    pub(crate) ready_event: Option<&'a str>,
    pub(crate) music: Option<OwnMusic>,
    pub(crate) muted: bool,
    pub(crate) other_audio: Option<OtherAudioMonitor>,
}

/// Whether `media` may be a picture that [`Pictures::draw`] shows as a player with `config`
/// would. The helper has the last word: it refuses what moves, is transparent, and so on.
pub(crate) fn suits(media: &Path, config: &VideoPlayerConfig) -> bool {
    let picture = media
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| {
            ["png", "jpg", "jpeg", "bmp", "webp", "tif", "tiff"]
                .iter()
                .any(|known| ext.eq_ignore_ascii_case(known))
        });
    let adjusted = [
        config.brightness,
        config.contrast,
        config.saturation,
        config.hue,
        config.gamma,
    ]
    .iter()
    .any(|value| value.abs() > 0.01);
    let centered = config.position == VideoPlayerConfig::default().position;
    picture && !adjusted && centered && !config.flip_x && !config.flip_y
}

/// The `still-frame <file> --size WxH [--scale MODE]` command: writes the pixels of the picture
/// to standard output.
pub(crate) fn cmd_still_frame(args: &[String]) -> Result<(), String> {
    let path = args.first().ok_or("missing <picture> for `still-frame`")?;
    let (width, height) = parse_str_flag(args, "--size")
        .and_then(|size| size.split_once('x'))
        .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
        .ok_or("missing --size WxH for `still-frame`")?;
    let scale = parse_str_flag(args, "--scale")
        .and_then(VideoScaleMode::parse)
        .unwrap_or(VideoScaleMode::Fill);
    let lib = MpvLibrary::load(None).map_err(|e| e.to_string())?;
    let pixels = frame_video::render_still_picture(&lib, Path::new(path), (width, height), scale)
        .map_err(|e| e.to_string())?;
    io::stdout()
        .lock()
        .write_all(&pixels)
        .map_err(|e| format!("cannot hand over the picture: {e}"))
}

/// A running `still-frame`, ended and reaped on drop.
struct Drawing {
    helper: Child,
    size: (u32, u32),
}

impl Drop for Drawing {
    fn drop(&mut self) {
        let _ = self.helper.kill();
        let _ = self.helper.wait();
    }
}

/// The pictures on the displays, by connector name.
pub(crate) struct Pictures<'a> {
    media: &'a Path,
    scale: &'a str,
    shown: HashMap<String, StillPicture>,
}

impl<'a> Pictures<'a> {
    /// Draws `media` on every window of `host`; `None`, with the windows untouched, when it has
    /// to be played instead.
    pub(crate) fn draw(host: &DesktopHost, media: &'a Path, scale: &'a str) -> Option<Self> {
        let mut pictures = Self {
            media,
            scale,
            shown: HashMap::new(),
        };
        let windows: Vec<&WallpaperWindow> = host.windows().iter().collect();
        if windows.is_empty() {
            return None;
        }
        match pictures.show(&windows) {
            Ok(()) => Some(pictures),
            Err(error) if pictures.shown.is_empty() => {
                tracing::debug!(error, "playing the picture instead");
                None
            }
            // The displays differ only in size, so this is not about the picture.
            Err(error) => {
                eprintln!("Picture warning: {error}");
                Some(pictures)
            }
        }
    }

    /// Draws on `windows`, all at the same time.
    fn show(&mut self, windows: &[&WallpaperWindow]) -> Result<(), String> {
        // Also there after an update has replaced the file on disk.
        let program = "/proc/self/exe";
        let mut drawings = Vec::new();
        for window in windows {
            let bounds = window.monitor().bounds;
            let size = (bounds.width(), bounds.height());
            let helper = Command::new(program)
                .arg("still-frame")
                .arg(self.media)
                .args(["--size", &format!("{}x{}", size.0, size.1)])
                .args(["--scale", self.scale])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                // Refusing a picture is normal, and the player reports a damaged one itself.
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("cannot start the picture helper: {e}"))?;
            drawings.push(Drawing { helper, size });
        }
        for (window, mut drawing) in windows.iter().zip(drawings) {
            let target = window.shm_target().ok_or("the desktop has no wl_shm")?;
            let mut pixels = drawing.helper.stdout.take().ok_or("no helper output")?;
            let picture =
                StillPicture::show(target, drawing.size, &mut pixels).map_err(|e| e.to_string())?;
            // The previous picture goes only now that the new one is on the surface.
            self.shown
                .insert(window.monitor().device_name.clone(), picture);
        }
        Ok(())
    }

    /// Waits for display changes, and follows pauses for added music, until the worker stops.
    pub(crate) fn run(
        mut self,
        host: &mut DesktopHost,
        mut session: Session<'_>,
    ) -> Result<(), String> {
        println!(
            "frame-rust picture wallpaper running ({} monitor(s), media=`{}`). Press Ctrl-C to stop.",
            self.shown.len(),
            self.media.display()
        );
        host.reveal_windows();
        if let Some(event) = session.ready_event {
            frame_desktop_host::signal_named_event(event);
        }
        frame_desktop_host::lower_process_priority_below_normal();
        frame_desktop_host::trim_process_working_set();
        let start = Instant::now();
        while !session.stop.load(Ordering::Acquire)
            && session
                .max_seconds
                .is_none_or(|secs| start.elapsed() < Duration::from_secs(secs))
        {
            let events = host.poll_events(true).map_err(|e| e.to_string())?;
            if events.quit_requested {
                break;
            }
            let diff = &events.topology_diff;
            for removed in &diff.removed {
                self.shown.remove(removed);
            }
            let changed: Vec<&WallpaperWindow> = host
                .windows()
                .iter()
                .filter(|window| {
                    let name = &window.monitor().device_name;
                    let is =
                        |monitor: &frame_desktop_host::MonitorInfo| monitor.device_name == *name;
                    diff.added.iter().any(is) || diff.updated.iter().any(is)
                })
                .collect();
            if !changed.is_empty()
                && let Err(error) = self.show(&changed)
            {
                eprintln!("Picture warning: {error}");
            }
            if let Some(music) = session.music.as_mut() {
                let other = session
                    .other_audio
                    .as_ref()
                    .is_some_and(OtherAudioMonitor::is_other_app_playing);
                music.update(
                    events.all_monitors_paused(),
                    session.muted || events.app_rule_mute || other,
                );
            }
            host.wait_for_events(500);
        }
        if let Some(monitor) = session.other_audio.as_mut() {
            monitor.stop();
        }
        println!(
            "Stopped picture wallpaper cleanly after {:.2}s.",
            start.elapsed().as_secs_f32()
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unadjusted_pictures_do_without_a_player() {
        let plain = VideoPlayerConfig::default();
        assert!(suits(Path::new("/a/photo.JPG"), &plain));
        assert!(suits(Path::new("photo.webp"), &plain));
        assert!(!suits(Path::new("anim.gif"), &plain));
        assert!(!suits(Path::new("clip.mp4"), &plain));
        assert!(!suits(Path::new("no-extension"), &plain));
        let darker = VideoPlayerConfig {
            brightness: -20.0,
            ..VideoPlayerConfig::default()
        };
        assert!(!suits(Path::new("photo.jpg"), &darker));
        let mirrored = VideoPlayerConfig {
            flip_x: true,
            ..VideoPlayerConfig::default()
        };
        assert!(!suits(Path::new("photo.jpg"), &mirrored));
        let moved = VideoPlayerConfig {
            position: (0.0, 0.5),
            ..VideoPlayerConfig::default()
        };
        assert!(!suits(Path::new("photo.jpg"), &moved));
    }
}
