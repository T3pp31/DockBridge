import AppKit
import Combine
import Foundation
import os

@MainActor
final class MainViewModel: ObservableObject {
    private static let remoteOpenTempFolderName = "DockBridge-open"

    typealias RemoteEditFileSnapshot = RemoteEditSessionStore.RemoteEditFileSnapshot
    typealias RemoteEditRecoveryMetadata = RemoteEditSessionStore.RemoteEditRecoveryMetadata
    typealias RemoteEditSession = RemoteEditSessionStore.RemoteEditSession

    @Published var localPath: URL {
        didSet {
            if !isApplyingNavigationHistory {
                localHistory.navigate(to: localPath.path)
            }
        }
    }
    @Published private(set) var localItems: [LocalFileItem] = [] {
        didSet {
            cachedDisplayedLocalItems = nil
        }
    }
    @Published var remotePath = "/" {
        didSet {
            if !isApplyingNavigationHistory {
                remoteHistory.navigate(to: remotePath)
            }
        }
    }
    @Published private(set) var remoteItems: [RemoteFileRecord] = [] {
        didSet {
            cachedDisplayedRemoteItems = nil
        }
    }
    @Published private(set) var showHiddenFiles: Bool
    @Published var localFilter = "" {
        didSet {
            if oldValue != localFilter {
                cachedDisplayedLocalItems = nil
            }
        }
    }
    @Published var remoteFilter = "" {
        didSet {
            if oldValue != remoteFilter {
                cachedDisplayedRemoteItems = nil
            }
        }
    }
    private var cachedDisplayedLocalItems: FileDropValidation.DisplayedLocalItems?
    private var cachedDisplayedRemoteItems: FileDropValidation.DisplayedRemoteItems?
    var localDropPathNormalizer: ((URL) -> String)? {
        didSet {
            cachedDisplayedLocalItems = nil
        }
    }
    var remoteDropPathNormalizer: ((String) throws -> String)? {
        didSet {
            cachedDisplayedRemoteItems = nil
        }
    }
    @Published var selectedLocalItemIDs: Set<String> = []
    @Published var selectedRemoteItemIDs: Set<String> = []

    /// Singular selection only. Multi-select must not use `Set.first` (non-deterministic).
    var selectedLocalItem: LocalFileItem? {
        guard selectedLocalItemIDs.count == 1, let id = selectedLocalItemIDs.first else { return nil }
        return localItems.first { $0.id == id }
    }

    /// Singular selection only. Multi-select must not use `Set.first` (non-deterministic).
    var selectedRemoteItem: RemoteFileRecord? {
        guard selectedRemoteItemIDs.count == 1, let id = selectedRemoteItemIDs.first else { return nil }
        return remoteItems.first { $0.id == id }
    }

    /// Every selected local item that is not the `..` entry, preserving a
    /// stable order for batch transfers (Issue #215).
    var selectedLocalItems: [LocalFileItem] {
        guard !selectedLocalItemIDs.isEmpty else { return [] }
        return localItems.filter { item in
            selectedLocalItemIDs.contains(item.id) && !item.isParentDirectory
        }
    }

    var selectedRemoteItems: [RemoteFileRecord] {
        guard !selectedRemoteItemIDs.isEmpty else { return [] }
        return remoteItems.filter { item in
            selectedRemoteItemIDs.contains(item.id) && !item.isParentDirectory
        }
    }

    var selectedLocalTableItem: LocalFileItem? {
        guard selectedLocalItemIDs.count == 1, let id = selectedLocalItemIDs.first else { return nil }
        return localTableItems.first { $0.id == id }
    }

    var canShowInfoForFocusedPane: Bool {
        switch focusedGoToPathPane {
        case .local:
            return selectedLocalTableItem?.isParentDirectory == false
        case .remote:
            return bridge.isConnected && selectedRemoteTableItem?.isParentDirectory == false
        }
    }

    func showInfoForFocusedPane() async {
        switch focusedGoToPathPane {
        case .local:
            guard let item = selectedLocalTableItem, !item.isParentDirectory else { return }
            await showLocalInfo(item)
        case .remote:
            guard bridge.isConnected,
                  let item = selectedRemoteTableItem,
                  !item.isParentDirectory else { return }
            showRemoteInfo(item)
        }
    }

    func showLocalInfo(_ item: LocalFileItem) async {
        localInfoLoadGeneration += 1
        let generation = localInfoLoadGeneration
        let url = item.url
        let permissions = await BlockingWork.run(priority: .userInitiated) {
            LocalFileItem.posixPermissionsString(for: url)
        }
        guard generation == localInfoLoadGeneration else { return }
        remoteInfoItem = nil
        localInfoPermissions = permissions
        localInfoItem = item
    }

    func showRemoteInfo(_ item: RemoteFileRecord) {
        localInfoLoadGeneration += 1
        localInfoItem = nil
        localInfoPermissions = nil
        remoteInfoItem = item
    }

    var selectedConnectionProfile: ConnectionProfile? {
        guard let id = connectionList.selectedProfileID else { return nil }
        return connectionList.profiles.first { $0.id == id }
    }

    /// Profile used by error-recovery actions (Reconnect / Edit Connection).
    /// Prefers the active connection, then selection, then a unique mention in the error text.
    var recoveryConnectionProfile: ConnectionProfile? {
        if let id = connectionList.connectedProfileID,
           let profile = connectionList.profiles.first(where: { $0.id == id }) {
            return profile
        }
        if let selected = selectedConnectionProfile {
            return selected
        }
        return Self.profileMentioned(
            in: errorMessage,
            profiles: connectionList.profiles
        )
    }

    // MARK: - Go to path (Issue #224)

    enum GoToPathPane {
        case local
        case remote
    }

    /// Which pane last received focus/selection; ⌘⇧G targets this (defaults to local).
    @Published var focusedGoToPathPane: GoToPathPane = .local
    @Published var goToPathPane: GoToPathPane = .local
    @Published var goToPathText = ""
    @Published var showGoToPath = false

    func noteFocusedGoToPathPane(_ pane: GoToPathPane) {
        focusedGoToPathPane = pane
    }

    func beginGoToPathForFocusedPane() {
        beginGoToPath(focusedGoToPathPane)
    }

    func beginGoToPath(_ pane: GoToPathPane) {
        focusedGoToPathPane = pane
        goToPathPane = pane
        goToPathText = pane == .local ? localPath.path : remotePath
        showGoToPath = true
    }

    func commitGoToPath() {
        let raw = goToPathText.trimmingCharacters(in: .whitespacesAndNewlines)
        switch goToPathPane {
        case .local:
            goToLocalPath(raw)
        case .remote:
            goToRemotePath(raw)
        }
    }

