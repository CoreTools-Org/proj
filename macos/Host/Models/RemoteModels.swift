import Foundation

extension KeyedDecodingContainer {
    func value<Value: Decodable>(_ type: Value.Type, _ key: Key) -> Value? {
        try? decodeIfPresent(type, forKey: key)
    }

    func words(_ key: Key) -> [String] {
        (try? decodeIfPresent([String].self, forKey: key)) ?? []
    }
}

// the project a `proj machines live --json` answer is about
struct LiveProject: Decodable, Equatable, Sendable {
    var id: String
    var name: String?
    var mode: String

    private enum CodingKeys: String, CodingKey { case id, name, mode }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = c.text(.id)
        name = c.optionalText(.name)
        mode = c.text(.mode)
    }

    var title: String { name ?? id }
}

struct ExecAccess: Decodable, Equatable, Sendable {
    var mode: String?
    var you: Bool

    private enum CodingKeys: String, CodingKey { case mode, you }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        mode = c.optionalText(.mode)
        you = c.flag(.you)
    }

    init(mode: String? = nil, you: Bool = false) {
        self.mode = mode
        self.you = you
    }
}

// one machine of the project that is online now, with its beacon
struct LiveNode: Decodable, Equatable, Identifiable, Sendable {
    var machineID: String
    var name: String
    var fpr: String
    var isSelf: Bool
    var role: String
    var os: String
    var arch: String
    var cpus: UInt32?
    var load1: Double?
    var cpuFree: Double?
    var memTotal: UInt64?
    var memAvail: UInt64?
    var jobsRunning: UInt32?
    var jobsMax: UInt32?
    var exec: ExecAccess
    var pty: Bool
    var ephemeral: Bool
    var sandbox: Bool
    var via: String
    var seenMsAgo: UInt64?
    var stale: Bool

    var id: String { machineID }

    private enum CodingKeys: String, CodingKey {
        case name, fpr, role, os, arch, cpus, load1, exec, pty, ephemeral, sandbox, via, stale
        case machineID = "machine_id"
        case isSelf = "self"
        case cpuFree = "cpu_free"
        case memTotal = "mem_total"
        case memAvail = "mem_avail"
        case jobsRunning = "jobs_running"
        case jobsMax = "jobs_max"
        case seenMsAgo = "seen_ms_ago"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        machineID = c.text(.machineID)
        name = c.text(.name)
        fpr = c.text(.fpr)
        isSelf = c.flag(.isSelf)
        role = c.text(.role)
        os = c.text(.os)
        arch = c.text(.arch)
        cpus = c.value(UInt32.self, .cpus)
        load1 = c.value(Double.self, .load1)
        cpuFree = c.value(Double.self, .cpuFree)
        memTotal = c.value(UInt64.self, .memTotal)
        memAvail = c.value(UInt64.self, .memAvail)
        jobsRunning = c.value(UInt32.self, .jobsRunning)
        jobsMax = c.value(UInt32.self, .jobsMax)
        exec = c.value(ExecAccess.self, .exec) ?? ExecAccess()
        pty = c.flag(.pty)
        ephemeral = c.flag(.ephemeral)
        sandbox = c.flag(.sandbox)
        via = c.text(.via)
        seenMsAgo = c.value(UInt64.self, .seenMsAgo)
        stale = c.flag(.stale)
    }

    var displayName: String { name.isEmpty ? machineID : name }

    // the target decides in the end; this is whether asking can succeed at all
    var canRunHere: Bool {
        !isSelf && !stale && exec.you && exec.mode != "off"
    }

    var memFraction: Double? {
        guard let memTotal, let memAvail, memTotal > 0 else { return nil }
        return 1 - min(Double(memAvail) / Double(memTotal), 1)
    }

    var cpuBusyFraction: Double? {
        guard let cpus, cpus > 0, let cpuFree else { return nil }
        return 1 - min(max(cpuFree / Double(cpus), 0), 1)
    }
}

struct LiveView: Decodable, Equatable, Sendable {
    var project: LiveProject
    var nodes: [LiveNode]

    private enum CodingKeys: String, CodingKey { case project, nodes }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        project = try c.decode(LiveProject.self, forKey: .project)
        nodes = c.lossyList(LiveNode.self, forKey: .nodes)
    }
}

struct MachineCaps: Decodable, Equatable, Sendable {
    var exec: Bool
    var pty: Bool
    var shared: Bool
    var memLimit: Bool

    private enum CodingKeys: String, CodingKey {
        case exec, pty, shared
        case memLimit = "mem_limit"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        exec = c.flag(.exec)
        pty = c.flag(.pty)
        shared = c.flag(.shared)
        memLimit = c.flag(.memLimit)
    }
}

