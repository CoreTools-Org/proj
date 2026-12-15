import SwiftUI

struct NewSandboxSheet: View {
    @Environment(ProjStore.self) private var store
    @Environment(\.dismiss) private var dismiss

    @State private var request = SandboxRequest()

    var body: some View {
        SheetScaffold(
            title: "New Sandbox",
            confirmTitle: busy ? "Creating..." : "Create",
            canConfirm: request.isValid(in: options) && !busy,
            confirm: create
        ) {
            VStack(alignment: .leading, spacing: Metrics.Spacing.l) {
                SettingsGroup {
                    SettingsFormRow("Project", detail: projectDetail) {
                        HStack(spacing: Metrics.Spacing.s) {
                            if store.projects.isLoading {
                                ProgressView().controlSize(.small)
                            }
                            Picker("Project", selection: $request.project) {
                                Text(waitingForProjects ? "Loading..." : "Choose...").tag("")
                                ForEach(projectReferences, id: \.self) { reference in
                                    Text(reference).tag(reference)
                                }
                            }
                            .labelsHidden()
                            .frame(width: Metrics.Control.fieldWidth)
                            .disabled(waitingForProjects)
                        }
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
                    if let options {
                        startRow(options)
                        sizeRow(options)
                    } else {
                        SettingsFormRow("Start from", detail: unavailableDetail) {
                            if store.sandboxOptions.isLoading {
                                ProgressView().controlSize(.small)
                            } else {
                                Text("Default")
                                    .font(.ui(Metrics.Size.body))
                                    .foregroundStyle(Theme.secondaryText.color)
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
            request.reconcile(with: options)
        }
        .onChange(of: store.sandboxOptions.value) {
            request.reconcile(with: options)
        }
        .onChange(of: request.source) {
            request.reconcile(with: options)
        }
    }

    private var busy: Bool { store.isBusy("sandboxUp") }
    private var options: SandboxOptions? { store.sandboxOptions.value }

    private var waitingForProjects: Bool {
        store.projects.value == nil && store.projects.isLoading
    }

    // the chosen project stays listed even when a reload has not returned it
    private var projectReferences: [String] {
        var references = (store.projects.value ?? []).map(\.reference)
        if !request.project.isEmpty, !references.contains(request.project) {
            references.insert(request.project, at: 0)
        }
        return references
    }

    private var projectDetail: String {
        let base = "The cloud or relay project the box mounts."
        guard store.projects.value == nil, let error = store.projects.error else { return base }
        return "Could not load projects: \(Self.firstLine(of: error))"
    }

    private var unavailableDetail: String {
        if store.sandboxOptions.isLoading { return "Loading the templates and sizes your plan allows..." }
        let base = "Starting from the default template at the default size."
        guard let error = store.sandboxOptions.error else { return base }
        return "\(base) \(Self.firstLine(of: error))"
    }

    private static func firstLine(of text: String) -> String {
        text.split(whereSeparator: \.isNewline).first.map(String.init) ?? text
    }

    private func startRow(_ options: SandboxOptions) -> some View {
        SettingsFormRow("Start from", detail: startDetail(options)) {
            Picker("Start from", selection: $request.source) {
                Section("Templates") {
                    if options.defaultTemplate == nil {
                        Text("Default template").tag(SandboxSource.defaultTemplate)
                    }
                    ForEach(options.templates) { template in
                        let isDefault = options.source(of: template) == .defaultTemplate
                        Text(isDefault ? "\(template.id) (default)" : template.id)
                            .tag(options.source(of: template))
                    }
                }
                if !options.snapshots.isEmpty {
                    Section("Your snapshots") {
                        ForEach(options.snapshots) { snapshot in
                            Text(Self.title(of: snapshot)).tag(SandboxSource.snapshot(snapshot.id))
                        }
                    }
                }
            }
            .labelsHidden()
            .frame(width: Metrics.Control.fieldWidth)
        }
    }

    private func sizeRow(_ options: SandboxOptions) -> some View {
        let fixed = options.isFixedSize(request.source)
        return SettingsFormRow("Size", detail: sizeDetail(options, fixed: fixed)) {
            Picker("Size", selection: $request.size) {
                Text(defaultSizeTitle(options, fixed: fixed)).tag(SandboxSize?.none)
                if !fixed {
                    ForEach(options.sizes) { size in
                        Text(size.label).tag(Optional(size))
                    }
                }
            }
            .labelsHidden()
            .frame(width: Metrics.Control.fieldWidth)
            .disabled(fixed)
        }
    }

    private func startDetail(_ options: SandboxOptions) -> String {
        switch request.source {
        case .snapshot(let id):
            let template = options.snapshots.first { $0.id == id }?.template ?? ""
            return template.isEmpty ? "A snapshot of your own." : "A snapshot of your own, based on \(template)."
        case .defaultTemplate, .template:
            let description = options.templateDescription(of: request.source)
            return description.isEmpty ? "A built-in template." : description
        }
    }

    private func sizeDetail(_ options: SandboxOptions, fixed: Bool) -> String {
        if fixed {
            if case .snapshot = request.source { return "A snapshot keeps the size it was taken at." }
            return "This template runs at one size."
        }
        return options.plan.isEmpty ? "The sizes your instabox plan allows." : "The sizes your \(options.plan) plan allows."
    }

    private func defaultSizeTitle(_ options: SandboxOptions, fixed: Bool) -> String {
        guard let label = options.defaultSizeLabel(for: request.source) else { return "Default" }
        return fixed ? label : "Default (\(label))"
    }

    private static func title(of snapshot: SandboxSnapshot) -> String {
        let name = snapshot.name.isEmpty ? snapshot.id : snapshot.name
        return snapshot.template.isEmpty ? name : "\(name) (\(snapshot.template))"
    }

    private func create() {
        guard request.isValid(in: options) else { return }
        Task {
            if await store.createSandbox(request) { dismiss() }
        }
    }
}
