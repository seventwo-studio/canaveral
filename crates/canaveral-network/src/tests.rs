use super::*;
use std::fs;
use std::sync::{Arc, Mutex};

fn n(value: u64) -> NonZeroU64 {
    NonZeroU64::new(value).unwrap()
}

fn network(value: u128) -> Network {
    Network {
        project: ProjectId::try_from(Uuid::from_u128(value)).unwrap(),
        generation: n(1),
    }
}

fn spec(network: Network, number: u128) -> AttachmentSpec {
    AttachmentSpec {
        network,
        attachment: AttachmentId::try_from(Uuid::from_u128(number)).unwrap(),
        assignment: AssignmentId::try_from(Uuid::from_u128(number + 100)).unwrap(),
        service: "web".to_owned().try_into().unwrap(),
        replica: format!("web-{number}").try_into().unwrap(),
        egress: Egress::None,
        deadline: None,
    }
}

fn now(tick: u64) -> Deadline {
    Deadline {
        clock: Uuid::from_u128(192),
        millis: n(tick),
    }
}

#[derive(Default)]
struct Fixture {
    projects: BTreeMap<Network, Inventory>,
    boot: Option<Uuid>,
    removed: BTreeSet<Network>,
    calls: usize,
    lose_reply: bool,
    unavailable: bool,
    fail_project: Option<Network>,
    reject: Option<Refusal>,
    vanished: BTreeSet<AttachmentId>,
    partial_attach: bool,
    partial_port: Option<AttachmentId>,
    /// Hold the next renewal inside the engine for this long, after
    /// saying so on the channel.
    stall: Option<(std::time::Duration, std::sync::mpsc::Sender<()>)>,
    /// A routed engine: slices are routed over the mesh namespace.
    routed: bool,
    /// Addresses whose tracked flows were drained.
    drained: Vec<Ipv4Addr>,
}

#[derive(Default, Clone)]
struct Fake(Arc<Mutex<Fixture>>);

impl Engine for Fake {
    type Target = u64;
    fn target_identity(&self, value: &u64) -> Result<TargetIdentity, Error> {
        Ok(TargetIdentity {
            device: 1,
            inode: *value,
        })
    }
    fn now(&self) -> Result<Deadline, Error> {
        let mut clock = now(1);
        if let Some(boot) = self.0.lock().unwrap().boot {
            clock.clock = boot;
        }
        Ok(clock)
    }
    fn admit(&self, _: &AttachmentSpec, _: &u64) -> Result<(), Refusal> {
        self.0.lock().unwrap().reject.map_or(Ok(()), Err)
    }
    fn apply(
        &mut self,
        _: Uuid,
        effect: &Effect,
        before: Option<&Inventory>,
        after: &Inventory,
        _: Option<&u64>,
    ) -> Result<Confirmation, Error> {
        if matches!(effect, Effect::RenewDeadline(..)) {
            let stall = self.0.lock().unwrap().stall.take();
            if let Some((pause, started)) = stall {
                started.send(()).unwrap();
                std::thread::sleep(pause);
            }
        }
        let mut engine = self.0.lock().unwrap();
        if engine.unavailable
            || (!matches!(effect, Effect::Fence(..))
                && (engine.fail_project == Some(after.network)
                    || engine.projects.get(&after.network) != before))
        {
            return Ok(Confirmation::Unknown);
        }
        engine.calls += 1;
        if let Effect::Attach(endpoint, ..) = effect {
            // A vanished peer stays in the rule inventory. Only the new
            // link is required for an Attach result.
            if engine.partial_port.is_some() || engine.vanished.contains(&endpoint.spec.attachment)
            {
                return Ok(Confirmation::Unknown);
            }
            if std::mem::take(&mut engine.partial_attach) {
                engine.partial_port = Some(endpoint.spec.attachment);
                return Ok(Confirmation::Unknown);
            }
        }
        if matches!(effect, Effect::Remove(..)) {
            engine.projects.remove(&after.network);
            engine.removed.insert(after.network);
        } else {
            engine.projects.insert(after.network, after.clone());
            if let Effect::Detach(endpoint) = effect {
                engine.vanished.remove(&endpoint.spec.attachment);
            }
        }
        let lost = std::mem::take(&mut engine.lose_reply);
        Ok(if lost {
            Confirmation::Unknown
        } else {
            Confirmation::Confirmed
        })
    }
    fn confirm(
        &mut self,
        _: Uuid,
        effect: &Effect,
        after: &Inventory,
    ) -> Result<Confirmation, Error> {
        let engine = self.0.lock().unwrap();
        let confirmed = match effect {
            Effect::Remove(..) => engine.removed.contains(&after.network),
            Effect::Attach(endpoint, ..) => {
                !engine.vanished.contains(&endpoint.spec.attachment)
                    && engine.projects.get(&after.network) == Some(after)
            }
            _ => engine.projects.get(&after.network) == Some(after),
        };
        Ok(if confirmed && !engine.unavailable {
            Confirmation::Confirmed
        } else {
            Confirmation::Unknown
        })
    }
    fn recover(
        &mut self,
        root: Uuid,
        effect: &Effect,
        before: Option<&Inventory>,
        after: &Inventory,
    ) -> Result<Confirmation, Error> {
        if self.confirm(root, effect, after)? == Confirmation::Confirmed {
            return Ok(Confirmation::Confirmed);
        }
        if matches!(effect, Effect::RenewDeadline(..)) {
            return Ok(
                if self.0.lock().unwrap().projects.get(&after.network) == before {
                    Confirmation::Absent
                } else {
                    Confirmation::Unknown
                },
            );
        }
        if let Effect::Attach(endpoint, ..) = effect {
            let mut engine = self.0.lock().unwrap();
            if engine.unavailable {
                return Ok(Confirmation::Unknown);
            }
            if engine.partial_port == Some(endpoint.spec.attachment) {
                engine.partial_port = None;
            }
            if engine.projects.get(&after.network) == Some(after)
                && engine.vanished.remove(&endpoint.spec.attachment)
            {
                engine
                    .projects
                    .insert(after.network, before.ok_or(Error::Engine)?.clone());
            }
            return Ok(if engine.projects.get(&after.network) == before {
                Confirmation::Absent
            } else {
                Confirmation::Unknown
            });
        }
        self.apply(root, effect, before, after, None)
    }
    fn gone(&mut self, _: Uuid, inventories: &[Inventory]) -> Result<bool, Error> {
        let engine = self.0.lock().unwrap();
        Ok(!engine.unavailable
            && engine.partial_port.is_none()
            // Local bridges and routed slices live in different namespaces;
            // an engine cannot certify the absence of the other mode's state.
            && inventories.iter().all(|inventory| {
                inventory.subnet.routed() == engine.routed
                    && !engine.projects.contains_key(&inventory.network)
            }))
    }
    fn check_range(&self, _: Uuid, _: Range, _: &[Inventory]) -> Result<(), Error> {
        Ok(())
    }
    fn routed(&self) -> bool {
        self.0.lock().unwrap().routed
    }
    fn drain_address(&self, address: Ipv4Addr) -> Result<(), Error> {
        self.0.lock().unwrap().drained.push(address);
        Ok(())
    }
    fn check_routed_range(&self, _: Uuid, _: Subnet, _: &[Inventory]) -> Result<(), Error> {
        if self.routed() {
            Ok(())
        } else {
            Err(Error::InvalidRange)
        }
    }
    fn audit(&mut self, root: Uuid, inventory: &Inventory) -> Result<Confirmation, Error> {
        if inventory.endpoints.iter().any(|endpoint| {
            self.0
                .lock()
                .unwrap()
                .vanished
                .contains(&endpoint.spec.attachment)
        }) {
            return Ok(Confirmation::Unknown);
        }
        self.confirm(
            root,
            &Effect::Ensure(inventory.network, inventory.subnet),
            inventory,
        )
    }
}

const RANGE: Range = Range {
    base: Ipv4Addr::new(10, 70, 0, 0),
    prefix: 24,
    project_prefix: 30,
};

fn directory() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    }
    dir
}

fn opened(
    dir: &tempfile::TempDir,
    engine: &Fake,
    floors: &AuthorityFloors,
) -> ProjectNetworks<Fake> {
    ProjectNetworks::open(
        &dir.path().canonicalize().unwrap(),
        RANGE,
        floors,
        engine.clone(),
    )
    .unwrap()
}

fn run(driver: &mut ProjectNetworks<Fake>, index: u64, command: Command) -> Outcome {
    let floors = driver.floors.clone();
    run_with(driver, index, command, &floors)
}

fn run_with(
    driver: &mut ProjectNetworks<Fake>,
    index: u64,
    command: Command,
    floors: &AuthorityFloors,
) -> Outcome {
    let target = match command {
        Command::Attach(_) => Some(index),
        _ => None,
    };
    driver
        .execute(n(index), command, target.as_ref(), floors)
        .unwrap()
}

fn attach(
    driver: &mut ProjectNetworks<Fake>,
    index: u64,
    spec: AttachmentSpec,
) -> (AttachmentHandle, Ipv4Addr) {
    let Outcome::Attached(handle, address) = run(driver, index, Command::Attach(spec)) else {
        panic!("attachment was not created")
    };
    (handle, address)
}

