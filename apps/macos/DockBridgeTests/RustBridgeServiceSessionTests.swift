import XCTest
@testable import DockBridge

@MainActor
final class RustBridgeServiceSessionTests: XCTestCase {
    func testDisconnectEventForInactiveSessionDoesNotChangeActiveSession() throws {
        let bridge = RustBridgeService()
        let firstProfileID = UUID()
        let secondProfileID = UUID()

        bridge.applyConnectionStateForTesting(
            status: .connected(endpoint: "first.example.com:22"),
            profileID: firstProfileID
        )
        bridge.setSessionIdForTesting(11)
        let firstSession = try XCTUnwrap(bridge.activeSession)

        bridge.applyConnectionStateForTesting(
            status: .connected(endpoint: "second.example.com:22"),
            profileID: secondProfileID
        )
        bridge.setSessionIdForTesting(22)
        let secondSession = try XCTUnwrap(bridge.activeSession)

        bridge.simulateSessionDisconnectedForTesting(
            sessionId: 11,
            reason: "first connection lost"
        )

        XCTAssertFalse(firstSession.isConnected)
        XCTAssertEqual(firstSession.lastDisconnectReason, "first connection lost")
        XCTAssertTrue(secondSession.isConnected)
        XCTAssertTrue(bridge.activeSession === secondSession)
        XCTAssertEqual(bridge.connectedProfileID, secondProfileID)
        XCTAssertTrue(bridge.connectionStatus.isConnected)
    }

    func testDisconnectActiveSessionFallsBackToMostRecentRemainingSession() async throws {
        let bridge = RustBridgeService()
        let firstProfileID = UUID()
        let secondProfileID = UUID()

        bridge.applyConnectionStateForTesting(
            status: .connected(endpoint: "first.example.com:22"),
            profileID: firstProfileID
        )
        bridge.setSessionIdForTesting(11)
        let firstSession = try XCTUnwrap(bridge.activeSession)

        bridge.applyConnectionStateForTesting(
            status: .connected(endpoint: "second.example.com:22"),
            profileID: secondProfileID
        )
        bridge.setSessionIdForTesting(22)
        let secondSession = try XCTUnwrap(bridge.activeSession)

        try await bridge.disconnect(session: secondSession)

        XCTAssertEqual(bridge.allSessions.count, 1)
        XCTAssertTrue(bridge.activeSession === firstSession)
        XCTAssertEqual(bridge.connectedProfileID, firstProfileID)
        XCTAssertTrue(bridge.connectionStatus.isConnected)
    }

    func testFailedNewConnectionRestoresPreviousActiveSession() async throws {
        let bridge = try makeBridgeWithFailingConnect()
        let firstSession = try addConnectedSession(to: bridge, sessionID: 11)
        let latestSession = try addConnectedSession(to: bridge, sessionID: 22)
        bridge.setActiveSession(firstSession)

        await assertNewConnectionFails(on: bridge)

        XCTAssertEqual(bridge.allSessions.map(\.id), [firstSession.id, latestSession.id])
        XCTAssertEqual(bridge.activeSessionID, firstSession.id)
        XCTAssertTrue(bridge.activeSession === firstSession)
        XCTAssertEqual(bridge.connectedProfileID, firstSession.profileID)
        XCTAssertEqual(bridge.connectionStatus, firstSession.connectionStatus)
        XCTAssertEqual(bridge.connectedUsername, firstSession.connectedUsername)
        XCTAssertEqual(bridge.initialRemoteDirectory, firstSession.initialRemoteDirectory)
        XCTAssertEqual(firstSession.sessionId, 11)
        XCTAssertEqual(latestSession.sessionId, 22)
        XCTAssertTrue(latestSession.isConnected)
    }

    func testFailedFirstConnectionResetsPublishedState() async throws {
        let bridge = try makeBridgeWithFailingConnect()

        await assertNewConnectionFails(on: bridge)

        XCTAssertTrue(bridge.allSessions.isEmpty)
        XCTAssertNil(bridge.activeSessionID)
        XCTAssertNil(bridge.activeSession)
        XCTAssertEqual(bridge.connectionStatus, .disconnected)
        XCTAssertNil(bridge.connectedProfileID)
        XCTAssertNil(bridge.lastDisconnectReason)
        XCTAssertNil(bridge.connectedUsername)
        XCTAssertNil(bridge.initialRemoteDirectory)
    }

