import Combine
import Foundation

@MainActor
final class RustBridgeService: NSObject, RemoteBridging, ObservableObject, HostKeyHandler, KeyboardInteractivePromptHandler, ConnectionEventHandler {
    /// Published state for the *active* session (kept for API compatibility with
    /// existing views). When multiple sessions exist, these reflect the
    /// currently selected session.
    @Published private(set) var connectionStatus: ConnectionStatus = .disconnected
    @Published private(set) var connectedProfileID: UUID?
    @Published private(set) var lastDisconnectReason: String?
    @Published private(set) var initialRemoteDirectory: String?
    @Published private(set) var connectedUsername: String?
    @Published var pendingHostKeyChallenge: HostKeyChallenge?
    @Published var hostKeyContinuation: CheckedContinuation<Bool, Never>?
    private var hostKeyPromptID: UUID?
    /// Keyboard-interactive (PAM/2FA) challenge awaiting user input.
    @Published var pendingKbdInteractiveChallenge: KbdInteractiveChallenge?
    @Published var kbdInteractiveContinuation: CheckedContinuation<[String?], Never>?
    private var kbdInteractivePromptID: UUID?

    var isConnected: Bool { connectionStatus.isConnected }

    /// All open sessions keyed by `RemoteSession.id`.
    private(set) var sessions: [UUID: RemoteSession] = [:]
    /// The session currently surfaced through the published properties above.
    private(set) var activeSessionID: UUID?

    typealias ClientFactory = (
        AppConfigRecord,
        any HostKeyHandler,
        any KeyboardInteractivePromptHandler,
        any ConnectionEventHandler
    ) throws -> any DockBridgeClientProtocol

    private var client: (any DockBridgeClientProtocol)?
    /// Most recent Rust client configuration, exposed for test verification.
    private(set) var lastAppConfigRecord: AppConfigRecord?
    private let settings: AppSettingsService
    private let hostKeyStore: HostKeyStore
    private let bookmarkService: SecurityScopedBookmarkService
    private let clientFactory: ClientFactory
    private let rustBridgeActor: RustBridgeActor
    private let clock: any AppClock
    private var sessionCancellables: [UUID: AnyCancellable] = [:]
    /// Insertion order of open sessions; used to pick a fallback active
    /// session without depending on Rust-side sessionId reuse.
    private var sessionOrder: [UUID] = []

    init(
        settings: AppSettingsService = .shared,
        hostKeyStore: HostKeyStore = .shared,
        bookmarkService: SecurityScopedBookmarkService = .shared,
        rustBridgeActor: RustBridgeActor = RustBridgeActor(),
        clock: any AppClock = SystemAppClock(),
        clientFactory: @escaping ClientFactory = { record, hostKeyHandler, authPromptHandler, connectionEventHandler in
            try DockBridgeClient(
                appConfig: record,
                hostKeyHandler: hostKeyHandler,
                authPromptHandler: authPromptHandler,
                connectionEventHandler: connectionEventHandler
            )
        }
    ) {
        self.settings = settings
        self.hostKeyStore = hostKeyStore
        self.bookmarkService = bookmarkService
        self.rustBridgeActor = rustBridgeActor
        self.clock = clock
        self.clientFactory = clientFactory
        super.init()
    }

    func prepareClient() throws {
        // One DockBridgeClient owns the Rust-side session registry. Replacing
        // it while sessions are open would orphan every existing session.
        guard client == nil || sessions.isEmpty else { return }
        try hostKeyStore.ensureStoreDirectoryExists()
        let record = settings.buildAppConfigRecord(knownHostsPath: hostKeyStore.knownHostsPath.path)
        client = try clientFactory(record, self, self, self)
        lastAppConfigRecord = record
    }

    // MARK: - Session management

    /// Returns the active session, or the last connected one if none is marked active.
    var activeSession: RemoteSession? {
        if let id = activeSessionID, let session = sessions[id] {
            return session
        }
        // Fall back to the most recently opened session for API compat.
        return sessionOrder.compactMap { sessions[$0] }.last
    }

