mod support;

use canaveral_supervisor::*;
use canaveral_vm::testing::{Injection, Operation, RecoveryCut};
use canaveral_vm::{
    Driver, DriverError, ErrorCode, Observation, RunRef, StopOutcome, SupervisorToken, VmState,
};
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
        supervisor
            .dispatch(Event::Start)
            .report
            .inventory
            .armed()
            .map(|arm| arm.deadline),
        Some(deadline)
    );
    vm.advance(SECOND);
    let replay = supervisor.dispatch(Event::Authority(&grant));
    assert_eq!(replay.outcome, Some(Outcome::Replay(deadline)));
    assert_eq!(
        replay.report.inventory.armed().map(|arm| arm.deadline),
        Some(deadline)
    );
    let old = supervisor.dispatch(Event::Authority(&superseded));
    assert_eq!(old.outcome, Some(Outcome::NoOutstandingRequest));
    assert_eq!(
        old.report.inventory.armed().map(|arm| arm.deadline),
        Some(deadline)
    );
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
    assert_eq!(paused.inventory.state(), VmState::Paused);
    assert_eq!(paused.inventory.paused_at(), Some(vm.now()));
    assert_eq!(paused.inventory.last_execution_by(), None);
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
        assert_eq!(
            rejected.report.inventory.armed().map(|arm| arm.deadline),
            paused.inventory.armed().map(|arm| arm.deadline)
        );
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
        supervisor.dispatch(Event::Start).report.inventory.state(),
        VmState::Running
    );
    assert_eq!(supervisor.report().armed(), paused.armed());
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
    assert_eq!(report.inventory.stop_initiated_at(), Some(vm.now()));
    assert_eq!(report.inventory.stop_completed(), Some(vm.now()));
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
    let survivor = vm.physical();
    assert_eq!(survivor.state, VmState::Running);
    let restored = store.record.clone().unwrap();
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
    // The restarted supervisor itself stops the surviving run of this boot.
    let halted = restarted.dispatch(Event::Tick).report;
    assert_eq!(
        halted.inventory.observation(),
        Observation::new(VmState::Stopped, survivor.generation)
    );
    assert_eq!(halted.inventory.stop_initiated_at(), Some(vm.now()));
    assert_eq!(halted.inventory.stop_completed(), Some(vm.now()));
    assert_eq!(halted.inventory.last_execution_by(), Some(vm.now()));
    assert_eq!(vm.physical(), halted.inventory.observation());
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

    // Run a fresh generation, then reboot the host underneath it. Recovery
    // uses the same fixture, so it must observe that surviving generation.
    let current = launch(&mut restarted, 8 * SECOND);
    drop(restarted);
    let survivor = vm.physical();
    assert_eq!(survivor.state, VmState::Running);
    assert_ne!(survivor.generation, halted.inventory.generation());
    vm.memory
        .interrupt_recovery(&vm.handle, RecoveryCut::RebootWithRunningGuest);
    let restored = store.record.clone().unwrap();
    assert_eq!(
        restored
            .last_report
            .as_ref()
            .unwrap()
            .inventory
            .observation(),
        survivor
    );
    vm.advance(SECOND);
    let mut rebooted = binding(
        &vm,
        &mut store,
        origin(9, 1),
        true,
        true,
        Recovery::Restored(&restored),
    );
    let recovered = rebooted.report();
    assert_eq!(
        recovered.inventory.observation(),
        Observation::new(VmState::Stopped, survivor.generation)
    );
    assert_eq!(recovered.inventory.stop_completed(), Some(vm.now()));
    assert_eq!(recovered.inventory.last_execution_by(), Some(vm.now()));
    assert_eq!(recovered.inventory.armed().map(|arm| arm.deadline), None);
    assert_eq!(recovered.condition, None);
    for grant in [&old, &current] {
        assert_eq!(
            rebooted.dispatch(Event::Authority(grant)).outcome,
            Some(Outcome::ForeignOrigin)
        );
    }
    assert_eq!(
        rebooted.dispatch(Event::Start).outcome,
        Some(Outcome::StartRefused)
    );
    assert_eq!(
        vm.physical(),
        Observation::new(VmState::Stopped, survivor.generation)
    );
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
    assert_eq!(
        report.report.inventory.stop_completed(),
        Some(Instant(SECOND))
    );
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
    assert_eq!(report.inventory.state(), VmState::Unknown);
    assert_eq!(report.inventory.stop_completed(), None);
    assert_eq!(vm.physical().state, VmState::Running);

    let busy = DriverError::OutcomeUnknown(ErrorCode::InstanceLockUnavailable);
    vm.memory
        .inject(Operation::Observe, Injection::Before, busy);
    vm.memory
        .inject(Operation::ForceStop, Injection::Before, busy);
    let unconfirmed = supervisor.dispatch(Event::Tick).report;
    assert_eq!(unconfirmed.inventory.state(), VmState::Unknown);
    assert_eq!(unconfirmed.inventory.stop_completed(), None);

    let resolved = supervisor.dispatch(Event::Tick).report;
    assert_eq!(resolved.inventory.state(), VmState::Stopped);
    assert_eq!(resolved.inventory.stop_completed(), Some(vm.now()));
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
    assert_eq!(report.inventory.state(), VmState::Unknown);
    assert_eq!(report.inventory.stop_completed(), None);
    assert_eq!(vm.physical().state, VmState::Running);
    assert!(supervisor.record_placement_request().is_err());
    assert_eq!(
        supervisor.dispatch(Event::Start).outcome,
        Some(Outcome::StartRefused)
    );
    vm.helper_gone.store(false, Relaxed);
    let proven = supervisor.dispatch(Event::Tick).report;
    assert_eq!(proven.inventory.state(), VmState::Stopped);
    assert_eq!(proven.inventory.stop_completed(), Some(vm.now()));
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
        // Neither configuration prepares a protected instance.
        let vm = TestVm::legacy();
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
                assert_eq!(
                    report.report.inventory.armed().map(|arm| arm.deadline),
                    None
                );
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
    let saved = store.record.clone().unwrap();
    assert_eq!(saved.deadline.unwrap().due, Instant(9 * SECOND));
    assert_eq!(
        saved
            .last_report
            .as_ref()
            .unwrap()
            .inventory
            .armed()
            .unwrap()
            .deadline
            .due,
        Instant(8 * SECOND)
    );
    vm.advance(7 * SECOND + PAD);
    let survivor = vm.physical();
    assert_eq!(survivor.state, VmState::Stopped);
    assert_eq!(
        survivor.generation,
        saved.last_report.as_ref().unwrap().inventory.generation()
    );
    store.crash_on_request = None;
    let mut restarted = binding(
        &vm,
        &mut store,
        origin(8, 2),
        true,
        true,
        Recovery::Restored(&saved),
    );
    // The watchdog's halt is proven by observing the surviving generation.
    let halted = restarted.dispatch(Event::Tick).report;
    assert_eq!(halted.inventory.observation(), survivor);
    assert_eq!(halted.inventory.stop_completed(), Some(vm.now()));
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
    let record = store.record.clone().unwrap();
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

    // With every copy of the token lost, the protected run refuses the
    // supervisor's stop. Its armed watchdog remains the enforcement layer.
    let mut supervisor = binding(
        &vm,
        &mut store,
        origin(8, 2),
        true,
        true,
        Recovery::Unavailable,
    );
    let stops = vm.stops.load(Relaxed);
    let report = supervisor.dispatch(Event::Tick).report;
    assert!(vm.stops.load(Relaxed) > stops);
    assert_eq!(vm.physical().state, VmState::Running);
    assert_eq!(report.inventory.state(), VmState::Unknown);
    assert_eq!(
        supervisor.record_placement_request(),
        Err(Outcome::DurableStateUnavailable)
    );
    assert_eq!(
        supervisor.dispatch(Event::Start).outcome,
        Some(Outcome::StartRefused)
    );
    vm.advance(5 * SECOND + PAD);
    assert_eq!(vm.physical().state, VmState::Stopped);
    let report = supervisor.dispatch(Event::Tick).report;
    assert_eq!(report.inventory.state(), VmState::Stopped);
    assert_eq!(
        supervisor.record_placement_request(),
        Err(Outcome::DurableStateUnavailable)
    );
}

