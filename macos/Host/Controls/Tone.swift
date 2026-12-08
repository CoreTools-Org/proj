import SwiftUI

enum Tone: Sendable {
    case neutral
    case accent
    case success
    case warning
    case failure
    case info

    var color: Color {
        switch self {
        case .neutral: Theme.secondaryText.color
        case .accent: Theme.accent.color
        case .success: Theme.success.color
        case .warning: Theme.warning.color
        case .failure: Theme.failure.color
        case .info: Theme.info.color
        }
    }

    var fill: Color {
        switch self {
        case .neutral: Theme.chipFill.color
        default: color.opacity(Metrics.Opacity.toneFill)
        }
    }
}
