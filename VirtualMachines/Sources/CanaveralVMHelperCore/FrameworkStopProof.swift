import Darwin
import Foundation

/// Publish only after a framework stop or proof that this generation never ran.
public func persistFrameworkStopProof(_ generation: UUID, in directory: URL) throws {
    let path = directory.appendingPathComponent("framework-stopped.json")
    let stage = directory.appendingPathComponent(".stopped-\(UUID().uuidString)")
    defer { try? FileManager.default.removeItem(at: stage) }
    try JSONEncoder().encode(generation.uuidString.lowercased()).write(to: stage, options: .withoutOverwriting)
    let descriptor = try FileHandle(forWritingTo: stage)
    try descriptor.synchronize()
    try descriptor.close()
    guard rename(stage.path, path.path) == 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
    let fd = open(directory.path, O_RDONLY | O_CLOEXEC)
    guard fd >= 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
    defer { close(fd) }
    guard fsync(fd) == 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
}
