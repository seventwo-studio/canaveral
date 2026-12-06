import CanaveralVMHelperCore
import Darwin
import Foundation

struct Reference: Decodable, Equatable {
    struct Instance: Decodable, Equatable {
        let id: UUID
        let installation: UUID
        let ownership: UUID
    }
    let instance: Instance
    let generation: UUID
}

struct Request: Decodable {
    let id: UInt64
    let message: Message
    struct Message: Decodable {
        let kind: String
        let body: Body?

        private enum CodingKeys: String, CodingKey { case kind, body }

        init(from decoder: Decoder) throws {
            let fields = try decoder.container(keyedBy: CodingKeys.self)
            kind = try fields.decode(String.self, forKey: .kind)
            switch kind {
            case "hello", "attach", "configure", "arm", "start", "pause", "resume", "stop", "observe":
                body = try fields.decode(Body.self, forKey: .body)
            default:
                body = nil
            }
        }
    }
    struct Body: Decodable {
        let versions: [UInt16]?
        let run: Reference?
        let spec: Spec?
        let supervised: Bool?
        let instant: Instant?
        let epoch: UInt64?
        let ticket: UUID?
        let parent_pid: Int32?
    }
    struct Instant: Decodable {
        let secs: UInt64
        let nanos: UInt64
        var total: UInt64? {
            guard nanos < 1_000_000_000, secs <= (UInt64.max - nanos) / 1_000_000_000 else { return nil }
            return secs * 1_000_000_000 + nanos
        }
    }
}

struct Rendezvous: Decodable, Sendable {
    let generation: UUID
    let ticket: UUID
    let grace_nanos: UInt64
}

@MainActor final class Service {
    private var negotiated = false
    private var reference: Reference?
    var supervisor: Supervisor?
    private var parentLost = false
    private var watchedPID: Int32?
    private var watch: DispatchSourceProcess?
    private let rendezvous: Rendezvous
    private var detachUntil: UInt64?
    private var fifoStarted = false
    private var hardFence: Task<Void, Never>?
    private(set) var terminal = false

    init(rendezvous: Rendezvous) { self.rendezvous = rendezvous }

    func watchParent(_ pid: Int32) -> Bool {
        guard pid > 1, kill(pid, 0) == 0 else { return false }
        let source = DispatchSource.makeProcessSource(identifier: pid, eventMask: .exit, queue: .main)
        source.setEventHandler { Task { @MainActor in await self.parentDied(pid) } }
        source.resume()
        guard kill(pid, 0) == 0 else { source.cancel(); return false }
        watch?.cancel()
        watch = source
        watchedPID = pid
        return true
    }

    func frame(id: UInt64, kind: String, body: Any? = nil) throws -> Data {
        var message: [String: Any] = ["kind": kind]
        if let body { message["body"] = body }
        return try JSONSerialization.data(withJSONObject: ["id": id, "message": message])
    }