    /// All sessions in creation order (oldest first).
    var allSessions: [RemoteSession] {
        sessionOrder.compactMap { sessions[$0] }
    }

    /// Returns the session with the given id, if open.
    func session(id: UUID) -> RemoteSession? {
        sessions[id]
    }

    /// Switches which session is surfaced via the published properties.
    func setActiveSession(_ session: RemoteSession) {
        guard sessions[session.id] === session else { return }
        activeSessionID = session.id
        syncPublishedState(from: session)
    }

    /// Connects to a profile, creating a new `RemoteSession` that can coexist
    /// with other open sessions. Returns the new session.
    @discardableResult
    func connectToNewSession(
        profile: ConnectionProfile,
        password: String?,
        passphrase: String?
    ) async throws -> RemoteSession {
        let config = settings.loadConfig()
        if let bookmark = config.opensshKnownHostsBookmark {
            return try await bookmarkService.withAccess(to: bookmark) { _ in
                try await performConnectNewSession(
                    profile: profile,
                    password: password,
                    passphrase: passphrase
                )
            }
        } else {
            return try await performConnectNewSession(
                profile: profile,
                password: password,
                passphrase: passphrase
            )
        }
    }

    // MARK: - Legacy single-session API (delegates to active session)

    func connect(
        profile: ConnectionProfile,
        password: String?,
        passphrase: String?
    ) async throws {
        _ = try await connectToNewSession(
            profile: profile,
            password: password,
            passphrase: passphrase
        )
    }

    func disconnect() async throws {
        guard let session = activeSession else { return }
        try await disconnect(session: session)
    }

    /// Disconnects one session without affecting other open sessions.
    func disconnect(session: RemoteSession) async throws {
        guard sessions[session.id] === session else { return }
        guard !session.isConnecting else {
            throw DockBridgeError.Other(message: String(localized: "A connection is still in progress."))
        }

        var disconnectError: Error?
        if let client, let rustSessionId = session.sessionId {
            do {
                try await client.disconnect(sessionId: rustSessionId)
            } catch {
                disconnectError = error
            }
        }
        removeSession(session)
        if let disconnectError {
            throw disconnectError
        }
    }

    func getInitialDirectory() async throws -> String {
        try await runOnBridgeAsync { client, sessionId in
            try await client.getInitialDirectory(sessionId: sessionId)
        }
    }

    func listDirectory(path: String) async throws -> [RemoteFileRecord] {
        try await runOnBridgeAsync { client, sessionId in
            try await client.listDirectory(sessionId: sessionId, path: path)
        }
    }

    func remotePathExists(path: String) async throws -> Bool {
        try await runOnBridgeAsync { client, sessionId in
            try await client.remotePathExists(sessionId: sessionId, path: path)
        }
    }

    func firstExistingHomeDirectoryCandidate(for username: String) async -> String? {
        guard let client, let rustSessionId = activeSession?.sessionId, isConnected else { return nil }
        for candidate in Self.homeDirectoryCandidates(for: username) {
            let isDirectory = (try? await client.stat(
                sessionId: rustSessionId,
                path: candidate,
                followSymlinks: true
            ))?.isDirectory == true
            if isDirectory {
                return candidate
            }
        }
        return nil
    }

    func upload(
        localPath: String,
        remoteDirectory: String,
        overwritePolicy: ResolvedTransferOverwritePolicy
    ) async throws {
        let rustOverwritePolicy = overwritePolicy.rustRecord
        try await runOnBridgeAsync { client, sessionId in
            try await client.uploadEntry(
                sessionId: sessionId,
                localPath: localPath,
                remoteDirectory: remoteDirectory,
                overwritePolicy: rustOverwritePolicy
            )
        }
    }

    func download(
        remotePath: String,
        localDirectory: String,
        overwritePolicy: ResolvedTransferOverwritePolicy
    ) async throws {
        let rustOverwritePolicy = overwritePolicy.rustRecord
        try await runOnBridgeAsync { client, sessionId in
            try await client.downloadEntry(
                sessionId: sessionId,
                remotePath: remotePath,
                localDirectory: localDirectory,
                overwritePolicy: rustOverwritePolicy
            )
        }
    }

