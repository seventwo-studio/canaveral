use super::*;
use std::collections::BTreeSet;

const ACTIVE_EXECUTIONS: usize = 8;

pub(super) fn dispatch_refusal(
    active: usize,
    held: &BTreeSet<Uuid>,
    assignment: Uuid,
) -> Option<&'static str> {
    if active >= ACTIVE_EXECUTIONS {
        Some("host_executor_execution_capacity")
    } else if held.contains(&assignment) {
        Some("host_executor_slot_held")
    } else {
        None
    }
}

// Keep the existing execution cut encoding. The attachment is generic so the
// same recovery path can be tested without the Linux network adapter.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Cut<A> {
    pub(super) generation: Uuid,
    pub(super) attachment: Option<A>,
    pub(super) attach_issued: bool,
    pub(super) may_have_started: bool,
    pub(super) start_confirmed: bool,
    #[serde(default)]
    pub(super) natural_exit: Option<(u16, u32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) refusal: Option<String>,
    pub(super) done: bool,
}

pub(super) enum Effect {
    Attach,
    Start,
}

impl<A: Copy> Cut<A> {
    pub(super) fn new(generation: Uuid) -> Self {
        Self {
            generation,
            attachment: None,
            attach_issued: false,
            may_have_started: false,
            start_confirmed: false,
            natural_exit: None,
            refusal: None,
            done: false,
        }
    }

    pub(super) fn issue<T>(
        &mut self,
        effect: Effect,
        persist: impl FnOnce(&Self) -> Result<(), Failure>,
        dispatch: impl FnOnce() -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        match effect {
            Effect::Attach => self.attach_issued = true,
            Effect::Start => self.may_have_started = true,
        }
        persist(self)?;
        dispatch()
    }

    pub(super) fn clean(&mut self, engine: &mut impl Cleanup<A>) -> Result<(), Failure> {
        if self.may_have_started {
            let need_proof = self.uncertain_start() && self.natural_exit.is_none();
            if engine.fence_tasks(need_proof)? && need_proof {
                let mut proved = self.clone();
                proved.refusal = Some("host_executor_interrupted_before_start".to_owned());
                engine.save_cut(&proved)?;
                *self = proved;
            }
        }
        engine.withdraw_endpoints()?;
        let report = engine.report(self.may_have_started, self.refusal.as_deref());
        if self.attach_issued {
            engine.fence_network()?;
        }
        report?;
        engine.remove_tasks(self.may_have_started)?;
        engine.detach(self.attach_issued, self.attachment)?;
        engine.unpin()?;
        Ok(())
    }

    pub(super) fn uncertain_start(&self) -> bool {
        self.may_have_started && !self.start_confirmed && self.refusal.is_none()
    }
}

pub(super) trait Cleanup<A> {
    /// Request containment and, when needed, read fresh evidence of no release.
    fn fence_tasks(&mut self, need_proof: bool) -> Result<bool, Failure>;
    fn save_cut(&mut self, cut: &Cut<A>) -> Result<(), Failure>;
    fn withdraw_endpoints(&mut self) -> Result<(), Failure>;
    fn report(&mut self, may_have_started: bool, refusal: Option<&str>) -> Result<(), Failure>;
    fn fence_network(&mut self) -> Result<(), Failure>;
    fn remove_tasks(&mut self, may_have_started: bool) -> Result<(), Failure>;
    fn detach(&mut self, attach_issued: bool, attachment: Option<A>) -> Result<(), Failure>;
    fn unpin(&mut self) -> Result<(), Failure>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Fake {
        events: Vec<&'static str>,
        prepared_and_contained: bool,
        fail_at: Option<&'static str>,
    }

    impl Fake {
        fn record(&mut self, event: &'static str) -> Result<(), Failure> {
            self.events.push(event);
            if self.fail_at == Some(event) {
                return Err(local("interrupted cleanup"));
            }
            Ok(())
        }
    }

    impl Cleanup<u8> for Fake {
        fn fence_tasks(&mut self, need_proof: bool) -> Result<bool, Failure> {
            self.record("freeze and kill")?;
            if need_proof {
                self.record("inventory and containment")?;
            }
            Ok(need_proof && self.prepared_and_contained)
        }

        fn save_cut(&mut self, cut: &Cut<u8>) -> Result<(), Failure> {
            assert!(cut.refusal.is_some());
            self.record("sync refusal proof")
        }

        fn withdraw_endpoints(&mut self) -> Result<(), Failure> {
            self.record("withdraw endpoints")
        }

        fn report(&mut self, may_have_started: bool, refusal: Option<&str>) -> Result<(), Failure> {
            self.record(if may_have_started && refusal.is_none() {
                "unknown"
            } else {
                "refused"
            })
        }

        fn fence_network(&mut self) -> Result<(), Failure> {
            self.record("fence attachment")
        }

        fn remove_tasks(&mut self, _: bool) -> Result<(), Failure> {
            self.record("stop")?;
            self.record("destroy")
        }

        fn detach(&mut self, attach_issued: bool, attachment: Option<u8>) -> Result<(), Failure> {
            if attach_issued {
                if attachment.is_none() {
                    self.record("recover attachment")?;
                }
                self.record("detach")?;
            }
            Ok(())
        }

        fn unpin(&mut self) -> Result<(), Failure> {
            self.record("unpin")
        }
    }