fn detach(driver: &mut ProjectNetworks<Fake>, index: u64, handle: AttachmentHandle) -> Outcome {
    run(
        driver,
        index,
        Command::Detach(
            handle,
            DetachProof {
                retired: handle,
                evidence: n(index),
            },
        ),
    )
}

#[test]
fn every_operation_replays_and_conflicts_are_bound() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let network = network(1);
    let planned = run(&mut driver, 1, Command::Ensure(network));
    assert!(matches!(planned, Outcome::Ensured(_)));
    let endpoint = spec(network, 11);
    let (handle, address) = attach(&mut driver, 2, endpoint.clone());
    let commands = [
        (Command::Ensure(network), planned),
        (
            Command::Attach(endpoint.clone()),
            Outcome::Attached(handle, address),
        ),
        (Command::Ready(handle, true), Outcome::Updated),
        (
            Command::Detach(
                handle,
                DetachProof {
                    retired: handle,
                    evidence: n(4),
                },
            ),
            Outcome::Detached,
        ),
        (
            Command::Fence(network, endpoint.assignment),
            Outcome::Fenced,
        ),
        (Command::Remove(network), Outcome::Removed),
        (Command::Observe(network), Outcome::Observed(Vec::new())),
        (Command::Recover, Outcome::Observed(Vec::new())),
        (Command::Seal(n(1)), Outcome::Sealed),
    ];
    for (offset, (command, expected)) in commands.into_iter().enumerate() {
        let id = offset as u64 + 1;
        let mut floors = AuthorityFloors::empty();
        if let Command::Seal(through) = command {
            floors.sealed_through = Some(through);
        }
        assert_eq!(
            run_with(&mut driver, id, command.clone(), &floors),
            expected
        );
        drop(driver);
        driver = opened(&dir, &engine, &floors);
        assert_eq!(run(&mut driver, id, command), expected);
        assert_eq!(
            run(&mut driver, id, Command::Seal(n(12))),
            Outcome::Refused(Refusal::Conflict)
        );
    }
    assert_eq!(
        run(&mut driver, 1, Command::Ensure(network)),
        Outcome::Refused(Refusal::Retired)
    );
    assert_eq!(engine.0.lock().unwrap().calls, 6);
}

#[test]
fn journal_cuts_keep_intent_and_order_effects() {
    use journal::Boundary::*;
    let expected = [
        StageCommitted,
        WatermarkCommitted,
        CheckpointCommitted,
        Dispatch,
        StageCommitted,
        WatermarkCommitted,
        CheckpointCommitted,
    ];
    for cut in 0..=expected.len() {
        let dir = directory();
        let engine = Fake::default();
        let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
        driver.journal.trace.clear();
        driver.journal.cut = (cut < expected.len()).then_some(cut);
        let network = network(1);
        let result = driver.execute(
            n(1),
            Command::Ensure(network),
            None,
            &AuthorityFloors::empty(),
        );
        assert_eq!(result.is_err(), cut < expected.len());
        assert_eq!(
            driver.journal.trace,
            expected[..(cut + 1).min(expected.len())]
        );
        let calls = usize::from(cut >= 4);
        assert_eq!(engine.0.lock().unwrap().calls, calls);
        drop(driver);
        let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
        run(&mut driver, 9, Command::Recover);
        let replay = run(&mut driver, 1, Command::Ensure(network));
        assert!(matches!(replay, Outcome::Ensured(_)));
        assert_eq!(engine.0.lock().unwrap().calls, 1);
    }
}

#[test]
fn address_reuse_requires_proven_detach() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let network = network(1);
    run(&mut driver, 1, Command::Ensure(network));
    let (first, address) = attach(&mut driver, 2, spec(network, 11));
    assert_eq!(
        run(&mut driver, 3, Command::Remove(network)),
        Outcome::Refused(Refusal::NotEmpty)
    );
    assert_eq!(
        run(&mut driver, 4, Command::Attach(spec(network, 12))),
        Outcome::Refused(Refusal::Capacity)
    );
    engine.0.lock().unwrap().lose_reply = true;
    assert_eq!(
        detach(&mut driver, 5, first),
        Outcome::Refused(Refusal::Held)
    );
    assert_eq!(
        run(&mut driver, 6, Command::Attach(spec(network, 12))),
        Outcome::Refused(Refusal::Held)
    );
    drop(driver);
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    run(&mut driver, 7, Command::Recover);
    assert_eq!(detach(&mut driver, 5, first), Outcome::Detached);
    assert_eq!(
        run(&mut driver, 8, Command::Attach(spec(network, 11))),
        Outcome::Refused(Refusal::Retired)
    );
    let (second, reused) = attach(&mut driver, 9, spec(network, 12));
    assert_eq!(reused, address);
    assert_ne!(second, first);
    assert_eq!(
        run(
            &mut driver,
            10,
            Command::Detach(
                second,
                DetachProof {
                    retired: first,
                    evidence: n(10)
                }
            )
        ),
        Outcome::Refused(Refusal::InvalidProof)
    );
}

#[test]
fn scoped_ready_names_withdraw_at_deadline_and_fence() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let a = network(1);
    let b = network(2);
    run(&mut driver, 1, Command::Ensure(a));
    run(&mut driver, 2, Command::Ensure(b));
    let mut first = spec(a, 11);
    first.deadline = Some(now(8));
    let (x, ip_a) = attach(&mut driver, 3, first.clone());
    let (y, ip_b) = attach(&mut driver, 4, spec(b, 12));
    let name = "web".to_owned().try_into().unwrap();
    assert!(driver.lookup(a, &name, now(2)).is_empty());
    assert_eq!(
        run(&mut driver, 5, Command::Ready(x, true)),
        Outcome::Updated
    );
    assert_eq!(
        run(&mut driver, 6, Command::Ready(y, true)),
        Outcome::Updated
    );
    assert_eq!(driver.lookup(a, &name, now(2)), [ip_a]);
    assert_eq!(driver.lookup(b, &name, now(2)), [ip_b]);
    assert_ne!(ip_a, ip_b);
    assert!(driver.lookup(a, &name, now(8)).is_empty());
    assert_eq!(
        run(&mut driver, 7, Command::Ready(y, false)),
        Outcome::Updated
    );
    assert!(driver.lookup(b, &name, now(2)).is_empty());
    assert_eq!(
        run(&mut driver, 8, Command::Fence(a, first.assignment)),
        Outcome::Fenced
    );
    assert!(driver.lookup(a, &name, now(2)).is_empty());
    assert_eq!(
        run(&mut driver, 9, Command::Ready(x, true)),
        Outcome::Refused(Refusal::Expired)
    );
}

#[test]
fn renewal_flushes_intent_and_never_resurrects_an_attachment() {
    use journal::Boundary::*;
    let boundaries = [
        StageCommitted,
        WatermarkCommitted,
        CheckpointCommitted,
        Dispatch,
        StageCommitted,
        WatermarkCommitted,
        CheckpointCommitted,
    ];
    let floors = AuthorityFloors::empty();
    for cut in 0..=boundaries.len() {
        let dir = directory();
        let engine = Fake::default();
        let mut driver = opened(&dir, &engine, &floors);
        let id = network(1);
        run(&mut driver, 1, Command::Ensure(id));
        assert!(driver.active_subnet(id, &floors).unwrap().is_some());
        let mut requested = spec(id, 12);
        requested.deadline = Some(now(8_000));
        let (handle, address) = attach(&mut driver, 2, requested.clone());
        assert_eq!(
            run(&mut driver, 3, Command::Ready(handle, true)),
            Outcome::Updated
        );
        let other = AttachmentHandle {
            token: Uuid::new_v4(),
            ..handle
        };
        assert_eq!(
            driver
                .renew_deadline(other, now(8_000), now(10_000), &floors)
                .unwrap(),
            Outcome::Refused(Refusal::Stale)
        );
        let calls = engine.0.lock().unwrap().calls;
        driver.journal.trace.clear();
        driver.journal.cut = (cut < boundaries.len()).then_some(cut);
        let result = driver.renew_deadline(handle, now(8_000), now(10_000), &floors);
        assert_eq!(result.is_err(), cut < boundaries.len());
        assert_eq!(
            driver.journal.trace,
            boundaries[..(cut + 1).min(boundaries.len())]
        );
        assert_eq!(
            engine.0.lock().unwrap().calls,
            calls + usize::from(cut >= 4)
        );
        drop(driver);
        let mut driver = opened(&dir, &engine, &floors);
        // Reopening first reads back the pending operation. The fake engine
        // does not retry if the new deadline was never dispatched.
        run(&mut driver, 4, Command::Recover);
        let name = "web".to_owned().try_into().unwrap();
        if cut >= 4 {
            assert_eq!(driver.lookup(id, &name, now(8_001)), [address]);
            assert_eq!(driver.state.receipts.len(), 4);
        }
        let mut fenced = floors.clone();
        fenced.fenced_assignments.insert(requested.assignment);
        assert!(matches!(
            driver.renew_deadline(handle, now(10_000), now(12_000), &fenced),
            Ok(Outcome::Refused(Refusal::Held))
        ));
        assert_eq!(
            driver
                .execute(
                    n(5),
                    Command::Fence(id, requested.assignment),
                    None,
                    &fenced
                )
                .unwrap(),
            Outcome::Fenced
        );
        assert_eq!(
            driver
                .renew_deadline(handle, now(10_000), now(12_000), &fenced)
                .unwrap(),
            Outcome::Refused(Refusal::Expired)
        );
        assert!(driver.lookup(id, &name, now(9_000)).is_empty());
    }
}

