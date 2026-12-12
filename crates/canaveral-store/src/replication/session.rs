use super::{
    mix, refused,
    transport::{deadline, Channel},
    unavailable,
    wire::{Envelope, Request, Response},
    Peer, PeerIdentity, Replication, DIAL_TIMEOUT, FRAME_TIMEOUT, MAX_IN_FLIGHT, MAX_PEERS,
    RPC_TIMEOUT, SNAPSHOT_TIMEOUT,
};
use std::{
    collections::HashMap,
    io,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, Weak,
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot, watch};
use uuid::Uuid;

#[derive(Default)]
pub(super) struct Sessions(Mutex<Links>);

#[derive(Default)]
struct Links {
    stopped: bool,
    peers: HashMap<Uuid, Arc<Link>>,
}

#[derive(Default)]
struct Link {
    dial: tokio::sync::Mutex<Dial>,
    session: Mutex<Option<Arc<Session>>>,
    append_backoff: Mutex<AppendBackoff>,
}

#[derive(Default)]
struct AppendBackoff {
    retry: Option<Instant>,
    delay: Duration,
}

impl AppendBackoff {
    fn remaining(&self, now: Instant) -> Duration {
        self.retry
            .map_or(Duration::ZERO, |until| until.saturating_duration_since(now))
    }

    fn record_deferral(&mut self, now: Instant) {
        self.delay = (self.delay * 2).clamp(super::DEFER_MIN, super::DEFER_MAX);
        self.retry = Some(now + self.delay);
    }
}

#[derive(Default)]
struct Dial {
    retry: Option<Instant>,
    failures: u32,
}

impl Sessions {
    pub fn suffix_cooldown(&self, peer: Uuid, now: Instant) -> io::Result<Duration> {
        Ok(self
            .link(peer)?
            .append_backoff
            .lock()
            .unwrap()
            .remaining(now))
    }

    pub fn suffix_result(&self, peer: Uuid, now: Instant, deferred: bool) -> io::Result<()> {
        let link = self.link(peer)?;
        let mut backoff = link.append_backoff.lock().unwrap();
        if deferred {
            backoff.record_deferral(now);
        } else {
            *backoff = AppendBackoff::default();
        }
        Ok(())
    }

    fn link(&self, id: Uuid) -> io::Result<Arc<Link>> {
        let mut links = self.0.lock().unwrap();
        if links.stopped {
            return Err(unavailable());
        }
        if let Some(link) = links.peers.get(&id) {
            return Ok(link.clone());
        }
        if links.peers.len() == MAX_PEERS {
            links.peers.retain(|_, link| {
                Arc::strong_count(link) > 1
                    || link
                        .session
                        .lock()
                        .unwrap()
                        .as_ref()
                        .is_some_and(|session| !session.closed())
            });
        }
        if links.peers.len() >= MAX_PEERS {
            return Err(unavailable());
        }
        Ok(links.peers.entry(id).or_default().clone())
    }

    pub fn register(
        &self,
        lane: &Arc<Replication>,
        channel: Channel,
        outgoing: bool,
    ) -> io::Result<Arc<Session>> {
        let peer = channel.peer;
        let local = lane.local.node_id;
        let preferred = if outgoing {
            local < peer.node_id
        } else {
            peer.node_id < local
        };
        let link = self.link(peer.node_id)?;
        let mut active = link.session.lock().unwrap();
        if let Some(existing) = active.as_ref().filter(|existing| !existing.closed()) {
            if existing.peer == peer && (existing.preferred || !preferred) {
                return Ok(existing.clone());
            }
            existing.stop();
        }
        let session = Session::start(lane, channel, preferred);
        *active = Some(session.clone());
        Ok(session)
    }

    pub async fn connect(&self, lane: &Arc<Replication>, peer: &Peer) -> io::Result<Arc<Session>> {
        let link = self.link(peer.identity.node_id)?;
        let existing = || {
            link.session
                .lock()
                .unwrap()
                .clone()
                .filter(|session| session.peer == peer.identity && !session.closed())
        };
        if let Some(session) = existing() {
            return Ok(session);
        }
        let mut dial = link.dial.try_lock().map_err(|_| unavailable())?;
        if let Some(session) = existing() {
            return Ok(session);
        }
        if dial.retry.is_some_and(|until| lane.clock().now() < until) {
            return Err(unavailable());
        }
        let mut target = peer.clone();
        let count = target.addresses.len();
        if count > 1 {
            target.addresses.rotate_left(dial.failures as usize % count);
        }
        let result = deadline(
            lane.clock(),
            DIAL_TIMEOUT,
            lane.options.transport.open(&lane.routed_peer(&target)),
        )
        .await
        .and_then(|channel| {
            if channel.peer != peer.identity {
                return Err(refused());
            }
            self.register(lane, channel, true)
        });
        if result.is_ok() {
            *dial = Dial::default();
        } else {
            dial.failures = dial.failures.saturating_add(1);
            let delay = 30_u64 << dial.failures.min(5);
            let seed = lane.options.timing_seed
                ^ peer.identity.node_id.as_u128() as u64
                ^ u64::from(dial.failures);
            dial.retry = Some(lane.clock().now() + Duration::from_millis(delay + mix(seed) % 80));
        }
        result
    }

