import SwiftUI

struct RootView: View {
    @Environment(ProjStore.self) private var store
    @AppStorage(Preferences.sidebarWidthKey) private var storedSidebarWidth = Double(Metrics.Sidebar.defaultWidth)

    var body: some View {
        @Bindable var store = store
        let width = Metrics.Sidebar.clamped(CGFloat(storedSidebarWidth))
        HStack(spacing: 0) {
            if store.sidebarVisible {
                SidebarView()
                    .frame(width: width)
                    .transition(.move(edge: .leading).combined(with: .opacity))
                SidebarResizeHandle(width: width) { storedSidebarWidth = Double($0) }
                    .frame(width: Metrics.Sidebar.resizeHandleWidth)
            }
            ContentCard(hasSidebar: store.sidebarVisible) {
                SectionRouter(section: store.selection)
            }
        }
        .background(Theme.windowBackground.color)
        .background(WindowConfigurator())
        .ignoresSafeArea()
        .overlay(alignment: .bottom) {
            if let toast = store.toast {
                ToastView(toast: toast)
                    .padding(.bottom, Metrics.Toast.bottomPadding)
                    .transition(.move(edge: .bottom).combined(with: .opacity))
            }
        }
        .overlay {
            if !store.launchFinished {
                LaunchView()
                    .transition(.opacity)
            }
        }
        .overlay { ApprovalOverlay() }
        .animation(Metrics.hide, value: store.launchFinished)
        .animation(Metrics.hide, value: store.pendingApprovals.first?.id)
        .animation(Metrics.motion, value: store.toast)
        .animation(store.sidebarVisible ? Metrics.motion : Metrics.hide, value: store.sidebarVisible)
        .sheet(item: $store.sheet) { sheet in
            switch sheet {
            case .host: HostSheet()
            case .join: JoinSheet()
            case .sandbox: NewSandboxSheet()
            case .update: UpdateSheet()
            }
        }
        .tint(Theme.accent.color)
        .onChange(of: store.selection) { _, section in
            Task { await store.sectionDidAppear(section) }
        }
        .onChange(of: store.pendingApprovals.map(\.id)) {
            store.attendToApprovals()
        }
    }
}

private struct SectionRouter: View {
    let section: AppSection
    @Environment(ProjStore.self) private var store

    var body: some View {
        switch store.cli {
        case .missing:
            InstallProjView()
        case .locating:
            ScrollView {
                SkeletonList()
                    .padding(Metrics.Screen.padding)
            }
        case .ready:
            switch section {
            case .overview: OverviewScreen()
            case .projects: ProjectsScreen()
            case .machines: MachinesScreen()
            case .jobs: JobsScreen()
            case .shared: SharedScreen()
            case .sandboxes: SandboxesScreen()
            case .health: HealthScreen()
            case .account: AccountScreen()
            case .settings: SettingsView()
            }
        }
    }
}

extension ProjStore {
    // slow resources refresh when their screen comes up and has gone stale
    func sectionDidAppear(_ section: AppSection) async {
        switch section {
        case .overview:
            break
        case .projects:
            await refreshLinks()
            if projects.isStale(after: Metrics.Polling.staleAfter) { await refreshCloud() }
        case .machines:
            if machines.isStale(after: Metrics.Polling.staleAfter) { await refreshCloud() }
        case .jobs, .shared:
            break
        case .sandboxes:
            async let fetchedProjects: Void = refreshProjects()
            if sandboxKey.isStale(after: Metrics.Polling.staleAfter) { await refreshSandboxes() }
            await fetchedProjects
        case .health:
            if doctor.isStale(after: Metrics.Polling.staleAfter) { await refreshDoctor() }
            await refreshModule()
        case .account:
            if account.isStale(after: Metrics.Polling.staleAfter) { await afterAccountChange() }
        case .settings:
            await refreshConfig()
            await refreshPolicy()
        }
    }
}
