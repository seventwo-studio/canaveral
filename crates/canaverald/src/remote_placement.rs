use crate::{cli::Failure, local, private_file};
use canaveral_container::registry::{
    PullError, PullLimits, RegistryClient, RegistryCredentials, RegistryLogin, RegistryProject,
    RegistryReference,
};
use canaveral_domain::*;
use canaveral_store::SqliteStore;
use canaverald::ChangeSignal;
use serde::Deserialize;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::Duration,
};
use uuid::Uuid;

const SCAN_INTERVAL: Duration = Duration::from_secs(2);
/// A replica's next execution waits out the restart back-off that control
/// records for an exit it counts. Logged once when this controller first
/// finds the slot held, and once with the held time when it no longer is.
/// Containment after a host executor restart reports `absent`, not an
/// exit, so it should never appear here.
pub(crate) const RESTART_BACKOFF_HELD: &str = "control_restart_backoff_held";
pub(crate) const RESTART_BACKOFF_RELEASED: &str = "control_restart_backoff_released";
/// The replica's restart policy declined another execution at this
/// generation (`never`, or a successful exit under `on_failure`). This is
/// not a timed wait: only a new generation or deletion ends it. Logged once
/// when this controller first finds the slot held, and once with the held
/// time when a new generation ends it.
pub(crate) const RESTART_POLICY_HELD: &str = "control_restart_policy_held";
pub(crate) const RESTART_POLICY_RELEASED: &str = "control_restart_policy_released";
/// Control reserved a host for a replica, then offered it a permit: the
/// start of the replacement path the host milestones continue. An offer
/// with `purpose=cleanup` hands the old permit back for its ordered
/// cleanup; `purpose=start` offers the new permit. A start offer says
/// whether this controller reserved the host for it (`reservation=new`) or
/// the slot kept the host's existing reservation (`reservation=kept`), as
/// after a restart back-off or a containment report.
pub(crate) const REPLACEMENT_RESERVED: &str = "control_replacement_reserved";
pub(crate) const REPLACEMENT_OFFERED: &str = "control_replacement_offered";
/// Bounds the reservations remembered for the offer milestone. Forgetting
/// one only labels a later offer `reservation=kept`.
const RESERVED_REMEMBERED: usize = 4096;
/// The most visits one slot gets in a pass: two cleanup offers, which a
/// committed exit can need to retire and then release the old permit, then
/// the start offer.
const SLOT_VISITS: usize = 3;

/// What one visit to a slot did.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Visit {
    /// Handed the old permit back for cleanup; the slot can move on now.
    CleanedUp,
    /// Anything else.
    Done,
}

/// Why a slot's next execution is held.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Hold {
    /// A timed restart back-off.
    Backoff,
    /// The restart policy declined another execution at this generation.
    Policy,
}

impl Hold {
    fn of(blocked: bool, timed: bool) -> Option<Self> {
        blocked.then_some(if timed { Self::Backoff } else { Self::Policy })
    }
}

/// Slots this controller found held, with the kind of hold and when it
/// first did.
#[derive(Default)]
struct BackoffHolds(BTreeMap<(Object, u16), (Hold, std::time::Instant)>);

#[derive(Debug, PartialEq)]
enum BackoffChange {
    Held(Hold),
    Released(Hold, Duration),
}

impl BackoffHolds {
    /// The change to log for this slot, once per change. A hold of another
    /// kind starts a new hold.
    fn note(
        &mut self,
        slot: (Object, u16),
        hold: Option<Hold>,
        now: std::time::Instant,
    ) -> Option<BackoffChange> {
        let Some(hold) = hold else {
            return self.0.remove(&slot).map(|(kind, since)| {
                BackoffChange::Released(kind, now.saturating_duration_since(since))
            });
        };
        if self.0.get(&slot).is_some_and(|(kind, _)| *kind == hold) {
            return None;
        }
        self.0.insert(slot, (hold, now));
        Some(BackoffChange::Held(hold))
    }
}

