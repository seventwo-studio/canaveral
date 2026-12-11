import CanaveralVMHelperCore
import CryptoKit
import Darwin
import Foundation
import struct OSLog.Logger
import Virtualization

private let installLog = Logger(subsystem: "studio.seventwo.canaveral.vmhelper", category: "install")

enum ConfigurationError: String, Error {
    case unsupportedBoot = "unsupported_boot"
    case invalidSpec = "unsupported_or_invalid_vm_spec"
    case invalidBase = "base_image_verification_failed"
    case restoreRequired = "mac_os_restore_required"
    case restoreUnverified = "mac_os_restore_unverified"
    case restoreCloneUnavailable = "mac_os_restore_clone_unavailable"
    case restoreUnsupported = "mac_os_restore_unsupported"
    case restoreTimedOut = "mac_os_restore_timed_out"
    case wrongOS = "wrong_guest_os"
    case guestLimit = "mac_os_guest_limit_reached"
    case slotJournalUnavailable = "mac_os_slot_journal_unavailable"
}

struct Spec: Codable, Sendable {
    struct Disk: Codable, Sendable { let base: String; let sha256: [UInt8] }
    struct Kernel: Codable, Sendable {
        let kernel: String
        let initrd: String?
        let command_line: String

        private enum CodingKeys: String, CodingKey { case kernel, initrd, command_line }
        func encode(to encoder: Encoder) throws {
            var fields = encoder.container(keyedBy: CodingKeys.self)
            try fields.encode(kernel, forKey: .kernel)
            try fields.encode(initrd, forKey: .initrd)
            try fields.encode(command_line, forKey: .command_line)
        }
    }
    struct RestoreBoot: Codable, Sendable {
        struct Image: Codable, Sendable {
            enum StagingPolicy: String, Codable, CaseIterable, Sendable {
                case copyFallback = "copy-fallback"
                case cloneOnly = "clone-only"
            }

            let path: String
            let sha256: [UInt8]
            var staging_policy: StagingPolicy? = nil

            var stagingPolicy: StagingPolicy { staging_policy ?? .copyFallback }
        }
        let restore: Image
    }
    enum Boot: Codable, Sendable {
        case kernel(Kernel), efi, macOS, macOSRestore(RestoreBoot), unknown
        private enum Tag: String, CodingKey { case Kernel, MacOsRestore }
        init(from decoder: Decoder) throws {
            if let value = try? decoder.singleValueContainer().decode(String.self) {
                switch value {
                case "Efi": self = .efi
                case "MacOs": self = .macOS
                default: self = .unknown
                }
            } else {
                let fields = try decoder.container(keyedBy: Tag.self)
                if let restore = try fields.decodeIfPresent(RestoreBoot.self, forKey: .MacOsRestore) {
                    self = .macOSRestore(restore)
                } else {
                    self = try fields.decodeIfPresent(Kernel.self, forKey: .Kernel).map(Self.kernel) ?? .unknown
                }
            }
        }
        func encode(to encoder: Encoder) throws {
            switch self {
            case .kernel(let boot):
                var fields = encoder.container(keyedBy: Tag.self)
                try fields.encode(boot, forKey: .Kernel)
            case .macOSRestore(let boot):
                var fields = encoder.container(keyedBy: Tag.self)
                try fields.encode(boot, forKey: .MacOsRestore)
            case .efi, .macOS, .unknown:
                var value = encoder.singleValueContainer()
                switch self {
                case .efi: try value.encode("Efi")
                case .macOS: try value.encode("MacOs")
                default: try value.encode("Unknown")
                }
            }
        }
    }
    enum Network: Codable, Sendable {
        case none, named(String), unknown
        private enum Tag: String, CodingKey { case NamedAttachment }
        init(from decoder: Decoder) throws {
            if let value = try? decoder.singleValueContainer().decode(String.self) {
                self = value == "None" ? .none : .unknown
            } else {
                let fields = try decoder.container(keyedBy: Tag.self)
                self = try fields.decodeIfPresent(String.self, forKey: .NamedAttachment).map(Self.named) ?? .unknown
            }
        }
        func encode(to encoder: Encoder) throws {
            switch self {
            case .named(let name):
                var fields = encoder.container(keyedBy: Tag.self)
                try fields.encode(name, forKey: .NamedAttachment)
            case .none, .unknown:
                var value = encoder.singleValueContainer()
                if case .none = self { try value.encode("None") }
                else { try value.encode("Unknown") }
            }
        }
    }
    var isKnown: Bool {
        if case .unknown = boot { return false }
        if case .unknown = network { return false }
        return architecture == "x86_64" || architecture == "aarch64"
    }
    let architecture: String
    let vcpus: Int
    let memory_mib: UInt64
    let disk: Disk
    let boot: Boot
    let network: Network
    let serial_log: Bool
    let agent_channel: Bool
    let additional_devices: [String]?

