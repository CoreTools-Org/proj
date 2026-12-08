import SwiftUI

// the content sits in an inset rounded card with a hairline border and no shadow
struct ContentCard<Content: View>: View {
    let hasSidebar: Bool
    let content: Content

    init(hasSidebar: Bool, @ViewBuilder content: () -> Content) {
        self.hasSidebar = hasSidebar
        self.content = content()
    }

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: Metrics.Card.cornerRadius, style: .continuous)
        content
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            .background(Theme.card.color)
            .clipShape(shape)
            .overlay(shape.strokeBorder(Theme.cardBorder.color, lineWidth: Metrics.Card.borderWidth))
            .padding(EdgeInsets(
                top: Metrics.Card.inset,
                leading: hasSidebar ? Metrics.Card.leadingSeam : Metrics.Card.inset,
                bottom: Metrics.Card.inset,
                trailing: Metrics.Card.inset
            ))
            .environment(\.screenLeadingInset, hasSidebar ? 0 : Metrics.Screen.trafficLightClearance)
    }
}
