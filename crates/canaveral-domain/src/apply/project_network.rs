use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::net::Ipv4Addr;

/// The dedicated cluster pool gives 256 projects one /20 each. A project
/// has 64 host slices (/26), with 61 workload addresses per slice.
const POOL: u32 = u32::from_be_bytes([10, 128, 0, 0]);
const PROJECT_PREFIX: u8 = 20;
const HOST_PREFIX: u8 = 26;
const HOST_SLOTS: u8 = 1 << (HOST_PREFIX - PROJECT_PREFIX);
const ENDPOINT_OFFSETS: std::ops::Range<u8> = 2..63;
pub const MAX_HOST_PROJECT_NETWORKS: usize = 8;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectNetwork {
    slot: u8,
    slices: BTreeMap<u8, Slice>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Slice {
    node: NodeActor,
    generation: Version,
    members: BTreeMap<Uuid, u8>,
}

/// A generation binds authority and cleanup to one incarnation of a slice.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ProjectNetworkSlice {
    pub node: NodeActor,
    pub generation: Version,
    pub base: Ipv4Addr,
    pub prefix: u8,
    pub empty: bool,
}

impl ProjectNetwork {
    fn base(&self, host_slot: u8) -> u32 {
        POOL + (u32::from(self.slot) << (32 - PROJECT_PREFIX))
            + (u32::from(host_slot) << (32 - HOST_PREFIX))
    }

    fn slice(&self, node: Uuid) -> Option<(u8, &Slice)> {
        self.slices
            .iter()
            .find_map(|(&slot, slice)| (slice.node.node_id == node).then_some((slot, slice)))
    }

    pub fn slices(&self) -> impl Iterator<Item = ProjectNetworkSlice> + '_ {
        self.slices
            .iter()
            .map(|(&slot, slice)| ProjectNetworkSlice {
                node: slice.node,
                generation: slice.generation,
                base: self.base(slot).into(),
                prefix: HOST_PREFIX,
                empty: slice.members.is_empty(),
            })
    }

    pub fn address(&self, node: NodeActor, assignment: Uuid) -> Option<Ipv4Addr> {
        let (slot, slice) = self.slice(node.node_id)?;
        if slice.node != node {
            return None;
        }
        let offset = slice.members.get(&assignment)?;
        Some((self.base(slot) + u32::from(*offset)).into())
    }
}

pub fn committed_project_network(
    reader: &impl Reader,
    project: ProjectScope,
) -> StorageResult<Option<ProjectNetwork>> {
    match reader.get(&RecordKey::ProjectNetwork(project))? {
        Some(Record::ProjectNetwork(network)) => Ok(Some(network)),
        None => Ok(None),
        _ => Err(StoreError::Corrupt),
    }
}

pub fn committed_host_networks(
    reader: &impl Reader,
    node: Uuid,
) -> StorageResult<Vec<ProjectScope>> {
    match reader.get(&RecordKey::ProjectNetworkHost(node))? {
        Some(Record::ProjectNetworkHost(projects))
            if projects.len() <= MAX_HOST_PROJECT_NETWORKS =>
        {
            Ok(projects)
        }
        None => Ok(Vec::new()),
        _ => Err(StoreError::Corrupt),
    }
}

fn slots(reader: &impl Reader) -> StorageResult<Vec<u8>> {
    match reader.get(&RecordKey::ProjectNetworkSlots)? {
        Some(Record::ProjectNetworkSlots(slots)) if slots.len() <= 256 => Ok(slots),
        None => Ok(Vec::new()),
        _ => Err(StoreError::Corrupt),
    }
}

enum Allocation {
    Existing { host_slot: u8, offset: u8 },
    NewSlice { project_slot: u8, host_slot: u8 },
}

fn next_address(slice: &Slice) -> Option<u8> {
    let used: BTreeSet<_> = slice.members.values().copied().collect();
    ENDPOINT_OFFSETS
        .clone()
        .find(|offset| !used.contains(offset))
}

