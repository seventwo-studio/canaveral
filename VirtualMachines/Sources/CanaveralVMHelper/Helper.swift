import CanaveralVMHelperCore
import CanaveralVMHelperPower
import CryptoKit
import Darwin
import Foundation
import struct OSLog.Logger

enum ControlLossSource: String {
    case parentExit = "parent exit"
    case controlPipe = "control pipe ended"
    case attachment = "attachment transport failed"
}

private let fenceLog = Logger(subsystem: "studio.seventwo.canaveral.vmhelper", category: "fence")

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
    var host: UUID? = nil
    let grace_nanos: UInt64
    let fifos: [FIFOIdentity]

    mutating func rotateTicket(_ presented: UUID?) -> Bool {
        guard presented == ticket else { return false }
        ticket = UUID()
        return true
    }
}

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

@MainActor final class Service {
    private var negotiated: UInt16?
    private var supervisorVerifier: [UInt8]?
    private var reference: Reference?
    var supervisor: Supervisor?
    private(set) var parentLost = false
    private var watchedPID: Int32?
    private(set) var parentToken: UUID?
    private var watch: DispatchSourceProcess?
    private var rendezvous: Rendezvous
    private let rendezvousURL: URL
    private let directory: URL
    lazy var fence = FenceWatch(now: now, notice: { [weak self] in
        Task { @MainActor in self?.tick() }
    }, fallbackNotice: { reason in
        fenceLog.error("watchdog fallback: \(reason.rawValue, privacy: .public)")
    })
    private(set) var detachUntil: UInt64?
    private var fifoStarted = false
    private var terminationRequested = false
    private var backgroundStop = false
    private var configuring = false
    private var macClaim: Reference?
    private var macLease: MacSlotLease?
    private let macSlots: MacGuestSlots
    private(set) var terminal = false
    private let makeGuest: @MainActor (Spec, URL) async throws -> any Guest
    private let makeMacGuest: @MainActor (Spec, URL, Reference) async throws -> any Guest
    private let now: @Sendable () -> UInt64

    init(rendezvous: Rendezvous, rendezvousURL: URL = URL(fileURLWithPath: "attach.json"),
         now: @escaping @Sendable () -> UInt64 = continuousNanoseconds,
         macSlots: MacGuestSlots = .host(),
         directory: URL = URL(fileURLWithPath: FileManager.default.currentDirectoryPath, isDirectory: true),
         makeGuest: @escaping @MainActor (Spec, URL) async throws -> any Guest = Service.virtualGuest,
         makeMacGuest: @escaping @MainActor (Spec, URL, Reference) async throws -> any Guest = Service.virtualMacGuest) {
        self.rendezvous = rendezvous
        self.rendezvousURL = rendezvousURL
        self.now = now
        self.makeGuest = makeGuest
        self.macSlots = macSlots
        self.directory = directory
        self.makeMacGuest = makeMacGuest
    }

    static func virtualGuest(_ spec: Spec, _ directory: URL) async throws -> any Guest {
        let disk = try await Task.detached { try diskHandle(spec.disk, directory: directory) }.value
        return try VirtualGuest(spec: spec, directory: directory, preparedDisk: disk)
    }

