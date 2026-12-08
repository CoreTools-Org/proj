import SwiftUI

struct StatusPill: View {
    let text: String
    var tone: Tone = .neutral
    var symbol: String?

    var body: some View {
        HStack(spacing: Metrics.Spacing.xs) {
            if let symbol {
                Image(systemName: symbol)
                    .font(.ui(Metrics.Size.small, .semibold))
            } else {
                Circle()
                    .fill(tone.color)
                    .frame(width: Metrics.Control.dot, height: Metrics.Control.dot)
            }
            Text(text)
                .font(.ui(Metrics.Size.small, .medium))
        }
        .foregroundStyle(tone.color)
        .padding(.horizontal, Metrics.Control.pillHorizontal)
        .padding(.vertical, Metrics.Control.pillVertical)
        .background(tone.fill, in: Capsule())
        .accessibilityElement(children: .ignore)
        .accessibilityLabel(text)
    }
}

#Preview {
    HStack {
        StatusPill(text: "Live", tone: .success)
        StatusPill(text: "Waiting", tone: .warning)
        StatusPill(text: "Failed", tone: .failure, symbol: "exclamationmark.triangle")
        StatusPill(text: "Host")
    }
    .padding()
    .background(Theme.card.color)
}
