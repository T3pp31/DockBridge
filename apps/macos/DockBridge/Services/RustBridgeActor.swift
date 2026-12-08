import Foundation

/// Boundary for synchronous Rust FFI calls that must not block the caller's executor.
///
/// Direct `Task.detached` use for synchronous UniFFI offload belongs inside
/// this actor. Async UniFFI exports must be awaited directly instead of
/// passing through this actor (issue #286). It does not serialize operations:
/// each call awaits a detached task, so concurrent calls may still run in
/// parallel.
actor RustBridgeActor {
    func runBlocking<T: Sendable>(
        priority: TaskPriority? = .userInitiated,
        operation: @escaping @Sendable () -> T
    ) async -> T {
        await Task.detached(priority: priority) {
            operation()
        }.value
    }

    func runBlocking<T: Sendable>(
        priority: TaskPriority? = .userInitiated,
        operation: @escaping @Sendable () throws -> T
    ) async throws -> T {
        try await Task.detached(priority: priority) {
            try operation()
        }.value
    }
}
