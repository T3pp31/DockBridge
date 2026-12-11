import XCTest
@testable import DockBridge

@MainActor
final class TransferQueueNotificationTests: XCTestCase {
    func testInitialSnapshotDoesNotProduceNotifications() {
        let queue = TransferQueueViewModel(bridge: FakeBridge())
        let completed = makeTask(id: 1, status: .completed)

        let finished = queue.finishedTransitions(from: nil, to: [completed])

        XCTAssertTrue(finished.isEmpty)
    }

    func testCompletedAndFailedActiveTasksProduceNotifications() {
        let queue = TransferQueueViewModel(bridge: FakeBridge())
        let previous = [
            makeTask(id: 1, status: .inProgress),
            makeTask(id: 2, status: .pending),
            makeTask(id: 3, status: .inProgress),
        ]
        let current = [
            makeTask(id: 1, status: .completed),
            makeTask(id: 2, status: .failed(message: "simulated failure")),
            makeTask(id: 3, status: .cancelled),
        ]

        let finished = queue.finishedTransitions(from: previous, to: current)

        XCTAssertEqual(finished.map { $0.id }, [UInt64(1), UInt64(2)])
    }

    func testFastCompletedTaskAppearingBetweenPollsProducesNotification() {
        let queue = TransferQueueViewModel(bridge: FakeBridge())
        let previous = [
            makeTask(id: 1, status: .completed),
            makeTask(id: 2, status: .inProgress),
        ]
        let current = [
            makeTask(id: 1, status: .completed),
            makeTask(id: 2, status: .inProgress),
            makeTask(id: 3, status: .completed),
        ]

        let finished = queue.finishedTransitions(from: previous, to: current)

        // Task 3 was created and finished between polls; it is new and
        // terminal, so it must notify exactly once.
        XCTAssertEqual(finished.map { $0.id }, [UInt64(3)])
    }

    func testTerminalTaskReappearingIsNotNotifiedTwice() {
        let queue = TransferQueueViewModel(bridge: FakeBridge())
        // A task progresses from in-progress to completed; it notifies once.
        let previous = [makeTask(id: 3, status: .inProgress)]
        let completed = [makeTask(id: 3, status: .completed)]
        let firstFinished = queue.finishedTransitions(from: previous, to: completed)
        XCTAssertEqual(firstFinished.map { $0.id }, [UInt64(3)])

        // Mark it notified like refresh() does, then simulate the task
        // disappearing and reappearing between polls.
        queue.markFinishedTasksNotified(firstFinished)
        let reappearedFromActive = [makeTask(id: 3, status: .completed)]
        let again = queue.finishedTransitions(from: previous, to: reappearedFromActive)
        XCTAssertTrue(again.isEmpty, "already-notified terminal task must not notify again")

        // A task that appeared and finished between polls also notifies once,
        // then stays silent on reappearance.
        let fastFinished = queue.finishedTransitions(from: [], to: [makeTask(id: 4, status: .completed)])
        XCTAssertEqual(fastFinished.map { $0.id }, [UInt64(4)])
        queue.markFinishedTasksNotified(fastFinished)
        let reappearedFast = queue.finishedTransitions(from: [], to: [makeTask(id: 4, status: .completed)])
        XCTAssertTrue(reappearedFast.isEmpty)
    }

    func testSessionChangeResetsNotifiedTaskIDs() {
        let queue = TransferQueueViewModel(bridge: FakeBridge())
        let previous = [makeTask(id: 1, status: .inProgress)]
        let completed = [makeTask(id: 1, status: .completed)]
        let firstFinished = queue.finishedTransitions(from: previous, to: completed)
        XCTAssertEqual(firstFinished.map { $0.id }, [UInt64(1)])
        queue.markFinishedTasksNotified(firstFinished)

        // Switching sessions must forget notified IDs so a reused ID in the
        // new session can notify again.
        queue.sessionId = 2
        let newPrevious = [makeTask(id: 1, status: .inProgress)]
        let newCompleted = [makeTask(id: 1, status: .completed)]
        let again = queue.finishedTransitions(from: newPrevious, to: newCompleted)
        XCTAssertEqual(again.map { $0.id }, [UInt64(1)], "new session must not inherit old notified IDs")
    }

    func testRetryClearsNotifiedTaskID() {
        let queue = TransferQueueViewModel(bridge: FakeBridge())
        let previous = [makeTask(id: 1, status: .inProgress)]
        let completed = [makeTask(id: 1, status: .completed)]
        let firstFinished = queue.finishedTransitions(from: previous, to: completed)
        XCTAssertEqual(firstFinished.map { $0.id }, [UInt64(1)])
        queue.markFinishedTasksNotified(firstFinished)

        // A retried task keeps its ID while returning to an active state.
        let retried = [makeTask(id: 1, status: .pending)]
        let activeFinished = queue.finishedTransitions(from: completed, to: retried)
        XCTAssertTrue(activeFinished.isEmpty)
        queue.markActiveTasksNotifiable(for: retried)

        let finishedAgain = queue.finishedTransitions(from: retried, to: completed)
        XCTAssertEqual(finishedAgain.map { $0.id }, [UInt64(1)], "retry must allow the next terminal transition to notify")
    }

