import Foundation
@testable import DockBridge

extension TransferTaskRecord {
    /// Compatibility fixture constructor for tests that do not exercise endpoint matching.
    init(
        id: UInt64,
        sessionId: UInt64,
        direction: TransferDirectionRecord,
        localPath: String,
        remotePath: String,
        status: TransferStatusRecord,
        bytesTransferred: UInt64,
        totalBytes: UInt64
    ) {
        self.init(
            id: id,
            sessionId: sessionId,
            endpoint: TransferEndpointRecord(host: "example.com", port: 22, username: "test"),
            direction: direction,
            localPath: localPath,
            remotePath: remotePath,
            status: status,
            bytesTransferred: bytesTransferred,
            totalBytes: totalBytes
        )
    }
}

/// Test double for `RemoteBridging` that records calls and lets tests script
/// directory listings / transfer tasks without a live SSH server.
@MainActor
final class FakeBridge: RemoteBridging {
    var connectionStatus: ConnectionStatus = .disconnected
    var connectedProfileID: UUID?
    var lastDisconnectReason: String?
    var initialRemoteDirectory: String?
    var connectedUsername: String?
    var activeEndpoint: TransferEndpointRecord?
    var pendingHostKeyChallenge: HostKeyChallenge?
    var isConnected: Bool { connectionStatus.isConnected }

    /// Directory listings keyed by path; missing paths throw `FakeBridgeError.listingNotFound`.
    var directoryListings: [String: [RemoteFileRecord]] = [:]
    /// Explicit per-path existence results. When absent, results are derived
    /// from `directoryListings` so older fixtures remain concise.
    var remotePathAvailability: [String: Bool] = [:]
    /// Paths checked through the single-path existence API.
    private(set) var remotePathChecks: [String] = []
    /// Paths requested through `listDirectory`, used to verify refreshes.
    private(set) var listedDirectories: [String] = []
    /// Transfer tasks returned by `fetchTransferTasks`.
    var transferTasks: [TransferTaskRecord] = []
    var fetchTransferTasksError: Error?
    var onFetchTransferTasks: (() -> Void)?
    private(set) var fetchTransferTasksCallCount = 0
    var clearCompletedTransfersError: Error?
    var clearAllTransfersError: Error?
    private(set) var clearCompletedTransfersCallCount = 0
    private(set) var clearAllTransfersCallCount = 0
    /// Upload destinations recorded during `upload`.
    private(set) var uploaded: [(
        localPath: String,
        remoteDirectory: String,
        overwritePolicy: ResolvedTransferOverwritePolicy
    )] = []
    /// Download destinations recorded during `download`.
    private(set) var downloaded: [(
        remotePath: String,
        localDirectory: String,
        overwritePolicy: ResolvedTransferOverwritePolicy
    )] = []
    /// Delete paths recorded during `deleteRemote`.
    private(set) var deleted: [String] = []
    /// Rename pairs recorded during `renameRemote`.
    private(set) var renamed: [(from: String, to: String)] = []
    /// Rename pairs recorded during `renameRemoteNoOverwrite`.
    private(set) var renamedNoOverwrite: [(from: String, to: String)] = []
    /// Set to make `renameRemoteNoOverwrite` fail as if the destination exists.
    var renameNoOverwriteFails = false
    /// mkdir paths recorded during `mkdirRemote`.
    private(set) var createdDirectories: [String] = []
    /// Set to fake a remote mutation failure for rename and mkdir calls.
    var failTransfers = false
    /// Set to fake a connection failure; `true` makes `connect` throw.
    var failConnect = false
    /// Simulates write-impossible remote state so `upload` throws.
    var uploadFails = false
    /// Simulates read-impossible remote state so `download` throws.
    var downloadFails = false
    /// When set, successful downloads materialize this content at the destination.
    var downloadFileContents: String?
    /// Simulates delete errors.
    var deleteFails = false

    func connect(profile: ConnectionProfile, password: String?, passphrase: String?) async throws {
        connectedProfileID = profile.id
        connectedUsername = profile.username
        activeEndpoint = TransferEndpointRecord(
            host: profile.host.lowercased(),
            port: profile.port,
            username: profile.username
        )
        if failConnect {
            connectionStatus = .disconnected
            connectedProfileID = nil
            connectedUsername = nil
            activeEndpoint = nil
            throw DockBridgeError.Other(message: "simulated connect failure")
        }
        connectionStatus = .connected(endpoint: profile.endpointLabel)
    }

    func disconnect() async throws {
        connectionStatus = .disconnected
        connectedProfileID = nil
        connectedUsername = nil
        activeEndpoint = nil
        lastDisconnectReason = nil
    }

    func getInitialDirectory() async throws -> String {
        initialRemoteDirectory ?? "/"
    }

