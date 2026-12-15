import SwiftUI

// the questions a node asks its user, one at a time over everything else: a command another machine wants to
// run here, or a code to compare with another machine; the answers go to the session's stdin
struct ApprovalOverlay: View {
    @Environment(ProjStore.self) private var store

    var body: some View {
        let queue = store.pendingApprovals
        if let current = queue.first {
            ZStack {
                Color.black.opacity(Metrics.Opacity.scrim)
                    .ignoresSafeArea()
                ApprovalCard(approval: current, position: 1, total: queue.count)
                    .id(current.id)
                    .padding(Metrics.Spacing.xl)
            }
            .transition(.opacity)
            .accessibilityAddTraits(.isModal)
        }
    }
}

private struct ApprovalCard: View {
    let approval: PendingApproval
    let position: Int
    let total: Int

    @Environment(ProjStore.self) private var store
    @State private var answered = false
    // a card that just came up takes no answer, so a click meant for the one before cannot land on it
    @State private var ready = false
    private static let settle: Duration = .milliseconds(750)

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: Metrics.Radius.group, style: .continuous)
        VStack(alignment: .leading, spacing: Metrics.Spacing.l) {
            header
            switch approval.question {
            case .exec(let request): ExecContent(request: request)
            case .peer(let ask): PeerContent(ask: ask)
            }
            buttons
        }
        .padding(Metrics.Spacing.xl)
        .frame(width: Metrics.Remote.approvalWidth)
        .background(Theme.card.color, in: shape)
        .overlay(shape.strokeBorder(Theme.divider.color, lineWidth: Metrics.Card.borderWidth))
        .disabled(answered)
        .accessibilityElement(children: .contain)
        .task {
            try? await Task.sleep(for: Self.settle)
            ready = true
        }
    }

    private var header: some View {
        HStack(spacing: Metrics.Spacing.s) {
            Image(systemName: symbol)
                .foregroundStyle(Theme.warning.color)
                .accessibilityHidden(true)
            Text(title)
                .font(.ui(Metrics.Size.title, .semibold))
                .foregroundStyle(Theme.text.color)
                .accessibilityAddTraits(.isHeader)
            Spacer(minLength: Metrics.Spacing.m)
            if total > 1 {
                StatusPill(text: "\(position) of \(total)", tone: .warning)
            }
            if let deadline = approval.deadline {
                Countdown(deadline: deadline)
            }
        }
    }

    @ViewBuilder
    private var buttons: some View {
        switch approval.question {
        case .exec(let request):
            VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
                HStack(spacing: Metrics.Spacing.s) {
                    answer("Allow Once", .allowOnce, kind: .primary)
                    answer("Allow and Remember", .allowAndRemember)
                        .disabled(!request.canRemember)
                    Spacer(minLength: 0)
                    answer("Reject", .reject)
                    answer("Reject and Deny", .rejectAndDeny, kind: .destructive)
                }
                Text(request.rememberOffReason ?? "Remembering saves the answer in this Mac's remote command policy, so the same command is not asked about again.")
                    .font(.ui(Metrics.Size.small))
                    .foregroundStyle(request.canRemember ? Theme.secondaryText.color : Theme.warning.color)
                    .fixedSize(horizontal: false, vertical: true)
            }
        case .peer(let ask):
            VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
                HStack(spacing: Metrics.Spacing.s) {
                    if ask.role != "viewer" {
                        answer("Accept as Editor", .accept(role: "editor"), kind: .primary)
                    }
                    answer("Accept as Viewer", .accept(role: "viewer"), kind: ask.role == "viewer" ? .primary : .secondary)
                    Spacer(minLength: 0)
                    answer("Reject", .refuse, kind: .destructive)
                }
                Text(peerChoices(ask))
                    .font(.ui(Metrics.Size.small))
                    .foregroundStyle(Theme.secondaryText.color)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    private func answer(_ title: String, _ answer: ApprovalAnswer, kind: ProjButtonStyle.Kind = .secondary) -> some View {
        Button(title) {
            answered = true
            store.answer(approval, with: answer)
        }
        .buttonStyle(.proj(kind))
        .disabled(!ready)
    }

    private func peerChoices(_ ask: PeerAsk) -> String {
        let editor = "Editor can change the project's files and can run commands only where the remote command policy allows."
        let viewer = "Viewer can only read."
        let reject = "Reject refuses the connection."
        return ask.role == "viewer" ? "\(viewer) \(reject)" : "\(editor) \(viewer) \(reject)"
    }

    private var title: String {
        switch approval.question {
        case .exec(let request): "\(request.callerName) wants to run a command"
        case .peer(let ask): ask.incoming ? "A machine wants to connect" : "Compare codes to connect"
        }
    }

    private var symbol: String {
        switch approval.question {
        case .exec: "terminal"
        case .peer: "link.badge.plus"
        }
    }
}

private struct Countdown: View {
    let deadline: Date

