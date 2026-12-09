use super::*;
use canaveral_container::MemberOutput;
use canaverald::container_output::{Slot, Tail};
use std::collections::{BTreeMap, VecDeque};

#[cfg(target_os = "linux")]
mod live {
    use super::*;
    use canaveral_container::{Execution, OutputReader};
    use canaverald::container_output::Read;
    use std::sync::Mutex;

    pub(in crate::node_enrolment) struct HostOutput {
        reader: OutputReader,
        active: Mutex<BTreeMap<Slot, Execution>>,
        retained: Mutex<Retained>,
    }

    impl HostOutput {
        pub(in crate::node_enrolment::executor) fn new(reader: OutputReader) -> Self {
            Self {
                reader,
                active: Mutex::default(),
                retained: Mutex::default(),
            }
        }

        pub(in crate::node_enrolment::executor) fn register(
            &self,
            work: PermanentWork,
            execution: Execution,
        ) -> bool {
            let slot = slot(work);
            let mut active = self.active.lock().expect("active output");
            if active.len() < RETAINED_SLOTS || active.contains_key(&slot) {
                active.insert(slot, execution);
                true
            } else {
                false
            }
        }

        pub(in crate::node_enrolment::executor) fn stop(
            &self,
            work: PermanentWork,
            execution: Execution,
            retain: bool,
        ) {
            let members = self.reader.take(execution);
            let mut active = self.active.lock().expect("active output");
            let tracked = active.get(&slot(work)) == Some(&execution);
            if tracked {
                active.remove(&slot(work));
            }
            drop(active);
            if !retain || !tracked {
                return;
            }
            self.retained
                .lock()
                .expect("retained output")
                .stage(execution.permit.into(), members);
        }

        pub(in crate::node_enrolment::executor) fn cleanup(
            &self,
            work: PermanentWork,
            execution: Execution,
            exited: bool,
        ) {
            let slot = slot(work);
            let mut active = self.active.lock().expect("active output");
            if active.get(&slot) == Some(&execution) {
                active.remove(&slot);
            }
            drop(active);
            self.retained.lock().expect("retained output").complete(
                slot,
                execution.permit.into(),
                exited,
            );
        }

        pub(in crate::node_enrolment) fn read(&self, request: Read) -> Tail {
            let retained = || {
                self.retained
                    .lock()
                    .expect("retained output")
                    .read(request.slot)
            };
            if request.prefer_exit {
                if let Some(tail) = retained() {
                    return tail;
                }
            }
            let active = self
                .active
                .lock()
                .expect("active output")
                .get(&request.slot)
                .copied();
            if let Some(execution) = active {
                let members = self.reader.snapshot(execution);
                if !members.is_empty() {
                    return Tail::Running { members };
                }
            }
            retained().unwrap_or(Tail::TailGone)
        }

        pub(in crate::node_enrolment::executor) fn retained_slots(&self) -> Vec<Slot> {
            self.retained
                .lock()
                .expect("retained output")
                .exits
                .iter()
                .map(|(slot, _)| *slot)
                .collect()
        }

        pub(in crate::node_enrolment::executor) fn expire(&self, expired: Vec<Slot>) {
            self.retained
                .lock()
                .expect("retained output")
                .expire(&expired);
        }
    }

