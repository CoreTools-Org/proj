import AppKit
import SwiftUI

enum FileReveal {
    // reveals the path, or its nearest existing parent when it is gone
    @MainActor
    static func reveal(_ path: String) {
        var url = URL(fileURLWithPath: path)
        let manager = FileManager.default
        while !manager.fileExists(atPath: url.path), url.path != "/" {
            url.deleteLastPathComponent()
        }
        NSWorkspace.shared.activateFileViewerSelecting([url])
    }
}

struct RevealButton: View {
    let path: String
    var title = "Reveal in Finder"

    var body: some View {
        Button {
            FileReveal.reveal(path)
        } label: {
            Image(systemName: "folder")
        }
        .buttonStyle(.proj(.icon))
        .help(title)
        .accessibilityLabel(title)
    }
}

struct PathLabel: View {
    let path: String

    var body: some View {
        HStack(spacing: Metrics.Spacing.s) {
            Text(Format.shortPath(path))
                .font(.mono(Metrics.Size.caption))
                .foregroundStyle(Theme.text.color)
                .lineLimit(1)
                .truncationMode(.middle)
                .textSelection(.enabled)
            RevealButton(path: path)
        }
    }
}
