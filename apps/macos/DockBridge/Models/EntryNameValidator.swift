import Foundation

enum EntryNameValidator {
    static func isValidSingleComponent(_ name: String) -> Bool {
        guard !name.isEmpty, name != ".", name != ".." else { return false }
        if name.contains("/") || name.contains("\0") { return false }
        return true
    }
}
