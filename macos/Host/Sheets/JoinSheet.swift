import SwiftUI

struct JoinSheet: View {
    @Environment(ProjStore.self) private var store
    @Environment(\.dismiss) private var dismiss

    @State private var request = JoinRequest()

    var body: some View {
        SheetScaffold(
            title: "Join a Project",
            confirmTitle: "Join",
            canConfirm: request.isValid && (request.source != .cloud || store.isSignedIn),
            confirm: start
        ) {
            VStack(alignment: .leading, spacing: Metrics.Spacing.l) {
                SegmentedControl(
                    selection: $request.source,
                    options: [(.nearby, "Nearby"), (.address, "Address"), (.cloud, "proj cloud")]
                )
                SettingsGroup {
                    sourceRows
                    SettingsFormRow("Mount folder", detail: request.mountpoint.map { Format.shortPath($0.path) } ?? "An empty folder the project appears in.") {
                        Button("Choose...") {
                            if let folder = FolderPicker.choose(
                                message: "Choose an empty folder to mount the project on",
                                prompt: "Mount Here",
                                canCreate: true
                            ) {
                                request.mountpoint = folder
                            }
                        }
                        .buttonStyle(.proj())
                    }
                    SettingsFormRow("Name shown to the host", detail: "Defaults to this Mac's name.") {
                        TextField("Optional", text: $request.machineName)
                            .textFieldStyle(.roundedBorder)
                            .frame(width: Metrics.Control.fieldWidth)
                    }
                    if request.source != .cloud {
                        ToggleRow(
                            title: "Pair again",
                            detail: "Use after a host key change or a failed resume.",
                            isOn: $request.repair
                        )
                    }
                }
                if request.source == .cloud, !store.isSignedIn {
                    InlineBanner(
                        tone: .warning,
                        symbol: "person.crop.circle.badge.exclamationmark",
                        title: "Sign in first",
                        message: "Joining through proj cloud needs an account."
                    ) {
                        Button("Account") {
                            store.selection = .account
                            dismiss()
                        }
                        .buttonStyle(.proj())
                    }
                }
            }
        }
    }

    @ViewBuilder
    private var sourceRows: some View {
        switch request.source {
        case .nearby:
            SettingsFormRow("Host", detail: "Leave empty to pick from the hosts found on the network.") {
                TextField("Name, project or fingerprint", text: $request.hostSelector)
                    .textFieldStyle(.roundedBorder)
                    .frame(width: Metrics.Control.fieldWidth)
            }
        case .address:
            SettingsFormRow("Address", detail: "The host's address and port.") {
                TextField("host:port", text: $request.address)
                    .textFieldStyle(.roundedBorder)
                    .frame(width: Metrics.Control.fieldWidth)
            }
            SettingsFormRow("Trusted host", detail: "Optional name or fingerprint of an already trusted host.") {
                TextField("Optional", text: $request.hostSelector)
                    .textFieldStyle(.roundedBorder)
                    .frame(width: Metrics.Control.fieldWidth)
            }
        case .cloud:
            SettingsFormRow("Project", detail: "Name, id or owner/name.") {
                HStack(spacing: Metrics.Spacing.s) {
                    TextField("project", text: $request.project)
                        .textFieldStyle(.roundedBorder)
                        .frame(width: Metrics.Control.fieldWidth - Metrics.Control.height - Metrics.Spacing.s)
                    projectMenu
                }
            }
        }
    }

    @ViewBuilder
    private var projectMenu: some View {
        if let projects = store.projects.value, !projects.isEmpty {
            Menu {
                ForEach(projects) { project in
                    Button(project.reference) { request.project = project.reference }
                }
            } label: {
                Image(systemName: "chevron.down")
            }
            .menuStyle(.borderlessButton)
            .menuIndicator(.hidden)
            .frame(width: Metrics.Control.height)
            .accessibilityLabel("Choose a project")
        }
    }

    private func start() {
        guard request.isValid else { return }
        store.startJoin(request)
        dismiss()
    }
}
