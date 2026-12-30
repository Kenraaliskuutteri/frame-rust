//! One WebKitGTK web view in its own GTK3 Wayland window: the Linux [`WebWallpaperView`].

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gtk::prelude::*;
use raw_window_handle::HasWindowHandle;
use serde_json::Value;
use webkit2gtk::{
    HardwareAccelerationPolicy, LoadEvent, PermissionRequestExt, PolicyDecisionExt,
    PolicyDecisionType, ResponsePolicyDecision, ResponsePolicyDecisionExt, SettingsExt,
    SnapshotOptions, SnapshotRegion, URIResponseExt, WebViewExt,
};
use wry::{WebView, WebViewBuilder, WebViewBuilderExtUnix, WebViewExtUnix};

use super::context::seed_view;
use super::server::{AssetServer, random_token};
use super::store::{self, Store};
use super::{init_gtk, layer, pump_events_for, require_isolated_audio};
use crate::error::{Result, WebError};
use crate::host::{WebIpcMessage, WebWallpaperConfig};
use crate::shim::{
    MediaPlaybackState, MediaPropertiesEvent, MediaThumbnailEvent, MediaTimelineEvent,
    build_apply_general_properties_js, build_apply_user_properties_js, build_audio_dispatch_js,
    build_directory_files_js, build_media_properties_js, build_media_thumbnail_js,
    build_preload_shim_js_with_options, build_resolve_random_file_js, build_set_paused_js,
    project_properties_to_js_map,
};

/// How many times a crashed web process is reloaded before the view is left blank.
const MAX_CRASH_RELOADS: u32 = 3;

/// Runs before the shim: reports the `devicePixelRatio` the shim is about to capture, keeps the
/// unpaced `requestAnimationFrame`, and pauses media that starts while the host has paused.
const HOST_PRELOAD_JS: &str = r#"
(function() {
  if (window.__frameNativeRaf) return;
  var nativeRaf = window.requestAnimationFrame.bind(window);
  window.__frameNativeRaf = nativeRaf;
  window.ipc.postMessage(JSON.stringify({ type: "frameHost", dpr: window.devicePixelRatio }));
  window.__frameReportPresented = function() {
    nativeRaf(function() {
      nativeRaf(function() {
        window.ipc.postMessage(JSON.stringify({ type: "frameHost", presented: true }));
      });
    });
  };
  document.addEventListener("play", function(e) {
    if (window.__frameHostPaused && e.target && e.target.pause) {
      e.target.dataset.__frameWasPlaying = "1";
      e.target.pause();
    }
  }, true);
})();
"#;

// WebKitGTK can deliver a final edge motion after GTK reports a leave.
// Only a real GTK enter can resume native hover for that window.
const PLASMA_HOVER_JS: &str = r#"
(() => {
  let outside = false;
  let target = null;
  function track(event) {
    if (!event.isTrusted) return;
    if (outside) {
      event.stopImmediatePropagation();
      return;
    }
    target = event.target;
  }
  for (const type of ["pointerover", "pointermove", "mouseover", "mousemove"]) {
    window.addEventListener(type, track, true);
  }
  window.addEventListener("mouseout", event => {
    if (event.isTrusted && !event.relatedTarget) target = null;
  }, true);
  window.__framePlasmaHover = inside => {
    outside = !inside;
    if (inside || !target) return;
    const element = target.isConnected ? target : document.documentElement;
    target = null;
    const options = { view: window, clientX: -1, clientY: -1, pointerType: "mouse", isPrimary: true };
    const out = { ...options, bubbles: true };
    element.dispatchEvent(new PointerEvent("pointerout", out));
    element.dispatchEvent(new MouseEvent("mouseout", out));
    for (let node = element; node; node = node.parentElement) {
      node.dispatchEvent(new PointerEvent("pointerleave", options));
      node.dispatchEvent(new MouseEvent("mouseleave", options));
    }
  };
})();
"#;

/// Asks the page to report once it has drawn a frame.
const PRESENTED_PROBE_JS: &str =
    "window.__frameReportPresented && window.__frameReportPresented();";

/// Largest IPC message accepted: a whole `localStorage`, JSON-escaped.
const MAX_MESSAGE_BYTES: usize = 32 * 1024 * 1024;

/// Largest distance, in logical pixels, between a monitor origin and its GDK counterpart.
const MONITOR_MATCH_TOLERANCE: i32 = 8;

/// What the page reports about itself.
#[derive(Debug, Default)]
struct PageState {
    /// Native `devicePixelRatio` of the current document, times 1000; 0 until reported.
    dpr_milli: AtomicU32,
    presented: AtomicBool,
}

impl PageState {
    /// Consumes a `frameHost` message; returns `false` for anything else.
    fn record(&self, body: &str) -> bool {
        let Ok(val) = serde_json::from_str::<Value>(body) else {
            return false;
        };
        if val.get("type").and_then(Value::as_str) != Some("frameHost") {
            return false;
        }
        if let Some(dpr) = val.get("dpr").and_then(Value::as_f64) {
            let milli = (dpr.clamp(0.1, 16.0) * 1000.0).round() as u32;
            self.dpr_milli.store(milli, Ordering::Release);
        }
        if val.get("presented").and_then(Value::as_bool) == Some(true) {
            self.presented.store(true, Ordering::Release);
        }
        true
    }
}

/// The script that pauses or resumes a page, including `<audio>` elements.
fn pause_js(paused: bool) -> String {
    let audio = if paused {
        r#"if (!a.paused) { a.dataset.__frameWasPlaying = "1"; a.pause(); }"#
    } else {
        r#"if (a.dataset.__frameWasPlaying === "1") { delete a.dataset.__frameWasPlaying; a.play().catch(function() {}); }"#
    };
    format!(
        "window.__frameHostPaused = {paused}; {} document.querySelectorAll(\"audio\").forEach(function(a) {{ {audio} }});",
        build_set_paused_js(paused)
    )
}

