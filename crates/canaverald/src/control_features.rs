use canaveral_domain::Command;
use canaveral_store::{
    replication::{LeaderCommandAuthority, LeaderCommandReceipt},
    SqliteStore,
};
use std::collections::BTreeSet;
use uuid::Uuid;

/// A fixed roster must be agreed on all replicas before renewal is enabled.
/// Phase 1 has no production caller that can establish this permission yet.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum OrdinaryRenewal {
    #[default]
    Disabled,
    FixedEpoch,
}

impl OrdinaryRenewal {
    pub fn enabled(self) -> bool {
        self == Self::FixedEpoch
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControlFeatureRefusal {
    ControlStateUnavailable,
    EphemeralRequiresSingleVoter,
}

impl ControlFeatureRefusal {
    pub fn code(self) -> &'static str {
        match self {
            Self::ControlStateUnavailable => "control_state_unavailable",
            Self::EphemeralRequiresSingleVoter => "ephemeral_requires_single_voter",
        }
    }
}

/// Permits one submission in the observed stable, single-voter configuration.
pub struct EphemeralClockPermit {
    revision: canaveral_store::replication::Revision,
}

impl EphemeralClockPermit {
    pub fn revision(&self) -> canaveral_store::replication::Revision {
        self.revision
    }

    pub async fn authority(
        &self,
        store: &SqliteStore,
    ) -> Result<LeaderCommandAuthority, ControlFeatureRefusal> {
        let authority = store
            .leader_command_authority()
            .await
            .map_err(|_| ControlFeatureRefusal::ControlStateUnavailable)?;
        if authority.membership != self.revision {
            return Err(ControlFeatureRefusal::ControlStateUnavailable);
        }
        Ok(authority)
    }

    /// Submit a command registered by the store's single-voter classifier.
    /// The store revalidates the authority at the assigned log index.
    pub async fn propose(
        self,
        store: &SqliteStore,
        command: Command,
    ) -> Result<LeaderCommandReceipt, ControlFeatureRefusal> {
        let authority = self.authority(store).await?;
        store
            .propose_leader_command(authority, command)
            .await
            .map_err(|_| ControlFeatureRefusal::ControlStateUnavailable)
    }
}

pub async fn require_ephemeral_clock(
    store: &SqliteStore,
) -> Result<EphemeralClockPermit, ControlFeatureRefusal> {
    let snapshot = store
        .read_control_snapshot()
        .await
        .map_err(|_| ControlFeatureRefusal::ControlStateUnavailable)?
        .ok_or(ControlFeatureRefusal::ControlStateUnavailable)?;
    let view = store
        .view()
        .await
        .map_err(|_| ControlFeatureRefusal::ControlStateUnavailable)?;
    check(&view.effective.voter_sets)?;
    if view.effective.revision != Some(snapshot.membership)
        || view.committed.revision != view.effective.revision
    {
        return Err(ControlFeatureRefusal::ControlStateUnavailable);
    }
    Ok(EphemeralClockPermit {
        revision: snapshot.membership,
    })
}

fn check(voters: &[BTreeSet<Uuid>]) -> Result<(), ControlFeatureRefusal> {
    if matches!(voters, [sole] if sole.len() == 1) {
        Ok(())
    } else {
        Err(ControlFeatureRefusal::EphemeralRequiresSingleVoter)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ephemeral_clock_requires_a_stable_single_voter() {
        let sole = BTreeSet::from([Uuid::from_u128(1)]);
        let pair = BTreeSet::from([Uuid::from_u128(1), Uuid::from_u128(2)]);
        assert_eq!(check(std::slice::from_ref(&sole)), Ok(()));
        for voters in [vec![], vec![pair.clone()], vec![sole, pair]] {
            assert_eq!(
                check(&voters).unwrap_err().code(),
                "ephemeral_requires_single_voter"
            );
        }
    }
}