/// The condition each hold change is logged under.
fn hold_condition(change: &BackoffChange) -> &'static str {
    match change {
        BackoffChange::Held(Hold::Backoff) => RESTART_BACKOFF_HELD,
        BackoffChange::Held(Hold::Policy) => RESTART_POLICY_HELD,
        BackoffChange::Released(Hold::Backoff, _) => RESTART_BACKOFF_RELEASED,
        BackoffChange::Released(Hold::Policy, _) => RESTART_POLICY_RELEASED,
    }
}

fn log_hold(change: BackoffChange, object: Object, replica: u16, generation: Version) {
    let condition = hold_condition(&change);
    match change {
        BackoffChange::Held(Hold::Backoff) => tracing::info!(
            condition,
            service = %object.id,
            replica,
            generation,
            "replica's next execution held by the restart back-off"
        ),
        BackoffChange::Held(Hold::Policy) => tracing::info!(
            condition,
            service = %object.id,
            replica,
            generation,
            "replica not restarted: its restart policy declines another execution at this generation"
        ),
        BackoffChange::Released(hold, held) => tracing::info!(
            condition,
            service = %object.id,
            replica,
            generation,
            held_ms = u64::try_from(held.as_millis()).unwrap_or(u64::MAX),
            "{}",
            if hold == Hold::Backoff {
                "restart back-off over; the replica may be offered again"
            } else {
                "restart policy hold over; the slot has a new generation"
            }
        ),
    }
}

/// Why control offered a permit.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Offer {
    /// The old permit, for its ordered cleanup.
    Cleanup,
    /// The new permit, on a reservation this controller made (`true`) or
    /// one the slot kept.
    Start { reserved_here: bool },
}

impl Offer {
    /// The `purpose` and `reservation` fields of the offer milestone.
    fn fields(self) -> (&'static str, Option<&'static str>) {
        match self {
            Self::Cleanup => ("cleanup", None),
            Self::Start { reserved_here } => {
                ("start", Some(if reserved_here { "new" } else { "kept" }))
            }
        }
    }
}

fn log_offer(object: Object, replica: u16, node: NodeActor, generation: Version, offer: Offer) {
    let (purpose, reservation) = offer.fields();
    tracing::info!(
        condition = REPLACEMENT_OFFERED,
        service = %object.id,
        replica,
        node = %node.node_id,
        generation,
        purpose,
        reservation,
        "offered a replica permit to its reserved host"
    );
}

pub(crate) fn boot_time() -> Result<PlacementTime, Failure> {
    let (boot, elapsed) = canaveral_supervisor::BootClock::open()
        .and_then(|clock| clock.sample_non_decreasing())
        .ok_or(Failure::Api(ErrorCode::Unavailable))?;
    Ok(PlacementTime {
        boot,
        elapsed_nanos: elapsed.0,
    })
}

