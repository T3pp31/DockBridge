import Foundation

enum LocalFileOperationError: LocalizedError {
    case invalidName
    case itemAlreadyExists(String)

    var errorDescription: String? {
        switch self {
        case .invalidName:
            return String(localized: "The name cannot be '.'/'..' or contain '/' or null characters.")
        case .itemAlreadyExists(let name):
            return String(
                format: String(localized: "A file or folder named '%@' already exists."),
                name
            )
        }
    }
}

/// Local filesystem mutations used by the local pane. Mutation-adjacent checks
/// run inside the worker where applicable to narrow TOCTOU windows.
enum LocalFileOperationService {
    static func moveItem(from source: URL, toDirectory directory: URL) async throws {
        guard FileDropValidation.canMoveLocalItem(from: source, to: directory) else {
            throw FileDropError.invalidMove
        }

        let destination = directory.appendingPathComponent(source.lastPathComponent)
        try await BlockingWork.run(priority: .userInitiated) {
            guard FileDropValidation.canMoveLocalItem(from: source, to: directory) else {
                throw FileDropError.invalidMove
            }
            try FileManager.default.moveItem(at: source, to: destination)
        }
    }

    static func trashItem(
        at url: URL,
        using trashOperation: @escaping @Sendable (URL) throws -> Void
    ) async throws {
        try await BlockingWork.run(priority: .userInitiated) {
            try trashOperation(url)
        }
    }

    static func renameItem(at source: URL, to name: String, originalName: String) async throws -> URL {
        guard EntryNameValidator.isValidSingleComponent(name) else {
            throw LocalFileOperationError.invalidName
        }
        let destination = source.deletingLastPathComponent().appendingPathComponent(name)
        try await BlockingWork.run(priority: .userInitiated) {
            if name.caseInsensitiveCompare(originalName) != .orderedSame,
               FileManager.default.fileExists(atPath: destination.path) {
                throw LocalFileOperationError.itemAlreadyExists(name)
            }
            try FileManager.default.moveItem(at: source, to: destination)
        }
        return destination
    }

    static func makeDirectory(named name: String, in directory: URL) async throws -> URL {
        guard EntryNameValidator.isValidSingleComponent(name) else {
            throw LocalFileOperationError.invalidName
        }
        let destination = directory.appendingPathComponent(name, isDirectory: true)
        try await BlockingWork.run(priority: .userInitiated) {
            try FileManager.default.createDirectory(
                at: destination,
                withIntermediateDirectories: false
            )
        }
        return destination
    }

    static func userMessage(for error: Error, name: String) -> String {
        if error is LocalFileOperationError {
            return error.localizedDescription
        }
        let cocoaError = error as NSError
        if cocoaError.domain == NSCocoaErrorDomain,
           cocoaError.code == NSFileWriteFileExistsError {
            return LocalFileOperationError.itemAlreadyExists(name).localizedDescription
        }
        return error.localizedDescription
    }
}