    #[test]
    fn attach_and_start_wait_for_their_durable_intent() {
        use std::cell::Cell;

        for (effect, flags) in [
            (Effect::Attach, (true, false)),
            (Effect::Start, (false, true)),
        ] {
            let mut cut = Cut::<u8>::new(Uuid::from_u128(1));
            let recorded = Cell::new((false, false));
            cut.issue(
                effect,
                |cut| {
                    recorded.set((cut.attach_issued, cut.may_have_started));
                    Ok(())
                },
                || {
                    assert_eq!(recorded.get(), flags);
                    Ok(())
                },
            )
            .unwrap();
            assert!(!cut.start_confirmed);
            assert!(cut.attachment.is_none());
        }
        for effect in [Effect::Attach, Effect::Start] {
            let mut cut = Cut::<u8>::new(Uuid::from_u128(1));
            assert!(cut
                .issue(
                    effect,
                    |_| Err(local("simulated flush failure")),
                    || -> Result<(), Failure> { panic!("effect reached without durable intent") },
                )
                .is_err());
        }
    }

    #[test]
    fn crash_cuts_release_only_with_durable_proof_of_no_start() {
        let id = Uuid::from_u128(1);
        for (attach_issued, attachment, may_have_started, start_confirmed, proof, expected) in [
            (
                false,
                None,
                false,
                false,
                false,
                vec!["withdraw endpoints", "refused", "stop", "destroy", "unpin"],
            ),
            (
                true,
                None,
                false,
                false,
                false,
                vec![
                    "withdraw endpoints",
                    "refused",
                    "fence attachment",
                    "stop",
                    "destroy",
                    "recover attachment",
                    "detach",
                    "unpin",
                ],
            ),
            (
                true,
                Some(1),
                false,
                false,
                false,
                vec![
                    "withdraw endpoints",
                    "refused",
                    "fence attachment",
                    "stop",
                    "destroy",
                    "detach",
                    "unpin",
                ],
            ),
            (
                true,
                Some(1),
                true,
                false,
                true,
                vec![
                    "freeze and kill",
                    "inventory and containment",
                    "sync refusal proof",
                    "withdraw endpoints",
                    "refused",
                    "fence attachment",
                    "stop",
                    "destroy",
                    "detach",
                    "unpin",
                ],
            ),
            (
                true,
                Some(1),
                true,
                false,
                false,
                vec![
                    "freeze and kill",
                    "inventory and containment",
                    "withdraw endpoints",
                    "unknown",
                    "fence attachment",
                    "stop",
                    "destroy",
                    "detach",
                    "unpin",
                ],
            ),
            (
                true,
                Some(1),
                true,
                true,
                true,
                vec![
                    "freeze and kill",
                    "withdraw endpoints",
                    "unknown",
                    "fence attachment",
                    "stop",
                    "destroy",
                    "detach",
                    "unpin",
                ],
            ),
        ] {
            let mut cut = Cut {
                attach_issued,
                attachment,
                may_have_started,
                start_confirmed,
                ..Cut::new(id)
            };
            let mut fake = Fake {
                prepared_and_contained: proof,
                ..Fake::default()
            };
            cut.clean(&mut fake).unwrap();
            assert_eq!(fake.events, expected);
            assert_eq!(
                cut.uncertain_start(),
                may_have_started && !start_confirmed && !proof
            );
        }
    }

    #[test]
    fn interrupted_slot_does_not_consume_a_launch_slot_or_hold_another_assignment() {
        let held = Uuid::from_u128(1);
        let other = Uuid::from_u128(2);
        let holds = BTreeSet::from([held]);
        assert_eq!(
            dispatch_refusal(7, &holds, held),
            Some("host_executor_slot_held")
        );
        assert_eq!(dispatch_refusal(7, &holds, other), None);
        assert_eq!(
            dispatch_refusal(8, &holds, other),
            Some("host_executor_execution_capacity")
        );
    }

    #[test]
    fn failed_cleanup_steps_keep_the_cut_retryable_and_never_unpin_early() {
        let cut = Cut {
            attach_issued: true,
            may_have_started: true,
            ..Cut::new(Uuid::from_u128(1))
        };
        for (step, last) in [
            ("freeze and kill", "freeze and kill"),
            ("inventory and containment", "inventory and containment"),
            ("sync refusal proof", "sync refusal proof"),
            ("withdraw endpoints", "withdraw endpoints"),
            ("refused", "fence attachment"),
            ("fence attachment", "fence attachment"),
            ("stop", "stop"),
            ("destroy", "destroy"),
            ("recover attachment", "recover attachment"),
            ("detach", "detach"),
            ("unpin", "unpin"),
        ] {
            let mut interrupted = cut.clone();
            let mut fake = Fake {
                prepared_and_contained: true,
                fail_at: Some(step),
                ..Fake::default()
            };
            assert!(interrupted.clean(&mut fake).is_err());
            assert_eq!(fake.events.last(), Some(&last));
            assert!(!interrupted.done);
            if step == "sync refusal proof" {
                assert!(interrupted.uncertain_start());
                assert!(!fake.events.contains(&"refused"));
            }
            let mut restarted = Fake {
                prepared_and_contained: true,
                ..Fake::default()
            };
            interrupted.clean(&mut restarted).unwrap();
            assert_eq!(restarted.events.first(), Some(&"freeze and kill"));
            assert_eq!(restarted.events.last(), Some(&"unpin"));
        }
    }
}
