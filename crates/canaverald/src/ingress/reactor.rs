use super::*;

struct Flow {
    key: StreamKey,
    project: ProjectScope,
    task: JoinHandle<()>,
}

enum Accepted {
    Tcp(ListenerKey, TcpStream),
    Http(std::net::IpAddr, TcpStream),
    Https(https::Event),
}

struct Working {
    node: NodeActor,
    clock: Arc<dyn Clock>,
    connector: Arc<dyn Connector>,
    policy: watch::Sender<Option<Arc<Policy>>>,
    listeners: BTreeMap<ListenerKey, JoinHandle<()>>,
    flows: Vec<Flow>,
    next: BTreeMap<Object, usize>,
    refused: BTreeMap<Object, (IngressRetirement, Refusal)>,
    revision: u64,
    restricted_revision: u64,
    control_progress: Option<(u64, u64)>,
    accepted: mpsc::Sender<(ListenerKey, TcpStream)>,
    web: http::Listeners,
    https: https::Front,
    #[cfg(test)]
    fail_first_accept: bool,
}

pub(super) async fn run(
    node: NodeActor,
    clock: Arc<dyn Clock>,
    connector: Arc<dyn Connector>,
    (http_bind, https): (http::Binder, Option<https::Configuration>),
    mut updates: mpsc::Receiver<Update>,
    #[cfg(test)] fail_first_accept: bool,
) {
    let (policy, _) = watch::channel(None);
    let (accepted, mut accepts) = mpsc::channel(ACCEPT_QUEUE);
    let (web, mut web_accepts) = http::Listeners::new(Arc::clone(&clock), http_bind);
    let https = https::Front::new(Arc::clone(&clock), https);
    let mut current = Working {
        node,
        clock,
        connector,
        policy,
        listeners: BTreeMap::new(),
        flows: Vec::new(),
        next: BTreeMap::new(),
        refused: BTreeMap::new(),
        revision: 0,
        restricted_revision: 0,
        control_progress: None,
        accepted,
        web,
        https,
        #[cfg(test)]
        fail_first_accept,
    };
    let mut sweep = tokio::time::interval(WATCH_INTERVAL);
    loop {
        tokio::select! {
            biased;
            _ = sweep.tick() => current.sweep().await,
            update = updates.recv() => {
                let Some(update) = update else { break };
                match update {
                    Update::HttpsStatus { result } => {
                        let _ = result.send(current.https.status());
                    }
                    Update::ChallengeAcknowledgement { result } => {
                        let _ = result.send(current.web.acknowledgement());
                    }
                    Update::Suspend { result } => {
                        current.stop().await;
                        while let Ok((_, stream)) = accepts.try_recv() { drop(stream); }
                        while let Ok((_, stream)) = web_accepts.try_recv() { drop(stream); }
                        let _ = result.send(());
                    }
                    Update::Apply { projection, horizon, ports, gates, result } => {
                        let reply = current.replace(projection, horizon, ports, gates, &mut accepts).await;
                        let _ = result.send(reply);
                    }
                    Update::Restrict { projection, boot, sent_nanos, result } => {
                        let reply = current.restrict(projection, boot, sent_nanos, &mut accepts).await;
                        let _ = result.send(reply);
                    }
                }
            }
            accepted = async {
                tokio::select! {
                    Some((listener, stream)) = accepts.recv() => Accepted::Tcp(listener, stream),
                    Some((address, stream)) = web_accepts.recv() => Accepted::Http(address, stream),
                    event = current.https.next() => Accepted::Https(event),
                }
            } => match accepted {
                Accepted::Tcp(listener, stream) => current.accept(listener, stream),
                Accepted::Http(address, stream) => current.accept_web(address, stream),
                Accepted::Https(event) => current.accept_https(event),
            },
        }
    }
    current.stop().await;
}

