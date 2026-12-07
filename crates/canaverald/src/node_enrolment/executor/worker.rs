use super::*;
use canaveral_container::{self as containers, registry, ContainerRuntime};
use canaveral_network as network;
use canaveral_supervisor::{self as ss, renewal as wire};
use canaveral_vm::{InstanceHandle, SupervisorToken, VmState};
use canaverald::control_renewal::roster_from_verified_checkpoint;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    net::Ipv4Addr,
    num::NonZeroU64,
    os::unix::fs::PermissionsExt,
    process::Command,
    sync::Mutex,
};

mod driver;
use driver::{ContainerDriver, Phase};

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Settings {
    organisation: Uuid,
    runtime_root: PathBuf,
    network_root: PathBuf,
    registry_staging: PathBuf,
    containerd_socket: PathBuf,
    containerd_version: String,
    cgroup_parent: PathBuf,
    cpu_millis: u32,
    memory_bytes: u64,
    process_limit: u32,
    image_root: PathBuf,
    image_cache_bytes: u64,
    image_bytes: u64,
    range: network::Range,
    ctr: Tool,
    shim: Tool,
    runc: Tool,
    ip: Tool,
    nsenter: Tool,
    nft: Tool,
    conntrack: Tool,
    unshare: Tool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Tool {
    path: PathBuf,
    sha256: String,
}

impl Tool {
    fn container(&self) -> Result<containers::VerifiedTool, Failure> {
        containers::VerifiedTool::new(self.path.clone(), self.sha256.clone())
            .map_err(|_| local("host_executor_container_tool_unverified"))
    }

    fn network(&self) -> Result<network::Tool, Failure> {
        let bytes = self.sha256.as_bytes();
        let digit = |byte: u8| (byte as char).to_digit(16).map(|digit| digit as u8);
        let mut digest = [0; 32];
        if bytes.len() != 64 {
            return Err(local("host_executor_network_tool_unverified"));
        }
        for (pair, output) in bytes.as_chunks::<2>().0.iter().zip(&mut digest) {
            let high =
                digit(pair[0]).ok_or_else(|| local("host_executor_network_tool_unverified"))?;
            let low =
                digit(pair[1]).ok_or_else(|| local("host_executor_network_tool_unverified"))?;
            *output = high << 4 | low;
        }
        network::Tool::new(self.path.clone(), digest)
            .map_err(|_| local("host_executor_network_tool_unverified"))
    }
}

struct Anonymous;
impl registry::RegistryCredentials for Anonymous {
    fn bearer_login(
        &self,
        _: registry::RegistryProject,
        _: &str,
        _: &str,
        _: &reqwest::Url,
    ) -> Result<Option<registry::RegistryLogin>, registry::PullError> {
        Ok(None)
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cut {
    generation: Uuid,
    attachment: Option<network::AttachmentHandle>,
    attach_issued: bool,
    may_have_started: bool,
    start_confirmed: bool,
    done: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FenceFloor {
    subject: SubjectId,
    fenced: BTreeSet<network::AssignmentId>,
}

struct Host {
    state_dir: PathBuf,
    queue: Queue,
    runtime: Arc<Mutex<containers::Runtime>>,
    network: network::ProjectNetworks<network::Linux>,
    network_floors: network::AuthorityFloors,
    settings: Settings,
    io: tokio::runtime::Runtime,
    #[cfg(all(test, feature = "native-host-fixture"))]
    registry_ca: Option<Vec<u8>>,
}

pub(super) fn container_floors() -> containers::AuthorityFloors {
    containers::AuthorityFloors::new(
        None,
        Default::default(),
        Default::default(),
        Default::default(),
    )
}

fn network_floors() -> network::AuthorityFloors {
    network::AuthorityFloors::new(
        None,
        Default::default(),
        Default::default(),
        Default::default(),
        Default::default(),
    )
}

fn engine_unavailable(_: impl std::fmt::Debug) -> Failure {
    local("host_executor_engine_unavailable")
}

impl Worker {
    pub(crate) async fn run(self) -> Result<(), Failure> {
        tokio::task::spawn_blocking(move || self.run_separately())
            .await
            .map_err(engine_unavailable)?
    }

    fn run_separately(self) -> Result<(), Failure> {
        let (mut host, _owner) = self.build_host()?;
        loop {
            host.pass()?;
            std::thread::sleep(Duration::from_millis(250));
        }
    }

    #[cfg(all(test, feature = "native-host-fixture"))]
    pub(crate) fn run_fixture(
        state_dir: PathBuf,
        queue: PathBuf,
        config: PathBuf,
        ca: Vec<u8>,
    ) -> Result<(), Failure> {
        let (mut host, _owner) = Self {
            state_dir,
            queue,
            config,
        }
        .build_host()?;
        host.registry_ca = Some(ca);
        host.pass()
    }

    fn build_host(self) -> Result<(Host, File), Failure> {
        let settings: Settings =
            load(&self.config)?.ok_or_else(|| local("host_executor_configuration_missing"))?;
        let (subject, _) = member::MemberState::read(&self.state_dir)?
            .ok_or_else(|| local("host_executor_enrolment_missing"))?
            .local_identity()?;
        let queue = Queue::open(self.queue, subject)?;
        let owner = private_file::open_private(&queue.root.join("supervisor.lock"), true)
            .map_err(engine_unavailable)?;
        owner
            .try_lock()
            .map_err(|_| local("host_executor_already_owned"))?;
        let mut network_floors = network_floors();
        if let Some(record) = load::<FenceFloor>(&queue.root.join("fence-floor.json"))? {
            if record.subject != subject || record.fenced.len() > 1024 {
                return Err(local("host_executor_fence_floor_invalid"));
            }
            network_floors.fenced_assignments = record.fenced;
        }
        for dir in [
            &settings.runtime_root,
            &settings.network_root,
            &settings.registry_staging,
        ] {
            private_file::private_state_dir(dir).map_err(engine_unavailable)?;
        }
        let organisation =
            containers::Id::try_from(settings.organisation).map_err(engine_unavailable)?;
        let runtime = containers::Runtime::open(
            &settings.runtime_root,
            containers::ContainerdConfig {
                organisation,
                supervisor_key: None,
                cgroups: containers::CgroupBudget {
                    parent: settings.cgroup_parent.clone(),
                    limits: containers::Limits {
                        cpu_millis: settings.cpu_millis,
                        memory_bytes: settings.memory_bytes,
                        processes: settings.process_limit,
                    },
                },
                image_disk: containers::ImageDiskBudget {
                    root: settings.image_root.clone(),
                    max_cache_bytes: settings.image_cache_bytes,
                    max_image_bytes: settings.image_bytes,
                },
                socket: settings.containerd_socket.clone(),
                version: settings.containerd_version.clone(),
                ctr: settings.ctr.container()?,
                shim: settings.shim.container()?,
                runc: settings.runc.container()?,
            },
            &container_floors(),
        )
        .map_err(|_| local("host_executor_containerd_unavailable"))?;
        let engine = network::Linux::new(network::LinuxConfig {
            ip: settings.ip.network()?,
            nsenter: settings.nsenter.network()?,
            nft: settings.nft.network()?,
            conntrack: settings.conntrack.network()?,
            uplink: None,
            denied: Vec::new(),
            upstream: None,
            dns_port: 53,
        })
        .map_err(|_| local("host_executor_network_engine_unavailable"))?;
        let network = network::ProjectNetworks::open(
            &settings.network_root,
            settings.range,
            &network_floors,
            engine,
        )
        .map_err(|_| local("host_executor_network_journal_unavailable"))?;
        let host = Host {
            state_dir: self.state_dir,
            queue,
            settings,
            io: tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .map_err(engine_unavailable)?,
            runtime: Arc::new(Mutex::new(runtime)),
            network,
            network_floors,
            #[cfg(all(test, feature = "native-host-fixture"))]
            registry_ca: None,
        };
        Ok((host, owner))
    }
}

impl Host {
    fn pass(&mut self) -> Result<(), Failure> {
        let mut paths = Vec::new();
        for row in fs::read_dir(&self.queue.root).map_err(engine_unavailable)? {
            let path = row.map_err(engine_unavailable)?.path();
            if path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with("-intent.json"))
            {
                if paths.len() >= 1024 {
                    return Err(local("host_executor_queue_capacity"));
                }
                paths.push(path);
            }
        }
        paths.sort();
        let mut queued = Vec::new();
        let mut held = false;
        for path in paths {
            let intent: Intent =
                load(&path)?.ok_or_else(|| local("host_executor_intent_missing"))?;
            if self.queue.intent(&intent.dispatch)? != Some(intent.clone()) {
                return Err(local("host_executor_intent_conflict"));
            }
            let work = intent.dispatch.work;
            let cut_file = self.queue.path(work, "execution");
            let Some(cut) = load::<Cut>(&cut_file)? else {
                queued.push((intent, cut_file));
                continue;
            };
            if cut.generation != intent.generation {
                return Err(local("host_executor_generation_conflict"));
            }
            if cut.done {
                continue;
            }
            if let Err(error) = self.run_intent(intent, cut_file, Some(cut)) {
                held = true;
                tracing::warn!(condition = "host_executor_execution_held", %error, "container recovery held");
            }
        }
        // Contain pre-existing work before a control call or a cold pull can
        // block this worker. An unconfirmed run keeps the sole local slot.
        if held {
            return Ok(());
        }
        for (intent, cut_file) in queued {
            if self.refresh_floor(vec![intent.generation]).is_err() {
                continue;
            }
            if let Err(error) = self.run_intent(intent, cut_file, None) {
                tracing::warn!(condition = "host_executor_execution_held", %error, "container execution held");
            }
            break;
        }
        Ok(())
    }

    fn member(&self) -> Result<member::MemberState, Failure> {
        member::MemberState::read(&self.state_dir)?
            .ok_or_else(|| local("host_executor_enrolment_missing"))
    }

    fn refresh_floor(&mut self, executions: Vec<Uuid>) -> Result<(), Failure> {
        if executions.is_empty() {
            return Ok(());
        }
        let member = self.member()?;
        let (subject, key) = member.local_identity()?;
        if subject != self.queue.subject {
            return Err(local("host_executor_enrolment_changed"));
        }
        let (probe, _unused) = mesh::probe_channel();
        let placement::Reply::FenceFloor { fenced, .. } =
            self.io.block_on(member::contact_placement(
                &member,
                &key,
                placement::Request::FenceFloor {
                    nonce: Uuid::new_v4(),
                    executions,
                },
                probe,
            ))?
        else {
            return Err(crypto_error());
        };
        let mut next = self.network_floors.fenced_assignments.clone();
        for id in fenced {
            next.insert(id.try_into().map_err(engine_unavailable)?);
        }
        if next.len() > 1024 {
            return Err(local("host_executor_fence_floor_full"));
        }
        if next != self.network_floors.fenced_assignments {
            save(
                &self.queue.root.join("fence-floor.json"),
                &FenceFloor {
                    subject,
                    fenced: next.clone(),
                },
                true,
            )?;
            self.network_floors.fenced_assignments = next;
        }
        Ok(())
    }

    fn run_intent(
        &mut self,
        intent: Intent,
        cut_file: PathBuf,
        old: Option<Cut>,
    ) -> Result<(), Failure> {
        let work = intent.dispatch.work;
        let Collection::Permanent {
            project,
            resource_kind: PermanentKind::Service,
        } = work.object.collection
        else {
            return Err(local("host_executor_workload_unsupported"));
        };
        if project.organisation_id != self.settings.organisation {
            return Err(local("host_executor_organisation_mismatch"));
        }
        let scope = registry::RegistryProject {
            organisation: project
                .organisation_id
                .try_into()
                .map_err(engine_unavailable)?,
            project: project.project_id.try_into().map_err(engine_unavailable)?,
        };
        let execution = containers::Execution {
            organisation: scope.organisation,
            workload: intent
                .dispatch
                .assignment_id
                .try_into()
                .map_err(engine_unavailable)?,
            generation: NonZeroU64::new(work.generation())
                .ok_or_else(|| local("host_executor_invalid_work"))?,
            slot: work.replica,
            node_incarnation: NonZeroU64::new(work.node().incarnation)
                .ok_or_else(|| local("host_executor_invalid_work"))?,
            permit: Uuid::from_u128(work.permit.id.into())
                .try_into()
                .map_err(engine_unavailable)?,
        };
        if work.permit.id > u64::MAX / 32 - 1 {
            return Err(local("host_executor_invalid_permit"));
        }
        let mut cut = old.unwrap_or(Cut {
            generation: intent.generation,
            attachment: None,
            attach_issued: false,
            may_have_started: false,
            start_confirmed: false,
            done: false,
        });
        let network_id = network::Network {
            project: project.project_id.try_into().map_err(engine_unavailable)?,
            generation: NonZeroU64::MIN,
        };
        let assignment = intent.generation.try_into().map_err(engine_unavailable)?;
        let private = self.queue.root.join(intent.generation.to_string());
        if old.is_some() {
            return self.cleanup(
                &intent, execution, network_id, assignment, &private, &cut_file, &mut cut,
            );
        }
        if self.network_floors.fenced_assignments.contains(&assignment) {
            return Err(local("host_executor_assignment_fenced"));
        }
        let member = self.member()?;
        let (subject, key) = member.local_identity()?;
        if subject != self.queue.subject {
            return Err(local("host_executor_enrolment_changed"));
        }
        let checkpoint = member.verified_checkpoint()?;
        let roster = roster_from_verified_checkpoint(checkpoint).ok_or_else(crypto_error)?;
        let [(&control, _)] = roster.keys.iter().collect::<Vec<_>>().as_slice() else {
            return Err(local("host_executor_requires_single_control_voter"));
        };
        let issuer = checkpoint
            .peers
            .get(&control)
            .ok_or_else(crypto_error)?
            .identity;
        let target = ss::Target {
            installation: subject.installation_id,
            host: subject.node_id,
            workload: intent.dispatch.assignment_id,
        };
        let placement = ss::Placement {
            epoch: EPOCH,
            incarnation: subject.incarnation,
            generation: work.generation(),
        };
        let boot = self.queue.sample().ok_or_else(crypto_error)?.0;
        let policy = roster.policy(wire::LeaseDuration(LEASE_DURATION_NS));
        let config = wire::ConfigurationInput {
            roster: &roster,
            duration: policy.duration,
            authenticated_digest: roster.configuration_digest(policy.duration),
        };

        // This receipt also fences a replaced or partially persisted worker.
        // Never re-run a permit with a leftover execution marker.
        save(&cut_file, &cut, false)?;
        private_file::private_state_dir(&private).map_err(engine_unavailable)?;
        let owner = SupervisorToken::issue();
        let mut store = ss::FileStore::new(private.join("authority"));
        let first = ss::FirstPlacement::from_verified_new_placement(
            ss::AppliedPlacement { target, placement },
            owner,
        )
        .with_renewal_configuration(config)
        .map_err(engine_unavailable)?;
        store.provision(first).map_err(engine_unavailable)?;
        let instance = InstanceHandle::issue(target.installation, target.workload);
        let driver = Arc::new(ContainerDriver {
            instance: instance.clone(),
            generation: intent.generation,
            execution,
            clock: BootClock::open().ok_or_else(crypto_error)?,
            runtime: Arc::clone(&self.runtime),
            owner,
            watchdog: Mutex::new(None),
            network_cutoff: Mutex::new(None),
            phase: Mutex::new(Phase::Empty),
        });
        let mut binding = ss::DriverBinding::recover(
            Arc::clone(&driver),
            &mut store,
            instance,
            ss::Config {
                target,
                boot,
                timing: timing()?,
                protected: true,
                has_other_node: true,
            },
            Duration::from_secs(8),
        )
        .map_err(engine_unavailable)?;
        binding
            .apply_renewal_configuration(Some(config))
            .map_err(engine_unavailable)?;
        let request = binding
            .record_placement_request()
            .map_err(engine_unavailable)?;
        let challenge = first_placement::Claim {
            nonce: Uuid::new_v4(),
            work,
            heartbeat: wire::Heartbeat {
                execution: wire::Execution {
                    target,
                    placement,
                    generation: intent.generation,
                },
                request,
                policy,
                term_floor: roster.id.term,
            },
            retry: false,
        };
        let (probe, _unused) = mesh::probe_channel();
        let reply = self.io.block_on(member::contact_placement(
            &member,
            &key,
            placement::Request::Authorize {
                claim: Box::new(challenge),
            },
            probe,
        ))?;
        let placement::Reply::Authority { grant } = reply else {
            return Err(crypto_error());
        };
        let authority = grant.verify(
            challenge,
            subject,
            NodeActor {
                node_id: control,
                incarnation: issuer.incarnation,
            },
            checkpoint,
        )?;
        if !matches!(
            binding.dispatch(ss::Event::Authority(&authority)).outcome,
            Some(ss::Outcome::Accepted(_))
        ) {
            return Err(local("host_executor_first_placement_refused"));
        }

        let started = self.prepare_and_run(
            &intent,
            scope,
            network_id,
            assignment,
            &private,
            &cut_file,
            &mut cut,
            &driver,
            &mut binding,
        );
        drop(binding);
        driver.fence();
        let cleanup = self.cleanup(
            &intent, execution, network_id, assignment, &private, &cut_file, &mut cut,
        );
        started.and(cleanup)
    }

    #[allow(clippy::too_many_arguments)]
    fn prepare_and_run(
        &mut self,
        intent: &Intent,
        scope: registry::RegistryProject,
        network_id: network::Network,
        assignment: network::AssignmentId,
        private: &Path,
        cut_file: &Path,
        cut: &mut Cut,
        driver: &Arc<ContainerDriver>,
        binding: &mut ss::DriverBinding<'_, ContainerDriver, ss::FileStore>,
    ) -> Result<(), Failure> {
        let (spec, images) = self.io.block_on(self.pull(intent, scope))?;
        let work = intent.dispatch.work;
        let op = |offset| driver.operation(offset).operation;
        let network::Outcome::Ensured(subnet) = self
            .network
            .execute(
                op(6),
                network::Command::Ensure(network_id),
                None,
                &self.network_floors,
            )
            .map_err(engine_unavailable)?
        else {
            return Err(local("host_executor_network_unavailable"));
        };
        let namespace_path = private.join("netns");
        let resolver_path = private.join("resolv.conf");
        self.create_namespace(&namespace_path, &resolver_path, subnet.gateway())?;
        let namespace =
            network::NetNamespace::new(File::open(&namespace_path).map_err(engine_unavailable)?)
                .map_err(engine_unavailable)?;
        let pins = containers::AttachedNetwork::open(
            scope,
            driver.execution,
            &namespace_path,
            &resolver_path,
            subnet.gateway(),
        )
        .map_err(engine_unavailable)?;
        let result = self
            .runtime
            .lock()
            .map_err(engine_unavailable)?
            .create_with_registry_images_and_network(
                scope,
                driver.operation(1),
                spec,
                images,
                pins,
                &container_floors(),
            )
            .map_err(engine_unavailable)?;
        if result != containers::Outcome::Applied(containers::Effect::Create) {
            return Err(local("host_executor_prepare_unconfirmed"));
        }
        let deadline = binding
            .report()
            .authority
            .ok_or_else(|| local("host_executor_lease_unavailable"))?;
        let network_deadline =
            NonZeroU64::new(deadline.due.0 / 1_000_000).ok_or_else(crypto_error)?;
        let cutoff = Instant(network_deadline.get() * 1_000_000);
        cut.attach_issued = true;
        save(cut_file, cut, true)?;
        let network::Outcome::Attached(handle, _) = self
            .network
            .execute(
                op(7),
                network::Command::Attach(network::AttachmentSpec {
                    network: network_id,
                    assignment,
                    attachment: intent.generation.try_into().map_err(engine_unavailable)?,
                    service: format!("svc-{}", work.object.id)
                        .try_into()
                        .map_err(engine_unavailable)?,
                    replica: format!("replica-{}", intent.generation)
                        .try_into()
                        .map_err(engine_unavailable)?,
                    egress: network::Egress::None,
                    deadline: Some(network::Deadline {
                        clock: binding.report().origin.boot,
                        millis: network_deadline,
                    }),
                }),
                Some(&namespace),
                &self.network_floors,
            )
            .map_err(engine_unavailable)?
        else {
            return Err(local("host_executor_attachment_unconfirmed"));
        };
        cut.attachment = Some(handle);
        save(cut_file, cut, true)?;
        self.refresh_floor(vec![intent.generation])?;
        if self.network_floors.fenced_assignments.contains(&assignment) {
            return Err(local("host_executor_assignment_fenced"));
        }
        cut.may_have_started = true;
        save(cut_file, cut, true)?;
        *driver.network_cutoff.lock().map_err(engine_unavailable)? = Some(cutoff.0);
        driver.set_phase(Phase::Prepared)?;
        let started = binding.dispatch(ss::Event::Start);
        if started.report.inventory.state != VmState::Running {
            return Err(local("host_executor_start_unconfirmed"));
        }
        cut.start_confirmed = true;
        save(cut_file, cut, true)?;
        let mut renew = member::HeartbeatWorker::default();
        let mut next = std::time::Instant::now();
        loop {
            let report = binding.dispatch(ss::Event::Tick).report;
            let Some(armed) = report
                .armed
                .filter(|_| report.inventory.state == VmState::Running)
            else {
                return Ok(());
            };
            // Until the network adapter can renew an exact attachment,
            // keep runtime execution within its first kernel cutoff.
            if self.queue.sample().is_none_or(|(_, now)| now >= cutoff) {
                return Ok(());
            }
            self.write_receipt(
                intent,
                report.origin.boot,
                armed.due.min(cutoff),
                RemoteResult::Started,
            )?;
            if std::time::Instant::now() >= next {
                if self.refresh_floor(vec![intent.generation]).is_ok()
                    && self.network_floors.fenced_assignments.contains(&assignment)
                {
                    return Ok(());
                }
                let member = self.member()?;
                let (_, key) = member.local_identity()?;
                if let Ok(heartbeat) = binding.renewal_client().record_request(None) {
                    let response = self.io.block_on(member::submit_heartbeat(
                        &member,
                        &key,
                        heartbeat,
                        self.queue.clock.as_deref(),
                        &mut renew,
                    ));
                    if let Some(response) = response.as_ref() {
                        binding.dispatch(ss::Event::Renewal(response));
                    }
                }
                next = std::time::Instant::now() + Duration::from_secs(4);
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    fn create_namespace(
        &self,
        namespace: &Path,
        resolver: &Path,
        gateway: Ipv4Addr,
    ) -> Result<(), Failure> {
        let _verified = self.settings.unshare.container()?;
        private_file::write_durable(namespace, b"", false).map_err(engine_unavailable)?;
        let mut option = std::ffi::OsString::from("--net=");
        option.push(namespace);
        if !Command::new(&self.settings.unshare.path)
            .env_clear()
            .arg(option)
            .args(["--", "/bin/true"])
            .status()
            .map_err(engine_unavailable)?
            .success()
        {
            return Err(local("host_executor_namespace_unavailable"));
        }
        let resolver_body = format!("nameserver {gateway}\nsearch cnv\n");
        private_file::write_durable(resolver, resolver_body.as_bytes(), false)
            .map_err(engine_unavailable)?;
        fs::set_permissions(resolver, fs::Permissions::from_mode(0o444))
            .map_err(engine_unavailable)?;
        File::open(resolver)
            .and_then(|file| file.sync_all())
            .map_err(engine_unavailable)?;
        Ok(())
    }

    async fn pull(
        &self,
        intent: &Intent,
        scope: registry::RegistryProject,
    ) -> Result<(containers::ReplicaSpec, Vec<registry::PulledImage>), Failure> {
        let PermanentConfig::Service(service) = &intent.dispatch.spec.workload else {
            return Err(local("host_executor_workload_unsupported"));
        };
        let client = self.registry_client(scope)?;
        let mut pulled = BTreeMap::new();
        let mut containers = Vec::new();
        for member in &service.containers {
            if !member.volumes.is_empty()
                || !member.secrets.is_empty()
                || member.resources.gpu_memory_bytes != 0
            {
                return Err(local("host_executor_attached_inputs_unsupported"));
            }
            if let std::collections::btree_map::Entry::Vacant(slot) = pulled.entry(member.image.id)
            {
                let pin = intent
                    .dispatch
                    .images
                    .get(&member.image.id)
                    .ok_or_else(|| local("host_executor_committed_image_missing"))?;
                let resolved =
                    serde_json::from_value(serde_json::to_value(pin).map_err(engine_unavailable)?)
                        .map_err(engine_unavailable)?;
                slot.insert(client.pull(&resolved).await.map_err(engine_unavailable)?);
            }
            let image = &pulled[&member.image.id];
            let launch = image
                .process()
                .ok_or_else(|| local("host_executor_image_process_unsupported"))?;
            containers.push(containers::ContainerSpec {
                name: member.name.clone().try_into().map_err(engine_unavailable)?,
                image: image.image_digest().clone(),
                command: launch.command.clone(),
                environment: launch.environment.clone(),
                limits: containers::Limits {
                    cpu_millis: member
                        .resources
                        .cpu_millicores
                        .try_into()
                        .map_err(engine_unavailable)?,
                    memory_bytes: member.resources.memory_bytes,
                    processes: self.settings.process_limit,
                },
                ports: member
                    .ports
                    .iter()
                    .map(|port| containers::Port {
                        number: port.port,
                        protocol: containers::Protocol::Tcp,
                    })
                    .collect(),
                volumes: Vec::new(),
                secrets: Vec::new(),
            });
        }
        Ok((
            containers::ReplicaSpec { containers },
            pulled.into_values().collect(),
        ))
    }

    fn registry_client(
        &self,
        scope: registry::RegistryProject,
    ) -> Result<registry::RegistryClient, Failure> {
        #[cfg(all(test, feature = "native-host-fixture"))]
        if let Some(ca) = self.registry_ca.as_deref() {
            return registry::RegistryClient::native_fixture(
                scope,
                Arc::new(Anonymous),
                self.settings.registry_staging.clone(),
                registry::PullLimits::default(),
                Some(ca),
            )
            .map_err(engine_unavailable);
        }
        registry::RegistryClient::new(
            scope,
            Arc::new(Anonymous),
            self.settings.registry_staging.clone(),
            registry::PullLimits::default(),
        )
        .map_err(engine_unavailable)
    }

    fn write_receipt(
        &self,
        intent: &Intent,
        boot: Uuid,
        valid_through: Instant,
        result: RemoteResult,
    ) -> Result<(), Failure> {
        let work = intent.dispatch.work;
        save(
            &self.queue.path(work, "receipt"),
            &Receipt {
                work,
                generation: intent.generation,
                boot,
                valid_through,
                result,
            },
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn cleanup(
        &mut self,
        intent: &Intent,
        execution: containers::Execution,
        network_id: network::Network,
        assignment: network::AssignmentId,
        private: &Path,
        cut_file: &Path,
        cut: &mut Cut,
    ) -> Result<(), Failure> {
        let work = intent.dispatch.work;
        let op = |offset| NonZeroU64::new(work.permit.id * 32 + offset).expect("positive op");
        let request = |offset| containers::Request {
            execution,
            operation: op(offset),
        };
        let containment = if cut.may_have_started {
            self.runtime
                .try_lock()
                .map_err(engine_unavailable)
                .and_then(|mut runtime| {
                    runtime
                        .fence_execution(execution)
                        .map_err(engine_unavailable)
                })
        } else {
            Ok(())
        };
        let report = self.write_receipt(intent, Uuid::nil(), Instant(0), RemoteResult::Unknown);
        if cut.attach_issued {
            let fence = self
                .network
                .execute(
                    op(8),
                    network::Command::Fence(network_id, assignment),
                    None,
                    &self.network_floors,
                )
                .map_err(engine_unavailable)?;
            if fence != network::Outcome::Fenced {
                return Err(local("host_executor_network_fence_unconfirmed"));
            }
        }
        containment?;
        report?;
        if cut.may_have_started && !cut.start_confirmed {
            return Err(local("host_executor_start_unconfirmed"));
        }
        let mut runtime = self.runtime.try_lock().map_err(engine_unavailable)?;
        let stopped = runtime
            .stop(request(3), &container_floors())
            .map_err(engine_unavailable)?;
        match stopped {
            containers::Outcome::Applied(containers::Effect::Stop) => {
                let removed = runtime
                    .destroy(request(4), &container_floors())
                    .map_err(engine_unavailable)?;
                if removed != containers::Outcome::Applied(containers::Effect::Destroy) {
                    return Err(local("host_executor_destroy_unconfirmed"));
                }
            }
            containers::Outcome::Refused(containers::Refusal::StaleExecution)
                if !cut.may_have_started => {}
            _ => return Err(local("host_executor_stop_unconfirmed")),
        }
        drop(runtime);
        let attach = match (cut.attach_issued, cut.attachment) {
            (true, None) => self.recover_attachment(op(9), network_id, assignment)?,
            (_, handle) => handle,
        };
        if let Some(handle) = attach {
            let detached = self
                .network
                .execute(
                    op(10),
                    network::Command::Detach(
                        handle,
                        network::DetachProof {
                            retired: handle,
                            evidence: op(4),
                        },
                    ),
                    None,
                    &self.network_floors,
                )
                .map_err(engine_unavailable)?;
            if detached != network::Outcome::Detached {
                return Err(local("host_executor_detach_unconfirmed"));
            }
        }
        let namespace = private.join("netns");
        if namespace.exists() {
            match rustix::mount::unmount(&namespace, rustix::mount::UnmountFlags::empty()) {
                Ok(()) | Err(rustix::io::Errno::INVAL) => {}
                Err(error) => return Err(engine_unavailable(error)),
            }
            private_file::remove_durable(&namespace).map_err(engine_unavailable)?;
        }
        cut.done = true;
        save(cut_file, cut, true)?;
        Ok(())
    }
    fn recover_attachment(
        &mut self,
        operation: NonZeroU64,
        network_id: network::Network,
        assignment: network::AssignmentId,
    ) -> Result<Option<network::AttachmentHandle>, Failure> {
        let unknown = || local("host_executor_attachment_inventory_unconfirmed");
        let network::Outcome::Observed(inventory) = self
            .network
            .execute(
                operation,
                network::Command::Recover,
                None,
                &self.network_floors,
            )
            .map_err(engine_unavailable)?
        else {
            return Err(unknown());
        };
        let project = inventory
            .iter()
            .find(|item| item.network == network_id && !item.held)
            .ok_or_else(unknown)?;
        Ok(project
            .endpoints
            .iter()
            .find(|endpoint| endpoint.spec.assignment == assignment)
            .map(|endpoint| endpoint.handle))
    }
}

fn timing() -> Result<ss::Timing, Failure> {
    ss::Timing::new(ss::TimingLimits {
        fast_rate_ppm: 1_001_000,
        max_duration_ns: LEASE_DURATION_NS,
        initiation_real_ns: 500_000_000,
        completion_host_ns: 8_000_000_000,
        lost_host_ns: 250_000_000,
        timer_quantum_ns: 25_000_000,
    })
    .map_err(engine_unavailable)
}