    func testRemovingLastLostSessionResetsLastDisconnectReason() async throws {
        let bridge = RustBridgeService()
        let session = try addConnectedSession(to: bridge, sessionID: 11)

        bridge.simulateSessionDisconnectedForTesting(
            sessionId: 11,
            reason: "connection reset by peer"
        )
        XCTAssertEqual(bridge.lastDisconnectReason, "connection reset by peer")
        XCTAssertEqual(bridge.connectionStatus, .disconnected)

        try await bridge.disconnect(session: session)

        XCTAssertTrue(bridge.allSessions.isEmpty)
        XCTAssertNil(bridge.activeSessionID)
        XCTAssertNil(bridge.lastDisconnectReason)
        XCTAssertEqual(bridge.connectionStatus, .disconnected)
        XCTAssertNil(bridge.connectedProfileID)
        XCTAssertNil(bridge.connectedUsername)
        XCTAssertNil(bridge.initialRemoteDirectory)
    }

    func testFailedSessionRemovalPreservesSelectionMadeWhileConnecting() throws {
        let bridge = RustBridgeService()
        let previousSession = try addConnectedSession(to: bridge, sessionID: 11)
        let selectedSession = try addConnectedSession(to: bridge, sessionID: 22)
        bridge.applyConnectionStateForTesting(
            status: .connecting(endpoint: "new.example.com:22"),
            profileID: UUID()
        )
        let failedSession = try XCTUnwrap(bridge.activeSession)
        bridge.setActiveSession(selectedSession)

        bridge.removeSessionForTesting(failedSession, fallbackSessionID: previousSession.id)

        XCTAssertNil(bridge.session(id: failedSession.id))
        XCTAssertTrue(bridge.activeSession === selectedSession)
        XCTAssertEqual(bridge.activeSessionID, selectedSession.id)
        XCTAssertEqual(bridge.connectedProfileID, selectedSession.profileID)
        XCTAssertEqual(bridge.connectionStatus, selectedSession.connectionStatus)
    }

    func testFailedSessionRemovalFallsBackWhenPreviousSessionWasClosed() async throws {
        let bridge = RustBridgeService()
        let previousSession = try addConnectedSession(to: bridge, sessionID: 11)
        let remainingSession = try addConnectedSession(to: bridge, sessionID: 22)
        bridge.applyConnectionStateForTesting(
            status: .connecting(endpoint: "new.example.com:22"),
            profileID: UUID()
        )
        let failedSession = try XCTUnwrap(bridge.activeSession)
        try await bridge.disconnect(session: previousSession)
        XCTAssertTrue(bridge.activeSession === failedSession)

        bridge.removeSessionForTesting(failedSession, fallbackSessionID: previousSession.id)

        XCTAssertEqual(bridge.allSessions.map(\.id), [remainingSession.id])
        XCTAssertTrue(bridge.activeSession === remainingSession)
        XCTAssertEqual(bridge.activeSessionID, remainingSession.id)
        XCTAssertEqual(bridge.connectedProfileID, remainingSession.profileID)
        XCTAssertEqual(bridge.connectionStatus, remainingSession.connectionStatus)
    }

    func testDisconnectInactiveSessionDoesNotChangeActiveSession() async throws {
        let bridge = RustBridgeService()
        let selectedSession = try addConnectedSession(to: bridge, sessionID: 11)
        let closingSession = try addConnectedSession(to: bridge, sessionID: 22)
        let latestSession = try addConnectedSession(to: bridge, sessionID: 33)
        bridge.setActiveSession(selectedSession)

        try await bridge.disconnect(session: closingSession)

        XCTAssertEqual(bridge.allSessions.map(\.id), [selectedSession.id, latestSession.id])
        XCTAssertTrue(bridge.activeSession === selectedSession)
        XCTAssertEqual(bridge.activeSessionID, selectedSession.id)
        XCTAssertEqual(bridge.connectedProfileID, selectedSession.profileID)
        XCTAssertEqual(bridge.connectionStatus, selectedSession.connectionStatus)
    }