/// Limits `js` to documents of `origin`, so host data never reaches a page navigated elsewhere.
fn only_on_origin(origin: &str, js: &str) -> String {
    format!("if (window.location.origin === \"{origin}\") {{\n{js}\n}}")
}

/// Pauses or resumes `<video>` and `<audio>` of a page without the shim; carries no host data.
fn remote_media_js(paused: bool) -> String {
    let action = if paused {
        r#"if (!m.paused) { m.dataset.frameResume = "1"; m.pause(); }"#
    } else {
        r#"if (m.dataset.frameResume) { delete m.dataset.frameResume; m.play().catch(function() {}); }"#
    };
    format!("document.querySelectorAll(\"video,audio\").forEach(function(m) {{ {action} }});")
}

/// Pauses pages the shim does not reach (after a redirect to a website), from the host side: the
/// web view is hidden, so WebKit stops animating it, and its window shows a still of it instead.
#[derive(Clone)]
struct Freezer {
    view: webkit2gtk::WebView,
    window: gtk::Window,
    still: Rc<RefCell<Option<gtk::cairo::ImageSurface>>>,
    /// Whether the host wants the page paused.
    paused: Rc<Cell<bool>>,
    muted: Rc<Cell<bool>>,
}

impl Freezer {
    fn new(view: webkit2gtk::WebView, window: gtk::Window, muted: bool) -> Self {
        let still: Rc<RefCell<Option<gtk::cairo::ImageSurface>>> = Rc::default();
        // Lets the handler below paint where the theme would draw the window background.
        window.set_app_paintable(true);
        let painted = Rc::clone(&still);
        window.connect_draw(move |window, cr| {
            if let Some(still) = painted.borrow().as_ref() {
                let (scale_x, scale_y) = still.device_scale();
                let allocation = window.allocation();
                cr.scale(
                    f64::from(allocation.width()) * scale_x / f64::from(still.width().max(1)),
                    f64::from(allocation.height()) * scale_y / f64::from(still.height().max(1)),
                );
                if cr.set_source_surface(still, 0.0, 0.0).is_ok() {
                    let _ = cr.paint();
                }
            }
            gtk::glib::Propagation::Proceed
        });
        Self {
            view,
            window,
            still,
            paused: Rc::default(),
            muted: Rc::new(Cell::new(muted)),
        }
    }

    /// Returns whether the page is a website, out of the shim's reach.
    fn is_remote(&self) -> bool {
        self.view.uri().is_some_and(|u| u.starts_with("https://"))
    }

    /// Freezes a remote page if the host wants it paused; does nothing for the wallpaper's own.
    fn freeze(&self) {
        if !self.paused.get() || !self.is_remote() {
            return;
        }
        self.view.set_is_muted(true);
        run_unguarded(&self.view, &remote_media_js(true));
        let this = self.clone();
        self.view.snapshot(
            SnapshotRegion::Visible,
            SnapshotOptions::NONE,
            gtk::gio::Cancellable::NONE,
            move |result| {
                if !this.paused.get() {
                    return;
                }
                let still = result
                    .ok()
                    .and_then(|s| gtk::cairo::ImageSurface::try_from(s).ok());
                // A view that is already hidden has nothing to snapshot; keep the older still.
                if still.is_some() {
                    *this.still.borrow_mut() = still;
                }
                this.view.hide();
                this.window.queue_draw();
            },
        );
    }

    fn set_paused(&self, paused: bool) {
        self.paused.set(paused);
        if paused {
            self.freeze();
        } else {
            if !self.view.is_visible() {
                self.view.show();
                self.still.borrow_mut().take();
            }
            self.view.set_is_muted(self.muted.get());
            run_unguarded(&self.view, &remote_media_js(false));
        }
    }

    fn set_muted(&self, muted: bool) {
        self.muted.set(muted);
        self.view
            .set_is_muted(muted || (self.paused.get() && self.is_remote()));
    }
}

/// Runs `js` in whatever page `view` shows; for scripts that carry no host data.
fn run_unguarded(view: &webkit2gtk::WebView, js: &str) {
    view.evaluate_javascript(js, None, None, gtk::gio::Cancellable::NONE, |_| {});
}

/// The monitor a Linux web wallpaper window is placed on.
#[derive(Debug, Clone)]
pub struct LinuxMonitorTarget {
    /// Connector name (for example `DP-1`); the GNOME extension reads it from the window title.
    pub connector: String,
    /// Logical (compositor) position of the monitor's top-left corner.
    pub logical_origin: (i32, i32),
    /// `true` places the window with `wlr-layer-shell` instead of as an `xdg_toplevel`.
    pub layer_shell: bool,
    /// Private Wayland socket for a nested wallpaper compositor.
    pub private_display: Option<String>,
    /// Allow pointer input on the exposed layer-shell wallpaper.
    pub interactive: bool,
    /// Lets the wallpaper navigate itself to an `https://` website
    /// (`AppSettings::allow_web_redirects`). The remote page gets no IPC, host data or assets.
    pub allow_web_redirects: bool,
}

/// Converts physical pixels to logical window units for a monitor scale factor.
fn logical_extent(physical: u32, dpi_scale: f32) -> i32 {
    ((physical as f32 / dpi_scale.max(0.5)).round() as i32).max(1)
}

/// Maps a monitor-local physical coordinate to what the shim expects: it divides by the
/// `devicePixelRatio` the document started with, which differs from the physical scale under
/// fractional scaling and after a scale change.
fn shim_coordinate(physical: i32, physical_extent: u32, css_extent: i32, page_dpr: f64) -> i32 {
    let fraction = f64::from(physical) / f64::from(physical_extent.max(1));
    (fraction * f64::from(css_extent) * page_dpr).round() as i32
}

