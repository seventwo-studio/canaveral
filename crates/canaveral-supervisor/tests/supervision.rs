mod support;

use canaveral_supervisor::*;
use canaveral_vm::testing::{Injection, Operation, RecoveryCut};
use canaveral_vm::{Driver, DriverError, ErrorCode, VmState};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::Ordering::Relaxed;
use support::*;

#[test]
fn uses_registered_send_time_and_refuses_reordered_or_modified_requests() {
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    let mut supervisor = binding(
        &vm,
        &mut store,
        origin(8, 1),
        true,
        true,
        Recovery::Provision,
    );
    supervisor.dispatch(Event::Tick);
    let superseded = mint(&mut supervisor, PLACEMENT, 12 * SECOND);
    vm.advance(SECOND);
    let request = supervisor.record_placement_request().unwrap();
    let grant = envelope(request, PLACEMENT, 12 * SECOND, 4, 4, true);
    let modified = envelope(
        Request {
            sent: Instant(0),
            ..request
        },
        PLACEMENT,
        12 * SECOND,
        4,
        4,
        true,
    );
    vm.advance(2 * SECOND);
    for grant in [&superseded, &modified] {
        assert_eq!(
            supervisor.dispatch(Event::Authority(grant)).outcome,
            Some(Outcome::NoOutstandingRequest)
        );
    }
    let accepted = supervisor.dispatch(Event::Authority(&grant));
    let deadline = accepted.report.authority.unwrap();
    assert_eq!(deadline.sent, Instant(SECOND));
    assert_eq!(deadline.due, Instant(13 * SECOND));
    assert_eq!(
        supervisor.dispatch(Event::Start).report.armed,
        Some(deadline)
    );
    vm.advance(SECOND);
    let replay = supervisor.dispatch(Event::Authority(&grant));
    assert_eq!(replay.outcome, Some(Outcome::Replay(deadline)));
    assert_eq!(replay.report.armed, Some(deadline));
    let old = supervisor.dispatch(Event::Authority(&superseded));
    assert_eq!(old.outcome, Some(Outcome::NoOutstandingRequest));
    assert_eq!(old.report.armed, Some(deadline));
    let request = supervisor.record_placement_request().unwrap();
    let expired = envelope(request, PLACEMENT, SECOND, 4, 4, true);
    vm.advance(SECOND);
    assert_eq!(
        supervisor.dispatch(Event::Authority(&expired)).outcome,
        Some(Outcome::Expired)
    );
    assert_eq!(vm.physical().state, VmState::Stopped);
}

#[test]
fn wake_needs_fresh_authority_and_revocations_and_rejects_all_stale_placement_fields() {
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    let mut supervisor = binding(
        &vm,
        &mut store,
        origin(8, 1),
        true,
        true,
        Recovery::Provision,
    );
    let old = launch(&mut supervisor, 8 * SECOND);
    vm.advance(SECOND);
    let paused = supervisor.dispatch(Event::PrepareSleep).report;
    assert_eq!(paused.inventory.state, VmState::Paused);
    assert_eq!(paused.paused_at, Some(vm.now()));
    assert_eq!(paused.last_execution_by, paused.paused_at);
    vm.advance(SECOND);
    supervisor.dispatch(Event::Wake);
    assert_eq!(
        supervisor.dispatch(Event::Authority(&old)).outcome,
        Some(Outcome::NoOutstandingRequest)
    );
    let stale = [
        Placement {
            epoch: 1,
            ..PLACEMENT
        },
        Placement {
            incarnation: 1,
            ..PLACEMENT
        },
        Placement {
            generation: 1,
            ..PLACEMENT
        },
    ];
    for place in stale {
        let grant = mint(&mut supervisor, place, 12 * SECOND);
        let rejected = supervisor.dispatch(Event::Authority(&grant));
        assert_eq!(rejected.outcome, Some(Outcome::StalePlacement));
        assert_eq!(rejected.report.armed, paused.armed);
        assert_eq!(
            supervisor.dispatch(Event::Start).outcome,
            Some(Outcome::StartRefused)
        );
    }
    let request = supervisor.record_placement_request().unwrap();
    let missing = envelope(request, PLACEMENT, 12 * SECOND, 3, 5, true);
    assert_eq!(
        supervisor.dispatch(Event::Authority(&missing)).outcome,
        Some(Outcome::RevocationsMissing)
    );
    assert_eq!(
        supervisor.dispatch(Event::Start).outcome,
        Some(Outcome::StartRefused)
    );
    assert_eq!(vm.physical().state, VmState::Paused);
    let fresh = envelope(
        supervisor.record_placement_request().unwrap(),
        PLACEMENT,
        12 * SECOND,
        5,
        5,
        true,
    );
    assert!(matches!(
        supervisor.dispatch(Event::Authority(&fresh)).outcome,
        Some(Outcome::Accepted(_))
    ));
    assert_eq!(
        supervisor.dispatch(Event::Start).report.inventory.state,
        VmState::Running
    );
    assert_eq!(supervisor.report().armed, paused.armed);
}

#[test]
fn planned_and_unannounced_overdue_wakes_stay_physically_fenced() {
    for planned in [true, false] {
        let vm = TestVm::new();
        let mut store = MemoryStore::default();
        let mut supervisor = binding(
            &vm,
            &mut store,
            origin(8, 1),
            true,
            true,
            Recovery::Provision,
        );
        let grant = launch(&mut supervisor, 3 * SECOND);
        if planned {
            supervisor.dispatch(Event::PrepareSleep);
        } else {
            // The test platform supplies a wake gate independently of the supervisor.
            vm.interlock_before_wake();
        }
        vm.advance(3 * SECOND + 1);
        assert_eq!(vm.physical().state, VmState::Paused);
        supervisor.dispatch(Event::Wake);
        assert_eq!(vm.physical().state, VmState::Stopped);
        assert!(supervisor
            .dispatch(Event::Authority(&grant))
            .outcome
            .is_some());
        assert_eq!(
            supervisor.dispatch(Event::Start).outcome,
            Some(Outcome::StartRefused)
        );
        assert_eq!(vm.physical().state, VmState::Stopped);
    }
}

#[test]
fn late_pause_escalates_to_force_stop() {
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    let mut supervisor = binding(
        &vm,
        &mut store,
        origin(8, 1),
        true,
        true,
        Recovery::Provision,
    );
    launch(&mut supervisor, 5 * SECOND);
    vm.pause_delay.store(L + 1, Relaxed);
    let report = supervisor.dispatch(Event::PrepareSleep).report;
    assert_eq!(report.condition, Some(Condition::LatePause));
    assert_eq!(report.stop_initiated_at, Some(vm.now()));
    assert_eq!(report.stop_completed, Some(vm.now()));
    assert_eq!(vm.physical().state, VmState::Stopped);
}

