import AppKit
import Combine
import Foundation
import os

private struct FilteredFileItemsCache<Item> {
    private var inputVersion: Int?
    private var filter = ""
    private var cachedItems: [Item]?
    /// Identity of the filtered output consumed by the sorted-items cache.
    private(set) var revision = 0

    mutating func items(
        inputVersion: Int,
        source: [Item],
        filter: String,
        name: (Item) -> String
    ) -> [Item] {
        if self.inputVersion == inputVersion, self.filter == filter, let cachedItems {
            return cachedItems
        }
        revision += 1
        let output: [Item]
        if filter.isEmpty {
            output = source
        } else {
            output = source.filter { item in
                name(item).localizedCaseInsensitiveContains(filter)
            }
        }
        self.inputVersion = inputVersion
        self.filter = filter
        cachedItems = output
        return output
    }
}

private struct FolderFirstSortedItemsCache<Item> {
    private var sourceRevision: Int?
    private var sortOrder: [KeyPathComparator<Item>] = []
    private var cachedItems: [Item]?
    #if DEBUG
    private(set) var computationCount = 0
    #endif

    mutating func items(
        sourceRevision: Int,
        source: [Item],
        sortOrder: [KeyPathComparator<Item>],
        isDirectory: (Item) -> Bool
    ) -> [Item] {
        if self.sourceRevision == sourceRevision,
           self.sortOrder == sortOrder,
           let cachedItems {
            return cachedItems
        }
        #if DEBUG
        computationCount += 1
        #endif
        // INVARIANT: KeyPathComparator cannot order Bool; use a stable partition after the column sort.
        var directories: [Item] = []
        var files: [Item] = []
        for item in source.sorted(using: sortOrder) {
            if isDirectory(item) {
                directories.append(item)
            } else {
                files.append(item)
            }
        }
        let output = directories + files
        self.sourceRevision = sourceRevision
        self.sortOrder = sortOrder
        cachedItems = output
        return output
    }
}

@MainActor
final class MainViewModel: ObservableObject {
    private static let remoteOpenTempFolderName = "DockBridge-open"
    private static let remoteOpenScopedTempFolderName = ".DockBridge-open"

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
            localFileItemsVersion += 1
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
            remoteFileItemsVersion += 1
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
    private var localFileItemsVersion = 0
    private var remoteFileItemsVersion = 0
    private var localFilteredItemsCache = FilteredFileItemsCache<LocalFileItem>()
    private var remoteFilteredItemsCache = FilteredFileItemsCache<RemoteFileRecord>()
    private var localSortedItemsCache = FolderFirstSortedItemsCache<LocalFileItem>()
    private var remoteSortedItemsCache = FolderFirstSortedItemsCache<RemoteFileRecord>()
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
        return ErrorRecoveryClassifier.profileMentioned(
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
        switch GoToPathResolver.resolveLocal(path) {
        case .ignore:
            return
        case .navigate(let url):
            navigateLocal(to: url.path)
        case .missing(let path):
            let format = String(localized: "No such local folder: %@")
            errorMessage = String(format: format, path)
        }
    }

