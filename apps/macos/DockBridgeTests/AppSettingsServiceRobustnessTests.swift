import XCTest
@testable import DockBridge

final class AppSettingsServiceRobustnessTests: XCTestCase {
    private var service: AppSettingsService!
    private var suiteName: String!

    override func setUp() {
        super.setUp()
        suiteName = "RobustnessTests.\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suiteName)!
        defaults.removePersistentDomain(forName: suiteName)
        service = AppSettingsService(defaults: defaults)
    }

    override func tearDown() {
        UserDefaults(suiteName: suiteName)?.removePersistentDomain(forName: suiteName)
        super.tearDown()
    }

    func testEmptyEncodedConfigUsesAllDefaults() throws {
        let config = try JSONDecoder().decode(AppConfig.self, from: Data("{}".utf8))
        XCTAssertEqual(config, .default)
    }

    func testAppRecognizesHostedUnitTestProcess() {
        XCTAssertTrue(HostedUnitTestHarness.isRunning)
        XCTAssertFalse(HostedUnitTestHarness.isEnabled(in: [:]))
        XCTAssertFalse(HostedUnitTestHarness.isEnabled(in: ["XCTestConfigurationFilePath": ""]))
        XCTAssertTrue(HostedUnitTestHarness.isEnabled(in: ["XCTestSessionIdentifier": "session"]))
        #if DEBUG
            XCTAssertFalse(HostedUnitTestHarness.isEnabled(
                in: ["XCTestSessionIdentifier": "session"], arguments: ["-uiTestDataRoot", "YES"]
            ))
        #endif
    }

    func testEachMissingConfigKeyUsesItsDefault() throws {
        let encoded = try JSONEncoder().encode(AppConfig.default)
        let full = try XCTUnwrap(JSONSerialization.jsonObject(with: encoded) as? [String: Any])
        for key in full.keys {
            var partial = full
            partial.removeValue(forKey: key)
            let data = try JSONSerialization.data(withJSONObject: partial)
            XCTAssertEqual(try JSONDecoder().decode(AppConfig.self, from: data), .default, key)
        }
    }

    func testExplicitNullInactivityTimeoutRemainsDisabled() throws {
        let config = try JSONDecoder().decode(
            AppConfig.self,
            from: Data("{\"sshInactivityTimeoutSecs\":null}".utf8)
        )
        XCTAssertNil(config.sshInactivityTimeoutSecs)
        XCTAssertEqual(config.connectionTimeoutSecs, AppConfig.default.connectionTimeoutSecs)
        XCTAssertEqual(try JSONDecoder().decode(AppConfig.self, from: JSONEncoder().encode(config)), config)
    }

    func testEncodedConfigRoundTripPreservesEveryNonDefaultField() throws {
        var config = AppConfig.default
        config.connectionTimeoutSecs = 5
        config.sessionHealthCheckIntervalSecs = 7
        config.transferRetryCount = 1
        config.transferChunkSizeBytes = 65_536
        config.transferDownloadPipelineDepth = 8
        config.transferUploadPipelineDepth = 16
        config.transferFileParallelism = 3
        config.sshInactivityTimeoutSecs = 90
        config.sshKeepaliveIntervalSecs = 15
        config.defaultLocalPath = "/tmp/custom-local-directory"
        config.defaultLocalBookmark = Data([1, 2, 3])
        config.showHiddenFiles = true
        config.mergeOpensshKnownHostsOnConnect = false
        config.opensshKnownHostsPath = "/tmp/custom-known-hosts"
        config.opensshKnownHostsBookmark = Data([4, 5, 6])
        config.knownHostsStrictMode = false
        config.failConnectOnOpensshMergeError = false
        config.directoryWalkMaxFiles = 200
        config.directoryWalkMaxDepth = 4
        config.directoryWalkMaxTotalBytes = 1_024
        config.transferOverwritePolicy = .ask
        config.notifyWhenTransfersFinish = false
        config.playTransferNotificationSound = false

        let encoder = JSONEncoder()
        let decoder = JSONDecoder()
        XCTAssertEqual(try decoder.decode(AppConfig.self, from: encoder.encode(config)), config)

        config.sshInactivityTimeoutSecs = nil
        XCTAssertEqual(try decoder.decode(AppConfig.self, from: encoder.encode(config)), config)
    }