pub(crate) async fn submit(
    store: &SqliteStore,
    replicated: bool,
    controller: NodeActor,
    action: RemotePlacement,
    signal: Option<&ChangeSignal>,
) -> Result<Applied, Failure> {
    let command = Command::V2(CommandV2 {
        actor: Actor::Internal,
        at: 0,
        operation: None,
        if_match: None,
        mutation: Mutation::RemotePlacement {
            controller,
            time: boot_time()?,
            action: Box::new(action),
        },
    });
    let outcome = if replicated {
        canaverald::control_features::require_ephemeral_clock(store)
            .await
            .map_err(|_| Failure::Api(ErrorCode::Unavailable))?
            .propose(store, command)
            .await
            .map_err(|_| Failure::Api(ErrorCode::Unavailable))?
            .outcome
    } else {
        store
            .propose(command)
            .await
            .map_err(|_| Failure::Api(ErrorCode::Unavailable))?
    };
    let Outcome::V1(applied) = outcome;
    if let Applied::Rejected(code) = applied {
        return Err(Failure::Api(code));
    }
    if let Some(signal) = signal {
        signal.notify();
    }
    Ok(applied)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Import {
    project: ProjectScope,
    image_id: Uuid,
    reference: String,
}

struct Anonymous(RegistryProject);

impl RegistryCredentials for Anonymous {
    fn bearer_login(
        &self,
        project: RegistryProject,
        _: &str,
        _: &str,
        _: &reqwest::Url,
    ) -> Result<Option<RegistryLogin>, PullError> {
        if project != self.0 {
            return Err(PullError::Authentication);
        }
        Ok(None)
    }
}

/// A project-scoped import catalogue supplied on the control process.
pub(crate) struct ImportCatalogue {
    imports: BTreeMap<(ProjectScope, Uuid), RegistryReference>,
    staging: PathBuf,
    #[cfg(all(test, target_os = "linux", feature = "native-host-fixture"))]
    pub(crate) fixture_ca: Option<Vec<u8>>,
}

impl ImportCatalogue {
    pub(crate) fn open(path: &Path, state: &Path) -> Result<Self, Failure> {
        let mut bytes = Vec::new();
        const LIMIT: u64 = 512 * 1024;
        let file = private_file::open_private(path, false)
            .map_err(|_| local("could not open private registry import catalogue"))?;
        if file.metadata().map_or(true, |metadata| {
            metadata.uid() != rustix::process::geteuid().as_raw()
        }) {
            return Err(local(
                "registry import catalogue must belong to the daemon user",
            ));
        }
        file.take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| local("could not read registry import catalogue"))?;
        if bytes.len() as u64 > LIMIT {
            return Err(local("registry import catalogue exceeds its limit"));
        }
        let rows: Vec<Import> = serde_json::from_slice(&bytes)
            .map_err(|_| local("invalid registry import catalogue"))?;
        let mut imports = BTreeMap::new();
        for row in rows {
            if !row.reference.contains("@sha256:")
                || row.project.organisation_id.is_nil()
                || row.project.project_id.is_nil()
            {
                return Err(local(
                    "registry import requires a project and digest-pinned reference",
                ));
            }
            let reference = RegistryReference::parse(&row.reference)
                .map_err(|_| local("invalid registry import reference"))?;
            if row.image_id.is_nil()
                || imports
                    .insert((row.project, row.image_id), reference)
                    .is_some()
            {
                return Err(local("invalid or duplicate registry import binding"));
            }
        }
        let staging = state.join("registry-resolution");
        private_file::private_state_dir(&staging)
            .map_err(|_| local("could not open private registry resolution directory"))?;
        Ok(Self {
            imports,
            staging,
            #[cfg(all(test, target_os = "linux", feature = "native-host-fixture"))]
            fixture_ca: None,
        })
    }

    fn client(&self, scope: RegistryProject) -> Result<RegistryClient, PullError> {
        let anonymous = std::sync::Arc::new(Anonymous(scope));
        #[cfg(all(test, target_os = "linux", feature = "native-host-fixture"))]
        if let Some(ca) = &self.fixture_ca {
            return RegistryClient::native_fixture(
                scope,
                anonymous,
                self.staging.clone(),
                PullLimits::default(),
                Some(ca),
            );
        }
        RegistryClient::new(
            scope,
            anonymous,
            self.staging.clone(),
            PullLimits::default(),
        )
    }

    async fn resolve(
        &self,
        project: ProjectScope,
        spec: &ServiceSpec,
    ) -> Result<ServiceImages, Failure> {
        let scope = RegistryProject {
            organisation: project
                .organisation_id
                .try_into()
                .map_err(|_| local("invalid registry project identity"))?,
            project: project
                .project_id
                .try_into()
                .map_err(|_| local("invalid registry project identity"))?,
        };
        let client = self
            .client(scope)
            .map_err(|_| local("registry resolver is unavailable"))?;
        let mut pinned = BTreeMap::new();
        for container in &spec.containers {
            if pinned.contains_key(&container.image.id) {
                continue;
            }
            let reference = self
                .imports
                .get(&(project, container.image.id))
                .ok_or_else(|| local("service image has no project import binding"))?;
            let resolved = client
                .resolve_for_architecture(reference, &spec.architecture)
                .await
                .map_err(|_| local("registry resolution unconfirmed"))?;
            let descriptor = serde_json::to_value(resolved)
                .and_then(serde_json::from_value)
                .map_err(|_| local("could not encode resolved image descriptor"))?;
            pinned.insert(container.image.id, descriptor);
        }
        Ok(pinned)
    }
}