    func handle(_ message: Data) async throws -> Data {
        let request = try JSONDecoder().decode(Request.self, from: message)
        let body = request.message.body
        func failureReply(_ code: String, kind: String = "Refused") throws -> Data {
            try frame(id: request.id, kind: "error", body: [kind: code])
        }
        if request.message.kind == "attach" {
            guard parentLost, let end = detachUntil, continuousNanoseconds() < end,
                  let run = body?.run, run == reference, run.generation == rendezvous.generation,
                  body?.ticket == rendezvous.ticket, let pid = body?.parent_pid, watchParent(pid)
            else { return try failureReply("instance_not_owned") }
            parentLost = false
            detachUntil = nil
            negotiated = false
            supervisor?.reattach()
            return try frame(id: request.id, kind: "ack")
        }
        if request.message.kind == "hello" {
            guard body?.versions?.contains(1) == true else { return try frame(id: request.id, kind: "unknown") }
            negotiated = true
            return try frame(id: request.id, kind: "hello", body: ["version": 1])
        }
        guard negotiated else { return try frame(id: request.id, kind: "unknown") }
        if body == nil { return try frame(id: request.id, kind: "unknown") }
        guard !parentLost else { return try failureReply("instance_stop_is_in_progress") }
        guard let run = body?.run else { return try frame(id: request.id, kind: "unknown") }
        if let reference, reference != run { return try failureReply("stale_run") }
        if request.message.kind == "configure" {
            guard run.generation == rendezvous.generation else { return try failureReply("stale_run") }
            guard supervisor == nil, let spec = body?.spec, let supervised = body?.supervised else {
                return try failureReply("instance_ownership_or_spec_differs")
            }
            do {
                let guest = try VirtualGuest(spec: spec, directory: URL(fileURLWithPath: FileManager.default.currentDirectoryPath))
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
            return try frame(id: request.id, kind: "ack")
        }
        guard let supervisor, reference == run else { return try failureReply("stale_run") }
        let generation = run.generation.uuidString.lowercased()
        do {
            switch request.message.kind {
            case "observe":
                let current = supervisor.state
                let state = current == .configured ? "paused" : current == .stopping ? "unknown" : current.rawValue
                return try frame(id: request.id, kind: "observed", body: ["state": state, "generation": generation])
            case "arm":
                guard let instant = body?.instant?.total, let epoch = body?.epoch else {
                    return try failureReply("deadline_is_out_of_range")
                }
                try supervisor.arm(instant: instant, epoch: epoch)
            case "start":
                if supervisor.state == .configured { try await supervisor.resume() }
            case "resume":
                try await supervisor.resume()
            case "pause":
                try await supervisor.pause()
            case "stop":
                ensureHardFence()
                guard await supervisor.forceStop() else {
                    return try failureReply("cannot_verify_workload_stop", kind: "OutcomeUnknown")
                }
                writeStoppedProof()
                terminal = true
                return try frame(id: request.id, kind: "stopped", body: ["generation": generation, "outcome": "stopped"])
            default:
                return try frame(id: request.id, kind: "unknown")
            }
        } catch let failure as PolicyError {
            return try failureReply(failure.rawValue, kind: failure == .unproven ? "OutcomeUnknown" : "Refused")
        } catch {
            return try failureReply("hypervisor_did_not_change_state", kind: "OutcomeUnknown")
        }
        return try frame(id: request.id, kind: "ack")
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
        ensureHardFence()
        if await supervisor?.parentDied() ?? true { writeStoppedProof() }
        exit(0)
    }

    private func hardExit(after nanos: UInt64) -> Task<Void, Never> {
        let deadline = continuousNanoseconds() + nanos
        return Task.detached {
            while !Task.isCancelled {
                if continuousNanoseconds() >= deadline { _exit(1) }
                try? await Task.sleep(for: .milliseconds(5))
            }
        }
    }

    private func ensureHardFence() {
        if hardFence == nil { hardFence = hardExit(after: 1_000_000_000) }
    }

    func prepareForSleep() async -> Bool {
        let guardTask = hardExit(after: 2_000_000_000)
        let paused = await supervisor?.sleep() ?? true
        if paused { guardTask.cancel() }
        return paused
    }

    func parentDied(_ pid: Int32) async {
        guard watchedPID == pid, !parentLost else { return }
        parentLost = true
        guard rendezvous.grace_nanos > 0, let supervisor else {
            await terminate()
            return
        }
        let pauseBound = hardExit(after: 1_000_000_000)
        guard await supervisor.detach() else { await terminate(); return }
        pauseBound.cancel()
        detachUntil = continuousNanoseconds() + rendezvous.grace_nanos
        if !fifoStarted {
            fifoStarted = true
            Task.detached {
                let input = open("attach.in", O_RDWR | O_CLOEXEC | O_NOFOLLOW)
                let output = open("attach.out", O_RDWR | O_CLOEXEC | O_NOFOLLOW)
                if input >= 0, output >= 0 {
                    var first = stat()
                    var second = stat()
                    if fstat(input, &first) == 0, fstat(output, &second) == 0,
                       first.st_mode & S_IFMT == S_IFIFO, second.st_mode & S_IFMT == S_IFIFO,
                       first.st_uid == geteuid(), second.st_uid == geteuid(),
                       first.st_mode & 0o077 == 0, second.st_mode & 0o077 == 0 {
                        await serve(self, input: FileHandle(fileDescriptor: input, closeOnDealloc: true),
                                    output: FileHandle(fileDescriptor: output, closeOnDealloc: true))
                        return
                    }
                }
                if input >= 0 { close(input) }
                if output >= 0 { close(output) }
            }
        }
    }

    func tick() async {
        let now = continuousNanoseconds()
        if let end = detachUntil, now >= end { await terminate() }
        guard let supervisor, supervisor.needsFence, !terminal else { return }
        ensureHardFence()
        if await supervisor.tick() {
            writeStoppedProof()
            exit(0)
        }
    }
}

private enum WireError: Error { case truncated, invalid }
private let maxFrame = 1024 * 1024

private func readExact(_ input: FileHandle, _ count: Int) throws -> Data? {
    var bytes = Data()
    while bytes.count < count {
        guard let next = try input.read(upToCount: count - bytes.count), !next.isEmpty else {
            if bytes.isEmpty { return nil }
            throw WireError.truncated
        }
        bytes.append(next)
    }
    return bytes
}

private func serve(_ service: Service, input: FileHandle, output: FileHandle) async {
    do {
        while let prefix = try readExact(input, 4) {
            let count = prefix.reduce(0) { ($0 << 8) | Int($1) }
            guard count > 0, count <= maxFrame, let bytes = try readExact(input, count) else {
                throw WireError.invalid
            }
            let reply = try await service.handle(bytes)
            guard reply.count <= maxFrame else { throw WireError.invalid }
            var length = UInt32(reply.count).bigEndian
            try output.write(contentsOf: withUnsafeBytes(of: &length) { Data($0) })
            try output.write(contentsOf: reply)
            if await service.terminal { exit(0) }
        }
    } catch {}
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