fn allocation(
    reader: &impl Reader,
    network: Option<&ProjectNetwork>,
    node: NodeActor,
    assignment: Uuid,
) -> StorageResult<Result<Allocation, PlacementBlockReason>> {
    use PlacementBlockReason::*;
    if let Some((host_slot, slice)) = network.and_then(|network| network.slice(node.node_id)) {
        if slice.node != node || slice.members.is_empty() {
            return Ok(Err(ProjectNetworkCleanupPending));
        }
        return Ok(slice
            .members
            .get(&assignment)
            .copied()
            .or_else(|| next_address(slice))
            .map(|offset| Allocation::Existing { host_slot, offset })
            .ok_or(ProjectNetworkExhausted));
    }
    if committed_host_networks(reader, node.node_id)?.len() == MAX_HOST_PROJECT_NETWORKS {
        return Ok(Err(HostProjectNetworkLimit));
    }
    if let Some(network) = network {
        return Ok((0..HOST_SLOTS)
            .find(|slot| !network.slices.contains_key(slot))
            .map(|host_slot| Allocation::NewSlice {
                project_slot: network.slot,
                host_slot,
            })
            .ok_or(ProjectNetworkExhausted));
    }
    let busy: BTreeSet<_> = slots(reader)?.into_iter().collect();
    Ok((0..=u8::MAX)
        .find(|slot| !busy.contains(slot))
        .map(|project_slot| Allocation::NewSlice {
            project_slot,
            host_slot: 0,
        })
        .ok_or(ProjectNetworkExhausted))
}

pub(super) fn refusal(
    reader: &impl Reader,
    project: ProjectScope,
    node: NodeActor,
    assignment: Uuid,
) -> StorageResult<Option<PlacementBlockReason>> {
    let network = committed_project_network(reader, project)?;
    Ok(allocation(reader, network.as_ref(), node, assignment)?.err())
}

/// Append the address reservation to the same atomic plan as placement.
pub(super) fn reserve(
    plan: &mut Plan,
    reader: &impl Reader,
    project: ProjectScope,
    node: NodeActor,
    assignment: Uuid,
) -> Decision<()> {
    let mut network = committed_project_network(reader, project)?;
    let allocation = allocation(reader, network.as_ref(), node, assignment)?
        .map_err(|_| ErrorCode::NoEligibleNode)?;
    let (host_slot, offset) = match allocation {
        Allocation::Existing { host_slot, offset } => (host_slot, offset),
        Allocation::NewSlice {
            project_slot,
            host_slot,
        } => {
            let generation = match reader.get(&RecordKey::ProjectNetworkSequence)? {
                Some(Record::ExecutionRevision(generation)) => {
                    generation.checked_add(1).ok_or(StoreError::Corrupt)?
                }
                None => 1,
                _ => return Err(StoreError::Corrupt.into()),
            };
            plan.put(
                RecordKey::ProjectNetworkSequence,
                Record::ExecutionRevision(generation),
            );
            let mut projects = committed_host_networks(reader, node.node_id)?;
            projects.push(project);
            plan.put(
                RecordKey::ProjectNetworkHost(node.node_id),
                Record::ProjectNetworkHost(projects),
            );
            if network.is_none() {
                let mut busy = slots(reader)?;
                busy.push(project_slot);
                plan.put(
                    RecordKey::ProjectNetworkSlots,
                    Record::ProjectNetworkSlots(busy),
                );
            }
            network
                .get_or_insert_with(|| ProjectNetwork {
                    slot: project_slot,
                    slices: BTreeMap::new(),
                })
                .slices
                .insert(
                    host_slot,
                    Slice {
                        node,
                        generation,
                        members: BTreeMap::new(),
                    },
                );
            (host_slot, ENDPOINT_OFFSETS.start)
        }
    };
    let mut network = network.ok_or(StoreError::Corrupt)?;
    network
        .slices
        .get_mut(&host_slot)
        .ok_or(StoreError::Corrupt)?
        .members
        .insert(assignment, offset);
    plan.put(
        RecordKey::ProjectNetwork(project),
        Record::ProjectNetwork(network),
    );
    Ok(())
}

