import Darwin
@testable import CanaveralVMHelperCore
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
    var provePause = true
    var unprovedStop: GuestState = .stopping
    var pauseGate: CheckedContinuation<Void, Never>?
    var delayPause = false
    var onPause: (() -> Void)?
    func start() async throws { events.append("start"); state = .running }
    func pause() async throws {
        events.append("pause")
        if delayPause {
            await withCheckedContinuation {
                pauseGate = $0
                onPause?()
            }
        }
        if provePause { state = .paused }
    }
    func resume() async throws { events.append("resume"); state = .running }
    func stop() async throws {
        events.append("stop")
        state = proveStop ? .stopped : unprovedStop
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
        await supervisor.wake(acknowledged: true)
        XCTAssertEqual(guest.state, .paused)
        try await supervisor.resume()
        let outcome6 = await supervisor.sleep()
        XCTAssertTrue(outcome6)
        clock.set(31)
        await supervisor.wake(acknowledged: true)
        XCTAssertEqual(guest.events, ["start", "pause", "resume", "pause", "stop"])
        do { try await supervisor.resume(); XCTFail("expired resume succeeded") }
        catch { XCTAssertEqual(error as? PolicyError, .expired) }
    }

    @MainActor func testSleepAcknowledgementWaitsForPause() async throws {
        let guest = FakeGuest()
        let supervisor = Supervisor(guest: guest, supervised: false)
        try await supervisor.resume()
        guest.delayPause = true
        let pausing = expectation(description: "guest pause started")
        guest.onPause = { pausing.fulfill() }
        let sleep = Task { @MainActor in await supervisor.sleep() }
        await fulfillment(of: [pausing], timeout: 2)
        XCTAssertEqual(guest.state, .running)
        guest.pauseGate?.resume()
        let acknowledged = await sleep.value
        XCTAssertTrue(acknowledged)
        XCTAssertEqual(guest.state, .paused)
    }
}

extension SupervisorTests {
    @MainActor func testRefusesConcurrentTransitionAndUnprovedPause() async throws {
        let guest = FakeGuest()
        let supervisor = Supervisor(guest: guest, supervised: false)
        try await supervisor.resume()
        guest.delayPause = true
        guest.provePause = false
        let pausing = expectation(description: "guest pause started")
        guest.onPause = { pausing.fulfill() }
        let pause = Task { @MainActor in try await supervisor.pause() }
        await fulfillment(of: [pausing], timeout: 2)
        do { try await supervisor.pause(); XCTFail("concurrent pause succeeded") }
        catch { XCTAssertEqual(error as? PolicyError, .transition) }
        guest.pauseGate?.resume()
        do { try await pause.value; XCTFail("unproved pause succeeded") }
        catch { XCTAssertEqual(error as? PolicyError, .unproven) }
    }

    @MainActor func testUnknownGuestStateDoesNotProveStop() async throws {
        let guest = FakeGuest()
        let supervisor = Supervisor(guest: guest, supervised: false)
        try await supervisor.resume()
        guest.proveStop = false
        guest.unprovedStop = .unknown
        let result = await supervisor.forceStop()
        XCTAssertFalse(result)
        XCTAssertEqual(supervisor.state, .unknown)
    }

    @MainActor func testUnacknowledgedWakeFencesRunningGuest() async throws {
        let guest = FakeGuest()
        let supervisor = Supervisor(guest: guest, supervised: false)
        try await supervisor.resume()
        await supervisor.wake(acknowledged: false)
        XCTAssertEqual(guest.events, ["start", "stop"])
    }

    @MainActor func testWakeDuringPausePreventsResumeAndStopsAfterPauseCompletes() async throws {
        let guest = FakeGuest()
        let supervisor = Supervisor(guest: guest, supervised: false)
        try await supervisor.resume()
        guest.delayPause = true
        let pausing = expectation(description: "guest pause started")
        guest.onPause = { pausing.fulfill() }
        let sleep = Task { @MainActor in await supervisor.sleep() }
        await fulfillment(of: [pausing], timeout: 2)
        await supervisor.wake(acknowledged: false)
        do { try await supervisor.resume(); XCTFail("resume succeeded during an unacknowledged wake") }
        catch { XCTAssertEqual(error as? PolicyError, .expired) }
        guest.pauseGate?.resume()
        _ = await sleep.value
        let stopped = await supervisor.tick()
        XCTAssertTrue(stopped)
        XCTAssertEqual(guest.events, ["start", "pause", "stop"])
    }

