import AppKit

extension NSApplication {
    // macos drops a quit without a word while a sheet is open, unless that sheet lets it through
    func quitThroughSheets() {
        for window in windows {
            window.attachedSheet?.preventsApplicationTerminationWhenModal = false
        }
        terminate(nil)
    }
}

// opens an app once this one has quit, however long that takes, so two copies never run side by side
struct Relauncher {
    private let helper = Process()

    init(opening bundle: URL) throws {
        let script = "while kill -0 \"$1\" 2>/dev/null; do sleep 0.2; done; exec /usr/bin/open \"$2\""
        helper.executableURL = URL(fileURLWithPath: "/bin/sh")
        helper.arguments = ["-c", script, "sh", String(ProcessInfo.processInfo.processIdentifier), bundle.path]
        try helper.run()
    }

    func cancel() {
        helper.terminate()
    }
}
