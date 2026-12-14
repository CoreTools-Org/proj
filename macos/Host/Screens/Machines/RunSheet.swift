import SwiftUI

// starts a command on another machine of the project and shows what it prints or the job it became
struct RunSheet: View {
    let node: LiveNode
    let project: String?

    @Environment(ProjStore.self) private var store
    @Environment(\.dismiss) private var dismiss

    @State private var command = ""
    @State private var directory = ""
    @State private var detach = true
    @State private var stream: JobStream?

    var body: some View {
        if let stream {
            RunProgress(node: node, stream: stream, detached: detach, back: { self.stream = nil }, close: { dismiss() })
        } else {
            form
        }
    }

    private var words: [String]? { CommandText.split(command) }
    private var canRun: Bool { !(words ?? []).isEmpty }

    private var form: some View {
        SheetScaffold(title: "Run on \(node.displayName)", confirmTitle: "Run", canConfirm: canRun, confirm: start) {
            VStack(alignment: .leading, spacing: Metrics.Spacing.l) {
                SettingsGroup {
                    SettingsFormRow("Command", detail: "Read like a shell line: quotes group words. It runs without a shell, so pipes and globs do nothing.") {
                        TextField("cargo test --release", text: $command)
                            .textFieldStyle(.roundedBorder)
                            .font(.mono(Metrics.Size.body))
                            .frame(width: Metrics.Control.fieldWidth + Metrics.Spacing.xl * 2)
                            .onSubmit(start)
                    }
                    SettingsFormRow("Working directory", detail: "Relative to the project root. Empty uses the project root.") {
                        TextField("Optional", text: $directory)
                            .textFieldStyle(.roundedBorder)
                            .frame(width: Metrics.Control.fieldWidth)
                    }
                    ToggleRow(
                        title: "Run in the background",
                        detail: "Start the job and keep it in Jobs. Off waits here and shows its output.",
                        isOn: $detach
                    )
                }
                if words == nil {
                    Text("A quote or a trailing backslash is not closed.")
                        .font(.ui(Metrics.Size.caption))
                        .foregroundStyle(Theme.failure.color)
                }
                Text("\(node.displayName) decides whether the command runs. Depending on its policy it may ask its owner first.")
                    .font(.ui(Metrics.Size.caption))
                    .foregroundStyle(Theme.secondaryText.color)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    private func start() {
        guard canRun, let words, let binary = store.binary else { return }
        let request = RunRequest(machine: node.machineID, project: project, argv: words, cwd: directory, detach: detach)
        let next = JobStream.run(request)
        next.start(binary: binary)
        stream = next
    }
}

private struct RunProgress: View {
    let node: LiveNode
    let stream: JobStream
    let detached: Bool
    let back: () -> Void
    let close: () -> Void

    @Environment(ProjStore.self) private var store

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Spacing.l) {
            Text("Run on \(node.displayName)")
                .font(.ui(Metrics.Size.title, .semibold))
                .foregroundStyle(Theme.text.color)
                .accessibilityAddTraits(.isHeader)
            content
            HStack(spacing: Metrics.Spacing.s) {
                Spacer(minLength: 0)
                if case .failed = stream.phase {
                    Button("Back", action: back)
                        .buttonStyle(.proj())
                }
                if stream.isRunning, !(detached && stream.reference != nil) {
                    Button(detached ? "Cancel" : "Stop Watching") {
                        stream.stop()
                        close()
                    }
                    .buttonStyle(.proj())
                } else {
                    if detached, stream.reference != nil {
                        Button("Show in Jobs") {
                            store.selection = .jobs
                            close()
                        }
                        .buttonStyle(.proj(.primary))
                    }
                    Button("Done", action: close)
                        .buttonStyle(.proj(detached && stream.reference != nil ? .secondary : .primary))
                        .keyboardShortcut(.defaultAction)
                }
            }
        }
        .padding(Metrics.Spacing.xl)
        .frame(width: detached ? Metrics.Sheet.width : Metrics.Remote.logWidth)
        .background(Theme.card.color)
        .onDisappear { stream.stop() }
    }

    @ViewBuilder
    private var content: some View {
        if detached {
            if case .failed(let message) = stream.phase {
                InlineBanner(tone: .failure, symbol: "xmark.octagon.fill", title: "The command did not start", message: message)
            } else if let reference = stream.reference {
                InlineBanner(tone: .success, symbol: "checkmark.circle.fill", title: "The job started", message: reference)
            } else if stream.phase == .finished {
                InlineBanner(tone: .warning, symbol: "exclamationmark.triangle.fill", title: "No job was reported", message: "proj finished without naming a job. Check the Jobs screen before running it again.")
            } else {
                HStack(spacing: Metrics.Spacing.s) {
                    ProgressView().controlSize(.small)
                    Text("Waiting for \(node.displayName) to accept the command. If its policy asks, its owner has to answer first.")
                        .font(.ui(Metrics.Size.caption))
                        .foregroundStyle(Theme.secondaryText.color)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
        } else {
            JobLogView(stream: stream)
        }
    }
}
