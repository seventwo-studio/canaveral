//! Linux kernel WireGuard and the managed transport boundary.
#[cfg(any(target_os = "linux", test))]
mod program;
#[cfg(any(target_os = "linux", test))]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod wire;

#[cfg(target_os = "linux")]
mod gate;
#[cfg(target_os = "linux")]
mod native;
#[cfg(target_os = "linux")]
mod netlink;

#[cfg(target_os = "linux")]
pub use native::{LinuxAdapter, LinuxClock, LinuxConfig};
