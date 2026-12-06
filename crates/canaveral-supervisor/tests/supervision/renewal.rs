use super::*;
use canaveral_supervisor::renewal::*;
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
};
const ISSUER: Uuid = Uuid::from_u128(10);

pub(super) struct ScriptedControl {
    key: EcdsaKeyPair,
    roster: Roster,
}

impl ScriptedControl {
    pub(super) fn new() -> Self {
        let random = SystemRandom::new();
        let key = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, &random).unwrap();
        let key = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, key.as_ref(), &random)
            .unwrap();
        let roster = Roster {
            installation: TARGET.installation,
            epoch: PLACEMENT.epoch,
            id: POLICY.roster,
            keys: [(ISSUER, key.public_key().as_ref().to_vec())].into(),
        };
        Self { key, roster }
    }

    fn verify(&self, message: Message) -> Result<VerifiedEnvelope, WireError> {
        let bytes = message.encode().unwrap();
        let signature = self.key.sign(&SystemRandom::new(), &bytes).unwrap();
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
    let text = std::str::from_utf8(&bytes).unwrap();
    assert_eq!(
        Message::decode(
            text.replacen("\"version\":1", "\"version\":2", 1)
                .as_bytes()
        ),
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
    vm.advance(SECOND);
    let earlier = runner.record_request(POLICY, None).unwrap();
    vm.advance(SECOND);
    let later = runner.record_request(POLICY, None).unwrap();
    assert_eq!(
        runner.record_request(POLICY, Some(earlier.request.challenge)),
        Ok(earlier)
    );
    vm.advance(SECOND);
    let latest = control.grant(later, 2);
    let oldest = control.grant(earlier, 2);
    let result = runner.dispatch(Event::Renewal(&latest));
    assert_eq!(result.report.armed.unwrap().due, Instant(10 * SECOND));
    for reply in [oldest, latest] {
        let duplicate = runner.dispatch(Event::Renewal(&reply));
        assert_eq!(
            duplicate.outcome,
            Some(Outcome::Replay(result.report.armed.unwrap()))
        );
        assert_eq!(duplicate.report.armed, result.report.armed);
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
        runner.record_request(POLICY, Some(earlier.request.challenge)),
        Err(Outcome::NoOutstandingRequest)
    );
    assert_eq!(runner.report().armed, result.report.armed);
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
    let heartbeat = runner.record_request(POLICY, None).unwrap();
    let before = runner.report().armed;
    let placement = mint(&mut runner, PLACEMENT, POLICY.duration.0 + SECOND);
    assert_eq!(
        runner.dispatch(Event::Authority(&placement)).outcome,
        Some(Outcome::StartRefused)
    );
    assert_eq!(runner.report().armed, before);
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
        assert_eq!(result.report.armed, before);
    }
    let mut other_epoch = grant(heartbeat, 1);
    other_epoch.heartbeat.execution.placement.epoch += 1;
    assert_eq!(
        control.verify(Message::Grant(other_epoch)),
        Err(WireError::WrongRoster)
    );
    let missing = control
        .verify(Message::Grant(RenewalGrant {
            required_revocation: 5,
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
    assert_eq!(runner.report().armed, before);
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
            runner.record_request(POLICY, None),
            Err(Outcome::StartRefused)
        );
        assert_eq!(runner.allow_reconciler_start(), Err(Outcome::StartRefused));
        launch(&mut runner, POLICY.duration.0);
        let first = runner.record_request(POLICY, None).unwrap();
        for _ in 1..JOURNAL_LIMIT {
            runner.record_request(POLICY, None).unwrap();
        }
        assert_eq!(
            runner.record_request(POLICY, None),
            Err(Outcome::JournalFull)
        );
        assert_eq!(
            runner.record_request(POLICY, Some(first.request.challenge)),
            Ok(first)
        );
        let reply = control.grant(first, 1);
        runner.dispatch(Event::PrepareSleep);
        assert_eq!(
            runner.dispatch(Event::Renewal(&reply)).outcome,
            Some(Outcome::WrongExecution)
        );
        vm.advance(POLICY.duration.0);
        let wake = runner.dispatch(Event::Wake).report;
        assert_eq!(wake.inventory.state, VmState::Stopped);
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
    let saved = store.record.unwrap();
    assert_eq!(
        saved.last_report.unwrap().protected_lease_expired,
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
                vm.advance(SECOND);
                let request = (cut > 0).then(|| runner.record_request(POLICY, None).unwrap());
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
                        runner.dispatch(Event::Wake).report.inventory.state,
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
            let saved = store.record.unwrap();
            if event != "suspend" {
                let serialized = serde_json::to_value(saved).unwrap();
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
    let control = ScriptedControl::new();
    for seed in 1_u64..=24 {
        eprintln!("ordinary renewal seed {seed}");
        let mut random = seed;
        let mut pick = || {
            random = random.wrapping_mul(6364136223846793005).wrapping_add(1);
            random >> 32
        };
        let vm = TestVm::new();
        let mut store = MemoryStore::default();
        let mut runner = binding(
            &vm,
            &mut store,
            origin(8, 1),
            true,
            true,
            Recovery::Provision,
        );
        launch(&mut runner, POLICY.duration.0);
        let mut reference = POLICY.duration.0;
        let mut replies = Vec::new();
        for _ in 0..8 {
            vm.advance((pick() % 3 + 1) * SECOND / 4);
            let host_stamp = vm.now();
            let beat = runner.record_request(POLICY, None).unwrap();
            assert_eq!(beat.request.sent, host_stamp);
            replies.push((host_stamp, control.grant(beat, 1)));
            for _ in 0..2 {
                let (sent, reply) = &replies[pick() as usize % replies.len()];
                // OrdinaryRenewal.Receive and Eligible use the original stamp
                // and max, and reject after either deadline.
                let due = sent.0 + POLICY.duration.0;
                let now = vm.now().0;
                if now < reference && now < due {
                    reference = reference.max(due);
                }
                let result = runner.dispatch(Event::Renewal(reply));
                assert_eq!(
                    result.report.armed.unwrap().due,
                    Instant(reference),
                    "seed {seed}"
                );
            }
        }
        vm.advance(reference - vm.now().0);
        assert_eq!(
            runner.dispatch(Event::Tick).report.inventory.state,
            VmState::Stopped
        );
        assert!(runner.report().protected_lease_expired.is_some());
    }
}

#[test]
fn file_journal_and_term_floor_are_durable_before_exposure() {
    use std::time::Duration;

    let vm = TestVm::new();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("authority");
    let mut store = FileStore::new(path.clone());
    store.provision(first_placement(TARGET)).unwrap();
    let control = ScriptedControl::new();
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
            runner.dispatch(Event::Start).report.inventory.state,
            VmState::Running
        );
        vm.advance(SECOND);
        let heartbeat = runner.record_request(POLICY, None).unwrap();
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
        runner.dispatch(Event::Start).report.inventory.state,
        VmState::Running
    );
    let next = runner.record_request(POLICY, None).unwrap();
    assert_eq!(next.term_floor, 4);
    assert_eq!(
        control.verify(Message::Grant(grant(next, 3))),
        Err(WireError::InvalidTerm)
    );
}
