@testable import CanaveralVMHelper
@testable import CanaveralVMHelperCore
import CanaveralVMSlotAnchor
import Darwin
import CryptoKit
import Foundation
import XCTest

final class ProtocolTests: XCTestCase {
    private func fixture(version: Int = 1) throws -> [String: [[String: Any]]] {
        let root = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        let url = root.appendingPathComponent("crates/canaveral-vm/tests/apple-protocol-v\(version).json")
        return try XCTUnwrap(JSONSerialization.jsonObject(with: Data(contentsOf: url)) as? [String: [[String: Any]]])
    }

    private func json(_ object: Any) throws -> Data {
        try JSONSerialization.data(withJSONObject: object, options: [.sortedKeys, .withoutEscapingSlashes])
    }

    @MainActor func testSharedWireFixtures() throws {
        try checkWireFixtures(version: 1)
        try checkWireFixtures(version: 2)
    }

    private func checkWireFixtures(version: Int) throws {
        let cases = try fixture(version: version)
        let decoder = JSONDecoder()
        let requests = try XCTUnwrap(cases["requests"])
        var requestKinds = [Request.Kind]()
        for request in requests {
            let frame = try decoder.decode(Request.self, from: json(request))
            requestKinds.append(frame.message.kind)
            XCTAssertEqual(try json(JSONSerialization.jsonObject(with: JSONEncoder().encode(frame))), try json(request))
        }
        let expected = Request.Kind.allCases.filter { version >= 2 || $0 != .install }
        XCTAssertEqual(Set(requestKinds), Set(expected))
        XCTAssertEqual(requestKinds.count, expected.count)

        let replies = try XCTUnwrap(cases["replies"])
        var replyKinds = [Reply.Message.Kind]()
        for reply in replies {
            let frame = try decoder.decode(Reply.self, from: json(reply))
            replyKinds.append(frame.message.body.kind)
            let reencoded = try Reply.frame(id: frame.id, frame.message.body)
            XCTAssertEqual(try json(JSONSerialization.jsonObject(with: reencoded)), try json(reply))
        }
        XCTAssertEqual(Set(replyKinds), Set(Reply.Message.Kind.allCases))
        XCTAssertEqual(replyKinds.count, Reply.Message.Kind.allCases.count)
    }

    @MainActor func testProtectedFramesRequireNegotiatedOwnership() async throws {
        let requests = try XCTUnwrap(fixture(version: 2)["requests"])
        let decoder = JSONDecoder()
        let configure = try decoder.decode(Request.self, from: json(requests[2]))
        let reference = try XCTUnwrap(configure.message.body?.run)
        let guest = ProtocolGuest()
        let service = Service(rendezvous: Rendezvous(generation: reference.generation, ticket: UUID(),
                                                     boot: UUID(), grace_nanos: 0, fifos: []),
                              makeGuest: { _, _ in guest })
        func check(_ input: [String: Any], _ expected: Reply.Message.Body) async throws {
            let actual = try await service.handle(json(input))
            let encoded = try Reply.frame(id: try XCTUnwrap(input["id"] as? UInt64), expected)
            XCTAssertEqual(try json(JSONSerialization.jsonObject(with: actual)),
                           try json(JSONSerialization.jsonObject(with: encoded)))
        }
        let oldHello = try XCTUnwrap(fixture()["requests"])[0]
        try await check(oldHello, .hello(.init(version: 1)))
        try await check(requests[2], .error(["Refused": "protected_helper_protocol_unsupported"]))
        try await check(requests[0], .hello(.init(version: 2)))
        var noOwner = requests[2]
        noOwner.removeValue(forKey: "owner")
        try await check(noOwner, .error(["Refused": "supervisor_token_required"]))
        try await check(requests[2], .ack)
        try await check(oldHello, .unknown)
        var arm = requests[3]
        var armMessage = try XCTUnwrap(arm["message"] as? [String: Any])
        var armBody = try XCTUnwrap(armMessage["body"] as? [String: Any])
        let due = continuousNanoseconds() + 60_000_000_000
        armBody["instant"] = ["secs": due / 1_000_000_000, "nanos": due % 1_000_000_000]
        armMessage["body"] = armBody
        arm["message"] = armMessage
        try await check(arm, .ack)
        arm["owner"] = [UUID().uuidString, UUID().uuidString]
        try await check(arm, .error(["Refused": "supervisor_token_mismatch"]))
        for index in 4...7 {
            var absent = requests[index]
            absent.removeValue(forKey: "owner")
            try await check(absent, .error(["Refused": "supervisor_token_required"]))
        }
        try await check(requests[4], .error(["Refused": "deadline_required"]))
        try await check(requests[6], .ack)
        XCTAssertEqual(guest.state, .running)
        try await check(requests[8], .observed(.init(state: "running", generation: reference.generation.uuidString.lowercased())))
    }

    @MainActor func testFutureRequestAndSpecAreUnknownWithoutClosingTheChannel() async throws {
        let run = UUID()
        let service = Service(rendezvous: Rendezvous(generation: run, ticket: UUID(), boot: UUID(),
                                                     grace_nanos: 0, fifos: []))
        let requests = try XCTUnwrap(fixture()["requests"])
        _ = try await service.handle(json(requests[0]))
        let message = try XCTUnwrap(requests[2]["message"] as? [String: Any])
        var body = try XCTUnwrap(message["body"] as? [String: Any])
        var reference = try XCTUnwrap(body["run"] as? [String: Any])
        reference["generation"] = run.uuidString.lowercased()
        body["run"] = reference
        for (field, value) in [("boot", "FutureBoot" as Any), ("network", ["FutureNetwork": 1] as Any),
                               ("architecture", "future_architecture" as Any)] {
            var spec = try XCTUnwrap(body["spec"] as? [String: Any])
            spec[field] = value
            body["spec"] = spec
            let reply = try await service.handle(json(["id": 3, "message": ["kind": "configure", "body": body]]))
            let expected = try Reply.frame(id: 3, .unknown)
            XCTAssertEqual(try json(JSONSerialization.jsonObject(with: reply)),
                           try json(JSONSerialization.jsonObject(with: expected)))
            body["spec"] = (message["body"] as? [String: Any])?["spec"]
        }
        let future = try json(["id": 4, "message": ["kind": "future", "body": ["ignored": true]]])
        let unknown = try await service.handle(future)
        XCTAssertEqual(try json(JSONSerialization.jsonObject(with: unknown)), try json(["id": 4, "message": ["kind": "unknown"]]))
        let hello = try await service.handle(json(requests[0]))
        XCTAssertEqual(try json(JSONSerialization.jsonObject(with: hello)), try json(["id": 1, "message": ["kind": "hello", "body": ["version": 1]]]))
    }

