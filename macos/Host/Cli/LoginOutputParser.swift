import Foundation

// `proj login` prints "To sign in, open", the url on the next line, then "and confirm the code CODE"
struct LoginOutputParser: Equatable {
    private var expectingURL = false
    private(set) var url: URL?
    private(set) var code: String?
    private(set) var lastError: String?

    mutating func feed(_ line: String, isError: Bool) {
        if isError {
            lastError = line
            return
        }
        if line.hasPrefix("To sign in, open") {
            expectingURL = true
        }
        if let found = Self.url(in: line), expectingURL || url == nil {
            url = found
            expectingURL = false
        }
        if let range = line.range(of: "confirm the code ") {
            let value = line[range.upperBound...].trimmingCharacters(in: .whitespaces)
            if !value.isEmpty { code = value }
        }
    }

    private static func url(in line: String) -> URL? {
        line.split(separator: " ")
            .map(String.init)
            .first { $0.hasPrefix("https://") || $0.hasPrefix("http://") }
            .flatMap { URL(string: $0) }
    }
}

struct LoginSession {
    var parser = LoginOutputParser()
    var opened = false
    var cancelled = false
}
