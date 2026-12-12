import Darwin
import Foundation
import Virtualization

enum RestoreError: Error {
    case arguments, unsupported, differentVolume, cloneRefused(Int32)
}

@main struct AppleRestore {
    static func main() async {
        do {
            try await run(Array(CommandLine.arguments.dropFirst()))
        } catch {
            // Framework errors can contain private paths and URL query strings.
            switch error {
            case RestoreError.differentVolume:
                report("The restore and staging directory must be on the same volume.")
            case RestoreError.cloneRefused(let code):
                report("Restore clonefile failed with errno \(code).")
            default:
                report("Apple restore metadata or arguments could not be validated.")
            }
            exit(1)
        }
    }

    static func report(_ message: String) {
        FileHandle.standardError.write(Data((message + "\n").utf8))
    }

    static func run(_ arguments: [String]) async throws {
        switch arguments.first {
        case "clone" where arguments.count == 3:
            let source = arguments[1]
            let target = arguments[2]
            let parent = URL(fileURLWithPath: target).deletingLastPathComponent().path
            var input = stat()
            var directory = stat()
            guard Darwin.lstat(source, &input) == 0, (input.st_mode & S_IFMT) == S_IFREG,
                  Darwin.lstat(parent, &directory) == 0,
                  (directory.st_mode & S_IFMT) == S_IFDIR else { throw RestoreError.arguments }
            guard input.st_dev == directory.st_dev else { throw RestoreError.differentVolume }
            guard Darwin.clonefile(source, target, 0) == 0 else { throw RestoreError.cloneRefused(errno) }
            print("Restore staging verified: same volume and clonefile succeeded.")
        case "latest" where arguments.count == 1:
            let image = try await VZMacOSRestoreImage.latestSupported
            let url = image.url
            guard url.scheme == "https", url.user == nil, url.password == nil,
                  let host = url.host, host.hasSuffix(".apple.com") || host.hasSuffix(".cdn-apple.com")
            else { throw RestoreError.unsupported }
            print(url.absoluteString)
            try printMetadata(image)
        case "local" where arguments.count == 2:
            let url = URL(fileURLWithPath: arguments[1])
            let image: VZMacOSRestoreImage = try await withCheckedThrowingContinuation { continuation in
                VZMacOSRestoreImage.load(from: url) { continuation.resume(with: $0) }
            }
            try printMetadata(image)
        default:
            throw RestoreError.arguments
        }
    }

    static func printMetadata(_ image: VZMacOSRestoreImage) throws {
        guard let config = image.mostFeaturefulSupportedConfiguration,
              config.hardwareModel.isSupported else { throw RestoreError.unsupported }
        let version = image.operatingSystemVersion
        print("macOS \(version.majorVersion).\(version.minorVersion).\(version.patchVersion) build \(image.buildVersion)")
        print("Minimum CPU count: \(config.minimumSupportedCPUCount)")
        print("Minimum memory bytes: \(config.minimumSupportedMemorySize)")
    }
}
