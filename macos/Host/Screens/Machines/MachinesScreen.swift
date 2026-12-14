import SwiftUI

struct MachinesScreen: View {
    @Environment(ProjStore.self) private var store

    var body: some View {
        ScreenScaffold("Machines", subtitle: subtitle) {
            RefreshButton()
        } content: {
            LiveNodesSection()
            VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
                SectionHeader("Signed in to your account")
                accountMachines
            }
        }
    }

    @ViewBuilder
    private var accountMachines: some View {
        if !store.isSignedIn {
            signedOut
        } else if let machines = store.machines.value {
            if machines.isEmpty {
                EmptyState(
                    glyph: .symbol("desktopcomputer"),
                    title: "No machines yet",
                    message: "Machines appear here once they sign in to your account."
                )
                .frame(minHeight: Metrics.Window.minHeight / 2)
            } else {
                SettingsGroup {
                    ForEach(machines) { machine in
                        MachineRow(machine: machine)
                    }
                }
            }
        } else if let error = store.machines.error {
            InlineBanner(tone: .failure, symbol: "xmark.octagon.fill", title: "Could not load machines", message: error) {
                Button("Try Again") { Task { await store.refreshCloud() } }
                    .buttonStyle(.proj())
            }
        } else {
            SkeletonList()
        }
    }

    private var subtitle: String {
        guard let machines = store.machines.value else { return "Machines signed in to your account" }
        return machines.count == 1 ? "1 machine" : "\(machines.count) machines"
    }

    private var signedOut: some View {
        InlineBanner(
            tone: .info,
            symbol: "person.crop.circle.badge.questionmark",
            title: "Sign in to see your machines",
            message: "Machines belong to a proj cloud account."
        ) {
            Button("Go to Account") { store.selection = .account }
                .buttonStyle(.proj(.primary))
        }
    }
}

private struct MachineRow: View {
    let machine: Machine

    @Environment(ProjStore.self) private var store
    @State private var confirmingRevoke = false

    var body: some View {
        HStack(spacing: Metrics.Spacing.m) {
            Image(systemName: symbol)
                .font(.ui(Metrics.Size.title))
                .foregroundStyle(Theme.secondaryText.color)
                .frame(width: Metrics.Sidebar.rowIconWidth + Metrics.Spacing.s)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: Metrics.Spacing.xxs) {
                Text(machine.name)
                    .font(.ui(Metrics.Size.body, .medium))
                    .foregroundStyle(Theme.text.color)
                Text(detail)
                    .font(.ui(Metrics.Size.small))
                    .foregroundStyle(Theme.secondaryText.color)
            }
            Spacer(minLength: Metrics.Spacing.m)
            if machine.current {
                StatusPill(text: "This Mac", tone: .accent)
            }
            if machine.isOnline() {
                StatusPill(text: "Online", tone: .success)
            }
            if !machine.current {
                Button("Revoke") { confirmingRevoke = true }
                    .buttonStyle(.proj(.destructive))
                    .disabled(store.isBusy("revoke-\(machine.id)"))
            }
        }
        .padding(.horizontal, Metrics.Spacing.l)
        .padding(.vertical, Metrics.Spacing.m)
        .confirmationDialog("Revoke \(machine.name)?", isPresented: $confirmingRevoke, titleVisibility: .visible) {
            Button("Revoke Machine", role: .destructive) {
                Task { await store.revoke(machine) }
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("It is signed out of your account and has to sign in again.")
        }
        .accessibilityElement(children: .contain)
    }

    private var symbol: String {
        switch machine.os.lowercased() {
        case "macos", "darwin": "laptopcomputer"
        case "linux": "server.rack"
        default: "desktopcomputer"
        }
    }

    private var detail: String {
        var parts: [String] = []
        let system = [machine.os, machine.arch].filter { !$0.isEmpty }.joined(separator: "/")
        if !system.isEmpty { parts.append(system) }
        if let seen = machine.lastSeen {
            parts.append("Seen \(Format.relative(seen))")
        } else {
            parts.append("Never seen")
        }
        return parts.joined(separator: "  \u{00B7}  ")
    }
}