    func testFetchTransferTasksRunsClientCallOffMainThread() async throws {
        let mockClient = MockDockBridgeClient(
            connectResult: .success(1),
            initialDirectoryResult: .success("/")
        )
        let bridge = try makeBridgeWithMockClient(mockClient)
        try bridge.prepareClient()

        _ = try await bridge.fetchTransferTasks()

        XCTAssertEqual(mockClient.transferQueueMainThreadFlags, [false])
    }

    func testCancelTransferRunsOffMainThreadAndPropagatesError() async throws {
        let expectedError = DockBridgeError.Other(message: "cancel failed")
        let mockClient = MockDockBridgeClient(
            connectResult: .success(1),
            initialDirectoryResult: .success("/"),
            cancelTransferError: expectedError
        )
        let bridge = try makeBridgeWithMockClient(mockClient)
        try bridge.prepareClient()

        do {
            try await bridge.cancelTransfer(taskId: 7)
            XCTFail("Expected cancelTransfer error")
        } catch let error as DockBridgeError {
            XCTAssertEqual(error, expectedError)
        } catch {
            XCTFail("Unexpected error: \(error)")
        }

        XCTAssertEqual(mockClient.cancelTransferMainThreadFlags, [false])
    }

    func testDeleteRemoteUsesNonRecursiveEntryDelete() async throws {
        let mockClient = MockDockBridgeClient(
            connectResult: .success(1),
            initialDirectoryResult: .success("/")
        )
        let bridge = try makeBridgeWithMockClient(mockClient)
        try bridge.prepareClient()
        _ = try addConnectedSession(to: bridge, sessionID: 11)

        try await bridge.deleteRemote(path: "/empty-directory")

        XCTAssertTrue(mockClient.fileDeletePaths.isEmpty)
        XCTAssertEqual(mockClient.entryDeleteCalls.count, 1)
        let call = try XCTUnwrap(mockClient.entryDeleteCalls.first)
        XCTAssertEqual(call.sessionId, 11)
        XCTAssertEqual(call.remotePath, "/empty-directory")
        XCTAssertFalse(call.recursive)
    }

    func testDeleteRemotePropagatesEntryDeleteError() async throws {
        let expectedError = DockBridgeError.Other(message: "directory is not empty")
        let mockClient = MockDockBridgeClient(
            connectResult: .success(1),
            initialDirectoryResult: .success("/"),
            deleteEntryError: expectedError
        )
        let bridge = try makeBridgeWithMockClient(mockClient)
        try bridge.prepareClient()
        _ = try addConnectedSession(to: bridge, sessionID: 11)

        do {
            try await bridge.deleteRemote(path: "/non-empty-directory")
            XCTFail("Expected deleteEntry error")
        } catch let error as DockBridgeError {
            XCTAssertEqual(error, expectedError)
        } catch {
            XCTFail("Unexpected error: \(error)")
        }

        XCTAssertEqual(mockClient.entryDeleteCalls.count, 1)
    }

    private func addConnectedSession(to bridge: RustBridgeService, sessionID: UInt64) throws -> RemoteSession {
        bridge.applyConnectionStateForTesting(
            status: .connected(endpoint: "test@example.com"),
            profileID: UUID()
        )
        let session = try XCTUnwrap(bridge.activeSession)
        session.markConnected(
            sessionId: sessionID,
            username: "user\(sessionID)",
            initialDirectory: "/home/user\(sessionID)",
            endpoint: session.endpoint
        )
        bridge.setActiveSession(session)
        return session
    }

    private func makeBridgeWithFailingConnect() throws -> RustBridgeService {
        let suiteName = "RustBridgeServiceSessionTests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        addTeardownBlock { defaults.removePersistentDomain(forName: suiteName) }
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent(suiteName, isDirectory: true)
        let opensshPath = directory.appendingPathComponent("unreadable-known-hosts", isDirectory: true)
        try FileManager.default.createDirectory(at: opensshPath, withIntermediateDirectories: true)
        addTeardownBlock { try FileManager.default.removeItem(at: directory) }

        // A directory cannot be imported as known_hosts. This fails in Rust's
        // connect call before any network access, exercising the real catch path.
        defaults.set(opensshPath.path, forKey: AppSettingsKeys.opensshKnownHostsPath)
        defaults.set(true, forKey: AppSettingsKeys.mergeOpensshKnownHostsOnConnect)
        defaults.set(true, forKey: AppSettingsKeys.failConnectOnOpensshMergeError)
        defaults.set(1, forKey: AppSettingsKeys.connectionTimeoutSecs)
        return RustBridgeService(
            settings: AppSettingsService(defaults: defaults),
            hostKeyStore: HostKeyStore(baseDirectory: directory)
        )
    }

