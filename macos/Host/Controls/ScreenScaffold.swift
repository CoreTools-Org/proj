import SwiftUI

private struct ScreenLeadingInsetKey: EnvironmentKey {
    static let defaultValue: CGFloat = 0
}

extension EnvironmentValues {
    // room for the window controls when the sidebar is hidden and the card reaches the window edge
    var screenLeadingInset: CGFloat {
        get { self[ScreenLeadingInsetKey.self] }
        set { self[ScreenLeadingInsetKey.self] = newValue }
    }
}

struct ScreenScaffold<Actions: View, Content: View>: View {
    let title: String
    var subtitle: String?
    let actions: Actions
    let content: Content

    @Environment(\.screenLeadingInset) private var leadingInset

    init(
        _ title: String,
        subtitle: String? = nil,
        @ViewBuilder actions: () -> Actions,
        @ViewBuilder content: () -> Content
    ) {
        self.title = title
        self.subtitle = subtitle
        self.actions = actions()
        self.content = content()
    }

    var body: some View {
        VStack(spacing: 0) {
            header
            Rectangle()
                .fill(Theme.subtleDivider.color)
                .frame(height: Metrics.Card.borderWidth)
            ScrollView {
                VStack(alignment: .leading, spacing: Metrics.Screen.sectionSpacing) {
                    content
                }
                .frame(maxWidth: Metrics.Screen.contentMaxWidth, alignment: .leading)
                .frame(maxWidth: .infinity)
                .padding(Metrics.Screen.padding)
            }
        }
    }

    private var header: some View {
        HStack(spacing: Metrics.Spacing.s) {
            VStack(alignment: .leading, spacing: Metrics.Spacing.xxs) {
                Text(title)
                    .font(.ui(Metrics.Size.title, .semibold))
                    .foregroundStyle(Theme.text.color)
                    .accessibilityAddTraits(.isHeader)
                if let subtitle {
                    Text(subtitle)
                        .font(.ui(Metrics.Size.caption))
                        .foregroundStyle(Theme.secondaryText.color)
                        .lineLimit(1)
                }
            }
            Spacer(minLength: Metrics.Spacing.m)
            actions
        }
        .padding(.leading, Metrics.Screen.padding + leadingInset)
        .padding(.trailing, Metrics.Screen.padding)
        .frame(height: Metrics.Screen.headerHeight)
    }
}

extension ScreenScaffold where Actions == EmptyView {
    init(_ title: String, subtitle: String? = nil, @ViewBuilder content: () -> Content) {
        self.init(title, subtitle: subtitle, actions: { EmptyView() }, content: content)
    }
}
