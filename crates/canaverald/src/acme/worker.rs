use super::*;
use crate::{
    api::hostname::{inspect_txt, HostnameTxtResolver, SystemResolver},
    control_features::require_ephemeral_clock,
};
use canaveral_domain::{
    Actor, Applied, Command, CommandV2, ErrorCode, HostnameClaim, HostnameOrder,
    HostnameOrderFailure as Failure, HostnameOrderState as State, HostnameOrderUpdate as Update,
    HostnameProofResult, HostnameQuery, HostnameState, HostnameVerification,
    HostnameWrappingKeyIssue, Mutation, NodeActor, Object, Outcome, Query, QueryKind, Store,
    Timestamp, View, HOSTNAME_PROOF_MAX_AGE,
};
use canaveral_store::{replication::LeaderCommandAuthority, SqliteStore};
use futures_util::{stream, StreamExt};
use std::collections::BTreeMap;
use uuid::Uuid;

const WORKERS: usize = 4;
const INTERVAL: Duration = Duration::from_secs(1);
const MIN_RETRY_SECONDS: u64 = 5;
const MAX_RETRY_SECONDS: u64 = 300;

#[derive(Default)]
struct RouteRetries(BTreeMap<Object, RouteRetry>);

struct RouteRetry {
    attempt: Uuid,
    delay: u64,
    until: Timestamp,
}

impl RouteRetries {
    fn ready(&self, route: Object, attempt: Uuid, at: Timestamp) -> bool {
        self.0
            .get(&route)
            .is_none_or(|retry| retry.attempt != attempt || at >= retry.until)
    }

    fn record(
        &mut self,
        route: Object,
        attempt: Uuid,
        at: Timestamp,
        result: Result<(), AuthorityError>,
    ) {
        match result {
            Err(AuthorityError::Unavailable | AuthorityError::Uncertain) => {
                let delay = self
                    .0
                    .get(&route)
                    .filter(|retry| retry.attempt == attempt)
                    .map_or(MIN_RETRY_SECONDS, |retry| {
                        (retry.delay * 2).min(MAX_RETRY_SECONDS)
                    });
                self.0.insert(
                    route,
                    RouteRetry {
                        attempt,
                        delay,
                        until: at.saturating_add(delay),
                    },
                );
            }
            Ok(()) => {
                self.0.remove(&route);
            }
            Err(_) => {}
        }
    }

    fn prune(&mut self, at: Timestamp) {
        // Keep the delay through the next eligible retry. Forget entries for
        // routes that have disappeared from the order work index.
        self.0
            .retain(|_, retry| at <= retry.until.saturating_add(MAX_RETRY_SECONDS));
    }
}

