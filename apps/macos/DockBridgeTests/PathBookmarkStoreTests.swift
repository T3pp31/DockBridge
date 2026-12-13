import XCTest
@testable import DockBridge

final class PathBookmarkStoreTests: XCTestCase {
    private var defaults: UserDefaults!
    private var store: PathBookmarkStore!

    override func setUp() {
        super.setUp()
        defaults = UserDefaults(suiteName: "PathBookmarkStoreTests")!
        defaults.removePersistentDomain(forName: "PathBookmarkStoreTests")
        store = PathBookmarkStore(defaults: defaults)
    }

    func testAddAndFilterBookmarksByPaneAndProfile() {
        let profileID = UUID()
        store.add(PathBookmark(name: "Home", path: "/home/user", pane: .remote, profileID: profileID))
        store.add(PathBookmark(name: "Downloads", path: "/Users/me/Downloads", pane: .local, profileID: profileID))
        store.add(PathBookmark(name: "Other", path: "/tmp", pane: .local, profileID: UUID()))

        XCTAssertEqual(store.bookmarks(for: .remote, profileID: profileID).map(\.name), ["Home"])
        XCTAssertEqual(store.bookmarks(for: .local, profileID: profileID).map(\.name), ["Downloads"])
    }

    func testRemoveBookmark() {
        let bookmark = PathBookmark(name: "Docs", path: "/Users/me/Documents", pane: .local)
        store.add(bookmark)
        store.remove(id: bookmark.id)
        XCTAssertTrue(store.load().isEmpty)
    }

    func testPersistsSecurityScopedBookmarkData() {
        let scoped = Data([1, 2, 3, 4])
        store.add(PathBookmark(
            name: "Docs",
            path: "/Users/me/Documents",
            pane: .local,
            securityScopedBookmark: scoped
        ))

        let loaded = store.load()
        XCTAssertEqual(loaded.count, 1)
        XCTAssertEqual(loaded.first?.securityScopedBookmark, scoped)
    }

    func testDecodesLegacyBookmarksWithoutSecurityScopedData() throws {
        let legacy = """
        [{"id":"00000000-0000-0000-0000-000000000001","name":"Home","path":"/home","pane":"remote","profileID":null}]
        """.data(using: .utf8)!
        defaults.set(legacy, forKey: "pathBookmarks")

        let loaded = store.load()
        XCTAssertEqual(loaded.count, 1)
        XCTAssertEqual(loaded.first?.name, "Home")
        XCTAssertNil(loaded.first?.securityScopedBookmark)
    }

    func testCachedBookmarksAreReusedUntilTheStoredDataChanges() {
        // Given: bookmarks loaded once and cached
        let profileID = UUID()
        store.add(PathBookmark(name: "Home", path: "/home/user", pane: .remote, profileID: profileID))
        XCTAssertEqual(store.bookmarks(for: .remote, profileID: profileID).map(\.name), ["Home"])

        // When: the underlying data is replaced by another writer
        let external = """
        [{"id":"00000000-0000-0000-0000-000000000002","name":"External","path":"/external","pane":"remote","profileID":null}]
        """.data(using: .utf8)!
        defaults.set(external, forKey: "pathBookmarks")

        // Then: the cache is invalidated and the new contents are returned
        let loaded = store.load()
        XCTAssertEqual(loaded.map(\.name), ["External"])
        XCTAssertTrue(store.bookmarks(for: .remote, profileID: profileID).isEmpty)
    }

    func testAddUpdatesTheCacheWithoutReReadingStoredData() {
        // Given: a store whose cache already reflects the stored data
        let profileID = UUID()
        store.add(PathBookmark(name: "Home", path: "/home/user", pane: .remote, profileID: profileID))
        _ = store.load()

        // When: adding another bookmark
        store.add(PathBookmark(name: "Logs", path: "/var/log", pane: .remote, profileID: profileID))

        // Then: both are visible without a stale read
        XCTAssertEqual(
            store.bookmarks(for: .remote, profileID: profileID).map(\.name),
            ["Home", "Logs"]
        )
        // Every read after the writes was served from the cache.
        XCTAssertEqual(store.decodeCount, 0)
    }

