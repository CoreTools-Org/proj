import Foundation

struct ThroughputSample: Equatable, Sendable {
    var up: Double = 0
    var down: Double = 0
    var upHistory: [Double] = []
    var downHistory: [Double] = []
}

// turns the cumulative byte counters of successive polls into rates and a short history
struct ThroughputTracker {
    private struct Mark {
        let date: Date
        let tx: UInt64
        let rx: UInt64
    }

    private var marks: [Int: Mark] = [:]
    private(set) var samples: [Int: ThroughputSample] = [:]

    mutating func record(_ reports: [SessionReport], at date: Date = .now) {
        var nextMarks: [Int: Mark] = [:]
        var nextSamples: [Int: ThroughputSample] = [:]
        for report in reports {
            let pid = report.session.pid
            let mark = Mark(date: date, tx: report.stats.tx, rx: report.stats.rx)
            nextMarks[pid] = mark
            var sample = samples[pid] ?? ThroughputSample()
            if let previous = marks[pid] {
                let elapsed = date.timeIntervalSince(previous.date)
                if elapsed > 0 {
                    sample.up = Double(mark.tx >= previous.tx ? mark.tx - previous.tx : 0) / elapsed
                    sample.down = Double(mark.rx >= previous.rx ? mark.rx - previous.rx : 0) / elapsed
                }
            }
            sample.upHistory = Self.appending(sample.up, to: sample.upHistory)
            sample.downHistory = Self.appending(sample.down, to: sample.downHistory)
            nextSamples[pid] = sample
        }
        marks = nextMarks
        samples = nextSamples
    }

    private static func appending(_ value: Double, to history: [Double]) -> [Double] {
        var updated = history
        updated.append(value)
        if updated.count > Metrics.Polling.historyLength {
            updated.removeFirst(updated.count - Metrics.Polling.historyLength)
        }
        return updated
    }
}
