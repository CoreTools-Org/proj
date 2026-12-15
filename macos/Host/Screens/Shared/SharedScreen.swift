import SwiftUI
import UniformTypeIdentifiers

struct SharedScreen: View {
    // the poll starts over when the CLI appears or the set of projects it can ask about changes
    private struct PollKey: Equatable {
        let binary: URL?
        let references: [String]
    }

    @Environment(ProjStore.self) private var store
    @State private var staged: StagedFiles?
    @State private var skippedFolders = 0

    var body: some View {
        ScreenScaffold("Shared", subtitle: subtitle) {
            RefreshRemoteButton { await store.refreshShared() }
        } content: {
            content
        }
        .task(id: PollKey(binary: store.binary, references: store.sharedTargets.map(\.reference))) {
            while !Task.isCancelled {
                await store.refreshShared()
                try? await Task.sleep(for: store.sharedInterval)
            }
        }
        .sheet(item: $staged) { staged in
            SharedPutSheet(files: staged.urls, project: staged.project)
        }
    }

    private var subtitle: String {
        let counts = store.sharedProjects.values.compactMap { $0.files.value?.count }
        guard !counts.isEmpty else { return "Files shared between the machines of a project" }
        let total = counts.reduce(0, +)
        let files = total == 1 ? "1 file" : "\(total) files"
        return counts.count == 1 ? files : "\(files) in \(counts.count) projects"
    }

    @ViewBuilder
    private var content: some View {
        let projects = store.remoteProjects
        if projects.isEmpty {
            RemoteIssueView(issue: .noProject, subject: "shared files") {}
        } else if projects.allSatisfy(\.needsSession) {
            RemoteIssueView(issue: .noSession, subject: "shared files") {}
        } else {
            VStack(alignment: .leading, spacing: Metrics.Screen.sectionSpacing) {
                if skippedFolders > 0 {
                    InlineBanner(
                        tone: .info,
                        symbol: "folder",
                        title: skippedFolders == 1 ? "A folder was skipped" : "\(skippedFolders) folders were skipped",
                        message: "Only files can be shared."
                    ) {
                        Button("Dismiss") { skippedFolders = 0 }
                            .buttonStyle(.proj())
                    }
                }
                ForEach(projects) { project in
                    if project.id != projects.first?.id {
                        Rectangle()
                            .fill(Theme.subtleDivider.color)
                            .frame(height: Metrics.Card.borderWidth)
                    }
                    SharedProjectSection(
                        project: project,
                        state: store.sharedProjects[project.reference],
                        choose: { choose(into: project) },
                        stage: { stage($0, into: project) }
                    )
                }
            }
        }
    }

    private func choose(into project: RemoteProject) {
        let urls = FilePicker.choose(message: "Choose the files to share with \(project.title)", prompt: "Share")
        if !urls.isEmpty { staged = StagedFiles(project: project.reference, urls: urls) }
    }

    private func stage(_ urls: [URL], into project: RemoteProject) -> Bool {
        let files = urls.filter { url in
            var directory: ObjCBool = false
            return FileManager.default.fileExists(atPath: url.path, isDirectory: &directory) && !directory.boolValue
        }
        skippedFolders = urls.count - files.count
        guard !files.isEmpty, !project.needsSession else { return false }
        staged = StagedFiles(project: project.reference, urls: files)
        return true
    }
}

private struct StagedFiles: Identifiable {
    let id = UUID()
    let project: String
    let urls: [URL]
}

private struct SharedProjectSection: View {
    let project: RemoteProject
    let state: SharedProjectState?
    let choose: () -> Void
    let stage: ([URL]) -> Bool