    pub fn stop(&self) {
        let mut links = self.0.lock().unwrap();
        links.stopped = true;
        for link in links.peers.drain().map(|(_, link)| link) {
            if let Some(session) = link.session.lock().unwrap().take() {
                session.stop();
            }
        }
    }
}

#[cfg(test)]
#[test]
fn suffix_backoff_survives_calls_and_caps() {
    let sessions = Sessions::default();
    let peer = Uuid::from_u128(201);
    let other = Uuid::from_u128(202);
    let mut now = Instant::now();
    for millis in [20, 40, 80, 160, 160, 160] {
        sessions.suffix_result(peer, now, true).unwrap();
        let delay = Duration::from_millis(millis);
        assert_eq!(sessions.suffix_cooldown(peer, now).unwrap(), delay);
        assert!(sessions.suffix_cooldown(other, now).unwrap().is_zero());
        now += delay;
        assert!(sessions.suffix_cooldown(peer, now).unwrap().is_zero());
    }
    sessions.suffix_result(peer, now, false).unwrap();
    sessions.suffix_result(peer, now, true).unwrap();
    assert_eq!(
        sessions.suffix_cooldown(peer, now).unwrap(),
        super::DEFER_MIN
    );
}

type Reply = oneshot::Sender<io::Result<Response>>;

pub(super) struct Session {
    peer: PeerIdentity,
    preferred: bool,
    tx: mpsc::Sender<Vec<u8>>,
    closed: watch::Sender<bool>,
    next: AtomicU64,
    replies: Mutex<HashMap<u64, Reply>>,
}

struct Reservation<'a> {
    session: &'a Session,
    id: u64,
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        self.session.replies.lock().unwrap().remove(&self.id);
    }
}

impl Session {
    fn start(lane: &Arc<Replication>, channel: Channel, preferred: bool) -> Arc<Self> {
        let (tx, output) = mpsc::channel(MAX_IN_FLIGHT);
        let (closed, stop) = watch::channel(false);
        let (requests, input) = mpsc::channel(MAX_IN_FLIGHT);
        let session = Arc::new(Self {
            peer: channel.peer,
            preferred,
            tx,
            closed,
            next: AtomicU64::new(0),
            replies: Mutex::default(),
        });
        let owner = Arc::downgrade(lane);
        let reader = session.clone();
        let writer = session.clone();
        let worker = session.clone();
        let clock = lane.options.clock.clone();
        let mut send = channel.send;
        let mut receive = channel.receive;
        let mut stop_reader = stop.clone();
        let mut stop_writer = stop.clone();
        let local = lane.local;
        tokio::spawn(async move {
            let _ = async {
                loop {
                    let frame = tokio::select! {
                        _ = stop_reader.wait_for(|closed| *closed) => break,
                        result = receive.receive_frame(clock.as_ref(), FRAME_TIMEOUT) => result?,
                    };
                    let envelope = Envelope::parse(&frame)?;
                    if let Err(error) = envelope.check(reader.peer, local) {
                        if envelope.is_response() {
                            if let Some(reply) = reader.replies.lock().unwrap().remove(&envelope.id)
                            {
                                let _ = reply.send(Err(error));
                            }
                        } else {
                            let response = Envelope::encode_response(
                                envelope.id,
                                local,
                                reader.peer,
                                Response::Refused,
                            )?;
                            reader.tx.try_send(response).map_err(|_| unavailable())?;
                        }
                        continue;
                    }
                    if envelope.is_keepalive() {
                        continue;
                    }
                    if envelope.is_response() {
                        if let Some(reply) = reader.replies.lock().unwrap().remove(&envelope.id) {
                            let _ = reply.send(envelope.response(&frame));
                        }
                    } else {
                        requests
                            .try_send((envelope, frame))
                            .map_err(|_| unavailable())?;
                    }
                }
                Ok::<_, io::Error>(())
            }
            .await;
            reader.stop();
        });
        let clock = lane.options.clock.clone();
        tokio::spawn(async move {
            let mut output = output;
            loop {
                let frame = tokio::select! {
                    _ = stop_writer.wait_for(|closed| *closed) => break,
                    result = output.recv() => result,
                    _ = clock.sleep(FRAME_TIMEOUT / 3) => Some(Envelope::keepalive(local, writer.peer)),
                };
                let Some(frame) = frame else {
                    break;
                };
                let sent = tokio::select! {
                    _ = stop_writer.wait_for(|closed| *closed) => break,
                    result = deadline(clock.as_ref(), FRAME_TIMEOUT, send.send(frame)) => result,
                };
                if sent.is_err() {
                    break;
                }
            }
            writer.stop();
        });
        tokio::spawn(async move {
            worker.serve(owner, stop, input).await;
            worker.stop();
        });
        session
    }

