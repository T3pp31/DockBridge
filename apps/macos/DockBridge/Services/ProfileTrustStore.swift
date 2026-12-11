import CryptoKit
import Foundation

enum ProfileTrustStoreError: LocalizedError {
    case readFailed(String)
    case writeFailed(String)
    case verificationFailed

    var errorDescription: String? {
        switch self {
        case .readFailed(let message):
            return String(
                format: String(localized: "Failed to read trusted profile endpoints: %@"),
                message
            )
        case .writeFailed(let message):
            return String(
                format: String(localized: "Failed to save trusted profile endpoints: %@"),
                message
            )
        case .verificationFailed:
            return String(localized: "Trusted profile endpoints failed integrity verification. Re-confirm trust for your connection profiles.")
        }
    }
}

struct ProfileTrustDetectionResult: Sendable {
    let endpointChanges: [ProfileEndpointChange]
    let pendingInitialTrust: [ConnectionProfile]
    let pendingNewProfileTrust: [ConnectionProfile]
}

private struct SignedTrustedEndpointsEnvelope: Codable {
    static let currentVersion = 1

    let version: Int
    let endpoints: [String: TrustedProfileEndpoint]
    let mac: String
}

final class ProfileTrustStore: @unchecked Sendable {
    private let baseDirectory: URL
    private let fileName = "trusted_endpoints.json"
    private let signingKeyStore: ProfileTrustSigningKeyStore
    private let trustLock = NSLock()

    init(
        baseDirectory: URL,
        signingKeyStore: ProfileTrustSigningKeyStore = .shared
    ) {
        self.baseDirectory = baseDirectory
        self.signingKeyStore = signingKeyStore
    }

    private var trustURL: URL {
        baseDirectory.appendingPathComponent(fileName, isDirectory: false)
    }

    /// Sets `0600` on `url` without following a symbolic link.
    ///
    /// `FileManager.setAttributes` resolves links, so a symlink planted at the
    /// store path would chmod its target (a directory target even loses its
    /// search bit). Reject links and non-regular files with `lstat`, then
    /// change the mode with `fchmodat(AT_SYMLINK_NOFOLLOW)`, which never
    /// follows a link swapped in after the check and does not need read
    /// permission, so an owner-unreadable store (e.g. `0200`) can still be
    /// repaired (issue #1377).
    func setSecurePermissions(for url: URL) throws {
        let path = url.path

        var linkStat = stat()
        guard lstat(path, &linkStat) == 0 else {
            throw ProfileTrustStoreError.readFailed(String(cString: strerror(errno)))
        }
        let fileType = linkStat.st_mode & S_IFMT
        guard fileType != S_IFLNK else {
            throw ProfileTrustStoreError.readFailed(
                String(localized: "Refusing to follow symbolic link.")
            )
        }
        guard fileType == S_IFREG else {
            throw ProfileTrustStoreError.readFailed(String(cString: strerror(EINVAL)))
        }

        guard fchmodat(AT_FDCWD, path, mode_t(0o600), AT_SYMLINK_NOFOLLOW) == 0 else {
            throw ProfileTrustStoreError.readFailed(String(cString: strerror(errno)))
        }
    }

    func loadTrustedEndpoints() throws -> [UUID: TrustedProfileEndpoint] {
        let url = trustURL
        var linkStat = stat()
        guard lstat(url.path, &linkStat) == 0 else {
            if errno == ENOENT {
                return [:]
            }
            throw ProfileTrustStoreError.readFailed(String(cString: strerror(errno)))
        }

        do {
            // Repair loose permissions before reading (SecureLocalFileReader
            // rejects anything but 0600/0400). setSecurePermissions refuses
            // symlinks, so a planted link cannot redirect the chmod
            // (issue #1377).
            try setSecurePermissions(for: url)
            let data = try SecureLocalFileReader.readData(from: url)
            return try decodeTrustedEndpoints(from: data)
        } catch let error as ProfileTrustStoreError {
            throw error
        } catch {
            throw ProfileTrustStoreError.readFailed(error.localizedDescription)
        }
    }

    func saveTrustedEndpoints(_ endpoints: [UUID: TrustedProfileEndpoint]) throws {
        let url = trustURL
        let parent = url.deletingLastPathComponent()
        try FileManager.default.createDirectory(at: parent, withIntermediateDirectories: true)

        let records = Dictionary(
            uniqueKeysWithValues: endpoints.map { ($0.key.uuidString, $0.value) }
        )

        do {
            let data = try encodeSignedTrustedEndpoints(records)
            try data.write(to: url, options: .atomic)
            do {
                try setSecurePermissions(for: url)
            } catch ProfileTrustStoreError.readFailed(let message) {
                // Report a permission failure while saving as a write failure.
                throw ProfileTrustStoreError.writeFailed(message)
            }
        } catch let error as ProfileTrustStoreError {
            throw error
        } catch {
            throw ProfileTrustStoreError.writeFailed(error.localizedDescription)
        }
    }

