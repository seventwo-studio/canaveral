//! Node mesh authority carried by the enrolment TLS connection.
use super::*;
#[cfg(any(test, target_os = "linux"))]
use canaveral_mesh::{
    Adapter, AppliedRevision, ContinuousClock, Gate, Mesh, Peer, PeerIdentity, PeerPlan,
    RevisionStore,
};
use canaveral_mesh::{Scope, MAX_PEERS};
#[cfg(any(test, target_os = "linux"))]
use std::{
    collections::{BTreeMap, BTreeSet},
    net::Ipv6Addr,
};
use std::{net::IpAddr, path::PathBuf};
#[cfg(test)]
pub(super) mod tests;
mod worker;
pub(crate) use worker::Worker;

pub(super) const REPLY_BYTES: usize = 512 * 1024;

#[cfg(target_os = "linux")]
fn worker_error(stage: &'static str, error: &canaveral_mesh::MeshError) {
    match error {
        canaveral_mesh::MeshError::Adapter(cause)
        | canaveral_mesh::MeshError::Journal(cause)
        | canaveral_mesh::MeshError::NeedsOperator(cause) => {
            tracing::warn!(stage, %error, %cause, "mesh worker error");
        }
        _ => tracing::warn!(stage, %error, "mesh worker error"),
    }
}
#[cfg(any(test, target_os = "linux"))]
const GRANT_DURATION: Duration = Duration::from_secs(20);
/// First wait after a failed repair; it doubles per consecutive failure.
#[cfg(any(test, target_os = "linux"))]
const REPAIR_RETRY_FIRST: Duration = Duration::from_secs(2);
#[cfg(any(test, target_os = "linux"))]
const REPAIR_RETRY_MAX: Duration = Duration::from_secs(30);
/// How often a repair that keeps failing is reported again at warning level.
#[cfg(any(test, target_os = "linux"))]
const REPAIR_REMINDER: Duration = Duration::from_secs(60);
const KEY_FILE: &str = "mesh-key.json";
const STATUS_FILE: &str = "mesh-status.json";
const CONTACT_INTERVAL: Duration = Duration::from_secs(5);
/// How often the daemon refreshes the status report from the worker.
const STATUS_REFRESH: Duration = Duration::from_millis(500);
/// How long a status report may serve admission-dependent answers: three
/// refreshes, so one slow worker reply does not interrupt them.
#[cfg(any(test, target_os = "linux"))]
const REPORT_FRESHNESS: Duration = Duration::from_millis(1500);
const PROBE_PORT: u16 = 51821;

#[derive(Clone)]
pub(crate) struct Config {
    pub advertise: Option<SocketAddr>,
    pub listen_port: u16,
    pub interface: String,
    pub socket: PathBuf,
}

impl Config {
    pub(crate) fn member(self) -> MemberMesh {
        let (probe, requests) = probe_channel();
        MemberMesh {
            config: self,
            probe,
            requests,
        }
    }

    pub(crate) fn validate(&self) -> Result<(), Failure> {
        if self
            .advertise
            .is_some_and(|endpoint| !valid_mesh_endpoint(endpoint))
            || matches!(self.listen_port, 0 | PROBE_PORT)
            || self.interface.is_empty()
            || self.interface.len() >= 16
            || !self
                .interface
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return Err(local("invalid mesh listener configuration"));
        }
        Ok(())
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct LocalKey {
    private: [u8; 32],
    /// Only a new local key may request replacement of the committed key.
    pending: bool,
    first_use: bool,
    previous_public: Option<[u8; 32]>,
}

impl Drop for LocalKey {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.private.zeroize();
    }
}

impl LocalKey {
    pub(super) fn generate() -> Result<Self, Failure> {
        let mut private = [0; 32];
        getrandom::fill(&mut private).map_err(|_| local("could not generate mesh key"))?;
        Ok(Self {
            private,
            pending: true,
            first_use: true,
            previous_public: None,
        })
    }

    fn public(&self) -> [u8; 32] {
        curve25519_dalek::montgomery::MontgomeryPoint::mul_base_clamped(self.private).to_bytes()
    }

