import SwiftUI

struct EmptyState<Actions: View>: View {
    enum Glyph {
        case mark
        case symbol(String)
    }

    let glyph: Glyph
    let title: String
    let message: String
    let actions: Actions

    init(
        glyph: Glyph = .mark,
        title: String,
        message: String,
        @ViewBuilder actions: () -> Actions
    ) {
        self.glyph = glyph
        self.title = title
        self.message = message
        self.actions = actions()
    }

    var body: some View {
        VStack(spacing: Metrics.Spacing.m) {
            switch glyph {
            case .mark:
                ProjMark()
                    .frame(width: Metrics.Size.emptyIcon, height: Metrics.Size.emptyIcon)
            case .symbol(let name):
                Image(systemName: name)
                    .font(.ui(Metrics.Size.emptyIcon, .light))
                    .foregroundStyle(Theme.secondaryText.color)
                    .accessibilityHidden(true)
            }
            VStack(spacing: Metrics.Spacing.xs) {
                Text(title)
                    .font(.ui(Metrics.Size.title, .semibold))
                    .foregroundStyle(Theme.text.color)
                Text(message)
                    .font(.ui(Metrics.Size.body))
                    .foregroundStyle(Theme.secondaryText.color)
                    .multilineTextAlignment(.center)
                    .fixedSize(horizontal: false, vertical: true)
            }
            HStack(spacing: Metrics.Spacing.s) { actions }
                .padding(.top, Metrics.Spacing.xs)
        }
        .frame(maxWidth: Metrics.Sheet.width)
        .padding(Metrics.Spacing.xl)
        .frame(maxWidth: .infinity, maxHeight: .infinity)
    }
}

extension EmptyState where Actions == EmptyView {
    init(glyph: Glyph = .mark, title: String, message: String) {
        self.init(glyph: glyph, title: title, message: message) { EmptyView() }
    }
}

#Preview {
    EmptyState(title: "Nothing is syncing", message: "Host a folder or join a host to start.") {
        Button("Host a folder") {}.buttonStyle(.proj(.primary))
        Button("Join") {}.buttonStyle(.proj())
    }
    .frame(width: 560, height: 360)
    .background(Theme.card.color)
}