/// Retain an empty slice while the host removes its owned network generation.
/// An empty slice is outside forwarding authority and occupies its capacity
/// until exact cleanup or committed node fencing.
pub(super) fn retire_member(
    plan: &mut Plan,
    reader: &impl Reader,
    node: NodeActor,
    assignment: Uuid,
) -> StorageResult<()> {
    let Some(Record::PermanentReservation(reservation)) =
        reader.get(&RecordKey::PermanentReservation(assignment))?
    else {
        return Ok(());
    };
    let project = reservation
        .object
        .collection
        .project()
        .ok_or(StoreError::Corrupt)?;
    let Some(mut network) = committed_project_network(reader, project)? else {
        return Ok(());
    };
    let Some((slot, _)) = network.slice(node.node_id) else {
        return Ok(());
    };
    let slice = network.slices.get_mut(&slot).ok_or(StoreError::Corrupt)?;
    if slice.node == node && slice.members.remove(&assignment).is_some() {
        plan.put(
            RecordKey::ProjectNetwork(project),
            Record::ProjectNetwork(network),
        );
    }
    Ok(())
}

pub(super) fn release(
    plan: &mut Plan,
    reader: &impl Reader,
    project: ProjectScope,
    node: NodeActor,
    generation: Version,
) -> Decision<()> {
    let mut network =
        committed_project_network(reader, project)?.ok_or(ErrorCode::PermanentReportStale)?;
    let (slot, slice) = network
        .slice(node.node_id)
        .ok_or(ErrorCode::PermanentReportStale)?;
    if slice.node != node || slice.generation != generation {
        return Err(ErrorCode::PermanentReportStale.into());
    }
    if !slice.members.is_empty() {
        return Err(ErrorCode::PermanentBusy.into());
    }
    let mut busy = slots(reader)?;
    remove_slice(plan, project, &mut network, slot, &mut busy);
    plan.put(
        RecordKey::ProjectNetworkSlots,
        Record::ProjectNetworkSlots(busy),
    );
    let mut projects = committed_host_networks(reader, node.node_id)?;
    projects.retain(|entry| *entry != project);
    write_host(plan, node.node_id, projects);
    Ok(())
}

pub(super) fn fence(plan: &mut Plan, reader: &impl Reader, node: NodeActor) -> StorageResult<()> {
    let mut busy = slots(reader)?;
    let mut projects = committed_host_networks(reader, node.node_id)?;
    let mut retained = Vec::new();
    for project in projects.drain(..) {
        let mut network = committed_project_network(reader, project)?.ok_or(StoreError::Corrupt)?;
        let (slot, slice) = network.slice(node.node_id).ok_or(StoreError::Corrupt)?;
        if slice.node == node {
            remove_slice(plan, project, &mut network, slot, &mut busy);
        } else {
            retained.push(project);
        }
    }
    plan.put(
        RecordKey::ProjectNetworkSlots,
        Record::ProjectNetworkSlots(busy),
    );
    write_host(plan, node.node_id, retained);
    Ok(())
}

fn remove_slice(
    plan: &mut Plan,
    project: ProjectScope,
    network: &mut ProjectNetwork,
    slot: u8,
    busy: &mut Vec<u8>,
) {
    network.slices.remove(&slot);
    let value = if network.slices.is_empty() {
        busy.retain(|slot| *slot != network.slot);
        Record::Pruned
    } else {
        Record::ProjectNetwork(network.clone())
    };
    plan.put(RecordKey::ProjectNetwork(project), value);
}

fn write_host(plan: &mut Plan, node: Uuid, projects: Vec<ProjectScope>) {
    let value = if projects.is_empty() {
        Record::Pruned
    } else {
        Record::ProjectNetworkHost(projects)
    };
    plan.put(RecordKey::ProjectNetworkHost(node), value);
}
