import XCTest
@testable import DockBridge

final class GoToPathResolverTests: XCTestCase {
    func testGoToPathResolverExpandsHomeAndRequiresDirectory() {
        let home = "/Users/test"
        let existingDirectory = "/Users/test/Documents"

        XCTAssertEqual(
            GoToPathResolver.resolveLocal(
                "~",
                homeDirectory: home,
                directoryExists: { $0 == home }
            ),
            .navigate(URL(fileURLWithPath: home, isDirectory: true))
        )
        XCTAssertEqual(
            GoToPathResolver.resolveLocal(
                "~/Documents",
                homeDirectory: home,
                directoryExists: { $0 == existingDirectory }
            ),
            .navigate(URL(fileURLWithPath: existingDirectory, isDirectory: true))
        )
        XCTAssertEqual(
            GoToPathResolver.resolveLocal(
                existingDirectory,
                homeDirectory: home,
                directoryExists: { $0 == existingDirectory }
            ),
            .navigate(URL(fileURLWithPath: existingDirectory, isDirectory: true))
        )
        XCTAssertEqual(
            GoToPathResolver.resolveLocal(
                "~/Missing",
                homeDirectory: home,
                directoryExists: { $0 == existingDirectory }
            ),
            .missing("/Users/test/Missing")
        )
        XCTAssertEqual(GoToPathResolver.resolveLocal("", homeDirectory: home), .ignore)
    }

    func testGoToPathResolverNormalizesRemoteInput() {
        XCTAssertEqual(GoToPathResolver.resolveRemote("home/user"), .navigate("/home/user/"))
        XCTAssertEqual(GoToPathResolver.resolveRemote("/home/user"), .navigate("/home/user/"))
        XCTAssertEqual(GoToPathResolver.resolveRemote("../bad"), .invalid("/../bad"))
        XCTAssertEqual(GoToPathResolver.resolveRemote(""), .ignore)
    }

    func testDefaultDirectoryExistsAcceptsOnlyDirectories() throws {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent(UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }

        let file = root.appendingPathComponent("file.txt")
        try "contents".write(to: file, atomically: true, encoding: .utf8)

        XCTAssertEqual(GoToPathResolver.resolveLocal(root.path), .navigate(root))
        XCTAssertEqual(GoToPathResolver.resolveLocal(file.path), .missing(file.path))
    }
}