pub(crate) struct PlacementReconciler {
    controller: NodeActor,
    after: Option<Uuid>,
    current: Option<(Object, u16, u16, Option<u16>)>,
    backoff: BackoffHolds,
    /// Slots and generations this controller reserved a host for and has
    /// not yet offered a permit, for the offer milestone only.
    reserved: BTreeSet<(Object, u16, Version)>,
}

impl PlacementReconciler {
    pub(crate) fn new(controller: NodeActor) -> Self {
        Self {
            controller,
            after: None,
            current: None,
            backoff: BackoffHolds::default(),
            reserved: BTreeSet::new(),
        }
    }

    fn next_slot(&mut self) -> Option<(Object, u16)> {
        let (object, next, count, retiring) = self.current?;
        let replica = retiring.unwrap_or(next);
        let next = next + u16::from(retiring.is_none());
        self.current = (next < count).then_some((object, next, count, None));
        Some((object, replica))
    }

    async fn read(&self, store: &SqliteStore, kind: QueryKind) -> Result<View, Failure> {
        Ok(store
            .read(Query {
                actor: Actor::Node(self.controller),
                at: 0,
                kind,
            })
            .await
            .map_err(|_| Failure::Api(ErrorCode::Unavailable))?
            .map_err(Failure::Api)?
            .value)
    }

    pub(crate) async fn step(
        &mut self,
        store: &SqliteStore,
        replicated: bool,
        imports: Option<&ImportCatalogue>,
        signal: Option<&ChangeSignal>,
    ) -> Result<bool, Failure> {
        if self.current.is_none() {
            let View::PermanentReconcile { items, next_after } = self
                .read(
                    store,
                    QueryKind::PermanentReconcile {
                        after: self.after,
                        limit: 1,
                    },
                )
                .await?
            else {
                return Err(local("unexpected service reconciliation page"));
            };
            self.after = next_after;
            self.current = items.first().and_then(|item| {
                matches!(
                    item.object.collection,
                    Collection::Permanent {
                        resource_kind: PermanentKind::Service,
                        ..
                    }
                )
                .then_some((item.object, 0, item.replicas, item.retiring))
            });
            if items.is_empty() {
                return Ok(false);
            }
        }
        let Some((object, replica)) = self.next_slot() else {
            return Ok(true);
        };
        // A cleanup offer retires the old permit, so the same slot is
        // visited again at once: its start offer does not wait for the next
        // scan. Each visit makes at most one offer, and a slot gets at most
        // SLOT_VISITS visits in a pass.
        for _ in 0..SLOT_VISITS {
            if self
                .visit(store, replicated, imports, signal, object, replica)
                .await?
                != Visit::CleanedUp
            {
                break;
            }
        }
        Ok(true)
    }

