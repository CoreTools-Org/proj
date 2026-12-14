import SwiftUI

// who may run commands on this Mac; every read and every edit goes through `proj exec policy`
struct RemoteCommandsSection: View {
    @Environment(ProjStore.self) private var store

    var body: some View {
        if let policy = store.execPolicy.value {
            VStack(alignment: .leading, spacing: Metrics.Screen.sectionSpacing) {
                ForEach(policy.warnings, id: \.self) { warning in
                    InlineBanner(tone: .warning, symbol: "exclamationmark.triangle.fill", title: "Policy warning", message: warning)
                }
                DefaultModeSection(policy: policy)
                CallersSection(policy: policy)
                AuditSection()
            }
        } else if let error = store.execPolicy.error {
            InlineBanner(tone: .failure, symbol: "xmark.octagon.fill", title: "Could not read the remote command policy", message: error) {
                Button("Try Again") { Task { await store.refreshPolicy() } }
                    .buttonStyle(.proj())
            }
        } else {
            SkeletonList(rows: 2)
        }
    }
}

private struct DefaultModeSection: View {
    let policy: ExecPolicy

    @Environment(ProjStore.self) private var store
    @State private var requested: ExecMode?

    var body: some View {
        SettingsSection("Remote commands") {
            SettingsFormRow("Run commands from other machines", detail: policy.execMode.explanation) {
                Picker("Mode", selection: Binding(
                    get: { policy.execMode },
                    set: { choose($0) }
                )) {
                    ForEach(ExecMode.allCases) { mode in
                        Text(mode.title).tag(mode)
                    }
                }
                .labelsHidden()
                .pickerStyle(.menu)
                .frame(width: Metrics.Control.fieldWidth / 2)
                .disabled(store.isBusy("execPolicy"))
            }
            if !policy.promptTimeout.isEmpty {
                DetailRow(label: "Time to answer a prompt", value: policy.promptTimeout)
            }
            DetailRow(label: "Jobs at once", value: "\(policy.limits.jobs), \(policy.limits.jobsPerCaller) per machine")
            DetailRow(label: "Starts per minute", value: "\(policy.limits.spawnsPerMin)")
            if !policy.limits.wall.isEmpty {
                DetailRow(label: "Time limit", value: policy.limits.wall)
            }
            if !policy.limits.ring.isEmpty {
                DetailRow(label: "Output kept per job", value: policy.limits.ring)
            }
            if let cpu = policy.limits.cpu { DetailRow(label: "CPU time limit", value: cpu) }
            if let mem = policy.limits.mem { DetailRow(label: "Memory limit", value: mem) }
            if policy.allowRoot { DetailRow(label: "May run as root", value: "Yes") }
            if policy.cwdAny { DetailRow(label: "May use any directory", value: "Yes") }
            if !policy.path.isEmpty {
                SettingsFormRow("Policy file", detail: Format.shortPath(policy.path)) {
                    RevealButton(path: policy.path)
                }
            }
        }
        .confirmationDialog("Allow every command?", isPresented: Binding(
            get: { requested != nil },
            set: { if !$0 { requested = nil } }
        ), titleVisibility: .visible) {
            Button("Allow All", role: .destructive) {
                if let mode = requested { apply(mode) }
                requested = nil
            }
            Button("Cancel", role: .cancel) { requested = nil }
        } message: {
            Text("Every approved editor can run any command on this Mac without a prompt, as you. Use it only on a machine you can throw away.")
        }
    }

    private func choose(_ mode: ExecMode) {
        guard mode != policy.execMode else { return }
        if mode == .allowAll {
            requested = mode
        } else {
            apply(mode)
        }
    }

    private func apply(_ mode: ExecMode) {
        Task { await store.editPolicy { try await $0.setExecMode(mode) } }
    }
}

private struct CallersSection: View {
    let policy: ExecPolicy

