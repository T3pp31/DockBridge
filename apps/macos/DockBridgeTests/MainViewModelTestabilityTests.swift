import AppKit
import Combine
import Quartz
import XCTest
@testable import DockBridge

@MainActor
final class MainViewModelTestabilityTests: XCTestCase {
    private var baseDirectory: URL!
    private var keychain: KeychainService!
    private var store: ConnectionStore!
    private var settings: AppSettingsService!
    private var userDefaults: UserDefaults!
    private var bridge: FakeBridge!
    private var realBridge: RustBridgeService!
    private var connectionList: ConnectionListViewModel!
    private var transferQueue: TransferQueueViewModel!
    private var viewModel: MainViewModel!
    private var bookmarkService: SecurityScopedBookmarkService!
    private var pathBookmarkStore: PathBookmarkStore!
    private var remoteEditTempRoot: URL!

    override func setUp() {
        super.setUp()
        baseDirectory = FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString, isDirectory: true)
        try? FileManager.default.createDirectory(at: baseDirectory, withIntermediateDirectories: true)
        keychain = KeychainService(serviceName: "com.dockbridge.tests.\(UUID().uuidString)")
        let encryptionService = ProfileEncryptionService(keychain: keychain)
        let signingKeyStore = ProfileTrustSigningKeyStore(
            serviceName: "com.dockbridge.tests.\(UUID().uuidString)",
            operations: InMemoryProfileTrustKeychain().operations
        )
        let trustStore = ProfileTrustStore(
            baseDirectory: baseDirectory,
            signingKeyStore: signingKeyStore
        )
        store = ConnectionStore(
            baseDirectory: baseDirectory,
            trustStore: trustStore,
            encryptionService: encryptionService
        )
        userDefaults = makeIsolatedDefaults()
        settings = AppSettingsService(defaults: userDefaults)
        bridge = FakeBridge()
        realBridge = RustBridgeService()
        connectionList = ConnectionListViewModel(
            store: store,
            keychain: keychain,
            bookmarkService: .shared,
            bridge: realBridge
        )
        transferQueue = TransferQueueViewModel(bridge: bridge)
        bookmarkService = SecurityScopedBookmarkService.shared
        pathBookmarkStore = PathBookmarkStore(defaults: userDefaults)
        remoteEditTempRoot = baseDirectory.appendingPathComponent("remote-edits", isDirectory: true)
        viewModel = MainViewModel(
            settings: settings,
            bookmarkService: bookmarkService,
            pathBookmarkStore: pathBookmarkStore,
            bridge: bridge,
            connectionList: connectionList,
            transferQueue: transferQueue,
            remoteEditTempRoot: remoteEditTempRoot,
            openFileOperation: { _ in true }
        )
    }

    override func tearDown() {
        if let baseDirectory {
            try? FileManager.default.removeItem(at: baseDirectory)
        }
        try? keychain.deleteKeyData(account: ProfileEncryptionService.masterKeyAccount)
        baseDirectory = nil
        keychain = nil
        store = nil
        settings = nil
        userDefaults = nil
        bridge = nil
        realBridge = nil
        connectionList = nil
        transferQueue = nil
        viewModel = nil
        bookmarkService = nil
        pathBookmarkStore = nil
        remoteEditTempRoot = nil
        super.tearDown()
    }

    private func makeIsolatedDefaults() -> UserDefaults {
        let suiteName = "DockBridgeTests.\(UUID().uuidString)"
        let defaults = UserDefaults(suiteName: suiteName)!
        defaults.removePersistentDomain(forName: suiteName)
        return defaults
    }

    private func makeInMemoryBookmarkService(
        startAccess: @escaping @Sendable (URL) -> Bool = { _ in true }
    ) -> SecurityScopedBookmarkService {
        SecurityScopedBookmarkService(
            startAccess: startAccess,
            stopAccess: { _ in () },
            createBookmarkData: { url, _ in try JSONEncoder().encode(url) },
            resolveBookmarkData: { data in (try JSONDecoder().decode(URL.self, from: data), false) }
        )
    }

    private func makeScopedRemoteEditViewModel(
        downloadDirectoryChooser: @escaping () -> URL?,
        bookmarkService: SecurityScopedBookmarkService? = nil
    ) -> MainViewModel {
        MainViewModel(
            settings: settings,
            bookmarkService: bookmarkService ?? makeInMemoryBookmarkService(),
            pathBookmarkStore: pathBookmarkStore,
            bridge: bridge,
            connectionList: connectionList,
            transferQueue: transferQueue,
            openFileOperation: { _ in true },
            downloadDirectoryChooser: downloadDirectoryChooser,
            isSandboxed: true,
            containerHomeURL: baseDirectory.appendingPathComponent("app-container", isDirectory: true)
        )
    }

    private func makeProfile(id: UUID = UUID(), name: String = "Test") -> ConnectionProfile {
        ConnectionProfile(id: id, name: name, host: "example.com", username: "user")
    }

    private func makeRemoteItem(
        name: String,
        path: String,
        isDirectory: Bool = false
    ) -> RemoteFileRecord {
        RemoteFileRecord(
            name: name,
            path: path,
            isDirectory: isDirectory,
            isSymlink: false,
            size: 1,
            modifiedAtSecs: nil,
            permissions: nil,
            uid: nil,
            gid: nil,
            symlinkTarget: nil,
            symlinkTargetIsDir: nil
        )
    }

    private final class LocalListingProbe: @unchecked Sendable {
        private let lock = NSLock()
        private var entries = 0

        var entryCount: Int {
            lock.withLock { entries }
        }

        func enter() {
            lock.withLock {
                entries += 1
            }
        }
    }

    private final class SecurityScopeReleaseProbe: @unchecked Sendable {
        private let lock = NSLock()
        private var sessionDirectoryPath: String?
        private var existedAtRelease: Bool?

        var sessionDirectoryExistedAtRelease: Bool? {
            lock.withLock { existedAtRelease }
        }

        func setSessionDirectoryPath(_ path: String) {
            lock.withLock {
                sessionDirectoryPath = path
            }
        }

        func recordStop(for url: URL, expectedRoot: URL) {
            lock.withLock {
                guard existedAtRelease == nil,
                      url == expectedRoot,
                      let sessionDirectoryPath else { return }
                existedAtRelease = FileManager.default.fileExists(atPath: sessionDirectoryPath)
            }
        }
    }

    private func makeLocalListingProbeViewModel(probe: LocalListingProbe) -> MainViewModel {
        MainViewModel(
            settings: settings,
            bookmarkService: bookmarkService,
            pathBookmarkStore: pathBookmarkStore,
            bridge: bridge,
            connectionList: connectionList,
            transferQueue: transferQueue,
            localItemsLoader: { directory, includesHiddenFiles in
                probe.enter()
                return try LocalFileItem.list(
                    directory: directory,
                    showHiddenFiles: includesHiddenFiles
                )
            }
        )
    }

    // MARK: - Remote delete confirmation

    func testRemoteDeleteWaitsForConfirmationAndDeletesOnlyOnce() async {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        bridge.directoryListings["/"] = []
        let item = makeRemoteItem(name: "file.txt", path: "/file.txt")

        viewModel.requestDeleteRemote(item: item)

        XCTAssertEqual(viewModel.pendingDeleteRemotePath, item.path)
        XCTAssertTrue(viewModel.showDeleteConfirmation)
        XCTAssertTrue(bridge.deleted.isEmpty)
        XCTAssertTrue(bridge.listedDirectories.isEmpty)

        await viewModel.confirmDeleteRemote()

        XCTAssertEqual(bridge.deleted, [item.path])
        XCTAssertNil(viewModel.pendingDeleteRemotePath)
        XCTAssertFalse(viewModel.showDeleteConfirmation)
        XCTAssertEqual(bridge.listedDirectories, ["/"])
        XCTAssertNil(viewModel.errorMessage)

        await viewModel.confirmDeleteRemote()
        XCTAssertEqual(bridge.deleted, [item.path])
    }

    func testFocusedRemoteDeleteStillRequiresConfirmationWithLegacyDisabledSetting() async {
        userDefaults.set(false, forKey: "confirmBeforeDelete")
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        let item = makeRemoteItem(name: "folder", path: "/folder", isDirectory: true)
        bridge.directoryListings["/"] = [item]
        await viewModel.reloadRemote()
        viewModel.selectedRemoteItemIDs = [item.id]
        viewModel.noteFocusedGoToPathPane(.remote)

        viewModel.requestDeleteForFocusedPane()

        XCTAssertEqual(viewModel.pendingDeleteRemotePath, item.path)
        XCTAssertTrue(viewModel.showDeleteConfirmation)
        XCTAssertTrue(bridge.deleted.isEmpty)

        await viewModel.confirmDeleteRemote()
        XCTAssertEqual(bridge.deleted, [item.path])
    }

    func testCancelledRemoteDeleteDoesNotDelete() async {
        let item = makeRemoteItem(name: "file.txt", path: "/file.txt")
        viewModel.requestDeleteRemote(item: item)

        // Match the confirmation sheet's onCancel action.
        viewModel.pendingDeleteRemotePath = nil
        viewModel.showDeleteConfirmation = false
        await viewModel.confirmDeleteRemote()

        XCTAssertTrue(bridge.deleted.isEmpty)
        XCTAssertTrue(bridge.listedDirectories.isEmpty)
    }

    func testConfirmedRemoteDeleteFailureIsReportedWithoutRetrying() async {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        bridge.deleteFails = true
        let item = makeRemoteItem(name: "file.txt", path: "/file.txt")
        viewModel.requestDeleteRemote(item: item)

        await viewModel.confirmDeleteRemote()

        XCTAssertEqual(bridge.deleted, [item.path])
        XCTAssertNil(viewModel.pendingDeleteRemotePath)
        XCTAssertFalse(viewModel.showDeleteConfirmation)
        XCTAssertTrue(viewModel.errorMessage?.contains("simulated delete failure") == true)
        XCTAssertTrue(bridge.listedDirectories.isEmpty)

        await viewModel.confirmDeleteRemote()
        XCTAssertEqual(bridge.deleted, [item.path])
    }

    func testRemoteNamespaceMutationsRequireConnectionBeforeRemoteCalls() async {
        let notConnectedMessage = String(localized: "Not connected to a remote host.")

        let moved = await viewModel.moveRemoteItem(from: "/source/file.txt", toDirectory: "/target")
        XCTAssertFalse(moved)
        XCTAssertEqual(viewModel.errorMessage, notConnectedMessage)

        viewModel.errorMessage = nil
        viewModel.beginRename(item: makeRemoteItem(name: "old.txt", path: "/target/old.txt"))
        viewModel.renameText = "new.txt"
        await viewModel.commitRename()
        XCTAssertEqual(viewModel.errorMessage, notConnectedMessage)

        viewModel.errorMessage = nil
        viewModel.mkdirName = "new-directory"
        viewModel.showMkdirPrompt = true
        await viewModel.commitMkdir()
        XCTAssertEqual(viewModel.errorMessage, notConnectedMessage)

        viewModel.errorMessage = nil
        viewModel.requestDeleteRemote(item: makeRemoteItem(name: "file.txt", path: "/file.txt"))
        await viewModel.confirmDeleteRemote()
        XCTAssertEqual(viewModel.errorMessage, notConnectedMessage)

        XCTAssertTrue(bridge.listedDirectories.isEmpty)
        XCTAssertTrue(bridge.renamedNoOverwrite.isEmpty)
        XCTAssertTrue(bridge.createdDirectories.isEmpty)
        XCTAssertTrue(bridge.deleted.isEmpty)
    }

    private final class RecordingFileDropScopeService: FileDropSecurityScopeService {
        let deniedURLs: Set<URL>
        let stopExpectation: XCTestExpectation?
        private(set) var startedURLs: [URL] = []
        private(set) var stoppedURLs: [URL] = []

        init(deniedURLs: Set<URL> = [], stopExpectation: XCTestExpectation? = nil) {
            self.deniedURLs = deniedURLs
            self.stopExpectation = stopExpectation
        }

        func beginAccessing(_ url: URL) -> Bool {
            startedURLs.append(url)
            return !deniedURLs.contains(url)
        }

        func stopAccessing(_ url: URL) {
            stoppedURLs.append(url)
            stopExpectation?.fulfill()
        }
    }

    private func prepareExternalUploadFiles(_ names: [String]) throws -> [URL] {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        bridge.directoryListings["/target"] = []
        viewModel.remotePath = "/target"
        var config = settings.loadConfig()
        config.transferOverwritePolicy = .replace
        settings.saveConfig(config)
        return try names.map { name in
            let url = baseDirectory.appendingPathComponent(name)
            try "upload source".write(to: url, atomically: true, encoding: .utf8)
            return url
        }
    }

    func testExternalUploadReportsPartialScopeFailuresAfterSuccessfulUploads() async throws {
        let urls = try prepareExternalUploadFiles(["first.txt", "denied.txt", "last.txt", "also-denied.txt"])
        let stopped = expectation(description: "Acquired scopes released after batch")
        stopped.expectedFulfillmentCount = 2
        let scopes = RecordingFileDropScopeService(deniedURLs: [urls[1], urls[3]], stopExpectation: stopped)

        let accepted = FileDropTransferKickoff.acceptExternalUploads(
            urls: urls, viewModel: viewModel, toRemoteDirectory: "/target", bookmarkService: scopes
        )
        viewModel.remotePath = "/elsewhere"
        bridge.directoryListings["/elsewhere"] = []

        XCTAssertTrue(accepted, "A partial drop still starts the accessible uploads")
        await fulfillment(of: [stopped], timeout: 2)
        XCTAssertEqual(scopes.startedURLs, urls)
        XCTAssertEqual(scopes.stoppedURLs, [urls[0], urls[2]])
        XCTAssertEqual(bridge.uploaded.map(\.localPath), [urls[0].path, urls[2].path])
        XCTAssertEqual(bridge.uploaded.map(\.remoteDirectory), ["/target", "/target"])
        XCTAssertEqual(
            viewModel.errorMessage,
            FileDropError.unreadableSource.localizedDescription + "\ndenied.txt\nalso-denied.txt"
        )
    }

    func testExternalUploadScopeWarningPreservesTransferFailure() async throws {
        let urls = try prepareExternalUploadFiles(["upload-fails.txt", "denied.txt"])
        bridge.uploadFails = true
        let stopped = expectation(description: "Scope released after failed upload")
        let scopes = RecordingFileDropScopeService(deniedURLs: [urls[1]], stopExpectation: stopped)

        XCTAssertTrue(FileDropTransferKickoff.acceptExternalUploads(
            urls: urls, viewModel: viewModel, bookmarkService: scopes
        ))
        await fulfillment(of: [stopped], timeout: 2)

        let message = try XCTUnwrap(viewModel.errorMessage)
        let transferError = DockBridgeError.Other(message: "simulated upload failure").dockBridgeUserMessage
        XCTAssertEqual(message, transferError + "\n\n" + FileDropError.unreadableSource.localizedDescription + "\ndenied.txt")
        XCTAssertEqual(bridge.uploaded.map(\.localPath), [urls[0].path])
        XCTAssertEqual(scopes.stoppedURLs, [urls[0]])
    }

    func testExternalUploadRejectsAllScopeFailuresWithFilenames() throws {
        let urls = try prepareExternalUploadFiles(["denied.txt", "also-denied.txt"])
        let scopes = RecordingFileDropScopeService(deniedURLs: Set(urls))

        XCTAssertFalse(FileDropTransferKickoff.acceptExternalUploads(
            urls: urls, viewModel: viewModel, bookmarkService: scopes
        ))

        XCTAssertEqual(scopes.startedURLs, urls)
        XCTAssertTrue(scopes.stoppedURLs.isEmpty, "Failed acquisitions must not be released")
        XCTAssertTrue(bridge.uploaded.isEmpty)
        XCTAssertEqual(
            viewModel.errorMessage,
            FileDropError.unreadableSource.localizedDescription + "\ndenied.txt\nalso-denied.txt"
        )
    }

    func testExternalUploadRejectsEmptyAndMissingSourcesBeforeAcquiringScopes() {
        let scopes = RecordingFileDropScopeService()
        XCTAssertFalse(FileDropTransferKickoff.acceptExternalUploads(
            urls: [], viewModel: viewModel, bookmarkService: scopes
        ))
        XCTAssertEqual(viewModel.errorMessage, FileDropError.emptyPayload.localizedDescription)

        let missingURL = baseDirectory.appendingPathComponent("missing.txt")
        XCTAssertFalse(FileDropTransferKickoff.acceptExternalUploads(
            urls: [missingURL], viewModel: viewModel, bookmarkService: scopes
        ))
        XCTAssertEqual(viewModel.errorMessage, FileDropError.unreadableSource.localizedDescription)
        XCTAssertTrue(scopes.startedURLs.isEmpty)
        XCTAssertTrue(scopes.stoppedURLs.isEmpty)
        XCTAssertTrue(bridge.uploaded.isEmpty)
    }

    func testExternalUploadWithAllScopesSucceedsWithoutWarning() async throws {
        let urls = try prepareExternalUploadFiles(["first.txt", "last.txt"])
        let stopped = expectation(description: "All scopes released after uploads")
        stopped.expectedFulfillmentCount = urls.count
        let scopes = RecordingFileDropScopeService(stopExpectation: stopped)

        XCTAssertTrue(FileDropTransferKickoff.acceptExternalUploads(
            urls: urls, viewModel: viewModel, bookmarkService: scopes
        ))
        await fulfillment(of: [stopped], timeout: 2)

        XCTAssertEqual(scopes.startedURLs, urls)
        XCTAssertEqual(scopes.stoppedURLs, urls)
        XCTAssertEqual(bridge.uploaded.map(\.localPath), urls.map(\.path))
        XCTAssertNil(viewModel.errorMessage)
    }

    func testRemoteMoveRequiresKnownAbsentDestination() async {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        bridge.directoryListings["/"] = []

        let unknownResult = await viewModel.moveRemoteItem(from: "/source/file.txt", toDirectory: "/target")
        XCTAssertFalse(unknownResult)
        XCTAssertTrue(bridge.renamedNoOverwrite.isEmpty)
        XCTAssertEqual(viewModel.errorMessage, String(localized: "Unable to check the remote destination. Try again."))

        bridge.remotePathAvailability["/target/file.txt"] = true
        let collisionResult = await viewModel.moveRemoteItem(from: "/source/file.txt", toDirectory: "/target")
        XCTAssertFalse(collisionResult)
        XCTAssertTrue(bridge.renamedNoOverwrite.isEmpty)

        bridge.remotePathAvailability["/target/file.txt"] = false
        let listingCountBeforeAbsentMove = bridge.listedDirectories.count
        let absentResult = await viewModel.moveRemoteItem(from: "/source/file.txt", toDirectory: "/target")
        XCTAssertTrue(absentResult)
        XCTAssertEqual(bridge.renamedNoOverwrite.count, 1)
        XCTAssertEqual(bridge.renamedNoOverwrite.first?.to, "/target/file.txt")
        XCTAssertFalse(
            bridge.listedDirectories.dropFirst(listingCountBeforeAbsentMove).contains("/target"),
            "a conclusive single-path stat must not list the move target parent"
        )
    }

    func testRemoteMoveReportsDestinationCreatedDuringRenameRace() async {
        // Given: the destination is absent when checked, but the rename loses
        // the race to another writer that creates it
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        bridge.remotePathAvailability["/target/file.txt"] = false
        bridge.renameNoOverwriteFails = true

        // When: moving
        let moved = await viewModel.moveRemoteItem(from: "/source/file.txt", toDirectory: "/target")

        // Then: it fails and reports the error instead of silently replacing
        // the concurrently created file (issue #1155).
        XCTAssertFalse(moved)
        XCTAssertEqual(bridge.renamedNoOverwrite.count, 1)
        XCTAssertTrue(bridge.renamed.isEmpty, "must never fall back to the replacing rename")
        XCTAssertEqual(
            viewModel.errorMessage,
            DockBridgeError.Other(message: "destination exists").dockBridgeUserMessage
        )
    }

    func testRemoteRenameKeepsSheetWhenRenameLosesRace() async {
        // Given: the destination is absent when checked, but another writer
        // creates it before the rename
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        bridge.remotePathAvailability["/target/new.txt"] = false
        bridge.renameNoOverwriteFails = true
        viewModel.beginRename(item: makeRemoteItem(name: "old.txt", path: "/target/old.txt"))
        viewModel.renameText = "new.txt"

        // When: committing the rename
        await viewModel.commitRename()

        // Then: it reports the error, keeps the user's input, and never
        // uses the replacing rename (issue #1155)
        XCTAssertEqual(bridge.renamedNoOverwrite.count, 1)
        XCTAssertTrue(bridge.renamed.isEmpty)
        XCTAssertEqual(
            viewModel.errorMessage,
            DockBridgeError.Other(message: "destination exists").dockBridgeUserMessage
        )
        XCTAssertEqual(viewModel.renameTarget?.path, "/target/old.txt")
        XCTAssertEqual(viewModel.renameText, "new.txt")
    }

    func testRemoteRenameWithUnchangedNameClosesWithoutRemoteOperations() async {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")

        for isDirectory in [false, true] {
            let target = makeRemoteItem(name: "old.txt", path: "/target/old.txt", isDirectory: isDirectory)
            bridge.directoryListings["/target"] = [target]
            viewModel.beginRename(item: target)
            XCTAssertEqual(viewModel.renameText, target.name)

            await viewModel.commitRename()

            XCTAssertNil(viewModel.errorMessage)
            XCTAssertNil(viewModel.renameTarget)
            XCTAssertTrue(viewModel.renameText.isEmpty)
            XCTAssertTrue(bridge.listedDirectories.isEmpty)
            XCTAssertTrue(bridge.renamed.isEmpty)
        }
    }

    func testRemoteRenameWithTrimmedUnchangedNameDoesNotRequireDirectoryListing() async {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        // No listing is configured: a destination check would fail.
        viewModel.beginRename(item: makeRemoteItem(name: "old.txt", path: "/target/old.txt"))
        viewModel.renameText = " \told.txt\n"

        await viewModel.commitRename()

        XCTAssertNil(viewModel.errorMessage)
        XCTAssertNil(viewModel.renameTarget)
        XCTAssertTrue(viewModel.renameText.isEmpty)
        XCTAssertTrue(bridge.listedDirectories.isEmpty)
        XCTAssertTrue(bridge.renamed.isEmpty)
    }

    func testRemoteRenameWithInvalidNameKeepsSheetOpenWithoutRemoteOperations() async {
        let target = makeRemoteItem(name: "old.txt", path: "/target/old.txt")
        for name in ["", " \t\n", ".", "..", "bad/name", "bad\0name"] {
            viewModel.errorMessage = nil
            viewModel.beginRename(item: target)
            viewModel.renameText = name

            await viewModel.commitRename()

            XCTAssertEqual(viewModel.errorMessage, RemoteEntryNameError.invalidCharacters.localizedDescription)
            XCTAssertEqual(viewModel.renameTarget?.path, target.path)
            XCTAssertEqual(viewModel.renameText, name)
            XCTAssertTrue(bridge.listedDirectories.isEmpty)
            XCTAssertTrue(bridge.renamed.isEmpty)
        }
    }

    func testRemoteRenameRequiresKnownAbsentDestination() async {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        bridge.directoryListings["/"] = []
        viewModel.beginRename(item: makeRemoteItem(name: "old.txt", path: "/target/old.txt"))
        viewModel.renameText = "new.txt"

        await viewModel.commitRename()
        XCTAssertTrue(bridge.renamedNoOverwrite.isEmpty)
        XCTAssertNotNil(viewModel.renameTarget)
        XCTAssertEqual(viewModel.errorMessage, String(localized: "Unable to check the remote destination. Try again."))

        bridge.remotePathAvailability["/target/new.txt"] = true
        await viewModel.commitRename()
        XCTAssertTrue(bridge.renamedNoOverwrite.isEmpty)
        XCTAssertNotNil(viewModel.renameTarget)
        XCTAssertEqual(viewModel.renameText, "new.txt")
        XCTAssertEqual(viewModel.errorMessage, String(localized: "A file already exists at the destination."))

        viewModel.errorMessage = nil
        bridge.remotePathAvailability["/target/new.txt"] = false
        let listingCountBeforeSuccessfulRename = bridge.listedDirectories.count
        await viewModel.commitRename()
        XCTAssertEqual(bridge.renamedNoOverwrite.count, 1)
        XCTAssertEqual(bridge.renamedNoOverwrite.first?.from, "/target/old.txt")
        XCTAssertEqual(bridge.renamedNoOverwrite.first?.to, "/target/new.txt")
        XCTAssertNil(viewModel.renameTarget)
        XCTAssertTrue(viewModel.renameText.isEmpty)
        XCTAssertNil(viewModel.errorMessage)
        XCTAssertEqual(bridge.remotePathChecks.count, 3)
        XCTAssertEqual(Set(bridge.remotePathChecks), ["/target/new.txt"])
        XCTAssertFalse(
            bridge.listedDirectories.dropFirst(listingCountBeforeSuccessfulRename).contains("/target"),
            "a conclusive single-path stat must not fall back to listing the parent"
        )
    }

    func testRemoteRenameUsesParentListingOnlyWhenSinglePathStatIsInconclusive() async {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        bridge.directoryListings["/"] = []
        bridge.directoryListings["/target"] = []
        viewModel.beginRename(item: makeRemoteItem(name: "old.txt", path: "/target/old.txt"))
        viewModel.renameText = "new.txt"

        await viewModel.commitRename()

        XCTAssertEqual(bridge.renamedNoOverwrite.count, 1)
        XCTAssertEqual(bridge.renamedNoOverwrite.first?.to, "/target/new.txt")
        XCTAssertEqual(bridge.remotePathChecks, ["/target/new.txt"])
        XCTAssertEqual(bridge.listedDirectories.first, "/target")
        XCTAssertEqual(bridge.listedDirectories.filter { $0 == "/target" }.count, 1)
    }

    private func makeTrackedRemoteEditFile(
        contents: String = "original",
        remotePath: String = "/srv/config.txt"
    ) async throws -> (session: MainViewModel.RemoteEditSession, file: URL) {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        bridge.connectedProfileID = UUID()

        // Downloaded content lives in a dedicated `content` subdirectory so
        // files whose names match internal metadata cannot collide (#567).
        let sessionDirectory = remoteEditTempRoot
            .appendingPathComponent(UUID().uuidString, isDirectory: true)
        let contentDirectory = sessionDirectory
            .appendingPathComponent("content", isDirectory: true)
        try FileManager.default.createDirectory(
            at: contentDirectory,
            withIntermediateDirectories: true
        )
        let file = contentDirectory.appendingPathComponent((remotePath as NSString).lastPathComponent)
        try contents.write(to: file, atomically: true, encoding: .utf8)
        let trackedSession = await viewModel.trackRemoteEditFile(localURL: file, remotePath: remotePath)
        let session = try XCTUnwrap(trackedSession)
        return (session, file)
    }

    // MARK: - Local table primary action

    func testLocalPrimaryActionSkipsParentInMultipleSelectionAndPreservesStableFallback() async throws {
        let directory = baseDirectory.appendingPathComponent("primary-action", isDirectory: true)
        let folder = directory.appendingPathComponent("folder", isDirectory: true)
        let firstFile = directory.appendingPathComponent("a.txt")
        let secondFile = directory.appendingPathComponent("b.txt")
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        try "a".write(to: firstFile, atomically: true, encoding: .utf8)
        try "b".write(to: secondFile, atomically: true, encoding: .utf8)
        viewModel.localPath = directory

        let loaded = expectation(description: "Local items loaded")
        let subscription = viewModel.$localItems.dropFirst().sink { _ in loaded.fulfill() }
        viewModel.reloadLocal()
        await fulfillment(of: [loaded], timeout: 5)
        subscription.cancel()

        XCTAssertEqual(viewModel.localItems.map(\.name), ["folder", "a.txt", "b.txt"])
        // Selection IDs must come from the listing, not fixture URL strings:
        // macOS can resolve temporary-directory aliases when enumerating URLs.
        let folderItem = try XCTUnwrap(viewModel.localItems.first { $0.name == "folder" })
        let firstFileItem = try XCTUnwrap(viewModel.localItems.first { $0.name == "a.txt" })
        let secondFileItem = try XCTUnwrap(viewModel.localItems.first { $0.name == "b.txt" })
        let parent = try XCTUnwrap(viewModel.localTableItems.first)
        XCTAssertTrue(parent.isParentDirectory)
        let unknownID = directory.appendingPathComponent("missing.txt").path
        let pane = LocalPaneView(viewModel: viewModel)
        let cases: [(name: String, ids: Set<String>, expectedID: String?)] = [
            ("empty", [], nil),
            ("unknown", [unknownID], nil),
            ("parent only", [parent.id], parent.id),
            ("folder only", [folderItem.id], folderItem.id),
            ("file only", [firstFileItem.id], firstFileItem.id),
            ("parent and folder", [parent.id, folderItem.id], folderItem.id),
            ("parent and file", [parent.id, firstFileItem.id], firstFileItem.id),
            ("multiple files", [secondFileItem.id, firstFileItem.id], firstFileItem.id),
            ("parent and multiple files", [parent.id, secondFileItem.id, firstFileItem.id], firstFileItem.id),
            ("all rows", Set(viewModel.localTableItems.map(\.id)), folderItem.id),
            ("parent and unknown", [parent.id, unknownID], nil),
        ]
        for testCase in cases {
            XCTAssertEqual(
                pane.primaryActionLocalItem(from: testCase.ids)?.id,
                testCase.expectedID,
                testCase.name
            )
        }

        // Opening an all-selected table must enter the child, not the parent,
        // and the back history must still point to the original directory.
        viewModel.selectedLocalItemIDs = Set(viewModel.localTableItems.map(\.id))
        let target = try XCTUnwrap(pane.primaryActionLocalItem(from: viewModel.selectedLocalItemIDs))
        viewModel.openLocalTableItem(target)
        XCTAssertEqual(viewModel.localPath.path, folderItem.url.path)
        viewModel.navigateLocalBack()
        XCTAssertEqual(viewModel.localPath.path, directory.path)
    }

    func testLocalPrimaryActionPreservesParentOnlyNavigationAndHistory() throws {
        viewModel.localPath = baseDirectory
        let parent = try XCTUnwrap(viewModel.localTableItems.first)
        XCTAssertTrue(parent.isParentDirectory)
        let pane = LocalPaneView(viewModel: viewModel)
        let target = try XCTUnwrap(pane.primaryActionLocalItem(from: [parent.id]))

        viewModel.openLocalTableItem(target)

        XCTAssertEqual(viewModel.localPath.path, baseDirectory.deletingLastPathComponent().path)
        viewModel.navigateLocalBack()
        XCTAssertEqual(viewModel.localPath.path, baseDirectory.path)
    }

    // MARK: - File table filtering

    func testLocalFileTableRowsRespectFilter() async throws {
        let directory = baseDirectory.appendingPathComponent("local-filter", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        try "alpha".write(to: directory.appendingPathComponent("alpha.txt"), atomically: true, encoding: .utf8)
        try "beta".write(to: directory.appendingPathComponent("beta.txt"), atomically: true, encoding: .utf8)
        viewModel.localPath = directory

        let loaded = expectation(description: "Local items loaded")
        let subscription = viewModel.$localItems.dropFirst().sink { _ in loaded.fulfill() }
        viewModel.reloadLocal()
        await fulfillment(of: [loaded], timeout: 5)
        subscription.cancel()

        viewModel.localFilter = "alpha"

        let table = LocalFileTable(viewModel: viewModel)
        XCTAssertEqual(table.sortedItems.map(\.name), ["alpha.txt"])
        XCTAssertEqual(viewModel.localTableItems.count, 2)
        XCTAssertTrue(viewModel.localTableItems.first?.isParentDirectory == true)
        XCTAssertTrue(viewModel.localTableItems.contains { $0.name == "alpha.txt" })
        XCTAssertFalse(viewModel.localTableItems.contains { $0.name == "beta.txt" })
        XCTAssertEqual(viewModel.localItems.count, 2)

        viewModel.localFilter = "ALPHA"
        let uppercaseTable = LocalFileTable(viewModel: viewModel)
        XCTAssertEqual(uppercaseTable.sortedItems.map(\.name), ["alpha.txt"])

        viewModel.localFilter = "no-matching-file"
        let emptyTable = LocalFileTable(viewModel: viewModel)
        XCTAssertTrue(emptyTable.sortedItems.isEmpty)
        XCTAssertEqual(viewModel.localTableItems.count, 1)
        XCTAssertTrue(viewModel.localTableItems.first?.isParentDirectory == true)
    }

    func testRemoteFileTableRowsRespectFilter() async throws {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        viewModel.remotePath = "/srv"
        bridge.directoryListings["/srv"] = [
            makeRemoteItem(name: "alpha.txt", path: "/srv/alpha.txt"),
            makeRemoteItem(name: "beta.txt", path: "/srv/beta.txt")
        ]

        await viewModel.reloadRemote()

        viewModel.remoteFilter = "alpha"

        let table = RemoteFileTable(viewModel: viewModel)
        XCTAssertEqual(table.sortedItems.map(\.name), ["alpha.txt"])
        XCTAssertEqual(viewModel.remoteTableItems.count, 2)
        XCTAssertTrue(viewModel.remoteTableItems.first?.isParentDirectory == true)
        XCTAssertTrue(viewModel.remoteTableItems.contains { $0.name == "alpha.txt" })
        XCTAssertFalse(viewModel.remoteTableItems.contains { $0.name == "beta.txt" })
        XCTAssertEqual(viewModel.remoteItems.count, 2)

        viewModel.remoteFilter = "ALPHA"
        let uppercaseTable = RemoteFileTable(viewModel: viewModel)
        XCTAssertEqual(uppercaseTable.sortedItems.map(\.name), ["alpha.txt"])

        viewModel.remoteFilter = "no-matching-file"
        let emptyTable = RemoteFileTable(viewModel: viewModel)
        XCTAssertTrue(emptyTable.sortedItems.isEmpty)
        XCTAssertEqual(viewModel.remoteTableItems.count, 1)
        XCTAssertTrue(viewModel.remoteTableItems.first?.isParentDirectory == true)
    }


    func testLocalFileTableCachePreservesFolderFirstOrderingAndSkipsUnrelatedChanges() async throws {
        let directory = baseDirectory.appendingPathComponent("local-sort-cache", isDirectory: true)
        let folder = directory.appendingPathComponent("afolder", isDirectory: true)
        let secondFolder = directory.appendingPathComponent("bfolder", isDirectory: true)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: secondFolder, withIntermediateDirectories: true)
        try "z".write(to: directory.appendingPathComponent("z.txt"), atomically: true, encoding: .utf8)
        try "y".write(to: directory.appendingPathComponent("y.txt"), atomically: true, encoding: .utf8)
        viewModel.localPath = directory

        let loaded = expectation(description: "Local items loaded")
        let subscription = viewModel.$localItems.dropFirst().sink { _ in loaded.fulfill() }
        viewModel.reloadLocal()
        await fulfillment(of: [loaded], timeout: 5)
        subscription.cancel()

        let forwardName = [KeyPathComparator(\LocalFileItem.name, order: .forward)]
        let descendingName = [KeyPathComparator(\LocalFileItem.name, order: .reverse)]
        XCTAssertEqual(
            viewModel.sortedLocalItems(using: forwardName).map(\.name),
            ["afolder", "bfolder", "y.txt", "z.txt"]
        )
        XCTAssertEqual(
            viewModel.sortedLocalItems(using: descendingName).map(\.name),
            ["bfolder", "afolder", "z.txt", "y.txt"]
        )
        let metricsBeforeUnrelatedChanges = viewModel.localFileTableCacheMetricsForTesting

        viewModel.selectedLocalItemIDs = Set(viewModel.localItems.map(\.id))
        viewModel.errorMessage = "unrelated state"
        XCTAssertEqual(
            viewModel.sortedLocalItems(using: descendingName).map(\.name),
            ["bfolder", "afolder", "z.txt", "y.txt"]
        )
        let localMetricsAfterUnrelatedChanges = viewModel.localFileTableCacheMetricsForTesting
        XCTAssertEqual(
            localMetricsAfterUnrelatedChanges.filterComputations,
            metricsBeforeUnrelatedChanges.filterComputations
        )
        XCTAssertEqual(
            localMetricsAfterUnrelatedChanges.sortComputations,
            metricsBeforeUnrelatedChanges.sortComputations
        )

        viewModel.localFilter = "folder"
        XCTAssertEqual(
            viewModel.sortedLocalItems(using: descendingName).map(\.name),
            ["bfolder", "afolder"]
        )
        let localMetricsAfterFilterChange = viewModel.localFileTableCacheMetricsForTesting
        XCTAssertTrue(
            localMetricsAfterFilterChange.filterComputations > metricsBeforeUnrelatedChanges.filterComputations
        )
        XCTAssertTrue(
            localMetricsAfterFilterChange.sortComputations > metricsBeforeUnrelatedChanges.sortComputations
        )

        viewModel.localFilter = ""
        _ = viewModel.sortedLocalItems(using: descendingName)
        let metricsBeforeItemsChange = viewModel.localFileTableCacheMetricsForTesting
        try "x".write(to: directory.appendingPathComponent("x.txt"), atomically: true, encoding: .utf8)
        let reloaded = expectation(description: "Updated local items loaded")
        let reloadSubscription = viewModel.$localItems
            .dropFirst()
            .first(where: { $0.contains { $0.name == "x.txt" } })
            .sink { _ in reloaded.fulfill() }
        viewModel.reloadLocal()
        await fulfillment(of: [reloaded], timeout: 5)
        reloadSubscription.cancel()

        XCTAssertEqual(
            viewModel.sortedLocalItems(using: descendingName).map(\.name),
            ["bfolder", "afolder", "z.txt", "y.txt", "x.txt"]
        )
        let metricsAfterItemsChange = viewModel.localFileTableCacheMetricsForTesting
        XCTAssertTrue(
            metricsAfterItemsChange.filterComputations > metricsBeforeItemsChange.filterComputations
        )
        XCTAssertTrue(
            metricsAfterItemsChange.sortComputations > metricsBeforeItemsChange.sortComputations
        )
    }

    func testRemoteFileTableCachePreservesFolderFirstOrderingAndSkipsUnrelatedChanges() async {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        viewModel.remotePath = "/srv"
        bridge.directoryListings["/srv"] = [
            makeRemoteItem(name: "afolder", path: "/srv/afolder", isDirectory: true),
            makeRemoteItem(name: "bfolder", path: "/srv/bfolder", isDirectory: true),
            makeRemoteItem(name: "z.txt", path: "/srv/z.txt"),
            makeRemoteItem(name: "y.txt", path: "/srv/y.txt")
        ]

        await viewModel.reloadRemote()

        let descendingName = [KeyPathComparator(\RemoteFileRecord.name, order: .reverse)]
        XCTAssertEqual(
            viewModel.sortedRemoteItems(using: descendingName).map(\.name),
            ["bfolder", "afolder", "z.txt", "y.txt"]
        )
        let metricsBeforeUnrelatedChanges = viewModel.remoteFileTableCacheMetricsForTesting

        viewModel.selectedRemoteItemIDs = Set(viewModel.remoteItems.map(\.id))
        viewModel.errorMessage = "unrelated state"
        XCTAssertEqual(
            viewModel.sortedRemoteItems(using: descendingName).map(\.name),
            ["bfolder", "afolder", "z.txt", "y.txt"]
        )
        let remoteMetricsAfterUnrelatedChanges = viewModel.remoteFileTableCacheMetricsForTesting
        XCTAssertEqual(
            remoteMetricsAfterUnrelatedChanges.filterComputations,
            metricsBeforeUnrelatedChanges.filterComputations
        )
        XCTAssertEqual(
            remoteMetricsAfterUnrelatedChanges.sortComputations,
            metricsBeforeUnrelatedChanges.sortComputations
        )

        viewModel.remoteFilter = "folder"
        XCTAssertEqual(
            viewModel.sortedRemoteItems(using: descendingName).map(\.name),
            ["bfolder", "afolder"]
        )
        let remoteMetricsAfterFilterChange = viewModel.remoteFileTableCacheMetricsForTesting
        XCTAssertTrue(
            remoteMetricsAfterFilterChange.filterComputations > metricsBeforeUnrelatedChanges.filterComputations
        )
        XCTAssertTrue(
            remoteMetricsAfterFilterChange.sortComputations > metricsBeforeUnrelatedChanges.sortComputations
        )

        viewModel.remoteFilter = ""
        _ = viewModel.sortedRemoteItems(using: descendingName)
        let metricsBeforeItemsChange = viewModel.remoteFileTableCacheMetricsForTesting
        bridge.directoryListings["/srv"]?.append(makeRemoteItem(name: "x.txt", path: "/srv/x.txt"))
        await viewModel.reloadRemote()

        XCTAssertEqual(
            viewModel.sortedRemoteItems(using: descendingName).map(\.name),
            ["bfolder", "afolder", "z.txt", "y.txt", "x.txt"]
        )
        let metricsAfterItemsChange = viewModel.remoteFileTableCacheMetricsForTesting
        XCTAssertTrue(
            metricsAfterItemsChange.filterComputations > metricsBeforeItemsChange.filterComputations
        )
        XCTAssertTrue(
            metricsAfterItemsChange.sortComputations > metricsBeforeItemsChange.sortComputations
        )
    }

    // MARK: - Hidden files

    func testReloadRemoteHidesDotFilesWhenSettingIsOff() async {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        viewModel.remotePath = "/srv"
        bridge.directoryListings["/srv"] = [
            makeRemoteItem(name: ".secret", path: "/srv/.secret"),
            makeRemoteItem(name: "visible.txt", path: "/srv/visible.txt")
        ]

        await viewModel.reloadRemote()

        XCTAssertEqual(viewModel.remoteItems.map(\.name), ["visible.txt"])
    }

    func testReloadRemoteShowsDotFilesWhenSettingIsOn() async {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        viewModel.remotePath = "/srv"
        bridge.directoryListings["/srv"] = [
            makeRemoteItem(name: ".secret", path: "/srv/.secret"),
            makeRemoteItem(name: "visible.txt", path: "/srv/visible.txt")
        ]
        var config = settings.loadConfig()
        config.showHiddenFiles = true
        viewModel.applyDefaultLocalConfig(config)

        await viewModel.reloadRemote()

        XCTAssertEqual(Set(viewModel.remoteItems.map(\.name)), [".secret", "visible.txt"])
    }

    func testRemoteParentEntryRemainsVisibleWhenHiddenFilesAreOff() async throws {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        viewModel.remotePath = "/srv"
        bridge.directoryListings["/srv"] = [
            // A server-supplied parent row must fail path validation; the view
            // model adds its own trusted parent row after filtering.
            makeRemoteItem(name: "..", path: "/", isDirectory: true),
            makeRemoteItem(name: ".secret", path: "/srv/.secret")
        ]

        await viewModel.reloadRemote()

        let parent = try XCTUnwrap(viewModel.remoteTableItems.first)
        XCTAssertTrue(parent.isParentDirectory)
        XCTAssertEqual(parent.name, "..")
        XCTAssertEqual(viewModel.remoteTableItems.filter(\.isParentDirectory).count, 1)
        XCTAssertFalse(viewModel.remoteTableItems.contains { $0.name == ".secret" })
    }

    func testSetShowHiddenFilesPersistsReloadsAndInitializesNewViewModel() async {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        viewModel.remotePath = "/srv"
        bridge.directoryListings["/srv"] = [
            makeRemoteItem(name: ".secret", path: "/srv/.secret")
        ]

        viewModel.setShowHiddenFiles(true)
        for _ in 0..<20 where bridge.listedDirectories.isEmpty {
            await Task.yield()
        }

        XCTAssertTrue(viewModel.showHiddenFiles)
        XCTAssertTrue(settings.loadConfig().showHiddenFiles)
        XCTAssertEqual(bridge.listedDirectories.last, "/srv")

        let reloadedViewModel = MainViewModel(
            settings: settings,
            bookmarkService: bookmarkService,
            pathBookmarkStore: pathBookmarkStore,
            bridge: bridge,
            connectionList: connectionList,
            transferQueue: transferQueue
        )
        XCTAssertTrue(reloadedViewModel.showHiddenFiles)
    }

    func testRestorePathBookmarkAccessReportsUnavailableSecurityScopedBookmark() {
        viewModel.localPath = baseDirectory
        pathBookmarkStore.save([
            PathBookmark(
                name: "Broken",
                path: baseDirectory.path,
                pane: .local,
                securityScopedBookmark: nil
            )
        ])
        viewModel.refreshPathBookmarks()

        viewModel.restorePathBookmarkAccess()

        XCTAssertEqual(
            viewModel.errorMessage,
            String(localized: "The saved folder access bookmark is unavailable. Add the bookmark again.")
        )
    }

    // MARK: - Local pane operations

    func testJumpToLocalBookmarkSchedulesSingleLocalReload() async throws {
        let targetDirectory = baseDirectory.appendingPathComponent("target", isDirectory: true)
        try FileManager.default.createDirectory(at: targetDirectory, withIntermediateDirectories: true)
        try "contents".write(
            to: targetDirectory.appendingPathComponent("file.txt"),
            atomically: true,
            encoding: .utf8
        )
        let probe = LocalListingProbe()
        let localViewModel = makeLocalListingProbeViewModel(probe: probe)
        let bookmark = PathBookmark(
            name: "Target",
            path: targetDirectory.path,
            pane: .local,
            securityScopedBookmark: nil
        )
        let generationBeforeJump = localViewModel.localReloadGenerationForTesting
        let loaded = expectation(description: "Local bookmark items loaded")
        let subscription = localViewModel.$localItems
            .dropFirst()
            .first(where: { !$0.isEmpty })
            .sink { _ in loaded.fulfill() }

        localViewModel.jumpToBookmark(bookmark)

        XCTAssertEqual(localViewModel.localReloadGenerationForTesting, generationBeforeJump + 1)
        await fulfillment(of: [loaded], timeout: 2)
        subscription.cancel()
        XCTAssertEqual(probe.entryCount, 1)
        XCTAssertEqual(localViewModel.localItems.map(\.name), ["file.txt"])
    }

    func testJumpToSecurityScopedLocalBookmarkSchedulesSingleLocalReload() async throws {
        let targetDirectory = baseDirectory.appendingPathComponent("scoped-target", isDirectory: true)
        try FileManager.default.createDirectory(at: targetDirectory, withIntermediateDirectories: true)
        try "contents".write(
            to: targetDirectory.appendingPathComponent("scoped-file.txt"),
            atomically: true,
            encoding: .utf8
        )
        let probe = LocalListingProbe()
        let localViewModel = makeLocalListingProbeViewModel(probe: probe)
        defer { localViewModel.onDisappear() }
        let scopedData = try bookmarkService.createBookmark(for: targetDirectory)
        let bookmark = PathBookmark(
            name: "Scoped Target",
            path: targetDirectory.path,
            pane: .local,
            securityScopedBookmark: scopedData
        )
        let generationBeforeJump = localViewModel.localReloadGenerationForTesting
        let loaded = expectation(description: "Security-scoped bookmark items loaded")
        let subscription = localViewModel.$localItems
            .dropFirst()
            .first(where: { !$0.isEmpty })
            .sink { _ in loaded.fulfill() }

        localViewModel.jumpToBookmark(bookmark)

        XCTAssertEqual(localViewModel.localReloadGenerationForTesting, generationBeforeJump + 1)
        await fulfillment(of: [loaded], timeout: 2)
        subscription.cancel()
        XCTAssertEqual(probe.entryCount, 1)
        XCTAssertEqual(localViewModel.localItems.map(\.name), ["scoped-file.txt"])
    }

    func testCommitLocalRenameRenamesItemAndUpdatesSelection() async throws {
        let sourceURL = baseDirectory.appendingPathComponent("before.txt")
        let destinationURL = baseDirectory.appendingPathComponent("after.txt")
        try "contents".write(to: sourceURL, atomically: true, encoding: .utf8)
        let item = LocalFileItem(url: sourceURL)
        viewModel.localPath = baseDirectory
        viewModel.selectedLocalItemIDs = [item.id]
        viewModel.beginLocalRename(item: item)
        viewModel.localRenameText = destinationURL.lastPathComponent

        await viewModel.commitLocalRename()

        XCTAssertFalse(FileManager.default.fileExists(atPath: sourceURL.path))
        XCTAssertEqual(
            try String(contentsOf: destinationURL, encoding: .utf8),
            "contents"
        )
        XCTAssertEqual(viewModel.selectedLocalItemIDs, [destinationURL.path])
        XCTAssertNil(viewModel.localRenameTarget)
        XCTAssertTrue(viewModel.localRenameText.isEmpty)
    }

    func testCommitLocalRenameRejectsExistingDestinationWithoutChangingEitherFile() async throws {
        let sourceURL = baseDirectory.appendingPathComponent("source.txt")
        let destinationURL = baseDirectory.appendingPathComponent("existing.txt")
        try "source".write(to: sourceURL, atomically: true, encoding: .utf8)
        try "existing".write(to: destinationURL, atomically: true, encoding: .utf8)
        viewModel.beginLocalRename(item: LocalFileItem(url: sourceURL))
        viewModel.localRenameText = destinationURL.lastPathComponent

        await viewModel.commitLocalRename()

        XCTAssertEqual(try String(contentsOf: sourceURL, encoding: .utf8), "source")
        XCTAssertEqual(try String(contentsOf: destinationURL, encoding: .utf8), "existing")
        XCTAssertEqual(
            viewModel.errorMessage,
            String(
                format: String(localized: "A file or folder named '%@' already exists."),
                "existing.txt"
            )
        )
        XCTAssertNotNil(viewModel.localRenameTarget)
    }

    func testCommitLocalRenameAllowsCaseOnlyChange() async throws {
        // Given: an existing item that differs from the new name only by case
        let sourceURL = baseDirectory.appendingPathComponent("before.txt")
        let destinationURL = baseDirectory.appendingPathComponent("Before.txt")
        try "contents".write(to: sourceURL, atomically: true, encoding: .utf8)
        viewModel.beginLocalRename(item: LocalFileItem(url: sourceURL))
        viewModel.localRenameText = destinationURL.lastPathComponent

        await viewModel.commitLocalRename()

        XCTAssertNil(viewModel.errorMessage)
        XCTAssertNil(viewModel.localRenameTarget)
        let names = try FileManager.default.contentsOfDirectory(atPath: baseDirectory.path)
        XCTAssertTrue(names.contains("Before.txt"))
        XCTAssertFalse(names.contains("before.txt"))
        XCTAssertEqual(try String(contentsOf: destinationURL, encoding: .utf8), "contents")
    }

    func testBeginLocalRenameUsesIndependentTextState() throws {
        let sourceURL = baseDirectory.appendingPathComponent("local.txt")
        try "contents".write(to: sourceURL, atomically: true, encoding: .utf8)
        viewModel.renameText = "remote-name.txt"

        viewModel.beginLocalRename(item: LocalFileItem(url: sourceURL))

        XCTAssertEqual(viewModel.localRenameText, "local.txt")
        XCTAssertEqual(viewModel.renameText, "remote-name.txt")
    }

    func testCommitLocalMkdirCreatesDirectoryInCurrentLocalPath() async throws {
        let currentDirectory = baseDirectory.appendingPathComponent("current", isDirectory: true)
        try FileManager.default.createDirectory(
            at: currentDirectory,
            withIntermediateDirectories: false
        )
        viewModel.localPath = currentDirectory
        viewModel.beginLocalMkdir()
        viewModel.localMkdirName = "created"

        await viewModel.commitLocalMkdir()

        var isDirectory: ObjCBool = false
        let createdURL = currentDirectory.appendingPathComponent("created", isDirectory: true)
        XCTAssertTrue(
            FileManager.default.fileExists(atPath: createdURL.path, isDirectory: &isDirectory)
        )
        XCTAssertTrue(isDirectory.boolValue)
        XCTAssertFalse(viewModel.showLocalMkdirPrompt)
        XCTAssertTrue(viewModel.localMkdirName.isEmpty)
    }

    func testCommitLocalMkdirRejectsExistingItemAndKeepsPromptOpen() async throws {
        let existingURL = baseDirectory.appendingPathComponent("existing")
        try "contents".write(to: existingURL, atomically: true, encoding: .utf8)
        viewModel.localPath = baseDirectory
        viewModel.beginLocalMkdir()
        viewModel.localMkdirName = existingURL.lastPathComponent

        await viewModel.commitLocalMkdir()

        XCTAssertEqual(try String(contentsOf: existingURL, encoding: .utf8), "contents")
        XCTAssertEqual(
            viewModel.errorMessage,
            String(
                format: String(localized: "A file or folder named '%@' already exists."),
                "existing"
            )
        )
        XCTAssertTrue(viewModel.showLocalMkdirPrompt)
    }

    func testTrashLocalItemsReportsPartialFailureAndKeepsOnlyFailedItemSelected() async throws {
        let trashedURL = baseDirectory.appendingPathComponent("trashed.txt")
        let failedURL = baseDirectory.appendingPathComponent("failed.txt")
        try "trash".write(to: trashedURL, atomically: true, encoding: .utf8)
        try "keep".write(to: failedURL, atomically: true, encoding: .utf8)
        let trashedItem = LocalFileItem(url: trashedURL)
        let failedItem = LocalFileItem(url: failedURL)
        viewModel = MainViewModel(
            settings: settings,
            bookmarkService: bookmarkService,
            pathBookmarkStore: pathBookmarkStore,
            bridge: bridge,
            connectionList: connectionList,
            transferQueue: transferQueue,
            trashLocalItemOperation: { url in
                if url.lastPathComponent == "failed.txt" {
                    throw NSError(
                        domain: NSCocoaErrorDomain,
                        code: NSFileWriteNoPermissionError
                    )
                }
                try FileManager.default.removeItem(at: url)
            }
        )
        viewModel.localPath = baseDirectory
        viewModel.selectedLocalItemIDs = [trashedItem.id, failedItem.id]

        await viewModel.trashLocalItems([trashedItem, failedItem])

        XCTAssertFalse(FileManager.default.fileExists(atPath: trashedURL.path))
        XCTAssertTrue(FileManager.default.fileExists(atPath: failedURL.path))
        XCTAssertEqual(viewModel.selectedLocalItemIDs, [failedItem.id])
        XCTAssertEqual(
            viewModel.errorMessage,
            String(
                format: String(localized: "Failed to move to Trash: %@"),
                "failed.txt"
            )
        )
    }

    // MARK: - Destination resolution

    func testUploadResolvesRemoteDirectoryToCurrentPathWhenUnspecified() async throws {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        viewModel.remotePath = "/srv/files"
        bridge.directoryListings["/srv/files"] = []

        let localFile = baseDirectory.appendingPathComponent("hello.txt")
        try "hello".write(to: localFile, atomically: true, encoding: .utf8)

        let accepted = await viewModel.upload(
            localURL: localFile,
            toRemoteDirectory: nil
        )

        XCTAssertTrue(accepted)
        XCTAssertEqual(bridge.uploaded.last?.remoteDirectory, "/srv/files")
    }

    func testUploadUsesExplicitRemoteDirectory() async throws {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        viewModel.remotePath = "/srv/files"
        bridge.directoryListings["/srv/other"] = []

        let localFile = baseDirectory.appendingPathComponent("hello.txt")
        try "hello".write(to: localFile, atomically: true, encoding: .utf8)

        let accepted = await viewModel.upload(
            localURL: localFile,
            toRemoteDirectory: "/srv/other"
        )

        XCTAssertTrue(accepted)
        XCTAssertEqual(bridge.uploaded.last?.remoteDirectory, "/srv/other")
    }

    func testUploadFailsWhenDisconnected() async throws {
        XCTAssertFalse(bridge.isConnected)
        let localFile = baseDirectory.appendingPathComponent("hello.txt")
        try "hello".write(to: localFile, atomically: true, encoding: .utf8)

        let accepted = await viewModel.upload(
            localURL: localFile,
            toRemoteDirectory: "/"
        )

        XCTAssertFalse(accepted)
        XCTAssertEqual(
            viewModel.errorMessage,
            String(localized: "Not connected to a remote host.")
        )
    }

    // MARK: - Overwrite ask

    func testTransferOverwritePlannerPrecheckMatrix() {
        XCTAssertEqual(
            TransferOverwritePlanner.precheck(policy: .replace, destinationExists: true),
            .perform(.replace)
        )
        XCTAssertEqual(
            TransferOverwritePlanner.precheck(policy: .replace, destinationExists: false),
            .perform(.replace)
        )
        XCTAssertEqual(
            TransferOverwritePlanner.precheck(policy: .replace, destinationExists: nil),
            .perform(.replace)
        )
        XCTAssertEqual(
            TransferOverwritePlanner.precheck(policy: .failIfExists, destinationExists: true),
            .rejectExistingDestination
        )
        XCTAssertEqual(
            TransferOverwritePlanner.precheck(policy: .failIfExists, destinationExists: false),
            .perform(.failIfExists)
        )
        XCTAssertEqual(
            TransferOverwritePlanner.precheck(policy: .failIfExists, destinationExists: nil),
            .askUser
        )
        XCTAssertEqual(
            TransferOverwritePlanner.precheck(policy: .ask, destinationExists: false),
            .perform(.failIfExists)
        )
        XCTAssertEqual(
            TransferOverwritePlanner.precheck(policy: .ask, destinationExists: true),
            .askUser
        )
        XCTAssertEqual(
            TransferOverwritePlanner.precheck(policy: .ask, destinationExists: nil),
            .askUser
        )
    }

    func testTransferOverwritePlannerOwnsDestinationCheckRequirement() {
        XCTAssertFalse(TransferOverwritePlanner.requiresDestinationCheck(.replace))
        XCTAssertTrue(TransferOverwritePlanner.requiresDestinationCheck(.failIfExists))
        XCTAssertTrue(TransferOverwritePlanner.requiresDestinationCheck(.ask))
    }

    func testOverwriteAskShowsSheetWhenDestinationExists() async throws {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        viewModel.remotePath = "/srv/files"
        let profile = makeProfile()
        try store.saveProfiles([profile])
        try store.seedInitialTrust(for: [profile])
        connectionList.load()
        var config = settings.loadConfig()
        config.transferOverwritePolicy = .ask
        settings.saveConfig(config)

        bridge.directoryListings["/srv/files"] = [
            RemoteFileRecord(name: "existing.txt", path: "/srv/files/existing.txt", isDirectory: false, isSymlink: false, size: 1, modifiedAtSecs: nil, permissions: nil, uid: nil, gid: nil, symlinkTarget: nil, symlinkTargetIsDir: nil)
        ]

        let localFile = baseDirectory.appendingPathComponent("existing.txt")
        try "data".write(to: localFile, atomically: true, encoding: .utf8)

        let uploadTask = Task { @MainActor in
            await viewModel.upload(
                localURL: localFile,
                toRemoteDirectory: nil
            )
        }
        await Task.yield()

        XCTAssertTrue(viewModel.showOverwriteAsk)
        XCTAssertEqual(viewModel.overwriteAskDestination, "/srv/files/existing.txt")
        XCTAssertTrue(bridge.uploaded.isEmpty, "transfer must not run while ask sheet is pending")

        viewModel.cancelOverwriteAsk()
        let accepted = await uploadTask.value
        XCTAssertFalse(accepted)
    }

    func testOverwriteAskProceedsWhenDestinationMissing() async throws {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        viewModel.remotePath = "/srv/files"
        var config = settings.loadConfig()
        config.transferOverwritePolicy = .ask
        settings.saveConfig(config)
        bridge.directoryListings["/srv/files"] = [
            RemoteFileRecord(name: "other.txt", path: "/srv/files/other.txt", isDirectory: false, isSymlink: false, size: 1, modifiedAtSecs: nil, permissions: nil, uid: nil, gid: nil, symlinkTarget: nil, symlinkTargetIsDir: nil)
        ]

        let localFile = baseDirectory.appendingPathComponent("new.txt")
        try "data".write(to: localFile, atomically: true, encoding: .utf8)

        let accepted = await viewModel.upload(
            localURL: localFile,
            toRemoteDirectory: nil
        )

        XCTAssertTrue(accepted)
        XCTAssertFalse(viewModel.showOverwriteAsk)
        XCTAssertEqual(bridge.uploaded.last?.remoteDirectory, "/srv/files")
        XCTAssertEqual(bridge.uploaded.last?.overwritePolicy.rawValue, "failIfExists")
    }

    func testOverwriteAskConfirmationPassesReplacePolicy() async throws {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        viewModel.remotePath = "/srv/files"
        var config = settings.loadConfig()
        config.transferOverwritePolicy = .ask
        settings.saveConfig(config)
        bridge.directoryListings["/srv/files"] = [
            RemoteFileRecord(name: "existing.txt", path: "/srv/files/existing.txt", isDirectory: false, isSymlink: false, size: 1, modifiedAtSecs: nil, permissions: nil, uid: nil, gid: nil, symlinkTarget: nil, symlinkTargetIsDir: nil)
        ]

        let localFile = baseDirectory.appendingPathComponent("existing.txt")
        try "replacement".write(to: localFile, atomically: true, encoding: .utf8)

        let uploadTask = Task { @MainActor in
            await viewModel.upload(localURL: localFile, toRemoteDirectory: nil)
        }
        await Task.yield()
        XCTAssertTrue(viewModel.showOverwriteAsk)

        viewModel.confirmOverwriteAsk()
        let accepted = await uploadTask.value

        XCTAssertTrue(accepted)
        XCTAssertEqual(bridge.uploaded.last?.overwritePolicy.rawValue, "replace")
    }

    func testFailIfExistsPassesFailIfExistsPolicyWhenDestinationIsMissing() async throws {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        viewModel.remotePath = "/srv/files"
        var config = settings.loadConfig()
        config.transferOverwritePolicy = .failIfExists
        settings.saveConfig(config)
        bridge.directoryListings["/srv/files"] = []

        let localFile = baseDirectory.appendingPathComponent("new.txt")
        try "data".write(to: localFile, atomically: true, encoding: .utf8)

        let accepted = await viewModel.upload(
            localURL: localFile,
            toRemoteDirectory: nil
        )

        XCTAssertTrue(accepted)
        XCTAssertEqual(bridge.uploaded.last?.overwritePolicy.rawValue, "failIfExists")
    }

    func testFailIfExistsShowsAskWhenDestinationCheckIsIndeterminate() async throws {
        // Given: failIfExists is configured and the parent directory cannot
        //        be listed, so destination existence is unknown
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        viewModel.remotePath = "/srv/files"
        var config = settings.loadConfig()
        config.transferOverwritePolicy = .failIfExists
        settings.saveConfig(config)

        let localFile = baseDirectory.appendingPathComponent("new.txt")
        try "data".write(to: localFile, atomically: true, encoding: .utf8)

        let uploadTask = Task { @MainActor in
            await viewModel.upload(localURL: localFile, toRemoteDirectory: nil)
        }
        await Task.yield()

        // Then: the user is asked instead of silently failing with an
        //       ambiguous destination conflict.
        XCTAssertTrue(viewModel.showOverwriteAsk)
        XCTAssertEqual(viewModel.overwriteAskDestination, "/srv/files/new.txt")
        XCTAssertTrue(bridge.uploaded.isEmpty)

        viewModel.confirmOverwriteAsk()
        let accepted = await uploadTask.value
        XCTAssertTrue(accepted)
        XCTAssertEqual(bridge.uploaded.last?.overwritePolicy.rawValue, "replace")
    }

    // MARK: - External edit monitoring

    func testRemoteEditSandboxUsesHiddenUserSelectedTempRoot() async throws {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        bridge.downloadFileContents = "downloaded"
        let selectedRoot = baseDirectory.appendingPathComponent("user-selected", isDirectory: true)
        try FileManager.default.createDirectory(at: selectedRoot, withIntermediateDirectories: true)
        var chooserCalls = 0
        let scopedViewModel = makeScopedRemoteEditViewModel(downloadDirectoryChooser: {
            chooserCalls += 1
            return selectedRoot
        })

        await scopedViewModel.openRemoteFile(makeRemoteItem(name: "file.txt", path: "/srv/file.txt"))

        let session = try XCTUnwrap(scopedViewModel.remoteEditSessions.first)
        let expectedRoot = selectedRoot.appendingPathComponent(".DockBridge-open", isDirectory: true)
        XCTAssertTrue(MainViewModel.isURL(session.localURL, sameOrInside: expectedRoot))
        XCTAssertTrue(FileManager.default.fileExists(atPath: session.localURL.path))
        let sessionDirectory = session.localURL.deletingLastPathComponent().deletingLastPathComponent()
        let sessionAttributes = try FileManager.default.attributesOfItem(atPath: sessionDirectory.path)
        let sessionPermissions = try XCTUnwrap(sessionAttributes[.posixPermissions] as? NSNumber)
        XCTAssertEqual(sessionPermissions.intValue & 0o777, 0o700)
        XCTAssertEqual(chooserCalls, 1)
        let download = try XCTUnwrap(bridge.downloaded.first)
        XCTAssertTrue(MainViewModel.isURL(
            URL(fileURLWithPath: download.localDirectory, isDirectory: true),
            sameOrInside: expectedRoot
        ))

        await scopedViewModel.openRemoteFile(makeRemoteItem(name: "second.txt", path: "/srv/second.txt"))

        XCTAssertEqual(chooserCalls, 1)
        XCTAssertEqual(bridge.downloaded.count, 2)
    }

    func testRemoteEditAccessSurvivesDefaultFolderChange() async throws {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        bridge.downloadFileContents = "downloaded"
        let scopedBookmarkService = makeInMemoryBookmarkService()
        let selectedRoot = baseDirectory.appendingPathComponent("initial-user-selected", isDirectory: true)
        try FileManager.default.createDirectory(at: selectedRoot, withIntermediateDirectories: true)
        let scopedViewModel = makeScopedRemoteEditViewModel(
            downloadDirectoryChooser: { selectedRoot },
            bookmarkService: scopedBookmarkService
        )

        await scopedViewModel.openRemoteFile(makeRemoteItem(name: "file.txt", path: "/srv/file.txt"))

        XCTAssertFalse(scopedViewModel.remoteEditSessions.isEmpty)
        let replacementRoot = baseDirectory.appendingPathComponent("replacement-user-selected", isDirectory: true)
        try FileManager.default.createDirectory(at: replacementRoot, withIntermediateDirectories: true)
        var config = settings.loadConfig()
        config.defaultLocalBookmark = try scopedBookmarkService.createBookmark(for: replacementRoot)
        config.defaultLocalPath = replacementRoot.path

        scopedViewModel.applyDefaultLocalConfig(config)

        XCTAssertTrue(scopedBookmarkService.isAccessActive(for: selectedRoot))
        XCTAssertTrue(scopedBookmarkService.isAccessActive(for: replacementRoot))
    }

    func testRemoteEditSandboxIgnoresContainerDefaultBookmark() async throws {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        bridge.downloadFileContents = "downloaded"
        let scopedBookmarkService = makeInMemoryBookmarkService()
        let selectedRoot = baseDirectory.appendingPathComponent("replacement-selected", isDirectory: true)
        try FileManager.default.createDirectory(at: selectedRoot, withIntermediateDirectories: true)
        var chooserCalls = 0
        let scopedViewModel = makeScopedRemoteEditViewModel(
            downloadDirectoryChooser: {
                chooserCalls += 1
                return selectedRoot
            },
            bookmarkService: scopedBookmarkService
        )
        let containerRoot = baseDirectory
            .appendingPathComponent("app-container", isDirectory: true)
            .appendingPathComponent("Downloads", isDirectory: true)
        var config = settings.loadConfig()
        config.defaultLocalBookmark = try scopedBookmarkService.createBookmark(for: containerRoot)
        config.defaultLocalPath = containerRoot.path
        scopedViewModel.applyDefaultLocalConfig(config)

        await scopedViewModel.openRemoteFile(makeRemoteItem(name: "file.txt", path: "/srv/file.txt"))

        XCTAssertEqual(chooserCalls, 1)
        let session = try XCTUnwrap(scopedViewModel.remoteEditSessions.first)
        let expectedRoot = selectedRoot.appendingPathComponent(".DockBridge-open", isDirectory: true)
        XCTAssertTrue(MainViewModel.isURL(session.localURL, sameOrInside: expectedRoot))
    }

    func testRemoteEditSandboxSelectionCancellationDoesNotDownload() async {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        bridge.downloadFileContents = "downloaded"
        var chooserCalls = 0
        let scopedViewModel = makeScopedRemoteEditViewModel(downloadDirectoryChooser: {
            chooserCalls += 1
            return nil
        })

        await scopedViewModel.openRemoteFile(makeRemoteItem(name: "file.txt", path: "/srv/file.txt"))

        XCTAssertEqual(chooserCalls, 1)
        XCTAssertTrue(bridge.downloaded.isEmpty)
        XCTAssertTrue(scopedViewModel.remoteEditSessions.isEmpty)
    }

    func testRemoteEditBeginAccessFailureDoesNotDownload() async {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        bridge.downloadFileContents = "downloaded"
        let failingBookmarkService = makeInMemoryBookmarkService(startAccess: { _ in false })
        let selectedRoot = baseDirectory.appendingPathComponent("denied-user-selected", isDirectory: true)
        let scopedViewModel = makeScopedRemoteEditViewModel(
            downloadDirectoryChooser: { selectedRoot },
            bookmarkService: failingBookmarkService
        )

        await scopedViewModel.openRemoteFile(makeRemoteItem(name: "file.txt", path: "/srv/file.txt"))

        XCTAssertTrue(bridge.downloaded.isEmpty)
        XCTAssertTrue(scopedViewModel.remoteEditSessions.isEmpty)
        XCTAssertEqual(
            scopedViewModel.errorMessage,
            SecurityScopedBookmarkError.accessDenied.localizedDescription
        )
    }

    func testRemoteEditAccessReleasedWhenSessionStops() async throws {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        bridge.downloadFileContents = "downloaded"
        let scopedBookmarkService = makeInMemoryBookmarkService()
        let selectedRoot = baseDirectory.appendingPathComponent("release-user-selected", isDirectory: true)
        try FileManager.default.createDirectory(at: selectedRoot, withIntermediateDirectories: true)
        let scopedViewModel = makeScopedRemoteEditViewModel(
            downloadDirectoryChooser: { selectedRoot },
            bookmarkService: scopedBookmarkService
        )

        await scopedViewModel.openRemoteFile(makeRemoteItem(name: "file.txt", path: "/srv/file.txt"))

        let session = try XCTUnwrap(scopedViewModel.remoteEditSessions.first)
        XCTAssertEqual(scopedBookmarkService.accessCount(for: selectedRoot), 2)

        scopedViewModel.stopRemoteEditSession(session)

        XCTAssertEqual(scopedBookmarkService.accessCount(for: selectedRoot), 1)
    }

    func testRemoteEditAccessReleasedAfterSessionDirectoryDeletion() async throws {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        bridge.downloadFileContents = "downloaded"
        let releaseProbe = SecurityScopeReleaseProbe()
        let selectedRoot = baseDirectory.appendingPathComponent("ordered-release-user-selected", isDirectory: true)
        try FileManager.default.createDirectory(at: selectedRoot, withIntermediateDirectories: true)
        let scopedBookmarkService = SecurityScopedBookmarkService(
            startAccess: { _ in true },
            stopAccess: { url in
                releaseProbe.recordStop(for: url, expectedRoot: selectedRoot)
            },
            createBookmarkData: { url, _ in try JSONEncoder().encode(url) },
            resolveBookmarkData: { data in (try JSONDecoder().decode(URL.self, from: data), false) }
        )
        let scopedViewModel = makeScopedRemoteEditViewModel(
            downloadDirectoryChooser: { selectedRoot },
            bookmarkService: scopedBookmarkService
        )

        await scopedViewModel.openRemoteFile(makeRemoteItem(name: "file.txt", path: "/srv/file.txt"))

        let session = try XCTUnwrap(scopedViewModel.remoteEditSessions.first)
        let sessionDirectory = session.localURL.deletingLastPathComponent().deletingLastPathComponent()
        releaseProbe.setSessionDirectoryPath(sessionDirectory.path)
        let replacementRoot = baseDirectory.appendingPathComponent("ordered-release-replacement", isDirectory: true)
        try FileManager.default.createDirectory(at: replacementRoot, withIntermediateDirectories: true)
        var config = settings.loadConfig()
        config.defaultLocalBookmark = try scopedBookmarkService.createBookmark(for: replacementRoot)
        config.defaultLocalPath = replacementRoot.path
        scopedViewModel.applyDefaultLocalConfig(config)

        scopedViewModel.stopRemoteEditSession(session)

        XCTAssertFalse(FileManager.default.fileExists(atPath: sessionDirectory.path))
        XCTAssertEqual(releaseProbe.sessionDirectoryExistedAtRelease, false)
        XCTAssertEqual(scopedBookmarkService.accessCount(for: selectedRoot), 0)
    }

    func testRemoteEditAccessReleasedOnViewModelDeinit() async throws {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        bridge.downloadFileContents = "downloaded"
        let scopedBookmarkService = makeInMemoryBookmarkService()
        let selectedRoot = baseDirectory.appendingPathComponent("deinit-user-selected", isDirectory: true)
        try FileManager.default.createDirectory(at: selectedRoot, withIntermediateDirectories: true)
        var scopedViewModel: MainViewModel? = makeScopedRemoteEditViewModel(
            downloadDirectoryChooser: { selectedRoot },
            bookmarkService: scopedBookmarkService
        )
        weak var weakViewModel = scopedViewModel

        await scopedViewModel?.openRemoteFile(makeRemoteItem(name: "file.txt", path: "/srv/file.txt"))

        XCTAssertEqual(scopedBookmarkService.accessCount(for: selectedRoot), 2)

        scopedViewModel = nil
        for _ in 0..<10 where weakViewModel != nil {
            await Task.yield()
        }

        XCTAssertNil(weakViewModel)
        XCTAssertEqual(scopedBookmarkService.accessCount(for: selectedRoot), 0)
    }

    func testRemoteEditNonSandboxUsesFallbackTempRootWithoutPicker() async throws {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        bridge.downloadFileContents = "downloaded"
        var chooserCalls = 0
        let unsandboxedViewModel = MainViewModel(
            settings: settings,
            bookmarkService: makeInMemoryBookmarkService(),
            pathBookmarkStore: pathBookmarkStore,
            bridge: bridge,
            connectionList: connectionList,
            transferQueue: transferQueue,
            openFileOperation: { _ in true },
            downloadDirectoryChooser: {
                chooserCalls += 1
                return nil
            },
            isSandboxed: false,
            containerHomeURL: baseDirectory.appendingPathComponent("app-container", isDirectory: true)
        )

        await unsandboxedViewModel.openRemoteFile(makeRemoteItem(name: "file.txt", path: "/srv/file.txt"))

        XCTAssertEqual(chooserCalls, 0)
        let session = try XCTUnwrap(unsandboxedViewModel.remoteEditSessions.first)
        let expectedRoot = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("DockBridge-open", isDirectory: true)
        XCTAssertTrue(MainViewModel.isURL(session.localURL, sameOrInside: expectedRoot))
        unsandboxedViewModel.stopRemoteEditSession(session)
    }

    func testRemoteEditRefusesSymbolicLinkTempRoot() async throws {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        bridge.downloadFileContents = "downloaded"
        let targetRoot = baseDirectory.appendingPathComponent("symlink-target", isDirectory: true)
        try FileManager.default.createDirectory(at: targetRoot, withIntermediateDirectories: true)
        let symlinkRoot = baseDirectory.appendingPathComponent("symlinked-remote-edit-root", isDirectory: true)
        try FileManager.default.createSymbolicLink(
            atPath: symlinkRoot.path,
            withDestinationPath: targetRoot.path
        )
        let symlinkedViewModel = MainViewModel(
            settings: settings,
            bookmarkService: makeInMemoryBookmarkService(),
            pathBookmarkStore: pathBookmarkStore,
            bridge: bridge,
            connectionList: connectionList,
            transferQueue: transferQueue,
            remoteEditTempRoot: symlinkRoot,
            openFileOperation: { _ in true },
            isSandboxed: false,
            containerHomeURL: baseDirectory.appendingPathComponent("app-container", isDirectory: true)
        )

        await symlinkedViewModel.openRemoteFile(makeRemoteItem(name: "file.txt", path: "/srv/file.txt"))

        XCTAssertTrue(bridge.downloaded.isEmpty)
        XCTAssertTrue(symlinkedViewModel.remoteEditSessions.isEmpty)
        XCTAssertEqual(
            symlinkedViewModel.errorMessage,
            String(localized: "The external edit temporary folder is a symbolic link. Remove it and try again.")
        )
    }

    func testRemoteEditErrorPropagatesFromStoreToViewModel() async {
        let item = makeRemoteItem(name: "file.txt", path: "/srv/file.txt")

        await viewModel.openRemoteFile(item)

        XCTAssertEqual(viewModel.errorMessage, String(localized: "Not connected to a remote host."))
        XCTAssertTrue(viewModel.remoteEditSessions.isEmpty)
    }

    func testRemoteEditSessionStateChangeForwardsObjectWillChange() async throws {
        _ = try await makeTrackedRemoteEditFile()
        var notificationCount = 0
        let subscription = viewModel.objectWillChange.sink { _ in
            notificationCount += 1
        }
        bridge.connectionStatus = .disconnected

        await viewModel.checkRemoteEditSessions()

        XCTAssertEqual(viewModel.remoteEditSessions.first?.state, .waitingForConnection)
        XCTAssertGreaterThan(notificationCount, 0)
        subscription.cancel()
    }

    func testRemoteEditDownloadFailureRemovesTemporarySessionDirectory() async throws {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        bridge.downloadFails = true
        let item = makeRemoteItem(name: "file.txt", path: "/srv/file.txt")

        await viewModel.openRemoteFile(item)

        XCTAssertTrue(viewModel.remoteEditSessions.isEmpty)
        XCTAssertNotNil(viewModel.errorMessage)
        let leftovers = try FileManager.default.contentsOfDirectory(atPath: remoteEditTempRoot.path)
        XCTAssertTrue(leftovers.isEmpty)
    }

    func testRemoteEditOpenFailureRemovesTemporarySessionDirectory() async throws {
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        bridge.downloadFileContents = "downloaded"
        let failingOpenViewModel = MainViewModel(
            settings: settings,
            bookmarkService: bookmarkService,
            pathBookmarkStore: pathBookmarkStore,
            bridge: bridge,
            connectionList: connectionList,
            transferQueue: transferQueue,
            remoteEditTempRoot: remoteEditTempRoot,
            openFileOperation: { _ in false }
        )
        let item = makeRemoteItem(name: "file.txt", path: "/srv/file.txt")

        await failingOpenViewModel.openRemoteFile(item)

        XCTAssertTrue(failingOpenViewModel.remoteEditSessions.isEmpty)
        XCTAssertNotNil(failingOpenViewModel.errorMessage)
        let leftovers = try FileManager.default.contentsOfDirectory(atPath: remoteEditTempRoot.path)
        XCTAssertTrue(leftovers.isEmpty)
    }

    func testRemoteEditChangeUploadsWithReplaceAndReturnsToWatching() async throws {
        let tracked = try await makeTrackedRemoteEditFile()
        try "changed".write(to: tracked.file, atomically: true, encoding: .utf8)

        await viewModel.checkRemoteEditSessions()

        XCTAssertEqual(bridge.uploaded.count, 1)
        XCTAssertEqual(bridge.uploaded[0].localPath, tracked.file.path)
        XCTAssertEqual(bridge.uploaded[0].remoteDirectory, "/srv")
        XCTAssertEqual(bridge.uploaded[0].overwritePolicy, .replace)
        XCTAssertEqual(viewModel.remoteEditSessions.first?.state, .watching)
        XCTAssertFalse(
            FileManager.default.fileExists(
                atPath: tracked.file.deletingLastPathComponent()
                    .deletingLastPathComponent()
                    .appendingPathComponent(".dockbridge-unsynced").path
            )
        )
    }

    func testRemoteEditSameSizeAndModificationTimeContentChangeUploads() async throws {
        let tracked = try await makeTrackedRemoteEditFile(contents: "aaaa")
        let originalAttributes = try FileManager.default.attributesOfItem(atPath: tracked.file.path)
        let originalModifiedAt = try XCTUnwrap(originalAttributes[.modificationDate] as? Date)
        let originalIdentifier = try XCTUnwrap(
            (originalAttributes[.systemFileNumber] as? NSNumber)?.stringValue
        )
        let fileHandle = try FileHandle(forWritingTo: tracked.file)
        try fileHandle.write(contentsOf: Data("aaab".utf8))
        try fileHandle.close()
        try FileManager.default.setAttributes(
            [.modificationDate: originalModifiedAt],
            ofItemAtPath: tracked.file.path
        )
        let updatedAttributes = try FileManager.default.attributesOfItem(atPath: tracked.file.path)
        let updatedModifiedAt = try XCTUnwrap(updatedAttributes[.modificationDate] as? Date)
        XCTAssertEqual(
            (updatedAttributes[.systemFileNumber] as? NSNumber)?.stringValue,
            originalIdentifier
        )
        XCTAssertEqual((updatedAttributes[.size] as? NSNumber)?.intValue, 4)
        XCTAssertEqual(
            updatedModifiedAt.timeIntervalSince1970,
            originalModifiedAt.timeIntervalSince1970,
            accuracy: 0.000001
        )

        await viewModel.checkRemoteEditSessions()

        XCTAssertEqual(bridge.uploaded.count, 1)
        XCTAssertEqual(viewModel.remoteEditSessions.first?.state, .watching)
    }

    func testRemoteEditMetadataOnlyTouchDoesNotUpload() async throws {
        let tracked = try await makeTrackedRemoteEditFile(contents: "aaaa")
        try FileManager.default.setAttributes(
            [.modificationDate: Date().addingTimeInterval(60)],
            ofItemAtPath: tracked.file.path
        )

        await viewModel.checkRemoteEditSessions()
        await viewModel.checkRemoteEditSessions()

        XCTAssertTrue(bridge.uploaded.isEmpty)
        XCTAssertEqual(viewModel.remoteEditSessions.first?.state, .watching)
    }

    func testRemoteEditChangeDuringUploadDoesNotMarkPreUploadSnapshotSynced() async throws {
        let tracked = try await makeTrackedRemoteEditFile(contents: "0000")
        bridge.onUpload = {
            try? "bbbb".write(to: tracked.file, atomically: true, encoding: .utf8)
        }
        try "aaaa".write(to: tracked.file, atomically: true, encoding: .utf8)

        await viewModel.checkRemoteEditSessions()

        XCTAssertEqual(bridge.uploaded.count, 1)

        bridge.onUpload = nil
        try "aaaa".write(to: tracked.file, atomically: true, encoding: .utf8)
        await viewModel.checkRemoteEditSessions()

        XCTAssertEqual(bridge.uploaded.count, 2)
        XCTAssertEqual(viewModel.remoteEditSessions.first?.state, .watching)
    }

    func testRemoteEditUploadFailureStopsAutomaticRetriesAndManualRetrySucceeds() async throws {
        let tracked = try await makeTrackedRemoteEditFile()
        bridge.uploadFails = true
        try "changed".write(to: tracked.file, atomically: true, encoding: .utf8)

        await viewModel.checkRemoteEditSessions()

        XCTAssertEqual(bridge.uploaded.count, 1)
        guard case .uploadFailed = viewModel.remoteEditSessions.first?.state else {
            return XCTFail("Expected the session to require an explicit retry")
        }
        XCTAssertTrue(FileManager.default.fileExists(atPath: tracked.file.path))
        XCTAssertTrue(
            FileManager.default.fileExists(
                atPath: tracked.file.deletingLastPathComponent()
                    .deletingLastPathComponent()
                    .appendingPathComponent(".dockbridge-unsynced").path
            )
        )

        await viewModel.checkRemoteEditSessions()
        XCTAssertEqual(bridge.uploaded.count, 1, "failed uploads must not retry every poll")

        bridge.uploadFails = false
        await viewModel.retryRemoteEditSession(id: tracked.session.id)

        XCTAssertEqual(bridge.uploaded.count, 2)
        XCTAssertEqual(viewModel.remoteEditSessions.first?.state, .watching)
        XCTAssertFalse(
            FileManager.default.fileExists(
                atPath: tracked.file.deletingLastPathComponent()
                    .deletingLastPathComponent()
                    .appendingPathComponent(".dockbridge-unsynced").path
            )
        )
    }

    func testMissingRemoteEditFileKeepsSessionUntilAtomicReplacementAppears() async throws {
        let tracked = try await makeTrackedRemoteEditFile()
        let directory = tracked.file.deletingLastPathComponent()
        try FileManager.default.removeItem(at: tracked.file)

        await viewModel.checkRemoteEditSessions()

        XCTAssertEqual(viewModel.remoteEditSessions.count, 1)
        XCTAssertEqual(viewModel.remoteEditSessions.first?.state, .fileMissing)
        XCTAssertTrue(FileManager.default.fileExists(atPath: directory.path))
        XCTAssertTrue(bridge.uploaded.isEmpty)

        try "atomic replacement".write(to: tracked.file, atomically: true, encoding: .utf8)
        await viewModel.checkRemoteEditSessions()

        XCTAssertEqual(bridge.uploaded.count, 1)
        XCTAssertEqual(viewModel.remoteEditSessions.first?.state, .watching)
    }

    func testEndpointIdentityNormalizationIsCaseInsensitive() {
        // Issue #839 F22: assert concrete canonical strings and distinct endpoints.
        XCTAssertEqual(
            MainViewModel.normalizedEndpointIdentity("User@Example.COM: 22"),
            "user@example.com:22"
        )
        XCTAssertEqual(
            MainViewModel.normalizedEndpointIdentity("user@example.com:22"),
            "user@example.com:22"
        )
        XCTAssertNotEqual(
            MainViewModel.normalizedEndpointIdentity("alice@example.com:22"),
            MainViewModel.normalizedEndpointIdentity("bob@example.com:22")
        )
        XCTAssertNotEqual(
            MainViewModel.normalizedEndpointIdentity("user@example.com:22"),
            MainViewModel.normalizedEndpointIdentity("user@example.com:2222")
        )
    }

    func testEndpointIdentityNormalizesIPv6EquivalentForms() {
        // `::1` and its fully expanded form must map to the exact same canonical string.
        XCTAssertEqual(
            MainViewModel.normalizedEndpointIdentity("alice@[::1]:2222"),
            "alice@[::1]:2222"
        )
        XCTAssertEqual(
            MainViewModel.normalizedEndpointIdentity("alice@[0:0:0:0:0:0:0:1]:2222"),
            "alice@[::1]:2222"
        )
        XCTAssertEqual(
            MainViewModel.normalizedEndpointIdentity("alice@[2001:0db8:0000:0000:0000:0000:0000:0001]:22"),
            "alice@[2001:db8::1]:22"
        )
        XCTAssertNotEqual(
            MainViewModel.normalizedEndpointIdentity("alice@[::1]:2222"),
            MainViewModel.normalizedEndpointIdentity("alice@[::2]:2222")
        )
    }

    func testRemoteEditSessionDoesNotTransferWhenEndpointChanges() async throws {
        let tracked = try await makeTrackedRemoteEditFile()
        let originalEndpoint = try XCTUnwrap(
            bridge.connectionStatus.endpointLabel,
            "expected a connected endpoint from makeTrackedRemoteEditFile"
        )
        try "changed".write(to: tracked.file, atomically: true, encoding: .utf8)
        // Change the actual connected endpoint (host/port/username), as the
        // app now identifies pending external edits by real endpoint (#569).
        bridge.connectionStatus = .connected(endpoint: "other@example.com:22")

        await viewModel.checkRemoteEditSessions()

        XCTAssertTrue(bridge.uploaded.isEmpty)
        XCTAssertEqual(viewModel.remoteEditSessions.first?.state, .waitingForConnection)

        bridge.connectionStatus = .connected(endpoint: originalEndpoint)
        await viewModel.checkRemoteEditSessions()

        XCTAssertEqual(bridge.uploaded.count, 1)
        XCTAssertEqual(viewModel.remoteEditSessions.first?.state, .watching)
    }

    func testStoppingCleanRemoteEditDeletesOnlyItsDedicatedDirectory() async throws {
        // Issue #839 F16: create a sibling edit directory and verify it survives.
        let tracked = try await makeTrackedRemoteEditFile(remotePath: "/srv/target.txt")
        let sibling = try await makeTrackedRemoteEditFile(remotePath: "/srv/sibling.txt")
        let directory = tracked.file.deletingLastPathComponent()
        let siblingDirectory = sibling.file.deletingLastPathComponent()

        viewModel.stopRemoteEditSession(tracked.session)

        XCTAssertEqual(viewModel.remoteEditSessions.map(\.id), [sibling.session.id])
        XCTAssertFalse(FileManager.default.fileExists(atPath: directory.path))
        XCTAssertTrue(FileManager.default.fileExists(atPath: siblingDirectory.path))
        XCTAssertTrue(FileManager.default.fileExists(atPath: sibling.file.path))
    }

    func testStoppingDirtyRemoteEditPreservesRecoverableLocalCopy() async throws {
        let tracked = try await makeTrackedRemoteEditFile()
        let sessionDirectory = tracked.file.deletingLastPathComponent()
            .deletingLastPathComponent()
        try "unsynced".write(to: tracked.file, atomically: true, encoding: .utf8)

        viewModel.stopRemoteEditSession(tracked.session)

        XCTAssertTrue(viewModel.remoteEditSessions.isEmpty)
        XCTAssertTrue(FileManager.default.fileExists(atPath: tracked.file.path))
        XCTAssertTrue(
            FileManager.default.fileExists(
                atPath: sessionDirectory.appendingPathComponent(".dockbridge-unsynced").path
            )
        )
        XCTAssertTrue(viewModel.errorMessage?.contains(tracked.file.path) == true)
    }

    func testCleanupDeletesCleanLeftoversButPreservesUnsyncedEdits() async throws {
        let clean = try await makeTrackedRemoteEditFile(remotePath: "/srv/clean.txt")
        let dirty = try await makeTrackedRemoteEditFile(remotePath: "/srv/dirty.txt")
        let cleanDirectory = clean.file.deletingLastPathComponent()
            .deletingLastPathComponent()
        let dirtyDirectory = dirty.file.deletingLastPathComponent()
            .deletingLastPathComponent()
        // Simulate an app termination before the one-second poll has had a
        // chance to create the explicit unsynced marker.
        try "changed before polling".write(
            to: dirty.file,
            atomically: true,
            encoding: .utf8
        )
        let recoveryViewModel = MainViewModel(
            settings: settings,
            bookmarkService: bookmarkService,
            pathBookmarkStore: pathBookmarkStore,
            bridge: bridge,
            connectionList: connectionList,
            transferQueue: transferQueue,
            remoteEditTempRoot: remoteEditTempRoot,
            openFileOperation: { _ in true }
        )

        recoveryViewModel.cleanupRemoteOpenTemp()

        XCTAssertFalse(FileManager.default.fileExists(atPath: cleanDirectory.path))
        XCTAssertTrue(FileManager.default.fileExists(atPath: dirtyDirectory.path))
        XCTAssertEqual(
            recoveryViewModel.errorMessage,
            String(
                format: String(localized: "Preserved %lld unsynced external edit(s) in %@."),
                Int64(1),
                remoteEditTempRoot.path
            )
        )
    }

    // MARK: - Legacy session compatibility

    func testCleanupRefusesSymbolicLinkTempRoot() throws {
        let targetRoot = baseDirectory.appendingPathComponent("cleanup-symlink-target", isDirectory: true)
        try FileManager.default.createDirectory(at: targetRoot, withIntermediateDirectories: true)
        let protectedFile = targetRoot.appendingPathComponent("important.txt")
        try "keep".write(to: protectedFile, atomically: true, encoding: .utf8)
        let symlinkRoot = baseDirectory.appendingPathComponent("cleanup-symlink-root", isDirectory: true)
        try FileManager.default.createSymbolicLink(
            atPath: symlinkRoot.path,
            withDestinationPath: targetRoot.path
        )
        let editStore = RemoteEditSessionStore(
            bridge: bridge,
            remoteEditTempRoot: symlinkRoot,
            openFileOperation: { _ in true }
        )

        editStore.cleanupRemoteOpenTemp()

        XCTAssertTrue(FileManager.default.fileExists(atPath: protectedFile.path))
        XCTAssertEqual(
            editStore.errorMessage,
            String(localized: "The external edit temporary folder is a symbolic link. Remove it and try again.")
        )
    }

    func testCleanupScansResolvedAndFallbackTempRoots() throws {
        let currentRoot = baseDirectory.appendingPathComponent("current-remote-edits", isDirectory: true)
        let legacyDirectory = remoteEditTempRoot
            .appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(
            at: legacyDirectory,
            withIntermediateDirectories: true
        )
        let legacyFile = legacyDirectory.appendingPathComponent("config.txt")
        try "clean".write(to: legacyFile, atomically: true, encoding: .utf8)
        let attributes = try FileManager.default.attributesOfItem(atPath: legacyFile.path)
        let snapshot = MainViewModel.RemoteEditFileSnapshot(
            modifiedAt: attributes[.modificationDate] as? Date,
            size: (attributes[.size] as? NSNumber)?.intValue,
            fileIdentifier: (attributes[.systemFileNumber] as? NSNumber)?.stringValue
        )
        let metadata = MainViewModel.RemoteEditRecoveryMetadata(
            remotePath: "/srv/config.txt",
            connectionIdentity: "endpoint:user@example.com:22",
            localFileName: "config.txt",
            lastUploadedSnapshot: snapshot
        )
        try JSONEncoder().encode(metadata).write(
            to: legacyDirectory.appendingPathComponent(".dockbridge-session.json")
        )
        let editStore = RemoteEditSessionStore(
            bridge: bridge,
            remoteEditTempRoot: remoteEditTempRoot,
            openFileOperation: { _ in true }
        )
        var resolverModes: [Bool] = []
        editStore.remoteEditTempRootResolver = { interactive in
            resolverModes.append(interactive)
            return currentRoot
        }

        editStore.cleanupRemoteOpenTemp()

        XCTAssertEqual(resolverModes, [false])
        XCTAssertFalse(FileManager.default.fileExists(atPath: legacyDirectory.path))
    }

    func testCleanupPreservesLegacySessionWithoutContentDirectory() throws {
        // A session created before the `content` subdirectory existed stored
        // the file directly under the session directory. Cleanup must not
        // delete it just because the new layout is absent (#567).
        let legacyDirectory = remoteEditTempRoot
            .appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(
            at: legacyDirectory,
            withIntermediateDirectories: true
        )
        let legacyFile = legacyDirectory.appendingPathComponent("config.txt")
        try "changed".write(to: legacyFile, atomically: true, encoding: .utf8)
        let snapshot = MainViewModel.RemoteEditFileSnapshot(
            modifiedAt: Date(),
            size: 7,
            fileIdentifier: "1"
        )
        let metadata = MainViewModel.RemoteEditRecoveryMetadata(
            remotePath: "/srv/config.txt",
            connectionIdentity: "endpoint:user@example.com:22",
            localFileName: "config.txt",
            lastUploadedSnapshot: snapshot
        )
        let data = try JSONEncoder().encode(metadata)
        try data.write(to: legacyDirectory.appendingPathComponent(".dockbridge-session.json"))

        let recoveryViewModel = MainViewModel(
            settings: settings,
            bookmarkService: bookmarkService,
            pathBookmarkStore: pathBookmarkStore,
            bridge: bridge,
            connectionList: connectionList,
            transferQueue: transferQueue,
            remoteEditTempRoot: remoteEditTempRoot,
            openFileOperation: { _ in true }
        )

        recoveryViewModel.cleanupRemoteOpenTemp()

        XCTAssertTrue(
            FileManager.default.fileExists(atPath: legacyDirectory.path),
            "legacy session with an unsynced snapshot must be preserved"
        )
    }

    func testCleanupDeletesCleanLegacySnapshotWithoutStatusChangeTime() throws {
        let legacyDirectory = remoteEditTempRoot
            .appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(
            at: legacyDirectory,
            withIntermediateDirectories: true
        )
        let legacyFile = legacyDirectory.appendingPathComponent("config.txt")
        try "clean".write(to: legacyFile, atomically: true, encoding: .utf8)
        let attributes = try FileManager.default.attributesOfItem(atPath: legacyFile.path)
        let snapshot = MainViewModel.RemoteEditFileSnapshot(
            modifiedAt: attributes[.modificationDate] as? Date,
            size: (attributes[.size] as? NSNumber)?.intValue,
            fileIdentifier: (attributes[.systemFileNumber] as? NSNumber)?.stringValue
        )
        let metadata = MainViewModel.RemoteEditRecoveryMetadata(
            remotePath: "/srv/config.txt",
            connectionIdentity: "endpoint:user@example.com:22",
            localFileName: "config.txt",
            lastUploadedSnapshot: snapshot
        )
        try JSONEncoder().encode(metadata).write(
            to: legacyDirectory.appendingPathComponent(".dockbridge-session.json")
        )

        let recoveryViewModel = MainViewModel(
            settings: settings,
            bookmarkService: bookmarkService,
            pathBookmarkStore: pathBookmarkStore,
            bridge: bridge,
            connectionList: connectionList,
            transferQueue: transferQueue,
            remoteEditTempRoot: remoteEditTempRoot,
            openFileOperation: { _ in true }
        )

        recoveryViewModel.cleanupRemoteOpenTemp()

        XCTAssertFalse(FileManager.default.fileExists(atPath: legacyDirectory.path))
    }

    func testCleanupPreservesLegacySnapshotWhenSameMetadataContentChanged() throws {
        let legacyDirectory = remoteEditTempRoot
            .appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(
            at: legacyDirectory,
            withIntermediateDirectories: true
        )
        let legacyFile = legacyDirectory.appendingPathComponent("config.txt")
        try "aaaa".write(to: legacyFile, atomically: true, encoding: .utf8)
        let originalAttributes = try FileManager.default.attributesOfItem(atPath: legacyFile.path)
        let originalModifiedAt = try XCTUnwrap(originalAttributes[.modificationDate] as? Date)
        let snapshot = MainViewModel.RemoteEditFileSnapshot(
            modifiedAt: originalModifiedAt,
            size: (originalAttributes[.size] as? NSNumber)?.intValue,
            fileIdentifier: (originalAttributes[.systemFileNumber] as? NSNumber)?.stringValue
        )
        let metadata = MainViewModel.RemoteEditRecoveryMetadata(
            remotePath: "/srv/config.txt",
            connectionIdentity: "endpoint:user@example.com:22",
            localFileName: "config.txt",
            lastUploadedSnapshot: snapshot
        )
        try JSONEncoder().encode(metadata).write(
            to: legacyDirectory.appendingPathComponent(".dockbridge-session.json")
        )
        let fileHandle = try FileHandle(forWritingTo: legacyFile)
        try fileHandle.write(contentsOf: Data("bbbb".utf8))
        try fileHandle.close()
        try FileManager.default.setAttributes(
            [.modificationDate: originalModifiedAt],
            ofItemAtPath: legacyFile.path
        )

        let recoveryViewModel = MainViewModel(
            settings: settings,
            bookmarkService: bookmarkService,
            pathBookmarkStore: pathBookmarkStore,
            bridge: bridge,
            connectionList: connectionList,
            transferQueue: transferQueue,
            remoteEditTempRoot: remoteEditTempRoot,
            openFileOperation: { _ in true }
        )

        recoveryViewModel.cleanupRemoteOpenTemp()

        XCTAssertTrue(FileManager.default.fileExists(atPath: legacyDirectory.path))
    }

    func testCleanupPreservesLegacySessionWhenFileIsMissing() throws {
        // A legacy session whose local file was deleted (or never downloaded)
        // must still be preserved: deleting the directory would lose the
        // recovery metadata the user may still need (#567).
        let legacyDirectory = remoteEditTempRoot
            .appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(
            at: legacyDirectory,
            withIntermediateDirectories: true
        )
        let snapshot = MainViewModel.RemoteEditFileSnapshot(
            modifiedAt: Date(),
            size: 7,
            fileIdentifier: "1"
        )
        let metadata = MainViewModel.RemoteEditRecoveryMetadata(
            remotePath: "/srv/config.txt",
            connectionIdentity: "endpoint:user@example.com:22",
            localFileName: "config.txt",
            lastUploadedSnapshot: snapshot
        )
        try JSONEncoder().encode(metadata).write(
            to: legacyDirectory.appendingPathComponent(".dockbridge-session.json")
        )

        let recoveryViewModel = MainViewModel(
            settings: settings,
            bookmarkService: bookmarkService,
            pathBookmarkStore: pathBookmarkStore,
            bridge: bridge,
            connectionList: connectionList,
            transferQueue: transferQueue,
            remoteEditTempRoot: remoteEditTempRoot,
            openFileOperation: { _ in true }
        )

        recoveryViewModel.cleanupRemoteOpenTemp()

        XCTAssertTrue(
            FileManager.default.fileExists(atPath: legacyDirectory.path),
            "legacy session with a missing local file must be preserved"
        )
    }

    // MARK: - Path restoration

    func testConnectionRestoreReusesSavedRemoteListing() async throws {
        var profile = makeProfile(name: "Connected")
        profile.initialRemotePath = "/srv/saved"
        try store.saveProfiles([profile])
        connectionList.load()
        let savedItem = makeRemoteItem(name: "saved.txt", path: "/srv/saved/saved.txt")
        bridge.connectionStatus = .connected(endpoint: profile.endpointLabel)
        bridge.connectedProfileID = profile.id
        bridge.initialRemoteDirectory = "/"
        bridge.directoryListings["/"] = []
        bridge.directoryListings["/srv/saved"] = [savedItem]

        await viewModel.onConnectionChanged(isConnected: true)

        XCTAssertEqual(viewModel.remotePath, "/srv/saved")
        XCTAssertEqual(bridge.listedDirectories, ["/srv/saved"])
        XCTAssertEqual(viewModel.remoteItems.map(\.path), [savedItem.path])
    }

    func testConnectionRestoreFallsBackWhenSavedRemotePathIsMissing() async throws {
        var profile = makeProfile(name: "Connected")
        profile.initialRemotePath = "/srv/missing"
        try store.saveProfiles([profile])
        connectionList.load()
        bridge.connectionStatus = .connected(endpoint: profile.endpointLabel)
        bridge.connectedProfileID = profile.id
        bridge.initialRemoteDirectory = "/"
        bridge.directoryListings["/"] = []

        await viewModel.onConnectionChanged(isConnected: true)

        XCTAssertEqual(viewModel.remotePath, "/")
        XCTAssertEqual(bridge.listedDirectories, ["/srv/missing", "/"])
    }

    func testConnectionRestoreSchedulesSingleLocalReload() async throws {
        let targetDirectory = baseDirectory.appendingPathComponent("restored-local", isDirectory: true)
        try FileManager.default.createDirectory(at: targetDirectory, withIntermediateDirectories: true)
        try "contents".write(
            to: targetDirectory.appendingPathComponent("restored.txt"),
            atomically: true,
            encoding: .utf8
        )
        var profile = makeProfile(name: "Connected")
        profile.initialLocalPath = targetDirectory.path
        try store.saveProfiles([profile])
        connectionList.load()
        bridge.connectionStatus = .connected(endpoint: profile.endpointLabel)
        bridge.connectedProfileID = profile.id
        bridge.initialRemoteDirectory = "/"
        bridge.directoryListings["/"] = []
        let probe = LocalListingProbe()
        let localViewModel = makeLocalListingProbeViewModel(probe: probe)
        let generationBeforeConnect = localViewModel.localReloadGenerationForTesting
        let loaded = expectation(description: "Restored local items loaded")
        let subscription = localViewModel.$localItems
            .dropFirst()
            .first(where: { !$0.isEmpty })
            .sink { _ in loaded.fulfill() }

        await localViewModel.onConnectionChanged(isConnected: true)

        XCTAssertEqual(localViewModel.localReloadGenerationForTesting, generationBeforeConnect + 1)
        await fulfillment(of: [loaded], timeout: 2)
        subscription.cancel()
        XCTAssertEqual(probe.entryCount, 1)
        XCTAssertEqual(localViewModel.localItems.map(\.name), ["restored.txt"])
    }

    // MARK: - Path saving on disconnect

    func testDisconnectSavesCurrentPathsToConnectedProfile() async throws {
        let connectedProfile = makeProfile(name: "Connected")
        let selectedProfile = makeProfile(name: "Selected")
        try store.saveProfiles([connectedProfile, selectedProfile])
        try store.seedInitialTrust(for: [connectedProfile, selectedProfile])
        connectionList.load()
        connectionList.selectedProfileID = selectedProfile.id

        bridge.connectionStatus = .connected(endpoint: connectedProfile.endpointLabel)
        bridge.connectedProfileID = connectedProfile.id
        bridge.initialRemoteDirectory = "/"
        bridge.directoryListings["/"] = []
        await viewModel.onConnectionChanged(isConnected: true)

        viewModel.remotePath = "/srv/current"
        viewModel.localPath = baseDirectory

        bridge.connectionStatus = .disconnected
        bridge.connectedProfileID = nil
        bridge.lastDisconnectReason = "session closed"
        await viewModel.onConnectionChanged(isConnected: false)

        let profiles = try store.loadProfiles()
        let savedConnectedProfile = try XCTUnwrap(profiles.first { $0.id == connectedProfile.id })
        let unchangedSelectedProfile = try XCTUnwrap(profiles.first { $0.id == selectedProfile.id })
        XCTAssertEqual(savedConnectedProfile.lastRemotePath, "/srv/current")
        XCTAssertEqual(savedConnectedProfile.lastLocalPath, baseDirectory.path)
        XCTAssertNil(unchangedSelectedProfile.lastRemotePath)
        XCTAssertNil(unchangedSelectedProfile.lastLocalPath)
    }

    // MARK: - Transfer queue speed sampling

    func testTransferQueueComputesBytesPerSecond() async throws {
        // Issue #839 F12: drive speed sampling with an injectable clock instead of Task.sleep.
        bridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        var currentTime = Date(timeIntervalSince1970: 1_000)
        let deterministicQueue = TransferQueueViewModel(
            bridge: bridge,
            settings: settings,
            now: { currentTime }
        )

        let task = TransferTaskRecord(
            id: 1,
            sessionId: 1,
            direction: .upload,
            localPath: "/local/a.bin",
            remotePath: "/remote/a.bin",
            status: .inProgress,
            bytesTransferred: 0,
            totalBytes: 10_000
        )

        // First refresh seeds the sample (no speed yet).
        bridge.setTransferTasks([task])
        await deterministicQueue.refresh()
        XCTAssertNil(deterministicQueue.bytesPerSecond(for: task))

        // Refresh within 1.0s does not compute speed yet.
        currentTime = currentTime.addingTimeInterval(0.5)
        var progressed = task
        progressed.bytesTransferred = 1_000
        bridge.setTransferTasks([progressed])
        await deterministicQueue.refresh()
        XCTAssertNil(deterministicQueue.bytesPerSecond(for: progressed))

        // Advancing past 1.0s computes exact bytes/sec deterministically.
        currentTime = Date(timeIntervalSince1970: 1_002)
        progressed.bytesTransferred = 4_000
        bridge.setTransferTasks([progressed])
        await deterministicQueue.refresh()

        let speed = try XCTUnwrap(deterministicQueue.bytesPerSecond(for: progressed))
        XCTAssertEqual(speed, 2_000, accuracy: 0.001)
    }
}
