import SwiftUI

struct SandboxesScreen: View {
    @Environment(ProjStore.self) private var store

    var body: some View {
        ScreenScaffold("Sandboxes", subtitle: subtitle) {
            if canCreate {
                Button {
                    store.presentNewSandbox()
                } label: {
                    Label("New Sandbox", systemImage: "plus")
                }
                .buttonStyle(.proj(.primary))
            }
            Button {
                Task { await store.refreshSandboxes() }
            } label: {
                Image(systemName: "arrow.clockwise")
            }
            .buttonStyle(.proj(.icon))
            .help("Refresh")
            .accessibilityLabel("Refresh")
        } content: {
            if !store.isSignedIn {
                InlineBanner(
                    tone: .info,
                    symbol: "person.crop.circle.badge.questionmark",
                    title: "Sign in to create sandboxes",
                    message: "A sandbox signs in to your proj account with a single-use enrollment key."
                ) {
                    Button("Go to Account") { store.selection = .account }
                        .buttonStyle(.proj(.primary))
                }
            }
            SandboxKeySection()
            boxes
        }
    }

    private var canCreate: Bool {
        if case .valid? = store.sandboxKey.value, store.isSignedIn { true } else { false }
    }

    private var subtitle: String {
        guard let boxes = store.sandboxes.value else { return "Cloud boxes that mount a project" }
        return boxes.count == 1 ? "1 box" : "\(boxes.count) boxes"
    }

    @ViewBuilder
    private var boxes: some View {
        if let error = store.sandboxes.error, store.sandboxes.value == nil {
            InlineBanner(tone: .failure, symbol: "xmark.octagon.fill", title: "Could not load sandboxes", message: error) {
                Button("Try Again") { Task { await store.refreshSandboxes() } }
                    .buttonStyle(.proj())
            }
        } else if let boxes = store.sandboxes.value {
            if boxes.isEmpty {
                EmptyState(
                    glyph: .symbol("shippingbox"),
                    title: "No sandboxes yet",
                    message: "A sandbox is an instabox machine that installs proj, signs in and mounts one of your projects."
                ) {
                    if canCreate {
                        Button("New Sandbox") { store.presentNewSandbox() }
                            .buttonStyle(.proj(.primary))
                    }
                }
                .frame(minHeight: Metrics.Window.minHeight / 3)
            } else {
                VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
                    SectionHeader("Boxes")
                    SettingsGroup {
                        ForEach(boxes) { box in
                            SandboxRow(box: box)
                        }
                    }
                }
            }
        } else if store.sandboxKey.isLoading {
            SkeletonList(rows: 2)
        }
    }
}

private struct SandboxKeySection: View {
    @Environment(ProjStore.self) private var store
    @State private var key = ""
    @State private var confirmingRemove = false

    var body: some View {
        switch store.sandboxKey.value {
        case .valid(let info)?:
            SettingsSection("instabox key") {
                SettingsFormRow(info.account.isEmpty ? "Key is valid" : info.account, detail: "Stored on this Mac and never sent to proj cloud.") {
                    Button("Remove Key") { confirmingRemove = true }
                        .buttonStyle(.proj(.destructive))
                        .disabled(store.isBusy("sandboxKey"))
                }
                if !info.source.isEmpty {
                    DetailRow(label: "Source", value: info.source, monospaced: true)
                }
                if !info.sizes.isEmpty {
                    DetailRow(label: "Allowed sizes", value: info.sizes.joined(separator: "; "))
                }
            }
            .confirmationDialog("Remove the instabox key?", isPresented: $confirmingRemove, titleVisibility: .visible) {
                Button("Remove Key", role: .destructive) {
                    Task { await store.removeSandboxKey() }
                }
                Button("Cancel", role: .cancel) {}
            } message: {
                Text("Existing boxes keep running. You need the key again to list, create or stop them from this Mac.")
            }
        case .absent?:
            SettingsSection("instabox key") {
                SettingsFormRow("API key", detail: "Create one in your instabox account. proj checks it, then stores it on this Mac only.") {
                    HStack(spacing: Metrics.Spacing.s) {
                        SecureField("ibk_...", text: $key)
                            .textFieldStyle(.roundedBorder)
                            .frame(width: Metrics.Control.fieldWidth)
                            .onSubmit(save)
                        Button("Save", action: save)
                            .buttonStyle(.proj(.primary))
                            .disabled(trimmed.isEmpty || store.isBusy("sandboxKey"))
                    }
                }
            }
        case nil:
            if let error = store.sandboxKey.error {
                InlineBanner(tone: .failure, symbol: "key.slash", title: "Could not check the instabox key", message: error) {
                    Button("Try Again") { Task { await store.refreshSandboxes() } }
                        .buttonStyle(.proj())
                    Button("Remove Key") { confirmingRemove = true }
                        .buttonStyle(.proj(.destructive))
                }
                .confirmationDialog("Remove the instabox key?", isPresented: $confirmingRemove, titleVisibility: .visible) {
                    Button("Remove Key", role: .destructive) {
                        Task { await store.removeSandboxKey() }
                    }
                    Button("Cancel", role: .cancel) {}
                }
            }
        }
    }