    async fn serve(
        self: &Arc<Self>,
        owner: Weak<Replication>,
        mut stop: watch::Receiver<bool>,
        mut requests: mpsc::Receiver<(Envelope, Vec<u8>)>,
    ) {
        let snapshot = Arc::new(tokio::sync::Mutex::new(None));
        let mut active = tokio::task::JoinSet::new();
        loop {
            let item = tokio::select! {
                _ = stop.wait_for(|closed| *closed) => break,
                _ = active.join_next(), if !active.is_empty() => continue,
                item = requests.recv(), if active.len() < MAX_IN_FLIGHT => item,
            };
            let (Some((envelope, frame)), Some(lane)) = (item, owner.upgrade()) else {
                break;
            };
            let session = self.clone();
            let snapshot = snapshot.clone();
            active.spawn(async move {
                let response = match envelope.request(frame) {
                    Ok(request) => {
                        let timeout = if matches!(request, Request::SnapshotFinish) {
                            SNAPSHOT_TIMEOUT
                        } else {
                            RPC_TIMEOUT
                        };
                        deadline(lane.clock(), timeout, async {
                            if request.is_snapshot() {
                                lane.dispatch(session.peer, request, &mut *snapshot.lock().await)
                                    .await
                            } else {
                                lane.dispatch(session.peer, request, &mut None).await
                            }
                        })
                        .await
                    }
                    Err(error) => Err(error),
                };
                let response = response.unwrap_or_else(|error| {
                    if error.kind() == io::ErrorKind::PermissionDenied {
                        Response::Refused
                    } else {
                        Response::Failed
                    }
                });
                let sent =
                    Envelope::encode_response(envelope.id, lane.local, session.peer, response)
                        .and_then(|bytes| session.tx.try_send(bytes).map_err(|_| unavailable()));
                if sent.is_err() {
                    session.stop();
                }
            });
        }
    }

    fn closed(&self) -> bool {
        *self.closed.borrow()
    }

    fn stop(&self) {
        self.closed.send_replace(true);
        self.replies.lock().unwrap().clear();
    }

    pub async fn call(
        &self,
        lane: &Replication,
        request: Request,
        timeout: Duration,
    ) -> io::Result<Response> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (reply, response) = oneshot::channel();
        {
            let mut pending = self.replies.lock().unwrap();
            if self.closed() || pending.len() == MAX_IN_FLIGHT {
                return Err(unavailable());
            }
            pending.insert(id, reply);
        }
        let _reservation = Reservation { session: self, id };
        let frame = Envelope::encode_request(id, lane.local, self.peer, request)?;
        self.tx.try_send(frame).map_err(|_| unavailable())?;
        match deadline(lane.clock(), timeout, async {
            response.await.map_err(|_| unavailable())?
        })
        .await?
        {
            Response::Refused => Err(refused()),
            Response::Failed => Err(unavailable()),
            result => Ok(result),
        }
    }
}

#[cfg(test)]
#[tokio::test(start_paused = true)]
async fn pending_requests_are_bounded_and_cancel_releases_capacity() {
    use super::{MemoryNetwork, ReplicationOptions, TokioClock};
    use crate::{OpenOptions, SqliteStore};
    use futures_util::poll;
    use std::task::Poll;
    use uuid::Uuid;

    let local = PeerIdentity {
        installation_id: Uuid::from_u128(199),
        node_id: Uuid::from_u128(1),
        epoch: 1,
        incarnation: 1,
    };
    let peer = PeerIdentity {
        node_id: Uuid::from_u128(2),
        ..local
    };
    let network = MemoryNetwork::new(199, Arc::new(TokioClock));
    let directory = tempfile::tempdir().unwrap();
    let options = ReplicationOptions::new(network.attach(local).unwrap());
    let store = SqliteStore::create_replicated(
        directory.path().join("store.db"),
        OpenOptions::default(),
        options,
    )
    .await
    .unwrap();
    let lane = store.replication.as_ref().unwrap();
    assert!(
        store.database.gate().is_none(),
        "the default gate must skip durable admission"
    );
    let (tx, mut outgoing) = mpsc::channel(MAX_IN_FLIGHT);
    let (closed, _) = watch::channel(false);
    let session = Session {
        peer,
        preferred: false,
        tx,
        closed,
        next: AtomicU64::new(0),
        replies: Mutex::default(),
    };
    let mut pending = Vec::new();
    for _ in 0..MAX_IN_FLIGHT {
        let mut call = Box::pin(session.call(lane, Request::Progress, RPC_TIMEOUT));
        assert!(matches!(poll!(&mut call), Poll::Pending));
        pending.push(call);
    }
    outgoing.recv().await.unwrap();
    assert!(session
        .call(lane, Request::Progress, RPC_TIMEOUT)
        .await
        .is_err());
    drop(pending.pop());
    let mut call = Box::pin(session.call(lane, Request::Progress, RPC_TIMEOUT));
    assert!(matches!(poll!(&mut call), Poll::Pending));
    drop(call);
    drop(pending);
    assert!(session.replies.lock().unwrap().is_empty());
    store.shutdown().await.unwrap();
}
