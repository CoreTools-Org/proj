import SwiftUI

struct SparklineShape: Shape {
    let values: [Double]
    let ceiling: Double

    func path(in rect: CGRect) -> Path {
        var path = Path()
        guard values.count > 1, ceiling > 0 else { return path }
        let step = rect.width / CGFloat(values.count - 1)
        for (index, value) in values.enumerated() {
            let x = rect.minX + step * CGFloat(index)
            let y = rect.maxY - rect.height * CGFloat(min(max(value / ceiling, 0), 1))
            if index == 0 {
                path.move(to: CGPoint(x: x, y: y))
            } else {
                path.addLine(to: CGPoint(x: x, y: y))
            }
        }
        return path
    }
}

struct Sparkline: View {
    let values: [Double]
    var tone: Tone = .accent

    var body: some View {
        let ceiling = max(values.max() ?? 0, 1)
        SparklineShape(values: values, ceiling: ceiling)
            .stroke(tone.color, style: StrokeStyle(lineWidth: Metrics.Control.sparklineLine, lineCap: .round, lineJoin: .round))
            .frame(width: Metrics.Control.sparklineWidth, height: Metrics.Control.sparklineHeight)
            .accessibilityHidden(true)
    }
}

#Preview {
    Sparkline(values: [0, 4, 2, 9, 3, 7, 1, 5])
        .padding()
        .background(Theme.card.color)
}