#[test]
fn restart_and_reboot_require_new_requests_and_preserve_placement_floors() {
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    let old = {
        let mut supervisor = binding(
            &vm,
            &mut store,
            origin(8, 1),
            true,
            true,
            Recovery::Provision,
        );
        launch(&mut supervisor, 8 * SECOND);
        mint(&mut supervisor, PLACEMENT, 10 * SECOND)
    };
    let restored = store.record.unwrap();
    let mut restarted = binding(
        &vm,
        &mut store,
        origin(8, 2),
        true,
        true,
        Recovery::Restored(&restored),
    );
    assert_eq!(
        restarted.dispatch(Event::Start).outcome,
        Some(Outcome::StartRefused)
    );
    assert_eq!(
        restarted.dispatch(Event::Tick).report.inventory.state,
        VmState::Stopped
    );
    assert_eq!(
        restarted.dispatch(Event::Authority(&old)).outcome,
        Some(Outcome::ForeignOrigin)
    );
    let stale = mint(
        &mut restarted,
        Placement {
            generation: 1,
            ..PLACEMENT
        },
        SECOND,
    );
    assert_eq!(
        restarted.dispatch(Event::Authority(&stale)).outcome,
        Some(Outcome::StalePlacement)
    );

    vm.memory
        .interrupt_recovery(&vm.handle, RecoveryCut::RebootWithRunningGuest);
    let restored = store.record.unwrap();
    let new_boot = TestVm::new();
    let mut rebooted = binding(
        &new_boot,
        &mut store,
        origin(9, 1),
        true,
        true,
        Recovery::Restored(&restored),
    );
    rebooted.dispatch(Event::Tick);
    assert_eq!(
        rebooted.dispatch(Event::Authority(&old)).outcome,
        Some(Outcome::ForeignOrigin)
    );
    assert_eq!(
        rebooted.dispatch(Event::Start).outcome,
        Some(Outcome::StartRefused)
    );
    assert_eq!(new_boot.physical().state, VmState::Stopped);
}

#[test]
fn no_daemon_or_supervisor_progress_is_needed_for_the_independent_watchdog() {
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    {
        let mut supervisor = binding(
            &vm,
            &mut store,
            origin(8, 1),
            true,
            true,
            Recovery::Provision,
        );
        launch(&mut supervisor, SECOND);
        // Keep polling entirely suspended.
        vm.advance(SECOND + PAD - 1);
        assert_eq!(vm.physical().state, VmState::Running);
    }
    // Dropping the binding models process exit. The timer outlives it.
    vm.advance(1);
    assert_eq!(vm.physical().state, VmState::Stopped);
}

#[test]
fn expiry_is_enforced_by_supervisor_if_driver_timer_is_blocked() {
    let vm = TestVm::new();
    vm.timer_blocked.store(true, Relaxed);
    let mut store = MemoryStore::default();
    let mut supervisor = binding(
        &vm,
        &mut store,
        origin(8, 1),
        true,
        true,
        Recovery::Provision,
    );
    launch(&mut supervisor, SECOND);
    let extension = mint(&mut supervisor, PLACEMENT, 10 * SECOND);
    vm.advance(SECOND);
    assert_eq!(vm.physical().state, VmState::Running);
    let report = supervisor.dispatch(Event::Authority(&extension));
    assert_eq!(report.outcome, Some(Outcome::Expired));
    assert_eq!(report.report.stop_completed, Some(Instant(SECOND)));
    assert_eq!(
        supervisor.dispatch(Event::Start).outcome,
        Some(Outcome::StartRefused)
    );
    assert_eq!(vm.physical().state, VmState::Stopped);
}

#[test]
fn hung_stop_and_cross_instance_lock_never_count_as_absence() {
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    let mut supervisor = binding(
        &vm,
        &mut store,
        origin(8, 1),
        true,
        true,
        Recovery::Provision,
    );
    launch(&mut supervisor, SECOND);
    vm.advance(SECOND);
    let timeout = DriverError::OutcomeUnknown(ErrorCode::StopTimedOut);
    vm.memory
        .inject(Operation::ForceStop, Injection::Before, timeout);
    let report = supervisor.dispatch(Event::Tick).report;
    assert_eq!(report.condition, Some(Condition::StopUnconfirmed));
    assert_eq!(report.inventory.state, VmState::Unknown);
    assert_eq!(report.stop_completed, None);
    assert_eq!(vm.physical().state, VmState::Running);

    let busy = DriverError::OutcomeUnknown(ErrorCode::InstanceLockUnavailable);
    vm.memory
        .inject(Operation::Observe, Injection::Before, busy);
    vm.memory
        .inject(Operation::ForceStop, Injection::Before, busy);
    let unconfirmed = supervisor.dispatch(Event::Tick).report;
    assert_eq!(unconfirmed.inventory.state, VmState::Unknown);
    assert_eq!(unconfirmed.stop_completed, None);

    let resolved = supervisor.dispatch(Event::Tick).report;
    assert_eq!(resolved.inventory.state, VmState::Stopped);
    assert_eq!(resolved.stop_completed, Some(vm.now()));
    assert_eq!(vm.physical().state, VmState::Stopped);
}

#[test]
fn missing_helper_is_reported_as_possible_execution() {
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    let mut supervisor = binding(
        &vm,
        &mut store,
        origin(8, 1),
        true,
        true,
        Recovery::Provision,
    );
    launch(&mut supervisor, SECOND);
    vm.helper_gone.store(true, Relaxed);
    let report = supervisor.dispatch(Event::Tick).report;
    assert_eq!(report.condition, Some(Condition::ExitWithoutHaltProof));
    assert_eq!(report.inventory.state, VmState::Unknown);
    assert_eq!(report.stop_completed, None);
    assert_eq!(vm.physical().state, VmState::Running);
    assert!(supervisor.record_placement_request().is_err());
    assert_eq!(
        supervisor.dispatch(Event::Start).outcome,
        Some(Outcome::StartRefused)
    );
    vm.helper_gone.store(false, Relaxed);
    let proven = supervisor.dispatch(Event::Tick).report;
    assert_eq!(proven.inventory.state, VmState::Stopped);
    assert_eq!(proven.stop_completed, Some(vm.now()));
}

#[test]
fn promises_membership_recovery_and_maintenance_leave_the_deadline_unchanged() {
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    let mut supervisor = binding(
        &vm,
        &mut store,
        origin(8, 1),
        true,
        true,
        Recovery::Provision,
    );
    launch(&mut supervisor, SECOND);
    let before = supervisor.report();
    for kind in [
        UnsupportedAuthority::Promise,
        UnsupportedAuthority::Membership,
        UnsupportedAuthority::Recovery,
        UnsupportedAuthority::Maintenance,
    ] {
        let result = supervisor.dispatch(Event::Unsupported(kind));
        assert_eq!(result.outcome, Some(Outcome::NotSupportedYet(kind)));
        assert_eq!(result.report, before);
    }
}

#[test]
fn unprotected_and_single_machine_workloads_are_not_armed_or_stopped() {
    for (protected, has_other_node) in [(true, false), (false, true)] {
        let vm = TestVm::ordinary();
        vm.memory.start(&vm.handle).unwrap();
        let mut store = MemoryStore::default();
        for process in [1, 2] {
            let mut supervisor = binding(
                &vm,
                &mut store,
                origin(8, process),
                protected,
                has_other_node,
                Recovery::Unavailable,
            );
            for event in [Event::Tick, Event::PrepareSleep, Event::Wake, Event::Start] {
                let report = supervisor.dispatch(event);
                assert_eq!(report.outcome, Some(Outcome::Unmanaged));
                assert_eq!(report.report.armed, None);
            }
            vm.advance(100 * SECOND);
            assert_eq!(vm.physical().state, VmState::Running);
        }
        assert_eq!(store.record, None);
    }
}

