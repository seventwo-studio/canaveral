use super::*;

fn key(claim: &HostnameClaim) -> RecordKey {
    RecordKey::HostnameOrder(claim.route, claim.generation)
}

fn certificate_key(claim: &HostnameClaim) -> RecordKey {
    RecordKey::HostnameCertificate(claim.route, claim.generation)
}

pub(super) fn order(
    reader: &impl Reader,
    claim: &HostnameClaim,
) -> StorageResult<Option<HostnameOrder>> {
    match reader.get(&key(claim))? {
        None => Ok(None),
        Some(Record::HostnameOrder(order)) => Ok(Some(*order)),
        _ => Err(StoreError::Corrupt),
    }
}

pub(super) fn certificate(
    reader: &impl Reader,
    claim: &HostnameClaim,
) -> StorageResult<Option<HostnameCertificate>> {
    match reader.get(&certificate_key(claim))? {
        None => Ok(None),
        Some(Record::HostnameCertificate(certificate)) => Ok(Some(certificate)),
        _ => Err(StoreError::Corrupt),
    }
}

pub(super) fn view(reader: &impl Reader, claim: HostnameClaim) -> Decision<View> {
    Ok(View::HostnameOrder {
        order: order(reader, &claim)?.map(Box::new),
        certificate: certificate(reader, &claim)?,
        claim: Box::new(claim),
    })
}

pub(super) fn status(
    reader: &impl Reader,
    claim: &HostnameClaim,
    at: Timestamp,
) -> Decision<HostnameCertificateStatus> {
    use HostnameCertificateState::*;
    let order = order(reader, claim)?;
    let expires_at = certificate(reader, claim)?.map(|certificate| certificate.lifetime.expires_at);
    let valid = expires_at.is_some_and(|expiry| at < expiry);
    let mut failure_reason = order.as_ref().and_then(|order| order.failure);
    if order.as_ref().is_some_and(|order| {
        order.state == HostnameOrderState::Creating
            && order.authority_order.is_none()
            && at
                >= order
                    .started_at
                    .saturating_add(HOSTNAME_CHALLENGE_WAIT_SECONDS)
    }) {
        failure_reason = Some(HostnameOrderFailure::CreationUncertain);
    } else if claim
        .verification
        .is_some_and(|proof| proof.result != HostnameProofResult::Matched)
    {
        failure_reason = Some(HostnameOrderFailure::ProofRecheckFailed);
    }
    let wrapping_key_issue =
        if matches!(claim.state, HostnameState::Verified | HostnameState::Active) {
            keys::wrapping_key(reader)?.issue
        } else {
            None
        };
    if wrapping_key_issue.is_some() {
        failure_reason = Some(HostnameOrderFailure::HostnameWrappingKeyUnavailable);
    }
    let state = match (claim.state, expires_at, valid, claim.order_attempt) {
        (HostnameState::Withdrawing, _, _, _) => Withdrawing,
        (_, _, true, _) if wrapping_key_issue.is_some() => Ready,
        (_, _, true, Some(_)) => Renewing,
        (_, _, true, None) => Ready,
        (_, Some(_), false, _) => Expired,
        (_, None, false, _) if wrapping_key_issue.is_some() => Failed,
        (_, None, false, Some(_)) => Issuing,
        (_, None, false, None) if failure_reason.is_some() => Failed,
        _ => NotRequested,
    };
    Ok(HostnameCertificateStatus {
        state,
        expires_at,
        last_attempt_at: order.map(|order| order.started_at),
        failure_reason,
        wrapping_key_issue,
    })
}

pub(super) fn is_due(
    reader: &impl Reader,
    claim: &HostnameClaim,
    at: Timestamp,
) -> StorageResult<bool> {
    if order(reader, claim)?
        .and_then(|order| order.retry_at)
        .is_some_and(|retry| at < retry)
    {
        return Ok(false);
    }
    let Some(certificate) = certificate(reader, claim)? else {
        return Ok(true);
    };
    Ok(at >= certificate.lifetime.renew_at().ok_or(StoreError::Corrupt)?)
}

pub(super) fn creation_retry_due(order: &HostnameOrder, at: Timestamp) -> bool {
    // Older Creating records predate the dispatch deadline.
    let retry_at = order.retry_at.unwrap_or_else(|| {
        order
            .started_at
            .saturating_add(HOSTNAME_ORDER_RETRY_SECONDS)
    });
    order.state == HostnameOrderState::Creating && order.authority_order.is_none() && at >= retry_at
}

pub(super) fn require_due(
    reader: &impl Reader,
    claim: &HostnameClaim,
    at: Timestamp,
    id: Uuid,
) -> Decision<()> {
    if order(reader, claim)?.is_some_and(|order| order.attempt_id == id) {
        return Err(ErrorCode::HostnameOrderTransition.into());
    }
    if !is_due(reader, claim, at)? {
        return Err(ErrorCode::HostnameOrderNotDue.into());
    }
    Ok(())
}

