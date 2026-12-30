import Foundation
import XCTest
@testable import DockBridge

private struct MockURLSession: URLSessionDataProviding {
    let data: Data
    let response: HTTPURLResponse

    init(statusCode: Int, data: Data, headerFields: [String: String]? = nil) {
        self.data = data
        self.response = HTTPURLResponse(
            url: AppUpdateConfig.releasesLatestURL,
            statusCode: statusCode,
            httpVersion: nil,
            headerFields: headerFields
        )!
    }

    func data(for request: URLRequest) async throws -> (Data, URLResponse) {
        (data, response)
    }
}

private actor SequenceURLSession: URLSessionDataProviding {
    private var responses: [(status: Int, data: Data, etag: String?)]
    private(set) var requestETags: [String?] = []

    init(responses: [(status: Int, data: Data, etag: String?)]) {
        self.responses = responses
    }

    func data(for request: URLRequest) async throws -> (Data, URLResponse) {
        requestETags.append(request.value(forHTTPHeaderField: "If-None-Match"))
        guard !responses.isEmpty else { throw URLError(.badServerResponse) }
        let next = responses.removeFirst()
        let response = HTTPURLResponse(
            url: request.url!, statusCode: next.status, httpVersion: nil,
            headerFields: next.etag.map { ["ETag": $0] }
        )!
        return (next.data, response)
    }
}

final class AppUpdateServiceTests: XCTestCase {
    override func setUp() {
        super.setUp()
        Self.installTestState()
    }

    override func tearDown() {
        Self.resetTestState()
        super.tearDown()
    }

    private let validDownloadURL =
        "https://github.com/T3pp31/DockBridge/releases/download/v0.2.0/DockBridge-0.2.0-macOS.dmg"
    private let releasePageURL = "https://github.com/T3pp31/DockBridge/releases/tag/v0.2.0"

    func testCheckForUpdateReturnsInfoWhenNewerVersionAvailable() async throws {
        let json = """
        {
          "tag_name": "v0.2.0",
          "html_url": "\(releasePageURL)",
          "assets": [
            {
              "name": "DockBridge-0.2.0-macOS.dmg",
              "browser_download_url": "\(validDownloadURL)"
            },
            {
              "name": "DockBridge-0.2.0-macOS.dmg.sha256",
              "browser_download_url": "https://github.com/T3pp31/DockBridge/releases/download/v0.2.0/DockBridge-0.2.0-macOS.dmg.sha256"
            }
          ]
        }
        """.data(using: .utf8)!

        let service = AppUpdateService(session: MockURLSession(statusCode: 200, data: json))
        let update = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)

