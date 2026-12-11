import CanaveralVMHelperCore
import CanaveralVMHelperPower

@MainActor final class PowerObserver {
    let service: Service
    private var watch: OpaquePointer?
    private var lastWake: UInt64 = 0
    nonisolated let fence: FenceWatch

    init(service: Service) { self.service = service; self.fence = service.fence }

    // The executable installs this process-lifetime registration once.
    func install() -> Bool {
        watch = canaveral_power_watch(Unmanaged.passUnretained(self).toOpaque()) { context, sleeping, token in
            guard let context else { return }
            let observer = Unmanaged<PowerObserver>.fromOpaque(context).takeUnretainedValue()
            if sleeping {
                guard let cycle = observer.fence.sleepPending() else {
                    Task { @MainActor in observer.acknowledgeUnarmedSleep(token) }
                    return
                }
                Task { @MainActor in await observer.sleep(cycle: cycle, acknowledgement: token) }
            } else {
                let status = observer.fence.sleepStatus()
                if !status.acknowledged { observer.fence.stopPending() }
                Task { @MainActor in await observer.wake(cycle: status.cycle, acknowledged: status.acknowledged) }
            }
        }
        return watch != nil
    }

    private func acknowledgeUnarmedSleep(_ token: Int) {
        if let watch { _ = canaveral_power_acknowledge(watch, token) }
    }

    private func sleep(cycle: UInt64, acknowledgement: Int) async {
        guard cycle > lastWake else { return }
        let paused = await service.prepareForSleep()
        guard cycle == fence.sleepStatus().cycle, cycle > lastWake else { return }
        if paused, let watch, canaveral_power_acknowledge(watch, acknowledgement) {
            fence.sleepAcknowledged(cycle)
        } else {
            await service.terminate()
        }
    }

    private func wake(cycle: UInt64, acknowledged: Bool) async {
        lastWake = max(lastWake, cycle)
        guard cycle == fence.sleepStatus().cycle else { return }
        await service.supervisor?.wake(acknowledged: acknowledged)
    }
}
