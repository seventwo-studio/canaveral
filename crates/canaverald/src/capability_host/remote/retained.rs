use super::*;
use canaveral_domain::Fingerprint;
use tokio::{sync::oneshot, time::Instant};

const GIB: u64 = 1024 * 1024 * 1024;
const MAX_RECEIPTS: usize = 128;

/// Logical reservations for guest staging. A download reserves the guest's
/// entire advertised bound until the pinned snapshot reports its size.
#[derive(Clone, Copy, Debug)]
pub struct StagingLimits {
    pub per_transfer: u64,
    pub per_target: u64,
    pub per_node: u64,
}

impl Default for StagingLimits {
    fn default() -> Self {
        Self {
            per_transfer: 2 * GIB,
            per_target: 4 * GIB,
            per_node: 8 * GIB,
        }
    }
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct Key {
    scope: LeaseScope,
    channel: Uuid,
    transfer: u64,
    download: bool,
}

#[derive(Clone, Copy)]
enum Step {
    Begin(u64),
    Continue,
    Status,
    Publish,
    Close,
}

impl Step {
    fn for_call(request: &contract::Request, maximum: u64) -> contract::Result<(u64, bool, Self)> {
        use contract::{Download, Operation, Upload};

        let mutation = || {
            request
                .mutation
                .filter(|id| *id != 0)
                .ok_or(contract::Error::InvalidRequest)
        };
        let (id, download, step) = match request.operation {
            Operation::FilesUpload => match request.args::<Upload>()? {
                Upload::Begin(args) => {
                    args.manifest.validate(maximum)?;
                    (mutation()?, false, Self::Begin(args.manifest.bytes))
                }
                Upload::Chunk(args) => (args.transfer, false, Self::Continue),
                Upload::Status(args) => (args.transfer, false, Self::Status),
                Upload::Finish(args) => {
                    mutation()?;
                    (args.transfer, false, Self::Publish)
                }
                Upload::Abort(args) => (args.transfer, false, Self::Close),
                Upload::Unknown => return Err(contract::Error::CapabilityUnsupported),
            },
            Operation::FilesDownload => match request.args::<Download>()? {
                Download::Open(_) => (mutation()?, true, Self::Begin(maximum)),
                Download::Read(args) => (args.transfer, true, Self::Continue),
                Download::Close(args) => (args.transfer, true, Self::Close),
                Download::Unknown => return Err(contract::Error::CapabilityUnsupported),
            },
            _ => return Err(contract::Error::CapabilityUnsupported),
        };
        if id == 0 || request.requires_mutation()? != request.mutation.is_some_and(|id| id > 0) {
            return Err(contract::Error::InvalidRequest);
        }
        Ok((id, download, step))
    }
}

type Outcome = super::super::CapabilityResult<contract::Reply>;

struct Transfer {
    bytes: u64,
    begin: Fingerprint,
    busy: bool,
    idle: Duration,
    idle_until: Instant,
    absolute: Instant,
    _ended: oneshot::Sender<()>,
    publication: Option<(Fingerprint, contract::Reply)>,
}

struct Registry {
    transfers: BTreeMap<Key, Transfer>,
    receipts: std::collections::VecDeque<(Key, Fingerprint, contract::Reply)>,
}

pub(super) struct Retained {
    count: AdmissionLimits,
    bytes: StagingLimits,
    records: Mutex<Registry>,
}

pub(super) enum AdmissionResult {
    Forward(TransferCall),
    Reply(contract::Reply),
}

impl Registry {
    fn terminal(&mut self, key: Key, intent: Fingerprint, reply: contract::Reply) {
        self.transfers.remove(&key);
        self.receipts.push_back((key, intent, reply));
        if self.receipts.len() > MAX_RECEIPTS {
            self.receipts.pop_front();
        }
    }
}

impl Retained {
    pub(super) fn new(count: AdmissionLimits, bytes: StagingLimits) -> Result<Self> {
        if bytes.per_transfer == 0
            || bytes.per_transfer > StagingLimits::default().per_transfer
            || bytes.per_transfer > bytes.per_target
            || bytes.per_target > bytes.per_node
        {
            return Err(Refusal::TransferBytes);
        }
        Ok(Self {
            count,
            bytes,
            records: Mutex::new(Registry {
                transfers: BTreeMap::new(),
                receipts: std::collections::VecDeque::new(),
            }),
        })
    }

    pub(super) fn ceiling(&self) -> u64 {
        self.bytes.per_transfer
    }