/// Assembles the preload script of a view. Every frame of a page can post to WebKit's message
/// handler, so what our scripts send starts with `secret`, which only this closure holds: they get
/// a private `__frameIpc` in place of `window.ipc`. `shim_js` must not contain `window.ipc` in
/// its data (see [`hide_ipc_name`]).
fn guarded_preload(secret: &str, shim_js: &str) -> String {
    let scripts = format!("{}{HOST_PRELOAD_JS}{shim_js}", store::PRELOAD_JS)
        .replace("window.ipc", "__frameIpc");
    format!(
        r#"const __frameIpc = (function() {{
  const handler = window.webkit.messageHandlers.ipc;
  const post = handler.postMessage.bind(handler);
  return {{ postMessage: function(body) {{ post("{secret}" + body); }} }};
}})();
{scripts}"#
    )
}

/// Sets `filter`, the CSS form of the color controls (#11), on the page's root element.
fn color_filter_js(filter: &str) -> String {
    format!(
        r#"
(function() {{
  const apply = function() {{
    if (document.documentElement) document.documentElement.style.filter = {};
  }};
  apply();
  document.addEventListener("DOMContentLoaded", apply, {{ once: true }});
}})();
"#,
        Value::from(filter)
    )
}

/// Spells `window.ipc` inside JSON data so that [`guarded_preload`] leaves it alone.
fn hide_ipc_name(json: &str) -> String {
    json.replace("window.ipc", "window\\u002eipc")
}

/// Parses one `window.ipc.postMessage` body from the shim.
fn parse_ipc_message(body: &str) -> Vec<WebIpcMessage> {
    let Ok(val) = serde_json::from_str::<Value>(body) else {
        return Vec::new();
    };
    let text = |key: &str| {
        val.get(key)
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    };
    match val.get("type").and_then(Value::as_str) {
        Some("domReady") => {
            let cross_origin = val
                .get("hasCrossOriginIframe")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut out = Vec::new();
            if cross_origin {
                out.push(WebIpcMessage::CrossOriginIframe);
            }
            out.push(WebIpcMessage::DomReady);
            out
        }
        Some("crossOriginIframe") => vec![WebIpcMessage::CrossOriginIframe],
        Some("listenerRegistered") => {
            vec![WebIpcMessage::ListenerRegistered { kind: text("kind") }]
        }
        Some("requestRandomFile") => vec![WebIpcMessage::RequestRandomFile {
            id: val.get("id").and_then(Value::as_u64).unwrap_or(0),
            property_name: text("propertyName"),
        }],
        _ => Vec::new(),
    }
}

/// Returns the message our own script sent, if `raw` carries the view's `secret`.
fn authentic_body<'a>(raw: &'a str, secret: &str) -> Option<&'a str> {
    if raw.len() > MAX_MESSAGE_BYTES {
        return None;
    }
    raw.strip_prefix(secret)
}

/// Consumes a `frameStorage` message; returns `false` for anything else.
fn save_storage(store: Option<&Store>, body: &str) -> bool {
    // Cheap test first: every other message is parsed by `parse_ipc_message`.
    if !body.starts_with(r#"{"type":"frameStorage""#) {
        return false;
    }
    let ops = serde_json::from_str::<Value>(body).ok();
    if let Some(store) = store
        && let Some(ops) = ops.as_ref().and_then(|v| v.get("ops")?.as_array())
        && let Err(err) = store.apply(ops)
    {
        tracing::warn!(error = %err, "cannot save the wallpaper's localStorage");
        eprintln!("Warning: cannot save the web wallpaper's localStorage: {err}");
    }
    true
}

/// Returns whether the top-level page may navigate to `uri`: the wallpaper's own `origin` (which
/// ends in `/`), and any `https://` website when the user allows redirects.
fn navigation_allowed(uri: &str, origin: &str, allow_redirects: bool) -> bool {
    uri.starts_with(origin)
        || uri == "about:blank"
        || (allow_redirects && uri.starts_with("https://"))
}

/// Returns the index of the origin closest to `wanted`, within [`MONITOR_MATCH_TOLERANCE`].
fn closest_origin(wanted: (i32, i32), origins: &[(i32, i32)]) -> Option<usize> {
    let distance = |o: &(i32, i32)| (o.0 - wanted.0).abs().max((o.1 - wanted.1).abs());
    (0..origins.len())
        .min_by_key(|&i| distance(&origins[i]))
        .filter(|&i| distance(&origins[i]) <= MONITOR_MATCH_TOLERANCE)
}

/// Finds the GDK monitor at logical `origin` (GDK3 does not expose connector names).
fn gdk_monitor_at(origin: (i32, i32)) -> Option<gtk::gdk::Monitor> {
    let display = gtk::gdk::Display::default()?;
    let monitors: Vec<_> = (0..display.n_monitors())
        .filter_map(|i| display.monitor(i))
        .collect();
    let origins: Vec<_> = monitors
        .iter()
        .map(|m| (m.geometry().x(), m.geometry().y()))
        .collect();
    let found = closest_origin(origin, &origins).map(|i| monitors[i].clone());
    if found.is_none() {
        tracing::warn!(
            ?origin,
            ?origins,
            "no GDK monitor matches; the compositor picks one"
        );
    }
    found
}

/// Hosted WebKitGTK view rendering a Wallpaper Engine HTML/JS wallpaper on one monitor.
pub struct WebWallpaperView {
    // Field declaration order matters: drop `webview` before `window`.
    webview: WebView,
    _seed: webkit2gtk::WebView,
    _assets: Arc<AssetServer>,
    window: gtk::Window,
    freezer: Freezer,
    native_pointer_input: bool,
    native_pointer_down: Rc<Cell<bool>>,
    /// Physical size of the monitor, the space cursor positions are in.
    width: Cell<u32>,
    height: Cell<u32>,
    dpi_scale: f32,
    paused: bool,
    muted: bool,
    wants_audio: bool,
    wants_media: bool,
    needs_media_resync: bool,
    ipc_inbox: Arc<Mutex<Vec<WebIpcMessage>>>,
    directory_bindings: BTreeMap<String, PathBuf>,
    random_counter: usize,
    page: Arc<PageState>,
    /// Properties applied after creation, sent again when the page reloads.
    user_properties: RefCell<BTreeMap<String, Value>>,
    general_properties: RefCell<Option<(u32, String)>>,
}

