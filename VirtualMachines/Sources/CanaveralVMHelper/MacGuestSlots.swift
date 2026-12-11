import CanaveralVMHelperCore
import CanaveralVMSlotAnchor
import Darwin
import Foundation

struct MacHostBoot: Codable, Equatable, Sendable {
    let host: UUID
    let boot: UUID

    static func local() throws -> Self {
        var hostBytes = UUID().uuid
        var timeout = timespec(tv_sec: 1, tv_nsec: 0)
        let hostResult = withUnsafeMutableBytes(of: &hostBytes) {
            gethostuuid($0.baseAddress!.assumingMemoryBound(to: UInt8.self), &timeout)
        }
        var bootBytes = [UInt8](repeating: 0, count: 64)
        var size = bootBytes.count
        let result = bootBytes.withUnsafeMutableBytes {
            sysctlbyname("kern.bootsessionuuid", $0.baseAddress, &size, nil, 0)
        }
        let host = UUID(uuid: hostBytes)
        guard hostResult == 0, !host.isZero, result == 0, size > 0, size <= bootBytes.count,
              let boot = UUID(uuidString: String(decoding: bootBytes.prefix(size).prefix { $0 != 0 }, as: UTF8.self)),
              !boot.isZero else { throw ConfigurationError.slotJournalUnavailable }
        return Self(host: host, boot: boot)
    }
}

// Foundation may prefer the /var alias even after symlink resolution. Use the
// physical path for descriptor walks and for deduplicating the owner inventory.
func physicalPath(_ path: URL) throws -> URL {
    guard let resolved = realpath(path.path, nil) else { throw POSIXError(.init(rawValue: errno) ?? .EIO) }
    defer { free(resolved) }
    return URL(fileURLWithPath: String(cString: resolved), isDirectory: true)
}

private extension UUID {
    var isZero: Bool { uuidString == "00000000-0000-0000-0000-000000000000" }
}

private struct MacSlotReservation: Codable, Equatable {
    let run: Reference
    let session: MacHostBoot
    let directory: String
    var started: Bool
}

private struct MacSlotJournal: Codable, Equatable {
    let host: UUID
    var journalID: UUID?
    var sequence: UInt64
    var boot: UUID?
    var roots: [String]
    var reservations: [MacSlotReservation]
}

struct MacOperatorStop: Codable {
    let run: Reference
    let session: MacHostBoot
    let reason: String

    static func validReason(_ reason: String) -> Bool {
        !reason.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty && reason.utf8.count <= 4096
    }
}

private struct MacInstanceOwner: Decodable {
    struct Launch: Decodable {
        let previous_generation: UUID?
        let committed: Bool?
    }

    let instance: Reference.Instance
    let spec: Spec
    let macos_generation: UUID?
    let macos_session: MacHostBoot?
    let macos_launch: Launch?
}

private struct MacInstanceRun: Decodable {
    let reference: Reference
    let supervised: Bool
    let macos: Bool
    let state: String
    let framework_stop_confirmed: Bool?
    let never_launched: Bool?

    var stopped: Bool {
        state == "stopped" && (framework_stop_confirmed == true || never_launched == true)
    }

    var incompleteLaunch: Bool {
        framework_stop_confirmed != true
            && ((state == "launch_unknown" && never_launched != true)
                || (state == "stopped" && never_launched == true))
    }
}

private struct MacInstanceOwnerFile: Decodable {
    let protected_owner_v1: MacInstanceOwner?
    let spec: Spec?
}

/// Paths are reported only to the local operator invoking the provisioner.
struct MacSlotProvisioningBlocked: Error {
    let evidence: [String]
}

/// Shared by the daemon's helpers and retained by the kernel for the boot.
/// File restores cannot access the POSIX shared memory namespace.
private final class MacSlotWatermark {
    private let anchor: OpaquePointer
    let sequence: UInt64
    let boot: UUID?
    let journalID: UUID?