    func testAttachTicketCanOnlyBeUsedOnce() {
        let first = UUID()
        var rendezvous = Rendezvous(generation: UUID(), ticket: first, boot: UUID(), grace_nanos: 1, fifos: [])
        XCTAssertFalse(rendezvous.rotateTicket(UUID()))
        XCTAssertTrue(rendezvous.rotateTicket(first))
        XCTAssertFalse(rendezvous.rotateTicket(first))
        let successor = rendezvous.ticket
        XCTAssertTrue(rendezvous.rotateTicket(successor))
        XCTAssertNotEqual(rendezvous.ticket, successor)
    }

    func testGarbledFIFOFrameCanBeFollowedByANewFrameAndReplacedFIFOIsRejected() throws {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: root) }
        let input = root.appendingPathComponent("attach.in").path
        let output = root.appendingPathComponent("attach.out").path
        XCTAssertEqual(mkfifo(input, 0o600), 0)
        XCTAssertEqual(mkfifo(output, 0o600), 0)
        let flags = O_RDWR | O_NONBLOCK | O_CLOEXEC
        let inFD = open(input, flags)
        let outFD = open(output, flags)
        defer { close(inFD); close(outFD) }
        let identities = [inFD, outFD].map { descriptor in
            var info = stat()
            XCTAssertEqual(fstat(descriptor, &info), 0)
            return Rendezvous.FIFOIdentity(device: UInt64(bitPattern: Int64(info.st_dev)), inode: info.st_ino)
        }
        let wire = FIFOWire(input: inFD, output: outFD, identities: identities, directory: root)
        XCTAssertTrue(wire.valid)
        func send(_ bytes: [UInt8]) throws {
            let count = bytes.withUnsafeBytes { write(inFD, $0.baseAddress, $0.count) }
            guard count == bytes.count else { throw POSIXError(.EIO) }
        }
        try send([255, 0, 0, 0, 99])
        XCTAssertThrowsError(try wire.request())
        wire.drain()
        try send([0, 0, 0, 1, 42])
        XCTAssertEqual(try wire.request(), Data([42]))
        XCTAssertEqual(unlink(input), 0)
        XCTAssertEqual(mkfifo(input, 0o600), 0)
        XCTAssertFalse(wire.valid)
        XCTAssertThrowsError(try wire.request())
    }

    func testExistingOverlayRejectsReplacement() throws {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: root) }
        let overlay = root.appendingPathComponent("disk.raw")
        let bytes = Data([0, 0, 0, 0])
        try bytes.write(to: overlay)
        try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: overlay.path)
        let disk = Spec.Disk(base: "/unused", sha256: Array(repeating: 0, count: 32))
        XCTAssertThrowsError(try diskHandle(disk, directory: root))
        let info = try FileManager.default.attributesOfItem(atPath: overlay.path)
        let device = try XCTUnwrap(info[.systemNumber] as? Int32)
        let inode = try XCTUnwrap(info[.systemFileNumber] as? UInt64)
        try json(["device": device, "inode": inode, "size": bytes.count, "base_sha256": disk.sha256])
            .write(to: root.appendingPathComponent("disk-identity.json"))
        try diskHandle(disk, directory: root).close()
        try FileManager.default.moveItem(at: overlay, to: root.appendingPathComponent("old.raw"))
        try bytes.write(to: overlay)
        try FileManager.default.setAttributes([.posixPermissions: 0o600], ofItemAtPath: overlay.path)
        XCTAssertThrowsError(try diskHandle(disk, directory: root))
    }
}

@MainActor private final class ProtocolGuest: MacInstallerCancellation {
    let installOperation = MacInstallerOperation()
    var state: GuestState = .configured
    func start() async throws { state = .running }
    func pause() async throws { state = .paused }
    func resume() async throws { state = .running }
    func stop() async throws { state = .stopped }
}

@MainActor private final class ProtocolInstaller: MacInstaller {
    let progress = Progress(totalUnitCount: 1)
    let started: XCTestExpectation
    var completion: MacInstallerOperation.Completion?

    init(started: XCTestExpectation) { self.started = started }

    func beginInstallation(_ completion: @escaping MacInstallerOperation.Completion) {
        self.completion = completion
        started.fulfill()
    }
}

extension ProtocolTests {
    @MainActor func testRefusedProtectedAttachPreservesParentFenceAndTicket() async throws {
        let requests = try XCTUnwrap(fixture(version: 2)["requests"])
        let attach = try JSONDecoder().decode(Request.self, from: json(requests[1]))
        let generation = try XCTUnwrap(attach.message.body?.run?.generation)
        let ticket = try XCTUnwrap(attach.message.body?.ticket)
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: directory) }
        let url = directory.appendingPathComponent("attach.json")
        let rendezvous = Rendezvous(generation: generation, ticket: ticket, boot: UUID(),
                                    grace_nanos: 5_000_000_000, fifos: [])
        let service = Service(rendezvous: rendezvous, rendezvousURL: url, now: { 100 },
                              makeGuest: { _, _ in ProtocolGuest() })
        _ = try await service.handle(json(requests[0]))
        _ = try await service.handle(json(requests[2]))
        XCTAssertNotNil(service.supervisor)
        XCTAssertTrue(service.watchParent(getpid()))
        await service.parentDied(getpid())
        let grace = try XCTUnwrap(service.detachUntil)
        let fence = try XCTUnwrap(service.fence.parentFenceDeadline)
        let parentWatch = try XCTUnwrap(service.parentToken)
        XCTAssertFalse(service.fence.permitsResume)

        var valid = requests[1]
        var message = try XCTUnwrap(valid["message"] as? [String: Any])
        var body = try XCTUnwrap(message["body"] as? [String: Any])
        body["parent_pid"] = getpid()
        message["body"] = body
        valid["message"] = message

        let scenarios: [([String]?, String)] = [
            (nil, "supervisor_token_required"),
            (["00000000-0000-4000-8000-000000000003", "00000000-0000-4000-8000-000000000004"],
             "supervisor_token_mismatch")
        ]
        for (owner, code) in scenarios {
            var refused = valid
            refused["owner"] = owner
            let result = try await service.handle(json(refused))
            let expected = try Reply.frame(id: attach.id, .error(["Refused": code]))
            XCTAssertEqual(try json(JSONSerialization.jsonObject(with: result)),
                           try json(JSONSerialization.jsonObject(with: expected)))
            XCTAssertTrue(service.parentLost)
            XCTAssertEqual(service.parentToken, parentWatch)
            XCTAssertEqual(service.detachUntil, grace)
            XCTAssertEqual(service.fence.parentFenceDeadline, fence)
            XCTAssertFalse(service.fence.permitsResume)
            XCTAssertFalse(FileManager.default.fileExists(atPath: url.path))
        }
        let result = try await service.handle(json(valid))
        XCTAssertEqual(try JSONDecoder().decode(Reply.self, from: result).message.body.kind, .ack)
        XCTAssertFalse(service.parentLost)
        XCTAssertNotEqual(service.parentToken, parentWatch)
        XCTAssertNil(service.detachUntil)
        XCTAssertNil(service.fence.parentFenceDeadline)
        let rotated = try JSONDecoder().decode(Rendezvous.self, from: Data(contentsOf: url))
        XCTAssertNotEqual(rotated.ticket, ticket)
    }
}

