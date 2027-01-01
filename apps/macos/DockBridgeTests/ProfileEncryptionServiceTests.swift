import CryptoKit
import Security
import XCTest
@testable import DockBridge

final class ProfileEncryptionServiceTests: XCTestCase {
    private var keychain: KeychainService!
    private var service: ProfileEncryptionService!

    override func setUp() {
        super.setUp()
        keychain = KeychainService(serviceName: "com.dockbridge.tests.\(UUID().uuidString)")
        service = ProfileEncryptionService(keychain: keychain)
    }

    override func tearDown() {
        try? keychain.deleteKeyData(account: ProfileEncryptionService.masterKeyAccount)
        super.tearDown()
    }

    func testEncryptDecryptRoundTrip() throws {
        let profile = StoredConnectionProfile(
            from: ConnectionProfile(
                name: "Round trip",
                host: "host.example.com",
                username: "user"
            )
        )

        let envelope = try service.encrypt([profile])
        let decrypted = try service.decrypt(envelope)

        XCTAssertEqual(decrypted, [profile])
    }

    func testConcurrentServicesUseTheSameMasterKey() async throws {
        let sharedKeychain = keychain!
        let profile = StoredConnectionProfile(
            from: ConnectionProfile(name: "Concurrent", host: "example.com", username: "user")
        )
        let envelopes = try await withThrowingTaskGroup(of: Data.self) { group in
            for _ in 0..<32 {
                group.addTask {
                    let service = ProfileEncryptionService(keychain: sharedKeychain)
                    return try JSONEncoder().encode(service.encrypt([profile]))
                }
            }
            return try await group.reduce(into: []) { $0.append($1) }
        }
        let reader = ProfileEncryptionService(keychain: sharedKeychain)
        for data in envelopes {
            let envelope = try JSONDecoder().decode(EncryptedProfilesEnvelope.self, from: data)
            XCTAssertEqual(try reader.decrypt(envelope), [profile])
        }
    }

    func testDecryptPreservesKeyReadDeniedAndAllowsRetryWithOriginalKey() throws {
        let profile = StoredConnectionProfile(
            from: ConnectionProfile(name: "Retry", host: "example.com", username: "user")
        )
        let envelope = try service.encrypt([profile])
        let statuses: [OSStatus] = [
            errSecAuthFailed, errSecInteractionNotAllowed, errSecMissingEntitlement, errSecNotAvailable,
        ]

        for status in statuses {
            let deniedService = ProfileEncryptionService(
                keychain: ReadDeniedProfileEncryptionKeyStore(status: status)
            )
            let message = KeychainServiceError.keyReadDenied(status).localizedDescription
            XCTAssertThrowsError(try deniedService.decrypt(envelope)) { error in
                XCTAssertEqual(error as? ProfileEncryptionError, .keyReadDenied(message))
                XCTAssertEqual(error.localizedDescription, message)
            }
        }

        XCTAssertEqual(try service.decrypt(envelope), [profile])
    }

    func testEncryptPreservesKeyReadDenied() throws {
        let profile = StoredConnectionProfile(
            from: ConnectionProfile(name: "Encrypt retry", host: "example.com", username: "user")
        )
        let statuses: [OSStatus] = [
            errSecAuthFailed, errSecInteractionNotAllowed, errSecMissingEntitlement, errSecNotAvailable,
        ]

        for status in statuses {
            let deniedService = ProfileEncryptionService(
                keychain: ReadDeniedProfileEncryptionKeyStore(status: status)
            )
            let message = KeychainServiceError.keyReadDenied(status).localizedDescription
            XCTAssertThrowsError(try deniedService.encrypt([profile])) { error in
                XCTAssertEqual(error as? ProfileEncryptionError, .keyReadDenied(message))
                XCTAssertEqual(error.localizedDescription, message)
            }
        }
    }

