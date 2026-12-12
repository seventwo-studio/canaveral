//! Internal cluster API for control-node replication.
//!
//! # The membership invariant
//!
//! **Safety.** Raft's guarantees are unchanged. A candidate counts votes
//! against its own configuration, a majority of every voter set while a
//! change is joint; a member grants at most one vote per term, to a candidate
//! whose log is at least as up to date as its own; a member takes a leader's
//! entries by term and log matching; one change is pending at a time, and
//! its final configuration follows only its committed joint configuration.
//! Raft participation is separate from client authority:
//!
//! - A member, voter or learner, with durable history grants votes and takes
//!   the log whatever role its own, possibly older, configuration gives it.
//!   Whether its vote counts is the candidate's decision.
//! - It admits votes, appends and snapshots only from a sender that is, with
//!   its exact incarnation, a Raft voter of its own committed or effective
//!   configuration, or one that such a voter vouched for, from its own
//!   committed configuration only, while that configuration is unchanged
//!   (see `vouch`). An empty learner admits only
//!   its explicit seeds. A learner therefore cannot campaign, lead or vouch,
//!   and cannot write the log. Like any authenticated member, it can open a
//!   channel, ask a voter for the voter list every member holds, forward its
//!   own node's commands and grant its vote.
//! - Client authority, which is reads, watches, writes, barriers, forwarding
//!   for another member, `add_learner` and `transition` from one voter set,
//!   needs a voter of every set of both the committed and effective
//!   configurations, read from this replica's own log. Vouching never grants
//!   it. Learners serve no client API. A command's own time moves nothing:
//!   apply judges it at committed time. Replicated ticks require leader
//!   confirmation in the same term and a stable single voter. No member
//!   forwards a tick, and a bare tick never advances a replicated clock.
//!
//! **Liveness.** Whenever a majority of the old set and a majority of the
//! target set are online and mutually connected, a leader is elected and the
//! pending transition can be completed or re-targeted through the public
//! API. Four rules carry this:
//!
//! - A member votes by term and log, not by its own role.
//! - A member whose configuration is behind asks the voters it lists for
//!   theirs, so it admits the voters the cluster added since.
//! - The final configuration waits until the leader has seen every other
//!   voter of the target set store the joint entry, so every voter of a
//!   committed configuration lists every other voter of it.
//! - A re-target names only voters of the joint configuration, so every
//!   member that stored that entry lists every voter that can lead after it.
//!
//! Finishing needs every target voter; while one is offline, `transition`
//! re-targets the change to those that are not. A member that is not a voter
//! of the current configuration, and missed the entries since every voter it
//! lists left, cannot verify the current voters: it keeps reporting its old
//! configuration and the others refuse its campaigns. Bring back a voter it
//! lists, or remove it and enrol a new incarnation.

pub(crate) mod admission;

mod archive;
pub(crate) use archive::apply_trust_archive;
pub use archive::TrustCheckpointArchive;
mod control;
mod diagnostics;
mod leader_command;
pub(crate) mod loss_history;
pub(crate) mod loss_retention;
pub(crate) use leader_command::{
    confirmed, pending, pending_survives, rejected as rejected_leader_command, save_pending, stage,
    LeaderCommand, PendingLeaderCommand,
};
pub use leader_command::{
    LeaderCommandAuthority, LeaderCommandError, LeaderCommandPhase, LeaderCommandReceipt,
};
pub use loss_history::{
    AssignedConfiguration, EntryIdentity, HistoricalLossPin, LossAdmission, LossApplyEvidence,
    LossCommitEvidence, LossSubject,
};
pub use loss_retention::{LossRetentionHealth, LossRetentionLimits};
mod membership;

pub(crate) use control::{
    abort_control_intent, applied_trust, apply_control_membership, commit_control_intent,
    node_write_rejection, MembershipEffect,
};
pub(crate) use control::{
    control_state, save_control_state, valid_control_endpoints, valid_pin, ControlState,
};
pub use control::{
    AppliedTrust, CommittedTrustEvidence, ControlEndpoints, DepartingVoter, MembershipChange,
    MembershipDomainEffect, MembershipIntent, MembershipPolicy, MembershipReceipt, MembershipStep,
    PendingMembership,
};
mod memory;
pub(crate) mod persistence;
pub(crate) mod renewal;
pub use renewal::{
    RenewalCommitEvidence, RenewalCutoff, RenewalError, RenewalInstant,
    MAX_ACTIVE_RENEWAL_CONFIRMATIONS,
};
mod session;
mod tls;
mod transport;
mod vouch;
mod wire;

#[cfg(test)]
mod tests;

pub use membership::{
    Configuration, ControlSnapshot, LeaderBarrier, LeaderBarrierError, MembershipError,
    MembershipView, PeerProgress, PendingTransition, PromotionBlocker, Revision,
};
pub use memory::{FaultAction, MemoryNetwork};
pub(crate) use persistence::{gate_entries, vote_change};
pub use persistence::{DurableChange, GateState, LogPosition};
pub use tls::{EnrolledPeers, TlsTransport};
pub use transport::{Channel, Clock, ReceiveFrames, SendFrames, Task, TokioClock, Transport};

use crate::{
    raft::{Member, Node, Prepared, Types, Vote},
    snapshot, Database, SnapshotLimits, StoreMarker,
};
use canaveral_domain::{Command, Outcome, StoreError};
use openraft::{
    errors::{NetworkError, RPCError, ReplicationClosed, StreamingError, Unreachable},
    network::{RPCOption, RaftNetworkFactory, RaftNetworkV2},
    raft::{AppendEntriesRequest, AppendResult, SnapshotResponse, VoteRequest, VoteResponse},
    vote::RaftLeaderId,
    ReadPolicy,
};
use serde::{Deserialize, Serialize};
use std::{
    future::Future,
    io,
    net::SocketAddr,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex as StateLock, OnceLock,
    },
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, oneshot, Mutex, Semaphore},
    task::JoinHandle,
};
use transport::deadline;
use uuid::Uuid;
use vouch::Vouched;
use wire::{Request, Response};

pub const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_APPEND_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_APPEND_ENTRIES: usize = 64;
pub const MAX_PEERS: usize = 32;
pub const MAX_IN_FLIGHT: usize = 8;
const MAX_COMMAND_BYTES: usize = 1024 * 1024;
const SNAPSHOT_CHUNK: usize = 64 * 1024;
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(180);
pub(crate) const RPC_TIMEOUT: Duration = Duration::from_secs(5);
const FRAME_TIMEOUT: Duration = Duration::from_secs(15);
const DIAL_TIMEOUT: Duration = Duration::from_millis(750);
const HEARTBEAT: Duration = Duration::from_millis(100);
const ELECTION_MIN: Duration = Duration::from_millis(500);
const ELECTION_JITTER_MS: u64 = 350;
const DEFER_MIN: Duration = Duration::from_millis(20);
const DEFER_MAX: Duration = Duration::from_millis(160);
const REFUSED: &str = "replication peer identity refused";

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PeerIdentity {
    pub installation_id: Uuid,
    pub node_id: Uuid,
    pub incarnation: u64,
    pub epoch: u64,
}

impl PeerIdentity {
    pub fn from_marker(marker: StoreMarker, incarnation: u64) -> Self {
        Self {
            installation_id: marker.installation_id,
            node_id: marker.node_id,
            epoch: marker.epoch,
            incarnation,
        }
    }

    fn matches(self, marker: StoreMarker) -> bool {
        self == Self::from_marker(marker, self.incarnation) && self.valid()
    }

    fn valid(self) -> bool {
        self.epoch > 0 && self.incarnation > 0
    }

    fn same_group(self, other: Self) -> bool {
        self.installation_id == other.installation_id && self.epoch == other.epoch
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Peer {
    pub identity: PeerIdentity,
    pub addresses: Vec<SocketAddr>,
}

/// The gate sees proposed entries before Raft can acknowledge an append.
pub struct GateEntry<'a> {
    /// Remote entries have an assigned index. Local admission precedes it.
    pub index: Option<u64>,
    pub position: Option<LogPosition>,
    pub command: Option<&'a Command>,
    pub voter_sets: Option<&'a [std::collections::BTreeSet<Uuid>]>,
    pub leader_command: Option<LeaderCommandPhase>,
}

pub enum GateRequest<'a> {
    Campaign {
        local: PeerIdentity,
        current_term: u64,
    },
    Vote {
        candidate: PeerIdentity,
        term: u64,
        pre_vote: bool,
    },
    Append {
        leader: PeerIdentity,
        term: u64,
        committed_index: Option<u64>,
        entries: &'a [GateEntry<'a>],
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GateDecision {
    Allow,
    Refuse,
}

pub trait ConsensusGate: Send + Sync {
    /// False opts out of durable admission and all persistence hooks. Only
    /// declare it when those hooks carry no policy, writes or observations.
    fn requires_durable_admission(&self) -> bool {
        true
    }

