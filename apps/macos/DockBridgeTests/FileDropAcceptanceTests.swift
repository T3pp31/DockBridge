import Combine
import SwiftUI
import XCTest
@testable import DockBridge

/// Verifies D&D accept outcomes using the same ViewModel operations as `FileDropModifiers`.
@MainActor
final class FileDropAcceptanceTests: XCTestCase {
    private var tempDirectory: URL?
    private var bridge: RustBridgeService?
    private var viewModel: MainViewModel?

    override func tearDown() async throws {
        if let bridge, bridge.isConnected {
            try? await bridge.disconnect()
        }
        if let tempDirectory {
            try? FileManager.default.removeItem(at: tempDirectory)
        }
        bridge = nil
        viewModel = nil
        tempDirectory = nil
        try await super.tearDown()
    }

    func testUploadToReadOnlyRemoteDirectoryRejectsDrop() async throws {
        try await prepareViewModel()
        guard let viewModel else { return XCTFail("Missing view model") }

        let localFile = tempDirectory!.appendingPathComponent("readonly-upload.txt")
        try "readonly upload".write(to: localFile, atomically: true, encoding: .utf8)
        viewModel.remotePath = "/readonly"

        let accepted = await viewModel.upload(
            localURL: localFile,
            toRemoteDirectory: viewModel.remotePath
        )

        XCTAssertFalse(accepted, "Drop should be rejected when upload fails")
        XCTAssertNotNil(viewModel.errorMessage, "Error message should be shown")
    }

    func testUploadToWritableRemoteDirectoryAcceptsDrop() async throws {
        try await prepareViewModel()
        guard let viewModel else { return XCTFail("Missing view model") }

        let localFile = tempDirectory!.appendingPathComponent("writable-upload.txt")
        try "writable upload".write(to: localFile, atomically: true, encoding: .utf8)
        viewModel.remotePath = try await resolveWritableRemoteDirectory()

        let accepted = await viewModel.upload(
            localURL: localFile,
            toRemoteDirectory: viewModel.remotePath
        )

        XCTAssertTrue(accepted, "Drop should be accepted when upload succeeds")
        XCTAssertNil(viewModel.errorMessage)

        let items = try await bridge?.listDirectory(path: viewModel.remotePath) ?? []
        XCTAssertTrue(items.contains { $0.name == localFile.lastPathComponent })
    }

    func testRemoteDownloadAcceptsOnSuccess() async throws {
        try await prepareViewModel()
        guard let viewModel else { return XCTFail("Missing view model") }

        let remoteDirectory = try await resolveWritableRemoteDirectory()
        viewModel.remotePath = remoteDirectory

        let localFile = tempDirectory!.appendingPathComponent("download-source.txt")
        try "download me".write(to: localFile, atomically: true, encoding: .utf8)
        try await bridge?.upload(localPath: localFile.path, remoteDirectory: remoteDirectory)

        let remotePath = RemotePath.join(remoteDirectory, localFile.lastPathComponent)
        let downloadDirectory = tempDirectory!.appendingPathComponent("downloads", isDirectory: true)
        try FileManager.default.createDirectory(at: downloadDirectory, withIntermediateDirectories: true)
        viewModel.localPath = downloadDirectory

        let accepted = await viewModel.download(
            remotePath: remotePath,
            toLocalDirectory: viewModel.localPath
        )

        XCTAssertTrue(accepted)
        XCTAssertTrue(
            FileManager.default.fileExists(
                atPath: downloadDirectory.appendingPathComponent(localFile.lastPathComponent).path
            )
        )
    }

    func testExternalUploadKickoffAcquiresAndReleasesSecurityScopesOnSuccessAndFailure() async throws {
        // Issue #839 F10: consolidated S076 into real FileDropTransferKickoff.acceptExternalUploads
        // spying on beginAccessing/stopAccessing across both succeeding and failing uploads.
        final class RecordingScopeService: FileDropSecurityScopeService {
            var began: [URL] = []
            var stopped: [URL] = []
            func beginAccessing(_ url: URL) -> Bool {
                began.append(url)
                return true
            }
            func stopAccessing(_ url: URL) {
                stopped.append(url)
            }
        }

        for shouldFail in [false, true] {
            let (viewModel, fakeBridge, dir) = try makeFakeKickoffViewModel()
            defer { try? FileManager.default.removeItem(at: dir) }
            fakeBridge.uploadFails = shouldFail
            viewModel.remotePath = "/remote/upload"
            fakeBridge.directoryListings["/remote/upload"] = []

            let localFile = dir.appendingPathComponent("external-\(shouldFail ? "fail" : "ok").txt")
            try "external upload".write(to: localFile, atomically: true, encoding: .utf8)
            let scope = RecordingScopeService()

            let accepted = FileDropTransferKickoff.acceptExternalUploads(
                urls: [localFile],
                viewModel: viewModel,
                toRemoteDirectory: "/remote/upload",
                bookmarkService: scope
            )
            XCTAssertTrue(accepted)

            for _ in 0..<200 where scope.stopped.isEmpty {
                try await Task.sleep(nanoseconds: 5_000_000)
            }
            XCTAssertEqual(scope.began, [localFile])
            XCTAssertEqual(scope.stopped, [localFile])
            XCTAssertEqual(fakeBridge.uploaded.map(\.localPath), [localFile.path])
            XCTAssertEqual(fakeBridge.uploaded.map(\.remoteDirectory), ["/remote/upload"])
            if shouldFail {
                XCTAssertNotNil(viewModel.errorMessage)
            } else {
                XCTAssertNil(viewModel.errorMessage)
            }
        }
    }

