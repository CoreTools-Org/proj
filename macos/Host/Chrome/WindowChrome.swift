import AppKit
import SwiftUI

// hidden title bar with full-size content; the system window controls stay and float over the sidebar
struct WindowConfigurator: NSViewRepresentable {
    func makeNSView(context: Context) -> ConfiguratorView {
        ConfiguratorView()
    }

    func updateNSView(_ nsView: ConfiguratorView, context: Context) {}

    final class ConfiguratorView: NSView {
        override func hitTest(_ point: NSPoint) -> NSView? { nil }

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            guard let window else { return }
            window.styleMask.insert(.fullSizeContentView)
            window.titlebarAppearsTransparent = true
            window.titleVisibility = .hidden
            window.isMovableByWindowBackground = true
            window.backgroundColor = Theme.windowBackground.dynamicNS
            window.collectionBehavior.insert(.fullScreenPrimary)
        }
    }
}

struct SidebarResizeHandle: NSViewRepresentable {
    var width: CGFloat
    var onWidth: (CGFloat) -> Void

    func makeNSView(context: Context) -> HandleView {
        let view = HandleView()
        view.onWidth = onWidth
        view.currentWidth = { width }
        return view
    }

    func updateNSView(_ view: HandleView, context: Context) {
        view.onWidth = onWidth
        view.currentWidth = { width }
    }

    final class HandleView: NSView {
        var onWidth: (CGFloat) -> Void = { _ in }
        var currentWidth: () -> CGFloat = { Metrics.Sidebar.defaultWidth }
        private var startWidth: CGFloat?
        private var startX: CGFloat?

        override var mouseDownCanMoveWindow: Bool { false }

        override func hitTest(_ point: NSPoint) -> NSView? {
            let local = convert(point, from: superview)
            return bounds.insetBy(dx: -Metrics.Sidebar.resizeHitSlop, dy: 0).contains(local) ? self : nil
        }

        override func resetCursorRects() {
            addCursorRect(bounds.insetBy(dx: -Metrics.Sidebar.resizeHitSlop, dy: 0), cursor: .resizeLeftRight)
        }

        override func mouseDown(with event: NSEvent) {
            startWidth = currentWidth()
            startX = event.locationInWindow.x
        }

        override func mouseDragged(with event: NSEvent) {
            guard let startWidth, let startX else { return }
            onWidth(Metrics.Sidebar.clamped(startWidth + event.locationInWindow.x - startX))
        }

        override func mouseUp(with event: NSEvent) {
            startWidth = nil
            startX = nil
        }
    }
}

enum Preferences {
    static let sidebarWidthKey = "proj.sidebarWidth"
    static let lastUpdateCheckKey = "proj.lastUpdateCheck"
}