    private func goToLocalPath(_ path: String) {
        guard !path.isEmpty else { return }
        var expanded = path
        if expanded == "~" {
            expanded = NSHomeDirectory()
        } else if expanded.hasPrefix("~/") {
            expanded = NSHomeDirectory() + String(expanded.dropFirst())
        }
        let url = URL(fileURLWithPath: expanded, isDirectory: true)
        var isDirectory: ObjCBool = false
        if FileManager.default.fileExists(atPath: url.path, isDirectory: &isDirectory), isDirectory.boolValue {
            navigateLocal(to: url.path)
        } else {
            let format = String(localized: "No such local folder: %@")
            errorMessage = String(format: format, url.path)
        }
    }

    private func goToRemotePath(_ path: String) {
        guard !path.isEmpty else { return }
        let normalized = path.hasPrefix("/") ? path : "/" + path
        if let directory = try? RemotePath.directoryPath(normalized) {
            navigateRemote(to: directory)
        } else {
            let format = String(localized: "Invalid remote path: %@")
            errorMessage = String(format: format, normalized)
        }
    }

    var selectedRemoteTableItem: RemoteFileRecord? {
        guard selectedRemoteItemIDs.count == 1, let id = selectedRemoteItemIDs.first else { return nil }
        return remoteTableItems.first { $0.id == id }
    }
    @Published var errorMessage: String?
    /// When set, MainView expands the transfer queue and clears the flag.
    @Published var shouldRevealTransferQueue = false
    @Published var showDeleteConfirmation = false
    @Published var pendingDeleteRemotePath: String?
    @Published var renameTarget: RemoteFileRecord?
    @Published var renameText = ""
    @Published var showMkdirPrompt = false
    @Published var mkdirName = ""
    /// Item whose metadata is shown in the Get Info sheet (⌘I).
    @Published var localInfoItem: LocalFileItem? = nil
    @Published var localInfoPermissions: String?
    @Published var remoteInfoItem: RemoteFileRecord? = nil
    // Local pane operations (Issue #341)
    @Published var localRenameTarget: LocalFileItem? = nil
    @Published var localRenameText = ""
    @Published var showLocalMkdirPrompt = false
    @Published var localMkdirName = ""
    @Published var showOverwriteAsk = false
    @Published var overwriteAskDestination = ""
    /// Profile that was active when the last connection was established.
    /// Captured on the connect transition because `connectedProfileID` is
    /// cleared synchronously by the bridge before `.onChange(of: isConnected)`
    /// fires for the disconnect.
    private var lastConnectedProfileID: UUID?
    /// Continuation resumed when the user answers the overwrite sheet.
    /// Replaces the previous single-slot `pendingTransferAction` so that a
    /// batch loop pauses until the user decides, instead of overwriting the
    /// pending action with the next colliding item.
    private var overwriteAskContinuation: CheckedContinuation<Bool, Never>?
    @Published private(set) var pathBookmarks: [PathBookmark] = []

    let bridge: any RemoteBridging
    let connectionList: ConnectionListViewModel
    let transferQueue: TransferQueueViewModel

    private let settings: AppSettingsService
    private let bookmarkService: SecurityScopedBookmarkService
    var remoteEditSessions: [RemoteEditSession] { remoteEditStore.remoteEditSessions }
    private let remoteEditStore: RemoteEditSessionStore
    private var lastRemoteEditErrorMessage: String?
    private var cancellables = Set<AnyCancellable>()
    private let pathBookmarkStore: PathBookmarkStore
    private let trashLocalItemOperation: @Sendable (URL) throws -> Void
    private var localInfoLoadGeneration = 0
    private var defaultLocalAccessURL: URL?
    private var lastAppliedDefaultLocalPath: String
    private var lastAppliedDefaultLocalBookmark: Data?
    private var pathBookmarkAccessURL: URL?
    private var localLoadGeneration = 0
    private var connectionGeneration = 0
    @Published private(set) var isLoadingRemote = false
    private var remoteLoadGeneration = 0
    private var localHistory: PathNavigationHistory
    private var remoteHistory = PathNavigationHistory(current: "/")
    private var isApplyingNavigationHistory = false

    var canNavigateLocalUp: Bool {
        let parent = localPath.deletingLastPathComponent()
        return parent.path != localPath.path
    }

    var canNavigateLocalBack: Bool { localHistory.canGoBack }
    var canNavigateLocalForward: Bool { localHistory.canGoForward }
    var canNavigateRemoteUp: Bool { remotePath != "/" }
    var canNavigateRemoteBack: Bool { remoteHistory.canGoBack }
    var canNavigateRemoteForward: Bool { remoteHistory.canGoForward }

    init(
        settings: AppSettingsService = .shared,
        bookmarkService: SecurityScopedBookmarkService = .shared,
        pathBookmarkStore: PathBookmarkStore = .shared,
        bridge: any RemoteBridging,
        connectionList: ConnectionListViewModel,
        transferQueue: TransferQueueViewModel,
        trashLocalItemOperation: @escaping @Sendable (URL) throws -> Void = { url in
            try FileManager.default.trashItem(at: url, resultingItemURL: nil)
        },
        remoteEditTempRoot: URL? = nil,
        openFileOperation: @escaping (URL) -> Bool = { SystemWorkspaceService.open($0) }
    ) {
        self.settings = settings
        self.bookmarkService = bookmarkService
        self.pathBookmarkStore = pathBookmarkStore
        self.bridge = bridge
        self.connectionList = connectionList
        self.transferQueue = transferQueue
        self.trashLocalItemOperation = trashLocalItemOperation
        let editTempRoot = remoteEditTempRoot
            ?? URL(fileURLWithPath: NSTemporaryDirectory(), isDirectory: true)
                .appendingPathComponent(Self.remoteOpenTempFolderName, isDirectory: true)
        self.remoteEditStore = RemoteEditSessionStore(
            bridge: bridge,
            remoteEditTempRoot: editTempRoot,
            openFileOperation: openFileOperation
        )
        let config = settings.loadConfig()
        self.showHiddenFiles = config.showHiddenFiles
        let resolution = DefaultLocalPathResolver.resolve(config: config, bookmarkService: bookmarkService)
        self.defaultLocalAccessURL = resolution.accessURL
        self.lastAppliedDefaultLocalPath = config.defaultLocalPath
        self.lastAppliedDefaultLocalBookmark = config.defaultLocalBookmark
        self.localHistory = PathNavigationHistory(current: resolution.url.path)
        isApplyingNavigationHistory = true
        self.localPath = resolution.url
        isApplyingNavigationHistory = false
        if case .bookmarkFailed(_, let error) = resolution {
            self.errorMessage = DefaultLocalPathResolver.userMessage(for: error)
        }
        remoteEditStore.delegate = self
        remoteEditStore.objectWillChange
            .sink { [weak self] _ in
                self?.objectWillChange.send()
            }
            .store(in: &cancellables)
        remoteEditStore.$errorMessage
            .sink { [weak self] message in
                guard let self else { return }
                if let message {
                    lastRemoteEditErrorMessage = message
                    errorMessage = message
                } else {
                    if errorMessage == lastRemoteEditErrorMessage {
                        errorMessage = nil
                    }
                    lastRemoteEditErrorMessage = nil
                }
            }
            .store(in: &cancellables)
        refreshPathBookmarks()
    }