    func testLegacyDeleteConfirmationFlagIsIgnoredWhenDecodingConfig() throws {
        let config = try JSONDecoder().decode(
            AppConfig.self,
            from: Data("{\"confirmBeforeDelete\":false,\"showHiddenFiles\":true}".utf8)
        )
        var expected = AppConfig.default
        expected.showHiddenFiles = true
        XCTAssertEqual(config, expected)

        let encoded = try JSONEncoder().encode(config)
        let fields = try XCTUnwrap(JSONSerialization.jsonObject(with: encoded) as? [String: Any])
        XCTAssertNil(fields["confirmBeforeDelete"])
        XCTAssertEqual(try JSONDecoder().decode(AppConfig.self, from: encoded), expected)
    }

    func testLegacyDeleteConfirmationFlagIsIgnoredWhenLoadingSettings() {
        let expected = service.loadConfig()
        defaults().set(false, forKey: "confirmBeforeDelete")

        let config = service.loadConfig()
        XCTAssertEqual(config, expected)
        service.saveConfig(config)
        XCTAssertEqual(service.loadConfig(), expected)
    }

    func testInvalidConfigFieldTypeStillFailsDecoding() {
        XCTAssertThrowsError(try JSONDecoder().decode(
            AppConfig.self,
            from: Data("{\"connectionTimeoutSecs\":\"invalid\"}".utf8)
        ))
    }

    private func defaults() -> UserDefaults {
        UserDefaults(suiteName: suiteName)!
    }

    func testLoadConfigClampsTimeoutAtLowerNormalBoundaries() {
        let cases: [(stored: Int, expected: UInt64)] = [
            (Int.min, 1),
            (-5, 1),
            (0, 1),
            (1, 1),
            (2, 2),
        ]
        for entry in cases {
            defaults().set(entry.stored, forKey: AppSettingsKeys.connectionTimeoutSecs)
            let config = service.loadConfig()
            XCTAssertEqual(
                config.connectionTimeoutSecs,
                entry.expected,
                "stored=\(entry.stored)"
            )
        }
    }

    func testLoadConfigClampsRetryCountAtLowerNormalAndUpperBoundaries() {
        // Issue #839 F02: assert concrete values across lower, normal, and upper bounds.
        let cases: [(stored: Int, expected: UInt32)] = [
            (-3, 0),
            (0, 0),
            (5, 5),
            (100, 100),
            (101, 100),
            (Int.max, 100),
        ]
        for entry in cases {
            defaults().set(entry.stored, forKey: AppSettingsKeys.transferRetryCount)
            let config = service.loadConfig()
            XCTAssertEqual(
                config.transferRetryCount,
                entry.expected,
                "stored=\(entry.stored)"
            )
        }
    }

    func testLoadConfigClampsOversizedChunkToMaximum() {
        // Given: a chunk size far above the 8 MiB maximum
        defaults().set(Int.max, forKey: AppSettingsKeys.transferChunkSizeBytes)

        // When: loadConfig is called
        let config = service.loadConfig()

        // Then: it clamps to the supported maximum (8 MiB)
        XCTAssertLessThanOrEqual(config.transferChunkSizeBytes, 8_388_608)
    }

    func testLoadConfigClampsTinyChunkToMinimum() {
        // Given: a chunk size below the 4 KiB minimum
        defaults().set(1, forKey: AppSettingsKeys.transferChunkSizeBytes)

        // When: loadConfig is called
        let config = service.loadConfig()

        // Then: it clamps exactly to the supported minimum
        XCTAssertEqual(config.transferChunkSizeBytes, 4_096)
    }

    func testLoadConfigKeepsMinimumChunkSizeAtBoundary() {
        // Given: a chunk size exactly at the 4 KiB minimum
        defaults().set(4_096, forKey: AppSettingsKeys.transferChunkSizeBytes)

        // When: loadConfig is called
        let config = service.loadConfig()

        // Then: it remains unchanged
        XCTAssertEqual(config.transferChunkSizeBytes, 4_096)
    }

