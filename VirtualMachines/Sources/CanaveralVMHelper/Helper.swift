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

    let generation: UUID
    var ticket: UUID
    let boot: UUID
    let grace_nanos: UInt64
    let fifos: [FIFOIdentity]

    mutating func rotateTicket(_ presented: UUID?) -> Bool {
        guard presented == ticket else { return false }
        ticket = UUID()
        return true
    }
}

/// Who may take control through the attach FIFOs.
enum AttachAdmission: Equatable {
    /// The parent was lost and a new one may attach within the grace period.
    case afterParentLoss
    /// The live parent already attached over the FIFOs attaches again after
    /// its side invalidated the channel (a timeout, a lost acknowledgement or
    /// a reply it could not match). The parent watch stays in place.
    case sameParent

    /// The caller still checks the run, generation and current ticket.
    static func decide(parentLost: Bool, detachUntil: UInt64?, now: UInt64, attachedOverFIFO: Bool,
                       watchedPID: Int32?, presentedPID: Int32?) -> AttachAdmission? {
        if parentLost {
            guard let end = detachUntil, now < end else { return nil }
            return .afterParentLoss
        }
        guard attachedOverFIFO, let watchedPID, presentedPID == watchedPID else { return nil }
        return .sameParent
    }
}

@MainActor final class Service {
    private var negotiated = false
    private var reference: Reference?
    var supervisor: Supervisor?
    private var parentLost = false
    private var watchedPID: Int32?
    private var parentToken: UUID?
    private var watch: DispatchSourceProcess?
    private var rendezvous: Rendezvous
    lazy var fence = FenceWatch(notice: { [weak self] in
        Task { @MainActor in await self?.tick() }
    })
    private var detachUntil: UInt64?
    private var fifoStarted = false
    private(set) var terminal = false

    init(rendezvous: Rendezvous) { self.rendezvous = rendezvous }

    func watchParent(_ pid: Int32) -> Bool {
        let token = UUID()
        let source = fence.observeParent(pid, token: token) {
            Task { @MainActor in
                if self.parentToken == token { await self.parentDied(pid) }
            }
        }
        guard let source else { return false }
        watch?.cancel()
        watch = source
        watchedPID = pid
        parentToken = token
        return true
    }

