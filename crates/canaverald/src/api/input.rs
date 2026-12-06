use super::{body, required, Endpoint, Ids, State};
use crate::{auth::token_verifier, ApiResult};
use axum::{extract::Request, http::Method};
use canaveral_domain::*;
use serde::Deserialize;
use std::sync::Arc;
use uuid::Uuid;

macro_rules! input {
    ($name:ident { $($field:ident: $type:ty),* $(,)? }) => {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields, rename_all = "camelCase")]
        struct $name { $($field: $type),* }
    };
}

input!(Name { name: String });
input!(StatePatch {
    state: OrganisationState
});
input!(OrgRole {
    role: OrganisationRole
});
input!(ProjectRolePatch { role: ProjectRole });
input!(DisplayName {
    display_name: String
});
input!(Redeem {
    token: String,
    display_name: String,
    password: String
});
input!(Accept { token: String });

#[derive(Deserialize)]
#[serde(untagged)]
enum SetupInput {
    NewAccount(Redeem),
    ExistingAccount(Accept),
}

input!(Grant {
    id: Uuid,
    token: String,
    expires_at: u64
});
input!(OrgPut {
    name: String,
    first_owner_id: Uuid,
    setup: Option<Grant>
});
input!(OrgMemberPut {
    role: OrganisationRole,
    setup: Grant
});
input!(SetupPut {
    member_id: Uuid,
    token: String,
    expires_at: u64,
    note: Option<String>
});
input!(FirstOwnerSetupPut {
    id: Uuid,
    token: String,
    expires_at: u64,
    note: Option<String>
});
input!(ProjectPut {
    name: String,
    first_owner_id: Uuid
});
input!(ProjectMemberPut {
    organisation_member_id: Uuid,
    role: ProjectRole
});
input!(KeyPut { name: String, actions: Vec<KeyAction>, token: String });
input!(NodePatch {
    name: Option<String>,
    roles: Option<NodeRoles>,
    budgets: Option<NodeBudgets>,
    tenancy: Option<NodeTenancy>
});

impl Grant {
    fn prepare(self) -> ApiResult<SetupGrant> {
        Ok(SetupGrant {
            id: self.id,
            verifier: token_verifier(
                CredentialKind::Setup,
                &self.token,
                ErrorCode::InvalidRequest,
            )?,
            expires_at: self.expires_at,
        })
    }
}

pub(super) async fn redeem<S: Store>(
    state: &State<S>,
    req: Request,
    actor: Actor,
    source: std::net::IpAddr,
) -> ApiResult<(Actor, Mutation)> {
    if !state
        .rate
        .lock()
        .map_err(|_| ErrorCode::Internal)?
        .setup(source, std::time::Instant::now())
    {
        return Err(ErrorCode::RateLimited.into());
    }
    let input = body(req).await?;
    let Redeem {
        token,
        display_name,
        password,
    } = match input {
        SetupInput::NewAccount(input) => input,
        SetupInput::ExistingAccount(Accept { token }) => {
            let verifier =
                token_verifier(CredentialKind::Setup, &token, ErrorCode::InvalidCredentials)?;
            return Ok((actor, Mutation::AcceptSetup { verifier }));
        }
    };
    let verifier = token_verifier(CredentialKind::Setup, &token, ErrorCode::InvalidCredentials)?;
    if !(12..=MAX_PASSWORD_BYTES).contains(&password.len()) {
        return Err(ErrorCode::InvalidRequest.into());
    }
    let display_name = name(display_name)?;
    let setup_actor = Actor::Setup(verifier);
    if !matches!(
        state.read(setup_actor, QueryKind::CheckSetup).await?.value,
        View::SetupUsable
    ) {
        return Err(ErrorCode::Internal.into());
    }
    let permit = Arc::clone(&state.setup_slots)
        .try_acquire_owned()
        .map_err(|_| ErrorCode::Unavailable)?;
    let password = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        PasswordHash::prepare(&password)
    })
    .await
    .map_err(|_| ErrorCode::Internal)?
    .map_err(|_| ErrorCode::Internal)?;
    Ok((
        setup_actor,
        Mutation::RedeemSetup {
            account_id: verifier.setup_account_id(),
            display_name,
            password,
        },
    ))
}

pub(super) fn fingerprint(
    mutation: &Mutation,
    actor: Actor,
    version: Option<u64>,
) -> ApiResult<Fingerprint> {
    let canonical = match mutation {
        Mutation::RedeemSetup { display_name, .. } => {
            serde_json::to_vec(&(version, actor, display_name))
        }
        _ => serde_json::to_vec(&(version, mutation)),
    }
    .map_err(|_| ErrorCode::Internal)?;
    Ok(Fingerprint::of(&canonical))
}

fn name(value: String) -> ApiResult<String> {
    if value.chars().count() > 128 || value.trim().is_empty() {
        return Err(ErrorCode::InvalidRequest.into());
    }
    Ok(value)
}