#[test]
fn durable_request_precedes_arming_and_survives_write_then_crash() {
    // Cut the binding after it actually writes a renewal but before the
    // acknowledgment can produce an Arm command.
    let vm = TestVm::new();
    let mut store = MemoryStore {
        crash_on_request: Some(Request {
            origin: origin(8, 1),
            challenge: 2,
            sent: Instant(SECOND),
        }),
        ..MemoryStore::default()
    };
    let crash = catch_unwind(AssertUnwindSafe(|| {
        let mut supervisor = binding(
            &vm,
            &mut store,
            origin(8, 1),
            true,
            true,
            Recovery::Provision,
        );
        launch(&mut supervisor, renewal_tests::POLICY.duration.0);
        supervisor
            .apply_renewal_configuration(Some(
                renewal_tests::ScriptedControl::new().configuration(),
            ))
            .unwrap();
        vm.advance(SECOND);
        let heartbeat = supervisor.renewal_client().record_request(None).unwrap();
        let reply = renewal_tests::ScriptedControl::new().grant(heartbeat, 1);
        supervisor.dispatch(Event::Renewal(&reply));
    }));
    assert!(crash.is_err());
    let saved = store.record.unwrap();
    assert_eq!(saved.deadline.unwrap().due, Instant(9 * SECOND));
    assert_eq!(
        saved.last_report.unwrap().armed.unwrap().due,
        Instant(8 * SECOND)
    );
    vm.advance(7 * SECOND + PAD);
    assert_eq!(vm.physical().state, VmState::Stopped);
    store.crash_on_request = None;
    let mut restarted = binding(
        &vm,
        &mut store,
        origin(8, 2),
        true,
        true,
        Recovery::Restored(&saved),
    );
    restarted.dispatch(Event::Tick);
    assert_eq!(
        restarted.dispatch(Event::Start).outcome,
        Some(Outcome::StartRefused)
    );
}

#[test]
fn record_roundtrip_detects_torn_older_and_corrupt_state() {
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    {
        let mut supervisor = binding(
            &vm,
            &mut store,
            origin(8, 1),
            true,
            true,
            Recovery::Provision,
        );
        launch(&mut supervisor, 5 * SECOND);
    }
    let record = store.record.unwrap();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("authority");
    let mut file_store = FileStore::new(path.clone());
    assert!(file_store.save(&record).is_err());
    file_store.provision(first_placement(TARGET)).unwrap();
    assert!(file_store.provision(first_placement(TARGET)).is_err());
    file_store.save(&record).unwrap();
    assert_eq!(file_store.load().unwrap(), record);

    let data = std::fs::read(&path).unwrap();
    std::fs::write(directory.path().join("uncommitted"), &data[..20]).unwrap();
    assert_eq!(file_store.load().unwrap(), record);
    std::fs::write(&path, &data[..20]).unwrap();
    assert!(matches!(file_store.load(), Err(RecordError::Malformed)));
    std::fs::write(&path, &data[..data.len() - 3]).unwrap();
    assert!(matches!(file_store.load(), Err(RecordError::Checksum)));
    let mut corrupt = data.clone();
    *corrupt.last_mut().unwrap() ^= 1;
    assert!(matches!(
        Record::decode(&corrupt),
        Err(RecordError::Checksum)
    ));
    let mut old = data;
    old[4] = 0;
    assert!(matches!(
        Record::decode(&old),
        Err(RecordError::UnsupportedVersion(0))
    ));

    let mut supervisor = binding(
        &vm,
        &mut store,
        origin(8, 2),
        true,
        true,
        Recovery::Unavailable,
    );
    supervisor.dispatch(Event::Tick);
    assert_eq!(vm.physical().state, VmState::Running);
    vm.advance(6 * SECOND + PAD);
    assert_eq!(vm.physical().state, VmState::Stopped);
    assert_eq!(
        supervisor.record_placement_request(),
        Err(Outcome::DurableStateUnavailable)
    );
    assert_eq!(
        supervisor.dispatch(Event::Start).outcome,
        Some(Outcome::StartRefused)
    );
}

#[test]
fn admission_and_revocation_watermarks_survive_restart() {
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    {
        let mut supervisor = binding(
            &vm,
            &mut store,
            origin(8, 1),
            true,
            true,
            Recovery::Provision,
        );
        launch(&mut supervisor, 5 * SECOND);
        let denied = envelope(
            supervisor.record_placement_request().unwrap(),
            PLACEMENT,
            8 * SECOND,
            6,
            6,
            false,
        );
        assert_eq!(
            supervisor.dispatch(Event::Authority(&denied)).outcome,
            Some(Outcome::AdmissionNotCurrent)
        );
        assert_eq!(vm.physical().state, VmState::Stopped);
    }
    let record = store.record.unwrap();
    assert!(!record.admitted);
    assert_eq!(record.applied_revocation, 6);
    let mut supervisor = binding(
        &vm,
        &mut store,
        origin(8, 2),
        true,
        true,
        Recovery::Restored(&record),
    );
    supervisor.dispatch(Event::Tick);
    let rollback = envelope(
        supervisor.record_placement_request().unwrap(),
        PLACEMENT,
        8 * SECOND,
        6,
        5,
        true,
    );
    assert_eq!(
        supervisor.dispatch(Event::Authority(&rollback)).outcome,
        Some(Outcome::AdmissionNotCurrent)
    );
    assert_eq!(
        supervisor.dispatch(Event::Start).outcome,
        Some(Outcome::StartRefused)
    );
    let fresh = envelope(
        supervisor.record_placement_request().unwrap(),
        PLACEMENT,
        8 * SECOND,
        7,
        7,
        true,
    );
    assert!(matches!(
        supervisor.dispatch(Event::Authority(&fresh)).outcome,
        Some(Outcome::Accepted(_))
    ));
    assert_eq!(
        supervisor.dispatch(Event::Start).report.inventory.state,
        VmState::Running
    );
}

#[test]
fn authenticated_grant_does_not_replace_applied_placement_evidence() {
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    let mut supervisor = binding(
        &vm,
        &mut store,
        origin(8, 1),
        true,
        true,
        Recovery::Provision,
    );
    supervisor.dispatch(Event::Tick);
    let request = supervisor.record_placement_request().unwrap();
    let grant = PlacementAuthority::from_verified(
        Grant {
            target: TARGET,
            placement: PLACEMENT,
            request,
            duration_ns: SECOND,
        },
        AppliedPlacement {
            target: TARGET,
            placement: Placement {
                generation: 1,
                ..PLACEMENT
            },
        },
        Admission {
            target: TARGET,
            placement: PLACEMENT,
            admitted: true,
            applied_revocation: 4,
            required_revocation: 4,
        },
    );
    assert_eq!(
        supervisor.dispatch(Event::Authority(&grant)).outcome,
        Some(Outcome::InvalidPlacementEvidence)
    );
    assert_eq!(
        supervisor.dispatch(Event::Start).outcome,
        Some(Outcome::StartRefused)
    );
    assert_eq!(vm.physical().state, VmState::Stopped);
    let record = store.record.unwrap();
    assert_eq!(record.request, None);
    assert_eq!(
        record.last_report.unwrap().condition,
        Some(Condition::UnexpectedExecution)
    );
}

