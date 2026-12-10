import CanaveralVMHelperCore
import Darwin
import Foundation

struct Reference: Codable, Equatable {
    struct Instance: Codable, Equatable {
        let id: UUID
        let installation: UUID
        let ownership: UUID
    }
    let instance: Instance
    let generation: UUID
}

struct Request: Codable {
    let id: UInt64
    /// The session from the attach acknowledgement. Every request over the
    /// attach FIFOs must carry the current one.
    let session: UUID?
    let message: Message
    struct Message: Codable {
        let kind: Kind
        let body: Body?

        private enum CodingKeys: String, CodingKey { case kind, body }

        init(from decoder: Decoder) throws {
            let fields = try decoder.container(keyedBy: CodingKeys.self)
            kind = Kind(rawValue: try fields.decode(String.self, forKey: .kind)) ?? .unknown
            switch kind {
            case .hello, .attach, .configure, .arm, .start, .pause, .resume, .stop, .observe:
                body = try fields.decode(Body.self, forKey: .body)
            case .unknown:
                body = nil
            }
        }
    }
    enum Kind: String, Codable, CaseIterable {
        case hello, attach, configure, arm, start, pause, resume, stop, observe, unknown
    }
    struct Body: Codable {
        let versions: [UInt16]?
        let run: Reference?
        let spec: Spec?
        let supervised: Bool?
        let instant: Instant?
        let epoch: UInt64?
        let ticket: UUID?
        let parent_pid: Int32?
    }
    struct Instant: Codable {
        let secs: UInt64
        let nanos: UInt64
        var total: UInt64? {
            guard nanos < 1_000_000_000, secs <= (UInt64.max - nanos) / 1_000_000_000 else { return nil }
            return secs * 1_000_000_000 + nanos
        }
    }
}

struct Reply: Codable {
    let id: UInt64
    let message: Message

    struct Message: Codable {
        enum Kind: String, Codable, CaseIterable { case hello, ack, attached, observed, stopped, error, unknown }
        enum Body {
            case hello(Version)
            case attached(Attachment)
            case observed(Observation)
            case stopped(Stop)
            case error([String: String])
            case ack, unknown

            var kind: Kind {
                switch self {
                case .hello: .hello
                case .attached: .attached
                case .observed: .observed
                case .stopped: .stopped
                case .error: .error
                case .ack: .ack
                case .unknown: .unknown
                }
            }
        }
        struct Version: Codable { let version: UInt16 }
        struct Attachment: Codable { let session: String }
        struct Observation: Codable { let state: String; let generation: String }
        struct Stop: Codable { let generation: String; let outcome: String }

        let body: Body
        init(_ body: Body) { self.body = body }

        private enum CodingKeys: String, CodingKey { case kind, body }

        init(from decoder: Decoder) throws {
            let fields = try decoder.container(keyedBy: CodingKeys.self)
            switch try fields.decode(Kind.self, forKey: .kind) {
            case .hello: body = .hello(try fields.decode(Version.self, forKey: .body))
            case .attached: body = .attached(try fields.decode(Attachment.self, forKey: .body))
            case .observed: body = .observed(try fields.decode(Observation.self, forKey: .body))
            case .stopped: body = .stopped(try fields.decode(Stop.self, forKey: .body))
            case .error: body = .error(try fields.decode([String: String].self, forKey: .body))
            case .ack: body = .ack
            case .unknown: body = .unknown
            }
        }

        func encode(to encoder: Encoder) throws {
            var fields = encoder.container(keyedBy: CodingKeys.self)
            try fields.encode(body.kind, forKey: .kind)
            switch body {
            case .hello(let value): try fields.encode(value, forKey: .body)
            case .attached(let value): try fields.encode(value, forKey: .body)
            case .observed(let value): try fields.encode(value, forKey: .body)
            case .stopped(let value): try fields.encode(value, forKey: .body)
            case .error(let value): try fields.encode(value, forKey: .body)
            case .ack, .unknown: break
            }
        }
    }

    static func frame(id: UInt64, _ body: Message.Body) throws -> Data {
        try JSONEncoder().encode(Self(id: id, message: Message(body)))
    }
}

enum WireError: Error { case truncated, invalid }
private let maxFrame = 1024 * 1024
/// Largest whole frame on the attach FIFOs, length prefix included: PIPE_BUF
/// on macOS. A write of at most PIPE_BUF bytes to a FIFO is atomic, so a frame
/// arrives whole or not at all and stale replies can be skipped frame by frame.
let fifoFrameLimit = 512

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

