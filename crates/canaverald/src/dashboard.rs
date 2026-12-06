use crate::ApiError;
use axum::{
    body::Body,
    extract::Request,
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::{IntoResponse, Response},
};
use canaveral_domain::ErrorCode;
use ring::digest::{digest, SHA256};
use rustix::{
    fs::{open, openat, Mode, OFlags},
    io::Errno,
};
use std::{
    fs::File,
    io::{self, Read},
    path::PathBuf,
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};

use crate::asset_types::{content_type, fingerprinted};

const INDEX: &str = "index.html";
#[cfg(not(feature = "embedded-dashboard"))]
const PLACEHOLDER: &[u8] = b"<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><title>Canaveral</title><h1>Canaveral</h1><p>The dashboard is not included in this build. The <a href=\"/api/v1/installation\">Canaveral API</a> is available.</p></html>";
const POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; style-src-elem 'self' 'unsafe-inline'; style-src-attr 'none'; font-src 'self'; img-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

#[cfg(feature = "embedded-dashboard")]
struct EmbeddedRepresentation {
    bytes: &'static [u8],
    etag: &'static str,
}

#[cfg(feature = "embedded-dashboard")]
struct EmbeddedAsset {
    path: &'static str,
    content_type: &'static str,
    immutable: bool,
    identity: EmbeddedRepresentation,
    gzip: Option<EmbeddedRepresentation>,
}

#[cfg(feature = "embedded-dashboard")]
mod embedded {
    use super::{EmbeddedAsset, EmbeddedRepresentation};
    include!(concat!(env!("OUT_DIR"), "/dashboard_assets.rs"));
}

pub fn embedded_digest() -> Option<&'static str> {
    #[cfg(feature = "embedded-dashboard")]
    return Some(embedded::DIGEST);
    #[cfg(not(feature = "embedded-dashboard"))]
    None
}

#[derive(Clone)]
pub(crate) struct Dashboard {
    directory: Option<Arc<PathBuf>>,
    secure: bool,
    policy: HeaderValue,
}

