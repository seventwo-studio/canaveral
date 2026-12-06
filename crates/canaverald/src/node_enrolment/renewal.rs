use super::*;
use canaveral_domain::{
    LeaseAdmission, LeasePosition, LeaseRenewal, ProtectedExecution, LEASE_DURATION_NS, LEASE_EPOCH,
};
use canaveral_store::{
    replication::{LeaderCommandAuthority, RenewalCommitEvidence, RenewalError, Revision},
    SqliteStore,
};
use canaveral_supervisor::{
    renewal::{
        Execution, Heartbeat, LeaseDuration, LogId, Message, RenewalGrant, RenewalPolicy, Roster,
    },
    ClockOrigin, Instant as LeaseInstant, Placement, Request as LeaseRequest,
    Target as LeaseTarget,
};
use canaverald::{
    control_features::OrdinaryRenewal, control_renewal::roster_from_verified_checkpoint,
};

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Refused {
    Disabled,
    InvalidRequest,
    WrongNode,
    UnsupportedEpoch,
    NotAdmitted,
    RequestConflict,
    AlreadyRecorded,
    RequestExpired,
    NotLeader,
    RenewalMembershipChanged,
    ClockUnavailable,
    Busy,
    Unavailable,
}

pub(super) struct Lane {
    capacity: tokio::sync::Semaphore,
    serial: tokio::sync::Mutex<Option<Revision>>,
    clock: Option<canaveral_supervisor::BootClock>,
    #[cfg(test)]
    pub(super) test_clock: Option<fn() -> (Uuid, LeaseInstant)>,
}

impl Lane {
    pub(super) fn new(feature: OrdinaryRenewal) -> Self {
        Self {
            capacity: tokio::sync::Semaphore::new(64),
            serial: tokio::sync::Mutex::new(None),
            clock: feature
                .enabled()
                .then(canaveral_supervisor::BootClock::open)
                .flatten(),
            #[cfg(test)]
            test_clock: None,
        }
    }

    fn sample(&self) -> Result<(Uuid, LeaseInstant), Refused> {
        #[cfg(test)]
        if let Some(sample) = self.test_clock {
            return Ok(sample());
        }
        self.clock
            .as_ref()
            .and_then(canaveral_supervisor::BootClock::sample_non_decreasing)
            .ok_or(Refused::ClockUnavailable)
    }
}

fn clock_advanced(
    before: (Uuid, LeaseInstant),
    after: (Uuid, LeaseInstant),
) -> Result<(), Refused> {
    if after.0 != before.0 || after.1 <= before.1 {
        return Err(Refused::ClockUnavailable);
    }
    Ok(())
}

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
pub(super) struct LeaderContact {
    pub id: Uuid,
    pub address: SocketAddr,
}

impl Refused {
    pub(super) fn reply(self) -> Reply {
        Reply::RenewalRefused {
            reason: self,
            leader: None,
        }
    }
}

/// The term was observed over authenticated TLS before submission.
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Attempt {
    pub term: u64,
    pub retry: bool,
}

fn position(id: LogId) -> LeasePosition {
    LeasePosition {
        term: id.term,
        index: id.index,
        leader: id.leader,
    }
}

fn log_id(id: LeasePosition) -> LogId {
    LogId {
        term: id.term,
        index: id.index,
        leader: id.leader,
    }
}

fn execution(heartbeat: Heartbeat) -> ProtectedExecution {
    let Execution {
        target,
        placement,
        generation,
    } = heartbeat.execution;
    ProtectedExecution {
        installation_id: target.installation,
        workload_id: target.workload,
        node: NodeActor {
            node_id: target.host,
            incarnation: placement.incarnation,
        },
        generation: placement.generation,
        execution_generation: generation,
        epoch: placement.epoch,
        boot_origin: heartbeat.request.origin.boot,
        supervisor_origin: heartbeat.request.origin.supervisor,
    }
}

fn heartbeat(renewal: &LeaseRenewal) -> Heartbeat {
    let execution = renewal.execution;
    Heartbeat {
        execution: Execution {
            target: LeaseTarget {
                installation: execution.installation_id,
                host: execution.node.node_id,
                workload: execution.workload_id,
            },
            placement: Placement {
                epoch: execution.epoch,
                incarnation: execution.node.incarnation,
                generation: execution.generation,
            },
            generation: execution.execution_generation,
        },
        request: LeaseRequest {
            origin: ClockOrigin {
                boot: execution.boot_origin,
                supervisor: execution.supervisor_origin,
            },
            challenge: renewal.challenge,
            sent: LeaseInstant(renewal.sent_nanos),
        },
        policy: RenewalPolicy {
            roster: log_id(renewal.roster),
            duration: LeaseDuration(renewal.duration_nanos),
            voter_keys_digest: renewal.voter_keys_digest,
        },
        term_floor: renewal.term_floor,
    }
}

