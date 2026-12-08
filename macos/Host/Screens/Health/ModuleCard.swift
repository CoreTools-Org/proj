import SwiftUI

struct ModuleCard: View {
    @Environment(ProjStore.self) private var store

    var body: some View {
        Panel {
            VStack(alignment: .leading, spacing: Metrics.Spacing.m) {
                HStack(spacing: Metrics.Spacing.m) {
                    Image(systemName: "externaldrive.connected.to.line.below")
                        .font(.ui(Metrics.Size.title))
                        .foregroundStyle(Theme.accent.color)
                        .accessibilityHidden(true)
                    VStack(alignment: .leading, spacing: Metrics.Spacing.xxs) {
                        Text("File system module")
                            .font(.ui(Metrics.Size.title, .semibold))
                            .foregroundStyle(Theme.text.color)
                        Text("ProjFS mounts joined projects without macFUSE.")
                            .font(.ui(Metrics.Size.caption))
                            .foregroundStyle(Theme.secondaryText.color)
                    }
                    Spacer(minLength: Metrics.Spacing.m)
                    pill
                }
                message
                actions
            }
        }
        .accessibilityElement(children: .contain)
    }

    @ViewBuilder
    private var pill: some View {
        switch store.module.value {
        case .enabled: StatusPill(text: "Enabled", tone: .success)
        case .disabled: StatusPill(text: "Disabled", tone: .warning)
        case .missing: StatusPill(text: "Not installed", tone: .failure)
        case nil: StatusPill(text: store.module.error == nil ? "Checking" : "Unknown", tone: .neutral)
        }
    }

    @ViewBuilder
    private var message: some View {
        switch store.module.value {
        case .enabled:
            Text("The module is installed and enabled. Joined projects can mount.")
                .font(.ui(Metrics.Size.caption))
                .foregroundStyle(Theme.secondaryText.color)
        case .disabled:
            Text("The module is installed but switched off. Turn it on under General, Login Items & Extensions, File System Extensions.")
                .font(.ui(Metrics.Size.caption))
                .foregroundStyle(Theme.secondaryText.color)
        case .missing:
            Text("macOS does not know the module. Install the app into Applications with scripts/macos-app.sh --install, then open it once.")
                .font(.ui(Metrics.Size.caption))
                .foregroundStyle(Theme.secondaryText.color)
        case nil:
            if let error = store.module.error {
                Text("Could not ask macOS about the module: \(error)")
                    .font(.ui(Metrics.Size.caption))
                    .foregroundStyle(Theme.failure.color)
            }
        }
    }

    @ViewBuilder
    private var actions: some View {
        HStack(spacing: Metrics.Spacing.s) {
            if store.module.value != .enabled, store.module.value != nil {
                Button("Open System Settings") { store.openModuleSettings() }
                    .buttonStyle(.proj(.primary))
            }
            Button("Check Again") { Task { await store.refreshModule() } }
                .buttonStyle(.proj())
                .disabled(store.module.isLoading)
        }
    }
}
