import Combine
import CryptoKit
import Foundation

private enum RemoteEditFileContentHasher {
    static func sha256Hex(at url: URL) -> String? {
        guard let fileHandle = try? FileHandle(forReadingFrom: url) else { return nil }
        defer { try? fileHandle.close() }

        var hasher = SHA256()
        do {
            while let chunk = try fileHandle.read(upToCount: 1024 * 1024), !chunk.isEmpty {
                hasher.update(data: chunk)
            }
        } catch {
            return nil
        }
        return hasher.finalize().map { String(format: "%02x", $0) }.joined()
    }
}

@MainActor
protocol RemoteEditSessionStoreDelegate: AnyObject {
    func downloadForRemoteEdit(remotePath: String, toLocalDirectory directory: URL) async -> Bool
    func remoteEditDidUpload(in remoteDirectory: String) async
}

@MainActor
final class RemoteEditSessionStore: ObservableObject {
    private static let remoteEditPendingMarkerName = ".dockbridge-unsynced"
    private static let remoteEditMetadataFileName = ".dockbridge-session.json"
    private static let remoteEditContentDirectoryName = "content"

    struct RemoteEditFileSnapshot: Codable, Equatable {
        let modifiedAt: Date?
        let size: Int?
        let fileIdentifier: String?
        var statusChangedAt: Date? = nil
        var contentSHA256: String?

        func metadataMatches(
            _ other: RemoteEditFileSnapshot,
            ignoringStatusChange: Bool = false
        ) -> Bool {
            modifiedAt == other.modifiedAt
                && size == other.size
                && fileIdentifier == other.fileIdentifier
                && (ignoringStatusChange || statusChangedAt == other.statusChangedAt)
        }
    }

    struct RemoteEditRecoveryMetadata: Codable {
        let remotePath: String
        let connectionIdentity: String
        let localFileName: String
        let lastUploadedSnapshot: RemoteEditFileSnapshot
    }

    /// A remote file opened for external editing; the temp copy is watched and
    /// re-uploaded on save.
    struct RemoteEditSession: Identifiable {
        enum State: Equatable {
            case watching
            case uploading
            case uploadFailed(String)
            case fileMissing
            case waitingForConnection

            var title: String {
                switch self {
                case .watching: String(localized: "Watching")
                case .uploading: String(localized: "Uploading")
                case .uploadFailed: String(localized: "Upload failed")
                case .fileMissing: String(localized: "Waiting for file")
                case .waitingForConnection: String(localized: "Waiting for connection")
                }
            }

            var systemImage: String {
                switch self {
                case .watching: "eye"
                case .uploading: "arrow.triangle.2.circlepath"
                case .uploadFailed: "exclamationmark.triangle"
                case .fileMissing: "doc.questionmark"
                case .waitingForConnection: "network.slash"
                }
            }

            var canRetry: Bool {
                if case .uploadFailed = self { return true }
                return false
            }
        }

        let id = UUID()
        let remotePath: String
        let remoteDirectory: String
        let localURL: URL
        let connectionIdentity: String
        var lastUploadedSnapshot: RemoteEditFileSnapshot
        var state: State = .watching
    }
    @Published private(set) var remoteEditSessions: [RemoteEditSession] = []
    @Published private(set) var errorMessage: String?
    /// Tracks downloads in flight keyed by connection+path so a double open
    /// cannot spawn duplicate sessions (issue #780).
    private var remoteEditOpenInFlight = Set<String>()
    private var editMonitorTask: Task<Void, Never>?
    private let remoteEditTempRoot: URL
    private let openFileOperation: (URL) -> Bool
    private let bridge: any RemoteBridging
    private let clock: any AppClock
    /// Resolves the current writable temp root. `interactive` controls whether
    /// user-mediated access may be requested; cleanup must never request it.
    var remoteEditTempRootResolver: ((Bool) -> URL?)?
    weak var delegate: (any RemoteEditSessionStoreDelegate)?