    private func assertNewConnectionFails(on bridge: RustBridgeService) async {
        let profile = ConnectionProfile(name: "Failing", host: "127.0.0.1", port: 0, username: "test")
        do {
            try await bridge.connectToNewSession(profile: profile, password: nil, passphrase: nil)
            XCTFail("Expected known_hosts import to fail")
        } catch {
            guard case let DockBridgeError.Other(message) = error else {
                XCTFail("Unexpected connection error: \(error)")
                return
            }
            XCTAssertTrue(message.contains("unreadable-known-hosts"), message)
        }
    }

    func testSetActiveSessionIgnoresSessionOutsideRegistry() throws {
        let bridge = RustBridgeService()
        let profileID = UUID()

        bridge.applyConnectionStateForTesting(
            status: .connected(endpoint: "registered.example.com:22"),
            profileID: profileID
        )
        let registeredSession = try XCTUnwrap(bridge.activeSession)
        let foreignSession = RemoteSession(
            profileID: UUID(),
            endpointLabel: "foreign.example.com:22",
            endpoint: TransferEndpointRecord(host: "foreign.example.com", port: 22, username: "test")
        )

        bridge.setActiveSession(foreignSession)

        XCTAssertTrue(bridge.activeSession === registeredSession)
        XCTAssertEqual(bridge.connectedProfileID, profileID)
    }

    func testEmptyKbdInteractivePromptsAnswerImmediately() async throws {
        // Given: a fixed 30s connection timeout and a server challenge with no prompts
        let suiteName = "RustBridgeServiceSessionTests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }
        defaults.set(30, forKey: AppSettingsKeys.connectionTimeoutSecs)
        let bridge = RustBridgeService(settings: AppSettingsService(defaults: defaults))

        // When: awaiting answers
        let clock = ContinuousClock()
        let start = clock.now
        let answers = await bridge.awaitKbdInteractiveAnswers(
            name: "empty",
            instructions: "",
            prompts: []
        )
        let elapsed = clock.now - start

        // Then: an empty answer is returned well before the connection
        // timeout, without leaving a pending challenge (a regression that
        // waits for the timeout would take ~30s and fail here)
        XCTAssertEqual(answers, [])
        XCTAssertNil(bridge.pendingKbdInteractiveChallenge)
        XCTAssertLessThan(elapsed, .seconds(5))
    }

    func testUnresolvedAskOverwritePolicyThrowsInsteadOfFallingBackToReplace() throws {
        XCTAssertEqual(try TransferOverwritePolicy.replace.resolvedForBridge().rustRecord, .replace)
        XCTAssertEqual(try TransferOverwritePolicy.failIfExists.resolvedForBridge().rustRecord, .failIfExists)

        XCTAssertThrowsError(try TransferOverwritePolicy.ask.resolvedForBridge()) { error in
            guard case let DockBridgeError.Config(message) = error else {
                XCTFail("Expected DockBridgeError.Config for unresolved .ask policy, got: \(error)")
                return
            }
            XCTAssertTrue(message.contains(".ask"), message)
        }
    }

    func testConnectStoresAuthoritativeEndpointReturnedByRust() async throws {
        let authoritativeEndpoint = TransferEndpointRecord(
            host: "canonical.example.com",
            port: 22,
            username: "canonical-user"
        )
        let mockClient = MockDockBridgeClient(
            connectResult: .success(42),
            initialDirectoryResult: .success("/"),
            endpointOverride: authoritativeEndpoint
        )
        let bridge = try makeBridgeWithMockClient(mockClient)
        let profile = ConnectionProfile(
            name: "Endpoint",
            host: "Mixed.Example.COM",
            port: 22,
            username: "profile-user"
        )

        let session = try await bridge.connectToNewSession(profile: profile, password: nil, passphrase: nil)

        XCTAssertEqual(session.endpoint, authoritativeEndpoint)
        XCTAssertEqual(bridge.activeEndpoint, authoritativeEndpoint)
    }