    func testEncryptMapsNonDeniedKeychainErrorsToEncryptionFailed() throws {
        let profile = StoredConnectionProfile(
            from: ConnectionProfile(name: "Boundary", host: "example.com", username: "user")
        )
        let failingService = ProfileEncryptionService(
            keychain: UnexpectedStatusProfileEncryptionKeyStore(status: errSecParam)
        )

        XCTAssertThrowsError(try failingService.encrypt([profile])) { error in
            guard case .encryptionFailed = error as? ProfileEncryptionError else {
                XCTFail("Expected encryptionFailed, got: \(error)")
                return
            }
        }
    }

    func testDecryptRejectsUnsupportedFormat() throws {
        let badJSON = """
        {"format":"unsupported","payload":"dGVzdA=="}
        """
        let decoded = try JSONDecoder().decode(EncryptedProfilesEnvelope.self, from: Data(badJSON.utf8))
        XCTAssertThrowsError(try service.decrypt(decoded)) { error in
            XCTAssertEqual(error as? ProfileEncryptionError, .invalidEnvelope)
        }
    }

    func testEncryptAndDecryptReuseCachedMasterKey() throws {
        let countingKeychain = CountingProfileEncryptionKeyStore()
        let cachedService = ProfileEncryptionService(keychain: countingKeychain)
        let profile = StoredConnectionProfile(
            from: ConnectionProfile(name: "Cached", host: "cache.example.com", username: "user")
        )

        let firstEnvelope = try cachedService.encrypt([profile])
        let secondEnvelope = try cachedService.encrypt([profile])
        XCTAssertEqual(try cachedService.decrypt(firstEnvelope), [profile])
        XCTAssertEqual(try cachedService.decrypt(secondEnvelope), [profile])

        XCTAssertEqual(countingKeychain.loadCount, 2)
        XCTAssertEqual(countingKeychain.saveCount, 1)
    }

    func testConcurrentCallsOnOneServiceCreateAndLoadMasterKeyOnce() async throws {
        let countingKeychain = CountingProfileEncryptionKeyStore()
        let cachedService = ProfileEncryptionService(keychain: countingKeychain)
        let profile = StoredConnectionProfile(
            from: ConnectionProfile(name: "Concurrent cache", host: "cache.example.com", username: "user")
        )

        try await withThrowingTaskGroup(of: Void.self) { group in
            for _ in 0..<32 {
                group.addTask {
                    _ = try cachedService.encrypt([profile])
                }
            }
            try await group.waitForAll()
        }

        XCTAssertEqual(countingKeychain.loadCount, 2)
        XCTAssertEqual(countingKeychain.saveCount, 1)
    }

    func testMasterKeyRotationInvalidatesCachedKey() throws {
        let countingKeychain = CountingProfileEncryptionKeyStore()
        let cachedService = ProfileEncryptionService(keychain: countingKeychain)
        let profile = StoredConnectionProfile(
            from: ConnectionProfile(name: "Rotated cache", host: "cache.example.com", username: "user")
        )
        _ = try cachedService.encrypt([profile])
        XCTAssertEqual(countingKeychain.loadCount, 2)

        try countingKeychain.saveKeyData(
            Data(repeating: 0x42, count: 32),
            account: ProfileEncryptionService.masterKeyAccount
        )
        let rotatedEnvelope = try cachedService.encrypt([profile])

        XCTAssertEqual(countingKeychain.loadCount, 3)
        XCTAssertEqual(try cachedService.decrypt(rotatedEnvelope), [profile])
        XCTAssertEqual(countingKeychain.loadCount, 3)
    }

