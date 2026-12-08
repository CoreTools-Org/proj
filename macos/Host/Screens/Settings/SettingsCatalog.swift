import Foundation

// the keys `proj config` accepts; values, sources and validation come from the CLI
struct SettingDefinition: Identifiable, Sendable {
    enum Kind: Sendable {
        case toggle
        case choice([String])
        case text(placeholder: String)
    }

    let key: String
    let title: String
    let detail: String
    let kind: Kind

    var id: String { key }
}

struct SettingGroup: Identifiable, Sendable {
    let title: String
    let settings: [SettingDefinition]

    var id: String { title }
}

enum SettingsCatalog {
    static let groups: [SettingGroup] = [
        SettingGroup(title: "Mounting", settings: [
            SettingDefinition(
                key: "mount.macos_backend",
                title: "macOS backend",
                detail: "Auto uses proj's own module, and macFUSE's FSKit backend only where the module is not installed. Native uses only proj's module and FSKit only macFUSE.",
                kind: .choice(["auto", "native", "fskit"])
            ),
            SettingDefinition(
                key: "mount.allow_other",
                title: "Let other users access mounts",
                detail: "Applies to every joined project.",
                kind: .toggle
            ),
        ]),
        SettingGroup(title: "Cache", settings: [
            SettingDefinition(
                key: "cache.size",
                title: "Blob cache limit",
                detail: "For example 4G. Defaults to a share of free disk space.",
                kind: .text(placeholder: "10G")
            ),
            SettingDefinition(
                key: "cache.ram",
                title: "Keep a memory read cache",
                detail: "Speeds up repeated reads of joined projects.",
                kind: .toggle
            ),
            SettingDefinition(
                key: "cache.ram_max",
                title: "Memory cache size",
                detail: "Defaults to a quarter of available memory.",
                kind: .text(placeholder: "4G")
            ),
        ]),
        SettingGroup(title: "Network", settings: [
            SettingDefinition(
                key: "network.all_interfaces",
                title: "Use VPN and point-to-point interfaces",
                detail: "Advertise and discover hosts on them as well.",
                kind: .toggle
            ),
            SettingDefinition(
                key: "server",
                title: "proj cloud address",
                detail: "Used by sign-in.",
                kind: .text(placeholder: "https://proj.sh")
            ),
        ]),
        SettingGroup(title: "Builds", settings: [
            SettingDefinition(
                key: "build_cache.enabled",
                title: "Build cache",
                detail: "Wire the cache into proj run, shell and env.",
                kind: .toggle
            ),
            SettingDefinition(
                key: "build_cache.tools",
                title: "Cached build tools",
                detail: "Comma separated. Reset to detect them from the project.",
                kind: .text(placeholder: "detected")
            ),
            SettingDefinition(
                key: "build.prefer_frust",
                title: "Prefer frust for Rust tools",
                detail: "Use it when it is installed.",
                kind: .toggle
            ),
        ]),
        SettingGroup(title: "Terminal", settings: [
            SettingDefinition(
                key: "ui.theme",
                title: "Terminal colours",
                detail: "How the terminal interface picks its palette.",
                kind: .choice(["auto", "dark", "light"])
            ),
            SettingDefinition(
                key: "ui.motion",
                title: "Terminal animation",
                detail: "Motion in the terminal interface.",
                kind: .choice(["full", "reduced", "off"])
            ),
            SettingDefinition(
                key: "updates.check",
                title: "Check for updates",
                detail: "A once-a-day hint when a newer release exists.",
                kind: .toggle
            ),
        ]),
    ]
}