#[test]
fn lost_elapsed_time_and_timer_resolution_only_shorten_authority() {
    let mut config = limits();
    config.lost_host_ns = 11;
    config.timer_quantum_ns = 7;
    config.fast_rate_ppm = 1_000_005;
    let timing = Timing::new(config).unwrap();
    let deadline = timing.deadline(Instant(2), 34).unwrap();
    assert_eq!(deadline.due, Instant(21));
    assert_eq!(deadline.initiate_by, Instant(21 + L + 1_000));
    assert_eq!(deadline.complete_by, Instant(21 + L + 1_000 + S));
    assert_eq!(timing.deadline(Instant(2), 11), None);
    assert_eq!(timing.deadline(Instant(u64::MAX - 2), 34), None);
    assert_eq!(timing.deadline(Instant(u64::MAX - 500), 34), None);
    assert_eq!(timing.deadline(Instant(2), 21 * SECOND), None);
    config.fast_rate_ppm = 0;
    assert!(Timing::new(config).is_err());
}

#[test]
fn failed_durable_write_and_unreadable_clock_force_fencing() {
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    {
        let mut supervisor = binding(
            &vm,
            &mut store,
            origin(8, 1),
            true,
            true,
            Recovery::Provision,
        );
        launch(&mut supervisor, 8 * SECOND);
        vm.memory.inject(
            Operation::ContinuousNow,
            Injection::Before,
            DriverError::OutcomeUnknown(ErrorCode::ScriptedFailure),
        );
        let stopped = supervisor.dispatch(Event::Tick);
        assert_eq!(stopped.outcome, Some(Outcome::ClockUncertain));
        assert_eq!(
            stopped.report.emergency_stop,
            Some(EmergencyStopResult::Driver(
                canaveral_vm::StopOutcome::Stopped
            ))
        );
        assert_eq!(stopped.report.stop_completed, None);
        assert_eq!(vm.physical().state, VmState::Stopped);
    }
    let restored = store.record;
    store.fail = true;
    let mut supervisor = binding(
        &vm,
        &mut store,
        origin(8, 2),
        true,
        true,
        Recovery::Restored(restored.as_ref().unwrap()),
    );
    supervisor.dispatch(Event::Tick);
    assert_eq!(
        supervisor.record_placement_request(),
        Err(Outcome::DurableStateUnavailable)
    );

    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    let fail = store.fail_next.clone();
    let mut supervisor = binding(
        &vm,
        &mut store,
        origin(8, 1),
        true,
        true,
        Recovery::Provision,
    );
    launch(&mut supervisor, 8 * SECOND);
    fail.store(true, Relaxed);
    assert_eq!(
        supervisor.record_placement_request(),
        Err(Outcome::DurableStateUnavailable)
    );
    assert_eq!(
        supervisor.report().condition,
        Some(Condition::DurableStateUnavailable)
    );
    assert_eq!(
        supervisor.dispatch(Event::Start).outcome,
        Some(Outcome::StartRefused)
    );
    assert_eq!(vm.physical().state, VmState::Stopped);
}

#[test]
fn arm_with_unknown_ack_fences_and_cannot_replay_into_execution() {
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    let mut supervisor = binding(
        &vm,
        &mut store,
        origin(8, 1),
        true,
        true,
        Recovery::Provision,
    );
    launch(&mut supervisor, renewal_tests::POLICY.duration.0);
    supervisor
        .apply_renewal_configuration(Some(renewal_tests::ScriptedControl::new().configuration()))
        .unwrap();
    vm.advance(SECOND);
    let heartbeat = supervisor.renewal_client().record_request(None).unwrap();
    let renewal = renewal_tests::ScriptedControl::new().grant(heartbeat, 1);
    // The timer changes, but a lost reply gives no proof the renewal took.
    vm.memory.inject(
        Operation::ArmDeadline,
        Injection::After,
        DriverError::OutcomeUnknown(ErrorCode::WatchdogAcknowledgementUnavailable),
    );
    let report = supervisor.dispatch(Event::Renewal(&renewal)).report;
    assert_eq!(report.condition, Some(Condition::DriverOperationFailed));
    assert_eq!(vm.physical().state, VmState::Stopped);
    assert_eq!(
        supervisor.dispatch(Event::Renewal(&renewal)).outcome,
        Some(Outcome::WrongExecution)
    );
    assert_eq!(
        supervisor.dispatch(Event::Start).outcome,
        Some(Outcome::StartRefused)
    );
    assert_eq!(
        store.record.unwrap().deadline.unwrap().due,
        Instant(9 * SECOND)
    );
}

#[test]
fn placement_change_fences_the_old_run_before_new_admission() {
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    let mut supervisor = binding(
        &vm,
        &mut store,
        origin(8, 1),
        true,
        true,
        Recovery::Provision,
    );
    launch(&mut supervisor, 5 * SECOND);
    let old_driver_generation = vm.physical().generation;
    let next = Placement {
        epoch: 3,
        incarnation: 3,
        generation: 3,
    };
    let grant = mint(&mut supervisor, next, 12 * SECOND);
    assert_eq!(
        supervisor.dispatch(Event::Authority(&grant)).outcome,
        Some(Outcome::StartRefused)
    );
    assert_eq!(vm.physical().state, VmState::Stopped);
    assert_eq!(
        supervisor.dispatch(Event::Start).outcome,
        Some(Outcome::StartRefused)
    );
    let fresh = mint(&mut supervisor, next, 12 * SECOND);
    supervisor.dispatch(Event::Authority(&fresh));
    let started = supervisor.dispatch(Event::Start).report;
    assert_eq!(started.inventory.state, VmState::Running);
    assert_ne!(started.inventory.generation, old_driver_generation);
    assert_eq!(started.armed_epoch, Some(next.epoch));
}

#[path = "supervision/sequences.rs"]
mod sequences;

fn first_placement(target: Target) -> FirstPlacement {
    FirstPlacement::from_verified_new_placement(
        AppliedPlacement {
            target,
            placement: PLACEMENT,
        },
        fixture_owner(),
    )
}