    func applyDefaultLocalConfig(_ config: AppConfig) {
        let hiddenFilesChanged = showHiddenFiles != config.showHiddenFiles
        showHiddenFiles = config.showHiddenFiles

        // Only re-resolve the default local folder when that setting actually
        // changed. Unrelated settings (hidden files, notification sound, ...)
        // must not reset the current directory or history (issue #577).
        let defaultPathChanged = lastAppliedDefaultLocalPath != config.defaultLocalPath
            || lastAppliedDefaultLocalBookmark != config.defaultLocalBookmark
        if defaultPathChanged {
            if let previous = defaultLocalAccessURL {
                bookmarkService.stopAccessing(previous)
                defaultLocalAccessURL = nil
            }

            let resolution = DefaultLocalPathResolver.resolve(config: config, bookmarkService: bookmarkService)
            defaultLocalAccessURL = resolution.accessURL
            // applyLocalPath re-lists the folder (and clears the old listing),
            // so no extra reloadLocal() is needed here.
            applyLocalPath(resolution.url, recordHistory: false)
            localHistory.reset(to: resolution.url.path)
            if case .bookmarkFailed(_, let error) = resolution {
                errorMessage = DefaultLocalPathResolver.userMessage(for: error)
            }
        } else if hiddenFilesChanged {
            // Keep the current directory; just re-list with the new filter.
            reloadLocal()
        }
        lastAppliedDefaultLocalPath = config.defaultLocalPath
        lastAppliedDefaultLocalBookmark = config.defaultLocalBookmark
        if hiddenFilesChanged {
            Task { await reloadRemote() }
        }
    }

    func onAppear() {
        connectionList.load()
        transferQueue.startPolling()
        // Reacquire access to the default local folder if the view was
        // previously removed and onDisappear released it.
        if defaultLocalAccessURL == nil {
            let config = settings.loadConfig()
            let resolution = DefaultLocalPathResolver.resolve(
                config: config,
                bookmarkService: bookmarkService
            )
            defaultLocalAccessURL = resolution.accessURL
            if case .bookmarkFailed(_, let error) = resolution {
                errorMessage = DefaultLocalPathResolver.userMessage(for: error)
            }
        }
        refreshPathBookmarks()
        restorePathBookmarkAccess()
        cleanupRemoteOpenTemp()
        startRemoteEditMonitoring()
    }

    func onDisappear() {
        stopRemoteEditMonitoring()
        transferQueue.stopPolling()
        releasePathBookmarkAccess()
        if let scopedURL = defaultLocalAccessURL {
            bookmarkService.stopAccessing(scopedURL)
            defaultLocalAccessURL = nil
        }
    }

    func reloadLocal() {
        cachedDisplayedLocalItems = nil
        let directory = localPath
        let includesHiddenFiles = showHiddenFiles
        localLoadGeneration += 1
        let generation = localLoadGeneration

        Task {
            let items: [LocalFileItem]
            do {
                items = try await BlockingWork.run(priority: .userInitiated) {
                    try LocalFileItem.list(directory: directory, showHiddenFiles: includesHiddenFiles)
                }
            } catch {
                guard generation == localLoadGeneration else { return }
                errorMessage = error.dockBridgeUserMessage
                return
            }

            guard generation == localLoadGeneration, directory == localPath else { return }
            localItems = items
        }
    }

    func navigateLocal(into item: LocalFileItem) {
        guard item.isDirectory else { return }
        applyLocalPath(item.url)
    }

    func navigateLocal(to path: String) {
        applyLocalPath(URL(fileURLWithPath: path, isDirectory: true))
    }

    func navigateLocalUp() {
        let parent = localPath.deletingLastPathComponent()
        guard parent.path != localPath.path else { return }
        applyLocalPath(parent)
    }

    func navigateLocalBack() {
        guard let path = localHistory.goBack() else { return }
        applyLocalPath(URL(fileURLWithPath: path, isDirectory: true), recordHistory: false)
    }

    func navigateLocalForward() {
        guard let path = localHistory.goForward() else { return }
        applyLocalPath(URL(fileURLWithPath: path, isDirectory: true), recordHistory: false)
    }

    private func applyLocalPath(_ url: URL, recordHistory: Bool = true) {
        isApplyingNavigationHistory = !recordHistory
        localPath = url
        isApplyingNavigationHistory = false
        // A path change invalidates the previous listing: never leave old
        // rows visible under the new folder (issue #575).
        localItems = []
        selectedLocalItemIDs = []
        reloadLocal()
    }

    func onConnectionChanged(isConnected: Bool) async {
        connectionGeneration &+= 1
        let generation = connectionGeneration
        if isConnected {
            // Remember which profile established this connection. The bridge
            // clears `connectedProfileID` before the disconnect callback fires.
            lastConnectedProfileID = bridge.connectedProfileID
        }

        guard isConnected else {
            stopRemoteEditMonitoring()
            if let profileID = lastConnectedProfileID ?? bridge.connectedProfileID {
                connectionList.saveSessionPaths(
                    for: profileID,
                    localPath: localPath.path,
                    remotePath: remotePath
                )
            }
            applyRemotePath("/", recordHistory: false)
            remoteHistory.reset(to: "/")
            remoteItems = []
            await transferQueue.refresh()
            if let reason = bridge.lastDisconnectReason {
                errorMessage = DockBridgeError.friendlyMessage(for: reason)
            }
            refreshPathBookmarks()
            return
        }

        do {
            try await prepareRemoteWorkingDirectory(connectionGeneration: generation)
            guard generation == connectionGeneration, bridge.isConnected else { return }
            if let profileID = lastConnectedProfileID ?? bridge.connectedProfileID,
               let profile = connectionList.profiles.first(where: { $0.id == profileID }) {
                // A configured initial path takes priority; the last visited
                // path is only a fallback.
                let targetRemote = profile.initialRemotePath ?? profile.lastRemotePath
                if let savedRemotePath = targetRemote, !savedRemotePath.isEmpty {
                    if await remoteDirectoryExists(savedRemotePath) {
                        guard generation == connectionGeneration, bridge.isConnected else { return }
                        applyRemotePath(savedRemotePath, recordHistory: false)
                        remoteHistory.reset(to: savedRemotePath)
                    }
                }
            }
            await reloadRemote()
            guard generation == connectionGeneration, bridge.isConnected else { return }
            if let profileID = lastConnectedProfileID ?? bridge.connectedProfileID,
               let profile = connectionList.profiles.first(where: { $0.id == profileID }) {
                let targetLocal = profile.initialLocalPath ?? profile.lastLocalPath
                if let savedLocalPath = targetLocal, !savedLocalPath.isEmpty {
                    let localURL = URL(fileURLWithPath: savedLocalPath, isDirectory: true)
                    // Only apply the saved path if it still exists; a stale
                    // path (deleted folder, renamed volume) must not break
                    // the freshly established connection.
                    if FileManager.default.fileExists(atPath: localURL.path) {
                        guard generation == connectionGeneration, bridge.isConnected else { return }
                        applyLocalPath(localURL, recordHistory: false)
                        reloadLocal()
                    }
                }
            }
            refreshPathBookmarks()
            guard generation == connectionGeneration, bridge.isConnected else { return }
            startRemoteEditMonitoring()
        } catch {
            errorMessage = error.dockBridgeUserMessage
        }
    }