#[test]
fn committed_floors_survive_restoring_both_databases() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let own = network(1);
    let paths = [".network.sqlite", ".network-watermark.sqlite"];
    let predecessor = paths.map(|name| fs::read(dir.path().join(name)).unwrap());
    let mut committed = AuthorityFloors::empty();
    committed.sealed_through = Some(n(1));
    assert_eq!(
        run_with(&mut driver, 2, Command::Seal(n(1)), &committed),
        Outcome::Sealed
    );
    drop(driver);
    for (path, old) in paths.into_iter().zip(predecessor) {
        fs::write(dir.path().join(path), old).unwrap();
    }
    let retired = spec(own, 11).attachment;
    let floors = AuthorityFloors {
        sealed_through: Some(n(1)),
        generations: BTreeMap::from([(own.project, n(2))]),
        retired_attachments: BTreeSet::from([retired]),
        fenced_assignments: BTreeSet::new(),
        retired_networks: BTreeSet::from([own]),
    };
    let mut driver = opened(&dir, &engine, &floors);
    assert_eq!(
        run(&mut driver, 1, Command::Ensure(own)),
        Outcome::Refused(Refusal::Retired)
    );
    assert_eq!(
        run(&mut driver, 2, Command::Ensure(own)),
        Outcome::Refused(Refusal::Stale)
    );
    let current = Network {
        generation: n(2),
        ..own
    };
    assert!(matches!(
        run(&mut driver, 3, Command::Ensure(current)),
        Outcome::Ensured(_)
    ));
    assert_eq!(
        run(&mut driver, 4, Command::Attach(spec(current, 11))),
        Outcome::Refused(Refusal::Retired)
    );
    drop(driver);
    fs::remove_file(dir.path().join(crate::journal::CHECKPOINT)).unwrap();
    assert!(matches!(
        ProjectNetworks::open(&dir.path().canonicalize().unwrap(), RANGE, &floors, engine),
        Err(Error::Journal)
    ));
}

#[test]
fn committed_prefix_precedes_seal_and_can_be_retried() {
    let dir = directory();
    let engine = Fake::default();
    let mut floors = AuthorityFloors::empty();
    floors.sealed_through = Some(n(1));
    let mut driver = opened(&dir, &engine, &floors);
    assert_eq!(
        run(&mut driver, 3, Command::Seal(n(2))),
        Outcome::Refused(Refusal::UncommittedSeal)
    );
    assert!(matches!(
        run(&mut driver, 2, Command::Ensure(network(1))),
        Outcome::Ensured(_)
    ));
    floors.sealed_through = Some(n(2));
    assert_eq!(
        run_with(&mut driver, 3, Command::Seal(n(2)), &floors),
        Outcome::Sealed
    );
}

#[test]
fn missing_databases_cannot_initialize_an_owned_root() {
    let dir = directory();
    let engine = Fake::default();
    let path = dir.path().canonicalize().unwrap();
    drop(opened(&dir, &engine, &AuthorityFloors::empty()));
    for name in [".network.sqlite", ".network-watermark.sqlite"] {
        fs::remove_file(dir.path().join(name)).unwrap();
    }
    assert!(matches!(
        ProjectNetworks::open(&path, RANGE, &AuthorityFloors::empty(), engine),
        Err(Error::Journal)
    ));
}

#[test]
fn root_and_refusal_reserve_fail_closed() {
    let dir = directory();
    let engine = Fake::default();
    let floors = AuthorityFloors::empty();
    assert!(matches!(
        ProjectNetworks::open(Path::new("relative"), RANGE, &floors, engine.clone()),
        Err(Error::PrivateRoot)
    ));
    let mut driver = opened(&dir, &engine, &floors);
    for id in 2..=(MAX_RECEIPTS + RESERVED_REFUSALS + 1) as u64 {
        driver.state.receipts.insert(
            n(id),
            Receipt {
                fingerprint: [0; 32],
                outcome: Outcome::Refused(Refusal::Capacity),
            },
        );
    }
    let next = n((MAX_RECEIPTS + RESERVED_REFUSALS + 2) as u64);
    assert!(matches!(
        driver.execute(next, Command::Ensure(network(1)), None, &floors),
        Err(Error::ReceiptCapacity)
    ));
    let mut committed = floors;
    committed.sealed_through = Some(n(1));
    assert!(matches!(
        driver.execute(next, Command::Seal(n(1)), None, &committed),
        Err(Error::ReceiptCapacity)
    ));
    assert_eq!(engine.0.lock().unwrap().calls, 0);
}

#[test]
fn reopening_withholds_names_until_engine_inventory_agrees() {
    let dir = directory();
    let engine = Fake::default();
    let floors = AuthorityFloors::empty();
    let mut driver = opened(&dir, &engine, &floors);
    let project = network(1);
    run(&mut driver, 1, Command::Ensure(project));
    let endpoint = spec(project, 11);
    let name = endpoint.service.clone();
    let (handle, address) = attach(&mut driver, 2, endpoint);
    assert_eq!(
        run(&mut driver, 3, Command::Ready(handle, true)),
        Outcome::Updated
    );
    assert_eq!(driver.lookup(project, &name, now(2)), vec![address]);
    drop(driver);
    engine.0.lock().unwrap().unavailable = true;
    let mut driver = opened(&dir, &engine, &floors);
    assert!(driver.lookup(project, &name, now(2)).is_empty());
    engine.0.lock().unwrap().unavailable = false;
    assert!(matches!(
        run(&mut driver, 4, Command::Recover),
        Outcome::Observed(_)
    ));
    assert_eq!(driver.lookup(project, &name, now(2)), vec![address]);
}

#[test]
fn inputs_and_limits_fail_closed() {
    let dir = directory();
    let fake = Fake::default();
    let path = dir.path().canonicalize().unwrap();
    assert!(ProjectId::try_from(Uuid::nil()).is_err());
    for name in ["", "-edge", "A", "escaped.cnv", "with/slash", "trailing-"] {
        assert!(EndpointName::try_from(name.to_owned()).is_err());
    }
    assert!(matches!(
        ProjectNetworks::open(
            &path,
            Range {
                base: Ipv4Addr::new(8, 8, 0, 0),
                ..RANGE
            },
            &AuthorityFloors::empty(),
            fake.clone()
        ),
        Err(Error::InvalidRange)
    ));
    let mut driver = opened(&dir, &fake, &AuthorityFloors::empty());
    let a = network(1);
    run(&mut driver, 1, Command::Ensure(a));
    assert_eq!(
        driver
            .execute(
                n(2),
                Command::Attach(spec(a, 12)),
                None,
                &AuthorityFloors::empty()
            )
            .unwrap(),
        Outcome::Refused(Refusal::InvalidTarget)
    );
    assert_eq!(
        run(&mut driver, 3, Command::Ensure(a)),
        Outcome::Refused(Refusal::Stale)
    );
    let floors = AuthorityFloors {
        retired_networks: BTreeSet::from([a]),
        ..AuthorityFloors::empty()
    };
    assert!(matches!(
        driver.execute(n(4), Command::Observe(a), None, &floors),
        Err(Error::AuthorityFloor)
    ));
    assert_eq!(fake.0.lock().unwrap().calls, 1);
}

#[test]
fn pending_project_does_not_block_another_projects_fence() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let a = network(1);
    let b = network(2);
    run(&mut driver, 1, Command::Ensure(b));
    let (handle, _) = attach(&mut driver, 2, spec(b, 10));
    assert_eq!(
        run(&mut driver, 3, Command::Ready(handle, true)),
        Outcome::Updated
    );
    engine.0.lock().unwrap().fail_project = Some(a);
    assert_eq!(
        run(&mut driver, 4, Command::Ensure(a)),
        Outcome::Refused(Refusal::Held)
    );
    assert_eq!(
        run(&mut driver, 5, Command::Fence(b, handle.assignment)),
        Outcome::Fenced
    );
    assert!(driver
        .lookup(b, &"web".to_owned().try_into().unwrap(), now(1))
        .is_empty());
}

#[test]
fn rejected_attach_never_reserves_or_dispatches() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let network = network(1);
    run(&mut driver, 1, Command::Ensure(network));
    for (id, refusal) in [(2, Refusal::InvalidTarget), (3, Refusal::Expired)] {
        engine.0.lock().unwrap().reject = Some(refusal);
        assert_eq!(
            run(&mut driver, id, Command::Attach(spec(network, 11))),
            Outcome::Refused(refusal)
        );
        assert!(driver.state.pending.is_empty());
        assert_eq!(engine.0.lock().unwrap().calls, 1);
    }
    engine.0.lock().unwrap().reject = None;
    attach(&mut driver, 4, spec(network, 11));
}

