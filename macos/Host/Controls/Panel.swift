import SwiftUI

// a padded container for free-form content; SettingsGroup is the one for stacked rows
struct Panel<Content: View>: View {
    let content: Content

    init(@ViewBuilder content: () -> Content) {
        self.content = content()
    }

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: Metrics.Radius.group, style: .continuous)
        content
            .padding(Metrics.Spacing.l)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(Theme.chipFill.color, in: shape)
            .overlay(shape.strokeBorder(Theme.chipStroke.color, lineWidth: Metrics.Card.borderWidth))
    }
}