    func testMasterKeyDeletionInvalidatesCachedKey() throws {
        let countingKeychain = CountingProfileEncryptionKeyStore()
        let cachedService = ProfileEncryptionService(keychain: countingKeychain)
        let profile = StoredConnectionProfile(
            from: ConnectionProfile(name: "Deleted cache", host: "cache.example.com", username: "user")
        )
        let envelope = try cachedService.encrypt([profile])
        XCTAssertEqual(countingKeychain.loadCount, 2)

        countingKeychain.deleteKeyData(account: ProfileEncryptionService.masterKeyAccount)

        XCTAssertThrowsError(try cachedService.decrypt(envelope)) { error in
            guard case .decryptionFailed = error as? ProfileEncryptionError else {
                XCTFail("Expected decryptionFailed, got: \(error)")
                return
            }
        }
        XCTAssertEqual(countingKeychain.loadCount, 3)
    }

    func testMasterKeyChangeDuringLoadRetriesAndUsesCurrentKey() throws {
        let countingKeychain = CountingProfileEncryptionKeyStore()
        let cachedService = ProfileEncryptionService(keychain: countingKeychain)
        let profile = StoredConnectionProfile(
            from: ConnectionProfile(name: "Load race", host: "cache.example.com", username: "user")
        )
        let oldKey = Data(repeating: 0x41, count: 32)
        let currentKey = Data(repeating: 0x42, count: 32)
        try countingKeychain.saveKeyData(oldKey, account: ProfileEncryptionService.masterKeyAccount)
        countingKeychain.replaceKeyDuringNextLoad = currentKey

        let envelope = try cachedService.encrypt([profile])

        XCTAssertEqual(countingKeychain.loadCount, 2)
        XCTAssertEqual(try decryptPayload(envelope.payload, keyData: currentKey), [profile])
    }

    func testMasterKeyCreationReloadsStoredKeyAfterConcurrentRotation() throws {
        let countingKeychain = CountingProfileEncryptionKeyStore()
        let cachedService = ProfileEncryptionService(keychain: countingKeychain)
        let profile = StoredConnectionProfile(
            from: ConnectionProfile(name: "Create race", host: "cache.example.com", username: "user")
        )
        let rotatedKey = Data(repeating: 0x43, count: 32)
        countingKeychain.replaceKeyAfterNextSave = rotatedKey

        let envelope = try cachedService.encrypt([profile])

        XCTAssertEqual(countingKeychain.loadCount, 2)
        XCTAssertEqual(try decryptPayload(envelope.payload, keyData: rotatedKey), [profile])
    }

    func testMasterKeyLoadErrorAfterRevisionMismatchIsNotHiddenByStaleCache() throws {
        let countingKeychain = CountingProfileEncryptionKeyStore()
        let cachedService = ProfileEncryptionService(keychain: countingKeychain)
        let profile = StoredConnectionProfile(
            from: ConnectionProfile(name: "Load error", host: "cache.example.com", username: "user")
        )
        _ = try cachedService.encrypt([profile])
        countingKeychain.deleteKeyData(account: ProfileEncryptionService.masterKeyAccount)
        countingKeychain.failNextLoad = true

        XCTAssertThrowsError(try cachedService.encrypt([profile])) { error in
            guard case .keyReadDenied = error as? ProfileEncryptionError else {
                XCTFail("Expected keyReadDenied, got: \(error)")
                return
            }
        }
    }

    private func decryptPayload(
        _ payload: Data,
        keyData: Data
    ) throws -> [StoredConnectionProfile] {
        let sealed = try AES.GCM.SealedBox(combined: payload)
        let plaintext = try AES.GCM.open(sealed, using: SymmetricKey(data: keyData))
        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .iso8601
        return try decoder.decode([StoredConnectionProfile].self, from: plaintext)
    }

    func testEncryptWithoutKeyCreationFailsWhenMasterKeyMissingAndSucceedsOncePresent() throws {
        let profile = StoredConnectionProfile(
            from: ConnectionProfile(name: "Existing", host: "host.example.com", username: "user")
        )

        XCTAssertThrowsError(try service.encrypt([profile], allowKeyCreation: false)) { error in
            XCTAssertEqual(
                error as? ProfileEncryptionError,
                .encryptionFailed(String(localized: "Master encryption key is missing from Keychain."))
            )
        }
        XCTAssertNil(try keychain.loadKeyData(account: ProfileEncryptionService.masterKeyAccount))

        // Once the master key exists, encrypting without key creation succeeds.
        _ = try service.encrypt([profile], allowKeyCreation: true)
        let envelope = try service.encrypt([profile], allowKeyCreation: false)
        XCTAssertEqual(try service.decrypt(envelope), [profile])
    }
}

