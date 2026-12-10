@testable import CanaveralVMHelper
import Darwin
import Foundation
import XCTest

final class ProtocolTests: XCTestCase {
    private func fixture() throws -> [String: [[String: Any]]] {
        let root = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        let url = root.appendingPathComponent("crates/canaveral-vm/tests/apple-protocol-v1.json")
        return try XCTUnwrap(JSONSerialization.jsonObject(with: Data(contentsOf: url)) as? [String: [[String: Any]]])
    }

    private func json(_ object: Any) throws -> Data {
        try JSONSerialization.data(withJSONObject: object, options: [.sortedKeys, .withoutEscapingSlashes])
    }

    @MainActor func testSharedWireFixtures() throws {
        let cases = try fixture()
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

    func testOnlyTheLiveFIFOParentCanAttachAgainOutsideTheGracePeriod() {
        func decide(lost: Bool, until: UInt64? = nil, now: UInt64 = 10, fifo: Bool = true,
                    watched: Int32? = 42, presented: Int32? = 42) -> AttachAdmission? {
            AttachAdmission.decide(parentLost: lost, detachUntil: until, now: now, attachedOverFIFO: fifo,
                                   watchedPID: watched, presentedPID: presented)
        }
        // After parent loss, any parent may attach until the grace period ends.
        XCTAssertEqual(decide(lost: true, until: 11, presented: 7), .afterParentLoss)
        XCTAssertNil(decide(lost: true, until: 10, presented: 42))
        XCTAssertNil(decide(lost: true, until: nil, presented: 42))
        // A live parent attached over the FIFOs may attach again after its side
        // invalidated the channel, for example after a lost acknowledgement.
        XCTAssertEqual(decide(lost: false), .sameParent)
        XCTAssertNil(decide(lost: false, presented: 7))
        XCTAssertNil(decide(lost: false, presented: nil))
        XCTAssertNil(decide(lost: false, watched: nil))
        // The launching parent on standard I/O never attaches over the FIFOs.
        XCTAssertNil(decide(lost: false, fifo: false))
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
