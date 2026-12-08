import SwiftUI

struct SegmentedControl<Value: Hashable>: View {
    struct Option: Identifiable {
        let value: Value
        let title: String
        var id: Value { value }
    }

    @Binding var selection: Value
    let options: [Option]
    @Namespace private var highlight

    init(selection: Binding<Value>, options: [(Value, String)]) {
        _selection = selection
        self.options = options.map { Option(value: $0.0, title: $0.1) }
    }

    var body: some View {
        let track = RoundedRectangle(cornerRadius: Metrics.Radius.control, style: .continuous)
        HStack(spacing: 0) {
            ForEach(options) { option in
                let isSelected = option.value == selection
                Button {
                    withAnimation(Metrics.motion) { selection = option.value }
                } label: {
                    Text(option.title)
                        .font(.ui(Metrics.Size.row, isSelected ? .semibold : .medium))
                        .foregroundStyle(isSelected ? Theme.text.color : Theme.secondaryText.color)
                        .frame(maxWidth: .infinity)
                        .frame(height: Metrics.Control.segmentHeight)
                        .background {
                            if isSelected {
                                RoundedRectangle(cornerRadius: Metrics.Radius.control - Metrics.Spacing.xxs, style: .continuous)
                                    .fill(Theme.selected.color)
                                    .matchedGeometryEffect(id: "highlight", in: highlight)
                            }
                        }
                        .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
                .accessibilityAddTraits(isSelected ? .isSelected : [])
            }
        }
        .padding(Metrics.Spacing.xxs)
        .background(Theme.chipFill.color, in: track)
        .overlay(track.strokeBorder(Theme.chipStroke.color, lineWidth: Metrics.Card.borderWidth))
    }
}

#Preview {
    SegmentedControl(selection: .constant(1), options: [(0, "Nearby"), (1, "Address"), (2, "Cloud")])
        .padding()
        .frame(width: 360)
        .background(Theme.card.color)
}
