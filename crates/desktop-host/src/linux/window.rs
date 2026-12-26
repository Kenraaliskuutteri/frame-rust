//! Wayland wallpaper window: one xdg toplevel or layer surface per monitor.
//!
//! The GNOME Shell extension adopts the toplevel by app id and title (see
//! [`WALLPAPER_APP_ID`] and [`wallpaper_title`]), so the client never requests fullscreen.
//! Sizing follows `wp_fractional_scale_v1`: the swapchain is
//! `round(logical * preferred_scale / 120)` pixels and `wp_viewport` maps it onto the logical
//! size. Without those protocols the monitor scale found at creation is used instead.
//!
//! The surface is committed exactly once here (the empty commit the shell role requires before the
//! first configure). Afterwards only the renderer's presents commit it: an extra
//! `wl_surface.commit()` on a Vulkan-owned surface trips Mesa's explicit-sync protocol check.

use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawDisplayHandle,
    RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle, WindowHandle,
};
use smithay_client_toolkit::compositor::CompositorHandler;
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::wlr_layer::LayerSurface;
use smithay_client_toolkit::shell::xdg::window::{
    Window, WindowConfigure, WindowDecorations, WindowHandler,
};
use smithay_client_toolkit::{delegate_compositor, delegate_xdg_shell, delegate_xdg_window};
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::protocol::{wl_output, wl_shm::WlShm};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_manager_v1::WpFractionalScaleManagerV1;
use wayland_protocols::wp::fractional_scale::v1::client::wp_fractional_scale_v1::{
    self, WpFractionalScaleV1,
};
use wayland_protocols::wp::viewporter::client::wp_viewport::WpViewport;
use wayland_protocols::wp::viewporter::client::wp_viewporter::WpViewporter;

use super::backend::BackendKind;
use super::layer_shell;
use super::monitor::buffer_size;
use super::wayland::WaylandState;
use crate::{
    DesktopEmbedTarget, DesktopHostError, EmbeddedWindowInspection, MonitorInfo, PixelRect, Result,
    SurfaceCompositionHint,
};

/// Wayland `app_id` every wallpaper toplevel carries; the shell extension matches on it.
pub(crate) const WALLPAPER_APP_ID: &str = "io.github.frame_rust.Wallpaper";

/// Prefix of every wallpaper window title; the connector name follows the `@`.
const TITLE_PREFIX: &str = "frame-rust-wallpaper@";

/// Scale denominator of `wp_fractional_scale_v1`.
const SCALE_UNIT: u32 = 120;

/// Returns the window title for the monitor with the given connector name.
#[must_use]
pub(crate) fn wallpaper_title(connector: &str) -> String {
    format!("{TITLE_PREFIX}{connector}")
}

/// Extracts the connector name from a wallpaper window title, or `None` for other titles
/// (including a title with an empty connector).
#[must_use]
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "used by the desktop host topology handling")
)]
pub(crate) fn connector_from_title(title: &str) -> Option<&str> {
    title
        .strip_prefix(TITLE_PREFIX)
        .filter(|connector| !connector.is_empty())
}

/// Rounds a 1/120 scale to a whole-number scale (the closest multiple of 120, at least 120).
fn integer_scale_120(scale_120: u32) -> u32 {
    ((scale_120 + SCALE_UNIT / 2) / SCALE_UNIT).max(1) * SCALE_UNIT
}

/// Returns the scale to use before the compositor reports one: the monitor's, rounded to a whole
/// number when no viewport can map a fractional buffer back to logical size.
fn fallback_scale_120(dpi: u32, has_viewport: bool) -> u32 {
    let scale = (dpi * SCALE_UNIT + 48) / 96;
    if has_viewport {
        scale
    } else {
        integer_scale_120(scale)
    }
}

/// Picks the scale used to size the swapchain: the compositor's preferred fractional scale
/// when a viewport can map the result back to logical size, otherwise the creation-time scale.
fn effective_scale_120(preferred: Option<u32>, has_viewport: bool, fallback: u32) -> u32 {
    if has_viewport {
        preferred.unwrap_or(fallback)
    } else {
        fallback
    }
}