    var activeProfileID: UUID? {
        connectionList.connectedProfileID ?? connectionList.selectedProfileID
    }

    var localPathBookmarks: [PathBookmark] {
        pathBookmarks.filter { $0.pane == .local }
    }

    var remotePathBookmarks: [PathBookmark] {
        pathBookmarks.filter { $0.pane == .remote }
    }

    func refreshPathBookmarks() {
        pathBookmarks = pathBookmarkStore.bookmarks(for: .local, profileID: activeProfileID)
            + pathBookmarkStore.bookmarks(for: .remote, profileID: activeProfileID)
    }

    func bookmarkCurrentLocalPath() {
        let name = localPath.lastPathComponent.isEmpty ? localPath.path : localPath.lastPathComponent
        let scopedData = try? bookmarkService.createBookmark(for: localPath)
        pathBookmarkStore.add(PathBookmark(
            name: name,
            path: localPath.path,
            pane: .local,
            profileID: activeProfileID,
            securityScopedBookmark: scopedData
        ))
        refreshPathBookmarks()
    }

    func bookmarkCurrentRemotePath() {
        let name = (remotePath as NSString).lastPathComponent
        let displayName = name.isEmpty ? remotePath : name
        pathBookmarkStore.add(PathBookmark(
            name: displayName,
            path: remotePath,
            pane: .remote,
            profileID: activeProfileID
        ))
        refreshPathBookmarks()
    }

    func jumpToBookmark(_ bookmark: PathBookmark) {
        switch bookmark.pane {
        case .local:
            jumpToLocalBookmark(bookmark)
        case .remote:
            applyRemotePath(bookmark.path)
            Task { await reloadRemote() }
        }
    }

    func removeBookmark(_ bookmark: PathBookmark) {
        pathBookmarkStore.remove(id: bookmark.id)
        refreshPathBookmarks()
    }

    private func jumpToLocalBookmark(_ bookmark: PathBookmark) {
        if let scopedData = bookmark.securityScopedBookmark {
            do {
                releasePathBookmarkAccess()
                let url = try bookmarkService.resolveBookmark(scopedData)
                pathBookmarkAccessURL = url
                applyLocalPath(url)
                reloadLocal()
                return
            } catch {
                errorMessage = error.dockBridgeUserMessage
            }
        }

        applyLocalPath(URL(fileURLWithPath: bookmark.path, isDirectory: true))
        reloadLocal()
    }

    private func releasePathBookmarkAccess() {
        guard let url = pathBookmarkAccessURL else { return }
        if url != defaultLocalAccessURL {
            bookmarkService.stopAccessing(url)
        }
        pathBookmarkAccessURL = nil
    }

    func restorePathBookmarkAccess() {
        guard pathBookmarkAccessURL == nil, let bookmark = localPathBookmarks.first(where: {
            $0.path == localPath.path
        }) else { return }

        guard let bookmarkData = bookmark.securityScopedBookmark else {
            errorMessage = String(localized: "The saved folder access bookmark is unavailable. Add the bookmark again.")
            return
        }

        do {
            let url = try bookmarkService.resolveBookmark(bookmarkData)
            pathBookmarkAccessURL = url
        } catch {
            errorMessage = error.dockBridgeUserMessage
        }
    }

    private func remoteDirectoryExists(_ path: String) async -> Bool {
        do {
            _ = try await bridge.listDirectory(path: path)
            return true
        } catch {
            return false
        }
    }

    func prepareRemoteWorkingDirectory(connectionGeneration generation: Int) async throws {
        guard bridge.isConnected, generation == connectionGeneration else { return }
        guard remotePath == "/" else { return }

        if let initialDirectory = bridge.initialRemoteDirectory {
            applyRemotePath(initialDirectory, recordHistory: false)
            remoteHistory.reset(to: initialDirectory)
            return
        }

        guard bridge.isConnected, generation == connectionGeneration else { return }
        do {
            let directory = try await bridge.getInitialDirectory()
            guard bridge.isConnected, generation == connectionGeneration else { return }
            applyRemotePath(directory, recordHistory: false)
            remoteHistory.reset(to: directory)
        } catch {
            if let fallback = await verifiedFallbackHomePath() {
                applyRemotePath(fallback, recordHistory: false)
                remoteHistory.reset(to: fallback)
            } else {
                throw error
            }
        }

        guard bridge.isConnected, generation == connectionGeneration else { return }
        if remotePath == "/", let fallback = await verifiedFallbackHomePath() {
            guard bridge.isConnected, generation == connectionGeneration else { return }
            applyRemotePath(fallback, recordHistory: false)
            remoteHistory.reset(to: fallback)
        }
    }

    private func verifiedFallbackHomePath() async -> String? {
        if let username = bridge.connectedUsername,
           !username.isEmpty,
           username != "root" {
            return await bridge.firstExistingHomeDirectoryCandidate(for: username)
        }
        guard let profileID = lastConnectedProfileID ?? bridge.connectedProfileID,
              let profile = connectionList.profiles.first(where: { $0.id == profileID }),
              !profile.isRootUser
        else {
            return nil
        }
        return await bridge.firstExistingHomeDirectoryCandidate(for: profile.username)
    }

    /// Updates hidden-file visibility for both panes and persists the setting.
    func setShowHiddenFiles(_ isVisible: Bool) {
        guard isVisible != showHiddenFiles else { return }
        showHiddenFiles = isVisible
        var config = settings.loadConfig()
        config.showHiddenFiles = isVisible
        settings.saveConfig(config)
        reloadLocal()
        Task { await reloadRemote() }
    }

