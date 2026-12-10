import CanaveralVMHelperCore
import CanaveralVMHelperPower
import CryptoKit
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

    /// Read the rendezvous for the generation this helper was launched for.
    /// The generation comes from the helper's own arguments, which no later
    /// launch can change, so a helper that wakes after another launch
    /// replaced `attach.json` refuses that rendezvous instead of adopting it.
    static func read(path: String, launchedFor generation: UUID) throws -> Self {
        let record = try read(path: path)
        guard record.generation == generation else { throw POSIXError(.ESTALE) }
        return record
    }
}

/// The helper's stop proof. It names the helper's own launch generation and
/// process, so the driver accepts it only from that generation's helper.
struct StopProof: Codable, Equatable {
    let generation: String
    let helper_pid: Int32

    /// Each generation's proof has its own file name, so a helper of one
    /// generation can never replace another generation's proof.
    static func fileName(for generation: UUID) -> String {
        "framework-stopped-\(generation.uuidString.lowercased()).json"
    }
}

/// Compare a supervisor token with the verifier configured for the run. The
/// digest comparison is constant time. Returns the refusal code, if any.
func ownerRefusal(_ verifier: [UInt8]?, token: [UUID]?) -> String? {
    guard let verifier else { return token == nil ? nil : "supervisor_token_mismatch" }
    guard let token else { return "supervisor_token_required" }
    guard verifier.count == 32, token.count == 2 else { return "supervisor_token_mismatch" }
    var digest = SHA256()
    for part in token {
        var bytes = part.uuid
        withUnsafeBytes(of: &bytes) { digest.update(bufferPointer: $0) }
    }
    return canaveral_verifier_matches(verifier, Array(digest.finalize())) ? nil : "supervisor_token_mismatch"
}

/// See "Control ownership" in the Apple driver README.
enum ControlState: Equatable {
    case launch
    case detached
    case unconfirmed(UUID, until: UInt64)
    case attached(UUID)
    case stopping
    case stopped

    var session: UUID? {
        switch self {
        case .unconfirmed(let session, _), .attached(let session): session
        default: nil
        }
    }

    func admitsAttach(sameParent: Bool) -> Bool {
        switch self {
        case .detached: true
        case .launch, .unconfirmed, .attached: sameParent
        case .stopping, .stopped: false
        }
    }
}

@MainActor final class Service {
    enum Transport { case standardIO, fifo }

