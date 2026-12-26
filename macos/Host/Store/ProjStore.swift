import AppKit
import Foundation
import Observation

enum AppSection: String, CaseIterable, Identifiable, Hashable {
    case overview
    case projects
    case machines
    case jobs
    case shared
    case sandboxes
    case health
    case account
    case settings

    var id: String { rawValue }

    // the sidebar lists these; settings has its own footer row
    static let primary: [AppSection] = [.overview, .projects, .machines, .jobs, .shared, .sandboxes, .health, .account]

    var title: String {
        switch self {
        case .settings: "Settings"
        case .overview: "Overview"
        case .projects: "Projects"
        case .machines: "Machines"
        case .jobs: "Jobs"
        case .shared: "Shared"
        case .sandboxes: "Sandboxes"
        case .health: "Health"
        case .account: "Account"
        }
    }

    var symbol: String {
        switch self {
        case .settings: "gearshape"
        case .overview: "rectangle.on.rectangle"
        case .projects: "folder"
        case .machines: "desktopcomputer"
        case .jobs: "terminal"
        case .shared: "tray.and.arrow.up"
        case .sandboxes: "shippingbox"
        case .health: "checkmark.shield"
        case .account: "person.crop.circle"
        }
    }
}

enum AppSheet: String, Identifiable {
    case host
    case join
    case sandbox
    case update

    var id: String { rawValue }
}

struct CliInfo: Equatable {
    let binary: URL
    var version: String?
}

enum CliState: Equatable {
    case locating
    case missing
    case ready(CliInfo)
}

enum LoginFlow: Equatable {
    case idle
    case starting
    case waiting(code: String, url: URL?)
    case failed(String)
}

// the one environment object; state lives here, behaviour is split into ProjStore+Feature.swift files
@MainActor
@Observable
final class ProjStore {
    static let shared = ProjStore()
    static let fixTimeout: TimeInterval = 120
    static let fixOutputLines = 12

    var cli: CliState = .locating
    var selection: AppSection = .overview
    var sidebarVisible = true
    var sheet: AppSheet?
    var toast: Toast?

    var account = Remote<AccountState>()
    var projects = Remote<[CloudProject]>()
    var machines = Remote<[Machine]>()
    var remoteProject: String?
    var liveNodes = Remote<LiveView>()
    var remoteJobs = Remote<[RemoteJob]>()
    var sharedProjects: [String: SharedProjectState] = [:]
    var sharedDownloads: [String: String] = [:]
    var execPolicy = Remote<ExecPolicy>()
    var execAudit = Remote<[AuditEntry]>()
    var sandboxes = Remote<[SandboxBox]>()
    var sandboxKey = Remote<SandboxKeyState>()
    var sandboxOptions = Remote<SandboxOptions>()
    var sandboxPreset = SandboxRequest()
    var links = Remote<[DirectoryLink]>()
    var doctor = Remote<[DoctorCheck]>()
    var config = Remote<[ConfigEntry]>()
    var module = Remote<ModuleStatus>()
    var configPath: String?
    var launchFinished = false
    var statusLoaded = false

    var reports: [SessionReport] = []
    var statusError: String?
    var throughput: [Int: ThroughputSample] = [:]
    var owned: [ManagedSession] = []

    var updateCheck = Remote<UpdateCheck>()
    var updateFlow = UpdateFlow.idle
    var lastUpdateCheck = UserDefaults.standard.object(forKey: Preferences.lastUpdateCheckKey) as? Date

    var login: LoginFlow = .idle
    var pendingKeys: Set<String> = []
    var configErrors: [String: String] = [:]
    var busyActions: Set<String> = []
    var fixRuns: [String: FixRun] = [:]

    @ObservationIgnored var started = false
    @ObservationIgnored var pollTask: Task<Void, Never>?
    @ObservationIgnored var statusInFlight = false
    @ObservationIgnored var tracker = ThroughputTracker()
    @ObservationIgnored var loginProcess: StreamingProcess?
    @ObservationIgnored var loginSession = LoginSession()
    @ObservationIgnored var updateProcess: StreamingProcess?
    @ObservationIgnored var relauncher: Relauncher?
    @ObservationIgnored var updateOutput: [String] = []
    @ObservationIgnored var toastTask: Task<Void, Never>?
    @ObservationIgnored var launchBegan = ContinuousClock.now
    @ObservationIgnored var activationObserver: NSObjectProtocol?
    @ObservationIgnored var doctorRerunQueued = false
    @ObservationIgnored var remoteScopes: [String: String] = [:]
    @ObservationIgnored var sharedInFlight: Set<String> = []
    @ObservationIgnored var sharedRerun: Set<String> = []

    init() {}

    var client: ProjClient? {
        if case .ready(let info) = cli { ProjClient(binary: info.binary) } else { nil }
    }

    var isSignedIn: Bool { account.value?.account != nil }
    var signedInAccount: Account? { account.value?.account }

    func start() {
        guard !started else { return }
        started = true
        observeActivation()
        beginLaunch()
    }

    func locateCLI() async {
        guard let binary = ProjLocator.locate() else {
            cli = .missing
            pollTask?.cancel()
            pollTask = nil
            return
        }
        cli = .ready(CliInfo(binary: binary, version: nil))
        startPolling()
        async let version = ProjClient(binary: binary).version()
        async let refresh: Void = refreshAll()
        let resolved = await version
        cli = .ready(CliInfo(binary: binary, version: resolved))
        await refresh
    }

    func refreshAll() async {
        async let account: Void = refreshAccount()
        async let links: Void = refreshLinks()
        async let doctor: Void = refreshDoctor()
        async let config: Void = refreshConfig()
        async let module: Void = refreshModule()
        await account
        await refreshCloud()
        await links
        await doctor
        await config
        await module
    }

    func announce(_ message: String, tone: Tone = .info) {
        let next = Toast(message: message, tone: tone)
        toast = next
        toastTask?.cancel()
        toastTask = Task { [weak self] in
            try? await Task.sleep(for: Metrics.Toast.lifetime)
            guard !Task.isCancelled else { return }
            if self?.toast?.id == next.id { self?.toast = nil }
        }
    }

    func announce(error: Error) {
        announce(error.localizedDescription, tone: .failure)
    }

    // runs a CLI action with a busy marker, reports failure as a toast and returns whether it succeeded
    @discardableResult
    func run(_ action: String, _ work: (ProjClient) async throws -> Void) async -> Bool {
        guard let client else { return false }
        busyActions.insert(action)
        defer { busyActions.remove(action) }
        do {
            try await work(client)
            return true
        } catch {
            announce(error: error)
            return false
        }
    }

    func isBusy(_ action: String) -> Bool {
        busyActions.contains(action)
    }
}