    func testConnectUsesSecondHomeCandidateWhenFirstIsNotDirectory() async throws {
        func record(path: String, isDirectory: Bool) -> RemoteFileRecord {
            RemoteFileRecord(
                name: URL(fileURLWithPath: path).lastPathComponent,
                path: path,
                isDirectory: isDirectory,
                isSymlink: false,
                size: 0,
                modifiedAtSecs: nil,
                permissions: nil,
                uid: nil,
                gid: nil,
                symlinkTarget: nil,
                symlinkTargetIsDir: nil
            )
        }
        let mockClient = MockDockBridgeClient(
            connectResult: .success(42),
            initialDirectoryResult: .success("/"),
            statResults: [
                "/home/alice": record(path: "/home/alice", isDirectory: false),
                "/Users/alice": record(path: "/Users/alice", isDirectory: true),
            ]
        )
        let bridge = try makeBridgeWithMockClient(mockClient)
        let profile = ConnectionProfile(name: "Home", host: "home.example.com", port: 22, username: "alice")

        let session = try await bridge.connectToNewSession(profile: profile, password: nil, passphrase: nil)

        XCTAssertEqual(session.initialRemoteDirectory, "/Users/alice")
        XCTAssertEqual(bridge.initialRemoteDirectory, "/Users/alice")
        XCTAssertEqual(mockClient.statPaths, ["/home/alice", "/Users/alice"])
        XCTAssertEqual(mockClient.statFollowSymlinks, [true, true])
    }

    func testConnectFallsBackToInitialDirectoryWhenHomeCandidatesAreUnavailable() async throws {
        let mockClient = MockDockBridgeClient(
            connectResult: .success(43),
            initialDirectoryResult: .success("/")
        )
        let bridge = try makeBridgeWithMockClient(mockClient)
        let profile = ConnectionProfile(name: "Fallback", host: "fallback.example.com", port: 22, username: "alice")

        let session = try await bridge.connectToNewSession(profile: profile, password: nil, passphrase: nil)

        XCTAssertEqual(session.initialRemoteDirectory, "/")
        XCTAssertEqual(mockClient.statPaths, ["/home/alice", "/Users/alice"])
        XCTAssertEqual(mockClient.statFollowSymlinks, [true, true])
    }

    func testFailedInitialDirectoryDisconnectsRustSessionAndRestoresPreviousActiveSession() async throws {
        let mockClient = MockDockBridgeClient(
            connectResult: .success(42),
            initialDirectoryResult: .failure(DockBridgeError.Other(message: "pwd failed"))
        )
        let bridge = try makeBridgeWithMockClient(mockClient)
        let previousSession = try addConnectedSession(to: bridge, sessionID: 11)
        let profile = ConnectionProfile(name: "Broken", host: "broken.example.com", port: 22, username: "alice")

        do {
            try await bridge.connectToNewSession(profile: profile, password: nil, passphrase: nil)
            XCTFail("Expected getInitialDirectory failure")
        } catch let error as DockBridgeError {
            XCTAssertEqual(error, .Other(message: "pwd failed"))
        }

        XCTAssertEqual(mockClient.disconnectedSessionIDs, [42])
        XCTAssertEqual(bridge.allSessions.map(\.id), [previousSession.id])
        XCTAssertEqual(bridge.activeSessionID, previousSession.id)
        XCTAssertTrue(bridge.activeSession === previousSession)
        XCTAssertEqual(bridge.connectedProfileID, previousSession.profileID)
        XCTAssertEqual(bridge.connectionStatus, previousSession.connectionStatus)
    }

