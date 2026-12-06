use super::*;
use canaverald::{CapabilityProvider, HostCapabilityProvider, ProviderBindings};
use tokio::io::{AsyncRead, AsyncWrite};

type Endpoint =
    wire::NodeDriver<Box<dyn AsyncRead + Send + Unpin>, Box<dyn AsyncWrite + Send + Unpin>>;

pub(super) struct HostConnector(Arc<HostFixture>);

struct HostFixture {
    child: Arc<Connector>,
    channels: tokio::sync::Mutex<
        std::collections::BTreeMap<canaveral_domain::LeaseScope, (Uuid, u64, Endpoint)>,
    >,
}

impl HostConnector {
    pub(super) fn new(child: Arc<Connector>) -> Arc<Self> {
        Arc::new(Self(Arc::new(HostFixture {
            child,
            channels: Default::default(),
        })))
    }
}

fn operations() -> Vec<cap::Operation> {
    use cap::Capability::{Commands, Files, Terminal};
    cap::Operation::ALL
        .iter()
        .copied()
        .filter(|op| matches!(op.capability(), Files | Commands | Terminal))
        .collect()
}

impl TargetConnector for HostConnector {
    fn connect(&self, _: LeaseTarget) -> CapabilityFuture<'_, AgentConnection> {
        panic!("host-only binding must not open the guest transport")
    }

    fn providers(&self, _: LeaseTarget) -> ProviderBindings {
        let mut providers = ProviderBindings::default();
        for operation in operations() {
            providers.bind(operation, Some(CapabilityProvider::Host(self.0.clone())));
        }
        providers
    }
}

impl HostCapabilityProvider for HostFixture {
    fn advertisement(&self, _: LeaseTarget) -> cap::Advertisement {
        cap::Advertisement {
            version: cap::VERSION,
            operations: operations(),
            limits: Default::default(),
        }
    }

    fn invoke(
        &self,
        target: LeaseTarget,
        channel: Uuid,
        request: cap::Request,
    ) -> CapabilityFuture<'_, cap::Reply> {
        Box::pin(async move {
            use wire::{Binding, DriverEvent, Message};
            let mut channels = self.channels.lock().await;
            if channels
                .get(&target.scope)
                .is_none_or(|(current, _, _)| *current != channel)
            {
                channels.remove(&target.scope);
                // The fixture uses an ordinary child to provide the same files,
                // commands and PTY behavior as the guest side of the route matrix.
                let process = self.child.connect(target).await?;
                let endpoint = Endpoint::connect(
                    process.reader,
                    process.writer,
                    Binding {
                        target: target.scope.lease_id,
                        generation: process.generation.get(),
                        session: channel,
                    },
                    vec![cap::VERSION],
                    wire::Deadlines::default(),
                )
                .await
                .map_err(|_| ErrorCode::CapabilityChannelLost)?;
                channels.insert(target.scope, (channel, 0, endpoint));
            }
            let (_, id, endpoint) = channels.get_mut(&target.scope).unwrap();
            *id += 1;
            endpoint
                .send(Message::Request { id: *id, request })
                .await
                .map_err(|_| ErrorCode::CapabilityChannelLost)?;
            loop {
                match endpoint.next_with(std::future::pending()).await {
                    Ok(DriverEvent::Received(Message::Reply {
                        id: received,
                        reply,
                    })) if received == *id => return Ok(reply),
                    Ok(DriverEvent::Received(Message::Pong { .. })) => {}
                    _ => return Err(ErrorCode::CapabilityChannelLost),
                }
            }
        })
    }
}

struct BlockedHost {
    ready: mpsc::UnboundedSender<Uuid>,
    requested: mpsc::UnboundedSender<Uuid>,
    tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
    disconnected: Arc<tokio::sync::Notify>,
}

struct BlockedConnector(Arc<BlockedHost>);

pub(super) fn blocked(
    ready: mpsc::UnboundedSender<Uuid>,
    requested: mpsc::UnboundedSender<Uuid>,
    tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
) -> Arc<dyn TargetConnector> {
    Arc::new(BlockedConnector(Arc::new(BlockedHost {
        ready,
        requested,
        tasks,
        disconnected: Arc::default(),
    })))
}

impl TargetConnector for BlockedConnector {
    fn connect(&self, _: LeaseTarget) -> CapabilityFuture<'_, AgentConnection> {
        panic!("host-only binding must not open the guest transport")
    }

    fn providers(&self, _: LeaseTarget) -> ProviderBindings {
        let mut bindings = ProviderBindings::default();
        bindings.bind(
            cap::Operation::FilesStat,
            Some(CapabilityProvider::Host(self.0.clone())),
        );
        bindings
    }
}

impl HostCapabilityProvider for BlockedHost {
    fn advertisement(&self, target: LeaseTarget) -> cap::Advertisement {
        self.ready.send(target.scope.lease_id).unwrap();
        cap::Advertisement {
            version: cap::VERSION,
            operations: vec![cap::Operation::FilesStat],
            limits: Default::default(),
        }
    }

    fn disconnected(&self, _: LeaseTarget, _: Uuid) {
        self.disconnected.notify_one();
    }

    fn invoke(
        &self,
        target: LeaseTarget,
        _: Uuid,
        _: cap::Request,
    ) -> CapabilityFuture<'_, cap::Reply> {
        Box::pin(async move {
            let (pending, dropped) = oneshot::channel::<()>();
            let disconnected = self.disconnected.clone();
            self.tasks.lock().unwrap().push(tokio::spawn(async move {
                assert!(dropped.await.is_err());
                disconnected.notified().await;
            }));
            self.requested.send(target.scope.lease_id).unwrap();
            std::future::pending::<()>().await;
            drop(pending);
            unreachable!("fixture returns only through cancellation")
        })
    }
}