    func reloadRemote() async {
        cachedDisplayedRemoteItems = nil
        guard bridge.isConnected else {
            remoteItems = []
            isLoadingRemote = false
            return
        }

        remoteLoadGeneration += 1
        let generation = remoteLoadGeneration
        let path = remotePath
        isLoadingRemote = true

        do {
            let items = try await bridge.listDirectory(path: path)
            let filtered = items.filter { item in
                guard RemotePath.pathMatchesEntry(
                    parent: path,
                    entryPath: item.path,
                    name: item.name
                ) else {
                    return false
                }
                return showHiddenFiles || !item.name.hasPrefix(".")
            }
            // A stale load must not clear the flag of the newer request.
            guard generation == remoteLoadGeneration, path == remotePath else { return }
            remoteItems = filtered
            isLoadingRemote = false
        } catch {
            guard generation == remoteLoadGeneration else { return }
            isLoadingRemote = false
            errorMessage = error.dockBridgeUserMessage
            if error.isConnectionLost {
                remoteItems = []
            }
        }
    }

    func navigateRemote(into item: RemoteFileRecord) {
        guard item.isDirectory, let path = try? RemotePath.directoryPath(item.path) else { return }
        applyRemotePath(path)
            selectedRemoteItemIDs = []
    }

    func navigateRemote(to path: String) {
        guard let normalized = try? RemotePath.directoryPath(path) else { return }
        applyRemotePath(normalized)
            selectedRemoteItemIDs = []
    }

    func navigateRemoteUp() {
        guard remotePath != "/" else { return }
        guard let parent = try? RemotePath.parent(of: remotePath),
              let path = try? RemotePath.directoryPath(parent) else { return }
        applyRemotePath(path)
            selectedRemoteItemIDs = []
    }

    func navigateRemoteBack() {
        guard let path = remoteHistory.goBack() else { return }
        applyRemotePath(path, recordHistory: false)
            selectedRemoteItemIDs = []
    }

    func navigateRemoteForward() {
        guard let path = remoteHistory.goForward() else { return }
        applyRemotePath(path, recordHistory: false)
            selectedRemoteItemIDs = []
    }

    // MARK: - Focus-aware navigation (Issue #581)

    var canNavigateUpForFocusedPane: Bool {
        switch focusedGoToPathPane {
        case .local: return canNavigateLocalUp
        case .remote: return bridge.isConnected && canNavigateRemoteUp
        }
    }

    var canNavigateBackForFocusedPane: Bool {
        switch focusedGoToPathPane {
        case .local: return canNavigateLocalBack
        case .remote: return bridge.isConnected && canNavigateRemoteBack
        }
    }

    var canNavigateForwardForFocusedPane: Bool {
        switch focusedGoToPathPane {
        case .local: return canNavigateLocalForward
        case .remote: return bridge.isConnected && canNavigateRemoteForward
        }
    }

    func navigateUpForFocusedPane() {
        switch focusedGoToPathPane {
        case .local: navigateLocalUp()
        case .remote: navigateRemoteUp()
        }
    }

    func navigateBackForFocusedPane() {
        switch focusedGoToPathPane {
        case .local: navigateLocalBack()
        case .remote: navigateRemoteBack()
        }
    }

    func navigateForwardForFocusedPane() {
        switch focusedGoToPathPane {
        case .local: navigateLocalForward()
        case .remote: navigateRemoteForward()
        }
    }

    private func applyRemotePath(_ path: String, recordHistory: Bool = true) {
        isApplyingNavigationHistory = !recordHistory
        remotePath = path
        isApplyingNavigationHistory = false
        // Clear the previous directory's listing immediately so a user cannot
        // act on stale rows while the new directory loads.
        remoteItems = []
        isLoadingRemote = true
    }

    var localTableItems: [LocalFileItem] {
        var items = localItems
        if canNavigateLocalUp {
            items.insert(LocalFileItem(parentOf: localPath), at: 0)
        }
        if !localFilter.isEmpty {
            items = items.filter { item in
                item.isParentDirectory
                    || item.name.localizedCaseInsensitiveContains(localFilter)
            }
        }
        return items
    }

    var remoteTableItems: [RemoteFileRecord] {
        var items = remoteItems
        if canNavigateRemoteUp, let parent = RemoteFileRecord.parentEntry(for: remotePath) {
            items.insert(parent, at: 0)
        }
        if !remoteFilter.isEmpty {
            items = items.filter { item in
                item.isParentDirectory
                    || item.name.localizedCaseInsensitiveContains(remoteFilter)
            }
        }
        return items
    }

    var displayedLocalItemsIndex: FileDropValidation.DisplayedLocalItems {
        if let cached = cachedDisplayedLocalItems {
            return cached
        }
        let index = FileDropValidation.DisplayedLocalItems(
            localTableItems,
            normalizePath: localDropPathNormalizer
        )
        cachedDisplayedLocalItems = index
        return index
    }

    var displayedRemoteItemsIndex: FileDropValidation.DisplayedRemoteItems {
        if let cached = cachedDisplayedRemoteItems {
            return cached
        }
        let index = FileDropValidation.DisplayedRemoteItems(
            remoteTableItems,
            normalizePath: remoteDropPathNormalizer
        )
        cachedDisplayedRemoteItems = index
        return index
    }

    func openLocalTableItem(_ item: LocalFileItem) {
        if item.isParentDirectory {
            navigateLocalUp()
        } else if item.isDirectory {
            navigateLocal(into: item)
        } else {
            openLocalFile(item)
        }
    }

    /// Opens a local file in its default app (Issue #228).
    func openLocalFile(_ item: LocalFileItem) {
        guard !item.isDirectory else {
            navigateLocal(into: item)
            return
        }
        SystemWorkspaceService.open(item.url)
    }

    /// Previews a local file with the system Quick Look panel (Issue #228).
    func quickLookLocalFile(_ item: LocalFileItem) {
        guard !item.isDirectory else { return }
        QuickLookPresenter.shared.preview(url: item.url)
    }

    /// Downloads a remote file into a dedicated temp directory, then watches
    /// the local copy and uploads saves back to the same connection.
    func openRemoteFile(_ item: RemoteFileRecord) async {
        guard !item.isDirectory else {
            navigateRemote(into: item)
            return
        }
        await remoteEditStore.openRemoteFile(item)
    }

    @discardableResult
    func trackRemoteEditFile(
        localURL: URL,
        remotePath: String,
        connectionIdentity: String? = nil
    ) -> RemoteEditSession? {
        remoteEditStore.trackRemoteEditFile(
            localURL: localURL,
            remotePath: remotePath,
            connectionIdentity: connectionIdentity
        )
    }

