import CanaveralVMHelperPower

@MainActor final class PowerObserver {
    let service: Service
    private var watch: OpaquePointer?

    init(service: Service) { self.service = service }

    // The executable installs this process-lifetime registration once.
    func install() -> Bool {
        watch = canaveral_power_watch(Unmanaged.passUnretained(self).toOpaque()) { context, sleeping, token in
            guard let context else { return }
            let observer = Unmanaged<PowerObserver>.fromOpaque(context).takeUnretainedValue()
            Task { @MainActor in await observer.handle(sleeping: sleeping, acknowledgement: token) }
        }
        return watch != nil
    }

    private func handle(sleeping: Bool, acknowledgement: Int) async {
        if sleeping {
            if await service.prepareForSleep(), let watch {
                canaveral_power_acknowledge(watch, acknowledgement)
            } else {
                await service.terminate()
            }
        } else {
            await service.supervisor?.wake()
        }
    }
}
