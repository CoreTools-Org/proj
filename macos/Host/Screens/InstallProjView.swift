import SwiftUI

struct InstallProjView: View {
    @Environment(ProjStore.self) private var store

    var body: some View {
        EmptyState(
            title: "Install proj",
            message: "This app drives the proj command line tool, which is not installed on this Mac. Run the installer in Terminal, then check again."
        ) {
            VStack(spacing: Metrics.Spacing.m) {
                Text(ProjLocator.installCommand)
                    .font(.mono(Metrics.Size.caption))
                    .foregroundStyle(Theme.text.color)
                    .textSelection(.enabled)
                    .padding(.horizontal, Metrics.Spacing.m)
                    .padding(.vertical, Metrics.Spacing.s)
                    .background(Theme.chipFill.color, in: RoundedRectangle(cornerRadius: Metrics.Radius.control, style: .continuous))
                HStack(spacing: Metrics.Spacing.s) {
                    CopyButton(text: ProjLocator.installCommand, title: "Copy command")
                    Button("Check Again") {
                        Task { await store.locateCLI() }
                    }
                    .buttonStyle(.proj(.primary))
                }
            }
        }
    }
}
