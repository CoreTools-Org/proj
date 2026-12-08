import Foundation
import Observation

// a `proj host|join --no-tui` child that the app started and therefore owns: it can be commanded and must be stopped
@MainActor
@Observable
final class ManagedSession: Identifiable {
    enum Kind: Sendable {
        case host
        case join
    }

    enum Phase: Equatable {
        case starting
        case running
        case stopping
        case exited(Int32)
    }

    struct LogLine: Identifiable, Equatable {
        let id: Int
        let text: String
        let isError: Bool
    }

    let id = UUID()
    let kind: Kind
    let title: String
    let arguments: [String]

    private(set) var phase: Phase = .starting
    private(set) var report: SessionReport
    private(set) var log: [LogLine] = []
    private(set) var pid: Int32?
    private(set) var stoppedByUser = false

    @ObservationIgnored private var process: StreamingProcess?
    @ObservationIgnored private var nextLogID = 0
    @ObservationIgnored private var escalation: Task<Void, Never>?
    @ObservationIgnored var onExit: (@MainActor (ManagedSession) -> Void)?

    private static let logLimit = 200
    private static let graceBeforeTerminate: Duration = .seconds(5)
    private static let graceBeforeKill: Duration = .seconds(3)

    init(kind: Kind, title: String, arguments: [String]) {
        self.kind = kind
        self.title = title
        self.arguments = arguments
        report = SessionReport(role: kind == .host ? .host : .guest)
    }

    var isAlive: Bool {
        switch phase {
        case .starting, .running, .stopping: true
        case .exited: false
        }
    }

    var exitCode: Int32? {
        if case .exited(let code) = phase { code } else { nil }
    }

    var failed: Bool {
        guard let exitCode else { return false }
        return exitCode != 0 && !stoppedByUser
    }

    // what to show when the child died: its last error line, else its exit code
    var failureMessage: String? {
        guard failed, let exitCode else { return nil }
        return log.last(where: \.isError)?.text ?? "proj exited with code \(exitCode)."
    }

    func start(binary: URL) {
        let process = StreamingProcess(binary: binary, arguments: arguments)
        process.onLine = { [weak self] line, channel in
            self?.consume(line, channel: channel)
        }
        process.onExit = { [weak self] status in
            self?.didExit(status)
        }
        self.process = process
        do {
            try process.launch()
            pid = process.processIdentifier
        } catch {
            appendLog("Could not start proj: \(error.localizedDescription)", isError: true)
            phase = .exited(-1)
            onExit?(self)
        }
    }

    func send(_ command: String) {
        process?.writeLine(command)
    }

    // `quit` first, then SIGTERM, then SIGKILL, so a wedged mount never outlives the app
    func stop() {
        guard isAlive, phase != .stopping else { return }
        stoppedByUser = true
        phase = .stopping
        send("quit")
        escalation = Task { [weak self] in
            try? await Task.sleep(for: Self.graceBeforeTerminate)
            guard !Task.isCancelled, let self, self.isAlive else { return }
            self.process?.terminate()
            try? await Task.sleep(for: Self.graceBeforeKill)
            guard !Task.isCancelled, self.isAlive else { return }
            self.process?.forceKill()
        }
    }

    private func consume(_ line: String, channel: StreamingProcess.Channel) {
        guard channel == .output else {
            appendLog(line, isError: true)
            return
        }
        guard let record = StreamRecord(line: line) else {
            appendLog(line, isError: false)
            return
        }
        if record.kind == "error" {
            appendLog(record.fields.text("text"), isError: true)
            return
        }
        if phase == .starting { phase = .running }
        report.apply(record)
    }

    private func didExit(_ status: Int32) {
        escalation?.cancel()
        phase = .exited(status)
        onExit?(self)
    }

    private func appendLog(_ text: String, isError: Bool) {
        log.append(LogLine(id: nextLogID, text: text, isError: isError))
        nextLogID += 1
        if log.count > Self.logLimit { log.removeFirst(log.count - Self.logLimit) }
    }
}
