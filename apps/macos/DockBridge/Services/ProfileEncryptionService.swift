import CryptoKit
import Foundation

enum ProfileEncryptionError: LocalizedError {
    case encryptionFailed(String)
    case decryptionFailed(String)
    /// Access can be restored without replacing the key or deleting profiles.
    case keyReadDenied(String)
    /// The AES-GCM tag verified but the decrypted payload failed to decode as
    /// `[StoredConnectionProfile]`. Usually means the file was written by a
    /// NEWER app version (schema drift) or is otherwise structurally invalid —
    /// NOT a Keychain/master-key problem, so the UI must not suggest deleting
    /// the file.
    case decodeFailed(String)
    case invalidEnvelope

    var errorDescription: String? {
        switch self {
        case .encryptionFailed(let message):
            return String(format: String(localized: "Failed to encrypt connection profiles: %@"), message)
        case .decryptionFailed(let message):
            return String(format: String(localized: "Failed to decrypt connection profiles: %@"), message)
        case .keyReadDenied(let message):
            return message
        case .decodeFailed(let message):
            return String(format: String(localized: "Connection profiles could not be decoded: %@"), message)
        case .invalidEnvelope:
            return String(localized: "Connection profile store has an unsupported or corrupt encrypted format.")
        }
    }
}

struct EncryptedProfilesEnvelope: Codable, Equatable, Sendable {
    static let formatIdentifier = "dockbridge-profiles-v1"

    let format: String
    let payload: Data

    init(payload: Data) {
        format = Self.formatIdentifier
        self.payload = payload
    }
}

final class ProfileEncryptionService: @unchecked Sendable {
    static let masterKeyAccount = "profiles.master-key"

    private let keychain: any ProfileEncryptionKeyStoring
    // Multiple windows can create services sharing the same Keychain item.
    private static let masterKeyLock = NSLock()
    private let masterKeyCacheLock = NSLock()
    /// Guarded by `masterKeyCacheLock`. Keychain errors are not cached; a key
    /// enters the cache only after a successful load or creation.
    private var cachedMasterKey: (key: SymmetricKey, revision: UInt64)?

    init(keychain: any ProfileEncryptionKeyStoring = KeychainService.shared) {
        self.keychain = keychain
    }

    func encrypt(
        _ profiles: [StoredConnectionProfile],
        allowKeyCreation: Bool = true
    ) throws -> EncryptedProfilesEnvelope {
        let encoder = JSONEncoder()
        encoder.dateEncodingStrategy = .iso8601
        let plaintext: Data
        do {
            plaintext = try encoder.encode(profiles)
        } catch {
            throw ProfileEncryptionError.encryptionFailed(error.localizedDescription)
        }

        do {
            let key = try loadMasterKey(allowCreation: allowKeyCreation)
            let sealed = try AES.GCM.seal(plaintext, using: key)
            guard let combined = sealed.combined else {
                throw ProfileEncryptionError.encryptionFailed(
                    String(localized: "AES-GCM seal returned no combined payload.")
                )
            }
            return EncryptedProfilesEnvelope(payload: combined)
        } catch let error as ProfileEncryptionError {
            throw error
        } catch KeychainServiceError.keyReadDenied(let status) {
            throw ProfileEncryptionError.keyReadDenied(
                KeychainServiceError.keyReadDenied(status).localizedDescription
            )
        } catch {
            throw ProfileEncryptionError.encryptionFailed(error.localizedDescription)
        }
    }

    func decrypt(_ envelope: EncryptedProfilesEnvelope) throws -> [StoredConnectionProfile] {
        guard envelope.format == EncryptedProfilesEnvelope.formatIdentifier else {
            throw ProfileEncryptionError.invalidEnvelope
        }

        do {
            let key = try requireMasterKey()
            let sealed = try AES.GCM.SealedBox(combined: envelope.payload)
            let plaintext = try AES.GCM.open(sealed, using: key)
            let decoder = JSONDecoder()
            decoder.dateDecodingStrategy = .iso8601
            do {
                return try decoder.decode([StoredConnectionProfile].self, from: plaintext)
            } catch {
                // Signature was valid; the payload itself is not the shape we
                // expect. Distinguish this from a Keychain / tamper problem so
                // the UI does not recommend deleting a possibly-valid newer file.
                throw ProfileEncryptionError.decodeFailed(error.localizedDescription)
            }
        } catch let error as ProfileEncryptionError {
            throw error
        } catch KeychainServiceError.keyReadDenied(let status) {
            // A temporarily inaccessible key does not mean the ciphertext is corrupt.
            throw ProfileEncryptionError.keyReadDenied(
                KeychainServiceError.keyReadDenied(status).localizedDescription
            )
        } catch {
            throw ProfileEncryptionError.decryptionFailed(error.localizedDescription)
        }
    }

    private func loadMasterKey(allowCreation: Bool) throws -> SymmetricKey {
        try masterKey(
            allowCreation: allowCreation,
            missingKeyError: .encryptionFailed(
                String(localized: "Master encryption key is missing from Keychain.")
            )
        )
    }

    private func requireMasterKey() throws -> SymmetricKey {
        try masterKey(
            allowCreation: false,
            missingKeyError: .decryptionFailed(
                String(localized: "Master encryption key is missing from Keychain.")
            )
        )
    }

    private func masterKey(
        allowCreation: Bool,
        missingKeyError: ProfileEncryptionError
    ) throws -> SymmetricKey {
        if let cachedMasterKey = currentCachedMasterKey() {
            return cachedMasterKey
        }

        Self.masterKeyLock.lock()
        defer { Self.masterKeyLock.unlock() }
        if let cachedMasterKey = currentCachedMasterKey() {
            return cachedMasterKey
        }

        let loaded = try loadMasterKeyDataConsistently()
        if let existing = loaded.data {
            let key = SymmetricKey(data: existing)
            cacheMasterKey(key, revision: loaded.revision)
            return key
        }

        guard allowCreation else {
            throw missingKeyError
        }

        let generatedKey = SymmetricKey(size: .bits256)
        let generatedKeyData = generatedKey.withUnsafeBytes { Data($0) }
        try keychain.saveKeyData(generatedKeyData, account: Self.masterKeyAccount)
        let stored = try loadMasterKeyDataConsistently()
        guard let storedData = stored.data else {
            throw missingKeyError
        }
        let key = SymmetricKey(data: storedData)
        cacheMasterKey(key, revision: stored.revision)
        return key
    }

    private func loadMasterKeyDataConsistently() throws -> (data: Data?, revision: UInt64) {
        while true {
            let revisionBeforeLoad = keychain.keyDataRevision
            let data = try keychain.loadKeyData(account: Self.masterKeyAccount)
            let revisionAfterLoad = keychain.keyDataRevision
            if revisionBeforeLoad == revisionAfterLoad {
                return (data, revisionAfterLoad)
            }
        }
    }

    private func currentCachedMasterKey() -> SymmetricKey? {
        masterKeyCacheLock.lock()
        let revision = keychain.keyDataRevision
        guard let cachedMasterKey, cachedMasterKey.revision == revision else {
            masterKeyCacheLock.unlock()
            return nil
        }
        masterKeyCacheLock.unlock()
        guard keychain.keyDataRevision == revision else { return nil }
        return cachedMasterKey.key
    }

    private func cacheMasterKey(_ key: SymmetricKey, revision: UInt64) {
        masterKeyCacheLock.lock()
        cachedMasterKey = (key, revision)
        masterKeyCacheLock.unlock()
    }
}
