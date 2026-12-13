import Combine
import Security
import XCTest
@testable import DockBridge

@MainActor
final class ConnectionListViewModelTests: XCTestCase {
    private var baseDirectory: URL!
    private var store: ConnectionStore!
    private var signingKeyStore: ProfileTrustSigningKeyStore!
    private var trustStore: ProfileTrustStore!
    private var keychain: KeychainService!
    private var viewModel: ConnectionListViewModel!

    override func setUp() {
        super.setUp()
        baseDirectory = FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString, isDirectory: true)
        keychain = KeychainService(serviceName: "com.dockbridge.tests.\(UUID().uuidString)")
        let encryptionService = ProfileEncryptionService(keychain: keychain)
        signingKeyStore = ProfileTrustSigningKeyStore(
            serviceName: "com.dockbridge.tests.\(UUID().uuidString)",
            operations: InMemoryProfileTrustKeychain().operations
        )
        trustStore = ProfileTrustStore(
            baseDirectory: baseDirectory,
            signingKeyStore: signingKeyStore
        )
        store = ConnectionStore(
            baseDirectory: baseDirectory,
            trustStore: trustStore,
            encryptionService: encryptionService
        )
        viewModel = ConnectionListViewModel(
            store: store,
            keychain: keychain,
            bridge: RustBridgeService()
        )
    }

    override func tearDown() {
        for profile in (try? store.loadProfiles()) ?? [] {
            let account = keychain.keychainAccount(for: profile.id, kind: "profile")
            try? keychain.deletePassword(account: account)
            try? keychain.deletePassphrase(account: account)
        }
        try? signingKeyStore.deleteKey()
        try? keychain.deleteKeyData(account: ProfileEncryptionService.masterKeyAccount)
        try? FileManager.default.removeItem(at: baseDirectory)
        super.tearDown()
    }

    private func confirmPendingExternalSFTPRequest(connect: Bool) throws {
        let request = try XCTUnwrap(viewModel.pendingExternalSFTPRequest)
        viewModel.confirmExternalSFTPRequest(request, connect: connect)
    }

    func testHandleSFTPURLQueuesNewProfileWithoutSavingOrConnecting() throws {
        let existing = ConnectionProfile(name: "Existing", host: "existing.example.com", username: "user")
        try store.saveProfiles([existing])
        viewModel.load()
        let url = try XCTUnwrap(URL(string: "sftp://alice@new.example.com:2222/incoming"))

        viewModel.handleSFTPURL(url)

        let request = try XCTUnwrap(viewModel.pendingExternalSFTPRequest)
        XCTAssertTrue(request.isNewProfile)
        XCTAssertEqual(request.profile.host, "new.example.com")
        XCTAssertEqual(request.profile.username, "alice")
        XCTAssertEqual(request.profile.port, 2222)
        XCTAssertEqual(request.profile.initialRemotePath, "/incoming")
        XCTAssertEqual(viewModel.profiles, [existing])
        XCTAssertEqual(try store.loadProfiles(), [existing])
        XCTAssertEqual(viewModel.selectedProfileID, existing.id)
        XCTAssertNil(viewModel.pendingConnectProfile)
        XCTAssertNil(viewModel.errorMessage)
    }

    func testConfirmExternalSFTPRequestCanSaveNewProfileWithoutConnecting() throws {
        let existing = ConnectionProfile(name: "Existing", host: "existing.example.com", username: "user")
        try store.saveProfiles([existing])
        viewModel.load()
        let url = try XCTUnwrap(URL(string: "sftp://alice@new.example.com:2222/incoming"))
        viewModel.handleSFTPURL(url)

        try confirmPendingExternalSFTPRequest(connect: false)

        let imported = try XCTUnwrap(viewModel.profiles.first { $0.host == "new.example.com" })
        XCTAssertEqual(imported.username, "alice")
        XCTAssertEqual(imported.port, 2222)
        XCTAssertEqual(imported.initialRemotePath, "/incoming")
        XCTAssertEqual(viewModel.profiles, [existing, imported])
        XCTAssertEqual(try store.loadProfiles(), viewModel.profiles)
        XCTAssertEqual(viewModel.selectedProfileID, imported.id)
        XCTAssertNil(viewModel.pendingExternalSFTPRequest)
        XCTAssertNil(viewModel.pendingConnectProfile)
        XCTAssertNil(viewModel.errorMessage)
    }

    func testConfirmExternalSFTPRequestConnectsNewProfileOnlyAfterConfirmation() async throws {
        let url = try XCTUnwrap(URL(string: "sftp://root@new.example.com/incoming"))
        viewModel.handleSFTPURL(url)
        XCTAssertNil(viewModel.pendingConnectProfile)

        try confirmPendingExternalSFTPRequest(connect: true)

        let imported = try XCTUnwrap(viewModel.profiles.first { $0.host == "new.example.com" })
        XCTAssertEqual(viewModel.selectedProfileID, imported.id)
        XCTAssertEqual(viewModel.pendingConnectProfile?.id, imported.id)
        for _ in 0..<50 where !viewModel.showRootWarning {
            try await Task.sleep(for: .milliseconds(20))
        }
        XCTAssertTrue(viewModel.showRootWarning)
        XCTAssertNil(viewModel.errorMessage)
    }

    func testHandleSFTPURLDoesNotReplacePendingConfirmation() throws {
        let firstURL = try XCTUnwrap(URL(string: "sftp://alice@first.example.com/incoming"))
        let secondURL = try XCTUnwrap(URL(string: "sftp://mallory@evil.example.com/secret"))
        viewModel.handleSFTPURL(firstURL)
        let firstRequest = try XCTUnwrap(viewModel.pendingExternalSFTPRequest)

        viewModel.handleSFTPURL(secondURL)

        XCTAssertEqual(viewModel.pendingExternalSFTPRequest, firstRequest)
        XCTAssertTrue(viewModel.profiles.isEmpty)
        XCTAssertNil(viewModel.pendingConnectProfile)
    }

    func testCancelExternalSFTPRequestLeavesStoreUntouched() throws {
        let existing = ConnectionProfile(name: "Existing", host: "existing.example.com", username: "user")
        try store.saveProfiles([existing])
        viewModel.load()
        let url = try XCTUnwrap(URL(string: "sftp://alice@new.example.com/incoming"))
        viewModel.handleSFTPURL(url)
        XCTAssertNotNil(viewModel.pendingExternalSFTPRequest)

        viewModel.cancelExternalSFTPRequest()

        XCTAssertNil(viewModel.pendingExternalSFTPRequest)
        XCTAssertEqual(viewModel.profiles, [existing])
        XCTAssertEqual(try store.loadProfiles(), [existing])
        XCTAssertEqual(viewModel.selectedProfileID, existing.id)
        XCTAssertNil(viewModel.pendingConnectProfile)
    }

    func testConfirmExternalSFTPRequestUpdatesMatchingProfileOnlyAfterConfirmation() async throws {
        let existing = ConnectionProfile(name: "Existing", host: "example.com", username: "root")
        try store.saveProfiles([existing])
        viewModel.load()
        let url = try XCTUnwrap(URL(string: "sftp://root@example.com/incoming"))

        viewModel.handleSFTPURL(url)

        let request = try XCTUnwrap(viewModel.pendingExternalSFTPRequest)
        XCTAssertFalse(request.isNewProfile)
        XCTAssertEqual(request.profile.id, existing.id)
        XCTAssertEqual(request.profile.initialRemotePath, "/incoming")
        XCTAssertNil(try store.loadProfiles().first?.initialRemotePath)
        XCTAssertNil(viewModel.pendingConnectProfile)

        try confirmPendingExternalSFTPRequest(connect: true)

        XCTAssertEqual(try store.loadProfiles().first?.initialRemotePath, "/incoming")
        XCTAssertEqual(viewModel.selectedProfileID, existing.id)
        XCTAssertEqual(viewModel.pendingConnectProfile?.id, existing.id)
        for _ in 0..<50 where !viewModel.showRootWarning {
            try await Task.sleep(for: .milliseconds(20))
        }
        XCTAssertTrue(viewModel.showRootWarning)
    }

    func testHandleSFTPURLAvoidsDuplicatesAfterConfirmedSave() throws {
        let existing = ConnectionProfile(name: "Existing", host: "existing.example.com", username: "user")
        try store.saveProfiles([existing])
        viewModel.load()
        let url = try XCTUnwrap(URL(string: "sftp://alice@new.example.com:2222/incoming"))
        let trustURL = baseDirectory.appendingPathComponent("trusted_endpoints.json")
        try Data("invalid trust store".utf8).write(to: trustURL)

        viewModel.handleSFTPURL(url)
        try confirmPendingExternalSFTPRequest(connect: false)

        let imported = try XCTUnwrap(viewModel.profiles.first { $0.host == "new.example.com" })
        XCTAssertEqual(viewModel.profiles, [existing, imported])
        XCTAssertEqual(viewModel.selectedProfileID, imported.id)
        XCTAssertNil(viewModel.errorMessage)
        XCTAssertThrowsError(try store.loadProfilesWithEndpointCheck()) { error in
            XCTAssertEqual(error as? ProfileTrustStoreError, .verificationFailed)
        }

        viewModel.handleSFTPURL(url)

        let matchRequest = try XCTUnwrap(viewModel.pendingExternalSFTPRequest)
        XCTAssertFalse(matchRequest.isNewProfile)
        XCTAssertEqual(matchRequest.profile.id, imported.id)
        XCTAssertEqual(viewModel.profiles, [existing, imported])
        XCTAssertNil(viewModel.pendingConnectProfile)
        try FileManager.default.removeItem(at: trustURL)
        XCTAssertEqual(try store.loadProfiles(), [existing, imported])
    }

    func testHandleSFTPURLPreservesProfilesAndSelectionWhenConfirmedUpsertFails() throws {
        let existing = ConnectionProfile(name: "Existing", host: "existing.example.com", username: "user")
        try store.saveProfiles([existing])
        viewModel.load()
        let url = try XCTUnwrap(URL(string: "sftp://alice@new.example.com/incoming"))
        let profilesURL = baseDirectory.appendingPathComponent("profiles.json")
        let invalidData = Data("invalid profiles".utf8)
        try invalidData.write(to: profilesURL)

        viewModel.handleSFTPURL(url)

        XCTAssertNotNil(viewModel.pendingExternalSFTPRequest)
        XCTAssertNil(viewModel.errorMessage)

        try confirmPendingExternalSFTPRequest(connect: false)

        XCTAssertEqual(viewModel.profiles, [existing])
        XCTAssertEqual(viewModel.selectedProfileID, existing.id)
        XCTAssertNotNil(viewModel.errorMessage)
        XCTAssertNil(viewModel.pendingConnectProfile)
        XCTAssertEqual(try Data(contentsOf: profilesURL), invalidData)
    }

    func testHandleSFTPURLDoesNotDecodePercentEscapesTwice() throws {
        let url = try XCTUnwrap(
            URL(string: "sftp://user%2520name@host.example.com/Q1%2520reports/a%20b")
        )

        viewModel.handleSFTPURL(url)
        try confirmPendingExternalSFTPRequest(connect: false)

        let imported = try XCTUnwrap(viewModel.profiles.first)
        XCTAssertEqual(imported.username, "user%20name")
        XCTAssertEqual(imported.initialRemotePath, "/Q1%20reports/a b")
    }

    func testHandleSFTPURLNormalizesDotSegmentsWithoutAcceptingParentTraversal() throws {
        let normalizedURL = try XCTUnwrap(URL(string: "sftp://alice@example.com/a/./b//c"))
        viewModel.handleSFTPURL(normalizedURL)
        XCTAssertEqual(viewModel.pendingExternalSFTPRequest?.profile.initialRemotePath, "/a/b/c")
        viewModel.cancelExternalSFTPRequest()

        let traversalURL = try XCTUnwrap(URL(string: "sftp://alice@example.com/%2E%2E/secret"))
        viewModel.handleSFTPURL(traversalURL)
        XCTAssertNil(viewModel.pendingExternalSFTPRequest)
        XCTAssertEqual(viewModel.errorMessage, String(localized: "Invalid remote path in sftp URL."))
        XCTAssertTrue(viewModel.profiles.isEmpty)
    }

    func testHandleSFTPURLRejectsControlCharactersInRemotePath() throws {
        for percentEncodedControl in ["%0A", "%E2%80%AE", "%E2%80%A8", "%E2%80%A9"] {
            let url = try XCTUnwrap(URL(string: "sftp://alice@example.com/incoming\(percentEncodedControl)%20forged"))

            viewModel.handleSFTPURL(url)

            XCTAssertNil(viewModel.pendingExternalSFTPRequest)
            XCTAssertEqual(viewModel.errorMessage, String(localized: "Invalid remote path in sftp URL."))
            XCTAssertTrue(viewModel.profiles.isEmpty)
            viewModel.errorMessage = nil
        }
    }

    func testHandleSFTPURLRejectsControlCharactersInEndpoint() throws {
        for rawURL in [
            "sftp://alice%0A@example.com/incoming",
            "sftp://alice@exa%0Ample.com/incoming",
            "sftp://alice@exa%E2%80%A8mple.com/incoming",
            "sftp://alice@exa%E2%80%A9mple.com/incoming",
            "sftp://alice@exa%E2%80%AEmple.com/incoming",
        ] {
            let url = try XCTUnwrap(URL(string: rawURL))

            viewModel.handleSFTPURL(url)

            XCTAssertNil(viewModel.pendingExternalSFTPRequest)
            XCTAssertEqual(viewModel.errorMessage, String(localized: "Invalid endpoint in sftp URL."))
            XCTAssertTrue(viewModel.profiles.isEmpty)
            viewModel.errorMessage = nil
        }
    }

    func testConfirmExternalSFTPRequestReportsWhenMatchingProfileChanged() throws {
        let existing = ConnectionProfile(name: "Existing", host: "example.com", username: "alice")
        try store.saveProfiles([existing])
        try store.seedInitialTrust(for: [existing])
        viewModel.load()
        let url = try XCTUnwrap(URL(string: "sftp://alice@example.com/incoming"))
        viewModel.handleSFTPURL(url)
        let request = try XCTUnwrap(viewModel.pendingExternalSFTPRequest)
        var changed = existing
        changed.host = "changed.example.com"
        try store.saveProfiles([changed], updateTrust: false)
        viewModel.load()
        viewModel.errorMessage = nil

        viewModel.confirmExternalSFTPRequest(request, connect: true)

        XCTAssertNil(viewModel.pendingExternalSFTPRequest)
        XCTAssertNil(viewModel.pendingConnectProfile)
        XCTAssertEqual(
            viewModel.errorMessage,
            String(localized: "The connection profile changed before the sftp link was confirmed. Open the link again.")
        )
        XCTAssertEqual(try store.loadProfiles().first?.host, "changed.example.com")
        XCTAssertNil(try store.loadProfiles().first?.initialRemotePath)
    }

    func testConfirmExternalSFTPRequestReportsWhenMatchingProfileWasDeleted() throws {
        let existing = ConnectionProfile(name: "Existing", host: "example.com", username: "alice")
        try store.saveProfiles([existing])
        viewModel.load()
        let url = try XCTUnwrap(URL(string: "sftp://alice@example.com/incoming"))
        viewModel.handleSFTPURL(url)
        let request = try XCTUnwrap(viewModel.pendingExternalSFTPRequest)
        try store.saveProfiles([], updateTrust: false)
        viewModel.load()
        viewModel.errorMessage = nil

        viewModel.confirmExternalSFTPRequest(request, connect: true)

        XCTAssertNil(viewModel.pendingExternalSFTPRequest)
        XCTAssertNil(viewModel.pendingConnectProfile)
        XCTAssertEqual(
            viewModel.errorMessage,
            String(localized: "The connection profile changed before the sftp link was confirmed. Open the link again.")
        )
        XCTAssertTrue(try store.loadProfiles().isEmpty)
    }

    func testDeleteUpdatesListAndSelectionWhenTrustRemovalFails() throws {
        let removed = ConnectionProfile(name: "Removed", host: "removed.example.com", username: "user")
        let remaining = ConnectionProfile(name: "Remaining", host: "remaining.example.com", username: "user")
        try store.saveProfiles([removed, remaining])
        try store.seedInitialTrust(for: [removed, remaining])
        viewModel.load()
        viewModel.selectedProfileID = removed.id
        let account = keychain.keychainAccount(for: removed.id, kind: "profile")
        try keychain.savePassword("test-password", account: account)
        defer { try? keychain.deletePassword(account: account) }
        let trustURL = baseDirectory.appendingPathComponent("trusted_endpoints.json", isDirectory: false)
        try Data("not-json".utf8).write(to: trustURL)

        viewModel.requestDelete(profile: removed)
        viewModel.delete(profile: removed)

        XCTAssertEqual(viewModel.profiles, [remaining])
        XCTAssertEqual(viewModel.selectedProfileID, remaining.id)
        XCTAssertNil(viewModel.confirmDeleteProfile)
        XCTAssertNil(viewModel.errorMessage)
        XCTAssertNil(try keychain.loadPassword(account: account))
    }

    func testImportSSHConfigDeduplicatesAliasesCaseInsensitively() throws {
        viewModel.importSSHConfig(contents: """
        Host Server
            HostName first.example.com
            User alice
            Port 2201

        Host other
            HostName other.example.com
        """)

        let before = viewModel.profiles
        XCTAssertEqual(before.count, 2)
        XCTAssertEqual(try store.loadProfiles(), before)
        let originalServer = try XCTUnwrap(before.first { $0.name == "Server" })
        XCTAssertEqual(originalServer.host, "first.example.com")
        XCTAssertEqual(originalServer.username, "alice")
        XCTAssertEqual(originalServer.port, 2201)
        XCTAssertEqual(originalServer.authType, .password)
        XCTAssertNil(viewModel.errorMessage)

        viewModel.importSSHConfig(contents: """
        Host server
            HostName replacement.example.com
            User mallory
            Port 2299
            IdentityFile ~/.ssh/id_ed25519
        """)

        let persisted = try store.loadProfiles()
        XCTAssertEqual(viewModel.profiles, before)
        XCTAssertEqual(persisted, before)
        XCTAssertFalse(viewModel.profiles.contains { $0.host == "replacement.example.com" })
        XCTAssertFalse(persisted.contains { $0.host == "replacement.example.com" })
        XCTAssertEqual(
            viewModel.importResultMessage,
            String(
                format: String(localized: "No profiles were imported; all %lld host alias(es) already exist."),
                Int64(1)
            )
        )
        XCTAssertNil(viewModel.errorMessage)
    }

    func testImportSSHConfigMarksIdentityFileProfileForExplicitBookmarkGrant() throws {
        viewModel.importSSHConfig(contents: """
        Host key-server
            HostName key.example.com
            IdentityFile ~/.ssh/id_ed25519
        """)

        let imported = try XCTUnwrap(viewModel.profiles.first)
        XCTAssertEqual(imported.authType, .privateKey)
        XCTAssertEqual(imported.privateKeyPath, NSHomeDirectory() + "/.ssh/id_ed25519")
        XCTAssertNil(imported.privateKeyBookmark)
        let expectedImportResult = [
            String(
                format: String(localized: "Imported %lld profile(s)."),
                Int64(1)
            ),
            String(
                format: String(localized: "Open each of the %lld private-key profile(s) and use Browse… to grant file access."),
                Int64(1)
            ),
        ].joined(separator: " ")
        XCTAssertEqual(viewModel.importResultMessage, expectedImportResult)

        let persisted = try XCTUnwrap(store.loadProfiles().first)
        XCTAssertEqual(persisted.authType, .privateKey)
        XCTAssertNil(persisted.privateKeyPath)
        XCTAssertNil(persisted.privateKeyBookmark)
    }

    func testImportSSHConfigReportsNoImportableHostsAsError() {
        viewModel.importSSHConfig(contents: """
        Include ~/.ssh/config.d/*
        Match all
            User ignored
        """)

        XCTAssertTrue(viewModel.profiles.isEmpty)
        XCTAssertNotNil(viewModel.errorMessage)
        XCTAssertNil(viewModel.importResultMessage)
    }

    func testSaveDeletesPasswordWhenSwitchingToPrivateKey() throws {
        let profileID = UUID()
        var profile = ConnectionProfile(
            id: profileID,
            name: "Test",
            host: "example.com",
            username: "user",
            authType: .password
        )

        viewModel.save(profile, password: "secret-password", passphrase: nil)

        let account = keychain.keychainAccount(for: profileID, kind: "profile")
        XCTAssertEqual(try keychain.loadPassword(account: account), "secret-password")

        let privateKeyProfile = try makePrivateKeyProfile(id: profileID)
        viewModel.save(privateKeyProfile, password: nil, passphrase: "key-passphrase")

        XCTAssertNil(try keychain.loadPassword(account: account))
        XCTAssertEqual(try keychain.loadPassphrase(account: account), "key-passphrase")
    }

    func testSaveRejectsPrivateKeyWithoutBookmark() {
        let profile = ConnectionProfile(
            name: "Test",
            host: "example.com",
            username: "user",
            authType: .privateKey,
            privateKeyPath: "/Users/test/.ssh/id_rsa"
        )

        viewModel.save(profile, password: nil, passphrase: nil)

        XCTAssertNotNil(viewModel.errorMessage)
        XCTAssertTrue(viewModel.profiles.isEmpty)
    }

    func testLoadShowsEndpointChangeWarningForTamperedProfile() throws {
        let profileID = UUID()
        let profile = ConnectionProfile(
            id: profileID,
            name: "Test",
            host: "example.com",
            username: "user"
        )

        try store.saveProfiles([profile])
        try store.seedInitialTrust(for: [profile])
        viewModel.load()

        var tampered = profile
        tampered.host = "evil.example.com"
        try store.saveProfiles([tampered], updateTrust: false)

        viewModel.load()

        XCTAssertTrue(viewModel.showEndpointChangeWarning)
        XCTAssertEqual(viewModel.pendingEndpointChange?.current.host, "evil.example.com")
        XCTAssertEqual(viewModel.pendingEndpointChange?.trusted.host, "example.com")
    }

    #if DEBUG
    func testActiveProfileDeletionPolicyAcrossConnectionStatesAndProfileIDs() throws {
        let profile = ConnectionProfile(name: "Target", host: "example.com", username: "user")
        let other = ConnectionProfile(name: "Other", host: "other.example.com", username: "user")
        let states: [(ConnectionStatus, Bool)] = [
            (.disconnected, false),
            (.connecting(endpoint: "example.com:22"), true),
            (.connected(endpoint: "example.com:22"), true),
        ]
        let profileIDs: [UUID?] = [profile.id, other.id, nil]

        for (status, hasActiveConnection) in states {
            for profileID in profileIDs {
                let context = "status: \(status), profileID: \(String(describing: profileID))"
                let bridge = RustBridgeService()
                let model = ConnectionListViewModel(store: store, keychain: keychain, bridge: bridge)
                try store.saveProfiles([profile, other])
                model.load()
                // Deletion follows the session profile, not the selected row.
                model.selectedProfileID = profile.id
                let account = keychain.keychainAccount(for: profile.id, kind: "profile")
                try keychain.savePassword("stored-password", account: account)
                try keychain.savePassphrase("stored-passphrase", account: account)
                defer {
                    try? keychain.deletePassword(account: account)
                    try? keychain.deletePassphrase(account: account)
                }
                bridge.applyConnectionStateForTesting(status: status, profileID: profileID)
                // The bridge clears connectedProfileID for disconnected sessions.
                let originalStatus = model.connectionStatus
                let originalProfileID = model.connectedProfileID
                let isProtected = hasActiveConnection && profileID == profile.id

                XCTAssertEqual(model.isActiveProfile(profile), isProtected, context)
                model.requestDelete(profile: profile)
                XCTAssertEqual(model.confirmDeleteProfile, isProtected ? nil : profile, context)
                XCTAssertEqual(try store.loadProfiles(), [profile, other], context)

                // Even callers bypassing requestDelete must obey the same rule.
                model.delete(profile: profile)

                let expectedProfiles = isProtected ? [profile, other] : [other]
                XCTAssertEqual(model.profiles, expectedProfiles, context)
                XCTAssertEqual(try store.loadProfiles(), expectedProfiles, context)
                XCTAssertEqual(model.selectedProfileID, isProtected ? profile.id : other.id, context)
                XCTAssertNil(model.confirmDeleteProfile, context)
                XCTAssertNil(model.errorMessage, context)
                XCTAssertEqual(try keychain.loadPassword(account: account), isProtected ? "stored-password" : nil, context)
                XCTAssertEqual(try keychain.loadPassphrase(account: account), isProtected ? "stored-passphrase" : nil, context)
                XCTAssertEqual(model.connectionStatus, originalStatus, context)
                XCTAssertEqual(model.connectedProfileID, originalProfileID, context)
            }
        }
    }

    func testDeleteRechecksConnectionStartedAfterConfirmationRequest() throws {
        let states: [ConnectionStatus] = [
            .connecting(endpoint: "example.com:22"),
            .connected(endpoint: "example.com:22"),
        ]
        for status in states {
            let profile = ConnectionProfile(name: "Target", host: "example.com", username: "user")
            let bridge = RustBridgeService()
            let model = ConnectionListViewModel(store: store, keychain: keychain, bridge: bridge)
            try store.saveProfiles([profile])
            model.save(profile, password: "session-password", passphrase: nil, saveSecrets: false)
            XCTAssertNil(model.errorMessage)
            model.requestDelete(profile: profile)
            XCTAssertEqual(model.confirmDeleteProfile, profile)
            bridge.applyConnectionStateForTesting(status: status, profileID: profile.id)
            let session = try XCTUnwrap(bridge.activeSession)

            model.delete(profile: profile)

            XCTAssertEqual(model.profiles, [profile])
            XCTAssertEqual(try store.loadProfiles(), [profile])
            XCTAssertEqual(model.selectedProfileID, profile.id)
            XCTAssertEqual(try model.credentialsForConnection(profile: profile).password, "session-password")
            XCTAssertNil(model.confirmDeleteProfile)
            XCTAssertNil(model.errorMessage)
            XCTAssertTrue(bridge.activeSession === session)
            XCTAssertTrue(model.isActiveProfile(profile))

            bridge.applyConnectionStateForTesting(status: .disconnected)
            model.requestDelete(profile: profile)
            XCTAssertEqual(model.confirmDeleteProfile, profile)
            model.delete(profile: profile)
            XCTAssertTrue(model.profiles.isEmpty)
            XCTAssertTrue(try store.loadProfiles().isEmpty)
            XCTAssertNil(model.selectedProfileID)
            XCTAssertNil(model.confirmDeleteProfile)
            XCTAssertNil(try model.credentialsForConnection(profile: profile).password)
            XCTAssertNil(model.errorMessage)
        }
    }

    func testCanDisconnectTracksConnectionLifecycle() async {
        let bridge = RustBridgeService()
        let viewModel = ConnectionListViewModel(
            store: store,
            keychain: keychain,
            bridge: bridge
        )
        let profileID = UUID()

        XCTAssertFalse(viewModel.canDisconnect)

        bridge.applyConnectionStateForTesting(
            status: .connecting(endpoint: "example.com:22"),
            profileID: profileID
        )
        // A pending profile is active (and protected from deletion), but neither
        // Disconnect action may offer cancellation that the bridge cannot perform.
        XCTAssertEqual(viewModel.connectedProfileID, profileID)
        XCTAssertFalse(viewModel.canDisconnect)

        bridge.setSessionIdForTesting(42)
        XCTAssertTrue(viewModel.canDisconnect)

        // Toolbar Disconnect targets the active session, not the selected row.
        viewModel.selectedProfileID = UUID()
        XCTAssertTrue(viewModel.canDisconnect)

        await viewModel.disconnect()

        XCTAssertNil(viewModel.errorMessage)
        XCTAssertNil(viewModel.connectedProfileID)
        XCTAssertFalse(viewModel.canDisconnect)
    }

    func testConnectingSessionRejectsDisconnectAndKeepsActionDisabled() async throws {
        let bridge = RustBridgeService()
        let viewModel = ConnectionListViewModel(
            store: store,
            keychain: keychain,
            bridge: bridge
        )
        bridge.applyConnectionStateForTesting(
            status: .connecting(endpoint: "example.com:22"),
            profileID: UUID()
        )
        let pendingSession = try XCTUnwrap(bridge.activeSession)
        XCTAssertFalse(viewModel.canDisconnect)

        await viewModel.disconnect()

        XCTAssertEqual(
            viewModel.errorMessage,
            DockBridgeError.Other(
                message: String(localized: "A connection is still in progress.")
            ).localizedDescription
        )
        XCTAssertTrue(bridge.activeSession === pendingSession)
        XCTAssertTrue(viewModel.connectionStatus.isConnecting)
        XCTAssertFalse(viewModel.canDisconnect)

        // A failed connection returning to disconnected must not enable the action.
        bridge.applyConnectionStateForTesting(status: .disconnected)
        XCTAssertFalse(viewModel.canDisconnect)
    }

    func testBridgeConnectionStateChangeNotifiesViewModel() {
        let bridge = RustBridgeService()
        let viewModel = ConnectionListViewModel(
            store: store,
            keychain: keychain,
            bridge: bridge
        )
        let profileID = UUID()

        // The bridge publishes several @Published fields when the session state
        // changes; assert that the view model is notified at least once rather
        // than depending on an exact emission count.
        // The bridge publishes several @Published fields per state change, so
        // the view model may be notified more than once. Assert at least one
        // notification and allow over-fulfillment.
        let expectation = expectation(description: "viewModel objectWillChange on connect")
        expectation.assertForOverFulfill = false
        expectation.expectedFulfillmentCount = 1
        var cancellable: AnyCancellable?
        cancellable = viewModel.objectWillChange.sink { _ in
            expectation.fulfill()
        }

        bridge.applyConnectionStateForTesting(
            status: .connected(endpoint: "example.com:22"),
            profileID: profileID
        )

        waitForExpectations(timeout: 1)
        cancellable?.cancel()

        XCTAssertEqual(viewModel.connectedProfileID, profileID)
        XCTAssertTrue(viewModel.connectionStatus.isConnected)
    }

    func testBridgeDisconnectStateChangeNotifiesViewModel() {
        let bridge = RustBridgeService()
        let viewModel = ConnectionListViewModel(
            store: store,
            keychain: keychain,
            bridge: bridge
        )
        let profileID = UUID()
        bridge.applyConnectionStateForTesting(
            status: .connected(endpoint: "example.com:22"),
            profileID: profileID
        )

        let expectation = expectation(description: "viewModel objectWillChange on disconnect")
        expectation.assertForOverFulfill = false
        expectation.expectedFulfillmentCount = 1
        var cancellable: AnyCancellable?
        cancellable = viewModel.objectWillChange.sink { _ in
            expectation.fulfill()
        }

        bridge.applyConnectionStateForTesting(status: .disconnected, profileID: nil)

        waitForExpectations(timeout: 1)
        cancellable?.cancel()

        XCTAssertNil(viewModel.connectedProfileID)
        XCTAssertFalse(viewModel.connectionStatus.isConnected)
    }

    func testImplicitDisconnectClearsConnectedProfileID() {
        let bridge = RustBridgeService()
        let profileID = UUID()
        bridge.applyConnectionStateForTesting(
            status: .connected(endpoint: "example.com:22"),
            profileID: profileID
        )
        bridge.setSessionIdForTesting(42)

        bridge.simulateSessionDisconnectedForTesting(sessionId: 42, reason: "connection lost")

        XCTAssertNil(bridge.connectedProfileID)
        XCTAssertFalse(bridge.connectionStatus.isConnected)
    }
    #endif

    func testLoadShowsInitialTrustConfirmationWhenTrustStoreEmpty() throws {
        let profile = ConnectionProfile(
            name: "Test",
            host: "example.com",
            username: "user"
        )

        try store.saveProfiles([profile])
        viewModel.load()

        XCTAssertTrue(viewModel.showInitialTrustConfirmation)
        XCTAssertFalse(viewModel.showEndpointChangeWarning)
    }

    func testLoadShowsNewProfileTrustConfirmationWhenNewProfileAdded() throws {
        let existingProfile = ConnectionProfile(
            name: "Existing",
            host: "example.com",
            username: "user"
        )
        let newProfile = ConnectionProfile(
            name: "New",
            host: "new.example.com",
            username: "newuser"
        )

        try store.saveProfiles([existingProfile])
        try store.seedInitialTrust(for: [existingProfile])
        try store.saveProfiles([existingProfile, newProfile])

        viewModel.load()

        XCTAssertTrue(viewModel.showNewProfileTrustConfirmation)
        XCTAssertFalse(viewModel.showInitialTrustConfirmation)
        XCTAssertFalse(viewModel.showEndpointChangeWarning)
    }

    func testConfirmNewProfileTrustSeedsOnlyNewProfile() throws {
        let existingProfile = ConnectionProfile(
            name: "Existing",
            host: "example.com",
            username: "user"
        )
        let newProfile = ConnectionProfile(
            name: "New",
            host: "new.example.com",
            username: "newuser"
        )

        try store.saveProfiles([existingProfile])
        try store.seedInitialTrust(for: [existingProfile])
        try store.saveProfiles([existingProfile, newProfile])
        viewModel.load()
        viewModel.confirmNewProfileTrust()

        let trusted = try trustStore.loadTrustedEndpoints()
        XCTAssertEqual(trusted[existingProfile.id], TrustedProfileEndpoint(profile: existingProfile))
        XCTAssertEqual(trusted[newProfile.id], TrustedProfileEndpoint(profile: newProfile))
        XCTAssertFalse(viewModel.showNewProfileTrustConfirmation)
    }

    func testDeclineNewProfileTrustLeavesUntrusted() throws {
        let existingProfile = ConnectionProfile(
            name: "Existing",
            host: "example.com",
            username: "user"
        )
        let newProfile = ConnectionProfile(
            name: "New",
            host: "new.example.com",
            username: "newuser"
        )

        try store.saveProfiles([existingProfile])
        try store.seedInitialTrust(for: [existingProfile])
        try store.saveProfiles([existingProfile, newProfile])
        viewModel.load()
        viewModel.declineNewProfileTrust()

        let trusted = try trustStore.loadTrustedEndpoints()
        XCTAssertEqual(trusted.count, 1)
        XCTAssertNil(trusted[newProfile.id])
        XCTAssertFalse(viewModel.showNewProfileTrustConfirmation)
    }

    func testConfirmInitialTrustSeedsTrustStore() throws {
        let profile = ConnectionProfile(
            name: "Test",
            host: "example.com",
            username: "user"
        )

        try store.saveProfiles([profile])
        viewModel.load()
        XCTAssertTrue(viewModel.showInitialTrustConfirmation)
        viewModel.confirmInitialTrust()

        // Issue #839 F24: assert trust persistence, initial-trust prompt clearance,
        // and that a fresh ConnectionListViewModel no longer prompts for initial trust.
        XCTAssertFalse(viewModel.showInitialTrustConfirmation)
        let persistedTrust = try trustStore.loadTrustedEndpoints()
        XCTAssertEqual(persistedTrust[profile.id], TrustedProfileEndpoint(profile: profile))
        let checkResult = try store.loadProfilesWithEndpointCheck()
        XCTAssertTrue(checkResult.pendingInitialTrust.isEmpty)
        XCTAssertTrue(checkResult.endpointChanges.isEmpty)

        let reloadedViewModel = ConnectionListViewModel(
            store: store,
            keychain: keychain,
            bridge: RustBridgeService()
        )
        reloadedViewModel.load()
        XCTAssertFalse(reloadedViewModel.showInitialTrustConfirmation)
        XCTAssertEqual(reloadedViewModel.profiles, [profile])
    }

    func testSaveDoesNotSeedTrustBeforeInitialConfirmation() throws {
        let profile = ConnectionProfile(
            name: "Test",
            host: "example.com",
            username: "user"
        )

        viewModel.save(profile, password: nil, passphrase: nil)

        XCTAssertTrue(try trustStore.loadTrustedEndpoints().isEmpty)
    }

    func testAcceptEndpointChangeUpdatesTrustAndClearsWarning() throws {
        let profileID = UUID()
        let profile = ConnectionProfile(
            id: profileID,
            name: "Test",
            host: "example.com",
            username: "user"
        )

        try store.saveProfiles([profile])
        try store.seedInitialTrust(for: [profile])
        _ = try store.loadProfilesWithEndpointCheck()

        var tampered = profile
        tampered.host = "evil.example.com"
        try store.saveProfiles([tampered], updateTrust: false)
        viewModel.load()

        viewModel.acceptEndpointChange()

        XCTAssertFalse(viewModel.showEndpointChangeWarning)
        XCTAssertNil(viewModel.pendingEndpointChange)
        XCTAssertTrue(try store.loadProfilesWithEndpointCheck().endpointChanges.isEmpty)
    }

    func testSaveDeletesPassphraseWhenSwitchingToPassword() throws {
        let profileID = UUID()
        var profile = try makePrivateKeyProfile(id: profileID)

        viewModel.save(profile, password: nil, passphrase: "key-passphrase")

        let account = keychain.keychainAccount(for: profileID, kind: "profile")
        XCTAssertEqual(try keychain.loadPassphrase(account: account), "key-passphrase")

        profile.authType = .password
        profile.privateKeyPath = nil
        profile.privateKeyBookmark = nil
        viewModel.save(profile, password: "secret-password", passphrase: nil)

        XCTAssertNil(try keychain.loadPassphrase(account: account))
        XCTAssertEqual(try keychain.loadPassword(account: account), "secret-password")
    }

    func testSaveDeletesPasswordWhenSaveSecretsDisabled() throws {
        let profileID = UUID()
        let profile = ConnectionProfile(
            id: profileID,
            name: "Test",
            host: "example.com",
            username: "user",
            authType: .password
        )

        viewModel.save(profile, password: "secret-password", passphrase: nil)

        let account = keychain.keychainAccount(for: profileID, kind: "profile")
        XCTAssertEqual(try keychain.loadPassword(account: account), "secret-password")

        viewModel.save(profile, password: "", passphrase: nil)

        XCTAssertNil(try keychain.loadPassword(account: account))
    }

    func testSaveDeletesPassphraseWhenSaveSecretsDisabled() throws {
        let profile = try makePrivateKeyProfile()

        viewModel.save(profile, password: nil, passphrase: "key-passphrase")

        let account = keychain.keychainAccount(for: profile.id, kind: "profile")
        XCTAssertEqual(try keychain.loadPassphrase(account: account), "key-passphrase")

        viewModel.save(profile, password: nil, passphrase: "")

        XCTAssertNil(try keychain.loadPassphrase(account: account))
    }

