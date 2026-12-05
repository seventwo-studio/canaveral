#![forbid(unsafe_code)]

//! Phase 0 types and deterministic state machine. See docs/core/foundation.md.

mod apply;
mod authorization;
mod credentials;
mod model;
mod store;

pub use apply::{
    apply, read_view, scan_changes, Reader, ReceiptKey, ReceiptPrincipal, Record, RecordKey,
    SetupRecord, Transaction,
};
pub use authorization::*;
pub use credentials::*;
pub use model::*;
pub use store::*;

#[cfg(any(test, feature = "testing"))]
pub mod testing;