impl Dashboard {
    pub fn new(directory: Option<PathBuf>, origin: &str, secure: bool) -> Self {
        // Use the configured authority, never the incoming Host header.
        let websocket = origin
            .split_once("://")
            .filter(|(_, authority)| {
                !authority.is_empty()
                    && authority.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric()
                            || matches!(byte, b'-' | b'.' | b':' | b'[' | b']')
                    })
            })
            .map(|(_, authority)| {
                let scheme = if secure { "wss" } else { "ws" };
                format!(" {scheme}://{authority}")
            })
            .unwrap_or_default();
        let policy = HeaderValue::from_str(&format!("{POLICY}; connect-src 'self'{websocket}"))
            .expect("validated policy");
        Self {
            directory: directory.map(Arc::new),
            secure,
            policy,
        }
    }

    pub async fn serve(&self, request: Request) -> Response {
        let path = request.uri().path();
        let Some(key) = asset_key(path) else {
            return StatusCode::NOT_FOUND.into_response();
        };
        if key == "api" || key.starts_with("api/") {
            return api_not_found();
        }
        let method = request.method();
        if !matches!(*method, Method::GET | Method::HEAD) {
            return (
                StatusCode::METHOD_NOT_ALLOWED,
                [(header::ALLOW, "GET, HEAD")],
            )
                .into_response();
        }
        let accepts_html = accepts_navigation(request.headers());
        let want_gzip = accepts_gzip(request.headers());
        let name = if key.is_empty() { INDEX } else { &key };
        let asset = match self.lookup(name, want_gzip).await {
            Lookup::Asset(asset) => Some(asset),
            Lookup::Missing if accepts_html && navigation(&key) && name != INDEX => {
                match self.lookup(INDEX, want_gzip).await {
                    Lookup::Asset(asset) => Some(asset),
                    _ => None,
                }
            }
            _ => None,
        };
        match asset {
            Some(asset) => self.respond(asset, method, request.headers()),
            None => StatusCode::NOT_FOUND.into_response(),
        }
    }

    async fn lookup(&self, path: &str, want_gzip: bool) -> Lookup {
        if let Some(directory) = &self.directory {
            let directory = Arc::clone(directory);
            let name = path.to_owned();
            return tokio::task::spawn_blocking(move || read_file(&directory, &name))
                .await
                .unwrap_or(Lookup::Blocked);
        }
        #[cfg(feature = "embedded-dashboard")]
        if let Ok(index) = embedded::ASSETS.binary_search_by_key(&path, |asset| asset.path) {
            let asset = &embedded::ASSETS[index];
            let encoded = asset.gzip.as_ref().filter(|_| want_gzip);
            let representation = encoded.unwrap_or(&asset.identity);
            return Lookup::Asset(Asset {
                bytes: Bytes::Static(representation.bytes),
                etag: representation.etag.into(),
                content_type: asset.content_type,
                immutable: asset.immutable,
                modified: None,
                gzip: encoded.is_some(),
                vary: asset.gzip.is_some(),
            });
        }
        #[cfg(not(feature = "embedded-dashboard"))]
        {
            let _ = want_gzip;
            if path == INDEX {
                return Lookup::Asset(Asset::new(Bytes::Static(PLACEHOLDER), path, None));
            }
        }
        Lookup::Missing
    }

    fn respond(&self, asset: Asset, method: &Method, headers: &HeaderMap) -> Response {
        let cached = not_modified(headers, &asset);
        let length = asset.bytes.len();
        let mut response = if cached {
            StatusCode::NOT_MODIFIED.into_response()
        } else if method == Method::HEAD {
            Body::empty().into_response()
        } else {
            asset.bytes.into_body().into_response()
        };
        let headers = response.headers_mut();
        if !cached {
            headers.insert(header::CONTENT_LENGTH, HeaderValue::from(length));
        }
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(asset.content_type),
        );
        headers.insert(
            header::ETAG,
            HeaderValue::from_str(&asset.etag).expect("hex ETag"),
        );
        let html = asset.content_type.starts_with("text/html");
        let cache = if asset.immutable && !html {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        };
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
        headers.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        if let Some(modified) = asset
            .modified
            .filter(|modified| modified.duration_since(UNIX_EPOCH).is_ok())
        {
            headers.insert(
                header::LAST_MODIFIED,
                HeaderValue::from_str(&httpdate::fmt_http_date(modified)).expect("HTTP date"),
            );
        }
        if asset.vary {
            headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        }
        if asset.gzip {
            headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        }
        if html {
            headers.insert(header::CONTENT_SECURITY_POLICY, self.policy.clone());
            headers.insert(
                header::REFERRER_POLICY,
                HeaderValue::from_static("no-referrer"),
            );
            headers.insert(
                "cross-origin-opener-policy",
                HeaderValue::from_static("same-origin"),
            );
            if self.secure {
                headers.insert(
                    header::STRICT_TRANSPORT_SECURITY,
                    HeaderValue::from_static("max-age=31536000"),
                );
            }
        }
        response
    }
}

pub(crate) fn api_not_found() -> Response {
    let mut response = ApiError(ErrorCode::NotFound).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

enum Lookup {
    Asset(Asset),
    Missing,
    Blocked,
}

enum Bytes {
    Static(&'static [u8]),
    Owned(Vec<u8>),
}

impl Bytes {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Static(bytes) => bytes,
            Self::Owned(bytes) => bytes,
        }
    }

    fn len(&self) -> usize {
        self.as_slice().len()
    }

    fn into_body(self) -> Body {
        match self {
            Self::Static(bytes) => Body::from(bytes),
            Self::Owned(bytes) => Body::from(bytes),
        }
    }
}

struct Asset {
    bytes: Bytes,
    etag: String,
    modified: Option<SystemTime>,
    content_type: &'static str,
    immutable: bool,
    gzip: bool,
    vary: bool,
}

impl Asset {
    fn new(bytes: Bytes, path: &str, modified: Option<SystemTime>) -> Self {
        let hash = digest(&SHA256, bytes.as_slice());
        use std::fmt::Write as _;
        let mut etag = String::from("\"sha256-");
        for byte in hash.as_ref() {
            write!(etag, "{byte:02x}").expect("write to string");
        }
        etag.push('"');
        Self {
            bytes,
            etag,
            modified,
            content_type: content_type(path),
            immutable: fingerprinted(path),
            gzip: false,
            vary: false,
        }
    }
}

