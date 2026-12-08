import SwiftUI

// the two squares slide in from opposite corners and the outline draws itself
private struct LaunchMark: View {
    let settled: Bool

    var body: some View {
        GeometryReader { proxy in
            let side = min(proxy.size.width, proxy.size.height)
            let width = side * Metrics.Mark.squareFraction * Metrics.Mark.strokeFraction * 2
            let travel = side * Metrics.Launch.travelFraction
            ZStack {
                ProjMarkFilled()
                    .fill(Theme.accent.color)
                    .opacity(settled ? 1 : 0)
                    .offset(x: settled ? 0 : -travel, y: settled ? 0 : -travel)
                ProjMarkOutline(strokeInset: width / 2)
                    .trim(from: 0, to: settled ? 1 : 0)
                    .stroke(Theme.text.color, style: StrokeStyle(lineWidth: width, lineCap: .round, lineJoin: .round))
                    .offset(x: settled ? 0 : travel, y: settled ? 0 : travel)
            }
            .frame(width: proxy.size.width, height: proxy.size.height)
        }
        .aspectRatio(1, contentMode: .fit)
        .accessibilityHidden(true)
    }
}

struct LaunchView: View {
    @Environment(ProjStore.self) private var store
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var settled = false

    var body: some View {
        VStack(spacing: Metrics.Spacing.l) {
            LaunchMark(settled: settled)
                .frame(width: Metrics.Launch.markSize, height: Metrics.Launch.markSize)
            VStack(spacing: Metrics.Spacing.s) {
                Text("proj")
                    .font(.ui(Metrics.Size.display, .semibold))
                    .foregroundStyle(Theme.text.color)
                Text(store.launchStatus)
                    .font(.ui(Metrics.Size.caption))
                    .foregroundStyle(Theme.secondaryText.color)
                    .contentTransition(.opacity)
                    .animation(Metrics.hide, value: store.launchStatus)
            }
            .opacity(settled ? 1 : 0)
            .animation(reduceMotion ? nil : Metrics.motion.delay(Metrics.Launch.textDelay), value: settled)
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .background(Theme.card.color)
        .onAppear {
            withAnimation(reduceMotion ? nil : Metrics.motion) { settled = true }
        }
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("Loading proj")
        .accessibilityValue(store.launchStatus)
    }
}

#Preview {
    LaunchView()
        .environment(ProjStore())
        .frame(width: 480, height: 360)
}