        XCTAssertEqual(update?.version, "0.2.0")
        XCTAssertEqual(update?.downloadURL.absoluteString, validDownloadURL)
        XCTAssertEqual(
            update?.checksumURL?.absoluteString,
            "https://github.com/T3pp31/DockBridge/releases/download/v0.2.0/DockBridge-0.2.0-macOS.dmg.sha256"
        )
        XCTAssertEqual(update?.releasePageURL.absoluteString, releasePageURL)
    }

    func testCheckForUpdateReturnsNilWhenCurrentVersionIsLatest() async throws {
        let json = """
        {
          "tag_name": "v0.1.2",
          "html_url": "https://github.com/T3pp31/DockBridge/releases/tag/v0.1.2",
          "assets": []
        }
        """.data(using: .utf8)!

        let service = AppUpdateService(session: MockURLSession(statusCode: 200, data: json))
        let update = try await service.checkForUpdate(currentVersion: "0.1.2", skippedVersion: nil)

        XCTAssertNil(update)
    }

    func testCheckForUpdateReturnsNilWhenVersionWasSkipped() async throws {
        let json = """
        {
          "tag_name": "v0.2.0",
          "html_url": "\(releasePageURL)",
          "assets": [
            {
              "name": "DockBridge-0.2.0-macOS.dmg",
              "browser_download_url": "\(validDownloadURL)"
            },
            {
              "name": "DockBridge-0.2.0-macOS.dmg.sha256",
              "browser_download_url": "https://github.com/T3pp31/DockBridge/releases/download/v0.2.0/DockBridge-0.2.0-macOS.dmg.sha256"
            }
          ]
        }
        """.data(using: .utf8)!

        let service = AppUpdateService(session: MockURLSession(statusCode: 200, data: json))
        let update = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: "0.2.0")

        XCTAssertNil(update)
    }

    func testCheckForUpdateFallsBackToReleasePageWhenDmgMissing() async throws {
        let json = """
        {
          "tag_name": "v0.2.0",
          "html_url": "\(releasePageURL)",
          "assets": []
        }
        """.data(using: .utf8)!

        let service = AppUpdateService(session: MockURLSession(statusCode: 200, data: json))
        let update = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)

        XCTAssertEqual(update?.downloadURL.absoluteString, releasePageURL)
    }

    func testCheckForUpdateRejectsUntrustedDownloadURLAndFallsBackToReleasePage() async throws {
        // Issue #839 F06: include a valid .sha256 asset so ONLY the untrusted host
        // causes fallback to releasePageURL (not missing checksum).
        let json = """
        {
          "tag_name": "v0.2.0",
          "html_url": "\(releasePageURL)",
          "assets": [
            {
              "name": "DockBridge-0.2.0-macOS.dmg",
              "browser_download_url": "https://example.com/DockBridge-0.2.0-macOS.dmg"
            },
            {
              "name": "DockBridge-0.2.0-macOS.dmg.sha256",
              "browser_download_url": "https://github.com/T3pp31/DockBridge/releases/download/v0.2.0/DockBridge-0.2.0-macOS.dmg.sha256"
            }
          ]
        }
        """.data(using: .utf8)!

        let service = AppUpdateService(session: MockURLSession(statusCode: 200, data: json))
        let update = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)

        XCTAssertEqual(update?.downloadURL.absoluteString, releasePageURL)
    }

    func testCheckForUpdateRejectsHTTPScheme() async throws {
        // Issue #839 F06: include a valid .sha256 asset so ONLY the HTTP scheme
        // causes fallback to releasePageURL.
        let json = """
        {
          "tag_name": "v0.2.0",
          "html_url": "\(releasePageURL)",
          "assets": [
            {
              "name": "DockBridge-0.2.0-macOS.dmg",
              "browser_download_url": "http://github.com/T3pp31/DockBridge/releases/download/v0.2.0/DockBridge-0.2.0-macOS.dmg"
            },
            {
              "name": "DockBridge-0.2.0-macOS.dmg.sha256",
              "browser_download_url": "https://github.com/T3pp31/DockBridge/releases/download/v0.2.0/DockBridge-0.2.0-macOS.dmg.sha256"
            }
          ]
        }
        """.data(using: .utf8)!

        let service = AppUpdateService(session: MockURLSession(statusCode: 200, data: json))
        let update = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)

        XCTAssertEqual(update?.downloadURL.absoluteString, releasePageURL)
    }

    func testCheckForUpdateRejectsUnexpectedAssetName() async throws {
        // Issue #839 F06: include a matching .sha256 asset so ONLY the unexpected
        // asset name causes fallback to releasePageURL.
        let json = """
        {
          "tag_name": "v0.2.0",
          "html_url": "\(releasePageURL)",
          "assets": [
            {
              "name": "DockBridge-0.2.0-macOS-evil.dmg",
              "browser_download_url": "\(validDownloadURL)"
            },
            {
              "name": "DockBridge-0.2.0-macOS.dmg.sha256",
              "browser_download_url": "https://github.com/T3pp31/DockBridge/releases/download/v0.2.0/DockBridge-0.2.0-macOS.dmg.sha256"
            }
          ]
        }
        """.data(using: .utf8)!

        let service = AppUpdateService(session: MockURLSession(statusCode: 200, data: json))
        let update = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)

        XCTAssertEqual(update?.downloadURL.absoluteString, releasePageURL)
    }

    func testCheckForUpdateAcceptsObjectsGitHubusercontentURL() async throws {
        let objectsURL =
            "https://objects.githubusercontent.com/github-production-release-asset-2e65be/123/DockBridge-0.2.0-macOS.dmg"
        let json = """
        {
          "tag_name": "v0.2.0",
          "html_url": "\(releasePageURL)",
          "assets": [
            {
              "name": "DockBridge-0.2.0-macOS.dmg",
              "browser_download_url": "\(objectsURL)"
            },
            {
              "name": "DockBridge-0.2.0-macOS.dmg.sha256",
              "browser_download_url": "https://github.com/T3pp31/DockBridge/releases/download/v0.2.0/DockBridge-0.2.0-macOS.dmg.sha256"
            }
          ]
        }
        """.data(using: .utf8)!

        let service = AppUpdateService(session: MockURLSession(statusCode: 200, data: json))
        let update = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)

        XCTAssertEqual(update?.downloadURL.absoluteString, objectsURL)
    }

    func testCheckForUpdateFallsBackToReleasePageWhenChecksumMissing() async throws {
        let json = """
        {
          "tag_name": "v0.2.0",
          "html_url": "\(releasePageURL)",
          "assets": [
            {
              "name": "DockBridge-0.2.0-macOS.dmg",
              "browser_download_url": "\(validDownloadURL)"
            }
          ]
        }
        """.data(using: .utf8)!

        let service = AppUpdateService(session: MockURLSession(statusCode: 200, data: json))
        let update = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)

        XCTAssertEqual(update?.downloadURL.absoluteString, releasePageURL)
        XCTAssertNil(update?.checksumURL)
    }

    func testCheckForUpdateReturnsNilWhenBothURLsUntrusted() async throws {
        let json = """
        {
          "tag_name": "v0.2.0",
          "html_url": "https://example.com/releases/tag/v0.2.0",
          "assets": [
            {
              "name": "DockBridge-0.2.0-macOS.dmg",
              "browser_download_url": "https://example.com/DockBridge-0.2.0-macOS.dmg"
            }
          ]
        }
        """.data(using: .utf8)!

        let service = AppUpdateService(session: MockURLSession(statusCode: 200, data: json))
        let update = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)

        XCTAssertNil(update)
    }

    func testCheckForUpdateThrowsOnInvalidResponse() async {
        let service = AppUpdateService(session: MockURLSession(statusCode: 500, data: Data()))

        do {
            _ = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)
            XCTFail("Expected invalidResponse error")
        } catch let error as AppUpdateServiceError {
            XCTAssertEqual(error, .invalidResponse)
        } catch {
            XCTFail("Unexpected error: \(error)")
        }
    }

    func testCheckForUpdateRejectsLookalikeDownloadHosts() async throws {
        for host in lookalikeDownloadHosts {
            let lookalikeURL = try urlByReplacingHost(host, in: validDownloadURL)
            let json = releaseJSON(htmlURL: releasePageURL, dmgURL: lookalikeURL, checksumURL: validChecksumURL)
            let service = AppUpdateService(session: MockURLSession(statusCode: 200, data: json))
            let update = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)

            XCTAssertEqual(update?.downloadURL.absoluteString, releasePageURL, host)
        }
    }

    func testCheckForUpdateRejectsLookalikeReleasePageHosts() async throws {
        let lookalikeHosts = ["github.com.evil.com", "evilgithub.com"]

        for host in lookalikeHosts {
            let htmlURL = try urlByReplacingHost(host, in: releasePageURL)
            let json = releaseJSON(
                htmlURL: htmlURL,
                dmgURL: invalidAssetDownloadURL,
                checksumURL: invalidAssetChecksumURL
            )
            let service = AppUpdateService(session: MockURLSession(statusCode: 200, data: json))
            let update = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)

            XCTAssertNil(update, host)
        }
    }

    func testCheckForUpdateRejectsLookalikeChecksumHosts() async throws {
        for host in lookalikeDownloadHosts {
            let checksumURL = try urlByReplacingHost(host, in: validChecksumURL)
            let json = releaseJSON(htmlURL: releasePageURL, dmgURL: validDownloadURL, checksumURL: checksumURL)
            let service = AppUpdateService(session: MockURLSession(statusCode: 200, data: json))
            let update = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)

            XCTAssertEqual(update?.downloadURL.absoluteString, releasePageURL, host)
            XCTAssertNil(update?.checksumURL, host)
        }
    }

    func testCheckForUpdateRejectsInvalidChecksumSchemeOrHost() async throws {
        let invalidChecksumURLs = [
            "https://example.com/T3pp31/DockBridge/releases/download/v0.2.0/DockBridge-0.2.0-macOS.dmg.sha256",
            "http://github.com/T3pp31/DockBridge/releases/download/v0.2.0/DockBridge-0.2.0-macOS.dmg.sha256",
        ]

        for checksumURL in invalidChecksumURLs {
            let json = releaseJSON(htmlURL: releasePageURL, dmgURL: validDownloadURL, checksumURL: checksumURL)
            let service = AppUpdateService(session: MockURLSession(statusCode: 200, data: json))
            let update = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)

            XCTAssertEqual(update?.downloadURL.absoluteString, releasePageURL, checksumURL)
            XCTAssertNil(update?.checksumURL, checksumURL)
        }
    }

    func testCheckForUpdateReturnsNilWhenReleasePageSchemeOrPathIsInvalid() async throws {
        let invalidReleasePageURLs = [
            "http://github.com/T3pp31/DockBridge/releases/tag/v0.2.0",
            "https://github.com/T3pp31/DockBridge/issues/1",
        ]

        for htmlURL in invalidReleasePageURLs {
            let json = releaseJSON(
                htmlURL: htmlURL,
                dmgURL: invalidAssetDownloadURL,
                checksumURL: invalidAssetChecksumURL
            )
            let service = AppUpdateService(session: MockURLSession(statusCode: 200, data: json))
            let update = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)

            XCTAssertNil(update, htmlURL)
        }
    }

    func testCheckForUpdateFallsBackToDownloadURLWhenReleasePageIsInvalid() async throws {
        let invalidReleasePageURLs = [
            "http://github.com/T3pp31/DockBridge/releases/tag/v0.2.0",
            "https://github.com/T3pp31/DockBridge/issues/1",
        ]

        for htmlURL in invalidReleasePageURLs {
            let json = releaseJSON(htmlURL: htmlURL, dmgURL: validDownloadURL, checksumURL: validChecksumURL)
            let service = AppUpdateService(session: MockURLSession(statusCode: 200, data: json))
            let update = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)

            XCTAssertEqual(update?.downloadURL.absoluteString, validDownloadURL, htmlURL)
            XCTAssertEqual(update?.checksumURL?.absoluteString, validChecksumURL, htmlURL)
            XCTAssertEqual(update?.releasePageURL.absoluteString, validDownloadURL, htmlURL)
        }
    }

    private var validChecksumURL: String {
        validDownloadURL + ".sha256"
    }

    private let lookalikeDownloadHosts = [
        "github.com.evil.com",
        "evilgithub.com",
        "objects.githubusercontent.com.evil.com",
    ]

    private let invalidAssetDownloadURL =
        "https://example.com/T3pp31/DockBridge/releases/download/v0.2.0/DockBridge-0.2.0-macOS.dmg"
    private var invalidAssetChecksumURL: String {
        invalidAssetDownloadURL + ".sha256"
    }

    private func urlByReplacingHost(_ host: String, in baseURL: String) throws -> String {
        var components = try XCTUnwrap(URLComponents(string: baseURL))
        components.host = host
        return try XCTUnwrap(components.string)
    }

    private func releaseJSON(
        htmlURL: String,
        dmgURL: String? = nil,
        checksumURL: String? = nil,
        tagName: String = "v0.2.0"
    ) -> Data {
        var assets: [String] = []
        if let dmgURL {
            let assetName = URL(string: dmgURL)?.lastPathComponent ?? "DockBridge-0.2.0-macOS.dmg"
            assets.append("""
            {
              "name": "\(assetName)",
              "browser_download_url": "\(dmgURL)"
            }
            """)
        }
        if let checksumURL {
            let assetName = URL(string: checksumURL)?.lastPathComponent ?? "DockBridge-0.2.0-macOS.dmg.sha256"
            assets.append("""
            {
              "name": "\(assetName)",
              "browser_download_url": "\(checksumURL)"
            }
            """)
        }

        return """
        {
          "tag_name": "\(tagName)",
          "html_url": "\(htmlURL)",
          "assets": [\(assets.joined(separator: ","))]
        }
        """.data(using: .utf8)!
    }
}

