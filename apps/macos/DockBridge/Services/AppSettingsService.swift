import Foundation

enum DockBridgePaths {
    static var appSupportDirectory: URL {
        let base = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? FileManager.default.homeDirectoryForCurrentUser
                .appendingPathComponent("Library/Application Support", isDirectory: true)
        #if DEBUG
            let directory = UITestHarness.usesIsolatedDataRoot
                ? UITestHarness.isolatedAppSupportDirectory
                : base.appendingPathComponent("DockBridge", isDirectory: true)
        #else
            let directory = base.appendingPathComponent("DockBridge", isDirectory: true)
        #endif
        try? FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        return directory
    }

    static var knownHostsFile: URL {
        appSupportDirectory.appendingPathComponent("known_hosts.json", isDirectory: false)
    }
}

enum AppSettingsKeys {
    static let connectionTimeoutSecs = "connectionTimeoutSecs"
    static let sessionHealthCheckIntervalSecs = "sessionHealthCheckIntervalSecs"
    static let transferRetryCount = "transferRetryCount"
    static let transferChunkSizeBytes = "transferChunkSizeBytes"
    static let transferDownloadPipelineDepth = "transferDownloadPipelineDepth"
    static let transferUploadPipelineDepth = "transferUploadPipelineDepth"
    static let transferFileParallelism = "transferFileParallelism"
    static let sshInactivityTimeoutSecs = "sshInactivityTimeoutSecs"
    static let sshKeepaliveIntervalSecs = "sshKeepaliveIntervalSecs"
    static let defaultLocalPath = "defaultLocalPath"
    static let defaultLocalBookmark = "defaultLocalBookmark"
    static let showHiddenFiles = "showHiddenFiles"
    static let mergeOpensshKnownHostsOnConnect = "mergeOpensshKnownHostsOnConnect"
    static let opensshKnownHostsPath = "opensshKnownHostsPath"
    static let opensshKnownHostsBookmark = "opensshKnownHostsBookmark"
    static let knownHostsStrictMode = "knownHostsStrictMode"
    static let failConnectOnOpensshMergeError = "failConnectOnOpensshMergeError"
    static let directoryWalkMaxFiles = "directoryWalkMaxFiles"
    static let directoryWalkMaxDepth = "directoryWalkMaxDepth"
    static let directoryWalkMaxTotalBytes = "directoryWalkMaxTotalBytes"
    static let transferOverwritePolicy = "transferOverwritePolicy"
    static let notifyWhenTransfersFinish = "notifyWhenTransfersFinish"
    static let playTransferNotificationSound = "playTransferNotificationSound"
    static let skippedUpdateVersion = "skippedUpdateVersion"
    static let lastUpdateCheckAt = "lastUpdateCheckAt"
    static let updateCheckBackoffUntil = "updateCheckBackoffUntil"
}

extension Notification.Name {
    static let appConfigDidChange = Notification.Name("DockBridgeAppConfigDidChange")
}

/// Returns the value only when it is non-negative so a corrupt/negative
/// UserDefaults entry cannot trap on `UInt64(...)` conversion.
private func nonNegative(_ value: Int?) -> Int? {
    guard let value, value >= 0 else { return nil }
    return value
}

/// Loads an optional positive timeout. A stored zero is the explicit
/// disabled sentinel; missing or corrupt negative values fall back to the
/// registered application default.
private func loadOptionalPositiveTimeout(_ value: Int?, defaultValue: UInt64?) -> UInt64? {
    guard let value, value >= 0 else { return defaultValue }
    return value == 0 ? nil : UInt64(value)
}

final class AppSettingsService: @unchecked Sendable {
    static let shared = AppSettingsService(defaults: defaultUserDefaults())

    private static func defaultUserDefaults() -> UserDefaults {
        #if DEBUG
            if UITestHarness.usesIsolatedDataRoot {
                return UITestHarness.makeUserDefaults()
            }
        #endif
        return .standard
    }

    private let defaults: UserDefaults
    private let bookmarkService: SecurityScopedBookmarkService

    init(
        defaults: UserDefaults = .standard,
        bookmarkService: SecurityScopedBookmarkService = .shared
    ) {
        self.defaults = defaults
        self.bookmarkService = bookmarkService
        registerDefaults()
    }

