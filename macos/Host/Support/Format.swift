import Foundation

enum Format {
    static func bytes(_ value: UInt64) -> String {
        ByteCountFormatter.string(fromByteCount: Int64(clamping: value), countStyle: .file)
    }

    static func rate(_ bytesPerSecond: Double) -> String {
        guard bytesPerSecond.isFinite, bytesPerSecond > 0 else { return "0 KB/s" }
        return "\(bytes(UInt64(bytesPerSecond)))/s"
    }

    static func count(_ value: UInt64) -> String {
        value.formatted(.number)
    }

    static func latency(microseconds: UInt64) -> String {
        if microseconds < 1_000 { return "\(microseconds) us" }
        let milliseconds = Double(microseconds) / 1_000
        return milliseconds < 100 ? String(format: "%.1f ms", milliseconds) : String(format: "%.0f ms", milliseconds)
    }

    static func fraction(done: UInt64, total: UInt64) -> Double {
        guard total > 0 else { return 0 }
        return min(Double(done) / Double(total), 1)
    }

    static func percent(_ fraction: Double) -> String {
        fraction.formatted(.percent.precision(.fractionLength(0)))
    }

    static func date(iso text: String) -> Date? {
        let plain = ISO8601DateFormatter()
        if let date = plain.date(from: text) { return date }
        let fractional = ISO8601DateFormatter()
        fractional.formatOptions = [.withInternetDateTime, .withFractionalSeconds]
        return fractional.date(from: text)
    }

    static func relative(_ date: Date, now: Date = .now) -> String {
        let formatter = RelativeDateTimeFormatter()
        formatter.unitsStyle = .abbreviated
        return formatter.localizedString(for: date, relativeTo: now)
    }

    static func clock(unix: UInt64) -> String {
        Date(timeIntervalSince1970: TimeInterval(unix)).formatted(date: .omitted, time: .standard)
    }

    static func duration(milliseconds: UInt64) -> String {
        let seconds = milliseconds / 1_000
        if seconds < 1 { return "\(milliseconds) ms" }
        if seconds < 60 { return String(format: "%.1f s", Double(milliseconds) / 1_000) }
        if seconds < 3_600 { return "\(seconds / 60) min \(seconds % 60) s" }
        return "\(seconds / 3_600) h \(seconds % 3_600 / 60) min"
    }

    // how long ago a beacon was heard, as the CLI words it
    static func ago(milliseconds: UInt64?) -> String {
        guard let milliseconds else { return "never" }
        if milliseconds < 1_000 { return "just now" }
        if milliseconds < 120_000 { return "\(milliseconds / 1_000) s ago" }
        return "\(milliseconds / 60_000) min ago"
    }

    static func shortPath(_ path: String) -> String {
        (path as NSString).abbreviatingWithTildeInPath
    }
}
