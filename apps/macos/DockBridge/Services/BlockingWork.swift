import Foundation

/// Boundary for local synchronous work that must not block the caller's executor.
enum BlockingWork {
    static func run<T: Sendable>(
        priority: TaskPriority? = .userInitiated,
        operation: @escaping @Sendable () -> T
    ) async -> T {
        await Task.detached(priority: priority) {
            operation()
        }.value
    }

    static func run<T: Sendable>(
        priority: TaskPriority? = .userInitiated,
        operation: @escaping @Sendable () throws -> T
    ) async throws -> T {
        try await Task.detached(priority: priority) {
            try operation()
        }.value
    }
}