/// Converts a physical size to logical units at `scale_120`, each axis at least 1.
fn logical_from_physical(physical: (u32, u32), scale_120: u32) -> (u32, u32) {
    let unscale = |v: u32| {
        let scale = u64::from(scale_120.max(1));
        let logical = (u64::from(v) * u64::from(SCALE_UNIT) + scale / 2) / scale;
        u32::try_from(logical).unwrap_or(u32::MAX).max(1)
    };
    (unscale(physical.0), unscale(physical.1))
}

/// State the event handlers update and the window reads.
#[derive(Debug, Default)]
struct SharedInner {
    /// Logical size of the last acked configure with a concrete size.
    configured: Option<(u32, u32)>,
    /// Set once the first configure has been acked; the renderer may present only after this.
    acked_configure: bool,
    /// Latest `wp_fractional_scale_v1.preferred_scale`.
    preferred_scale: Option<u32>,
    /// Set when the compositor asked the surface to close.
    close_requested: bool,
    pointer_enabled: bool,
    /// Viewport that maps the physical-size buffer onto the logical size.
    viewport: Option<WpViewport>,
    /// Scale used until the compositor reports a preferred one.
    fallback_scale_120: u32,
    /// Physical monitor size at creation, the basis of the logical size until a configure.
    monitor_physical: (u32, u32),
}

impl SharedInner {
    /// Returns the scale in 1/120 units the swapchain is sized with.
    fn scale_120(&self) -> u32 {
        effective_scale_120(
            self.preferred_scale,
            self.viewport.is_some(),
            self.fallback_scale_120,
        )
    }

    /// Returns the last configured logical size, else the monitor size at the current scale.
    fn logical_size(&self) -> (u32, u32) {
        let fallback = logical_from_physical(self.monitor_physical, self.scale_120());
        match self.configured {
            Some((width, height)) => (
                if width == 0 { fallback.0 } else { width },
                if height == 0 { fallback.1 } else { height },
            ),
            None => fallback,
        }
    }

    /// Points the viewport destination at the logical size; applied by the next present.
    fn update_viewport(&self) {
        if let Some(viewport) = &self.viewport {
            let (width, height) = self.logical_size();
            viewport.set_destination(width as i32, height as i32);
        }
    }
}

/// Window state shared between the event handlers (inside [`WaylandState`]) and the window.
#[derive(Debug, Default)]
pub(crate) struct WindowShared {
    inner: Mutex<SharedInner>,
}

impl WindowShared {
    pub(crate) fn request_close(&self) {
        self.lock().close_requested = true;
    }

    pub(crate) fn configure_layer(&self, size: (u32, u32)) {
        let mut inner = self.lock();
        inner.acked_configure = true;
        inner.configured = Some(size);
        inner.update_viewport();
    }

    pub(crate) fn pointer_enabled(&self) -> bool {
        self.lock().pointer_enabled
    }

    fn lock(&self) -> MutexGuard<'_, SharedInner> {
        // A poisoned lock only means a handler panicked mid-update; the data is plain values.
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Debug)]
enum WindowRole {
    Xdg(Window),
    Layer(LayerSurface),
}

impl WindowRole {
    fn wl_surface(&self) -> &WlSurface {
        match self {
            Self::Xdg(window) => window.wl_surface(),
            Self::Layer(layer) => layer.wl_surface(),
        }
    }

    fn commit(&self) {
        match self {
            Self::Xdg(window) => window.commit(),
            Self::Layer(layer) => layer.commit(),
        }
    }
}

/// Per-monitor wallpaper window backed by a Wayland surface.
///
/// Created by the desktop host, which owns the Wayland event queue. Drop destroys the
/// shell role and surface; any `wgpu::Surface` made from this window must be dropped first.
#[derive(Debug)]
pub struct WallpaperWindow {
    window: WindowRole,
    connection: Connection,
    plasma_shm: Option<WlShm>,
    shm: Option<WlShm>,
    shared: Arc<WindowShared>,
    fractional_scale: Option<WpFractionalScaleV1>,
    monitor: MonitorInfo,
}