/// Run on an explicitly enabled control node. Followers and controls without
/// the committed ingress clock do not dispatch work.
pub async fn run_hostname_orders(
    store: &SqliteStore,
    directory: Directory,
    load_key: impl Fn() -> Result<WrappingKey, ErrorCode>,
) {
    let mut interval = tokio::time::interval(INTERVAL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut last_key_issue = None;
    let mut account = None;
    let mut retries = RouteRetries::default();
    loop {
        interval.tick().await;
        let Ok(permit) = require_ephemeral_clock(store).await else {
            continue;
        };
        let Ok(leader) = permit.authority(store).await else {
            continue;
        };
        let local_key = load_key();
        let checked = match &local_key {
            Ok(key) => key.check_or_register(store, leader).await,
            Err(_) => custody::report_missing_wrapping_key(store, leader)
                .await
                .and(Err(AuthorityError::WrappingKeyUnavailable(
                    HostnameWrappingKeyIssue::Missing,
                ))),
        };
        let wrapping = match checked {
            Ok(key) => {
                last_key_issue = None;
                Some(key)
            }
            Err(error) => {
                account = None;
                if let AuthorityError::WrappingKeyUnavailable(issue) = error {
                    if last_key_issue != Some(issue) {
                        tracing::warn!(
                            condition = "hostname_wrapping_key_unavailable",
                            ?issue,
                            "managed certificate orders paused"
                        );
                        last_key_issue = Some(issue);
                    }
                } else {
                    tracing::debug!(%error, "could not check the managed certificate wrapping key");
                }
                None
            }
        };
        let scheduler = Scheduler {
            store,
            directory,
            leader,
            dns: &SystemResolver,
            wrapping,
        };
        let mut after = None;
        let mut account_error = None;
        let Ok(at) = scheduler.clock().await else {
            continue;
        };
        retries.prune(at);
        while let Ok(View::HostnameOrderWork { routes, next_after }) = scheduler
            .read(QueryKind::Hostname(HostnameQuery::Work { after }))
            .await
        {
            let pending = stream::iter(routes)
                .map(|route| scheduler.prepare_due(route, &retries, at))
                .buffer_unordered(WORKERS)
                .filter_map(|result| async { result.ok().flatten() })
                .collect::<Vec<_>>()
                .await;
            if let Some(wrapping) = scheduler.wrapping.as_ref().filter(|_| !pending.is_empty()) {
                let authority = match (&account, account_error) {
                    (Some(authority), _) => Ok(authority),
                    (_, Some(error)) => Err(error),
                    _ => match wrapping.account(store, directory, true).await {
                        Ok(authority) => Ok(&*account.insert(authority)),
                        Err(error) => {
                            tracing::debug!(%error, "managed certificate account could not be opened");
                            account_error = Some(error);
                            Err(error)
                        }
                    },
                };
                let results = match authority {
                    Ok(authority) => {
                        stream::iter(pending)
                            .map(|(claim, order)| {
                                let scheduler = &scheduler;
                                async move {
                                    let result = scheduler.step(&claim, &order, authority).await;
                                    (claim.route, order.attempt_id, result)
                                }
                            })
                            .buffer_unordered(WORKERS)
                            .collect::<Vec<_>>()
                            .await
                    }
                    Err(error) => pending
                        .into_iter()
                        .map(|(claim, order)| (claim.route, order.attempt_id, Err(error)))
                        .collect(),
                };
                let completed_at = scheduler.clock().await.unwrap_or(at);
                for (route, attempt, result) in results {
                    retries.record(route, attempt, completed_at, result);
                }
            }
            if next_after.is_none() || scheduler.check_leader().await.is_err() {
                break;
            }
            after = next_after;
        }
    }
}

struct Scheduler<'a> {
    store: &'a SqliteStore,
    directory: Directory,
    leader: LeaderCommandAuthority,
    dns: &'a dyn HostnameTxtResolver,
    wrapping: Option<CheckedWrappingKey<'a>>,
}

