import Foundation

// every call is one `proj` invocation; the CLI owns all logic and all traffic to proj cloud
struct ProjClient: Sendable {
    enum Timeout {
        static let quick: TimeInterval = 8
        static let network: TimeInterval = 25
        static let slow: TimeInterval = 45
        static let provision: TimeInterval = 900
        // the host calls the cloud before it answers, for up to a minute
        static let lifecycle: TimeInterval = 75
    }

    // exit codes that still carry a usable JSON body
    private static let notRunning: Int32 = 5
    private static let doctorFailed: Int32 = 3
    private static let updateAvailable: Int32 = 10
    private static let noMatch: Int32 = 6

    let binary: URL

    func execute(_ arguments: [String], input: Data? = nil, timeout: TimeInterval) async throws -> ProcessResult {
        let result = await ProcessRunner.run(binary: binary, arguments: arguments, input: input, timeout: timeout)
        let command = arguments.first ?? ""
        if let launchError = result.launchError { throw CliError.launchFailed(launchError) }
        if result.timedOut { throw CliError.timedOut(command: command) }
        return result
    }

    @discardableResult
    func perform(_ arguments: [String], input: Data? = nil, timeout: TimeInterval = Timeout.network) async throws -> String {
        let result = try await execute(arguments, input: input, timeout: timeout)
        guard result.status == 0 else {
            throw CliError.failed(code: result.status, message: result.failureText)
        }
        return result.output
    }

    func json<Value: Decodable & Sendable>(
        _ type: Value.Type,
        _ arguments: [String],
        timeout: TimeInterval,
        accepting codes: Set<Int32> = [0]
    ) async throws -> Value {
        let result = try await execute(arguments, timeout: timeout)
        guard codes.contains(result.status) else {
            throw CliError.failed(code: result.status, message: result.failureText)
        }
        do {
            return try JSONDecoder().decode(Value.self, from: result.stdout)
        } catch {
            throw CliError.malformed(command: arguments.first ?? "", detail: error.localizedDescription)
        }
    }

    func version() async -> String? {
        guard let result = try? await execute(["--version"], timeout: Timeout.quick), result.status == 0 else { return nil }
        let text = result.output.trimmingCharacters(in: .whitespacesAndNewlines)
        return text.split(separator: " ").last.map(String.init)
    }

    // `update --check` exits 10 when a newer release exists, with the same JSON body as exit 0
    func updateCheck() async throws -> UpdateCheck {
        let result = try await execute(["update", "--check", "--json"], timeout: Timeout.network)
        guard result.status == 0 || result.status == Self.updateAvailable else {
            throw CliError.failed(code: result.status, message: result.failureText)
        }
        do {
            var check = try JSONDecoder().decode(UpdateCheck.self, from: result.stdout)
            if result.status == Self.updateAvailable { check.available = true }
            return check
        } catch {
            throw CliError.malformed(command: "update", detail: error.localizedDescription)
        }
    }

    // a signed-out machine makes `whoami` exit non-zero; that is a state, not a failure
    func whoami() async throws -> AccountState {
        let result = try await execute(["whoami", "--json"], timeout: Timeout.network)
        guard result.status == 0 else { return .signedOut(detail: result.failureText) }
        do {
            return .signedIn(try JSONDecoder().decode(Account.self, from: result.stdout))
        } catch {
            throw CliError.malformed(command: "whoami", detail: error.localizedDescription)
        }
    }

    func projects() async throws -> [CloudProject] {
        try await json([Lossy<CloudProject>].self, ["projects", "--json"], timeout: Timeout.network).compactMap(\.value)
    }

    func machines() async throws -> [Machine] {
        try await json([Lossy<Machine>].self, ["machines", "--json"], timeout: Timeout.network).compactMap(\.value)
    }

    func links() async throws -> [DirectoryLink] {
        try await json([Lossy<DirectoryLink>].self, ["links", "--json"], timeout: Timeout.quick).compactMap(\.value)
    }

    func doctor() async throws -> [DoctorCheck] {
        try await json([Lossy<DoctorCheck>].self, ["doctor", "--json"], timeout: Timeout.slow, accepting: [0, Self.doctorFailed]).compactMap(\.value)
    }

    // a running lan host also serves as a relay project, or stops doing so; its lan guests stay connected
    func hostOnline(root: String) async throws {
        try await perform(["host", "--upgrade", root], timeout: Timeout.lifecycle)
    }

    func hostOffline(root: String) async throws {
        try await perform(["host", "--offline", root], timeout: Timeout.lifecycle)
    }

    func status() async throws -> [SessionReport] {
        try await json([Lossy<SessionReport>].self, ["status", "--json"], timeout: Timeout.quick, accepting: [0, Self.notRunning]).compactMap(\.value)
    }

    func configList() async throws -> [ConfigEntry] {
        try await json([Lossy<ConfigEntry>].self, ["config", "list", "--json"], timeout: Timeout.quick).compactMap(\.value)
    }

    func configSet(_ key: String, _ value: String) async throws {
        try await perform(["config", "set", key, value], timeout: Timeout.quick)
    }

    func configUnset(_ key: String) async throws {
        try await perform(["config", "unset", key], timeout: Timeout.quick)
    }

    func configPath() async throws -> String {
        try await perform(["config", "path"], timeout: Timeout.quick).trimmingCharacters(in: .whitespacesAndNewlines)
    }

    func logout() async throws {
        try await perform(["logout"])
    }

    func createProject(name: String, relay: Bool) async throws {
        try await perform(["cloud", "create"] + (relay ? ["--relay"] : []) + ["--", name])
    }

    func deleteProject(name: String) async throws {
        try await perform(["cloud", "delete", "--yes", "--", name])
    }

    func link(project: String, path: String) async throws {
        try await perform(["link", "--", project, path], timeout: Timeout.network)
    }

    func unlink(path: String) async throws {
        try await perform(["unlink", "--", path], timeout: Timeout.quick)
    }

    func revokeMachine(id: String) async throws {
        try await perform(["machines", "revoke", "--", id])
    }

    func sandboxes() async throws -> [SandboxBox] {
        try await json([Lossy<SandboxBox>].self, ["sandbox", "ls", "--json"], timeout: Timeout.network).compactMap(\.value)
    }

    // exit 6 means no key is stored; any other failure (a rejected key, no network) surfaces as an error
    func sandboxKeyStatus() async throws -> SandboxKeyState {
        let result = try await execute(["sandbox", "key", "status"], timeout: Timeout.network)
        if result.status == Self.noMatch { return .absent }
        guard result.status == 0 else {
            throw CliError.failed(code: result.status, message: result.failureText)
        }
        return .valid(SandboxKeyInfo(output: result.output))
    }

    // the key goes to the CLI on stdin so it never appears in a process listing
    func sandboxKeySet(_ key: String) async throws {
        try await perform(["sandbox", "key", "set"], input: Data((key + "\n").utf8), timeout: Timeout.network)
    }

    func sandboxKeyRemove() async throws {
        try await perform(["sandbox", "key", "rm"], timeout: Timeout.quick)
    }

    func sandboxOptions() async throws -> SandboxOptions {
        try await json(SandboxOptions.self, ["sandbox", "options", "--json"], timeout: Timeout.network)
    }

    func sandboxUp(_ request: SandboxRequest) async throws {
        try await perform(request.arguments, timeout: Timeout.provision)
    }

    func sandboxDown(name: String, choice: SandboxChoice) async throws {
        try await perform(["sandbox", "down", choice.flag, "--yes", "--", name], timeout: Timeout.slow)
    }
}
