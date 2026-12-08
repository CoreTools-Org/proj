import SwiftUI

struct HealthScreen: View {
    @Environment(ProjStore.self) private var store

    var body: some View {
        ScreenScaffold("Health", subtitle: subtitle) {
            Button {
                Task { await store.runChecks() }
            } label: {
                Label("Run Checks", systemImage: "stethoscope")
            }
            .buttonStyle(.proj())
            .disabled(store.doctor.isLoading)
        } content: {
            ModuleCard()
            HealthSummary()
            checks
            if case .ready(let info) = store.cli {
                CliCard(info: info)
            }
        }
        .task(id: store.moduleNeedsAttention) {
            guard store.moduleNeedsAttention else { return }
            while !Task.isCancelled {
                try? await Task.sleep(for: Metrics.Polling.module)
                guard !Task.isCancelled else { return }
                await store.refreshModule(quiet: true)
            }
        }
    }

    private var subtitle: String {
        if store.doctor.isLoading { return "Running checks" }
        guard store.doctor.value != nil else { return "Environment checks" }
        let count = store.attentionCount
        return count == 0 ? "Everything looks good" : (count == 1 ? "1 item needs attention" : "\(count) items need attention")
    }

    @ViewBuilder
    private var checks: some View {
        if let checks = store.doctor.value {
            let isRefreshing = store.doctor.isLoading
            ForEach(sections(of: checks), id: \.level) { section in
                VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
                    LevelHeader(level: section.level, count: section.items.count)
                    if section.level == .info {
                        NotesGroup(items: section.items)
                    } else {
                        SettingsGroup {
                            ForEach(section.items) { item in
                                CheckRow(check: item.check, index: item.index)
                            }
                        }
                    }
                }
                .opacity(isRefreshing ? Metrics.Opacity.refreshing : 1)
                .animation(Metrics.hide, value: isRefreshing)
            }
        } else if let error = store.doctor.error {
            InlineBanner(tone: .failure, symbol: "xmark.octagon.fill", title: "Could not run the checks", message: error) {
                Button("Try Again") { Task { await store.refreshDoctor() } }
                    .buttonStyle(.proj())
            }
        } else {
            SkeletonList(rows: 4)
        }
    }

    // a flat index across levels drives the staggered reveal
    private func sections(of checks: [DoctorCheck]) -> [(level: CheckLevel, items: [IndexedCheck])] {
        let groups = Dictionary(grouping: checks, by: \.level)
        var next = 0
        return groups.keys.sorted().map { level in
            let items = (groups[level] ?? []).map { check -> IndexedCheck in
                defer { next += 1 }
                return IndexedCheck(index: next, check: check)
            }
            return (level, items)
        }
    }
}

private struct IndexedCheck: Identifiable {
    let index: Int
    let check: DoctorCheck

    var id: String { check.id }
}

private struct NotesGroup: View {
    let items: [IndexedCheck]

    @State private var expanded = false

    var body: some View {
        let first = items.first?.index ?? 0
        SettingsGroup {
            Button {
                withAnimation(Metrics.motion) { expanded.toggle() }
            } label: {
                HStack(spacing: Metrics.Spacing.m) {
                    Text(items.count == 1 ? "1 note" : "\(items.count) notes")
                        .font(.ui(Metrics.Size.body, .medium))
                        .foregroundStyle(Theme.text.color)
                    Spacer(minLength: 0)
                    Image(systemName: "chevron.right")
                        .font(.ui(Metrics.Size.small, .semibold))
                        .foregroundStyle(Theme.tertiaryText.color)
                        .rotationEffect(.degrees(expanded ? 90 : 0))
                        .accessibilityHidden(true)
                }
                .padding(.horizontal, Metrics.Spacing.l)
                .padding(.vertical, Metrics.Spacing.m)
                .frame(maxWidth: .infinity, alignment: .leading)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .accessibilityValue(expanded ? "Expanded" : "Collapsed")
            .accessibilityHint(expanded ? "Hides the notes" : "Shows the notes")
            if expanded {
                ForEach(items) { item in
                    CheckRow(check: item.check, index: item.index - first)
                }
            }
        }
    }
}

private struct LevelHeader: View {
    let level: CheckLevel
    let count: Int

