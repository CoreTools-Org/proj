import SwiftUI

enum Metrics {
    enum Window {
        static let defaultWidth: CGFloat = 1080
        static let defaultHeight: CGFloat = 720
        static let minWidth: CGFloat = 780
        static let minHeight: CGFloat = 500
    }

    enum Launch {
        static let markSize: CGFloat = 96
        static let travelFraction: CGFloat = 0.3
        static let minimum: Duration = .milliseconds(900)
        static let cap: Duration = .seconds(6)
        static let textDelay = 0.18
    }

    enum Skeleton {
        static let barHeight: CGFloat = 10
        static let titleWidth: CGFloat = 140
        static let detailWidth: CGFloat = 240
        static let icon: CGFloat = 20
    }

    enum Health {
        static let glyphPlate: CGFloat = 64
        static let glyphSize: CGFloat = 30
        static let stagger = 0.05
        static let revealOffset: CGFloat = 6
    }

    enum Sidebar {
        static let defaultWidth: CGFloat = 240
        static let minWidth: CGFloat = 180
        static let maxWidth: CGFloat = 560
        static let resizeHandleWidth: CGFloat = 4
        static let resizeHitSlop: CGFloat = 8
        static let topRowHeight: CGFloat = 36
        static let rowHeight: CGFloat = 32
        static let rowCornerRadius: CGFloat = 8
        static let horizontalPadding: CGFloat = 10
        static let rowContentSpacing: CGFloat = 10
        static let rowIconWidth: CGFloat = 20
        static let rowSpacing: CGFloat = 2
        static let headerHeight: CGFloat = 40
        static let markSize: CGFloat = 20
        static let badgeMinWidth: CGFloat = 18
        static let footerSpacing: CGFloat = 4

        static func clamped(_ width: CGFloat) -> CGFloat {
            min(max(width, minWidth), maxWidth)
        }
    }

    enum Card {
        static let cornerRadius: CGFloat = 10
        static let inset: CGFloat = 9
        static let borderWidth: CGFloat = 1
        static var leadingSeam: CGFloat { inset - Sidebar.resizeHandleWidth }
    }

    enum Screen {
        static let headerHeight: CGFloat = 52
        static let contentMaxWidth: CGFloat = 860
        static let padding: CGFloat = 20
        static let sectionSpacing: CGFloat = 20
        static let trafficLightClearance: CGFloat = 76
    }

    enum Opacity {
        static let hover = 0.06
        static let selected = 0.10
        static let border = 0.10
        static let divider = 0.12
        static let subtleDivider = 0.07
        static let chipFill = 0.05
        static let chipFillDark = 0.08
        static let toneFill = 0.14
        static let disabled = 0.45
        static let secondaryLight = 0.5
        static let secondaryDark = 0.45
        static let tertiaryLight = 0.32
        static let tertiaryDark = 0.30
        static let scrim = 0.28
        static let pressedAccent = 0.8
        static let hoverAccent = 0.92
        static let skeletonDimmed = 0.5
        static let refreshing = 0.55
    }

    enum Size {
        static let row: CGFloat = 13
        static let section: CGFloat = 11
        static let caption: CGFloat = 11.5
        static let small: CGFloat = 11
        static let body: CGFloat = 13
        static let title: CGFloat = 17
        static let display: CGFloat = 22
        static let code: CGFloat = 26
        static let icon: CGFloat = 14
        static let emptyIcon: CGFloat = 40
        static let minimumScale: CGFloat = 0.7
    }

    enum Spacing {
        static let xxs: CGFloat = 2
        static let xs: CGFloat = 4
        static let s: CGFloat = 8
        static let m: CGFloat = 12
        static let l: CGFloat = 16
        static let xl: CGFloat = 24
    }

    enum Radius {
        static let control: CGFloat = 8
        static let group: CGFloat = 12
        static let tile: CGFloat = 10
    }

    enum Control {
        static let height: CGFloat = 28
        static let compactHeight: CGFloat = 24
        static let iconButton: CGFloat = 26
        static let horizontalPadding: CGFloat = 12
        static let segmentHeight: CGFloat = 26
        static let progressHeight: CGFloat = 6
        static let pillHorizontal: CGFloat = 8
        static let pillVertical: CGFloat = 3
        static let dot: CGFloat = 7
        static let formRowMinHeight: CGFloat = 52
        static let fieldWidth: CGFloat = 220
        static let sparklineHeight: CGFloat = 28
        static let sparklineWidth: CGFloat = 96
        static let sparklineLine: CGFloat = 1.5
    }

    enum Mark {
        static let squareFraction: CGFloat = 0.62
        static let cornerFraction: CGFloat = 0.22
        static let strokeFraction: CGFloat = 0.09
    }

    enum Toast {
        static let bottomPadding: CGFloat = 20
        static let maxWidth: CGFloat = 420
        static let lifetime: Duration = .seconds(4)
        static let copiedLifetime: Duration = .seconds(1.5)
    }

    enum MenuBar {
        static let width: CGFloat = 320
        static let glyphSize: CGFloat = 16
        static let glyphScale: CGFloat = 2
        static let badgeFraction: CGFloat = 0.34
        static let maxSessions = 5
    }

    enum Polling {
        static let foreground: Duration = .seconds(1)
        static let background: Duration = .seconds(5)
        static let module: Duration = .seconds(2)
        static let remoteForeground: Duration = .seconds(3)
        static let remoteBackground: Duration = .seconds(15)
        static let staleAfter: TimeInterval = 60
        static let historyLength = 40
    }

    enum Sheet {
        static let width: CGFloat = 480
    }

    enum Policy {
        static let auditTail = 20
    }

    enum Remote {
        static let logWidth: CGFloat = 760
        static let logHeight: CGFloat = 520
        static let approvalWidth: CGFloat = 520
        static let nodeColumns: CGFloat = 220
        static let gaugeWidth: CGFloat = 72
        static let dropStroke: CGFloat = 2
        static let dropDash: CGFloat = 6
    }

    enum Updates {
        static let interval: TimeInterval = 24 * 60 * 60
        static let settle: Duration = .milliseconds(200)
        static let relaunchWait = 300
        static let maxProgressLines = 200
        static let logHeight: CGFloat = 160
    }

    static let motion = Animation.spring(response: 0.35, dampingFraction: 0.82)
    static let hide = Animation.easeOut(duration: 0.16)
    static let pulse = Animation.easeInOut(duration: 0.9).repeatForever(autoreverses: true)
}
