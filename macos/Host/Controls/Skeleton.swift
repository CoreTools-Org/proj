import SwiftUI

private struct Pulse: ViewModifier {
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var dimmed = false

    func body(content: Content) -> some View {
        content
            .opacity(dimmed ? Metrics.Opacity.skeletonDimmed : 1)
            .onAppear {
                guard !reduceMotion else { return }
                withAnimation(Metrics.pulse) { dimmed = true }
            }
    }
}

struct SkeletonBar: View {
    var width: CGFloat?

    var body: some View {
        Capsule()
            .fill(Theme.track.color)
            .frame(width: width, height: Metrics.Skeleton.barHeight)
    }
}

struct SkeletonRow: View {
    var body: some View {
        HStack(spacing: Metrics.Spacing.m) {
            Circle()
                .fill(Theme.track.color)
                .frame(width: Metrics.Skeleton.icon, height: Metrics.Skeleton.icon)
            VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
                SkeletonBar(width: Metrics.Skeleton.titleWidth)
                SkeletonBar(width: Metrics.Skeleton.detailWidth)
            }
            Spacer(minLength: 0)
        }
        .padding(.horizontal, Metrics.Spacing.l)
        .padding(.vertical, Metrics.Spacing.m)
        .frame(maxWidth: .infinity, alignment: .leading)
    }
}

// placeholder rows in the same group chrome as the real list, so the page does not jump when data lands
struct SkeletonList: View {
    var rows = 3

    var body: some View {
        SettingsGroup {
            ForEach(0..<rows, id: \.self) { _ in
                SkeletonRow()
            }
        }
        .modifier(Pulse())
        .accessibilityElement(children: .ignore)
        .accessibilityLabel("Loading")
    }
}

#Preview {
    SkeletonList()
        .padding()
        .frame(width: 480)
        .background(Theme.card.color)
}
