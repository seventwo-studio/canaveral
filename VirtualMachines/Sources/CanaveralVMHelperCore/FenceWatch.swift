import Darwin
import Foundation

/// Continuous-clock lease and stop checks on a private dispatch queue. The VM
/// actor may attempt a framework stop but cannot postpone the hard fallback.
public final class FenceWatch: @unchecked Sendable {
    private let lock = NSLock()
    private let now: @Sendable () -> UInt64
    private let notice: @Sendable () -> Void
    private let hardExit: @Sendable () -> Void
    private let timer: DispatchSourceTimer?
    private var deadline: UInt64?
    private var epoch: UInt64?
    private var sleepLimit: UInt64?
    private var sleepCycle: UInt64 = 0
    private var sleepWasAcknowledged = true
    private var stopLimit: UInt64?
    private var fired = false
    private var exited = false
    private var stopped = false

    public init(now: @escaping @Sendable () -> UInt64 = continuousNanoseconds,
                notice: @escaping @Sendable () -> Void, hardExit: @escaping @Sendable () -> Void = { _exit(1) },
                automatic: Bool = true) {
        self.now = now
        self.notice = notice
        self.hardExit = hardExit
        timer = automatic ? DispatchSource.makeTimerSource(
            queue: DispatchQueue(label: "canaveral.vm.fence", qos: .userInitiated)
        ) : nil
        timer?.schedule(deadline: .now(), repeating: .milliseconds(5), leeway: .milliseconds(1))
        timer?.setEventHandler { [weak self] in self?.check() }
        timer?.activate()
    }

    deinit { timer?.cancel() }

    public func arm(instant: UInt64, epoch proposed: UInt64, accept: () throws -> Void = {}) throws {
        try lock.withLock {
            let time = now()
            if let epoch, proposed < epoch { throw PolicyError.staleEpoch }
            if fired || stopLimit != nil || deadline.map({ time >= $0 }) == true {
                throw PolicyError.expired
            }
            try accept()
            deadline = instant
            epoch = proposed
        }
    }

    public static func observeParent(_ pid: Int32, onExit: @escaping @Sendable () -> Void) -> DispatchSourceProcess? {
        guard pid > 1, kill(pid, 0) == 0 else { return nil }
        let source = DispatchSource.makeProcessSource(identifier: pid, eventMask: .exit,
                                                     queue: .global(qos: .userInitiated))
        source.setEventHandler(handler: onExit)
        source.resume()
        guard kill(pid, 0) == 0 else {
            source.cancel()
            return nil
        }
        return source
    }

    public func sleepPending() -> UInt64? {
        lock.withLock {
            guard deadline != nil else { return nil }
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
            !exited && !stopped && sleepLimit == nil && stopLimit == nil
                && (deadline.map { now() < $0 } ?? true)
        }
    }

    public func stopPending() {
        lock.withLock { stopLimit = min(stopLimit ?? .max, now() + 1_000_000_000) }
    }

    private func hardLimitReached(at time: UInt64) -> Bool {
        deadline.map { time >= $0 && time - $0 >= 1_000_000_000 } == true
            || sleepLimit.map { time >= $0 } == true || stopLimit.map { time >= $0 } == true
    }

    public func confirmStop() -> Bool {
        lock.withLock {
            guard !exited, !hardLimitReached(at: now()) else { return false }
            stopped = true
            return true
        }
    }

    func check() {
        let actions = lock.withLock {
            guard !stopped, !exited else { return (false, false) }
            let time = now()
            let expired = deadline.map { time >= $0 } ?? false
            let notify = expired && !fired
            fired = fired || expired
            exited = hardLimitReached(at: time)
            return (notify, exited)
        }
        if actions.1 { hardExit() }
        if actions.0 { notice() }
    }
}
