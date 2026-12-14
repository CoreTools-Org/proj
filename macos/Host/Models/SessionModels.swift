import Foundation

enum SessionRole: String, Sendable {
    case host
    case guest
    case unknown

    init(word: String) {
        self = SessionRole(rawValue: word) ?? .unknown
    }
}

struct SessionInfo: FieldDecodable, Equatable, Sendable {
    init(from decoder: Decoder) throws {
        self.init(fields: try FieldBag(from: decoder).fields)
    }

    var role: SessionRole = .unknown
    var pid = 0
    var project = ""
    var root = ""
    var listen = ""
    var host = ""
    var online = false
    var mount = ""
    var mounted = false
    var backend = ""
    var inval = ""

    init(role: SessionRole = .unknown) {
        self.role = role
    }

    init(fields: Fields) {
        role = SessionRole(word: fields.text("role"))
        pid = fields.int("pid")
        project = fields.text("project")
        root = fields.text("root")
        listen = fields.text("listen")
        host = fields.text("host")
        online = fields.flag("online")
        mount = fields.text("mount")
        mounted = fields.flag("mounted")
        backend = fields.text("backend")
        inval = fields.text("inval")
    }
}

enum PeerState: Equatable, Sendable {
    case waiting
    case discovering
    case handshaking
    case pairing
    case syncing
    case live
    case disconnected
    case gone
    case other(String)

    init(word: String) {
        switch word {
        case "waiting": self = .waiting
        case "discovering": self = .discovering
        case "handshaking": self = .handshaking
        case "pairing": self = .pairing
        case "syncing": self = .syncing
        case "live": self = .live
        case "disconnected": self = .disconnected
        case "gone": self = .gone
        default: self = .other(word)
        }
    }

    var title: String {
        switch self {
        case .waiting: "Waiting"
        case .discovering: "Discovering"
        case .handshaking: "Handshaking"
        case .pairing: "Pairing"
        case .syncing: "Syncing"
        case .live: "Live"
        case .disconnected: "Disconnected"
        case .gone: "Gone"
        case .other(let word): word.isEmpty ? "Unknown" : word.capitalized
        }
    }

    var tone: Tone {
        switch self {
        case .live: .success
        case .syncing, .handshaking, .discovering: .info
        case .pairing, .waiting: .warning
        case .disconnected: .failure
        case .gone, .other: .neutral
        }
    }
}

struct Peer: FieldDecodable, Equatable, Identifiable, Sendable {
    init(from decoder: Decoder) throws {
        self.init(fields: try FieldBag(from: decoder).fields)
    }

    var id: Int
    var name: String
    var fpr: String
    var state: PeerState
    var sas: String
    var done: UInt64
    var total: UInt64
    var sinceMs: UInt64
    var reason: String
    var rttUs: UInt64
    var tx: UInt64
    var rx: UInt64
    var pending: UInt64

    init(fields: Fields) {
        id = fields.int("id")
        name = fields.text("name")
        fpr = fields.text("fpr")
        state = PeerState(word: fields.text("state"))
        sas = fields.text("sas")
        done = fields.number("done")
        total = fields.number("total")
        sinceMs = fields.number("since_ms")
        reason = fields.text("reason")
        rttUs = fields.number("rtt_us")
        tx = fields.number("tx")
        rx = fields.number("rx")
        pending = fields.number("pending")
    }

    var displayName: String { name.isEmpty ? "Peer \(id)" : name }
    var progress: Double { Format.fraction(done: done, total: total) }
    var isSyncing: Bool { state == .syncing && total > 0 && done < total }
}

struct PairingPrompt: FieldDecodable, Equatable, Sendable {
    init(from decoder: Decoder) throws {
        self.init(fields: try FieldBag(from: decoder).fields)
    }

    var peer: Int
    var name: String
    var sas: String
    var expiresMs: UInt64
    var reply: String

    init(fields: Fields) {
        peer = fields.int("peer")
        name = fields.text("name")
        sas = fields.text("sas")
        expiresMs = fields.number("expires_ms")
        reply = fields.text("reply")
    }
}

struct FoundHost: FieldDecodable, Equatable, Identifiable, Sendable {
    init(from decoder: Decoder) throws {
        self.init(fields: try FieldBag(from: decoder).fields)
    }

    var index: Int
    var label: String
    var addr: String
    var fpr: String
    var paired: Bool

    var id: Int { index }