impl WallpaperWindow {
    /// Creates the shell role for `monitor` and performs the single initial commit.
    ///
    /// The window stays unmapped until the renderer presents its first frame.
    pub(crate) fn create(
        state: &mut WaylandState,
        qh: &QueueHandle<WaylandState>,
        connection: &Connection,
        monitor: MonitorInfo,
        kind: BackendKind,
    ) -> Result<Self> {
        let shared = Arc::new(WindowShared::default());
        let surface = state.compositor_state.create_surface(qh).into();
        let window = match kind {
            BackendKind::GnomeShell | BackendKind::Plasma => {
                let shell = state.xdg_shell.as_ref().ok_or_else(|| {
                    DesktopHostError::Wayland("compositor lacks xdg_wm_base".to_owned())
                })?;
                let window = shell.create_window(surface, WindowDecorations::None, qh);
                window.set_title(wallpaper_title(&monitor.device_name));
                window.set_app_id(WALLPAPER_APP_ID);
                WindowRole::Xdg(window)
            }
            BackendKind::WlrLayerShell => {
                WindowRole::Layer(layer_shell::create_surface(state, qh, surface, &monitor)?)
            }
        };
        let surface = window.wl_surface();
        state.register_window(surface.id(), &shared);

        let viewport = state
            .viewporter
            .as_ref()
            .map(|viewporter| viewporter.get_viewport(surface, qh, ()));
        let fractional_scale = state
            .fractional_scale_manager
            .as_ref()
            .map(|manager| manager.get_fractional_scale(surface, qh, Arc::clone(&shared)));

        let fallback_scale_120 = fallback_scale_120(monitor.dpi_x, viewport.is_some());
        if viewport.is_none() {
            tracing::warn!(
                "wp_viewporter is unavailable; wallpaper buffers use a whole-number scale"
            );
            surface.set_buffer_scale((fallback_scale_120 / SCALE_UNIT) as i32);
        }
        {
            let mut inner = shared.lock();
            inner.viewport = viewport;
            inner.fallback_scale_120 = fallback_scale_120;
            inner.monitor_physical = (monitor.bounds.width(), monitor.bounds.height());
            inner.update_viewport();
        }

        // Both shell roles require one empty commit before the first configure (design D8).
        window.commit();

        Ok(Self {
            window,
            connection: connection.clone(),
            plasma_shm: if kind == BackendKind::Plasma && !state.gpu_buffers {
                state.shm.as_ref().map(|shm| shm.wl_shm().clone())
            } else {
                None
            },
            shm: state.shm.as_ref().map(|shm| shm.wl_shm().clone()),
            shared,
            fractional_scale,
            monitor,
        })
    }

    /// Always returns `Err(Unsupported("wallpaper window"))`: on Linux the desktop host creates
    /// windows itself.
    pub fn create_embedded(
        monitor: MonitorInfo,
        target: &DesktopEmbedTarget,
        composition_hint: SurfaceCompositionHint,
    ) -> Result<Self> {
        Self::create_embedded_with_visibility(monitor, target, composition_hint, true)
    }

    /// Always returns `Err(Unsupported("wallpaper window"))`: on Linux the desktop host creates
    /// windows itself.
    pub fn create_embedded_with_visibility(
        monitor: MonitorInfo,
        target: &DesktopEmbedTarget,
        composition_hint: SurfaceCompositionHint,
        visible: bool,
    ) -> Result<Self> {
        let _ = (monitor, target, composition_hint, visible);
        Err(DesktopHostError::Unsupported("wallpaper window"))
    }

    /// Returns `0`: Wayland windows have no integer handle.
    #[must_use]
    pub fn hwnd_isize(&self) -> isize {
        0
    }

    /// Returns the monitor metadata associated with this window.
    ///
    /// The bounds size is the window's physical size as of the last [`Self::sync`].
    #[must_use]
    pub const fn monitor(&self) -> &MonitorInfo {
        &self.monitor
    }

    /// The nested Plasma compositor's target when it cannot import GPU buffers.
    /// The renderer must stop presenting before this window is dropped.
    #[must_use]
    pub fn plasma_shm_target(&self) -> Option<(WlSurface, WlShm)> {
        Some((self.window.wl_surface().clone(), self.plasma_shm.clone()?))
    }

