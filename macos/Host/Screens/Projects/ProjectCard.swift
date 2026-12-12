import SwiftUI

struct ProjectCard: View {
    let project: CloudProject

    @Environment(ProjStore.self) private var store
    @State private var confirmingDelete = false

    var body: some View {
        let links = store.links(for: project)
        Panel {
            VStack(alignment: .leading, spacing: Metrics.Spacing.m) {
                HStack(spacing: Metrics.Spacing.m) {
                    VStack(alignment: .leading, spacing: Metrics.Spacing.xxs) {
                        Text(project.name)
                            .font(.ui(Metrics.Size.title, .semibold))
                            .foregroundStyle(Theme.text.color)
                        Text(detail)
                            .font(.ui(Metrics.Size.caption))
                            .foregroundStyle(Theme.secondaryText.color)
                    }
                    Spacer(minLength: Metrics.Spacing.m)
                    StatusPill(text: project.isRelay ? "Relay" : "Cloud")
                    StatusPill(text: project.role.capitalized)
                    if project.isRelay {
                        StatusPill(text: project.hostOnline ? "Host online" : "Host offline", tone: project.hostOnline ? .success : .neutral)
                    }
                }
                HStack(spacing: Metrics.Spacing.s) {
                    Button {
                        join()
                    } label: {
                        Label("Join", systemImage: "square.and.arrow.down")
                    }
                    .buttonStyle(.proj(.primary))
                    if canHost, links.isEmpty {
                        Button {
                            guard let folder = FolderPicker.choose(message: "Choose the folder to host as \(project.name)", prompt: "Host") else { return }
                            host(folder)
                        } label: {
                            Label("Host a Folder", systemImage: "square.and.arrow.up")
                        }
                        .buttonStyle(.proj())
                    }
                    Button {
                        guard let folder = FolderPicker.choose(message: "Choose the folder to link to \(project.name)", prompt: "Link") else { return }
                        Task { await store.link(project, to: folder) }
                    } label: {
                        Label("Link a Folder", systemImage: "link")
                    }
                    .buttonStyle(.proj())
                    .disabled(store.isBusy("link-\(project.id)"))
                    Button {
                        store.openSandbox(for: project)
                    } label: {
                        Label("Sandbox", systemImage: "shippingbox")
                    }
                    .buttonStyle(.proj())
                    Spacer(minLength: 0)
                    if project.isOwner {
                        Button {
                            confirmingDelete = true
                        } label: {
                            Image(systemName: "trash")
                        }
                        .buttonStyle(.proj(.icon))
                        .help("Delete project")
                        .accessibilityLabel("Delete project")
                    }
                }
                if !links.isEmpty {
                    SettingsGroup {
                        ForEach(links) { link in
                            LinkRow(link: link, project: project)
                        }
                    }
                }
            }
        }
        .confirmationDialog("Delete \(project.name)?", isPresented: $confirmingDelete, titleVisibility: .visible) {
            Button("Delete Project", role: .destructive) {
                Task { await store.deleteProject(project) }
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("The project and its stored files are removed from proj cloud. Linked folders on your machines are not touched.")
        }
        .accessibilityElement(children: .contain)
    }

    private var canHost: Bool { project.isOwner && project.isRelay }

    private var detail: String {
        var parts: [String] = []
        if !project.isOwner, !project.ownerEmail.isEmpty { parts.append("Shared by \(project.ownerEmail)") }
        if project.storageBytes > 0 { parts.append(Format.bytes(project.storageBytes)) }
        if let created = Format.date(iso: project.createdAt) { parts.append("Created \(created.formatted(date: .abbreviated, time: .omitted))") }
        if project.isRelay { parts.append("Removed when its host stops") }
        return parts.isEmpty ? "No files stored" : parts.joined(separator: "  \u{00B7}  ")
    }

    private func join() {
        guard let folder = FolderPicker.choose(
            message: "Choose an empty folder to mount \(project.name) on",
            prompt: "Mount Here",
            canCreate: true
        ) else { return }
        store.startJoin(JoinRequest(source: .cloud, project: project.reference, mountpoint: folder))
    }

    private func host(_ folder: URL) {
        store.startHost(HostRequest(mode: .cloud, folder: folder, cloudName: project.name))
    }
}

struct LinkRow: View {
    let link: DirectoryLink
    let project: CloudProject?

    @Environment(ProjStore.self) private var store

    var body: some View {
        HStack(spacing: Metrics.Spacing.m) {
            VStack(alignment: .leading, spacing: Metrics.Spacing.xxs) {
                if project == nil {
                    Text(link.project.isEmpty ? "Unknown project" : link.project)
                        .font(.ui(Metrics.Size.body, .medium))
                        .foregroundStyle(Theme.text.color)
                }
                PathLabel(path: link.path)
            }
            Spacer(minLength: Metrics.Spacing.m)
            if !link.exists {
                StatusPill(text: "Folder missing", tone: .warning)
            }
            if let project, project.isOwner, project.isRelay, link.exists {
                Button("Host") {
                    store.startHost(HostRequest(mode: .cloud, folder: URL(fileURLWithPath: link.path), cloudName: project.name))
                }
                .buttonStyle(.proj())
            }
            Button("Unlink") {
                Task { await store.unlink(link) }
            }
            .buttonStyle(.proj(.ghost))
            .disabled(store.isBusy("unlink-\(link.path)"))
        }
        .padding(.horizontal, Metrics.Spacing.l)
        .padding(.vertical, Metrics.Spacing.s)
        .accessibilityElement(children: .contain)
    }
}
