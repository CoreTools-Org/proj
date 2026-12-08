import SwiftUI

struct PairingBanner: View {
    let pairing: PairingPrompt
    let isHost: Bool
    let owned: ManagedSession?

    var body: some View {
        let shape = RoundedRectangle(cornerRadius: Metrics.Radius.group, style: .continuous)
        VStack(alignment: .leading, spacing: Metrics.Spacing.m) {
            HStack(spacing: Metrics.Spacing.s) {
                Image(systemName: "link.badge.plus")
                    .foregroundStyle(Theme.warning.color)
                    .accessibilityHidden(true)
                Text(title)
                    .font(.ui(Metrics.Size.row, .semibold))
                    .foregroundStyle(Theme.text.color)
            }
            Text(pairing.sas)
                .font(.mono(Metrics.Size.code, .semibold))
                .foregroundStyle(Theme.text.color)
                .textSelection(.enabled)
                .accessibilityLabel("Pairing code \(pairing.sas)")
            Text("The same code must appear on the other machine before you continue.")
                .font(.ui(Metrics.Size.caption))
                .foregroundStyle(Theme.secondaryText.color)
            if let owned {
                HStack(spacing: Metrics.Spacing.s) {
                    Button(isHost ? "Accept" : "Codes match") {
                        owned.send(isHost ? "accept \(pairing.peer)" : "confirm yes")
                    }
                    .buttonStyle(.proj(.primary))
                    Button(isHost ? "Reject" : "They do not match") {
                        owned.send(isHost ? "reject \(pairing.peer)" : "confirm no")
                    }
                    .buttonStyle(.proj(.destructive))
                }
            } else {
                Text("Answer in the terminal that runs this session.")
                    .font(.ui(Metrics.Size.caption))
                    .foregroundStyle(Theme.secondaryText.color)
            }
        }
        .padding(Metrics.Spacing.m)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(Tone.warning.fill, in: shape)
        .overlay(shape.strokeBorder(Tone.warning.color.opacity(Metrics.Opacity.toneFill), lineWidth: Metrics.Card.borderWidth))
        .accessibilityElement(children: .contain)
    }

    private var title: String {
        let name = pairing.name.isEmpty ? "A machine" : pairing.name
        return isHost ? "\(name) wants to connect" : "Pair with \(name)"
    }
}