// what one machine reports about itself over an end-to-end session: `proj machines show M --json`
struct MachineInventory: Decodable, Equatable, Sendable {
    var machineID: String
    var name: String
    var fpr: String
    var os: String
    var arch: String
    var caps: MachineCaps
    var cpus: UInt32
    var load1: Double
    var cpuFree: Double
    var memTotal: UInt64
    var memAvail: UInt64
    var jobsRunning: UInt32
    var jobsMax: UInt32
    var execMode: String
    var version: String

    private enum CodingKeys: String, CodingKey {
        case name, fpr, os, arch, caps, cpus, load1, version
        case machineID = "machine_id"
        case cpuFree = "cpu_free"
        case memTotal = "mem_total"
        case memAvail = "mem_avail"
        case jobsRunning = "jobs_running"
        case jobsMax = "jobs_max"
        case execMode = "exec_mode"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        machineID = c.text(.machineID)
        name = c.text(.name)
        fpr = c.text(.fpr)
        os = c.text(.os)
        arch = c.text(.arch)
        caps = try c.decode(MachineCaps.self, forKey: .caps)
        cpus = c.value(UInt32.self, .cpus) ?? 0
        load1 = c.value(Double.self, .load1) ?? 0
        cpuFree = c.value(Double.self, .cpuFree) ?? 0
        memTotal = c.number(.memTotal)
        memAvail = c.number(.memAvail)
        jobsRunning = c.value(UInt32.self, .jobsRunning) ?? 0
        jobsMax = c.value(UInt32.self, .jobsMax) ?? 0
        execMode = c.text(.execMode)
        version = c.text(.version)
    }
}

// a job as `proj jobs --json` lists it
struct RemoteJob: Decodable, Equatable, Identifiable, Sendable {
    var machine: String
    var name: String
    var job: String
    var cmd: String
    var label: String?
    var caller: String
    var state: String
    var code: Int32?
    var signal: Int32?
    var reason: String?
    var elapsedMs: UInt64?
    var createdMs: UInt64
    var pty: Bool
    var first: UInt64
    var end: UInt64

    private enum CodingKeys: String, CodingKey {
        case machine, name, job, cmd, label, caller, state, code, signal, reason, pty, first, end
        case elapsedMs = "elapsed_ms"
        case createdMs = "created_ms"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        machine = c.text(.machine)
        name = c.text(.name)
        job = c.text(.job)
        cmd = c.text(.cmd)
        label = c.optionalText(.label)
        caller = c.text(.caller)
        state = c.text(.state)
        code = c.value(Int32.self, .code)
        signal = c.value(Int32.self, .signal)
        reason = c.optionalText(.reason)
        elapsedMs = c.value(UInt64.self, .elapsedMs)
        createdMs = c.number(.createdMs)
        pty = c.flag(.pty)
        first = c.number(.first)
        end = c.number(.end)
    }

    var id: String { reference }

    // the form every `proj jobs` command takes
    var reference: String { "\(machine):\(job)" }

    var isRunning: Bool { state == "pending" || state == "running" }
    var isFinished: Bool { state == "exited" }
    var startedAt: Date { Date(timeIntervalSince1970: TimeInterval(createdMs) / 1_000) }
    var machineName: String { name.isEmpty ? machine : name }

    var commandPreview: String {
        label ?? CommandText.display(fromJSONArray: cmd)
    }

    var exitText: String? {
        if let signal { return "signal \(signal)" }
        if let code { return "exit \(code)" }
        return nil
    }

    var succeeded: Bool { isFinished && signal == nil && code == 0 }
}

// one shared file as `proj shared ls --json` lists it; a nil name means the key is not here yet
struct SharedFile: Decodable, Equatable, Identifiable, Sendable {
    var id: String
    var name: String?
    var size: UInt64
    var blake3: String?
    var scope: String
    var publisher: String?
    var created: UInt64?
    var expires: UInt64?
    var online: Bool

    private enum CodingKeys: String, CodingKey { case id, name, size, blake3, scope, publisher, created, expires, online }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = c.text(.id)
        name = c.optionalText(.name)
        size = c.number(.size)
        blake3 = c.optionalText(.blake3)
        scope = c.text(.scope)
        publisher = c.optionalText(.publisher)
        created = c.value(UInt64.self, .created)
        expires = c.value(UInt64.self, .expires)
        online = c.flag(.online)
    }

    var isLocked: Bool { name == nil }
    var isTemporary: Bool { scope == "temp" }
    var createdAt: Date? { created.map { Date(timeIntervalSince1970: TimeInterval($0)) } }
    var expiresAt: Date? { expires.map { Date(timeIntervalSince1970: TimeInterval($0)) } }
}