    @Environment(ProjStore.self) private var store
    @State private var newCaller = ""

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
            SectionHeader("Machines with their own rules")
            ForEach(policy.callers) { caller in
                CallerCard(caller: caller, fallback: policy.execMode)
            }
            SettingsGroup {
                SettingsFormRow("Add a machine", detail: "An approved machine's name or fingerprint prefix, or its key id. It starts with the default above.") {
                    HStack(spacing: Metrics.Spacing.s) {
                        TextField("Name or fingerprint", text: $newCaller)
                            .textFieldStyle(.roundedBorder)
                            .frame(width: Metrics.Control.fieldWidth)
                            .onSubmit(add)
                        Button("Add", action: add)
                            .buttonStyle(.proj())
                            .disabled(trimmed.isEmpty || store.isBusy("execPolicy"))
                    }
                }
            }
        }
    }

    private var trimmed: String { newCaller.trimmingCharacters(in: .whitespaces) }

    private func add() {
        guard !trimmed.isEmpty else { return }
        let caller = trimmed
        let mode = policy.execMode
        Task {
            if await store.editPolicy({ try await $0.setExecMode(mode, caller: caller) }) { newCaller = "" }
        }
    }
}

private struct CallerCard: View {
    let caller: PolicyCaller
    let fallback: ExecMode

    @Environment(ProjStore.self) private var store
    @State private var pattern = ""
    @State private var confirmingRemove = false

    var body: some View {
        Panel {
            VStack(alignment: .leading, spacing: Metrics.Spacing.m) {
                HStack(spacing: Metrics.Spacing.m) {
                    VStack(alignment: .leading, spacing: Metrics.Spacing.xxs) {
                        Text(caller.displayName)
                            .font(.ui(Metrics.Size.body, .medium))
                            .foregroundStyle(Theme.text.color)
                        Text(caller.fpr)
                            .font(.mono(Metrics.Size.small))
                            .foregroundStyle(Theme.secondaryText.color)
                            .textSelection(.enabled)
                    }
                    Spacer(minLength: Metrics.Spacing.m)
                    Picker("Mode", selection: Binding(
                        get: { caller.execMode ?? fallback },
                        set: { mode in Task { await store.editPolicy { try await $0.setExecMode(mode, caller: caller.key) } } }
                    )) {
                        ForEach(ExecMode.allCases) { mode in
                            Text(mode.title).tag(mode)
                        }
                    }
                    .labelsHidden()
                    .pickerStyle(.menu)
                    .frame(width: Metrics.Control.fieldWidth / 2)
                    Button("Remove") { confirmingRemove = true }
                        .buttonStyle(.proj(.destructive))
                }
                if caller.mode == nil {
                    Text("Uses the default mode.")
                        .font(.ui(Metrics.Size.small))
                        .foregroundStyle(Theme.secondaryText.color)
                }
                entries("Allowed commands", caller.allow, symbol: "checkmark.circle", tone: .success)
                entries("Refused commands", caller.deny, symbol: "xmark.circle", tone: .failure)
                entries("Allowed shell strings", caller.shell, symbol: "terminal", tone: .info)
                HStack(spacing: Metrics.Spacing.s) {
                    TextField("Pattern, such as cargo test **", text: $pattern)
                        .textFieldStyle(.roundedBorder)
                        .font(.mono(Metrics.Size.body))
                    Button("Allow") { add { try await $0.allowCommand(pattern, caller: caller.key) } }
                        .buttonStyle(.proj())
                    Button("Refuse") { add { try await $0.denyCommand(pattern, caller: caller.key) } }
                        .buttonStyle(.proj())
                    Button("Shell String") { add { try await $0.allowShell(pattern, caller: caller.key) } }
                        .buttonStyle(.proj())
                }
                .disabled(trimmed.isEmpty || store.isBusy("execPolicy"))
            }
        }
        .confirmationDialog("Remove the rules for \(caller.displayName)?", isPresented: $confirmingRemove, titleVisibility: .visible) {
            Button("Remove Machine", role: .destructive) {
                Task { await store.editPolicy { try await $0.removePolicy(caller: caller.key) } }
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("Its commands fall back to the default mode.")
        }
    }

    private var trimmed: String { pattern.trimmingCharacters(in: .whitespaces) }

    private func add(_ work: @escaping (ProjClient) async throws -> Void) {
        Task {
            if await store.editPolicy(work) { pattern = "" }
        }
    }

    @ViewBuilder
    private func entries(_ title: String, _ values: [String], symbol: String, tone: Tone) -> some View {
        if !values.isEmpty {
            VStack(alignment: .leading, spacing: Metrics.Spacing.xs) {
                Text(title)
                    .font(.ui(Metrics.Size.small, .semibold))
                    .foregroundStyle(Theme.secondaryText.color)
                ForEach(values, id: \.self) { value in
                    HStack(spacing: Metrics.Spacing.s) {
                        Image(systemName: symbol)
                            .foregroundStyle(tone.color)
                            .accessibilityHidden(true)
                        Text(verbatim: CommandText.visible(value))
                            .font(.mono(Metrics.Size.caption))
                            .foregroundStyle(Theme.text.color)
                            .textSelection(.enabled)
                            .fixedSize(horizontal: false, vertical: true)
                        Spacer(minLength: Metrics.Spacing.s)
                        Button {
                            Task { await store.editPolicy { try await $0.removePolicy(caller: caller.key, pattern: value) } }
                        } label: {
                            Image(systemName: "minus.circle")
                        }
                        .buttonStyle(.proj(.icon))
                        .help("Remove this rule")
                        .accessibilityLabel("Remove \(value)")
                        .disabled(store.isBusy("execPolicy"))
                    }
                }
            }
        }
    }
}

private struct AuditSection: View {
    @Environment(ProjStore.self) private var store

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
            SectionHeader("Recent activity")
            if let entries = store.execAudit.value {
                if entries.isEmpty {
                    Text("No remote command has been started or refused on this Mac yet.")
                        .font(.ui(Metrics.Size.caption))
                        .foregroundStyle(Theme.secondaryText.color)
                        .padding(.leading, Metrics.Spacing.xs)
                } else {
                    SettingsGroup {
                        ForEach(entries.reversed()) { entry in
                            AuditRow(entry: entry)
                        }
                    }
                }
            } else if let error = store.execAudit.error {
                InlineBanner(tone: .warning, symbol: "exclamationmark.triangle.fill", title: "Could not read the audit log", message: error)
            } else {
                SkeletonList(rows: 1)
            }
        }
    }
}

