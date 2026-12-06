use canaveral_store::SqliteStore;
use std::collections::BTreeSet;
use uuid::Uuid;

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

/// Checks whether the daemon may activate the ephemeral queue. Its future
/// command submission must also fence the observed membership against an
/// intervening transition at the assigned index.
pub struct EphemeralClockPermit {
    revision: canaveral_store::replication::Revision,
}

impl EphemeralClockPermit {
    pub fn revision(&self) -> canaveral_store::replication::Revision {
        self.revision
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