    var macOSRestore: RestoreBoot.Image? {
        if case .macOSRestore(let boot) = boot { return boot.restore }
        return nil
    }
}

private func checkedFile(_ handle: FileHandle, readOnly: Bool) throws -> stat {
    var info = stat()
    guard fstat(handle.fileDescriptor, &info) == 0,
          (info.st_mode & S_IFMT) == S_IFREG,
          !readOnly || (info.st_mode & 0o222) == 0
    else { throw ConfigurationError.invalidBase }
    return info
}

private struct DiskIdentity: Codable, Equatable {
    let device: Int32
    let inode: UInt64
    let size: Int64
    let base_sha256: [UInt8]

    init(_ info: stat, base: [UInt8]) {
        device = info.st_dev
        inode = info.st_ino
        size = info.st_size
        base_sha256 = base
    }
}

/// Copy bytes from the verified base descriptor into the disposable disk.
/// The writable handle stays open from staging through framework attachment.
func diskHandle(_ disk: Spec.Disk, directory: URL) throws -> FileHandle {
    let path = directory.appendingPathComponent("disk.raw")
    let flags = O_RDWR | O_CLOEXEC | O_NOFOLLOW | O_NONBLOCK
    let existing = open(path.path, flags)
    if existing >= 0 {
        let handle = FileHandle(fileDescriptor: existing, closeOnDealloc: true)
        let info = try checkedFile(handle, readOnly: false)
        let bytes = try Data(contentsOf: directory.appendingPathComponent("disk-identity.json"))
        let recorded = try JSONDecoder().decode(DiskIdentity.self, from: bytes)
        guard info.st_uid == geteuid(), info.st_mode & 0o077 == 0,
              recorded == DiskIdentity(info, base: disk.sha256) else { throw ConfigurationError.invalidBase }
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
    let identity = DiskIdentity(try checkedFile(destination, readOnly: false), base: disk.sha256)
    try JSONEncoder().encode(identity).write(to: directory.appendingPathComponent("disk-identity.json"), options: .atomic)
    guard rename(scratch.path, path.path) == 0 else { throw ConfigurationError.invalidBase }
    return destination
}

@MainActor final class VirtualGuest: MacInstallerCancellation {
    let vm: VZVirtualMachine
    private let disk: FileHandle
    private let diskPath: URL
    private var started = false
    private var agent: AgentRelay?
    #if arch(arm64)
    private let macMedia: MacGuestMaterial?

    private var installed: Bool
    #endif

    init(spec: Spec, directory: URL, preparedDisk: FileHandle, macMedia: MacGuestMaterial? = nil) throws {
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
        #if arch(arm64)
        self.macMedia = macMedia
        installed = macMedia?.image == nil
        #endif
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
        case .macOSRestore:
            #if arch(arm64)
            guard let macMedia else { throw ConfigurationError.restoreRequired }
            config.platform = macMedia.platform
            config.bootLoader = VZMacOSBootLoader()
            let graphics = VZMacGraphicsDeviceConfiguration()
            graphics.displays = [VZMacGraphicsDisplayConfiguration(widthInPixels: 1024, heightInPixels: 768, pixelsPerInch: 110)]
            config.graphicsDevices = [graphics]
            #else
            throw ConfigurationError.wrongOS
            #endif
        case .macOS, .unknown:
            throw ConfigurationError.unsupportedBoot
        }
        disk = preparedDisk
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
        do { try await vm.start() }
        catch let error as VZError where error.code == .virtualMachineLimitExceeded {
            throw PolicyError.guestLimit
        }
        agent?.resume()
    }
    func pause() async throws { try await vm.pause() }
    func resume() async throws {
        try await vm.resume()
        agent?.resume()
    }
    func disconnectRelay() { agent?.suspend() }
    func stop() async throws {
        agent?.suspend()
        if vm.state == .stopped { return }
        guard vm.canStop else { throw PolicyError.unproven }
        try await vm.stop()
    }

    let installOperation = MacInstallerOperation()

    var requiresInstallation: Bool {
        #if arch(arm64)
        !installed
        #else
        false
        #endif
    }

    func install() async throws {
        #if arch(arm64)
        guard let macMedia, let image = macMedia.image, !installed else { return }
        try Self.verifyDisk(path: diskPath, against: disk)
        let installer = try image.withVerifiedURL {
            VZMacOSInstaller(virtualMachine: vm, restoringFromImageAt: $0)
        }
        let observation = MacInstallVMObservation(vm)
        defer { withExtendedLifetime(observation) {} }
        do {
            try await installOperation.run(installer) {
                installLog.notice("checking for install halt; framework state=\(self.vm.state.rawValue, privacy: .public)")
                return await observation.stop.wait()
            }
        }
        catch let error as VZError where error.code == .virtualMachineLimitExceeded {
            throw PolicyError.guestLimit
        }
        #else
        throw ConfigurationError.wrongOS
        #endif
    }

    func recordInstallation(_ phase: InstallPhase, reason: PolicyError?) throws {
        #if arch(arm64)
        guard let macMedia else { throw ConfigurationError.wrongOS }
        if phase == .installed { try disk.synchronize() }
        try macMedia.recordInstallation(phase, reason: reason)
        if phase == .installed { installed = true }
        #endif
    }
}