    func deleteRemote(path: String) async throws {
        try await runOnBridgeAsync { client, sessionId in
            _ = try await client.deleteEntry(sessionId: sessionId, remotePath: path, recursive: false)
        }
    }

    func renameRemote(from: String, to: String) async throws {
        try await runOnBridgeAsync { client, sessionId in
            try await client.rename(sessionId: sessionId, from: from, to: to)
        }
    }

    /// Renames without replacing an existing destination. The existence
    /// check before a move/rename is not atomic with the rename, so this
    /// rejects a destination created in the meantime instead of silently
    /// overwriting it (issue #1155).
    func renameRemoteNoOverwrite(from: String, to: String) async throws {
        try await runOnBridgeAsync { client, sessionId in
            try await client.renameNoOverwrite(sessionId: sessionId, from: from, to: to)
        }
    }

    func mkdirRemote(path: String) async throws {
        try await runOnBridgeAsync { client, sessionId in
            try await client.createDirectory(sessionId: sessionId, remotePath: path)
        }
    }

    func fetchTransferTasks() async throws -> [TransferTaskRecord] {
        guard let client else { return [] }
        return await rustBridgeActor.runBlocking {
            client.getTransferQueue()
        }
    }

    func cancelTransfer(taskId: UInt64) async throws {
        guard let client else { return }
        try await rustBridgeActor.runBlocking {
            try client.cancelTransfer(taskId: taskId)
        }
    }

    func clearCompletedTransfers() async throws {
        guard let client else { return }
        await rustBridgeActor.runBlocking {
            client.clearCompletedTransfers()
        }
    }

    func clearAllTransfers() async throws {
        guard let client else { return }
        try await rustBridgeActor.runBlocking {
            try client.clearAllTransfers()
        }
    }

    func retryTransfer(taskId: UInt64) async throws {
        try await runOnBridgeAsync { client, sessionId in
            try await client.retryTransfer(sessionId: sessionId, taskId: taskId)
        }
    }

    func respondToHostKeyChallenge(accepted: Bool) {
        hostKeyPromptID = nil
        pendingHostKeyChallenge = nil
        guard let continuation = hostKeyContinuation else { return }
        hostKeyContinuation = nil
        continuation.resume(returning: accepted)
    }

    // MARK: - HostKeyHandler

    nonisolated func promptUnknownHost(challenge: HostKeyChallenge) async -> Bool {
        await awaitHostKeyDecision(for: challenge)
    }

    @MainActor
    func awaitHostKeyDecision(for challenge: HostKeyChallenge) async -> Bool {
        guard !Task.isCancelled else { return false }
        let promptID = UUID()
        if pendingHostKeyChallenge != nil {
            respondToHostKeyChallenge(accepted: false)
        }

        let timeoutSecs = settings.loadConfig().connectionTimeoutSecs

        let decision = await withTaskGroup(of: Void.self) { group in
            let result = await withCheckedContinuation { (continuation: CheckedContinuation<Bool, Never>) in
                guard !Task.isCancelled else {
                    continuation.resume(returning: false)
                    return
                }
                self.hostKeyPromptID = promptID
                self.hostKeyContinuation = continuation
                self.pendingHostKeyChallenge = challenge

                // Install the continuation before starting the timer. Its
                // cancellation must also resume the prompt so this group exits.
                group.addTask { @MainActor in
                    defer {
                        // A replaced prompt's timer must never resolve its successor.
                        if self.hostKeyPromptID == promptID {
                            self.respondToHostKeyChallenge(accepted: false)
                        }
                    }
                    do {
                        try await self.clock.sleep(for: .seconds(timeoutSecs))
                    } catch {
                        return
                    }
                }
            }
            group.cancelAll()
            return result
        }

        // The older task may finish only after a new prompt has been installed.
        if hostKeyPromptID == promptID {
            hostKeyPromptID = nil
            pendingHostKeyChallenge = nil
            hostKeyContinuation = nil
        }
        return decision
    }