    private func goToRemotePath(_ path: String) {
        switch GoToPathResolver.resolveRemote(path) {
        case .ignore:
            return
        case .navigate(let directory):
            navigateRemote(to: directory)
        case .invalid(let path):
            let format = String(localized: "Invalid remote path: %@")
            errorMessage = String(format: format, path)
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
    typealias LocalItemsLoader = @Sendable (URL, Bool) throws -> [LocalFileItem]

    private let pathBookmarkService: PathBookmarkService
    private let trashLocalItemOperation: @Sendable (URL) throws -> Void
    private let localItemsLoader: LocalItemsLoader
    private let downloadDirectoryChooser: () -> URL?
    private let isSandboxed: Bool
    private let containerHomeURL: URL
    private var localInfoLoadGeneration = 0
    private var defaultLocalAccessURL: URL?
    /// Access independently retained for external-edit files so changing the
    /// mutable default folder cannot revoke their active security scope.
    private var remoteEditAccessRoots = Set<URL>()
    private var lastAppliedDefaultLocalPath: String
    private var lastAppliedDefaultLocalBookmark: Data?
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
        openFileOperation: @escaping (URL) -> Bool = { SystemWorkspaceService.open($0) },
        localItemsLoader: @escaping LocalItemsLoader = { directory, includesHiddenFiles in
            try LocalFileItem.list(directory: directory, showHiddenFiles: includesHiddenFiles)
        },
        downloadDirectoryChooser: (() -> URL?)? = nil,
        isSandboxed: Bool? = nil,
        containerHomeURL: URL? = nil
    ) {
        self.settings = settings
        self.bookmarkService = bookmarkService
        self.pathBookmarkService = PathBookmarkService(
            store: pathBookmarkStore,
            bookmarkService: bookmarkService
        )
        self.bridge = bridge
        self.connectionList = connectionList
        self.transferQueue = transferQueue
        self.trashLocalItemOperation = trashLocalItemOperation
        self.localItemsLoader = localItemsLoader
        self.downloadDirectoryChooser = downloadDirectoryChooser ?? {
            let panel = NSOpenPanel()
            panel.canChooseFiles = false
            panel.canChooseDirectories = true
            panel.allowsMultipleSelection = false
            panel.canCreateDirectories = true
            panel.prompt = String(localized: "Choose Download Folder")
            panel.message = String(
                localized: "Choose a folder outside the app container. macOS requires this permission so downloaded files can be opened."
            )
            guard panel.runModal() == .OK else { return nil }
            return panel.url
        }
        self.isSandboxed = isSandboxed ?? Self.isRunningInSandbox()
        self.containerHomeURL = containerHomeURL ?? DefaultLocalPathResolver.containerHomeURL()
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
        if remoteEditTempRoot == nil {
            remoteEditStore.remoteEditTempRootResolver = { [weak self] interactive in
                self?.resolvedRemoteEditTempRoot(interactive: interactive, fallbackRoot: editTempRoot)
            }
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
        remoteEditStore.$remoteEditSessions
            .sink { [weak self] sessions in
                self?.releaseUnusedRemoteEditAccessRoots(for: sessions)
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

    var localReloadGenerationForTesting: Int { localLoadGeneration }

    func reloadLocal() {
        cachedDisplayedLocalItems = nil
        let directory = localPath
        let includesHiddenFiles = showHiddenFiles
        localLoadGeneration += 1
        let generation = localLoadGeneration

        let loader = localItemsLoader
        Task {
            let items: [LocalFileItem]
            do {
                items = try await BlockingWork.run(priority: .userInitiated) {
                    try loader(directory, includesHiddenFiles)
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
            var restoredRemoteListing: (path: String, items: [RemoteFileRecord])?
            try await prepareRemoteWorkingDirectory(connectionGeneration: generation)
            guard generation == connectionGeneration, bridge.isConnected else { return }
            if let profileID = lastConnectedProfileID ?? bridge.connectedProfileID,
               let profile = connectionList.profiles.first(where: { $0.id == profileID }) {
                // A configured initial path takes priority; the last visited
                // path is only a fallback.
                let targetRemote = profile.initialRemotePath ?? profile.lastRemotePath
                if let savedRemotePath = targetRemote, !savedRemotePath.isEmpty,
                   let items = await remoteDirectoryListing(savedRemotePath) {
                    guard generation == connectionGeneration, bridge.isConnected else { return }
                    applyRemotePath(savedRemotePath, recordHistory: false)
                    remoteHistory.reset(to: savedRemotePath)
                    restoredRemoteListing = (path: savedRemotePath, items: items)
                }
            }
            await reloadRemote(prefetched: restoredRemoteListing)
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
        pathBookmarks = pathBookmarkService.bookmarks(profileID: activeProfileID)
    }

    func bookmarkCurrentLocalPath() {
        pathBookmarkService.bookmarkLocalPath(localPath, profileID: activeProfileID)
        refreshPathBookmarks()
    }

    func bookmarkCurrentRemotePath() {
        pathBookmarkService.bookmarkRemotePath(remotePath, profileID: activeProfileID)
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
        pathBookmarkService.removeBookmark(id: bookmark.id)
        refreshPathBookmarks()
    }

    private func jumpToLocalBookmark(_ bookmark: PathBookmark) {
        if bookmark.securityScopedBookmark != nil {
            do {
                if let url = try pathBookmarkService.resolveLocalAccess(for: bookmark) {
                    applyLocalPath(url)
                    return
                }
            } catch {
                errorMessage = error.dockBridgeUserMessage
            }
        }

        applyLocalPath(URL(fileURLWithPath: bookmark.path, isDirectory: true))
    }

    private func releasePathBookmarkAccess() {
        pathBookmarkService.releaseAccess()
    }

    func restorePathBookmarkAccess() {
        let bookmark = localPathBookmarks.first { $0.path == localPath.path }
        do {
            _ = try pathBookmarkService.restoreAccess(for: bookmark)
        } catch {
            errorMessage = error.dockBridgeUserMessage
        }
    }

    private func remoteDirectoryListing(_ path: String) async -> [RemoteFileRecord]? {
        try? await bridge.listDirectory(path: path)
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

    func reloadRemote(
        prefetched: (path: String, items: [RemoteFileRecord])? = nil
    ) async {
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
            let items: [RemoteFileRecord]
            if let prefetched, prefetched.path == path {
                items = prefetched.items
            } else {
                items = try await bridge.listDirectory(path: path)
            }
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

    var filteredLocalItems: [LocalFileItem] {
        localFilteredItemsCache.items(
            inputVersion: localFileItemsVersion,
            source: localItems,
            filter: localFilter,
            name: { $0.name }
        )
    }

    func sortedLocalItems(using sortOrder: [KeyPathComparator<LocalFileItem>]) -> [LocalFileItem] {
        let source = filteredLocalItems
        return localSortedItemsCache.items(
            sourceRevision: localFilteredItemsCache.revision,
            source: source,
            sortOrder: sortOrder,
            isDirectory: { $0.isDirectory }
        )
    }

    #if DEBUG
    var localFileTableCacheMetricsForTesting: (filterComputations: Int, sortComputations: Int) {
        (localFilteredItemsCache.revision, localSortedItemsCache.computationCount)
    }
    #endif

    var localTableItems: [LocalFileItem] {
        var items = filteredLocalItems
        if canNavigateLocalUp {
            items.insert(LocalFileItem(parentOf: localPath), at: 0)
        }
        return items
    }

    var filteredRemoteItems: [RemoteFileRecord] {
        remoteFilteredItemsCache.items(
            inputVersion: remoteFileItemsVersion,
            source: remoteItems,
            filter: remoteFilter,
            name: { $0.name }
        )
    }

    func sortedRemoteItems(using sortOrder: [KeyPathComparator<RemoteFileRecord>]) -> [RemoteFileRecord] {
        let source = filteredRemoteItems
        return remoteSortedItemsCache.items(
            sourceRevision: remoteFilteredItemsCache.revision,
            source: source,
            sortOrder: sortOrder,
            isDirectory: { $0.isDirectory }
        )
    }

    #if DEBUG
    var remoteFileTableCacheMetricsForTesting: (filterComputations: Int, sortComputations: Int) {
        (remoteFilteredItemsCache.revision, remoteSortedItemsCache.computationCount)
    }
    #endif

    var remoteTableItems: [RemoteFileRecord] {
        var items = filteredRemoteItems
        if canNavigateRemoteUp, let parent = RemoteFileRecord.parentEntry(for: remotePath) {
            items.insert(parent, at: 0)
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
    ) async -> RemoteEditSession? {
        await remoteEditStore.trackRemoteEditFile(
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
        guard let destination = userAccessibleDownloadDestination(proposedDestination: localPath) else { return }
        for item in selectedRemoteItems {
            await download(remotePath: item.path, toLocalDirectory: destination)
        }
    }

    /// Returns a download destination covered by a user-selected security scope.
    /// When no active scope exists, the selected folder also becomes the default
    /// local folder so macOS can restore its access on later launches.
    /// macOS hard-quarantines container-local downloads; user-selected scopes
    /// allow downloads to be written without that provenance marker.
    func userAccessibleDownloadDestination(proposedDestination: URL) -> URL? {
        guard isSandboxed else { return proposedDestination }
        if let accessRoot = defaultLocalAccessURL,
           Self.isURL(proposedDestination, sameOrInside: accessRoot) {
            return proposedDestination
        }
        return chooseUserAccessibleDownloadDestination(proposedDestination: proposedDestination)
    }

    private func chooseUserAccessibleDownloadDestination(proposedDestination: URL) -> URL? {
        guard let selectedRoot = chooseAndPersistUserAccessibleDownloadRoot() else { return nil }
        return Self.resolvedUserAccessibleDownloadDestination(
            proposedDestination: proposedDestination,
            selectedRoot: selectedRoot,
            containerHome: containerHomeURL
        )
    }

    private func chooseAndPersistUserAccessibleDownloadRoot() -> URL? {
        guard let url = downloadDirectoryChooser() else { return nil }

        guard !Self.isURL(url, sameOrInside: containerHomeURL) else {
            errorMessage = String(
                localized: "The selected folder is inside the app container. Choose a folder such as Downloads or Documents."
            )
            return nil
        }

        do {
            var config = settings.loadConfig()
            config.defaultLocalBookmark = try bookmarkService.createBookmark(for: url)
            config.defaultLocalPath = url.path
            settings.saveConfig(config)
            applyDefaultLocalConfig(config)
        } catch {
            errorMessage = error.localizedDescription
            return nil
        }

        return url
    }

    private func resolvedRemoteEditTempRoot(interactive: Bool, fallbackRoot: URL) -> URL? {
        guard isSandboxed else { return fallbackRoot }
        let accessRoot: URL
        if let existingRoot = defaultLocalAccessURL,
           !Self.isURL(existingRoot, sameOrInside: containerHomeURL) {
            accessRoot = existingRoot
        } else {
            guard interactive, let selectedRoot = chooseAndPersistUserAccessibleDownloadRoot() else { return nil }
            accessRoot = selectedRoot
        }
        if interactive, !remoteEditAccessRoots.contains(accessRoot) {
            guard bookmarkService.beginAccessing(accessRoot) else {
                errorMessage = SecurityScopedBookmarkError.accessDenied.localizedDescription
                return nil
            }
            remoteEditAccessRoots.insert(accessRoot)
        }
        return accessRoot.appendingPathComponent(Self.remoteOpenScopedTempFolderName, isDirectory: true)
    }

    private func releaseUnusedRemoteEditAccessRoots(for sessions: [RemoteEditSession]) {
        let retainedRoots = remoteEditAccessRoots
        for root in retainedRoots {
            let isInUse = sessions.contains { session in
                Self.isURL(session.localURL, sameOrInside: root)
            }
            guard !isInUse else { continue }
            bookmarkService.stopAccessing(root)
            remoteEditAccessRoots.remove(root)
        }
    }

    static func resolvedUserAccessibleDownloadDestination(
        proposedDestination: URL,
        selectedRoot: URL,
        containerHome: URL
    ) -> URL {
        if !isURL(proposedDestination, sameOrInside: containerHome),
           isURL(proposedDestination, sameOrInside: selectedRoot) {
            return proposedDestination
        }
        return selectedRoot
    }

    static func isRunningInSandbox(
        environment: [String: String] = ProcessInfo.processInfo.environment
    ) -> Bool {
        environment["APP_SANDBOX_CONTAINER_ID"] != nil
    }

    static func isURL(_ url: URL, sameOrInside root: URL) -> Bool {
        let path = url.resolvingSymlinksInPath().standardizedFileURL.path
        let rootPath = root.resolvingSymlinksInPath().standardizedFileURL.path
        let childPrefix = rootPath == "/" ? "/" : rootPath + "/"
        return path == rootPath || path.hasPrefix(childPrefix)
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
        let destinationState: Bool?
        if TransferOverwritePlanner.requiresDestinationCheck(policy) {
            destinationState = await destinationExists(at: destinationPath, side: destinationSide)
        } else {
            destinationState = nil
        }

        switch TransferOverwritePlanner.precheck(
            policy: policy,
            destinationExists: destinationState
        ) {
        case .perform(let resolvedPolicy):
            errorMessage = nil
            return await perform(resolvedPolicy)
        case .rejectExistingDestination:
            errorMessage = String(localized: "A file already exists at the destination.")
            return false
        case .askUser:
            overwriteAskDestination = destinationPath
            showOverwriteAsk = true
            let replace = await withCheckedContinuation { continuation in
                overwriteAskContinuation = continuation
            }
            return replace ? await perform(.replace) : false
        }
    }

    private func destinationExists(
        at path: String,
        side: TransferDestinationSide
    ) async -> Bool? {
        switch side {
        case .remote:
            return await RemoteNamespaceOperationService.destinationExists(bridge: bridge, path: path)
        case .local:
            return FileManager.default.fileExists(atPath: path)
        }
    }

    func moveLocalItem(from source: URL, toDirectory directory: URL) async throws {
        try await LocalFileOperationService.moveItem(from: source, toDirectory: directory)
        reloadLocal()
    }

    @discardableResult
    func moveRemoteItem(from source: String, toDirectory directory: String) async -> Bool {
        do {
            try await RemoteNamespaceOperationService.moveItem(
                bridge: bridge,
                from: source,
                toDirectory: directory
            )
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
            try await RemoteNamespaceOperationService.deleteItem(bridge: bridge, path: path)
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
        guard name != target.name else {
            renameTarget = nil
            renameText = ""
            return
        }
        do {
            try await RemoteNamespaceOperationService.renameItem(
                bridge: bridge,
                targetPath: target.path,
                to: name
            )
            renameTarget = nil
            renameText = ""
            await reloadRemote()
        } catch {
            errorMessage = error.dockBridgeUserMessage
        }
    }

    func commitMkdir() async {
        let name = mkdirName.trimmingCharacters(in: .whitespacesAndNewlines)
        do {
            try await RemoteNamespaceOperationService.makeDirectory(
                bridge: bridge,
                named: name,
                in: remotePath
            )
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
                try await LocalFileOperationService.trashItem(at: item.url, using: trashItem)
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
        guard EntryNameValidator.isValidSingleComponent(name) else {
            errorMessage = LocalFileOperationError.invalidName.localizedDescription
            return
        }
        guard name != target.name else {
            localRenameTarget = nil
            localRenameText = ""
            return
        }
        do {
            let newURL = try await LocalFileOperationService.renameItem(
                at: target.url,
                to: name,
                originalName: target.name
            )
            if selectedLocalItemIDs.remove(target.id) != nil {
                selectedLocalItemIDs.insert(newURL.path)
            }
            localRenameTarget = nil
            localRenameText = ""
            reloadLocal()
        } catch {
            errorMessage = LocalFileOperationService.userMessage(for: error, name: name)
        }
    }

    func beginLocalMkdir() {
        localMkdirName = ""
        showLocalMkdirPrompt = true
    }

    func commitLocalMkdir() async {
        let name = localMkdirName.trimmingCharacters(in: .whitespacesAndNewlines)
        guard EntryNameValidator.isValidSingleComponent(name) else {
            errorMessage = LocalFileOperationError.invalidName.localizedDescription
            return
        }
        do {
            _ = try await LocalFileOperationService.makeDirectory(named: name, in: localPath)
            localMkdirName = ""
            showLocalMkdirPrompt = false
            reloadLocal()
        } catch {
            errorMessage = LocalFileOperationService.userMessage(for: error, name: name)
        }
    }

    // MARK: - Error recovery actions (Issue #225)

    var errorRecoveryKind: ErrorRecoveryKind {
        guard let message = errorMessage else { return .none }
        return ErrorRecoveryClassifier.recoveryKind(for: message, isDisconnected: !bridge.isConnected)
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
    /// user input does not hang when the view model is torn down, and releases
    /// security scopes retained by the view model exactly once.
    deinit {
        for root in remoteEditAccessRoots {
            bookmarkService.stopAccessing(root)
        }
        if let scopedURL = defaultLocalAccessURL {
            bookmarkService.stopAccessing(scopedURL)
        }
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
