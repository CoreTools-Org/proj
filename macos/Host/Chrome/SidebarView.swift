import SwiftUI

struct SidebarView: View {
    @Environment(ProjStore.self) private var store

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Color.clear.frame(height: Metrics.Sidebar.topRowHeight)
            SidebarHeader()
            VStack(spacing: Metrics.Sidebar.rowSpacing) {
                ForEach(AppSection.primary) { section in
                    SidebarRow(section: section, badge: badge(for: section))
                }
            }
            Spacer(minLength: Metrics.Spacing.m)
            SidebarFooter()
        }
        .padding(.horizontal, Metrics.Sidebar.horizontalPadding)
        .padding(.bottom, Metrics.Sidebar.horizontalPadding)
        .accessibilityElement(children: .contain)
        .accessibilityLabel("Sidebar")
    }

    private func badge(for section: AppSection) -> SidebarBadge? {
        switch section {
        case .overview:
            let count = store.activeSessionCount
            return count > 0 ? SidebarBadge(text: "\(count)", tone: store.isSyncing ? .accent : .neutral) : nil
        case .health:
            let count = store.attentionCount
            return count > 0 ? SidebarBadge(text: "\(count)", tone: .warning) : nil
        default:
            return nil
        }
    }
}

struct SidebarBadge: Equatable {
    let text: String
    let tone: Tone
}

private struct SidebarHeader: View {
    var body: some View {
        HStack(spacing: Metrics.Sidebar.rowContentSpacing) {
            ProjMark()
                .frame(width: Metrics.Sidebar.markSize, height: Metrics.Sidebar.markSize)
            Text("proj")
                .font(.ui(Metrics.Size.title, .semibold))
                .foregroundStyle(Theme.text.color)
            Spacer(minLength: 0)
        }
        .padding(.horizontal, Metrics.Spacing.s)
        .frame(height: Metrics.Sidebar.headerHeight)
        .accessibilityElement(children: .combine)
        .accessibilityLabel("proj")
    }
}

private struct SidebarRow: View {
    let section: AppSection
    let badge: SidebarBadge?

    @Environment(ProjStore.self) private var store
    @State private var isHovering = false

    var body: some View {
        let isSelected = store.selection == section
        let shape = RoundedRectangle(cornerRadius: Metrics.Sidebar.rowCornerRadius, style: .continuous)
        Button {
            store.selection = section
        } label: {
            HStack(spacing: Metrics.Sidebar.rowContentSpacing) {
                Image(systemName: section.symbol)
                    .font(.ui(Metrics.Size.icon, .medium))
                    .foregroundStyle(isSelected ? Theme.accent.color : Theme.secondaryText.color)
                    .frame(width: Metrics.Sidebar.rowIconWidth)
                Text(section.title)
                    .font(.ui(Metrics.Size.row, isSelected ? .semibold : .regular))
                    .foregroundStyle(Theme.text.color)
                Spacer(minLength: 0)
                if let badge {
                    Text(badge.text)
                        .font(.ui(Metrics.Size.small, .semibold))
                        .foregroundStyle(badge.tone.color)
                        .monospacedDigit()
                        .frame(minWidth: Metrics.Sidebar.badgeMinWidth)
                }
            }
            .padding(.horizontal, Metrics.Spacing.s)
            .frame(height: Metrics.Sidebar.rowHeight)
            .background(fill(isSelected: isSelected), in: shape)
            .contentShape(shape)
        }
        .buttonStyle(.plain)
        .onHover { isHovering = $0 }
        .accessibilityLabel(section.title)
        .accessibilityAddTraits(isSelected ? .isSelected : [])
    }

    private func fill(isSelected: Bool) -> Color {
        if isSelected { return Theme.selected.color }
        return isHovering ? Theme.hover.color : .clear
    }
}

private struct SidebarFooter: View {
    @Environment(ProjStore.self) private var store

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Sidebar.footerSpacing) {
            Rectangle()
                .fill(Theme.divider.color)
                .frame(height: Metrics.Card.borderWidth)
                .padding(.bottom, Metrics.Spacing.xs)
            SidebarRow(section: .settings, badge: nil)
            cliLine
        }
    }

    @ViewBuilder
    private var cliLine: some View {
        switch store.cli {
        case .ready(let info):
            Text(info.version.map { "proj \($0)" } ?? "proj")
                .font(.ui(Metrics.Size.small))
                .foregroundStyle(Theme.tertiaryText.color)
                .padding(.horizontal, Metrics.Spacing.s)
        case .missing:
            Text("proj is not installed")
                .font(.ui(Metrics.Size.small))
                .foregroundStyle(Theme.failure.color)
                .padding(.horizontal, Metrics.Spacing.s)
        case .locating:
            EmptyView()
        }
    }
}
