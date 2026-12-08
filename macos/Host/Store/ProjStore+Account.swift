import AppKit
import Foundation

extension ProjStore {
    func refreshAccount() async {
        guard let client else { return }
        account.begin()
        do {
            account.succeed(try await client.whoami())
        } catch {
            account.fail(error.localizedDescription)
        }
    }

    func signIn() {
        guard case .ready(let info) = cli else { return }
        switch login {
        case .starting, .waiting: return
        case .idle, .failed: break
        }
        login = .starting
        loginSession = LoginSession()
        let process = StreamingProcess(binary: info.binary, arguments: ["login", "--no-tui"])
        process.onLine = { [weak self] line, channel in
            self?.loginDidPrint(line, isError: channel == .error)
        }
        process.onExit = { [weak self] status in
            self?.loginDidExit(status)
        }
        do {
            try process.launch()
            loginProcess = process
        } catch {
            login = .failed(error.localizedDescription)
        }
    }

    func cancelSignIn() {
        loginSession.cancelled = true
        if let loginProcess {
            loginProcess.terminate()
        } else {
            login = .idle
        }
    }

    func dismissLoginFailure() {
        if case .failed = login { login = .idle }
    }

    func reopenLoginURL() {
        if case .waiting(_, let url?) = login { NSWorkspace.shared.open(url) }
    }

    func signOut() async {
        let done = await run("signOut") { try await $0.logout() }
        guard done else { return }
        announce("Signed out.", tone: .success)
        await afterAccountChange()
    }

    func afterAccountChange() async {
        await refreshAccount()
        await refreshCloud()
        await refreshLinks()
    }

    private func loginDidPrint(_ line: String, isError: Bool) {
        loginSession.parser.feed(line, isError: isError)
        guard let code = loginSession.parser.code else { return }
        let url = loginSession.parser.url
        login = .waiting(code: code, url: url)
        if !loginSession.opened, let url {
            loginSession.opened = true
            NSWorkspace.shared.open(url)
        }
    }

    private func loginDidExit(_ status: Int32) {
        loginProcess = nil
        if status == 0 {
            login = .idle
            Task { await self.afterAccountChange() }
        } else if loginSession.cancelled {
            login = .idle
        } else {
            login = .failed(loginSession.parser.lastError ?? "Sign-in did not complete.")
        }
    }
}
