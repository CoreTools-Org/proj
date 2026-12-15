import Foundation

extension ProjStore {
    func refreshCloud() async {
        guard let client else { return }
        guard isSignedIn else {
            projects.reset()
            machines.reset()
            return
        }
        projects.begin()
        machines.begin()
        async let fetchedProjects = attempt { try await client.projects() }
        async let fetchedMachines = attempt { try await client.machines() }
        switch await fetchedProjects {
        case .success(let value): projects.succeed(value)
        case .failure(let error): projects.fail(error.localizedDescription)
        }
        switch await fetchedMachines {
        case .success(let value): machines.succeed(value)
        case .failure(let error): machines.fail(error.localizedDescription)
        }
    }

    // projects alone, for screens that need a fresh list without the machines round trip
    func refreshProjects() async {
        guard let client, isSignedIn else { return }
        projects.begin()
        switch await attempt({ try await client.projects() }) {
        case .success(let value): projects.succeed(value)
        case .failure(let error): projects.fail(error.localizedDescription)
        }
    }

    func refreshLinks() async {
        guard let client else { return }
        links.begin()
        do {
            links.succeed(try await client.links())
        } catch {
            links.fail(error.localizedDescription)
        }
    }

    func links(for project: CloudProject) -> [DirectoryLink] {
        (links.value ?? []).filter { $0.projectID == project.id }
    }

    var unmatchedLinks: [DirectoryLink] {
        let known = Set((projects.value ?? []).map(\.id))
        return (links.value ?? []).filter { !known.contains($0.projectID) }
    }

    @discardableResult
    func createProject(name: String, relay: Bool) async -> Bool {
        let done = await run("createProject") { try await $0.createProject(name: name, relay: relay) }
        guard done else { return false }
        announce("Created \(name).", tone: .success)
        await refreshCloud()
        return true
    }

    func deleteProject(_ project: CloudProject) async {
        let done = await run("delete-\(project.id)") { try await $0.deleteProject(name: project.name) }
        guard done else { return }
        announce("Deleted \(project.name).", tone: .success)
        await refreshCloud()
        await refreshLinks()
    }

    func link(_ project: CloudProject, to folder: URL) async {
        let done = await run("link-\(project.id)") { try await $0.link(project: project.id, path: folder.path) }
        guard done else { return }
        announce("Linked \(folder.lastPathComponent) to \(project.name).", tone: .success)
        await refreshLinks()
    }

    func unlink(_ link: DirectoryLink) async {
        let done = await run("unlink-\(link.path)") { try await $0.unlink(path: link.path) }
        guard done else { return }
        announce("Unlinked \(URL(fileURLWithPath: link.path).lastPathComponent).", tone: .success)
        await refreshLinks()
    }

    func revoke(_ machine: Machine) async {
        let done = await run("revoke-\(machine.id)") { try await $0.revokeMachine(id: machine.id) }
        guard done else { return }
        announce("Revoked \(machine.name).", tone: .success)
        await refreshCloud()
    }
}