    init(
        bridge: any RemoteBridging,
        remoteEditTempRoot: URL,
        openFileOperation: @escaping (URL) -> Bool,
        clock: any AppClock = SystemAppClock()
    ) {
        self.bridge = bridge
        self.remoteEditTempRoot = remoteEditTempRoot
        self.openFileOperation = openFileOperation
        self.clock = clock
    }


    /// Downloads a remote file into a dedicated temp directory, then watches
    /// the local copy and uploads saves back to the same connection.
    func openRemoteFile(_ item: RemoteFileRecord) async {
        guard !item.isDirectory else { return }

        guard let connectionIdentity = currentRemoteEditConnectionIdentity else {
            errorMessage = String(localized: "Not connected to a remote host.")
            return
        }

        if let existing = remoteEditSessions.first(where: {
            $0.connectionIdentity == connectionIdentity
                && $0.remotePath == item.path
                && FileManager.default.fileExists(atPath: $0.localURL.path)
        }) {
            _ = openFileOperation(existing.localURL)
            startRemoteEditMonitoring()
            return
        }

        let inFlightKey = connectionIdentity + "\u{0}" + item.path
        guard !remoteEditOpenInFlight.contains(inFlightKey) else {
            // A download for this path is already running; reuse its result
            // when the session is tracked instead of creating a duplicate.
            return
        }
        remoteEditOpenInFlight.insert(inFlightKey)
        defer { remoteEditOpenInFlight.remove(inFlightKey) }

        guard let delegate else { return }

        let resolvedTempRoot: URL
        if let remoteEditTempRootResolver {
            guard let resolvedRoot = remoteEditTempRootResolver(true) else { return }
            resolvedTempRoot = resolvedRoot
        } else {
            resolvedTempRoot = remoteEditTempRoot
        }
        guard let tempRoot = validatedRemoteEditTempRoot(resolvedTempRoot) else { return }
        let sessionDirectory = tempRoot
            .appendingPathComponent(UUID().uuidString, isDirectory: true)

        do {
            try FileManager.default.createDirectory(
                at: sessionDirectory,
                withIntermediateDirectories: true,
                attributes: [.posixPermissions: 0o700]
            )
        } catch {
            errorMessage = error.dockBridgeUserMessage
            return
        }

        // Keep downloaded content in a dedicated `content` subdirectory so
        // files named like the internal metadata (e.g. `.dockbridge-session.json`,
        // `.dockbridge-unsynced`) can never collide with it (issue #567).
        let contentDirectory = sessionDirectory.appendingPathComponent(Self.remoteEditContentDirectoryName, isDirectory: true)
        do {
            try FileManager.default.createDirectory(
                at: contentDirectory,
                withIntermediateDirectories: true
            )
        } catch {
            errorMessage = error.dockBridgeUserMessage
            return
        }

        let didDownload = await delegate.downloadForRemoteEdit(
            remotePath: item.path,
            toLocalDirectory: contentDirectory
        )
        guard didDownload else {
            try? FileManager.default.removeItem(at: sessionDirectory)
            return
        }

        let localFile = contentDirectory.appendingPathComponent(item.name, isDirectory: false)
        guard FileManager.default.fileExists(atPath: localFile.path) else {
            let format = String(localized: "Downloaded file was not found at %@.")
            errorMessage = String(format: format, localFile.path)
            try? FileManager.default.removeItem(at: sessionDirectory)
            return
        }

        guard await trackRemoteEditFile(
            localURL: localFile,
            remotePath: item.path,
            connectionIdentity: connectionIdentity
        ) != nil else {
            try? FileManager.default.removeItem(at: sessionDirectory)
            return
        }

        guard openFileOperation(localFile) else {
            if let session = remoteEditSessions.first(where: { $0.localURL == localFile }) {
                stopRemoteEditSession(session)
            }
            errorMessage = String(
                format: String(localized: "Could not open %@ in its default application."),
                localFile.lastPathComponent
            )
            return
        }
        startRemoteEditMonitoring()
    }