    var body: some View {
        HStack(spacing: Metrics.Spacing.xs) {
            Image(systemName: level.symbol)
                .font(.ui(Metrics.Size.small, .semibold))
                .foregroundStyle(level.tone.color)
                .accessibilityHidden(true)
            SectionHeader(level.title)
            Text("\(count)")
                .font(.ui(Metrics.Size.small, .medium))
                .foregroundStyle(Theme.tertiaryText.color)
                .monospacedDigit()
        }
        .padding(.leading, Metrics.Spacing.xs)
        .accessibilityElement(children: .combine)
    }
}

private struct HealthSummary: View {
    @Environment(ProjStore.self) private var store

    var body: some View {
        if store.doctor.isLoading {
            running
        } else if let checks = store.doctor.value {
            summary(of: checks)
        }
    }

    private var running: some View {
        Panel {
            VStack(alignment: .leading, spacing: Metrics.Spacing.m) {
                HStack(spacing: Metrics.Spacing.l) {
                    glyph(symbol: "stethoscope", tone: .accent)
                        .symbolEffect(.pulse, isActive: true)
                    VStack(alignment: .leading, spacing: Metrics.Spacing.xxs) {
                        Text("Running checks")
                            .font(.ui(Metrics.Size.title, .semibold))
                            .foregroundStyle(Theme.text.color)
                        Text("Asking proj doctor about this Mac.")
                            .font(.ui(Metrics.Size.caption))
                            .foregroundStyle(Theme.secondaryText.color)
                    }
                    Spacer(minLength: 0)
                }
                ProgressView()
                    .progressViewStyle(.linear)
                    .tint(Theme.accent.color)
            }
        }
        .accessibilityElement(children: .combine)
        .accessibilityLabel("Running checks")
    }

    private func summary(of checks: [DoctorCheck]) -> some View {
        let counts = Dictionary(grouping: checks, by: \.level).mapValues(\.count)
        let failing = counts[.fail] ?? 0
        let attention = store.attentionCount
        let tone: Tone = failing > 0 ? .failure : (attention > 0 ? .warning : .success)
        let symbol = failing > 0 ? CheckLevel.fail.symbol : (attention > 0 ? CheckLevel.warn.symbol : CheckLevel.pass.symbol)
        let title = failing > 0 ? "Needs fixing" : (attention > 0 ? "Needs attention" : "All clear")
        return Panel {
            VStack(alignment: .leading, spacing: Metrics.Spacing.m) {
                HStack(spacing: Metrics.Spacing.l) {
                    glyph(symbol: symbol, tone: tone)
                        .contentTransition(.symbolEffect(.replace))
                    VStack(alignment: .leading, spacing: Metrics.Spacing.xxs) {
                        Text(title)
                            .font(.ui(Metrics.Size.title, .semibold))
                            .foregroundStyle(Theme.text.color)
                        if let loadedAt = store.doctor.loadedAt {
                            Text("Last run \(loadedAt, format: .relative(presentation: .named))")
                                .font(.ui(Metrics.Size.caption))
                                .foregroundStyle(Theme.secondaryText.color)
                        }
                    }
                    Spacer(minLength: 0)
                }
                HStack(spacing: Metrics.Spacing.s) {
                    ForEach(CheckLevel.allCases, id: \.self) { level in
                        if let count = counts[level] {
                            StatusPill(text: "\(count) \(level.word)", tone: level.tone, symbol: level.symbol)
                        }
                    }
                }
            }
        }
        .animation(Metrics.motion, value: tone)
        .accessibilityElement(children: .combine)
    }

    private func glyph(symbol: String, tone: Tone) -> some View {
        Image(systemName: symbol)
            .font(.ui(Metrics.Health.glyphSize, .medium))
            .foregroundStyle(tone.color)
            .frame(width: Metrics.Health.glyphPlate, height: Metrics.Health.glyphPlate)
            .background(tone.fill, in: Circle())
            .accessibilityHidden(true)
    }
}

private struct CheckRow: View {
    let check: DoctorCheck
    let index: Int

    @Environment(ProjStore.self) private var store
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var shown = false

