import Foundation

extension ProjStore {
    // the key is checked first: `sandbox ls` needs it, and a missing key is a state to set up, not an error
    func refreshSandboxes() async {
        guard let client else { return }
        sandboxKey.begin()
        sandboxes.begin()
        switch await attempt({ try await client.sandboxKeyStatus() }) {
        case .failure(let error):
            sandboxKey.fail(error.localizedDescription)
            sandboxes.reset()
            return
        case .success(let state):
            sandboxKey.succeed(state)
            guard case .valid = state else {
                sandboxes.reset()
                return
            }
        }
        switch await attempt({ try await client.sandboxes() }) {
        case .success(let boxes): sandboxes.succeed(boxes)
        case .failure(let error): sandboxes.fail(error.localizedDescription)
        }
    }

    @discardableResult
    func saveSandboxKey(_ key: String) async -> Bool {
        let done = await run("sandboxKey") { try await $0.sandboxKeySet(key) }
        guard done else { return false }
        announce("Saved the instabox key.", tone: .success)
        await refreshSandboxes()
        return true
    }

    func removeSandboxKey() async {
        let done = await run("sandboxKey") { try await $0.sandboxKeyRemove() }
        guard done else { return }
        announce("Removed the instabox key.", tone: .success)
        await refreshSandboxes()
    }

    // a project's Sandbox button: the new-box sheet when a key is stored, else the screen where one is added
    func openSandbox(for project: CloudProject) {
        if case .valid? = sandboxKey.value {
            presentNewSandbox(project: project.reference)
        } else {
            selection = .sandboxes
        }
    }

    // a failed load drops the old options, so the sheet never offers choices the plan may no longer allow
    func refreshSandboxOptions() async {
        guard let client else { return }
        sandboxOptions.begin()
        switch await attempt({ try await client.sandboxOptions() }) {
        case .success(let options):
            sandboxOptions.succeed(options)
        case .failure(let error):
            sandboxOptions.reset()
            sandboxOptions.fail(error.localizedDescription)
        }
    }

    // the sheet opens at once on what is cached; the projects and options always reload behind it
    func presentNewSandbox(project: String = "") {
        sandboxPreset = SandboxRequest(project: project)
        sheet = .sandbox
        Task {
            async let fetchedProjects: Void = refreshProjects()
            async let fetchedOptions: Void = refreshSandboxOptions()
            await fetchedProjects
            await fetchedOptions
        }
    }

    @discardableResult
    func createSandbox(_ request: SandboxRequest) async -> Bool {
        let done = await run("sandboxUp") { try await $0.sandboxUp(request) }
        await refreshSandboxes()
        guard done else { return false }
        announce("Sandbox ready.", tone: .success)
        await refreshCloud()
        return true
    }

    func stopSandbox(_ box: SandboxBox, choice: SandboxChoice) async {
        let done = await run("sandbox-\(box.id)") { try await $0.sandboxDown(name: box.name, choice: choice) }
        await refreshSandboxes()
        guard done else { return }
        switch choice {
        case .delete: announce("Deleted \(box.name).", tone: .success)
        case .pause: announce("Paused \(box.name).", tone: .success)
        case .keep: announce("Stopped proj in \(box.name).", tone: .success)
        }
        await refreshCloud()
    }
}
