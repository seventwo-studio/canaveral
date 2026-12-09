use super::{resources::Page, Api, Failure};
use canaveral_domain::{ErrorCode, PermanentManager, PermanentSpec};
use clap::{Subcommand, ValueEnum};
use futures_util::StreamExt;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use tokio_tungstenite::{
    tungstenite::{
        handshake::{client::generate_key, derive_accept_key},
        protocol::{Message, Role, WebSocketConfig},
    },
    WebSocketStream,
};
use uuid::Uuid;

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum Kind {
    Vm,
    Service,
    Route,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Vm => "vm",
            Self::Service => "service",
            Self::Route => "route",
        }
    }
}

#[derive(Subcommand)]
pub(super) enum Command {
    Create {
        id: Uuid,
        #[arg(long)]
        spec: PathBuf,
    },
    List(Page),
    Show {
        id: Uuid,
    },
    /// Read the current container tails for a service.
    Logs {
        id: Uuid,
    },
    Edit {
        id: Uuid,
        #[arg(long)]
        version: u64,
        #[arg(long)]
        spec: PathBuf,
    },
    Delete {
        id: Uuid,
        #[arg(long)]
        version: u64,
    },
    Adopt {
        id: Uuid,
        #[arg(long)]
        version: u64,
        #[arg(long)]
        stack: Uuid,
    },
    Release {
        id: Uuid,
        #[arg(long)]
        version: u64,
    },
    /// Read the next matching watch event or checkpoint.
    Watch {
        #[arg(long, allow_hyphen_values = true)]
        cursor: Option<String>,
    },
}

pub(super) fn read_spec(path: &Path) -> Result<Value, Failure> {
    use std::io::Read;
    let file =
        std::fs::File::open(path).map_err(|_| crate::local("could not read resource spec"))?;
    let mut buffer = Vec::new();
    file.take(16 * 1024 + 1)
        .read_to_end(&mut buffer)
        .map_err(|_| crate::local("could not read resource spec"))?;
    if buffer.len() > 16 * 1024 {
        return Err(crate::local("resource spec exceeds 16 KiB"));
    }
    serde_json::from_slice(&buffer).map_err(|_| crate::local("invalid resource spec"))
}

impl Command {
    pub(super) async fn run(
        self,
        api: &Api,
        org: Uuid,
        project: Uuid,
        kind: Kind,
    ) -> Result<Value, Failure> {
        let base = format!("/organisations/{org}/projects/{project}/{}s", kind.name());
        let list = matches!(&self, Self::List(_));
        let response = match self {
            Self::Create { id, spec } => {
                let value = read_spec(&spec)?;
                PermanentSpec::decode_write(value.clone()).map_err(Failure::Api)?;
                api.put(&format!("{base}/{id}"), json!({"spec": value}))
                    .await
            }
            Self::List(page) => page.get(api, &base).await,
            Self::Show { id } if matches!(kind, Kind::Service) => {
                api.get(&format!("{base}/{id}?output=last_exit")).await
            }
            Self::Show { id } => api.get(&format!("{base}/{id}")).await,
            Self::Logs { id } => {
                if !matches!(kind, Kind::Service) {
                    return Err(crate::local("logs are available for services"));
                }
                let response = api.get(&format!("{base}/{id}?output=running")).await?;
                validate_output(&response)?;
                validate_resource(&response, "service")?;
                let logs = response
                    .get("replicaOutput")
                    .filter(|output| output.is_array())
                    .ok_or(Failure::Network)?;
                return Ok(logs.clone());
            }

            Self::Edit { id, version, spec } => {
                api.patch(
                    &format!("{base}/{id}"),
                    version,
                    json!({"spec": read_spec(&spec)?}),
                )
                .await
            }
            Self::Delete { id, version } => api.delete(&format!("{base}/{id}"), version).await,
            Self::Adopt { id, version, stack } => {
                manage(
                    api,
                    &base,
                    id,
                    version,
                    PermanentManager::Stack { id: stack },
                )
                .await
            }
            Self::Release { id, version } => {
                manage(api, &base, id, version, PermanentManager::Direct).await
            }
            Self::Watch { cursor } => {
                return watch(api, kind.name(), org, project, cursor.as_deref()).await
            }
        }?;
        validate_response(&response, kind, list)?;
        if matches!(kind, Kind::Service) {
            validate_output(&response)?;
        }
        Ok(response)
    }
}

