import SwiftUI

struct LinearGauge: View {
    let value: Double
    var tone: Tone = .accent

    var body: some View {
        GeometryReader { proxy in
            let clamped = min(max(value, 0), 1)
            ZStack(alignment: .leading) {
                Capsule().fill(Theme.track.color)
                Capsule()
                    .fill(tone.color)
                    .frame(width: max(proxy.size.width * clamped, clamped > 0 ? Metrics.Control.progressHeight : 0))
            }
        }
        .frame(height: Metrics.Control.progressHeight)
        .animation(Metrics.motion, value: value)
        .accessibilityElement(children: .ignore)
        .accessibilityValue(Text(min(max(value, 0), 1), format: .percent.precision(.fractionLength(0))))
    }
}

struct LabeledGauge: View {
    let title: String
    let detail: String
    let value: Double
    var tone: Tone = .accent

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Spacing.xs + Metrics.Spacing.xxs) {
            HStack {
                Text(title)
                    .font(.ui(Metrics.Size.row, .medium))
                    .foregroundStyle(Theme.text.color)
                Spacer(minLength: Metrics.Spacing.m)
                Text(detail)
                    .font(.ui(Metrics.Size.caption))
                    .foregroundStyle(Theme.secondaryText.color)
                    .monospacedDigit()
            }
            LinearGauge(value: value, tone: tone)
        }
        .accessibilityElement(children: .combine)
    }
}

#Preview {
    VStack {
        LabeledGauge(title: "Storage", detail: "3.2 GB of 10 GB", value: 0.32)
        LabeledGauge(title: "Build cache", detail: "9.5 GB of 10 GB", value: 0.95, tone: .warning)
    }
    .padding()
    .frame(width: 360)
    .background(Theme.card.color)
}