    init(_ name: String) throws {
        guard let anchor = cnv_slot_open(name) else { throw ConfigurationError.slotJournalUnavailable }
        var sequence: UInt64 = 0
        var bootBytes = UUID().uuid
        var journalBytes = UUID().uuid
        let valid = withUnsafeMutableBytes(of: &bootBytes) { boot in
            withUnsafeMutableBytes(of: &journalBytes) { journal in
                cnv_slot_read(anchor, &sequence, boot.baseAddress?.assumingMemoryBound(to: UInt8.self),
                              journal.baseAddress?.assumingMemoryBound(to: UInt8.self))
            }
        }
        guard valid else {
            cnv_slot_close(anchor)
            throw ConfigurationError.slotJournalUnavailable
        }
        self.anchor = anchor
        self.sequence = sequence
        let boot = UUID(uuid: bootBytes)
        let journal = UUID(uuid: journalBytes)
        self.boot = boot.isZero ? nil : boot
        self.journalID = journal.isZero ? nil : journal
    }

    deinit { cnv_slot_close(anchor) }

    func advance(to next: UInt64, boot: UUID, journal: UUID) throws {
        let written = withUnsafeBytes(of: boot.uuid) { boot in
            withUnsafeBytes(of: journal.uuid) { journal in
                cnv_slot_advance(anchor, sequence, next, boot.baseAddress?.assumingMemoryBound(to: UInt8.self),
                                 journal.baseAddress?.assumingMemoryBound(to: UInt8.self))
            }
        }
        guard written else { throw ConfigurationError.slotJournalUnavailable }
    }
}

struct MacGuestSlots: Sendable {
    let directory: URL
    let watermark: String
    var identity: @Sendable () throws -> MacHostBoot = { try MacHostBoot.local() }
    var liveProcesses: @Sendable () throws -> [String] = { try MacGuestSlots.localWriters() }

    // The host lock and monotonic ownership history survive loss of the journal.
    static let lockBudget: UInt64 = 2_000_000_000
    private var anchors: URL { directory.appendingPathExtension("ownership") }
    private var journalPath: URL { directory.appendingPathComponent("slots.json") }
    private var anchorPath: URL { anchors.appendingPathComponent("owners.json") }

    static func host() -> Self {
        Self(directory: FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent(".canaveral-macos-slots", isDirectory: true), watermark: "/cnv-mac-slots-\(geteuid())")
    }

    private func privateDirectory(_ path: URL, create: Bool = false) throws {
        if create && mkdir(path.path, 0o700) != 0 && errno != EEXIST {
            throw ConfigurationError.slotJournalUnavailable
        }
        var info = stat()
        guard lstat(path.path, &info) == 0, info.st_uid == geteuid(),
              info.st_mode & S_IFMT == S_IFDIR, info.st_mode & 0o077 == 0
        else { throw ConfigurationError.slotJournalUnavailable }
    }

    private func read<T: Decodable>(_ type: T.Type, at path: URL) throws -> T? {
        let fd = open(path.path, O_RDONLY | O_NOFOLLOW | O_NONBLOCK | O_CLOEXEC)
        if fd < 0 && errno == ENOENT { return nil }
        guard fd >= 0 else { throw ConfigurationError.slotJournalUnavailable }
        let file = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        var info = stat()
        guard fstat(fd, &info) == 0, info.st_uid == geteuid(),
              info.st_mode & S_IFMT == S_IFREG, info.st_mode & 0o077 == 0
        else { throw ConfigurationError.slotJournalUnavailable }
        return try JSONDecoder().decode(type, from: file.readToEnd() ?? Data())
    }

    private func locked(create: Bool = false, _ change: (MacHostBoot) throws -> Void) throws {
        try privateDirectory(anchors, create: create)
        let lock = open(anchors.appendingPathComponent("lock").path,
                        O_RDWR | O_NOFOLLOW | O_CLOEXEC | (create ? O_CREAT : 0), 0o600)
        guard lock >= 0 else { throw ConfigurationError.slotJournalUnavailable }
        defer { close(lock) }
        var info = stat()
        guard fstat(lock, &info) == 0, info.st_uid == geteuid(),
              info.st_mode & S_IFMT == S_IFREG, info.st_mode & 0o077 == 0
        else { throw ConfigurationError.slotJournalUnavailable }
        let end = continuousNanoseconds() + Self.lockBudget
        while flock(lock, LOCK_EX | LOCK_NB) != 0 {
            let now = continuousNanoseconds()
            guard errno == EWOULDBLOCK || errno == EINTR, now < end
            else { throw ConfigurationError.slotJournalUnavailable }
            // Poll the kernel lock with a ceiling. A contender can proceed
            // as soon as the current transaction releases its descriptor.
            let delay = Int32(min(5, (end - now + 999_999) / 1_000_000))
            _ = poll(nil, 0, delay)
        }
        let current = try identity()
        guard !current.host.isZero, !current.boot.isZero else { throw ConfigurationError.slotJournalUnavailable }
        try change(current)
    }

