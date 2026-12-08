import SwiftUI

private func markSquare(in rect: CGRect, origin: CGPoint, inset: CGFloat) -> Path {
    let side = min(rect.width, rect.height) * Metrics.Mark.squareFraction
    let square = CGRect(x: rect.minX + origin.x, y: rect.minY + origin.y, width: side, height: side)
        .insetBy(dx: inset, dy: inset)
    return RoundedRectangle(cornerRadius: side * Metrics.Mark.cornerFraction, style: .continuous).path(in: square)
}

// the filled square sits top-left
struct ProjMarkFilled: Shape {
    func path(in rect: CGRect) -> Path {
        markSquare(in: rect, origin: .zero, inset: 0)
    }
}

// the outlined square is offset down-right; `strokeInset` keeps the line inside the mark's bounds
struct ProjMarkOutline: Shape {
    var strokeInset: CGFloat = 0

    func path(in rect: CGRect) -> Path {
        let offset = min(rect.width, rect.height) * (1 - Metrics.Mark.squareFraction)
        return markSquare(in: rect, origin: CGPoint(x: offset, y: offset), inset: strokeInset)
    }
}

struct ProjMark: View {
    var fill: Color = Theme.accent.color
    var line: Color = Theme.text.color

    var body: some View {
        GeometryReader { proxy in
            let side = min(proxy.size.width, proxy.size.height)
            let width = side * Metrics.Mark.squareFraction * Metrics.Mark.strokeFraction * 2
            ZStack {
                ProjMarkFilled().fill(fill)
                ProjMarkOutline(strokeInset: width / 2).stroke(line, lineWidth: width)
            }
            .frame(width: proxy.size.width, height: proxy.size.height)
        }
        .aspectRatio(1, contentMode: .fit)
        .accessibilityHidden(true)
    }
}

#Preview {
    ProjMark()
        .frame(width: 96, height: 96)
        .padding()
        .background(Theme.card.color)
}