    pub(super) fn admit(
        self: &Arc<Self>,
        scope: LeaseScope,
        call: &CapabilityCall,
        limits: &contract::Limits,
    ) -> super::super::CapabilityResult<AdmissionResult> {
        use contract::{Error, Reply};
        let (transfer, download, step) = Step::for_call(&call.request, limits.transfer_bytes)
            .map_err(super::super::contract_error)?;
        let key = Key {
            scope,
            channel: call.channel,
            transfer,
            download,
        };
        let encoded = serde_json::to_vec(&call.request).map_err(|_| ErrorCode::InvalidRequest)?;
        let intent = Fingerprint::of(&encoded);
        let mut records = self.records.lock().map_err(|_| ErrorCode::Internal)?;
        if let Some((_, old, reply)) = records.receipts.iter().find(|(other, _, _)| *other == key) {
            return Ok(AdmissionResult::Reply(match step {
                Step::Publish | Step::Close if *old == intent => reply.clone(),
                _ => Reply::Error(Error::Conflict),
            }));
        }
        let mut watch = None;
        match records.transfers.get_mut(&key) {
            Some(row) => {
                if let Some((old, reply)) = row
                    .publication
                    .as_ref()
                    .filter(|_| !matches!(step, Step::Close))
                {
                    return Ok(AdmissionResult::Reply(
                        if matches!(step, Step::Publish) && *old == intent {
                            reply.clone()
                        } else {
                            Reply::Error(Error::Conflict)
                        },
                    ));
                }
                if row.busy {
                    return Err(ErrorCode::CapabilityBusy);
                }
                if matches!(step, Step::Begin(_)) && row.begin != intent {
                    return Ok(AdmissionResult::Reply(Reply::Error(Error::Conflict)));
                }
                row.busy = true;
            }
            None => {
                let Step::Begin(bytes) = step else {
                    return Ok(AdmissionResult::Reply(Reply::Error(Error::NotFound)));
                };
                self.check(&records.transfers, scope, bytes)?;
                let (ended, receiver) = oneshot::channel();
                let now = Instant::now();
                let idle = Duration::from_millis(limits.idle_ms.into());
                records.transfers.insert(
                    key,
                    Transfer {
                        bytes,
                        begin: intent,
                        busy: true,
                        idle,
                        idle_until: now + idle,
                        absolute: now + Duration::from_millis(limits.absolute_ms.into()),
                        _ended: ended,
                        publication: None,
                    },
                );
                watch = Some(receiver);
            }
        }
        // Once admitted, a dropped publish waiter must never make this
        // mutation eligible for dispatch again.
        if matches!(step, Step::Publish) {
            records
                .transfers
                .get_mut(&key)
                .expect("reserved transfer")
                .publication = Some((intent, Reply::Unknown));
        }
        Ok(AdmissionResult::Forward(TransferCall {
            records: self.clone(),
            key,
            intent,
            step,
            inserted: watch.is_some(),
            watch,
        }))
    }

    fn check(&self, rows: &BTreeMap<Key, Transfer>, scope: LeaseScope, bytes: u64) -> Result<()> {
        if bytes > self.bytes.per_transfer {
            return Err(Refusal::TransferBytes);
        }
        let (mut job_count, mut target_count, mut target_bytes, mut node_bytes) =
            (0, 0, 0_u64, 0_u64);
        for (key, row) in rows {
            node_bytes = node_bytes.saturating_add(row.bytes);
            if target_key(&key.scope) == target_key(&scope) {
                target_count += 1;
                target_bytes = target_bytes.saturating_add(row.bytes);
            }
            if key.scope == scope {
                job_count += 1;
            }
        }
        if job_count >= self.count.per_job {
            return Err(Refusal::JobLimit);
        }
        if target_count >= self.count.per_target {
            return Err(Refusal::TargetLimit);
        }
        if rows.len() >= self.count.per_node {
            return Err(Refusal::NodeLimit);
        }
        if bytes > self.bytes.per_target.saturating_sub(target_bytes) {
            return Err(Refusal::TargetBytes);
        }
        if bytes > self.bytes.per_node.saturating_sub(node_bytes) {
            return Err(Refusal::NodeBytes);
        }
        Ok(())
    }