    /// The surface and `wl_shm` for a picture shown from shared memory instead of by a GPU
    /// renderer. The caller becomes the only one to commit the surface.
    #[must_use]
    pub fn shm_target(&self) -> Option<(WlSurface, WlShm)> {
        Some((self.window.wl_surface().clone(), self.shm.clone()?))
    }

    pub(crate) fn enable_pointer_input(&self) {
        if matches!(self.window, WindowRole::Layer(_)) {
            // The next renderer present applies this pending state. Committing a
            // Vulkan-owned surface here would violate its explicit-sync state.
            self.window.wl_surface().set_input_region(None);
            self.shared.lock().pointer_enabled = true;
        }
    }

    #[cfg(test)]
    pub(crate) fn test_surface(&self) -> &WlSurface {
        self.window.wl_surface()
    }

    pub(crate) fn pointer_surface_id(&self) -> Option<u32> {
        self.shared
            .pointer_enabled()
            .then(|| self.window.wl_surface().id().protocol_id())
    }

    /// Returns the window's bounds in its own physical pixel space (origin at 0,0).
    #[must_use]
    pub fn local_rect(&self) -> PixelRect {
        let (width, height) = self.physical_size();
        PixelRect::new(0, 0, width as i32, height as i32)
    }

    /// Always returns `Err(Unsupported("GDI fill"))`: GDI is Windows-only.
    pub fn fill_solid_gdi(&self, r: u8, g: u8, b: u8) -> Result<()> {
        let _ = (r, g, b);
        Err(DesktopHostError::Unsupported("GDI fill"))
    }

    /// Reports the window's own view of its state; Wayland exposes no parent or Z-order.
    #[must_use]
    pub fn inspect_live_state(&self) -> EmbeddedWindowInspection {
        EmbeddedWindowInspection {
            hwnd: self.hwnd_isize(),
            parent: None,
            prev_in_z_order: None,
            screen_rect: Some(self.local_rect()),
        }
    }

    /// Returns the scale in 1/120 units the swapchain is sized with.
    #[must_use]
    pub(crate) fn scale_120(&self) -> u32 {
        self.shared.lock().scale_120()
    }

    /// Returns the logical size: the last acked configure, else the monitor size at the
    /// current scale.
    #[must_use]
    pub(crate) fn logical_size(&self) -> (u32, u32) {
        self.shared.lock().logical_size()
    }

    /// Returns the swapchain size: `round(logical * scale / 120)`, at least 1 per axis.
    #[must_use]
    pub(crate) fn physical_size(&self) -> (u32, u32) {
        let (width, height) = self.logical_size();
        buffer_size(width, height, self.scale_120())
    }

    /// Replaces the monitor description after a topology change, keeping the surface.
    ///
    /// The creation-time fallbacks (monitor size and scale) follow the new description; the
    /// compositor's own configure and preferred scale still take precedence once they arrive.
    pub(crate) fn update_monitor(&mut self, monitor: MonitorInfo) {
        let mut inner = self.shared.lock();
        inner.fallback_scale_120 = fallback_scale_120(monitor.dpi_x, inner.viewport.is_some());
        inner.monitor_physical = (monitor.bounds.width(), monitor.bounds.height());
        if inner.viewport.is_none() {
            self.window
                .wl_surface()
                .set_buffer_scale((inner.fallback_scale_120 / SCALE_UNIT) as i32);
        }
        inner.update_viewport();
        drop(inner);
        self.monitor = monitor;
    }

    /// Refreshes [`Self::monitor`] (bounds size and DPI) from the latest configure and scale.
    pub(crate) fn sync(&mut self) {
        let (width, height) = self.physical_size();
        let scale_120 = self.scale_120();
        let bounds = PixelRect::new(
            self.monitor.bounds.left,
            self.monitor.bounds.top,
            self.monitor.bounds.left + width as i32,
            self.monitor.bounds.top + height as i32,
        );
        self.monitor.bounds = bounds;
        self.monitor.work_area = bounds;
        let dpi = (crate::DEFAULT_DPI * scale_120 + SCALE_UNIT / 2) / SCALE_UNIT;
        self.monitor.dpi_x = dpi;
        self.monitor.dpi_y = dpi;
    }