    private func registerDefaults() {
        defaults.register(defaults: [
            AppSettingsKeys.connectionTimeoutSecs: Int(AppConfig.default.connectionTimeoutSecs),
            AppSettingsKeys.sessionHealthCheckIntervalSecs: Int(AppConfig.default.sessionHealthCheckIntervalSecs),
            AppSettingsKeys.transferRetryCount: Int(AppConfig.default.transferRetryCount),
            AppSettingsKeys.transferChunkSizeBytes: Int(AppConfig.default.transferChunkSizeBytes),
            AppSettingsKeys.transferDownloadPipelineDepth: Int(AppConfig.default.transferDownloadPipelineDepth),
            AppSettingsKeys.transferUploadPipelineDepth: Int(AppConfig.default.transferUploadPipelineDepth),
            AppSettingsKeys.transferFileParallelism: Int(AppConfig.default.transferFileParallelism),
            AppSettingsKeys.sshInactivityTimeoutSecs: AppConfig.default.sshInactivityTimeoutSecs,
            AppSettingsKeys.sshKeepaliveIntervalSecs: Int(AppConfig.default.sshKeepaliveIntervalSecs),
            AppSettingsKeys.defaultLocalPath: AppConfig.default.defaultLocalPath,
            AppSettingsKeys.showHiddenFiles: AppConfig.default.showHiddenFiles,
            AppSettingsKeys.mergeOpensshKnownHostsOnConnect: AppConfig.default.mergeOpensshKnownHostsOnConnect,
            AppSettingsKeys.opensshKnownHostsPath: AppConfig.default.opensshKnownHostsPath,
            AppSettingsKeys.knownHostsStrictMode: AppConfig.default.knownHostsStrictMode,
            AppSettingsKeys.failConnectOnOpensshMergeError: AppConfig.default.failConnectOnOpensshMergeError,
            AppSettingsKeys.directoryWalkMaxFiles: Int(AppConfig.default.directoryWalkMaxFiles),
            AppSettingsKeys.directoryWalkMaxDepth: Int(AppConfig.default.directoryWalkMaxDepth),
            AppSettingsKeys.directoryWalkMaxTotalBytes: Int(AppConfig.default.directoryWalkMaxTotalBytes),
            AppSettingsKeys.transferOverwritePolicy: AppConfig.default.transferOverwritePolicy.rawValue,
            AppSettingsKeys.notifyWhenTransfersFinish: AppConfig.default.notifyWhenTransfersFinish,
            AppSettingsKeys.playTransferNotificationSound: AppConfig.default.playTransferNotificationSound,
        ])
    }

    var appSupportDirectory: URL {
        DockBridgePaths.appSupportDirectory
    }

