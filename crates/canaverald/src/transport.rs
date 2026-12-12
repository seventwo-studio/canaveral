use crate::auth::Prefix;
use crate::{api::router_with_shutdown, ApiConfig, ChangeSignal, Diagnostics, Limits};
use axum::extract::ConnectInfo;
use canaveral_domain::{ErrorCode, Problem, Store};
use hyper::server::conn::http1;
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use std::{
    collections::HashMap,
    error::Error,
    future::Future,
    io,
    net::{IpAddr, SocketAddr},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::AsyncWriteExt,
    net::TcpListener,
    sync::{OwnedSemaphorePermit, Semaphore},
    task::JoinSet,
    time::{timeout, Instant},
};
use tokio_rustls::TlsAcceptor;

pub type ServerError = Box<dyn Error + Send + Sync>;

#[derive(Clone, Debug)]
pub struct ListenConfig {
    pub bind: SocketAddr,
    pub certificate: Option<PathBuf>,
    pub private_key: Option<PathBuf>,
    pub origin: Option<String>,
    pub dashboard: Option<PathBuf>,
    pub limits: Limits,
}

impl Default for ListenConfig {
    fn default() -> Self {
        Self {
            bind: ([127, 0, 0, 1], 8080).into(),
            certificate: None,
            private_key: None,
            origin: None,
            dashboard: None,
            limits: Limits::default(),
        }
    }
}

pub struct BoundListener {
    listener: TcpListener,
    tls: Option<TlsAcceptor>,
    api: ApiConfig,
}

impl BoundListener {
    pub async fn bind(config: ListenConfig) -> Result<Self, ServerError> {
        if !config.limits.valid() {
            return Err("invalid connection, stream or request limits".into());
        }
        let tls = match (config.certificate, config.private_key) {
            (Some(cert), Some(key)) => Some(load_tls(cert, key)?),
            (None, None) if config.bind.ip().is_loopback() => None,
            (None, None) => {
                return Err(
                    "a non-loopback listener requires TLS certificate and private key paths".into(),
                )
            }
            _ => return Err("configure both the TLS certificate and private key paths".into()),
        };
        let listener = TcpListener::bind(config.bind).await?;
        let scheme = if tls.is_some() { "https" } else { "http" };
        let origin = match config.origin {
            Some(origin) => {
                let url = reqwest::Url::parse(&origin).map_err(|_| "invalid configured origin")?;
                if url.scheme() != scheme || url.origin().ascii_serialization() != origin {
                    return Err("origin must be an HTTP(S) origin with the listener's scheme, without a path".into());
                }
                origin
            }
            None => {
                let url = reqwest::Url::parse(&format!("{scheme}://{}", listener.local_addr()?))?;
                url.origin().ascii_serialization()
            }
        };
        let api = ApiConfig {
            origin,
            secure: tls.is_some(),
            dashboard: config.dashboard,
            limits: config.limits,
            change_signal: ChangeSignal::default(),
        };
        Ok(Self { listener, tls, api })
    }

    pub fn change_signal(&self) -> ChangeSignal {
        self.api.change_signal.clone()
    }

    pub fn local_addr(&self) -> io::Result<SocketAddr> {
        self.listener.local_addr()
    }
}

fn load_tls(cert: PathBuf, key: PathBuf) -> Result<TlsAcceptor, ServerError> {
    use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer};
    let invalid = |_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "could not load TLS certificate or private key",
        )
    };
    let chain = CertificateDer::pem_file_iter(cert)
        .map_err(invalid)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(invalid)?;
    let key = PrivateKeyDer::from_pem_file(key).map_err(invalid)?;
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_no_client_auth()
    .with_single_cert(chain, key)
    .map_err(|_| "TLS certificate and key are invalid or do not match")?;
    Ok(TlsAcceptor::from(Arc::new(config)))
}

/// Serve HTTP or TLS against the injected store until shutdown is ready.
/// Initialisation and the local host task are separately callable.
pub async fn serve<S: Store + 'static>(
    listener: BoundListener,
    store: Arc<S>,
    shutdown: impl Future<Output = ()>,
) -> Result<(), ServerError> {
    serve_with_diagnostics(listener, store, shutdown, None).await
}

