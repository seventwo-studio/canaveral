//! Deterministic host-side self-stop for protected VMs.

mod driver;
mod inventory;
mod record;
mod state;
mod timing;

pub use driver::{Dispatch, DriverBinding, DriverWaitClock};
pub use inventory::{Arm, Dispatched, Inventory};
pub use record::{Containment, FileStore, FirstPlacement, Record, RecordError, Store};
pub use state::{
    Admission, AppliedPlacement, ClockOrigin, Command, Completion, Condition, Config, Decision,
    EmergencyStopResult, Event, Grant, Machine, Outcome, Placement, Report, Request, Target,
    UnsupportedAuthority, VerifiedEnvelope,
};
pub use timing::{Deadline, Instant, InvalidTiming, Timing, TimingLimits};