impl Working {
    async fn sweep(&mut self) {
        let policy = self.policy.borrow().clone();
        if let Some(policy) = policy {
            if !policy.live(self.clock.as_ref()) {
                self.stop().await;
            } else if !policy.fresh(self.clock.as_ref()) {
                self.stop_listeners().await;
            } else {
                self.prune_listeners(&policy).await;
            }
        }
        self.flows.retain(|flow| !flow.task.is_finished());
        self.listeners.retain(|_, task| !task.is_finished());
        self.web.sweep().await;
        self.https.sweep().await;
    }

    async fn stop(&mut self) {
        self.policy.send_replace(None);
        self.web.stop().await;
        self.https.stop().await;
        self.stop_listeners().await;
        for flow in self.flows.drain(..) {
            finish(flow.task).await;
        }
        self.next.clear();
    }

    async fn stop_listeners(&mut self) {
        for (_, task) in std::mem::take(&mut self.listeners) {
            finish(task).await;
        }
    }

    async fn replace(
        &mut self,
        projection: IngressProjection,
        horizon: Horizon,
        ports: Vec<BoundPort>,
        gates: Option<BTreeMap<(Object, u64), GateWindow>>,
        accepts: &mut mpsc::Receiver<(ListenerKey, TcpStream)>,
    ) -> io::Result<Report> {
        if projection.revision <= self.revision || projection.revision < self.restricted_revision {
            return Err(invalid());
        }
        let revision = projection.revision;
        let logical = projection.clock;
        let progress = match self.control_progress {
            Some((last, since)) if logical == last => {
                if horizon.sent_nanos.saturating_sub(since) >= nanos(MAX_SNAPSHOT_AGE) {
                    return Err(invalid());
                }
                (last, since)
            }
            Some((last, _)) if logical < last => return Err(invalid()),
            _ => (logical, horizon.sent_nanos),
        };
        let withdrawals = projection.withdrawals.clone();
        let web = http::Table::new(self.node, self.clock.as_ref(), horizon, &projection)?;
        let mut policy = Policy::validated(self.node, self.clock.as_ref(), horizon, &projection)?;
        let https = https::Table::new(horizon, &projection, &policy)?;
        policy.gates = gates;
        let policy = Arc::new(policy);
        if ports.len() > usize::from(MAX_INGRESS_LISTENERS_PER_NODE) {
            return Err(invalid());
        }
        // Validate socket ownership before changing the current policy.
        let mut new_ports = BTreeMap::new();
        for port in ports {
            port.listener.set_nonblocking(true)?;
            let key = ListenerKey {
                route: port.route,
                generation: port.generation,
                address: port.listener.local_addr()?,
            };
            if !policy.listener(self.clock.as_ref(), key) {
                // A prepared gate can pass its admission cutoff before the
                // batch returns. It does not invalidate other publications.
                continue;
            }
            if self.listeners.contains_key(&key)
                || new_ports
                    .insert(key, TcpListener::from_std(port.listener)?)
                    .is_some()
            {
                return Err(invalid());
            }
        }

        self.revision = revision;
        self.control_progress = Some(progress);
        self.policy.send_replace(Some(Arc::clone(&policy)));
        if policy.node_limit != 0 {
            self.https.install(https).await;
        } else {
            self.https.stop().await;
        }
        self.prune(&policy, accepts).await;
        if policy.node_limit != 0 {
            self.web.install(web).await;
        } else {
            self.web.stop().await;
        }
        for (key, listener) in new_ports {
            let accepted = self.accepted.clone();
            #[cfg(test)]
            let mut fail = self.fail_first_accept;
            let task = tokio::spawn(async move {
                loop {
                    let (stream, _) = accept_with_backoff(|| {
                        let listener = &listener;
                        #[cfg(test)]
                        let inject = std::mem::take(&mut fail);
                        async move {
                            #[cfg(test)]
                            if inject {
                                return Err(io::Error::from_raw_os_error(libc::EMFILE));
                            }
                            listener.accept().await
                        }
                    })
                    .await;
                    if accepted.try_send((key, stream)).is_err() {
                        tokio::task::yield_now().await;
                    }
                }
            });
            self.listeners.insert(key, task);
        }
        let mut report = self.report(withdrawals);
        report.refused = std::mem::take(&mut self.refused).into_values().collect();
        Ok(report)
    }

