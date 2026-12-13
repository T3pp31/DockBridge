import CryptoKit
import Security
import XCTest
@testable import DockBridge

final class ProfileTrustStoreTests: XCTestCase {
    private var baseDirectory: URL!
    private var signingKeyStore: ProfileTrustSigningKeyStore!
    private var trustStore: ProfileTrustStore!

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
    }

    override func tearDown() {
        try? signingKeyStore.deleteKey()
        try? FileManager.default.removeItem(at: baseDirectory)
        super.tearDown()
    }

    func testLegacySigningKeyMigratesWithoutChangingSignatures() throws {
        let backend = InMemoryProfileTrustKeychain()
        let legacyKey = Data(repeating: 42, count: 32)
        backend.legacyKey = legacyKey
        let store = ProfileTrustSigningKeyStore(operations: backend.operations)
        let message = Data("existing trusted endpoints".utf8)
        let signature = HMAC<SHA256>.authenticationCode(
            for: message, using: SymmetricKey(data: legacyKey)
        )
        XCTAssertTrue(try store.hasExistingKey)
        let key = try store.loadOrCreateKey()
        XCTAssertTrue(HMAC<SHA256>.isValidAuthenticationCode(signature, authenticating: message, using: key))
        XCTAssertEqual(backend.protectedKey, legacyKey)
        XCTAssertNil(backend.legacyKey)
        XCTAssertEqual(backend.lastAccessibility, kSecAttrAccessibleWhenUnlockedThisDeviceOnly as String)
    }

    func testNewSigningKeyUsesDataProtectionKeychainAndReloads() throws {
        let backend = InMemoryProfileTrustKeychain()
        let first = ProfileTrustSigningKeyStore(operations: backend.operations)
        let second = ProfileTrustSigningKeyStore(operations: backend.operations)
        let key = try first.loadOrCreateKey().withUnsafeBytes { Data($0) }
        XCTAssertEqual(key.count, 32)
        XCTAssertEqual(backend.protectedKey, key)
        XCTAssertNil(backend.legacyKey)
        XCTAssertEqual(try second.loadOrCreateKey().withUnsafeBytes { Data($0) }, key)
    }

    func testFailedMigrationKeepsLegacySigningKey() {
        let backend = InMemoryProfileTrustKeychain()
        backend.legacyKey = Data(repeating: 42, count: 32)
        backend.addStatus = errSecMissingEntitlement
        let store = ProfileTrustSigningKeyStore(operations: backend.operations)
        XCTAssertThrowsError(try store.loadOrCreateKey())
        XCTAssertEqual(backend.legacyKey, Data(repeating: 42, count: 32))
        XCTAssertNil(backend.protectedKey)
    }

    func testProtectedKeyReadErrorDoesNotFallBackOrReplaceKey() {
        let backend = InMemoryProfileTrustKeychain()
        backend.legacyKey = Data(repeating: 42, count: 32)
        backend.readStatus = errSecInteractionNotAllowed
        let store = ProfileTrustSigningKeyStore(operations: backend.operations)
        XCTAssertThrowsError(try store.loadOrCreateKey())
        XCTAssertEqual(backend.legacyKey, Data(repeating: 42, count: 32))
        XCTAssertNil(backend.protectedKey)
    }

    func testMigrationDoesNotDeleteLegacyKeyWhenAnotherProcessStoresDifferentKey() {
        let backend = InMemoryProfileTrustKeychain()
        let legacyKey = Data(repeating: 42, count: 32)
        backend.legacyKey = legacyKey
        backend.competingKey = Data(repeating: 43, count: 32)
        let store = ProfileTrustSigningKeyStore(operations: backend.operations)
        XCTAssertThrowsError(try store.loadOrCreateKey())
        XCTAssertEqual(backend.legacyKey, legacyKey)
        XCTAssertEqual(backend.protectedKey, backend.competingKey)
    }

    func testHasExistingKeyDoesNotMigrateSigningKey() {
        let backend = InMemoryProfileTrustKeychain()
        let legacyKey = Data(repeating: 42, count: 32)
        backend.legacyKey = legacyKey
        let store = ProfileTrustSigningKeyStore(operations: backend.operations)
        XCTAssertTrue(try store.hasExistingKey)
        XCTAssertEqual(backend.legacyKey, legacyKey)
        XCTAssertNil(backend.protectedKey)
    }

    func testExistingProtectedKeyCleansUpMatchingLegacyKey() {
        let backend = InMemoryProfileTrustKeychain()
        let key = Data(repeating: 42, count: 32)
        backend.legacyKey = key
        backend.protectedKey = key
        let store = ProfileTrustSigningKeyStore(operations: backend.operations)
        XCTAssertTrue(try store.hasExistingKey)
        XCTAssertEqual(try store.loadOrCreateKey().withUnsafeBytes { Data($0) }, key)
        XCTAssertNil(backend.legacyKey)
        XCTAssertEqual(backend.protectedKey, key)
    }

    func testProtectedKeyReloadCachesKeyAndSkipsRepeatedKeychainReads() throws {
        let backend = InMemoryProfileTrustKeychain()
        let key = Data(repeating: 42, count: 32)
        backend.protectedKey = key
        let store = ProfileTrustSigningKeyStore(operations: backend.operations)

        for _ in 0..<3 {
            XCTAssertEqual(try store.loadOrCreateKey().withUnsafeBytes { Data($0) }, key)
        }

        XCTAssertEqual(backend.protectedReadCount, 1)
        XCTAssertEqual(backend.legacyReadCount, 1)
    }

    func testProtectedKeyReloadCachesKeyAndSkipsLegacyLookupAfterCleanup() throws {
        let backend = InMemoryProfileTrustKeychain()
        let key = Data(repeating: 42, count: 32)
        backend.protectedKey = key
        backend.legacyKey = key
        let store = ProfileTrustSigningKeyStore(operations: backend.operations)

        for _ in 0..<3 {
            XCTAssertEqual(try store.loadOrCreateKey().withUnsafeBytes { Data($0) }, key)
        }

        XCTAssertNil(backend.legacyKey)
        XCTAssertEqual(backend.protectedReadCount, 1)
        XCTAssertEqual(backend.legacyReadCount, 1)
        XCTAssertEqual(backend.legacyDeleteCount, 1)
    }

    func testTransientLegacyCleanupErrorRetriesOnSubsequentLoad() throws {
        let backend = InMemoryProfileTrustKeychain()
        let key = Data(repeating: 42, count: 32)
        backend.protectedKey = key
        backend.legacyKey = key
        backend.legacyReadStatus = errSecInteractionNotAllowed
        let store = ProfileTrustSigningKeyStore(operations: backend.operations)

        // First load fails legacy read transiently; protected key is still returned.
        XCTAssertEqual(try store.loadOrCreateKey().withUnsafeBytes { Data($0) }, key)
        XCTAssertEqual(backend.legacyKey, key)
        XCTAssertEqual(backend.legacyReadCount, 1)

        // Second load succeeds legacy read but fails legacy delete transiently.
        backend.legacyReadStatus = errSecSuccess
        backend.legacyDeleteStatus = errSecInteractionNotAllowed
        XCTAssertEqual(try store.loadOrCreateKey().withUnsafeBytes { Data($0) }, key)
        XCTAssertEqual(backend.legacyKey, key)
        XCTAssertEqual(backend.legacyReadCount, 2)
        XCTAssertEqual(backend.legacyDeleteCount, 1)

        // Third load succeeds cleanup; fourth load skips legacy lookup.
        backend.legacyDeleteStatus = errSecSuccess
        XCTAssertEqual(try store.loadOrCreateKey().withUnsafeBytes { Data($0) }, key)
        XCTAssertNil(backend.legacyKey)
        XCTAssertEqual(try store.loadOrCreateKey().withUnsafeBytes { Data($0) }, key)
        XCTAssertEqual(backend.legacyReadCount, 3)
        XCTAssertEqual(backend.legacyDeleteCount, 2)
    }

    func testMigrationMarksLegacyCleanupCompletedForSubsequentLoads() throws {
        let backend = InMemoryProfileTrustKeychain()
        let key = Data(repeating: 42, count: 32)
        backend.legacyKey = key
        let store = ProfileTrustSigningKeyStore(operations: backend.operations)

        XCTAssertEqual(try store.loadOrCreateKey().withUnsafeBytes { Data($0) }, key)
        let legacyReadsAfterMigration = backend.legacyReadCount
        XCTAssertEqual(try store.loadOrCreateKey().withUnsafeBytes { Data($0) }, key)
        XCTAssertEqual(backend.legacyReadCount, legacyReadsAfterMigration)
    }

    func testDeleteKeyResetsLegacyCleanupState() throws {
        let backend = InMemoryProfileTrustKeychain()
        let key = Data(repeating: 42, count: 32)
        backend.protectedKey = key
        let store = ProfileTrustSigningKeyStore(operations: backend.operations)

        _ = try store.loadOrCreateKey()
        XCTAssertEqual(backend.legacyReadCount, 1)

        try store.deleteKey()
        backend.protectedKey = key
        backend.legacyKey = key
        _ = try store.loadOrCreateKey()
        XCTAssertNil(backend.legacyKey)
        XCTAssertEqual(backend.legacyReadCount, 2)
    }

    func testDeleteKeyInvalidatesCachedSigningKey() throws {
        let backend = InMemoryProfileTrustKeychain()
        let originalKey = Data(repeating: 42, count: 32)
        let rotatedKey = Data(repeating: 43, count: 32)
        backend.protectedKey = originalKey
        let store = ProfileTrustSigningKeyStore(operations: backend.operations)

        XCTAssertEqual(try store.loadOrCreateKey().withUnsafeBytes { Data($0) }, originalKey)
        XCTAssertEqual(try store.loadOrCreateKey().withUnsafeBytes { Data($0) }, originalKey)
        XCTAssertEqual(backend.protectedReadCount, 1)

        try store.deleteKey()
        backend.protectedKey = rotatedKey

        XCTAssertEqual(try store.loadOrCreateKey().withUnsafeBytes { Data($0) }, rotatedKey)
        XCTAssertEqual(backend.protectedReadCount, 2)
    }

    func testDeleteKeyInvalidatesCachedSigningKeyAcrossInstances() throws {
        let backend = InMemoryProfileTrustKeychain()
        let originalKey = Data(repeating: 42, count: 32)
        let rotatedKey = Data(repeating: 43, count: 32)
        backend.protectedKey = originalKey
        let firstStore = ProfileTrustSigningKeyStore(operations: backend.operations)
        let secondStore = ProfileTrustSigningKeyStore(operations: backend.operations)

        XCTAssertEqual(try firstStore.loadOrCreateKey().withUnsafeBytes { Data($0) }, originalKey)
        XCTAssertEqual(try secondStore.loadOrCreateKey().withUnsafeBytes { Data($0) }, originalKey)

        try firstStore.deleteKey()
        backend.protectedKey = rotatedKey

        XCTAssertEqual(try secondStore.loadOrCreateKey().withUnsafeBytes { Data($0) }, rotatedKey)
    }

    func testObservedKeyAbsenceInvalidatesCachedSigningKeyAcrossInstances() throws {
        let backend = InMemoryProfileTrustKeychain()
        let originalKey = Data(repeating: 42, count: 32)
        let rotatedKey = Data(repeating: 43, count: 32)
        backend.protectedKey = originalKey
        let cachedStore = ProfileTrustSigningKeyStore(operations: backend.operations)
        let observingStore = ProfileTrustSigningKeyStore(operations: backend.operations)

        XCTAssertEqual(try cachedStore.loadOrCreateKey().withUnsafeBytes { Data($0) }, originalKey)
        backend.protectedKey = nil
        XCTAssertFalse(try observingStore.hasExistingKey)
        backend.protectedKey = rotatedKey

        XCTAssertEqual(try cachedStore.loadOrCreateKey().withUnsafeBytes { Data($0) }, rotatedKey)
    }

    func testInterruptedMigrationAfterProcessRestartStillRetriesLegacyDeletion() throws {
        let backend = InMemoryProfileTrustKeychain()
        let key = Data(repeating: 42, count: 32)
        backend.protectedKey = key
        let store = ProfileTrustSigningKeyStore(operations: backend.operations)

        // Confirm absence once so `legacyKeyCleanupCompleted` becomes true.
        XCTAssertEqual(try store.loadOrCreateKey().withUnsafeBytes { Data($0) }, key)
        XCTAssertEqual(backend.legacyReadCount, 1)

        // Simulate external state where protected key disappears and a legacy
        // key is present, then migration fails during legacy delete. A fresh
        // store represents the next process; the original instance intentionally
        // uses its cached key without re-reading external Keychain state.
        backend.protectedKey = nil
        backend.legacyKey = key
        backend.legacyDeleteStatus = errSecInteractionNotAllowed
        let recoveryStore = ProfileTrustSigningKeyStore(operations: backend.operations)
        XCTAssertThrowsError(try recoveryStore.loadOrCreateKey())
        XCTAssertEqual(backend.protectedKey, key)
        XCTAssertEqual(backend.legacyKey, key)

        // Subsequent load must still clean up the lingering matching legacy key.
        backend.legacyDeleteStatus = errSecSuccess
        XCTAssertEqual(try recoveryStore.loadOrCreateKey().withUnsafeBytes { Data($0) }, key)
        XCTAssertNil(backend.legacyKey)

        // And once cleaned up, further loads skip legacy lookups again.
        let legacyReadsAfterRecovery = backend.legacyReadCount
        XCTAssertEqual(try recoveryStore.loadOrCreateKey().withUnsafeBytes { Data($0) }, key)
        XCTAssertEqual(backend.legacyReadCount, legacyReadsAfterRecovery)
    }

    func testMismatchedLegacyKeyIsPreservedAndDoesNotRepeatLookup() throws {
        let backend = InMemoryProfileTrustKeychain()
        let protectedKey = Data(repeating: 42, count: 32)
        let legacyKey = Data(repeating: 99, count: 32)
        backend.protectedKey = protectedKey
        backend.legacyKey = legacyKey
        let store = ProfileTrustSigningKeyStore(operations: backend.operations)

        for _ in 0..<3 {
            XCTAssertEqual(try store.loadOrCreateKey().withUnsafeBytes { Data($0) }, protectedKey)
        }

        XCTAssertEqual(backend.legacyKey, legacyKey)
        XCTAssertEqual(backend.legacyReadCount, 1)
        XCTAssertEqual(backend.legacyDeleteCount, 0)
    }

    func testFreshKeyCreationSkipsSubsequentLegacyLookups() throws {
        let backend = InMemoryProfileTrustKeychain()
        let store = ProfileTrustSigningKeyStore(operations: backend.operations)

        let created = try store.loadOrCreateKey().withUnsafeBytes { Data($0) }
        let legacyReadsAfterCreation = backend.legacyReadCount
        for _ in 0..<3 {
            XCTAssertEqual(try store.loadOrCreateKey().withUnsafeBytes { Data($0) }, created)
        }

        XCTAssertEqual(backend.legacyReadCount, legacyReadsAfterCreation)
    }

    func testDataProtectionKeychainIntegrationWhenEntitled() throws {
        let store = ProfileTrustSigningKeyStore(serviceName: "com.dockbridge.tests.\(UUID().uuidString)")
        defer { try? store.deleteKey() }
        do {
            let key = try store.loadOrCreateKey().withUnsafeBytes { Data($0) }
            XCTAssertEqual(try store.loadOrCreateKey().withUnsafeBytes { Data($0) }, key)
        } catch ProfileTrustSigningKeyStoreError.unexpectedStatus(let status)
            where status == errSecMissingEntitlement {
            throw XCTSkip("Data Protection Keychain requires an entitled, signed test host.")
        }
    }

    func testDeletingSigningKeyRemovesBothKeychains() throws {
        let backend = InMemoryProfileTrustKeychain()
        backend.legacyKey = Data(repeating: 42, count: 32)
        backend.protectedKey = Data(repeating: 43, count: 32)
        let store = ProfileTrustSigningKeyStore(operations: backend.operations)
        try store.deleteKey()
        XCTAssertNil(backend.legacyKey)
        XCTAssertNil(backend.protectedKey)
        XCTAssertFalse(try store.hasExistingKey)
    }

    func testDecodedLegacyEndpointComparesCanonicalHostsWithoutRewritingData() throws {
        let input = Data(#"{"host":" EXAMPLE.COM. ","port":22,"username":"user"}"#.utf8)
        let endpoint = try JSONDecoder().decode(TrustedProfileEndpoint.self, from: input)
        let profile = ConnectionProfile(name: "Test", host: "example.com", username: "user")
        XCTAssertEqual(endpoint, TrustedProfileEndpoint(profile: profile))
        XCTAssertTrue(endpoint.matches(profile))
        XCTAssertEqual(endpoint.host, " EXAMPLE.COM. ")
        var differentUser = profile
        differentUser.username = "User"
        XCTAssertFalse(endpoint.matches(differentUser))
        var differentPort = profile
        differentPort.port = 2222
        XCTAssertFalse(endpoint.matches(differentPort))
    }

    func testSignedLegacyEndpointRetainsSignatureAndDoesNotReportHostChange() throws {
        let profile = ConnectionProfile(name: "Test", host: "example.com", username: "user")
        var legacyEndpoint = TrustedProfileEndpoint(profile: profile)
        legacyEndpoint.host = "EXAMPLE.COM."
        try trustStore.saveTrustedEndpoints([profile.id: legacyEndpoint])
        let reloaded = try trustStore.loadTrustedEndpoints()
        XCTAssertEqual(reloaded[profile.id]?.host, "EXAMPLE.COM.")
        XCTAssertEqual(reloaded[profile.id], TrustedProfileEndpoint(profile: profile))
        let detection = try trustStore.detectEndpointChanges(in: [profile])
        XCTAssertTrue(detection.endpointChanges.isEmpty)
        XCTAssertTrue(detection.pendingInitialTrust.isEmpty)
        XCTAssertTrue(detection.pendingNewProfileTrust.isEmpty)
    }

    func testHasExistingKeyTracksKeyCreationAndDeletion() throws {
        XCTAssertFalse(try signingKeyStore.hasExistingKey)

        let key = try signingKeyStore.loadOrCreateKey()
        XCTAssertTrue(try signingKeyStore.hasExistingKey)
        let reloadedKey = try signingKeyStore.loadOrCreateKey()
        XCTAssertEqual(key.withUnsafeBytes { Data($0) }, reloadedKey.withUnsafeBytes { Data($0) })

        try signingKeyStore.deleteKey()
        XCTAssertFalse(try signingKeyStore.hasExistingKey)
    }

    func testConcurrentKeyCreationReturnsSameKey() async throws {
        let keyStore = signingKeyStore!

        let keys = try await withThrowingTaskGroup(of: Data.self) { group in
            for _ in 0..<32 {
                group.addTask {
                    let key = try keyStore.loadOrCreateKey()
                    return key.withUnsafeBytes { Data($0) }
                }
            }

            return try await group.reduce(into: []) { $0.append($1) }
        }

        XCTAssertEqual(Set(keys).count, 1)
    }

    func testReplaceTrustedEndpointsRemovesPreviousTrust() throws {
        let previous = ConnectionProfile(name: "Previous", host: "old.example.com", username: "user")
        let replacement = ConnectionProfile(name: "Replacement", host: "new.example.com", username: "user")
        try trustStore.seedInitialTrust(from: [previous])

        try trustStore.replaceTrustedEndpoints(for: [replacement])

        let trusted = try trustStore.loadTrustedEndpoints()
        XCTAssertEqual(trusted.count, 1)
        XCTAssertNil(trusted[previous.id])
        XCTAssertEqual(trusted[replacement.id], TrustedProfileEndpoint(profile: replacement))
    }

    func testUpdateTrustsMergesBatchAndLastDuplicateWins() throws {
        let reads = TrustSigningKeyReadCounter()
        let countingStore = ProfileTrustStore(
            baseDirectory: baseDirectory,
            signingKeyStore: ProfileTrustSigningKeyStore(
                operations: .init(
                    copyMatching: { reads.copyMatching($0, $1) },
                    add: { _ in errSecSuccess },
                    delete: { _ in errSecSuccess }
                )
            )
        )
        let existing = ConnectionProfile(name: "Existing", host: "old.example.com", username: "user")
        let unrelated = ConnectionProfile(name: "Unrelated", host: "keep.example.com", username: "user")
        let added = ConnectionProfile(name: "Added", host: "new.example.com", username: "user")
        try countingStore.seedInitialTrust(from: [existing, unrelated])
        var updated = existing
        updated.host = "updated.example.com"
        let readsBefore = reads.count

        try countingStore.updateTrusts(for: [existing, added, updated])

        // One verification and one signature, independent of batch size.
        XCTAssertEqual(reads.count - readsBefore, 0)
        XCTAssertEqual(try countingStore.loadTrustedEndpoints(), [
            existing.id: TrustedProfileEndpoint(profile: updated),
            unrelated.id: TrustedProfileEndpoint(profile: unrelated),
            added.id: TrustedProfileEndpoint(profile: added),
        ])
    }

    func testExistingOnlyBatchDoesNotCreateInitialTrust() throws {
        let profile = ConnectionProfile(name: "New", host: "new.example.com", username: "user")

        try trustStore.updateTrusts(for: [profile], existingOnly: true)

        XCTAssertFalse(FileManager.default.fileExists(
            atPath: baseDirectory.appendingPathComponent("trusted_endpoints.json").path
        ))
        XCTAssertFalse(try signingKeyStore.hasExistingKey)
    }

    func testUpdateTrustsRejectsTamperedStoreWithoutOverwritingIt() throws {
        let profile = ConnectionProfile(name: "Existing", host: "example.com", username: "user")
        let added = ConnectionProfile(name: "Added", host: "new.example.com", username: "user")
        try trustStore.seedInitialTrust(from: [profile])
        let trustURL = baseDirectory.appendingPathComponent("trusted_endpoints.json")
        var envelope = try JSONDecoder().decode(
            SignedTrustedEndpointsEnvelopeForTests.self,
            from: Data(contentsOf: trustURL)
        )
        envelope.endpoints[profile.id.uuidString]?.host = "evil.example.com"
        let tamperedData = try JSONEncoder().encode(envelope)
        try tamperedData.write(to: trustURL)

        for existingOnly in [false, true] {
            XCTAssertThrowsError(try trustStore.updateTrusts(
                for: [profile, added], existingOnly: existingOnly
            )) { error in
                XCTAssertEqual(error as? ProfileTrustStoreError, .verificationFailed)
            }
            XCTAssertEqual(try Data(contentsOf: trustURL), tamperedData)
        }
    }

    func testDetectEndpointChangesRequiresInitialTrustConfirmation() throws {
        let profile = ConnectionProfile(
            name: "Test",
            host: "example.com",
            username: "user"
        )

        let detection = try trustStore.detectEndpointChanges(in: [profile])

        XCTAssertTrue(detection.endpointChanges.isEmpty)
        XCTAssertEqual(detection.pendingInitialTrust, [profile])
        XCTAssertEqual(detection.pendingNewProfileTrust, [])
        XCTAssertTrue(try trustStore.loadTrustedEndpoints().isEmpty)
    }

    func testSeedInitialTrustPersistsEndpoints() throws {
        let profile = ConnectionProfile(
            name: "Test",
            host: "example.com",
            username: "user"
        )

        try trustStore.seedInitialTrust(from: [profile])

        let trusted = try trustStore.loadTrustedEndpoints()
        XCTAssertEqual(trusted[profile.id], TrustedProfileEndpoint(profile: profile))
    }

    func testDetectEndpointChangesDoesNotAutoTrustNewProfileWhenExistingTrust() throws {
        let existingProfile = ConnectionProfile(
            name: "Existing",
            host: "example.com",
            username: "user"
        )
        try trustStore.seedInitialTrust(from: [existingProfile])

        let newProfile = ConnectionProfile(
            name: "New",
            host: "new.example.com",
            username: "newuser"
        )

        let detection = try trustStore.detectEndpointChanges(in: [existingProfile, newProfile])

        XCTAssertEqual(detection.pendingInitialTrust, [])
        XCTAssertEqual(detection.endpointChanges, [])
        XCTAssertEqual(detection.pendingNewProfileTrust, [newProfile])

        let trusted = try trustStore.loadTrustedEndpoints()
        XCTAssertEqual(trusted.count, 1)
        XCTAssertEqual(trusted[existingProfile.id], TrustedProfileEndpoint(profile: existingProfile))
        XCTAssertNil(trusted[newProfile.id])
    }

    func testDetectEndpointChangesReportsHostChange() throws {
        let profileID = UUID()
        let profile = ConnectionProfile(
            id: profileID,
            name: "Test",
            host: "example.com",
            username: "user"
        )
        try trustStore.seedInitialTrust(from: [profile])

        var tampered = profile
        tampered.host = "evil.example.com"
        let detection = try trustStore.detectEndpointChanges(in: [tampered])

        XCTAssertEqual(detection.pendingInitialTrust, [])
        XCTAssertEqual(detection.pendingNewProfileTrust, [])
        XCTAssertEqual(detection.endpointChanges.count, 1)
        XCTAssertEqual(detection.endpointChanges[0].profileID, profileID)
        XCTAssertEqual(detection.endpointChanges[0].trusted.host, "example.com")
        XCTAssertEqual(detection.endpointChanges[0].current.host, "evil.example.com")
    }

    func testSaveTrustedEndpointsSetsPermissionsTo0600() throws {
        let profile = ConnectionProfile(
            name: "Test",
            host: "example.com",
            username: "user"
        )

        try trustStore.updateTrust(for: profile)

        let trustPath = baseDirectory.appendingPathComponent("trusted_endpoints.json", isDirectory: false).path
        let attributes = try FileManager.default.attributesOfItem(atPath: trustPath)
        let permissions = (attributes[.posixPermissions] as? NSNumber)?.intValue
        XCTAssertEqual(permissions, Int(0o600))
    }

    func testLoadTrustedEndpointsRejectsTamperedHMAC() throws {
        let profile = ConnectionProfile(
            name: "Test",
            host: "example.com",
            username: "user"
        )
        try trustStore.seedInitialTrust(from: [profile])

        let trustURL = baseDirectory.appendingPathComponent("trusted_endpoints.json", isDirectory: false)
        var envelope = try JSONDecoder().decode(
            SignedTrustedEndpointsEnvelopeForTests.self,
            from: Data(contentsOf: trustURL)
        )
        envelope.endpoints[profile.id.uuidString]?.host = "evil.example.com"
        try JSONEncoder().encode(envelope).write(to: trustURL)

        XCTAssertThrowsError(try trustStore.loadTrustedEndpoints()) { error in
            XCTAssertEqual(error as? ProfileTrustStoreError, .verificationFailed)
        }
    }

    func testDetectEndpointChangesRejectsTamperedTrustStore() throws {
        let profile = ConnectionProfile(
            name: "Test",
            host: "example.com",
            username: "user"
        )
        try trustStore.seedInitialTrust(from: [profile])

        let tamperedRecords = [
            profile.id.uuidString: TrustedProfileEndpoint(
                host: "evil.example.com",
                port: profile.port,
                username: profile.username
            ),
        ]
        let trustURL = baseDirectory.appendingPathComponent("trusted_endpoints.json", isDirectory: false)
        try JSONEncoder().encode(tamperedRecords).write(to: trustURL)

        // A tampered store must surface verificationFailed instead of being
        // downgraded to initial trust, which would hide endpoint changes
        // (issue #1375).
        XCTAssertThrowsError(try trustStore.detectEndpointChanges(in: [profile])) { error in
            XCTAssertEqual(error as? ProfileTrustStoreError, .verificationFailed)
        }
    }

    func testLegacyUnsignedTrustStoreRequiresExplicitTrust() throws {
        let profile = ConnectionProfile(
            name: "Test",
            host: "example.com",
            username: "user"
        )
        let records = [profile.id.uuidString: TrustedProfileEndpoint(profile: profile)]
        let trustURL = baseDirectory.appendingPathComponent("trusted_endpoints.json", isDirectory: false)
        try FileManager.default.createDirectory(at: baseDirectory, withIntermediateDirectories: true)
        try JSONEncoder().encode(records).write(to: trustURL)

        XCTAssertThrowsError(try trustStore.loadTrustedEndpoints()) { error in
            XCTAssertEqual(error as? ProfileTrustStoreError, .verificationFailed)
        }
        XCTAssertFalse(try signingKeyStore.hasExistingKey)

        // An unsigned legacy store is not authenticated, so it is reported as
        // a verification failure rather than silently re-trusted.
        XCTAssertThrowsError(try trustStore.detectEndpointChanges(in: [profile])) { error in
            XCTAssertEqual(error as? ProfileTrustStoreError, .verificationFailed)
        }
    }
    func testMalformedTrustStoreReportsVerificationFailure() throws {
        // Given: existing stores that are neither a signed envelope nor a
        // legacy dictionary (truncated JSON, unknown shape, missing fields)
        let profile = ConnectionProfile(
            name: "Test",
            host: "example.com",
            username: "user"
        )
        let trustURL = baseDirectory.appendingPathComponent("trusted_endpoints.json", isDirectory: false)
        try FileManager.default.createDirectory(at: baseDirectory, withIntermediateDirectories: true)

        for payload in ["{\"endpoints\":", "{\"foo\":\"bar\"}", "{\"endpoints\":{}}", "[]"] {
            try Data(payload.utf8).write(to: trustURL)

            // When: loading and detecting changes
            // Then: the malformed store is reported as verificationFailed (not
            // a file-system readFailed) and is never downgraded to initial trust
            XCTAssertThrowsError(try trustStore.loadTrustedEndpoints(), payload) { error in
                XCTAssertEqual(error as? ProfileTrustStoreError, .verificationFailed, payload)
            }
            XCTAssertThrowsError(try trustStore.detectEndpointChanges(in: [profile]), payload) { error in
                XCTAssertEqual(error as? ProfileTrustStoreError, .verificationFailed, payload)
            }
        }
    }

    func testLoadTrustedEndpointsRejectsSymlinkedStoreFile() throws {
        let profile = ConnectionProfile(
            name: "Test",
            host: "example.com",
            username: "user"
        )
        try trustStore.seedInitialTrust(from: [profile])

        let trustURL = baseDirectory.appendingPathComponent("trusted_endpoints.json", isDirectory: false)
        let secretURL = baseDirectory.appendingPathComponent("secret-trusted.json", isDirectory: false)
        try FileManager.default.copyItem(at: trustURL, to: secretURL)
        try FileManager.default.removeItem(at: trustURL)
        try FileManager.default.createSymbolicLink(at: trustURL, withDestinationURL: secretURL)

        XCTAssertThrowsError(try trustStore.loadTrustedEndpoints()) { error in
            guard case ProfileTrustStoreError.readFailed(let message) = error else {
                return XCTFail("Expected readFailed, got \(error)")
            }
            XCTAssertEqual(message, String(localized: "Refusing to follow symbolic link."))
        }
    }

    func testDetectEndpointChangesRejectsBrokenSymlinkedStoreFile() throws {
        let profile = ConnectionProfile(
            name: "Test",
            host: "example.com",
            username: "user"
        )
        try FileManager.default.createDirectory(at: baseDirectory, withIntermediateDirectories: true)
        let trustURL = baseDirectory.appendingPathComponent("trusted_endpoints.json", isDirectory: false)
        let missingTargetURL = baseDirectory.appendingPathComponent("missing-target.json", isDirectory: false)
        try FileManager.default.createSymbolicLink(at: trustURL, withDestinationURL: missingTargetURL)

        XCTAssertThrowsError(try trustStore.detectEndpointChanges(in: [profile])) { error in
            guard case ProfileTrustStoreError.readFailed(let message) = error else {
                return XCTFail("Expected readFailed, got \(error)")
            }
            XCTAssertEqual(message, String(localized: "Refusing to follow symbolic link."))
        }
    }

    func testLoadTrustedEndpointsDoesNotChangeSymlinkTargetPermissions() throws {
        // Given: the store path replaced by a symlink to a permissive file
        let profile = ConnectionProfile(
            name: "Test",
            host: "example.com",
            username: "user"
        )
        try trustStore.seedInitialTrust(from: [profile])

        let trustURL = baseDirectory.appendingPathComponent("trusted_endpoints.json", isDirectory: false)
        let targetURL = baseDirectory.appendingPathComponent("target.json", isDirectory: false)
        try FileManager.default.copyItem(at: trustURL, to: targetURL)
        try FileManager.default.setAttributes(
            [.posixPermissions: NSNumber(value: Int16(0o644))],
            ofItemAtPath: targetURL.path
        )
        try FileManager.default.removeItem(at: trustURL)
        try FileManager.default.createSymbolicLink(at: trustURL, withDestinationURL: targetURL)

        // When: loading the store fails on the symlink
        XCTAssertThrowsError(try trustStore.loadTrustedEndpoints())

        // Then: the link target keeps its original permissions (issue #1377)
        let attributes = try FileManager.default.attributesOfItem(atPath: targetURL.path)
        let permissions = (attributes[.posixPermissions] as? NSNumber)?.intValue
        XCTAssertEqual(permissions, Int(0o644))
    }

    func testSetSecurePermissionsDoesNotFollowDirectorySymlink() throws {
        // Given: a directory symlink at the store path
        let directory = baseDirectory.appendingPathComponent("real-dir", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        let linkURL = baseDirectory.appendingPathComponent("link-dir", isDirectory: true)
        try FileManager.default.createSymbolicLink(at: linkURL, withDestinationURL: directory)
        let originalPermissions = (try FileManager.default.attributesOfItem(atPath: directory.path)[
            .posixPermissions
        ] as? NSNumber)?.intValue

        // When: applying secure permissions
        // Then: it refuses instead of chmod-ing the target directory, which
        // would lose its search bit
        XCTAssertThrowsError(try trustStore.setSecurePermissions(for: linkURL)) { error in
            guard case ProfileTrustStoreError.readFailed(let message) = error else {
                return XCTFail("Expected readFailed, got \(error)")
            }
            XCTAssertEqual(message, String(localized: "Refusing to follow symbolic link."))
        }
        let attributes = try FileManager.default.attributesOfItem(atPath: directory.path)
        let permissions = (attributes[.posixPermissions] as? NSNumber)?.intValue
        XCTAssertEqual(permissions, originalPermissions)
    }

    func testLoadTrustedEndpointsRepairsOwnerUnreadableStore() throws {
        // Given: a valid store whose mode lacks the owner read bit
        let profile = ConnectionProfile(
            name: "Test",
            host: "example.com",
            username: "user"
        )
        try trustStore.seedInitialTrust(from: [profile])
        let trustURL = baseDirectory.appendingPathComponent("trusted_endpoints.json", isDirectory: false)
        try FileManager.default.setAttributes(
            [.posixPermissions: NSNumber(value: Int16(0o200))],
            ofItemAtPath: trustURL.path
        )

        // When: loading the store
        let endpoints = try trustStore.loadTrustedEndpoints()

        // Then: permissions are repaired to 0600 and the store is readable
        XCTAssertNotNil(endpoints[profile.id])
        let attributes = try FileManager.default.attributesOfItem(atPath: trustURL.path)
        XCTAssertEqual((attributes[.posixPermissions] as? NSNumber)?.intValue, Int(0o600))
    }
}

// Shared by trust-store and connection-store tests. Returning a fixed test key
// lets us count HMAC verification/signing work without accessing Keychain.
final class TrustSigningKeyReadCounter: @unchecked Sendable {
    private let lock = NSLock()
    private var readCount = 0

    var count: Int {
        lock.lock()
        defer { lock.unlock() }
        return readCount
    }

    func copyMatching(_ query: CFDictionary, _ item: UnsafeMutablePointer<CFTypeRef?>?) -> OSStatus {
        lock.lock()
        defer { lock.unlock() }
        let attributes = query as NSDictionary
        guard attributes[kSecUseDataProtectionKeychain] as? Bool == true else {
            return errSecItemNotFound
        }
        readCount += 1
        item?.pointee = Data(repeating: 0x42, count: 32) as CFData
        return errSecSuccess
    }
}

// Exercise Keychain read outcomes without locking or changing the user's Keychain.
final class ProfileTrustSigningKeyStoreTests: XCTestCase {
    func testHasExistingKeyReturnsTrueForReadableKey() throws {
        let data = Data(repeating: 0x42, count: 32)
        let operations = ProfileTrustSigningKeyStore.KeychainOperations(
            copyMatching: { _, item in
                item?.pointee = data as CFData
                return errSecSuccess
            },
            add: { _ in errSecSuccess },
            delete: { _ in errSecSuccess }
        )
        let keyStore = ProfileTrustSigningKeyStore(operations: operations)

        XCTAssertTrue(try keyStore.hasExistingKey)
    }

    func testHasExistingKeyReturnsFalseForItemNotFound() throws {
        let operations = ProfileTrustSigningKeyStore.KeychainOperations(
            copyMatching: { _, _ in errSecItemNotFound },
            add: { _ in errSecSuccess },
            delete: { _ in errSecSuccess }
        )
        let keyStore = ProfileTrustSigningKeyStore(operations: operations)

        XCTAssertFalse(try keyStore.hasExistingKey)
    }

    func testHasExistingKeyPropagatesKeychainErrors() {
        for status in [errSecInteractionNotAllowed, errSecAuthFailed, errSecNotAvailable, errSecParam] {
            let operations = ProfileTrustSigningKeyStore.KeychainOperations(
                copyMatching: { _, _ in status },
                add: { _ in errSecSuccess },
                delete: { _ in errSecSuccess }
            )
            let keyStore = ProfileTrustSigningKeyStore(operations: operations)

            XCTAssertThrowsError(try keyStore.hasExistingKey) { error in
                guard case ProfileTrustSigningKeyStoreError.unexpectedStatus(let actualStatus) = error else {
                    return XCTFail("Expected unexpectedStatus(\(status)), got \(error)")
                }
                XCTAssertEqual(actualStatus, status)
            }
        }
    }
}

private struct SignedTrustedEndpointsEnvelopeForTests: Codable {
    let version: Int
    var endpoints: [String: TrustedProfileEndpoint]
    let mac: String
}

extension ProfileTrustStoreError: Equatable {
    public static func == (lhs: ProfileTrustStoreError, rhs: ProfileTrustStoreError) -> Bool {
        switch (lhs, rhs) {
        case (.verificationFailed, .verificationFailed):
            return true
        case (.readFailed(let left), .readFailed(let right)):
            return left == right
        case (.writeFailed(let left), .writeFailed(let right)):
            return left == right
        default:
            return false
        }
    }
}

/// Each test owns its backend; production query routing and migration still run.
final class InMemoryProfileTrustKeychain: @unchecked Sendable {
    var legacyKey: Data?
    var protectedKey: Data?
    var readStatus: OSStatus = errSecSuccess
    var legacyReadStatus: OSStatus = errSecSuccess
    var addStatus: OSStatus = errSecSuccess
    var legacyDeleteStatus: OSStatus = errSecSuccess
    var lastAccessibility: String?
    var competingKey: Data?
    var protectedReadCount = 0
    var legacyReadCount = 0
    var legacyDeleteCount = 0

    var operations: ProfileTrustSigningKeyStore.KeychainOperations {
        .init(
            copyMatching: { [self] query, item in
                let attributes = query as NSDictionary
                let usesDataProtection = attributes[kSecUseDataProtectionKeychain] as? Bool == true
                if usesDataProtection {
                    protectedReadCount += 1
                    if readStatus != errSecSuccess { return readStatus }
                } else {
                    legacyReadCount += 1
                    if readStatus != errSecSuccess { return readStatus }
                    if legacyReadStatus != errSecSuccess { return legacyReadStatus }
                }
                let data = usesDataProtection ? protectedKey : legacyKey
                guard let data else { return errSecItemNotFound }
                item?.pointee = data as CFData
                return errSecSuccess
            },
            add: { [self] query in
                if addStatus != errSecSuccess { return addStatus }
                let attributes = query as NSDictionary
                guard attributes[kSecUseDataProtectionKeychain] as? Bool == true,
                      let data = attributes[kSecValueData] as? Data else { return errSecParam }
                if let competingKey {
                    protectedKey = competingKey
                    return errSecDuplicateItem
                }
                if protectedKey != nil { return errSecDuplicateItem }
                protectedKey = data
                lastAccessibility = attributes[kSecAttrAccessible] as? String
                return errSecSuccess
            },
            delete: { [self] query in
                let attributes = query as NSDictionary
                if attributes[kSecUseDataProtectionKeychain] as? Bool == true {
                    protectedKey = nil
                } else {
                    legacyDeleteCount += 1
                    if legacyDeleteStatus != errSecSuccess { return legacyDeleteStatus }
                    legacyKey = nil
                }
                return errSecSuccess
            }
        )
    }
}