impl Scheduler<'_> {
    async fn read(&self, kind: QueryKind) -> Result<View, AuthorityError> {
        self.store
            .read(Query {
                actor: Actor::Internal,
                at: 0,
                kind,
            })
            .await
            .map_err(|_| AuthorityError::Unavailable)?
            .map(|reply| reply.value)
            .map_err(|_| AuthorityError::Unavailable)
    }

    async fn clock(&self) -> Result<Timestamp, AuthorityError> {
        if let View::Clock(clock) = self.read(QueryKind::Clock).await? {
            Ok(clock)
        } else {
            Err(AuthorityError::Unavailable)
        }
    }

    async fn check_leader(&self) -> Result<(), AuthorityError> {
        if self.store.leader_command_authority().await.ok() == Some(self.leader)
            && self
                .store
                .ephemeral_clock_available()
                .await
                .unwrap_or(false)
        {
            Ok(())
        } else {
            Err(AuthorityError::Unavailable)
        }
    }

    async fn commit(&self, mutation: Mutation) -> Result<Applied, AuthorityError> {
        let Outcome::V1(outcome) = self
            .store
            .propose_leader_command(self.leader, command(mutation))
            .await
            .map_err(|_| AuthorityError::Unavailable)?
            .outcome;
        if let Applied::Rejected(_) = outcome {
            return Err(AuthorityError::Unavailable);
        }
        Ok(outcome)
    }

    async fn update(
        &self,
        claim: &HostnameClaim,
        order: &HostnameOrder,
        update: Update,
    ) -> Result<(), AuthorityError> {
        self.commit(Mutation::UpdateHostnameOrder {
            route: claim.route,
            generation: claim.generation,
            attempt_id: order.attempt_id,
            expected_revision: order.revision,
            update,
        })
        .await
        .map(drop)
    }

    async fn refresh_proof(&self, claim: &HostnameClaim) -> Result<bool, AuthorityError> {
        self.check_leader().await?;
        let view = self
            .read(QueryKind::Hostname(HostnameQuery::Verification {
                route: claim.route,
                operation_id: None,
            }))
            .await?;
        let View::HostnameChallenge {
            status,
            observed_at,
            ownership_epoch,
            cooling_down,
        } = view
        else {
            return Err(AuthorityError::Unavailable);
        };
        if status.generation != claim.generation
            || !matches!(
                status.state,
                HostnameState::Verified | HostnameState::Active
            )
        {
            return Err(AuthorityError::Unavailable);
        }
        if cooling_down {
            return Ok(false);
        }
        let result = inspect_txt(
            self.dns,
            &format!("{}.", status.txt_name),
            status.txt_value.as_bytes(),
        )
        .await;
        self.commit(Mutation::RefreshHostnameProof {
            route: claim.route,
            ownership_epoch,
            verification: HostnameVerification {
                generation: claim.generation,
                observed_at,
                result,
                verifier: NodeActor {
                    node_id: self.leader.leader.node_id,
                    incarnation: self.leader.leader.incarnation,
                },
            },
        })
        .await?;
        Ok(result == HostnameProofResult::Matched)
    }

    async fn proof_for(
        &self,
        claim: &HostnameClaim,
        order: &HostnameOrder,
    ) -> Result<bool, AuthorityError> {
        if self.refresh_proof(claim).await? {
            return Ok(true);
        }
        self.update(
            claim,
            order,
            Update::Fail {
                reason: Failure::ProofRecheckFailed,
            },
        )
        .await?;
        Ok(false)
    }

    async fn prepare_due(
        &self,
        route: Object,
        retries: &RouteRetries,
        at: Timestamp,
    ) -> Result<Option<(Box<HostnameClaim>, Box<HostnameOrder>)>, AuthorityError> {
        // Apply cancellation and deadline cleanup even while authority I/O is paused.
        Ok(self.prepare(route).await?.filter(|(_, order)| {
            self.wrapping.is_some() && retries.ready(route, order.attempt_id, at)
        }))
    }

    async fn prepare(
        &self,
        route: Object,
    ) -> Result<Option<(Box<HostnameClaim>, Box<HostnameOrder>)>, AuthorityError> {
        self.check_leader().await?;
        let View::HostnameOrder { claim, order, .. } = self
            .read(QueryKind::Hostname(HostnameQuery::Order { route }))
            .await?
        else {
            return Err(AuthorityError::Unavailable);
        };
        let Some(order) = order.filter(|order| Some(order.attempt_id) == claim.order_attempt)
        else {
            if self.wrapping.is_some()
                && matches!(claim.state, HostnameState::Verified | HostnameState::Active)
                && self.refresh_proof(&claim).await?
            {
                self.commit(Mutation::BeginHostnameOrder {
                    route,
                    generation: claim.generation,
                    attempt_id: Uuid::new_v4(),
                })
                .await?;
            }
            return Ok(None);
        };
        if claim.state == HostnameState::Withdrawing {
            self.update(
                &claim,
                &order,
                Update::Fail {
                    reason: Failure::Cancelled,
                },
            )
            .await?;
            return Ok(None);
        }
        let timed_out = if order.state == State::ChallengePublished {
            let clock = self.clock().await?;
            order
                .challenge_deadline
                .is_none_or(|deadline| deadline <= clock)
        } else {
            false
        };
        if timed_out {
            self.update(
                &claim,
                &order,
                Update::Fail {
                    reason: Failure::ChallengeTimedOut,
                },
            )
            .await?;
            return Ok(None);
        }
        Ok(Some((claim, order)))
    }

    async fn step(
        &self,
        claim: &HostnameClaim,
        order: &HostnameOrder,
        authority: &impl OrderAuthority,
    ) -> Result<(), AuthorityError> {
        let wrapping = self.wrapping.as_ref().ok_or(AuthorityError::Unavailable)?;
        self.check_leader().await?;
        if order.state == State::ProofFresh
            || (order.state == State::Creating && order.authority_order.is_none())
        {
            return self.create(claim, order, authority).await;
        }
        if order.state == State::ChallengePublished {
            return self.validate(claim.route, authority).await;
        }
        let locator = OrderLocator::from_stored(
            self.directory,
            order
                .authority_order
                .clone()
                .ok_or(AuthorityError::InvalidLocator)?,
        )?;
        if order.state == State::Finalised {
            return self
                .download(claim, order, &locator, authority, wrapping)
                .await;
        }

        // Reconcile the exact persisted URL before creating a CSR or deciding
        // whether any external request is needed, including after failover.
        let observation = match authority.inspect(&locator, &claim.hostname).await {
            Ok(observation) => observation,
            Err(error) if rejected(error) => Observation {
                phase: Phase::Invalid,
                challenge: None,
            },
            Err(error) => return Err(error),
        };
        match (order.state, observation.phase) {
            (State::Creating, Phase::Pending) => {
                let Some(response) = observation.challenge else {
                    return Ok(());
                };
                self.update(
                    claim,
                    order,
                    Update::PublishChallenge {
                        authority_order: locator.0,
                        response,
                    },
                )
                .await
            }
            (State::Creating, Phase::Ready) => {
                self.update(
                    claim,
                    order,
                    Update::RecordReadyOrder {
                        authority_order: locator.0,
                    },
                )
                .await
            }
            (State::Creating, Phase::Invalid | Phase::Valid | Phase::Processing) => {
                self.update(
                    claim,
                    order,
                    Update::Fail {
                        reason: Failure::OrderRejected,
                    },
                )
                .await
            }
            (State::ChallengeAnswered, Phase::Pending) if order.challenge.is_some() => {
                self.validate(claim.route, authority).await
            }
            (State::ChallengeAnswered, Phase::Ready) => {
                if !self.proof_for(claim, order).await? {
                    return Ok(());
                }
                let update = wrapping.prepare_finalise(claim, order.attempt_id)?;
                self.update(claim, order, update).await
            }
            (State::ChallengeAnswered, Phase::Invalid | Phase::Valid | Phase::Processing) => {
                self.update(
                    claim,
                    order,
                    Update::Fail {
                        reason: Failure::ValidationRejected,
                    },
                )
                .await
            }
            (State::Finalising, Phase::Ready) => {
                self.finalise(claim, order, &locator, authority, wrapping)
                    .await
            }
            (State::Finalising, Phase::Valid) => {
                self.update(claim, order, Update::ConfirmFinalised).await
            }
            (State::Finalising, Phase::Invalid) => {
                self.update(
                    claim,
                    order,
                    Update::Fail {
                        reason: Failure::FinalisationRejected,
                    },
                )
                .await
            }
            _ => Ok(()),
        }
    }

    async fn create(
        &self,
        claim: &HostnameClaim,
        order: &HostnameOrder,
        authority: &impl OrderAuthority,
    ) -> Result<(), AuthorityError> {
        let proof_matches = if order.state == State::Creating {
            // Keep the unresolved attempt if the fresh proof check fails.
            self.refresh_proof(claim).await?
        } else {
            self.proof_for(claim, order).await?
        };
        if !proof_matches {
            return Ok(());
        }
        self.update(claim, order, Update::DispatchCreate).await?;
        self.check_leader().await?;
        let expected_revision = order
            .revision
            .checked_add(1)
            .ok_or(AuthorityError::Unavailable)?;
        match authority.new_order(&claim.hostname).await {
            Ok(locator) => {
                self.record_locator(claim, order.attempt_id, expected_revision, locator)
                    .await
            }
            Err(AuthorityError::Rejected) => {
                let mut dispatched = order.clone();
                dispatched.revision = expected_revision;
                self.update(
                    claim,
                    &dispatched,
                    Update::Fail {
                        reason: Failure::OrderRejected,
                    },
                )
                .await
            }
            Err(error) => Err(error),
        }
    }

    async fn record_locator(
        &self,
        claim: &HostnameClaim,
        attempt_id: Uuid,
        expected_revision: u64,
        locator: OrderLocator,
    ) -> Result<(), AuthorityError> {
        let observation = command(Mutation::UpdateHostnameOrder {
            route: claim.route,
            generation: claim.generation,
            attempt_id,
            expected_revision,
            update: Update::RecordAuthorityOrder {
                authority_order: locator.0,
            },
        });
        // Keep a known response across temporary loss of quorum. A former
        // leader may forward this observation. Only its committed dispatch
        // could have sent the new-order request.
        loop {
            match self.store.propose(observation.clone()).await {
                Ok(Outcome::V1(
                    Applied::Empty
                    | Applied::Rejected(
                        ErrorCode::VersionConflict
                        | ErrorCode::IngressClaimStale
                        | ErrorCode::NotFound,
                    ),
                )) => return Ok(()),
                Err(canaveral_domain::StoreError::Unavailable) => {
                    tokio::time::sleep(INTERVAL).await
                }
                _ => return Err(AuthorityError::Unavailable),
            }
        }
    }

    async fn validate(
        &self,
        route: Object,
        authority: &impl OrderAuthority,
    ) -> Result<(), AuthorityError> {
        match validate_published_challenge(self.store, authority, self.directory, route).await {
            Err(AuthorityError::ChallengeNotAcknowledged | AuthorityError::ChallengeTimedOut) => {
                Ok(())
            }
            outcome => outcome,
        }
    }

    async fn finalise(
        &self,
        claim: &HostnameClaim,
        order: &HostnameOrder,
        locator: &OrderLocator,
        authority: &impl OrderAuthority,
        wrapping: &CheckedWrappingKey<'_>,
    ) -> Result<(), AuthorityError> {
        if !self.proof_for(claim, order).await? {
            return Ok(());
        }
        let request = wrapping.certificate_request(claim, order)?;
        let authorize = async {
            self.check_leader().await?;
            let at = self.clock().await?;
            let view = self
                .read(QueryKind::Hostname(HostnameQuery::Order {
                    route: claim.route,
                }))
                .await?;
            let View::HostnameOrder {
                claim: current,
                order: Some(active),
                ..
            } = view
            else {
                return Err(AuthorityError::Unavailable);
            };
            if current.generation != claim.generation
                || current.state == HostnameState::Withdrawing
                || active.attempt_id != order.attempt_id
                || active.revision != order.revision
                || !current.verification.is_some_and(|proof| {
                    proof.result == HostnameProofResult::Matched
                        && proof.observed_at <= at
                        && at - proof.observed_at <= HOSTNAME_PROOF_MAX_AGE
                })
            {
                return Err(AuthorityError::Unavailable);
            }
            self.check_leader().await
        };
        match authority.finalise(locator, &request, authorize).await {
            Ok(Phase::Valid) => self.update(claim, order, Update::ConfirmFinalised).await,
            Ok(Phase::Invalid) | Err(AuthorityError::Rejected) => {
                self.update(
                    claim,
                    order,
                    Update::Fail {
                        reason: Failure::FinalisationRejected,
                    },
                )
                .await
            }
            Ok(_) => Ok(()),
            Err(error) => Err(error),
        }
    }

    async fn download(
        &self,
        claim: &HostnameClaim,
        order: &HostnameOrder,
        locator: &OrderLocator,
        authority: &impl OrderAuthority,
        wrapping: &CheckedWrappingKey<'_>,
    ) -> Result<(), AuthorityError> {
        let update = match authority.download(locator, &claim.hostname).await {
            Ok(None) => return Ok(()),
            Ok(Some(chain)) => wrapping.store_certificate(claim, order, chain),
            Err(error) => Err(error),
        };
        let update = match update {
            Ok(Update::StoreCertificate { lifetime, .. })
                if lifetime.expires_at <= self.clock().await? =>
            {
                Update::Fail {
                    reason: Failure::CertificateRejected,
                }
            }
            Ok(update) => update,
            Err(error) if rejected(error) => Update::Fail {
                reason: Failure::CertificateRejected,
            },
            Err(error) => return Err(error),
        };
        self.update(claim, order, update).await
    }
}

fn command(mutation: Mutation) -> Command {
    Command::V2(CommandV2 {
        actor: Actor::Internal,
        at: 0,
        operation: None,
        if_match: None,
        mutation,
    })
}

#[cfg(test)]
mod tests;
