use crate::{auth, now, ApiResult, ChangeSignal};
use canaveral_domain::*;
use canaveral_store::{Identity, SqliteStore};
use std::{path::Path, process::Command as Process, time::Duration};
use uuid::Uuid;

const HEARTBEAT: Duration = Duration::from_secs(15);

/// Only a local control-plane bootstrap can construct this identity.
#[derive(Clone, Copy)]
pub struct NodeIdentity(NodeActor);

impl NodeIdentity {
    /// The in-memory bootstrap uses an installation-local node ID.
    pub const TRANSIENT_NODE_ID: Uuid = Uuid::nil();

    /// The caller loads this identity from a validated, durable local
    /// replica marker and its enrolled signing identity.
    pub fn from_local_replica(actor: NodeActor) -> Self {
        Self(actor)
    }

    pub fn actor(self) -> NodeActor {
        self.0
    }
}

pub struct Bootstrap {
    pub node: NodeIdentity,
    /// Present only on the startup that committed the initialisation.
    pub setup_credential: Option<String>,
}

pub async fn initialise(
    store: &impl Store,
    state_directory: &Path,
    installation_name: &str,
    node_name: &str,
    host_enabled: bool,
) -> Result<Bootstrap, ErrorCode> {
    initialise_inner(
        store,
        state_directory,
        installation_name,
        node_name,
        host_enabled,
        Identity {
            installation_id: Uuid::new_v4(),
            node_id: NodeIdentity::TRANSIENT_NODE_ID,
        },
        |_| Ok(()),
    )
    .await
    .map_err(|error| error.0)
}

/// Prepare delivery of the bootstrap token before committing its verifier.
pub async fn initialise_durable(
    store: &SqliteStore,
    state_directory: &Path,
    installation_name: &str,
    node_name: &str,
    host_enabled: bool,
    prepare_setup: impl FnOnce(&str) -> Result<(), ErrorCode>,
) -> Result<Bootstrap, ErrorCode> {
    initialise_inner(
        store,
        state_directory,
        installation_name,
        node_name,
        host_enabled,
        store.identity(),
        prepare_setup,
    )
    .await
    .map_err(|error| error.0)
}

async fn initialise_inner(
    store: &impl Store,
    state_directory: &Path,
    installation_name: &str,
    node_name: &str,
    host_enabled: bool,
    identity: Identity,
    prepare_setup: impl FnOnce(&str) -> Result<(), ErrorCode>,
) -> ApiResult<Bootstrap> {
    if let Some(node) = local_node(store, identity.node_id).await? {
        return Ok(Bootstrap {
            node,
            setup_credential: None,
        });
    }
    let token = auth::generate(CredentialKind::Setup)?;
    let at = now();
    let inventory = inventory(state_directory, host_enabled).await?;
    prepare_setup(&token)?;
    let result = propose_at(
        store,
        Actor::Internal,
        at,
        Mutation::Initialise {
            installation_id: identity.installation_id,
            node_id: identity.node_id,
            installation_name: installation_name.to_owned(),
            node_name: node_name.to_owned(),
            inventory,
            operator_setup: SetupGrant {
                id: Uuid::new_v4(),
                verifier: auth::token_verifier(CredentialKind::Setup, &token, ErrorCode::Internal)?,
                expires_at: issuer_deadline(at, MAX_SETUP_LIFETIME).ok_or(ErrorCode::Internal)?,
            },
        },
    )
    .await?;
    match result {
        Applied::Resource(Resource::Node(node)) => Ok(Bootstrap {
            node: NodeIdentity(NodeActor {
                node_id: node.id,
                incarnation: node.cluster.incarnation,
            }),
            setup_credential: Some(token),
        }),
        Applied::Empty => Ok(Bootstrap {
            node: local_node(store, identity.node_id)
                .await?
                .ok_or(ErrorCode::Internal)?,
            setup_credential: None,
        }),
        _ => Err(ErrorCode::Internal.into()),
    }
}

