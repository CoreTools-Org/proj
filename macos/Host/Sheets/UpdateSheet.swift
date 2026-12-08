import SwiftUI

struct UpdateSheet: View {
    @Environment(ProjStore.self) private var store
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Spacing.l) {
            Text(title)
                .font(.ui(Metrics.Size.title, .semibold))
                .foregroundStyle(Theme.text.color)
                .accessibilityAddTraits(.isHeader)
            content
            HStack(spacing: Metrics.Spacing.s) {
                Spacer(minLength: 0)
                actions
            }
        }
        .padding(Metrics.Spacing.xl)
        .frame(width: Metrics.Sheet.width)
        .background(Theme.card.color)
        .interactiveDismissDisabled(store.isUpdating)
        .onDisappear { store.dismissUpdate() }
    }

    private var latest: String {
        store.availableUpdate?.latest.map { "Proj \($0)" } ?? "the latest version"
    }

    private var title: String {
        switch store.updateFlow {
        case .idle: "Update Proj"
        case .running: "Updating Proj"
        case .succeeded(let outcome): outcome.updated ? "Proj is updated" : "Proj is up to date"
        case .failed: "The update did not finish"
        }
    }

    @ViewBuilder
    private var content: some View {
        switch store.updateFlow {
        case .idle:
            Text("This downloads and verifies \(latest), then replaces the installed copy.")
                .font(.ui(Metrics.Size.body))
                .foregroundStyle(Theme.secondaryText.color)
                .fixedSize(horizontal: false, vertical: true)
        case .running(let progress):
            ProgressLog(lines: progress)
        case .succeeded(let outcome):
            Text(summary(outcome))
                .font(.ui(Metrics.Size.body))
                .foregroundStyle(Theme.secondaryText.color)
                .fixedSize(horizontal: false, vertical: true)
        case .failed(let message):
            InlineBanner(tone: .failure, symbol: "xmark.octagon.fill", title: "Could not update", message: message)
        }
    }

    @ViewBuilder
    private var actions: some View {
        switch store.updateFlow {
        case .idle:
            Button("Cancel") { dismiss() }
                .buttonStyle(.proj())
                .keyboardShortcut(.cancelAction)
            Button("Update") { store.startUpdate() }
                .buttonStyle(.proj(.primary))
                .keyboardShortcut(.defaultAction)
        case .running:
            ProgressView()
                .controlSize(.small)
        case .succeeded(let outcome):
            if outcome.updated, outcome.target == .app {
                Button("Later") { dismiss() }
                    .buttonStyle(.proj())
                    .keyboardShortcut(.cancelAction)
                Button("Relaunch") { store.relaunch(from: outcome) }
                    .buttonStyle(.proj(.primary))
                    .keyboardShortcut(.defaultAction)
            } else {
                Button("Done") { dismiss() }
                    .buttonStyle(.proj(.primary))
                    .keyboardShortcut(.defaultAction)
            }
        case .failed:
            Button("Close") { dismiss() }
                .buttonStyle(.proj())
                .keyboardShortcut(.cancelAction)
            Button("Try Again") { store.startUpdate() }
                .buttonStyle(.proj(.primary))
                .keyboardShortcut(.defaultAction)
        }
    }

    private func summary(_ outcome: UpdateOutcome) -> String {
        guard outcome.updated else { return "You already have the latest version." }
        let version = outcome.to.map { "Proj \($0)" } ?? "The new version"
        if outcome.target == .app {
            return "\(version) is installed. Relaunch to start using it."
        }
        return "\(version) is installed for the command line tool."
    }
}

private struct ProgressLog: View {
    let lines: [String]

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: Metrics.Radius.control, style: .continuous)
        ScrollViewReader { proxy in
            ScrollView {
                VStack(alignment: .leading, spacing: Metrics.Spacing.xxs) {
                    if lines.isEmpty {
                        Text("Starting...")
                            .foregroundStyle(Theme.secondaryText.color)
                    }
                    ForEach(Array(lines.enumerated()), id: \.offset) { _, line in
                        Text(line)
                            .foregroundStyle(Theme.text.color)
                    }
                    Color.clear
                        .frame(height: 0)
                        .id(Self.bottom)
                }
                .font(.mono(Metrics.Size.caption))
                .textSelection(.enabled)
                .frame(maxWidth: .infinity, alignment: .leading)
                .padding(Metrics.Spacing.m)
            }
            .onChange(of: lines.count) {
                proxy.scrollTo(Self.bottom, anchor: .bottom)
            }
        }
        .frame(height: Metrics.Updates.logHeight)
        .background(Theme.chipFill.color, in: shape)
        .overlay(shape.strokeBorder(Theme.chipStroke.color, lineWidth: Metrics.Card.borderWidth))
        .accessibilityLabel("Update progress")
    }

    private static let bottom = "bottom"
}
