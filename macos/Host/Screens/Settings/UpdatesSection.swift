import SwiftUI

struct UpdatesSection: View {
    @Environment(ProjStore.self) private var store

    var body: some View {
        SettingsSection("Updates") {
            SettingsFormRow(title, detail: detail) {
                HStack(spacing: Metrics.Spacing.s) {
                    if let latest = store.availableUpdate?.latest {
                        Button("Update to \(latest)") { store.sheet = .update }
                            .buttonStyle(.proj(.primary))
                    }
                    Button(store.updateCheck.isLoading ? "Checking..." : "Check for Updates") {
                        Task { await store.checkForUpdates(announcing: true) }
                    }
                    .buttonStyle(.proj())
                    .disabled(store.updateCheck.isLoading || store.isUpdating)
                }
            }
        }
    }

    private var title: String {
        if case .ready(let info) = store.cli, let version = info.version { return "Proj \(version)" }
        return "Proj"
    }

    private var detail: String {
        if let error = store.updateCheck.error { return "Could not check for updates. \(error)" }
        var parts: [String] = []
        if let latest = store.availableUpdate?.latest { parts.append("Version \(latest) is available.") }
        if let last = store.lastUpdateCheck {
            parts.append("Last checked \(Format.relative(last)).")
        } else {
            parts.append("Not checked yet.")
        }
        return parts.joined(separator: " ")
    }
}
