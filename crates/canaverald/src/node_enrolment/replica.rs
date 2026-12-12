use super::*;
use canaveral_store::{
    replication::{
        Configuration, EnrolledPeers, MembershipChange, Peer, ReplicationOptions, Revision,
        TlsTransport,
    },
    OpenError, OpenOptions, SnapshotLimits, StoreMarker,
};
use std::io::ErrorKind;
use tokio::net::TcpListener;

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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    admission: Option<Checkpoint>,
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
    ordinary_renewal: canaverald::control_features::OrdinaryRenewal,
    provision: Provision,
    authority: Authority,
    listener: Option<TcpListener>,
}

async fn bind_replica(address: SocketAddr) -> Result<TcpListener, Failure> {
    TcpListener::bind(address)
        .await
        .map_err(|error| Failure::Startup(format!("replication listener {address}: {error}")))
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
        let mut trust = store.applied_trust();
        let mut renew_at = 0;
        let mut cursor = None;
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                _ = trust.changed() => {}
                _ = async {
                    if let Some(changes) = &mut changes { let _ = changes.changed().await; }
                    else { std::future::pending::<()>().await; }
                } => {}
            }
            if let Ok(Some(applied)) = store.applied_control_snapshot().await {
                if cursor.replace(applied.cursor) != Some(applied.cursor) {
                    if let Some(signal) = signal {
                        signal.notify();
                    }
                }
            }
            let current = now();
            if current < renew_at {
                continue;
            }
            let applied = trust.borrow_and_update();
            let ca = &bootstrap.authority;
            if !applied
                .issuers
                .get(&self.subject.node_id)
                .is_some_and(|(identity, issuer)| {
                    *identity == self.subject.replication_identity() && *issuer == ca.certificate
                })
            {
                continue;
            }
            // The store owns peer admission and updates it with each commit.
            // Renewal preserves that applied trust configuration.
            let update = (|| {
                let own = ca.issue(self.subject, &self.key, self.lifetime)?;
                self.transport
                    .replace_enrolment(
                        roots(std::slice::from_ref(&ca.certificate))?,
                        leaf_der(&own.certificate)?,
                        pkcs8(&self.key),
                        EnrolledPeers::new(),
                    )
                    .map_err(|_| crypto_error())
            })();
            if update.is_ok() {
                renew_at = current + self.lifetime / 2;
            } else {
                tracing::warn!("could not renew local replication credentials");
            }
        }
    }
}

