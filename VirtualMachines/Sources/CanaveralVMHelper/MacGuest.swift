import CanaveralVMHelperCore
import CryptoKit
import Darwin
import Foundation
import Virtualization

/// One journal for all Apple drivers using the host service account.
struct MacGuestSlots: Sendable {
    let directory: URL
    private let name = "slots.json"

    static func host() -> Self {
        Self(directory: FileManager.default.homeDirectoryForCurrentUser
            .appendingPathComponent(".canaveral-macos-slots", isDirectory: true))
    }

    private func transact(_ change: (inout [Reference]) throws -> Void) throws {
        if mkdir(directory.path, 0o700) != 0 && errno != EEXIST {
            throw PolicyError.unproven
        }
        var info = stat()
        guard lstat(directory.path, &info) == 0, info.st_uid == geteuid(),
              info.st_mode & S_IFMT == S_IFDIR, info.st_mode & 0o077 == 0
        else { throw PolicyError.unproven }
        let lockPath = directory.appendingPathComponent("lock").path
        let flags = O_RDWR | O_NOFOLLOW | O_CLOEXEC
        var lock = open(lockPath, flags | O_CREAT | O_EXCL, 0o600)
        let fresh = lock >= 0
        if !fresh && errno == EEXIST { lock = open(lockPath, flags) }
        guard lock >= 0 else { throw PolicyError.unproven }
        defer { close(lock) }
        guard fstat(lock, &info) == 0, info.st_uid == geteuid(),
              info.st_mode & S_IFMT == S_IFREG, info.st_mode & 0o077 == 0
        else { throw PolicyError.unproven }
        let end = continuousNanoseconds() + 250_000_000
        while flock(lock, LOCK_EX | LOCK_NB) != 0 {
            guard errno == EWOULDBLOCK || errno == EINTR, continuousNanoseconds() < end
            else { throw PolicyError.unproven }
            usleep(1_000)
        }
        let path = directory.appendingPathComponent(name)
        var slots: [Reference]
        if lstat(path.path, &info) == 0 {
            guard info.st_uid == geteuid(), info.st_mode & S_IFMT == S_IFREG,
                  info.st_mode & 0o077 == 0 else { throw PolicyError.unproven }
            slots = try JSONDecoder().decode([Reference].self, from: Data(contentsOf: path))
            guard slots.count <= 2 else { throw PolicyError.unproven }
        } else {
            guard fresh, errno == ENOENT else { throw PolicyError.unproven }
            slots = []
            try persistVMReceipt(slots, named: name, in: directory)
        }
        try change(&slots)
        try persistVMReceipt(slots, named: name, in: directory)
    }

    func reserve(_ run: Reference) throws {
        try transact { slots in
            guard !slots.contains(where: { $0.instance == run.instance }) else {
                throw PolicyError.transition
            }
            guard slots.count < 2 else { throw ConfigurationError.guestLimit }
            slots.append(run)
        }
    }

    /// The caller has proved that the framework and its writer are stopped.
    func releaseStopped(_ run: Reference) throws {
        try transact { slots in slots.removeAll { $0 == run } }
    }
}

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

private func readOptional<T: Decodable>(_ type: T.Type, at url: URL) throws -> T? {
    var info = stat()
    if lstat(url.path, &info) != 0 && errno == ENOENT { return nil }
    _ = try ownedMacFile(url)
    return try JSONDecoder().decode(type, from: Data(contentsOf: url))
}

