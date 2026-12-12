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
pub use native::{check_namespace_routes, host_route, LinuxAdapter, LinuxClock, LinuxConfig};
#[cfg(target_os = "linux")]
pub use netlink::RouteChanges;
#[cfg(target_os = "linux")]
pub use wire::{MatchedRoute, OWNED_ROUTE_PROTOCOL};

#[cfg(target_os = "linux")]
fn context<T>(result: std::io::Result<T>, operation: impl std::fmt::Display) -> std::io::Result<T> {
    result.map_err(|error| std::io::Error::new(error.kind(), format!("{operation}: {error}")))
}
