use super::{CapabilityFuture, CapabilityResult, DisplayStream, FileTransferRoute};
use canaveral_capability::{
    Advertisement, Error, Limits, Manifest, Operation, Reply, Request, VERSION,
};
use canaveral_domain::{ErrorCode, LeaseTarget};
use std::num::NonZeroU64;
use std::{collections::BTreeMap, sync::Arc};
use uuid::Uuid;

/// A node-local answerer for the target capability contract. The daemon
/// checks ordered mutation identities before invoking this provider.
pub trait HostCapabilityProvider: Send + Sync {
    fn advertisement(&self, target: LeaseTarget) -> Advertisement;

    fn file_transfer_route(&self) -> Option<FileTransferRoute> {
        None
    }

    fn invoke(
        &self,
        target: LeaseTarget,
        channel: Uuid,
        request: Request,
    ) -> CapabilityFuture<'_, Reply>;

    fn open_display(
        &self,
        _target: LeaseTarget,
        _channel: Uuid,
        _args: canaveral_capability::DisplayFrames,
    ) -> CapabilityFuture<'_, DisplayStream> {
        Box::pin(async { Err(ErrorCode::CapabilityUnsupported) })
    }

    /// Discard channel-scoped resources after its in-flight call is dropped.
    fn disconnected(&self, _target: LeaseTarget, _channel: Uuid) -> CapabilityFuture<'_, ()> {
        Box::pin(async { Ok(()) })
    }
}

/// Exactly one answerer may be selected for an operation.
#[derive(Clone)]
pub enum CapabilityProvider {
    Guest,
    Host(Arc<dyn HostCapabilityProvider>),
}

#[derive(Clone, Default)]
pub struct ProviderBindings(Vec<(Operation, CapabilityProvider)>);

impl ProviderBindings {
    pub fn guest() -> Self {
        use canaveral_capability::Capability::*;
        Self(
            Operation::ALL
                .iter()
                .filter(|op| matches!(op.capability(), Files | Terminal | Commands | Network))
                .map(|&op| (op, CapabilityProvider::Guest))
                .collect(),
        )
    }

    /// Replace the operation's binding. Removing it also removes its
    /// advertisement, even if an available provider supports it.
    pub fn bind(&mut self, operation: Operation, provider: Option<CapabilityProvider>) {
        self.0.retain(|(op, _)| *op != operation);
        if let Some(provider) = provider {
            self.0.push((operation, provider));
        }
    }

    pub(super) fn uses_guest(&self) -> bool {
        self.0
            .iter()
            .any(|(_, provider)| matches!(provider, CapabilityProvider::Guest))
    }

    pub(super) async fn disconnected(&self, target: LeaseTarget, channel: Uuid) {
        let mut closed = Vec::new();
        for (_, provider) in &self.0 {
            if let CapabilityProvider::Host(provider) = provider {
                if !closed.iter().any(|other| Arc::ptr_eq(other, provider)) {
                    let _ = provider.disconnected(target, channel).await;
                    closed.push(provider.clone());
                }
            }
        }
    }