    init(fields: Fields) {
        index = fields.int("index")
        label = fields.text("label")
        addr = fields.text("addr")
        fpr = fields.text("fpr")
        paired = fields.flag("paired")
    }
}

struct SessionStats: FieldDecodable, Equatable, Sendable {
    init(from decoder: Decoder) throws {
        self.init(fields: try FieldBag(from: decoder).fields)
    }

    var files: UInt64 = 0
    var cachedBytes: UInt64 = 0
    var cacheCap: UInt64 = 0
    var fetches: UInt64 = 0
    var commits: UInt64 = 0
    var merged: UInt64 = 0
    var refused: UInt64 = 0
    var tx: UInt64 = 0
    var rx: UInt64 = 0
    var injectBacklog: UInt64 = 0
    var skewMs: Int64 = 0

    init() {}

    init(fields: Fields) {
        files = fields.number("files")
        cachedBytes = fields.number("cached_bytes")
        cacheCap = fields.number("cache_cap")
        fetches = fields.number("fetches")
        commits = fields.number("commits")
        merged = fields.number("merged")
        refused = fields.number("refused")
        tx = fields.number("tx")
        rx = fields.number("rx")
        injectBacklog = fields.number("inject_backlog")
        skewMs = fields.signed("skew_ms")
    }
}

struct GuestStats: FieldDecodable, Equatable, Sendable {
    init(from decoder: Decoder) throws {
        self.init(fields: try FieldBag(from: decoder).fields)
    }

    var hits: UInt64
    var misses: UInt64
    var inflight: UInt64
    var prefetchDone: UInt64
    var prefetchTotal: UInt64
    var passthrough: Bool
    var ramCap: UInt64
    var ramBytes: UInt64
    var ramHits: UInt64
    var ramMisses: UInt64
    var ramEvictions: UInt64

    init(fields: Fields) {
        hits = fields.number("hits")
        misses = fields.number("misses")
        inflight = fields.number("inflight")
        prefetchDone = fields.number("prefetch_done")
        prefetchTotal = fields.number("prefetch_total")
        passthrough = fields.flag("passthrough")
        ramCap = fields.number("ram_cap")
        ramBytes = fields.number("ram_bytes")
        ramHits = fields.number("ram_hits")
        ramMisses = fields.number("ram_misses")
        ramEvictions = fields.number("ram_evictions")
    }

    var prefetchProgress: Double { Format.fraction(done: prefetchDone, total: prefetchTotal) }
    var isWarming: Bool { prefetchTotal > 0 && prefetchDone < prefetchTotal }

    var hitRate: Double? {
        let total = hits + misses
        return total == 0 ? nil : Double(hits) / Double(total)
    }
}

enum GitClaimState: Equatable, Sendable {
    case off
    case held
    case free
    case busy
    case other(String)

    init(word: String) {
        switch word {
        case "off": self = .off
        case "held": self = .held
        case "free": self = .free
        case "busy": self = .busy
        default: self = .other(word)
        }
    }
}

struct GitClaim: FieldDecodable, Equatable, Sendable {
    init(from decoder: Decoder) throws {
        self.init(fields: try FieldBag(from: decoder).fields)
    }

    var state: GitClaimState
    var holder: String

    init(fields: Fields) {
        state = GitClaimState(word: fields.text("state"))
        holder = fields.text("holder")
    }
}

struct Notice: FieldDecodable, Equatable, Identifiable, Sendable {
    init(from decoder: Decoder) throws {
        self.init(fields: try FieldBag(from: decoder).fields)
    }

    var ts: UInt64
    var kind: String
    var subject: String

    var id: String { "\(ts)|\(kind)|\(subject)" }

    init(fields: Fields) {
        ts = fields.number("ts")
        kind = fields.text("kind")
        subject = fields.optionalText("path") ?? fields.text("holder")
    }

    var tone: Tone {
        switch kind {
        case "refused": .failure
        case "discarded", "git busy": .warning
        case "promoted", "git held": .success
        case "merged": .accent
        default: .info
        }
    }

    var symbol: String {
        switch kind {
        case "refused": "xmark.circle"
        case "discarded": "trash.circle"
        case "merged": "arrow.triangle.merge"
        case "promoted": "arrow.up.circle"
        case "resynced": "arrow.triangle.2.circlepath"
        case "rules": "line.3.horizontal.decrease.circle"
        default: "circle.dashed"
        }
    }

    var title: String { kind.isEmpty ? "event" : kind }
}