    fn slot(work: PermanentWork) -> Slot {
        Slot {
            object: work.object,
            generation: work.generation(),
            reservation_revision: work.permit.reservation_revision.unwrap_or_default(),
            replica: work.replica,
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) use live::HostOutput;

#[derive(Default)]
struct Retained {
    // Cleanup can be retried after native tasks have already been destroyed.
    // Stage once and publish after the full cleanup cut succeeds.
    staging: BTreeMap<Uuid, Vec<MemberOutput>>,
    exits: VecDeque<(Slot, Vec<MemberOutput>)>,
}

impl Retained {
    fn stage(&mut self, permit: Uuid, members: Vec<MemberOutput>) {
        if !members.is_empty() && self.staging.len() < RETAINED_SLOTS {
            self.staging.entry(permit).or_insert(members);
        }
    }

    fn complete(&mut self, slot: Slot, permit: Uuid, exited: bool) {
        let staged = self.staging.remove(&permit);
        if exited {
            if let Some(members) = staged {
                self.exits.retain(|(previous, _)| *previous != slot);
                if self.exits.len() == RETAINED_SLOTS {
                    self.exits.pop_front();
                }
                self.exits.push_back((slot, members));
            }
        }
    }

    fn expire(&mut self, expired: &[Slot]) {
        self.exits.retain(|(slot, _)| !expired.contains(slot));
    }

    fn read(&self, slot: Slot) -> Option<Tail> {
        self.exits
            .iter()
            .find(|(previous, _)| *previous == slot)
            .map(|(_, members)| Tail::Exited {
                members: members.clone(),
            })
    }
}

use crate::node_enrolment::output::RETAINED_SLOTS;

#[derive(Default)]
pub(super) struct Sweep(Option<tokio::time::Instant>);

impl Sweep {
    pub(super) fn retained(
        &mut self,
        now: tokio::time::Instant,
        list: impl FnOnce() -> Vec<Slot>,
    ) -> Vec<Slot> {
        if self.0.is_some_and(|next| now < next) {
            return Vec::new();
        }
        self.0 = Some(now + Duration::from_secs(30));
        list()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canaveral_container::StreamTail;

    #[test]
    fn retained_sweep_runs_once_each_thirty_seconds() {
        let start = tokio::time::Instant::now();
        let mut sweep = Sweep::default();
        let stale = slot(1, 3);
        let list = || vec![stale];
        assert_eq!(sweep.retained(start, list), [stale]);
        assert!(sweep
            .retained(start + Duration::from_millis(29_999), list)
            .is_empty());
        assert_eq!(
            sweep.retained(start + Duration::from_secs(30), list),
            [stale]
        );
        assert!(sweep
            .retained(start + Duration::from_secs(59), list)
            .is_empty());
        assert_eq!(
            sweep.retained(start + Duration::from_secs(60), list),
            [stale]
        );
        let mut retained = Retained::default();
        let other = slot(1, 4);
        retained.exits.extend([(stale, vec![]), (other, vec![])]);
        retained.expire(&[stale]);
        assert!(retained.read(stale).is_none());
        assert!(retained.read(other).is_some());
    }

    fn slot(project: u128, id: u128) -> Slot {
        Slot {
            object: Object {
                collection: Collection::Permanent {
                    project: ProjectScope {
                        organisation_id: Uuid::from_u128(project),
                        project_id: Uuid::from_u128(project + 1),
                    },
                    resource_kind: PermanentKind::Service,
                },
                id: Uuid::from_u128(id),
            },
            generation: 1,
            reservation_revision: 1,
            replica: 0,
        }
    }

    #[test]
    fn confirmed_natural_exit_resolves_to_the_retained_tail() {
        use crate::node_enrolment::output::confirmed_natural_exit_slot;

        let (_, dispatch) = crate::node_enrolment::executor::tests::fixture();
        let work = dispatch.work;
        let committed_slot = Slot {
            object: work.object,
            generation: work.generation(),
            reservation_revision: work.permit.reservation_revision.unwrap(),
            replica: work.replica,
        };
        let permit = Uuid::from_u128(10);
        let mut retained = Retained::default();
        let member = MemberOutput {
            member: "web".into(),
            stdout: StreamTail {
                text: String::new(),
                truncated: false,
            },
            stderr: StreamTail {
                text: "known stderr line\n".into(),
                truncated: false,
            },
        };
        retained.stage(permit, vec![member]);
        assert!(retained.read(committed_slot).is_none());
        // The worker publishes the tail after local cleanup, before it reports
        // the terminal result to control.
        retained.complete(committed_slot, permit, true);

        let mut observation = ReplicaReport {
            permit_id: work.permit.id,
            replica: work.replica,
            generation: work.generation(),
            sequence: 1,
            state: ReplicaState::NotReady,
            exits: 1,
            restarts: 0,
            stop_evidence: None,
        };
        assert!(confirmed_natural_exit_slot(work, std::slice::from_ref(&observation)).is_none());
        observation.state = ReplicaState::Stopped;
        observation.stop_evidence = Some(StopEvidence::AbsenceConfirmed);
        let wrong_permit = ReplicaReport {
            permit_id: work.permit.id + 1,
            ..observation.clone()
        };
        assert!(confirmed_natural_exit_slot(work, &[wrong_permit]).is_none());
        let slot = confirmed_natural_exit_slot(work, &[observation]).expect("confirmed exit slot");
        assert_eq!(slot, committed_slot);
        let Some(Tail::Exited { members }) = retained.read(slot) else {
            panic!("expected retained exit tail");
        };
        assert_eq!(members.len(), 1);
        assert_eq!(members[0].member, "web");
        assert!(members[0].stdout.text.is_empty());
        assert_eq!(members[0].stderr.text, "known stderr line\n");
    }

    #[test]
    fn exit_tail_is_scoped_and_published_only_after_confirmed_cleanup() {
        let mut retained = Retained::default();
        let correct = slot(1, 3);
        let permit = Uuid::from_u128(10);
        let tail = StreamTail {
            text: "known stderr line".into(),
            truncated: false,
        };
        let member = MemberOutput {
            member: "web".into(),
            stdout: tail.clone(),
            stderr: tail,
        };
        retained.stage(permit, vec![member.clone()]);
        assert!(retained.read(correct).is_none());
        retained.complete(correct, permit, false);
        assert!(retained.read(correct).is_none());
        retained.stage(permit, vec![member.clone()]);
        retained.complete(correct, permit, true);
        let Some(Tail::Exited { members }) = retained.read(correct) else {
            panic!("no exit tail");
        };
        assert_eq!(members[0].stderr.text, "known stderr line");
        assert!(retained.read(slot(2, 3)).is_none());
        assert!(retained
            .read(Slot {
                generation: 2,
                ..correct
            })
            .is_none());
        assert!(retained
            .read(Slot {
                replica: 1,
                ..correct
            })
            .is_none());
        assert!(retained
            .read(Slot {
                reservation_revision: 2,
                ..correct
            })
            .is_none());
        for id in 0..RETAINED_SLOTS as u128 {
            let other = slot(1, id + 20);
            retained.stage(Uuid::from_u128(id + 100), vec![member.clone()]);
            retained.complete(other, Uuid::from_u128(id + 100), true);
        }
        assert_eq!(retained.exits.len(), RETAINED_SLOTS);
        assert!(retained.read(correct).is_none());
    }
}