    pub(super) fn negotiate(
        self,
        target: LeaseTarget,
        guest: Option<&Advertisement>,
        lifecycle: bool,
    ) -> CapabilityResult<ActiveProviders> {
        let mut operations = Vec::new();
        let mut limits: Option<Limits> = None;
        let mut network = None;
        let mut providers = Self::default();
        let mut host_ads: Vec<(Arc<dyn HostCapabilityProvider>, Advertisement)> = Vec::new();
        for (operation, provider) in self.0 {
            use canaveral_capability::Capability;
            if operation.capability() == Capability::Lifecycle {
                continue;
            }
            let advertisement = match &provider {
                CapabilityProvider::Guest => match guest {
                    Some(advertisement) => advertisement,
                    None => continue,
                },
                CapabilityProvider::Host(provider) => {
                    if operation.capability() == Capability::Network {
                        continue;
                    }
                    let index = host_ads
                        .iter()
                        .position(|(existing, _)| Arc::ptr_eq(existing, provider));
                    match index {
                        Some(index) => &host_ads[index].1,
                        None => {
                            host_ads.push((provider.clone(), provider.advertisement(target)));
                            &host_ads.last().expect("inserted host advertisement").1
                        }
                    }
                }
            };
            if !advertisement.supports(operation) {
                continue;
            }
            if advertisement
                .limits
                .network
                .is_some_and(|limits| !limits.is_valid())
            {
                return Err(ErrorCode::CapabilityUnavailable);
            }
            if operation.capability() == Capability::Network {
                let Some(bound) = advertisement.limits.network else {
                    continue;
                };
                if network.is_some_and(|other| other != bound) {
                    return Err(ErrorCode::CapabilityUnavailable);
                }
                network = Some(bound);
            }
            operations.push(operation);
            match &mut limits {
                Some(limits) => limits.restrict(&advertisement.limits),
                None => limits = Some(advertisement.limits.clone()),
            }
            providers.0.push((operation, provider));
        }
        if lifecycle {
            operations.extend(super::LifecycleOperation::OPERATIONS);
        }
        let mut limits = limits.unwrap_or_default();
        limits.network = network;
        Ok(ActiveProviders {
            advertisement: Advertisement {
                managed_staging: false,
                version: VERSION,
                operations,
                limits,
            },
            providers,
            lifecycle,
            guest_generation: None,
            guest_limits: guest.map(|offer| offer.limits.clone()),
            guest_managed_staging: guest.is_some_and(|offer| offer.managed_staging),
        })
    }
}

pub(super) struct ActiveProviders {
    pub(super) advertisement: Advertisement,
    pub(super) lifecycle: bool,
    pub(super) guest_generation: Option<NonZeroU64>,
    pub(super) guest_limits: Option<Limits>,
    guest_managed_staging: bool,
    providers: ProviderBindings,
}

impl ActiveProviders {
    pub(super) fn ssh_transfer_route(&self) -> Option<FileTransferRoute> {
        [Operation::FilesUpload, Operation::FilesDownload]
            .into_iter()
            .find_map(|operation| match self.provider(operation) {
                Some(CapabilityProvider::Host(provider)) => provider.file_transfer_route(),
                _ => None,
            })
    }

    pub(super) fn guest_transfer(&self, operation: Operation) -> bool {
        matches!(operation, Operation::FilesUpload | Operation::FilesDownload)
            && self.guest_managed_staging
            && matches!(self.provider(operation), Some(CapabilityProvider::Guest))
    }
    pub(super) fn has_host(&self) -> bool {
        self.providers
            .0
            .iter()
            .any(|(_, provider)| matches!(provider, CapabilityProvider::Host(_)))
    }

    pub(super) fn provider(&self, operation: Operation) -> Option<&CapabilityProvider> {
        self.providers
            .0
            .iter()
            .find_map(|(op, provider)| (*op == operation).then_some(provider))
    }
}

#[derive(Default)]
pub(super) struct Receipts {
    high_water: u64,
    replies: BTreeMap<u64, (String, CapabilityResult<Reply>)>,
}

impl Receipts {
    pub(super) fn check(&self, request: &Request) -> Option<CapabilityResult<Reply>> {
        let requires = match request.requires_mutation() {
            Ok(value) => value,
            Err(error) => return Some(Ok(Reply::Error(error))),
        };
        match (requires, request.mutation) {
            (false, None) => None,
            (true, Some(id)) if id > self.high_water => None,
            (true, Some(id)) if id != 0 => Some(match self.replies.get(&id) {
                Some((digest, reply)) if Some(digest) == Self::digest(request).as_ref() => {
                    reply.clone()
                }
                _ => Ok(Reply::Error(Error::Conflict)),
            }),
            _ => Some(Ok(Reply::Error(Error::InvalidRequest))),
        }
    }

    pub(super) fn record(
        &mut self,
        request: &Request,
        reply: &CapabilityResult<Reply>,
        limits: &Limits,
    ) {
        if let (Some(id), Some(digest)) = (request.mutation, Self::digest(request)) {
            self.high_water = id;
            self.replies.insert(id, (digest, reply.clone()));
            let maximum = limits.receipts.min(Limits::default().receipts) as usize;
            if self.replies.len() > maximum {
                self.replies.pop_first();
            }
        }
    }

    fn digest(request: &Request) -> Option<String> {
        serde_json::to_vec(request)
            .ok()
            .map(|bytes| Manifest::of(&bytes).sha256)
    }
}
