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
    private var pump: RelayPump?
    private var accepting = false
    private var pending: Int32?
    private var attempt: UUID?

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
                guard self != nil else { return }
                guard self?.readyToAccept == true else {
                    try? await Task.sleep(for: .milliseconds(50))
                    continue
                }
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
                guard let self else { close(local); return }
                let attempt = UUID()
                self.attempt = attempt
                self.pending = local
                device.connect(toPort: 1024) { [weak self] result in
                    guard let self, self.attempt == attempt else {
                        if let connected = try? result.get() { connected.close() }
                        return
                    }
                    self.attempt = nil
                    self.pending = nil
                    guard let connected = try? result.get() else {
                        close(local)
                        return
                    }
                    let peer = dup(connected.fileDescriptor)
                    guard peer >= 0 else {
                        connected.close()
                        close(local)
                        return
                    }
                    self.connection = connected
                    self.pump = RelayPump(local: local, peer: peer) { [weak self] in
                        Task { @MainActor in
                            self?.connection?.close()
                            self?.connection = nil
                            self?.pump = nil
                        }
                    }
                }
            }
        }
    }

    private var readyToAccept: Bool { accepting && attempt == nil && pump == nil }

    func resume() { accepting = true }

    func suspend() {
        accepting = false
        attempt = nil
        if let pending { close(pending); self.pending = nil }
        pump?.stop()
        connection?.close()
        connection = nil
    }

    deinit {
        task?.cancel()
        pump?.stop()
        if let pending { close(pending) }
        close(descriptor)
        unlink(path)
    }
}