struct SharedUsage: Decodable, Equatable, Sendable {
    var store: String
    var objects: UInt64
    var bytes: UInt64
    var tempObjects: UInt64
    var retention: String?
    var objectMax: UInt64?
    var objectsMax: UInt64?
    var writable: Bool?
    var accountUsed: UInt64?
    var accountQuota: UInt64?

    private enum CodingKeys: String, CodingKey {
        case store, objects, bytes, retention, writable
        case tempObjects = "temp_objects"
        case objectMax = "object_max"
        case objectsMax = "objects_max"
        case accountUsed = "account_used"
        case accountQuota = "account_quota"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        store = c.text(.store)
        objects = c.number(.objects)
        bytes = c.number(.bytes)
        tempObjects = c.number(.tempObjects)
        retention = c.optionalText(.retention)
        objectMax = c.value(UInt64.self, .objectMax)
        objectsMax = c.value(UInt64.self, .objectsMax)
        writable = c.value(Bool.self, .writable)
        accountUsed = c.value(UInt64.self, .accountUsed)
        accountQuota = c.value(UInt64.self, .accountQuota)
    }

    var isCloud: Bool { store == "cloud" }
}

// a machine `proj shared ls` could not ask, and why
struct SharedSkip: Decodable, Equatable, Sendable {
    var machine: String
    var name: String
    var code: String
    var message: String

    private enum CodingKeys: String, CodingKey { case machine, name, code, message }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        machine = c.text(.machine)
        name = c.text(.name)
        code = c.text(.code)
        message = c.text(.message)
    }

    var displayName: String { name.isEmpty ? machine : name }

    var reason: String {
        switch code {
        case "unpaired": "has not approved this Mac yet"
        case "offline": "is offline"
        case "timeout": "did not answer in time"
        case "denied": "denied the request"
        case "error": "returned an error"
        default: "could not be asked"
        }
    }

    var line: String {
        message.isEmpty ? "\(displayName) \(reason)" : "\(displayName) \(reason): \(message)"
    }
}

// `proj shared ls --json` answers the files it could list and the machines it could not ask
struct SharedListing: Decodable, Equatable, Sendable {
    var files: [SharedFile]
    var skipped: [SharedSkip]

    private enum CodingKeys: String, CodingKey { case files, skipped }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        files = try c.decode([Lossy<SharedFile>].self, forKey: .files).compactMap(\.value)
        skipped = c.lossyList(SharedSkip.self, forKey: .skipped)
    }
}

// `proj jobs --json` answers the jobs it could list and the machines it could not ask
struct JobListing: Decodable, Equatable, Sendable {
    var jobs: [RemoteJob]

    private enum CodingKeys: String, CodingKey { case jobs }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        jobs = try c.decode([Lossy<RemoteJob>].self, forKey: .jobs).compactMap(\.value)
    }
}

// what the Shared screen knows about one project; each project loads and fails on its own
struct SharedProjectState: Equatable {
    var files = Remote<[SharedFile]>()
    var usage = Remote<SharedUsage>()
    var skipped: [SharedSkip] = []
}

// the path commands answer `{"path": ...}`
struct PathAnswer: Decodable, Equatable, Sendable {
    var path: String

    private enum CodingKeys: String, CodingKey { case path }

    init(from decoder: Decoder) throws {
        path = try decoder.container(keyedBy: CodingKeys.self).text(.path)
    }
}

// a command as a person would type it, from the JSON array the CLI prints for an argv
enum CommandText {
    static func display(fromJSONArray text: String) -> String {
        guard let words = try? JSONDecoder().decode([String].self, from: Data(text.utf8)) else { return text }
        return display(words)
    }

    static func display(_ words: [String]) -> String {
        words.map(quote).joined(separator: " ")
    }

    private static let plain = CharacterSet(charactersIn: "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789_-+=./:@%,")

    private static func quote(_ word: String) -> String {
        if word.isEmpty { return "''" }
        if word.unicodeScalars.allSatisfy(plain.contains) { return word }
        return "'" + word.replacingOccurrences(of: "'", with: "'\\''") + "'"
    }

