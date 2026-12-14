import Foundation

// target output made safe to show: escape sequences, controls and invisible characters are dropped, and
// carriage returns and backspaces rewrite the line they act on; state carries over between chunks
struct TerminalLines: Sendable {
    private enum State {
        case text
        case escape
        case control
        case string
        case stringEnd
        case charset
    }

    private static let lineLimit = 8_192

    private var pendingBytes: [UInt8] = []
    private var state = State.text
    private var carriageReturn = false
    private(set) var current = ""

    // completed lines of what arrived so far; the unfinished one is in `current`
    mutating func push(_ data: Data) -> [String] {
        pendingBytes.append(contentsOf: data)
        let complete = Self.completeCount(pendingBytes)
        let text = String(decoding: pendingBytes[..<complete], as: UTF8.self)
        pendingBytes.removeFirst(complete)
        var lines: [String] = []
        for scalar in text.unicodeScalars { consume(scalar, into: &lines) }
        return lines
    }

    // the length of the leading bytes that hold only whole utf-8 sequences
    private static func completeCount(_ bytes: [UInt8]) -> Int {
        var index = bytes.count - 1
        var steps = 0
        while index >= 0, steps < 4 {
            let byte = bytes[index]
            if byte & 0xC0 == 0x80 {
                index -= 1
                steps += 1
                continue
            }
            let needed = byte >= 0xF0 ? 4 : (byte >= 0xE0 ? 3 : (byte >= 0xC0 ? 2 : 1))
            return bytes.count - index >= needed ? bytes.count : index
        }
        return bytes.count
    }

    private static func isHidden(_ value: UInt32) -> Bool {
        switch value {
        case 0..<0x20, 0x7F...0x9F, 0x200B...0x200F, 0x202A...0x202E, 0x2060...0x2069, 0xFEFF: true
        default: false
        }
    }

    private mutating func consume(_ scalar: Unicode.Scalar, into lines: inout [String]) {
        switch state {
        case .text:
            consumeText(scalar, into: &lines)
        case .escape:
            switch scalar {
            case "[": state = .control
            case "]", "P", "X", "^", "_": state = .string
            case "(", ")", "*", "+", "-", ".", "/", "#": state = .charset
            default: state = .text
            }
        case .control:
            if (0x40...0x7E).contains(scalar.value) { state = .text }
        case .string:
            if scalar.value == 0x07 {
                state = .text
            } else if scalar.value == 0x1B {
                state = .stringEnd
            }
        case .stringEnd, .charset:
            state = .text
        }
    }

    private mutating func consumeText(_ scalar: Unicode.Scalar, into lines: inout [String]) {
        switch scalar.value {
        case 0x1B:
            state = .escape
        case 0x0A:
            lines.append(current)
            current = ""
            carriageReturn = false
        case 0x0D:
            carriageReturn = true
        case 0x08:
            if !current.isEmpty { current.removeLast() }
        case 0x09:
            append(scalar, into: &lines)
        case let value where Self.isHidden(value):
            break
        default:
            append(scalar, into: &lines)
        }
    }

    private mutating func append(_ scalar: Unicode.Scalar, into lines: inout [String]) {
        if carriageReturn {
            current = ""
            carriageReturn = false
        }
        current.unicodeScalars.append(scalar)
        if current.utf8.count >= Self.lineLimit {
            lines.append(current)
            current = ""
        }
    }
}
