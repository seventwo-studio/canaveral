//! Reusable contract checks and a portable in-memory driver.

use crate::{
    Architecture, Driver, DriverError, InstanceHandle, Limits, Observation, Probe, Result, VmSpec,
};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LaunchCut {
    AfterIntent,
    AfterSpawnBeforeProcessRecord,
}

/// A fresh or restarted driver must use the same persistent state and installation.
/// The crash hook interrupts the next start at the requested durable boundary.
pub trait Fixture {
    type Driver: Driver;

    fn reopen(&self) -> Self::Driver;
    fn foreign(&self) -> Self::Driver;
    fn spec(&self, id: Uuid) -> VmSpec;
    fn interrupt_launch(&self, cut: LaunchCut);
}

pub fn driver_conformance(fixture: &impl Fixture) {
    use Observation::*;

    let id = Uuid::new_v4();
    let spec = fixture.spec(id);
    let probe = fixture.reopen().probe().unwrap();
    assert!(probe.architectures.contains(&spec.architecture));
    assert!(probe.limits.vcpus >= spec.vcpus);
    assert!(probe.limits.memory_mib >= spec.memory_mib);
    assert!(!probe.driver_version.is_empty());

    let owned = fixture.reopen().prepare(id, &spec).unwrap();
    assert_eq!(fixture.reopen().observe(&owned), Ok(Stopped));
    assert_eq!(fixture.reopen().prepare(id, &spec).unwrap(), owned);
    let mut changed = spec.clone();
    changed.memory_mib += 1;
    assert!(matches!(
        fixture.reopen().prepare(id, &changed),
        Err(DriverError::Refused(_))
    ));
    assert!(matches!(
        fixture.foreign().prepare(id, &spec),
        Err(DriverError::Refused(_))
    ));
    assert_eq!(fixture.reopen().observe(&owned), Ok(Stopped));

    for cut in [
        LaunchCut::AfterIntent,
        LaunchCut::AfterSpawnBeforeProcessRecord,
    ] {
        fixture.interrupt_launch(cut);
        assert!(matches!(
            fixture.reopen().start(&owned),
            Err(DriverError::OutcomeUnknown(_))
        ));
        assert_eq!(fixture.reopen().observe(&owned), Ok(LaunchUnknown));
        fixture.reopen().force_stop(&owned).unwrap();
        assert_eq!(fixture.reopen().observe(&owned), Ok(Stopped));
    }

    fixture.reopen().start(&owned).unwrap();
    assert_eq!(fixture.reopen().observe(&owned), Ok(Running));
    fixture.reopen().start(&owned).unwrap();
    assert_eq!(fixture.reopen().observe(&owned), Ok(Running));
    assert!(matches!(
        fixture.reopen().destroy(&owned),
        Err(DriverError::Refused(_))
    ));
    assert_eq!(fixture.reopen().observe(&owned), Ok(Running));

    let foreign = fixture.foreign();
    assert_eq!(foreign.observe(&owned), Ok(NotOwned));
    for denied in [
        foreign.start(&owned),
        foreign.pause(&owned),
        foreign.resume(&owned),
        foreign.force_stop(&owned),
        foreign.destroy(&owned),
    ] {
        assert!(matches!(denied, Err(DriverError::Refused(_))));
    }
    assert_eq!(fixture.reopen().observe(&owned), Ok(Running));

    fixture.reopen().pause(&owned).unwrap();
    assert_eq!(fixture.reopen().observe(&owned), Ok(Paused));
    fixture.reopen().start(&owned).unwrap();
    assert_eq!(fixture.reopen().observe(&owned), Ok(Paused));
    fixture.reopen().resume(&owned).unwrap();
    assert_eq!(fixture.reopen().observe(&owned), Ok(Running));

    for _ in 0..2 {
        let driver = fixture.reopen();
        let before = Instant::now();
        driver.force_stop(&owned).unwrap();
        assert!(before.elapsed() <= driver.stop_bound());
        assert_eq!(fixture.reopen().observe(&owned), Ok(Stopped));
    }

    fixture.reopen().destroy(&owned).unwrap();
    assert_eq!(fixture.reopen().observe(&owned), Ok(NotOwned));
    let replacement = fixture.reopen().prepare(id, &spec).unwrap();
    assert_ne!(replacement, owned);
    assert_eq!(fixture.reopen().observe(&owned), Ok(NotOwned));
    fixture.reopen().destroy(&replacement).unwrap();
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Operation {
    Probe,
    Prepare,
    Start,
    Pause,
    Resume,
    ForceStop,
    Observe,
    Destroy,
}

struct Instance {
    handle: InstanceHandle,
    spec: VmSpec,
    observation: Observation,
}

#[derive(Default)]
struct State {
    instances: HashMap<Uuid, Instance>,
    errors: HashMap<Operation, DriverError>,
    cut: Option<LaunchCut>,
}

#[derive(Clone)]
pub struct MemoryDriver {
    installation: Uuid,
    state: Arc<Mutex<State>>,
}

impl MemoryDriver {
    pub fn new(installation: Uuid) -> Self {
        Self {
            installation,
            state: Arc::default(),
        }
    }

    pub fn for_installation(&self, installation: Uuid) -> Self {
        Self {
            installation,
            state: self.state.clone(),
        }
    }

    pub fn inject(&self, operation: Operation, error: DriverError) {
        self.state.lock().unwrap().errors.insert(operation, error);
    }

    pub fn interrupt_launch(&self, cut: LaunchCut) {
        self.state.lock().unwrap().cut = Some(cut);
    }

    fn mutate(
        &self,
        handle: &InstanceHandle,
        operation: Operation,
        update: impl FnOnce(&mut Instance, Option<LaunchCut>) -> Result<()>,
    ) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        state.check(operation)?;
        let cut = if operation == Operation::Start {
            state.cut.take()
        } else {
            None
        };
        let instance = state
            .instances
            .get_mut(&handle.id)
            .filter(|instance| self.owns(instance, handle))
            .ok_or(DriverError::Refused("instance not owned"))?;
        update(instance, cut)
    }

    fn owns(&self, instance: &Instance, handle: &InstanceHandle) -> bool {
        handle.installation == self.installation && instance.handle == *handle
    }
}