fn decode(envelope: &str, subject: SubjectId) -> Result<Heartbeat, Refused> {
    if envelope.len() > 4096usize.div_ceil(3) * 4 {
        return Err(Refused::InvalidRequest);
    }
    let bytes = STANDARD
        .decode(envelope)
        .map_err(|_| Refused::InvalidRequest)?;
    let Message::Request(heartbeat) =
        Message::decode(&bytes).map_err(|_| Refused::InvalidRequest)?
    else {
        return Err(Refused::InvalidRequest);
    };
    let execution = execution(heartbeat);
    if subject.installation_id != execution.installation_id
        || subject.node_id != execution.node.node_id
        || subject.incarnation != execution.node.incarnation
    {
        return Err(Refused::WrongNode);
    }
    if execution.epoch != LEASE_EPOCH {
        return Err(Refused::UnsupportedEpoch);
    }
    if heartbeat.request.challenge == 0 || heartbeat.policy.duration.0 != LEASE_DURATION_NS {
        return Err(Refused::InvalidRequest);
    }
    Ok(heartbeat)
}

pub(super) fn prepare(
    request: Heartbeat,
    roster: &Roster,
    admission: LeaseAdmission,
    authority: LeaderCommandAuthority,
) -> Result<Command, Refused> {
    let execution = execution(request);
    let expected_policy = roster.policy(LeaseDuration(LEASE_DURATION_NS));
    if request.policy != expected_policy
        || authority.membership.index != roster.id.index
        || authority.membership.term != roster.id.term
        || authority.membership.leader != roster.id.leader
        || roster.installation != authority.leader.installation_id
        || roster.epoch != authority.leader.epoch
        || admission.roster != position(roster.id)
        || admission.voter_keys_digest != expected_policy.voter_keys_digest
    {
        return Err(Refused::RenewalMembershipChanged);
    }
    if request.term_floor > authority.term || admission.admission.term > authority.term {
        return Err(Refused::Unavailable);
    }
    if admission.execution != execution {
        return Err(Refused::NotAdmitted);
    }
    Ok(Command::V2(CommandV2 {
        actor: Actor::Internal,
        at: 0,
        operation: None,
        if_match: None,
        mutation: Mutation::RenewProtectedExecution {
            committing_term: authority.term,
            renewal: LeaseRenewal {
                execution,
                challenge: request.request.challenge,
                sent_nanos: request.request.sent.0,
                roster: position(request.policy.roster),
                duration_nanos: request.policy.duration.0,
                voter_keys_digest: request.policy.voter_keys_digest,
                term_floor: request.term_floor,
                permit_id: admission.permit_id,
                admission: admission.admission,
                required_revocation: admission.required_revocation,
            },
        },
    }))
}

pub(super) async fn answer(
    store: &SqliteStore,
    (feature, lane): (OrdinaryRenewal, &Arc<Lane>),
    checkpoint: Option<&Checkpoint>,
    subject: SubjectId,
    (ca, key): (&PublicControlCa, &str),
    envelope: &str,
    attempt: Option<Attempt>,
) -> Reply {
    if !feature.enabled() {
        return Refused::Disabled.reply();
    }
    let request = match decode(envelope, subject) {
        Ok(request) => request,
        Err(reason) => return reason.reply(),
    };
    let leader = match store.leader_barrier().await {
        Ok(leader) => leader.leader,
        Err(_) => return Refused::Unavailable.reply(),
    };
    let Some(checkpoint) = checkpoint else {
        return Refused::Unavailable.reply();
    };
    if leader.node_id != store.identity().node_id {
        // This is an unsigned hint on the authenticated channel. The member
        // resolves it against its already verified enrolment endpoints.
        let contact = checkpoint
            .endpoints
            .get(&leader.node_id)
            .and_then(|addresses| addresses.first())
            .map(|&address| LeaderContact {
                id: leader.node_id,
                address,
            });
        return Reply::RenewalRefused {
            reason: Refused::NotLeader,
            leader: contact,
        };
    }
    let result = match attempt {
        Some(attempt) => grant(store, checkpoint, request, (ca, key), attempt, lane).await,
        None => store
            .leader_command_authority()
            .await
            .map(|authority| Reply::RenewalReady {
                term: authority.term,
            })
            .map_err(|_| Refused::Unavailable),
    };
    result.unwrap_or_else(Refused::reply)
}

