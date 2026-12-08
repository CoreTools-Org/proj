import Foundation

enum UpdateTarget: String, Sendable {
    case app
    case cli

    init(text: String?) {
        self = text == "app" ? .app : .cli
    }
}

// `proj update --check --json`; every field may be missing
struct UpdateCheck: Decodable, Equatable, Sendable {
    var current: String?
    var latest: String?
    var available = false
    var target = UpdateTarget.cli
    var path: String?

    enum CodingKeys: String, CodingKey {
        case current, latest, available, target, path
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        current = container.optionalText(.current)
        latest = container.optionalText(.latest)
        available = container.flag(.available)
        target = UpdateTarget(text: container.optionalText(.target))
        path = container.optionalText(.path)
    }
}

// the final line of `proj update --json`
struct UpdateOutcome: Decodable, Equatable, Sendable {
    var updated = false
    var from: String?
    var to: String?
    var target = UpdateTarget.cli
    var path: String?

    enum CodingKeys: String, CodingKey {
        case updated, from, to, target, path
    }

    init(from decoder: Decoder) throws {
        let container = try decoder.container(keyedBy: CodingKeys.self)
        updated = container.flag(.updated)
        from = container.optionalText(.from)
        to = container.optionalText(.to)
        target = UpdateTarget(text: container.optionalText(.target))
        path = container.optionalText(.path)
    }
}

enum UpdateFlow: Equatable {
    case idle
    case running(progress: [String])
    case succeeded(UpdateOutcome)
    case failed(String)
}
