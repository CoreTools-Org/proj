import SwiftUI

struct ProjectsScreen: View {
    @Environment(ProjStore.self) private var store
    @State private var creating = false

    var body: some View {
        ScreenScaffold("Projects", subtitle: subtitle) {
            if store.isSignedIn {
                Button {
                    creating = true
                } label: {
                    Label("New Project", systemImage: "plus")
                }
                .buttonStyle(.proj())
            }
            Button {
                store.sheet = .host
            } label: {
                Label("Host a Folder", systemImage: "square.and.arrow.up")
            }
            .buttonStyle(.proj(.primary))
            RefreshButton()
        } content: {
            cloudSection
            linkedFoldersSection
        }
        .sheet(isPresented: $creating) {
            NewProjectSheet()
        }
    }

    private var subtitle: String {
        guard let projects = store.projects.value else { return "Cloud projects and linked folders" }
        return projects.count == 1 ? "1 cloud project" : "\(projects.count) cloud projects"
    }

    @ViewBuilder
    private var cloudSection: some View {
        if !store.isSignedIn {
            if store.account.isLoading, store.account.value == nil {
                SkeletonList(rows: 2)
            } else {
                InlineBanner(
                    tone: .info,
                    symbol: "person.crop.circle.badge.questionmark",
                    title: "Sign in to see your cloud projects",
                    message: "Linked folders on this Mac are listed below without an account."
                ) {
                    Button("Go to Account") { store.selection = .account }
                        .buttonStyle(.proj(.primary))
                }
            }
        } else if let error = store.projects.error, store.projects.value == nil {
            InlineBanner(tone: .failure, symbol: "xmark.octagon.fill", title: "Could not load projects", message: error) {
                Button("Try Again") { Task { await store.refreshCloud() } }
                    .buttonStyle(.proj())
            }
        } else if let projects = store.projects.value {
            if projects.isEmpty {
                EmptyState(
                    glyph: .symbol("tray"),
                    title: "No cloud projects yet",
                    message: "Create one here, or host a folder to a relay project from the Overview."
                ) {
                    Button("New Project") { creating = true }
                        .buttonStyle(.proj(.primary))
                }
                .frame(minHeight: Metrics.Window.minHeight / 2)
            } else {
                VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
                    SectionHeader("Cloud projects")
                    ForEach(projects) { project in
                        ProjectCard(project: project)
                    }
                }
            }
        } else {
            SkeletonList()
        }
    }

    @ViewBuilder
    private var linkedFoldersSection: some View {
        let unmatched = store.unmatchedLinks
        if !unmatched.isEmpty {
            VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
                SectionHeader(store.isSignedIn ? "Other linked folders" : "Linked folders")
                SettingsGroup {
                    ForEach(unmatched) { link in
                        LinkRow(link: link, project: nil)
                    }
                }
            }
        } else if let error = store.links.error {
            InlineBanner(tone: .warning, symbol: "exclamationmark.triangle.fill", title: "Could not read linked folders", message: error)
        }
    }
}