    var body: some View {
        HStack(alignment: .top, spacing: Metrics.Spacing.m) {
            Image(systemName: check.level.symbol)
                .foregroundStyle(check.level.tone.color)
                .frame(width: Metrics.Sidebar.rowIconWidth)
                .padding(.top, Metrics.Spacing.xxs)
                .accessibilityHidden(true)
            VStack(alignment: .leading, spacing: Metrics.Spacing.xs) {
                Text(check.check)
                    .font(.ui(Metrics.Size.body, .medium))
                    .foregroundStyle(Theme.text.color)
                Text(check.detail)
                    .font(.ui(Metrics.Size.caption))
                    .foregroundStyle(Theme.secondaryText.color)
                    .fixedSize(horizontal: false, vertical: true)
                    .textSelection(.enabled)
                if check.fix != nil || check.command != nil {
                    fixBox(check.fix)
                }
                if check.command != nil, let state = store.fixRuns[check.id], state != .running {
                    FixResult(state: state)
                }
            }
        }
        .padding(.horizontal, Metrics.Spacing.l)
        .padding(.vertical, Metrics.Spacing.m)
        .frame(maxWidth: .infinity, alignment: .leading)
        .opacity(shown ? 1 : 0)
        .offset(y: shown ? 0 : Metrics.Health.revealOffset)
        .onAppear(perform: reveal)
        .accessibilityElement(children: .contain)
    }

    private var isRunning: Bool { store.fixRuns[check.id] == .running }

    private func fixBox(_ fix: String?) -> some View {
        VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
            HStack(alignment: .center, spacing: Metrics.Spacing.s) {
                if let fix {
                    Text(fix)
                        .font(.mono(Metrics.Size.caption))
                        .foregroundStyle(Theme.text.color)
                        .fixedSize(horizontal: false, vertical: true)
                        .textSelection(.enabled)
                }
                Spacer(minLength: Metrics.Spacing.s)
                if check.command != nil {
                    runButton
                }
            }
            if let action = check.action {
                Button {
                    store.perform(action)
                } label: {
                    Label(action.title, systemImage: action.symbol)
                }
                .buttonStyle(.proj(.primary))
            }
        }
        .padding(Metrics.Spacing.s)
        .background(Theme.chipFill.color, in: RoundedRectangle(cornerRadius: Metrics.Radius.control, style: .continuous))
    }

    private var runButton: some View {
        Button {
            Task { await store.runFix(check) }
        } label: {
            HStack(spacing: Metrics.Spacing.xs) {
                if isRunning {
                    ProgressView()
                        .controlSize(.small)
                } else {
                    Image(systemName: "play.fill")
                        .accessibilityHidden(true)
                }
                Text(isRunning ? "Running" : "Run")
            }
        }
        .buttonStyle(.proj(check.level == .info ? .secondary : .primary))
        .disabled(isRunning)
        .accessibilityLabel(isRunning ? "Running fix for \(check.check)" : "Run fix for \(check.check)")
    }

    private func reveal() {
        guard !shown else { return }
        if reduceMotion {
            shown = true
        } else {
            withAnimation(Metrics.motion.delay(Double(index) * Metrics.Health.stagger)) { shown = true }
        }
    }
}

private struct FixResult: View {
    let state: FixRun

    @State private var expanded = false

    var body: some View {
        switch state {
        case .running:
            EmptyView()
        case .succeeded:
            Label("Succeeded", systemImage: "checkmark.circle.fill")
                .font(.ui(Metrics.Size.caption, .medium))
                .foregroundStyle(Tone.success.color)
        case .failed(let summary, let output):
            VStack(alignment: .leading, spacing: Metrics.Spacing.xs) {
                Button {
                    withAnimation(Metrics.motion) { expanded.toggle() }
                } label: {
                    HStack(spacing: Metrics.Spacing.xs) {
                        Image(systemName: "xmark.circle.fill")
                            .accessibilityHidden(true)
                        Text("Failed: \(summary)")
                            .lineLimit(expanded ? nil : 1)
                            .multilineTextAlignment(.leading)
                        Image(systemName: "chevron.right")
                            .font(.ui(Metrics.Size.small, .semibold))
                            .rotationEffect(.degrees(expanded ? 90 : 0))
                            .accessibilityHidden(true)
                    }
                    .font(.ui(Metrics.Size.caption, .medium))
                    .foregroundStyle(Tone.failure.color)
                }
                .buttonStyle(.plain)
                .accessibilityValue(expanded ? "Expanded" : "Collapsed")
                .accessibilityHint("Shows the command output")
                if expanded {
                    Text(output)
                        .font(.mono(Metrics.Size.caption))
                        .foregroundStyle(Theme.secondaryText.color)
                        .fixedSize(horizontal: false, vertical: true)
                        .textSelection(.enabled)
                }
            }
        }
    }
}

private struct CliCard: View {
    let info: CliInfo

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
            SectionHeader("Command line tool")
            SettingsGroup {
                DetailRow(label: "Location", value: Format.shortPath(info.binary.path), monospaced: true)
                DetailRow(label: "Version", value: info.version ?? "Unknown")
            }
        }
    }
}
