import Darwin
import Foundation

/// Publish only after a framework stop or proof that this generation never ran.
public func persistFrameworkStopProof(_ generation: UUID, in directory: URL) throws {
    try persistVMReceipt(generation.uuidString.lowercased(), named: "framework-stopped.json", in: directory)
}

public func persistVMReceipt<T: Encodable>(_ value: T, named name: String, in directory: URL) throws {
    let path = directory.appendingPathComponent(name)
    let stage = directory.appendingPathComponent(".receipt-\(UUID().uuidString)")
    let bytes = try JSONEncoder().encode(value)
    let stagingFD = open(stage.path, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC | O_NOFOLLOW, 0o600)
    guard stagingFD >= 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
    defer { try? FileManager.default.removeItem(at: stage) }
    let descriptor = FileHandle(fileDescriptor: stagingFD, closeOnDealloc: true)
    try descriptor.write(contentsOf: bytes)
    try descriptor.synchronize()
    try descriptor.close()
    guard rename(stage.path, path.path) == 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
    try syncVMReceiptDirectory(directory)
}

public func syncVMReceiptDirectory(_ directory: URL) throws {
    let fd = open(directory.path, O_RDONLY | O_CLOEXEC)
    guard fd >= 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
    defer { close(fd) }
    guard fsync(fd) == 0 else { throw POSIXError(POSIXErrorCode(rawValue: errno) ?? .EIO) }
}