pub(super) fn save(plan: &mut Plan, claim: &HostnameClaim, order: HostnameOrder) {
    plan.put(key(claim), Record::HostnameOrder(Box::new(order)));
}

pub(super) fn start(plan: &mut Plan, claim: &HostnameClaim, at: Timestamp, id: Uuid) {
    save(
        plan,
        claim,
        HostnameOrder {
            attempt_id: id,
            revision: 1,
            state: HostnameOrderState::ProofFresh,
            started_at: at,
            authority_order: None,
            challenge_deadline: None,
            challenge: None,
            pending_key: None,
            failure: None,
            retry_at: None,
        },
    );
}

pub(super) fn retire(plan: &mut Plan, claim: &HostnameClaim) {
    plan.put(key(claim), Record::Pruned);
    plan.put(certificate_key(claim), Record::Pruned);
    plan.put(keys::material_key(claim), Record::Pruned);
}

fn current(reader: &impl Reader, claim: &HostnameClaim, id: Uuid) -> Decision<HostnameOrder> {
    if claim.order_attempt != Some(id) {
        return Err(ErrorCode::IngressClaimStale.into());
    }
    let order = order(reader, claim)?.ok_or(StoreError::Corrupt)?;
    if order.attempt_id != id {
        return Err(StoreError::Corrupt.into());
    }
    Ok(order)
}

fn resolve_failure(
    claim: &mut HostnameClaim,
    order: &mut HostnameOrder,
    at: Timestamp,
    reason: HostnameOrderFailure,
) {
    order.state = HostnameOrderState::Failed;
    order.pending_key = None;
    order.failure = Some(reason);
    order.retry_at = Some(at.saturating_add(HOSTNAME_ORDER_RETRY_SECONDS));
    claim.order_attempt = None;
}

pub(super) fn cancel(
    reader: &impl Reader,
    plan: &mut Plan,
    claim: &mut HostnameClaim,
    at: Timestamp,
    id: Uuid,
) -> Decision<()> {
    let mut order = current(reader, claim, id)?;
    if order.state != HostnameOrderState::ProofFresh {
        return Err(ErrorCode::HostnameOrderTransition.into());
    }
    resolve_failure(claim, &mut order, at, HostnameOrderFailure::Cancelled);
    // No dispatch was authorized. The next fresh proof can start immediately.
    order.retry_at = Some(at);
    order.revision += 1;
    save(plan, claim, order);
    Ok(())
}

pub(super) fn update(
    reader: &impl Reader,
    plan: &mut Plan,
    claim: &mut HostnameClaim,
    at: Timestamp,
    id: Uuid,
    expected_revision: Version,
    update: &HostnameOrderUpdate,
) -> Decision<()> {
    use HostnameOrderState::*;
    use HostnameOrderUpdate::*;
    let mut order = current(reader, claim, id)?;
    mutation::expect_version(order.revision, Some(expected_revision))?;
    match (order.state, update) {
        (ProofFresh | Creating, DispatchCreate)
            if order.state == ProofFresh || creation_retry_due(&order, at) =>
        {
            fresh(claim, at)?;
            if order.state == Creating && claim.ordered_proof_revision >= claim.proof_revision {
                return Err(ErrorCode::HostnameProofStale.into());
            }
            claim.ordered_proof_revision = claim.proof_revision;
            order.state = Creating;
            order.retry_at = Some(at.saturating_add(HOSTNAME_ORDER_RETRY_SECONDS));
        }
        (Creating, RecordAuthorityOrder { authority_order }) => {
            if !valid_locator(authority_order) || order.authority_order.is_some() {
                return Err(ErrorCode::HostnameOrderTransition.into());
            }
            order.authority_order = Some(authority_order.clone());
            order.retry_at = None;
        }
        (
            Creating,
            PublishChallenge {
                authority_order,
                response,
            },
        ) => {
            if order.authority_order.as_deref() != Some(authority_order) || !response.is_valid() {
                return Err(ErrorCode::HostnameOrderTransition.into());
            }
            order.challenge_deadline = at.checked_add(HOSTNAME_CHALLENGE_WAIT_SECONDS);
            challenge::index(reader, plan, claim, true)?;
            order.challenge = Some(HostnameOrderChallenge {
                response: response.clone(),
                grants: Vec::new(),
            });
            order.state = ChallengePublished;
        }
        (Creating, RecordReadyOrder { authority_order }) => {
            if order.authority_order.as_deref() != Some(authority_order) {
                return Err(ErrorCode::HostnameOrderTransition.into());
            }
            order.state = ChallengeAnswered;
        }
        (ChallengePublished | ChallengeAnswered, ConfirmChallenge)
            if order.state == ChallengeAnswered || !challenge_expired(&order, at) =>
        {
            let challenge = order
                .challenge
                .as_ref()
                .ok_or(ErrorCode::HostnameOrderTransition)?;
            if !challenge::acknowledged(reader, claim, challenge, at)? {
                return Err(ErrorCode::HostnameOrderTransition.into());
            }
            order.state = ChallengeAnswered;
        }
        (ChallengeAnswered, DispatchFinalise { key }) if key.is_valid() => {
            order.pending_key = Some(key.clone());
            fresh(claim, at)?;
            claim.ordered_proof_revision = claim.proof_revision;
            order.state = Finalising;
        }
        (Finalising, ConfirmFinalised) => order.state = Finalised,
        (
            Finalised,
            StoreCertificate {
                lifetime,
                chain_pem,
            },
        ) if claim.state != HostnameState::Withdrawing => {
            if lifetime.renew_at().is_none()
                || lifetime.not_before > at
                || lifetime.expires_at <= at
                || chain_pem.is_empty()
                || chain_pem.len() > MAX_HOSTNAME_CHAIN_BYTES
            {
                return Err(ErrorCode::HostnameOrderTransition.into());
            }
            let key = order
                .pending_key
                .take()
                .ok_or(ErrorCode::HostnameOrderTransition)?;
            let certificate = HostnameCertificate {
                attempt_id: id,
                lifetime: *lifetime,
            };
            plan.put(
                certificate_key(claim),
                Record::HostnameCertificate(certificate),
            );
            plan.put(
                keys::material_key(claim),
                Record::HostnameCertificateMaterial(Box::new(HostnameCertificateMaterial {
                    certificate,
                    chain_pem: chain_pem.clone(),
                    key,
                })),
            );
            order.state = CertificateStored;
            claim.order_attempt = None;
        }
        (_, Fail { reason }) if can_fail(claim, &order, at, *reason) => {
            resolve_failure(claim, &mut order, at, *reason);
        }
        _ => return Err(ErrorCode::HostnameOrderTransition.into()),
    }
    if !matches!(order.state, ChallengePublished | ChallengeAnswered)
        && order.challenge.take().is_some()
    {
        challenge::index(reader, plan, claim, false)?;
    }
    order.revision = order.revision.checked_add(1).ok_or(StoreError::Corrupt)?;
    save(plan, claim, order);
    Ok(())
}

