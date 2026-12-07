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
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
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

fn client(project: RegistryProject, staging: &Path) -> RegistryClient {
    RegistryClient::new(
        project,
        Arc::new(Anonymous),
        staging.into(),
        PullLimits {
            expanded_bytes: 32 << 20,
            layer_bytes: 32 << 20,
            total_bytes: 32 << 20,
            ..PullLimits::default()
        },
    )
    .unwrap()
}

fn run<T>(future: impl std::future::Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future)
}

pub fn external(root: &Path, project: RegistryProject, reference: &str) -> PulledImage {
    pull(&client(project, &root.join("root")), reference).unwrap()
}

fn pull(client: &RegistryClient, reference: &str) -> Result<PulledImage, PullError> {
    run(async {
        let reference = RegistryReference::parse(reference)?;
        let pin = client.resolve(&reference).await?;
        client.pull(&pin).await
    })
}

pub fn check(reference: &str) {
    use std::os::unix::fs::PermissionsExt;
    let stage = tempfile::Builder::new()
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap();
    let id = uuid::Uuid::from_u128(1).try_into().unwrap();
    let client = RegistryClient::new(
        RegistryProject {
            organisation: id,
            project: id,
        },
        Arc::new(Anonymous),
        stage.path().into(),
        PullLimits::default(),
    )
    .unwrap();
    let verified = pull(&client, reference).unwrap_or_else(|error| {
        eprintln!("verify registry image: {error}");
        std::process::exit(1);
    });
    println!("Verified {}", verified.image_digest().as_str());
}

pub fn loopback(root: &Path, project: RegistryProject) -> PulledImage {
    // Build the layer with Go's PAX writer, including the fractional
    // mtime that makes it emit a local extended header.
    let layer = Command::new(root.join("tar-header"))
        .arg("write-pax")
        .stdin(fs::File::open(root.join("registry-hello")).unwrap())
        .output()
        .unwrap();
    assert!(layer.status.success(), "Go PAX fixture writer failed");
    serve_layer(root, project, layer.stdout).unwrap()
}

pub fn refuses_ambiguous_tar(root: &Path, project: RegistryProject) {
    let mut archive = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_ustar();
    header.set_path("ambiguous/").unwrap();
    header.set_mode(0o644);
    header.set_size(512);
    header.as_mut_bytes()[156] = 0;
    header.set_cksum();
    archive.append(&header, &[0; 512][..]).unwrap();
    let archive = archive.into_inner().unwrap();
    // Go classifies this harmless header as a directory. The scanner
    // must refuse it before the real engine can receive any bytes.
    let mut go = Command::new(root.join("tar-header"))
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    go.stdin.take().unwrap().write_all(&archive).unwrap();
    assert!(go.wait().unwrap().success());
    let result = serve_layer(root, project, archive);
    assert!(matches!(result, Err(PullError::UnpackBudget(ref refusal))
        if refusal.rule == "ambiguous-trailing-slash"));
}

fn serve_layer(
    root: &Path,
    project: RegistryProject,
    layer: Vec<u8>,
) -> Result<PulledImage, PullError> {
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
    let ca = fs::read(root.join("registry-ca.pem")).unwrap();
    let client = |ca| {
        RegistryClient::native_fixture(
            project,
            Arc::new(Anonymous),
            root.join("root"),
            PullLimits {
                layer_bytes: 32 << 20,
                total_bytes: 32 << 20,
                expanded_bytes: 32 << 20,
                ..PullLimits::default()
            },
            ca,
        )
    };
    // The test process names the fixture CA in SSL_CERT_FILE. Loading
    // system roots must still reject it until the fixture supplies it.
    assert_eq!(
        pull(&client(None)?, &reference).err(),
        Some(PullError::Transport)
    );
    let client = client(Some(&ca))?;
    let image = pull(&client, &reference)?;
    assert!(image.image_digest().as_str().ends_with(&manifest_digest));
    Ok(image)
}

fn digest(bytes: &[u8]) -> String {
    format!("sha256:{:x}", Sha256::digest(bytes))
}
