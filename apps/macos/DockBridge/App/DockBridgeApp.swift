import SwiftUI

struct DockBridgeApp: App {
    @StateObject private var bridge = RustBridgeService()
    @StateObject private var connectionList: ConnectionListViewModel
    @StateObject private var transferQueue: TransferQueueViewModel
    @StateObject private var mainViewModel: MainViewModel
    @StateObject private var updateCheck: UpdateCheckViewModel
    @State private var settingsConfig = AppConfig.default
    @State private var showSettings = false

    init() {
        #if DEBUG
            UITestHarness.resetStateIfNeeded()
        #endif
        let bridge = RustBridgeService()
        #if DEBUG
            let connectionList: ConnectionListViewModel
            if UITestHarness.usesIsolatedDataRoot {
                let keychain = UITestHarness.makeKeychain()
                let store = ConnectionStore(
                    settings: .shared,
                    encryptionService: ProfileEncryptionService(keychain: keychain)
                )
                connectionList = ConnectionListViewModel(store: store, keychain: keychain, bridge: bridge)
            } else {
                connectionList = ConnectionListViewModel(bridge: bridge)
            }
        #else
            let connectionList = ConnectionListViewModel(bridge: bridge)
        #endif
        let transferQueue = TransferQueueViewModel(bridge: bridge)
        let main = MainViewModel(bridge: bridge, connectionList: connectionList, transferQueue: transferQueue)
        let updateCheck = UpdateCheckViewModel()
        let config = AppSettingsService.shared.loadConfig()

        _bridge = StateObject(wrappedValue: bridge)
        _connectionList = StateObject(wrappedValue: connectionList)
        _transferQueue = StateObject(wrappedValue: transferQueue)
        _mainViewModel = StateObject(wrappedValue: main)
        _updateCheck = StateObject(wrappedValue: updateCheck)
        _settingsConfig = State(initialValue: config)
        TransferNotificationService.requestAuthorizationIfNeeded(for: config)
    }

    var body: some Scene {
        WindowGroup {
            MainView(
                bridge: bridge,
                connectionList: connectionList,
                transferQueue: transferQueue,
                viewModel: mainViewModel,
                updateCheck: updateCheck,
                showSettings: $showSettings
            )
            .onReceive(NotificationCenter.default.publisher(for: .appConfigDidChange)) { notification in
                guard let config = notification.object as? AppConfig else { return }
                settingsConfig = config
                TransferNotificationService.requestAuthorizationIfNeeded(for: config)
            }
            .onOpenURL { url in
                connectionList.handleSFTPURL(url)
            }
        }
        .defaultSize(
            width: WindowLayout.mainDefaultWidth,
            height: WindowLayout.mainDefaultHeight
        )
        .commands {
            MainViewCommands(
                connectionList: connectionList,
                viewModel: mainViewModel,
                updateCheck: updateCheck,
                showSettings: $showSettings
            )
        }

        Settings {
            SettingsView(
                config: settingsConfig
            ) { config in
                AppSettingsService.shared.saveConfig(config)
                settingsConfig = config
            }
            .onReceive(NotificationCenter.default.publisher(for: .appConfigDidChange)) { notification in
                // Settings can remain open after the last main window closes.
                guard let config = notification.object as? AppConfig else { return }
                settingsConfig = config
            }
        }
    }
}

@main
enum DockBridgeEntryPoint {
    @MainActor
    static func main() {
        if HostedUnitTestHarness.isRunning {
            DockBridgeUnitTestHost.main()
        } else {
            DockBridgeApp.main()
        }
    }
}

private struct DockBridgeUnitTestHost: App {
    var body: some Scene {
        WindowGroup { EmptyView() }
    }
}

enum HostedUnitTestHarness {
    static let isRunning = isEnabled(
        in: ProcessInfo.processInfo.environment,
        arguments: ProcessInfo.processInfo.arguments
    )

    static func isEnabled(in environment: [String: String], arguments: [String] = []) -> Bool {
        #if DEBUG
            // DockBridge's XCUITest launches must exercise the real UI (issue #1663).
            if arguments.contains("-uiTestDataRoot") { return false }
        #endif
        return environment["XCTestConfigurationFilePath"]?.isEmpty == false
            || environment["XCTestSessionIdentifier"]?.isEmpty == false
    }
}
