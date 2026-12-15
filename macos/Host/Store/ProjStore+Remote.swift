import AppKit
import Foundation

private enum SharedPolling {
    static let foreground: Duration = .seconds(15)
    static let background: Duration = .seconds(60)
}

// the machines, jobs and shared files of one project, and the exec policy of this machine
extension ProjStore {
    // projects with a running session here come first: exec, jobs and relay shared files need a node
    var remoteProjects: [RemoteProject] {
        let rows = sessionRows.filter { $0.owned?.isAlive ?? true }
        let named = rows.map(\.report.session.project).filter { !$0.isEmpty }
        let counts = Dictionary(named.map { ($0, 1) }, uniquingKeysWith: +)
        var choices: [RemoteProject] = []
        var known = Set<String>()
        for row in rows {
            let report = row.report
            let name = report.session.project
            let reference = counts[name] == 1 ? name : report.workingPath
            guard !reference.isEmpty, !choices.contains(where: { $0.reference == reference }) else { continue }
            let title = name.isEmpty ? URL(fileURLWithPath: reference).lastPathComponent : name
            choices.append(RemoteProject(
                reference: reference,
                title: title,
                detail: report.isHost ? "Hosted from this Mac" : "Joined on this Mac",
                hasSession: true
            ))
            if !name.isEmpty { known.insert(name) }
        }
        for project in projects.value ?? [] where !known.contains(project.name) && !known.contains(project.reference) {
            choices.append(RemoteProject(
                reference: project.reference,
                title: project.name,
                detail: "No session on this Mac",
                hasSession: false,
                needsSession: project.isRelay
            ))
        }
        return choices
    }

    var activeRemoteProject: RemoteProject? {
        let choices = remoteProjects
        return choices.first { $0.reference == remoteProject } ?? choices.first
    }

    var binary: URL? {
        if case .ready(let info) = cli { info.binary } else { nil }
    }

    func selectRemoteProject(_ reference: String) {
        remoteProject = reference
    }

    // polling is quick while a window is in front and slow behind it
    var remoteInterval: Duration {
        pollInterval == Metrics.Polling.foreground ? Metrics.Polling.remoteForeground : Metrics.Polling.remoteBackground
    }

    // shared files poll slower than the other remote screens: every project is asked, and each ask reaches several machines
    var sharedInterval: Duration {
        pollInterval == Metrics.Polling.foreground ? SharedPolling.foreground : SharedPolling.background
    }

    // the projects the CLI can list shared files for from this Mac
    var sharedTargets: [RemoteProject] {
        remoteProjects.filter { !$0.needsSession }
    }

    func isSharing(into project: String) -> Bool {
        isBusy(Self.sharedPutAction(project))
    }

    private static func sharedPutAction(_ project: String) -> String {
        "sharedPut-\(project)"
    }

    // a different project than last time empties the resource first, so nothing of the old one shows
    private func enter(_ resource: String, project: String) -> Bool {
        guard remoteScopes[resource] != project else { return false }
        remoteScopes[resource] = project
        return true
    }

    private func isCurrent(_ project: String) -> Bool {
        activeRemoteProject?.reference == project
    }

    func refreshLive() async {
        guard let client else { return }
        guard let project = activeRemoteProject?.reference else {
            liveNodes.reset()
            return
        }
        if enter("live", project: project) { liveNodes.reset() }
        liveNodes.begin()
        let result = await attempt { try await client.machinesLive(project: project) }
        guard isCurrent(project) else { return }
        switch result {
        case .success(let view): liveNodes.succeed(view)
        case .failure(let error): liveNodes.fail(error.localizedDescription)
        }
    }

    func refreshJobs() async {
        guard let client else { return }
        guard let project = activeRemoteProject?.reference else {
            remoteJobs.reset()
            return
        }
        if enter("jobs", project: project) { remoteJobs.reset() }
        remoteJobs.begin()
        let result = await attempt { try await client.jobs(project: project) }
        guard isCurrent(project) else { return }
        switch result {
        case .success(let jobs): remoteJobs.succeed(jobs)
        case .failure(let error): remoteJobs.fail(error.localizedDescription)
        }
    }

    // every project is asked at once; one that is slow or fails never holds back or blanks another
    func refreshShared() async {
        let targets = sharedTargets
        let known = Set(remoteProjects.map(\.reference))
        sharedProjects = sharedProjects.filter { known.contains($0.key) }
        await withTaskGroup(of: Void.self) { group in
            for project in targets {
                group.addTask { await self.loadShared(project.reference, queueRerun: false) }
            }
        }
    }

    // after a change the project is read again even when a read is running, since that read may predate the change
    func refreshShared(project: String) async {
        await loadShared(project, queueRerun: true)
    }

    private func loadShared(_ project: String, queueRerun: Bool) async {
        guard let client else { return }
        if sharedInFlight.contains(project) {
            if queueRerun { sharedRerun.insert(project) }
            return
        }
        sharedInFlight.insert(project)
        defer { sharedInFlight.remove(project) }
        repeat {
            sharedRerun.remove(project)
            sharedProjects[project, default: SharedProjectState()].files.begin()
            sharedProjects[project, default: SharedProjectState()].usage.begin()
            async let files = attempt { try await client.sharedFiles(project: project) }
            async let usage = attempt { try await client.sharedUsage(project: project) }
            let fetchedFiles = await files
            let fetchedUsage = await usage
            guard remoteProjects.contains(where: { $0.reference == project }) else {
                sharedProjects[project] = nil
                return
            }
            var state = sharedProjects[project] ?? SharedProjectState()
            switch fetchedFiles {
            case .success(let listing):
                state.files.succeed(listing.files)
                state.skipped = listing.skipped
            case .failure(let error):
                state.files.fail(error.localizedDescription)
            }
            switch fetchedUsage {
            case .success(let value): state.usage.succeed(value)
            case .failure(let error): state.usage.fail(error.localizedDescription)
            }
            sharedProjects[project] = state
        } while sharedRerun.contains(project)
    }

