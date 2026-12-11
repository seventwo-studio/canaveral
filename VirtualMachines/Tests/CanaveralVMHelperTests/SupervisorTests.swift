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
    var onStop: (() -> Void)?
    var stopGate: CheckedContinuation<Void, Never>?
    var requiresInstallation = false
    var installationGate: CheckedContinuation<Bool, Never>?
    var onInstall: (() -> Void)?
    var onInstallExit: (() -> Void)?
    var completedInstallError: PolicyError?
    var installationRecords: [InstallPhase] = []
    var failingOutcome: InstallPhase?
    var onOutcomeWriteFailure: (() -> Void)?

    func install() async throws {
        events.append("install")
        let completed = await withCheckedContinuation {
            installationGate = $0
            onInstall?()
        }
        defer { onInstallExit?() }
        guard completed else { throw PolicyError.installFailed }
        if let completedInstallError { throw completedInstallError }
    }
    func cancelInstallation() { events.append("cancel install") }
    func recordInstallation(_ phase: InstallPhase, reason: PolicyError?) throws {
        if failingOutcome == phase {
            onOutcomeWriteFailure?()
            throw CocoaError(.fileWriteOutOfSpace)
        }
        installationRecords.append(phase)
        if phase == .installed { requiresInstallation = false }
    }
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
        if let onStop {
            await withCheckedContinuation { continuation in
                stopGate = continuation
                onStop()
            }
        }
        state = proveStop ? .stopped : unprovedStop
    }
}

final class SupervisorTests: XCTestCase {
    @MainActor func testTerminalInstallWriteFailureHoldsProofUntilPersistenceRecovers() async throws {
        for terminal in [InstallPhase.install_failed, .install_cancelled] {
            let clock = Clock()
            let guest = FakeGuest()
            guest.requiresInstallation = true
            let supervisor = Supervisor(guest: guest, supervised: true, now: clock.get)
            try supervisor.arm(instant: 30, epoch: 1)
            let entered = expectation(description: "installer entered")
            guest.onInstall = { entered.fulfill() }
            try supervisor.install()
            await fulfillment(of: [entered], timeout: 2)
            if terminal == .install_cancelled {
                let stopped = await supervisor.forceStop()
                XCTAssertFalse(stopped)
            }
            let writeFailed = expectation(description: "terminal receipt write failed")
            guest.failingOutcome = terminal
            guest.onOutcomeWriteFailure = { writeFailed.fulfill() }
            guest.installationGate?.resume(returning: false)
            await fulfillment(of: [writeFailed], timeout: 2)
            guest.onOutcomeWriteFailure = nil
            XCTAssertEqual(supervisor.state, .unknown)
            XCTAssertTrue(supervisor.installOutcomeUnavailable)
            XCTAssertFalse(supervisor.stopConfirmed)
            let blocked = await supervisor.forceStop()
            XCTAssertFalse(blocked)
            XCTAssertEqual(guest.installationRecords, [.installing])

            guest.failingOutcome = nil
            let recovered = await supervisor.forceStop()
            XCTAssertTrue(recovered)
            XCTAssertTrue(supervisor.stopConfirmed)
            XCTAssertFalse(supervisor.installOutcomeUnavailable)
            XCTAssertEqual(guest.installationRecords, [.installing, terminal])
        }
    }

    @MainActor func testInterruptedInstallRetainsWriterUntilCallback() async throws {
        let clock = Clock()
        let guest = FakeGuest()
        guest.requiresInstallation = true
        let supervisor = Supervisor(guest: guest, supervised: true, now: clock.get)
        XCTAssertThrowsError(try supervisor.install()) { XCTAssertEqual($0 as? PolicyError, .unarmed) }
        try supervisor.arm(instant: 30, epoch: 1)
        do { try await supervisor.resume(); XCTFail("uninstalled guest booted") }
        catch { XCTAssertEqual(error as? PolicyError, .installRequired) }
        let entered = expectation(description: "installer entered")
        guest.onInstall = { entered.fulfill() }
        try supervisor.install()
        try supervisor.install()
        await fulfillment(of: [entered], timeout: 2)
        XCTAssertEqual(supervisor.state, .installing)
        XCTAssertEqual(guest.events, ["install"])
        clock.set(30)
        let pending = await supervisor.tick()
        XCTAssertFalse(pending)
        XCTAssertFalse(supervisor.stopConfirmed)
        XCTAssertEqual(guest.events, ["install", "cancel install"])
        let exited = expectation(description: "installer relinquished the writer")
        guest.onInstallExit = { exited.fulfill() }
        // The native callback may report success even after cancellation.
        guest.installationGate?.resume(returning: true)
        await fulfillment(of: [exited], timeout: 2)
        let stopped = await supervisor.parentDied()
        XCTAssertTrue(stopped)
        XCTAssertTrue(guest.requiresInstallation)
        XCTAssertEqual(guest.installationRecords, [.installing, .install_cancelled])
        XCTAssertThrowsError(try supervisor.install()) { XCTAssertEqual($0 as? PolicyError, .expired) }
    }

