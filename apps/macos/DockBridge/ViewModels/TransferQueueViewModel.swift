import AppKit
import Foundation

@MainActor
final class TransferQueueViewModel: ObservableObject {
    /// Per-view active transfer counts. Dock badge is a single global state, so
    /// each window/tab reports through this coordinator instead of overwriting
    /// the badge directly.
    private static var activeTransferIDs: [UUID: Set<UInt64>] = [:]
    private let badgeOwnerID = UUID()

    @Published private(set) var tasks: [TransferTaskRecord] = []
    @Published var errorMessage: String?

    var activeTransferSummary: String? {
        let totalSpeed = transferSpeeds.values.reduce(0, +)
        return TransferProgressFormatter.activeTransferSummary(
            for: tasks,
            totalBytesPerSecond: totalSpeed > 0 ? totalSpeed : nil
        )
    }

    var hasFinishedTasks: Bool {
        tasks.contains { task in
            switch task.status {
            case .completed, .failed, .cancelled:
                return true
            case .pending, .inProgress:
                return false
            }
        }
    }

    private let bridge: any RemoteBridging
    /// Rust-side session ID whose transfer tasks this queue shows.
    ///
    /// When set, only tasks belonging to that session are surfaced (the
    /// transfer queue is global in the Rust engine, so each window/tab filters
    /// to its own session). `nil` shows all sessions (legacy behavior).
    var sessionId: UInt64? {
        didSet {
            guard sessionId != oldValue else { return }
            resetTaskSnapshot()
        }
    }
    /// Stable endpoint owned by this queue's session. Unlike `activeEndpoint`,
    /// this is queue-local scope and can survive an ephemeral Rust session-id change.
    var scopeEndpoint: TransferEndpointRecord? {
        didSet {
            guard scopeEndpoint != oldValue else { return }
            resetTaskSnapshot()
        }
    }
    private let settings: AppSettingsService
    private let clock: any AppClock
    private let nowProvider: () -> Date
    private let isAppActiveProvider: () -> Bool
    private let notificationPoster: (_ identifier: String, _ title: String, _ body: String, _ playSound: Bool) -> Void
    private var refreshTask: Task<Void, Never>?
    private var refreshGeneration: UInt64 = 0
    private var progressSamples: [UInt64: (bytes: UInt64, date: Date)] = [:]
    private var transferSpeeds: [UInt64: Double] = [:]
    /// Previous snapshot used to detect active -> completed/failed transitions.
    /// `nil` until the first fetch so already-finished tasks are not re-notified.
    private var previousTasks: [TransferTaskRecord]?
    /// Task IDs whose terminal transition has already been notified. Guards
    /// against re-notifying a task that disappears and reappears between
    /// polls (filtering, partial responses) or after a session change.
    private var notifiedTaskIDs: Set<UInt64> = []

    init(
        bridge: any RemoteBridging,
        settings: AppSettingsService = .shared,
        clock: any AppClock = SystemAppClock(),
        now: @escaping () -> Date = Date.init,
        isAppActive: @escaping () -> Bool = { NSApp.isActive },
        postNotification: @escaping (_ identifier: String, _ title: String, _ body: String, _ playSound: Bool) -> Void = {
            TransferNotificationService.post(identifier: $0, title: $1, body: $2, playSound: $3)
        }
    ) {
        self.bridge = bridge
        self.settings = settings
        self.clock = clock
        self.nowProvider = now
        self.isAppActiveProvider = isAppActive
        self.notificationPoster = postNotification
    }

    /// Returns tasks filtered to this queue's endpoint or session (or all when neither is set).
    /// Endpoint filtering survives reconnects, unlike ephemeral Rust session IDs.
    func filteredTasks(from fetched: [TransferTaskRecord]) -> [TransferTaskRecord] {
        if let scopeEndpoint {
            return fetched.filter { $0.endpoint == scopeEndpoint }
        }
        guard let sessionId else { return fetched }
        return fetched.filter { $0.sessionId == sessionId }
    }

    private func resetTaskSnapshot() {
        // INVARIANT: Never leave tasks from the previously selected scope visible while waiting for the next poll.
        tasks = []
        previousTasks = nil
        notifiedTaskIDs.removeAll()
        progressSamples.removeAll()
        transferSpeeds.removeAll()
        refreshGeneration &+= 1
        updateDockBadge(tasks: [])
    }

    func canRetry(task: TransferTaskRecord) -> Bool {
        switch task.status {
        case .failed, .cancelled:
            return bridge.isConnected && bridge.activeEndpoint == task.endpoint
        case .pending, .inProgress, .completed:
            return false
        }
    }

