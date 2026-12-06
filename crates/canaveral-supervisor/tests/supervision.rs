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
    let request = supervisor.record_request().unwrap();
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
    let request = supervisor.record_request().unwrap();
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
    let request = supervisor.record_request().unwrap();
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
        supervisor.record_request().unwrap(),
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
    assert!(supervisor.record_request().is_err());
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
        let vm = TestVm::new();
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
            sent: Instant(0),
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
        launch(&mut supervisor, SECOND);
        let renewal = mint(&mut supervisor, PLACEMENT, 10 * SECOND);
        supervisor.dispatch(Event::Authority(&renewal));
    }));
    assert!(crash.is_err());
    let saved = store.record.unwrap();
    assert_eq!(saved.deadline.unwrap().due, Instant(10 * SECOND));
    assert_eq!(saved.last_report.armed.unwrap().due, Instant(SECOND));
    vm.advance(SECOND + PAD);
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
    assert_eq!(vm.physical().state, VmState::Stopped);
    assert_eq!(
        supervisor.record_request(),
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
            supervisor.record_request().unwrap(),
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
        supervisor.record_request().unwrap(),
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
        supervisor.record_request().unwrap(),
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
    let request = supervisor.record_request().unwrap();
    let grant = VerifiedEnvelope::from_verified(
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
    assert_eq!(store.record, None);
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
        assert_eq!(stopped.report.inventory.state, VmState::Unknown);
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
        supervisor.record_request(),
        Err(Outcome::DurableStateUnavailable)
    );

    let vm = TestVm::new();
    let mut store = MemoryStore {
        fail: true,
        ..MemoryStore::default()
    };
    let mut supervisor = binding(
        &vm,
        &mut store,
        origin(8, 1),
        true,
        true,
        Recovery::Provision,
    );
    supervisor.dispatch(Event::Tick);
    let grant = mint(&mut supervisor, PLACEMENT, 8 * SECOND);
    assert_eq!(
        supervisor.dispatch(Event::Authority(&grant)).outcome,
        Some(Outcome::DurableStateUnavailable)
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
    launch(&mut supervisor, 5 * SECOND);
    let renewal = mint(&mut supervisor, PLACEMENT, 12 * SECOND);
    // The timer changes, but a lost reply gives no proof the renewal took.
    vm.memory.inject(
        Operation::ArmDeadline,
        Injection::After,
        DriverError::OutcomeUnknown(ErrorCode::WatchdogAcknowledgementUnavailable),
    );
    let report = supervisor.dispatch(Event::Authority(&renewal)).report;
    assert_eq!(report.condition, Some(Condition::DriverOperationFailed));
    assert_eq!(vm.physical().state, VmState::Stopped);
    assert_eq!(
        supervisor.dispatch(Event::Authority(&renewal)).outcome,
        Some(Outcome::NoOutstandingRequest)
    );
    assert_eq!(
        supervisor.dispatch(Event::Start).outcome,
        Some(Outcome::StartRefused)
    );
    assert_eq!(
        store.record.unwrap().deadline.unwrap().due,
        Instant(12 * SECOND)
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