impl BootstrapReplica {
    pub(crate) async fn collect_checkpoint(
        store: &SqliteStore,
        directory: &Path,
        position: canaveral_store::replication::LogPosition,
    ) -> Result<BTreeMap<Uuid, Vec<u8>>, canaverald::MembershipRefusal> {
        use canaverald::control_membership::ArchiveFailure;
        use canaverald::control_proof;
        let failure = |reason, missing_signers| ArchiveFailure {
            position,
            reason,
            missing_signers,
        };
        let evidence = store
            .committed_trust_evidence(position)
            .await
            .map_err(|_| failure("evidence_unavailable", BTreeMap::new()))?;
        if !evidence.archived_signatures.is_empty() {
            return Ok(evidence.archived_signatures);
        }
        let anchor = control_proof::predecessor_checkpoint(&evidence)
            .map_err(|_| failure("invalid_evidence", BTreeMap::new()))?
            .ok_or(ErrorCode::InvalidRequest)?;
        let mut proof = control_proof::proof_from_evidence(evidence)
            .map_err(|_| failure("invalid_evidence", BTreeMap::new()))?;
        let sets = if anchor.voter_sets.len() == 2 && proof.checkpoint.voter_sets.len() == 1 {
            &proof.checkpoint.voter_sets
        } else {
            &anchor.voter_sets
        };
        let eligible: std::collections::BTreeSet<_> = sets.iter().flatten().copied().collect();
        let all_missing = |reason| eligible.iter().map(|&id| (id, reason)).collect();
        let authority = load::<Authority>(&directory.join(CA_FILE))
            .ok()
            .flatten()
            .ok_or_else(|| failure("local_ca_unavailable", all_missing("collector_unavailable")))?;
        let provision = load::<Provision>(&directory.join(BOOTSTRAP_FILE))
            .ok()
            .flatten()
            .ok_or_else(|| {
                failure(
                    "local_key_unavailable",
                    all_missing("collector_unavailable"),
                )
            })?;
        let signer = authority.node.node_id;
        let mut missing = BTreeMap::new();
        if eligible.contains(&signer) {
            let key = key_from_base64(&authority.private_key).map_err(|_| {
                failure("local_ca_unavailable", all_missing("collector_unavailable"))
            })?;
            match control_proof::attest(store, &proof.checkpoint, signer, &key).await {
                Ok(signature) => {
                    proof.signatures.insert(signer, signature);
                }
                Err(_) => {
                    missing.insert(signer, "local_signature_unavailable");
                }
            }
        }
        if proof.verify(&anchor).is_ok() {
            return Ok(proof.signatures);
        }
        let key = key_from_base64(&provision.node_key).map_err(|_| {
            failure(
                "local_key_unavailable",
                all_missing("collector_unavailable"),
            )
        })?;
        let issued = Arc::new(
            authority
                .issue(
                    SubjectId {
                        installation_id: authority.installation,
                        node_id: signer,
                        incarnation: authority.node.incarnation,
                    },
                    &key,
                    CERTIFICATE_SECONDS,
                )
                .map_err(|_| {
                    failure("local_ca_unavailable", all_missing("collector_unavailable"))
                })?,
        );
        let key = Arc::new(provision.node_key);
        let mut queries = JoinSet::new();
        for id in eligible.iter().copied().filter(|id| *id != signer) {
            let (Some(addresses), Some(root)) =
                (anchor.endpoints.get(&id), anchor.authorities.get(&id))
            else {
                missing.insert(id, "no_signing_endpoint");
                continue;
            };
            if addresses.is_empty() {
                missing.insert(id, "no_signing_endpoint");
                continue;
            }
            missing.insert(id, "deadline");
            let addresses = addresses.clone();
            let root = root.clone();
            let issued = Arc::clone(&issued);
            let key = Arc::clone(&key);
            let anchor = anchor.position;
            queries.spawn(async move {
                let result = async {
                    let key = key_from_base64(&key).map_err(|_| "collector_unavailable")?;
                    let mut stream =
                        super::super::member::connect(&addresses, &[root], Some((&key, &issued)))
                            .await
                            .map_err(|_| "unreachable")?;
                    write_frame(&mut stream, &Request::Checkpoint { anchor }, REQUEST_LIMIT)
                        .await
                        .map_err(|_| "unreachable")?;
                    match read_frame(&mut stream, REPLY_LIMIT)
                        .await
                        .map_err(|_| "invalid_reply")?
                    {
                        Reply::Checkpoint { proof: Some(proof) } => Ok(proof),
                        Reply::Checkpoint { proof: None }
                        | Reply::Rejected {
                            code: ErrorCode::Unavailable,
                        } => Err("checkpoint_not_ready"),
                        Reply::Rejected { .. } => Err("signer_refused"),
                        _ => Err("invalid_reply"),
                    }
                }
                .await;
                (id, result)
            });
        }
        let collected = tokio::time::timeout(DEADLINE, async {
            while let Some(reply) = queries.join_next().await {
                let Ok((id, candidate)) = reply else { continue };
                let candidate = match candidate {
                    Ok(proof) => proof,
                    Err(reason) => {
                        missing.insert(id, reason);
                        continue;
                    }
                };
                missing.insert(id, "invalid_signature");
                if candidate.checkpoint == proof.checkpoint {
                    for signer in candidate.signatures.keys().copied() {
                        if eligible.contains(&signer)
                            && candidate.has_valid_signature(&anchor, signer)
                        {
                            proof
                                .signatures
                                .entry(signer)
                                .or_insert_with(|| candidate.signatures[&signer].clone());
                        }
                    }
                    if proof.verify(&anchor).is_ok() {
                        return true;
                    }
                }
            }
            false
        })
        .await;
        if matches!(collected, Ok(true)) {
            return Ok(proof.signatures);
        }
        missing.retain(|id, _| !proof.signatures.contains_key(id));
        let reason = if collected.is_err() {
            "deadline"
        } else {
            "signer_quorum_unavailable"
        };
        Err(failure(reason, missing).into())
    }

