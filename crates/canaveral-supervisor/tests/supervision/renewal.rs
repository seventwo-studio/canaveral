use super::*;
use canaveral_supervisor::renewal::*;
use canaveral_vm::StopOutcome;
use ring::{
    rand::SystemRandom,
    signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_ASN1_SIGNING},
};
use uuid::Uuid;

pub(super) const POLICY: RenewalPolicy = RenewalPolicy {
    roster: LogId {
        term: 1,
        index: 4,
        leader: Uuid::from_u128(10),
    },
    duration: LeaseDuration(8 * SECOND),
    voter_keys_digest: [
        141, 14, 67, 141, 66, 99, 195, 69, 6, 80, 80, 5, 54, 73, 183, 153, 39, 52, 151, 68, 1, 81,
        26, 249, 254, 120, 196, 123, 52, 157, 127, 60,
    ],
};
const ISSUER: Uuid = Uuid::from_u128(10);

pub(super) struct ScriptedControl {
    key: EcdsaKeyPair,
    roster: Roster,
}

impl ScriptedControl {
    pub(super) fn new() -> Self {
        // The P-256 base point and scalar 1 make the wire fixture reproducible.
        let public = [
            4, 107, 23, 209, 242, 225, 44, 66, 71, 248, 188, 230, 229, 99, 164, 64, 242, 119, 3,
            125, 129, 45, 235, 51, 160, 244, 161, 57, 69, 216, 152, 194, 150, 79, 227, 66, 226,
            254, 26, 127, 155, 142, 231, 235, 74, 124, 15, 158, 22, 43, 206, 51, 87, 107, 49, 94,
            206, 203, 182, 64, 104, 55, 191, 81, 245,
        ];
        let mut scalar = [0; 32];
        scalar[31] = 1;
        let key = EcdsaKeyPair::from_private_key_and_public_key(
            &ECDSA_P256_SHA256_ASN1_SIGNING,
            &scalar,
            &public,
            &SystemRandom::new(),
        )
        .unwrap();
        let control = Self::with_key(key);
        assert_eq!(control.roster.policy(POLICY.duration), POLICY);
        control
    }

    fn with_other_key() -> Self {
        let random = SystemRandom::new();
        let key = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &random).unwrap();
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, key.as_ref(), &random)
            .unwrap();
        Self::with_key(key)
    }

    fn with_key(key: EcdsaKeyPair) -> Self {
        let roster = Roster {
            installation: TARGET.installation,
            epoch: PLACEMENT.epoch,
            id: POLICY.roster,
            keys: [(ISSUER, key.public_key().as_ref().to_vec())].into(),
        };
        Self { key, roster }
    }

    pub(super) fn configuration(&self) -> ConfigurationInput<'_> {
        Self::configuration_for(&self.roster)
    }

    pub(super) fn fixture_configuration() -> ConfigurationInput<'static> {
        static ROSTER: std::sync::OnceLock<Roster> = std::sync::OnceLock::new();
        Self::configuration_for(ROSTER.get_or_init(|| Self::new().roster))
    }

    fn configuration_for(roster: &Roster) -> ConfigurationInput<'_> {
        ConfigurationInput {
            roster,
            duration: POLICY.duration,
            authenticated_digest: roster.configuration_digest(POLICY.duration),
        }
    }

    fn verify(&self, message: Message) -> Result<VerifiedEnvelope, WireError> {
        let bytes = message.encode().unwrap();
        let signature = self
            .key
            .sign(&SystemRandom::new(), &Message::signing_bytes(&bytes))
            .unwrap();
        VerifiedEnvelope::verify(&bytes, signature.as_ref(), &self.roster)
    }

    pub(super) fn grant(&self, heartbeat: Heartbeat, term: u64) -> VerifiedEnvelope {
        self.verify(Message::Grant(grant(heartbeat, term))).unwrap()
    }
}

fn grant(heartbeat: Heartbeat, term: u64) -> RenewalGrant {
    RenewalGrant {
        heartbeat,
        issuer: ISSUER,
        renewal: LogId {
            term,
            index: 8,
            leader: ISSUER,
        },
        required_revocation: 4,
    }
}