    static func virtualMacGuest(_ spec: Spec, _ directory: URL, _ run: Reference) async throws -> any Guest {
        #if arch(arm64)
        let media = try await MacGuestMaterial.prepare(spec, in: directory, run: run)
        return try VirtualGuest(spec: spec, directory: directory, preparedDisk: media.disk, macMedia: media)
        #else
        throw ConfigurationError.wrongOS
        #endif
    }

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
            if let error = ownerRefusal(supervisorVerifier, token: request.owner) {
                return try failureReply(error)
            }
            guard parentLost, !terminal, !terminationRequested, let end = detachUntil, now() < end,
                  let run = body?.run, run == reference, run.generation == rendezvous.generation,
                  body?.ticket == rendezvous.ticket, let pid = body?.parent_pid, watchParent(pid),
                  rendezvous.rotateTicket(body?.ticket)
            else { return try failureReply("instance_not_owned") }
            // Publish the next ticket before acknowledging this attachment.
            do {
                try JSONEncoder().encode(rendezvous).write(to: rendezvousURL, options: .atomic)
            } catch {
                await terminate()
                throw error
            }
            parentLost = false
            detachUntil = nil
            negotiated = nil
            supervisor?.reattach()
            fence.parentAttached()
            return try Reply.frame(id: request.id, .ack)
        }
        if request.message.kind == .hello {
            let supported: [UInt16] = supervisorVerifier == nil ? [2, 1] : [2]
            guard let version = supported.first(where: { body?.versions?.contains($0) == true })
            else { return try Reply.frame(id: request.id, .unknown) }
            negotiated = version
            return try Reply.frame(id: request.id, .hello(.init(version: version)))
        }
        guard let negotiated, body != nil else { return try Reply.frame(id: request.id, .unknown) }
        guard !terminal, !parentLost, !terminationRequested else { return try failureReply("instance_stop_is_in_progress") }
        guard let run = body?.run else { return try Reply.frame(id: request.id, .unknown) }
        if let reference, reference != run { return try failureReply("stale_run") }
        if request.message.kind == .configure {
            guard run.generation == rendezvous.generation else { return try failureReply("stale_run") }
            guard supervisor == nil, !configuring, let spec = body?.spec, let supervised = body?.supervised else {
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
            let restore = spec.macOSRestore != nil
            if restore && (verifier == nil || !supervised) {
                return try failureReply("supervisor_token_required")
            }
            configuring = true
            do {
                let guest: any Guest
                if restore {
                    let lease = try MacSlotLease(in: directory, create: true)
                    try macSlots.reserve(run, in: directory)
                    macClaim = run
                    macLease = lease
                    guest = try await makeMacGuest(spec, directory, run)
                } else {
                    guest = try await makeGuest(spec, directory)
                }
                self.reference = run
                self.supervisorVerifier = verifier
                self.supervisor = Supervisor(guest: guest, supervised: supervised, beforeExecution: { [weak self] in
                    if restore {
                        guard let self else { throw PolicyError.unproven }
                        try self.macSlots.markStarted(run, in: self.directory)
                    }
                })
                configuring = false
                if parentLost || terminationRequested {
                    requestTermination()
                    return try failureReply("instance_stop_is_in_progress")
                }
            } catch PolicyError.installOutcomeUnavailable {
                configuring = false
                if !recordStopped() { requestTermination() }
                return try failureReply(PolicyError.installOutcomeUnavailable.rawValue, kind: "OutcomeUnknown")
            } catch let failure as ConfigurationError {
                configuring = false
                if !recordStopped() { requestTermination() }
                let refusals: [ConfigurationError] = [.guestLimit, .slotJournalUnavailable, .restoreCloneUnavailable]
                return try failureReply(failure.rawValue, kind: refusals.contains(failure) ? "Refused" : "Failed")
            } catch {
                configuring = false
                if !recordStopped() { requestTermination() }
                return try failureReply("cannot_stage_instance_disk_or_boot_files", kind: "Failed")
            }
            return try Reply.frame(id: request.id, .ack)
        }
        guard let supervisor, reference == run else { return try failureReply("stale_run") }
        if request.message.kind != .observe,
           let error = ownerRefusal(supervisorVerifier, token: request.owner) {
            return try failureReply(error)
        }
        if request.message.kind == .start && supervisorVerifier != nil {
            return try failureReply("deadline_required")
        }
        let generation = run.generation.uuidString.lowercased()
        do {
            switch request.message.kind {
            case .observe:
                if supervisor.installOutcomeUnavailable {
                    return try failureReply(PolicyError.installOutcomeUnavailable.rawValue, kind: "OutcomeUnknown")
                }
                let current = supervisor.state
                if current == .stopped && (!supervisor.stopConfirmed || !recordStopped()) {
                    return try failureReply("cannot_verify_workload_stop", kind: "OutcomeUnknown")
                }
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
            case .install:
                guard macClaim == run else { return try failureReply("wrong_guest_os") }
                guard fence.permitsResume else { throw PolicyError.expired }
                try supervisor.install()
            case .resume:
                guard fence.permitsResume else { throw PolicyError.expired }
                try await supervisor.resume()
            case .pause:
                do {
                    try await supervisor.pause()
                    fenceLog.notice("control pause confirmed")
                } catch {
                    fenceLog.error("control pause unconfirmed")
                    throw error
                }
            case .stop:
                fenceLog.notice("control stop requested")
                fence.stopPending()
                guard await supervisor.forceStop(), recordStopped() else {
                    requestTermination()
                    let code = supervisor.installOutcomeUnavailable
                        ? PolicyError.installOutcomeUnavailable.rawValue : "cannot_verify_workload_stop"
                    return try failureReply(code, kind: "OutcomeUnknown")
                }
                return try Reply.frame(id: request.id, .stopped(.init(generation: generation, outcome: "stopped")))
            case .hello, .attach, .configure, .unknown:
                return try Reply.frame(id: request.id, .unknown)
            }
        } catch let failure as ConfigurationError {
            return try failureReply(failure.rawValue)
        } catch let failure as PolicyError {
            return try failureReply(failure.rawValue, kind: [.unproven, .installOutcomeUnavailable].contains(failure) ? "OutcomeUnknown" : "Refused")
        } catch {
            return try failureReply("hypervisor_did_not_change_state", kind: "OutcomeUnknown")
        }
        return try Reply.frame(id: request.id, .ack)
    }

    private func recordStopped() -> Bool {
        if terminal { return true }
        guard !configuring else { return false }
        do {
            try persistFrameworkStopProof(rendezvous.generation, in: directory)
            terminal = true
            if let macClaim {
                try? macSlots.reconcile(macClaim)
                self.macClaim = nil
                macLease = nil
            }
            fenceLog.notice("framework stop proof persisted")
            return true
        } catch {
            fenceLog.error("framework stop proof persistence failed")
            return false
        }
    }

    private func requestTermination() {
        terminationRequested = true
        fence.stopPending()
    }

    func terminate() async {
        requestTermination()
        guard !configuring else { return }
        fenceLog.notice("framework stop requested")
        if await supervisor?.parentDied() ?? true {
            if recordStopped() { exit(0) }
        } else {
            fenceLog.error("framework stop unconfirmed; watchdog remains armed")
        }
    }

    func prepareForSleep() async -> Bool {
        await supervisor?.sleep() ?? true
    }

    func parentDied(_ pid: Int32, source: ControlLossSource = .parentExit) async {
        guard watchedPID == pid, !parentLost else { return }
        parentLost = true
        fenceLog.notice("launcher lost; attempting detach")
        fenceLog.notice("launcher loss source: \(source.rawValue, privacy: .public)")
        fence.parentLost(parentToken)
        guard rendezvous.grace_nanos > 0, let supervisor else {
            await terminate()
            return
        }
        guard await supervisor.detach() else {
            fenceLog.error("detach pause unconfirmed; requesting framework stop")
            await terminate()
            return
        }
        fenceLog.notice("detach pause confirmed; reconnect grace started")
        let until = now() + rendezvous.grace_nanos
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
        if let watchedPID { await parentDied(watchedPID, source: .attachment) }
    }

    func tick() {
        guard !terminal else { return }
        if let end = detachUntil, now() >= end { requestTermination() }
        guard terminationRequested || supervisor?.needsFence == true else { return }
        requestTermination()
        guard !configuring else { return }
        if supervisor?.stopConfirmed ?? true {
            if recordStopped() { exit(0) }
            return
        }
        guard !backgroundStop else { return }
        backgroundStop = true
        Task {
            defer { backgroundStop = false }
            await terminate()
        }
    }
}