    func listDirectory(path: String) async throws -> [RemoteFileRecord] {
        listedDirectories.append(path)
        if let items = directoryListings[path] { return items }
        throw DockBridgeError.Other(message: "listing not found: \(path)")
    }

    func remotePathExists(path: String) async throws -> Bool {
        remotePathChecks.append(path)
        if let exists = remotePathAvailability[path] { return exists }
        guard let parent = try? RemotePath.parent(of: path),
              let items = directoryListings[parent]
        else {
            throw DockBridgeError.Other(message: "existence fixture not found: \(path)")
        }
        let name = (path as NSString).lastPathComponent
        return items.contains { $0.name == name && !$0.isParentDirectory }
    }

    func firstExistingHomeDirectoryCandidate(for username: String) async -> String? {
        let candidates = ["/home/\(username)", "/Users/\(username)"]
        for candidate in candidates where directoryListings[candidate] != nil {
            return candidate
        }
        return nil
    }

    func upload(
        localPath: String,
        remoteDirectory: String,
        overwritePolicy: ResolvedTransferOverwritePolicy
    ) async throws {
        uploaded.append((localPath, remoteDirectory, overwritePolicy))
        if failTransfers || uploadFails {
            throw DockBridgeError.Other(message: "simulated upload failure")
        }
    }

    func download(
        remotePath: String,
        localDirectory: String,
        overwritePolicy: ResolvedTransferOverwritePolicy
    ) async throws {
        downloaded.append((remotePath, localDirectory, overwritePolicy))
        if failTransfers || downloadFails {
            throw DockBridgeError.Other(message: "simulated download failure")
        }
        if let downloadFileContents {
            let directory = URL(fileURLWithPath: localDirectory, isDirectory: true)
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
            let fileName = (remotePath as NSString).lastPathComponent
            try downloadFileContents.write(
                to: directory.appendingPathComponent(fileName),
                atomically: true,
                encoding: .utf8
            )
        }
    }

    func deleteRemote(path: String) async throws {
        deleted.append(path)
        if failTransfers || deleteFails {
            throw DockBridgeError.Other(message: "simulated delete failure")
        }
    }

    func renameRemote(from: String, to: String) async throws {
        renamed.append((from, to))
        if failTransfers {
            throw DockBridgeError.Other(message: "simulated rename failure")
        }
    }

    func renameRemoteNoOverwrite(from: String, to: String) async throws {
        renamedNoOverwrite.append((from, to))
        if failTransfers {
            throw DockBridgeError.Other(message: "simulated rename failure")
        }
        if renameNoOverwriteFails {
            throw DockBridgeError.Other(message: "destination exists")
        }
    }

    func mkdirRemote(path: String) async throws {
        createdDirectories.append(path)
        if failTransfers {
            throw DockBridgeError.Other(message: "simulated mkdir failure")
        }
    }

    func fetchTransferTasks() async throws -> [TransferTaskRecord] {
        fetchTransferTasksCallCount += 1
        onFetchTransferTasks?()
        if let fetchTransferTasksError { throw fetchTransferTasksError }
        return transferTasks
    }

    func cancelTransfer(taskId: UInt64) async throws {
        guard let index = transferTasks.firstIndex(where: { $0.id == taskId }) else { return }
        transferTasks[index] = TransferTaskRecord(
            id: transferTasks[index].id,
            sessionId: transferTasks[index].sessionId,
            endpoint: transferTasks[index].endpoint,
            direction: transferTasks[index].direction,
            localPath: transferTasks[index].localPath,
            remotePath: transferTasks[index].remotePath,
            status: .cancelled,
            bytesTransferred: transferTasks[index].bytesTransferred,
            totalBytes: transferTasks[index].totalBytes
        )
    }

    func clearCompletedTransfers() async throws {
        clearCompletedTransfersCallCount += 1
        if let clearCompletedTransfersError { throw clearCompletedTransfersError }
        transferTasks.removeAll { task in
            switch task.status {
            case .completed, .failed, .cancelled: return true
            default: return false
            }
        }
    }

    func clearAllTransfers() async throws {
        clearAllTransfersCallCount += 1
        if let clearAllTransfersError { throw clearAllTransfersError }
        transferTasks = []
    }

    /// Task ids recorded during  (issue #786).
    private(set) var retriedTaskIDs: [UInt64] = []

    func retryTransfer(taskId: UInt64) async throws {
        retriedTaskIDs.append(taskId)
    }
    /// Records the last host key response so tests can assert it reached the
    /// bridge (issue #643).
    private(set) var lastHostKeyAnswer: Bool?


    func respondToHostKeyChallenge(accepted: Bool) {
        lastHostKeyAnswer = accepted
        pendingHostKeyChallenge = nil
    }

    /// Convenience: mark a task in-progress to exercise speed sampling.
    func setTransferTasks(_ tasks: [TransferTaskRecord]) {
        transferTasks = tasks
    }
}
