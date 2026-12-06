use super::{permanent, resources::Page, Api, Failure};
use canaveral_domain::VolumeSpec;
use clap::Subcommand;
use serde_json::{json, Value};
use std::path::PathBuf;
use uuid::Uuid;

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
    Grow {
        id: Uuid,
        #[arg(long)]
        version: u64,
        #[arg(long)]
        size_bytes: u64,
    },
    Delete {
        id: Uuid,
        #[arg(long)]
        version: u64,
    },
    Recovery {
        id: Uuid,
    },
    ClearHold {
        id: Uuid,
        #[arg(long)]
        copy_id: Uuid,
        #[arg(long)]
        epoch: u64,
    },
    DiscardCopy {
        id: Uuid,
        #[arg(long)]
        copy_id: Uuid,
        #[arg(long)]
        epoch: u64,
    },
    Watch {
        #[arg(long, allow_hyphen_values = true)]
        cursor: Option<String>,
    },
}

impl Command {
    pub(super) async fn run(self, api: &Api, org: Uuid, project: Uuid) -> Result<Value, Failure> {
        let base = format!("/organisations/{org}/projects/{project}/volumes");
        match self {
            Self::Create { id, spec } => {
                let spec: VolumeSpec = serde_json::from_value(permanent::read_spec(&spec)?)
                    .map_err(|_| crate::local("invalid volume spec"))?;
                api.put(&format!("{base}/{id}"), json!(spec)).await
            }
            Self::List(page) => page.get(api, &base).await,
            Self::Show { id } => api.get(&format!("{base}/{id}")).await,
            Self::Grow {
                id,
                version,
                size_bytes,
            } => {
                api.patch(
                    &format!("{base}/{id}"),
                    version,
                    json!({"sizeBytes": size_bytes}),
                )
                .await
            }
            Self::Delete { id, version } => api.delete(&format!("{base}/{id}"), version).await,
            Self::Recovery { id } => api.get(&format!("{base}/{id}/recovery")).await,
            Self::ClearHold { id, copy_id, epoch } => {
                api.put(
                    &format!("{base}/{id}/clear-hold"),
                    json!({"copyId": copy_id, "epoch": epoch}),
                )
                .await
            }
            Self::DiscardCopy { id, copy_id, epoch } => {
                api.put(
                    &format!("{base}/{id}/discard-copy"),
                    json!({"copyId": copy_id, "epoch": epoch}),
                )
                .await
            }
            Self::Watch { cursor } => {
                permanent::watch(api, "volume", org, project, cursor.as_deref()).await
            }
        }
    }
}
