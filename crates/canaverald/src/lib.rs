#![cfg(unix)]
#![forbid(unsafe_code)]

//! HTTP control plane and local host supervision for Canaveral.

pub mod acme;
mod api;
mod asset_types;
mod auth;
mod capability_host;
#[doc(hidden)]
pub mod container_output;
pub mod control_features;
pub mod control_membership;
pub use control_membership::{ControlDomainEffect, ControlMembershipRequest, MembershipRefusal};
pub mod control_proof;
pub mod control_renewal;
mod cursor;
pub use capability_host::remote as capability_channel;
mod dashboard;
mod diagnostics;
mod host;
pub mod ingress;
mod limits;
pub mod reconcile;
mod transport;
mod watch;
pub mod workload_host;

pub use api::{
    router, router_with_capability_channel, router_with_connector, router_with_diagnostics,
    ApiConfig, HostnameTxtResolver, TxtLookup, API_ROUTES,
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
pub use diagnostics::{ControlSetReport, Diagnostics, UnconfirmedMember};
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
            StoreError::Unavailable => ErrorCode::Unavailable,
            StoreError::LossRetentionFull => ErrorCode::LossRetentionFull,
        }
        .into()
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let detail = (self.0 == ErrorCode::ControlMembershipRequired).then(|| {
            "Remove the learner from the control set first. For a voter, change its role through a control-set transition.".into()
        });
        self.problem_response(detail)
    }
}

impl ApiError {
    fn with_detail(self, detail: String) -> Response {
        self.problem_response(Some(detail))
    }

    fn problem_response(self, detail: Option<String>) -> Response {
        #[derive(serde::Serialize)]
        struct Body {
            #[serde(flatten)]
            problem: Problem,
            #[serde(skip_serializing_if = "Option::is_none")]
            detail: Option<String>,
        }
        let problem = Problem::from(self.0);
        let status = StatusCode::from_u16(problem.status).expect("fixed error status");
        let mut response = (status, Json(Body { problem, detail })).into_response();
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        );
        match self.0 {
            ErrorCode::RateLimited | ErrorCode::LossRetentionFull => {
                headers.insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
            }
            ErrorCode::CapabilityBusy | ErrorCode::LeaseKeyClaimRaced => {
                headers.insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
            }
            ErrorCode::HostnameVerificationLimited => {
                headers.insert(
                    header::RETRY_AFTER,
                    HeaderValue::from(canaveral_domain::HOSTNAME_FAILED_PROOF_INTERVAL),
                );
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
