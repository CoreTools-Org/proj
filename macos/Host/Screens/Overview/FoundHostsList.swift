import SwiftUI

// hosts a joining session discovered on the network; picking one sends `join N` to its stdin
struct FoundHostsList: View {
    let hosts: [FoundHost]
    let owned: ManagedSession

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
            SectionHeader("Hosts on this network")
            SettingsGroup {
                ForEach(hosts) { host in
                    HStack(spacing: Metrics.Spacing.m) {
                        VStack(alignment: .leading, spacing: Metrics.Spacing.xxs) {
                            Text(host.label.isEmpty ? host.addr : host.label)
                                .font(.ui(Metrics.Size.body, .medium))
                                .foregroundStyle(Theme.text.color)
                            Text(host.addr)
                                .font(.mono(Metrics.Size.small))
                                .foregroundStyle(Theme.secondaryText.color)
                        }
                        Spacer(minLength: Metrics.Spacing.m)
                        if host.paired {
                            StatusPill(text: "Paired", tone: .success)
                        }
                        Button("Join") { owned.send("join \(host.index)") }
                            .buttonStyle(.proj(.primary))
                    }
                    .padding(.horizontal, Metrics.Spacing.l)
                    .padding(.vertical, Metrics.Spacing.s)
                }
            }
        }
    }
}