    func killJob(_ job: RemoteJob) async {
        let project = activeRemoteProject?.reference
        let done = await run("job-\(job.reference)") { try await $0.killJob(job.reference, project: project) }
        guard done else { return }
        announce("Ended \(job.commandPreview).", tone: .success)
        await refreshJobs()
    }

    func signalJob(_ job: RemoteJob, signal: String) async {
        let project = activeRemoteProject?.reference
        let done = await run("job-\(job.reference)") { try await $0.signalJob(job.reference, signal: signal, project: project) }
        guard done else { return }
        announce("Sent \(signal) to \(job.commandPreview).", tone: .success)
        await refreshJobs()
    }

    func forgetJob(_ job: RemoteJob) async {
        let project = activeRemoteProject?.reference
        let done = await run("job-\(job.reference)") { try await $0.forgetJob(job.reference, project: project) }
        guard done else { return }
        await refreshJobs()
    }

    func waitForJob(_ job: RemoteJob) async {
        guard let client else { return }
        let project = activeRemoteProject?.reference
        let action = "job-\(job.reference)"
        busyActions.insert(action)
        defer { busyActions.remove(action) }
        do {
            if case .exit(let code, let signal, _, _) = try await client.waitForJob(job.reference, project: project) {
                let succeeded = signal == nil && code == 0
                let how = signal.map { "was ended by signal \($0)" } ?? code.map { "exited with code \($0)" } ?? "ended"
                announce("\(job.commandPreview) \(how).", tone: succeeded ? .success : .warning)
            }
        } catch {
            announce(error: error)
        }
        await refreshJobs()
    }

    @discardableResult
    func putShared(_ files: [URL], name: String?, keep: SharedKeep, project: String) async -> Bool {
        var stored = 0
        for file in files {
            let single = files.count == 1 ? name : nil
            let done = await run(Self.sharedPutAction(project)) { try await $0.putShared(file: file, name: single, keep: keep, project: project) }
            guard done else { break }
            stored += 1
        }
        if stored > 0 {
            announce(stored == 1 ? "Shared \(files[0].lastPathComponent)." : "Shared \(stored) files.", tone: .success)
            await refreshShared(project: project)
        }
        return stored == files.count
    }

    func downloadShared(_ file: SharedFile, to destination: SharedDestination, project: String) async {
        guard let client else { return }
        let action = "shared-\(file.id)"
        busyActions.insert(action)
        defer { busyActions.remove(action) }
        do {
            let path = try await client.getShared(id: file.id, destination: destination, project: project)
            sharedDownloads[file.id] = path
            announce("Saved to \(Format.shortPath(path)).", tone: .success)
        } catch {
            announce(error: error)
        }
    }

    func removeShared(_ file: SharedFile, project: String) async {
        let done = await run("shared-\(file.id)") { try await $0.removeShared(id: file.id, project: project) }
        guard done else { return }
        sharedDownloads[file.id] = nil
        announce("Removed \(file.name ?? "the file").", tone: .success)
        await refreshShared(project: project)
    }

    func refreshPolicy() async {
        guard let client else { return }
        execPolicy.begin()
        execAudit.begin()
        async let policy = attempt { try await client.execPolicy() }
        async let audit = attempt { try await client.execAudit(tail: Metrics.Policy.auditTail) }
        switch await policy {
        case .success(let value): execPolicy.succeed(value)
        case .failure(let error): execPolicy.fail(error.localizedDescription)
        }
        switch await audit {
        case .success(let value): execAudit.succeed(value)
        case .failure(let error): execAudit.fail(error.localizedDescription)
        }
    }

    // every edit goes through the CLI, which owns the policy file; the view shows what the CLI reads back
    @discardableResult
    func editPolicy(_ work: (ProjClient) async throws -> Void) async -> Bool {
        let done = await run("execPolicy", work)
        await refreshPolicy()
        return done
    }

    var pendingApprovals: [PendingApproval] {
        let all = owned.filter(\.isAlive).flatMap { session in
            session.report.execRequests.map { PendingApproval(sessionID: session.id, sessionTitle: session.title, question: .exec($0)) }
                + session.report.peerAsks.map { PendingApproval(sessionID: session.id, sessionTitle: session.title, question: .peer($0)) }
        }
        return all.sorted { ($0.deadline ?? .distantFuture) < ($1.deadline ?? .distantFuture) }
    }

    func answer(_ approval: PendingApproval, with answer: ApprovalAnswer) {
        guard let session = owned.first(where: { $0.id == approval.sessionID }) else { return }
        switch approval.question {
        case .exec(let request): session.send(answer.command(for: request.id))
        case .peer(let ask): session.send(answer.command(for: ask.id))
        }
    }

    // the prompt waits on a timer, so a window behind others asks for the user
    func attendToApprovals() {
        guard !pendingApprovals.isEmpty, !NSApp.isActive else { return }
        NSApp.requestUserAttention(.criticalRequest)
    }
}