extension ProtocolTests {
    private func macSpec() throws -> [String: Any] {
        let root = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        let url = root.appendingPathComponent("crates/canaveral-vm/tests/macos-restore-spec.json")
        return try XCTUnwrap(JSONSerialization.jsonObject(with: Data(contentsOf: url)) as? [String: Any])
    }

    @MainActor func testMacOSRestoreWireAndGenerationBoundInstall() async throws {
        let spec = try macSpec()
        let decoded = try JSONDecoder().decode(Spec.self, from: json(spec))
        XCTAssertEqual(decoded.macOSRestore?.sha256, Array(repeating: 42, count: 32))
        XCTAssertEqual(try json(JSONSerialization.jsonObject(with: JSONEncoder().encode(decoded))), try json(spec))
        let requests = try XCTUnwrap(fixture(version: 2)["requests"])
        var config = requests[2]
        var configMessage = try XCTUnwrap(config["message"] as? [String: Any])
        var configBody = try XCTUnwrap(configMessage["body"] as? [String: Any])
        configBody["spec"] = spec
        configMessage["body"] = configBody
        config["message"] = configMessage
        let request = try JSONDecoder().decode(Request.self, from: json(config))
        let run = try XCTUnwrap(request.message.body?.run)
        let root = try privateFixture()
        defer { try? FileManager.default.removeItem(at: root) }
        let identity = MacHostBoot(host: UUID(), boot: UUID())
        let slots = slotFixture(directory: root.appendingPathComponent("slots"), session: identity)
        try slots.initializeEmpty(roots: [])
        let instance = try own(run, in: root, session: identity)
        let service = Service(
            rendezvous: Rendezvous(generation: run.generation, ticket: UUID(), boot: UUID(), grace_nanos: 0, fifos: []),
            macSlots: slots,
            directory: instance, makeMacGuest: { _, _, _ in ProtocolGuest() }
        )
        func exchange(_ frame: [String: Any], _ expected: Reply.Message.Body) async throws {
            let bytes = try await service.handle(json(frame))
            let actual = try JSONDecoder().decode(Reply.self, from: bytes)
            XCTAssertEqual(try json(JSONSerialization.jsonObject(with: bytes)),
                           try json(JSONSerialization.jsonObject(with: Reply.frame(id: actual.id, expected))))
        }
        try await exchange(requests[0], .hello(.init(version: 2)))
        try await exchange(config, .ack)
        let install = try XCTUnwrap(requests.last)
        try await exchange(install, .error(["Refused": "deadline_required"]))
        var unowned = install
        unowned.removeValue(forKey: "owner")
        try await exchange(unowned, .error(["Refused": "supervisor_token_required"]))
        var stale = install
        var message = try XCTUnwrap(stale["message"] as? [String: Any])
        var body = try XCTUnwrap(message["body"] as? [String: Any])
        var reference = try XCTUnwrap(body["run"] as? [String: Any])
        reference["generation"] = UUID().uuidString
        body["run"] = reference
        message["body"] = body
        stale["message"] = message
        try await exchange(stale, .error(["Refused": "stale_run"]))
        try await exchange(requests[7], .stopped(.init(generation: run.generation.uuidString.lowercased(), outcome: "stopped")))
        XCTAssertTrue(FileManager.default.fileExists(atPath: instance.appendingPathComponent("framework-stopped.json").path))
    }

    @MainActor func testMacOSSlotsCountAcrossInstallationsAndRejectStaleRelease() async throws {
        let root = try privateFixture()
        defer { try? FileManager.default.removeItem(at: root) }
        let identity = MacHostBoot(host: UUID(), boot: UUID())
        let slots = slotFixture(directory: root.appendingPathComponent("slots"), session: identity)
        func reference() -> Reference {
            Reference(instance: .init(id: UUID(), installation: UUID(), ownership: UUID()), generation: UUID())
        }
        try slots.initializeEmpty(roots: [])
        let refs = [reference(), reference(), reference()]
        let instances = try refs.map { try own($0, in: root, session: identity) }
        let admitted = await withTaskGroup(of: (Reference, String?).self) { group in
            for (run, instance) in zip(refs, instances) {
                group.addTask {
                    do { try slots.reserve(run, in: instance); return (run, nil) }
                    catch { return (run, (error as? ConfigurationError)?.rawValue ?? "unexpected") }
                }
            }
            var admitted: [(Reference, String?)] = []
            while let result = await group.next() { admitted.append(result) }
            return admitted
        }
        XCTAssertEqual(admitted.compactMap { $0.1 }, ["mac_os_guest_limit_reached"])
        let live = try XCTUnwrap(admitted.first { $0.1 == nil }?.0)
        let refused = try XCTUnwrap(admitted.first { $0.1 != nil }?.0)
        let liveDirectory = instances[try XCTUnwrap(refs.firstIndex(of: live))]
        let refusedDirectory = instances[try XCTUnwrap(refs.firstIndex(of: refused))]
        let reopened = slotFixture(directory: root.appendingPathComponent("slots"), session: identity)
        try reopened.reconcile(Reference(instance: live.instance, generation: UUID()))
        XCTAssertThrowsError(try reopened.reconcile(live)) { XCTAssertEqual($0 as? PolicyError, .unproven) }
        XCTAssertThrowsError(try reopened.reserve(refused, in: refusedDirectory)) { XCTAssertEqual($0 as? ConfigurationError, .guestLimit) }
        try persistFrameworkStopProof(live.generation, in: liveDirectory)
        try reopened.reconcile(live)
        try reopened.reserve(refused, in: refusedDirectory)
        try FileManager.default.removeItem(at: slots.directory.appendingPathComponent("slots.json"))
        XCTAssertThrowsError(try reopened.reserve(reference(), in: root)) { XCTAssertEqual($0 as? ConfigurationError, .slotJournalUnavailable) }
    }
}