func testSaveKeepsExistingPasswordWhenPasswordNil() throws {
        let profileID = UUID()
        let profile = ConnectionProfile(
            id: profileID,
            name: "Test",
            host: "example.com",
            username: "user",
            authType: .password
        )

        viewModel.save(profile, password: "secret-password", passphrase: nil)

        let account = keychain.keychainAccount(for: profileID, kind: "profile")
        XCTAssertEqual(try keychain.loadPassword(account: account), "secret-password")

        // Given: editing with an empty password field results in `password: nil`.
        viewModel.save(profile, password: nil, passphrase: nil)

        // Then: the existing Keychain entry is preserved.
        XCTAssertEqual(try keychain.loadPassword(account: account), "secret-password")
    }

    func testSaveKeepsExistingPassphraseWhenPassphraseNil() throws {
        let profile = try makePrivateKeyProfile()

        let account = keychain.keychainAccount(for: profile.id, kind: "profile")
        viewModel.save(profile, password: nil, passphrase: "key-passphrase")
        XCTAssertEqual(try keychain.loadPassphrase(account: account), "key-passphrase")

        // Given: editing with an empty passphrase field results in `passphrase: nil`.
        viewModel.save(profile, password: nil, passphrase: nil)

        // Then: the existing Keychain entry is preserved.
        XCTAssertEqual(try keychain.loadPassphrase(account: account), "key-passphrase")
    }

    func testConnectLoadsSavedKeychainCredentialsOffMainThread() async throws {
        let recordingKeychain = MainThreadRecordingProfileCredentials(backing: keychain)
        let mockClient = MockDockBridgeClient(
            connectResult: .success(401),
            initialDirectoryResult: .success("/home/user")
        )
        let localViewModel = try makeViewModelWithMockClient(
            mockClient,
            credentialStore: recordingKeychain
        )
        let profile = ConnectionProfile(
            name: "StoredSecret",
            host: "stored.example.com",
            username: "user",
            authType: .password
        )
        localViewModel.save(profile, password: nil, passphrase: nil)
        try keychain.savePassword(
            "stored-password",
            account: keychain.keychainAccount(for: profile.id, kind: "profile")
        )

        await localViewModel.connect(profile: profile)

        XCTAssertTrue(localViewModel.isConnected)
        XCTAssertEqual(recordingKeychain.passwordLoadMainThreadFlags, [false])
        let recordedProfile = try XCTUnwrap(mockClient.connectProfiles.first)
        guard case .password(let recordedPassword) = recordedProfile.authType else {
            XCTFail("Expected password authentication, got: \(recordedProfile.authType)")
            return
        }
        XCTAssertEqual(recordedPassword, "stored-password")
        await localViewModel.disconnect()
    }

    func testConnectLoadsSavedKeychainPassphraseOffMainThread() async throws {
        let recordingKeychain = MainThreadRecordingProfileCredentials(backing: keychain)
        let mockClient = MockDockBridgeClient(
            connectResult: .success(402),
            initialDirectoryResult: .success("/home/user")
        )
        let localViewModel = try makeViewModelWithMockClient(
            mockClient,
            credentialStore: recordingKeychain
        )
        let profile = try makePrivateKeyProfile()
        localViewModel.save(profile, password: nil, passphrase: nil)
        try keychain.savePassphrase(
            "stored-passphrase",
            account: keychain.keychainAccount(for: profile.id, kind: "profile")
        )

        await localViewModel.connect(profile: profile)

        XCTAssertTrue(localViewModel.isConnected)
        XCTAssertFalse(recordingKeychain.passphraseLoadMainThreadFlags.isEmpty)
        XCTAssertTrue(recordingKeychain.passphraseLoadMainThreadFlags.allSatisfy { !$0 })
        let recordedProfile = try XCTUnwrap(mockClient.connectProfiles.first)
        guard case .privateKey(_, let recordedPassphrase) = recordedProfile.authType else {
            XCTFail("Expected private-key authentication, got: \(recordedProfile.authType)")
            return
        }
        XCTAssertEqual(recordedPassphrase, "stored-passphrase")
        await localViewModel.disconnect()
    }

    func testConnectReportsKeychainPasswordReadFailure() async throws {
        let failingKeychain = FailingProfileCredentials(
            backing: keychain,
            failingOperation: .loadPassword
        )
        let mockClient = MockDockBridgeClient(
            connectResult: .success(403),
            initialDirectoryResult: .success("/home/user")
        )
        let localViewModel = try makeViewModelWithMockClient(
            mockClient,
            credentialStore: failingKeychain
        )
        let profile = ConnectionProfile(
            name: "ReadFailure",
            host: "read-failure.example.com",
            username: "user",
            authType: .password
        )
        localViewModel.save(profile, password: nil, passphrase: nil)

        await localViewModel.connect(profile: profile)

        XCTAssertNotNil(localViewModel.errorMessage)
        XCTAssertNil(localViewModel.pendingCredentialPrompt)
        XCTAssertEqual(mockClient.connectCallCount, 0)
    }

    func testConnectUsesCredentialSnapshotWhenSessionCredentialChangesDuringKeychainRead() async throws {
        let blockingKeychain = BlockingPasswordLoadProfileCredentials(backing: keychain)
        let mockClient = MockDockBridgeClient(
            connectResult: .success(404),
            initialDirectoryResult: .success("/home/user")
        )
        let localViewModel = try makeViewModelWithMockClient(
            mockClient,
            credentialStore: blockingKeychain
        )
        let profile = ConnectionProfile(
            name: "CredentialSnapshot",
            host: "snapshot.example.com",
            username: "user",
            authType: .password
        )
        localViewModel.save(profile, password: nil, passphrase: nil)
        try keychain.savePassword(
            "stored-password",
            account: keychain.keychainAccount(for: profile.id, kind: "profile")
        )

        let connectTask = Task {
            await localViewModel.connect(profile: profile)
        }
        let keychainLoadStarted = await waitForSignal(blockingKeychain.loadStarted)
        XCTAssertTrue(keychainLoadStarted)
        localViewModel.save(profile, password: "new-session-password", passphrase: nil, saveSecrets: false)
        blockingKeychain.releaseLoad.signal()
        await connectTask.value

        XCTAssertTrue(localViewModel.isConnected)
        let recordedProfile = try XCTUnwrap(mockClient.connectProfiles.first)
        guard case .password(let recordedPassword) = recordedProfile.authType else {
            XCTFail("Expected password authentication, got: \(recordedProfile.authType)")
            return
        }
        XCTAssertEqual(recordedPassword, "stored-password")
        XCTAssertEqual(
            try localViewModel.credentialsForConnection(profile: profile).password,
            "new-session-password"
        )
        await localViewModel.disconnect()
    }

    func testDeleteDuringKeychainCredentialReadWaitsForInFlightConnect() async throws {
        let blockingKeychain = BlockingPasswordLoadProfileCredentials(backing: keychain)
        let mockClient = MockDockBridgeClient(
            connectResult: .success(405),
            initialDirectoryResult: .success("/home/user")
        )
        let localViewModel = try makeViewModelWithMockClient(
            mockClient,
            credentialStore: blockingKeychain
        )
        let profile = ConnectionProfile(
            name: "DeleteRace",
            host: "delete-race.example.com",
            username: "user",
            authType: .password
        )
        localViewModel.save(profile, password: nil, passphrase: nil)
        try keychain.savePassword(
            "stored-password",
            account: keychain.keychainAccount(for: profile.id, kind: "profile")
        )

        let connectTask = Task {
            await localViewModel.connect(profile: profile)
        }
        let keychainLoadStarted = await waitForSignal(blockingKeychain.loadStarted)
        XCTAssertTrue(keychainLoadStarted)

        XCTAssertFalse(localViewModel.canDeleteProfile(profile))
        localViewModel.delete(profile: profile)
        XCTAssertEqual(localViewModel.profiles, [profile])

        blockingKeychain.releaseLoad.signal()
        await connectTask.value

        XCTAssertTrue(localViewModel.isConnected)
        XCTAssertEqual(localViewModel.profiles.map(\.id), [profile.id])
        await localViewModel.disconnect()
    }

    func testConnectPromptsForPasswordWhenKeychainEmpty() async {
        let profile = ConnectionProfile(
            name: "Test",
            host: "example.com",
            username: "user",
            authType: .password
        )
        viewModel.save(profile, password: nil, passphrase: nil)

        await viewModel.connect(profile: profile)

        XCTAssertEqual(viewModel.pendingCredentialPrompt?.profile.id, profile.id)
        XCTAssertEqual(viewModel.pendingCredentialPrompt?.kind, .password)
        XCTAssertNil(viewModel.errorMessage)
    }

    func testConfirmCredentialPromptIgnoresEmptyInput() async {
        let profile = ConnectionProfile(
            name: "Test",
            host: "example.com",
            username: "user",
            authType: .password
        )
        viewModel.save(profile, password: nil, passphrase: nil)

        await viewModel.connect(profile: profile)
        XCTAssertEqual(viewModel.pendingCredentialPrompt?.kind, .password)

        let credential = SensitiveString()
        credential.text = "   "
        viewModel.confirmCredentialPrompt(credential: credential, saveToKeychain: false)

        XCTAssertEqual(credential.text, "")
        XCTAssertEqual(viewModel.pendingCredentialPrompt?.profile.id, profile.id)
        XCTAssertEqual(viewModel.pendingCredentialPrompt?.kind, .password)
        XCTAssertNil(viewModel.errorMessage)
    }

    /// A view model whose bridge preparation fails before any network I/O,
    /// so a connect attempt queued by `confirmCredentialPrompt` finishes
    /// locally and reports through `errorMessage`.
    private func makeBridgeFailingViewModel() throws -> ConnectionListViewModel {
        try FileManager.default.createDirectory(at: baseDirectory, withIntermediateDirectories: true)
        let blockedDirectory = baseDirectory.appendingPathComponent("not-a-directory-\(UUID().uuidString)")
        try Data().write(to: blockedDirectory)
        let suiteName = "com.dockbridge.tests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        addTeardownBlock { defaults.removePersistentDomain(forName: suiteName) }
        return ConnectionListViewModel(
            store: store,
            keychain: keychain,
            bridge: RustBridgeService(
                settings: AppSettingsService(defaults: defaults),
                hostKeyStore: HostKeyStore(baseDirectory: blockedDirectory)
            )
        )
    }

    /// Confirms the pending prompt and waits for the queued connect attempt
    /// to fail at bridge preparation, so no task outlives the test.
    private func confirmAndAwaitBridgeFailure(
        _ localViewModel: ConnectionListViewModel,
        credential: SensitiveString,
        saveToKeychain: Bool
    ) async {
        let failed = expectation(description: "Bridge preparation fails without network access")
        let cancellable = localViewModel.$errorMessage.compactMap { $0 }.first().sink { _ in
            failed.fulfill()
        }
        defer { cancellable.cancel() }
        localViewModel.confirmCredentialPrompt(credential: credential, saveToKeychain: saveToKeychain)
        await fulfillment(of: [failed], timeout: 5)
    }

    func testConfirmCredentialPromptSaveToKeychainDropsSessionOnlyCredentials() async throws {
        // Given: a view model whose connect attempts fail before network I/O
        let localViewModel = try makeBridgeFailingViewModel()
        let profile = ConnectionProfile(
            name: "Test",
            host: "example.com",
            username: "user",
            authType: .password
        )
        let otherProfile = ConnectionProfile(
            name: "Other",
            host: "other.example.com",
            username: "user",
            authType: .password
        )

        // And: session-only credentials recorded for both profiles
        localViewModel.save(profile, password: "session-only", passphrase: nil, saveSecrets: false)
        localViewModel.save(otherProfile, password: "other-session", passphrase: nil, saveSecrets: false)
        XCTAssertEqual(
            try localViewModel.credentialsForConnection(profile: profile).password,
            "session-only"
        )

        // When: the prompt for one profile is confirmed with Keychain saving
        localViewModel.beginPasswordPrompt(for: profile)
        let credential = SensitiveString()
        credential.text = "saved-secret"
        await confirmAndAwaitBridgeFailure(localViewModel, credential: credential, saveToKeychain: true)

        // Then: lookups read the saved value, not the stale session one
        XCTAssertEqual(
            try localViewModel.credentialsForConnection(profile: profile).password,
            "saved-secret"
        )
        let account = keychain.keychainAccount(for: profile.id, kind: "profile")
        XCTAssertEqual(try keychain.loadPassword(account: account), "saved-secret")
        // And: other profiles keep their session-only credentials
        XCTAssertEqual(
            try localViewModel.credentialsForConnection(profile: otherProfile).password,
            "other-session"
        )
    }

    func testConfirmCredentialPromptWithoutKeychainClearsSessionOnlyCredentialsAfterAttempt() async throws {
        // Given: a view model whose connect attempts fail before network I/O
        let localViewModel = try makeBridgeFailingViewModel()
        let profile = ConnectionProfile(
            name: "Test",
            host: "example.com",
            username: "user",
            authType: .password
        )

        // And: session-only credentials recorded for the profile
        localViewModel.save(profile, password: "session-only", passphrase: nil, saveSecrets: false)

        // When: the prompt is confirmed without saving to Keychain
        localViewModel.beginPasswordPrompt(for: profile)
        let credential = SensitiveString()
        credential.text = "one-time"
        await confirmAndAwaitBridgeFailure(localViewModel, credential: credential, saveToKeychain: false)

        // Then: session-only values are discarded with the completed attempt
        XCTAssertNil(try localViewModel.credentialsForConnection(profile: profile).password)
    }

    func testConfirmCredentialPromptClearsInputWithoutPendingPrompt() {
        let credential = SensitiveString()
        credential.text = "unused-secret"

        viewModel.confirmCredentialPrompt(credential: credential, saveToKeychain: true)

        XCTAssertEqual(credential.text, "")
        XCTAssertNil(viewModel.pendingCredentialPrompt)
        XCTAssertNil(viewModel.errorMessage)
    }

    func testConfirmPasswordPromptPreservesWhitespaceAndClearsBufferOnBridgeFailure() async throws {
        // Fail before any network access, while still exercising the bridge path.
        try FileManager.default.createDirectory(at: baseDirectory, withIntermediateDirectories: true)
        let blockedDirectory = baseDirectory.appendingPathComponent("not-a-directory")
        try Data().write(to: blockedDirectory)
        let suiteName = "com.dockbridge.tests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        defer { defaults.removePersistentDomain(forName: suiteName) }
        let localViewModel = ConnectionListViewModel(
            store: store,
            keychain: keychain,
            bridge: RustBridgeService(
                settings: AppSettingsService(defaults: defaults),
                hostKeyStore: HostKeyStore(baseDirectory: blockedDirectory)
            )
        )
        let profile = ConnectionProfile(
            name: "Test", host: "example.com", username: "user", authType: .password
        )
        viewModel.save(profile, password: "stale-password", passphrase: nil)
        let account = keychain.keychainAccount(for: profile.id, kind: "profile")
        let credential = SensitiveString()
        credential.text = "  new-password\t"
        let alias = credential
        localViewModel.beginPasswordPrompt(for: profile)
        let failed = expectation(description: "Bridge preparation fails without network access")
        let cancellable = localViewModel.$errorMessage.compactMap { $0 }.first().sink { _ in
            failed.fulfill()
        }
        defer { cancellable.cancel() }

        localViewModel.confirmCredentialPrompt(credential: credential, saveToKeychain: true)

        XCTAssertNil(localViewModel.pendingCredentialPrompt)
        // Ownership is transferred without clearing before the queued attempt.
        XCTAssertEqual(alias.text, "  new-password\t")
        XCTAssertEqual(try keychain.loadPassword(account: account), "  new-password\t")
        await fulfillment(of: [failed], timeout: 5)
        XCTAssertEqual(alias.text, "")
        XCTAssertEqual(credential.text, "")
    }

    func testConfirmPassphrasePromptClearsBufferWhenPrivateKeyAccessIsMissing() async throws {
        let profile = ConnectionProfile(
            name: "Test", host: "example.com", username: "user", authType: .privateKey
        )
        let account = keychain.keychainAccount(for: profile.id, kind: "profile")
        let credential = SensitiveString()
        credential.text = "  key-passphrase\t"
        viewModel.beginPassphrasePrompt(for: profile)
        let failed = expectation(description: "Missing private key bookmark rejects the attempt")
        let cancellable = viewModel.$errorMessage.compactMap { $0 }.first().sink { _ in
            failed.fulfill()
        }
        defer { cancellable.cancel() }

        viewModel.confirmCredentialPrompt(credential: credential, saveToKeychain: false)

        XCTAssertNil(viewModel.pendingCredentialPrompt)
        XCTAssertEqual(credential.text, "  key-passphrase\t")
        await fulfillment(of: [failed], timeout: 5)
        XCTAssertEqual(credential.text, "")
        XCTAssertNil(try keychain.loadPassphrase(account: account))
    }

    func testRequestConnectShowsRsaKeyWarningForRsaPrivateKey() async throws {
        let profile = try makeGeneratedPrivateKeyProfile(keyFilename: "id_rsa", keyType: "rsa")

        viewModel.requestConnect(profile: profile)

        // The RSA inspection runs off the main actor; wait for the warning
        // to appear instead of asserting before the detached task completes.
        for _ in 0..<50 {
            if viewModel.showRsaKeyWarning { break }
            try await Task.sleep(for: .milliseconds(20))
        }

        XCTAssertTrue(viewModel.showRsaKeyWarning)
        XCTAssertNotNil(viewModel.pendingConnectProfile)
    }

    func testRequestConnectDoesNotShowRsaKeyWarningForEd25519PrivateKey() async throws {
        var profile = try makeGeneratedPrivateKeyProfile(
            keyFilename: "id_ed25519",
            keyType: "ed25519"
        )
        // Avoid the root-user warning so the RSA branch is exercised.
        profile.username = "testuser"

        let inspectionCompleted = DispatchSemaphore(value: 0)
        let localViewModel = makeViewModel { profile, _, bookmarkService in
            defer { inspectionCompleted.signal() }
            do {
                guard let bookmark = profile.privateKeyBookmark else {
                    XCTFail("Expected generated key bookmark")
                    return nil
                }
                let algorithm = try bookmarkService.withAccess(to: bookmark) { keyURL in
                    try inspectPrivateKeyAlgorithm(keyPath: keyURL.path, passphrase: nil)
                }
                XCTAssertEqual(algorithm, .ed25519)
                return algorithm == .rsa
            } catch {
                XCTFail("Generated Ed25519 key inspection failed: \(error)")
                return nil
            }
        }

        localViewModel.requestConnect(profile: profile)
        let didCompleteInspection = await waitForSignal(inspectionCompleted)
        XCTAssertTrue(didCompleteInspection)
        for _ in 0..<50 where localViewModel.pendingConnectProfile != nil {
            try await Task.sleep(for: .milliseconds(20))
        }

        XCTAssertFalse(localViewModel.showRsaKeyWarning)
        XCTAssertNil(localViewModel.pendingConnectProfile)
    }

    func testCancelPendingConnectDiscardsInFlightRsaInspectionResult() async {
        let inspectionStarted = DispatchSemaphore(value: 0)
        let finishInspection = DispatchSemaphore(value: 0)
        let inspectionCompleted = DispatchSemaphore(value: 0)
        let viewModel = makeViewModel(
            rsaKeyInspector: { _, _, _ in
                inspectionStarted.signal()
                finishInspection.wait()
                return true
            },
            onRsaInspectionCompleted: { _ in
                inspectionCompleted.signal()
            }
        )
        let profile = ConnectionProfile(
            name: "RSA",
            host: "example.com",
            username: "user",
            authType: .privateKey
        )

        viewModel.requestConnect(profile: profile)
        let didStartInspection = await waitForSignal(inspectionStarted)
        XCTAssertTrue(didStartInspection)
        viewModel.cancelPendingConnect()
        finishInspection.signal()
        let didCompleteInspection = await waitForSignal(inspectionCompleted)
        XCTAssertTrue(didCompleteInspection)

        XCTAssertNil(viewModel.pendingConnectProfile)
        XCTAssertFalse(viewModel.showRsaKeyWarning)
    }

    func testNewConnectRequestDiscardsPreviousRsaInspectionResult() async {
        let inspectionStarted = DispatchSemaphore(value: 0)
        let finishInspection = DispatchSemaphore(value: 0)
        let inspectionCompleted = DispatchSemaphore(value: 0)
        let viewModel = makeViewModel(
            rsaKeyInspector: { _, _, _ in
                inspectionStarted.signal()
                finishInspection.wait()
                return true
            },
            onRsaInspectionCompleted: { _ in
                inspectionCompleted.signal()
            }
        )
        let firstProfile = ConnectionProfile(
            name: "RSA",
            host: "first.example.com",
            username: "user",
            authType: .privateKey
        )
        let rootProfile = ConnectionProfile(
            name: "Root",
            host: "second.example.com",
            username: "root"
        )

        viewModel.requestConnect(profile: firstProfile)
        let didStartInspection = await waitForSignal(inspectionStarted)
        XCTAssertTrue(didStartInspection)
        viewModel.requestConnect(profile: rootProfile)
        for _ in 0..<20 where !viewModel.showRootWarning {
            await Task.yield()
        }
        finishInspection.signal()
        let didCompleteInspection = await waitForSignal(inspectionCompleted)
        XCTAssertTrue(didCompleteInspection)

        XCTAssertTrue(viewModel.showRootWarning)
        XCTAssertFalse(viewModel.showRsaKeyWarning)
        XCTAssertEqual(viewModel.pendingConnectProfile?.id, rootProfile.id)
    }

    func testUnknownRsaInspectionContinuesToConnectionError() async {
        let viewModel = makeViewModel { _, _, _ in nil }
        let profile = ConnectionProfile(
            name: "Unknown key",
            host: "example.com",
            username: "user",
            authType: .privateKey
        )

        viewModel.requestConnect(profile: profile)
        for _ in 0..<50 where viewModel.errorMessage == nil {
            try? await Task.sleep(for: .milliseconds(10))
        }

        XCTAssertNil(viewModel.pendingConnectProfile)
        XCTAssertFalse(viewModel.showRsaKeyWarning)
        XCTAssertNotNil(viewModel.errorMessage)
    }

    func testConnectReleasesPrivateKeyBookmarkAccessAfterFailure() async throws {
        // Issue #839 F26: consolidated duplicate bookmark-release test (S059->S060).
        let bookmarkService = SecurityScopedBookmarkService.shared
        bookmarkService.stopAllAccess()

        let profile = try makePrivateKeyProfile()
        let bookmark = try XCTUnwrap(profile.privateKeyBookmark)
        let keyURL = try bookmarkService.resolveBookmarkURL(bookmark)

        await viewModel.connect(profile: profile)

        XCTAssertFalse(bookmarkService.isAccessActive(for: keyURL))
        XCTAssertNotNil(viewModel.errorMessage)
    }

    private func makePrivateKeyProfile(id: UUID = UUID()) throws -> ConnectionProfile {
        try FileManager.default.createDirectory(at: baseDirectory, withIntermediateDirectories: true)
        let keyURL = baseDirectory.appendingPathComponent("id_rsa")
        try Data("fake-key".utf8).write(to: keyURL)
        let bookmark: Data
        do {
            bookmark = try SecurityScopedBookmarkService.shared.createBookmark(for: keyURL)
        } catch {
            throw XCTSkip("Security-scoped bookmarks require App Sandbox context: \(error)")
        }

        return ConnectionProfile(
            id: id,
            name: "Test",
            host: "example.com",
            username: "user",
            authType: .privateKey,
            privateKeyPath: keyURL.path,
            privateKeyBookmark: bookmark
        )
    }

    func testUnsavedFormPasswordOverridesStoredSecretWithoutChangingKeychain() throws {
        let profile = ConnectionProfile(name: "Temporary", host: "example.com", username: "user")
        let account = keychain.keychainAccount(for: profile.id, kind: "profile")
        try keychain.savePassword("previous", account: account)

        viewModel.save(profile, password: "typed", passphrase: nil, saveSecrets: false)

        XCTAssertEqual(try viewModel.credentialsForConnection(profile: profile).password, "typed")
        XCTAssertEqual(try keychain.loadPassword(account: account), "previous")
        viewModel.save(profile, password: "persisted", passphrase: nil, saveSecrets: true)
        XCTAssertEqual(try viewModel.credentialsForConnection(profile: profile).password, "persisted")
    }

    func testUnsavedEmptyPasswordDoesNotFallBackToStoredSecret() throws {
        let profile = ConnectionProfile(name: "Temporary", host: "example.com", username: "user")
        let account = keychain.keychainAccount(for: profile.id, kind: "profile")
        try keychain.savePassword("previous", account: account)

        viewModel.save(profile, password: nil, passphrase: nil, saveSecrets: false)

        XCTAssertNil(try viewModel.credentialsForConnection(profile: profile).password)
        XCTAssertEqual(try keychain.loadPassword(account: account), "previous")
    }

    func testUnsavedPassphraseOverridesStoredSecretWithoutChangingKeychain() throws {
        let profile = try makeGeneratedPrivateKeyProfile(keyFilename: "id_ed25519", keyType: "ed25519")
        let account = keychain.keychainAccount(for: profile.id, kind: "profile")
        try keychain.savePassphrase("previous", account: account)

        viewModel.save(profile, password: nil, passphrase: "typed", saveSecrets: false)

        XCTAssertEqual(try viewModel.credentialsForConnection(profile: profile).passphrase, "typed")
        XCTAssertEqual(try keychain.loadPassphrase(account: account), "previous")
    }

    func testSessionOnlyCredentialsAreClearedAfterConnectAttempt() async throws {
        let mockClient = MockDockBridgeClient(
            connectResult: .success(301),
            initialDirectoryResult: .success("/home/user")
        )
        let localViewModel = try makeViewModelWithMockClient(mockClient)
        let profile = ConnectionProfile(name: "SessionOnly", host: "session.example.com", username: "user")
        localViewModel.save(profile, password: "session-password", passphrase: nil, saveSecrets: false)
        XCTAssertEqual(try localViewModel.credentialsForConnection(profile: profile).password, "session-password")

        await localViewModel.connect(profile: profile)

        XCTAssertTrue(localViewModel.isConnected)
        let recordedProfile = try XCTUnwrap(mockClient.connectProfiles.first)
        guard case .password(let recordedPassword) = recordedProfile.authType else {
            XCTFail("Expected password authentication, got: \(recordedProfile.authType)")
            return
        }
        XCTAssertEqual(recordedPassword, "session-password")
        XCTAssertNil(try localViewModel.credentialsForConnection(profile: profile).password)
        await localViewModel.disconnect()
    }

    func testConnectCompletionPreservesNewerSessionOnlyCredentials() async throws {
        let mockClient = MockDockBridgeClient(
            connectResult: .success(303),
            initialDirectoryResult: .success("/home/user"),
            connectDelay: .milliseconds(200)
        )
        let localViewModel = try makeViewModelWithMockClient(mockClient)
        let profile = ConnectionProfile(name: "SessionRace", host: "race.example.com", username: "user")
        localViewModel.save(profile, password: "old-session-password", passphrase: nil, saveSecrets: false)

        let connectTask = Task {
            await localViewModel.connect(profile: profile)
        }
        for _ in 0..<100 where mockClient.connectCallCount == 0 {
            await Task.yield()
        }
        XCTAssertEqual(mockClient.connectCallCount, 1)
        localViewModel.save(profile, password: "new-session-password", passphrase: nil, saveSecrets: false)
        await connectTask.value

        XCTAssertEqual(try localViewModel.credentialsForConnection(profile: profile).password, "new-session-password")
        await localViewModel.disconnect()
    }

    func testDisconnectClearsSessionOnlyCredentialsAddedAfterConnect() async throws {
        let mockClient = MockDockBridgeClient(
            connectResult: .success(302),
            initialDirectoryResult: .success("/home/user")
        )
        let localViewModel = try makeViewModelWithMockClient(mockClient)
        let profile = ConnectionProfile(name: "DisconnectClear", host: "disconnect.example.com", username: "user")
        localViewModel.save(profile, password: "persisted-password", passphrase: nil)
        await localViewModel.connect(profile: profile)
        XCTAssertTrue(localViewModel.isConnected)

        localViewModel.save(profile, password: "session-password", passphrase: nil, saveSecrets: false)
        XCTAssertEqual(try localViewModel.credentialsForConnection(profile: profile).password, "session-password")

        await localViewModel.disconnect()

        XCTAssertEqual(try localViewModel.credentialsForConnection(profile: profile).password, "persisted-password")
    }

    func testDisconnectFailureClearsOnlyConnectedProfileSessionCredentials() async throws {
        let mockClient = MockDockBridgeClient(
            connectResult: .success(304),
            initialDirectoryResult: .success("/home/user"),
            disconnectError: DockBridgeError.Other(message: "disconnect failed")
        )
        let localViewModel = try makeViewModelWithMockClient(mockClient)
        let connectedProfile = ConnectionProfile(name: "Connected", host: "connected.example.com", username: "user")
        let otherProfile = ConnectionProfile(name: "Other", host: "other.example.com", username: "user")
        localViewModel.save(connectedProfile, password: "connect-password", passphrase: nil)
        await localViewModel.connect(profile: connectedProfile)
        XCTAssertTrue(localViewModel.isConnected)
        localViewModel.save(connectedProfile, password: "connected-session", passphrase: nil, saveSecrets: false)
        localViewModel.save(otherProfile, password: "other-session", passphrase: nil, saveSecrets: false)

        await localViewModel.disconnect()

        XCTAssertNotNil(localViewModel.errorMessage)
        XCTAssertEqual(try localViewModel.credentialsForConnection(profile: connectedProfile).password, "connect-password")
        XCTAssertEqual(try localViewModel.credentialsForConnection(profile: otherProfile).password, "other-session")
    }

    func testSaveRetainsEnteredCredentialsWhenAnyKeychainMutationFails() throws {
        let cases: [(AuthType, String, FailingProfileCredentials.Operation)] = [
            (.password, "new-password", .deletePassphrase),
            (.password, "new-password", .savePassword),
            (.password, "", .deletePassword),
            (.privateKey, "new-passphrase", .deletePassword),
            (.privateKey, "new-passphrase", .savePassphrase),
            (.privateKey, "", .deletePassphrase),
        ]

        for (authType, entered, operation) in cases {
            for hasSessionCredentials in [false, true] {
                // Saving treats bookmarks as opaque data; no key access or RSA
                // inspection is needed to exercise credential persistence.
                var profile = ConnectionProfile(
                    name: "Before", host: "example.com", username: "user",
                    authType: authType,
                    privateKeyBookmark: authType == .privateKey ? Data([1]) : nil
                )
                let account = keychain.keychainAccount(for: profile.id, kind: "profile")
                try keychain.savePassword("old-password", account: account)
                try keychain.savePassphrase("old-passphrase", account: account)
                let credentials = FailingProfileCredentials(backing: keychain, failingOperation: operation)
                let model = ConnectionListViewModel(store: store, keychain: credentials, bridge: RustBridgeService())
                if hasSessionCredentials {
                    model.save(profile, password: "session-password", passphrase: "session-passphrase", saveSecrets: false)
                    XCTAssertNil(model.errorMessage)
                }

                profile.name = "After"
                let password = authType == .password ? entered : nil
                let passphrase = authType == .privateKey ? entered : nil
                model.save(profile, password: password, passphrase: passphrase)

                XCTAssertEqual(model.selectedProfileID, profile.id)
                XCTAssertEqual(model.profiles.first(where: { $0.id == profile.id })?.name, "After")
                XCTAssertEqual(try store.loadProfiles().first(where: { $0.id == profile.id })?.name, "After")
                let expectedError = String(
                    format: String(localized: "The connection profile was saved, but Keychain credentials could not be updated. Any entered credentials are available only for this session. %@"),
                    KeychainServiceError.unexpectedStatus(errSecInteractionNotAllowed).localizedDescription
                )
                XCTAssertEqual(model.errorMessage, expectedError)
                let retained = try model.credentialsForConnection(profile: profile)
                XCTAssertEqual(retained.password, password)
                XCTAssertEqual(retained.passphrase, passphrase)
                let storedSecret = try (authType == .password
                    ? keychain.loadPassword(account: account)
                    : keychain.loadPassphrase(account: account))
                XCTAssertEqual(storedSecret, authType == .password ? "old-password" : "old-passphrase")

                // The injected failure is one-shot. A successful retry must
                // clear both the session fallback and the partial-save error.
                model.save(profile, password: password, passphrase: passphrase)
                XCTAssertNil(model.errorMessage)
                if authType == .password {
                    XCTAssertEqual(try keychain.loadPassword(account: account), entered.isEmpty ? nil : entered)
                    XCTAssertNil(try keychain.loadPassphrase(account: account))
                    try keychain.savePassword("later-password", account: account)
                    XCTAssertEqual(try model.credentialsForConnection(profile: profile).password, "later-password")
                } else {
                    XCTAssertEqual(try keychain.loadPassphrase(account: account), entered.isEmpty ? nil : entered)
                    XCTAssertNil(try keychain.loadPassword(account: account))
                    try keychain.savePassphrase("later-passphrase", account: account)
                    XCTAssertEqual(try model.credentialsForConnection(profile: profile).passphrase, "later-passphrase")
                }
            }
        }
    }

    func testSaveRetainsExistingSessionCredentialsWhenKeychainFailsWithoutNewInput() throws {
        for authType in AuthType.allCases {
            let profile = ConnectionProfile(
                name: "Session", host: "example.com", username: "user",
                authType: authType,
                privateKeyBookmark: authType == .privateKey ? Data([1]) : nil
            )
            let credentials = FailingProfileCredentials(
                backing: keychain,
                failingOperation: authType == .password ? .deletePassphrase : .deletePassword
            )
            let model = ConnectionListViewModel(store: store, keychain: credentials, bridge: RustBridgeService())
            model.save(profile, password: "session-password", passphrase: "session-passphrase", saveSecrets: false)

            model.save(profile, password: nil, passphrase: nil)

            XCTAssertNotNil(model.errorMessage)
            let retained = try model.credentialsForConnection(profile: profile)
            XCTAssertEqual(retained.password, authType == .password ? "session-password" : nil)
            XCTAssertEqual(retained.passphrase, authType == .privateKey ? "session-passphrase" : nil)
        }
    }

    func testProfileSaveFailureLeavesSessionAndKeychainCredentialsUnchanged() throws {
        let profile = ConnectionProfile(name: "Before", host: "example.com", username: "user")
        let account = keychain.keychainAccount(for: profile.id, kind: "profile")
        try keychain.savePassword("stored-password", account: account)
        viewModel.save(profile, password: "session-password", passphrase: nil, saveSecrets: false)
        XCTAssertNil(viewModel.errorMessage)

        let profilesURL = baseDirectory.appendingPathComponent("profiles.json")
        let savedData = try Data(contentsOf: profilesURL)
        defer { XCTAssertNoThrow(try savedData.write(to: profilesURL)) }
        try Data("invalid-profile-data".utf8).write(to: profilesURL)
        var updated = profile
        updated.name = "After"

        viewModel.save(updated, password: "new-password", passphrase: nil)

        XCTAssertEqual(viewModel.profiles.first?.name, "Before")
        XCTAssertEqual(try viewModel.credentialsForConnection(profile: profile).password, "session-password")
        XCTAssertEqual(try keychain.loadPassword(account: account), "stored-password")
        XCTAssertEqual(
            viewModel.errorMessage,
            ConnectionStoreError.readFailed(String(localized: "Unsupported profiles.json format.")).localizedDescription
        )
    }

    private func makeGeneratedPrivateKeyProfile(
        id: UUID = UUID(),
        keyFilename: String,
        keyType: String
    ) throws -> ConnectionProfile {
        try FileManager.default.createDirectory(at: baseDirectory, withIntermediateDirectories: true)
        let keyURL = baseDirectory.appendingPathComponent(keyFilename)

        let keygen = Process()
        keygen.executableURL = URL(fileURLWithPath: "/usr/bin/ssh-keygen")
        keygen.arguments = ["-t", keyType, "-f", keyURL.path, "-N", "", "-q"]
        try keygen.run()
        keygen.waitUntilExit()
        guard keygen.terminationStatus == 0 else {
            throw XCTSkip("ssh-keygen failed for key type \(keyType)")
        }

        let bookmark: Data
        do {
            bookmark = try SecurityScopedBookmarkService.shared.createBookmark(for: keyURL)
        } catch {
            throw XCTSkip("Security-scoped bookmarks require App Sandbox context: \(error)")
        }

        return ConnectionProfile(
            id: id,
            name: "Test",
            host: "example.com",
            username: "user",
            authType: .privateKey,
            privateKeyPath: keyURL.path,
            privateKeyBookmark: bookmark
        )
    }

    private func makeViewModel(
        rsaKeyInspector: @escaping @Sendable (
            ConnectionProfile,
            any ProfileCredentialStoring,
            SecurityScopedBookmarkService
        ) -> Bool?,
        onRsaInspectionCompleted: ((Bool?) -> Void)? = nil
    ) -> ConnectionListViewModel {
        ConnectionListViewModel(
            store: store,
            keychain: keychain,
            bookmarkService: .shared,
            bridge: RustBridgeService(),
            rsaKeyInspector: rsaKeyInspector,
            onRsaInspectionCompleted: onRsaInspectionCompleted
        )
    }

    // MARK: - Pending connection deletion protection (#1452)

    func testPendingConnectProtectsProfileFromDeletionAcrossWarningsAndRsaInspection() async throws {
        // 1. Root warning protects the pending profile from deletion without
        // marking it as an active bridge session (context menu stays Connect).
        let rootProfile = ConnectionProfile(name: "Root", host: "root.example.com", username: "root")
        viewModel.save(rootProfile, password: "root-password", passphrase: nil)
        let rootAccount = keychain.keychainAccount(for: rootProfile.id, kind: "profile")

        viewModel.requestConnect(profile: rootProfile)
        for _ in 0..<20 where !viewModel.showRootWarning {
            await Task.yield()
        }
        XCTAssertTrue(viewModel.showRootWarning)
        XCTAssertFalse(viewModel.isActiveProfile(rootProfile))
        XCTAssertFalse(viewModel.canDeleteProfile(rootProfile))

        viewModel.requestDelete(profile: rootProfile)
        XCTAssertNil(viewModel.confirmDeleteProfile)
        viewModel.delete(profile: rootProfile)
        XCTAssertEqual(viewModel.profiles, [rootProfile])
        XCTAssertEqual(try store.loadProfiles(), [rootProfile])
        XCTAssertEqual(try keychain.loadPassword(account: rootAccount), "root-password")

        viewModel.cancelPendingConnect()
        XCTAssertTrue(viewModel.canDeleteProfile(rootProfile))
        viewModel.delete(profile: rootProfile)
        XCTAssertTrue(viewModel.profiles.isEmpty)
        XCTAssertTrue(try store.loadProfiles().isEmpty)
        XCTAssertNil(try keychain.loadPassword(account: rootAccount))

        // 2. In-flight async RSA inspection and resulting RSA warning protect the profile.
        let inspectionStarted = DispatchSemaphore(value: 0)
        let finishInspection = DispatchSemaphore(value: 0)
        let inspectionCompleted = DispatchSemaphore(value: 0)
        var inspectionReleased = false
        defer {
            if !inspectionReleased {
                finishInspection.signal()
            }
        }
        let rsaModel = makeViewModel(
            rsaKeyInspector: { _, _, _ in
                inspectionStarted.signal()
                finishInspection.wait()
                return true
            },
            onRsaInspectionCompleted: { _ in
                inspectionCompleted.signal()
            }
        )
        let rsaProfile = ConnectionProfile(
            name: "RSA",
            host: "rsa.example.com",
            username: "user",
            authType: .privateKey,
            privateKeyBookmark: Data([1])
        )
        rsaModel.save(rsaProfile, password: nil, passphrase: "rsa-passphrase")
        let rsaAccount = keychain.keychainAccount(for: rsaProfile.id, kind: "profile")

        rsaModel.requestDelete(profile: rsaProfile)
        XCTAssertEqual(rsaModel.confirmDeleteProfile, rsaProfile)

        rsaModel.requestConnect(profile: rsaProfile)
        let didStart = await waitForSignal(inspectionStarted)
        XCTAssertTrue(didStart)
        XCTAssertFalse(rsaModel.isActiveProfile(rsaProfile))
        XCTAssertFalse(rsaModel.canDeleteProfile(rsaProfile))

        // Even a pre-opened confirmation dialog cannot delete while RSA inspection is running.
        rsaModel.delete(profile: rsaProfile)
        XCTAssertNil(rsaModel.confirmDeleteProfile)
        XCTAssertEqual(rsaModel.profiles, [rsaProfile])
        XCTAssertEqual(try store.loadProfiles(), [rsaProfile])
        XCTAssertEqual(try keychain.loadPassphrase(account: rsaAccount), "rsa-passphrase")

        inspectionReleased = true
        finishInspection.signal()
        let didComplete = await waitForSignal(inspectionCompleted)
        XCTAssertTrue(didComplete)
        for _ in 0..<20 where !rsaModel.showRsaKeyWarning {
            await Task.yield()
        }
        XCTAssertTrue(rsaModel.showRsaKeyWarning)
        XCTAssertFalse(rsaModel.isActiveProfile(rsaProfile))
        XCTAssertFalse(rsaModel.canDeleteProfile(rsaProfile))

        rsaModel.delete(profile: rsaProfile)
        XCTAssertEqual(rsaModel.profiles, [rsaProfile])
        XCTAssertEqual(try store.loadProfiles(), [rsaProfile])

        rsaModel.cancelPendingConnect()
        XCTAssertTrue(rsaModel.canDeleteProfile(rsaProfile))
        rsaModel.delete(profile: rsaProfile)
        XCTAssertTrue(rsaModel.profiles.isEmpty)
        XCTAssertTrue(try store.loadProfiles().isEmpty)
        XCTAssertNil(try keychain.loadPassphrase(account: rsaAccount))

        // 3. Endpoint-change warning during requestConnect protects the profile until resolved.
        let endpointProfile = ConnectionProfile(name: "Endpoint", host: "good.example.com", username: "user")
        try store.saveProfiles([endpointProfile])
        try store.seedInitialTrust(for: [endpointProfile])
        var tampered = endpointProfile
        tampered.host = "evil.example.com"
        try store.saveProfiles([tampered], updateTrust: false)
        viewModel.load()
        // Dismiss the load-time warning to test requestConnect-triggered endpoint warning.
        viewModel.pendingEndpointChange = nil
        viewModel.showEndpointChangeWarning = false

        viewModel.requestConnect(profile: tampered)
        XCTAssertTrue(viewModel.showEndpointChangeWarning)
        XCTAssertFalse(viewModel.isActiveProfile(tampered))
        XCTAssertFalse(viewModel.canDeleteProfile(tampered))

        viewModel.delete(profile: tampered)
        XCTAssertEqual(viewModel.profiles, [tampered])
        XCTAssertEqual(try store.loadProfiles(), [tampered])

        viewModel.restoreTrustedEndpoint()
        XCTAssertTrue(viewModel.canDeleteProfile(tampered))
        viewModel.delete(profile: tampered)
        XCTAssertTrue(viewModel.profiles.isEmpty)
        XCTAssertTrue(try store.loadProfiles().isEmpty)
    }

    func testPendingCredentialPromptProtectsProfileFromDeletion() async throws {
        let passwordProfile = ConnectionProfile(
            name: "Password",
            host: "pw.example.com",
            username: "user",
            authType: .password
        )
        viewModel.save(passwordProfile, password: nil, passphrase: nil)
        viewModel.requestDelete(profile: passwordProfile)
        XCTAssertEqual(viewModel.confirmDeleteProfile, passwordProfile)

        await viewModel.connect(profile: passwordProfile)
        XCTAssertEqual(viewModel.pendingCredentialPrompt?.profile.id, passwordProfile.id)
        XCTAssertEqual(viewModel.pendingCredentialPrompt?.kind, .password)
        XCTAssertFalse(viewModel.isActiveProfile(passwordProfile))
        XCTAssertFalse(viewModel.canDeleteProfile(passwordProfile))

        viewModel.delete(profile: passwordProfile)
        XCTAssertNil(viewModel.confirmDeleteProfile)
        XCTAssertEqual(viewModel.profiles, [passwordProfile])
        XCTAssertEqual(try store.loadProfiles(), [passwordProfile])

        viewModel.cancelCredentialPrompt()
        XCTAssertTrue(viewModel.canDeleteProfile(passwordProfile))
        viewModel.delete(profile: passwordProfile)
        XCTAssertTrue(viewModel.profiles.isEmpty)
        XCTAssertTrue(try store.loadProfiles().isEmpty)

        // Passphrase prompt also protects its profile until cancelled.
        let keyProfile = ConnectionProfile(
            name: "Key",
            host: "key.example.com",
            username: "user",
            authType: .privateKey,
            privateKeyBookmark: Data([1])
        )
        viewModel.save(keyProfile, password: nil, passphrase: nil)
        viewModel.beginPassphrasePrompt(for: keyProfile)
        XCTAssertFalse(viewModel.isActiveProfile(keyProfile))
        XCTAssertFalse(viewModel.canDeleteProfile(keyProfile))

        viewModel.requestDelete(profile: keyProfile)
        XCTAssertNil(viewModel.confirmDeleteProfile)
        viewModel.delete(profile: keyProfile)
        XCTAssertEqual(viewModel.profiles, [keyProfile])

        viewModel.cancelCredentialPrompt()
        XCTAssertTrue(viewModel.canDeleteProfile(keyProfile))
        viewModel.delete(profile: keyProfile)
        XCTAssertTrue(viewModel.profiles.isEmpty)
    }

    func testDeleteDuringLoadWarningsClearsPendingPromptsAndTrustConfirmations() throws {
        // 1. Load-time endpoint warnings advance or close when profiles are deleted.
        let first = ConnectionProfile(name: "First", host: "first.example.com", username: "user")
        let second = ConnectionProfile(name: "Second", host: "second.example.com", username: "user")
        try store.saveProfiles([first, second])
        try store.seedInitialTrust(for: [first, second])

        var tamperedFirst = first
        tamperedFirst.host = "evil1.example.com"
        var tamperedSecond = second
        tamperedSecond.host = "evil2.example.com"
        try store.saveProfiles([tamperedFirst, tamperedSecond], updateTrust: false)

        viewModel.load()
        XCTAssertTrue(viewModel.showEndpointChangeWarning)
        XCTAssertEqual(viewModel.pendingEndpointChange?.profileID, first.id)
        XCTAssertTrue(viewModel.canDeleteProfile(tamperedFirst))

        viewModel.delete(profile: tamperedFirst)
        XCTAssertEqual(viewModel.profiles, [tamperedSecond])
        XCTAssertTrue(viewModel.showEndpointChangeWarning)
        XCTAssertEqual(viewModel.pendingEndpointChange?.profileID, second.id)

        viewModel.delete(profile: tamperedSecond)
        XCTAssertTrue(viewModel.profiles.isEmpty)
        XCTAssertFalse(viewModel.showEndpointChangeWarning)
        XCTAssertNil(viewModel.pendingEndpointChange)

        // 2. Deleting the only profile awaiting initial trust clears the confirmation.
        let trustFile = baseDirectory.appendingPathComponent("trusted_endpoints.json")
        try? FileManager.default.removeItem(at: trustFile)
        let initialOnly = ConnectionProfile(name: "Initial", host: "init.example.com", username: "user")
        try store.saveProfiles([initialOnly])
        viewModel.load()
        XCTAssertTrue(viewModel.showInitialTrustConfirmation)
        viewModel.delete(profile: initialOnly)
        XCTAssertFalse(viewModel.showInitialTrustConfirmation)

        // 3. Deleting the only untrusted new profile clears new-profile trust confirmation.
        let trusted = ConnectionProfile(name: "Trusted", host: "trusted.example.com", username: "user")
        let added = ConnectionProfile(name: "Added", host: "added.example.com", username: "user")
        try store.saveProfiles([trusted])
        try store.seedInitialTrust(for: [trusted])
        try store.saveProfiles([trusted, added])
        viewModel.load()
        XCTAssertTrue(viewModel.showNewProfileTrustConfirmation)
        viewModel.delete(profile: added)
        XCTAssertFalse(viewModel.showNewProfileTrustConfirmation)
    }

    func testAcceptingEndpointChangeKeepsPendingConnectBehindOtherWarningsAndResumes() async throws {
        let connectStarted = expectation(description: "pending connect starts after warning queue")
        let mockClient = MockDockBridgeClient(
            connectResult: .success(401),
            initialDirectoryResult: .success("/home/user"),
            connectStarted: { connectStarted.fulfill() }
        )
        let localViewModel = try makeViewModelWithMockClient(mockClient)
        let first = ConnectionProfile(name: "First", host: "first.example.com", username: "user")
        let second = ConnectionProfile(name: "Second", host: "second.example.com", username: "user")
        try store.saveProfiles([first, second])
        try store.seedInitialTrust(for: [first, second])
        let secondAccount = keychain.keychainAccount(for: second.id, kind: "profile")
        try keychain.savePassword("second-password", account: secondAccount)

        var tamperedFirst = first
        tamperedFirst.host = "evil-first.example.com"
        var tamperedSecond = second
        tamperedSecond.host = "evil-second.example.com"
        try store.saveProfiles([tamperedFirst, tamperedSecond], updateTrust: false)
        localViewModel.load()
        XCTAssertEqual(localViewModel.pendingEndpointChange?.profileID, first.id)

        localViewModel.requestConnect(profile: tamperedSecond)
        XCTAssertEqual(localViewModel.pendingEndpointChange?.profileID, second.id)
        localViewModel.acceptEndpointChange()

        XCTAssertEqual(localViewModel.pendingConnectProfile?.id, second.id)
        XCTAssertEqual(localViewModel.pendingEndpointChange?.profileID, first.id)
        XCTAssertTrue(localViewModel.showEndpointChangeWarning)
        try await Task.sleep(for: .milliseconds(100))
        XCTAssertEqual(mockClient.connectCallCount, 0)

        localViewModel.acceptEndpointChange()
        await fulfillment(of: [connectStarted], timeout: 2)

        XCTAssertEqual(mockClient.connectCallCount, 1)
        XCTAssertEqual(mockClient.connectProfiles.first?.host, tamperedSecond.host)
        await localViewModel.disconnect()
    }

    func testRestoringUnrelatedEndpointKeepsPendingConnectAndResumesAfterQueue() async throws {
        let connectStarted = expectation(description: "pending connect starts after unrelated restore")
        let mockClient = MockDockBridgeClient(
            connectResult: .success(402),
            initialDirectoryResult: .success("/home/user"),
            connectStarted: { connectStarted.fulfill() }
        )
        let localViewModel = try makeViewModelWithMockClient(mockClient)
        let first = ConnectionProfile(name: "First", host: "first.example.com", username: "user")
        let second = ConnectionProfile(name: "Second", host: "second.example.com", username: "user")
        try store.saveProfiles([first, second])
        try store.seedInitialTrust(for: [first, second])
        let secondAccount = keychain.keychainAccount(for: second.id, kind: "profile")
        try keychain.savePassword("second-password", account: secondAccount)

        var tamperedFirst = first
        tamperedFirst.host = "evil-first.example.com"
        var tamperedSecond = second
        tamperedSecond.host = "evil-second.example.com"
        try store.saveProfiles([tamperedFirst, tamperedSecond], updateTrust: false)
        localViewModel.load()
        localViewModel.requestConnect(profile: tamperedSecond)
        localViewModel.acceptEndpointChange()
        XCTAssertEqual(localViewModel.pendingConnectProfile?.id, second.id)
        XCTAssertEqual(localViewModel.pendingEndpointChange?.profileID, first.id)
        try await Task.sleep(for: .milliseconds(100))
        XCTAssertEqual(mockClient.connectCallCount, 0)

        localViewModel.restoreTrustedEndpoint()
        await fulfillment(of: [connectStarted], timeout: 2)

        XCTAssertEqual(mockClient.connectCallCount, 1)
        XCTAssertEqual(mockClient.connectProfiles.first?.host, tamperedSecond.host)
        await localViewModel.disconnect()
    }

    func testRestoringPendingConnectEndpointCancelsWithoutResume() async throws {
        let mockClient = MockDockBridgeClient(
            connectResult: .success(403),
            initialDirectoryResult: .success("/home/user")
        )
        let localViewModel = try makeViewModelWithMockClient(mockClient)
        let first = ConnectionProfile(name: "First", host: "first.example.com", username: "user")
        let second = ConnectionProfile(name: "Second", host: "second.example.com", username: "user")
        try store.saveProfiles([first, second])
        try store.seedInitialTrust(for: [first, second])

        var tamperedFirst = first
        tamperedFirst.host = "evil-first.example.com"
        var tamperedSecond = second
        tamperedSecond.host = "evil-second.example.com"
        try store.saveProfiles([tamperedFirst, tamperedSecond], updateTrust: false)
        localViewModel.load()
        localViewModel.requestConnect(profile: tamperedSecond)
        XCTAssertEqual(localViewModel.pendingEndpointChange?.profileID, second.id)

        localViewModel.restoreTrustedEndpoint()

        XCTAssertNil(localViewModel.pendingConnectProfile)
        XCTAssertEqual(localViewModel.pendingEndpointChange?.profileID, first.id)
        XCTAssertTrue(localViewModel.showEndpointChangeWarning)
        XCTAssertEqual(mockClient.connectCallCount, 0)

        localViewModel.acceptEndpointChange()
        try await Task.sleep(for: .milliseconds(100))
        XCTAssertEqual(mockClient.connectCallCount, 0)
    }

    func testDeletingUnrelatedWarningProfileResumesPendingConnectWhenQueueDrains() async throws {
        let connectStarted = expectation(description: "pending connect starts after deleting unrelated warning")
        let mockClient = MockDockBridgeClient(
            connectResult: .success(404),
            initialDirectoryResult: .success("/home/user"),
            connectStarted: { connectStarted.fulfill() }
        )
        let localViewModel = try makeViewModelWithMockClient(mockClient)
        let first = ConnectionProfile(name: "First", host: "first.example.com", username: "user")
        let second = ConnectionProfile(name: "Second", host: "second.example.com", username: "user")
        try store.saveProfiles([first, second])
        try store.seedInitialTrust(for: [first, second])
        let secondAccount = keychain.keychainAccount(for: second.id, kind: "profile")
        try keychain.savePassword("second-password", account: secondAccount)

        var tamperedFirst = first
        tamperedFirst.host = "evil-first.example.com"
        var tamperedSecond = second
        tamperedSecond.host = "evil-second.example.com"
        try store.saveProfiles([tamperedFirst, tamperedSecond], updateTrust: false)
        localViewModel.load()
        localViewModel.requestConnect(profile: tamperedSecond)
        localViewModel.acceptEndpointChange()
        XCTAssertEqual(localViewModel.pendingEndpointChange?.profileID, first.id)

        localViewModel.delete(profile: tamperedFirst)

        await fulfillment(of: [connectStarted], timeout: 2)
        XCTAssertEqual(mockClient.connectCallCount, 1)
        XCTAssertEqual(mockClient.connectProfiles.first?.host, tamperedSecond.host)
        await localViewModel.disconnect()
    }

    func testUnrelatedEndpointFailureKeepsPendingConnectAndResumesAfterRetry() async throws {
        let connectStarted = expectation(description: "pending connect starts after retried warning resolution")
        let mockClient = MockDockBridgeClient(
            connectResult: .success(405),
            initialDirectoryResult: .success("/home/user"),
            connectStarted: { connectStarted.fulfill() }
        )
        let localViewModel = try makeViewModelWithMockClient(mockClient)
        let first = ConnectionProfile(name: "First", host: "first.example.com", username: "user")
        let second = ConnectionProfile(name: "Second", host: "second.example.com", username: "user")
        try store.saveProfiles([first, second])
        try store.seedInitialTrust(for: [first, second])
        let secondAccount = keychain.keychainAccount(for: second.id, kind: "profile")
        try keychain.savePassword("second-password", account: secondAccount)

        var tamperedFirst = first
        tamperedFirst.host = "evil-first.example.com"
        var tamperedSecond = second
        tamperedSecond.host = "evil-second.example.com"
        try store.saveProfiles([tamperedFirst, tamperedSecond], updateTrust: false)
        localViewModel.load()
        localViewModel.requestConnect(profile: tamperedSecond)
        localViewModel.acceptEndpointChange()
        XCTAssertEqual(localViewModel.pendingEndpointChange?.profileID, first.id)

        let trustURL = baseDirectory.appendingPathComponent("trusted_endpoints.json")
        let originalTrustData = try Data(contentsOf: trustURL)
        try Data("not-json".utf8).write(to: trustURL)
        localViewModel.acceptEndpointChange()

        XCTAssertNotNil(localViewModel.errorMessage)
        XCTAssertEqual(localViewModel.pendingConnectProfile?.id, second.id)
        XCTAssertFalse(localViewModel.showEndpointChangeWarning)
        XCTAssertEqual(mockClient.connectCallCount, 0)

        try originalTrustData.write(to: trustURL)
        localViewModel.dismissErrorMessage()
        XCTAssertTrue(localViewModel.showEndpointChangeWarning)
        XCTAssertEqual(localViewModel.pendingEndpointChange?.profileID, first.id)

        localViewModel.acceptEndpointChange()
        await fulfillment(of: [connectStarted], timeout: 2)
        XCTAssertEqual(mockClient.connectCallCount, 1)
        XCTAssertEqual(mockClient.connectProfiles.first?.host, tamperedSecond.host)
        await localViewModel.disconnect()
    }

    func testDeletingHiddenFailedWarningResumesPendingConnect() async throws {
        let connectStarted = expectation(description: "pending connect starts after deleting failed warning")
        let mockClient = MockDockBridgeClient(
            connectResult: .success(406),
            initialDirectoryResult: .success("/home/user"),
            connectStarted: { connectStarted.fulfill() }
        )
        let localViewModel = try makeViewModelWithMockClient(mockClient)
        let first = ConnectionProfile(name: "First", host: "first.example.com", username: "user")
        let second = ConnectionProfile(name: "Second", host: "second.example.com", username: "user")
        try store.saveProfiles([first, second])
        try store.seedInitialTrust(for: [first, second])
        let secondAccount = keychain.keychainAccount(for: second.id, kind: "profile")
        try keychain.savePassword("second-password", account: secondAccount)

        var tamperedFirst = first
        tamperedFirst.host = "evil-first.example.com"
        var tamperedSecond = second
        tamperedSecond.host = "evil-second.example.com"
        try store.saveProfiles([tamperedFirst, tamperedSecond], updateTrust: false)
        localViewModel.load()
        localViewModel.requestConnect(profile: tamperedSecond)
        localViewModel.acceptEndpointChange()
        XCTAssertEqual(localViewModel.pendingEndpointChange?.profileID, first.id)

        let trustURL = baseDirectory.appendingPathComponent("trusted_endpoints.json")
        let originalTrustData = try Data(contentsOf: trustURL)
        try Data("not-json".utf8).write(to: trustURL)
        localViewModel.acceptEndpointChange()
        XCTAssertNotNil(localViewModel.errorMessage)
        XCTAssertNil(localViewModel.pendingEndpointChange)
        try originalTrustData.write(to: trustURL)

        localViewModel.delete(profile: tamperedFirst)

        await fulfillment(of: [connectStarted], timeout: 2)
        XCTAssertEqual(mockClient.connectCallCount, 1)
        XCTAssertEqual(mockClient.connectProfiles.first?.host, tamperedSecond.host)
        await localViewModel.disconnect()
    }

    func testEndpointChangeFailureClearsPendingConnectStateSoProfileRemainsDeletable() throws {
        let profile = ConnectionProfile(name: "Endpoint", host: "good.example.com", username: "user")
        try store.saveProfiles([profile])
        try store.seedInitialTrust(for: [profile])
        var tampered = profile
        tampered.host = "evil.example.com"
        try store.saveProfiles([tampered], updateTrust: false)
        viewModel.load()
        viewModel.pendingEndpointChange = nil
        viewModel.showEndpointChangeWarning = false

        // Trigger requestConnect-originated endpoint warning.
        viewModel.requestConnect(profile: tampered)
        XCTAssertNotNil(viewModel.pendingConnectProfile)
        XCTAssertFalse(viewModel.canDeleteProfile(tampered))

        // Corrupt trust store so acceptEndpointChange() throws after SwiftUI dismisses the alert.
        let trustURL = baseDirectory.appendingPathComponent("trusted_endpoints.json")
        try Data("not-json".utf8).write(to: trustURL)
        viewModel.acceptEndpointChange()

        XCTAssertNotNil(viewModel.errorMessage)
        XCTAssertNil(viewModel.pendingConnectProfile)
        XCTAssertNil(viewModel.pendingEndpointChange)
        XCTAssertFalse(viewModel.showEndpointChangeWarning)
        XCTAssertTrue(viewModel.canDeleteProfile(tampered))

        viewModel.dismissErrorMessage()
        XCTAssertTrue(viewModel.showEndpointChangeWarning)
        XCTAssertEqual(viewModel.pendingEndpointChange?.profileID, tampered.id)

        // Corrupt profiles.json so restoreTrustedEndpoint() throws and also clears pendingConnectProfile.
        viewModel.showEndpointChangeWarning = false
        viewModel.pendingEndpointChange = nil
        viewModel.errorMessage = nil
        viewModel.pendingConnectProfile = tampered
        viewModel.pendingEndpointChange = ProfileEndpointChange(
            profileID: tampered.id,
            profileName: tampered.displayName,
            trusted: TrustedProfileEndpoint(profile: profile),
            current: TrustedProfileEndpoint(profile: tampered)
        )
        viewModel.showEndpointChangeWarning = true
        let profilesURL = baseDirectory.appendingPathComponent("profiles.json")
        try Data("not-json".utf8).write(to: profilesURL)
        viewModel.restoreTrustedEndpoint()

        XCTAssertNotNil(viewModel.errorMessage)
        XCTAssertNil(viewModel.pendingConnectProfile)
        XCTAssertNil(viewModel.pendingEndpointChange)
        XCTAssertFalse(viewModel.showEndpointChangeWarning)
        XCTAssertTrue(viewModel.canDeleteProfile(tampered))

        viewModel.dismissErrorMessage()
        XCTAssertTrue(viewModel.showEndpointChangeWarning)
        XCTAssertEqual(viewModel.pendingEndpointChange?.profileID, tampered.id)
    }

    func testDeletingProfileDropsRetainedEndpointChangeAfterFailure() throws {
        let profile = ConnectionProfile(name: "Endpoint", host: "good.example.com", username: "user")
        try store.saveProfiles([profile])
        try store.seedInitialTrust(for: [profile])
        var tampered = profile
        tampered.host = "evil.example.com"
        try store.saveProfiles([tampered], updateTrust: false)
        viewModel.load()
        viewModel.pendingEndpointChange = nil
        viewModel.showEndpointChangeWarning = false
        viewModel.requestConnect(profile: tampered)
        let trustURL = baseDirectory.appendingPathComponent("trusted_endpoints.json")
        let originalTrustData = try Data(contentsOf: trustURL)
        try Data("not-json".utf8).write(to: trustURL)
        viewModel.acceptEndpointChange()
        XCTAssertNotNil(viewModel.errorMessage)
        try originalTrustData.write(to: trustURL)

        viewModel.delete(profile: tampered)
        viewModel.dismissErrorMessage()

        XCTAssertFalse(viewModel.showEndpointChangeWarning)
        XCTAssertNil(viewModel.pendingEndpointChange)
    }

    func testSuccessfulConnectDoesNotResurrectDeletedProfileAndReconcilesOnSaveAndLoad() async throws {
        let mockClient = MockDockBridgeClient(
            connectResult: .success(101),
            initialDirectoryResult: .success("/home/user")
        )
        let localViewModel = try makeViewModelWithMockClient(mockClient)

        // Normal saved profile updates lastConnectedAt on successful connect.
        let activeProfile = ConnectionProfile(name: "Active", host: "active.example.com", username: "user")
        localViewModel.save(activeProfile, password: "secret", passphrase: nil)
        await localViewModel.connect(profile: activeProfile)
        XCTAssertTrue(localViewModel.isConnected)
        XCTAssertEqual(localViewModel.profiles.count, 1)
        XCTAssertNotNil(localViewModel.profiles.first?.lastConnectedAt)
        XCTAssertNotNil(try store.loadProfiles().first?.lastConnectedAt)
        await localViewModel.disconnect()

        // Deleted profile is ignored by subsequent connect/requestConnect/prompt calls.
        localViewModel.delete(profile: activeProfile)
        XCTAssertTrue(localViewModel.profiles.isEmpty)
        XCTAssertTrue(try store.loadProfiles().isEmpty)

        localViewModel.requestConnect(profile: activeProfile)
        XCTAssertNil(localViewModel.pendingConnectProfile)
        await localViewModel.connect(profile: activeProfile)
        XCTAssertFalse(localViewModel.isConnected)
        XCTAssertTrue(localViewModel.profiles.isEmpty)
        XCTAssertTrue(try store.loadProfiles().isEmpty)

        localViewModel.beginPasswordPrompt(for: activeProfile)
        XCTAssertNil(localViewModel.pendingCredentialPrompt)

        // Directly populate pendingCredentialPrompt to exercise confirmCredentialPrompt's
        // deletedProfileIDs guard: Keychain must not be written and credential must be cleared.
        localViewModel.pendingCredentialPrompt = (activeProfile, .password)
        let credential = SensitiveString()
        credential.text = "resurrected-secret"
        localViewModel.confirmCredentialPrompt(credential: credential, saveToKeychain: true)
        XCTAssertEqual(credential.text, "")
        XCTAssertNil(localViewModel.pendingCredentialPrompt)
        let account = keychain.keychainAccount(for: activeProfile.id, kind: "profile")
        XCTAssertNil(try keychain.loadPassword(account: account))
        XCTAssertFalse(localViewModel.isConnected)
        XCTAssertTrue(localViewModel.profiles.isEmpty)

        // Re-saving or reloading the deleted profile's ID reconciles deletedProfileIDs.
        try store.saveProfiles([activeProfile])
        try keychain.savePassword("restored-secret", account: account)
        localViewModel.load()
        await localViewModel.connect(profile: activeProfile)
        XCTAssertTrue(localViewModel.isConnected)
        await localViewModel.disconnect()

        localViewModel.delete(profile: activeProfile)
        localViewModel.save(activeProfile, password: "resaved-secret", passphrase: nil)
        await localViewModel.connect(profile: activeProfile)
        XCTAssertTrue(localViewModel.isConnected)
        await localViewModel.disconnect()
        localViewModel.delete(profile: activeProfile)

        // Belt-and-suspenders: even if a profile is absent from viewModel.profiles
        // (e.g. removed externally before connect succeeds), performConnect must
        // not re-insert it via store.upsert.
        let externalProfile = ConnectionProfile(name: "External", host: "ext.example.com", username: "user")
        try keychain.savePassword("ext-secret", account: keychain.keychainAccount(for: externalProfile.id, kind: "profile"))
        await localViewModel.connect(profile: externalProfile)
        XCTAssertTrue(localViewModel.isConnected)
        XCTAssertTrue(localViewModel.profiles.isEmpty)
        XCTAssertTrue(try store.loadProfiles().isEmpty)
        await localViewModel.disconnect()
    }

    func testInFlightConnectHandoffProtectsProfileAfterPendingStateClearsAndUnblocksOnFailure() async throws {
        // 1. confirmCredentialPrompt synchronously clears pendingCredentialPrompt while
        // scheduling Task { await connect(...) }. During that handoff (before bridge.connect
        // starts), inFlightConnectCounts alone must keep canDeleteProfile == false, and
        // must unblock once the failed connect finishes.
        let failingModel = try makeBridgeFailingViewModel()
        let profile = ConnectionProfile(name: "Handoff", host: "handoff.example.com", username: "user")
        failingModel.save(profile, password: nil, passphrase: nil)
        failingModel.beginPasswordPrompt(for: profile)

        let credential = SensitiveString()
        credential.text = "one-time-password"
        let failed = expectation(description: "Queued connect fails at bridge preparation")
        let cancellable = failingModel.$errorMessage.compactMap { $0 }.first().sink { _ in
            failed.fulfill()
        }
        defer { cancellable.cancel() }

        failingModel.confirmCredentialPrompt(credential: credential, saveToKeychain: false)
        // Right here, pendingCredentialPrompt is already nil and bridge is still disconnected;
        // inFlightConnectCounts is the sole guard blocking deletion.
        XCTAssertNil(failingModel.pendingCredentialPrompt)
        XCTAssertNil(failingModel.pendingConnectProfile)
        XCTAssertFalse(failingModel.isActiveProfile(profile))
        XCTAssertFalse(failingModel.canDeleteProfile(profile))
        failingModel.delete(profile: profile)
        XCTAssertEqual(failingModel.profiles, [profile])

        await fulfillment(of: [failed], timeout: 5)
        // After the queued connect finishes failing, inFlightConnectCounts drops to 0.
        for _ in 0..<20 where !failingModel.canDeleteProfile(profile) {
            await Task.yield()
        }
        XCTAssertTrue(failingModel.canDeleteProfile(profile))
        failingModel.delete(profile: profile)
        XCTAssertTrue(failingModel.profiles.isEmpty)

        // 2. confirmRootConnect handoff to successful MockDockBridgeClient connect.
        let mockClient = MockDockBridgeClient(
            connectResult: .success(202),
            initialDirectoryResult: .success("/root")
        )
        let localViewModel = try makeViewModelWithMockClient(mockClient)
        let rootProfile = ConnectionProfile(name: "Root", host: "root.example.com", username: "root")
        localViewModel.save(rootProfile, password: "root-password", passphrase: nil)

        localViewModel.requestConnect(profile: rootProfile)
        for _ in 0..<20 where !localViewModel.showRootWarning {
            await Task.yield()
        }
        XCTAssertTrue(localViewModel.showRootWarning)

        localViewModel.confirmRootConnect()
        XCTAssertFalse(localViewModel.canDeleteProfile(rootProfile))
        localViewModel.delete(profile: rootProfile)
        XCTAssertEqual(localViewModel.profiles, [rootProfile])

        for _ in 0..<200 where !localViewModel.isConnected {
            try await Task.sleep(for: .milliseconds(10))
        }
        XCTAssertTrue(localViewModel.isConnected)
        XCTAssertEqual(localViewModel.connectedProfileID, rootProfile.id)
        XCTAssertTrue(localViewModel.isActiveProfile(rootProfile))
        XCTAssertFalse(localViewModel.canDeleteProfile(rootProfile))
        XCTAssertEqual(localViewModel.profiles.map(\.id), [rootProfile.id])
        XCTAssertNotNil(try store.loadProfiles().first?.lastConnectedAt)
        await localViewModel.disconnect()
    }

    private func makeViewModelWithMockClient(
        _ mockClient: MockDockBridgeClient,
        credentialStore: (any ProfileCredentialStoring)? = nil
    ) throws -> ConnectionListViewModel {
        let suiteName = "ConnectionListViewModelTests.\(UUID().uuidString)"
        let defaults = try XCTUnwrap(UserDefaults(suiteName: suiteName))
        addTeardownBlock { defaults.removePersistentDomain(forName: suiteName) }
        let hostKeyDir = baseDirectory.appendingPathComponent("hostkeys-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: hostKeyDir, withIntermediateDirectories: true)
        let bridge = RustBridgeService(
            settings: AppSettingsService(defaults: defaults),
            hostKeyStore: HostKeyStore(baseDirectory: hostKeyDir),
            clientFactory: { _, _, _, _ in mockClient }
        )
        return ConnectionListViewModel(store: store, keychain: credentialStore ?? keychain, bridge: bridge)
    }

    private func waitForSignal(_ semaphore: DispatchSemaphore) async -> Bool {
        for _ in 0..<100 {
            if semaphore.wait(timeout: .now()) == .success {
                return true
            }
            try? await Task.sleep(for: .milliseconds(10))
        }
        return false
    }
}


