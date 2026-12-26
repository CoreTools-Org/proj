import AppKit
import SwiftUI

struct MenuBarContent: View {
    @Environment(ProjStore.self) private var store
    @Environment(\.openWindow) private var openWindow

    var body: some View {
        let rows = store.sessionRows
        VStack(alignment: .leading, spacing: 0) {
            header(rows: rows)
            divider
            if case .missing = store.cli {
                Text("Install proj to start syncing.")
                    .font(.ui(Metrics.Size.caption))
                    .foregroundStyle(Theme.secondaryText.color)
                    .padding(Metrics.Spacing.m)
            } else if rows.isEmpty {
                Text("No running sessions.")
                    .font(.ui(Metrics.Size.caption))
                    .foregroundStyle(Theme.secondaryText.color)
                    .padding(Metrics.Spacing.m)
            } else {
                VStack(alignment: .leading, spacing: Metrics.Spacing.xs) {
                    ForEach(rows.prefix(Metrics.MenuBar.maxSessions)) { row in
                        MenuBarSessionRow(row: row)
                    }
                    if rows.count > Metrics.MenuBar.maxSessions {
                        Text("and \(rows.count - Metrics.MenuBar.maxSessions) more")
                            .font(.ui(Metrics.Size.small))
                            .foregroundStyle(Theme.tertiaryText.color)
                    }
                }
                .padding(Metrics.Spacing.m)
            }
            divider
            VStack(spacing: 0) {
                MenuBarAction(title: "Open Proj", symbol: "macwindow") { open(nil) }
                MenuBarAction(title: "Host a Folder...", symbol: "square.and.arrow.up") { open(.host) }
                MenuBarAction(title: "Join a Project...", symbol: "square.and.arrow.down") { open(.join) }
                MenuBarAction(title: "Refresh", symbol: "arrow.clockwise") {
                    Task { await store.refreshAll() }
                }
                MenuBarAction(title: "Quit Proj", symbol: "power") {
                    // an update under way still holds the app open
                    store.isUpdating ? NSApp.terminate(nil) : NSApp.quitThroughSheets()
                }
            }
            .padding(Metrics.Spacing.xs)
        }
        .frame(width: Metrics.MenuBar.width)
        .background(Theme.card.color)
        .tint(Theme.accent.color)
    }

    private var divider: some View {
        Rectangle().fill(Theme.divider.color).frame(height: Metrics.Card.borderWidth)
    }

    private func header(rows: [SessionRow]) -> some View {
        HStack(spacing: Metrics.Spacing.s) {
            ProjMark()
                .frame(width: Metrics.Sidebar.markSize, height: Metrics.Sidebar.markSize)
            VStack(alignment: .leading, spacing: Metrics.Spacing.xxs) {
                Text("proj")
                    .font(.ui(Metrics.Size.row, .semibold))
                    .foregroundStyle(Theme.text.color)
                Text(summary(rows: rows))
                    .font(.ui(Metrics.Size.small))
                    .foregroundStyle(Theme.secondaryText.color)
            }
            Spacer(minLength: 0)
            if store.isSyncing {
                StatusPill(text: "Syncing", tone: .accent)
            }
        }
        .padding(Metrics.Spacing.m)
        .accessibilityElement(children: .combine)
    }

    private func summary(rows: [SessionRow]) -> String {
        if case .missing = store.cli { return "proj is not installed" }
        guard !rows.isEmpty else { return "Idle" }
        let up = Format.rate(store.aggregateUp)
        let down = Format.rate(store.aggregateDown)
        return "\(rows.count == 1 ? "1 session" : "\(rows.count) sessions")  \u{00B7}  \(up) up  \u{00B7}  \(down) down"
    }

    private func open(_ sheet: AppSheet?) {
        openWindow(id: WindowID.main)
        NSApp.activate()
        if let sheet { store.sheet = sheet }
    }
}

private struct MenuBarSessionRow: View {
    let row: SessionRow

    var body: some View {
        HStack(spacing: Metrics.Spacing.s) {
            Image(systemName: row.report.isHost ? "square.and.arrow.up" : "square.and.arrow.down")
                .foregroundStyle(Theme.accent.color)
                .frame(width: Metrics.Sidebar.rowIconWidth)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: Metrics.Spacing.xxs) {
                Text(row.report.displayName)
                    .font(.ui(Metrics.Size.row, .medium))
                    .foregroundStyle(Theme.text.color)
                    .lineLimit(1)
                Text(detail)
                    .font(.ui(Metrics.Size.small))
                    .foregroundStyle(Theme.secondaryText.color)
                    .lineLimit(1)
            }
            Spacer(minLength: Metrics.Spacing.s)
            StatusPill(text: row.report.health.title, tone: row.report.health.tone)
            if !row.report.workingPath.isEmpty {
                RevealButton(path: row.report.workingPath)
            }
        }
        .accessibilityElement(children: .contain)
    }

    private var detail: String {
        let peers = row.report.livePeers
        let peerText = peers == 1 ? "1 peer" : "\(peers) peers"
        guard let throughput = row.throughput else { return peerText }
        return "\(peerText)  \u{00B7}  \(Format.rate(throughput.up + throughput.down))"
    }
}

private struct MenuBarAction: View {
    let title: String
    let symbol: String
    let action: () -> Void

    @State private var isHovering = false

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: Metrics.Sidebar.rowCornerRadius, style: .continuous)
        Button(action: action) {
            HStack(spacing: Metrics.Sidebar.rowContentSpacing) {
                Image(systemName: symbol)
                    .font(.ui(Metrics.Size.icon, .medium))
                    .foregroundStyle(Theme.secondaryText.color)
                    .frame(width: Metrics.Sidebar.rowIconWidth)
                Text(title)
                    .font(.ui(Metrics.Size.row))
                    .foregroundStyle(Theme.text.color)
                Spacer(minLength: 0)
            }
            .padding(.horizontal, Metrics.Spacing.s)
            .frame(height: Metrics.Sidebar.rowHeight)
            .background(isHovering ? Theme.hover.color : .clear, in: shape)
            .contentShape(shape)
        }
        .buttonStyle(.plain)
        .onHover { isHovering = $0 }
        .accessibilityLabel(title)
    }
}
