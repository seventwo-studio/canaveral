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

private func readOptional<T: Decodable>(_ type: T.Type, at url: URL) throws -> T? {
    var info = stat()
    if lstat(url.path, &info) != 0 && errno == ENOENT { return nil }
    _ = try ownedMacFile(url)
    return try JSONDecoder().decode(type, from: Data(contentsOf: url))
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

func copyRestore(_ media: Spec.RestoreBoot.Image, to url: URL) throws {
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
            finish(.failure(ConfigurationError.restoreUnsupported))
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

func stageRestore(_ image: Spec.RestoreBoot.Image, in directory: URL) throws -> Spec.RestoreBoot.Image {
    let staging = directory.appendingPathComponent(".restore-\(UUID().uuidString)")
    guard mkdir(staging.path, 0o700) == 0 else { throw ConfigurationError.restoreUnverified }
    let path = staging.appendingPathComponent("restore.ipsw")
    do { try copyRestore(image, to: path) }
    catch { try? FileManager.default.removeItem(at: staging); throw error }
    return Spec.RestoreBoot.Image(path: path.path, sha256: image.sha256)
}

@MainActor func inspectStagedRestore<T>(_ image: Spec.RestoreBoot.Image, in directory: URL,
    inspect: (Spec.RestoreBoot.Image) async throws -> T) async throws -> (Spec.RestoreBoot.Image, T) {
    let staged = try await Task.detached { try stageRestore(image, in: directory) }.value
    do { return (staged, try await inspect(staged)) }
    catch {
        try? FileManager.default.removeItem(at: URL(fileURLWithPath: staged.path).deletingLastPathComponent())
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
    let image: URL?
    let directory: URL
    let run: Reference

    private static let platformName = "mac-platform.json"
    private nonisolated static let auxiliaryName = "mac-auxiliary.bin"

    static func prepare(_ spec: Spec, in directory: URL, run: Reference) async throws -> Self {
        guard let restore = spec.macOSRestore else { throw ConfigurationError.restoreRequired }
        let platformURL = directory.appendingPathComponent(platformName)
        let auxiliary = directory.appendingPathComponent(auxiliaryName)
        let prior = try readOptional(OwnedMacPlatform.self, at: platformURL)
        guard prior?.instance == run.instance || prior == nil else { throw ConfigurationError.invalidBase }
        let platform = VZMacPlatformConfiguration()
        let disk: FileHandle
        if let prior, let completion = try installedReceipt(prior, in: directory) {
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
        let (staged, hardware) = try await inspectStagedRestore(restore, in: directory) {
            try await restoreHardware($0, spec: spec)
        }
        let image = URL(fileURLWithPath: staged.path)
        var ready = false
        defer { if !ready { try? FileManager.default.removeItem(at: image.deletingLastPathComponent()) } }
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
        }.value
        disk = try await Task.detached { try diskHandle(spec.disk, directory: directory) }.value
        platform.hardwareModel = hardware
        platform.machineIdentifier = identity
        platform.auxiliaryStorage = try VZMacAuxiliaryStorage(creatingStorageAt: auxiliary, hardwareModel: hardware)
        guard chmod(auxiliary.path, 0o600) == 0 else { throw ConfigurationError.invalidBase }
        ready = true
        return Self(platform: platform, disk: disk, image: image, directory: directory, run: run)
    }

    private static func installedReceipt(_ platform: OwnedMacPlatform, in directory: URL) throws -> MacInstallReceipt? {
        for path in try FileManager.default.contentsOfDirectory(at: directory, includingPropertiesForKeys: nil)
            where path.lastPathComponent.hasPrefix("mac-install-") {
            guard let status = try readOptional(MacInstallOutcome.self, at: path), status.state == .installed else { continue }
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
        if state == .installed, let image { try? FileManager.default.removeItem(at: image.deletingLastPathComponent()) }
    }
}

@MainActor func preflightMacGuest(_ spec: Spec) async throws {
    guard let image = spec.macOSRestore else { throw ConfigurationError.restoreRequired }
    let (staged, _) = try await inspectStagedRestore(image, in: FileManager.default.temporaryDirectory) {
        try await restoreHardware($0, spec: spec)
    }
    try FileManager.default.removeItem(at: URL(fileURLWithPath: staged.path).deletingLastPathComponent())
}
#else
struct MacGuestMaterial {}
@MainActor func preflightMacGuest(_ spec: Spec) async throws {
    throw ConfigurationError.wrongOS
}
#endif