    func testLoadConfigClampsUploadPipelineDepthToSupportedRange() {
        // Given: corrupted upload pipeline depths outside the supported range
        defaults().set(0, forKey: AppSettingsKeys.transferUploadPipelineDepth)

        // When: the low value is loaded
        let lowConfig = service.loadConfig()

        // Then: it is clamped to the minimum
        XCTAssertEqual(lowConfig.transferUploadPipelineDepth, 1)

        // When: an oversized value is loaded
        defaults().set(Int.max, forKey: AppSettingsKeys.transferUploadPipelineDepth)
        let highConfig = service.loadConfig()

        // Then: it is clamped to the maximum
        XCTAssertEqual(highConfig.transferUploadPipelineDepth, 256)
    }

    func testLoadConfigClampsFileParallelismToSupportedRange() {
        defaults().set(0, forKey: AppSettingsKeys.transferFileParallelism)
        XCTAssertEqual(service.loadConfig().transferFileParallelism, 1)

        defaults().set(Int.max, forKey: AppSettingsKeys.transferFileParallelism)
        XCTAssertEqual(service.loadConfig().transferFileParallelism, 4)
    }

    func testLoadConfigClampsDownloadPipelineDepthToSupportedRange() {
        // Given: corrupted download pipeline depths outside the supported range
        defaults().set(-1, forKey: AppSettingsKeys.transferDownloadPipelineDepth)

        // When: the low value is loaded
        let lowConfig = service.loadConfig()

        // Then: it is clamped to the minimum
        XCTAssertEqual(lowConfig.transferDownloadPipelineDepth, 1)

        // When: an oversized value is loaded
        defaults().set(Int.max, forKey: AppSettingsKeys.transferDownloadPipelineDepth)
        let highConfig = service.loadConfig()

        // Then: it is clamped to the maximum
        XCTAssertEqual(highConfig.transferDownloadPipelineDepth, 256)
    }

    func testSaveConfigClampsOversizedPipelineDepths() {
        var config = service.loadConfig()
        config.transferDownloadPipelineDepth = UInt64.max
        config.transferUploadPipelineDepth = UInt64.max

        service.saveConfig(config)
        let reloaded = service.loadConfig()

        XCTAssertEqual(reloaded.transferDownloadPipelineDepth, 256)
        XCTAssertEqual(reloaded.transferUploadPipelineDepth, 256)
    }

    func testLoadConfigBoundsPersistedHealthCheckInterval() {
        let key = AppSettingsKeys.sessionHealthCheckIntervalSecs
        let cases: [(Int, UInt64)] = [(.min, 1), (0, 1), (15, 15), (300, 300), (301, 300), (.max, 300)]
        for (stored, expected) in cases {
            defaults().set(stored, forKey: key)
            XCTAssertEqual(service.loadConfig().sessionHealthCheckIntervalSecs, expected, "\(stored)")
        }
    }

    func testSaveConfigClampsUInt64ValuesAtIntStorageBoundary() {
        let keys = [
            AppSettingsKeys.connectionTimeoutSecs,
            AppSettingsKeys.sessionHealthCheckIntervalSecs,
            AppSettingsKeys.transferChunkSizeBytes,
            AppSettingsKeys.sshInactivityTimeoutSecs,
            AppSettingsKeys.sshKeepaliveIntervalSecs,
            AppSettingsKeys.directoryWalkMaxFiles,
            AppSettingsKeys.directoryWalkMaxTotalBytes,
        ]
        let intMax = UInt64(Int.max)
        for value in [intMax, intMax + 1, UInt64.max] {
            var config = AppConfig.default
            config.connectionTimeoutSecs = value
            config.sessionHealthCheckIntervalSecs = value
            config.transferChunkSizeBytes = value
            config.sshInactivityTimeoutSecs = value
            config.sshKeepaliveIntervalSecs = value
            config.directoryWalkMaxFiles = value
            config.directoryWalkMaxTotalBytes = value

            service.saveConfig(config)

            for key in keys {
                XCTAssertEqual(defaults().object(forKey: key) as? Int, Int.max, "\(key): \(value)")
            }

            // Only fields with existing load-time upper limits are reduced further.
            var expected = config
            expected.connectionTimeoutSecs = 86_400
            expected.sessionHealthCheckIntervalSecs = 300
            expected.transferChunkSizeBytes = 8_388_608
            expected.sshInactivityTimeoutSecs = intMax
            expected.sshKeepaliveIntervalSecs = intMax
            expected.directoryWalkMaxFiles = intMax
            expected.directoryWalkMaxTotalBytes = intMax
            XCTAssertEqual(service.loadConfig(), expected, "\(value)")
        }
    }