    func startRemoteEditMonitoring() {
        remoteEditStore.startRemoteEditMonitoring()
    }

    func stopRemoteEditMonitoring() {
        remoteEditStore.stopRemoteEditMonitoring()
    }

    func stopRemoteEditSession(_ session: RemoteEditSession) {
        remoteEditStore.stopRemoteEditSession(session)
    }

    func stopAllRemoteEditSessions() {
        remoteEditStore.stopAllRemoteEditSessions()
    }

    func retryRemoteEditSession(id: UUID) async {
        await remoteEditStore.retryRemoteEditSession(id: id)
    }

    func checkRemoteEditSessions() async {
        await remoteEditStore.checkRemoteEditSessions()
    }

    func cleanupRemoteOpenTemp() {
        remoteEditStore.cleanupRemoteOpenTemp()
    }

    static func normalizedEndpointIdentity(_ endpoint: String) -> String {
        RemoteEditSessionStore.normalizedEndpointIdentity(endpoint)
    }

    func openRemoteTableItem(_ item: RemoteFileRecord) {
        if item.isParentDirectory {
            navigateRemoteUp()
        } else if item.isDirectory {
            navigateRemote(into: item)
        } else {
            Task { await openRemoteFile(item) }
        }
    }

    func uploadSelected() async {
        guard !selectedLocalItems.isEmpty else { return }
        // Capture the destination once so a folder change during the batch
        // cannot silently retarget the remaining files (issue #574).
        let destination = remotePath
        for item in selectedLocalItems {
            await upload(localURL: item.url, toRemoteDirectory: destination)
        }
    }

    func downloadSelected() async {
        guard !selectedRemoteItems.isEmpty else { return }
        // Capture the destination once (issue #574).
        let destination = localPath
        for item in selectedRemoteItems {
            await download(remotePath: item.path, toLocalDirectory: destination)
        }
    }

    @discardableResult
    func upload(localURL: URL, toRemoteDirectory: String?) async -> Bool {
        guard bridge.isConnected else {
            errorMessage = String(localized: "Not connected to a remote host.")
            return false
        }

        let fileName = localURL.lastPathComponent
        // Resolve the destination ONCE, before the transfer. `nil` means the
        // currently displayed remote folder; `"/"` always means the root — it
        // is NOT rewritten to the current folder (that caused `..`-row drops
        // to land in the wrong directory). The resolved value is captured by
        // the transfer closure, so a concurrent upload cannot overwrite it.
        let normalizedDirectory: String
        let destinationPath: String
        do {
            let directory = toRemoteDirectory ?? remotePath
            normalizedDirectory = try RemotePath.normalize(directory)
            destinationPath = RemotePath.join(normalizedDirectory, fileName)
        } catch {
            errorMessage = error.dockBridgeUserMessage
            return false
        }

        return await runTransferOrAsk(
            destinationPath: destinationPath,
            destinationSide: .remote
        ) { overwritePolicy in
            // do NOT call prepareRemoteWorkingDirectory() here: it rewrites
            // `remotePath` (when browsing "/") and would change the target.
            do {
                try await self.bridge.upload(
                    localPath: localURL.path,
                    remoteDirectory: normalizedDirectory,
                    overwritePolicy: overwritePolicy
                )
                await self.transferQueue.refresh()
                await self.reloadRemote()
                return true
            } catch {
                self.errorMessage = error.dockBridgeUserMessage
                return false
            }
        }
    }

    @discardableResult
    func download(remotePath: String, toLocalDirectory: URL) async -> Bool {
        guard bridge.isConnected else {
            errorMessage = String(localized: "Not connected to a remote host.")
            return false
        }

        let fileName = (remotePath as NSString).lastPathComponent
        let destinationPath = toLocalDirectory.appendingPathComponent(fileName).path

        return await runTransferOrAsk(
            destinationPath: destinationPath,
            destinationSide: .local
        ) { overwritePolicy in
            do {
                let normalizedRemotePath = try RemotePath.normalize(remotePath)
                try await self.bridge.download(
                    remotePath: normalizedRemotePath,
                    localDirectory: toLocalDirectory.path,
                    overwritePolicy: overwritePolicy
                )
                await self.transferQueue.refresh()
                self.reloadLocal()
                return true
            } catch {
                self.errorMessage = error.dockBridgeUserMessage
                return false
            }
        }
    }

    func confirmOverwriteAsk() {
        showOverwriteAsk = false
        let continuation = overwriteAskContinuation
        overwriteAskContinuation = nil
        overwriteAskDestination = ""
        continuation?.resume(returning: true)
    }

    func cancelOverwriteAsk() {
        showOverwriteAsk = false
        let continuation = overwriteAskContinuation
        overwriteAskContinuation = nil
        overwriteAskDestination = ""
        continuation?.resume(returning: false)
    }

    /// Whether the transfer destination lives on the remote host or the local filesystem.
    private enum TransferDestinationSide {
        case remote
        case local
    }

    private func runTransferOrAsk(
        destinationPath: String,
        destinationSide: TransferDestinationSide,
        perform: @escaping (ResolvedTransferOverwritePolicy) async -> Bool
    ) async -> Bool {
        let policy = settings.loadConfig().transferOverwritePolicy

        switch policy {
        case .replace:
            errorMessage = nil
            return await perform(.replace)

        case .failIfExists:
            let destinationState = await destinationExists(
                at: destinationPath,
                side: destinationSide
            )
            if destinationState == true {
                errorMessage = String(localized: "A file already exists at the destination.")
                return false
            }
            if destinationState == nil {
                overwriteAskDestination = destinationPath
                showOverwriteAsk = true
                let replace = await withCheckedContinuation { continuation in
                    overwriteAskContinuation = continuation
                }
                return replace ? await perform(.replace) : false
            }
            errorMessage = nil
            return await perform(.failIfExists)

        case .ask:
            if await destinationExists(at: destinationPath, side: destinationSide) != false {
                overwriteAskDestination = destinationPath
                showOverwriteAsk = true
                let replace = await withCheckedContinuation { continuation in
                    overwriteAskContinuation = continuation
                }
                return replace ? await perform(.replace) : false
            }
            errorMessage = nil
            // If a destination appears after the UI pre-check, fail safely
            // instead of overwriting a file the user was never asked about.
            return await perform(.failIfExists)
        }
    }

    private func destinationExists(
        at path: String,
        side: TransferDestinationSide
    ) async -> Bool? {
        switch side {
        case .remote:
            return await remoteDestinationExists(path: path)
        case .local:
            return FileManager.default.fileExists(atPath: path)
        }
    }

