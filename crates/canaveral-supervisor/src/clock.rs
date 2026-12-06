use crate::Instant;
use std::sync::Mutex;
use uuid::Uuid;

/// A suspend-counting native clock and its operating-system boot identity.
pub struct BootClock {
    origin: Uuid,
    last: Mutex<u64>,
}

impl BootClock {
    pub fn open() -> Option<Self> {
        let origin = native::boot()?;
        (!origin.is_nil()).then_some(Self {
            origin,
            last: Mutex::new(0),
        })
    }

    pub fn sample(&self) -> Option<(Uuid, Instant)> {
        self.sample_with(native::elapsed_nanos)
    }

    /// Resolution can yield equal consecutive samples. Callers must establish
    /// progress over a separate interval before granting authority.
    pub fn sample_non_decreasing(&self) -> Option<(Uuid, Instant)> {
        self.observe(native::elapsed_nanos, false)
    }

    fn sample_with(&self, elapsed: impl FnOnce() -> Option<u64>) -> Option<(Uuid, Instant)> {
        self.observe(elapsed, true)
    }

    fn observe(
        &self,
        elapsed: impl FnOnce() -> Option<u64>,
        require_progress: bool,
    ) -> Option<(Uuid, Instant)> {
        let mut last = self.last.lock().ok()?;
        let elapsed = elapsed()?;
        if elapsed < *last || (require_progress && elapsed == *last) {
            return None;
        }
        *last = elapsed;
        Some((self.origin, Instant(elapsed)))
    }
}

#[cfg(target_os = "linux")]
mod native {
    use uuid::Uuid;

    pub(super) fn boot() -> Option<Uuid> {
        std::fs::read_to_string("/proc/sys/kernel/random/boot_id")
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    pub(super) fn elapsed_nanos() -> Option<u64> {
        let mut time = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: the OS writes a timespec into valid storage.
        if unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut time) } != 0 {
            return None;
        }
        u64::try_from(time.tv_sec)
            .ok()?
            .checked_mul(1_000_000_000)?
            .checked_add(time.tv_nsec.try_into().ok()?)
    }
}

#[cfg(target_os = "macos")]
mod native {
    use uuid::Uuid;

    pub(super) fn boot() -> Option<Uuid> {
        let mut buffer = [0u8; 64];
        let mut size = buffer.len();
        // SAFETY: the OS receives a buffer of exactly the supplied size.
        if unsafe {
            libc::sysctlbyname(
                c"kern.bootsessionuuid".as_ptr(),
                buffer.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        } != 0
        {
            return None;
        }
        std::str::from_utf8(buffer.get(..size)?)
            .ok()?
            .trim_end_matches('\0')
            .parse()
            .ok()
    }

    pub(super) fn elapsed_nanos() -> Option<u64> {
        #[repr(C)]
        struct Timebase {
            numer: u32,
            denom: u32,
        }
        unsafe extern "C" {
            fn mach_continuous_time() -> u64;
            fn mach_timebase_info(info: *mut Timebase) -> i32;
        }
        // SAFETY: the OS writes a timebase into valid storage.
        let mut scale = Timebase { numer: 0, denom: 0 };
        if unsafe { mach_timebase_info(&mut scale) } != 0 {
            return None;
        }
        // SAFETY: this clock reading takes no arguments.
        let ticks = unsafe { mach_continuous_time() };
        (u128::from(ticks) * u128::from(scale.numer))
            .checked_div(scale.denom.into())?
            .try_into()
            .ok()
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod native {
    pub(super) fn boot() -> Option<uuid::Uuid> {
        None
    }

    pub(super) fn elapsed_nanos() -> Option<u64> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stalled_and_reversed_samples_are_refused_and_a_forward_jump_is_retained() {
        let first = Uuid::from_u128(1);
        let clock = BootClock {
            origin: first,
            last: Mutex::new(0),
        };
        assert_eq!(clock.sample_with(|| Some(10)), Some((first, Instant(10))));
        assert_eq!(clock.sample_with(|| Some(10)), None);
        assert_eq!(clock.sample_with(|| Some(9)), None);
        assert_eq!(
            clock.observe(|| Some(10), false),
            Some((first, Instant(10)))
        );
        assert_eq!(clock.observe(|| Some(9), false), None);
        assert_eq!(clock.sample_with(|| None), None);
        assert_eq!(
            clock.sample_with(|| Some(90_000_000_010)),
            Some((first, Instant(90_000_000_010)))
        );
        let second = Uuid::from_u128(2);
        let restarted = BootClock {
            origin: second,
            last: Mutex::new(0),
        };
        assert_eq!(
            restarted.sample_with(|| Some(1)),
            Some((second, Instant(1)))
        );
    }

    #[test]
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn native_boot_origin_survives_reopen() {
        let (before_boot, before) = BootClock::open().unwrap().sample().unwrap();
        let (after_boot, after) = BootClock::open().unwrap().sample().unwrap();
        assert_eq!(before_boot, after_boot);
        assert!(after >= before);
    }
}