pub(super) async fn mutation(
    endpoint: Endpoint,
    method: &Method,
    ids: Ids,
    node_incarnation: Option<u64>,
    request: Request,
) -> ApiResult<Mutation> {
    use Endpoint::*;
    Ok(match (endpoint, method) {
        (Logout, &Method::DELETE) => Mutation::SignOut,
        (_, &Method::DELETE) => Mutation::Delete {
            object: endpoint.object(&ids)?,
        },
        (Installation, &Method::PATCH) => Mutation::EditInstallation {
            name: name(body::<Name>(request).await?.name)?,
        },
        (Node, &Method::PATCH) => {
            let input: NodePatch = body(request).await?;
            let node_id = required(ids.node_id)?;
            let incarnation = node_incarnation.ok_or(ErrorCode::Internal)?;
            let label = input.name.map(name).transpose()?;
            match (label, input.roles, input.budgets, input.tenancy) {
                (Some(name), None, None, None) => Mutation::EditNode {
                    node_id,
                    incarnation,
                    name,
                },
                (name, roles, budgets, tenancy) => Mutation::ConfigureNode {
                    node: NodeActor {
                        node_id,
                        incarnation,
                    },
                    name,
                    roles,
                    budgets,
                    tenancy,
                },
            }
        }
        (Me, &Method::PATCH) => Mutation::EditMe {
            display_name: name(body::<DisplayName>(request).await?.display_name)?,
        },
        (Organisation, &Method::PUT) => {
            let OrgPut {
                name: value,
                first_owner_id,
                setup,
            } = body(request).await?;
            Mutation::CreateOrganisation {
                organisation_id: ids.organisation()?,
                name: name(value)?,
                first_owner_id,
                setup: setup.map(Grant::prepare).transpose()?,
            }
        }
        (Organisation, &Method::PATCH) => Mutation::EditOrganisation {
            organisation_id: ids.organisation()?,
            state: body::<StatePatch>(request).await?.state,
        },
        (OrganisationMember, &Method::PUT) => {
            let OrgMemberPut { role, setup } = body(request).await?;
            Mutation::CreateOrganisationMember {
                organisation_id: ids.organisation()?,
                member_id: required(ids.organisation_member_id)?,
                role,
                setup: setup.prepare()?,
            }
        }
        (OrganisationMember, &Method::PATCH) => Mutation::EditOrganisationMember {
            organisation_id: ids.organisation()?,
            member_id: required(ids.organisation_member_id)?,
            role: body::<OrgRole>(request).await?.role,
        },
        (SetupCredential, &Method::PUT) => {
            let SetupPut {
                member_id,
                token,
                expires_at,
                note,
            } = body(request).await?;
            if let Some(note) = note.as_deref() {
                validate_setup_note(note)?;
            }
            let setup = Grant {
                id: required(ids.setup_id)?,
                token,
                expires_at,
            }
            .prepare()?;
            Mutation::IssueSetup {
                organisation_id: ids.organisation()?,
                member_id,
                setup,
                note,
            }
        }
        (FirstOwnerSetup, &Method::PUT) => {
            let FirstOwnerSetupPut {
                id,
                token,
                expires_at,
                note,
            } = body(request).await?;
            if let Some(note) = note.as_deref() {
                validate_setup_note(note)?;
            }
            Mutation::IssueFirstOwnerSetup {
                organisation_id: ids.organisation()?,
                setup: Grant {
                    id,
                    token,
                    expires_at,
                }
                .prepare()?,
                note,
            }
        }
        (Project, &Method::PUT) => {
            let ProjectPut {
                name: value,
                first_owner_id,
            } = body(request).await?;
            Mutation::CreateProject {
                project: ids.project()?,
                name: name(value)?,
                first_owner_id,
            }
        }
        (Project, &Method::PATCH) => Mutation::EditProject {
            project: ids.project()?,
            name: name(body::<Name>(request).await?.name)?,
        },
        (ProjectMember, &Method::PUT) => {
            let ProjectMemberPut {
                organisation_member_id,
                role,
            } = body(request).await?;
            Mutation::CreateProjectMember {
                project: ids.project()?,
                member_id: required(ids.project_member_id)?,
                organisation_member_id,
                role,
            }
        }
        (ProjectMember, &Method::PATCH) => Mutation::EditProjectMember {
            project: ids.project()?,
            member_id: required(ids.project_member_id)?,
            role: body::<ProjectRolePatch>(request).await?.role,
        },
        (Key, &Method::PUT) => {
            let KeyPut {
                name: value,
                actions,
                token,
            } = body(request).await?;
            if actions.len() > 1 {
                return Err(ErrorCode::InvalidRequest.into());
            }
            Mutation::CreateProjectKey {
                project: ids.project()?,
                key_id: required(ids.key_id)?,
                name: name(value)?,
                actions,
                verifier: token_verifier(
                    CredentialKind::ProjectKey,
                    &token,
                    ErrorCode::InvalidRequest,
                )?,
            }
        }
        _ => return Err(ErrorCode::Internal.into()),
    })
}