    func testRemoteMoveAcceptsOnSuccess() async throws {
        try await prepareViewModel()
        guard let viewModel, let bridge else { return XCTFail("Missing view model") }

        let remoteDirectory = try await resolveWritableRemoteDirectory()
        let moveTarget = RemotePath.join(remoteDirectory, "drop-move-target")
        try await bridge.mkdirRemote(path: moveTarget)

        let localFile = tempDirectory!.appendingPathComponent("move-me.txt")
        try "move me".write(to: localFile, atomically: true, encoding: .utf8)
        try await bridge.upload(localPath: localFile.path, remoteDirectory: remoteDirectory)

        let sourcePath = RemotePath.join(remoteDirectory, localFile.lastPathComponent)
        viewModel.remotePath = moveTarget

        let accepted = await viewModel.moveRemoteItem(
            from: sourcePath,
            toDirectory: viewModel.remotePath
        )

        XCTAssertTrue(accepted)
        let movedItems = try await bridge.listDirectory(path: moveTarget)
        XCTAssertTrue(movedItems.contains { $0.name == localFile.lastPathComponent })
    }

    func testLocalMoveAcceptsOnSuccess() async throws {
        // Issue #839 F09: obtain drop acceptance from LocalPaneDropModifier.acceptLocalMoves
        // and separately observe async filesystem move completion.
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("local-drop-\(UUID().uuidString)", isDirectory: true)
        let sourceDirectory = root.appendingPathComponent("source", isDirectory: true)
        let destinationDirectory = root.appendingPathComponent("destination", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: root) }

        try FileManager.default.createDirectory(at: sourceDirectory, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: destinationDirectory, withIntermediateDirectories: true)

        let sourceFile = sourceDirectory.appendingPathComponent("moved.txt")
        try "local move".write(to: sourceFile, atomically: true, encoding: .utf8)

        let viewModel = try makeKickoffViewModel()
        viewModel.localPath = sourceDirectory
        await reloadLocalItems(in: viewModel)
        // Switch drop destination without clearing the displayed listing snapshot:
        // verify modifier acceptance directly for a move to destinationDirectory.
        viewModel.localPath = destinationDirectory
        let modifier = LocalPaneDropModifier(
            viewModel: viewModel,
            isTargeted: .constant(false),
            dropKind: .constant(.none)
        )
        let accepted = modifier.acceptLocalMoves([LocalFileDragPayload(url: sourceFile, isDirectory: false)])
        XCTAssertTrue(accepted)

