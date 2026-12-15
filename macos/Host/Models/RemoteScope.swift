import Foundation

// a project the remote screens can ask about; `reference` is what `--project` takes
struct RemoteProject: Identifiable, Equatable, Sendable {
    let reference: String
    let title: String
    let detail: String
    let hasSession: Bool
    // a relay project without a session here keeps its files on the host, so the CLI has nothing to ask
    var needsSession = false

    var id: String { reference }
}

// why a remote screen has nothing to show; the CLI shares exit codes between causes, so its wording tells them apart
enum RemoteIssue: Equatable {
    case noSession
    case noProject
    case planRequired(String)
    case keyPending(String)
    case failed(String)

    init(message: String) {
        let text = message.hasPrefix("proj: ") ? String(message.dropFirst("proj: ".count)) : message
        if text.contains("cache plan") {
            self = .planRequired(text)
        } else if text.contains("no shared key") || text.contains("approves this machine") || text.contains("needs the owner's approval") {
            self = .keyPending(text)
        } else if text.contains("is in no running proj session") {
            self = .noProject
        } else if text.contains("no running proj session") || text.contains("is a relay project") {
            self = .noSession
        } else {
            self = .failed(text)
        }
    }
}
