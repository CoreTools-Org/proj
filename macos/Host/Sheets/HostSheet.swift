import SwiftUI

struct HostSheet: View {
    @Environment(ProjStore.self) private var store
    @Environment(\.dismiss) private var dismiss

    @State private var request = HostRequest()

    var body: some View {
        SheetScaffold(
            title: "Host a Folder",
            confirmTitle: "Start Hosting",
            canConfirm: request.isValid && (request.mode == .lan || store.isSignedIn),
            confirm: start
        ) {
            VStack(alignment: .leading, spacing: Metrics.Spacing.l) {
                SegmentedControl(
                    selection: $request.mode,
                    options: [(.lan, "On this network"), (.cloud, "proj cloud relay")]
                )
                SettingsGroup {
                    SettingsFormRow("Folder", detail: request.folder.map { Format.shortPath($0.path) } ?? "The project directory is the source of truth.") {
                        Button("Choose...") {
                            if let folder = FolderPicker.choose(message: "Choose the folder to host", prompt: "Host") {
                                request.folder = folder
                            }
                        }
                        .buttonStyle(.proj())
                    }
                    switch request.mode {
                    case .lan:
                        ToggleRow(
                            title: "Approve new guests",
                            detail: "Off refuses new pairings; only guests you already trust can connect.",
                            isOn: $request.requirePairing
                        )
                        ToggleRow(
                            title: "Advertise on the network",
                            detail: "Off hides the host from discovery; guests must connect by address.",
                            isOn: $request.advertise
                        )
                    case .cloud:
                        SettingsFormRow("Project name", detail: "Defaults to the folder name. A relay project is a session: it is created if needed and removed when you stop hosting.") {
                            TextField(request.folder?.lastPathComponent ?? "name", text: $request.cloudName)
                                .textFieldStyle(.roundedBorder)
                                .frame(width: Metrics.Control.fieldWidth)
                        }
                    }
                }
                if request.mode == .cloud, !store.isSignedIn {
                    InlineBanner(
                        tone: .warning,
                        symbol: "person.crop.circle.badge.exclamationmark",
                        title: "Sign in first",
                        message: "Hosting through proj cloud needs an account."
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

    private func start() {
        guard request.isValid else { return }
        store.startHost(request)
        dismiss()
    }
}
