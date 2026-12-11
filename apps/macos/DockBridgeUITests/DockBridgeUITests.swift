import XCTest

final class DockBridgeUITests: XCTestCase {
    private var launchedApp: XCUIApplication?

    override func tearDown() {
        if let app = launchedApp {
            UITestSupport.terminateAndWait(app)
        }
        launchedApp = nil
        super.tearDown()
    }

    private func launchApp() -> XCUIApplication {
        let app = UITestSupport.launch()
        launchedApp = app
        return app
    }

    private func staticText(in app: XCUIApplication, identifier: String) -> XCUIElement {
        UITestSupport.staticText(in: app, identifier: identifier)
    }

    private func button(in app: XCUIApplication, identifier: String) -> XCUIElement {
        UITestSupport.button(in: app, identifier: identifier)
    }

    private func textField(in app: XCUIApplication, identifier: String) -> XCUIElement {
        UITestSupport.textField(in: app, identifier: identifier)
    }

    func testMainWindowLaunchesWithDisconnectedPanes() {
        let app = launchApp()

        XCTAssertTrue(button(in: app, identifier: UITestID.connectionAddButton).waitForExistence(timeout: 15))
        XCTAssertTrue(textField(in: app, identifier: UITestID.localPaneFilterField).exists)
        XCTAssertTrue(textField(in: app, identifier: UITestID.remotePaneFilterField).exists)
        XCTAssertTrue(staticText(in: app, identifier: UITestID.remoteDisconnectedState).exists)
        XCTAssertTrue(button(in: app, identifier: UITestID.transferQueueToggleButton).exists)
    }

    func testNewConnectionSheetOpensAndCancelsWithoutSaving() {
        let app = launchApp()
        let addButton = button(in: app, identifier: UITestID.connectionAddButton)
        XCTAssertTrue(addButton.waitForExistence(timeout: 15))

        addButton.tap()
        let hostField = textField(in: app, identifier: UITestID.connectionFormHostField)
        let usernameField = textField(in: app, identifier: UITestID.connectionFormUsernameField)
        XCTAssertTrue(hostField.waitForExistence(timeout: 10))
        XCTAssertFalse(button(in: app, identifier: UITestID.connectionFormSaveButton).isEnabled)
        hostField.tap()
        hostField.typeText("example.com")
        usernameField.tap()
        usernameField.typeText("demo")

        button(in: app, identifier: UITestID.connectionFormCancelButton).tap()
        XCTAssertTrue(hostField.waitForNonExistence(timeout: 5))
        XCTAssertTrue(button(in: app, identifier: UITestID.connectionAddButton).exists)
    }

    func testConnectionSavePersistsProfileAfterRequiredFields() {
        let app = launchApp()
        let addButton = button(in: app, identifier: UITestID.connectionAddButton)
        XCTAssertTrue(addButton.waitForExistence(timeout: 15))
        addButton.tap()

        let hostField = textField(in: app, identifier: UITestID.connectionFormHostField)
        let usernameField = textField(in: app, identifier: UITestID.connectionFormUsernameField)
        let saveButton = button(in: app, identifier: UITestID.connectionFormSaveButton)
        XCTAssertTrue(hostField.waitForExistence(timeout: 10))
        XCTAssertFalse(saveButton.isEnabled)

        hostField.tap()
        hostField.typeText("example.com")
        usernameField.tap()
        usernameField.typeText("demo")

        XCTAssertTrue(UITestSupport.waitForEnabled(saveButton))
        saveButton.tap()
        XCTAssertTrue(hostField.waitForNonExistence(timeout: 5))
        XCTAssertTrue(addButton.waitForNonExistence(timeout: 5))
    }

    func testSettingsSheetOpensAndCancels() {
        let app = launchApp()
        let settingsButton = button(in: app, identifier: UITestID.settingsButton)
        XCTAssertTrue(settingsButton.waitForExistence(timeout: 15))

        settingsButton.tap()
        let cancelButton = button(in: app, identifier: UITestID.settingsCancelButton)
        XCTAssertTrue(cancelButton.waitForExistence(timeout: 10))

        cancelButton.tap()
        XCTAssertTrue(cancelButton.waitForNonExistence(timeout: 5))
    }
}