    pub(super) fn public_string(&self) -> String {
        STANDARD.encode(self.public())
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IdentityFile {
    subject: SubjectId,
    key: LocalKey,
}

impl IdentityFile {
    pub(super) fn open_or_create(
        directory: &Path,
        subject: SubjectId,
        pending: Option<LocalKey>,
    ) -> Result<Self, Failure> {
        let path = directory.join(KEY_FILE);
        if let Some(record) = load::<Self>(&path)? {
            if record.subject != subject
                || pending.is_some_and(|pending| pending.public() != record.key.public())
            {
                return Err(local("local mesh key belongs to a different enrolment"));
            }
            return Ok(record);
        }
        let key = match pending {
            Some(key) => key,
            None => LocalKey::generate()?,
        };
        let record = Self { subject, key };
        save(&path, &record, false)?;
        Ok(record)
    }

    fn published(&mut self, directory: &Path) -> Result<(), Failure> {
        if self.key.pending || self.key.first_use {
            let record = Self {
                subject: self.subject,
                key: LocalKey {
                    pending: false,
                    first_use: false,
                    previous_public: None,
                    ..self.key.clone()
                },
            };
            save(&directory.join(KEY_FILE), &record, true)?;
            *self = record;
        }
        Ok(())
    }

    pub(crate) fn rotate(directory: &Path) -> Result<(), Failure> {
        let _lock = member::lock_state(directory)?;
        let path = directory.join(KEY_FILE);
        let mut record = load::<Self>(&path)?.ok_or_else(|| local("no local mesh identity"))?;
        if record.key.pending {
            return Err(local("the current mesh key is still pending publication"));
        }
        let mut next = LocalKey::generate()?;
        next.first_use = record.key.first_use;
        next.previous_public = Some(record.key.public());
        record.key = next;
        save(&path, &record, true)
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    pub nonce: Uuid,
    pub public_key: [u8; 32],
    pub endpoint: SocketAddr,
    pub publish_new_key: bool,
    pub previous_public: Option<[u8; 32]>,
    pub floor: Option<u64>,
    pub applied: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PlannedPeer {
    node: Uuid,
    incarnation: u64,
    public_key: String,
    endpoint: SocketAddr,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Plan {
    recipient: SubjectId,
    scope: Scope,
    revision: u64,
    nonce: Uuid,
    peers: Vec<PlannedPeer>,
    project_networks: ProjectNetworkProjection,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProjectNetworkProjection {
    version: u8,
    routes: Vec<ProjectNetworkRoute>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectNetworkRoute {
    node: NodeActor,
    prefix: canaveral_mesh::ProjectPrefix,
}

impl Default for ProjectNetworkProjection {
    fn default() -> Self {
        Self {
            version: 1,
            routes: Vec::new(),
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProjectGuard {
    pub(super) boot: Uuid,
    pub(super) device: u64,
    pub(super) inode: u64,
}

fn unavailable() -> Failure {
    Failure::Api(ErrorCode::Unavailable)
}

fn invalid() -> Failure {
    Failure::Api(ErrorCode::InvalidRequest)
}

pub(super) fn replacement(
    node: &Node,
    request: &Request,
) -> Result<Option<PublicNodeIdentity>, Failure> {
    if request.nonce.is_nil()
        || !valid_mesh_endpoint(request.endpoint)
        || request.public_key == [0; 32]
        || request.applied > request.floor
    {
        return Err(invalid());
    }
    let before = &node.cluster.identity;
    let mut next = before.clone();
    next.mesh_public_key = STANDARD.encode(request.public_key);
    let already_provisioned = before
        .endpoints
        .iter()
        .any(|endpoint| endpoint.starts_with(MESH_ENDPOINT_PREFIX));
    if next.mesh_public_key != before.mesh_public_key
        && (!request.publish_new_key
            || (already_provisioned
                && request
                    .previous_public
                    .is_none_or(|prior| mesh_key(&before.mesh_public_key) != Some(prior))))
    {
        return Err(Failure::Api(ErrorCode::InvalidCredentials));
    }
    next.endpoints
        .retain(|endpoint| !endpoint.starts_with(MESH_ENDPOINT_PREFIX));
    if next.endpoints.len() == 16 {
        return Err(invalid());
    }
    next.endpoints
        .push(format!("{MESH_ENDPOINT_PREFIX}{}", request.endpoint));
    Ok((&next != before).then_some(next))
}

fn planned(node: &Node) -> Option<PlannedPeer> {
    if node.cluster.state != NodeState::Active
        || (!node.cluster.roles.control && node.cluster.roles.host.is_empty())
    {
        return None;
    }
    let identity = &node.cluster.identity;
    if !identity
        .endpoints
        .iter()
        .any(|value| value.starts_with(MESH_ENDPOINT_PREFIX))
    {
        return None;
    }
    let Some(endpoint) = identity.mesh_endpoint() else {
        tracing::warn!(node_id = %node.id, condition = "mesh_endpoint_invalid", "ignoring invalid mesh publication");
        return None;
    };
    Some(PlannedPeer {
        node: node.id,
        incarnation: node.cluster.incarnation,
        public_key: identity.mesh_public_key.clone(),
        endpoint,
    })
}

fn mesh_key(value: &str) -> Option<[u8; 32]> {
    STANDARD.decode(value).ok()?.try_into().ok()
}

impl Plan {
    pub(super) fn project(
        recipient: SubjectId,
        scope: Scope,
        revision: u64,
        nodes: &[Node],
        request: &Request,
    ) -> Result<Self, Failure> {
        if scope.installation != recipient.installation_id || scope.epoch != EPOCH {
            return Err(unavailable());
        }
        let mut peers = Vec::new();
        let mut admitted = false;
        for node in nodes {
            let Some(peer) = planned(node) else { continue };
            if peer.node == recipient.node_id {
                admitted = peer.incarnation == recipient.incarnation
                    && mesh_key(&peer.public_key) == Some(request.public_key)
                    && peer.endpoint == request.endpoint;
            } else {
                peers.push(peer);
                if peers.len() > MAX_PEERS {
                    return Err(unavailable());
                }
            }
        }
        if !admitted {
            return Err(Failure::Api(ErrorCode::InvalidCredentials));
        }
        Ok(Self {
            recipient,
            scope,
            revision,
            nonce: request.nonce,
            peers,
            project_networks: ProjectNetworkProjection::default(),
        })
    }

    pub(super) fn add_project_networks(
        &mut self,
        slices: Vec<ProjectNetworkSlice>,
    ) -> Result<(), Failure> {
        for slice in slices {
            if self.peers.iter().any(|peer| {
                peer.node == slice.node.node_id && peer.incarnation == slice.node.incarnation
            }) {
                let prefix =
                    canaveral_mesh::ProjectPrefix::try_from(slice.base).map_err(|_| invalid())?;
                self.project_networks.routes.push(ProjectNetworkRoute {
                    node: slice.node,
                    prefix,
                });
            }
        }
        Ok(())
    }

    fn check_binding(&self, subject: SubjectId, nonce: Uuid) -> Result<(), Failure> {
        if self.recipient != subject
            || self.scope.installation != subject.installation_id
            || self.scope.epoch != EPOCH
            || self.revision == 0
            || self.nonce != nonce
            || self.peers.len() > MAX_PEERS
            || self.project_networks.version != 1
            || self.project_networks.routes.len() > MAX_PEERS * MAX_HOST_PROJECT_NETWORKS
        {
            return Err(invalid());
        }
        Ok(())
    }

    #[cfg(any(test, target_os = "linux"))]
    fn for_request(self, subject: SubjectId, nonce: Uuid) -> Result<PeerPlan, Failure> {
        self.check_binding(subject, nonce)?;
        let mut peers = BTreeMap::new();
        for peer in self.peers {
            if peer.node.is_nil() || peer.incarnation == 0 || !valid_mesh_endpoint(peer.endpoint) {
                return Err(invalid());
            }
            let public_key = mesh_key(&peer.public_key).ok_or_else(invalid)?;
            let identity = PeerIdentity {
                node: peer.node,
                incarnation: peer.incarnation,
                public_key,
            };
            let entry = Peer {
                identity,
                overlay_addresses: [overlay_address(self.scope.installation, peer.node)].into(),
                candidate_endpoints: [peer.endpoint].into(),
                // This slice uses direct paths. Relay authority must be proved separately.
                may_relay: false,
                rotation: None,
            };
            if peers.insert(peer.node, entry).is_some() {
                return Err(invalid());
            }
        }
        let mut project_prefixes = BTreeMap::<_, BTreeSet<_>>::new();
        let mut assigned = BTreeSet::new();
        for route in self.project_networks.routes {
            if peers
                .get(&route.node.node_id)
                .is_none_or(|peer| peer.identity.incarnation != route.node.incarnation)
                || !assigned.insert(route.prefix)
            {
                return Err(invalid());
            }
            let slices = project_prefixes.entry(route.node.node_id).or_default();
            if slices.len() == MAX_HOST_PROJECT_NETWORKS {
                return Err(invalid());
            }
            slices.insert(route.prefix);
        }
        Ok(PeerPlan {
            project_prefixes,
            installation: self.scope.installation,
            epoch: self.scope.epoch,
            revision: self.revision,
            peers,
        })
    }
}

#[cfg(any(test, target_os = "linux"))]
pub(super) fn overlay_address(installation: Uuid, node: Uuid) -> IpAddr {
    let mut address = [0; 16];
    let installation_hash = ring::digest::digest(&ring::digest::SHA256, installation.as_bytes());
    let node_hash = ring::digest::digest(&ring::digest::SHA256, node.as_bytes());
    address[0] = 0xfd;
    address[1..6].copy_from_slice(&installation_hash.as_ref()[..5]);
    address[6..].copy_from_slice(&node_hash.as_ref()[..10]);
    Ipv6Addr::from(address).into()
}

/// Why a plan did not open the gate. The worker logs it; the authority
/// sees only the resulting status.
#[cfg(any(test, target_os = "linux"))]
#[derive(Debug)]
pub(super) enum Refusal {
    NoChallenge,
    Binding,
    Expired,
    Older { revision: u64, observed: u64 },
    Stale { revision: u64, floor: u64 },
    Close(canaveral_mesh::MeshError),
    Apply(canaveral_mesh::MeshError),
    NotEnforced,
    Gate(canaveral_mesh::MeshError),
}

#[cfg(any(test, target_os = "linux"))]
impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mesh =
            |f: &mut std::fmt::Formatter<'_>, stage: &str, error: &canaveral_mesh::MeshError| {
                use canaveral_mesh::MeshError::{Adapter, Journal, NeedsOperator};
                match error {
                    Adapter(cause) | Journal(cause) | NeedsOperator(cause) => {
                        write!(f, "{stage}: {error}: {cause}")
                    }
                    _ => write!(f, "{stage}: {error}"),
                }
            };
        match self {
            Self::NoChallenge => f.write_str("no challenge is outstanding for this answer"),
            Self::Binding => {
                f.write_str("plan does not match this host's challenge, identity or scope")
            }
            Self::Expired => f.write_str("answer arrived outside its grant window"),
            Self::Older { revision, observed } => {
                write!(
                    f,
                    "revision {revision} is older than observed revision {observed}"
                )
            }
            Self::Stale { revision, floor } => {
                write!(
                    f,
                    "revision {revision} is not above the durable floor {floor}"
                )
            }
            Self::Close(error) => mesh(f, "close the gate before applying", error),
            Self::Apply(error) => mesh(f, "install and read back peer plan", error),
            Self::NotEnforced => f.write_str("no revision is enforced after the plan"),
            Self::Gate(error) => mesh(f, "open mesh gate", error),
        }
    }
}

#[cfg(any(test, target_os = "linux"))]
struct Running<A, C, S> {
    mesh: Mesh<A, C, S>,
    clock: C,
    subject: SubjectId,
    floor: Option<u64>,
    applied: Option<u64>,
    verified: Option<PeerPlan>,
    observed_revision: Option<u64>,
    deadline: Option<Duration>,
    challenge: Option<(Uuid, Duration)>,
    retry: RepairRetry,
}

/// Spacing of repair attempts after consecutive failures.
#[cfg(any(test, target_os = "linux"))]
#[derive(Default)]
struct RepairRetry {
    failures: u32,
    not_before: Option<Duration>,
    /// The drift needing an operator was reported in this episode.
    needs_operator: bool,
    /// When this episode's repair failure was last reported.
    reported: Option<Duration>,
}

#[cfg(any(test, target_os = "linux"))]
impl<A: Adapter, C: ContinuousClock + Copy, S: RevisionStore> Running<A, C, S> {
    fn challenge(&mut self) -> Uuid {
        let nonce = Uuid::new_v4();
        self.challenge = Some((nonce, self.clock.now()));
        nonce
    }

    fn receive(&mut self, plan: Plan) -> Result<AppliedRevision, Refusal> {
        let (nonce, sent) = self.challenge.take().ok_or(Refusal::NoChallenge)?;
        let plan = plan
            .for_request(self.subject, nonce)
            .map_err(|_| Refusal::Binding)?;
        let deadline = sent.checked_add(GRANT_DURATION).ok_or(Refusal::Expired)?;
        if self.clock.now() >= deadline || self.clock.now() < sent {
            return Err(Refusal::Expired);
        }
        if let Some(observed) = self
            .observed_revision
            .filter(|&observed| plan.revision < observed)
        {
            return Err(Refusal::Older {
                revision: plan.revision,
                observed,
            });
        }
        let can_renew = self.verified.as_ref().is_some_and(|previous| {
            self.mesh.enforced() == Some(previous.stamp())
                && plan.peers == previous.peers
                && plan.project_prefixes == previous.project_prefixes
        });
        if !can_renew {
            // A renewal observes a revision without reserving it, so only the
            // durable floor (never the observed revision) makes a plan stale.
            if let Some(floor) = self.floor.filter(|&floor| plan.revision <= floor) {
                return Err(Refusal::Stale {
                    revision: plan.revision,
                    floor,
                });
            }
            self.deadline = None;
            self.mesh.set_gate(None).map_err(Refusal::Close)?;
            // Mesh::apply enforces the durable floor. Keep the advertised
            // watermark monotonic even if that apply fails.
            self.floor = Some(self.floor.unwrap_or_default().max(plan.revision));
            let applied = self.mesh.apply(plan.clone()).map_err(Refusal::Apply)?;
            self.applied = Some(applied.revision);
            self.verified = Some(plan.clone());
            // A newer plan replaces any repair in progress.
            self.retry = RepairRetry::default();
        }
        self.observed_revision = Some(plan.revision);
        let stamp = self.mesh.enforced().ok_or(Refusal::NotEnforced)?;
        self.deadline = None;
        self.mesh
            .set_gate(Some(Gate {
                epoch: plan.epoch,
                required_revision: stamp.revision,
                deadline,
            }))
            .map_err(Refusal::Gate)?;
        self.deadline = Some(deadline);
        Ok(stamp)
    }

    fn reconcile(&mut self) -> bool {
        let now = self.clock.now();
        // After a failed repair the mesh holds no live projection to check,
        // so waiting out the backoff skips only the retry itself.
        if self.retry.not_before.is_some_and(|at| now < at) {
            return false;
        }
        let result = self.mesh.reconcile(|error| {
            tracing::warn!(
                condition = "mesh_enforcement_diverged",
                ?error,
                "mesh read-back differs from journal"
            );
        });
        match result {
            Ok(false) => {
                self.retry = RepairRetry::default();
                return false;
            }
            Ok(true) => {
                self.retry = RepairRetry::default();
                self.deadline = None;
                // The restored revision needs a grant requested after repair.
                self.challenge = None;
                tracing::warn!(
                    condition = "mesh_enforcement_repaired",
                    "mesh projection restored and verified, awaiting fresh admission"
                );
            }
            // Reinstalling cannot restore this drift, so nothing is rewritten
            // and no backoff grows: the next check finds the drift cleared or
            // still there. Report it once per episode.
            Err(canaveral_mesh::MeshError::NeedsOperator(cause)) => {
                self.deadline = None;
                if !self.retry.needs_operator {
                    self.retry.needs_operator = true;
                    tracing::warn!(
                        condition = "mesh_enforcement_needs_operator",
                        %cause,
                        "mesh host configuration changed outside the worker; admission stays closed until an operator restores it"
                    );
                }
            }
            // The gate stays closed. An outstanding challenge stays valid: only
            // a plan above the durable floor can answer it while the repair is
            // pending, and that plan replaces the repair.
            Err(error) => {
                self.deadline = None;
                self.retry.failures = self.retry.failures.saturating_add(1);
                let wait = REPAIR_RETRY_FIRST
                    .saturating_mul(1 << (self.retry.failures - 1).min(4))
                    .min(REPAIR_RETRY_MAX);
                self.retry.not_before = now.checked_add(wait);
                // Once per episode, then a reminder while it keeps failing.
                let remind = self.retry.reported.is_none_or(|at| {
                    at.checked_add(REPAIR_REMINDER)
                        .is_some_and(|due| now >= due)
                });
                if remind {
                    self.retry.reported = Some(now);
                    tracing::warn!(
                        condition = "mesh_enforcement_repair_failed",
                        ?error,
                        failures = self.retry.failures,
                        retry_in_s = wait.as_secs(),
                        "mesh projection repair failed, admission stays closed"
                    );
                } else {
                    tracing::debug!(
                        ?error,
                        failures = self.retry.failures,
                        retry_in_s = wait.as_secs(),
                        "mesh projection repair failed again"
                    );
                }
            }
        }
        true
    }

    #[cfg(target_os = "linux")]
    fn close(&mut self) -> Result<(), Failure> {
        self.deadline = None;
        self.mesh.set_gate(None).map_err(|_| unavailable())
    }

    fn peers(&self) -> BTreeSet<Uuid> {
        self.verified
            .as_ref()
            .map(|plan| plan.peers.keys().copied().collect())
            .unwrap_or_default()
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct PeerStatus {
    node_id: Uuid,
    #[serde(default)]
    node_incarnation: u64,
    overlay_address: IpAddr,
    revision_applied: u64,
    last_handshake_age_ms: Option<u64>,
    direct_path_verified: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    project_prefixes: Vec<canaveral_mesh::ProjectPrefix>,
    /// The peer's planned mesh endpoint, for the host route check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    endpoint: Option<SocketAddr>,
    /// This host has lost the provisioned route to the peer's endpoint.
    /// The path counts as unverified until an operator restores it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    underlay_route_missing: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Status {
    condition: Condition,
    gate: GateState,
    peers: Vec<PeerStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kernel_deadline: Option<(Uuid, Duration)>,
    /// A condition only an operator can clear, by its log name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    needs_operator: Option<String>,
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Condition {
    MeshUnavailable,
    MeshEnforced,
    AwaitingMeshAdmission,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum GateState {
    Closed,
    Open,
    Expired,
}

impl Status {
    fn unavailable() -> Self {
        Self {
            condition: Condition::MeshUnavailable,
            gate: GateState::Closed,
            peers: Vec::new(),
            kernel_deadline: None,
            needs_operator: None,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StatusReport {
    state_directory: PathBuf,
    observed_at: u64,
    /// Boot ID and continuous-clock time after which the report must not
    /// be used for admission-dependent answers. Older reports lack it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fresh_until: Option<(Uuid, Duration)>,
    #[serde(flatten)]
    status: Status,
}

pub(crate) fn status(runtime: &Path, state: &Path, live: bool) -> serde_json::Value {
    let mut status = live
        .then(|| {
            load::<StatusReport>(&runtime.join(STATUS_FILE))
                .ok()
                .flatten()
        })
        .flatten()
        .filter(|status| {
            now().saturating_sub(status.observed_at) < CONTACT_INTERVAL.as_secs() + 2
                && state
                    .canonicalize()
                    .is_ok_and(|state| status.state_directory == state)
        })
        .map_or_else(Status::unavailable, |status| status.status);
    let deadline = status.kernel_deadline.take();
    #[cfg(target_os = "linux")]
    if matches!(status.gate, GateState::Open) {
        let clock = canaveral_mesh::linux::LinuxClock::open().ok();
        if !clock
            .zip(deadline)
            .is_some_and(|(clock, (boot, until))| clock.boot_id() == boot && clock.now() < until)
        {
            status.gate = GateState::Expired;
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = deadline;
    serde_json::to_value(status).expect("mesh status serializes")
}

#[cfg(target_os = "linux")]
pub(super) fn installed_project_prefixes(
    runtime: &Path,
    state: &Path,
) -> BTreeSet<(NodeActor, canaveral_mesh::ProjectPrefix)> {
    installed_project_prefixes_at(
        runtime,
        state,
        canaveral_mesh::linux::LinuxClock::open().ok(),
    )
}

/// The project prefixes behind verified direct paths, from a report that is
/// still fresh, for this state directory, with an open gate and a kernel
/// deadline ahead on `clock`. Anything else, including a report without a
/// freshness bound, yields none.
#[cfg(any(test, target_os = "linux"))]
fn installed_project_prefixes_at(
    runtime: &Path,
    state: &Path,
    clock: Option<impl ContinuousClock>,
) -> BTreeSet<(NodeActor, canaveral_mesh::ProjectPrefix)> {
    let Some(clock) = clock else {
        return BTreeSet::new();
    };
    let Some(report) = fresh_report(runtime, state, &clock) else {
        return BTreeSet::new();
    };
    if !(ahead(&clock, report.status.kernel_deadline)
        && matches!(report.status.gate, GateState::Open))
    {
        return BTreeSet::new();
    }
    report
        .status
        .peers
        .into_iter()
        .filter(|peer| peer.direct_path_verified)
        .flat_map(|peer| {
            let node = NodeActor {
                node_id: peer.node_id,
                incarnation: peer.node_incarnation,
            };
            peer.project_prefixes
                .into_iter()
                .map(move |prefix| (node, prefix))
        })
        .collect()
}

pub(crate) fn clear_status(runtime: &Path) -> Result<(), Failure> {
    private_file::remove(&runtime.join(STATUS_FILE))
        .map_err(|_| local("could not clear the previous mesh status report"))
}

/// The report the daemon wrote for this state directory, while its
/// freshness bound is still ahead on `clock`. A report without one, from
/// another boot, or from a daemon that stopped refreshing it yields none.
#[cfg(any(test, target_os = "linux"))]
fn fresh_report(
    runtime: &Path,
    state: &Path,
    clock: &impl ContinuousClock,
) -> Option<StatusReport> {
    let report = load::<StatusReport>(&runtime.join(STATUS_FILE)).ok()??;
    (ahead(clock, report.fresh_until)
        && state
            .canonicalize()
            .is_ok_and(|state| report.state_directory == state))
    .then_some(report)
}

#[cfg(any(test, target_os = "linux"))]
fn ahead(clock: &impl ContinuousClock, bound: Option<(Uuid, Duration)>) -> bool {
    bound.is_some_and(|(boot, until)| clock.boot_id() == boot && clock.now() < until)
}

#[cfg(target_os = "linux")]
pub(super) fn runtime_grant(
    runtime: &Path,
    state: &Path,
    subject: SubjectId,
    controller: Uuid,
) -> Option<u64> {
    runtime_grant_at(
        runtime,
        state,
        subject,
        controller,
        &canaveral_mesh::linux::LinuxClock::open().ok()?,
    )
}

/// The grant to `controller` in a fresh report. Ingress stops trusting the
/// report on the same freshness bound as project discovery, so a daemon
/// that stops refreshing it closes both within `REPORT_FRESHNESS`.
#[cfg(any(test, target_os = "linux"))]
fn runtime_grant_at(
    runtime: &Path,
    state: &Path,
    subject: SubjectId,
    controller: Uuid,
    clock: &impl ContinuousClock,
) -> Option<u64> {
    fresh_report(runtime, state, clock)?.status.grant_at(
        subject,
        controller,
        clock.boot_id(),
        clock.now(),
    )
}

type ProbeRequest = (Uuid, tokio::sync::oneshot::Sender<Option<u64>>);
pub(crate) type Probe = tokio::sync::mpsc::Sender<ProbeRequest>;

pub(crate) struct MemberMesh {
    pub(super) config: Config,
    pub(crate) probe: Probe,
    pub(super) requests: tokio::sync::mpsc::Receiver<ProbeRequest>,
}

pub(super) fn probe_channel() -> (Probe, tokio::sync::mpsc::Receiver<ProbeRequest>) {
    // Allow the placement client and listener to queue one probe each.
    tokio::sync::mpsc::channel(2)
}

async fn next_probe(
    probes: &mut Option<tokio::sync::mpsc::Receiver<ProbeRequest>>,
) -> Option<ProbeRequest> {
    match probes {
        Some(probes) => probes.recv().await,
        None => std::future::pending().await,
    }
}

async fn fetch_while_probing<T>(
    probes: &mut Option<tokio::sync::mpsc::Receiver<ProbeRequest>>,
    fetch: impl std::future::Future<Output = T>,
    refresh: &mut tokio::time::Interval,
    mut answer: impl AsyncFnMut(Option<ProbeRequest>) -> Result<(), Failure>,
) -> Result<T, Failure> {
    tokio::pin!(fetch);
    loop {
        tokio::select! {
            result = &mut fetch => return Ok(result),
            _ = refresh.tick() => answer(None).await?,
            request = next_probe(probes) => match request {
                Some(request) => answer(Some(request)).await?,
                None => *probes = None,
            },
        }
    }
}

async fn answer_probe(
    lane: &mut worker::Client,
    subject: SubjectId,
    (controller, reply): ProbeRequest,
) -> Result<(), Failure> {
    if !reply.is_closed() {
        // A failed RPC invalidates this stream. Let drive reopen it.
        let remaining = lane.status().await?.grant_remaining(subject, controller);
        let _ = reply.send(remaining);
    }
    Ok(())
}

pub(super) async fn probe_grant(probe: &Probe, controller: Uuid) -> Option<u64> {
    let (reply, result) = tokio::sync::oneshot::channel();
    probe.try_send((controller, reply)).ok()?;
    tokio::time::timeout(Duration::from_secs(2), result)
        .await
        .ok()?
        .ok()?
}

impl Status {
    fn grant_remaining(&self, subject: SubjectId, controller: Uuid) -> Option<u64> {
        #[cfg(target_os = "linux")]
        {
            let clock = canaveral_mesh::linux::LinuxClock::open().ok()?;
            self.grant_at(subject, controller, clock.boot_id(), clock.now())
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (subject, controller);
            None
        }
    }

    #[cfg(any(test, target_os = "linux"))]
    fn grant_at(
        &self,
        subject: SubjectId,
        controller: Uuid,
        boot: Uuid,
        now: Duration,
    ) -> Option<u64> {
        // The worker session is bound to this subject. A local controller has
        // no WireGuard peer, but still needs the worker's live kernel gate.
        if !matches!(self.gate, GateState::Open)
            || (controller != subject.node_id
                && !self
                    .peers
                    .iter()
                    .any(|peer| peer.node_id == controller && peer.direct_path_verified))
        {
            return None;
        }
        let (gate_boot, until) = self.kernel_deadline?;
        if boot != gate_boot || now >= until {
            return None;
        }
        (until - now).as_millis().try_into().ok()
    }
}

#[cfg(test)]
#[test]
fn self_probe_requires_an_open_gate_on_the_current_boot() {
    let subject = SubjectId {
        installation_id: Uuid::from_u128(1),
        node_id: Uuid::from_u128(2),
        incarnation: 1,
    };
    let boot = Uuid::from_u128(3);
    let now = Duration::from_secs(10);
    let mut status = Status::unavailable();
    status.kernel_deadline = Some((boot, now + Duration::from_secs(15)));
    assert_eq!(status.grant_at(subject, subject.node_id, boot, now), None);
    status.gate = GateState::Open;
    assert_eq!(
        status.grant_at(subject, subject.node_id, boot, now),
        Some(15_000)
    );
    assert_eq!(
        status.grant_at(subject, subject.node_id, Uuid::from_u128(4), now),
        None
    );
    assert_eq!(
        status.grant_at(
            subject,
            subject.node_id,
            boot,
            now + Duration::from_secs(15)
        ),
        None
    );
    assert_eq!(
        status.grant_at(subject, Uuid::from_u128(5), boot, now),
        None
    );
}

#[cfg(test)]
#[tokio::test]
async fn mesh_fetch_answers_both_probes_before_the_plan_arrives() {
    let controller = Uuid::from_u128(2);
    let (probe, receiver) = probe_channel();
    let mut probes = Some(receiver);
    let (release, plan) = tokio::sync::oneshot::channel();
    let mut refresh = tokio::time::interval(STATUS_REFRESH);
    let fetch = fetch_while_probing(&mut probes, plan, &mut refresh, async |request| {
        let Some((node, reply)) = request else {
            return Ok(());
        };
        assert_eq!(node, controller);
        reply.send(Some(15_000)).unwrap();
        Ok(())
    });
    let requests = async {
        let (client, listener) = tokio::join!(
            probe_grant(&probe, controller),
            probe_grant(&probe, controller)
        );
        assert_eq!((client, listener), (Some(15_000), Some(15_000)));
        release.send(42).unwrap();
    };
    let (result, ()) = tokio::join!(fetch, requests);
    assert_eq!(result.unwrap().unwrap(), 42);
}

pub(super) async fn drive<F, Fut>(
    config: Config,
    directory: &Path,
    runtime: &Path,
    subject: SubjectId,
    mut probes: Option<tokio::sync::mpsc::Receiver<ProbeRequest>>,
    mut fetch: F,
) where
    F: FnMut(Request) -> Fut,
    Fut: std::future::Future<Output = Result<Plan, Failure>>,
{
    let (Some(endpoint), true) = (config.advertise, cfg!(target_os = "linux")) else {
        std::future::pending::<()>().await;
        return;
    };
    let Ok(mut identity) = IdentityFile::open_or_create(directory, subject, None) else {
        tracing::warn!("mesh_unavailable: could not open local mesh identity");
        std::future::pending::<()>().await;
        return;
    };
    let Ok(canonical_state) = directory.canonicalize() else {
        return;
    };
    let mut interval = tokio::time::interval(CONTACT_INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Keeps the report the resolver reads current between and during
    // authority rounds, so a gate the worker closes reaches it promptly.
    let mut refresh = tokio::time::interval(STATUS_REFRESH);
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut client: Option<worker::Client> = None;
    let mut underlay = Underlay::default();
    let mut unavailable_logged = false;
    let mut previous_fetch_error = None;
    loop {
        tokio::select! {
            _ = interval.tick() => {}
            _ = refresh.tick() => {
                if let Some(lane) = &mut client {
                    let status = lane.status().await;
                    if status.is_err() {
                        client = None;
                    }
                    write_report(runtime, &canonical_state, status.unwrap_or_else(|_| Status::unavailable()), &mut underlay, endpoint);
                }
                continue;
            }
            request = next_probe(&mut probes) => {
                if let Some(request) = request {
                    if let Some(lane) = &mut client {
                        if answer_probe(lane, subject, request).await.is_err() {
                            client = None;
                        }
                    } else {
                        let _ = request.1.send(None);
                    }
                } else {
                    probes = None;
                }
                continue;
            }
        }
        let update = async {
            if client.is_none() {
                client = Some(worker::Client::open(&config, &identity, &canonical_state).await?);
            }
            let lane = client.as_mut().expect("mesh worker connected");
            let turn = lane.prepare().await?;
            let request = Request {
                nonce: turn.nonce,
                public_key: identity.key.public(),
                endpoint,
                publish_new_key: identity.key.pending,
                previous_public: identity.key.previous_public,
                floor: turn.floor,
                applied: turn.applied,
            };
            let result = fetch_while_probing(
                &mut probes,
                tokio::time::timeout(CONTACT_INTERVAL, fetch(request)),
                &mut refresh,
                async |request| {
                    if let Some(request) = request {
                        answer_probe(lane, subject, request).await?;
                    } else {
                        write_report(
                            runtime,
                            &canonical_state,
                            lane.status().await?,
                            &mut underlay,
                            endpoint,
                        );
                    }
                    Ok(())
                },
            )
            .await?;
            let fetch_error = match &result {
                Ok(Ok(_)) => None,
                Ok(Err(error)) => Some((
                    super::member::control_contact_condition(error)
                        .unwrap_or("mesh_plan_fetch_failed"),
                    error.to_string(),
                )),
                Err(_) => Some((
                    "mesh_plan_fetch_timeout",
                    "mesh plan request timed out".into(),
                )),
            };
            if fetch_error != previous_fetch_error {
                if let Some((condition, error)) = &fetch_error {
                    tracing::warn!(condition, %error, "mesh plan fetch failed");
                }
                previous_fetch_error = fetch_error;
            }
            match result {
                Ok(Ok(plan)) => {
                    plan.check_binding(subject, turn.nonce)
                        .inspect_err(|error| tracing::warn!(%error, "mesh plan binding failed"))?;
                    // Burn the provisioning permission before any revision
                    // can be reserved in the local journal.
                    identity.published(directory)?;
                    lane.apply(plan).await
                }
                Ok(Err(Failure::Api(ErrorCode::InvalidCredentials))) => lane.fence().await,
                _ => lane.status().await,
            }
        }
        .await;
        if update.is_err() {
            client = None;
        }
        let status = update.unwrap_or_else(|_| Status::unavailable());
        if status.condition == Condition::MeshUnavailable && !unavailable_logged {
            tracing::warn!("mesh_unavailable: local mesh worker or qualification unavailable");
        }
        unavailable_logged = status.condition == Condition::MeshUnavailable;
        write_report(runtime, &canonical_state, status, &mut underlay, endpoint);
    }
}

fn write_report(
    runtime: &Path,
    state: &Path,
    mut status: Status,
    underlay: &mut Underlay,
    local: SocketAddr,
) {
    #[cfg(target_os = "linux")]
    underlay.check(local, &mut status, host_route, std::time::Instant::now());
    #[cfg(not(target_os = "linux"))]
    let _ = (underlay, local, &mut status);
    let report = StatusReport {
        state_directory: state.to_path_buf(),
        observed_at: now(),
        fresh_until: fresh_until(),
        status,
    };
    if let Ok(bytes) = serde_json::to_vec(&report) {
        let _ = private_file::write(&runtime.join(STATUS_FILE), &bytes, true);
    }
}

#[cfg(any(test, target_os = "linux"))]
/// Canaveral's own route protocol, which the mesh provisioner gives its
/// host routes to mesh endpoints.
const OWNED_ROUTE_PROTOCOL: u8 = 99;
#[cfg(target_os = "linux")]
const _: () = assert!(OWNED_ROUTE_PROTOCOL == canaveral_mesh::linux::OWNED_ROUTE_PROTOCOL);
#[cfg(any(test, target_os = "linux"))]
const UNDERLAY_ROUTE_MISSING: &str = "mesh_underlay_route_missing";

/// The route a host-namespace lookup matched for one destination.
#[cfg(any(test, target_os = "linux"))]
#[derive(Clone, Copy)]
struct HostRoute {
    prefix: u8,
    protocol: u8,
    unicast: bool,
}

#[cfg(target_os = "linux")]
fn host_route(destination: std::net::Ipv4Addr) -> std::io::Result<Option<HostRoute>> {
    Ok(
        canaveral_mesh::linux::host_route(destination)?.map(|route| HostRoute {
            prefix: route.prefix,
            protocol: route.protocol,
            unicast: route.unicast,
        }),
    )
}

/// The host routes the provisioner installs to the mesh endpoints live in
/// the daemon's network namespace, outside the worker's view. The kernel
/// removes them without a route notification when their uplink loses its
/// last IPv4 address, as when a network manager restarts and renews DHCP,
/// so the daemon looks them up on every status refresh. A missing route is
/// a condition only an operator can clear: the daemon may lack the
/// privilege to add host routes, and the provisioner's state is the
/// record of what they were.
#[derive(Default)]
#[cfg_attr(not(any(test, target_os = "linux")), allow(dead_code))]
struct Underlay {
    /// Set once this namespace has shown the provisioned route to the
    /// local endpoint. Until then the routes are not this namespace's to
    /// check, as for a daemon outside the provisioned host namespace.
    armed: bool,
    missing: std::collections::BTreeSet<IpAddr>,
    reminded: Option<std::time::Instant>,
}

#[cfg(any(test, target_os = "linux"))]
impl Underlay {
    fn check(
        &mut self,
        local: SocketAddr,
        status: &mut Status,
        lookup: impl Fn(std::net::Ipv4Addr) -> std::io::Result<Option<HostRoute>>,
        now: std::time::Instant,
    ) {
        let provisioned = |address: IpAddr| match address {
            // A failed lookup counts as missing.
            IpAddr::V4(address) => lookup(address).is_ok_and(|route| {
                route.is_some_and(|route| {
                    route.prefix == 32 && route.unicast && route.protocol == OWNED_ROUTE_PROTOCOL
                })
            }),
            // The provisioner routes IPv4 endpoints only.
            IpAddr::V6(_) => true,
        };
        let local_route = provisioned(local.ip());
        self.armed |= local_route;
        if !self.armed {
            return;
        }
        let mut missing = std::collections::BTreeSet::new();
        if !local_route {
            missing.insert(local.ip());
        }
        let mut peers = Vec::new();
        for peer in &mut status.peers {
            let Some(endpoint) = peer.endpoint else {
                continue;
            };
            let route = provisioned(endpoint.ip());
            if !route {
                missing.insert(endpoint.ip());
            }
            if !(route && local_route) {
                peer.underlay_route_missing = true;
                peer.direct_path_verified = false;
                peers.push(peer.node_id);
            }
        }
        if !missing.is_empty() {
            status.needs_operator = Some(UNDERLAY_ROUTE_MISSING.into());
            if missing != self.missing
                || self
                    .reminded
                    .is_none_or(|at| now.duration_since(at) >= REPAIR_REMINDER)
            {
                tracing::warn!(
                    condition = UNDERLAY_ROUTE_MISSING,
                    endpoints = ?missing,
                    ?peers,
                    "the host route to a mesh endpoint is missing; rerun the mesh provisioner's prepare command to restore it"
                );
                self.reminded = Some(now);
            }
        } else if !self.missing.is_empty() {
            tracing::info!(
                condition = "mesh_underlay_route_restored",
                "the host routes to the mesh endpoints are back"
            );
            self.reminded = None;
        }
        self.missing = missing;
    }
}

fn fresh_until() -> Option<(Uuid, Duration)> {
    #[cfg(target_os = "linux")]
    {
        let clock = canaveral_mesh::linux::LinuxClock::open().ok()?;
        Some((clock.boot_id(), clock.now().checked_add(REPORT_FRESHNESS)?))
    }
    #[cfg(not(target_os = "linux"))]
    None
}
