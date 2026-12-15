import SwiftUI

// names and keeps the files about to be shared; the CLI encrypts and stores them
struct SharedPutSheet: View {
    private enum Keep: Hashable {
        case project
        case temporary
        case duration
    }

    private static let shownFiles = 5

    let files: [URL]
    let project: String

    @Environment(ProjStore.self) private var store
    @Environment(\.dismiss) private var dismiss

    @State private var name = ""
    @State private var keep = Keep.project
    @State private var duration = "7d"

    var body: some View {
        SheetScaffold(
            title: files.count == 1 ? "Share a File" : "Share \(files.count) Files",
            confirmTitle: busy ? "Sharing..." : "Share",
            canConfirm: canShare && !busy,
            confirm: share
        ) {
            VStack(alignment: .leading, spacing: Metrics.Spacing.l) {
                SettingsGroup {
                    ForEach(files.prefix(Self.shownFiles), id: \.self) { file in
                        DetailRow(label: file.lastPathComponent, value: size(of: file), monospaced: false)
                    }
                    if files.count > Self.shownFiles {
                        DetailRow(label: "and \(files.count - Self.shownFiles) more", value: "")
                    }
                }
                SegmentedControl(
                    selection: $keep,
                    options: [(.project, "Project"), (.temporary, "Temporary"), (.duration, "Keep for")]
                )
                SettingsGroup {
                    if files.count == 1 {
                        SettingsFormRow("Shared name", detail: "Defaults to the file's name.") {
                            TextField(files[0].lastPathComponent, text: $name)
                                .textFieldStyle(.roundedBorder)
                                .frame(width: Metrics.Control.fieldWidth)
                        }
                    }
                    if keep == .duration {
                        SettingsFormRow("Keep for", detail: "For example 12h or 7d.") {
                            TextField("7d", text: $duration)
                                .textFieldStyle(.roundedBorder)
                                .frame(width: Metrics.Control.fieldWidth / 2)
                        }
                    }
                }
                Text(explanation)
                    .font(.ui(Metrics.Size.caption))
                    .foregroundStyle(Theme.secondaryText.color)
                    .fixedSize(horizontal: false, vertical: true)
                if busy {
                    HStack(spacing: Metrics.Spacing.s) {
                        ProgressView().controlSize(.small)
                        Text("Encrypting and uploading. Large files take a while.")
                            .font(.ui(Metrics.Size.caption))
                            .foregroundStyle(Theme.secondaryText.color)
                    }
                }
            }
        }
    }

    private var busy: Bool { store.isSharing(into: project) }

    private var trimmedDuration: String { duration.trimmingCharacters(in: .whitespaces) }

    private var canShare: Bool { keep != .duration || !trimmedDuration.isEmpty }

    private var explanation: String {
        let retention = switch keep {
        case .project: "Kept until someone removes it, unless the project's retention says otherwise."
        case .temporary: "Kept as the project's retention says for temporary files."
        case .duration: "Removed after this long."
        }
        guard let usage = store.sharedProjects[project]?.usage.value, !usage.isCloud else { return retention }
        return "\(retention) The file stays on this Mac and goes when its session ends."
    }

    private func size(of file: URL) -> String {
        let bytes = (try? file.resourceValues(forKeys: [.fileSizeKey]).fileSize) ?? 0
        return Format.bytes(UInt64(bytes))
    }

    private func share() {
        let keepChoice: SharedKeep = switch keep {
        case .project: .project
        case .temporary: .temporary
        case .duration: .duration(trimmedDuration)
        }
        let shared = name.trimmingCharacters(in: .whitespaces)
        Task {
            if await store.putShared(files, name: shared.isEmpty ? nil : shared, keep: keepChoice, project: project) { dismiss() }
        }
    }
}