    @discardableResult
    func trackRemoteEditFile(
        localURL: URL,
        remotePath: String,
        connectionIdentity: String? = nil
    ) async -> RemoteEditSession? {
        guard let identity = connectionIdentity ?? currentRemoteEditConnectionIdentity else {
            errorMessage = String(localized: "Not connected to a remote host.")
            return nil
        }
        guard let snapshot = await remoteEditFileSnapshotIncludingContentHash(at: localURL) else {
            errorMessage = String(
                format: String(localized: "Could not inspect the downloaded file at %@."),
                localURL.path
            )
            return nil
        }
        guard let remoteDirectory = try? RemotePath.parent(of: remotePath) else {
            errorMessage = String(
                format: String(localized: "Invalid remote path: %@"),
                remotePath
            )
            return nil
        }

        let session = RemoteEditSession(
            remotePath: remotePath,
            remoteDirectory: remoteDirectory,
            localURL: localURL,
            connectionIdentity: identity,
            lastUploadedSnapshot: snapshot
        )
        do {
            try writeRecoveryMetadata(for: session)
        } catch {
            errorMessage = String(
                format: String(localized: "Could not create recovery metadata for %@: %@"),
                localURL.path,
                error.dockBridgeUserMessage
            )
            return nil
        }
        remoteEditSessions.append(session)
        return session
    }

    /// Starts one serial polling task. A session marked as uploading is never
    /// started again until its current upload has completed.
    func startRemoteEditMonitoring() {
        guard editMonitorTask == nil,
              !remoteEditSessions.isEmpty,
              bridge.isConnected else { return }
        editMonitorTask = Task { [weak self, clock] in
            while !Task.isCancelled {
                do {
                    try await clock.sleep(for: .seconds(1))
                } catch {
                    break
                }
                guard let self else { break }
                await self.checkRemoteEditSessions()
            }
        }
    }

    func stopRemoteEditMonitoring() {
        editMonitorTask?.cancel()
        editMonitorTask = nil
    }

    func stopRemoteEditSession(_ session: RemoteEditSession) {
        let directory = sessionDirectoryURL(for: session)
        let currentSnapshot = remoteEditFileSnapshot(at: session.localURL)
        let isDirty = currentSnapshot?.metadataMatches(session.lastUploadedSnapshot) != true
            || FileManager.default.fileExists(atPath: pendingMarkerURL(for: session).path)

        if isDirty {
            try? writePendingMarker(for: session)
        }
        remoteEditSessions.removeAll { $0.id == session.id }
        if isDirty {
            errorMessage = String(
                format: String(localized: "Stopped watching %@. The unsynced local copy was preserved at %@."),
                session.localURL.lastPathComponent,
                session.localURL.path
            )
        } else {
            try? FileManager.default.removeItem(at: directory)
        }
        if remoteEditSessions.isEmpty {
            stopRemoteEditMonitoring()
        }
    }

    func stopAllRemoteEditSessions() {
        for session in remoteEditSessions {
            stopRemoteEditSession(session)
        }
    }

    func retryRemoteEditSession(id: UUID) async {
        guard let session = remoteEditSessions.first(where: { $0.id == id }),
              session.state.canRetry else { return }
        guard let snapshot = await remoteEditFileSnapshotIncludingContentHash(at: session.localURL) else {
            updateRemoteEditSession(id: id) { $0.state = .fileMissing }
            errorMessage = String(
                format: String(localized: "The edited local file is temporarily unavailable at %@."),
                session.localURL.path
            )
            return
        }
        errorMessage = nil
        await uploadRemoteEditSession(id: id, snapshot: snapshot)
    }

