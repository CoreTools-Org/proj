import SwiftUI

// the machines of one project that are online now, from the session's presence beacons
struct LiveNodesSection: View {
    private enum NodeSheet: Identifiable {
        case details(LiveNode)
        case run(LiveNode)

        var id: String {
            switch self {
            case .details(let node): "details-\(node.id)"
            case .run(let node): "run-\(node.id)"
            }
        }
    }

    @Environment(ProjStore.self) private var store
    @State private var sheet: NodeSheet?

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
            HStack(spacing: Metrics.Spacing.s) {
                SectionHeader("Live in project")
                Spacer(minLength: Metrics.Spacing.m)
                RemoteProjectPicker()
                RefreshRemoteButton { await store.refreshLive() }
            }
            content
        }
        .task(id: store.activeRemoteProject?.reference) {
            while !Task.isCancelled {
                await store.refreshLive()
                try? await Task.sleep(for: store.remoteInterval)
            }
        }
        .sheet(item: $sheet) { sheet in
            switch sheet {
            case .details(let node):
                NodeDetailSheet(node: node, project: store.activeRemoteProject?.reference) { self.sheet = .run(node) }
            case .run(let node):
                RunSheet(node: node, project: store.activeRemoteProject?.reference)
            }
        }
    }

    @ViewBuilder
    private var content: some View {
        if store.activeRemoteProject == nil {
            EmptyState(
                glyph: .symbol("point.3.connected.trianglepath.dotted"),
                title: "No project to look at",
                message: "Host a folder or join a project on this Mac, and the machines that are online in it appear here."
            ) {
                Button("Host a Folder") { store.sheet = .host }
                    .buttonStyle(.proj(.primary))
                Button("Join") { store.sheet = .join }
                    .buttonStyle(.proj())
            }
            .frame(minHeight: Metrics.Window.minHeight / 3)
        } else if let view = store.liveNodes.value {
            if let error = store.liveNodes.error {
                InlineBanner(tone: .warning, symbol: "exclamationmark.triangle.fill", title: "Could not refresh the machines", message: error)
            }
            if view.nodes.isEmpty {
                EmptyState(
                    glyph: .symbol("desktopcomputer"),
                    title: "No machines online",
                    message: "No machine of \(view.project.title) is online right now."
                )
                .frame(minHeight: Metrics.Window.minHeight / 3)
            } else {
                SettingsGroup {
                    ForEach(view.nodes) { node in
                        LiveNodeRow(
                            node: node,
                            showDetails: { sheet = .details(node) },
                            run: { sheet = .run(node) }
                        )
                    }
                }
            }
        } else if let error = store.liveNodes.error {
            RemoteIssueView(issue: RemoteIssue(message: error), subject: "machines") {
                Task { await store.refreshLive() }
            }
        } else {
            SkeletonList(rows: 2)
        }
    }
}

private struct LiveNodeRow: View {
    let node: LiveNode
    let showDetails: () -> Void
    let run: () -> Void

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
            HStack(spacing: Metrics.Spacing.m) {
                Image(systemName: symbol)
                    .font(.ui(Metrics.Size.title))
                    .foregroundStyle(Theme.secondaryText.color)
                    .frame(width: Metrics.Sidebar.rowIconWidth + Metrics.Spacing.s)
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: Metrics.Spacing.xxs) {
                    Text(node.displayName)
                        .font(.ui(Metrics.Size.body, .medium))
                        .foregroundStyle(Theme.text.color)
                    Text(detail)
                        .font(.ui(Metrics.Size.small))
                        .foregroundStyle(Theme.secondaryText.color)
                }
                Spacer(minLength: Metrics.Spacing.m)
                pills
                Button("Details", action: showDetails)
                    .buttonStyle(.proj())
                if node.canRunHere {
                    Button("Run Command", action: run)
                        .buttonStyle(.proj(.primary))
                }
            }
            if node.cpuBusyFraction != nil || node.memFraction != nil {
                HStack(spacing: Metrics.Spacing.l) {
                    if let busy = node.cpuBusyFraction {
                        gauge("CPU", value: busy)
                    }
                    if let used = node.memFraction {
                        gauge("Memory", value: used)
                    }
                    Spacer(minLength: 0)
                }
                .padding(.leading, Metrics.Sidebar.rowIconWidth + Metrics.Spacing.s + Metrics.Spacing.m)
            }
        }
        .padding(.horizontal, Metrics.Spacing.l)
        .padding(.vertical, Metrics.Spacing.m)
        .opacity(node.stale ? Metrics.Opacity.refreshing : 1)
        .accessibilityElement(children: .contain)
    }

    private func gauge(_ title: String, value: Double) -> some View {
        HStack(spacing: Metrics.Spacing.s) {
            Text(title)
                .font(.ui(Metrics.Size.small))
                .foregroundStyle(Theme.secondaryText.color)
            LinearGauge(value: value, tone: value > 0.9 ? .warning : .accent)
                .frame(width: Metrics.Remote.gaugeWidth)
        }
        .accessibilityElement(children: .combine)
        .accessibilityLabel("\(title) \(Format.percent(value)) in use")
    }

    @ViewBuilder
    private var pills: some View {
        if node.isSelf { StatusPill(text: "This Mac", tone: .accent) }
        if node.sandbox { StatusPill(text: "Sandbox", symbol: "shippingbox") }
        if node.ephemeral { StatusPill(text: "Ephemeral", symbol: "clock") }
        if node.stale { StatusPill(text: "Stale", tone: .warning) }
        StatusPill(text: execText, tone: node.exec.you && node.exec.mode != "off" ? .success : .neutral)
    }

    private var execText: String {
        guard let mode = node.exec.mode else { return "Exec unknown" }
        if mode == "off" { return "Exec off" }
        return node.exec.you ? "Exec \(mode)" : "Exec \(mode), not for you"
    }

    private var symbol: String {
        switch node.os.lowercased() {
        case "macos", "darwin": "laptopcomputer"
        case "linux": "server.rack"
        default: "desktopcomputer"
        }
    }

    private var detail: String {
        var parts: [String] = []
        let system = [node.os, node.arch].filter { !$0.isEmpty }.joined(separator: "/")
        if !system.isEmpty { parts.append(system) }
        if !node.role.isEmpty { parts.append(node.role.capitalized) }
        if let cpus = node.cpus {
            var text = cpus == 1 ? "1 CPU" : "\(cpus) CPUs"
            if let free = node.cpuFree { text += ", \(String(format: "%.1f", free)) free" }
            if let load = node.load1 { text += ", load \(String(format: "%.2f", load))" }
            parts.append(text)
        }
        if let available = node.memAvail, let total = node.memTotal {
            parts.append("\(Format.bytes(available)) of \(Format.bytes(total)) free")
        }
        if let running = node.jobsRunning, let max = node.jobsMax { parts.append("\(running) of \(max) jobs") }
        parts.append(node.stale ? "Last heard \(Format.ago(milliseconds: node.seenMsAgo))" : "Seen \(Format.ago(milliseconds: node.seenMsAgo))")
        return parts.joined(separator: "  \u{00B7}  ")
    }
}