    func handle(_ message: Data) async throws -> Data {
        let request = try JSONDecoder().decode(Request.self, from: message)
        let body = request.message.body
        func failureReply(_ code: String, kind: String = "Refused") throws -> Data {
            try Reply.frame(id: request.id, .error([kind: code]))
        }
        if request.message.kind == .attach {
            // fifoStarted is set only once a parent was lost, so while no parent
            // is lost the current parent attached through the FIFOs.
            guard let admission = AttachAdmission.decide(
                      parentLost: parentLost, detachUntil: detachUntil, now: continuousNanoseconds(),
                      attachedOverFIFO: fifoStarted, watchedPID: watchedPID, presentedPID: body?.parent_pid),
                  let run = body?.run, run == reference, run.generation == rendezvous.generation,
                  body?.ticket == rendezvous.ticket, let pid = body?.parent_pid,
                  admission == .sameParent || watchParent(pid),
                  rendezvous.rotateTicket(body?.ticket)
            else { return try failureReply("instance_not_owned") }
            // Publish the next ticket before acknowledging this attachment.
            do {
                try JSONEncoder().encode(rendezvous).write(to: URL(fileURLWithPath: "attach.json"), options: .atomic)
            } catch {
                await terminate()
                throw error
            }
            parentLost = false
            detachUntil = nil
            negotiated = false
            supervisor?.reattach()
            fence.parentAttached()
            return try Reply.frame(id: request.id, .ack)
        }
        if request.message.kind == .hello {
            guard body?.versions?.contains(1) == true else { return try Reply.frame(id: request.id, .unknown) }
            negotiated = true
            return try Reply.frame(id: request.id, .hello(.init(version: 1)))
        }
        guard negotiated, body != nil else { return try Reply.frame(id: request.id, .unknown) }
        guard !parentLost else { return try failureReply("instance_stop_is_in_progress") }
        guard let run = body?.run else { return try Reply.frame(id: request.id, .unknown) }
        if let reference, reference != run { return try failureReply("stale_run") }
        if request.message.kind == .configure {
            guard run.generation == rendezvous.generation else { return try failureReply("stale_run") }
            guard supervisor == nil, let spec = body?.spec, let supervised = body?.supervised else {
                return try failureReply("instance_ownership_or_spec_differs")
            }
            guard spec.isKnown else { return try Reply.frame(id: request.id, .unknown) }
            do {
                let directory = URL(fileURLWithPath: FileManager.default.currentDirectoryPath)
                let disk = try await Task.detached { try diskHandle(spec.disk, directory: directory) }.value
                guard !parentLost else { return try failureReply("instance_stop_is_in_progress") }
                let guest = try VirtualGuest(spec: spec, directory: directory, preparedDisk: disk)
                self.reference = run
                self.supervisor = Supervisor(guest: guest, supervised: supervised)
            } catch let failure as ConfigurationError {
                writeStoppedProof()
                terminal = true
                return try failureReply(failure.rawValue, kind: "Failed")
            } catch {
                writeStoppedProof()
                terminal = true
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
                fence.stopPending()
                guard await supervisor.forceStop() else {
                    return try failureReply("cannot_verify_workload_stop", kind: "OutcomeUnknown")
                }
                writeStoppedProof()
                terminal = true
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
        let path = URL(fileURLWithPath: "framework-stopped.json")
        let stage = URL(fileURLWithPath: ".stopped-\(UUID().uuidString)")
        defer { try? FileManager.default.removeItem(at: stage) }
        if let bytes = try? JSONEncoder().encode(rendezvous.generation.uuidString.lowercased()) {
            do {
                try bytes.write(to: stage, options: .withoutOverwriting)
                let descriptor = try FileHandle(forWritingTo: stage)
                try descriptor.synchronize()
                try descriptor.close()
                guard rename(stage.path, path.path) == 0 else { return }
                let directory = open(".", O_RDONLY | O_CLOEXEC)
                if directory >= 0 {
                    _ = fsync(directory)
                    close(directory)
                }
            } catch {}
        }
    }

    func terminate() async {
        fence.stopPending()
        if await supervisor?.parentDied() ?? true { writeStoppedProof() }
        exit(0)
    }

    func prepareForSleep() async -> Bool {
        await supervisor?.sleep() ?? true
    }

    func parentDied(_ pid: Int32) async {
        guard watchedPID == pid, !parentLost else { return }
        parentLost = true
        fence.parentLost(parentToken)
        guard rendezvous.grace_nanos > 0, let supervisor else {
            await terminate()
            return
        }
        guard await supervisor.detach() else { await terminate(); return }
        let until = continuousNanoseconds() + rendezvous.grace_nanos
        detachUntil = until
        fence.parentPaused(until: until)
        if !fifoStarted {
            fifoStarted = true
            let identities = rendezvous.fifos
            Task.detached {
                guard identities.count == 2 else { return }
                let flags = O_RDWR | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK
                let input = open("attach.in", flags)
                guard input >= 0 else { return }
                defer { close(input) }
                let output = open("attach.out", flags)
                guard output >= 0 else { return }
                defer { close(output) }
                let wire = FIFOWire(input: input, output: output, identities: identities)
                await serveFIFO(self, wire: wire)
            }
        }
    }

    func rejectBrokenAttachment() async {
        if let watchedPID { await parentDied(watchedPID) }
    }

    func tick() async {
        let now = continuousNanoseconds()
        if let end = detachUntil, now >= end { await terminate() }
        guard let supervisor, supervisor.needsFence, !terminal else { return }
        fence.stopPending()
        if await supervisor.tick() {
            writeStoppedProof()
            exit(0)
        }
    }
}

@main struct Helper {
    @MainActor static func main() async {
        guard CommandLine.arguments.count == 2, let parent = Int32(CommandLine.arguments[1]), parent > 1,
              let bytes = try? Data(contentsOf: URL(fileURLWithPath: "attach.json")),
              let rendezvous = try? JSONDecoder().decode(Rendezvous.self, from: bytes)
        else { exit(2) }
        umask(0o077)
        signal(SIGPIPE, SIG_IGN)
        let service = Service(rendezvous: rendezvous)
        guard service.watchParent(parent), getppid() == parent else { exit(2) }
        let power = PowerObserver(service: service)
        guard power.install() else { exit(2) }
        Task.detached {
            await serve(service, input: .standardInput, output: .standardOutput)
            await service.parentDied(parent)
        }
        while true {
            try? await Task.sleep(for: .milliseconds(10))
            await service.tick()
            withExtendedLifetime(power) {}
        }
    }
}