private struct AuditRow: View {
    let entry: AuditEntry

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Spacing.xs) {
            HStack(spacing: Metrics.Spacing.s) {
                Text(title)
                    .font(.ui(Metrics.Size.row, .medium))
                    .foregroundStyle(Theme.text.color)
                StatusPill(text: entry.targetSide ? "On this Mac" : "From this Mac")
                if let decision = entry.decision {
                    StatusPill(text: decision.capitalized, tone: decision == "run" || decision == "allow" ? .success : .warning)
                }
                Spacer(minLength: Metrics.Spacing.m)
                Text(entry.date.formatted(date: .abbreviated, time: .standard))
                    .font(.ui(Metrics.Size.small))
                    .foregroundStyle(Theme.secondaryText.color)
                    .monospacedDigit()
            }
            if !entry.command.isEmpty {
                Text(verbatim: CommandText.visible(entry.command))
                    .font(.mono(Metrics.Size.caption))
                    .foregroundStyle(Theme.text.color)
                    .textSelection(.enabled)
                    .fixedSize(horizontal: false, vertical: true)
            }
            if let reason = entry.reason {
                Text(reason)
                    .font(.ui(Metrics.Size.small))
                    .foregroundStyle(Theme.secondaryText.color)
            }
        }
        .padding(.horizontal, Metrics.Spacing.l)
        .padding(.vertical, Metrics.Spacing.m)
        .frame(maxWidth: .infinity, alignment: .leading)
        .accessibilityElement(children: .combine)
    }

    private var title: String {
        let who = entry.name.isEmpty ? "A machine" : CommandText.visible(entry.name)
        switch entry.kind {
        case "spawn": return "\(who) started a command"
        case "refuse": return "\(who) was refused"
        case "signal": return "Signal for \(who)"
        case "input": return "Input from \(who)"
        case "exit": return "A command of \(who) ended"
        case "revoke": return "\(who) was revoked"
        default: return who
        }
    }
}
