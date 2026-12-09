use super::{token, Api, Failure};
use crate::local;
use canaveral_domain::{CredentialKind, KeyAction};
use clap::{Args, Subcommand, ValueEnum};
use serde_json::{json, Value};
use uuid::Uuid;

#[derive(Args, Default)]
pub(super) struct Page {
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..=200))]
    limit: Option<u16>,
    #[arg(long)]
    cursor: Option<String>,
}

impl Page {
    pub(super) async fn get(self, api: &Api, path: &str) -> Result<Value, Failure> {
        let mut query = reqwest::Url::parse("http://localhost/").expect("fixed URL");
        {
            let mut query = query.query_pairs_mut();
            if let Some(limit) = self.limit {
                query.append_pair("limit", &limit.to_string());
            }
            if let Some(cursor) = self.cursor {
                query.append_pair("cursor", &cursor);
            }
        }
        api.get(&format!("{path}?{}", query.query().unwrap_or_default()))
            .await
    }
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum State {
    Active,
    Disabled,
}

#[derive(Subcommand)]
pub(super) enum Org {
    Create {
        name: String,
        #[arg(long)]
        id: Option<Uuid>,
        #[arg(long)]
        first_owner: Option<Uuid>,
        #[arg(long)]
        self_owner: bool,
    },
    List(Page),
    Show {
        id: Uuid,
    },
    Update {
        id: Uuid,
        #[arg(long)]
        version: u64,
        #[arg(value_enum)]
        state: State,
    },
    ReplaceSetup {
        id: Uuid,
        /// Target a pending member as an organisation owner.
        member: Option<Uuid>,
    },
}

impl Org {
    pub async fn run(self, api: &Api) -> Result<Value, Failure> {
        let base = "/organisations";
        match self {
            Self::Create {
                name,
                id,
                first_owner,
                self_owner,
            } => {
                let id = id.unwrap_or_else(Uuid::new_v4);
                let owner = first_owner.unwrap_or_else(Uuid::new_v4);
                if self_owner {
                    let organisation = api
                        .put(
                            &format!("{base}/{id}"),
                            json!({
                                "name": name, "firstOwnerId": owner, "setup": null,
                            }),
                        )
                        .await?;
                    return Ok(json!({"organisation": organisation, "firstOwnerId": owner}));
                }
                let setup = token(CredentialKind::Setup)?;
                let result = api
                    .put(
                        &format!("{base}/{id}"),
                        json!({
                            "name": name, "firstOwnerId": owner, "setup": {
                                "id": Uuid::new_v4(), "token": setup,
                            },
                        }),
                    )
                    .await?;
                Ok(json!({"organisation": result, "firstOwnerId": owner, "setupCredential": setup}))
            }
            Self::List(page) => page.get(api, base).await,
            Self::Show { id } => api.get(&format!("{base}/{id}")).await,
            Self::Update { id, version, state } => {
                let state = match state {
                    State::Active => "active",
                    State::Disabled => "disabled",
                };
                api.patch(&format!("{base}/{id}"), version, json!({"state": state}))
                    .await
            }
            Self::ReplaceSetup { id, member } => {
                let setup_id = Uuid::new_v4();
                let setup = token(CredentialKind::Setup)?;
                let (path, body) = if let Some(member) = member {
                    (
                        format!("{base}/{id}/setup-credentials/{setup_id}"),
                        json!({"memberId": member, "token": setup}),
                    )
                } else {
                    (
                        format!("{base}/{id}/first-owner-setup"),
                        json!({"id": setup_id, "token": setup}),
                    )
                };
                api.put(&path, body).await?;
                Ok(json!({"id": setup_id, "setupCredential": setup}))
            }
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
pub(super) enum Role {
    Owner,
    Member,
    Viewer,
}
impl Role {
    fn text(self, in_project: bool) -> Result<&'static str, Failure> {
        Ok(match self {
            Self::Owner => "owner",
            Self::Member => "member",
            Self::Viewer if in_project => "viewer",
            Self::Viewer => return Err(local("viewer is a project role")),
        })
    }
}

#[derive(Subcommand)]
pub(super) enum Member {
    Create {
        #[arg(long)]
        id: Option<Uuid>,
        #[arg(long)]
        organisation_member: Option<Uuid>,
        #[arg(value_enum)]
        role: Role,
    },
    List(Page),
    Show {
        id: Uuid,
    },
    Update {
        id: Uuid,
        #[arg(long)]
        version: u64,
        #[arg(value_enum)]
        role: Role,
    },
    Delete {
        id: Uuid,
        #[arg(long)]
        version: u64,
    },
    Audit(Page),
}

impl Member {
    pub async fn run(
        self,
        api: &Api,
        organisation: Uuid,
        project: Option<Uuid>,
    ) -> Result<Value, Failure> {
        let org = format!("/organisations/{organisation}");
        let base = match project {
            Some(project) => format!("{org}/projects/{project}/members"),
            None => format!("{org}/members"),
        };
        match self {
            Self::Create {
                id,
                organisation_member,
                role,
            } => {
                let role = role.text(project.is_some())?;
                let id = id.unwrap_or_else(Uuid::new_v4);
                let path = format!("{base}/{id}");
                if project.is_some() {
                    let member = organisation_member
                        .ok_or(local("project members require --organisation-member"))?;
                    api.put(&path, json!({"organisationMemberId": member, "role": role}))
                        .await
                } else {
                    if organisation_member.is_some() {
                        return Err(local("--organisation-member is for project members"));
                    }
                    let setup = token(CredentialKind::Setup)?;
                    let result = api
                        .put(
                            &path,
                            json!({"role": role, "setup": {
                                "id": Uuid::new_v4(), "token": setup,
                            }}),
                        )
                        .await?;
                    Ok(json!({"member": result, "setupCredential": setup}))
                }
            }
            Self::List(page) => page.get(api, &base).await,
            Self::Show { id } => api.get(&format!("{base}/{id}")).await,
            Self::Update { id, version, role } => {
                api.patch(
                    &format!("{base}/{id}"),
                    version,
                    json!({
                        "role": role.text(project.is_some())?,
                    }),
                )
                .await
            }
            Self::Delete { id, version } => api.delete(&format!("{base}/{id}"), version).await,
            Self::Audit(page) => page.get(api, &format!("{org}/setup-credentials")).await,
        }
    }
}

#[derive(Subcommand)]
pub(super) enum Project {
    Create {
        name: String,
        #[arg(long)]
        id: Option<Uuid>,
        #[arg(long)]
        first_owner: Option<Uuid>,
    },
    List(Page),
    Show {
        id: Uuid,
    },
    Update {
        id: Uuid,
        #[arg(long)]
        version: u64,
        name: String,
    },
    Delete {
        id: Uuid,
        #[arg(long)]
        version: u64,
    },
}

impl Project {
    pub async fn run(self, api: &Api, org: Uuid) -> Result<Value, Failure> {
        let base = format!("/organisations/{org}/projects");
        match self {
            Self::Create {
                name,
                id,
                first_owner,
            } => {
                let id = id.unwrap_or_else(Uuid::new_v4);
                let owner = first_owner.unwrap_or_else(Uuid::new_v4);
                api.put(
                    &format!("{base}/{id}"),
                    json!({"name": name, "firstOwnerId": owner}),
                )
                .await
            }
            Self::List(page) => page.get(api, &base).await,
            Self::Show { id } => api.get(&format!("{base}/{id}")).await,
            Self::Update { id, version, name } => {
                api.patch(&format!("{base}/{id}"), version, json!({"name": name}))
                    .await
            }
            Self::Delete { id, version } => api.delete(&format!("{base}/{id}"), version).await,
        }
    }
}

#[derive(Subcommand)]
pub(super) enum Key {
    Create {
        name: String,
        #[arg(long)]
        id: Option<Uuid>,
        #[arg(long)]
        project_read: bool,
        #[arg(long)]
        permanent_write: bool,
    },
    List(Page),
    Show {
        id: Uuid,
    },
    Delete {
        id: Uuid,
        #[arg(long)]
        version: u64,
    },
}

impl Key {
    pub async fn run(self, api: &Api, org: Uuid, project: Uuid) -> Result<Value, Failure> {
        let base = format!("/organisations/{org}/projects/{project}/keys");
        match self {
            Self::Create {
                name,
                id,
                project_read,
                permanent_write,
            } => {
                let id = id.unwrap_or_else(Uuid::new_v4);
                let token = token(CredentialKind::ProjectKey)?;
                let actions = [
                    project_read.then_some(KeyAction::ProjectRead),
                    permanent_write.then_some(KeyAction::PermanentWrite),
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>();
                let result = api
                    .put(
                        &format!("{base}/{id}"),
                        json!({"name": name, "actions": actions, "token": token}),
                    )
                    .await?;
                Ok(json!({"key": result, "token": token}))
            }
            Self::List(page) => page.get(api, &base).await,
            Self::Show { id } => api.get(&format!("{base}/{id}")).await,
            Self::Delete { id, version } => api.delete(&format!("{base}/{id}"), version).await,
        }
    }
}