async fn local_node(store: &impl Store, node_id: Uuid) -> ApiResult<Option<NodeIdentity>> {
    match store
        .read(Query {
            actor: Actor::Internal,
            at: now(),
            kind: QueryKind::LocalNode { node_id },
        })
        .await?
    {
        Ok(Versioned {
            value: View::Resource(Resource::Node(node)),
            ..
        }) => Ok(Some(NodeIdentity(NodeActor {
            node_id: node.id,
            incarnation: node.cluster.incarnation,
        }))),
        Err(ErrorCode::NotFound) => Ok(None),
        Err(error) => Err(error.into()),
        _ => Err(ErrorCode::Internal.into()),
    }
}

async fn propose_at(
    store: &impl Store,
    actor: Actor,
    at: Timestamp,
    mutation: Mutation,
) -> ApiResult<Applied> {
    let Outcome::V1(result) = store
        .propose(Command::V2(CommandV2 {
            actor,
            at,
            operation: None,
            if_match: None,
            mutation,
        }))
        .await?;
    match result {
        Applied::Rejected(code) => Err(code.into()),
        outcome => Ok(outcome),
    }
}

impl NodeIdentity {
    /// Supervised local host role. The identity can report only its own inventory.
    pub async fn report(
        self,
        store: &impl Store,
        state_directory: &Path,
        changes: Option<ChangeSignal>,
    ) {
        let mut timer = tokio::time::interval(HEARTBEAT);
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            timer.tick().await;
            let result = async {
                let inventory = inventory(state_directory, true).await?;
                propose_at(
                    store,
                    Actor::Node(self.0),
                    now(),
                    Mutation::ReportInventory {
                        node_id: self.0.node_id,
                        incarnation: self.0.incarnation,
                        inventory,
                    },
                )
                .await
            }
            .await;
            match result {
                Ok(Applied::Resource(_)) => {
                    if let Some(signal) = &changes {
                        signal.notify();
                    }
                }
                Err(error) => tracing::warn!(code = error.0.code(), "node inventory report failed"),
                _ => {}
            }
        }
    }
}

pub async fn inventory(directory: &Path, probes: bool) -> Result<NodeInventory, ErrorCode> {
    let path = directory.to_owned();
    tokio::task::spawn_blocking(move || probe(&path, probes))
        .await
        .map_err(|_| ErrorCode::Internal)
}