#if arch(arm64)
extension ProtocolTests {
    func testInstalledMacReceiptBindsInstanceAndAuxiliaryFile() throws {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false)
        defer { try? FileManager.default.removeItem(at: root) }
        let auxiliary = root.appendingPathComponent("auxiliary")
        try Data([1]).write(to: auxiliary)
        XCTAssertEqual(chmod(auxiliary.path, 0o600), 0)
        var info = stat()
        XCTAssertEqual(lstat(auxiliary.path, &info), 0)
        let instance = Reference.Instance(id: UUID(), installation: UUID(), ownership: UUID())
        let other = Reference.Instance(id: UUID(), installation: instance.installation, ownership: UUID())
        let run = Reference(instance: instance, generation: UUID())
        let receipt = MacInstallReceipt(run: run, auxiliaryDevice: info.st_dev, auxiliaryInode: info.st_ino)
        let reopened = try JSONDecoder().decode(MacInstallReceipt.self, from: JSONEncoder().encode(receipt))
        XCTAssertEqual(reopened.run, run)
        XCTAssertTrue(reopened.matches(auxiliary, owner: instance))
        XCTAssertFalse(reopened.matches(auxiliary, owner: other))
        let replacement = root.appendingPathComponent("replacement")
        try Data([1]).write(to: replacement)
        XCTAssertEqual(chmod(replacement.path, 0o600), 0)
        XCTAssertEqual(rename(replacement.path, auxiliary.path), 0)
        XCTAssertFalse(reopened.matches(auxiliary, owner: instance))
    }
}
#endif

extension ProtocolTests {
    func testMissingMacSlotJournalRefusesAnUnprovisionedHost() throws {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: root) }
        let slots = slotFixture(directory: root, session: MacHostBoot(host: UUID(), boot: UUID()))
        let run = Reference(instance: .init(id: UUID(), installation: UUID(), ownership: UUID()), generation: UUID())
        XCTAssertThrowsError(try slots.reserve(run, in: root)) { XCTAssertEqual($0 as? ConfigurationError, .slotJournalUnavailable) }
        XCTAssertFalse(FileManager.default.fileExists(atPath: root.path))
    }
}

extension ProtocolTests {
    func testMacSlotRecoveryRequiresAnUnstartedLeaseOrSameHostReboot() throws {
        let root = try privateFixture()
        defer { try? FileManager.default.removeItem(at: root) }
        let current = MacHostBoot(host: UUID(), boot: UUID())
        let slots = slotFixture(directory: root.appendingPathComponent("slots"), session: current)
        // A crash before any journal write requires explicit initialization.
        func run() -> Reference {
            Reference(instance: .init(id: UUID(), installation: UUID(), ownership: UUID()), generation: UUID())
        }
        let abandoned = run()
        let abandonedPath = try own(abandoned, in: root, session: current)
        XCTAssertThrowsError(try slots.reserve(abandoned, in: abandonedPath)) {
            XCTAssertEqual($0 as? ConfigurationError, .slotJournalUnavailable)
        }
        try slots.initializeEmpty(roots: [])
        try withExtendedLifetime(MacSlotLease(in: abandonedPath, create: true)) {
            try slots.reserve(abandoned, in: abandonedPath)
            XCTAssertThrowsError(try slots.recoverUnstarted(abandoned, in: abandonedPath))
        }
        try slots.recoverUnstarted(abandoned, in: abandonedPath)
        XCTAssertEqual(try JSONDecoder().decode(UUID.self, from: Data(contentsOf: abandonedPath.appendingPathComponent("framework-stopped.json"))),
                       abandoned.generation)

        let active = run(), second = run(), third = run()
        let reboot = MacHostBoot(host: current.host, boot: UUID())
        let activePath = try own(active, in: root, session: current)
        let secondPath = try own(second, in: root, session: current)
        let thirdPath = try own(third, in: root, session: reboot)
        try slots.reserve(active, in: activePath)
        try slots.markStarted(active, in: activePath)
        XCTAssertThrowsError(try slots.recoverUnstarted(active, in: activePath))
        try slots.reserve(second, in: secondPath)
        XCTAssertThrowsError(try slots.reserve(third, in: thirdPath)) { XCTAssertEqual($0 as? ConfigurationError, .guestLimit) }
        let foreign = slotFixture(directory: slots.directory, session: MacHostBoot(host: UUID(), boot: UUID()))
        XCTAssertThrowsError(try foreign.reserve(third, in: thirdPath)) { XCTAssertEqual($0 as? ConfigurationError, .slotJournalUnavailable) }
        let restarted = slotFixture(directory: slots.directory, session: reboot)
        try restarted.reserve(third, in: thirdPath)
        try restarted.attestStopped(third, in: thirdPath, reason: "fixture: writer independently quiesced")
        let attestation = try JSONDecoder().decode(MacOperatorStop.self, from: Data(contentsOf: thirdPath.appendingPathComponent("macos-operator-stop.json")))
        XCTAssertEqual(attestation.run, third)
        XCTAssertEqual(attestation.session, reboot)
    }