#[test]
fn crash_between_send_and_reply_rotates_the_durable_process_counter() {
    let vm = TestVm::new();
    let dir = tempfile::tempdir().unwrap();
    let mut store = FileStore::new(dir.path().join("authority"));
    store.provision(first_placement(TARGET)).unwrap();
    let timeout = std::time::Duration::from_secs(2);
    let same_boot = origin(8, 0).boot;
    let sent = {
        let mut supervisor = open(&vm, &mut store, same_boot, limits(), true, true, timeout);
        supervisor.record_placement_request().unwrap()
    };
    let written = store.load().unwrap();
    assert_eq!(written.outstanding, Some(sent));
    assert_eq!(written.process_counter, 1);
    let fresh = {
        let mut supervisor = open(&vm, &mut store, same_boot, limits(), true, true, timeout);
        let fresh = supervisor.record_placement_request().unwrap();
        assert_eq!((fresh.challenge, fresh.sent), (sent.challenge, sent.sent));
        assert_eq!(fresh.origin.supervisor, 2);
        let old = envelope(sent, PLACEMENT, SECOND, 4, 4, true);
        assert_eq!(
            supervisor.dispatch(Event::Authority(&old)).outcome,
            Some(Outcome::ForeignOrigin)
        );
        assert_eq!(
            supervisor.dispatch(Event::Start).outcome,
            Some(Outcome::StartRefused)
        );
        fresh
    };
    assert_eq!(store.load().unwrap().outstanding, Some(fresh));
}

#[test]
fn file_recovery_fences_on_every_load_failure() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("authority");
    let mut store = FileStore::new(path.clone());
    store.provision(first_placement(TARGET)).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let mut older = bytes.clone();
    older[4] = 1;
    let mut corrupt = bytes.clone();
    *corrupt.last_mut().unwrap() ^= 1;
    let mut foreign = store.load().unwrap();
    foreign.target.host = origin(99, 0).boot;
    let foreign = foreign.encode().unwrap();
    let timeout = std::time::Duration::from_secs(2);
    for contents in [
        Some(older.as_slice()),
        Some(corrupt.as_slice()),
        Some(&bytes[..20]),
        Some(foreign.as_slice()),
        None,
    ] {
        if let Some(contents) = contents {
            std::fs::write(&path, contents).unwrap();
        } else {
            std::fs::remove_file(&path).unwrap();
        }
        let vm = TestVm::new();
        // Simulate recovery of a previously running workload.
        let scoped = vm.memory.scoped(&fixture_owner());
        let run = scoped.start_paused(&vm.handle).unwrap();
        let due = canaveral_vm::ContinuousInstant::from_elapsed(std::time::Duration::from_nanos(
            5 * SECOND,
        ));
        scoped.arm_deadline(&run, due, 1).unwrap();
        scoped.resume(&run).unwrap();
        let mut supervisor = open(
            &vm,
            &mut store,
            origin(8, 0).boot,
            limits(),
            true,
            true,
            timeout,
        );
        assert_eq!(vm.physical().state, VmState::Running);
        assert_eq!(supervisor.report().inventory.state, VmState::Unknown);
        assert_eq!(
            supervisor.report().condition,
            Some(Condition::StopUnconfirmed)
        );
        assert_eq!(
            supervisor.record_placement_request(),
            Err(Outcome::DurableStateUnavailable)
        );
        assert_eq!(
            supervisor.dispatch(Event::Start).outcome,
            Some(Outcome::StartRefused)
        );
        vm.advance(6 * SECOND + PAD);
        assert_eq!(vm.physical().state, VmState::Stopped);
    }
    assert!(matches!(store.provision(first_placement(TARGET)),
        Err(RecordError::Io(error)) if error.kind() == std::io::ErrorKind::AlreadyExists));
    assert!(matches!(store.load(), Err(RecordError::Io(error))
        if error.kind() == std::io::ErrorKind::NotFound));
    assert!(!path.exists());
}

#[test]
fn blocked_driver_times_out_while_the_other_instance_stops() {
    use std::{
        sync::{mpsc, Arc},
        time::Duration,
    };

    let first = TestVm::new();
    let other_id = origin(95, 0).boot;
    let other = TestVm::with_memory(first.memory.clone(), other_id);
    let first_store = MemoryStore {
        record: Some(initial_record(TARGET, PLACEMENT)),
        ..MemoryStore::default()
    };
    let other_target = Target {
        workload: other_id,
        ..TARGET
    };
    let mut other_store = MemoryStore {
        record: Some(initial_record(other_target, PLACEMENT)),
        ..MemoryStore::default()
    };
    let timeout = Duration::from_millis(300);
    let boot = origin(8, 0).boot;
    let (entered, call_started) = mpsc::channel();
    let (release, stay_blocked) = mpsc::channel();
    let (begin, continue_first) = mpsc::channel();
    let (timed, timeout_seen) = mpsc::channel();
    let (reported, first_result) = mpsc::channel();
    let (retry, retry_first) = mpsc::channel();

    let mut independent = open(
        &other,
        &mut other_store,
        boot,
        limits(),
        true,
        true,
        timeout,
    );
    let request = independent.record_placement_request().unwrap();
    let grant = PlacementAuthority::from_verified(
        Grant {
            target: other_target,
            placement: PLACEMENT,
            request,
            duration_ns: SECOND,
        },
        AppliedPlacement {
            target: other_target,
            placement: PLACEMENT,
        },
        Admission {
            target: other_target,
            placement: PLACEMENT,
            admitted: true,
            applied_revocation: 4,
            required_revocation: 4,
        },
    );
    independent.dispatch(Event::Authority(&grant));
    assert_eq!(
        independent.dispatch(Event::Start).report.inventory.state,
        VmState::Running
    );
    let first_vm = first.clone();
    let runner = std::thread::spawn(move || {
        let clock = Arc::new(ManualWait::default());
        let mut first_store = first_store;
        let mut blocked = open_manual(&first_vm, &mut first_store, clock.clone()).unwrap();
        launch(&mut blocked, 8 * SECOND);
        continue_first.recv().unwrap();
        first_vm.helper_gone.store(true, Relaxed);
        *first_vm.block_observe.lock().unwrap() = Some((entered, stay_blocked));
        clock.expire_after(1, call_started);
        let report = blocked.dispatch(Event::Tick);
        timed.send(()).unwrap();
        reported.send(report).unwrap();
        assert_eq!(
            blocked.record_placement_request(),
            Err(Outcome::DriverTimedOut)
        );
        retry_first.recv().unwrap();
        first_vm.helper_gone.store(false, Relaxed);
        blocked.dispatch(Event::Tick).report
    });

    begin.send(()).unwrap();
    timeout_seen.recv_timeout(Duration::from_secs(5)).unwrap();
    // The first worker is still waiting on the channel. The second stops
    // through its own binding before the simulated watchdog fires.
    other.advance(SECOND);
    assert_eq!(
        independent.dispatch(Event::Tick).report.inventory.state,
        VmState::Stopped
    );
    let result = first_result.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(result.outcome, Some(Outcome::DriverTimedOut));
    assert_eq!(result.report.inventory.state, VmState::Unknown);
    assert_eq!(
        result.report.emergency_stop,
        Some(EmergencyStopResult::Driver(
            canaveral_vm::StopOutcome::ExitedUnverified
        ))
    );
    assert_eq!(first.physical().state, VmState::Running);
    release.send(()).unwrap();
    retry.send(()).unwrap();
    let confirmed = runner.join().unwrap();
    assert_eq!(
        confirmed.emergency_stop,
        Some(EmergencyStopResult::Driver(
            canaveral_vm::StopOutcome::Stopped
        ))
    );
    assert_eq!(first.physical().state, VmState::Stopped);
}

