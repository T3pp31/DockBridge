import XCTest
@testable import DockBridge

final class EntryNameValidatorTests: XCTestCase {
    func testRejectsInvalidSingleComponentNames() {
        for name in ["", ".", "..", "a/b", "a\0b"] {
            XCTAssertFalse(EntryNameValidator.isValidSingleComponent(name), String(reflecting: name))
        }
    }

    func testAcceptsValidSingleComponentNames() {
        for name in ["report.txt", ".hidden", "two words", "資料.txt"] {
            XCTAssertTrue(EntryNameValidator.isValidSingleComponent(name), String(reflecting: name))
        }
    }
}
