import SwiftUI

struct JobsScreen: View {
    @Environment(ProjStore.self) private var store
    @State private var viewing: RemoteJob?

    var body: some View {
        ScreenScaffold("Jobs", subtitle: subtitle) {
            RemoteProjectPicker()
            RefreshRemoteButton { await store.refreshJobs() }
        } content: {
            content
        }
        .task(id: store.activeRemoteProject?.reference) {
            while !Task.isCancelled {
                await store.refreshJobs()
                try? await Task.sleep(for: store.remoteInterval)
            }
        }
        .sheet(item: $viewing) { job in
            JobLogSheet(job: job, project: store.activeRemoteProject?.reference)
        }
    }

    private var subtitle: String {
        guard let jobs = store.remoteJobs.value else { return "Commands running on the machines of a project" }
        let running = jobs.filter(\.isRunning).count
        if jobs.isEmpty { return "No jobs" }
        return running == 0 ? "\(jobs.count) finished" : "\(running) running of \(jobs.count)"
    }

    @ViewBuilder
    private var content: some View {
        if store.activeRemoteProject == nil {
            RemoteIssueView(issue: .noProject, subject: "jobs") {}
        } else if let jobs = store.remoteJobs.value {
            if let error = store.remoteJobs.error {
                InlineBanner(tone: .warning, symbol: "exclamationmark.triangle.fill", title: "Could not refresh the jobs", message: error)
            }
            if jobs.isEmpty {
                EmptyState(
                    glyph: .symbol("terminal"),
                    title: "No jobs",
                    message: "Run a command on another machine from the Machines screen, or with proj exec, and it appears here."
                ) {
                    Button("Open Machines") { store.selection = .machines }
                        .buttonStyle(.proj(.primary))
                }
                .frame(minHeight: Metrics.Window.minHeight / 2)
            } else {
                SettingsGroup {
                    ForEach(jobs.sorted(by: Self.order)) { job in
                        JobRow(job: job) { viewing = job }
                    }
                }
            }
        } else if let error = store.remoteJobs.error {
            RemoteIssueView(issue: RemoteIssue(message: error), subject: "jobs") {
                Task { await store.refreshJobs() }
            }
        } else {
            SkeletonList()
        }
    }

    private static func order(_ left: RemoteJob, _ right: RemoteJob) -> Bool {
        if left.isRunning != right.isRunning { return left.isRunning }
        return left.createdMs > right.createdMs
    }
}

private struct JobRow: View {
    let job: RemoteJob
    let showLogs: () -> Void

    @Environment(ProjStore.self) private var store
    @State private var confirmingKill = false

    private static let signals = ["INT", "TERM", "HUP", "QUIT", "USR1", "USR2", "KILL"]

    var body: some View {
        HStack(spacing: Metrics.Spacing.m) {
            VStack(alignment: .leading, spacing: Metrics.Spacing.xxs) {
                Text(job.commandPreview)
                    .font(.mono(Metrics.Size.body, .medium))
                    .foregroundStyle(Theme.text.color)
                    .lineLimit(2)
                    .truncationMode(.tail)
                    .textSelection(.enabled)
                    .help(job.commandPreview)
                Text(detail)
                    .font(.ui(Metrics.Size.small))
                    .foregroundStyle(Theme.secondaryText.color)
                    .lineLimit(1)
            }
            Spacer(minLength: Metrics.Spacing.m)
            StatusPill(text: stateText, tone: tone)
            Button("Logs", action: showLogs)
                .buttonStyle(.proj())
            if job.isRunning {
                Button("Kill") { confirmingKill = true }
                    .buttonStyle(.proj(.destructive))
                    .disabled(busy)
            }
            actions
        }
        .padding(.horizontal, Metrics.Spacing.l)
        .padding(.vertical, Metrics.Spacing.m)
        .confirmationDialog("End this job?", isPresented: $confirmingKill, titleVisibility: .visible) {
            Button("Kill Job", role: .destructive) {
                Task { await store.killJob(job) }
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("The job gets TERM, then KILL after a short grace. Work it has not saved is lost.")
        }
        .accessibilityElement(children: .contain)
    }

    private var actions: some View {
        Menu {
            if job.isRunning {
                Button("Wait for It") { Task { await store.waitForJob(job) } }
                Menu("Send Signal") {
                    ForEach(Self.signals, id: \.self) { signal in
                        Button(signal) { Task { await store.signalJob(job, signal: signal) } }
                    }
                }
            } else {
                Button("Forget") { Task { await store.forgetJob(job) } }
            }
            Button("Copy Reference") { Pasteboard.copy(job.reference) }
        } label: {
            Image(systemName: "ellipsis")
        }
        .menuStyle(.borderlessButton)
        .menuIndicator(.hidden)
        .frame(width: Metrics.Control.iconButton)
        .disabled(busy)
        .accessibilityLabel("More actions")
    }

    private var busy: Bool { store.isBusy("job-\(job.reference)") }

    private var stateText: String {
        switch job.state {
        case "pending": "Pending"
        case "running": "Running"
        default:
            if let signal = job.signal { "Signal \(signal)" } else if let code = job.code { "Exit \(code)" } else { "Ended" }
        }
    }

    private var tone: Tone {
        if job.isRunning { return .info }
        if job.succeeded { return .success }
        return job.reason == "killed" || job.reason == "caller-revoked" ? .warning : .failure
    }

    private var detail: String {
        var parts = [job.machineName, "Started \(Format.relative(job.startedAt))"]
        if let elapsed = job.elapsedMs, job.isFinished { parts.append(Format.duration(milliseconds: elapsed)) }
        if let reason = job.reason, reason != "normal", job.isFinished { parts.append(reason.replacingOccurrences(of: "-", with: " ")) }
        if job.pty { parts.append("Terminal") }
        return parts.joined(separator: "  \u{00B7}  ")
    }
}

struct JobLogSheet: View {
    let job: RemoteJob

    @Environment(ProjStore.self) private var store
    @Environment(\.dismiss) private var dismiss
    @State private var stream: JobStream

    init(job: RemoteJob, project: String?) {
        self.job = job
        _stream = State(initialValue: JobStream.logs(of: job, project: project))
    }

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Spacing.l) {
            VStack(alignment: .leading, spacing: Metrics.Spacing.xs) {
                Text("Job output")
                    .font(.ui(Metrics.Size.title, .semibold))
                    .foregroundStyle(Theme.text.color)
                    .accessibilityAddTraits(.isHeader)
                Text(job.commandPreview)
                    .font(.mono(Metrics.Size.caption))
                    .foregroundStyle(Theme.secondaryText.color)
                    .lineLimit(3)
                    .textSelection(.enabled)
            }
            JobLogView(stream: stream)
            HStack(spacing: Metrics.Spacing.s) {
                Spacer(minLength: 0)
                Button("Done") { dismiss() }
                    .buttonStyle(.proj(.primary))
                    .keyboardShortcut(.defaultAction)
            }
        }
        .padding(Metrics.Spacing.xl)
        .frame(width: Metrics.Remote.logWidth)
        .background(Theme.card.color)
        .onAppear {
            if let binary = store.binary { stream.start(binary: binary) }
        }
        .onDisappear { stream.stop() }
    }
}