    // MARK: - KeyboardInteractivePromptHandler

    nonisolated func prompt(
        name: String,
        instructions: String,
        prompts: [KbdInteractivePromptRecord]
    ) async -> [String?] {
        await awaitKbdInteractiveAnswers(
            name: name,
            instructions: instructions,
            prompts: prompts
        )
    }

    func respondToKbdInteractiveChallenge(_ answers: [String?]?) {
        kbdInteractivePromptID = nil
        let fallbackCount = pendingKbdInteractiveChallenge?.prompts.count ?? 0
        pendingKbdInteractiveChallenge = nil
        guard let continuation = kbdInteractiveContinuation else { return }
        kbdInteractiveContinuation = nil
        continuation.resume(
            returning: answers ?? Array(repeating: Optional<String>.none, count: fallbackCount)
        )
    }

    @MainActor
    func awaitKbdInteractiveAnswers(
        name: String,
        instructions: String,
        prompts: [KbdInteractivePromptRecord]
    ) async -> [String?] {
        guard !Task.isCancelled else { return prompts.map { _ in nil } }
        // An empty prompt list needs no user input: answer immediately instead
        // of leaving the challenge pending until the connection timeout
        // (issue #1379).
        guard !prompts.isEmpty else { return [] }
        let promptID = UUID()
        if pendingKbdInteractiveChallenge != nil {
            respondToKbdInteractiveChallenge(nil)
        }

        let timeoutSecs = settings.loadConfig().connectionTimeoutSecs

        let answers = await withTaskGroup(of: Void.self) { group in
            let result = await withCheckedContinuation { (continuation: CheckedContinuation<[String?], Never>) in
                guard !Task.isCancelled else {
                    continuation.resume(returning: prompts.map { _ in Optional<String>.none })
                    return
                }
                self.kbdInteractivePromptID = promptID
                self.kbdInteractiveContinuation = continuation
                self.pendingKbdInteractiveChallenge = KbdInteractiveChallenge(
                    name: name,
                    instructions: instructions,
                    prompts: prompts.map { item in
                        KbdInteractivePromptItem(text: item.text, echo: item.echo)
                    }
                )

                // Register the prompt before its timer can expire or be
                // cancelled, and always resume it when the timer exits.
                group.addTask { @MainActor in
                    defer {
                        if self.kbdInteractivePromptID == promptID {
                            self.respondToKbdInteractiveChallenge(nil)
                        }
                    }
                    do {
                        try await self.clock.sleep(for: .seconds(timeoutSecs))
                    } catch {
                        return
                    }
                }
            }
            group.cancelAll()
            return result
        }

        if kbdInteractivePromptID == promptID {
            kbdInteractivePromptID = nil
            pendingKbdInteractiveChallenge = nil
            kbdInteractiveContinuation = nil
        }
        return answers
    }

    // MARK: - ConnectionEventHandler

    nonisolated func onSessionDisconnected(sessionId: UInt64, reason: String) {
        Task { @MainActor in
            handleSessionDisconnected(sessionId: sessionId, reason: reason)
        }
    }

    private func handleSessionDisconnected(sessionId: UInt64, reason: String) {
        guard let target = sessions.values.first(where: { $0.sessionId == sessionId }) else {
            return
        }
        target.markLost(reason: reason)
        if target.id == activeSessionID {
            syncPublishedState(from: target)
        }
    }

    private func resetPublishedSessionFields() {
        initialRemoteDirectory = nil
        connectedUsername = nil
        connectionStatus = .disconnected
        connectedProfileID = nil
        lastDisconnectReason = nil
    }

    private func resolveWorkingDirectory(
        _ rawDirectory: String,
        username: String,
        isRootUser: Bool,
        client: any DockBridgeClientProtocol,
        sessionId: UInt64
    ) async throws -> String {
        guard rawDirectory == "/", !isRootUser else {
            return rawDirectory
        }

        for candidate in Self.homeDirectoryCandidates(for: username) {
            let isDirectory = (try? await client.stat(
                sessionId: sessionId,
                path: candidate,
                followSymlinks: true
            ))?.isDirectory == true
            if isDirectory {
                return candidate
            }
        }

        return rawDirectory
    }

