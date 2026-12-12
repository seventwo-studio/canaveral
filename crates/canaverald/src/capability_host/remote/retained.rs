use super::*;
use canaveral_domain::Fingerprint;
use std::collections::VecDeque;
use tokio::{sync::oneshot, time::Instant};

const TRANSFER_BYTES: u64 = contract::DEFAULT_MANAGED_TRANSFER_BYTES;
const MAX_TARGET_STAGING_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_NODE_STAGING_BYTES: u64 = 8 * 1024 * 1024 * 1024;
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
            per_transfer: TRANSFER_BYTES,
            per_target: 2 * TRANSFER_BYTES,
            per_node: 4 * TRANSFER_BYTES,
        }
    }
}

#[derive(Clone, Copy, Eq, Ord, PartialEq, PartialOrd)]
struct Key {
    scope: LeaseScope,
    channel: Uuid,
    generation: NonZeroU64,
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

fn fingerprint(call: &CapabilityCall) -> super::super::CapabilityResult<Fingerprint> {
    let encoded = serde_json::to_vec(&call.request).map_err(|_| ErrorCode::InvalidRequest)?;
    Ok(Fingerprint::of(&encoded))
}

struct Transfer {
    bytes: u64,
    begin: Fingerprint,
    busy: bool,
    idle: Duration,
    idle_until: Instant,
    lifespan: Duration,
    absolute: Instant,
    _ended: oneshot::Sender<()>,
    publication: Option<(Fingerprint, contract::Reply)>,
}

struct Registry {
    transfers: BTreeMap<Key, Transfer>,
    receipts: BTreeMap<LeaseScope, LeaseReceipts>,
}

#[derive(Default)]
struct LeaseReceipts {
    outcomes: VecDeque<(Key, Fingerprint, contract::Reply)>,
    watching: bool,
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
    fn receipt(&self, key: Key) -> Option<(&Fingerprint, &contract::Reply)> {
        self.receipts
            .get(&key.scope)?
            .outcomes
            .iter()
            .find_map(|(other, intent, reply)| (*other == key).then_some((intent, reply)))
    }

    fn retire(&mut self, key: Key) {
        if let Some(row) = self.transfers.remove(&key) {
            if let Some((intent, reply)) = row.publication {
                self.terminal(key, intent, reply);
            }
        }
    }

