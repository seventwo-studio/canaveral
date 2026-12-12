use crate::journal::{Boundary, Journal};
use crate::registry::{PulledImage, RegistryProject};
use crate::*;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use uuid::Uuid;

const MAX_SPEC_BYTES: usize = 16 * 1024;
const MAX_INVENTORY_NAMES: usize = 32;
const MAX_OBJECT_NAME: usize = 128;
const MAX_REPLICAS: usize = 1024;
const MAX_RECEIPTS: usize = 4096;
const RESERVED_REFUSALS: usize = 64;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum EngineMember {
    Missing,
    Removed,
    Prepared,
    Running,
    Exited(u32),
    Stopped,
    Unknown,
    Foreign,
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn retain_member_exit(
    inventory: EngineMember,
    waited: Option<u32>,
    empty: bool,
) -> EngineMember {
    match (inventory, waited, empty) {
        (EngineMember::Unknown | EngineMember::Stopped, Some(status), true) => {
            EngineMember::Exited(status)
        }
        _ => inventory,
    }
}

#[cfg(any(target_os = "linux", test))]
fn natural_exits_at_cutoff(
    execution: Execution,
    members: &[ContainerSpec],
    states: Vec<EngineMember>,
    live: &BTreeSet<String>,
) -> Vec<(u16, u32)> {
    members
        .iter()
        .zip(states)
        .enumerate()
        .filter_map(|(ordinal, (member, state))| match state {
            EngineMember::Exited(status) if !live.contains(&execution.object(&member.name)) => {
                Some((u16::try_from(ordinal).ok()?, status))
            }
            _ => None,
        })
        .collect()
}

pub(crate) struct Probe {
    pub(crate) states: Vec<EngineMember>,
    pub(crate) other: Vec<String>,
    pub(crate) owned_artifacts: bool,
}

pub(crate) enum ExclusionInventory {
    Absent,
    Present,
    Unreachable,
}

pub(crate) enum PruneResult {
    Pruned,
    Failed(PruneFailure),
}

pub(crate) struct Target<'a> {
    pub(crate) root: Uuid,
    pub(crate) execution: Execution,
    pub(crate) namespace_owner: Option<Execution>,
    pub(crate) spec: &'a ReplicaSpec,
    pub(crate) network: Option<&'a AttachedNetwork>,
    pub(crate) stamp: Uuid,
    pub(crate) images: Option<&'a [PulledImage]>,
    #[cfg(target_os = "linux")]
    pub(crate) watchdog: Option<&'a StopWatchdog>,
}

/// The engine side of [`ImagePreparer`].
pub(crate) trait PrepareImages: Send + Sync {
    fn prepare(
        &self,
        root: Uuid,
        owner: Execution,
        execution: Execution,
        images: &[PulledImage],
    ) -> Result<(), Error>;
}

/// Unpacks a replica's verified images into the engine before create,
/// without holding the runtime. A create that finds an image registered
/// here and unpacked does not import it again, so the runtime is never
/// held across an unpack that a preparer already did. Best effort: when
/// preparing fails, create imports as before.
pub struct ImagePreparer {
    engine: std::sync::Arc<dyn PrepareImages>,
    root: Uuid,
    owner: Execution,
    execution: Execution,
}

impl ImagePreparer {
    pub fn prepare(&self, images: &[PulledImage]) -> Result<(), Error> {
        self.engine
            .prepare(self.root, self.owner, self.execution, images)
    }
}

