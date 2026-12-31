import Foundation

/// Persisted release-body cache entry with a freshness timestamp.
struct ReleaseBodyCacheEntry: Codable {
    let storedAt: Date
    let body: Data
}

enum AppUpdateConfig {
    static let githubRepo = AppUpdateReleaseConfig.githubRepo
    static let releasesLatestURL: URL = {
        guard let url = URL(string: "https://api.github.com/repos/\(githubRepo)/releases/latest") else {
            preconditionFailure("generated GitHub repository configuration must produce a valid releases URL")
        }
        return url
    }()
    static let githubAPIAcceptHeader = "application/vnd.github+json"
    static let githubAPIVersion = "2022-11-28"

    /// User-Agent sent to api.github.com (GitHub requires one and recommends
    /// an identifiable client).
    static var userAgent: String {
        "DockBridge/\(VersionComparator.currentAppVersion) (macOS)"
    }

    /// Stored `ETag` from the last successful release check, sent as
    /// `If-None-Match` on the next check to conserve the unauthenticated
    /// rate limit (60 req/h/IP).
    static let etagDefaultsKey = "updateCheckETag"
    /// Test-only storage override. Production code uses standard defaults.
    static var etagDefaults: UserDefaults = .standard
    static func persistETag(_ etag: String) {
        etagDefaults.set(etag, forKey: etagDefaultsKey)
    }
    static func showExistingETag() -> String? {
        etagDefaults.string(forKey: etagDefaultsKey)
    }

    static func clearETag() {
        etagDefaults.removeObject(forKey: etagDefaultsKey)
    }

    /// Cached, decoded release body from the last successful 200 response.
    /// Used to re-evaluate `304 Not Modified` responses: the ETag only tells
    /// us the *server* payload is unchanged, not that the update was applied.
    ///
    /// Stored on disk (not UserDefaults) because release metadata can be
    /// several KB and is re-read on 304 handling; the cache also carries a
    /// timestamp so entries older than a day or dated in the future are invalidated.
    static let releaseBodyCacheFileName = "updateCheckReleaseBody.json"
    static let releaseBodyCacheMaxAge: TimeInterval = 24 * 60 * 60
    /// Test-only cache directory override. Production uses the app caches dir.
    static var releaseBodyCacheDirectory: URL?

    private static func releaseBodyCacheURL() -> URL {
        let dir = releaseBodyCacheDirectory
            ?? FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask)[0]
        return dir.appendingPathComponent(releaseBodyCacheFileName, isDirectory: false)
    }

    @discardableResult
    static func persistReleaseBody(_ body: Data) -> Bool {
        do {
            let entry = ReleaseBodyCacheEntry(storedAt: Date(), body: body)
            let data = try JSONEncoder().encode(entry)
            try data.write(to: releaseBodyCacheURL(), options: .atomic)
            return true
        } catch {
            // Cache failures must never break the update check.
            return false
        }
    }

    static func showCachedReleaseBody(now: Date? = nil) -> Data? {
        guard let data = try? Data(contentsOf: releaseBodyCacheURL()),
              let entry = try? JSONDecoder().decode(ReleaseBodyCacheEntry.self, from: data) else {
            // Purged or damaged cache files cannot support a conditional request.
            clearReleaseBody()
            return nil
        }
        let age = (now ?? Date()).timeIntervalSince(entry.storedAt)
        guard age >= 0, age <= releaseBodyCacheMaxAge else {
            clearReleaseBody()
            return nil
        }
        return entry.body
    }

    static func clearReleaseBody() {
        // A leftover body is safe after interruption; an ETag without a body
        // would cause a conditional request that cannot reuse the response.
        clearETag()
        try? FileManager.default.removeItem(at: releaseBodyCacheURL())
    }

    static let allowedDownloadHosts: Set<String> = ["github.com", "objects.githubusercontent.com"]
    static let githubReleaseDownloadPathPrefix = "/\(githubRepo)/releases/download/"
    static let githubReleasePagePathPrefix = "/\(githubRepo)/releases/"
    static let appName = AppUpdateReleaseConfig.appName
    static let bundleIdentifier = AppUpdateReleaseConfig.bundleIdentifier
    /// Bound update bundle metadata even when signature verification is disabled.
    static let maxInfoPlistSizeBytes = 5 * 1024 * 1024

    // Generated from config/release.toml via scripts/generate-app-update-config.sh.
    static let expectedTeamIdentifier = AppUpdateReleaseConfig.expectedTeamIdentifier
    static let signingCertificateFingerprintSHA256 = AppUpdateReleaseConfig.signingCertificateFingerprintSHA256
    static let requireSignedUpdates = AppUpdateReleaseConfig.requireSignedUpdates
    static let requireNotarizedUpdates = AppUpdateReleaseConfig.requireNotarizedUpdates

    static var unsignedReleaseInstallDisabledMessage: String {
        String(localized: "In-app installation is disabled because DockBridge releases are unsigned. Open the release page to download the DMG manually, verify its checksum and provenance, then install it.")
    }

    /// In-app update installation (download → verify → mount DMG) is only allowed when
    /// a signed or notarized update policy is complete. Unsigned policies keep the
    /// release-page fallback because checksum and bundle metadata alone do not prove
    /// vendor authenticity independently of the release channel.
    static var inAppUpdateInstallationEnabled: Bool {
        isInAppUpdateInstallationEnabled(for: ReleaseVerificationPolicy.current)
    }

    static func isInAppUpdateInstallationEnabled(for policy: ReleaseVerificationPolicy) -> Bool {
        guard policy.requireSignedUpdates || policy.requireNotarizedUpdates,
              !policy.expectedTeamIdentifier.isEmpty,
              !policy.requireSignedUpdates || !policy.signingCertificateFingerprintSHA256.isEmpty else {
            return false
        }
        return true
    }

    static func expectedAssetName(for version: String) -> String {
        "\(appName)-\(version)-macOS.dmg"
    }

    static func expectedChecksumAssetName(for version: String) -> String {
        "\(expectedAssetName(for: version)).sha256"
    }
}