fn output(command: &mut Process) -> Option<String> {
    let output = command.env("LC_ALL", "C").output().ok()?;
    output.status.success().then_some(())?;
    Some(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn disk(directory: &Path) -> Option<DiskInventory> {
    let report = output(Process::new("/bin/df").args(["-kP"]).arg(directory))
        .or_else(|| output(Process::new("/usr/bin/df").args(["-kP"]).arg(directory)))?;
    let mut columns = report.lines().nth(1)?.split_whitespace().skip(1);
    let total: u64 = columns.next()?.parse().ok()?;
    let available: u64 = columns.nth(1)?.parse().ok()?;
    Some(DiskInventory {
        total_bytes: total.checked_mul(1024)?,
        available_bytes: available.checked_mul(1024)?,
    })
}

#[cfg(target_os = "macos")]
fn diagnostics() -> (u64, Option<String>, Option<String>, VirtualisationInventory) {
    fn sysctl(key: &str) -> Option<String> {
        output(Process::new("/usr/sbin/sysctl").args(["-n", key]))
    }
    (
        sysctl("hw.memsize")
            .and_then(|memory| memory.parse().ok())
            .unwrap_or_default(),
        output(Process::new("/usr/bin/sw_vers").arg("-productName")),
        output(Process::new("/usr/bin/sw_vers").arg("-productVersion")),
        VirtualisationInventory {
            kvm: None,
            apple_virtualization: sysctl("kern.hv_support").map(|value| value == "1"),
            nested: None,
            windows_uefi: None,
            windows_vtpm: None,
        },
    )
}

#[cfg(target_os = "linux")]
fn diagnostics() -> (u64, Option<String>, Option<String>, VirtualisationInventory) {
    let memory = std::fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|contents| {
            let value: u64 = contents
                .lines()
                .find_map(|line| line.strip_prefix("MemTotal:"))?
                .split_whitespace()
                .next()?
                .parse()
                .ok()?;
            value.checked_mul(1024)
        })
        .unwrap_or_default();
    let os = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
    let value = |key| {
        os.lines().find_map(|line| {
            let (name, value) = line.split_once('=')?;
            (name == key).then(|| value.trim_matches('"').to_owned())
        })
    };
    let nested = ["kvm_intel", "kvm_amd"].into_iter().find_map(|driver| {
        let value =
            std::fs::read_to_string(format!("/sys/module/{driver}/parameters/nested")).ok()?;
        match value.trim() {
            "Y" | "1" => Some(true),
            "N" | "0" => Some(false),
            _ => None,
        }
    });
    (
        memory,
        value("NAME"),
        value("VERSION_ID"),
        VirtualisationInventory {
            kvm: Some(Path::new("/dev/kvm").exists()),
            apple_virtualization: None,
            nested,
            windows_uefi: None,
            windows_vtpm: None,
        },
    )
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
compile_error!("Canaveral nodes require macOS or Linux");

fn probe(directory: &Path, probes: bool) -> NodeInventory {
    let platform = if cfg!(target_os = "macos") {
        HostPlatform::Macos
    } else {
        HostPlatform::Linux
    };
    let at = now();
    let (memory_bytes, os_name, os_version, virtualisation, disk, health) = if probes {
        let (memory, os_name, os_version, virtualisation) = diagnostics();
        let disk = disk(directory);
        let healthy = memory > 0 && disk.as_ref().is_some_and(|disk| disk.available_bytes > 0);
        (
            memory,
            os_name,
            os_version,
            Some(virtualisation),
            disk,
            Some(NodeHealth {
                healthy,
                reported_at: at,
            }),
        )
    } else {
        (0, None, None, None, None, None)
    };
    let logical_cpus = std::thread::available_parallelism()
        .map_or(1, |count| u32::try_from(count.get()).unwrap_or(u32::MAX));
    NodeInventory {
        platform,
        architecture: std::env::consts::ARCH.to_owned(),
        logical_cpus,
        memory_bytes,
        gpu_memory_bytes: None,
        reported_at: at,
        os_name,
        os_version,
        virtualisation,
        disk,
        health,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bootstrap_setup_keeps_the_issuer_margin() {
        let store = MemoryStore::default();
        let state_directory = tempfile::tempdir().unwrap();
        let setup = initialise(
            &store,
            state_directory.path(),
            "Installation",
            "Node",
            false,
        )
        .await
        .unwrap()
        .setup_credential
        .unwrap();
        let actor = Actor::Setup(CredentialKind::Setup.verifier(&setup).unwrap());
        let View::Clock(issued) = store
            .read(Query {
                actor: Actor::Internal,
                at: 0,
                kind: QueryKind::Clock,
            })
            .await
            .unwrap()
            .unwrap()
            .value
        else {
            panic!("missing committed clock");
        };
        let check = || {
            store.read(Query {
                actor,
                at: u64::MAX,
                kind: QueryKind::CheckSetup,
            })
        };
        // Fast-forward the nominal lifetime, then commit two real clock ticks
        // using the maximum interval that could have accrued before issuance.
        testing::advance_memory_fixture_clock(&store, issued + 86_400);
        testing::tick_to(&store, issued + 86_409).await;
        assert_eq!(check().await.unwrap().unwrap().value, View::SetupUsable);
        testing::tick_to(&store, issued + 86_410).await;
        assert!(matches!(
            check().await,
            Ok(Err(ErrorCode::InvalidCredentials))
        ));
    }
}