private func openRestore(_ media: Spec.RestoreBoot.Image) throws -> FileHandle {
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

private func copyRestore(_ media: Spec.RestoreBoot.Image, to url: URL) throws {
    let source = try openRestore(media)
    if fclonefileat(source.fileDescriptor, AT_FDCWD, url.path, 0) != 0 {
        let fd = open(url.path, O_WRONLY | O_CLOEXEC | O_CREAT | O_EXCL | O_NOFOLLOW, 0o400)
        guard fd >= 0 else { throw ConfigurationError.restoreUnverified }
        let copy = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        while let chunk = try source.read(upToCount: 1_048_576), !chunk.isEmpty {
            try copy.write(contentsOf: chunk)
        }
        try copy.synchronize()
    }
    guard chmod(url.path, 0o400) == 0 else { throw ConfigurationError.restoreUnverified }
    let local = Spec.RestoreBoot.Image(path: url.path, sha256: media.sha256)
    try verifyRestore(openRestore(local), against: media)
}

private struct RestoreRequirements: Sendable {
    let hardware: Data
    let cpus: Int
    let memory: UInt64
}

private func readRestoreRequirements(_ url: URL) async throws -> RestoreRequirements {
    try await withCheckedThrowingContinuation { continuation in
        VZMacOSRestoreImage.load(from: url) { result in
            do {
                guard let requirements = try result.get().mostFeaturefulSupportedConfiguration,
                      requirements.hardwareModel.isSupported else { throw ConfigurationError.restoreUnsupported }
                continuation.resume(returning: RestoreRequirements(hardware: requirements.hardwareModel.dataRepresentation,
                                                                    cpus: requirements.minimumSupportedCPUCount,
                                                                    memory: requirements.minimumSupportedMemorySize))
            } catch { continuation.resume(throwing: ConfigurationError.restoreUnsupported) }
        }
    }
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
    let image: URL?
    let directory: URL
    let run: Reference
    private let record: OwnedMacPlatform

    private static let platformName = "mac-platform.json"
    private nonisolated static let auxiliaryName = "mac-auxiliary.bin"

    static func prepare(_ spec: Spec, in directory: URL, run: Reference) async throws -> Self {
        guard let restore = spec.macOSRestore else { throw ConfigurationError.restoreRequired }
        let platformURL = directory.appendingPathComponent(platformName)
        let auxiliary = directory.appendingPathComponent(auxiliaryName)
        let image = directory.appendingPathComponent("mac-restore.ipsw")
        let prior = try readOptional(OwnedMacPlatform.self, at: platformURL)
        guard prior?.instance == run.instance || prior == nil else { throw ConfigurationError.invalidBase }
        let platform = VZMacPlatformConfiguration()
        let disk: FileHandle
        if let prior, let completion = prior.installed {
            guard completion.matches(auxiliary, owner: run.instance),
                  let hardware = VZMacHardwareModel(dataRepresentation: prior.hardware), hardware.isSupported,
                  let identity = VZMacMachineIdentifier(dataRepresentation: prior.identifier)
            else { throw ConfigurationError.invalidBase }
            _ = try ownedMacFile(directory.appendingPathComponent("disk.raw"))
            disk = try diskHandle(spec.disk, directory: directory)
            platform.hardwareModel = hardware
            platform.machineIdentifier = identity
            platform.auxiliaryStorage = VZMacAuxiliaryStorage(contentsOf: auxiliary)
            return Self(platform: platform, disk: disk, image: nil, directory: directory, run: run, record: prior)
        }

        let hardware = try await restoreHardware(restore, spec: spec)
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
            // A prior interrupted install can only reach this point after its
            // generation received framework stop proof. The partial disk is disposable.
            for path in ["disk.raw", "disk-identity.json", auxiliaryName, "mac-restore.ipsw"] {
                let url = directory.appendingPathComponent(path)
                if unlink(url.path) != 0 && errno != ENOENT { throw ConfigurationError.invalidBase }
            }
            try copyRestore(restore, to: image)
        }.value
        disk = try await Task.detached { try diskHandle(spec.disk, directory: directory) }.value
        platform.hardwareModel = hardware
        platform.machineIdentifier = identity
        platform.auxiliaryStorage = try VZMacAuxiliaryStorage(creatingStorageAt: auxiliary, hardwareModel: hardware)
        guard chmod(auxiliary.path, 0o600) == 0 else { throw ConfigurationError.invalidBase }
        return Self(platform: platform, disk: disk, image: image, directory: directory, run: run, record: record)
    }

    func finishInstallation() throws {
        let auxiliary = directory.appendingPathComponent(Self.auxiliaryName)
        let info = try ownedMacFile(auxiliary)
        let handle = try FileHandle(forWritingTo: auxiliary)
        try handle.synchronize()
        try handle.close()
        var completed = record
        completed.installed = MacInstallReceipt(run: run, auxiliaryDevice: info.st_dev, auxiliaryInode: info.st_ino)
        try persistVMReceipt(completed, named: Self.platformName, in: directory)
        if let image { _ = unlink(image.path) }
    }
}

@MainActor func preflightMacGuest(_ spec: Spec) async throws {
    guard let image = spec.macOSRestore else { throw ConfigurationError.restoreRequired }
    _ = try await restoreHardware(image, spec: spec)
}
#else
struct MacGuestMaterial {}
@MainActor func preflightMacGuest(_ spec: Spec) async throws {
    throw ConfigurationError.wrongOS
}
#endif
