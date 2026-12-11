use super::*;
use canaveral_store::{
    replication::{ReplicationOptions, TlsTransport},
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

impl BootstrapReplica {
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
        let saved = load::<Provision>(&path)?;
        let fresh = saved.is_none();
        let provision = match saved {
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
                if bind.is_some() {
                    return Err(local("a standalone store cannot set a replication address"));
                }
                // Existing standalone databases retain their existing opener.
                return Ok(None);
            }
            None => {
                if present(&directory.join(CA_FILE))? {
                    return Err(local("local control authority has no replica provisioning"));
                }
                let Some(bind) = bind else {
                    return Ok(None);
                };
                Provision {
                    marker: StoreMarker {
                        installation_id: Uuid::new_v4(),
                        node_id: Uuid::new_v4(),
                        epoch: EPOCH,
                    },
                    bind,
                    node_key: STANDARD.encode(key()?.serialize_der()),
                    ready: false,
                }
            }
        };
        if provision.marker.epoch != EPOCH {
            return Err(local("replication epoch conflicts with local provisioning"));
        }
        if bind.is_some_and(|address| address != provision.bind) {
            return Err(local(
                "replication bind is fixed at creation; omit the setting or use the saved address",
            ));
        }
        // Existing replicas created with an ephemeral loopback port can reopen.
        if provision.bind.ip().is_unspecified() || (fresh && provision.bind.port() == 0) {
            return Err(local(
                "replication bind requires a specific IP address and a nonzero port",
            ));
        }
        if fresh {
            save(&path, &provision, false)?;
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
    ) -> Result<SqliteStore, Failure> {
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
        let transport = TlsTransport::bind(
            self.provision.bind,
            roots(std::slice::from_ref(&self.authority.certificate))?,
            vec![leaf_der(&certificate.certificate)?],
            pkcs8(&key),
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
        if !matches!(store.is_sole_voter().await, Ok(true)) {
            let _ = store.shutdown().await;
            return Err(local(
                "replica provisioning requires a committed sole voter",
            ));
        }
        if recorded.is_none() {
            if let Err(error) = save(&identity_path, &ReplicaMarker::from(store.marker()), false) {
                let _ = store.shutdown().await;
                return Err(error);
            }
        }
        Ok(store)
    }

    pub(crate) async fn publish(
        &mut self,
        directory: &Path,
        store: &SqliteStore,
        signal: Option<&ChangeSignal>,
    ) -> Result<(), Failure> {
        let ca = &self.authority;
        let committed = super::cluster(store).await?;
        let node = committed
            .nodes
            .iter()
            .find(|node| {
                node.id == ca.node.node_id
                    && node.cluster.incarnation == ca.node.incarnation
                    && node.cluster.state == NodeState::Active
                    && node.cluster.roles.control
            })
            .ok_or_else(crypto_error)?;
        match &node.cluster.control_ca {
            Some(published) if published != &ca.certificate => return Err(crypto_error()),
            Some(_) if self.provision.ready => return Ok(()),
            Some(_) => {}
            None if self.provision.ready => return Err(crypto_error()),
            None => {
                propose(
                    store,
                    signal,
                    Actor::Node(ca.node),
                    Mutation::PublishControlCa {
                        node: ca.node,
                        ca: ca.certificate.clone(),
                    },
                    Some(Operation {
                        id: Uuid::new_v4(),
                        fingerprint: Fingerprint::of(ca.certificate.fingerprint().as_bytes()),
                    }),
                )
                .await?;
            }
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