#[test]
fn fence_tightens_held_project_and_recovery_cannot_reopen_it() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let network = network(1);
    run(&mut driver, 1, Command::Ensure(network));
    let (handle, _) = attach(&mut driver, 2, spec(network, 11));
    run(&mut driver, 3, Command::Ready(handle, true));
    engine.0.lock().unwrap().fail_project = Some(network);
    assert_eq!(
        detach(&mut driver, 4, handle),
        Outcome::Refused(Refusal::Held)
    );
    assert_eq!(
        run(&mut driver, 5, Command::Fence(network, handle.assignment)),
        Outcome::Fenced
    );
    assert!(engine.0.lock().unwrap().projects[&network]
        .endpoints
        .is_empty());
    assert!(driver
        .lookup(network, &"web".to_owned().try_into().unwrap(), now(1))
        .is_empty());
    engine.0.lock().unwrap().fail_project = None;
    run(&mut driver, 6, Command::Recover);
    assert_eq!(detach(&mut driver, 4, handle), Outcome::Detached);
    let mut attempt = spec(network, 12);
    attempt.assignment = handle.assignment;
    assert_eq!(
        run(&mut driver, 7, Command::Attach(attempt)),
        Outcome::Refused(Refusal::Expired)
    );
}

#[test]
fn absent_attach_releases_pending_slot_after_reopen() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let network = network(1);
    run(&mut driver, 1, Command::Ensure(network));
    engine.0.lock().unwrap().partial_attach = true;
    let request = spec(network, 11);
    assert_eq!(
        run(&mut driver, 2, Command::Attach(request.clone())),
        Outcome::Refused(Refusal::Held)
    );
    drop(driver);
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    assert_eq!(
        run(&mut driver, 2, Command::Attach(request.clone())),
        Outcome::Refused(Refusal::InvalidTarget)
    );
    assert!(driver.state.pending.is_empty());
    assert!(engine.0.lock().unwrap().partial_port.is_none());
    attach(&mut driver, 3, request);
}

#[test]
fn vanished_port_can_be_detached_from_a_held_inventory() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let network = network(1);
    run(&mut driver, 1, Command::Ensure(network));
    let (handle, address) = attach(&mut driver, 2, spec(network, 11));
    run(&mut driver, 3, Command::Ready(handle, true));
    engine
        .0
        .lock()
        .unwrap()
        .vanished
        .insert(handle.attachment());
    let Outcome::Observed(inventory) = run(&mut driver, 4, Command::Observe(network)) else {
        panic!("missing inventory");
    };
    assert!(inventory[0].held);
    assert_eq!(detach(&mut driver, 5, handle), Outcome::Detached);
    assert!(driver
        .lookup(network, &"web".to_owned().try_into().unwrap(), now(1))
        .is_empty());
    assert_eq!(attach(&mut driver, 6, spec(network, 12)).1, address);
}

#[test]
fn retry_preserves_an_applied_fence_with_a_lost_reply() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let network = network(1);
    run(&mut driver, 1, Command::Ensure(network));
    let (handle, _) = attach(&mut driver, 2, spec(network, 11));
    run(&mut driver, 3, Command::Ready(handle, true));
    engine.0.lock().unwrap().lose_reply = true;
    let fence = Command::Fence(network, handle.assignment);
    assert_eq!(
        run(&mut driver, 4, fence.clone()),
        Outcome::Refused(Refusal::Held)
    );
    let another = spec(network, 12).assignment;
    assert_eq!(
        run(&mut driver, 5, Command::Fence(network, another)),
        Outcome::Fenced
    );
    assert_eq!(run(&mut driver, 4, fence), Outcome::Fenced);
    assert_eq!(
        engine.0.lock().unwrap().projects[&network].endpoints[0].state,
        EndpointState::Fenced
    );
}

#[test]
fn recover_retires_lost_inventory_with_a_newer_authority_floor() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let a = network(1);
    let next = Network {
        generation: n(2),
        ..a
    };
    run(&mut driver, 1, Command::Ensure(a));
    attach(&mut driver, 2, spec(a, 11));
    engine.0.lock().unwrap().projects.clear();
    let mut floors = AuthorityFloors::empty();
    floors.generations.insert(a.project, next.generation);
    assert_eq!(
        driver
            .execute(n(3), Command::Recover, None, &floors)
            .unwrap(),
        Outcome::Observed(vec![])
    );
    assert!(matches!(
        run(&mut driver, 4, Command::Ensure(next)),
        Outcome::Ensured(_)
    ));
}

#[test]
fn fence_survives_network_generation_change() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let a = network(1);
    run(&mut driver, 1, Command::Ensure(a));
    let attempt = spec(a, 11);
    run(&mut driver, 2, Command::Fence(a, attempt.assignment));
    assert_eq!(run(&mut driver, 3, Command::Remove(a)), Outcome::Removed);
    let next = Network {
        generation: n(2),
        ..a
    };
    assert!(matches!(
        run(&mut driver, 4, Command::Ensure(next)),
        Outcome::Ensured(_)
    ));
    assert_eq!(
        run(
            &mut driver,
            5,
            Command::Attach(AttachmentSpec {
                network: next,
                ..attempt
            })
        ),
        Outcome::Refused(Refusal::Expired)
    );
}

#[test]
fn replay_of_detached_attachment_returns_retired() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let a = network(1);
    let request = spec(a, 11);
    run(&mut driver, 1, Command::Ensure(a));
    let (handle, _) = attach(&mut driver, 2, request.clone());
    assert_eq!(detach(&mut driver, 3, handle), Outcome::Detached);
    drop(driver);
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    assert_eq!(
        run(&mut driver, 2, Command::Attach(request)),
        Outcome::Refused(Refusal::Retired)
    );
}

#[test]
fn removed_projects_do_not_exhaust_the_live_limit() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    for project in 1..=MAX_PROJECTS as u64 + 1 {
        let a = network(project.into());
        assert!(matches!(
            run(&mut driver, 2 * project - 1, Command::Ensure(a)),
            Outcome::Ensured(_)
        ));
        assert_eq!(
            run(&mut driver, 2 * project, Command::Remove(a)),
            Outcome::Removed
        );
    }
}

#[test]
fn fresh_boot_and_absence_retire_both_installed_and_pending_generations() {
    let dir = directory();
    let engine = Fake::default();
    let a = network(1);
    let b = network(2);
    let floors = AuthorityFloors::empty();
    let mut driver = opened(&dir, &engine, &floors);
    run(&mut driver, 1, Command::Ensure(a));
    let request = spec(a, 11);
    attach(&mut driver, 2, request.clone());
    engine.0.lock().unwrap().fail_project = Some(b);
    assert_eq!(
        run(&mut driver, 3, Command::Ensure(b)),
        Outcome::Refused(Refusal::Held)
    );

    drop(driver);
    let reboot = Uuid::from_u128(193);
    engine.0.lock().unwrap().boot = Some(reboot);
    let mut driver = opened(&dir, &engine, &floors);
    assert!(driver.authority_held);
    assert_eq!(driver.state.boot, now(1).clock);
    assert!(driver.state.projects.contains_key(&a.project));
    assert!(matches!(
        driver.execute(n(4), Command::Ensure(network(3)), None, &floors),
        Err(Error::AuthorityFloor)
    ));

    engine.0.lock().unwrap().projects.clear();
    assert_eq!(
        run(&mut driver, 4, Command::Recover),
        Outcome::Observed(vec![])
    );
    assert_eq!(driver.state.boot, reboot);
    assert!(driver.state.pending.is_empty());
    assert_eq!(
        run(&mut driver, 2, Command::Attach(request)),
        Outcome::Refused(Refusal::Retired)
    );
    assert_eq!(
        run(&mut driver, 3, Command::Ensure(b)),
        Outcome::Refused(Refusal::Retired)
    );
}

#[test]
fn committed_floors_allow_pruning_without_resurrection() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let a = Network {
        generation: n(2),
        ..network(1)
    };
    let request = spec(a, 11);
    run(&mut driver, 1, Command::Ensure(a));
    let (handle, _) = attach(&mut driver, 2, request.clone());
    run(&mut driver, 3, Command::Fence(a, request.assignment));
    assert_eq!(detach(&mut driver, 4, handle), Outcome::Detached);
    run(&mut driver, 5, Command::Remove(a));
    assert!(driver.state.retired.contains(&request.attachment));
    assert!(driver.state.fenced.contains(&request.assignment));

    let mut floors = AuthorityFloors::empty();
    floors.retired_networks.insert(a);
    run_with(&mut driver, 6, Command::Recover, &floors);
    let older = Network {
        generation: n(1),
        ..a
    };
    assert_eq!(
        run(&mut driver, 7, Command::Ensure(older)),
        Outcome::Refused(Refusal::Stale)
    );
    let next = Network {
        generation: n(3),
        ..a
    };
    floors.generations.insert(a.project, next.generation);
    floors.retired_attachments.insert(request.attachment);
    floors.fenced_assignments.insert(request.assignment);
    run_with(&mut driver, 8, Command::Recover, &floors);
    drop(driver);
    let mut driver = opened(&dir, &engine, &floors);
    assert!(!driver.state.projects.contains_key(&a.project));
    assert!(driver.state.retired.is_empty());
    assert!(driver.state.fenced.is_empty());

    assert!(matches!(
        run(&mut driver, 9, Command::Ensure(next)),
        Outcome::Ensured(_)
    ));
    assert_eq!(
        run(
            &mut driver,
            10,
            Command::Attach(AttachmentSpec {
                network: next,
                ..request.clone()
            })
        ),
        Outcome::Refused(Refusal::Expired)
    );
    assert_eq!(
        run(
            &mut driver,
            11,
            Command::Attach(AttachmentSpec {
                network: next,
                assignment: spec(next, 12).assignment,
                ..request
            })
        ),
        Outcome::Refused(Refusal::Retired)
    );
}

