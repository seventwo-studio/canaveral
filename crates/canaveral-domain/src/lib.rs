#![forbid(unsafe_code)]

//! Phase 0 types and deterministic state machine. See docs/core/foundation.md.

mod apply;
mod authorization;
mod cluster;
mod credentials;
mod ephemeral;
mod host_contact;
mod hostname;
mod hostname_keys;
mod hostname_order;
mod ingress;
mod lease;
mod model;
mod permanent;
mod remote_service;
mod routes;
mod scheduler;
mod store;
mod wire;

pub use apply::{
    apply, committed_host_networks, committed_project_network, disjoint_workload_range,
    host_project_networks, ingress_limits, project_member_address, read_view,
    routed_project_slices, scan_changes, validate_setup_note, HostProjectNetwork, LeaseCredential,
    Maintenance, ProjectNetwork, ProjectNetworkSlice, PruneTarget, Reader, ReceiptBudget,
    ReceiptKey, ReceiptPrincipal, ReceiptQueue, Record, RecordKey, RetiredProjectAddress,
    SetupRecord, Transaction, MAX_HOST_PROJECT_NETWORKS, PRUNE_LIMIT, RECEIPT_QUOTA,
    RECEIPT_REPLAY_WINDOW,
};
pub use authorization::*;
pub use cluster::*;
pub use credentials::*;
pub use ephemeral::*;
pub use host_contact::HostContact;
pub use hostname::*;
pub use hostname_keys::*;
pub use hostname_order::*;
pub use ingress::*;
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

pub mod container_output;
