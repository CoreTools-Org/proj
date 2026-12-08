import Foundation

struct HostRequest: Equatable, Sendable {
    enum Mode: Hashable, Sendable {
        case lan
        case cloud
    }

    var mode: Mode = .lan
    var folder: URL?
    var cloudName = ""
    var requirePairing = true
    var advertise = true

    var projectName: String {
        let trimmed = cloudName.trimmingCharacters(in: .whitespaces)
        return trimmed.isEmpty ? (folder?.lastPathComponent ?? "") : trimmed
    }

    var isValid: Bool {
        guard folder != nil else { return false }
        return mode == .lan || !projectName.isEmpty
    }

    var arguments: [String]? {
        guard let folder, isValid else { return nil }
        switch mode {
        case .lan:
            return ["host", folder.path]
                + (requirePairing ? [] : ["--no-pair"])
                + (advertise ? [] : ["--no-mdns"])
                + ["--no-tui"]
        case .cloud:
            return ["host", "--cloud", projectName, folder.path, "--no-tui"]
        }
    }

    var title: String {
        projectName.isEmpty ? "Hosted folder" : projectName
    }
}

struct JoinRequest: Equatable, Sendable {
    enum Source: Hashable, Sendable {
        case nearby
        case address
        case cloud
    }

    var source: Source = .nearby
    var hostSelector = ""
    var address = ""
    var project = ""
    var mountpoint: URL?
    var machineName = ""
    var repair = false

    private func trimmed(_ text: String) -> String {
        text.trimmingCharacters(in: .whitespaces)
    }

    var isValid: Bool {
        guard mountpoint != nil else { return false }
        switch source {
        case .nearby: return true
        case .address: return !trimmed(address).isEmpty
        case .cloud: return !trimmed(project).isEmpty
        }
    }

    var arguments: [String]? {
        guard let mountpoint, isValid else { return nil }
        var arguments = ["join", mountpoint.path]
        switch source {
        case .nearby:
            if !trimmed(hostSelector).isEmpty { arguments += ["--host", trimmed(hostSelector)] }
            if repair { arguments.append("--repair") }
        case .address:
            arguments += ["--connect", trimmed(address)]
            if !trimmed(hostSelector).isEmpty { arguments += ["--host", trimmed(hostSelector)] }
            if repair { arguments.append("--repair") }
        case .cloud:
            arguments += ["--cloud", trimmed(project)]
        }
        if !trimmed(machineName).isEmpty { arguments += ["--name", trimmed(machineName)] }
        arguments.append("--no-tui")
        return arguments
    }

    var title: String {
        switch source {
        case .cloud: trimmed(project)
        case .address: trimmed(address)
        case .nearby: mountpoint?.lastPathComponent ?? "Joined project"
        }
    }
}
