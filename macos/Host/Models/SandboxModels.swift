import Foundation

// a box proj made in instabox, as `proj sandbox ls --json` lists it
struct SandboxBox: Decodable, Equatable, Identifiable, Sendable {
    let id: String
    var name: String
    var state: String
    var projectID: String
    var project: String
    var server: String

    private enum CodingKeys: String, CodingKey {
        case id, name, state, project, server
        case projectID = "project_id"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = c.text(.id)
        name = c.text(.name)
        state = c.text(.state)
        projectID = c.text(.projectID)
        project = c.text(.project)
        server = c.text(.server)
    }

    var isRunning: Bool { ["running", "ready", "started"].contains(state.lowercased()) }
    var isPaused: Bool { state.lowercased().hasPrefix("suspend") || state.lowercased() == "paused" }

    // the project name when this account knows it, else the id the box was tagged with
    var projectLabel: String { project.isEmpty ? projectID : project }
}

enum SandboxChoice: Sendable {
    case delete
    case pause
    case keep

    var flag: String {
        switch self {
        case .delete: "--delete"
        case .pause: "--pause"
        case .keep: "--keep"
        }
    }
}

struct SandboxKeyInfo: Equatable, Sendable {
    var source = ""
    var account = ""
    var sizes: [String] = []

    // `proj sandbox key status` prints `key: valid, from SOURCE`, `account: LOGIN (EMAIL)` and `allowed sizes: A; B`
    init(output: String) {
        for line in output.split(whereSeparator: \.isNewline) {
            if let value = Self.value(of: line, after: "key: valid, from ") {
                source = value
            } else if let value = Self.value(of: line, after: "account: ") {
                account = value
            } else if let value = Self.value(of: line, after: "allowed sizes: ") {
                sizes = value == "none listed" ? [] : value.split(separator: ";").map { $0.trimmingCharacters(in: .whitespaces) }
            }
        }
    }

    private static func value(of line: Substring, after prefix: String) -> String? {
        let text = line.trimmingCharacters(in: .whitespaces)
        guard text.hasPrefix(prefix) else { return nil }
        return String(text.dropFirst(prefix.count))
    }
}

enum SandboxKeyState: Equatable, Sendable {
    case absent
    case valid(SandboxKeyInfo)
}

// what the New Sandbox sheet collects; empty fields leave the CLI's own default in place
struct SandboxRequest: Equatable, Sendable {
    var project = ""
    var name = ""
    var mount = ""
    var startInMount = false
    var customSize = false
    var vcpus = 2
    var memoryMiB = 2048
    var autoSuspendMinutes = 0
    var maxRunMinutes = 0

    static let vcpuRange = 1...32
    static let memoryRange = 256...131_072

    private var trimmedName: String { name.trimmingCharacters(in: .whitespaces) }
    private var trimmedMount: String { mount.trimmingCharacters(in: .whitespaces) }

    var isValid: Bool {
        guard !project.isEmpty else { return false }
        guard !customSize || (Self.vcpuRange.contains(vcpus) && Self.memoryRange.contains(memoryMiB)) else { return false }
        return autoSuspendMinutes >= 0 && maxRunMinutes >= 0
    }

    var arguments: [String] {
        var arguments = ["sandbox", "up"]
        if !trimmedName.isEmpty { arguments += ["--name", trimmedName] }
        if !trimmedMount.isEmpty { arguments += ["--mount", trimmedMount] }
        if startInMount { arguments.append("--cd") }
        if customSize { arguments += ["--vcpus", String(vcpus), "--mem-mib", String(memoryMiB)] }
        if autoSuspendMinutes > 0 { arguments += ["--auto-suspend", String(autoSuspendMinutes * 60)] }
        if maxRunMinutes > 0 { arguments += ["--max-run", String(maxRunMinutes)] }
        return arguments + ["--", project]
    }
}