async fn manage(
    api: &Api,
    base: &str,
    id: Uuid,
    version: u64,
    manager: PermanentManager,
) -> Result<Value, Failure> {
    api.call(
        reqwest::Method::PUT,
        &format!("{base}/{id}/management"),
        Some(json!({"manager": manager})),
        Some(version),
        true,
    )
    .await
}

pub(super) async fn watch(
    api: &Api,
    kind: &str,
    org: Uuid,
    project: Uuid,
    cursor: Option<&str>,
) -> Result<Value, Failure> {
    const PROTOCOL: &str = "canaveral.watch.v1";
    let key = generate_key();
    let mut request = api
        .http
        .get(format!("{}/api/v1/watch", api.base))
        .version(reqwest::Version::HTTP_11)
        .query(&[
            ("scope", "project"),
            ("organisationId", &org.to_string()),
            ("projectId", &project.to_string()),
        ])
        .bearer_auth(api.session()?.token)
        .header("Connection", "upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", &key)
        .header("Sec-WebSocket-Protocol", PROTOCOL);
    if let Some(cursor) = cursor {
        request = request.query(&[("cursor", cursor)]);
    }
    let response = request.send().await.map_err(|_| Failure::Network)?;
    if response.status() != reqwest::StatusCode::SWITCHING_PROTOCOLS {
        #[derive(serde::Deserialize)]
        struct Refusal {
            code: ErrorCode,
        }
        let problem = response
            .json::<Refusal>()
            .await
            .map_err(|_| Failure::Network)?;
        return Err(Failure::Api(problem.code));
    }
    let header = |name| {
        response
            .headers()
            .get(name)
            .and_then(|value| value.to_str().ok())
    };
    if header("sec-websocket-accept") != Some(derive_accept_key(key.as_bytes()).as_str())
        || header("sec-websocket-protocol") != Some(PROTOCOL)
        || !header("upgrade").is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
        || !header("connection").is_some_and(|value| {
            value
                .split(',')
                .any(|part| part.trim().eq_ignore_ascii_case("upgrade"))
        })
    {
        return Err(Failure::Network);
    }
    let transport = response.upgrade().await.map_err(|_| Failure::Network)?;
    let config = WebSocketConfig::default()
        .max_message_size(Some(128 * 1024))
        .max_frame_size(Some(128 * 1024));
    let mut stream = WebSocketStream::from_raw_socket(transport, Role::Client, Some(config)).await;
    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        while let Some(message) = stream.next().await {
            if let Message::Text(text) = message.map_err(|_| Failure::Network)? {
                let value: Value = serde_json::from_str(&text).map_err(|_| Failure::Network)?;
                if value["type"] == "checkpoint" || value["subject"]["kind"] == kind {
                    if value["type"] == "upsert" {
                        validate_resource(&value["resource"], kind)?;
                    }
                    if !value["cursor"].is_string() {
                        return Err(Failure::Network);
                    }
                    let _ = stream.close(None).await;
                    return Ok(value);
                }
            }
        }
        Err(Failure::Network)
    })
    .await
    .map_err(|_| Failure::Network)?
}

fn validate_resource(value: &Value, kind: &str) -> Result<(), Failure> {
    if kind == "volume" {
        serde_json::from_value::<canaveral_domain::Volume>(value.clone())
            .map_err(|_| crate::local("invalid volume response"))?;
        return Ok(());
    }
    let resource: canaveral_domain::PermanentResource =
        serde_json::from_value(value.clone()).map_err(|_| Failure::Network)?;
    if resource.spec.kind().path().trim_end_matches('s') != kind {
        return Err(Failure::Network);
    }
    Ok(())
}

fn validate_output(value: &Value) -> Result<(), Failure> {
    if let Some(output) = value.get("replicaOutput") {
        let entries: Vec<canaverald::container_output::ReplicaOutput> =
            serde_json::from_value(output.clone()).map_err(|_| Failure::Network)?;
        for entry in entries {
            if let canaverald::container_output::Tail::Running { members }
            | canaverald::container_output::Tail::Exited { members } = entry.tail
            {
                if members.iter().any(|member| {
                    !member.within_limit()
                        || !member.stdout.is_escaped()
                        || !member.stderr.is_escaped()
                }) {
                    return Err(Failure::Network);
                }
            }
        }
    }
    Ok(())
}