fn watch_plasma_hover(widget: &webkit2gtk::WebView, origin: &str) {
    use gtk::gdk::{EventMask, NotifyType};

    widget.add_events(EventMask::ENTER_NOTIFY_MASK | EventMask::LEAVE_NOTIFY_MASK);
    let forward = |inside: bool| {
        let js = only_on_origin(origin, &format!("window.__framePlasmaHover?.({inside});"));
        move |view: &webkit2gtk::WebView, event: &gtk::gdk::EventCrossing| {
            if event.detail() != NotifyType::Inferior {
                view.evaluate_javascript(
                    &js,
                    None,
                    None,
                    None::<&gtk::gio::Cancellable>,
                    |result| {
                        if let Err(error) = result {
                            tracing::debug!(%error, "could not forward Plasma pointer crossing");
                        }
                    },
                );
            }
            gtk::glib::Propagation::Proceed
        }
    };
    widget.connect_enter_notify_event(forward(true));
    widget.connect_leave_notify_event(forward(false));
}

// Keep the wallpaper identity (including Plasma's fade hint) on the Wayland
// surface without changing the process name used by the Flatpak portal.
fn set_wallpaper_app_id(window: &gtk::Window) {
    #[link(name = "gdk-3")]
    unsafe extern "C" {
        fn gdk_wayland_window_set_application_id(
            window: *mut gtk::gdk::ffi::GdkWindow,
            application_id: *const std::ffi::c_char,
        );
    }

    let id = std::env::var("FRAME_PLASMA_APP_ID").unwrap_or_else(|_| super::APP_ID.to_owned());
    let id = gtk::glib::GString::from(id);
    window.connect_realize(move |widget| {
        if let Some(surface) = widget.window() {
            // SAFETY: init_gtk restricts GDK to Wayland. The realised toplevel
            // and NUL-terminated ID are live for the duration of this call.
            unsafe { gdk_wayland_window_set_application_id(surface.as_ptr(), id.as_ptr()) };
        }
    });
}

// Keep all monitor windows on one Wayland connection so pointer leave and enter
// are dispatched in order. GDK's display name may differ from the socket we opened.
fn wallpaper_display(name: &str) -> Result<gtk::gdk::Display> {
    thread_local! {
        static DISPLAY: RefCell<Option<(String, gtk::gdk::Display)>> = const { RefCell::new(None) };
    }
    if let Some(display) = DISPLAY.with_borrow(|slot| {
        slot.as_ref()
            .filter(|(socket, display)| socket == name && !display.is_closed())
            .map(|(_, display)| display.clone())
    }) {
        return Ok(display);
    }
    let display = gtk::gdk::Display::open(name)
        .ok_or_else(|| WebError::WebView(format!("cannot open wallpaper display {name}")))?;
    DISPLAY.set(Some((name.to_owned(), display.clone())));
    Ok(display)
}

impl WebWallpaperView {
    /// Always fails on Linux: a Wayland surface cannot parent the web view. Use
    /// [`Self::build_for_monitor`].
    pub fn build_for_window<W: HasWindowHandle>(
        parent_window: &W,
        config: WebWallpaperConfig,
    ) -> Result<Self> {
        let _ = (parent_window, config);
        Err(WebError::Unsupported(
            "embedding a web view in another window on Linux",
        ))
    }

