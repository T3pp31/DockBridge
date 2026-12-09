import Foundation

/// Injectable asynchronous clock abstraction so polling loops and prompt
/// timeouts remain deterministic and testable without calling `Task.sleep`
/// directly in feature code.
protocol AppClock: Sendable {
    func sleep(for duration: Duration) async throws
}

/// Production clock backed by `Task.sleep(for:)`.
struct SystemAppClock: AppClock {
    func sleep(for duration: Duration) async throws {
        try await Task.sleep(for: duration)
    }
}
