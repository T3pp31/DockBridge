import Foundation

enum ConnectionStoreError: LocalizedError {
    case readFailed(String)
    case writeFailed(String)
    case corruptEncryptedStore
    /// The decrypted payload decodes for verification but is not the shape
    /// this build supports — usually written by a newer DockBridge (schema
    /// drift). Do NOT suggest deleting the file.
    case incompatibleSchema(String)

    var errorDescription: String? {
        switch self {
        case .readFailed(let message):
            return String(
                format: String(localized: "Failed to read connection profiles: %@"),
                message
            )
        case .writeFailed(let message):
            return String(
                format: String(localized: "Failed to save connection profiles: %@"),
                message
            )
        case .corruptEncryptedStore:
            return String(localized: "Connection profiles could not be decrypted. The encrypted store or its Keychain master key may be corrupt. Remove ~/Library/Application Support/DockBridge/profiles.json and recreate profiles, or restore both profiles.json and Keychain items from backup.")
        case .incompatibleSchema(let message):
            return String(
                format: String(localized: "Connection profiles were created by a newer version of DockBridge and cannot be read by this build. Update the app instead of deleting profiles.json. (%@)"),
                message
            )
        }
    }
}

/// Persists connection profiles as AES-GCM encrypted JSON in Application Support.
///
/// Profile metadata is encrypted with a master key stored in Keychain. Passwords and passphrases
/// remain in Keychain only. See `docs/security.md`.
final class ConnectionStore: @unchecked Sendable {
    static let shared = ConnectionStore()

    private let profilesBaseDirectory: URL
    private let trustStore: ProfileTrustStore
    private let encryptionService: ProfileEncryptionService
    /// Serializes every read and write of `profiles.json` (including the
    /// legacy plaintext migration performed on read) so concurrent
    /// loads/upserts/deletes do not overwrite each other (issues #691, #1149).
    /// `NSLock` is not reentrant: methods suffixed `Locked` require the caller
    /// to hold it, and public methods that take it must never be called while
    /// it is held. Trust-store calls are made outside this lock where possible.
    private let mutationLock = NSLock()
    private let fileName = "profiles.json"

    private struct ProfileSnapshot {
        var profiles: [ConnectionProfile]
        var refreshedPayload: [StoredConnectionProfile]? = nil
    }

    init(
        settings: AppSettingsService = .shared,
        trustStore: ProfileTrustStore? = nil,
        encryptionService: ProfileEncryptionService? = nil
    ) {
        self.profilesBaseDirectory = settings.appSupportDirectory
        self.trustStore = trustStore ?? ProfileTrustStore(baseDirectory: settings.appSupportDirectory)
        self.encryptionService = encryptionService ?? ProfileEncryptionService()
    }

    init(
        baseDirectory: URL,
        trustStore: ProfileTrustStore? = nil,
        encryptionService: ProfileEncryptionService? = nil
    ) {
        self.profilesBaseDirectory = baseDirectory
        self.trustStore = trustStore ?? ProfileTrustStore(baseDirectory: baseDirectory)
        self.encryptionService = encryptionService ?? ProfileEncryptionService()
    }

    private var profilesURL: URL {
        profilesBaseDirectory.appendingPathComponent(fileName, isDirectory: false)
    }

    func setSecurePermissions(for url: URL) throws {
        do {
            try SecureLocalFilePermissions.setSecurePermissions(for: url)
        } catch let error as SecureLocalFilePermissionsError {
            throw ConnectionStoreError.readFailed(error.localizedDescription)
        }
    }

    func loadProfiles() throws -> [ConnectionProfile] {
        try loadProfilesWithEndpointCheck().profiles
    }

