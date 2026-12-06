use super::*;
use canaveral_store::{
    replication::{EnrolledPeers, LogPosition, ReplicationOptions, TlsTransport},
    OpenError, OpenOptions, SnapshotLimits, StoreMarker,
};
use std::io::ErrorKind;

pub(crate) const BOOTSTRAP_FILE: &str = "replica-bootstrap.json";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Provision {
    marker: StoreMarker,
    bind: SocketAddr,
    node_key: String,
    ready: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    enrolment: Option<EnrolmentAddresses>,
}

#[derive(Clone, Copy, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct EnrolmentAddresses {
    bind: SocketAddr,
    advertise: Option<SocketAddr>,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReplicaMarker {
    installation_id: Uuid,
    node_id: Uuid,
    epoch: u64,
    replicated: bool,
}

impl From<StoreMarker> for ReplicaMarker {
    fn from(marker: StoreMarker) -> Self {
        Self {
            installation_id: marker.installation_id,
            node_id: marker.node_id,
            epoch: marker.epoch,
            replicated: true,
        }
    }
}

/// Credentials are written before SQLite is created. The ready bit is set
/// before serving, so a missing database is never interpreted as a fresh node.
pub(crate) struct BootstrapReplica {
    provision: Provision,
    authority: Authority,
}

pub(crate) struct ReplicaTransport {
    transport: Arc<TlsTransport>,
    subject: SubjectId,
    key: KeyPair,
    lifetime: u64,
}

impl ReplicaTransport {
    /// Applied state narrows transport authority. It is not a public read
    /// and is never used to attest a trust checkpoint to another process.
    pub(crate) async fn refresh(
        &self,
        store: &SqliteStore,
        bootstrap: &BootstrapReplica,
        signal: Option<&ChangeSignal>,
    ) {
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut changes = signal.map(ChangeSignal::subscribe);
        let mut previous = None;
        let mut renew_at = 0;
        let mut cursor = None;
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = async {
                    if let Some(changes) = &mut changes { let _ = changes.changed().await; }
                    else { std::future::pending::<()>().await; }
                } => {}
            }
            let mut authorities = Vec::new();
            let mut pins = EnrolledPeers::new();
            if let Ok(Some(applied)) = store.applied_control_snapshot().await {
                if cursor.replace(applied.cursor) != Some(applied.cursor) {
                    if let Some(signal) = signal {
                        signal.notify();
                    }
                }
                let local = applied.peers.get(&self.subject.node_id);
                let revision = applied.membership;
                let position = LogPosition {
                    term: revision.term,
                    leader: revision.leader,
                    index: revision.index,
                };
                let evidence = store.committed_trust_evidence(position).await;
                if let Ok(evidence) = evidence {
                    if local
                        .is_some_and(|peer| peer.identity == self.subject.replication_identity())
                        && evidence.configuration.peers == applied.peers
                    {
                        authorities.extend(evidence.trust_bundle.into_values());
                        for node in applied
                            .nodes
                            .into_iter()
                            .filter(|node| node.cluster.state == NodeState::Active)
                        {
                            let Some(peer) = applied.peers.get(&node.id) else {
                                continue;
                            };
                            if peer.identity.incarnation != node.cluster.incarnation {
                                continue;
                            }
                            if let Some(spki) = node
                                .cluster
                                .identity
                                .enrolment_public_key
                                .and_then(|encoded| STANDARD.decode(encoded).ok())
                            {
                                pins.insert(peer.identity, spki);
                            }
                        }
                    }
                }
            }
            if authorities.is_empty() {
                // Preserve a structurally valid TLS configuration with no
                // admitted peers while local state is absent or unreadable.
                authorities.push(bootstrap.authority.certificate.clone());
                pins.clear();
            }
            let current = now();
            let changed = previous
                .as_ref()
                .is_none_or(|(roots, peers)| roots != &authorities || peers != &pins);
            if !changed && current < renew_at {
                continue;
            }
            let update = (|| {
                let ca = &bootstrap.authority;
                let own = ca.issue(self.subject, &self.key, self.lifetime)?;
                let trust = roots(&authorities)?;
                self.transport
                    .replace_enrolment(
                        trust,
                        leaf_der(&own.certificate)?,
                        pkcs8(&self.key),
                        pins.clone(),
                    )
                    .map_err(|_| crypto_error())
            })();
            if update.is_ok() {
                renew_at = current + self.lifetime / 2;
                previous = Some((authorities, pins));
            } else {
                tracing::warn!("could not refresh local replication credentials");
            }
        }
    }
}