    /// Returns `true` once the first configure has been acked, so the first frame may be presented.
    ///
    /// A configure without a concrete size (a compositor that leaves sizing to the client) also
    /// counts; [`Self::logical_size`] then keeps the monitor size.
    #[must_use]
    pub(crate) fn is_configured(&self) -> bool {
        self.shared.lock().acked_configure
    }

    /// Returns `true` once the compositor has asked the surface to close.
    #[must_use]
    pub(crate) fn close_requested(&self) -> bool {
        self.shared.lock().close_requested
    }
}

impl Drop for WallpaperWindow {
    /// Destroys the scale and viewport objects before the shell role and its surface go away.
    fn drop(&mut self) {
        if let Some(fractional_scale) = self.fractional_scale.take() {
            fractional_scale.destroy();
        }
        if let Some(viewport) = self.shared.lock().viewport.take() {
            viewport.destroy();
        }
    }
}

impl HasWindowHandle for WallpaperWindow {
    fn window_handle(&self) -> std::result::Result<WindowHandle<'_>, HandleError> {
        let surface = NonNull::new(self.window.wl_surface().id().as_ptr().cast::<c_void>())
            .ok_or(HandleError::Unavailable)?;
        let raw = RawWindowHandle::Wayland(WaylandWindowHandle::new(surface));
        // SAFETY: `surface` points at the `wl_surface` owned by `self.window`, which lives as
        // long as `self`, and the returned handle borrows `self`.
        Ok(unsafe { WindowHandle::borrow_raw(raw) })
    }
}

impl HasDisplayHandle for WallpaperWindow {
    fn display_handle(&self) -> std::result::Result<DisplayHandle<'_>, HandleError> {
        let display = NonNull::new(self.connection.backend().display_ptr().cast::<c_void>())
            .ok_or(HandleError::Unavailable)?;
        let raw = RawDisplayHandle::Wayland(WaylandDisplayHandle::new(display));
        // SAFETY: `display` is the `wl_display` of `self.connection`, which `self` keeps alive,
        // and the returned handle borrows `self`.
        Ok(unsafe { DisplayHandle::borrow_raw(raw) })
    }
}

impl WindowHandler for WaylandState {
    fn request_close(&mut self, _conn: &Connection, _qh: &QueueHandle<Self>, window: &Window) {
        if let Some(shared) = self.window_shared(&window.wl_surface().id()) {
            shared.lock().close_requested = true;
        }
    }

    /// Records the logical size (sctk has already acked the configure) and points the viewport
    /// destination at it. The surface is not committed: the renderer's next present applies it.
    fn configure(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        window: &Window,
        configure: WindowConfigure,
        _serial: u32,
    ) {
        let Some(shared) = self.window_shared(&window.wl_surface().id()) else {
            return;
        };
        let mut inner = shared.lock();
        inner.acked_configure = true;
        let (width, height) = configure.new_size;
        if let (Some(width), Some(height)) = (width, height) {
            inner.configured = Some((width.get(), height.get()));
        }
        inner.update_viewport();
    }
}

impl CompositorHandler for WaylandState {
    fn scale_factor_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &WlSurface,
        _new_factor: i32,
    ) {
    }

    fn transform_changed(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &WlSurface,
        _new_transform: wl_output::Transform,
    ) {
    }

    fn frame(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &WlSurface,
        _time: u32,
    ) {
    }

    fn surface_enter(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
        _surface: &WlSurface,
        _output: &wl_output::WlOutput,
    ) {
    }
}

impl Dispatch<WpFractionalScaleV1, Arc<WindowShared>> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &WpFractionalScaleV1,
        event: wp_fractional_scale_v1::Event,
        shared: &Arc<WindowShared>,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wp_fractional_scale_v1::Event::PreferredScale { scale } = event {
            let mut inner = shared.lock();
            inner.preferred_scale = Some(scale);
            inner.update_viewport();
        }
    }
}

impl Dispatch<WpFractionalScaleManagerV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &WpFractionalScaleManagerV1,
        _event: <WpFractionalScaleManagerV1 as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpViewporter, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &WpViewporter,
        _event: <WpViewporter as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WpViewport, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &WpViewport,
        _event: <WpViewport as Proxy>::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