    func checkRemoteEditSessions() async {
        for id in remoteEditSessions.map(\.id) {
            guard let session = remoteEditSessions.first(where: { $0.id == id }) else { continue }
            guard session.state != .uploading else { continue }

            guard bridge.isConnected,
                  session.connectionIdentity == currentRemoteEditConnectionIdentity else {
                updateRemoteEditSession(id: id) { $0.state = .waitingForConnection }
                continue
            }

            // Atomic-save editors may briefly remove or rename the file.
            // Keep both the session and its directory so the next poll can
            // observe the replacement instead of deleting user data.
            if session.state.canRetry {
                // A failed upload requires an explicit user retry. This avoids
                // an unbounded request loop while keeping the edited file.
                continue
            }

            let comparison = await compareRemoteEditSnapshot(
                at: session.localURL,
                with: session.lastUploadedSnapshot
            )
            guard let snapshot = comparison.snapshot else {
                updateRemoteEditSession(id: id) { $0.state = .fileMissing }
                continue
            }
            guard let currentSession = remoteEditSessions.first(where: { $0.id == id }) else { continue }
            guard !comparison.matches else {
                let metadataOnlyChange = !snapshot.metadataMatches(currentSession.lastUploadedSnapshot)
                updateRemoteEditSession(id: id) { current in
                    if metadataOnlyChange {
                        current.lastUploadedSnapshot = snapshot
                    }
                    current.state = .watching
                }
                if metadataOnlyChange,
                   let updatedSession = remoteEditSessions.first(where: { $0.id == id }) {
                    try? writeRecoveryMetadata(for: updatedSession)
                }
                continue
            }

            await uploadRemoteEditSession(id: id, snapshot: snapshot)
        }
    }

    /// Removes clean leftovers from previous runs. Any directory carrying an
    /// unsynced marker is deliberately retained for manual recovery.
    func cleanupRemoteOpenTemp() {
        let primaryTempRoot = remoteEditTempRootResolver?(false) ?? remoteEditTempRoot
        var tempRoots = [primaryTempRoot]
        if primaryTempRoot.standardizedFileURL.path != remoteEditTempRoot.standardizedFileURL.path {
            tempRoots.append(remoteEditTempRoot)
        }

        var preservedCount = 0
        var preservedRootPaths: [String] = []
        for tempRoot in tempRoots {
            let count = cleanupRemoteOpenTemp(in: tempRoot)
            if count > 0 {
                preservedCount += count
                preservedRootPaths.append(tempRoot.path)
            }
        }

        if preservedCount > 0, errorMessage == nil {
            errorMessage = String(
                format: String(localized: "Preserved %lld unsynced external edit(s) in %@."),
                Int64(preservedCount),
                preservedRootPaths.joined(separator: ", ")
            )
        }
    }

    /// Rejects a temp root that would make downloads or cleanup operate
    /// through a user-writable symbolic link or non-directory placeholder.
    private func validatedRemoteEditTempRoot(_ tempRoot: URL) -> URL? {
        if Self.isSymbolicLink(at: tempRoot) {
            errorMessage = String(
                localized: "The external edit temporary folder is a symbolic link. Remove it and try again."
            )
            return nil
        }
        var isDirectory = ObjCBool(false)
        if FileManager.default.fileExists(atPath: tempRoot.path, isDirectory: &isDirectory),
           !isDirectory.boolValue {
            errorMessage = String(
                localized: "The external edit temporary folder path is not a directory. Remove it and try again."
            )
            return nil
        }
        return tempRoot
    }

    private static func isSymbolicLink(at url: URL) -> Bool {
        (try? FileManager.default.destinationOfSymbolicLink(atPath: url.path)) != nil
    }