    /// Fast policy screen for campaigns, local proposals and inbound requests.
    /// Inbound append entries are the writable suffix. Probes and matching
    /// prefix replays pass an empty slice.
    fn check(&self, _request: GateRequest<'_>) -> GateDecision {
        GateDecision::Allow
    }

    /// Durable policy for an exact change or reply. The receiver first runs
    /// this in a rollback transaction, then storage repeats it at commit.
    fn authorize(
        &self,
        _change: &DurableChange<'_>,
        _state: &mut GateState<'_>,
    ) -> io::Result<GateDecision> {
        Ok(GateDecision::Allow)
    }

    /// Select proof-only command kinds. Every voter and learner must use the
    /// same classification, including during replay. Enable durable admission.
    fn requires_leader_proof(&self, _command: &Command) -> bool {
        false
    }

    /// Observe a newly applied, proven command in the FULL apply transaction.
    /// Persist local cutoff and clock origin here. Run no network operations.
    fn apply_leader_command(
        &self,
        _authority: LeaderCommandAuthority,
        _position: LogPosition,
        _command: &Command,
        _outcome: &Outcome,
        _state: &mut GateState<'_>,
    ) -> io::Result<()> {
        Ok(())
    }

    /// Classify loss commands identically on every replica with durable admission.
    fn loss_subject(&self, _command: &Command) -> Option<LossSubject> {
        None
    }

    /// Check exact assigned loss evidence during rollback preflight and again
    /// inside the durable append. Default refusal keeps this path opt-in.
    fn authorize_loss_append(
        &self,
        _assigned: &AssignedConfiguration,
        _phase: LeaderCommandPhase,
        _subject: LossSubject,
        _command: &Command,
        _state: &mut GateState<'_>,
    ) -> io::Result<GateDecision> {
        Ok(GateDecision::Refuse)
    }

    /// Validate the complete protected inventory and elapsed bound at the
    /// originating leader's exact assigned append. Called again at flush.
    fn authorize_timed_loss(
        &self,
        _admission: &LossAdmission<'_>,
        _command: &Command,
        _rows: &dyn canaveral_domain::Reader,
    ) -> bool {
        false
    }

    /// Check the exact host incarnation, inventory and durable authority in
    /// the supplied transaction. This predicate must be replica-deterministic.
    fn validate_loss_target(
        &self,
        _subject: LossSubject,
        _command: &Command,
        _rows: &dyn canaveral_domain::Reader,
    ) -> bool {
        false
    }

    /// Apply a new loss decision with replica-identical evidence inside the
    /// FULL domain transaction. Return None to use the ordinary domain apply.
    /// A callback returning None must leave the transaction untouched.
    fn apply_loss_command(
        &self,
        _evidence: &LossApplyEvidence,
        _command: &Command,
        _transaction: &mut dyn canaveral_domain::Transaction,
    ) -> canaveral_domain::StorageResult<Option<Outcome>> {
        Ok(None)
    }

    /// Resolve an operation using the durable domain record and its immutable
    /// payload. Return a rejection for different bytes under the same ID.
    fn lookup_loss_outcome(
        &self,
        _command: &Command,
        _rows: &dyn canaveral_domain::Reader,
    ) -> canaveral_domain::StorageResult<Option<Outcome>> {
        Ok(None)
    }

    /// Classify renewal commands identically on every replica. This class
    /// uses the leader proof path and requires durable admission.
    fn is_renewal(&self, _command: &Command) -> bool {
        false
    }

    /// Return the immutable admission-ledger execution key for a renewal.
    /// Use the same classification on every replica, even with signing off.
    fn renewal_execution_key(&self, _command: &Command) -> Option<Uuid> {
        None
    }

    /// Identify commands that retire a ledger execution. The store removes
    /// its confirmation only in the transaction applying a successful outcome.
    fn retired_renewal_execution_key(&self, _command: &Command) -> Option<Uuid> {
        None
    }

    /// Read this replica's suspend-counting clock. Return None if continuity
    /// is uncertain. This callback must be fast, local and safe to call in apply.
    fn renewal_clock(&self) -> Option<RenewalInstant> {
        None
    }

    /// Recheck the exact request against applied placement and authority in
    /// the signing transaction. The caller owns the domain eligibility rule.
    fn validate_renewal_signing(
        &self,
        _command: &Command,
        _rows: &dyn canaveral_domain::Reader,
    ) -> bool {
        false
    }

    /// Narrow a voter's relay of another node's command, scoped to the exact
    /// authenticated sender, requested node actor and command. The leader asks
    /// only after forwarded-command admission allowed the relay, so the
    /// default adds nothing. Learners can speak only for themselves.
    fn allow_node_relay(
        &self,
        _sender: PeerIdentity,
        _actor: canaveral_domain::NodeActor,
        _command: &Command,
    ) -> bool {
        true
    }

    /// Select commands that require a same-term proof in one stable voter.
    /// Provision the same classifier on every replica with durable admission.
    fn requires_single_voter(&self, _command: &Command) -> bool {
        false
    }

