import AppKit
import SwiftUI

struct ThemeColor: Sendable {
    struct Shade: Sendable {
        let hex: UInt32
        let alpha: Double

        var nsColor: NSColor {
            NSColor(
                srgbRed: CGFloat((hex >> 16) & 0xFF) / 255,
                green: CGFloat((hex >> 8) & 0xFF) / 255,
                blue: CGFloat(hex & 0xFF) / 255,
                alpha: alpha
            )
        }
    }

    let light: Shade
    let dark: Shade

    init(light: UInt32, dark: UInt32) {
        self.light = Shade(hex: light, alpha: 1)
        self.dark = Shade(hex: dark, alpha: 1)
    }

    // black over light surfaces, white over dark ones
    init(blackAlpha: Double, whiteAlpha: Double) {
        light = Shade(hex: 0x000000, alpha: blackAlpha)
        dark = Shade(hex: 0xFFFFFF, alpha: whiteAlpha)
    }

    var dynamicNS: NSColor {
        let light = self.light
        let dark = self.dark
        return NSColor(name: nil) { appearance in
            let isDark = appearance.bestMatch(from: [.darkAqua, .aqua]) == .darkAqua
            return (isDark ? dark : light).nsColor
        }
    }

    var color: Color {
        Color(nsColor: dynamicNS)
    }
}
