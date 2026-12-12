use super::*;
use std::collections::BTreeSet;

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

// The attachment is generic so the same recovery path can be tested
// without the Linux network adapter.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Cut<A> {
    pub(super) generation: Uuid,
    pub(super) attachment: Option<A>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) network_generation: Option<std::num::NonZeroU64>,
    pub(super) attach_issued: bool,
    pub(super) may_have_started: bool,
    pub(super) start_confirmed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) armed_deadline: Option<ArmedDeadline>,
    #[serde(default)]
    pub(super) natural_exit: Option<(u16, u32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) refusal: Option<String>,
    pub(super) done: bool,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ArmedDeadline {
    pub(super) boot: Uuid,
    pub(super) due: Instant,
}

#[cfg(any(target_os = "linux", test))]
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NaturalExit {
    pub(super) generation: Uuid,
    pub(super) member: u16,
    pub(super) status: u32,
}

#[cfg(any(target_os = "linux", test))]
impl NaturalExit {
    pub(super) fn accumulate(
        prior: Option<(u16, u32)>,
        observed: impl IntoIterator<Item = (u16, u32)>,
    ) -> Option<(u16, u32)> {
        prior
            .into_iter()
            .chain(observed)
            .max_by_key(|&(member, status)| (status, std::cmp::Reverse(member)))
    }

    fn recover(path: &Path, generation: Uuid) -> Option<(u16, u32)> {
        let saved = load::<Self>(path).ok()??;
        (saved.generation == generation).then_some((saved.member, saved.status))
    }

    pub(super) fn persist(
        path: &Path,
        generation: Uuid,
        (member, status): (u16, u32),
    ) -> Result<(), Failure> {
        save(
            path,
            &Self {
                generation,
                member,
                status,
            },
            true,
        )
    }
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
            network_generation: None,
            attach_issued: false,
            may_have_started: false,
            start_confirmed: false,
            armed_deadline: None,
            natural_exit: None,
            refusal: None,
            done: false,
        }
    }

    #[cfg(any(target_os = "linux", test))]
    pub(super) fn recover_exits(
        &mut self,
        path: &Path,
        contained_at: Option<(Uuid, Instant)>,
        observe: impl FnOnce() -> Result<Vec<(u16, u32)>, Failure>,
    ) -> Result<bool, Failure> {
        // The post-containment boot-time sample upper-bounds every natural
        // exit we can recover from the pre-kill cgroup snapshot.
        let observed = match (self.armed_deadline, contained_at) {
            (Some(armed), Some((boot, at))) if armed.boot == boot && at < armed.due => observe()?,
            _ => Vec::new(),
        };
        let saved = NaturalExit::recover(path, self.generation);
        let exit = NaturalExit::accumulate(self.natural_exit, saved.into_iter().chain(observed));
        let changed = self.natural_exit != exit;
        self.natural_exit = exit;
        Ok(changed)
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

    /// The result this execution's end is reported as, and whether control
    /// counts it as an exit: only a natural exit is, which control counts
    /// toward the restart back-off. A proven stop such as containment after
    /// an executor restart is `absent`, and a launch that never started is
    /// `refused`. An unfinished cut reports nothing yet.
    pub(super) fn end_class(&self) -> Option<(&'static str, bool)> {
        if self.natural_exit.is_some() {
            Some(("exited", true))
        } else if self.may_have_started && self.refusal.is_none() {
            Some(("absent", false))
        } else if self.refusal.is_some() {
            Some(("refused", false))
        } else {
            None
        }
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

    #[test]
    fn only_a_natural_exit_is_classified_as_an_exit() {
        let mut cut = Cut::<u8>::new(Uuid::from_u128(1));
        assert_eq!(cut.end_class(), None);
        cut.may_have_started = true;
        assert_eq!(cut.end_class(), Some(("absent", false)));
        cut.natural_exit = Some((0, 143));
        assert_eq!(cut.end_class(), Some(("exited", true)));
        let mut refused = Cut::<u8>::new(Uuid::from_u128(2));
        refused.refusal = Some("host_executor_interrupted_before_start".to_owned());
        assert_eq!(refused.end_class(), Some(("refused", false)));
    }

    #[test]
    fn natural_exit_evidence_is_order_independent_across_supervisor_restart() {
        for (members, expected_status) in [
            ([(0, 0), (1, 0)], 0),
            ([(0, 0), (1, 17)], 17),
            ([(0, 17), (1, 0)], 17),
            ([(0, 23), (1, 17)], 23),
            ([(0, 17), (1, 23)], 23),
            ([(0, 137), (1, 17)], 137),
        ] {
            let expected = members
                .iter()
                .copied()
                .find(|&(_, status)| status == expected_status);
            for [first, second] in [members, [members[1], members[0]]] {
                assert_eq!(NaturalExit::accumulate(None, [first, second]), expected);

                // Only the first status was observed by the old process.
                // The second exits during the outage, before the next
                // process's restart fence, and is verified during recovery.
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("natural-exit.json");
                let generation = Uuid::new_v4();
                let cut_file = dir.path().join("execution.json");
                let mut cut = Cut::<u8>::new(generation);
                cut.may_have_started = true;
                cut.start_confirmed = true;
                let boot = Uuid::new_v4();
                cut.armed_deadline = Some(ArmedDeadline {
                    boot,
                    due: Instant(100),
                });
                save(&cut_file, &cut, false).unwrap();
                NaturalExit::persist(&path, generation, first).unwrap();

                assert_eq!(NaturalExit::recover(&path, Uuid::new_v4()), None);
                let mut recovered = load::<Cut<u8>>(&cut_file).unwrap().unwrap();
                assert!(recovered
                    .recover_exits(&path, None, || Ok(Vec::new()))
                    .unwrap());
                assert_eq!(recovered.natural_exit, Some(first));
                recovered
                    .recover_exits(&path, Some((boot, Instant(99))), || Ok(vec![second]))
                    .unwrap();
                assert_eq!(recovered.natural_exit, expected);
            }
        }
    }

    #[test]
    fn recovery_needs_a_same_boot_cutoff_before_the_armed_deadline() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("natural-exit.json");
        let generation = Uuid::new_v4();
        let boot = Uuid::new_v4();
        NaturalExit::persist(&path, generation, (0, 0)).unwrap();
        for (armed_deadline, at) in [
            (None, Some((boot, Instant(99)))),
            (
                Some(ArmedDeadline {
                    boot,
                    due: Instant(100),
                }),
                None,
            ),
            (
                Some(ArmedDeadline {
                    boot,
                    due: Instant(100),
                }),
                Some((Uuid::new_v4(), Instant(99))),
            ),
            (
                Some(ArmedDeadline {
                    boot,
                    due: Instant(100),
                }),
                Some((boot, Instant(100))),
            ),
            (
                Some(ArmedDeadline {
                    boot,
                    due: Instant(100),
                }),
                Some((boot, Instant(101))),
            ),
        ] {
            let mut cut = Cut::<u8>::new(generation);
            cut.armed_deadline = armed_deadline;
            // None encodes a legacy cut without the field.
            let cut_file = dir.path().join("execution.json");
            save(&cut_file, &cut, true).unwrap();
            let mut cut = load::<Cut<u8>>(&cut_file).unwrap().unwrap();
            assert!(cut
                .recover_exits(&path, at, || panic!("unproven restart exit"))
                .unwrap());
            assert_eq!(cut.natural_exit, Some((0, 0)));
        }
    }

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