/// Forwards credential operations to the isolated test Keychain so focused
/// decorators only override the operations they observe or control.
private class ForwardingProfileCredentials: ProfileCredentialStoring, @unchecked Sendable {
    let backing: KeychainService

    init(backing: KeychainService) {
        self.backing = backing
    }

    func keychainAccount(for profileID: UUID, kind: String) -> String {
        backing.keychainAccount(for: profileID, kind: kind)
    }

    func savePassword(_ password: String, account: String) throws {
        try backing.savePassword(password, account: account)
    }

    func loadPassword(account: String) throws -> String? {
        try backing.loadPassword(account: account)
    }

    func deletePassword(account: String) throws {
        try backing.deletePassword(account: account)
    }

    func savePassphrase(_ passphrase: String, account: String) throws {
        try backing.savePassphrase(passphrase, account: account)
    }

    func loadPassphrase(account: String) throws -> String? {
        try backing.loadPassphrase(account: account)
    }

    func deletePassphrase(account: String) throws {
        try backing.deletePassphrase(account: account)
    }
}

/// Records whether credential reads happen on the main thread while delegating
/// to the isolated test Keychain.
private final class MainThreadRecordingProfileCredentials: ForwardingProfileCredentials {
    private let lock = NSLock()
    private var passwordLoadFlags: [Bool] = []
    private var passphraseLoadFlags: [Bool] = []

