import SwiftUI

// the project the machines, jobs and shared screens ask about; the CLI needs it named because the app runs outside any project
struct RemoteProjectPicker: View {
    @Environment(ProjStore.self) private var store

    var body: some View {
        let choices = store.remoteProjects
        if let active = store.activeRemoteProject {
            if choices.count > 1 {
                Picker("Project", selection: Binding(
                    get: { active.reference },
                    set: { store.selectRemoteProject($0) }
                )) {
                    ForEach(choices) { choice in
                        Text(choice.title).tag(choice.reference)
                    }
                }
                .labelsHidden()
                .pickerStyle(.menu)
                .frame(width: Metrics.Control.fieldWidth)
                .help("The project these machines belong to")
            } else {
                StatusPill(text: active.title, symbol: "folder")
            }
        }
    }
}

struct RefreshRemoteButton: View {
    let action: () async -> Void

    var body: some View {
        Button {
            Task { await action() }
        } label: {
            Image(systemName: "arrow.clockwise")
        }
        .buttonStyle(.proj(.icon))
        .help("Refresh")
        .accessibilityLabel("Refresh")
    }
}
