import SwiftUI

enum WindowID {
    static let main = "main"
}

// started from main.swift, which handles the `--status` launch before any scene exists
struct ProjApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) private var delegate
    @State private var store = ProjStore.shared

    var body: some Scene {
        Window("Proj", id: WindowID.main) {
            RootView()
                .environment(store)
                .frame(minWidth: Metrics.Window.minWidth, minHeight: Metrics.Window.minHeight)
        }
        .windowStyle(.hiddenTitleBar)
        .defaultSize(width: Metrics.Window.defaultWidth, height: Metrics.Window.defaultHeight)
        .commands {
            AppCommands(store: store)
        }

        MenuBarExtra {
            MenuBarContent()
                .environment(store)
        } label: {
            MenuBarLabel()
                .environment(store)
        }
        .menuBarExtraStyle(.window)
    }
}
