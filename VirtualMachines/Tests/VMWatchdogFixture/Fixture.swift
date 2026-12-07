import CanaveralVMHelperCore
import Darwin
import Foundation

@main struct Fixture {
    @MainActor static func main() async throws {
        // If a regression prevents the watchdog from firing, leave no test
        // process behind, even after the watched parent exits.
        DispatchQueue.global().asyncAfter(deadline: .now() + .seconds(12)) { _exit(4) }
        switch Array(CommandLine.arguments.dropFirst()) {
        case ["deadline"]:
            let deadline = continuousNanoseconds() + 100_000_000
            let fence = FenceWatch(notice: { emit("deadline") })
            try fence.arm(instant: deadline, epoch: 1)
            emit("armed \(deadline)")
            withExtendedLifetime(fence) { blockActor() }
        case ["parent"]:
            let child = Process()
            child.executableURL = URL(fileURLWithPath: CommandLine.arguments[0])
            child.arguments = ["watch-parent"]
            child.standardInput = FileHandle.nullDevice
            child.standardOutput = FileHandle.standardOutput
            try child.run()
            // The test releases the parent via stdin only after its child has
            // reported readiness.
            guard readLine() == "exit" else { _exit(3) }
        case ["watch-parent"]:
            let fence = FenceWatch(notice: {}, hardExit: {
                emit("parent fallback")
                _exit(1)
            })
            guard let source = fence.observeParent(getppid(), token: UUID(), onExit: { emit("parent exit") })
            else { _exit(2) }
            emit("ready")
            withExtendedLifetime((fence, source)) { blockActor() }
        case let args where args.count == 4 && args[0] == "relay":
            let mode = args[1], directory = args[2], generation = args[3]
            let child = Process()
            child.executableURL = URL(fileURLWithPath: CommandLine.arguments[0])
            child.arguments = ["watch-relay", mode, directory, generation]
            child.standardInput = FileHandle.nullDevice
            child.standardOutput = FileHandle.standardOutput
            try child.run()
            guard readLine() == "exit" else { _exit(3) }
        case let args where args.count == 4 && args[0] == "watch-relay":
            let mode = args[1], directory = args[2], generation = args[3]
            try await watchRelay(mode, directory: URL(fileURLWithPath: directory), generation: UUID(uuidString: generation)!)
        default:
            _exit(2)
        }
    }

    @MainActor private static func watchRelay(_ mode: String, directory: URL, generation: UUID) async throws {
        var local: [Int32] = [-1, -1]
        var guest: [Int32] = [-1, -1]
        guard socketpair(AF_UNIX, SOCK_STREAM, 0, &local) == 0,
              socketpair(AF_UNIX, SOCK_STREAM, 0, &guest) == 0,
              fcntl(guest[0], F_SETFL, O_NONBLOCK) == 0 else { _exit(2) }
        let frameworkDescriptor = dup(guest[0])
        guard frameworkDescriptor >= 0 else { _exit(2) }
            let drained = DispatchSemaphore(value: 0)
        let pump = RelayPump(local: local[0], peer: guest[0]) { drained.signal() }
        let model = RelayGuest(pump: pump, frameworkDescriptor: frameworkDescriptor)
        let supervisor = Supervisor(guest: model, supervised: false)
        try await supervisor.resume()
        // A framework-owned duplicate keeps its original status flags.
        guard fcntl(frameworkDescriptor, F_GETFL) & O_NONBLOCK != 0 else { _exit(6) }
        var sent: UInt8 = 42
        var received: UInt8 = 0
        guard write(local[1], &sent, 1) == 1, read(guest[1], &received, 1) == 1, received == sent,
              write(guest[1], &sent, 1) == 1, read(local[1], &received, 1) == 1, received == sent else { _exit(6) }
        if mode == "half-closed" {
            shutdown(local[1], SHUT_WR)
            guard read(guest[1], &received, 1) == 0 else { _exit(6) }
        }
        let (parent, parentEvent) = AsyncStream<Void>.makeStream()
        let (deadline, deadlineEvent) = AsyncStream<Void>.makeStream()
        let fence = FenceWatch(notice: { deadlineEvent.yield() })
        guard let source = fence.observeParent(getppid(), token: UUID(), onExit: { parentEvent.yield() })
        else { _exit(2) }
        emit("ready")
        var parentIterator = parent.makeAsyncIterator()
        _ = await parentIterator.next()
        emit("parent exit")
        if mode == "closed-before-deadline" { close(local[1]) }
            guard await supervisor.detach(), supervisor.state == .paused else { _exit(6) }
        let due = continuousNanoseconds()
        try fence.arm(instant: due, epoch: 1) { try supervisor.arm(instant: due, epoch: 1) }
        var deadlineIterator = deadline.makeAsyncIterator()
        _ = await deadlineIterator.next()
        guard await supervisor.tick(), supervisor.stopConfirmed else { _exit(6) }
        let finished = await withCheckedContinuation { complete in
            DispatchQueue.global().async {
                complete.resume(returning: drained.wait(timeout: .now() + .milliseconds(500)) == .success)
            }
        }
        guard finished else { _exit(6) }
        try persistFrameworkStopProof(generation, in: directory)
        emit("proof")
        withExtendedLifetime((fence, source)) {}
        _exit(0)
    }

    @MainActor private final class RelayGuest: Guest {
        let pump: RelayPump
        var frameworkDescriptor: Int32?
        var state: GuestState = .configured

        init(pump: RelayPump, frameworkDescriptor: Int32) {
            self.pump = pump
            self.frameworkDescriptor = frameworkDescriptor
        }

        func start() async throws { state = .running }
        func pause() async throws { state = .paused }
        func resume() async throws { state = .running }
        func stop() async throws { disconnectRelay(); state = .stopped }

        func disconnectRelay() {
            pump.stop()
            if let frameworkDescriptor { close(frameworkDescriptor); self.frameworkDescriptor = nil }
        }
    }

    private static func emit(_ line: String) {
        try? FileHandle.standardOutput.write(contentsOf: Data((line + "\n").utf8))
    }

    @MainActor private static func blockActor() -> Never {
        DispatchSemaphore(value: 0).wait()
        _exit(5)
    }
}
