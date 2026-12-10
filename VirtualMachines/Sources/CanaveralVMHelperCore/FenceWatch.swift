import Darwin
import Foundation

/// Continuous-clock checks on a private dispatch queue. The VM actor may
/// attempt a framework stop but cannot postpone the hard fallback.
public final class FenceWatch: @unchecked Sendable {
    private let lock = NSLock()
    private let now: @Sendable () -> UInt64
    private let notice: @Sendable () -> Void
    private let hardExit: @Sendable () -> Void
    private let timer: DispatchSourceTimer
    private var deadline: UInt64?
    private var epoch: UInt64?
    private var parentLimit: UInt64?
    private var parentToken: UUID?
    private var parentGone = false
    private var controlLimit: UInt64?
    private var controlNoticeSent = false
    private var sleepLimit: UInt64?
    private var sleepCycle: UInt64 = 0
    private var sleepWasAcknowledged = false
    private var stopLimit: UInt64?
    private var fired = false
    private var exited = false

    public init(now: @escaping @Sendable () -> UInt64 = continuousNanoseconds,
                notice: @escaping @Sendable () -> Void, hardExit: @escaping @Sendable () -> Void = { _exit(1) }) {
        self.now = now
        self.notice = notice
        self.hardExit = hardExit
        timer = DispatchSource.makeTimerSource(queue: DispatchQueue(label: "canaveral.vm.fence", qos: .userInitiated))
        timer.schedule(deadline: .now(), repeating: .milliseconds(5), leeway: .milliseconds(1))
        timer.setEventHandler { [weak self] in self?.check() }
        timer.activate()
    }

    deinit { timer.cancel() }

    public func arm(instant: UInt64, epoch proposed: UInt64, accept: () throws -> Void = {}) throws {
        try lock.withLock {
            let time = now()
            if let epoch, proposed < epoch { throw PolicyError.staleEpoch }
            if fired || deadline.map({ time >= $0 }) == true { throw PolicyError.expired }
            try accept()
            deadline = instant
            epoch = proposed
        }
    }

    public func watchParent(_ token: UUID) {
        lock.withLock {
            parentToken = token
            parentGone = false
        }
    }

    public func observeParent(_ pid: Int32, token: UUID, onExit: @escaping @Sendable () -> Void) -> DispatchSourceProcess? {
        guard pid > 1, kill(pid, 0) == 0 else { return nil }
        let source = DispatchSource.makeProcessSource(identifier: pid, eventMask: .exit,
                                                     queue: .global(qos: .userInitiated))
        watchParent(token)
        source.setEventHandler { [weak self] in
            self?.parentLost(token)
            onExit()
        }
        source.resume()
        guard kill(pid, 0) == 0 else {
            parentLost(token)
            source.cancel()
            return nil
        }
        return source
    }

    public func parentLost(_ token: UUID? = nil) {
        lock.withLock {
            guard token == parentToken else { return }
            parentGone = true
            parentLimit = min(parentLimit ?? .max, now() + 1_000_000_000)
        }
    }

    public func parentPaused(until: UInt64) {
        lock.withLock {
            guard !exited, parentLimit.map({ now() < $0 }) == true else { return }
            parentLimit = until + 1_000_000_000
        }
    }

    /// Renew control only before the previous deadline. A confirmed pause
    /// allows a new controller to take over within the original grace.
    public func renewControl(until: UInt64, recoveringUntil: UInt64? = nil) -> Bool {
        lock.withLock {
            let time = now()
            guard !exited, !parentGone, stopLimit == nil,
                  parentLimit.map({ time < $0 }) ?? true,
                  recoveringUntil.map({ time < $0 }) ?? (controlLimit.map { time < $0 } ?? true)
            else { return false }
            controlLimit = until
            controlNoticeSent = false
            parentLimit = nil
            return true
        }
    }

    public func controlLost() {
        lock.withLock {
            let time = now()
            let hardLimit = min(time, controlLimit ?? time) + 1_000_000_000
            parentLimit = min(parentLimit ?? .max, hardLimit)
            controlLimit = nil
            parentGone = true
        }
    }
    public func sleepPending() -> UInt64 {
        lock.withLock {
            sleepCycle &+= 1
            sleepWasAcknowledged = false
            sleepLimit = min(sleepLimit ?? .max, now() + 2_000_000_000)
            return sleepCycle
        }
    }

    public func sleepStatus() -> (cycle: UInt64, acknowledged: Bool) {
        lock.withLock { (sleepCycle, sleepWasAcknowledged) }
    }

    public func sleepAcknowledged(_ cycle: UInt64) {
        lock.withLock {
            guard cycle == sleepCycle, sleepLimit.map({ now() < $0 }) == true else { return }
            sleepWasAcknowledged = true
            sleepLimit = nil
        }
    }

    public var permitsResume: Bool {
        lock.withLock {
            !exited && !parentGone && sleepLimit == nil && stopLimit == nil
                && (controlLimit.map { now() < $0 } ?? true)
                && (deadline.map { now() < $0 } ?? true)
        }
    }

    public func stopPending() {
        lock.withLock { stopLimit = min(stopLimit ?? .max, now() + 1_000_000_000) }
    }

    func check() {
        let actions = lock.withLock {
            let time = now()
            let expired = deadline.map { time >= $0 } ?? false
            let controlExpired = controlLimit.map { time >= $0 } ?? false
            let notify = (expired && !fired) || (controlExpired && !controlNoticeSent)
            controlNoticeSent = controlNoticeSent || controlExpired
            fired = fired || expired
            let hard = deadline.map { time >= $0 && time - $0 >= 1_000_000_000 } == true
                || controlLimit.map { time >= $0 && time - $0 >= 1_000_000_000 } == true
                || parentLimit.map { time >= $0 } == true || sleepLimit.map { time >= $0 } == true
                || stopLimit.map { time >= $0 } == true
            let exit = hard && !exited
            exited = exited || hard
            return (notify, exit)
        }
        if actions.1 { hardExit() }
        if actions.0 { notice() }
    }
}
