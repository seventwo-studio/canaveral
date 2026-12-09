//! Transient requests for output held by the container executor.
use canaveral_container::MemberOutput;
use canaveral_domain::{
    Collection, NodeActor, Object, PermanentKind, Version, MAX_SERVICE_CONTAINERS,
    MAX_SERVICE_REPLICAS,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Mutex, time::Duration};
use tokio::sync::{oneshot, Notify, Semaphore};

pub const FRAME_BYTES: usize = 512 * 1024;
pub const POLL_WAIT: Duration = Duration::from_secs(3);
const READ_WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Slot {
    pub object: Object,
    pub generation: Version,
    pub replica: u16,
}

impl Slot {
    pub fn valid(self) -> bool {
        matches!(
            self.object.collection,
            Collection::Permanent {
                resource_kind: PermanentKind::Service,
                ..
            }
        ) && !self.object.id.is_nil()
            && self.generation != 0
            && self.replica < MAX_SERVICE_REPLICAS
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Read {
    pub slot: Slot,
    pub prefer_exit: bool,
}

#[derive(Serialize, Deserialize)]
pub struct ReplicaOutput {
    pub replica: u16,
    #[serde(flatten)]
    pub tail: Tail,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Tail {
    Running { members: Vec<MemberOutput> },
    Exited { members: Vec<MemberOutput> },
    TailGone,
    HostUnreachable,
}

impl Tail {
    pub fn valid_host_reply(&self) -> bool {
        let members = match self {
            Self::Running { members } | Self::Exited { members } => members,
            Self::TailGone => return true,
            Self::HostUnreachable => return false,
        };
        !members.is_empty()
            && members.len() <= MAX_SERVICE_CONTAINERS
            && members.iter().all(MemberOutput::within_limit)
            && members
                .windows(2)
                .all(|pair| pair[0].member < pair[1].member)
    }

    pub fn escape_controls(&mut self) {
        if let Self::Running { members } | Self::Exited { members } = self {
            for member in members {
                member.stdout.escape_controls();
                member.stderr.escape_controls();
            }
        }
    }
}

pub struct Job {
    pub reads: Vec<Read>,
    pub answer: oneshot::Sender<Vec<Tail>>,
}

pub struct Relay {
    pending: Mutex<BTreeMap<NodeActor, Job>>,
    wake: Notify,
    pub admission: Semaphore,
    pub polls: Semaphore,
}

impl Default for Relay {
    fn default() -> Self {
        Self {
            pending: Mutex::default(),
            wake: Notify::new(),
            admission: Semaphore::new(4),
            polls: Semaphore::new(64),
        }
    }
}

struct Pending<'a> {
    relay: &'a Relay,
    node: NodeActor,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        // Remove a canceled request. A later API request may already have
        // replaced it after the host picked it up.
        let mut pending = self.relay.pending.lock().expect("output relay");
        if pending
            .get(&self.node)
            .is_some_and(|job| job.answer.is_closed())
        {
            pending.remove(&self.node);
        }
    }
}

impl Relay {
    pub async fn read(&self, node: NodeActor, reads: Vec<Read>) -> Option<Vec<Tail>> {
        if reads.is_empty() || reads.len() > usize::from(MAX_SERVICE_REPLICAS) {
            return None;
        }
        let pending = Pending { relay: self, node };
        let (answer, receiver) = oneshot::channel();
        {
            let mut queue = self.pending.lock().expect("output relay");
            if queue.get(&node).is_some_and(|job| !job.answer.is_closed()) {
                return None;
            }
            queue.insert(node, Job { reads, answer });
        }
        self.wake.notify_waiters();
        let result = tokio::time::timeout(READ_WAIT, receiver).await.ok()?.ok();
        drop(pending);
        result
    }

    pub async fn take(&self, node: NodeActor) -> Option<Job> {
        tokio::time::timeout(POLL_WAIT, async {
            loop {
                // Capture notification before checking the queue.
                let wake = self.wake.notified();
                tokio::pin!(wake);
                wake.as_mut().enable();
                let job = self.pending.lock().expect("output relay").remove(&node);
                if let Some(job) = job.filter(|job| !job.answer.is_closed()) {
                    return job;
                }
                wake.await;
            }
        })
        .await
        .ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canaveral_domain::ProjectScope;
    use uuid::Uuid;

    #[tokio::test(start_paused = true)]
    async fn relay_binds_work_to_the_exact_host_incarnation() {
        let relay = Relay::default();
        let node = NodeActor {
            node_id: Uuid::from_u128(1),
            incarnation: 2,
        };
        let stale = NodeActor {
            incarnation: 1,
            ..node
        };
        let slot = Slot {
            object: Object {
                id: Uuid::from_u128(2),
                collection: Collection::Permanent {
                    project: ProjectScope {
                        organisation_id: Uuid::from_u128(3),
                        project_id: Uuid::from_u128(4),
                    },
                    resource_kind: PermanentKind::Service,
                },
            },
            generation: 1,
            replica: 0,
        };
        let reads = vec![Read {
            slot,
            prefer_exit: true,
        }];
        let (output, ()) = tokio::join!(relay.read(node, reads), async {
            assert!(relay.take(stale).await.is_none());
            let job = relay.take(node).await.unwrap();
            assert_eq!(job.reads[0].slot, slot);
            job.answer.send(vec![Tail::TailGone]).ok().unwrap();
        });
        assert!(matches!(output.unwrap().as_slice(), [Tail::TailGone]));
    }
}
