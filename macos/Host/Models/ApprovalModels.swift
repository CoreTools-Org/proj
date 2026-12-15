import Foundation

// a command another machine wants to run here: the `exec_request` record of a session's line protocol
struct ExecRequest: FieldDecodable, Equatable, Identifiable, Sendable {
    init(from decoder: Decoder) throws {
        self.init(fields: try FieldBag(from: decoder).fields)
    }

    var id: Int
    var caller: String
    var fpr: String
    var role: String
    var command: Command
    var cwd: String
    var pty: Bool
    // the caller can send the job input while it runs
    var stdin: Bool
    var env: [String]
    var limits: String
    var expiresMs: UInt64
    // the session cut the request on its way here, so it can be allowed but never remembered
    var truncated: Bool

    // the command as the card shows it: whole when short, else its start and end around what is left out
    struct Shown: Equatable, Sendable {
        var head: String
        var hiddenBytes: Int
        var tail: String
    }

    static let shownBytes = 480

    enum Command: Equatable, Sendable {
        case argv([String])
        case shell(String)

        // the whole command as one wrapped block, with invisible characters spelled out
        var display: String {
            switch self {
            case .argv(let words): CommandText.visible(CommandText.display(words))
            case .shell(let line): CommandText.visible(line)
            }
        }

        var kind: String {
            switch self {
            case .argv(let words): words.count == 1 ? "1 argument" : "\(words.count) arguments"
            case .shell: "Shell string"
            }
        }
    }

    init(fields: Fields) {
        id = fields.int("id")
        caller = fields.text("caller")
        fpr = fields.text("fpr")
        role = fields.text("role")
        let raw = fields.text("argv")
        if fields["shell"] == "1" {
            command = .shell(raw)
        } else if let words = try? JSONDecoder().decode([String].self, from: Data(raw.utf8)) {
            command = .argv(words)
        } else {
            command = .shell(raw)
        }
        cwd = fields.text("cwd")
        pty = fields["pty"] == "1"
        stdin = fields["stdin"] == "1"
        env = fields.text("env").split(separator: ",").map(String.init)
        limits = fields.text("limits")
        expiresMs = fields.number("expires_ms")
        truncated = fields["truncated"] == "1"
    }

    static func shown(_ text: String, max: Int = shownBytes) -> Shown {
        let total = text.utf8.count
        guard total > max else { return Shown(head: text, hiddenBytes: 0, tail: "") }
        let half = max / 2
        var head = ""
        var headBytes = 0
        for ch in text {
            let n = String(ch).utf8.count
            if headBytes + n > half { break }
            head.append(ch)
            headBytes += n
        }
        var tail: [Character] = []
        var tailBytes = 0
        for ch in text.reversed() {
            let n = String(ch).utf8.count
            if tailBytes + n > half { break }
            tail.append(ch)
            tailBytes += n
        }
        return Shown(head: head, hiddenBytes: total - headBytes - tailBytes, tail: String(tail.reversed()))
    }

    var shown: Shown { Self.shown(command.display) }

    // remembering writes the command into the policy, so every byte of it must have been on screen
    var canRemember: Bool { !truncated && shown.hiddenBytes == 0 }

    var rememberOffReason: String? {
        if truncated { return "Remember is off: the session cut this request before it reached this Mac." }
        let hidden = shown.hiddenBytes
        if hidden > 0 { return "Remember is off: \(hidden) bytes of the command are not shown here." }
        return nil
    }

    var callerName: String { caller.isEmpty ? "A machine" : CommandText.visible(caller) }
    var deadline: Date? { expiresMs > 0 ? Date(timeIntervalSince1970: TimeInterval(expiresMs) / 1_000) : nil }
}

// a code compare with another machine of the project: a `pairing` record with `ask=peer`
struct PeerAsk: FieldDecodable, Equatable, Identifiable, Sendable {
    init(from decoder: Decoder) throws {
        self.init(fields: try FieldBag(from: decoder).fields)
    }

    var id: Int
    var name: String
    var sas: String
    var fpr: String
    var role: String
    var incoming: Bool
    var expiresMs: UInt64
    var machine: String
    var os: String
    var arch: String
    var ephemeral: Bool
    var sandbox: Bool
    var project: String
    // the name came from the server's roster, not from a name this Mac stored
    var unverified: Bool
    // how this Mac approved the machine earlier: "local", "vouch" or "sas"; empty when it never did
    var via: String

    init(fields: Fields) {
        id = fields.int("peer")
        name = fields.text("name")
        sas = fields.text("sas")
        fpr = fields.text("fpr")
        role = fields.text("role")
        incoming = fields["dir"] != "out"
        expiresMs = fields.number("expires_ms")
        machine = fields.text("machine")
        os = fields.text("os")
        arch = fields.text("arch")
        ephemeral = Self.flag(fields, "ephemeral")
        sandbox = Self.flag(fields, "sandbox")
        project = fields.text("project")
        unverified = Self.flag(fields, "unverified")
        via = fields.text("via")
    }