fn read_file(directory: &std::path::Path, name: &str) -> Lookup {
    // Open each component relative to the preceding directory descriptor.
    // Even a concurrent rename cannot redirect resolution through a symlink.
    let directory_flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
    let result = (|| -> Result<Lookup, Errno> {
        let mut fd = open(directory, directory_flags, Mode::empty())?;
        let mut segments = name.split('/').peekable();
        while let Some(segment) = segments.next() {
            let flags = if segments.peek().is_some() {
                directory_flags
            } else {
                OFlags::RDONLY | OFlags::NONBLOCK | OFlags::CLOEXEC
            };
            fd = openat(&fd, segment, flags | OFlags::NOFOLLOW, Mode::empty())?;
        }
        let mut file = File::from(fd);
        let metadata = file.metadata().map_err(io_errno)?;
        if !metadata.is_file() {
            return Ok(Lookup::Blocked);
        }
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(io_errno)?;
        Ok(Lookup::Asset(Asset::new(
            Bytes::Owned(bytes),
            name,
            metadata.modified().ok(),
        )))
    })();
    match result {
        Ok(asset) => asset,
        Err(Errno::NOENT) => Lookup::Missing,
        Err(_) => Lookup::Blocked,
    }
}

fn io_errno(error: io::Error) -> Errno {
    Errno::from_raw_os_error(error.raw_os_error().unwrap_or(libc::EIO))
}

fn asset_key(path: &str) -> Option<String> {
    let path = path.strip_prefix('/')?;
    if path.is_empty() {
        return Some(String::new());
    }
    if path.starts_with('/') {
        return None;
    }
    let path = path.strip_suffix('/').unwrap_or(path);
    let mut key = String::new();
    for segment in path.split('/') {
        if segment.is_empty() {
            return None;
        }
        let first = key.len();
        let mut remaining = segment.bytes();
        let mut decoded = Vec::with_capacity(segment.len());
        while let Some(byte) = remaining.next() {
            let byte = if byte == b'%' {
                let high = (remaining.next()? as char).to_digit(16)?;
                let low = (remaining.next()? as char).to_digit(16)?;
                ((high << 4) + low) as u8
            } else {
                byte
            };
            if matches!(byte, b'/' | b'\\' | b'%') || byte.is_ascii_control() {
                return None;
            }
            decoded.push(byte);
        }
        let segment = std::str::from_utf8(&decoded).ok()?;
        if segment.starts_with('.') {
            return None;
        }
        if first > 0 {
            key.push('/');
        }
        key.push_str(segment);
    }
    Some(key)
}

fn navigation(key: &str) -> bool {
    key != "assets"
        && !key.starts_with("assets/")
        && key
            .rsplit('/')
            .next()
            .is_some_and(|last| !last.contains('.'))
}

fn accepts_navigation(headers: &HeaderMap) -> bool {
    accepts(headers, header::ACCEPT, "text/html").unwrap_or(false)
}

fn accepts_gzip(headers: &HeaderMap) -> bool {
    accepts(headers, header::ACCEPT_ENCODING, "gzip")
        .or_else(|| accepts(headers, header::ACCEPT_ENCODING, "*"))
        .unwrap_or(false)
}

fn accepts(headers: &HeaderMap, name: header::HeaderName, target: &str) -> Option<bool> {
    headers
        .get_all(name)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .find_map(|entry| {
            let mut fields = entry.split(';').map(str::trim);
            if !fields.next()?.eq_ignore_ascii_case(target) {
                return None;
            }
            Some(
                fields
                    .find_map(|field| field.strip_prefix("q="))
                    .is_none_or(|value| value.parse::<f32>().is_ok_and(|q| q > 0.0 && q <= 1.0)),
            )
        })
}

