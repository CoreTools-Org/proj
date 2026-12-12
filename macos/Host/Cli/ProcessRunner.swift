import Foundation

struct ProcessResult: Sendable {
    let status: Int32
    let stdout: Data
    let stderr: Data
    let timedOut: Bool
    let launchError: String?

    var output: String { String(decoding: stdout, as: UTF8.self) }

    // the last few lines of stderr, which is where the CLI explains a failure
    var failureText: String {
        let text = Self.tail(of: stderr, lines: 3)
        return text.isEmpty ? "proj exited with code \(status)" : text
    }

    // stderr first, since that is where tools explain a failure; stdout when it is empty
    func errorTail(lines: Int) -> String {
        let text = Self.tail(of: stderr, lines: lines)
        return text.isEmpty ? Self.tail(of: stdout, lines: lines) : text
    }

    private static func tail(of data: Data, lines count: Int) -> String {
        String(decoding: data, as: UTF8.self)
            .split(whereSeparator: \.isNewline)
            .map { $0.trimmingCharacters(in: .whitespaces) }
            .filter { !$0.isEmpty }
            .suffix(count)
            .joined(separator: "\n")
    }
}

private final class Collector: @unchecked Sendable {
    var data = Data()
}

// one process off the main actor, with a deadline; a hung process is terminated, then killed
private final class OneShot: @unchecked Sendable {
    private let process = Process()
    private let timeout: TimeInterval
    private let input: Data?
    private let lock = NSLock()
    private var didTimeOut = false

    private static let killGrace: TimeInterval = 2

    init(binary: URL, arguments: [String], input: Data?, timeout: TimeInterval) {
        self.timeout = timeout
        self.input = input
        process.executableURL = binary
        process.arguments = arguments
        process.environment = ChildEnvironment.make()
        process.currentDirectoryURL = FileManager.default.homeDirectoryForCurrentUser
    }

    func run() -> ProcessResult {
        let stdout = Pipe()
        let stderr = Pipe()
        let stdin = input.map { _ in Pipe() }
        process.standardInput = stdin ?? FileHandle.nullDevice
        process.standardOutput = stdout
        process.standardError = stderr
        do {
            try process.run()
        } catch {
            return ProcessResult(status: -1, stdout: Data(), stderr: Data(), timedOut: false, launchError: error.localizedDescription)
        }

        if let input, let stdin {
            let handle = stdin.fileHandleForWriting
            DispatchQueue.global(qos: .userInitiated).async {
                try? handle.write(contentsOf: input)
                try? handle.close()
            }
        }

        let group = DispatchGroup()
        let out = Collector()
        let err = Collector()
        let outHandle = stdout.fileHandleForReading
        let errHandle = stderr.fileHandleForReading
        group.enter()
        DispatchQueue.global(qos: .userInitiated).async {
            out.data = outHandle.readDataToEndOfFile()
            group.leave()
        }
        group.enter()
        DispatchQueue.global(qos: .userInitiated).async {
            err.data = errHandle.readDataToEndOfFile()
            group.leave()
        }

        let deadline = DispatchWorkItem { [self] in expire() }
        DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + timeout, execute: deadline)
        process.waitUntilExit()
        deadline.cancel()
        group.wait()

        let timedOut = lock.withLock { didTimeOut }
        return ProcessResult(status: process.terminationStatus, stdout: out.data, stderr: err.data, timedOut: timedOut, launchError: nil)
    }

    private func expire() {
        guard process.isRunning else { return }
        lock.withLock { didTimeOut = true }
        process.terminate()
        let pid = process.processIdentifier
        DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + Self.killGrace) { [self] in
            if process.isRunning { kill(pid, SIGKILL) }
        }
    }
}

enum ProcessRunner {
    // `input` is written to the child's stdin and closed; nil gives it an empty stdin
    static func run(binary: URL, arguments: [String], input: Data? = nil, timeout: TimeInterval) async -> ProcessResult {
        await withCheckedContinuation { continuation in
            DispatchQueue.global(qos: .userInitiated).async {
                continuation.resume(returning: OneShot(binary: binary, arguments: arguments, input: input, timeout: timeout).run())
            }
        }
    }
}