    private let externalData = """
    [{"id":"00000000-0000-0000-0000-000000000002","name":"External","path":"/external","pane":"remote","profileID":null}]
    """.data(using: .utf8)!

    private func storedNames() throws -> [String] {
        let data = try XCTUnwrap(defaults.data(forKey: "pathBookmarks"))
        return try JSONDecoder().decode([PathBookmark].self, from: data).map(\.name)
    }

    func testRepeatedReadsDecodeOnceAndExternalWritesDecodeAgain() {
        defaults.set(externalData, forKey: "pathBookmarks")

        _ = store.load()
        _ = store.load()
        _ = store.bookmarks(for: .remote, profileID: nil)
        XCTAssertEqual(store.decodeCount, 1)

        let replaced = """
        [{"id":"00000000-0000-0000-0000-000000000003","name":"Replaced","path":"/r","pane":"remote","profileID":null}]
        """.data(using: .utf8)!
        defaults.set(replaced, forKey: "pathBookmarks")
        XCTAssertEqual(store.load().map(\.name), ["Replaced"])
        XCTAssertEqual(store.decodeCount, 2)
    }

    func testAddAfterExternalWriteKeepsExternalBookmarks() throws {
        store.add(PathBookmark(name: "Home", path: "/home/user", pane: .remote))
        defaults.set(externalData, forKey: "pathBookmarks")

        store.add(PathBookmark(name: "Logs", path: "/var/log", pane: .remote))

        XCTAssertEqual(try storedNames(), ["External", "Logs"])
    }

    func testRemoveAfterExternalWriteUsesExternalBookmarks() throws {
        store.add(PathBookmark(name: "Home", path: "/home/user", pane: .remote))
        defaults.set(externalData, forKey: "pathBookmarks")

        store.remove(id: UUID(uuidString: "00000000-0000-0000-0000-000000000002")!)

        XCTAssertEqual(try storedNames(), [])
    }

    func testRemovedStorageKeyResetsCache() {
        let profileID = UUID()
        store.add(PathBookmark(name: "Home", path: "/home/user", pane: .remote, profileID: profileID))
        defaults.removeObject(forKey: "pathBookmarks")

        XCTAssertTrue(store.load().isEmpty)
        XCTAssertTrue(store.bookmarks(for: .remote, profileID: profileID).isEmpty)
    }

    func testCorruptDataIsNotServedFromCacheAndIsBackedUp() {
        let profileID = UUID()
        store.add(PathBookmark(name: "Home", path: "/home/user", pane: .remote, profileID: profileID))
        let corrupt = Data("not json".utf8)
        defaults.set(corrupt, forKey: "pathBookmarks")

        XCTAssertTrue(store.load().isEmpty)
        XCTAssertTrue(store.bookmarks(for: .remote, profileID: profileID).isEmpty)
        XCTAssertEqual(defaults.data(forKey: "pathBookmarksCorruptBackup"), corrupt)
        // Failures are not cached, so every read retries the decode.
        XCTAssertEqual(store.decodeCount, 2)
    }
}

