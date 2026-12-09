use super::*;
use canaverald::container_output::{Relay, Slot, Tail, FRAME_BYTES};

pub(super) const RETAINED_SLOTS: usize = 32;
pub(super) const OFFER_BYTES: usize = 32 * 1024;

// A committed natural exit is projected as confirmed absence after cleanup.
#[cfg(test)]
pub(super) fn confirmed_natural_exit_slot(
    work: PermanentWork,
    observed: &[ReplicaReport],
) -> Option<Slot> {
    observed.iter().find(|row| {
        row.permit_id == work.permit.id
            && row.generation == work.generation()
            && row.replica == work.replica
            && row.state == ReplicaState::Stopped
            && row.stop_evidence == Some(StopEvidence::AbsenceConfirmed)
            && row.exits == 1
    })?;
    Some(Slot {
        object: work.object,
        generation: work.generation(),
        replica: work.replica,
        reservation_revision: work.permit.reservation_revision?,
    })
}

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
        let _ = job.answer.send(Ok(tails));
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
                    && view.reservation_revision == Some(slot.reservation_revision)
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

#[cfg(test)]
mod tests {
    use super::*;
    use canaverald::container_output::{Read, RelayFailure};

    #[tokio::test(start_paused = true)]
    async fn output_serve_refuses_foreign_offers_and_invalid_host_answers() {
        let node = NodeActor {
            node_id: Uuid::from_u128(1),
            incarnation: 1,
        };
        let organisation_id = Uuid::from_u128(2);
        let slot = Slot {
            object: Object {
                id: Uuid::from_u128(3),
                collection: Collection::Permanent {
                    project: ProjectScope {
                        organisation_id,
                        project_id: Uuid::from_u128(4),
                    },
                    resource_kind: PermanentKind::Service,
                },
            },
            generation: 1,
            reservation_revision: 1,
            replica: 0,
        };
        for case in 0..4 {
            let (mut client, mut server) = tokio::io::duplex(8192);
            let relay = Relay::default();
            let store = MemoryStore::default();
            let other_org = Uuid::from_u128(5);
            let target_org = if case == 0 {
                other_org
            } else {
                organisation_id
            };
            let (result, server, ()) = tokio::join!(
                relay.read(
                    node,
                    vec![Read {
                        slot,
                        prefer_exit: true
                    }]
                ),
                serve(&mut server, &store, &relay, node, node, target_org, vec![]),
                async {
                    let Reply::OutputOfferV1 { reads, .. } =
                        read_frame(&mut client, OFFER_BYTES).await.unwrap()
                    else {
                        panic!("expected output offer");
                    };
                    if case == 0 {
                        assert!(reads.is_empty());
                        return;
                    }
                    assert_eq!(reads[0].slot, slot);
                    let answer = Answer {
                        slot: if case == 1 {
                            Slot { replica: 1, ..slot }
                        } else {
                            slot
                        },
                        tail: if case == 2 {
                            Tail::HostUnreachable
                        } else {
                            Tail::TailGone
                        },
                    };
                    write_frame(&mut client, &answer, FRAME_BYTES)
                        .await
                        .unwrap();
                },
            );
            match case {
                0 => assert!(server.is_ok() && matches!(result, Err(RelayFailure::Unreachable))),
                1 | 2 => {
                    assert!(server.is_err() && matches!(result, Err(RelayFailure::Unreachable)))
                }
                _ => assert!(
                    server.is_ok() && matches!(result.unwrap().as_slice(), [Tail::TailGone])
                ),
            }
        }
        let (mut stream, _) = tokio::io::duplex(8);
        assert!(serve(
            &mut stream,
            &MemoryStore::default(),
            &Relay::default(),
            node,
            node,
            Uuid::from_u128(6),
            vec![slot]
        )
        .await
        .is_err());
    }
}