    private var negotiated: UInt16?
    /// Set by a protected run's configuration. Attach and every mutation must
    /// then carry the matching supervisor token.
    private(set) var supervisorVerifier: [UInt8]?
    private var reference: Reference?
    var supervisor: Supervisor?
    private(set) var control: ControlState = .launch
    var session: UUID? { control.session }
    let directory: URL
    private let now: @Sendable () -> UInt64
    private let exitAfterSelfStop: @MainActor () -> Void
    private static let confirmationWindow: UInt64 = 5_000_000_000
    private static let idleWindow: UInt64 = 30_000_000_000
    private var idleUntil: UInt64?
    private var ticketPublished = true
    private var retryTicketAt: UInt64 = 0
    private var retryFIFOAt: UInt64?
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
    var terminal: Bool { control == .stopped }
    /// The generation this helper was launched for. Its stop proof names it.
    var launchGeneration: UUID { rendezvous.generation }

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
        let source = FenceWatch.observeParent(pid) { [weak self] in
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
            guard transport == .fifo, !operationInProgress, ticketPublished, fence.permitsResume,
                  control.admitsAttach(sameParent: body?.parent_pid == watchedPID),
                  let run = body?.run, run == reference, run.generation == rendezvous.generation,
                  body?.ticket == rendezvous.ticket, let pid = body?.parent_pid
            else { return try failureReply("instance_not_owned") }
            // An accepted attach revokes the current controller, so a protected
            // run admits only its supervisor. A refusal changes nothing.
            if let error = ownerRefusal(supervisorVerifier, token: request.owner) {
                return try failureReply(error)
            }
            guard control == .detached ? watchParent(pid) : kill(pid, 0) == 0 else {
                return try failureReply("instance_not_owned")
            }
            guard rotateTicket() else {
                revokeControl()
                return try failureReply("instance_not_owned")
            }
            guard fence.permitsResume else {
                await tick()
                return try failureReply("instance_not_owned")
            }
            let issued = UUID()
            control = .unconfirmed(issued, until: now() + Self.confirmationWindow)
            idleUntil = nil
            negotiated = nil
            return try Reply.frame(id: request.id, .attached(.init(session: issued.uuidString.lowercased())))
        }
        switch transport {
        case .fifo:
            guard let session, request.session == session else { return try failureReply("instance_not_owned") }
        case .standardIO:
            guard control == .launch else { return try failureReply("instance_not_owned") }
        }
        if request.message.kind == .hello {
            // Version 2 carries supervisor ownership; a protected run speaks only it.
            let supported: [UInt16] = supervisorVerifier == nil ? [2, 1] : [2]
            guard let version = supported.first(where: { body?.versions?.contains($0) == true })
            else { return try Reply.frame(id: request.id, .unknown) }
            if case .unconfirmed(let session, _) = control { control = .attached(session) }
            negotiated = version
            renewIdleWindow()
            return try Reply.frame(id: request.id, .hello(.init(version: version)))
        }
        guard let negotiated, body != nil, let run = body?.run else {
            return try Reply.frame(id: request.id, .unknown)
        }
        if let reference, reference != run { return try failureReply("stale_run") }
        guard !operationInProgress else { return try failureReply("instance_stop_is_in_progress") }
        operationInProgress = true
        defer {
            operationInProgress = false
            renewIdleWindow()
        }
        if request.message.kind == .configure {
            guard run.generation == rendezvous.generation else { return try failureReply("stale_run") }
            guard transport == .standardIO, supervisor == nil, let spec = body?.spec, let supervised = body?.supervised else {
                return try failureReply("instance_ownership_or_spec_differs")
            }
            let verifier = body?.supervisor_verifier
            if verifier != nil && (negotiated != 2 || !supervised) {
                return try failureReply("protected_helper_protocol_unsupported")
            }
            if let error = ownerRefusal(verifier, token: request.owner) {
                return try failureReply(error)
            }
            guard spec.isKnown else { return try Reply.frame(id: request.id, .unknown) }
            do {
                let directory = directory
                let stage = stageDisk
                let disk = try await Task.detached { try stage(spec.disk, directory) }.value
                guard control == .launch, fence.permitsResume else {
                    return try failureReply("instance_stop_is_in_progress")
                }
                let guest = try makeGuest(spec, directory, disk)
                self.reference = run
                self.supervisorVerifier = verifier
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
        if request.message.kind != .observe,
           let error = ownerRefusal(supervisorVerifier, token: request.owner) {
            return try failureReply(error)
        }
        // A protected run executes only through arm, then resume.
        if request.message.kind == .start && supervisorVerifier != nil {
            return try failureReply("deadline_required")
        }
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
                try await supervisor.start()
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
        let path = directory.appendingPathComponent(StopProof.fileName(for: rendezvous.generation))
        let stage = directory.appendingPathComponent(".stopped-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: stage) }
        let proof = StopProof(generation: rendezvous.generation.uuidString.lowercased(), helper_pid: getpid())
        if let bytes = try? JSONEncoder().encode(proof) {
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

    private func rotateTicket() -> Bool {
        rendezvous.ticket = UUID()
        ticketPublished = false
        return publishTicket()
    }

    private func publishTicket() -> Bool {
        do {
            try writeTicket()
            ticketPublished = true
        } catch {
            retryTicketAt = now() + 1_000_000_000
        }
        return ticketPublished
    }

    private func writeTicket() throws {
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
        guard fence.confirmStop() else { return false }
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
        guard control == .launch else { return }
        await detach()
    }

    func rejectBrokenAttachment() async {
        guard session != nil else { return }
        await detach()
    }

    private func detach() async {
        switch control {
        case .launch, .unconfirmed, .attached: break
        case .detached, .stopping, .stopped: return
        }
        revokeControl()
        if supervisor == nil {
            await terminate()
        } else {
            _ = rotateTicket()
        }
    }

    private func renewIdleWindow() {
        guard supervisor != nil else { return }
        switch control {
        case .launch, .attached: idleUntil = now() + Self.idleWindow
        default: break
        }
    }

    private func revokeControl() {
        idleUntil = nil
        control = .detached
        negotiated = nil
        watch?.cancel()
        watch = nil
        watchedPID = nil
        parentToken = nil
    }

    private func startFIFO() {
        let identities = rendezvous.fifos
        let directory = directory
        guard identities.count == 2 else { return }
        retryFIFOAt = nil
        fifoTask = Task.detached {
            await self.openFIFO(identities: identities, directory: directory)
            await self.fifoEnded()
        }
    }

    private nonisolated func openFIFO(identities: [Rendezvous.FIFOIdentity], directory: URL) async {
        guard Rendezvous.privateDirectory(directory.path) else { return }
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

    private func fifoEnded() {
        retryFIFOAt = now() + 1_000_000_000
    }

    func tick() async {
        if control == .stopped { return }
        if retryFIFOAt.map({ now() >= $0 }) == true, control != .stopping { startFIFO() }
        if supervisor?.needsFence == true || control == .stopping {
            await terminate()
        } else if case .unconfirmed(_, let until) = control, now() >= until {
            await detach()
        } else if !operationInProgress, idleUntil.map({ now() >= $0 }) == true {
            await detach()
        } else if control == .detached, !ticketPublished, now() >= retryTicketAt {
            _ = publishTicket()
        }
    }
}

@main struct Helper {
    /// The only way `main` obtains its service. Arguments: the launching
    /// parent's PID and the launch generation. The service is built only from
    /// a rendezvous for that generation in the private instance directory;
    /// anything else returns nil and the helper exits without proof.
    @MainActor static func launch(arguments: [String], directory: URL,
                                  exitAfterSelfStop: @escaping @MainActor () -> Void = {})
        -> (parent: Int32, service: Service)? {
        guard arguments.count == 3, let parent = Int32(arguments[1]), parent > 1,
              let generation = UUID(uuidString: arguments[2]),
              Rendezvous.privateDirectory(directory.path),
              let rendezvous = try? Rendezvous.read(
                  path: directory.appendingPathComponent("attach.json").path, launchedFor: generation)
        else { return nil }
        return (parent, Service(rendezvous: rendezvous, directory: directory, exitAfterSelfStop: exitAfterSelfStop))
    }

    @MainActor static func main() async {
        let directory = URL(fileURLWithPath: FileManager.default.currentDirectoryPath, isDirectory: true)
        guard let (parent, service) = launch(arguments: CommandLine.arguments, directory: directory,
                                             exitAfterSelfStop: { exit(0) })
        else { exit(2) }
        umask(0o077)
        signal(SIGPIPE, SIG_IGN)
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
