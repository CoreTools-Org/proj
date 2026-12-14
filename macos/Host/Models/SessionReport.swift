import Foundation

// one running session as `proj status --json` reports it, or as an owned session's stdout builds it up
struct SessionReport: Decodable, Equatable, Sendable {
    var session = SessionInfo()
    var stats = SessionStats()
    var guest: GuestStats?
    var git: GitClaim?
    var peers: [Peer] = []
    var pairing: PairingPrompt?
    var execRequests: [ExecRequest] = []
    var peerAsks: [PeerAsk] = []
    var remote = RemoteCounts()
    var hosts: [FoundHost] = []
    var notices: [Notice] = []
    var hints: [String] = []

    init(role: SessionRole = .unknown) {
        session = SessionInfo(role: role)
    }

    private enum CodingKeys: String, CodingKey {
        case session, stats, guest, gitclaim, peers, pairing, hosts, notices, hints, remote
        case execRequests = "exec_requests"
        case peerAsks = "verifys"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        session = (try? c.decode(SessionInfo.self, forKey: .session)) ?? SessionInfo()
        stats = (try? c.decode(SessionStats.self, forKey: .stats)) ?? SessionStats()
        guest = try? c.decode(GuestStats.self, forKey: .guest)
        git = try? c.decode(GitClaim.self, forKey: .gitclaim)
        peers = c.lossyList(Peer.self, forKey: .peers)
        pairing = try? c.decode(PairingPrompt.self, forKey: .pairing)
        execRequests = c.lossyList(ExecRequest.self, forKey: .execRequests)
        peerAsks = c.lossyList(PeerAsk.self, forKey: .peerAsks)
        remote = (try? c.decode(RemoteCounts.self, forKey: .remote)) ?? RemoteCounts()
        hosts = c.lossyList(FoundHost.self, forKey: .hosts)
        notices = c.lossyList(Notice.self, forKey: .notices)
        hints = c.lossyList(FieldBag.self, forKey: .hints).compactMap { $0.fields.optionalText("text") }
    }
}

enum SessionHealth: Equatable, Sendable {
    case starting
    case discovering
    case pairing
    case mounting
    case syncing
    case live
    case waiting
    case offline

    var title: String {
        switch self {
        case .starting: "Starting"
        case .discovering: "Looking for hosts"
        case .pairing: "Pairing"
        case .mounting: "Mounting"
        case .syncing: "Syncing"
        case .live: "Live"
        case .waiting: "Waiting for guests"
        case .offline: "Offline"
        }
    }

    var tone: Tone {
        switch self {
        case .live: .success
        case .syncing, .starting, .discovering, .mounting: .info
        case .pairing, .waiting: .warning
        case .offline: .failure
        }
    }

    var isBusy: Bool {
        switch self {
        case .syncing, .starting, .discovering, .mounting, .pairing: true
        case .live, .waiting, .offline: false
        }
    }
}

extension SessionReport {
    var role: SessionRole { session.role }
    var isHost: Bool { session.role == .host }

    var displayName: String {
        if !session.project.isEmpty { return session.project }
        return isHost ? "Hosted folder" : "Joined project"
    }

    // the folder the user works in: the host's root, or the guest's mount point
    var workingPath: String { isHost ? session.root : session.mount }

    var livePeers: Int { peers.filter { $0.state == .live || $0.state == .syncing }.count }

    var health: SessionHealth {
        if pairing != nil { return .pairing }
        if peers.contains(where: { $0.state == .syncing }) { return .syncing }
        if isHost {
            if peers.isEmpty { return .waiting }
            if peers.allSatisfy({ $0.state == .disconnected }) { return .offline }
            return peers.contains(where: { $0.state == .live }) ? .live : .syncing
        }
        if session.host.isEmpty && peers.isEmpty { return .discovering }
        if !session.mount.isEmpty && !session.mounted { return .mounting }
        if !peers.isEmpty && peers.allSatisfy({ $0.state == .disconnected }) { return .offline }
        if peers.contains(where: { $0.state == .handshaking || $0.state == .discovering }) { return .starting }
        return session.mounted ? .live : .starting
    }

    var syncingPeers: [Peer] { peers.filter(\.isSyncing) }
}

extension SessionReport {
    // the stream is authoritative for prompts and discovery; the polled report carries the live counters
    static func merged(stream: SessionReport, polled: SessionReport?) -> SessionReport {
        guard var report = polled else { return stream }
        report.pairing = stream.pairing
        report.execRequests = stream.execRequests
        report.peerAsks = stream.peerAsks
        report.hosts = report.session.host.isEmpty ? stream.hosts : []
        if report.hints.isEmpty { report.hints = stream.hints }
        return report
    }
}