    async fn restrict(
        &mut self,
        projection: IngressProjection,
        boot: Uuid,
        sent_nanos: u64,
        accepts: &mut mpsc::Receiver<(ListenerKey, TcpStream)>,
    ) -> io::Result<Report> {
        let revision = projection.revision;
        if revision <= self.revision || revision <= self.restricted_revision {
            return Err(invalid());
        }
        let withdrawals = projection.withdrawals.clone();
        let horizon = Horizon {
            boot,
            sent_nanos,
            lease_deadline_nanos: u64::MAX,
        };
        let web = http::Table::new(self.node, self.clock.as_ref(), horizon, &projection)?;
        let allowed = Policy::validated(self.node, self.clock.as_ref(), horizon, &projection)?;
        let https = https::Table::new(horizon, &projection, &allowed)?;
        self.restricted_revision = revision;
        if allowed.node_limit != 0 {
            self.web.restrict(&web).await;
            self.https.restrict(&https).await;
        } else {
            self.web.stop().await;
            self.https.stop().await;
        }
        let current = self.policy.borrow().clone();
        if let Some(current) = current {
            let mut policy = (*current).clone();
            policy.node_limit = policy.node_limit.min(allowed.node_limit);
            policy.idle_timeout = policy.idle_timeout.min(allowed.idle_timeout);
            policy.publications.retain(|route, publication| {
                let Some(new) = allowed.publications.get(route) else {
                    return false;
                };
                if publication.generation != new.generation
                    || publication.source != new.source
                    || publication.source_slice_generation != new.source_slice_generation
                    || publication.assignment_id != new.assignment_id
                    || publication.port != new.port
                    || publication.addresses != new.addresses
                {
                    return false;
                }
                publication.project_connections =
                    publication.project_connections.min(new.project_connections);
                publication.backends.retain(|old| {
                    new.backends
                        .iter()
                        .any(|backend| same_backend(old, backend))
                });
                !publication.backends.is_empty()
            });
            let policy = Arc::new(policy);
            self.policy.send_replace(Some(Arc::clone(&policy)));
            self.prune(&policy, accepts).await;
        } else {
            while let Ok((_, stream)) = accepts.try_recv() {
                drop(stream);
            }
        }
        Ok(self.report(withdrawals))
    }

    async fn prune_listeners(&mut self, policy: &Policy) {
        let retired: Vec<_> = self
            .listeners
            .keys()
            .copied()
            .filter(|key| !policy.listener(self.clock.as_ref(), *key))
            .collect();
        for key in retired {
            if let Some(task) = self.listeners.remove(&key) {
                finish(task).await;
            }
        }
    }

    async fn prune(
        &mut self,
        policy: &Policy,
        accepts: &mut mpsc::Receiver<(ListenerKey, TcpStream)>,
    ) {
        self.prune_listeners(policy).await;
        let mut keep = Vec::new();
        let mut project_counts = BTreeMap::new();
        for flow in self.flows.drain(..) {
            let count = project_counts.entry(flow.project).or_insert(0_u16);
            if !flow.task.is_finished()
                && policy.permits(self.clock.as_ref(), flow.key)
                && keep.len() < usize::from(policy.node_limit)
                && policy
                    .publications
                    .get(&flow.key.route)
                    .is_some_and(|p| *count < p.project_connections)
            {
                *count += 1;
                keep.push(flow);
            } else {
                finish(flow.task).await;
            }
        }
        self.flows = keep;
        self.web
            .trim(usize::from(policy.node_limit).saturating_sub(self.flows.len()))
            .await;
        self.https
            .trim(
                usize::from(policy.node_limit)
                    .saturating_sub(self.flows.len() + self.web.connections()),
                &self.tcp_projects(),
            )
            .await;
        // All removed accept tasks have joined. Empty the bounded handoff
        // queue before reporting any listener and its connections closed.
        while let Ok((key, stream)) = accepts.try_recv() {
            self.accept(key, stream);
        }
        self.next
            .retain(|route, _| policy.publications.contains_key(route));
        self.refused.retain(|route, (retirement, _)| {
            policy
                .publications
                .get(route)
                .is_some_and(|current| current.generation == retirement.generation)
        });
    }