    func loadProfilesWithEndpointCheck() throws -> ProfileLoadResult {
        // A legacy plaintext store is migrated to encrypted storage on read,
        // so reads must serialize with upsert/delete too; otherwise a
        // concurrent mutation can be overwritten by the migration write
        // (issue #1149). Reading may also persist refreshed private-key
        // bookmarks (issue #1146), so that write needs the same serialization.
        // Only the disk read (and possible migration write) needs the lock;
        // endpoint detection works on this snapshot and the trust store.
        mutationLock.lock()
        let profiles: [ConnectionProfile]
        do {
            defer { mutationLock.unlock() }
            let snapshot = try readProfilesFromDiskLocked()
            persistRefreshedBookmarksLocked(in: snapshot)
            profiles = snapshot.profiles
        }
        let detection = try trustStore.detectEndpointChanges(in: profiles)
        return ProfileLoadResult(
            profiles: profiles,
            endpointChanges: detection.endpointChanges,
            pendingInitialTrust: detection.pendingInitialTrust,
            pendingNewProfileTrust: detection.pendingNewProfileTrust
        )
    }

    func saveProfiles(_ profiles: [ConnectionProfile], updateTrust: Bool = true) throws {
        mutationLock.lock()
        defer { mutationLock.unlock() }
        try saveProfilesLocked(profiles, updateTrust: updateTrust)
    }

    /// Writes `profiles.json`. The caller must hold `mutationLock`.
    private func saveProfilesLocked(_ profiles: [ConnectionProfile], updateTrust: Bool = true) throws {
        let stored = profiles.map(StoredConnectionProfile.init(from:))
        // Never create a replacement master key when profiles.json already exists
        // on disk; doing so would overwrite existing ciphertext that could still
        // be recovered once the original key is restored (issue #1438).
        try writeEncryptedProfiles(
            stored,
            updateTrust: updateTrust,
            sourceProfiles: profiles,
            allowMasterKeyCreation: !profilesFileExistsOnDisk()
        )
    }

    /// Returns `true` if `profiles.json` exists (including symlinks) or if its
    /// absence cannot be verified (fail closed so key creation is disallowed).
    private func profilesFileExistsOnDisk() -> Bool {
        var fileStat = stat()
        return lstat(profilesURL.path, &fileStat) == 0 || errno != ENOENT
    }

    func upsert(_ profile: ConnectionProfile) throws -> [ConnectionProfile] {
        mutationLock.lock()
        defer { mutationLock.unlock() }
        var profiles = try readProfilesFromDiskLocked().profiles
        if let index = profiles.firstIndex(where: { $0.id == profile.id }) {
            profiles[index] = profile
        } else {
            profiles.append(profile)
        }
        try saveProfilesLocked(profiles)
        return profiles
    }

    func delete(id: UUID) throws -> [ConnectionProfile] {
        mutationLock.lock()
        defer { mutationLock.unlock() }
        var profiles = try readProfilesFromDiskLocked().profiles
        profiles.removeAll { $0.id == id }
        // Skip the batch trust refresh here: the removed profile is gone from
        // `profiles`, so `updateTrusts` would only re-verify the remaining
        // entries, and `removeTrust` below already rewrites the store once
        // (issue #1374).
        try saveProfilesLocked(profiles, updateTrust: false)
        do {
            try trustStore.removeTrust(for: id)
        } catch {
            // The encrypted profile file is already saved. A secondary trust
            // cleanup failure must not prevent callers from updating their list.
            AppLogging.connection.error(
                "profile trust removal failed after deleting profile: \(error.localizedDescription, privacy: .public)"
            )
        }
        return profiles
    }

    func acceptEndpointChange(_ change: ProfileEndpointChange) throws {
        try trustStore.acceptChange(change)
    }

    func seedInitialTrust(for profiles: [ConnectionProfile]) throws {
        try trustStore.seedInitialTrust(from: profiles)
    }

    func trustProfiles(_ profiles: [ConnectionProfile]) throws {
        try trustStore.updateTrusts(for: profiles)
    }

    func restoreTrustedEndpoint(for change: ProfileEndpointChange) throws -> [ConnectionProfile] {
        mutationLock.lock()
        defer { mutationLock.unlock() }
        let snapshot = try readProfilesFromDiskLocked()
        var profiles = snapshot.profiles
        guard let index = profiles.firstIndex(where: { $0.id == change.profileID }) else {
            persistRefreshedBookmarksLocked(in: snapshot)
            return profiles
        }

        profiles[index].host = change.trusted.host
        profiles[index].port = change.trusted.port
        profiles[index].username = change.trusted.username

        try saveProfilesLocked(profiles, updateTrust: false)
        return profiles
    }

