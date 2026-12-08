import SwiftUI

struct PeerList: View {
    let row: SessionRow

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
            SectionHeader(row.report.isHost ? "Guests" : "Host")
            SettingsGroup {
                ForEach(row.report.peers) { peer in
                    PeerRow(peer: peer, canRevoke: row.report.isHost && row.owned?.isAlive == true, owned: row.owned)
                }
            }
        }
    }
}

private struct PeerRow: View {
    let peer: Peer
    let canRevoke: Bool
    let owned: ManagedSession?

    @State private var confirmingRevoke = false

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
            HStack(spacing: Metrics.Spacing.m) {
                VStack(alignment: .leading, spacing: Metrics.Spacing.xxs) {
                    Text(peer.displayName)
                        .font(.ui(Metrics.Size.body, .medium))
                        .foregroundStyle(Theme.text.color)
                    if !peer.fpr.isEmpty {
                        Text(peer.fpr)
                            .font(.mono(Metrics.Size.small))
                            .foregroundStyle(Theme.secondaryText.color)
                            .textSelection(.enabled)
                    }
                }
                Spacer(minLength: Metrics.Spacing.m)
                if peer.rttUs > 0 {
                    Label(Format.latency(microseconds: peer.rttUs), systemImage: "timer")
                        .font(.ui(Metrics.Size.small))
                        .foregroundStyle(Theme.secondaryText.color)
                        .monospacedDigit()
                }
                StatusPill(text: peer.state.title, tone: peer.state.tone)
                if canRevoke, let owned {
                    Button("Revoke") { confirmingRevoke = true }
                        .buttonStyle(.proj(.destructive))
                        .confirmationDialog(
                            "Revoke \(peer.displayName)?",
                            isPresented: $confirmingRevoke,
                            titleVisibility: .visible
                        ) {
                            Button("Revoke", role: .destructive) { owned.send("revoke \(peer.id)") }
                            Button("Cancel", role: .cancel) {}
                        } message: {
                            Text("It is disconnected and has to pair again to come back.")
                        }
                }
            }
            if peer.isSyncing {
                LabeledGauge(
                    title: "Syncing",
                    detail: "\(Format.count(peer.done)) of \(Format.count(peer.total)) files",
                    value: peer.progress,
                    tone: .info
                )
            }
            if case .disconnected = peer.state, !peer.reason.isEmpty {
                Text(peer.reason)
                    .font(.ui(Metrics.Size.small))
                    .foregroundStyle(Theme.secondaryText.color)
            }
            if peer.tx > 0 || peer.rx > 0 || peer.pending > 0 {
                HStack(spacing: Metrics.Spacing.l) {
                    Label(Format.bytes(peer.tx), systemImage: "arrow.up")
                    Label(Format.bytes(peer.rx), systemImage: "arrow.down")
                    if peer.pending > 0 {
                        Label("\(Format.count(peer.pending)) pending", systemImage: "hourglass")
                    }
                }
                .font(.ui(Metrics.Size.small))
                .foregroundStyle(Theme.secondaryText.color)
                .monospacedDigit()
            }
        }
        .padding(.horizontal, Metrics.Spacing.l)
        .padding(.vertical, Metrics.Spacing.m)
        .accessibilityElement(children: .contain)
    }
}
