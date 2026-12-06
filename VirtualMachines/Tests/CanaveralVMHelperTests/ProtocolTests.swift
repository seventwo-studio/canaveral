@testable import CanaveralVMHelper
@testable import CanaveralVMHelperCore
import Darwin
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
        XCTAssertEqual(Set(requestKinds), Set(Request.Kind.allCases))
        XCTAssertEqual(requestKinds.count, Request.Kind.allCases.count)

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

@MainActor private final class ProtocolGuest: Guest {
    var state: GuestState = .configured
    func start() async throws { state = .running }
    func pause() async throws { state = .paused }
    func resume() async throws { state = .running }
    func stop() async throws { state = .stopped }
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
