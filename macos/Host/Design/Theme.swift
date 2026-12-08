import SwiftUI

enum Theme {
    static let windowBackground = ThemeColor(light: 0xE3E3E8, dark: 0x1A1A1E)
    static let card = ThemeColor(light: 0xF8F8FA, dark: 0x111113)
    static let text = ThemeColor(light: 0x1C1C20, dark: 0xECECF0)
    static let secondaryText = ThemeColor(blackAlpha: Metrics.Opacity.secondaryLight, whiteAlpha: Metrics.Opacity.secondaryDark)
    static let tertiaryText = ThemeColor(blackAlpha: Metrics.Opacity.tertiaryLight, whiteAlpha: Metrics.Opacity.tertiaryDark)

    static let hover = ThemeColor(blackAlpha: Metrics.Opacity.hover, whiteAlpha: Metrics.Opacity.hover)
    static let selected = ThemeColor(blackAlpha: Metrics.Opacity.selected, whiteAlpha: Metrics.Opacity.selected)
    static let divider = ThemeColor(blackAlpha: Metrics.Opacity.divider, whiteAlpha: Metrics.Opacity.divider)
    static let subtleDivider = ThemeColor(blackAlpha: Metrics.Opacity.subtleDivider, whiteAlpha: Metrics.Opacity.subtleDivider)
    static let cardBorder = ThemeColor(blackAlpha: Metrics.Opacity.border, whiteAlpha: Metrics.Opacity.border)
    static let chipFill = ThemeColor(blackAlpha: Metrics.Opacity.chipFill, whiteAlpha: Metrics.Opacity.chipFillDark)
    static let chipStroke = ThemeColor(blackAlpha: Metrics.Opacity.divider, whiteAlpha: Metrics.Opacity.divider)
    static let track = ThemeColor(blackAlpha: Metrics.Opacity.selected, whiteAlpha: Metrics.Opacity.selected)

    static let accent = ThemeColor(light: 0xF2581A, dark: 0xFF6B2C)
    static let onAccent = ThemeColor(light: 0xFFFFFF, dark: 0x1A0A02)
    static let success = ThemeColor(light: 0x1A7F37, dark: 0x8CD973)
    static let warning = ThemeColor(light: 0x9A6700, dark: 0xE3B341)
    static let failure = ThemeColor(light: 0xCF222E, dark: 0xF26B78)
    static let info = ThemeColor(light: 0x0969DA, dark: 0x61AFEF)
}

extension Font {
    static func ui(_ size: CGFloat, _ weight: Font.Weight = .regular) -> Font {
        .system(size: size, weight: weight)
    }

    static func mono(_ size: CGFloat, _ weight: Font.Weight = .regular) -> Font {
        .system(size: size, weight: weight, design: .monospaced)
    }
}