    private var trimmed: String { key.trimmingCharacters(in: .whitespacesAndNewlines) }

    private func save() {
        guard !trimmed.isEmpty else { return }
        let value = trimmed
        Task {
            if await store.saveSandboxKey(value) { key = "" }
        }
    }
}

private struct SandboxRow: View {
    let box: SandboxBox

    @Environment(ProjStore.self) private var store
    @State private var confirmingDelete = false

    var body: some View {
        HStack(spacing: Metrics.Spacing.m) {
            Image(systemName: "shippingbox")
                .font(.ui(Metrics.Size.title))
                .foregroundStyle(Theme.secondaryText.color)
                .frame(width: Metrics.Sidebar.rowIconWidth + Metrics.Spacing.s)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: Metrics.Spacing.xxs) {
                Text(box.name)
                    .font(.ui(Metrics.Size.body, .medium))
                    .foregroundStyle(Theme.text.color)
                Text(detail)
                    .font(.ui(Metrics.Size.small))
                    .foregroundStyle(Theme.secondaryText.color)
            }
            Spacer(minLength: Metrics.Spacing.m)
            StatusPill(text: box.state.isEmpty ? "Unknown" : box.state.capitalized, tone: tone)
            if box.isRunning {
                Button("Stop proj") {
                    Task { await store.stopSandbox(box, choice: .keep) }
                }
                .buttonStyle(.proj())
                .disabled(busy)
                Button("Pause") {
                    Task { await store.stopSandbox(box, choice: .pause) }
                }
                .buttonStyle(.proj())
                .disabled(busy)
            }
            Button {
                confirmingDelete = true
            } label: {
                Image(systemName: "trash")
            }
            .buttonStyle(.proj(.icon))
            .help("Delete box")
            .accessibilityLabel("Delete box")
            .disabled(busy)
        }
        .padding(.horizontal, Metrics.Spacing.l)
        .padding(.vertical, Metrics.Spacing.m)
        .confirmationDialog("Delete \(box.name)?", isPresented: $confirmingDelete, titleVisibility: .visible) {
            Button("Delete Box", role: .destructive) {
                Task { await store.stopSandbox(box, choice: .delete) }
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("The box and everything on it are deleted from instabox.")
        }
        .accessibilityElement(children: .contain)
    }

    private var busy: Bool { store.isBusy("sandbox-\(box.id)") }

    private var tone: Tone {
        if box.isRunning { return .success }
        return box.isPaused ? .neutral : .warning
    }

    private var detail: String {
        var parts: [String] = []
        if !box.projectLabel.isEmpty { parts.append(box.projectLabel) }
        if !box.server.isEmpty { parts.append(box.server) }
        return parts.isEmpty ? "No project recorded" : parts.joined(separator: "  \u{00B7}  ")
    }
}
