import SwiftUI

struct NewProjectSheet: View {
    @Environment(ProjStore.self) private var store
    @Environment(\.dismiss) private var dismiss

    @State private var name = ""
    @State private var relay = false

    var body: some View {
        SheetScaffold(
            title: "New Project",
            confirmTitle: "Create",
            canConfirm: !trimmed.isEmpty && !store.isBusy("createProject"),
            confirm: create
        ) {
            VStack(alignment: .leading, spacing: Metrics.Spacing.l) {
                SettingsGroup {
                    SettingsFormRow("Name", detail: "How the project is addressed from every machine.") {
                        TextField("my-project", text: $name)
                            .textFieldStyle(.roundedBorder)
                            .frame(width: Metrics.Control.fieldWidth)
                            .onSubmit(create)
                    }
                    ToggleRow(
                        title: "Relay project",
                        detail: "This machine hosts and the cloud only relays; nothing is stored in the cloud. The project is removed when its host stops or stays offline for fifteen minutes.",
                        isOn: $relay
                    )
                }
            }
        }
    }

    private var trimmed: String { name.trimmingCharacters(in: .whitespaces) }

    private func create() {
        guard !trimmed.isEmpty else { return }
        Task {
            if await store.createProject(name: trimmed, relay: relay) { dismiss() }
        }
    }
}
