import AppKit
import SwiftUI

private struct MenuBarGlyphView: View {
    let active: Bool

    var body: some View {
        ZStack(alignment: .topTrailing) {
            ProjMark(fill: .black, line: .black)
            if active {
                Circle()
                    .fill(.black)
                    .frame(
                        width: Metrics.MenuBar.glyphSize * Metrics.MenuBar.badgeFraction,
                        height: Metrics.MenuBar.glyphSize * Metrics.MenuBar.badgeFraction
                    )
            }
        }
        .frame(width: Metrics.MenuBar.glyphSize, height: Metrics.MenuBar.glyphSize)
    }
}

// the menu bar wants a template image, so the mark is rendered once in black
@MainActor
enum MenuBarGlyph {
    static let idle = render(active: false)
    static let active = render(active: true)

    private static func render(active: Bool) -> NSImage {
        let renderer = ImageRenderer(content: MenuBarGlyphView(active: active))
        renderer.scale = Metrics.MenuBar.glyphScale
        let image = renderer.nsImage ?? NSImage()
        image.isTemplate = true
        return image
    }
}

struct MenuBarLabel: View {
    @Environment(ProjStore.self) private var store

    var body: some View {
        Image(nsImage: store.isSyncing ? MenuBarGlyph.active : MenuBarGlyph.idle)
            .accessibilityLabel(store.isSyncing ? "proj, syncing" : "proj")
    }
}