delegate_compositor!(WaylandState);
delegate_xdg_shell!(WaylandState);
delegate_xdg_window!(WaylandState);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_carries_the_connector_name() {
        assert_eq!(wallpaper_title("DP-1"), "frame-rust-wallpaper@DP-1");
    }

    #[test]
    fn connector_is_parsed_back_from_the_title() {
        assert_eq!(
            connector_from_title("frame-rust-wallpaper@HDMI-A-1"),
            Some("HDMI-A-1")
        );
        assert_eq!(connector_from_title("other"), None);
        assert_eq!(connector_from_title("frame-rust-wallpaper@"), None);
    }

    #[test]
    fn logical_size_inverts_the_scale() {
        assert_eq!(logical_from_physical((1920, 1080), 120), (1920, 1080));
        assert_eq!(logical_from_physical((1920, 1080), 180), (1280, 720));
        assert_eq!(logical_from_physical((1920, 1080), 240), (960, 540));
        assert_eq!(logical_from_physical((0, 0), 240), (1, 1));
    }

    #[test]
    fn preferred_scale_wins_only_with_a_viewport() {
        assert_eq!(effective_scale_120(Some(240), true, 180), 240);
        assert_eq!(effective_scale_120(None, true, 180), 180);
        assert_eq!(effective_scale_120(Some(240), false, 120), 120);
    }

    #[test]
    fn integer_fallback_rounds_to_whole_scales() {
        assert_eq!(integer_scale_120(120), 120);
        assert_eq!(integer_scale_120(180), 240);
        assert_eq!(integer_scale_120(100), 120);
        assert_eq!(integer_scale_120(250), 240);
    }

    #[test]
    fn layer_configure_uses_compositor_size_and_monitor_fallback_per_axis() {
        let shared = WindowShared::default();
        {
            let mut inner = shared.lock();
            inner.monitor_physical = (1920, 1080);
            inner.fallback_scale_120 = 240;
        }
        assert!(!shared.lock().acked_configure);
        shared.configure_layer((800, 600));
        assert!(shared.lock().acked_configure);
        assert_eq!(shared.lock().logical_size(), (800, 600));
        shared.configure_layer((0, 400));
        assert_eq!(shared.lock().logical_size(), (960, 400));
        shared.configure_layer((700, 0));
        assert_eq!(shared.lock().logical_size(), (700, 540));
        shared.configure_layer((0, 0));
        assert_eq!(shared.lock().logical_size(), (960, 540));
        shared.lock().monitor_physical = (2560, 1440);
        assert_eq!(shared.lock().logical_size(), (1280, 720));
        shared.request_close();
        assert!(shared.lock().close_requested);
    }

    /// Manual check against a live compositor, no extension needed (the window is then an
    /// ordinary unmapped toplevel): `WAYLAND_DISPLAY=<socket> cargo test -p frame-desktop-host
    /// window_configures_against_live_compositor -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs a running Wayland compositor (WAYLAND_DISPLAY)"]
    fn window_configures_against_live_compositor() {
        use crate::linux::monitor::monitors_from_state;
        use crate::linux::wayland::connect;

        let (conn, mut queue, mut state) = connect().expect("connect");
        let monitor = monitors_from_state(&state).remove(0);
        println!("monitor: {monitor:?}");
        println!("layer shell advertised: {}", state.has_layer_shell());
        let qh = queue.handle();
        let mut window =
            WallpaperWindow::create(&mut state, &qh, &conn, monitor, BackendKind::GnomeShell)
                .expect("create");
        for _ in 0..5 {
            queue.roundtrip(&mut state).expect("roundtrip");
        }
        window.sync();
        println!("logical {:?}", window.logical_size());
        println!("scale_120 {}", window.scale_120());
        println!("physical {:?}", window.physical_size());
        println!("monitor after sync: {:?}", window.monitor());
        assert!(!window.close_requested());
        assert!(window.window_handle().is_ok());
        assert!(window.display_handle().is_ok());
        assert!(window.is_configured(), "no configure arrived");
    }
}