    func testFailedInitialDirectoryOnFirstSessionDisconnectsRustSessionAndResetsState() async throws {
        let mockClient = MockDockBridgeClient(
            connectResult: .success(99),
            initialDirectoryResult: .failure(DockBridgeError.Other(message: "initial dir failed"))
        )
        let bridge = try makeBridgeWithMockClient(mockClient)
        let profile = ConnectionProfile(name: "First", host: "first.example.com", port: 22, username: "bob")

        do {
            try await bridge.connectToNewSession(profile: profile, password: nil, passphrase: nil)
            XCTFail("Expected getInitialDirectory failure")
        } catch let error as DockBridgeError {
            XCTAssertEqual(error, .Other(message: "initial dir failed"))
        }

        XCTAssertEqual(mockClient.disconnectedSessionIDs, [99])
        XCTAssertTrue(bridge.allSessions.isEmpty)
        XCTAssertNil(bridge.activeSessionID)
        XCTAssertEqual(bridge.connectionStatus, .disconnected)
        XCTAssertNil(bridge.connectedProfileID)
        XCTAssertNil(bridge.lastDisconnectReason)
        XCTAssertNil(bridge.connectedUsername)
        XCTAssertNil(bridge.initialRemoteDirectory)
    }

    func testFailedInitialDirectoryPropagatesOriginalErrorWhenDisconnectCleanupAlsoFails() async throws {
        let mockClient = MockDockBridgeClient(
            connectResult: .success(77),
            initialDirectoryResult: .failure(DockBridgeError.Other(message: "pwd failed")),
            disconnectError: DockBridgeError.ConnectionLost(message: "cleanup failed")
        )
        let bridge = try makeBridgeWithMockClient(mockClient)
        let profile = ConnectionProfile(name: "CleanupFail", host: "fail.example.com", port: 22, username: "carol")

        do {
            try await bridge.connectToNewSession(profile: profile, password: nil, passphrase: nil)
            XCTFail("Expected original getInitialDirectory error")
        } catch let error as DockBridgeError {
            XCTAssertEqual(error, .Other(message: "pwd failed"))
        }

        XCTAssertEqual(mockClient.disconnectedSessionIDs, [77])
        XCTAssertTrue(bridge.allSessions.isEmpty)
        XCTAssertNil(bridge.activeSessionID)
    }

    func testFailedConnectBeforeSessionCreationDoesNotCallDisconnect() async throws {
        let mockClient = MockDockBridgeClient(
            connectResult: .failure(DockBridgeError.AuthFailed(username: "dave")),
            initialDirectoryResult: .success("/")
        )
        let bridge = try makeBridgeWithMockClient(mockClient)
        let profile = ConnectionProfile(name: "AuthFail", host: "auth.example.com", port: 22, username: "dave")

        do {
            try await bridge.connectToNewSession(profile: profile, password: nil, passphrase: nil)
            XCTFail("Expected connect failure")
        } catch let error as DockBridgeError {
            XCTAssertEqual(error, .AuthFailed(username: "dave"))
        }

        XCTAssertTrue(mockClient.disconnectedSessionIDs.isEmpty)
        XCTAssertTrue(bridge.allSessions.isEmpty)
    }

    func testConcurrentConnectIsRejectedWhileFirstConnectIsInProgress() async throws {
        let connectStarted = expectation(description: "first connect started")
        let connectGate = AsyncTestGate()
        let mockClient = MockDockBridgeClient(
            connectResult: .success(42),
            initialDirectoryResult: .success("/home/user"),
            connectStarted: { connectStarted.fulfill() },
            connectGate: connectGate
        )
        let bridge = try makeBridgeWithMockClient(mockClient)
        let firstProfile = ConnectionProfile(name: "First", host: "first.example.com", port: 22, username: "alice")
        let secondProfile = ConnectionProfile(name: "Second", host: "second.example.com", port: 22, username: "bob")

        let firstConnect = Task {
            try await bridge.connectToNewSession(profile: firstProfile, password: nil, passphrase: nil)
        }
        await fulfillment(of: [connectStarted], timeout: 1)
        XCTAssertEqual(mockClient.connectCallCount, 1)

        do {
            try await bridge.connectToNewSession(profile: secondProfile, password: nil, passphrase: nil)
            XCTFail("Expected the overlapping connection to be rejected")
        } catch let error as DockBridgeError {
            guard case let .Other(message) = error else {
                XCTFail("Unexpected connection error: \(error)")
                return
            }
            XCTAssertTrue(message.contains("already in progress"), message)
        }

        connectGate.open()
        let session = try await firstConnect.value
        XCTAssertEqual(session.sessionId, 42)
        XCTAssertEqual(mockClient.connectCallCount, 1)
        try await bridge.disconnect(session: session)
    }

