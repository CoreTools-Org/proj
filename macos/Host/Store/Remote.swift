import Foundation

// the state of one CLI-backed resource, so every screen can show loading, error and empty states
struct Remote<Value> {
    var value: Value?
    var error: String?
    var isLoading = false
    var loadedAt: Date?

    mutating func begin() {
        isLoading = true
    }

    mutating func succeed(_ newValue: Value) {
        value = newValue
        error = nil
        isLoading = false
        loadedAt = .now
    }

    mutating func fail(_ message: String) {
        error = message
        isLoading = false
    }

    mutating func reset() {
        self = Remote()
    }

    func isStale(after interval: TimeInterval, now: Date = .now) -> Bool {
        guard let loadedAt else { return true }
        return now.timeIntervalSince(loadedAt) > interval
    }
}

extension Remote: Equatable where Value: Equatable {}

// `Result(catching:)` for async work, so independent CLI calls can run side by side with `async let`
func attempt<Value: Sendable>(_ work: @Sendable () async throws -> Value) async -> Result<Value, Error> {
    do {
        return .success(try await work())
    } catch {
        return .failure(error)
    }
}