#[test]
fn signed_envelope_goldens_and_refusals() {
    let heartbeat = Heartbeat {
        execution: Execution {
            target: TARGET,
            placement: PLACEMENT,
            generation: Uuid::from_u128(11),
        },
        request: Request {
            origin: origin(8, 1),
            challenge: 2,
            sent: Instant(6),
        },
        policy: POLICY,
        term_floor: 1,
    };
    let refusal = Refusal {
        heartbeat,
        issuer: ISSUER,
        term: 1,
        reason: RefusalReason::RenewalMembershipChanged,
    };
    let control = ScriptedControl::new();
    for (message, golden) in [
        (
            Message::Request(heartbeat),
            include_bytes!("goldens/heartbeat.json").as_slice(),
        ),
        (
            Message::Grant(grant(heartbeat, 1)),
            include_bytes!("goldens/grant.json").as_slice(),
        ),
        (
            Message::Refusal(refusal),
            include_bytes!("goldens/refusal.json").as_slice(),
        ),
    ] {
        assert_eq!(message.encode().unwrap(), golden);
        assert_eq!(Message::decode(golden), Ok(message));
        let bad = VerifiedEnvelope::verify(golden, &[0; 64], &control.roster);
        assert_eq!(
            bad,
            Err(if message == Message::Request(heartbeat) {
                WireError::UnexpectedRequest
            } else {
                WireError::BadSignature
            })
        );
    }
    for reason in [
        RefusalReason::NotLeader,
        RefusalReason::NotAdmitted,
        RefusalReason::RenewalMembershipChanged,
    ] {
        let reply = Message::Refusal(Refusal { reason, ..refusal });
        assert_eq!(control.verify(reply).unwrap().message(), reply);
    }
    let bytes = Message::Grant(grant(heartbeat, 1)).encode().unwrap();
    assert_eq!(
        Message::signing_bytes(&bytes),
        [b"canaveral/renewal/v1\0".as_slice(), &bytes].concat()
    );
    let raw_signature = control.key.sign(&SystemRandom::new(), &bytes).unwrap();
    assert_eq!(
        VerifiedEnvelope::verify(&bytes, raw_signature.as_ref(), &control.roster),
        Err(WireError::BadSignature)
    );
    let text = std::str::from_utf8(&bytes).unwrap();
    assert_eq!(
        Message::decode(
            text.replacen("\"version\":1", "\"version\":2", 1)
                .as_bytes()
        ),
        Err(WireError::UnsupportedVersion)
    );
    assert_eq!(
        Message::decode(br#"{"version":256,"message":{"kind":"future_schema"}}"#),
        Err(WireError::UnsupportedVersion)
    );
    assert_eq!(
        Message::decode(text.replacen("\"grant\"", "\"promise\"", 1).as_bytes()),
        Err(WireError::Encoding)
    );
    assert_eq!(
        Message::decode(format!(" {text}").as_bytes()),
        Err(WireError::Encoding)
    );
    let stranger = Uuid::from_u128(99);
    assert_eq!(
        control.verify(Message::Grant(RenewalGrant {
            issuer: stranger,
            renewal: LogId {
                term: 1,
                index: 8,
                leader: stranger
            },
            ..grant(heartbeat, 1)
        })),
        Err(WireError::WrongIssuer)
    );
    assert_eq!(
        control.verify(Message::Grant(grant(heartbeat, 0))),
        Err(WireError::InvalidTerm)
    );
    let mut wrong_position = grant(heartbeat, 1);
    wrong_position.renewal.index = POLICY.roster.index;
    assert_eq!(
        control.verify(Message::Grant(wrong_position)),
        Err(WireError::InvalidRenewalPosition)
    );
    let mut wrong = heartbeat;
    wrong.policy.roster.index += 1;
    assert_eq!(
        control.verify(Message::Grant(grant(wrong, 1))),
        Err(WireError::WrongRoster)
    );
}

#[test]
fn configuration_delivery_cannot_create_the_first_pin() {
    let vm = TestVm::new();
    let forged = ScriptedControl::with_other_key();
    let mut store = MemoryStore {
        record: Some(first_placement(TARGET).initial_record()),
        ..MemoryStore::default()
    };
    let mut runner = open(
        &vm,
        &mut store,
        origin(8, 0).boot,
        limits(),
        true,
        true,
        std::time::Duration::from_secs(2),
    );
    launch(&mut runner, POLICY.duration.0);
    vm.advance(SECOND);
    assert_eq!(
        runner.apply_renewal_configuration(Some(forged.configuration())),
        Err(Outcome::WrongRenewalPolicy)
    );
    assert_eq!(
        runner.renewal_client().record_request(None),
        Err(Outcome::WrongRenewalPolicy)
    );
    assert_eq!(runner.report().armed().unwrap().due, Instant(8 * SECOND));
}

#[test]
fn applied_keys_bind_both_verification_and_consumption() {
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    let control = ScriptedControl::new();
    let other = ScriptedControl::with_other_key();
    {
        let mut runner = binding(
            &vm,
            &mut store,
            origin(8, 1),
            true,
            true,
            Recovery::Provision,
        );
        launch(&mut runner, POLICY.duration.0);
        assert_eq!(
            runner.apply_renewal_configuration(Some(ConfigurationInput {
                roster: &other.roster,
                ..control.configuration()
            })),
            Err(Outcome::WrongRenewalPolicy)
        );
        assert_eq!(
            runner.apply_renewal_configuration(Some(ConfigurationInput {
                duration: LeaseDuration(9 * SECOND),
                ..control.configuration()
            })),
            Err(Outcome::WrongRenewalPolicy)
        );
        assert_eq!(
            runner.renewal_client().record_request(None),
            Err(Outcome::WrongRenewalPolicy)
        );
        runner
            .apply_renewal_configuration(Some(control.configuration()))
            .unwrap();
        vm.advance(SECOND);
        let heartbeat = runner.renewal_client().record_request(None).unwrap();
        let prepared = control.grant(heartbeat, 1);
        assert_eq!(
            other.verify(Message::Grant(grant(heartbeat, 1))),
            Err(WireError::WrongRoster)
        );

        let different = other.grant(
            Heartbeat {
                policy: other.roster.policy(POLICY.duration),
                ..heartbeat
            },
            1,
        );
        let before = runner.report().armed();
        assert_eq!(
            runner.dispatch(Event::Renewal(&different)).outcome,
            Some(Outcome::WrongRenewalPolicy)
        );
        runner
            .apply_renewal_configuration(Some(other.configuration()))
            .unwrap();
        assert_eq!(
            runner.dispatch(Event::Renewal(&prepared)).outcome,
            Some(Outcome::WrongRenewalPolicy)
        );
        assert_eq!(runner.report().armed(), before);
        assert_eq!(
            runner.renewal_client().record_request(None),
            Err(Outcome::WrongRenewalPolicy)
        );
    }
    let saved = store.record.clone().unwrap();
    let mut restored = binding(
        &vm,
        &mut store,
        origin(8, 2),
        true,
        true,
        Recovery::Restored(&saved),
    );
    assert_eq!(
        restored.apply_renewal_configuration(Some(control.configuration())),
        Err(Outcome::WrongRenewalPolicy)
    );
}

#[test]
fn expiry_is_published_only_after_durable_evidence_and_keeps_history() {
    use std::sync::atomic::Ordering::Relaxed;
    use std::sync::Arc;
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    let fail_expiry = Arc::clone(&store.fail_expiry);
    let fail_authority = Arc::clone(&store.fail_next);
    let first_execution = {
        let mut runner = binding(
            &vm,
            &mut store,
            origin(8, 1),
            true,
            true,
            Recovery::Provision,
        );
        launch(&mut runner, POLICY.duration.0);
        let execution = runner.report().armed_generation().unwrap();
        fail_expiry.store(true, Relaxed);
        vm.advance(POLICY.duration.0);
        let failed = runner.dispatch(Event::Tick).report;
        assert_eq!(failed.inventory.state(), VmState::Stopped);
        assert_eq!(failed.protected_lease_expired, None);
        assert!(runner.expiry_evidence().unwrap().is_empty());
        execution
    };
    let saved = store.record.clone().unwrap();
    let mut restored = binding(
        &vm,
        &mut store,
        origin(9, 2),
        true,
        true,
        Recovery::Restored(&saved),
    );
    let first = restored.report().protected_lease_expired.unwrap();
    assert_eq!(first.execution, first_execution);
    assert_eq!(first.origin.boot, origin(8, 0).boot);
    assert_eq!(restored.expiry_evidence().unwrap(), [first]);
    launch(&mut restored, POLICY.duration.0);
    vm.advance(POLICY.duration.0);
    fail_authority.store(true, Relaxed);
    let second = restored
        .dispatch(Event::Tick)
        .report
        .protected_lease_expired
        .unwrap();
    assert_ne!(second.execution, first.execution);
    assert_eq!(restored.expiry_evidence().unwrap(), [first, second]);
}

#[test]
fn storage_stall_stops_without_a_working_driver_timer() {
    use std::sync::atomic::Ordering::Relaxed;
    use std::sync::{mpsc, Arc};
    use std::time::Duration;
    for renew in [false, true] {
        let vm = TestVm::new();
        vm.timer_blocked.store(true, Relaxed);
        let mut store = MemoryStore {
            record: Some(initial_record(TARGET, PLACEMENT)),
            ..MemoryStore::default()
        };
        let blocker = Arc::clone(&store.block_save);
        let clock = Arc::new(ManualWait::default());
        let control = ScriptedControl::new();
        std::thread::scope(|scope| {
            let mut runner = open_manual(&vm, &mut store, Arc::clone(&clock)).unwrap();
            launch(&mut runner, POLICY.duration.0);
            runner
                .apply_renewal_configuration(Some(control.configuration()))
                .unwrap();
            vm.advance(SECOND);
            let reply = renew
                .then(|| control.grant(runner.renewal_client().record_request(None).unwrap(), 1));
            let old = runner.report().armed().unwrap();
            let timeout = Duration::from_secs(5);

            // The first save finishes late while the lease is still valid.
            let (entered, saving) = mpsc::channel();
            let (release, stalled) = mpsc::channel();
            let (checked_validity, after_first_poll) = mpsc::channel();
            let mut first = true;
            let vm_clock = vm.clone();
            *clock.blocked_save.lock().unwrap() = Some(Box::new(move |completed, _| {
                if std::mem::take(&mut first) {
                    saving.recv_timeout(timeout).unwrap();
                    vm_clock.advance(L / 2);
                    return false;
                }
                checked_validity.send(()).unwrap();
                completed.recv_timeout(timeout).is_ok()
            }));
            *blocker.lock().unwrap() = Some((entered, stalled));
            let vm_ref = &vm;
            let monitor = scope.spawn(move || {
                let checked = after_first_poll.recv_timeout(timeout);
                let state = vm_ref.physical().state;
                let _ = release.send(());
                checked.unwrap();
                assert_eq!(state, VmState::Running);
            });
            assert!(runner.renewal_client().record_request(None).is_ok());
            monitor.join().unwrap();
            assert_eq!(runner.storage_stop_attempts().0, 0);
            assert_eq!(runner.report().armed(), Some(old));

            // Keep the second write blocked until an uncertain stop is retried
            // and proven. The injected clock jumps like a suspend/resume.
            let (entered, saving) = mpsc::channel();
            let (release, stalled) = mpsc::channel();
            let (stop, initiated) = mpsc::channel();
            vm.memory.inject(
                Operation::ForceStop,
                Injection::Before,
                DriverError::OutcomeUnknown(ErrorCode::InstanceLockUnavailable),
            );
            *vm.stop_signal.lock().unwrap() = Some(stop);
            let vm_clock = vm.clone();
            let mut first = true;
            *clock.blocked_save.lock().unwrap() = Some(Box::new(move |_, budget| {
                if std::mem::take(&mut first) {
                    saving.recv_timeout(timeout).unwrap();
                    vm_clock.advance(old.due.0 - vm_clock.now().0);
                } else {
                    vm_clock.advance(budget.as_nanos().try_into().unwrap());
                }
                false
            }));
            *blocker.lock().unwrap() = Some((entered, stalled));
            let monitor = scope.spawn(move || {
                let first = initiated.recv_timeout(timeout);
                let second = initiated.recv_timeout(timeout);
                let state = vm_ref.physical().state;
                *clock.blocked_save.lock().unwrap() = None;
                *vm_ref.stop_signal.lock().unwrap() = None;
                let _ = release.send(());
                assert_eq!(first.unwrap(), old.due);
                assert!(second.unwrap() <= old.initiate_by);
                assert_eq!(state, VmState::Stopped);
            });
            let failure = if let Some(reply) = reply {
                runner.renewal_client().deliver(&reply).outcome.unwrap()
            } else {
                runner.renewal_client().record_request(None).unwrap_err()
            };
            monitor.join().unwrap();
            assert_eq!(failure, Outcome::DurableStateUnavailable);
            let (count, attempts) = runner.storage_stop_attempts();
            assert_eq!(count, 2);
            assert_eq!(
                attempts[0].result,
                Err(DriverError::OutcomeUnknown(
                    ErrorCode::InstanceLockUnavailable
                ))
            );
            assert_eq!(attempts[1].result, Ok(StopOutcome::Stopped));
            assert_eq!(
                runner.dispatch(Event::Start).outcome,
                Some(Outcome::StartRefused)
            );
        });
    }
}

#[test]
fn renewal_retries_and_reordered_grants_follow_send_time_maximum() {
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    let control = ScriptedControl::new();
    let mut runner = binding(
        &vm,
        &mut store,
        origin(8, 1),
        true,
        true,
        Recovery::Provision,
    );
    launch(&mut runner, POLICY.duration.0);
    runner
        .apply_renewal_configuration(Some(control.configuration()))
        .unwrap();
    vm.advance(SECOND);
    let earlier = runner.renewal_client().record_request(None).unwrap();
    vm.advance(SECOND);
    let later = runner.renewal_client().record_request(None).unwrap();
    assert_eq!(
        runner
            .renewal_client()
            .record_request(Some(earlier.request.challenge)),
        Ok(earlier)
    );
    vm.advance(SECOND);
    let latest = control.grant(later, 2);
    let oldest = control.grant(earlier, 2);
    let result = runner.dispatch(Event::Renewal(&latest));
    assert_eq!(result.report.armed().unwrap().due, Instant(10 * SECOND));
    for reply in [oldest, latest] {
        let duplicate = runner.dispatch(Event::Renewal(&reply));
        assert_eq!(
            duplicate.outcome,
            Some(Outcome::Replay(result.report.armed().unwrap()))
        );
        assert_eq!(duplicate.report.armed(), result.report.armed());
    }
    let old_term = control.grant(earlier, 1);
    assert_eq!(
        runner.dispatch(Event::Renewal(&old_term)).outcome,
        Some(Outcome::StaleRenewalTerm)
    );
    vm.advance(6 * SECOND);
    assert_eq!(
        runner.dispatch(Event::Renewal(&oldest)).outcome,
        Some(Outcome::Expired)
    );
    assert_eq!(
        runner
            .renewal_client()
            .record_request(Some(earlier.request.challenge)),
        Err(Outcome::NoOutstandingRequest)
    );
    assert_eq!(runner.report().armed(), result.report.armed());
}

#[test]
fn watermark_only_update_keeps_the_older_arm_request() {
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    let control = ScriptedControl::new();
    let armed = {
        let mut runner = binding(
            &vm,
            &mut store,
            origin(8, 1),
            true,
            true,
            Recovery::Provision,
        );
        launch(&mut runner, POLICY.duration.0);
        runner
            .apply_renewal_configuration(Some(control.configuration()))
            .unwrap();
        let arm = runner.report();
        vm.advance(SECOND);
        let request = runner.record_placement_request().unwrap();
        let update = PlacementAuthority::from_verified_watermarks(
            Grant {
                target: TARGET,
                placement: PLACEMENT,
                request,
                duration_ns: 6 * SECOND,
            },
            AppliedPlacement {
                target: TARGET,
                placement: PLACEMENT,
            },
            Admission {
                target: TARGET,
                placement: PLACEMENT,
                admitted: true,
                required_revocation: 5,
                applied_revocation: 5,
            },
        );
        let result = runner.dispatch(Event::Authority(&update));
        assert_eq!(result.outcome, arm.armed().map(Outcome::Accepted));
        assert_eq!(result.report.armed_request(), arm.armed_request());
        assert_eq!(result.report.armed(), arm.armed());
        assert_eq!(vm.physical().state, VmState::Running);
        arm
    };
    let persisted = store.record.clone().unwrap();
    assert_eq!(persisted.applied_revocation, 5);
    assert_eq!(persisted.required_revocation, 5);
    assert_eq!(persisted.request, armed.armed_request());
    assert_eq!(persisted.deadline, armed.armed());
}

#[test]
fn renewal_checks_execution_admission_and_local_journal() {
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    let control = ScriptedControl::new();
    let mut runner = binding(
        &vm,
        &mut store,
        origin(8, 1),
        true,
        true,
        Recovery::Provision,
    );
    launch(&mut runner, POLICY.duration.0);
    runner
        .apply_renewal_configuration(Some(control.configuration()))
        .unwrap();
    let heartbeat = runner.renewal_client().record_request(None).unwrap();
    let before = runner.report().armed();
    let update = runner.record_placement_request().unwrap();
    let placement = envelope(update, PLACEMENT, POLICY.duration.0 + SECOND, 5, 5, true);
    assert_eq!(
        runner.dispatch(Event::Authority(&placement)).outcome,
        before.map(Outcome::Accepted)
    );
    assert_eq!(runner.report().armed(), before);
    for (wrong, expected) in [
        (
            Heartbeat {
                execution: Execution {
                    generation: Uuid::nil(),
                    ..heartbeat.execution
                },
                ..heartbeat
            },
            Outcome::WrongExecution,
        ),
        (
            Heartbeat {
                execution: Execution {
                    placement: Placement {
                        generation: 1,
                        ..PLACEMENT
                    },
                    ..heartbeat.execution
                },
                ..heartbeat
            },
            Outcome::WrongExecution,
        ),
        (
            Heartbeat {
                execution: Execution {
                    placement: Placement {
                        incarnation: 1,
                        ..PLACEMENT
                    },
                    ..heartbeat.execution
                },
                ..heartbeat
            },
            Outcome::WrongExecution,
        ),
        (
            Heartbeat {
                request: Request {
                    origin: origin(9, 1),
                    ..heartbeat.request
                },
                ..heartbeat
            },
            Outcome::ForeignOrigin,
        ),
        (
            Heartbeat {
                request: Request {
                    sent: Instant(1),
                    ..heartbeat.request
                },
                ..heartbeat
            },
            Outcome::NoOutstandingRequest,
        ),
        (
            Heartbeat {
                request: Request {
                    challenge: 42,
                    ..heartbeat.request
                },
                ..heartbeat
            },
            Outcome::NoOutstandingRequest,
        ),
        (
            Heartbeat {
                policy: RenewalPolicy {
                    duration: LeaseDuration(9 * SECOND),
                    ..POLICY
                },
                ..heartbeat
            },
            Outcome::WrongRenewalPolicy,
        ),
    ] {
        let verified = control.grant(wrong, 1);
        let result = runner.dispatch(Event::Renewal(&verified));
        assert_eq!(result.outcome, Some(expected));
        assert_eq!(result.report.armed(), before);
    }
    let mut other_epoch = grant(heartbeat, 1);
    other_epoch.heartbeat.execution.placement.epoch += 1;
    assert_eq!(
        control.verify(Message::Grant(other_epoch)),
        Err(WireError::WrongRoster)
    );
    let missing = control
        .verify(Message::Grant(RenewalGrant {
            required_revocation: 6,
            ..grant(heartbeat, 1)
        }))
        .unwrap();
    assert_eq!(
        runner.dispatch(Event::Renewal(&missing)).outcome,
        Some(Outcome::RevocationsMissing)
    );
    let refused = control
        .verify(Message::Refusal(Refusal {
            heartbeat,
            issuer: ISSUER,
            term: 1,
            reason: RefusalReason::NotLeader,
        }))
        .unwrap();
    assert_eq!(
        runner.dispatch(Event::Renewal(&refused)).outcome,
        Some(Outcome::RenewalRefused(RefusalReason::NotLeader))
    );
    assert_eq!(runner.report().armed(), before);
    vm.advance(SECOND);
    let heartbeat = runner.renewal_client().record_request(None).unwrap();
    let caught_up = control
        .verify(Message::Grant(RenewalGrant {
            required_revocation: 5,
            ..grant(heartbeat, 1)
        }))
        .unwrap();
    assert_eq!(
        runner
            .dispatch(Event::Renewal(&caught_up))
            .report
            .armed()
            .unwrap()
            .due,
        Instant(POLICY.duration.0 + SECOND)
    );
}

#[test]
fn journal_is_bounded_and_renewal_never_reopens_a_fenced_vm() {
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    let control = ScriptedControl::new();
    let (reply, expiry) = {
        let mut runner = binding(
            &vm,
            &mut store,
            origin(8, 1),
            true,
            true,
            Recovery::Provision,
        );
        assert_eq!(
            runner.renewal_client().record_request(None),
            Err(Outcome::StartRefused)
        );
        assert_eq!(runner.allow_reconciler_start(), Err(Outcome::StartRefused));
        launch(&mut runner, POLICY.duration.0);
        runner
            .apply_renewal_configuration(Some(control.configuration()))
            .unwrap();
        let first = runner.renewal_client().record_request(None).unwrap();
        for _ in 1..JOURNAL_LIMIT {
            runner.renewal_client().record_request(None).unwrap();
        }
        assert_eq!(
            runner.renewal_client().record_request(None),
            Err(Outcome::JournalFull)
        );
        assert_eq!(
            runner
                .renewal_client()
                .record_request(Some(first.request.challenge)),
            Ok(first)
        );
        let reply = control.grant(first, 1);
        runner.dispatch(Event::PrepareSleep);
        assert_eq!(
            runner.dispatch(Event::Renewal(&reply)).outcome,
            Some(Outcome::WrongExecution)
        );
        assert_eq!(
            runner.dispatch(Event::Wake).report.inventory.state(),
            VmState::Paused
        );
        assert_eq!(
            runner.dispatch(Event::Renewal(&reply)).outcome,
            Some(Outcome::WrongExecution)
        );
        assert_eq!(
            runner.dispatch(Event::Start).outcome,
            Some(Outcome::StartRefused)
        );
        assert_eq!(runner.allow_reconciler_start(), Err(Outcome::StartRefused));
        assert_eq!(vm.physical().state, VmState::Paused);
        vm.advance(POLICY.duration.0);
        let wake = runner.dispatch(Event::Tick).report;
        assert_eq!(wake.inventory.state(), VmState::Stopped);
        let expiry = wake.protected_lease_expired.unwrap();
        for _ in 0..3 {
            assert_eq!(
                runner.dispatch(Event::Tick).report.protected_lease_expired,
                Some(expiry)
            );
        }
        assert_eq!(
            runner.dispatch(Event::Renewal(&reply)).outcome,
            Some(Outcome::WrongExecution)
        );
        assert_eq!(
            runner.dispatch(Event::Start).outcome,
            Some(Outcome::StartRefused)
        );
        (reply, expiry)
    };
    let saved = store.record.clone().unwrap();
    assert_eq!(
        saved.last_report.as_ref().unwrap().protected_lease_expired,
        Some(expiry)
    );
    for boot in [8, 9] {
        let mut runner = binding(
            &vm,
            &mut store,
            origin(boot, 2),
            true,
            true,
            Recovery::Restored(&saved),
        );
        assert_eq!(runner.report().protected_lease_expired, Some(expiry));
        assert_eq!(
            runner.dispatch(Event::Renewal(&reply)).outcome,
            Some(Outcome::WrongExecution)
        );
        assert_eq!(
            runner.dispatch(Event::Start).outcome,
            Some(Outcome::StartRefused)
        );
    }
}

#[test]
fn renewal_restarts_and_suspend_at_every_boundary() {
    let control = ScriptedControl::new();
    for cut in 0..=3 {
        for event in ["restart", "reboot", "suspend"] {
            let vm = TestVm::new();
            let mut store = MemoryStore::default();
            let (request, signed) = {
                let mut runner = binding(
                    &vm,
                    &mut store,
                    origin(8, 1),
                    true,
                    true,
                    Recovery::Provision,
                );
                launch(&mut runner, POLICY.duration.0);
                runner
                    .apply_renewal_configuration(Some(control.configuration()))
                    .unwrap();
                vm.advance(SECOND);
                let request =
                    (cut > 0).then(|| runner.renewal_client().record_request(None).unwrap());
                let mut signed = request.filter(|_| cut >= 2).map(|h| control.grant(h, 1));
                if cut == 3 {
                    assert!(matches!(
                        runner
                            .dispatch(Event::Renewal(signed.as_ref().unwrap()))
                            .outcome,
                        Some(Outcome::Accepted(_))
                    ));
                }
                if event == "suspend" {
                    runner.dispatch(Event::PrepareSleep);
                    vm.advance(POLICY.duration.0 + 1);
                    assert_eq!(
                        runner.dispatch(Event::Wake).report.inventory.state(),
                        VmState::Stopped
                    );
                    signed = signed.or_else(|| request.map(|h| control.grant(h, 1)));
                    if let Some(reply) = &signed {
                        assert_eq!(
                            runner.dispatch(Event::Renewal(reply)).outcome,
                            Some(Outcome::WrongExecution)
                        );
                    }
                    assert_eq!(
                        runner.dispatch(Event::Start).outcome,
                        Some(Outcome::StartRefused)
                    );
                }
                (request, signed)
            };
            let saved = store.record.clone().unwrap();
            if event != "suspend" {
                let serialized = serde_json::to_value(&saved).unwrap();
                assert_eq!(serialized.get("renewal_journal").is_some(), cut > 0);
                let boot = if event == "reboot" { 9 } else { 8 };
                let mut restored = binding(
                    &vm,
                    &mut store,
                    origin(boot, 2),
                    true,
                    true,
                    Recovery::Restored(&saved),
                );
                if let Some(reply) = signed.or_else(|| request.map(|h| control.grant(h, 1))) {
                    assert_eq!(
                        restored.dispatch(Event::Renewal(&reply)).outcome,
                        Some(Outcome::WrongExecution)
                    );
                }
                assert_eq!(
                    restored.dispatch(Event::Start).outcome,
                    Some(Outcome::StartRefused)
                );
            }
            assert_eq!(vm.physical().state, VmState::Stopped, "cut {cut}, {event}");
        }
    }
}

#[test]
fn generated_renewal_schedules_match_receive_in_the_model() {
    use std::io::Write;
    use std::time::Duration;

    let seed = match std::env::var("CANAVERAL_RENEWAL_SEED") {
        Ok(value) => value.parse::<u64>().expect("numeric renewal seed"),
        Err(std::env::VarError::NotPresent) => 0xcafe,
        Err(error) => panic!("{error}"),
    };
    writeln!(std::io::stderr().lock(), "ordinary renewal seed {seed}").unwrap();
    let mut random = seed;
    let mut pick = || {
        random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
        random >> 32
    };
    let control = ScriptedControl::new();
    let quantum = SECOND / 8;
    let lost = quantum + 1;
    let timing = TimingLimits {
        lost_host_ns: lost,
        timer_quantum_ns: quantum,
        ..limits()
    };
    let due = |sent: Instant| (sent.0 + POLICY.duration.0 - lost) / quantum * quantum;
    let mut reached = [false; 4]; // request expiry, run expiry, stale term, missing revocations

    for round in 0..24 {
        let vm = TestVm::new();
        let mut store = MemoryStore {
            record: Some(initial_record(TARGET, PLACEMENT)),
            ..MemoryStore::default()
        };
        let mut old = None::<Heartbeat>;
        for process in 0..2 {
            let mut runner = open(
                &vm,
                &mut store,
                origin(8, 0).boot,
                timing,
                true,
                true,
                Duration::from_secs(2),
            );
            let started = vm.now();
            let base = 4 + process;
            let request = runner.record_placement_request().unwrap();
            let placement = envelope(request, PLACEMENT, POLICY.duration.0, base, base, true);
            runner.dispatch(Event::Authority(&placement));
            assert_eq!(
                runner.dispatch(Event::Start).report.inventory.state(),
                VmState::Running
            );
            runner
                .apply_renewal_configuration(Some(control.configuration()))
                .unwrap();
            let first = runner.renewal_client().record_request(None).unwrap();
            let mut reference = due(started);
            let mut term_floor = first.term_floor;
            let mut revocations = base;
            assert_eq!(runner.report().armed().unwrap().due, Instant(reference));
            if let Some(old) = old {
                // Keep every field current except the authenticated process origin.
                let foreign = Heartbeat {
                    request: Request {
                        origin: old.request.origin,
                        ..first.request
                    },
                    ..first
                };
                assert_eq!(
                    runner
                        .dispatch(Event::Renewal(&control.grant(foreign, term_floor.max(1))))
                        .outcome,
                    Some(Outcome::ForeignOrigin)
                );
            }
            old = Some(first);

            let mut sent = vec![first];
            for index in 0..28 {
                if index == 0 {
                    vm.advance(4 * SECOND);
                } else if index == 27 {
                    vm.advance(reference - vm.now().0);
                } else {
                    vm.advance(quantum * (2 + pick() % 3));
                }
                let now = vm.now().0;
                let (heartbeat, term, required) = match index {
                    0 => (
                        runner.renewal_client().record_request(None).unwrap(),
                        term_floor.max(1) + 1,
                        base,
                    ),
                    1 => (first, term_floor - 1, base),
                    2 => (first, term_floor + 1, base + 1),
                    _ => {
                        if index == 3 {
                            let request = runner.record_placement_request().unwrap();
                            let update = envelope(
                                request,
                                PLACEMENT,
                                POLICY.duration.0,
                                base + 1,
                                base + 1,
                                true,
                            );
                            assert_eq!(
                                runner
                                    .dispatch(Event::Authority(&update))
                                    .report
                                    .armed()
                                    .unwrap()
                                    .due,
                                Instant(reference)
                            );
                            revocations = base + 1;
                        }
                        if now < reference && index < 12 {
                            sent.push(runner.renewal_client().record_request(None).unwrap());
                        }
                        if now >= due(first.request.sent) && now < reference && !reached[0] {
                            (first, term_floor + 1, base)
                        } else {
                            (
                                sent[pick() as usize % sent.len()],
                                term_floor.max(1) + pick() % 2,
                                base + pick() % 2,
                            )
                        }
                    }
                };
                let expected = if now >= reference {
                    reached[1] = true;
                    Some(Outcome::Expired)
                } else if term < term_floor {
                    reached[2] = true;
                    Some(Outcome::StaleRenewalTerm)
                } else if now >= due(heartbeat.request.sent) {
                    reached[0] = true;
                    Some(Outcome::Expired)
                } else if required > revocations {
                    reached[3] = true;
                    Some(Outcome::RevocationsMissing)
                } else {
                    term_floor = term;
                    reference = reference.max(due(heartbeat.request.sent));
                    None
                };
                let reply = control
                    .verify(Message::Grant(RenewalGrant {
                        required_revocation: required,
                        ..grant(heartbeat, term)
                    }))
                    .unwrap();
                let result = runner.dispatch(Event::Renewal(&reply));
                let at = (seed, round, process, index);
                if let Some(expected) = expected {
                    assert_eq!(result.outcome, Some(expected), "{at:?}");
                }
                if now >= reference {
                    assert_eq!(result.report.inventory.state(), VmState::Stopped, "{at:?}");
                    assert!(result.report.protected_lease_expired.is_some(), "{at:?}");
                    break;
                }
                assert_eq!(result.report.inventory.state(), VmState::Running, "{at:?}");
                assert_eq!(
                    result.report.armed().unwrap().due,
                    Instant(reference),
                    "{at:?}"
                );
                // Some restarts cut a live, renewed execution rather than a stopped one.
                if process == 0 && round % 2 == 0 && index == 3 {
                    break;
                }
            }
        }
    }
    assert!(
        reached.into_iter().all(|branch| branch),
        "oracle branches {reached:?}"
    );
}

#[test]
fn bootstrap_roster_renews_with_a_signed_nonzero_term() {
    let vm = TestVm::new();
    let dir = tempfile::tempdir().unwrap();
    let mut store = FileStore::new(dir.path().join("authority"));
    let mut control = ScriptedControl::new();
    control.roster.id = LogId {
        term: 0,
        index: 0,
        leader: Uuid::nil(),
    };
    store
        .provision(
            first_placement(TARGET)
                .with_renewal_configuration(control.configuration())
                .unwrap(),
        )
        .unwrap();
    let mut runner = open(
        &vm,
        &mut store,
        origin(8, 0).boot,
        limits(),
        true,
        true,
        std::time::Duration::from_secs(2),
    );
    launch(&mut runner, POLICY.duration.0);
    runner
        .apply_renewal_configuration(Some(control.configuration()))
        .unwrap();
    let initial_due = runner.report().armed().unwrap().due;
    vm.advance(SECOND);
    let request = runner.renewal_client().record_request(None).unwrap();
    assert_eq!(request.policy.roster, control.roster.id);
    assert_eq!(
        control.verify(Message::Grant(grant(request, 0))),
        Err(WireError::InvalidTerm)
    );
    let renewed = runner.dispatch(Event::Renewal(&control.grant(request, 1)));
    assert_eq!(
        renewed.report.armed().unwrap().due,
        Instant(initial_due.0 + SECOND)
    );
    vm.advance(initial_due.0 - SECOND);
    assert_eq!(
        runner.dispatch(Event::Tick).report.inventory.state(),
        VmState::Running
    );
}

#[test]
fn a_term_zero_roster_past_the_bootstrap_entry_cannot_renew() {
    // Only the bootstrap roster at Raft (term 0, index 0) is unsigned by a term.
    for index in [1, 7] {
        let vm = TestVm::new();
        let dir = tempfile::tempdir().unwrap();
        let mut store = FileStore::new(dir.path().join("authority"));
        let mut control = ScriptedControl::new();
        control.roster.id = LogId {
            term: 0,
            index,
            leader: Uuid::nil(),
        };
        store
            .provision(
                first_placement(TARGET)
                    .with_renewal_configuration(control.configuration())
                    .unwrap(),
            )
            .unwrap();
        let mut runner = open(
            &vm,
            &mut store,
            origin(8, 0).boot,
            limits(),
            true,
            true,
            std::time::Duration::from_secs(2),
        );
        launch(&mut runner, POLICY.duration.0);
        runner
            .apply_renewal_configuration(Some(control.configuration()))
            .unwrap();
        vm.advance(SECOND);
        assert_eq!(
            runner.renewal_client().record_request(None),
            Err(Outcome::WrongRenewalPolicy),
            "index {index}"
        );
    }
}

#[test]
fn file_journal_and_term_floor_are_durable_before_exposure() {
    use std::time::Duration;

    let vm = TestVm::new();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("authority");
    let mut store = FileStore::new(path.clone());
    let control = ScriptedControl::new();
    store
        .provision(
            first_placement(TARGET)
                .with_renewal_configuration(control.configuration())
                .unwrap(),
        )
        .unwrap();
    let prior = {
        let mut runner = open(
            &vm,
            &mut store,
            origin(8, 0).boot,
            limits(),
            true,
            true,
            Duration::from_secs(2),
        );
        let request = runner.record_placement_request().unwrap();
        let placement = envelope(request, PLACEMENT, POLICY.duration.0, 4, 4, true);
        runner.dispatch(Event::Authority(&placement));
        assert_eq!(
            runner.dispatch(Event::Start).report.inventory.state(),
            VmState::Running
        );
        runner
            .apply_renewal_configuration(Some(control.configuration()))
            .unwrap();
        vm.advance(SECOND);
        let heartbeat = runner.renewal_client().record_request(None).unwrap();
        // Inspect through a separate reader after the challenge is exposed.
        let durable = serde_json::to_value(FileStore::new(path.clone()).load().unwrap()).unwrap();
        assert_eq!(
            durable["renewal_journal"]["entries"][0],
            serde_json::to_value(heartbeat).unwrap()
        );
        let reply = control.grant(heartbeat, 4);
        assert!(matches!(
            runner.dispatch(Event::Renewal(&reply)).outcome,
            Some(Outcome::Accepted(_))
        ));
        reply
    };
    let mut runner = open(
        &vm,
        &mut store,
        origin(8, 0).boot,
        limits(),
        true,
        true,
        Duration::from_secs(2),
    );
    assert_eq!(
        runner.dispatch(Event::Renewal(&prior)).outcome,
        Some(Outcome::WrongExecution)
    );
    let request = runner.record_placement_request().unwrap();
    let placement = envelope(request, PLACEMENT, POLICY.duration.0, 4, 4, true);
    runner.dispatch(Event::Authority(&placement));
    assert_eq!(
        runner.dispatch(Event::Start).report.inventory.state(),
        VmState::Running
    );
    runner
        .apply_renewal_configuration(Some(control.configuration()))
        .unwrap();
    let next = runner.renewal_client().record_request(None).unwrap();
    assert_eq!(next.term_floor, 4);
    assert_eq!(
        control.verify(Message::Grant(grant(next, 3))),
        Err(WireError::InvalidTerm)
    );
}