    private func cleanupRemoteOpenTemp(in tempRoot: URL) -> Int {
        guard validatedRemoteEditTempRoot(tempRoot) != nil else { return 0 }
        // A session file lives in `<session>/content/<file>`; the session
        // directory is two levels up. Legacy sessions (pre-content) placed
        // the file directly in `<session>/<file>`, so derive both candidates
        // and let the per-directory checks decide which one is real.
        let trackedURLs = Set(remoteEditSessions.flatMap { session -> [URL] in
            let directory = session.localURL.deletingLastPathComponent()
            return [directory.deletingLastPathComponent(), directory]
        })
        guard let directories = try? FileManager.default.contentsOfDirectory(
            at: tempRoot,
            includingPropertiesForKeys: [.isDirectoryKey],
            options: [.skipsSubdirectoryDescendants]
        ) else { return 0 }

        var preserved: [URL] = []
        for dir in directories {
            if trackedURLs.contains(dir) { continue }
            let marker = dir.appendingPathComponent(Self.remoteEditPendingMarkerName, isDirectory: false)
            if FileManager.default.fileExists(atPath: marker.path) {
                preserved.append(dir)
                continue
            }

            let metadataURL = dir.appendingPathComponent(Self.remoteEditMetadataFileName)
            guard let data = try? Data(contentsOf: metadataURL),
                  let metadata = try? JSONDecoder().decode(RemoteEditRecoveryMetadata.self, from: data) else {
                // Never delete an unknown directory from the shared temp root.
                preserved.append(dir)
                continue
            }
            let contentDirectory = dir.appendingPathComponent(
                Self.remoteEditContentDirectoryName,
                isDirectory: true
            )
            let contentFile = contentDirectory
                .appendingPathComponent(metadata.localFileName, isDirectory: false)
            let legacyFile = dir.appendingPathComponent(metadata.localFileName, isDirectory: false)
            // New layouts keep content under `content/`; legacy sessions stored
            // it directly in the session directory. Pick whichever exists so
            // upgrades do not delete user data.
            let localFile: URL
            if FileManager.default.fileExists(atPath: contentFile.path) {
                localFile = contentFile
            } else if FileManager.default.fileExists(atPath: legacyFile.path) {
                localFile = legacyFile
            } else {
                // Neither layout has the expected file (user removed it, or
                // the download never completed). Never delete the directory:
                // the user may still need the metadata for recovery.
                preserved.append(dir)
                continue
            }
            guard let currentSnapshot = remoteEditFileSnapshot(at: localFile) else {
                preserved.append(dir)
                continue
            }
            let isLegacySnapshot = metadata.lastUploadedSnapshot.statusChangedAt == nil
            let metadataMatches: Bool
            if isLegacySnapshot {
                // INVARIANT: Legacy snapshots lack hashes; missing ctime is ignored only before metadata write.
                let metadataAttributes = try? FileManager.default.attributesOfItem(atPath: metadataURL.path)
                let metadataModifiedAt = metadataAttributes?[.modificationDate] as? Date
                let unmodifiedSinceMetadataWrite: Bool
                if let statusChangedAt = currentSnapshot.statusChangedAt,
                   let metadataModifiedAt {
                    unmodifiedSinceMetadataWrite = statusChangedAt <= metadataModifiedAt
                } else {
                    unmodifiedSinceMetadataWrite = false
                }
                metadataMatches = currentSnapshot.metadataMatches(
                    metadata.lastUploadedSnapshot,
                    ignoringStatusChange: true
                ) && unmodifiedSinceMetadataWrite
            } else {
                metadataMatches = currentSnapshot.metadataMatches(metadata.lastUploadedSnapshot)
            }
            guard metadataMatches else {
                preserved.append(dir)
                continue
            }

            try? FileManager.default.removeItem(at: dir)
        }

        return preserved.count
    }

    private var currentRemoteEditConnectionIdentity: String? {
        guard bridge.isConnected else { return nil }
        // Use the actual connected endpoint (host/port/username), not the
        // profile UUID: editing the profile to point at another server must
        // NOT re-target pending external edits to the new host (issue #569).
        guard let endpoint = bridge.connectionStatus.endpointLabel else { return nil }
        return "endpoint:" + Self.normalizedEndpointIdentity(endpoint)
    }

    /// Lowercases and strips whitespace so the same host/port/username
    /// always maps to the same identity regardless of casing (issue #569).
    /// IPv6 literals are canonicalized through inet_pton/inet_ntop so
    /// equivalent forms (e.g. `::1` and `0:0:0:0:0:0:0:1`) collide.
    static func normalizedEndpointIdentity(_ endpoint: String) -> String {
        let trimmed = endpoint.lowercased().components(separatedBy: .whitespaces).joined()
        return canonicalizeIPv6EndpointIfNeeded(trimmed)
    }