func serve(_ service: Service, input: FileHandle, output: FileHandle) async {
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

/// The attach channel as the request loop uses it. Tests substitute a
/// scripted wire to place an invalidation exactly.
protocol ControlWire: Sendable {
    var valid: Bool { get }
    func request() throws -> Data
    func reply(_ data: Data) throws
    func drain()
}

struct FIFOWire: ControlWire {
    let input: Int32
    let output: Int32
    let identities: [Rendezvous.FIFOIdentity]
    var directory = URL(fileURLWithPath: ".", isDirectory: true)

    /// FIFOs carry no peer credentials, so the capability is the ticket plus
    /// owner-only permissions: the directory and both FIFOs must stay owned by
    /// this user with no group or other bits, and keep their recorded identity.
    var valid: Bool {
        Rendezvous.privateDirectory(directory.path)
            && identities[0].matches(input, path: directory.appendingPathComponent("attach.in").path)
            && identities[1].matches(output, path: directory.appendingPathComponent("attach.out").path)
    }

    private func transfer(_ fd: Int32, events: Int16, buffer: UnsafeMutableRawBufferPointer,
                  allowIdle: Bool, operation: (UnsafeMutableRawPointer, Int) -> Int) throws {
        var bound: UInt64? = allowIdle ? nil : continuousNanoseconds() + 1_000_000_000
        var offset = 0
        while offset < buffer.count {
            guard valid, bound.map({ continuousNanoseconds() < $0 }) ?? true else { throw WireError.truncated }
            var descriptor = pollfd(fd: fd, events: events, revents: 0)
            let ready = poll(&descriptor, 1, 50)
            if ready == 0 || (ready < 0 && errno == EINTR) { continue }
            guard ready > 0 else { throw WireError.invalid }
            let count = operation(buffer.baseAddress!.advanced(by: offset), buffer.count - offset)
            if count < 0 && (errno == EAGAIN || errno == EINTR) { continue }
            guard count > 0 else { throw WireError.truncated }
            offset += count
            if bound == nil { bound = continuousNanoseconds() + 1_000_000_000 }
        }
    }

    private func read(_ count: Int, allowIdle: Bool = false) throws -> Data {
        var bytes = Data(count: count)
        try bytes.withUnsafeMutableBytes { buffer in
            try transfer(input, events: Int16(POLLIN), buffer: buffer, allowIdle: allowIdle) {
                Darwin.read(input, $0, $1)
            }
        }
        return bytes
    }

    func request() throws -> Data {
        let count = try read(4, allowIdle: true).reduce(0) { ($0 << 8) | Int($1) }
        guard count > 0, count <= fifoFrameLimit - 4 else { throw WireError.invalid }
        return try read(count)
    }

    func reply(_ data: Data) throws {
        guard !data.isEmpty, data.count <= fifoFrameLimit - 4 else { throw WireError.invalid }
        var length = UInt32(data.count).bigEndian
        var bytes = withUnsafeBytes(of: &length) { Data($0) }
        bytes.append(data)
        try bytes.withUnsafeMutableBytes { buffer in
            // PIPE_BUF writes are all-or-nothing. Refuse an unexpected short
            // write rather than sending the rest as a second write.
            try transfer(output, events: Int16(POLLOUT), buffer: buffer, allowIdle: false) {
                let count = Darwin.write(output, $0, $1)
                return count == $1 || count < 0 ? count : 0
            }
        }
    }

    func drain() {
        var junk = [UInt8](repeating: 0, count: 4096)
        for _ in 0..<256 {
            if !valid || Darwin.read(input, &junk, junk.count) <= 0 { break }
        }
    }
}

/// Serves attach requests until the FIFOs stop being valid. A malformed,
/// truncated or stalled frame detaches the current controller, and the loop
/// keeps serving so it can attach again within the grace period. However the
/// loop ends, whether the FIFOs became invalid during a request or between
/// two of them, it leaves through the same detach: the session is cleared,
/// the guest is paused and the grace period runs, and with no FIFO left to
/// attach through the helper stops the guest when it ends.
func serveFIFO(_ service: Service, wire: some ControlWire) async {
    while wire.valid {
        do {
            let request = try wire.request()
            try wire.reply(await service.handle(request, over: .fifo))
            if await service.terminal { exit(0) }
        } catch {
            await service.rejectBrokenAttachment()
            wire.drain()
        }
    }
    await service.rejectBrokenAttachment()
}