    private func anchor(_ current: MacHostBoot) throws -> MacSlotJournal? {
        guard let saved = try read(MacSlotJournal.self, at: anchorPath) else { return nil }
        guard saved.host == current.host, saved.sequence > 0, saved.reservations.count <= 2,
              saved.journalID?.isZero != true,
              saved.reservations.allSatisfy({ $0.session.host == current.host && !$0.session.boot.isZero })
        else { throw ConfigurationError.slotJournalUnavailable }
        return saved
    }

    private func provenAnchor(_ current: MacHostBoot, watermark kernel: MacSlotWatermark) throws -> MacSlotJournal {
        guard let journal = try anchor(current), let boot = journal.boot, !boot.isZero, let journalID = journal.journalID
        else { throw ConfigurationError.slotJournalUnavailable }

        if let kernelBoot = kernel.boot {
            guard kernelBoot == current.boot, kernelBoot == boot, kernel.journalID == journalID,
                  kernel.sequence == journal.sequence
            else { throw ConfigurationError.slotJournalUnavailable }
        } else {
            // A missing object can come from an unlink within this boot.
            // Use the fresh kernel boot ID and an independent account census
            // before trusting an earlier boot's files.
            guard kernel.sequence == 0, boot != current.boot,
                  (try? liveProcesses())?.isEmpty == true
            else { throw ConfigurationError.slotJournalUnavailable }
        }
        return journal
    }

    private func commit(_ journal: inout MacSlotJournal, current: MacHostBoot,
                        watermark kernel: MacSlotWatermark, publishJournal: Bool = true) throws {
        let latest = max(kernel.sequence, journal.sequence)
        guard latest < UInt64.max, let journalID = journal.journalID else { throw ConfigurationError.slotJournalUnavailable }
        try kernel.advance(to: latest + 1, boot: current.boot, journal: journalID)
        journal.sequence = latest + 1
        journal.boot = current.boot
        // An interruption before both files catch up holds admission. The
        // watermark advances before any reservation authorizes execution.
        try persistVMReceipt(journal, named: anchorPath.lastPathComponent, in: anchors)
        if publishJournal { try persistVMReceipt(journal, named: journalPath.lastPathComponent, in: directory) }
    }

    private func transact(cleanup: Bool = false,
                          _ change: (inout MacSlotJournal, MacHostBoot) throws -> Void) throws {
        try locked { current in
            let kernel = try MacSlotWatermark(watermark)
            var journal = try provenAnchor(current, watermark: kernel)
            let currentJournal = (try? privateDirectory(directory)) != nil
                && (try? read(MacSlotJournal.self, at: journalPath)) == journal
            guard cleanup || currentJournal else { throw ConfigurationError.slotJournalUnavailable }
            let previous = journal
            try change(&journal, current)
            guard previous != journal else { return }
            // Cleanup can retire evidence with a missing or rolled-back journal
            // but must leave admission blocked until explicit provisioning.
            try commit(&journal, current: current, watermark: kernel, publishJournal: currentJournal)
        }
    }

