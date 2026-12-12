//! Transient requests for output held by the container executor.
use canaveral_container::MemberOutput;
use canaveral_domain::{
    Collection, NodeActor, Object, PermanentKind, Version, MAX_SERVICE_CONTAINERS,
    MAX_SERVICE_REPLICAS,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    sync::Mutex,
    time::Duration,
};
use tokio::{
    sync::{oneshot, Notify, Semaphore},
    time::Instant,
};

pub const FRAME_BYTES: usize = 512 * 1024;
pub const POLL_WAIT: Duration = Duration::from_secs(3);
const PER_HOST: usize = 4;
const MAX_BUSY_HOSTS: usize = 512;
const READ_WAIT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Slot {
    pub object: Object,
    pub generation: Version,
    pub reservation_revision: Version,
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
            && self.reservation_revision != 0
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
    OutputBusy,
}

impl Tail {
    pub fn valid_host_reply(&self) -> bool {
        let members = match self {
            Self::Running { members } | Self::Exited { members } => members,
            Self::TailGone => return true,
            Self::HostUnreachable | Self::OutputBusy => return false,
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
    pub answer: oneshot::Sender<Result<Vec<Tail>, RelayFailure>>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RelayFailure {
    Unreachable,
    Busy,
}

#[derive(Default)]
struct Queue {
    pending: BTreeMap<NodeActor, VecDeque<Job>>,
    busy: BTreeMap<NodeActor, Instant>,
    overload_until: Option<Instant>,
}

pub struct Relay {
    queue: Mutex<Queue>,
    wake: Notify,
    pub admission: Semaphore,
    pub polls: Semaphore,
}

impl Default for Relay {
    fn default() -> Self {
        Self {
            queue: Mutex::default(),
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
        let mut queue = self.relay.queue.lock().expect("output relay");
        if let Some(jobs) = queue.pending.get_mut(&self.node) {
            jobs.retain(|job| !job.answer.is_closed());
            if jobs.is_empty() {
                queue.pending.remove(&self.node);
            }
        }
    }
}

impl Relay {
    pub fn mark_busy(&self, node: NodeActor, duration: Duration) {
        let now = Instant::now();
        let mut queue = self.queue.lock().expect("output relay");
        queue.busy.retain(|_, deadline| *deadline > now);
        if queue.busy.len() < MAX_BUSY_HOSTS || queue.busy.contains_key(&node) {
            queue.busy.insert(node, now + duration);
        } else {
            queue.overload_until = Some(now + duration);
        }
        if let Some(jobs) = queue.pending.remove(&node) {
            for job in jobs {
                let _ = job.answer.send(Err(RelayFailure::Busy));
            }
        }
    }

    pub async fn read(&self, node: NodeActor, reads: Vec<Read>) -> Result<Vec<Tail>, RelayFailure> {
        if reads.is_empty() || reads.len() > usize::from(MAX_SERVICE_REPLICAS) {
            return Err(RelayFailure::Unreachable);
        }
        let _pending = Pending { relay: self, node };
        let (answer, receiver) = oneshot::channel();
        {
            let mut queue = self.queue.lock().expect("output relay");
            if queue
                .overload_until
                .is_some_and(|deadline| deadline > Instant::now())
                || queue
                    .busy
                    .get(&node)
                    .is_some_and(|deadline| *deadline > Instant::now())
            {
                return Err(RelayFailure::Busy);
            }
            let jobs = queue.pending.entry(node).or_default();
            jobs.retain(|job| !job.answer.is_closed());
            if jobs.len() == PER_HOST {
                return Err(RelayFailure::Busy);
            }
            jobs.push_back(Job { reads, answer });
        }
        self.wake.notify_waiters();
        tokio::time::timeout(READ_WAIT, receiver)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(Err(RelayFailure::Unreachable))
    }

    pub async fn take(&self, node: NodeActor) -> Option<Job> {
        tokio::time::timeout(POLL_WAIT, async {
            loop {
                // Capture notification before checking the queue.
                let wake = self.wake.notified();
                tokio::pin!(wake);
                wake.as_mut().enable();
                let job = {
                    let mut queue = self.queue.lock().expect("output relay");
                    queue.busy.remove(&node);
                    queue.pending.get_mut(&node).and_then(|jobs| {
                        jobs.retain(|job| !job.answer.is_closed());
                        jobs.pop_front()
                    })
                };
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
        let slot = fixture_slot();
        let reads = vec![Read {
            slot,
            prefer_exit: true,
        }];
        let (output, ()) = tokio::join!(relay.read(node, reads), async {
            assert!(relay.take(stale).await.is_none());
            let job = relay.take(node).await.unwrap();
            assert_eq!(job.reads[0].slot, slot);
            job.answer.send(Ok(vec![Tail::TailGone])).ok().unwrap();
        });
        assert!(matches!(output.unwrap().as_slice(), [Tail::TailGone]));
    }

    fn fixture_slot() -> Slot {
        Slot {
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
            reservation_revision: 1,
            replica: 0,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn concurrent_host_reads_wait_fifo_and_report_busy_at_the_bound() {
        use futures_util::poll;
        let relay = Relay::default();
        let host = NodeActor {
            node_id: Uuid::from_u128(1),
            incarnation: 2,
        };
        let request = |replica| {
            vec![Read {
                slot: Slot {
                    replica,
                    ..fixture_slot()
                },
                prefer_exit: true,
            }]
        };
        let mut reads: Vec<_> = (0..PER_HOST as u16)
            .map(|replica| Box::pin(relay.read(host, request(replica))))
            .collect();
        for read in &mut reads {
            assert!(poll!(read.as_mut()).is_pending());
        }
        assert!(matches!(
            relay.read(host, request(5)).await,
            Err(RelayFailure::Busy)
        ));
        for (index, read) in reads.into_iter().enumerate() {
            let job = relay.take(host).await.unwrap();
            assert_eq!(job.reads[0].slot.replica, index as u16);
            job.answer.send(Ok(vec![Tail::TailGone])).ok().unwrap();
            assert!(matches!(read.await.unwrap().as_slice(), [Tail::TailGone]));
        }
        let mut pending = Box::pin(relay.read(host, request(0)));
        assert!(poll!(pending.as_mut()).is_pending());
        relay.mark_busy(host, Duration::from_secs(5));
        assert!(matches!(pending.await, Err(RelayFailure::Busy)));
        assert!(matches!(
            relay.read(host, request(0)).await,
            Err(RelayFailure::Busy)
        ));
        tokio::time::advance(Duration::from_secs(5)).await;
        assert!(matches!(
            relay.read(host, request(0)).await,
            Err(RelayFailure::Unreachable)
        ));
    }
}
