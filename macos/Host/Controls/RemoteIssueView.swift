import SwiftUI

// the states a remote screen is in when the CLI has nothing to list
struct RemoteIssueView: View {
    let issue: RemoteIssue
    var subject = "machines"
    let retry: () -> Void

    @Environment(ProjStore.self) private var store

    var body: some View {
        switch issue {
        case .noSession:
            EmptyState(
                glyph: .symbol("point.3.connected.trianglepath.dotted"),
                title: "No session on this Mac",
                message: "The \(subject) of a project come through a proj session. Host a folder or join the project here, and they appear."
            ) {
                Button("Host a Folder") { store.sheet = .host }
                    .buttonStyle(.proj(.primary))
                Button("Join") { store.sheet = .join }
                    .buttonStyle(.proj())
            }
            .frame(minHeight: Metrics.Window.minHeight / 2)
        case .noProject:
            EmptyState(
                glyph: .symbol("folder.badge.questionmark"),
                title: "Not part of a project here",
                message: "Host a folder or join a project on this Mac to see its \(subject)."
            ) {
                Button("Host a Folder") { store.sheet = .host }
                    .buttonStyle(.proj(.primary))
                Button("Join") { store.sheet = .join }
                    .buttonStyle(.proj())
            }
            .frame(minHeight: Metrics.Window.minHeight / 2)
        case .planRequired(let message):
            InlineBanner(
                tone: .info,
                symbol: "lock",
                title: "Shared files need the Cache plan",
                message: message
            ) {
                Button("Go to Account") { store.selection = .account }
                    .buttonStyle(.proj(.primary))
            }
        case .keyPending(let message):
            InlineBanner(
                tone: .warning,
                symbol: "key",
                title: "Waiting for the shared key",
                message: "\(message) Another machine that holds the key repairs this by itself, and Proj shows an approval prompt here when it needs your answer."
            ) {
                Button("Try Again", action: retry)
                    .buttonStyle(.proj())
            }
        case .failed(let message):
            InlineBanner(tone: .failure, symbol: "xmark.octagon.fill", title: "Could not load the \(subject)", message: message) {
                Button("Try Again", action: retry)
                    .buttonStyle(.proj())
            }
        }
    }
}
