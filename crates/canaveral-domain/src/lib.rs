#![forbid(unsafe_code)]

//! Phase 0 types and deterministic state machine. See docs/core/foundation.md.

mod apply;
mod authorization;
mod cluster;
mod credentials;
mod host_contact;
mod lease;
mod model;
mod routes;
mod scheduler;
mod store;
mod wire;

pub use apply::{
    apply, read_view, scan_changes, validate_setup_note, Maintenance, PruneTarget, Reader,
    ReceiptKey, ReceiptPrincipal, Record, RecordKey, SetupRecord, Transaction, PRUNE_LIMIT,
    RECEIPT_QUOTA, RECEIPT_REPLAY_WINDOW,
};
pub use authorization::*;
pub use cluster::*;
pub use credentials::*;
pub use host_contact::HostContact;
pub use lease::*;
pub use model::*;
pub use routes::{HttpRoute, HTTP_ROUTES};
pub use scheduler::*;
pub use store::*;
pub use wire::{WatchMessage, WatchRefusal};

#[cfg(any(test, feature = "testing"))]
pub mod testing;
