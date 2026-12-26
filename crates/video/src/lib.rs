//! Hardware-accelerated video wallpaper playback backed by dynamically loaded
//! LGPL-2.1 `libmpv` (`libmpv-2.dll` / `mpv-2.dll`) over native D3D11VA zero-copy.

pub mod error;
#[cfg(target_os = "linux")]
mod linux;
#[cfg_attr(not(any(windows, target_os = "linux")), path = "mpv_unsupported.rs")]
pub mod mpv_ffi;
#[cfg(any(windows, target_os = "linux"))]
pub mod player;
pub mod scaling;
#[cfg(target_os = "linux")]
mod stream_options;

pub use error::{Result, VideoError};
#[cfg(target_os = "linux")]
pub use linux::{SoftwareVideo, StillPicture, render_still_picture};
pub use mpv_ffi::MpvLibrary;
#[cfg(any(windows, target_os = "linux"))]
pub use mpv_ffi::{
    MPV_END_FILE_REASON_EOF, MPV_END_FILE_REASON_ERROR, MPV_END_FILE_REASON_QUIT,
    MPV_END_FILE_REASON_REDIRECT, MPV_END_FILE_REASON_STOP, MpvEventEndFile, MpvEventKind,
    MpvHandle, candidate_mpv_dll_paths,
};
#[cfg(any(windows, target_os = "linux"))]
pub use player::{
    MpvRenderBackend, StreamLoadOptions, VideoPlaybackStats, VideoPlayer, VideoPlayerConfig,
    VideoScalingQuality,
};
pub use scaling::{MpvScalingOptions, VideoScaleMode};

/// Says whether the user asked for the discrete GPU, for players created afterwards.
///
/// On Linux, video is otherwise decoded on the GPU that renders it, so that a hybrid laptop's
/// NVIDIA GPU stays unused; with `true` NVDEC is preferred. No-op elsewhere (the Windows player
/// takes its adapter from [`VideoPlayerConfig::d3d11_adapter`]).
pub fn set_high_performance(enabled: bool) {
    #[cfg(target_os = "linux")]
    linux::set_high_performance(enabled);
    #[cfg(not(target_os = "linux"))]
    let _ = enabled;
}

/// Returns the crate identifier for smoke testing the workspace layout.
#[must_use]
pub const fn crate_name() -> &'static str {
    "frame-video"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_smoke_test() {
        assert_eq!(crate_name(), "frame-video");
    }
}