    @MainActor func testDetachDuringInstallCancelsAndWaitsForInstaller() async throws {
        let guest = FakeGuest()
        guest.requiresInstallation = true
        let supervisor = Supervisor(guest: guest, supervised: true)
        try supervisor.arm(instant: UInt64.max, epoch: 1)
        let entered = expectation(description: "installer entered")
        guest.onInstall = { entered.fulfill() }
        try supervisor.install()
        await fulfillment(of: [entered], timeout: 2)
        guest.state = .running
        let paused = await supervisor.detach()
        XCTAssertFalse(paused)
        let pending = await supervisor.parentDied()
        XCTAssertFalse(pending)
        XCTAssertEqual(guest.events, ["install", "cancel install"])
        let exited = expectation(description: "installer callback after control loss")
        guest.onInstallExit = { exited.fulfill() }
        guest.state = .stopped
        guest.installationGate?.resume(returning: true)
        await fulfillment(of: [exited], timeout: 2)
        XCTAssertEqual(guest.installationRecords, [.installing, .install_cancelled])
        XCTAssertTrue(supervisor.stopConfirmed)
    }

    @MainActor func testInstallHaltTimeoutFencesButPreservesUnknownOutcome() async throws {
        let guest = FakeGuest()
        guest.requiresInstallation = true
        guest.completedInstallError = .installOutcomeUnavailable
        let supervisor = Supervisor(guest: guest, supervised: true)
        try supervisor.arm(instant: UInt64.max, epoch: 1)
        let entered = expectation(description: "installer entered")
        guest.onInstall = { entered.fulfill() }
        try supervisor.install()
        await fulfillment(of: [entered], timeout: 2)
        let exited = expectation(description: "proved installer completion without proved halt")
        guest.onInstallExit = { exited.fulfill() }
        guest.state = .running
        guest.installationGate?.resume(returning: true)
        await fulfillment(of: [exited], timeout: 2)
        XCTAssertEqual(supervisor.state, .unknown)
        XCTAssertFalse(supervisor.stopConfirmed)
        XCTAssertTrue(supervisor.needsFence)
        let stopped = await supervisor.tick()
        XCTAssertTrue(stopped)
        XCTAssertEqual(guest.events, ["install", "stop"])
        XCTAssertTrue(supervisor.stopConfirmed)
        XCTAssertEqual(supervisor.state, .unknown)
        XCTAssertEqual(guest.installationRecords, [.installing])
    }

    @MainActor func testSuccessfulInstallReplaysBeforeExplicitBoot() async throws {
        let guest = FakeGuest()
        guest.requiresInstallation = true
        let clock = Clock()
        let supervisor = Supervisor(guest: guest, supervised: true, now: clock.get)
        try supervisor.arm(instant: 30, epoch: 1)
        let entered = expectation(description: "installer entered")
        guest.onInstall = { entered.fulfill() }
        try supervisor.install()
        await fulfillment(of: [entered], timeout: 2)
        let exited = expectation(description: "installation complete")
        guest.onInstallExit = { exited.fulfill() }
        guest.installationGate?.resume(returning: true)
        await fulfillment(of: [exited], timeout: 2)
        XCTAssertEqual(supervisor.state, .installed)
        try supervisor.install()
        XCTAssertEqual(guest.events, ["install"])
        try await supervisor.resume()
        try await supervisor.pause()
        try await supervisor.resume()
        let stopped = await supervisor.forceStop()
        XCTAssertTrue(stopped)
        XCTAssertEqual(guest.events, ["install", "start", "pause", "resume", "stop"])
    }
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

