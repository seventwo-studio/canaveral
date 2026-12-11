@testable import CanaveralVMHelper
@testable import CanaveralVMHelperCore
import CanaveralVMSlotAnchor
import Darwin
import CryptoKit
import Foundation
import XCTest

@MainActor private final class StillGuest: Guest {
    var state: GuestState = .configured
    var pauseGate: CheckedContinuation<Void, Never>?
    var onPause: (() -> Void)?
    var failStop = false
    func start() async throws { state = .running }
    func pause() async throws {
        if let onPause {
            await withCheckedContinuation {
                pauseGate = $0
                onPause()
            }
        }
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

    @MainActor func testFutureRequestAndSpecAreUnknownWithoutClosingTheChannel() async throws {
        let run = UUID()
        let service = Service(rendezvous: Rendezvous(generation: run, ticket: UUID(), boot: UUID(),
                                                     fifos: []))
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
                                                     fifos: []), directory: fifos.root)
        let counter = Counter()
        service.stageDisk = { _, _ in counter.bump("disk"); return FileHandle.nullDevice }
        service.makeGuest = { _, _, _ in counter.bump("guest"); return StillGuest() }
        let others = requests.filter { ($0["message"] as? [String: Any])?["kind"] as? String != "configure" }
        // The unowned version 1 fixture excludes the version 2 install request.
        let kinds = others.compactMap { ($0["message"] as? [String: Any])?["kind"] as? String }
        XCTAssertEqual(Set(kinds), Set(Request.Kind.allCases.filter { $0 != .configure && $0 != .install }.map(\.rawValue)))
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

