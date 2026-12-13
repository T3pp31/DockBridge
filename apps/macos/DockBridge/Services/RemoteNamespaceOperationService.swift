import Foundation

enum RemoteNamespaceOperationError: LocalizedError {
    case notConnected
    case destinationCheckUnavailable
    case destinationAlreadyExists

    var errorDescription: String? {
        switch self {
        case .notConnected:
            return String(localized: "Not connected to a remote host.")
        case .destinationCheckUnavailable:
            return String(localized: "Unable to check the remote destination. Try again.")
        case .destinationAlreadyExists:
            return String(localized: "A file already exists at the destination.")
        }
    }
}

/// Remote namespace mutations and destination existence checks. User-initiated
/// moves and renames never silently replace an existing destination.
@MainActor
enum RemoteNamespaceOperationService {
    /// `true` and `false` are conclusive; `nil` means the check could not run.
    static func destinationExists(bridge: any RemoteBridging, path: String) async -> Bool? {
        do {
            return try await bridge.remotePathExists(path: path)
        } catch {
            return await destinationExistsFromParentListing(bridge: bridge, path: path)
        }
    }

    private static func destinationExistsFromParentListing(
        bridge: any RemoteBridging,
        path: String
    ) async -> Bool? {
        // INVARIANT: Stat failure may use the legacy listing only when that listing is conclusive (#1561).
        guard let normalized = try? RemotePath.normalize(path) else { return nil }
        if normalized == "/" { return true }
        guard let parent = try? RemotePath.parent(of: normalized) else { return nil }
        do {
            let items = try await bridge.listDirectory(path: parent)
            let name = (normalized as NSString).lastPathComponent
            return items.contains { $0.name == name && !$0.isParentDirectory }
        } catch {
            return nil
        }
    }

    static func moveItem(
        bridge: any RemoteBridging,
        from source: String,
        toDirectory directory: String
    ) async throws {
        guard FileDropValidation.canMoveRemoteItem(from: source, to: directory) else {
            throw FileDropError.invalidMove
        }
        try requireConnected(bridge)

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
            throw RemoteEntryNameError.invalidCharacters
        }
        guard let parent = try? RemotePath.parent(of: targetPath) else {
            throw RemotePathError.invalidPath(targetPath)
        }
        try requireConnected(bridge)
        let newPath = RemotePath.join(parent, name)
        try await renameNoOverwriteAfterDestinationCheck(bridge: bridge, from: targetPath, to: newPath)
    }

    static func makeDirectory(
        bridge: any RemoteBridging,
        named name: String,
        in directory: String
    ) async throws {
        guard RemotePath.isValidEntryName(name) else {
            throw RemoteEntryNameError.invalidCharacters
        }
        try requireConnected(bridge)
        let path = RemotePath.join(directory, name)
        try await bridge.mkdirRemote(path: path)
    }

    static func deleteItem(bridge: any RemoteBridging, path: String) async throws {
        try requireConnected(bridge)
        try await bridge.deleteRemote(path: path)
    }

    private static func requireConnected(_ bridge: any RemoteBridging) throws {
        guard bridge.isConnected else {
            throw RemoteNamespaceOperationError.notConnected
        }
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
        try await bridge.renameRemoteNoOverwrite(from: source, to: destination)
    }
}
