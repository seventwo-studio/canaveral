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
            managed_staging: false,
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
            managed_staging: false,
            version: cap::VERSION,
            operations: vec![cap::Operation::FilesStat],
            limits: Default::default(),
        }
    }

    fn disconnected(&self, _: LeaseTarget, _: Uuid) -> CapabilityFuture<'_, ()> {
        Box::pin(async {
            self.disconnected.notify_one();
            Ok(())
        })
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

#[derive(Default)]
struct UnknownHost {
    entered: tokio::sync::Notify,
    finish: tokio::sync::Notify,
}

impl HostCapabilityProvider for UnknownHost {
    fn advertisement(&self, _: LeaseTarget) -> cap::Advertisement {
        cap::Advertisement {
            managed_staging: false,
            version: cap::VERSION,
            operations: vec![cap::Operation::InputText],
            limits: Default::default(),
        }
    }

    fn invoke(&self, _: LeaseTarget, _: Uuid, _: cap::Request) -> CapabilityFuture<'_, cap::Reply> {
        Box::pin(async move {
            self.entered.notify_one();
            self.finish.notified().await;
            Ok(cap::Reply::Unknown)
        })
    }
}

struct UncertainConnector {
    host: Arc<UnknownHost>,
    guest: Option<Arc<Connector>>,
}

impl TargetConnector for UncertainConnector {
    fn connect(&self, target: LeaseTarget) -> CapabilityFuture<'_, AgentConnection> {
        self.guest.as_ref().expect("guest is bound").connect(target)
    }

    fn providers(&self, _: LeaseTarget) -> ProviderBindings {
        let mut providers = if self.guest.is_some() {
            ProviderBindings::guest()
        } else {
            ProviderBindings::default()
        };
        providers.bind(
            cap::Operation::InputText,
            Some(CapabilityProvider::Host(self.host.clone())),
        );
        providers
    }
}

#[tokio::test]
async fn host_unknown_ends_the_channel_in_host_only_and_mixed_modes() {
    for mixed in [false, true] {
        let f = Fixture::build().await;
        seed_ephemeral_matrix(&f, "submitEphemeral").await;
        let (base, _) = reserve(&f, 963, 964, 1).await;
        let dir = tempfile::tempdir().unwrap();
        let host = Arc::<UnknownHost>::default();
        let cs = Arc::new(UncertainConnector {
            host: host.clone(),
            guest: mixed.then(|| connector(dir.path()).0),
        });
        let server = start(f.s.clone(), f.node, cs, ChangeSignal::default()).await;
        let key = claim(&server, &f, &base).await;
        let ad = target(&server, &base, &key).await;
        let mut sibling = None;
        let mut traffic = if mixed {
            let service = loopback().await;
            let mut socket = network_ws(
                &server,
                &base,
                &key,
                ad.channel,
                json!({"operation":"network.tunnel","port":service.local_addr().unwrap().port()}),
            )
            .await;
            network_opened(&mut socket, true).await;
            let (peer, _) = timeout(WAIT, service.accept()).await.unwrap().unwrap();
            let mut other = network_ws(
                &server,
                &base,
                &key,
                ad.channel,
                json!({"operation":"network.tunnel","port":service.local_addr().unwrap().port()}),
            )
            .await;
            network_opened(&mut other, true).await;
            let (other_peer, _) = timeout(WAIT, service.accept()).await.unwrap().unwrap();
            sibling = Some((other, other_peer));
            Some((socket, peer))
        } else {
            None
        };
        let call = CapabilityCall {
            channel: ad.channel,
            request: cap::Request::new(
                cap::Operation::InputText,
                Some(1),
                cap::Text { text: "a".into() },
            )
            .unwrap(),
        };
        let path = format!("{base}/capabilities/input.text");
        let response = server.send(Method::PUT, &path, &key, Some(json!(call)), None);
        let release = async {
            timeout(WAIT, host.entered.notified()).await.unwrap();
            if let Some((socket, mut peer)) = sibling.take() {
                drop(socket);
                assert_eq!(
                    timeout(WAIT, peer.read(&mut [0])).await.unwrap().unwrap(),
                    0
                );
            }
            if let Some((socket, peer)) = &mut traffic {
                peer.write_all(b"received during host call").await.unwrap();
                assert!(
                    matches!(next_network(socket).await, Message::Binary(bytes) if bytes.as_ref() == b"received during host call")
                );
            }
            host.finish.notify_one();
        };
        let (reply, ()) = timeout(WAIT, async { tokio::join!(response, release) })
            .await
            .unwrap();
        reply.code(ErrorCode::CapabilityChannelLost);
        if let Some((socket, _)) = &mut traffic {
            network_problem(socket, ErrorCode::CapabilityChannelLost, 4412).await;
        }
        let fresh = target(&server, &base, &key).await;
        assert_ne!(fresh.channel, ad.channel);
        server
            .send(Method::PUT, &path, &key, Some(json!(call)), None)
            .await
            .code(ErrorCode::CapabilityChannelLost);
        drop(traffic);
        server.stop().await;
    }
}