    private func privateFixture() throws -> URL {
        let root = try physicalPath(FileManager.default.temporaryDirectory).appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false,
                                                attributes: [.posixPermissions: 0o700])
        return root
    }

    private func slotFixture(directory: URL, session: MacHostBoot,
                             liveProcesses: @escaping @Sendable () throws -> [String] = { [] }) -> MacGuestSlots {
        let key = Data((directory.path + session.boot.uuidString).utf8)
        let digest = SHA256.hash(data: key).prefix(10).map { String(format: "%02x", $0) }.joined()
        let name = "/cnv-test-" + digest
        addTeardownBlock { _ = shm_unlink(name) }
        return MacGuestSlots(directory: directory, watermark: name, identity: { session }, liveProcesses: liveProcesses)
    }

    private func slotTestRun() -> Reference {
        Reference(instance: .init(id: UUID(), installation: UUID(), ownership: UUID()), generation: UUID())
    }

    private func own(_ run: Reference, in root: URL, session: MacHostBoot) throws -> URL {
        let path = root.appendingPathComponent(run.instance.id.uuidString.lowercased())
        try FileManager.default.createDirectory(at: path, withIntermediateDirectories: false,
                                                attributes: [.posixPermissions: 0o700])
        try writeOwner(run, in: path, session: session)
        return path
    }

    private func writeOwner(_ run: Reference, in path: URL, session: MacHostBoot) throws {
        let instance = try JSONSerialization.jsonObject(with: JSONEncoder().encode(run.instance))
        let boot = try JSONSerialization.jsonObject(with: JSONEncoder().encode(session))
        try json(["protected_owner_v1": ["instance": instance, "spec": macSpec(),
                                        "macos_generation": run.generation.uuidString, "macos_session": boot]])
            .write(to: path.appendingPathComponent("owner.json"))
        XCTAssertEqual(chmod(path.appendingPathComponent("owner.json").path, 0o600), 0)
    }

    func testMacSlotsRequireMatchingDaemonBootRecord() throws {
        let root = try privateFixture()
        defer { try? FileManager.default.removeItem(at: root) }
        let current = MacHostBoot(host: UUID(), boot: UUID())
        let old = MacHostBoot(host: current.host, boot: UUID())
        let slots = slotFixture(directory: root.appendingPathComponent("journal"), session: current)
        try slots.initializeEmpty(roots: [root.path])
        let run = slotTestRun()
        let instance = try own(run, in: root, session: old)
        XCTAssertThrowsError(try slots.reserve(run, in: instance))
        try writeOwner(run, in: instance, session: current)
        try slots.reserve(run, in: instance)
        try writeOwner(run, in: instance, session: old)
        XCTAssertThrowsError(try slots.markStarted(run, in: instance))
        try writeOwner(run, in: instance, session: current)
        try slots.markStarted(run, in: instance)
    }

    func testLostJournalCannotOpenEmptySlotsWithTwoWritersAfterRestart() throws {
        let root = try privateFixture()
        defer { try? FileManager.default.removeItem(at: root) }
        let session = MacHostBoot(host: UUID(), boot: UUID())
        let journal = root.appendingPathComponent("journal")
        let slots = slotFixture(directory: journal, session: session)
        try slots.initializeEmpty(roots: [root.path])
        let runs = [slotTestRun(), slotTestRun()]
        let instances = try runs.map { try own($0, in: root, session: session) }
        for (run, instance) in zip(runs, instances) {
            try slots.reserve(run, in: instance)
            try slots.markStarted(run, in: instance)
        }
        try FileManager.default.removeItem(at: journal)
        // The helper and daemon have been reconstructed. Writers in the
        // virtualization service may survive their last control process.
        let restarted = slotFixture(directory: journal, session: session)
        XCTAssertThrowsError(try restarted.initializeEmpty(roots: [])) {
            XCTAssertEqual(($0 as? MacSlotProvisioningBlocked)?.evidence, instances.map(\.path).sorted())
        }
        XCTAssertThrowsError(try restarted.reserve(slotTestRun(), in: root))
        // With the anchor unavailable too, owner inventory and live process
        // enumeration each independently prevent an unsafe provision.
        try FileManager.default.removeItem(at: journal.appendingPathExtension("ownership"))
        XCTAssertThrowsError(try restarted.initializeEmpty(roots: [root.path])) {
            XCTAssertEqual(($0 as? MacSlotProvisioningBlocked)?.evidence, instances.map(\.path).sorted())
        }
        let census = slotFixture(directory: journal, session: session, liveProcesses: { ["fixture writer PID 123"] })
        XCTAssertThrowsError(try census.initializeEmpty(roots: [])) {
            XCTAssertEqual(($0 as? MacSlotProvisioningBlocked)?.evidence, ["fixture writer PID 123"])
        }
        for (run, instance) in zip(runs, instances) {
            try restarted.attestStopped(run, in: instance, reason: "fixture writer verified quiescent")
        }
        try restarted.initializeEmpty(roots: [root.path])
    }

    func testRestoredOlderJournalRefusesThirdWriterAfterRestart() throws {
        let root = try privateFixture()
        defer { try? FileManager.default.removeItem(at: root) }
        let session = MacHostBoot(host: UUID(), boot: UUID())
        let journal = root.appendingPathComponent("journal")
        let slots = slotFixture(directory: journal, session: session)
        try slots.initializeEmpty(roots: [root.path])
        let path = journal.appendingPathComponent("slots.json")
        let empty = try Data(contentsOf: path)
        for run in [slotTestRun(), slotTestRun()] {
            let instance = try own(run, in: root, session: session)
            try slots.reserve(run, in: instance)
            try slots.markStarted(run, in: instance)
        }
        try empty.write(to: path)
        let restarted = slotFixture(directory: journal, session: session)
        let third = slotTestRun()
        let instance = try own(third, in: root, session: session)
        XCTAssertThrowsError(try restarted.reserve(third, in: instance)) {
            XCTAssertEqual($0 as? ConfigurationError, .slotJournalUnavailable)
        }
    }

    func testRestoringBothSlotFilesHoldsWithEitherOneOrTwoLiveWriters() throws {
        for stopSecond in [false, true] {
            let root = try privateFixture()
            defer { try? FileManager.default.removeItem(at: root) }
            let session = MacHostBoot(host: UUID(), boot: UUID())
            let journal = root.appendingPathComponent("journal")
            let files = [journal.appendingPathComponent("slots.json"),
                         journal.appendingPathExtension("ownership").appendingPathComponent("owners.json")]
            let empty = try {
                let slots = slotFixture(directory: journal, session: session)
                try slots.initializeEmpty(roots: [root.path])
                return try files.map { try Data(contentsOf: $0) }
            }()
            let first = slotTestRun(), second = slotTestRun(), candidate = slotTestRun()
            let a = try own(first, in: root, session: session)
            let b = try own(second, in: root, session: session)
            let c = try own(candidate, in: root, session: session)
            let firstLease = try MacSlotLease(in: a, create: true)
            let secondLease = stopSecond ? nil : try MacSlotLease(in: b, create: true)
            try {
                let slots = slotFixture(directory: journal, session: session)
                try slots.reserve(first, in: a)
                try slots.markStarted(first, in: a)
                try slots.reserve(second, in: b)
                try slots.markStarted(second, in: b)
                if stopSecond {
                    try persistFrameworkStopProof(second.generation, in: b)
                    try slots.reconcile(second)
                }
            }()
            let otherBoot = UUID().uuidString
            let foreign = try files.map { file in
                var snapshot = try XCTUnwrap(JSONSerialization.jsonObject(with: Data(contentsOf: file)) as? [String: Any])
                snapshot["boot"] = otherBoot
                return try json(snapshot)
            }
            // Restore both files, then create a fresh helper-side slot manager.
            // A sequence collision from a different boot is also refused.
            let reopened = slotFixture(directory: journal, session: session)
            try withExtendedLifetime((firstLease, secondLease)) {
                for snapshots in [empty, foreign] {
                    for (file, bytes) in zip(files, snapshots) { try bytes.write(to: file) }
                    XCTAssertThrowsError(try reopened.reserve(candidate, in: c)) {
                        XCTAssertEqual($0 as? ConfigurationError, .slotJournalUnavailable)
                    }
                }
            }
        }
    }

    private func reserveAfterWatermarkLoss(
        census: @escaping @Sendable () throws -> [String],
        liveWriters: Bool
    ) throws {
        let root = try privateFixture()
        defer { try? FileManager.default.removeItem(at: root) }
        let old = MacHostBoot(host: UUID(), boot: UUID())
        let current = MacHostBoot(host: old.host, boot: UUID())
        let journal = root.appendingPathComponent("journal")
        let older = slotFixture(directory: journal, session: old)
        try older.initializeEmpty(roots: [root.path])
        let paths = [journal.appendingPathComponent("slots.json"),
                     journal.appendingPathExtension("ownership").appendingPathComponent("owners.json")]
        let snapshots = try paths.map { try Data(contentsOf: $0) }
        let writer = slotFixture(directory: journal, session: current)
        var leases = [MacSlotLease]()
        if liveWriters {
            for run in [slotTestRun(), slotTestRun()] {
                let instance = try own(run, in: root, session: current)
                leases.append(try MacSlotLease(in: instance, create: true))
                try writer.reserve(run, in: instance)
                try writer.markStarted(run, in: instance)
            }
            XCTAssertEqual(shm_unlink(writer.watermark), 0)
        }
        for (path, snapshot) in zip(paths, snapshots) { try snapshot.write(to: path) }
        let reopened = slotFixture(directory: journal, session: current, liveProcesses: census)
        let candidate = slotTestRun()
        let instance = try own(candidate, in: root, session: current)
        try withExtendedLifetime(leases) {
            do {
                try reopened.reserve(candidate, in: instance)
            } catch {
                XCTAssertEqual(try paths.map { try Data(contentsOf: $0) }, snapshots)
                throw error
            }
            try reopened.markStarted(candidate, in: instance)
        }
    }

    func testLostWatermarkAndOlderBootFilesRefuseWithTwoWriters() throws {
        XCTAssertThrowsError(try reserveAfterWatermarkLoss(
            census: { ["first fixture writer", "second fixture writer"] }, liveWriters: true
        )) { XCTAssertEqual($0 as? ConfigurationError, .slotJournalUnavailable) }
    }

    func testNewBootAndEmptyWriterCensusAllowFreshWatermark() throws {
        try reserveAfterWatermarkLoss(census: { [] }, liveWriters: false)
    }

    func testFreshWatermarkRefusesUnavailableWriterCensus() throws {
        XCTAssertThrowsError(try reserveAfterWatermarkLoss(
            census: { throw POSIXError(.EPERM) }, liveWriters: false
        )) { XCTAssertEqual($0 as? ConfigurationError, .slotJournalUnavailable) }
    }

    func testWatermarkRefusesMismatchedJournalIdentityAtMatchingSequence() throws {
        let root = try privateFixture()
        defer { try? FileManager.default.removeItem(at: root) }
        let session = MacHostBoot(host: UUID(), boot: UUID())
        let journal = root.appendingPathComponent("journal")
        let slots = slotFixture(directory: journal, session: session)
        try slots.initializeEmpty(roots: [root.path])
        let run = slotTestRun()
        let instance = try own(run, in: root, session: session)
        try slots.reserve(run, in: instance)
        try slots.markStarted(run, in: instance)
        let replacement = UUID().uuidString
        for file in [journal.appendingPathComponent("slots.json"),
                     journal.appendingPathExtension("ownership").appendingPathComponent("owners.json")] {
            var snapshot = try XCTUnwrap(JSONSerialization.jsonObject(with: Data(contentsOf: file)) as? [String: Any])
            snapshot["journalID"] = replacement
            try json(snapshot).write(to: file)
        }
        // This would be a no-op on a valid journal; no commit is needed to
        // detect the mismatch.
        XCTAssertThrowsError(try slots.markStarted(run, in: instance)) {
            XCTAssertEqual($0 as? ConfigurationError, .slotJournalUnavailable)
        }
    }

    func testLegacyWatermarkNeedsExplicitProvisioning() throws {
        let root = try privateFixture()
        defer { try? FileManager.default.removeItem(at: root) }
        let session = MacHostBoot(host: UUID(), boot: UUID())
        let journal = root.appendingPathComponent("journal")
        let slots = slotFixture(directory: journal, session: session)
        try slots.initializeEmpty(roots: [root.path])
        let owners = journal.appendingPathExtension("ownership").appendingPathComponent("owners.json")
        let active = journal.appendingPathComponent("slots.json")
        var snapshot = try XCTUnwrap(JSONSerialization.jsonObject(with: Data(contentsOf: owners)) as? [String: Any])
        snapshot.removeValue(forKey: "journalID")
        try json(snapshot).write(to: owners)
        try json(snapshot).write(to: active)
        XCTAssertEqual(shm_unlink(slots.watermark), 0)
        let view = try XCTUnwrap(cnv_slot_open(slots.watermark))
        // Legacy stored just the sequence at the start of the mapping.
        UnsafeMutableRawPointer(view).storeBytes(of: UInt64(1), as: UInt64.self)
        cnv_slot_close(view)
        let run = slotTestRun()
        let instance = try own(run, in: root, session: session)
        XCTAssertThrowsError(try slots.reserve(run, in: instance)) {
            XCTAssertEqual($0 as? ConfigurationError, .slotJournalUnavailable)
        }
        try FileManager.default.removeItem(at: active)
        // The candidate has not started. Register it only after provisioning
        // has checked the old inventory and the empty live census.
        try FileManager.default.removeItem(at: instance)
        try slots.initializeEmpty(roots: [root.path])
        try slots.reserve(run, in: own(run, in: root, session: session))
    }

    func testRebootProofRequiresTheAnchoredOwnerSession() throws {
        let root = try privateFixture()
        defer { try? FileManager.default.removeItem(at: root) }
        let recorded = MacHostBoot(host: UUID(), boot: UUID())
        let current = MacHostBoot(host: recorded.host, boot: UUID())
        let journal = root.appendingPathComponent("journal")
        let initial = slotFixture(directory: journal, session: recorded)
        try initial.initializeEmpty(roots: [root.path])
        let instanceRun = slotTestRun()
        let instance = try own(instanceRun, in: root, session: recorded)
        try initial.reserve(instanceRun, in: instance)
        try initial.markStarted(instanceRun, in: instance)
        let reopened = slotFixture(directory: journal, session: current)
        let substituted = MacHostBoot(host: recorded.host, boot: UUID())
        try writeOwner(instanceRun, in: instance, session: substituted)
        XCTAssertThrowsError(try reopened.verifyReboot(instanceRun, in: instance))
        XCTAssertThrowsError(try reopened.reconcile(instanceRun))
        try writeOwner(instanceRun, in: instance, session: recorded)
        try reopened.verifyReboot(instanceRun, in: instance)
        try reopened.reconcile(instanceRun)
        let proof = try Data(contentsOf: instance.appendingPathComponent("framework-stopped.json"))
        XCTAssertEqual(try JSONDecoder().decode(UUID.self, from: proof), instanceRun.generation)
    }

    func testSlotLockContentionReturnsTheBoundedRefusal() throws {
        let root = try privateFixture()
        defer { try? FileManager.default.removeItem(at: root) }
        let session = MacHostBoot(host: UUID(), boot: UUID())
        let journal = root.appendingPathComponent("journal")
        let slots = slotFixture(directory: journal, session: session)
        try slots.initializeEmpty(roots: [root.path])
        let lock = open(journal.appendingPathExtension("ownership").appendingPathComponent("lock").path, O_RDONLY)
        XCTAssertGreaterThanOrEqual(lock, 0)
        defer { close(lock) }
        XCTAssertEqual(flock(lock, LOCK_EX | LOCK_NB), 0)
        let run = slotTestRun()
        let instance = try own(run, in: root, session: session)
        let start = continuousNanoseconds()
        XCTAssertThrowsError(try slots.reserve(run, in: instance)) {
            XCTAssertEqual($0 as? ConfigurationError, .slotJournalUnavailable)
        }
        XCTAssertGreaterThanOrEqual(continuousNanoseconds() - start, MacGuestSlots.lockBudget)
        XCTAssertEqual(flock(lock, LOCK_UN), 0)
        try slots.reserve(run, in: instance)
    }

    func testReconcileFinishesInterruptedAttestationPublication() throws {
        let root = try privateFixture()
        defer { try? FileManager.default.removeItem(at: root) }
        let session = MacHostBoot(host: UUID(), boot: UUID())
        let journal = root.appendingPathComponent("journal")
        let slots = slotFixture(directory: journal, session: session)
        try slots.initializeEmpty(roots: [root.path])
        let first = slotTestRun(), second = slotTestRun(), third = slotTestRun()
        let firstPath = try own(first, in: root, session: session)
        try slots.reserve(first, in: firstPath)
        try slots.markStarted(first, in: firstPath)
        try slots.reserve(second, in: own(second, in: root, session: session))
        try persistVMReceipt(MacOperatorStop(run: first, session: session, reason: "fixture inspection"),
                             named: "macos-operator-stop.json", in: firstPath)
        let restarted = slotFixture(directory: journal, session: session)
        try restarted.reconcile(first)
        try restarted.reserve(third, in: own(third, in: root, session: session))
    }

    @MainActor func testInstallerCallbackWaitsForLaterFrameworkStop() async throws {
        let operation = MacInstallerOperation()
        let installer = ProtocolInstaller(started: expectation(description: "installer started"))
        let waiting = expectation(description: "success callback received before halt")
        let earlyEvent = expectation(description: "early delegate event checked")
        var stopped = false
        var checks = 0
        var returned = false
        let observation = MacInstallStopWait {
            checks += 1
            if checks == 2 { earlyEvent.fulfill() }
            return stopped
        }
        let task = Task {
            try await operation.run(installer) {
                waiting.fulfill()
                return await observation.wait(for: .seconds(5))
            }
            returned = true
        }
        await fulfillment(of: [installer.started], timeout: 2)
        try XCTUnwrap(installer.completion)(.success(()))
        await fulfillment(of: [waiting], timeout: 2)
        XCTAssertFalse(returned)
        observation.changed.yield(())
        await fulfillment(of: [earlyEvent], timeout: 2)
        XCTAssertFalse(returned)
        stopped = true
        observation.changed.yield(())
        try await task.value
        XCTAssertTrue(returned)
    }

    @MainActor func testInstallerCallbackWithoutStopKeepsOutcomeUnknown() async throws {
        let installer = ProtocolInstaller(started: expectation(description: "installer started"))
        let observation = MacInstallStopWait { false }
        let task = Task {
            try await MacInstallerOperation().run(installer) { await observation.wait(for: .zero) }
        }
        await fulfillment(of: [installer.started], timeout: 2)
        try XCTUnwrap(installer.completion)(.success(()))
        do { try await task.value; XCTFail("installer completed without a proved halt") }
        catch { XCTAssertEqual(error as? PolicyError, .installOutcomeUnavailable) }
    }

    #if arch(arm64)
    @MainActor func testPriorUncertainMacInstallHoldsItsMedia() async throws {
        let directory = try privateFixture()
        defer { try? FileManager.default.removeItem(at: directory) }
        let disk = directory.appendingPathComponent("disk.raw")
        let contents = Data("possibly installed disk".utf8)
        try contents.write(to: disk)
        let prior = slotTestRun()
        let run = Reference(instance: prior.instance, generation: UUID())
        let owner = try JSONSerialization.jsonObject(with: JSONEncoder().encode(prior.instance))
        let platform = directory.appendingPathComponent("mac-platform.json")
        let attempt = directory.appendingPathComponent("mac-install-\(prior.generation.uuidString).json")
        try json(["instance": owner, "hardware": "", "identifier": ""]).write(to: platform)
        try json(["generation": prior.generation.uuidString, "state": "installing"]).write(to: attempt)
        for file in [platform, attempt] { XCTAssertEqual(chmod(file.path, 0o600), 0) }
        let spec = try JSONDecoder().decode(Spec.self, from: json(macSpec()))
        do {
            _ = try await MacGuestMaterial.prepare(spec, in: directory, run: run)
            XCTFail("another install could overwrite uncertain media")
        } catch { XCTAssertEqual(error as? PolicyError, .installOutcomeUnavailable) }
        XCTAssertEqual(try Data(contentsOf: disk), contents)
    }
    #endif

    @MainActor func testNativeInstallerCancellationCancelsProgress() async throws {
        let native = ProtocolGuest()
        let guest: any Guest = native
        XCTAssertFalse(native.installOperation.cancel())
        let installer = ProtocolInstaller(started: expectation(description: "framework installation started"))
        let task = Task { try await native.installOperation.run(installer, waitForStop: { true }) }
        await fulfillment(of: [installer.started], timeout: 2)
        guest.cancelInstallation()
        XCTAssertTrue(installer.progress.isCancelled)
        try XCTUnwrap(installer.completion)(.success(()))
        try await task.value
        XCTAssertFalse(native.installOperation.cancel())
    }
}

