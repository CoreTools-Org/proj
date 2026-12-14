import SwiftUI

// what one online machine reports about itself, asked over its end-to-end session
struct NodeDetailSheet: View {
    let node: LiveNode
    let project: String?
    let runHere: () -> Void

    @Environment(ProjStore.self) private var store
    @State private var inventory = Remote<MachineInventory>()

    var body: some View {
        SheetScaffold(
            title: node.displayName,
            confirmTitle: "Run Command Here",
            cancelTitle: "Done",
            canConfirm: node.canRunHere,
            confirm: runHere
        ) {
            VStack(alignment: .leading, spacing: Metrics.Spacing.l) {
                SettingsGroup {
                    DetailRow(label: "Machine", value: node.machineID, monospaced: true)
                    DetailRow(label: "Fingerprint", value: node.fpr, monospaced: true)
                    DetailRow(label: "Role", value: node.role.capitalized)
                    DetailRow(label: "Reached through", value: node.via.isEmpty ? "Unknown" : node.via)
                    DetailRow(label: "Last heard", value: Format.ago(milliseconds: node.seenMsAgo))
                }
                inventoryView
                if !node.canRunHere {
                    Text(reason)
                        .font(.ui(Metrics.Size.caption))
                        .foregroundStyle(Theme.secondaryText.color)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        }
        .task { await load() }
    }

    @ViewBuilder
    private var inventoryView: some View {
        if let value = inventory.value {
            SettingsGroup {
                DetailRow(label: "System", value: "\(value.os)/\(value.arch)")
                DetailRow(label: "Proj version", value: value.version)
                DetailRow(label: "CPUs", value: "\(value.cpus), \(String(format: "%.1f", value.cpuFree)) free, load \(String(format: "%.2f", value.load1))")
                DetailRow(label: "Memory", value: "\(Format.bytes(value.memAvail)) of \(Format.bytes(value.memTotal)) available")
                DetailRow(label: "Jobs", value: "\(value.jobsRunning) of \(value.jobsMax) running")
                DetailRow(label: "Remote commands", value: value.caps.exec ? "On, \(value.execMode)" : "Not supported")
                DetailRow(label: "Terminal jobs", value: value.caps.pty ? "Yes" : "No")
                DetailRow(label: "Memory limit", value: value.caps.memLimit ? "Yes" : "No")
                DetailRow(label: "Shared files", value: value.caps.shared ? "Yes" : "No")
            }
        } else if let error = inventory.error {
            InlineBanner(tone: .warning, symbol: "exclamationmark.triangle.fill", title: "The machine did not answer", message: error) {
                Button("Try Again") { Task { await load() } }
                    .buttonStyle(.proj())
            }
        } else {
            HStack(spacing: Metrics.Spacing.s) {
                ProgressView().controlSize(.small)
                Text("Asking \(node.displayName) about itself")
                    .font(.ui(Metrics.Size.caption))
                    .foregroundStyle(Theme.secondaryText.color)
            }
        }
    }

    private var reason: String {
        if node.isSelf { return "This is the Mac you are using." }
        if node.stale { return "This machine has not been heard from lately." }
        if node.exec.mode == "off" { return "Remote commands are off on this machine." }
        if !node.exec.you { return "This machine does not take remote commands from you. Its owner changes that in its exec policy." }
        return "Remote commands are not available on this machine."
    }

    private func load() async {
        guard let client = store.client else { return }
        inventory.begin()
        let machine = node.machineID
        switch await attempt({ try await client.machineInventory(machine: machine, project: project) }) {
        case .success(let value): inventory.succeed(value)
        case .failure(let error): inventory.fail(error.localizedDescription)
        }
    }
}
