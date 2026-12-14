import SwiftUI
import UniformTypeIdentifiers

struct SharedScreen: View {
    @Environment(ProjStore.self) private var store
    @State private var staged: StagedFiles?
    @State private var targeted = false
    @State private var skipped = 0

    var body: some View {
        ScreenScaffold("Shared", subtitle: subtitle) {
            RemoteProjectPicker()
            Button {
                choose()
            } label: {
                Label("Add File", systemImage: "plus")
            }
            .buttonStyle(.proj(.primary))
            .disabled(store.activeRemoteProject == nil)
            RefreshRemoteButton { await store.refreshShared() }
        } content: {
            content
                .dropDestination(for: URL.self) { urls, _ in
                    stage(urls)
                } isTargeted: { targeted = $0 }
        }
        .task(id: store.activeRemoteProject?.reference) {
            while !Task.isCancelled {
                await store.refreshShared()
                try? await Task.sleep(for: store.remoteInterval)
            }
        }
        .sheet(item: $staged) { staged in
            SharedPutSheet(files: staged.urls)
        }
    }

    private var subtitle: String {
        guard let files = store.sharedFiles.value else { return "Files shared between the machines of a project" }
        return files.count == 1 ? "1 file" : "\(files.count) files"
    }

    @ViewBuilder
    private var content: some View {
        VStack(alignment: .leading, spacing: Metrics.Screen.sectionSpacing) {
            if store.activeRemoteProject == nil {
                RemoteIssueView(issue: .noProject, subject: "shared files") {}
            } else if let files = store.sharedFiles.value {
                if skipped > 0 {
                    InlineBanner(
                        tone: .info,
                        symbol: "folder",
                        title: skipped == 1 ? "A folder was skipped" : "\(skipped) folders were skipped",
                        message: "Only files can be shared."
                    ) {
                        Button("Dismiss") { skipped = 0 }
                            .buttonStyle(.proj())
                    }
                }
                if let error = store.sharedFiles.error {
                    InlineBanner(tone: .warning, symbol: "exclamationmark.triangle.fill", title: "Could not refresh the files", message: error)
                }
                SharedUsageSection()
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
                                SharedFileRow(file: file)
                            }
                        }
                    }
                }
            } else if let error = store.sharedFiles.error {
                RemoteIssueView(issue: RemoteIssue(message: error), subject: "shared files") {
                    Task { await store.refreshShared() }
                }
            } else {
                SkeletonList()
            }
        }
    }

    private func choose() {
        let urls = FilePicker.choose(message: "Choose the files to share with the project", prompt: "Share")
        if !urls.isEmpty { staged = StagedFiles(urls: urls) }
    }

    private func stage(_ urls: [URL]) -> Bool {
        let files = urls.filter { url in
            var directory: ObjCBool = false
            return FileManager.default.fileExists(atPath: url.path, isDirectory: &directory) && !directory.boolValue
        }
        skipped = urls.count - files.count
        guard !files.isEmpty, store.activeRemoteProject != nil else { return false }
        staged = StagedFiles(urls: files)
        return true
    }
}

private struct StagedFiles: Identifiable {
    let id = UUID()
    let urls: [URL]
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
    @Environment(ProjStore.self) private var store

    var body: some View {
        if let usage = store.sharedUsage.value {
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
}

private struct SharedFileRow: View {
    let file: SharedFile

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
                Task { await store.removeShared(file) }
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("It is removed for every machine of the project. Copies already downloaded stay where they are.")
        }
        .accessibilityElement(children: .contain)
    }

    private var download: some View {
        Menu {
            Button("Save to Downloads") { Task { await store.downloadShared(file, to: .downloads) } }
            Button("Save to a Temporary Folder") { Task { await store.downloadShared(file, to: .temporary) } }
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
