@testable import CanaveralVMHelper
import CanaveralVMHelperCore
import Darwin
import Foundation
import XCTest

@MainActor private final class StillGuest: Guest {
    var state: GuestState = .configured
    var failPause = false
    var failStop = false
    func start() async throws { state = .running }
    func pause() async throws {
        if failPause { throw WireError.invalid }
        state = .paused
    }
    func resume() async throws { state = .running }
    func stop() async throws {
        if failStop { throw WireError.invalid }
        state = .stopped
    }
}

private final class ControlClock: @unchecked Sendable {
    private let lock = NSLock()
    private var time: UInt64 = 0

    func read() -> UInt64 { lock.withLock { time } }
    func advance(seconds: UInt64) { lock.withLock { time += seconds * 1_000_000_000 } }
}

private final class Counter: @unchecked Sendable {
    private let lock = NSLock()
    private var counts = [String: Int]()
    func bump(_ key: String) { lock.withLock { counts[key, default: 0] += 1 } }
    func count(_ key: String) -> Int { lock.withLock { counts[key, default: 0] } }
}

/// A private instance directory with both attach FIFOs, as the driver creates it.
private struct FIFOFixture {
    let root: URL
    let input: String
    let output: String
    let identities: [Rendezvous.FIFOIdentity]

    init() throws {
        root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false,
                                                attributes: [.posixPermissions: 0o700])
        input = root.appendingPathComponent("attach.in").path
        output = root.appendingPathComponent("attach.out").path
        guard mkfifo(input, 0o600) == 0, mkfifo(output, 0o600) == 0 else { throw POSIXError(.EIO) }
        identities = try [input, output].map { path in
            var info = stat()
            guard lstat(path, &info) == 0 else { throw POSIXError(.EIO) }
            return Rendezvous.FIFOIdentity(device: UInt64(bitPattern: Int64(info.st_dev)), inode: info.st_ino)
        }
    }

    func open() -> (Int32, Int32) {
        let flags = O_RDWR | O_NONBLOCK | O_CLOEXEC
        return (Darwin.open(input, flags), Darwin.open(output, flags))
    }

    func remove() { try? FileManager.default.removeItem(at: root) }
}

/// Write one frame to the helper's request FIFO and wait for the reply with
/// the same ID, as a driver does.
private func fifoExchange(input: Int32, output: Int32, frame: Data, id: UInt64) throws -> Data {
    let deadline = continuousNanoseconds() + 5_000_000_000
    var length = UInt32(frame.count).bigEndian
    let bytes = withUnsafeBytes(of: &length) { Data($0) } + frame
    let written = bytes.withUnsafeBytes { write(input, $0.baseAddress, $0.count) }
    guard written == bytes.count else { throw POSIXError(.EIO) }
    func read(_ count: Int) throws -> Data {
        var data = Data()
        while data.count < count {
            guard continuousNanoseconds() < deadline else { throw POSIXError(.ETIMEDOUT) }
            var descriptor = pollfd(fd: output, events: Int16(POLLIN), revents: 0)
            guard poll(&descriptor, 1, 50) > 0 else { continue }
            var chunk = [UInt8](repeating: 0, count: count - data.count)
            let got = Darwin.read(output, &chunk, chunk.count)
            if got > 0 { data.append(contentsOf: chunk[0..<got]) }
        }
        return data
    }
    while true {
        let count = try read(4).reduce(0) { ($0 << 8) | Int($1) }
        let bytes = try read(count)
        let reply = try XCTUnwrap(JSONSerialization.jsonObject(with: bytes) as? [String: Any])
        if (reply["id"] as? NSNumber)?.uint64Value == id { return bytes }
    }
}

/// An attach channel whose every step is scripted, so a test can place a
/// failure or an invalidation exactly: inside a request, or between two.
private final class ScriptedWire: ControlWire, @unchecked Sendable {
    enum Step {
        /// Deliver this frame. With `thenInvalid`, the wire becomes invalid
        /// right after the reply is written, before the loop checks it again.
        case frame(thenInvalid: Bool = false, ([Data]) throws -> Data)
        /// The frame stalls or is truncated; the FIFOs stay valid.
        case stall
        case failReply(Data)
        /// The FIFOs become invalid while the request is being read.
        case invalidate
    }

