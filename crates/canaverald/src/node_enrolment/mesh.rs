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

#[cfg(any(test, target_os = "linux"))]
fn worker_error(stage: &'static str, error: &canaveral_mesh::MeshError) {
    match error {
        canaveral_mesh::MeshError::Adapter(cause) | canaveral_mesh::MeshError::Journal(cause) => {
            tracing::warn!(stage, %error, %cause, "mesh worker error");
        }
        _ => tracing::warn!(stage, %error, "mesh worker error"),
    }
}
#[cfg(any(test, target_os = "linux"))]
const GRANT_DURATION: Duration = Duration::from_secs(20);
const KEY_FILE: &str = "mesh-key.json";
const STATUS_FILE: &str = "mesh-status.json";
const CONTACT_INTERVAL: Duration = Duration::from_secs(5);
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
        })
    }

    fn check_binding(&self, subject: SubjectId, nonce: Uuid) -> Result<(), Failure> {
        if self.recipient != subject
            || self.scope.installation != subject.installation_id
            || self.scope.epoch != EPOCH
            || self.revision == 0
            || self.nonce != nonce
            || self.peers.len() > MAX_PEERS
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
        Ok(PeerPlan {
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
}

#[cfg(any(test, target_os = "linux"))]
impl<A: Adapter, C: ContinuousClock + Copy, S: RevisionStore> Running<A, C, S> {
    fn challenge(&mut self) -> Uuid {
        let nonce = Uuid::new_v4();
        self.challenge = Some((nonce, self.clock.now()));
        nonce
    }

    fn receive(&mut self, plan: Plan) -> Result<AppliedRevision, Failure> {
        let (nonce, sent) = self.challenge.take().ok_or_else(invalid)?;
        let plan = plan.for_request(self.subject, nonce)?;
        let deadline = sent.checked_add(GRANT_DURATION).ok_or_else(unavailable)?;
        if self.clock.now() >= deadline || self.clock.now() < sent {
            return Err(unavailable());
        }
        if self
            .observed_revision
            .is_some_and(|observed| plan.revision < observed)
        {
            return Err(unavailable());
        }
        let can_renew = self.verified.as_ref().is_some_and(|previous| {
            self.mesh.enforced() == Some(previous.stamp()) && plan.peers == previous.peers
        });
        if !can_renew {
            if self.observed_revision == Some(plan.revision) {
                return Err(unavailable());
            }
            self.close()?;
            // Mesh::apply enforces the durable floor. Keep the advertised
            // watermark monotonic even if that apply fails.
            self.floor = Some(self.floor.unwrap_or_default().max(plan.revision));
            let applied = self
                .mesh
                .apply(plan.clone())
                .inspect_err(|error| worker_error("install and read back peer plan", error))
                .map_err(|_| unavailable())?;
            self.applied = Some(applied.revision);
            self.verified = Some(plan.clone());
        }
        self.observed_revision = Some(plan.revision);
        let stamp = self.mesh.enforced().ok_or_else(unavailable)?;
        self.mesh
            .set_gate(Some(Gate {
                epoch: plan.epoch,
                required_revision: stamp.revision,
                deadline,
            }))
            .inspect_err(|error| worker_error("open mesh gate", error))
            .map_err(|_| unavailable())?;
        self.deadline = Some(deadline);
        Ok(stamp)
    }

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
    overlay_address: IpAddr,
    revision_applied: u64,
    last_handshake_age_ms: Option<u64>,
    direct_path_verified: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Status {
    condition: Condition,
    gate: GateState,
    peers: Vec<PeerStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    kernel_deadline: Option<(Uuid, Duration)>,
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
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StatusReport {
    state_directory: PathBuf,
    observed_at: u64,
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

pub(crate) fn clear_status(runtime: &Path) -> Result<(), Failure> {
    private_file::remove(&runtime.join(STATUS_FILE))
        .map_err(|_| local("could not clear the previous mesh status report"))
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
    mut answer: impl AsyncFnMut(ProbeRequest) -> Result<(), Failure>,
) -> Result<T, Failure> {
    tokio::pin!(fetch);
    loop {
        tokio::select! {
            result = &mut fetch => return Ok(result),
            request = next_probe(probes) => match request {
                Some(request) => answer(request).await?,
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
    let fetch = fetch_while_probing(&mut probes, plan, async |(node, reply)| {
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
    let mut client: Option<worker::Client> = None;
    let mut unavailable_logged = false;
    let mut previous_fetch_error = None;
    loop {
        tokio::select! {
            _ = interval.tick() => {}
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
                async |request| answer_probe(lane, subject, request).await,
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
        let report = StatusReport {
            state_directory: canonical_state.clone(),
            observed_at: now(),
            status,
        };
        if let Ok(bytes) = serde_json::to_vec(&report) {
            let _ = private_file::write(&runtime.join(STATUS_FILE), &bytes, true);
        }
    }
}
