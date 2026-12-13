import CryptoKit
import Foundation
import Security

enum ProfileTrustSigningKeyStoreError: LocalizedError {
    case randomGenerationFailed(OSStatus)
    case unexpectedStatus(OSStatus)
    case keyMismatchDuringMigration

    var errorDescription: String? {
        switch self {
        case .randomGenerationFailed(let status):
            let format = String(localized: "Failed to generate profile trust signing key (status %lld).")
            return String(format: format, Int64(status))
        case .unexpectedStatus(let status):
            let format = String(localized: "Profile trust signing key Keychain operation failed with status %lld.")
            return String(format: format, Int64(status))
        case .keyMismatchDuringMigration:
            return String(localized: "Profile trust signing key migration found a conflicting protected key.")
        }
    }
}

/// Stores the HMAC signing key for `trusted_endpoints.json` in Keychain.
final class ProfileTrustSigningKeyStore: @unchecked Sendable {
    static let shared = ProfileTrustSigningKeyStore()
    // Serialize in-process calls; SecItemAdd resolves races with other processes.
    private static let keychainLock = NSLock()
    /// Guarded by `Self.keychainLock`; mutations invalidate every instance cache.
    private static var cacheGeneration: UInt64 = 0

    struct KeychainOperations: Sendable {
        var copyMatching: @Sendable (CFDictionary, UnsafeMutablePointer<CFTypeRef?>?) -> OSStatus
        var add: @Sendable (CFDictionary) -> OSStatus
        var delete: @Sendable (CFDictionary) -> OSStatus

        static let live = KeychainOperations(
            copyMatching: { SecItemCopyMatching($0, $1) },
            add: { SecItemAdd($0, nil) },
            delete: { SecItemDelete($0) }
        )
    }

    private let operations: KeychainOperations
    private let serviceName: String
    private let account = "profile-trust.hmac-key"
    /// Guarded by `Self.keychainLock`. Once the legacy Keychain item is
    /// confirmed absent, migrated, or cleaned up (or deliberately kept because
    /// it holds a different key), subsequent protected-key loads skip the
    /// extra legacy lookup (issue #1441).
    private var legacyKeyCleanupCompleted = false
    /// Guarded by `Self.keychainLock`; Keychain data is cached only after a
    /// successful load or creation so transient Keychain errors do not stick.
    private var cachedKey: (key: SymmetricKey, generation: UInt64)?

    init(serviceName: String = "com.dockbridge", operations: KeychainOperations = .live) {
        self.serviceName = serviceName
        self.operations = operations
    }

    /// Checks for a readable key without creating one; Keychain failures are propagated.
    var hasExistingKey: Bool {
        get throws {
            Self.keychainLock.lock()
            defer { Self.keychainLock.unlock() }
            let exists = try keyExists(usingDataProtection: true)
                || keyExists(usingDataProtection: false)
            if !exists {
                cachedKey = nil
                Self.cacheGeneration &+= 1
            }
            return exists
        }
    }

    func loadOrCreateKey() throws -> SymmetricKey {
        Self.keychainLock.lock()
        defer { Self.keychainLock.unlock() }

        if let cachedKey, cachedKey.generation == Self.cacheGeneration {
            if !legacyKeyCleanupCompleted {
                let data = cachedKey.key.withUnsafeBytes { Data($0) }
                cleanupLegacyKeyIfMatching(data)
            }
            return cachedKey.key
        }
        if let data = try loadKeyData() {
            let key = SymmetricKey(data: data)
            cachedKey = (key, Self.cacheGeneration)
            return key
        }

        var bytes = [UInt8](repeating: 0, count: 32)
        let status = SecRandomCopyBytes(kSecRandomDefault, bytes.count, &bytes)
        guard status == errSecSuccess else {
            throw ProfileTrustSigningKeyStoreError.randomGenerationFailed(status)
        }

        let data = Data(bytes)
        let stored = try addKeyDataUnlessAlreadyCreated(data)
        // `loadKeyData()` above already confirmed neither protected nor legacy
        // key existed before creation.
        legacyKeyCleanupCompleted = true
        Self.cacheGeneration &+= 1
        let key = SymmetricKey(data: stored)
        cachedKey = (key, Self.cacheGeneration)
        return key
    }

    func deleteKey() throws {
        Self.keychainLock.lock()
        defer { Self.keychainLock.unlock() }
        legacyKeyCleanupCompleted = false
        cachedKey = nil
        Self.cacheGeneration &+= 1

        // Delete the legacy item first so it cannot migrate back after
        // deletion. If legacy deletion fails, fail closed: deleting the
        // protected item first would let a later `loadOrCreateKey` resurrect it.
        try deleteKey(usingDataProtection: false)
        try deleteKey(usingDataProtection: true)
    }

