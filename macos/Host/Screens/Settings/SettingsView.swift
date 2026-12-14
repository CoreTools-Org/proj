import SwiftUI

struct SettingsView: View {
    @Environment(ProjStore.self) private var store

    var body: some View {
        ScreenScaffold("Settings", subtitle: "Stored by the proj command line tool") {
            UpdatesSection()
            if let error = store.config.error, store.config.value == nil {
                InlineBanner(tone: .failure, symbol: "xmark.octagon.fill", title: "Could not read the settings", message: error) {
                    Button("Try Again") { Task { await store.refreshConfig() } }
                        .buttonStyle(.proj())
                }
            } else if store.config.value == nil {
                SkeletonList(rows: 4)
            } else {
                ForEach(SettingsCatalog.groups) { group in
                    SettingsSection(group.title) {
                        ForEach(group.settings) { setting in
                            SettingRow(setting: setting)
                        }
                    }
                }
                RemoteCommandsSection()
                ConfigFileSection()
            }
        }
    }
}

private struct SettingRow: View {
    let setting: SettingDefinition

    @Environment(ProjStore.self) private var store
    @State private var draft = ""
    @State private var lastCommitted = ""
    @FocusState private var editing: Bool

    var body: some View {
        let entry = store.entry(for: setting.key)
        VStack(alignment: .leading, spacing: 0) {
            SettingsFormRow(setting.title, detail: detail(entry)) {
                HStack(spacing: Metrics.Spacing.s) {
                    if let entry, entry.isStored {
                        Button {
                            Task { await store.resetConfig(setting.key) }
                        } label: {
                            Image(systemName: "arrow.uturn.backward")
                        }
                        .buttonStyle(.proj(.icon))
                        .help("Reset to the default")
                        .accessibilityLabel("Reset \(setting.title)")
                    }
                    control(entry)
                }
                .disabled(store.pendingKeys.contains(setting.key))
            }
            if let error = store.configErrors[setting.key] {
                Text(error)
                    .font(.ui(Metrics.Size.small))
                    .foregroundStyle(Theme.failure.color)
                    .padding(.horizontal, Metrics.Spacing.l)
                    .padding(.bottom, Metrics.Spacing.s)
                    .frame(maxWidth: .infinity, alignment: .leading)
            }
        }
    }

    private func detail(_ entry: ConfigEntry?) -> String {
        guard let entry, !entry.source.isEmpty, entry.source != "default" else { return setting.detail }
        return "\(setting.detail) Set by \(entry.source)."
    }

    @ViewBuilder
    private func control(_ entry: ConfigEntry?) -> some View {
        let value = entry?.value ?? ""
        switch setting.kind {
        case .toggle:
            Toggle(setting.title, isOn: Binding(
                get: { value == "true" },
                set: { newValue in Task { await store.setConfig(setting.key, to: newValue ? "true" : "false") } }
            ))
            .labelsHidden()
            .toggleStyle(.switch)
            .controlSize(.small)
        case .choice(let options):
            Picker(setting.title, selection: Binding(
                get: { value },
                set: { newValue in Task { await store.setConfig(setting.key, to: newValue) } }
            )) {
                ForEach(options, id: \.self) { Text($0.capitalized).tag($0) }
            }
            .labelsHidden()
            .pickerStyle(.menu)
            .frame(width: Metrics.Control.fieldWidth / 2)
        case .text(let placeholder):
            TextField(placeholder, text: $draft)
                .textFieldStyle(.roundedBorder)
                .frame(width: Metrics.Control.fieldWidth)
                .focused($editing)
                .onAppear { draft = value }
                .onChange(of: value) { _, newValue in
                    lastCommitted = ""
                    if !editing { draft = newValue }
                }
                .onSubmit { commit(value) }
                .onChange(of: editing) { _, isEditing in
                    if !isEditing { commit(value) }
                }
        }
    }

    private func commit(_ current: String) {
        let trimmed = draft.trimmingCharacters(in: .whitespaces)
        guard trimmed != current, !trimmed.isEmpty else {
            draft = current
            return
        }
        guard trimmed != lastCommitted else { return }
        lastCommitted = trimmed
        Task { await store.setConfig(setting.key, to: trimmed) }
    }
}

private struct ConfigFileSection: View {
    @Environment(ProjStore.self) private var store

    var body: some View {
        if let path = store.configPath {
            SettingsSection("Config file") {
                SettingsFormRow("Location", detail: Format.shortPath(path)) {
                    RevealButton(path: path)
                }
            }
        }
    }
}

#Preview {
    SettingsView()
        .environment(ProjStore())
}
