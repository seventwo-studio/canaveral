import CanaveralVMHelperCore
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

private extension UUID {
    var isZero: Bool { uuidString == "00000000-0000-0000-0000-000000000000" }
}

private struct MacSlotReservation: Codable {
    let run: Reference
    let session: MacHostBoot
    let directory: String
    var started: Bool
}

private struct MacSlotJournal: Codable {
    let host: UUID
    var reservations: [MacSlotReservation]
}

struct MacOperatorStop: Codable {
    let run: Reference
    let session: MacHostBoot
    let reason: String
}

/// One durable journal for all Apple drivers using the host service account.
struct MacGuestSlots: Sendable {
    let directory: URL
    var identity: @Sendable () throws -> MacHostBoot = { try MacHostBoot.local() }
    private let name = "slots.json"

    static func host() -> Self {
        Self(directory: FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent(".canaveral-macos-slots", isDirectory: true))
    }

    private func transact(initialize: Bool = false,
                          _ change: (inout MacSlotJournal, MacHostBoot) throws -> Void) throws {
        if initialize && mkdir(directory.path, 0o700) != 0 && errno != EEXIST {
            throw ConfigurationError.slotJournalUnavailable
        }
        var info = stat()
        guard lstat(directory.path, &info) == 0, info.st_uid == geteuid(),
              info.st_mode & S_IFMT == S_IFDIR, info.st_mode & 0o077 == 0
        else { throw ConfigurationError.slotJournalUnavailable }
        let lock = open(directory.appendingPathComponent("lock").path,
                        O_RDWR | O_NOFOLLOW | O_CLOEXEC | (initialize ? O_CREAT : 0), 0o600)
        guard lock >= 0 else { throw ConfigurationError.slotJournalUnavailable }
        defer { close(lock) }
        guard fstat(lock, &info) == 0, info.st_uid == geteuid(),
              info.st_mode & S_IFMT == S_IFREG, info.st_mode & 0o077 == 0
        else { throw ConfigurationError.slotJournalUnavailable }
        let end = continuousNanoseconds() + 250_000_000
        while flock(lock, LOCK_EX | LOCK_NB) != 0 {
            guard errno == EWOULDBLOCK || errno == EINTR, continuousNanoseconds() < end
            else { throw ConfigurationError.slotJournalUnavailable }
            usleep(1_000)
        }
        let current = try identity()
        guard !current.host.isZero, !current.boot.isZero else { throw ConfigurationError.slotJournalUnavailable }
        let path = directory.appendingPathComponent(name)
        var journal: MacSlotJournal
        if initialize {
            guard lstat(path.path, &info) != 0, errno == ENOENT else { throw ConfigurationError.slotJournalUnavailable }
            journal = MacSlotJournal(host: current.host, reservations: [])
        } else {
            guard lstat(path.path, &info) == 0, info.st_uid == geteuid(),
                  info.st_mode & S_IFMT == S_IFREG, info.st_mode & 0o077 == 0,
                  let bytes = try? Data(contentsOf: path),
                  let decoded = try? JSONDecoder().decode(MacSlotJournal.self, from: bytes),
                  decoded.host == current.host, decoded.reservations.count <= 2,
                  decoded.reservations.allSatisfy({ $0.session.host == current.host && !$0.session.boot.isZero })
            else { throw ConfigurationError.slotJournalUnavailable }
            journal = decoded
        }
        try change(&journal, current)
        try persistVMReceipt(journal, named: name, in: directory)
    }

    /// Explicit operator action after accounting for every local writer.
    func initializeEmpty() throws {
        try transact(initialize: true) { _, _ in }
    }

    private func proofName(_ run: Reference) -> String {
        "stopped-\(run.generation.uuidString.lowercased()).json"
    }

    private func containsStopProof(_ reservation: MacSlotReservation) -> Bool {
        let instance = URL(fileURLWithPath: reservation.directory)
        if let local = try? Data(contentsOf: instance.appendingPathComponent("framework-stopped.json")),
           (try? JSONDecoder().decode(UUID.self, from: local)) == reservation.run.generation {
            // A second helper can see the renamed proof before its publisher's
            // directory sync returns. Make that rename durable before release.
            let fd = open(instance.path, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
            if fd >= 0 {
                defer { close(fd) }
                if fsync(fd) == 0 { return true }
            }
        }
        guard let data = try? Data(contentsOf: directory.appendingPathComponent(proofName(reservation.run))),
              let proved = try? JSONDecoder().decode(Reference.self, from: data)
        else { return false }
        return proved == reservation.run
    }

    func reserve(_ run: Reference, in instance: URL) throws {
        var retired: [Reference] = []
        try transact { journal, current in
            journal.reservations.removeAll { slot in
                guard slot.session.boot != current.boot || containsStopProof(slot) else { return false }
                retired.append(slot.run)
                return true
            }
            guard !journal.reservations.contains(where: { $0.run.instance == run.instance }) else {
                throw PolicyError.transition
            }
            guard journal.reservations.count < 2 else { throw ConfigurationError.guestLimit }
            journal.reservations.append(MacSlotReservation(run: run, session: current, directory: instance.path, started: false))
        }
        for item in retired { _ = unlink(directory.appendingPathComponent(proofName(item)).path) }
    }

    func markStarted(_ run: Reference, in instance: URL) throws {
        try transact { journal, current in
            guard let index = journal.reservations.firstIndex(where: { $0.run == run && $0.directory == instance.path }),
                  journal.reservations[index].session == current, !containsStopProof(journal.reservations[index])
            else { throw ConfigurationError.slotJournalUnavailable }
            journal.reservations[index].started = true
        }
    }

    /// Persist positive evidence before the journal transaction can free a slot.
    func publishStopped(_ run: Reference) throws {
        try persistVMReceipt(run, named: proofName(run), in: directory)
    }

    func recoverUnstarted(_ run: Reference, in instance: URL) throws {
        let lease = try MacSlotLease(in: instance, create: false)
        try withExtendedLifetime(lease) {
            try transact { journal, current in
                guard let slot = journal.reservations.first(where: { $0.run == run && $0.directory == instance.path }),
                      slot.session == current, !slot.started
                else { throw PolicyError.unproven }
                try persistFrameworkStopProof(run.generation, in: instance)
                try publishStopped(run)
                journal.reservations.removeAll { $0.run == run }
            }
        }
        _ = unlink(directory.appendingPathComponent(proofName(run)).path)
    }

    func reconcile(_ run: Reference) throws {
        try transact { journal, current in
            guard let slot = journal.reservations.first(where: { $0.run == run }) else { return }
            guard slot.session.boot != current.boot || containsStopProof(slot) else { throw PolicyError.unproven }
            journal.reservations.removeAll { $0.run == run }
        }
        _ = unlink(directory.appendingPathComponent(proofName(run)).path)
    }

    func attestStopped(_ run: Reference, in instance: URL, reason: String) throws {
        guard !reason.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty,
              reason.utf8.count <= 4096 else { throw PolicyError.unproven }
        let lease = try MacSlotLease(in: instance, create: false)
        try withExtendedLifetime(lease) {
            try transact { journal, current in
                guard journal.reservations.contains(where: { $0.run == run && $0.directory == instance.path })
                else { throw PolicyError.unproven }
                try persistVMReceipt(MacOperatorStop(run: run, session: current, reason: reason),
                                     named: "macos-operator-stop.json", in: instance)
                try publishStopped(run)
                journal.reservations.removeAll { $0.run == run }
            }
        }
        _ = unlink(directory.appendingPathComponent(proofName(run)).path)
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