    /// A helper launched for one generation that wakes after a later launch
    /// replaced `attach.json` refuses that rendezvous, so it can never publish
    /// stop proof naming the later generation. The check runs through
    /// `Helper.launch`, the only way `main` obtains its service. The helper's
    /// own proof names its launch generation and its own process, under a
    /// file name for that generation, so it cannot replace another
    /// generation's proof.
    @MainActor func testHelperIsBoundToItsLaunchGeneration() async throws {
        let fifos = try FIFOFixture()
        defer { fifos.remove() }
        let record = fifos.root.appendingPathComponent("attach.json")
        let (launched, later) = (UUID(), UUID())
        let parent = String(getpid())
        func arguments(_ generation: UUID) -> [String] { ["helper", parent, generation.uuidString] }
        try JSONEncoder().encode(Rendezvous(generation: launched, ticket: UUID(), boot: UUID(),
                                            fifos: fifos.identities)).write(to: record)
        XCTAssertEqual(chmod(record.path, 0o600), 0)
        let started = try XCTUnwrap(Helper.launch(arguments: arguments(launched), directory: fifos.root))
        XCTAssertEqual(started.parent, getpid())
        XCTAssertEqual(started.service.launchGeneration, launched)

        try JSONEncoder().encode(Rendezvous(generation: later, ticket: UUID(), boot: UUID(),
                                            fifos: fifos.identities)).write(to: record)
        XCTAssertEqual(chmod(record.path, 0o600), 0)
        XCTAssertNil(Helper.launch(arguments: arguments(launched), directory: fifos.root))
        XCTAssertNotNil(Helper.launch(arguments: arguments(later), directory: fifos.root))
        XCTAssertNil(Helper.launch(arguments: ["helper", parent], directory: fifos.root))
        XCTAssertNil(Helper.launch(arguments: ["helper", "1", later.uuidString], directory: fifos.root))
        XCTAssertNil(Helper.launch(arguments: ["helper", parent, "not-a-generation"], directory: fifos.root))
        XCTAssertEqual(chmod(fifos.root.path, 0o750), 0)
        XCTAssertNil(Helper.launch(arguments: arguments(later), directory: fifos.root))
        XCTAssertEqual(chmod(fifos.root.path, 0o700), 0)

        // A later generation's proof is already published.
        let laterProof = fifos.root.appendingPathComponent(StopProof.fileName(for: later))
        let published = try JSONEncoder().encode(StopProof(generation: later.uuidString.lowercased(), helper_pid: 7))
        try published.write(to: laterProof)
        let service = started.service
        service.fence = FenceWatch(notice: {}, hardExit: {}, automatic: false)
        // Input ends before configuration: the helper holds no guest and exits with proof.
        await service.stdioEnded()
        XCTAssertTrue(service.terminal)
        let proof = try JSONDecoder().decode(StopProof.self, from: Data(contentsOf:
            fifos.root.appendingPathComponent("framework-stopped-\(launched.uuidString.lowercased()).json")))
        XCTAssertEqual(proof, StopProof(generation: launched.uuidString.lowercased(), helper_pid: getpid()))
        XCTAssertEqual(try Data(contentsOf: laterProof), published)
        XCTAssertFalse(FileManager.default.fileExists(atPath: fifos.root.appendingPathComponent(
            "framework-stopped.json").path))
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
                                    fifos: fifos.identities)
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
        XCTAssertEqual(service.control, .detached)
    }

    /// A helper whose launching parent was lost and which a controller then
    /// attached over the FIFOs, with a running guest.
    @MainActor private func attachedHelper(now: @escaping @Sendable () -> UInt64 = continuousNanoseconds) async throws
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
                                                     fifos: []), directory: root, now: now)
        service.fence = FenceWatch(now: now, notice: {}, hardExit: {}, automatic: false)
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

    @MainActor private func assertDetached(_ service: Service, _ guest: StillGuest, line: UInt = #line) {
        XCTAssertEqual(service.control, .detached, line: line)
        XCTAssertEqual(guest.state, .running, line: line)
        XCTAssertTrue(service.fence.permitsResume, line: line)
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
    /// without touching the guest. A request on a revoked session is refused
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

    @MainActor func testLongGuestOperationDoesNotExpireTheControlChannel() async throws {
        let clock = ControlClock()
        let (service, guest, session, run, root) = try await attachedHelper(now: clock.read)
        defer { try? FileManager.default.removeItem(at: root) }
        _ = try await service.handle(hello(session, id: 51), over: .fifo)
        let pausing = expectation(description: "Guest entered the framework operation")
        guest.onPause = { pausing.fulfill() }
        let request = try json(["id": 52, "session": session, "message": ["kind": "pause", "body": ["run": run]]])
        let operation = Task { @MainActor in try await service.handle(request, over: .fifo) }
        await fulfillment(of: [pausing], timeout: 2)
        clock.advance(seconds: 120)
        await service.tick()
        XCTAssertEqual(service.session?.uuidString.lowercased(), session)
        XCTAssertEqual(guest.state, .running)
        try XCTUnwrap(guest.pauseGate).resume()
        let reply = try await operation.value
        XCTAssertEqual(try replyMessage(reply)["kind"] as? String, "ack")

        clock.advance(seconds: 29)
        await service.tick()
        XCTAssertEqual(service.session?.uuidString.lowercased(), session)
        clock.advance(seconds: 1)
        await service.tick()
        XCTAssertEqual(service.control, .detached)
        XCTAssertEqual(guest.state, .paused)
    }

    @MainActor func testControlOwnershipTransitions() async throws {
        struct Scenario: Decodable {
            struct Step: Decodable {
                let event: String
                let phase: String
                let guest: String
                let reply: String?
                let seconds: UInt64?
                let rotated: Bool?
                let hardExits: Int?
            }
            let name: String
            let supervised: Bool
            let steps: [Step]
        }
        let root = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
        let table = root.appendingPathComponent("crates/canaveral-vm/tests/apple-control-transitions.json")
        let scenarios = try JSONDecoder().decode([Scenario].self, from: Data(contentsOf: table))
        let requests = try XCTUnwrap(fixture()["requests"])
        let configure = try XCTUnwrap(requests[2]["message"] as? [String: Any])
        let configuration = try XCTUnwrap(configure["body"] as? [String: Any])
        let run = try XCTUnwrap(configuration["run"] as? [String: Any])
        let generation = try XCTUnwrap(UUID(uuidString: try XCTUnwrap(run["generation"] as? String)))
        for scenario in scenarios {
            let fixture = try FIFOFixture()
            defer { fixture.remove() }
            let clock = ControlClock()
            let counters = Counter()
            let rendezvous = Rendezvous(generation: generation, ticket: UUID(), boot: UUID(), fifos: [])
            let record = fixture.root.appendingPathComponent("attach.json")
            let service = Service(rendezvous: rendezvous, directory: fixture.root, now: clock.read)
            service.fence = FenceWatch(now: clock.read, notice: {}, hardExit: { counters.bump("hardExit") },
                                       automatic: false)
            let guest = StillGuest()
            service.stageDisk = { _, _ in FileHandle.nullDevice }
            service.makeGuest = { _, _, _ in guest }
            try JSONEncoder().encode(rendezvous).write(to: record)
            XCTAssertEqual(chmod(record.path, 0o600), 0)
            XCTAssertTrue(service.watchParent(getpid()), scenario.name)
            _ = try await service.handle(json(requests[0]))
            var body = configuration
            body["supervised"] = scenario.supervised
            _ = try await service.handle(json(["id": 2, "message": ["kind": "configure", "body": body]]))
            if !scenario.supervised {
                let start = try await service.handle(json(["id": 3, "message": ["kind": "start", "body": ["run": run]]]))
                XCTAssertEqual(try replyMessage(start)["kind"] as? String, "ack")
            }
            var latest: String?
            var superseded: String?
            var previousTicket = rendezvous.ticket
            for step in scenario.steps {
                let context = "\(scenario.name): \(step.event)"
                var response: Data?
                switch step.event {
                case "silence":
                    clock.advance(seconds: try XCTUnwrap(step.seconds))
                    service.fence.check()
                    await service.tick()
                case "parentLoss":
                    await service.parentDied(getpid())
                case "stdioEOF":
                    await service.stdioEnded()
                case "transportFailure":
                    await service.rejectBrokenAttachment()
                case "hello", "staleHello":
                    let session = step.event == "hello" ? latest : superseded
                    response = try await service.handle(hello(try XCTUnwrap(session), id: 25), over: .fifo)
                case "stdioHello":
                    response = try await service.handle(json(requests[0]))
                case "attach", "replace", "replay", "otherParent", "lateAttach":
                    if step.event == "lateAttach" { clock.advance(seconds: try XCTUnwrap(step.seconds)) }
                    let published = try Data(contentsOf: record)
                    let ticket = step.event == "replay" ? rendezvous.ticket : previousTicket
                    if step.event == "replay" {
                        // A substituted on-disk ticket cannot override the in-memory capability.
                        try JSONEncoder().encode(rendezvous).write(to: record, options: .atomic)
                    }
                    var frame = try attachFrame(run: run, ticket: ticket, id: 26)
                    if step.event == "otherParent" {
                        var message = try XCTUnwrap(frame["message"] as? [String: Any])
                        var body = try XCTUnwrap(message["body"] as? [String: Any])
                        body["parent_pid"] = Int(getppid())
                        message["body"] = body
                        frame["message"] = message
                    }
                    let reply = try await service.handle(json(frame), over: .fifo)
                    response = reply
                    if let session = (try replyMessage(reply)["body"] as? [String: Any])?["session"] as? String {
                        superseded = latest
                        latest = session
                    }
                    if step.event == "replay" { try published.write(to: record, options: .atomic) }
                case "arm", "pause", "start", "resume", "stop":
                    var body: [String: Any] = ["run": run]
                    if step.event == "arm" {
                        body["instant"] = ["secs": clock.read() / 1_000_000_000 + (try XCTUnwrap(step.seconds)), "nanos": 0]
                        body["epoch"] = 1
                    }
                    var frame: [String: Any] = ["id": 27, "message": ["kind": step.event, "body": body]]
                    if let session = service.session { frame["session"] = session.uuidString }
                    response = try await service.handle(json(frame), over: service.session == nil ? .standardIO : .fifo)
                case "failStop":
                    guest.failStop = true
                case "recoverStop":
                    guest.failStop = false
                    await service.tick()
                case "blockPublish":
                    XCTAssertEqual(chmod(fixture.root.path, 0o750), 0)
                case "restorePublish":
                    XCTAssertEqual(chmod(fixture.root.path, 0o700), 0)
                    clock.advance(seconds: try XCTUnwrap(step.seconds))
                    await service.tick()
                default:
                    XCTFail("Unknown transition event: \(step.event)")
                }
                let actual = switch service.control {
                case .launch: "launch"
                case .detached: "detached"
                case .unconfirmed: "unconfirmed"
                case .attached: "attached"
                case .stopping: "stopping"
                case .stopped: "stopped"
                }
                XCTAssertEqual(actual, step.phase, context)
                XCTAssertEqual(guest.state.rawValue, step.guest, context)
                let message = try response.map(replyMessage)
                XCTAssertEqual(message?["kind"] as? String, step.reply, context)
                if step.reply == "error" {
                    let failure = try XCTUnwrap(message?["body"] as? [String: String])
                    let expected = switch step.event {
                    case "stop": ["OutcomeUnknown": "cannot_verify_workload_stop"]
                    case "start": ["Refused": "instance_stop_is_in_progress"]
                    default: ["Refused": "instance_not_owned"]
                    }
                    XCTAssertEqual(failure, expected, context)
                }
                let ticket = try Rendezvous.read(path: record.path).ticket
                XCTAssertEqual(ticket != previousTicket, step.rotated ?? false, context)
                previousTicket = ticket
                XCTAssertEqual(counters.count("hardExit"), step.hardExits ?? 0, context)
                let proof = fixture.root.appendingPathComponent(StopProof.fileName(for: generation))
                XCTAssertEqual(FileManager.default.fileExists(atPath: proof.path), step.phase == "stopped", context)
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
    /// A configured protected helper over standard I/O, with an injected guest.
    @MainActor private func protectedHelper(directory: URL, fifos: [Rendezvous.FIFOIdentity] = [])
        throws -> (Service, StillGuest, [[String: Any]]) {
        let requests = try XCTUnwrap(fixture(version: 2)["requests"])
        let configure = try JSONDecoder().decode(Request.self, from: json(requests[2]))
        let generation = try XCTUnwrap(configure.message.body?.run?.generation)
        let service = Service(rendezvous: Rendezvous(generation: generation, ticket: UUID(), boot: UUID(),
                                                     fifos: fifos), directory: directory)
        service.fence = FenceWatch(notice: {}, hardExit: {}, automatic: false)
        let guest = StillGuest()
        service.stageDisk = { _, _ in FileHandle.nullDevice }
        service.makeGuest = { _, _, _ in guest }
        return (service, guest, requests)
    }

    @MainActor func testProtectedFramesRequireNegotiatedOwnership() async throws {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false,
                                                attributes: [.posixPermissions: 0o700])
        defer { try? FileManager.default.removeItem(at: root) }
        let (service, guest, requests) = try protectedHelper(directory: root)
        let generation = try XCTUnwrap(
            JSONDecoder().decode(Request.self, from: json(requests[2])).message.body?.run?.generation)
        func check(_ input: [String: Any], _ expected: Reply.Message.Body, line: UInt = #line) async throws {
            let actual = try await service.handle(json(input))
            let encoded = try Reply.frame(id: try XCTUnwrap((input["id"] as? NSNumber)?.uint64Value), expected)
            XCTAssertEqual(try json(JSONSerialization.jsonObject(with: actual)),
                           try json(JSONSerialization.jsonObject(with: encoded)), line: line)
        }
        // A version 1 session cannot configure a protected run.
        let oldHello = try XCTUnwrap(fixture()["requests"])[0]
        try await check(oldHello, .hello(.init(version: 1)))
        try await check(requests[2], .error(["Refused": "protected_helper_protocol_unsupported"]))
        XCTAssertNil(service.supervisor)
        try await check(requests[0], .hello(.init(version: 2)))
        var noOwner = requests[2]
        noOwner.removeValue(forKey: "owner")
        try await check(noOwner, .error(["Refused": "supervisor_token_required"]))
        var wrongOwner = requests[2]
        wrongOwner["owner"] = [UUID().uuidString, UUID().uuidString]
        try await check(wrongOwner, .error(["Refused": "supervisor_token_mismatch"]))
        XCTAssertNil(service.supervisor)
        try await check(requests[2], .ack)
        XCTAssertNotNil(service.supervisorVerifier)
        // Once protected, the helper no longer speaks version 1.
        try await check(oldHello, .unknown)
        try await check(requests[0], .hello(.init(version: 2)))
        var arm = requests[3]
        var armMessage = try XCTUnwrap(arm["message"] as? [String: Any])
        var armBody = try XCTUnwrap(armMessage["body"] as? [String: Any])
        let due = continuousNanoseconds() + 60_000_000_000
        armBody["instant"] = ["secs": due / 1_000_000_000, "nanos": due % 1_000_000_000]
        armMessage["body"] = armBody
        arm["message"] = armMessage
        arm.removeValue(forKey: "session")
        try await check(arm, .ack)
        arm["owner"] = [UUID().uuidString, UUID().uuidString]
        try await check(arm, .error(["Refused": "supervisor_token_mismatch"]))
        for index in 4...7 {
            var absent = requests[index]
            absent.removeValue(forKey: "owner")
            absent.removeValue(forKey: "session")
            try await check(absent, .error(["Refused": "supervisor_token_required"]))
        }
        XCTAssertEqual(guest.state, .configured)
        // Ordinary start never runs a protected guest; resume after arm does.
        try await check(requests[4], .error(["Refused": "deadline_required"]))
        try await check(requests[6], .ack)
        XCTAssertEqual(guest.state, .running)
        var observe = requests[8]
        observe.removeValue(forKey: "session")
        try await check(observe, .observed(.init(state: "running", generation: generation.uuidString.lowercased())))
    }

    /// A refused protected attach changes nothing: control stays detached,
    /// the published ticket stays valid and no session is issued. The
    /// supervisor's attach then succeeds with the same ticket.
    @MainActor func testRefusedProtectedAttachKeepsControlTicketAndSession() async throws {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: false,
                                                attributes: [.posixPermissions: 0o700])
        defer { try? FileManager.default.removeItem(at: root) }
        let (service, guest, requests) = try protectedHelper(directory: root)
        _ = try await service.handle(json(requests[0]))
        let configured = try await service.handle(json(requests[2]))
        XCTAssertEqual(try replyMessage(configured)["kind"] as? String, "ack")
        guest.state = .running
        XCTAssertTrue(service.watchParent(getpid()))
        await service.parentDied(getpid())
        await service.fifoTask?.value
        XCTAssertEqual(service.control, .detached)
        let record = root.appendingPathComponent("attach.json")
        let ticket = try Rendezvous.read(path: record.path).ticket
        let configure = try XCTUnwrap(requests[2]["message"] as? [String: Any])
        let run = try XCTUnwrap((configure["body"] as? [String: Any])?["run"] as? [String: Any])
        let valid = try attachFrame(run: run, ticket: ticket, id: 60)
        let owner = try XCTUnwrap(requests[1]["owner"])
        for (token, code) in [(nil, "supervisor_token_required"),
                              ([UUID().uuidString, UUID().uuidString] as Any?, "supervisor_token_mismatch")] {
            var refused = valid
            refused["owner"] = token
            let reply = try replyMessage(await service.handle(json(refused), over: .fifo))
            XCTAssertEqual(try json(reply), try json(["kind": "error", "body": ["Refused": code]]))
            XCTAssertEqual(service.control, .detached)
            XCTAssertNil(service.session)
            XCTAssertEqual(try Rendezvous.read(path: record.path).ticket, ticket)
            XCTAssertEqual(guest.state, .running)
        }
        var accepted = valid
        accepted["owner"] = owner
        let attached = try replyMessage(await service.handle(json(accepted), over: .fifo))
        XCTAssertEqual(attached["kind"] as? String, "attached")
        let session = try XCTUnwrap((attached["body"] as? [String: Any])?["session"] as? String)
        XCTAssertNotEqual(try Rendezvous.read(path: record.path).ticket, ticket)
        // The supervisor confirms the session with a version 2 hello.
        let hello = try json(["id": 61, "session": session, "message": ["kind": "hello", "body": ["versions": [2, 1]]]])
        let confirmed = try await service.handle(hello, over: .fifo)
        XCTAssertEqual(try json(replyMessage(confirmed)), try json(["kind": "hello", "body": ["version": 2]]))
        XCTAssertEqual(service.control, .attached(try XCTUnwrap(UUID(uuidString: session))))

        // While attached, a same-parent attach without the token cannot
        // revoke the supervisor's session.
        let current = try Rendezvous.read(path: record.path).ticket
        let stolen = try await service.handle(json(attachFrame(run: run, ticket: current, id: 62)), over: .fifo)
        XCTAssertEqual(try json(replyMessage(stolen)),
                       try json(["kind": "error", "body": ["Refused": "supervisor_token_required"]]))
        XCTAssertEqual(service.control, .attached(try XCTUnwrap(UUID(uuidString: session))))
        XCTAssertEqual(try Rendezvous.read(path: record.path).ticket, current)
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
            rendezvous: Rendezvous(generation: run.generation, ticket: UUID(), boot: UUID(), fifos: []),
            directory: instance, macSlots: slots, makeMacGuest: { _, _, _ in ProtocolGuest() }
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
        XCTAssertTrue(FileManager.default.fileExists(atPath: instance.appendingPathComponent(StopProof.fileName(for: run.generation)).path))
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
        try persistMacRecoveryStopProof(live, in: liveDirectory)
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
        XCTAssertEqual(try JSONDecoder().decode(Reference.self, from: Data(contentsOf: abandonedPath.appendingPathComponent(macRecoveryProofName(abandoned.generation)))),
                       abandoned)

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

    func testSlotProvisioningRecognizesInterruptedLaunchWrites() throws {
        for ownerFirst in [true, false] {
            for firstLaunch in [true, false] {
                let root = try privateFixture()
                defer { try? FileManager.default.removeItem(at: root) }
                let session = MacHostBoot(host: UUID(), boot: UUID())
                let slots = slotFixture(directory: root.appendingPathComponent("journal"), session: session)
                let prior = slotTestRun()
                let current = Reference(instance: prior.instance, generation: UUID())
                let instance = try own(prior, in: root, session: session)
                let ownerURL = instance.appendingPathComponent("owner.json")
                let runURL = instance.appendingPathComponent("run.json")
                let ownerInstance = try JSONSerialization.jsonObject(with: JSONEncoder().encode(prior.instance))
                var owner: [String: Any] = ["instance": ownerInstance, "spec": try macSpec()]
                if ownerFirst {
                    owner["macos_generation"] = current.generation.uuidString
                    owner["macos_launch"] = firstLaunch ? [:] : ["previous_generation": prior.generation.uuidString]
                } else if !firstLaunch {
                    owner["macos_generation"] = prior.generation.uuidString
                }
                try json(["protected_owner_v1": owner]).write(to: ownerURL)
                func writeRun(_ reference: Reference, state: String, stopped: Bool) throws {
                    let value = try JSONSerialization.jsonObject(with: JSONEncoder().encode(reference))
                    try json(["reference": value, "supervised": true, "macos": true,
                              "state": state, "framework_stop_confirmed": stopped]).write(to: runURL)
                    XCTAssertEqual(chmod(runURL.path, 0o600), 0)
                }
                if ownerFirst && !firstLaunch {
                    try writeRun(prior, state: "stopped", stopped: false)
                    XCTAssertThrowsError(try slots.initializeEmpty(roots: [root.path]))
                    try writeRun(prior, state: "stopped", stopped: true)
                } else if !ownerFirst {
                    try writeRun(current, state: "running", stopped: false)
                    XCTAssertThrowsError(try slots.initializeEmpty(roots: [root.path]))
                    try writeRun(current, state: "launch_unknown", stopped: false)
                }
                try slots.initializeEmpty(roots: [root.path])
            }
        }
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
                    try persistMacRecoveryStopProof(second, in: b)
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
        let proof = try Data(contentsOf: instance.appendingPathComponent(macRecoveryProofName(instanceRun.generation)))
        XCTAssertEqual(try JSONDecoder().decode(Reference.self, from: proof), instanceRun)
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

    func testPreflightRemovesOnlyAbandonedPrivateRestoreStages() throws {
        let root = try privateFixture()
        defer { try? FileManager.default.removeItem(at: root) }
        let manager = FileManager.default
        let now = Date()
        let old = now.addingTimeInterval(-600)
        func stage(_ name: String = ".restore-\(UUID().uuidString)", age: Date) throws -> URL {
            let directory = root.appendingPathComponent(name)
            try manager.createDirectory(at: directory, withIntermediateDirectories: false,
                                        attributes: [.posixPermissions: 0o700])
            try Data([1]).write(to: directory.appendingPathComponent("restore.ipsw"))
            try manager.setAttributes([.modificationDate: age], ofItemAtPath: directory.path)
            return directory
        }
        let abandoned = try stage(age: old)
        let active = try stage(age: old)
        let recent = try stage(age: now)
        let other = try stage(".restore-unrelated", age: old)
        let alias = root.appendingPathComponent(".restore-\(UUID().uuidString)")
        try manager.createSymbolicLink(at: alias, withDestinationURL: other)
        let linkedImage = try stage(age: old)
        let file = linkedImage.appendingPathComponent("restore.ipsw")
        try manager.removeItem(at: file)
        try manager.createSymbolicLink(at: file, withDestinationURL: other.appendingPathComponent("restore.ipsw"))
        try manager.setAttributes([.modificationDate: old], ofItemAtPath: linkedImage.path)
        let lease = open(active.path, O_RDONLY | O_DIRECTORY | O_NOFOLLOW)
        XCTAssertGreaterThanOrEqual(lease, 0)
        defer { close(lease) }
        XCTAssertEqual(flock(lease, LOCK_EX | LOCK_NB), 0)
        try StagedMacRestore.removeAbandoned(in: root, now: now)
        XCTAssertFalse(manager.fileExists(atPath: abandoned.path))
        for retained in [active, recent, other, alias, linkedImage] {
            XCTAssertEqual(try Data(contentsOf: retained.appendingPathComponent("restore.ipsw")), Data([1]))
        }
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
        } catch { XCTAssertEqual(error as? ConfigurationError, .restoreTimedOut) }
        await fulfillment(of: [late], timeout: 2)
    }
}
#endif