    private static func canonicalizeIPv6EndpointIfNeeded(_ endpoint: String) -> String {
        // Split `user@[host]:port` / `host:port` into components; only IPv6
        // addresses contain multiple colons, so look for a bracketed literal.
        guard let open = endpoint.firstIndex(of: "["),
              let close = endpoint[open...].firstIndex(of: "]") else {
            return endpoint
        }
        let literal = String(endpoint[open...].dropFirst()[..<close])
        guard let canonical = canonicalizeIPv6Literal(literal) else { return endpoint }
        let prefix = String(endpoint[..<open])
        let suffix = String(endpoint[endpoint.index(after: close)...])
        return prefix + "[" + canonical + "]" + suffix
    }

    private static func canonicalizeIPv6Literal(_ literal: String) -> String? {
        var storage = [UInt8](repeating: 0, count: 16)
        let ok = literal.withCString { cString in
            inet_pton(AF_INET6, cString, &storage)
        }
        guard ok == 1 else { return nil }
        var buffer = [CChar](repeating: 0, count: Int(INET6_ADDRSTRLEN))
        guard inet_ntop(AF_INET6, &storage, &buffer, socklen_t(buffer.count)) != nil else {
            return nil
        }
        return String(cString: buffer)
    }

    private func compareRemoteEditSnapshot(
        at url: URL,
        with reference: RemoteEditFileSnapshot
    ) async -> (matches: Bool, snapshot: RemoteEditFileSnapshot?) {
        guard var snapshot = remoteEditFileSnapshot(at: url) else { return (false, nil) }
        guard !snapshot.metadataMatches(reference) else { return (true, snapshot) }

        snapshot.contentSHA256 = await remoteEditFileSHA256(at: url)
        let matches = snapshot.contentSHA256 != nil
            && snapshot.contentSHA256 == reference.contentSHA256
        return (matches, snapshot)
    }

    private func remoteEditFileSnapshotIncludingContentHash(at url: URL) async -> RemoteEditFileSnapshot? {
        guard var snapshot = remoteEditFileSnapshot(at: url) else { return nil }
        snapshot.contentSHA256 = await remoteEditFileSHA256(at: url)
        return snapshot
    }

    private func remoteEditFileSnapshot(at url: URL) -> RemoteEditFileSnapshot? {
        guard FileManager.default.fileExists(atPath: url.path) else { return nil }
        // URL resource values may be cached on a reused URL. FileManager
        // attributes are fetched afresh, which is essential for polling.
        guard let attributes = try? FileManager.default.attributesOfItem(atPath: url.path) else {
            return nil
        }
        let snapshot = RemoteEditFileSnapshot(
            modifiedAt: attributes[.modificationDate] as? Date,
            size: (attributes[.size] as? NSNumber)?.intValue,
            fileIdentifier: (attributes[.systemFileNumber] as? NSNumber)?.stringValue,
            statusChangedAt: remoteEditStatusChangeDate(at: url),
            contentSHA256: nil
        )
        return snapshot
    }

    private func remoteEditStatusChangeDate(at url: URL) -> Date? {
        var information = stat()
        let loaded = url.withUnsafeFileSystemRepresentation { path in
            guard let path else { return false }
            return stat(path, &information) == 0
        }
        guard loaded else { return nil }
        return Date(
            timeIntervalSince1970: TimeInterval(information.st_ctimespec.tv_sec)
                + TimeInterval(information.st_ctimespec.tv_nsec) / 1_000_000_000
        )
    }

    private func remoteEditFileSHA256(at url: URL) async -> String? {
        await BlockingWork.run(priority: .utility) {
            RemoteEditFileContentHasher.sha256Hex(at: url)
        }
    }

    /// Returns the session directory containing the file (two levels up for
    /// `content/<file>`, one level up for legacy `<file>` layout).
    ///
    /// The check keys off the immediate parent directory name; because the
    /// local file is always written into the `content` subdirectory, a remote
    /// file literally named `content` resolves to `<session>/content/content`
    /// whose parent is still the `content` directory, so this stays correct.
    private func sessionDirectoryURL(for session: RemoteEditSession) -> URL {
        let directory = session.localURL.deletingLastPathComponent()
        if directory.lastPathComponent == Self.remoteEditContentDirectoryName {
            return directory.deletingLastPathComponent()
        }
        return directory
    }