    private func deleteKey(usingDataProtection: Bool) throws {
        let query = makeQuery(usingDataProtection: usingDataProtection)
        let status = operations.delete(query as CFDictionary)
        guard status == errSecSuccess || status == errSecItemNotFound else {
            throw ProfileTrustSigningKeyStoreError.unexpectedStatus(status)
        }
    }

    private func loadKeyData() throws -> Data? {
        if let data = try loadKeyData(usingDataProtection: true) {
            cleanupLegacyKeyIfMatching(data)
            return data
        }
        guard let legacyData = try loadKeyData(usingDataProtection: false) else {
            return nil
        }
        // A legacy key is present; clear the completion flag before migrating
        // so an interrupted migration (e.g. legacy delete fails after protected
        // add succeeds) still retries cleanup on the next load.
        legacyKeyCleanupCompleted = false

        // Preserve signatures already stored in trusted_endpoints.json. A failed
        // migration must leave the legacy key intact and must not create a new key.
        let migratedData = try addKeyDataUnlessAlreadyCreated(legacyData)
        guard migratedData == legacyData else {
            throw ProfileTrustSigningKeyStoreError.keyMismatchDuringMigration
        }
        try deleteKey(usingDataProtection: false)
        legacyKeyCleanupCompleted = true
        return migratedData
    }

    private func cleanupLegacyKeyIfMatching(_ protectedData: Data) {
        guard !legacyKeyCleanupCompleted else { return }
        // Best-effort recovery from a migration that was interrupted after the
        // protected item was created. Never migrate or replace keys here.
        do {
            guard let legacyData = try loadKeyData(usingDataProtection: false) else {
                legacyKeyCleanupCompleted = true
                return
            }
            guard legacyData == protectedData else {
                legacyKeyCleanupCompleted = true
                return
            }
            try deleteKey(usingDataProtection: false)
            legacyKeyCleanupCompleted = true
        } catch {
            // Leave `legacyKeyCleanupCompleted` false on transient Keychain
            // errors so a later load can retry best-effort cleanup.
            AppLogging.keychain.error("legacy profile trust key cleanup failed: \(error.localizedDescription, privacy: .public)")
        }
    }

    private func keyExists(usingDataProtection: Bool) throws -> Bool {
        var query = makeQuery(usingDataProtection: usingDataProtection)
        query[kSecReturnData as String] = false
        query[kSecMatchLimit as String] = kSecMatchLimitOne
        let status = operations.copyMatching(query as CFDictionary, nil)
        switch status {
        case errSecSuccess:
            return true
        case errSecItemNotFound:
            return false
        default:
            throw ProfileTrustSigningKeyStoreError.unexpectedStatus(status)
        }
    }

    private func loadKeyData(usingDataProtection: Bool) throws -> Data? {
        var query = makeQuery(usingDataProtection: usingDataProtection)
        query[kSecReturnData as String] = true
        query[kSecMatchLimit as String] = kSecMatchLimitOne

        var item: CFTypeRef?
        let status = operations.copyMatching(query as CFDictionary, &item)

        switch status {
        case errSecSuccess:
            guard let data = item as? Data else {
                throw ProfileTrustSigningKeyStoreError.unexpectedStatus(errSecDecode)
            }
            return data
        case errSecItemNotFound:
            return nil
        default:
            throw ProfileTrustSigningKeyStoreError.unexpectedStatus(status)
        }
    }

    private func addKeyDataUnlessAlreadyCreated(_ data: Data) throws -> Data {
        var query = makeQuery()
        let attributes: [String: Any] = [
            kSecValueData as String: data,
            kSecAttrAccessible as String: kSecAttrAccessibleWhenUnlockedThisDeviceOnly,
        ]
        query.merge(attributes) { _, new in new }

        let status = operations.add(query as CFDictionary)
        switch status {
        case errSecSuccess:
            return data
        case errSecDuplicateItem:
            if let existingData = try loadKeyData(usingDataProtection: true) {
                return existingData
            }
            throw ProfileTrustSigningKeyStoreError.unexpectedStatus(status)
        default:
            throw ProfileTrustSigningKeyStoreError.unexpectedStatus(status)
        }
    }

    private func makeQuery(usingDataProtection: Bool = true) -> [String: Any] {
        [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: serviceName,
            kSecAttrAccount as String: account,
            kSecUseDataProtectionKeychain as String: usingDataProtection,
        ]
    }
}
