import CanaveralVMHelperCore
import CryptoKit
import Darwin
import Foundation
import os
import Virtualization

#if arch(arm64)
private struct OwnedMacPlatform: Codable {
    let instance: Reference.Instance
    let hardware: Data
    let identifier: Data
    var installed: MacInstallReceipt?
}

struct MacInstallReceipt: Codable {
    let run: Reference
    let auxiliaryDevice: Int32
    let auxiliaryInode: UInt64

    func matches(_ auxiliary: URL, owner: Reference.Instance) -> Bool {
        guard run.instance == owner, let info = try? ownedMacFile(auxiliary) else { return false }
        return info.st_dev == auxiliaryDevice && info.st_ino == auxiliaryInode
    }
}

private func ownedMacFile(_ path: URL) throws -> stat {
    var info = stat()
    guard lstat(path.path, &info) == 0, info.st_uid == geteuid(),
          info.st_mode & S_IFMT == S_IFREG, info.st_mode & 0o077 == 0
    else { throw ConfigurationError.invalidBase }
    return info
}

private func readOptional<T: Decodable>(_ type: T.Type, at url: URL,
                                        flushIn directory: URL? = nil) throws -> T? {
    let access = directory == nil ? O_RDONLY : O_RDWR
    let fd = open(url.path, access | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK)
    if fd < 0 && errno == ENOENT { return nil }
    guard fd >= 0 else { throw ConfigurationError.invalidBase }
    let file = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
    var info = stat()
    guard fstat(fd, &info) == 0, info.st_uid == geteuid(),
          info.st_mode & S_IFMT == S_IFREG, info.st_mode & 0o077 == 0
    else { throw ConfigurationError.invalidBase }
    let value = try JSONDecoder().decode(type, from: file.readToEnd() ?? Data())
    if let directory {
        try file.synchronize()
        try syncVMReceiptDirectory(directory)
    }
    return value
}

func openRestore(_ media: Spec.RestoreBoot.Image) throws -> FileHandle {
    guard media.path.hasPrefix("/"), media.sha256.count == 32 else { throw ConfigurationError.restoreUnverified }
    let fd = open(media.path, O_RDONLY | O_NOFOLLOW | O_CLOEXEC | O_NONBLOCK)
    guard fd >= 0 else { throw ConfigurationError.restoreUnverified }
    let file = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
    var info = stat()
    guard fstat(fd, &info) == 0, info.st_mode & S_IFMT == S_IFREG,
          info.st_mode & 0o222 == 0 else { throw ConfigurationError.restoreUnverified }
    return file
}

private func verifyRestore(_ file: FileHandle, against media: Spec.RestoreBoot.Image) throws {
    try file.seek(toOffset: 0)
    var hash = SHA256()
    while let chunk = try file.read(upToCount: 1_048_576), !chunk.isEmpty { hash.update(data: chunk) }
    guard Array(hash.finalize()) == media.sha256 else { throw ConfigurationError.restoreUnverified }
}

private struct RestoreStamp: Equatable, Sendable {
    let device: Int32
    let inode: UInt64
    let size: Int64
    let changeSeconds: Int
    let changeNanos: Int

    init(_ info: stat) {
        device = info.st_dev
        inode = info.st_ino
        size = info.st_size
        changeSeconds = info.st_ctimespec.tv_sec
        changeNanos = info.st_ctimespec.tv_nsec
    }
}

private func restoreStamp(_ file: FileHandle) throws -> RestoreStamp {
    var info = stat()
    guard fstat(file.fileDescriptor, &info) == 0 else { throw ConfigurationError.restoreUnverified }
    return RestoreStamp(info)
}

typealias RestoreClone = @Sendable (Int32, Int32, String) -> Bool

private let cloneRestore: RestoreClone = { source, directory, name in
    fclonefileat(source, directory, name, 0) == 0
}

private func copyRestore(_ media: Spec.RestoreBoot.Image, in directory: Int32,
                         name: String, clone: RestoreClone) throws -> FileHandle {
    let source = try openRestore(media)
    if !clone(source.fileDescriptor, directory, name) {
        guard media.stagingPolicy == .copyFallback else { throw ConfigurationError.restoreCloneUnavailable }
        let fd = openat(directory, name, O_WRONLY | O_CLOEXEC | O_CREAT | O_EXCL | O_NOFOLLOW, 0o400)
        guard fd >= 0 else { throw ConfigurationError.restoreUnverified }
        let copy = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        while let chunk = try source.read(upToCount: 1_048_576), !chunk.isEmpty {
            try copy.write(contentsOf: chunk)
        }
        try copy.synchronize()
    }
    let fd = openat(directory, name, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK)
    guard fd >= 0 else { throw ConfigurationError.restoreUnverified }
    let file = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
    guard fchmod(fd, 0o400) == 0 else { throw ConfigurationError.restoreUnverified }
    try verifyRestore(file, against: media)
    return file
}

