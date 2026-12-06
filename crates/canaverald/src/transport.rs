use crate::{api::router_with_shutdown, ApiConfig, ChangeSignal, Diagnostics, Limits};
use axum::{
    body::Body,
    extract::{ConnectInfo, Request},
    http::{header, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
};
use canaveral_domain::Store;
use hyper::server::conn::http1;
use hyper_util::{rt::TokioIo, service::TowerToHyperService};
use std::{
    error::Error, future::Future, io, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration,
};
use tokio::{net::TcpListener, task::JoinSet, time::timeout};
use tokio_rustls::TlsAcceptor;
use tower_http::services::{ServeDir, ServeFile};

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

/// Serve with local diagnostics supplied by the control process.
pub async fn serve_with_diagnostics<S: Store + 'static>(
    listener: BoundListener,
    store: Arc<S>,
    shutdown: impl Future<Output = ()>,
    diagnostics: Option<Diagnostics<S>>,
) -> Result<(), ServerError> {
    let slots = Arc::new(tokio::sync::Semaphore::new(listener.api.limits.connections));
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
            (stream, peer) = accept_resilient(|| listener.listener.accept(), &mut retry_at) => {
                let Ok(permit) = Arc::clone(&slots).try_acquire_owned() else { continue; };
                let service = TowerToHyperService::new(app.clone()
                    .layer(axum::Extension(ConnectInfo(peer)))
                    .layer(axum::Extension(Arc::new(permit))));

                let tls = listener.tls.clone();
                connections.spawn(async move {
                    let mut http = http1::Builder::new();
                    http.timer(hyper_util::rt::TokioTimer::new()).header_read_timeout(Duration::from_secs(10))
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

async fn accept_resilient<T, F, Attempt>(mut accept: F, retry_at: &mut tokio::time::Instant) -> T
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

pub(crate) async fn static_file(directory: PathBuf, request: Request) -> Response {
    if !matches!(*request.method(), Method::GET | Method::HEAD) {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }
    let path = request.uri().path();
    let navigation = !path.rsplit('/').next().unwrap_or_default().contains('.')
        && request
            .headers()
            .get(header::ACCEPT)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| {
                value.split(',').any(|entry| {
                    entry
                        .split(';')
                        .next()
                        .is_some_and(|mime| mime.trim() == "text/html")
                })
            });
    let method = request.method().clone();
    let conditionals = request.headers().clone();
    let mut dir = ServeDir::new(&directory);
    let mut response = match dir.try_call(request).await {
        Ok(response) => response.map(Body::new),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    };
    if navigation && response.status() == StatusCode::NOT_FOUND {
        let mut fallback = Request::new(Body::empty());
        *fallback.method_mut() = method;
        for name in [header::IF_MODIFIED_SINCE, header::IF_UNMODIFIED_SINCE] {
            if let Some(value) = conditionals.get(&name) {
                fallback.headers_mut().insert(name, value.clone());
            }
        }
        let mut file = ServeFile::new(directory.join("index.html"));
        response = match file.try_call(fallback).await {
            Ok(response) => response.map(Body::new),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        };
    }
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;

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
