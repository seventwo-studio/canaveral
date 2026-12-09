use crate::{NodeActor, Object, ProjectScope, Timestamp, Version};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    net::{IpAddr, Ipv4Addr},
};
use uuid::Uuid;

pub const MAX_INGRESS_BINDS: usize = 32;
pub const MAX_INGRESS_PORT_RANGES: usize = 64;
pub const MAX_INGRESS_NODES_PER_ROUTE: usize = 64;
pub const MAX_INGRESS_LISTENERS_PER_NODE: u16 = 512;
pub const MAX_INGRESS_ROUTES_PER_PROJECT: u16 = 256;
pub const INGRESS_REFRESH_WINDOW_MILLIS: u64 = 5_000;
pub const INGRESS_FASTEST_REFRESH_MILLIS: u64 = 700;
pub const INGRESS_OBSERVATION_SECONDS: u64 = 3;
pub const INGRESS_ACK_BUDGET_MILLIS: u64 = 250;

// Reserve one committed-clock tick and room for acknowledgement and preparation.
const STATUS_REFRESH_BUDGET_MILLIS: u64 =
    INGRESS_OBSERVATION_SECONDS * 1_000 - 1_000 - INGRESS_ACK_BUDGET_MILLIS - 500;
pub const MIN_INGRESS_REFRESHES_PER_FIVE_SECONDS: u16 =
    INGRESS_REFRESH_WINDOW_MILLIS.div_ceil(STATUS_REFRESH_BUDGET_MILLIS) as u16;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IngressPortRange {
    pub first: u16,
    pub last: u16,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IngressLimits {
    pub project_routes: u16,
    pub project_connections: u16,
    pub node_listeners: u16,
    pub node_connections: u16,
    pub node_refreshes_per_five_seconds: u16,
    #[serde(default = "default_idle_seconds")]
    pub connection_idle_seconds: u32,
}

pub const MAX_INGRESS_IDLE_SECONDS: u32 = 86_400;

const fn default_idle_seconds() -> u32 {
    60
}

impl IngressLimits {
    pub fn refresh_interval_millis(self) -> u64 {
        INGRESS_FASTEST_REFRESH_MILLIS.max(
            INGRESS_REFRESH_WINDOW_MILLIS
                .div_ceil(u64::from(self.node_refreshes_per_five_seconds.max(1))),
        )
    }
}

impl Default for IngressLimits {
    fn default() -> Self {
        Self {
            project_routes: 16,
            project_connections: 1_024,
            node_listeners: 64,
            node_connections: 8_192,
            node_refreshes_per_five_seconds: 64,
            connection_idle_seconds: default_idle_seconds(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IngressBind {
    pub node_id: Uuid,
    pub addresses: Vec<IpAddr>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IngressAttachment {
    pub node: NodeActor,
    pub addresses: Vec<IpAddr>,
    pub assignment_id: Uuid,
    pub address: Ipv4Addr,
    pub slice_generation: Version,
    // Any grant issued for this listener must first extend this watermark.
    pub grant_deadline: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub withdrawal_requested: bool,
    pub withdrawn: bool,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IngressClaim {
    pub route: Object,
    pub route_generation: Version,
    pub generation: Version,
    pub port: u16,
    pub withdrawal_reason: Option<IngressReason>,
    pub attachments: Vec<IngressAttachment>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IngressStatus {
    pub route_id: Uuid,
    pub port: Option<u16>,
    pub claim_generation: Option<Version>,
    pub state: IngressState,
    pub reason: IngressReason,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IngressState {
    Inert,
    Pending,
    Serving,
    Withdrawing,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IngressReason {
    PublicationRequired,
    ListenerPending,
    Serving,
    BackendUnresolved,
    NoReadyReplica,
    NodeUnavailable,
    NodeBindingWithdrawn,
    BindAddressRevoked,
    DelegationRevoked,
    WithdrawalPending,
    ProjectConnectionShareExhausted,
    NodeConnectionLimitExhausted,
    ConnectionSharePending,
    DescriptorLimitInsufficient,
    ListenerAddressInUse,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum IngressQuery {
    Limits,
    Addresses { node_id: Uuid },
    Delegation { project: ProjectScope },
    Permission { member: Object },
    Publication { route: Object },
}

pub const INGRESS_PROJECTION_VERSION: u8 = 2;
pub const INGRESS_GRANT_SECONDS: u64 = 25;
pub const INGRESS_ACTIVATION_MARGIN_SECONDS: u64 = 11;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IngressBackend {
    pub permit: Version,
    pub node: NodeActor,
    pub slice_generation: Version,
    pub slice_base: Ipv4Addr,
    pub address: Ipv4Addr,
    pub port: u16,
    pub valid_until: Timestamp,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IngressPublication {
    pub route: Object,
    pub generation: Version,
    pub port: u16,
    pub addresses: Vec<IpAddr>,
    pub assignment_id: Uuid,
    pub source: Ipv4Addr,
    pub source_slice_generation: Version,
    pub project_connections: u16,
    pub backends: Vec<IngressBackend>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IngressRetirement {
    pub route: Object,
    pub generation: Version,
}

/// The node may install this exact packet-gated source attachment. No public
/// listener or backend permit is issued until the slice is committed routed.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IngressPreparation {
    pub listener: IngressRetirement,
    pub assignment_id: Uuid,
    pub source: Ipv4Addr,
    pub source_slice_generation: Version,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IngressProjection {
    pub version: u8,
    pub node: NodeActor,
    pub revision: Version,
    pub clock: Timestamp,
    pub grant_deadline: Timestamp,
    pub limits: IngressLimits,
    pub publications: Vec<IngressPublication>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preparations: Vec<IngressPreparation>,
    pub withdrawals: Vec<IngressRetirement>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hostname_challenges: Vec<HostnameChallengeGrant>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hostname_http: Vec<HostnameHttpGrant>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hostname_https: Vec<HostnameHttpsGrant>,
}

/// Serving authority for one exact hostname. The certificate reference carries
/// no key material and is matched against the authenticated delivery.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostnameHttpsGrant {
    pub listener: IngressRetirement,
    pub hostname: String,
    pub addresses: Vec<IpAddr>,
    pub certificate: crate::HostnameCertificate,
    pub hostname_connections: u16,
    pub project_connections: u16,
}

/// Exact name and reserved addresses authorized on the node's shared HTTP port.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostnameHttpGrant {
    pub listener: IngressRetirement,
    pub hostname: String,
    pub addresses: Vec<IpAddr>,
}

pub const MAX_INGRESS_OBSERVATIONS: usize = 32;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IngressRuntimeState {
    NoReadyReplica,
    DescriptorLimitInsufficient,
    ListenerAddressInUse,
    Listening,
    ProjectConnectionShareExhausted,
    NodeConnectionLimitExhausted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct IngressObservation {
    pub listener: IngressRetirement,
    pub state: IngressRuntimeState,
}

/// Challenge installed on every projected port-80 address for this recipient.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HostnameChallengeGrant {
    pub listener: IngressRetirement,
    pub attempt_id: Uuid,
    pub hostname: String,
    pub addresses: Vec<IpAddr>,
    pub response: crate::HostnameChallengeResponse,
}

/// A complete observation contains only the installation-wide claim generation
/// for each route. Grouping by state keeps all 512 reports within one frame.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum IngressObservations {
    Legacy(Vec<IngressObservation>),
    Complete(BTreeMap<IngressRuntimeState, Vec<Version>>),
}

impl Default for IngressObservations {
    fn default() -> Self {
        Self::Legacy(Vec::new())
    }
}

impl From<Vec<IngressObservation>> for IngressObservations {
    fn from(observations: Vec<IngressObservation>) -> Self {
        Self::Legacy(observations)
    }
}