    fn terminal(&mut self, key: Key, intent: Fingerprint, reply: contract::Reply) {
        self.transfers.remove(&key);
        if let Some(lease) = self.receipts.get_mut(&key.scope) {
            if let Some((_, old, result)) = lease
                .outcomes
                .iter_mut()
                .find(|(other, _, _)| *other == key)
            {
                if *old == intent {
                    *result = reply;
                }
                return;
            }
            lease.outcomes.push_back((key, intent, reply));
            if lease.outcomes.len() > MAX_RECEIPTS {
                lease.outcomes.pop_front();
            }
        }
    }
}

impl Retained {
    pub(super) fn new(count: AdmissionLimits, bytes: StagingLimits) -> Result<Self> {
        if bytes.per_transfer == 0
            || bytes.per_transfer > contract::MAX_MANAGED_TRANSFER_BYTES
            || bytes.per_target > MAX_TARGET_STAGING_BYTES
            || bytes.per_node > MAX_NODE_STAGING_BYTES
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
                receipts: BTreeMap::new(),
            }),
        })
    }

    #[cfg(test)]
    pub(super) fn has_reservation(&self, scope: LeaseScope) -> bool {
        self.records
            .lock()
            .unwrap()
            .transfers
            .keys()
            .any(|key| key.scope == scope)
    }

    #[cfg(test)]
    pub(super) fn has_upload(&self, scope: LeaseScope, id: u64) -> bool {
        self.records
            .lock()
            .unwrap()
            .transfers
            .keys()
            .any(|key| key.scope == scope && key.transfer == id && !key.download)
    }

    #[cfg(test)]
    pub(super) fn expire_upload(&self, scope: LeaseScope, id: u64) {
        let mut records = self.records.lock().unwrap();
        let (_, row) = records
            .transfers
            .iter_mut()
            .find(|(key, _)| key.scope == scope && key.transfer == id && !key.download)
            .expect("active upload");
        row.idle_until = Instant::now();
    }

    pub(super) fn ceiling(&self) -> u64 {
        self.bytes.per_transfer
    }

    pub(super) fn admit(
        self: &Arc<Self>,
        scope: LeaseScope,
        call: &CapabilityCall,
        limits: &contract::Limits,
        generation: NonZeroU64,
    ) -> super::super::CapabilityResult<AdmissionResult> {
        use contract::{Error, Reply};
        let (transfer, download, step) = Step::for_call(&call.request, limits.transfer_bytes)
            .map_err(super::super::contract_error)?;
        let key = Key {
            scope,
            channel: call.channel,
            generation,
            transfer,
            download,
        };
        let intent = fingerprint(call)?;
        let mut records = self.records.lock().map_err(|_| ErrorCode::Internal)?;
        if let Some((old, reply)) = records.receipt(key) {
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
                if Instant::now() >= row.idle_until.min(row.absolute) {
                    return Ok(AdmissionResult::Reply(match step {
                        Step::Publish => Reply::Unknown,
                        _ => Reply::Error(Error::NotFound),
                    }));
                }
                if matches!(step, Step::Begin(_)) && row.begin != intent {
                    return Ok(AdmissionResult::Reply(Reply::Error(Error::Conflict)));
                }
                row.busy = true;
            }
            None => {
                let Step::Begin(bytes) = step else {
                    return Ok(AdmissionResult::Reply(match step {
                        Step::Publish => Reply::Unknown,
                        _ => Reply::Error(Error::NotFound),
                    }));
                };
                self.check(&records.transfers, scope, bytes)?;
                let (ended, receiver) = oneshot::channel();
                let now = Instant::now();
                let idle = Duration::from_millis(limits.idle_ms.into());
                let lifespan = Duration::from_millis(limits.absolute_ms.into());
                records.transfers.insert(
                    key,
                    Transfer {
                        bytes,
                        begin: intent,
                        busy: true,
                        idle,
                        idle_until: now + idle,
                        lifespan,
                        absolute: now + lifespan,
                        _ended: ended,
                        publication: None,
                    },
                );
                watch = Some(receiver);
            }
        }
        if matches!(step, Step::Publish | Step::Close) {
            records.receipts.entry(scope).or_default();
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

    pub(super) fn publication_receipt(
        &self,
        scope: LeaseScope,
        call: &CapabilityCall,
        generation: NonZeroU64,
    ) -> super::super::CapabilityResult<Option<contract::Reply>> {
        let Ok((transfer, false, Step::Publish)) = Step::for_call(&call.request, u64::MAX) else {
            return Ok(None);
        };
        let key = Key {
            scope,
            channel: call.channel,
            generation,
            transfer,
            download: false,
        };
        let intent = fingerprint(call)?;
        let records = self.records.lock().map_err(|_| ErrorCode::Internal)?;
        Ok(records.receipt(key).map(|(old, reply)| {
            if *old == intent {
                reply.clone()
            } else {
                contract::Reply::Error(contract::Error::Conflict)
            }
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

    fn expired(&self, key: Key) -> bool {
        self.records.lock().ok().is_some_and(|records| {
            records
                .transfers
                .get(&key)
                .is_some_and(|row| !row.busy && Instant::now() >= row.idle_until.min(row.absolute))
        })
    }

    fn retire(&self, key: Key) {
        if let Ok(mut records) = self.records.lock() {
            records.retire(key);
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
                    if host.hop.connector.managed_agent_generation(caller.target)
                        != Some(generation)
                        || host
                            .validate_data_authority(&peer, &open)
                            .await
                            .is_err_and(Refusal::revokes_session)
                    {
                        return true;
                    }
                    if host.retained.expired(key) {
                        // The managed guest expires this same transfer on its tick
                        // and before accepting another request. Acknowledged guest
                        // work starts or extends its deadline before ours.
                        return false;
                    }
                }
            };
            let revoke = tokio::select! {
                biased;
                _ = ended => return,
                _ = session.failure() => false,
                revoke = invalid => revoke,
            };
            if revoke {
                session.revoke.notify_one();
                session.failure().await;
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
            if matches!(self.step, Step::Publish | Step::Close) {
                self.watch_receipts(&hop, caller);
            }
            let dispatched = Arc::new(AtomicBool::new(false));
            let result = hop
                .invoke_ordered(caller, call, Some(generation), Some(dispatched.clone()))
                .await;
            self.complete(result, dispatched.load(Ordering::Acquire))
        })
        .await
        .unwrap_or(Err(ErrorCode::CapabilityChannelLost))
    }

    fn watch_receipts<S: Store + 'static>(
        &self,
        hop: &Arc<LocalCapabilityHop<S>>,
        caller: CapabilityCaller,
    ) {
        let scope = self.key.scope;
        let Ok(mut records) = self.records.records.lock() else {
            return;
        };
        let Some(lease) = records.receipts.get_mut(&scope) else {
            return;
        };
        if std::mem::replace(&mut lease.watching, true) {
            return;
        }
        let retained = Arc::downgrade(&self.records);
        let hop = Arc::downgrade(hop);
        tokio::spawn(async move {
            let mut tick = interval(crate::capability_host::CAPABILITY_REVOCATION_POLL);
            tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let (Some(hop), Some(retained)) = (hop.upgrade(), retained.upgrade()) else {
                    return;
                };
                // Only a definitive loss of this lease ends receipt retention.
                // Temporary store or clock failure will be checked again.
                if super::super::revalidate(&*hop.store, &hop.clock, caller).await
                    == Err(ErrorCode::CapabilityLeaseEnded)
                {
                    if let Ok(mut records) = retained.records.lock() {
                        records.receipts.remove(&scope);
                    }
                    return;
                }
            }
        });
    }

    fn complete(self, outcome: Outcome, dispatched: bool) -> Outcome {
        use contract::{Error, Reply};
        let mut records = self
            .records
            .records
            .lock()
            .map_err(|_| ErrorCode::Internal)?;
        if let (
            true,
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
        ) = (dispatched, self.step, &outcome)
        {
            records.terminal(self.key, self.intent, reply.clone());
            return outcome;
        }
        let Some(row) = records.transfers.get_mut(&self.key) else {
            if matches!(self.step, Step::Publish) && !dispatched {
                if let Some(lease) = records.receipts.get_mut(&self.key.scope) {
                    lease
                        .outcomes
                        .retain(|(key, intent, _)| *key != self.key || *intent != self.intent);
                }
                return outcome;
            }
            if matches!(self.step, Step::Publish) {
                return Ok(Reply::Unknown);
            }
            return Err(ErrorCode::CapabilityChannelLost);
        };
        if matches!(
            outcome,
            Ok(Reply::Ok(_) | Reply::Unknown | Reply::Error(Error::Unknown))
        ) {
            let now = Instant::now();
            if matches!(self.step, Step::Begin(_)) && self.inserted {
                row.absolute = now + row.lifespan;
            }
            if matches!(self.step, Step::Continue)
                || matches!(self.step, Step::Begin(_)) && self.inserted
            {
                row.idle_until = now + row.idle;
            }
        }
        match (&self.step, &outcome) {
            (Step::Publish, _) if !dispatched => row.publication = None,
            (Step::Publish, _) => return Ok(Reply::Unknown),
            (Step::Begin(_), Ok(Reply::Ok(value))) if self.key.download => {
                let ready: contract::DownloadReady = serde_json::from_value(value.clone())
                    .map_err(|_| ErrorCode::CapabilityChannelLost)?;
                if ready.transfer != self.key.transfer || ready.manifest.bytes > row.bytes {
                    return Err(ErrorCode::CapabilityChannelLost);
                }
                row.bytes = ready.manifest.bytes;
            }
            (Step::Begin(_), _) if self.inserted && !dispatched => {
                records.transfers.remove(&self.key);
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
        match registry
            .admit(scope, call, &limits(), NonZeroU64::MIN)
            .unwrap()
        {
            AdmissionResult::Forward(call) => call,
            AdmissionResult::Reply(reply) => panic!("expected dispatch, got {reply:?}"),
        }
    }

    #[test]
    fn staging_budgets_accept_defaults_and_enforce_operator_caps() {
        const MIB: u64 = 1024 * 1024;
        const GIB: u64 = 1024 * MIB;
        let count = AdmissionLimits::default();
        let defaults = StagingLimits::default();
        assert_eq!(
            (
                defaults.per_transfer,
                defaults.per_target,
                defaults.per_node
            ),
            (64 * MIB, 128 * MIB, 256 * MIB)
        );
        assert!(Retained::new(count, defaults).is_ok());

        let caps = StagingLimits {
            per_transfer: 2 * GIB,
            per_target: 4 * GIB,
            per_node: 8 * GIB,
        };
        assert!(Retained::new(count, caps).is_ok());
        for excessive in [
            StagingLimits {
                per_transfer: caps.per_transfer + 1,
                ..caps
            },
            StagingLimits {
                per_target: caps.per_target + 1,
                ..caps
            },
            StagingLimits {
                per_node: caps.per_node + 1,
                ..caps
            },
        ] {
            assert!(matches!(
                Retained::new(count, excessive),
                Err(Refusal::TransferBytes)
            ));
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
        assert!(matches!(
            registry.admit(scope(3, 10), &begin(1, 9), &limits(), NonZeroU64::MIN),
            Err(ErrorCode::CapabilityLimitExceeded)
        ));
        let job = scope(3, 10);
        let receipt = Reply::from_result(Ok(TransferPosition {
            transfer: 1,
            offset: 0,
        }));
        assert_eq!(
            forward(&registry, job, &begin(1, 8)).complete(Ok(receipt.clone()), true),
            Ok(receipt)
        );
        assert!(matches!(
            registry.admit(job, &begin(2, 1), &limits(), NonZeroU64::MIN),
            Err(ErrorCode::CapabilityBusy)
        ));
        assert!(matches!(
            registry.admit(scope(4, 10), &begin(2, 3), &limits(), NonZeroU64::MIN),
            Err(ErrorCode::CapabilityLimitExceeded)
        ));
        assert!(matches!(
            registry.admit(scope(4, 11), &begin(2, 5), &limits(), NonZeroU64::MIN),
            Err(ErrorCode::CapabilityLimitExceeded)
        ));

        let close = upload(2, Upload::Abort(TransferId { transfer: 1 }));
        assert_eq!(
            forward(&registry, job, &close)
                .complete(Ok(Reply::from_result(Ok(contract::Empty {}))), true),
            Ok(Reply::from_result(Ok(contract::Empty {})))
        );
        assert!(matches!(
            registry.admit(job, &begin(3, 8), &limits(), NonZeroU64::MIN),
            Ok(AdmissionResult::Forward(_))
        ));
    }

    #[test]
    fn publish_without_a_reservation_or_receipt_is_uncertain() {
        let registry =
            Arc::new(Retained::new(AdmissionLimits::default(), StagingLimits::default()).unwrap());
        let finish = upload(2, Upload::Finish(TransferId { transfer: 1 }));
        assert!(matches!(
            registry.admit(scope(4, 10), &finish, &limits(), NonZeroU64::MIN),
            Ok(AdmissionResult::Reply(Reply::Unknown))
        ));
    }

    #[test]
    fn publish_retries_return_only_evidence_or_uncertainty() {
        let registry =
            Arc::new(Retained::new(AdmissionLimits::default(), StagingLimits::default()).unwrap());
        let job = scope(4, 10);
        let _ = forward(&registry, job, &begin(1, 8)).complete(
            Ok(Reply::from_result(Ok(TransferPosition {
                transfer: 1,
                offset: 0,
            }))),
            true,
        );
        let finish = upload(2, Upload::Finish(TransferId { transfer: 1 }));
        drop(forward(&registry, job, &finish));
        assert!(matches!(
            registry.admit(job, &finish, &limits(), NonZeroU64::MIN),
            Ok(AdmissionResult::Reply(Reply::Unknown))
        ));

        let _ = forward(&registry, job, &begin(3, 8)).complete(
            Ok(Reply::from_result(Ok(TransferPosition {
                transfer: 3,
                offset: 0,
            }))),
            true,
        );
        let other = upload(4, Upload::Finish(TransferId { transfer: 3 }));
        let evidence = Reply::from_result(Ok(TransferPosition {
            transfer: 3,
            offset: 8,
        }));
        assert_eq!(
            forward(&registry, job, &other).complete(Ok(evidence.clone()), true),
            Ok(evidence.clone())
        );
        let Ok(AdmissionResult::Reply(replay)) =
            registry.admit(job, &other, &limits(), NonZeroU64::MIN)
        else {
            panic!("terminal receipt was forwarded");
        };
        assert_eq!(replay, evidence);
        assert!(matches!(
            registry.admit(
                job,
                &upload(5, Upload::Finish(TransferId { transfer: 3 })),
                &limits(),
                NonZeroU64::MIN
            ),
            Ok(AdmissionResult::Reply(Reply::Error(
                contract::Error::Conflict
            )))
        ));
    }
    #[test]
    fn retiring_a_publication_preserves_evidence_across_sessions_and_leases() {
        let registry =
            Arc::new(Retained::new(AdmissionLimits::default(), StagingLimits::default()).unwrap());
        let job = scope(3, 10);
        let sibling = scope(4, 10);
        let _ = forward(&registry, job, &begin(1, 8))
            .complete(Ok(Reply::Ok(serde_json::Value::Null)), true);
        let finish = upload(2, Upload::Finish(TransferId { transfer: 1 }));
        let publishing = forward(&registry, job, &finish);
        let key = publishing.key;
        registry.retire(key);
        assert_eq!(
            publishing.complete(Err(ErrorCode::CapabilityChannelLost), true),
            Ok(Reply::Unknown)
        );
        for id in 1..=MAX_RECEIPTS as u64 + 1 {
            let _ = forward(&registry, sibling, &begin(id, 8))
                .complete(Ok(Reply::Ok(serde_json::Value::Null)), true);
            let another = upload(id + 1, Upload::Finish(TransferId { transfer: id }));
            let refusal = Reply::Error(contract::Error::InvalidPath);
            assert_eq!(
                forward(&registry, sibling, &another).complete(Ok(refusal.clone()), true),
                Ok(refusal)
            );
        }
        assert_eq!(
            registry.publication_receipt(job, &finish, NonZeroU64::MIN),
            Ok(Some(Reply::Unknown))
        );
        assert_eq!(
            registry.publication_receipt(job, &finish, NonZeroU64::new(2).unwrap()),
            Ok(None)
        );
        let mut other_channel = finish.clone();
        other_channel.channel = Uuid::from_u128(17);
        assert_eq!(
            registry.publication_receipt(job, &other_channel, NonZeroU64::MIN),
            Ok(None)
        );
    }
    #[tokio::test(start_paused = true)]
    async fn expired_reservation_does_not_retire_an_active_sibling() {
        let registry =
            Arc::new(Retained::new(AdmissionLimits::default(), StagingLimits::default()).unwrap());
        let job = scope(3, 10);
        let bounds = contract::Limits {
            idle_ms: 100,
            absolute_ms: 300,
            ..limits()
        };
        let mut keys = Vec::new();
        for id in 1..=2 {
            let AdmissionResult::Forward(call) = registry
                .admit(job, &begin(id, 8), &bounds, NonZeroU64::MIN)
                .unwrap()
            else {
                panic!("expected a new reservation");
            };
            keys.push(call.key);
            let _ = call.complete(Ok(Reply::Ok(serde_json::Value::Null)), true);
        }
        tokio::time::advance(Duration::from_millis(75)).await;
        let chunk = upload(
            3,
            Upload::Chunk(contract::UploadChunk {
                transfer: 2,
                offset: 0,
                data: contract::Bytes::new(vec![1]).unwrap(),
            }),
        );
        let _ =
            forward(&registry, job, &chunk).complete(Ok(Reply::Ok(serde_json::Value::Null)), true);
        tokio::time::advance(Duration::from_millis(26)).await;
        assert!(registry.expired(keys[0]));
        assert!(!registry.expired(keys[1]));
        registry.retire(keys[0]);
        let status = upload(4, Upload::Finish(TransferId { transfer: 2 }));
        assert!(matches!(
            registry.admit(job, &status, &bounds, NonZeroU64::MIN),
            Ok(AdmissionResult::Forward(_))
        ));
    }
}
