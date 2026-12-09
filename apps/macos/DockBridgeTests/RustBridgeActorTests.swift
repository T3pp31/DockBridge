import Foundation
import XCTest
@testable import DockBridge

final class RustBridgeActorTests: XCTestCase {
    @MainActor
    func testRunBlockingExecutesOffMainThread() async throws {
        let actor = RustBridgeActor()

        let wasMainThread = await actor.runBlocking {
            Thread.isMainThread
        }

        XCTAssertFalse(wasMainThread)
    }

    func testRunBlockingPropagatesOperationError() async {
        let actor = RustBridgeActor()

        do {
            _ = try await actor.runBlocking { () throws -> Void in
                throw SampleError()
            }
            XCTFail("Expected operation error")
        } catch is SampleError {
            return
        } catch {
            XCTFail("Unexpected error: \(error)")
        }
    }

    func testBlockingWorkReturnsOperationValue() async {
        let value = await BlockingWork.run {
            42
        }

        XCTAssertEqual(value, 42)
    }

    func testBlockingWorkPropagatesOperationError() async {
        do {
            _ = try await BlockingWork.run { () throws -> Void in
                throw SampleError()
            }
            XCTFail("Expected operation error")
        } catch is SampleError {
            return
        } catch {
            XCTFail("Unexpected error: \(error)")
        }
    }
}

private struct SampleError: Error {}
