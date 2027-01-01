import Security
import XCTest
@testable import DockBridge

final class ConnectionStoreTests: XCTestCase {
    private var baseDirectory: URL!
    private var signingKeyStore: ProfileTrustSigningKeyStore!
    private var trustStore: ProfileTrustStore!
    private var keychain: KeychainService!
    private var encryptionService: ProfileEncryptionService!
    private var store: ConnectionStore!

    override func setUp() {
        super.setUp()
        baseDirectory = FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString, isDirectory: true)
        signingKeyStore = ProfileTrustSigningKeyStore(
            serviceName: "com.dockbridge.tests.\(UUID().uuidString)",
            operations: InMemoryProfileTrustKeychain().operations
        )
        trustStore = ProfileTrustStore(
            baseDirectory: baseDirectory,
            signingKeyStore: signingKeyStore
        )
        keychain = KeychainService(serviceName: "com.dockbridge.tests.\(UUID().uuidString)")
        encryptionService = ProfileEncryptionService(keychain: keychain)
        store = ConnectionStore(
            baseDirectory: baseDirectory,
            trustStore: trustStore,
            encryptionService: encryptionService
        )
    }

    override func tearDown() {
        try? signingKeyStore.deleteKey()
        try? keychain.deleteKeyData(account: ProfileEncryptionService.masterKeyAccount)
        try? FileManager.default.removeItem(at: baseDirectory)
        super.tearDown()
    }

    func testSaveProfilesSetsPermissionsTo0600() throws {
        let profile = ConnectionProfile(
            name: "Test",
            host: "example.com",
            username: "user"
        )

        try store.saveProfiles([profile])

        let attributes = try FileManager.default.attributesOfItem(atPath: storeProfilesPath)
        let permissions = (attributes[.posixPermissions] as? NSNumber)?.intValue
        XCTAssertEqual(permissions, Int(0o600))
    }

    func testSaveProfilesDoesNotPersistPlaintextMetadata() throws {
        let profile = ConnectionProfile(
            name: "Production",
            host: "secret-host.example.com",
            username: "deploy-user"
        )

        try store.saveProfiles([profile])

        let onDisk = try String(contentsOf: URL(fileURLWithPath: storeProfilesPath), encoding: .utf8)
        XCTAssertFalse(onDisk.contains("secret-host.example.com"))
        XCTAssertFalse(onDisk.contains("deploy-user"))
        XCTAssertTrue(onDisk.contains(EncryptedProfilesEnvelope.formatIdentifier))
    }

    func testLoadHydratesFreshPrivateKeyBookmarkWithoutRewritingCiphertext() throws {
        try FileManager.default.createDirectory(at: baseDirectory, withIntermediateDirectories: true)
        let keyURL = baseDirectory.appendingPathComponent("id_test")
        try Data().write(to: keyURL)
        let bookmark = try SecurityScopedBookmarkService.shared.createBookmark(for: keyURL, readOnly: true)
        let profile = ConnectionProfile(
            name: "Test",
            host: "example.com",
            username: "user",
            authType: .privateKey,
            privateKeyBookmark: bookmark
        )
        try store.saveProfiles([profile], updateTrust: false)
        let profilesURL = URL(fileURLWithPath: storeProfilesPath)
        let before = try Data(contentsOf: profilesURL)

        let loaded = try XCTUnwrap(store.loadProfiles().first)

        XCTAssertEqual(loaded.privateKeyBookmark, bookmark)
        XCTAssertEqual(loaded.privateKeyPath.map { URL(fileURLWithPath: $0).lastPathComponent }, "id_test")
        XCTAssertEqual(try Data(contentsOf: profilesURL), before)
    }

    func testStalePrivateKeyRefreshUsesTheMutationWrite() throws {
        let keys = CountingProfileEncryptionKeyStore()
        let encryption = ProfileEncryptionService(keychain: keys)
        let store = ConnectionStore(baseDirectory: baseDirectory, trustStore: trustStore, encryptionService: encryption)
        try FileManager.default.createDirectory(at: baseDirectory, withIntermediateDirectories: true)
        let original = baseDirectory.appendingPathComponent("id_original")
        let moved = baseDirectory.appendingPathComponent("id_moved")
        try Data().write(to: original)
        let bookmark = try SecurityScopedBookmarkService.shared.createBookmark(for: original, readOnly: true)
        let keyProfile = ConnectionProfile(
            name: "Key", host: "example.com", username: "user", authType: .privateKey, privateKeyBookmark: bookmark
        )
        let other = ConnectionProfile(name: "Other", host: "other.example.com", username: "user")
        try store.saveProfiles([keyProfile], updateTrust: false)

        // #1667: Compare warmed master-key cache checks. A redundant encryption performs extra checks.
        let freshStart = keys.revisionReadCount
        _ = try store.upsert(other)
        let freshChecks = keys.revisionReadCount - freshStart

        try FileManager.default.moveItem(at: original, to: moved)
        var stale = false
        _ = try URL(
            resolvingBookmarkData: bookmark, options: .withSecurityScope, relativeTo: nil, bookmarkDataIsStale: &stale
        )
        try XCTSkipUnless(stale, "The filesystem did not mark the relocated bookmark stale")
        let profilesURL = URL(fileURLWithPath: storeProfilesPath)
        let readRefreshed = try XCTUnwrap(store.loadProfiles().first?.privateKeyBookmark)
        XCTAssertNotEqual(readRefreshed, bookmark)
        let afterRead = try JSONDecoder().decode(EncryptedProfilesEnvelope.self, from: Data(contentsOf: profilesURL))
        XCTAssertEqual(try encryption.decrypt(afterRead).first?.privateKeyBookmark, readRefreshed)

        try store.saveProfiles([keyProfile], updateTrust: false)
        let staleStart = keys.revisionReadCount
        let updated = try store.upsert(other)
        XCTAssertEqual(keys.revisionReadCount - staleStart, freshChecks)
        let refreshed = try XCTUnwrap(updated.first?.privateKeyBookmark)
        XCTAssertNotEqual(refreshed, bookmark)
        let ciphertext = try Data(contentsOf: profilesURL)
        let envelope = try JSONDecoder().decode(EncryptedProfilesEnvelope.self, from: ciphertext)
        XCTAssertEqual(try encryption.decrypt(envelope).first?.privateKeyBookmark, refreshed)
    }

    func testSaveProfilesRefreshesExistingTrustInOneBatchAndKeepsUnrelatedTrust() throws {
        for count in [1, 16] {
            let reads = configureCountingTrustStore()
            let profiles = (0..<count).map {
                ConnectionProfile(name: "Profile \($0)", host: "old\($0).example.com", username: "user")
            }
            let unrelated = ConnectionProfile(name: "Unrelated", host: "keep.example.com", username: "user")
            let added = ConnectionProfile(name: "New", host: "new.example.com", username: "user")
            try store.seedInitialTrust(for: profiles + [unrelated])
            let updated = profiles.map { profile in
                var profile = profile
                profile.host = "updated-\(profile.host)"
                return profile
            }
            let readsBefore = reads.count

            try store.saveProfiles(updated + [added])

            XCTAssertEqual(reads.count - readsBefore, 0, "Batch size: \(count)")
            XCTAssertEqual(try trustStore.loadTrustedEndpoints(), Dictionary(
                uniqueKeysWithValues: (updated + [unrelated]).map { ($0.id, TrustedProfileEndpoint(profile: $0)) }
            ))
            let result = try store.loadProfilesWithEndpointCheck()
            XCTAssertEqual(result.profiles, updated + [added])
            XCTAssertTrue(result.endpointChanges.isEmpty)
            XCTAssertEqual(result.pendingNewProfileTrust, [added])
        }
    }

    func testUpsertRefreshesTrustOnceRegardlessOfProfileCount() throws {
        for count in [1, 16] {
            let reads = configureCountingTrustStore()
            var profiles = (0..<count).map {
                ConnectionProfile(name: "Profile \($0)", host: "host\($0).example.com", username: "user")
            }
            try store.saveProfiles(profiles, updateTrust: false)
            try store.seedInitialTrust(for: profiles)
            profiles[0].port = 2222
            let readsBefore = reads.count

            XCTAssertEqual(try store.upsert(profiles[0]), profiles)

            XCTAssertEqual(reads.count - readsBefore, 0, "Profile count: \(count)")
            XCTAssertEqual(try trustStore.loadTrustedEndpoints(), Dictionary(
                uniqueKeysWithValues: profiles.map { ($0.id, TrustedProfileEndpoint(profile: $0)) }
            ))
        }
    }

    func testTrustProfilesMergesBatchWithOneVerificationAndSignature() throws {
        for count in [1, 16] {
            let reads = configureCountingTrustStore()
            let existing = ConnectionProfile(name: "Existing", host: "old.example.com", username: "user")
            let unrelated = ConnectionProfile(name: "Unrelated", host: "keep.example.com", username: "user")
            try store.seedInitialTrust(for: [existing, unrelated])
            var updated = existing
            updated.username = "new-user"
            let added = (0..<count).map {
                ConnectionProfile(name: "New \($0)", host: "new\($0).example.com", username: "user")
            }
            let readsBefore = reads.count

            try store.trustProfiles(added + [updated])

            XCTAssertEqual(reads.count - readsBefore, 0, "Batch size: \(count)")
            XCTAssertEqual(try trustStore.loadTrustedEndpoints(), Dictionary(
                uniqueKeysWithValues: (added + [updated, unrelated]).map { ($0.id, TrustedProfileEndpoint(profile: $0)) }
            ))
        }
    }

    func testEmptyTrustBatchAndDisabledRefreshDoNotReadTrustStore() throws {
        let reads = configureCountingTrustStore()
        let profile = ConnectionProfile(name: "Test", host: "example.com", username: "user")
        let trustURL = baseDirectory.appendingPathComponent("trusted_endpoints.json")
        try FileManager.default.createDirectory(at: baseDirectory, withIntermediateDirectories: true)
        let corruptTrust = Data("not-json".utf8)
        try corruptTrust.write(to: trustURL)

        try store.trustProfiles([])
        try store.saveProfiles([profile], updateTrust: false)

        XCTAssertEqual(reads.count, 0)
        XCTAssertEqual(try Data(contentsOf: trustURL), corruptTrust)
    }

    func testSaveProfilesDoesNotRewriteTrustWhenNoProfilesMatch() throws {
        let reads = configureCountingTrustStore()
        let unrelated = ConnectionProfile(name: "Unrelated", host: "keep.example.com", username: "user")
        let added = ConnectionProfile(name: "New", host: "new.example.com", username: "user")
        try store.seedInitialTrust(for: [unrelated])
        let trustURL = baseDirectory.appendingPathComponent("trusted_endpoints.json")
        let originalTrust = try Data(contentsOf: trustURL)
        let readsBefore = reads.count

        try store.saveProfiles([added])

        XCTAssertEqual(reads.count - readsBefore, 0)
        XCTAssertEqual(try Data(contentsOf: trustURL), originalTrust)
        XCTAssertEqual(try trustStore.loadTrustedEndpoints(), [unrelated.id: TrustedProfileEndpoint(profile: unrelated)])
    }

    func testTrustBatchFailurePropagatesButDoesNotFailProfileSave() throws {
        let profiles = [
            ConnectionProfile(name: "First", host: "first.example.com", username: "user"),
            ConnectionProfile(name: "Second", host: "second.example.com", username: "user"),
        ]
        try store.seedInitialTrust(for: profiles)
        let trustURL = baseDirectory.appendingPathComponent("trusted_endpoints.json")
        let corruptTrust = Data("not-json".utf8)
        try corruptTrust.write(to: trustURL)

        // A malformed store is reported as verificationFailed so the trust
        // flow can re-confirm it (issue #1378); the batch still propagates.
        XCTAssertThrowsError(try store.trustProfiles(profiles)) { error in
            guard case ProfileTrustStoreError.verificationFailed = error else {
                return XCTFail("Expected verificationFailed, got \(error)")
            }
        }
        try store.saveProfiles(profiles)

        let envelope = try JSONDecoder().decode(
            EncryptedProfilesEnvelope.self,
            from: Data(contentsOf: URL(fileURLWithPath: storeProfilesPath))
        )
        XCTAssertEqual(try encryptionService.decrypt(envelope).map { $0.toConnectionProfile() }, profiles)
        XCTAssertEqual(try Data(contentsOf: trustURL), corruptTrust)
    }

    private func configureCountingTrustStore() -> TrustSigningKeyReadCounter {
        let reads = TrustSigningKeyReadCounter()
        let countingKeyStore = ProfileTrustSigningKeyStore(
            operations: .init(
                copyMatching: { reads.copyMatching($0, $1) },
                add: { _ in errSecSuccess },
                delete: { _ in errSecSuccess }
            )
        )
        trustStore = ProfileTrustStore(baseDirectory: baseDirectory, signingKeyStore: countingKeyStore)
        store = ConnectionStore(
            baseDirectory: baseDirectory,
            trustStore: trustStore,
            encryptionService: encryptionService
        )
        return reads
    }

    func testDeleteRewritesTrustOnceRegardlessOfProfileCount() throws {
        var deleteReadsByCount: [Int: Int] = [:]
        for count in [1, 16] {
            let reads = configureCountingTrustStore()
            let profiles = (0..<count).map {
                ConnectionProfile(name: "Profile \($0)", host: "host\($0).example.com", username: "user")
            }
            try store.saveProfiles(profiles, updateTrust: false)
            try store.seedInitialTrust(for: profiles)

            // Baseline: the cost of the single trust-store rewrite that
            // delete is expected to perform, measured rather than hard-coded.
            let baselineStart = reads.count
            try trustStore.removeTrust(for: UUID())
            let removeTrustReads = reads.count - baselineStart

            let readsBefore = reads.count
            _ = try store.delete(id: profiles[0].id)
            let deleteReads = reads.count - readsBefore

            XCTAssertEqual(deleteReads, removeTrustReads, "Profile count: \(count)")
            deleteReadsByCount[count] = deleteReads
            XCTAssertEqual(
                try trustStore.loadTrustedEndpoints(),
                Dictionary(uniqueKeysWithValues: profiles.dropFirst().map {
                    ($0.id, TrustedProfileEndpoint(profile: $0))
                })
            )
        }
        XCTAssertEqual(deleteReadsByCount[1], deleteReadsByCount[16], "reads must not depend on profile count")
    }

    func testDeleteLeavesPendingEndpointChangesOfOtherProfilesUntouched() throws {
        let pending = ConnectionProfile(name: "Pending", host: "trusted.example.com", username: "user")
        let removed = ConnectionProfile(name: "Removed", host: "removed.example.com", username: "user")
        try store.saveProfiles([pending, removed], updateTrust: false)
        try store.seedInitialTrust(for: [pending, removed])

        // The stored profile now points at a new host, but its trust entry still
        // records the old one: an endpoint change awaiting user confirmation.
        var moved = pending
        moved.host = "moved.example.com"
        try store.saveProfiles([moved, removed], updateTrust: false)

        _ = try store.delete(id: removed.id)

        // Deleting an unrelated profile must neither accept nor drop the change.
        XCTAssertEqual(
            try trustStore.loadTrustedEndpoints(),
            [pending.id: TrustedProfileEndpoint(profile: pending)]
        )
    }

    func testDeleteRemovesProfileAndOnlyItsTrust() throws {
        let removed = ConnectionProfile(name: "Removed", host: "removed.example.com", username: "user")
        let remaining = ConnectionProfile(name: "Remaining", host: "remaining.example.com", username: "user")
        try store.saveProfiles([removed, remaining])
        try store.seedInitialTrust(for: [removed, remaining])

        XCTAssertEqual(try store.delete(id: removed.id), [remaining])
        XCTAssertEqual(try store.loadProfiles(), [remaining])
        XCTAssertEqual(
            try trustStore.loadTrustedEndpoints(),
            [remaining.id: TrustedProfileEndpoint(profile: remaining)]
        )

        XCTAssertTrue(try store.delete(id: remaining.id).isEmpty)
        XCTAssertTrue(try store.loadProfiles().isEmpty)
        XCTAssertTrue(try trustStore.loadTrustedEndpoints().isEmpty)
    }

    func testDeleteSucceedsWhenTrustRemovalFailsAndCanRetryAfterRecovery() throws {
        let removed = ConnectionProfile(name: "Removed", host: "removed.example.com", username: "user")
        let remaining = ConnectionProfile(name: "Remaining", host: "remaining.example.com", username: "user")
        try store.saveProfiles([removed, remaining])
        try store.seedInitialTrust(for: [removed, remaining])
        let trustURL = baseDirectory.appendingPathComponent("trusted_endpoints.json", isDirectory: false)
        let originalTrust = try Data(contentsOf: trustURL)
        let corruptTrust = Data("not-json".utf8)
        try corruptTrust.write(to: trustURL)
        XCTAssertThrowsError(try trustStore.removeTrust(for: removed.id))

        let profiles = try store.delete(id: removed.id)

        XCTAssertEqual(profiles, [remaining])
        // Check the committed profiles independently of the broken trust store.
        let envelope = try JSONDecoder().decode(
            EncryptedProfilesEnvelope.self,
            from: Data(contentsOf: URL(fileURLWithPath: storeProfilesPath))
        )
        let persisted = try encryptionService.decrypt(envelope).map { $0.toConnectionProfile() }
        XCTAssertEqual(persisted, [remaining])
        XCTAssertEqual(try Data(contentsOf: trustURL), corruptTrust)

        // Restoring the trust store allows an explicit retry even though the
        // profile was already removed by the first call.
        try originalTrust.write(to: trustURL)
        XCTAssertEqual(try store.delete(id: removed.id), [remaining])
        XCTAssertEqual(
            try trustStore.loadTrustedEndpoints(),
            [remaining.id: TrustedProfileEndpoint(profile: remaining)]
        )
    }

    func testDeleteStillThrowsWhenProfilesCannotBeSavedAndKeepsTrust() throws {
        let profile = ConnectionProfile(name: "Test", host: "example.com", username: "user")
        try store.seedInitialTrust(for: [profile])
        // A regular file in place of the base directory deterministically
        // prevents saving profiles without relying on filesystem permissions.
        let blockedDirectory = baseDirectory.appendingPathComponent("not-a-directory", isDirectory: false)
        try Data("blocked".utf8).write(to: blockedDirectory)
        let blockedStore = ConnectionStore(
            baseDirectory: blockedDirectory,
            trustStore: trustStore,
            encryptionService: encryptionService
        )

        XCTAssertThrowsError(try blockedStore.delete(id: profile.id))
        XCTAssertEqual(
            try trustStore.loadTrustedEndpoints(),
            [profile.id: TrustedProfileEndpoint(profile: profile)]
        )
    }

    func testDeleteStillThrowsWhenProfilesCannotBeReadAndKeepsTrust() throws {
        let profile = ConnectionProfile(name: "Test", host: "example.com", username: "user")
        try store.saveProfiles([profile])
        try store.seedInitialTrust(for: [profile])
        let corruptProfiles = Data("not-json".utf8)
        try corruptProfiles.write(to: URL(fileURLWithPath: storeProfilesPath))

        XCTAssertThrowsError(try store.delete(id: profile.id)) { error in
            guard case ConnectionStoreError.readFailed = error else {
                return XCTFail("Expected readFailed, got \(error)")
            }
        }
        XCTAssertEqual(try Data(contentsOf: URL(fileURLWithPath: storeProfilesPath)), corruptProfiles)
        XCTAssertEqual(
            try trustStore.loadTrustedEndpoints(),
            [profile.id: TrustedProfileEndpoint(profile: profile)]
        )
    }

    func testLoadProfilesReportsKeyReadDeniedWithoutCorruptionGuidanceAndCanRetry() throws {
        let profile = ConnectionProfile(name: "Retry", host: "example.com", username: "user")
        try store.saveProfiles([profile])
        let profilesURL = URL(fileURLWithPath: storeProfilesPath)
        let originalData = try Data(contentsOf: profilesURL)
        let originalKey = try XCTUnwrap(keychain.loadKeyData(account: ProfileEncryptionService.masterKeyAccount))
        let statuses: [OSStatus] = [
            errSecAuthFailed, errSecInteractionNotAllowed, errSecMissingEntitlement, errSecNotAvailable,
        ]

        for status in statuses {
            let deniedStore = ConnectionStore(
                baseDirectory: baseDirectory,
                trustStore: trustStore,
                encryptionService: ProfileEncryptionService(
                    keychain: ReadDeniedProfileEncryptionKeyStore(status: status)
                )
            )
            let expectedMessage = KeychainServiceError.keyReadDenied(status).localizedDescription
            XCTAssertThrowsError(try deniedStore.loadProfiles()) { error in
                guard case ConnectionStoreError.readFailed(let message) = error else {
                    return XCTFail("Expected readFailed, got \(error)")
                }
                XCTAssertEqual(message, expectedMessage)
                XCTAssertEqual(
                    error.localizedDescription,
                    ConnectionStoreError.readFailed(expectedMessage).localizedDescription
                )
                XCTAssertNotEqual(error.localizedDescription, ConnectionStoreError.corruptEncryptedStore.localizedDescription)
            }
            XCTAssertEqual(try Data(contentsOf: profilesURL), originalData)
            XCTAssertEqual(try keychain.loadKeyData(account: ProfileEncryptionService.masterKeyAccount), originalKey)
        }

        XCTAssertEqual(try store.loadProfiles(), [profile])
    }

    func testLoadProfilesStillReportsCorruptionForMissingMasterKey() throws {
        let profile = ConnectionProfile(name: "Missing key", host: "example.com", username: "user")
        try store.saveProfiles([profile])
        let profilesURL = URL(fileURLWithPath: storeProfilesPath)
        let originalData = try Data(contentsOf: profilesURL)
        try keychain.deleteKeyData(account: ProfileEncryptionService.masterKeyAccount)

        XCTAssertThrowsError(try store.loadProfiles()) { error in
            guard case ConnectionStoreError.corruptEncryptedStore = error else {
                return XCTFail("Expected corruptEncryptedStore, got \(error)")
            }
        }
        XCTAssertEqual(try Data(contentsOf: profilesURL), originalData)
        XCTAssertNil(try keychain.loadKeyData(account: ProfileEncryptionService.masterKeyAccount))
    }

    func testSaveProfilesRefusesToOverwriteExistingStoreWhenMasterKeyMissing() throws {
        let originalProfile = ConnectionProfile(name: "Original", host: "original.example.com", username: "user")
        let replacementProfile = ConnectionProfile(name: "Replacement", host: "replacement.example.com", username: "user")
        try store.saveProfiles([originalProfile])
        let profilesURL = URL(fileURLWithPath: storeProfilesPath)
        let originalData = try Data(contentsOf: profilesURL)
        let originalKey = try XCTUnwrap(keychain.loadKeyData(account: ProfileEncryptionService.masterKeyAccount))

        try keychain.deleteKeyData(account: ProfileEncryptionService.masterKeyAccount)

        XCTAssertThrowsError(try store.saveProfiles([replacementProfile])) { error in
            guard case ConnectionStoreError.writeFailed(let message) = error else {
                return XCTFail("Expected writeFailed, got \(error)")
            }
            XCTAssertTrue(
                message.contains(String(localized: "Master encryption key is missing from Keychain.")),
                "Unexpected error message: \(message)"
            )
        }
        XCTAssertEqual(try Data(contentsOf: profilesURL), originalData)
        XCTAssertNil(try keychain.loadKeyData(account: ProfileEncryptionService.masterKeyAccount))

        // Restoring the original key recovers the untouched encrypted store.
        try keychain.saveKeyData(originalKey, account: ProfileEncryptionService.masterKeyAccount)
        XCTAssertEqual(try store.loadProfiles(), [originalProfile])
    }

    func testLoadProfilesStillReportsCorruptionForTamperedCiphertext() throws {
        let profile = ConnectionProfile(name: "Tampered", host: "example.com", username: "user")
        try store.saveProfiles([profile])
        let profilesURL = URL(fileURLWithPath: storeProfilesPath)
        let envelope = try JSONDecoder().decode(
            EncryptedProfilesEnvelope.self, from: Data(contentsOf: profilesURL)
        )
        var tamperedPayload = envelope.payload
        // Alter the authentication tag while keeping the envelope and sealed-box format valid.
        let lastIndex = try XCTUnwrap(tamperedPayload.indices.last)
        tamperedPayload[lastIndex] ^= 0x01
        let tamperedData = try JSONEncoder().encode(EncryptedProfilesEnvelope(payload: tamperedPayload))
        try tamperedData.write(to: profilesURL)

        XCTAssertThrowsError(try store.loadProfiles()) { error in
            guard case ConnectionStoreError.corruptEncryptedStore = error else {
                return XCTFail("Expected corruptEncryptedStore, got \(error)")
            }
        }
        XCTAssertEqual(try Data(contentsOf: profilesURL), tamperedData)
    }

    func testLoadProfilesMigratesLegacyPlaintextFile() throws {
        let profileID = UUID()
        let legacyJSON = """
        [
          {
            "id": "\(profileID.uuidString)",
            "name": "Legacy",
            "host": "legacy.example.com",
            "port": 22,
            "username": "legacy-user",
            "authType": "password",
            "privateKeyPath": "/Users/test/.ssh/id_rsa"
          }
        ]
        """

        try FileManager.default.createDirectory(at: baseDirectory, withIntermediateDirectories: true)
        try legacyJSON.write(to: URL(fileURLWithPath: storeProfilesPath), atomically: true, encoding: .utf8)

        let loaded = try store.loadProfiles()

        XCTAssertEqual(loaded.count, 1)
        XCTAssertEqual(loaded[0].id, profileID)
        XCTAssertEqual(loaded[0].host, "legacy.example.com")
        XCTAssertEqual(loaded[0].username, "legacy-user")
        XCTAssertNil(loaded[0].privateKeyPath)

        let onDisk = try String(contentsOf: URL(fileURLWithPath: storeProfilesPath), encoding: .utf8)
        XCTAssertFalse(onDisk.contains("legacy.example.com"))
        XCTAssertTrue(onDisk.contains(EncryptedProfilesEnvelope.formatIdentifier))
    }

    func testConcurrentLegacyMigrationLeavesNoPlaintextBackup() throws {
        // Given: a legacy plaintext store and many concurrent readers that may
        // enter the one-way migration together
        let profileID = UUID()
        let legacyJSON = """
        [{"id": "\(profileID.uuidString)", "name": "Legacy",
          "host": "legacy.example.com", "port": 22, "username": "legacy-user",
          "authType": "password"}]
        """
        try FileManager.default.createDirectory(at: baseDirectory, withIntermediateDirectories: true)
        try legacyJSON.write(
            to: URL(fileURLWithPath: storeProfilesPath),
            atomically: true,
            encoding: .utf8
        )

        let errors = Errors()
        DispatchQueue.concurrentPerform(iterations: 8) { _ in
            do {
                let loaded = try self.store.loadProfiles()
                if loaded.map(\.id) != [profileID] {
                    errors.append("unexpected profiles: \(loaded.map(\.id))")
                }
            } catch {
                errors.append(error.localizedDescription)
            }
        }

        // Then: every reader succeeds, the store is migrated exactly once,
        // and no plaintext migration backup remains.
        XCTAssertEqual(errors.values, [])
        let onDisk = try String(contentsOf: URL(fileURLWithPath: storeProfilesPath), encoding: .utf8)
        XCTAssertTrue(onDisk.contains(EncryptedProfilesEnvelope.formatIdentifier))
        XCTAssertFalse(onDisk.contains("legacy.example.com"))
        let backups = try FileManager.default
            .contentsOfDirectory(atPath: baseDirectory.path)
            .filter { $0.hasPrefix("profiles.json.bak-") }
        XCTAssertTrue(backups.isEmpty)
    }

    func testLegacyMigrationDoesNotLoseConcurrentUpsertsOrDeletes() throws {
        // Given: a legacy plaintext store holding a profile that will be deleted
        let doomedID = UUID()
        let legacyJSON = """
        [{"id": "\(doomedID.uuidString)", "name": "Legacy",
          "host": "legacy.example.com", "port": 22, "username": "legacy-user",
          "authType": "password"}]
        """
        try FileManager.default.createDirectory(at: baseDirectory, withIntermediateDirectories: true)
        try legacyJSON.write(
            to: URL(fileURLWithPath: storeProfilesPath),
            atomically: true,
            encoding: .utf8
        )
        let added = (0..<4).map { index in
            ConnectionProfile(
                name: "Added \(index)",
                host: "added\(index).example.com",
                username: "user",
                authType: .password
            )
        }

        // When: migrating reads race with upserts and a delete
        let errors = Errors()
        DispatchQueue.concurrentPerform(iterations: 12) { index in
            do {
                switch index {
                case 0..<4:
                    _ = try self.store.upsert(added[index])
                case 4:
                    _ = try self.store.delete(id: doomedID)
                default:
                    _ = try self.store.loadProfiles()
                }
            } catch {
                errors.append(error.localizedDescription)
            }
        }

        // Then: every upsert survives, the delete sticks, and the store is encrypted
        XCTAssertEqual(errors.values, [])
        let loaded = try store.loadProfiles()
        XCTAssertEqual(Set(loaded.map(\.id)), Set(added.map(\.id)))
        let onDisk = try String(contentsOf: URL(fileURLWithPath: storeProfilesPath), encoding: .utf8)
        XCTAssertTrue(onDisk.contains(EncryptedProfilesEnvelope.formatIdentifier))
        XCTAssertFalse(onDisk.contains("legacy.example.com"))
    }

    func testLegacyMigrationDeletesExistingPlaintextBackups() throws {
        let profileID = UUID()
        let legacyJSON = """
        [{"id": "\(profileID.uuidString)", "name": "Legacy",
          "host": "legacy.example.com", "port": 22, "username": "legacy-user",
          "authType": "password"}]
        """
        try FileManager.default.createDirectory(at: baseDirectory, withIntermediateDirectories: true)
        let url = URL(fileURLWithPath: storeProfilesPath)
        try legacyJSON.write(to: url, atomically: true, encoding: .utf8)
        for name in ["profiles.json.bak-2025-01-01T00-00-00Z", "profiles.json.bak-2025-01-01T00-00-00Z-1"] {
            try legacyJSON.write(
                to: baseDirectory.appendingPathComponent(name),
                atomically: true,
                encoding: .utf8
            )
        }

        _ = try store.loadProfiles()

        let backups = try FileManager.default
            .contentsOfDirectory(atPath: baseDirectory.path)
            .filter { $0.hasPrefix("profiles.json.bak-") }
        XCTAssertTrue(backups.isEmpty)
        let onDisk = try String(contentsOf: url, encoding: .utf8)
        XCTAssertTrue(onDisk.contains(EncryptedProfilesEnvelope.formatIdentifier))
        XCTAssertFalse(onDisk.contains("legacy.example.com"))
    }

    func testEncryptedStoreLoadDeletesLegacyPlaintextBackups() throws {
        let profile = ConnectionProfile(
            name: "Encrypted",
            host: "encrypted.example.com",
            username: "user",
            authType: .password
        )
        try store.saveProfiles([profile])
        let plaintextBackup = """
        [{"id": "\(UUID().uuidString)", "name": "Legacy",
          "host": "legacy-backup.example.com", "port": 22, "username": "legacy-user",
          "authType": "password"}]
        """
        try plaintextBackup.write(
            to: baseDirectory.appendingPathComponent("profiles.json.bak-2025-01-01T00-00-00Z"),
            atomically: true,
            encoding: .utf8
        )

        XCTAssertEqual(try store.loadProfiles().map(\.id), [profile.id])

        let backups = try FileManager.default
            .contentsOfDirectory(atPath: baseDirectory.path)
            .filter { $0.hasPrefix("profiles.json.bak-") }
        XCTAssertTrue(backups.isEmpty)
    }

    func testEncryptedStoreLoadPreservesNonGeneratedBackupNamesAndNonFiles() throws {
        let profile = ConnectionProfile(
            name: "Encrypted",
            host: "encrypted.example.com",
            username: "user",
            authType: .password
        )
        try store.saveProfiles([profile])
        let generatedBackup = baseDirectory.appendingPathComponent(
            "profiles.json.bak-2025-01-01T00-00-00Z",
            isDirectory: false
        )
        try Data("plaintext backup".utf8).write(to: generatedBackup)
        let manualBackup = baseDirectory.appendingPathComponent(
            "profiles.json.bak-manual-copy",
            isDirectory: false
        )
        try Data("manual backup".utf8).write(to: manualBackup)
        let extensionlessBackup = baseDirectory.appendingPathComponent(
            "profiles.json.bak",
            isDirectory: false
        )
        try Data("extensionless backup".utf8).write(to: extensionlessBackup)
        let backupNamedDirectory = baseDirectory.appendingPathComponent(
            "profiles.json.bak-2025-01-01T00-00-01Z",
            isDirectory: true
        )
        try FileManager.default.createDirectory(at: backupNamedDirectory, withIntermediateDirectories: false)

        XCTAssertEqual(try store.loadProfiles().map(\.id), [profile.id])

        XCTAssertFalse(FileManager.default.fileExists(atPath: generatedBackup.path))
        XCTAssertTrue(FileManager.default.fileExists(atPath: manualBackup.path))
        XCTAssertTrue(FileManager.default.fileExists(atPath: extensionlessBackup.path))
        var isDirectory: ObjCBool = false
        XCTAssertTrue(FileManager.default.fileExists(atPath: backupNamedDirectory.path, isDirectory: &isDirectory))
        XCTAssertTrue(isDirectory.boolValue)
        XCTAssertEqual(try store.loadProfiles().map(\.id), [profile.id])
    }

    func testEncryptedStoreReadFailurePreservesLegacyPlaintextBackup() throws {
        let profile = ConnectionProfile(
            name: "Encrypted",
            host: "encrypted.example.com",
            username: "user",
            authType: .password
        )
        try store.saveProfiles([profile])
        let backupURL = baseDirectory.appendingPathComponent(
            "profiles.json.bak-2025-01-01T00-00-00Z",
            isDirectory: false
        )
        try Data("plaintext backup".utf8).write(to: backupURL)
        let deniedStore = ConnectionStore(
            baseDirectory: baseDirectory,
            trustStore: trustStore,
            encryptionService: ProfileEncryptionService(
                keychain: ReadDeniedProfileEncryptionKeyStore(status: errSecInteractionNotAllowed)
            )
        )

        XCTAssertThrowsError(try deniedStore.loadProfiles())

        XCTAssertTrue(FileManager.default.fileExists(atPath: backupURL.path))
    }

    func testLegacyMigrationWriteFailurePreservesLegacyPlaintextBackup() throws {
        let profileID = UUID()
        let legacyJSON = """
        [{"id": "\(profileID.uuidString)", "name": "Legacy",
          "host": "legacy.example.com", "port": 22, "username": "legacy-user",
          "authType": "password"}]
        """
        try FileManager.default.createDirectory(at: baseDirectory, withIntermediateDirectories: true)
        try legacyJSON.write(to: URL(fileURLWithPath: storeProfilesPath), atomically: true, encoding: .utf8)
        let backupURL = baseDirectory.appendingPathComponent(
            "profiles.json.bak-2025-01-01T00-00-00Z",
            isDirectory: false
        )
        try Data("plaintext backup".utf8).write(to: backupURL)
        let deniedStore = ConnectionStore(
            baseDirectory: baseDirectory,
            trustStore: trustStore,
            encryptionService: ProfileEncryptionService(
                keychain: ReadDeniedProfileEncryptionKeyStore(status: errSecInteractionNotAllowed)
            )
        )

        XCTAssertThrowsError(try deniedStore.loadProfiles()) { error in
            guard case ConnectionStoreError.writeFailed = error else {
                return XCTFail("Expected writeFailed, got \(error)")
            }
        }
        XCTAssertTrue(FileManager.default.fileExists(atPath: backupURL.path))
    }

    func testLegacyBackupDeletionFailureDoesNotMakeProfilesUnreadable() throws {
        let profile = ConnectionProfile(
            name: "Encrypted",
            host: "encrypted.example.com",
            username: "user",
            authType: .password
        )
        try store.saveProfiles([profile])
        let backupURL = baseDirectory.appendingPathComponent(
            "profiles.json.bak-2025-01-01T00-00-00Z",
            isDirectory: false
        )
        try Data("plaintext backup".utf8).write(to: backupURL)
        try FileManager.default.setAttributes(
            [.posixPermissions: NSNumber(value: Int16(0o555))],
            ofItemAtPath: baseDirectory.path
        )
        defer {
            try? FileManager.default.setAttributes(
                [.posixPermissions: NSNumber(value: Int16(0o755))],
                ofItemAtPath: baseDirectory.path
            )
        }

        XCTAssertEqual(try store.loadProfiles().map(\.id), [profile.id])
        XCTAssertTrue(FileManager.default.fileExists(atPath: backupURL.path))
    }

    private final class Errors: @unchecked Sendable {
        private let lock = NSLock()
        private var messages: [String] = []

        var values: [String] { lock.withLock { messages } }

        func append(_ message: String) {
            lock.withLock { messages.append(message) }
        }
    }

    func testLoadProfilesMigratesExistingFilePermissionsTo0600() throws {
        try FileManager.default.createDirectory(at: baseDirectory, withIntermediateDirectories: true)
        try Data("[]".utf8).write(to: URL(fileURLWithPath: storeProfilesPath))

        _ = try store.loadProfiles()

        let attributes = try FileManager.default.attributesOfItem(atPath: storeProfilesPath)
        let permissions = (attributes[.posixPermissions] as? NSNumber)?.intValue
        XCTAssertEqual(permissions, Int(0o600))
    }

    func testLoadProfilesWithEndpointCheckDetectsTamperedHost() throws {
        let profileID = UUID()
        let profile = ConnectionProfile(
            id: profileID,
            name: "Test",
            host: "example.com",
            username: "user"
        )

        try store.saveProfiles([profile])
        try store.seedInitialTrust(for: [profile])

        var tampered = profile
        tampered.host = "evil.example.com"
        try store.saveProfiles([tampered], updateTrust: false)

        let result = try store.loadProfilesWithEndpointCheck()

        XCTAssertEqual(result.profiles.first?.host, "evil.example.com")
        XCTAssertEqual(result.endpointChanges.count, 1)
        XCTAssertEqual(result.endpointChanges[0].trusted.host, "example.com")
        XCTAssertEqual(result.endpointChanges[0].current.host, "evil.example.com")
    }

    func testRestoreTrustedEndpointRevertsTamperedProfile() throws {
        let profileID = UUID()
        let profile = ConnectionProfile(
            id: profileID,
            name: "Test",
            host: "example.com",
            username: "user"
        )

        try store.saveProfiles([profile])
        try store.seedInitialTrust(for: [profile])

        var tampered = profile
        tampered.host = "evil.example.com"
        try store.saveProfiles([tampered], updateTrust: false)

        let change = try XCTUnwrap(try store.loadProfilesWithEndpointCheck().endpointChanges.first)
        let restored = try store.restoreTrustedEndpoint(for: change)

        XCTAssertEqual(restored.first?.host, "example.com")
        XCTAssertTrue(try store.loadProfilesWithEndpointCheck().endpointChanges.isEmpty)
    }

    func testSimultaneousTamperingCannotBypassEndpointWarning() throws {
        let profileID = UUID()
        let profile = ConnectionProfile(
            id: profileID,
            name: "Test",
            host: "example.com",
            username: "user"
        )

        try store.saveProfiles([profile])
        try store.seedInitialTrust(for: [profile])

        var tampered = profile
        tampered.host = "evil.example.com"
        try store.saveProfiles([tampered], updateTrust: false)

        let matchingTrust = [
            profileID.uuidString: TrustedProfileEndpoint(profile: tampered),
        ]
        let trustURL = baseDirectory.appendingPathComponent("trusted_endpoints.json", isDirectory: false)
        try JSONEncoder().encode(matchingTrust).write(to: trustURL)

        // Replacing the signed store with an unsigned one must fail
        // verification instead of being downgraded to initial trust, which
        // would hide the endpoint change (issue #1375).
        XCTAssertThrowsError(try store.loadProfilesWithEndpointCheck()) { error in
            XCTAssertEqual(error as? ProfileTrustStoreError, .verificationFailed)
        }
    }

    func testLoadProfilesRejectsSymlinkedStoreFile() throws {
        let profile = ConnectionProfile(
            name: "Test",
            host: "example.com",
            username: "user"
        )

        try store.saveProfiles([profile])

        let profilesURL = URL(fileURLWithPath: storeProfilesPath)
        let secretURL = baseDirectory.appendingPathComponent("secret-profiles.json", isDirectory: false)
        try FileManager.default.copyItem(at: profilesURL, to: secretURL)
        try FileManager.default.setAttributes(
            [.posixPermissions: NSNumber(value: Int16(0o644))],
            ofItemAtPath: secretURL.path
        )
        try FileManager.default.removeItem(at: profilesURL)
        try FileManager.default.createSymbolicLink(at: profilesURL, withDestinationURL: secretURL)

        XCTAssertThrowsError(try store.loadProfiles()) { error in
            guard case ConnectionStoreError.readFailed(let message) = error else {
                return XCTFail("Expected readFailed, got \(error)")
            }
            XCTAssertEqual(message, String(localized: "Refusing to follow symbolic link."))
        }
        let attributes = try FileManager.default.attributesOfItem(atPath: secretURL.path)
        let permissions = (attributes[.posixPermissions] as? NSNumber)?.intValue
        XCTAssertEqual(permissions, Int(0o644))
    }

    private var storeProfilesPath: String {
        baseDirectory.appendingPathComponent("profiles.json", isDirectory: false).path
    }
}
