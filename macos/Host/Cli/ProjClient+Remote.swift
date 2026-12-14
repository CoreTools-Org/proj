import Foundation

// where a project's shared files go when they are downloaded
enum SharedDestination: Sendable {
    case downloads
    case temporary

    var flag: String {
        switch self {
        case .downloads: "--downloads"
        case .temporary: "--tmp"
        }
    }
}

enum SharedKeep: Equatable, Sendable {
    case project
    case temporary
    case duration(String)

    var arguments: [String] {
        switch self {
        case .project: []
        case .temporary: ["--tmp"]
        case .duration(let text): ["--keep=\(text)"]
        }
    }
}

// a command to start on another machine of the project
struct RunRequest: Equatable, Sendable {
    var machine: String
    var project: String?
    var argv: [String]
    var cwd = ""
    var detach = true

    var isValid: Bool { !argv.isEmpty && !machine.isEmpty }

    var arguments: [String] {
        var arguments = ["exec", "--on", machine, "--json"]
        if detach { arguments.append("-d") }
        if let project { arguments.append("--project=\(project)") }
        let directory = cwd.trimmingCharacters(in: .whitespaces)
        if !directory.isEmpty { arguments.append("--cwd=\(directory)") }
        return arguments + ["--"] + argv
    }
}

extension ProjClient {
    enum RemoteTimeout {
        static let approval: TimeInterval = 150
        static let transfer: TimeInterval = 3_600
        static let wait: TimeInterval = 330
    }

    // `--project` names the session or cloud project; without it the CLI looks around its working directory, which is no project here
    private func scoped(_ arguments: [String], project: String?) -> [String] {
        guard let project, !project.isEmpty else { return arguments }
        return arguments + ["--project=\(project)"]
    }

    func machinesLive(project: String?) async throws -> LiveView {
        try await json(LiveView.self, scoped(["machines", "live", "--json"], project: project), timeout: Timeout.network)
    }

    func machineInventory(machine: String, project: String?) async throws -> MachineInventory {
        try await json(MachineInventory.self, scoped(["machines", "show", "--json"], project: project) + ["--", machine], timeout: Timeout.network)
    }

    func jobs(project: String?) async throws -> [RemoteJob] {
        try await json([Lossy<RemoteJob>].self, scoped(["jobs", "--all", "--json"], project: project), timeout: Timeout.network).compactMap(\.value)
    }

    func killJob(_ reference: String, project: String?) async throws {
        try await perform(scoped(["jobs", "kill"], project: project) + ["--", reference], timeout: Timeout.network)
    }

    func signalJob(_ reference: String, signal: String, project: String?) async throws {
        try await perform(scoped(["jobs", "signal"], project: project) + ["--", reference, signal], timeout: Timeout.network)
    }

    func forgetJob(_ reference: String, project: String?) async throws {
        try await perform(scoped(["jobs", "forget"], project: project) + ["--", reference], timeout: Timeout.network)
    }

    // the exit code of `jobs wait` is the job's own, so any status that carries an exit event is an answer
    func waitForJob(_ reference: String, project: String?) async throws -> JobEvent {
        let arguments = scoped(["jobs", "wait", "--json", "--timeout=5m"], project: project) + ["--", reference]
        let result = try await execute(arguments, timeout: RemoteTimeout.wait)
        for line in result.output.split(whereSeparator: \.isNewline) {
            switch JobEvent(line: String(line)) {
            case .exit(let code, let signal, let reason, let elapsed)?:
                return .exit(code: code, signal: signal, reason: reason, elapsedMs: elapsed)
            case .failure(_, let message)?:
                throw CliError.failed(code: result.status, message: message)
            default:
                continue
            }
        }
        throw CliError.failed(code: result.status, message: result.status == 124 ? "The job is still running." : result.failureText)
    }

    func sharedFiles(project: String?) async throws -> [SharedFile] {
        try await json([Lossy<SharedFile>].self, scoped(["shared", "ls", "--json"], project: project), timeout: Timeout.network).compactMap(\.value)
    }

    func sharedUsage(project: String?) async throws -> SharedUsage {
        try await json(SharedUsage.self, scoped(["shared", "usage", "--json"], project: project), timeout: Timeout.network)
    }

    func putShared(file: URL, name: String?, keep: SharedKeep, project: String?) async throws {
        var arguments = scoped(["shared", "put", "--json"], project: project) + keep.arguments
        if let name, !name.isEmpty { arguments.append("--name=\(name)") }
        try await perform(arguments + ["--", file.path], timeout: RemoteTimeout.transfer)
    }

    // the CLI prints the final path of the downloaded file
    func getShared(id: String, destination: SharedDestination, project: String?) async throws -> String {
        let arguments = scoped(["shared", "get", destination.flag, "--json"], project: project) + ["--", id]
        return try await json(PathAnswer.self, arguments, timeout: RemoteTimeout.transfer).path
    }

    func removeShared(id: String, project: String?) async throws {
        try await perform(scoped(["shared", "rm"], project: project) + ["--", id], timeout: Timeout.network)
    }

    func execPolicy() async throws -> ExecPolicy {
        try await json(ExecPolicy.self, ["exec", "policy", "show", "--json"], timeout: Timeout.quick)
    }

    func setExecMode(_ mode: ExecMode, caller: String? = nil) async throws {
        var arguments = ["exec", "policy", "mode"]
        if let caller { arguments.append("--caller=\(caller)") }
        try await perform(arguments + ["--", mode.rawValue], timeout: Timeout.quick)
    }

    func allowCommand(_ pattern: String, caller: String) async throws {
        try await perform(["exec", "policy", "allow", "--", caller, pattern], timeout: Timeout.quick)
    }

    func denyCommand(_ pattern: String, caller: String) async throws {
        try await perform(["exec", "policy", "deny", "--", caller, pattern], timeout: Timeout.quick)
    }

    func allowShell(_ line: String, caller: String) async throws {
        try await perform(["exec", "policy", "shell", "--", caller, line], timeout: Timeout.quick)
    }

    // without a pattern the caller's whole entry goes
    func removePolicy(caller: String, pattern: String? = nil) async throws {
        try await perform(["exec", "policy", "rm", "--", caller] + (pattern.map { [$0] } ?? []), timeout: Timeout.quick)
    }

    func execAudit(tail: Int) async throws -> [AuditEntry] {
        try await json([Lossy<AuditEntry>].self, ["exec", "policy", "audit", "--tail", String(tail), "--json"], timeout: Timeout.quick).compactMap(\.value)
    }
}
