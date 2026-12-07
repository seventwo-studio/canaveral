use super::registry_fixture::{reply, request, Registry};
use canaveral_container::registry::{
    PullError, PullLimits, PulledImage, RegistryClient, RegistryCredentials, RegistryLogin,
    RegistryProject, RegistryReference,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::Arc;

const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const CONFIG: &str = "application/vnd.oci.image.config.v1+json";
const LAYER: &str = "application/vnd.oci.image.layer.v1.tar";
const OCTETS: &str = "application/octet-stream";

struct Anonymous;

impl RegistryCredentials for Anonymous {
    fn bearer_login(
        &self,
        _: RegistryProject,
        _: &str,
        _: &str,
        _: &reqwest::Url,
    ) -> Result<Option<RegistryLogin>, PullError> {
        Ok(None)
    }
}

fn client(project: RegistryProject, root: &Path) -> RegistryClient {
    RegistryClient::new(
        project,
        Arc::new(Anonymous),
        root.join("root"),
        PullLimits {
            expanded_bytes: 32 << 20,
            layer_bytes: 32 << 20,
            total_bytes: 32 << 20,
            ..PullLimits::default()
        },
    )
    .unwrap()
}

fn run(future: impl std::future::Future<Output = PulledImage>) -> PulledImage {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

pub fn external(root: &Path, project: RegistryProject, reference: &str) -> PulledImage {
    let client = client(project, root);
    run(async {
        let reference = RegistryReference::parse(reference).unwrap();
        let pin = client.resolve(&reference).await.unwrap();
        client.pull(&pin).await.unwrap()
    })
}

pub fn loopback(root: &Path, project: RegistryProject) -> PulledImage {
    let executable = fs::read(root.join("registry-hello")).unwrap();
    let mut layer = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_ustar();
    header.set_mode(0o755);
    header.set_size(executable.len() as u64);
    layer
        .append_data(&mut header, "hello", executable.as_slice())
        .unwrap();
    let layer = layer.into_inner().unwrap();
    let layer_digest = digest(&layer);
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        _ => panic!("unsupported architecture"),
    };
    let config = serde_json::to_vec(&json!({
        "os":"linux", "architecture":arch,
        "rootfs":{"type":"layers","diff_ids":[layer_digest]},
    }))
    .unwrap();
    let config_digest = digest(&config);
    let manifest = serde_json::to_vec(&json!({
        "schemaVersion":2, "mediaType":MANIFEST,
        "config":{"mediaType":CONFIG,"digest":config_digest,"size":config.len()},
        "layers":[{"mediaType":LAYER,"digest":layer_digest,"size":layer.len()}],
    }))
    .unwrap();
    let manifest_digest = digest(&manifest);
    let routes = BTreeMap::from([
        (
            "/v2/fixture/hello/manifests/initial".to_owned(),
            (MANIFEST, manifest.clone()),
        ),
        (
            format!("/v2/fixture/hello/manifests/{manifest_digest}"),
            (MANIFEST, manifest),
        ),
        (
            format!("/v2/fixture/hello/blobs/{config_digest}"),
            (OCTETS, config),
        ),
        (
            format!("/v2/fixture/hello/blobs/{layer_digest}"),
            (OCTETS, layer),
        ),
    ]);

    let cert = CertificateDer::from(fs::read(root.join("registry-cert.der")).unwrap());
    let key = PrivateKeyDer::from(PrivatePkcs8KeyDer::from(
        fs::read(root.join("registry-key.der")).unwrap(),
    ));
    let config = Arc::new(
        rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert], key)
            .unwrap(),
    );
    let registry = Registry::spawn(move |socket| {
        let server = rustls::ServerConnection::new(config.clone()).unwrap();
        let mut stream = rustls::StreamOwned::new(server, socket);
        let Some(request) = request(&mut stream) else {
            return;
        };
        assert!(request.authorization.is_none());
        if let Some((kind, body)) = routes.get(&request.path) {
            reply(&mut stream, 200, &[("Content-Type", kind)], body).unwrap();
        } else {
            reply(&mut stream, 404, &[], &[]).unwrap();
        }
        stream.conn.send_close_notify();
        let _ = stream.conn.write_tls(&mut stream.sock);
    });
    let reference = format!("{}/fixture/hello:initial", registry.address);
    let image = external(root, project, &reference);
    assert!(image.image_digest().as_str().ends_with(&manifest_digest));
    image
}

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}
