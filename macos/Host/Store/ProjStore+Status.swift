import AppKit
import Foundation

struct SessionRow: Identifiable {
    let id: String
    let report: SessionReport
    let owned: ManagedSession?
    let throughput: ThroughputSample?
}

extension ProjStore {
    // sessions the app started come first and replace the polled report with the same pid
    var sessionRows: [SessionRow] {
        var rows: [SessionRow] = []
        var claimed = Set<Int>()
        for session in owned {
            let pid = session.pid.map(Int.init)
            let polled = pid.flatMap { pid in reports.first { $0.session.pid == pid } }
            if let pid { claimed.insert(pid) }
            rows.append(SessionRow(
                id: session.id.uuidString,
                report: SessionReport.merged(stream: session.report, polled: polled),
                owned: session,
                throughput: pid.flatMap { throughput[$0] }
            ))
        }
        for report in reports where !claimed.contains(report.session.pid) {
            rows.append(SessionRow(
                id: "pid-\(report.session.pid)",
                report: report,
                owned: nil,
                throughput: throughput[report.session.pid]
            ))
        }
        return rows
    }

    var activeSessionCount: Int {
        sessionRows.filter { $0.owned?.isAlive ?? true }.count
    }

    var isSyncing: Bool {
        sessionRows.contains { $0.report.health.isBusy || $0.report.livePeers > 0 }
    }

    var aggregateUp: Double { throughput.values.reduce(0) { $0 + $1.up } }
    var aggregateDown: Double { throughput.values.reduce(0) { $0 + $1.down } }

    // fast while a window is in front of the user, slow otherwise
    var pollInterval: Duration {
        let visible = NSApp.isActive && NSApp.windows.contains {
            $0.isVisible && !$0.isMiniaturized && $0.styleMask.contains(.titled)
        }
        return visible ? Metrics.Polling.foreground : Metrics.Polling.background
    }

    func startPolling() {
        pollTask?.cancel()
        pollTask = Task { [weak self] in
            while !Task.isCancelled {
                guard let self else { return }
                await self.pollStatus()
                try? await Task.sleep(for: self.pollInterval)
            }
        }
    }

    func pollStatus() async {
        guard let client, !statusInFlight else { return }
        statusInFlight = true
        defer {
            statusInFlight = false
            statusLoaded = true
        }
        do {
            let fresh = try await client.status()
            tracker.record(fresh)
            if reports != fresh { reports = fresh }
            throughput = tracker.samples
            statusError = nil
        } catch {
            statusError = error.localizedDescription
        }
    }
}