pub(super) fn challenge_expired(order: &HostnameOrder, at: Timestamp) -> bool {
    order
        .challenge_deadline
        .is_none_or(|deadline| at >= deadline)
}

fn can_fail(
    claim: &HostnameClaim,
    order: &HostnameOrder,
    at: Timestamp,
    reason: HostnameOrderFailure,
) -> bool {
    use HostnameOrderFailure::*;
    use HostnameOrderState::*;
    match (order.state, reason) {
        (Creating, OrderRejected)
        | (ChallengePublished | ChallengeAnswered, ValidationRejected)
        | (Finalising, FinalisationRejected)
        | (Finalised, CertificateRejected) => true,
        (ChallengePublished, ChallengeTimedOut) => challenge_expired(order, at),
        (ProofFresh | ChallengeAnswered | Finalising, ProofRecheckFailed) => claim
            .verification
            .is_some_and(|proof| proof.result != HostnameProofResult::Matched),
        (
            ProofFresh | Creating | ChallengePublished | ChallengeAnswered | Finalising | Finalised,
            Cancelled,
        ) => claim.state == HostnameState::Withdrawing,
        _ => false,
    }
}

pub(super) fn valid_locator(locator: &str) -> bool {
    locator.len() <= 2048
        && locator.strip_prefix("https://").is_some_and(|path| {
            path.split_once('/').is_some_and(|(host, path)| {
                !host.is_empty() && !host.contains('@') && !path.is_empty()
            })
        })
        && !locator
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemoryTransaction;

    fn wrapped_key() -> WrappedHostnameKey {
        WrappedHostnameKey {
            version: 1,
            nonce: [1; 12],
            ciphertext: vec![2; 48],
        }
    }

    fn fixture() -> (MemoryTransaction, HostnameClaim, Uuid) {
        let project = ProjectScope {
            organisation_id: Uuid::from_u128(1),
            project_id: Uuid::from_u128(2),
        };
        let node = NodeActor {
            node_id: Uuid::from_u128(3),
            incarnation: 1,
        };
        let attempt = Uuid::from_u128(4);
        let claim = HostnameClaim {
            route: obj(
                Collection::Permanent {
                    project,
                    resource_kind: PermanentKind::Route,
                },
                Uuid::from_u128(5),
            ),
            route_generation: 1,
            hostname: "app.example.com".into(),
            generation: 1,
            nodes: Vec::new(),
            state: HostnameState::Verified,
            verification: Some(HostnameVerification {
                generation: 1,
                observed_at: 10,
                verifier: node,
                result: HostnameProofResult::Matched,
            }),
            last_failed_proof_at: None,
            proof_revision: 1,
            ordered_proof_revision: 1,
            order_attempt: Some(attempt),
        };
        let mut plan = Plan::new(Applied::Empty);
        start(&mut plan, &claim, 10, attempt);
        let mut tx = MemoryTransaction::default();
        apply_plan(&mut tx, plan);
        (tx, claim, attempt)
    }

    fn apply_plan(tx: &mut MemoryTransaction, plan: Plan) {
        for (key, row) in plan.writes {
            tx.put(key, row).unwrap();
        }
    }

    fn step(
        tx: &mut MemoryTransaction,
        claim: &mut HostnameClaim,
        at: Timestamp,
        revision: Version,
        action: HostnameOrderUpdate,
    ) -> Result<(), ErrorCode> {
        let id = claim.order_attempt.unwrap();
        let mut plan = Plan::new(Applied::Empty);
        match update(tx, &mut plan, claim, at, id, revision, &action) {
            Ok(()) => {
                apply_plan(tx, plan);
                Ok(())
            }
            Err(Failure::Rejected(code)) => Err(code),
            Err(Failure::Store(error)) => panic!("unexpected store error: {error:?}"),
        }
    }

    #[test]
    fn order_preserves_dispatch_intent_and_certificate_across_renewal_failure() {
        use HostnameOrderUpdate::*;
        let (mut tx, mut claim, attempt) = fixture();
        assert_eq!(
            step(&mut tx, &mut claim, 41, 1, DispatchCreate),
            Err(ErrorCode::HostnameProofStale)
        );
        assert_eq!(step(&mut tx, &mut claim, 10, 1, DispatchCreate), Ok(()));
        assert_eq!(
            step(&mut tx, &mut claim, 10, 1, DispatchCreate),
            Err(ErrorCode::VersionConflict)
        );
        assert_eq!(
            order(&tx, &claim).unwrap().unwrap().state,
            HostnameOrderState::Creating
        );
        assert!(matches!(
            cancel(&tx, &mut Plan::new(Applied::Empty), &mut claim, 11, attempt),
            Err(Failure::Rejected(ErrorCode::HostnameOrderTransition))
        ));
        assert_eq!(
            step(
                &mut tx,
                &mut claim,
                11,
                2,
                RecordAuthorityOrder {
                    authority_order: "https://example.com/orders/1".into()
                }
            ),
            Ok(())
        );
        assert_eq!(
            step(
                &mut tx,
                &mut claim,
                11,
                3,
                RecordReadyOrder {
                    authority_order: "https://example.com/orders/1".into()
                }
            ),
            Ok(())
        );
        claim.verification.as_mut().unwrap().result = HostnameProofResult::TokenMissing;
        assert_eq!(
            step(
                &mut tx,
                &mut claim,
                13,
                4,
                DispatchFinalise { key: wrapped_key() }
            ),
            Err(ErrorCode::HostnameProofStale)
        );
        claim.verification.as_mut().unwrap().result = HostnameProofResult::Matched;
        assert_eq!(
            step(
                &mut tx,
                &mut claim,
                13,
                4,
                DispatchFinalise { key: wrapped_key() }
            ),
            Ok(())
        );
        assert_eq!(
            step(
                &mut tx,
                &mut claim,
                13,
                5,
                DispatchFinalise { key: wrapped_key() }
            ),
            Err(ErrorCode::HostnameOrderTransition)
        );
        let durable = order(&tx, &claim).unwrap().unwrap();
        assert_eq!(durable.state, HostnameOrderState::Finalising);
        assert_eq!(
            durable.authority_order.as_deref(),
            Some("https://example.com/orders/1")
        );
        assert_eq!(step(&mut tx, &mut claim, 14, 5, ConfirmFinalised), Ok(()));
        let lifetime = HostnameCertificateLifetime {
            not_before: 14,
            expires_at: 314,
        };
        assert_eq!(
            step(
                &mut tx,
                &mut claim,
                14,
                6,
                StoreCertificate {
                    lifetime,
                    chain_pem: "fixture chain".into()
                }
            ),
            Ok(())
        );
        assert!(claim.order_attempt.is_none());
        let next = Uuid::from_u128(6);
        assert!(matches!(
            require_due(&tx, &claim, 213, next),
            Err(Failure::Rejected(ErrorCode::HostnameOrderNotDue))
        ));
        assert!(require_due(&tx, &claim, 214, next).is_ok());

        let mut plan = Plan::new(Applied::Empty);
        start(&mut plan, &claim, 214, next);
        apply_plan(&mut tx, plan);
        claim.order_attempt = Some(next);
        claim.verification.as_mut().unwrap().observed_at = 214;
        assert_eq!(step(&mut tx, &mut claim, 214, 1, DispatchCreate), Ok(()));
        assert_eq!(
            step(
                &mut tx,
                &mut claim,
                214,
                2,
                Fail {
                    reason: HostnameOrderFailure::OrderRejected
                }
            ),
            Ok(())
        );
        assert_eq!(
            certificate(&tx, &claim).unwrap(),
            Some(HostnameCertificate {
                attempt_id: attempt,
                lifetime
            })
        );
        let failed = order(&tx, &claim).unwrap().unwrap();
        assert_eq!(failed.retry_at, Some(514));
        assert!(matches!(
            require_due(&tx, &claim, 513, Uuid::from_u128(7)),
            Err(Failure::Rejected(ErrorCode::HostnameOrderNotDue))
        ));
        assert!(require_due(&tx, &claim, 514, Uuid::from_u128(7)).is_ok());
    }

    // Use the leader's receipt-free command envelope and committed clock.
    fn challenge_command(
        tx: &mut MemoryTransaction,
        claim: &HostnameClaim,
        at: Timestamp,
        expected_revision: Version,
        update: HostnameOrderUpdate,
    ) -> Applied {
        maintenance::advance(tx, at).unwrap();
        let Outcome::V1(applied) = apply(
            tx,
            Command::V2(CommandV2 {
                actor: Actor::Internal,
                at: 0,
                operation: None,
                if_match: None,
                mutation: Mutation::UpdateHostnameOrder {
                    route: claim.route,
                    generation: claim.generation,
                    attempt_id: claim.order_attempt.unwrap(),
                    expected_revision,
                    update,
                },
            }),
        )
        .unwrap();
        applied
    }

    fn challenge_fixture() -> (
        MemoryTransaction,
        HostnameClaim,
        [Node; 3],
        HostnameChallengeResponse,
    ) {
        use HostnameOrderUpdate::*;
        let (mut tx, mut claim, _) = fixture();
        let project = claim.route.collection.project().unwrap();
        let organisation = Organisation {
            id: project.organisation_id,
            name: "Fixture organisation".into(),
            state: OrganisationState::Active,
            created_at: 10,
            version: 1,
            member_count: 1,
            project_count: 1,
            owner_setup: OwnerSetup::Complete,
        };
        tx.put(
            RecordKey::Subject(Subject::Object(obj(
                Collection::Organisations,
                organisation.id,
            ))),
            Record::Resource(Resource::Organisation(organisation)),
        )
        .unwrap();
        tx.put(
            RecordKey::HostnameOwner(claim.hostname.clone()),
            Record::PermanentObject(claim.route),
        )
        .unwrap();
        let [first, second, unrelated] = [20, 21, 22].map(|id| {
            let actor = NodeActor {
                node_id: Uuid::from_u128(id),
                incarnation: 1,
            };
            let mut host = crate::apply::cluster_tests::node(actor, false);
            host.inventory.platform = HostPlatform::Linux;
            host.cluster.roles.host.insert(HostRole::Ingress);
            host.cluster.state = NodeState::Active;
            let address = format!("192.0.2.{id}").parse().unwrap();
            for (key, row) in [
                (
                    RecordKey::Subject(Subject::Object(obj(Collection::Nodes, actor.node_id))),
                    Record::Resource(Resource::Node(host.clone())),
                ),
                (
                    RecordKey::SharedWebListeners(actor.node_id),
                    Record::SharedWebListeners(
                        actor,
                        SharedWebListeners {
                            addresses: vec![address],
                            ports: vec![80, 443],
                        },
                    ),
                ),
                (
                    RecordKey::IngressAddresses(actor),
                    Record::IngressAddresses(vec![address]),
                ),
            ] {
                tx.put(key, row).unwrap();
            }
            host
        });
        claim.nodes = [&first, &second]
            .map(|host| HostnameNode {
                node: ingress::actor(host),
                ready: false,
                withdrawn: false,
                grant_deadline: None,
            })
            .into();
        let locator = "https://example.com/orders/1".to_owned();
        let response = HostnameChallengeResponse::new(
            "A".repeat(22),
            format!("{}.{}", "A".repeat(22), "B".repeat(43)),
        )
        .unwrap();
        assert_eq!(step(&mut tx, &mut claim, 10, 1, DispatchCreate), Ok(()));
        assert_eq!(
            step(
                &mut tx,
                &mut claim,
                10,
                2,
                RecordAuthorityOrder {
                    authority_order: locator.clone()
                }
            ),
            Ok(())
        );
        assert_eq!(
            step(
                &mut tx,
                &mut claim,
                10,
                3,
                PublishChallenge {
                    authority_order: locator,
                    response: response.clone()
                }
            ),
            Ok(())
        );
        tx.put(
            RecordKey::HostnameClaim(claim.route),
            Record::HostnameClaim(Box::new(claim.clone())),
        )
        .unwrap();
        (tx, claim, [first, second, unrelated], response)
    }

    fn project_for(
        tx: &mut MemoryTransaction,
        node: &Node,
        clock: Timestamp,
        revision: Version,
        acknowledgement: Option<Version>,
    ) -> Vec<HostnameChallengeGrant> {
        let mut plan = Plan::new(Applied::Empty);
        let Ok(grants) = challenge::project(
            tx,
            &mut plan,
            node,
            clock,
            clock + 35,
            revision,
            acknowledgement,
        ) else {
            panic!("challenge projection failed")
        };
        apply_plan(tx, plan);
        grants
    }

    #[test]
    fn challenge_requires_current_acknowledgements_from_every_advertised_node() {
        use HostnameOrderUpdate::*;
        let (mut tx, mut claim, [first, second, unrelated], response) = challenge_fixture();
        assert!(project_for(&mut tx, &unrelated, 10, 1, None).is_empty());
        for host in [&first, &second] {
            let projected = project_for(&mut tx, host, 10, 1, None);
            assert_eq!(projected[0].response, response);
        }
        project_for(&mut tx, &first, 11, 2, Some(1));
        project_for(&mut tx, &second, 11, 2, Some(0));
        let confirm = |tx: &mut MemoryTransaction, at, revision| {
            challenge_command(tx, &claim, at, revision, ConfirmChallenge)
        };
        let waiting = Applied::Rejected(ErrorCode::HostnameOrderTransition);
        assert_eq!(confirm(&mut tx, 11, 4), waiting);
        project_for(&mut tx, &second, 12, 3, Some(2));
        assert_eq!(confirm(&mut tx, 13, 4), waiting);
        project_for(&mut tx, &first, 13, 3, Some(2));
        assert_eq!(confirm(&mut tx, 13, 4), Applied::Empty);
        tx.put(
            RecordKey::IngressFence(ingress::actor(&second)),
            Record::ExecutionRevision(claim.generation),
        )
        .unwrap();
        assert!(project_for(&mut tx, &second, 13, 4, Some(3)).is_empty());
        assert_eq!(confirm(&mut tx, 13, 5), waiting);
        // Finalisation removes the challenge on every node, including ones
        // that are still refreshing their projections.
        assert_eq!(
            step(
                &mut tx,
                &mut claim,
                13,
                5,
                DispatchFinalise { key: wrapped_key() }
            ),
            Ok(())
        );
        assert!(project_for(&mut tx, &first, 13, 4, Some(3)).is_empty());
        assert_eq!(step(&mut tx, &mut claim, 14, 6, ConfirmFinalised), Ok(()));
        assert_eq!(
            step(
                &mut tx,
                &mut claim,
                14,
                7,
                StoreCertificate {
                    lifetime: HostnameCertificateLifetime {
                        not_before: 14,
                        expires_at: 300
                    },
                    chain_pem: "fixture public chain".into(),
                }
            ),
            Ok(())
        );
        maintenance::advance(&mut tx, 14).unwrap();
        let deliver = |tx: &MemoryTransaction, host: &Node| {
            keys::ingress_certificate(
                tx,
                Identity::Node(ingress::actor(host)),
                claim.route,
                claim.generation,
                host.cluster.identity.revision,
            )
        };
        assert!(matches!(
            deliver(&tx, &first),
            Ok(View::HostnameIngressCertificate { .. })
        ));
        for host in [&second, &unrelated] {
            assert!(matches!(
                deliver(&tx, host),
                Err(Failure::Rejected(ErrorCode::NotFound))
            ));
        }
        let mut withdrawing = super::super::claim(&tx, claim.route).unwrap().unwrap();
        withdrawing.state = HostnameState::Withdrawing;
        tx.put(
            RecordKey::HostnameClaim(claim.route),
            Record::HostnameClaim(Box::new(withdrawing)),
        )
        .unwrap();
        assert!(matches!(
            deliver(&tx, &first),
            Err(Failure::Rejected(ErrorCode::NotFound))
        ));
    }

    #[test]
    fn https_projection_requires_current_certificate_and_splits_the_project_share() {
        let (mut tx, claim, [first, second, unrelated], _) = challenge_fixture();
        let project = claim.route.collection.project().unwrap();
        let now = 15;
        let certificate = HostnameCertificate {
            attempt_id: claim.order_attempt.unwrap(),
            lifetime: HostnameCertificateLifetime {
                not_before: now,
                expires_at: now + 60,
            },
        };
        let route = Record::IngressRoutes(vec![claim.route]);
        tx.put(RecordKey::ProjectHostnames(project), route.clone())
            .unwrap();
        for host in [&first, &second] {
            tx.put(
                RecordKey::NodeHostnameRoutes(ingress::actor(host)),
                route.clone(),
            )
            .unwrap();
        }
        let first_actor = ingress::actor(&first);
        tx.put(
            RecordKey::SharedWebListeners(first.id),
            Record::SharedWebListeners(
                first_actor,
                SharedWebListeners {
                    addresses: vec!["192.0.2.20".parse().unwrap()],
                    ports: vec![443],
                },
            ),
        )
        .unwrap();
        let issue = |tx: &mut MemoryTransaction, node: &Node, clock| {
            maintenance::advance(tx, clock).unwrap();
            let actor = ingress::actor(node);
            let Ok(plan) = ingress::prepare(
                tx,
                Identity::Node(actor),
                &CommandV2 {
                    actor: Actor::Internal,
                    at: 0,
                    operation: None,
                    if_match: None,
                    mutation: Mutation::IssueIngressProjection {
                        node: actor,
                        identity_revision: node.cluster.identity.revision,
                        observations: IngressObservations::Legacy(Vec::new()),
                        challenge_ack: None,
                    },
                },
            ) else {
                panic!("could not issue HTTPS projection");
            };
            let Applied::IngressProjection(projection) = &plan.outcome else {
                panic!("missing projection")
            };
            let projection = (**projection).clone();
            apply_plan(tx, plan);
            projection
        };
        assert!(issue(&mut tx, &first, now).hostname_https.is_empty());
        tx.put(
            certificate_key(&claim),
            Record::HostnameCertificate(certificate),
        )
        .unwrap();

        tx.put(
            keys::material_key(&claim),
            Record::HostnameCertificateMaterial(Box::new(HostnameCertificateMaterial {
                certificate,
                chain_pem: "fixture public chain".into(),
                key: wrapped_key(),
            })),
        )
        .unwrap();

        // Include a node that serves only TCP for this project. The HTTPS
        // projections must share the same installation-wide allocation.
        let tcp_route = Object {
            id: Uuid::from_u128(40),
            ..claim.route
        };
        tx.put(
            RecordKey::IngressProject(project),
            Record::IngressRoutes(vec![tcp_route]),
        )
        .unwrap();
        tx.put(
            RecordKey::IngressClaim(tcp_route),
            Record::IngressClaim(Box::new(IngressClaim {
                route: tcp_route,
                route_generation: 1,
                generation: 2,
                port: 9000,
                withdrawal_reason: None,
                attachments: vec![IngressAttachment {
                    node: ingress::actor(&unrelated),
                    addresses: vec!["192.0.2.22".parse().unwrap()],
                    assignment_id: Uuid::from_u128(41),
                    address: "10.0.0.2".parse().unwrap(),
                    slice_generation: 1,
                    grant_deadline: None,
                    withdrawal_requested: false,
                    withdrawn: false,
                }],
            })),
        )
        .unwrap();

        let first_projection = issue(&mut tx, &first, now);
        let second_projection = issue(&mut tx, &second, now);
        assert!(first_projection.hostname_http.is_empty());
        assert!(matches!(
            keys::ingress_certificate(
                &tx,
                Identity::Node(first_actor),
                claim.route,
                claim.generation,
                first.cluster.identity.revision,
            ),
            Ok(View::HostnameIngressCertificate { .. })
        ));
        for (projection, share) in [(first_projection, 342), (second_projection, 341)] {
            let [grant] = projection.hostname_https.as_slice() else {
                panic!("expected one HTTPS grant")
            };
            assert_eq!(grant.listener.route, claim.route);
            assert_eq!(grant.certificate, certificate);
            assert_eq!(grant.hostname_connections, 256);
            assert_eq!(grant.project_connections, share);
        }
        assert!(issue(&mut tx, &unrelated, now).hostname_https.is_empty());
        tx.put(
            RecordKey::IngressFence(ingress::actor(&second)),
            Record::ExecutionRevision(claim.generation),
        )
        .unwrap();
        assert!(issue(&mut tx, &second, now).hostname_https.is_empty());
        assert_eq!(
            issue(&mut tx, &first, now).hostname_https[0].project_connections,
            342
        );
        assert!(issue(&mut tx, &first, certificate.lifetime.expires_at)
            .hostname_https
            .is_empty());
    }

    #[test]
    fn challenge_refuses_old_identity_and_expired_offer_acknowledgements() {
        let (mut tx, claim, [mut first, second, _], _) = challenge_fixture();
        for node in [&first, &second] {
            project_for(&mut tx, node, 10, 1, None);
            project_for(&mut tx, node, 11, 2, Some(1));
        }
        let challenge_for =
            |tx: &MemoryTransaction| order(tx, &claim).unwrap().unwrap().challenge.unwrap();
        let is_acknowledged = |tx: &MemoryTransaction, at| {
            challenge::acknowledged(tx, &claim, &challenge_for(tx), at).ok()
        };
        assert_eq!(is_acknowledged(&tx, 11), Some(true));

        first.cluster.identity.revision += 1;
        tx.put(
            RecordKey::Subject(Subject::Object(obj(Collection::Nodes, first.id))),
            Record::Resource(Resource::Node(first.clone())),
        )
        .unwrap();
        assert_eq!(is_acknowledged(&tx, 11), Some(false));
        project_for(&mut tx, &first, 11, 3, Some(2));
        let receipt = |tx: &MemoryTransaction| {
            challenge_for(tx)
                .grants
                .into_iter()
                .find(|receipt| receipt.node == ingress::actor(&first))
                .unwrap()
        };
        assert_eq!(receipt(&tx).acknowledged_until, 0);
        assert_eq!(is_acknowledged(&tx, 11), Some(false));

        let offered_until = receipt(&tx).offered_until;
        project_for(&mut tx, &first, offered_until, 4, Some(3));
        // An expired offer could only copy an already expired deadline.
        // Check the receipt as well as the validator's freshness decision.
        assert_eq!(receipt(&tx).acknowledged_until, 0);
        assert_eq!(is_acknowledged(&tx, offered_until), Some(false));
        for node in [&first, &second] {
            project_for(&mut tx, node, offered_until, 5, None);
            project_for(&mut tx, node, offered_until + 1, 6, Some(5));
        }
        assert_eq!(is_acknowledged(&tx, offered_until + 1), Some(true));
    }

    #[test]
    fn certificate_delivery_requires_current_identity_grant_and_certificate() {
        let (mut tx, mut claim, [first, ..], _) = challenge_fixture();
        let actor = ingress::actor(&first);
        let current_revision = first.cluster.identity.revision;
        let now = 15;
        maintenance::advance(&mut tx, now).unwrap();
        let deliver = |tx: &MemoryTransaction, revision| {
            keys::ingress_certificate(
                tx,
                Identity::Node(actor),
                claim.route,
                claim.generation,
                revision,
            )
        };
        let valid = HostnameCertificateLifetime {
            not_before: now,
            expires_at: now + 30,
        };
        for (case, revision, deadline, lifetime, fenced) in [
            ("current", current_revision, now + 1, valid, false),
            ("old identity", current_revision + 1, now + 1, valid, false),
            ("expired grant", current_revision, now, valid, false),
            (
                "future certificate",
                current_revision,
                now + 1,
                HostnameCertificateLifetime {
                    not_before: now + 1,
                    ..valid
                },
                false,
            ),
            (
                "expired certificate",
                current_revision,
                now + 1,
                HostnameCertificateLifetime {
                    not_before: now - 1,
                    expires_at: now,
                },
                false,
            ),
            ("fenced", current_revision, now + 1, valid, true),
        ] {
            claim.nodes[0].grant_deadline = Some(deadline);
            tx.put(
                RecordKey::HostnameClaim(claim.route),
                Record::HostnameClaim(Box::new(claim.clone())),
            )
            .unwrap();
            tx.put(
                keys::material_key(&claim),
                Record::HostnameCertificateMaterial(Box::new(HostnameCertificateMaterial {
                    certificate: HostnameCertificate {
                        attempt_id: claim.order_attempt.unwrap(),
                        lifetime,
                    },
                    chain_pem: "fixture public chain".into(),
                    key: wrapped_key(),
                })),
            )
            .unwrap();
            tx.put(
                RecordKey::IngressFence(actor),
                Record::ExecutionRevision(if fenced { claim.generation } else { 0 }),
            )
            .unwrap();
            let result = deliver(&tx, revision);
            if case == "current" {
                assert!(matches!(
                    result,
                    Ok(View::HostnameIngressCertificate { .. })
                ));
            } else {
                assert!(
                    matches!(result, Err(Failure::Rejected(ErrorCode::NotFound))),
                    "{case}"
                );
            }
        }
    }

    #[test]
    fn order_enforces_challenge_deadline_and_abandons_only_resolved_work() {
        use HostnameOrderUpdate::*;
        let (mut tx, mut claim, _) = fixture();
        assert_eq!(step(&mut tx, &mut claim, 10, 1, DispatchCreate), Ok(()));
        assert_eq!(
            step(
                &mut tx,
                &mut claim,
                10,
                2,
                RecordAuthorityOrder {
                    authority_order: "https://example.com/orders/1".into()
                }
            ),
            Ok(())
        );
        assert_eq!(
            step(
                &mut tx,
                &mut claim,
                10,
                3,
                PublishChallenge {
                    authority_order: "https://example.com/orders/1".into(),
                    response: HostnameChallengeResponse::new(
                        "A".repeat(22),
                        format!("{}.{}", "A".repeat(22), "B".repeat(43))
                    )
                    .unwrap(),
                }
            ),
            Ok(())
        );
        tx.put(
            RecordKey::HostnameClaim(claim.route),
            Record::HostnameClaim(Box::new(claim.clone())),
        )
        .unwrap();
        assert_eq!(
            challenge_command(
                &mut tx,
                &claim,
                69,
                4,
                Fail {
                    reason: HostnameOrderFailure::ChallengeTimedOut
                }
            ),
            Applied::Rejected(ErrorCode::HostnameOrderTransition)
        );
        assert_eq!(
            challenge_command(&mut tx, &claim, 70, 4, ConfirmChallenge),
            Applied::Rejected(ErrorCode::HostnameOrderTransition)
        );
        assert_eq!(
            challenge_command(
                &mut tx,
                &claim,
                70,
                4,
                Fail {
                    reason: HostnameOrderFailure::ChallengeTimedOut
                }
            ),
            Applied::Empty
        );
        assert_eq!(
            order(&tx, &claim).unwrap().unwrap().failure,
            Some(HostnameOrderFailure::ChallengeTimedOut)
        );
        assert!(super::super::claim(&tx, claim.route)
            .unwrap()
            .unwrap()
            .order_attempt
            .is_none());
    }
}