#if arch(arm64)
extension ProtocolTests {
    @MainActor func testRestoreInspectionUsesPinnedPrivateCopyAndRefusesWritableSource() async throws {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let mediaDir = root.appendingPathComponent("media")
        try FileManager.default.createDirectory(at: mediaDir, withIntermediateDirectories: true)
        defer { try? FileManager.default.removeItem(at: root) }
        let source = mediaDir.appendingPathComponent("restore.ipsw")
        let data = Data("pinned fixture".utf8)
        try data.write(to: source)
        XCTAssertEqual(chmod(source.path, 0o600), 0)
        let media = Spec.RestoreBoot.Image(path: source.path, sha256: Array(SHA256.hash(data: data)))
        XCTAssertThrowsError(try openRestore(media)) { XCTAssertEqual($0 as? ConfigurationError, .restoreUnverified) }
        XCTAssertEqual(chmod(source.path, 0o400), 0)
        let (staged, inspected) = try await inspectStagedRestore(media, in: root) { staged in
            let moved = root.appendingPathComponent("moved")
            try FileManager.default.moveItem(at: mediaDir, to: moved)
            try FileManager.default.createDirectory(at: mediaDir, withIntermediateDirectories: false)
            try Data("substitution".utf8).write(to: source)
            return try Data(contentsOf: URL(fileURLWithPath: staged.path))
        }
        XCTAssertNotEqual(staged.path, source.path)
        XCTAssertEqual(inspected, data)
        XCTAssertEqual(try Data(contentsOf: URL(fileURLWithPath: staged.path)), data)
    }

