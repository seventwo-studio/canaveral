import CanaveralVMHelperCore
import Foundation
import XCTest

private final class Clock: @unchecked Sendable {
    private let lock = NSLock()
    private var value: UInt64 = 10
    func get() -> UInt64 { lock.withLock { value } }
    func set(_ value: UInt64) { lock.withLock { self.value = value } }
}

@MainActor private final class FakeGuest: Guest {
    var state: GuestState = .configured
    var events: [String] = []
    var proveStop = true
    var pauseGate: CheckedContinuation<Void, Never>?
    var delayPause = false
    func start() async throws { events.append("start"); state = .running }
    func pause() async throws {
        events.append("pause")
        if delayPause { await withCheckedContinuation { pauseGate = $0 } }
        state = .paused
    }
    func resume() async throws { events.append("resume"); state = .running }
    func stop() async throws {
        events.append("stop")
        state = proveStop ? .stopped : .stopping
    }
}

final class SupervisorTests: XCTestCase {
    @MainActor func testStartsOnlyAfterArmingAndRejectsLowerEpoch() async throws {
        let clock = Clock()
        let guest = FakeGuest()
        let supervisor = Supervisor(guest: guest, supervised: true, now: clock.get)
        do { try await supervisor.resume(); XCTFail("unarmed start succeeded") }
        catch { XCTAssertEqual(error as? PolicyError, .unarmed) }
        XCTAssertTrue(guest.events.isEmpty)
        try supervisor.arm(instant: 30, epoch: 2)
        XCTAssertThrowsError(try supervisor.arm(instant: 99, epoch: 1)) {
            XCTAssertEqual($0 as? PolicyError, .staleEpoch)
        }
        try supervisor.arm(instant: 35, epoch: 2)
        try await supervisor.resume()
        clock.set(34)
        let outcome1 = await supervisor.tick()
        XCTAssertTrue(outcome1)
        XCTAssertEqual(guest.state, .running)
        clock.set(35)
        let outcome2 = await supervisor.tick()
        XCTAssertTrue(outcome2)
        XCTAssertEqual(guest.events, ["start", "stop"])
    }

    @MainActor func testParentDeathReportsOnlyProvedStop() async throws {
        let guest = FakeGuest()
        let supervisor = Supervisor(guest: guest, supervised: false)
        try await supervisor.resume()
        guest.proveStop = false
        let outcome3 = await supervisor.parentDied()
        XCTAssertFalse(outcome3)
        XCTAssertEqual(guest.state, .stopping)
        guest.proveStop = true
        let outcome4 = await supervisor.tick()
        XCTAssertTrue(outcome4)
        XCTAssertEqual(guest.state, .stopped)
    }

    @MainActor func testWakeStaysPausedAndExpiredWakeStops() async throws {
        let clock = Clock()
        let guest = FakeGuest()
        let supervisor = Supervisor(guest: guest, supervised: true, now: clock.get)
        try supervisor.arm(instant: 30, epoch: 1)
        try await supervisor.resume()
        let outcome5 = await supervisor.sleep()
        XCTAssertTrue(outcome5)
        XCTAssertEqual(guest.events, ["start", "pause"])
        await supervisor.wake()
        XCTAssertEqual(guest.state, .paused)
        try await supervisor.resume()
        let outcome6 = await supervisor.sleep()
        XCTAssertTrue(outcome6)
        clock.set(31)
        await supervisor.wake()
        XCTAssertEqual(guest.events, ["start", "pause", "resume", "pause", "stop"])
        do { try await supervisor.resume(); XCTFail("expired resume succeeded") }
        catch { XCTAssertEqual(error as? PolicyError, .expired) }
    }

    @MainActor func testSleepAcknowledgementWaitsForPause() async throws {
        let guest = FakeGuest()
        let supervisor = Supervisor(guest: guest, supervised: false)
        try await supervisor.resume()
        guest.delayPause = true
        var acknowledged = false
        let sleep = Task { @MainActor in
            acknowledged = await supervisor.sleep()
        }
        while guest.pauseGate == nil { await Task.yield() }
        XCTAssertTrue(!acknowledged)
        XCTAssertEqual(guest.state, .running)
        guest.pauseGate?.resume()
        await sleep.value
        XCTAssertTrue(acknowledged)
        XCTAssertEqual(guest.state, .paused)
    }
}