impl State {
    fn check(&mut self, operation: Operation) -> Result<()> {
        self.errors.remove(&operation).map_or(Ok(()), Err)
    }
}

impl Driver for MemoryDriver {
    fn probe(&self) -> Result<Probe> {
        self.state.lock().unwrap().check(Operation::Probe)?;
        Ok(Probe {
            architectures: vec![Architecture::X86_64, Architecture::Aarch64],
            accelerator_present: false,
            limits: Limits {
                vcpus: 64,
                memory_mib: 1 << 20,
            },
            driver_version: env!("CARGO_PKG_VERSION"),
        })
    }

    fn prepare(&self, id: Uuid, spec: &VmSpec) -> Result<InstanceHandle> {
        let mut state = self.state.lock().unwrap();
        state.check(Operation::Prepare)?;
        if let Some(instance) = state.instances.get(&id) {
            if instance.handle.installation != self.installation || instance.spec != *spec {
                return Err(DriverError::Refused("instance ownership or spec differs"));
            }
            return Ok(instance.handle.clone());
        }
        let handle = InstanceHandle::issue(self.installation, id);
        state.instances.insert(
            id,
            Instance {
                handle: handle.clone(),
                spec: spec.clone(),
                observation: Observation::Stopped,
            },
        );
        Ok(handle)
    }

    fn start(&self, handle: &InstanceHandle) -> Result<()> {
        self.mutate(handle, Operation::Start, |instance, cut| {
            use Observation::*;
            match instance.observation {
                Running | Paused => Ok(()),
                Stopped if cut.is_none() => {
                    instance.observation = Running;
                    Ok(())
                }
                Stopped | LaunchUnknown => {
                    instance.observation = LaunchUnknown;
                    Err(DriverError::OutcomeUnknown("interrupted launch"))
                }
                _ => Err(DriverError::Refused("instance cannot start")),
            }
        })
    }

    fn pause(&self, handle: &InstanceHandle) -> Result<()> {
        self.mutate(handle, Operation::Pause, |instance, _| {
            match instance.observation {
                Observation::Running | Observation::Paused => {
                    instance.observation = Observation::Paused;
                    Ok(())
                }
                _ => Err(DriverError::Refused("instance cannot pause")),
            }
        })
    }

    fn resume(&self, handle: &InstanceHandle) -> Result<()> {
        self.mutate(handle, Operation::Resume, |instance, _| {
            match instance.observation {
                Observation::Running | Observation::Paused => {
                    instance.observation = Observation::Running;
                    Ok(())
                }
                _ => Err(DriverError::Refused("instance cannot resume")),
            }
        })
    }

    fn force_stop(&self, handle: &InstanceHandle) -> Result<()> {
        self.mutate(handle, Operation::ForceStop, |instance, _| {
            instance.observation = Observation::Stopped;
            Ok(())
        })
    }

    fn observe(&self, handle: &InstanceHandle) -> Result<Observation> {
        let mut state = self.state.lock().unwrap();
        state.check(Operation::Observe)?;
        Ok(state
            .instances
            .get(&handle.id)
            .filter(|instance| self.owns(instance, handle))
            .map_or(Observation::NotOwned, |instance| instance.observation))
    }

    fn destroy(&self, handle: &InstanceHandle) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        state.check(Operation::Destroy)?;
        let instance = state
            .instances
            .get(&handle.id)
            .filter(|instance| self.owns(instance, handle))
            .ok_or(DriverError::Refused("instance not owned"))?;
        if !matches!(
            instance.observation,
            Observation::Stopped | Observation::ExitedUnverified
        ) {
            return Err(DriverError::Refused("instance has not exited"));
        }
        state.instances.remove(&handle.id);
        Ok(())
    }

    fn stop_bound(&self) -> Duration {
        Duration::from_secs(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Boot, BootDisk, Network};

    impl Fixture for MemoryDriver {
        type Driver = Self;

        fn reopen(&self) -> Self {
            self.clone()
        }

        fn foreign(&self) -> Self {
            self.for_installation(Uuid::new_v4())
        }

        fn spec(&self, _: Uuid) -> VmSpec {
            VmSpec {
                architecture: Architecture::Aarch64,
                vcpus: 1,
                memory_mib: 512,
                disk: BootDisk {
                    base: "base".into(),
                    sha256: [0; 32],
                },
                boot: Boot::Kernel {
                    kernel: "kernel".into(),
                    initrd: None,
                    command_line: String::new(),
                },
                network: Network::None,
                serial_log: "serial".into(),
                agent_socket: "agent".into(),
            }
        }

        fn interrupt_launch(&self, cut: LaunchCut) {
            self.interrupt_launch(cut);
        }
    }

    #[test]
    fn memory_conforms() {
        driver_conformance(&MemoryDriver::new(Uuid::new_v4()));
    }

    #[test]
    fn failure_injection_is_shared_and_one_shot() {
        let driver = MemoryDriver::new(Uuid::new_v4());
        for error in [
            DriverError::Refused("fixture"),
            DriverError::Failed("fixture"),
            DriverError::OutcomeUnknown("fixture"),
        ] {
            driver.inject(Operation::Probe, error);
            assert_eq!(driver.reopen().probe(), Err(error));
            assert!(driver.probe().is_ok());
        }
    }
}