    private func makeBridgeWithMockClient(_ mockClient: MockDockBridgeClient) throws -> RustBridgeService {
        let suiteName = "RustBridgeServiceSessionTests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        addTeardownBlock { defaults.removePersistentDomain(forName: suiteName) }
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent(suiteName, isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        addTeardownBlock { try FileManager.default.removeItem(at: directory) }
        return RustBridgeService(
            settings: AppSettingsService(defaults: defaults),
            hostKeyStore: HostKeyStore(baseDirectory: directory),
            clientFactory: { _, _, _, _ in mockClient }
        )
    }
}

final class AsyncTestGate: @unchecked Sendable {
    private let lock = NSLock()
    private var isOpen = false
    private var continuations: [CheckedContinuation<Void, Never>] = []

    func wait() async {
        await withCheckedContinuation { continuation in
            lock.lock()
            if isOpen {
                lock.unlock()
                continuation.resume()
            } else {
                continuations.append(continuation)
                lock.unlock()
            }
        }
    }

    func open() {
        lock.lock()
        isOpen = true
        let waiting = continuations
        continuations.removeAll()
        lock.unlock()
        waiting.forEach { $0.resume() }
    }
}

final class MockDockBridgeClient: DockBridgeClientProtocol, @unchecked Sendable {
    private let lock = NSLock()
    private let connectResult: Result<UInt64, Error>
    private let initialDirectoryResult: Result<String, Error>
    private let disconnectError: Error?
    private let cancelTransferError: Error?
    private let deleteEntryError: Error?
    private let endpointOverride: TransferEndpointRecord?
    private var _disconnectedSessionIDs: [UInt64] = []
    private var _transferQueueMainThreadFlags: [Bool] = []
    private var _cancelTransferMainThreadFlags: [Bool] = []
    private var _statPaths: [String] = []
    private var _statFollowSymlinks: [Bool] = []
    private var _fileDeletePaths: [String] = []
    private var _entryDeleteCalls: [(sessionId: UInt64, remotePath: String, recursive: Bool)] = []
    private var _connectCallCount = 0
    private var _connectProfiles: [ConnectionProfileRecord] = []
    private var _connectedProfiles: [UInt64: ConnectionProfileRecord] = [:]
    private let statResults: [String: RemoteFileRecord]
    private let connectDelay: Duration?
    private let connectStarted: (() -> Void)?
    private let connectGate: AsyncTestGate?

    var disconnectedSessionIDs: [UInt64] {
        lock.withLock { _disconnectedSessionIDs }
    }

    var transferQueueMainThreadFlags: [Bool] {
        lock.withLock { _transferQueueMainThreadFlags }
    }

    var cancelTransferMainThreadFlags: [Bool] {
        lock.withLock { _cancelTransferMainThreadFlags }
    }

    var statPaths: [String] {
        lock.withLock { _statPaths }
    }

    var statFollowSymlinks: [Bool] {
        lock.withLock { _statFollowSymlinks }
    }

    var fileDeletePaths: [String] {
        lock.withLock { _fileDeletePaths }
    }

    var entryDeleteCalls: [(sessionId: UInt64, remotePath: String, recursive: Bool)] {
        lock.withLock { _entryDeleteCalls }
    }

    var connectCallCount: Int {
        lock.withLock { _connectCallCount }
    }

    var connectProfiles: [ConnectionProfileRecord] {
        lock.withLock { _connectProfiles }
    }

    init(
        connectResult: Result<UInt64, Error>,
        initialDirectoryResult: Result<String, Error>,
        disconnectError: Error? = nil,
        cancelTransferError: Error? = nil,
        deleteEntryError: Error? = nil,
        endpointOverride: TransferEndpointRecord? = nil,
        statResults: [String: RemoteFileRecord] = [:],
        connectDelay: Duration? = nil,
        connectStarted: (() -> Void)? = nil,
        connectGate: AsyncTestGate? = nil
    ) {
        self.connectResult = connectResult
        self.initialDirectoryResult = initialDirectoryResult
        self.disconnectError = disconnectError
        self.cancelTransferError = cancelTransferError
        self.deleteEntryError = deleteEntryError
        self.endpointOverride = endpointOverride
        self.statResults = statResults
        self.connectDelay = connectDelay
        self.connectStarted = connectStarted
        self.connectGate = connectGate
    }