    func endpointChange(for profile: ConnectionProfile) throws -> ProfileEndpointChange? {
        let trusted = try trustStore.loadTrustedEndpoints()
        guard let known = trusted[profile.id] else { return nil }
        let current = TrustedProfileEndpoint(profile: profile)
        guard known != current else { return nil }
        return ProfileEndpointChange(
            profileID: profile.id,
            profileName: profile.displayName,
            trusted: known,
            current: current
        )
    }

    /// Reads (and, for a legacy plaintext store, migrates) `profiles.json`.
    /// The caller must hold `mutationLock`.
    private func readProfilesFromDiskLocked() throws -> ProfileSnapshot {
        let url = profilesURL
        guard FileManager.default.fileExists(atPath: url.path) else {
            return ProfileSnapshot(profiles: [])
        }

        try setSecurePermissions(for: url)

        let data: Data
        do {
            data = try SecureLocalFileReader.readData(from: url)
        } catch {
            throw ConnectionStoreError.readFailed(error.localizedDescription)
        }

        if let envelope = try? JSONDecoder().decode(EncryptedProfilesEnvelope.self, from: data),
           envelope.format == EncryptedProfilesEnvelope.formatIdentifier {
            do {
                let snapshot = try refreshBookmarks(in: encryptionService.decrypt(envelope))
                removeLegacyPlaintextBackupsLocked()
                return snapshot
            } catch let error as ProfileEncryptionError {
                switch error {
                case .invalidEnvelope, .decryptionFailed:
                    throw ConnectionStoreError.corruptEncryptedStore
                case .decodeFailed(let message):
                    // Signature verified; the payload shape is unexpected —
                    // do not recommend deleting a possibly-newer valid file.
                    throw ConnectionStoreError.incompatibleSchema(message)
                case .keyReadDenied(let message), .encryptionFailed(let message):
                    throw ConnectionStoreError.readFailed(message)
                }
            } catch {
                throw ConnectionStoreError.readFailed(error.localizedDescription)
            }
        }

        let decoder = JSONDecoder()
        decoder.dateDecodingStrategy = .iso8601
        if let legacyProfiles = try? decoder.decode([ConnectionProfile].self, from: data) {
            // Refresh stale private-key bookmarks before the one-way migration
            // so the encrypted store starts with usable bookmark data
            // (issue #1146).
            let migrated = legacyProfiles.map { profile -> ConnectionProfile in
                var profile = profile
                profile.refreshStalePrivateKeyBookmark()
                return profile
            }
            let stored = migrated.map(StoredConnectionProfile.init(from:))
            do {
                try writeEncryptedProfiles(
                    stored,
                    updateTrust: false,
                    sourceProfiles: migrated,
                    allowMasterKeyCreation: true
                )
            } catch {
                throw ConnectionStoreError.writeFailed(error.localizedDescription)
            }
            removeLegacyPlaintextBackupsLocked()
            return ProfileSnapshot(profiles: stored.map { $0.toConnectionProfile() })
        }

        throw ConnectionStoreError.readFailed(
            String(localized: "Unsupported profiles.json format.")
        )
    }

    private func refreshBookmarks(in stored: [StoredConnectionProfile]) -> ProfileSnapshot {
        var refreshedPayload: [StoredConnectionProfile]?
        let profiles = stored.enumerated().map { index, entry in
            let (profile, bookmarkChanged) = entry.refreshingPrivateKeyBookmark()
            if bookmarkChanged {
                if refreshedPayload == nil { refreshedPayload = stored }
                refreshedPayload?[index].privateKeyBookmark = profile.privateKeyBookmark
            }
            return profile
        }
        return ProfileSnapshot(profiles: profiles, refreshedPayload: refreshedPayload)
    }