    fn retire(&self, key: Key) {
        if let Ok(mut records) = self.records.lock() {
            records.transfers.remove(&key);
            records.receipts.retain(|(other, _, _)| *other != key);
        }
    }
}

pub(super) struct TransferCall {
    records: Arc<Retained>,
    key: Key,
    intent: Fingerprint,
    step: Step,
    inserted: bool,
    watch: Option<oneshot::Receiver<()>>,
}

impl TransferCall {
    /// Release when the shared guest session is closed. No task depends on
    /// the request socket remaining open.
    pub(super) fn watch<S: Store + 'static>(
        &mut self,
        host: Arc<Host<S>>,
        peer: Vec<rustls::pki_types::CertificateDer<'static>>,
        caller: CapabilityCaller,
        generation: NonZeroU64,
    ) {
        let Some(ended) = self.watch.take() else {
            return;
        };
        let key = self.key;
        tokio::spawn(async move {
            let open = Open {
                target: caller.target,
                verifier: caller.verifier,
                action: Action::Discover,
            };
            let Ok(mut session) = host.hop.session(caller, Some(key.channel)) else {
                host.retained.retire(key);
                return;
            };
            let mut tick = interval(CAPABILITY_REVOCATION_POLL);
            tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
            let invalid = async {
                loop {
                    tick.tick().await;
                    let live = host.retained.records.lock().ok().is_some_and(|records| {
                        let now = Instant::now();
                        records.transfers.get(&key).is_some_and(|transfer| {
                            now < transfer.idle_until && now < transfer.absolute
                        })
                    });
                    if !live
                        || host.hop.connector.managed_agent_generation(caller.target)
                            != Some(generation)
                        || host.validate(&peer, &open).await.is_err()
                    {
                        return;
                    }
                }
            };
            tokio::select! {
                biased;
                _ = ended => return,
                _ = session.failure() => {}
                _ = invalid => {
                    session.revoke.notify_one();
                    session.failure().await;
                }
            }
            host.retained.retire(key);
        });
    }

    pub(super) async fn invoke<S: Store + 'static>(
        self,
        hop: Arc<LocalCapabilityHop<S>>,
        caller: CapabilityCaller,
        call: CapabilityCall,
        generation: NonZeroU64,
    ) -> Outcome {
        tokio::spawn(async move {
            let result = hop.invoke_ordered(caller, call, Some(generation)).await;
            self.complete(result)
        })
        .await
        .unwrap_or(Err(ErrorCode::CapabilityChannelLost))
    }

    pub(super) fn complete(self, outcome: Outcome) -> Outcome {
        use contract::{Error, Reply};
        let mut records = self
            .records
            .records
            .lock()
            .map_err(|_| ErrorCode::Internal)?;
        let Some(row) = records.transfers.get_mut(&self.key) else {
            return Err(ErrorCode::CapabilityChannelLost);
        };
        if matches!(self.step, Step::Continue) && matches!(outcome, Ok(Reply::Ok(_))) {
            row.idle_until = Instant::now() + row.idle;
        }
        match (&self.step, &outcome) {
            (
                Step::Publish,
                Ok(
                    reply @ (Reply::Ok(_)
                    | Reply::Error(
                        Error::IntegrityMismatch
                        | Error::Conflict
                        | Error::NotFound
                        | Error::InvalidPath
                        | Error::PermissionDenied,
                    )),
                ),
            ) => {
                records.terminal(self.key, self.intent, reply.clone());
            }
            (Step::Publish, _) => return Ok(Reply::Unknown),
            (Step::Begin(_), Ok(Reply::Ok(value))) if self.key.download => {
                let ready: contract::DownloadReady = serde_json::from_value(value.clone())
                    .map_err(|_| ErrorCode::CapabilityChannelLost)?;
                if ready.transfer != self.key.transfer || ready.manifest.bytes > row.bytes {
                    return Err(ErrorCode::CapabilityChannelLost);
                }
                row.bytes = ready.manifest.bytes;
            }
            (Step::Begin(_), Ok(Reply::Error(error)))
                if self.inserted && *error != Error::Unknown =>
            {
                records.transfers.remove(&self.key);
            }
            (Step::Close, Ok(reply @ (Reply::Ok(_) | Reply::Error(Error::NotFound)))) => {
                let (intent, reply) = row
                    .publication
                    .clone()
                    .unwrap_or((self.intent, reply.clone()));
                records.terminal(self.key, intent, reply);
            }
            (Step::Continue | Step::Status, Ok(Reply::Error(Error::NotFound))) => {
                records.transfers.remove(&self.key);
            }
            _ => {}
        }
        outcome
    }
}

