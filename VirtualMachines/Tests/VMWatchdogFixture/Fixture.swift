import CanaveralVMHelperCore
import Darwin
import Foundation

@main struct Fixture {
    @MainActor static func main() throws {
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
        default:
            _exit(2)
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