    func detectEndpointChanges(in profiles: [ConnectionProfile]) throws -> ProfileTrustDetectionResult {
        // An absent store is the legitimate first-run state; a store that
        // exists but fails verification (corrupt, tampered, or legacy
        // unsigned) must not be downgraded to "first trust", because that
        // would silently re-register changed endpoints without the warning
        // path (issue #1375). Propagate verificationFailed so the UI can
        // report it explicitly.
        let trusted = try loadTrustedEndpoints()

        if trusted.isEmpty, !profiles.isEmpty {
            return ProfileTrustDetectionResult(
                endpointChanges: [],
                pendingInitialTrust: profiles,
                pendingNewProfileTrust: []
            )
        }

        var changes: [ProfileEndpointChange] = []
        var pendingNewProfiles: [ConnectionProfile] = []

        for profile in profiles {
            let current = TrustedProfileEndpoint(profile: profile)
            guard let known = trusted[profile.id] else {
                pendingNewProfiles.append(profile)
                continue
            }

            if known != current {
                changes.append(
                    ProfileEndpointChange(
                        profileID: profile.id,
                        profileName: profile.displayName,
                        trusted: known,
                        current: current
                    )
                )
            }
        }

        return ProfileTrustDetectionResult(
            endpointChanges: changes,
            pendingInitialTrust: [],
            pendingNewProfileTrust: pendingNewProfiles
        )
    }

    func seedInitialTrust(from profiles: [ConnectionProfile]) throws {
        try replaceTrustedEndpoints(for: profiles)
    }

    func updateTrust(for profile: ConnectionProfile) throws {
        try updateTrusts(for: [profile])
    }

    /// Refreshing saved profiles must not implicitly trust new profiles. Check
    /// membership under the same lock as the merge to avoid stale snapshots.
    func updateTrusts(for profiles: [ConnectionProfile], existingOnly: Bool = false) throws {
        guard !profiles.isEmpty else { return }
        trustLock.lock()
        defer { trustLock.unlock() }
        var trusted = try loadTrustedEndpoints()
        var didUpdate = false
        for profile in profiles where !existingOnly || trusted[profile.id] != nil {
            trusted[profile.id] = TrustedProfileEndpoint(profile: profile)
            didUpdate = true
        }
        if didUpdate {
            try saveTrustedEndpoints(trusted)
        }
    }

    func replaceTrustedEndpoints(for profiles: [ConnectionProfile]) throws {
        trustLock.lock()
        defer { trustLock.unlock() }
        let trusted = Dictionary(
            uniqueKeysWithValues: profiles.map { ($0.id, TrustedProfileEndpoint(profile: $0)) }
        )
        try saveTrustedEndpoints(trusted)
    }

    func acceptChange(_ change: ProfileEndpointChange) throws {
        try mutateTrustedEndpoints { trusted in
            trusted[change.profileID] = change.current
        }
    }

    func removeTrust(for profileID: UUID) throws {
        try mutateTrustedEndpoints { trusted in
            trusted.removeValue(forKey: profileID)
        }
    }

    private func mutateTrustedEndpoints(
        _ mutate: (inout [UUID: TrustedProfileEndpoint]) throws -> Void
    ) throws {
        trustLock.lock()
        defer { trustLock.unlock() }
        var trusted = try loadTrustedEndpoints()
        try mutate(&trusted)
        try saveTrustedEndpoints(trusted)
    }

    private func decodeTrustedEndpoints(from data: Data) throws -> [UUID: TrustedProfileEndpoint] {
        let decoder = JSONDecoder()

        guard let envelope = try? decoder.decode(SignedTrustedEndpointsEnvelope.self, from: data) else {
            // Legacy unsigned dictionaries and malformed, truncated, or
            // unknown-format stores are unauthenticated and cannot be verified.
            // Report them as verificationFailed instead of silently accepting
            // and re-signing an attacker-controlled payload. File-system
            // failures (unreadable, symlink, permissions) still surface as
            // readFailed from SecureLocalFileReader (issue #1378).
            throw ProfileTrustStoreError.verificationFailed
        }
        try verifyEnvelope(envelope)
        return parseEndpointRecords(envelope.endpoints)
    }

    private func parseEndpointRecords(
        _ records: [String: TrustedProfileEndpoint]
    ) -> [UUID: TrustedProfileEndpoint] {
        var endpoints: [UUID: TrustedProfileEndpoint] = [:]
        endpoints.reserveCapacity(records.count)
        for (key, endpoint) in records {
            guard let profileID = UUID(uuidString: key) else { continue }
            endpoints[profileID] = endpoint
        }
        return endpoints
    }

    private func encodeSignedTrustedEndpoints(
        _ records: [String: TrustedProfileEndpoint]
    ) throws -> Data {
        let payload = try encodeEndpointsPayload(records)
        let key = try signingKeyStore.loadOrCreateKey()
        let mac = HMAC<SHA256>.authenticationCode(for: payload, using: key)
        let envelope = SignedTrustedEndpointsEnvelope(
            version: SignedTrustedEndpointsEnvelope.currentVersion,
            endpoints: records,
            mac: Data(mac).base64EncodedString()
        )

        let encoder = JSONEncoder()
        encoder.outputFormatting = [.prettyPrinted, .sortedKeys]
        return try encoder.encode(envelope)
    }

    private func encodeEndpointsPayload(_ records: [String: TrustedProfileEndpoint]) throws -> Data {
        let encoder = JSONEncoder()
        encoder.outputFormatting = [.sortedKeys]
        return try encoder.encode(records)
    }

    private func verifyEnvelope(_ envelope: SignedTrustedEndpointsEnvelope) throws {
        guard envelope.version == SignedTrustedEndpointsEnvelope.currentVersion else {
            throw ProfileTrustStoreError.verificationFailed
        }

        let payload = try encodeEndpointsPayload(envelope.endpoints)
        let key = try signingKeyStore.loadOrCreateKey()

        guard let expected = Data(base64Encoded: envelope.mac),
              HMAC<SHA256>.isValidAuthenticationCode(expected, authenticating: payload, using: key) else {
            throw ProfileTrustStoreError.verificationFailed
        }
    }
}