    @MainActor func testGracePausesBeforeAttachAndNeverResumesAutomatically() async throws {
        let guest = FakeGuest()
        let supervisor = Supervisor(guest: guest, supervised: true)
        try supervisor.arm(instant: continuousNanoseconds() + 10_000_000_000, epoch: 1)
        try await supervisor.resume()
        let detached = await supervisor.detach()
        XCTAssertTrue(detached)
        XCTAssertEqual(guest.state, .paused)
        do { try await supervisor.resume(); XCTFail("resume succeeded before attachment") }
        catch { XCTAssertEqual(error as? PolicyError, .expired) }
        supervisor.reattach()
        XCTAssertEqual(guest.state, .paused)
        try await supervisor.resume()
        XCTAssertEqual(guest.events, ["start", "pause", "resume"])
    }

    @MainActor func testIndependentDeadlineAndParentFallbackWhileActorIsBlocked() throws {
        let clock = Clock()
        let stopping = DispatchSemaphore(value: 0)
        let expired = DispatchSemaphore(value: 0)
        let parent = DispatchSemaphore(value: 0)
        let lease = FenceWatch(now: clock.get, notice: { stopping.signal() }, hardExit: { expired.signal() })
        let owner = FenceWatch(now: clock.get, notice: {}, hardExit: { parent.signal() })
        try lease.arm(instant: 30, epoch: 2)
        try lease.arm(instant: 60, epoch: 2)
        XCTAssertThrowsError(try lease.arm(instant: UInt64.max, epoch: 1))
        let token = UUID()
        owner.watchParent(token)
        let queued = DispatchSemaphore(value: 0)
        DispatchQueue.global().async { owner.parentLost(token); queued.signal() }
        XCTAssertEqual(queued.wait(timeout: .now() + 2), .success)
        clock.set(60)
        XCTAssertEqual(stopping.wait(timeout: .now() + 2), .success)
        XCTAssertEqual(expired.wait(timeout: .now()), .timedOut)
        clock.set(1_000_000_040)
        XCTAssertEqual(parent.wait(timeout: .now() + 1), .success)
        lease.check()
        XCTAssertEqual(expired.wait(timeout: .now()), .timedOut)
        clock.set(1_000_000_060)
        XCTAssertEqual(expired.wait(timeout: .now() + 1), .success)
        withExtendedLifetime((lease, owner)) {}
    }

    func testControlTimeoutHasIndependentFallbackAndCannotBeRenewedLate() {
        let clock = Clock()
        let stopping = DispatchSemaphore(value: 0)
        let exited = DispatchSemaphore(value: 0)
        let fence = FenceWatch(now: clock.get, notice: { stopping.signal() }, hardExit: { exited.signal() })
        XCTAssertTrue(fence.renewControl(until: 30))
        clock.set(29)
        fence.check()
        XCTAssertTrue(fence.permitsResume)
        clock.set(30)
        fence.check()
        XCTAssertEqual(stopping.wait(timeout: .now() + 1), .success)
        XCTAssertFalse(fence.renewControl(until: 60))
        XCTAssertFalse(fence.permitsResume)
        clock.set(1_000_000_029)
        fence.check()
        XCTAssertEqual(exited.wait(timeout: .now()), .timedOut)
        clock.set(1_000_000_030)
        fence.check()
        XCTAssertEqual(exited.wait(timeout: .now() + 1), .success)
    }

    func testRelaySwitchesAnInheritedNonblockingSocket() {
        var sockets: [Int32] = [-1, -1]
        XCTAssertEqual(socketpair(AF_UNIX, SOCK_STREAM, 0, &sockets), 0)
        defer { sockets.forEach { close($0) } }
        let fd = sockets[0]
        XCTAssertEqual(fcntl(fd, F_SETFL, O_NONBLOCK), 0)
        XCTAssertTrue(makeBlockingRelayDescriptor(fd))
        XCTAssertEqual(fcntl(fd, F_GETFL) & O_NONBLOCK, 0)
        var sent: UInt8 = 42
        var received: UInt8 = 0
        XCTAssertEqual(write(sockets[1], &sent, 1), 1)
        XCTAssertEqual(read(fd, &received, 1), 1)
        XCTAssertEqual(received, sent)
    }
}
