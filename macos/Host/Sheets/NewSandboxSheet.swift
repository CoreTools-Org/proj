import SwiftUI

struct NewSandboxSheet: View {
    @Environment(ProjStore.self) private var store
    @Environment(\.dismiss) private var dismiss

    @State private var request = SandboxRequest()

    var body: some View {
        SheetScaffold(
            title: "New Sandbox",
            confirmTitle: busy ? "Creating..." : "Create",
            canConfirm: request.isValid && !busy,
            confirm: create
        ) {
            VStack(alignment: .leading, spacing: Metrics.Spacing.l) {
                SettingsGroup {
                    SettingsFormRow("Project", detail: "The cloud or relay project the box mounts.") {
                        Picker("Project", selection: $request.project) {
                            Text("Choose...").tag("")
                            ForEach(store.projects.value ?? []) { project in
                                Text(project.reference).tag(project.reference)
                            }
                        }
                        .labelsHidden()
                        .frame(width: Metrics.Control.fieldWidth)
                    }
                    SettingsFormRow("Name", detail: "Defaults to proj-<project>. Using an existing proj box sets it up again.") {
                        TextField("proj-my-project", text: $request.name)
                            .textFieldStyle(.roundedBorder)
                            .frame(width: Metrics.Control.fieldWidth)
                    }
                    SettingsFormRow("Mount point", detail: "Where the project appears in the box. Defaults to ~/<project>.") {
                        TextField("~/my-project", text: $request.mount)
                            .textFieldStyle(.roundedBorder)
                            .frame(width: Metrics.Control.fieldWidth)
                    }
                    ToggleRow(
                        title: "Start shells in the mount point",
                        detail: "New shells in the box open inside the project.",
                        isOn: $request.startInMount
                    )
                }
                SettingsGroup {
                    ToggleRow(
                        title: "Choose a size",
                        detail: "Off uses the default size of your instabox plan.",
                        isOn: $request.customSize
                    )
                    if request.customSize {
                        SettingsFormRow("Virtual CPUs") {
                            Stepper(value: $request.vcpus, in: SandboxRequest.vcpuRange) {
                                Text("\(request.vcpus)").monospacedDigit()
                            }
                        }
                        SettingsFormRow("Memory") {
                            Stepper(value: $request.memoryMiB, in: SandboxRequest.memoryRange, step: 256) {
                                Text("\(request.memoryMiB) MiB").monospacedDigit()
                            }
                        }
                    }
                    SettingsFormRow("Suspend when idle", detail: "Not available on the free plan.") {
                        Stepper(value: $request.autoSuspendMinutes, in: 0...1440, step: 5) {
                            Text(request.autoSuspendMinutes == 0 ? "Off" : "\(request.autoSuspendMinutes) min").monospacedDigit()
                        }
                    }
                    SettingsFormRow("Stop after", detail: "Not available on the free plan.") {
                        Stepper(value: $request.maxRunMinutes, in: 0...10_080, step: 30) {
                            Text(request.maxRunMinutes == 0 ? "Never" : "\(request.maxRunMinutes) min").monospacedDigit()
                        }
                    }
                }
                if busy {
                    HStack(spacing: Metrics.Spacing.s) {
                        ProgressView().controlSize(.small)
                        Text("Creating the box, installing proj and mounting the project. This can take a few minutes.")
                            .font(.ui(Metrics.Size.caption))
                            .foregroundStyle(Theme.secondaryText.color)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                }
            }
        }
        .onAppear {
            request = store.sandboxPreset
        }
    }

    private var busy: Bool { store.isBusy("sandboxUp") }

    private func create() {
        guard request.isValid else { return }
        Task {
            if await store.createSandbox(request) { dismiss() }
        }
    }
}