fn not_modified(headers: &HeaderMap, asset: &Asset) -> bool {
    if headers.contains_key(header::IF_NONE_MATCH) {
        return headers
            .get_all(header::IF_NONE_MATCH)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(','))
            .map(str::trim)
            .any(|tag| tag == "*" || tag.strip_prefix("W/").unwrap_or(tag) == asset.etag);
    }
    let since = headers
        .get(header::IF_MODIFIED_SINCE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| httpdate::parse_http_date(value).ok());
    match (since, asset.modified) {
        (Some(since), Some(modified)) => modified
            .duration_since(since)
            .map_or(true, |elapsed| elapsed.as_secs() == 0),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    const FIXTURE_SCRIPT: &str = "/assets/main-A1b2c3D_.js";
    const FIXTURE_INDEX: &[u8] = include_bytes!("../tests/fixtures/dashboard/index.html");

    fn request(method: Method, path: &str, headers: &[(&str, &str)]) -> Request {
        let mut builder = Request::builder().method(method).uri(path);
        for (key, value) in headers {
            builder = builder.header(*key, *value);
        }
        builder.body(Body::empty()).unwrap()
    }

    async fn assert_serving_rules(dashboard: &Dashboard) {
        let html = [("accept", "text/html"), ("host", "foreign.example")];
        let index = dashboard.serve(request(Method::GET, "/", &html)).await;
        assert_eq!(index.status(), StatusCode::OK);
        let headers = index.headers().clone();
        assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
        assert_eq!(headers[header::CONTENT_TYPE], "text/html; charset=utf-8");
        assert_eq!(headers[header::REFERRER_POLICY], "no-referrer");
        assert_eq!(headers["cross-origin-opener-policy"], "same-origin");
        assert_eq!(headers[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        let policy = headers[header::CONTENT_SECURITY_POLICY].to_str().unwrap();
        assert!(policy.contains("frame-ancestors 'none'"));
        assert!(policy.contains("script-src 'self';"));
        assert!(!policy.contains("foreign.example"));
        if dashboard.secure {
            assert!(policy.ends_with("connect-src 'self' wss://localhost:8443"));
            assert_eq!(
                headers[header::STRICT_TRANSPORT_SECURITY],
                "max-age=31536000"
            );
        } else {
            assert!(policy.ends_with("connect-src 'self' ws://localhost:8080"));
            assert!(!headers.contains_key(header::STRICT_TRANSPORT_SECURITY));
        }
        assert_eq!(
            to_bytes(index.into_body(), 4096).await.unwrap(),
            FIXTURE_INDEX
        );
        let fallback = dashboard
            .serve(request(Method::GET, "/projects/local/", &html))
            .await;
        assert_eq!(fallback.status(), StatusCode::OK);
        assert_eq!(fallback.headers()[header::ETAG], headers[header::ETAG]);
        assert_eq!(
            to_bytes(fallback.into_body(), 4096).await.unwrap(),
            FIXTURE_INDEX
        );

        let validator = format!(
            "\"different\", W/{}",
            headers[header::ETAG].to_str().unwrap()
        );
        let cached = dashboard
            .serve(request(Method::GET, "/", &[("if-none-match", &validator)]))
            .await;
        assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            cached.headers()[header::CONTENT_SECURITY_POLICY],
            headers[header::CONTENT_SECURITY_POLICY]
        );
        assert!(to_bytes(cached.into_body(), 0).await.unwrap().is_empty());
        let head = dashboard.serve(request(Method::HEAD, "/", &[])).await;
        assert_eq!(head.status(), StatusCode::OK);
        assert_eq!(
            head.headers()[header::CONTENT_LENGTH],
            headers[header::CONTENT_LENGTH]
        );
        assert!(to_bytes(head.into_body(), 0).await.unwrap().is_empty());
        let not_allowed = dashboard.serve(request(Method::POST, "/", &html)).await;
        assert_eq!(not_allowed.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(not_allowed.headers()[header::ALLOW], "GET, HEAD");

        for path in [
            "/assets",
            "/assets/",
            "/assets/absent",
            "/no.js",
            "/assets/../index.html",
            "/assets/%2e%2E/index.html",
            "/assets%2fmain-A1b2c3D_.js",
            "/assets%5Cindex.html",
            "/projects//local",
            "/%252e%252e/index.html",
            "/.hidden",
            "/%61pi/v1/no",
        ] {
            let response = dashboard.serve(request(Method::GET, path, &html)).await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        }
        for accept in ["*/*", "application/json", "text/html;q=0"] {
            let response = dashboard
                .serve(request(
                    Method::GET,
                    "/projects/local",
                    &[("accept", accept)],
                ))
                .await;
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{accept}");
        }
        let script = dashboard
            .serve(request(Method::GET, FIXTURE_SCRIPT, &[]))
            .await;
        assert_eq!(script.status(), StatusCode::OK);
        assert_eq!(
            script.headers()[header::CACHE_CONTROL],
            "public, max-age=31536000, immutable"
        );
        assert_eq!(
            script.headers()[header::CONTENT_TYPE],
            "text/javascript; charset=utf-8"
        );
        assert_eq!(script.headers()[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        let appearance = dashboard
            .serve(request(Method::GET, "/appearance.js", &[]))
            .await;
        assert_eq!(appearance.headers()[header::CACHE_CONTROL], "no-cache");
        let api = dashboard
            .serve(request(Method::GET, "/api/v1/missing", &html))
            .await;
        assert_eq!(api.status(), StatusCode::NOT_FOUND);
        assert_eq!(api.headers()[header::CACHE_CONTROL], "no-store");
    }

    #[tokio::test]
    async fn dashboard_directory_obeys_hosting_rules_and_overrides_default() {
        let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dashboard");
        assert_serving_rules(&Dashboard::new(
            Some(directory),
            "http://localhost:8080",
            false,
        ))
        .await;
        let outside = tempfile::tempdir().unwrap();
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("escape.html"), "outside the dashboard").unwrap();
        std::os::unix::fs::symlink(outside.path(), directory.path().join("outside")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("escape.html"),
            directory.path().join("escape.html"),
        )
        .unwrap();
        std::fs::write(directory.path().join(INDEX), "directory override").unwrap();
        let dashboard = Dashboard::new(
            Some(directory.path().into()),
            "http://localhost:8080",
            false,
        );
        for path in ["/outside/escape.html", "/escape.html"] {
            assert_eq!(
                dashboard
                    .serve(request(Method::GET, path, &[("accept", "text/html")]))
                    .await
                    .status(),
                StatusCode::NOT_FOUND
            );
        }
        let response = dashboard.serve(request(Method::GET, "/", &[])).await;
        assert_eq!(
            to_bytes(response.into_body(), 1024).await.unwrap(),
            "directory override"
        );
    }

    #[cfg(not(feature = "embedded-dashboard"))]
    #[tokio::test]
    async fn dashboard_without_assets_serves_the_builtin_page() {
        let dashboard = Dashboard::new(None, "http://localhost:8080", false);
        let response = dashboard.serve(request(Method::GET, "/", &[])).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CACHE_CONTROL], "no-cache");
        let body = to_bytes(response.into_body(), 4096).await.unwrap();
        let body = std::str::from_utf8(&body).unwrap();
        assert!(body.contains("The dashboard is not included in this build"));
        assert!(body.contains("href=\"/api/v1/installation\""));
    }

    #[cfg(feature = "embedded-dashboard")]
    #[tokio::test]
    async fn embedded_dashboard_obeys_hosting_rules_and_negotiates_gzip() {
        let dashboard = Dashboard::new(None, "https://localhost:8443", true);
        let index = dashboard.serve(request(Method::GET, "/", &[])).await;
        assert_eq!(index.status(), StatusCode::OK);
        assert_eq!(embedded_digest().unwrap().len(), 64);
        // Real release assets differ from the fixture. The fixture build runs
        // all the cases below using the same build and serving paths.
        if to_bytes(index.into_body(), usize::MAX).await.unwrap() != FIXTURE_INDEX {
            return;
        }
        assert_serving_rules(&dashboard).await;
        let gzip = dashboard
            .serve(request(
                Method::GET,
                FIXTURE_SCRIPT,
                &[("accept-encoding", "gzip")],
            ))
            .await;
        let tag = gzip.headers()[header::ETAG].clone();
        assert_eq!(gzip.headers()[header::CONTENT_ENCODING], "gzip");
        assert_eq!(gzip.headers()[header::VARY], "Accept-Encoding");
        let encoded = to_bytes(gzip.into_body(), 4096).await.unwrap();
        assert!(encoded.starts_with(&[0x1f, 0x8b]));
        let identity = dashboard
            .serve(request(
                Method::GET,
                FIXTURE_SCRIPT,
                &[
                    ("if-none-match", tag.to_str().unwrap()),
                    ("accept-encoding", "*;q=1, gzip;q=0"),
                ],
            ))
            .await;
        assert_eq!(identity.status(), StatusCode::OK);
        assert_eq!(identity.headers()[header::VARY], "Accept-Encoding");
        assert_ne!(identity.headers()[header::ETAG], tag);
        assert!(!identity.headers().contains_key(header::CONTENT_ENCODING));
        assert!(encoded.len() < to_bytes(identity.into_body(), 4096).await.unwrap().len());
        let cached = dashboard
            .serve(request(
                Method::HEAD,
                FIXTURE_SCRIPT,
                &[
                    ("if-none-match", tag.to_str().unwrap()),
                    ("accept-encoding", "gzip"),
                ],
            ))
            .await;
        assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(cached.headers()[header::ETAG], tag);
    }
}