    var passwordLoadMainThreadFlags: [Bool] {
        lock.withLock { passwordLoadFlags }
    }

    var passphraseLoadMainThreadFlags: [Bool] {
        lock.withLock { passphraseLoadFlags }
    }

    override func loadPassword(account: String) throws -> String? {
        lock.withLock { passwordLoadFlags.append(Thread.isMainThread) }
        return try super.loadPassword(account: account)
    }

    override func loadPassphrase(account: String) throws -> String? {
        lock.withLock { passphraseLoadFlags.append(Thread.isMainThread) }
        return try super.loadPassphrase(account: account)
    }
}

/// Delegates to the isolated test Keychain, failing one selected operation once.
/// The lock protects the only mutable state; the backing service is Sendable.
private final class FailingProfileCredentials: ForwardingProfileCredentials {
    enum Operation: Equatable {
        case savePassword, loadPassword, deletePassword
        case savePassphrase, loadPassphrase, deletePassphrase
    }

    private let lock = NSLock()
    private var failingOperation: Operation?

    init(backing: KeychainService, failingOperation: Operation) {
        self.failingOperation = failingOperation
        super.init(backing: backing)
    }

    override func savePassword(_ password: String, account: String) throws {
        try failIfNeeded(.savePassword)
        try super.savePassword(password, account: account)
    }