extension AppUpdateServiceTests {
    private static let testDefaultsSuiteName = "AppUpdateServiceTests-\(UUID().uuidString)"
    private static var testDefaults: UserDefaults {
        UserDefaults(suiteName: testDefaultsSuiteName)!
    }
    private static var testCacheDirectory: URL {
        FileManager.default.temporaryDirectory
            .appendingPathComponent("AppUpdateServiceTests-\(testDefaultsSuiteName)", isDirectory: true)
    }

    private static func installTestState() {
        UserDefaults().removePersistentDomain(forName: testDefaultsSuiteName)
        try? FileManager.default.createDirectory(
            at: testCacheDirectory,
            withIntermediateDirectories: true
        )
        try? FileManager.default.removeItem(
            at: testCacheDirectory.appendingPathComponent(AppUpdateConfig.releaseBodyCacheFileName)
        )
        AppUpdateConfig.etagDefaults = testDefaults
        AppUpdateConfig.releaseBodyCacheDirectory = testCacheDirectory
    }

    private static func resetTestState() {
        UserDefaults().removePersistentDomain(forName: testDefaultsSuiteName)
        AppUpdateConfig.clearReleaseBody()
        try? FileManager.default.removeItem(at: testCacheDirectory)
        AppUpdateConfig.etagDefaults = .standard
        AppUpdateConfig.releaseBodyCacheDirectory = nil
    }

