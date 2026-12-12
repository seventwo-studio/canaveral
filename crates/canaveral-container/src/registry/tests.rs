use super::*;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use tempfile::TempDir;
use uuid::Uuid;

#[path = "../../tests/support/registry.rs"]
mod fixture;

const MANIFEST: &str = "application/vnd.oci.image.manifest.v1+json";
const DOCKER_MANIFEST: &str = "application/vnd.docker.distribution.manifest.v2+json";
const DOCKER_INDEX: &str = "application/vnd.docker.distribution.manifest.list.v2+json";
const CONFIG: &str = "application/vnd.oci.image.config.v1+json";
const DOCKER_CONFIG: &str = "application/vnd.docker.container.image.v1+json";
const OCTETS: &str = "application/octet-stream";
const LAYER: &str = "application/vnd.oci.image.layer.v1.tar";
const GZIP: &str = "application/vnd.docker.image.rootfs.diff.tar.gzip";
const TAG: &str = "/v2/acme/app/manifests/Latest";

type Routes = BTreeMap<String, (&'static str, Vec<u8>)>;

struct Login {
    calls: Mutex<Vec<RegistryProject>>,
}

impl RegistryCredentials for Login {
    fn bearer_login(
        &self,
        project: RegistryProject,
        source: &str,
        repo: &str,
        endpoint: &Url,
    ) -> Result<Option<RegistryLogin>, PullError> {
        assert!(source.starts_with("127.0.0.1:"));
        assert_eq!(repo, "acme/app");
        assert_eq!(endpoint.path(), "/token");
        self.calls.lock().unwrap().push(project);
        Ok((project == scope(1)).then(|| RegistryLogin {
            username: "fixture".into(),
            password: "example".into(),
        }))
    }
}

fn scope(id: u128) -> RegistryProject {
    RegistryProject {
        organisation: Uuid::from_u128(10).try_into().unwrap(),
        project: Uuid::from_u128(id).try_into().unwrap(),
    }
}

fn stage() -> TempDir {
    tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .unwrap()
}

fn client(id: u128, dir: &TempDir, limits: PullLimits) -> RegistryClient {
    RegistryClient::build(
        scope(id),
        Arc::new(Login {
            calls: Mutex::default(),
        }),
        dir.path().into(),
        limits,
        true,
    )
    .unwrap()
}

fn run(future: impl std::future::Future<Output = ()>) {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(future);
}

fn reference(registry: &fixture::Registry) -> RegistryReference {
    RegistryReference::parse(&format!("{}/acme/app:Latest", registry.address)).unwrap()
}

fn descriptor(kind: &str, bytes: &[u8]) -> Value {
    json!({"mediaType":kind,"size":bytes.len(),"digest":digest(bytes)})
}

fn lookup(routes: &Routes, path: &str, stream: &mut TcpStream) {
    if let Some((kind, body)) = routes.get(path) {
        let _ = fixture::reply(stream, 200, &[("Content-Type", kind)], body);
    } else {
        let _ = fixture::reply(stream, 404, &[], &[]);
    }
}

fn serve(routes: Routes) -> fixture::Registry {
    fixture::Registry::spawn(move |mut stream| {
        if let Some(request) = fixture::request(&mut stream) {
            lookup(&routes, &request.path, &mut stream);
        }
    })
}

struct Image {
    layer: Vec<u8>,
    config: Vec<u8>,
    leaf: Value,
    kind: &'static str,
}

impl Image {
    fn new(contents: &[u8], docker: bool) -> Self {
        Self::for_platform(contents, docker, Platform::native().unwrap())
    }

    fn for_platform(contents: &[u8], docker: bool, platform: Platform) -> Self {
        let mut archive = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_ustar();
        header.set_mode(0o644);
        header.set_size(contents.len() as u64);
        archive.append_data(&mut header, "hello", contents).unwrap();
        let plain = archive.into_inner().unwrap();
        let diff = digest(&plain);
        let (kind, layer_kind, config_kind, layer) = if docker {
            let mut codec = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            codec.write_all(&plain).unwrap();
            (
                DOCKER_MANIFEST,
                GZIP,
                DOCKER_CONFIG,
                codec.finish().unwrap(),
            )
        } else {
            (MANIFEST, LAYER, CONFIG, plain)
        };
        let config = serde_json::to_vec(&json!({
            "os":"linux","architecture":platform.arch(),"author":"fixture",
            "rootfs":{"type":"layers","diff_ids":[diff]},
        }))
        .unwrap();
        let leaf = json!({
            "schemaVersion":2,"mediaType":kind,"config":descriptor(config_kind,&config),
            "layers":[descriptor(layer_kind,&layer)],
        });
        Self {
            layer,
            config,
            leaf,
            kind,
        }
    }

    fn routes(&self) -> Routes {
        let bytes = serde_json::to_vec(&self.leaf).unwrap();
        Routes::from([
            (TAG.into(), (self.kind, bytes.clone())),
            (manifest_path(&digest(&bytes)), (self.kind, bytes)),
            (
                blob_path(&digest(&self.config)),
                (OCTETS, self.config.clone()),
            ),
            (
                blob_path(&digest(&self.layer)),
                (OCTETS, self.layer.clone()),
            ),
        ])
    }
}

fn manifest_path(id: &str) -> String {
    format!("/v2/acme/app/manifests/{id}")
}

fn blob_path(id: &str) -> String {
    format!("/v2/acme/app/blobs/{id}")
}

fn error<T>(result: Result<T, PullError>, expected: PullError) {
    assert_eq!(result.err(), Some(expected));
}

#[test]
fn explicit_reference_grammar_and_bounds() {
    let digest = "a".repeat(64);
    let host = format!("{}.example", "h".repeat(56));
    for value in [
        "reg.example/acme/app:Release_9.4-0".into(),
        "reg.example:8443/acme/team__a/app:v1".into(),
        format!("reg.example/acme/app@sha256:{digest}"),
        format!("reg.example/r:{}", "a".repeat(128)),
        format!("reg.example/{}:t", "a".repeat(MAX_REPOSITORY)),
        format!("{host}/{}:t", "a".repeat(MAX_NAME - host.len() - 1)),
    ] {
        RegistryReference::parse(&value).unwrap();
    }
    for value in [
        "app:latest".into(),
        "reg.example/app".into(),
        "https://reg.example/app:tag".into(),
        "user@reg.example/app:latest".into(),
        "reg.example/acme/../app:latest".into(),
        "reg.example:0/acme/app:latest".into(),
        "reg.example:00443/app:latest".into(),
        "reg.example/foo___bar:latest".into(),
        "reg.example/app:v1#next".into(),
        "reg.example/app@sha512:abcd".into(),
        "-reg.example/app:latest".into(),
        "127.1/acme/app:tag".into(),
        format!("reg.example/r:{}", "a".repeat(129)),
        format!("reg.example/{}:t", "a".repeat(MAX_REPOSITORY + 1)),
        format!("{host}/{}:t", "a".repeat(MAX_NAME - host.len())),
        format!("reg.example/acme/app:tag@sha256:{digest}"),
    ] {
        error(RegistryReference::parse(&value), PullError::Reference);
    }
}

#[test]
fn pull_exposes_process_defaults_from_pinned_config() {
    run(async {
        let mut image = Image::new(b"first", false);
        let mut config: Value = serde_json::from_slice(&image.config).unwrap();
        config["config"] = json!({
            "Entrypoint": ["/bin/app", "serve"],
            "Cmd": ["--port", "8080"],
            "Env": ["FLAG=", "LINE=a=b"],
            "WorkingDir": "/",
            "User": "0",
            "ExposedPorts": {"8081/tcp": {}},
            "ArgsEscaped": true,
        });
        image.config = serde_json::to_vec(&config).unwrap();
        image.leaf["config"] = descriptor(CONFIG, &image.config);
        let registry = serve(image.routes());
        let dir = stage();
        let client = client(1, &dir, PullLimits::default());
        let pin = client.resolve(&reference(&registry)).await.unwrap();
        let image = client.pull(&pin).await.unwrap();
        assert_eq!(image.image_digest(), &pin.image_digest().unwrap());
        let process = image.process().unwrap();
        assert_eq!(process.entrypoint, ["/bin/app", "serve"]);
        assert_eq!(process.cmd, ["--port", "8080"]);
        assert_eq!(
            process.command().unwrap(),
            ["/bin/app", "serve", "--port", "8080"]
        );
        assert_eq!(
            process.environment,
            BTreeMap::from([("FLAG".into(), "".into()), ("LINE".into(), "a=b".into())])
        );
    });
}

#[test]
fn process_projection_refuses_ambiguous_or_unsupported_defaults() {
    let cmd_only = br#"{"os":"linux","config":{"Entrypoint":null,"Cmd":["/bin/app",""]}}"#;
    assert_eq!(
        document::image_process(cmd_only)
            .unwrap()
            .command()
            .unwrap(),
        ["/bin/app", ""]
    );
    // These defaults project, but the image's own process is not launchable.
    // A declared command can still replace the entrypoint.
    for fields in [
        json!({}),
        json!({"Cmd":["app"]}),
        json!({"Cmd":["/foo/../app"]}),
        json!({"Entrypoint":["nginx"],"Cmd":["-g"]}),
        json!({"Cmd":vec!["x".repeat(4096); 4]}),
    ] {
        let bytes = serde_json::to_vec(&json!({"os":"linux","config":fields})).unwrap();
        let process = document::image_process(&bytes).unwrap();
        assert!(process.command().is_none(), "{fields}");
    }
    for fields in [
        json!({"Cmd":["/bin/app","nul\0arg"]}),
        json!({"Entrypoint":["/bin/app","nul\0arg"]}),
        json!({"Cmd":["/bin/app", "x".repeat(4097)]}),
        json!({"Entrypoint":vec!["/bin/app"; 65]}),
        json!({"Cmd":["/bin/app"],"WorkingDir":"/app"}),
        json!({"Cmd":["/bin/app"],"ArgsEscaped":"true"}),
        json!({"Cmd":["/bin/app"],"Env":["A=B","A=C"]}),
        json!({"Cmd":["/bin/app"],"Env":["A"]}),
        json!({"Cmd":["/bin/app"],"Env":["1KEY=bad"]}),
        json!({"Cmd":["/bin/app"],"Env":["A=nul\0value"]}),
        json!({"Cmd":["/bin/app"],"Env":[format!("A={}", "x".repeat(4097))]}),
        json!({"Cmd":vec!["/bin/app"; 65]}),
        json!({"Cmd":["/bin/app"],"cmd":["/bin/other"]}),
    ] {
        let bytes = serde_json::to_vec(&json!({"os":"linux","config":fields})).unwrap();
        assert!(document::image_process(&bytes).is_err());
    }
    for bytes in [
        br#"{"os":"linux","config":{"Cmd":["/bin/a"],"Cmd":["/bin/b"]}}"#.as_slice(),
        br#"{"os":"linux","config":null,"config":{"Cmd":["/bin/b"]}}"#,
        br#"{"os":"linux","Config":{"Cmd":["/bin/a"]}}"#,
    ] {
        assert!(document::image_process(bytes).is_err());
    }
}

#[test]
fn nginx_unprivileged_linux_config_preserves_the_exact_argument_vector() {
    // Process fields from Docker Hub config
    // sha256:cdccc05ccd31521e39450b201be8f452d5688a98cd5527c4a01d710052f11c69.
    let bytes = include_bytes!("../../tests/fixtures/nginx-unprivileged-arm64-config.json");
    let expected = document::image_process(bytes).unwrap();
    assert_eq!(expected.entrypoint, ["/docker-entrypoint.sh"]);
    assert_eq!(expected.cmd, ["nginx", "-g", "daemon off;"]);
    assert_eq!(
        expected.command().unwrap(),
        ["/docker-entrypoint.sh", "nginx", "-g", "daemon off;"]
    );
    // Under the Kubernetes override rule, declared args replace only Cmd
    // and keep the image entrypoint script, and a declared command replaces
    // the entrypoint and drops Cmd.
    let service = |command: Option<&[&str]>, args: Option<&[&str]>| {
        let owned = |items: &[&str]| items.iter().map(|item| (*item).to_owned()).collect();
        canaveral_domain::ServiceContainer {
            command: command.map(owned),
            args: args.map(owned),
            ..serde_json::from_value(json!({
                "name": "web", "image": {"id": "00000000-0000-0000-0000-000000000001"},
                "resources": {"cpuMillicores": 1, "memoryBytes": 1, "diskBytes": 0, "gpuMemoryBytes": 0},
                "ports": [], "healthCheck": null, "restartPolicy": "never",
                "volumes": [], "secrets": []
            }))
            .unwrap()
        }
        .launch_arguments(&expected.entrypoint, &expected.cmd)
    };
    assert_eq!(
        service(None, Some(&["nginx", "-T"])),
        ["/docker-entrypoint.sh", "nginx", "-T"]
    );
    assert_eq!(
        service(Some(&["/usr/sbin/nginx"]), None),
        ["/usr/sbin/nginx"]
    );
    assert!(canaveral_domain::process_arguments_valid(&service(
        None, None
    )));
    assert_eq!(
        expected.environment,
        BTreeMap::from([
            (
                "PATH".into(),
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into()
            ),
            ("NGINX_VERSION".into(), "1.30.6".into()),
            ("PKG_RELEASE".into(), "1".into()),
            ("DYNPKG_RELEASE".into(), "1".into()),
            ("NJS_VERSION".into(), "1.0.2".into()),
            ("NJS_RELEASE".into(), "1".into()),
        ])
    );
    let mut image: Value = serde_json::from_slice(bytes).unwrap();
    image["config"]["OnBuild"] = json!(["RUN false"]);
    image["config"]["Shell"] = json!(["/bin/false"]);
    image["config"]["Volumes"] = json!({});
    image["config"]["Healthcheck"] = json!({"Test":["NONE"]});
    let process = |image: &Value| document::image_process(&serde_json::to_vec(image).unwrap());
    assert_eq!(process(&image), Ok(expected));
    for (field, value, refusal) in [
        (
            "WorkingDir",
            json!("/var/lib/nginx"),
            ImageProcessRefusal::WorkingDirectory,
        ),
        ("Volumes", json!({"/data":{}}), ImageProcessRefusal::Volumes),
        (
            "Healthcheck",
            json!({"Test":["CMD","/check"]}),
            ImageProcessRefusal::Healthcheck,
        ),
        (
            "Healthcheck",
            json!({"test":["CMD","/check"]}),
            ImageProcessRefusal::Healthcheck,
        ),
    ] {
        let mut modified = image.clone();
        modified["config"][field] = value;
        assert_eq!(process(&modified), Err(refusal));
        assert_eq!(refusal.field(), field);
    }
    image["os"] = json!("windows");
    assert_eq!(process(&image), Err(ImageProcessRefusal::Platform));
}

#[test]
fn moved_tag_and_index_remain_pinned_to_native_linux_bytes() {
    run(async {
        for docker in [false, true] {
            let first = Image::new(b"first", docker);
            let second = Image::new(b"second", docker);
            let media = if docker {
                DOCKER_INDEX
            } else {
                document::OCI_INDEX
            };
            let leaf = serde_json::to_vec(&first.leaf).unwrap();
            let mut native = descriptor(first.kind, &leaf);
            native["platform"] =
                json!({"os":"linux","architecture":Platform::native().unwrap().arch()});
            let mut other = native.clone();
            other["platform"]["os"] = json!("windows");
            other["digest"] = json!(digest(b"foreign"));
            let root = serde_json::to_vec(&json!({
                "schemaVersion":2,"mediaType":media,"manifests":[other,native],
            }))
            .unwrap();
            let mut routes = first.routes();
            routes.insert(
                blob_path(&digest(&second.config)),
                (OCTETS, second.config.clone()),
            );
            routes.insert(manifest_path(&digest(&root)), (media, root.clone()));
            let calls = Arc::new(AtomicUsize::new(0));
            let reads = calls.clone();
            let registry = fixture::Registry::spawn(move |mut stream| {
                let Some(request) = fixture::request(&mut stream) else {
                    return;
                };
                if request.path == TAG {
                    let (kind, bytes) = if reads.fetch_add(1, Ordering::SeqCst) == 0 {
                        (media, root.clone())
                    } else {
                        (second.kind, serde_json::to_vec(&second.leaf).unwrap())
                    };
                    let _ = fixture::reply(&mut stream, 200, &[("Content-Type", kind)], &bytes);
                } else {
                    lookup(&routes, &request.path, &mut stream);
                }
            });
            let dir = stage();
            let client = client(1, &dir, PullLimits::default());
            let pin = client.resolve(&reference(&registry)).await.unwrap();
            let pin: ResolvedImage =
                serde_json::from_slice(&serde_json::to_vec(&pin).unwrap()).unwrap();
            let root = pin.root_digest().unwrap();
            assert_ne!(root, pin.image_digest().unwrap());
            let exact = RegistryReference::parse(root.as_str()).unwrap();
            assert_eq!(client.resolve(&exact).await.unwrap(), pin);
            let image = client.pull(&pin).await.unwrap();
            assert_eq!(image.image_digest(), &pin.image_digest().unwrap());
            assert!(image.image_digest().as_str().ends_with(&digest(&leaf)));
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            let mut archive = tar::Archive::new(image.archive.try_clone().unwrap());
            let mut staged = BTreeMap::new();
            for entry in archive.entries().unwrap() {
                let mut entry = entry.unwrap();
                let mut contents = Vec::new();
                entry.read_to_end(&mut contents).unwrap();
                assert!(staged
                    .insert(entry.path().unwrap().into_owned(), contents)
                    .is_none());
            }
            let layer = format!("blobs/sha256/{}", &digest(&first.layer)[7..]);
            assert_eq!(staged[std::path::Path::new(&layer)], first.layer);
            assert!(dir.path().read_dir().unwrap().next().is_none());
            assert_ne!(client.resolve(&reference(&registry)).await.unwrap(), pin);
            let mut substituted = pin.clone();
            substituted.manifest.size += 1;
            error(client.pull(&substituted).await, PullError::InvalidDocument);
        }
    });
}

#[test]
fn resolves_digest_for_requested_remote_linux_architecture() {
    run(async {
        let amd = Image::for_platform(b"amd", false, Platform::Amd64);
        let arm = Image::for_platform(b"arm", false, Platform::Arm64);
        let amd_manifest = serde_json::to_vec(&amd.leaf).unwrap();
        let arm_manifest = serde_json::to_vec(&arm.leaf).unwrap();
        let mut amd_descriptor = descriptor(MANIFEST, &amd_manifest);
        amd_descriptor["platform"] = json!({"os":"linux","architecture":"amd64"});
        let mut arm_descriptor = descriptor(MANIFEST, &arm_manifest);
        arm_descriptor["platform"] = json!({"os":"linux","architecture":"arm64"});
        let media = document::OCI_INDEX;
        let root = serde_json::to_vec(&json!({
            "schemaVersion":2,"mediaType":media,"manifests":[arm_descriptor,amd_descriptor],
        }))
        .unwrap();
        let root_digest = digest(&root);
        let mut routes = amd.routes();
        routes.extend(arm.routes());
        routes.insert(manifest_path(&root_digest), (media, root));
        let registry = serve(routes);
        let source =
            RegistryReference::parse(&format!("{}/acme/app@{root_digest}", registry.address))
                .unwrap();
        let dir = stage();
        let client = client(1, &dir, PullLimits::default());
        for (architecture, manifest) in [("aarch64", arm_manifest), ("x86_64", amd_manifest)] {
            let pin = client
                .resolve_for_architecture(&source, architecture)
                .await
                .unwrap();
            assert!(pin.root_digest().unwrap().as_str().ends_with(&root_digest));
            assert!(pin
                .image_digest()
                .unwrap()
                .as_str()
                .ends_with(&digest(&manifest)));
        }
        error(
            client.resolve_for_architecture(&source, "riscv64").await,
            PullError::Platform,
        );
    });
}

#[test]
fn exact_limits_and_oversized_manifest_config_layer_count_layer_and_total() {
    run(async {
        let image = Image::new(b"hello", false);
        let bytes = serde_json::to_vec(&image.leaf).unwrap().len() as u64;
        let registry = serve(image.routes());
        let dir = stage();
        let block = rustix::fs::statvfs(dir.path()).unwrap().f_frsize.max(4096);
        let exact = PullLimits {
            manifest_bytes: bytes,
            config_bytes: image.config.len() as u64,
            layer_bytes: image.layer.len() as u64,
            layer_count: 1,
            total_bytes: bytes + image.layer.len() as u64 + image.config.len() as u64,
            expanded_bytes: image.layer.len() as u64 + 2 * block,
            ..PullLimits::default()
        };
        let good = client(1, &dir, exact);
        let pin = good.resolve(&reference(&registry)).await.unwrap();
        good.pull(&pin).await.unwrap();
        for (limit, expected) in [
            (
                PullLimits {
                    manifest_bytes: exact.manifest_bytes - 1,
                    ..exact
                },
                PullError::ManifestSize,
            ),
            (
                PullLimits {
                    config_bytes: exact.config_bytes - 1,
                    ..exact
                },
                PullError::ConfigSize,
            ),
            (
                PullLimits {
                    layer_bytes: exact.layer_bytes - 1,
                    ..exact
                },
                PullError::LayerSize,
            ),
            (
                PullLimits {
                    total_bytes: exact.total_bytes - 1,
                    ..exact
                },
                PullError::TotalSize,
            ),
        ] {
            error(client(1, &dir, limit).pull(&pin).await, expected);
        }
        let small = client(
            1,
            &dir,
            PullLimits {
                expanded_bytes: exact.expanded_bytes - 1,
                ..exact
            },
        );
        assert!(matches!(
            small.pull(&pin).await,
            Err(PullError::UnpackBudget(_))
        ));
        let mut image = image;
        let extra = image.leaf["layers"][0].clone();
        image.leaf["layers"].as_array_mut().unwrap().push(extra);
        let registry = serve(image.routes());
        let one = client(
            1,
            &dir,
            PullLimits {
                layer_count: 1,
                ..PullLimits::default()
            },
        );
        error(
            one.resolve(&reference(&registry)).await,
            PullError::LayerCount,
        );
        for invalid in [
            PullLimits {
                layer_count: 65,
                ..exact
            },
            PullLimits {
                concurrent: 17,
                ..exact
            },
            PullLimits {
                timeout: Duration::ZERO,
                ..exact
            },
        ] {
            error(
                RegistryClient::new(
                    scope(1),
                    Arc::new(Login {
                        calls: Mutex::default(),
                    }),
                    dir.path().into(),
                    invalid,
                ),
                PullError::Limits,
            );
        }
    });
}

#[test]
fn rejects_bad_media_documents_platforms_external_data_and_digests() {
    run(async {
        let dir = stage();
        let client = client(1, &dir, PullLimits::default());
        let good = Image::new(b"hello", false);
        let bytes = serde_json::to_vec(&good.leaf).unwrap();
        let native = Platform::native().unwrap();
        let mut member = descriptor(MANIFEST, &bytes);
        member["platform"] = json!({"os":"linux","architecture":native.arch()});
        let mut registry = good.routes();
        registry.insert(
            TAG.into(),
            (
                document::OCI_INDEX,
                serde_json::to_vec(&json!({
                    "schemaVersion":2,"manifests":[member.clone(),member],
                }))
                .unwrap(),
            ),
        );
        error(
            client.resolve(&reference(&serve(registry))).await,
            PullError::Platform,
        );
        for (field, value, expected) in [
            ("mediaType", json!("text/plain"), PullError::MediaType),
            (
                "urls",
                json!(["https://other.invalid/layer"]),
                PullError::InvalidDocument,
            ),
            ("data", json!("YQ=="), PullError::InvalidDocument),
            ("digest", json!("sha512:wrong"), PullError::DigestMismatch),
        ] {
            let mut bad = Image::new(b"hello", false);
            bad.leaf["layers"][0][field] = value;
            let registry = serve(bad.routes());
            error(client.resolve(&reference(&registry)).await, expected);
        }
        for (kind, bytes, expected) in [
            (OCTETS, bytes.clone(), PullError::MediaType),
            (MANIFEST, b"{".to_vec(), PullError::InvalidDocument),
        ] {
            let registry = serve(Routes::from([(TAG.into(), (kind, bytes))]));
            error(client.resolve(&reference(&registry)).await, expected);
        }
        for field in ["architecture", "diff_ids"] {
            let mut image = Image::new(b"hello", false);
            let mut config: Value = serde_json::from_slice(&image.config).unwrap();
            let expected = if field == "architecture" {
                config[field] = json!("unsupported");
                PullError::Platform
            } else {
                config["rootfs"][field] = json!([digest(b"other filesystem")]);
                PullError::DigestMismatch
            };
            image.config = serde_json::to_vec(&config).unwrap();
            image.leaf["config"] = descriptor(CONFIG, &image.config);
            let registry = serve(image.routes());
            let resolved = client.resolve(&reference(&registry)).await;
            if field == "architecture" {
                error(resolved, expected);
            } else {
                error(client.pull(&resolved.unwrap()).await, expected);
            }
        }
        let registry = serve(good.routes());
        let mut reference = reference(&registry);
        reference.selector = digest(b"does not exist");
        error(client.resolve(&reference).await, PullError::Status);
        let mut digest_alias = good.routes();
        digest_alias.insert(manifest_path(&reference.selector), (MANIFEST, bytes));
        let fake = serve(digest_alias);
        reference.name.registry = fake.address.to_string();
        error(client.resolve(&reference).await, PullError::DigestMismatch);
    });
}

#[test]
fn interrupted_and_hostile_transfers_leave_no_stage_and_can_restart() {
    run(async {
        let dir = stage();
        for cut in [
            "manifest",
            "config",
            "layer",
            "wrong_hash",
            "wrong_config",
            "oversize",
            "over-declared",
            "media",
        ] {
            let image = Image::new(b"hello", cut == "wrong_hash");
            let mut routes = image.routes();
            let path = match cut {
                "manifest" => manifest_path(&digest(&serde_json::to_vec(&image.leaf).unwrap())),
                "config" | "wrong_config" => blob_path(&digest(&image.config)),
                _ => blob_path(&digest(&image.layer)),
            };
            let (kind, body) = routes.remove(&path).unwrap();
            let calls = Arc::new(AtomicUsize::new(0));
            let cuts = calls.clone();
            let registry = fixture::Registry::spawn(move |mut stream| {
                let Some(request) = fixture::request(&mut stream) else {
                    return;
                };
                if request.path != path {
                    lookup(&routes, &request.path, &mut stream);
                    return;
                }
                if cuts.fetch_add(1, Ordering::SeqCst)
                    != usize::from(matches!(cut, "config" | "wrong_config"))
                {
                    let _ = fixture::reply(&mut stream, 200, &[("Content-Type", kind)], &body);
                    return;
                }
                match cut {
                    "wrong_hash" | "wrong_config" => {
                        let mut wrong = body.clone();
                        // Changing the gzip mtime preserves the uncompressed digest.
                        let byte = if cut == "wrong_hash" {
                            4
                        } else {
                            wrong
                                .windows(7)
                                .position(|word| word == b"fixture")
                                .unwrap()
                        };
                        wrong[byte] ^= 1;
                        let _ = fixture::reply(&mut stream, 200, &[("Content-Type", kind)], &wrong);
                    }
                    "oversize" | "over-declared" => {
                        let _ = write!(stream, "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: {kind}\r\n\r\n{:x}\r\n", body.len() + 1);
                        let _ = stream.write_all(&body);
                        let _ = stream.write_all(b"x\r\n0\r\n\r\n");
                    }
                    "media" => {
                        let _ = fixture::reply(
                            &mut stream,
                            200,
                            &[("Content-Type", "text/plain")],
                            &body,
                        );
                    }
                    _ => {
                        let _ = write!(
                            stream,
                            "HTTP/1.1 200 OK\r\nContent-Type: {kind}\r\nContent-Length: {}\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(&body[..body.len() / 2]);
                    }
                }
            });
            let limits = PullLimits {
                layer_bytes: image.layer.len() as u64 + u64::from(cut == "over-declared"),
                ..PullLimits::default()
            };
            let first = client(1, &dir, limits);
            let pin = first.resolve(&reference(&registry)).await.unwrap();
            error(
                first.pull(&pin).await,
                match cut {
                    "wrong_hash" | "wrong_config" => PullError::DigestMismatch,
                    "oversize" => PullError::LayerSize,
                    "media" => PullError::MediaType,
                    _ => PullError::SizeMismatch,
                },
            );
            assert_eq!(first.staged.load(Ordering::Acquire), 0);
            drop(first);
            assert!(dir.path().read_dir().unwrap().next().is_none());
            client(1, &dir, limits).pull(&pin).await.unwrap();
        }
    });
}

#[test]
fn project_credentials_are_scoped_and_never_follow_a_cross_origin_redirect() {
    run(async {
        let image = Image::new(b"hello", false);
        let redirect_blob = blob_path(&digest(&image.layer));
        let mut routes = image.routes();
        let (_, layer) = routes.remove(&redirect_blob).unwrap();
        let other = fixture::Registry::spawn(move |mut stream| {
            let Some(request) = fixture::request(&mut stream) else {
                return;
            };
            assert!(
                request.authorization.is_none(),
                "forwarded registry credentials"
            );
            assert_eq!(request.path, "/content");
            let _ = fixture::reply(&mut stream, 200, &[("Content-Type", OCTETS)], &layer);
        });
        let destination = format!("http://{}/content", other.address);
        let registry = fixture::Registry::spawn(move |mut stream| {
            let Some(request) = fixture::request(&mut stream) else {
                return;
            };
            if request.path.starts_with("/token?") {
                assert!(request
                    .path
                    .contains("scope=repository%3Aacme%2Fapp%3Apull"));
                let response =
                    if request.authorization.as_deref() == Some("Basic Zml4dHVyZTpleGFtcGxl") {
                        br#"{"token":"fixture-token"}"#.as_slice()
                    } else {
                        br#"{"token":"denied"}"#.as_slice()
                    };
                let _ = fixture::reply(&mut stream, 200, &[], response);
            } else if request.authorization.as_deref() != Some("Bearer fixture-token") {
                let authority = stream.local_addr().unwrap();
                let challenge = format!("Bearer realm=\"http://{authority}/token\",service=\"fixture\",scope=\"repository:acme/app:pull\"");
                let _ = fixture::reply(&mut stream, 401, &[("WWW-Authenticate", &challenge)], &[]);
            } else if request.path == redirect_blob {
                let _ = fixture::reply(&mut stream, 307, &[("Location", &destination)], &[]);
            } else {
                lookup(&routes, &request.path, &mut stream);
            }
        });
        let dir = stage();
        let one = client(
            1,
            &dir,
            PullLimits {
                concurrent: 1,
                ..PullLimits::default()
            },
        );
        let two = client(2, &dir, PullLimits::default());
        let pin = one.resolve(&reference(&registry)).await.unwrap();
        let ready = one.pull(&pin).await.unwrap();
        assert_eq!(ready.project(), scope(1));
        error(one.resolve(&reference(&registry)).await, PullError::Busy);
        error(two.pull(&pin).await, PullError::Authentication);
        let public = serve(Image::new(b"hello", false).routes());
        let public_pin = two.resolve(&reference(&public)).await.unwrap();
        two.pull(&public_pin).await.unwrap();
        drop(ready);
        one.pull(&pin).await.unwrap();

        let token_calls = Arc::new(AtomicUsize::new(0));
        let calls = token_calls.clone();
        let other_scope = fixture::Registry::spawn(move |mut stream| {
            let Some(request) = fixture::request(&mut stream) else {
                return;
            };
            if request.path.starts_with("/token") {
                calls.fetch_add(1, Ordering::SeqCst);
                let _ = fixture::reply(&mut stream, 401, &[], &[]);
            } else {
                let authority = stream.local_addr().unwrap();
                let challenge = format!(
                    "Bearer realm=\"http://{authority}/token\",scope=\"repository:other/app:pull\""
                );
                let _ = fixture::reply(&mut stream, 401, &[("WWW-Authenticate", &challenge)], &[]);
            }
        });
        error(
            one.resolve(&reference(&other_scope)).await,
            PullError::Authentication,
        );
        assert_eq!(token_calls.load(Ordering::SeqCst), 0);
    });
}

#[test]
fn production_transport_refuses_http_and_redirect_bounds_apply() {
    run(async {
        let dir = stage();
        let client = client(1, &dir, PullLimits::default());
        let secure = RegistryClient::new(
            scope(1),
            Arc::new(Login {
                calls: Mutex::default(),
            }),
            dir.path().into(),
            PullLimits::default(),
        )
        .unwrap();
        let plain = fixture::Registry::spawn(|mut stream| {
            let _ = fixture::reply(&mut stream, 200, &[], &[]);
        });
        error(
            secure
                .get(
                    Url::parse(&format!("http://{}/", plain.address)).unwrap(),
                    None,
                    None,
                )
                .await,
            PullError::Redirect,
        );
        // HTTPS verification must also reject the listener's HTTP response.
        error(
            RegistryClient::build(
                scope(1),
                Arc::new(Login {
                    calls: Mutex::default(),
                }),
                dir.path().into(),
                PullLimits::default(),
                false,
            )
            .unwrap()
            .resolve(&reference(&plain))
            .await,
            PullError::Transport,
        );
        for hops in [5, 6] {
            let routes = Image::new(b"hello", false).routes();
            let registry = fixture::Registry::spawn(move |mut stream| {
                let Some(request) = fixture::request(&mut stream) else {
                    return;
                };
                let hop = if request.path == TAG {
                    Some(0)
                } else {
                    request
                        .path
                        .strip_prefix("/redirect/")
                        .and_then(|n| n.parse::<u8>().ok())
                };
                match hop {
                    Some(hop) if hop < hops => {
                        let next = format!("/redirect/{}", hop + 1);
                        let _ = fixture::reply(&mut stream, 302, &[("Location", &next)], &[]);
                    }
                    Some(_) => lookup(&routes, TAG, &mut stream),
                    None => lookup(&routes, &request.path, &mut stream),
                }
            });
            let result = client.resolve(&reference(&registry)).await;
            if hops == 5 {
                result.unwrap();
            } else {
                error(result, PullError::Redirect);
            }
        }
        for target in [
            "/same",
            "http://localhost:80/remote",
            "https://user:pass@example.invalid/",
        ] {
            let registry = fixture::Registry::spawn(move |mut stream| {
                if fixture::request(&mut stream).is_some() {
                    let _ = fixture::reply(&mut stream, 302, &[("Location", target)], &[]);
                }
            });
            error(
                client.resolve(&reference(&registry)).await,
                PullError::Redirect,
            );
        }
    });
}

#[test]
fn waits_for_complete_body_and_times_out_a_slow_or_endless_registry() {
    run(async {
        for partial in [false, true] {
            let (arrived, reader) = tokio::sync::oneshot::channel();
            let arrived = Mutex::new(Some(arrived));
            let registry = fixture::Registry::spawn(move |mut stream| {
                let Some(_) = fixture::request(&mut stream) else {
                    return;
                };
                if partial {
                    let _ = write!(stream, "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nContent-Type: {MANIFEST}\r\n\r\n1\r\n{{\r\n");
                }
                if let Some(arrived) = arrived.lock().unwrap().take() {
                    let _ = arrived.send(());
                }
                let mut byte = [0];
                // Keep the connection open until the bounded client cancels.
                let _ = stream.read(&mut byte);
            });
            let dir = stage();
            let client = client(
                1,
                &dir,
                PullLimits {
                    timeout: Duration::from_secs(60),
                    ..PullLimits::default()
                },
            );
            let reference = reference(&registry);
            let request = tokio::spawn(async move { client.resolve(&reference).await });
            tokio::time::timeout(Duration::from_secs(10), reader)
                .await
                .unwrap()
                .unwrap();
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(45)).await;
            assert!(!request.is_finished());
            tokio::time::advance(Duration::from_secs(16)).await;
            error(
                tokio::time::timeout(Duration::from_secs(5), request)
                    .await
                    .unwrap()
                    .unwrap(),
                PullError::Timeout,
            );
            tokio::time::resume();
            assert!(dir.path().read_dir().unwrap().next().is_none());
        }
    });
}

#[test]
fn rejects_containerd_json_aliases_before_staging() {
    run(async {
        let dir = stage();
        let client = client(1, &dir, PullLimits::default());
        let mut image = Image::new(b"hello", false);
        image.leaf["Layers"] = json!([]);
        error(
            client.resolve(&reference(&serve(image.routes()))).await,
            PullError::InvalidDocument,
        );

        let mut image = Image::new(b"hello", false);
        image.leaf["layers"][0]["URLs"] = json!(["https://other.invalid/blob"]);
        error(
            client.resolve(&reference(&serve(image.routes()))).await,
            PullError::InvalidDocument,
        );

        let mut image = Image::new(b"hello", false);
        let mut contents: Value = serde_json::from_slice(&image.config).unwrap();
        contents["RootFS"] = json!({"type":"layers","diff_ids":[digest(b"unverified layer")]});
        image.config = serde_json::to_vec(&contents).unwrap();
        image.leaf["config"] = descriptor(CONFIG, &image.config);
        error(
            client.resolve(&reference(&serve(image.routes()))).await,
            PullError::InvalidDocument,
        );
    });
}

#[test]
fn failed_durability_barrier_cannot_publish_an_archive() {
    run(async {
        let dir = stage();
        let client = client(1, &dir, PullLimits::default());
        let archive = client.temp().unwrap();
        error(
            seal(archive, |file| {
                assert_eq!(file.metadata().unwrap().len(), 1024);
                Err(std::io::Error::other("injected sync failure"))
            }),
            PullError::Staging,
        );
        assert!(dir.path().read_dir().unwrap().next().is_none());

        let result = seal(client.temp().unwrap(), File::sync_all).unwrap();
        assert_eq!(result.1, 1024);
        let mut readback = Vec::new();
        (&result.0).read_to_end(&mut readback).unwrap();
        assert_eq!(readback, [0; 1024]);
    });
}

#[test]
fn rejects_empty_layer_list_at_config_boundary() {
    let config = serde_json::to_vec(&json!({
        "os":"linux","architecture":Platform::native().unwrap().arch(),
        "rootfs":{"type":"layers","diff_ids":[]}
    }))
    .unwrap();
    error(
        ImageConfiguration::parse(&config, Platform::native().unwrap(), 0),
        PullError::InvalidDocument,
    );
}

#[test]
fn rejects_staging_directory_accessible_to_other_users() {
    let dir = stage();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    error(
        RegistryClient::new(
            scope(1),
            Arc::new(Login {
                calls: Mutex::default(),
            }),
            dir.path().into(),
            PullLimits::default(),
        ),
        PullError::Staging,
    );
}

#[test]
fn rejects_internal_literal_before_connecting() {
    run(async {
        let dir = stage();
        let login = Arc::new(Login {
            calls: Mutex::default(),
        });
        let default = RegistryClient::new(
            scope(1),
            login.clone(),
            dir.path().into(),
            PullLimits::default(),
        )
        .unwrap();
        let operator = RegistryClient::with_private_addresses(
            scope(1),
            login.clone(),
            dir.path().into(),
            PullLimits::default(),
            &["10.1.2.3".parse().unwrap()],
        )
        .unwrap();
        for address in ["127.0.0.1", "10.1.2.3", "[::ffff:127.0.0.1]", "[fe80::1]"] {
            let url = Url::parse(&format!("https://{address}/")).unwrap();
            error(
                default.check_url(&url, PullError::Redirect),
                PullError::Redirect,
            );
            assert_eq!(
                operator.check_url(&url, PullError::Redirect).is_ok(),
                address == "10.1.2.3"
            );
        }

        let direct = RegistryReference::parse("10.1.2.3/acme/app:Latest").unwrap();
        error(default.resolve(&direct).await, PullError::Reference);

        let fixture = RegistryClient::build(
            scope(1),
            login.clone(),
            dir.path().into(),
            PullLimits::default(),
            true,
        )
        .unwrap();
        let redirect = fixture::Registry::spawn(|mut stream| {
            if fixture::request(&mut stream).is_some() {
                let _ = fixture::reply(
                    &mut stream,
                    307,
                    &[("Location", "https://169.254.169.254/")],
                    &[],
                );
            }
        });
        error(
            fixture.resolve(&reference(&redirect)).await,
            PullError::Redirect,
        );
        let realm = fixture::Registry::spawn(|mut stream| {
            if fixture::request(&mut stream).is_some() {
                let _ = fixture::reply(
                    &mut stream,
                    401,
                    &[(
                        "WWW-Authenticate",
                        "Bearer realm=\"https://169.254.169.254/token\"",
                    )],
                    &[],
                );
            }
        });
        error(
            fixture.resolve(&reference(&realm)).await,
            PullError::Authentication,
        );
        assert!(login.calls.lock().unwrap().is_empty());
    });
}

#[test]
fn rejects_empty_manifest_and_mismatched_digest_header() {
    run(async {
        let dir = stage();
        let client = client(1, &dir, PullLimits::default());
        let mut image = Image::new(b"hello", false);
        image.leaf["layers"] = json!([]);
        error(
            client.resolve(&reference(&serve(image.routes()))).await,
            PullError::LayerCount,
        );
        let image = Image::new(b"hello", false);
        let leaf = serde_json::to_vec(&image.leaf).unwrap();
        let wrong = digest(b"other document");
        let registry = fixture::Registry::spawn(move |mut stream| {
            if fixture::request(&mut stream).is_some() {
                let _ = fixture::reply(
                    &mut stream,
                    200,
                    &[
                        ("Content-Type", MANIFEST),
                        ("Docker-Content-Digest", &wrong),
                    ],
                    &leaf,
                );
            }
        });
        error(
            client.resolve(&reference(&registry)).await,
            PullError::DigestMismatch,
        );
    });
}

#[test]
fn foreign_challenge_is_ignored_and_login_stays_at_exact_token_url() {
    run(async {
        let dir = stage();
        let client = client(1, &dir, PullLimits::default());
        let foreign_contacts = Arc::new(AtomicUsize::new(0));
        let contacts = foreign_contacts.clone();
        let foreign = fixture::Registry::spawn(move |mut stream| {
            let Some(request) = fixture::request(&mut stream) else {
                return;
            };
            if request.path.starts_with("/token") {
                contacts.fetch_add(1, Ordering::SeqCst);
                let _ = fixture::reply(&mut stream, 403, &[], &[]);
            } else {
                let authority = stream.local_addr().unwrap();
                let challenge = format!("Bearer realm=\"http://{authority}/token\"");
                let _ = fixture::reply(&mut stream, 401, &[("WWW-Authenticate", &challenge)], &[]);
            }
        });
        let destination = format!("http://{}/challenge", foreign.address);
        let registry = fixture::Registry::spawn(move |mut stream| {
            if fixture::request(&mut stream).is_some() {
                let _ = fixture::reply(&mut stream, 307, &[("Location", &destination)], &[]);
            }
        });
        error(
            client.resolve(&reference(&registry)).await,
            PullError::Authentication,
        );
        assert_eq!(foreign_contacts.load(Ordering::SeqCst), 0);

        let routes = Image::new(b"hello", false).routes();
        let registry = fixture::Registry::spawn(move |mut stream| {
            let Some(request) = fixture::request(&mut stream) else {
                return;
            };
            if request.path.starts_with("/token?") {
                assert!(request
                    .authorization
                    .as_deref()
                    .is_some_and(|x| x.starts_with("Basic ")));
                let _ = fixture::reply(&mut stream, 302, &[("Location", "/after-token")], &[]);
            } else if request.path == "/after-token" {
                assert!(request.authorization.is_none(), "forwarded a Basic login");
                let _ = fixture::reply(&mut stream, 200, &[], br#"{"token":"fixture-token"}"#);
            } else if request.authorization.as_deref() == Some("Bearer fixture-token") {
                lookup(&routes, &request.path, &mut stream);
            } else {
                let authority = stream.local_addr().unwrap();
                let challenge = format!("Bearer realm=\"http://{authority}/token\"");
                let _ = fixture::reply(&mut stream, 401, &[("WWW-Authenticate", &challenge)], &[]);
            }
        });
        client.resolve(&reference(&registry)).await.unwrap();
    });
}

#[test]
fn project_staging_quota_covers_held_archives_and_releases_on_drop() {
    run(async {
        let dir = stage();
        let image = Image::new(b"hello", false);
        let registry = serve(image.routes());
        let base = client(1, &dir, PullLimits::default());
        let pin = base.resolve(&reference(&registry)).await.unwrap();
        let exact = base.pull(&pin).await.unwrap().archive_bytes;
        for (limit, expected) in [(exact - 1, false), (exact, true)] {
            let quota = client(
                1,
                &dir,
                PullLimits {
                    staging_bytes: limit,
                    ..PullLimits::default()
                },
            );
            let first = quota.pull(&pin).await;
            if expected {
                let held = first.unwrap();
                assert_eq!(quota.staged.load(Ordering::Acquire), exact);
                error(quota.pull(&pin).await, PullError::Staging);
                drop(held);
                quota.pull(&pin).await.unwrap();
            } else {
                error(first, PullError::Staging);
            }
            assert_eq!(quota.staged.load(Ordering::Acquire), 0);
        }
    });
}

#[test]
fn system_trust_ignores_certificate_environment_overrides() {
    const CHILD: &str = "CNV_TEST_SYSTEM_TRUST_CHILD";
    let dir = stage();
    if std::env::var_os(CHILD).is_some() {
        RegistryClient::new(
            scope(1),
            Arc::new(Login {
                calls: Mutex::default(),
            }),
            dir.path().into(),
            PullLimits::default(),
        )
        .unwrap();
        return;
    }
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "registry::tests::system_trust_ignores_certificate_environment_overrides",
        ])
        .env(CHILD, "1")
        .env("SSL_CERT_FILE", dir.path().join("missing.pem"))
        .env("SSL_CERT_DIR", dir.path().join("missing"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
}
