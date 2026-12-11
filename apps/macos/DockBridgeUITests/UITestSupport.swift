import XCTest

enum UITestID {
    static let connectionAddButton = "connections.addButton"
    static let connectionFormHostField = "connectionForm.hostField"
    static let connectionFormUsernameField = "connectionForm.usernameField"
    static let connectionFormCancelButton = "connectionForm.cancelButton"
    static let connectionFormSaveButton = "connectionForm.saveButton"
    static let localPaneFilterField = "pane.local.filterField"
    static let remotePaneFilterField = "pane.remote.filterField"
    static let remoteDisconnectedState = "pane.remote.disconnectedState"
    static let transferQueueToggleButton = "transferQueue.toggleButton"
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

    static func staticText(in app: XCUIApplication, identifier: String) -> XCUIElement {
        app.staticTexts[identifier].firstMatch
    }

    static func button(in app: XCUIApplication, identifier: String) -> XCUIElement {
        app.buttons[identifier].firstMatch
    }

    static func textField(in app: XCUIApplication, identifier: String) -> XCUIElement {
        app.textFields[identifier].firstMatch
    }

    static func terminateAndWait(
        _ app: XCUIApplication,
        file: StaticString = #filePath,
        line: UInt = #line
    ) {
        app.terminate()
        XCTAssertTrue(
            app.wait(for: .notRunning, timeout: 10),
            "DockBridge did not terminate during UI test teardown",
            file: file,
            line: line
        )
    }

    static func waitForEnabled(_ element: XCUIElement, timeout: TimeInterval = 10) -> Bool {
        let predicate = NSPredicate(format: "enabled == true")
        let expectation = XCTNSPredicateExpectation(predicate: predicate, object: element)
        return XCTWaiter.wait(for: [expectation], timeout: timeout) == .completed
    }
}