pub(crate) trait Engine: Send {
    fn needs_registry_images(&self) -> bool {
        true
    }
    /// Unpacks verified images without the runtime, or `None` when this
    /// engine only imports inside create.
    fn image_preparer(&self) -> Option<std::sync::Arc<dyn PrepareImages>> {
        None
    }
    #[cfg(target_os = "linux")]
    fn arm_stop_watchdog(&mut self, _: &Target<'_>, _: u64) -> Result<StopWatchdog, Error> {
        Err(Error::EngineUnavailable)
    }
    #[cfg(target_os = "linux")]
    fn fence_execution(&mut self, _: &Target<'_>) -> Result<(), Error> {
        Err(Error::EngineUnavailable)
    }
    fn containment_confirmed(&self, _: &Target<'_>) -> Result<bool, Error> {
        Ok(false)
    }
    fn probe(&mut self, target: &Target<'_>) -> Result<Probe, Error>;
    /// Reads the journal label on the organisation's namespace, with no effect.
    fn namespace_claim(
        &mut self,
        root: Uuid,
        execution: Execution,
    ) -> Result<NamespaceClaim, Error>;
    /// Removes the organisation namespace labelled by `root` and the images
    /// that root labelled, only when nothing else remains in it.
    fn remove_namespace(
        &mut self,
        root: Uuid,
        organisation: Id,
    ) -> Result<Result<usize, ClearRefusal>, Error>;
    fn exclusion_inventory(&mut self, target: &Target<'_>) -> Result<ExclusionInventory, Error>;
    fn prune(
        &mut self,
        root: Uuid,
        organisation: Execution,
        image: &ImageDigest,
    ) -> Result<PruneResult, Error>;
    fn dispatch(
        &mut self,
        target: &Target<'_>,
        prior: Option<Uuid>,
        effect: Effect,
    ) -> Result<(), Error>;
    fn converge(
        &mut self,
        target: &Target<'_>,
        preceding: Uuid,
        effect: Effect,
    ) -> Result<(), Error>;
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
enum Phase {
    Creating,
    Created,
    Started,
    Stopped,
    Destroyed,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct Pending {
    operation: OperationId,
    effect: Effect,
    stamp: Uuid,
    #[serde(default)]
    converging: bool,
}

#[derive(Deserialize, Serialize)]
struct Entry {
    execution: Execution,
    spec: ReplicaSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    network: Option<AttachedNetwork>,
    phase: Phase,
    stamp: Uuid,
    pending: Option<Pending>,
    evidence: Vec<Lifecycle>,
    replica_evidence: Lifecycle,
    exclusion: Option<ExclusionProof>,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
enum ExclusionProof {
    Inventory,
    Supervisor(Id),
}

impl Entry {
    fn target(&self, root: Uuid, namespace_owner: Option<Execution>) -> Target<'_> {
        Target {
            root,
            execution: self.execution,
            namespace_owner,
            spec: &self.spec,
            network: self.network.as_ref(),
            stamp: self.pending.map_or(self.stamp, |pending| pending.stamp),
            images: None,
            #[cfg(target_os = "linux")]
            watchdog: None,
        }
    }

    fn complete(&mut self, pending: Pending) {
        self.stamp = pending.stamp;
        self.pending = None;
        self.phase = match pending.effect {
            Effect::Create => Phase::Created,
            Effect::Start => Phase::Started,
            Effect::Stop => Phase::Stopped,
            Effect::Destroy => Phase::Destroyed,
        };
    }
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
enum Operation {
    Create([u8; 32]),
    Mutate(Effect),
    Observe(Readiness),
    Attest(Option<[u8; 32]>),
    Prune(ImageDigest),
}

#[derive(Deserialize, Serialize)]
struct Receipt {
    execution: Execution,
    operation: Operation,
    outcome: Outcome,
}

#[derive(Deserialize, Serialize)]
struct State {
    organisation: Id,
    namespace_owner: Option<Execution>,
    replicas: Vec<Entry>,
    receipts: BTreeMap<OperationId, Receipt>,
    floor: Option<OperationId>,
    cache_prunes: BTreeMap<OperationId, ImageDigest>,
    sequence: u64,
}

/// A single owner of a private runtime journal and its engine namespace set.
pub struct Runtime {
    engine: Box<dyn Engine>,
    journal: Journal,
    state: State,
    root: Uuid,
    committed_prefix: Option<OperationId>,
    execution_floors: BTreeMap<Execution, OperationId>,
    supervisor_key: Option<[u8; 32]>,
    prepared_images: Option<Vec<PulledImage>>,
    #[cfg(target_os = "linux")]
    watchdog: Option<std::sync::Arc<StopWatchdog>>,
}

impl Runtime {
    pub(crate) fn build(
        path: &Path,
        organisation: Id,
        floors: &AuthorityFloors,
        engine: Box<dyn Engine>,
        supervisor_key: Option<[u8; 32]>,
    ) -> Result<Self, Error> {
        let mut journal = Journal::open(path)?;
        let state = journal.load(State {
            organisation,
            namespace_owner: None,
            replicas: Vec::new(),
            receipts: BTreeMap::new(),
            floor: None,
            cache_prunes: BTreeMap::new(),
            sequence: 0,
        })?;
        if state.organisation != organisation {
            return Err(Error::PrivateDirectory);
        }
        let root = journal.root()?;
        let mut runtime = Self {
            engine,
            journal,
            state,
            root,
            committed_prefix: None,
            execution_floors: BTreeMap::new(),
            supervisor_key,
            prepared_images: None,
            #[cfg(target_os = "linux")]
            watchdog: None,
        };
        runtime.refresh_floors(floors)?;
        Ok(runtime)
    }

    /// Supplies one-use bundles for the same project as the committed
    /// placement, then invokes the ordinary journaled create entry point.
    pub fn create_with_registry_images(
        &mut self,
        project: RegistryProject,
        request: Request,
        spec: ReplicaSpec,
        images: Vec<PulledImage>,
        floors: &AuthorityFloors,
    ) -> Result<Outcome, Error> {
        self.create_registry(project, request, spec, images, None, floors)
    }

    /// Reads which journal the organisation's engine namespace names, with
    /// no effect. It names an `Ownership` refusal on create: a namespace that
    /// another journal left behind refuses every create from this one.
    pub fn namespace_claim(&mut self, execution: Execution) -> Result<NamespaceClaim, Error> {
        self.engine.namespace_claim(self.root, execution)
    }

    /// Removes, at an operator's request, the organisation namespace that
    /// another journal left behind, with the images that journal labelled.
    /// The operator asserts that journal will never run again; this runtime
    /// never adopts or clears it on its own. Anything else in the namespace
    /// refuses the removal and nothing is deleted. Returns the number of
    /// images removed.
    pub fn clear_foreign_namespace(
        &mut self,
        previous: Uuid,
    ) -> Result<Result<usize, ClearRefusal>, Error> {
        if previous == self.root {
            return Ok(Err(ClearRefusal::LiveJournal));
        }
        self.engine
            .remove_namespace(previous, self.state.organisation)
    }

    /// Removes this journal's own organisation namespace, with its images,
    /// once the journal accounts for no replica that is not destroyed and no
    /// operation is pending, so a host removed after a clean drain leaves
    /// nothing a later journal would refuse. The caller must also hold off
    /// image preparers. `None` means the journal owns no namespace. A refusal
    /// or engine error leaves the namespace and its ownership in place for a
    /// later retry; only a confirmed removal forgets the founding execution.
    pub fn retire_empty_namespace(&mut self) -> Result<Option<Result<usize, ClearRefusal>>, Error> {
        self.journal.healthy()?;
        if self.state.namespace_owner.is_none() {
            return Ok(None);
        }
        if !self.state.cache_prunes.is_empty()
            || self
                .state
                .replicas
                .iter()
                .any(|entry| entry.phase != Phase::Destroyed || entry.pending.is_some())
        {
            return Ok(Some(Err(ClearRefusal::ReplicasRemain)));
        }
        // Remove first: a namespace left with a forgotten owner label would
        // refuse this journal's next create.
        let removed = match self
            .engine
            .remove_namespace(self.root, self.state.organisation)?
        {
            Ok(images) => images,
            Err(ClearRefusal::Absent) => 0,
            Err(refusal) => return Ok(Some(Err(refusal))),
        };
        self.state.namespace_owner = None;
        self.journal.store(&self.state)?;
        Ok(Some(Ok(removed)))
    }

    /// Prepare an entire replica to use one pinned project namespace.
    /// Journal the exact pins along with the runtime spec before any effect.
    pub fn create_with_registry_images_and_network(
        &mut self,
        project: RegistryProject,
        request: Request,
        spec: ReplicaSpec,
        images: Vec<PulledImage>,
        network: AttachedNetwork,
        floors: &AuthorityFloors,
    ) -> Result<Outcome, Error> {
        if !network.matches(project, request.execution) {
            return Ok(Outcome::Refused(Refusal::Ownership));
        }
        self.create_registry(project, request, spec, images, Some(network), floors)
    }

    fn create_registry(
        &mut self,
        project: RegistryProject,
        request: Request,
        spec: ReplicaSpec,
        images: Vec<PulledImage>,
        network: Option<AttachedNetwork>,
        floors: &AuthorityFloors,
    ) -> Result<Outcome, Error> {
        if project.organisation != request.execution.organisation
            || images.iter().any(|image| image.project() != project)
        {
            return Ok(Outcome::Refused(Refusal::ImageNotPrepared));
        }
        self.prepared_images = Some(images);
        let result = self.create_inner(request, spec, network, floors);
        self.prepared_images = None;
        result
    }

    /// Arm forced stop for an owned, prepared project-network replica. This
    /// creates the exact cgroup before any task can enter it.
    #[cfg(target_os = "linux")]
    pub fn arm_stop_watchdog(
        &mut self,
        execution: Execution,
        stop_at_boottime_ns: u64,
        floors: &AuthorityFloors,
    ) -> Result<StopWatchdog, Error> {
        self.journal.healthy()?;
        self.refresh_floors(floors)?;
        if self.reject_destroyed(execution, floors)? {
            return Err(Error::NoEffect);
        }
        let index = self.find(execution).ok_or(Error::NoEffect)?;
        let entry = &self.state.replicas[index];
        if entry.phase != Phase::Created || entry.pending.is_some() || entry.network.is_none() {
            return Err(Error::NoEffect);
        }
        let target = entry.target(self.root, self.namespace_owner(execution));
        self.engine.arm_stop_watchdog(&target, stop_at_boottime_ns)
    }

    #[cfg(target_os = "linux")]
    pub fn start_guarded(
        &mut self,
        request: Request,
        watchdog: &std::sync::Arc<StopWatchdog>,
        floors: &AuthorityFloors,
    ) -> Result<Outcome, Error> {
        self.watchdog = Some(std::sync::Arc::clone(watchdog));
        let result = self.start(request, floors);
        self.watchdog = None;
        result
    }

    /// Irreversibly inhibit an owned project execution through its local
    /// cgroup, independently of containerd reachability. This issues a
    /// containment request and supplies no definitive stop proof.
    #[cfg(target_os = "linux")]
    pub fn fence_execution(&mut self, execution: Execution) -> Result<(), Error> {
        self.journal.healthy()?;
        let index = self.find(execution).ok_or(Error::NoEffect)?;
        let entry = &self.state.replicas[index];
        if entry.network.is_none() {
            return Err(Error::NoEffect);
        }
        let target = entry.target(self.root, self.namespace_owner(execution));
        self.engine.fence_execution(&target)
    }

    /// After fencing, prove this exact replica never passed a start effect.
    /// A stopped inventory alone cannot distinguish an interrupted launch
    /// from a task that was previously released.
    pub fn prove_unreleased(&mut self, execution: Execution) -> Result<bool, Error> {
        self.journal.healthy()?;
        let Some(index) = self.find(execution) else {
            return Ok(false);
        };
        let entry = &self.state.replicas[index];
        if entry.phase != Phase::Created || entry.pending.is_some() {
            return Ok(false);
        }
        let target = entry.target(self.root, self.namespace_owner(execution));
        if !self.engine.containment_confirmed(&target)? {
            return Ok(false);
        }
        let probe = self.engine.probe(&target)?;
        Ok(probe.states.len() == entry.spec.containers.len()
            && probe
                .states
                .iter()
                .all(|member| *member == EngineMember::Prepared))
    }

    /// Sample fresh owned inventory without allocating an operation receipt.
    /// Reconcile pending effects and persist new observation sequences.
    pub fn observe_current(
        &mut self,
        execution: Execution,
        floors: &AuthorityFloors,
    ) -> Result<Observation, Error> {
        self.journal.healthy()?;
        self.refresh_floors(floors)?;
        let observation = self.inspect(execution, Readiness::Unknown)?;
        self.journal.store(&self.state)?;
        Ok(observation)
    }

    /// Sample owned tasks after containment but before their records are
    /// removed. A task that was live at the cutoff cannot supply a natural
    /// exit code, even when the engine now reports it as exited.
    #[cfg(target_os = "linux")]
    pub fn exits_before_fence(
        &mut self,
        execution: Execution,
        cutoffs: &ExitCutoffs,
    ) -> Result<Vec<(u16, u32)>, Error> {
        let Some(live) = cutoffs.live_members(self.root, execution) else {
            return Ok(Vec::new());
        };
        self.journal.healthy()?;
        let index = self.find(execution).ok_or(Error::NoEffect)?;
        let entry = &self.state.replicas[index];
        // An in-flight Start could still put a task into a group after the
        // snapshot. An exit from that task cannot be attributed to the cut.
        if entry.phase != Phase::Started || entry.pending.is_some() {
            return Ok(Vec::new());
        }
        let target = entry.target(self.root, self.namespace_owner(execution));
        let probe = self.engine.probe(&target)?;
        if !self.untracked(execution, probe.other).is_empty()
            || probe.states.contains(&EngineMember::Foreign)
        {
            return Ok(Vec::new());
        }
        Ok(natural_exits_at_cutoff(
            execution,
            &entry.spec.containers,
            probe.states,
            live,
        ))
    }

    /// A preparer for `execution`'s images, once its organisation's engine
    /// namespace is owned by this runtime and only when the engine has one.
    pub fn image_preparer(&self, execution: Execution) -> Option<ImagePreparer> {
        let owner = self.namespace_owner(execution)?;
        Some(ImagePreparer {
            engine: self.engine.image_preparer()?,
            root: self.root,
            owner,
            execution,
        })
    }

    fn namespace_owner(&self, execution: Execution) -> Option<Execution> {
        self.state
            .namespace_owner
            .filter(|owner| owner.organisation == execution.organisation)
    }

    fn find(&self, execution: Execution) -> Option<usize> {
        self.state
            .replicas
            .iter()
            .position(|entry| entry.execution == execution)
    }

    fn destroy_pending(&self, execution: Execution) -> Option<(usize, Pending, StopChallenge)> {
        let index = self.find(execution)?;
        let pending = self.state.replicas[index].pending?;
        (pending.effect == Effect::Destroy).then_some((
            index,
            pending,
            StopChallenge {
                root: self.root,
                execution,
                stamp: pending.stamp,
            },
        ))
    }

    fn reject_destroyed(
        &self,
        execution: Execution,
        floors: &AuthorityFloors,
    ) -> Result<bool, Error> {
        if !floors.retired(execution) {
            return Ok(false);
        }
        if self
            .find(execution)
            .is_some_and(|index| self.state.replicas[index].phase != Phase::Destroyed)
        {
            return Err(Error::DestroyFloorConflict(execution));
        }
        Ok(true)
    }

    fn refresh_floors(&mut self, floors: &AuthorityFloors) -> Result<(), Error> {
        if floors.sealed.len() > MAX_REPLICAS
            || floors.destroyed.len() > MAX_REPLICAS
            || floors.slot_floors.len() > MAX_REPLICAS
        {
            return Err(Error::AuthorityFloor);
        }
        self.committed_prefix = self.committed_prefix.max(floors.sealed_through);
        for entry in &self.state.replicas {
            if entry.phase == Phase::Destroyed {
                self.execution_floors.remove(&entry.execution);
            } else if let Some(&incoming) = floors.sealed.get(&entry.execution) {
                let floor = self
                    .execution_floors
                    .entry(entry.execution)
                    .or_insert(incoming);
                *floor = (*floor).max(incoming);
            }
        }
        Ok(())
    }

    fn sealed(&self, execution: Execution, operation: OperationId) -> bool {
        self.state
            .floor
            .max(self.committed_prefix)
            .is_some_and(|floor| operation <= floor)
            || self
                .execution_floors
                .get(&execution)
                .is_some_and(|floor| operation <= *floor)
    }

    fn reply(
        &mut self,
        request: Request,
        operation: &Operation,
        floors: &AuthorityFloors,
    ) -> Result<Option<Outcome>, Error> {
        self.journal.healthy()?;
        self.refresh_floors(floors)?;
        if self.reject_destroyed(request.execution, floors)? {
            return Ok(Some(Outcome::Refused(Refusal::StaleExecution)));
        }
        if self.sealed(request.execution, request.operation)
            || floors
                .sealed
                .get(&request.execution)
                .is_some_and(|floor| request.operation <= *floor)
        {
            return Ok(Some(Outcome::Refused(Refusal::OperationSealed)));
        }
        if let Some(receipt) = self.state.receipts.get(&request.operation) {
            return Ok(Some(
                if receipt.execution == request.execution && &receipt.operation == operation {
                    receipt.outcome.clone()
                } else {
                    Outcome::Refused(Refusal::OperationConflict)
                },
            ));
        }
        if self.state.receipts.len() >= MAX_RECEIPTS + RESERVED_REFUSALS {
            return Err(Error::ReceiptCapacity);
        }
        let refusal = if request.execution.organisation != self.state.organisation {
            Some(Refusal::Ownership)
        } else if self.state.receipts.len() >= MAX_RECEIPTS {
            Some(Refusal::Capacity)
        } else {
            None
        };
        refusal
            .map(|refusal| self.record(request, operation.clone(), Outcome::Refused(refusal)))
            .transpose()
    }

    fn record(
        &mut self,
        request: Request,
        operation: Operation,
        outcome: Outcome,
    ) -> Result<Outcome, Error> {
        self.state.receipts.insert(
            request.operation,
            Receipt {
                execution: request.execution,
                operation,
                outcome: outcome.clone(),
            },
        );
        self.journal.store(&self.state)?;
        Ok(outcome)
    }

    fn dispatch(
        &mut self,
        index: usize,
        request: Request,
        operation: Operation,
        effect: Effect,
        converging: bool,
    ) -> Result<Outcome, Error> {
        let pending = Pending {
            operation: request.operation,
            effect,
            stamp: Uuid::new_v4(),
            converging,
        };
        self.state.replicas[index].pending = Some(pending);
        self.record(request, operation, Outcome::Held)?;
        self.send(index, pending)
    }

    fn send(&mut self, index: usize, pending: Pending) -> Result<Outcome, Error> {
        self.journal.boundary(Boundary::Dispatch)?;
        let effect = pending.effect;
        let entry = &self.state.replicas[index];
        let namespace_owner = self.namespace_owner(entry.execution);
        let prior = (effect != Effect::Create).then_some(entry.stamp);
        let mut target = entry.target(self.root, namespace_owner);
        if effect == Effect::Create {
            target.images = self.prepared_images.as_deref();
        }
        #[cfg(target_os = "linux")]
        if effect == Effect::Start {
            target.watchdog = self.watchdog.as_deref();
        }
        match if pending.converging {
            self.engine.converge(&target, entry.stamp, effect)
        } else {
            self.engine.dispatch(&target, prior, effect)
        } {
            Ok(()) => {}
            Err(Error::NoEffect) if !pending.converging => {
                let execution = entry.execution;
                let operation = self
                    .state
                    .receipts
                    .get(&pending.operation)
                    .ok_or(Error::Journal)?
                    .operation
                    .clone();
                if effect == Effect::Create {
                    self.state.replicas.remove(index);
                } else {
                    self.state.replicas[index].pending = None;
                }
                return self.record(
                    Request {
                        execution,
                        operation: pending.operation,
                    },
                    operation,
                    Outcome::Failed(effect),
                );
            }
            Err(_) => return Ok(Outcome::Held),
        }
        self.complete(index, pending)?;
        self.journal.store(&self.state)?;
        Ok(Outcome::Applied(effect))
    }

    fn complete(&mut self, index: usize, pending: Pending) -> Result<(), Error> {
        self.state.replicas[index].complete(pending);
        // A sealed operation can still be reconciled, but cannot mint a new receipt.
        if let Some(receipt) = self.state.receipts.get_mut(&pending.operation) {
            receipt.outcome = Outcome::Applied(pending.effect);
        } else if self
            .state
            .floor
            .is_none_or(|floor| pending.operation > floor)
        {
            return Err(Error::Journal);
        }
        Ok(())
    }

    fn change(
        &mut self,
        request: Request,
        effect: Effect,
        floors: &AuthorityFloors,
    ) -> Result<Outcome, Error> {
        let operation = Operation::Mutate(effect);
        if let Some(outcome) = self.reply(request, &operation, floors)? {
            if outcome == Outcome::Held {
                if let Some(index) = self.find(request.execution) {
                    if self.state.replicas[index]
                        .pending
                        .is_some_and(|pending| pending.operation == request.operation)
                    {
                        return self.retry(index);
                    }
                }
            }
            return Ok(outcome);
        }
        let Some(index) = self.find(request.execution) else {
            return self.record(
                request,
                operation,
                Outcome::Refused(Refusal::StaleExecution),
            );
        };
        let entry = &self.state.replicas[index];
        if let Some(mut pending) = entry.pending {
            if !matches!(effect, Effect::Stop | Effect::Destroy) {
                return Ok(Outcome::Held);
            }
            // Reuse the uncertain stamp. Recovery accepts only this stamp
            // and its durable predecessor, even after repeated interruptions.
            if let Some(receipt) = self.state.receipts.get_mut(&pending.operation) {
                receipt.outcome = Outcome::Superseded;
            }
            pending.operation = request.operation;
            pending.effect = effect;
            pending.converging = true;
            self.state.replicas[index].pending = Some(pending);
            self.record(request, operation, Outcome::Held)?;
            return self.send(index, pending);
        }
        let allowed = matches!(
            (entry.phase, effect),
            (Phase::Created, Effect::Start | Effect::Stop)
                | (Phase::Started, Effect::Stop)
                | (Phase::Stopped, Effect::Destroy)
        );
        if !allowed {
            return self.record(request, operation, Outcome::Refused(Refusal::WrongPhase));
        }
        let target = entry.target(self.root, self.namespace_owner(entry.execution));
        let probe = self.engine.probe(&target);
        let Ok(probe) = probe else {
            return Ok(Outcome::Held);
        };
        if probe.states.contains(&EngineMember::Foreign) {
            return self.record(request, operation, Outcome::Refused(Refusal::Ownership));
        }
        let accounted = probe.states.len() == entry.spec.containers.len()
            && probe.states.iter().all(|member| match entry.phase {
                Phase::Created => matches!(member, EngineMember::Prepared | EngineMember::Stopped),
                Phase::Started => matches!(
                    member,
                    EngineMember::Running | EngineMember::Exited(_) | EngineMember::Stopped
                ),
                Phase::Stopped => matches!(
                    member,
                    EngineMember::Stopped | EngineMember::Removed | EngineMember::Missing
                ),
                _ => false,
            });
        if !accounted {
            return Ok(Outcome::Held);
        }
        let converging = effect == Effect::Destroy
            && probe
                .states
                .iter()
                .any(|member| *member != EngineMember::Stopped);
        self.dispatch(index, request, operation, effect, converging)
    }

    fn retry(&mut self, index: usize) -> Result<Outcome, Error> {
        let entry = &self.state.replicas[index];
        let pending = entry.pending.ok_or(Error::Journal)?;
        let mut target = entry.target(self.root, self.namespace_owner(entry.execution));
        if self.sealed(entry.execution, pending.operation) {
            return Ok(Outcome::Held);
        }
        if self
            .engine
            .probe(&target)
            .is_ok_and(|probe| confirms(&probe.states, entry.spec.containers.len(), pending.effect))
        {
            self.complete(index, pending)?;
            self.journal.store(&self.state)?;
            return Ok(Outcome::Applied(pending.effect));
        }
        if pending.effect == Effect::Create {
            return Ok(Outcome::Held);
        }
        if pending.converging {
            return self.send(index, pending);
        }
        target.stamp = entry.stamp;
        if self.engine.probe(&target).is_ok_and(|probe| {
            probe.states.len() == entry.spec.containers.len()
                && probe
                    .states
                    .iter()
                    .all(|member| match (entry.phase, pending.effect) {
                        (Phase::Created, Effect::Start | Effect::Stop) => {
                            *member == EngineMember::Prepared
                        }
                        (Phase::Started, Effect::Stop) => {
                            matches!(member, EngineMember::Running | EngineMember::Exited(_))
                        }
                        (Phase::Stopped, Effect::Destroy) => *member == EngineMember::Stopped,
                        _ => false,
                    })
        }) {
            return self.send(index, pending);
        }
        if matches!(pending.effect, Effect::Stop | Effect::Destroy) {
            let pending = Pending {
                converging: true,
                ..pending
            };
            self.state.replicas[index].pending = Some(pending);
            self.journal.store(&self.state)?;
            return self.send(index, pending);
        }
        Ok(Outcome::Held)
    }

    fn inspect(
        &mut self,
        execution: Execution,
        readiness: Readiness,
    ) -> Result<Observation, Error> {
        let Some(index) = self.find(execution) else {
            let empty = ReplicaSpec {
                containers: Vec::new(),
            };
            let target = Target {
                root: self.root,
                execution,
                namespace_owner: self.namespace_owner(execution),
                spec: &empty,
                network: None,
                stamp: Uuid::nil(),
                images: None,
                #[cfg(target_os = "linux")]
                watchdog: None,
            };
            let foreign = self.engine.probe(&target).map_or_else(
                |_| Vec::new(),
                |probe| self.untracked(execution, probe.other),
            );
            return Ok(Observation {
                execution,
                replica: Lifecycle::Unknown,
                members: Vec::new(),
                readiness,
                held: true,
                foreign,
            });
        };
        let entry = &self.state.replicas[index];
        let target = entry.target(self.root, self.namespace_owner(entry.execution));
        let probe = self.engine.probe(&target).unwrap_or_else(|_| Probe {
            states: vec![EngineMember::Unknown; entry.spec.containers.len()],
            other: Vec::new(),
            owned_artifacts: false,
        });
        let mut foreign: BTreeSet<_> = self.untracked(execution, probe.other).into_iter().collect();
        let correct_count = probe.states.len() == entry.spec.containers.len();
        if let Some(pending) = entry.pending {
            let confirmed = confirms(&probe.states, entry.spec.containers.len(), pending.effect);
            if confirmed {
                self.complete(index, pending)?;
            }
        }
        let entry = &mut self.state.replicas[index];
        let mut held = entry.pending.is_some() || !correct_count;
        let mut members = Vec::with_capacity(entry.spec.containers.len());
        for (position, member) in entry.spec.containers.iter().enumerate() {
            let observed = probe
                .states
                .get(position)
                .copied()
                .unwrap_or(EngineMember::Unknown);
            if observed == EngineMember::Foreign {
                foreign.insert(execution.object(&member.name));
            }
            let lifecycle = match observed {
                EngineMember::Running => Lifecycle::Running,
                EngineMember::Exited(status) => Lifecycle::Exited {
                    status,
                    sequence: 0,
                },
                EngineMember::Prepared if entry.phase == Phase::Created => {
                    Lifecycle::Absent { sequence: 0 }
                }
                EngineMember::Stopped => Lifecycle::Absent { sequence: 0 },
                EngineMember::Missing | EngineMember::Removed
                    if matches!(entry.phase, Phase::Stopped | Phase::Destroyed) =>
                {
                    Lifecycle::Absent { sequence: 0 }
                }
                _ => Lifecycle::Unknown,
            };
            held |= lifecycle == Lifecycle::Unknown;
            let evidence = assign_sequence(
                lifecycle,
                &mut entry.evidence[position],
                &mut self.state.sequence,
            )?;
            members.push(MemberObservation {
                member: member.name.clone(),
                lifecycle: evidence,
            });
        }
        let replica = if held {
            Lifecycle::Unknown
        } else if members
            .iter()
            .all(|member| member.lifecycle == Lifecycle::Running)
        {
            Lifecycle::Running
        } else if members
            .iter()
            .all(|member| matches!(member.lifecycle, Lifecycle::Exited { .. }))
        {
            let status = members
                .iter()
                .filter_map(|member| match member.lifecycle {
                    Lifecycle::Exited { status, .. } if status != 0 => Some(status),
                    _ => None,
                })
                .max()
                .unwrap_or(0);
            Lifecycle::Exited {
                status,
                sequence: 0,
            }
        } else if members
            .iter()
            .all(|member| matches!(member.lifecycle, Lifecycle::Absent { .. }))
        {
            Lifecycle::Absent { sequence: 0 }
        } else {
            Lifecycle::Degraded
        };
        let replica = assign_sequence(
            replica,
            &mut entry.replica_evidence,
            &mut self.state.sequence,
        )?;
        Ok(Observation {
            execution,
            replica,
            members,
            readiness,
            held,
            foreign: foreign.into_iter().take(MAX_INVENTORY_NAMES).collect(),
        })
    }

    fn untracked(&self, execution: Execution, names: Vec<String>) -> Vec<String> {
        names
            .into_iter()
            .filter(|name| {
                name.len() <= MAX_OBJECT_NAME
                    && name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"/._-".contains(&byte))
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter(|name| {
                !self.state.replicas.iter().any(|entry| {
                    entry.execution.organisation == execution.organisation
                        && entry.phase != Phase::Destroyed
                        && entry
                            .spec
                            .containers
                            .iter()
                            .any(|member| entry.execution.object(&member.name) == *name)
                })
            })
            .take(MAX_INVENTORY_NAMES)
            .collect()
    }
}

fn confirms(states: &[EngineMember], count: usize, effect: Effect) -> bool {
    states.len() == count
        && states.iter().all(|state| match effect {
            Effect::Create => *state == EngineMember::Prepared,
            Effect::Start => matches!(state, EngineMember::Running | EngineMember::Exited(_)),
            Effect::Stop => *state == EngineMember::Stopped,
            Effect::Destroy => *state == EngineMember::Removed,
        })
}

fn assign_sequence(
    current: Lifecycle,
    previous: &mut Lifecycle,
    sequence: &mut u64,
) -> Result<Lifecycle, Error> {
    let repeated = match (current, *previous) {
        (Lifecycle::Exited { status: new, .. }, Lifecycle::Exited { status: old, .. }) => {
            new == old
        }
        (Lifecycle::Absent { .. }, Lifecycle::Absent { .. }) => true,
        _ => false,
    };
    if repeated {
        return Ok(*previous);
    }
    *previous = match current {
        Lifecycle::Exited { status, .. } => {
            *sequence = sequence.checked_add(1).ok_or(Error::Journal)?;
            Lifecycle::Exited {
                status,
                sequence: *sequence,
            }
        }
        Lifecycle::Absent { .. } => {
            *sequence = sequence.checked_add(1).ok_or(Error::Journal)?;
            Lifecycle::Absent {
                sequence: *sequence,
            }
        }
        other => other,
    };
    Ok(*previous)
}

impl Runtime {
    fn create_inner(
        &mut self,
        request: Request,
        spec: ReplicaSpec,
        network: Option<AttachedNetwork>,
        floors: &AuthorityFloors,
    ) -> Result<Outcome, Error> {
        use sha2::{Digest, Sha256};
        let spec_bytes = match &network {
            Some(network) => serde_json::to_vec(&(&spec, network)),
            None => serde_json::to_vec(&spec),
        }
        .map_err(|_| Error::Journal)?;
        let operation = Operation::Create(Sha256::digest(&spec_bytes).into());
        if let Some(outcome) = self.reply(request, &operation, floors)? {
            return Ok(outcome);
        }
        let refusal = if spec_bytes.len() > MAX_SPEC_BYTES || !spec.validate() {
            Some(Refusal::InvalidSpec)
        } else if spec.needs_delivery() {
            Some(Refusal::UnsupportedInput)
        } else if self.state.replicas.iter().any(|entry| {
            entry.execution.same_slot(request.execution)
                && (entry.phase != Phase::Destroyed
                    || entry.execution == request.execution
                    || entry.execution.generation > request.execution.generation
                    || entry.execution.node_incarnation > request.execution.node_incarnation)
        }) {
            Some(Refusal::StaleExecution)
        } else if self.state.replicas.len() == MAX_REPLICAS {
            Some(Refusal::Capacity)
        } else {
            None
        };
        if let Some(refusal) = refusal {
            return self.record(request, operation, Outcome::Refused(refusal));
        }
        if self
            .state
            .cache_prunes
            .values()
            .any(|digest| spec.containers.iter().any(|member| &member.image == digest))
        {
            return Ok(Outcome::Refused(Refusal::PruneInFlight));
        }
        if self.engine.needs_registry_images()
            && !self.prepared_images.as_ref().is_some_and(|images| {
                spec.containers.iter().all(|member| {
                    images
                        .iter()
                        .any(|image| image.image_digest() == &member.image)
                }) && images.iter().all(|image| {
                    spec.containers
                        .iter()
                        .any(|member| image.image_digest() == &member.image)
                })
            })
        {
            return Ok(Outcome::Refused(Refusal::ImageNotPrepared));
        }
        let candidate = Entry {
            execution: request.execution,
            evidence: vec![Lifecycle::Unknown; spec.containers.len()],
            replica_evidence: Lifecycle::Unknown,
            exclusion: None,
            spec,
            network,
            phase: Phase::Creating,
            stamp: Uuid::nil(),
            pending: None,
        };
        let target = candidate.target(self.root, self.namespace_owner(candidate.execution));
        let prior = self.engine.probe(&target);
        match prior {
            Ok(probe)
                if probe.states.iter().all(|state| {
                    matches!(state, EngineMember::Missing | EngineMember::Removed)
                }) && probe.states.len() == candidate.spec.containers.len() => {}
            Ok(probe)
                if probe.states.iter().any(|state| {
                    matches!(
                        state,
                        EngineMember::Foreign
                            | EngineMember::Prepared
                            | EngineMember::Running
                            | EngineMember::Exited(_)
                            | EngineMember::Stopped
                    )
                }) =>
            {
                return self.record(request, operation, Outcome::Refused(Refusal::Ownership));
            }
            _ => return Ok(Outcome::Held),
        }
        let index = self.state.replicas.len();
        self.state.namespace_owner.get_or_insert(request.execution);
        self.state.replicas.push(candidate);
        self.dispatch(index, request, operation, Effect::Create, false)
    }
}

impl ContainerRuntime for Runtime {
    fn create(
        &mut self,
        request: Request,
        spec: ReplicaSpec,
        floors: &AuthorityFloors,
    ) -> Result<Outcome, Error> {
        self.create_inner(request, spec, None, floors)
    }

    fn start(&mut self, request: Request, floors: &AuthorityFloors) -> Result<Outcome, Error> {
        self.change(request, Effect::Start, floors)
    }

    fn stop(&mut self, request: Request, floors: &AuthorityFloors) -> Result<Outcome, Error> {
        self.change(request, Effect::Stop, floors)
    }

    fn destroy(&mut self, request: Request, floors: &AuthorityFloors) -> Result<Outcome, Error> {
        self.change(request, Effect::Destroy, floors)
    }

    fn observe(
        &mut self,
        request: Request,
        readiness: Readiness,
        floors: &AuthorityFloors,
    ) -> Result<Outcome, Error> {
        let operation = Operation::Observe(readiness);
        if let Some(outcome) = self.reply(request, &operation, floors)? {
            return Ok(outcome);
        }
        let observed = self.inspect(request.execution, readiness)?;
        self.record(request, operation, Outcome::Observed(observed))
    }

    fn record_attested_exclusion(
        &mut self,
        request: Request,
        proof: Option<SupervisorStopProof>,
        floors: &AuthorityFloors,
    ) -> Result<Outcome, Error> {
        let operation = Operation::Attest(proof.map(SupervisorStopProof::digest));
        if let Some(outcome) = self.reply(request, &operation, floors)? {
            return Ok(outcome);
        }
        let Some((index, pending, challenge)) = self.destroy_pending(request.execution) else {
            return self.record(request, operation, Outcome::Refused(Refusal::WrongPhase));
        };
        let entry = &self.state.replicas[index];
        let target = entry.target(self.root, self.namespace_owner(request.execution));
        let exclusion = match self.engine.exclusion_inventory(&target) {
            Ok(ExclusionInventory::Absent) => ExclusionProof::Inventory,
            Ok(ExclusionInventory::Present) => {
                return Ok(Outcome::Refused(Refusal::ExclusionVisible))
            }
            Ok(ExclusionInventory::Unreachable) => {
                let Some(evidence) = proof
                    .zip(self.supervisor_key)
                    .and_then(|(proof, key)| proof.verify(&key, challenge))
                else {
                    return Ok(Outcome::Refused(Refusal::InvalidProof));
                };
                ExclusionProof::Supervisor(evidence)
            }
            Err(_) => return Ok(Outcome::Held),
        };
        self.complete(index, pending)?;
        self.state.replicas[index].exclusion = Some(exclusion);
        self.record(request, operation, Outcome::ExclusionRecorded)
    }

    fn exclusion_challenge(
        &mut self,
        execution: Execution,
        floors: &AuthorityFloors,
    ) -> Result<Option<StopChallenge>, Error> {
        self.journal.healthy()?;
        self.refresh_floors(floors)?;
        if self.reject_destroyed(execution, floors)? {
            return Ok(None);
        }
        Ok(self
            .destroy_pending(execution)
            .map(|(_, _, challenge)| challenge))
    }

    fn prune_cached_image(
        &mut self,
        request: Request,
        image: ImageDigest,
        floors: &AuthorityFloors,
    ) -> Result<Outcome, Error> {
        let operation = Operation::Prune(image.clone());
        let reply = self.reply(request, &operation, floors)?;
        if let Some(outcome) = reply {
            if outcome != Outcome::Held || !self.state.cache_prunes.contains_key(&request.operation)
            {
                return Ok(outcome);
            }
        } else {
            if self.state.replicas.iter().any(|entry| {
                entry.phase != Phase::Destroyed
                    && entry
                        .spec
                        .containers
                        .iter()
                        .any(|member| member.image == image)
            }) || self
                .state
                .cache_prunes
                .values()
                .any(|other| other == &image)
            {
                return self.record(request, operation, Outcome::Refused(Refusal::WrongPhase));
            }
            self.state
                .cache_prunes
                .insert(request.operation, image.clone());
            self.record(request, operation.clone(), Outcome::Held)?;
        }
        self.journal.boundary(Boundary::Dispatch)?;
        let outcome = match self.engine.prune(self.root, request.execution, &image) {
            Ok(PruneResult::Pruned) => Outcome::CachePruned,
            Ok(PruneResult::Failed(reason)) => Outcome::PruneFailed(reason),
            Err(_) => return Ok(Outcome::Held),
        };
        self.state.cache_prunes.remove(&request.operation);
        self.record(request, operation, outcome)
    }

    fn seal_operations_through(
        &mut self,
        through: OperationId,
        floors: &AuthorityFloors,
    ) -> Result<(), Error> {
        self.journal.healthy()?;
        self.refresh_floors(floors)?;
        if floors
            .sealed_through
            .is_none_or(|committed| committed < through)
        {
            return Err(Error::UncommittedSeal);
        }
        if self.state.floor.is_some_and(|floor| through <= floor) {
            return Ok(());
        }
        if self.state.replicas.iter().any(|entry| {
            entry
                .pending
                .is_some_and(|pending| pending.operation <= through)
        }) || self
            .state
            .cache_prunes
            .keys()
            .any(|operation| *operation <= through)
        {
            return Err(Error::UnacknowledgedOperation);
        }
        self.state.receipts.retain(|operation, _| {
            *operation > through || self.state.cache_prunes.contains_key(operation)
        });
        // Retire local tombstones only once external authority also excludes
        // the execution after a restore. Keep a tombstone with live receipts.
        self.state.replicas.retain(|entry| {
            entry.phase != Phase::Destroyed
                || !floors.retired(entry.execution)
                || self
                    .state
                    .receipts
                    .values()
                    .any(|receipt| receipt.execution == entry.execution)
        });
        self.state.floor = Some(through);
        self.journal.store(&self.state)
    }
}

#[cfg(test)]
mod tests;