/// Run HTTP and an injected workload engine on the same standalone node.
pub async fn serve_with_workloads<S, D>(
    listener: BoundListener,
    store: Arc<S>,
    shutdown: impl Future<Output = ()>,
    diagnostics: Option<Diagnostics<S>>,
    mut reconciler: crate::reconcile::Reconciler<D>,
) -> Result<(), ServerError>
where
    S: Store + 'static,
    D: crate::workload_host::WorkloadDriver,
{
    if !store
        .ephemeral_clock_available()
        .await
        .map_err(|error| io::Error::other(format!("read workload clock authority: {error:?}")))?
    {
        return Err(ErrorCode::ServiceClockUnavailable.code().into());
    }
    let signal = listener.change_signal();
    tokio::select! {
        result = serve_with_diagnostics(listener, Arc::clone(&store), shutdown, diagnostics) => result,
        () = reconciler.run(&*store, &signal) => unreachable!("reconciliation runs until cancellation"),
    }
}

/// Serve with local diagnostics supplied by the control process.
pub async fn serve_with_diagnostics<S: Store + 'static>(
    listener: BoundListener,
    store: Arc<S>,
    shutdown: impl Future<Output = ()>,
    diagnostics: Option<Diagnostics<S>>,
) -> Result<(), ServerError> {
    let limits = listener.api.limits;
    let slots = ConnectionLimit::new(limits);
    let response = connection_refusal();
    let mut next_refusal = Instant::now();
    let (active, stop) = tokio::sync::watch::channel(());
    let app = router_with_shutdown(store, listener.api, Some(stop), diagnostics)
        .await
        .map_err(|code| code.title())?;
    let mut connections = JoinSet::new();
    tokio::pin!(shutdown);
    let mut retry_at = tokio::time::Instant::now();
    loop {
        tokio::select! {
            _ = &mut shutdown => break,
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            (mut stream, peer) = accept_resilient(|| listener.listener.accept(), &mut retry_at) => {
                let Some(permit) = slots.take(peer.ip()) else {
                    // A TLS client cannot read an HTTP reply before a handshake.
                    // Never start an extra handshake or task at admission capacity.
                    if listener.tls.is_none() && Instant::now() >= next_refusal {
                        next_refusal = Instant::now() + Duration::from_millis(25);
                        let _ = timeout(Duration::from_millis(50), stream.write_all(&response)).await;
                    }
                    continue;
                };
                let service = TowerToHyperService::new(app.clone()
                    .layer(axum::Extension(ConnectInfo(peer)))
                    .layer(axum::Extension(Arc::new(permit))));

                let tls = listener.tls.clone();
                connections.spawn(async move {
                    let mut http = http1::Builder::new();
                    http.timer(hyper_util::rt::TokioTimer::new()).header_read_timeout(limits.header_timeout)
                        .max_buf_size(16 * 1024).max_headers(64);
                    if let Some(tls) = tls {
                        if let Ok(Ok(stream)) = timeout(Duration::from_secs(10), tls.accept(stream)).await {
                            let _ = http.serve_connection(TokioIo::new(stream), service).with_upgrades().await;
                        }
                    } else {
                        let _ = http.serve_connection(TokioIo::new(stream), service).with_upgrades().await;
                    }
                });
            }
        }
    }
    let _ = active.send(());
    drop(app);
    connections.shutdown().await;
    active.closed().await;
    Ok(())
}

type PrefixCounts = Arc<Mutex<HashMap<Prefix, usize>>>;

struct ConnectionLimit {
    slots: Arc<Semaphore>,
    per_prefix: usize,
    prefixes: PrefixCounts,
}

pub(crate) struct ConnectionPermit {
    _slot: OwnedSemaphorePermit,
    prefix: Option<(PrefixCounts, Prefix)>,
}

impl ConnectionLimit {
    fn new(limits: Limits) -> Self {
        Self {
            slots: Arc::new(Semaphore::new(limits.connections)),
            per_prefix: limits.connections_per_prefix,
            prefixes: PrefixCounts::default(),
        }
    }