#[test]
fn equal_due_reuses_only_the_current_run_and_epoch() {
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    let mut supervisor = binding(
        &vm,
        &mut store,
        origin(8, 1),
        true,
        true,
        Recovery::Provision,
    );
    launch(&mut supervisor, 8 * SECOND);
    let run = vm.physical().generation;
    vm.advance(SECOND);
    let equal = mint(&mut supervisor, PLACEMENT, 7 * SECOND);
    vm.memory.inject(
        Operation::ArmDeadline,
        Injection::Before,
        DriverError::OutcomeUnknown(ErrorCode::ScriptedFailure),
    );
    let reused = supervisor.dispatch(Event::Authority(&equal)).report;
    assert_eq!(reused.armed_generation, run);
    assert_eq!(reused.armed_epoch, Some(PLACEMENT.epoch));
    assert_eq!(reused.inventory.state, VmState::Running);

    let next = Placement {
        epoch: PLACEMENT.epoch + 1,
        ..PLACEMENT
    };
    let replaces = mint(&mut supervisor, next, 7 * SECOND);
    supervisor.dispatch(Event::Authority(&replaces));
    let fresh = mint(&mut supervisor, next, 7 * SECOND);
    supervisor.dispatch(Event::Authority(&fresh));
    // The injected error is still pending. A new run cannot reuse the old arm.
    assert_eq!(
        supervisor.dispatch(Event::Start).report.inventory.state,
        VmState::Stopped
    );
}

#[test]
fn rejects_foreign_and_unusable_grants_and_stops_on_a_shorter_renewal() {
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    let mut supervisor = binding(
        &vm,
        &mut store,
        origin(8, 1),
        true,
        true,
        Recovery::Provision,
    );
    let request = supervisor.record_placement_request().unwrap();
    let foreign = Target {
        host: origin(55, 0).boot,
        ..TARGET
    };
    let grant = PlacementAuthority::from_verified(
        Grant {
            target: foreign,
            placement: PLACEMENT,
            request,
            duration_ns: SECOND,
        },
        AppliedPlacement {
            target: foreign,
            placement: PLACEMENT,
        },
        Admission {
            target: foreign,
            placement: PLACEMENT,
            admitted: true,
            applied_revocation: 4,
            required_revocation: 4,
        },
    );
    assert_eq!(
        supervisor.dispatch(Event::Authority(&grant)).outcome,
        Some(Outcome::WrongTarget)
    );
    let invalid = envelope(request, PLACEMENT, limits().max_duration_ns + 1, 4, 4, true);
    assert_eq!(
        supervisor.dispatch(Event::Authority(&invalid)).outcome,
        Some(Outcome::InvalidDeadline)
    );
    assert_eq!(vm.physical().state, VmState::Stopped);

    launch(&mut supervisor, 8 * SECOND);
    vm.advance(SECOND);
    let shorter = mint(&mut supervisor, PLACEMENT, 3 * SECOND);
    let report = supervisor.dispatch(Event::Authority(&shorter));
    assert_eq!(report.outcome, Some(Outcome::NonForwardDeadline));
    assert_eq!(report.report.armed, None);
    assert_eq!(vm.physical().state, VmState::Stopped);
}

#[test]
fn reports_unannounced_wake_unknown_inventory_and_late_halt_proof() {
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    let mut supervisor = binding(
        &vm,
        &mut store,
        origin(8, 1),
        true,
        true,
        Recovery::Provision,
    );
    launch(&mut supervisor, 8 * SECOND);
    let wake = supervisor.dispatch(Event::Wake).report;
    assert_eq!(wake.condition, Some(Condition::UnannouncedWake));
    assert_eq!(wake.inventory.state, VmState::Stopped);

    launch(&mut supervisor, 8 * SECOND);
    vm.observe_busy.store(true, Relaxed);
    let uncertain = supervisor.dispatch(Event::Tick).report;
    assert_eq!(uncertain.condition, Some(Condition::InventoryUnknown));
    assert_eq!(uncertain.inventory.state, VmState::Stopped);

    vm.timer_blocked.store(true, Relaxed);
    launch(&mut supervisor, SECOND);
    let deadline = supervisor.report().armed.unwrap();
    vm.advance(deadline.complete_by.0 - vm.now().0 + 1);
    assert_eq!(vm.physical().state, VmState::Running);
    let late = supervisor.dispatch(Event::Tick).report;
    assert_eq!(late.condition, Some(Condition::StopBoundUnproven));
    assert_eq!(late.stop_completed, Some(vm.now()));
}

#[test]
fn emergency_reports_driver_error_unknown_generation_and_timeout() {
    use std::{sync::mpsc, time::Duration};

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
    launch(&mut runner, 8 * SECOND);
    let error = DriverError::OutcomeUnknown(ErrorCode::ScriptedFailure);
    vm.memory
        .inject(Operation::ContinuousNow, Injection::Before, error);
    vm.memory
        .inject(Operation::ForceStop, Injection::Before, error);
    let report = runner.dispatch(Event::Tick).report;
    assert_eq!(report.condition, Some(Condition::ClockUncertain));
    assert_eq!(report.inventory.state, VmState::Unknown);
    assert_eq!(
        report.emergency_stop,
        Some(EmergencyStopResult::DriverError(error))
    );
    assert_eq!(vm.physical().state, VmState::Running);
    assert_eq!(
        runner.dispatch(Event::Tick).report.inventory.state,
        VmState::Stopped
    );

    let vm = TestVm::new();
    let mut store = MemoryStore {
        record: Some(initial_record(TARGET, PLACEMENT)),
        ..MemoryStore::default()
    };
    let clock = std::sync::Arc::new(ManualWait::default());
    let mut runner = open_manual(&vm, &mut store, clock.clone()).unwrap();
    let (entered, started) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    *vm.block_observe.lock().unwrap() = Some((entered, blocked));
    vm.memory
        .inject(Operation::ContinuousNow, Injection::Before, error);
    clock.expire_after(1, started);
    let timed_out = runner.dispatch(Event::Tick).report;
    assert_eq!(
        timed_out.emergency_stop,
        Some(EmergencyStopResult::TimedOut)
    );
    assert_eq!(timed_out.inventory.state, VmState::Unknown);
    release.send(()).unwrap();
    let limit = std::time::Instant::now() + Duration::from_secs(5);
    let unresolved = loop {
        let report = runner.dispatch(Event::Tick).report;
        if report.emergency_stop != Some(EmergencyStopResult::TimedOut) {
            break report;
        }
        assert!(
            std::time::Instant::now() < limit,
            "released worker did not report"
        );
    };
    assert_eq!(
        unresolved.emergency_stop,
        Some(EmergencyStopResult::GenerationUnknown)
    );
    assert_eq!(unresolved.stop_completed, None);
}

