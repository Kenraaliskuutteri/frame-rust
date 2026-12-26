//! Spotify can publish the new timeline tens of seconds before its SMTC text.
use super::{MediaMetadataSnapshot, MediaPlaybackState};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowTextW, GetWindowThreadProcessId,
};
use windows::core::BOOL;

#[derive(Default)]
pub(super) struct TitleFallback {
    started: Option<Instant>,
    track: Option<(String, String)>,
}

impl TitleFallback {
    pub(super) fn update(
        &mut self,
        prev: &MediaMetadataSnapshot,
        snap: &MediaMetadataSnapshot,
        now: Instant,
        caption: impl FnOnce() -> Option<String>,
    ) -> bool {
        let id = &snap.source_app_id;
        let desktop = id.eq_ignore_ascii_case("Spotify.exe")
            || id.eq_ignore_ascii_case("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify");
        if !desktop || !snap.has_same_track_key(prev) || snap.state == MediaPlaybackState::Stopped {
            self.started = None;
            return self.track.take().is_some();
        }

        let restart = snap.position_sec < 3.0 && prev.position_sec - snap.position_sec > 2.0;
        let duration_changed = prev.duration_sec > 0.0
            && snap.duration_sec > 0.0
            && (prev.duration_sec - snap.duration_sec).abs() > 0.5;
        let mut changed = false;
        if snap.state == MediaPlaybackState::Playing && (duration_changed || restart) {
            self.started = Some(now);
            changed = self.track.take().is_some();
        }
        let Some(started) = self.started else {
            return changed;
        };
        let age = now.duration_since(started);
        if age >= Duration::from_secs(60) {
            self.started = None;
            return self.track.take().is_some();
        }
        // Retry briefly if the window caption trails the timeline. Never scan on idle polls.
        if self.track.is_none()
            && age < Duration::from_secs(2)
            && snap.state == MediaPlaybackState::Playing
            && let Some(text) = caption()
            && let Some((artist, title)) = text.split_once(" - ")
            && !artist.trim().is_empty()
            && !title.trim().is_empty()
            && title.trim() != snap.title.trim()
            && !text.ends_with(&format!(" - {}", snap.title.trim()))
        {
            self.track = Some((artist.trim().to_owned(), title.trim().to_owned()));
            changed = true;
        }
        changed
    }

    pub(super) fn apply(&self, snap: &mut MediaMetadataSnapshot) {
        if let Some((artist, title)) = &self.track {
            snap.artist.clone_from(artist);
            snap.title.clone_from(title);
            snap.album_title.clear();
            snap.album_artist.clear();
            snap.sub_title.clear();
        }
    }
}

pub(super) fn window_caption() -> Option<String> {
    unsafe extern "system" fn visit(hwnd: HWND, data: LPARAM) -> BOOL {
        let mut class = [0u16; 64];
        // SAFETY: EnumWindows supplies the handle and the slice bounds the write.
        let len = unsafe { GetClassNameW(hwnd, &mut class) }.max(0) as usize;
        if !String::from_utf16_lossy(&class[..len]).starts_with("Chrome_WidgetWin_") {
            return BOOL(1);
        }
        let mut pid = 0;
        // SAFETY: pid is writable for the duration of this call.
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut pid)) };
        if !crate::wasapi::process_exe_name(pid)
            .is_some_and(|s| s.eq_ignore_ascii_case("Spotify.exe"))
        {
            return BOOL(1);
        }
        let mut buf = [0u16; 1024];
        // SAFETY: GetWindowTextW receives a bounded writable slice.
        let len = unsafe { GetWindowTextW(hwnd, &mut buf) }.max(0) as usize;
        if len == 0 || len >= buf.len() - 1 {
            return BOOL(1);
        }
        let text = String::from_utf16_lossy(&buf[..len]);
        if !text.contains(" - ") {
            return BOOL(1);
        }
        // SAFETY: data points to the local result for this synchronous enumeration.
        unsafe { *(data.0 as *mut Option<String>) = Some(text) };
        BOOL(0)
    }
    let mut result: Option<String> = None;
    // SAFETY: result stays alive and exclusively available to visit until EnumWindows returns.
    let _ = unsafe { EnumWindows(Some(visit), LPARAM((&raw mut result) as isize)) };
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playing(seconds: f64) -> MediaMetadataSnapshot {
        MediaMetadataSnapshot {
            source_app_id: "Spotify.exe".into(),
            state: MediaPlaybackState::Playing,
            title: "First".into(),
            artist: "Band".into(),
            album_title: "First album".into(),
            duration_sec: seconds,
            ..Default::default()
        }
    }

    #[test]
    fn bridges_stale_text_until_smtc_catches_up() {
        let mut fallback = TitleFallback::default();
        let now = Instant::now();
        let raw = playing(266.0);
        assert!(fallback.update(&playing(318.0), &raw, now, || Some(
            "Другой - Second - Live".into()
        )));
        assert!(!fallback.update(&raw, &raw, now + Duration::from_secs(29), || panic!()));
        let mut shown = raw.clone();
        fallback.apply(&mut shown);
        assert_eq!(shown.title, "Second - Live");
        assert_eq!(shown.artist, "Другой");
        assert!(shown.album_title.is_empty());
        assert_eq!(shown.duration_sec, raw.duration_sec);
        let mut fresh = raw.clone();
        fresh.title = "Second (Live)".into();
        assert!(fallback.update(&raw, &fresh, now + Duration::from_secs(30), || panic!()));
        fallback.apply(&mut fresh);
        assert_eq!(fresh.title, "Second (Live)");
    }

    #[test]
    fn ignores_generic_captions_and_retries_after_timeline_reset() {
        let mut fallback = TitleFallback::default();
        let now = Instant::now();
        let raw = playing(180.0);
        let mut old = raw.clone();
        old.position_sec = 120.0;
        for text in ["Spotify Premium", "Advertisement", " - ", "Band - First"] {
            assert!(!fallback.update(&old, &raw, now, || Some(text.into())));
        }
        assert!(fallback.update(&raw, &raw, now, || Some("Band - Second".into())));
        let next = playing(200.0);
        assert!(fallback.update(&raw, &next, now, || Some("Band - Third".into())));
        let mut shown = next.clone();
        fallback.apply(&mut shown);
        assert_eq!(shown.title, "Third");
        assert!(fallback.update(&next, &next, now + Duration::from_secs(60), || panic!()));
        assert!(fallback.track.is_none());
    }

    #[test]
    fn no_window_lookup_on_normal_polls_pause_or_other_players() {
        let mut fallback = TitleFallback::default();
        let now = Instant::now();
        let raw = playing(180.0);
        assert!(!fallback.update(&raw, &raw, now, || panic!()));
        let mut paused = playing(250.0);
        paused.state = MediaPlaybackState::Paused;
        assert!(!fallback.update(&raw, &paused, now, || panic!()));
        let mut browser = raw.clone();
        browser.source_app_id = "chrome.exe".into();
        let mut next = browser.clone();
        next.duration_sec = 300.0;
        assert!(!fallback.update(&browser, &next, now, || panic!()));
        assert!(fallback.update(&raw, &playing(200.0), now, || Some("Band - Second".into())));
        assert!(fallback.update(&playing(200.0), &browser, now, || panic!()));
        assert!(fallback.track.is_none());
    }
}
