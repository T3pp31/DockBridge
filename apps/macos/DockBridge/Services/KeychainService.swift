import Foundation
import Security

enum KeychainServiceError: LocalizedError {
    case encodingFailed
    case unexpectedStatus(OSStatus)
    /// Key read failure that must not prompt the user to delete items,
    /// because deleting the master key would orphan encrypted profiles
    /// (issue #773).
    case keyReadDenied(OSStatus)

    var errorDescription: String? {
        switch self {
        case .encodingFailed:
            return String(localized: "Failed to encode secret for Keychain storage.")
        case .keyReadDenied(let status):
            if status == errSecMissingEntitlement {
                return String(localized: "Keychain is not available in the current app context. Rebuild from Xcode with your Development Team selected. Do not delete DockBridge keychain items; existing encrypted connections would become unrecoverable.")
            }
            return String(localized: "Keychain access was denied while reading the encryption key. Unlock the Keychain and allow access, or restore the same code signature. Do not delete the connection or its keychain entries; encrypted profiles would become unrecoverable.")
        case .unexpectedStatus(let status):
            if status == errSecAuthFailed {
                return String(localized: "Keychain access was denied. This often happens after rebuilding with a different code signature. Delete the connection and save credentials again, or remove stale DockBridge entries in Keychain Access.")
            }
            if status == errSecMissingEntitlement {
                return String(localized: "Keychain is not available in the current app context. Rebuild from Xcode with your Development Team selected, or remove stale DockBridge entries in Keychain Access and save credentials again.")
            }
            if status >= 100_000, status < 200_000 {
                let errno = status - 100_000
                let format = String(localized: "Keychain operation failed (errno %lld). Ensure the app is signed with your Development Team in Xcode (Signing & Capabilities), then rebuild.")
                return String(format: format, Int64(errno))
            }
            let format = String(localized: "Keychain operation failed with status %lld. Ensure the app is signed with your Development Team in Xcode, then rebuild.")
            return String(format: format, Int64(status))
        }
    }
}

/// Credential operations used by connection profiles, separate from encryption keys.
protocol ProfileCredentialStoring: Sendable {
    func keychainAccount(for profileID: UUID, kind: String) -> String
    func savePassword(_ password: String, account: String) throws
    func loadPassword(account: String) throws -> String?
    func deletePassword(account: String) throws
    func savePassphrase(_ passphrase: String, account: String) throws
    func loadPassphrase(account: String) throws -> String?
    func deletePassphrase(account: String) throws
}

/// Master-key operations kept separate from profile credentials so read failures
/// can be exercised without locking or changing the user's Keychain.
protocol ProfileEncryptionKeyStoring: Sendable {
    /// Changes after key data is saved or deleted in this process so cached keys can be invalidated.
    var keyDataRevision: UInt64 { get }
    func saveKeyData(_ data: Data, account: String) throws
    func loadKeyData(account: String) throws -> Data?
}

extension ProfileEncryptionKeyStoring {
    var keyDataRevision: UInt64 { 0 }
}

final class KeychainService: ProfileCredentialStoring, ProfileEncryptionKeyStoring, @unchecked Sendable {
    static let shared = KeychainService()

    private static let keyDataRevisionLock = NSLock()
    private static var mutableKeyDataRevision: UInt64 = 0

    private static var currentKeyDataRevision: UInt64 {
        keyDataRevisionLock.lock()
        defer { keyDataRevisionLock.unlock() }
        return mutableKeyDataRevision
    }

    private static func noteKeyDataMutation() {
        keyDataRevisionLock.lock()
        mutableKeyDataRevision += 1
        keyDataRevisionLock.unlock()
    }

    var keyDataRevision: UInt64 {
        Self.currentKeyDataRevision
    }

    private let serviceName: String
    private let useDataProtectionKeychain: Bool

    private init() {
        self.serviceName = "com.dockbridge"
        self.useDataProtectionKeychain = true
    }

    init(serviceName: String, useDataProtectionKeychain: Bool = false) {
        self.serviceName = serviceName
        self.useDataProtectionKeychain = useDataProtectionKeychain
    }

    func savePassword(_ password: String, account: String) throws {
        try save(secret: password, account: account, kind: "password")
    }

    func loadPassword(account: String) throws -> String? {
        try loadSecret(account: account, kind: "password")
    }

    func deletePassword(account: String) throws {
        try deleteSecret(account: account, kind: "password")
    }

    func savePassphrase(_ passphrase: String, account: String) throws {
        try save(secret: passphrase, account: account, kind: "passphrase")
    }

    func loadPassphrase(account: String) throws -> String? {
        try loadSecret(account: account, kind: "passphrase")
    }

    func deletePassphrase(account: String) throws {
        try deleteSecret(account: account, kind: "passphrase")
    }

    func saveKeyData(_ data: Data, account: String) throws {
        try save(data: data, account: account, kind: "encryption-key")
        Self.noteKeyDataMutation()
    }