    @MainActor func testForceStopReportsOnlyProvedStop() async throws {
        let guest = FakeGuest()
        let supervisor = Supervisor(guest: guest, supervised: false)
        try await supervisor.resume()
        guest.proveStop = false
        let outcome3 = await supervisor.forceStop()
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
        try supervisor.arm(instant: UInt64.max, epoch: 1)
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
        try supervisor.arm(instant: UInt64.max, epoch: 1)
        try await supervisor.resume()
        await supervisor.wake(acknowledged: false)
        XCTAssertEqual(guest.events, ["start", "stop"])
    }

    @MainActor func testWakeDuringPausePreventsResumeAndStopsAfterPauseCompletes() async throws {
        let guest = FakeGuest()
        let supervisor = Supervisor(guest: guest, supervised: false)
        try supervisor.arm(instant: UInt64.max, epoch: 1)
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

    @MainActor func testUnarmedSleepDoesNotPauseOrFence() async throws {
        let guest = FakeGuest()
        let supervisor = Supervisor(guest: guest, supervised: false)
        try await supervisor.resume()
        let acknowledged = await supervisor.sleep()
        XCTAssertTrue(acknowledged)
        await supervisor.wake(acknowledged: false)
        XCTAssertEqual(guest.events, ["start"])
    }

    @MainActor func testConcurrentStopWaitsForFrameworkProof() async throws {
        let guest = FakeGuest()
        let supervisor = Supervisor(guest: guest, supervised: false)
        try await supervisor.resume()
        let (stopping, entered) = AsyncStream<Void>.makeStream()
        guest.onStop = { entered.yield() }
        let first = Task { await supervisor.forceStop() }
        var stopEvents = stopping.makeAsyncIterator()
        _ = await stopEvents.next()
        XCTAssertFalse(supervisor.stopConfirmed)

        let (joining, joined) = AsyncStream<Void>.makeStream()
        let second = Task {
            joined.yield()
            return await supervisor.parentDied()
        }
        var joinEvents = joining.makeAsyncIterator()
        _ = await joinEvents.next()
        guest.state = .stopped
        XCTAssertTrue(supervisor.stopConfirmed, "a completed framework stop is observable before its callback")
        guest.stopGate?.resume()
        let firstProof = await first.value
        let secondProof = await second.value
        XCTAssertTrue(firstProof)
        XCTAssertTrue(secondProof)
        XCTAssertEqual(guest.events, ["start", "stop"])
    }

    func testIndependentDeadlineAndStopProof() throws {
        let clock = Clock()
        let stopping = DispatchSemaphore(value: 0)
        let expired = DispatchSemaphore(value: 0)
        let lease = FenceWatch(now: clock.get, notice: { stopping.signal() },
                               hardExit: { expired.signal() }, automatic: false)
        try lease.arm(instant: 30, epoch: 2)
        try lease.arm(instant: 60, epoch: 2)
        XCTAssertThrowsError(try lease.arm(instant: UInt64.max, epoch: 1))
        clock.set(60)
        lease.check()
        XCTAssertEqual(stopping.wait(timeout: .now()), .success)
        XCTAssertThrowsError(try lease.arm(instant: UInt64.max, epoch: 2))
        clock.set(1_000_000_059)
        lease.check()
        XCTAssertEqual(expired.wait(timeout: .now()), .timedOut)
        XCTAssertTrue(lease.confirmStop())
        clock.set(1_000_000_060)
        lease.check()
        XCTAssertEqual(expired.wait(timeout: .now()), .timedOut)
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

extension SupervisorTests {
    @MainActor func testFailedMacInstallDoesNotLookConfigured() async throws {
        let guest = FakeGuest()
        guest.requiresInstallation = true
        let now = Clock()
        let supervisor = Supervisor(guest: guest, supervised: true, now: now.get)
        try supervisor.arm(instant: 30, epoch: 1)
        let entered = expectation(description: "installer entered")
        guest.onInstall = { entered.fulfill() }
        try supervisor.install()
        await fulfillment(of: [entered], timeout: 2)
        let exited = expectation(description: "installer reported failure")
        guest.onInstallExit = { exited.fulfill() }
        guest.installationGate?.resume(returning: false)
        await fulfillment(of: [exited], timeout: 2)
        XCTAssertEqual(supervisor.state.rawValue, "install_failed")
    }
}