    /// Observe one committed change under the writer lock.
    fn persisted(&self, _change: &DurableChange<'_>) {}
}

#[derive(Default)]
pub struct AllowConsensus;

impl ConsensusGate for AllowConsensus {
    fn requires_durable_admission(&self) -> bool {
        false
    }
}

/// Empty members trust only these explicitly provisioned peers until their
/// first Raft configuration is known. A seed is required on a wiped learner.
pub struct ReplicationOptions {
    pub transport: Arc<dyn Transport>,
    pub clock: Arc<dyn Clock>,
    pub gate: Arc<dyn ConsensusGate>,
    pub seed_peers: Vec<Peer>,
    pub bootstrap_ca: Option<canaveral_domain::PublicControlCa>,
    pub bootstrap_control_endpoints: Vec<SocketAddr>,
    pub bootstrap_api_address: Option<SocketAddr>,
    pub bootstrap_leaf_spki: Option<Vec<u8>>,
    pub membership_policy: Arc<dyn MembershipPolicy>,
    pub membership_domain_effect: Option<Arc<dyn MembershipDomainEffect>>,
    pub advertised_addresses: Vec<SocketAddr>,
    pub snapshot_limits: SnapshotLimits,
    pub loss_retention: LossRetentionLimits,
    pub timing_seed: u64,
    /// Test only: never ask trusted voters to vouch.
    #[cfg(test)]
    pub(crate) vouch_disabled: Arc<AtomicBool>,
}

impl ReplicationOptions {
    pub fn new(transport: Arc<dyn Transport>) -> Self {
        Self {
            transport,
            clock: Arc::new(TokioClock),
            gate: Arc::new(AllowConsensus),
            seed_peers: Vec::new(),
            bootstrap_ca: None,
            bootstrap_control_endpoints: Vec::new(),
            bootstrap_api_address: None,
            bootstrap_leaf_spki: None,
            membership_policy: Arc::new(control::AllowMembership),
            membership_domain_effect: None,
            advertised_addresses: Vec::new(),
            snapshot_limits: SnapshotLimits::default(),
            loss_retention: LossRetentionLimits::default(),
            timing_seed: 0,
            #[cfg(test)]
            vouch_disabled: Arc::default(),
        }
    }
}

const WRITE_QUEUE: usize = 64;
const WRITE_BATCH: usize = 32;
const LEADER_COMMAND_CAPACITY: usize = 8;
type ProposalReply = oneshot::Sender<io::Result<Outcome>>;
type QueuedWrite = (Prepared, ProposalReply);
type SubmittedBatch = (WriteStream, Option<Option<WriteReply>>);
type WriteReply = Result<openraft::raft::WriteResult<Types>, openraft::errors::Fatal<Types>>;
type WriteStream = std::pin::Pin<Box<dyn futures_util::Stream<Item = WriteReply> + Send>>;

pub(crate) struct Replication {
    local: PeerIdentity,
    marker: StoreMarker,
    database: Database,
    options: ReplicationOptions,
    node: OnceLock<Node>,
    writes: OnceLock<mpsc::Sender<QueuedWrite>>,
    sessions: session::Sessions,
    authority: Arc<Mutex<()>>,
    membership_operation: Arc<Mutex<()>>,
    leader_command_operation: Arc<Mutex<()>>,
    leader_command_slots: Arc<Semaphore>,
    last_contact: StateLock<Instant>,
    contacts: StateLock<std::collections::BTreeMap<Uuid, PeerContact>>,
    loss_release_observation: StateLock<loss_retention::Observation>,
    #[cfg(test)]
    pause_loss_release: StateLock<Option<tests::Pause>>,
    #[cfg(test)]
    manual_loss_release: AtomicBool,
    has_history: AtomicBool,
    vouched: StateLock<Vouched>,
    /// Set when this node refused a peer of its group that its own
    /// configurations do not list; the vouching worker then asks its voters.
    refused_peer: AtomicBool,
    #[cfg(test)]
    pause_install: StateLock<Option<tests::Pause>>,
    #[cfg(test)]
    pause_membership_submission: StateLock<Option<tests::Pause>>,
    #[cfg(test)]
    pause_leader_confirmation: StateLock<Option<tests::Pause>>,
    #[cfg(test)]
    pause_loss_append_reply: StateLock<Option<tests::Pause>>,
    #[cfg(test)]
    test_progress: StateLock<Option<crate::raft::LogId>>,
    #[cfg(test)]
    pause_snapshot_reply: StateLock<Option<tests::Pause>>,
    #[cfg(test)]
    resume_disabled: AtomicBool,
    /// Test only: append the final configuration without confirming the
    /// target voters, to show what the confirmation prevents.
    #[cfg(test)]
    confirmation_disabled: AtomicBool,
}

#[derive(Clone, Copy)]
struct PeerContact {
    identity: PeerIdentity,
    at: Instant,
    applied: Option<LogPosition>,
}

impl Replication {
    pub(crate) fn new(database: Database, options: ReplicationOptions) -> io::Result<Arc<Self>> {
        let local = options.transport.identity();
        let marker = database.marker();
        let mut seeds = std::collections::BTreeSet::new();
        if !local.matches(marker)
            || options.seed_peers.len() >= MAX_PEERS
            || options
                .bootstrap_ca
                .as_ref()
                .is_some_and(|ca| !archive::can_sign_checkpoints(ca))
            || options.advertised_addresses.len() > 4
            || !valid_control_endpoints(&options.bootstrap_control_endpoints)
            || !valid_control_endpoints(options.bootstrap_api_address.as_slice())
            || options
                .bootstrap_leaf_spki
                .as_deref()
                .is_some_and(|pin| !valid_pin(pin))
            || options
                .seed_peers
                .iter()
                .any(|peer| !valid_peer(local, peer) || !seeds.insert(peer.identity.node_id))
        {
            return Err(refused());
        }
        if options.loss_retention.warning_bytes == 0
            || options.loss_retention.warning_bytes >= options.loss_retention.max_bytes
        {
            return Err(refused());
        }
        database.set_loss_retention_limits(options.loss_retention);
        database.set_snapshot_limits(options.snapshot_limits);
        if options.gate.requires_durable_admission() {
            database.set_gate(local, options.gate.clone());
        }
        database.snapshot_build().set_clock(options.clock.clone());
        let started = options.clock.now();
        Ok(Arc::new(Self {
            local,
            marker,
            database,
            options,
            node: OnceLock::new(),
            writes: OnceLock::new(),
            sessions: session::Sessions::default(),
            authority: Arc::new(Mutex::new(())),
            membership_operation: Arc::new(Mutex::new(())),
            leader_command_operation: Arc::new(Mutex::new(())),
            leader_command_slots: Arc::new(Semaphore::new(LEADER_COMMAND_CAPACITY)),
            last_contact: StateLock::new(started),
            contacts: StateLock::default(),
            has_history: AtomicBool::new(false),
            vouched: StateLock::default(),
            refused_peer: AtomicBool::new(false),
            #[cfg(test)]
            pause_install: StateLock::default(),
            #[cfg(test)]
            pause_membership_submission: StateLock::default(),
            #[cfg(test)]
            pause_leader_confirmation: StateLock::default(),
            #[cfg(test)]
            pause_loss_append_reply: StateLock::default(),
            #[cfg(test)]
            pause_loss_release: StateLock::default(),
            #[cfg(test)]
            manual_loss_release: AtomicBool::default(),
            loss_release_observation: StateLock::default(),
            #[cfg(test)]
            test_progress: StateLock::default(),
            #[cfg(test)]
            pause_snapshot_reply: StateLock::default(),
            #[cfg(test)]
            resume_disabled: AtomicBool::new(false),
            #[cfg(test)]
            confirmation_disabled: AtomicBool::new(false),
        }))
    }

    pub(crate) fn start(self: &Arc<Self>, node: Node) -> Workers {
        let _ = self.node.set(node);
        let ticking = self.clone();
        let (writes, queue) = mpsc::channel(WRITE_QUEUE);
        let _ = self.writes.set(writes);
        let writer = self.clone();
        let resuming = self.clone();
        let vouching = self.clone();
        let mut workers = vec![
            tokio::spawn(async move { ticking.tick().await }),
            tokio::spawn(async move { writer.write_batches(queue).await }),
            tokio::spawn(async move { resuming.resume_transitions().await }),
            tokio::spawn(async move { vouching.vouch().await }),
        ];
        if self.database.gate().is_some() {
            workers.push(tokio::spawn(self.clone().release_loss_prefix()));
        }
        for _ in 0..16 {
            let incoming = self.clone();
            workers.push(tokio::spawn(async move { incoming.accept().await }));
        }
        Workers(workers)
    }

    pub(crate) fn bootstrap_member(&self) -> Member {
        let mut member = Member::from_peer(&Peer {
            identity: self.local,
            addresses: self.options.advertised_addresses.clone(),
        });
        member.ca.clone_from(&self.options.bootstrap_ca);
        member.api_address = self.options.bootstrap_api_address;
        member
            .leaf_spki
            .clone_from(&self.options.bootstrap_leaf_spki);
        member
            .control_endpoints
            .clone_from(&self.options.bootstrap_control_endpoints);
        member
    }

    fn node(&self) -> io::Result<&Node> {
        self.node.get().ok_or_else(unavailable)
    }

    pub(crate) fn clock(&self) -> &dyn Clock {
        self.options.clock.as_ref()
    }

    pub(crate) fn clock_source(&self) -> Arc<dyn Clock> {
        self.options.clock.clone()
    }

    pub(crate) async fn local_leader(&self) -> io::Result<bool> {
        let local = self.local;
        self.node()?
            .with_raft_state(move |state| {
                state.server_state.is_leader() && voter_authority(local, state)
            })
            .await
            .map_err(|_| unavailable())
    }

    async fn accept(self: Arc<Self>) {
        loop {
            let channel = self.options.transport.accept().await;
            if let Ok(channel) = channel {
                if deadline(self.clock(), RPC_TIMEOUT, self.authorize(channel.peer))
                    .await
                    .is_ok()
                {
                    let _ = self.sessions.register(&self, channel, false);
                }
            } else {
                self.clock().sleep(HEARTBEAT).await;
            }
        }
    }

    async fn tick(self: Arc<Self>) {
        let mut tick = 0;
        loop {
            self.clock().sleep(HEARTBEAT).await;
            tick += 1;
            let _ = deadline(self.clock(), RPC_TIMEOUT, self.tick_once(tick)).await;
        }
    }

    async fn tick_once(self: &Arc<Self>, tick: u64) -> io::Result<()> {
        let node = self.node()?;
        let local = self.local;
        let jitter = mix(self.options.timing_seed ^ local.node_id.as_u128() as u64 ^ (tick / 10));
        let election_age = ELECTION_MIN + Duration::from_millis(jitter % ELECTION_JITTER_MS);
        let old_contact = self
            .clock()
            .now()
            .saturating_duration_since(*self.last_contact.lock().unwrap())
            >= election_age;
        let (campaign, leader, basis, is_leader) = node
            .with_raft_state(move |state| {
                let (committed, effective) = memberships(state);
                let local_voter = consensus_voter(local, state);
                let leader = state
                    .vote_ref()
                    .is_committed()
                    .then(|| *state.vote_ref().leader_id().node_id());
                let is_leader = state.server_state.is_leader();
                let campaign = local_voter && !is_leader && old_contact;
                let leader = leader.filter(|id| *id != local.node_id).map(|id| {
                    effective
                        .get_node(&id)
                        .or_else(|| committed.get_node(&id))
                        .map(|member| member.peer(local))
                        .ok_or(id)
                });
                (
                    campaign,
                    leader,
                    *effective.log_id(),
                    is_leader && local_voter,
                )
            })
            .await
            .map_err(|_| unavailable())?;
        let established = basis.is_some();
        // A leader this node's own configurations do not list, which a
        // trusted voter vouched for.
        let leader = leader.and_then(|leader| {
            leader
                .or_else(|id| self.vouched.lock().unwrap().peer(basis, id).ok_or(()))
                .ok()
        });

        if is_leader {
            self.allow_local(&[]).await?;
            node.trigger()
                .heartbeat()
                .await
                .map_err(|_| unavailable())?;
        }
        if campaign {
            let _guard = self.authority.lock().await;
            self.allow_campaign().await?;
            // No automatic elect, transfer or former-leader campaign is enabled
            // on this lane. This is the only explicit election trigger.
            node.trigger()
                .elect(true)
                .await
                .map_err(|_| unavailable())?;
            *self.last_contact.lock().unwrap() = self.clock().now();
        }
        if let Some(leader) = leader {
            let _ = self.sessions.connect(self, &leader).await;
        } else if !established && !self.options.seed_peers.is_empty() {
            let index = tick as usize % self.options.seed_peers.len();
            let _ = self
                .sessions
                .connect(self, &self.options.seed_peers[index])
                .await;
        }
        Ok(())
    }