    @Environment(ProjStore.self) private var store
    @State private var targeted = false

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Screen.sectionSpacing) {
            header
            content
        }
        .dropDestination(for: URL.self) { urls, _ in
            stage(urls)
        } isTargeted: { targeted = $0 }
        .accessibilityElement(children: .contain)
    }

    private var header: some View {
        HStack(spacing: Metrics.Spacing.s) {
            Text(project.title)
                .font(.ui(Metrics.Size.body, .semibold))
                .foregroundStyle(Theme.text.color)
                .lineLimit(1)
                .accessibilityAddTraits(.isHeader)
            StatusPill(text: project.detail, tone: project.hasSession ? .success : .neutral)
            Spacer(minLength: Metrics.Spacing.m)
            if !waitingForSession {
                Button {
                    choose()
                } label: {
                    Label("Add File", systemImage: "plus")
                }
                .buttonStyle(.proj())
            }
        }
    }

    // nil while the project has files to show or has not answered yet
    private var issue: RemoteIssue? {
        guard state?.files.value == nil, let error = state?.files.error else { return nil }
        return RemoteIssue(message: error)
    }

    private var waitingForSession: Bool {
        project.needsSession || issue == .noSession || issue == .noProject
    }

    private var refresh: () -> Void {
        { Task { await store.refreshShared(project: project.reference) } }
    }

    @ViewBuilder
    private var content: some View {
        if waitingForSession {
            InlineBanner(
                tone: .info,
                symbol: "point.3.connected.trianglepath.dotted",
                title: "Needs a running session on this Mac",
                message: "The files of this project stay on the machine that hosts it. Host the folder or join the project here, and they appear."
            ) {
                Button("Join") { store.sheet = .join }
                    .buttonStyle(.proj())
            }
        } else if let state, let files = state.files.value {
            loaded(files, state: state)
        } else if let issue {
            RemoteIssueView(issue: issue, subject: "shared files", retry: refresh)
        } else {
            SkeletonList()
        }
    }

    @ViewBuilder
    private func loaded(_ files: [SharedFile], state: SharedProjectState) -> some View {
        if !state.skipped.isEmpty {
            InlineBanner(
                tone: .info,
                symbol: "info.circle",
                title: state.skipped.count == 1 ? "1 machine could not be asked" : "\(state.skipped.count) machines could not be asked",
                message: state.skipped.map(\.line).joined(separator: "\n")
            )
        }
        if let error = state.files.error {
            InlineBanner(tone: .warning, symbol: "exclamationmark.triangle.fill", title: "Could not refresh the files", message: error)
        }
        if let usage = state.usage.value {
            SharedUsageSection(usage: usage)
        }
        DropZone(targeted: targeted, choose: choose)
        if files.contains(where: \.isLocked) {
            InlineBanner(
                tone: .warning,
                symbol: "key",
                title: "Some files are locked",
                message: "This Mac does not have the shared key yet, so it cannot read their names. Another machine of the project repairs this by itself, and Proj shows an approval prompt here when it needs your answer."
            )
        }
        if files.isEmpty {
            EmptyState(
                glyph: .symbol("tray"),
                title: "Nothing shared yet",
                message: "Drop a file here to share it with the other machines of this project."
            )
            .frame(minHeight: Metrics.Window.minHeight / 3)
        } else {
            VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
                SectionHeader("Files")
                SettingsGroup {
                    ForEach(files) { file in
                        SharedFileRow(file: file, project: project.reference)
                    }
                }
            }
        }
    }
}

private struct DropZone: View {
    let targeted: Bool
    let choose: () -> Void

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: Metrics.Radius.group, style: .continuous)
        VStack(spacing: Metrics.Spacing.s) {
            Image(systemName: "arrow.down.doc")
                .font(.ui(Metrics.Size.title, .light))
                .foregroundStyle(targeted ? Theme.accent.color : Theme.secondaryText.color)
                .accessibilityHidden(true)
            Text("Drop files here to share them")
                .font(.ui(Metrics.Size.row, .medium))
                .foregroundStyle(Theme.text.color)
            Button("Choose Files", action: choose)
                .buttonStyle(.proj())
        }
        .frame(maxWidth: .infinity)
        .padding(Metrics.Spacing.l)
        .background(targeted ? Tone.accent.fill : Theme.chipFill.color, in: shape)
        .overlay(
            shape.strokeBorder(
                targeted ? Theme.accent.color : Theme.chipStroke.color,
                style: StrokeStyle(lineWidth: Metrics.Remote.dropStroke, dash: [Metrics.Remote.dropDash])
            )
        )
        .animation(Metrics.hide, value: targeted)
        .accessibilityElement(children: .contain)
    }
}

private struct SharedUsageSection: View {
    let usage: SharedUsage

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
            SectionHeader("Usage")
            HStack(spacing: Metrics.Spacing.m) {
                MetricTile(title: "Files", value: Format.count(usage.objects))
                MetricTile(title: "Size", value: Format.bytes(usage.bytes))
                MetricTile(title: "Temporary", value: Format.count(usage.tempObjects))
            }
            Panel {
                VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
                    Text(usage.isCloud ? "Stored end-to-end encrypted on the proj server." : "Stored on the machine that shared each file, and available while its session runs.")
                        .font(.ui(Metrics.Size.caption))
                        .foregroundStyle(Theme.secondaryText.color)
                    if let retention = usage.retention {
                        Text("Retention: \(retention)")
                            .font(.ui(Metrics.Size.caption))
                            .foregroundStyle(Theme.secondaryText.color)
                    }
                    if let used = usage.accountUsed, let quota = usage.accountQuota, quota > 0 {
                        LabeledGauge(
                            title: "Plan allowance",
                            detail: "\(Format.bytes(used)) of \(Format.bytes(quota))",
                            value: Format.fraction(done: used, total: quota),
                            tone: used * 10 >= quota * 9 ? .warning : .accent
                        )
                    }
                    if usage.writable == false {
                        Label("Read only: the owner's plan does not allow new shared files.", systemImage: "lock")
                            .font(.ui(Metrics.Size.caption))
                            .foregroundStyle(Theme.warning.color)
                    }
                    if let limit = usage.objectMax {
                        Text("Largest file: \(Format.bytes(limit))")
                            .font(.ui(Metrics.Size.caption))
                            .foregroundStyle(Theme.secondaryText.color)
                    }
                }
            }
        }
    }
}

