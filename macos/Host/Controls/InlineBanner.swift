import SwiftUI

struct InlineBanner<Actions: View>: View {
    let tone: Tone
    let symbol: String
    let title: String
    var message: String?
    let actions: Actions

    init(
        tone: Tone,
        symbol: String,
        title: String,
        message: String? = nil,
        @ViewBuilder actions: () -> Actions
    ) {
        self.tone = tone
        self.symbol = symbol
        self.title = title
        self.message = message
        self.actions = actions()
    }

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: Metrics.Radius.group, style: .continuous)
        HStack(alignment: .top, spacing: Metrics.Spacing.m) {
            Image(systemName: symbol)
                .font(.ui(Metrics.Size.icon, .semibold))
                .foregroundStyle(tone.color)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: Metrics.Spacing.xxs) {
                Text(title)
                    .font(.ui(Metrics.Size.row, .semibold))
                    .foregroundStyle(Theme.text.color)
                if let message {
                    Text(message)
                        .font(.ui(Metrics.Size.caption))
                        .foregroundStyle(Theme.secondaryText.color)
                        .fixedSize(horizontal: false, vertical: true)
                        .textSelection(.enabled)
                }
            }
            Spacer(minLength: Metrics.Spacing.m)
            HStack(spacing: Metrics.Spacing.s) { actions }
        }
        .padding(Metrics.Spacing.m)
        .background(tone.fill, in: shape)
        .overlay(shape.strokeBorder(tone.color.opacity(Metrics.Opacity.toneFill), lineWidth: Metrics.Card.borderWidth))
        .accessibilityElement(children: .contain)
    }
}

extension InlineBanner where Actions == EmptyView {
    init(tone: Tone, symbol: String, title: String, message: String? = nil) {
        self.init(tone: tone, symbol: symbol, title: title, message: message) { EmptyView() }
    }
}

#Preview {
    VStack {
        InlineBanner(tone: .warning, symbol: "exclamationmark.triangle", title: "Module is disabled", message: "Enable it in System Settings.") {
            Button("Open Settings") {}.buttonStyle(.proj())
        }
        InlineBanner(tone: .failure, symbol: "xmark.octagon", title: "Could not reach proj cloud")
    }
    .padding()
    .frame(width: 520)
    .background(Theme.card.color)
}