    private static func homeDirectoryCandidates(for username: String) -> [String] {
        [
            "/home/\(username)",
            "/Users/\(username)",
        ]
    }

    var activeEndpoint: TransferEndpointRecord? {
        activeSession?.endpoint
    }

    /// Active-session operations use this path so connection-loss state stays
    /// consistent. Client-wide and session-lifecycle operations that cannot
    /// resolve an active session use `rustBridgeActor` directly.
    private func runOnBridge<T: Sendable>(
        _ operation: @escaping @Sendable (any DockBridgeClientProtocol, UInt64) throws -> T
    ) async throws -> T {
        let rustBridgeActor = rustBridgeActor
        return try await runOnBridgeAsync { client, sessionId in
            try await rustBridgeActor.runBlocking {
                try operation(client, sessionId)
            }
        }
    }

    private func runOnBridgeAsync<T: Sendable>(
        _ operation: @escaping @Sendable (any DockBridgeClientProtocol, UInt64) async throws -> T
    ) async throws -> T {
        guard
            let client,
            let targetSession = activeSession,
            let rustSessionId = targetSession.sessionId
        else {
            throw DockBridgeError.Other(message: String(localized: "Not connected to a remote host."))
        }

        do {
            return try await operation(client, rustSessionId)
        } catch {
            if error.isConnectionLost {
                let reason = error.dockBridgeUserMessage
                if sessions[targetSession.id] === targetSession,
                   targetSession.sessionId == rustSessionId {
                    targetSession.markLost(reason: reason)
                    if activeSessionID == targetSession.id {
                        syncPublishedState(from: targetSession)
                    }
                }
            }
            throw error
        }
    }

    // MARK: - Private session helpers

    private func performConnectNewSession(
        profile: ConnectionProfile,
        password: String?,
        passphrase: String?
    ) async throws -> RemoteSession {
        guard !sessions.values.contains(where: \.isConnecting) else {
            throw DockBridgeError.Other(message: String(localized: "A connection is already in progress."))
        }

        try prepareClient()
        guard let client else {
            throw DockBridgeError.Other(message: String(localized: "Rust client is not initialized."))
        }

        let previousActiveSessionID = activeSessionID
        let session = RemoteSession(
            profileID: profile.id,
            endpointLabel: profile.endpointLabel,
            endpoint: TransferEndpointRecord(
                host: profile.host.lowercased(),
                port: profile.port,
                username: profile.username
            )
        )
        sessions[session.id] = session
        sessionOrder.append(session.id)
        activeSessionID = session.id
        observe(session)
        session.markConnecting()
        syncPublishedState(from: session)

        var password = password
        var passphrase = passphrase
        defer {
            SensitiveString.clear(&password)
            SensitiveString.clear(&passphrase)
        }

        var newSessionIdForCatch: UInt64?
        do {
            var record = profile.toRecord(password: password, passphrase: passphrase)
            defer { record.clearCredentials() }

            let newSessionId = try await client.connect(profile: record)
            newSessionIdForCatch = newSessionId
            let connectedEndpoint = try await client.sessionEndpoint(sessionId: newSessionId)

            let rawInitialDirectory = try await client.getInitialDirectory(sessionId: newSessionId)

            let resolvedDirectory = try await resolveWorkingDirectory(
                rawInitialDirectory,
                username: profile.username,
                isRootUser: profile.isRootUser,
                client: client,
                sessionId: newSessionId
            )

            session.markConnected(
                sessionId: newSessionId,
                username: profile.username,
                initialDirectory: resolvedDirectory,
                endpoint: connectedEndpoint
            )
            newSessionIdForCatch = nil
            if activeSessionID == session.id {
                syncPublishedState(from: session)
            }
            return session
        } catch {
            if let pendingSessionId = newSessionIdForCatch {
                _ = try? await client.disconnect(sessionId: pendingSessionId)
            }
            removeSession(session, fallbackSessionID: previousActiveSessionID)
            throw error
        }
    }