#[test]
fn handle_with_wrong_token_is_stale() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let a = network(1);
    run(&mut driver, 1, Command::Ensure(a));
    let (handle, _) = attach(&mut driver, 2, spec(a, 11));
    let forged = AttachmentHandle {
        token: Uuid::nil(),
        ..handle
    };
    assert_eq!(
        run(&mut driver, 3, Command::Ready(forged, true)),
        Outcome::Refused(Refusal::Stale)
    );
    assert_eq!(
        detach(&mut driver, 4, forged),
        Outcome::Refused(Refusal::Stale)
    );
}

#[test]
fn retired_attachment_floor_holds_live_inventory() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let a = network(1);
    run(&mut driver, 1, Command::Ensure(a));
    let request = spec(a, 11);
    let (handle, _) = attach(&mut driver, 2, request.clone());
    run(&mut driver, 3, Command::Ready(handle, true));
    let mut floors = AuthorityFloors::empty();
    floors.retired_attachments.insert(request.attachment);
    assert!(matches!(
        driver.execute(n(4), Command::Observe(a), None, &floors),
        Err(Error::AuthorityFloor)
    ));
    assert!(driver.lookup(a, &request.service, now(1)).is_empty());
    let Outcome::Observed(held) = run_with(&mut driver, 4, Command::Recover, &floors) else {
        panic!("missing held inventory");
    };
    assert!(held[0].held);
}

#[test]
fn assignment_cannot_cross_project_networks() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let a = network(1);
    let b = network(2);
    run(&mut driver, 1, Command::Ensure(a));
    run(&mut driver, 2, Command::Ensure(b));
    let (active, _) = attach(&mut driver, 3, spec(a, 11));
    let request = AttachmentSpec {
        assignment: active.assignment,
        ..spec(b, 12)
    };
    assert_eq!(
        run(&mut driver, 4, Command::Attach(request)),
        Outcome::Refused(Refusal::Conflict)
    );
}

#[test]
fn held_project_rejects_attach_even_when_engine_is_back() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let a = network(1);
    run(&mut driver, 1, Command::Ensure(a));
    drop(driver);
    engine.0.lock().unwrap().unavailable = true;
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    engine.0.lock().unwrap().unavailable = false;
    assert_eq!(
        run(&mut driver, 2, Command::Attach(spec(a, 11))),
        Outcome::Refused(Refusal::Held)
    );
}

#[test]
fn ensure_requires_generation_newer_than_tombstone() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let a = Network {
        generation: n(2),
        ..network(1)
    };
    run(&mut driver, 1, Command::Ensure(a));
    run(&mut driver, 2, Command::Remove(a));
    assert_eq!(
        run(&mut driver, 3, Command::Ensure(a)),
        Outcome::Refused(Refusal::Stale)
    );
    assert_eq!(
        run(
            &mut driver,
            4,
            Command::Ensure(Network {
                generation: n(1),
                ..a
            })
        ),
        Outcome::Refused(Refusal::Stale)
    );
}

#[test]
fn recovery_can_retire_a_stale_undispatched_generation() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let a = network(1);
    engine.0.lock().unwrap().fail_project = Some(a);
    assert_eq!(
        run(&mut driver, 1, Command::Ensure(a)),
        Outcome::Refused(Refusal::Held)
    );
    let mut floors = AuthorityFloors::empty();
    floors.generations.insert(a.project, n(2));
    assert_eq!(
        run_with(&mut driver, 2, Command::Recover, &floors),
        Outcome::Observed(vec![])
    );
    assert_eq!(
        run(&mut driver, 1, Command::Ensure(a)),
        Outcome::Refused(Refusal::Retired)
    );
    assert_eq!(engine.0.lock().unwrap().calls, 0);
}

#[test]
fn queued_dns_reply_cannot_follow_a_reused_address() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let network = network(1);
    run(&mut driver, 1, Command::Ensure(network));
    let (old, address) = attach(
        &mut driver,
        2,
        AttachmentSpec {
            egress: Egress::Outbound,
            ..spec(network, 11)
        },
    );
    assert!(driver.accepts_forwarded_reply(old, address, now(1)));
    assert_eq!(detach(&mut driver, 3, old), Outcome::Detached);
    let (replacement, reused) = attach(
        &mut driver,
        4,
        AttachmentSpec {
            egress: Egress::Outbound,
            ..spec(network, 12)
        },
    );
    assert_eq!(address, reused);
    assert!(!driver.accepts_forwarded_reply(old, address, now(1)));
    assert!(driver.accepts_forwarded_reply(replacement, reused, now(1)));
    run(
        &mut driver,
        5,
        Command::Fence(network, replacement.assignment),
    );
    assert!(!driver.accepts_forwarded_reply(replacement, reused, now(1)));
}

fn with_spare_addresses(dir: &tempfile::TempDir, engine: &Fake) -> ProjectNetworks<Fake> {
    ProjectNetworks::open(
        &dir.path().canonicalize().unwrap(),
        Range {
            project_prefix: 29,
            ..RANGE
        },
        &AuthorityFloors::empty(),
        engine.clone(),
    )
    .unwrap()
}

#[test]
fn ready_and_attach_complete_after_another_port_vanishes() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = with_spare_addresses(&dir, &engine);
    let net = network(1);
    let service = spec(net, 12);
    run(&mut driver, 1, Command::Ensure(net));
    let (client, departed_address) = attach(&mut driver, 2, spec(net, 11));
    let (server, server_address) = attach(&mut driver, 3, service.clone());
    engine
        .0
        .lock()
        .unwrap()
        .vanished
        .insert(client.attachment());

    assert_eq!(
        run(&mut driver, 4, Command::Ready(server, true)),
        Outcome::Updated
    );
    assert_eq!(
        driver.lookup(net, &service.service, now(1)),
        [server_address]
    );
    let (next, new_address) = attach(&mut driver, 5, spec(net, 13));
    assert_ne!(new_address, departed_address);
    assert_eq!(detach(&mut driver, 6, client), Outcome::Detached);
    assert_eq!(detach(&mut driver, 7, next), Outcome::Detached);
    assert_eq!(detach(&mut driver, 8, server), Outcome::Detached);
    assert_eq!(run(&mut driver, 9, Command::Remove(net)), Outcome::Removed);
}

#[test]
fn interrupted_attach_rolls_back_with_another_port_absent() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = with_spare_addresses(&dir, &engine);
    let net = network(1);
    run(&mut driver, 1, Command::Ensure(net));
    let (client, _) = attach(&mut driver, 2, spec(net, 11));
    engine.0.lock().unwrap().partial_attach = true;
    let attach_request = Command::Attach(spec(net, 12));
    assert_eq!(
        run(&mut driver, 3, attach_request.clone()),
        Outcome::Refused(Refusal::Held)
    );
    engine
        .0
        .lock()
        .unwrap()
        .vanished
        .insert(client.attachment());

    drop(driver);
    let mut driver = with_spare_addresses(&dir, &engine);
    assert_eq!(
        run(&mut driver, 3, attach_request),
        Outcome::Refused(Refusal::InvalidTarget)
    );
    assert!(engine.0.lock().unwrap().partial_port.is_none());
    assert_eq!(detach(&mut driver, 4, client), Outcome::Detached);
    assert_eq!(run(&mut driver, 5, Command::Remove(net)), Outcome::Removed);
}

#[test]
fn interrupted_attach_requires_the_new_port_for_positive_confirmation() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = with_spare_addresses(&dir, &engine);
    let net = network(1);
    run(&mut driver, 1, Command::Ensure(net));
    let request = spec(net, 11);
    engine.0.lock().unwrap().lose_reply = true;
    assert_eq!(
        run(&mut driver, 2, Command::Attach(request.clone())),
        Outcome::Refused(Refusal::Held)
    );
    engine.0.lock().unwrap().vanished.insert(request.attachment);

    drop(driver);
    let mut driver = with_spare_addresses(&dir, &engine);
    assert_eq!(
        run(&mut driver, 2, Command::Attach(request)),
        Outcome::Refused(Refusal::InvalidTarget)
    );
    assert_eq!(run(&mut driver, 3, Command::Remove(net)), Outcome::Removed);
}

#[test]
fn another_executions_fence_holds_renewal_only_until_its_local_fence() {
    let dir = directory();
    let engine = Fake::default();
    let floors = AuthorityFloors::empty();
    let mut driver = with_spare_addresses(&dir, &engine);
    let id = network(1);
    run(&mut driver, 1, Command::Ensure(id));
    let mut fenced_spec = spec(id, 11);
    fenced_spec.deadline = Some(now(8_000));
    let mut running_spec = spec(id, 12);
    running_spec.deadline = Some(now(8_000));
    let (fenced_handle, _) = attach(&mut driver, 2, fenced_spec.clone());
    let (running, _) = attach(&mut driver, 3, running_spec);
    let mut fenced = floors.clone();
    fenced.fenced_assignments.insert(fenced_spec.assignment);
    // Control committed a fence for the first execution only. Until that
    // execution's cleanup applies it, the shared controller holds the other.
    for _ in 0..2 {
        assert_eq!(
            driver
                .renew_deadline(running, now(8_000), now(10_000), &fenced)
                .unwrap(),
            Outcome::Refused(Refusal::Held)
        );
    }
    assert_eq!(
        driver
            .execute(
                n(4),
                Command::Fence(id, fenced_spec.assignment),
                None,
                &fenced
            )
            .unwrap(),
        Outcome::Fenced
    );
    assert_eq!(
        driver
            .renew_deadline(running, now(8_000), now(10_000), &fenced)
            .unwrap(),
        Outcome::Updated
    );
    assert_eq!(
        driver
            .renew_deadline(fenced_handle, now(8_000), now(10_000), &fenced)
            .unwrap(),
        Outcome::Refused(Refusal::Expired)
    );
}