    /// Creates the wallpaper window for `target` and loads the wallpaper in it.
    pub fn build_for_monitor(
        target: &LinuxMonitorTarget,
        config: WebWallpaperConfig,
    ) -> Result<Self> {
        let entry_disk = config.root_dir.join(&config.entry_file);
        if !entry_disk.is_file() {
            return Err(WebError::EntryNotFound(entry_disk));
        }
        require_isolated_audio()?;
        init_gtk()?;
        // GTK uses a separate connection from the host. A toplevel on the session
        // display here would cover Plasma's icons even with the native host embedded.
        if let Some(name) = target.private_display.as_deref() {
            let display = wallpaper_display(name)?;
            // Set the worker display before WebKit creates its shared context.
            gtk::gdk::DisplayManager::get().set_default_display(&display);
        }

        let user_props = config
            .project
            .as_ref()
            .map(project_properties_to_js_map)
            .unwrap_or_default();
        let user_json = serde_json::to_string(&Value::Object(user_props))
            .map_err(|e| WebError::Serialization(e.to_string()))?;
        let general_json = serde_json::to_string(&serde_json::json!({
            "fps": config.target_fps,
            "language": config.language,
            "__frameMuted": config.muted,
        }))
        .map_err(|e| WebError::Serialization(e.to_string()))?;
        let mut shim_js = build_preload_shim_js_with_options(
            &hide_ipc_name(&user_json),
            &general_json,
            f32::from(config.render_scale_percent.clamp(50, 100)) / 100.0,
            !config.high_perf_gpu,
        );
        let plasma = target.private_display.is_some();
        if plasma {
            // Register before the shim starts counting wallpaper mouse listeners.
            shim_js.insert_str(0, PLASMA_HOVER_JS);
        }
        if let Some(filter) = &config.css_filter {
            shim_js.push_str(&color_filter_js(filter));
        }

        // Fails, before any window exists, when the sandbox cannot start.
        let assets = AssetServer::shared(&config.root_dir)?;
        let seed = seed_view(assets.id())?;

        let dpi_scale = config.dpi_scale.max(0.5);
        let window = gtk::Window::new(gtk::WindowType::Toplevel);
        if std::env::var_os("FLATPAK_ID").is_some() {
            set_wallpaper_app_id(&window);
        }
        window.set_title(&format!("frame-rust-wallpaper@{}", target.connector));
        window.set_decorated(false);
        window.set_accept_focus(false);
        window.set_focus_on_map(false);
        window.set_default_size(
            logical_extent(config.width, dpi_scale),
            logical_extent(config.height, dpi_scale),
        );
        // The window goes away only with the view.
        window.connect_delete_event(|_, _| gtk::glib::Propagation::Stop);
        if target.layer_shell {
            layer::make_background(&window, gdk_monitor_at(target.logical_origin).as_ref())?;
        }

        let origin = assets.origin();
        let secret = random_token()
            .map_err(|e| WebError::WebView(format!("cannot read random bytes: {e}")))?;
        let preload_js = only_on_origin(
            origin.trim_end_matches('/'),
            &guarded_preload(&secret, &shim_js),
        );
        let page: Arc<PageState> = Arc::default();
        let page_sink = Arc::clone(&page);
        let ipc_origin = origin.clone();
        let store = assets.store().cloned();

        let ipc_inbox: Arc<Mutex<Vec<WebIpcMessage>>> = Arc::default();
        let ipc_sink = Arc::clone(&ipc_inbox);
        let webview = WebViewBuilder::new()
            // Replaces wry's own context with the folder's sandboxed one.
            .with_incognito(true)
            .with_related_view(seed.clone())
            .with_background_color((0, 0, 0, 255))
            .with_autoplay(true)
            .with_focused(false)
            .with_devtools(config.devtools)
            .with_initialization_script(&preload_js)
            .with_new_window_req_handler(|_url, _features| wry::NewWindowResponse::Deny)
            .with_ipc_handler(move |req| {
                // The request URI is the page's current address.
                if !req.uri().to_string().starts_with(&ipc_origin) {
                    return;
                }
                let Some(body) = authentic_body(req.body(), &secret) else {
                    return;
                };
                if page_sink.record(body) || save_storage(store.as_ref(), body) {
                    return;
                }
                if let Ok(mut guard) = ipc_sink.lock() {
                    guard.extend(parse_ipc_message(body));
                }
            })
            .build_gtk(&window)
            .map_err(|e| WebError::WebView(e.to_string()))?;

        if plasma {
            watch_plasma_hover(&webview.webview(), origin.trim_end_matches('/'));
        }
        let freezer = Freezer::new(webview.webview(), window.clone(), config.muted);
        harden(
            &webview.webview(),
            &config,
            origin,
            assets.entry_url(&config.entry_file),
            target.allow_web_redirects,
            Arc::clone(&page),
            freezer.clone(),
        );
        webview
            .load_url(&assets.entry_url(&config.entry_file))
            .map_err(|e| WebError::WebView(e.to_string()))?;

        let native_pointer_input = target.layer_shell && target.interactive;
        let native_pointer_down = Rc::new(Cell::new(false));
        if native_pointer_input {
            let button_state = Rc::clone(&native_pointer_down);
            webview
                .webview()
                .connect_button_press_event(move |_, event| {
                    if event.button() == 1 {
                        button_state.set(true);
                    }
                    gtk::glib::Propagation::Proceed
                });
            let button_state = Rc::clone(&native_pointer_down);
            webview
                .webview()
                .connect_button_release_event(move |_, event| {
                    if event.button() == 1 {
                        button_state.set(false);
                    }
                    gtk::glib::Propagation::Proceed
                });
            let button_state = Rc::clone(&native_pointer_down);
            webview.webview().connect_grab_broken_event(move |_, _| {
                button_state.set(false);
                gtk::glib::Propagation::Proceed
            });
        }
        window.show_all();
        // Plasma forwards only passive hover on its private display.
        if !native_pointer_input && !plasma && !config.devtools {
            window.input_shape_combine_region(Some(&gtk::cairo::Region::create()));
        }
        pump_events_for(Duration::ZERO);

        tracing::info!(
            origin = %assets.origin(),
            entry = %config.entry_file,
            connector = %target.connector,
            width = config.width,
            height = config.height,
            "initialized WebKitGTK wallpaper"
        );

        Ok(Self {
            webview,
            _seed: seed,
            _assets: assets,
            window,
            freezer,
            native_pointer_input,
            native_pointer_down,
            width: Cell::new(config.width.max(1)),
            height: Cell::new(config.height.max(1)),
            dpi_scale,
            paused: false,
            muted: config.muted,
            wants_audio: false,
            wants_media: false,
            needs_media_resync: false,
            ipc_inbox,
            directory_bindings: BTreeMap::new(),
            random_counter: 0,
            page,
            user_properties: RefCell::default(),
            general_properties: RefCell::default(),
        })
    }

    /// Resizes the window to the monitor's physical size (at the current DPI scale).
    pub fn resize(&self, width: u32, height: u32) -> Result<()> {
        self.width.set(width.max(1));
        self.height.set(height.max(1));
        self.window.resize(
            logical_extent(width, self.dpi_scale),
            logical_extent(height, self.dpi_scale),
        );
        Ok(())
    }

    /// Updates the monitor DPI scale factor after a display scaling change.
    pub fn set_dpi_scale(&mut self, dpi_scale: f32) {
        self.dpi_scale = dpi_scale.max(0.5);
    }

    /// Pauses or resumes the wallpaper through the shim (`setPaused`, `requestAnimationFrame`,
    /// timers, media and CSS animations); the last frame stays on screen.
    pub fn set_paused(&mut self, paused: bool) -> Result<()> {
        if self.paused == paused {
            return Ok(());
        }
        // Carries no host data, so it may also reach a redirected page to pause its audio.
        self.run_script(&pause_js(paused))?;
        self.freezer.set_paused(paused);
        if self.native_pointer_input {
            self.native_pointer_down.set(false);
            if paused {
                self.window
                    .input_shape_combine_region(Some(&gtk::cairo::Region::create()));
            } else {
                self.window.input_shape_combine_region(None);
            }
        }
        self.paused = paused;
        if !paused {
            self.needs_media_resync = true;
        }
        Ok(())
    }