    // controls and invisible characters made visible, so a prompt can never hide part of a command
    static func visible(_ text: String) -> String {
        var result = ""
        for scalar in text.unicodeScalars {
            switch scalar.value {
            case 0x0A: result += "\\n"
            case 0x09: result += "\\t"
            case 0x0D: result += "\\r"
            case 0..<0x20, 0x7F...0x9F, 0x200B...0x200F, 0x202A...0x202E, 0x2060...0x2069, 0xFEFF:
                result += "\\u{" + String(scalar.value, radix: 16) + "}"
            default:
                result.unicodeScalars.append(scalar)
            }
        }
        return result
    }

    // a command line into words: single and double quotes and backslash escapes, as a POSIX shell reads them
    static func split(_ line: String) -> [String]? {
        var words: [String] = []
        var current = ""
        var started = false
        var quote: Character?
        var escaped = false
        for character in line {
            if escaped {
                current.append(character)
                escaped = false
                continue
            }
            if let open = quote {
                if character == open {
                    quote = nil
                } else if character == "\\", open == "\"" {
                    escaped = true
                } else {
                    current.append(character)
                }
                continue
            }
            switch character {
            case "'", "\"":
                quote = character
                started = true
            case "\\":
                escaped = true
                started = true
            case " ", "\t", "\n":
                if started {
                    words.append(current)
                    current = ""
                    started = false
                }
            default:
                current.append(character)
                started = true
            }
        }
        guard quote == nil, !escaped else { return nil }
        if started { words.append(current) }
        return words
    }
}

// one line of a streaming command's `--json` output
enum JobEvent: Equatable, Sendable {
    enum Stream: String, CaseIterable, Sendable {
        case out
        case err
        case pty
    }

    case job(machine: String, job: String, state: String)
    case output(stream: Stream, offset: UInt64, data: Data)
    case dropped(bytes: UInt64)
    case exit(code: Int32?, signal: Int32?, reason: String, elapsedMs: UInt64)
    case failure(code: String, message: String)

    private struct Wire: Decodable {
        var t: String
        var machine: String?
        var job: String?
        var state: String?
        var stream: String?
        var off: UInt64?
        var text: String?
        var b64: String?
        var bytes: UInt64?
        var code: IntOrText?
        var signal: Int32?
        var reason: String?
        var elapsedMs: UInt64?
        var message: String?

        private enum CodingKeys: String, CodingKey {
            case t, machine, job, state, stream, off, text, b64, bytes, code, signal, reason, message
            case elapsedMs = "elapsed_ms"
        }
    }

    // exit events carry a number and error events a word under the same key
    private struct IntOrText: Decodable {
        var number: Int32?
        var word: String?

        init(from decoder: Decoder) throws {
            let c = try decoder.singleValueContainer()
            number = try? c.decode(Int32.self)
            word = try? c.decode(String.self)
        }
    }

    // nil for lines that are not events, such as a note or a keepalive
    init?(line: String) {
        guard let wire = try? JSONDecoder().decode(Wire.self, from: Data(line.utf8)) else { return nil }
        switch wire.t {
        case "job":
            self = .job(machine: wire.machine ?? "", job: wire.job ?? "", state: wire.state ?? "")
        case "out":
            let data: Data
            if let text = wire.text {
                data = Data(text.utf8)
            } else if let b64 = wire.b64, let decoded = Data(base64Encoded: b64) {
                data = decoded
            } else {
                data = Data()
            }
            self = .output(stream: Stream(rawValue: wire.stream ?? "out") ?? .out, offset: wire.off ?? 0, data: data)
        case "dropped":
            self = .dropped(bytes: wire.bytes ?? 0)
        case "exit":
            self = .exit(code: wire.code?.number, signal: wire.signal, reason: wire.reason ?? "", elapsedMs: wire.elapsedMs ?? 0)
        case "error":
            self = .failure(code: wire.code?.word ?? "", message: wire.message ?? "")
        default:
            return nil
        }
    }
}

// the exec policy of this machine as `proj exec policy show --json` prints it
enum ExecMode: String, CaseIterable, Identifiable, Sendable {
    case off
    case ask
    case allowList = "allow-list"
    case allowAll = "allow-all"

    var id: String { rawValue }

    var title: String {
        switch self {
        case .off: "Off"
        case .ask: "Ask"
        case .allowList: "Allow list"
        case .allowAll: "Allow all"
        }
    }

    var explanation: String {
        switch self {
        case .off: "Nobody can run commands on this machine."
        case .ask: "Every command waits for you to allow or reject it, unless an entry below already allows it."
        case .allowList: "Only commands that match an allow pattern run. Anything else is refused without asking."
        case .allowAll: "Every approved editor runs any command here without a prompt. Use it only on a machine you can throw away."
        }
    }
}

