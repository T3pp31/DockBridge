import Foundation

enum PathBookmarkAccessError: LocalizedError {
    case missingSecurityScopedBookmark

    var errorDescription: String? {
        switch self {
        case .missingSecurityScopedBookmark:
            return String(localized: "The saved folder access bookmark is unavailable. Add the bookmark again.")
        }
    }
}

@MainActor
final class PathBookmarkService {
    private let store: PathBookmarkStore
    private let bookmarkService: SecurityScopedBookmarkService
    private var accessedURL: URL?

    init(store: PathBookmarkStore, bookmarkService: SecurityScopedBookmarkService) {
        self.store = store
        self.bookmarkService = bookmarkService
    }

    func bookmarks(profileID: UUID?) -> [PathBookmark] {
        store.bookmarks(for: .local, profileID: profileID)
            + store.bookmarks(for: .remote, profileID: profileID)
    }

    func bookmarkLocalPath(_ url: URL, profileID: UUID?) {
        let name = url.lastPathComponent.isEmpty ? url.path : url.lastPathComponent
        let scopedData = try? bookmarkService.createBookmark(for: url)
        store.add(PathBookmark(
            name: name,
            path: url.path,
            pane: .local,
            profileID: profileID,
            securityScopedBookmark: scopedData
        ))
    }

    func bookmarkRemotePath(_ path: String, profileID: UUID?) {
        let name = (path as NSString).lastPathComponent
        let displayName = name.isEmpty ? path : name
        store.add(PathBookmark(
            name: displayName,
            path: path,
            pane: .remote,
            profileID: profileID
        ))
    }

    func removeBookmark(id: UUID) {
        store.remove(id: id)
    }

    func resolveLocalAccess(for bookmark: PathBookmark) throws -> URL? {
        guard let bookmarkData = bookmark.securityScopedBookmark else { return nil }
        let url = try bookmarkService.resolveBookmarkURL(bookmarkData)
        if accessedURL == url {
            return url
        }
        guard bookmarkService.beginAccessing(url) else {
            throw SecurityScopedBookmarkError.accessDenied
        }
        releaseAccess()
        accessedURL = url
        return url
    }

    func restoreAccess(for bookmark: PathBookmark?) throws -> URL? {
        guard accessedURL == nil, let bookmark else { return nil }
        guard let bookmarkData = bookmark.securityScopedBookmark else {
            throw PathBookmarkAccessError.missingSecurityScopedBookmark
        }
        let url = try bookmarkService.resolveBookmark(bookmarkData)
        accessedURL = url
        return url
    }

    func releaseAccess() {
        guard let url = accessedURL else { return }
        bookmarkService.stopAccessing(url)
        accessedURL = nil
    }
}