    async fn authorize(&self, peer: PeerIdentity) -> io::Result<()> {
        self.authorize_role(peer, PeerRole::Connection).await
    }

    async fn authorize_role(&self, peer: PeerIdentity, role: PeerRole) -> io::Result<()> {
        if !peer.valid() || !self.local.same_group(peer) || peer.node_id == self.local.node_id {
            return Err(refused());
        }
        let seeded = self
            .options
            .seed_peers
            .iter()
            .any(|seed| seed.identity == peer);
        let (allowed, basis) = self
            .node()?
            .with_raft_state(move |state| {
                let (committed, effective) = memberships(state);
                let allowed = match role {
                    PeerRole::Connection | PeerRole::Consensus if effective.log_id().is_none() => {
                        seeded
                    }
                    PeerRole::Connection => {
                        admission::member(peer, effective) || admission::member(peer, committed)
                    }
                    PeerRole::Consensus => consensus_voter(peer, state),
                    PeerRole::Member => {
                        admission::member(peer, committed) && admission::member(peer, effective)
                    }
                    PeerRole::Control => voter_authority(peer, state),
                };
                (allowed, *effective.log_id())
            })
            .await
            .map_err(|_| unavailable())?;
        if allowed {
            return Ok(());
        }
        // Raft traffic only, never client authority: a voter this node
        // trusts vouched for the peer while this node's configuration is
        // behind. See `Vouched`.
        if matches!(role, PeerRole::Connection | PeerRole::Consensus) && basis.is_some() {
            if self.vouched.lock().unwrap().admits(basis, peer) {
                return Ok(());
            }
            self.refused_peer.store(true, Ordering::Release);
        }
        Err(refused())
    }

    fn record_contact(&self, identity: PeerIdentity, applied: Option<crate::raft::LogId>) {
        let mut contacts = self.contacts.lock().unwrap();
        if contacts.len() == MAX_PEERS && !contacts.contains_key(&identity.node_id) {
            if let Some(oldest) = contacts
                .iter()
                .min_by_key(|(_, contact)| contact.at)
                .map(|(id, _)| *id)
            {
                contacts.remove(&oldest);
            }
        }
        let previous = contacts
            .get(&identity.node_id)
            .filter(|contact| contact.identity == identity);
        let applied = applied
            .as_ref()
            .map(LogPosition::from_log_id)
            .or_else(|| previous.and_then(|contact| contact.applied));
        contacts.insert(
            identity.node_id,
            PeerContact {
                identity,
                at: self.clock().now(),
                applied,
            },
        );
    }

    pub(crate) fn gate(&self, request: GateRequest<'_>) -> io::Result<()> {
        match self.options.gate.check(request) {
            GateDecision::Allow => Ok(()),
            GateDecision::Refuse => Err(io::Error::other("consensus gate refused")),
        }
    }

    pub(crate) async fn require_voter(&self) -> io::Result<()> {
        let local = self.local;
        self.node()?
            .with_raft_state(move |state| voter_authority(local, state))
            .await
            .map_err(|_| unavailable())?
            .then_some(())
            .ok_or_else(refused)
    }

