import SwiftUI

struct AppCommands: Commands {
    let store: ProjStore
    @Environment(\.openWindow) private var openWindow

    var body: some Commands {
        CommandGroup(replacing: .newItem) {
            Button("Host a Folder...") { present(.host) }
                .keyboardShortcut("n")
            Button("Join a Project...") { present(.join) }
                .keyboardShortcut("j")
            Divider()
            Button("Refresh") { refresh() }
                .keyboardShortcut("r")
        }

        CommandGroup(after: .appInfo) {
            Button("Check for Updates...") { checkForUpdates() }
        }

        CommandGroup(replacing: .appSettings) {
            Button("Settings...") { show(.settings) }
                .keyboardShortcut(",")
        }

        CommandGroup(replacing: .sidebar) {
            Button("Toggle Sidebar") {
                withAnimation(store.sidebarVisible ? Metrics.hide : Metrics.motion) {
                    store.sidebarVisible.toggle()
                }
            }
            .keyboardShortcut("\\")
        }

        CommandMenu("Go") {
            ForEach(Array(AppSection.primary.enumerated()), id: \.element) { index, section in
                Button(section.title) { show(section) }
                    .keyboardShortcut(KeyEquivalent(Character(String(index + 1))))
            }
        }
    }

    private func reveal() {
        openWindow(id: WindowID.main)
        NSApp.activate()
    }

    private func present(_ sheet: AppSheet) {
        reveal()
        store.sheet = sheet
    }

    private func show(_ section: AppSection) {
        reveal()
        store.selection = section
    }

    private func checkForUpdates() {
        reveal()
        Task { await store.checkForUpdates(announcing: true, presenting: true) }
    }

    private func refresh() {
        Task { await store.refreshAll() }
    }
}
