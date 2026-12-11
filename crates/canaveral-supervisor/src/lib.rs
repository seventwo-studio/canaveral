//! Deterministic host-side self-stop for protected VMs.

mod driver;
mod inventory;
mod record;
pub mod renewal;
mod state;
mod timing;

pub use driver::{Dispatch, DriverBinding, DriverWaitClock, RenewalClient, StorageStopAttempt};
pub use inventory::{Arm, Dispatched, Inventory};
pub use record::{
    Containment, FileStore, FirstPlacement, Record, RecordError, Store, EXPIRY_BATCH,
};
pub use state::{
    Admission, AppliedPlacement, ClockOrigin, Command, Completion, Condition, Config, Decision,
    EmergencyStopResult, Event, Grant, Machine, Outcome, Placement, PlacementAuthority,
    ProtectedLeaseExpired, Report, Request, Target, UnsupportedAuthority,
};
pub use timing::{Deadline, Instant, InvalidTiming, Timing, TimingLimits};