    // The Raft gate uses consensus eligibility. Client paths also require
    // voter authority before reading or submitting domain commands.
    pub(crate) async fn allow_local(&self, entries: &[GateEntry<'_>]) -> io::Result<()> {
        let local = self.local;
        let (term, committed_index, voter) = self
            .node()?
            .with_raft_state(move |state| {
                (
                    state.vote_ref().leader_id().term(),
                    state.local_committed().map(|id| id.index),
                    consensus_voter(local, state),
                )
            })
            .await
            .map_err(|_| unavailable())?;
        if !voter
            || (entries.iter().any(|entry| entry.voter_sets.is_some())
                && renewal::membership_fenced(&self.database).await?)
        {
            return Err(refused());
        }
        self.gate(GateRequest::Append {
            leader: self.local,
            term,
            committed_index,
            entries,
        })
    }

    pub(crate) async fn allow_campaign(&self) -> io::Result<()> {
        let current_term = self
            .node()?
            .with_raft_state(|state| state.vote_ref().leader_id().term())
            .await
            .map_err(|_| unavailable())?;
        self.gate(GateRequest::Campaign {
            local: self.local,
            current_term,
        })
    }

    pub(crate) async fn verify_local_incarnation(&self) -> io::Result<()> {
        let local = self.local;
        let stored = self
            .node()?
            .with_raft_state(move |state| {
                state
                    .membership_state
                    .effective()
                    .get_node(&local.node_id)
                    .map(|member| member.incarnation())
            })
            .await
            .map_err(|_| unavailable())?;
        if stored.is_some_and(|incarnation| incarnation != local.incarnation) {
            return Err(refused());
        }
        Ok(())
    }

    pub(crate) fn requires_leader_proof(&self, command: &Command) -> bool {
        self.options.gate.requires_leader_proof(command)
            || single_voter_command(self.options.gate.as_ref(), command)
            || self.options.gate.is_renewal(command)
            || self.options.gate.loss_subject(command).is_some()
    }

    /// The gate's extra screen for a voter relaying another node's command.
    /// Forwarded-command admission has already allowed the relay.
    fn allows_node_relay(&self, from: PeerIdentity, command: &Command) -> bool {
        let Command::V2(body) = command;
        match body.actor {
            canaveral_domain::Actor::Node(actor)
                if actor.node_id != from.node_id || actor.incarnation != from.incarnation =>
            {
                self.options.gate.allow_node_relay(from, actor, command)
            }
            _ => true,
        }
    }

    pub(crate) async fn write_local(&self, command: Command) -> io::Result<Outcome> {
        self.write(Prepared::local(command)).await
    }

    async fn write(&self, prepared: Prepared) -> io::Result<Outcome> {
        self.require_voter().await?;
        let Prepared::Command { command, .. } = &prepared else {
            return Err(refused());
        };
        if self.requires_leader_proof(command) {
            return Err(refused());
        }
        self.allow_local(&[GateEntry {
            index: None,
            position: None,
            command: Some(command),
            voter_sets: None,
            leader_command: None,
        }])
        .await?;
        let (reply, result) = oneshot::channel();
        self.writes
            .get()
            .ok_or_else(unavailable)?
            .try_send((prepared, reply))
            .map_err(|_| unavailable())?;
        result.await.map_err(|_| unavailable())?
    }

    async fn write_batches(&self, mut queue: mpsc::Receiver<QueuedWrite>) {
        while let Some(first) = queue.recv().await {
            let mut batch = vec![first];
            if !self.database.has_loss_prefix_hold() {
                self.clock().sleep(Duration::from_millis(1)).await;
                while batch.len() < WRITE_BATCH {
                    let Ok(next) = queue.try_recv() else {
                        break;
                    };
                    batch.push(next);
                }
            }
            let commands = batch.iter().map(|(command, _)| command.clone()).collect();
            match self.submit_batch(commands).await {
                Ok(responses) => {
                    self.send_batch_replies(responses, batch.into_iter().map(|(_, reply)| reply))
                        .await
                }
                Err(error)
                    if loss_retention::write_error(&error) == StoreError::LossRetentionFull =>
                {
                    // A hold can begin while collecting a batch. Split only a
                    // refused batch so its first command can resolve a slot.
                    for (command, reply) in batch {
                        match self.submit_batch(vec![command]).await {
                            Ok(responses) => self.send_batch_replies(responses, [reply]).await,
                            Err(error) => {
                                let _ = reply.send(Err(error));
                            }
                        }
                    }
                }
                Err(_) => {}
            }
        }
    }

    async fn send_batch_replies(
        &self,
        (mut responses, mut first): SubmittedBatch,
        replies: impl IntoIterator<Item = ProposalReply>,
    ) {
        use futures_util::StreamExt;
        let _ = deadline(self.clock(), RPC_TIMEOUT, async {
            for reply in replies {
                if let Some(Ok(Ok(result))) = match first.take() {
                    Some(first) => first,
                    None => responses.next().await,
                } {
                    if let Some(outcome) = result.response {
                        let _ = reply.send(Ok(outcome));
                    }
                }
            }
            Ok(())
        })
        .await;
    }

    async fn submit_batch(&self, commands: Vec<Prepared>) -> io::Result<SubmittedBatch> {
        self.submit_batch_bound(commands, None).await
    }

    async fn submit_batch_bound(
        &self,
        commands: Vec<Prepared>,
        stamped: Option<LeaderCommandAuthority>,
    ) -> io::Result<SubmittedBatch> {
        use futures_util::StreamExt;
        use openraft::raft::WriteOption;
        let node = self.node()?;
        let mut commands_for_policy = commands.iter().filter_map(|prepared| match prepared {
            Prepared::Command { command, .. } => Some(command.as_ref()),
            Prepared::LeaderIntent(request) | Prepared::LeaderConfirmation { request, .. } => {
                Some(request.command())
            }
            _ => None,
        });
        let single_voter = commands_for_policy
            .clone()
            .any(|command| single_voter_command(self.options.gate.as_ref(), command));
        let renewal = commands_for_policy
            .clone()
            .any(|command| self.options.gate.is_renewal(command));
        let loss =
            commands_for_policy.any(|command| self.options.gate.loss_subject(command).is_some());
        if (single_voter || renewal || loss) && stamped.is_none() {
            return Err(refused());
        }
        // Serialize with inbound Raft operations and membership changes
        // through submission. With a durable gate, hold through the append.
        let guard = self.authority.lock().await;
        let local = self.local;
        // A trust archive verifies against committed evidence when it applies,
        // so any Raft leader may append it, including one that leaves at the
        // final step of the joint configuration it must be committed in.
        let archive_only = commands
            .iter()
            .all(|command| matches!(command, crate::raft::Prepared::ArchiveTrust(_)));
        let pinned = if renewal || loss {
            Some(self.signing_roster().await.map_err(|_| refused())?)
        } else {
            None
        };
        let (vote, engine_tail, can_propose, membership, stable_single, roster_matches) = node
            .with_raft_state(move |state| {
                let effective = state.membership_state.effective();
                let stable_single = matches!(effective.get_joint_config().as_slice(), [voters] if voters.len() == 1)
                    && state.membership_state.committed().log_id() == effective.log_id();
                (
                    *state.vote_ref(),
                    state.log_ids.last().copied(),
                    state.server_state.is_leader()
                        && (voter_authority(local, state)
                            || (archive_only && raft_voter(local, effective))),
                    effective.log_id().map(Revision::from_log_id),
                    stable_single,
                    pinned.is_none_or(|roster| renewal::agrees(state, &roster)),
                )
            })
            .await
            .map_err(|_| unavailable())?;
        if !roster_matches {
            self.refuse_renewal().await.map_err(|_| unavailable())?;
            return Err(refused());
        }
        // A stamped leader command waits for the same leader, term and
        // roster it sampled. Another leadership makes it unavailable.
        if (single_voter && !stable_single)
            || stamped.is_some_and(|authority| {
                !vote.is_committed()
                    || *vote.leader_id().node_id() != local.node_id
                    || authority.leader != local
                    || authority.term != vote.leader_id().term()
                    || Some(authority.membership) != membership
            })
        {
            return Err(unavailable());
        }
        if !can_propose {
            return Err(refused());
        }
        let options = WriteOption::expect_leader(vote.leader_id().to_committed());
        let (expected, mut flushed, options) = if self.database.gate().is_some() {
            let mut flushed = self.database.flushed_appends();
            flushed.borrow_and_update();
            let Some((tail, expected)) = persistence::admit_local(
                &self.database,
                self.local,
                vote,
                commands
                    .iter()
                    .cloned()
                    .map(crate::raft::Payload::Normal)
                    .collect(),
            )
            .await?
            else {
                return Err(io::ErrorKind::WouldBlock.into());
            };
            if (single_voter || renewal || loss) && Some(tail) != engine_tail {
                return Err(unavailable());
            }
            (
                Some(expected),
                Some(flushed),
                options.with_last_log_id(tail),
            )
        } else if stamped.is_some() {
            // Leader commands need the durable gate to check their proof.
            return Err(refused());
        } else {
            (
                None,
                None,
                options.with_last_log_id(engine_tail.ok_or_else(unavailable)?),
            )
        };
        let mut responses = node
            .client_write_many(commands, options)
            .await
            .map_err(|_| unavailable())?;
        let first = if let (Some(expected), Some(flushed)) = (expected, &mut flushed) {
            tokio::select! {
                result = responses.next() => Some(result),
                _ = flushed.wait_for(|id| id.is_some_and(|id| id >= expected)) => None,
            }
        } else {
            None
        };
        drop(guard);
        Ok((responses, first))
    }

    async fn has_history(&self) -> io::Result<bool> {
        if self.has_history.load(Ordering::Acquire) {
            return Ok(true);
        }
        let local = self.local;
        let history = self
            .database
            .run(move |handle| {
                let membership = crate::database::raft_state::<crate::raft::Membership>(
                    &handle.connection,
                    crate::raft::MEMBERSHIP,
                )?;
                Ok(membership.is_some_and(|membership| {
                    membership
                        .get_node(&local.node_id)
                        .is_some_and(|member| member.incarnation() == local.incarnation)
                }))
            })
            .await
            .map_err(|_| unavailable())?;
        if history {
            self.has_history.store(true, Ordering::Release);
        }
        Ok(history)
    }

    // Raft updates committed membership as it commits the log. This is
    // only a bootstrap hint tied to the sending term, never a quorum read.
    async fn admits_learner(&self, peer: PeerIdentity, vote: Vote) -> io::Result<bool> {
        self.node()?
            .with_raft_state(move |state| {
                let (committed, effective) = memberships(state);
                let is_learner = |membership: &crate::raft::Membership| {
                    admission::member(peer, membership) && !raft_voter(peer, membership)
                };
                state.server_state.is_leader()
                    && state.vote_ref() == &vote
                    && is_learner(committed)
                    && is_learner(effective)
            })
            .await
            .map_err(|_| unavailable())
    }

    async fn dispatch(
        self: &Arc<Self>,
        from: PeerIdentity,
        request: Request,
        incoming: &mut Option<wire::ReceiveSnapshot>,
    ) -> io::Result<Response> {
        let node = self.node()?;
        // Vote and append take the guard before evaluating membership. Snapshot
        // finish rechecks under that guard after validating the received data.
        let (sender, _, serialize) = request_policy(&request);
        let guard = if serialize {
            Some(self.authority.clone().lock_owned().await)
        } else {
            None
        };
        self.authorize_role(from, sender).await?;
        match request {
            Request::Vote { request, pre_vote } => {
                let guard = guard.expect("vote admission guard");
                let local = self.local;
                // Whether this node's vote counts is the candidate's
                // decision, against its own configuration, as in Raft. A
                // member grants or refuses by term and log alone, whatever
                // role its own, possibly older, configuration gives it.
                let may_vote = node
                    .with_raft_state(move |state| {
                        let (committed, effective) = memberships(state);
                        admission::member(local, committed) || admission::member(local, effective)
                    })
                    .await
                    .map_err(|_| unavailable())?;
                if !may_vote
                    || !self.has_history().await?
                    || request.leadership_transfer_from.is_some()
                {
                    return Err(refused());
                }
                let term = verified_vote(from, &request.vote, false)?;
                if self.options.gate.check(GateRequest::Vote {
                    candidate: from,
                    term,
                    pre_vote,
                }) == GateDecision::Refuse
                {
                    return self.deferred_vote(term).await;
                }
                let change =
                    persistence::vote_change(local, request.vote, Some(request.last_log_id));
                if self.database.gate().is_some()
                    && !persistence::admit(&self.database, move |tx, gate| {
                        persistence::permits(tx, gate, &change)
                    })
                    .await?
                {
                    return self.deferred_vote(term).await;
                }
                let node = node.clone();
                let database = self.database.clone();
                finish_admitted(guard, async move {
                    let response = if pre_vote {
                        node.pre_vote(request).await
                    } else {
                        database.remember_candidate(request.vote, request.last_log_id);
                        node.vote(request).await
                    };
                    response.map(Response::Vote).map_err(|_| unavailable())
                })
                .await
            }
            Request::Append(request, admit_learner) => {
                let guard = guard.expect("append admission guard");
                let term = verified_vote(from, &request.vote, true)?;
                if !admit_learner && !self.has_history().await? {
                    return Ok(Response::MissingHistory);
                }
                if request.entries.iter().any(|entry| {
                    admission::append_relay(&entry.payload) == admission::AppendRelay::LocalOnly || matches!(&entry.payload,
                    crate::raft::Payload::Membership(membership) | crate::raft::Payload::Control(membership, _)
                        if !valid_members(membership.nodes()))
                }) {
                    return Err(invalid());
                }
                let mut previous = request.prev_log_id.map(|id| id.index);
                for entry in &request.entries {
                    if previous.map_or(Some(0), |index| index.checked_add(1))
                        != Some(entry.log_id.index)
                    {
                        return Err(invalid());
                    }
                    previous = Some(entry.log_id.index);
                }
                let committed = node
                    .with_raft_state(|state| state.local_committed().copied())
                    .await
                    .map_err(|_| unavailable())?;
                let request = match persistence::admit_append(
                    &self.database,
                    self.options.gate.clone(),
                    self.local,
                    from,
                    request,
                    committed,
                )
                .await?
                {
                    Ok(request) => request,
                    Err(persistence::AppendRefusal::Deferred) => return Ok(Response::Deferred),
                    Err(persistence::AppendRefusal::Compacted { through, anchor }) => {
                        return Ok(Response::Append(
                            Err(openraft::raft::StreamAppendError::Conflict(through)),
                            Some(anchor),
                        ));
                    }
                    Err(persistence::AppendRefusal::Conflict(id)) => {
                        return Ok(Response::Append(
                            Err(openraft::raft::StreamAppendError::Conflict(id)),
                            None,
                        ));
                    }
                };
                let lane = self.clone();
                let node = node.clone();
                #[cfg(test)]
                let loss_match = request.entries.iter().any(|entry| {
                    matches!(
                        loss_history::classified(self.options.gate.as_ref(), entry),
                        Some((_, LeaderCommandPhase::Confirmation { .. }, _))
                    )
                });
                let reply = finish_admitted(guard, async move {
                    let result = node
                        .append_entries(request)
                        .await
                        .map_err(|_| unavailable())?;
                    if let Ok(through) = result {
                        if lane.database.gate().is_some() {
                            let database = lane.database.clone();
                            let acknowledged = database
                                .clone()
                                .run(move |handle| {
                                    let tx = handle
                                        .connection
                                        .transaction()
                                        .map_err(crate::database::sql_error)?;
                                    let acknowledgement = DurableChange::AppendAcknowledgement {
                                        leader: from,
                                        term,
                                        through: through.as_ref().map(LogPosition::from_log_id),
                                    };
                                    crate::raft::authorize_storage(
                                        &database,
                                        &tx,
                                        &acknowledgement,
                                    )?;
                                    tx.commit().map_err(crate::database::sql_error)?;
                                    crate::raft::notify_storage(&database, &acknowledgement);
                                    Ok(())
                                })
                                .await;
                            if acknowledged.is_err() && lane.database.gate_faulted() {
                                let _ = node.try_shutdown().await;
                            }
                            acknowledged.map_err(|_| unavailable())?;
                        }
                        *lane.last_contact.lock().unwrap() = lane.clock().now();
                    }
                    let applied = diagnostics::applied_position(&node);
                    Ok(Response::Append(result.map_err(Into::into), applied))
                })
                .await;
                #[cfg(test)]
                if loss_match && matches!(&reply, Ok(Response::Append(Ok(_), _))) {
                    tests::pause(&self.pause_loss_append_reply).await;
                }
                reply
            }
            Request::Voters => {
                let local = self.local;
                let (basis, voters) = node
                    .with_raft_state(move |state| {
                        // Only the committed configuration: it never rolls
                        // back, so what an asker learns from it cannot
                        // outlast a proposal that is later abandoned. See
                        // `Vouched`.
                        let (committed, _) = memberships(state);
                        let voters: std::collections::BTreeMap<_, _> = committed
                            .voter_ids()
                            .filter_map(|id| committed.get_node(&id).map(|member| (id, member)))
                            .map(|(id, member)| (id, member.peer(local)))
                            .collect();
                        (*committed.log_id(), voters.into_values().collect())
                    })
                    .await
                    .map_err(|_| unavailable())?;
                Ok(Response::Voters { basis, voters })
            }
            Request::ActiveLeafPin => Ok(Response::ActiveLeafPin(
                self.options.transport.active_leaf_pin(),
            )),
            Request::Progress => {
                #[cfg(test)]
                if let Some(position) = *self.test_progress.lock().unwrap() {
                    return Ok(Response::Progress(Some(position)));
                }
                self.database
                    .run(|handle| crate::raft::last_applied(&handle.connection))
                    .await
                    .map(Response::Progress)
                    .map_err(|_| unavailable())
            }
            Request::Barrier => {
                self.require_voter().await?;
                self.allow_local(&[]).await?;
                let (boundary, _) = node
                    .get_read_log_id(ReadPolicy::ReadIndex)
                    .await
                    .map_err(|_| unavailable())?;
                self.require_voter().await?;
                self.authorize_role(from, PeerRole::Control).await?;
                Ok(Response::Boundary(*boundary.log_id()))
            }
            Request::Propose(command) => {
                // An early refusal. Every replica checks the rule again at
                // apply, against the membership committed before the entry.
                let (committed, effective) = node
                    .with_raft_state(|state| {
                        (
                            state.membership_state.committed().as_ref().clone(),
                            state.membership_state.effective().as_ref().clone(),
                        )
                    })
                    .await
                    .map_err(|_| unavailable())?;
                if !admission::permitted(&command, from, &committed)
                    || !admission::permitted(&command, from, &effective)
                    || !bounded_command(&command)
                    || !self.allows_node_relay(from, &command)
                {
                    return Err(refused());
                }
                match self
                    .write(Prepared::Command {
                        command: Box::new(command),
                        forwarded_by: Some(from),
                    })
                    .await
                {
                    Ok(outcome) => Ok(Response::Outcome(outcome)),
                    Err(error)
                        if loss_retention::write_error(&error) == StoreError::LossRetentionFull =>
                    {
                        Ok(Response::Deferred)
                    }
                    Err(error) => Err(error),
                }
            }
            Request::SnapshotBegin {
                vote,
                meta,
                size,
                admit_learner,
            } => {
                if !admit_learner && !self.has_history().await? {
                    return Ok(Response::MissingHistory);
                }
                verified_vote(from, &vote, true)?;
                let limits = self.database.snapshot_limits();
                if size == 0 || size > limits.total_bytes {
                    return Err(invalid());
                }
                {
                    let _guard = self.authority.lock().await;
                    self.authorize_role(from, PeerRole::Consensus).await?;
                    if !self
                        .admit_snapshot(from, vote, meta.last_log_id.ok_or_else(invalid)?)
                        .await?
                    {
                        return Ok(Response::Deferred);
                    }
                }
                *incoming = Some(
                    wire::ReceiveSnapshot::begin(
                        self.database.directory(),
                        vote,
                        meta,
                        size,
                        self.clock().now(),
                    )
                    .await?,
                );
                Ok(Response::Unit)
            }
            Request::SnapshotChunk { offset, bytes } => {
                incoming
                    .as_mut()
                    .ok_or_else(invalid)?
                    .write(offset, &bytes, self.clock().now())
                    .await?;
                Ok(Response::Unit)
            }
            Request::SnapshotFinish => {
                let transfer = incoming.take().ok_or_else(invalid)?;
                let image = transfer
                    .finish(
                        self.marker,
                        self.database.snapshot_limits(),
                        self.clock().now(),
                    )
                    .await?;
                #[cfg(test)]
                tests::pause(&self.pause_install).await;
                let guard = self.authority.clone().lock_owned().await;
                self.authorize_role(from, PeerRole::Consensus).await?;
                let position = image.1.meta.last_log_id.ok_or_else(invalid)?;
                let vote = image.0;
                let admissible = node
                    .with_raft_state(move |state| {
                        state.vote_ref() <= &vote
                            && state.local_committed().is_none_or(|committed| {
                                committed.index <= position.index && committed <= &position
                            })
                    })
                    .await
                    .map_err(|_| unavailable())?;
                if !admissible {
                    return Err(invalid());
                }
                if !self.admit_snapshot(from, vote, position).await? {
                    return Ok(Response::Deferred);
                }
                let node = node.clone();
                finish_admitted(guard, async move {
                    node.install_full_snapshot(vote, image.1)
                        .await
                        .map(Response::Snapshot)
                        .map_err(|_| unavailable())
                })
                .await
            }
        }
    }

    async fn admit_snapshot(
        &self,
        from: PeerIdentity,
        vote: Vote,
        position: crate::raft::LogId,
    ) -> io::Result<bool> {
        if self.options.gate.check(GateRequest::Append {
            leader: from,
            term: vote.leader_id().term(),
            committed_index: Some(position.index),
            entries: &[],
        }) == GateDecision::Refuse
        {
            return Ok(false);
        }
        if self.database.gate().is_none() {
            return Ok(true);
        }
        let local = self.local;
        let committed = self
            .node()?
            .with_raft_state(|state| state.local_committed().copied())
            .await
            .map_err(|_| unavailable())?;
        persistence::admit(&self.database, move |tx, gate| {
            persistence::admits_snapshot(tx, gate, local, vote, position, committed)
        })
        .await
    }

    async fn deferred_vote(&self, candidate_term: u64) -> io::Result<Response> {
        let current: Option<Vote> = self
            .database
            .run(|handle| crate::database::raft_state(&handle.connection, crate::raft::VOTE))
            .await
            .map_err(|_| unavailable())?;
        Ok(match current {
            Some(vote) if vote.leader_id().term() > candidate_term => {
                Response::Vote(VoteResponse::new(vote, None, false))
            }
            _ => Response::Deferred,
        })
    }

    async fn known_leader(&self) -> io::Result<Peer> {
        let local = self.local;
        self.node()?
            .with_raft_state(move |state| {
                let vote = state.vote_ref();
                let leader = vote.leader_id().node_id();
                if !vote.is_committed() || *leader == local.node_id {
                    return None;
                }
                state
                    .membership_state
                    .effective()
                    .get_node(leader)
                    .map(|member| member.peer(local))
            })
            .await
            .map_err(|_| unavailable())?
            .ok_or_else(unavailable)
    }

    pub(crate) async fn proposal_route(&self, command: &Command) -> io::Result<ProposalRoute> {
        let requirement = admission::requirement(command, self.local);
        let local = self.local;
        self.node()?
            .with_raft_state(move |state| {
                let (committed, effective) = memberships(state);
                let voter = voter_authority(local, state);
                match requirement {
                    Some(rule) if rule.needs_voter() && !voter => ProposalRoute::VoterRequired,
                    _ if voter && state.server_state.is_leader() => ProposalRoute::Local,
                    None => ProposalRoute::Refused,
                    Some(_)
                        if admission::member(local, committed)
                            && admission::member(local, effective) =>
                    {
                        ProposalRoute::Forward
                    }
                    Some(_) => ProposalRoute::Refused,
                }
            })
            .await
            .map_err(|_| unavailable())
    }

    pub(crate) async fn forward_write(
        self: &Arc<Self>,
        command: Command,
    ) -> Result<Outcome, StoreError> {
        deadline(self.clock(), RPC_TIMEOUT, async {
            let leader = self.known_leader().await?;
            let response = self
                .rpc(&leader, Request::Propose(command), RPC_TIMEOUT)
                .await?;
            match response {
                Response::Outcome(outcome) => Ok(outcome),
                Response::Deferred => Err(io::Error::other(loss_retention::Full)),
                _ => Err(invalid()),
            }
        })
        .await
        .map_err(|error| loss_retention::write_error(&error))
    }

    pub(crate) async fn forward_read(self: &Arc<Self>) -> Result<(), StoreError> {
        self.forward_read_boundary().await.map(|_| ())
    }

    pub(super) async fn forward_read_boundary(
        self: &Arc<Self>,
    ) -> Result<(PeerIdentity, LogPosition), StoreError> {
        deadline(self.clock(), RPC_TIMEOUT, async {
            let leader = self.known_leader().await?;
            let response = self.rpc(&leader, Request::Barrier, RPC_TIMEOUT).await?;
            let Response::Boundary(boundary) = response else {
                return Err(invalid());
            };
            let through = LogPosition::from_log_id(&boundary);
            if through.leader != leader.identity.node_id {
                return Err(invalid());
            }
            self.node()?
                .wait(None)
                .applied_index_at_least(Some(boundary.index), "forwarded read boundary")
                .await
                .map_err(|_| unavailable())?;
            self.require_voter().await?;
            Ok((leader.identity, through))
        })
        .await
        .map_err(|_| StoreError::Unavailable)
    }

    pub(super) fn routed_peer(&self, peer: &Peer) -> Peer {
        let trust = self.database.applied_trust();
        let trust = trust.borrow();
        let mut peer = peer.clone();
        if trust
            .issuers
            .get(&peer.identity.node_id)
            .is_some_and(|(id, _)| *id == peer.identity)
        {
            if let Some(endpoints) = trust.endpoints.get(&peer.identity.node_id) {
                peer.addresses.clone_from(&endpoints.replication);
            }
        }
        peer
    }

    async fn rpc(
        self: &Arc<Self>,
        peer: &Peer,
        request: Request,
        timeout: Duration,
    ) -> io::Result<Response> {
        deadline(self.clock(), timeout, async {
            let (_, responder, _) = request_policy(&request);
            let session = self.sessions.connect(self, peer).await?;
            let response = session.call(self, request, timeout).await?;
            self.authorize_role(peer.identity, responder).await?;
            if let Response::Append(_, applied) | Response::Progress(applied) = &response {
                self.record_contact(peer.identity, *applied);
            }
            Ok(response)
        })
        .await
    }

    pub(crate) fn stop(&self) {
        self.sessions.stop();
    }
}

pub(crate) struct Workers(Vec<JoinHandle<()>>);

// A caller or session can time out after Raft accepts an RPC. Keep the
// admission guard until the engine and its post-flush checks have finished.
async fn finish_admitted(
    guard: tokio::sync::OwnedMutexGuard<()>,
    operation: impl Future<Output = io::Result<Response>> + Send + 'static,
) -> io::Result<Response> {
    tokio::spawn(async move {
        let _guard = guard;
        operation.await
    })
    .await
    .map_err(|_| unavailable())?
}

impl Workers {
    pub(crate) async fn stop(mut self) {
        for task in &self.0 {
            task.abort();
        }
        for task in self.0.drain(..) {
            let _ = task.await;
        }
    }
}

impl Drop for Workers {
    fn drop(&mut self) {
        for worker in &self.0 {
            worker.abort();
        }
    }
}

#[derive(Clone)]
pub(crate) struct Network(pub(crate) Option<Arc<Replication>>);

pub(crate) struct Client {
    lane: Option<Arc<Replication>>,
    member: Member,
}

impl RaftNetworkFactory<Types> for Network {
    type Network = Client;

