import Foundation

struct CloudProject: Decodable, Equatable, Identifiable, Sendable {
    let id: String
    var name: String
    var mode: String
    var role: String
    var ownerEmail: String
    var storageBytes: UInt64
    var hostOnline: Bool
    var createdAt: String

    private enum CodingKeys: String, CodingKey {
        case id, name, mode, role
        case ownerEmail = "owner_email"
        case storageBytes = "storage_bytes"
        case hostOnline = "host_online"
        case createdAt = "created_at"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = c.text(.id)
        name = c.text(.name)
        mode = c.text(.mode)
        role = c.text(.role)
        ownerEmail = c.text(.ownerEmail)
        storageBytes = c.number(.storageBytes)
        hostOnline = c.flag(.hostOnline)
        createdAt = c.text(.createdAt)
    }

    var isRelay: Bool { mode == "relay" }
    var isOwner: Bool { role == "owner" }
    var canWrite: Bool { role != "viewer" }

    // a shared project is addressed as owner/name
    var reference: String { isOwner || ownerEmail.isEmpty ? name : "\(ownerEmail)/\(name)" }
}

struct Machine: Decodable, Equatable, Identifiable, Sendable {
    let id: String
    var name: String
    var os: String
    var arch: String
    var createdAt: String
    var lastSeenAt: String?
    var current: Bool

    private enum CodingKeys: String, CodingKey {
        case id, name, os, arch, current
        case createdAt = "created_at"
        case lastSeenAt = "last_seen_at"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = c.text(.id)
        name = c.text(.name)
        os = c.text(.os)
        arch = c.text(.arch)
        createdAt = c.text(.createdAt)
        lastSeenAt = c.optionalText(.lastSeenAt)
        current = c.flag(.current)
    }

    var lastSeen: Date? { lastSeenAt.flatMap(Format.date(iso:)) }

    func isOnline(now: Date = .now) -> Bool {
        guard let lastSeen else { return false }
        return now.timeIntervalSince(lastSeen) < Machine.onlineWindow
    }

    static let onlineWindow: TimeInterval = 300
}

struct DirectoryLink: Decodable, Equatable, Identifiable, Sendable {
    var path: String
    var projectID: String
    var project: String
    var url: String
    var linkedUnix: UInt64
    var exists: Bool

    var id: String { path }

    private enum CodingKeys: String, CodingKey {
        case path, project, url, exists
        case projectID = "project_id"
        case linkedUnix = "linked_unix"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        path = c.text(.path)
        projectID = c.text(.projectID)
        project = c.text(.project)
        url = c.text(.url)
        linkedUnix = c.number(.linkedUnix)
        exists = (try? c.decodeIfPresent(Bool.self, forKey: .exists)) ?? true
    }
}
