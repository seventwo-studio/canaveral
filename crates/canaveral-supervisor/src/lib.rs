//! Deterministic host-side self-stop for protected VMs.

mod driver;
mod record;
pub mod renewal;
mod state;
mod timing;

pub use driver::{Dispatch, DriverBinding, DriverWaitClock};
pub use record::{FileStore, FirstPlacement, Record, RecordError, Store};
pub use state::{
    Admission, AppliedPlacement, ClockOrigin, Command, Completion, Condition, Config, Decision,
    EmergencyStopResult, Event, Grant, Machine, Outcome, Placement, PlacementAuthority,
    ProtectedLeaseExpired, Report, Request, Target, UnsupportedAuthority,
};
pub use timing::{Deadline, Instant, InvalidTiming, Timing, TimingLimits};