    pub(crate) fn has_provision(directory: &Path) -> Result<bool, Failure> {
        present(&directory.join(BOOTSTRAP_FILE))
    }

    pub(crate) fn is_first_voter(directory: &Path) -> Result<bool, Failure> {
        Ok(load::<Provision>(&directory.join(BOOTSTRAP_FILE))?
            .is_some_and(|provision| provision.admission.is_none()))
    }

    pub(crate) fn is_bootstrap(&self) -> bool {
        self.provision.admission.is_none()
    }

    pub(crate) async fn host_member(
        &self,
        directory: &Path,
        store: &SqliteStore,
    ) -> Result<MemberState, HostEnrolmentFailure> {
        let subject = SubjectId {
            installation_id: self.authority.installation,
            node_id: self.authority.node.node_id,
            incarnation: self.authority.node.incarnation,
        };
        let checkpoint = control_proof::current(store)
            .await
            .map_err(|_| HostEnrolmentFailure::Retry(Failure::Api(ErrorCode::Unavailable)))?;
        let key = key_from_base64(&self.provision.node_key)?;
        self.check_host_checkpoint(&checkpoint, &key)?;
        MemberState::bootstrap(directory, subject, &self.provision.node_key, checkpoint).await
    }

    fn check_host_checkpoint(&self, checkpoint: &Checkpoint, key: &KeyPair) -> Result<(), Failure> {
        let node = self.authority.node.node_id;
        if self.is_bootstrap()
            && matches!(checkpoint.voter_sets.as_slice(), [sole] if sole.len() == 1 && sole.contains(&node))
            && checkpoint.authorities.get(&node) == Some(&self.authority.certificate)
            && checkpoint.leaf_pins.get(&node) == Some(&key.subject_public_key_info())
        {
            Ok(())
        } else {
            Err(local(
                "first voter host identity does not match the checkpoint",
            ))
        }
    }

    pub(crate) fn learner_request(
        directory: &Path,
        bind: SocketAddr,
        endpoints: Vec<SocketAddr>,
    ) -> Result<serde_json::Value, Failure> {
        if bind.ip().is_unspecified()
            || bind.port() == 0
            || endpoints.len() > 16
            || endpoints
                .iter()
                .any(|address| address.port() == 0 || address.ip().is_unspecified())
        {
            return Err(local(
                "control admission requires concrete advertised addresses",
            ));
        }
        let _lock = super::super::lock_state(directory)?;
        let member = MemberState::read(directory)?
            .ok_or_else(|| local("control admission requires an enrolled node"))?;
        let (subject, key) = member.local_identity()?;
        let path = directory.join(CA_FILE);
        let authority = match load::<Authority>(&path)? {
            Some(authority)
                if authority.node == subject.actor()
                    && authority.installation == subject.installation_id =>
            {
                authority
            }
            Some(_) => {
                return Err(local(
                    "control authority belongs to a different incarnation",
                ))
            }
            None => {
                let authority = Authority::generate(subject.actor(), subject.installation_id)?;
                save(&path, &authority, false)?;
                authority
            }
        };
        serde_json::to_value(MembershipChange::AddLearner {
            peer: Peer {
                identity: subject.replication_identity(),
                addresses: vec![bind],
            },
            ca: authority.certificate,
            endpoints,
            leaf_spki: Some(key.subject_public_key_info()),
        })
        .map_err(|_| crypto_error())
    }

