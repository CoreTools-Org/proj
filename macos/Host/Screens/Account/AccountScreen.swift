import SwiftUI

struct AccountScreen: View {
    @Environment(ProjStore.self) private var store
    @State private var confirmingSignOut = false

    var body: some View {
        ScreenScaffold("Account", subtitle: store.signedInAccount?.email ?? "proj cloud") {
            RefreshButton()
        } content: {
            switch store.account.value {
            case .signedIn(let account):
                SignedInView(account: account, confirmingSignOut: $confirmingSignOut)
            case .signedOut(let detail):
                SignedOutView(detail: detail)
            case nil:
                if let error = store.account.error {
                    InlineBanner(tone: .failure, symbol: "xmark.octagon.fill", title: "Could not load the account", message: error) {
                        Button("Try Again") { Task { await store.refreshAccount() } }
                            .buttonStyle(.proj())
                    }
                } else {
                    SkeletonList(rows: 2)
                }
            }
        }
        .confirmationDialog("Sign out of proj cloud?", isPresented: $confirmingSignOut, titleVisibility: .visible) {
            Button("Sign Out", role: .destructive) {
                Task { await store.signOut() }
            }
            Button("Cancel", role: .cancel) {}
        } message: {
            Text("This machine is revoked and forgets the account. Running sessions that use proj cloud may stop.")
        }
    }
}

private struct SignedInView: View {
    let account: Account
    @Binding var confirmingSignOut: Bool

    @Environment(ProjStore.self) private var store

    var body: some View {
        SettingsSection("Profile") {
            SettingsFormRow(account.displayName, detail: account.email) {
                Button("Sign Out") { confirmingSignOut = true }
                    .buttonStyle(.proj(.destructive))
                    .disabled(store.isBusy("signOut"))
            }
            DetailRow(label: "Server", value: account.server)
        }
        SettingsSection("Plan") {
            SettingsFormRow(account.plan.title, detail: planDetail) {
                StatusPill(text: account.plan.stateLabel, tone: account.plan.tone)
            }
        }
        SettingsSection("Usage") {
            VStack(alignment: .leading, spacing: Metrics.Spacing.l) {
                UsageGauge(title: "Storage", used: account.usage.storageBytes, quota: account.usage.storageQuota)
                UsageGauge(title: "Build cache", used: account.usage.cacheBytes, quota: account.usage.cacheQuota)
            }
            .padding(Metrics.Spacing.l)
            .frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    private var planDetail: String? {
        guard let until = account.plan.readOnlyUntil else { return nil }
        return "Read only until \(until)"
    }
}

struct UsageGauge: View {
    let title: String
    let used: UInt64
    let quota: UInt64

    private static let warningFraction = 0.8

    var body: some View {
        if quota == 0 {
            HStack {
                Text(title)
                    .font(.ui(Metrics.Size.row, .medium))
                    .foregroundStyle(Theme.text.color)
                Spacer(minLength: Metrics.Spacing.m)
                Text("\(Format.bytes(used)), no quota")
                    .font(.ui(Metrics.Size.caption))
                    .foregroundStyle(Theme.secondaryText.color)
            }
        } else {
            let fraction = Format.fraction(done: used, total: quota)
            LabeledGauge(
                title: title,
                detail: "\(Format.bytes(used)) of \(Format.bytes(quota))  \u{00B7}  \(Format.percent(fraction))",
                value: fraction,
                tone: fraction >= 1 ? .failure : (fraction >= Self.warningFraction ? .warning : .accent)
            )
        }
    }
}

private struct SignedOutView: View {
    let detail: String

    @Environment(ProjStore.self) private var store

    var body: some View {
        switch store.login {
        case .idle:
            EmptyState(
                title: "Sign in to proj cloud",
                message: "An account lets this Mac host relay projects, join cloud projects and see its machines. Sign-in opens your browser to confirm a code."
            ) {
                Button("Sign In") { store.signIn() }
                    .buttonStyle(.proj(.primary))
            }
            .frame(minHeight: Metrics.Window.minHeight - Metrics.Screen.headerHeight * 2)
        case .starting:
            VStack(spacing: Metrics.Spacing.m) {
                ProgressView().controlSize(.small)
                Text("Contacting proj cloud...")
                    .font(.ui(Metrics.Size.body))
                    .foregroundStyle(Theme.secondaryText.color)
                Button("Cancel") { store.cancelSignIn() }
                    .buttonStyle(.proj())
            }
            .frame(maxWidth: .infinity, minHeight: Metrics.Window.minHeight / 2)
        case .waiting(let code, let url):
            DeviceCodeCard(code: code, url: url)
        case .failed(let message):
            InlineBanner(tone: .failure, symbol: "xmark.octagon.fill", title: "Sign-in did not complete", message: message) {
                Button("Try Again") { store.dismissLoginFailure(); store.signIn() }
                    .buttonStyle(.proj(.primary))
                Button("Dismiss") { store.dismissLoginFailure() }
                    .buttonStyle(.proj())
            }
        }
    }
}

private struct DeviceCodeCard: View {
    let code: String
    let url: URL?

    @Environment(ProjStore.self) private var store

    var body: some View {
        Panel {
            VStack(spacing: Metrics.Spacing.l) {
                Text("Confirm this code in your browser")
                    .font(.ui(Metrics.Size.title, .semibold))
                    .foregroundStyle(Theme.text.color)
                Text(code)
                    .font(.mono(Metrics.Size.code, .semibold))
                    .foregroundStyle(Theme.text.color)
                    .textSelection(.enabled)
                    .accessibilityLabel("Device code \(code)")
                if let url {
                    Text(url.absoluteString)
                        .font(.mono(Metrics.Size.small))
                        .foregroundStyle(Theme.secondaryText.color)
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .textSelection(.enabled)
                }
                HStack(spacing: Metrics.Spacing.s) {
                    ProgressView().controlSize(.small)
                    Text("Waiting for approval")
                        .font(.ui(Metrics.Size.caption))
                        .foregroundStyle(Theme.secondaryText.color)
                }
                HStack(spacing: Metrics.Spacing.s) {
                    CopyButton(text: code, title: "Copy code")
                    if url != nil {
                        Button("Open Browser Again") { store.reopenLoginURL() }
                            .buttonStyle(.proj())
                    }
                    Button("Cancel") { store.cancelSignIn() }
                        .buttonStyle(.proj(.ghost))
                }
            }
            .frame(maxWidth: .infinity)
        }
    }
}