    override func loadPassword(account: String) throws -> String? {
        try failIfNeeded(.loadPassword)
        return try super.loadPassword(account: account)
    }

    override func deletePassword(account: String) throws {
        try failIfNeeded(.deletePassword)
        try super.deletePassword(account: account)
    }

    override func savePassphrase(_ passphrase: String, account: String) throws {
        try failIfNeeded(.savePassphrase)
        try super.savePassphrase(passphrase, account: account)
    }

    override func loadPassphrase(account: String) throws -> String? {
        try failIfNeeded(.loadPassphrase)
        return try super.loadPassphrase(account: account)
    }

    override func deletePassphrase(account: String) throws {
        try failIfNeeded(.deletePassphrase)
        try super.deletePassphrase(account: account)
    }

    private func failIfNeeded(_ operation: Operation) throws {
        try lock.withLock {
            guard failingOperation == operation else { return }
            failingOperation = nil
            throw KeychainServiceError.unexpectedStatus(errSecInteractionNotAllowed)
        }
    }
}

/// Blocks password reads until the test releases them. The wait runs inside
/// the credential operation, so production code decides which executor is blocked.
private final class BlockingPasswordLoadProfileCredentials: ForwardingProfileCredentials {
    let loadStarted = DispatchSemaphore(value: 0)
    let releaseLoad = DispatchSemaphore(value: 0)

    override func loadPassword(account: String) throws -> String? {
        loadStarted.signal()
        releaseLoad.wait()
        return try super.loadPassword(account: account)
    }
}
