use super::{Api, Failure};
use crate::{local, node_enrolment::Offer};
use canaveral_domain::{CredentialKind, JoinMaterial, NodeBudgets, NodeRoles, NodeTenancy};
use clap::Subcommand;
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
};
use uuid::Uuid;

#[derive(Subcommand)]
pub(super) enum Node {
    ControlSet,
    /// Submit a prepared membership step from a JSON file using --operation-id.
    Membership {
        request_file: PathBuf,
    },
    List {
        #[arg(long)]
        limit: Option<u16>,
        #[arg(long)]
        cursor: Option<String>,
    },
    Show {
        node_id: Uuid,
    },
    Usage {
        node_id: Uuid,
    },
    Update {
        node_id: Uuid,
        #[arg(long)]
        version: u64,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        roles_file: Option<PathBuf>,
        #[arg(long)]
        budgets_file: Option<PathBuf>,
        #[arg(long)]
        tenancy_file: Option<PathBuf>,
    },
    Remove {
        node_id: Uuid,
        #[arg(long)]
        version: u64,
        #[arg(long)]
        force: bool,
    },
    Identity {
        node_id: Uuid,
        #[arg(long)]
        version: u64,
        #[arg(long)]
        mesh_public_key: String,
        #[arg(long)]
        endpoint: Vec<String>,
    },
}

#[derive(Subcommand)]
pub(super) enum Defaults {
    Show,
    Update {
        #[arg(long)]
        version: u64,
        #[arg(long)]
        roles_file: PathBuf,
        #[arg(long)]
        budgets_file: PathBuf,
    },
}

#[derive(Subcommand)]
pub(super) enum Token {
    Material,
    List {
        #[arg(long)]
        limit: Option<u16>,
        #[arg(long)]
        cursor: Option<String>,
    },
    Create {
        #[arg(long)]
        id: Option<Uuid>,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        ttl_seconds: Option<u32>,
        #[arg(long)]
        roles_file: Option<PathBuf>,
        #[arg(long, help = "Override the committed control enrolment endpoints")]
        endpoint: Vec<SocketAddr>,
    },
    Revoke {
        id: Uuid,
        #[arg(long)]
        version: u64,
    },
}

fn page(path: &str, limit: Option<u16>, cursor: Option<&str>) -> Result<String, Failure> {
    let query = serde_urlencoded::to_string(
        [
            ("limit", limit.map(|value| value.to_string())),
            ("cursor", cursor.map(str::to_owned)),
        ]
        .into_iter()
        .filter_map(|(name, value)| value.map(|value| (name, value)))
        .collect::<Vec<_>>(),
    )
    .map_err(|_| local("invalid list parameters"))?;
    Ok(if query.is_empty() {
        path.to_owned()
    } else {
        format!("{path}?{query}")
    })
}

fn load<T: DeserializeOwned>(path: &Path) -> Result<T, Failure> {
    let bytes =
        std::fs::read(path).map_err(|_| local("could not read node configuration input"))?;
    serde_json::from_slice(&bytes).map_err(|_| local("invalid node configuration input"))
}

impl Node {
    pub(super) async fn run(self, api: &Api) -> Result<Value, Failure> {
        match self {
            Self::ControlSet => api.get("/installation/control-set").await,
            Self::Membership { request_file } => {
                if api.operation_id.is_none() {
                    return Err(local("node membership requires --operation-id"));
                }
                api.put(
                    "/installation/control-membership",
                    load::<Value>(&request_file)?,
                )
                .await
            }
            Self::List { limit, cursor } => {
                api.get(&page("/nodes", limit, cursor.as_deref())?).await
            }
            Self::Usage { node_id } => api.get(&format!("/nodes/{node_id}/usage")).await,
            Self::Show { node_id } => api.get(&format!("/nodes/{node_id}")).await,
            Self::Update {
                node_id,
                version,
                name,
                roles_file,
                budgets_file,
                tenancy_file,
            } => {
                let mut patch = serde_json::Map::new();
                if let Some(name) = name {
                    patch.insert("name".into(), json!(name));
                }
                if let Some(path) = roles_file {
                    patch.insert("roles".into(), json!(load::<NodeRoles>(&path)?));
                }
                if let Some(path) = budgets_file {
                    patch.insert("budgets".into(), json!(load::<NodeBudgets>(&path)?));
                }
                if let Some(path) = tenancy_file {
                    patch.insert("tenancy".into(), json!(load::<NodeTenancy>(&path)?));
                }
                if patch.is_empty() {
                    return Err(local(
                        "specify a node name, roles file, budgets file or tenancy file",
                    ));
                }
                api.patch(&format!("/nodes/{node_id}"), version, Value::Object(patch))
                    .await
            }
            Self::Remove {
                node_id,
                version,
                force,
            } => {
                api.delete(&format!("/nodes/{node_id}?force={force}"), version)
                    .await
            }
            Self::Identity {
                node_id,
                version,
                mesh_public_key,
                endpoint,
            } => {
                api.patch(
                    &format!("/nodes/{node_id}/identity"),
                    version,
                    json!({"meshPublicKey": mesh_public_key, "endpoints": endpoint}),
                )
                .await
            }
        }
    }
}

impl Defaults {
    pub(super) async fn run(self, api: &Api) -> Result<Value, Failure> {
        let path = "/installation/node-defaults";
        match self {
            Self::Show => api.get(path).await,
            Self::Update { version, roles_file, budgets_file } => api.patch(path, version, json!({
                "roles": load::<NodeRoles>(&roles_file)?, "budgets": load::<NodeBudgets>(&budgets_file)?,
            })).await,
        }
    }
}

impl Token {
    pub(super) async fn run(self, api: &Api) -> Result<Value, Failure> {
        match self {
            Self::Material => api.get("/installation/join-material").await,
            Self::List { limit, cursor } => {
                api.get(&page("/join-tokens", limit, cursor.as_deref())?)
                    .await
            }
            Self::Revoke { id, version } => {
                api.delete(&format!("/join-tokens/{id}"), version).await
            }
            Self::Create {
                id,
                name,
                ttl_seconds,
                roles_file,
                endpoint,
            } => {
                let material: JoinMaterial =
                    serde_json::from_value(api.get("/installation/join-material").await?)
                        .map_err(|_| Failure::Network)?;
                let offer = Offer {
                    installation_id: material.installation_id,
                    endpoints: if endpoint.is_empty() {
                        material.endpoints
                    } else {
                        endpoint
                    },
                    authorities: material.authorities,
                    token: super::token(CredentialKind::Join)?,
                };
                let join_string = offer.encode()?;
                let roles = roles_file.as_deref().map(load::<NodeRoles>).transpose()?;
                let id = id.unwrap_or_else(Uuid::new_v4);
                let mut body = json!({"token": offer.token, "name": name, "roles": roles});
                if let Some(ttl_seconds) = ttl_seconds {
                    body["ttlSeconds"] = json!(ttl_seconds);
                }
                let metadata = api.put(&format!("/join-tokens/{id}"), body).await?;
                Ok(json!({"joinToken": metadata, "joinString": join_string}))
            }
        }
    }
}