@main struct Helper {
    @MainActor static func main() async {
        umask(0o077)
        if CommandLine.arguments.dropFirst().first == "--restore-staging-policy" {
            let policies = Spec.RestoreBoot.Image.StagingPolicy.allCases
            #if arch(arm64)
            if CommandLine.arguments.count == 2 {
                for policy in policies { print(policy.rawValue) }
                return
            }
            if CommandLine.arguments.count == 3, policies.contains(where: { $0.rawValue == CommandLine.arguments[2] }) {
                return
            }
            #else
            _ = policies
            #endif
            exit(2)
        }
        if CommandLine.arguments.count == 2 {
            let mode = CommandLine.arguments[1]
            if ["--macos-init-empty-slots", "--macos-recover-unstarted", "--macos-reconcile-slot", "--macos-verify-reboot", "--macos-attest-stopped"].contains(mode) {
                do {
                    let slots = MacGuestSlots.host()
                    let directory = URL(fileURLWithPath: FileManager.default.currentDirectoryPath, isDirectory: true)
                    switch mode {
                    case "--macos-init-empty-slots":
                        struct Inventory: Decodable { let roots: [String] }
                        let inventory = try JSONDecoder().decode(Inventory.self, from: FileHandle.standardInput.readDataToEndOfFile())
                        try slots.initializeEmpty(roots: inventory.roots)
                    case "--macos-recover-unstarted":
                        let run = try JSONDecoder().decode(Reference.self, from: FileHandle.standardInput.readDataToEndOfFile())
                        try slots.recoverUnstarted(run, in: directory)
                    case "--macos-verify-reboot":
                        let run = try JSONDecoder().decode(Reference.self, from: FileHandle.standardInput.readDataToEndOfFile())
                        try slots.verifyReboot(run, in: directory)
                    case "--macos-reconcile-slot":
                        let run = try JSONDecoder().decode(Reference.self, from: FileHandle.standardInput.readDataToEndOfFile())
                        try slots.reconcile(run)
                    default:
                        struct Attestation: Decodable { let run: Reference; let reason: String }
                        let input = try JSONDecoder().decode(Attestation.self, from: FileHandle.standardInput.readDataToEndOfFile())
                        try slots.attestStopped(input.run, in: directory, reason: input.reason)
                    }
                    exit(0)
                } catch let blocked as MacSlotProvisioningBlocked {
                    for finding in blocked.evidence {
                        // Escape control characters in local filesystem paths.
                        let line = "macOS slot provisioning blocked: \(String(reflecting: finding))\n"
                        try? FileHandle.standardError.write(contentsOf: Data(line.utf8))
                    }
                    exit(2)
                } catch { exit(2) }
            }
        }
        if CommandLine.arguments.count == 2, CommandLine.arguments[1] == "--macos-preflight" {
            do {
                let data = FileHandle.standardInput.readDataToEndOfFile()
                let spec = try JSONDecoder().decode(Spec.self, from: data)
                try await preflightMacGuest(spec)
                exit(0)
            } catch let error as ConfigurationError {
                switch error {
                case .wrongOS: exit(3)
                case .restoreUnverified: exit(4)
                case .restoreCloneUnavailable: exit(6)
                default: exit(5)
                }
            } catch { exit(5) }
        }
        guard CommandLine.arguments.count == 2, let parent = Int32(CommandLine.arguments[1]), parent > 1,
              let bytes = try? Data(contentsOf: URL(fileURLWithPath: "attach.json")),
              let rendezvous = try? JSONDecoder().decode(Rendezvous.self, from: bytes)
        else { exit(2) }
        signal(SIGPIPE, SIG_IGN)
        let service = Service(rendezvous: rendezvous)
        guard service.watchParent(parent), getppid() == parent else { await service.terminate(); exit(2) }
        let power = PowerObserver(service: service)
        guard power.install() else { await service.terminate(); exit(2) }
        Task.detached {
            await serve(service, input: .standardInput, output: .standardOutput)
            await service.parentDied(parent, source: .controlPipe)
        }
        while true {
            try? await Task.sleep(for: .milliseconds(10))
            service.tick()
            withExtendedLifetime(power) {}
        }
    }
}
