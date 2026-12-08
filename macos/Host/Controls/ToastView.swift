import SwiftUI

struct Toast: Identifiable, Equatable {
    let id = UUID()
    let message: String
    let tone: Tone
}

struct ToastView: View {
    let toast: Toast

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: Metrics.Radius.group, style: .continuous)
        HStack(spacing: Metrics.Spacing.s) {
            Image(systemName: symbol)
                .foregroundStyle(toast.tone.color)
                .accessibilityHidden(true)
            Text(toast.message)
                .font(.ui(Metrics.Size.row, .medium))
                .foregroundStyle(Theme.text.color)
                .lineLimit(3)
        }
        .padding(.horizontal, Metrics.Spacing.l)
        .padding(.vertical, Metrics.Spacing.m)
        .frame(maxWidth: Metrics.Toast.maxWidth)
        .background(Theme.card.color, in: shape)
        .overlay(shape.strokeBorder(Theme.divider.color, lineWidth: Metrics.Card.borderWidth))
        .accessibilityElement(children: .combine)
    }

    private var symbol: String {
        switch toast.tone {
        case .failure: "xmark.octagon.fill"
        case .warning: "exclamationmark.triangle.fill"
        case .success: "checkmark.circle.fill"
        default: "info.circle.fill"
        }
    }
}