    /// `true` and `false` are conclusive; `nil` means the check could not run.
    private func remoteDestinationExists(path: String) async -> Bool? {
        guard let parent = try? RemotePath.parent(of: path) else { return nil }
        let name = (path as NSString).lastPathComponent
        guard let items = try? await bridge.listDirectory(path: parent) else { return nil }
        return items.contains { $0.name == name && !$0.isParentDirectory }
    }

    func moveLocalItem(from source: URL, toDirectory directory: URL) async throws {
        guard FileDropValidation.canMoveLocalItem(from: source, to: directory) else {
            throw FileDropError.invalidMove
        }

        let destination = directory.appendingPathComponent(source.lastPathComponent)
        try await BlockingWork.run(priority: .userInitiated) {
            // Re-validate on the worker immediately before the file operation.
            guard FileDropValidation.canMoveLocalItem(from: source, to: directory) else {
                throw FileDropError.invalidMove
            }
            try FileManager.default.moveItem(at: source, to: destination)
        }
        reloadLocal()
    }

    @discardableResult
    func moveRemoteItem(from source: String, toDirectory directory: String) async -> Bool {
        guard bridge.isConnected else {
            errorMessage = String(localized: "Not connected to a remote host.")
            return false
        }

        guard FileDropValidation.canMoveRemoteItem(from: source, to: directory) else {
            errorMessage = FileDropError.invalidMove.localizedDescription
            return false
        }

        let name = (source as NSString).lastPathComponent
        let destination = RemotePath.join(directory, name)

        do {
            // Refuse to silently replace an existing item at the destination
            // (issue #694). The rename must be re-issued by the user after
            // resolving the conflict.
            guard let destinationExists = await remoteDestinationExists(path: destination) else {
                errorMessage = String(localized: "Unable to check the remote destination. Try again.")
                return false
            }
            if destinationExists {
                errorMessage = String(localized: "A file already exists at the destination.")
                return false
            }
            // The pre-check is not atomic with the rename; a no-overwrite
            // rename rejects a destination created in the meantime instead of
            // silently replacing it (issue #1155).
            try await bridge.renameRemoteNoOverwrite(from: source, to: destination)
            await reloadRemote()
            return true
        } catch {
            errorMessage = error.dockBridgeUserMessage
            return false
        }
    }

    func requestDeleteRemote(item: RemoteFileRecord) {
        // Remote deletion is irreversible, so confirmation cannot be disabled.
        pendingDeleteRemotePath = item.path
        showDeleteConfirmation = true
    }

    func confirmDeleteRemote() async {
        guard let path = pendingDeleteRemotePath else { return }
        pendingDeleteRemotePath = nil
        showDeleteConfirmation = false
        await deleteRemote(path: path)
    }

    private func deleteRemote(path: String) async {
        do {
            try await bridge.deleteRemote(path: path)
            await reloadRemote()
        } catch {
            errorMessage = error.dockBridgeUserMessage
        }
    }

    func beginRename(item: RemoteFileRecord) {
        renameTarget = item
        renameText = item.name
    }

    func commitRename() async {
        guard let target = renameTarget else { return }
        let name = renameText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard RemotePath.isValidEntryName(name) else {
            errorMessage = RemoteEntryNameError.invalidCharacters.localizedDescription
            return
        }
        guard name != target.name else {
            renameTarget = nil
            renameText = ""
            return
        }
        guard let parent = try? RemotePath.parent(of: target.path) else {
            errorMessage = RemotePathError.invalidPath(target.path).localizedDescription
            return
        }
        let newPath = RemotePath.join(parent, name)

        do {
            // Refuse to silently replace an existing item (issue #694).
            guard let destinationExists = await remoteDestinationExists(path: newPath) else {
                errorMessage = String(localized: "Unable to check the remote destination. Try again.")
                return
            }
            if destinationExists {
                errorMessage = String(localized: "A file already exists at the destination.")
                return
            }
            // Same non-atomic check-then-rename window as moveRemoteItem;
            // reject a concurrently created destination (issue #1155).
            try await bridge.renameRemoteNoOverwrite(from: target.path, to: newPath)
            renameTarget = nil
            renameText = ""
            await reloadRemote()
        } catch {
            errorMessage = error.dockBridgeUserMessage
        }
    }

    func commitMkdir() async {
        let name = mkdirName.trimmingCharacters(in: .whitespacesAndNewlines)
        guard RemotePath.isValidEntryName(name) else {
            errorMessage = RemoteEntryNameError.invalidCharacters.localizedDescription
            return
        }
        let path = RemotePath.join(remotePath, name)

        do {
            try await bridge.mkdirRemote(path: path)
            mkdirName = ""
            showMkdirPrompt = false
            await reloadRemote()
        } catch {
            errorMessage = error.dockBridgeUserMessage
        }
    }

    // MARK: - Focus-aware file operations (Issue #581)

    var canRequestDeleteForFocusedPane: Bool {
        switch focusedGoToPathPane {
        case .local:
            return selectedLocalTableItem?.isParentDirectory == false
        case .remote:
            return bridge.isConnected
                && selectedRemoteItemIDs.count == 1
                && selectedRemoteTableItem?.isParentDirectory == false
        }
    }

    func requestNewFolderForFocusedPane() {
        switch focusedGoToPathPane {
        case .local:
            showLocalMkdirPrompt = true
        case .remote:
            showMkdirPrompt = true
        }
    }

    func requestDeleteForFocusedPane() {
        switch focusedGoToPathPane {
        case .local:
            guard let item = selectedLocalTableItem, !item.isParentDirectory else { return }
            Task { await trashLocalItems([item]) }
        case .remote:
            guard bridge.isConnected,
                  let item = selectedRemoteTableItem,
                  !item.isParentDirectory else { return }
            requestDeleteRemote(item: item)
        }
    }

    // MARK: - Local pane operations (Issue #341)

    /// Moves the given local items to the Trash (recoverable).
    func trashLocalItems(_ items: [LocalFileItem]) async {
        var failedNames: [String] = []
        var trashedIDs: Set<String> = []
        let trashItem = trashLocalItemOperation

        for item in items where !item.isParentDirectory {
            do {
                try await BlockingWork.run(priority: .userInitiated) {
                    try trashItem(item.url)
                }
                trashedIDs.insert(item.id)
            } catch {
                failedNames.append(item.name)
                AppLogging.ui.error(
                    "failed to trash local item \(item.name, privacy: .public): \(error.localizedDescription, privacy: .public)"
                )
            }
        }

        selectedLocalItemIDs.subtract(trashedIDs)
        if !failedNames.isEmpty {
            errorMessage = String(
                format: String(localized: "Failed to move to Trash: %@"),
                failedNames.joined(separator: ", ")
            )
        }
        reloadLocal()
    }

    func beginLocalRename(item: LocalFileItem) {
        localRenameTarget = item
        localRenameText = item.name
    }

