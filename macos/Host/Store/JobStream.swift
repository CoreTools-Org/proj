import Foundation
import Observation

// one `proj jobs logs -f --json` or `proj exec --json` child whose NDJSON events become a capped log
@MainActor
@Observable
final class JobStream {
    enum Phase: Equatable {
        case idle
        case running
        case finished
        case failed(String)
    }

    struct Line: Identifiable, Equatable {
        enum Kind: Equatable {
            case output
            case error
            case notice
        }

        let id: Int
        let text: String
        let kind: Kind
    }

    struct Exit: Equatable {
        var code: Int32?
        var signal: Int32?
        var reason: String
        var elapsedMs: UInt64

        var succeeded: Bool { signal == nil && code == 0 }

        var summary: String {
            var parts: [String] = []
            if let signal {
                parts.append("Ended by signal \(signal)")
            } else if let code {
                parts.append("Exited with code \(code)")
            } else {
                parts.append("Ended")
            }
            if !reason.isEmpty, reason != "normal" { parts.append(reason.replacingOccurrences(of: "-", with: " ")) }
            if elapsedMs > 0 { parts.append(Format.duration(milliseconds: elapsedMs)) }
            return parts.joined(separator: "  \u{00B7}  ")
        }
    }

    // the view keeps about this much output; older lines fall off the front
    static let lineLimit = 5_000
    static let characterLimit = 2_000_000

    let arguments: [String]

    private(set) var phase = Phase.idle
    private(set) var lines: [Line] = []
    private(set) var open: [Line] = []
    private(set) var reference: String?
    private(set) var exit: Exit?
    private(set) var droppedBytes: UInt64 = 0
    private(set) var trimmedLines = 0

    @ObservationIgnored private var process: StreamingProcess?
    @ObservationIgnored private var terminals: [JobEvent.Stream: TerminalLines] = [:]
    @ObservationIgnored private var nextID = 0
    @ObservationIgnored private var characters = 0
    @ObservationIgnored private var failure: String?
    @ObservationIgnored private var errorTail: [String] = []
    @ObservationIgnored private var stoppedByUser = false

    init(arguments: [String]) {
        self.arguments = arguments
    }

    var isRunning: Bool { phase == .running }

    var text: String {
        (lines + open).map(\.text).joined(separator: "\n")
    }

    func start(binary: URL) {
        guard phase == .idle else { return }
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
            phase = .running
        } catch {
            phase = .failed("Could not start proj: \(error.localizedDescription)")
        }
    }

    // ends the child, which only stops watching: a job on another machine is not touched
    func stop() {
        guard phase == .running else { return }
        stoppedByUser = true
        process?.terminate()
    }

    private func consume(_ line: String, channel: StreamingProcess.Channel) {
        guard channel == .output else {
            errorTail.append(line)
            if errorTail.count > 3 { errorTail.removeFirst() }
            return
        }
        guard let event = JobEvent(line: line) else { return }
        switch event {
        case .job(let machine, let job, _):
            reference = "\(machine):\(job)"
        case .output(let stream, _, let data):
            var terminal = terminals[stream] ?? TerminalLines()
            let done = terminal.push(data)
            let kind: Line.Kind = stream == .err ? .error : .output
            for text in done { append(text, kind: kind) }
            terminals[stream] = terminal
            refreshOpen()
        case .dropped(let bytes):
            droppedBytes += bytes
            append("\(Format.bytes(bytes)) of output were dropped before they could be read.", kind: .notice)
        case .exit(let code, let signal, let reason, let elapsed):
            flushOpen()
            exit = Exit(code: code, signal: signal, reason: reason, elapsedMs: elapsed)
        case .failure(_, let message):
            failure = message
        }
    }

    private func didExit(_ status: Int32) {
        flushOpen()
        if let failure {
            phase = .failed(failure)
        } else if exit != nil || reference != nil || stoppedByUser || status == 0 {
            phase = .finished
        } else {
            phase = .failed(errorTail.last ?? "proj exited with code \(status).")
        }
        process = nil
    }

    private func append(_ text: String, kind: Line.Kind) {
        lines.append(Line(id: nextID, text: text, kind: kind))
        nextID += 1
        characters += text.count
        while lines.count > Self.lineLimit || characters > Self.characterLimit, let first = lines.first {
            characters -= first.text.count
            lines.removeFirst()
            trimmedLines += 1
        }
    }

    private func refreshOpen() {
        open = JobEvent.Stream.allCases.compactMap { stream in
            guard let current = terminals[stream]?.current, !current.isEmpty else { return nil }
            return Line(id: -1 - (JobEvent.Stream.allCases.firstIndex(of: stream) ?? 0), text: current, kind: stream == .err ? .error : .output)
        }
    }

    private func flushOpen() {
        for (stream, terminal) in terminals where !terminal.current.isEmpty {
            append(terminal.current, kind: stream == .err ? .error : .output)
        }
        terminals = [:]
        open = []
    }
}

extension JobStream {
    // `jobs logs` replays what the target kept, then follows the job until it ends
    static func logs(of job: RemoteJob, project: String?) -> JobStream {
        var arguments = ["jobs", "logs", "-f", "--json"]
        if let project, !project.isEmpty { arguments.append("--project=\(project)") }
        return JobStream(arguments: arguments + ["--", job.reference])
    }

    static func run(_ request: RunRequest) -> JobStream {
        JobStream(arguments: request.arguments)
    }
}