pub(super) async fn grant(
    store: &SqliteStore,
    checkpoint: &Checkpoint,
    request: Heartbeat,
    (ca, key): (&PublicControlCa, &str),
    attempt: Attempt,
    lane: &Arc<Lane>,
) -> Result<Reply, Refused> {
    let _slot = lane.capacity.try_acquire().map_err(|_| Refused::Busy)?;
    let mut pinned = lane.serial.lock().await;
    let roster =
        roster_from_verified_checkpoint(checkpoint).ok_or(Refused::RenewalMembershipChanged)?;
    let authority = store
        .leader_command_authority()
        .await
        .map_err(|_| Refused::Unavailable)?;
    if attempt.term != authority.term {
        return Err(Refused::Unavailable);
    }
    let stored = store
        .read(Query {
            actor: Actor::Internal,
            at: 0,
            kind: QueryKind::LeaseAdmission {
                execution_generation: request.execution.generation,
            },
        })
        .await
        .map_err(|_| Refused::Unavailable)?
        .map_err(|_| Refused::NotAdmitted)?;
    let View::LeaseAdmission(Some(admission)) = stored.value else {
        return Err(Refused::NotAdmitted);
    };
    let command = prepare(request, &roster, admission, authority)?;
    let issuer = authority.leader.node_id;
    let key = key_from_base64(key).map_err(|_| Refused::Unavailable)?;
    if checkpoint.authorities.get(&issuer) != Some(ca)
        || !roster
            .keys
            .get(&issuer)
            .is_some_and(|expected| key.public_key_raw() == expected)
    {
        return Err(Refused::Unavailable);
    }
    // Pinning is durable. Proposal and signing revalidate the pin against
    // live and applied membership, including any refusal since we pinned it.
    if *pinned != Some(authority.membership) {
        store
            .pin_renewal_roster(authority.membership)
            .await
            .map_err(signing_error)?;
        *pinned = Some(authority.membership);
    }
    let receipt = if attempt.retry {
        store
            .lookup_renewal_confirmation(attempt.term, &command)
            .await
            .map_err(|error| match error {
                RenewalError::ConfirmationUnavailable => Refused::RequestExpired,
                error => signing_error(error),
            })?
    } else {
        store
            .propose_leader_command(authority, command.clone())
            .await
            .map_err(|_| Refused::Unavailable)?
    };
    if let Outcome::V1(Applied::Rejected(code)) = receipt.outcome {
        return Err(match code {
            ErrorCode::OperationConflict => Refused::RequestConflict,
            ErrorCode::AlreadyExists => Refused::AlreadyRecorded,
            _ => Refused::NotAdmitted,
        });
    }
    if receipt.outcome != Outcome::V1(Applied::Empty) {
        return Err(Refused::Unavailable);
    }
    let before = lane.sample()?;
    // Sample across an interval larger than the native clock resolution.
    tokio::time::sleep(Duration::from_millis(1)).await;
    let lane = Arc::clone(lane);
    store
        .sign_renewal(&receipt, move |evidence, committed| {
            clock_advanced(before, lane.sample()?)?;
            if committed != &command {
                return Err(Refused::RequestConflict);
            }
            sign_grant(evidence, committed, &key)
        })
        .await
        .map_err(signing_error)?
}

fn signing_error(error: RenewalError) -> Refused {
    match error {
        RenewalError::RenewalMembershipChanged => Refused::RenewalMembershipChanged,
        RenewalError::ClockUnavailable => Refused::ClockUnavailable,
        _ => Refused::Unavailable,
    }
}

pub(super) fn sign_grant(
    evidence: RenewalCommitEvidence,
    Command::V2(command): &Command,
    key: &KeyPair,
) -> Result<Reply, Refused> {
    let Mutation::RenewProtectedExecution {
        renewal,
        committing_term,
    } = &command.mutation
    else {
        return Err(Refused::InvalidRequest);
    };
    let index = evidence.confirmation.index;
    let term = evidence.committing_term;
    let issuer = evidence.issuer.node_id;
    let result = log_id(LeasePosition {
        index,
        term,
        leader: issuer,
    });
    if term != *committing_term
        || evidence.confirmation.leader != issuer
        || evidence.confirmation.term != term
        || evidence.issuer.installation_id != renewal.execution.installation_id
        || evidence.issuer.epoch != renewal.execution.epoch
        || evidence.membership.index != renewal.roster.index
        || evidence.membership.term != renewal.roster.term
        || evidence.membership.leader != renewal.roster.leader
        || term < renewal.term_floor
        || term < renewal.admission.term
        || index <= renewal.admission.index
        || index <= renewal.roster.index
        || evidence.committed_through.index < index
    {
        return Err(Refused::Unavailable);
    }
    let grant = Message::Grant(RenewalGrant {
        heartbeat: heartbeat(renewal),
        issuer,
        renewal: result,
        required_revocation: renewal.required_revocation,
    });
    let envelope = grant.encode().map_err(|_| Refused::Unavailable)?;
    let signature = key
        .sign(&Message::signing_bytes(&envelope))
        .map_err(|_| Refused::Unavailable)?;
    Ok(Reply::Renewal {
        envelope: STANDARD.encode(envelope),
        signature: STANDARD.encode(signature),
    })
}