    func startPolling() {
        refreshTask?.cancel()
        refreshTask = Task {
            while !Task.isCancelled {
                await refresh()
                // Poll every second while a transfer is active; back off to
                // 5 seconds when idle to avoid unneeded FFI + redraws.
                let hasActive = tasks.contains { task in
                    switch task.status {
                    case .pending, .inProgress: return true
                    case .completed, .failed, .cancelled: return false
                    }
                }
                let delay: Duration = hasActive ? .seconds(1) : .seconds(5)
                try? await self.clock.sleep(for: delay)
            }
        }
    }

    func stopPolling() {
        refreshTask?.cancel()
        refreshTask = nil
    }

    func refresh() async {
        // Do NOT clear tasks on disconnect: the user must be able to inspect
        // and retry failed transfers after reconnecting. Progress speeds are
        // stale once disconnected and are reset.
        guard bridge.isConnected else {
            progressSamples.removeAll()
            transferSpeeds.removeAll()
            updateDockBadge(tasks: [])
            return
        }
        refreshGeneration &+= 1
        let generation = refreshGeneration

        do {
            let fetched = try await bridge.fetchTransferTasks()
            // A stale refresh must not wipe state that a newer refresh already
            // applied (issue #781).
            guard generation == refreshGeneration else { return }
            guard bridge.isConnected else {
                progressSamples.removeAll()
                transferSpeeds.removeAll()
                updateDockBadge(tasks: [])
                return
            }
            let sessionTasks = filteredTasks(from: fetched)
            updateProgressSamples(for: sessionTasks)
            markActiveTasksNotifiable(for: sessionTasks)
            let finished = finishedTransitions(from: previousTasks, to: sessionTasks)
            // Remember terminal tasks so a later reappearance is not treated
            // as a brand-new fast transfer.
            markFinishedTasksNotified(finished)
            // Advance the snapshot before posting notifications. Together
            // with the generation check, this prevents overlapping refreshes
            // from reporting the same transition or applying stale results.
            previousTasks = sessionTasks
            if sessionTasks != tasks {
                tasks = sessionTasks
            }
            notifyFinishedTransitions(finished)
            updateDockBadge(tasks: sessionTasks)
            if errorMessage != nil {
                errorMessage = nil
            }
        } catch {
            guard generation == refreshGeneration else { return }
            let message = error.dockBridgeUserMessage
            if errorMessage != message {
                errorMessage = message
            }
        }
    }

    private func removeFinishedTasksFromSnapshot() {
        func isFinished(_ task: TransferTaskRecord) -> Bool {
            switch task.status {
            case .completed, .failed, .cancelled:
                return true
            case .pending, .inProgress:
                return false
            }
        }

        let remainingTasks = tasks.filter { !isFinished($0) }
        if remainingTasks != tasks {
            tasks = remainingTasks
        }
        previousTasks = previousTasks?.filter { !isFinished($0) }
        progressSamples.removeAll()
        transferSpeeds.removeAll()
        updateDockBadge(tasks: [])
    }

    func cancel(task: TransferTaskRecord) async {
        do {
            try await bridge.cancelTransfer(taskId: task.id)
            await refresh()
        } catch {
            errorMessage = error.dockBridgeUserMessage
        }
    }

    func clearCompleted() async {
        do {
            try await bridge.clearCompletedTransfers()
            if bridge.isConnected {
                await refresh()
            } else {
                removeFinishedTasksFromSnapshot()
            }
        } catch {
            errorMessage = error.dockBridgeUserMessage
        }
    }

    func clearAll() async {
        do {
            try await bridge.clearAllTransfers()
            if bridge.isConnected {
                await refresh()
            } else {
                tasks = []
                previousTasks = []
                progressSamples.removeAll()
                transferSpeeds.removeAll()
                updateDockBadge(tasks: [])
            }
        } catch {
            errorMessage = error.dockBridgeUserMessage
        }
    }

    func retry(task: TransferTaskRecord) async {
        guard canRetry(task: task) else {
            errorMessage = String(localized: "Reconnect to the transfer's original endpoint before retrying.")
            return
        }
        do {
            try await bridge.retryTransfer(taskId: task.id)
            await refresh()
        } catch {
            errorMessage = error.dockBridgeUserMessage
        }
    }

    func bytesPerSecond(for task: TransferTaskRecord) -> Double? {
        guard let speed = transferSpeeds[task.id], speed > 0 else { return nil }
        return speed
    }