    fn take(&self, ip: IpAddr) -> Option<ConnectionPermit> {
        let slot = Arc::clone(&self.slots).try_acquire_owned().ok()?;
        let prefix = if ip.to_canonical().is_loopback() {
            None
        } else {
            let prefix = Prefix::from(ip);
            let mut prefixes = self.prefixes.lock().ok()?;
            let count = prefixes.entry(prefix).or_default();
            if *count >= self.per_prefix {
                return None;
            }
            *count += 1;
            Some((Arc::clone(&self.prefixes), prefix))
        };
        Some(ConnectionPermit {
            _slot: slot,
            prefix,
        })
    }
}

impl Drop for ConnectionPermit {
    fn drop(&mut self) {
        if let Some((counts, prefix)) = &self.prefix {
            if let Ok(mut counts) = counts.lock() {
                let count = counts.get_mut(prefix).expect("registered prefix");
                *count -= 1;
                if *count == 0 {
                    counts.remove(prefix);
                }
            }
        }
    }
}

fn connection_refusal() -> Vec<u8> {
    let problem =
        serde_json::to_string(&Problem::from(ErrorCode::RateLimited)).expect("fixed problem body");
    format!(
        "HTTP/1.1 429 Too Many Requests\r\nContent-Type: application/problem+json\r\nContent-Length: {}\r\nRetry-After: 1\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n{problem}",
        problem.len(),
    ).into_bytes()
}

pub(crate) async fn accept_resilient<T, F, Attempt>(
    mut accept: F,
    retry_at: &mut tokio::time::Instant,
) -> T
where
    F: FnMut() -> Attempt,
    Attempt: Future<Output = io::Result<T>>,
{
    loop {
        if *retry_at > tokio::time::Instant::now() {
            tokio::time::sleep_until(*retry_at).await;
        }
        match accept().await {
            Ok(peer) => return peer,
            Err(error) => {
                *retry_at = tokio::time::Instant::now() + accept_backoff(&error);
                tracing::warn!(kind = ?error.kind(), "listener accept failed");
            }
        }
    }
}

fn accept_backoff(error: &io::Error) -> Duration {
    match error.raw_os_error() {
        Some(libc::ECONNABORTED | libc::EINTR) => Duration::from_millis(10),
        _ => Duration::from_millis(100),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_limit_counts_prefixes_and_releases_slots() {
        for (one, same_prefix, different_prefix) in [
            ("192.0.2.1", "::ffff:192.0.2.250", "192.0.3.1"),
            ("2001:db8:0:1::1", "2001:db8:0:1::32", "2001:db8:0:2::1"),
        ] {
            let limits = ConnectionLimit::new(Limits {
                connections: 4,
                connections_per_prefix: 1,
                ..Limits::default()
            });
            let first = limits.take(one.parse().unwrap()).unwrap();
            assert!(limits.take(same_prefix.parse().unwrap()).is_none());
            let other = limits.take(different_prefix.parse().unwrap()).unwrap();
            let local = limits.take("127.0.0.1".parse().unwrap()).unwrap();
            let mapped = limits.take("::ffff:127.0.0.1".parse().unwrap()).unwrap();
            assert!(limits.take("::1".parse().unwrap()).is_none());
            drop(first);
            assert!(limits.take(same_prefix.parse().unwrap()).is_some());
            drop((other, local, mapped));
            assert!(limits.prefixes.lock().unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn transient_accept_errors_retry_the_listener() {
        let start = tokio::time::Instant::now();
        let mut retry_at = start;
        let mut outcomes = [
            Err(io::Error::from_raw_os_error(libc::EMFILE)),
            Err(io::Error::from_raw_os_error(libc::ENFILE)),
            Err(io::Error::from_raw_os_error(libc::ECONNABORTED)),
            Ok("valid connection"),
        ]
        .into_iter();
        let result = timeout(
            Duration::from_secs(2),
            accept_resilient(
                || std::future::ready(outcomes.next().unwrap()),
                &mut retry_at,
            ),
        )
        .await
        .unwrap();
        assert_eq!(result, "valid connection");
        assert!(start.elapsed() >= Duration::from_millis(210));
    }
}
