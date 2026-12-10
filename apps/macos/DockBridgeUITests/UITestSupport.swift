import XCTest

enum UITestID {
    static let connectionEmptyState = "connections.emptyState"
    static let connectionAddButton = "connections.addButton"
    static let connectionForm = "connectionForm.container"
    static let connectionFormHostField = "connectionForm.hostField"
    static let connectionFormUsernameField = "connectionForm.usernameField"
    static let connectionFormCancelButton = "connectionForm.cancelButton"
    static let connectionFormSaveButton = "connectionForm.saveButton"
    static let localPane = "pane.local"
    static let remotePane = "pane.remote"
    static let remoteDisconnectedState = "pane.remote.disconnectedState"
    static let transferQueue = "transferQueue.container"
    static let settingsButton = "toolbar.settingsButton"
    static let settingsCancelButton = "settings.cancelButton"
}

enum UITestSupport {
    static func launch() -> XCUIApplication {
        let app = XCUIApplication()
        app.launchArguments = [
            "-uiTestDataRoot", "YES",
            "-uiTestResetState", "YES",
            "-uiTestDisableUpdateCheck", "YES",
            "-AppleLanguages", "(en)",
        ]
        app.launch()
        return app
    }

    static func element(in app: XCUIApplication, identifier: String) -> XCUIElement {
        app.descendants(matching: .any)[identifier]
    }

    static func terminateAndWait(_ app: XCUIApplication) {
        app.terminate()
        _ = app.wait(for: .notRunning, timeout: 10)
        usleep(2_000_000)
    }

    static func waitForEnabled(_ element: XCUIElement, timeout: TimeInterval = 10) -> Bool {
        let predicate = NSPredicate(format: "enabled == true")
        let expectation = XCTNSPredicateExpectation(predicate: predicate, object: element)
        return XCTWaiter.wait(for: [expectation], timeout: timeout) == .completed
    }
}
