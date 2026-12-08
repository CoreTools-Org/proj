import SwiftUI

struct NoticeFeed: View {
    let notices: [Notice]

    private static let visibleLimit = 8

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
            SectionHeader("Activity")
            if notices.isEmpty {
                Text("No changes have been merged or refused yet.")
                    .font(.ui(Metrics.Size.caption))
                    .foregroundStyle(Theme.secondaryText.color)
                    .padding(.leading, Metrics.Spacing.xs)
            } else {
                VStack(alignment: .leading, spacing: Metrics.Spacing.xs) {
                    ForEach(notices.suffix(Self.visibleLimit).reversed()) { notice in
                        HStack(spacing: Metrics.Spacing.s) {
                            Image(systemName: notice.symbol)
                                .foregroundStyle(notice.tone.color)
                                .frame(width: Metrics.Sidebar.rowIconWidth)
                                .accessibilityHidden(true)
                            Text(notice.title.capitalized)
                                .font(.ui(Metrics.Size.caption, .semibold))
                                .foregroundStyle(notice.tone.color)
                            Text(notice.subject)
                                .font(.mono(Metrics.Size.caption))
                                .foregroundStyle(Theme.text.color)
                                .lineLimit(1)
                                .truncationMode(.middle)
                            Spacer(minLength: Metrics.Spacing.m)
                            Text(Format.clock(unix: notice.ts))
                                .font(.ui(Metrics.Size.small))
                                .foregroundStyle(Theme.tertiaryText.color)
                                .monospacedDigit()
                        }
                        .accessibilityElement(children: .combine)
                    }
                }
            }
        }
    }
}