struct PolicyCaller: Decodable, Equatable, Identifiable, Sendable {
    var key: String
    var fpr: String
    var name: String?
    var mode: String?
    var allow: [String]
    var deny: [String]
    var shell: [String]

    var id: String { key }

    private enum CodingKeys: String, CodingKey { case key, fpr, name, mode, allow, deny, shell }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        key = c.text(.key)
        fpr = c.text(.fpr)
        name = c.optionalText(.name)
        mode = c.optionalText(.mode)
        allow = c.words(.allow)
        deny = c.words(.deny)
        shell = c.words(.shell)
    }

    var displayName: String { name ?? fpr }
    var execMode: ExecMode? { mode.flatMap(ExecMode.init(rawValue:)) }
}

struct PolicyLimits: Decodable, Equatable, Sendable {
    var jobs: UInt64
    var jobsPerCaller: UInt64
    var spawnsPerMin: UInt64
    var wall: String
    var ring: String
    var cpu: String?
    var mem: String?

    private enum CodingKeys: String, CodingKey {
        case jobs, wall, ring, cpu, mem
        case jobsPerCaller = "jobs_per_caller"
        case spawnsPerMin = "spawns_per_min"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        jobs = c.number(.jobs)
        jobsPerCaller = c.number(.jobsPerCaller)
        spawnsPerMin = c.number(.spawnsPerMin)
        wall = c.text(.wall)
        ring = c.text(.ring)
        cpu = c.optionalText(.cpu)
        mem = c.optionalText(.mem)
    }

    init() {
        self.init(jobs: 0, jobsPerCaller: 0, spawnsPerMin: 0, wall: "", ring: "", cpu: nil, mem: nil)
    }

    private init(jobs: UInt64, jobsPerCaller: UInt64, spawnsPerMin: UInt64, wall: String, ring: String, cpu: String?, mem: String?) {
        self.jobs = jobs
        self.jobsPerCaller = jobsPerCaller
        self.spawnsPerMin = spawnsPerMin
        self.wall = wall
        self.ring = ring
        self.cpu = cpu
        self.mem = mem
    }
}

struct ExecPolicy: Decodable, Equatable, Sendable {
    var path: String
    var mode: String
    var promptTimeout: String
    var allowRoot: Bool
    var cwdAny: Bool
    var limits: PolicyLimits
    var envPass: [String]
    var envCaller: [String]
    var callers: [PolicyCaller]
    var warnings: [String]

    private enum CodingKeys: String, CodingKey {
        case path, mode, limits, env, callers, warnings
        case promptTimeout = "prompt_timeout"
        case allowRoot = "allow_root"
        case cwdAny = "cwd_any"
    }

    private enum EnvKeys: String, CodingKey { case pass, caller }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        path = c.text(.path)
        mode = c.text(.mode)
        promptTimeout = c.text(.promptTimeout)
        allowRoot = c.flag(.allowRoot)
        cwdAny = c.flag(.cwdAny)
        limits = c.value(PolicyLimits.self, .limits) ?? PolicyLimits()
        if let env = try? c.nestedContainer(keyedBy: EnvKeys.self, forKey: .env) {
            envPass = env.words(.pass)
            envCaller = env.words(.caller)
        } else {
            envPass = []
            envCaller = []
        }
        callers = c.lossyList(PolicyCaller.self, forKey: .callers)
        warnings = c.words(.warnings)
    }

    var execMode: ExecMode { ExecMode(rawValue: mode) ?? .off }
}

// one line of this machine's exec audit log
struct AuditEntry: Decodable, Equatable, Identifiable, Sendable {
    var tsMs: UInt64
    var kind: String
    var side: String
    var key: String
    var name: String
    var argv: [String]
    var shell: String?
    var cwd: String?
    var decision: String?
    var reason: String?
    var job: String?

    private enum CodingKeys: String, CodingKey {
        case kind, side, key, name, argv, shell, cwd, decision, reason, job
        case tsMs = "ts_ms"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        tsMs = c.number(.tsMs)
        kind = c.text(.kind)
        side = c.text(.side)
        key = c.text(.key)
        name = c.text(.name)
        argv = c.words(.argv)
        shell = c.optionalText(.shell)
        cwd = c.optionalText(.cwd)
        decision = c.optionalText(.decision)
        reason = c.optionalText(.reason)
        job = c.optionalText(.job)
    }

    var id: String { "\(tsMs)|\(kind)|\(side)|\(key)|\(job ?? "")" }
    var date: Date { Date(timeIntervalSince1970: TimeInterval(tsMs) / 1_000) }
    var command: String { shell ?? CommandText.display(argv) }
    var targetSide: Bool { side == "target" }
}