/// A delegate or a state notification can wake the waiter. Only the current
/// framework state supplies proof, including when a notification arrives early.
@MainActor final class MacInstallStopWait {
    private let events: AsyncStream<Void>
    let changed: AsyncStream<Void>.Continuation
    private let isStopped: () -> Bool

    init(isStopped: @escaping () -> Bool) {
        (events, changed) = AsyncStream.makeStream(bufferingPolicy: .bufferingNewest(1))
        self.isStopped = isStopped
    }

    func wait(for budget: Duration = .seconds(2)) async -> Bool {
        if isStopped() { return true }
        let deadline = ContinuousClock.now + budget
        let changed = self.changed
        let timeout = Task {
            do {
                try await ContinuousClock().sleep(until: deadline)
                changed.finish()
            } catch {}
        }
        defer {
            timeout.cancel()
            changed.finish()
        }
        for await _ in events {
            guard ContinuousClock.now < deadline else { break }
            if isStopped() { return true }
        }
        // Confirm the current state at the cutoff even if a notification
        // was coalesced with the deadline.
        return isStopped()
    }
}

#if arch(arm64)
@MainActor private final class MacInstallVMObservation: NSObject, VZVirtualMachineDelegate {
    let stop: MacInstallStopWait
    private nonisolated let changed: AsyncStream<Void>.Continuation
    private var observation: NSKeyValueObservation?

    init(_ vm: VZVirtualMachine) {
        let stop = MacInstallStopWait { vm.state == .stopped }
        self.stop = stop
        let changed = stop.changed
        self.changed = changed
        super.init()
        vm.delegate = self
        // Explicit framework stops may have a state notification without a
        // guest-initiated stop delegate event.
        observation = vm.observe(\.state, options: [.new]) { _, change in
            if let state = change.newValue {
                installLog.notice("install framework state=\(state.rawValue, privacy: .public)")
            }
            changed.yield(())
        }
    }

    nonisolated func guestDidStop(_ virtualMachine: VZVirtualMachine) {
        installLog.notice("install guest-stop delegate called")
        changed.yield(())
    }

    nonisolated func virtualMachine(_ virtualMachine: VZVirtualMachine, didStopWithError error: any Error) {
        installLog.error("install error-stop delegate called; code=\((error as NSError).code, privacy: .public)")
        changed.yield(())
    }
}
#endif

@MainActor protocol MacInstaller {
    var progress: Progress { get }
    func beginInstallation(_ completion: @escaping MacInstallerOperation.Completion)
}

#if arch(arm64)
extension VZMacOSInstaller: MacInstaller {
    func beginInstallation(_ completion: @escaping MacInstallerOperation.Completion) {
        let report: @MainActor @Sendable (Result<Void, Error>) -> Void = { result in
            let state = self.virtualMachine.state.rawValue
            let progress = self.progress.fractionCompleted
            switch result {
            case .success:
                installLog.notice("installer callback succeeded; state=\(state, privacy: .public) progress=\(progress, privacy: .public)")
            case .failure(let error):
                installLog.error("installer callback failed; state=\(state, privacy: .public) progress=\(progress, privacy: .public) code=\((error as NSError).code, privacy: .public)")
            }
        }
        install { result in
            // Virtualization invokes this callback on the VM's main queue.
            MainActor.assumeIsolated { report(result) }
            completion(result)
        }
    }
}
#endif

@MainActor final class MacInstallerOperation {
    typealias Completion = @Sendable (Result<Void, Error>) -> Void
    private var active: Progress?

    func run(_ installer: any MacInstaller, waitForStop: () async -> Bool) async throws {
        guard active == nil else { throw PolicyError.transition }
        active = installer.progress
        do {
            defer { active = nil }
            try await withCheckedThrowingContinuation { (completion: CheckedContinuation<Void, Error>) in
                installer.beginInstallation { completion.resume(with: $0) }
            }
        }
        guard await waitForStop() else {
            installLog.error("installer callback succeeded; framework stop wait expired")
            throw PolicyError.installOutcomeUnavailable
        }
        installLog.notice("installer callback succeeded; framework halt verified")
    }

    /// False means no framework operation has started, or its callback ran.
    /// The supervisor fences the task before asking it to cancel.
    @discardableResult func cancel() -> Bool {
        guard let active else { return false }
        if !active.isCancelled { active.cancel() }
        return true
    }
}

@MainActor protocol MacInstallerCancellation: Guest {
    var installOperation: MacInstallerOperation { get }
}

extension MacInstallerCancellation {
    func cancelInstallation() { installOperation.cancel() }
}
