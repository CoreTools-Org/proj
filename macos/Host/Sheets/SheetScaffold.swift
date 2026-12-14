import SwiftUI

struct SheetScaffold<Content: View>: View {
    let title: String
    let confirmTitle: String
    let cancelTitle: String
    let canConfirm: Bool
    let confirm: () -> Void
    let content: Content

    @Environment(\.dismiss) private var dismiss

    init(
        title: String,
        confirmTitle: String,
        cancelTitle: String = "Cancel",
        canConfirm: Bool,
        confirm: @escaping () -> Void,
        @ViewBuilder content: () -> Content
    ) {
        self.title = title
        self.confirmTitle = confirmTitle
        self.cancelTitle = cancelTitle
        self.canConfirm = canConfirm
        self.confirm = confirm
        self.content = content()
    }

    var body: some View {
        VStack(alignment: .leading, spacing: Metrics.Spacing.l) {
            Text(title)
                .font(.ui(Metrics.Size.title, .semibold))
                .foregroundStyle(Theme.text.color)
                .accessibilityAddTraits(.isHeader)
            content
            HStack(spacing: Metrics.Spacing.s) {
                Spacer(minLength: 0)
                Button(cancelTitle) { dismiss() }
                    .buttonStyle(.proj())
                    .keyboardShortcut(.cancelAction)
                Button(confirmTitle, action: confirm)
                    .buttonStyle(.proj(.primary))
                    .keyboardShortcut(.defaultAction)
                    .disabled(!canConfirm)
            }
        }
        .padding(Metrics.Spacing.xl)
        .frame(width: Metrics.Sheet.width)
        .background(Theme.card.color)
    }
}