/// Shared by encryption-service and connection-store tests; never touches Keychain.
struct ReadDeniedProfileEncryptionKeyStore: ProfileEncryptionKeyStoring {
    let status: OSStatus

    var keyDataRevision: UInt64 { 0 }

    func loadKeyData(account: String) throws -> Data? {
        XCTAssertEqual(account, ProfileEncryptionService.masterKeyAccount)
        throw KeychainServiceError.keyReadDenied(status)
    }

    func saveKeyData(_ data: Data, account: String) throws {
        XCTFail("Reading profiles must not replace an inaccessible master key")
        throw KeychainServiceError.keyReadDenied(status)
    }
}

final class CountingProfileEncryptionKeyStore: ProfileEncryptionKeyStoring, @unchecked Sendable {
    private let lock = NSLock()
    private var keyData: Data?
    private var loads = 0
    private var saves = 0
    private var revision: UInt64 = 0
    private var revisionReads = 0
    var replaceKeyDuringNextLoad: Data?
    var replaceKeyAfterNextSave: Data?
    var failNextLoad = false

    var keyDataRevision: UInt64 {
        lock.lock()
        defer { lock.unlock() }
        revisionReads += 1
        return revision
    }

    var revisionReadCount: Int {
        lock.lock()
        defer { lock.unlock() }
        return revisionReads
    }

    var loadCount: Int {
        lock.lock()
        defer { lock.unlock() }
        return loads
    }

    var saveCount: Int {
        lock.lock()
        defer { lock.unlock() }
        return saves
    }

    func loadKeyData(account: String) throws -> Data? {
        lock.lock()
        loads += 1
        if failNextLoad {
            failNextLoad = false
            revision += 1
            lock.unlock()
            throw KeychainServiceError.keyReadDenied(errSecInteractionNotAllowed)
        }
        let loadedData = keyData
        if let replacement = replaceKeyDuringNextLoad {
            replaceKeyDuringNextLoad = nil
            keyData = replacement
            revision += 1
        }
        lock.unlock()
        return loadedData
    }

    func saveKeyData(_ data: Data, account: String) throws {
        lock.lock()
        keyData = data
        saves += 1
        revision += 1
        if let replacement = replaceKeyAfterNextSave {
            replaceKeyAfterNextSave = nil
            keyData = replacement
            revision += 1
        }
        lock.unlock()
    }

    func deleteKeyData(account: String) {
        lock.lock()
        keyData = nil
        revision += 1
        lock.unlock()
    }
}

struct UnexpectedStatusProfileEncryptionKeyStore: ProfileEncryptionKeyStoring {
    let status: OSStatus

    var keyDataRevision: UInt64 { 0 }

    func loadKeyData(account: String) throws -> Data? {
        throw KeychainServiceError.unexpectedStatus(status)
    }

    func saveKeyData(_ data: Data, account: String) throws {
        throw KeychainServiceError.unexpectedStatus(status)
    }
}

extension ProfileEncryptionError: Equatable {
    public static func == (lhs: ProfileEncryptionError, rhs: ProfileEncryptionError) -> Bool {
        switch (lhs, rhs) {
        case (.invalidEnvelope, .invalidEnvelope):
            return true
        case (.encryptionFailed(let left), .encryptionFailed(let right)):
            return left == right
        case (.decryptionFailed(let left), .decryptionFailed(let right)):
            return left == right
        case (.keyReadDenied(let left), .keyReadDenied(let right)):
            return left == right
        case (.decodeFailed(let left), .decodeFailed(let right)):
            return left == right
        default:
            return false
        }
    }
}
