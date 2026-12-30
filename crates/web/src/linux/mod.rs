//! Linux web wallpapers: WebKitGTK 4.1 (through `wry`) in one GTK3 Wayland window per monitor.
//!
//! A Wayland surface cannot parent a widget of another connection, so each view owns a GTK
//! toplevel (adopted by the `frame-rust` GNOME Shell extension through its app id and title) or a
//! `gtk-layer-shell` background surface. The desktop host's own surface is never mapped.

mod context;
mod layer;
pub(crate) mod media;
pub(crate) mod paths;
mod server;
mod share;
mod store;
pub(crate) mod view;

use std::cell::Cell;
use std::rc::Rc;
use std::time::Duration;

use gtk::glib;

use crate::error::{Result, WebError};

/// Wayland `app_id` of the wallpaper toplevels; must match the desktop host and the extension.
const APP_ID: &str = "io.github.frame_rust.Wallpaper";

/// Most pending events handled by one zero-duration [`pump_events_for`] call.
const MAX_DRAIN_ITERATIONS: u32 = 256;

/// Properties of the sound streams WebKit opens. Without them they carry `media.role=Music`, so
/// the sound server would remember a muted wallpaper and mute the user's music player with it.
/// `state.restore-*` keeps WirePlumber from storing or restoring anything for our streams, and
/// `module-stream-restore.id` gives them their own entry on a PulseAudio server.
const STREAM_PROPERTIES: [(&str, &str); 4] = [
    ("application.id", APP_ID),
    ("module-stream-restore.id", APP_ID),
    ("state.restore-props", "false"),
    ("state.restore-target", "false"),
];

/// Appends [`STREAM_PROPERTIES`] to a `PULSE_PROP` value (`key=value` pairs, later ones win).
fn pulse_properties(current: &str) -> String {
    let ours = STREAM_PROPERTIES.map(|(k, v)| format!("{k}={v}")).join(" ");
    format!("{current} {ours}").trim_start().to_string()
}

/// Appends [`STREAM_PROPERTIES`] to a `PIPEWIRE_PROPS` value (an SPA-JSON object).
fn pipewire_properties(current: &str) -> String {
    let ours = STREAM_PROPERTIES
        .map(|(k, v)| format!("{k} = \"{v}\""))
        .join(" ");
    let inner = current.trim();
    let inner = inner.strip_prefix('{').unwrap_or(inner);
    let inner = inner.strip_suffix('}').unwrap_or(inner).trim();
    format!("{{ {inner} {ours} }}")
}

/// Keeps the wallpaper's mute and volume out of the sound server's memory, by setting
/// `PULSE_PROP` and `PIPEWIRE_PROPS` for the web processes to inherit. A view cannot be built
/// without it.
///
/// # Safety
///
/// Changes the environment: call it while the process has only one thread.
pub unsafe fn isolate_audio_streams() {
    let value = |name: &str| std::env::var(name).unwrap_or_default();
    let pulse = pulse_properties(&value("PULSE_PROP"));
    let pipewire = pipewire_properties(&value("PIPEWIRE_PROPS"));
    // SAFETY: the caller guarantees that no other thread reads the environment.
    unsafe {
        std::env::set_var("PULSE_PROP", pulse);
        std::env::set_var("PIPEWIRE_PROPS", pipewire);
    }
}

/// Fails unless [`isolate_audio_streams`] (or the same setting from outside) is in effect.
pub(crate) fn require_isolated_audio() -> Result<()> {
    if std::env::var("PULSE_PROP").is_ok_and(|p| p.contains("state.restore-props=false")) {
        return Ok(());
    }
    Err(WebError::WebView(
        "refusing to play web audio that the sound server would remember for other apps \
         (isolate_audio_streams was not called)"
            .to_string(),
    ))
}

/// Initialises GTK for Wayland on the calling thread. Every view must live on that thread.
pub(crate) fn init_gtk() -> Result<()> {
    if gtk::is_initialized_main_thread() {
        return Ok(());
    }
    if gtk::is_initialized() {
        return Err(WebError::WebView(
            "GTK was initialised on another thread".to_string(),
        ));
    }
    gtk::gdk::set_allowed_backends("wayland");
    // WebKit derives the accessibility bus name from the program name. The
    // Flatpak portal only allows names under the installed application ID.
    let id = std::env::var("FLATPAK_ID").or_else(|_| std::env::var("FRAME_PLASMA_APP_ID"));
    glib::set_prgname(Some(id.as_deref().unwrap_or(APP_ID)));
    gtk::init().map_err(|e| WebError::WebView(format!("GTK initialisation failed: {e}")))
}

/// Runs the GLib main loop (GTK and WebKit events) on the calling thread for `duration`.
///
/// Sleeps in the loop while nothing is pending. A zero duration only drains queued events.
pub fn pump_events_for(duration: Duration) {
    let context = glib::MainContext::default();
    if duration.is_zero() {
        for _ in 0..MAX_DRAIN_ITERATIONS {
            if !context.iteration(false) {
                break;
            }
        }
        return;
    }
    let expired = Rc::new(Cell::new(false));
    let flag = Rc::clone(&expired);
    glib::timeout_add_local_once(duration, move || flag.set(true));
    while !expired.get() {
        context.iteration(true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stream_properties_extend_what_the_user_set() {
        let pulse = pulse_properties("a=1");
        assert!(pulse.starts_with("a=1 application.id=io.github.frame_rust.Wallpaper "));
        assert!(pulse.contains(" state.restore-props=false"));
        assert!(pulse_properties("").starts_with("application.id="));
        let pipewire = pipewire_properties("{ a = 1 }");
        assert!(pipewire.starts_with("{ a = 1 application.id = \""));
        assert!(pipewire.ends_with("state.restore-target = \"false\" }"));
    }
}
