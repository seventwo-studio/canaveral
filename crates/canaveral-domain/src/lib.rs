#![forbid(unsafe_code)]

//! Phase 0 types and deterministic state machine. See docs/core/foundation.md.

mod apply;
mod authorization;
mod cluster;
mod credentials;
mod ephemeral;
mod host_contact;
mod lease;
mod model;
mod permanent;
mod remote_service;
mod routes;
mod scheduler;
mod store;
mod wire;

pub use apply::{
    apply, read_view, scan_changes, validate_setup_note, LeaseCredential, Maintenance, PruneTarget,
    Reader, ReceiptBudget, ReceiptKey, ReceiptPrincipal, ReceiptQueue, Record, RecordKey,
    SetupRecord, Transaction, PRUNE_LIMIT, RECEIPT_QUOTA, RECEIPT_REPLAY_WINDOW,
};
pub use authorization::*;
pub use cluster::*;
pub use credentials::*;
pub use ephemeral::*;
pub use host_contact::HostContact;
pub use lease::*;
pub use model::*;
pub use permanent::*;
pub use remote_service::*;
pub use routes::{HttpRoute, HTTP_ROUTES};
pub use scheduler::*;
pub use store::*;
pub use wire::{WatchMessage, WatchRefusal};

#[cfg(any(test, feature = "testing"))]
pub mod testing;

mod storage;
pub use storage::*;