    /// Returns whether this web wallpaper is currently paused.
    #[must_use]
    pub const fn is_paused(&self) -> bool {
        self.paused
    }

    /// Returns `true` if the web page called `window.wallpaperRegisterAudioListener`.
    #[must_use]
    pub const fn wants_audio(&self) -> bool {
        self.wants_audio
    }

    /// Returns `true` if the web page called any `window.wallpaperRegisterMedia*Listener`.
    #[must_use]
    pub const fn wants_media(&self) -> bool {
        self.wants_media
    }

    /// Returns `true` once after `DomReady`, late media listener registration, or unpausing.
    pub const fn take_media_resync_needed(&mut self) -> bool {
        let flag = self.needs_media_resync;
        self.needs_media_resync = false;
        flag
    }

    /// Mutes or unmutes the whole view (`WebKitWebView:is-muted`) and the page's media.
    pub fn set_muted(&mut self, muted: bool) {
        if self.muted == muted {
            return;
        }
        self.muted = muted;
        self.freezer.set_muted(muted);
        let _ = self.eval(&format!(
            "window.__frameBridge && window.__frameBridge.setMuted({muted});"
        ));
    }

    /// Binds a local folder to a `directory` user property (`ondemand` / `fetchall`).
    pub fn bind_directory_property(&mut self, property_name: impl Into<String>, dir: PathBuf) {
        self.directory_bindings.insert(property_name.into(), dir);
    }

    /// Drains queued IPC messages (answering `requestRandomFile`) and returns them.
    pub fn pump_ipc(&mut self) -> Vec<WebIpcMessage> {
        pump_events_for(Duration::ZERO);
        let messages = {
            let Ok(mut guard) = self.ipc_inbox.lock() else {
                return Vec::new();
            };
            std::mem::take(&mut *guard)
        };
        for msg in &messages {
            match msg {
                WebIpcMessage::DomReady => {
                    self.needs_media_resync = true;
                    self.restore_state();
                }
                WebIpcMessage::CrossOriginIframe => {}
                WebIpcMessage::ListenerRegistered { kind } => match kind.as_str() {
                    "audio" => self.wants_audio = true,
                    "media" => {
                        self.wants_media = true;
                        self.needs_media_resync = true;
                    }
                    _ => {}
                },
                WebIpcMessage::RequestRandomFile { id, property_name } => {
                    let picked = self.pick_random_file(property_name).unwrap_or_default();
                    if let Ok(js) = build_resolve_random_file_js(*id, property_name, &picked) {
                        let _ = self.eval(&js);
                    }
                }
            }
        }
        messages
    }

    /// Returns `true` once a page has loaded and drawn a frame (never while hidden).
    #[must_use]
    pub fn is_presented(&self) -> bool {
        self.page.presented.load(Ordering::Acquire)
    }

    /// Sends what a new document (first load, reload or crashed web process) does not know.
    fn restore_state(&self) {
        let result = (|| {
            let props = self.user_properties.borrow();
            if !props.is_empty() {
                self.eval(&build_apply_user_properties_js(&props)?)?;
            }
            if let Some((fps, language)) = self.general_properties.borrow().as_ref() {
                self.eval(&build_apply_general_properties_js(*fps, language)?)?;
            }
            self.eval(&format!(
                "window.__frameBridge && window.__frameBridge.setMuted({});",
                self.muted
            ))?;
            self.eval(PRESENTED_PROBE_JS)?;
            if self.paused {
                self.run_script(&pause_js(true))?;
            }
            Ok::<(), WebError>(())
        })();
        if let Err(err) = result {
            tracing::warn!(error = %err, "could not restore the wallpaper state");
        }
    }

    fn pick_random_file(&mut self, property_name: &str) -> Option<String> {
        let dir = self.directory_bindings.get(property_name)?;
        let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
            .ok()?
            .filter_map(|e| e.ok().map(|entry| entry.path()))
            .filter(|p| p.is_file())
            .collect();
        files.sort();
        if files.is_empty() {
            return None;
        }
        let idx = self.random_counter % files.len();
        self.random_counter = self.random_counter.wrapping_add(1);
        Some(files[idx].to_string_lossy().into_owned())
    }

    /// Runs `js` if the page is still the wallpaper's own.
    fn eval(&self, js: &str) -> Result<()> {
        let origin = self._assets.origin();
        self.run_script(&only_on_origin(origin.trim_end_matches('/'), js))
    }

    fn run_script(&self, js: &str) -> Result<()> {
        self.webview
            .evaluate_script(js)
            .map_err(|e| WebError::WebView(e.to_string()))
    }

    /// Sends updated user properties to `applyUserProperties`.
    pub fn apply_user_properties(&self, props: &BTreeMap<String, Value>) -> Result<()> {
        self.user_properties
            .borrow_mut()
            .extend(props.iter().map(|(k, v)| (k.clone(), v.clone())));
        self.eval(&build_apply_user_properties_js(props)?)
    }

    /// Sends general settings (`fps`, `language`) to `applyGeneralProperties`.
    pub fn apply_general_properties(&self, fps: u32, language: &str) -> Result<()> {
        *self.general_properties.borrow_mut() = Some((fps, language.to_string()));
        self.eval(&build_apply_general_properties_js(fps, language)?)
    }

    /// Pushes a 128-element stereo audio spectrum to registered listeners.
    pub fn push_audio_spectrum(&self, samples: &[f32; 128]) -> Result<()> {
        self.eval(&build_audio_dispatch_js(samples))
    }

