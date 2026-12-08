import AppKit
import Foundation

extension ProjStore {
    // a call that lands mid-run queues one more run, so the result always reflects the latest state
    func refreshDoctor() async {
        guard let client else { return }
        guard !doctor.isLoading else {
            doctorRerunQueued = true
            return
        }
        repeat {
            doctorRerunQueued = false
            doctor.begin()
            do {
                let checks = try await client.doctor()
                doctor.succeed(checks)
                let live = Set(checks.map(\.id))
                fixRuns = fixRuns.filter { live.contains($0.key) || $0.value == .running }
            } catch {
                doctor.fail(error.localizedDescription)
            }
        } while doctorRerunQueued
    }

    // quiet probes keep the loading flag off so the Health page does not flicker while it polls
    func refreshModule(quiet: Bool = false) async {
        let previous = module.value
        if !quiet { module.begin() }
        do {
            let status = try await ModuleProbe.query()
            module.succeed(status)
            if let previous, previous != status {
                Task { await self.refreshDoctor() }
            }
        } catch {
            module.fail(error.localizedDescription)
        }
    }

    func runChecks() async {
        async let probe: Void = refreshModule()
        await refreshDoctor()
        await probe
    }

    func openModuleSettings() {
        if !ModuleProbe.openSettings() {
            announce("Could not open System Settings.", tone: .failure)
        }
    }

    func perform(_ action: FixAction) {
        switch action {
        case .systemSettings:
            openModuleSettings()
        case .link(let url):
            NSWorkspace.shared.open(url)
        }
    }

    func runFix(_ check: DoctorCheck) async {
        guard let command = check.command, let client else {
            announce("This fix cannot be run from the app.", tone: .failure)
            return
        }
        let key = check.id
        guard fixRuns[key] != .running else { return }
        fixRuns[key] = .running
        let result = await ProcessRunner.run(
            binary: command.executable(proj: client.binary),
            arguments: command.arguments,
            timeout: Self.fixTimeout
        )
        if let launchError = result.launchError {
            fixRuns[key] = .failed(summary: "Could not start the fix", output: launchError)
        } else if result.timedOut {
            fixRuns[key] = .failed(summary: "Timed out", output: result.errorTail(lines: Self.fixOutputLines))
        } else if result.status == 0 {
            fixRuns[key] = .succeeded
        } else {
            let output = result.errorTail(lines: Self.fixOutputLines)
            let summary = output.split(separator: "\n").last.map(String.init) ?? "Exited with code \(result.status)"
            fixRuns[key] = .failed(summary: summary, output: output.isEmpty ? "Exited with code \(result.status)" : output)
        }
        await refreshDoctor()
    }

    var moduleNeedsAttention: Bool { module.value != .enabled }

    // checks that need attention, for the sidebar badge
    var attentionCount: Int {
        let checks = (doctor.value ?? []).filter { $0.level == .fail || $0.level == .warn }.count
        let moduleIssue = module.value.map { $0 != .enabled } ?? false
        return checks + (moduleIssue ? 1 : 0)
    }
}
