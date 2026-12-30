pragma Singleton
import QtQuick
import QtCore
import QtWayland.Compositor
import QtWayland.Compositor.XdgShell

// One private display shared by the wallpaper instances in Plasma's QML engine.
WaylandCompositor {
    id: desktop
    socketName: {
        // The Flatpak host setup creates this directory before Plasma starts.
        const dir = StandardPaths.locate(StandardPaths.RuntimeLocation, "frame-rust-plasma",
                                         StandardPaths.LocateDirectory)
        const prefix = dir.toString() ? "frame-rust-plasma/" : ""
        return prefix + "frame-rust-plasma-" + Date.now() + Math.floor(Math.random() * 1000000)
    }
    property var clientsByTitle: []

    // Keep one pending move across all screens. A monitor switch must cancel
    // the previous screen's update so it cannot take pointer focus back.
    property WaylandQuickItem hoverView
    property WaylandSurface hoverSurface
    property point hoverPosition
    readonly property Timer hoverTimer: Timer {
        interval: 8
        onTriggered: desktop.sendHover()
    }

    function movePointer(item: WaylandQuickItem, local: point) {
        if (hoverView !== item || hoverSurface !== item.surface) {
            hoverTimer.stop()
            hoverView = item
            hoverSurface = item.surface
            hoverPosition = local
            sendHover()
        } else if (hoverPosition !== local) {
            hoverPosition = local
            if (!hoverTimer.running)
                hoverTimer.start()
        }
    }

    function sendHover() {
        if (hoverView && hoverSurface?.hasContent && hoverView.surface === hoverSurface)
            hoverView.sendMouseMoveEvent(hoverView.mapToSurface(hoverPosition))
    }

    XdgShell {
        onToplevelCreated: (toplevel, xdgSurface) => {
            desktop.clientsByTitle = desktop.clientsByTitle.concat([toplevel])
            xdgSurface.surface.surfaceDestroyed.connect(() => {
                desktop.clientsByTitle = desktop.clientsByTitle.filter(t => t && t !== toplevel)
            })
        }
    }
}
