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

// a machine size an instabox plan allows
struct SandboxSize: Decodable, Equatable, Hashable, Identifiable, Sendable {
    var vcpus: Int
    var memMiB: Int
    var diskGiB: Int

    var id: String { "\(vcpus)-\(memMiB)" }

    private enum CodingKeys: String, CodingKey {
        case vcpus
        case memMiB = "mem_mib"
        case diskGiB = "disk_gib"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        vcpus = Int(clamping: c.number(.vcpus))
        memMiB = Int(clamping: c.number(.memMiB))
        diskGiB = Int(clamping: c.number(.diskGiB))
    }

    // "4 vCPU, 8 GiB"; memory is shown in GiB when it divides evenly
    var label: String { Self.label(vcpus: vcpus, memMiB: memMiB) }

    static func label(vcpus: Int, memMiB: Int) -> String {
        let memory = memMiB > 0 && memMiB % 1024 == 0 ? "\(memMiB / 1024) GiB" : "\(memMiB) MiB"
        return "\(vcpus) vCPU, \(memory)"
    }

    func matches(_ other: SandboxSize) -> Bool {
        vcpus == other.vcpus && memMiB == other.memMiB
    }
}

// the size a template or snapshot starts with, and whether it can be changed
struct SandboxStartPoint: Equatable, Sendable {
    var vcpus: Int
    var memMiB: Int
    var fixedSize: Bool

    var sizeLabel: String { SandboxSize.label(vcpus: vcpus, memMiB: memMiB) }
}

struct SandboxTemplate: Decodable, Equatable, Identifiable, Sendable {
    let id: String
    var version: String
    var description: String
    var isDefault: Bool
    var vcpus: Int
    var memMiB: Int
    var fixedSize: Bool

    private enum CodingKeys: String, CodingKey {
        case id, version, description, vcpus
        case isDefault = "default"
        case memMiB = "mem_mib"
        case fixedSize = "fixed_size"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = c.text(.id)
        version = c.text(.version)
        description = c.text(.description)
        isDefault = c.flag(.isDefault)
        vcpus = Int(clamping: c.number(.vcpus))
        memMiB = Int(clamping: c.number(.memMiB))
        fixedSize = c.flag(.fixedSize)
    }

    var startPoint: SandboxStartPoint { SandboxStartPoint(vcpus: vcpus, memMiB: memMiB, fixedSize: fixedSize) }
}

struct SandboxSnapshot: Decodable, Equatable, Identifiable, Sendable {
    let id: String
    var name: String
    var template: String
    var vcpus: Int
    var memMiB: Int
    var fixedSize: Bool
    var createdAt: String

    private enum CodingKeys: String, CodingKey {
        case id, name, template, vcpus
        case memMiB = "mem_mib"
        case fixedSize = "fixed_size"
        case createdAt = "created_at"
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        id = c.text(.id)
        name = c.text(.name)
        template = c.text(.template)
        vcpus = Int(clamping: c.number(.vcpus))
        memMiB = Int(clamping: c.number(.memMiB))
        fixedSize = c.flag(.fixedSize)
        createdAt = c.text(.createdAt)
    }

    var startPoint: SandboxStartPoint { SandboxStartPoint(vcpus: vcpus, memMiB: memMiB, fixedSize: fixedSize) }
}

// where a new box starts: the plan's default template, another template, or one of the account's snapshots
enum SandboxSource: Equatable, Hashable, Sendable {
    case defaultTemplate
    case template(String)
    case snapshot(String)
}

// `proj sandbox options --json`: what the instabox plan and account allow a new box to start from
struct SandboxOptions: Decodable, Equatable, Sendable {
    var plan: String
    var sizes: [SandboxSize]
    var templates: [SandboxTemplate]
    var snapshots: [SandboxSnapshot]

    private enum CodingKeys: String, CodingKey {
        case plan, sizes, templates, snapshots
    }