    /// One look at a slot: read its committed state and submit at most one
    /// placement action.
    async fn visit(
        &mut self,
        store: &SqliteStore,
        replicated: bool,
        imports: Option<&ImportCatalogue>,
        signal: Option<&ChangeSignal>,
        object: Object,
        replica: u16,
    ) -> Result<Visit, Failure> {
        let View::PermanentExecution(view) = self
            .read(store, QueryKind::PermanentExecution { object, replica })
            .await?
        else {
            return Err(local("unexpected service execution state"));
        };
        let resource = &view.resource;
        let deleting = resource.state == PermanentState::Deleting;
        let scaling_down = view.retiring_replica == Some(replica);
        if !scaling_down && replica >= resource.spec.replica_count() {
            return Ok(Visit::Done);
        }
        if resource.state != PermanentState::Desired && !deleting {
            return Ok(Visit::Done);
        }
        let ready_to_clean = |permit| {
            view.runs.iter().any(|run| {
                run.work.permit == permit
                    && ((run.retiring
                        && run.hold.is_none()
                        && run.resolution == Some(PermanentResolution::Absent))
                        || run.sample.is_some_and(|sample| {
                            matches!(
                                sample.state,
                                PermanentObservationState::Exited {
                                    container: Some(_),
                                    pending_hold: None,
                                    ..
                                }
                            )
                        })
                        || ((deleting || scaling_down || permit.generation < resource.generation)
                            && run.first_dispatch.is_none()
                            && run.sample.is_none()
                            && run.hold.is_none()))
            })
        };
        if !deleting && !scaling_down {
            let change = self.backoff.note(
                (object, replica),
                Hold::of(view.restart_blocked, view.restart_reserved),
                std::time::Instant::now(),
            );
            if let Some(change) = change {
                log_hold(change, object, replica, resource.generation);
            }
        } else {
            self.backoff.0.remove(&(object, replica));
            self.reserved
                .retain(|(held, slot, _)| (*held, *slot) != (object, replica));
        }
        if deleting || scaling_down {
            // Renewal is withdrawn. A possibly running permit waits for
            // the host's ordered report before reconciliation can release it.
            let action = match view.permit {
                Some(permit) if ready_to_clean(permit) => RemotePlacement::Offer {
                    object,
                    replica,
                    generation: permit.generation,
                    node: permit.node,
                },
                Some(_) => return Ok(Visit::Done),
                None if scaling_down
                    || view.reservation.is_some()
                    || replica + 1 == resource.spec.replica_count() =>
                {
                    RemotePlacement::Release { object, replica }
                }
                None => return Ok(Visit::Done),
            };
            return match submit(store, replicated, self.controller, action, signal).await {
                Ok(_) | Err(Failure::Api(ErrorCode::PermanentBusy)) => Ok(Visit::Done),
                Err(error) => Err(error),
            };
        }
        if let Some(permit) = view.permit {
            if ready_to_clean(permit) {
                submit(
                    store,
                    replicated,
                    self.controller,
                    RemotePlacement::Offer {
                        object,
                        replica,
                        generation: permit.generation,
                        node: permit.node,
                    },
                    signal,
                )
                .await?;
                log_offer(
                    object,
                    replica,
                    permit.node,
                    permit.generation,
                    Offer::Cleanup,
                );
                return Ok(Visit::CleanedUp);
            }
            return Ok(Visit::Done);
        }
        // An older generation's reservation, or one the restart policy
        // leaves unused at this generation, goes back to the host's budget
        // once the old permit is cleaned up. A timed back-off keeps its
        // reservation for the restart.
        if view
            .reservation
            .is_some_and(|held| held.generation < resource.generation)
            || (view.reservation.is_some() && view.restart_blocked && !view.restart_reserved)
        {
            submit(
                store,
                replicated,
                self.controller,
                RemotePlacement::Release { object, replica },
                signal,
            )
            .await?;
            return Ok(Visit::Done);
        }
        if view.restart_blocked {
            return Ok(Visit::Done);
        }
        let View::ServicePlacement {
            images_pinned,
            registry_allowed,
            decision,
        } = self
            .read(
                store,
                QueryKind::ServicePlacement {
                    object,
                    replica,
                    time: boot_time()?,
                },
            )
            .await?
        else {
            return Err(local("unexpected service placement state"));
        };
        let generation = resource.generation;
        let action = if !images_pinned {
            // Resolve once per service generation. Other replicas will read
            // the same committed pin on their own passes.
            if replica != 0 {
                return Ok(Visit::Done);
            }
            let images = if let (true, Some(imports), PermanentConfig::Service(spec)) =
                (registry_allowed, imports, &resource.spec.workload)
            {
                tokio::time::timeout(
                    Duration::from_secs(8),
                    imports.resolve(resource.project, spec),
                )
                .await
                .ok()
                .and_then(Result::ok)
            } else {
                None
            };
            RemotePlacement::ResolveImages {
                object,
                generation,
                images,
            }
        } else if let Some(reservation) = view
            .reservation
            .filter(|reservation| reservation.generation == generation)
        {
            RemotePlacement::Offer {
                object,
                replica,
                generation,
                node: reservation.node,
            }
        } else if let PlacementDecision::Place {
            node,
            expected_revision,
            ..
        } = decision
        {
            RemotePlacement::Reserve {
                object,
                replica,
                generation,
                node,
                ledger_revision: expected_revision,
            }
        } else {
            return Ok(Visit::Done);
        };
        let milestone = match &action {
            RemotePlacement::Offer { node, .. } => Some((REPLACEMENT_OFFERED, *node)),
            RemotePlacement::Reserve { node, .. } => Some((REPLACEMENT_RESERVED, *node)),
            _ => None,
        };
        submit(store, replicated, self.controller, action, signal).await?;
        match milestone {
            Some((REPLACEMENT_OFFERED, node)) => {
                let reserved_here = self.reserved.remove(&(object, replica, generation));
                log_offer(
                    object,
                    replica,
                    node,
                    generation,
                    Offer::Start { reserved_here },
                );
            }
            Some((_, node)) => {
                if self.reserved.len() >= RESERVED_REMEMBERED {
                    self.reserved.clear();
                }
                self.reserved.insert((object, replica, generation));
                tracing::info!(
                    condition = REPLACEMENT_RESERVED,
                    service = %object.id,
                    replica,
                    node = %node.node_id,
                    generation,
                    "reserved a host for a replica"
                );
            }
            None => {}
        }
        Ok(Visit::Done)
    }
}