impl BootstrapReplica {
    pub(crate) fn enrolment_bind(
        &self,
        requested: Option<SocketAddr>,
        advertise: Option<SocketAddr>,
    ) -> Result<Option<SocketAddr>, Failure> {
        let Some(recorded) = self.provision.enrolment else {
            return Ok(requested);
        };
        let bind_changed = requested.is_some_and(|bind| {
            bind.ip() != recorded.bind.ip()
                || (bind.port() != 0 && bind.port() != recorded.bind.port())
        });
        if bind_changed || advertise.is_some_and(|address| Some(address) != recorded.advertise) {
            return Err(local(
                "enrolment addresses differ from the committed configuration",
            ));
        }
        Ok(Some(recorded.bind))
    }

    pub(crate) fn record_enrolment(
        &mut self,
        directory: &Path,
        bound: Option<SocketAddr>,
        advertise: Option<SocketAddr>,
    ) -> Result<Vec<SocketAddr>, Failure> {
        if self.provision.enrolment.is_none() && !self.provision.ready {
            if let Some(bind) = bound {
                let advertise = advertise.or_else(|| (!bind.ip().is_unspecified()).then_some(bind));
                self.provision.enrolment = Some(EnrolmentAddresses { bind, advertise });
                save(&directory.join(BOOTSTRAP_FILE), &self.provision, true)?;
            }
        }
        Ok(self
            .provision
            .enrolment
            .and_then(|addresses| addresses.advertise)
            .into_iter()
            .collect())
    }

    pub(crate) fn reopened_identity(&self) -> Option<canaverald::NodeIdentity> {
        self.provision
            .ready
            .then(|| canaverald::NodeIdentity::from_local_replica(self.authority.node))
    }