fn validate_response(value: &Value, kind: Kind, list: bool) -> Result<(), Failure> {
    if list {
        let items = value.get("items").ok_or(Failure::Network)?;
        for resource in items.as_array().ok_or(Failure::Network)? {
            validate_resource(resource, kind.name())?;
        }
        for field in ["nextCursor", "watchCursor"] {
            if !value
                .get(field)
                .is_some_and(|cursor| cursor.is_null() || cursor.is_string())
            {
                return Err(Failure::Network);
            }
        }
        Ok(())
    } else {
        validate_resource(value, kind.name())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn logs_command_escapes_untrusted_service_output() {
        let parsed = crate::cli::Args::try_parse_from([
            "canaverald",
            "permanent",
            "--organisation",
            "00000000-0000-0000-0000-000000000001",
            "--project",
            "00000000-0000-0000-0000-000000000002",
            "service",
            "logs",
            "00000000-0000-0000-0000-000000000003",
        ]);
        assert!(parsed.is_ok());
        let mut response = json!({"replicaOutput":[{"replica":0, "state":"exited", "members":[
            {"member":"web", "stdout":{"text":"", "truncated":false},
                "stderr":{"text":"\x1b[2J\u{009b}0merror", "truncated":true}}
        ]}, {"replica":1, "state":"output_busy"}]});
        assert!(validate_output(&response).is_err());
        response["replicaOutput"][0]["members"][0]["stderr"]["text"] =
            json!("\\u{1b}[2J\\u{9b}0merror");
        validate_output(&response).unwrap();
        assert_eq!(
            response["replicaOutput"][0]["members"][0]["stderr"]["text"],
            "\\u{1b}[2J\\u{9b}0merror"
        );
        assert_eq!(
            response["replicaOutput"][0]["members"][0]["stderr"]["truncated"],
            true
        );
        assert_eq!(response["replicaOutput"][1]["state"], "output_busy");
    }

    #[test]
    fn cli_requires_resource_id_and_validates_known_response_types() {
        let mut args = vec![
            "canaverald",
            "permanent",
            "--organisation",
            "00000000-0000-0000-0000-000000000001",
            "--project",
            "00000000-0000-0000-0000-000000000002",
            "route",
            "create",
            "--spec",
            "fixture.json",
        ];
        assert!(super::super::Args::try_parse_from(&args).is_err());
        args.push("00000000-0000-0000-0000-000000000003");
        assert!(super::super::Args::try_parse_from(args).is_ok());
        // URL-safe base64 cursors may begin with '-'.
        assert!(super::super::Args::try_parse_from([
            "canaverald",
            "permanent",
            "--organisation",
            "00000000-0000-0000-0000-000000000001",
            "--project",
            "00000000-0000-0000-0000-000000000002",
            "vm",
            "watch",
            "--cursor",
            "-fixture",
        ])
        .is_ok());
        let id = Uuid::from_u128(1);
        let mut body = json!({
            "id": id, "project":{"organisationId":id,"projectId":id}, "version":1,"generation":1,
            "state":"desired","managedBy":{"kind":"direct","future":1},"drift":null,"observed":[],"conditions":[],
            "spec":{"schemaVersion":1,"name":"fixture","workload":{"kind":"route","config":{
                "listener":{"kind":"tcp","port":8080,"future":1},
                "backend":{"kind":"service","serviceId":id,"port":"web"},"audience":"mesh_only"}}},
            "items":true
        });
        assert!(validate_response(&body, Kind::Route, false).is_ok());
        body["spec"]["workload"]["config"]["listener"]["port"] = json!("8080");
        assert!(matches!(
            validate_response(&body, Kind::Route, false),
            Err(Failure::Network)
        ));
    }

    fn response_fixture(workload: Value) -> Value {
        let id = Uuid::from_u128(1);
        json!({
            "id": id, "project":{"organisationId":id,"projectId":id},
            "version":1,"generation":1,"state":"desired",
            "managedBy":{"kind":"stack","id":id},"drift":{"kind":"direct"},
            "observed":[{"permitId":1,"replica":0,"generation":1,"sequence":1,
                "state":"ready","exits":0,"restarts":0,"stopEvidence":null}],
            "conditions":[{"type":"not_ready","reason":"replica_unready","message":"pending","choices":["retry"]}],
            "spec":{"schemaVersion":1,"name":"fixture","workload":workload},
        })
    }

    fn vm_fixture(boot: Value) -> Value {
        let reference = json!({"id":Uuid::from_u128(2)});
        json!({"kind":"vm","config":{"architecture":"aarch64",
            "resources":canaveral_domain::Resources::default(),"boot":boot,
            "volumes":[reference],"secrets":[reference]}})
    }

    fn add_field_at_each_level(value: &mut Value) {
        match value {
            Value::Object(object) => {
                for value in object.values_mut() {
                    add_field_at_each_level(value);
                }
                object.insert("firmwareVersion".into(), json!("future"));
            }
            Value::Array(values) => values.iter_mut().for_each(add_field_at_each_level),
            _ => {}
        }
    }

    #[test]
    fn service_show_prints_each_replica_placement_step_and_reason() {
        let reference = json!({"id":Uuid::from_u128(2)});
        let mut shown = response_fixture(json!({"kind":"service","config":{
            "architecture":"aarch64","replicas":3,"containers":[{"name":"web","image":reference,
            "resources":canaveral_domain::Resources::default(),"ports":[],"healthCheck":null,
            "restartPolicy":"on_failure","volumes":[],"secrets":[]}]}}));
        let node = Uuid::from_u128(7);
        shown["replicaSteps"] = json!([
            {"replica":0,"remotePlacement":{"state":"placed","nodeId":node}},
            {"replica":1,"remotePlacement":{"state":"blocked","reason":"insufficient_budget"}},
            {"replica":2,"remotePlacement":{"state":"pending"}},
        ]);
        shown["conditions"] = json!([{"type":"placement_blocked",
            "reason":"insufficient_budget","message":"Replica 1"}]);
        // `service show` prints the validated response as it came.
        assert!(validate_response(&shown, Kind::Service, false).is_ok());
        let parsed: canaveral_domain::PermanentResource =
            serde_json::from_value(shown.clone()).unwrap();
        use canaveral_domain::{PlacementBlockReason, RemotePlacementStep::*};
        assert_eq!(
            parsed
                .replica_steps
                .iter()
                .map(|step| (step.replica, step.remote_placement))
                .collect::<Vec<_>>(),
            [
                (0, Placed { node_id: node }),
                (
                    1,
                    Blocked {
                        reason: PlacementBlockReason::InsufficientBudget
                    }
                ),
                (2, Pending),
            ]
        );
        assert_eq!(serde_json::to_value(&parsed).unwrap(), shown);
        for bad in [
            json!({"state":"blocked","reason":"no_such_reason"}),
            json!({"state":"placed"}),
        ] {
            let mut wrong = shown.clone();
            wrong["replicaSteps"][1]["remotePlacement"] = bad;
            assert!(matches!(
                validate_response(&wrong, Kind::Service, false),
                Err(Failure::Network)
            ));
        }
    }

    #[test]
    fn all_permanent_cli_responses_accept_additive_fields_at_each_level() {
        let reference = json!({"id":Uuid::from_u128(2)});
        let service = json!({"kind":"service","config":{"architecture":"aarch64","replicas":1,
            "containers":[{"name":"web","image":reference,"resources":canaveral_domain::Resources::default(),
                "ports":[{"name":"http","port":8080}],"healthCheck":{"port":"http","intervalSeconds":10,
                "timeoutSeconds":1,"failureThreshold":3},"restartPolicy":"on_failure",
                "volumes":[reference],"secrets":[reference]}]}});
        let mut client = service.clone();
        client["config"]["containers"][0]["command"] = json!(["/bin/wget"]);
        client["config"]["containers"][0]["args"] = json!(["-q", "-O-", "http://svc.cnv:8080/"]);
        let route = |listener, backend| {
            json!({"kind":"route","config":{
            "listener":listener,"backend":backend,"audience":"mesh_only"}})
        };
        for (kind, workload, known_field) in [
            (
                Kind::Vm,
                vm_fixture(json!({"platform":"linux","image":reference})),
                "/boot/image/id",
            ),
            (
                Kind::Vm,
                vm_fixture(json!({"platform":"macos","image":reference})),
                "/boot/image/id",
            ),
            (
                Kind::Vm,
                vm_fixture(
                    json!({"platform":"windows","installMedia":reference,"uefi":true,"vtpm":true}),
                ),
                "/boot/uefi",
            ),
            (
                Kind::Service,
                service,
                "/containers/0/healthCheck/timeoutSeconds",
            ),
            (Kind::Service, client, "/containers/0/args"),
            (
                Kind::Route,
                route(
                    json!({"kind":"https","hostname":"example.test"}),
                    json!({"kind":"service","serviceId":Uuid::from_u128(3),"port":"http"}),
                ),
                "/backend/serviceId",
            ),
            (
                Kind::Route,
                route(
                    json!({"kind":"tcp","port":80}),
                    json!({"kind":"environment","requestId":Uuid::from_u128(3),"port":80}),
                ),
                "/backend/port",
            ),
        ] {
            let mut resource = response_fixture(workload);
            add_field_at_each_level(&mut resource);
            assert!(validate_response(&resource, kind, false).is_ok());
            let mut page = json!({"items":[resource],"nextCursor":null,"watchCursor":"0"});
            page["future"] = json!(true);
            assert!(validate_response(&page, kind, true).is_ok());
            assert!(PermanentSpec::decode_write(resource["spec"].clone()).is_err());
            *resource
                .pointer_mut(&format!("/spec/workload/config{known_field}"))
                .unwrap() = json!({});
            assert!(matches!(
                validate_response(&resource, kind, false),
                Err(Failure::Network)
            ));
        }
    }

    #[tokio::test]
    async fn cli_edit_preserves_future_intent_and_surfaces_the_conflict_etag() {
        use axum::{
            http::{HeaderMap, StatusCode},
            routing::get,
            Json, Router,
        };
        let id = Uuid::from_u128(1);
        let path = format!("/api/v1/organisations/{id}/projects/{id}/vms/{id}");
        let mut fixture =
            response_fixture(vm_fixture(json!({"platform":"linux","image":{"id":id}})));
        add_field_at_each_level(&mut fixture);
        let shown = fixture.clone();
        let routes = Router::new().route(
            &path,
            get(move || async { Json(shown) }).patch(
                move |headers: HeaderMap, Json(patch): Json<Value>| async move {
                    assert_eq!(patch, json!({"spec":{"name":"edited"}}));
                    if headers["if-match"] != "\"1\"" {
                        return (
                            StatusCode::PRECONDITION_FAILED,
                            [("etag", "\"2\"")],
                            Json(json!({"code":"version_conflict"})),
                        );
                    }
                    let mut after = fixture;
                    after["spec"]["name"] = patch["spec"]["name"].clone();
                    after["version"] = json!(2);
                    (StatusCode::OK, [("etag", "\"2\"")], Json(after))
                },
            ),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (shutdown, stopping) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(async move {
            axum::serve(listener, routes)
                .with_graceful_shutdown(async {
                    let _ = stopping.await;
                })
                .await
                .unwrap();
        });
        let directory = tempfile::tempdir().unwrap();
        let api = Api::open(
            format!("http://{address}").parse().unwrap(),
            directory.path().join("session"),
            None,
            None,
        )
        .unwrap();
        let token = canaveral_domain::CredentialKind::Session
            .generate()
            .unwrap();
        api.save_session(&token).unwrap();
        let before = Command::Show { id }
            .run(&api, id, id, Kind::Vm)
            .await
            .unwrap();
        let spec = directory.path().join("edit.json");
        std::fs::write(&spec, r#"{"name":"edited"}"#).unwrap();
        let edit = |version| Command::Edit {
            id,
            version,
            spec: spec.clone(),
        };
        let after = edit(1).run(&api, id, id, Kind::Vm).await.unwrap();
        assert_eq!(after["spec"]["name"], "edited");
        assert_eq!(before["spec"]["workload"], after["spec"]["workload"]);
        let failure = edit(0).run(&api, id, id, Kind::Vm).await.unwrap_err();
        assert_eq!(failure.exit_code(), 5);
        assert_eq!(failure.json()["code"], "version_conflict");
        assert_eq!(failure.json()["etag"], "\"2\"");
        assert!(failure.to_string().ends_with(r#"Current ETag: "2""#));
        shutdown.send(()).unwrap();
        server.await.unwrap();
    }
}
