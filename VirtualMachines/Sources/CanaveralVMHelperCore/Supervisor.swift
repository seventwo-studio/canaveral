import Darwin
import Foundation

public enum GuestState: String, Sendable {
    case configured, running, paused, stopping, stopped, unknown
}

public enum PolicyError: String, Error {
    case staleEpoch = "deadline_epoch_stale"
    case expired = "deadline_or_launch_generation_expired"
    case unarmed = "deadline_required"
    case transition = "instance_stop_is_in_progress"
    case unproven = "cannot_verify_workload_stop"
}

@MainActor public protocol Guest: AnyObject {
    var state: GuestState { get }
    func start() async throws
    func pause() async throws
    func resume() async throws
    func stop() async throws
}

public func continuousNanoseconds() -> UInt64 {
    var scale = mach_timebase_info_data_t()
    mach_timebase_info(&scale)
    precondition(scale.denom != 0)
    return UInt64((UInt128(mach_continuous_time()) * UInt128(scale.numer)) / UInt128(scale.denom))
}

@MainActor public final class Supervisor {
    private let guest: any Guest
    private let now: @Sendable () -> UInt64
    private let supervised: Bool
    private var epoch: UInt64?
    private var deadline: UInt64?
    private var sleeping = false
    private var fenced = false
    private var transition = false

    public init(guest: any Guest, supervised: Bool, now: @escaping @Sendable () -> UInt64 = continuousNanoseconds) {
        self.guest = guest
        self.supervised = supervised
        self.now = now
    }

    public var state: GuestState { guest.state }
    private var expired: Bool { deadline.map { now() >= $0 } ?? false }

    public func arm(instant: UInt64, epoch proposed: UInt64) throws {
        if let epoch, proposed < epoch { throw PolicyError.staleEpoch }
        if fenced || expired { throw PolicyError.expired }
        let previous = deadline
        deadline = instant
        if let previous, now() >= previous {
            deadline = previous
            fenced = true
            throw PolicyError.expired
        }
        epoch = proposed
    }

    public func start() async throws {
        guard guest.state == .configured || guest.state == .running else { throw PolicyError.transition }
        try await resume()
    }

    public func resume() async throws {
        if fenced || sleeping || expired { throw PolicyError.expired }
        if supervised && deadline == nil { throw PolicyError.unarmed }
        if transition { throw PolicyError.transition }
        transition = true
        do {
            switch guest.state {
            case .configured: try await guest.start()
            case .paused: try await guest.resume()
            case .running: break
            default: throw PolicyError.transition
            }
        } catch {
            transition = false
            throw error
        }
        transition = false
        if fenced || expired {
            _ = await forceStop()
            throw PolicyError.expired
        }
        guard guest.state == .running else { throw PolicyError.unproven }
    }

    public func pause() async throws {
        if transition { throw PolicyError.transition }
        guard guest.state == .running else {
            if guest.state == .configured || guest.state == .paused { return }
            throw PolicyError.transition
        }
        transition = true
        defer { transition = false }
        try await guest.pause()
        guard guest.state == .paused || guest.state == .stopped else { throw PolicyError.unproven }
    }

    public func sleep() async -> Bool {
        guard deadline != nil else { return true }
        sleeping = true
        if transition {
            fenced = true
            return false
        }
        do {
            try await pause()
            return true
        } catch {
            return await forceStop()
        }
    }

    public func wake(acknowledged: Bool) async {
        guard deadline != nil else { return }
        if !acknowledged || expired {
            _ = await forceStop()
        }
        sleeping = false
    }

    public func tick() async -> Bool {
        if expired || fenced { return await forceStop() }
        return true
    }

    public var needsFence: Bool { fenced || expired }

    /// The caller can treat true as positive proof of halted vCPUs.
    public func forceStop() async -> Bool {
        fenced = true
        if transition { return false }
        if guest.state == .configured || guest.state == .stopped { return true }
        transition = true
        defer { transition = false }
        try? await guest.stop()
        if expired, guest.state == .running {
            // When force-stop fails, try to halt execution while stop remains unproved.
            try? await guest.pause()
        }
        return guest.state == .stopped
    }
}

/// Darwin accept and duplicated descriptors can carry the nonblocking flag.
public func makeBlockingRelayDescriptor(_ fd: Int32) -> Bool {
    let flags = fcntl(fd, F_GETFL)
    return flags >= 0 && fcntl(fd, F_SETFL, flags & ~O_NONBLOCK) == 0
}
