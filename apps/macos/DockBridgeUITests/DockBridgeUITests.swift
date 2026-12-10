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

    private func element(in app: XCUIApplication, identifier: String) -> XCUIElement {
        UITestSupport.element(in: app, identifier: identifier)
    }

    func testMainWindowLaunchesWithDisconnectedPanes() {
        let app = launchApp()

        XCTAssertTrue(element(in: app, identifier: UITestID.connectionEmptyState).waitForExistence(timeout: 15))
        XCTAssertTrue(element(in: app, identifier: UITestID.localPane).exists)
        XCTAssertTrue(element(in: app, identifier: UITestID.remotePane).exists)
        XCTAssertTrue(element(in: app, identifier: UITestID.remoteDisconnectedState).exists)
        XCTAssertTrue(element(in: app, identifier: UITestID.transferQueue).exists)
    }

    func testNewConnectionSheetOpensAndCancelsWithoutSaving() {
        let app = launchApp()
        let addButton = element(in: app, identifier: UITestID.connectionAddButton)
        XCTAssertTrue(addButton.waitForExistence(timeout: 15))

        addButton.tap()
        let form = element(in: app, identifier: UITestID.connectionForm)
        XCTAssertTrue(form.waitForExistence(timeout: 10))
        XCTAssertFalse(element(in: app, identifier: UITestID.connectionFormSaveButton).isEnabled)

        element(in: app, identifier: UITestID.connectionFormCancelButton).tap()
        XCTAssertTrue(form.waitForNonExistence(timeout: 5))
        XCTAssertTrue(element(in: app, identifier: UITestID.connectionEmptyState).exists)
    }

    func testConnectionSaveBecomesEnabledAfterRequiredFields() {
        let app = launchApp()
        let addButton = element(in: app, identifier: UITestID.connectionAddButton)
        XCTAssertTrue(addButton.waitForExistence(timeout: 15))
        addButton.tap()

        let hostField = element(in: app, identifier: UITestID.connectionFormHostField)
        let usernameField = element(in: app, identifier: UITestID.connectionFormUsernameField)
        let saveButton = element(in: app, identifier: UITestID.connectionFormSaveButton)
        XCTAssertTrue(hostField.waitForExistence(timeout: 10))
        XCTAssertFalse(saveButton.isEnabled)

        hostField.tap()
        hostField.typeText("example.com")
        usernameField.tap()
        usernameField.typeText("demo")

        XCTAssertTrue(UITestSupport.waitForEnabled(saveButton))
        element(in: app, identifier: UITestID.connectionFormCancelButton).tap()
    }

    func testSettingsSheetOpensAndCancels() {
        let app = launchApp()
        let settingsButton = element(in: app, identifier: UITestID.settingsButton)
        XCTAssertTrue(settingsButton.waitForExistence(timeout: 15))

        settingsButton.tap()
        let cancelButton = element(in: app, identifier: UITestID.settingsCancelButton)
        XCTAssertTrue(cancelButton.waitForExistence(timeout: 10))

        cancelButton.tap()
        XCTAssertTrue(cancelButton.waitForNonExistence(timeout: 5))
    }
}
