import SwiftUI

struct ProjButtonStyle: ButtonStyle {
    enum Kind {
        case primary
        case secondary
        case ghost
        case destructive
        case icon
    }

    var kind: Kind = .secondary

    @Environment(\.isEnabled) private var isEnabled
    @State private var isHovering = false

    func makeBody(configuration: Configuration) -> some View {
        configuration.label
            .font(.ui(Metrics.Size.body, .medium))
            .foregroundStyle(foreground)
            .padding(.horizontal, kind == .icon ? 0 : Metrics.Control.horizontalPadding)
            .frame(
                minWidth: kind == .icon ? Metrics.Control.iconButton : nil,
                minHeight: kind == .icon ? Metrics.Control.iconButton : Metrics.Control.height
            )
            .background(background(pressed: configuration.isPressed), in: shape)
            .overlay { stroke }
            .contentShape(shape)
            .opacity(isEnabled ? 1 : Metrics.Opacity.disabled)
            .onHover { isHovering = $0 }
    }

    private var shape: RoundedRectangle {
        RoundedRectangle(cornerRadius: Metrics.Radius.control, style: .continuous)
    }

    private var foreground: Color {
        switch kind {
        case .primary: Theme.onAccent.color
        case .destructive: Theme.failure.color
        case .secondary, .ghost, .icon: Theme.text.color
        }
    }

    private func background(pressed: Bool) -> Color {
        switch kind {
        case .primary:
            Theme.accent.color.opacity(pressed ? Metrics.Opacity.pressedAccent : (isHovering ? Metrics.Opacity.hoverAccent : 1))
        case .secondary:
            pressed || isHovering ? Theme.selected.color : Theme.chipFill.color
        case .ghost, .icon, .destructive:
            pressed ? Theme.selected.color : (isHovering ? Theme.hover.color : .clear)
        }
    }

    @ViewBuilder
    private var stroke: some View {
        if kind == .secondary {
            shape.strokeBorder(Theme.chipStroke.color, lineWidth: Metrics.Card.borderWidth)
        }
    }
}

extension ButtonStyle where Self == ProjButtonStyle {
    static func proj(_ kind: ProjButtonStyle.Kind = .secondary) -> ProjButtonStyle {
        ProjButtonStyle(kind: kind)
    }
}