    async fn new_client(&mut self, _: Uuid, member: &Member) -> Client {
        Client {
            lane: self.0.clone(),
            member: member.clone(),
        }
    }
}

impl Client {
    async fn call(
        &self,
        request: Request,
        option: &RPCOption,
    ) -> Result<Response, Unreachable<Types>> {
        let unreachable = || Unreachable::from_string("Raft peer unavailable");
        let lane = self.lane.as_ref().ok_or_else(unreachable)?;
        lane.rpc(
            &self.member.peer(lane.local),
            request,
            option.hard_ttl().min(RPC_TIMEOUT),
        )
        .await
        .map_err(|_| unreachable())
    }
}

impl RaftNetworkV2<Types> for Client {
    type SnapshotData = snapshot::SnapshotFile;

    async fn append_entries(
        &mut self,
        request: AppendEntriesRequest<Types>,
        option: RPCOption,
    ) -> Result<AppendResult<Types>, RPCError<Types>> {
        let lane = self
            .lane
            .as_ref()
            .ok_or_else(|| Unreachable::from_string("Raft peer unavailable"))?;
        let peer = self.member.peer(lane.local);
        let clock = lane.clock();
        let ttl = option.hard_ttl().min(RPC_TIMEOUT);
        let expires = clock.now() + ttl;
        let admit_learner = deadline(clock, ttl, lane.admits_learner(peer.identity, request.vote))
            .await
            .map_err(|_| Unreachable::from_string("Raft peer unavailable"))?;
        let suffix = !request.entries.is_empty();
        let previous = request.prev_log_id;
        let sent: Vec<_> = request.entries.iter().map(|entry| entry.log_id).collect();
        let remaining = loop {
            let now = clock.now();
            let remaining = expires.saturating_duration_since(now);
            if remaining.is_zero() {
                return Err(deferred());
            }
            let cooldown = if suffix {
                lane.sessions
                    .suffix_cooldown(peer.identity.node_id, now)
                    .map_err(|_| deferred())?
            } else {
                Duration::ZERO
            };
            if cooldown.is_zero() {
                break remaining;
            }
            clock.sleep(cooldown.min(remaining)).await;
        };
        let response = lane
            .rpc(&peer, Request::Append(request, admit_learner), remaining)
            .await
            .map_err(|_| Unreachable::from_string("Raft peer unavailable"))?;
        if suffix && matches!(response, Response::Append(..) | Response::Deferred) {
            lane.sessions
                .suffix_result(
                    peer.identity.node_id,
                    clock.now(),
                    matches!(response, Response::Deferred),
                )
                .map_err(|_| deferred())?;
        }
        match response {
            Response::Deferred => Err(deferred()),
            Response::MissingHistory => {
                Err(Unreachable::from_string("replication peer lost durable history").into())
            }
            Response::Append(
                Err(openraft::raft::StreamAppendError::Conflict(through)),
                Some(anchor),
            ) if through.index < anchor.index => {
                // Heartbeat replies have no replication plan to redirect.
                if !suffix {
                    return Err(deferred());
                }
                // Use the receiver's durable anchor only as a hint. A
                // separate Raft probe must confirm it before match advances.
                let next = lane
                    .node()
                    .map_err(|_| deferred())?
                    .with_raft_state(move |state| {
                        if state.log_ids.get(anchor.index) != Some(anchor) {
                            return None;
                        }
                        state.log_ids.get(anchor.index.checked_add(1)?)
                    })
                    .await
                    .map_err(|_| deferred())?;
                match next {
                    Some(next) => Ok(Err(openraft::raft::AppendError::Conflict {
                        log_id: next,
                        hint: Some(openraft::raft::ConflictHint::new(vec![anchor])),
                    })),
                    None => Err(deferred()),
                }
            }
            Response::Append(Ok(matched), _)
                if !append_match_in_request(previous, &sent, matched) =>
            {
                Err(
                    Unreachable::from_string("append reply outside the authenticated request")
                        .into(),
                )
            }
            Response::Append(result, _) => Ok(result.map_err(Into::into)),
            _ => Err(Unreachable::from_string("invalid append response").into()),
        }
    }

