use super::*;
use canaveral_store::{replication::LogPosition, SqliteStore};
use canaveral_supervisor::{
    renewal::{Heartbeat, LeaseDuration, Message, VerifiedEnvelope},
    Admission, AppliedPlacement, Grant as SupervisorGrant, PlacementAuthority,
};
use canaverald::control_renewal::roster_from_verified_checkpoint;

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Claim {
    pub nonce: Uuid,
    pub work: PermanentWork,
    /// `container_launch_digest` of the supervisor's own intent. Control
    /// admits it only if it matches the committed spec and image pins.
    pub launch: Fingerprint,
    pub heartbeat: Heartbeat,
    pub retry: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Grant {
    nonce: Uuid,
    recipient: SubjectId,
    admission: LeaseAdmission,
    envelope: String,
    signature: String,
}

impl Claim {
    fn validate(self, subject: SubjectId) -> Result<(), Failure> {
        let execution = renewal::execution(self.heartbeat);
        if self.nonce.is_nil()
            || self.work.node() != subject.actor()
            || execution.node != subject.actor()
            || execution.installation_id != subject.installation_id
            || execution.epoch != EPOCH
            || execution.workload_id != permanent_assignment(self.work.object, self.work.replica)
            || execution.generation != self.work.generation()
            || execution.execution_generation.is_nil()
            || self.heartbeat.request.challenge == 0
            || self.heartbeat.policy.duration != LeaseDuration(LEASE_DURATION_NS)
        {
            return Err(Failure::Api(ErrorCode::PermanentReportAuthority));
        }
        Ok(())
    }

    fn matches(self, admission: LeaseAdmission) -> bool {
        admission.execution == renewal::execution(self.heartbeat)
            && admission.binding
                == (LeaseBinding::Container {
                    work: self.work,
                    launch: self.launch,
                })
            && admission.permit_id == self.work.permit.id
            && admission.voter_keys_digest == self.heartbeat.policy.voter_keys_digest
            && admission.roster == position(self.heartbeat.policy.roster)
    }
}

fn position(id: canaveral_supervisor::renewal::LogId) -> LeasePosition {
    LeasePosition {
        term: id.term,
        index: id.index,
        leader: id.leader,
    }
}

fn applied(position: LogPosition) -> LeasePosition {
    LeasePosition {
        term: position.term,
        index: position.index,
        leader: position.leader,
    }
}

impl Grant {
    /// The caller obtained this complete reply from the pinned placement
    /// server. The horizon additionally needs a fresh signed store grant.
    pub(super) fn verify(
        &self,
        claim: Claim,
        subject: SubjectId,
        issuer: NodeActor,
        checkpoint: &Checkpoint,
    ) -> Result<PlacementAuthority, Failure> {
        claim.validate(subject)?;
        let roster = roster_from_verified_checkpoint(checkpoint).ok_or_else(crypto_error)?;
        let decode = |value: &str| STANDARD.decode(value).map_err(|_| crypto_error());
        let verified =
            VerifiedEnvelope::verify(&decode(&self.envelope)?, &decode(&self.signature)?, &roster)
                .map_err(|_| crypto_error())?;
        let Message::Grant(grant) = verified.message() else {
            return Err(crypto_error());
        };
        if self.nonce != claim.nonce
            || self.recipient != subject
            || !claim.matches(self.admission)
            || grant.heartbeat != claim.heartbeat
            || grant.issuer != issuer.node_id
            || grant.renewal.index <= self.admission.admission.index
            || grant.renewal.term < self.admission.admission.term
            || grant.required_revocation != self.admission.required_revocation
            || grant.required_revocation != 0
        {
            return Err(crypto_error());
        }
        let target = grant.heartbeat.execution.target;
        let placement = grant.heartbeat.execution.placement;
        Ok(PlacementAuthority::from_verified(
            SupervisorGrant {
                target,
                placement,
                request: grant.heartbeat.request,
                duration_ns: grant.heartbeat.policy.duration.0,
            },
            AppliedPlacement { target, placement },
            Admission {
                target,
                placement,
                admitted: true,
                required_revocation: 0,
                applied_revocation: 0,
            },
        ))
    }
}

fn store_unavailable(operation: &'static str, error: impl std::fmt::Debug) -> Failure {
    tracing::warn!(
        request = "authorize",
        path = "placement_v1/authorize",
        operation,
        ?error,
        "first-placement authority unavailable"
    );
    Failure::Api(ErrorCode::Unavailable)
}

pub(super) async fn issue(
    store: &Arc<SqliteStore>,
    checkpoint: &Checkpoint,
    subject: SubjectId,
    credentials: (&PublicControlCa, &str),
    lane: &Arc<renewal::Lane>,
    claim: Claim,
) -> Result<Grant, Failure> {
    claim.validate(subject)?;
    lane.check_membership(store)
        .await
        .map_err(|reason| store_unavailable("check_fixed_renewal_roster", reason))?;
    let roster = roster_from_verified_checkpoint(checkpoint).ok_or_else(crypto_error)?;
    let authority = store
        .leader_command_authority()
        .await
        .map_err(|error| store_unavailable("leader_command_authority", error))?;
    lane.check_position(authority.membership)
        .map_err(|reason| store_unavailable("check_fixed_renewal_roster", reason))?;
    if roster.keys.len() != 1
        || !roster.keys.contains_key(&authority.leader.node_id)
        || claim.heartbeat.policy != roster.policy(LeaseDuration(LEASE_DURATION_NS))
        || roster.id.index != authority.membership.index
        || roster.id.term != authority.membership.term
        || roster.id.leader != authority.membership.leader
    {
        return Err(Failure::Api(ErrorCode::Unavailable));
    }
    let response = store
        .read(Query {
            actor: Actor::Internal,
            at: 0,
            kind: QueryKind::LeaseAdmission {
                execution_generation: claim.heartbeat.execution.generation,
            },
        })
        .await
        .map_err(|error| store_unavailable("read_lease_admission", error))?
        .map_err(Failure::Api)?;
    let View::LeaseAdmission(existing) = response.value else {
        return Err(crypto_error());
    };
    let admission = if let Some(admission) = existing {
        if !claim.matches(admission) {
            return Err(Failure::Api(ErrorCode::PermanentReportAuthority));
        }
        admission
    } else {
        let barrier = store
            .leader_barrier()
            .await
            .map_err(|error| store_unavailable("leader_barrier", error))?;
        if barrier.leader != authority.leader || barrier.through.term != authority.term {
            return Err(Failure::Api(ErrorCode::Unavailable));
        }
        let admission = LeaseAdmission {
            execution: renewal::execution(claim.heartbeat),
            binding: LeaseBinding::Container {
                work: claim.work,
                launch: claim.launch,
            },
            permit_id: claim.work.permit.id,
            admission: applied(barrier.through),
            required_revocation: 0,
            roster: position(roster.id),
            voter_keys_digest: claim.heartbeat.policy.voter_keys_digest,
        };
        let (_, receipt) = store
            .propose_leader_command_with_guard(
                authority,
                Command::V2(CommandV2 {
                    actor: Actor::Internal,
                    at: 0,
                    operation: None,
                    if_match: None,
                    mutation: Mutation::AdmitProtectedExecution { admission },
                }),
                (),
            )
            .await
            .map_err(|error| store_unavailable("propose_lease_admission", error))?;
        match receipt.outcome {
            Outcome::V1(Applied::Empty) => admission,
            Outcome::V1(Applied::Rejected(ErrorCode::Unavailable)) => {
                return Err(store_unavailable(
                    "apply_lease_admission",
                    ErrorCode::Unavailable,
                ));
            }
            Outcome::V1(Applied::Rejected(code)) => return Err(Failure::Api(code)),
            _ => {
                return Err(store_unavailable(
                    "apply_lease_admission",
                    "unexpected outcome",
                ))
            }
        }
    };
    // Both initial and continuing horizons use the store's issuer obligation.
    // The host treats this result as first-placement authority only via this
    // authenticated route and its outstanding start request.
    let reply = renewal::grant(
        store,
        checkpoint,
        claim.heartbeat,
        credentials,
        renewal::Attempt::with_budget(authority.term, claim.retry, renewal::contact_budget()),
        lane,
    )
    .await
    .map_err(|error| store_unavailable("issue_initial_renewal", error))?;
    let (envelope, signature) = match reply {
        Reply::Renewal {
            envelope,
            signature,
        } => (envelope, signature),
        Reply::RenewalRefused {
            reason,
            not_submitted,
            ..
        } => {
            return Err(store_unavailable(
                "issue_initial_renewal",
                (reason, not_submitted),
            ));
        }
        _ => {
            return Err(store_unavailable(
                "issue_initial_renewal",
                "unexpected reply",
            ))
        }
    };
    Ok(Grant {
        nonce: claim.nonce,
        recipient: subject,
        admission,
        envelope,
        signature,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use canaveral_supervisor::{
        renewal::{Execution, LogId, RenewalGrant},
        ClockOrigin, Instant, Request,
    };
    use std::collections::{BTreeMap, BTreeSet};

    #[test]
    fn first_placement_checks_signed_horizon_and_full_committed_binding() {
        let (subject, dispatch) = super::super::executor::tests::fixture();
        let issuer = NodeActor {
            node_id: Uuid::from_u128(55),
            incarnation: 1,
        };
        let key = KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256).unwrap();
        let mut params = CertificateParams::default();
        params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Constrained(0));
        let ca = params.self_signed(&key).unwrap();
        let public = PublicControlCa::from_base64(&STANDARD.encode(ca.der())).unwrap();
        let checkpoint = Checkpoint {
            installation_id: subject.installation_id,
            epoch: EPOCH,
            position: Position {
                term: 1,
                index: 10,
                leader: issuer.node_id,
            },
            predecessor: None,
            voter_sets: vec![BTreeSet::from([issuer.node_id])],
            authorities: BTreeMap::from([(issuer.node_id, public)]),
            endpoints: Default::default(),
            api_endpoints: Default::default(),
            peers: Default::default(),
            leaf_pins: Default::default(),
            final_disposition: None,
            alternate_leaf_pins: Default::default(),
        };
        let roster = roster_from_verified_checkpoint(&checkpoint).unwrap();
        let work = dispatch.work;
        let heartbeat = Heartbeat {
            execution: Execution {
                target: canaveral_supervisor::Target {
                    installation: subject.installation_id,
                    host: subject.node_id,
                    workload: dispatch.assignment_id,
                },
                placement: canaveral_supervisor::Placement {
                    epoch: EPOCH,
                    incarnation: subject.incarnation,
                    generation: work.generation(),
                },
                generation: Uuid::from_u128(9),
            },
            request: Request {
                origin: ClockOrigin {
                    boot: Uuid::from_u128(19),
                    supervisor: 1,
                },
                challenge: 11,
                sent: Instant(500),
            },
            policy: roster.policy(LeaseDuration(LEASE_DURATION_NS)),
            term_floor: 1,
        };
        let claim = Claim {
            nonce: Uuid::from_u128(10),
            work,
            launch: container_launch_digest(&dispatch.spec, &dispatch.images),
            heartbeat,
            retry: false,
        };
        let signed = Message::Grant(RenewalGrant {
            heartbeat,
            issuer: issuer.node_id,
            renewal: LogId {
                term: 1,
                index: 15,
                leader: issuer.node_id,
            },
            required_revocation: 0,
        })
        .encode()
        .unwrap();
        let mut grant = Grant {
            nonce: claim.nonce,
            recipient: subject,
            admission: LeaseAdmission {
                execution: renewal::execution(heartbeat),
                binding: LeaseBinding::Container {
                    work,
                    launch: claim.launch,
                },
                permit_id: work.permit.id,
                admission: LeasePosition {
                    index: 11,
                    ..position(roster.id)
                },
                required_revocation: 0,
                roster: position(roster.id),
                voter_keys_digest: heartbeat.policy.voter_keys_digest,
            },
            envelope: STANDARD.encode(&signed),
            signature: STANDARD.encode(key.sign(&Message::signing_bytes(&signed)).unwrap()),
        };
        assert!(grant.verify(claim, subject, issuer, &checkpoint).is_ok());
        assert!(grant
            .verify(
                Claim {
                    nonce: Uuid::from_u128(23),
                    ..claim
                },
                subject,
                issuer,
                &checkpoint
            )
            .is_err());
        assert!(grant
            .verify(
                Claim {
                    heartbeat: Heartbeat {
                        request: Request {
                            challenge: 12,
                            ..heartbeat.request
                        },
                        ..heartbeat
                    },
                    ..claim
                },
                subject,
                issuer,
                &checkpoint
            )
            .is_err());
        grant.recipient.incarnation += 1;
        assert!(grant.verify(claim, subject, issuer, &checkpoint).is_err());
        grant.recipient = subject;
        grant.admission.admission.index = 15;
        assert!(grant.verify(claim, subject, issuer, &checkpoint).is_err());
        grant.admission.admission.index = 11;
        let exact = grant.admission.binding;
        grant.admission.binding = LeaseBinding::Vm;
        assert!(grant.verify(claim, subject, issuer, &checkpoint).is_err());
        let mut changed = work;
        changed.permit.reservation_revision = Some(19);
        grant.admission.binding = LeaseBinding::Container {
            work: changed,
            launch: claim.launch,
        };
        assert!(grant.verify(claim, subject, issuer, &checkpoint).is_err());
        // An admission for a different spec, such as another command, or pins.
        let mut substituted = dispatch.spec.clone();
        let PermanentConfig::Service(service) = &mut substituted.workload else {
            unreachable!()
        };
        service.containers.push(ServiceContainer {
            name: "client".into(),
            image: ImageRef {
                id: Uuid::from_u128(5),
            },
            resources: Resources::default(),
            ports: Vec::new(),
            health_check: None,
            restart_policy: RestartPolicy::Never,
            volumes: Vec::new(),
            secrets: Vec::new(),
            command: Some(vec!["/bin/sh".into()]),
            args: None,
        });
        grant.admission.binding = LeaseBinding::Container {
            work,
            launch: container_launch_digest(&substituted, &dispatch.images),
        };
        assert!(grant.verify(claim, subject, issuer, &checkpoint).is_err());
        grant.admission.binding = exact;
        grant.signature = STANDARD.encode([1; 64]);
        assert!(grant.verify(claim, subject, issuer, &checkpoint).is_err());
    }
}