#[test]
fn renewal_requires_a_strictly_later_deadline() {
    let dir = directory();
    let engine = Fake::default();
    let floors = AuthorityFloors::empty();
    let mut driver = opened(&dir, &engine, &floors);
    let id = network(1);
    run(&mut driver, 1, Command::Ensure(id));
    let mut requested = spec(id, 12);
    requested.deadline = Some(now(8_000));
    let (handle, _) = attach(&mut driver, 2, requested);
    for earlier_or_same in [now(7_000), now(8_000)] {
        assert_eq!(
            driver
                .renew_deadline(handle, now(8_000), earlier_or_same, &floors)
                .unwrap(),
            Outcome::Refused(Refusal::Expired)
        );
    }
    assert_eq!(
        driver
            .renew_deadline(handle, now(8_000), now(8_001), &floors)
            .unwrap(),
        Outcome::Updated
    );
}

#[test]
fn renewal_requires_the_old_deadline_to_cover_the_dispatch_margin() {
    // The fake engine's clock reads one millisecond.
    for (installed, expected) in [
        (4_000, Outcome::Refused(Refusal::Expired)),
        (4_001, Outcome::Updated),
    ] {
        let dir = directory();
        let engine = Fake::default();
        let floors = AuthorityFloors::empty();
        let mut driver = opened(&dir, &engine, &floors);
        let id = network(1);
        run(&mut driver, 1, Command::Ensure(id));
        let mut requested = spec(id, 12);
        requested.deadline = Some(now(installed));
        let (handle, _) = attach(&mut driver, 2, requested);
        assert_eq!(
            driver
                .renew_deadline(handle, now(installed), now(10_000), &floors)
                .unwrap(),
            expected,
            "installed {installed}"
        );
    }
}

fn dns_query(labels: &[&str]) -> Vec<u8> {
    let mut bytes = vec![1, 2, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in labels {
        bytes.push(label.len() as u8);
        bytes.extend(label.as_bytes());
    }
    bytes.push(0);
    bytes.extend([0, 1, 0, 1]);
    bytes
}

/// A renewal holds the controller for 1.5 s inside the engine, as a native
/// rule rewrite with its read-backs can. Lookups read the published view
/// instead and are answered at once, from the committed deadline the
/// renewal is replacing; the uncommitted one is never served.
#[test]
fn dns_answers_from_the_published_view_while_a_renewal_holds_the_controller() {
    use std::time::{Duration, Instant as Wall};
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let network = network(1);
    run(&mut driver, 1, Command::Ensure(network));
    let deadline = Some(now(8_000));
    let (server, server_address) = attach(
        &mut driver,
        2,
        AttachmentSpec {
            deadline,
            ..spec(network, 11)
        },
    );
    run(&mut driver, 3, Command::Ready(server, true));
    // A project /30 holds one member, which asks for its own service.
    let client_address = server_address;
    let snapshot = driver.dns();
    let query = dns_query(&["web", "cnv"]);
    let answer = |at: u64| match snapshot.view().serve(
        network,
        client_address,
        &query,
        now(at),
        false,
        |view, network, name, now| view.committed(network, name, now, &[server]),
    ) {
        DnsServe::Reply(reply, until) => {
            assert!(
                until.is_some(),
                "the querier's own deadline bounds the reply"
            );
            reply
        }
        _ => panic!("no reply at {at} ms"),
    };
    let addresses = |reply: Vec<u8>| -> Vec<u8> {
        if reply[6..8] == [0, 1] {
            reply[reply.len() - 4..].to_vec()
        } else {
            Vec::new()
        }
    };
    let name = "web".to_owned().try_into().unwrap();
    assert_eq!(
        snapshot.view().ready(network, &name, now(1)),
        [server_address]
    );
    assert_eq!(addresses(answer(1)), server_address.octets());

    let (started, stalled) = std::sync::mpsc::channel();
    engine.0.lock().unwrap().stall = Some((Duration::from_millis(1_500), started));
    let controller = Arc::new(Mutex::new(driver));
    let renewal = {
        let controller = controller.clone();
        std::thread::spawn(move || {
            let mut driver = controller.lock().unwrap();
            let floors = driver.floors.clone();
            driver
                .renew_deadline(server, now(8_000), now(10_000), &floors)
                .unwrap()
        })
    };
    stalled.recv().unwrap();
    let held = Wall::now();
    let mut lookups = 0;
    while held.elapsed() < Duration::from_millis(1_000) {
        assert!(
            controller.try_lock().is_err(),
            "the renewal holds the controller"
        );
        let asked = Wall::now();
        assert_eq!(addresses(answer(1)), server_address.octets());
        assert!(
            asked.elapsed() < Duration::from_millis(250),
            "lookup took {:?}",
            asked.elapsed()
        );
        // The renewed deadline is not committed yet: past the installed one
        // the service is unavailable, not answered.
        assert!(snapshot
            .view()
            .committed(network, &name, now(8_500), &[server])
            .is_none());
        lookups += 1;
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(lookups >= 5, "{lookups} lookups during the renewal");
    assert_eq!(renewal.join().unwrap(), Outcome::Updated);
    assert_eq!(
        snapshot
            .view()
            .committed(network, &name, now(8_500), &[server]),
        Some(vec![server_address])
    );

    // A floor the controller has not refreshed with yet still holds DNS.
    snapshot.fence(&BTreeSet::from([spec(network, 11).assignment]));
    assert!(matches!(
        snapshot.view().serve(
            network,
            client_address,
            &query,
            now(1),
            false,
            |_, _, _, _| None
        ),
        DnsServe::Drop
    ));
    snapshot.fence(&BTreeSet::new());
    assert_eq!(addresses(answer(1)), server_address.octets());
    // Adding to the fenced set keeps what it already holds.
    snapshot.fence(&BTreeSet::from([spec(network, 11).assignment]));
    snapshot.fence_more(&BTreeSet::from([spec(network, 99).assignment]));
    assert!(matches!(
        snapshot.view().serve(
            network,
            client_address,
            &query,
            now(1),
            false,
            |_, _, _, _| None
        ),
        DnsServe::Drop
    ));
    snapshot.fence(&BTreeSet::new());
    assert_eq!(addresses(answer(1)), server_address.octets());

    // Any other operation in flight holds the project's DNS as before.
    let mut driver = controller.lock().unwrap();
    engine.0.lock().unwrap().lose_reply = true;
    assert_eq!(
        run(&mut driver, 4, Command::Ready(server, false)),
        Outcome::Refused(Refusal::Held)
    );
    assert!(matches!(
        snapshot.view().serve(
            network,
            client_address,
            &query,
            now(1),
            false,
            |_, _, _, _| None
        ),
        DnsServe::Drop
    ));
}

/// A floor fencing one member holds operations until the member is fenced
/// locally, but takes only that member out of DNS: the other project
/// resolves throughout, and once the fence completes `lookup` and the view
/// still agree.
#[test]
fn completed_fence_republishes_the_view_for_other_projects() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let (a, b) = (network(1), network(2));
    run(&mut driver, 1, Command::Ensure(a));
    run(&mut driver, 2, Command::Ensure(b));
    let (first, _) = attach(&mut driver, 3, spec(a, 11));
    let (second, address) = attach(&mut driver, 4, spec(b, 21));
    run(&mut driver, 5, Command::Ready(first, true));
    run(&mut driver, 6, Command::Ready(second, true));
    let name: EndpointName = "web".to_owned().try_into().unwrap();
    assert_eq!(driver.dns().view().ready(b, &name, now(1)), [address]);

    let mut floors = driver.floors.clone();
    floors.fenced_assignments.insert(spec(a, 11).assignment);
    driver.refresh_floors(&floors).unwrap();
    assert!(driver.authority_held);
    assert!(driver.dns().view().ready(a, &name, now(1)).is_empty());
    assert!(driver.lookup(a, &name, now(1)).is_empty());
    assert_eq!(driver.dns().view().ready(b, &name, now(1)), [address]);
    assert_eq!(
        run_with(
            &mut driver,
            7,
            Command::Fence(a, spec(a, 11).assignment),
            &floors
        ),
        Outcome::Fenced
    );
    assert!(!driver.authority_held);
    assert!(driver.dns().view().ready(a, &name, now(1)).is_empty());
    assert!(driver.lookup(a, &name, now(1)).is_empty());
    assert_eq!(driver.lookup(b, &name, now(1)), [address]);
    assert_eq!(driver.dns().view().ready(b, &name, now(1)), [address]);
}

/// Each authority guard on the resolver view holds on its own: a held
/// project, a fence pending on a project's network, held authority and a
/// foreign boot clock each answer nothing, while an unaffected project
/// keeps answering.
#[test]
fn the_resolver_view_answers_nothing_without_authority() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let (a, b) = (network(1), network(2));
    run(&mut driver, 1, Command::Ensure(a));
    run(&mut driver, 2, Command::Ensure(b));
    let (first, first_address) = attach(&mut driver, 3, spec(a, 11));
    let (second, second_address) = attach(&mut driver, 4, spec(b, 21));
    run(&mut driver, 5, Command::Ready(first, true));
    run(&mut driver, 6, Command::Ready(second, true));
    let name: EndpointName = "web".to_owned().try_into().unwrap();
    let ready = |driver: &ProjectNetworks<Fake>, network, at: Deadline| {
        driver.dns().view().ready(network, &name, at)
    };
    assert_eq!(ready(&driver, a, now(1)), [first_address]);
    assert_eq!(ready(&driver, b, now(1)), [second_address]);

    // Another boot's clock.
    let foreign = Deadline {
        clock: Uuid::from_u128(193),
        ..now(1)
    };
    assert!(ready(&driver, a, foreign).is_empty());
    assert!(driver.lookup(a, &name, foreign).is_empty());

    // Held authority: a retired network generation holds every project.
    let mut floors = driver.floors.clone();
    floors.retired_networks.insert(a);
    driver.refresh_floors(&floors).unwrap();
    assert!(ready(&driver, a, now(1)).is_empty());
    assert!(ready(&driver, b, now(1)).is_empty());
    assert!(driver.lookup(b, &name, now(1)).is_empty());
    driver.refresh_floors(&AuthorityFloors::empty()).unwrap();
    assert_eq!(ready(&driver, b, now(1)), [second_address]);

    // An unhealthy journal holds every project.
    driver.journal.set_healthy(false);
    driver.publish();
    assert!(ready(&driver, b, now(1)).is_empty());
    assert!(driver.lookup(b, &name, now(1)).is_empty());
    driver.journal.set_healthy(true);
    driver.publish();
    assert_eq!(ready(&driver, b, now(1)), [second_address]);

    // A fence still pending on A's network holds A only.
    engine.0.lock().unwrap().unavailable = true;
    assert_eq!(
        run(&mut driver, 7, Command::Fence(a, spec(a, 11).assignment)),
        Outcome::Refused(Refusal::Held)
    );
    engine.0.lock().unwrap().unavailable = false;
    assert!(ready(&driver, a, now(1)).is_empty());
    assert_eq!(ready(&driver, b, now(1)), [second_address]);
    drop(driver);

    // A held project: B's port vanished, so reopening cannot audit it.
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    run(&mut driver, 1, Command::Ensure(a));
    run(&mut driver, 2, Command::Ensure(b));
    let (first, first_address) = attach(&mut driver, 3, spec(a, 11));
    let (second, _) = attach(&mut driver, 4, spec(b, 21));
    run(&mut driver, 5, Command::Ready(first, true));
    run(&mut driver, 6, Command::Ready(second, true));
    drop(driver);
    engine
        .0
        .lock()
        .unwrap()
        .vanished
        .insert(spec(b, 21).attachment);
    let driver = opened(&dir, &engine, &AuthorityFloors::empty());
    assert!(driver.state.projects[&b.project].held);
    assert!(ready(&driver, b, now(1)).is_empty());
    assert_eq!(ready(&driver, a, now(1)), [first_address]);
}

