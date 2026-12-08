import SwiftUI

struct OverviewScreen: View {
    @Environment(ProjStore.self) private var store

    var body: some View {
        let rows = store.sessionRows
        ScreenScaffold("Overview", subtitle: subtitle(for: rows)) {
            Button {
                store.sheet = .host
            } label: {
                Label("Host a Folder", systemImage: "square.and.arrow.up")
            }
            .buttonStyle(.proj(.primary))
            Button {
                store.sheet = .join
            } label: {
                Label("Join", systemImage: "square.and.arrow.down")
            }
            .buttonStyle(.proj())
            RefreshButton()
        } content: {
            if let statusError = store.statusError {
                InlineBanner(
                    tone: .warning,
                    symbol: "exclamationmark.triangle.fill",
                    title: "Could not read session status",
                    message: statusError
                )
            }
            if rows.isEmpty {
                emptyState
            } else {
                OverviewTotals(rows: rows)
                ForEach(rows) { row in
                    SessionCard(row: row)
                }
            }
        }
    }

    private func subtitle(for rows: [SessionRow]) -> String {
        switch rows.count {
        case 0: "Nothing is syncing"
        case 1: "1 session"
        default: "\(rows.count) sessions"
        }
    }

    private var emptyState: some View {
        EmptyState(
            title: "Nothing is syncing",
            message: "Host a folder to share it with other machines, or join a host to mount its project here."
        ) {
            Button("Host a Folder") { store.sheet = .host }
                .buttonStyle(.proj(.primary))
            Button("Join") { store.sheet = .join }
                .buttonStyle(.proj())
        }
        .frame(minHeight: Metrics.Window.minHeight - Metrics.Screen.headerHeight * 2)
    }
}

struct RefreshButton: View {
    @Environment(ProjStore.self) private var store

    var body: some View {
        Button {
            Task { await store.refreshAll() }
        } label: {
            Image(systemName: "arrow.clockwise")
        }
        .buttonStyle(.proj(.icon))
        .help("Refresh")
        .accessibilityLabel("Refresh")
    }
}

private struct OverviewTotals: View {
    let rows: [SessionRow]

    var body: some View {
        let peers = rows.reduce(0) { $0 + $1.report.livePeers }
        let up = rows.reduce(0.0) { $0 + ($1.throughput?.up ?? 0) }
        let down = rows.reduce(0.0) { $0 + ($1.throughput?.down ?? 0) }
        HStack(spacing: Metrics.Spacing.m) {
            MetricTile(title: "Sessions", value: "\(rows.count)")
            MetricTile(title: "Connected peers", value: "\(peers)")
            MetricTile(title: "Sending", value: Format.rate(up))
            MetricTile(title: "Receiving", value: Format.rate(down))
        }
    }
}
