import CanaveralVMHelperCore
import CryptoKit
import Darwin
import Foundation
import Virtualization

enum ConfigurationError: String, Error {
    case unsupportedBoot = "unsupported_boot"
    case invalidSpec = "unsupported_or_invalid_vm_spec"
    case invalidBase = "base_image_verification_failed"
}

struct Spec: Decodable, Sendable {
    struct Disk: Decodable, Sendable { let base: String; let sha256: [UInt8] }
    struct Kernel: Decodable, Sendable { let kernel: String; let initrd: String?; let command_line: String }
    enum Boot: Decodable, Sendable {
        case kernel(Kernel), efi, macOS
        init(from decoder: Decoder) throws {
            if let value = try? decoder.singleValueContainer().decode(String.self) {
                switch value {
                case "Efi": self = .efi
                case "MacOs": self = .macOS
                default: throw ConfigurationError.unsupportedBoot
                }
            } else {
                struct Direct: Decodable { let Kernel: Kernel }
                self = .kernel(try Direct(from: decoder).Kernel)
            }
        }
    }
    enum Network: Decodable, Sendable {
        case none, named(String)
        init(from decoder: Decoder) throws {
            if (try? decoder.singleValueContainer().decode(String.self)) == "None" { self = .none }
            else {
                struct Named: Decodable { let NamedAttachment: String }
                self = .named(try Named(from: decoder).NamedAttachment)
            }
        }
    }
    let architecture: String
    let vcpus: Int
    let memory_mib: UInt64
    let disk: Disk
    let boot: Boot
    let network: Network
    let serial_log: Bool
    let agent_channel: Bool
}

private func checkedFile(_ handle: FileHandle, readOnly: Bool) throws -> stat {
    var info = stat()
    guard fstat(handle.fileDescriptor, &info) == 0,
          (info.st_mode & S_IFMT) == S_IFREG,
          !readOnly || (info.st_mode & 0o222) == 0
    else { throw ConfigurationError.invalidBase }
    return info
}

/// Copy bytes from the verified descriptor into the disposable disk. The
/// writable handle stays open from staging through framework attachment.
private func diskHandle(_ disk: Spec.Disk, directory: URL) throws -> FileHandle {
    let path = directory.appendingPathComponent("disk.raw")
    let flags = O_RDWR | O_CLOEXEC | O_NOFOLLOW
    let existing = open(path.path, flags)
    if existing >= 0 {
        let handle = FileHandle(fileDescriptor: existing, closeOnDealloc: true)
        _ = try checkedFile(handle, readOnly: false)
        return handle
    }
    guard errno == ENOENT, disk.base.hasPrefix("/") else { throw ConfigurationError.invalidBase }
    let sourceDescriptor = open(disk.base, O_RDONLY | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK)
    guard sourceDescriptor >= 0 else { throw ConfigurationError.invalidBase }
    let source = FileHandle(fileDescriptor: sourceDescriptor, closeOnDealloc: true)
    let before = try checkedFile(source, readOnly: true)
    let scratch = directory.appendingPathComponent(".disk-\(UUID().uuidString)")
    let cloneStatus = fclonefileat(sourceDescriptor, AT_FDCWD, scratch.path, 0)
    defer { _ = unlink(scratch.path) }
    let destination: FileHandle
    var hash = SHA256()
    if cloneStatus == 0 {
        guard chmod(scratch.path, 0o600) == 0 else { throw ConfigurationError.invalidBase }
        let fd = open(scratch.path, flags)
        guard fd >= 0 else { throw ConfigurationError.invalidBase }
        destination = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        while let chunk = try destination.read(upToCount: 1024 * 1024), !chunk.isEmpty { hash.update(data: chunk) }
    } else {
        let fd = open(scratch.path, flags | O_CREAT | O_EXCL, 0o600)
        guard fd >= 0 else { throw ConfigurationError.invalidBase }
        destination = FileHandle(fileDescriptor: fd, closeOnDealloc: true)
        while let chunk = try source.read(upToCount: 1024 * 1024), !chunk.isEmpty {
            hash.update(data: chunk)
            try destination.write(contentsOf: chunk)
        }
    }
    let after = try checkedFile(source, readOnly: true)
    guard before.st_dev == after.st_dev, before.st_ino == after.st_ino,
          before.st_size == after.st_size, before.st_ctimespec.tv_sec == after.st_ctimespec.tv_sec,
          before.st_ctimespec.tv_nsec == after.st_ctimespec.tv_nsec,
          Array(hash.finalize()) == disk.sha256
    else { throw ConfigurationError.invalidBase }
    try destination.seek(toOffset: 0)
    try destination.synchronize()
    guard rename(scratch.path, path.path) == 0 else { throw ConfigurationError.invalidBase }
    return destination
}