    private func pendingMarkerURL(for session: RemoteEditSession) -> URL {
        sessionDirectoryURL(for: session)
            .appendingPathComponent(Self.remoteEditPendingMarkerName, isDirectory: false)
    }

    private func writePendingMarker(for session: RemoteEditSession) throws {
        let payload = "\(session.connectionIdentity)\n\(session.remotePath)\n"
        try payload.write(to: pendingMarkerURL(for: session), atomically: true, encoding: .utf8)
    }

    private func recoveryMetadataURL(for session: RemoteEditSession) -> URL {
        sessionDirectoryURL(for: session)
            .appendingPathComponent(Self.remoteEditMetadataFileName, isDirectory: false)
    }

    private func writeRecoveryMetadata(for session: RemoteEditSession) throws {
        let metadata = RemoteEditRecoveryMetadata(
            remotePath: session.remotePath,
            connectionIdentity: session.connectionIdentity,
            localFileName: session.localURL.lastPathComponent,
            lastUploadedSnapshot: session.lastUploadedSnapshot
        )
        let data = try JSONEncoder().encode(metadata)
        try data.write(to: recoveryMetadataURL(for: session), options: .atomic)
    }

    private func updateRemoteEditSession(
        id: UUID,
        update: (inout RemoteEditSession) -> Void
    ) {
        guard let index = remoteEditSessions.firstIndex(where: { $0.id == id }) else { return }
        update(&remoteEditSessions[index])
    }

    private func uploadRemoteEditSession(
        id: UUID,
        snapshot: RemoteEditFileSnapshot
    ) async {
        guard let session = remoteEditSessions.first(where: { $0.id == id }) else { return }
        guard bridge.isConnected,
              session.connectionIdentity == currentRemoteEditConnectionIdentity else {
            updateRemoteEditSession(id: id) { $0.state = .waitingForConnection }
            return
        }

        do {
            try writePendingMarker(for: session)
        } catch {
            let message = error.dockBridgeUserMessage
            updateRemoteEditSession(id: id) { $0.state = .uploadFailed(message) }
            errorMessage = String(
                format: String(localized: "Could not protect the edited local copy before upload: %@"),
                message
            )
            return
        }

        updateRemoteEditSession(id: id) { $0.state = .uploading }

        do {
            try await bridge.upload(
                localPath: session.localURL.path,
                remoteDirectory: session.remoteDirectory,
                overwritePolicy: .replace
            )
            await delegate?.remoteEditDidUpload(in: session.remoteDirectory)

            let currentComparison = await compareRemoteEditSnapshot(
                at: session.localURL,
                with: snapshot
            )
            if currentComparison.matches {
                var uploadedSession = session
                uploadedSession.lastUploadedSnapshot = snapshot
                do {
                    try writeRecoveryMetadata(for: uploadedSession)
                } catch {
                    let message = error.dockBridgeUserMessage
                    updateRemoteEditSession(id: id) { $0.state = .uploadFailed(message) }
                    errorMessage = String(
                        format: String(localized: "The edit was uploaded, but its recovery metadata could not be saved. The local copy remains at %@. %@"),
                        session.localURL.path,
                        message
                    )
                    return
                }
            }

            updateRemoteEditSession(id: id) { current in
                if currentComparison.matches {
                    current.lastUploadedSnapshot = snapshot
                }
                current.state = currentComparison.snapshot == nil ? .fileMissing : .watching
            }
            if currentComparison.matches {
                try? FileManager.default.removeItem(at: pendingMarkerURL(for: session))
            }
        } catch {
            let message = error.dockBridgeUserMessage
            updateRemoteEditSession(id: id) { $0.state = .uploadFailed(message) }
            errorMessage = String(
                format: String(localized: "Failed to upload edited file to %@. The local copy was preserved at %@. %@"),
                session.remotePath,
                session.localURL.path,
                message
            )
        }
    }

}