    /// Notifies `wallpaperRegisterMediaStatusListener`.
    pub fn push_media_status(&self, enabled: bool) -> Result<()> {
        self.eval(&format!(
            "window.__frameBridge && window.__frameBridge.dispatchMediaStatus({enabled});"
        ))
    }

    /// Notifies `wallpaperRegisterMediaPropertiesListener`.
    pub fn push_media_properties(&self, ev: &MediaPropertiesEvent) -> Result<()> {
        self.eval(&build_media_properties_js(ev)?)
    }

    /// Notifies `wallpaperRegisterMediaPlaybackListener`.
    pub fn push_media_playback(&self, state: MediaPlaybackState) -> Result<()> {
        self.eval(&format!(
            "window.__frameBridge && window.__frameBridge.dispatchMediaPlayback({});",
            state as u8
        ))
    }

    /// Notifies `wallpaperRegisterMediaTimelineListener`.
    pub fn push_media_timeline(&self, ev: MediaTimelineEvent) -> Result<()> {
        let finite = |v: f64| if v.is_finite() { v.max(0.0) } else { 0.0 };
        let (pos, dur) = (finite(ev.position), finite(ev.duration));
        self.eval(&format!(
            "window.__frameBridge && window.__frameBridge.dispatchMediaTimeline({pos:.3}, {dur:.3});"
        ))
    }

    /// Notifies `wallpaperRegisterMediaThumbnailListener`.
    pub fn push_media_thumbnail(&self, ev: &MediaThumbnailEvent) -> Result<()> {
        self.eval(&build_media_thumbnail_js(ev)?)
    }

    /// Notifies `userDirectoryFilesAddedOrChanged` or `userDirectoryFilesRemoved`.
    pub fn notify_directory_files(
        &self,
        property_name: &str,
        files: &[String],
        removed: bool,
    ) -> Result<()> {
        self.eval(&build_directory_files_js(property_name, files, removed)?)
    }

    /// Forwards a monitor-local mouse move (physical pixels) as synthetic DOM events.
    pub fn forward_mouse_move(&self, local_x: i32, local_y: i32) -> Result<()> {
        self.forward_mouse_move_with_buttons(local_x, local_y, 0)
    }

    /// Forwards a mouse move with button state (`1` = primary button held).
    pub fn forward_mouse_move_with_buttons(
        &self,
        local_x: i32,
        local_y: i32,
        buttons: u8,
    ) -> Result<()> {
        if self.native_pointer_input && self.native_pointer_owns_motion() {
            return Ok(());
        }
        let (x, y) = self.shim_position(local_x, local_y);
        self.eval(&format!(
            "window.__frameBridge && window.__frameBridge.dispatchMouseMove({x}, {y}, {buttons});"
        ))
    }

    /// Forwards a primary button press or release (plus `click` on release).
    pub fn forward_mouse_button(&self, local_x: i32, local_y: i32, is_down: bool) -> Result<()> {
        if self.native_pointer_input {
            return Ok(());
        }
        let (x, y) = self.shim_position(local_x, local_y);
        self.eval(&format!(
            "window.__frameBridge && window.__frameBridge.dispatchMouseButton({x}, {y}, {is_down});"
        ))
    }

    fn native_pointer_owns_motion(&self) -> bool {
        if self.native_pointer_down.get() {
            return true;
        }
        let Some(window) = self.window.window() else {
            return false;
        };
        let Some(pointer) = self
            .window
            .display()
            .default_seat()
            .and_then(|seat| seat.pointer())
        else {
            return false;
        };
        let (focused, _, _) = pointer.window_at_position();
        focused.is_some_and(|focus| focus.toplevel() == window)
    }

    fn shim_position(&self, local_x: i32, local_y: i32) -> (i32, i32) {
        let dpr = match self.page.dpr_milli.load(Ordering::Acquire) {
            0 => f64::from(self.window.scale_factor()),
            milli => f64::from(milli) / 1000.0,
        };
        let allocation = self.window.allocation();
        (
            shim_coordinate(local_x, self.width.get(), allocation.width(), dpr),
            shim_coordinate(local_y, self.height.get(), allocation.height(), dpr),
        )
    }
}

impl Drop for WebWallpaperView {
    /// Stops the page and destroys the window. The web process is shared with the folder's other
    /// views and ends with the last of them.
    fn drop(&mut self) {
        let view = self.webview.webview();
        view.stop_loading();
        // SAFETY: `self.window` is owned by this view and never used after this point; the web
        // view it contains is kept alive by `self.webview`'s own reference.
        unsafe { self.window.destroy() };
        pump_events_for(Duration::ZERO);
    }
}

