#![cfg(unix)]
#![forbid(unsafe_code)]

//! HTTP control plane and local host supervision for Canaveral.

mod api;
mod asset_types;
mod auth;
mod capability_host;
pub mod control_proof;
mod cursor;
pub use capability_host::remote as capability_channel;
mod dashboard;
mod diagnostics;
mod host;
mod limits;
pub mod reconcile;
mod transport;
mod watch;
pub mod workload_host;

pub use api::{
    router, router_with_capability_channel, router_with_connector, ApiConfig, API_ROUTES,
};
pub use capability_host::{
    AgentConnection, CapabilityCall, CapabilityCaller, CapabilityFuture, CapabilityHop,
    CapabilityProvider, CapabilityResult, DisplayImage, DisplayStream, FileTransferRoute,
    HostCapabilityProvider, LifecycleAttempt, LifecycleAuthority, LifecycleDriver,
    LifecycleObservation, LifecycleOperation, LifecyclePower, LifecycleProvider, LifecycleSequence,
    LifecycleStatus, NetworkEvent, NetworkHandle, NetworkOperation, ProviderBindings, RfbEndpoint,
    RfbProvider, RfbSocket, SshBinding, SshCredential, SshEndpoint, SshHostKey, SshKey,
    SshProjectSecret, SshProvider, SshSecretResolver, SshSocket, SshTransports, SshUnresolved,
    TargetAdvertisement, TargetConnector,
};
pub use dashboard::embedded_digest;
pub use diagnostics::Diagnostics;
pub use host::{initialise, initialise_durable, inventory, Bootstrap, NodeIdentity};
pub use limits::Limits;
pub use transport::{
    serve, serve_with_diagnostics, serve_with_workloads, BoundListener, ListenConfig,
};
pub use watch::ChangeSignal;

use axum::{
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use canaveral_domain::{ErrorCode, Problem, StoreError, Timestamp};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug)]
pub(crate) struct ApiError(ErrorCode);

type ApiResult<T> = Result<T, ApiError>;

impl From<ErrorCode> for ApiError {
    fn from(code: ErrorCode) -> Self {
        Self(code)
    }
}

impl From<StoreError> for ApiError {
    fn from(error: StoreError) -> Self {
        match error {
            StoreError::Corrupt => ErrorCode::Internal,
            StoreError::Unavailable | StoreError::LossRetentionFull => ErrorCode::Unavailable,
        }
        .into()
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let problem = Problem::from(self.0);
        let status = StatusCode::from_u16(problem.status).expect("fixed error status");
        let mut response = (status, Json(problem)).into_response();
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        );
        match self.0 {
            ErrorCode::RateLimited => {
                headers.insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
            }
            ErrorCode::CapabilityBusy | ErrorCode::LeaseKeyClaimRaced => {
                headers.insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
            }
            _ => {}
        }
        response
    }
}

fn now() -> Timestamp {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