    func testSaveConfigPreservesRepresentableUInt64Values() {
        for value in [UInt64(0), 42] {
            var config = AppConfig.default
            config.connectionTimeoutSecs = 300
            config.sessionHealthCheckIntervalSecs = 7
            config.transferChunkSizeBytes = 65_536
            config.sshInactivityTimeoutSecs = 90
            config.sshKeepaliveIntervalSecs = value
            config.directoryWalkMaxFiles = value
            config.directoryWalkMaxTotalBytes = value

            service.saveConfig(config)

            XCTAssertEqual(service.loadConfig(), config, "\(value)")
        }
    }

    func testSaveConfigPreservesUploadPipelineDepth() {
        // Given: a non-default upload pipeline depth
        var config = service.loadConfig()
        config.transferUploadPipelineDepth = 32

        // When: the config is saved and loaded again
        service.saveConfig(config)
        let reloaded = service.loadConfig()

        // Then: the configured value is preserved
        XCTAssertEqual(reloaded.transferUploadPipelineDepth, 32)
    }

    func testSaveConfigPreservesDisabledInactivityTimeout() {
        // Given: idle-based expiry is explicitly disabled
        var config = service.loadConfig()
        config.sshInactivityTimeoutSecs = nil

        // When: the config is saved and loaded again
        service.saveConfig(config)
        let reloaded = service.loadConfig()

        // Then: the registered default does not re-enable the timeout
        XCTAssertNil(reloaded.sshInactivityTimeoutSecs)
    }

    func testTransferNotificationsAreEnabledByDefault() {
        let config = service.loadConfig()

        XCTAssertTrue(config.notifyWhenTransfersFinish)
        XCTAssertTrue(config.playTransferNotificationSound)
    }

    func testSaveConfigPreservesTransferNotificationPreferences() {
        var config = service.loadConfig()
        config.notifyWhenTransfersFinish = false
        config.playTransferNotificationSound = false

        service.saveConfig(config)
        let reloaded = service.loadConfig()

        XCTAssertFalse(reloaded.notifyWhenTransfersFinish)
        XCTAssertFalse(reloaded.playTransferNotificationSound)
    }
    #if DEBUG
        func testUITestUserDefaultsRegisteredDefaultsSurviveRemoveObject() {
            let defaults = UITestHarness.makeUserDefaults()
            let key = "UITestHarnessTests.registered.\(UUID().uuidString)"
            defaults.register(defaults: [key: 1])
            defaults.set(2, forKey: key)

            XCTAssertEqual(defaults.object(forKey: key) as? Int, 2)
            defaults.removeObject(forKey: key)
            XCTAssertEqual(defaults.object(forKey: key) as? Int, 1)
        }

        func testUITestUserDefaultsWritesDoNotLeakToStandardDefaults() {
            let defaults = UITestHarness.makeUserDefaults()
            let key = "UITestHarnessTests.isolated.\(UUID().uuidString)"

            defaults.set("isolated", forKey: key)

            XCTAssertEqual(defaults.object(forKey: key) as? String, "isolated")
            XCTAssertNil(UserDefaults.standard.object(forKey: key))
        }

        func testUITestKeychainRoundTripsAndDeletesSecretsInMemory() {
            let keychain = UITestHarness.makeKeychain()
            let account = "UITestHarnessTests.\(UUID().uuidString)"

            keychain.savePassword("secret", account: account)
            XCTAssertEqual(keychain.loadPassword(account: account), "secret")
            keychain.deletePassword(account: account)
            XCTAssertNil(keychain.loadPassword(account: account))

            let keyData = Data([1, 2, 3])
            keychain.saveKeyData(keyData, account: account)
            XCTAssertEqual(keychain.loadKeyData(account: account), keyData)
        }
    #endif

}