pub(crate) async fn run(
    store: &SqliteStore,
    controller: NodeActor,
    replicated: bool,
    catalogue: Option<ImportCatalogue>,
    signal: Option<&ChangeSignal>,
) {
    let mut reconciler = PlacementReconciler::new(controller);
    let mut ticks = tokio::time::interval(SCAN_INTERVAL);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticks.tick().await;
        for _ in 0..64 {
            if !matches!(
                reconciler
                    .step(store, replicated, catalogue.as_ref(), signal)
                    .await,
                Ok(true)
            ) {
                break;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A slot held by the restart back-off is logged once when the hold is
    /// first seen and once, with the held time, when it ends; other slots
    /// and repeated scans log nothing.
    #[test]
    fn a_restart_backoff_hold_is_logged_once_when_held_and_once_when_released() {
        let object = |id| Object {
            collection: Collection::Permanent {
                project: ProjectScope {
                    organisation_id: Uuid::from_u128(2),
                    project_id: Uuid::from_u128(3),
                },
                resource_kind: PermanentKind::Service,
            },
            id: Uuid::from_u128(id),
        };
        let start = std::time::Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let backoff = Hold::of(true, true);
        let mut holds = BackoffHolds::default();
        assert_eq!(holds.note((object(4), 0), None, at(0)), None);
        assert_eq!(
            holds.note((object(4), 0), backoff, at(1)),
            Some(BackoffChange::Held(Hold::Backoff))
        );
        assert_eq!(holds.note((object(4), 0), backoff, at(3)), None);
        assert_eq!(
            holds.note((object(4), 1), backoff, at(3)),
            Some(BackoffChange::Held(Hold::Backoff))
        );
        assert_eq!(
            holds.note((object(4), 0), None, at(13)),
            Some(BackoffChange::Released(
                Hold::Backoff,
                Duration::from_secs(12)
            ))
        );
        assert_eq!(holds.note((object(4), 0), None, at(15)), None);
        assert_eq!(holds.note((object(5), 1), None, at(15)), None);
        assert_eq!(
            holds.note((object(4), 1), None, at(16)),
            Some(BackoffChange::Released(
                Hold::Backoff,
                Duration::from_secs(13)
            ))
        );
        assert!(holds.0.is_empty());
    }

    /// A slot whose restart policy declines another execution (blocked with
    /// no retry time) is a policy hold, named apart from the timed back-off
    /// so it is not read as a wait. It is logged once and ends, with its
    /// own name, only when the slot is no longer blocked.
    #[test]
    fn a_policy_hold_is_named_apart_from_the_restart_backoff() {
        assert_eq!(Hold::of(false, false), None);
        assert_eq!(Hold::of(false, true), None);
        assert_eq!(Hold::of(true, true), Some(Hold::Backoff));
        assert_eq!(Hold::of(true, false), Some(Hold::Policy));
        let object = Object {
            collection: Collection::Permanent {
                project: ProjectScope {
                    organisation_id: Uuid::from_u128(2),
                    project_id: Uuid::from_u128(3),
                },
                resource_kind: PermanentKind::Service,
            },
            id: Uuid::from_u128(4),
        };
        let start = std::time::Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let policy = Hold::of(true, false);
        let mut holds = BackoffHolds::default();
        let held = holds.note((object, 0), policy, at(0)).unwrap();
        assert_eq!(held, BackoffChange::Held(Hold::Policy));
        assert_eq!(hold_condition(&held), "control_restart_policy_held");
        assert_eq!(holds.note((object, 0), policy, at(60)), None);
        let released = holds.note((object, 0), None, at(90)).unwrap();
        assert_eq!(
            released,
            BackoffChange::Released(Hold::Policy, Duration::from_secs(90))
        );
        assert_eq!(hold_condition(&released), "control_restart_policy_released");
        // A hold that changes kind starts again under the new name.
        holds.note((object, 1), Hold::of(true, true), at(0));
        let changed = holds.note((object, 1), policy, at(5)).unwrap();
        assert_eq!(hold_condition(&changed), "control_restart_policy_held");
        assert_eq!(
            hold_condition(&BackoffChange::Held(Hold::Backoff)),
            "control_restart_backoff_held"
        );
        assert_eq!(
            hold_condition(&BackoffChange::Released(Hold::Backoff, Duration::ZERO)),
            "control_restart_backoff_released"
        );
    }

    /// The offer milestone says whether it hands back the old permit for
    /// cleanup or offers the new one, and for a start whether this
    /// controller reserved the host or the slot kept its reservation.
    #[test]
    fn an_offer_names_its_purpose_and_reservation() {
        assert_eq!(Offer::Cleanup.fields(), ("cleanup", None));
        assert_eq!(
            Offer::Start {
                reserved_here: true
            }
            .fields(),
            ("start", Some("new"))
        );
        assert_eq!(
            Offer::Start {
                reserved_here: false
            }
            .fields(),
            ("start", Some("kept"))
        );
    }

    #[test]
    fn visits_highest_retiring_slot_before_desired_replicas() {
        let controller = NodeActor {
            node_id: Uuid::from_u128(1),
            incarnation: 1,
        };
        let object = Object {
            collection: Collection::Permanent {
                project: ProjectScope {
                    organisation_id: Uuid::from_u128(2),
                    project_id: Uuid::from_u128(3),
                },
                resource_kind: PermanentKind::Service,
            },
            id: Uuid::from_u128(4),
        };
        let mut reconciler = PlacementReconciler::new(controller);
        reconciler.current = Some((object, 0, 2, Some(4)));
        assert_eq!(reconciler.next_slot(), Some((object, 4)));
        assert_eq!(reconciler.next_slot(), Some((object, 0)));
        assert_eq!(reconciler.next_slot(), Some((object, 1)));
        assert_eq!(reconciler.next_slot(), None);
    }
    use std::{fs, os::unix::fs::PermissionsExt};

    #[test]
    fn imports_are_private_scoped_and_digest_pinned() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("imports.json");
        let project = ProjectScope {
            organisation_id: Uuid::from_u128(5),
            project_id: Uuid::from_u128(6),
        };
        let other = ProjectScope {
            project_id: Uuid::from_u128(7),
            ..project
        };
        let image = Uuid::from_u128(8);
        let row = |reference: &str| serde_json::json!({ "project": project, "imageId": image, "reference": reference });
        let digest = format!("registry.example/hello@sha256:{}", "ab".repeat(32));
        let write =
            |rows| private_file::write(&file, &serde_json::to_vec(&rows).unwrap(), true).unwrap();
        write(vec![row(&digest)]);
        let imports = ImportCatalogue::open(&file, directory.path()).unwrap();
        assert!(imports.imports.contains_key(&(project, image)));
        assert!(!imports.imports.contains_key(&(other, image)));
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(ImportCatalogue::open(&file, directory.path()).is_err());
        write(vec![row(&digest), row(&digest)]);
        assert!(ImportCatalogue::open(&file, directory.path()).is_err());
        write(vec![row("registry.example/hello:latest")]);
        assert!(ImportCatalogue::open(&file, directory.path()).is_err());
    }
}
