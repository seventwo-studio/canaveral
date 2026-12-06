import CanaveralVMHelperCore
import Foundation
import XCTest

final class WatchdogProcessTests: XCTestCase {
    func testRealParentExitReachesBlockedActorWatchdog() throws {
        let (process, input, output) = try launch("parent")
        let ended = expectation(description: "parent-watch fixture closes stdout")
        DispatchQueue.global().async {
            defer { ended.fulfill() }
            do {
                XCTAssertEqual(try output.read(upToCount: 6), Data("ready\n".utf8))
                try input.write(contentsOf: Data("exit\n".utf8))
                try input.close()
                let result = try output.readToEnd() ?? Data()
                XCTAssertEqual(String(decoding: result, as: UTF8.self), "parent exit\nparent fallback\n")
            } catch {
                XCTFail("Parent-watch fixture I/O failed: \(error)")
            }
        }
        wait(for: [ended], timeout: 15)
        if process.isRunning { process.terminate() }
        process.waitUntilExit()
        XCTAssertEqual(process.terminationStatus, 0)
    }

    func testRealHardExitWithBlockedActor() throws {
        let (process, input, output) = try launch("deadline")
        try input.close()
        let ended = expectation(description: "deadline fixture closes stdout")
        DispatchQueue.global().async {
            defer { ended.fulfill() }
            do {
                let bytes = try output.readToEnd() ?? Data()
                let lines = String(decoding: bytes, as: UTF8.self).split(separator: "\n")
                XCTAssertEqual(lines.count, 2)
                let deadline = try XCTUnwrap(lines.first?.split(separator: " ").last.flatMap { UInt64($0) })
                XCTAssertEqual(lines.last, "deadline")
                XCTAssertGreaterThanOrEqual(continuousNanoseconds(), deadline + 1_000_000_000)
            } catch {
                XCTFail("Deadline fixture I/O failed: \(error)")
            }
        }
        wait(for: [ended], timeout: 15)
        if process.isRunning && XCTWaiter.wait(for: [expectationForExit(process)], timeout: 2) != .completed {
            process.terminate()
        }
        process.waitUntilExit()
        XCTAssertEqual(process.terminationReason, .exit)
        XCTAssertEqual(process.terminationStatus, 1)
    }

    private func expectationForExit(_ process: Process) -> XCTestExpectation {
        let ended = XCTestExpectation(description: "fixture process exits")
        DispatchQueue.global().async {
            process.waitUntilExit()
            ended.fulfill()
        }
        return ended
    }

    private func launch(_ argument: String) throws -> (Process, FileHandle, FileHandle) {
        let products = Bundle(for: Self.self).bundleURL.deletingLastPathComponent()
        let process = Process()
        let input = Pipe()
        let output = Pipe()
        process.executableURL = products.appendingPathComponent("CanaveralVMWatchdogFixture")
        process.arguments = [argument]
        process.standardInput = input
        process.standardOutput = output
        try process.run()
        return (process, input.fileHandleForWriting, output.fileHandleForReading)
    }
}
