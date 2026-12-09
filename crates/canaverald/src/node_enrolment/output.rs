use super::*;
use canaverald::container_output::{Relay, Slot, Tail, FRAME_BYTES};

pub(super) const RETAINED_SLOTS: usize = 32;
pub(super) const OFFER_BYTES: usize = 32 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Answer {
    pub(super) slot: Slot,
    pub(super) tail: Tail,
}

pub(super) async fn serve(
    stream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    store: &impl Store,
    relay: &Relay,
    controller: NodeActor,
    node: NodeActor,
    organisation_id: Uuid,
    retained: Vec<Slot>,
) -> Result<(), Failure> {
    let allowed = |slot: Slot| {
        slot.valid()
            && slot
                .object
                .collection
                .project()
                .is_some_and(|project| project.organisation_id == organisation_id)
    };
    if retained.len() > RETAINED_SLOTS || retained.iter().any(|slot| !allowed(*slot)) {
        return Err(crypto_error());
    }
    let expired = tokio::time::timeout(
        Duration::from_millis(500),
        expired(store, controller, node, retained),
    )
    .await
    .unwrap_or_default();
    let job = relay
        .take(node)
        .await
        .filter(|job| job.reads.iter().all(|read| allowed(read.slot)));
    let reads = job
        .as_ref()
        .map(|job| job.reads.clone())
        .unwrap_or_default();
    write_frame(
        stream,
        &Reply::OutputOfferV1 { reads, expired },
        OFFER_BYTES,
    )
    .await?;
    if let Some(mut job) = job {
        let mut tails = Vec::with_capacity(job.reads.len());
        for read in job.reads {
            let Answer { slot, tail } = tokio::select! {
                _ = job.answer.closed() => return Ok(()),
                answer = read_frame(stream, FRAME_BYTES) => answer?,
            };
            if slot != read.slot || !tail.valid_host_reply() {
                return Err(crypto_error());
            }
            tails.push(tail);
        }
        let _ = job.answer.send(tails);
    }
    Ok(())
}

async fn expired(
    store: &impl Store,
    controller: NodeActor,
    node: NodeActor,
    retained: Vec<Slot>,
) -> Vec<Slot> {
    let mut expired = Vec::new();
    for slot in retained {
        let result = store
            .read(Query {
                actor: Actor::Node(controller),
                at: 0,
                kind: QueryKind::PermanentExecution {
                    object: slot.object,
                    replica: slot.replica,
                },
            })
            .await;
        let keep = match result {
            Ok(Ok(reply)) => matches!(reply.value, View::PermanentExecution(view)
                if view.reservation.is_some_and(|held| held.node == node && held.generation == slot.generation)
                    && view.resource.state == PermanentState::Desired
                    && view.resource.generation == slot.generation
                    && slot.replica < view.resource.spec.replica_count()),
            Ok(Err(ErrorCode::NotFound)) => false,
            _ => true, // A failed control read is not deletion evidence.
        };
        // A slot assigned elsewhere and a nonexistent slot both expire.
        if !keep {
            expired.push(slot);
        }
    }
    expired
}
