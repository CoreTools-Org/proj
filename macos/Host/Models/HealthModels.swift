import Foundation

enum CheckLevel: Int, CaseIterable, Comparable, Sendable {
    case fail = 0
    case warn
    case info
    case pass

    init(word: String) {
        switch word {
        case "fail": self = .fail
        case "warn": self = .warn
        case "pass": self = .pass
        default: self = .info
        }
    }

    static func < (lhs: CheckLevel, rhs: CheckLevel) -> Bool { lhs.rawValue < rhs.rawValue }

    var title: String {
        switch self {
        case .fail: "Failing"
        case .warn: "Warnings"
        case .info: "Notes"
        case .pass: "Passing"
        }
    }

    var word: String {
        switch self {
        case .fail: "failing"
        case .warn: "warnings"
        case .info: "notes"
        case .pass: "passing"
        }
    }

    var tone: Tone {
        switch self {
        case .fail: .failure
        case .warn: .warning
        case .info: .info
        case .pass: .success
        }
    }

    var symbol: String {
        switch self {
        case .fail: "xmark.octagon.fill"
        case .warn: "exclamationmark.triangle.fill"
        case .info: "info.circle.fill"
        case .pass: "checkmark.circle.fill"
        }
    }
}

struct DoctorCheck: Decodable, Equatable, Identifiable, Sendable {
    var check: String
    var level: CheckLevel
    var detail: String
    var fix: String?
    var run: [String]?

    var id: String { "\(check)|\(detail)" }

    private enum CodingKeys: String, CodingKey {
        case check, level, detail, fix, run
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        check = c.text(.check)
        level = CheckLevel(word: c.text(.level))
        detail = c.text(.detail)
        fix = c.optionalText(.fix)
        let argv = try? c.decodeIfPresent([String].self, forKey: .run)
        run = argv?.isEmpty == false ? argv : nil
    }
}

// an argv the app may run for a fix: never through a shell, and only proj or a system tool
struct FixCommand: Equatable, Sendable {
    private static let systemRoots = ["/usr/bin/", "/bin/", "/usr/sbin/", "/System/"]

    let argv: [String]

    init?(argv: [String]) {
        guard let program = argv.first, !program.contains("\0") else { return nil }
        if program != "proj" {
            let standardized = URL(fileURLWithPath: program).standardizedFileURL.path
            guard program.hasPrefix("/"),
                  standardized == program,
                  Self.systemRoots.contains(where: { program.hasPrefix($0) }) else { return nil }
        }
        guard !argv.contains(where: { $0.contains("\0") }) else { return nil }
        self.argv = argv
    }

    var arguments: [String] { Array(argv.dropFirst()) }

    func executable(proj: URL) -> URL {
        argv[0] == "proj" ? proj : URL(fileURLWithPath: argv[0])
    }
}

enum FixRun: Equatable, Sendable {
    case running
    case succeeded
    case failed(summary: String, output: String)
}

enum FixAction: Equatable, Sendable {
    case systemSettings
    case link(URL)

    var title: String {
        switch self {
        case .systemSettings: "Open System Settings"
        case .link: "Open Page"
        }
    }

    var symbol: String {
        switch self {
        case .systemSettings: "gearshape"
        case .link: "safari"
        }
    }
}

extension DoctorCheck {
    var command: FixCommand? {
        run.flatMap { FixCommand(argv: $0) }
    }

    // fixes without a run argv that the app can still open for the user
    var action: FixAction? {
        guard command == nil, let fix else { return nil }
        if fix.contains("File System Extensions") { return .systemSettings }
        if let range = fix.range(of: #"https://[^\s,)]+"#, options: .regularExpression),
           let url = URL(string: String(fix[range])) {
            return .link(url)
        }
        return nil
    }
}

struct ConfigEntry: Decodable, Equatable, Identifiable, Sendable {
    var key: String
    var value: String
    var source: String

    var id: String { key }

    private enum CodingKeys: String, CodingKey {
        case key, value, source
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        key = c.text(.key)
        source = c.text(.source)
        if let scalar = try? c.decode(ScalarText.self, forKey: .value) {
            value = scalar.text
        } else {
            value = ""
        }
    }

    // a value that sits in the config file can be unset; the other layers cannot
    var isStored: Bool { source == "config" }
}