    func loadConfig() -> AppConfig {
        // Integer fields are read clamp-safe: `UInt64(Int)` / `UInt32(Int)`
        // trap at runtime on negative or out-of-range values, which a broken
        // plist or a different app version can produce. Clamp instead of
        // crashing so the app always launches.
        let minChunk = 4_096
        let maxChunk = 8_388_608
        // Upper bounds keep runaway plist values from becoming effectively
        // infinite retries/timeouts.
        let maxRetryCount = 100
        let maxTimeoutSecs = 86_400
        let healthCheckRange = AppConfig.sessionHealthCheckIntervalRange
        let minUploadPipelineDepth = 1
        let maxUploadPipelineDepth = 256
        let minDownloadPipelineDepth = 1
        let maxDownloadPipelineDepth = 256
        let minFileParallelism = 1
        let maxFileParallelism = 4

        let rawChunkSize = defaults.integer(forKey: AppSettingsKeys.transferChunkSizeBytes)
        let chunkSize = rawChunkSize == 0
            ? Int(AppConfig.default.transferChunkSizeBytes)
            : rawChunkSize

        return AppConfig(
            connectionTimeoutSecs: UInt64(
                clamping: min(
                    maxTimeoutSecs,
                    max(1, defaults.integer(forKey: AppSettingsKeys.connectionTimeoutSecs))
                )
            ),
            sessionHealthCheckIntervalSecs: UInt64(
                clamping: min(
                    healthCheckRange.upperBound,
                    max(healthCheckRange.lowerBound, defaults.integer(forKey: AppSettingsKeys.sessionHealthCheckIntervalSecs))
                )
            ),
            transferRetryCount: UInt32(
                clamping: min(
                    maxRetryCount,
                    max(0, defaults.integer(forKey: AppSettingsKeys.transferRetryCount))
                )
            ),
            transferChunkSizeBytes: UInt64(
                clamping: min(maxChunk, max(minChunk, chunkSize))
            ),
            transferDownloadPipelineDepth: UInt64(
                clamping: min(
                    maxDownloadPipelineDepth,
                    max(
                        minDownloadPipelineDepth,
                        defaults.object(forKey: AppSettingsKeys.transferDownloadPipelineDepth) as? Int
                            ?? Int(AppConfig.default.transferDownloadPipelineDepth)
                    )
                )
            ),
            transferUploadPipelineDepth: UInt64(
                clamping: min(
                    maxUploadPipelineDepth,
                    max(
                        minUploadPipelineDepth,
                        defaults.object(forKey: AppSettingsKeys.transferUploadPipelineDepth) as? Int
                            ?? Int(AppConfig.default.transferUploadPipelineDepth)
                    )
                )
            ),
            transferFileParallelism: UInt64(
                clamping: min(
                    maxFileParallelism,
                    max(
                        minFileParallelism,
                        defaults.object(forKey: AppSettingsKeys.transferFileParallelism) as? Int
                            ?? Int(AppConfig.default.transferFileParallelism)
                    )
                )
            ),
            sshInactivityTimeoutSecs: loadOptionalPositiveTimeout(
                defaults.object(forKey: AppSettingsKeys.sshInactivityTimeoutSecs) as? Int,
                defaultValue: AppConfig.default.sshInactivityTimeoutSecs
            ),
            sshKeepaliveIntervalSecs: UInt64(
                nonNegative(
                    defaults.object(forKey: AppSettingsKeys.sshKeepaliveIntervalSecs) as? Int
                ) ?? Int(AppConfig.default.sshKeepaliveIntervalSecs)
            ),
            defaultLocalPath: defaults.string(forKey: AppSettingsKeys.defaultLocalPath)
                ?? AppConfig.default.defaultLocalPath,
            defaultLocalBookmark: defaults.data(forKey: AppSettingsKeys.defaultLocalBookmark),
            showHiddenFiles: defaults.bool(forKey: AppSettingsKeys.showHiddenFiles),
            mergeOpensshKnownHostsOnConnect: defaults.object(
                forKey: AppSettingsKeys.mergeOpensshKnownHostsOnConnect
            ) as? Bool ?? AppConfig.default.mergeOpensshKnownHostsOnConnect,
            opensshKnownHostsPath: defaults.string(forKey: AppSettingsKeys.opensshKnownHostsPath)
                ?? AppConfig.default.opensshKnownHostsPath,
            opensshKnownHostsBookmark: defaults.data(forKey: AppSettingsKeys.opensshKnownHostsBookmark),
            knownHostsStrictMode: defaults.bool(forKey: AppSettingsKeys.knownHostsStrictMode),
            failConnectOnOpensshMergeError: defaults.bool(
                forKey: AppSettingsKeys.failConnectOnOpensshMergeError
            ),
            directoryWalkMaxFiles: UInt64(
                clamping: max(
                    0,
                    defaults.object(forKey: AppSettingsKeys.directoryWalkMaxFiles) as? Int
                        ?? Int(clamping: AppConfig.default.directoryWalkMaxFiles)
                )
            ),
            directoryWalkMaxDepth: UInt32(
                clamping: max(
                    0,
                    defaults.object(forKey: AppSettingsKeys.directoryWalkMaxDepth) as? Int
                        ?? Int(clamping: AppConfig.default.directoryWalkMaxDepth)
                )
            ),
            directoryWalkMaxTotalBytes: UInt64(
                clamping: max(
                    0,
                    defaults.object(forKey: AppSettingsKeys.directoryWalkMaxTotalBytes) as? Int
                        ?? Int(clamping: AppConfig.default.directoryWalkMaxTotalBytes)
                )
            ),
            transferOverwritePolicy: TransferOverwritePolicy(
                rawValue: defaults.string(forKey: AppSettingsKeys.transferOverwritePolicy)
                    ?? AppConfig.default.transferOverwritePolicy.rawValue
            ) ?? AppConfig.default.transferOverwritePolicy,
            notifyWhenTransfersFinish: defaults.bool(forKey: AppSettingsKeys.notifyWhenTransfersFinish),
            playTransferNotificationSound: defaults.bool(
                forKey: AppSettingsKeys.playTransferNotificationSound
            )
        )
    }