/// A member's own fence or pending operation takes only that member out of
/// project DNS, as an answer and as a querier; the other members of the
/// project keep resolving, and `lookup` agrees with the published view.
#[test]
fn member_fences_and_operations_silence_only_their_member() {
    let dir = directory();
    let engine = Fake::default();
    let range = Range {
        project_prefix: 28,
        ..RANGE
    };
    let mut driver = ProjectNetworks::open(
        &dir.path().canonicalize().unwrap(),
        range,
        &AuthorityFloors::empty(),
        engine.clone(),
    )
    .unwrap();
    let project = network(1);
    let (web, api): (EndpointName, EndpointName) = (
        "web".to_owned().try_into().unwrap(),
        "api".to_owned().try_into().unwrap(),
    );
    run(&mut driver, 1, Command::Ensure(project));
    let (b, b_address) = attach(
        &mut driver,
        2,
        AttachmentSpec {
            service: api.clone(),
            ..spec(project, 21)
        },
    );
    let (a, a_address) = attach(&mut driver, 3, spec(project, 11));
    run(&mut driver, 4, Command::Ready(b, true));
    run(&mut driver, 5, Command::Ready(a, true));
    let query = |name: &str| dns_query(&[name, "cnv"]);
    // What one name resolves to, from the published view and from lookup,
    // which must agree.
    let names = |driver: &ProjectNetworks<Fake>, name: &EndpointName| {
        let view = driver.dns().view().ready(project, name, now(1));
        assert_eq!(
            view,
            driver.lookup(project, name, now(1)),
            "view and lookup"
        );
        view
    };
    // Whether a querier at `source` gets a reply at all.
    let replies = |driver: &ProjectNetworks<Fake>, source: Ipv4Addr| {
        matches!(
            driver.dns().view().serve(
                project,
                source,
                &query("api"),
                now(1),
                false,
                |view, network, name, now| { Some(view.ready(network, name, now)) }
            ),
            DnsServe::Reply(..)
        )
    };
    let b_resolves = |driver: &ProjectNetworks<Fake>| {
        assert_eq!(names(driver, &api), [b_address]);
        assert!(replies(driver, b_address), "B is answered");
    };
    let a_silent = |driver: &ProjectNetworks<Fake>| {
        assert!(names(driver, &web).is_empty(), "A is never named");
        assert!(!replies(driver, a_address), "A is never answered");
    };
    b_resolves(&driver);
    assert_eq!(names(&driver, &web), [a_address]);
    assert!(replies(&driver, a_address));

    // A pending Ready of A.
    engine.0.lock().unwrap().lose_reply = true;
    assert_eq!(
        run(&mut driver, 6, Command::Ready(a, false)),
        Outcome::Refused(Refusal::Held)
    );
    assert!(matches!(
        driver.state.pending[&project.project].effect,
        Effect::Ready(..)
    ));
    b_resolves(&driver);
    a_silent(&driver);
    run(&mut driver, 7, Command::Recover);
    run(&mut driver, 8, Command::Ready(a, true));
    assert_eq!(names(&driver, &web), [a_address]);

    // A pending Attach of a new member C, which is never named either.
    engine.0.lock().unwrap().lose_reply = true;
    assert_eq!(
        run(&mut driver, 9, Command::Attach(spec(project, 13))),
        Outcome::Refused(Refusal::Held)
    );
    assert!(matches!(
        driver.state.pending[&project.project].effect,
        Effect::Attach(..)
    ));
    b_resolves(&driver);
    assert_eq!(names(&driver, &web), [a_address]);
    assert!(names(&driver, &"web-13".to_owned().try_into().unwrap()).is_empty());
    run(&mut driver, 10, Command::Recover);

    // A floor fencing A, before the controller fences it locally, and the
    // same assignment fenced in the resolver ahead of the controller.
    let mut floors = driver.floors.clone();
    floors
        .fenced_assignments
        .insert(spec(project, 11).assignment);
    driver.refresh_floors(&floors).unwrap();
    b_resolves(&driver);
    a_silent(&driver);
    driver.refresh_floors(&AuthorityFloors::empty()).unwrap();
    assert_eq!(names(&driver, &web), [a_address]);
    driver
        .dns()
        .fence_more(&BTreeSet::from([spec(project, 11).assignment]));
    b_resolves(&driver);
    assert!(driver.dns().view().ready(project, &web, now(1)).is_empty());
    assert!(!replies(&driver, a_address));
    driver.dns().fence(&BTreeSet::new());

    // A's cleanup: its fence pending, then complete, then its detach pending.
    engine.0.lock().unwrap().unavailable = true;
    assert_eq!(
        run(
            &mut driver,
            11,
            Command::Fence(project, spec(project, 11).assignment)
        ),
        Outcome::Refused(Refusal::Held)
    );
    assert!(!driver.state.fences.is_empty(), "the fence is pending");
    engine.0.lock().unwrap().unavailable = false;
    b_resolves(&driver);
    a_silent(&driver);
    run(&mut driver, 12, Command::Recover);
    assert!(driver.state.fences.is_empty(), "the fence completed");
    b_resolves(&driver);
    a_silent(&driver);
    engine.0.lock().unwrap().lose_reply = true;
    assert_eq!(detach(&mut driver, 13, a), Outcome::Refused(Refusal::Held));
    assert!(matches!(
        driver.state.pending[&project.project].effect,
        Effect::Detach(..)
    ));
    b_resolves(&driver);
    a_silent(&driver);
    run(&mut driver, 14, Command::Recover);
    assert!(driver.state.pending.is_empty());
    assert!(!driver.state.projects[&project.project]
        .endpoints
        .contains_key(&a.attachment));
    b_resolves(&driver);
    a_silent(&driver);

    // Ensure and Remove stay project-level. Neither can be pending while a
    // member is live (Ensure needs an absent or removed project, Remove an
    // empty one), so build that state directly.
    let installed = driver.state.projects[&project.project].clone();
    for effect in [
        Effect::Ensure(project, installed.subnet),
        Effect::Remove(project, installed.subnet),
    ] {
        driver.state.pending.insert(
            project.project,
            Pending {
                id: None,
                effect,
                committed: installed.clone(),
                success: Outcome::Updated,
            },
        );
        driver.publish();
        assert!(
            names(&driver, &api).is_empty(),
            "a project-level operation holds B"
        );
        assert!(!replies(&driver, b_address));
    }
    driver.state.pending.clear();
    driver.publish();
    b_resolves(&driver);
    // A removed project keeps no members; a tombstone that did would still
    // answer nothing.
    driver
        .state
        .projects
        .get_mut(&project.project)
        .unwrap()
        .removed = true;
    driver.publish();
    assert!(names(&driver, &api).is_empty(), "a removed project holds B");
    assert!(!replies(&driver, b_address));
}