    /// Posts a user notification when a transfer transitions from
    /// pending/in-progress to completed/failed, but only while the app is in the
    /// background (otherwise the queue UI is the feedback). The first fetch
    /// has no previous snapshot and never notifies (no spurious notifications
    /// for tasks that finished before the app looked at them).
    ///
    /// Terminal tasks returned here are remembered by `markFinishedTasksNotified`
    /// so a task that disappears and reappears between polls is not notified
    /// again.
    func finishedTransitions(
        from old: [TransferTaskRecord]?,
        to new: [TransferTaskRecord]
    ) -> [TransferTaskRecord] {
        guard let old else { return [] }
        let oldMap = Dictionary(uniqueKeysWithValues: old.map { ($0.id, $0) })

     return new.filter { task in
            let isTerminal: Bool
            switch task.status {
            case .completed, .failed:
                isTerminal = true
            case .cancelled, .pending, .inProgress:
                isTerminal = false
            }
            guard isTerminal else { return false }
            guard !notifiedTaskIDs.contains(task.id) else { return false }
            // A task that is already terminal but was not in the previous
            // snapshot was created and finished between two polls (a fast
            // transfer). Notify it once; the next snapshot suppresses it.
            guard let previous = oldMap[task.id] else { return true }
            let wasActive = previous.status == .inProgress || previous.status == .pending
            return wasActive
        }
    }

    /// Records terminal task IDs as notified so they are not reported again
    /// if the task disappears and reappears in a later snapshot.
    func markFinishedTasksNotified(_ finished: [TransferTaskRecord]) {
        notifiedTaskIDs.formUnion(finished.map { $0.id })
    }

    /// Allows a reactivated task to notify its next terminal transition.
    func markActiveTasksNotifiable(for tasks: [TransferTaskRecord]) {
        let activeIDs = Set(
            tasks
                .filter { task in
                    switch task.status {
                    case .pending, .inProgress: return true
                    case .completed, .failed, .cancelled: return false
                    }
                }
                .map(\.id)
        )
        notifiedTaskIDs.subtract(activeIDs)
    }

    private func notifyFinishedTransitions(_ finished: [TransferTaskRecord]) {
        let config = settings.loadConfig()
        guard config.notifyWhenTransfersFinish, !isAppActiveProvider() else { return }

        for task in finished {
            let direction = task.direction == .upload
                ? String(localized: "Upload")
                : String(localized: "Download")
            let title: String
            switch task.status {
            case .completed:
                title = String(
                    format: String(localized: "%@ finished"),
                    direction
                )
            case .failed:
                title = String(
                    format: String(localized: "%@ failed"),
                    direction
                )
            case .cancelled, .pending, .inProgress:
                continue
            }

            let statusKey: String
            switch task.status {
            case .completed: statusKey = "completed"
            case .failed: statusKey = "failed"
            case .cancelled, .pending, .inProgress: continue
            }
            notificationPoster(
                "transfer-\(task.id)-\(statusKey)",
                title,
                URL(fileURLWithPath: task.localPath).lastPathComponent,
                config.playTransferNotificationSound
            )
        }
    }

    /// Shows the number of active transfers on the Dock tile; clears it at zero.
    deinit {
        let ownerID = badgeOwnerID
        Task { @MainActor in
            Self.activeTransferIDs.removeValue(forKey: ownerID)
            Self.refreshDockBadge()
        }
    }

    private func updateDockBadge(tasks: [TransferTaskRecord]) {
        Self.activeTransferIDs[badgeOwnerID] = Set(tasks.filter {
            $0.status == .inProgress || $0.status == .pending
        }.map(\.id))
        Self.refreshDockBadge()
    }

    private static func refreshDockBadge() {
        let total = activeTransferIDs.values.reduce(into: Set<UInt64>()) {
            $0.formUnion($1)
        }.count
        NSApp.dockTile.badgeLabel = total > 0 ? "\(total)" : nil
    }

    private func updateProgressSamples(for fetched: [TransferTaskRecord]) {
        let now = nowProvider()
        let activeIDs = Set(
            fetched
                .filter { $0.status == .inProgress }
                .map(\.id)
        )
        progressSamples = progressSamples.filter { activeIDs.contains($0.key) }
        transferSpeeds = transferSpeeds.filter { activeIDs.contains($0.key) }

        for task in fetched where task.status == .inProgress {
            guard let existing = progressSamples[task.id] else {
                progressSamples[task.id] = (task.bytesTransferred, now)
                continue
            }

            let elapsed = now.timeIntervalSince(existing.date)
            guard elapsed >= 1.0 else { continue }

            let delta = Double(task.bytesTransferred) - Double(existing.bytes)
            if delta >= 0 {
                transferSpeeds[task.id] = delta / elapsed
            }
            progressSamples[task.id] = (task.bytesTransferred, now)
        }
    }
}