#[test]
fn restored_authority_cannot_lower_the_receipt_floor() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("authority");
    let mut store = FileStore::new(path.clone());
    store.provision(first_placement(TARGET)).unwrap();
    let older = std::fs::read(&path).unwrap();
    let mut newer = store.load().unwrap();
    newer.placement.epoch = 9;
    newer.placement.incarnation = 9;
    store.save(&newer).unwrap();
    std::fs::write(&path, older).unwrap();
    let vm = TestVm::new();
    let mut binding = open(
        &vm,
        &mut store,
        origin(8, 0).boot,
        limits(),
        true,
        true,
        std::time::Duration::from_secs(2),
    );
    assert_eq!(
        binding.record_placement_request(),
        Err(Outcome::DurableStateUnavailable)
    );
    assert_eq!(
        binding.dispatch(Event::Start).outcome,
        Some(Outcome::StartRefused)
    );
    drop(binding);
    assert!(store.load().is_err());
}

#[test]
fn late_start_requires_fresh_inventory_before_a_definitive_stop() {
    use std::{
        sync::{mpsc, Arc},
        time::Duration,
    };

    let vm = TestVm::new();
    let mut store = MemoryStore {
        record: Some(initial_record(TARGET, PLACEMENT)),
        ..MemoryStore::default()
    };
    let clock = Arc::new(ManualWait::default());
    let mut binding = open_manual(&vm, &mut store, clock.clone()).unwrap();
    launch(&mut binding, SECOND);
    let earlier = vm.physical().generation;
    vm.advance(SECOND);
    binding.dispatch(Event::Tick);
    let grant = mint(&mut binding, PLACEMENT, 8 * SECOND);
    binding.dispatch(Event::Authority(&grant));

    let (entered, started) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    *vm.block_start.lock().unwrap() = Some((entered, blocked));
    clock.expire_after(1, started); // Clock read, then StartPaused.
    let timed_out = binding.dispatch(Event::Start);
    assert_eq!(timed_out.outcome, Some(Outcome::DriverTimedOut));
    assert_eq!(timed_out.report.inventory.state, VmState::Unknown);
    assert_eq!(
        timed_out.report.emergency_stop,
        Some(EmergencyStopResult::MutationPending)
    );
    assert_eq!(vm.physical().generation, earlier);

    let mut replacement = MemoryStore::default();
    assert!(matches!(
        open_manual(&vm, &mut replacement, clock.clone()),
        Err(Outcome::DriverTimedOut)
    ));
    release.send(()).unwrap();
    let end = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let report = binding.dispatch(Event::Tick).report;
        if report.inventory.state == VmState::Stopped {
            assert_ne!(report.inventory.generation, earlier);
            assert_eq!(report.inventory, vm.physical());
            break;
        }
        assert!(
            std::time::Instant::now() < end,
            "late generation was not reconciled"
        );
        std::thread::yield_now();
    }
    assert_eq!(clock.elapsed.load(Relaxed), 300_000_000);
    assert_eq!(
        binding.record_placement_request(),
        Err(Outcome::DriverTimedOut)
    );
}

#[test]
fn abandoned_worker_lease_prevents_replacement_until_it_returns() {
    use std::{
        sync::{mpsc, Arc},
        time::Duration,
    };
    let vm = TestVm::new();
    let mut store = MemoryStore {
        record: Some(initial_record(TARGET, PLACEMENT)),
        ..MemoryStore::default()
    };
    let clock = Arc::new(ManualWait::default());
    let mut binding = open_manual(&vm, &mut store, clock.clone()).unwrap();
    let grant = mint(&mut binding, PLACEMENT, 8 * SECOND);
    binding.dispatch(Event::Authority(&grant));
    let (entered, started) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    *vm.block_start.lock().unwrap() = Some((entered, blocked));
    clock.expire_after(1, started);
    assert_eq!(
        binding.dispatch(Event::Start).outcome,
        Some(Outcome::DriverTimedOut)
    );
    drop(binding);
    assert!(matches!(
        open_manual(&vm, &mut store, clock.clone()),
        Err(Outcome::DriverTimedOut)
    ));
    release.send(()).unwrap();
    let end = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match open_manual(&vm, &mut store, clock.clone()) {
            Ok(recovered) => {
                assert_eq!(recovered.report().inventory.state, VmState::Stopped);
                break;
            }
            Err(Outcome::DriverTimedOut) => {
                assert!(
                    std::time::Instant::now() < end,
                    "worker lease was not released"
                );
                std::thread::yield_now();
            }
            Err(other) => panic!("unexpected recovery outcome {other:?}"),
        }
    }
}

#[test]
fn durable_owner_round_trips_and_legacy_record_cannot_admit() {
    let golden: serde_json::Value =
        serde_json::from_str(include_str!("record-v3-owner.json")).unwrap();
    let record: Record = serde_json::from_value(golden.clone()).unwrap();
    let encoded = record.encode().unwrap();
    assert_eq!(encoded[4], 3);
    let restored = Record::decode(&encoded).unwrap();
    assert_eq!(serde_json::to_value(restored).unwrap(), golden);
    assert!(!format!("{restored:?}").contains("00000000-0000-4000-8000-000000000001"));

    let mut legacy = record;
    legacy.supervisor_token = None;
    legacy.target = TARGET;
    legacy.placement = PLACEMENT;
    let mut legacy_bytes = legacy.encode().unwrap();
    assert_eq!(legacy_bytes[4], 2);
    assert!(Record::decode(&legacy_bytes)
        .unwrap()
        .supervisor_token
        .is_none());
    legacy_bytes[4] = 3;
    assert!(matches!(
        Record::decode(&legacy_bytes),
        Err(RecordError::Malformed)
    ));
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    let mut binding = binding(
        &vm,
        &mut store,
        origin(8, 1),
        true,
        true,
        Recovery::Restored(&legacy),
    );
    assert_eq!(
        binding.record_placement_request(),
        Err(Outcome::DurableStateUnavailable)
    );
    assert_eq!(
        binding.dispatch(Event::Start).outcome,
        Some(Outcome::StartRefused)
    );
    assert_eq!(vm.physical().state, VmState::Stopped);
}

#[test]
fn placement_receipt_commits_the_v3_token_without_storing_it() {
    use canaveral_vm::SupervisorToken;
    use sha2::{Digest, Sha256};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("authority");
    let receipt_path = dir.path().join("authority.placed");
    let mut store = FileStore::new(path.clone());
    store.provision(first_placement(TARGET)).unwrap();
    let mut record = store.load().unwrap();
    assert_eq!(record.supervisor_token, Some(fixture_owner()));
    record.process_counter += 1;
    store.save(&record).unwrap();
    let committed = std::fs::read(&path).unwrap();
    assert_eq!(committed[4], 3);
    let receipt = std::fs::read(&receipt_path).unwrap();
    assert_eq!(receipt.as_slice(), &Sha256::digest(&committed)[..]);

    // Changing only the token still yields a well-formed record and checksum.
    record.supervisor_token = Some(SupervisorToken::issue());
    assert!(matches!(
        store.save(&record),
        Err(RecordError::ReceiptMismatch)
    ));
    assert_eq!(std::fs::read(&path).unwrap(), committed);
    assert_eq!(std::fs::read(&receipt_path).unwrap(), receipt);
    let substituted = record.encode().unwrap();
    assert!(Record::decode(&substituted).is_ok());
    std::fs::write(&path, substituted).unwrap();
    assert!(matches!(store.load(), Err(RecordError::ReceiptMismatch)));
}