    // a stream line writes flags as 1 or 0, the JSON report as true or false
    private static func flag(_ fields: Fields, _ key: String) -> Bool {
        fields[key] == "1" || fields.flag(key)
    }

    var displayName: String { name.isEmpty ? "A machine" : CommandText.visible(name) }
    var deadline: Date? { expiresMs > 0 ? Date(timeIntervalSince1970: TimeInterval(expiresMs) / 1_000) : nil }

    var machineID: String { CommandText.visible(machine) }
    var projectName: String { CommandText.visible(project) }

    var platform: String {
        [Self.osName(os), Self.archName(arch)].filter { !$0.isEmpty }.joined(separator: " ")
    }

    // what the machine is, in the words of the card: nil when the report says nothing about it
    var kind: String? {
        if sandbox { return "Sandbox box" }
        if ephemeral { return "Temporary machine" }
        return machine.isEmpty && platform.isEmpty ? nil : "Machine"
    }

    // the name with its platform and kind in brackets, as the sentence of the card puts it
    var described: String {
        var traits = [platform].filter { !$0.isEmpty }
        if sandbox {
            traits.append("sandbox")
        } else if ephemeral {
            traits.append("temporary")
        }
        return traits.isEmpty ? displayName : "\(displayName) (\(traits.joined(separator: ", ")))"
    }

    var summary: String {
        if incoming {
            let place = project.isEmpty ? "this Mac" : "\(projectName) on this Mac"
            return "\(described) wants to connect to \(place)"
        }
        let purpose = project.isEmpty ? "" : " for \(projectName)"
        return "This Mac is connecting to \(described)\(purpose)"
    }

    // only an outgoing ask can follow an earlier approval
    var approvedEarlier: String? {
        guard !incoming, !via.isEmpty else { return nil }
        switch via {
        case "local": return "You approved this machine earlier (from this Mac)."
        case "vouch": return "You approved this machine earlier (another machine vouched for it)."
        case "sas": return "You approved this machine earlier (by comparing a code)."
        default: return "You approved this machine earlier."
        }
    }

    private static func osName(_ os: String) -> String {
        switch os.lowercased() {
        case "": ""
        case "linux": "Linux"
        case "macos", "darwin": "macOS"
        case "windows": "Windows"
        case "freebsd": "FreeBSD"
        case "openbsd": "OpenBSD"
        case "netbsd": "NetBSD"
        case "android": "Android"
        case "ios": "iOS"
        default: CommandText.visible(os)
        }
    }

    private static func archName(_ arch: String) -> String {
        switch arch.lowercased() {
        case "": ""
        case "x86_64", "amd64": "x86_64"
        case "aarch64", "arm64": "arm64"
        case "x86", "i386", "i686": "x86"
        default: CommandText.visible(arch)
        }
    }
}

// what this machine's node does for others right now: the `remote` record
struct RemoteCounts: FieldDecodable, Equatable, Sendable {
    init(from decoder: Decoder) throws {
        self.init(fields: try FieldBag(from: decoder).fields)
    }

    var jobs: Int = 0
    var incoming: Int = 0
    var outgoing: Int = 0

    init() {}

    init(fields: Fields) {
        jobs = fields.int("jobs")
        incoming = fields.int("incoming")
        outgoing = fields.int("outgoing")
    }

    var isIdle: Bool { jobs == 0 && incoming == 0 && outgoing == 0 }
}

// the answers a session's stdin takes, exactly as `proj host --no-tui` documents them
enum ApprovalAnswer: Sendable {
    case allowOnce
    case allowAndRemember
    case reject
    case rejectAndDeny
    case accept(role: String)
    case refuse

    func command(for id: Int) -> String {
        switch self {
        case .allowOnce: "exec allow \(id)"
        case .allowAndRemember: "exec allow \(id) remember"
        case .reject: "exec deny \(id)"
        case .rejectAndDeny: "exec deny \(id) forever"
        case .accept(let role): "accept \(id) \(role)"
        case .refuse: "reject \(id)"
        }
    }
}

// one question waiting for the user, with the session that asked it
struct PendingApproval: Identifiable, Equatable {
    enum Question: Equatable {
        case exec(ExecRequest)
        case peer(PeerAsk)
    }

    let sessionID: UUID
    let sessionTitle: String
    let question: Question

    var id: String {
        switch question {
        case .exec(let request): "\(sessionID)/exec/\(request.id)"
        case .peer(let ask): "\(sessionID)/peer/\(ask.id)"
        }
    }

    var deadline: Date? {
        switch question {
        case .exec(let request): request.deadline
        case .peer(let ask): ask.deadline
        }
    }
}