@MainActor final class VirtualGuest: Guest {
    let vm: VZVirtualMachine
    private let disk: FileHandle
    private let diskPath: URL
    private var started = false
    private var agent: AgentRelay?

    init(spec: Spec, directory: URL) throws {
        #if arch(arm64)
        let nativeArchitecture = "aarch64"
        #else
        let nativeArchitecture = "x86_64"
        #endif
        guard spec.architecture == nativeArchitecture,
              spec.vcpus > 0, spec.memory_mib <= UInt64.max / 1_048_576,
              VZVirtualMachine.isSupported else { throw ConfigurationError.invalidSpec }
        let config = VZVirtualMachineConfiguration()
        config.cpuCount = spec.vcpus
        config.memorySize = spec.memory_mib * 1_048_576
        config.platform = VZGenericPlatformConfiguration()
        switch spec.boot {
        case .kernel(let boot):
            guard boot.kernel.hasPrefix("/"), boot.initrd?.hasPrefix("/") ?? true else {
                throw ConfigurationError.invalidSpec
            }
            let loader = VZLinuxBootLoader(kernelURL: URL(fileURLWithPath: boot.kernel))
            loader.initialRamdiskURL = boot.initrd.map { URL(fileURLWithPath: $0) }
            loader.commandLine = boot.command_line
            config.bootLoader = loader
        case .efi:
            let path = directory.appendingPathComponent("efi.fd")
            let loader = VZEFIBootLoader()
            if FileManager.default.fileExists(atPath: path.path) {
                loader.variableStore = VZEFIVariableStore(url: path)
            } else {
                loader.variableStore = try VZEFIVariableStore(creatingVariableStoreAt: path)
            }
            config.bootLoader = loader
            let display = VZVirtioGraphicsDeviceConfiguration()
            display.scanouts = [VZVirtioGraphicsScanoutConfiguration(widthInPixels: 1024, heightInPixels: 768)]
            config.graphicsDevices = [display]
        case .macOS:
            throw ConfigurationError.unsupportedBoot
        }
        disk = try diskHandle(spec.disk, directory: directory)
        diskPath = directory.appendingPathComponent("disk.raw")
        try Self.verifyDisk(path: diskPath, against: disk)
        let attachment = try VZDiskImageStorageDeviceAttachment(url: diskPath, readOnly: false,
                                                                cachingMode: .uncached, synchronizationMode: .full)
        try Self.verifyDisk(path: diskPath, against: disk)
        config.storageDevices = [VZVirtioBlockDeviceConfiguration(attachment: attachment)]
        if spec.serial_log {
            let path = directory.appendingPathComponent("serial.log")
            let port = VZVirtioConsoleDeviceSerialPortConfiguration()
            port.attachment = try VZFileSerialPortAttachment(url: path, append: true)
            config.serialPorts = [port]
        }
        if spec.agent_channel { config.socketDevices = [VZVirtioSocketDeviceConfiguration()] }
        if case .named(let name) = spec.network {
            guard let interface = VZBridgedNetworkInterface.networkInterfaces.first(where: { $0.identifier == name }) else {
                throw ConfigurationError.invalidSpec
            }
            let device = VZVirtioNetworkDeviceConfiguration()
            device.attachment = VZBridgedNetworkDeviceAttachment(interface: interface)
            config.networkDevices = [device]
        }
        config.entropyDevices = [VZVirtioEntropyDeviceConfiguration()]
        try config.validate()
        vm = VZVirtualMachine(configuration: config)
        if spec.agent_channel {
            guard let socket = vm.socketDevices.first as? VZVirtioSocketDevice else { throw ConfigurationError.invalidSpec }
            agent = try AgentRelay(path: directory.appendingPathComponent("agent.sock").path, device: socket)
        }
    }

    var state: GuestState {
        switch vm.state {
        case .stopped: started ? .stopped : .configured
        case .running: .running
        case .paused: .paused
        case .stopping: .stopping
        default: .unknown
        }
    }
    private static func verifyDisk(path: URL, against disk: FileHandle) throws {
        let pinned = try checkedFile(disk, readOnly: false)
        var named = stat()
        guard lstat(path.path, &named) == 0, named.st_mode & S_IFMT == S_IFREG,
              named.st_dev == pinned.st_dev, named.st_ino == pinned.st_ino
        else { throw ConfigurationError.invalidBase }
    }

    func start() async throws {
        try Self.verifyDisk(path: diskPath, against: disk)
        started = true
        try await vm.start()
    }
    func pause() async throws { try await vm.pause() }
    func resume() async throws { try await vm.resume() }
    func stop() async throws { if vm.state != .stopped { try await vm.stop() } }
}
