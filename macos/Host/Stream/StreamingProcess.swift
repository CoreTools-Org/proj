import Foundation

final class LineBuffer: @unchecked Sendable {
    private let lock = NSLock()
    private var pending = Data()

    func append(_ data: Data) -> [String] {
        lock.withLock {
            pending.append(data)
            var lines: [String] = []
            while let newline = pending.firstIndex(of: 0x0A) {
                lines.append(Self.text(pending[pending.startIndex..<newline]))
                pending.removeSubrange(pending.startIndex...newline)
            }
            return lines.filter { !$0.isEmpty }
        }
    }

    func flush() -> [String] {
        lock.withLock {
            defer { pending.removeAll() }
            let line = Self.text(pending[...])
            return line.isEmpty ? [] : [line]
        }
    }

    private static func text(_ bytes: Data) -> String {
        String(decoding: bytes, as: UTF8.self).trimmingCharacters(in: .whitespacesAndNewlines)
    }
}

// a long-running child whose stdout and stderr arrive as lines on the main actor and whose stdin takes commands
@MainActor
final class StreamingProcess {
    enum Channel: Sendable {
        case output
        case error
    }

    private let process = Process()
    private var input: FileHandle?
    private(set) var processIdentifier: Int32 = 0
    private(set) var isRunning = false

    var onLine: (@MainActor (String, Channel) -> Void)?
    var onExit: (@MainActor (Int32) -> Void)?

    init(binary: URL, arguments: [String]) {
        process.executableURL = binary
        process.arguments = arguments
        process.environment = ChildEnvironment.make()
        process.currentDirectoryURL = FileManager.default.homeDirectoryForCurrentUser
    }

    func launch() throws {
        let stdin = Pipe()
        let stdout = Pipe()
        let stderr = Pipe()
        process.standardInput = stdin
        process.standardOutput = stdout
        process.standardError = stderr
        attach(stdout.fileHandleForReading, channel: .output)
        attach(stderr.fileHandleForReading, channel: .error)
        process.terminationHandler = { [weak self] finished in
            let status = finished.terminationStatus
            DispatchQueue.main.async {
                MainActor.assumeIsolated { self?.finish(status) }
            }
        }
        do {
            try process.run()
        } catch {
            stdout.fileHandleForReading.readabilityHandler = nil
            stderr.fileHandleForReading.readabilityHandler = nil
            throw error
        }
        input = stdin.fileHandleForWriting
        processIdentifier = process.processIdentifier
        isRunning = true
    }

    func writeLine(_ text: String) {
        guard isRunning, let input else { return }
        try? input.write(contentsOf: Data((text + "\n").utf8))
    }

    func terminate() {
        guard isRunning else { return }
        process.terminate()
    }

    func forceKill() {
        guard isRunning else { return }
        kill(processIdentifier, SIGKILL)
    }

    private func attach(_ handle: FileHandle, channel: Channel) {
        let buffer = LineBuffer()
        handle.readabilityHandler = { [weak self] file in
            let data = file.availableData
            let lines: [String]
            if data.isEmpty {
                file.readabilityHandler = nil
                lines = buffer.flush()
            } else {
                lines = buffer.append(data)
            }
            guard !lines.isEmpty else { return }
            DispatchQueue.main.async {
                MainActor.assumeIsolated {
                    guard let self else { return }
                    for line in lines { self.onLine?(line, channel) }
                }
            }
        }
    }

    private func finish(_ status: Int32) {
        guard isRunning else { return }
        isRunning = false
        try? input?.close()
        input = nil
        onExit?(status)
    }
}
