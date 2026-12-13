#if DEBUG
    import Foundation

    private final class UITestUserDefaults: UserDefaults {
        private let lock = NSLock()
        private var storage: [String: Any] = [:]
        private var registeredDefaults: [String: Any] = [:]

        override func object(forKey defaultName: String) -> Any? {
            lock.lock()
            defer { lock.unlock() }
            return storage[defaultName] ?? registeredDefaults[defaultName]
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
            registeredDefaults.merge(registrationDictionary) { _, new in new }
        }
    }


    final class UITestKeychain: ProfileCredentialStoring, ProfileEncryptionKeyStoring, @unchecked Sendable {
        private let lock = NSLock()
        private var secrets: [String: Data] = [:]
        private var revision: UInt64 = 0

        var keyDataRevision: UInt64 {
            lock.lock()
            defer { lock.unlock() }
            return revision
        }

        func savePassword(_ password: String, account: String) {
            save(secret: password, account: account, kind: "password")
        }

        func loadPassword(account: String) -> String? {
            loadSecret(account: account, kind: "password")
        }

        func deletePassword(account: String) {
            deleteSecret(account: account, kind: "password")
        }

        func savePassphrase(_ passphrase: String, account: String) {
            save(secret: passphrase, account: account, kind: "passphrase")
        }

        func loadPassphrase(account: String) -> String? {
            loadSecret(account: account, kind: "passphrase")
        }

        func deletePassphrase(account: String) {
            deleteSecret(account: account, kind: "passphrase")
        }

        func saveKeyData(_ data: Data, account: String) {
            save(data: data, account: account, kind: "encryption-key")
        }

        func loadKeyData(account: String) -> Data? {
            loadData(account: account, kind: "encryption-key")
        }

        func keychainAccount(for profileID: UUID, kind: String) -> String {
            "\(profileID.uuidString).\(kind)"
        }

        private func save(secret: String, account: String, kind: String) {
            guard let data = secret.data(using: .utf8) else { return }
            save(data: data, account: account, kind: kind)
        }

        private func loadSecret(account: String, kind: String) -> String? {
            guard let data = loadData(account: account, kind: kind) else { return nil }
            return String(data: data, encoding: .utf8)
        }

        private func deleteSecret(account: String, kind: String) {
            lock.lock()
            defer { lock.unlock() }
            secrets.removeValue(forKey: storageKey(account: account, kind: kind))
            if kind == "encryption-key" {
                revision += 1
            }
        }

        private func save(data: Data, account: String, kind: String) {
            lock.lock()
            defer { lock.unlock() }
            secrets[storageKey(account: account, kind: kind)] = data
            if kind == "encryption-key" {
                revision += 1
            }
        }

        private func loadData(account: String, kind: String) -> Data? {
            lock.lock()
            defer { lock.unlock() }
            return secrets[storageKey(account: account, kind: kind)]
        }

        private func storageKey(account: String, kind: String) -> String {
            "\(kind):\(account)"
        }
    }

    enum UITestHarness {
        static var isolatedAppSupportDirectory: URL {
            let base = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
                ?? FileManager.default.homeDirectoryForCurrentUser
                    .appendingPathComponent("Library/Application Support", isDirectory: true)
            return base.appendingPathComponent("DockBridgeUITest", isDirectory: true)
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

        static func makeKeychain() -> UITestKeychain {
            UITestKeychain()
        }

        static func resetStateIfNeeded() {
            guard shouldResetState else { return }
            do {
                if FileManager.default.fileExists(atPath: isolatedAppSupportDirectory.path) {
                    try FileManager.default.removeItem(at: isolatedAppSupportDirectory)
                }
            } catch {
                AppLogging.ui.error(
                    "UI test state reset failed: \(error.localizedDescription, privacy: .public)"
                )
            }
        }
    }
#endif
