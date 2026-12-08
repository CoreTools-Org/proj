import AppKit
import Foundation

extension ProjStore {
    // the launch screen stays for at least `minimum` so the mark can settle, and never past `cap`
    func beginLaunch() {
        launchBegan = .now
        Task { [weak self] in
            guard let self else { return }
            await self.locateCLI()
            let elapsed = self.launchBegan.duration(to: .now)
            if elapsed < Metrics.Launch.minimum {
                try? await Task.sleep(for: Metrics.Launch.minimum - elapsed)
            }
            self.completeLaunch()
            await self.checkForUpdatesIfDue()
        }
        Task { [weak self] in
            try? await Task.sleep(for: Metrics.Launch.cap)
            self?.completeLaunch()
        }
    }

    func completeLaunch() {
        if !launchFinished { launchFinished = true }
    }

    // names the first thing still loading
    var launchStatus: String {
        if case .locating = cli { return "Locating the command line tool" }
        if case .missing = cli { return "The command line tool is not installed" }
        if !statusLoaded { return "Reading session status" }
        if account.value == nil, account.error == nil { return "Checking your account" }
        if module.value == nil, module.error == nil { return "Probing the file system module" }
        return "Almost ready"
    }

    // the module can be switched on in System Settings at any time, so re-ask whenever the app comes forward
    func observeActivation() {
        activationObserver = NotificationCenter.default.addObserver(
            forName: NSApplication.didBecomeActiveNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            Task { @MainActor in await self?.refreshModule(quiet: true) }
        }
    }
}