    func saveConfig(_ config: AppConfig) {
        // Saturate UInt64 values at the storage boundary; loadConfig applies field-specific limits.
        defaults.set(Int(clamping: config.connectionTimeoutSecs), forKey: AppSettingsKeys.connectionTimeoutSecs)
        defaults.set(Int(clamping: config.sessionHealthCheckIntervalSecs), forKey: AppSettingsKeys.sessionHealthCheckIntervalSecs)
        defaults.set(Int(config.transferRetryCount), forKey: AppSettingsKeys.transferRetryCount)
        defaults.set(Int(clamping: config.transferChunkSizeBytes), forKey: AppSettingsKeys.transferChunkSizeBytes)
        defaults.set(
            Int(clamping: config.transferDownloadPipelineDepth),
            forKey: AppSettingsKeys.transferDownloadPipelineDepth
        )
        defaults.set(
            Int(clamping: config.transferUploadPipelineDepth),
            forKey: AppSettingsKeys.transferUploadPipelineDepth
        )
        defaults.set(
            Int(clamping: config.transferFileParallelism),
            forKey: AppSettingsKeys.transferFileParallelism
        )
        if let inactivity = config.sshInactivityTimeoutSecs {
            defaults.set(Int(clamping: inactivity), forKey: AppSettingsKeys.sshInactivityTimeoutSecs)
        } else {
            defaults.set(0, forKey: AppSettingsKeys.sshInactivityTimeoutSecs)
        }
        defaults.set(
            Int(clamping: config.sshKeepaliveIntervalSecs),
            forKey: AppSettingsKeys.sshKeepaliveIntervalSecs
        )
        defaults.set(config.defaultLocalPath, forKey: AppSettingsKeys.defaultLocalPath)
        defaults.set(config.defaultLocalBookmark, forKey: AppSettingsKeys.defaultLocalBookmark)
        defaults.set(config.showHiddenFiles, forKey: AppSettingsKeys.showHiddenFiles)
        defaults.set(config.mergeOpensshKnownHostsOnConnect, forKey: AppSettingsKeys.mergeOpensshKnownHostsOnConnect)
        defaults.set(config.opensshKnownHostsPath, forKey: AppSettingsKeys.opensshKnownHostsPath)
        defaults.set(config.opensshKnownHostsBookmark, forKey: AppSettingsKeys.opensshKnownHostsBookmark)
        defaults.set(config.knownHostsStrictMode, forKey: AppSettingsKeys.knownHostsStrictMode)
        defaults.set(config.failConnectOnOpensshMergeError, forKey: AppSettingsKeys.failConnectOnOpensshMergeError)
        defaults.set(Int(clamping: config.directoryWalkMaxFiles), forKey: AppSettingsKeys.directoryWalkMaxFiles)
        defaults.set(Int(config.directoryWalkMaxDepth), forKey: AppSettingsKeys.directoryWalkMaxDepth)
        defaults.set(Int(clamping: config.directoryWalkMaxTotalBytes), forKey: AppSettingsKeys.directoryWalkMaxTotalBytes)
        defaults.set(config.transferOverwritePolicy.rawValue, forKey: AppSettingsKeys.transferOverwritePolicy)
        defaults.set(config.notifyWhenTransfersFinish, forKey: AppSettingsKeys.notifyWhenTransfersFinish)
        defaults.set(config.playTransferNotificationSound, forKey: AppSettingsKeys.playTransferNotificationSound)
        NotificationCenter.default.post(name: .appConfigDidChange, object: config)
    }

    func resolvedOpensshKnownHostsPath(for config: AppConfig) -> String {
        if let bookmark = config.opensshKnownHostsBookmark,
           let url = try? bookmarkService.resolveBookmarkURL(bookmark) {
            return url.standardizedFileURL.path
        }
        return NSString(string: config.opensshKnownHostsPath).expandingTildeInPath
    }

    func loadSkippedUpdateVersion() -> String? {
        defaults.string(forKey: AppSettingsKeys.skippedUpdateVersion)
    }

    func saveSkippedUpdateVersion(_ version: String) {
        defaults.set(version, forKey: AppSettingsKeys.skippedUpdateVersion)
    }

    func loadLastUpdateCheckAt() -> Date? {
        guard let timestamp = defaults.object(forKey: AppSettingsKeys.lastUpdateCheckAt) as? Double,
              timestamp.isFinite else {
            return nil
        }
        return Date(timeIntervalSince1970: timestamp)
    }

    func saveLastUpdateCheckAt(_ date: Date?) {
        if let date {
            defaults.set(date.timeIntervalSince1970, forKey: AppSettingsKeys.lastUpdateCheckAt)
        } else {
            defaults.removeObject(forKey: AppSettingsKeys.lastUpdateCheckAt)
        }
    }

    func loadUpdateCheckBackoffUntil() -> Date? {
        guard let timestamp = defaults.object(forKey: AppSettingsKeys.updateCheckBackoffUntil) as? Double,
              timestamp.isFinite else {
            return nil
        }
        return Date(timeIntervalSince1970: timestamp)
    }

    func saveUpdateCheckBackoffUntil(_ date: Date?) {
        if let date {
            defaults.set(date.timeIntervalSince1970, forKey: AppSettingsKeys.updateCheckBackoffUntil)
        } else {
            defaults.removeObject(forKey: AppSettingsKeys.updateCheckBackoffUntil)
        }
    }

    func buildAppConfigRecord(knownHostsPath: String) -> AppConfigRecord {
        let config = loadConfig()
        return config.toRecord(
            knownHostsPath: knownHostsPath,
            opensshKnownHostsPath: resolvedOpensshKnownHostsPath(for: config)
        )
    }
}