    async fn vote(
        &mut self,
        request: VoteRequest<Types>,
        option: RPCOption,
    ) -> Result<VoteResponse<Types>, RPCError<Types>> {
        match self
            .call(
                Request::Vote {
                    request,
                    pre_vote: false,
                },
                &option,
            )
            .await?
        {
            Response::Vote(result) => Ok(result),
            Response::Deferred => Err(deferred()),
            _ => Err(Unreachable::from_string("invalid vote response").into()),
        }
    }

    async fn pre_vote(
        &mut self,
        request: VoteRequest<Types>,
        option: RPCOption,
    ) -> Result<VoteResponse<Types>, RPCError<Types>> {
        match self
            .call(
                Request::Vote {
                    request,
                    pre_vote: true,
                },
                &option,
            )
            .await?
        {
            Response::Vote(result) => Ok(result),
            Response::Deferred => Err(deferred()),
            _ => Err(Unreachable::from_string("invalid pre-vote response").into()),
        }
    }

    async fn full_snapshot(
        &mut self,
        vote: Vote,
        snapshot: snapshot::Snapshot,
        cancel: impl Future<Output = ReplicationClosed> + Send + 'static,
        _option: RPCOption,
    ) -> Result<SnapshotResponse<Types>, StreamingError<Types>> {
        let lane = self
            .lane
            .as_ref()
            .ok_or_else(|| Unreachable::from_string("Raft peer unavailable"))?;
        let peer = self.member.peer(lane.local);
        tokio::select! {
            result = deadline(lane.clock(), SNAPSHOT_TIMEOUT, wire::send_snapshot(lane, &peer, vote, snapshot)) => {
                match result {
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        lane.clock().sleep(DEFER_MAX).await;
                        Err(NetworkError::from_string("snapshot admission deferred").into())
                    }
                    result => result.map_err(|_| Unreachable::from_string("snapshot transfer failed").into()),
                }
            }
            error = cancel => Err(error.into()),
        }
    }
}

fn deferred() -> RPCError<Types> {
    NetworkError::from_string("consensus admission deferred").into()
}

fn append_match_in_request(
    previous: Option<crate::raft::LogId>,
    sent: &[crate::raft::LogId],
    matched: Option<crate::raft::LogId>,
) -> bool {
    matched == previous || matched.is_some_and(|id| sent.contains(&id))
}

pub(crate) fn single_voter_command(gate: &dyn ConsensusGate, command: &Command) -> bool {
    crate::raft::is_tick(command) || gate.requires_single_voter(command)
}

pub(crate) fn bounded_command(command: &Command) -> bool {
    wire::encode(command, MAX_COMMAND_BYTES).is_ok()
}

pub(crate) async fn timeout<T>(
    lane: &Replication,
    future: impl Future<Output = io::Result<T>>,
) -> Result<T, StoreError> {
    deadline(lane.clock(), RPC_TIMEOUT, future)
        .await
        .map_err(|error| loss_retention::write_error(&error))
}

pub(crate) async fn startup(
    lane: &Replication,
    future: impl Future<Output = Result<(), crate::OpenError>>,
) -> crate::Startup {
    startup_outcome(
        deadline(lane.clock(), crate::STARTUP_TIMEOUT, async {
            future.await.map_err(io::Error::other)
        })
        .await,
    )
}

/// A refusal maps to `Other`, so only the deadline yields `TimedOut`.
pub(crate) fn startup_outcome(result: io::Result<()>) -> crate::Startup {
    match result {
        Ok(()) => crate::Startup::Ready,
        Err(error) if error.kind() == io::ErrorKind::TimedOut => crate::Startup::TimedOut,
        Err(_) => crate::Startup::Refused,
    }
}

fn valid_peer(local: PeerIdentity, peer: &Peer) -> bool {
    local.same_group(peer.identity)
        && peer.identity.valid()
        && peer.identity.node_id != local.node_id
        && peer.addresses.len() <= 4
}

#[derive(Clone, Copy)]
enum PeerRole {
    Connection,
    Consensus,
    Member,
    Control,
}

/// Sender authority, reply authority, and whether admission shares the Raft writer guard.
fn request_policy(request: &Request) -> (PeerRole, PeerRole, bool) {
    use PeerRole::{Connection, Consensus, Control, Member};
    match request {
        Request::Vote { .. } | Request::Append(..) => (Consensus, Connection, true),
        Request::SnapshotBegin { .. } | Request::SnapshotChunk { .. } | Request::SnapshotFinish => {
            (Consensus, Connection, false)
        }
        Request::Progress | Request::ActiveLeafPin => (Control, Connection, false),
        // Any member may ask; only a voter the asker trusts is believed.
        Request::Voters => (Connection, Consensus, false),
        Request::Barrier => (Control, Control, false),
        Request::Propose(_) => (Member, Control, false),
    }
}

pub(crate) enum ProposalRoute {
    Local,
    Forward,
    VoterRequired,
    Refused,
}

fn memberships(
    state: &openraft::RaftState<Types>,
) -> (&crate::raft::Membership, &crate::raft::Membership) {
    (
        state.membership_state.committed(),
        state.membership_state.effective(),
    )
}

// Raft elections and replication use the union while a change is joint.
fn raft_voter(peer: PeerIdentity, membership: &crate::raft::Membership) -> bool {
    admission::member(peer, membership) && membership.voter_ids().any(|id| id == peer.node_id)
}

/// Raft eligibility: a voter of the effective configuration, the latest one
/// in the log, or of the committed one. Such a node campaigns, and this node
/// admits votes, appends and snapshots from such a peer. A new voter whose
/// locally committed configuration still lists it as a learner campaigns in
/// the joint configuration it holds, and a voter removed by a final
/// configuration that has not committed can still lead to commit it.
/// Granting a vote needs only membership; client authority uses
/// `voter_authority` instead.
fn consensus_voter(peer: PeerIdentity, state: &openraft::RaftState<Types>) -> bool {
    let (committed, effective) = memberships(state);
    raft_voter(peer, effective) || raft_voter(peer, committed)
}

fn voter_authority(peer: PeerIdentity, state: &openraft::RaftState<Types>) -> bool {
    let (committed, effective) = memberships(state);
    admission::voter(peer, committed) && admission::voter(peer, effective)
}

fn valid_members<'a>(members: impl Iterator<Item = (&'a Uuid, &'a Member)>) -> bool {
    members.enumerate().all(|(index, (id, member))| {
        index < MAX_PEERS && *id == member.node_id && member.valid_metadata()
    })
}

fn verified_vote(from: PeerIdentity, vote: &Vote, committed: bool) -> io::Result<u64> {
    if vote.is_committed() != committed || vote.leader_id().node_id() != &from.node_id {
        return Err(refused());
    }
    Ok(vote.leader_id().term())
}

fn mix(mut value: u64) -> u64 {
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d049bb133111eb);
    value ^ (value >> 31)
}

fn refused() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, REFUSED)
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid replication frame")
}

fn unavailable() -> io::Error {
    io::Error::other("replication unavailable")
}
