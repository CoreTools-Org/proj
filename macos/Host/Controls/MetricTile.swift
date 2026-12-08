import SwiftUI

struct MetricTile: View {
    let title: String
    let value: String
    var detail: String?

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: Metrics.Radius.tile, style: .continuous)
        VStack(alignment: .leading, spacing: Metrics.Spacing.xxs) {
            Text(title)
                .font(.ui(Metrics.Size.small, .semibold))
                .foregroundStyle(Theme.secondaryText.color)
            Text(value)
                .font(.ui(Metrics.Size.display, .semibold))
                .foregroundStyle(Theme.text.color)
                .monospacedDigit()
                .lineLimit(1)
                .minimumScaleFactor(Metrics.Size.minimumScale)
            if let detail {
                Text(detail)
                    .font(.ui(Metrics.Size.small))
                    .foregroundStyle(Theme.secondaryText.color)
                    .lineLimit(1)
            }
        }
        .frame(maxWidth: .infinity, alignment: .leading)
        .padding(Metrics.Spacing.m)
        .background(Theme.chipFill.color, in: shape)
        .overlay(shape.strokeBorder(Theme.chipStroke.color, lineWidth: Metrics.Card.borderWidth))
        .accessibilityElement(children: .combine)
    }
}

#Preview {
    HStack {
        MetricTile(title: "Files", value: "12,402", detail: "indexed")
        MetricTile(title: "Merged", value: "3")
    }
    .padding()
    .frame(width: 420)
    .background(Theme.card.color)
}