    fn report(&self, withdrawals: Vec<IngressRetirement>) -> Report {
        let bound = self
            .listeners
            .keys()
            .map(|key| BoundAddress {
                listener: IngressRetirement {
                    route: key.route,
                    generation: key.generation,
                },
                address: key.address,
            })
            .collect();
        let listening = self
            .listeners
            .keys()
            .map(|key| (key.route, key.generation))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|(route, generation)| IngressRetirement { route, generation })
            .collect();

        Report {
            closed: withdrawals,
            listening,
            bound,
            refused: Vec::new(),
        }
    }

    fn accept(&mut self, listener: ListenerKey, stream: TcpStream) {
        let Some(policy) = self.policy.borrow().clone() else {
            return;
        };
        if !self.listeners.contains_key(&listener) || !policy.fresh(self.clock.as_ref()) {
            return;
        }
        let Some(publication) = policy.publications.get(&listener.route) else {
            return;
        };
        let Some(project) = project(listener.route) else {
            return;
        };
        let refusal = if self.flows.len() + self.web.connections() + self.https.connections()
            >= usize::from(policy.node_limit)
        {
            Some(Refusal::NodeConnectionLimitExhausted)
        } else if self
            .flows
            .iter()
            .filter(|flow| flow.project == project)
            .count()
            + self.https.project_connections(project)
            >= usize::from(publication.project_connections)
        {
            Some(Refusal::ProjectConnectionShareExhausted)
        } else {
            None
        };
        if let Some(refusal) = refusal {
            self.refused.insert(
                listener.route,
                (
                    IngressRetirement {
                        route: listener.route,
                        generation: listener.generation,
                    },
                    refusal,
                ),
            );
            return;
        }
        let index = self.next.entry(listener.route).or_default();
        let count = publication.backends.len();
        if count == 0 {
            return;
        }
        let template = StreamKey {
            route: listener.route,
            generation: listener.generation,
            backend: publication.backends[0],
        };
        let chosen = (0..count).find_map(|offset| {
            let trial = (*index + offset) % count;
            let key = StreamKey {
                backend: publication.backends[trial],
                ..template
            };
            policy
                .permits(self.clock.as_ref(), key)
                .then_some((trial, key))
                .filter(|_| {
                    policy.gate_live(self.clock.as_ref(), key.route, key.backend.permit, true)
                })
        });
        let Some((trial, key)) = chosen else { return };
        *index = (trial + 1) % count;
        let connector = Arc::clone(&self.connector);
        let clock = Arc::clone(&self.clock);
        let watch = self.policy.subscribe();
        let publication = publication.clone();
        let task = tokio::spawn(async move {
            let _ = serve(stream, connector, clock, watch, publication, key).await;
        });
        self.flows.push(Flow { key, task, project });
    }

    fn accept_web(&mut self, address: std::net::IpAddr, stream: TcpStream) {
        if let Some(policy) = self.policy.borrow().as_ref() {
            let budget = usize::from(policy.node_limit).saturating_sub(
                self.flows
                    .iter()
                    .filter(|flow| !flow.task.is_finished())
                    .count()
                    + self.https.connections(),
            );
            self.web.accept(address, stream, budget);
        }
    }

    fn tcp_projects(&self) -> BTreeMap<ProjectScope, usize> {
        let mut projects = BTreeMap::new();
        for flow in self.flows.iter().filter(|flow| !flow.task.is_finished()) {
            *projects.entry(flow.project).or_default() += 1;
        }
        projects
    }

    fn accept_https(&mut self, event: https::Event) {
        let Some(policy) = self.policy.borrow().clone() else {
            return;
        };
        let budget = usize::from(policy.node_limit).saturating_sub(
            self.flows
                .iter()
                .filter(|flow| !flow.task.is_finished())
                .count()
                + self.web.connections(),
        );
        match event {
            https::Event::Socket(accepted) => self.https.read(accepted, budget),
            https::Event::Hello(hello) => self.https.admit(hello, budget, &self.tcp_projects()),
        }
    }
}

