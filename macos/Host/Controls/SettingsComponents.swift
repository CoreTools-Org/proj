import SwiftUI

struct SectionHeader: View {
    let title: String

    init(_ title: String) {
        self.title = title
    }

    var body: some View {
        Text(title)
            .font(.ui(Metrics.Size.section, .semibold))
            .foregroundStyle(Theme.secondaryText.color)
            .padding(.leading, Metrics.Spacing.xs)
            .accessibilityAddTraits(.isHeader)
    }
}

struct SettingsSection<Content: View>: View {
    let title: String
    let content: Content

    init(_ title: String, @ViewBuilder content: () -> Content) {
        self.title = title
        self.content = content()
    }

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Spacing.s) {
            SectionHeader(title)
            SettingsGroup { content }
        }
    }
}

struct SettingsGroup<Content: View>: View {
    let content: Content

    init(@ViewBuilder content: () -> Content) {
        self.content = content()
    }

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: Metrics.Radius.group, style: .continuous)
        VStack(spacing: 0) {
            Group(subviews: content) { subviews in
                ForEach(Array(subviews.enumerated()), id: \.offset) { index, subview in
                    if index > 0 {
                        Rectangle()
                            .fill(Theme.subtleDivider.color)
                            .frame(height: Metrics.Card.borderWidth)
                    }
                    subview
                }
            }
        }
        .frame(maxWidth: .infinity)
        .background(Theme.chipFill.color, in: shape)
        .overlay(shape.strokeBorder(Theme.chipStroke.color, lineWidth: Metrics.Card.borderWidth))
    }
}

struct SettingsFormRow<Control: View>: View {
    let title: String
    let detail: String?
    let control: Control

    init(_ title: String, detail: String? = nil, @ViewBuilder control: () -> Control) {
        self.title = title
        self.detail = detail
        self.control = control()
    }

    var body: some View {
        HStack(spacing: Metrics.Spacing.l) {
            VStack(alignment: .leading, spacing: Metrics.Spacing.xxs) {
                Text(title)
                    .font(.ui(Metrics.Size.body, .medium))
                    .foregroundStyle(Theme.text.color)
                if let detail {
                    Text(detail)
                        .font(.ui(Metrics.Size.small))
                        .foregroundStyle(Theme.secondaryText.color)
                        .fixedSize(horizontal: false, vertical: true)
                }
            }
            Spacer(minLength: Metrics.Spacing.l)
            control
        }
        .padding(.horizontal, Metrics.Spacing.l)
        .padding(.vertical, Metrics.Spacing.m)
        .frame(minHeight: Metrics.Control.formRowMinHeight)
    }
}

struct ToggleRow: View {
    let title: String
    var detail: String?
    @Binding var isOn: Bool

    var body: some View {
        SettingsFormRow(title, detail: detail) {
            Toggle(title, isOn: $isOn)
                .labelsHidden()
                .toggleStyle(.switch)
                .controlSize(.small)
        }
    }
}

struct DetailRow: View {
    let label: String
    let value: String
    var monospaced = false

    var body: some View {
        HStack(alignment: .firstTextBaseline, spacing: Metrics.Spacing.m) {
            Text(label)
                .font(.ui(Metrics.Size.caption))
                .foregroundStyle(Theme.secondaryText.color)
            Spacer(minLength: Metrics.Spacing.m)
            Text(value)
                .font(monospaced ? .mono(Metrics.Size.caption) : .ui(Metrics.Size.caption))
                .foregroundStyle(Theme.text.color)
                .multilineTextAlignment(.trailing)
                .lineLimit(2)
                .truncationMode(.middle)
                .textSelection(.enabled)
        }
        .padding(.horizontal, Metrics.Spacing.l)
        .padding(.vertical, Metrics.Spacing.s)
        .accessibilityElement(children: .combine)
    }
}

#Preview {
    VStack(spacing: Metrics.Spacing.l) {
        SettingsSection("Mount") {
            ToggleRow(title: "Allow other users", detail: "Let other users access the mount", isOn: .constant(true))
            DetailRow(label: "Backend", value: "fskit")
        }
    }
    .padding()
    .frame(width: 480)
    .background(Theme.card.color)
}
