import SwiftUI

struct SessionMetrics: View {
    let row: SessionRow

    var body: some View {
        let stats = row.report.stats
        VStack(alignment: .leading, spacing: Metrics.Spacing.m) {
            HStack(spacing: Metrics.Spacing.m) {
                MetricTile(title: "Files", value: Format.count(stats.files))
                MetricTile(title: "Commits", value: Format.count(stats.commits))
                MetricTile(title: "Merged", value: Format.count(stats.merged))
                MetricTile(title: "Refused", value: Format.count(stats.refused))
            }
            if let throughput = row.throughput {
                HStack(spacing: Metrics.Spacing.xl) {
                    RateView(title: "Sending", symbol: "arrow.up", rate: throughput.up, history: throughput.upHistory, tone: .accent)
                    RateView(title: "Receiving", symbol: "arrow.down", rate: throughput.down, history: throughput.downHistory, tone: .info)
                    Spacer(minLength: 0)
                    if stats.skewMs != 0 {
                        Label("\(stats.skewMs) ms clock skew", systemImage: "clock.badge.exclamationmark")
                            .font(.ui(Metrics.Size.small))
                            .foregroundStyle(abs(stats.skewMs) > Self.skewWarning ? Theme.warning.color : Theme.secondaryText.color)
                    }
                }
            }
        }
    }

    private static let skewWarning: Int64 = 2_000
}

private struct RateView: View {
    let title: String
    let symbol: String
    let rate: Double
    let history: [Double]
    let tone: Tone

    var body: some View {
        HStack(spacing: Metrics.Spacing.s) {
            VStack(alignment: .leading, spacing: Metrics.Spacing.xxs) {
                Label(title, systemImage: symbol)
                    .font(.ui(Metrics.Size.small, .semibold))
                    .foregroundStyle(Theme.secondaryText.color)
                Text(Format.rate(rate))
                    .font(.ui(Metrics.Size.body, .medium))
                    .foregroundStyle(Theme.text.color)
                    .monospacedDigit()
            }
            Sparkline(values: history, tone: tone)
        }
        .accessibilityElement(children: .combine)
    }
}

struct GuestCacheView: View {
    let guest: GuestStats
    let stats: SessionStats

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Spacing.m) {
            if stats.cacheCap > 0 {
                LabeledGauge(
                    title: "Blob cache",
                    detail: "\(Format.bytes(stats.cachedBytes)) of \(Format.bytes(stats.cacheCap))",
                    value: Format.fraction(done: stats.cachedBytes, total: stats.cacheCap),
                    tone: stats.cachedBytes >= stats.cacheCap ? .warning : .accent
                )
            }
            if guest.isWarming {
                LabeledGauge(
                    title: "Warming the cache",
                    detail: "\(Format.count(guest.prefetchDone)) of \(Format.count(guest.prefetchTotal)) files",
                    value: guest.prefetchProgress,
                    tone: .info
                )
            }
            if guest.ramCap > 0 {
                LabeledGauge(
                    title: "Memory cache",
                    detail: "\(Format.bytes(guest.ramBytes)) of \(Format.bytes(guest.ramCap))",
                    value: Format.fraction(done: guest.ramBytes, total: guest.ramCap)
                )
            }
            HStack(spacing: Metrics.Spacing.xl) {
                if let rate = guest.hitRate {
                    Label("\(Format.percent(rate)) cache hits", systemImage: "scope")
                }
                if guest.inflight > 0 {
                    Label("\(Format.count(guest.inflight)) fetching", systemImage: "arrow.down.circle")
                }
                if guest.passthrough {
                    Label("Passthrough", systemImage: "arrow.right.circle")
                }
            }
            .font(.ui(Metrics.Size.small))
            .foregroundStyle(Theme.secondaryText.color)
        }
    }
}

struct GitClaimRow: View {
    let report: SessionReport
    let owned: ManagedSession?

    var body: some View {
        if let git = report.git, git.state != .off {
            HStack(spacing: Metrics.Spacing.m) {
                Label("Git claim", systemImage: "point.3.connected.trianglepath.dotted")
                    .font(.ui(Metrics.Size.row, .medium))
                    .foregroundStyle(Theme.text.color)
                Spacer(minLength: Metrics.Spacing.m)
                StatusPill(text: label(for: git), tone: tone(for: git))
                if git.state == .held, let owned, owned.isAlive {
                    Button("Release") { owned.send("release") }
                        .buttonStyle(.proj())
                }
            }
        }
    }

    private func label(for git: GitClaim) -> String {
        switch git.state {
        case .held: "Held by this machine"
        case .free: "Free"
        case .busy: git.holder.isEmpty ? "Held elsewhere" : "Held by \(git.holder)"
        case .off: "Off"
        case .other(let word): word.capitalized
        }
    }

    private func tone(for git: GitClaim) -> Tone {
        switch git.state {
        case .held: .success
        case .busy: .warning
        default: .neutral
        }
    }
}
