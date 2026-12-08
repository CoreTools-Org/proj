import Foundation

struct Account: Decodable, Equatable, Sendable {
    struct Plan: Decodable, Equatable, Sendable {
        var name: String?
        var state: String
        var readOnlyUntil: String?

        private enum CodingKeys: String, CodingKey {
            case name, state
            case readOnlyUntil = "read_only_until"
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            name = c.optionalText(.name)
            state = c.text(.state)
            readOnlyUntil = c.optionalText(.readOnlyUntil)
        }
    }

    struct Usage: Decodable, Equatable, Sendable {
        var storageBytes: UInt64
        var storageQuota: UInt64
        var cacheBytes: UInt64
        var cacheQuota: UInt64

        private enum CodingKeys: String, CodingKey {
            case storageBytes = "storage_bytes"
            case storageQuota = "storage_quota"
            case cacheBytes = "cache_bytes"
            case cacheQuota = "cache_quota"
        }

        init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: CodingKeys.self)
            storageBytes = c.number(.storageBytes)
            storageQuota = c.number(.storageQuota)
            cacheBytes = c.number(.cacheBytes)
            cacheQuota = c.number(.cacheQuota)
        }
    }

    var name: String
    var email: String
    var server: String
    var plan: Plan
    var usage: Usage

    private enum CodingKeys: String, CodingKey {
        case name, email, server, plan, usage
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        name = c.text(.name)
        email = c.text(.email)
        server = c.text(.server)
        plan = (try? c.decode(Plan.self, forKey: .plan)) ?? Plan(state: "none")
        usage = (try? c.decode(Usage.self, forKey: .usage)) ?? Usage()
    }

    var displayName: String { name.isEmpty ? email : name }
}

extension Account.Plan {
    init(state: String) {
        self.name = nil
        self.state = state
        self.readOnlyUntil = nil
    }

    var title: String { name ?? "No plan" }

    var tone: Tone {
        switch state {
        case "active": .success
        case "read_only": .warning
        default: .neutral
        }
    }

    var stateLabel: String {
        switch state {
        case "active": "Active"
        case "read_only": "Read only"
        case "none": "None"
        default: state.capitalized
        }
    }
}

extension Account.Usage {
    init() {
        storageBytes = 0
        storageQuota = 0
        cacheBytes = 0
        cacheQuota = 0
    }
}

enum AccountState: Equatable, Sendable {
    case signedIn(Account)
    case signedOut(detail: String)

    var account: Account? {
        if case .signedIn(let account) = self { account } else { nil }
    }
}