    /// The caller supplies all pre-existing Apple driver roots when migrating.
    /// The durable host index also remembers roots of every later reservation.
    func initializeEmpty(roots: [String]) throws {
        try locked(create: true) { current in
            try privateDirectory(directory, create: true)
            var info = stat()
            guard lstat(journalPath.path, &info) != 0, errno == ENOENT
            else { throw ConfigurationError.slotJournalUnavailable }
            var journal = try anchor(current) ?? MacSlotJournal(host: current.host, journalID: nil, sequence: 0, boot: nil, roots: [], reservations: [])
            let registered = try roots.map { path -> String in
                guard path.hasPrefix("/") else { throw ConfigurationError.slotJournalUnavailable }
                let location = try physicalPath(URL(fileURLWithPath: path))
                try privateDirectory(location)
                return location.path
            }
            let kernel = try MacSlotWatermark(watermark)
            if let boot = kernel.boot {
                guard boot == current.boot, journal.journalID == nil || journal.journalID == kernel.journalID
                else { throw ConfigurationError.slotJournalUnavailable }
            } else if kernel.sequence > 0 && journal.journalID != nil {
                throw ConfigurationError.slotJournalUnavailable
            }
            var blocked = try liveProcesses()
            for slot in journal.reservations where !instanceStopProof(slot.run, in: URL(fileURLWithPath: slot.directory), current: current) {
                blocked.append(slot.directory)
            }
            for path in Set(journal.roots + registered).sorted() {
                let root = URL(fileURLWithPath: path)
                // Roots with completed instances may have been removed. The
                // independent reservation census above still covers lost state.
                if lstat(path, &info) != 0 && errno == ENOENT { continue }
                try privateDirectory(root)
                for instance in try FileManager.default.contentsOfDirectory(at: root, includingPropertiesForKeys: nil)
                    where UUID(uuidString: instance.lastPathComponent) != nil
                {
                    if try unprovedOwner(in: instance, current: current) { blocked.append(instance.path) }
                }
            }
            guard blocked.isEmpty else { throw MacSlotProvisioningBlocked(evidence: Array(Set(blocked)).sorted()) }
            journal.roots = Array(Set(journal.roots + registered)).sorted()
            journal.reservations.removeAll()
            journal.journalID = journal.journalID ?? kernel.journalID ?? UUID()
            try commit(&journal, current: current, watermark: kernel)
        }
    }

    private func macOwner(in instance: URL) throws -> MacInstanceOwner? {
        try privateDirectory(instance)
        guard let file = try read(MacInstanceOwnerFile.self, at: instance.appendingPathComponent("owner.json"))
        else { throw ConfigurationError.slotJournalUnavailable }
        guard let owner = file.protected_owner_v1 else {
            if let spec = file.spec, spec.macOSRestore == nil { return nil }
            throw ConfigurationError.slotJournalUnavailable
        }
        return owner.spec.macOSRestore == nil ? nil : owner
    }

    private func owner(in instance: URL) throws -> (run: Reference, session: MacHostBoot?)? {
        guard let owner = try macOwner(in: instance) else { return nil }
        guard let generation = owner.macos_generation else {
            var info = stat()
            guard lstat(instance.appendingPathComponent("run.json").path, &info) != 0, errno == ENOENT
            else { throw ConfigurationError.slotJournalUnavailable }
            return nil
        }
        return (Reference(instance: owner.instance, generation: generation), owner.macos_session)
    }

    private func unprovedOwner(in instance: URL, current: MacHostBoot) throws -> Bool {
        do {
            guard let owner = try macOwner(in: instance) else { return false }
            let run = try read(MacInstanceRun.self, at: instance.appendingPathComponent("run.json"))
            if let run, !run.macos || !run.supervised || run.reference.instance != owner.instance {
                return true
            }
            if let launch = owner.macos_launch, launch.committed != true {
                // Match Rust's owner-first repair. The reservation census
                // independently requires proof for every charged generation.
                let safe = owner.macos_generation == run?.reference.generation
                    ? run?.incompleteLaunch == true
                    : launch.previous_generation == run?.reference.generation && (run?.stopped ?? true)
                guard owner.macos_generation != nil, owner.macos_session == nil,
                      safe
                else { return true }
                return (try? syncVMReceiptDirectory(instance)) == nil
            }
            if owner.macos_launch != nil, owner.macos_generation != run?.reference.generation { return true }
            if let run, owner.macos_generation != run.reference.generation {
                guard run.incompleteLaunch else { return true }
                return (try? syncVMReceiptDirectory(instance)) == nil
            }
            if run?.stopped == true { return (try? syncVMReceiptDirectory(instance)) == nil }
            guard let generation = owner.macos_generation else { return false }
            let reference = Reference(instance: owner.instance, generation: generation)
            return !instanceStopProof(reference, in: instance, current: current)
        } catch { return true }
    }