private struct SharedFileRow: View {
    let file: SharedFile
    let project: String

    @Environment(ProjStore.self) private var store
    @State private var confirmingDelete = false

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
            HStack(spacing: Metrics.Spacing.m) {
                Image(systemName: file.isLocked ? "lock.doc" : "doc")
                    .font(.ui(Metrics.Size.title))
                    .foregroundStyle(Theme.secondaryText.color)
                    .frame(width: Metrics.Sidebar.rowIconWidth + Metrics.Spacing.s)
                    .accessibilityHidden(true)
                VStack(alignment: .leading, spacing: Metrics.Spacing.xxs) {
                    Text(file.name ?? "Locked file")
                        .font(.ui(Metrics.Size.body, .medium))
                        .foregroundStyle(file.isLocked ? Theme.secondaryText.color : Theme.text.color)
                        .lineLimit(2)
                        .textSelection(.enabled)
                    Text(detail)
                        .font(.ui(Metrics.Size.small))
                        .foregroundStyle(Theme.secondaryText.color)
                        .lineLimit(2)
                }
                Spacer(minLength: Metrics.Spacing.m)
                if file.isLocked { StatusPill(text: "Locked", tone: .warning, symbol: "lock") }
                StatusPill(text: file.isTemporary ? "Temporary" : "Project")
                StatusPill(text: file.online ? "Online" : "Offline", tone: file.online ? .success : .neutral)
                download
                Button {
                    confirmingDelete = true
                } label: {
                    Image(systemName: "trash")
                }
                .buttonStyle(.proj(.icon))
                .help("Remove from the project")
                .accessibilityLabel("Remove from the project")
                .disabled(busy)
            }
            if let path = store.sharedDownloads[file.id] {
                HStack(spacing: Metrics.Spacing.s) {
                    Text("Saved to")
                        .font(.ui(Metrics.Size.small))
                        .foregroundStyle(Theme.secondaryText.color)
                    PathLabel(path: path)
                }
                .padding(.leading, Metrics.Sidebar.rowIconWidth + Metrics.Spacing.s + Metrics.Spacing.m)
            }
        }
        .padding(.horizontal, Metrics.Spacing.l)
        .padding(.vertical, Metrics.Spacing.m)
        .confirmationDialog("Remove \(file.name ?? "this file")?", isPresented: $confirmingDelete, titleVisibility: .visible) {
            Button("Remove File", role: .destructive) {
                Task { await store.removeShared(file, project: project) }
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("It is removed for every machine of the project. Copies already downloaded stay where they are.")
        }
        .accessibilityElement(children: .contain)
    }

    private var download: some View {
        Menu {
            Button("Save to Downloads") { Task { await store.downloadShared(file, to: .downloads, project: project) } }
            Button("Save to a Temporary Folder") { Task { await store.downloadShared(file, to: .temporary, project: project) } }
        } label: {
            Label("Download", systemImage: "arrow.down.circle")
        }
        .menuStyle(.borderlessButton)
        .menuIndicator(.hidden)
        .fixedSize()
        .disabled(file.isLocked || busy)
        .help(file.isLocked ? "This Mac does not have the shared key yet" : "Download this file")
    }

    private var busy: Bool { store.isBusy("shared-\(file.id)") }

    private var detail: String {
        var parts = [Format.bytes(file.size)]
        if let publisher = file.publisher { parts.append("From \(publisher.prefix(8))") }
        if let created = file.createdAt { parts.append("Shared \(Format.relative(created))") }
        if let expires = file.expiresAt {
            parts.append("Expires \(Format.relative(expires))")
        } else {
            parts.append("Kept until removed")
        }
        if let hash = file.blake3 { parts.append("blake3 \(hash.prefix(12))") }
        return parts.joined(separator: "  \u{00B7}  ")
    }
}