/// Applies the wallpaper security policy and rendering settings to a new web view.
fn harden(
    view: &webkit2gtk::WebView,
    config: &WebWallpaperConfig,
    origin: String,
    entry_url: String,
    allow_redirects: bool,
    page: Arc<PageState>,
    freezer: Freezer,
) {
    if let Some(settings) = WebViewExt::settings(view) {
        settings.set_allow_file_access_from_file_urls(false);
        settings.set_allow_universal_access_from_file_urls(false);
        settings.set_javascript_can_open_windows_automatically(false);
        settings.set_media_playback_requires_user_gesture(false);
        // `--devtools` also mirrors the page console to stdout.
        settings.set_enable_write_console_messages_to_stdout(config.devtools);
        if config.high_perf_gpu {
            settings.set_hardware_acceleration_policy(HardwareAccelerationPolicy::Always);
        }
    }
    view.set_is_muted(config.muted);
    view.connect_permission_request(|_, request| {
        request.deny();
        true
    });
    view.connect_script_dialog(|_, _| true);
    if !config.devtools {
        view.connect_context_menu(|_, _, _, _| true);
    }
    // Only the top-level page is restricted; iframes stay free to load. The response decision is
    // the one hook that says which frame it is for, and it precedes the commit.
    let policy_origin = origin.clone();
    view.connect_decide_policy(move |_, decision, kind| {
        let Some(response) = decision.downcast_ref::<ResponsePolicyDecision>() else {
            return false;
        };
        if kind != PolicyDecisionType::Response || !response.is_main_frame_main_resource() {
            return false;
        }
        let uri = response
            .response()
            .and_then(|r| r.uri())
            .unwrap_or_default();
        if navigation_allowed(&uri, &policy_origin, allow_redirects) {
            return false;
        }
        tracing::warn!(
            uri = %uri,
            allow_redirects,
            "blocked a web wallpaper from leaving its own pages"
        );
        decision.ignore();
        true
    });
    // Keeps the current page instead of WebKit's error page when a load is refused.
    view.connect_load_failed(|_, _, _uri, error| {
        // The URI is not logged: the entry URL carries the server's token.
        tracing::debug!(error = %error, "web wallpaper load failed");
        true
    });
    let home = entry_url.clone();
    view.connect_load_changed(move |view, event| {
        let Some(uri) = view.uri() else {
            return;
        };
        // Backstop for documents that have no response to decide on.
        if event == LoadEvent::Committed && !navigation_allowed(&uri, &origin, allow_redirects) {
            tracing::warn!(uri = %uri, "a disallowed page was committed; going back");
            view.load_uri(&home);
        } else if event == LoadEvent::Finished && uri.starts_with("https://") {
            // A remote page cannot report over IPC.
            page.presented.store(true, Ordering::Release);
            // A redirect that lands while the host has paused.
            freezer.freeze();
        }
    });
    let crashes = Rc::new(Cell::new(0u32));
    view.connect_web_process_terminated(move |view, reason| {
        use webkit2gtk::WebProcessTerminationReason as Reason;
        if reason != Reason::TerminatedByApi && crashes.get() < MAX_CRASH_RELOADS {
            crashes.set(crashes.get() + 1);
            tracing::warn!(?reason, "web process ended; reloading the wallpaper");
            // A plain reload of the crashed page comes back empty; authenticate afresh.
            view.load_uri(&entry_url);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_messages_with_the_secret_count() {
        assert_eq!(authentic_body("abc{}", "abc"), Some("{}"));
        assert_eq!(authentic_body("{}", "abc"), None);
        let shim = build_preload_shim_js_with_options(
            &hide_ipc_name(r#"{"p":{"value":"window.ipc"}}"#),
            "{}",
            1.0,
            true,
        );
        let preload = guarded_preload("abc", &shim);
        // Only the captured handler posts, and the property text is left as it was.
        assert_eq!(preload.matches("window.ipc").count(), 0);
        assert!(preload.contains(r"window\u002eipc"));
        assert_eq!(preload.matches("\"abc\"").count(), 1);
        assert!(!HOST_PRELOAD_JS.contains("abc"));
    }

    #[test]
    fn logical_extent_divides_by_the_scale() {
        assert_eq!(logical_extent(1920, 1.0), 1920);
        assert_eq!(logical_extent(2880, 1.5), 1920);
        assert_eq!(logical_extent(0, 2.0), 1);
    }

    #[test]
    fn shim_coordinates_undo_gtk_integer_scaling() {
        // 100%: unchanged.
        assert_eq!(shim_coordinate(960, 1920, 1920, 1.0), 960);
        // 150% on 2880 px: 1920 logical, GTK scale 2; the shim divides by 2 -> 960 CSS px.
        assert_eq!(shim_coordinate(1440, 2880, 1920, 2.0), 1920);
    }

    #[test]
    fn layer_monitors_match_despite_rounding() {
        let origins = [(0, 0), (1536, 0)];
        assert_eq!(closest_origin((1535, 0), &origins), Some(1));
        assert_eq!(closest_origin((0, 0), &origins), Some(0));
        assert_eq!(closest_origin((4000, 0), &origins), None);
    }

    #[test]
    fn page_reports_are_kept_out_of_the_shim_messages() {
        let page = PageState::default();
        assert!(page.record(r#"{"type":"frameHost","dpr":2}"#));
        assert!(page.record(r#"{"type":"frameHost","presented":true}"#));
        assert!(!page.record(r#"{"type":"domReady"}"#));
        assert_eq!(page.dpr_milli.load(Ordering::Acquire), 2000);
        assert!(page.presented.load(Ordering::Acquire));
    }

    #[test]
    fn redirects_reach_https_only_and_only_when_allowed() {
        let origin = "http://wa.localhost:4000/";
        for allow in [false, true] {
            assert!(navigation_allowed(
                "http://wa.localhost:4000/a/b.html",
                origin,
                allow
            ));
            assert!(navigation_allowed("about:blank", origin, allow));
            assert_eq!(
                navigation_allowed("https://example.com/", origin, allow),
                allow
            );
            for never in [
                "http://example.com/",
                "file:///etc/passwd",
                "data:text/html,x",
                "steam://run/1",
                "http://wa.localhost:40000/",
                "http://wb.localhost:4000/",
            ] {
                assert!(!navigation_allowed(never, origin, allow), "{never}");
            }
        }
    }

    #[test]
    fn parses_shim_ipc_messages() {
        let ready = parse_ipc_message(r#"{"type":"domReady","hasCrossOriginIframe":true}"#);
        assert!(matches!(
            ready[..],
            [WebIpcMessage::CrossOriginIframe, WebIpcMessage::DomReady]
        ));
        let random =
            parse_ipc_message(r#"{"type":"requestRandomFile","id":3,"propertyName":"dir"}"#);
        assert!(matches!(
            &random[..],
            [WebIpcMessage::RequestRandomFile { id: 3, property_name }] if property_name == "dir"
        ));
        assert!(parse_ipc_message("not json").is_empty());
        assert!(parse_ipc_message(r#"{"type":"other"}"#).is_empty());
    }
}

#[cfg(test)]
#[path = "live_tests.rs"]
mod live;