    /// Best-effort persistence on reads that won't otherwise save the profiles (issue #1146).
    /// Mutations save the refreshed runtime profiles in their own encrypted write.
    private func persistRefreshedBookmarksLocked(in snapshot: ProfileSnapshot) {
        guard let payload = snapshot.refreshedPayload else { return }
        do {
            try writeEncryptedProfiles(
                payload,
                updateTrust: false,
                sourceProfiles: snapshot.profiles,
                allowMasterKeyCreation: false
            )
        } catch {
            AppLogging.connection.error(
                "refreshed bookmark save failed: \(error.localizedDescription, privacy: .public)"
            )
        }
    }

    /// Removes plaintext migration backups created by earlier releases after
    /// the encrypted store is readable. Cleanup is best-effort: a secondary
    /// deletion failure must not make otherwise readable profiles unavailable
    /// (the same policy as refreshed bookmark persistence in issue #1146).
    /// The caller must hold `mutationLock`.
    private func removeLegacyPlaintextBackupsLocked() {
        let directory = profilesBaseDirectory
        guard FileManager.default.fileExists(atPath: directory.path) else { return }
        let backupNames: [String]
        do {
            backupNames = try FileManager.default.contentsOfDirectory(atPath: directory.path)
        } catch {
            AppLogging.connection.error(
                "legacy plaintext backup enumeration failed: \(error.localizedDescription, privacy: .public)"
            )
            return
        }

        for name in backupNames where isLegacyPlaintextBackupName(name) {
            let backupURL = directory.appendingPathComponent(name)
            do {
                let attributes = try FileManager.default.attributesOfItem(atPath: backupURL.path)
                guard attributes[.type] as? FileAttributeType == .typeRegular else { continue }
                try FileManager.default.removeItem(at: backupURL)
            } catch {
                AppLogging.connection.error(
                    "legacy plaintext backup removal failed for \(name, privacy: .public): \(error.localizedDescription, privacy: .public)"
                )
            }
        }
    }

    /// Earlier releases used `profiles.json.bak-<ISO8601 stamp>` and added
    /// `-<number>` only for same-second collisions. Restrict cleanup to that
    /// exact app-generated shape so manually created recovery copies survive.
    private func isLegacyPlaintextBackupName(_ name: String) -> Bool {
        let pattern = #"^profiles\.json\.bak-\d{4}-\d{2}-\d{2}T\d{2}-\d{2}-\d{2}(?:Z|-\d{2}-\d{2})(?:-\d+)?$"#
        return name.range(of: pattern, options: .regularExpression) != nil
    }

    private func writeEncryptedProfiles(
        _ stored: [StoredConnectionProfile],
        updateTrust: Bool,
        sourceProfiles: [ConnectionProfile],
        allowMasterKeyCreation: Bool
    ) throws {
        let url = profilesURL
        let parent = url.deletingLastPathComponent()
        try FileManager.default.createDirectory(at: parent, withIntermediateDirectories: true)

        do {
            let envelope = try encryptionService.encrypt(stored, allowKeyCreation: allowMasterKeyCreation)
            let encoder = JSONEncoder()
            encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
            let data = try encoder.encode(envelope)
            try data.write(to: url, options: .atomic)
            do {
                try SecureLocalFilePermissions.setSecurePermissions(for: url)
            } catch let error as SecureLocalFilePermissionsError {
                throw ConnectionStoreError.writeFailed(error.localizedDescription)
            }
            if updateTrust {
                do {
                    try trustStore.updateTrusts(for: sourceProfiles, existingOnly: true)
                } catch {
                    // The encrypted profile file is already saved. Trust-store
                    // refresh is a secondary operation: report success for the
                    // write and let the next load re-detect changes.
                    AppLogging.connection.error(
                        "profile trust refresh failed after saving profiles: \(error.localizedDescription, privacy: .public)"
                    )
                }
            }
        } catch let error as ProfileEncryptionError {
            throw ConnectionStoreError.writeFailed(error.localizedDescription)
        } catch let error as ConnectionStoreError {
            throw error
        } catch {
            throw ConnectionStoreError.writeFailed(error.localizedDescription)
        }
    }
}
