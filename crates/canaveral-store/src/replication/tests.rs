use super::*;
mod liveness;
mod tls_processes;
use crate::{
    tests::{bootstrap, edit, leader_test_command, read_installation, sign_in_command},
    CompactionOptions, OpenOptions, SqliteStore, StartupOptions,
};
use canaveral_domain::{StorageResult, Store};
use openraft::{async_runtime::WatchReceiver, RaftLogReader, ServerState};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::atomic::{AtomicBool, Ordering},
};

const TEST_TIMEOUT: Duration = Duration::from_secs(30);

struct Group {
    seed: u64,
    network: MemoryNetwork,
    directory: tempfile::TempDir,
    identities: Vec<PeerIdentity>,
    nodes: Vec<Option<SqliteStore>>,
    gates: Vec<Arc<TestGate>>,
    gate_mode: GateMode,
    vouch_disabled: Vec<Arc<AtomicBool>>,
    managed: bool,
    policy: Arc<TestMembershipPolicy>,
}

#[derive(Default)]
struct TestMembershipPolicy(StateLock<Option<MembershipStep>>);

impl MembershipPolicy for TestMembershipPolicy {
    fn allow(
        &self,
        step: MembershipStep,
        _: Option<&Configuration>,
        _: Option<&Configuration>,
        _: Option<&MembershipIntent>,
    ) -> bool {
        *self.0.lock().unwrap() != Some(step)
    }
}

fn control_fixture_keys() -> &'static [Vec<u8>; 6] {
    static KEYS: std::sync::OnceLock<[Vec<u8>; 6]> = std::sync::OnceLock::new();
    KEYS.get_or_init(|| {
        let directory =
            std::env::var_os("CANAVERAL_TLS_TEST_DIRECTORY").map(std::path::PathBuf::from);
        std::array::from_fn(|index| match &directory {
            Some(directory) => std::fs::read(
                directory
                    .parent()
                    .unwrap()
                    .join(format!("control-fixture-{index}.pk8")),
            )
            .unwrap(),
            None => rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)
                .unwrap()
                .serialize_der(),
        })
    })
}

fn review_seed(default: u64) -> u64 {
    std::env::var("CANAVERAL_TEST_SEED").map_or(default, |seed| seed.parse().unwrap())
}

fn test_leaf_pin(index: usize) -> Vec<u8> {
    let key = rcgen::KeyPair::try_from(control_fixture_keys()[index].as_slice()).unwrap();
    rcgen::PublicKeyData::subject_public_key_info(&key)
}

fn fresh_leaf_pin() -> Vec<u8> {
    rcgen::PublicKeyData::subject_public_key_info(&rcgen::KeyPair::generate().unwrap())
}

fn control_ca(index: usize) -> canaveral_domain::PublicControlCa {
    let key = rcgen::KeyPair::try_from(control_fixture_keys()[index].as_slice()).unwrap();
    let mut params = rcgen::CertificateParams::default();
    params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    canaveral_domain::PublicControlCa::from_der(params.self_signed(&key).unwrap().der()).unwrap()
}

fn sign_test_checkpoint(evidence: &CommittedTrustEvidence) -> BTreeMap<Uuid, Vec<u8>> {
    use rcgen::SigningKey;
    let message = evidence
        .checkpoint_bytes(evidence.predecessor_digest())
        .unwrap();
    let previous = evidence.predecessor.as_ref().unwrap();
    let sets = match (
        previous.voter_sets.as_slice(),
        evidence.configuration.voter_sets.as_slice(),
    ) {
        ([_, _], [target]) => vec![target],
        (old, _) => old.iter().collect(),
    };
    sets.into_iter()
        .flatten()
        .map(|id| {
            let authority = &evidence.predecessor_trust_bundle.as_ref().unwrap()[id];
            let index = (0..control_fixture_keys().len())
                .find(|index| authority.shares_key_with(&control_ca(*index)))
                .unwrap();
            let key = rcgen::KeyPair::try_from(control_fixture_keys()[index].as_slice()).unwrap();
            (*id, key.sign(&message).unwrap())
        })
        .collect()
}

async fn archive_test_checkpoint(
    store: &SqliteStore,
    position: LogPosition,
) -> Result<(), MembershipError> {
    let evidence = store.committed_trust_evidence(position).await?;
    store
        .archive_trust_checkpoint(TrustCheckpointArchive {
            position,
            signatures: sign_test_checkpoint(&evidence),
        })
        .await
}

async fn apply_test_membership(
    store: &SqliteStore,
    operation: Uuid,
    mut revision: Revision,
) -> Result<MembershipReceipt, MembershipError> {
    loop {
        match store.apply_membership(operation, revision).await {
            Err(MembershipError::CheckpointRequired(position)) => {
                archive_test_checkpoint(store, position).await?;
                revision = store.view().await?.committed.revision.unwrap();
            }
            result => return result,
        }
    }
}

fn log_position(revision: Revision) -> LogPosition {
    LogPosition {
        term: revision.term,
        leader: revision.leader,
        index: revision.index,
    }
}

#[derive(Clone, Copy)]
enum GateMode {
    Test,
    Default,
    ObserveAllow,
}

struct ObserveAllow;

impl ConsensusGate for ObserveAllow {}

#[derive(Default)]
struct TestGate {
    postpone_uniform: AtomicBool,
    postpone_joint: AtomicBool,
    postpone_campaign: AtomicBool,
    refuse_votes: AtomicBool,
    refuse_appends: AtomicBool,
    /// Refuses appends whose leader commit reaches this index; 0 is off.
    withhold_commit: std::sync::atomic::AtomicU64,
    saw_command: AtomicBool,
    empty_appends: std::sync::atomic::AtomicUsize,
    refuse_membership_appends: AtomicBool,
    defer_commit_after: StateLock<Option<u64>>,
    loss_subject: StateLock<Option<LossSubject>>,
    loss_admission: StateLock<Vec<(AssignedConfiguration, LeaderCommandPhase)>>,
    record_loss_evidence: AtomicBool,
    loss_bounds: StateLock<Option<[Option<u64>; 3]>>,
    loss_clock_after_preflight: StateLock<Option<RenewalInstant>>,
    renewal_instant: StateLock<Option<RenewalInstant>>,
    renewal_clock_step: std::sync::atomic::AtomicU64,
    refuse_renewal_signing: AtomicBool,
    relay_node: StateLock<Option<(PeerIdentity, canaveral_domain::NodeActor)>>,
    deferred_suffix: tokio::sync::Notify,
    prefix_ack: tokio::sync::watch::Sender<u64>,
    disagree: std::sync::atomic::AtomicU8,
    observe: StateLock<Option<std::path::PathBuf>>,
    observations: StateLock<[u64; 6]>,
}

impl ConsensusGate for TestGate {
    fn requires_leader_proof(&self, command: &Command) -> bool {
        matches!(&command,
            Command::V2(command) if matches!(command.mutation,
                canaveral_domain::Mutation::SignIn { session_id, .. } if session_id == Uuid::from_u128(6_200)
            )
        )
    }

    fn allow_node_relay(
        &self,
        sender: PeerIdentity,
        actor: canaveral_domain::NodeActor,
        _: &Command,
    ) -> bool {
        // Unset, the gate adds nothing to forwarded-command admission.
        self.relay_node
            .lock()
            .unwrap()
            .is_none_or(|relay| relay == (sender, actor))
    }

    fn requires_single_voter(&self, command: &Command) -> bool {
        matches!(command,
            Command::V2(command) if matches!(command.mutation,
                canaveral_domain::Mutation::SignIn { session_id, .. } if session_id == Uuid::from_u128(6_201)
            )
        )
    }

    fn is_renewal(&self, command: &Command) -> bool {
        let Command::V2(command) = command;
        match &command.mutation {
            canaveral_domain::Mutation::SignIn { session_id, .. } => {
                matches!(session_id.as_u128(), 6_202 | 6_203)
            }
            canaveral_domain::Mutation::Initialise { .. } => command
                .operation
                .as_ref()
                .is_some_and(|operation| (9_500..=9_699).contains(&operation.id.as_u128())),
            _ => false,
        }
    }

    fn renewal_execution_key(&self, command: &Command) -> Option<Uuid> {
        let Command::V2(body) = command;
        if let canaveral_domain::Mutation::Initialise { node_name, .. } = &body.mutation {
            return node_name.strip_prefix("execution ")?.parse().ok();
        }
        None
    }

    fn retired_renewal_execution_key(&self, command: &Command) -> Option<Uuid> {
        let Command::V2(body) = command;
        if let canaveral_domain::Mutation::Initialise { node_name, .. } = &body.mutation {
            return node_name.strip_prefix("retire ")?.parse().ok();
        }
        None
    }

    fn loss_subject(&self, command: &Command) -> Option<LossSubject> {
        let Command::V2(body) = command;
        matches!(body.mutation, canaveral_domain::Mutation::SignIn { session_id, .. } if session_id == Uuid::from_u128(6_200))
            .then(|| *self.loss_subject.lock().unwrap())
            .flatten()
    }

    fn authorize_loss_append(
        &self,
        assigned: &AssignedConfiguration,
        phase: LeaderCommandPhase,
        _: LossSubject,
        _: &Command,
        state: &mut GateState<'_>,
    ) -> io::Result<GateDecision> {
        if matches!(phase, LeaderCommandPhase::Confirmation { .. })
            && state.get("hold-loss-confirmation")?.is_some()
        {
            self.deferred_suffix.notify_one();
            return Ok(GateDecision::Refuse);
        }
        self.loss_admission
            .lock()
            .unwrap()
            .push((assigned.clone(), phase));
        Ok(GateDecision::Allow)
    }

    fn authorize_timed_loss(
        &self,
        admission: &LossAdmission<'_>,
        _: &Command,
        _: &dyn canaveral_domain::Reader,
    ) -> bool {
        // The fixture expects two protected executions. The third is unprotected.
        let wait = match *self.loss_bounds.lock().unwrap() {
            None => 0,
            Some([Some(first), Some(second), _]) => first.max(second),
            Some(_) => return false,
        };
        let start = admission
            .grant_cutoff
            .map_or(admission.installation.elapsed_nanos, |grant| {
                grant
                    .at
                    .elapsed_nanos
                    .max(admission.installation.elapsed_nanos)
            });
        let allowed = admission.sampled_at.elapsed_nanos.saturating_sub(start) >= wait;
        if allowed && matches!(admission.phase, LeaderCommandPhase::Confirmation { .. }) {
            if let Some(sample) = self.loss_clock_after_preflight.lock().unwrap().take() {
                *self.renewal_instant.lock().unwrap() = Some(sample);
            }
        }
        allowed
    }

    fn validate_loss_target(
        &self,
        subject: LossSubject,
        _: &Command,
        _: &dyn canaveral_domain::Reader,
    ) -> bool {
        *self.loss_subject.lock().unwrap() == Some(subject)
    }

    fn apply_loss_command(
        &self,
        evidence: &LossApplyEvidence,
        command: &Command,
        rows: &mut dyn canaveral_domain::Transaction,
    ) -> StorageResult<Option<Outcome>> {
        use canaveral_domain::{Applied, Mutation, Record, RecordKey, Session};
        if !self.record_loss_evidence.load(Ordering::Acquire) {
            return Ok(None);
        }
        let Command::V2(body) = command;
        let Mutation::SignIn {
            account_id,
            session_id,
            verifier,
            expires_at,
            ..
        } = body.mutation
        else {
            return Err(StoreError::Corrupt);
        };
        let session = Session {
            account_id,
            id: session_id,
            created_at: body.at,
            expires_at,
        };
        let outcome = Outcome::from(Applied::Session(session.clone()));
        rows.put(
            RecordKey::Session(verifier),
            Record::Session {
                session,
                revoked: false,
            },
        )?;
        rows.put(
            RecordKey::SessionId(account_id, session_id),
            Record::Tombstone,
        )?;
        rows.put(
            loss_fixture_key(evidence.operation_id),
            Record::Receipt {
                at: body.at,
                fingerprint: loss_fixture_fingerprint(evidence, body.at)?,
                outcome: outcome.clone(),
            },
        )?;
        Ok(Some(outcome))
    }

    fn lookup_loss_outcome(
        &self,
        command: &Command,
        rows: &dyn canaveral_domain::Reader,
    ) -> StorageResult<Option<Outcome>> {
        use canaveral_domain::{Applied, ErrorCode, Mutation, Record, RecordKey};
        let Command::V2(body) = command;
        let Mutation::SignIn {
            account_id,
            session_id,
            verifier,
            expires_at,
            ..
        } = body.mutation
        else {
            return Ok(None);
        };
        if rows
            .get(&RecordKey::SessionId(account_id, session_id))?
            .is_none()
        {
            return Ok(None);
        }
        let outcome = match rows.get(&RecordKey::Session(verifier))? {
            Some(Record::Session { session, .. })
                if session.id == session_id
                    && session.account_id == account_id
                    && session.created_at == body.at
                    && session.expires_at == expires_at =>
            {
                Applied::Session(session)
            }
            _ => Applied::Rejected(ErrorCode::OperationConflict),
        };
        Ok(Some(outcome.into()))
    }

    fn renewal_clock(&self) -> Option<RenewalInstant> {
        let mut sample = self.renewal_instant.lock().unwrap();
        let now = (*sample)?;
        let step = self.renewal_clock_step.load(Ordering::Acquire);
        sample.as_mut().unwrap().elapsed_nanos = now.elapsed_nanos.saturating_add(step);
        Some(now)
    }

    fn validate_renewal_signing(&self, _: &Command, _: &dyn canaveral_domain::Reader) -> bool {
        !self.refuse_renewal_signing.load(Ordering::Acquire)
    }

    fn apply_leader_command(
        &self,
        _authority: LeaderCommandAuthority,
        position: LogPosition,
        command: &Command,
        outcome: &Outcome,
        state: &mut GateState<'_>,
    ) -> io::Result<()> {
        let Command::V2(body) = command;
        if matches!(
            body.mutation,
            canaveral_domain::Mutation::Initialise { .. }
                | canaveral_domain::Mutation::AdvanceClock { .. }
        ) {
            assert_eq!(outcome, &Outcome::V1(canaveral_domain::Applied::Empty));
        } else {
            assert!(matches!(
                outcome,
                Outcome::V1(canaveral_domain::Applied::Session(_))
            ));
        }
        state.put("leader-command-cutoff", &position.index.to_be_bytes())?;
        if state.get("leader-command-fault")?.is_some() {
            return Err(unavailable());
        }
        Ok(())
    }

    fn check(&self, request: GateRequest<'_>) -> GateDecision {
        if matches!(request, GateRequest::Campaign { .. })
            && self.postpone_campaign.load(Ordering::Acquire)
        {
            return GateDecision::Refuse;
        }
        if matches!(request, GateRequest::Vote { .. }) && self.refuse_votes.load(Ordering::Acquire)
        {
            return GateDecision::Refuse;
        }
        if let GateRequest::Append {
            entries,
            committed_index,
            ..
        } = request
        {
            let withheld = self.withhold_commit.load(Ordering::Acquire);
            if withheld != 0 && committed_index.is_some_and(|index| index >= withheld) {
                return GateDecision::Refuse;
            }
            if entries.is_empty() {
                self.empty_appends.fetch_add(1, Ordering::Relaxed);
            }
            if entries.iter().any(|entry| entry.command.is_some()) {
                self.saw_command.store(true, Ordering::Release);
            }
            if self.refuse_appends.load(Ordering::Acquire)
                || self
                    .defer_commit_after
                    .lock()
                    .unwrap()
                    .zip(committed_index)
                    .is_some_and(|(after, committed)| committed > after)
                || (self.refuse_membership_appends.load(Ordering::Acquire)
                    && entries.iter().any(|entry| entry.voter_sets.is_some()))
            {
                return GateDecision::Refuse;
            }
            if self.postpone_uniform.load(Ordering::Acquire)
                && entries
                    .iter()
                    .any(|entry| entry.voter_sets.is_some_and(|sets| sets.len() == 1))
            {
                return GateDecision::Refuse;
            }
            if self.postpone_joint.load(Ordering::Acquire)
                && entries
                    .iter()
                    .any(|entry| entry.voter_sets.is_some_and(|sets| sets.len() == 2))
            {
                return GateDecision::Refuse;
            }
        }
        GateDecision::Allow
    }

    fn authorize(
        &self,
        change: &DurableChange<'_>,
        state: &mut GateState<'_>,
    ) -> io::Result<GateDecision> {
        if let DurableChange::Append { entries, .. } = change {
            if entries.iter().any(|entry| entry.voter_sets.is_some())
                && state.get("hold-membership")?.is_some()
            {
                return Ok(GateDecision::Refuse);
            }
            if entries
                .iter()
                .any(|entry| entry.voter_sets.is_some_and(|sets| sets.len() == 1))
                && state.get("hold-uniform")?.is_some()
            {
                return Ok(GateDecision::Refuse);
            }
            if entries.iter().any(|entry| entry.command.is_some()) {
                if self
                    .disagree
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |n| n.checked_sub(1))
                    == Ok(1)
                {
                    return Ok(GateDecision::Refuse);
                }
                if let Some(held) = state.get("hold-edit")? {
                    if entries.iter().any(|entry| matches!(entry.command,
                        Some(Command::V2(command)) if matches!(&command.mutation,
                            canaveral_domain::Mutation::EditInstallation { name } if name.as_bytes() == held
                        )))
                    {
                        return Ok(GateDecision::Refuse);
                    }
                }
            }
        }
        let held = state.get("hold-kind")?;
        let refused = matches!(
            (held.as_deref(), change),
            (Some(b"vote"), DurableChange::Vote { .. })
                | (Some(b"snapshot"), DurableChange::Snapshot { .. })
        );
        let suffix = if let Some(bytes) = state.get("hold-suffix")? {
            Some(u64::from_be_bytes(bytes.try_into().map_err(|_| invalid())?))
        } else {
            None
        };
        let through = match change {
            DurableChange::Append { entries, .. } => entries.last().and_then(|entry| entry.index),
            DurableChange::AppendAcknowledgement { through, .. } => through.map(|p| p.index),
            _ => None,
        };
        if refused
            || suffix
                .zip(through)
                .is_some_and(|(hold, through)| through >= hold)
        {
            self.deferred_suffix.notify_one();
            return Ok(GateDecision::Refuse);
        }
        if self.observe.lock().unwrap().is_some() {
            let key = format!("observation-{}", change_kind(change));
            let count = state
                .get(&key)?
                .map_or(0, |bytes| u64::from_be_bytes(bytes.try_into().unwrap()));
            state.put(&key, &(count + 1).to_be_bytes())?;
        }
        Ok(GateDecision::Allow)
    }

    fn persisted(&self, change: &DurableChange<'_>) {
        if matches!(change, DurableChange::AppendAcknowledgement { .. }) {
            self.prefix_ack.send_modify(|count| *count += 1);
        }
        if let Some(path) = self.observe.lock().unwrap().as_ref() {
            let kind = change_kind(change);
            let mut observed = self.observations.lock().unwrap();
            observed[kind] += 1;
            let connection = rusqlite::Connection::open_with_flags(
                path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            assert_eq!(
                GateState::new(&connection)
                    .get(&format!("observation-{kind}"))
                    .unwrap(),
                Some(observed[kind].to_be_bytes().to_vec()),
                "observation {kind} must follow exactly one commit"
            );
        }
    }
}

fn change_kind(change: &DurableChange<'_>) -> usize {
    match change {
        DurableChange::Vote { .. } => 0,
        DurableChange::Append { .. } => 1,
        DurableChange::AppendAcknowledgement { .. } => 2,
        DurableChange::Truncate { .. } => 3,
        DurableChange::Purge { .. } => 4,
        DurableChange::Snapshot { .. } => 5,
    }
}

impl Group {
    async fn start(seed: u64, count: usize) -> Self {
        Self::start_with_gate(seed, count, GateMode::Test).await
    }

    async fn start_with_gate(seed: u64, count: usize, gate_mode: GateMode) -> Self {
        Self::start_members(seed, count, count, gate_mode).await
    }

    async fn start_group(seed: u64, count: usize, gate_mode: GateMode, managed: bool) -> Self {
        Self::start_config(seed, count, count, gate_mode, managed).await
    }

    /// Nodes `voters..count` stay learners.
    async fn start_members(seed: u64, count: usize, voters: usize, gate_mode: GateMode) -> Self {
        Self::start_config(seed, count, voters, gate_mode, false).await
    }

    async fn start_config(
        seed: u64,
        count: usize,
        voters: usize,
        gate_mode: GateMode,
        managed: bool,
    ) -> Self {
        let directory = tempfile::tempdir().unwrap();
        Self::start_config_in(seed, count, voters, gate_mode, managed, directory).await
    }

    fn empty(
        seed: u64,
        count: usize,
        gate_mode: GateMode,
        managed: bool,
        directory: tempfile::TempDir,
    ) -> Self {
        let clock = Arc::new(TokioClock);
        let network = MemoryNetwork::new(seed, clock);
        let install = Uuid::from_u128(50_000 + u128::from(seed));
        let identities = (0..count)
            .map(|id| PeerIdentity {
                installation_id: install,
                node_id: Uuid::from_u128(100 + id as u128),
                epoch: 1,
                incarnation: 1,
            })
            .collect::<Vec<_>>();
        Self {
            seed,
            network,
            directory,
            identities,
            nodes: (0..count).map(|_| None).collect(),
            gates: (0..count).map(|_| Arc::new(TestGate::default())).collect(),
            gate_mode,
            vouch_disabled: (0..count).map(|_| Arc::default()).collect(),
            managed,
            policy: Arc::new(TestMembershipPolicy::default()),
        }
    }

    async fn start_group_in(
        seed: u64,
        count: usize,
        gate_mode: GateMode,
        managed: bool,
        directory: tempfile::TempDir,
    ) -> Self {
        Self::start_config_in(seed, count, count, gate_mode, managed, directory).await
    }

    async fn start_config_in(
        seed: u64,
        count: usize,
        voters: usize,
        gate_mode: GateMode,
        managed: bool,
        directory: tempfile::TempDir,
    ) -> Self {
        let mut group = Self::empty(seed, count, gate_mode, managed, directory);
        let install = group.identities[0].installation_id;
        let leader = group.id(0);
        let options = group.options(0);
        let bootstrap_options = StartupOptions {
            identity: OpenOptions::default(),
            compaction: CompactionOptions {
                entries: None,
                bytes: None,
                retained_entries: 0,
            },
        };
        let first = SqliteStore::create_replicated(group.path(0), bootstrap_options, options)
            .await
            .unwrap_or_else(|error| panic!("seed {seed}: bootstrap {error}"));
        bootstrap(&first).await;
        group.nodes[0] = Some(first);

        for index in 1..count {
            let identity = group.identities[index];
            let marker = StoreMarker {
                installation_id: install,
                node_id: identity.node_id,
                epoch: 1,
            };
            let learner = SqliteStore::create_replicated_learner(
                group.path(index),
                marker,
                group.options(index),
            )
            .await
            .unwrap_or_else(|error| panic!("seed {seed}: start learner {index}: {error}"));
            // An empty learner holds no membership to report.
            assert_eq!(
                learner.view().await,
                Err(MembershipError::Unavailable),
                "seed {seed}"
            );
            let rev = group
                .node(0)
                .view()
                .await
                .unwrap()
                .effective
                .revision
                .unwrap();
            let enrolled = if managed {
                let intent = MembershipIntent {
                    operation_id: Uuid::from_u128(index as u128),
                    expected_revision: rev,
                    change: MembershipChange::AddLearner {
                        peer: group.peer(index),
                        ca: control_ca(index),
                        leaf_spki: Some(test_leaf_pin(index)),
                        endpoints: vec![format!("127.0.0.1:87{index}").parse().unwrap()],
                    },
                };
                group
                    .node(0)
                    .prepare_membership(intent.clone())
                    .await
                    .unwrap();
                group
                    .node(0)
                    .apply_membership(intent.operation_id, rev)
                    .await
                    .unwrap()
                    .position
                    .index
            } else {
                group
                    .node(0)
                    .add_learner(group.peer(index), rev)
                    .await
                    .unwrap_or_else(|error| panic!("seed {seed}: add learner {index}: {error:?}"))
                    .index
            };
            group.nodes[index] = Some(learner);
            group.applied(index, enrolled).await;
        }
        let rev = group
            .node(0)
            .view()
            .await
            .unwrap()
            .effective
            .revision
            .unwrap();
        for index in 1..count {
            group.applied(index, rev.index).await;
        }
        if count == 1 {
            return group;
        }
        let target = group
            .identities
            .iter()
            .take(voters)
            .map(|identity| identity.node_id)
            .collect::<BTreeSet<_>>();
        let final_index = if managed && count > 1 {
            let intent = MembershipIntent {
                operation_id: Uuid::from_u128(100),
                expected_revision: rev,
                change: MembershipChange::Transition {
                    voters: target.clone(),
                    departing: Default::default(),
                },
            };
            group
                .node(0)
                .prepare_membership(intent.clone())
                .await
                .unwrap();
            apply_test_membership(group.node(0), intent.operation_id, rev)
                .await
                .unwrap()
                .position
                .index
        } else {
            group
                .node(0)
                .transition(vec![target.clone()], rev)
                .await
                .unwrap_or_else(|error| panic!("seed {seed}: promote learners: {error:?}"))
                .index
        };
        for index in 0..count {
            group.applied(index, final_index).await;
        }
        let mut reader = crate::raft::Backend(group.node(0).database.clone());
        let logs = reader.try_get_log_entries(..).await.unwrap();
        let configs = logs
            .iter()
            .filter_map(|entry| match &entry.payload {
                crate::raft::Payload::Membership(membership)
                | crate::raft::Payload::Control(membership, _) => {
                    Some(membership.get_joint_config())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            configs[configs.len() - 2].as_slice(),
            [BTreeSet::from([leader]), target.clone()],
            "seed {seed}"
        );
        assert_eq!(configs.last().unwrap().as_slice(), [target], "seed {seed}");
        assert_eq!(
            group
                .node(0)
                .transition(vec![BTreeSet::from([leader])], rev)
                .await,
            Err(MembershipError::StaleRevision),
            "seed {seed}"
        );
        group
    }

    fn id(&self, index: usize) -> Uuid {
        self.identities[index].node_id
    }

    fn peer(&self, index: usize) -> Peer {
        Peer {
            identity: self.identities[index],
            addresses: Vec::new(),
        }
    }

    fn marker(&self, index: usize) -> StoreMarker {
        let identity = self.identities[index];
        StoreMarker {
            installation_id: identity.installation_id,
            node_id: identity.node_id,
            epoch: identity.epoch,
        }
    }

    fn options(&self, index: usize) -> ReplicationOptions {
        let transport = self.network.attach(self.identities[index]).unwrap();
        self.options_for_transport(index, transport)
    }

    fn options_for_transport(
        &self,
        index: usize,
        transport: Arc<dyn Transport>,
    ) -> ReplicationOptions {
        let mut options = ReplicationOptions::new(transport);
        options.timing_seed = self.seed;
        options.vouch_disabled = self.vouch_disabled[index].clone();
        options.membership_policy = self.policy.clone();
        if self.managed && index == 0 {
            options.bootstrap_ca = Some(control_ca(0));
            options.bootstrap_leaf_spki = Some(test_leaf_pin(0));
        }
        match self.gate_mode {
            GateMode::Test => options.gate = self.gates[index].clone(),
            GateMode::Default => {}
            GateMode::ObserveAllow => options.gate = Arc::new(ObserveAllow),
        }
        if index != 0 {
            options.seed_peers = vec![self.peer(0)];
        }
        options
    }

    fn path(&self, index: usize) -> std::path::PathBuf {
        let dir = self.directory.path().join(index.to_string());
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("state.db")
    }

    fn node(&self, index: usize) -> &SqliteStore {
        self.nodes[index].as_ref().unwrap()
    }

    async fn stop(&mut self, index: usize) {
        self.nodes[index]
            .take()
            .unwrap()
            .shutdown()
            .await
            .unwrap_or_else(|error| panic!("seed {}: stop {index}: {error:?}", self.seed));
    }

    async fn restart(&mut self, index: usize) {
        self.restart_with_effect(index, None).await;
    }

    async fn restart_with_effect(
        &mut self,
        index: usize,
        effect: Option<Arc<dyn MembershipDomainEffect>>,
    ) {
        let transport = {
            let seed = self.seed;
            // A task of the stopped store can hold its transport in a timed
            // wait for some milliseconds after shutdown returns. Poll with a
            // sleep, not a yield: a yield loop keeps the runtime busy, so
            // paused time never advances, that task never wakes and neither
            // does this timeout.
            tokio::time::timeout(TEST_TIMEOUT, async {
                loop {
                    if let Ok(transport) = self.network.attach(self.identities[index]) {
                        break transport;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("seed {seed}: transport of {index} did not close"))
        };
        let mut options = self.options_for_transport(index, transport);
        options.membership_domain_effect = effect;
        self.nodes[index] = Some(
            SqliteStore::open_replicated(self.path(index), self.marker(index), options)
                .await
                .unwrap_or_else(|error| panic!("seed {}: restart {index}: {error}", self.seed)),
        );
    }

    async fn applied(&self, index: usize, position: u64) {
        self.node(index)
            .raft
            .wait(Some(TEST_TIMEOUT))
            .applied_index_at_least(Some(position), "replication test")
            .await
            .unwrap_or_else(|error| {
                panic!(
                    "seed {}: applied {index} through {position}: {error}",
                    self.seed
                )
            });
    }

    async fn leader(&self, except: usize) -> usize {
        use std::{future::Future, pin::Pin};
        let waiters: Vec<Pin<Box<dyn Future<Output = usize> + '_>>> = self
            .nodes
            .iter()
            .enumerate()
            .filter_map(|(index, store)| {
                let store = store.as_ref().filter(|_| index != except)?;
                let seed = self.seed;
                let future = async move {
                    store
                        .raft
                        .wait(Some(TEST_TIMEOUT))
                        .metrics(
                            |metrics| {
                                metrics.state == ServerState::Leader
                                    && metrics.last_applied.is_some_and(|applied| {
                                        applied.committed_leader_id().term() == metrics.current_term
                                    })
                            },
                            "replication election and committed first entry",
                        )
                        .await
                        .unwrap_or_else(|error| {
                            panic!("seed {seed}: election at {index}: {error}")
                        });
                    index
                };
                Some(Box::pin(future) as Pin<Box<dyn Future<Output = usize>>>)
            })
            .collect();
        futures_util::future::select_all(waiters).await.0
    }

    async fn converge(&self, leader: usize) {
        let position = self
            .node(leader)
            .health()
            .await
            .unwrap()
            .last_applied
            .unwrap();
        let mut canonical = None;
        for index in 0..self.nodes.len() {
            if self.nodes[index].is_none() {
                continue;
            }
            self.applied(index, position).await;
            let mut image = snapshot::build(&self.node(index).database)
                .await
                .unwrap_or_else(|error| panic!("seed {}: build {index}: {error}", self.seed));
            use std::io::Read;
            let mut bytes = Vec::new();
            image.snapshot.read_to_end(&mut bytes).unwrap();
            if let Some(first) = &canonical {
                assert!(
                    first == &bytes,
                    "seed {}: canonical snapshots differ at node {index}",
                    self.seed
                );
            } else {
                canonical = Some(bytes);
            }
        }
    }

    fn ids(&self, indexes: &[usize]) -> BTreeSet<Uuid> {
        indexes.iter().map(|&index| self.id(index)).collect()
    }

    async fn revision(&self, index: usize) -> membership::Revision {
        self.node(index)
            .view()
            .await
            .ok()
            .and_then(|view| view.committed.revision)
            .unwrap_or_else(|| panic!("seed {}: no revision at {index}", self.seed))
    }

    /// Polls the public membership view of `index` until `done` holds.
    async fn await_view(
        &self,
        index: usize,
        done: impl Fn(&MembershipView) -> bool,
    ) -> MembershipView {
        let seed = self.seed;
        tokio::time::timeout(TEST_TIMEOUT, async {
            loop {
                if let Ok(view) = self.node(index).view().await {
                    if done(&view) {
                        return view;
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("seed {seed}: membership view at {index}"))
    }

    /// Waits until `index` has committed exactly `target` with nothing pending.
    async fn await_configuration(&self, index: usize, target: &BTreeSet<Uuid>) {
        self.await_view(index, |view| {
            view.committed.voter_sets == [target.clone()]
                && view.effective.voter_sets == [target.clone()]
                && view.pending.is_none()
        })
        .await;
    }

    /// Finishes the transition to `target` from the joint revision through
    /// the public `transition` call, trying each live node until the Raft
    /// leader takes it. The leader may finish it on its own first; the view
    /// then shows the target. Returns whether a caller finished it.
    async fn resume(&self, target: &BTreeSet<Uuid>, joint: membership::Revision) -> bool {
        let seed = self.seed;
        tokio::time::timeout(TEST_TIMEOUT, async {
            loop {
                for store in self.nodes.iter().flatten() {
                    match store.transition(vec![target.clone()], joint).await {
                        Ok(_) => return true,
                        Err(MembershipError::StaleRevision) => {
                            if store.view().await.is_ok_and(|view| {
                                view.committed.voter_sets == [target.clone()]
                                    && view.pending.is_none()
                            }) {
                                return false;
                            }
                        }
                        Err(_) => {}
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("seed {seed}: resume transition"))
    }

    /// Waits until a client write succeeds through one of `members`.
    async fn serves_clients(&self, members: &[usize]) {
        let seed = self.seed;
        tokio::time::timeout(TEST_TIMEOUT, async {
            loop {
                for &index in members {
                    if matches!(
                        self.node(index).propose(edit(1)).await,
                        Ok(Outcome::V1(canaveral_domain::Applied::Resource(_)))
                    ) {
                        return;
                    }
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("seed {seed}: client service did not resume"))
    }

    async fn close(mut self) {
        for index in 0..self.nodes.len() {
            if self.nodes[index].is_some() {
                self.stop(index).await;
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn elect_forward_and_restart_three() {
    let mut group = Group::start(1, 3).await;
    let first = group
        .node(1)
        .propose(edit(1))
        .await
        .expect("seed 1: forwarded write");
    assert_eq!(
        read_installation(group.node(2)).await,
        read_installation(group.node(0)).await,
        "seed 1: forwarded read"
    );
    group.stop(0).await;
    let leader = group.leader(0).await;
    let replay = group
        .node(leader)
        .propose(edit(1))
        .await
        .expect("seed 1: replay after election");
    assert_eq!(first, replay, "seed 1");
    group
        .node(leader)
        .propose(edit(2))
        .await
        .expect("seed 1: write after election");
    group.restart(0).await;
    group.converge(leader).await;
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn five_nodes_recover_from_one_way_cut_and_lost_reply() {
    seeded_schedules(11..27).await;
}

#[tokio::test(start_paused = true)]
#[ignore = "extended seeded partition soak"]
async fn seeded_replication_soak() {
    let start = std::env::var("CANAVERAL_TEST_SEED").map_or(100, |seed| {
        seed.parse::<u64>().expect("a u64 replication seed")
    });
    let end = start.checked_add(64).expect("room for 64 seeds");
    seeded_schedules(start..end).await;
    for seed in start..end {
        seeded_managed_membership_round(seed).await;
        leader_command_term_round(seed).await;
    }
}

async fn seeded_schedules(seeds: std::ops::Range<u64>) {
    let mut totals = [0; 5];
    for seed in seeds {
        let (seen, crashes) = one_way_schedule(seed).await;
        println!("seed {seed}: {seen:?}, restarts={crashes}");
        for (total, count) in totals.iter_mut().zip([
            seen.drop,
            seen.delay,
            seen.duplicate,
            seen.reorder,
            seen.partition,
        ]) {
            *total += count;
        }
    }
    assert!(
        totals.iter().all(|count| *count > 0),
        "unexercised fault category: {totals:?}"
    );
}

async fn one_way_schedule(seed: u64) -> (memory::FaultCounts, usize) {
    use canaveral_domain::{Actor, Query, QueryKind, Subject};
    println!("seed {seed}: start");
    let mut group = Group::start(seed, 5).await;
    group
        .network
        .fault_next(group.id(0), group.id(1), FaultAction::DropProposalReply)
        .unwrap();
    assert_eq!(
        group.node(1).propose(edit(1)).await,
        Err(StoreError::Unavailable),
        "seed {seed}: reply should have been lost"
    );
    assert_eq!(
        group.network.pending_faults(group.id(0), group.id(1)),
        0,
        "seed {seed}"
    );
    let lost = group
        .node(0)
        .propose(edit(1))
        .await
        .unwrap_or_else(|error| panic!("seed {seed}: replay {error:?}"));
    for node in 1..5 {
        group.network.cut(group.id(0), group.id(node), true);
    }
    let read = group.node(0).read(Query {
        actor: Actor::Internal,
        at: 10,
        kind: QueryKind::Get(Subject::Installation),
    });
    let propose = group.node(0).propose(edit(2));
    let (read, propose) = tokio::join!(read, propose);
    assert_eq!(
        read,
        Err(StoreError::Unavailable),
        "seed {seed}: stale leader read"
    );
    assert_eq!(
        propose,
        Err(StoreError::Unavailable),
        "seed {seed}: stale leader write"
    );
    let new_leader = group.leader(0).await;
    assert_eq!(
        group.node(new_leader).propose(edit(1)).await.unwrap(),
        lost,
        "seed {seed}: receipt changed"
    );

    // Briefly flap a second directional link, then restart its receiver.
    let lagging = (1..5).find(|node| *node != new_leader).unwrap();
    group
        .network
        .cut(group.id(new_leader), group.id(lagging), true);
    let second = group
        .node(new_leader)
        .propose(edit(2))
        .await
        .unwrap_or_else(|error| panic!("seed {seed}: write while follower cut: {error:?}"));
    group
        .network
        .cut(group.id(new_leader), group.id(lagging), false);
    group
        .network
        .fault_next(
            group.id(lagging),
            group.id(new_leader),
            FaultAction::DropAppendReply,
        )
        .unwrap();
    let applied = group
        .node(new_leader)
        .health()
        .await
        .unwrap()
        .last_applied
        .unwrap();
    group.applied(lagging, applied).await;
    for node in 1..5 {
        group.network.cut(group.id(0), group.id(node), false);
    }
    let mut receipts = vec![lost, second];
    let crash_round = 3 + mix(seed) % 3;
    let crashing = (new_leader + 1 + (mix(seed ^ 1) % 4) as usize) % 5;
    let mut crashes = 0;
    for sequence in 3..=5 {
        let target = ((seed as usize).wrapping_add(sequence as usize)) % 5;
        let other = (target + 1) % 5;
        group.network.set_seeded_faults(true);
        group.network.cut(group.id(target), group.id(other), true);
        let attempted = if sequence == crash_round {
            // Stop the process model without draining writes or removing its
            // membership, while traffic and directional faults are active.
            println!("seed {seed}: restart node {crashing} in round {sequence}");
            let crashed = group.nodes[crashing].take().unwrap();
            crashed
                .database
                .run(|handle| {
                    let disabled = handle
                        .connection
                        .set_db_config(
                            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
                            true,
                        )
                        .map_err(crate::database::sql_error)?;
                    assert!(
                        disabled,
                        "the crash model must leave WAL recovery to reopen"
                    );
                    Ok(())
                })
                .await
                .unwrap();
            let (attempted, stopped) = tokio::join!(
                group.node(new_leader).propose(edit(sequence)),
                crashed.shutdown(),
            );
            stopped.unwrap();
            group.restart(crashing).await;
            crashes += 1;
            attempted
        } else {
            group.node(new_leader).propose(edit(sequence)).await
        };
        group.network.cut(group.id(target), group.id(other), false);
        group.network.set_seeded_faults(false);
        let receipt = tokio::time::timeout(TEST_TIMEOUT, async {
            loop {
                for index in 0..5 {
                    if let Ok(receipt) = group.node(index).propose(edit(sequence)).await {
                        return receipt;
                    }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("seed {seed}: write {sequence} never recovered"));
        if let Ok(acknowledged) = attempted {
            assert_eq!(
                acknowledged, receipt,
                "seed {seed}: acknowledged receipt {sequence} changed"
            );
        }
        let Outcome::V1(canaveral_domain::Applied::Resource(
            canaveral_domain::Resource::Installation(installation),
        )) = receipt.clone()
        else {
            panic!("seed {seed}: write {sequence} was not applied");
        };
        assert_eq!(installation.version, sequence + 1, "seed {seed}");
        receipts.push(receipt);
    }
    let final_leader = group.leader(usize::MAX).await;
    for (offset, receipt) in receipts.into_iter().enumerate() {
        let sequence = offset as u64 + 1;
        assert_eq!(
            group
                .node(final_leader)
                .propose(edit(sequence))
                .await
                .unwrap(),
            receipt,
            "seed {seed}: lost receipt {sequence}"
        );
    }
    group.converge(final_leader).await;
    let seen = group.network.observed();
    group.close().await;
    (seen, crashes)
}

#[tokio::test(start_paused = true)]
async fn lagging_member_restarts_cut_snapshot_stream() {
    let seed = 41;
    let group = Group::start(seed, 3).await;
    let leader = group.node(0);
    group.network.cut(group.id(0), group.id(2), true);
    for seq in 1..=12 {
        leader
            .propose(edit(seq))
            .await
            .unwrap_or_else(|error| panic!("seed {seed}: proposal {seq}: {error:?}"));
    }
    // At least two chunks must reach the stream so the cut happens after
    // the receiver has staged bytes in its private file.
    write_inventory(leader, group.id(0), 3, 32 * 1024, 20, seed).await;
    let end = leader.health().await.unwrap().last_applied.unwrap();
    leader.raft.trigger().snapshot().await.unwrap();
    leader
        .raft
        .wait(Some(TEST_TIMEOUT))
        .metrics(
            |metrics| metrics.purged.is_some_and(|id| id.index >= end),
            "purged through intended snapshot",
        )
        .await
        .unwrap_or_else(|error| panic!("seed {seed}: snapshot compaction {error}"));
    group
        .network
        .fault_next(group.id(0), group.id(2), FaultAction::CutSnapshot)
        .unwrap();
    group.network.cut(group.id(0), group.id(2), false);
    group.applied(2, end).await;
    assert_eq!(
        group.network.pending_faults(group.id(0), group.id(2)),
        0,
        "seed {seed}: snapshot fault was not reached"
    );
    assert_eq!(
        group.node(2).health().await.unwrap().snapshot_last_index,
        Some(end),
        "seed {seed}: learner did not install the snapshot"
    );
    group.converge(0).await;
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn resume_joint_configuration_after_leader_restart() {
    let seed = 81;
    let mut group = Group::start(seed, 3).await;
    let voters = BTreeSet::from([group.id(0), group.id(1)]);
    let rev = group
        .node(0)
        .view()
        .await
        .unwrap()
        .effective
        .revision
        .unwrap();
    group.gates[0]
        .postpone_uniform
        .store(true, Ordering::Release);
    let Err(MembershipError::Interrupted(revision)) =
        group.node(0).transition(vec![voters.clone()], rev).await
    else {
        panic!("seed {seed}: uniform entry should defer");
    };
    let joint = group.node(0).view().await.unwrap().committed;
    assert_eq!(joint.voter_sets.len(), 2, "seed {seed}");
    assert_eq!(joint.revision, Some(revision), "seed {seed}");
    group.applied(1, revision.index).await;
    group.applied(2, revision.index).await;
    group.gates[2]
        .postpone_campaign
        .store(true, Ordering::Release);
    group.stop(0).await;
    group.gates[0]
        .postpone_uniform
        .store(false, Ordering::Release);
    group.restart(0).await;
    let leader = group.leader(2).await;
    let completed = group
        .node(leader)
        .transition(vec![voters.clone()], revision)
        .await
        .unwrap_or_else(|error| panic!("seed {seed}: resume membership: {error:?}"));
    let cfg = group.node(leader).view().await.unwrap();
    assert_eq!(cfg.committed.voter_sets, vec![voters], "seed {seed}");
    assert!(
        !cfg.effective.learners.contains_key(&group.id(2)),
        "seed {seed}"
    );
    let mut reader = crate::raft::Backend(group.node(leader).database.clone());
    let resumed = reader
        .try_get_log_entries(revision.index + 1..=completed.index)
        .await
        .unwrap();
    assert_eq!(
        resumed
            .iter()
            .filter(|entry| matches!(entry.payload, crate::raft::Payload::Membership(_)))
            .count(),
        1,
        "seed {seed}: resumed transition must only append the final configuration"
    );
    // A leader may finish its committed removal before the removed node applies it.
    group.stop(2).await;
    group.converge(leader).await;
    group.close().await;
}

/// Interrupts `transition` after its joint configuration commits: the gate
/// of node 0, the leader, defers the final configuration. Public API only.
async fn interrupt(group: &Group, target: &BTreeSet<Uuid>) -> membership::Revision {
    let seed = group.seed;
    let revision = group.revision(0).await;
    group.gates[0]
        .postpone_uniform
        .store(true, Ordering::Release);
    let Err(MembershipError::Interrupted(joint)) = group
        .node(0)
        .transition(vec![target.clone()], revision)
        .await
    else {
        panic!("seed {seed}: the final configuration should defer");
    };
    // Only the leader, node 0, knows which joining voters store the joint
    // entry: all of them, since it appended the final configuration.
    let pending = |index: usize| {
        Some(PendingTransition {
            revision: joint,
            target: target.clone(),
            joint_committed: true,
            lagging: (index == 0).then(BTreeSet::new),
        })
    };
    // Every member reports the pending change, voter or learner, whatever
    // its authority.
    for index in 0..group.nodes.len() {
        if group.nodes[index].is_some() {
            group
                .await_view(index, |view| view.pending == pending(index))
                .await;
        }
    }
    assert_eq!(
        group.node(0).health().await.unwrap().pending_transition,
        pending(0),
        "seed {seed}"
    );
    joint
}

#[tokio::test(start_paused = true)]
async fn interrupted_transition_resumes_on_the_old_leader() {
    let seed = 211;
    let group = Group::start_members(seed, 4, 3, GateMode::Test).await;
    // Node 3 replaces node 2. The leader is in both sets, so it keeps
    // serving clients while the change is joint.
    let target = group.ids(&[0, 1, 3]);
    let joint = interrupt(&group, &target).await;
    group.serves_clients(&[0]).await;
    group.gates[0]
        .postpone_uniform
        .store(false, Ordering::Release);
    let finished = group
        .node(0)
        .transition(vec![target.clone()], joint)
        .await
        .unwrap_or_else(|error| panic!("seed {seed}: resume {error:?}"));
    for index in [0, 1, 3] {
        group.await_configuration(index, &target).await;
    }
    assert_eq!(
        group.node(0).view().await.unwrap().committed.revision,
        Some(finished)
    );
    assert_eq!(
        group.node(0).health().await.unwrap().pending_transition,
        None
    );
    group.serves_clients(&[0, 1, 3]).await;
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn interrupted_transition_resumes_after_a_leader_change() {
    let seed = 212;
    let mut group = Group::start_members(seed, 4, 3, GateMode::Test).await;
    // Node 3 joins; nodes 1 to 3 hold a majority of both sets without node 0.
    let target = group.ids(&[0, 1, 2, 3]);
    let joint = interrupt(&group, &target).await;
    group.stop(0).await;
    // The new leader has not seen node 0, a target voter, store the joint
    // entry, so the final configuration waits for it.
    let leader = group.leader(0).await;
    stays_pending(&group, leader, joint, &group.ids(&[0])).await;
    // Node 0 returns and the change finishes; or an operator would re-target
    // it to nodes 1 to 3.
    group.restart(0).await;
    group.gates[0]
        .postpone_uniform
        .store(false, Ordering::Release);
    group.resume(&target, joint).await;
    for index in 0..4 {
        group.await_configuration(index, &target).await;
    }
    group.serves_clients(&[1, 2, 3]).await;
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn interrupted_leader_removal_resumes_and_service_returns() {
    use canaveral_domain::{Applied, ErrorCode, StoreError};
    let seed = 213;
    let group = Group::start(seed, 3).await;
    let target = group.ids(&[1, 2]);
    let joint = interrupt(&group, &target).await;
    // The leader is in only the old set, so no node serves clients.
    assert_eq!(
        group.node(0).propose(edit(1)).await,
        Ok(Applied::Rejected(ErrorCode::VoterRequired).into()),
        "seed {seed}"
    );
    for index in [1, 2] {
        assert_eq!(
            group.node(index).propose(edit(1)).await,
            Err(StoreError::Unavailable),
            "seed {seed}: node {index}"
        );
    }
    group.gates[0]
        .postpone_uniform
        .store(false, Ordering::Release);
    group
        .node(0)
        .transition(vec![target.clone()], joint)
        .await
        .unwrap_or_else(|error| panic!("seed {seed}: resume {error:?}"));
    for index in [1, 2] {
        group.await_configuration(index, &target).await;
    }
    group.serves_clients(&[1, 2]).await;
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn leader_finishes_an_interrupted_transition_by_itself() {
    let seed = 214;
    let group = Group::start(seed, 3).await;
    let target = group.ids(&[1, 2]);
    interrupt(&group, &target).await;
    let released = tokio::time::Instant::now();
    group.gates[0]
        .postpone_uniform
        .store(false, Ordering::Release);
    // Nobody calls `transition` again.
    for index in [1, 2] {
        group.await_configuration(index, &target).await;
    }
    group.serves_clients(&[1, 2]).await;
    assert!(
        released.elapsed()
            <= membership::RESUME_BACKOFF_MAX + membership::RESUME_POLL + RPC_TIMEOUT,
        "seed {seed}: took {:?}",
        released.elapsed()
    );
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn disjoint_transition_resumes_after_an_interruption_at_each_step() {
    use canaveral_domain::{Applied, ErrorCode};
    let seed = 215;
    let group = Group::start_members(seed, 6, 3, GateMode::Test).await;
    let old = group.ids(&[0, 1, 2]);
    let target = group.ids(&[3, 4, 5]);
    let revision = group.revision(0).await;

    // Before the joint configuration is in the log: nothing is pending and
    // the same call can be repeated.
    group.gates[0].postpone_joint.store(true, Ordering::Release);
    assert_eq!(
        group
            .node(0)
            .transition(vec![target.clone()], revision)
            .await,
        Err(MembershipError::Unavailable),
        "seed {seed}"
    );
    let view = group.node(0).view().await.unwrap();
    assert_eq!(view.pending, None, "seed {seed}");
    assert_eq!(view.committed.revision, Some(revision), "seed {seed}");
    assert_eq!(view.committed.voter_sets, vec![old], "seed {seed}");
    group.gates[0]
        .postpone_joint
        .store(false, Ordering::Release);

    // After the joint configuration commits: no node has voter authority,
    // so none serves clients, and every node still reports the change.
    let joint = interrupt(&group, &target).await;
    for index in 0..6 {
        assert_eq!(
            group.node(index).propose(edit(1)).await,
            Ok(Applied::Rejected(ErrorCode::VoterRequired).into()),
            "seed {seed}: node {index}"
        );
    }

    // After the final configuration is appended and before it commits: the
    // new voters defer it, the call is interrupted again, and resuming
    // reports that the final configuration is in progress.
    for index in 3..6 {
        group.gates[index]
            .postpone_uniform
            .store(true, Ordering::Release);
    }
    group.gates[0]
        .postpone_uniform
        .store(false, Ordering::Release);
    assert_eq!(
        group.node(0).transition(vec![target.clone()], joint).await,
        Err(MembershipError::Interrupted(joint)),
        "seed {seed}"
    );
    let view = group.node(0).view().await.unwrap();
    assert_eq!(
        view.effective.voter_sets,
        vec![target.clone()],
        "seed {seed}"
    );
    assert_eq!(view.committed.revision, Some(joint), "seed {seed}");
    assert_eq!(
        view.pending,
        Some(PendingTransition {
            revision: joint,
            target: target.clone(),
            joint_committed: true,
            lagging: Some(BTreeSet::new()),
        }),
        "seed {seed}"
    );
    assert_eq!(
        group.node(0).transition(vec![target.clone()], joint).await,
        Err(MembershipError::InProgress),
        "seed {seed}"
    );
    // The old leader is outside its own uncommitted final configuration but
    // still a voter of the committed joint one, so it keeps leading and
    // commits the entry once the new voters accept it. Had another leader
    // been elected first, it could have discarded that entry, and the change
    // would be pending at the joint revision again.
    let leading = || {
        let metrics = group.node(0).raft.metrics().borrow_watched().clone();
        (metrics.state == ServerState::Leader).then_some(metrics.current_term)
    };
    let term = leading();
    assert!(term.is_some(), "seed {seed}");
    tokio::time::sleep(ELECTION_MIN * 4).await;
    assert_eq!(
        leading(),
        term,
        "seed {seed}: heartbeats keep the old leader"
    );
    for index in 3..6 {
        group.gates[index]
            .postpone_uniform
            .store(false, Ordering::Release);
    }
    group.resume(&target, joint).await;
    for index in 3..6 {
        group.await_configuration(index, &target).await;
    }
    assert_eq!(
        group.node(3).transition(vec![target.clone()], joint).await,
        Err(MembershipError::StaleRevision),
        "seed {seed}: the change is finished"
    );
    group.serves_clients(&[3, 4, 5]).await;
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn disjoint_transition_resumes_after_a_leader_change() {
    let seed = 216;
    let mut group = Group::start_members(seed, 6, 3, GateMode::Test).await;
    let target = group.ids(&[3, 4, 5]);
    let joint = interrupt(&group, &target).await;
    group.stop(0).await;
    group.resume(&target, joint).await;
    for index in 3..6 {
        group.await_configuration(index, &target).await;
    }
    group.serves_clients(&[3, 4, 5]).await;
    group.close().await;
}

/// Commits the joint configuration of a change to `target` on node 0, the
/// leader, while every follower refuses the appends that would tell it so,
/// then stops node 0. Every follower stores the joint configuration as its
/// effective one and keeps the previous one as its committed one, where the
/// joining voters are still learners.
async fn commit_joint_and_stop_the_leader(
    group: &mut Group,
    target: &BTreeSet<Uuid>,
) -> membership::Revision {
    let seed = group.seed;
    let revision = group.revision(0).await;
    let next = group
        .node(0)
        .raft
        .with_raft_state(|state| state.log_ids.last().map(|id| id.index))
        .await
        .unwrap()
        .unwrap()
        + 1;
    let followers = 1..group.nodes.len();
    for index in followers.clone() {
        group.gates[index]
            .withhold_commit
            .store(next, Ordering::Release);
        // Followers that hear no committing heartbeat would otherwise elect
        // a leader while node 0 still runs.
        group.gates[index]
            .postpone_campaign
            .store(true, Ordering::Release);
        // Append replies are lost until every follower holds the joint
        // entry, so none can miss it after it commits.
        for _ in 0..64 {
            group
                .network
                .fault_next(group.id(index), group.id(0), FaultAction::DropAppendReply)
                .unwrap();
        }
    }
    group.gates[0]
        .postpone_uniform
        .store(true, Ordering::Release);
    let stored = async {
        for index in followers.clone() {
            group
                .await_view(index, |view| {
                    view.effective.revision.map(|revision| revision.index) == Some(next)
                })
                .await;
        }
        for index in followers.clone() {
            group.network.clear_faults(group.id(index), group.id(0));
        }
    };
    let (result, ()) = tokio::join!(
        group.node(0).transition(vec![target.clone()], revision),
        stored
    );
    let leader = group
        .await_view(0, |view| {
            view.committed.revision.map(|revision| revision.index) == Some(next)
        })
        .await;
    let joint = leader.committed.revision.unwrap();
    // Dropped replies can outlast the confirmation deadline even after
    // every follower has stored the joint entry. In that case the leader
    // stops at confirmation (InProgress), before the blocked final append.
    assert!(
        result == Err(MembershipError::Interrupted(joint))
            || result == Err(MembershipError::InProgress),
        "seed {seed}: {result:?}"
    );
    assert_eq!(leader.effective.revision, Some(joint), "seed {seed}");
    let pending = leader.pending.expect("leader must retain the joint change");
    assert_eq!(pending.revision, joint, "seed {seed}");
    assert_eq!(&pending.target, target, "seed {seed}");
    assert!(pending.joint_committed, "seed {seed}");
    for index in followers.clone() {
        let view = group.node(index).view().await.unwrap();
        assert_eq!(view.effective.revision, Some(joint), "seed {seed}");
        assert_eq!(
            view.committed.revision,
            Some(revision),
            "seed {seed}: node {index} must not learn the joint commit"
        );
        assert_eq!(
            view.pending,
            Some(PendingTransition {
                revision: joint,
                target: target.clone(),
                joint_committed: false,
                lagging: None,
            }),
            "seed {seed}: node {index}"
        );
    }
    group.stop(0).await;
    for index in followers {
        group.gates[index]
            .withhold_commit
            .store(0, Ordering::Release);
        group.gates[index]
            .postpone_campaign
            .store(false, Ordering::Release);
    }
    joint
}

#[tokio::test(start_paused = true)]
async fn disjoint_transition_finishes_when_the_leader_stops_before_followers_learn_the_joint_commit(
) {
    let seed = 217;
    let mut group = Group::start_members(seed, 6, 3, GateMode::Test).await;
    let target = group.ids(&[3, 4, 5]);
    commit_joint_and_stop_the_leader(&mut group, &target).await;
    // Electing a leader of the joint configuration needs votes from the
    // joining voters, whose committed configuration still lists them as
    // learners. The new leader finishes the change by itself.
    for index in 3..6 {
        group.await_configuration(index, &target).await;
    }
    group.serves_clients(&[3, 4, 5]).await;
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn manual_retry_finishes_a_disjoint_transition_after_the_leader_stops_before_followers_learn_the_joint_commit(
) {
    let seed = 218;
    let mut group = Group::start_members(seed, 6, 3, GateMode::Test).await;
    for store in group.nodes.iter().flatten() {
        store
            .replication
            .as_ref()
            .unwrap()
            .resume_disabled
            .store(true, Ordering::Release);
    }
    let target = group.ids(&[3, 4, 5]);
    let joint = commit_joint_and_stop_the_leader(&mut group, &target).await;
    assert!(
        group.resume(&target, joint).await,
        "seed {seed}: with the leader worker off, the caller finishes the change"
    );
    for index in 3..6 {
        group.await_configuration(index, &target).await;
    }
    group.serves_clients(&[3, 4, 5]).await;
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn restarted_leader_removed_by_its_uncommitted_final_configuration_commits_it() {
    let seed = 219;
    let mut group = Group::start_members(seed, 6, 3, GateMode::Test).await;
    let target = group.ids(&[3, 4, 5]);
    let revision = group.revision(0).await;
    // The joining voters defer the final configuration. Openraft sends it
    // to its own members only, so node 0 alone stores it: its effective
    // configuration removes it, and its committed joint configuration
    // still lists it as a voter.
    for index in 3..6 {
        group.gates[index]
            .postpone_uniform
            .store(true, Ordering::Release);
    }
    // No other node may lead before node 0 restarts.
    for index in 1..6 {
        group.gates[index]
            .postpone_campaign
            .store(true, Ordering::Release);
    }
    let Err(MembershipError::Interrupted(joint)) = group
        .node(0)
        .transition(vec![target.clone()], revision)
        .await
    else {
        panic!("seed {seed}: the final configuration should not commit");
    };
    let view = group.node(0).view().await.unwrap();
    assert_eq!(
        view.effective.voter_sets,
        std::slice::from_ref(&target),
        "seed {seed}"
    );
    assert_eq!(view.committed.revision, Some(joint), "seed {seed}");
    // Node 2 is down, so a majority of the old voters needs node 0. Its log
    // is the longest, so it refuses every other candidate: it must campaign
    // under its final configuration, commit it and leave.
    group.stop(2).await;
    group.stop(0).await;
    group.restart(0).await;
    for index in 3..6 {
        group.gates[index]
            .postpone_uniform
            .store(false, Ordering::Release);
    }
    for index in [1, 3, 4, 5] {
        group.gates[index]
            .postpone_campaign
            .store(false, Ordering::Release);
    }
    for index in 3..6 {
        group.await_configuration(index, &target).await;
    }
    group.serves_clients(&[3, 4, 5]).await;
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn joint_leader_replicates_to_a_voter_whose_uncommitted_final_configuration_removes_the_leader(
) {
    let seed = 220;
    let mut group = Group::start_members(seed, 6, 3, GateMode::Test).await;
    for store in group.nodes.iter().flatten() {
        store
            .replication
            .as_ref()
            .unwrap()
            .resume_disabled
            .store(true, Ordering::Release);
    }
    let target = group.ids(&[3, 4, 5]);
    let revision = group.revision(0).await;
    for index in 3..6 {
        group.gates[index]
            .postpone_uniform
            .store(true, Ordering::Release);
    }
    // Node 1, a voter of the old set only, leads next.
    for index in 2..6 {
        group.gates[index]
            .postpone_campaign
            .store(true, Ordering::Release);
    }
    let Err(MembershipError::Interrupted(joint)) = group
        .node(0)
        .transition(vec![target.clone()], revision)
        .await
    else {
        panic!("seed {seed}: the final configuration should not commit");
    };
    group.stop(0).await;
    assert_eq!(group.leader(0).await, 1, "seed {seed}");
    // Node 0 returns holding its final configuration, which removes node 1.
    // With node 2 down, node 1 commits nothing without node 0, so node 0
    // must admit the joint configuration's leader and drop that entry.
    group.stop(2).await;
    group.restart(0).await;
    let view = group.node(0).view().await.unwrap();
    assert_eq!(
        view.effective.voter_sets,
        std::slice::from_ref(&target),
        "seed {seed}"
    );
    group
        .await_view(0, |view| view.effective.revision == Some(joint))
        .await;
    for index in 3..6 {
        group.gates[index]
            .postpone_uniform
            .store(false, Ordering::Release);
    }
    assert!(
        group.resume(&target, joint).await,
        "seed {seed}: with the leader worker off, the caller finishes the change"
    );
    for index in 3..6 {
        group.await_configuration(index, &target).await;
    }
    group.close().await;
}

/// Starts the disjoint change from nodes 0 to 2 to nodes 3 to 5 on node 0,
/// the leader. Node 3 passes the learner progress check and then misses the
/// joint entry: its gate refuses it, as if it disconnected. The joint
/// configuration commits with the old voters and nodes 4 and 5, and the
/// final one must wait for node 3. Returns the joint revision.
async fn strand_a_joining_voter(group: &Group) -> membership::Revision {
    let seed = group.seed;
    let old = group.ids(&[0, 1, 2]);
    let target = group.ids(&[3, 4, 5]);
    let revision = group.revision(0).await;
    group.gates[3].postpone_joint.store(true, Ordering::Release);
    assert_eq!(
        group
            .node(0)
            .transition(vec![target.clone()], revision)
            .await,
        Err(MembershipError::InProgress),
        "seed {seed}: the final configuration must wait for node 3"
    );
    let view = group.node(0).view().await.unwrap();
    let joint = view.committed.revision.unwrap();
    assert_eq!(view.committed.voter_sets, vec![old, target.clone()]);
    assert_eq!(view.effective.revision, Some(joint), "seed {seed}");
    let pending = Some(PendingTransition {
        revision: joint,
        target,
        joint_committed: true,
        lagging: Some(group.ids(&[3])),
    });
    assert_eq!(view.pending, pending, "seed {seed}");
    assert_eq!(
        group.node(0).health().await.unwrap().pending_transition,
        pending,
        "seed {seed}"
    );
    // Node 3 still holds the previous configuration.
    assert_eq!(
        group.node(3).view().await.unwrap().effective.revision,
        Some(revision),
        "seed {seed}"
    );
    joint
}

/// Waits through several attempts of the leader worker on `leader` and
/// checks that the change is still pending at `joint`, naming `lagging`.
async fn stays_pending(
    group: &Group,
    leader: usize,
    joint: membership::Revision,
    lagging: &BTreeSet<Uuid>,
) {
    let seed = group.seed;
    tokio::time::sleep(membership::RESUME_BACKOFF_MAX * 2).await;
    let view = group
        .node(leader)
        .view()
        .await
        .unwrap_or_else(|error| panic!("seed {seed}: node {leader} left early: {error:?}"));
    assert_eq!(view.effective.revision, Some(joint), "seed {seed}");
    let pending = view.pending.unwrap();
    assert_eq!(pending.revision, joint, "seed {seed}");
    assert_eq!(pending.lagging.as_ref(), Some(lagging), "seed {seed}");
}

#[tokio::test(start_paused = true)]
async fn final_configuration_waits_for_a_joining_voter_that_missed_the_joint_entry() {
    let seed = 221;
    let mut group = Group::start_members(seed, 6, 3, GateMode::Test).await;
    let target = group.ids(&[3, 4, 5]);
    let joint = strand_a_joining_voter(&group).await;
    stays_pending(&group, 0, joint, &group.ids(&[3])).await;
    // Node 3 returns. The leader, an old voter it admits, brings it up to
    // date and finishes the change by itself.
    group.gates[3]
        .postpone_joint
        .store(false, Ordering::Release);
    for index in 3..6 {
        group.await_configuration(index, &target).await;
    }
    // The old voters leave and node 4 fails. Nodes 3 and 5 hold a majority
    // of the final configuration, and node 3 admits node 5's traffic.
    for index in [0, 1, 2, 4] {
        group.stop(index).await;
    }
    group.serves_clients(&[3, 5]).await;
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn a_new_leader_confirms_every_joining_voter_before_the_final_configuration() {
    let seed = 222;
    let mut group = Group::start_members(seed, 6, 3, GateMode::Test).await;
    let target = group.ids(&[3, 4, 5]);
    let joint = strand_a_joining_voter(&group).await;
    // Node 1, an old voter, leads next. Its replication progress starts
    // empty, so it must see node 3 store the joint entry itself.
    for index in 2..6 {
        group.gates[index]
            .postpone_campaign
            .store(true, Ordering::Release);
    }
    group.stop(0).await;
    assert_eq!(group.leader(0).await, 1, "seed {seed}");
    stays_pending(&group, 1, joint, &group.ids(&[3])).await;
    assert_eq!(
        group.node(1).transition(vec![target.clone()], joint).await,
        Err(MembershipError::InProgress),
        "seed {seed}"
    );
    group.gates[3]
        .postpone_joint
        .store(false, Ordering::Release);
    for index in 3..6 {
        group.gates[index]
            .postpone_campaign
            .store(false, Ordering::Release);
    }
    for index in 3..6 {
        group.await_configuration(index, &target).await;
    }
    group.serves_clients(&[3, 4, 5]).await;
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn an_operator_retargets_a_joint_configuration_without_a_stranded_voter() {
    let seed = 223;
    // Node 6 stays a learner outside the change.
    let mut group = Group::start_members(seed, 7, 3, GateMode::Test).await;
    let joint = strand_a_joining_voter(&group).await;
    // Node 3 never arrives. Node 4, a joining voter, leads next.
    group.stop(3).await;
    for index in [1, 2, 5, 6] {
        group.gates[index]
            .postpone_campaign
            .store(true, Ordering::Release);
    }
    group.stop(0).await;
    assert_eq!(group.leader(0).await, 4, "seed {seed}");
    stays_pending(&group, 4, joint, &group.ids(&[3])).await;

    // A re-target adds no voter from outside the joint configuration.
    for outsider in [group.ids(&[1, 4, 6]), group.ids(&[6])] {
        assert_eq!(
            group.node(4).transition(vec![outsider], joint).await,
            Err(MembershipError::InvalidConfiguration),
            "seed {seed}"
        );
    }
    // The way out: from the joint revision, a target without node 3. The
    // new joint configuration keeps the old set; node 5 defers it, so the
    // same rule holds its final configuration back.
    group.gates[5].postpone_joint.store(true, Ordering::Release);
    let escape = group.ids(&[1, 4, 5]);
    let retargeted = tokio::time::timeout(TEST_TIMEOUT, async {
        loop {
            let result = group.node(4).transition(vec![escape.clone()], joint).await;
            assert!(
                result.is_err(),
                "seed {seed}: node 5 lacks the new joint entry"
            );
            let pending = group.node(4).view().await.unwrap().pending;
            if let Some(pending) = pending.filter(|p| p.target == escape && p.joint_committed) {
                break pending;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("seed {seed}: re-target"));
    assert_ne!(retargeted.revision, joint, "seed {seed}");
    assert_eq!(
        group.node(4).view().await.unwrap().committed.voter_sets,
        vec![group.ids(&[0, 1, 2]), escape.clone()],
        "seed {seed}"
    );
    stays_pending(&group, 4, retargeted.revision, &group.ids(&[5])).await;
    assert_eq!(
        group
            .node(4)
            .transition(vec![escape.clone()], retargeted.revision)
            .await,
        Err(MembershipError::InProgress),
        "seed {seed}"
    );
    group.gates[5]
        .postpone_joint
        .store(false, Ordering::Release);
    for index in [1, 2, 5, 6] {
        group.gates[index]
            .postpone_campaign
            .store(false, Ordering::Release);
    }
    for index in [1, 4, 5, 6] {
        group.await_configuration(index, &escape).await;
    }
    group.serves_clients(&[1, 4, 5]).await;
    // Node 3 returns still holding the configuration before the change, in
    // which nodes 4 and 5 are learners. Node 1, a voter it lists, vouches
    // for them, and it follows to its place as a learner.
    group.gates[3]
        .postpone_joint
        .store(false, Ordering::Release);
    group.restart(3).await;
    let view = group
        .await_view(3, |view| view.committed.voter_sets == [escape.clone()])
        .await;
    assert!(
        view.committed.learners.contains_key(&group.id(3)),
        "seed {seed}"
    );
    group.close().await;
}

/// Checks for `window` that no write succeeds through any of `members`.
async fn no_client_service(group: &Group, members: &[usize], window: Duration) {
    let seed = group.seed;
    let served = tokio::time::timeout(window, async {
        loop {
            for &index in members {
                if matches!(
                    group.node(index).propose(edit(1)).await,
                    Ok(Outcome::V1(canaveral_domain::Applied::Resource(_)))
                ) {
                    return index;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await;
    if let Ok(index) = served {
        panic!("seed {seed}: expected no client service, served by {index}");
    }
}

/// Reported sequence 1. Nodes 0 to 2 move to nodes 3 to 5; node 3 misses
/// the joint entry, which commits with nodes 4 and 5. Then nodes 0 and 5
/// fail. Nodes 1 and 2 hold a majority of the old set and nodes 3 and 4 of
/// the target. Node 3 still lists itself as a learner, and must vote anyway:
/// whether its vote counts is the candidate's decision.
#[tokio::test(start_paused = true)]
async fn a_member_that_missed_the_joint_entry_votes_for_the_next_leader() {
    let seed = 224;
    let mut group = Group::start_members(seed, 6, 3, GateMode::Test).await;
    let joint = strand_a_joining_voter(&group).await;
    group.stop(0).await;
    group.stop(5).await;
    // Only node 1 campaigns. It needs node 3's vote for the target majority,
    // while node 3 still refuses the joint entry.
    for index in [2, 3, 4] {
        group.gates[index]
            .postpone_campaign
            .store(true, Ordering::Release);
    }
    // Node 1 wins with node 3's vote. Nothing commits in its term yet,
    // since node 3 still refuses the joint entry.
    group
        .node(1)
        .raft
        .wait(Some(TEST_TIMEOUT))
        .state(ServerState::Leader, "node 1 leads")
        .await
        .unwrap_or_else(|error| panic!("seed {seed}: {error}"));
    assert_ne!(
        group.node(3).view().await.unwrap().effective.revision,
        Some(joint),
        "seed {seed}: node 3 votes while it lacks the joint entry"
    );
    group.gates[3]
        .postpone_joint
        .store(false, Ordering::Release);
    for index in [2, 3, 4] {
        group.gates[index]
            .postpone_campaign
            .store(false, Ordering::Release);
    }
    // Node 5, a target voter, is gone, so the final configuration waits;
    // the operator re-targets to the target voters that remain.
    let leader = group.leader(0).await;
    stays_pending(&group, leader, joint, &group.ids(&[5])).await;
    let escape = group.ids(&[3, 4]);
    let retargeted = group.resume(&escape, joint).await;
    assert!(retargeted, "seed {seed}: a caller re-targets the change");
    for index in [3, 4] {
        group.await_configuration(index, &escape).await;
    }
    group.serves_clients(&[3, 4]).await;
    group.close().await;
}

/// Reported sequence 2. Nodes 0 to 2 move to nodes 0, 3, 4 and 5; the joint
/// configuration commits without node 5, and node 3 learns of the commit,
/// then goes offline. A re-target to caught-up learners 6 to 8 would leave
/// node 3, which lists itself a voter, refusing every later leader. The
/// re-target may only use voters of the joint configuration.
#[tokio::test(start_paused = true)]
async fn a_retarget_keeps_every_member_that_stored_the_joint_entry_able_to_follow() {
    let seed = 225;
    let mut group = Group::start_members(seed, 9, 3, GateMode::Test).await;
    let revision = group.revision(0).await;
    let target = group.ids(&[0, 3, 4, 5]);
    group.gates[5].postpone_joint.store(true, Ordering::Release);
    assert_eq!(
        group
            .node(0)
            .transition(vec![target.clone()], revision)
            .await,
        Err(MembershipError::InProgress),
        "seed {seed}"
    );
    let joint = group
        .node(0)
        .view()
        .await
        .unwrap()
        .committed
        .revision
        .unwrap();
    group
        .await_view(3, |view| view.committed.revision == Some(joint))
        .await;
    group.stop(3).await;
    for outsider in [group.ids(&[6, 7, 8]), group.ids(&[0, 4, 6])] {
        assert_eq!(
            group.node(0).transition(vec![outsider], joint).await,
            Err(MembershipError::InvalidConfiguration),
            "seed {seed}"
        );
    }
    // Leave out node 5, which never stored the joint entry, and node 3,
    // which is offline.
    let escape = group.ids(&[0, 4]);
    group.resume(&escape, joint).await;
    for index in [0, 4] {
        group.await_configuration(index, &escape).await;
    }
    // Nodes 1 and 2 left with the final configuration and retire. Node 3
    // returns listing itself a voter of the joint configuration; it admits
    // nodes 0 and 4, voters of that configuration, and follows to its place.
    group.stop(1).await;
    group.stop(2).await;
    group.restart(3).await;
    let view = group
        .await_view(3, |view| {
            view.committed.voter_sets == [escape.clone()] && view.pending.is_none()
        })
        .await;
    assert!(
        view.committed.learners.contains_key(&group.id(3)),
        "seed {seed}"
    );
    group.serves_clients(&[0, 4]).await;
    group.close().await;
}

/// Node 3 replaces node 2 while node 1, a voter that stays, misses the joint
/// entry. With `confirmed`, the final configuration waits for node 1;
/// without, it commits with nodes 0 and 3. Then node 0 fails and node 2
/// retires. Nodes 1 and 3 hold a majority of the target set.
async fn continuing_voter_missed_the_joint_entry(confirmed: bool) {
    let seed = if confirmed { 226 } else { 227 };
    let mut group = Group::start_members(seed, 4, 3, GateMode::Test).await;
    let revision = group.revision(0).await;
    let target = group.ids(&[0, 1, 3]);
    group.gates[1].postpone_joint.store(true, Ordering::Release);
    group
        .node(0)
        .replication
        .as_ref()
        .unwrap()
        .confirmation_disabled
        .store(!confirmed, Ordering::Release);
    let result = group
        .node(0)
        .transition(vec![target.clone()], revision)
        .await;
    if confirmed {
        assert_eq!(result, Err(MembershipError::InProgress), "seed {seed}");
        let joint = group
            .node(0)
            .view()
            .await
            .unwrap()
            .committed
            .revision
            .unwrap();
        stays_pending(&group, 0, joint, &group.ids(&[1])).await;
        group.gates[1]
            .postpone_joint
            .store(false, Ordering::Release);
        group.await_configuration(1, &target).await;
    } else {
        assert!(result.is_ok(), "seed {seed}: {result:?}");
        group.await_configuration(3, &target).await;
    }
    group.stop(0).await;
    group.stop(2).await;
    if confirmed {
        group.serves_clients(&[1, 3]).await;
    } else {
        // Node 1 lists node 3 as a learner and no voter it lists remains
        // to vouch for it; node 3 holds the longer log and refuses node 1's
        // campaign. Neither can lead: the confirmation is what prevents this.
        group.gates[1]
            .postpone_joint
            .store(false, Ordering::Release);
        no_client_service(&group, &[1, 3], TEST_TIMEOUT).await;
    }
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn final_configuration_waits_for_a_continuing_voter_that_missed_the_joint_entry() {
    continuing_voter_missed_the_joint_entry(true).await;
}

#[tokio::test(start_paused = true)]
async fn without_the_confirmation_a_continuing_voter_can_deadlock_the_target() {
    continuing_voter_missed_the_joint_entry(false).await;
}

/// Node 3 replaces node 2, which is down. The joint configuration commits
/// with nodes 0, 1 and 3. Node 0 then appends an entry that reaches only node
/// 3 and stops, and node 2 returns. Nodes 1 and 2 are a majority of the old
/// set, nodes 1 and 3 of the target, and node 3 holds the longest log, so
/// only node 3 can lead; node 2 never stored the joint entry and lists node 3
/// as a learner. With `vouching`, node 1 vouches for node 3 to node 2.
async fn replaced_voter_returns(vouching: bool) {
    let seed = if vouching { 228 } else { 229 };
    let mut group = Group::start_members(seed, 4, 3, GateMode::Test).await;
    let target = group.ids(&[0, 1, 3]);
    group.stop(2).await;
    let joint = interrupt_without(&group, &target, 2).await;
    group.network.cut(group.id(0), group.id(1), true);
    let tail = |index: usize| {
        let store = group.node(index);
        async move {
            store
                .raft
                .with_raft_state(|state| state.log_ids.last().map(|id| id.index))
                .await
                .unwrap()
                .unwrap_or(0)
        }
    };
    let before = tail(1).await;
    let _ = tokio::time::timeout(Duration::from_secs(2), group.node(0).propose(edit(7))).await;
    tokio::time::timeout(TEST_TIMEOUT, async {
        while tail(3).await <= before {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("seed {seed}: node 3 did not take the entry"));
    group.stop(0).await;
    group.vouch_disabled[2].store(!vouching, Ordering::Release);
    group.restart(2).await;
    if !vouching {
        no_client_service(&group, &[1, 2, 3], TEST_TIMEOUT).await;
        group.close().await;
        return;
    }
    assert_eq!(group.leader(0).await, 3, "seed {seed}");
    // Node 0, a target voter, is gone: re-target to nodes 1 and 3.
    let escape = group.ids(&[1, 3]);
    group.resume(&escape, joint).await;
    for index in [1, 3] {
        group.await_configuration(index, &escape).await;
    }
    group.serves_clients(&[1, 3]).await;
    group.close().await;
}

/// Like `interrupt`, while node `down` is stopped.
async fn interrupt_without(
    group: &Group,
    target: &BTreeSet<Uuid>,
    down: usize,
) -> membership::Revision {
    let seed = group.seed;
    let revision = group.revision(0).await;
    group.gates[0]
        .postpone_uniform
        .store(true, Ordering::Release);
    let Err(MembershipError::Interrupted(joint)) = group
        .node(0)
        .transition(vec![target.clone()], revision)
        .await
    else {
        panic!("seed {seed}: the final configuration should defer");
    };
    for index in (0..group.nodes.len()).filter(|index| *index != down) {
        group
            .await_view(index, |view| view.committed.revision == Some(joint))
            .await;
    }
    joint
}

#[tokio::test(start_paused = true)]
async fn a_replaced_voter_that_returns_admits_the_new_leader_through_a_voter_it_lists() {
    replaced_voter_returns(true).await;
}

#[tokio::test(start_paused = true)]
async fn without_vouching_a_replaced_voter_that_returns_can_block_every_leader() {
    replaced_voter_returns(false).await;
}

/// Only a voter the asker lists can vouch, and only for voters.
#[tokio::test(start_paused = true)]
async fn only_a_listed_voter_vouches_and_only_for_voters() {
    let seed = 230;
    let group = Group::start_members(seed, 4, 3, GateMode::Test).await;
    let lane = group.node(0).replication.as_ref().unwrap();
    let learner = group.peer(3);
    // The reply of a learner is refused, whatever it says.
    let refused = lane.rpc(&learner, Request::Voters, RPC_TIMEOUT).await;
    assert_eq!(
        refused.err().map(|error| error.kind()),
        Some(io::ErrorKind::PermissionDenied),
        "seed {seed}"
    );
    let Ok(Response::Voters { basis, voters }) =
        lane.rpc(&group.peer(1), Request::Voters, RPC_TIMEOUT).await
    else {
        panic!("seed {seed}: a voter answers");
    };
    assert_eq!(
        basis.map(membership::Revision::from_log_id),
        Some(group.revision(0).await)
    );
    assert_eq!(
        voters
            .iter()
            .map(|peer| peer.identity.node_id)
            .collect::<BTreeSet<_>>(),
        group.ids(&[0, 1, 2]),
        "seed {seed}"
    );

    // What is learned lasts only under the configuration it was learned in,
    // a later answer replaces an earlier one, and a malformed answer counts
    // for nothing.
    let local = group.identities[0];
    let leader = Vote::new_committed(1, group.id(0))
        .leader_id()
        .to_committed();
    let config = |index: u64| Some(crate::raft::LogId::new(leader, index));
    let outsider = PeerIdentity {
        node_id: Uuid::from_u128(999),
        ..group.identities[3]
    };
    let mut vouched = Vouched::default();
    vouched.merge(
        local,
        config(5),
        config(9),
        vec![Peer {
            identity: outsider,
            addresses: Vec::new(),
        }],
    );
    assert!(vouched.admits(config(5), outsider));
    assert!(!vouched.admits(config(6), outsider));
    assert!(!vouched.admits(
        config(5),
        PeerIdentity {
            incarnation: 2,
            ..outsider
        }
    ));
    vouched.merge(local, config(5), config(7), vec![group.peer(3)]);
    assert!(
        !vouched.admits(config(5), group.identities[3]),
        "an older answer"
    );
    vouched.merge(local, config(5), config(10), vec![group.peer(3)]);
    assert!(vouched.admits(config(5), group.identities[3]));
    assert!(
        !vouched.admits(config(5), outsider),
        "a later answer replaces"
    );
    let foreign = Peer {
        identity: PeerIdentity {
            epoch: 2,
            ..outsider
        },
        addresses: Vec::new(),
    };
    vouched.merge(local, config(5), config(11), vec![group.peer(1), foreign]);
    assert!(
        vouched.admits(config(5), group.identities[3]),
        "a malformed answer"
    );
    vouched.merge(local, config(6), config(11), vec![group.peer(1)]);
    assert!(!vouched.admits(config(6), group.identities[3]));
    assert!(vouched.admits(config(6), group.identities[1]));
    group.close().await;
}

/// A promotion that never commits vouches for nothing. Node 0 leads nodes 0
/// to 2 and appends a joint entry that promotes learner node 3, which no
/// other member stores, so it never commits. Node 1 asks node 0, the only
/// member holding the proposal: the answer names only the committed voters.
/// The proposal is then abandoned: node 0 stops, node 1 or 2 leads, and node
/// 0 returns and drops the entry. Node 1's own configuration never changed,
/// so a vouch learned from the proposal would have outlasted it; node 1
/// refuses node 3 as a Raft sender throughout.
#[tokio::test(start_paused = true)]
async fn an_abandoned_promotion_never_vouches_for_its_voter() {
    let seed = 231;
    let mut group = Group::start_members(seed, 4, 3, GateMode::Test).await;
    group.converge(0).await;
    let committed = group.revision(0).await;
    let promoted = group.identities[3];
    // Nodes 1 and 2 refuse the joint entry and, while it stands, do not
    // campaign: node 0 keeps leading with the proposal in its log.
    for index in 1..4 {
        group.gates[index]
            .postpone_joint
            .store(true, Ordering::Release);
    }
    for index in [1, 2] {
        group.gates[index]
            .postpone_campaign
            .store(true, Ordering::Release);
    }
    let result = group
        .node(0)
        .transition(vec![group.ids(&[0, 1, 2, 3])], committed)
        .await;
    assert!(result.is_err(), "seed {seed}: {result:?}");
    let (held, proposed) = configurations(group.node(0)).await;
    assert_eq!(held.map(membership::Revision::from_log_id), Some(committed));
    assert!(proposed > held, "seed {seed}: node 0 holds the proposal");
    assert_eq!(configurations(group.node(1)).await, (held, held));

    let lane = group.node(1).replication.as_ref().unwrap().clone();
    let Ok(Response::Voters { basis, voters }) =
        lane.rpc(&group.peer(0), Request::Voters, RPC_TIMEOUT).await
    else {
        panic!("seed {seed}: node 0 answers");
    };
    assert_eq!(basis, held, "seed {seed}: the committed configuration");
    assert_eq!(
        voters
            .iter()
            .map(|peer| peer.identity.node_id)
            .collect::<BTreeSet<_>>(),
        group.ids(&[0, 1, 2]),
        "seed {seed}: an uncommitted voter is never reported"
    );
    let refuses = |lane: Arc<Replication>| async move {
        lane.vouch_once().await;
        lane.authorize_role(promoted, PeerRole::Consensus)
            .await
            .is_err()
    };
    assert!(refuses(lane.clone()).await, "seed {seed}: while proposed");

    // The proposal is abandoned: a new leader of the old voters overwrites
    // it on node 0.
    group.stop(0).await;
    for index in [1, 2] {
        group.gates[index]
            .postpone_campaign
            .store(false, Ordering::Release);
    }
    let next = group.leader(0).await;
    assert!([1, 2].contains(&next), "seed {seed}");
    group.restart(0).await;
    tokio::time::timeout(TEST_TIMEOUT, async {
        while configurations(group.node(0)).await != (held, held) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("seed {seed}: node 0 kept the proposal"));
    group.converge(next).await;
    assert_eq!(configurations(group.node(1)).await, (held, held));
    assert!(refuses(lane.clone()).await, "seed {seed}: after rollback");
    drop(lane);
    group.serves_clients(&[0, 1, 2]).await;
    group.close().await;
}

/// The committed and effective configurations' log IDs on `store`.
async fn configurations(
    store: &SqliteStore,
) -> (Option<crate::raft::LogId>, Option<crate::raft::LogId>) {
    store
        .raft
        .with_raft_state(|state| {
            let (committed, effective) = memberships(state);
            (*committed.log_id(), *effective.log_id())
        })
        .await
        .unwrap()
}

#[tokio::test(start_paused = true)]
async fn a_joint_append_whose_reply_outlasts_the_deadline_reports_interrupted() {
    let seed = 224;
    let group = Group::start(seed, 3).await;
    let target = group.ids(&[0, 1]);
    let revision = group.revision(0).await;
    // The joint entry commits at once; its apply reply comes after the
    // call's deadline.
    group
        .node(0)
        .database
        .delay_membership_replies(RPC_TIMEOUT * 2);
    let result = group
        .node(0)
        .transition(vec![target.clone()], revision)
        .await;
    let view = group.node(0).view().await.unwrap();
    let joint = view.committed.revision.unwrap();
    assert_eq!(view.committed.voter_sets.len(), 2, "seed {seed}");
    assert_eq!(
        result,
        Err(MembershipError::Interrupted(joint)),
        "seed {seed}"
    );
    group
        .node(0)
        .database
        .delay_membership_replies(Duration::ZERO);
    for index in [0, 1] {
        group.await_configuration(index, &target).await;
    }
    group.close().await;
}

#[test]
fn a_failed_joint_append_reports_a_committed_joint_configuration() {
    use openraft::vote::RaftLeaderId;
    let id = |n: u128| Uuid::from_u128(n);
    let nodes = |ids: &[u128]| {
        ids.iter()
            .map(|&n| {
                let peer = Peer {
                    identity: PeerIdentity {
                        installation_id: id(1),
                        node_id: id(n),
                        epoch: 1,
                        incarnation: 1,
                    },
                    addresses: Vec::new(),
                };
                (id(n), crate::raft::Member::from_peer(&peer))
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let old = BTreeSet::from([id(10), id(11)]);
    let target = BTreeSet::from([id(12), id(13)]);
    let all = nodes(&[10, 11, 12, 13]);
    let at = |index: u64, voters: Vec<BTreeSet<Uuid>>| {
        let leader = Vote::new_committed(3, id(10)).leader_id().to_committed();
        crate::raft::Membership::new(
            Some(crate::raft::LogId::new(leader, index)),
            openraft::Membership::new(voters, all.clone()).unwrap(),
        )
    };
    let observed = at(7, vec![old.clone()]);
    let voters = vec![old.clone(), target.clone()];
    let joint = at(9, voters.clone());
    assert_eq!(
        membership::committed_joint(&observed, &joint, &voters),
        Some(membership::Revision {
            term: 3,
            leader: id(10),
            index: 9,
        })
    );
    // Not committed here yet, or another change.
    assert_eq!(
        membership::committed_joint(&observed, &observed, &voters),
        None
    );
    assert_eq!(
        membership::committed_joint(&observed, &at(9, vec![old.clone(), old.clone()]), &voters),
        None
    );
    assert_eq!(
        membership::committed_joint(&observed, &at(11, vec![target.clone()]), &voters),
        None
    );
}

#[tokio::test(start_paused = true)]
async fn frame_and_membership_identity_are_checked_before_dispatch() {
    let seed = 23;
    let group = Group::start(seed, 3).await;
    let lane = group.node(0).replication.as_ref().unwrap();
    let sender = group.identities[1];
    let wrong = [
        PeerIdentity {
            incarnation: 2,
            ..sender
        },
        PeerIdentity { epoch: 2, ..sender },
        PeerIdentity {
            installation_id: Uuid::nil(),
            ..sender
        },
        PeerIdentity {
            node_id: Uuid::nil(),
            ..sender
        },
    ];
    let keepalive = wire::Envelope::keepalive(sender, lane.local);
    let envelope = wire::Envelope::parse(&keepalive).unwrap();
    assert!(envelope.is_keepalive());
    envelope.check(sender, lane.local).unwrap();
    assert!(envelope.check(lane.local, sender).is_err());
    let mut malformed = keepalive;
    malformed.push(0);
    assert!(wire::Envelope::parse(&malformed).is_err());
    let wrong_destinations = [
        PeerIdentity {
            incarnation: 2,
            ..lane.local
        },
        PeerIdentity {
            epoch: 2,
            ..lane.local
        },
        PeerIdentity {
            installation_id: Uuid::nil(),
            ..lane.local
        },
        PeerIdentity {
            node_id: Uuid::nil(),
            ..lane.local
        },
    ];
    for peer in wrong {
        let frame = wire::Envelope::encode_request(1, peer, lane.local, Request::Barrier).unwrap();
        assert_eq!(
            wire::Envelope::parse(&frame)
                .unwrap()
                .check(sender, lane.local)
                .unwrap_err()
                .to_string(),
            REFUSED,
            "seed {seed}"
        );
        assert_eq!(
            lane.authorize(peer).await.unwrap_err().to_string(),
            REFUSED,
            "seed {seed}"
        );
    }
    for destination in wrong_destinations {
        let frame =
            wire::Envelope::encode_request(1, sender, destination, Request::Barrier).unwrap();
        assert_eq!(
            wire::Envelope::parse(&frame)
                .unwrap()
                .check(sender, lane.local)
                .unwrap_err()
                .to_string(),
            REFUSED,
            "seed {seed}"
        );
    }
    let node = lane.node().unwrap();
    let before = node
        .with_raft_state(|state| *state.vote_ref())
        .await
        .unwrap();
    let high_vote = Vote::new(1_000, Uuid::nil());
    let request = VoteRequest {
        vote: high_vote,
        last_log_id: None,
        leadership_transfer_from: None,
    };
    let result = lane
        .dispatch(
            sender,
            Request::Vote {
                request,
                pre_vote: false,
            },
            &mut None,
        )
        .await;
    assert_eq!(
        result.err().unwrap().to_string(),
        REFUSED,
        "seed {seed}: impersonated candidate"
    );
    assert_eq!(
        node.with_raft_state(|state| *state.vote_ref())
            .await
            .unwrap(),
        before,
        "seed {seed}: unauthorized vote changed state"
    );
    group.converge(0).await;
    let revision = group
        .node(0)
        .view()
        .await
        .unwrap()
        .effective
        .revision
        .unwrap();
    assert_eq!(
        group
            .node(0)
            .transition(vec![BTreeSet::new()], revision)
            .await,
        Err(MembershipError::InvalidConfiguration)
    );
    group.close().await;
}

fn report(actor: canaveral_domain::Actor, node: canaveral_domain::NodeActor, at: u64) -> Command {
    use canaveral_domain::{CommandV2, HostPlatform, Mutation, NodeInventory};
    Command::V2(CommandV2 {
        actor,
        at: 10,
        operation: None,
        if_match: None,
        mutation: Mutation::ReportInventory {
            node_id: node.node_id,
            incarnation: node.incarnation,
            inventory: NodeInventory {
                platform: HostPlatform::Linux,
                architecture: "aarch64".into(),
                logical_cpus: 1,
                memory_bytes: 4096,
                gpu_memory_bytes: None,
                reported_at: at,
                disk: None,
                os_name: None,
                os_version: None,
                virtualisation: None,
                health: None,
            },
        },
    })
}

/// The golden command of `kind`, acting as and naming `node`.
fn golden_for(kind: &str, node: canaveral_domain::NodeActor) -> Command {
    use canaveral_domain::Mutation;
    let golden: serde_json::Value = serde_json::from_str(include_str!(
        "../../../canaveral-domain/tests/command_v2.json"
    ))
    .unwrap();
    let value = golden["commands"]
        .as_array()
        .unwrap()
        .iter()
        .find(|value| value["command"]["mutation"]["kind"] == kind)
        .unwrap();
    let Command::V2(mut command) = serde_json::from_value(value.clone()).unwrap();
    command.actor = canaveral_domain::Actor::Node(node);
    match &mut command.mutation {
        Mutation::Assign { node: named, .. }
        | Mutation::SetPlacementHold { node: named, .. }
        | Mutation::Unassign { node: named, .. } => {
            *named = node;
        }
        _ => panic!("{kind} names no node"),
    }
    Command::V2(command)
}

/// A sign-in at `at` for a session that lasts 100 seconds from then.
fn sign_in_at(seq: u64, at: u64) -> Command {
    let Command::V2(mut command) = sign_in_command(seq);
    command.at = at;
    if let canaveral_domain::Mutation::SignIn { expires_at, .. } = &mut command.mutation {
        *expires_at = at + 100;
    }
    Command::V2(command)
}

/// `command` at time `at`.
fn at(command: Command, at: u64) -> Command {
    let Command::V2(mut command) = command;
    command.at = at;
    Command::V2(command)
}

/// The domain's durable clock on `store`.
async fn durable_clock(store: &SqliteStore) -> canaveral_domain::Maintenance {
    use canaveral_domain::{Maintenance, Reader, Record, RecordKey};
    store
        .database
        .snapshot(|rows| {
            Ok(match rows.get(&RecordKey::Maintenance)? {
                Some(Record::Maintenance(state)) => state,
                _ => Maintenance::default(),
            })
        })
        .await
        .unwrap()
}

fn rejected(result: io::Result<Response>) -> Option<canaveral_domain::ErrorCode> {
    match result {
        Ok(Response::Outcome(Outcome::V1(canaveral_domain::Applied::Rejected(code)))) => Some(code),
        _ => None,
    }
}

#[tokio::test(start_paused = true)]
async fn forwarded_control_authority_needs_a_committed_voter() {
    use canaveral_domain::{Actor, Applied, ErrorCode, NodeActor};
    let seed = 32;
    let mut group = Group::start(seed, 3).await;
    group.converge(0).await;
    let leader = group.node(0);
    let lane = leader.replication.as_ref().unwrap();
    let voter = group.identities[1];
    // A learner the leader knows from the membership; it never runs.
    let learner = PeerIdentity {
        node_id: Uuid::from_u128(990),
        ..voter
    };
    let revision = leader.view().await.unwrap().effective.revision.unwrap();
    leader
        .add_learner(
            Peer {
                identity: learner,
                addresses: Vec::new(),
            },
            revision,
        )
        .await
        .unwrap();
    let worker = NodeActor {
        node_id: Uuid::from_u128(77),
        incarnation: 1,
    };
    let own = NodeActor {
        node_id: learner.node_id,
        incarnation: learner.incarnation,
    };

    // The leader refuses a learner's sign-in and its relayed report before
    // proposing them, and still admits what the learner holds itself.
    for (label, command) in [
        ("sign-in", sign_in_command(40)),
        ("relayed report", report(Actor::Node(worker), worker, 7_100)),
        ("session credential", edit(1)),
    ] {
        let result = lane
            .dispatch(learner, Request::Propose(command), &mut None)
            .await;
        assert_eq!(
            result.err().map(|error| error.to_string()).as_deref(),
            Some(REFUSED),
            "seed {seed}: {label} from a learner"
        );
    }
    let report_own = lane
        .dispatch(
            learner,
            Request::Propose(report(Actor::Node(own), own, 7_101)),
            &mut None,
        )
        .await;
    assert!(
        rejected(report_own).is_some_and(|code| code != ErrorCode::Forbidden),
        "seed {seed}: a learner's own report reaches the domain"
    );
    // A voter signs in an account whose password it verified.
    assert!(
        matches!(
            lane.dispatch(voter, Request::Propose(sign_in_command(41)), &mut None)
                .await,
            Ok(Response::Outcome(Outcome::V1(Applied::Session(_))))
        ),
        "seed {seed}: a voter's sign-in"
    );

    // Every replica checks the rule again at apply, against the membership
    // committed before the entry. An entry that passed admission and lost
    // its authority on the way applies nothing.
    let forwarded = |command, forwarded_by| Prepared::Command {
        command: Box::new(command),
        forwarded_by: Some(forwarded_by),
    };
    assert_eq!(
        lane.write(forwarded(sign_in_command(42), learner))
            .await
            .unwrap(),
        Applied::Rejected(ErrorCode::Forbidden).into(),
        "seed {seed}: a learner's sign-in at apply"
    );
    // Nor a client credential, which every replica could copy from its
    // verifiers; and its time moves nothing.
    let clock = durable_clock(leader).await;
    assert_eq!(
        leader
            .raft
            .client_write(forwarded(at(edit(1), u64::MAX / 2), learner))
            .await
            .unwrap()
            .data
            .unwrap(),
        Applied::Rejected(ErrorCode::Forbidden).into(),
        "seed {seed}: a learner's session credential at apply"
    );
    assert_eq!(
        durable_clock(leader).await,
        clock,
        "seed {seed}: a refused entry moved the durable clock"
    );
    let relayed = report(Actor::Node(worker), worker, 7_102);
    let before = lane.write(forwarded(relayed.clone(), voter)).await.unwrap();
    assert!(
        matches!(&before, Outcome::V1(Applied::Rejected(code)) if *code != ErrorCode::Forbidden),
        "seed {seed}: a voter's relayed report reaches the domain: {before:?}"
    );
    // The relayed node joins the replication membership after admission.
    let revision = leader.view().await.unwrap().effective.revision.unwrap();
    leader
        .add_learner(
            Peer {
                identity: PeerIdentity {
                    node_id: worker.node_id,
                    ..voter
                },
                addresses: Vec::new(),
            },
            revision,
        )
        .await
        .unwrap();
    assert_eq!(
        lane.write(forwarded(relayed, voter)).await.unwrap(),
        Applied::Rejected(ErrorCode::Forbidden).into(),
        "seed {seed}: a report relayed for a node that joined"
    );
    // A voter removed after admission no longer qualifies.
    let removed = group.identities[2];
    let revision = leader.view().await.unwrap().effective.revision.unwrap();
    let completed = leader
        .transition(vec![BTreeSet::from([group.id(0), group.id(1)])], revision)
        .await
        .unwrap_or_else(|error| panic!("seed {seed}: remove a voter: {error:?}"));
    group.applied(1, completed.index).await;
    assert_eq!(
        lane.write(forwarded(sign_in_command(43), removed))
            .await
            .unwrap(),
        Applied::Rejected(ErrorCode::Forbidden).into(),
        "seed {seed}: a removed voter's sign-in at apply"
    );
    // The followers applied the same refusals.
    let last = leader.health().await.unwrap().last_applied.unwrap();
    group.applied(1, last).await;
    group.stop(2).await;
    group.converge(0).await;
    group.close().await;
}

/// An internal clock tick that expects the committed clock at `expected_at`.
fn tick(expected_at: u64, elapsed_seconds: u8) -> Command {
    Command::V2(canaveral_domain::CommandV2 {
        actor: canaveral_domain::Actor::Internal,
        at: 0,
        if_match: None,
        operation: None,
        mutation: canaveral_domain::Mutation::AdvanceClock {
            expected_at,
            elapsed_seconds,
        },
    })
}

/// One second of the daemon's clock driver on every running member: each
/// member that may drive the clock reads committed time and proposes one
/// tick from it. Returns the members that proposed.
async fn drive_clock_once(group: &Group) -> Vec<usize> {
    use canaveral_domain::{Actor, Query, QueryKind, View};
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut proposed = Vec::new();
    for index in 0..group.nodes.len() {
        let Some(store) = group.nodes[index].as_ref() else {
            continue;
        };
        if !matches!(store.ephemeral_clock_available().await, Ok(true)) {
            continue;
        }
        let Ok(Ok(reply)) = store
            .read(Query {
                actor: Actor::Internal,
                at: 0,
                kind: QueryKind::Clock,
            })
            .await
        else {
            continue;
        };
        let View::Clock(expected_at) = reply.value else {
            panic!("seed {}: clock query", group.seed);
        };
        proposed.push(index);
        let _ = store.propose(tick(expected_at, 1)).await;
    }
    proposed
}

/// Replicated clock ticks stay closed until #198 brings durable same-term
/// evidence and a baseline reset after a leader change. No member drives
/// the clock or proposes a tick, no peer forwards one, a bare tick that
/// reaches a replicated log moves nothing, and neither wall time nor a
/// command's own time moves committed time.
#[tokio::test(start_paused = true)]
async fn replicated_clock_ticks_stay_closed_until_term_evidence_exists() {
    use canaveral_domain::{Applied, ErrorCode};
    let seed = 35;
    let mut group = Group::start(seed, 3).await;
    let leader = group.leader(usize::MAX).await;
    group.converge(leader).await;
    for index in 0..3 {
        assert!(
            !group.node(index).ephemeral_clock_available().await.unwrap(),
            "seed {seed}: replica {index} must not drive the clock"
        );
    }
    let clock = durable_clock(group.node(leader)).await;
    let base = clock.at;

    // Denied tick: every member, the leader included, refuses one before
    // Raft, so nothing is appended.
    let before = group.node(leader).health().await.unwrap().last_applied;
    for index in 0..3 {
        assert_eq!(
            group.node(index).propose(tick(base, 1)).await,
            Ok(Applied::Rejected(ErrorCode::InvalidRequest).into()),
            "seed {seed}: replica {index}'s tick"
        );
    }
    // No rule lets a peer forward one.
    let follower = (leader + 1) % 3;
    let lane = group.node(leader).replication.as_ref().unwrap();
    assert!(
        lane.dispatch(
            group.identities[follower],
            Request::Propose(tick(base, 1)),
            &mut None
        )
        .await
        .is_err(),
        "seed {seed}: a forwarded tick"
    );
    assert_eq!(
        group.node(leader).health().await.unwrap().last_applied,
        before,
        "seed {seed}: a refused tick appends nothing"
    );
    // The daemon's driver finds no member that may tick, second after
    // second, while wall time passes.
    for second in 1..=3 {
        assert!(
            drive_clock_once(&group).await.is_empty(),
            "seed {seed}: second {second}"
        );
    }
    assert_eq!(durable_clock(group.node(leader)).await, clock);

    // A bare tick inherited in the replicated log, such as one an earlier
    // build appended, commits as a refusal and moves nothing on any replica.
    assert!(lane.write_local(tick(base, 1)).await.is_err());
    let inherited = group
        .node(leader)
        .raft
        .client_write(Prepared::local(tick(base, 1)))
        .await
        .unwrap()
        .data;
    assert_eq!(
        inherited.unwrap(),
        Applied::Rejected(ErrorCode::Forbidden).into(),
        "seed {seed}: an inherited tick"
    );
    group.converge(leader).await;
    for index in 0..3 {
        assert_eq!(
            durable_clock(group.node(index)).await,
            clock,
            "seed {seed}: replica {index} after an inherited tick"
        );
    }

    // A command's own time moves nothing, however far ahead it is.
    group
        .node(follower)
        .propose(sign_in_at(60, base + 1_000_000))
        .await
        .expect("seed {seed}: a far-future sign-in");
    assert_eq!(durable_clock(group.node(leader)).await.at, base);

    // After a leader change the new leader drives nothing either, and the
    // committed time survives unchanged.
    group.stop(leader).await;
    let next = group.leader(leader).await;
    assert!(!group.node(next).ephemeral_clock_available().await.unwrap());
    assert!(drive_clock_once(&group).await.is_empty(), "seed {seed}");
    assert_eq!(
        group.node(next).propose(tick(base, 1)).await,
        Ok(Applied::Rejected(ErrorCode::InvalidRequest).into())
    );
    assert_eq!(durable_clock(group.node(next)).await.at, base);
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn learner_refuses_what_needs_a_voter_before_forwarding() {
    use canaveral_domain::{Actor, Applied, ErrorCode, NodeActor};
    let seed = 36;
    let group = Group::start_members(seed, 3, 2, GateMode::Test).await;
    group.converge(0).await;
    let index = 2;
    let learner = group.node(index);
    let before = group.node(0).health().await.unwrap().last_applied;
    // Every replica holds the verifiers, so a learner never forwards a
    // client credential or control authority; it names the remedy.
    for (label, command) in [("session", edit(1)), ("sign-in", sign_in_command(44))] {
        assert_eq!(
            learner.propose(command).await,
            Ok(Applied::Rejected(ErrorCode::VoterRequired).into()),
            "seed {seed}: {label} from a learner"
        );
    }
    assert_eq!(
        group.node(0).health().await.unwrap().last_applied,
        before,
        "seed {seed}: a learner forwarded a refused write"
    );
    // It still forwards what its own node does, which the domain decides.
    let own = NodeActor {
        node_id: group.id(index),
        incarnation: 1,
    };
    let outcome = learner
        .propose(report(Actor::Node(own), own, 7_200))
        .await
        .unwrap();
    assert_ne!(
        outcome,
        Applied::Rejected(ErrorCode::VoterRequired).into(),
        "seed {seed}: own report"
    );
    assert_ne!(group.node(0).health().await.unwrap().last_applied, before);
    // A voter forwards the same session command.
    assert!(
        matches!(
            group.node(1).propose(edit(1)).await,
            Ok(Outcome::V1(Applied::Resource(_)))
        ),
        "seed {seed}: a voter's session command"
    );
    group.converge(0).await;
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn learner_transport_admits_only_its_own_proposals() {
    use canaveral_domain::{Cursor, Scope, StoreError, WatchGrant, WatchScope};
    let group = Group::start_members(38, 3, 2, GateMode::Test).await;
    let leader = group.node(0);
    let learner = group.node(2);
    let lane = leader.replication.as_ref().unwrap();
    let from = group.identities[2];
    let vote = Vote::new_committed(900, from.node_id);
    let snapshot = snapshot::build(&leader.database).await.unwrap();
    let size = snapshot.snapshot.metadata().unwrap().len();
    let before = leader.health().await.unwrap().last_applied;
    for (name, request) in [
        (
            "pre-vote",
            Request::Vote {
                request: VoteRequest {
                    vote: Vote::new(900, from.node_id),
                    last_log_id: snapshot.meta.last_log_id,
                    leadership_transfer_from: None,
                },
                pre_vote: true,
            },
        ),
        (
            "vote",
            Request::Vote {
                request: VoteRequest {
                    vote: Vote::new(900, from.node_id),
                    last_log_id: snapshot.meta.last_log_id,
                    leadership_transfer_from: None,
                },
                pre_vote: false,
            },
        ),
        (
            "append",
            Request::Append(
                AppendEntriesRequest {
                    vote,
                    prev_log_id: snapshot.meta.last_log_id,
                    entries: Vec::new(),
                    leader_commit: snapshot.meta.last_log_id,
                },
                false,
            ),
        ),
        ("barrier", Request::Barrier),
        ("progress", Request::Progress),
        (
            "snapshot begin",
            Request::SnapshotBegin {
                vote,
                meta: snapshot.meta,
                size,
                admit_learner: false,
            },
        ),
        (
            "snapshot chunk",
            Request::SnapshotChunk {
                offset: 0,
                bytes: vec![0],
            },
        ),
        ("snapshot finish", Request::SnapshotFinish),
    ] {
        let result = lane.dispatch(from, request, &mut None).await;
        assert!(
            matches!(result, Err(error) if error.kind() == io::ErrorKind::PermissionDenied),
            "{name}"
        );
    }
    assert_eq!(leader.health().await.unwrap().last_applied, before);
    let query = canaveral_domain::Query {
        actor: canaveral_domain::Actor::Anonymous,
        at: 10,
        kind: canaveral_domain::QueryKind::Get(canaveral_domain::Subject::Installation),
    };
    assert!(matches!(
        learner.read(query.clone()).await,
        Err(StoreError::Unavailable)
    ));
    assert!(matches!(
        learner
            .changes(
                Scope {
                    actor: query.actor,
                    at: 10,
                    watch: WatchScope::Installation,
                    limit: 1,
                    grant: WatchGrant {
                        membership_revision: Cursor(0),
                        scope_revision: Cursor(0),
                        organisation_revision: Cursor(0)
                    },
                },
                Cursor(0)
            )
            .await,
        Err(StoreError::Unavailable)
    ));
    assert_eq!(learner.barrier().await, Err(StoreError::Unavailable));
    // A learner reports its replica's membership, but changes none.
    let revision = leader.view().await.unwrap().committed.revision.unwrap();
    let leader_view = leader.view().await.unwrap();
    let learner_view = learner.view().await.unwrap();
    assert_eq!(learner_view.epoch, leader_view.epoch);
    assert_eq!(learner_view.committed, leader_view.committed);
    assert_eq!(learner_view.effective, leader_view.effective);
    assert_eq!(learner_view.pending, leader_view.pending);
    assert_eq!(learner_view.pending_intent, leader_view.pending_intent);
    assert!(learner_view.progress.contains_key(&from.node_id));
    let extra = Peer {
        identity: PeerIdentity {
            node_id: Uuid::from_u128(909),
            ..from
        },
        addresses: vec![],
    };
    assert_eq!(
        learner.add_learner(extra, revision).await,
        Err(MembershipError::Unavailable)
    );
    let voters = BTreeSet::from([group.id(0), group.id(1)]);
    assert_eq!(
        learner.transition(vec![voters], revision).await,
        Err(MembershipError::Unavailable)
    );
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn joint_leader_in_only_one_set_cannot_serve_clients() {
    use canaveral_domain::{Applied, ErrorCode, StoreError};
    let mut group = Group::start(39, 3).await;
    let leader = group.node(0);
    let lane = leader.replication.as_ref().unwrap();
    let revision = leader.view().await.unwrap().committed.revision.unwrap();
    let target = BTreeSet::from([group.id(1), group.id(2)]);
    group.gates[0]
        .postpone_uniform
        .store(true, Ordering::Release);
    let Err(MembershipError::Interrupted(joint)) =
        leader.transition(vec![target.clone()], revision).await
    else {
        panic!("the final configuration should defer");
    };

    let (committed, effective) = lane
        .node()
        .unwrap()
        .with_raft_state(|state| {
            let (committed, effective) = memberships(state);
            assert!(state.server_state.is_leader());
            assert_eq!(committed.get_joint_config().len(), 2);
            (*committed.log_id(), *effective.log_id())
        })
        .await
        .unwrap();
    assert_eq!(committed, effective);
    assert_eq!(
        committed.map(membership::Revision::from_log_id),
        Some(joint)
    );
    group.applied(1, joint.index).await;

    assert_eq!(
        leader.propose(edit(1)).await,
        Ok(Applied::Rejected(ErrorCode::VoterRequired).into())
    );
    assert_eq!(leader.barrier().await, Err(StoreError::Unavailable));
    assert!(lane
        .dispatch(group.identities[1], Request::Barrier, &mut None)
        .await
        .is_err());
    let other = group.node(1).replication.as_ref().unwrap();
    assert!(matches!(
        other.dispatch(group.identities[0], Request::Barrier, &mut None).await,
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied
    ));
    // The write path itself refuses a leader without voter authority before
    // the gate or the write queue sees the command, whether the command is
    // local or forwarded by a voter of both sets.
    group.gates[0].saw_command.store(false, Ordering::Release);
    for (label, result) in [
        ("local", lane.write_local(edit(1)).await.map(drop)),
        (
            "forwarded",
            lane.dispatch(group.identities[1], Request::Propose(edit(1)), &mut None)
                .await
                .map(drop),
        ),
    ] {
        assert_eq!(
            result.err().map(|error| error.to_string()).as_deref(),
            Some(REFUSED),
            "{label}"
        );
    }
    assert!(!group.gates[0].saw_command.load(Ordering::Acquire));

    group.gates[0]
        .postpone_uniform
        .store(false, Ordering::Release);
    let rev = leader.transition(vec![target], joint).await.unwrap();
    group.applied(1, rev.index).await;
    group.applied(2, rev.index).await;
    group.stop(0).await;
    let leader = group.leader(0).await;
    assert!(matches!(
        group.node(leader).propose(edit(1)).await,
        Ok(Outcome::V1(Applied::Resource(_)))
    ));
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn idle_learner_receives_only_paced_heartbeats() {
    let group = Group::start_members(37, 3, 2, GateMode::Test).await;
    group.converge(0).await;
    let gate = &group.gates[2];
    // Let the membership/commit traffic settle before sampling the idle link.
    tokio::time::sleep(HEARTBEAT * 3).await;
    let before = gate.empty_appends.load(Ordering::Acquire);
    let start = tokio::time::Instant::now();
    tokio::time::sleep(HEARTBEAT * 10).await;
    let count = gate.empty_appends.load(Ordering::Acquire) - before;
    let elapsed = start.elapsed();
    let budget = elapsed.as_millis() / HEARTBEAT.as_millis() + 1;
    eprintln!("{count} learner heartbeats in {elapsed:?}");
    assert!(
        count > 0 && count as u128 <= budget,
        "{count} heartbeats exceeds {budget}"
    );
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn learner_has_own_node_operations() {
    let group = Group::start_members(40, 3, 2, GateMode::Test).await;
    let learner = group.node(2);
    let leader = group.node(0);
    let marker = group.marker(2);
    assert_eq!(learner.marker(), marker);
    assert_eq!(learner.identity().node_id, marker.node_id);
    assert_eq!(learner.identity().installation_id, marker.installation_id);
    let limits = SnapshotLimits {
        total_bytes: 4096,
        frame_bytes: 2048,
    };
    learner.set_snapshot_limits(limits);
    assert_eq!(learner.snapshot_limits(), limits);
    assert_ne!(leader.snapshot_limits(), limits);
    assert_eq!(
        learner.health().await.unwrap().snapshot_install_limit_bytes,
        4096
    );
    assert!(!learner.gate_faulted());
    learner
        .update_gate_state(|state| state.put("learner", b"local"))
        .await
        .unwrap();
    assert_eq!(
        leader
            .update_gate_state(|state| state.get("learner"))
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        learner
            .update_gate_state(|state| state.get("learner"))
            .await
            .unwrap(),
        Some(b"local".to_vec())
    );

    let lane = leader.replication.as_ref().unwrap();
    let vote = lane
        .node()
        .unwrap()
        .with_raft_state(|state| *state.vote_ref())
        .await
        .unwrap();
    assert!(lane
        .admits_learner(group.identities[2], vote)
        .await
        .unwrap());
    assert!(!lane
        .admits_learner(
            PeerIdentity {
                incarnation: 2,
                ..group.identities[2]
            },
            vote
        )
        .await
        .unwrap());
    assert!(!lane
        .admits_learner(group.identities[2], Vote::new_committed(900, group.id(0)))
        .await
        .unwrap());
    let revision = leader.view().await.unwrap().committed.revision.unwrap();
    let promoted = leader
        .transition(
            vec![BTreeSet::from([group.id(0), group.id(1), group.id(2)])],
            revision,
        )
        .await
        .unwrap();
    group.applied(2, promoted.index).await;
    assert!(!lane
        .admits_learner(group.identities[2], vote)
        .await
        .unwrap());
    assert!(learner.view().await.is_ok());
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn replicated_start_checks_provisioning() {
    let mut group = Group::start(41, 3).await;
    let marker = group.marker(0);
    let path = group.path(0);
    group.stop(0).await;
    let new_network = MemoryNetwork::new(1, Arc::new(TokioClock));
    let mismatched = new_network
        .attach(PeerIdentity {
            node_id: Uuid::from_u128(900),
            ..group.identities[0]
        })
        .unwrap();
    let fresh = tempfile::tempdir().unwrap();
    let staged = fresh.path().join("store.db");
    assert!(matches!(
        SqliteStore::create_replicated(
            &staged,
            OpenOptions {
                installation_id: Some(marker.installation_id),
                node_id: Some(marker.node_id),
            },
            ReplicationOptions::new(mismatched.clone())
        )
        .await,
        Err(crate::OpenError::RaftStartup)
    ));
    assert!(matches!(
        SqliteStore::open_replicated(&path, marker, ReplicationOptions::new(mismatched)).await,
        Err(crate::OpenError::RaftStartup)
    ));
    let wrong = new_network
        .attach(PeerIdentity {
            incarnation: 2,
            ..group.identities[0]
        })
        .unwrap();
    assert!(matches!(
        SqliteStore::open_replicated(&path, marker, ReplicationOptions::new(wrong.clone())).await,
        Err(crate::OpenError::RaftStartup)
    ));
    assert!(matches!(
        SqliteStore::create_replicated_learner(&staged, marker, ReplicationOptions::new(wrong))
            .await,
        Err(crate::OpenError::RaftStartup)
    ));
    group.close().await;
}

#[test]
fn local_entries_keep_the_bare_command_encoding() {
    let command = edit(1);
    let local = serde_json::to_value(Prepared::local(command.clone())).unwrap();
    assert_eq!(local, serde_json::to_value(&command).unwrap());
    let decoded: Prepared = serde_json::from_value(local).unwrap();
    assert!(
        matches!(decoded, Prepared::Command { command: decoded, forwarded_by } if *decoded == command && forwarded_by.is_none())
    );
    let peer = PeerIdentity {
        installation_id: Uuid::from_u128(1),
        node_id: Uuid::from_u128(2),
        incarnation: 3,
        epoch: 1,
    };
    let forwarded = serde_json::to_vec(&Prepared::Command {
        command: Box::new(command.clone()),
        forwarded_by: Some(peer),
    })
    .unwrap();
    let decoded: Prepared = serde_json::from_slice(&forwarded).unwrap();
    assert!(
        matches!(decoded, Prepared::Command { command: decoded, forwarded_by } if *decoded == command && forwarded_by == Some(peer))
    );
}

#[tokio::test(start_paused = true)]
async fn peer_cannot_propose_node_authority_for_another_node() {
    use canaveral_domain::{Actor, Applied, NodeActor};
    let seed = 30;
    let group = Group::start(seed, 3).await;
    group.converge(0).await;
    let leader = group.node(0);
    let lane = leader.replication.as_ref().unwrap();
    // Initialise created the leader's node record; the members have none.
    let owner = NodeActor {
        node_id: group.id(0),
        incarnation: 1,
    };
    let member = NodeActor {
        node_id: group.id(1),
        incarnation: 1,
    };
    let sender = group.identities[1];
    let before = leader.health().await.unwrap().last_applied;
    // The domain accepts the forged report for another replication member;
    // the peer check must refuse it, and internal authority for another
    // node, before it is proposed.
    let initialise = crate::tests::initialise(leader.identity());
    // A previous incarnation of the sender's own node is not the sender.
    let stale = NodeActor {
        incarnation: 2,
        ..member
    };
    for (label, command) in [
        ("node actor", report(Actor::Node(owner), owner, 7_000)),
        ("internal actor", report(Actor::Internal, owner, 7_001)),
        ("initialise", initialise),
        (
            "other incarnation",
            report(Actor::Node(stale), stale, 7_005),
        ),
        ("assign as other incarnation", golden_for("assign", stale)),
        (
            "unassign as other incarnation",
            golden_for("unassign", stale),
        ),
        (
            "placement hold as other incarnation",
            golden_for("set_placement_hold", stale),
        ),
    ] {
        let result = lane
            .dispatch(sender, Request::Propose(command), &mut None)
            .await;
        assert_eq!(
            result.err().map(|error| error.to_string()).as_deref(),
            Some(REFUSED),
            "seed {seed}: {label}"
        );
    }
    assert_eq!(
        leader.health().await.unwrap().last_applied,
        before,
        "seed {seed}: a refused proposal reached the log"
    );
    // The member's own report is admitted and the domain decides it.
    let own = lane
        .dispatch(
            sender,
            Request::Propose(report(Actor::Node(member), member, 7_002)),
            &mut None,
        )
        .await;
    assert!(
        matches!(
            own,
            Ok(Response::Outcome(Outcome::V1(Applied::Rejected(_))))
        ),
        "seed {seed}: own report"
    );
    // So is a report relayed for a node outside the replication membership,
    // which a control node authenticates over mutual TLS.
    let worker = NodeActor {
        node_id: Uuid::from_u128(77),
        incarnation: 1,
    };
    let relayed = lane
        .dispatch(
            sender,
            Request::Propose(report(Actor::Node(worker), worker, 7_004)),
            &mut None,
        )
        .await;
    assert!(
        matches!(
            relayed,
            Ok(Response::Outcome(Outcome::V1(Applied::Rejected(_))))
        ),
        "seed {seed}: relayed member report"
    );
    // The leader's daemon may still report for itself.
    assert!(matches!(
        leader
            .propose(report(Actor::Node(owner), owner, 7_003))
            .await,
        Ok(Outcome::V1(Applied::Resource(_)))
    ));
    group.close().await;
}

#[tokio::test]
async fn replication_bounds_frames_appends_commands_and_peers() {
    let network = MemoryNetwork::new(197, Arc::new(TokioClock));
    let identity = |node| PeerIdentity {
        node_id: Uuid::from_u128(node),
        installation_id: Uuid::from_u128(197),
        epoch: 1,
        incarnation: 1,
    };
    let mut peers = Vec::new();
    for node in 1..=MAX_PEERS as u128 {
        peers.push(network.attach(identity(node)).unwrap());
    }
    assert!(network.attach(identity(MAX_PEERS as u128 + 1)).is_err());
    let from = peers[0].identity();
    let to = peers[1].identity();
    let frame = wire::Envelope::encode_request(1, from, to, Request::Progress).unwrap();
    let mut oversized = frame;
    oversized.resize(MAX_FRAME_BYTES + 1, 0);
    assert!(wire::Envelope::parse(&oversized).is_err());

    let vote = Vote::new_committed(1, from.node_id);
    let mut command = edit(1);
    let Command::V2(prepared) = &mut command;
    prepared.mutation = canaveral_domain::Mutation::EditInstallation {
        name: "x".repeat(MAX_COMMAND_BYTES),
    };
    assert!(!bounded_command(&command));
    let mut entry = crate::raft::Entry {
        log_id: crate::raft::LogId::new(vote.leader_id().to_committed(), 0),
        payload: crate::raft::Payload::Normal(Prepared::local(command)),
    };
    let encode_append = |entry: crate::raft::Entry, n| {
        wire::Envelope::encode_request(
            1,
            from,
            to,
            Request::Append(
                AppendEntriesRequest {
                    vote,
                    prev_log_id: None,
                    entries: vec![entry; n],
                    leader_commit: None,
                },
                false,
            ),
        )
    };
    assert!(encode_append(entry.clone(), 1).is_ok());
    assert!(encode_append(entry.clone(), 4).is_err());
    entry.payload = crate::raft::Payload::Blank;
    assert!(encode_append(entry.clone(), MAX_APPEND_ENTRIES).is_ok());
    assert!(encode_append(entry, MAX_APPEND_ENTRIES + 1).is_err());
}

async fn write_inventory(
    store: &SqliteStore,
    node_id: Uuid,
    count: u64,
    size: usize,
    base: u64,
    seed: u64,
) {
    use canaveral_domain::{
        Actor, Applied, CommandV2, HostPlatform, Mutation, NodeActor, NodeInventory, Resource,
    };
    // Initialise creates the first node at incarnation 1, and a node may
    // report only its own inventory.
    let node = NodeActor {
        node_id,
        incarnation: 1,
    };
    let label = (size > 0).then(|| "x".repeat(size));
    for seq in 1..=count {
        let reported_at = base + seq;
        let command = Command::V2(CommandV2 {
            actor: Actor::Node(node),
            at: 10,
            operation: None,
            if_match: None,
            mutation: Mutation::ReportInventory {
                node_id,
                incarnation: node.incarnation,
                inventory: NodeInventory {
                    platform: HostPlatform::Linux,
                    architecture: "aarch64".into(),
                    logical_cpus: 1,
                    memory_bytes: 4096,
                    gpu_memory_bytes: None,
                    reported_at,
                    disk: None,
                    os_name: label.clone(),
                    os_version: None,
                    virtualisation: None,
                    health: None,
                },
            },
        });
        assert!(
            matches!(
                store.propose(command).await,
                Ok(Outcome::V1(Applied::Resource(Resource::Node(_))))
            ),
            "seed {seed}: inventory write {seq}"
        );
    }
}

#[tokio::test]
#[ignore = "local durable replication measurement"]
async fn measure_three_memory_nodes() {
    let seed = 91;
    for (mode, label) in [
        (GateMode::Default, "default"),
        (GateMode::ObserveAllow, "durable allow"),
    ] {
        let mut group = Group::start_with_gate(seed, 3, mode).await;
        let start = std::time::Instant::now();
        write_inventory(group.node(0), group.id(0), 1_000, 0, 20, seed).await;
        let index = group.node(0).health().await.unwrap().last_applied.unwrap();
        group.applied(1, index).await;
        group.applied(2, index).await;
        println!(
            "seed {seed}: {label}: 1000 writes to three memory replicas {:?}",
            start.elapsed()
        );
        let election = std::time::Instant::now();
        group.stop(0).await;
        let leader = group.leader(0).await;
        println!(
            "seed {seed}: {label}: memory re-election {:?}",
            election.elapsed()
        );
        group.restart(0).await;
        group.converge(leader).await;
        group.close().await;
    }
}

#[tokio::test(start_paused = true)]
async fn authenticated_leader_is_gated_and_failed_preflight_cannot_change_vote() {
    let seed = 28;
    let group = Group::start(seed, 3).await;
    group
        .node(0)
        .propose(edit(1))
        .await
        .expect("seed 28: fixture command");
    let gate = &group.gates[1];
    let follower = group.node(1);
    let source = group.identities[0];
    let lane = follower.replication.as_ref().unwrap();
    let node = lane.node().unwrap();
    let original = node
        .with_raft_state(|state| *state.vote_ref())
        .await
        .unwrap();
    let mut incoming = None;
    gate.refuse_votes.store(true, Ordering::Release);
    let candidate = VoteRequest {
        vote: Vote::new(900, source.node_id),
        last_log_id: None,
        leadership_transfer_from: None,
    };
    for pre_vote in [true, false] {
        let reply = lane
            .dispatch(
                source,
                Request::Vote {
                    request: candidate.clone(),
                    pre_vote,
                },
                &mut incoming,
            )
            .await;
        assert!(matches!(reply, Ok(Response::Deferred)), "seed {seed}");
    }
    let previous = follower
        .database
        .run(|handle| Ok(crate::raft::durable_tail(&handle.connection)?.unwrap()))
        .await
        .unwrap();
    gate.saw_command.store(false, Ordering::Release);
    gate.refuse_appends.store(true, Ordering::Release);
    let vote = Vote::new_committed(900, source.node_id);
    let append = AppendEntriesRequest {
        vote,
        prev_log_id: Some(previous),
        entries: vec![crate::raft::Entry {
            log_id: crate::raft::LogId::new(vote.leader_id().to_committed(), previous.index + 1),
            payload: crate::raft::Payload::Normal(Prepared::local(edit(2))),
        }],
        leader_commit: None,
    };
    let reply = lane
        .dispatch(source, Request::Append(append, false), &mut incoming)
        .await;
    assert!(matches!(reply, Ok(Response::Deferred)), "seed {seed}");
    assert!(
        gate.saw_command.load(Ordering::Acquire),
        "seed {seed}: gate did not see append entries"
    );
    gate.refuse_appends.store(false, Ordering::Release);
    let image = snapshot::build(&group.node(0).database).await.unwrap();
    let too_large = Request::SnapshotBegin {
        vote,
        meta: image.meta.clone(),
        size: SnapshotLimits::default().total_bytes + 1,
        admit_learner: false,
    };
    assert!(
        lane.dispatch(source, too_large, &mut incoming)
            .await
            .is_err(),
        "seed {seed}: accepted excessive total"
    );
    assert!(
        incoming.is_none(),
        "seed {seed}: excessive total opened a receive file"
    );
    let start = Request::SnapshotBegin {
        vote,
        meta: image.meta,
        size: 8,
        admit_learner: false,
    };
    assert!(
        lane.dispatch(source, start, &mut incoming).await.is_ok(),
        "seed {seed}"
    );
    let bogus = Request::SnapshotChunk {
        offset: 0,
        bytes: b"bad file".to_vec(),
    };
    assert!(
        lane.dispatch(source, bogus, &mut incoming).await.is_ok(),
        "seed {seed}"
    );
    assert!(
        lane.dispatch(source, Request::SnapshotFinish, &mut incoming)
            .await
            .is_err(),
        "seed {seed}: malformed snapshot reached Raft"
    );
    assert_eq!(
        node.with_raft_state(|state| *state.vote_ref())
            .await
            .unwrap(),
        original,
        "seed {seed}: rejected RPC advanced vote"
    );

    gate.refuse_appends.store(false, Ordering::Release);
    gate.refuse_votes.store(false, Ordering::Release);
    group.converge(0).await;
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn durable_hold_defers_duplicate_vote() {
    let group = Group::start(191, 3).await;
    let from = group.identities[0];
    let follower = group.node(1);
    let lane = follower.replication.as_ref().unwrap();
    let last = group
        .node(0)
        .database
        .run(|handle| crate::raft::durable_tail(&handle.connection))
        .await
        .unwrap();
    let request = VoteRequest {
        vote: Vote::new(900, from.node_id),
        last_log_id: last,
        leadership_transfer_from: None,
    };
    for held in [false, true, false] {
        follower
            .update_gate_state(move |state| {
                if held {
                    state.put("hold-kind", b"vote")
                } else {
                    state.remove("hold-kind")
                }
            })
            .await
            .unwrap();
        let result = lane
            .dispatch(
                from,
                Request::Vote {
                    request: request.clone(),
                    pre_vote: false,
                },
                &mut None,
            )
            .await
            .unwrap();
        if held {
            assert!(matches!(result, Response::Deferred));
        } else {
            assert!(matches!(result, Response::Vote(reply) if reply.is_granted_to(&request.vote)));
        }
    }
    assert!(follower.health().await.unwrap().raft_running);
    follower
        .update_gate_state(|state| state.put("hold-kind", b"vote"))
        .await
        .unwrap();
    for pre_vote in [false, true] {
        let result = lane
            .dispatch(
                from,
                Request::Vote {
                    request: VoteRequest {
                        vote: Vote::new(899, from.node_id),
                        ..request.clone()
                    },
                    pre_vote,
                },
                &mut None,
            )
            .await
            .unwrap();
        assert!(matches!(result, Response::Vote(reply)
            if reply.vote == request.vote && !reply.vote_granted && reply.last_log_id.is_none()));
    }
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn durable_hold_defers_already_covered_snapshot_at_finish() {
    use std::io::Read;
    let group = Group::start(192, 3).await;
    let from = group.identities[0];
    let leader = group.node(0);
    let follower = group.node(1);
    let lane = follower.replication.as_ref().unwrap();
    let vote = leader
        .raft
        .with_raft_state(|state| *state.vote_ref())
        .await
        .unwrap();
    let mut image = snapshot::build(&leader.database).await.unwrap();
    let position = image.meta.last_log_id.unwrap().index;
    group.applied(1, position).await;
    let mut bytes = Vec::new();
    image.snapshot.read_to_end(&mut bytes).unwrap();
    assert!(snapshot::current(&follower.database)
        .await
        .unwrap()
        .is_none());
    for held_at_finish in [true, false] {
        let mut incoming = None;
        assert!(matches!(
            lane.dispatch(
                from,
                Request::SnapshotBegin {
                    vote,
                    meta: image.meta.clone(),
                    size: bytes.len() as u64,
                    admit_learner: false,
                },
                &mut incoming
            )
            .await
            .unwrap(),
            Response::Unit
        ));
        for (index, chunk) in bytes.chunks(SNAPSHOT_CHUNK).enumerate() {
            assert!(matches!(
                lane.dispatch(
                    from,
                    Request::SnapshotChunk {
                        offset: (index * SNAPSHOT_CHUNK) as u64,
                        bytes: chunk.to_vec(),
                    },
                    &mut incoming
                )
                .await
                .unwrap(),
                Response::Unit
            ));
        }
        if held_at_finish {
            follower
                .update_gate_state(|state| state.put("hold-kind", b"snapshot"))
                .await
                .unwrap();
        }
        let result = lane
            .dispatch(from, Request::SnapshotFinish, &mut incoming)
            .await
            .unwrap();
        if held_at_finish {
            assert!(matches!(result, Response::Deferred));
            follower
                .update_gate_state(|state| state.remove("hold-kind"))
                .await
                .unwrap();
        } else {
            assert!(matches!(result, Response::Snapshot(_)));
        }
        assert!(snapshot::current(&follower.database)
            .await
            .unwrap()
            .is_none());
    }
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn local_durable_hold_refuses_before_append_and_allows_other_writes() {
    let group = Group::start(201, 3).await;
    let leader = group.node(0);
    let prior = leader.health().await.unwrap().last_applied;
    leader
        .update_gate_state(|state| state.put("hold-edit", b"Installation edit 1"))
        .await
        .unwrap();
    assert_eq!(leader.propose(edit(1)).await, Err(StoreError::Unavailable));
    let revision = leader.view().await.unwrap().committed.revision.unwrap();
    let learner = Peer {
        identity: PeerIdentity {
            node_id: Uuid::from_u128(99),
            ..group.identities[0]
        },
        addresses: Vec::new(),
    };
    leader
        .update_gate_state(|state| state.put("hold-membership", b"yes"))
        .await
        .unwrap();
    assert_eq!(
        leader.add_learner(learner.clone(), revision).await,
        Err(MembershipError::Unavailable)
    );
    assert_eq!(
        leader.view().await.unwrap().effective.revision,
        Some(revision)
    );
    assert_eq!(leader.health().await.unwrap().last_applied, prior);
    assert!(leader.health().await.unwrap().raft_running);
    assert!(!leader.gate_faulted());
    write_inventory(leader, group.id(0), 1, 0, 100, 201).await;
    leader
        .update_gate_state(|state| {
            state.remove("hold-membership")?;
            state.remove("hold-edit")
        })
        .await
        .unwrap();
    leader.propose(edit(1)).await.unwrap();
    leader.add_learner(learner, revision).await.unwrap();
    group.converge(0).await;
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn inconsistent_gate_fails_closed_and_recovers_on_restart() {
    let mut group = Group::start(202, 3).await;
    let leader = group.node(0);
    let acknowledged = leader.propose(edit(1)).await.unwrap();
    let index = leader.health().await.unwrap().last_applied.unwrap();
    group.applied(1, index).await;
    group.applied(2, index).await;
    group.gates[0].disagree.store(2, Ordering::Release);
    assert_eq!(leader.propose(edit(2)).await, Err(StoreError::Unavailable));
    leader
        .raft
        .wait(Some(TEST_TIMEOUT))
        .metrics(
            |metrics| metrics.running_state.is_err() || metrics.state == ServerState::Shutdown,
            "gate mismatch stops Raft",
        )
        .await
        .unwrap();
    assert!(leader.gate_faulted());
    assert_eq!(leader.health().await.unwrap().last_applied, Some(index));
    let _ = group.nodes[0].take().unwrap().shutdown().await;
    group.restart(0).await;
    assert!(!group.node(0).gate_faulted());
    let new_leader = group.leader(usize::MAX).await;
    assert_eq!(
        group.node(new_leader).propose(edit(1)).await.unwrap(),
        acknowledged
    );
    group.node(new_leader).propose(edit(2)).await.unwrap();
    group.converge(new_leader).await;
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn suffix_deferral_keeps_matching_prefix_and_other_quorum_progressing() {
    suffix_deferral_round(false).await;
}

#[tokio::test(start_paused = true)]
async fn suffix_deferral_stalls_quorum_until_released() {
    suffix_deferral_round(true).await;
}

async fn suffix_deferral_round(needs_held_vote: bool) {
    let group = Group::start(193 + u64::from(needs_held_vote), 3).await;
    {
        let leader = group.node(0);
        let follower = group.node(1);
        let gate = &group.gates[1];
        let prefix = leader.health().await.unwrap().last_applied.unwrap();
        group.applied(1, prefix).await;
        group.applied(2, prefix).await;
        let held = prefix + 2;
        follower
            .update_gate_state(move |state| state.put("hold-suffix", &held.to_be_bytes()))
            .await
            .unwrap();
        let first = leader.propose(edit(1)).await.unwrap();
        group.applied(1, held - 1).await;
        group.applied(2, held - 1).await;
        leader
            .raft
            .wait(Some(TEST_TIMEOUT))
            .replication(group.id(1), Some(held - 1), 0)
            .await
            .unwrap();
        if needs_held_vote {
            for other in [0, 1] {
                group.network.cut(group.id(other), group.id(2), true);
                group.network.cut(group.id(2), group.id(other), true);
            }
        }

        let mut proposal = std::pin::pin!(leader.propose(edit(2)));
        let mut committed = None;
        let mut held_attempt = std::pin::pin!(async {
            tokio::time::timeout(TEST_TIMEOUT, gate.deferred_suffix.notified())
                .await
                .unwrap();
            let mut prefix = gate.prefix_ack.subscribe();
            let at_refusal = *prefix.borrow_and_update();
            tokio::time::timeout(TEST_TIMEOUT, prefix.wait_for(|count| *count > at_refusal))
                .await
                .unwrap()
                .unwrap();
        });
        tokio::select! {
            result = &mut proposal => {
                assert!(!needs_held_vote, "proposal committed without the required voter");
                committed = Some(result.unwrap());
                held_attempt.await;
            }
            () = &mut held_attempt => {}
        }
        let durable_tail = follower
            .database
            .run(|handle| crate::raft::durable_tail(&handle.connection))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(durable_tail.index, held - 1);
        let metrics = leader.raft.metrics();
        let matched = metrics
            .borrow_watched()
            .replication
            .as_ref()
            .unwrap()
            .get(&group.id(1))
            .copied()
            .flatten()
            .unwrap();
        assert_eq!(matched.index, held - 1);
        assert!(follower.health().await.unwrap().raft_running);
        if needs_held_vote {
            assert_eq!(leader.health().await.unwrap().last_applied, Some(held - 1));
        } else if committed.is_none() {
            committed = Some((&mut proposal).await.unwrap());
        }
        follower
            .update_gate_state(|state| state.remove("hold-suffix"))
            .await
            .unwrap();
        let committed = match committed {
            Some(outcome) => outcome,
            None => proposal.await.unwrap(),
        };
        if needs_held_vote {
            for other in [0, 1] {
                group.network.cut(group.id(other), group.id(2), false);
                group.network.cut(group.id(2), group.id(other), false);
            }
        }
        assert_eq!(leader.propose(edit(1)).await.unwrap(), first);
        assert_eq!(leader.propose(edit(2)).await.unwrap(), committed);
        group.converge(0).await;
    }
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn every_durable_gate_change_is_observed_once_after_commit() {
    use openraft::storage::RaftLogStorage;
    let group = Group::start(195, 3).await;
    let leader = group.node(0);
    let follower = group.node(1);
    let gate = group.gates[1].clone();
    let lane = follower.replication.as_ref().unwrap();
    // Close only this follower's network sessions. Drive the one observed
    // append explicitly so background heartbeats do not contribute callbacks.
    lane.sessions.stop();
    let previous = follower
        .database
        .run(|handle| crate::raft::durable_tail(&handle.connection))
        .await
        .unwrap();
    let observer = gate.clone();
    let path = group.path(1);
    follower
        .update_gate_state(move |_| {
            *observer.observe.lock().unwrap() = Some(path);
            Ok(())
        })
        .await
        .unwrap();
    leader.propose(edit(1)).await.unwrap();
    let image = snapshot::build(&leader.database).await.unwrap();
    let position = image.meta.last_log_id.unwrap();
    let mut backend = crate::raft::Backend(follower.database.clone());
    let vote = backend.read_vote().await.unwrap().unwrap();
    backend.save_vote(&vote).await.unwrap();
    let mut source = crate::raft::Backend(leader.database.clone());
    let entries = source
        .try_get_log_entries(position.index..=position.index)
        .await
        .unwrap();
    assert_eq!(entries.len(), 1);
    assert!(
        matches!(lane.dispatch(group.identities[0], Request::Append(AppendEntriesRequest {
        vote, prev_log_id: previous, entries, leader_commit: Some(position),
    }, false), &mut None).await.unwrap(), Response::Append(Ok(Some(id)), _) if id == position)
    );
    group.applied(1, position.index).await;
    backend.truncate_after(Some(position)).await.unwrap();
    snapshot::install(&follower.database, image.meta, image.snapshot)
        .await
        .unwrap();
    backend.purge(position).await.unwrap();
    backend.purge(position).await.unwrap();
    assert_eq!(*gate.observations.lock().unwrap(), [1; 6]);
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn local_campaign_can_defer_bootstrap() {
    let seed = 29;
    let clock = Arc::new(TokioClock);
    let network = MemoryNetwork::new(seed, clock);
    let identity = PeerIdentity {
        installation_id: Uuid::from_u128(29),
        node_id: Uuid::from_u128(30),
        incarnation: 1,
        epoch: 1,
    };
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("store.db");
    let transport = network.attach(identity).unwrap();
    let mut options = ReplicationOptions::new(transport.clone());
    let gate = Arc::new(TestGate::default());
    gate.postpone_campaign.store(true, Ordering::Release);
    options.gate = gate;
    assert_eq!(
        SqliteStore::create_replicated(&db, OpenOptions::default(), options)
            .await
            .err(),
        Some(crate::OpenError::RaftStartup),
        "seed {seed}"
    );
    let marker = StoreMarker {
        installation_id: identity.installation_id,
        node_id: identity.node_id,
        epoch: identity.epoch,
    };
    assert_eq!(
        SqliteStore::open(&db, marker).await.err(),
        Some(crate::OpenError::StoreModeMismatch),
        "seed {seed}: pending replica accepted standalone startup"
    );
    assert_eq!(
        SqliteStore::create(&db, OpenOptions::default()).await.err(),
        Some(crate::OpenError::StoreModeMismatch),
        "seed {seed}: pending replica accepted standalone bootstrap"
    );
    assert_eq!(
        SqliteStore::open_replicated(&db, marker, ReplicationOptions::new(transport.clone()))
            .await
            .err(),
        Some(crate::OpenError::BootstrapPending),
        "seed {seed}: denied candidacy still initialized membership"
    );
    let store = SqliteStore::create_replicated(
        &db,
        OpenOptions::default(),
        ReplicationOptions::new(transport),
    )
    .await
    .unwrap();
    assert_eq!(
        store.marker(),
        marker,
        "seed {seed}: resumed bootstrap identity"
    );
    store.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn stale_voter_cannot_elect_with_a_wiped_incarnation() {
    let seed = 173;
    eprintln!("seed {seed}: stale voter and wiped history");
    let mut group = Group::start(seed, 3).await;
    group.network.cut(group.id(0), group.id(2), true);
    let acknowledged = group
        .node(0)
        .propose(edit(1))
        .await
        .expect("seed 173: commit with nodes 0 and 1");
    let index = group.node(0).health().await.unwrap().last_applied.unwrap();
    group.applied(1, index).await;
    assert!(
        group.node(2).health().await.unwrap().last_applied < Some(index),
        "seed {seed}: node 2 is stale"
    );
    group.stop(1).await;
    let old = group.path(1);
    let durable = old.parent().unwrap().with_file_name("previous");
    std::fs::rename(old.parent().unwrap(), &durable).unwrap();
    group.stop(0).await;

    let mut options = group.options(1);
    options.seed_peers.push(group.peer(2));
    let wiped = SqliteStore::create_replicated_learner(group.path(1), group.marker(1), options)
        .await
        .unwrap();
    let lane = wiped.replication.as_ref().unwrap();
    let stale = group.identities[2];
    let last = group
        .node(2)
        .raft
        .with_raft_state(|state| state.log_ids.last().copied())
        .await
        .unwrap();
    let request = VoteRequest {
        vote: Vote::new(900, stale.node_id),
        last_log_id: last,
        leadership_transfer_from: None,
    };
    assert!(
        lane.dispatch(
            stale,
            Request::Vote {
                request,
                pre_vote: false
            },
            &mut None
        )
        .await
        .is_err(),
        "seed {seed}: empty voter gave away the majority"
    );
    let request = AppendEntriesRequest {
        vote: Vote::new_committed(900, stale.node_id),
        prev_log_id: None,
        entries: Vec::new(),
        leader_commit: None,
    };
    assert!(
        matches!(
            lane.dispatch(stale, Request::Append(request, false), &mut None)
                .await,
            Ok(Response::MissingHistory)
        ),
        "seed {seed}"
    );
    assert!(
        wiped.health().await.unwrap().last_applied.is_none(),
        "seed {seed}: wiped voter has no applied state"
    );

    wiped.shutdown().await.unwrap();
    std::fs::remove_dir_all(old.parent().unwrap()).unwrap();
    std::fs::rename(durable, old.parent().unwrap()).unwrap();
    // Both restored copies must be online before campaigning for the replay.
    // The stale voter has already tried to obtain a vote from the wiped store.
    for gate in &group.gates {
        gate.postpone_campaign.store(true, Ordering::Release);
    }
    group.restart(1).await;
    group.restart(0).await;
    group.network.cut(group.id(0), group.id(2), false);
    group.gates[0]
        .postpone_campaign
        .store(false, Ordering::Release);
    let leader = group.leader(usize::MAX).await;
    assert_eq!(leader, 0, "seed {seed}: recovery election");
    let restored = group.node(leader);
    let barrier = restored
        .leader_barrier()
        .await
        .unwrap_or_else(|error| panic!("seed {seed}: recovered leader quorum: {error:?}"));
    assert_eq!(barrier.leader, group.identities[leader], "seed {seed}");
    assert!(barrier.through.index >= index, "seed {seed}");
    assert_eq!(
        restored.propose(edit(1)).await.unwrap_or_else(|error| {
            panic!(
                "seed {seed}: replay after recovery: {error:?}, {:?}",
                *restored.raft.metrics().borrow_watched()
            )
        }),
        acknowledged,
        "seed {seed}: lost committed receipt"
    );
    group.converge(leader).await;
    group.close().await;
}

#[derive(Default)]
struct DurableHold {
    persisted_self_vote: AtomicBool,
    persisted_command: AtomicBool,
}

impl ConsensusGate for DurableHold {
    fn authorize(
        &self,
        change: &DurableChange<'_>,
        state: &mut GateState<'_>,
    ) -> io::Result<GateDecision> {
        if let Some(hold) = state.get("hold")? {
            let index = u64::from_be_bytes(hold.try_into().map_err(|_| invalid())?);
            if state.applied_index()?.is_none_or(|applied| applied < index) {
                return Ok(GateDecision::Refuse);
            }
            state.remove("hold")?;
        }
        if let DurableChange::Append { entries, .. } = change {
            if let Some(entry) = entries.last().filter(|entry| entry.command.is_some()) {
                state.put("hold", &entry.position.unwrap().index.to_be_bytes())?;
            }
        }
        Ok(GateDecision::Allow)
    }

    fn persisted(&self, change: &DurableChange<'_>) {
        match change {
            DurableChange::Vote {
                local,
                candidate,
                candidate_last,
                committed: false,
                ..
            } if local.node_id == *candidate && candidate_last.is_some() => {
                self.persisted_self_vote.store(true, Ordering::Release);
            }
            DurableChange::Append {
                entries, previous, ..
            } if entries.last().is_some_and(|entry| entry.command.is_some()) => {
                assert_eq!(
                    entries[0].position.unwrap().index,
                    previous.unwrap().index + 1,
                    "seed 175"
                );
                self.persisted_command.store(true, Ordering::Release);
            }
            _ => {}
        }
    }
}

#[tokio::test(start_paused = true)]
async fn durable_gate_records_self_vote_and_holds_through_apply() {
    let seed = 175;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("store.db");
    let network = MemoryNetwork::new(seed, Arc::new(TokioClock));
    let marker = StoreMarker {
        installation_id: Uuid::from_u128(175),
        node_id: Uuid::from_u128(176),
        epoch: 1,
    };
    let transport = network
        .attach(PeerIdentity::from_marker(marker, 1))
        .unwrap();
    let gate = Arc::new(DurableHold::default());
    let mut options = ReplicationOptions::new(transport.clone());
    options.gate = gate.clone();
    let store = SqliteStore::create_replicated(&path, OpenOptions::default(), options)
        .await
        .unwrap();
    assert!(
        gate.persisted_self_vote.load(Ordering::Acquire),
        "seed {seed}: candidate did not persist its self-vote through the gate"
    );
    bootstrap(&store).await;
    let outcome = store.propose(edit(1)).await.unwrap();
    assert!(
        gate.persisted_command.load(Ordering::Acquire),
        "seed {seed}"
    );
    let applied = store.health().await.unwrap().last_applied.unwrap();
    store
        .update_gate_state(move |state| {
            assert_eq!(
                state.get("hold")?,
                Some(applied.to_be_bytes().to_vec()),
                "seed {seed}"
            );
            assert_eq!(state.applied_index()?, Some(applied), "seed {seed}");
            Ok(())
        })
        .await
        .unwrap();
    store.shutdown().await.unwrap();

    let mut options = ReplicationOptions::new(transport);
    options.gate = gate;
    let store = SqliteStore::open_replicated(&path, marker, options)
        .await
        .unwrap();
    assert_eq!(
        store.propose(edit(1)).await.unwrap(),
        outcome,
        "seed {seed}: receipt changed"
    );
    store.shutdown().await.unwrap();
}

#[test]
fn replication_has_no_clock_lease_authority() {
    // Four metrics readers are known. `has_leader` is diagnostic only,
    // `running` reads the server state, and
    // `unmatched` and `await_matched` read the matched log ids of the
    // leader's acknowledged replication. None of them is a lease.
    let raft = include_str!("../raft.rs");
    assert_eq!(raft.matches("let metrics = raft.metrics();").count(), 3);
    assert_eq!(raft.matches("let mut changes = raft.metrics();").count(), 1);
    let source = [
        include_str!("mod.rs").to_owned(),
        include_str!("membership.rs").to_owned(),
        include_str!("control.rs").to_owned(),
        include_str!("diagnostics.rs").replace("let metrics = node.metrics();", ""),
        include_str!("../lib.rs").to_owned(),
        raft.replace("let metrics = raft.metrics();", "")
            .replace("let mut changes = raft.metrics();", ""),
    ];
    for text in source {
        for forbidden in [
            "LeaseRead",
            "last_quorum_acked",
            "millis_since_quorum_ack",
            ".metrics()",
            ".current_leader()",
        ] {
            assert!(!text.contains(forbidden), "authority path uses {forbidden}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn raft_applies_higher_vote_from_rejected_append() {
    let seed = 179;
    let group = Group::start(seed, 3).await;
    let old = group.node(0);
    let receiver = group.node(2).replication.as_ref().unwrap();
    let next = group.identities[1];
    let vote = Vote::new_committed(900, next.node_id);
    let update = AppendEntriesRequest {
        vote,
        prev_log_id: None,
        entries: Vec::new(),
        leader_commit: None,
    };
    assert!(
        matches!(
            receiver
                .dispatch(next, Request::Append(update, false), &mut None)
                .await,
            Ok(Response::Append(Ok(_), _))
        ),
        "seed {seed}"
    );
    let rejected = VoteRequest {
        vote: Vote::new(899, next.node_id),
        last_log_id: None,
        leadership_transfer_from: None,
    };
    let answer = receiver
        .dispatch(
            next,
            Request::Vote {
                request: rejected,
                pre_vote: false,
            },
            &mut None,
        )
        .await
        .unwrap();
    let Response::Vote(answer) = answer else {
        panic!("seed {seed}: lost higher vote reply");
    };
    assert_eq!(answer.vote, vote, "seed {seed}: higher vote discarded");
    old.raft
        .wait(Some(TEST_TIMEOUT))
        .metrics(
            |metrics| metrics.current_term >= 900,
            "higher vote delivered by append rejection",
        )
        .await
        .unwrap_or_else(|error| panic!("seed {seed}: {error}"));
    let durable = crate::raft::Backend(old.database.clone())
        .read_vote()
        .await
        .unwrap()
        .unwrap();
    assert!(
        durable.leader_id().term() >= 900,
        "seed {seed}: old leader did not persist higher term"
    );
    group.close().await;
}

#[derive(Clone, Default)]
pub(super) struct Pause {
    entered: Arc<tokio::sync::Notify>,
    resume: Arc<tokio::sync::Notify>,
}

pub(super) async fn pause(slot: &StateLock<Option<Pause>>) {
    let point = slot.lock().unwrap().take();
    if let Some(point) = point {
        point.entered.notify_one();
        point.resume.notified().await;
    }
}

#[tokio::test(start_paused = true)]
async fn slow_snapshot_install_keeps_channel_live_and_rechecks_removed_peer() {
    let seed = 181;
    let group = Group::start(seed, 3).await;
    for gate in &group.gates {
        gate.postpone_campaign.store(true, Ordering::Release);
    }
    let leader = group.node(0);
    let receiver = group.node(2).replication.as_ref().unwrap();
    let lane = leader.replication.as_ref().unwrap();
    let peer = group.peer(2);
    let before_install = Pause::default();
    let before_reply = Pause::default();
    *receiver.pause_install.lock().unwrap() = Some(before_install.clone());
    *lane.pause_snapshot_reply.lock().unwrap() = Some(before_reply.clone());
    let image = snapshot::build(&leader.database).await.unwrap();
    let vote = leader
        .raft
        .with_raft_state(|state| *state.vote_ref())
        .await
        .unwrap();
    let mut transfer = tokio::spawn({
        let lane = lane.clone();
        let peer = peer.clone();
        async move { wire::send_snapshot(&lane, &peer, vote, image).await }
    });
    tokio::time::timeout(TEST_TIMEOUT, before_install.entered.notified())
        .await
        .unwrap();
    assert!(
        matches!(
            lane.rpc(&peer, Request::Progress, RPC_TIMEOUT).await,
            Ok(Response::Progress(_))
        ),
        "seed {seed}: snapshot blocked unrelated RPC"
    );
    for _ in 0..FRAME_TIMEOUT.as_secs() + 1 {
        tokio::time::advance(Duration::from_secs(1)).await;
        // Check real work between clock steps so simulated heartbeats cannot
        // fill the session before the scheduler runs its SQLite tasks.
        assert!(matches!(
            lane.rpc(&peer, Request::Progress, RPC_TIMEOUT).await,
            Ok(Response::Progress(_))
        ));
    }
    before_install.resume.notify_one();
    tokio::select! {
        response = &mut transfer => panic!("seed {seed}: snapshot ended before reply recheck: {response:?}"),
        result = tokio::time::timeout(TEST_TIMEOUT, before_reply.entered.notified()) => {
            result.unwrap_or_else(|_| panic!("seed {seed}: slow snapshot response never arrived"));
        }
    }
    tokio::time::timeout(TEST_TIMEOUT, async {
        let revision = leader.view().await.unwrap().effective.revision.unwrap();
        loop {
            let removed = leader
                .transition(vec![BTreeSet::from([group.id(0), group.id(1)])], revision)
                .await;
            if removed != Err(MembershipError::InProgress) {
                removed
                    .unwrap_or_else(|error| panic!("seed {seed}: remove snapshot peer: {error:?}"));
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    before_reply.resume.notify_one();
    let response = transfer.await.unwrap();
    assert_eq!(
        response.err().unwrap().to_string(),
        REFUSED,
        "seed {seed}: accepted snapshot acknowledgement from removed peer"
    );
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn rejects_lagging_promotion_and_serializes_leader_removal() {
    let seed = 183;
    let mut group = Group::start(seed, 3).await;
    let leader = group.node(0);
    let absent = Peer {
        addresses: Vec::new(),
        identity: PeerIdentity {
            node_id: Uuid::from_u128(999),
            ..group.identities[0]
        },
    };
    let revision = leader.view().await.unwrap().effective.revision.unwrap();
    let joined = leader.add_learner(absent.clone(), revision).await.unwrap();
    let view = leader.view().await.unwrap();
    let progress = &view.progress[&absent.identity.node_id];
    assert_eq!(
        progress.promotion_blocker,
        Some(PromotionBlocker::UnknownProgress)
    );
    assert_eq!(progress.applied, None);
    assert_eq!(progress.last_contact_age, None);
    assert_eq!(
        leader.health().await.unwrap().peer_progress[&absent.identity.node_id],
        *progress
    );
    let known_peer = &group.peer(1);
    let lane = leader.replication.as_ref().unwrap();
    let response = lane
        .rpc(known_peer, Request::Progress, RPC_TIMEOUT)
        .await
        .unwrap();
    let Response::Progress(Some(position)) = response else {
        panic!("no applied position");
    };
    let view = leader.view().await.unwrap();
    let progress = &view.progress[&known_peer.identity.node_id];
    assert!(progress.matched.is_some());
    assert_eq!(progress.applied, Some(LogPosition::from_log_id(&position)));
    assert!(progress.last_contact_age.is_some());
    let mut expanded = group
        .identities
        .iter()
        .map(|identity| identity.node_id)
        .collect::<BTreeSet<_>>();
    expanded.insert(absent.identity.node_id);
    assert_eq!(
        leader.transition(vec![expanded], joined).await,
        Err(MembershipError::LearnerBehind),
        "seed {seed}"
    );

    let target = BTreeSet::from([group.id(1), group.id(2)]);
    let other = BTreeSet::from([group.id(0), group.id(1)]);
    let (remove_leader, concurrent) = tokio::join!(
        biased;
        leader.transition(vec![target.clone()], joined),
        leader.transition(vec![other], joined),
    );
    assert_eq!(
        concurrent,
        Err(MembershipError::InProgress),
        "seed {seed}: second caller acquired the same revision"
    );
    let completed =
        remove_leader.unwrap_or_else(|error| panic!("seed {seed}: leader removal {error:?}"));
    group.applied(1, completed.index).await;
    group.applied(2, completed.index).await;
    group.stop(0).await;
    let leader = group.leader(0).await;
    assert_eq!(
        group
            .node(leader)
            .view()
            .await
            .unwrap()
            .committed
            .voter_sets,
        vec![target],
        "seed {seed}"
    );
    group.converge(leader).await;
    group.close().await;
}

#[derive(Default)]
struct BatchObserver(std::sync::atomic::AtomicUsize);

impl ConsensusGate for BatchObserver {
    fn persisted(&self, change: &DurableChange<'_>) {
        if let DurableChange::Append { entries, .. } = change {
            self.0.fetch_max(
                entries
                    .iter()
                    .filter(|entry| entry.command.is_some())
                    .count(),
                Ordering::Release,
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn concurrent_writes_share_one_full_log_commit() {
    let seed = 185;
    let temp = tempfile::tempdir().unwrap();
    let marker = StoreMarker {
        installation_id: Uuid::from_u128(185),
        node_id: Uuid::from_u128(186),
        epoch: 1,
    };
    let network = MemoryNetwork::new(seed, Arc::new(TokioClock));
    let mut options = ReplicationOptions::new(
        network
            .attach(PeerIdentity::from_marker(marker, 1))
            .unwrap(),
    );
    let observer = Arc::new(BatchObserver::default());
    options.gate = observer.clone();
    let store = SqliteStore::create_replicated(
        temp.path().join("store.db"),
        OpenOptions::default(),
        options,
    )
    .await
    .unwrap();
    bootstrap(&store).await;
    let expected = store.propose(edit(1)).await.unwrap();
    let writes = (0..WRITE_BATCH).map(|_| store.propose(edit(1)));
    for reply in futures_util::future::join_all(writes).await {
        assert_eq!(
            reply.unwrap(),
            expected,
            "seed {seed}: batched receipt changed"
        );
    }
    assert!(
        observer.0.load(Ordering::Acquire) > 1,
        "seed {seed}: no append batched concurrent writes"
    );
    store.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn durable_log_replays_after_state_machine_checkpoint_loss() {
    let seed = 187;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("store.db");
    let marker = StoreMarker {
        installation_id: Uuid::from_u128(187),
        node_id: Uuid::from_u128(188),
        epoch: 1,
    };
    let network = MemoryNetwork::new(seed, Arc::new(TokioClock));
    let transport = network
        .attach(PeerIdentity::from_marker(marker, 1))
        .unwrap();
    let store = SqliteStore::create_replicated(
        &path,
        OpenOptions::default(),
        ReplicationOptions::new(transport.clone()),
    )
    .await
    .unwrap();
    bootstrap(&store).await;
    store
        .database
        .run(|handle| {
            handle
                .connection
                .execute_batch(
                    "
            CREATE TABLE test_records AS SELECT * FROM records;
            CREATE TABLE test_changes AS SELECT * FROM changes;
            CREATE TABLE test_bounds AS SELECT * FROM change_bounds;
            CREATE TABLE test_applied AS SELECT * FROM raft_state WHERE key = 'applied';",
                )
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();
    let reply = store.propose(edit(1)).await.unwrap();
    store.shutdown().await.unwrap();

    // Model losing the complete state-machine transaction while retaining
    // the FULL-synced Raft log. No partly committed domain row is introduced.
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "
        BEGIN IMMEDIATE;
        DELETE FROM records;
        INSERT INTO records SELECT * FROM test_records;
        DELETE FROM changes;
        INSERT INTO changes SELECT * FROM test_changes;
        DELETE FROM change_bounds;
        INSERT INTO change_bounds SELECT * FROM test_bounds;
        DELETE FROM raft_state WHERE key = 'applied';
        INSERT INTO raft_state SELECT * FROM test_applied;
        DROP TABLE test_records;
        DROP TABLE test_changes;
        DROP TABLE test_bounds;
        DROP TABLE test_applied;
        COMMIT;
    ",
    )
    .unwrap();
    drop(db);
    let reopened = SqliteStore::open_replicated(&path, marker, ReplicationOptions::new(transport))
        .await
        .unwrap();
    let restored = reopened.propose(edit(1)).await.unwrap();
    assert_eq!(
        restored, reply,
        "seed {seed}: checkpoint recovery changed receipt"
    );
    let view = read_installation(&reopened).await;
    assert!(
        matches!(view.value, canaveral_domain::View::Resource(canaveral_domain::Resource::Installation(value)) if value.version == 2),
        "seed {seed}: replay applied the operation more than once"
    );
    reopened.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn reopen_cleans_only_reserved_snapshot_receive_files() {
    let seed = 199;
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("store.db");
    let store = SqliteStore::create(&path, OpenOptions::default())
        .await
        .unwrap();
    let marker = store.marker();
    store.shutdown().await.unwrap();

    let interrupted = temp.path().join(".snapshot-receive-interrupted");
    let unrelated = temp.path().join("fixture-file");
    std::fs::write(&interrupted, []).unwrap();
    std::fs::write(&unrelated, []).unwrap();
    let store = SqliteStore::open(&path, marker).await.unwrap();
    assert!(
        !interrupted.exists(),
        "seed {seed}: abandoned snapshot data survived reopen"
    );
    assert!(
        unrelated.exists(),
        "seed {seed}: reopen touched an unrelated file"
    );
    store.shutdown().await.unwrap();
}

#[test]
fn readme_classifies_every_store_entry_point() {
    let readme = include_str!("../../README.md");
    for (source, implementation) in [
        (include_str!("../lib.rs"), "impl SqliteStore {"),
        (include_str!("../lib.rs"), "impl Store for SqliteStore {"),
        (include_str!("membership.rs"), "impl SqliteStore {"),
        (include_str!("persistence.rs"), "impl crate::SqliteStore {"),
    ] {
        let (_, body) = source.split_once(implementation).unwrap();
        let (body, _) = body.split_once("\n}").unwrap();
        for line in body.lines().map(str::trim_start) {
            let signature = line
                .strip_prefix("pub async fn ")
                .or_else(|| line.strip_prefix("pub fn "))
                .or_else(|| {
                    (implementation == "impl Store for SqliteStore {")
                        .then(|| line.strip_prefix("async fn "))
                        .flatten()
                });
            if let Some(signature) = signature {
                let name = signature.split(['(', '<']).next().unwrap();
                assert!(
                    readme.contains(&format!("| `{name}` |")),
                    "missing admission for {name}"
                );
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn control_membership_resumes_and_preserves_exact_evidence() {
    managed_joint_snapshot_round(238).await;
}

async fn assert_durable_voters(group: &Group, index: usize, expected: Vec<BTreeSet<Uuid>>) {
    let seed = group.seed;
    group
        .node(index)
        .database
        .run(move |handle| {
            let committed: crate::raft::Membership =
                crate::database::raft_state(&handle.connection, crate::raft::MEMBERSHIP)?.unwrap();
            assert_eq!(
                committed.get_joint_config(),
                &expected,
                "seed {seed}, node {index}"
            );
            Ok(())
        })
        .await
        .unwrap();
}

async fn managed_joint_snapshot_round(seed: u64) {
    println!("seed {seed}: managed joint membership and snapshot recovery");
    let mut group = Group::start_group(seed, 3, GateMode::Test, true).await;
    let removed = group.id(2);
    let voters = BTreeSet::from([group.id(0), group.id(1)]);
    let revision = group
        .node(0)
        .view()
        .await
        .unwrap()
        .committed
        .revision
        .unwrap();
    let initial = group
        .node(0)
        .committed_trust_evidence(log_position(revision))
        .await
        .unwrap();
    let intent = MembershipIntent {
        operation_id: Uuid::from_u128(200),
        expected_revision: revision,
        change: MembershipChange::Transition {
            voters: voters.clone(),
            departing: [(group.id(2), DepartingVoter::Remove)]
                .into_iter()
                .collect(),
        },
    };
    let mut changed = intent.clone();
    changed.change = MembershipChange::Transition {
        voters: BTreeSet::from([group.id(0)]),
        departing: [
            (group.id(1), DepartingVoter::Remove),
            (group.id(2), DepartingVoter::Remove),
        ]
        .into_iter()
        .collect(),
    };
    let prepared = group
        .node(0)
        .prepare_membership(intent.clone())
        .await
        .unwrap();
    assert_eq!(
        group.node(0).prepare_membership(changed).await,
        Err(MembershipError::IntentConflict)
    );
    assert_eq!(
        group.node(0).committed_trust_evidence(prepared).await,
        Err(MembershipError::EvidenceUnavailable)
    );

    group.applied(2, prepared.index).await;
    group
        .node(2)
        .update_gate_state(move |state| {
            state.put("hold-suffix", &(prepared.index + 1).to_be_bytes())
        })
        .await
        .unwrap();
    group
        .node(0)
        .update_gate_state(|state| state.put("hold-uniform", b"yes"))
        .await
        .unwrap();
    assert_eq!(
        group
            .node(0)
            .apply_membership(intent.operation_id, revision)
            .await,
        Err(MembershipError::CheckpointRequired({
            let state = group.node(0).read_control_state().await.unwrap();
            super::archive::missing_checkpoint(&state).unwrap()
        }))
    );
    let joint = group
        .node(0)
        .view()
        .await
        .unwrap()
        .committed
        .revision
        .unwrap();
    let joint_evidence = group
        .node(0)
        .committed_trust_evidence(log_position(joint))
        .await
        .unwrap();
    assert_eq!(joint_evidence.predecessor, Some(initial.configuration));
    assert_eq!(joint_evidence.configuration.voter_sets.len(), 2);
    let pending = group.node(0).view().await.unwrap().pending_intent.unwrap();
    assert_eq!(pending.intent, intent);
    assert_eq!(pending.joint, Some(joint));
    assert_eq!(
        group
            .node(0)
            .abort_membership(intent.operation_id, prepared)
            .await,
        Err(MembershipError::InProgress)
    );
    assert!(joint_evidence.trust_bundle.contains_key(&removed));
    group.applied(1, joint.index).await;
    // Voter 2 cannot apply the joint append. Restore the exact
    // pending intent through the authenticated snapshot lane instead.
    let first = group.node(0);
    println!("seed {seed}: building snapshot at joint revision {joint:?}");
    let joint_image = snapshot::build(&first.database).await.unwrap();
    let vote = first
        .raft
        .with_raft_state(|state| *state.vote_ref())
        .await
        .unwrap();
    wire::send_snapshot(
        first.replication.as_ref().unwrap(),
        &group.peer(2),
        vote,
        joint_image,
    )
    .await
    .unwrap();
    println!("seed {seed}: joint snapshot sent");
    group.applied(2, joint.index).await;
    let expected = vec![
        BTreeSet::from([group.id(0), group.id(1), group.id(2)]),
        voters.clone(),
    ];
    let canonical = joint_evidence.checkpoint_bytes(Some([0x42; 32])).unwrap();
    for index in 0..3 {
        assert_durable_voters(&group, index, expected.clone()).await;
        let replica = group
            .node(index)
            .committed_trust_evidence(log_position(joint))
            .await
            .unwrap();
        assert_eq!(
            replica.checkpoint_bytes(Some([0x42; 32])).unwrap(),
            canonical
        );
    }
    assert_eq!(
        group.node(2).health().await.unwrap().snapshot_last_index,
        Some(joint.index)
    );
    assert_eq!(
        group
            .node(2)
            .view()
            .await
            .unwrap()
            .pending_intent
            .unwrap()
            .joint,
        Some(joint)
    );
    group
        .node(2)
        .update_gate_state(|state| state.remove("hold-suffix"))
        .await
        .unwrap();
    group.gates[2]
        .postpone_campaign
        .store(true, Ordering::Release);
    println!("seed {seed}: restarting original leader");
    group.stop(0).await;
    println!("seed {seed}: stopped original leader");
    group.restart(0).await;
    println!("seed {seed}: restarted original leader");
    let leader = group.leader(2).await;
    group
        .node(0)
        .update_gate_state(|state| state.remove("hold-uniform"))
        .await
        .unwrap();
    *group.policy.0.lock().unwrap() = Some(MembershipStep::Final);
    println!("seed {seed}: completing the joint plan on leader {leader}");
    let receipt = apply_test_membership(group.node(leader), intent.operation_id, joint)
        .await
        .unwrap();
    assert_eq!(
        group
            .node(leader)
            .apply_membership(intent.operation_id, joint)
            .await
            .unwrap(),
        receipt
    );
    assert_eq!(
        group.node(leader).prepare_membership(intent).await.unwrap(),
        prepared
    );
    let trust = group
        .node(leader)
        .committed_trust_evidence(receipt.position)
        .await
        .unwrap();
    assert_eq!(trust.configuration.voter_sets, vec![voters]);
    assert_eq!(trust.predecessor, Some(joint_evidence.configuration));
    assert!(!trust.trust_bundle.contains_key(&removed));
    assert!(!trust.configuration.peers.contains_key(&removed));
    assert!(!trust.configuration.endpoints.contains_key(&removed));

    let other = if leader == 0 { 1 } else { 0 };
    group.applied(other, receipt.position.index).await;
    let expected = vec![BTreeSet::from([group.id(0), group.id(1)])];
    for index in 0..2 {
        assert_durable_voters(&group, index, expected.clone()).await;
    }
    let replica = group
        .node(other)
        .committed_trust_evidence(receipt.position)
        .await
        .unwrap();
    let canonical = trust.checkpoint_bytes(Some([0x42; 32])).unwrap();
    assert_eq!(
        replica.checkpoint_bytes(Some([0x42; 32])).unwrap(),
        canonical
    );
    let store = group.node(leader);
    store.raft.trigger().snapshot().await.unwrap();
    store
        .raft
        .wait(Some(TEST_TIMEOUT))
        .metrics(
            |metrics| {
                metrics
                    .snapshot
                    .is_some_and(|id| id.index >= receipt.position.index)
            },
            "snapshot covers trust evidence",
        )
        .await
        .unwrap();
    store
        .raft
        .trigger()
        .purge_log(receipt.position.index)
        .await
        .unwrap();

    store
        .raft
        .wait(Some(TEST_TIMEOUT))
        .metrics(
            |metrics| {
                metrics
                    .purged
                    .is_some_and(|id| id.index >= receipt.position.index)
            },
            "control evidence compaction",
        )
        .await
        .unwrap();
    assert_eq!(
        store
            .committed_trust_evidence(receipt.position)
            .await
            .unwrap(),
        trust
    );
    assert_eq!(
        store
            .committed_trust_evidence(LogPosition {
                term: receipt.position.term + 1,
                ..receipt.position
            })
            .await,
        Err(MembershipError::EvidenceUnavailable),
    );
    let next = MembershipIntent {
        operation_id: Uuid::from_u128(201),
        expected_revision: store.view().await.unwrap().committed.revision.unwrap(),
        change: MembershipChange::Transition {
            voters: BTreeSet::from([group.id(leader)]),
            departing: store.view().await.unwrap().committed.voter_sets[0]
                .iter()
                .filter(|id| **id != group.id(leader))
                .map(|id| (*id, DepartingVoter::Remove))
                .collect(),
        },
    };
    let next_position = store.prepare_membership(next.clone()).await.unwrap();
    let before = store.read_control_state().await.unwrap();
    let snapshot = snapshot::build(&store.database).await.unwrap();
    let marker = StoreMarker {
        node_id: Uuid::from_u128(333),
        ..store.marker()
    };
    let receiver_dir = tempfile::tempdir().unwrap();
    let receiver =
        SqliteStore::create_empty_member(receiver_dir.path().join("evidence.db"), marker)
            .await
            .unwrap();
    snapshot::install(&receiver.database, snapshot.meta, snapshot.snapshot)
        .await
        .unwrap();
    assert_eq!(
        receiver
            .committed_trust_evidence(receipt.position)
            .await
            .unwrap(),
        trust
    );
    let after = receiver.read_control_state().await.unwrap();
    assert_eq!(
        after.pending,
        Some(PendingMembership {
            intent: next,
            position: next_position,
            joint: None,
        })
    );
    assert_eq!(after.receipts, before.receipts);
    assert!(after
        .receipts
        .values()
        .any(|(_, _, saved)| *saved == receipt));
    let restored = receiver
        .committed_trust_evidence(receipt.position)
        .await
        .unwrap();
    assert_eq!(
        restored.checkpoint_bytes(Some([0x42; 32])).unwrap(),
        canonical
    );
    receiver.shutdown().await.unwrap();
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn abort_before_joint_is_replay_safe_and_survives_snapshot() {
    let group = Group::start_group(247, 3, GateMode::Test, true).await;
    let store = group.node(0);
    let revision = store.view().await.unwrap().committed.revision.unwrap();
    let intent = MembershipIntent {
        operation_id: Uuid::from_u128(400),
        expected_revision: revision,
        change: MembershipChange::Transition {
            voters: group.ids(&[0, 1]),
            departing: BTreeMap::from([(group.id(2), DepartingVoter::Remove)]),
        },
    };
    let position = store.prepare_membership(intent.clone()).await.unwrap();
    *group.policy.0.lock().unwrap() = Some(MembershipStep::Joint);
    assert_eq!(
        store.apply_membership(intent.operation_id, revision).await,
        Err(MembershipError::PolicyRefused)
    );
    let wrong = LogPosition {
        term: position.term + 1,
        ..position
    };
    assert_eq!(
        store.abort_membership(intent.operation_id, wrong).await,
        Err(MembershipError::IntentConflict)
    );
    let receipt = store
        .abort_membership(intent.operation_id, position)
        .await
        .unwrap();
    assert!(receipt.aborted);
    assert_eq!(
        store.abort_membership(intent.operation_id, position).await,
        Ok(receipt)
    );
    assert_eq!(
        store.apply_membership(intent.operation_id, revision).await,
        Ok(receipt)
    );
    assert_eq!(store.prepare_membership(intent.clone()).await, Ok(position));
    assert_eq!(
        store.view().await.unwrap().committed.revision,
        Some(revision)
    );

    let next = MembershipIntent {
        operation_id: Uuid::from_u128(401),
        change: MembershipChange::Transition {
            voters: group.ids(&[0, 2]),
            departing: BTreeMap::from([(group.id(1), DepartingVoter::Remove)]),
        },
        ..intent.clone()
    };
    let next_position = store.prepare_membership(next.clone()).await.unwrap();
    // A duplicate committed abort must leave the later intent intact.
    store
        .raft
        .client_write(Prepared::MembershipAbort {
            operation_id: intent.operation_id,
            intent_position: position,
        })
        .await
        .unwrap();
    assert_eq!(
        store
            .view()
            .await
            .unwrap()
            .pending_intent
            .as_ref()
            .map(|pending| pending.position),
        Some(next_position)
    );

    let image = snapshot::build(&store.database).await.unwrap();
    let directory = tempfile::tempdir().unwrap();
    let receiver = SqliteStore::create_empty_member(
        directory.path().join("abort.db"),
        StoreMarker {
            node_id: Uuid::from_u128(999),
            ..store.marker()
        },
    )
    .await
    .unwrap();
    snapshot::install(&receiver.database, image.meta, image.snapshot)
        .await
        .unwrap();
    let restored = receiver.read_control_state().await.unwrap();
    assert_eq!(restored.pending.unwrap().intent, next);
    assert_eq!(
        restored.receipts.get(&receipt.position.index),
        Some(&(intent, position, receipt))
    );
    receiver.shutdown().await.unwrap();

    *group.policy.0.lock().unwrap() = None;
    let completed = apply_test_membership(store, next.operation_id, revision)
        .await
        .unwrap();
    assert!(!completed.aborted);
    assert_eq!(
        store.view().await.unwrap().committed.voter_sets,
        vec![group.ids(&[0, 2])]
    );
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn control_proposal_is_refused_on_inbound_append() {
    let group = Group::start(248, 2).await;
    let follower = group.node(1);
    let lane = follower.replication.as_ref().unwrap();
    let revision = follower.view().await.unwrap().committed.revision.unwrap();
    let previous = follower
        .raft
        .metrics()
        .borrow_watched()
        .last_applied
        .unwrap();
    let payload = crate::raft::Payload::ControlProposal(MembershipEffect {
        operation_id: Uuid::from_u128(402),
        intent_position: log_position(revision),
        previous: revision,
        step: MembershipStep::Joint,
        domain_effect: None,
    });
    let from = group.identities[0];
    let request = Request::Append(
        AppendEntriesRequest {
            vote: Vote::new_committed(revision.term, from.node_id),
            prev_log_id: Some(previous),
            entries: vec![crate::raft::Entry {
                log_id: crate::raft::LogId::new(
                    *previous.committed_leader_id(),
                    previous.index + 1,
                ),
                payload,
            }],
            leader_commit: Some(previous),
        },
        false,
    );
    assert!(matches!(lane.dispatch(from, request, &mut None).await,
        Err(error) if error.kind() == io::ErrorKind::InvalidData));
    assert_eq!(
        follower.raft.metrics().borrow_watched().last_log_index,
        Some(previous.index)
    );
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn membership_policy_screens_every_operation() {
    let directory = tempfile::tempdir().unwrap();
    let identity = PeerIdentity {
        installation_id: Uuid::from_u128(341),
        node_id: Uuid::from_u128(342),
        incarnation: 1,
        epoch: 1,
    };
    let network = MemoryNetwork::new(241, Arc::new(TokioClock));
    let mut options = ReplicationOptions::new(network.attach(identity).unwrap());
    let deny_bootstrap = TestMembershipPolicy(StateLock::new(Some(MembershipStep::Bootstrap)));
    options.membership_policy = Arc::new(deny_bootstrap);
    assert_eq!(
        SqliteStore::create_replicated(
            directory.path().join("store.db"),
            OpenOptions::default(),
            options
        )
        .await
        .err(),
        Some(crate::OpenError::RaftStartup),
    );

    let legacy = Group::start(241, 1).await;
    let leader = legacy.node(0);
    let revision = leader.view().await.unwrap().committed.revision.unwrap();
    let peer = Peer {
        identity: PeerIdentity {
            node_id: Uuid::from_u128(335),
            ..legacy.identities[0]
        },
        addresses: vec![],
    };
    *legacy.policy.0.lock().unwrap() = Some(MembershipStep::AddLearner);
    assert_eq!(
        leader.add_learner(peer.clone(), revision).await,
        Err(MembershipError::PolicyRefused)
    );
    *legacy.policy.0.lock().unwrap() = Some(MembershipStep::Unchanged);
    assert_eq!(
        leader
            .transition(vec![BTreeSet::from([legacy.id(0)])], revision)
            .await,
        Err(MembershipError::PolicyRefused)
    );
    assert_eq!(
        leader.view().await.unwrap().effective.revision,
        Some(revision)
    );
    legacy.close().await;

    let managed = Group::start_group(240, 1, GateMode::Test, true).await;
    let leader = managed.node(0);
    let revision = leader.view().await.unwrap().committed.revision.unwrap();
    let learner = Peer {
        identity: PeerIdentity {
            node_id: Uuid::from_u128(339),
            ..managed.identities[0]
        },
        addresses: vec![],
    };
    let grant = MembershipIntent {
        operation_id: Uuid::from_u128(400),
        expected_revision: revision,
        change: MembershipChange::AddLearner {
            peer: learner.clone(),
            ca: control_ca(1),
            leaf_spki: Some(fresh_leaf_pin()),
            endpoints: vec![],
        },
    };
    leader.prepare_membership(grant.clone()).await.unwrap();
    *managed.policy.0.lock().unwrap() = Some(MembershipStep::AddLearner);
    assert_eq!(
        leader.apply_membership(grant.operation_id, revision).await,
        Err(MembershipError::PolicyRefused)
    );
    *managed.policy.0.lock().unwrap() = None;
    let staged = leader
        .apply_membership(grant.operation_id, revision)
        .await
        .unwrap();
    assert!(leader
        .committed_trust_evidence(staged.position)
        .await
        .unwrap()
        .trust_bundle
        .contains_key(&learner.identity.node_id));
    let revision = leader.view().await.unwrap().committed.revision.unwrap();
    let remove = MembershipIntent {
        operation_id: Uuid::from_u128(401),
        expected_revision: revision,
        change: MembershipChange::RemoveLearner {
            identity: learner.identity,
        },
    };
    leader.prepare_membership(remove.clone()).await.unwrap();
    *managed.policy.0.lock().unwrap() = Some(MembershipStep::RemoveLearner);
    assert_eq!(
        leader.apply_membership(remove.operation_id, revision).await,
        Err(MembershipError::PolicyRefused)
    );
    *managed.policy.0.lock().unwrap() = None;
    let removed = leader
        .apply_membership(remove.operation_id, revision)
        .await
        .unwrap();
    assert!(!leader
        .committed_trust_evidence(removed.position)
        .await
        .unwrap()
        .trust_bundle
        .contains_key(&learner.identity.node_id));
    managed.close().await;

    let managed = Group::start_group(242, 3, GateMode::Test, true).await;
    let leader = managed.node(0);
    let revision = leader.view().await.unwrap().committed.revision.unwrap();
    let intent = MembershipIntent {
        operation_id: Uuid::from_u128(201),
        expected_revision: revision,
        change: MembershipChange::Transition {
            voters: BTreeSet::from([managed.id(0), managed.id(1)]),
            departing: [(managed.id(2), DepartingVoter::Remove)]
                .into_iter()
                .collect(),
        },
    };
    *managed.policy.0.lock().unwrap() = Some(MembershipStep::Prepare);
    assert_eq!(
        leader.prepare_membership(intent.clone()).await,
        Err(MembershipError::PolicyRefused)
    );
    *managed.policy.0.lock().unwrap() = Some(MembershipStep::Joint);
    leader.prepare_membership(intent.clone()).await.unwrap();
    assert_eq!(
        leader.apply_membership(intent.operation_id, revision).await,
        Err(MembershipError::PolicyRefused)
    );
    assert_eq!(
        leader.view().await.unwrap().effective.revision,
        Some(revision)
    );
    assert_eq!(
        leader
            .transition(vec![BTreeSet::from([managed.id(0)])], revision)
            .await,
        Err(MembershipError::IntentConflict)
    );
    managed.close().await;
}

#[tokio::test]
async fn membership_admission_rechecks_tail_and_survives_cancellation() {
    let group = Group::start(244, 1).await;
    let leader = group.node(0);
    let cluster = leader.replication.as_ref().unwrap();
    let revision = leader.view().await.unwrap().committed.revision.unwrap();
    let peer = Peer {
        identity: PeerIdentity {
            node_id: Uuid::from_u128(345),
            ..group.identities[0]
        },
        addresses: vec![],
    };
    let pause = Pause::default();
    *cluster.pause_membership_submission.lock().unwrap() = Some(pause.clone());
    let (result, ()) = tokio::join!(leader.add_learner(peer.clone(), revision), async {
        tokio::time::timeout(TEST_TIMEOUT, pause.entered.notified())
            .await
            .unwrap();
        // Inject a core append that does not take this adapter lock, as with
        // engine-driven work between preflight and enqueue.
        leader
            .raft
            .client_write(Prepared::local(edit(1)))
            .await
            .unwrap();
        pause.resume.notify_one();
    });
    assert_eq!(result, Err(MembershipError::Unavailable));
    assert_eq!(
        leader.view().await.unwrap().effective.revision,
        Some(revision)
    );
    assert!(!leader.gate_faulted());

    let entered = Arc::new(tokio::sync::Notify::new());
    let (release, receiver) = std::sync::mpsc::channel();
    let notify = entered.clone();
    leader
        .database
        .run(move |handle| {
            handle.fault = Some(crate::tests::Fault::Pause {
                point: crate::tests::Point::BeforeMembershipAppend,
                entered: notify,
                release: Arc::new(StateLock::new(Some(receiver))),
            });
            Ok(())
        })
        .await
        .unwrap();
    let mut add = Box::pin(leader.add_learner(peer.clone(), revision));
    tokio::select! {
        result = &mut add => panic!("membership did not reach storage: {result:?}"),
        result = tokio::time::timeout(TEST_TIMEOUT, entered.notified()) => result.unwrap(),
    }
    drop(add);
    assert!(cluster.authority.try_lock().is_err());
    release.send(()).unwrap();
    leader
        .raft
        .wait(Some(TEST_TIMEOUT))
        .metrics(
            |metrics| {
                metrics
                    .committed_membership_config
                    .get_node(&peer.identity.node_id)
                    .is_some()
            },
            "cancelled membership still commits",
        )
        .await
        .unwrap();
    assert!(!leader.gate_faulted());
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn uncommitted_membership_fork_never_yields_trust_evidence() {
    let seed = 245;
    println!("seed {seed}: fork an uncommitted joint membership");
    let group = Group::start_group(seed, 3, GateMode::Test, true).await;
    let old = group.node(0);
    group.gates[0]
        .postpone_campaign
        .store(true, Ordering::Release);
    let revision = old.view().await.unwrap().committed.revision.unwrap();
    let intent = MembershipIntent {
        operation_id: Uuid::from_u128(402),
        expected_revision: revision,
        change: MembershipChange::Transition {
            voters: BTreeSet::from([group.id(0), group.id(1)]),
            departing: [(group.id(2), DepartingVoter::Remove)]
                .into_iter()
                .collect(),
        },
    };
    let prepared = old.prepare_membership(intent.clone()).await.unwrap();
    group.applied(1, prepared.index).await;
    group.applied(2, prepared.index).await;
    let cluster = old.replication.as_ref().unwrap();
    let pause = Pause::default();
    *cluster.pause_membership_submission.lock().unwrap() = Some(pause.clone());
    let mut flushes = old.database.flushed_appends();
    flushes.borrow_and_update();
    let (result, fork) = tokio::join!(old.apply_membership(intent.operation_id, revision), async {
        tokio::time::timeout(TEST_TIMEOUT, pause.entered.notified())
            .await
            .unwrap();
        for index in 1..3 {
            group.network.cut(group.id(0), group.id(index), true);
            group.network.cut(group.id(index), group.id(0), true);
        }
        pause.resume.notify_one();
        let log_id = tokio::time::timeout(
            TEST_TIMEOUT,
            flushes.wait_for(|id| id.is_some_and(|id| id.index > prepared.index)),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        let fork = LogPosition::from_log_id(&log_id);
        assert_eq!(
            old.committed_trust_evidence(fork).await,
            Err(MembershipError::EvidenceUnavailable)
        );
        fork
    });
    assert_eq!(result, Err(MembershipError::Unavailable));
    let leader = group.leader(0).await;
    assert_ne!(leader, 0);
    group.node(leader).propose(edit(1)).await.unwrap();
    for index in 1..3 {
        group.network.cut(group.id(0), group.id(index), false);
        group.network.cut(group.id(index), group.id(0), false);
    }
    group.converge(leader).await;
    assert_eq!(
        old.committed_trust_evidence(fork).await,
        Err(MembershipError::EvidenceUnavailable)
    );
    assert_eq!(old.view().await.unwrap().committed.revision, Some(revision));
    assert!(!old.gate_faulted());
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn abort_releases_a_stalled_membership_intent() {
    let group = Group::start_group(246, 1, GateMode::Test, true).await;
    let leader = group.node(0);
    let revision = leader.view().await.unwrap().committed.revision.unwrap();
    let peer = Peer {
        identity: PeerIdentity {
            node_id: Uuid::from_u128(350),
            ..group.identities[0]
        },
        addresses: Vec::new(),
    };
    let grant = MembershipIntent {
        operation_id: Uuid::from_u128(600),
        expected_revision: revision,
        change: MembershipChange::AddLearner {
            peer: peer.clone(),
            ca: control_ca(1),
            leaf_spki: Some(fresh_leaf_pin()),
            endpoints: Vec::new(),
        },
    };
    leader.prepare_membership(grant.clone()).await.unwrap();
    leader
        .apply_membership(grant.operation_id, revision)
        .await
        .unwrap();
    let revision = leader.view().await.unwrap().committed.revision.unwrap();
    let promotion = MembershipIntent {
        operation_id: Uuid::from_u128(601),
        expected_revision: revision,
        change: MembershipChange::Transition {
            voters: BTreeSet::from([group.id(0), peer.identity.node_id]),
            departing: Default::default(),
        },
    };
    let prepared = leader.prepare_membership(promotion.clone()).await.unwrap();
    assert_eq!(
        leader
            .apply_membership(promotion.operation_id, revision)
            .await,
        Err(MembershipError::LearnerBehind)
    );
    *group.policy.0.lock().unwrap() = Some(MembershipStep::Abort);
    assert_eq!(
        leader
            .abort_membership(promotion.operation_id, prepared)
            .await,
        Err(MembershipError::PolicyRefused)
    );
    *group.policy.0.lock().unwrap() = None;
    let receipt = leader
        .abort_membership(promotion.operation_id, prepared)
        .await
        .unwrap();
    assert!(receipt.aborted);
    assert_eq!(
        leader
            .abort_membership(promotion.operation_id, prepared)
            .await
            .unwrap(),
        receipt
    );
    assert_eq!(
        leader
            .apply_membership(promotion.operation_id, revision)
            .await,
        Ok(receipt)
    );
    let removal = MembershipIntent {
        operation_id: Uuid::from_u128(602),
        expected_revision: revision,
        change: MembershipChange::RemoveLearner {
            identity: peer.identity,
        },
    };
    leader.prepare_membership(removal.clone()).await.unwrap();
    leader
        .apply_membership(removal.operation_id, revision)
        .await
        .unwrap();
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn retained_evidence_keeps_evicted_anchor_and_receipts_remain_bounded() {
    let group = Group::start_group(247, 1, GateMode::Test, true).await;
    let leader = group.node(0);
    let mut revision = leader.view().await.unwrap().committed.revision.unwrap();
    let peer = Peer {
        identity: PeerIdentity {
            node_id: Uuid::from_u128(351),
            ..group.identities[0]
        },
        addresses: Vec::new(),
    };
    for seq in 0..129u128 {
        let intent = MembershipIntent {
            operation_id: Uuid::from_u128(700 + seq),
            expected_revision: revision,
            change: if seq % 2 == 0 {
                MembershipChange::AddLearner {
                    peer: peer.clone(),
                    ca: control_ca(1),
                    leaf_spki: Some(fresh_leaf_pin()),
                    endpoints: Vec::new(),
                }
            } else {
                MembershipChange::RemoveLearner {
                    identity: peer.identity,
                }
            },
        };
        leader.prepare_membership(intent.clone()).await.unwrap();
        leader
            .apply_membership(intent.operation_id, revision)
            .await
            .unwrap();
        revision = leader.view().await.unwrap().committed.revision.unwrap();
    }
    leader
        .database
        .run(|handle| {
            let state = control_state(&handle.connection)?;
            assert_eq!(state.receipts.len(), 128);
            assert!(state
                .receipts
                .values()
                .all(|(intent, ..)| intent.operation_id != Uuid::from_u128(700)));
            assert_eq!(state.evidence.len(), 16);
            let evidence = state.evidence.first_key_value().unwrap().1;
            let predecessor = evidence.predecessor.as_ref().unwrap();
            assert!(!state
                .evidence
                .contains_key(&predecessor.revision.unwrap().index));
            assert!(evidence
                .predecessor_trust_bundle
                .as_ref()
                .unwrap()
                .contains_key(&Uuid::from_u128(100)));
            Ok(())
        })
        .await
        .unwrap();
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn managed_rotation_requires_resolving_unpromoted_learners() {
    let group = Group::start_group(250, 3, GateMode::Test, true).await;
    let leader = group.node(0);
    group
        .applied(1, leader.health().await.unwrap().last_applied.unwrap())
        .await;
    let initial = leader.view().await.unwrap().committed.revision.unwrap();
    let demotion = MembershipIntent {
        operation_id: Uuid::from_u128(950),
        expected_revision: initial,
        change: MembershipChange::Transition {
            voters: BTreeSet::from([group.id(0), group.id(1)]),
            departing: [(group.id(2), DepartingVoter::RetainLearner { keep_ca: true })]
                .into_iter()
                .collect(),
        },
    };
    leader.prepare_membership(demotion.clone()).await.unwrap();
    let receipt = apply_test_membership(leader, demotion.operation_id, initial)
        .await
        .unwrap();
    let evidence = leader
        .committed_trust_evidence(receipt.position)
        .await
        .unwrap();
    assert!(evidence.configuration.learners.contains_key(&group.id(2)));
    assert!(evidence.trust_bundle.contains_key(&group.id(2)));
    let revision = leader.view().await.unwrap().committed.revision.unwrap();
    let rotation = MembershipIntent {
        operation_id: Uuid::from_u128(951),
        expected_revision: revision,
        change: MembershipChange::Transition {
            voters: BTreeSet::from([group.id(0)]),
            departing: [(group.id(1), DepartingVoter::Remove)]
                .into_iter()
                .collect(),
        },
    };
    assert_eq!(
        leader.prepare_membership(rotation).await,
        Err(MembershipError::StaleLearner)
    );
    assert!(leader.view().await.unwrap().pending.is_none());
    let remove = MembershipIntent {
        operation_id: Uuid::from_u128(952),
        expected_revision: revision,
        change: MembershipChange::RemoveLearner {
            identity: group.identities[2],
        },
    };
    leader.prepare_membership(remove.clone()).await.unwrap();
    let receipt = leader
        .apply_membership(remove.operation_id, revision)
        .await
        .unwrap();
    let rotation = MembershipIntent {
        operation_id: Uuid::from_u128(953),
        expected_revision: Revision {
            index: receipt.position.index,
            term: receipt.position.term,
            leader: receipt.position.leader,
        },
        change: MembershipChange::Transition {
            voters: BTreeSet::from([group.id(0)]),
            departing: [(
                group.id(1),
                DepartingVoter::RetainLearner { keep_ca: false },
            )]
            .into_iter()
            .collect(),
        },
    };
    leader.prepare_membership(rotation.clone()).await.unwrap();
    let receipt = apply_test_membership(leader, rotation.operation_id, rotation.expected_revision)
        .await
        .unwrap();
    let evidence = leader
        .committed_trust_evidence(receipt.position)
        .await
        .unwrap();
    assert!(evidence.configuration.learners.contains_key(&group.id(1)));
    assert!(!evidence.trust_bundle.contains_key(&group.id(1)));
    assert!(!evidence.configuration.peers.contains_key(&group.id(2)));
    assert_eq!(
        evidence.configuration.voter_sets,
        vec![BTreeSet::from([group.id(0)])]
    );
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn committed_endpoint_update_supplies_the_leader_api_address() {
    let group = Group::start_group(251, 1, GateMode::Test, true).await;
    let leader = group.node(0);
    assert_eq!(leader.leader_barrier().await.unwrap().api_address, None);
    let revision = leader.view().await.unwrap().committed.revision.unwrap();
    let targets = ControlEndpoints {
        replication: vec!["127.0.0.1:18181".parse().unwrap()],
        enrolment: vec!["127.0.0.1:18182".parse().unwrap()],
        api: Some("127.0.0.1:18183".parse().unwrap()),
    };
    let intent = MembershipIntent {
        operation_id: Uuid::from_u128(952),
        expected_revision: revision,
        change: MembershipChange::UpdateEndpoints {
            identity: group.identities[0],
            endpoints: targets.clone(),
            leaf_spki: Some(rcgen::PublicKeyData::subject_public_key_info(
                &rcgen::KeyPair::generate().unwrap(),
            )),
        },
    };
    leader.prepare_membership(intent.clone()).await.unwrap();
    let receipt = leader
        .apply_membership(intent.operation_id, revision)
        .await
        .unwrap();
    let evidence = leader
        .committed_trust_evidence(receipt.position)
        .await
        .unwrap();
    assert_eq!(
        evidence.configuration.peers[&group.id(0)].addresses,
        targets.replication
    );
    assert_eq!(
        evidence.configuration.endpoints[&group.id(0)],
        targets.enrolment
    );
    assert_eq!(
        evidence
            .configuration
            .api_endpoints
            .get(&group.id(0))
            .copied(),
        targets.api
    );
    let encoded = serde_json::to_vec(&evidence.configuration).unwrap();
    assert_eq!(
        serde_json::from_slice::<Configuration>(&encoded).unwrap(),
        evidence.configuration
    );
    let mut changed = evidence.clone();
    changed.configuration.api_endpoints.clear();
    assert_ne!(
        evidence.checkpoint_bytes(None).unwrap(),
        changed.checkpoint_bytes(None).unwrap()
    );
    let view = leader.view().await.unwrap();
    assert_eq!(view.committed, evidence.configuration);
    assert_eq!(view.effective, evidence.configuration);
    assert_eq!(
        leader.applied_trust().borrow().endpoints[&group.id(0)],
        targets
    );
    let barrier = leader.leader_barrier().await.unwrap();
    assert_eq!(barrier.leader, group.identities[0]);
    assert_eq!(barrier.api_address, targets.api);
    assert!(barrier.through.index >= receipt.position.index);
    group.close().await;
}

impl Group {
    async fn stage_test_learner(&mut self, leader: usize) -> usize {
        let index = self.identities.len();
        self.identities.push(PeerIdentity {
            node_id: Uuid::from_u128(100 + index as u128),
            ..self.identities[leader]
        });
        self.gates.push(Arc::new(TestGate::default()));
        self.vouch_disabled.push(Arc::default());
        let peer = self.peer(index);
        let mut options = self.options(index);
        options.seed_peers = vec![self.peer(leader)];
        println!("seed {}: opening learner {index}", self.seed);
        let learner =
            SqliteStore::create_replicated_learner(self.path(index), self.marker(index), options)
                .await
                .unwrap();
        println!("seed {}: learner {index} opened", self.seed);
        self.nodes.push(Some(learner));
        let store = self.node(leader);
        let revision = store.view().await.unwrap().committed.revision.unwrap();
        let intent = MembershipIntent {
            operation_id: Uuid::from_u128(4_600 + index as u128),
            expected_revision: revision,
            change: MembershipChange::AddLearner {
                peer,
                ca: control_ca(index),
                endpoints: Vec::new(),
                leaf_spki: Some(rcgen::PublicKeyData::subject_public_key_info(
                    &rcgen::KeyPair::generate().unwrap(),
                )),
            },
        };
        store.prepare_membership(intent.clone()).await.unwrap();
        println!("seed {}: learner {index} intent prepared", self.seed);
        let receipt = store
            .apply_membership(intent.operation_id, revision)
            .await
            .unwrap();
        println!(
            "seed {}: learner {index} admission committed at {}",
            self.seed, receipt.position.index
        );
        if self.identities.len() > 2 {
            // The test starts from an admitted learner with the preceding roster.
            // Install that known image before scheduling voter promotion and failure.
            let vote = store
                .raft
                .with_raft_state(|state| *state.vote_ref())
                .await
                .unwrap();
            let image = snapshot::build(&store.database).await.unwrap();
            self.node(index)
                .raft
                .install_full_snapshot(vote, image)
                .await
                .unwrap();
        }
        self.applied(index, receipt.position.index).await;
        index
    }
}

#[tokio::test(start_paused = true)]
async fn archived_checkpoint_survives_replacement_of_the_only_old_voter() {
    let seed = 261;
    let mut group = Group::start_group(seed, 1, GateMode::Test, true).await;
    let original = group
        .node(0)
        .view()
        .await
        .unwrap()
        .committed
        .revision
        .unwrap();
    let index = group.stage_test_learner(0).await;
    let store = group.node(0);
    let revision = store.view().await.unwrap().committed.revision.unwrap();
    let intent = MembershipIntent {
        operation_id: Uuid::from_u128(4_699),
        expected_revision: revision,
        change: MembershipChange::Transition {
            voters: BTreeSet::from([group.id(index)]),
            departing: BTreeMap::from([(group.id(0), DepartingVoter::Remove)]),
        },
    };
    store.prepare_membership(intent.clone()).await.unwrap();
    assert_eq!(
        store.apply_membership(intent.operation_id, revision).await,
        Err(MembershipError::CheckpointRequired(log_position(revision)))
    );
    assert_eq!(
        store.view().await.unwrap().checkpoint_blocker,
        Some(log_position(revision))
    );
    let joint = store.view().await.unwrap().committed.revision.unwrap();
    assert_eq!(
        store
            .archive_trust_checkpoint(TrustCheckpointArchive {
                position: log_position(revision),
                signatures: BTreeMap::from([(group.id(0), vec![0x42])]),
            })
            .await,
        Err(MembershipError::InvalidConfiguration)
    );
    archive_test_checkpoint(store, log_position(revision))
        .await
        .unwrap();
    assert_eq!(
        store.apply_membership(intent.operation_id, joint).await,
        Err(MembershipError::CheckpointRequired(log_position(joint)))
    );
    archive_test_checkpoint(store, log_position(joint))
        .await
        .unwrap();
    let archive_position = store.health().await.unwrap().last_applied.unwrap();
    group.applied(index, archive_position).await;
    let receipt = store
        .apply_membership(intent.operation_id, joint)
        .await
        .unwrap();
    group.applied(index, receipt.position.index).await;
    group.stop(0).await;
    let survivor = group.node(index);
    let first = survivor
        .committed_trust_evidence(log_position(revision))
        .await
        .unwrap();
    let last = survivor
        .committed_trust_evidence(log_position(joint))
        .await
        .unwrap();
    assert_eq!(first.predecessor.as_ref().unwrap().revision, Some(original));
    assert_eq!(
        first
            .archived_signatures
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        vec![group.id(0)]
    );
    assert!(super::archive::valid_signatures(
        &last,
        &last.archived_signatures
    ));
    let image = snapshot::build(&survivor.database).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let marker = StoreMarker {
        node_id: Uuid::from_u128(400),
        ..survivor.marker()
    };
    let restored = SqliteStore::create_empty_member(dir.path().join("store.db"), marker)
        .await
        .unwrap();
    snapshot::install(&restored.database, image.meta, image.snapshot)
        .await
        .unwrap();
    assert_eq!(
        restored
            .committed_trust_evidence(log_position(joint))
            .await
            .unwrap(),
        last
    );
    restored.shutdown().await.unwrap();
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn departing_failed_voter_does_not_block_promotion() {
    let seed = 262;
    let mut group = Group::start_group(seed, 3, GateMode::Test, true).await;
    println!("seed {seed}: initial majority established");
    let learner = group.stage_test_learner(0).await;
    let store = group.node(0);
    let revision = store.view().await.unwrap().committed.revision.unwrap();
    group.applied(2, revision.index).await;
    let intent = MembershipIntent {
        operation_id: Uuid::from_u128(4_698),
        expected_revision: revision,
        change: MembershipChange::Transition {
            voters: BTreeSet::from([group.id(0), group.id(2), group.id(learner)]),
            departing: BTreeMap::from([(group.id(1), DepartingVoter::Remove)]),
        },
    };
    println!("seed {seed}: learner admitted, stopping departing voter");
    group.stop(1).await;
    println!("seed {seed}: departing voter stopped");
    let store = group.node(0);
    store.prepare_membership(intent.clone()).await.unwrap();
    println!("seed {seed}: prepared replacement");
    let receipt = apply_test_membership(store, intent.operation_id, revision)
        .await
        .unwrap();
    println!("seed {seed}: replacement applied");
    let evidence = store
        .committed_trust_evidence(receipt.position)
        .await
        .unwrap();
    assert!(!evidence.configuration.peers.contains_key(&group.id(1)));
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn leaf_rotation_waits_for_offline_learner_to_apply_overlap() {
    let seed = 263;
    let mut group = Group::start_group(seed, 1, GateMode::Test, true).await;
    let pin =
        || rcgen::PublicKeyData::subject_public_key_info(&rcgen::KeyPair::generate().unwrap());
    let old = test_leaf_pin(0);
    let new = pin();
    let update = |revision, leaf_spki, operation_id, identity| MembershipIntent {
        operation_id: Uuid::from_u128(operation_id),
        expected_revision: revision,
        change: MembershipChange::UpdateEndpoints {
            identity,
            endpoints: ControlEndpoints::default(),
            leaf_spki: Some(leaf_spki),
        },
    };
    let index = group.stage_test_learner(0).await;
    group.stop(index).await;
    let store = group.node(0);
    let revision = store.view().await.unwrap().committed.revision.unwrap();
    let change = update(revision, new.clone(), 4_691, group.identities[0]);
    let staged = store.prepare_membership(change.clone()).await.unwrap();
    assert_eq!(
        store.apply_membership(change.operation_id, revision).await,
        Err(MembershipError::LearnerBehind)
    );
    assert_eq!(store.applied_trust().borrow().leaf_pins[&group.id(0)], old);
    assert_eq!(
        store.applied_trust().borrow().alternate_leaf_pins[&group.id(0)],
        new
    );

    group.restart(index).await;
    group.applied(index, staged.index).await;
    let store = group.node(0);
    let receipt = store
        .apply_membership(change.operation_id, revision)
        .await
        .unwrap();
    let trust = store.applied_trust();
    assert_eq!(trust.borrow().leaf_pins[&group.id(0)], new);
    assert_eq!(trust.borrow().alternate_leaf_pins[&group.id(0)], old);
    let rotation = store.view().await.unwrap().committed.revision.unwrap();
    assert_eq!(rotation.index, receipt.position.index);
    let retire = MembershipIntent {
        operation_id: Uuid::from_u128(4_692),
        expected_revision: rotation,
        change: MembershipChange::RetireLeafPin {
            identity: group.identities[0],
            rotation,
        },
    };
    store.prepare_membership(retire.clone()).await.unwrap();
    assert_eq!(
        store.apply_membership(retire.operation_id, rotation).await,
        Err(MembershipError::LeafKeyInactive)
    );
    group.network.set_active_leaf_pin(group.id(0), new.clone());
    let retired = store
        .apply_membership(retire.operation_id, rotation)
        .await
        .unwrap();
    group.applied(index, retired.position.index).await;
    for index in [0, index] {
        let store = group.node(index);
        let watch = store.applied_trust();
        assert_eq!(watch.borrow().leaf_pins[&group.id(0)], new);
        assert!(!watch
            .borrow()
            .alternate_leaf_pins
            .contains_key(&group.id(0)));
    }
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn aborted_receipt_and_endpoint_survive_new_leader_and_snapshot() {
    let seed = 264;
    let mut group = Group::start_group(seed, 3, GateMode::Test, true).await;
    let store = group.node(0);
    let revision = store.view().await.unwrap().committed.revision.unwrap();
    let address = "127.0.0.1:9301".parse().unwrap();
    let endpoint = MembershipIntent {
        operation_id: Uuid::from_u128(4_710),
        expected_revision: revision,
        change: MembershipChange::UpdateEndpoints {
            identity: group.identities[1],
            endpoints: ControlEndpoints {
                api: Some(address),
                ..ControlEndpoints::default()
            },
            leaf_spki: None,
        },
    };
    store.prepare_membership(endpoint.clone()).await.unwrap();
    store
        .apply_membership(endpoint.operation_id, revision)
        .await
        .unwrap();
    let revision = store.view().await.unwrap().committed.revision.unwrap();
    let change = MembershipIntent {
        operation_id: Uuid::from_u128(4_711),
        expected_revision: revision,
        change: MembershipChange::Transition {
            voters: BTreeSet::from([group.id(0), group.id(1)]),
            departing: BTreeMap::from([(group.id(2), DepartingVoter::Remove)]),
        },
    };
    let prepared = store.prepare_membership(change.clone()).await.unwrap();
    let aborted = store
        .abort_membership(change.operation_id, prepared)
        .await
        .unwrap();
    group.applied(1, aborted.position.index).await;
    group.applied(2, aborted.position.index).await;
    group.gates[2]
        .postpone_campaign
        .store(true, Ordering::Release);
    group.stop(0).await;
    assert_eq!(group.leader(0).await, 1, "seed {seed}");
    let leader = group.node(1);
    let barrier = leader.leader_barrier().await.unwrap();
    assert_eq!(barrier.leader, group.identities[1]);
    assert_eq!(barrier.api_address, Some(address));
    assert_eq!(
        leader
            .abort_membership(change.operation_id, prepared)
            .await
            .unwrap(),
        aborted
    );

    let image = snapshot::build(&leader.database).await.unwrap();
    let directory = tempfile::tempdir().unwrap();
    let identity = PeerIdentity {
        node_id: Uuid::from_u128(405),
        ..barrier.leader
    };
    let marker = StoreMarker {
        node_id: identity.node_id,
        ..leader.marker()
    };
    let mut replica_options = ReplicationOptions::new(group.network.attach(identity).unwrap());
    replica_options.seed_peers = vec![group.peer(1)];
    let restored = SqliteStore::create_replicated_learner(
        directory.path().join("store.db"),
        marker,
        replica_options,
    )
    .await
    .unwrap();
    snapshot::install(&restored.database, image.meta, image.snapshot)
        .await
        .unwrap();
    assert_eq!(
        restored
            .abort_membership(change.operation_id, prepared)
            .await
            .unwrap(),
        aborted
    );
    restored.shutdown().await.unwrap();
    group.close().await;
}

struct UnexpectedDomainEffect;

impl MembershipDomainEffect for UnexpectedDomainEffect {
    fn version(&self) -> &str {
        "mismatched-fixture/1"
    }

    fn eligible_learner(
        &self,
        _: Option<&canaveral_domain::Node>,
        _: &Peer,
        _: &canaveral_domain::PublicControlCa,
        _: Option<&[u8]>,
    ) -> bool {
        true
    }

    fn remove_control_authority(
        &self,
        _: &mut dyn canaveral_domain::Transaction,
        _: PeerIdentity,
        _: LogPosition,
    ) -> canaveral_domain::StorageResult<()> {
        panic!("mismatched code must not execute")
    }
}

#[tokio::test(start_paused = true)]
async fn replica_refuses_membership_with_a_different_domain_effect_version() {
    let seed = 265;
    let mut group = Group::start_group(seed, 3, GateMode::Test, true).await;
    let before = group
        .node(0)
        .view()
        .await
        .unwrap()
        .committed
        .revision
        .unwrap();
    group.stop(2).await;
    group
        .restart_with_effect(2, Some(Arc::new(UnexpectedDomainEffect)))
        .await;
    let intent = MembershipIntent {
        operation_id: Uuid::from_u128(4_712),
        expected_revision: before,
        change: MembershipChange::UpdateEndpoints {
            identity: group.identities[0],
            endpoints: ControlEndpoints::default(),
            leaf_spki: None,
        },
    };
    let leader = group.node(0);
    let prepared = leader.prepare_membership(intent.clone()).await.unwrap();
    group.applied(2, prepared.index).await;
    let successful = leader
        .apply_membership(intent.operation_id, before)
        .await
        .unwrap();
    group.applied(1, successful.position.index).await;
    let victim = group.node(2);
    victim
        .raft
        .wait(Some(TEST_TIMEOUT))
        .metrics(
            |metrics| metrics.state == ServerState::Shutdown,
            "domain effect mismatch stops affected replica",
        )
        .await
        .unwrap();
    assert_eq!(
        victim.health().await.unwrap().last_applied,
        Some(prepared.index)
    );
    assert_eq!(
        victim.committed_trust_evidence(successful.position).await,
        Err(MembershipError::EvidenceUnavailable)
    );
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn managed_membership_scripts_match_the_durable_model() {
    for seed in review_seed(266)..review_seed(266) + 3 {
        seeded_managed_membership_round(seed).await;
    }
}

async fn seeded_managed_membership_round(seed: u64) {
    let mut group = Group::start_group(seed, 3, GateMode::Test, true).await;
    let mut voters = BTreeSet::from([group.id(0), group.id(1), group.id(2)]);
    let removal_step = seed % 2;
    let restart_step = mix(seed) % 2;
    for step in 0..2 {
        let old = voters.clone();
        let departed = if step == removal_step {
            let eligible: Vec<_> = voters
                .iter()
                .copied()
                .filter(|id| *id != group.id(0))
                .collect();
            let index = (mix(seed + step + 1) % eligible.len() as u64) as usize;
            let id = eligible[index];
            voters.remove(&id);
            BTreeMap::from([(id, DepartingVoter::Remove)])
        } else {
            let learner = group.stage_test_learner(0).await;
            voters.insert(group.id(learner));
            BTreeMap::new()
        };

        if step == restart_step {
            let restarting = (1..group.nodes.len())
                .find(|&index| group.nodes[index].is_some() && voters.contains(&group.id(index)))
                .unwrap();
            println!("seed {seed}, step {step}: restarting voter {restarting}");
            group.stop(restarting).await;
            group.restart(restarting).await;
        }
        println!("seed {seed}, step {step}: {old:?} -> {voters:?}");
        let store = group.node(0);
        let revision = store.view().await.unwrap().committed.revision.unwrap();
        for index in 0..group.nodes.len() {
            if group.nodes[index].is_some() {
                group.applied(index, revision.index).await;
                assert_durable_voters(&group, index, vec![old.clone()]).await;
            }
        }
        let intent = MembershipIntent {
            operation_id: Uuid::from_u128(4_730 + u128::from(step)),
            expected_revision: revision,
            change: MembershipChange::Transition {
                voters: voters.clone(),
                departing: departed.clone(),
            },
        };
        store.prepare_membership(intent.clone()).await.unwrap();
        assert!(matches!(
            store.apply_membership(intent.operation_id, revision).await,
            Err(MembershipError::CheckpointRequired(_))
        ));
        let joint = store.view().await.unwrap().committed.revision.unwrap();
        for index in 0..group.nodes.len() {
            if group.nodes[index].is_some() {
                group.applied(index, joint.index).await;
                assert_durable_voters(&group, index, vec![old.clone(), voters.clone()]).await;
            }
        }
        let receipt = apply_test_membership(store, intent.operation_id, joint)
            .await
            .unwrap();
        for index in 0..group.nodes.len() {
            if group.nodes[index].is_none() {
                continue;
            }
            if departed.contains_key(&group.id(index)) {
                let old = old.clone();
                let final_set = voters.clone();
                group
                    .node(index)
                    .database
                    .run(move |handle| {
                        let membership: crate::raft::Membership = crate::database::raft_state(
                            &handle.connection,
                            crate::raft::MEMBERSHIP,
                        )?
                        .unwrap();
                        let revision = membership.log_id().unwrap();
                        let expected = if revision.index == receipt.position.index {
                            vec![final_set]
                        } else {
                            assert_eq!(
                                revision.index, joint.index,
                                "seed {seed}, departing node {index}"
                            );
                            vec![old, final_set]
                        };
                        assert_eq!(
                            membership.get_joint_config(),
                            &expected,
                            "seed {seed}, departing node {index}"
                        );
                        Ok(())
                    })
                    .await
                    .unwrap();
                group.stop(index).await;
            } else {
                group.applied(index, receipt.position.index).await;
                assert_durable_voters(&group, index, vec![voters.clone()]).await;
            }
        }
    }
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn inherited_intent_cannot_authorize_a_leader_command() {
    use canaveral_domain::{Reader, RecordKey};
    let seed = 257;
    let group = Group::start_group(seed, 3, GateMode::Test, false).await;
    let source = group.node(0);
    let command = leader_test_command();
    let Command::V2(body) = &command;
    let canaveral_domain::Mutation::SignIn { verifier, .. } = body.mutation else {
        unreachable!();
    };
    assert_eq!(
        group.node(2).propose(command.clone()).await.unwrap(),
        rejected_leader_command()
    );
    let authority = source.leader_command_authority().await.unwrap();
    let baseline = source.health().await.unwrap().last_applied.unwrap();
    let mut follower_flushed = group.node(1).database.flushed_appends();
    for index in 1..3 {
        group.gates[index]
            .postpone_campaign
            .store(true, Ordering::Release);
        group.network.cut(group.id(index), group.id(0), true);
    }
    group.network.cut(group.id(0), group.id(2), true);
    let (result, inherited) = tokio::join!(
        source.propose_leader_command(authority, command.clone()),
        async {
            let inherited = tokio::time::timeout(
                TEST_TIMEOUT,
                follower_flushed.wait_for(|id| id.is_some_and(|id| id.index > baseline)),
            )
            .await
            .unwrap_or_else(|_| panic!("seed {seed}: successor never stored the old intent"))
            .unwrap()
            .unwrap();
            assert_eq!(source.health().await.unwrap().last_applied, Some(baseline));
            group.network.cut(group.id(0), group.id(1), true);
            group.gates[1]
                .postpone_campaign
                .store(false, Ordering::Release);
            assert_eq!(
                group.leader(0).await,
                1,
                "seed {seed}: the successor must own the intent"
            );
            inherited
        },
    );
    assert_eq!(result.unwrap_err(), StoreError::Unavailable);
    let successor = group.node(1);
    let next = successor.leader_command_authority().await.unwrap();
    assert!(next.term > authority.term);
    assert_eq!(
        successor
            .propose_leader_command(authority, command.clone())
            .await
            .unwrap_err(),
        StoreError::Unavailable
    );

    // Inject an old-term confirmation through the test-only raw Raft seam.
    // The effect must also be refused by apply, independently of admission.
    let lane = successor.replication.as_ref().unwrap();
    let intent = LogPosition::from_log_id(&inherited);
    let payload = Prepared::LeaderConfirmation {
        intent,
        request: Box::new(LeaderCommand {
            authority,
            command: command.clone(),
        }),
    };
    let (mut responses, first) = lane.submit_batch(vec![payload]).await.unwrap();
    let result = match first {
        Some(first) => first,
        None => futures_util::StreamExt::next(&mut responses).await,
    }
    .unwrap()
    .unwrap()
    .unwrap();
    assert_eq!(result.response, Some(rejected_leader_command()));

    for index in 1..3 {
        group.network.cut(group.id(index), group.id(0), false);
        group.network.cut(group.id(0), group.id(index), false);
    }
    for index in 0..3 {
        group.applied(index, result.log_id.index).await;
        assert!(
            group
                .node(index)
                .database
                .snapshot(move |rows| rows.get(&RecordKey::Session(verifier)))
                .await
                .unwrap()
                .is_none(),
            "seed {seed}: node {index} applied the command without same-term proof",
        );
        assert_eq!(
            group
                .node(index)
                .update_gate_state(|state| state.get("leader-command-cutoff"))
                .await
                .unwrap(),
            None,
            "seed {seed}: node {index} applied inherited authority"
        );
    }

    let receipt = successor
        .propose_leader_command(next, command)
        .await
        .unwrap();
    assert_eq!(receipt.authority, next);
    assert_eq!(receipt.intent.term, receipt.applied.term);
    assert!(matches!(
        receipt.outcome,
        Outcome::V1(canaveral_domain::Applied::Session(_))
    ));
    for index in 0..3 {
        group.applied(index, receipt.applied.index).await;
        assert_eq!(
            group
                .node(index)
                .update_gate_state(|state| state.get("leader-command-cutoff"))
                .await
                .unwrap(),
            Some(receipt.applied.index.to_be_bytes().to_vec())
        );
    }
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn leader_command_apply_rolls_back_local_cutoff() {
    println!(
        "seed {}: roll back the gate and domain outcome together",
        review_seed(258)
    );
    use canaveral_domain::{Reader, RecordKey};
    let group = Group::start_group(review_seed(258), 1, GateMode::Test, false).await;
    let store = group.node(0);
    let command = leader_test_command();
    let Command::V2(body) = &command;
    let canaveral_domain::Mutation::SignIn { verifier, .. } = body.mutation else {
        unreachable!();
    };
    let authority = store.leader_command_authority().await.unwrap();
    let before = store.health().await.unwrap().last_applied.unwrap();
    store
        .update_gate_state(|state| state.put("leader-command-fault", b"yes"))
        .await
        .unwrap();
    assert_eq!(
        store
            .propose_leader_command(authority, command)
            .await
            .unwrap_err(),
        StoreError::Unavailable
    );
    assert_eq!(store.health().await.unwrap().last_applied, Some(before + 1));
    assert_eq!(
        store
            .update_gate_state(|state| state.get("leader-command-cutoff"))
            .await
            .unwrap(),
        None
    );
    assert!(store
        .database
        .snapshot(move |rows| rows.get(&RecordKey::Session(verifier)))
        .await
        .unwrap()
        .is_none());
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn leader_command_can_confirm_after_an_intent_snapshot() {
    println!(
        "seed {}: restore and confirm the exact pending intent",
        review_seed(259)
    );
    let group = Group::start_group(review_seed(259), 1, GateMode::Test, false).await;
    let store = group.node(0);
    let command = leader_test_command();
    let authority = store.leader_command_authority().await.unwrap();
    let request = Box::new(LeaderCommand { authority, command });
    let staged = store
        .raft
        .client_write(Prepared::LeaderIntent(request.clone()))
        .await
        .unwrap();
    assert!(staged.data.is_none());
    let intent = LogPosition::from_log_id(&staged.log_id);

    store.raft.trigger().snapshot().await.unwrap();
    store
        .raft
        .wait(Some(TEST_TIMEOUT))
        .metrics(
            |metrics| metrics.snapshot.is_some_and(|id| id.index >= intent.index),
            "snapshot covers staged command",
        )
        .await
        .unwrap();
    store.raft.trigger().purge_log(intent.index).await.unwrap();
    store
        .raft
        .wait(Some(TEST_TIMEOUT))
        .metrics(
            |metrics| metrics.purged.is_some_and(|id| id.index >= intent.index),
            "purge covers staged command",
        )
        .await
        .unwrap();

    let image = snapshot::current(&store.database).await.unwrap().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let marker = StoreMarker {
        node_id: Uuid::from_u128(300),
        ..store.marker()
    };
    let restored = SqliteStore::create_empty_member(directory.path().join("store.db"), marker)
        .await
        .unwrap();
    snapshot::install(&restored.database, image.meta, image.snapshot)
        .await
        .unwrap();
    restored
        .database
        .run(move |handle| {
            let pending = super::pending(&handle.connection)?.unwrap();
            assert!(pending.valid(
                marker,
                crate::raft::last_applied(&handle.connection)?.unwrap(),
                &crate::database::raft_state(&handle.connection, crate::raft::MEMBERSHIP)?.unwrap(),
            ));
            assert_eq!(
                crate::raft::last_applied(&handle.connection)?.unwrap(),
                staged.log_id
            );
            Ok(())
        })
        .await
        .unwrap();
    use openraft::storage::RaftStateMachine;
    restored.database.set_gate(
        PeerIdentity::from_marker(marker, 1),
        Arc::new(TestGate::default()),
    );
    let confirmation = crate::raft::LogId::new(
        *staged.log_id.committed_leader_id(),
        staged.log_id.index + 1,
    );
    let entry = crate::raft::Entry {
        log_id: confirmation,
        payload: crate::raft::Payload::Normal(Prepared::LeaderConfirmation {
            intent,
            request: request.clone(),
        }),
    };
    crate::raft::Backend(restored.database.clone())
        .apply(futures_util::stream::iter([Ok((entry, None))]))
        .await
        .unwrap();
    assert_eq!(
        restored
            .update_gate_state(|state| state.get("leader-command-cutoff"))
            .await
            .unwrap(),
        Some(confirmation.index.to_be_bytes().to_vec())
    );
    restored.shutdown().await.unwrap();

    let proof = store
        .raft
        .client_write(Prepared::LeaderConfirmation { intent, request })
        .await
        .unwrap();
    assert!(matches!(
        proof.data,
        Some(Outcome::V1(canaveral_domain::Applied::Session(_)))
    ));
    assert_eq!(
        store
            .update_gate_state(|state| state.get("leader-command-cutoff"))
            .await
            .unwrap(),
        Some(proof.log_id.index.to_be_bytes().to_vec())
    );
    group.close().await;
}

struct EligibleControlFixture;

impl MembershipDomainEffect for EligibleControlFixture {
    fn version(&self) -> &str {
        "test-control-eligibility/1"
    }

    fn eligible_learner(
        &self,
        node: Option<&canaveral_domain::Node>,
        peer: &Peer,
        ca: &canaveral_domain::PublicControlCa,
        _: Option<&[u8]>,
    ) -> bool {
        node.is_some_and(|node| {
            node.cluster.state == canaveral_domain::NodeState::Active
                && node.cluster.incarnation == peer.identity.incarnation
                && node.cluster.roles.control
                && node.cluster.control_ca.as_ref() == Some(ca)
        })
    }

    fn remove_control_authority(
        &self,
        rows: &mut dyn canaveral_domain::Transaction,
        identity: PeerIdentity,
        _: LogPosition,
    ) -> canaveral_domain::StorageResult<()> {
        use canaveral_domain::{Record, Resource};
        let key = test_node_key(identity.node_id);
        let Some(Record::Resource(Resource::Node(mut node))) = rows.get(&key)? else {
            return Err(StoreError::Corrupt);
        };
        node.cluster.roles.control = false;
        node.cluster.control_ca = None;
        rows.put(key, Record::Resource(Resource::Node(node)))
    }
}

fn test_node_key(id: Uuid) -> canaveral_domain::RecordKey {
    use canaveral_domain::{Collection, Object, RecordKey, Subject};
    RecordKey::Subject(Subject::Object(Object {
        collection: Collection::Nodes,
        id,
    }))
}

#[tokio::test(start_paused = true)]
async fn learner_eligibility_and_control_node_writes_share_the_membership_order() {
    use canaveral_domain::{
        Applied, ErrorCode, Mutation, NodeActor, Reader, Record, Resource, Transaction,
    };
    let mut group = Group::start_group(271, 1, GateMode::Test, true).await;
    group.stop(0).await;
    group
        .restart_with_effect(0, Some(Arc::new(EligibleControlFixture)))
        .await;
    assert_eq!(group.leader(usize::MAX).await, 0);
    let leader = group.node(0);
    let local = group.identities[0];
    let peer = Peer {
        identity: PeerIdentity {
            node_id: Uuid::from_u128(4_800),
            ..local
        },
        addresses: Vec::new(),
    };
    let ca = control_ca(1);
    let revision = leader.view().await.unwrap().committed.revision.unwrap();
    let intent = MembershipIntent {
        operation_id: Uuid::from_u128(4_801),
        expected_revision: revision,
        change: MembershipChange::AddLearner {
            peer: peer.clone(),
            ca: ca.clone(),
            leaf_spki: Some(fresh_leaf_pin()),
            endpoints: Vec::new(),
        },
    };
    assert_eq!(
        leader.prepare_membership(intent.clone()).await,
        Err(MembershipError::PolicyRefused)
    );
    assert!(leader.view().await.unwrap().pending.is_none());

    let learner_id = peer.identity.node_id;
    let original = leader
        .database
        .run(move |handle| {
            let tx = handle
                .connection
                .transaction()
                .map_err(crate::database::sql_error)?;
            let mut rows = crate::records::Rows::new(&tx, None);
            let mut node = rows.node(local.node_id)?.unwrap();
            node.id = learner_id;
            node.cluster.control_ca = Some(ca);
            rows.put(
                test_node_key(learner_id),
                Record::Resource(Resource::Node(node.clone())),
            )?;
            tx.commit().map_err(crate::database::sql_error)?;
            Ok(node)
        })
        .await
        .unwrap();
    leader.prepare_membership(intent.clone()).await.unwrap();

    let version = original.version;
    let remove = |seq, node_id| {
        let Command::V2(mut command) = edit(seq);
        command.if_match = Some(version);
        command.mutation = Mutation::RemoveNode {
            node: NodeActor {
                node_id,
                incarnation: peer.identity.incarnation,
            },
            force: true,
        };
        Command::V2(command)
    };
    assert_eq!(
        leader.propose(remove(4_802, learner_id)).await.unwrap(),
        Applied::Rejected(ErrorCode::Forbidden).into()
    );

    assert_eq!(
        leader.propose(remove(4_806, local.node_id)).await.unwrap(),
        Applied::Rejected(ErrorCode::ControlMembershipRequired).into()
    );

    // Model an invalid domain row already present at the admission boundary.
    // The operator must be refused without appending a membership entry.
    let mut ineligible = original.clone();
    ineligible.cluster.roles.control = false;
    leader
        .database
        .run(move |handle| {
            crate::records::Rows::new(&handle.connection, None).put(
                test_node_key(learner_id),
                Record::Resource(Resource::Node(ineligible)),
            )
        })
        .await
        .unwrap();
    let before = leader.health().await.unwrap().last_applied;
    assert_eq!(
        leader.apply_membership(intent.operation_id, revision).await,
        Err(MembershipError::PolicyRefused)
    );
    assert_eq!(leader.health().await.unwrap().last_applied, before);
    assert_eq!(
        leader.view().await.unwrap().effective.revision,
        Some(revision)
    );

    leader
        .database
        .run(move |handle| {
            crate::records::Rows::new(&handle.connection, None).put(
                test_node_key(learner_id),
                Record::Resource(Resource::Node(original)),
            )
        })
        .await
        .unwrap();
    let receipt = leader
        .apply_membership(intent.operation_id, revision)
        .await
        .unwrap();
    assert_eq!(
        leader.propose(remove(4_803, learner_id)).await.unwrap(),
        Applied::Rejected(ErrorCode::ControlMembershipRequired).into()
    );
    let committed = leader
        .committed_trust_evidence(receipt.position)
        .await
        .unwrap();
    assert!(committed.trust_bundle.contains_key(&learner_id));

    let revision = leader.view().await.unwrap().committed.revision.unwrap();
    let unregister = MembershipIntent {
        operation_id: Uuid::from_u128(4_804),
        expected_revision: revision,
        change: MembershipChange::RemoveLearner {
            identity: peer.identity,
        },
    };
    leader.prepare_membership(unregister.clone()).await.unwrap();
    leader
        .apply_membership(unregister.operation_id, revision)
        .await
        .unwrap();
    assert_eq!(
        leader.propose(remove(4_805, learner_id)).await.unwrap(),
        Applied::Empty.into()
    );
    assert!(matches!(
        leader.database.snapshot(move |rows| rows.get(&test_node_key(learner_id))).await.unwrap(),
        Some(Record::Resource(Resource::Node(node))) if node.cluster.state == canaveral_domain::NodeState::Removed
    ));
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn forwarded_node_actors_require_self_or_an_explicit_committed_voter_relay() {
    use canaveral_domain::{Actor, NodeActor};
    let mut group = Group::start_group(272, 2, GateMode::Test, true).await;
    let learner = group.stage_test_learner(0).await;
    let lane = group.node(0).replication.as_ref().unwrap();
    let from = group.identities[1];
    let learner_identity = group.identities[learner];
    let own = NodeActor {
        node_id: from.node_id,
        incarnation: from.incarnation,
    };
    let member = NodeActor {
        node_id: group.id(0),
        incarnation: 1,
    };
    // A node outside the replication membership, which a voter may relay.
    let worker = NodeActor {
        node_id: Uuid::from_u128(77),
        incarnation: 1,
    };
    let proposal = |actor, at| Request::Propose(report(Actor::Node(actor), actor, at));
    assert!(lane
        .dispatch(from, proposal(own, 4_810), &mut None)
        .await
        .is_ok());
    assert!(lane
        .dispatch(from, proposal(member, 4_811), &mut None)
        .await
        .is_err());
    assert!(lane
        .dispatch(
            from,
            proposal(
                NodeActor {
                    incarnation: own.incarnation + 1,
                    ..own
                },
                4_812
            ),
            &mut None
        )
        .await
        .is_err());
    // Without a gate rule, admission alone allows a voter's relay.
    assert!(lane
        .dispatch(from, proposal(worker, 4_813), &mut None)
        .await
        .is_ok());
    // A gate rule for another sender narrows the voter's relay, and a
    // learner cannot relay even when the gate names it.
    *group.gates[0].relay_node.lock().unwrap() = Some((learner_identity, worker));
    assert!(lane
        .dispatch(from, proposal(worker, 4_814), &mut None)
        .await
        .is_err());
    assert!(lane
        .dispatch(learner_identity, proposal(worker, 4_815), &mut None)
        .await
        .is_err());
    *group.gates[0].relay_node.lock().unwrap() = Some((from, worker));
    assert!(lane
        .dispatch(from, proposal(worker, 4_816), &mut None)
        .await
        .is_ok());
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn committed_voter_can_still_forward_a_replicated_session_verifier() {
    let group = Group::start(273, 3).await;
    let lane = group.node(0).replication.as_ref().unwrap();
    let Command::V2(command) = edit(1);
    assert!(matches!(command.actor, canaveral_domain::Actor::Session(_)));
    let reply = lane
        .dispatch(
            group.identities[1],
            Request::Propose(Command::V2(command)),
            &mut None,
        )
        .await
        .unwrap();
    assert!(matches!(
        reply,
        Response::Outcome(Outcome::V1(canaveral_domain::Applied::Resource(_)))
    ));
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn project_endpoint_read_checks_applied_single_voter_and_refuses_a_learner() {
    use canaveral_domain::{
        Collection, ErrorCode, NodeActor, Object, PermanentKind, PermanentProtection,
        PermanentWork, ProjectScope, ReportPermit,
    };
    let mut group = Group::start_group(277, 1, GateMode::Test, true).await;
    let local = group.node(0);
    let revision = local
        .applied_control_snapshot()
        .await
        .unwrap()
        .unwrap()
        .membership;
    let node = NodeActor {
        node_id: group.id(0),
        incarnation: 1,
    };
    let consumer = PermanentWork {
        object: Object {
            id: Uuid::from_u128(77),
            collection: Collection::Permanent {
                project: ProjectScope {
                    organisation_id: Uuid::from_u128(2),
                    project_id: Uuid::from_u128(3),
                },
                resource_kind: PermanentKind::Service,
            },
        },
        replica: 0,
        permit: ReportPermit {
            id: 1,
            reservation_revision: Some(1),
            protection: PermanentProtection::Local,
            node,
            generation: 1,
        },
    };
    let result = local
        .read_project_endpoints(revision, node, consumer)
        .await
        .unwrap();
    assert!(matches!(
        result,
        Err(ErrorCode::NotFound | ErrorCode::InvalidCredentials)
    ));
    // The read runs as the caller, not as the consumer's node.
    let other = NodeActor {
        node_id: Uuid::from_u128(78),
        incarnation: 1,
    };
    assert_eq!(
        local
            .read_project_endpoints(revision, other, consumer)
            .await
            .unwrap(),
        Err(ErrorCode::PermanentReportAuthority)
    );
    let wrong = Revision {
        index: revision.index + 1,
        ..revision
    };
    assert_eq!(
        local
            .read_project_endpoints(wrong, node, consumer)
            .await
            .unwrap(),
        Err(ErrorCode::ServiceClockUnavailable)
    );

    // The mesh's project slices are read only at the applied position the
    // plan was built from; host networks pass through for the caller.
    let applied = local
        .applied_control_snapshot()
        .await
        .unwrap()
        .unwrap()
        .applied
        .index;
    assert_eq!(
        local.mesh_project_slices(applied + 1, node).await.unwrap(),
        None
    );
    assert_eq!(
        local.mesh_project_slices(applied, node).await.unwrap(),
        Some(Vec::new())
    );
    assert_eq!(
        local
            .host_project_networks(node, Some(consumer))
            .await
            .unwrap(),
        (vec![], None)
    );

    group.stage_test_learner(0).await;
    let local = group.node(0);
    let with_learner = local
        .applied_control_snapshot()
        .await
        .unwrap()
        .unwrap()
        .membership;
    assert_eq!(
        local
            .read_project_endpoints(with_learner, node, consumer)
            .await
            .unwrap(),
        Err(ErrorCode::ServiceClockUnavailable)
    );
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn single_voter_command_requires_the_exact_effective_stable_revision() {
    let mut group = Group::start_group(274, 1, GateMode::Test, true).await;
    let stale = group.node(0).leader_command_authority().await.unwrap();
    let learner = group.stage_test_learner(0).await;
    let leader = group.node(0);
    let Command::V2(mut restricted) = leader_test_command();
    let canaveral_domain::Mutation::SignIn { session_id, .. } = &mut restricted.mutation else {
        unreachable!();
    };
    *session_id = Uuid::from_u128(6_201);
    let command = Command::V2(restricted);
    assert_eq!(
        leader.propose(command.clone()).await.unwrap(),
        rejected_leader_command()
    );
    assert_eq!(
        leader
            .propose_leader_command(stale, command.clone())
            .await
            .unwrap_err(),
        StoreError::Unavailable
    );
    let permit = leader.leader_command_authority().await.unwrap();
    assert!(matches!(
        leader
            .propose_leader_command(permit, command.clone())
            .await
            .unwrap()
            .outcome,
        Outcome::V1(canaveral_domain::Applied::Session(_))
    ));

    let change = MembershipIntent {
        operation_id: Uuid::from_u128(4_830),
        expected_revision: permit.membership,
        change: MembershipChange::Transition {
            voters: BTreeSet::from([group.id(0), group.id(learner)]),
            departing: BTreeMap::new(),
        },
    };
    let prepared = leader.prepare_membership(change.clone()).await.unwrap();
    group.applied(learner, prepared.index).await;
    group
        .node(learner)
        .update_gate_state(move |state| {
            state.put("hold-suffix", &(prepared.index + 1).to_be_bytes())
        })
        .await
        .unwrap();
    let mut flushes = leader.database.flushed_appends();
    let (result, ()) = tokio::join!(
        leader.apply_membership(change.operation_id, permit.membership),
        async {
            tokio::time::timeout(
                TEST_TIMEOUT,
                flushes.wait_for(|id| id.is_some_and(|id| id.index > prepared.index)),
            )
            .await
            .unwrap()
            .unwrap();
            let view = leader.view().await.unwrap();
            assert_eq!(view.committed.voter_sets.len(), 1);
            assert_eq!(view.effective.voter_sets.len(), 2);
            let joint = leader.leader_command_authority().await.unwrap();
            assert_eq!(
                leader
                    .propose_leader_command(joint, command)
                    .await
                    .unwrap_err(),
                StoreError::Unavailable
            );
        }
    );
    assert_eq!(result, Err(MembershipError::Unavailable));
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn successor_commits_confirmation_without_a_receipt_from_the_deposed_leader() {
    let group = Group::start_group(277, 3, GateMode::Test, false).await;
    let source = group.node(0);
    let authority = source.leader_command_authority().await.unwrap();
    let command = renewal_test_command();
    for index in 0..3 {
        group
            .node(index)
            .pin_renewal_roster(authority.membership)
            .await
            .unwrap();
    }

    let pause = Pause::default();
    *source
        .replication
        .as_ref()
        .unwrap()
        .pause_leader_confirmation
        .lock()
        .unwrap() = Some(pause.clone());
    for gate in &group.gates[1..3] {
        gate.postpone_campaign.store(true, Ordering::Release);
    }
    let (result, confirmation) = tokio::join!(
        source.propose_leader_command(authority, command.clone()),
        async {
            tokio::time::timeout(TEST_TIMEOUT, pause.entered.notified())
                .await
                .unwrap();
            let intent = source.health().await.unwrap().last_applied.unwrap();
            let mut flushed = group.node(1).database.flushed_appends();
            for index in 1..3 {
                group.network.cut(group.id(index), group.id(0), true);
            }
            group.network.cut(group.id(0), group.id(2), true);
            pause.resume.notify_one();
            let confirmation = tokio::time::timeout(
                TEST_TIMEOUT,
                flushed.wait_for(|id| id.is_some_and(|id| id.index > intent)),
            )
            .await
            .unwrap()
            .unwrap()
            .unwrap();
            assert_eq!(source.health().await.unwrap().last_applied, Some(intent));
            group.network.cut(group.id(0), group.id(1), true);
            group.gates[1]
                .postpone_campaign
                .store(false, Ordering::Release);
            assert_eq!(group.leader(0).await, 1);
            let successor = group.node(1).leader_command_authority().await.unwrap();
            assert!(successor.term > authority.term);
            for index in 1..3 {
                group.network.cut(group.id(0), group.id(index), false);
                group.network.cut(group.id(index), group.id(0), false);
            }
            group.applied(0, confirmation.index).await;
            confirmation
        }
    );
    assert_eq!(result.unwrap_err(), StoreError::Unavailable);
    for index in 0..3 {
        group.applied(index, confirmation.index).await;
        assert_eq!(
            group
                .node(index)
                .update_gate_state(|state| state.get("leader-command-cutoff"))
                .await
                .unwrap(),
            Some(confirmation.index.to_be_bytes().to_vec())
        );
    }
    let inherited = LogPosition::from_log_id(&confirmation);
    for index in 0..3 {
        let node = group.node(index);
        let receipt = node
            .lookup_renewal_confirmation(authority.term, &command)
            .await
            .unwrap();
        assert_eq!(receipt.applied, inherited);
        assert_eq!(node.renewal_commit_evidence(inherited).await.unwrap(), None);
        assert!(node
            .sign_renewal(&receipt, |_, _| unreachable!())
            .await
            .is_err());
    }
    group.close().await;
}

fn renewal_test_command() -> Command {
    let Command::V2(mut command) = leader_test_command();
    let canaveral_domain::Mutation::SignIn { session_id, .. } = &mut command.mutation else {
        unreachable!();
    };
    *session_id = Uuid::from_u128(6_202);
    Command::V2(command)
}

#[tokio::test(start_paused = true)]
async fn renewal_signing_uses_durable_same_term_prefix_and_receiver_clock() {
    let mut group = Group::start_group(278, 3, GateMode::Test, false).await;
    let authority = group.node(0).leader_command_authority().await.unwrap();
    let mut wrong = authority.membership;
    wrong.index += 1;
    assert_eq!(
        group.node(0).pin_renewal_roster(wrong).await,
        Err(RenewalError::Unavailable)
    );
    let instant = |replica, elapsed_nanos| RenewalInstant {
        origin: Uuid::from_u128(8_000 + replica),
        elapsed_nanos,
    };
    for index in 0..3 {
        *group.gates[index].renewal_instant.lock().unwrap() = Some(instant(index as u128, 10));
        group
            .node(index)
            .pin_renewal_roster(authority.membership)
            .await
            .unwrap();
    }
    let source = group.node(0);
    let command = renewal_test_command();
    let receipt = source
        .propose_leader_command(authority, command.clone())
        .await
        .unwrap();
    let before_signing = source
        .renewal_commit_evidence(receipt.applied)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(before_signing.confirmation, receipt.applied);
    group.gates[0]
        .refuse_renewal_signing
        .store(true, Ordering::Release);
    assert_eq!(
        source.sign_renewal(&receipt, |_, _| unreachable!()).await,
        Err::<(), _>(RenewalError::ConfirmationUnavailable)
    );
    group.gates[0]
        .refuse_renewal_signing
        .store(false, Ordering::Release);
    for now in [10, 15] {
        *group.gates[0].renewal_instant.lock().unwrap() = Some(instant(0, now));
        assert_eq!(
            source.sign_renewal(&receipt, |_, _| unreachable!()).await,
            Err::<(), _>(RenewalError::ClockUnavailable)
        );
        assert_eq!(
            source.renewal_cutoff().await.unwrap(),
            Some(RenewalCutoff {
                through: receipt.applied,
                at: instant(0, 10)
            })
        );
    }
    group.gates[0]
        .renewal_clock_step
        .store(1, Ordering::Release);
    // A concurrent leader-proven write owns the shared operation lane
    // between our committed confirmation and its signing.
    let lane = source.replication.as_ref().unwrap();
    let writer = lane.leader_command_operation.lock().await;
    assert_eq!(
        source.sign_renewal(&receipt, |_, _| unreachable!()).await,
        Err::<(), _>(RenewalError::SigningLaneTimeout)
    );
    let evidence = {
        let signing = source.sign_renewal(&receipt, move |proof, applied| {
            assert_eq!(applied, &command);
            proof
        });
        tokio::pin!(signing);
        assert!(futures_util::poll!(&mut signing).is_pending());
        drop(writer);
        signing.await.unwrap()
    };
    group.gates[0]
        .renewal_clock_step
        .store(0, Ordering::Release);
    assert_eq!(evidence, before_signing);
    assert_eq!(evidence.confirmation, receipt.applied);
    assert_eq!(evidence.committing_term, authority.term);
    assert_eq!(evidence.issuer, authority.leader);
    assert_eq!(evidence.membership, authority.membership);
    assert_eq!(
        source
            .renewal_commit_evidence(receipt.applied)
            .await
            .unwrap(),
        Some(evidence)
    );
    for index in 0..3 {
        group.applied(index, receipt.applied.index).await;
        assert_eq!(
            group.node(index).renewal_cutoff().await.unwrap(),
            Some(RenewalCutoff {
                through: receipt.applied,
                at: instant(index as u128, 10)
            })
        );
    }

    *group.gates[0].renewal_instant.lock().unwrap() = None;
    assert_eq!(
        source.sign_renewal(&receipt, |_, _| unreachable!()).await,
        Err::<(), _>(RenewalError::ClockUnavailable)
    );
    let image = snapshot::build(&source.database).await.unwrap();
    let follower = group.node(1);
    *group.gates[1].renewal_instant.lock().unwrap() = Some(instant(1, 21));
    let through = LogPosition::from_log_id(&image.meta.last_log_id.unwrap());
    snapshot::install(&follower.database, image.meta, image.snapshot)
        .await
        .unwrap();
    assert_eq!(
        follower.renewal_cutoff().await.unwrap(),
        Some(RenewalCutoff {
            through,
            at: instant(1, 21)
        })
    );
    assert_eq!(
        follower.sign_renewal(&receipt, |_, _| unreachable!()).await,
        Err::<(), _>(RenewalError::ConfirmationUnavailable)
    );

    group.stop(1).await;
    *group.gates[1].renewal_instant.lock().unwrap() = None;
    group.restart(1).await;
    assert_eq!(group.node(1).renewal_cutoff().await.unwrap(), None);
    *group.gates[1].renewal_instant.lock().unwrap() = Some(instant(21, 2));
    assert_eq!(
        group.node(1).renewal_cutoff().await.unwrap(),
        Some(RenewalCutoff {
            through,
            at: instant(21, 2)
        })
    );
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn promoted_snapshot_learner_pins_its_latest_durably_applied_roster() {
    let seed = review_seed(295);
    println!("seed {seed}: pin after learner snapshot, promotion and endpoint update");
    let mut group = Group::start_group(seed, 2, GateMode::Test, true).await;
    let learner = group.stage_test_learner(0).await;
    let leader = group.node(0);
    let promoted_node = group.node(learner);
    let admitted = leader.view().await.unwrap().committed;
    assert!(admitted.learners.contains_key(&group.id(learner)));
    let admitted = admitted.revision.unwrap();
    let installed = snapshot::current(&promoted_node.database)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        (*installed.meta.last_membership.log_id()).map(Revision::from_log_id),
        Some(admitted)
    );

    let promotion = MembershipIntent {
        operation_id: Uuid::from_u128(9_710),
        expected_revision: admitted,
        change: MembershipChange::Transition {
            voters: group.identities.iter().map(|peer| peer.node_id).collect(),
            departing: BTreeMap::new(),
        },
    };
    leader.prepare_membership(promotion.clone()).await.unwrap();
    let promoted = apply_test_membership(leader, promotion.operation_id, admitted)
        .await
        .unwrap()
        .position;
    group.applied(learner, promoted.index).await;
    let promoted = promoted_node
        .view()
        .await
        .unwrap()
        .committed
        .revision
        .unwrap();
    assert!(promoted.index > admitted.index);

    let endpoint = MembershipIntent {
        operation_id: Uuid::from_u128(9_711),
        expected_revision: promoted,
        change: MembershipChange::UpdateEndpoints {
            identity: group.identities[0],
            endpoints: ControlEndpoints {
                api: Some("127.0.0.1:9411".parse().unwrap()),
                ..ControlEndpoints::default()
            },
            leaf_spki: None,
        },
    };
    let prepared = leader.prepare_membership(endpoint.clone()).await.unwrap();
    group.applied(learner, prepared.index).await;
    assert_eq!(
        promoted_node.pin_renewal_roster(promoted).await,
        Err(RenewalError::Unavailable)
    );

    group.network.cut(group.id(0), group.id(learner), true);
    let updated = leader
        .apply_membership(endpoint.operation_id, promoted)
        .await
        .unwrap();
    let current = leader.view().await.unwrap().committed.revision.unwrap();
    assert_eq!(current.index, updated.position.index);
    assert_eq!(
        promoted_node.pin_renewal_roster(current).await,
        Err(RenewalError::Unavailable)
    );
    group.network.cut(group.id(0), group.id(learner), false);
    group.applied(learner, current.index).await;

    let installed_now = snapshot::current(&promoted_node.database)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(installed_now.meta, installed.meta);
    assert_eq!(
        promoted_node.pin_renewal_roster(admitted).await,
        Err(RenewalError::Unavailable)
    );
    promoted_node.pin_renewal_roster(current).await.unwrap();
    group.stop(learner).await;
    group.restart(learner).await;
    group
        .node(learner)
        .pin_renewal_roster(current)
        .await
        .unwrap();
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn renewal_roster_refusal_survives_suffix_overwrite_and_reopen() {
    use openraft::storage::RaftLogStorage;
    let mut group = Group::start_group(279, 3, GateMode::Test, false).await;
    let source = group.node(0);
    let authority = source.leader_command_authority().await.unwrap();
    *group.gates[0].renewal_instant.lock().unwrap() = Some(RenewalInstant {
        origin: Uuid::from_u128(9_000),
        elapsed_nanos: 20,
    });
    source
        .pin_renewal_roster(authority.membership)
        .await
        .unwrap();
    let receipt = source
        .propose_leader_command(authority, renewal_test_command())
        .await
        .unwrap();
    let id = Uuid::from_u128(9_001);
    let peer = Peer {
        identity: PeerIdentity {
            node_id: id,
            ..group.identities[0]
        },
        addresses: vec![],
    };
    assert!(source
        .add_learner(peer, authority.membership)
        .await
        .is_err());
    group.gates[0]
        .renewal_clock_step
        .store(1, Ordering::Release);
    source.sign_renewal(&receipt, |_, _| ()).await.unwrap();

    let mut flushed = source.database.flushed_appends();
    for index in 1..3 {
        group.network.cut(group.id(0), group.id(index), true);
    }
    {
        let added = source
            .raft
            .add_learner(id, crate::raft::Member::new(id), false);
        tokio::pin!(added);
        tokio::select! {
            result = &mut added => panic!("uncommitted change returned early: {result:?}"),
            result = tokio::time::timeout(TEST_TIMEOUT,
                flushed.wait_for(|id| id.is_some_and(|id| id.index > receipt.applied.index))
            ) => { result.unwrap().unwrap(); }
        }
    }
    assert_eq!(
        source.sign_renewal(&receipt, |_, _| unreachable!()).await,
        Err::<(), _>(RenewalError::RenewalMembershipChanged)
    );
    let keep = source
        .raft
        .with_raft_state(|state| state.local_committed().copied())
        .await
        .unwrap();
    assert_eq!(keep.unwrap().index, receipt.applied.index);
    group.stop(0).await;
    // Keep ownership during the test-only rewrite, without a running Raft.
    let db = Database::open(
        group.path(0),
        crate::database::OpenMode::Existing(group.marker(0).into()),
        true,
    )
    .unwrap();
    crate::raft::Backend(db.clone())
        .truncate_after(keep)
        .await
        .unwrap();
    db.close().await.unwrap();
    group.restart(0).await;
    assert_eq!(
        group.node(0).pin_renewal_roster(authority.membership).await,
        Err(RenewalError::RenewalMembershipChanged)
    );
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn renewal_apply_failure_preserves_the_previous_cutoff() {
    let group = Group::start_group(281, 1, GateMode::Test, false).await;
    let store = group.node(0);
    let authority = store.leader_command_authority().await.unwrap();
    let now = RenewalInstant {
        origin: Uuid::from_u128(8_201),
        elapsed_nanos: 10,
    };
    *group.gates[0].renewal_instant.lock().unwrap() = Some(now);
    store
        .pin_renewal_roster(authority.membership)
        .await
        .unwrap();
    let receipt = store
        .propose_leader_command(authority, renewal_test_command())
        .await
        .unwrap();
    *group.gates[0].renewal_instant.lock().unwrap() = Some(RenewalInstant {
        elapsed_nanos: 20,
        ..now
    });
    store
        .update_gate_state(|state| state.put("leader-command-fault", b"yes"))
        .await
        .unwrap();
    let Command::V2(mut changed) = renewal_test_command();
    let canaveral_domain::Mutation::SignIn {
        session_id,
        verifier,
        ..
    } = &mut changed.mutation
    else {
        unreachable!();
    };
    *session_id = Uuid::from_u128(6_203);
    *verifier = serde_json::from_value(serde_json::to_value([42_u8; 32]).unwrap()).unwrap();
    assert_eq!(
        store
            .propose_leader_command(authority, Command::V2(changed))
            .await
            .unwrap_err(),
        StoreError::Unavailable
    );
    assert_eq!(
        store.renewal_cutoff().await.unwrap(),
        Some(RenewalCutoff {
            through: receipt.applied,
            at: now
        })
    );
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn leader_command_rejects_changed_bytes_and_a_later_term_on_the_same_node() {
    leader_command_term_round(review_seed(282)).await;
}

async fn leader_command_term_round(seed: u64) {
    println!("seed {seed}: exact confirmation and same-node reelection");
    let mut group = Group::start_group(seed, 1, GateMode::Test, false).await;
    let store = group.node(0);
    let authority = store.leader_command_authority().await.unwrap();
    let request = Box::new(LeaderCommand {
        authority,
        command: leader_test_command(),
    });
    let staged = store
        .raft
        .client_write(Prepared::LeaderIntent(request.clone()))
        .await
        .unwrap();
    let intent = LogPosition::from_log_id(&staged.log_id);
    let later = crate::raft::LogId::new(
        crate::raft::Vote::new_committed(authority.term + 1, authority.leader.node_id)
            .leader_id()
            .to_committed(),
        intent.index + 1,
    );
    let marker = store.marker();
    store
        .database
        .run(move |handle| {
            let pending = super::pending(&handle.connection)?.unwrap();
            let membership =
                crate::database::raft_state(&handle.connection, crate::raft::MEMBERSHIP)?.unwrap();
            assert!(!super::pending_survives(&pending, later));
            assert!(!pending.valid(marker, later, &membership));
            Ok(())
        })
        .await
        .unwrap();

    let mut changed = request.clone();
    changed.command = renewal_test_command();
    let reply = store
        .raft
        .client_write(Prepared::LeaderConfirmation {
            intent,
            request: changed,
        })
        .await
        .unwrap();
    assert_eq!(reply.data, Some(rejected_leader_command()));
    let reply = store
        .raft
        .client_write(Prepared::LeaderConfirmation { intent, request })
        .await
        .unwrap();
    assert!(matches!(
        reply.data,
        Some(Outcome::V1(canaveral_domain::Applied::Session(_)))
    ));
    store
        .raft
        .client_write(Prepared::LeaderIntent(Box::new(LeaderCommand {
            authority,
            command: leader_test_command(),
        })))
        .await
        .unwrap();
    group.stop(0).await;
    group.restart(0).await;
    assert_eq!(group.leader(usize::MAX).await, 0);
    let restored = group.node(0);
    assert!(restored.leader_command_authority().await.unwrap().term > authority.term);
    assert!(restored
        .database
        .run(|handle| { Ok(super::pending(&handle.connection)?.is_none()) })
        .await
        .unwrap());
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn archived_checkpoint_requires_a_majority_of_three_voters() {
    let mut group = Group::start_group(review_seed(283), 3, GateMode::Test, true).await;
    let store = group.node(0);
    let at = log_position(store.view().await.unwrap().committed.revision.unwrap());
    let evidence = store.committed_trust_evidence(at).await.unwrap();
    let mut signatures = sign_test_checkpoint(&evidence);
    assert_eq!(signatures.len(), 3);
    let (missing, _) = signatures.pop_last().unwrap();
    let majority = signatures.clone();
    assert!(super::archive::valid_signatures(&evidence, &majority));
    signatures.pop_last();
    assert!(!super::archive::valid_signatures(&evidence, &signatures));
    assert!(store
        .archive_trust_checkpoint(TrustCheckpointArchive {
            position: at,
            signatures,
        })
        .await
        .is_err());
    assert_eq!(missing, group.id(2));
    group.stop(2).await;
    let store = group.node(0);
    store
        .archive_trust_checkpoint(TrustCheckpointArchive {
            position: at,
            signatures: majority.clone(),
        })
        .await
        .unwrap();
    let revision = store.view().await.unwrap().committed.revision.unwrap();
    let intent = MembershipIntent {
        operation_id: Uuid::from_u128(9_320),
        expected_revision: revision,
        change: MembershipChange::Transition {
            voters: BTreeSet::from([group.id(0), group.id(1)]),
            departing: BTreeMap::from([(missing, DepartingVoter::Remove)]),
        },
    };
    store.prepare_membership(intent.clone()).await.unwrap();
    let receipt = apply_test_membership(store, intent.operation_id, revision)
        .await
        .unwrap();
    store.raft.trigger().snapshot().await.unwrap();
    store
        .raft
        .wait(Some(TEST_TIMEOUT))
        .metrics(
            |metrics| {
                metrics
                    .snapshot
                    .is_some_and(|position| position.index >= receipt.position.index)
            },
            "snapshot covers removal",
        )
        .await
        .unwrap();
    store.raft.trigger().purge_log(at.index).await.unwrap();
    store
        .raft
        .wait(Some(TEST_TIMEOUT))
        .metrics(
            |metrics| {
                metrics
                    .purged
                    .is_some_and(|position| position.index >= at.index)
            },
            "purge covers the archived majority",
        )
        .await
        .unwrap();
    let image = snapshot::current(&store.database).await.unwrap().unwrap();
    let directory = tempfile::tempdir().unwrap();
    let marker = StoreMarker {
        node_id: Uuid::from_u128(9_321),
        ..store.marker()
    };
    let restored = SqliteStore::create_empty_member(directory.path().join("state.db"), marker)
        .await
        .unwrap();
    snapshot::install(&restored.database, image.meta, image.snapshot)
        .await
        .unwrap();
    assert_eq!(
        restored
            .committed_trust_evidence(at)
            .await
            .unwrap()
            .archived_signatures,
        majority
    );
    restored.shutdown().await.unwrap();
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn learner_promotion_requires_an_informed_old_majority() {
    let mut group = Group::start_group(review_seed(284), 3, GateMode::Test, true).await;
    let before_admission = group
        .node(0)
        .database
        .run(|handle| Ok(crate::raft::last_applied(&handle.connection)?.unwrap()))
        .await
        .unwrap();
    let learner = group.stage_test_learner(0).await;
    for index in 1..=2 {
        let lane = group.node(index).replication.as_ref().unwrap();
        *lane.test_progress.lock().unwrap() = Some(before_admission);
    }
    let store = group.node(0);
    let old = store
        .database
        .run(|handle| {
            let membership: crate::raft::Membership =
                crate::database::raft_state(&handle.connection, crate::raft::MEMBERSHIP)?.unwrap();
            Ok(membership)
        })
        .await
        .unwrap();
    let target = BTreeSet::from([group.id(0), group.id(learner)]);
    let lane = store.replication.as_ref().unwrap();
    assert_eq!(
        lane.catch_up_sample(&old, &target).await,
        Err(MembershipError::LearnerBehind)
    );
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn membership_apply_refuses_a_final_step_with_an_unarchived_joint_checkpoint() {
    let mut group = Group::start_group(review_seed(285), 1, GateMode::Test, true).await;
    let learner = group.stage_test_learner(0).await;
    let store = group.node(0);
    let revision = store.view().await.unwrap().committed.revision.unwrap();
    let intent = MembershipIntent {
        operation_id: Uuid::from_u128(9_105),
        expected_revision: revision,
        change: MembershipChange::Transition {
            voters: BTreeSet::from([group.id(0), group.id(learner)]),
            departing: BTreeMap::new(),
        },
    };
    let prepared = store.prepare_membership(intent.clone()).await.unwrap();
    group.applied(learner, prepared.index).await;
    archive_test_checkpoint(store, log_position(revision))
        .await
        .unwrap();
    assert!(matches!(
        store.apply_membership(intent.operation_id, revision).await,
        Err(MembershipError::CheckpointRequired(_))
    ));
    let joint = store.view().await.unwrap().committed.revision.unwrap();
    group.applied(learner, joint.index).await;
    // Allow replication of the final entry while withholding later commit
    // notifications, as can happen when the leader fails apply first.
    *group.gates[learner].defer_commit_after.lock().unwrap() = Some(joint.index);
    group.gates[learner]
        .postpone_campaign
        .store(true, Ordering::Release);
    let vote = store
        .raft
        .with_raft_state(|state| *state.vote_ref())
        .await
        .unwrap();
    let local = group.identities[0];
    let (target, effect) = store
        .database
        .run(move |handle| {
            let old: crate::raft::Membership =
                crate::database::raft_state(&handle.connection, crate::raft::MEMBERSHIP)?.unwrap();
            let joint = old.log_id().unwrap();
            let (step, target) = super::control::next_config(&old, &intent.change, local).unwrap();
            assert_eq!(step, MembershipStep::Final);
            Ok((
                target,
                MembershipEffect {
                    operation_id: intent.operation_id,
                    intent_position: prepared,
                    previous: Revision::from_log_id(joint),
                    step,
                    domain_effect: None,
                },
            ))
        })
        .await
        .unwrap();
    let error = tokio::time::timeout(
        TEST_TIMEOUT,
        store.raft.append_membership(
            target,
            crate::raft::Payload::ControlProposal(effect),
            vec![],
        ),
    )
    .await
    .unwrap()
    .expect_err("raw final entry without archives applied");

    let follower = group.node(learner);
    let final_id = follower
        .database
        .run(|handle| crate::raft::durable_tail(&handle.connection))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        final_id,
        crate::raft::LogId::new(vote.leader_id().to_committed(), joint.index + 1)
    );
    let corrupt_apply =
        openraft::errors::Fatal::StorageError(openraft::StorageError::from_io_error(
            openraft::ErrorSubject::Apply(final_id),
            openraft::ErrorVerb::Write,
            crate::raft::io_error(StoreError::Corrupt),
        ));
    assert_eq!(error.fatal(), Some(&corrupt_apply));
    let follower_commit = follower
        .raft
        .with_raft_state(|state| state.local_committed().map(|id| id.index))
        .await
        .unwrap();
    assert_eq!(follower_commit, Some(joint.index));
    assert_eq!(
        follower.health().await.unwrap().last_applied,
        Some(joint.index)
    );

    // The leader proved commitment by attempting apply. Drive that commit
    // notification explicitly, since its fatal error can stop replication
    // before the follower learns about the commit.
    let reply = tokio::time::timeout(
        TEST_TIMEOUT,
        follower.raft.append_entries(AppendEntriesRequest {
            vote,
            prev_log_id: Some(final_id),
            entries: vec![],
            leader_commit: Some(final_id),
        }),
    )
    .await
    .unwrap();
    match reply {
        Ok(result) => assert_eq!(result, Ok(Some(final_id))),
        Err(error) => assert_eq!(error.fatal(), Some(&corrupt_apply)),
    }
    let stopped = follower
        .raft
        .wait(Some(TEST_TIMEOUT))
        .metrics(
            |metrics| metrics.running_state.is_err(),
            "unarchived final membership must stop apply",
        )
        .await
        .unwrap();
    assert_eq!(stopped.running_state, Err(corrupt_apply));
    for replica in [store, follower] {
        assert_eq!(
            replica.health().await.unwrap().last_applied,
            Some(joint.index)
        );
    }
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn invalid_pending_intent_and_archived_signature_refuse_snapshot_preflight() {
    let seed = review_seed(286);
    println!("seed {seed}: snapshot authenticity checks");
    let group = Group::start_group(seed, 3, GateMode::Test, true).await;
    let store = group.node(0);
    let at = log_position(store.view().await.unwrap().committed.revision.unwrap());
    archive_test_checkpoint(store, at).await.unwrap();
    let authority = store.leader_command_authority().await.unwrap();
    store
        .raft
        .client_write(Prepared::LeaderIntent(Box::new(LeaderCommand {
            authority,
            command: leader_test_command(),
        })))
        .await
        .unwrap();
    let mut image = snapshot::build(&store.database).await.unwrap();
    let mut wrong_signature =
        snapshot::rewrite_test_header(&mut image.snapshot, store.marker(), |header| {
            let signatures = header["control"]["evidence"][at.index.to_string()]
                ["archived_signatures"]
                .as_object_mut()
                .unwrap();
            let signature = signatures.values_mut().next().unwrap();
            signature[12] = serde_json::json!(signature[12].as_u64().unwrap() ^ 1);
        });
    let mut pending_from_an_old_term =
        snapshot::rewrite_test_header(&mut image.snapshot, store.marker(), |header| {
            let term = header["leader_command"]["position"]["term"]
                .as_u64()
                .unwrap()
                + 1;
            header["leader_command"]["position"]["term"] = term.into();
            header["leader_command"]["request"]["authority"]["term"] = term.into();
        });
    for (file, expected) in [
        (&mut wrong_signature, "invalid snapshot control state"),
        (
            &mut pending_from_an_old_term,
            "invalid snapshot leader command",
        ),
    ] {
        let error = snapshot::validate(file, store.marker(), store.database.snapshot_limits())
            .err()
            .expect("tampered snapshot was validated");
        assert_eq!(error.to_string(), expected);
    }
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn bare_classified_command_is_refused_by_apply_on_every_replica() {
    use canaveral_domain::{Reader, RecordKey};
    let seed = review_seed(287);
    println!("seed {seed}: bypass transport admission for a classified command");
    let group = Group::start_group(seed, 3, GateMode::Test, false).await;
    let lane = group.node(0).replication.as_ref().unwrap();
    let command = leader_test_command();
    let Command::V2(body) = &command;
    let canaveral_domain::Mutation::SignIn { verifier, .. } = body.mutation else {
        unreachable!();
    };
    let (mut responses, first) = lane
        .submit_batch(vec![Prepared::local(command)])
        .await
        .unwrap();
    let response = match first {
        Some(first) => first,
        None => futures_util::StreamExt::next(&mut responses).await,
    }
    .unwrap()
    .unwrap()
    .unwrap();
    assert_eq!(response.response, Some(rejected_leader_command()));
    for index in 0..3 {
        group.applied(index, response.log_id.index).await;
        assert!(group
            .node(index)
            .database
            .snapshot(move |rows| rows.get(&RecordKey::Session(verifier)))
            .await
            .unwrap()
            .is_none());
    }
    group.close().await;
}

fn pin_update(revision: Revision, identity: PeerIdentity, key: Vec<u8>) -> MembershipIntent {
    MembershipIntent {
        operation_id: Uuid::from_u128(9_300),
        expected_revision: revision,
        change: MembershipChange::UpdateEndpoints {
            identity,
            endpoints: ControlEndpoints::default(),
            leaf_spki: Some(key),
        },
    }
}

#[tokio::test(start_paused = true)]
async fn online_learner_must_apply_overlap_before_rotation() {
    let seed = review_seed(288);
    println!("seed {seed}: a learner answers progress from before overlap");
    let mut group = Group::start_group(seed, 1, GateMode::Test, true).await;
    let learner = group.stage_test_learner(0).await;
    let store = group.node(0);
    let revision = store.view().await.unwrap().committed.revision.unwrap();
    let learner_store = group.node(learner);
    let stopped_at = learner_store
        .database
        .run(|handle| Ok(crate::raft::last_applied(&handle.connection)?.unwrap()))
        .await
        .unwrap();
    learner_store
        .update_gate_state(move |state| {
            state.put("hold-suffix", &(stopped_at.index + 1).to_be_bytes())
        })
        .await
        .unwrap();
    let deferred = group.gates[learner].deferred_suffix.notified();
    let change = pin_update(revision, group.identities[0], fresh_leaf_pin());
    let staged = store.prepare_membership(change.clone()).await.unwrap();
    assert!(staged.index > stopped_at.index);
    tokio::time::timeout(TEST_TIMEOUT, deferred).await.unwrap();
    assert_eq!(
        learner_store.health().await.unwrap().last_applied,
        Some(stopped_at.index)
    );
    assert_eq!(
        store.apply_membership(change.operation_id, revision).await,
        Err(MembershipError::LearnerBehind)
    );
    learner_store
        .update_gate_state(|state| state.remove("hold-suffix"))
        .await
        .unwrap();
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn retiring_a_remote_pin_requires_the_new_key_to_be_served() {
    let seed = review_seed(289);
    println!("seed {seed}: remote key rotation");
    let group = Group::start_group(seed, 3, GateMode::Test, true).await;
    let store = group.node(0);
    let revision = store.view().await.unwrap().committed.revision.unwrap();
    let identity = group.identities[1];
    let new = fresh_leaf_pin();
    let change = pin_update(revision, identity, new.clone());
    let staged = store.prepare_membership(change.clone()).await.unwrap();
    for index in 1..group.nodes.len() {
        group.applied(index, staged.index).await;
    }
    let receipt = store
        .apply_membership(change.operation_id, revision)
        .await
        .unwrap();
    let rotation = store.view().await.unwrap().committed.revision.unwrap();
    assert_eq!(rotation.index, receipt.position.index);
    group.applied(1, rotation.index).await;
    let retire = MembershipIntent {
        operation_id: Uuid::from_u128(9_301),
        expected_revision: rotation,
        change: MembershipChange::RetireLeafPin { identity, rotation },
    };
    store.prepare_membership(retire.clone()).await.unwrap();
    group
        .network
        .set_active_leaf_pin(identity.node_id, test_leaf_pin(1));
    assert_eq!(
        store.apply_membership(retire.operation_id, rotation).await,
        Err(MembershipError::LeafKeyInactive)
    );
    group.network.set_active_leaf_pin(identity.node_id, new);
    store
        .apply_membership(retire.operation_id, rotation)
        .await
        .unwrap();
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn revoked_raft_learner_fences_domain_removal_and_reenrolment_until_departure() {
    use canaveral_domain::{
        Actor, Applied, ErrorCode, Mutation, NodeActor, NodeState, Record, Resource, Transaction,
    };
    let seed = review_seed(290);
    println!("seed {seed}: revoked learner still receives Raft entries");
    let group = Group::start_group(seed, 2, GateMode::Test, true).await;
    let local = group.id(0);
    let learner = group.identities[1];
    let id = learner.node_id;
    for index in 0..2 {
        let database = &group.node(index).database;
        database.set_membership_domain_effect(Arc::new(EligibleControlFixture));
        database
            .run(move |handle| {
                let mut rows = crate::records::Rows::new(&handle.connection, None);
                let mut node = rows.node(local)?.unwrap();
                node.id = id;
                node.cluster.control_ca = Some(control_ca(1));
                rows.put(test_node_key(id), Record::Resource(Resource::Node(node)))
            })
            .await
            .unwrap();
    }

    let store = group.node(0);
    let voter = store
        .database
        .snapshot(move |rows| rows.node(id))
        .await
        .unwrap()
        .unwrap();
    let Command::V2(mut strip_control) = edit(9_329);
    strip_control.if_match = Some(voter.version);
    strip_control.mutation = Mutation::ConfigureNode {
        node: NodeActor {
            node_id: id,
            incarnation: learner.incarnation,
        },
        name: None,
        roles: Some(canaveral_domain::NodeRoles::default()),
        budgets: None,
        tenancy: None,
    };
    assert_eq!(
        store.propose(Command::V2(strip_control)).await.unwrap(),
        Applied::Rejected(ErrorCode::ControlMembershipRequired).into()
    );
    assert_eq!(
        store
            .database
            .snapshot(move |rows| rows.node(id))
            .await
            .unwrap(),
        Some(voter)
    );
    let revision = store.view().await.unwrap().committed.revision.unwrap();
    let demotion = MembershipIntent {
        operation_id: Uuid::from_u128(9_330),
        expected_revision: revision,
        change: MembershipChange::Transition {
            voters: BTreeSet::from([local]),
            departing: BTreeMap::from([(id, DepartingVoter::RetainLearner { keep_ca: false })]),
        },
    };
    store.prepare_membership(demotion.clone()).await.unwrap();
    let receipt = apply_test_membership(store, demotion.operation_id, revision)
        .await
        .unwrap();
    group.applied(1, receipt.position.index).await;
    let evidence = store
        .committed_trust_evidence(receipt.position)
        .await
        .unwrap();
    assert!(evidence.configuration.learners.contains_key(&id));
    assert!(!evidence.trust_bundle.contains_key(&id));
    let before = store
        .database
        .snapshot(move |rows| rows.node(id))
        .await
        .unwrap()
        .unwrap();
    assert!(!before.cluster.roles.control && before.cluster.control_ca.is_none());

    let remove = |seq, node: &canaveral_domain::Node| {
        let Command::V2(mut command) = edit(seq);
        command.if_match = Some(node.version);
        command.mutation = Mutation::RemoveNode {
            node: NodeActor {
                node_id: id,
                incarnation: node.cluster.incarnation,
            },
            force: true,
        };
        Command::V2(command)
    };
    assert_eq!(
        store.propose(remove(9_331, &before)).await.unwrap(),
        Applied::Rejected(ErrorCode::ControlMembershipRequired).into()
    );
    let through = store.health().await.unwrap().last_applied.unwrap();
    group.applied(1, through).await;
    for index in 0..2 {
        assert_eq!(
            group
                .node(index)
                .database
                .snapshot(move |rows| rows.node(id))
                .await
                .unwrap(),
            Some(before.clone())
        );
        // Model the rows of an affected installation that removed the node
        // before this guard existed. The Raft learner still has incarnation 1.
        let mut removed = before.clone();
        removed.cluster.state = NodeState::Removed;
        group
            .node(index)
            .database
            .run(move |handle| {
                crate::records::Rows::new(&handle.connection, None)
                    .put(test_node_key(id), Record::Resource(Resource::Node(removed)))
            })
            .await
            .unwrap();
    }

    let verifier = serde_json::from_value(serde_json::to_value([28_u8; 32]).unwrap()).unwrap();
    let Command::V2(mut create_token) = edit(9_332);
    create_token.mutation = Mutation::CreateJoinToken {
        id: Uuid::from_u128(9_332),
        verifier,
        ttl_seconds: Some(60),
        name: None,
        roles: None,
    };
    assert!(matches!(
        store.propose(Command::V2(create_token)).await.unwrap(),
        Outcome::V1(Applied::Resource(Resource::JoinToken(_)))
    ));
    let Command::V2(mut enrol) = edit(9_333);
    enrol.if_match = None;
    enrol.actor = Actor::Join(verifier);
    enrol.mutation = Mutation::EnrolNode {
        node_id: id,
        previous_incarnation: Some(learner.incarnation),
        name: "Returning member".into(),
        inventory: before.inventory.clone(),
        mesh_public_key: "replacement-key".into(),
        enrolment_public_key: None,
        endpoints: vec![],
    };
    let enrol = Command::V2(enrol);
    assert_eq!(
        store.propose(enrol.clone()).await.unwrap(),
        Applied::Rejected(ErrorCode::ControlMembershipRequired).into()
    );
    let through = store.health().await.unwrap().last_applied.unwrap();
    group.applied(1, through).await;
    for index in 0..2 {
        let row = group
            .node(index)
            .database
            .snapshot(move |rows| rows.node(id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(row.cluster.incarnation, learner.incarnation);
        assert_eq!(row.cluster.state, NodeState::Removed);
    }

    let revision = store.view().await.unwrap().committed.revision.unwrap();
    let departure = MembershipIntent {
        operation_id: Uuid::from_u128(9_334),
        expected_revision: revision,
        change: MembershipChange::RemoveLearner { identity: learner },
    };
    store.prepare_membership(departure.clone()).await.unwrap();
    store
        .apply_membership(departure.operation_id, revision)
        .await
        .unwrap();
    assert!(!store
        .view()
        .await
        .unwrap()
        .committed
        .peers
        .contains_key(&id));
    let Outcome::V1(Applied::Resource(Resource::Node(replaced))) =
        store.propose(enrol).await.unwrap()
    else {
        panic!("re-enrolment remained fenced after departure");
    };
    assert_eq!(replaced.cluster.incarnation, learner.incarnation + 1);
    assert_eq!(
        store.propose(remove(9_335, &replaced)).await.unwrap(),
        Applied::Empty.into()
    );
    group.close().await;
}

fn heartbeat_fixture(store: &SqliteStore, sequence: u128, host: &str) -> Command {
    // Bootstrap is an idempotent internal no-op on an initialized store.
    // The test gate classifies this envelope as a heartbeat for lifecycle
    // tests while retaining all of the usual proof and Raft paths.
    let Command::V2(mut body) = crate::tests::initialise(store.identity());
    body.operation.as_mut().unwrap().id = Uuid::from_u128(sequence);
    let canaveral_domain::Mutation::Initialise { node_name, .. } = &mut body.mutation else {
        unreachable!();
    };
    *node_name = host.to_owned();
    Command::V2(body)
}

#[tokio::test(start_paused = true)]
async fn cancelled_leader_command_allows_the_next_queued_renewal_to_complete() {
    let seed = review_seed(307);
    eprintln!("seed {seed}: drop a running renewal with other calls queued");
    let group = Group::start(seed, 1).await;
    let store = group.node(0);
    let authority = store.leader_command_authority().await.unwrap();
    store
        .pin_renewal_roster(authority.membership)
        .await
        .unwrap();
    let lane = store.replication.as_ref().unwrap();
    let pause = Pause::default();
    *lane.pause_leader_confirmation.lock().unwrap() = Some(pause.clone());
    let first = heartbeat_fixture(store, 9_550, "Cancelled renewal");
    let stale = LeaderCommandAuthority {
        term: authority.term + 1,
        ..authority
    };
    assert!(matches!(
        store
            .propose_leader_command_with_guard(stale, first.clone(), ())
            .await,
        Err(LeaderCommandError::Unavailable)
    ));
    let guard = Arc::new(());
    let owner = Arc::downgrade(&guard);
    let mut caller =
        Box::pin(store.propose_leader_command_with_guard(authority, first.clone(), guard));
    tokio::select! {
        result = &mut caller => panic!("seed {seed}: first renewal finished before its pause: {result:?}"),
        result = tokio::time::timeout(TEST_TIMEOUT, pause.entered.notified()) => result.unwrap(),
    }
    drop(caller);
    assert_eq!(owner.strong_count(), 1);

    let mut waiting = Vec::new();
    for index in 1..LEADER_COMMAND_CAPACITY {
        let command = heartbeat_fixture(store, 9_550 + index as u128, "Queued renewal");
        let mut caller = Box::pin(store.propose_leader_command(authority, command));
        assert!(futures_util::poll!(&mut caller).is_pending());
        waiting.push(caller);
    }
    assert_eq!(lane.leader_command_slots.available_permits(), 0);
    let overflow = heartbeat_fixture(store, 9_570, "Overflow renewal");
    assert!(matches!(
        futures_util::poll!(Box::pin(store.propose_leader_command(authority, overflow))),
        std::task::Poll::Ready(Err(canaveral_domain::StoreError::Unavailable))
    ));

    assert!(matches!(
        futures_util::poll!(Box::pin(store.propose_leader_command_with_guard(
            authority,
            heartbeat_fixture(store, 9_571, "Classified overflow"),
            (),
        ))),
        std::task::Poll::Ready(Err(LeaderCommandError::QueueFull))
    ));

    let next = waiting.remove(0);
    drop(waiting);
    assert_eq!(
        lane.leader_command_slots.available_permits(),
        LEADER_COMMAND_CAPACITY - 2
    );
    pause.resume.notify_one();
    let second = next.await.unwrap();
    assert_eq!(owner.strong_count(), 0);
    let original = store
        .lookup_renewal_confirmation(authority.term, &first)
        .await
        .unwrap();
    assert!(original.applied.index < second.intent.index);
    assert_eq!(
        lane.leader_command_slots.available_permits(),
        LEADER_COMMAND_CAPACITY
    );
    let withdrawn = heartbeat_fixture(store, 9_552, "Queued renewal");
    assert!(matches!(
        store
            .lookup_renewal_confirmation(authority.term, &withdrawn)
            .await,
        Err(RenewalError::ConfirmationUnavailable)
    ));
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn leader_command_awaits_both_phases_past_one_rpc_deadline() {
    let seed = review_seed(308);
    eprintln!("seed {seed}: both leader command phases keep the receipt pending");
    let group = Group::start(seed, 1).await;
    let store = group.node(0);
    let authority = store.leader_command_authority().await.unwrap();
    store
        .pin_renewal_roster(authority.membership)
        .await
        .unwrap();
    let lane = store.replication.as_ref().unwrap();
    let pause = Pause::default();
    *lane.pause_leader_confirmation.lock().unwrap() = Some(pause.clone());
    let command = heartbeat_fixture(store, 9_580, "Two phases");
    let mut caller = Box::pin(store.propose_leader_command(authority, command));
    tokio::select! {
        result = &mut caller => panic!("seed {seed}: renewal finished before its pause: {result:?}"),
        result = tokio::time::timeout(TEST_TIMEOUT, pause.entered.notified()) => result.unwrap(),
    }
    tokio::time::advance(RPC_TIMEOUT + Duration::from_millis(1)).await;
    assert!(futures_util::poll!(&mut caller).is_pending());
    pause.resume.notify_one();
    let receipt = caller.await.unwrap();
    assert!(receipt.intent.index < receipt.applied.index);
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn oversized_keyed_renewal_is_rejected_without_stalling_apply() {
    let group = Group::start_group(review_seed(308), 1, GateMode::Test, false).await;
    let store = group.node(0);
    let authority = store.leader_command_authority().await.unwrap();
    loss_clock(&group.gates[0], 308, 10);
    store
        .pin_renewal_roster(authority.membership)
        .await
        .unwrap();
    let host = format!("execution {}", Uuid::from_u128(60_000));
    let valid = heartbeat_fixture(store, 9_500, &host);
    let Command::V2(mut body) = valid.clone();
    let canaveral_domain::Mutation::Initialise {
        installation_name, ..
    } = &mut body.mutation
    else {
        unreachable!();
    };
    *installation_name = "x".repeat(16 * 1024);
    let oversized = Command::V2(body);
    let rejected = store
        .propose_leader_command(authority, oversized.clone())
        .await
        .unwrap();
    assert_eq!(
        rejected.outcome,
        canaveral_domain::Applied::Rejected(canaveral_domain::ErrorCode::ReceiptQuotaExceeded)
            .into()
    );
    assert!(store
        .lookup_renewal_confirmation(authority.term, &oversized)
        .await
        .is_err());
    let receipt = store
        .propose_leader_command(authority, valid.clone())
        .await
        .unwrap();
    assert!(receipt.applied.index > rejected.applied.index);
    assert_eq!(
        store
            .lookup_renewal_confirmation(authority.term, &valid)
            .await
            .unwrap()
            .applied,
        receipt.applied
    );
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn active_renewal_receipts_survive_churn_snapshot_and_restart_until_retired() {
    let seed = review_seed(306);
    eprintln!("seed {seed}: active execution confirmation retention");
    let mut group = Group::start_group(seed, 1, GateMode::Test, false).await;
    let store = group.node(0);
    let authority = store.leader_command_authority().await.unwrap();
    loss_clock(&group.gates[0], 306, 10);
    store
        .pin_renewal_roster(authority.membership)
        .await
        .unwrap();
    let key = Uuid::from_u128(60_000);
    let first = heartbeat_fixture(store, 9_500, &format!("execution {key}"));
    let original = store
        .propose_leader_command(authority, first.clone())
        .await
        .unwrap();
    for index in 1..=65 {
        let other = Uuid::from_u128(60_000 + index);
        let request = heartbeat_fixture(store, 9_500 + index, &format!("execution {other}"));
        store
            .propose_leader_command(authority, request)
            .await
            .unwrap();
    }
    assert_eq!(
        store
            .lookup_renewal_confirmation(authority.term, &first)
            .await
            .unwrap()
            .applied,
        original.applied
    );
    assert!(store
        .renewal_commit_evidence(original.applied)
        .await
        .unwrap()
        .is_some());

    let directory = tempfile::tempdir().unwrap();
    let marker = StoreMarker {
        node_id: Uuid::from_u128(306),
        ..store.marker()
    };
    let peer = PeerIdentity::from_marker(marker, 1);
    let mut options = ReplicationOptions::new(group.network.attach(peer).unwrap());
    options.seed_peers.push(group.peer(0));
    options.gate = Arc::new(TestGate::default());
    let receiver =
        SqliteStore::create_replicated_learner(directory.path().join("store.db"), marker, options)
            .await
            .unwrap();
    let image = snapshot::build(&store.database).await.unwrap();
    snapshot::install(&receiver.database, image.meta, image.snapshot)
        .await
        .unwrap();
    assert_eq!(
        receiver
            .lookup_renewal_confirmation(authority.term, &first)
            .await
            .unwrap()
            .applied,
        original.applied
    );
    assert_eq!(
        receiver
            .renewal_commit_evidence(original.applied)
            .await
            .unwrap(),
        None
    );

    group.stop(0).await;
    group.restart(0).await;
    let store = group.node(0);
    assert_eq!(
        store
            .lookup_renewal_confirmation(authority.term, &first)
            .await
            .unwrap()
            .applied,
        original.applied
    );
    let next = store.leader_command_authority().await.unwrap();
    let replacement = store
        .propose_leader_command(next, first.clone())
        .await
        .unwrap();
    assert!(matches!(
        store
            .lookup_renewal_confirmation(authority.term, &first)
            .await,
        Err(RenewalError::ConfirmationUnavailable)
    ));
    assert_eq!(
        store
            .renewal_commit_evidence(original.applied)
            .await
            .unwrap(),
        None
    );
    let retirement = heartbeat_fixture(store, 9_700, &format!("retire {key}"));
    let Command::V2(mut rejected) = retirement.clone();
    rejected.actor = canaveral_domain::Actor::Anonymous;
    assert!(matches!(
        store.propose(Command::V2(rejected)).await.unwrap(),
        Outcome::V1(canaveral_domain::Applied::Rejected(_))
    ));
    assert_eq!(
        store
            .lookup_renewal_confirmation(next.term, &first)
            .await
            .unwrap()
            .applied,
        replacement.applied
    );
    assert_eq!(
        store.propose(retirement).await.unwrap(),
        canaveral_domain::Applied::Empty.into()
    );
    assert!(matches!(
        store.lookup_renewal_confirmation(next.term, &first).await,
        Err(RenewalError::ConfirmationUnavailable)
    ));
    assert_eq!(
        store
            .renewal_commit_evidence(replacement.applied)
            .await
            .unwrap(),
        None
    );
    let image = snapshot::build(&store.database).await.unwrap();
    snapshot::install(&receiver.database, image.meta, image.snapshot)
        .await
        .unwrap();
    assert!(matches!(
        receiver
            .lookup_renewal_confirmation(authority.term, &first)
            .await,
        Err(RenewalError::ConfirmationUnavailable)
    ));
    receiver.shutdown().await.unwrap();
    group.stop(0).await;
    group.restart(0).await;
    assert!(matches!(
        group
            .node(0)
            .lookup_renewal_confirmation(next.term, &first)
            .await,
        Err(RenewalError::ConfirmationUnavailable)
    ));
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn renewal_lookup_keeps_interleaved_confirmations_and_refuses_after_prune() {
    let group = Group::start_group(review_seed(291), 1, GateMode::Test, false).await;
    let store = group.node(0);
    let authority = store.leader_command_authority().await.unwrap();
    *group.gates[0].renewal_instant.lock().unwrap() = Some(RenewalInstant {
        origin: Uuid::from_u128(8_500),
        elapsed_nanos: 10,
    });
    store
        .pin_renewal_roster(authority.membership)
        .await
        .unwrap();
    let first = heartbeat_fixture(store, 9_500, "First host");
    // Match request ID even across hosts to exercise the full command key.
    let second = heartbeat_fixture(store, 9_500, "Second host");
    let a = store
        .propose_leader_command(authority, first.clone())
        .await
        .unwrap();
    let b = store
        .propose_leader_command(authority, second.clone())
        .await
        .unwrap();
    assert!(a.applied.index < b.applied.index);
    for (command, expected) in [(first.clone(), a.applied), (second, b.applied)] {
        let found = store
            .lookup_renewal_confirmation(authority.term, &command)
            .await
            .unwrap();
        assert_eq!(found.applied, expected);
        let proof = store
            .renewal_commit_evidence(found.applied)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(proof.confirmation, expected);
        group.gates[0]
            .renewal_clock_step
            .store(1, Ordering::Release);
        store
            .sign_renewal(&found, move |signed, applied| {
                assert_eq!(signed, proof);
                assert_eq!(*applied, command);
            })
            .await
            .unwrap();
    }
    let Command::V2(mut changed_stamp) = first.clone();
    changed_stamp.at += 1;
    assert!(matches!(
        store
            .lookup_renewal_confirmation(authority.term, &Command::V2(changed_stamp))
            .await,
        Err(RenewalError::ConfirmationUnavailable)
    ));
    let before_retry = store.health().await.unwrap().last_applied;
    assert_eq!(
        store
            .propose_leader_command(authority, first.clone())
            .await
            .unwrap()
            .applied,
        a.applied
    );
    assert_eq!(store.health().await.unwrap().last_applied, before_retry);

    let local_image = snapshot::build(&store.database).await.unwrap();
    snapshot::install(&store.database, local_image.meta, local_image.snapshot)
        .await
        .unwrap();
    assert!(store
        .renewal_commit_evidence(a.applied)
        .await
        .unwrap()
        .is_some());
    let image = snapshot::build(&store.database).await.unwrap();
    let directory = tempfile::tempdir().unwrap();
    let marker = StoreMarker {
        node_id: Uuid::from_u128(8_501),
        ..store.marker()
    };
    let restored = SqliteStore::create_empty_member(directory.path().join("state.db"), marker)
        .await
        .unwrap();
    snapshot::install(&restored.database, image.meta, image.snapshot)
        .await
        .unwrap();
    assert_eq!(
        restored
            .lookup_renewal_confirmation(authority.term, &first)
            .await
            .unwrap()
            .applied,
        a.applied
    );
    assert_eq!(
        restored.renewal_commit_evidence(a.applied).await.unwrap(),
        None
    );
    restored.shutdown().await.unwrap();

    for sequence in 9_501..9_564 {
        let command = heartbeat_fixture(store, sequence, "Second host");
        store
            .propose_leader_command(authority, command)
            .await
            .unwrap();
    }
    assert!(matches!(
        store
            .lookup_renewal_confirmation(authority.term, &first)
            .await,
        Err(RenewalError::ConfirmationUnavailable)
    ));
    assert_eq!(
        store.renewal_commit_evidence(a.applied).await.unwrap(),
        None
    );
    assert!(matches!(
        store.sign_renewal(&a, |_, _| ()).await,
        Err(RenewalError::ConfirmationUnavailable)
    ));
    group.close().await;
}

#[cfg(unix)]
fn renewal_crash_options() -> (PeerIdentity, ReplicationOptions) {
    let local = PeerIdentity {
        installation_id: Uuid::from_u128(8_600),
        node_id: Uuid::from_u128(8_601),
        incarnation: 1,
        epoch: 1,
    };
    let network = MemoryNetwork::new(292, Arc::new(TokioClock));
    let mut options = ReplicationOptions::new(network.attach(local).unwrap());
    let gate = TestGate::default();
    gate.renewal_clock_step.store(1, Ordering::Release);
    *gate.renewal_instant.lock().unwrap() = Some(RenewalInstant {
        origin: Uuid::from_u128(8_602),
        elapsed_nanos: 10,
    });
    options.gate = Arc::new(gate);
    (local, options)
}

#[cfg(unix)]
#[tokio::test]
async fn renewal_confirmation_crash_child() {
    use std::io::Write;
    let Some(path) = std::env::var_os("CANAVERAL_RENEWAL_CRASH_PATH") else {
        return;
    };
    let (_, options) = renewal_crash_options();
    let store = SqliteStore::create_replicated(path, OpenOptions::default(), options)
        .await
        .unwrap();
    bootstrap(&store).await;
    let authority = store.leader_command_authority().await.unwrap();
    store
        .pin_renewal_roster(authority.membership)
        .await
        .unwrap();
    if std::env::var_os("CANAVERAL_RENEWAL_CRASH_BEFORE_APPLY").is_some() {
        println!("RENEWAL_TERM {}", authority.term);
        std::io::stdout().flush().unwrap();
        store
            .database
            .run(|handle| {
                handle.fault = Some(crate::tests::Fault::Park(
                    crate::tests::Point::AfterRenewalCommit,
                ));
                Ok(())
            })
            .await
            .unwrap();
    }
    let command = heartbeat_fixture(&store, 9_510, "Crash host");
    let receipt = store
        .propose_leader_command(authority, command)
        .await
        .unwrap();
    println!(
        "RENEWAL_COMMITTED {}",
        serde_json::to_string(&(authority.term, receipt.applied)).unwrap()
    );
    std::io::stdout().flush().unwrap();
    std::future::pending::<()>().await;
}

#[cfg(unix)]
#[tokio::test]
async fn renewal_confirmation_survives_sigkill_before_signing_and_retries_in_new_term() {
    for before_apply in [false, true] {
        renewal_sigkill_round(before_apply).await;
    }
}

#[cfg(unix)]
async fn renewal_sigkill_round(before_apply: bool) {
    use std::os::unix::process::ExitStatusExt;
    use tokio::io::AsyncBufReadExt;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("state.db");
    let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "--exact",
            "replication::tests::renewal_confirmation_crash_child",
            "--nocapture",
        ])
        .env("CANAVERAL_RENEWAL_CRASH_PATH", &path)
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true);
    if before_apply {
        child.env("CANAVERAL_RENEWAL_CRASH_BEFORE_APPLY", "1");
    }
    let mut child = child.spawn().unwrap();
    let mut output = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
    let (term, confirmation): (u64, Option<LogPosition>) =
        tokio::time::timeout(TEST_TIMEOUT, async {
            let mut term = None;
            while let Some(line) = output.next_line().await.unwrap() {
                if let Some(record) = line.strip_prefix("RENEWAL_COMMITTED ") {
                    let (term, confirmation) = serde_json::from_str(record).unwrap();
                    return (term, Some(confirmation));
                }
                if let Some(record) = line.strip_prefix("RENEWAL_TERM ") {
                    term = Some(record.parse().unwrap());
                }
                if line == "STORE_CHILD PARKED" {
                    assert!(before_apply);
                    return (term.unwrap(), None);
                }
            }
            panic!("child exited before committing renewal");
        })
        .await
        .unwrap();
    child.start_kill().unwrap();
    assert_eq!(child.wait().await.unwrap().signal(), Some(9));
    let (local, options) = renewal_crash_options();
    let marker = StoreMarker {
        node_id: local.node_id,
        installation_id: local.installation_id,
        epoch: local.epoch,
    };
    let store = SqliteStore::open_replicated(path, marker, options)
        .await
        .unwrap();
    let command = heartbeat_fixture(&store, 9_510, "Crash host");
    let old = store
        .lookup_renewal_confirmation(term, &command)
        .await
        .unwrap();
    if let Some(confirmation) = confirmation {
        assert_eq!(old.applied, confirmation);
    }
    let sealed = store
        .renewal_commit_evidence(old.applied)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(sealed.committing_term, term);
    assert!(matches!(
        store.sign_renewal(&old, |_, _| ()).await,
        Err(RenewalError::ConfirmationUnavailable)
    ));
    let next = store.leader_command_authority().await.unwrap();
    assert!(next.term > term);
    assert!(matches!(
        store.lookup_renewal_confirmation(next.term, &command).await,
        Err(RenewalError::ConfirmationUnavailable)
    ));
    let renewed = store
        .propose_leader_command(next, command.clone())
        .await
        .unwrap();
    assert!(renewed.applied.index > old.applied.index);
    let proof = store
        .sign_renewal(&renewed, |proof, _| proof)
        .await
        .unwrap();
    assert_eq!(proof.committing_term, next.term);
    assert_eq!(
        store
            .lookup_renewal_confirmation(term, &command)
            .await
            .unwrap()
            .applied,
        old.applied
    );
    store.shutdown().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn pinned_three_voters_reopen_and_apply_a_current_term_entry() {
    let seed = review_seed(293);
    eprintln!("seed {seed}: restart every pinned voter");
    let mut group = Group::start_group(seed, 3, GateMode::Test, true).await;
    let authority = group.node(0).leader_command_authority().await.unwrap();
    for index in 0..3 {
        group
            .node(index)
            .pin_renewal_roster(authority.membership)
            .await
            .unwrap();
        group.gates[index]
            .refuse_membership_appends
            .store(true, Ordering::Release);
        group.gates[index]
            .postpone_campaign
            .store(true, Ordering::Release);
    }
    for index in 0..3 {
        group.stop(index).await;
    }
    for index in 0..3 {
        group.restart(index).await;
    }
    let mut backend = crate::raft::Backend(group.node(0).database.clone());
    let prefix = backend.try_get_log_entries(..).await.unwrap();
    assert!(prefix
        .iter()
        .any(|entry| matches!(entry.payload, crate::raft::Payload::Control(..))));
    for follower in 1..3 {
        group
            .network
            .replay_append_prefix(group.id(0), group.id(follower), prefix.clone());
    }
    group.gates[0]
        .postpone_campaign
        .store(false, Ordering::Release);
    assert_eq!(group.leader(usize::MAX).await, 0);
    let leader = group.node(0);
    let next = leader.leader_command_authority().await.unwrap();
    assert!(next.term > authority.term);
    assert_eq!(next.membership, authority.membership);
    let last = leader
        .database
        .run(|handle| Ok(crate::raft::last_applied(&handle.connection)?.unwrap()))
        .await
        .unwrap();
    assert_eq!(last.committed_leader_id().term, next.term);
    for follower in 1..3 {
        group.applied(follower, last.index).await;
        group
            .node(follower)
            .pin_renewal_roster(authority.membership)
            .await
            .unwrap();
    }
    assert!((1..3).all(|follower| group
        .network
        .prefix_was_replayed(group.id(0), group.id(follower))));
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn append_gate_screens_only_new_entries_and_refuses_applied_conflicts() {
    let seed = review_seed(294);
    eprintln!("seed {seed}: verify the admitted append splice and reply");
    let group = Group::start_group(seed, 3, GateMode::Test, true).await;
    let leader = group.node(0);
    let follower = group.node(1);
    let source = group.identities[0];
    let lane = follower.replication.as_ref().unwrap();
    let gate = &group.gates[1];
    let membership = leader.view().await.unwrap().committed.revision.unwrap();
    let mut log = crate::raft::Backend(follower.database.clone());
    let vote = log.read_vote().await.unwrap().unwrap();
    let entries = log.try_get_log_entries(..).await.unwrap();
    let offset = entries
        .iter()
        .rposition(|entry| entry.log_id.index == membership.index)
        .unwrap();
    let historical = entries[offset].clone();
    assert!(matches!(
        historical.payload,
        crate::raft::Payload::Control(..)
    ));
    let previous = entries[offset - 1].log_id;
    let through = entries.last().unwrap().log_id;
    let make_request = |vote, entries| {
        Request::Append(
            AppendEntriesRequest {
                vote,
                prev_log_id: Some(previous),
                entries,
                leader_commit: None,
            },
            false,
        )
    };

    gate.refuse_membership_appends
        .store(true, Ordering::Release);
    let accepted = lane
        .dispatch(
            source,
            make_request(vote, vec![historical.clone()]),
            &mut None,
        )
        .await
        .unwrap();
    assert!(matches!(accepted, Response::Append(Ok(Some(id)), _) if id == historical.log_id));

    gate.refuse_appends.store(true, Ordering::Release);
    let deferred = lane
        .dispatch(
            source,
            make_request(vote, vec![historical.clone()]),
            &mut None,
        )
        .await
        .unwrap();
    assert!(matches!(deferred, Response::Deferred));
    gate.refuse_appends.store(false, Ordering::Release);

    let new_vote = Vote::new_committed(vote.leader_id().term + 1, source.node_id);
    let next = crate::raft::Entry {
        log_id: crate::raft::LogId::new(new_vote.leader_id().to_committed(), through.index + 1),
        payload: historical.payload.clone(),
    };
    let mut extended = entries[offset..].to_vec();
    extended.push(next);
    let deferred = lane
        .dispatch(source, make_request(new_vote, extended.clone()), &mut None)
        .await
        .unwrap();
    assert!(
        matches!(deferred, Response::Deferred),
        "application gate accepted membership"
    );
    gate.refuse_membership_appends
        .store(false, Ordering::Release);
    follower.pin_renewal_roster(membership).await.unwrap();
    let deferred = lane
        .dispatch(source, make_request(new_vote, extended), &mut None)
        .await
        .unwrap();
    assert!(
        matches!(deferred, Response::Deferred),
        "pinned roster accepted membership"
    );

    let mut changed_content = historical.clone();
    changed_content.payload = crate::raft::Payload::Blank;
    let mut changed_term = historical;
    changed_term.log_id = crate::raft::LogId::new(
        new_vote.leader_id().to_committed(),
        changed_term.log_id.index,
    );
    for conflict in [changed_content, changed_term] {
        let conflicting_id = conflict.log_id;
        let reply = lane
            .dispatch(source, make_request(new_vote, vec![conflict]), &mut None)
            .await
            .unwrap();
        assert!(matches!(
            reply,
            Response::Append(Err(openraft::raft::StreamAppendError::Conflict(id)), None)
                if id == conflicting_id
        ));
    }
    assert_eq!(log.read_vote().await.unwrap(), Some(vote));
    let after = log.try_get_log_entries(..).await.unwrap();
    assert_eq!(
        crate::database::encode(&after).unwrap(),
        crate::database::encode(&entries).unwrap()
    );
    follower.raft.trigger().snapshot().await.unwrap();
    follower
        .raft
        .wait(Some(TEST_TIMEOUT))
        .metrics(
            |metrics| metrics.snapshot.is_some_and(|id| id.index >= through.index),
            "snapshot before compacted-prefix probes",
        )
        .await
        .unwrap();
    follower
        .raft
        .trigger()
        .purge_log(previous.index)
        .await
        .unwrap();
    follower
        .raft
        .wait(Some(TEST_TIMEOUT))
        .metrics(
            |metrics| metrics.purged == Some(previous),
            "exact purge boundary",
        )
        .await
        .unwrap();
    // A compacted body alone earns no credit. The retained anchor and
    // resident suffix together still identify the real matched position.
    let send = |entries| {
        Request::Append(
            AppendEntriesRequest {
                vote,
                prev_log_id: None,
                entries,
                leader_commit: None,
            },
            false,
        )
    };
    let reply = lane
        .dispatch(source, send(entries[..offset - 1].to_vec()), &mut None)
        .await
        .unwrap();
    assert!(matches!(
        reply,
        Response::Append(Err(openraft::raft::StreamAppendError::Conflict(id)), Some(anchor))
            if id == entries[offset - 2].log_id && anchor == previous
    ));
    let reply = lane
        .dispatch(source, send(entries[..offset].to_vec()), &mut None)
        .await
        .unwrap();
    assert!(matches!(reply, Response::Append(Ok(Some(id)), _) if id == previous));
    let reply = lane
        .dispatch(source, send(entries), &mut None)
        .await
        .unwrap();
    assert!(matches!(reply, Response::Append(Ok(Some(id)), _) if id == through));
    group.close().await;
}

fn loss_fixture_key(operation_id: Uuid) -> canaveral_domain::RecordKey {
    use canaveral_domain::{ReceiptKey, ReceiptPrincipal, RecordKey};
    RecordKey::Receipt(ReceiptKey {
        principal: ReceiptPrincipal::Internal,
        method: "INTERNAL".to_owned(),
        path: "loss-fixture".to_owned(),
        operation_id,
    })
}

fn loss_fixture_fingerprint(
    evidence: &LossApplyEvidence,
    observed: u64,
) -> StorageResult<canaveral_domain::Fingerprint> {
    Ok(canaveral_domain::Fingerprint::of(&crate::database::encode(
        &(
            evidence.installation_id,
            evidence.epoch,
            evidence.membership,
            evidence.subject,
            evidence.operation_id,
            evidence.intent,
            evidence.confirmation,
            observed,
        ),
    )?))
}

fn clock_tick(expected_at: u64) -> Command {
    Command::V2(canaveral_domain::CommandV2 {
        actor: canaveral_domain::Actor::Internal,
        at: u64::MAX,
        operation: None,
        if_match: None,
        mutation: canaveral_domain::Mutation::AdvanceClock {
            expected_at,
            elapsed_seconds: 1,
        },
    })
}

async fn committed_clock(store: &SqliteStore) -> u64 {
    let view = store
        .read(canaveral_domain::Query {
            actor: canaveral_domain::Actor::Internal,
            at: u64::MAX,
            kind: canaveral_domain::QueryKind::Clock,
        })
        .await
        .unwrap()
        .unwrap();
    let canaveral_domain::View::Clock(at) = view.value else {
        panic!("clock view")
    };
    at
}

#[tokio::test(start_paused = true)]
async fn clock_requires_the_current_single_voter_proof() {
    let seed = 9079;
    println!("seed {seed}: clock admission and stale revision");
    let mut group = Group::start_group(seed, 1, GateMode::Test, true).await;
    let stale = group.node(0).leader_command_authority().await.unwrap();
    let learner_index = group.stage_test_learner(0).await;
    let leader = group.node(0);
    let at = committed_clock(leader).await;
    let tick = clock_tick(at);
    assert!(leader.ephemeral_clock_available().await.unwrap());
    assert_eq!(
        leader.propose(tick.clone()).await.unwrap(),
        rejected_leader_command()
    );
    assert!(leader
        .propose_leader_command(stale, tick.clone())
        .await
        .is_err());
    let authority = leader.leader_command_authority().await.unwrap();
    let learner = group.node(learner_index);
    assert!(learner.leader_command_authority().await.is_err());
    assert!(learner
        .propose_leader_command(authority, tick.clone())
        .await
        .is_err());
    assert!(learner
        .propose_leader_command(
            LeaderCommandAuthority {
                leader: group.identities[learner_index],
                ..authority
            },
            tick.clone(),
        )
        .await
        .is_err());
    assert_eq!(durable_clock(learner).await.at, at);
    let Command::V2(mut foreign) = tick.clone();
    foreign.actor = canaveral_domain::Actor::Anonymous;
    assert_eq!(
        leader.propose(Command::V2(foreign.clone())).await.unwrap(),
        rejected_leader_command()
    );
    assert!(leader
        .propose_leader_command(authority, Command::V2(foreign))
        .await
        .is_err());
    assert_eq!(committed_clock(leader).await, at);
    for _ in 0..2 {
        assert_eq!(
            leader
                .propose_leader_command(authority, tick.clone())
                .await
                .unwrap()
                .outcome,
            Outcome::V1(canaveral_domain::Applied::Empty)
        );
        assert_eq!(committed_clock(leader).await, at + 1);
    }
    group.close().await;

    let group = Group::start_group(seed + 1, 3, GateMode::Test, true).await;
    let leader = group.node(0);
    let at = committed_clock(leader).await;
    let tick = clock_tick(at);
    let authority = leader.leader_command_authority().await.unwrap();
    assert!(!leader.ephemeral_clock_available().await.unwrap());
    assert_eq!(
        group.node(1).propose(tick.clone()).await.unwrap(),
        rejected_leader_command()
    );
    assert!(leader
        .replication
        .as_ref()
        .unwrap()
        .dispatch(
            group.identities[1],
            Request::Propose(tick.clone()),
            &mut None
        )
        .await
        .is_err());
    assert!(leader
        .propose_leader_command(authority, tick)
        .await
        .is_err());
    assert_eq!(committed_clock(leader).await, at);
    assert_deadlines_stay_frozen(&group, at).await;
    group.close().await;
}

// Drive caller time past the nominal lifetimes without waiting a day or
// changing the kernel clock. The three healthy voters retain one clock value.
async fn assert_deadlines_stay_frozen(group: &Group, at: u64) {
    use crate::tests::{command, initialise, operator};
    use canaveral_domain::{
        Actor, Applied, Collection, Command, CredentialKind, JoinToken, JoinTokenState, Mutation,
        Query, QueryKind, Resource, SetupGrant, Subject, View, RECEIPT_REPLAY_WINDOW,
    };

    let leader = group.node(0);
    assert!(
        matches!(leader.view().await.unwrap().committed.voter_sets.as_slice(), [voters] if voters.len() == 3)
    );
    let kind = CredentialKind::Join;
    let verifier = kind.verifier(&kind.generate().unwrap()).unwrap();
    let issue = command(
        operator(),
        9081,
        None,
        Mutation::CreateJoinToken {
            id: Uuid::from_u128(9081),
            verifier,
            ttl_seconds: Some(60),
            name: None,
            roles: None,
        },
    );
    let issued = leader.propose(issue.clone()).await.unwrap();
    assert!(matches!(
        issued,
        Outcome::V1(Applied::Resource(Resource::JoinToken(_)))
    ));
    let setup_kind = CredentialKind::Setup;
    let setup = setup_kind
        .verifier(&setup_kind.generate().unwrap())
        .unwrap();
    let invitation = leader
        .propose(command(
            operator(),
            9083,
            None,
            Mutation::CreateOrganisation {
                organisation_id: Uuid::from_u128(9083),
                name: "Frozen-clock invitation".into(),
                first_owner_id: Uuid::from_u128(9084),
                setup: Some(SetupGrant {
                    id: Uuid::from_u128(9085),
                    verifier: setup,
                    expires_at: at + 60,
                }),
            },
        ))
        .await
        .unwrap();
    assert!(matches!(
        invitation,
        Outcome::V1(Applied::Resource(Resource::Organisation(_)))
    ));
    let future = at + 2 * RECEIPT_REPLAY_WINDOW;
    // The absolute samples exceed the session, setup, join and receipt lifetimes.
    for index in 0..3 {
        let voter = group.node(index);
        let view = voter
            .read(Query {
                actor: operator(),
                at: future,
                kind: QueryKind::Get(Subject::Installation),
            })
            .await
            .unwrap()
            .unwrap()
            .value;
        assert!(matches!(view, View::Resource(Resource::Installation(_))));
        let list = voter
            .read(Query {
                actor: operator(),
                at: future,
                kind: QueryKind::List {
                    collection: Collection::JoinTokens,
                    after: None,
                    limit: 1,
                },
            })
            .await
            .unwrap()
            .unwrap()
            .value;
        assert!(matches!(list, View::Page(page) if matches!(
            page.items.as_slice(),
            [Resource::JoinToken(JoinToken { state: JoinTokenState::Available, .. })]
        )));
        let setup_status = voter
            .read(Query {
                actor: Actor::Setup(setup),
                at: future,
                kind: QueryKind::CheckSetup,
            })
            .await
            .unwrap()
            .unwrap()
            .value;
        assert_eq!(setup_status, View::SetupUsable);
        assert_eq!(committed_clock(voter).await, at);
    }
    let Command::V2(mut replay) = issue;
    replay.at = future;
    assert_eq!(leader.propose(Command::V2(replay)).await.unwrap(), issued);

    let Command::V2(initial) = initialise(leader.identity());
    let Mutation::Initialise { inventory, .. } = initial.mutation else {
        unreachable!()
    };
    let Command::V2(mut claim) = command(
        Actor::Join(verifier),
        9082,
        None,
        Mutation::EnrolNode {
            node_id: Uuid::from_u128(9082),
            previous_incarnation: None,
            name: "Frozen-clock host".into(),
            inventory,
            mesh_public_key: "frozen-clock-host".into(),
            enrolment_public_key: None,
            endpoints: vec![],
        },
    );
    claim.at = future;
    assert!(matches!(
        leader.propose(Command::V2(claim)).await.unwrap(),
        Outcome::V1(Applied::Resource(Resource::Node(_)))
    ));
    assert_eq!(committed_clock(leader).await, at);
}

#[tokio::test(start_paused = true)]
async fn snapshot_retains_ephemeral_rows_and_pending_clock_authority() {
    use canaveral_domain::{Collection, Object, Query, QueryKind, Resource, Subject, View};
    let seed = 9081;
    println!("seed {seed}: snapshot during pending clock intent");
    let mut group = Group::start_group(seed, 1, GateMode::Test, true).await;
    let learner = group.stage_test_learner(0).await;
    let leader = group.node(0);
    let (_, project, request_id, _) = crate::tests::seed_ephemeral_queue(leader).await;
    let at = committed_clock(leader).await;
    let tick = clock_tick(at);
    let authority = leader.leader_command_authority().await.unwrap();
    let pause = Pause::default();
    *leader
        .replication
        .as_ref()
        .unwrap()
        .pause_leader_confirmation
        .lock()
        .unwrap() = Some(pause.clone());
    let (result, ()) = tokio::join!(
        leader.propose_leader_command(authority, tick.clone()),
        async {
            tokio::time::timeout(TEST_TIMEOUT, pause.entered.notified())
                .await
                .unwrap();
            let vote = leader
                .raft
                .with_raft_state(|state| *state.vote_ref())
                .await
                .unwrap();
            let image = snapshot::build(&leader.database).await.unwrap();
            let receiver = group.node(learner);
            receiver
                .raft
                .install_full_snapshot(vote, image)
                .await
                .unwrap();
            receiver
                .database
                .run(move |handle| {
                    let pending = super::leader_command::pending(&handle.connection)?.unwrap();
                    let pending = serde_json::to_value(pending).unwrap();
                    assert_eq!(
                        pending["request"]["authority"],
                        serde_json::to_value(authority).unwrap()
                    );
                    assert_eq!(
                        pending["request"]["command"],
                        serde_json::to_value(tick).unwrap()
                    );
                    Ok(())
                })
                .await
                .unwrap();
            let trust = receiver.applied_trust();
            assert!(trust.borrow().leaf_pins.contains_key(&group.id(learner)));
            let view = receiver
                .database
                .snapshot(move |rows| {
                    Ok(canaveral_domain::read_view(
                        rows,
                        Query {
                            actor: crate::tests::operator(),
                            at: u64::MAX,
                            kind: QueryKind::Get(Subject::Object(Object {
                                id: request_id,
                                collection: Collection::Ephemeral { project },
                            })),
                        },
                    ))
                })
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .value;
            assert!(
                matches!(view, View::Resource(Resource::Ephemeral(request)) if request.id == request_id)
            );
            assert_eq!(committed_clock(leader).await, at);
            pause.resume.notify_one();
        },
    );
    let receipt = result.unwrap();
    group.applied(learner, receipt.applied.index).await;
    assert_eq!(durable_clock(group.node(learner)).await.at, at + 1);
    group.close().await;
}

fn loss_fixture_entries(
    authority: LeaderCommandAuthority,
    previous: crate::raft::LogId,
) -> [crate::raft::Entry; 3] {
    use crate::raft::{Entry, LogId, Payload};
    let request = Box::new(LeaderCommand {
        authority,
        command: leader_test_command(),
    });
    let leader = previous.committed_leader_id();
    let intent = LogId::new(*leader, previous.index + 1);
    let at = LogPosition::from_log_id(&intent);
    [
        Entry {
            log_id: intent,
            payload: Payload::Normal(Prepared::LeaderIntent(request.clone())),
        },
        Entry {
            log_id: LogId::new(*leader, intent.index + 1),
            payload: Payload::Normal(Prepared::LeaderConfirmation {
                intent: at,
                request: request.clone(),
            }),
        },
        Entry {
            log_id: LogId::new(*leader, intent.index + 2),
            payload: Payload::Normal(Prepared::LeaderConfirmation {
                intent: at,
                request,
            }),
        },
    ]
}

fn loss_entry_identity(entry: &crate::raft::Entry) -> EntryIdentity {
    EntryIdentity {
        position: LogPosition::from_log_id(&entry.log_id),
        digest: canaveral_domain::Fingerprint::of(&crate::database::encode(entry).unwrap()),
    }
}

fn loss_clock(gate: &TestGate, origin: u128, elapsed_nanos: u64) {
    *gate.renewal_instant.lock().unwrap() = Some(RenewalInstant {
        origin: Uuid::from_u128(origin),
        elapsed_nanos,
    });
}

async fn make_loss_group(
    seed: u64,
    directory: tempfile::TempDir,
) -> (Group, LeaderCommandAuthority) {
    let group = Group::start_group_in(seed, 3, GateMode::Test, false, directory).await;
    let authority = group.node(0).leader_command_authority().await.unwrap();
    for replica in 0..3 {
        *group.gates[replica].loss_subject.lock().unwrap() = Some(LossSubject {
            node_id: Uuid::from_u128(99_400),
            incarnation: 2,
        });
        loss_clock(&group.gates[replica], 100 + replica as u128, 10);
        group
            .node(replica)
            .pin_renewal_roster(authority.membership)
            .await
            .unwrap();
        if replica != 0 {
            group.gates[replica]
                .postpone_campaign
                .store(true, Ordering::Release);
        }
    }
    (group, authority)
}

async fn hold_loss(store: &SqliteStore, hold: bool) {
    store
        .update_gate_state(move |state| {
            if hold {
                state.put("hold-loss-confirmation", b"yes")
            } else {
                state.remove("hold-loss-confirmation")
            }
        })
        .await
        .unwrap();
}

#[test]
fn append_match_is_scoped_to_the_probe_or_exact_retry() {
    let node = Uuid::from_u128(100);
    let old = Vote::new_committed(1, node).leader_id().to_committed();
    let next = Vote::new_committed(2, node).leader_id().to_committed();
    let prefix = crate::raft::LogId::new(old, 3);
    let replaced = crate::raft::LogId::new(old, 4);
    let conflict = crate::raft::LogId::new(next, 4);
    let retry = crate::raft::LogId::new(next, 5);
    assert!(append_match_in_request(Some(prefix), &[], Some(prefix)));
    assert!(!append_match_in_request(Some(prefix), &[], Some(replaced)));
    assert!(!append_match_in_request(
        Some(conflict),
        &[retry],
        Some(replaced)
    ));
    assert!(append_match_in_request(
        Some(conflict),
        &[retry],
        Some(retry)
    ));
}

#[tokio::test(start_paused = true)]
async fn loss_deferral_keeps_prefix_probes_independent_and_requires_durable_retry() {
    let seed = review_seed(299);
    eprintln!("seed {seed}: confirmation deferral and prefix probes");
    let (group, authority) = make_loss_group(seed, tempfile::tempdir().unwrap()).await;
    for replica in 1..3 {
        hold_loss(group.node(replica), true).await;
    }
    let leader = group.node(0);
    let command = leader_test_command();
    let Command::V2(mut unidentified) = command.clone();
    unidentified.operation = None;
    assert!(leader
        .propose_leader_command(authority, Command::V2(unidentified))
        .await
        .is_err());
    // The local-leader path is the only one that admits this command class.
    for replica in 0..3 {
        assert_eq!(
            group.node(replica).propose(command.clone()).await.unwrap(),
            rejected_leader_command()
        );
    }
    assert!(group
        .node(1)
        .propose_leader_command(authority, command.clone())
        .await
        .is_err());
    let proposal = leader.propose_leader_command(authority, command.clone());
    let unblock = async {
        for replica in 1..3 {
            let gate = &group.gates[replica];
            tokio::time::timeout(TEST_TIMEOUT, gate.deferred_suffix.notified())
                .await
                .unwrap();
            let mut prefix = gate.prefix_ack.subscribe();
            let initial = *prefix.borrow_and_update();
            tokio::time::timeout(TEST_TIMEOUT, prefix.wait_for(|count| *count > initial))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(
                group
                    .node(replica)
                    .oldest_historical_loss_pin()
                    .await
                    .unwrap(),
                None
            );
        }
        let held = leader.oldest_historical_loss_pin().await.unwrap().unwrap();
        assert!(leader.health().await.unwrap().last_applied < Some(held));
        hold_loss(group.node(1), false).await;
        held
    };
    let (receipt, held) = tokio::join!(proposal, unblock);
    let receipt = receipt.unwrap();
    assert_eq!(receipt.applied.index, held);
    let mut backend = crate::raft::Backend(leader.database.clone());
    use openraft::RaftLogReader;
    let exact = loss_entry_identity(&backend.try_get_log_entries(held..=held).await.unwrap()[0]);
    let evidence = leader.loss_commit_evidence(exact).await.unwrap().unwrap();
    assert_eq!(evidence.committing_term, authority.term);
    assert_eq!(evidence.issuer, authority.leader);
    let mut stale = exact;
    stale.position.index += 1;
    assert_eq!(leader.loss_commit_evidence(stale).await.unwrap(), None);
    assert_eq!(
        leader.lookup_loss_outcome(command.clone()).await.unwrap(),
        Some(receipt.outcome.clone())
    );
    assert_eq!(
        group.node(2).oldest_historical_loss_pin().await.unwrap(),
        None
    );
    group.applied(1, held).await;
    assert_eq!(
        group.node(1).loss_commit_evidence(exact).await.unwrap(),
        None
    );
    leader.propose(edit(299)).await.unwrap();
    hold_loss(group.node(2), false).await;
    group.applied(2, held).await;
    wait_loss_release(&group).await;
    group.converge(0).await;
    assert_eq!(
        group.node(2).lookup_loss_outcome(command).await.unwrap(),
        Some(receipt.outcome)
    );
    group.close().await;
}

async fn leave_loss_for_successor(
    group: &mut Group,
    authority: LeaderCommandAuthority,
) -> EntryIdentity {
    hold_loss(group.node(2), true).await;
    let pause = Pause::default();
    let successor = group.node(1).replication.as_ref().unwrap();
    *successor.pause_loss_append_reply.lock().unwrap() = Some(pause.clone());
    let lane = group.node(0).replication.as_ref().unwrap().clone();
    let original = tokio::spawn(async move {
        lane.write_leader_command(authority, leader_test_command(), ())
            .await
    });
    tokio::time::timeout(TEST_TIMEOUT, pause.entered.notified())
        .await
        .unwrap();
    let position = group
        .node(1)
        .oldest_historical_loss_pin()
        .await
        .unwrap()
        .unwrap();
    assert!(group.node(0).health().await.unwrap().last_applied < Some(position));
    let mut backend = crate::raft::Backend(group.node(1).database.clone());
    let exact = loss_entry_identity(
        &backend
            .try_get_log_entries(position..=position)
            .await
            .unwrap()[0],
    );
    assert_eq!(
        group.node(1).loss_commit_evidence(exact).await.unwrap(),
        None
    );
    group.stop(0).await;
    pause.resume.notify_one();
    assert!(original.await.unwrap().is_err());
    for gate in &group.gates {
        *gate.renewal_instant.lock().unwrap() = None;
    }
    hold_loss(group.node(2), false).await;
    exact
}

#[tokio::test(start_paused = true)]
async fn inherited_loss_commits_without_a_fresh_timer_under_its_successor() {
    let seed = review_seed(300);
    eprintln!("seed {seed}: inherit a durably matched confirmation");
    let (mut group, authority) = make_loss_group(seed, tempfile::tempdir().unwrap()).await;
    let exact = leave_loss_for_successor(&mut group, authority).await;
    let command = leader_test_command();
    group.gates[1]
        .postpone_campaign
        .store(false, Ordering::Release);
    assert_eq!(group.leader(0).await, 1);
    let leader = group.node(1);
    let outcome = leader
        .lookup_loss_outcome(command.clone())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        outcome,
        Outcome::V1(canaveral_domain::Applied::Session(_))
    ));
    let proof = leader.loss_commit_evidence(exact).await.unwrap().unwrap();
    assert!(proof.committing_term > exact.position.term);
    assert_eq!(proof.issuer, group.identities[1]);
    assert!(proof.committed_through.index > exact.position.index);
    assert_eq!(leader.oldest_historical_loss_pin().await.unwrap(), None);
    group.restart(0).await;
    group.applied(0, exact.position.index).await;
    group.applied(2, exact.position.index).await;
    wait_loss_release(&group).await;
    group.converge(1).await;
    assert_eq!(
        group.node(0).lookup_loss_outcome(command).await.unwrap(),
        Some(outcome)
    );
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn loss_admission_rechecks_applied_grant_revision_and_clock_origin() {
    let seed = review_seed(302);
    eprintln!("seed {seed}: grant cutoff and clock origin races");
    let (mut group, authority) = make_loss_group(seed, tempfile::tempdir().unwrap()).await;
    let leader = group.node(0);
    let gate = &group.gates[0];
    *gate.loss_bounds.lock().unwrap() = Some([Some(2), Some(5), Some(100)]);
    let command = leader_test_command();
    // The first current-term quorum barrier establishes the anchor.
    assert!(leader
        .propose_leader_command(authority, command.clone())
        .await
        .is_err());
    loss_clock(gate, 100, 20);
    let Command::V2(mut grant) = renewal_test_command();
    let canaveral_domain::Mutation::SignIn { verifier, .. } = &mut grant.mutation else {
        unreachable!();
    };
    let kind = canaveral_domain::CredentialKind::Session;
    *verifier = kind
        .verifier(&format!(
            "{}BAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8",
            kind.prefix()
        ))
        .unwrap();
    let grant = leader
        .propose_leader_command(authority, Command::V2(grant))
        .await
        .unwrap();
    assert!(matches!(
        grant.outcome,
        Outcome::V1(canaveral_domain::Applied::Session(_))
    ));
    loss_clock(gate, 100, 24);
    let before = leader.health().await.unwrap().last_applied;
    assert!(leader
        .propose_leader_command(authority, command.clone())
        .await
        .is_err());
    assert_eq!(leader.health().await.unwrap().last_applied, before);
    for replica in 1..3 {
        group.applied(replica, grant.applied.index).await;
        assert_eq!(
            group
                .node(replica)
                .renewal_cutoff()
                .await
                .unwrap()
                .unwrap()
                .at
                .elapsed_nanos,
            10
        );
    }

    loss_clock(gate, 100, 25);
    *gate.loss_bounds.lock().unwrap() = Some([Some(2), None, Some(100)]);
    assert!(leader
        .propose_leader_command(authority, command.clone())
        .await
        .is_err());
    *gate.loss_bounds.lock().unwrap() = Some([Some(2), Some(5), Some(100)]);
    let lane = leader.replication.as_ref().unwrap();
    for change in ["revision", "origin", "uncertain"] {
        let pause = Pause::default();
        *lane.pause_leader_confirmation.lock().unwrap() = Some(pause.clone());
        let loss = leader.propose_leader_command(authority, command.clone());
        let interrupt = async {
            tokio::time::timeout(TEST_TIMEOUT, pause.entered.notified())
                .await
                .unwrap();
            match change {
                "revision" => leader
                    .database
                    .run(|handle| {
                        // Keep the term, applied predecessor and clock identical.
                        let mut state: serde_json::Value =
                            crate::database::raft_state(&handle.connection, "renewal")?.unwrap();
                        state["cutoff_revision"] =
                            (state["cutoff_revision"].as_u64().unwrap() + 1).into();
                        crate::database::save_raft_state(&handle.connection, "renewal", &state)
                    })
                    .await
                    .unwrap(),
                "origin" => loss_clock(gate, 200, 1_000),
                "uncertain" => *gate.renewal_instant.lock().unwrap() = None,
                _ => unreachable!(),
            }
            pause.resume.notify_one();
        };
        let (result, ()) = tokio::join!(loss, interrupt);
        assert!(result.is_err(), "{change}");
        assert_eq!(
            leader.oldest_historical_loss_pin().await.unwrap(),
            None,
            "{change}"
        );
        assert_eq!(
            leader.lookup_loss_outcome(command.clone()).await.unwrap(),
            None
        );
        if change == "origin" {
            assert!(leader
                .propose_leader_command(authority, command.clone())
                .await
                .is_err());
            loss_clock(gate, 200, 1_005);
        }
    }
    // The failed phase must invalidate the old anchor even if the same
    // origin reappears before another request samples the clock.
    loss_clock(gate, 200, 1_010);
    assert!(leader
        .propose_leader_command(authority, command.clone())
        .await
        .is_err());
    loss_clock(gate, 300, 2_000);
    assert!(leader
        .propose_leader_command(authority, command.clone())
        .await
        .is_err());
    loss_clock(gate, 300, 2_005);
    let receipt = leader
        .propose_leader_command(authority, command.clone())
        .await
        .unwrap();
    assert!(matches!(
        receipt.outcome,
        Outcome::V1(canaveral_domain::Applied::Session(_))
    ));

    // Snapshots keep the domain result and conservatively rebase the local cutoff.
    group.applied(1, receipt.applied.index).await;
    group.applied(2, receipt.applied.index).await;
    wait_loss_release(&group).await;
    let image = snapshot::build(&leader.database).await.unwrap();
    let snapshot_position = LogPosition::from_log_id(&image.meta.last_log_id.unwrap());
    loss_clock(&group.gates[1], 501, 3_000);
    snapshot::install(&group.node(1).database, image.meta, image.snapshot)
        .await
        .unwrap();
    group.stop(1).await;
    group.restart(1).await;
    assert_eq!(
        group.node(1).renewal_cutoff().await.unwrap(),
        Some(RenewalCutoff {
            through: snapshot_position,
            at: RenewalInstant {
                origin: Uuid::from_u128(501),
                elapsed_nanos: 3_000
            },
        })
    );
    assert_eq!(
        group
            .node(1)
            .lookup_loss_outcome(command.clone())
            .await
            .unwrap(),
        Some(receipt.outcome)
    );
    let Command::V2(mut changed) = command;
    let canaveral_domain::Mutation::SignIn { expires_at, .. } = &mut changed.mutation else {
        unreachable!();
    };
    *expires_at += 1;
    assert_eq!(
        group
            .node(1)
            .lookup_loss_outcome(Command::V2(changed))
            .await
            .unwrap(),
        Some(
            canaveral_domain::Applied::Rejected(canaveral_domain::ErrorCode::OperationConflict)
                .into()
        )
    );
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn loss_clock_change_after_preflight_stops_before_storage_credit() {
    let seed = review_seed(304);
    eprintln!("seed {seed}: clock origin changes after assigned confirmation preflight");
    let (mut group, authority) = make_loss_group(seed, tempfile::tempdir().unwrap()).await;
    let leader = group.node(0);
    let original = leader.health().await.unwrap().last_applied.unwrap();
    *group.gates[0].loss_clock_after_preflight.lock().unwrap() = Some(RenewalInstant {
        origin: Uuid::from_u128(304),
        elapsed_nanos: 100,
    });
    let command = leader_test_command();
    assert!(leader
        .propose_leader_command(authority, command.clone())
        .await
        .is_err());
    leader
        .raft
        .wait(Some(TEST_TIMEOUT))
        .metrics(
            |metrics| metrics.running_state.is_err() || metrics.state == ServerState::Shutdown,
            "loss clock changed after Raft accepted the append",
        )
        .await
        .unwrap();
    assert!(leader.gate_faulted());
    assert_eq!(
        leader.health().await.unwrap().last_applied,
        Some(original + 1)
    );
    assert_eq!(leader.oldest_historical_loss_pin().await.unwrap(), None);
    group.stop(0).await;
    group.restart(0).await;
    assert_eq!(group.leader(usize::MAX).await, 0);
    let leader = group.node(0);
    let next = leader.leader_command_authority().await.unwrap();
    assert!(next.term > authority.term);
    assert_eq!(
        leader.lookup_loss_outcome(command.clone()).await.unwrap(),
        None
    );
    *group.gates[0].loss_bounds.lock().unwrap() = Some([Some(2), Some(5), None]);
    assert!(leader
        .propose_leader_command(next, command.clone())
        .await
        .is_err());
    loss_clock(&group.gates[0], 304, 105);
    assert!(leader.propose_leader_command(next, command).await.is_ok());
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn fresh_loss_waits_from_each_new_leaders_installation() {
    let seed = review_seed(305);
    eprintln!("seed {seed}: two successive loss leader installations");
    let (mut group, first) = make_loss_group(seed, tempfile::tempdir().unwrap()).await;
    let command = leader_test_command();
    for gate in &group.gates {
        *gate.loss_bounds.lock().unwrap() = Some([Some(2), Some(5), None]);
    }
    assert!(group
        .node(0)
        .propose_leader_command(first, command.clone())
        .await
        .is_err());
    group.gates[0]
        .postpone_campaign
        .store(true, Ordering::Release);
    group.stop(0).await;
    group.gates[1]
        .postpone_campaign
        .store(false, Ordering::Release);
    assert_eq!(group.leader(0).await, 1);
    loss_clock(&group.gates[1], 101, 100);
    let second = group.node(1).leader_command_authority().await.unwrap();
    assert!(second.term > first.term);
    assert!(group
        .node(1)
        .propose_leader_command(second, command.clone())
        .await
        .is_err());
    group.restart(0).await;
    let through = group.node(1).leader_barrier().await.unwrap().through.index;
    group.applied(0, through).await;
    group.applied(2, through).await;
    group.stop(1).await;
    group.gates[2]
        .postpone_campaign
        .store(false, Ordering::Release);
    assert_eq!(group.leader(1).await, 2);
    loss_clock(&group.gates[2], 102, 500);
    let third = group.node(2).leader_command_authority().await.unwrap();
    assert!(third.term > second.term);
    assert!(group
        .node(2)
        .propose_leader_command(third, command.clone())
        .await
        .is_err());
    loss_clock(&group.gates[2], 102, 505);
    let receipt = group
        .node(2)
        .propose_leader_command(third, command)
        .await
        .unwrap();
    assert!(matches!(
        receipt.outcome,
        Outcome::V1(canaveral_domain::Applied::Session(_))
    ));
    group.close().await;
}

async fn wait_loss_release(group: &Group) {
    tokio::time::timeout(TEST_TIMEOUT, async {
        for node in group.nodes.iter().flatten() {
            while node.oldest_retained_loss_slot().await.unwrap().is_some() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    })
    .await
    .expect("all pinned voters applied the retention release");
}

async fn publish_and_purge(store: &SqliteStore, through: u64) {
    tokio::time::timeout(TEST_TIMEOUT, async {
        while store.health().await.unwrap().snapshot_last_index < Some(through) {
            store.raft.trigger().snapshot().await.unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("publish snapshot through retained loss");
    // Openraft must observe the published image before a manual purge.
    store
        .raft
        .wait(Some(TEST_TIMEOUT))
        .metrics(
            |metrics| metrics.snapshot.is_some_and(|id| id.index >= through),
            "snapshot received",
        )
        .await
        .unwrap();
    store.raft.trigger().purge_log(through).await.unwrap();
    store
        .raft
        .wait(Some(TEST_TIMEOUT))
        .metrics(
            |metrics| metrics.purged.is_some_and(|id| id.index >= through),
            "purge snapshot-covered log after loss retention release",
        )
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn held_loss_slot_survives_compaction_with_or_without_leader_change() {
    for replace_leader in [false, true] {
        let seed = review_seed(if replace_leader { 307 } else { 306 });
        eprintln!("seed {seed}: pinned voter returns, replace leader {replace_leader}");
        let (mut group, authority) = make_loss_group(seed, tempfile::tempdir().unwrap()).await;
        let leader = group.node(0);
        let boundary = leader.health().await.unwrap().last_applied.unwrap();
        publish_and_purge(leader, boundary).await;
        hold_loss(group.node(2), true).await;
        let pause = Pause::default();
        *group
            .node(1)
            .replication
            .as_ref()
            .unwrap()
            .pause_loss_append_reply
            .lock()
            .unwrap() = Some(pause.clone());
        let lane = leader.replication.as_ref().unwrap().clone();
        let write = tokio::spawn(async move {
            lane.write_leader_command(authority, leader_test_command(), ())
                .await
        });
        tokio::time::timeout(TEST_TIMEOUT, pause.entered.notified())
            .await
            .unwrap();
        let slot = group
            .node(1)
            .oldest_historical_loss_pin()
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            group.node(1).health().await.unwrap().last_applied,
            Some(slot - 1)
        );
        group.stop(1).await;
        pause.resume.notify_one();
        hold_loss(group.node(2), false).await;
        let (_, receipt) = write.await.unwrap().unwrap();
        assert_eq!(receipt.applied.index, slot);
        // The release worker must actually attempt to collect witnesses
        // while voter 1 is absent, even on a paused Tokio clock.
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(group
            .node(0)
            .replication
            .as_ref()
            .unwrap()
            .release_loss_prefix_once()
            .await
            .is_err());

        assert_eq!(
            group.node(0).oldest_retained_loss_slot().await.unwrap(),
            Some(slot)
        );

        // A store that already resolved its own pin still has to report
        // power-loss-durable progress while the cluster-wide hold is active.
        group
            .node(0)
            .database
            .run(|handle| {
                handle
                    .connection
                    .execute_batch(
                        "CREATE TEMP TRIGGER assert_full_apply BEFORE UPDATE ON raft_state
                 WHEN NEW.key = 'applied' AND (SELECT synchronous FROM pragma_synchronous) != 2
                 BEGIN SELECT RAISE(ABORT, 'held-prefix apply requires FULL'); END;",
                    )
                    .map_err(crate::database::sql_error)?;
                Ok(())
            })
            .await
            .unwrap();
        for sequence in 1..=4 {
            group.node(0).propose(edit(sequence)).await.unwrap();
        }
        let leader = group.node(0);
        let pause = Pause::default();
        *leader
            .replication
            .as_ref()
            .unwrap()
            .pause_leader_confirmation
            .lock()
            .unwrap() = Some(pause.clone());
        let first = heartbeat_fixture(leader, 9_550, "Renewal during loss retention");
        let guard = Arc::new(());
        let owner = Arc::downgrade(&guard);
        let mut caller =
            Box::pin(leader.propose_leader_command_with_guard(authority, first.clone(), guard));
        tokio::select! {
            result = &mut caller => panic!("seed {seed}: renewal finished before its pause: {result:?}"),
            result = tokio::time::timeout(TEST_TIMEOUT, pause.entered.notified()) => result.unwrap(),
        }
        drop(caller);
        assert_eq!(owner.strong_count(), 1);
        let next = heartbeat_fixture(leader, 9_551, "Queued renewal during loss retention");
        let mut waiting = Box::pin(leader.propose_leader_command(authority, next));
        assert!(futures_util::poll!(&mut waiting).is_pending());
        pause.resume.notify_one();
        let second = waiting.await.unwrap();
        let first = leader
            .lookup_renewal_confirmation(authority.term, &first)
            .await
            .unwrap();
        assert_eq!(first.outcome, canaveral_domain::Applied::Empty.into());
        assert_eq!(second.outcome, canaveral_domain::Applied::Empty.into());
        assert!(first.applied.index < second.intent.index);
        assert_eq!(owner.strong_count(), 0);

        let through = group.node(0).health().await.unwrap().last_applied.unwrap();
        group.applied(2, through).await;
        for index in [0, 2] {
            let survivor = group.node(index);
            assert_eq!(
                survivor.oldest_retained_loss_slot().await.unwrap(),
                Some(slot)
            );
            let result = snapshot::build(&survivor.database).await;
            assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::WouldBlock));
            survivor.raft.trigger().snapshot().await.unwrap();
            survivor.raft.trigger().purge_log(through).await.unwrap();
            assert!(!crate::raft::Backend(survivor.database.clone())
                .try_get_log_entries(slot..=slot)
                .await
                .unwrap()
                .is_empty());
        }

        let leader = if replace_leader {
            group.stop(0).await;
            group.gates[2]
                .postpone_campaign
                .store(false, Ordering::Release);
            2
        } else {
            0
        };
        group.restart(1).await;
        assert_eq!(group.leader(usize::MAX).await, leader);
        group.applied(1, through).await;
        assert_eq!(
            group.node(1).oldest_historical_loss_pin().await.unwrap(),
            None
        );
        assert_eq!(
            group
                .node(1)
                .lookup_loss_outcome(leader_test_command())
                .await
                .unwrap(),
            Some(receipt.outcome),
        );
        if replace_leader {
            // The new leader and the previously stranded voter have a
            // working quorum. Compaction still waits for the absent voter.
            group.node(2).propose(edit(5)).await.unwrap();
            assert_eq!(
                group.node(2).oldest_retained_loss_slot().await.unwrap(),
                Some(slot)
            );
            group.restart(0).await;
        }
        wait_loss_release(&group).await;
        publish_and_purge(group.node(leader), through).await;
        group.close().await;
    }
}

#[tokio::test(start_paused = true)]
async fn a_regaining_leader_restarts_the_loss_wait_without_a_clock_restart() {
    let seed = review_seed(308);
    eprintln!("seed {seed}: durable local wait across two changes of term");
    let (mut group, first) = make_loss_group(seed, tempfile::tempdir().unwrap()).await;
    let command = leader_test_command();
    *group.gates[0].loss_bounds.lock().unwrap() = Some([Some(2), Some(5), None]);
    assert!(group
        .node(0)
        .propose_leader_command(first, command.clone())
        .await
        .is_err());
    loss_clock(&group.gates[0], 100, 15);
    group.gates[0]
        .postpone_campaign
        .store(true, Ordering::Release);
    group.gates[1]
        .postpone_campaign
        .store(false, Ordering::Release);
    for peer in [1, 2] {
        group.network.cut(group.id(0), group.id(peer), true);
        group.network.cut(group.id(peer), group.id(0), true);
    }
    assert_eq!(group.leader(0).await, 1);
    let second = group.node(1).leader_command_authority().await.unwrap();
    for peer in [1, 2] {
        group.network.cut(group.id(0), group.id(peer), false);
        group.network.cut(group.id(peer), group.id(0), false);
    }
    let through = group.node(1).leader_barrier().await.unwrap().through.index;
    group.applied(0, through).await;
    group.stop(1).await;
    group.gates[0]
        .postpone_campaign
        .store(false, Ordering::Release);
    assert_eq!(group.leader(1).await, 0);
    let regained = group.node(0).leader_command_authority().await.unwrap();
    assert!(regained.term > second.term);
    assert!(group
        .node(0)
        .propose_leader_command(regained, command.clone())
        .await
        .is_err());
    loss_clock(&group.gates[0], 100, 20);
    assert!(matches!(
        group
            .node(0)
            .propose_leader_command(regained, command)
            .await
            .unwrap()
            .outcome,
        Outcome::V1(canaveral_domain::Applied::Session(_))
    ));
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn loss_operation_replays_through_raft_compaction_and_snapshot_install() {
    let seed = review_seed(309);
    eprintln!("seed {seed}: replicated loss replay through compacted history");
    let mut group = Group::start_group(seed, 1, GateMode::Test, true).await;
    let learner = group.stage_test_learner(0).await;
    let leader = group.node(0);
    let authority = leader.leader_command_authority().await.unwrap();
    group.applied(learner, authority.membership.index).await;
    for index in [0, learner] {
        *group.gates[index].loss_subject.lock().unwrap() = Some(LossSubject {
            node_id: Uuid::from_u128(99_309),
            incarnation: 2,
        });
        loss_clock(&group.gates[index], 100 + index as u128, 10);
        group
            .node(index)
            .pin_renewal_roster(authority.membership)
            .await
            .unwrap();
    }
    for index in [0, learner] {
        group.gates[index]
            .record_loss_evidence
            .store(true, Ordering::Release);
    }
    let learner_snapshot = group
        .node(learner)
        .health()
        .await
        .unwrap()
        .snapshot_last_index;
    group.stop(learner).await;
    let command = leader_test_command();
    let Command::V2(mut changed) = command.clone();
    let canaveral_domain::Mutation::SignIn { expires_at, .. } = &mut changed.mutation else {
        unreachable!();
    };
    *expires_at += 1;
    let changed = Command::V2(changed);
    let leader = group.node(0);
    let original = leader
        .propose_leader_command(authority, command.clone())
        .await
        .unwrap();
    assert!(matches!(
        original.outcome,
        Outcome::V1(canaveral_domain::Applied::Session(_))
    ));
    let Command::V2(body) = &command;
    let key = loss_fixture_key(body.operation.as_ref().unwrap().id);
    let initial_record = leader
        .database
        .snapshot({
            let key = key.clone();
            move |rows| canaveral_domain::Reader::get(rows, &key)
        })
        .await
        .unwrap()
        .unwrap();
    let replay = leader
        .propose_leader_command(authority, command.clone())
        .await
        .unwrap();
    assert!(replay.applied.index > original.applied.index);
    assert_eq!(replay.outcome, original.outcome);
    let refusal = leader
        .propose_leader_command(authority, changed.clone())
        .await
        .unwrap();
    assert!(refusal.applied.index > replay.applied.index);
    assert_eq!(
        refusal.outcome,
        canaveral_domain::Applied::Rejected(canaveral_domain::ErrorCode::OperationConflict).into()
    );

    wait_loss_release(&group).await;
    let end = leader.health().await.unwrap().last_applied.unwrap();
    publish_and_purge(leader, end).await;
    assert_eq!(
        leader.lookup_loss_outcome(command.clone()).await.unwrap(),
        Some(original.outcome.clone())
    );
    assert_eq!(
        leader.lookup_loss_outcome(changed.clone()).await.unwrap(),
        Some(refusal.outcome.clone())
    );
    let after_purge = leader
        .propose_leader_command(authority, command.clone())
        .await
        .unwrap();
    assert!(after_purge.applied.index > end);
    assert_eq!(after_purge.outcome, original.outcome);
    group.restart(learner).await;
    group.applied(learner, end).await;
    let restored = group.node(learner);
    let restored_record = restored
        .database
        .snapshot(move |rows| canaveral_domain::Reader::get(rows, &key))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(restored_record, initial_record);
    let installed = restored.health().await.unwrap().snapshot_last_index;
    assert!(installed > learner_snapshot && installed >= Some(end));
    // A learner serves no linearizable read, so it refuses the lookup; its
    // installed snapshot still answers both commands through the gate.
    assert!(matches!(
        restored.lookup_loss_outcome(command.clone()).await,
        Err(crate::StoreError::Unavailable)
    ));
    for (command, outcome) in [(command, original.outcome), (changed, refusal.outcome)] {
        let gate = group.gates[learner].clone();
        assert_eq!(
            restored
                .database
                .snapshot(move |rows| gate.lookup_loss_outcome(&command, rows))
                .await
                .unwrap(),
            Some(outcome)
        );
    }
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn loss_apply_receives_identical_assigned_evidence_on_every_replica() {
    let seed = review_seed(313);
    eprintln!("seed {seed}: exact confirmation context inside domain apply");
    let (group, authority) = make_loss_group(seed, tempfile::tempdir().unwrap()).await;
    for gate in &group.gates {
        gate.record_loss_evidence.store(true, Ordering::Release);
    }
    let lane = manual_loss_release(&group);
    let command = leader_test_command();
    let Command::V2(body) = &command;
    let operation_id = body.operation.as_ref().unwrap().id;
    let observed = body.at;
    let receipt = group
        .node(0)
        .propose_leader_command(authority, command)
        .await
        .unwrap();
    let slot = receipt.applied.index;
    let mut backend = crate::raft::Backend(group.node(0).database.clone());
    let entries = backend.try_get_log_entries(slot - 1..=slot).await.unwrap();
    let expected = LossApplyEvidence {
        installation_id: group.identities[0].installation_id,
        epoch: group.identities[0].epoch,
        membership: authority.membership,
        subject: group.gates[0].loss_subject.lock().unwrap().unwrap(),
        operation_id,
        intent: loss_entry_identity(&entries[0]),
        confirmation: loss_entry_identity(&entries[1]),
    };
    let expected = canaveral_domain::Record::Receipt {
        at: observed,
        fingerprint: loss_fixture_fingerprint(&expected, observed).unwrap(),
        outcome: receipt.outcome,
    };
    for replica in 0..3 {
        group.applied(replica, slot).await;
        let saved = group
            .node(replica)
            .database
            .snapshot(move |rows| {
                canaveral_domain::Reader::get(rows, &loss_fixture_key(operation_id))
            })
            .await
            .unwrap();
        assert_eq!(saved.as_ref(), Some(&expected));
    }
    loss_voters_matched(&group, slot).await;
    lane.release_loss_prefix_once().await.unwrap();
    wait_loss_release(&group).await;
    group.close().await;
}

fn manual_loss_release(group: &Group) -> Arc<Replication> {
    for replica in group.nodes.iter().flatten() {
        replica
            .replication
            .as_ref()
            .unwrap()
            .manual_loss_release
            .store(true, Ordering::Release);
    }
    group.node(0).replication.as_ref().unwrap().clone()
}

async fn loss_voters_matched(group: &Group, slot: u64) {
    let followers = group
        .identities
        .iter()
        .skip(1)
        .map(|peer| peer.node_id)
        .collect::<Vec<_>>();
    group
        .node(0)
        .raft
        .wait(Some(TEST_TIMEOUT))
        .metrics(
            move |metrics| {
                metrics.replication.as_ref().is_some_and(|peers| {
                    followers.iter().all(|voter| {
                        peers
                            .get(voter)
                            .copied()
                            .flatten()
                            .is_some_and(|id| id.index >= slot)
                    })
                })
            },
            "every follower reported its exact durable match",
        )
        .await
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn loss_release_requires_a_voters_durable_apply_not_just_its_match() {
    let seed = review_seed(310);
    eprintln!("seed {seed}: matched voter reports an older durable apply");
    let (group, authority) = make_loss_group(seed, tempfile::tempdir().unwrap()).await;
    let lane = manual_loss_release(&group);
    let receipt = group
        .node(0)
        .propose_leader_command(authority, leader_test_command())
        .await
        .unwrap();
    let slot = receipt.applied.index;
    for replica in 1..3 {
        group.applied(replica, slot).await;
    }
    loss_voters_matched(&group, slot).await;
    let follower = group.node(1).replication.as_ref().unwrap();
    let previous = crate::raft::Backend(group.node(1).database.clone())
        .try_get_log_entries(slot - 1..slot)
        .await
        .unwrap()[0]
        .log_id;
    *follower.test_progress.lock().unwrap() = Some(previous);
    assert!(lane.release_loss_prefix_once().await.is_err());
    let health = group
        .node(0)
        .health()
        .await
        .unwrap()
        .loss_retention
        .unwrap();
    assert_eq!(health.resolving_slot, slot);
    assert!(health.voters_without_proof.contains(&group.id(1)));
    *follower.test_progress.lock().unwrap() = None;
    lane.release_loss_prefix_once().await.unwrap();
    wait_loss_release(&group).await;
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn loss_release_does_not_clear_a_newer_intent() {
    let seed = review_seed(311);
    eprintln!("seed {seed}: newer loss intent overlaps earlier release proof");
    let (group, authority) = make_loss_group(seed, tempfile::tempdir().unwrap()).await;
    let lane = manual_loss_release(&group);
    let original = group
        .node(0)
        .propose_leader_command(authority, leader_test_command())
        .await
        .unwrap();
    for replica in 1..3 {
        group.applied(replica, original.applied.index).await;
    }
    loss_voters_matched(&group, original.applied.index).await;
    let pause = Pause::default();
    *lane.pause_loss_release.lock().unwrap() = Some(pause.clone());
    let release = tokio::spawn({
        let lane = lane.clone();
        async move { lane.release_loss_prefix_once().await }
    });
    tokio::time::timeout(TEST_TIMEOUT, pause.entered.notified())
        .await
        .unwrap();
    let newer = group
        .node(0)
        .propose_leader_command(authority, leader_test_command())
        .await
        .unwrap();
    assert!(newer.applied.index > original.applied.index);
    for replica in 1..3 {
        group.applied(replica, newer.applied.index).await;
    }
    loss_voters_matched(&group, newer.applied.index).await;
    pause.resume.notify_one();
    release.await.unwrap().unwrap();
    group.applied(0, newer.applied.index + 1).await;
    let held = group
        .node(0)
        .health()
        .await
        .unwrap()
        .loss_retention
        .unwrap();
    assert_eq!(held.oldest_retained_slot, original.applied.index);
    assert_eq!(held.resolving_slot, newer.applied.index);
    lane.release_loss_prefix_once().await.unwrap();
    wait_loss_release(&group).await;
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn the_loss_byte_budget_blocks_local_and_forwarded_writes_but_preserves_recovery() {
    let seed = review_seed(312);
    eprintln!("seed {seed}: a missing voter pins the log at the byte limit");
    let (mut group, authority) = make_loss_group(seed, tempfile::tempdir().unwrap()).await;
    group.stop(2).await;
    let leader = group.node(0);
    leader
        .database
        .set_loss_retention_limits(LossRetentionLimits {
            max_bytes: 2,
            warning_bytes: 1,
        });
    // The intent can start with an empty held span. Its exact confirmation
    // must still fit logically when the two-byte limit has been reached.
    let receipt = leader
        .propose_leader_command(authority, leader_test_command())
        .await
        .unwrap();
    group.applied(1, receipt.applied.index).await;
    let health = leader.health().await.unwrap().loss_retention.unwrap();
    assert_eq!(health.oldest_retained_slot, receipt.applied.index);
    assert_eq!(health.entries, 2);
    assert!(health.warning && health.bytes > health.limits.max_bytes);
    assert!(health.voters_without_proof.contains(&group.id(2)));
    for replica in 0..2 {
        assert_eq!(
            group.node(replica).propose(edit(1)).await,
            Err(StoreError::LossRetentionFull)
        );
    }
    assert!(crate::raft::Backend(leader.database.clone())
        .try_get_log_entries(receipt.applied.index + 1..)
        .await
        .unwrap()
        .is_empty());
    group.restart(2).await;
    group.applied(2, receipt.applied.index).await;
    wait_loss_release(&group).await;
    assert_eq!(group.node(0).health().await.unwrap().loss_retention, None);
    group.node(0).propose(edit(1)).await.unwrap();
    group.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn loss_match_crash_child() {
    use crate::tests::{Fault, Point};
    let Some(parent) = std::env::var_os("CANAVERAL_LOSS_MATCH_DIR") else {
        return;
    };
    let directory = tempfile::tempdir_in(parent).unwrap();
    let (mut group, authority) = make_loss_group(301, directory).await;
    let trial = std::env::var("CANAVERAL_LOSS_MATCH_POINT").unwrap();
    if matches!(
        trial.as_str(),
        "before-inherited-apply" | "after-inherited-apply"
    ) {
        let exact = leave_loss_for_successor(&mut group, authority).await;
        println!("LOSS_GROUP {}", group.directory.path().display());
        println!("LOSS_SLOT {}", exact.position.index);
        let point = if trial == "before-inherited-apply" {
            Point::BeforeLossResolutionCommit
        } else {
            Point::AfterLossResolutionCommit
        };
        group
            .node(1)
            .database
            .run(move |handle| {
                handle.fault = Some(Fault::Park(point));
                Ok(())
            })
            .await
            .unwrap();
        group.gates[1]
            .postpone_campaign
            .store(false, Ordering::Release);
        return std::future::pending::<()>().await;
    }
    let leader = group.node(0);
    println!("LOSS_GROUP {}", group.directory.path().display());
    let point = match trial.as_str() {
        "before" => Point::BeforeLossMatchCommit,
        "after" => Point::AfterLossMatchCommit,
        _ => unreachable!(),
    };
    leader
        .database
        .run(move |handle| {
            handle.fault = Some(Fault::Park(point));
            Ok(())
        })
        .await
        .unwrap();
    loop {
        // An unavailable reply can arrive before Raft assigned the slot.
        // Retry the same immutable operation and recover the actual pinned
        // slot from SQLite once the child emits the durable fault event.
        match leader
            .propose_leader_command(authority, leader_test_command())
            .await
        {
            Err(StoreError::Unavailable) => tokio::time::sleep(Duration::from_millis(25)).await,
            reply => panic!("loss proposal returned before its parked fault: {reply:?}"),
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn loss_commit_frontier_survives_sigkill_before_local_apply() {
    use std::os::unix::process::ExitStatusExt;
    use tokio::io::AsyncBufReadExt;
    for boundary in [
        "before",
        "after",
        "before-inherited-apply",
        "after-inherited-apply",
    ] {
        eprintln!("seed 301: SIGKILL {boundary} durable matching frontier");
        let parent = tempfile::tempdir().unwrap();
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "replication::tests::loss_match_crash_child",
                "--nocapture",
            ])
            .env("CANAVERAL_LOSS_MATCH_DIR", parent.path())
            .env("CANAVERAL_LOSS_MATCH_POINT", boundary)
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = child.spawn().unwrap();
        let mut lines = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
        let (directory, slot): (std::path::PathBuf, Option<u64>) =
            tokio::time::timeout(Duration::from_secs(120), async {
                let mut directory = None;
                let mut slot = None;
                while let Some(line) = lines.next_line().await.unwrap() {
                    if let Some(path) = line.strip_prefix("LOSS_GROUP ") {
                        directory = Some(path.into());
                    }
                    if let Some(value) = line.strip_prefix("LOSS_SLOT ") {
                        slot = Some(value.parse().unwrap());
                    }
                    if line == "STORE_CHILD PARKED" {
                        return (directory.unwrap(), slot);
                    }
                }
                panic!("loss match child exited at {boundary}");
            })
            .await
            .unwrap_or_else(|_| panic!("seed 301: child never reached {boundary}"));
        child.start_kill().unwrap();
        assert_eq!(child.wait().await.unwrap().signal(), Some(9));
        let slot = if let Some(slot) = slot {
            slot
        } else {
            let path = directory.join("0/state.db");
            let connection = rusqlite::Connection::open_with_flags(
                path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            connection
                .query_row("SELECT max(position) FROM loss_pins", [], |row| {
                    row.get::<_, i64>(0)
                })
                .expect("parked origin durably wrote a confirmation pin") as u64
        };
        let mut durable_matches = 0;
        for replica in 0..3 {
            let marker = StoreMarker {
                installation_id: Uuid::from_u128(50_301),
                node_id: Uuid::from_u128(100 + replica),
                epoch: 1,
            };
            let db = Database::open(
                directory.join(replica.to_string()).join("state.db"),
                crate::database::OpenMode::Existing(marker.into()),
                true,
            )
            .unwrap();
            let (pin, applied, committed, outcome) = db
                .run(move |handle| {
                    let tx = &handle.connection;
                    Ok((
                        super::loss_history::pins_in(tx, slot, slot)?,
                        crate::raft::last_applied(tx)?.unwrap().index,
                        super::loss_history::recover_committed(tx)?.map(|position| position.index),
                        TestGate::default().lookup_loss_outcome(
                            &leader_test_command(),
                            &crate::records::Rows::new(tx, None),
                        )?,
                    ))
                })
                .await
                .unwrap();
            if pin || applied >= slot {
                durable_matches += 1;
            }
            if replica == 0 && matches!(boundary, "before" | "after") {
                assert!(pin);
                assert_eq!(applied, slot - 1);
                assert_eq!(committed, (boundary == "after").then_some(slot));
            }
            if replica == 1 && boundary.ends_with("inherited-apply") {
                let was_applied = boundary == "after-inherited-apply";
                assert_eq!(pin, !was_applied);
                assert_eq!(applied >= slot, was_applied);
                assert_eq!(outcome.is_some(), was_applied);
                assert!(committed > Some(slot));
            }
            db.close().await.unwrap();
        }
        assert!(
            durable_matches >= 2,
            "{boundary}: matching quorum must already be durable"
        );
        let mut group = Group::empty(301, 3, GateMode::Test, false, parent);
        let recovery_leader = usize::from(boundary.ends_with("inherited-apply"));
        let saved_frontier = boundary != "before";
        for replica in 0..3 {
            std::fs::rename(
                directory.join(replica.to_string()),
                group.directory.path().join(replica.to_string()),
            )
            .unwrap();
            *group.gates[replica].loss_subject.lock().unwrap() = Some(LossSubject {
                node_id: Uuid::from_u128(99_400),
                incarnation: 2,
            });
            group.gates[replica]
                .postpone_campaign
                .store(true, Ordering::Release);
        }
        // A saved frontier must drive apply on reopen without a new election.
        // In the before-commit case it is the next leader's current-term
        // entry that establishes the outcome of the retained slot.
        group.restart(recovery_leader).await;
        if saved_frontier {
            group.applied(recovery_leader, slot).await;
            assert_eq!(
                group
                    .node(recovery_leader)
                    .oldest_historical_loss_pin()
                    .await
                    .unwrap(),
                None
            );
        }
        for replica in 0..3 {
            if replica != recovery_leader {
                group.restart(replica).await;
            }
        }
        group.gates[recovery_leader]
            .postpone_campaign
            .store(false, Ordering::Release);
        assert_eq!(group.leader(usize::MAX).await, recovery_leader);
        for replica in 0..3 {
            group.applied(replica, slot).await;
            assert_eq!(
                group
                    .node(replica)
                    .oldest_historical_loss_pin()
                    .await
                    .unwrap(),
                None
            );
            assert!(matches!(
                group
                    .node(replica)
                    .lookup_loss_outcome(leader_test_command())
                    .await
                    .unwrap(),
                Some(Outcome::V1(canaveral_domain::Applied::Session(_)))
            ));
        }
        group.close().await;
    }
}

#[tokio::test(start_paused = true)]
async fn loss_apply_refuses_a_raft_member_and_resolves_its_slot() {
    use openraft::storage::{IOFlushed, RaftLogStorage, RaftStateMachine};
    let seed = review_seed(303);
    eprintln!("seed {seed}: target role changed before loss apply");
    let (group, authority) = make_loss_group(seed, tempfile::tempdir().unwrap()).await;
    let follower = group.node(1);
    let last = group.node(0).health().await.unwrap().last_applied.unwrap();
    group.applied(1, last).await;
    let mut backend = crate::raft::Backend(follower.database.clone());
    let prior = backend.try_get_log_entries(last..=last).await.unwrap()[0].log_id;
    let [intent, confirmation, _] = loss_fixture_entries(authority, prior);
    backend
        .append(vec![intent.clone()], IOFlushed::noop())
        .await
        .unwrap();
    backend
        .apply(futures_util::stream::iter([Ok((intent, None))]))
        .await
        .unwrap();
    backend
        .append(vec![confirmation.clone()], IOFlushed::noop())
        .await
        .unwrap();
    assert_eq!(
        follower.oldest_historical_loss_pin().await.unwrap(),
        Some(confirmation.log_id.index)
    );
    // Simulate a bad adapter reporting a different, voting subject at apply.
    *group.gates[1].loss_subject.lock().unwrap() = Some(LossSubject {
        node_id: group.id(0),
        incarnation: 1,
    });
    let index = confirmation.log_id.index;
    backend
        .apply(futures_util::stream::iter([Ok((confirmation, None))]))
        .await
        .unwrap();
    assert_eq!(follower.oldest_historical_loss_pin().await.unwrap(), None);
    assert_eq!(follower.health().await.unwrap().last_applied, Some(index));
    let outcome = follower
        .database
        .snapshot(|rows| TestGate::default().lookup_loss_outcome(&leader_test_command(), rows))
        .await
        .unwrap();
    assert_eq!(outcome, None);
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn loss_history_binds_both_assigned_phases_and_refuses_overwritten_evidence() {
    use openraft::storage::RaftLogStorage;
    let seed = review_seed(296);
    println!("seed {seed}: exact loss append evidence");
    let mut group = Group::start_group(seed, 2, GateMode::Test, true).await;
    let learner = group.stage_test_learner(0).await;
    let leader = group.node(0);
    let follower = group.node(1);
    let authority = leader.leader_command_authority().await.unwrap();
    let configuration = leader.view().await.unwrap().committed;
    assert!(configuration.learners.contains_key(&group.id(learner)));
    let through = leader.health().await.unwrap().last_applied.unwrap();
    group.applied(1, through).await;
    let subject = LossSubject {
        node_id: Uuid::from_u128(99_296),
        incarnation: 2,
    };
    for index in 0..2 {
        *group.gates[index].loss_subject.lock().unwrap() = Some(subject);
        group
            .node(index)
            .pin_renewal_roster(authority.membership)
            .await
            .unwrap();
    }

    let mut backend = crate::raft::Backend(follower.database.clone());
    let predecessor = backend
        .try_get_log_entries(through..=through)
        .await
        .unwrap()
        .pop()
        .unwrap();
    let vote = backend.read_vote().await.unwrap().unwrap();
    let [intent, confirmation, _] = loss_fixture_entries(authority, predecessor.log_id);
    loss_clock(&group.gates[0], 101, 10);
    leader
        .replication
        .as_ref()
        .unwrap()
        .prepare_loss(authority)
        .await
        .unwrap();
    assert_eq!(
        super::persistence::admit_local(
            &leader.database,
            group.identities[0],
            vote,
            vec![intent.payload.clone()],
        )
        .await
        .unwrap(),
        Some((predecessor.log_id, intent.log_id))
    );
    assert_eq!(
        leader
            .assigned_configuration(loss_entry_identity(&intent))
            .await
            .unwrap(),
        None
    );
    let lane = follower.replication.as_ref().unwrap();
    let request = |entries| {
        Request::Append(
            AppendEntriesRequest {
                vote,
                prev_log_id: Some(predecessor.log_id),
                entries,
                leader_commit: Some(predecessor.log_id),
            },
            false,
        )
    };
    *group.gates[1].loss_subject.lock().unwrap() = Some(LossSubject {
        node_id: group.id(learner),
        incarnation: 1,
    });
    assert!(matches!(
        lane.dispatch(
            group.identities[0],
            request(vec![intent.clone()]),
            &mut None
        )
        .await
        .unwrap(),
        Response::Deferred
    ));
    *group.gates[1].loss_subject.lock().unwrap() = Some(subject);

    *group.gates[1].loss_subject.lock().unwrap() = Some(LossSubject {
        node_id: group.id(0),
        incarnation: 1,
    });
    assert!(matches!(
        lane.dispatch(
            group.identities[0],
            request(vec![intent.clone()]),
            &mut None
        )
        .await
        .unwrap(),
        Response::Deferred
    ));
    *group.gates[1].loss_subject.lock().unwrap() = Some(subject);
    let mut stale = intent.clone();
    let crate::raft::Payload::Normal(Prepared::LeaderIntent(body)) = &mut stale.payload else {
        unreachable!();
    };
    body.authority.membership.index -= 1;
    assert!(matches!(
        lane.dispatch(group.identities[0], request(vec![stale]), &mut None)
            .await
            .unwrap(),
        Response::Deferred
    ));
    assert!(matches!(
        lane.dispatch(group.identities[0], request(vec![intent.clone(), confirmation.clone()]), &mut None).await.unwrap(),
        Response::Append(Ok(Some(id)), _) if id == intent.log_id
    ));
    for (entries, committed) in [
        (Vec::new(), intent.log_id),
        (vec![confirmation.clone()], intent.log_id),
    ] {
        let is_probe = entries.is_empty();
        assert!(matches!(
            lane.dispatch(
                group.identities[0],
                Request::Append(AppendEntriesRequest {
                    vote,
                    prev_log_id: Some(intent.log_id),
                    entries,
                    leader_commit: Some(committed),
                }, false),
                &mut None,
            ).await.unwrap(),
            Response::Append(Ok(Some(id)), _) if id == if is_probe { intent.log_id } else { confirmation.log_id }
        ));
        if is_probe {
            group.applied(1, intent.log_id.index).await;
        }
    }
    for (entry, prior, phase) in [
        (&intent, &predecessor, LeaderCommandPhase::Intent),
        (
            &confirmation,
            &intent,
            LeaderCommandPhase::Confirmation {
                intent: LogPosition::from_log_id(&intent.log_id),
            },
        ),
    ] {
        let id = loss_entry_identity(entry);
        let assigned = follower.assigned_configuration(id).await.unwrap().unwrap();
        assert_eq!(assigned.installation_id, authority.leader.installation_id);
        assert_eq!(assigned.epoch, authority.leader.epoch);
        assert_eq!(assigned.entry, id);
        assert_eq!(assigned.predecessor, loss_entry_identity(prior));
        assert_eq!(assigned.configuration, configuration);
        assert_eq!(
            group.gates[1]
                .loss_admission
                .lock()
                .unwrap()
                .iter()
                .filter(|(e, p)| e == &assigned && p == &phase)
                .count(),
            2
        );
    }
    let id = loss_entry_identity(&confirmation);
    let mut stale_id = id;
    stale_id.digest = canaveral_domain::Fingerprint::of(b"different entry");
    assert_eq!(
        follower.assigned_configuration(stale_id).await.unwrap(),
        None
    );
    assert_eq!(
        follower
            .historical_loss_pins(id.position.index)
            .await
            .unwrap()[0]
            .subject,
        subject
    );
    backend.truncate_after(Some(intent.log_id)).await.unwrap();
    assert_eq!(follower.assigned_configuration(id).await.unwrap(), None);
    assert_eq!(
        follower
            .historical_loss_pins(id.position.index)
            .await
            .unwrap()[0]
            .assigned
            .entry,
        id
    );
    let result = snapshot::build(&follower.database).await;
    assert!(matches!(result, Err(error) if error.kind() == io::ErrorKind::WouldBlock));
    assert!(backend.purge(intent.log_id).await.is_err());
    assert!(follower
        .assigned_configuration(loss_entry_identity(&intent))
        .await
        .unwrap()
        .is_some());
    assert_eq!(
        follower
            .historical_loss_pins(id.position.index)
            .await
            .unwrap()[0]
            .assigned
            .entry,
        id
    );
    group.close().await;
}

#[tokio::test(start_paused = true)]
async fn loss_history_retires_only_committed_slot_and_rolls_back_on_apply_error() {
    use openraft::storage::{IOFlushed, RaftLogStorage, RaftStateMachine};
    let seed = review_seed(297);
    println!("seed {seed}: overwrite and resolve historical loss pins");
    let mut group = Group::start_group(seed, 2, GateMode::Test, false).await;
    let authority = group.node(0).leader_command_authority().await.unwrap();
    let subject = LossSubject {
        node_id: Uuid::from_u128(99_297),
        incarnation: 4,
    };
    for index in 0..2 {
        *group.gates[index].loss_subject.lock().unwrap() = Some(subject);
        group
            .node(index)
            .pin_renewal_roster(authority.membership)
            .await
            .unwrap();
        group.gates[index]
            .postpone_campaign
            .store(true, Ordering::Release);
    }
    let follower = group.node(1);
    let applied = group.node(0).health().await.unwrap().last_applied.unwrap();
    group.applied(1, applied).await;
    let mut backend = crate::raft::Backend(follower.database.clone());
    let base = backend
        .try_get_log_entries(applied..=applied)
        .await
        .unwrap()
        .pop()
        .unwrap()
        .log_id;
    let staged = loss_fixture_entries(authority, base);
    let [intent, first, neighbor] = staged.each_ref().map(|entry| entry.log_id);
    backend
        .append(vec![staged[0].clone()], IOFlushed::noop())
        .await
        .unwrap();
    backend
        .apply(futures_util::stream::iter([Ok((staged[0].clone(), None))]))
        .await
        .unwrap();
    use openraft::type_config::TypeConfigExt;
    let (signal, flushed) = crate::raft::Types::oneshot();
    backend
        .append(vec![staged[1].clone()], IOFlushed::signal(signal))
        .await
        .unwrap();
    flushed.await.unwrap().unwrap();
    assert_eq!(
        follower
            .historical_loss_pins(first.index)
            .await
            .unwrap()
            .len(),
        1
    );
    // Consecutive unresolved slots cannot arise with the applied-predecessor
    // restriction. Inject a neighboring pin to exercise exact retirement.
    let mut additional = follower
        .historical_loss_pins(first.index)
        .await
        .unwrap()
        .pop()
        .unwrap();
    additional.assigned.entry = loss_entry_identity(&staged[2]);
    additional.assigned.predecessor = loss_entry_identity(&staged[1]);
    follower
        .database
        .run(move |handle| {
            let digest = additional.assigned.entry.digest.bytes();
            handle
                .connection
                .execute(
                    "INSERT INTO loss_pins VALUES (?1, ?2, ?3)",
                    rusqlite::params![
                        crate::database::sql_index(neighbor.index)?,
                        digest.as_slice(),
                        crate::database::encode(&additional)?
                    ],
                )
                .map_err(crate::database::sql_error)?;
            Ok(())
        })
        .await
        .unwrap();
    assert_eq!(
        follower
            .historical_loss_pins(neighbor.index)
            .await
            .unwrap()
            .len(),
        1
    );
    let before = snapshot::build(&follower.database).await;
    assert!(matches!(before, Err(error) if error.kind() == io::ErrorKind::WouldBlock));
    backend.truncate_after(Some(intent)).await.unwrap();
    drop(backend);
    group.stop(1).await;
    group.restart(1).await;
    let follower = group.node(1);
    assert_eq!(
        follower
            .historical_loss_pins(first.index)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        follower
            .historical_loss_pins(neighbor.index)
            .await
            .unwrap()
            .len(),
        1
    );

    let vote = Vote::new_committed(authority.term + 1, group.id(0));
    let conflicts = staged.each_ref().map(|original| crate::raft::Entry {
        log_id: crate::raft::LogId::new(vote.leader_id().to_committed(), original.log_id.index),
        payload: crate::raft::Payload::Blank,
    });
    let mut backend = crate::raft::Backend(follower.database.clone());
    backend
        .append(conflicts[1..].to_vec(), IOFlushed::noop())
        .await
        .unwrap();
    let mut leader_backend = crate::raft::Backend(group.node(0).database.clone());
    leader_backend
        .append(conflicts.to_vec(), IOFlushed::noop())
        .await
        .unwrap();
    leader_backend
        .apply(futures_util::stream::iter(
            conflicts.clone().into_iter().map(|entry| Ok((entry, None))),
        ))
        .await
        .unwrap();
    let crossed = snapshot::build(&group.node(0).database).await.unwrap();
    assert!(
        snapshot::install(&follower.database, crossed.meta, crossed.snapshot)
            .await
            .is_err()
    );
    assert_eq!(
        follower.health().await.unwrap().last_applied,
        Some(intent.index)
    );

    backend
        .apply(futures_util::stream::iter(
            conflicts[1..2]
                .iter()
                .cloned()
                .map(|entry| Ok((entry, None))),
        ))
        .await
        .unwrap();
    assert!(follower
        .historical_loss_pins(first.index)
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        follower
            .historical_loss_pins(neighbor.index)
            .await
            .unwrap()
            .len(),
        1
    );
    // Failing after resolving the neighbor's slot rolls back its retirement.
    let mut invalid = conflicts[2].clone();
    invalid.log_id.index += 2;
    assert!(backend
        .apply(futures_util::stream::iter([
            Ok((conflicts[2].clone(), None)),
            Ok((invalid, None))
        ]))
        .await
        .is_err());
    assert_eq!(
        follower
            .historical_loss_pins(neighbor.index)
            .await
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        follower.health().await.unwrap().last_applied,
        Some(first.index)
    );

    backend
        .apply(futures_util::stream::iter([Ok((
            conflicts[2].clone(),
            None,
        ))]))
        .await
        .unwrap();
    assert!(follower
        .historical_loss_pins(neighbor.index)
        .await
        .unwrap()
        .is_empty());
    let crossed = snapshot::build(&group.node(0).database).await.unwrap();
    snapshot::install(&follower.database, crossed.meta, crossed.snapshot)
        .await
        .unwrap();
    group.close().await;
}

#[cfg(unix)]
fn loss_crash_identity() -> PeerIdentity {
    PeerIdentity {
        installation_id: Uuid::from_u128(99_298),
        node_id: Uuid::from_u128(99_299),
        incarnation: 1,
        epoch: 1,
    }
}

#[cfg(unix)]
#[tokio::test]
async fn loss_history_crash_child() {
    use crate::tests::{Fault, Point};
    use openraft::storage::{IOFlushed, RaftLogStorage, RaftStateMachine};
    let Some(path) = std::env::var_os("CANAVERAL_LOSS_CRASH_PATH") else {
        return;
    };
    let trial = std::env::var("CANAVERAL_LOSS_CRASH_POINT").unwrap();
    let local = loss_crash_identity();
    let network = MemoryNetwork::new(298, Arc::new(TokioClock));
    let mut options = ReplicationOptions::new(network.attach(local).unwrap());
    let gate = Arc::new(TestGate::default());
    *gate.loss_subject.lock().unwrap() = Some(LossSubject {
        node_id: Uuid::from_u128(99_300),
        incarnation: 1,
    });
    options.gate = gate.clone();
    let store = SqliteStore::create_replicated(path, OpenOptions::default(), options)
        .await
        .unwrap();
    bootstrap(&store).await;
    let authority = store.leader_command_authority().await.unwrap();
    store
        .pin_renewal_roster(authority.membership)
        .await
        .unwrap();
    if trial.ends_with("-snapshot") {
        loss_clock(&gate, 101, 10);
        let receipt = store
            .propose_leader_command(authority, leader_test_command())
            .await
            .unwrap();
        println!("LOSS_SLOT {}", receipt.applied.index);
        tokio::time::timeout(TEST_TIMEOUT, async {
            while store.oldest_retained_loss_slot().await.unwrap().is_some() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
        let image = snapshot::build(&store.database).await.unwrap();
        let point = if trial == "before-snapshot" {
            Point::SnapshotPublish
        } else {
            Point::SnapshotInstalled
        };
        store
            .database
            .run(move |handle| {
                handle.fault = Some(Fault::Park(point));
                Ok(())
            })
            .await
            .unwrap();
        snapshot::install(&store.database, image.meta, image.snapshot)
            .await
            .unwrap();
        panic!("child passed its snapshot crash point");
    }
    let mut backend = crate::raft::Backend(store.database.clone());
    let base = backend
        .try_get_log_entries(..)
        .await
        .unwrap()
        .pop()
        .unwrap()
        .log_id;
    let staged = loss_fixture_entries(authority, base);
    loss_clock(&gate, 101, 10);
    store
        .replication
        .as_ref()
        .unwrap()
        .prepare_loss(authority)
        .await
        .unwrap();
    let vote = backend.read_vote().await.unwrap().unwrap();
    assert!(super::persistence::admit_local(
        &store.database,
        local,
        vote,
        vec![staged[0].payload.clone()]
    )
    .await
    .unwrap()
    .is_some());
    backend
        .append(vec![staged[0].clone()], IOFlushed::noop())
        .await
        .unwrap();
    backend
        .apply(futures_util::stream::iter([Ok((staged[0].clone(), None))]))
        .await
        .unwrap();
    let slot = staged[1].log_id.index;
    println!("LOSS_SLOT {slot}");
    let point = match trial.as_str() {
        "before-append" => Point::BeforeAppend,
        "after-append" => Point::AfterAppend,
        "before-apply" => Point::BeforeLossResolutionCommit,
        "after-apply" => Point::AfterLossResolutionCommit,
        _ => unreachable!(),
    };
    if matches!(point, Point::BeforeAppend | Point::AfterAppend) {
        store
            .database
            .run(move |handle| {
                handle.fault = Some(Fault::Park(point));
                Ok(())
            })
            .await
            .unwrap();
    }
    assert!(super::persistence::admit_local(
        &store.database,
        local,
        vote,
        vec![staged[1].payload.clone()]
    )
    .await
    .unwrap()
    .is_some());
    backend
        .append(vec![staged[1].clone()], IOFlushed::noop())
        .await
        .unwrap();
    backend
        .truncate_after(Some(staged[0].log_id))
        .await
        .unwrap();
    let vote = Vote::new_committed(authority.term + 1, local.node_id);
    let conflicts = staged[1..2]
        .iter()
        .map(|old| crate::raft::Entry {
            log_id: crate::raft::LogId::new(vote.leader_id().to_committed(), old.log_id.index),
            payload: crate::raft::Payload::Blank,
        })
        .collect::<Vec<_>>();
    backend
        .append(conflicts.clone(), IOFlushed::noop())
        .await
        .unwrap();
    store
        .database
        .run(move |handle| {
            handle.fault = Some(Fault::Park(point));
            Ok(())
        })
        .await
        .unwrap();
    backend
        .apply(futures_util::stream::iter(
            conflicts.into_iter().map(|entry| Ok((entry, None))),
        ))
        .await
        .unwrap();
    panic!("child passed its crash point");
}

#[cfg(unix)]
#[tokio::test]
async fn loss_history_survives_sigkill_on_either_side_of_durable_boundaries() {
    use std::os::unix::process::ExitStatusExt;
    use tokio::io::AsyncBufReadExt;
    let local = loss_crash_identity();
    let marker = StoreMarker {
        installation_id: local.installation_id,
        node_id: local.node_id,
        epoch: local.epoch,
    };
    for trial in [
        "before-append",
        "after-append",
        "before-apply",
        "after-apply",
        "before-snapshot",
        "after-snapshot",
    ] {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("state.db");
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "replication::tests::loss_history_crash_child",
                "--nocapture",
            ])
            .env("CANAVERAL_LOSS_CRASH_PATH", &path)
            .env("CANAVERAL_LOSS_CRASH_POINT", trial)
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true);
        let mut child = child.spawn().unwrap();
        let mut output = tokio::io::BufReader::new(child.stdout.take().unwrap()).lines();
        let slot: u64 = tokio::time::timeout(TEST_TIMEOUT, async {
            let mut slot = None;
            while let Some(line) = output.next_line().await.unwrap() {
                if let Some(value) = line.strip_prefix("LOSS_SLOT ") {
                    slot = Some(value.parse().unwrap());
                }
                if line == "STORE_CHILD PARKED" {
                    return slot.unwrap();
                }
            }
            panic!("child exited before {trial}");
        })
        .await
        .unwrap();
        child.start_kill().unwrap();
        assert_eq!(child.wait().await.unwrap().signal(), Some(9));
        let db = Database::open(
            path,
            crate::database::OpenMode::Existing(marker.into()),
            true,
        )
        .unwrap();
        let (pinned, neighbor, applied, tail) = db
            .run(move |handle| {
                let tx = &handle.connection;
                Ok((
                    super::loss_history::pins_in(tx, slot, slot)?,
                    super::loss_history::pins_in(tx, slot + 1, slot + 1)?,
                    crate::raft::last_applied(tx)?.unwrap().index,
                    crate::raft::durable_tail(tx)?.unwrap().index,
                ))
            })
            .await
            .unwrap();
        if trial.ends_with("-snapshot") {
            assert!(!pinned && !neighbor);
            assert!(
                applied > slot,
                "release must be durable before snapshot install"
            );
            assert_eq!(tail, applied);
            db.close().await.unwrap();
            continue;
        }
        assert_eq!(
            pinned,
            !matches!(trial, "before-append" | "after-apply"),
            "{trial}"
        );
        assert!(!neighbor, "{trial}");
        assert_eq!(
            applied,
            if trial == "after-apply" {
                slot
            } else {
                slot - 1
            },
            "{trial}"
        );
        assert_eq!(
            tail,
            match trial {
                "before-append" => slot - 1,
                _ => slot,
            },
            "{trial}"
        );
        db.close().await.unwrap();
    }
}

#[test]
fn a_startup_timeout_is_named_apart_from_a_refusal() {
    use crate::{Startup, STARTUP_REFUSED, STARTUP_TIMED_OUT, TASK_OUTLIVED_SHUTDOWN};
    assert_eq!(super::startup_outcome(Ok(())), Startup::Ready);
    assert_eq!(
        super::startup_outcome(Err(std::io::ErrorKind::TimedOut.into())),
        Startup::TimedOut
    );
    // Every refusal reaches the deadline helper wrapped as `Other`.
    assert_eq!(
        super::startup_outcome(Err(std::io::Error::other(crate::OpenError::RaftStartup))),
        Startup::Refused
    );
    assert_eq!(STARTUP_TIMED_OUT, "raft_store_startup_timed_out");
    assert_eq!(STARTUP_REFUSED, "raft_store_startup_refused");
    assert_eq!(TASK_OUTLIVED_SHUTDOWN, "raft_store_task_outlived_shutdown");
}

#[tokio::test]
async fn unavailable_causes_are_named_and_shutdown_releases_its_own_lane_holds() {
    use crate::UnavailableCause;
    let clock = Arc::new(TokioClock);
    let network = MemoryNetwork::new(401, clock);
    let identity = PeerIdentity {
        installation_id: Uuid::from_u128(401),
        node_id: Uuid::from_u128(402),
        incarnation: 1,
        epoch: 1,
    };
    let dir = tempfile::tempdir().unwrap();
    let mut options = ReplicationOptions::new(network.attach(identity).unwrap());
    options.gate = Arc::new(TestGate::default());
    let store = SqliteStore::create_replicated(
        dir.path().join("store.db"),
        OpenOptions::default(),
        options,
    )
    .await
    .unwrap();
    assert_eq!(store.unavailable_cause(), UnavailableCause::Unclassified);

    // A write that holds the writer past a second names a busy writer, and
    // keeps naming it for a while after it ends.
    let (started_tx, started) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel::<()>();
    let database = store.database.clone();
    let held = tokio::spawn(async move {
        database
            .run(move |_| {
                let _ = started_tx.send(());
                let _ = wait.recv();
                Ok(())
            })
            .await
    });
    started.await.unwrap();
    tokio::time::sleep(crate::database::WRITER_BUSY + Duration::from_millis(50)).await;
    assert_eq!(store.unavailable_cause(), UnavailableCause::WriterBusy);
    release.send(()).unwrap();
    held.await.unwrap().unwrap();
    assert_eq!(store.unavailable_cause(), UnavailableCause::WriterBusy);

    store.database.mark_gate_fault();
    assert_eq!(store.unavailable_cause(), UnavailableCause::GateFault);

    // Shutdown lets go of every hold of its own, so only a task that kept
    // a clone is named.
    let lane = Arc::downgrade(store.replication.as_ref().unwrap());
    let holder = store.replication.clone();
    let _ = store.shutdown().await;
    assert_eq!(crate::lane_holders(Some(lane.clone())), Some(1));
    drop(holder);
    assert_eq!(crate::lane_holders(Some(lane)), None);

    let names: Vec<_> = [
        UnavailableCause::GateFault,
        UnavailableCause::RaftStopped,
        UnavailableCause::WriterBusy,
        UnavailableCause::NoLeader,
        UnavailableCause::Unclassified,
    ]
    .map(UnavailableCause::name)
    .into();
    assert_eq!(
        names,
        [
            "gate_fault",
            "raft_stopped",
            "writer_busy",
            "no_leader",
            "unclassified"
        ]
    );
}