    @MainActor func testInstallerRefusesSwapOfInspectedStageParentOrFile() async throws {
        let root = try privateFixture()
        defer { try? FileManager.default.removeItem(at: root) }
        let source = root.appendingPathComponent("source.ipsw")
        let bytes = Data("inspected image".utf8)
        try bytes.write(to: source)
        XCTAssertEqual(chmod(source.path, 0o400), 0)
        let media = Spec.RestoreBoot.Image(path: source.path, sha256: Array(SHA256.hash(data: bytes)))

        for replaceParent in [true, false] {
            let (staged, _) = try await inspectStagedRestore(media, in: root) { _ in () }
            let image = URL(fileURLWithPath: staged.path)
            let parent = image.deletingLastPathComponent()
            if replaceParent {
                try FileManager.default.moveItem(at: parent, to: root.appendingPathComponent("renamed"))
                try FileManager.default.createDirectory(at: parent, withIntermediateDirectories: false,
                                                        attributes: [.posixPermissions: 0o700])
            } else {
                try FileManager.default.moveItem(at: image, to: parent.appendingPathComponent("original"))
            }
            // Even byte-for-byte identical replacement cannot inherit inspection.
            try bytes.write(to: image)
            XCTAssertEqual(chmod(image.path, 0o400), 0)
            XCTAssertThrowsError(try staged.withVerifiedURL { _ in XCTFail("installer received a substituted URL") }) {
                XCTAssertEqual($0 as? ConfigurationError, .restoreUnverified)
            }
        }
        let publicParent = root.appendingPathComponent("public")
        try FileManager.default.createDirectory(at: publicParent, withIntermediateDirectories: false)
        XCTAssertEqual(chmod(publicParent.path, 0o777), 0)
        do {
            _ = try await inspectStagedRestore(media, in: publicParent) { _ in XCTFail("unsafe path inspected") }
            XCTFail("untrusted parent staged")
        } catch { XCTAssertEqual(error as? ConfigurationError, .restoreUnverified) }
    }

