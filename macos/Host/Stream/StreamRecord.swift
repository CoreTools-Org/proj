import Foundation

// `kind key=value ...` lines of `proj host|join --no-tui`; values are percent-escaped
enum Escaping {
    static func decode(_ text: String) -> String {
        let bytes = Array(text.utf8)
        var output: [UInt8] = []
        output.reserveCapacity(bytes.count)
        var index = 0
        while index < bytes.count {
            if bytes[index] == UInt8(ascii: "%"),
               index + 2 < bytes.count,
               let high = hexValue(bytes[index + 1]),
               let low = hexValue(bytes[index + 2]) {
                output.append((high << 4) | low)
                index += 3
                continue
            }
            output.append(bytes[index])
            index += 1
        }
        return String(decoding: output, as: UTF8.self)
    }

    private static func hexValue(_ byte: UInt8) -> UInt8? {
        switch byte {
        case UInt8(ascii: "0")...UInt8(ascii: "9"): byte - UInt8(ascii: "0")
        case UInt8(ascii: "a")...UInt8(ascii: "f"): byte - UInt8(ascii: "a") + 10
        case UInt8(ascii: "A")...UInt8(ascii: "F"): byte - UInt8(ascii: "A") + 10
        default: nil
        }
    }
}

struct StreamRecord: Equatable, Sendable {
    static let kinds: Set<String> = [
        "session", "mounted", "unmounted", "peer", "gitclaim", "pairing",
        "found", "notice", "stats", "hint", "error", "signal", "help",
        "exec_request", "verify", "remote",
    ]

    let kind: String
    let fields: Fields

    init?(line: String) {
        let tokens = line.split(separator: " ", omittingEmptySubsequences: true)
        guard let first = tokens.first, StreamRecord.kinds.contains(String(first)) else { return nil }
        var parsed = Fields()
        for token in tokens.dropFirst() {
            guard let equals = token.firstIndex(of: "=") else { continue }
            let key = Escaping.decode(String(token[..<equals]))
            let value = Escaping.decode(String(token[token.index(after: equals)...]))
            parsed[key] = value
        }
        kind = String(first)
        fields = parsed
    }
}

extension SessionReport {
    private static let noticeLimit = 50

    mutating func apply(_ record: StreamRecord) {
        let fields = record.fields
        switch record.kind {
        case "session":
            session = SessionInfo(fields: fields)
        case "mounted":
            session.mounted = true
            if let path = fields.optionalText("path") { session.mount = path }
        case "unmounted":
            session.mounted = false
        case "peer":
            let peer = Peer(fields: fields)
            if peer.state == .gone {
                peers.removeAll { $0.id == peer.id }
            } else if let index = peers.firstIndex(where: { $0.id == peer.id }) {
                peers[index] = peer
            } else {
                peers.append(peer)
            }
        case "pairing" where fields["ask"] == "peer":
            applyPeerAsk(fields)
        case "verify":
            applyPeerAsk(fields)
        case "exec_request":
            let request = ExecRequest(fields: fields)
            if fields["state"] == "closed" {
                execRequests.removeAll { $0.id == request.id }
            } else if let index = execRequests.firstIndex(where: { $0.id == request.id }) {
                execRequests[index] = request
            } else {
                execRequests.append(request)
            }
        case "remote":
            remote = RemoteCounts(fields: fields)
        case "pairing":
            pairing = fields["state"] == "closed" ? nil : PairingPrompt(fields: fields)
        case "found":
            let host = FoundHost(fields: fields)
            if let index = hosts.firstIndex(where: { $0.index == host.index }) {
                hosts[index] = host
            } else {
                hosts.append(host)
            }
        case "gitclaim":
            git = GitClaim(fields: fields)
        case "notice":
            notices.append(Notice(fields: fields))
            if notices.count > Self.noticeLimit { notices.removeFirst(notices.count - Self.noticeLimit) }
        case "stats":
            stats = SessionStats(fields: fields)
        case "hint":
            if let text = fields.optionalText("text"), !hints.contains(text) { hints.append(text) }
        default:
            break
        }
    }

    private mutating func applyPeerAsk(_ fields: Fields) {
        let ask = PeerAsk(fields: fields)
        if fields["state"] == "closed" {
            peerAsks.removeAll { $0.id == ask.id }
        } else if let index = peerAsks.firstIndex(where: { $0.id == ask.id }) {
            peerAsks[index] = ask
        } else {
            peerAsks.append(ask)
        }
    }
}