pub(super) async fn accept_with_backoff<T, F, Fut>(mut accept: F) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = io::Result<T>>,
{
    let mut delay = Duration::from_millis(10);
    loop {
        if let Ok(result) = accept().await {
            return result;
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(Duration::from_millis(250));
    }
}

pub(super) async fn finish(task: JoinHandle<()>) {
    task.abort();
    let _ = task.await;
}

async fn serve(
    stream: TcpStream,
    connector: Arc<dyn Connector>,
    clock: Arc<dyn Clock>,
    watch: watch::Receiver<Option<Arc<Policy>>>,
    publication: IngressPublication,
    key: StreamKey,
) -> io::Result<()> {
    let open = || {
        watch
            .borrow()
            .as_ref()
            .is_some_and(|policy| policy.permits(clock.as_ref(), key))
    };
    if !open() {
        return Err(closed());
    }
    let (_, now) = clock.sample().ok_or_else(closed)?;
    let activity = AtomicU64::new(now);
    let guard = async {
        let mut tick = tokio::time::interval(WATCH_INTERVAL);
        loop {
            let (_, now) = clock.sample().ok_or_else(closed)?;
            let idle_timeout = watch
                .borrow()
                .as_ref()
                .map_or(0, |policy| policy.idle_timeout);
            if !open() || now.saturating_sub(activity.load(Ordering::Relaxed)) >= idle_timeout {
                return Err(closed());
            }
            tick.tick().await;
        }
    };
    let forward = async {
        let backend = tokio::time::timeout(
            CONNECT_TIMEOUT,
            connector.connect(&publication, key.backend),
        )
        .await
        .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))??;
        if backend.peer_addr()? != SocketAddr::new(key.backend.address.into(), key.backend.port)
            || backend.local_addr()?.ip() != std::net::IpAddr::V4(publication.source)
        {
            return Err(io::Error::from(io::ErrorKind::PermissionDenied));
        }
        let (a_read, a_write) = stream.into_split();
        let (b_read, b_write) = backend.into_split();
        tokio::try_join!(
            relay(a_read, b_write, &open, clock.as_ref(), &activity),
            relay(b_read, a_write, &open, clock.as_ref(), &activity),
        )?;
        Ok(())
    };
    let mut changed = watch.clone();
    let withdrawal = async {
        loop {
            changed.changed().await.map_err(|_| closed())?;
            if !open() {
                return Err(closed());
            }
        }
    };
    tokio::select! {
        biased;
        result = withdrawal => result,
        result = guard => result,
        result = forward => result,
    }
}

async fn relay(
    reader: tokio::net::tcp::OwnedReadHalf,
    mut writer: tokio::net::tcp::OwnedWriteHalf,
    open: &impl Fn() -> bool,
    clock: &dyn Clock,
    activity: &AtomicU64,
) -> io::Result<()> {
    let mut buf = vec![0; BUFFER_BYTES];
    loop {
        reader.readable().await?;
        if !open() {
            return Err(closed());
        }
        let n = match reader.try_read(&mut buf) {
            Ok(0) => return writer.shutdown().await,
            Ok(n) => n,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => continue,
            Err(error) => return Err(error),
        };
        let mut remaining = &buf[..n];
        while !remaining.is_empty() {
            writer.writable().await?;
            if !open() {
                return Err(closed());
            }
            match writer.try_write(remaining) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero)),
                Ok(n) => {
                    let (_, now) = clock.sample().ok_or_else(closed)?;
                    activity.fetch_max(now, Ordering::Relaxed);
                    remaining = &remaining[n..];
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                Err(error) => return Err(error),
            }
        }
    }
}
