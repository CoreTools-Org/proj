import Foundation

extension ProjStore {
    var runningOwned: [ManagedSession] {
        owned.filter(\.isAlive)
    }

    func startHost(_ request: HostRequest) {
        guard let arguments = request.arguments else { return }
        launch(ManagedSession(kind: .host, title: request.title, arguments: arguments))
    }

    func startJoin(_ request: JoinRequest) {
        guard let arguments = request.arguments else { return }
        launch(ManagedSession(kind: .join, title: request.title, arguments: arguments))
    }

    private func launch(_ session: ManagedSession) {
        guard case .ready(let info) = cli else {
            announce("proj is not installed.", tone: .failure)
            return
        }
        session.onExit = { [weak self] finished in
            self?.sessionDidExit(finished)
        }
        owned.insert(session, at: 0)
        selection = .overview
        session.start(binary: info.binary)
        Task {
            try? await Task.sleep(for: Metrics.Polling.foreground)
            await self.pollStatus()
            await self.refreshLinks()
        }
    }

    // a clean stop disappears; a crash stays on screen with its error until dismissed
    private func sessionDidExit(_ session: ManagedSession) {
        if !session.failed {
            dismiss(session)
        }
        Task {
            await self.pollStatus()
            await self.refreshLinks()
            await self.refreshCloud()
        }
    }

    func hostActionKey(_ report: SessionReport) -> String {
        "hostOnline-\(report.session.pid)"
    }

    // the host keeps serving its lan guests either way; going online needs the account
    func setOnline(_ online: Bool, for report: SessionReport) async {
        let root = report.session.root
        guard !root.isEmpty else { return }
        let done = await run(hostActionKey(report)) { client in
            if online {
                try await client.hostOnline(root: root)
            } else {
                try await client.hostOffline(root: root)
            }
        }
        guard done else { return }
        announce(online ? "\(report.displayName) is online." : "\(report.displayName) is offline.", tone: .success)
        await pollStatus()
        await refreshLinks()
    }

    func dismiss(_ session: ManagedSession) {
        owned.removeAll { $0.id == session.id }
    }

    func stopAll() async {
        let running = runningOwned
        for session in running { session.stop() }
        while running.contains(where: \.isAlive) {
            try? await Task.sleep(for: .milliseconds(100))
        }
    }
}
