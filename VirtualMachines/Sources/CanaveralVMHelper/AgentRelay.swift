import CanaveralVMHelperCore
import Darwin
import Foundation
import Virtualization

/// Guest-agent bytes on a separate endpoint. Lifecycle RPC never uses a socket.
@MainActor final class AgentRelay {
    private let descriptor: Int32
    private let path: String
    private var task: Task<Void, Never>?
    private var connection: VZVirtioSocketConnection?

    init(path: String, device: VZVirtioSocketDevice) throws {
        self.path = path
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { throw ConfigurationError.invalidSpec }
        descriptor = fd
        var address = sockaddr_un()
        address.sun_family = sa_family_t(AF_UNIX)
        let bytes = Array(path.utf8) + [0]
        guard bytes.count <= MemoryLayout.size(ofValue: address.sun_path) else {
            close(fd); throw ConfigurationError.invalidSpec
        }
        // Only replace an existing socket in the instance directory.
        var existing = stat()
        if lstat(path, &existing) == 0 {
            guard existing.st_uid == geteuid(), existing.st_mode & S_IFMT == S_IFSOCK, unlink(path) == 0 else {
                close(fd); throw ConfigurationError.invalidSpec
            }
        }
        withUnsafeMutableBytes(of: &address.sun_path) { $0.copyBytes(from: bytes) }
        let bound = withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                bind(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        guard bound == 0 else { close(fd); throw ConfigurationError.invalidSpec }
        guard chmod(path, 0o600) == 0, listen(fd, 1) == 0, fcntl(fd, F_SETFL, O_NONBLOCK) == 0 else {
            close(fd); unlink(path); throw ConfigurationError.invalidSpec
        }
        task = Task { [weak self] in
            while !Task.isCancelled {
                let local = accept(fd, nil, nil)
                guard local >= 0 else {
                    if errno != EAGAIN && errno != EINTR { return }
                    try? await Task.sleep(for: .milliseconds(50))
                    continue
                }
                var uid: uid_t = 0
                var gid: gid_t = 0
                guard getpeereid(local, &uid, &gid) == 0, uid == geteuid() else {
                    close(local); continue
                }
                let peer: Int32 = await withCheckedContinuation { continuation in
                    device.connect(toPort: 1024) { [weak self] result in
                        guard let self, let connected = try? result.get() else {
                            continuation.resume(returning: -1)
                            return
                        }
                        self.connection = connected
                        continuation.resume(returning: dup(connected.fileDescriptor))
                    }
                }
                guard peer >= 0 else { close(local); continue }
                guard makeBlockingRelayDescriptor(local), makeBlockingRelayDescriptor(peer) else {
                    close(local); close(peer); self?.connection?.close(); self?.connection = nil; continue
                }
                await withCheckedContinuation { (complete: CheckedContinuation<Void, Never>) in
                    let workers = DispatchGroup()
                    for (input, output) in [(local, peer), (peer, local)] {
                        workers.enter()
                        DispatchQueue.global().async {
                            defer { shutdown(output, SHUT_WR); workers.leave() }
                            var buffer = [UInt8](repeating: 0, count: 16_384)
                            while true {
                                let count = Darwin.read(input, &buffer, buffer.count)
                                if count < 0 && errno == EINTR { continue }
                                guard count > 0 else { return }
                                let sent = buffer.withUnsafeBytes { bytes in
                                    var offset = 0
                                    while offset < count {
                                        let written = Darwin.write(output, bytes.baseAddress!.advanced(by: offset), count - offset)
                                        if written < 0 && errno == EINTR { continue }
                                        guard written > 0 else { return false }
                                        offset += written
                                    }
                                    return true
                                }
                                if !sent { shutdown(input, SHUT_RDWR); return }
                            }
                        }
                    }
                    workers.notify(queue: .global()) {
                        close(local)
                        close(peer)
                        complete.resume()
                    }
                }
                self?.connection?.close()
                self?.connection = nil
            }
        }
    }

    deinit {
        task?.cancel()
        close(descriptor)
        unlink(path)
    }
}