    private func instanceStopProof(_ run: Reference, in instance: URL, current: MacHostBoot) -> Bool {
        let proof = try? read(StopProof.self, at: instance.appendingPathComponent(StopProof.fileName(for: run.generation)))
        let process = try? read(MacStopHelperIdentity.self, at: instance.appendingPathComponent("helper-process.json"))
        let stopped = proof.flatMap { UUID(uuidString: $0.generation) } == run.generation
            && process?.generation == run.generation && process?.pid == proof?.helper_pid
        let recovered = try? read(Reference.self, at: instance.appendingPathComponent(macRecoveryProofName(run.generation)))
        let operatorStop = try? read(MacOperatorStop.self, at: instance.appendingPathComponent("macos-operator-stop.json"))
        guard stopped || recovered == run || (operatorStop?.run == run && operatorStop?.session.host == current.host
                    && operatorStop?.session.boot.isZero == false
                    && operatorStop.map { MacOperatorStop.validReason($0.reason) } == true)
        else { return false }
        // Finish a publication interrupted after rename but before directory sync.
        let fd = open(instance.path, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
        guard fd >= 0 else { return false }
        defer { close(fd) }
        return fsync(fd) == 0
    }

    private func rebootProvesStop(_ slot: MacSlotReservation, current: MacHostBoot) throws -> Bool {
        guard slot.session.host == current.host, slot.session.boot != current.boot,
              let owner = try owner(in: URL(fileURLWithPath: slot.directory)),
              owner.run == slot.run, owner.session == slot.session
        else { return false }
        return true
    }

    func verifyReboot(_ run: Reference, in instance: URL) throws {
        try locked { current in
            let journal = try provenAnchor(current, watermark: MacSlotWatermark(watermark))
            guard let slot = journal.reservations.first(where: { $0.run == run && $0.directory == instance.path }),
                  try rebootProvesStop(slot, current: current)
            else { throw PolicyError.unproven }
        }
    }

    private func containsStopProof(_ slot: MacSlotReservation, current: MacHostBoot) -> Bool {
        let instance = URL(fileURLWithPath: slot.directory)
        if instanceStopProof(slot.run, in: instance, current: current) { return true }
        do {
            guard try rebootProvesStop(slot, current: current) else { return false }
            // Preserve a generation-bound stop proof before retiring the
            // slot whose authenticated boot record established containment.
            try persistMacRecoveryStopProof(slot.run, in: instance)
            return true
        } catch { return false }
    }

    func reserve(_ run: Reference, in instance: URL) throws {
        try transact { journal, current in
            journal.reservations.removeAll { containsStopProof($0, current: current) }
            guard !journal.reservations.contains(where: { $0.run.instance == run.instance }) else {
                throw PolicyError.transition
            }
            guard journal.reservations.count < 2 else { throw ConfigurationError.guestLimit }
            guard let owner = try owner(in: instance), owner.run == run, owner.session == current
            else { throw ConfigurationError.slotJournalUnavailable }
            let root = try physicalPath(instance.deletingLastPathComponent()).path
            if !journal.roots.contains(root) { journal.roots.append(root) }
            journal.reservations.append(MacSlotReservation(run: run, session: current, directory: instance.path, started: false))
        }
    }

    func markStarted(_ run: Reference, in instance: URL) throws {
        try transact { journal, current in
            guard let index = journal.reservations.firstIndex(where: { $0.run == run && $0.directory == instance.path }),
                  journal.reservations[index].session == current,
                  let owner = try owner(in: instance), owner.run == run, owner.session == current,
                  !containsStopProof(journal.reservations[index], current: current)
            else { throw ConfigurationError.slotJournalUnavailable }
            journal.reservations[index].started = true
        }
    }

    func recoverUnstarted(_ run: Reference, in instance: URL) throws {
        let lease = try MacSlotLease(in: instance, create: false)
        try withExtendedLifetime(lease) {
            try transact(cleanup: true) { journal, current in
                guard let slot = journal.reservations.first(where: { $0.run == run && $0.directory == instance.path }),
                      slot.session == current, !slot.started
                else { throw PolicyError.unproven }
                try persistMacRecoveryStopProof(run, in: instance)
                journal.reservations.removeAll { $0.run == run }
            }
        }
    }

    func reconcile(_ run: Reference) throws {
        try transact(cleanup: true) { journal, current in
            guard let slot = journal.reservations.first(where: { $0.run == run }) else { return }
            guard containsStopProof(slot, current: current) else { throw PolicyError.unproven }
            journal.reservations.removeAll { $0.run == run }
        }
    }

    func attestStopped(_ run: Reference, in instance: URL, reason: String) throws {
        guard MacOperatorStop.validReason(reason) else { throw PolicyError.unproven }
        // The operator may attest a legacy generation whose helper never created a lease.
        let lease = try MacSlotLease(in: instance, create: true)
        try withExtendedLifetime(lease) {
            try locked(create: true) { current in
                let anchored = try anchor(current)?.reservations.contains {
                    $0.run == run && $0.directory == instance.path
                } == true
                guard try anchored || owner(in: instance)?.run == run else { throw PolicyError.unproven }
                try persistVMReceipt(MacOperatorStop(run: run, session: current, reason: reason),
                                     named: "macos-operator-stop.json", in: instance)
            }
            if FileManager.default.fileExists(atPath: anchorPath.path) {
                try? reconcile(run)
            }
        }
    }

    /// Independent of the on-disk inventory. Include native virtualization
    /// services because a writer can survive the helper which created it.
    private static func localWriters() throws -> [String] {
        let uid = geteuid()
        let count = proc_listpids(UInt32(PROC_UID_ONLY), uid, nil, 0)
        guard count > 0 else { throw ConfigurationError.slotJournalUnavailable }
        var pids = [pid_t](repeating: 0, count: Int(count) / MemoryLayout<pid_t>.size + 64)
        let size = Int32(pids.count * MemoryLayout<pid_t>.size)
        let bytes = pids.withUnsafeMutableBytes { proc_listpids(UInt32(PROC_UID_ONLY), uid, $0.baseAddress, size) }
        guard bytes > 0, bytes < size else { throw ConfigurationError.slotJournalUnavailable }
        let selfName = URL(fileURLWithPath: CommandLine.arguments[0]).lastPathComponent
        return try pids.prefix(Int(bytes) / MemoryLayout<pid_t>.size).compactMap { pid in
            guard pid > 0, pid != getpid() else { return nil }
            var path = [CChar](repeating: 0, count: Int(MAXPATHLEN) * 4)
            let result = proc_pidpath(pid, &path, UInt32(path.count))
            if result <= 0 {
                if kill(pid, 0) != 0 && errno == ESRCH { return nil }
                throw MacSlotProvisioningBlocked(evidence: ["unidentified account process (PID \(pid))"])
            }
            let name = URL(fileURLWithPath: String(decoding: path.prefix { $0 != 0 }.map { UInt8(bitPattern: $0) }, as: UTF8.self))
                .lastPathComponent
            guard name == selfName || name.hasPrefix("CanaveralVMHelper") || name.hasPrefix("CanaveralVMRunner")
                    || name.hasPrefix("com.apple.Virtualization") || name == "VirtualMachine"
            else { return nil }
            return "\(name) (PID \(pid))"
        }
    }
}

/// A helper holds this until terminal proof. Taking an existing lease is
/// necessary but never sufficient to prove an orphaned generation unstarted.
final class MacSlotLease {
    private let descriptor: Int32

