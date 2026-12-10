#if DEBUG
    import Foundation

    private final class UITestUserDefaults: UserDefaults {
        private let lock = NSLock()
        private var storage: [String: Any] = [:]

        override func object(forKey defaultName: String) -> Any? {
            lock.lock()
            defer { lock.unlock() }
            return storage[defaultName]
        }

        override func set(_ value: Any?, forKey defaultName: String) {
            lock.lock()
            defer { lock.unlock() }
            if let value {
                storage[defaultName] = value
            } else {
                storage.removeValue(forKey: defaultName)
            }
        }

        override func removeObject(forKey defaultName: String) {
            lock.lock()
            defer { lock.unlock() }
            storage.removeValue(forKey: defaultName)
        }

        override func register(defaults registrationDictionary: [String: Any]) {
            lock.lock()
            defer { lock.unlock() }
            for (key, value) in registrationDictionary where storage[key] == nil {
                storage[key] = value
            }
        }
    }

    enum UITestHarness {
        static var isEnabled: Bool {
            usesIsolatedDataRoot || UserDefaults.standard.bool(forKey: "uiTestDisableUpdateCheck")
        }

        static var usesIsolatedDataRoot: Bool {
            UserDefaults.standard.bool(forKey: "uiTestDataRoot")
        }

        static var isUpdateCheckDisabled: Bool {
            UserDefaults.standard.bool(forKey: "uiTestDisableUpdateCheck")
        }

        static var shouldResetState: Bool {
            usesIsolatedDataRoot && UserDefaults.standard.bool(forKey: "uiTestResetState")
        }

        static func makeUserDefaults() -> UserDefaults {
            let defaults = UITestUserDefaults()
            defaults.set(false, forKey: AppSettingsKeys.notifyWhenTransfersFinish)
            defaults.set(false, forKey: AppSettingsKeys.playTransferNotificationSound)
            return defaults
        }

        static func resetStateIfNeeded() {
            guard shouldResetState else { return }
            do {
                if FileManager.default.fileExists(atPath: DockBridgePaths.appSupportDirectory.path) {
                    try FileManager.default.removeItem(at: DockBridgePaths.appSupportDirectory)
                }
            } catch {
                AppLogging.ui.error(
                    "UI test state reset failed: \(error.localizedDescription, privacy: .public)"
                )
            }
        }
    }
#endif