#[test]
fn restored_older_record_still_yields_the_token_to_stop_a_survivor() {
    let vm = TestVm::new();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("authority");
    let mut store = FileStore::new(path.clone());
    store.provision(first_placement(TARGET)).unwrap();
    let older = std::fs::read(&path).unwrap();
    let timeout = std::time::Duration::from_secs(2);
    {
        let mut supervisor = open(
            &vm,
            &mut store,
            origin(8, 0).boot,
            limits(),
            true,
            true,
            timeout,
        );
        launch(&mut supervisor, 5 * SECOND);
    }
    assert_eq!(vm.physical().state, VmState::Running);
    // A restored older record fails the receipt check but carries the same
    // token, which the binding uses only to contain the run.
    std::fs::write(&path, &older).unwrap();
    assert!(matches!(store.load(), Err(RecordError::ReceiptMismatch)));
    assert_eq!(
        store.containment().unwrap().supervisor_token,
        fixture_owner()
    );
    let mut supervisor = open(
        &vm,
        &mut store,
        origin(8, 0).boot,
        limits(),
        true,
        true,
        timeout,
    );
    supervisor.dispatch(Event::Tick);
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
fn ownership_scopes_every_supervisor_mutation_to_the_provisioned_token() {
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
    let run = RunRef {
        instance: vm.handle.clone(),
        generation: vm.physical().generation.unwrap(),
    };
    // Ordinary handles can no longer start, extend, pause or stop the run.
    let required = DriverError::Refused(ErrorCode::SupervisorTokenRequired);
    let later = vm
        .memory
        .continuous_now()
        .unwrap()
        .checked_add(std::time::Duration::from_secs(60))
        .unwrap();
    assert_eq!(vm.memory.start(&vm.handle), Err(required));
    assert_eq!(
        vm.memory.arm_deadline(&run, later, PLACEMENT.epoch),
        Err(required)
    );
    assert_eq!(vm.memory.pause(&run), Err(required));
    assert_eq!(vm.memory.force_stop(&run), Err(required));
    assert_eq!(
        vm.memory.observe(&vm.handle).unwrap(),
        Observation::new(VmState::Unknown, Some(run.generation))
    );
    let other = SupervisorToken::issue();
    assert_eq!(
        vm.memory
            .scoped(&other)
            .arm_deadline(&run, later, PLACEMENT.epoch),
        Err(DriverError::Refused(ErrorCode::SupervisorTokenMismatch))
    );
    // The supervisor itself keeps full control through its token.
    assert_eq!(
        supervisor
            .dispatch(Event::PrepareSleep)
            .report
            .inventory
            .state(),
        VmState::Paused
    );
    vm.advance(10 * SECOND);
    assert_eq!(
        supervisor.dispatch(Event::Tick).report.inventory.state(),
        VmState::Stopped
    );
    assert_eq!(
        store.record.as_ref().unwrap().supervisor_token,
        fixture_owner()
    );
}

#[test]
fn a_token_for_a_legacy_instance_falls_back_to_an_ordinary_stop() {
    // An operator reprovisioned the authority record without reprovisioning
    // the instance, which still has no verifier.
    let vm = TestVm::legacy();
    let run = vm.memory.start(&vm.handle).unwrap();
    assert_eq!(
        vm.memory.scoped(&fixture_owner()).force_stop(&run),
        Err(DriverError::Refused(ErrorCode::SupervisorTokenMismatch))
    );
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
    assert_eq!(vm.physical().state, VmState::Stopped);
    // Start goes through the scoped handle, which the legacy instance refuses.
    let grant = mint(&mut supervisor, PLACEMENT, 5 * SECOND);
    assert!(matches!(
        supervisor.dispatch(Event::Authority(&grant)).outcome,
        Some(Outcome::Accepted(_))
    ));
    supervisor.dispatch(Event::Start);
    assert_eq!(vm.physical().state, VmState::Stopped);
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
    let record = store.record.clone().unwrap();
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
        supervisor.dispatch(Event::Start).report.inventory.state(),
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
    let record = store.record.clone().unwrap();
    assert_eq!(record.request, None);
    assert_eq!(
        record.last_report.as_ref().unwrap().condition,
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
        assert_eq!(stopped.report.inventory.stop_completed(), None);
        assert_eq!(vm.physical().state, VmState::Stopped);
    }
    let restored = store.record.clone();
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
fn resume_with_unknown_ack_drops_the_pause_bound() {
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
    vm.advance(SECOND);
    let paused = supervisor.dispatch(Event::PrepareSleep).report;
    let paused_at = paused.inventory.paused_at().unwrap();
    assert_eq!(paused.inventory.last_execution_by(), None);
    supervisor.dispatch(Event::Wake);
    let fresh = mint(&mut supervisor, PLACEMENT, 12 * SECOND);
    assert!(matches!(
        supervisor.dispatch(Event::Authority(&fresh)).outcome,
        Some(Outcome::Accepted(_))
    ));
    vm.advance(SECOND);
    // The guest resumes, but the reply is lost, so the run is uncertain.
    vm.memory.inject(
        Operation::Resume,
        Injection::After,
        DriverError::OutcomeUnknown(ErrorCode::ScriptedFailure),
    );
    let resumed_at = vm.now();
    let report = supervisor.dispatch(Event::Start).report;
    assert_eq!(report.condition, Some(Condition::DriverOperationFailed));
    assert_eq!(report.inventory.paused_at(), None);
    assert_eq!(report.inventory.stop_completed(), Some(resumed_at));
    assert_eq!(report.inventory.last_execution_by(), Some(resumed_at));
    assert!(report.inventory.last_execution_by() > Some(paused_at));
    assert_eq!(
        report.inventory.observation(),
        Observation::new(VmState::Stopped, paused.inventory.generation())
    );
    assert_eq!(vm.physical(), report.inventory.observation());

    // The same holds when the stop that follows also loses its proof.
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
    supervisor.dispatch(Event::PrepareSleep);
    supervisor.dispatch(Event::Wake);
    let fresh = mint(&mut supervisor, PLACEMENT, 12 * SECOND);
    supervisor.dispatch(Event::Authority(&fresh));
    vm.advance(SECOND);
    vm.memory.inject(
        Operation::Resume,
        Injection::After,
        DriverError::OutcomeUnknown(ErrorCode::ScriptedFailure),
    );
    vm.memory.inject(
        Operation::ForceStop,
        Injection::Before,
        DriverError::OutcomeUnknown(ErrorCode::StopTimedOut),
    );
    let report = supervisor.dispatch(Event::Start).report;
    assert_eq!(report.condition, Some(Condition::StopUnconfirmed));
    assert_eq!(report.inventory.state(), VmState::Unknown);
    assert_eq!(report.inventory.paused_at(), None);
    assert_eq!(report.inventory.last_execution_by(), None);
    assert_eq!(report.inventory.stop_completed(), None);
    assert_eq!(vm.physical().state, VmState::Running);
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
        store.record.clone().unwrap().deadline.unwrap().due,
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
    assert_eq!(started.inventory.state(), VmState::Running);
    assert_ne!(started.inventory.generation(), old_driver_generation);
    assert_eq!(
        started.inventory.armed().map(|arm| arm.epoch),
        Some(next.epoch)
    );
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
        // Simulate recovery of a workload that has been running since before
        // ownership enforcement. Its instance accepts an ordinary stop.
        let vm = TestVm::legacy();
        vm.memory.start(&vm.handle).unwrap();
        let mut supervisor = open(
            &vm,
            &mut store,
            origin(8, 0).boot,
            limits(),
            true,
            true,
            timeout,
        );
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
        independent.dispatch(Event::Start).report.inventory.state(),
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
        independent.dispatch(Event::Tick).report.inventory.state(),
        VmState::Stopped
    );
    let result = first_result.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(result.outcome, Some(Outcome::DriverTimedOut));
    assert_eq!(result.report.inventory.state(), VmState::Unknown);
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
    assert_eq!(
        reused.inventory.armed().and(reused.inventory.generation()),
        run
    );
    assert_eq!(
        reused.inventory.armed().map(|arm| arm.epoch),
        Some(PLACEMENT.epoch)
    );
    assert_eq!(reused.inventory.state(), VmState::Running);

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
        supervisor.dispatch(Event::Start).report.inventory.state(),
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
    assert_eq!(
        report.report.inventory.armed().map(|arm| arm.deadline),
        None
    );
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
    assert_eq!(wake.inventory.state(), VmState::Stopped);

    launch(&mut supervisor, 8 * SECOND);
    vm.observe_busy.store(true, Relaxed);
    let uncertain = supervisor.dispatch(Event::Tick).report;
    assert_eq!(uncertain.condition, Some(Condition::InventoryUnknown));
    assert_eq!(uncertain.inventory.state(), VmState::Stopped);

    vm.timer_blocked.store(true, Relaxed);
    launch(&mut supervisor, SECOND);
    let deadline = supervisor.report().inventory.armed().unwrap().deadline;
    vm.advance(deadline.complete_by.0 - vm.now().0 + 1);
    assert_eq!(vm.physical().state, VmState::Running);
    let late = supervisor.dispatch(Event::Tick).report;
    assert_eq!(late.condition, Some(Condition::StopBoundUnproven));
    assert_eq!(late.inventory.stop_completed(), Some(vm.now()));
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
    assert_eq!(report.inventory.state(), VmState::Unknown);
    assert_eq!(
        report.emergency_stop,
        Some(EmergencyStopResult::DriverError(error))
    );
    assert_eq!(vm.physical().state, VmState::Running);
    assert_eq!(
        runner.dispatch(Event::Tick).report.inventory.state(),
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
    assert_eq!(timed_out.inventory.state(), VmState::Unknown);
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
    assert_eq!(unresolved.inventory.stop_completed(), None);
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
    let expired = binding.dispatch(Event::Tick).report;
    assert_eq!(
        expired.inventory.observation(),
        Observation::new(VmState::Stopped, earlier)
    );
    assert!(expired.inventory.stop_completed().is_some());
    let grant = mint(&mut binding, PLACEMENT, 8 * SECOND);
    binding.dispatch(Event::Authority(&grant));

    let (entered, started) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    *vm.block_start.lock().unwrap() = Some((entered, blocked));
    clock.expire_after(1, started); // Clock read, then StartPaused.
    let timed_out = binding.dispatch(Event::Start);
    assert_eq!(timed_out.outcome, Some(Outcome::DriverTimedOut));
    // The dispatched start left nothing of the earlier run in the report.
    assert_eq!(
        timed_out.report.inventory.observation(),
        Observation::new(VmState::LaunchUnknown, None)
    );
    assert_eq!(
        timed_out.report.inventory.uncertain(),
        Some(Dispatched::Start)
    );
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
        if report.inventory.state() == VmState::Stopped {
            assert_ne!(report.inventory.generation(), earlier);
            assert_eq!(report.inventory.observation(), vm.physical());
            assert_eq!(
                report.emergency_stop,
                Some(EmergencyStopResult::Driver(
                    canaveral_vm::StopOutcome::Stopped
                ))
            );
            // The earlier run's halt evidence and sample time do not
            // describe this run, and escalation invents no timestamps.
            assert_eq!(report.inventory.stop_completed(), None);
            assert_eq!(report.inventory.last_execution_by(), None);
            assert_eq!(report.inventory.stop_initiated_at(), None);
            assert_eq!(report.inventory.observed_at(), None);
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
                // Recovery must observe and halt the late run, not an empty slot.
                let report = recovered.report();
                assert!(report.inventory.generation().is_some());
                assert_eq!(report.inventory.state(), VmState::Stopped);
                assert_eq!(report.inventory.observation(), vm.physical());
                assert!(report.inventory.stop_initiated_at().is_some());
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

/// Launch a first run, let the supervisor stop it on expiry and accept fresh
/// authority, so the report holds generation-matched halt proof for it.
fn stop_first_run_and_regrant(
    binding: &mut DriverBinding<'_, TestVm, MemoryStore>,
    vm: &TestVm,
) -> Report {
    launch(binding, SECOND);
    let first = vm.physical().generation;
    vm.advance(SECOND);
    let stopped = binding.dispatch(Event::Tick).report;
    assert_eq!(
        stopped.inventory.observation(),
        Observation::new(VmState::Stopped, first)
    );
    assert!(stopped.inventory.stop_initiated_at().is_some());
    assert!(stopped.inventory.stop_completed().is_some());
    let grant = mint(binding, PLACEMENT, 8 * SECOND);
    assert!(matches!(
        binding.dispatch(Event::Authority(&grant)).outcome,
        Some(Outcome::Accepted(_))
    ));
    // Later evidence must be distinguishable from the first run's.
    vm.advance(SECOND / 10);
    stopped
}

fn durable_inventory(vm: &TestVm) -> Inventory {
    vm.durable
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|record| record.last_report.as_ref())
        .expect("a persisted report")
        .inventory
}

#[test]
fn lost_start_reply_and_failed_observation_still_contain_the_new_run() {
    let vm = TestVm::new();
    let mut store = MemoryStore {
        mirror: Some(vm.durable.clone()),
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
    let first = stop_first_run_and_regrant(&mut supervisor, &vm);
    let first_run = first.inventory.generation();

    vm.start_reply_lost.store(true, Relaxed);
    vm.observe_busy.store(true, Relaxed);
    let lost = supervisor.dispatch(Event::Start).report;
    let second = vm.physical();
    assert_eq!(second.state, VmState::Paused);
    assert_ne!(second.generation, first_run);
    // Neither the live report nor the durable one may claim the first run's
    // halt while a run the supervisor cannot name exists.
    for inventory in [lost.inventory, durable_inventory(&vm)] {
        assert_eq!(
            inventory.observation(),
            Observation::new(VmState::LaunchUnknown, None)
        );
        assert_eq!(inventory.stop_completed(), None);
        assert_eq!(inventory.last_execution_by(), None);
    }
    assert_eq!(lost.condition, Some(Condition::InventoryUnknown));
    assert_eq!(
        supervisor.record_placement_request(),
        Err(Outcome::StartRefused)
    );
    assert_eq!(
        supervisor.dispatch(Event::Start).outcome,
        Some(Outcome::StartRefused)
    );

    // The next tick names the run and stops it.
    let contained = supervisor.dispatch(Event::Tick).report;
    assert_eq!(vm.physical().state, VmState::Stopped);
    assert_eq!(
        contained.inventory.observation(),
        Observation::new(VmState::Stopped, second.generation)
    );
    assert_eq!(contained.inventory.stop_initiated_at(), Some(vm.now()));
    assert_eq!(contained.inventory.stop_completed(), Some(vm.now()));
}

#[test]
fn failed_stop_of_an_unreported_run_carries_no_stop_time_from_the_previous_run() {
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
    let first = stop_first_run_and_regrant(&mut supervisor, &vm);

    vm.start_reply_lost.store(true, Relaxed);
    vm.stop_fails.store(true, Relaxed);
    let report = supervisor.dispatch(Event::Start).report;
    let second = vm.physical();
    assert_eq!(second.state, VmState::Paused);
    assert_ne!(second.generation, first.inventory.generation());
    assert_eq!(
        report.inventory.observation(),
        Observation::new(VmState::Unknown, second.generation)
    );
    assert_eq!(report.inventory.uncertain(), Some(Dispatched::Stop));
    assert_eq!(report.condition, Some(Condition::StopUnconfirmed));
    // Only the stop dispatched for this run counts, and it is unproven.
    assert_eq!(report.inventory.stop_initiated_at(), Some(vm.now()));
    assert_ne!(
        report.inventory.stop_initiated_at(),
        first.inventory.stop_initiated_at()
    );
    assert_eq!(report.inventory.stop_completed(), None);
    assert_eq!(report.inventory.last_execution_by(), None);
    assert!(report.inventory.observed_at() > first.inventory.observed_at());

    let retried = supervisor.dispatch(Event::Tick).report;
    assert_eq!(
        retried.inventory.observation(),
        Observation::new(VmState::Stopped, second.generation)
    );
    assert_eq!(retried.inventory.stop_completed(), Some(vm.now()));
}

#[test]
fn reports_persisted_between_dispatch_and_reply_admit_the_dispatched_effect() {
    let vm = TestVm::new();
    let mut store = MemoryStore {
        mirror: Some(vm.durable.clone()),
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
    stop_first_run_and_regrant(&mut supervisor, &vm);
    vm.durable_at_dispatch.lock().unwrap().clear();
    let running = supervisor.dispatch(Event::Start).report;
    assert_eq!(running.inventory.state(), VmState::Running);
    let second = vm.physical().generation;
    let seen = vm.durable_at_dispatch.lock().unwrap().clone();
    let durable = |call| {
        seen.iter()
            .find(|(name, _)| *name == call)
            .and_then(|(_, record)| {
                record
                    .as_ref()
                    .and_then(|record| record.last_report.as_ref())
            })
            .expect("persisted before dispatch")
            .inventory
    };
    let start = durable("start");
    assert_eq!(
        start.observation(),
        Observation::new(VmState::LaunchUnknown, None)
    );
    assert_eq!(start.uncertain(), Some(Dispatched::Start));
    assert_eq!(start.stop_completed(), None);
    let arm = durable("arm");
    assert_eq!(arm.generation(), second);
    assert!(arm.arming().is_some());
    let resume = durable("resume");
    assert_eq!(
        resume.observation(),
        Observation::new(VmState::Unknown, second)
    );
    assert_eq!(resume.uncertain(), Some(Dispatched::Resume));
    assert_eq!(resume.last_execution_by(), None);
    assert_eq!(resume.paused_at(), None);

    // A start whose report cannot be made durable is never dispatched.
    let vm = TestVm::new();
    let mut store = MemoryStore {
        mirror: Some(vm.durable.clone()),
        ..MemoryStore::default()
    };
    let fail_next = store.fail_next.clone();
    let mut supervisor = binding(
        &vm,
        &mut store,
        origin(8, 1),
        true,
        true,
        Recovery::Provision,
    );
    let first = stop_first_run_and_regrant(&mut supervisor, &vm);
    fail_next.store(true, Relaxed);
    let refused = supervisor.dispatch(Event::Start);
    assert_eq!(refused.outcome, Some(Outcome::DurableStateUnavailable));
    assert_eq!(vm.physical(), first.inventory.observation());
    assert_ne!(refused.report.inventory.state(), VmState::Stopped);
    assert_eq!(durable_inventory(&vm), first.inventory);
}

#[test]
fn escalated_halt_after_a_timed_out_stop_is_not_dated_before_its_proof() {
    use std::{sync::mpsc, time::Duration};

    let vm = TestVm::new();
    let mut store = MemoryStore {
        record: Some(initial_record(TARGET, PLACEMENT)),
        ..MemoryStore::default()
    };
    let clock = std::sync::Arc::new(ManualWait::default());
    let mut runner = open_manual(&vm, &mut store, clock.clone()).unwrap();
    launch(&mut runner, 2 * SECOND);
    let run = vm.physical().generation;
    vm.advance(2 * SECOND);
    // The expiry stop blocks past its wait budget.
    let (entered, started) = mpsc::channel();
    let (release, blocked) = mpsc::channel();
    *vm.block_stop.lock().unwrap() = Some((entered, blocked));
    clock.expire_after(1, started);
    let timed_out = runner.dispatch(Event::Tick);
    assert_eq!(timed_out.outcome, Some(Outcome::DriverTimedOut));
    assert_eq!(
        timed_out.report.emergency_stop,
        Some(EmergencyStopResult::MutationPending)
    );
    let dispatched = timed_out.report.inventory.dispatched_at().unwrap();
    assert_eq!(timed_out.report.inventory.observed_at(), Some(dispatched));

    // The proof comes from an escalation that runs a second later.
    vm.advance(SECOND);
    let proven_after = vm.now();
    release.send(()).unwrap();
    let limit = std::time::Instant::now() + Duration::from_secs(5);
    let proven = loop {
        let report = runner.dispatch(Event::Tick).report;
        if report.emergency_stop == Some(EmergencyStopResult::Driver(StopOutcome::Stopped)) {
            break report;
        }
        assert!(
            std::time::Instant::now() < limit,
            "escalation never proved the halt"
        );
    };
    assert_eq!(
        proven.inventory.observation(),
        Observation::new(VmState::Stopped, run)
    );
    for at in [
        proven.inventory.observed_at(),
        proven.inventory.stop_completed(),
    ] {
        assert!(
            at.is_none_or(|at| at >= proven_after),
            "halt dated {at:?}, before the escalation at {proven_after:?} that proved it"
        );
    }
    assert_eq!(proven.inventory.stop_initiated_at(), Some(dispatched));
}

#[test]
fn stale_generation_refusal_on_recovery_reconciles_once_and_keeps_the_old_run_apart() {
    let vm = TestVm::new();
    let mut store = MemoryStore::default();
    let first = {
        let mut supervisor = binding(
            &vm,
            &mut store,
            origin(8, 1),
            true,
            true,
            Recovery::Provision,
        );
        launch(&mut supervisor, 8 * SECOND);
        supervisor.report().inventory.generation().unwrap()
    };
    let record = store.record.clone().unwrap();
    assert_eq!(
        record.last_report.as_ref().unwrap().inventory.generation(),
        Some(first)
    );
    // Outside this supervisor the run halts and the instance moves on to a
    // new, stopped generation. Nothing gives halt proof for the first run.
    let old = RunRef {
        instance: vm.handle.clone(),
        generation: first,
    };
    vm.control().force_stop(&old).unwrap();
    let current = vm.control().start_paused(&vm.handle).unwrap();
    vm.control().force_stop(&current).unwrap();
    let stops = vm.stops.load(Relaxed);
    vm.observations
        .lock()
        .unwrap()
        .push_back(Observation::new(VmState::Unknown, None));

    let mut supervisor = binding(
        &vm,
        &mut store,
        origin(8, 2),
        true,
        true,
        Recovery::Restored(&record),
    );
    let report = supervisor.report();
    let superseded = report
        .superseded
        .first()
        .expect("the refused run is kept apart");
    assert_eq!(superseded.generation(), Some(first));
    assert_eq!(superseded.state(), VmState::Unknown);
    assert_eq!(superseded.stop_completed(), None);
    assert_eq!(
        report.inventory.observation(),
        Observation::new(VmState::Stopped, Some(current.generation))
    );
    assert_eq!(report.inventory.stop_initiated_at(), None);
    assert_eq!(report.condition, Some(Condition::RunSuperseded));
    for _ in 0..5 {
        vm.advance(SECOND);
        supervisor.dispatch(Event::Tick);
    }
    // The driver refuses the first stop and then names the replacement.
    assert_eq!(vm.stops.load(Relaxed) - stops, 1);
    assert_eq!(
        supervisor.record_placement_request(),
        Err(Outcome::StartRefused)
    );
    assert_eq!(
        supervisor.dispatch(Event::Start).outcome,
        Some(Outcome::StartRefused)
    );
    drop(supervisor);

    // The unresolved run is durable for the rest of this boot.
    let saved = store.record.clone().unwrap();
    let mut restarted = binding(
        &vm,
        &mut store,
        origin(8, 3),
        true,
        true,
        Recovery::Restored(&saved),
    );
    assert_eq!(
        restarted
            .report()
            .superseded
            .first()
            .map(|run| run.generation()),
        Some(Some(first))
    );
    assert_eq!(restarted.report().condition, Some(Condition::RunSuperseded));
    assert_eq!(
        restarted.record_placement_request(),
        Err(Outcome::StartRefused)
    );
    assert_eq!(vm.stops.load(Relaxed) - stops, 1);
    drop(restarted);

    // The driver contract stops a previous boot's generations.
    let saved = store.record.clone().unwrap();
    let mut rebooted = binding(
        &vm,
        &mut store,
        origin(9, 4),
        true,
        true,
        Recovery::Restored(&saved),
    );
    assert!(rebooted.report().superseded.is_empty());
    assert!(rebooted.record_placement_request().is_ok());
}

/// Encode a record in the version 4 format, which had no supervisor token.
fn version_4(record: &Record) -> Vec<u8> {
    use sha2::{Digest, Sha256};
    let mut payload = serde_json::to_value(record).unwrap();
    payload.as_object_mut().unwrap().remove("supervisor_token");
    let payload = serde_json::to_vec(&payload).unwrap();
    let mut bytes = b"CNVS".to_vec();
    bytes.push(4);
    bytes.extend_from_slice(&Sha256::digest(&payload));
    bytes.extend_from_slice(&payload);
    bytes
}

#[test]
fn earlier_records_are_refused_and_fence() {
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
    let with_report = store.record.clone().unwrap();
    assert!(with_report.last_report.is_some());
    let without_report = initial_record(TARGET, PLACEMENT);
    for record in [with_report, without_report] {
        let mut bytes = record.encode().unwrap();
        assert_eq!(bytes[4], 6);
        assert_eq!(Record::decode(&bytes).unwrap(), record);
        // Only the version byte differs; the checksum covers the payload.
        for older in [2, 4, 5] {
            bytes[4] = older;
            assert!(matches!(
                Record::decode(&bytes),
                Err(RecordError::UnsupportedVersion(version)) if version == older
            ));
        }
    }

    // A genuine version 4 record from before ownership enforcement: the same
    // payload without a token, under its own checksum.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("authority");
    let mut file_store = FileStore::new(path.clone());
    file_store.provision(first_placement(TARGET)).unwrap();
    std::fs::write(&path, version_4(&file_store.load().unwrap())).unwrap();
    assert!(matches!(
        file_store.load(),
        Err(RecordError::UnsupportedVersion(4))
    ));
    assert!(file_store.containment().is_err());
    // Its instance was prepared without a verifier and is still running.
    let vm = TestVm::legacy();
    vm.memory.start(&vm.handle).unwrap();
    let mut supervisor = open(
        &vm,
        &mut file_store,
        origin(8, 0).boot,
        limits(),
        true,
        true,
        std::time::Duration::from_secs(2),
    );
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
fn stale_refusal_with_unnamed_observations_retains_identity_and_makes_progress() {
    for state in [VmState::Unknown, VmState::NotOwned] {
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
        let old = vm.physical().generation.unwrap();
        vm.control()
            .force_stop(&RunRef {
                instance: vm.handle.clone(),
                generation: old,
            })
            .unwrap();
        vm.control().start_paused(&vm.handle).unwrap();
        vm.observations
            .lock()
            .unwrap()
            .extend([Observation::new(state, None), Observation::new(state, None)]);
        let previous = vm.stops.load(Relaxed);
        let report = supervisor.dispatch(Event::Wake).report;
        assert_eq!(report.superseded[0].generation(), Some(old));
        assert_eq!(vm.stops.load(Relaxed) - previous, 1);
        let again = supervisor.dispatch(Event::Tick).report;
        assert_eq!(again.superseded[0].generation(), Some(old));
        assert_eq!(vm.stops.load(Relaxed) - previous, 1);
        assert_eq!(
            supervisor.record_placement_request(),
            Err(Outcome::StartRefused)
        );
        vm.observations
            .lock()
            .unwrap()
            .push_back(Observation::new(VmState::Unknown, Some(old)));
        vm.memory.inject(
            Operation::ContinuousNow,
            Injection::Before,
            DriverError::OutcomeUnknown(ErrorCode::ScriptedFailure),
        );
        let emergency = supervisor.dispatch(Event::Tick).report;
        assert_eq!(emergency.emergency_generation, Some(old));
        assert_eq!(
            emergency.emergency_stop,
            Some(EmergencyStopResult::GenerationUnknown)
        );
        assert_eq!(vm.stops.load(Relaxed) - previous, 1);
        drop(supervisor);
        assert_eq!(
            store.load().unwrap().last_report.unwrap().superseded[0].generation(),
            Some(old)
        );
    }
}

#[test]
fn out_of_band_resume_and_replacement_leave_no_old_execution_bound() {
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
    vm.advance(SECOND);
    let paused = supervisor.dispatch(Event::PrepareSleep).report;
    let old = RunRef {
        instance: vm.handle.clone(),
        generation: paused.inventory.generation().unwrap(),
    };
    assert!(paused.inventory.paused_at().is_some());
    vm.advance(SECOND);
    vm.control().resume(&old).unwrap();
    vm.advance(SECOND);
    assert_eq!(supervisor.report().inventory.last_execution_by(), None);
    vm.control().force_stop(&old).unwrap();
    let replacement = vm.control().start_paused(&vm.handle).unwrap();
    vm.observations
        .lock()
        .unwrap()
        .push_back(Observation::new(VmState::Unknown, None));
    // The failed observation fences A and the driver reports StaleRun.
    let report = supervisor.dispatch(Event::Tick).report;
    let displaced = &report.superseded[0];
    assert_eq!(displaced.generation(), Some(old.generation));
    assert_eq!(displaced.last_execution_by(), None);
    assert_eq!(displaced.paused_at(), None);
    assert_eq!(report.inventory.generation(), Some(replacement.generation));
}

#[test]
fn same_boot_clock_regression_cannot_date_recovered_halt() {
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
        vm.advance(4 * SECOND);
        launch(&mut supervisor, 8 * SECOND);
    }
    let saved = store.load().unwrap();
    let prior = saved.last_report.as_ref().unwrap();
    let dispatch = prior.inventory.dispatched_at().unwrap();
    assert_eq!(prior.inventory.state(), VmState::Running);
    vm.advance(SECOND);
    vm.clock_loss.store(3 * SECOND, Relaxed);
    assert!(vm.continuous_now().unwrap().elapsed().as_nanos() < u128::from(dispatch.0));
    let mut supervisor = binding(
        &vm,
        &mut store,
        origin(8, 2),
        true,
        true,
        Recovery::Restored(&saved),
    );
    let report = supervisor.report();
    assert_eq!(report.condition, Some(Condition::ClockUncertain));
    assert_eq!(report.inventory.dispatched_at(), Some(dispatch));
    assert_eq!(report.inventory.state(), VmState::Stopped);
    assert_eq!(report.inventory.last_execution_by(), None);
    assert_eq!(report.inventory.observed_at(), None);
    assert_eq!(
        supervisor.record_placement_request(),
        Err(Outcome::ClockUncertain)
    );
    drop(supervisor);
    assert_eq!(
        store.load().unwrap().last_report.unwrap().clock_floor,
        prior.clock_floor
    );
}

fn replace_record_payload(path: &std::path::Path, amend: impl FnOnce(&mut serde_json::Value)) {
    use sha2::{Digest, Sha256};

    let mut bytes = std::fs::read(path).unwrap();
    let mut payload: serde_json::Value = serde_json::from_slice(&bytes[37..]).unwrap();
    amend(&mut payload);
    let payload = serde_json::to_vec(&payload).unwrap();
    bytes.truncate(37);
    bytes[5..37].copy_from_slice(&Sha256::digest(&payload));
    bytes.extend_from_slice(&payload);
    std::fs::write(path, &bytes).unwrap();
    std::fs::write(path.with_extension("placed"), Sha256::digest(&bytes)).unwrap();
}

#[test]
fn inconsistent_evidence_in_checksummed_records_fences_on_recovery() {
    let vm = TestVm::new();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("authority");
    let mut store = FileStore::new(path.clone());
    store.provision(first_placement(TARGET)).unwrap();
    {
        let mut supervisor = open(
            &vm,
            &mut store,
            origin(8, 0).boot,
            limits(),
            true,
            true,
            std::time::Duration::from_secs(2),
        );
        vm.advance(SECOND);
        launch(&mut supervisor, 8 * SECOND);
    }
    replace_record_payload(&path, |payload| {
        payload["last_report"]["inventory"]["observed_at"] = 0.into();
    });
    assert!(matches!(store.load(), Err(RecordError::Malformed)));
    let mut supervisor = open(
        &vm,
        &mut store,
        origin(8, 0).boot,
        limits(),
        true,
        true,
        std::time::Duration::from_secs(2),
    );
    assert_eq!(vm.physical().state, VmState::Stopped);
    assert_eq!(
        supervisor.record_placement_request(),
        Err(Outcome::DurableStateUnavailable)
    );
}

#[test]
fn manual_reset_requires_both_files_removed_and_fresh_provisioning() {
    let vm = TestVm::new();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("authority");
    let mut store = FileStore::new(path.clone());
    store.provision(first_placement(TARGET)).unwrap();
    let boot = origin(8, 0).boot;
    let timeout = std::time::Duration::from_secs(2);
    {
        let mut supervisor = open(&vm, &mut store, boot, limits(), true, true, timeout);
        launch(&mut supervisor, 8 * SECOND);
        let run = RunRef {
            instance: vm.handle.clone(),
            generation: vm.physical().generation.unwrap(),
        };
        assert_eq!(vm.control().force_stop(&run).unwrap(), StopOutcome::Stopped);
        let replacement = vm.control().start_paused(&vm.handle).unwrap();
        assert_eq!(
            vm.control().force_stop(&replacement).unwrap(),
            StopOutcome::Stopped
        );
        assert_eq!(supervisor.dispatch(Event::Tick).report.superseded.len(), 1);
        assert_eq!(
            supervisor.record_placement_request(),
            Err(Outcome::StartRefused)
        );
    }
    let fresh = Placement {
        epoch: PLACEMENT.epoch + 1,
        incarnation: PLACEMENT.incarnation + 1,
        generation: PLACEMENT.generation + 1,
    };
    let placement = || {
        FirstPlacement::from_verified_new_placement(
            AppliedPlacement {
                target: TARGET,
                placement: fresh,
            },
            fixture_owner(),
        )
    };
    std::fs::remove_file(&path).unwrap();
    assert!(store.provision(placement()).is_err());
    {
        let mut supervisor = open(&vm, &mut store, boot, limits(), true, true, timeout);
        assert_eq!(
            supervisor.record_placement_request(),
            Err(Outcome::DurableStateUnavailable)
        );
    }
    std::fs::remove_file(path.with_extension("placed")).unwrap();
    store.provision(placement()).unwrap();
    let mut supervisor = open(&vm, &mut store, boot, limits(), true, true, timeout);
    assert_eq!(supervisor.report().placement, Some(fresh));
    assert!(supervisor.report().superseded.is_empty());
    assert!(supervisor.record_placement_request().is_ok());
}

#[path = "supervision/renewal.rs"]
mod renewal_tests;
