import SwiftUI

struct SessionCard: View {
    let row: SessionRow

    var body: some View {
        Panel {
            VStack(alignment: .leading, spacing: Metrics.Spacing.l) {
                SessionHeader(row: row)
                if let owned = row.owned, let message = owned.failureMessage {
                    SessionFailure(session: owned, message: message)
                }
                if let pairing = row.report.pairing {
                    PairingBanner(pairing: pairing, isHost: row.report.isHost, owned: row.owned)
                }
                if let owned = row.owned, owned.isAlive, !row.report.hosts.isEmpty {
                    FoundHostsList(hosts: row.report.hosts, owned: owned)
                }
                if !row.report.peers.isEmpty {
                    PeerList(row: row)
                }
                SessionMetrics(row: row)
                if let guest = row.report.guest {
                    GuestCacheView(guest: guest, stats: row.report.stats)
                }
                GitClaimRow(report: row.report, owned: row.owned)
                ForEach(row.report.hints, id: \.self) { hint in
                    Label(hint, systemImage: "lightbulb")
                        .font(.ui(Metrics.Size.caption))
                        .foregroundStyle(Theme.secondaryText.color)
                }
                NoticeFeed(notices: row.report.notices)
            }
        }
        .accessibilityElement(children: .contain)
        .accessibilityLabel("\(row.report.displayName), \(row.report.isHost ? "hosting" : "joined")")
    }
}

private struct SessionHeader: View {
    let row: SessionRow

    var body: some View {
        let report = row.report
        VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
            HStack(alignment: .center, spacing: Metrics.Spacing.m) {
                Image(systemName: report.isHost ? "square.and.arrow.up" : "square.and.arrow.down")
                    .font(.ui(Metrics.Size.title, .medium))
                    .foregroundStyle(Theme.accent.color)
                    .frame(width: Metrics.Sidebar.rowIconWidth + Metrics.Spacing.xs)
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: Metrics.Spacing.xxs) {
                    Text(report.displayName)
                        .font(.ui(Metrics.Size.title, .semibold))
                        .foregroundStyle(Theme.text.color)
                        .lineLimit(1)
                    Text(subtitle)
                        .font(.ui(Metrics.Size.caption))
                        .foregroundStyle(Theme.secondaryText.color)
                        .lineLimit(1)
                        .truncationMode(.middle)
                }
                Spacer(minLength: Metrics.Spacing.m)
                StatusPill(text: report.isHost ? "Host" : "Guest")
                phasePill
                if let owned = row.owned, owned.isAlive {
                    Button(owned.phase == .stopping ? "Stopping..." : "Stop") {
                        owned.stop()
                    }
                    .buttonStyle(.proj(.destructive))
                    .disabled(owned.phase == .stopping)
                }
            }
            if !report.workingPath.isEmpty {
                PathLabel(path: report.workingPath)
            }
        }
    }

    private var subtitle: String {
        let report = row.report
        let origin = row.owned == nil ? "Started outside Proj" : "Started here"
        let place: String
        if report.isHost {
            place = report.session.listen.isEmpty ? report.session.host : "Listening on \(report.session.listen)"
        } else {
            place = report.session.host.isEmpty ? "Looking for a host" : "Host \(report.session.host)"
        }
        return [place, origin].filter { !$0.isEmpty }.joined(separator: "  \u{00B7}  ")
    }

    @ViewBuilder
    private var phasePill: some View {
        if let owned = row.owned, case .exited = owned.phase {
            StatusPill(text: owned.failed ? "Failed" : "Stopped", tone: owned.failed ? .failure : .neutral)
        } else if let owned = row.owned, owned.phase == .stopping {
            StatusPill(text: "Stopping", tone: .neutral)
        } else if let owned = row.owned, owned.phase == .starting {
            StatusPill(text: SessionHealth.starting.title, tone: SessionHealth.starting.tone)
        } else {
            StatusPill(text: row.report.health.title, tone: row.report.health.tone)
        }
    }
}

private struct SessionFailure: View {
    let session: ManagedSession
    let message: String
    @Environment(ProjStore.self) private var store

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
            InlineBanner(tone: .failure, symbol: "xmark.octagon.fill", title: "The session stopped", message: message) {
                Button("Dismiss") { store.dismiss(session) }
                    .buttonStyle(.proj())
            }
            if session.log.count > 1 {
                DisclosureGroup("Output") {
                    VStack(alignment: .leading, spacing: Metrics.Spacing.xxs) {
                        ForEach(session.log) { line in
                            Text(line.text)
                                .font(.mono(Metrics.Size.small))
                                .foregroundStyle(line.isError ? Theme.failure.color : Theme.secondaryText.color)
                                .textSelection(.enabled)
                                .frame(maxWidth: .infinity, alignment: .leading)
                        }
                    }
                    .padding(.top, Metrics.Spacing.xs)
                }
                .font(.ui(Metrics.Size.caption))
                .foregroundStyle(Theme.secondaryText.color)
            }
        }
    }
}
