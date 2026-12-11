import Darwin
import Foundation

public enum GuestState: String, Sendable {
    case configured, installing, running, paused, stopping, stopped, unknown
    case installed, install_failed, install_cancelled
}

public enum InstallPhase: String, Codable, Sendable {
    case installing, installed, install_failed, install_cancelled
}

public enum PolicyError: String, Error, Codable {
    case staleEpoch = "deadline_epoch_stale"
    case expired = "deadline_or_launch_generation_expired"
    case unarmed = "deadline_required"
    case transition = "instance_stop_is_in_progress"
    case unproven = "cannot_verify_workload_stop"
    case installRequired = "mac_os_install_required"
    case installFailed = "mac_os_install_failed"
    case installOutcomeUnavailable = "mac_os_install_outcome_unavailable"
    case guestLimit = "mac_os_guest_limit_reached"
}

@MainActor public protocol Guest: AnyObject {
    var state: GuestState { get }
    func start() async throws
    func pause() async throws
    func resume() async throws
    func stop() async throws
    func disconnectRelay()
    var requiresInstallation: Bool { get }
    func install() async throws
    func cancelInstallation()
    func recordInstallation(_ phase: InstallPhase, reason: PolicyError?) throws
}

public extension Guest {
    func disconnectRelay() {}
    var requiresInstallation: Bool { false }
    func install() async throws { throw PolicyError.installRequired }
    func cancelInstallation() {}
    func recordInstallation(_ phase: InstallPhase, reason: PolicyError?) throws {}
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
    private var disconnected = false
    private var stopTask: Task<Bool, Never>?
    private var installing = false
    private var installFailure: PolicyError?
    private var installPhase: InstallPhase?
    private var pendingInstallOutcome: (phase: InstallPhase, reason: PolicyError?)?
    private var installOutcomeUnresolved = false
    public var installOutcomeUnavailable: Bool { pendingInstallOutcome != nil || installOutcomeUnresolved }
    private let beforeExecution: () throws -> Void

    public init(guest: any Guest, supervised: Bool, now: @escaping @Sendable () -> UInt64 = continuousNanoseconds,
                beforeExecution: @escaping () throws -> Void = {}) {
        self.guest = guest
        self.supervised = supervised
        self.now = now
        self.beforeExecution = beforeExecution
    }

    public var state: GuestState {
        if installOutcomeUnavailable { return .unknown }
        guard installing || guest.state == .configured else { return guest.state }
        guard let installPhase else { return guest.state }
        return GuestState(rawValue: installPhase.rawValue) ?? .unknown
    }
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
        if fenced || sleeping || disconnected || expired { throw PolicyError.expired }
        if supervised && deadline == nil { throw PolicyError.unarmed }
        if transition { throw PolicyError.transition }
        if installOutcomeUnavailable { throw PolicyError.installOutcomeUnavailable }
        if let installFailure { throw installFailure }
        if guest.requiresInstallation { throw PolicyError.installRequired }
        transition = true
        do {
            switch guest.state {
            case .configured: try beforeExecution(); try await guest.start()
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

    public func install() throws {
        if fenced || sleeping || disconnected || expired { throw PolicyError.expired }
        if !supervised || deadline == nil { throw PolicyError.unarmed }
        if installing { return }
        if installOutcomeUnavailable { throw PolicyError.installOutcomeUnavailable }
        if let installFailure { throw installFailure }
        guard guest.requiresInstallation else { return }
        guard !transition, guest.state == .configured else { throw PolicyError.transition }
        do { try guest.recordInstallation(.installing, reason: nil) }
        catch { throw PolicyError.installOutcomeUnavailable }
        installPhase = .installing
        transition = true
        installing = true
        Task {
            defer { installing = false; transition = false }
            var failure: PolicyError?
            do {
                if !fenced && !expired {
                    try beforeExecution()
                    try await guest.install()
                }
            } catch PolicyError.installOutcomeUnavailable {
                // Leave the durable in-progress receipt as a hold on the
                // disk, while fencing this run through the normal stop path.
                installOutcomeUnresolved = true
                fenced = true
                return
            } catch {
                failure = (error as? PolicyError) ?? .installFailed
            }
            if fenced || expired {
                pendingInstallOutcome = (.install_cancelled, nil)
            } else if let failure {
                pendingInstallOutcome = (.install_failed, failure)
            } else {
                pendingInstallOutcome = (.installed, nil)
            }
            if !persistInstallOutcome() { fenced = true }
        }
    }

    private func persistInstallOutcome() -> Bool {
        guard let pendingInstallOutcome else { return true }
        do {
            try guest.recordInstallation(pendingInstallOutcome.phase, reason: pendingInstallOutcome.reason)
            installPhase = pendingInstallOutcome.phase
            installFailure = pendingInstallOutcome.reason
            self.pendingInstallOutcome = nil
            return true
        } catch { return false }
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

    public var installationInProgress: Bool { installing }

    public var needsFence: Bool { fenced || expired }

    public func parentDied() async -> Bool { await forceStop() }

    public func detach() async -> Bool {
        disconnected = true
        guest.disconnectRelay()
        do {
            try await pause()
            return true
        } catch { return false }
    }

    public func reattach() { disconnected = false }

    /// Only a stopped guest can prove a stop. A start, install or pause
    /// that still owns the transition may change the state again.
    public var stopConfirmed: Bool {
        pendingInstallOutcome == nil && (!transition || stopTask != nil)
            && (guest.state == .configured || guest.state == .stopped)
    }

    /// The caller can treat true as positive proof of halted vCPUs.
    public func forceStop() async -> Bool {
        fenced = true
        if installing {
            guest.cancelInstallation()
            return false
        }
        guard persistInstallOutcome() else { return false }
        if stopConfirmed { return true }
        if let stopTask { return await stopTask.value }
        if transition { return false }
        transition = true
        let task = Task {
            defer { self.transition = false; self.stopTask = nil }
            try? await self.guest.stop()
            if self.expired, self.guest.state == .running {
                // Inhibit execution while stop remains unproved.
                try? await self.guest.pause()
            }
            return self.guest.state == .stopped
        }
        stopTask = task
        return await task.value
    }
}

/// Darwin accept and duplicated descriptors can carry the nonblocking flag.
public func makeBlockingRelayDescriptor(_ fd: Int32) -> Bool {
    let flags = fcntl(fd, F_GETFL)
    return flags >= 0 && fcntl(fd, F_SETFL, flags & ~O_NONBLOCK) == 0
}