    init(in directory: URL, create: Bool) throws {
        let fd = open(directory.appendingPathComponent("macos-slot.lock").path,
                      O_RDWR | O_NOFOLLOW | O_CLOEXEC | (create ? O_CREAT : 0), 0o600)
        guard fd >= 0 else { throw PolicyError.unproven }
        var info = stat()
        guard fstat(fd, &info) == 0, info.st_uid == geteuid(),
              info.st_mode & S_IFMT == S_IFREG, info.st_mode & 0o077 == 0,
              flock(fd, LOCK_EX | LOCK_NB) == 0 else {
            close(fd)
            throw PolicyError.unproven
        }
        descriptor = fd
    }

    deinit { close(descriptor) }
}


func macRecoveryProofName(_ generation: UUID) -> String {
    "macos-recovered-stop-\(generation.uuidString.lowercased()).json"
}

func persistMacRecoveryStopProof(_ run: Reference, in directory: URL) throws {
    try persistVMReceipt(run, named: macRecoveryProofName(run.generation), in: directory)
}

private struct MacStopHelperIdentity: Decodable {
    let generation: UUID
    let pid: Int32

    private struct Process: Decodable { let pid: Int32 }

    init(from decoder: Decoder) throws {
        var tuple = try decoder.unkeyedContainer()
        generation = try tuple.decode(UUID.self)
        pid = try tuple.decode(Process.self).pid
    }
}
