import CanaveralVMHelperCore
import Darwin
import Foundation

struct Rendezvous: Codable, Sendable {
    struct FIFOIdentity: Codable, Sendable {
        let device: UInt64
        let inode: UInt64

        func matches(_ descriptor: Int32, path: String) -> Bool {
            var opened = stat()
            var named = stat()
            return fstat(descriptor, &opened) == 0 && lstat(path, &named) == 0
                && opened.st_mode & S_IFMT == S_IFIFO
                && opened.st_uid == geteuid() && opened.st_mode & 0o077 == 0
                && UInt64(bitPattern: Int64(opened.st_dev)) == device && opened.st_ino == inode
                && named.st_dev == opened.st_dev && named.st_ino == opened.st_ino
        }
    }

    /// The instance directory holding the FIFOs and `attach.json` must be a
    /// real directory owned by this user with no group or other permissions.
    static func privateDirectory(_ path: String) -> Bool {
        var info = stat()
        return lstat(path, &info) == 0 && info.st_mode & S_IFMT == S_IFDIR
            && info.st_uid == geteuid() && info.st_mode & 0o077 == 0
    }

    let generation: UUID
    var ticket: UUID
    let boot: UUID
    let grace_nanos: UInt64
    let fifos: [FIFOIdentity]

    static func read(path: String) throws -> Self {
        let fd = open(path, O_RDONLY | O_NONBLOCK | O_NOFOLLOW | O_CLOEXEC)
        guard fd >= 0 else { throw POSIXError(.EACCES) }
        let file = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        var info = stat()
        guard fstat(fd, &info) == 0, info.st_mode & S_IFMT == S_IFREG,
              info.st_uid == geteuid(), info.st_mode & 0o077 == 0
        else { throw POSIXError(.EACCES) }
        return try JSONDecoder().decode(Self.self, from: file.readToEnd() ?? Data())
    }
}

/// See "Control ownership" in the Apple driver README.
enum ControlState: Equatable {
    case unattached(until: UInt64?)
    case unconfirmed(UUID, until: UInt64)
    case attached(UUID, until: UInt64)
    case grace(until: UInt64?)
    case stopping
    case stopped

    var session: UUID? {
        switch self {
        case .unconfirmed(let session, _), .attached(let session, _): session
        default: nil
        }
    }

    var deadline: UInt64? {
        switch self {
        case .unattached(let until): until
        case .unconfirmed(_, let until), .attached(_, let until): until
        default: nil
        }
    }

    func admitsAttach(now: UInt64, sameParent: Bool) -> Bool {
        switch self {
        case .unattached(let until): sameParent && (until.map { now < $0 } ?? true)
        case .unconfirmed(_, let until), .attached(_, let until): sameParent && now < until
        case .grace(let until): until.map { now < $0 } ?? false
        case .stopping, .stopped: false
        }
    }
}

@MainActor final class Service {
    enum Transport { case standardIO, fifo }

    private var negotiated = false
    private var reference: Reference?
    var supervisor: Supervisor?
    private(set) var control: ControlState = .unattached(until: nil)
    var session: UUID? { control.session }
    let directory: URL
    private let now: @Sendable () -> UInt64
    private let exitAfterSelfStop: @MainActor () -> Void
    private static let confirmationWindow: UInt64 = 5_000_000_000
    private static let controlWindow: UInt64 = 30_000_000_000
    private var operationInProgress = false
    private var stopInProgress = false
    /// Staging and guest creation happen only for `configure`. Tests replace
    /// these to prove that no other request creates a guest.
    var stageDisk: @Sendable (Spec.Disk, URL) throws -> FileHandle = { try diskHandle($0, directory: $1) }
    var makeGuest: @MainActor (Spec, URL, FileHandle) throws -> any Guest = {
        try VirtualGuest(spec: $0, directory: $1, preparedDisk: $2)
    }
    private(set) var fifoTask: Task<Void, Never>?
    private var watchedPID: Int32?
    private var parentToken: UUID?
    private var watch: DispatchSourceProcess?
    private var rendezvous: Rendezvous
    lazy var fence = FenceWatch(now: now, notice: { [weak self] in
        Task { @MainActor in await self?.tick() }
    })
    /// Set while detached: the end of the grace period for a new attach.
    var detachUntil: UInt64? {
        if case .grace(let until) = control { return until }
        return nil
    }
    var terminal: Bool { control == .stopped }