    func testCancelledTaskDoesNotNotifyLater() {
        let queue = TransferQueueViewModel(bridge: FakeBridge())
        let previous = [makeTask(id: 1, status: .inProgress)]
        let cancelled = [makeTask(id: 1, status: .cancelled)]
        let finished = queue.finishedTransitions(from: previous, to: cancelled)
        XCTAssertTrue(finished.isEmpty, "cancelled transitions are not notifications")
    }

    func testRefreshMarksFinishedTasksNotifiedAndNeverPostsTwice() async throws {
        // Issue #839 F20: verify production refresh() itself marks notified IDs
        // and posts exactly one notification across repeated refreshes/reappearances.
        let suiteName = "TransferQueueNotificationTests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }
        let settings = AppSettingsService(defaults: defaults)
        var config = settings.loadConfig()
        config.notifyWhenTransfersFinish = true
        settings.saveConfig(config)

        let bridge = FakeBridge()
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        var posted: [String] = []
        let queue = TransferQueueViewModel(
            bridge: bridge,
            settings: settings,
            isAppActive: { false },
            postNotification: { identifier, _, _, _ in posted.append(identifier) }
        )

        // First poll seeds active task.
        bridge.setTransferTasks([makeTask(id: 7, status: .inProgress)])
        await queue.refresh()
        XCTAssertTrue(posted.isEmpty)

        // Second poll transitions task to completed -> posts once.
        bridge.setTransferTasks([makeTask(id: 7, status: .completed)])
        await queue.refresh()
        XCTAssertEqual(posted, ["transfer-7-completed"])

        // Disappearing and reappearing on later polls must not post again.
        bridge.setTransferTasks([])
        await queue.refresh()
        bridge.setTransferTasks([makeTask(id: 7, status: .completed)])
        await queue.refresh()
        XCTAssertEqual(posted, ["transfer-7-completed"])
    }

    func testCanRetryRequiresConnectionEndpointMatchAndTerminalFailure() {
        let endpoint = TransferEndpointRecord(host: "example.com", port: 22, username: "test")
        let bridge = FakeBridge()
        let failed = makeTask(id: 41, status: .failed(message: "boom"))
        let completed = makeTask(id: 42, status: .completed)
        let queue = TransferQueueViewModel(bridge: bridge)

        bridge.activeEndpoint = endpoint
        XCTAssertFalse(queue.canRetry(task: failed), "disconnected sessions cannot retry")

        bridge.connectionStatus = .connected(endpoint: "test@example.com:22")
        bridge.activeEndpoint = nil
        XCTAssertFalse(queue.canRetry(task: failed), "missing active endpoint cannot retry")

        bridge.activeEndpoint = endpoint
        XCTAssertTrue(queue.canRetry(task: failed))
        XCTAssertFalse(queue.canRetry(task: completed))
    }

    func testRetryDelegatesToBridgeAndRecordsRetriedTaskID() async {
        // Issue #839 F23: assert TransferQueueViewModel.retry delegates to bridge.retryTransfer.
        let bridge = FakeBridge()
        bridge.connectionStatus = .connected(endpoint: "test@example.com:22")
        bridge.activeEndpoint = TransferEndpointRecord(host: "example.com", port: 22, username: "test")
        let failed = makeTask(id: 42, status: .failed(message: "boom"))
        bridge.setTransferTasks([failed])
        let queue = TransferQueueViewModel(bridge: bridge)

        await queue.retry(task: failed)

        XCTAssertEqual(bridge.retriedTaskIDs, [42])
        XCTAssertNil(queue.errorMessage)
    }

    func testRetryRejectsTaskFromDifferentEndpointBeforeBridgeCall() async {
        let bridge = FakeBridge()
        bridge.connectionStatus = .connected(endpoint: "test@example.com:22")
        bridge.activeEndpoint = TransferEndpointRecord(host: "example.com", port: 22, username: "test")
        var failed = makeTask(id: 43, status: .failed(message: "boom"))
        failed.endpoint = TransferEndpointRecord(host: "other.example.com", port: 22, username: "test")
        let queue = TransferQueueViewModel(bridge: bridge)

        await queue.retry(task: failed)

        XCTAssertTrue(bridge.retriedTaskIDs.isEmpty)
        XCTAssertNotNil(queue.errorMessage)
    }

    private func makeTask(id: UInt64, status: TransferStatusRecord) -> TransferTaskRecord {
        TransferTaskRecord(
            id: id,
            sessionId: 1,
            direction: .upload,
            localPath: "/local/file-\(id).txt",
            remotePath: "/remote/file-\(id).txt",
            status: status,
            bytesTransferred: status == .completed ? 100 : 50,
            totalBytes: 100
        )
    }
}
