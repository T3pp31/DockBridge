import AppKit
import Foundation
import UniformTypeIdentifiers

/// Single production boundary for `NSWorkspace.shared` desktop side effects
/// (opening files/URLs, revealing items in Finder, and querying system icons).
enum SystemWorkspaceService {
    @discardableResult
    static func open(_ url: URL) -> Bool {
        NSWorkspace.shared.open(url)
    }

    static func revealInFinder(_ urls: [URL]) {
        guard !urls.isEmpty else { return }
        NSWorkspace.shared.activateFileViewerSelecting(urls)
    }

    static func revealInFinder(_ url: URL) {
        revealInFinder([url])
    }

    static func icon(for contentType: UTType) -> NSImage {
        NSWorkspace.shared.icon(for: contentType)
    }
}
