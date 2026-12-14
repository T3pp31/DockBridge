import Foundation

enum SecurityScopedBookmarkError: LocalizedError {
    case creationFailed(underlying: Error)
    case resolutionFailed(underlying: Error)
    case staleBookmark
    case accessDenied

    var errorDescription: String? {
        switch self {
        case .creationFailed:
            return String(localized: "Failed to create a security-scoped bookmark for the selected file.")
        case .resolutionFailed:
            return String(localized: "Failed to restore access to a previously selected file.")
        case .staleBookmark:
            return String(localized: "Access to the selected file has expired. Please select it again.")
        case .accessDenied:
            return String(localized: "The app does not have permission to access the selected file.")
        }
    }
}

final class SecurityScopedBookmarkService: @unchecked Sendable {
    static let shared = SecurityScopedBookmarkService()

    private let lock = NSLock()
    private var activeAccessCounts: [URL: Int] = [:]

    private let startAccess: @Sendable (URL) -> Bool
    private let stopAccess: @Sendable (URL) -> Void
    private let createBookmarkData: @Sendable (URL, Bool) throws -> Data
    private let resolveBookmarkData: @Sendable (Data) throws -> (url: URL, isStale: Bool)

    init(
        startAccess: @escaping @Sendable (URL) -> Bool = { $0.startAccessingSecurityScopedResource() },
        stopAccess: @escaping @Sendable (URL) -> Void = { $0.stopAccessingSecurityScopedResource() },
        createBookmarkData: (@Sendable (URL, Bool) throws -> Data)? = nil,
        resolveBookmarkData: (@Sendable (Data) throws -> (url: URL, isStale: Bool))? = nil
    ) {
        self.startAccess = startAccess
        self.stopAccess = stopAccess
        self.createBookmarkData = createBookmarkData ?? { url, readOnly in
            var options: URL.BookmarkCreationOptions = .withSecurityScope
            if readOnly {
                options.insert(.securityScopeAllowOnlyReadAccess)
            }
            return try url.bookmarkData(
                options: options,
                includingResourceValuesForKeys: nil,
                relativeTo: nil
            )
        }
        self.resolveBookmarkData = resolveBookmarkData ?? { data in
            var isStale = false
            let url = try URL(
                resolvingBookmarkData: data,
                options: .withSecurityScope,
                relativeTo: nil,
                bookmarkDataIsStale: &isStale
            )
            return (url, isStale)
        }
    }

    func createBookmark(for url: URL, readOnly: Bool = false) throws -> Data {
        do {
            return try createBookmarkData(url, readOnly)
        } catch {
            throw SecurityScopedBookmarkError.creationFailed(underlying: error)
        }
    }

    func resolveBookmarkURL(_ data: Data) throws -> URL {
        let resolution: (url: URL, isStale: Bool)
        do {
            resolution = try resolveBookmarkData(data)
        } catch {
            throw SecurityScopedBookmarkError.resolutionFailed(underlying: error)
        }

        if resolution.isStale {
            throw SecurityScopedBookmarkError.staleBookmark
        }

        return resolution.url
    }

    /// Resolves a bookmark and begins long-term security-scoped access.
    /// Use for resources that remain open for a session, such as the default local directory.
    @discardableResult
    func resolveBookmark(_ data: Data) throws -> URL {
        let url = try resolveBookmarkURL(data)
        guard beginAccessing(url) else {
            throw SecurityScopedBookmarkError.accessDenied
        }
        return url
    }

    func stopAccessing(_ url: URL) {
        lock.lock()
        defer { lock.unlock() }
        let count = activeAccessCounts[url] ?? 0
        if count > 1 {
            activeAccessCounts[url] = count - 1
        } else if count == 1 {
            activeAccessCounts.removeValue(forKey: url)
            // Keep the lock until the OS release completes so a concurrent
            // begin cannot have its newly acquired access revoked here.
            stopAccess(url)
        }
    }

    @discardableResult
    func beginAccessing(_ url: URL) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        let currentCount = activeAccessCounts[url] ?? 0
        guard currentCount == 0 else {
            activeAccessCounts[url] = currentCount + 1
            return true
        }

        let started = startAccess(url)
        if started {
            activeAccessCounts[url] = 1
        }
        return started
    }

    func stopAllAccess() {
        lock.lock()
        defer { lock.unlock() }
        for url in activeAccessCounts.keys {
            stopAccess(url)
        }
        activeAccessCounts.removeAll()
    }

    func isAccessActive(for url: URL) -> Bool {
        lock.lock()
        defer { lock.unlock() }
        return (activeAccessCounts[url] ?? 0) > 0
    }

    func accessCount(for url: URL) -> Int {
        lock.lock()
        defer { lock.unlock() }
        return activeAccessCounts[url] ?? 0
    }

    func withAccess<T>(to url: URL, perform work: () throws -> T) throws -> T {
        let accessed = beginAccessing(url)
        defer {
            if accessed {
                stopAccessing(url)
            }
        }
        guard accessed else {
            throw SecurityScopedBookmarkError.accessDenied
        }
        return try work()
    }

    func withAccess<T>(to bookmarkData: Data, perform work: (URL) throws -> T) throws -> T {
        let url = try resolveBookmarkURL(bookmarkData)
        return try withAccess(to: url) {
            try work(url)
        }
    }

    func withAccess<T>(to bookmarkData: Data, perform work: (URL) async throws -> T) async throws -> T {
        let url = try resolveBookmarkURL(bookmarkData)
        let accessed = beginAccessing(url)
        defer {
            if accessed {
                stopAccessing(url)
            }
        }
        guard accessed else {
            throw SecurityScopedBookmarkError.accessDenied
        }
        return try await work(url)
    }
}

enum DefaultLocalPathResolution {
    case bookmark(URL)
    case homeWithoutBookmark(URL)
    case bookmarkFailed(homeURL: URL, error: Error)

    var url: URL {
        switch self {
        case .bookmark(let url), .homeWithoutBookmark(let url):
            return url
        case .bookmarkFailed(let homeURL, _):
            return homeURL
        }
    }

    var accessURL: URL? {
        switch self {
        case .bookmark(let url):
            return url
        case .homeWithoutBookmark, .bookmarkFailed:
            return nil
        }
    }
}

enum DefaultLocalPathResolver {
    static func containerHomeURL() -> URL {
        FileManager.default.homeDirectoryForCurrentUser
    }

    static func resolve(
        config: AppConfig,
        bookmarkService: SecurityScopedBookmarkService
    ) -> DefaultLocalPathResolution {
        let homeURL = containerHomeURL()
        guard let bookmark = config.defaultLocalBookmark else {
            return .homeWithoutBookmark(homeURL)
        }
        do {
            let url = try bookmarkService.resolveBookmark(bookmark)
            return .bookmark(url)
        } catch {
            return .bookmarkFailed(homeURL: homeURL, error: error)
        }
    }

    static func userMessage(for _: Error) -> String {
        """
        Access to the default local folder was denied. Open Settings and use Choose… to select the folder again.
        """
    }
}