    private let lock = NSLock()
    private var steps: [Step]
    private var current: Step?
    private var isValid = true
    private var written: [Data] = []

    init(_ steps: [Step]) { self.steps = steps }

    var replies: [Data] { lock.withLock { written } }
    var valid: Bool { lock.withLock { isValid } }

    func request() throws -> Data {
        let (step, replies) = lock.withLock { () -> (Step?, [Data]) in
            current = steps.isEmpty ? nil : steps.removeFirst()
            return (current, written)
        }
        switch step {
        case .frame(_, let make): return try make(replies)
        case .stall: throw WireError.truncated
        case .failReply(let frame): return frame
        case .invalidate, nil:
            lock.withLock { isValid = false }
            throw WireError.truncated
        }
    }

    func reply(_ data: Data) throws {
        try lock.withLock {
            if case .failReply = current { throw WireError.truncated }
            written.append(data)
            if case .frame(true, _) = current { isValid = false }
        }
    }

    func drain() {}
}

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

    func testGarbledFIFOFrameCanBeFollowedByANewFrameAndReplacedFIFOIsRejected() throws {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false,
                                                attributes: [.posixPermissions: 0o700])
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

    func testFIFOFramesAreLimitedToPipeBuf() throws {
        XCTAssertEqual(fifoFrameLimit, Int(PIPE_BUF))
        XCTAssertEqual(fifoFrameLimit, 512)
        let fifos = try FIFOFixture()
        defer { fifos.remove() }
        let (inFD, outFD) = fifos.open()
        defer { close(inFD); close(outFD) }
        let wire = FIFOWire(input: inFD, output: outFD, identities: fifos.identities, directory: fifos.root)
        XCTAssertTrue(wire.valid)
        var buffer = [UInt8](repeating: 0, count: 2 * fifoFrameLimit)
        // A reply that fills the limit, prefix included, is written whole.
        try wire.reply(Data(repeating: 0x20, count: fifoFrameLimit - 4))
        XCTAssertEqual(read(outFD, &buffer, buffer.count), fifoFrameLimit)
        XCTAssertEqual(Array(buffer[0..<4]), [0, 0, 1, 0xFC])
        // One byte more is refused before anything is written.
        XCTAssertThrowsError(try wire.reply(Data(repeating: 0x20, count: fifoFrameLimit - 3)))
        XCTAssertEqual(read(outFD, &buffer, buffer.count), -1)
        XCTAssertEqual(errno, EAGAIN)
        // A request that fills the limit is read; a longer announced one is refused.
        func send(_ bytes: [UInt8]) {
            XCTAssertEqual(bytes.withUnsafeBytes { write(inFD, $0.baseAddress, $0.count) }, bytes.count)
        }
        send([0, 0, 1, 0xFC] + [UInt8](repeating: 0x20, count: fifoFrameLimit - 4))
        XCTAssertEqual(try wire.request().count, fifoFrameLimit - 4)
        send([0, 0, 1, 0xFD])
        XCTAssertThrowsError(try wire.request())
    }

    func testFIFOWireRefusesWiderPermissions() throws {
        let fifos = try FIFOFixture()
        defer { fifos.remove() }
        let (inFD, outFD) = fifos.open()
        defer { close(inFD); close(outFD) }
        let wire = FIFOWire(input: inFD, output: outFD, identities: fifos.identities, directory: fifos.root)
        XCTAssertTrue(Rendezvous.privateDirectory(fifos.root.path))
        XCTAssertTrue(wire.valid)
        // A FIFO the group may write is refused before use.
        XCTAssertEqual(chmod(fifos.output, 0o620), 0)
        XCTAssertFalse(wire.valid)
        XCTAssertThrowsError(try wire.reply(Data([1])))
        XCTAssertEqual(chmod(fifos.output, 0o600), 0)
        XCTAssertTrue(wire.valid)
        // So is a directory others may search.
        XCTAssertEqual(chmod(fifos.root.path, 0o701), 0)
        XCTAssertFalse(Rendezvous.privateDirectory(fifos.root.path))
        XCTAssertFalse(wire.valid)
        XCTAssertEqual(chmod(fifos.root.path, 0o700), 0)
        XCTAssertTrue(wire.valid)
        // A symbolic link is not the instance directory.
        let link = fifos.root.appendingPathComponent("link").path
        XCTAssertEqual(symlink(fifos.root.path, link), 0)
        XCTAssertFalse(Rendezvous.privateDirectory(link))
    }

    /// A launched helper that never received `configure` cannot have created
    /// a guest. The driver relies on this when it records a child that was
    /// killed and reaped before any request as never having run.
    @MainActor func testGuestIsCreatedOnlyByConfigure() async throws {
        let requests = try XCTUnwrap(fixture()["requests"])
        let fifos = try FIFOFixture()
        defer { fifos.remove() }
        let generation = try XCTUnwrap(UUID(uuidString: "00000000-0000-0000-0000-000000000004"))
        let service = Service(rendezvous: Rendezvous(generation: generation, ticket: UUID(), boot: UUID(),
                                                     grace_nanos: 0, fifos: []), directory: fifos.root)
        let counter = Counter()
        service.stageDisk = { _, _ in counter.bump("disk"); return FileHandle.nullDevice }
        service.makeGuest = { _, _, _ in counter.bump("guest"); return StillGuest() }
        let others = requests.filter { ($0["message"] as? [String: Any])?["kind"] as? String != "configure" }
        XCTAssertEqual(others.count, Request.Kind.allCases.count - 1)
        let configure = try XCTUnwrap(requests.first { ($0["message"] as? [String: Any])?["kind"] as? String == "configure" })
        for _ in 0..<2 {
            for request in others { _ = try await service.handle(json(request)) }
        }
        XCTAssertEqual(counter.count("disk"), 0)
        XCTAssertEqual(counter.count("guest"), 0)
        XCTAssertNil(service.supervisor)
        let reply = try await service.handle(json(configure))
        XCTAssertEqual(try json(JSONSerialization.jsonObject(with: reply)), try json(["id": 3, "message": ["kind": "ack"]]))
        XCTAssertEqual(counter.count("disk"), 1)
        XCTAssertEqual(counter.count("guest"), 1)
        XCTAssertNotNil(service.supervisor)
    }

    /// Drives the helper's FIFO request loop: every accepted attach issues a
    /// new session, and a request on the previous one is refused.
    @MainActor func testAcceptedAttachRevokesThePreviousFIFOSessionInTheRequestLoop() async throws {
        let requests = try XCTUnwrap(fixture()["requests"])
        let configure = try XCTUnwrap(requests[2]["message"] as? [String: Any])
        XCTAssertEqual(configure["kind"] as? String, "configure")
        let run = try XCTUnwrap((configure["body"] as? [String: Any])?["run"] as? [String: Any])
        let generation = try XCTUnwrap(UUID(uuidString: try XCTUnwrap(run["generation"] as? String)))
        let fifos = try FIFOFixture()
        defer { fifos.remove() }
        let first = UUID()
        let rendezvous = Rendezvous(generation: generation, ticket: first, boot: UUID(),
                                    grace_nanos: 5_000_000_000, fifos: fifos.identities)
        let record = fifos.root.appendingPathComponent("attach.json")
        try JSONEncoder().encode(rendezvous).write(to: record)
        let service = Service(rendezvous: rendezvous, directory: fifos.root)
        service.fence = FenceWatch(notice: {}, hardExit: {})
        service.stageDisk = { _, _ in FileHandle.nullDevice }
        service.makeGuest = { _, _, _ in StillGuest() }
        _ = try await service.handle(json(requests[0]))
        _ = try await service.handle(json(requests[2]))
        XCTAssertNotNil(service.supervisor)
        // Losing the launching parent opens the FIFO request loop.
        XCTAssertTrue(service.watchParent(getpid()))
        await service.parentDied(getpid())
        XCTAssertNotNil(service.fifoTask)

        let (inFD, outFD) = fifos.open()
        defer { close(inFD); close(outFD) }
        var next: UInt64 = 100
        func exchange(_ kind: String, session: String?, body: [String: Any]) async throws -> [String: Any] {
            next += 1
            var frame: [String: Any] = ["id": next, "message": ["kind": kind, "body": body]]
            if let session { frame["session"] = session }
            let bytes = try json(frame)
            let id = next
            let data = try await Task.detached { try fifoExchange(input: inFD, output: outFD, frame: bytes, id: id) }.value
            let reply = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
            return try XCTUnwrap(reply["message"] as? [String: Any])
        }
        func attach(_ ticket: UUID) async throws -> [String: Any] {
            try await exchange("attach", session: nil, body: [
                "run": run, "ticket": ticket.uuidString.lowercased(), "parent_pid": Int(getpid())
            ])
        }
        func session(_ reply: [String: Any]) throws -> String {
            XCTAssertEqual(reply["kind"] as? String, "attached")
            return try XCTUnwrap((reply["body"] as? [String: Any])?["session"] as? String)
        }
        func currentTicket() throws -> UUID {
            try JSONDecoder().decode(Rendezvous.self, from: Data(contentsOf: record)).ticket
        }
        let notOwned = ["kind": "error", "body": ["Refused": "instance_not_owned"]] as [String: Any]
        func XCTAssertReply(_ reply: [String: Any], _ expected: [String: Any], line: UInt = #line) throws {
            XCTAssertEqual(try json(reply), try json(expected), line: line)
        }
        let observe = ["run": run]

        // Detach rotated the launch ticket and published an owner-only file.
        try XCTAssertReply(await attach(first), notOwned)
        let permissions = try FileManager.default.attributesOfItem(atPath: record.path)[.posixPermissions] as? NSNumber
        XCTAssertEqual(permissions?.intValue, 0o600)
        let one = try session(await attach(currentTicket()))
        try XCTAssertReply(await exchange("hello", session: one, body: ["versions": [1]]),
                           ["kind": "hello", "body": ["version": 1]])
        let observedOne = try await exchange("observe", session: one, body: observe)
        XCTAssertEqual(observedOne["kind"] as? String, "observed")
        try XCTAssertReply(await exchange("observe", session: nil, body: observe), notOwned)
        // The launching parent's standard I/O channel has lost control too.
        let stdio = try await service.handle(json(["id": 7, "message": ["kind": "observe", "body": observe]]))
        try XCTAssertReply(try XCTUnwrap(JSONSerialization.jsonObject(with: stdio) as? [String: Any])["message"]
                           as? [String: Any] ?? [:], notOwned)

        // A second attach with the rotated ticket revokes the first session.
        let two = try session(await attach(currentTicket()))
        XCTAssertNotEqual(one, two)
        try XCTAssertReply(await exchange("observe", session: one, body: observe), notOwned)
        try XCTAssertReply(await exchange("hello", session: one, body: ["versions": [1]]), notOwned)
        try XCTAssertReply(await exchange("hello", session: two, body: ["versions": [1]]),
                           ["kind": "hello", "body": ["version": 1]])
        let observedTwo = try await exchange("observe", session: two, body: observe)
        XCTAssertEqual(observedTwo["kind"] as? String, "observed")
        // A used ticket cannot attach again.
        try XCTAssertReply(await attach(first), notOwned)

        // Replacing a FIFO ends the loop and detaches, wherever it lands.
        XCTAssertEqual(unlink(fifos.input), 0)
        await service.fifoTask?.value
        XCTAssertNil(service.session)
        XCTAssertNotNil(service.detachUntil)
    }

    /// A helper whose launching parent was lost and which a controller then
    /// attached over the FIFOs, with a running guest.
    @MainActor private func attachedHelper() async throws
        -> (service: Service, guest: StillGuest, session: String, run: [String: Any], root: URL) {
        let requests = try XCTUnwrap(fixture()["requests"])
        let configure = try XCTUnwrap(requests[2]["message"] as? [String: Any])
        let run = try XCTUnwrap((configure["body"] as? [String: Any])?["run"] as? [String: Any])
        let generation = try XCTUnwrap(UUID(uuidString: try XCTUnwrap(run["generation"] as? String)))
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false,
                                                attributes: [.posixPermissions: 0o700])
        // No FIFOs are recorded, so the helper's own FIFO loop ends at once
        // and the test drives the loop with a scripted wire instead.
        let service = Service(rendezvous: Rendezvous(generation: generation, ticket: UUID(), boot: UUID(),
                                                     grace_nanos: 5_000_000_000, fifos: []), directory: root)
        service.fence = FenceWatch(notice: {}, hardExit: {})
        let guest = StillGuest()
        service.stageDisk = { _, _ in FileHandle.nullDevice }
        service.makeGuest = { _, _, _ in guest }
        _ = try await service.handle(json(requests[0]))
        _ = try await service.handle(json(requests[2]))
        XCTAssertTrue(service.watchParent(getpid()))
        await service.parentDied(getpid())
        await service.fifoTask?.value
        let ticket = try Rendezvous.read(path: root.appendingPathComponent("attach.json").path).ticket
        let attached = try await service.handle(json(attachFrame(run: run, ticket: ticket, id: 50)), over: .fifo)
        let session = try XCTUnwrap(replyMessage(attached)["body"] as? [String: Any])["session"] as? String
        guest.state = .running
        XCTAssertNotNil(service.session)
        XCTAssertNil(service.detachUntil)
        return (service, guest, try XCTUnwrap(session), run, root)
    }

    private func attachFrame(run: [String: Any], ticket: UUID, id: Int) throws -> [String: Any] {
        ["id": id, "message": ["kind": "attach", "body": [
            "run": run, "ticket": ticket.uuidString.lowercased(), "parent_pid": Int(getpid())
        ]]]
    }

    private func replyMessage(_ data: Data) throws -> [String: Any] {
        let reply = try XCTUnwrap(JSONSerialization.jsonObject(with: data) as? [String: Any])
        return try XCTUnwrap(reply["message"] as? [String: Any])
    }

    private func hello(_ session: String, id: Int) throws -> Data {
        try json(["id": id, "session": session, "message": ["kind": "hello", "body": ["versions": [1]]]])
    }

    /// The controller is gone, the guest is paused and the grace period runs;
    /// when it ends unattached, the helper stops the guest.
    @MainActor private func assertDetached(_ service: Service, _ guest: StillGuest, line: UInt = #line) {
        XCTAssertNil(service.session, line: line)
        XCTAssertNotNil(service.detachUntil, line: line)
        XCTAssertEqual(guest.state, .paused, line: line)
        XCTAssertFalse(service.fence.permitsResume, line: line)
    }

    /// The FIFOs become invalid after a reply and before the loop checks
    /// them again. The loop ends through the same detach as a failed request.
    @MainActor func testFIFOInvalidatedBetweenRequestsDetachesTheController() async throws {
        let (service, guest, session, _, root) = try await attachedHelper()
        defer { try? FileManager.default.removeItem(at: root) }
        let wire = ScriptedWire([.frame(thenInvalid: true) { _ in try self.hello(session, id: 51) }])
        await serveFIFO(service, wire: wire)
        XCTAssertEqual(try wire.replies.map { try replyMessage($0)["kind"] as? String }, ["hello"])
        assertDetached(service, guest)
    }

    /// The FIFOs become invalid while a request is being read.
    @MainActor func testFIFOInvalidatedInsideARequestDetachesTheController() async throws {
        let (service, guest, session, _, root) = try await attachedHelper()
        defer { try? FileManager.default.removeItem(at: root) }
        let wire = ScriptedWire([.frame { _ in try self.hello(session, id: 51) }, .invalidate])
        await serveFIFO(service, wire: wire)
        XCTAssertEqual(wire.replies.count, 1)
        assertDetached(service, guest)
    }

    /// A malformed frame or a stalled one detaches the controller while the
    /// FIFOs stay valid. A controller with the current ticket attaches again
    /// within the grace period, and a request on a revoked session is refused
    /// without disturbing the controller that holds the current one.
    @MainActor func testPoisonedOrStalledFIFOFrameDetachesAndAReattachKeepsControl() async throws {
        let (service, guest, first, run, root) = try await attachedHelper()
        defer { try? FileManager.default.removeItem(at: root) }
        let record = root.appendingPathComponent("attach.json")
        let attach: (Int) throws -> Data = { id in
            let ticket = try JSONDecoder().decode(Rendezvous.self, from: Data(contentsOf: record)).ticket
            return try self.json(self.attachFrame(run: run, ticket: ticket, id: id))
        }
        let latest: ([Data]) throws -> String = { replies in
            let body = try self.replyMessage(try XCTUnwrap(replies.last))["body"] as? [String: Any]
            return try XCTUnwrap(body?["session"] as? String)
        }
        let wire = ScriptedWire([
            .frame { _ in Data("{".utf8) },
            .frame { _ in try attach(52) },
            .frame { _ in try self.hello(first, id: 53) },
            .frame { replies in try self.hello(latest(Array(replies.dropLast())), id: 54) },
            .stall,
            .frame(thenInvalid: true) { _ in try attach(55) },
        ])
        await serveFIFO(service, wire: wire)
        let messages = try wire.replies.map { try replyMessage($0) }
        XCTAssertEqual(messages.map { $0["kind"] as? String }, ["attached", "error", "hello", "attached"])
        XCTAssertEqual(try json(messages[1]), try json(["kind": "error", "body": ["Refused": "instance_not_owned"]]))
        assertDetached(service, guest)
    }

    @MainActor func testFIFOReplyWriteFailureDetachesTheController() async throws {
        let (service, guest, session, _, root) = try await attachedHelper()
        defer { try? FileManager.default.removeItem(at: root) }
        let wire = ScriptedWire([.failReply(try hello(session, id: 51)), .invalidate])
        await serveFIFO(service, wire: wire)
        XCTAssertTrue(wire.replies.isEmpty)
        assertDetached(service, guest)
    }

    @MainActor func testControlOwnershipTransitions() async throws {
        enum Phase: String { case unattached, unconfirmed, attached, grace, stopping, stopped }
        enum Event {
            case attach, replace, otherParent, replayTicket, hello, staleHello
            case advance(UInt64), parentLoss, stdioEOF, brokenFIFO, deadline, stop, failStop, failPause, recoverStop
        }
        let cases: [(String, [(Event, Phase)])] = [
            ("active same-parent attach and lost acknowledgement", [
                (.attach, .unconfirmed), (.hello, .attached), (.replace, .unconfirmed),
                (.staleHello, .unconfirmed), (.advance(4), .unconfirmed), (.advance(1), .grace),
                (.advance(5), .stopped)
            ]),
            ("paused guest needs an explicit resume after recovery", [
                (.parentLoss, .grace), (.replayTicket, .grace), (.otherParent, .unconfirmed),
                (.hello, .attached), (.advance(29), .attached), (.hello, .attached),
                (.advance(29), .attached), (.advance(1), .grace), (.advance(5), .stopped)
            ]),
            ("stdio EOF only closes the launch channel", [
                (.attach, .unconfirmed), (.stdioEOF, .unconfirmed), (.hello, .attached),
                (.otherParent, .attached), (.brokenFIFO, .grace), (.brokenFIFO, .grace),
                (.attach, .unconfirmed), (.hello, .attached), (.stop, .stopped)
            ]),
            ("stdio silence expires", [(.advance(29), .unattached), (.advance(1), .grace), (.advance(5), .stopped)]),
            ("stdio EOF with no receiver", [(.stdioEOF, .grace), (.advance(5), .stopped)]),
            ("pause failure fences", [(.failPause, .unattached), (.parentLoss, .stopped)]),
            ("framework stop needs positive proof", [
                (.attach, .unconfirmed), (.hello, .attached), (.failStop, .attached),
                (.deadline, .stopping), (.attach, .stopping), (.recoverStop, .stopped)
            ]),
        ]
        let requests = try XCTUnwrap(fixture()["requests"])
        let configure = try XCTUnwrap(requests[2]["message"] as? [String: Any])
        let run = try XCTUnwrap((configure["body"] as? [String: Any])?["run"] as? [String: Any])
        let generation = try XCTUnwrap(UUID(uuidString: try XCTUnwrap(run["generation"] as? String)))
        for (name, steps) in cases {
            let fixture = try FIFOFixture()
            defer { fixture.remove() }
            let clock = ControlClock()
            let rendezvous = Rendezvous(generation: generation, ticket: UUID(), boot: UUID(),
                                        grace_nanos: 5_000_000_000, fifos: [])
            let record = fixture.root.appendingPathComponent("attach.json")
            let service = Service(rendezvous: rendezvous, directory: fixture.root, now: clock.read)
            service.fence = FenceWatch(now: clock.read, notice: {}, hardExit: {})
            let guest = StillGuest()
            service.stageDisk = { _, _ in FileHandle.nullDevice }
            service.makeGuest = { _, _, _ in guest }
            try JSONEncoder().encode(rendezvous).write(to: record)
            XCTAssertTrue(service.watchParent(getpid()), name)
            _ = try await service.handle(json(requests[0]))
            _ = try await service.handle(json(requests[2]))
            guest.state = .running
            var latest: String?
            var superseded: String?
            for (event, expected) in steps {
                switch event {
                case .advance(let seconds):
                    clock.advance(seconds: seconds)
                    await service.tick()
                case .parentLoss:
                    await service.parentDied(getpid())
                case .stdioEOF:
                    await service.stdioEnded()
                case .brokenFIFO:
                    await service.rejectBrokenAttachment()
                case .hello, .staleHello:
                    let session: String?
                    if case .staleHello = event { session = superseded } else { session = latest }
                    _ = try await service.handle(hello(try XCTUnwrap(session), id: 25), over: .fifo)
                case .attach, .replace, .replayTicket, .otherParent:
                    let published = try Data(contentsOf: record)
                    var ticket = try JSONDecoder().decode(Rendezvous.self, from: published).ticket
                    if case .replayTicket = event {
                        // Replace the on-disk record with a copy carrying the
                        // old ticket. Only the helper's in-memory ticket counts.
                        try JSONEncoder().encode(rendezvous).write(to: record, options: .atomic)
                        ticket = rendezvous.ticket
                    }
                    var frame = try attachFrame(run: run, ticket: ticket, id: 26)
                    if case .otherParent = event {
                        var message = try XCTUnwrap(frame["message"] as? [String: Any])
                        var body = try XCTUnwrap(message["body"] as? [String: Any])
                        body["parent_pid"] = Int(getppid())
                        message["body"] = body
                        frame["message"] = message
                    }
                    let message = try replyMessage(await service.handle(json(frame), over: .fifo))
                    if let session = (message["body"] as? [String: Any])?["session"] as? String {
                        superseded = latest
                        latest = session
                    }
                    if case .replayTicket = event { try published.write(to: record, options: .atomic) }
                case .stop:
                    let frame: [String: Any] = ["id": 27, "session": try XCTUnwrap(latest),
                        "message": ["kind": "stop", "body": ["run": run]]]
                    _ = try await service.handle(json(frame), over: .fifo)
                case .deadline:
                    try service.supervisor?.arm(instant: clock.read(), epoch: 1)
                    await service.tick()
                case .failStop:
                    guest.failStop = true
                case .failPause:
                    guest.failPause = true
                case .recoverStop:
                    guest.failStop = false
                    await service.tick()
                }
                let actual: Phase = switch service.control {
                case .unattached: .unattached
                case .unconfirmed: .unconfirmed
                case .attached: .attached
                case .grace: .grace
                case .stopping: .stopping
                case .stopped: .stopped
                }
                XCTAssertEqual(actual, expected, "\(name): \(event)")
                if expected == .grace { assertDetached(service, guest) }
                let proof = fixture.root.appendingPathComponent("framework-stopped.json")
                XCTAssertEqual(FileManager.default.fileExists(atPath: proof.path), expected == .stopped, name)
            }
        }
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