#[test]
fn authority_save_crash_points_recover_without_accepting_older_records() {
    use sha2::{Digest, Sha256};

    #[derive(Clone, Copy, PartialEq)]
    enum Receipt {
        Previous,
        Transition,
        Next,
    }

    for (name, receipt, next_written, temporary, replay) in [
        (
            "transition receipt temp synced",
            Receipt::Previous,
            false,
            true,
            false,
        ),
        (
            "transition rename lost",
            Receipt::Previous,
            false,
            false,
            false,
        ),
        (
            "transition rename survives",
            Receipt::Transition,
            false,
            false,
            false,
        ),
        (
            "transition directory synced",
            Receipt::Transition,
            false,
            false,
            false,
        ),
        (
            "record temp synced",
            Receipt::Transition,
            false,
            true,
            false,
        ),
        (
            "record rename lost",
            Receipt::Transition,
            false,
            false,
            false,
        ),
        (
            "record rename survives",
            Receipt::Transition,
            true,
            false,
            false,
        ),
        (
            "record directory synced",
            Receipt::Transition,
            true,
            false,
            false,
        ),
        (
            "narrowing receipt temp synced",
            Receipt::Transition,
            true,
            true,
            false,
        ),
        (
            "narrowing rename lost",
            Receipt::Transition,
            true,
            false,
            false,
        ),
        (
            "narrowing rename survives",
            Receipt::Next,
            true,
            false,
            false,
        ),
        (
            "narrowing directory synced",
            Receipt::Next,
            true,
            false,
            false,
        ),
        (
            "restore predecessor after next record directory sync",
            Receipt::Transition,
            true,
            false,
            true,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("authority");
        let receipt_path = dir.path().join("authority.placed");
        let mut store = FileStore::new(path.clone());
        store.provision(first_placement(TARGET)).unwrap();
        let older = std::fs::read(&path).unwrap();
        let mut previous = store.load().unwrap();
        previous.process_counter = 1;
        store.save(&previous).unwrap();
        let previous_bytes = std::fs::read(&path).unwrap();
        let mut next = previous;
        next.placement = Placement {
            epoch: 9,
            incarnation: 9,
            generation: 9,
        };
        next.required_revocation = 7;
        next.applied_revocation = 7;
        next.admitted = false;
        next.caught_up = true;
        next.process_counter = 4;
        let next_bytes = next.encode().unwrap();
        let old_digest: [u8; 32] = Sha256::digest(&previous_bytes).into();
        let next_digest: [u8; 32] = Sha256::digest(&next_bytes).into();
        let payload = serde_json::to_vec(&serde_json::json!({
            "previous": old_digest,
            "next": next_digest,
            "floor": {
                "placement": next.placement,
                "admitted": next.admitted,
                "required_revocation": next.required_revocation,
                "applied_revocation": next.applied_revocation,
                "process_counter": next.process_counter,
            }
        }))
        .unwrap();
        let mut transition = b"CNVT".to_vec();
        transition.extend_from_slice(&Sha256::digest(&payload));
        transition.extend_from_slice(&payload);

        if temporary {
            let staged = match (receipt, next_written) {
                (Receipt::Previous, _) => transition.as_slice(),
                (Receipt::Transition, false) => next_bytes.as_slice(),
                _ => next_digest.as_slice(),
            };
            std::fs::write(dir.path().join("unpublished-temp"), staged).unwrap();
        }
        let published_receipt = match receipt {
            Receipt::Previous => old_digest.as_slice(),
            Receipt::Transition => transition.as_slice(),
            Receipt::Next => next_digest.as_slice(),
        };
        std::fs::write(&receipt_path, published_receipt).unwrap();
        if next_written {
            std::fs::write(&path, &next_bytes).unwrap();
        }
        std::fs::write(&path, &older).unwrap();
        assert!(
            matches!(store.load(), Err(RecordError::ReceiptMismatch)),
            "{name}"
        );
        if receipt == Receipt::Next {
            std::fs::write(&path, &previous_bytes).unwrap();
            assert!(
                matches!(store.load(), Err(RecordError::ReceiptMismatch)),
                "{name}"
            );
        }
        let published_record = if next_written && !replay {
            &next_bytes
        } else {
            &previous_bytes
        };
        std::fs::write(&path, published_record).unwrap();

        let mut expected = if receipt == Receipt::Previous {
            previous
        } else {
            next
        };
        expected.caught_up = next_written && !replay;
        assert_eq!(store.load().unwrap(), expected, "{name}");
        let vm = TestVm::new();
        let mut binding = open(
            &vm,
            &mut store,
            origin(8, 0).boot,
            limits(),
            true,
            true,
            std::time::Duration::from_secs(2),
        );
        assert_eq!(
            binding.dispatch(Event::Start).outcome,
            Some(Outcome::StartRefused),
            "{name}"
        );
        let mut request = binding.record_placement_request().unwrap();
        assert_eq!(
            request.origin.supervisor,
            expected.process_counter + 1,
            "{name}"
        );
        if expected.placement == next.placement {
            let stale = envelope(request, previous.placement, 3 * SECOND, 8, 8, true);
            assert_eq!(
                binding.dispatch(Event::Authority(&stale)).outcome,
                Some(Outcome::StalePlacement),
                "{name}"
            );
            let denied = envelope(request, next.placement, 3 * SECOND, 7, 7, true);
            assert_eq!(
                binding.dispatch(Event::Authority(&denied)).outcome,
                Some(Outcome::AdmissionNotCurrent),
                "{name}"
            );
            request = binding.record_placement_request().unwrap();
        }
        let fresh = envelope(request, expected.placement, 3 * SECOND, 8, 8, true);
        assert!(
            matches!(
                binding.dispatch(Event::Authority(&fresh)).outcome,
                Some(Outcome::Accepted(_))
            ),
            "{name}"
        );
        assert_eq!(
            binding.dispatch(Event::Start).report.inventory.state,
            VmState::Running,
            "{name}"
        );
        drop(binding);
        assert_eq!(
            store.load().unwrap().placement,
            expected.placement,
            "{name}"
        );
        assert_eq!(std::fs::metadata(receipt_path).unwrap().len(), 32, "{name}");
    }
}

#[test]
fn legacy_empty_receipt_blocks_supervisor_admission() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("authority");
    let mut store = FileStore::new(path.clone());
    let mut record = initial_record(TARGET, PLACEMENT);
    record.supervisor_token = None;
    std::fs::write(&path, record.encode().unwrap()).unwrap();
    std::fs::write(dir.path().join("authority.placed"), []).unwrap();
    assert!(matches!(store.load(), Err(RecordError::ReceiptMismatch)));
    let vm = TestVm::new();
    let mut binding = open(
        &vm,
        &mut store,
        origin(8, 0).boot,
        limits(),
        true,
        true,
        std::time::Duration::from_secs(2),
    );
    assert_eq!(
        binding.record_placement_request(),
        Err(Outcome::DurableStateUnavailable)
    );
    assert_eq!(
        binding.dispatch(Event::Start).outcome,
        Some(Outcome::StartRefused)
    );
}

#[path = "supervision/renewal.rs"]
mod renewal_tests;