    func commitLocalRename() async {
        guard let target = localRenameTarget else { return }
        let name = localRenameText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard RemotePath.isValidEntryName(name) else {
            errorMessage = RemoteEntryNameError.invalidCharacters.localizedDescription
            return
        }
        guard name != target.name else {
            localRenameTarget = nil
            localRenameText = ""
            return
        }
        let newURL = target.url.deletingLastPathComponent()
            .appendingPathComponent(name)
        // Guard against overwriting an existing item before the move. A
        // destination collision would otherwise surface only as a generic
        // move error.
        if name.caseInsensitiveCompare(target.name) != .orderedSame,
           FileManager.default.fileExists(atPath: newURL.path) {
            errorMessage = String(
                format: String(localized: "A file or folder named '%@' already exists."),
                name
            )
            return
        }
        do {
            try await BlockingWork.run(priority: .userInitiated) {
                try FileManager.default.moveItem(at: target.url, to: newURL)
            }
            if selectedLocalItemIDs.remove(target.id) != nil {
                selectedLocalItemIDs.insert(newURL.path)
            }
            localRenameTarget = nil
            localRenameText = ""
            reloadLocal()
        } catch {
            errorMessage = Self.localFileOperationMessage(for: error, name: name)
        }
    }

    func beginLocalMkdir() {
        localMkdirName = ""
        showLocalMkdirPrompt = true
    }

    func commitLocalMkdir() async {
        let name = localMkdirName.trimmingCharacters(in: .whitespacesAndNewlines)
        guard RemotePath.isValidEntryName(name) else {
            errorMessage = RemoteEntryNameError.invalidCharacters.localizedDescription
            return
        }
        let directoryURL = localPath.appendingPathComponent(name, isDirectory: true)
        do {
            try await BlockingWork.run(priority: .userInitiated) {
                try FileManager.default.createDirectory(
                    at: directoryURL,
                    withIntermediateDirectories: false
                )
            }
            localMkdirName = ""
            showLocalMkdirPrompt = false
            reloadLocal()
        } catch {
            errorMessage = Self.localFileOperationMessage(for: error, name: name)
        }
    }

    private static func localFileOperationMessage(for error: Error, name: String) -> String {
        let cocoaError = error as NSError
        if cocoaError.domain == NSCocoaErrorDomain,
           cocoaError.code == NSFileWriteFileExistsError {
            return String(
                format: String(localized: "A file or folder named '%@' already exists."),
                name
            )
        }
        return error.localizedDescription
    }

    // MARK: - Error recovery actions (Issue #225)

    enum ErrorRecoveryKind {
        case none
        case reconnect
        case editConnection
        case showInQueue
    }

    var errorRecoveryKind: ErrorRecoveryKind {
        guard let message = errorMessage else { return .none }
        return Self.recoveryKind(for: message, isDisconnected: !bridge.isConnected)
    }

    /// True when the primary recovery button can run (profile required for reconnect/edit).
    var canPerformErrorRecoveryAction: Bool {
        switch errorRecoveryKind {
        case .editConnection, .reconnect:
            return recoveryConnectionProfile != nil
        case .showInQueue, .none:
            return true
        }
    }

    static func recoveryKind(for message: String, isDisconnected: Bool) -> ErrorRecoveryKind {
        let lowered = message.lowercased()
        let localizedAuthenticationMessages = [
            String(localized: "Check the username and password."),
            String(localized: "Select the private key with Browse…. A security-scoped bookmark is required."),
            String(localized: "Access to the private key was denied. Open the connection settings and use Browse… to select the key again."),
        ]
        if localizedAuthenticationMessages.contains(message) {
            return .editConnection
        }
        // Auth / credential failures only — not filesystem "permission denied".
        if lowered.contains("authentication")
            || lowered.contains("auth failed")
            || lowered.contains("username and password")
            || lowered.contains("passphrase")
            || lowered.contains("credentials")
            || lowered.contains("private key")
            || (lowered.contains("password") && !lowered.contains("write permission")) {
            return .editConnection
        }
        let localizedTransferMessages = [
            String(localized: "You do not have write permission on the remote side. Check the remote working directory."),
            String(localized: "Unable to create the remote working directory. Check the path and write permissions."),
            String(localized: "The remote destination directory does not exist. Open a valid directory in the remote pane and try again."),
        ]
        if localizedTransferMessages.contains(message) {
            return .showInQueue
        }
        // Transfer-oriented failures → reveal the queue (Retry lives there).
        if lowered.contains("upload")
            || lowered.contains("download")
            || lowered.contains("transfer")
            || lowered.contains("write permission")
            || lowered.contains("destination directory") {
            return .showInQueue
        }
        if isDisconnected {
            return .reconnect
        }
        return .none
    }

    static func profileMentioned(
        in message: String?,
        profiles: [ConnectionProfile]
    ) -> ConnectionProfile? {
        guard let message, !message.isEmpty else { return nil }
        let lowered = message.lowercased()

        let endpointMatches = profiles.filter {
            lowered.contains($0.endpointLabel.lowercased())
        }
        if endpointMatches.count == 1 { return endpointMatches[0] }

        let userHostMatches = profiles.filter {
            lowered.contains("\($0.username)@\($0.host)".lowercased())
        }
        if userHostMatches.count == 1 { return userHostMatches[0] }

        let namedMatches = profiles.filter {
            !$0.name.isEmpty && lowered.contains($0.name.lowercased())
        }
        if namedMatches.count == 1 { return namedMatches[0] }

        let hostMatches = profiles.filter {
            lowered.contains($0.host.lowercased())
        }
        if hostMatches.count == 1 { return hostMatches[0] }

        return nil
    }

    func reconnect() {
        guard let profile = recoveryConnectionProfile else { return }
        if bridge.isConnected {
            Task {
                await connectionList.disconnect()
                await connectionList.connect(profile: profile)
            }
        } else {
            connectionList.requestConnect(profile: profile)
        }
        errorMessage = nil
    }

    func revealTransferQueue() {
        shouldRevealTransferQueue = true
        errorMessage = nil
    }

    /// Resumes any pending overwrite confirmation so a batch transfer awaiting
    /// user input does not hang when the view model is torn down.
    deinit {
        if let continuation = overwriteAskContinuation {
            overwriteAskContinuation = nil
            continuation.resume(returning: false)
        }
    }
}


extension MainViewModel: RemoteEditSessionStoreDelegate {
    func downloadForRemoteEdit(remotePath: String, toLocalDirectory directory: URL) async -> Bool {
        await download(remotePath: remotePath, toLocalDirectory: directory)
    }

    func remoteEditDidUpload(in remoteDirectory: String) async {
        await transferQueue.refresh()
        if remotePath == remoteDirectory {
            await reloadRemote()
        }
    }
}