    pub(crate) fn prepare(
        directory: &Path,
        database: &Path,
        bind: Option<SocketAddr>,
    ) -> Result<Option<Self>, Failure> {
        let path = directory.join(BOOTSTRAP_FILE);
        let provision = match load::<Provision>(&path)? {
            Some(provision) => provision,
            None if present(&directory.join("identity.json"))? || present(database)? => {
                let marker = load::<serde_json::Value>(&directory.join("identity.json"))?;
                if marker
                    .as_ref()
                    .is_some_and(|value| value["replicated"] == true)
                    || (marker.is_none() && present(&directory.join(CA_FILE))?)
                {
                    return Err(local("replicated store provisioning is missing"));
                }
                // Older single-node databases retain their existing opener.
                return Ok(None);
            }
            None => {
                if present(&directory.join(CA_FILE))? {
                    return Err(local("local control authority has no replica provisioning"));
                }
                let provision = Provision {
                    marker: StoreMarker {
                        installation_id: Uuid::new_v4(),
                        node_id: Uuid::new_v4(),
                        epoch: EPOCH,
                    },
                    bind: bind.unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 0))),
                    node_key: STANDARD.encode(key()?.serialize_der()),
                    ready: false,
                    enrolment: None,
                };
                save(&path, &provision, false)?;
                provision
            }
        };
        if provision.marker.epoch != EPOCH
            || bind.is_some_and(|address| address != provision.bind)
            || provision.bind.ip().is_unspecified()
        {
            return Err(local(
                "replication address or epoch conflicts with local provisioning",
            ));
        }

        let actor = NodeActor {
            node_id: provision.marker.node_id,
            incarnation: 1,
        };
        let ca_file = directory.join(CA_FILE);
        let authority = match load::<Authority>(&ca_file)? {
            Some(authority)
                if authority.node == actor
                    && authority.installation == provision.marker.installation_id =>
            {
                authority
            }
            None if !provision.ready && !present(database)? => {
                let authority = Authority::generate(actor, provision.marker.installation_id)?;
                save(&ca_file, &authority, false)?;
                authority
            }
            _ => {
                return Err(local(
                    "replica control CA does not match local provisioning",
                ))
            }
        };
        Ok(Some(Self {
            provision,
            authority,
        }))
    }

    pub(crate) async fn open(
        &self,
        directory: &Path,
        database: &Path,
        snapshot_limits: SnapshotLimits,
        lifetime: u64,
        enrolment_endpoints: Vec<SocketAddr>,
    ) -> Result<(SqliteStore, ReplicaTransport), Failure> {
        let marker = self.provision.marker;
        let identity_path = directory.join("identity.json");
        let recorded = load::<ReplicaMarker>(&identity_path)?;
        if let Some(recorded) = &recorded {
            if recorded.installation_id != marker.installation_id
                || recorded.node_id != marker.node_id
                || recorded.epoch != marker.epoch
                || !recorded.replicated
            {
                return Err(local(
                    "replica store identity marker conflicts with local provisioning",
                ));
            }
        } else if self.provision.ready {
            return Err(local("replica store identity marker is missing"));
        }
        let key = key_from_base64(&self.provision.node_key)?;
        let subject = SubjectId {
            installation_id: marker.installation_id,
            node_id: marker.node_id,
            incarnation: self.authority.node.incarnation,
        };
        let certificate = self.authority.issue(subject, &key, lifetime)?;
        let transport = TlsTransport::bind_enrolled(
            self.provision.bind,
            roots(std::slice::from_ref(&self.authority.certificate))?,
            leaf_der(&certificate.certificate)?,
            pkcs8(&key),
            EnrolledPeers::new(),
        )
        .await
        .map_err(|error| Failure::Startup(error.to_string()))?;
        let transport = Arc::new(transport);
        let options = || {
            let mut options = ReplicationOptions::new(transport.clone());
            if self.provision.bind.port() != 0 {
                options.advertised_addresses.push(self.provision.bind);
            }
            options.snapshot_limits = snapshot_limits;
            options.bootstrap_ca = Some(self.authority.certificate.clone());
            options.bootstrap_leaf_spki = Some(rcgen::PublicKeyData::subject_public_key_info(&key));
            options
                .bootstrap_control_endpoints
                .clone_from(&enrolment_endpoints);
            options
        };
        let create = || OpenOptions {
            installation_id: Some(marker.installation_id),
            node_id: Some(marker.node_id),
        };
        let store = if present(database)? || self.provision.ready || recorded.is_some() {
            match SqliteStore::open_replicated(database, marker, options()).await {
                Err(OpenError::BootstrapPending) if !self.provision.ready => {
                    SqliteStore::create_replicated(database, create(), options()).await
                }
                result => result,
            }
        } else {
            let parent = database.parent().ok_or_else(crypto_error)?;
            private_file::private_state_dir(parent)
                .map_err(|_| local("could not create replica store directory"))?;
            SqliteStore::create_replicated(database, create(), options()).await
        }
        .map_err(|error| Failure::Startup(error.to_string()))?;
        if recorded.is_none() {
            if let Err(error) = save(&identity_path, &ReplicaMarker::from(store.marker()), false) {
                let _ = store.shutdown().await;
                return Err(error);
            }
        }
        Ok((
            store,
            ReplicaTransport {
                transport,
                subject,
                key,
                lifetime,
            },
        ))
    }

    pub(crate) async fn publish(
        &mut self,
        directory: &Path,
        store: &SqliteStore,
        signal: Option<&ChangeSignal>,
    ) -> Result<(), Failure> {
        if self.provision.ready {
            return Ok(());
        }
        let ca = &self.authority;
        let committed = store
            .read_control_snapshot()
            .await
            .map_err(|_| Failure::Api(ErrorCode::Unavailable))?
            .ok_or_else(crypto_error)?;
        if !matches!(committed.voters.as_slice(), [sole] if sole.len() == 1 && sole.contains(&ca.node.node_id))
        {
            return Err(local(
                "bootstrap provisioning requires the committed sole voter",
            ));
        }
        let node = committed
            .nodes
            .iter()
            .find(|node| {
                node.id == ca.node.node_id && node.cluster.incarnation == ca.node.incarnation
            })
            .ok_or_else(crypto_error)?;
        let public = public_key(&key_from_base64(&self.provision.node_key)?);
        if node
            .cluster
            .control_ca
            .as_ref()
            .is_some_and(|published| published != &ca.certificate)
            || node
                .cluster
                .identity
                .enrolment_public_key
                .as_ref()
                .is_some_and(|enrolled| enrolled != &public)
        {
            return Err(crypto_error());
        }
        if node.cluster.control_ca.is_none() || node.cluster.identity.enrolment_public_key.is_none()
        {
            propose(
                store,
                signal,
                Actor::Node(ca.node),
                Mutation::PublishControlCa {
                    node: ca.node,
                    ca: ca.certificate.clone(),
                    enrolment_public_key: Some(public),
                },
                Some(Operation {
                    id: Uuid::new_v4(),
                    fingerprint: Fingerprint::of(ca.certificate.fingerprint().as_bytes()),
                }),
            )
            .await?;
        }
        self.provision.ready = true;
        save(&directory.join(BOOTSTRAP_FILE), &self.provision, true)
    }
}

fn present(path: &Path) -> Result<bool, Failure> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(_) => Err(local("could not inspect replica state")),
    }
}
