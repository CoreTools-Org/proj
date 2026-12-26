import AppKit

@MainActor
final class AppDelegate: NSObject, NSApplicationDelegate {
    func applicationWillFinishLaunching(_ notification: Notification) {
        // a child that exits while the app writes to its stdin must not take the app down
        signal(SIGPIPE, SIG_IGN)
    }

    func applicationDidFinishLaunching(_ notification: Notification) {
        ProjStore.shared.start()
    }

    // sessions and the menu bar item outlive the window
    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        false
    }

    func applicationShouldTerminate(_ sender: NSApplication) -> NSApplication.TerminateReply {
        let store = ProjStore.shared
        let running = store.runningOwned
        guard !running.isEmpty else { return .terminateNow }
        guard confirmQuit(sessions: running.count) else {
            store.cancelRelaunch()
            return .terminateCancel
        }
        Task {
            await store.stopAll()
            NSApp.reply(toApplicationShouldTerminate: true)
        }
        return .terminateLater
    }

    func applicationWillTerminate(_ notification: Notification) {
        ProjStore.shared.cancelSignIn()
    }

    private func confirmQuit(sessions: Int) -> Bool {
        let alert = NSAlert()
        alert.alertStyle = .warning
        alert.messageText = sessions == 1 ? "Stop the running session and quit?" : "Stop \(sessions) running sessions and quit?"
        alert.informativeText = "Hosted folders stop being shared and joined projects are unmounted."
        alert.addButton(withTitle: "Stop and Quit")
        alert.addButton(withTitle: "Cancel")
        return alert.runModal() == .alertFirstButtonReturn
    }
}
