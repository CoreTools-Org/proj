import FSKit
import Foundation

enum ModuleStatus: Int32, Sendable {
    case enabled = 0
    case disabled = 1
    case missing = 2

    var label: String {
        switch self {
        case .enabled: "enabled"
        case .disabled: "disabled"
        case .missing: "missing"
        }
    }
}

struct ModuleProbeError: Error, LocalizedError, Sendable {
    let message: String
    var errorDescription: String? { message }
}

final class ProbeOutcome: @unchecked Sendable {
    private let lock = NSLock()
    private var status: ModuleStatus?
    private var failure: String?
    let ready = DispatchSemaphore(value: 0)

    func finish(status: ModuleStatus?, failure: String?) {
        lock.withLock {
            self.status = status
            self.failure = failure
        }
        ready.signal()
    }

    var result: (status: ModuleStatus?, failure: String?) { lock.withLock { (status, failure) } }
}

enum ModuleProbe {
    static let moduleID = "app.coretools.proj.fskit"

    private static func fetch(_ completion: @escaping @Sendable (ModuleStatus?, String?) -> Void) {
        FSClient.shared.fetchInstalledExtensions { modules, error in
            if let error {
                completion(nil, error.localizedDescription)
                return
            }
            guard let module = modules?.first(where: { $0.bundleIdentifier == moduleID }) else {
                completion(.missing, nil)
                return
            }
            completion(module.isEnabled ? .enabled : .disabled, nil)
        }
    }

    // blocking form for the `--status` launch, which never starts the UI
    static func currentStatus() -> (status: ModuleStatus?, failure: String?) {
        let outcome = ProbeOutcome()
        fetch { status, failure in outcome.finish(status: status, failure: failure) }
        outcome.ready.wait()
        return outcome.result
    }

    static func query() async throws -> ModuleStatus {
        let (status, failure) = await withCheckedContinuation { (continuation: CheckedContinuation<(ModuleStatus?, String?), Never>) in
            fetch { status, failure in continuation.resume(returning: (status, failure)) }
        }
        guard let status else {
            throw ModuleProbeError(message: failure ?? "unknown error")
        }
        return status
    }

    @discardableResult
    static func openSettings() -> Bool {
        FSClient.shared.openFileSystemExtensionsSettings()
    }
}