    init(rendezvous: Rendezvous,
         directory: URL = URL(fileURLWithPath: FileManager.default.currentDirectoryPath, isDirectory: true),
         now: @escaping @Sendable () -> UInt64 = continuousNanoseconds,
         exitAfterSelfStop: @escaping @MainActor () -> Void = {}) {
        self.rendezvous = rendezvous
        self.directory = directory
        self.now = now
        self.exitAfterSelfStop = exitAfterSelfStop
    }

    func watchParent(_ pid: Int32) -> Bool {
        let token = UUID()
        let source = fence.observeParent(pid, token: token) { [weak self] in
            Task { @MainActor [weak self] in
                if self?.parentToken == token { await self?.parentDied(pid) }
            }
        }
        guard let source else { return false }
        watch?.cancel()
        watch = source
        watchedPID = pid
        parentToken = token
        return true
    }

    func handle(_ message: Data, over transport: Transport = .standardIO) async throws -> Data {
        let request = try JSONDecoder().decode(Request.self, from: message)
        let body = request.message.body
        func failureReply(_ code: String, kind: String = "Refused") throws -> Data {
            try Reply.frame(id: request.id, .error([kind: code]))
        }
        await tick()
        if request.message.kind == .attach {
            let time = now()
            guard transport == .fifo, !operationInProgress,
                  control.admitsAttach(now: time, sameParent: body?.parent_pid == watchedPID),
                  let run = body?.run, run == reference, run.generation == rendezvous.generation,
                  body?.ticket == rendezvous.ticket, let pid = body?.parent_pid
            else { return try failureReply("instance_not_owned") }
            let graceEnd = detachUntil
            if graceEnd != nil && !watchParent(pid) { return try failureReply("instance_not_owned") }
            let until = time + Self.confirmationWindow
            guard fence.renewControl(until: until, recoveringUntil: graceEnd) else {
                return try failureReply("instance_not_owned")
            }
            do {
                try rotateTicket()
            } catch {
                await terminate()
                throw error
            }
            let issued = UUID()
            control = .unconfirmed(issued, until: until)
            negotiated = false
            return try Reply.frame(id: request.id, .attached(.init(session: issued.uuidString.lowercased())))
        }
        switch transport {
        case .fifo:
            guard let session, request.session == session else { return try failureReply("instance_not_owned") }
        case .standardIO:
            guard case .unattached = control else { return try failureReply("instance_not_owned") }
        }
        if request.message.kind == .hello {
            guard body?.versions?.contains(1) == true else { return try Reply.frame(id: request.id, .unknown) }
            guard renewControl() else { return try failureReply("instance_not_owned") }
            negotiated = true
            supervisor?.reattach()
            return try Reply.frame(id: request.id, .hello(.init(version: 1)))
        }
        guard negotiated, body != nil, let run = body?.run else {
            return try Reply.frame(id: request.id, .unknown)
        }
        if let reference, reference != run { return try failureReply("stale_run") }
        guard !operationInProgress else { return try failureReply("instance_stop_is_in_progress") }
        guard renewControl() else { return try failureReply("instance_not_owned") }
        operationInProgress = true
        defer { operationInProgress = false }
        if request.message.kind == .configure {
            guard run.generation == rendezvous.generation else { return try failureReply("stale_run") }
            guard transport == .standardIO, supervisor == nil, let spec = body?.spec, let supervised = body?.supervised else {
                return try failureReply("instance_ownership_or_spec_differs")
            }
            guard spec.isKnown else { return try Reply.frame(id: request.id, .unknown) }
            do {
                let directory = directory
                let stage = stageDisk
                let disk = try await Task.detached { try stage(spec.disk, directory) }.value
                guard case .unattached = control, fence.permitsResume else {
                    return try failureReply("instance_stop_is_in_progress")
                }
                let until = now() + Self.controlWindow
                guard fence.renewControl(until: until) else {
                    return try failureReply("instance_stop_is_in_progress")
                }
                control = .unattached(until: until)
                let guest = try makeGuest(spec, directory, disk)
                self.reference = run
                self.supervisor = Supervisor(guest: guest, supervised: supervised, now: now)
                startFIFO()
            } catch let failure as ConfigurationError {
                writeStoppedProof()
                control = .stopped
                return try failureReply(failure.rawValue, kind: "Failed")
            } catch {
                writeStoppedProof()
                control = .stopped
                return try failureReply("cannot_stage_instance_disk_or_boot_files", kind: "Failed")
            }
            return try Reply.frame(id: request.id, .ack)
        }
        guard let supervisor, reference == run else { return try failureReply("stale_run") }
        let generation = run.generation.uuidString.lowercased()
        do {
            switch request.message.kind {
            case .observe:
                let current = supervisor.state
                let state = current == .configured ? "paused" : current == .stopping ? "unknown" : current.rawValue
                return try Reply.frame(id: request.id, .observed(.init(state: state, generation: generation)))
            case .arm:
                guard let instant = body?.instant?.total, let epoch = body?.epoch else {
                    return try failureReply("deadline_is_out_of_range")
                }
                try fence.arm(instant: instant, epoch: epoch) {
                    try supervisor.arm(instant: instant, epoch: epoch)
                }
            case .start:
                guard fence.permitsResume else { throw PolicyError.expired }
                if supervisor.state == .configured { try await supervisor.resume() }
            case .resume:
                guard fence.permitsResume else { throw PolicyError.expired }
                try await supervisor.resume()
            case .pause:
                try await supervisor.pause()
            case .stop:
                control = .stopping
                fence.stopPending()
                guard await finishStop() else {
                    return try failureReply("cannot_verify_workload_stop", kind: "OutcomeUnknown")
                }
                return try Reply.frame(id: request.id, .stopped(.init(generation: generation, outcome: "stopped")))
            case .hello, .attach, .configure, .unknown:
                return try Reply.frame(id: request.id, .unknown)
            }
        } catch let failure as PolicyError {
            return try failureReply(failure.rawValue, kind: failure == .unproven ? "OutcomeUnknown" : "Refused")
        } catch {
            return try failureReply("hypervisor_did_not_change_state", kind: "OutcomeUnknown")
        }
        return try Reply.frame(id: request.id, .ack)
    }

