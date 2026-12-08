import Foundation

enum CliError: Error, LocalizedError, Equatable, Sendable {
    case notInstalled
    case launchFailed(String)
    case timedOut(command: String)
    case failed(code: Int32, message: String)
    case malformed(command: String, detail: String)

    var errorDescription: String? {
        switch self {
        case .notInstalled:
            "proj is not installed."
        case .launchFailed(let detail):
            "Could not start proj: \(detail)"
        case .timedOut(let command):
            "proj \(command) did not answer in time."
        case .failed(_, let message):
            message
        case .malformed(let command, let detail):
            "proj \(command) returned something unexpected: \(detail)"
        }
    }
}
