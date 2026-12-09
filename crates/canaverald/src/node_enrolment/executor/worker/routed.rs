use super::*;

pub(super) type Installed = Arc<Mutex<BTreeSet<(NodeActor, canaveral_mesh::ProjectPrefix)>>>;

/// How often the DNS thread re-reads the prefixes the mesh reports
/// installed, on its own timer and never behind a cleanup sweep.
pub(super) const PREFIX_REFRESH: Duration = Duration::from_millis(250);

/// The refresh the DNS thread runs every [`PREFIX_REFRESH`] on a routed
/// host. The status read re-checks the gate and kernel deadline against the
/// live clock, so remote addresses stop being answered within that period
/// of the mesh's gate or deadline lapsing.
pub(super) fn prefix_refresh(host: &Host) -> Option<impl Fn() + Send + Sync + 'static> {
    let runtime = host.settings.routed_network.as_ref()?.mesh_runtime.clone();
    let (state, installed) = (host.state_dir.clone(), host.mesh_prefixes.clone());
    Some(move || {
        let current = mesh::installed_project_prefixes(&runtime, &state);
        if let Ok(mut held) = installed.lock() {
            *held = current;
        }
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Settings {
    namespace: PathBuf,
    pub(super) interface: String,
    mesh_runtime: PathBuf,
    project_guard: PathBuf,
}

impl Settings {
    pub(super) fn namespace(&self) -> Result<network::NetNamespace, Failure> {
        if !self.namespace.is_absolute()
            || !self.mesh_runtime.is_absolute()
            || !self.project_guard.is_absolute()
        {
            return Err(local("host_executor_network_namespace_invalid"));
        }
        private_file::private_state_dir(&self.mesh_runtime).map_err(engine_unavailable)?;
        let parent = self.project_guard.parent().ok_or_else(crypto_error)?;
        private_file::private_state_dir(parent).map_err(engine_unavailable)?;
        network::NetNamespace::new(File::open(&self.namespace).map_err(engine_unavailable)?)
            .map_err(engine_unavailable)
    }
}

pub(super) struct Binding {
    pub(super) network: network::Network,
    pub(super) subnet: network::Subnet,
    pub(super) address: Ipv4Addr,
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct Retirement {
    project: ProjectScope,
    generation: Version,
    retirement: Option<Version>,
}

type Pending = BTreeMap<Retirement, std::time::Instant>;

#[derive(Default)]
pub(super) struct Sweep {
    job: Option<std::thread::JoinHandle<Option<Pending>>>,
    next: Option<std::time::Instant>,
    pending: Pending,
}

impl Sweep {
    pub(super) fn poll(&mut self, host: &Host, stopping: bool) -> Result<(), Failure> {
        if self.job.as_ref().is_some_and(|job| job.is_finished()) {
            self.pending = self
                .job
                .take()
                .unwrap()
                .join()
                .ok()
                .flatten()
                .unwrap_or_default();
        }
        let now = std::time::Instant::now();
        if stopping || self.job.is_some() || self.next.is_some_and(|next| now < next) {
            return Ok(());
        }
        self.next = Some(now + Duration::from_secs(2));
        let host = host.clone();
        let mut pending = std::mem::take(&mut self.pending);
        self.job = Some(
            threads::spawn("host-project-cleanup", move || {
                if let Err(error) = host.sweep_networks(&mut pending) {
                    tracing::debug!(%error, "project network cleanup deferred");
                }
                pending
            })
            .map_err(engine_unavailable)?,
        );
        Ok(())
    }

    pub(super) fn idle(&self) -> bool {
        self.job.is_none()
    }
}

impl Host {
    fn network_sync(
        &self,
        change: Option<placement::NetworkChange>,
        work: Option<PermanentWork>,
    ) -> Result<(Vec<HostProjectNetwork>, Option<Ipv4Addr>), Failure> {
        let member = self.member()?;
        let (subject, key) = member.local_identity()?;
        if subject != self.queue.subject {
            return Err(local("host_executor_enrolment_changed"));
        }
        let request = placement::Request::NetworkSync {
            nonce: Uuid::new_v4(),
            change,
            member: work,
        };
        let (probe, _unused) = mesh::probe_channel();
        let reply = threads::bounded(
            &self.io,
            Duration::from_secs(2),
            member::contact_placement(&member, &key, request, probe),
        )?;
        let placement::Reply::NetworkSync {
            networks,
            member_address,
            ..
        } = reply
        else {
            return Err(crypto_error());
        };
        Ok((networks, member_address))
    }

    pub(super) fn routed_binding(
        &self,
        work: PermanentWork,
        project_id: network::ProjectId,
    ) -> Result<Binding, Failure> {
        let project = work.object.collection.project().ok_or_else(crypto_error)?;
        let (networks, address) = self.network_sync(None, Some(work))?;
        let address = address.ok_or_else(|| local("host_executor_network_binding_unconfirmed"))?;
        let slice = networks
            .into_iter()
            .find(|network| network.project == project && !network.slice.empty)
            .map(|network| network.slice)
            .ok_or_else(|| local("host_executor_network_binding_unconfirmed"))?;
        if slice.node != work.node() {
            return Err(crypto_error());
        }
        let subnet = network::Subnet {
            base: slice.base,
            prefix: slice.prefix,
        };
        if !subnet.routed() || !subnet.usable(address) {
            return Err(crypto_error());
        }
        Ok(Binding {
            network: network::Network {
                project: project_id,
                generation: NonZeroU64::new(slice.generation).ok_or_else(crypto_error)?,
            },
            subnet,
            address,
        })
    }

    pub(super) fn activate_routed(
        &self,
        work: PermanentWork,
        binding: &Binding,
    ) -> Result<(), Failure> {
        let settings = self
            .settings
            .routed_network
            .as_ref()
            .ok_or_else(crypto_error)?;
        let (boot, identity) = self
            .networks()?
            .controller
            .routed_boundary(binding.subnet)
            .map_err(|_| local("host_executor_project_network_range_conflict"))?;
        save(
            &settings.project_guard,
            &mesh::ProjectGuard {
                boot,
                device: identity.device,
                inode: identity.inode,
            },
            true,
        )?;
        let generation = binding.network.generation.get();
        let project = work.object.collection.project().ok_or_else(crypto_error)?;
        self.network_sync(
            Some(placement::NetworkChange::Activate {
                project,
                generation,
                range_base: self.settings.range.base,
                range_prefix: self.settings.range.prefix,
            }),
            None,
        )?;
        Ok(())
    }

    fn sweep_networks(&self, pending: &mut Pending) -> Result<(), Failure> {
        let (networks, _) = self.network_sync(None, None)?;
        let now = std::time::Instant::now();
        let mut visible = BTreeMap::new();
        for entry in networks {
            let subnet = network::Subnet {
                base: entry.slice.base,
                prefix: entry.slice.prefix,
            };
            if !subnet.routed() || entry.slice.generation == 0 {
                return Err(crypto_error());
            }
            let key = Retirement {
                project: entry.project,
                generation: entry.slice.generation,
                retirement: None,
            };
            if entry.slice.empty {
                visible.insert(key, (subnet, None));
                continue;
            }
            for retired in entry.retired {
                if retired.generation != key.generation || !subnet.usable(retired.address) {
                    return Err(crypto_error());
                }
                visible.insert(
                    Retirement {
                        retirement: Some(retired.retirement),
                        ..key
                    },
                    (subnet, Some(retired.address)),
                );
            }
        }
        pending.retain(|key, _| visible.contains_key(key));
        for key in visible.keys() {
            pending.entry(*key).or_insert(now);
        }
        // Every old remote result expires within three seconds of its request
        // send time. Starting the wait after seeing the commit is conservative,
        // and a process crash restarts that wait.
        let mut due: Vec<_> = pending
            .iter()
            .filter(|(_, observed)| now.duration_since(**observed) >= Duration::from_secs(3))
            .map(|(&key, &observed)| (key, observed))
            .collect();
        due.sort_unstable_by_key(|(_, observed)| *observed);
        for (key, _) in due.into_iter().take(4) {
            let project = key
                .project
                .project_id
                .try_into()
                .map_err(engine_unavailable)?;
            let routed = self.settings.routed_network.is_some();
            let id = network::Network {
                project,
                generation: if routed {
                    NonZeroU64::new(key.generation).ok_or_else(crypto_error)?
                } else {
                    NonZeroU64::MIN
                },
            };
            let (subnet, address) = visible[&key];
            let clean = {
                let mut managed = self.networks()?;
                let Networks { controller, floors } = &mut *managed;
                if routed {
                    controller.cleanup_routed(id, subnet, address, floors)
                } else if address.is_none() {
                    controller.cleanup_local_project(id, floors)
                } else {
                    // A legacy local address is from the disjoint local
                    // pool, so it has never backed this routed address.
                    Ok(true)
                }
                .map_err(engine_unavailable)?
            };
            if clean {
                self.network_sync(
                    Some(placement::NetworkChange::Cleanup {
                        project: key.project,
                        generation: key.generation,
                        retirement: key.retirement,
                    }),
                    None,
                )?;
                pending.remove(&key);
            }
        }
        Ok(())
    }
}
