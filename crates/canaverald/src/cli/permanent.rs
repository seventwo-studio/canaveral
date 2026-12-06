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
        #[arg(long)]
        cursor: Option<String>,
    },
}

fn read_spec(path: &Path) -> Result<Value, Failure> {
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
            Self::Show { id } => api.get(&format!("{base}/{id}")).await,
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
                return watch(api, kind, org, project, cursor.as_deref()).await
            }
        }?;
        validate_response(&response, kind, list)?;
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

async fn watch(
    api: &Api,
    kind: Kind,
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
                if value["type"] == "checkpoint" || value["subject"]["kind"] == kind.name() {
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

fn validate_resource(value: &Value, kind: Kind) -> Result<(), Failure> {
    let resource: canaveral_domain::PermanentResource =
        serde_json::from_value(value.clone()).map_err(|_| Failure::Network)?;
    if resource.spec.kind().path().trim_end_matches('s') != kind.name() {
        return Err(Failure::Network);
    }
    Ok(())
}

fn validate_response(value: &Value, kind: Kind, list: bool) -> Result<(), Failure> {
    if list {
        let items = value.get("items").ok_or(Failure::Network)?;
        for resource in items.as_array().ok_or(Failure::Network)? {
            validate_resource(resource, kind)?;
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
        validate_resource(value, kind)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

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
}