/// A view filtered by caller-fenced assignments is built once and reused
/// until the controller publishes or the fenced set changes, and each
/// rebuild reflects the change.
#[test]
fn the_filtered_view_is_cached_until_a_publish_or_fence_change() {
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let (a, b) = (network(1), network(2));
    run(&mut driver, 1, Command::Ensure(a));
    run(&mut driver, 2, Command::Ensure(b));
    let (first, _) = attach(&mut driver, 3, spec(a, 11));
    let (second, address) = attach(&mut driver, 4, spec(b, 21));
    run(&mut driver, 5, Command::Ready(first, true));
    run(&mut driver, 6, Command::Ready(second, true));
    let name: EndpointName = "web".to_owned().try_into().unwrap();
    let snapshot = driver.dns();
    snapshot.fence_more(&BTreeSet::from([spec(a, 11).assignment]));
    let filtered = snapshot.view();
    assert!(
        Arc::ptr_eq(&filtered, &snapshot.view()),
        "reused per lookup"
    );
    assert!(filtered.ready(a, &name, now(1)).is_empty());
    assert_eq!(filtered.ready(b, &name, now(1)), [address]);

    driver.publish();
    let republished = snapshot.view();
    assert!(
        !Arc::ptr_eq(&filtered, &republished),
        "a publish rebuilds it"
    );
    assert!(republished.ready(a, &name, now(1)).is_empty());

    snapshot.fence_more(&BTreeSet::from([spec(b, 21).assignment]));
    assert!(
        snapshot.view().ready(b, &name, now(1)).is_empty(),
        "a fence rebuilds it"
    );
    snapshot.unfence(&BTreeSet::from([
        spec(a, 11).assignment,
        spec(b, 21).assignment,
    ]));
    assert_eq!(snapshot.view().ready(b, &name, now(1)), [address]);
    assert!(snapshot.fenced().is_empty());
}

/// Switching a host between local and routed project networks is safe only
/// once it is drained: a journal holding networks of the other mode is
/// refused before recovery, naming them, in both directions.
#[test]
fn a_mode_change_is_refused_until_the_host_is_drained() {
    let reopen = |dir: &tempfile::TempDir, engine: &Fake| {
        ProjectNetworks::open(
            &dir.path().canonicalize().unwrap(),
            RANGE,
            &AuthorityFloors::empty(),
            engine.clone(),
        )
        .map(drop)
    };
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let local = network(1);
    run(&mut driver, 1, Command::Ensure(local));
    drop(driver);
    engine.0.lock().unwrap().routed = true;
    assert!(matches!(
        reopen(&dir, &engine),
        Err(Error::ModeChanged(networks)) if networks == [local]
    ));
    engine.0.lock().unwrap().routed = false;
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    assert_eq!(
        run(&mut driver, 2, Command::Remove(local)),
        Outcome::Removed
    );
    drop(driver);

    engine.0.lock().unwrap().routed = true;
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let routed = network(2);
    let slice = Subnet {
        base: Ipv4Addr::new(10, 128, 0, 64),
        prefix: 26,
    };
    assert_eq!(
        run(&mut driver, 3, Command::EnsureRouted(routed, slice)),
        Outcome::Ensured(slice)
    );
    drop(driver);
    engine.0.lock().unwrap().routed = false;
    assert!(matches!(
        reopen(&dir, &engine),
        Err(Error::ModeChanged(networks)) if networks == [routed]
    ));

    // An interrupted Ensure is only a pending operation, and its bridge may
    // already exist.
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &AuthorityFloors::empty());
    let interrupted = network(3);
    engine.0.lock().unwrap().fail_project = Some(interrupted);
    assert_eq!(
        run(&mut driver, 1, Command::Ensure(interrupted)),
        Outcome::Refused(Refusal::Held)
    );
    assert!(!driver.state.projects.contains_key(&interrupted.project));
    drop(driver);
    engine.0.lock().unwrap().routed = true;
    assert!(matches!(
        reopen(&dir, &engine),
        Err(Error::ModeChanged(networks)) if networks == [interrupted]
    ));
}

fn generation(value: u128, generation: u64) -> Network {
    Network {
        generation: n(generation),
        ..network(value)
    }
}

fn slice(base: [u8; 4]) -> Subnet {
    Subnet {
        base: base.into(),
        prefix: 26,
    }
}

/// Both modes name a host network by its committed slice generation, and
/// control allocates a new slice, with a new generation, only after the host
/// cleans the old one. So a drained host can switch modes and take the same
/// project again in either direction, and the journal decides the cleanup.
#[test]
fn a_drained_host_switches_mode_and_takes_the_same_project_again() {
    let floors = AuthorityFloors::empty();
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &floors);
    let first = generation(1, 5);
    let Outcome::Ensured(local) = run(&mut driver, 1, Command::Ensure(first)) else {
        panic!("local ensure");
    };
    assert!(!local.routed());
    // Control retires slice 5; the journal maps it to the local network.
    let five = slice([10, 128, 0, 64]);
    assert!(driver
        .cleanup_slice(first, five, Some(Ipv4Addr::new(10, 128, 0, 70)), &floors)
        .unwrap());
    assert!(
        engine.0.lock().unwrap().drained.is_empty(),
        "a routed address never backed a local network"
    );
    assert!(driver.cleanup_slice(first, five, None, &floors).unwrap());
    assert!(driver.state.projects[&first.project].removed);
    // The same generation can never come back.
    assert_eq!(
        run(&mut driver, 2, Command::Ensure(first)),
        Outcome::Refused(Refusal::Stale)
    );
    drop(driver);

    engine.0.lock().unwrap().routed = true;
    let mut driver = opened(&dir, &engine, &floors);
    let second = generation(1, 6);
    let six = slice([10, 128, 0, 128]);
    assert_eq!(
        run(&mut driver, 3, Command::EnsureRouted(second, six)),
        Outcome::Ensured(six)
    );
    // A slice that disagrees with the journal for the same generation is a
    // conflict, never cleaned.
    assert!(!driver.cleanup_slice(second, five, None, &floors).unwrap());
    assert!(driver.cleanup_slice(second, six, None, &floors).unwrap());
    drop(driver);

    engine.0.lock().unwrap().routed = false;
    let mut driver = opened(&dir, &engine, &floors);
    let third = generation(1, 7);
    assert!(
        matches!(run(&mut driver, 4, Command::Ensure(third)), Outcome::Ensured(subnet) if !subnet.routed())
    );
}

/// Local cleanup commits, the host crashes before control acknowledges the
/// release, and the operator switches to routed. The routed sweep finds the
/// removed local record of that generation and acknowledges it, though it
/// cannot observe the host namespace. A crash during the removal itself
/// leaves a pending local operation, which refuses the switch.
#[test]
fn a_local_removal_is_acknowledged_after_a_switch_to_routed() {
    let floors = AuthorityFloors::empty();
    let dir = directory();
    let engine = Fake::default();
    let mut driver = opened(&dir, &engine, &floors);
    let network = generation(1, 5);
    let retired = slice([10, 128, 0, 64]);
    assert!(matches!(
        run(&mut driver, 1, Command::Ensure(network)),
        Outcome::Ensured(_)
    ));

    engine.0.lock().unwrap().fail_project = Some(network);
    assert!(!driver
        .cleanup_slice(network, retired, None, &floors)
        .unwrap());
    drop(driver);
    engine.0.lock().unwrap().routed = true;
    let reopen = || {
        ProjectNetworks::open(
            &dir.path().canonicalize().unwrap(),
            RANGE,
            &floors,
            engine.clone(),
        )
    };
    assert!(matches!(reopen(), Err(Error::ModeChanged(networks)) if networks == [network]));

    engine.0.lock().unwrap().routed = false;
    engine.0.lock().unwrap().fail_project = None;
    let mut driver = opened(&dir, &engine, &floors);
    run(&mut driver, 2, Command::Recover);
    assert!(driver
        .cleanup_slice(network, retired, None, &floors)
        .unwrap());
    drop(driver);

    engine.0.lock().unwrap().routed = true;
    let mut driver = reopen().unwrap();
    assert!(driver
        .cleanup_slice(network, retired, None, &floors)
        .unwrap());
    assert!(driver
        .cleanup_slice(
            network,
            retired,
            Some(Ipv4Addr::new(10, 128, 0, 70)),
            &floors
        )
        .unwrap());
    // An older generation the journal has replaced is gone as well.
    let next = generation(1, 6);
    let six = slice([10, 128, 0, 128]);
    assert_eq!(
        run(&mut driver, 3, Command::EnsureRouted(next, six)),
        Outcome::Ensured(six)
    );
    assert!(driver
        .cleanup_slice(generation(1, 4), retired, None, &floors)
        .unwrap());
}