    var body: some View {
        TimelineView(.periodic(from: .now, by: 1)) { context in
            let left = max(0, Int(deadline.timeIntervalSince(context.date).rounded(.up)))
            Text(left > 0 ? "\(left) s left" : "Expired")
                .font(.ui(Metrics.Size.small, .medium))
                .foregroundStyle(left > 10 ? Theme.secondaryText.color : Theme.failure.color)
                .monospacedDigit()
        }
    }
}

private struct ExecContent: View {
    let request: ExecRequest

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Spacing.m) {
            commandBox
            SettingsGroup {
                DetailRow(label: "Machine", value: request.callerName)
                DetailRow(label: "Fingerprint", value: request.fpr, monospaced: true)
                DetailRow(label: "Role", value: request.role.capitalized)
                DetailRow(label: "Working directory", value: CommandText.visible(request.cwd))
                DetailRow(label: "Terminal", value: request.pty ? "Yes" : "No")
                if request.stdin {
                    DetailRow(label: "Input", value: "Open: the caller can send this job input while it runs")
                }
                DetailRow(label: "Environment", value: request.env.isEmpty ? "None" : request.env.map(CommandText.visible).joined(separator: ", "))
                if !request.limits.isEmpty {
                    DetailRow(label: "Limits", value: request.limits)
                }
            }
        }
    }

    // never a scroll view: what is not on screen is named by the marker, so nothing can be approved unseen
    private var commandBox: some View {
        let shape = RoundedRectangle(cornerRadius: Metrics.Radius.control, style: .continuous)
        let shown = request.shown
        return VStack(alignment: .leading, spacing: Metrics.Spacing.xs) {
            Text(request.command.kind)
                .font(.ui(Metrics.Size.small, .semibold))
                .foregroundStyle(Theme.secondaryText.color)
            commandText(shown.head)
            if shown.hiddenBytes > 0 {
                Text("[\(shown.hiddenBytes) bytes hidden]")
                    .font(.mono(Metrics.Size.small, .semibold))
                    .foregroundStyle(Theme.warning.color)
                commandText(shown.tail)
            }
        }
        .padding(Metrics.Spacing.m)
        .background(Theme.chipFill.color, in: shape)
        .overlay(shape.strokeBorder(Theme.chipStroke.color, lineWidth: Metrics.Card.borderWidth))
        .accessibilityElement(children: .combine)
        .accessibilityLabel(shown.hiddenBytes > 0
            ? "Command, start: \(shown.head). \(shown.hiddenBytes) bytes hidden. End: \(shown.tail)"
            : "Command: \(shown.head)")
    }

    private func commandText(_ text: String) -> some View {
        Text(verbatim: text)
            .font(.mono(Metrics.Size.body))
            .foregroundStyle(Theme.text.color)
            .textSelection(.enabled)
            .fixedSize(horizontal: false, vertical: true)
            .frame(maxWidth: .infinity, alignment: .leading)
    }
}

private struct PeerContent: View {
    let ask: PeerAsk

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Spacing.m) {
            Text(ask.summary)
                .font(.ui(Metrics.Size.body, .medium))
                .foregroundStyle(Theme.text.color)
                .fixedSize(horizontal: false, vertical: true)
                .textSelection(.enabled)
            Text(ask.sas)
                .font(.mono(Metrics.Size.code, .semibold))
                .foregroundStyle(Theme.text.color)
                .textSelection(.enabled)
                .accessibilityLabel("Code \(ask.sas)")
            note("The same code must appear on \(ask.displayName) before you accept.")
            if ask.sandbox {
                note("A sandbox box shows its code in its own terminal only.")
            }
            if let earlier = ask.approvedEarlier {
                note(earlier)
            }
            SettingsGroup {
                DetailRow(label: "Machine", value: ask.unverified ? "\(ask.displayName) (unverified name)" : ask.displayName)
                if !ask.machineID.isEmpty {
                    DetailRow(label: "Machine ID", value: ask.machineID, monospaced: true)
                }
                if !ask.platform.isEmpty {
                    DetailRow(label: "Platform", value: ask.platform)
                }
                if let kind = ask.kind {
                    DetailRow(label: "Kind", value: kind)
                }
                if !ask.projectName.isEmpty {
                    DetailRow(label: "Project", value: ask.projectName)
                }
                if !ask.fpr.isEmpty {
                    DetailRow(label: "Fingerprint", value: ask.fpr, monospaced: true)
                }
            }
            if ask.unverified {
                Text("The server reports this name and this Mac has not seen it before. Only the code and the fingerprint are checked.")
                    .font(.ui(Metrics.Size.small))
                    .foregroundStyle(Theme.warning.color)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }

    private func note(_ text: String) -> some View {
        Text(text)
            .font(.ui(Metrics.Size.caption))
            .foregroundStyle(Theme.secondaryText.color)
            .fixedSize(horizontal: false, vertical: true)
    }
}
