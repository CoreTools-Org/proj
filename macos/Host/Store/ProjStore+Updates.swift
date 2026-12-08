import AppKit
import Foundation

extension ProjStore {
    var availableUpdate: UpdateCheck? {
        guard let check = updateCheck.value, check.available else { return nil }
        return check
    }

    var isUpdating: Bool {
        if case .running = updateFlow { true } else { false }
    }

    func checkForUpdatesIfDue() async {
        if let last = lastUpdateCheck, Date.now.timeIntervalSince(last) < Metrics.Updates.interval { return }
        await checkForUpdates()
    }

    // a failed check is not recorded, so the next launch tries again
    func checkForUpdates(announcing: Bool = false, presenting: Bool = false) async {
        guard let client, !updateCheck.isLoading, !isUpdating else { return }
        updateCheck.begin()
        do {
            let check = try await client.updateCheck()
            updateCheck.succeed(check)
            let now = Date.now
            lastUpdateCheck = now
            UserDefaults.standard.set(now, forKey: Preferences.lastUpdateCheckKey)
            if check.available {
                if presenting { sheet = .update }
            } else if announcing {
                announce("Proj is up to date.", tone: .success)
            }
        } catch {
            updateCheck.fail(error.localizedDescription)
            if announcing { announce(error: error) }
        }
    }

    func startUpdate() {
        guard case .ready(let info) = cli, !isUpdating else { return }
        updateOutput = []
        updateFlow = .running(progress: [])
        let process = StreamingProcess(binary: info.binary, arguments: ["update", "--json"])
        process.onLine = { [weak self] line, channel in
            self?.updateDidPrint(line, channel: channel)
        }
        process.onExit = { [weak self] status in
            self?.updateDidExit(status)
        }
        do {
            try process.launch()
            updateProcess = process
        } catch {
            updateFlow = .failed(error.localizedDescription)
        }
    }

    func dismissUpdate() {
        if !isUpdating { updateFlow = .idle }
    }

    // the new app is opened once this one has quit, so two copies never run side by side
    func relaunch(from outcome: UpdateOutcome) {
        let bundle = Self.appBundle(containing: outcome.path) ?? Bundle.main.bundleURL
        let script = "i=0; while kill -0 \"$1\" 2>/dev/null && [ $i -lt \(Metrics.Updates.relaunchWait) ]; do sleep 0.2; i=$((i+1)); done; exec /usr/bin/open \"$2\""
        let helper = Process()
        helper.executableURL = URL(fileURLWithPath: "/bin/sh")
        helper.arguments = ["-c", script, "sh", String(ProcessInfo.processInfo.processIdentifier), bundle.path]
        do {
            try helper.run()
        } catch {
            announce(error: error)
            return
        }
        NSApp.terminate(nil)
    }

    private static func appBundle(containing path: String?) -> URL? {
        guard let path else { return nil }
        var url = URL(fileURLWithPath: path)
        while url.path != "/" {
            if url.pathExtension == "app" { return url }
            url.deleteLastPathComponent()
        }
        return nil
    }

    private func updateDidPrint(_ line: String, channel: StreamingProcess.Channel) {
        switch channel {
        case .output:
            updateOutput.append(line)
        case .error:
            guard case .running(var progress) = updateFlow else { return }
            progress.append(line)
            if progress.count > Metrics.Updates.maxProgressLines {
                progress.removeFirst(progress.count - Metrics.Updates.maxProgressLines)
            }
            updateFlow = .running(progress: progress)
        }
    }

    // pipe lines can land just after the exit callback, so wait briefly before reading the result
    private func updateDidExit(_ status: Int32) {
        updateProcess = nil
        Task { [weak self] in
            try? await Task.sleep(for: Metrics.Updates.settle)
            await self?.finishUpdate(status)
        }
    }

    private func finishUpdate(_ status: Int32) async {
        guard case .running(let progress) = updateFlow else { return }
        guard status == 0 else {
            let tail = progress.suffix(3).joined(separator: "\n")
            updateFlow = .failed(tail.isEmpty ? "proj update exited with code \(status)" : tail)
            return
        }
        let body = Data(updateOutput.joined(separator: "\n").utf8)
        guard let outcome = try? JSONDecoder().decode(UpdateOutcome.self, from: body) else {
            updateFlow = .failed("proj update finished but did not report a result.")
            return
        }
        updateFlow = .succeeded(outcome)
        updateCheck.reset()
        await refreshVersion()
        await checkForUpdates()
    }

    private func refreshVersion() async {
        guard case .ready(let info) = cli else { return }
        let version = await ProjClient(binary: info.binary).version()
        cli = .ready(CliInfo(binary: info.binary, version: version))
    }
}