private func restrictACL(_ descriptor: Int32) throws {
    guard let acl = acl_get_fd_np(descriptor, ACL_TYPE_EXTENDED) else {
        if errno == ENOENT { return }
        throw ConfigurationError.restoreUnverified
    }
    defer { acl_free(UnsafeMutableRawPointer(acl)) }
    var item: acl_entry_t?
    var next = ACL_FIRST_ENTRY
    while acl_get_entry(acl, Int32(next.rawValue), &item) == 0, let item {
        var tag = ACL_UNDEFINED_TAG
        // Reject any additional grants on the trusted path. Darwin's default
        // deny-delete entries do not give another user authority.
        guard acl_get_tag_type(item, &tag) == 0, tag == ACL_EXTENDED_DENY
        else { throw ConfigurationError.restoreUnverified }
        next = ACL_NEXT_ENTRY
    }
}

private func trustedRestoreDirectory(_ path: URL) throws -> FileHandle {
    let parts = path.pathComponents
    guard parts.first == "/" else { throw ConfigurationError.restoreUnverified }
    let root = open("/", O_RDONLY | O_DIRECTORY | O_CLOEXEC)
    guard root >= 0 else { throw ConfigurationError.restoreUnverified }
    var directory = FileHandle(fileDescriptor: root, closeOnDealloc: true)
    try restrictACL(root)
    for (index, part) in parts.dropFirst().enumerated() {
        let fd = openat(directory.fileDescriptor, part, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
        guard fd >= 0 else { throw ConfigurationError.restoreUnverified }
        directory = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        var info = stat()
        guard fstat(fd, &info) == 0, info.st_uid == 0 || info.st_uid == geteuid(),
              info.st_mode & 0o022 == 0 || (index + 2 < parts.count && info.st_mode & S_ISVTX != 0)
        else { throw ConfigurationError.restoreUnverified }
        try restrictACL(fd)
    }
    return directory
}

struct StagedMacRestore: Sendable {
    private static let name = "restore.ipsw"
    private static let prefix = ".restore-"
    let path: String
    private let image: Spec.RestoreBoot.Image
    private let directory: URL
    private let parentDevice: Int32
    private let parentInode: UInt64
    private let fileStamp: RestoreStamp
    // Keep an advisory lock while any preflight or installer is using the stage.
    private let lease: FileHandle

    static func removeAbandoned(in base: URL, now: Date = Date()) throws {
        let parent = try physicalPath(base)
        let baseHandle = try trustedRestoreDirectory(parent)
        let baseFD = baseHandle.fileDescriptor
        // Earlier helpers didn't lock their stages. Give them the full
        // preflight budget before considering a stage abandoned.
        let cutoff = now.timeIntervalSince1970 - 300
        for component in try FileManager.default.contentsOfDirectory(atPath: parent.path)
            where component.hasPrefix(prefix) {
            let suffix = String(component.dropFirst(prefix.count))
            guard UUID(uuidString: suffix)?.uuidString == suffix else { continue }
            let fd = openat(baseFD, component, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
            guard fd >= 0 else { continue }
            defer { close(fd) }
            var entry = stat()
            guard flock(fd, LOCK_EX | LOCK_NB) == 0, fstat(fd, &entry) == 0,
                  entry.st_uid == geteuid(), entry.st_mode & 0o077 == 0,
                  Double(entry.st_mtimespec.tv_sec) < cutoff,
                  (try? restrictACL(fd)) != nil
            else { continue }
            var image = stat()
            if fstatat(fd, name, &image, AT_SYMLINK_NOFOLLOW) == 0 {
                guard image.st_mode & S_IFMT == S_IFREG, image.st_uid == geteuid(),
                      image.st_nlink == 1, unlinkat(fd, name, 0) == 0 else { continue }
            } else if errno != ENOENT { continue }
            _ = unlinkat(baseFD, component, AT_REMOVEDIR)
        }
    }

    init(_ media: Spec.RestoreBoot.Image, in base: URL, clone: RestoreClone) throws {
        guard let parent = try? physicalPath(base) else { throw ConfigurationError.restoreUnverified }
        let baseHandle = try trustedRestoreDirectory(parent)
        let component = Self.prefix + UUID().uuidString
        guard mkdirat(baseHandle.fileDescriptor, component, 0o700) == 0 else {
            throw ConfigurationError.restoreUnverified
        }
        directory = parent.appendingPathComponent(component)
        path = directory.appendingPathComponent(Self.name).path
        image = .init(path: path, sha256: media.sha256, staging_policy: media.staging_policy)
        let fd = openat(baseHandle.fileDescriptor, component, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
        guard fd >= 0 else {
            _ = unlinkat(baseHandle.fileDescriptor, component, AT_REMOVEDIR)
            throw ConfigurationError.restoreUnverified
        }
        lease = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        do {
            var info = stat()
            guard flock(fd, LOCK_EX | LOCK_NB) == 0,
                  fstat(fd, &info) == 0, info.st_uid == geteuid(), info.st_mode & 0o077 == 0
            else { throw ConfigurationError.restoreUnverified }
            try restrictACL(fd)
            parentDevice = info.st_dev
            parentInode = info.st_ino
            let file = try copyRestore(media, in: fd, name: Self.name, clone: clone)
            fileStamp = try restoreStamp(file)
        } catch {
            _ = unlinkat(fd, Self.name, 0)
            _ = unlinkat(baseHandle.fileDescriptor, component, AT_REMOVEDIR)
            throw error
        }
    }

    private func checkedParent() throws -> FileHandle {
        let parent = try trustedRestoreDirectory(directory)
        var info = stat()
        guard fstat(parent.fileDescriptor, &info) == 0, info.st_dev == parentDevice,
              info.st_ino == parentInode, info.st_uid == geteuid(), info.st_mode & 0o077 == 0
        else { throw ConfigurationError.restoreUnverified }
        return parent
    }

    func withVerifiedURL<T>(_ use: (URL) throws -> T) throws -> T {
        let parent = try checkedParent()
        let fd = openat(parent.fileDescriptor, Self.name, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK)
        guard fd >= 0 else { throw ConfigurationError.restoreUnverified }
        let file = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        var info = stat()
        guard fstat(fd, &info) == 0, info.st_mode & S_IFMT == S_IFREG,
              info.st_uid == geteuid(), info.st_mode & 0o377 == 0, info.st_size == fileStamp.size
        else { throw ConfigurationError.restoreUnverified }
        try restrictACL(fd)
        if RestoreStamp(info) != fileStamp {
            try verifyRestore(file, against: image)
            throw ConfigurationError.restoreUnverified
        }
        return try withExtendedLifetime((parent, file)) { try use(URL(fileURLWithPath: path)) }
    }

    func verifiedMedia() throws -> Spec.RestoreBoot.Image {
        try withVerifiedURL { _ in image }
    }

    func remove() throws {
        _ = try checkedParent()
        try FileManager.default.removeItem(at: directory)
    }
}

private struct RestoreRequirements: Sendable {
    let hardware: Data
    let cpus: Int
    let memory: UInt64
}

func boundedRestoreLookup<T: Sendable>(seconds: Double = 60,
    _ lookup: @Sendable (@escaping @Sendable (Result<T, Error>) -> Void) -> Void) async throws -> T {
    try await withCheckedThrowingContinuation { continuation in
        let pending = OSAllocatedUnfairLock(initialState: Optional(continuation))
        let finish: @Sendable (Result<T, Error>) -> Void = { result in
            let waiter = pending.withLock { state in
                let waiter = state
                state = nil
                return waiter
            }
            waiter?.resume(with: result)
        }
        DispatchQueue.global().asyncAfter(deadline: .now() + seconds) {
            finish(.failure(ConfigurationError.restoreTimedOut))
        }
        lookup(finish)
    }
}

private func readRestoreRequirements(_ url: URL) async throws -> RestoreRequirements {
    try await boundedRestoreLookup { finish in
        VZMacOSRestoreImage.load(from: url) { result in
            do {
                guard let requirements = try result.get().mostFeaturefulSupportedConfiguration,
                      requirements.hardwareModel.isSupported else { throw ConfigurationError.restoreUnsupported }
                finish(.success(RestoreRequirements(hardware: requirements.hardwareModel.dataRepresentation,
                                                                    cpus: requirements.minimumSupportedCPUCount,
                                                                    memory: requirements.minimumSupportedMemorySize)))
            } catch { finish(.failure(ConfigurationError.restoreUnsupported)) }
        }
    }
}

@MainActor func inspectStagedRestore<T>(_ image: Spec.RestoreBoot.Image, in directory: URL,
    clone: @escaping RestoreClone = cloneRestore,
    inspect: (Spec.RestoreBoot.Image) async throws -> T) async throws -> (StagedMacRestore, T) {
    let staged = try await Task.detached { try StagedMacRestore(image, in: directory, clone: clone) }.value
    do {
        let result = try await inspect(staged.verifiedMedia())
        _ = try staged.verifiedMedia()
        return (staged, result)
    } catch {
        try? staged.remove()
        throw error
    }
}

private struct MacInstallOutcome: Codable {
    let generation: UUID
    let state: InstallPhase
    let reason: PolicyError?
    let completion: MacInstallReceipt?
}

@MainActor private func restoreHardware(_ media: Spec.RestoreBoot.Image, spec: Spec) async throws -> VZMacHardwareModel {
    guard spec.architecture == "aarch64", VZVirtualMachine.isSupported else { throw ConfigurationError.wrongOS }
    guard case .none = spec.network, !spec.serial_log, spec.additional_devices?.isEmpty ?? true
    else { throw ConfigurationError.invalidSpec }
    let (file, before) = try await Task.detached {
        let file = try openRestore(media)
        let before = try restoreStamp(file)
        try verifyRestore(file, against: media)
        guard try restoreStamp(file) == before else { throw ConfigurationError.restoreUnverified }
        return (file, before)
    }.value
    let url = URL(fileURLWithPath: media.path)
    let requirements = try await readRestoreRequirements(url)
    var named = stat()
    guard try restoreStamp(file) == before, lstat(url.path, &named) == 0,
          RestoreStamp(named) == before,
          named.st_mode & S_IFMT == S_IFREG, named.st_mode & 0o222 == 0
    else { throw ConfigurationError.restoreUnverified }
    guard let hardware = VZMacHardwareModel(dataRepresentation: requirements.hardware), hardware.isSupported,
          spec.vcpus >= requirements.cpus,
          spec.vcpus <= VZVirtualMachineConfiguration.maximumAllowedCPUCount,
          spec.memory_mib <= UInt64.max / 1_048_576,
          spec.memory_mib * 1_048_576 >= requirements.memory,
          spec.memory_mib * 1_048_576 <= VZVirtualMachineConfiguration.maximumAllowedMemorySize
    else { throw ConfigurationError.restoreUnsupported }
    return hardware
}

@MainActor struct MacGuestMaterial {
    let platform: VZMacPlatformConfiguration
    let disk: FileHandle
    let image: StagedMacRestore?
    let directory: URL
    let run: Reference

    private static let platformName = "mac-platform.json"
    private nonisolated static let auxiliaryName = "mac-auxiliary.bin"

    static func prepare(_ spec: Spec, in directory: URL, run: Reference,
                        clone: @escaping RestoreClone = cloneRestore) async throws -> Self {
        guard let restore = spec.macOSRestore else { throw ConfigurationError.restoreRequired }
        let platformURL = directory.appendingPathComponent(platformName)
        let auxiliary = directory.appendingPathComponent(auxiliaryName)
        let prior = try readOptional(OwnedMacPlatform.self, at: platformURL)
        guard prior?.instance == run.instance || prior == nil else { throw ConfigurationError.invalidBase }
        let entries = try FileManager.default.contentsOfDirectory(at: directory, includingPropertiesForKeys: nil)
        let attempts = entries.filter { $0.lastPathComponent.hasPrefix("mac-install-") }
        let completion = try prior.flatMap { try installedReceipt($0, in: directory, attempts: attempts) }
        // An attempt without a completion receipt can still have written a bootable disk.
        guard completion != nil || attempts.isEmpty else { throw PolicyError.installOutcomeUnavailable }

        let platform = VZMacPlatformConfiguration()
        let disk: FileHandle
        if let prior, let completion {
            guard completion.matches(auxiliary, owner: run.instance),
                  let hardware = VZMacHardwareModel(dataRepresentation: prior.hardware), hardware.isSupported,
                  let identity = VZMacMachineIdentifier(dataRepresentation: prior.identifier)
            else { throw ConfigurationError.invalidBase }
            _ = try ownedMacFile(directory.appendingPathComponent("disk.raw"))
            disk = try diskHandle(spec.disk, directory: directory)
            platform.hardwareModel = hardware
            platform.machineIdentifier = identity
            platform.auxiliaryStorage = VZMacAuxiliaryStorage(contentsOf: auxiliary)
            return Self(platform: platform, disk: disk, image: nil, directory: directory, run: run)
        }

        try await Task.detached {
            for entry in try FileManager.default.contentsOfDirectory(at: directory, includingPropertiesForKeys: nil)
                where entry.lastPathComponent.hasPrefix(".restore-") {
                try FileManager.default.removeItem(at: entry)
            }
        }.value
        let (staged, hardware) = try await inspectStagedRestore(restore, in: directory, clone: clone) {
            try await restoreHardware($0, spec: spec)
        }
        var ready = false
        defer { if !ready { try? staged.remove() } }
        let identity: VZMacMachineIdentifier
        let record: OwnedMacPlatform
        if let prior {
            guard prior.hardware == hardware.dataRepresentation,
                  let existing = VZMacMachineIdentifier(dataRepresentation: prior.identifier)
            else { throw ConfigurationError.restoreUnsupported }
            identity = existing
            record = prior
        } else {
            for name in ["disk.raw", "disk-identity.json", auxiliaryName, "mac-restore.ipsw"] {
                var info = stat()
                guard lstat(directory.appendingPathComponent(name).path, &info) != 0, errno == ENOENT
                else { throw ConfigurationError.invalidBase }
            }
            // Publish ownership before creating any per-instance artifacts.
            identity = VZMacMachineIdentifier()
            record = OwnedMacPlatform(instance: run.instance, hardware: hardware.dataRepresentation,
                                      identifier: identity.dataRepresentation, installed: nil)
            try persistVMReceipt(record, named: platformName, in: directory)
        }
        try await Task.detached {
            // Prior configuration can leave artifacts before an install is
            // requested. A durable install attempt above blocks this rebuild.
            for path in ["disk.raw", "disk-identity.json", auxiliaryName, "mac-restore.ipsw"] {
                let url = directory.appendingPathComponent(path)
                if unlink(url.path) != 0 && errno != ENOENT { throw ConfigurationError.invalidBase }
            }
        }.value
        disk = try await Task.detached { try diskHandle(spec.disk, directory: directory) }.value
        platform.hardwareModel = hardware
        platform.machineIdentifier = identity
        platform.auxiliaryStorage = try VZMacAuxiliaryStorage(creatingStorageAt: auxiliary, hardwareModel: hardware)
        guard chmod(auxiliary.path, 0o600) == 0 else { throw ConfigurationError.invalidBase }
        ready = true
        return Self(platform: platform, disk: disk, image: staged, directory: directory, run: run)
    }

    private static func installedReceipt(_ platform: OwnedMacPlatform, in directory: URL,
                                         attempts: [URL]) throws -> MacInstallReceipt? {
        for path in attempts {
            guard let status = try readOptional(MacInstallOutcome.self, at: path, flushIn: directory), status.state == .installed else { continue }
            guard let completion = status.completion, completion.run.instance == platform.instance,
                  completion.run.generation == status.generation else { throw ConfigurationError.invalidBase }
            return completion
        }
        return platform.installed
    }

    func recordInstallation(_ state: InstallPhase, reason: PolicyError?) throws {
        var completion: MacInstallReceipt?
        if state == .installed {
            let auxiliary = directory.appendingPathComponent(Self.auxiliaryName)
            let info = try ownedMacFile(auxiliary)
            let handle = try FileHandle(forWritingTo: auxiliary)
            try handle.synchronize()
            try handle.close()
            completion = MacInstallReceipt(run: run, auxiliaryDevice: info.st_dev, auxiliaryInode: info.st_ino)
        }
        try persistVMReceipt(MacInstallOutcome(generation: run.generation, state: state, reason: reason, completion: completion),
                             named: "mac-install-\(run.generation.uuidString.lowercased()).json", in: directory)
        if state == .installed, let image { try? image.remove() }
    }
}

@MainActor func preflightMacGuest(_ spec: Spec, in directory: URL = FileManager.default.temporaryDirectory,
                                  clone: @escaping RestoreClone = cloneRestore) async throws {
    guard let image = spec.macOSRestore else { throw ConfigurationError.restoreRequired }
    try await Task.detached { try StagedMacRestore.removeAbandoned(in: directory) }.value
    let (staged, _) = try await inspectStagedRestore(image, in: directory, clone: clone) {
        try await restoreHardware($0, spec: spec)
    }
    try staged.remove()
}
#else
struct MacGuestMaterial {}
@MainActor func preflightMacGuest(_ spec: Spec) async throws {
    throw ConfigurationError.wrongOS
}
#endif