    func connect(profile: ConnectionProfileRecord) async throws -> UInt64 {
        lock.withLock {
            _connectCallCount += 1
            _connectProfiles.append(profile)
        }
        connectStarted?()
        if let connectGate {
            await connectGate.wait()
        } else if let connectDelay {
            try await Task.sleep(for: connectDelay)
        }
        let sessionId = try connectResult.get()
        lock.withLock { _connectedProfiles[sessionId] = profile }
        return sessionId
    }

    func sessionEndpoint(sessionId: UInt64) async throws -> TransferEndpointRecord {
        guard let profile = lock.withLock({ _connectedProfiles[sessionId] }) else {
            throw DockBridgeError.Other(message: "session not found")
        }
        if let endpointOverride {
            return endpointOverride
        }
        return TransferEndpointRecord(
            host: profile.host.lowercased(),
            port: profile.port,
            username: profile.username
        )
    }

    func disconnect(sessionId: UInt64) async throws {
        lock.withLock { _disconnectedSessionIDs.append(sessionId) }
        if let disconnectError {
            throw disconnectError
        }
    }

    func getInitialDirectory(sessionId: UInt64) async throws -> String {
        try initialDirectoryResult.get()
    }

    func cancelTransfer(taskId: UInt64) throws {
        lock.withLock { _cancelTransferMainThreadFlags.append(Thread.isMainThread) }
        if let cancelTransferError {
            throw cancelTransferError
        }
    }
    func clearAllTransfers() throws {}
    func clearCompletedTransfers() {}
    func createDirectory(sessionId: UInt64, remotePath: String) async throws {}
    func delete(sessionId: UInt64, remotePath: String) async throws {
        lock.withLock { _fileDeletePaths.append(remotePath) }
    }

    func deleteEntry(sessionId: UInt64, remotePath: String, recursive: Bool) async throws -> UInt64 {
        lock.withLock { _entryDeleteCalls.append((sessionId, remotePath, recursive)) }
        if let deleteEntryError {
            throw deleteEntryError
        }
        return 1
    }
    func download(sessionId: UInt64, remotePath: String, localPath: String, overwritePolicy: TransferOverwritePolicyRecord) async throws {}
    func downloadEntry(sessionId: UInt64, remotePath: String, localDirectory: String, overwritePolicy: TransferOverwritePolicyRecord) async throws {}
    func getTransferQueue() -> [TransferTaskRecord] {
        lock.withLock { _transferQueueMainThreadFlags.append(Thread.isMainThread) }
        return []
    }
    func knownHostsEntries() -> [KnownHostEntryRecord] { [] }
    func knownHostsRemove(host: String, port: UInt16) throws -> Bool { false }
    func knownHostsRepairPermissions() throws {}
    func knownHostsReset(backup: Bool) throws {}
    func knownHostsStatus() -> KnownHostsStatusRecord { .available }
    func listDirectory(sessionId: UInt64, path: String) async throws -> [RemoteFileRecord] { [] }
    func readLink(sessionId: UInt64, path: String) async throws -> String { "" }
    func remotePathExists(sessionId: UInt64, path: String) async throws -> Bool { false }
    func rename(sessionId: UInt64, from: String, to: String) async throws {}
    func renameNoOverwrite(sessionId: UInt64, from: String, to: String) async throws {}
    func retryTransfer(sessionId: UInt64, taskId: UInt64) async throws {}
    func setPermissions(sessionId: UInt64, path: String, mode: UInt32) async throws {}
    func stat(sessionId: UInt64, path: String, followSymlinks: Bool) async throws -> RemoteFileRecord {
        lock.withLock {
            _statPaths.append(path)
            _statFollowSymlinks.append(followSymlinks)
        }
        if let result = statResults[path] {
            return result
        }
        throw DockBridgeError.Other(message: "not implemented")
    }
    func upload(sessionId: UInt64, localPath: String, remotePath: String, overwritePolicy: TransferOverwritePolicyRecord) async throws {}
    func uploadEntry(sessionId: UInt64, localPath: String, remoteDirectory: String, overwritePolicy: TransferOverwritePolicyRecord) async throws {}
}