    private func observe(_ session: RemoteSession) {
        guard sessionCancellables[session.id] == nil else { return }
        sessionCancellables[session.id] = session.objectWillChange.sink { [weak self] _ in
            Task { @MainActor in
                self?.refreshActiveSessionState()
            }
        }
    }

    private func removeSession(_ session: RemoteSession, fallbackSessionID: UUID? = nil) {
        let wasActive = activeSessionID == session.id
        sessions.removeValue(forKey: session.id)
        sessionOrder.removeAll { $0 == session.id }
        sessionCancellables.removeValue(forKey: session.id)
        if wasActive {
            activeSessionID = nil
            // Restore the selection from before a failed connection if it is still open.
            let fallbackSession = fallbackSessionID.flatMap { sessions[$0] }
            if let next = fallbackSession ?? allSessions.last {
                setActiveSession(next)
            } else {
                resetPublishedSessionFields()
            }
        } else {
            // A non-active session was closed; do not steal the active slot
            // (issue #774).
            refreshActiveSessionState()
        }
    }

    /// Copies the given session's state into the legacy published properties
    /// that existing views/ViewModels observe.
    private func syncPublishedState(from session: RemoteSession) {
        connectedProfileID = session.isConnected || session.isConnecting ? session.profileID : nil
        connectionStatus = session.connectionStatus
        lastDisconnectReason = session.lastDisconnectReason
        initialRemoteDirectory = session.initialRemoteDirectory
        connectedUsername = session.connectedUsername
    }

    private func refreshActiveSessionState() {
        if let session = activeSession {
            syncPublishedState(from: session)
        }
    }
}

extension ResolvedTransferOverwritePolicy {
    var rustRecord: TransferOverwritePolicyRecord {
        switch self {
        case .replace:
            return .replace
        case .failIfExists:
            return .failIfExists
        }
    }
}

#if DEBUG
extension RustBridgeService {
    func applyConnectionStateForTesting(
        status: ConnectionStatus,
        profileID: UUID? = nil
    ) {
        guard let profileID else {
            sessions.removeAll()
            sessionOrder.removeAll()
            sessionCancellables.removeAll()
            activeSessionID = nil
            client = nil
            connectionStatus = status
            connectedProfileID = nil
            lastDisconnectReason = nil
            initialRemoteDirectory = nil
            connectedUsername = nil
            return
        }
        let session = RemoteSession(
            profileID: profileID,
            endpointLabel: "test@example.com",
            endpoint: TransferEndpointRecord(host: "example.com", port: 22, username: "test")
        )
        sessions[session.id] = session
        sessionOrder.append(session.id)
        activeSessionID = session.id
        switch status {
        case .disconnected:
            session.markConnecting()
            session.markDisconnected()
        case .connecting:
            session.markConnecting()
        case .connected:
            session.markConnecting()
            session.markConnected(
                sessionId: 1,
                username: "test",
                initialDirectory: "/",
                endpoint: session.endpoint
            )
        }
        // Publish state once through the session observation path.
        syncPublishedState(from: session)
    }

    func setSessionIdForTesting(_ id: UInt64?) {
        guard let session = activeSession else { return }
        if let id {
            session.markConnected(
                sessionId: id,
                username: session.connectedUsername ?? "test",
                initialDirectory: session.initialRemoteDirectory ?? "/",
                endpoint: session.endpoint
            )
        } else {
            session.markDisconnected()
        }
        syncPublishedState(from: session)
    }

    func removeSessionForTesting(_ session: RemoteSession, fallbackSessionID: UUID?) {
        removeSession(session, fallbackSessionID: fallbackSessionID)
    }

    func simulateSessionDisconnectedForTesting(sessionId: UInt64, reason: String) {
        // Synchronous so tests can assert immediately after the call.
        handleSessionDisconnected(sessionId: sessionId, reason: reason)
    }
}
#endif