    func loadKeyData(account: String) throws -> Data? {
        try loadData(account: account, kind: "encryption-key")
    }

    func deleteKeyData(account: String) throws {
        try deleteData(account: account, kind: "encryption-key")
        Self.noteKeyDataMutation()
    }

    func keychainAccount(for profileID: UUID, kind: String) -> String {
        "\(profileID.uuidString).\(kind)"
    }

    private func save(secret: String, account: String, kind: String) throws {
        guard let data = secret.data(using: .utf8) else {
            throw KeychainServiceError.encodingFailed
        }
        try save(data: data, account: account, kind: kind)
    }

    private func save(data: Data, account: String, kind: String) throws {
        let attributes: [String: Any] = [
            kSecValueData as String: data,
            kSecAttrAccessible as String: kSecAttrAccessibleWhenUnlockedThisDeviceOnly,
        ]

        let query = makeQuery(account: account, kind: kind)
        let updateStatus = SecItemUpdate(query as CFDictionary, attributes as CFDictionary)
        switch updateStatus {
        case errSecSuccess:
            return
        case errSecItemNotFound:
            try addItem(account: account, kind: kind, attributes: attributes)
        default:
            throw KeychainServiceError.unexpectedStatus(updateStatus)
        }
    }

    private func loadSecret(account: String, kind: String) throws -> String? {
        guard let data = try loadData(account: account, kind: kind) else {
            return nil
        }
        return String(data: data, encoding: .utf8)
    }

    private func loadData(account: String, kind: String) throws -> Data? {
        var query = makeQuery(account: account, kind: kind)
        query[kSecReturnData as String] = true
        query[kSecMatchLimit as String] = kSecMatchLimitOne

        var item: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &item)

        switch status {
        case errSecSuccess:
            return item as? Data

        case errSecItemNotFound:
            return nil

        case errSecAuthFailed:
            // Transient failure (e.g. keychain locked). Do NOT delete the
            // item or report it as missing: callers such as
            // loadOrCreateMasterKey would otherwise generate a replacement
            // key and make existing encrypted profiles unrecoverable.
            if kind == "encryption-key" {
                throw KeychainServiceError.keyReadDenied(status)
            }
            throw KeychainServiceError.unexpectedStatus(status)

        default:
            if kind == "encryption-key" {
                throw KeychainServiceError.keyReadDenied(status)
            }
            throw KeychainServiceError.unexpectedStatus(status)
        }
    }

    private func deleteSecret(account: String, kind: String) throws {
        try deleteData(account: account, kind: kind)
    }

    private func deleteData(account: String, kind: String) throws {
        let query = makeQuery(account: account, kind: kind)
        let status = SecItemDelete(query as CFDictionary)
        guard status == errSecSuccess || status == errSecItemNotFound else {
            throw KeychainServiceError.unexpectedStatus(status)
        }
    }

    private func addItem(
        account: String,
        kind: String,
        attributes: [String: Any]
    ) throws {
        var addQuery = makeQuery(account: account, kind: kind)
        addQuery.merge(attributes) { _, new in new }
        try Self.addOrUpdateItem(
            add: { SecItemAdd(addQuery as CFDictionary, nil) },
            update: {
                SecItemUpdate(
                    self.makeQuery(account: account, kind: kind) as CFDictionary,
                    attributes as CFDictionary
                )
            }
        )
    }

    /// Handles a save/delete race and a competing save during recovery.
    /// Continued external contention is reported rather than retried indefinitely.
    static func addOrUpdateItem(add: () -> OSStatus, update: () -> OSStatus) throws {
        let addStatus = add()
        if addStatus == errSecSuccess { return }
        guard addStatus == errSecDuplicateItem else {
            throw KeychainServiceError.unexpectedStatus(addStatus)
        }
        let updateStatus = update()
        if updateStatus == errSecSuccess { return }
        guard updateStatus == errSecItemNotFound else {
            throw KeychainServiceError.unexpectedStatus(updateStatus)
        }
        let recoveryStatus = add()
        if recoveryStatus == errSecSuccess { return }
        guard recoveryStatus == errSecDuplicateItem else {
            throw KeychainServiceError.unexpectedStatus(recoveryStatus)
        }
        // Another writer recreated the item after the failed update. Preserve
        // this save's value by updating that item instead of failing as duplicate.
        let recoveryUpdateStatus = update()
        guard recoveryUpdateStatus == errSecSuccess else {
            throw KeychainServiceError.unexpectedStatus(recoveryUpdateStatus)
        }
    }

    private func makeQuery(account: String, kind: String) -> [String: Any] {
        var query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: serviceName,
            kSecAttrAccount as String: accountLabel(account: account, kind: kind),
        ]
        if useDataProtectionKeychain {
            // Store items in the data-protection keychain so kSecAttrAccessible
            // is honored and re-signing does not invalidate the ACL.
            query[kSecUseDataProtectionKeychain as String] = true
        }
        return query
    }

    private func accountLabel(account: String, kind: String) -> String {
        "\(kind).\(account)"
    }
}
