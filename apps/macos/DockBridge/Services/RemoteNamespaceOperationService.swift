import Foundation

enum RemoteNamespaceOperationError: LocalizedError {
    case notConnected
    case invalidMove
    case invalidEntryName
    case invalidPath(String)
    case destinationCheckUnavailable
    case destinationAlreadyExists
    case operationFailed(Error)

    var errorDescription: String? {
        switch self {
        case .notConnected:
            return String(localized: "Not connected to a remote host.")
        case .invalidMove:
            return FileDropError.invalidMove.localizedDescription
        case .invalidEntryName:
            return RemoteEntryNameError.invalidCharacters.localizedDescription
        case .invalidPath(let path):
            return RemotePathError.invalidPath(path).localizedDescription
        case .destinationCheckUnavailable:
            return String(localized: "Unable to check the remote destination. Try again.")
        case .destinationAlreadyExists:
            return String(localized: "A file already exists at the destination.")
        case .operationFailed(let error):
            return error.dockBridgeUserMessage
        }
    }
}

/// Remote namespace mutations used by the remote pane. User-initiated moves
/// and renames never silently replace an existing destination.
@MainActor
enum RemoteNamespaceOperationService {
    /// `true` and `false` are conclusive; `nil` means the check could not run.
    static func destinationExists(bridge: any RemoteBridging, path: String) async -> Bool? {
        guard let parent = try? RemotePath.parent(of: path) else { return nil }
        let name = (path as NSString).lastPathComponent
        guard let items = try? await bridge.listDirectory(path: parent) else { return nil }
        return items.contains { $0.name == name && !$0.isParentDirectory }
    }

    static func moveItem(
        bridge: any RemoteBridging,
        from source: String,
        toDirectory directory: String
    ) async throws {
        guard bridge.isConnected else {
            throw RemoteNamespaceOperationError.notConnected
        }
        guard FileDropValidation.canMoveRemoteItem(from: source, to: directory) else {
            throw RemoteNamespaceOperationError.invalidMove
        }

        let name = (source as NSString).lastPathComponent
        let destination = RemotePath.join(directory, name)
        try await renameNoOverwriteAfterDestinationCheck(bridge: bridge, from: source, to: destination)
    }

    static func renameItem(
        bridge: any RemoteBridging,
        targetPath: String,
        to name: String
    ) async throws {
        guard RemotePath.isValidEntryName(name) else {
            throw RemoteNamespaceOperationError.invalidEntryName
        }
        guard let parent = try? RemotePath.parent(of: targetPath) else {
            throw RemoteNamespaceOperationError.invalidPath(targetPath)
        }
        let newPath = RemotePath.join(parent, name)
        try await renameNoOverwriteAfterDestinationCheck(bridge: bridge, from: targetPath, to: newPath)
    }

    static func makeDirectory(
        bridge: any RemoteBridging,
        named name: String,
        in directory: String
    ) async throws {
        guard RemotePath.isValidEntryName(name) else {
            throw RemoteNamespaceOperationError.invalidEntryName
        }
        let path = RemotePath.join(directory, name)
        do {
            try await bridge.mkdirRemote(path: path)
        } catch {
            throw RemoteNamespaceOperationError.operationFailed(error)
        }
    }

    static func deleteItem(bridge: any RemoteBridging, path: String) async throws {
        do {
            try await bridge.deleteRemote(path: path)
        } catch {
            throw RemoteNamespaceOperationError.operationFailed(error)
        }
    }

    static func userMessage(for error: Error) -> String {
        if let operationError = error as? RemoteNamespaceOperationError {
            return operationError.localizedDescription
        }
        return error.dockBridgeUserMessage
    }

    /// The pre-check is not atomic with the rename; a no-overwrite rename
    /// rejects a destination created in the meantime instead of silently
    /// replacing it (issues #694 and #1155).
    private static func renameNoOverwriteAfterDestinationCheck(
        bridge: any RemoteBridging,
        from source: String,
        to destination: String
    ) async throws {
        guard let destinationExists = await destinationExists(bridge: bridge, path: destination) else {
            throw RemoteNamespaceOperationError.destinationCheckUnavailable
        }
        if destinationExists {
            throw RemoteNamespaceOperationError.destinationAlreadyExists
        }
        do {
            try await bridge.renameRemoteNoOverwrite(from: source, to: destination)
        } catch {
            throw RemoteNamespaceOperationError.operationFailed(error)
        }
    }
}