@MainActor
final class PathBookmarkServiceTests: XCTestCase {
    func testResolveLocalAccessReleasesOnlyItsOwnReferenceForSharedURL() throws {
        let target = FileManager.default.temporaryDirectory
            .appendingPathComponent("path-bookmark-access-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: target, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: target) }
        let calls = PathBookmarkAccessCallRecorder()
        let scoped = SecurityScopedBookmarkService(
            startAccess: { _ in calls.recordStart(); return true },
            stopAccess: { _ in calls.recordStop() }
        )
        let bookmarkData = try scoped.createBookmark(for: target)
        let suiteName = "PathBookmarkServiceTests.\(UUID().uuidString)"
        guard let defaults = UserDefaults(suiteName: suiteName) else {
            XCTFail("Failed to create isolated UserDefaults suite")
            return
        }
        defer { defaults.removePersistentDomain(forName: suiteName) }
        let service = PathBookmarkService(
            store: PathBookmarkStore(defaults: defaults),
            bookmarkService: scoped
        )
        let bookmark = PathBookmark(
            name: "Target",
            path: target.path,
            pane: .local,
            securityScopedBookmark: bookmarkData
        )

        let defaultAccessURL = try scoped.resolveBookmark(bookmarkData)
        XCTAssertTrue(scoped.isAccessActive(for: defaultAccessURL))

        guard let first = try service.resolveLocalAccess(for: bookmark) else {
            XCTFail("Expected security-scoped bookmark access")
            return
        }
        XCTAssertEqual(first, defaultAccessURL)
        XCTAssertTrue(scoped.isAccessActive(for: first))

        let second = try service.resolveLocalAccess(for: bookmark)
        XCTAssertEqual(second, first)

        scoped.stopAccessing(defaultAccessURL)
        XCTAssertTrue(scoped.isAccessActive(for: first))
        service.releaseAccess()
        XCTAssertFalse(scoped.isAccessActive(for: first))
        XCTAssertEqual(calls.starts, 1)
        XCTAssertEqual(calls.stops, 1)
    }

    func testResolveLocalAccessReleasesPreviousBookmarkAfterSwitching() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("path-bookmark-switch-\(UUID().uuidString)", isDirectory: true)
        let firstTarget = root.appendingPathComponent("first", isDirectory: true)
        let secondTarget = root.appendingPathComponent("second", isDirectory: true)
        try FileManager.default.createDirectory(at: firstTarget, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: secondTarget, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let calls = PathBookmarkAccessCallRecorder()
        let scoped = SecurityScopedBookmarkService(
            startAccess: { url in calls.recordStart(url) },
            stopAccess: { url in calls.recordStop(url) }
        )
        let suiteName = "PathBookmarkServiceTests.\(UUID().uuidString)"
        guard let defaults = UserDefaults(suiteName: suiteName) else {
            XCTFail("Failed to create isolated UserDefaults suite")
            return
        }
        defer { defaults.removePersistentDomain(forName: suiteName) }
        let service = PathBookmarkService(
            store: PathBookmarkStore(defaults: defaults),
            bookmarkService: scoped
        )
        let firstBookmark = PathBookmark(
            name: "First",
            path: firstTarget.path,
            pane: .local,
            securityScopedBookmark: try scoped.createBookmark(for: firstTarget)
        )
        let secondBookmark = PathBookmark(
            name: "Second",
            path: secondTarget.path,
            pane: .local,
            securityScopedBookmark: try scoped.createBookmark(for: secondTarget)
        )

        guard let firstAccess = try service.resolveLocalAccess(for: firstBookmark) else {
            XCTFail("Expected first bookmark access")
            return
        }
        guard let secondAccess = try service.resolveLocalAccess(for: secondBookmark) else {
            XCTFail("Expected second bookmark access")
            return
        }

        XCTAssertFalse(scoped.isAccessActive(for: firstAccess))
        XCTAssertTrue(scoped.isAccessActive(for: secondAccess))
        XCTAssertEqual(calls.startedURLs, [firstAccess, secondAccess])
        XCTAssertEqual(calls.stoppedURLs, [firstAccess])

        service.releaseAccess()
        XCTAssertEqual(calls.stoppedURLs, [firstAccess, secondAccess])
    }

    func testResolveLocalAccessKeepsPreviousBookmarkWhenNewAccessFails() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("path-bookmark-switch-failure-\(UUID().uuidString)", isDirectory: true)
        let firstTarget = root.appendingPathComponent("first", isDirectory: true)
        let secondTarget = root.appendingPathComponent("second", isDirectory: true)
        try FileManager.default.createDirectory(at: firstTarget, withIntermediateDirectories: true)
        try FileManager.default.createDirectory(at: secondTarget, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let calls = PathBookmarkAccessCallRecorder()
        let scoped = SecurityScopedBookmarkService(
            startAccess: { url in calls.recordStart(url) },
            stopAccess: { url in calls.recordStop(url) }
        )
        let suiteName = "PathBookmarkServiceTests.\(UUID().uuidString)"
        guard let defaults = UserDefaults(suiteName: suiteName) else {
            XCTFail("Failed to create isolated UserDefaults suite")
            return
        }
        defer { defaults.removePersistentDomain(forName: suiteName) }
        let service = PathBookmarkService(
            store: PathBookmarkStore(defaults: defaults),
            bookmarkService: scoped
        )
        let firstBookmarkData = try scoped.createBookmark(for: firstTarget)
        let secondBookmarkData = try scoped.createBookmark(for: secondTarget)
        let resolvedSecondTarget = try scoped.resolveBookmarkURL(secondBookmarkData)
        calls.rejectStarts(for: resolvedSecondTarget)
        let firstBookmark = PathBookmark(
            name: "First",
            path: firstTarget.path,
            pane: .local,
            securityScopedBookmark: firstBookmarkData
        )
        let secondBookmark = PathBookmark(
            name: "Second",
            path: secondTarget.path,
            pane: .local,
            securityScopedBookmark: secondBookmarkData
        )

        guard let firstAccess = try service.resolveLocalAccess(for: firstBookmark) else {
            XCTFail("Expected first bookmark access")
            return
        }
        XCTAssertThrowsError(try service.resolveLocalAccess(for: secondBookmark)) { error in
            guard case SecurityScopedBookmarkError.accessDenied = error else {
                XCTFail("Expected accessDenied, got \(error)")
                return
            }
        }

        XCTAssertTrue(scoped.isAccessActive(for: firstAccess))
        XCTAssertFalse(scoped.isAccessActive(for: resolvedSecondTarget))
        XCTAssertEqual(calls.startedURLs, [firstAccess, resolvedSecondTarget])
        XCTAssertTrue(calls.stoppedURLs.isEmpty)

        service.releaseAccess()
        XCTAssertEqual(calls.stoppedURLs, [firstAccess])
    }

    func testRestoreAccessDoesNotOwnBookmarkWhenBeginFails() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("path-bookmark-restore-failure-\(UUID().uuidString)", isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let calls = PathBookmarkAccessCallRecorder()
        let scoped = SecurityScopedBookmarkService(
            startAccess: { url in calls.recordStart(url) },
            stopAccess: { url in calls.recordStop(url) }
        )
        let suiteName = "PathBookmarkServiceTests.\(UUID().uuidString)"
        guard let defaults = UserDefaults(suiteName: suiteName) else {
            XCTFail("Failed to create isolated UserDefaults suite")
            return
        }
        defer { defaults.removePersistentDomain(forName: suiteName) }
        let service = PathBookmarkService(
            store: PathBookmarkStore(defaults: defaults),
            bookmarkService: scoped
        )
        let bookmarkData = try scoped.createBookmark(for: root)
        let resolvedTarget = try scoped.resolveBookmarkURL(bookmarkData)
        calls.rejectStarts(for: resolvedTarget)
        let bookmark = PathBookmark(
            name: "Target",
            path: root.path,
            pane: .local,
            securityScopedBookmark: bookmarkData
        )

        XCTAssertThrowsError(try service.restoreAccess(for: bookmark)) { error in
            guard case SecurityScopedBookmarkError.accessDenied = error else {
                XCTFail("Expected accessDenied, got \(error)")
                return
            }
        }

        XCTAssertFalse(scoped.isAccessActive(for: resolvedTarget))
        XCTAssertEqual(calls.startedURLs, [resolvedTarget])
        XCTAssertTrue(calls.stoppedURLs.isEmpty)
    }
}

private final class PathBookmarkAccessCallRecorder: @unchecked Sendable {
    private let lock = NSLock()
    private var startCount = 0
    private var stopCount = 0
    private var rejectedStartURLs: Set<URL> = []
    private var recordedStartURLs: [URL] = []
    private var recordedStopURLs: [URL] = []

    var starts: Int { lock.withLock { startCount } }
    var stops: Int { lock.withLock { stopCount } }
    var startedURLs: [URL] { lock.withLock { recordedStartURLs } }
    var stoppedURLs: [URL] { lock.withLock { recordedStopURLs } }

    func rejectStarts(for url: URL) {
        lock.withLock { rejectedStartURLs.insert(url) }
    }

    func recordStart() { lock.withLock { startCount += 1 } }
    func recordStop() { lock.withLock { stopCount += 1 } }

    func recordStart(_ url: URL) -> Bool {
        lock.withLock {
            startCount += 1
            recordedStartURLs.append(url)
            return !rejectedStartURLs.contains(url)
        }
    }

    func recordStop(_ url: URL) {
        lock.withLock {
            stopCount += 1
            recordedStopURLs.append(url)
        }
    }
}