    init(from decoder: Decoder) throws {
        let c = try decoder.container(keyedBy: CodingKeys.self)
        plan = c.text(.plan)
        sizes = c.lossyList(SandboxSize.self, forKey: .sizes)
        templates = c.lossyList(SandboxTemplate.self, forKey: .templates)
        snapshots = c.lossyList(SandboxSnapshot.self, forKey: .snapshots)
    }

    var defaultTemplate: SandboxTemplate? { templates.first(where: \.isDefault) }

    // nil for the default template when the CLI did not mark one
    func startPoint(of source: SandboxSource) -> SandboxStartPoint? {
        switch source {
        case .defaultTemplate: defaultTemplate?.startPoint
        case .template(let id): templates.first { $0.id == id }?.startPoint
        case .snapshot(let id): snapshots.first { $0.id == id }?.startPoint
        }
    }

    func source(of template: SandboxTemplate) -> SandboxSource {
        template.id == defaultTemplate?.id ? .defaultTemplate : .template(template.id)
    }

    func templateDescription(of source: SandboxSource) -> String {
        switch source {
        case .defaultTemplate: defaultTemplate?.description ?? ""
        case .template(let id): templates.first { $0.id == id }?.description ?? ""
        case .snapshot: ""
        }
    }

    func contains(_ source: SandboxSource) -> Bool {
        if case .defaultTemplate = source { return true }
        return startPoint(of: source) != nil
    }

    func isFixedSize(_ source: SandboxSource) -> Bool {
        startPoint(of: source)?.fixedSize ?? false
    }

    func allows(_ size: SandboxSize, for source: SandboxSource) -> Bool {
        guard contains(source), !isFixedSize(source) else { return false }
        return sizes.contains { $0.matches(size) }
    }

    // the size a start point uses when none is chosen; the plan's first size when the start point does not name one
    func defaultSizeLabel(for source: SandboxSource) -> String? {
        startPoint(of: source)?.sizeLabel ?? sizes.first?.label
    }
}

// what the New Sandbox sheet collects; empty fields leave the CLI's own default in place
struct SandboxRequest: Equatable, Sendable {
    var project = ""
    var name = ""
    var mount = ""
    var startInMount = false
    var source = SandboxSource.defaultTemplate
    var size: SandboxSize?
    var autoSuspendMinutes = 0
    var maxRunMinutes = 0

    private var trimmedName: String { name.trimmingCharacters(in: .whitespaces) }
    private var trimmedMount: String { mount.trimmingCharacters(in: .whitespaces) }

    // without loaded options only the default start at the default size can be asked for
    func isValid(in options: SandboxOptions?) -> Bool {
        guard !project.isEmpty, autoSuspendMinutes >= 0, maxRunMinutes >= 0 else { return false }
        guard let options else { return source == .defaultTemplate && size == nil }
        guard options.contains(source) else { return false }
        guard let size else { return true }
        return options.allows(size, for: source)
    }

    // drops a start point or size the options no longer offer, back to the defaults
    mutating func reconcile(with options: SandboxOptions?) {
        guard let options else {
            source = .defaultTemplate
            size = nil
            return
        }
        if !options.contains(source) { source = .defaultTemplate }
        if let size, !options.allows(size, for: source) { self.size = nil }
    }

    var arguments: [String] {
        var arguments = ["sandbox", "up"]
        if !trimmedName.isEmpty { arguments += ["--name", trimmedName] }
        if !trimmedMount.isEmpty { arguments += ["--mount", trimmedMount] }
        if startInMount { arguments.append("--cd") }
        switch source {
        case .defaultTemplate: break
        case .template(let id): arguments += ["--template", id]
        case .snapshot(let id): arguments += ["--snapshot", id]
        }
        if let size { arguments += ["--vcpus", String(size.vcpus), "--mem-mib", String(size.memMiB)] }
        if autoSuspendMinutes > 0 { arguments += ["--auto-suspend", String(autoSuspendMinutes * 60)] }
        if maxRunMinutes > 0 { arguments += ["--max-run", String(maxRunMinutes)] }
        return arguments + ["--", project]
    }
}