        let movedFile = destinationDirectory.appendingPathComponent("moved.txt")
        for _ in 0..<200 where !FileManager.default.fileExists(atPath: movedFile.path) {
            try await Task.sleep(nanoseconds: 5_000_000)
        }
        XCTAssertTrue(FileManager.default.fileExists(atPath: movedFile.path))
        XCTAssertFalse(FileManager.default.fileExists(atPath: sourceFile.path))
    }

    func testLocalMoveRejectsExistingDestinationWithoutOverwriting() async throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("local-drop-existing-\(UUID().uuidString)", isDirectory: true)
        let sourceDirectory = root.appendingPathComponent("source", isDirectory: true)
        let destinationDirectory = root.appendingPathComponent("destination", isDirectory: true)
        defer { try? FileManager.default.removeItem(at: root) }

        try FileManager.default.createDirectory(at: sourceDirectory, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: destinationDirectory, withIntermediateDirectories: true)

        let sourceFile = sourceDirectory.appendingPathComponent("duplicate.txt")
        let destinationFile = destinationDirectory.appendingPathComponent("duplicate.txt")
        try "source".write(to: sourceFile, atomically: true, encoding: .utf8)
        try "destination".write(to: destinationFile, atomically: true, encoding: .utf8)

        let viewModel = try makeKickoffViewModel()

        do {
            try await viewModel.moveLocalItem(from: sourceFile, toDirectory: destinationDirectory)
            XCTFail("Expected the move to reject an existing destination")
        } catch let error as NSError {
            XCTAssertEqual(error.domain, NSCocoaErrorDomain)
            XCTAssertEqual(error.code, NSFileWriteFileExistsError)
        }
        XCTAssertEqual(try String(contentsOf: sourceFile, encoding: .utf8), "source")
        XCTAssertEqual(try String(contentsOf: destinationFile, encoding: .utf8), "destination")
    }

    func testLocalPaneDropIntoSameDirectoryAcceptsFilesAndFoldersAsNoOp() async throws {
        let viewModel = try makeKickoffViewModel()
        let directory = viewModel.localPath
        defer { try? FileManager.default.removeItem(at: directory) }
        let file = directory.appendingPathComponent("unchanged.txt")
        let folder = directory.appendingPathComponent("folder", isDirectory: true)
        try "unchanged".write(to: file, atomically: true, encoding: .utf8)
        try FileManager.default.createDirectory(at: folder, withIntermediateDirectories: true)
        let nestedFile = folder.appendingPathComponent("nested.txt")
        try "nested".write(to: nestedFile, atomically: true, encoding: .utf8)
        await reloadLocalItems(in: viewModel)

        let modifier = LocalPaneDropModifier(viewModel: viewModel, isTargeted: .constant(false), dropKind: .constant(.none))
        let filePayload = LocalFileDragPayload(url: file, isDirectory: false)
        let folderPayload = LocalFileDragPayload(url: folder, isDirectory: true)
        for items in [[filePayload], [folderPayload], [filePayload, folderPayload]] {
            XCTAssertTrue(modifier.acceptLocalMoves(items))
            XCTAssertNil(viewModel.errorMessage)
        }
        XCTAssertEqual(try String(contentsOf: file, encoding: .utf8), "unchanged")
        XCTAssertEqual(try String(contentsOf: nestedFile, encoding: .utf8), "nested")

        // A no-op must not clear an unrelated error that was already displayed.
        viewModel.errorMessage = "existing error"
        XCTAssertTrue(modifier.acceptLocalMoves([filePayload]))
        XCTAssertEqual(viewModel.errorMessage, "existing error")
    }

    func testLocalPaneSameDirectoryNoOpResolvesParentButNotSymlinkEntry() async throws {
        let viewModel = try makeKickoffViewModel()
        let root = viewModel.localPath
        defer { try? FileManager.default.removeItem(at: root) }
        let directory = root.appendingPathComponent("actual", isDirectory: true)
        let alias = root.appendingPathComponent("alias", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        try FileManager.default.createSymbolicLink(at: alias, withDestinationURL: directory)
        let outsideFile = root.appendingPathComponent("outside.txt")
        try "outside".write(to: outsideFile, atomically: true, encoding: .utf8)
        let link = directory.appendingPathComponent("link.txt")
        try FileManager.default.createSymbolicLink(at: link, withDestinationURL: outsideFile)
        // Load the fixture through the real directory. This test exercises drop
        // path equivalence, not directory enumeration through a symlink URL.
        viewModel.localPath = directory
        await reloadLocalItems(in: viewModel)
        let displayedLink = try XCTUnwrap(viewModel.localItems.first { $0.name == "link.txt" })
        XCTAssertFalse(displayedLink.isDirectory)
        XCTAssertNil(viewModel.errorMessage)

        let modifier = LocalPaneDropModifier(viewModel: viewModel, isTargeted: .constant(false), dropKind: .constant(.none))
        for destination in [directory, alias] {
            viewModel.localPath = destination
            for url in [link, alias.appendingPathComponent("link.txt")] {
                XCTAssertTrue(modifier.acceptLocalMoves([LocalFileDragPayload(url: url, isDirectory: false)]))
                XCTAssertNil(viewModel.errorMessage)
            }
        }
        XCTAssertEqual(try FileManager.default.destinationOfSymbolicLink(atPath: link.path), outsideFile.path)
        XCTAssertEqual(try String(contentsOf: outsideFile, encoding: .utf8), "outside")
    }

    func testLocalPaneNoOpStillRejectsEmptyAndUndisplayedPayloads() async throws {
        let viewModel = try makeKickoffViewModel()
        let directory = viewModel.localPath
        defer { try? FileManager.default.removeItem(at: directory) }
        let file = directory.appendingPathComponent("visible.txt")
        try "visible".write(to: file, atomically: true, encoding: .utf8)
        await reloadLocalItems(in: viewModel)
        let undisplayedFile = directory.appendingPathComponent("undisplayed.txt")
        try "undisplayed".write(to: undisplayedFile, atomically: true, encoding: .utf8)

        let modifier = LocalPaneDropModifier(viewModel: viewModel, isTargeted: .constant(false), dropKind: .constant(.none))
        let rejectedItems: [[LocalFileDragPayload]] = [
            [],
            [LocalFileDragPayload(url: undisplayedFile, isDirectory: false)],
            [LocalFileDragPayload(url: file, isDirectory: true)],
            [LocalFileDragPayload(url: directory.deletingLastPathComponent(), isDirectory: true)],
        ]
        for items in rejectedItems {
            viewModel.errorMessage = nil
            XCTAssertFalse(modifier.acceptLocalMoves(items))
            XCTAssertEqual(viewModel.errorMessage, FileDropError.emptyPayload.localizedDescription)
        }
        XCTAssertEqual(try String(contentsOf: undisplayedFile, encoding: .utf8), "undisplayed")
    }

    func testLocalPaneNoOpStillRejectsMovingDirectoryIntoItselfOrDescendant() async throws {
        let viewModel = try makeKickoffViewModel()
        let directory = viewModel.localPath
        defer { try? FileManager.default.removeItem(at: directory) }
        let folder = directory.appendingPathComponent("folder", isDirectory: true)
        let nested = folder.appendingPathComponent("nested", isDirectory: true)
        try FileManager.default.createDirectory(at: nested, withIntermediateDirectories: true)
        await reloadLocalItems(in: viewModel)

        let payload = LocalFileDragPayload(url: folder, isDirectory: true)
        let modifier = LocalPaneDropModifier(viewModel: viewModel, isTargeted: .constant(false), dropKind: .constant(.none))
        // Keep the displayed source row while changing the destination, as can
        // happen between navigation and completion of the next directory load.
        for destination in [folder, nested] {
            viewModel.localPath = destination
            viewModel.errorMessage = nil
            XCTAssertFalse(modifier.acceptLocalMoves([payload]))
            XCTAssertEqual(viewModel.errorMessage, FileDropError.invalidMove.localizedDescription)
        }
        XCTAssertTrue(FileManager.default.fileExists(atPath: nested.path))
    }

    private func reloadLocalItems(in viewModel: MainViewModel) async {
        let loaded = expectation(description: "Local items loaded")
        let observation = viewModel.$localItems.dropFirst().sink { _ in loaded.fulfill() }
        defer { observation.cancel() }
        viewModel.reloadLocal()
        await fulfillment(of: [loaded], timeout: 5)
    }

    // MARK: - Async kickoff (non-blocking D&D accept)

    func testDownloadDestinationUserSelectedRootContainsOnlyNestedPaths() {
        let root = URL(fileURLWithPath: "/tmp/dockbridge-download-root", isDirectory: true)

        XCTAssertTrue(MainViewModel.isURL(root, sameOrInside: root))
        XCTAssertTrue(MainViewModel.isURL(
            root.appendingPathComponent("nested", isDirectory: true),
            sameOrInside: root
        ))
        XCTAssertFalse(MainViewModel.isURL(
            URL(fileURLWithPath: "/tmp/dockbridge-download-root-other", isDirectory: true),
            sameOrInside: root
        ))
        XCTAssertTrue(MainViewModel.isURL(
            URL(fileURLWithPath: "/Users/devin", isDirectory: true),
            sameOrInside: URL(fileURLWithPath: "/", isDirectory: true)
        ))
    }

    func testDownloadDestinationRejectsSymlinkEscapingUserSelectedRoot() throws {
        let base = URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
            .appendingPathComponent("dockbridge-containment-\(UUID().uuidString)", isDirectory: true)
        let root = base.appendingPathComponent("root", isDirectory: true)
        let outside = base.appendingPathComponent("outside", isDirectory: true)
        let link = root.appendingPathComponent("linked-outside", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: outside, withIntermediateDirectories: true)
        try FileManager.default.createSymbolicLink(at: link, withDestinationURL: outside)
        defer { try? FileManager.default.removeItem(at: base) }

        XCTAssertTrue(MainViewModel.isURL(
            root.appendingPathComponent("child", isDirectory: true),
            sameOrInside: root
        ))
        XCTAssertFalse(MainViewModel.isURL(link, sameOrInside: root))
    }

    func testDownloadDestinationNeverUsesContainerWhenSelectedRootIsAncestor() {
        let containerHome = URL(fileURLWithPath: "/tmp/container/Data", isDirectory: true)
        let selectedRoot = URL(fileURLWithPath: "/tmp", isDirectory: true)
        let proposedDestination = containerHome.appendingPathComponent("Downloads", isDirectory: true)

        XCTAssertEqual(
            MainViewModel.resolvedUserAccessibleDownloadDestination(
                proposedDestination: proposedDestination,
                selectedRoot: selectedRoot,
                containerHome: containerHome
            ),
            selectedRoot
        )
    }

    func testDownloadDestinationPreservesNestedUserSelectedPath() {
        let containerHome = URL(fileURLWithPath: "/tmp/container/Data", isDirectory: true)
        let selectedRoot = URL(fileURLWithPath: "/tmp/root", isDirectory: true)
        let proposedDestination = selectedRoot.appendingPathComponent("nested", isDirectory: true)

        XCTAssertEqual(
            MainViewModel.resolvedUserAccessibleDownloadDestination(
                proposedDestination: proposedDestination,
                selectedRoot: selectedRoot,
                containerHome: containerHome
            ),
            proposedDestination
        )
    }

    func testSandboxDetectionUsesSandboxContainerEnvironment() {
        XCTAssertTrue(MainViewModel.isRunningInSandbox(environment: [
            "APP_SANDBOX_CONTAINER_ID": "com.dockbridge.app",
        ]))
        XCTAssertFalse(MainViewModel.isRunningInSandbox(environment: [:]))
    }

    func testRemoteDownloadKickoffDoesNotStartWhenFolderSelectionIsCancelled() async throws {
        var chooserCalls = 0
        let (viewModel, fakeBridge, dir) = try makeFakeKickoffViewModel(
            includeDefaultBookmark: false,
            downloadDirectoryChooser: {
                chooserCalls += 1
                return nil
            }
        )
        defer { try? FileManager.default.removeItem(at: dir) }
        let items = [RemoteFileDragPayload(path: "/remote/file.txt", isDirectory: false)]
        let displayedItems = [
            RemoteFileRecord(name: "file.txt", path: "/remote/file.txt", isDirectory: false, isSymlink: false, size: 1, modifiedAtSecs: nil, permissions: nil, uid: nil, gid: nil, symlinkTarget: nil, symlinkTargetIsDir: nil),
        ]

        let accepted = FileDropTransferKickoff.acceptRemoteDownloads(
            items: items,
            viewModel: viewModel,
            displayedRemoteItems: displayedItems
        )

        XCTAssertTrue(accepted)
        for _ in 0..<200 where chooserCalls == 0 {
            try await Task.sleep(nanoseconds: 5_000_000)
        }
        XCTAssertEqual(chooserCalls, 1)
        XCTAssertTrue(fakeBridge.downloaded.isEmpty)
    }

    func testDownloadFolderSelectionPersistsAndSuppressesSecondPrompt() throws {
        let selectedRoot = URL(fileURLWithPath: "/tmp/dockbridge-selected-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: selectedRoot, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: selectedRoot) }
        var chooserCalls = 0
        let (viewModel, _, dir) = try makeFakeKickoffViewModel(
            includeDefaultBookmark: false,
            downloadDirectoryChooser: {
                chooserCalls += 1
                return selectedRoot
            }
        )
        defer { try? FileManager.default.removeItem(at: dir) }

        let first = try XCTUnwrap(viewModel.userAccessibleDownloadDestination(
            proposedDestination: viewModel.localPath
        ))
        let second = try XCTUnwrap(viewModel.userAccessibleDownloadDestination(
            proposedDestination: viewModel.localPath
        ))

        XCTAssertTrue(MainViewModel.isURL(first, sameOrInside: selectedRoot))
        XCTAssertTrue(MainViewModel.isURL(second, sameOrInside: selectedRoot))
        XCTAssertEqual(chooserCalls, 1)
    }

    func testDownloadFolderSelectionRejectsContainerFolder() throws {
        var chooserCalls = 0
        let containerHome = DefaultLocalPathResolver.containerHomeURL()
        let (viewModel, _, dir) = try makeFakeKickoffViewModel(
            includeDefaultBookmark: false,
            downloadDirectoryChooser: {
                chooserCalls += 1
                return containerHome
            }
        )
        defer { try? FileManager.default.removeItem(at: dir) }

        XCTAssertNil(viewModel.userAccessibleDownloadDestination(proposedDestination: viewModel.localPath))
        XCTAssertNotNil(viewModel.errorMessage)
        XCTAssertEqual(chooserCalls, 1)
    }

    func testRemoteDownloadKickoffAcceptsImmediatelyWithoutBlocking() async throws {
        // Issue #839 F11: wire connected FakeBridge and observe spawned download task + arguments.
        let (viewModel, fakeBridge, dir) = try makeFakeKickoffViewModel()
        defer { try? FileManager.default.removeItem(at: dir) }
        let items = [RemoteFileDragPayload(path: "/remote/folder", isDirectory: true)]
        let displayedItems = [
            RemoteFileRecord(name: "folder", path: "/remote/folder", isDirectory: true, isSymlink: false, size: 0, modifiedAtSecs: nil, permissions: nil, uid: nil, gid: nil, symlinkTarget: nil, symlinkTargetIsDir: nil),
        ]

        let start = ContinuousClock.now
        let accepted = FileDropTransferKickoff.acceptRemoteDownloads(
            items: items,
            viewModel: viewModel,
            displayedRemoteItems: displayedItems
        )
        let elapsed = start.duration(to: ContinuousClock.now)

        XCTAssertTrue(accepted)
        XCTAssertLessThan(elapsed, .milliseconds(100))

        for _ in 0..<200 where fakeBridge.downloaded.isEmpty {
            try await Task.sleep(nanoseconds: 5_000_000)
        }
        XCTAssertEqual(fakeBridge.downloaded.count, 1)
        XCTAssertEqual(fakeBridge.downloaded.first?.remotePath, "/remote/folder")
        XCTAssertEqual(fakeBridge.downloaded.first?.localDirectory, viewModel.localPath.path)
    }

    func testRemoteDownloadKickoffRejectsEmptyItems() throws {
        let (viewModel, fakeBridge, dir) = try makeFakeKickoffViewModel()
        defer { try? FileManager.default.removeItem(at: dir) }

        let accepted = FileDropTransferKickoff.acceptRemoteDownloads(items: [], viewModel: viewModel)

        XCTAssertFalse(accepted)
        XCTAssertTrue(fakeBridge.downloaded.isEmpty)
    }

    func testUploadKickoffAcceptsImmediatelyWithoutBlocking() async throws {
        // Issue #839 F11: wire connected FakeBridge and observe spawned upload task + arguments.
        let (viewModel, fakeBridge, dir) = try makeFakeKickoffViewModel()
        defer { try? FileManager.default.removeItem(at: dir) }
        viewModel.remotePath = "/remote/default"
        let localFile = viewModel.localPath.appendingPathComponent("kickoff-upload.txt")
        try "kickoff upload".write(to: localFile, atomically: true, encoding: .utf8)
        let displayedItems = [LocalFileItem(url: localFile)]
        let payload = LocalFileDragPayload(url: localFile, isDirectory: false)

        let start = ContinuousClock.now
        let accepted = FileDropTransferKickoff.acceptLocalPayloadUploads(
            items: [payload],
            viewModel: viewModel,
            displayedLocalItems: displayedItems
        )
        let elapsed = start.duration(to: ContinuousClock.now)

        XCTAssertTrue(accepted)
        XCTAssertLessThan(elapsed, .milliseconds(100))

        for _ in 0..<200 where fakeBridge.uploaded.isEmpty {
            try await Task.sleep(nanoseconds: 5_000_000)
        }
        XCTAssertEqual(fakeBridge.uploaded.count, 1)
        XCTAssertEqual(fakeBridge.uploaded.first?.localPath, localFile.path)
        XCTAssertEqual(fakeBridge.uploaded.first?.remoteDirectory, "/remote/default")
    }

    func testUploadKickoffRejectsInvalidURLs() throws {
        let (viewModel, fakeBridge, dir) = try makeFakeKickoffViewModel()
        defer { try? FileManager.default.removeItem(at: dir) }
        let missingURL = viewModel.localPath.appendingPathComponent("missing-upload.txt")

        let accepted = FileDropTransferKickoff.acceptExternalUploads(
            urls: [missingURL],
            viewModel: viewModel
        )

        XCTAssertFalse(accepted)
        XCTAssertTrue(fakeBridge.uploaded.isEmpty)
        XCTAssertEqual(viewModel.errorMessage, FileDropError.unreadableSource.localizedDescription)
    }

    func testLocalPayloadUploadKickoffRejectsSpoofedItem() throws {
        let (viewModel, fakeBridge, dir) = try makeFakeKickoffViewModel()
        defer { try? FileManager.default.removeItem(at: dir) }
        let displayedFile = viewModel.localPath.appendingPathComponent("visible.txt")
        try "visible".write(to: displayedFile, atomically: true, encoding: .utf8)

        let spoofedFile = viewModel.localPath.appendingPathComponent("secret.txt")
        try "secret".write(to: spoofedFile, atomically: true, encoding: .utf8)

        let accepted = FileDropTransferKickoff.acceptLocalPayloadUploads(
            items: [LocalFileDragPayload(url: spoofedFile, isDirectory: false)],
            viewModel: viewModel,
            displayedLocalItems: [LocalFileItem(url: displayedFile)]
        )

        XCTAssertFalse(accepted)
        XCTAssertTrue(fakeBridge.uploaded.isEmpty)
    }

    func testExternalUploadKickoffRejectsWhenSecurityScopeFails() throws {
        let (viewModel, fakeBridge, dir) = try makeFakeKickoffViewModel()
        defer { try? FileManager.default.removeItem(at: dir) }
        let localFile = viewModel.localPath.appendingPathComponent("scope-fail.txt")
        try "scope fail".write(to: localFile, atomically: true, encoding: .utf8)

        struct DenyingSecurityScopeService: FileDropSecurityScopeService {
            func beginAccessing(_ url: URL) -> Bool { false }
            func stopAccessing(_ url: URL) {}
        }

        let accepted = FileDropTransferKickoff.acceptExternalUploads(
            urls: [localFile],
            viewModel: viewModel,
            bookmarkService: DenyingSecurityScopeService()
        )

        XCTAssertFalse(accepted)
        XCTAssertTrue(fakeBridge.uploaded.isEmpty)
    }

    func testRemoteMoveKickoffAcceptsImmediatelyWithoutBlocking() async throws {
        // Issue #839 F11: wire connected FakeBridge and observe spawned rename task.
        let (viewModel, fakeBridge, dir) = try makeFakeKickoffViewModel()
        defer { try? FileManager.default.removeItem(at: dir) }
        viewModel.remotePath = "/destination"
        fakeBridge.directoryListings["/destination"] = []
        let items = [RemoteFileDragPayload(path: "/source/file.txt", isDirectory: false)]
        let displayedItems = [
            RemoteFileRecord(name: "file.txt", path: "/source/file.txt", isDirectory: false, isSymlink: false, size: 10, modifiedAtSecs: nil, permissions: nil, uid: nil, gid: nil, symlinkTarget: nil, symlinkTargetIsDir: nil),
        ]

        let start = ContinuousClock.now
        let accepted = FileDropTransferKickoff.acceptRemoteMoves(
            items: items,
            toDirectory: viewModel.remotePath,
            viewModel: viewModel,
            displayedRemoteItems: displayedItems
        )
        let elapsed = start.duration(to: ContinuousClock.now)

        XCTAssertTrue(accepted)
        XCTAssertLessThan(elapsed, .milliseconds(100))

        for _ in 0..<200 where fakeBridge.renamedNoOverwrite.isEmpty {
            try await Task.sleep(nanoseconds: 5_000_000)
        }
        XCTAssertEqual(fakeBridge.renamedNoOverwrite.count, 1)
        XCTAssertEqual(fakeBridge.renamedNoOverwrite.first?.from, "/source/file.txt")
        XCTAssertEqual(fakeBridge.renamedNoOverwrite.first?.to, "/destination/file.txt")
    }

    func testUploadKickoffUsesExplicitRemoteDirectoryDestination() async throws {
        // Issue #839 F11: assert explicit remote destination reaches FakeBridge.upload.
        let (viewModel, fakeBridge, dir) = try makeFakeKickoffViewModel()
        defer { try? FileManager.default.removeItem(at: dir) }
        viewModel.remotePath = "/different/default"
        let localFile = viewModel.localPath.appendingPathComponent("dest-upload.txt")
        try "dest upload".write(to: localFile, atomically: true, encoding: .utf8)
        let displayedItems = [LocalFileItem(url: localFile)]
        let payload = LocalFileDragPayload(url: localFile, isDirectory: false)

        let accepted = FileDropTransferKickoff.acceptLocalPayloadUploads(
            items: [payload],
            viewModel: viewModel,
            toRemoteDirectory: "/explicit/target",
            displayedLocalItems: displayedItems
        )

        XCTAssertTrue(accepted)
        for _ in 0..<200 where fakeBridge.uploaded.isEmpty {
            try await Task.sleep(nanoseconds: 5_000_000)
        }
        XCTAssertEqual(fakeBridge.uploaded.count, 1)
        XCTAssertEqual(fakeBridge.uploaded.first?.localPath, localFile.path)
        XCTAssertEqual(fakeBridge.uploaded.first?.remoteDirectory, "/explicit/target")
    }

    func testRemoteDownloadKickoffUsesExplicitLocalDirectoryDestination() async throws {
        // Issue #839 F11: assert explicit local destination reaches FakeBridge.download.
        let (viewModel, fakeBridge, dir) = try makeFakeKickoffViewModel()
        defer { try? FileManager.default.removeItem(at: dir) }
        let destination = viewModel.localPath.appendingPathComponent("DownloadsTarget", isDirectory: true)
        try FileManager.default.createDirectory(at: destination, withIntermediateDirectories: true)
        let items = [RemoteFileDragPayload(path: "/remote/file.txt", isDirectory: false)]
        let displayedItems = [
            RemoteFileRecord(name: "file.txt", path: "/remote/file.txt", isDirectory: false, isSymlink: false, size: 1, modifiedAtSecs: nil, permissions: nil, uid: nil, gid: nil, symlinkTarget: nil, symlinkTargetIsDir: nil),
        ]

        let accepted = FileDropTransferKickoff.acceptRemoteDownloads(
            items: items,
            viewModel: viewModel,
            toLocalDirectory: destination,
            displayedRemoteItems: displayedItems
        )

        XCTAssertTrue(accepted)
        for _ in 0..<200 where fakeBridge.downloaded.isEmpty {
            try await Task.sleep(nanoseconds: 5_000_000)
        }
        XCTAssertEqual(fakeBridge.downloaded.count, 1)
        XCTAssertEqual(fakeBridge.downloaded.first?.remotePath, "/remote/file.txt")
        XCTAssertEqual(fakeBridge.downloaded.first?.localDirectory, destination.path)
    }

    func testRemoteMoveKickoffRejectsInvalidMoves() throws {
        // Issue #839 F11: supply valid displayedRemoteItems so rejection proves
        // invalid-move logic (same directory), not missing displayed item.
        let (viewModel, fakeBridge, dir) = try makeFakeKickoffViewModel()
        defer { try? FileManager.default.removeItem(at: dir) }
        viewModel.remotePath = "/same"
        let items = [RemoteFileDragPayload(path: "/same/file.txt", isDirectory: false)]
        let displayedItems = [
            RemoteFileRecord(name: "file.txt", path: "/same/file.txt", isDirectory: false, isSymlink: false, size: 1, modifiedAtSecs: nil, permissions: nil, uid: nil, gid: nil, symlinkTarget: nil, symlinkTargetIsDir: nil),
        ]

        let accepted = FileDropTransferKickoff.acceptRemoteMoves(
            items: items,
            toDirectory: viewModel.remotePath,
            viewModel: viewModel,
            displayedRemoteItems: displayedItems
        )

        XCTAssertFalse(accepted)
        XCTAssertTrue(fakeBridge.renamedNoOverwrite.isEmpty)
        XCTAssertTrue(fakeBridge.renamed.isEmpty)
    }

    private func makeFakeKickoffViewModel(
        includeDefaultBookmark: Bool = true,
        downloadDirectoryChooser: (() -> URL?)? = nil,
        isSandboxed: Bool = true
    ) throws -> (MainViewModel, FakeBridge, URL) {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("file-drop-fake-kickoff-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)

        let bookmarkService = SecurityScopedBookmarkService(startAccess: { _ in true }, stopAccess: { _ in () })
        let defaults = UITestHarness.makeUserDefaults()
        let settings = AppSettingsService(defaults: defaults, bookmarkService: bookmarkService)
        if includeDefaultBookmark {
            let bookmark = try bookmarkService.createBookmark(for: directory)
            var config = settings.loadConfig()
            config.defaultLocalPath = directory.path
            config.defaultLocalBookmark = bookmark
            settings.saveConfig(config)
        }

        let fakeBridge = FakeBridge()
        fakeBridge.connectionStatus = .connected(endpoint: "user@example.com:22")
        let transferQueue = TransferQueueViewModel(bridge: fakeBridge)
        let connectionList = ConnectionListViewModel(bridge: RustBridgeService())
        let viewModel = MainViewModel(
            settings: settings,
            bookmarkService: bookmarkService,
            bridge: fakeBridge,
            connectionList: connectionList,
            transferQueue: transferQueue,
            downloadDirectoryChooser: downloadDirectoryChooser,
            isSandboxed: isSandboxed
        )
        viewModel.localPath = directory
        return (viewModel, fakeBridge, directory)
    }

    private func makeKickoffViewModel() throws -> MainViewModel {
        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("file-drop-kickoff-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)

        let bridge = RustBridgeService(hostKeyStore: HostKeyStore(baseDirectory: directory))
        let transferQueue = TransferQueueViewModel(bridge: bridge)
        let connectionList = ConnectionListViewModel(bridge: bridge)
        let viewModel = MainViewModel(
            bridge: bridge,
            connectionList: connectionList,
            transferQueue: transferQueue
        )
        viewModel.localPath = directory
        return viewModel
    }

    // MARK: - E2E setup

    private func prepareViewModel() async throws {
        try XCTSkipUnless(Self.isDockerE2EAvailable(), "Docker SFTP (dockbridge-e2e on :2222) is required")

        let directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("file-drop-accept-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        tempDirectory = directory

        let service = RustBridgeService(hostKeyStore: HostKeyStore(baseDirectory: directory))
        try service.prepareClient()
        bridge = service

        let acceptTask = Task { @MainActor in
            for _ in 0..<200 {
                if service.pendingHostKeyChallenge != nil {
                    service.respondToHostKeyChallenge(accepted: true)
                    return
                }
                try await Task.sleep(for: .milliseconds(50))
            }
        }
        defer { acceptTask.cancel() }

        try await service.connect(
            profile: Self.e2eProfile,
            password: "password",
            passphrase: nil
        )

        let transferQueue = TransferQueueViewModel(bridge: service)
        let connectionList = ConnectionListViewModel(bridge: service)
        viewModel = MainViewModel(
            bridge: service,
            connectionList: connectionList,
            transferQueue: transferQueue
        )
        viewModel?.localPath = directory
    }

    private func resolveWritableRemoteDirectory() async throws -> String {
        let candidates = [
            bridge?.initialRemoteDirectory,
            try? await bridge?.getInitialDirectory(),
            "/upload",
        ]
        // A readable-only directory would fail uploads later; verify writability
        // by creating and removing a probe directory (issue #787).
        for candidate in candidates.compactMap({ $0 }).filter({ $0 != "/" }) {
            guard (try? await bridge?.listDirectory(path: candidate)) != nil else {
                continue
            }
            let probe = "\(candidate)/.dockbridge-write-probe-\(UUID().uuidString)"
            do {
                try await bridge?.mkdirRemote(path: probe)
                try await bridge?.deleteRemote(path: probe)
                return candidate
            } catch {
                continue
            }
        }
        throw XCTSkip("No writable remote directory found for Docker E2E")
    }

    private static var e2eProfile: ConnectionProfile {
        ConnectionProfile(
            name: "E2E",
            host: "127.0.0.1",
            port: 2222,
            username: "demo",
            authType: .password
        )
    }

    private static var dockerExecutable: String {
        for candidate in ["/usr/local/bin/docker", "/opt/homebrew/bin/docker", "/usr/bin/docker"] {
            if FileManager.default.isExecutableFile(atPath: candidate) {
                return candidate
            }
        }
        return "/usr/local/bin/docker"
    }

    private static func isDockerE2EAvailable() -> Bool {
        // `docker ps` has no built-in timeout and blocks until the daemon
        // answers; this runs on the main actor, so a hung daemon would freeze
        // the rest of the test run. Run it with a deadline and kill the child
        // instead of waiting indefinitely (issue #1156).
        isProbeOutputMatching(
            executable: dockerExecutable,
            arguments: [
                "ps",
                "--filter", "name=dockbridge-e2e",
                "--filter", "status=running",
                "--format", "{{.Names}}",
            ],
            expected: "dockbridge-e2e",
            timeout: dockerProbeTimeout
        )
    }

    /// Runs `executable` and returns whether it exited 0 within `timeout`
    /// with trimmed stdout equal to `expected`.
    static func isProbeOutputMatching(
        executable: String,
        arguments: [String],
        expected: String,
        timeout: TimeInterval,
        killGrace: TimeInterval = dockerProbeKillGrace
    ) -> Bool {
        guard let result = runBoundedProbe(
            executable: executable,
            arguments: arguments,
            timeout: timeout,
            killGrace: killGrace
        ) else { return false }
        guard result.status == 0 else { return false }
        return result.output.trimmingCharacters(in: .whitespacesAndNewlines) == expected
    }

    /// Runs a child process with a hard deadline. Stdout is drained
    /// concurrently so a chatty child cannot block on a full pipe. Returns nil
    /// when the child could not start or overran `timeout`; in that case it is
    /// sent SIGTERM, then SIGKILL after `killGrace`, and the pipe is never
    /// read synchronously, so this always returns in bounded time.
    static func runBoundedProbe(
        executable: String,
        arguments: [String],
        timeout: TimeInterval,
        killGrace: TimeInterval
    ) -> (status: Int32, output: String)? {
        let process = Process()
        process.executableURL = URL(fileURLWithPath: executable)
        process.arguments = arguments
        let pipe = Pipe()
        process.standardOutput = pipe
        let buffer = ProbeOutputBuffer()
        let reader = pipe.fileHandleForReading
        reader.readabilityHandler = { handle in
            let chunk = handle.availableData
            if chunk.isEmpty {
                handle.readabilityHandler = nil
            } else {
                buffer.append(chunk)
            }
        }
        guard (try? process.run()) != nil else {
            reader.readabilityHandler = nil
            return nil
        }

        guard waitForExit(process, timeout: timeout) else {
            reader.readabilityHandler = nil
            process.terminate()
            if !waitForExit(process, timeout: killGrace) {
                kill(process.processIdentifier, SIGKILL)
                _ = waitForExit(process, timeout: killGrace)
            }
            return nil
        }

        // The child has exited and closed its end; collect what the handler
        // has not delivered yet.
        reader.readabilityHandler = nil
        buffer.append(reader.readDataToEndOfFile())
        return (process.terminationStatus, String(data: buffer.data, encoding: .utf8) ?? "")
    }

    private static func waitForExit(_ process: Process, timeout: TimeInterval) -> Bool {
        let deadline = Date().addingTimeInterval(timeout)
        while process.isRunning, Date() < deadline {
            Thread.sleep(forTimeInterval: 0.05)
        }
        return !process.isRunning
    }

    private final class ProbeOutputBuffer: @unchecked Sendable {
        private let lock = NSLock()
        private var storage = Data()

        var data: Data { lock.withLock { storage } }

        func append(_ chunk: Data) {
            lock.withLock { storage.append(chunk) }
        }
    }

    private static let dockerProbeTimeout: TimeInterval = 5
    static let dockerProbeKillGrace: TimeInterval = 1

    // MARK: - Bounded probe regression tests (issue #1156)

    func testBoundedProbeMatchesExpectedOutput() {
        XCTAssertTrue(Self.isProbeOutputMatching(
            executable: "/bin/echo", arguments: ["dockbridge-e2e"],
            expected: "dockbridge-e2e", timeout: 5
        ))
    }

    func testBoundedProbeRejectsMismatchedOutputAndNonZeroExit() {
        XCTAssertFalse(Self.isProbeOutputMatching(
            executable: "/bin/echo", arguments: ["something-else"],
            expected: "dockbridge-e2e", timeout: 5
        ))
        XCTAssertFalse(Self.isProbeOutputMatching(
            executable: "/bin/sh", arguments: ["-c", "echo dockbridge-e2e; exit 1"],
            expected: "dockbridge-e2e", timeout: 5
        ))
    }

    func testBoundedProbeDrainsLargeOutput() {
        // Far more than a pipe buffer (~64 KiB): must not deadlock.
        let result = Self.runBoundedProbe(
            executable: "/bin/sh", arguments: ["-c", "yes x | head -c 1048576"],
            timeout: 5, killGrace: 1
        )
        XCTAssertEqual(result?.status, 0)
        XCTAssertEqual(result?.output.utf8.count, 1_048_576)
    }

    func testBoundedProbeTimesOutOnUnresponsiveChild() {
        let start = Date()
        let result = Self.runBoundedProbe(
            executable: "/bin/sleep", arguments: ["60"], timeout: 0.5, killGrace: 0.5
        )
        XCTAssertNil(result)
        XCTAssertLessThan(Date().timeIntervalSince(start), 3)
    }

    func testBoundedProbeKillsChildThatIgnoresSIGTERM() {
        let start = Date()
        let result = Self.runBoundedProbe(
            executable: "/bin/sh",
            arguments: ["-c", "trap '' TERM; while :; do sleep 1; done"],
            timeout: 0.5, killGrace: 0.5
        )
        XCTAssertNil(result)
        XCTAssertLessThan(Date().timeIntervalSince(start), 4)
    }
}