impl Drop for TransferCall {
    fn drop(&mut self) {
        if let Ok(mut records) = self.records.records.lock() {
            if let Some(row) = records.transfers.get_mut(&self.key) {
                row.busy = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use contract::{
        Manifest, Operation, Reply, Request, TransferId, TransferPosition, Upload, UploadBegin,
    };

    fn limits() -> contract::Limits {
        contract::Limits {
            transfer_bytes: 100,
            ..contract::Limits::default()
        }
    }

    fn scope(id: u128, target: u128) -> LeaseScope {
        LeaseScope {
            project: ProjectScope {
                organisation_id: Uuid::from_u128(1),
                project_id: Uuid::from_u128(2),
            },
            request_id: Uuid::from_u128(target),
            lease_id: Uuid::from_u128(id),
        }
    }

    fn upload(mutation: u64, step: Upload) -> CapabilityCall {
        CapabilityCall {
            channel: Uuid::from_u128(1),
            request: Request::new(Operation::FilesUpload, Some(mutation), step).unwrap(),
        }
    }

    fn begin(mutation: u64, bytes: u64) -> CapabilityCall {
        upload(
            mutation,
            Upload::Begin(UploadBegin {
                path: "target".into(),
                manifest: Manifest {
                    bytes,
                    sha256: "0".repeat(64),
                },
                replace: false,
                mode: 0o600,
            }),
        )
    }

    fn forward(registry: &Arc<Retained>, scope: LeaseScope, call: &CapabilityCall) -> TransferCall {
        match registry.admit(scope, call, &limits()).unwrap() {
            AdmissionResult::Forward(call) => call,
            AdmissionResult::Reply(reply) => panic!("expected dispatch, got {reply:?}"),
        }
    }

    #[test]
    fn retained_transfers_count_against_staging_after_the_request_finishes() {
        let registry = Arc::new(
            Retained::new(
                AdmissionLimits {
                    per_job: 1,
                    per_target: 2,
                    per_node: 3,
                },
                StagingLimits {
                    per_transfer: 8,
                    per_target: 10,
                    per_node: 12,
                },
            )
            .unwrap(),
        );
        let job = scope(3, 10);
        let receipt = Reply::from_result(Ok(TransferPosition {
            transfer: 1,
            offset: 0,
        }));
        assert_eq!(
            forward(&registry, job, &begin(1, 8)).complete(Ok(receipt.clone())),
            Ok(receipt)
        );
        assert!(matches!(
            registry.admit(job, &begin(2, 1), &limits()),
            Err(ErrorCode::CapabilityBusy)
        ));
        assert!(matches!(
            registry.admit(scope(4, 10), &begin(2, 3), &limits()),
            Err(ErrorCode::CapabilityLimitExceeded)
        ));
        assert!(matches!(
            registry.admit(scope(4, 11), &begin(2, 5), &limits()),
            Err(ErrorCode::CapabilityLimitExceeded)
        ));

        let close = upload(2, Upload::Abort(TransferId { transfer: 1 }));
        assert_eq!(
            forward(&registry, job, &close)
                .complete(Ok(Reply::from_result(Ok(contract::Empty {})))),
            Ok(Reply::from_result(Ok(contract::Empty {})))
        );
        assert!(matches!(
            registry.admit(job, &begin(3, 8), &limits()),
            Ok(AdmissionResult::Forward(_))
        ));
    }

    #[test]
    fn publish_retries_return_only_evidence_or_uncertainty() {
        let registry =
            Arc::new(Retained::new(AdmissionLimits::default(), StagingLimits::default()).unwrap());
        let job = scope(4, 10);
        let _ = forward(&registry, job, &begin(1, 8)).complete(Ok(Reply::from_result(Ok(
            TransferPosition {
                transfer: 1,
                offset: 0,
            },
        ))));
        let finish = upload(2, Upload::Finish(TransferId { transfer: 1 }));
        drop(forward(&registry, job, &finish));
        assert!(matches!(
            registry.admit(job, &finish, &limits()),
            Ok(AdmissionResult::Reply(Reply::Unknown))
        ));

        let _ = forward(&registry, job, &begin(3, 8)).complete(Ok(Reply::from_result(Ok(
            TransferPosition {
                transfer: 3,
                offset: 0,
            },
        ))));
        let other = upload(4, Upload::Finish(TransferId { transfer: 3 }));
        let evidence = Reply::from_result(Ok(TransferPosition {
            transfer: 3,
            offset: 8,
        }));
        assert_eq!(
            forward(&registry, job, &other).complete(Ok(evidence.clone())),
            Ok(evidence.clone())
        );
        let Ok(AdmissionResult::Reply(replay)) = registry.admit(job, &other, &limits()) else {
            panic!("terminal receipt was forwarded");
        };
        assert_eq!(replay, evidence);
        assert!(matches!(
            registry.admit(
                job,
                &upload(5, Upload::Finish(TransferId { transfer: 3 })),
                &limits()
            ),
            Ok(AdmissionResult::Reply(Reply::Error(
                contract::Error::Conflict
            )))
        ));
    }
}