    func writeStoppedProof() {
        let path = directory.appendingPathComponent("framework-stopped.json")
        let stage = directory.appendingPathComponent(".stopped-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: stage) }
        if let bytes = try? JSONEncoder().encode(rendezvous.generation.uuidString.lowercased()) {
            do {
                try bytes.write(to: stage, options: .withoutOverwriting)
                let descriptor = try FileHandle(forWritingTo: stage)
                try descriptor.synchronize()
                try descriptor.close()
                guard rename(stage.path, path.path) == 0 else { return }
                let folder = open(directory.path, O_RDONLY | O_CLOEXEC)
                if folder >= 0 {
                    _ = fsync(folder)
                    close(folder)
                }
            } catch {}
        }
    }

    private func renewControl() -> Bool {
        // Before configure there is no guest to keep alive.
        guard supervisor != nil else { return true }
        let until = now() + Self.controlWindow
        guard fence.renewControl(until: until) else { return false }
        if let session { control = .attached(session, until: until) }
        else { control = .unattached(until: until) }
        return true
    }

    private func rotateTicket() throws {
        rendezvous.ticket = UUID()
        guard Rendezvous.privateDirectory(directory.path) else { throw POSIXError(.EACCES) }
        let path = directory.appendingPathComponent("attach.json").path
        let temporary = directory.appendingPathComponent(".attach-\(UUID().uuidString)").path
        let fd = open(temporary, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0o600)
        guard fd >= 0 else { throw POSIXError(.EIO) }
        let file = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        defer { unlink(temporary) }
        try file.write(contentsOf: JSONEncoder().encode(rendezvous))
        try file.synchronize()
        try file.close()
        guard rename(temporary, path) == 0 else { throw POSIXError(.EIO) }
    }

    private func finishStop() async -> Bool {
        guard !stopInProgress else { return false }
        stopInProgress = true
        defer { stopInProgress = false }
        guard await supervisor?.forceStop() ?? true else { return false }
        writeStoppedProof()
        control = .stopped
        return true
    }

    func terminate() async {
        guard !terminal else { return }
        control = .stopping
        fence.stopPending()
        if await finishStop() { exitAfterSelfStop() }
    }

    func prepareForSleep() async -> Bool {
        await supervisor?.sleep() ?? true
    }

    func parentDied(_ pid: Int32) async {
        guard watchedPID == pid else { return }
        await detach()
    }

    func stdioEnded() async {
        guard case .unattached = control else { return }
        await detach()
    }

    func rejectBrokenAttachment() async {
        guard session != nil else { return }
        await detach()
    }

    private func detach() async {
        switch control {
        case .unattached, .unconfirmed, .attached: break
        case .grace, .stopping, .stopped: return
        }
        fence.controlLost()
        control = .grace(until: nil)
        negotiated = false
        do {
            try rotateTicket()
        } catch {
            await terminate()
            return
        }
        guard rendezvous.grace_nanos > 0, let supervisor,
              await supervisor.detach() else {
            await terminate()
            return
        }
        // A deadline or another terminal event can fence the guest while
        // the framework pause is in flight.
        guard control == .grace(until: nil) else { return }
        let until = now() + rendezvous.grace_nanos
        control = .grace(until: until)
        fence.parentPaused(until: until)
    }

    private func startFIFO() {
        let identities = rendezvous.fifos
        let directory = directory
        fifoTask = Task.detached {
            guard identities.count == 2, Rendezvous.privateDirectory(directory.path) else { return }
            let flags = O_RDWR | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK
            let input = open(directory.appendingPathComponent("attach.in").path, flags)
            guard input >= 0 else { return }
            defer { close(input) }
            let output = open(directory.appendingPathComponent("attach.out").path, flags)
            guard output >= 0 else { return }
            defer { close(output) }
            let wire = FIFOWire(input: input, output: output, identities: identities, directory: directory)
            await serveFIFO(self, wire: wire)
        }
    }

    func tick() async {
        let time = now()
        if supervisor?.needsFence == true || control == .stopping
            || detachUntil.map({ time >= $0 }) == true {
            await terminate()
        } else if control.deadline.map({ time >= $0 }) == true {
            await detach()
        }
    }
}

@main struct Helper {
    @MainActor static func main() async {
        guard CommandLine.arguments.count == 2, let parent = Int32(CommandLine.arguments[1]), parent > 1,
              Rendezvous.privateDirectory(FileManager.default.currentDirectoryPath),
              let rendezvous = try? Rendezvous.read(path: "attach.json")
        else { exit(2) }
        umask(0o077)
        signal(SIGPIPE, SIG_IGN)
        let service = Service(rendezvous: rendezvous, exitAfterSelfStop: { exit(0) })
        guard service.watchParent(parent), getppid() == parent else { exit(2) }
        let power = PowerObserver(service: service)
        guard power.install() else { exit(2) }
        Task.detached {
            await serve(service, input: .standardInput, output: .standardOutput)
            await service.stdioEnded()
        }
        while true {
            try? await Task.sleep(for: .milliseconds(10))
            await service.tick()
            withExtendedLifetime(power) {}
        }
    }
}