    @MainActor func testInstallerRefusesNewDirectoryHoldingTheOriginalInode() async throws {
        let root = try privateFixture()
        defer { try? FileManager.default.removeItem(at: root) }
        let source = root.appendingPathComponent("source.ipsw")
        let bytes = Data("same file".utf8)
        try bytes.write(to: source)
        XCTAssertEqual(chmod(source.path, 0o400), 0)
        let replacement = root.appendingPathComponent("replacement", isDirectory: true)
        XCTAssertEqual(mkdir(replacement.path, 0o700), 0)
        let media = Spec.RestoreBoot.Image(path: source.path, sha256: Array(SHA256.hash(data: bytes)))
        let (staged, _) = try await inspectStagedRestore(media, in: root, clone: { _, directory, name in
            // A second name for the original inode exists before its final
            // stamp is taken. Both names share timestamps, bytes and mode.
            let fd = openat(directory, name, O_WRONLY | O_CREAT | O_EXCL, 0o400)
            guard fd >= 0 else { return false }
            let file = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
            guard (try? file.write(contentsOf: bytes)) != nil else { return false }
            return linkat(directory, name, AT_FDCWD, replacement.appendingPathComponent(name).path, 0) == 0
        }) { _ in () }
        let parent = URL(fileURLWithPath: staged.path).deletingLastPathComponent()
        let original = root.appendingPathComponent("original")
        try FileManager.default.moveItem(at: parent, to: original)
        try FileManager.default.moveItem(at: replacement, to: parent)
        XCTAssertThrowsError(try staged.withVerifiedURL { _ in XCTFail("replaced parent reached installer") }) {
            XCTAssertEqual($0 as? ConfigurationError, .restoreUnverified)
        }
    }

    @MainActor func testCloneOnlyRefusalLeavesNoStageInPreflightOrConfigure() async throws {
        let root = try privateFixture()
        defer { try? FileManager.default.removeItem(at: root) }
        let image = root.appendingPathComponent("source.ipsw")
        let bytes = Data("small restore fixture".utf8)
        try bytes.write(to: image)
        XCTAssertEqual(chmod(image.path, 0o400), 0)
        var config = try macSpec()
        config["boot"] = ["MacOsRestore": ["restore": ["path": image.path, "sha256": Array(SHA256.hash(data: bytes)),
                                                       "staging_policy": "clone-only"]]]
        let spec = try JSONDecoder().decode(Spec.self, from: json(config))
        let media = try XCTUnwrap(spec.macOSRestore)
        XCTAssertEqual(media.stagingPolicy, .cloneOnly)
        let cloneDenied: RestoreClone = { _, _, _ in false }
        do {
            try await preflightMacGuest(spec, in: root, clone: cloneDenied)
            XCTFail("preflight fell back to copying")
        } catch { XCTAssertEqual(error as? ConfigurationError, .restoreCloneUnavailable) }
        do {
            _ = try await MacGuestMaterial.prepare(spec, in: root, run: slotTestRun(), clone: cloneDenied)
            XCTFail("configure fell back to copying")
        } catch { XCTAssertEqual(error as? ConfigurationError, .restoreCloneUnavailable) }
        XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: root.path), ["source.ipsw"])

        let copy = Spec.RestoreBoot.Image(path: media.path, sha256: media.sha256, staging_policy: .copyFallback)
        let (staged, readBack) = try await inspectStagedRestore(copy, in: root, clone: cloneDenied) {
            try Data(contentsOf: URL(fileURLWithPath: $0.path))
        }
        XCTAssertEqual(readBack, bytes)
        try staged.remove()
        XCTAssertEqual(try FileManager.default.contentsOfDirectory(atPath: root.path), ["source.ipsw"])
    }

    func testRestoreStagingPolicyProbeAdvertisesCloneOnly() throws {
        let products = Bundle(for: Self.self).bundleURL.deletingLastPathComponent()
        func probe(_ policy: String) throws -> Int32 {
            let process = Process()
            process.executableURL = products.appendingPathComponent("CanaveralVMHelper")
            process.arguments = ["--restore-staging-policy", policy]
            process.standardInput = FileHandle.nullDevice
            try process.run()
            process.waitUntilExit()
            return process.terminationStatus
        }
        XCTAssertEqual(try probe("clone-only"), 0)
        XCTAssertEqual(try probe("copy-fallback"), 0)
        XCTAssertNotEqual(try probe("unsupported"), 0)
    }

    @MainActor func testRestoreMetadataTimeoutRejectsLateCallback() async {
        let late = expectation(description: "framework callback arrived after timeout")
        do {
            let _: Int = try await boundedRestoreLookup(seconds: 0.01) { finish in
                DispatchQueue.global().asyncAfter(deadline: .now() + 0.1) {
                    finish(.success(42))
                    late.fulfill()
                }
            }
            XCTFail("late private restore metadata was accepted")
        } catch { XCTAssertEqual(error as? ConfigurationError, .restoreUnsupported) }
        await fulfillment(of: [late], timeout: 2)
    }
}
#endif