    func testCheckForUpdateTreatsRepeated304WithoutCachedBodyAsNoUpdate() async throws {
        // Given: a matching ETag but no cached body; even the unconditional retry returns 304.
        AppUpdateConfig.clearReleaseBody()
        AppUpdateConfig.persistETag("\"abc123\"")
        defer {
            AppUpdateConfig.etagDefaults.removeObject(forKey: AppUpdateConfig.etagDefaultsKey)
            AppUpdateConfig.clearReleaseBody()
        }

        let session = SequenceURLSession(responses: [(304, Data(), nil), (304, Data(), nil)])
        let service = AppUpdateService(session: session)
        let update = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)

        XCTAssertNil(update, "Repeated 304 responses without a cached body must mean no update")
        let requestETags = await session.requestETags
        XCTAssertEqual(requestETags, ["\"abc123\"", nil])
        XCTAssertNil(AppUpdateConfig.showExistingETag(), "An ETag without a cached body must be cleared")
    }

    func testCheckForUpdateClearsCorruptCacheOn304() async throws {
        // Given: a cached release body is corrupted and the server answers 304
        AppUpdateConfig.etagDefaults.set("\"abc123\"", forKey: AppUpdateConfig.etagDefaultsKey)
        AppUpdateConfig.persistReleaseBody(Data("not json".utf8))
        defer {
            AppUpdateConfig.etagDefaults.removeObject(forKey: AppUpdateConfig.etagDefaultsKey)
            AppUpdateConfig.clearReleaseBody()
        }

        let service = AppUpdateService(session: MockURLSession(statusCode: 304, data: Data()))
        let update = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)

        XCTAssertNil(update)
        XCTAssertNil(AppUpdateConfig.showCachedReleaseBody(), "corrupt cache must be cleared")
    }

    func testClearReleaseBodyRemovesBothBodyAndETag() {
        AppUpdateConfig.clearReleaseBody()
        defer { AppUpdateConfig.clearReleaseBody() }
        let body = Data("cached release".utf8)
        XCTAssertTrue(AppUpdateConfig.persistReleaseBody(body))
        AppUpdateConfig.persistETag("old-etag")
        XCTAssertEqual(AppUpdateConfig.showCachedReleaseBody(), body)

        AppUpdateConfig.clearReleaseBody()

        XCTAssertNil(AppUpdateConfig.showCachedReleaseBody())
        XCTAssertNil(AppUpdateConfig.showExistingETag())
    }

    func testMissingCachedReleaseBodyClearsETag() throws {
        let cacheURL = Self.testCacheDirectory
            .appendingPathComponent(AppUpdateConfig.releaseBodyCacheFileName)
        XCTAssertTrue(AppUpdateConfig.persistReleaseBody(Data("cached release".utf8)))
        AppUpdateConfig.persistETag("old-etag")
        try FileManager.default.removeItem(at: cacheURL)

        XCTAssertNil(AppUpdateConfig.showCachedReleaseBody())
        XCTAssertNil(AppUpdateConfig.showExistingETag())
    }

    func testUnreadableCachedReleaseBodyClearsBodyAndETag() throws {
        let cacheURL = Self.testCacheDirectory
            .appendingPathComponent(AppUpdateConfig.releaseBodyCacheFileName)
        // A directory at the file path reliably fails Data's file read without
        // relying on permission bits or the privileges of the test runner.
        try FileManager.default.createDirectory(at: cacheURL, withIntermediateDirectories: true)
        AppUpdateConfig.persistETag("old-etag")
        XCTAssertThrowsError(try Data(contentsOf: cacheURL))

        XCTAssertNil(AppUpdateConfig.showCachedReleaseBody())
        XCTAssertNil(AppUpdateConfig.showExistingETag())
        XCTAssertFalse(FileManager.default.fileExists(atPath: cacheURL.path))
    }

    func testUndecodableCachedReleaseBodyClearsBodyAndETag() throws {
        let cacheURL = Self.testCacheDirectory
            .appendingPathComponent(AppUpdateConfig.releaseBodyCacheFileName)
        // Corrupt the on-disk cache envelope, not just the inner release body.
        try Data("not json".utf8).write(to: cacheURL)
        AppUpdateConfig.persistETag("old-etag")

        XCTAssertNil(AppUpdateConfig.showCachedReleaseBody())
        XCTAssertNil(AppUpdateConfig.showExistingETag())
        XCTAssertFalse(FileManager.default.fileExists(atPath: cacheURL.path))
    }

    func testValidCachedReleaseOn304IsReevaluatedWithoutClearingETag() async throws {
        let body = Data("{\"tag_name\":\"v0.2.0\",\"html_url\":\"\(releasePageURL)\",\"assets\":[]}".utf8)
        let session = SequenceURLSession(responses: [
            (200, body, "valid-etag"),
            (304, Data(), nil),
            (304, Data(), nil),
            (304, Data(), nil)
        ])
        let service = AppUpdateService(session: session)

        let initial = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)
        let pending = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)
        let installed = try await service.checkForUpdate(currentVersion: "0.2.0", skippedVersion: nil)
        let skipped = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: "0.2.0")

        XCTAssertEqual(initial?.version, "0.2.0")
        XCTAssertEqual(pending?.version, "0.2.0")
        XCTAssertNil(installed)
        XCTAssertNil(skipped)
        let requestETags = await session.requestETags
        XCTAssertEqual(requestETags, [nil, "valid-etag", "valid-etag", "valid-etag"])
        XCTAssertEqual(AppUpdateConfig.showCachedReleaseBody(), body)
        XCTAssertEqual(AppUpdateConfig.showExistingETag(), "valid-etag")
    }

    func testMissingBodyOn304WithFailedRetryLeavesNextCheckUnconditional() async throws {
        let cacheURL = Self.testCacheDirectory
            .appendingPathComponent(AppUpdateConfig.releaseBodyCacheFileName)
        let body = Data("{\"tag_name\":\"v0.2.0\",\"html_url\":\"\(releasePageURL)\",\"assets\":[]}".utf8)
        XCTAssertTrue(AppUpdateConfig.persistReleaseBody(body))
        AppUpdateConfig.persistETag("old-etag")
        try FileManager.default.removeItem(at: cacheURL)
        let session = SequenceURLSession(responses: [
            (304, Data(), nil), (500, Data(), nil), (200, body, "new-etag")
        ])
        let service = AppUpdateService(session: session)

        do {
            _ = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)
            XCTFail("Expected invalidResponse error from the unconditional retry")
        } catch {
            XCTAssertEqual(error as? AppUpdateServiceError, .invalidResponse)
        }
        XCTAssertNil(AppUpdateConfig.showExistingETag())

        let update = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)

        XCTAssertEqual(update?.version, "0.2.0")
        let requestETags = await session.requestETags
        XCTAssertEqual(requestETags, ["old-etag", nil, nil])
        XCTAssertEqual(AppUpdateConfig.showCachedReleaseBody(), body)
        XCTAssertEqual(AppUpdateConfig.showExistingETag(), "new-etag")
    }

    func testMissingBodyOn304RetriesWithoutETagAndCachesFullResponse() async throws {
        AppUpdateConfig.clearReleaseBody()
        defer { AppUpdateConfig.clearReleaseBody() }
        AppUpdateConfig.persistETag("old-etag")
        let body = Data("{\"tag_name\":\"v0.2.0\",\"html_url\":\"\(releasePageURL)\",\"assets\":[]}".utf8)
        let session = SequenceURLSession(responses: [(304, Data(), nil), (200, body, "new-etag")])
        let service = AppUpdateService(session: session)

        let update = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)

        XCTAssertEqual(update?.version, "0.2.0")
        let requestETags = await session.requestETags
        XCTAssertEqual(requestETags, ["old-etag", nil])
        XCTAssertEqual(AppUpdateConfig.showCachedReleaseBody(), body)
        XCTAssertEqual(AppUpdateConfig.showExistingETag(), "new-etag")
    }

    func testFailedBodyWriteDoesNotPersistETagOrFailUpdateCheck() async throws {
        AppUpdateConfig.clearReleaseBody()
        defer { AppUpdateConfig.clearReleaseBody() }
        let cacheURL = Self.testCacheDirectory
            .appendingPathComponent(AppUpdateConfig.releaseBodyCacheFileName)
        // A directory at the file path reliably rejects the atomic file write.
        try FileManager.default.createDirectory(at: cacheURL, withIntermediateDirectories: true)
        AppUpdateConfig.persistETag("old-etag")
        let body = Data("{\"tag_name\":\"v0.2.0\",\"html_url\":\"\(releasePageURL)\",\"assets\":[]}".utf8)
        let session = SequenceURLSession(responses: [(200, body, "new-etag")])
        let service = AppUpdateService(session: session)

        let update = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)

        XCTAssertEqual(update?.version, "0.2.0")
        XCTAssertNil(AppUpdateConfig.showCachedReleaseBody())
        XCTAssertNil(AppUpdateConfig.showExistingETag())
    }

    private func seedReleaseBodyCache(body: Data, storedAt: Date) throws -> URL {
        let cacheURL = Self.testCacheDirectory
            .appendingPathComponent(AppUpdateConfig.releaseBodyCacheFileName)
        let entry = ReleaseBodyCacheEntry(storedAt: storedAt, body: body)
        try JSONEncoder().encode(entry).write(to: cacheURL)
        AppUpdateConfig.persistETag("test-etag")
        return cacheURL
    }

    func testCachedReleaseBodyIsFreshThrough24Hours() throws {
        let storedAt = Date(timeIntervalSince1970: 1_700_000_000)
        let body = Data("{}".utf8)
        let cacheURL = try seedReleaseBodyCache(body: body, storedAt: storedAt)
        let day: TimeInterval = 24 * 60 * 60

        for age in [0, day - 1, day] {
            let now = storedAt.addingTimeInterval(age)
            XCTAssertEqual(AppUpdateConfig.showCachedReleaseBody(now: now), body, "Age: \(age)")
            XCTAssertEqual(AppUpdateConfig.showExistingETag(), "test-etag")
            XCTAssertTrue(FileManager.default.fileExists(atPath: cacheURL.path))
        }
    }

    func testCachedReleaseBodyExpiresAfter24HoursAndClearsETag() throws {
        let storedAt = Date(timeIntervalSince1970: 1_700_000_000)
        let cacheURL = try seedReleaseBodyCache(body: Data("{}".utf8), storedAt: storedAt)
        let now = storedAt.addingTimeInterval(24 * 60 * 60 + 1)

        XCTAssertNil(AppUpdateConfig.showCachedReleaseBody(now: now))
        XCTAssertNil(AppUpdateConfig.showExistingETag())
        XCTAssertFalse(FileManager.default.fileExists(atPath: cacheURL.path))
    }

    func testFutureDatedCachedReleaseBodyClearsBodyAndETag() throws {
        let storedAt = Date(timeIntervalSince1970: 1_700_000_000)
        let cacheURL = try seedReleaseBodyCache(body: Data("{}".utf8), storedAt: storedAt)
        let now = storedAt.addingTimeInterval(-1)

        XCTAssertNil(AppUpdateConfig.showCachedReleaseBody(now: now))
        XCTAssertNil(AppUpdateConfig.showExistingETag())
        XCTAssertFalse(FileManager.default.fileExists(atPath: cacheURL.path))
    }

    func testCheckForUpdateSurfacesRateLimit() async {
        // Given: the server responds 429 (rate limited)
        let service = AppUpdateService(session: MockURLSession(statusCode: 429, data: Data()))
        do {
            _ = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)
            XCTFail("expected rateLimited error")
        } catch let error as AppUpdateServiceError {
            XCTAssertEqual(error, .rateLimited(retryAfter: nil))
        } catch {
            XCTFail("unexpected error: \(error)")
        }
    }

    func testCheckForUpdateWiresRetryAfterDeltaSecondsToRateLimitError() async {
        let service = AppUpdateService(session: MockURLSession(
            statusCode: 429,
            data: Data(),
            headerFields: ["Retry-After": "120"]
        ))

        do {
            _ = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)
            XCTFail("expected rateLimited error")
        } catch let error as AppUpdateServiceError {
            XCTAssertEqual(error, .rateLimited(retryAfter: "120"))
        } catch {
            XCTFail("unexpected error: \(error)")
        }
    }

    func testCheckForUpdateWiresRetryAfterHttpDateToRateLimitError() async {
        let retryAfter = "Tue, 14 Nov 2023 22:18:20 GMT"
        let service = AppUpdateService(session: MockURLSession(
            statusCode: 403,
            data: Data(),
            headerFields: ["Retry-After": retryAfter]
        ))

        do {
            _ = try await service.checkForUpdate(currentVersion: "0.1.0", skippedVersion: nil)
            XCTFail("expected rateLimited error")
        } catch let error as AppUpdateServiceError {
            XCTAssertEqual(error, .rateLimited(retryAfter: retryAfter))
        } catch {
            XCTFail("unexpected error: \(error)")
        }
    }

    func testParseRetryAfterHandlesDeltaSecondsHttpDatesClampingAndFallbacks() {
        let base = Date(timeIntervalSince1970: 1_700_000_000) // Tue, 14 Nov 2023 22:13:20 GMT

        XCTAssertEqual(AppUpdateService.parseRetryAfter(nil, now: base), AppUpdateService.defaultRateLimitBackoff)
        XCTAssertEqual(AppUpdateService.parseRetryAfter("   ", now: base), AppUpdateService.defaultRateLimitBackoff)
        XCTAssertEqual(AppUpdateService.parseRetryAfter("not-a-date", now: base), AppUpdateService.defaultRateLimitBackoff)
        XCTAssertEqual(AppUpdateService.parseRetryAfter("-30", now: base), AppUpdateService.defaultRateLimitBackoff)

        XCTAssertEqual(AppUpdateService.parseRetryAfter("0", now: base), 0)
        XCTAssertEqual(AppUpdateService.parseRetryAfter(" 120 ", now: base), 120)
        XCTAssertEqual(
            AppUpdateService.parseRetryAfter("999999999", now: base),
            AppUpdateService.maxRateLimitBackoff
        )
        XCTAssertEqual(
            AppUpdateService.parseRetryAfter("99999999999999999999999999", now: base),
            AppUpdateService.maxRateLimitBackoff
        )

        // IMF-fixdate: 5 minutes after base.
        XCTAssertEqual(
            AppUpdateService.parseRetryAfter("Tue, 14 Nov 2023 22:18:20 GMT", now: base),
            300,
            accuracy: 0.5
        )
        // Past HTTP-date clamps to 0.
        XCTAssertEqual(
            AppUpdateService.parseRetryAfter("Tue, 14 Nov 2023 22:00:00 GMT", now: base),
            0,
            accuracy: 0.5
        )
        // Far-future HTTP-date clamps to maxRateLimitBackoff.
        XCTAssertEqual(
            AppUpdateService.parseRetryAfter("Thu, 16 Nov 2023 22:13:20 GMT", now: base),
            AppUpdateService.maxRateLimitBackoff,
            accuracy: 0.5
        )
        // Obsolete RFC 850 and ANSI C asctime formats.
        XCTAssertEqual(
            AppUpdateService.parseRetryAfter("Tuesday, 14-Nov-23 22:18:20 GMT", now: base),
            300,
            accuracy: 0.5
        )
        XCTAssertEqual(
            AppUpdateService.parseRetryAfter("Tue Nov 14 22:18:20 2023", now: base),
            300,
            accuracy: 0.5
        )
    }
}
