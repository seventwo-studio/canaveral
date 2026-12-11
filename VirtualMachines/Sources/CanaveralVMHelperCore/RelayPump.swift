import Darwin
import Foundation

/// Owns both descriptors until the two workers exit. Shutdown wakes either
/// worker without waiting for peer traffic or closing a descriptor in use.
public final class RelayPump: @unchecked Sendable {
    private let local: Int32
    private let peer: Int32
    private let lock = NSLock()
    private var closed = false

    public init(local: Int32, peer: Int32, done: @escaping @Sendable () -> Void) {
        self.local = local
        self.peer = peer
        let workers = DispatchGroup()
        for (input, output) in [(local, peer), (peer, local)] {
            var yes: Int32 = 1
            _ = setsockopt(output, SOL_SOCKET, SO_NOSIGPIPE, &yes, socklen_t(MemoryLayout<Int32>.size))
            workers.enter()
            DispatchQueue.global().async {
                defer { shutdown(output, SHUT_WR); workers.leave() }
                Self.transfer(input, output)
            }
        }
        workers.notify(queue: .global()) {
            self.lock.withLock {
                self.closed = true
                close(local)
                close(peer)
            }
            done()
        }
    }

    public func stop() {
        lock.withLock {
            guard !closed else { return }
            shutdown(local, SHUT_RDWR)
            shutdown(peer, SHUT_RDWR)
        }
    }

    private static func ready(_ fd: Int32, _ events: Int32) -> Bool {
        var entry = pollfd(fd: fd, events: Int16(events), revents: 0)
        while true {
            let result = poll(&entry, 1, -1)
            if result < 0 && errno == EINTR { continue }
            return result > 0
        }
    }

    private static func transfer(_ input: Int32, _ output: Int32) {
        var buffer = [UInt8](repeating: 0, count: 16_384)
        while ready(input, POLLIN) {
            // dup shares status flags with Virtualization.framework. Use
            // per-call nonblocking I/O and leave its descriptor mode alone.
            let count = recv(input, &buffer, buffer.count, MSG_DONTWAIT)
            if count < 0 && (errno == EINTR || errno == EAGAIN) { continue }
            guard count > 0 else { return }
            let sent = buffer.withUnsafeBytes { bytes in
                var offset = 0
                while offset < count, ready(output, POLLOUT) {
                    let written = send(output, bytes.baseAddress!.advanced(by: offset), count - offset, MSG_DONTWAIT)
                    if written < 0 && (errno == EINTR || errno == EAGAIN) { continue }
                    guard written > 0 else { return false }
                    offset += written
                }
                return offset == count
            }
            if !sent { shutdown(input, SHUT_RDWR); return }
        }
    }
}
