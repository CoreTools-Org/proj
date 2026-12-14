import SwiftUI

// a job's output as it streams, with its exit when it ends
struct JobLogView: View {
    let stream: JobStream
    var height: CGFloat = Metrics.Remote.logHeight

    @State private var following = true

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
            header
            if case .failed(let message) = stream.phase {
                InlineBanner(tone: .failure, symbol: "xmark.octagon.fill", title: "The output stopped", message: message)
            }
            log
            if let exit = stream.exit {
                Label(exit.summary, systemImage: exit.succeeded ? "checkmark.circle" : "exclamationmark.circle")
                    .font(.ui(Metrics.Size.caption))
                    .foregroundStyle(exit.succeeded ? Theme.success.color : Theme.warning.color)
            }
        }
    }

    private var header: some View {
        HStack(spacing: Metrics.Spacing.s) {
            switch stream.phase {
            case .idle:
                StatusPill(text: "Starting", tone: .info)
            case .running:
                StatusPill(text: "Streaming", tone: .info)
            case .finished:
                StatusPill(text: stream.exit == nil ? "Stopped" : "Ended", tone: .neutral)
            case .failed:
                StatusPill(text: "Failed", tone: .failure)
            }
            if let reference = stream.reference {
                Text(reference)
                    .font(.mono(Metrics.Size.small))
                    .foregroundStyle(Theme.secondaryText.color)
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .textSelection(.enabled)
            }
            Spacer(minLength: Metrics.Spacing.m)
            Toggle("Follow", isOn: $following)
                .toggleStyle(.switch)
                .controlSize(.small)
            CopyButton(text: stream.text, title: "Copy Output")
        }
    }

    private var log: some View {
        let shape = RoundedRectangle(cornerRadius: Metrics.Radius.control, style: .continuous)
        return ScrollViewReader { proxy in
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 0) {
                    if stream.trimmedLines > 0 {
                        Text("\(Format.count(UInt64(stream.trimmedLines))) earlier lines were dropped from this view.")
                            .font(.ui(Metrics.Size.small))
                            .foregroundStyle(Theme.tertiaryText.color)
                            .padding(.bottom, Metrics.Spacing.xs)
                    }
                    ForEach(stream.lines) { line in
                        LogLine(line: line)
                    }
                    ForEach(stream.open) { line in
                        LogLine(line: line)
                    }
                    if stream.lines.isEmpty, stream.open.isEmpty {
                        Text(stream.isRunning ? "No output yet." : "No output.")
                            .font(.ui(Metrics.Size.caption))
                            .foregroundStyle(Theme.secondaryText.color)
                    }
                    Color.clear.frame(height: 1).id(Self.endID)
                }
                .padding(Metrics.Spacing.s)
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            .onChange(of: stream.lines.last?.id) { scrollToEnd(proxy) }
            .onChange(of: stream.open) { scrollToEnd(proxy) }
        }
        .frame(height: height)
        .background(Theme.chipFill.color, in: shape)
        .overlay(shape.strokeBorder(Theme.chipStroke.color, lineWidth: Metrics.Card.borderWidth))
    }

    private static let endID = "end"

    private func scrollToEnd(_ proxy: ScrollViewProxy) {
        guard following else { return }
        proxy.scrollTo(Self.endID, anchor: .bottom)
    }
}

private struct LogLine: View {
    let line: JobStream.Line

    var body: some View {
        Text(verbatim: line.text.isEmpty ? " " : line.text)
            .font(line.kind == .notice ? .ui(Metrics.Size.small) : .mono(Metrics.Size.caption))
            .foregroundStyle(color)
            .textSelection(.enabled)
            .frame(maxWidth: .infinity, alignment: .leading)
    }

    private var color: Color {
        switch line.kind {
        case .output: Theme.text.color
        case .error: Theme.failure.color
        case .notice: Theme.warning.color
        }
    }
}
