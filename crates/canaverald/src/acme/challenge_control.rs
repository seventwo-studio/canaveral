use super::*;
use canaveral_domain::{
    Actor, Applied, Command, CommandV2, ErrorCode, HostnameOrderFailure, HostnameOrderState,
    HostnameOrderUpdate, HostnameQuery, Mutation, Object, Outcome, Query, QueryKind, Store, View,
};
use canaveral_store::SqliteStore;

/// Drive validation for the persisted order using the local control leader.
/// An order worker can call again after an uncertain result. Each call checks
/// fresh acknowledgements immediately before the authority would validate.
pub async fn validate_published_challenge(
    store: &SqliteStore,
    authority: &impl OrderAuthority,
    directory: Directory,
    route: Object,
) -> Result<(), AuthorityError> {
    let unavailable = AuthorityError::Unavailable;
    let permit = crate::control_features::require_ephemeral_clock(store)
        .await
        .map_err(|_| unavailable)?;
    let leader = permit.authority(store).await.map_err(|_| unavailable)?;
    let read = async |kind| {
        store
            .read(Query {
                actor: Actor::Internal,
                at: 0,
                kind,
            })
            .await
            .map_err(|_| unavailable)?
            .map(|reply| reply.value)
            .map_err(|_| unavailable)
    };
    let View::HostnameOrder {
        claim,
        order: Some(order),
        ..
    } = read(QueryKind::Hostname(HostnameQuery::Order { route })).await?
    else {
        return Err(AuthorityError::ChallengeNotAcknowledged);
    };
    let Some(challenge) = &order.challenge else {
        return Err(AuthorityError::ChallengeNotAcknowledged);
    };

    let commit = async |update| {
        let receipt = store
            .propose_leader_command(
                leader,
                Command::V2(CommandV2 {
                    actor: Actor::Internal,
                    at: 0,
                    operation: None,
                    if_match: None,
                    mutation: Mutation::UpdateHostnameOrder {
                        route,
                        generation: claim.generation,
                        attempt_id: order.attempt_id,
                        expected_revision: order.revision,
                        update,
                    },
                }),
            )
            .await
            .map_err(|_| unavailable)?;
        match receipt.outcome {
            Outcome::V1(Applied::Empty)
                if store.leader_command_authority().await.ok() == Some(leader)
                    && store.ephemeral_clock_available().await.unwrap_or(false) =>
            {
                Ok(())
            }
            Outcome::V1(Applied::Rejected(
                ErrorCode::HostnameOrderTransition
                | ErrorCode::VersionConflict
                | ErrorCode::IngressClaimStale,
            )) => Err(AuthorityError::ChallengeNotAcknowledged),
            _ => Err(unavailable),
        }
    };
    let View::Clock(clock) = read(QueryKind::Clock).await? else {
        return Err(unavailable);
    };
    if order.state == HostnameOrderState::ChallengePublished
        && order
            .challenge_deadline
            .is_none_or(|deadline| clock >= deadline)
    {
        commit(HostnameOrderUpdate::Fail {
            reason: HostnameOrderFailure::ChallengeTimedOut,
        })
        .await?;
        return Err(AuthorityError::ChallengeTimedOut);
    }

    let locator = OrderLocator::from_stored(
        directory,
        order
            .authority_order
            .clone()
            .ok_or(AuthorityError::InvalidLocator)?,
    )?;
    authority
        .validate(
            &locator,
            &claim.hostname,
            &challenge.response,
            commit(HostnameOrderUpdate::ConfirmChallenge),
        )
        .await
}