    pub(crate) async fn prepare_learner(
        directory: &Path,
        database: &Path,
        bind: Option<SocketAddr>,
        mut member: MemberState,
    ) -> Result<Self, Failure> {
        let (subject, key) = member.local_identity()?;
        let path = directory.join(BOOTSTRAP_FILE);
        let (provision, listener) = if let Some(recorded) = load::<Provision>(&path)? {
            let listener = bind_replica(recorded.bind).await?;
            (recorded, listener)
        } else {
            if present(database)? || present(&directory.join("identity.json"))? {
                return Err(local("learner replica provisioning is missing"));
            }
            let bind = bind
                .filter(|address| address.port() != 0 && !address.ip().is_unspecified())
                .ok_or_else(|| {
                    local("learner startup requires --replication-bind with a concrete address")
                })?;
            let listener = bind_replica(bind).await?;
            let admission = member.control_admission(directory).await?;
            let identity = subject.replication_identity();
            if admission
                .peers
                .get(&subject.node_id)
                .is_none_or(|peer| peer.identity != identity || !peer.addresses.contains(&bind))
                || admission
                    .voter_sets
                    .iter()
                    .any(|voters| voters.contains(&subject.node_id))
                || admission.leaf_pins.get(&subject.node_id) != Some(&key.subject_public_key_info())
                || !admission.authorities.contains_key(&subject.node_id)
            {
                return Err(local(
                    "verified checkpoint does not admit this learner key and address",
                ));
            }
            let provision = Provision {
                marker: StoreMarker {
                    installation_id: subject.installation_id,
                    node_id: subject.node_id,
                    epoch: identity.epoch,
                },
                bind,
                node_key: STANDARD.encode(key.serialize_der()),
                ready: false,
                enrolment: None,
                admission: Some(admission),
            };
            save(&path, &provision, false)?;
            (provision, listener)
        };
        let authority = load::<Authority>(&directory.join(CA_FILE))?
            .ok_or_else(|| local("learner control authority is missing"))?;
        if provision.marker.installation_id != subject.installation_id
            || provision.marker.node_id != subject.node_id
            || bind.is_some_and(|bind| bind != provision.bind)
            || authority.node != subject.actor()
            || authority.installation != subject.installation_id
            || provision.node_key != STANDARD.encode(key.serialize_der())
            || provision.admission.as_ref().is_none_or(|admission| {
                admission.authorities.get(&subject.node_id) != Some(&authority.certificate)
            })
        {
            return Err(local(
                "learner provisioning does not match the enrolled identity",
            ));
        }
        Ok(Self {
            ordinary_renewal: Default::default(),
            provision,
            authority,
            listener: Some(listener),
        })
    }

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
        (self.provision.ready || self.provision.admission.is_some())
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
                    enrolment: None,
                    admission: None,
                }
            }
        };
        if provision.marker.epoch != EPOCH {
            return Err(local("replication epoch conflicts with local provisioning"));
        }
        if !fresh && bind.is_some_and(|address| address != provision.bind) {
            return Err(local(
                "replication bind is fixed at creation; omit the setting or use the saved address",
            ));
        }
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
            ordinary_renewal: Default::default(),
            provision,
            authority,
            listener: None,
        }))
    }

    pub(crate) fn set_ordinary_renewal(
        &mut self,
        feature: canaverald::control_features::OrdinaryRenewal,
    ) {
        self.ordinary_renewal = feature;
    }

    pub(crate) async fn open(
        &mut self,
        directory: &Path,
        database: &Path,
        snapshot_limits: SnapshotLimits,
        lifetime: u64,
        enrolment_endpoints: Vec<SocketAddr>,
        api_address: Option<SocketAddr>,
    ) -> Result<(SqliteStore, ReplicaTransport), Failure> {
        if !self.provision.ready && self.provision.admission.is_none() && api_address.is_none() {
            return Err(local(
                "first voter provisioning requires a concrete API address",
            ));
        }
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
        let listener = match self.listener.take() {
            Some(listener) => listener,
            None => bind_replica(self.provision.bind).await?,
        };
        let transport = TlsTransport::from_enrolled_listener(
            listener,
            roots(std::slice::from_ref(&self.authority.certificate))?,
            leaf_der(&certificate.certificate)?,
            pkcs8(&key),
            EnrolledPeers::new(),
        )
        .map_err(|error| Failure::Startup(error.to_string()))?;
        let transport = Arc::new(transport);
        if self.provision.bind.port() == 0 && !self.provision.ready {
            self.provision.bind = transport
                .local_addr()
                .map_err(|error| Failure::Startup(error.to_string()))?;
            save(&directory.join(BOOTSTRAP_FILE), &self.provision, true)?;
        }
        let mut seeds = Vec::new();
        if let Some(checkpoint) = &self.provision.admission {
            let voters = checkpoint
                .voter_sets
                .iter()
                .flatten()
                .copied()
                .collect::<std::collections::BTreeSet<_>>();
            let admission = Configuration {
                revision: Some(Revision {
                    index: checkpoint.position.index,
                    term: checkpoint.position.term,
                    leader: checkpoint.position.leader,
                }),
                voter_sets: checkpoint.voter_sets.clone(),
                learners: checkpoint
                    .peers
                    .iter()
                    .filter(|(id, _)| !voters.contains(id))
                    .map(|(id, peer)| (*id, peer.clone()))
                    .collect(),
                peers: checkpoint.peers.clone(),
                leaf_pins: checkpoint.leaf_pins.clone(),
                alternate_leaf_pins: checkpoint.alternate_leaf_pins.clone(),
                endpoints: checkpoint.endpoints.clone(),
                api_endpoints: checkpoint.api_endpoints.clone(),
            };
            transport
                .pin_seed_issuers(&admission, &checkpoint.authorities)
                .map_err(|_| local("verified learner admission lacks authenticated seed pins"))?;
            seeds.extend(
                voters
                    .iter()
                    .filter_map(|id| checkpoint.peers.get(id))
                    .cloned(),
            );
        }
        let options = || {
            let mut options = ReplicationOptions::new(transport.clone());
            options.gate = Arc::new(canaverald::control_renewal::ControlRenewalGate::new(
                self.ordinary_renewal,
            ));
            if self.provision.bind.port() != 0 {
                options.advertised_addresses.push(self.provision.bind);
            }
            options.snapshot_limits = snapshot_limits;
            options.seed_peers.clone_from(&seeds);
            options.bootstrap_ca = Some(self.authority.certificate.clone());
            options.bootstrap_api_address = api_address;
            options.membership_domain_effect = Some(Arc::new(canaverald::ControlDomainEffect));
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
        let database_present = present(database)?;
        let create_learner = self.provision.admission.is_some()
            && !database_present
            && recorded.is_none()
            && !self.provision.ready;
        if create_learner {
            // The learner can acknowledge Raft traffic during store startup.
            // Seal its identity first so a restart never recreates a missing
            // acknowledged replica using the same incarnation.
            save(&identity_path, &ReplicaMarker::from(marker), false)?;
        }
        let store = if database_present || self.provision.ready || recorded.is_some() {
            match SqliteStore::open_replicated(database, marker, options()).await {
                Err(OpenError::BootstrapPending)
                    if !self.provision.ready && self.provision.admission.is_none() =>
                {
                    SqliteStore::create_replicated(database, create(), options()).await
                }
                result => result,
            }
        } else {
            let parent = database.parent().ok_or_else(crypto_error)?;
            private_file::private_state_dir(parent)
                .map_err(|_| local("could not create replica store directory"))?;
            if create_learner {
                SqliteStore::create_replicated_learner(database, marker, options()).await
            } else {
                SqliteStore::create_replicated(database, create(), options()).await
            }
        }
        .map_err(|error| Failure::Startup(error.to_string()))?;
        if recorded.is_none() && !create_learner {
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
        if self.provision.admission.is_some() {
            self.provision.ready = true;
            return save(&directory.join(BOOTSTRAP_FILE), &self.provision, true);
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

#[cfg(test)]
mod tests {
    use super::*;
    use canaveral_store::replication::Transport;

    fn test_replication_address() -> SocketAddr {
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        socket.local_addr().unwrap()
    }

    #[test]
    fn first_voter_host_requires_its_own_stable_single_voter_checkpoint() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let replica = BootstrapReplica::prepare(
            path,
            &path.join("store/state.sqlite3"),
            Some(test_replication_address()),
        )
        .unwrap()
        .unwrap();
        let node = replica.authority.node.node_id;
        let other = Uuid::new_v4();
        let key = key_from_base64(&replica.provision.node_key).unwrap();
        let mut checkpoint = Checkpoint {
            installation_id: replica.authority.installation,
            epoch: EPOCH,
            position: Position {
                term: 1,
                index: 1,
                leader: node,
            },
            predecessor: None,
            voter_sets: vec![[node].into()],
            authorities: [(node, replica.authority.certificate.clone())].into(),
            api_endpoints: BTreeMap::new(),
            endpoints: BTreeMap::new(),
            peers: BTreeMap::new(),
            leaf_pins: [(node, key.subject_public_key_info())].into(),
            final_disposition: None,
            alternate_leaf_pins: BTreeMap::new(),
        };
        assert!(replica.check_host_checkpoint(&checkpoint, &key).is_ok());
        for sets in [
            vec![[other].into()],
            vec![[node, other].into()],
            vec![[node].into(), [node].into()],
        ] {
            checkpoint.voter_sets = sets;
            assert!(replica.check_host_checkpoint(&checkpoint, &key).is_err());
        }
    }

    #[tokio::test]
    async fn ca_cleanup_waits_for_applied_trust_to_release_the_local_issuer() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let database = path.join("store/state.sqlite3");
        let mut replica =
            BootstrapReplica::prepare(path, &database, Some(test_replication_address()))
                .unwrap()
                .unwrap();
        let (store, _) = replica
            .open(
                path,
                &database,
                SnapshotLimits::default(),
                CERTIFICATE_SECONDS,
                Vec::new(),
                Some(([127, 0, 0, 1], 12345).into()),
            )
            .await
            .unwrap();
        assert!(store.applied_control_snapshot().await.unwrap().is_none());
        assert!(store
            .applied_trust()
            .borrow()
            .issuers
            .contains_key(&store.identity().node_id));
        let ca_file = path.join(CA_FILE);
        assert!(ca_file.is_file());
        retire_untrusted_authority(&store, path, true);
        assert!(ca_file.is_file());
        retire_untrusted_authority(&store, path, false);
        assert!(!ca_file.exists());
        store.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn first_voter_refuses_a_missing_api_address_before_creating_store() {
        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("store/state.sqlite3");
        let mut replica = BootstrapReplica::prepare(
            directory.path(),
            &database,
            Some(test_replication_address()),
        )
        .unwrap()
        .unwrap();
        let startup = replica
            .open(
                directory.path(),
                &database,
                SnapshotLimits::default(),
                CERTIFICATE_SECONDS,
                Vec::new(),
                None,
            )
            .await;
        assert!(matches!(
            startup,
            Err(Failure::Local(
                "first voter provisioning requires a concrete API address"
            ))
        ));
        assert!(!database.exists());
    }

    #[tokio::test]
    async fn learner_reinstalls_seed_pins_on_restart_before_catch_up() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path();
        let database = path.join("store/state.sqlite3");
        let installation_id = Uuid::from_u128(40);
        let subject = |node| SubjectId {
            installation_id,
            node_id: Uuid::from_u128(node),
            incarnation: 1,
        };
        let seed = subject(41);
        let learner = subject(42);
        let seed_ca = Authority::generate(seed.actor(), installation_id).unwrap();
        let learner_ca = Authority::generate(learner.actor(), installation_id).unwrap();
        let seed_old_key = key().unwrap();
        let seed_new_key = key().unwrap();
        let learner_key = key().unwrap();
        let certificate = seed_ca
            .issue(seed, &seed_old_key, CERTIFICATE_SECONDS)
            .unwrap();
        let listener = TlsTransport::bind_enrolled(
            ([127, 0, 0, 1], 0).into(),
            roots(std::slice::from_ref(&learner_ca.certificate)).unwrap(),
            leaf_der(&certificate.certificate).unwrap(),
            pkcs8(&seed_old_key),
            EnrolledPeers::from([(
                learner.replication_identity(),
                learner_key.subject_public_key_info(),
            )]),
        )
        .await
        .unwrap();
        let peer = Peer {
            identity: seed.replication_identity(),
            addresses: vec![listener.local_addr().unwrap()],
        };
        let reserved = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let bound = reserved.local_addr().unwrap();
        assert!(TcpListener::bind(bound).await.is_err());
        let mut replica = BootstrapReplica {
            ordinary_renewal: Default::default(),
            provision: Provision {
                marker: StoreMarker {
                    installation_id,
                    node_id: learner.node_id,
                    epoch: EPOCH,
                },
                bind: bound,
                node_key: STANDARD.encode(learner_key.serialize_der()),
                ready: false,
                enrolment: None,
                admission: Some(Checkpoint {
                    installation_id,
                    epoch: EPOCH,
                    position: Position {
                        term: 1,
                        index: 2,
                        leader: seed.node_id,
                    },
                    predecessor: None,
                    voter_sets: vec![[seed.node_id].into_iter().collect()],
                    authorities: BTreeMap::from([
                        (seed.node_id, seed_ca.certificate),
                        (learner.node_id, learner_ca.certificate.clone()),
                    ]),
                    api_endpoints: BTreeMap::new(),
                    endpoints: BTreeMap::new(),
                    peers: BTreeMap::from([
                        // Only the explicit TLS probe below should dial the listener.
                        // A background seed dial could consume its single accept.
                        (
                            seed.node_id,
                            Peer {
                                identity: peer.identity,
                                addresses: Vec::new(),
                            },
                        ),
                        (
                            learner.node_id,
                            Peer {
                                identity: learner.replication_identity(),
                                addresses: Vec::new(),
                            },
                        ),
                    ]),
                    leaf_pins: BTreeMap::from([
                        (seed.node_id, seed_new_key.subject_public_key_info()),
                        (learner.node_id, learner_key.subject_public_key_info()),
                    ]),
                    alternate_leaf_pins: BTreeMap::from([(
                        seed.node_id,
                        seed_old_key.subject_public_key_info(),
                    )]),
                    final_disposition: None,
                }),
            },
            authority: learner_ca,
            listener: Some(reserved),
        };
        save(&path.join(BOOTSTRAP_FILE), &replica.provision, false).unwrap();
        save(&path.join(CA_FILE), &replica.authority, false).unwrap();
        assert!(!BootstrapReplica::is_first_voter(path).unwrap());
        for _ in 0..2 {
            let (store, transport) = replica
                .open(
                    path,
                    &database,
                    SnapshotLimits::default(),
                    CERTIFICATE_SECONDS,
                    Vec::new(),
                    None,
                )
                .await
                .unwrap();
            replica.publish(path, &store, None).await.unwrap();
            assert_eq!(store.health().await.unwrap().last_applied, None);
            // A real TLS peer authenticates, but serves no Raft frames. No
            // applied membership can replace the verified seed configuration.
            let (opened, accepted) = tokio::time::timeout(DEADLINE, async {
                tokio::join!(transport.transport.open(&peer), listener.accept())
            })
            .await
            .unwrap();
            assert_eq!(opened.unwrap().peer, seed.replication_identity());
            assert_eq!(accepted.unwrap().peer, learner.replication_identity());
            assert_eq!(store.health().await.unwrap().last_applied, None);
            store.shutdown().await.unwrap();
            drop(transport);
            replica = BootstrapReplica {
                ordinary_renewal: Default::default(),
                provision: load(&path.join(BOOTSTRAP_FILE)).unwrap().unwrap(),
                authority: load(&path.join(CA_FILE)).unwrap().unwrap(),
                listener: None,
            };
        }
    }
}
