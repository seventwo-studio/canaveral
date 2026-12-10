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
input!(NodeDefaultsPatch {
    roles: NodeRoles,
    budgets: NodeBudgets
});
input!(NodeIdentityPatch { mesh_public_key: String, endpoints: Vec<String> });
input!(JoinTokenPut { token: String, ttl_seconds: Option<u32>, name: Option<String>, roles: Option<NodeRoles> });

#[derive(Deserialize, Default)]
#[serde(default, deny_unknown_fields)]
struct RemoveQuery {
    force: bool,
}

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
        _ => serde_json::to_vec(&(version, client_intent(mutation))),
    }
    .map_err(|_| ErrorCode::Internal)?;
    Ok(Fingerprint::of(&canonical))
}

/// The fingerprint that daemons before `client_intent` stored for the same request: the
/// whole mutation, including the values the adapter read from the snapshot. Only the node
/// routes that `client_intent` normalizes differ, so every other mutation has none. Apply
/// accepts it only as a match for an existing receipt, so a replay of a request that such a
/// daemon committed still returns its recorded outcome after an upgrade. It matches only
/// while those snapshot values are unchanged, as it did before.
pub(super) fn legacy_fingerprint(
    mutation: &Mutation,
    version: Option<u64>,
) -> ApiResult<Option<Fingerprint>> {
    if !matches!(
        mutation,
        Mutation::EditNode { .. }
            | Mutation::ConfigureNode { .. }
            | Mutation::RemoveNode { .. }
            | Mutation::RotateNodeIdentity { .. }
    ) {
        return Ok(None);
    }
    let canonical = serde_json::to_vec(&(version, mutation)).map_err(|_| ErrorCode::Internal)?;
    Ok(Some(Fingerprint::of(&canonical)))
}

/// The mutation as the client sent it. Node routes also carry values the adapter reads
/// from the current snapshot: the node's incarnation and, for an identity rotation, the
/// certificate and enrolment identity it keeps. Those can change between a lost reply and
/// its replay, so the fingerprint leaves them out and the same request still matches its
/// receipt. Apply checks them separately before the receipt lookup.
fn client_intent(mutation: &Mutation) -> Mutation {
    let mut intent = mutation.clone();
    match &mut intent {
        Mutation::EditNode { incarnation, .. } => *incarnation = 0,
        Mutation::ConfigureNode { node, .. } | Mutation::RemoveNode { node, .. } => {
            node.incarnation = 0;
        }
        Mutation::RotateNodeIdentity { node, identity } => {
            node.incarnation = 0;
            identity.certificate_fingerprint = None;
            identity.certificate_issuer = None;
            identity.enrolment_public_key = None;
        }
        _ => {}
    }
    intent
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
    node: Option<canaveral_domain::Node>,
    request: Request,
) -> ApiResult<Mutation> {
    use Endpoint::*;
    let node_actor = || {
        node.as_ref()
            .map(|node| NodeActor {
                node_id: node.id,
                incarnation: node.cluster.incarnation,
            })
            .ok_or(ErrorCode::Internal)
    };
    Ok(match (endpoint, method) {
        (Logout, &Method::DELETE) => Mutation::SignOut,
        (RemoveNode, &Method::DELETE) => {
            let RemoveQuery { force } =
                serde_urlencoded::from_str(request.uri().query().unwrap_or_default())
                    .map_err(|_| ErrorCode::InvalidRequest)?;
            Mutation::RemoveNode {
                node: node_actor()?,
                force,
            }
        }
        (JoinToken, &Method::DELETE) => Mutation::RevokeJoinToken {
            id: required(ids.join_token_id)?,
        },
        (_, &Method::DELETE) => Mutation::Delete {
            object: endpoint.object(&ids)?,
        },
        (Installation, &Method::PATCH) => Mutation::EditInstallation {
            name: name(body::<Name>(request).await?.name)?,
        },
        (Node, &Method::PATCH) => {
            let patch: NodePatch = body(request).await?;
            let node = node_actor()?;
            let new_name = patch.name.map(name).transpose()?;
            if patch.roles.is_none() && patch.budgets.is_none() && patch.tenancy.is_none() {
                Mutation::EditNode {
                    node_id: node.node_id,
                    incarnation: node.incarnation,
                    name: new_name.ok_or(ErrorCode::InvalidRequest)?,
                }
            } else {
                Mutation::ConfigureNode {
                    node,
                    name: new_name,
                    roles: patch.roles,
                    budgets: patch.budgets,
                    tenancy: patch.tenancy,
                }
            }
        }
        (NodeDefaults, &Method::PATCH) => {
            let NodeDefaultsPatch { roles, budgets } = body(request).await?;
            Mutation::SetNodeDefaults { roles, budgets }
        }
        (NodeIdentity, &Method::PATCH) => {
            let patch: NodeIdentityPatch = body(request).await?;
            let actor = node_actor()?;
            let prior = node.ok_or(ErrorCode::Internal)?.cluster.identity;
            Mutation::RotateNodeIdentity {
                node: actor,
                identity: PublicNodeIdentity {
                    mesh_public_key: patch.mesh_public_key,
                    enrolment_public_key: prior.enrolment_public_key,
                    endpoints: patch.endpoints,
                    certificate_fingerprint: prior.certificate_fingerprint,
                    certificate_issuer: prior.certificate_issuer,
                    revision: 0,
                },
            }
        }
        (JoinToken, &Method::PUT) => {
            let grant: JoinTokenPut = body(request).await?;
            Mutation::CreateJoinToken {
                id: required(ids.join_token_id)?,
                verifier: token_verifier(
                    CredentialKind::Join,
                    &grant.token,
                    ErrorCode::InvalidRequest,
                )?,
                ttl_seconds: grant.ttl_seconds,
                name: grant.name.map(name).transpose()?,
                roles: grant.roles,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn node(incarnation: u64) -> NodeActor {
        NodeActor {
            node_id: Uuid::from_u128(7),
            incarnation,
        }
    }

    fn rotation(incarnation: u64, mesh_public_key: &str, retained: bool) -> Mutation {
        Mutation::RotateNodeIdentity {
            node: node(incarnation),
            identity: PublicNodeIdentity {
                mesh_public_key: mesh_public_key.to_owned(),
                endpoints: vec!["198.51.100.7:4100".to_owned()],
                enrolment_public_key: retained.then(|| "enrolment-key".to_owned()),
                certificate_fingerprint: retained.then(|| "certificate".to_owned()),
                certificate_issuer: retained.then(|| ControlCaIssuer {
                    node_id: Uuid::from_u128(8),
                    ca_fingerprint: "ca".to_owned(),
                }),
                revision: 0,
            },
        }
    }

    fn print(mutation: &Mutation, version: Option<u64>) -> Fingerprint {
        fingerprint(mutation, Actor::Anonymous, version).expect("fingerprint")
    }

    /// A replay of the same request must match its receipt after the node's incarnation or
    /// retained identity changed, and a different request must not.
    #[test]
    fn node_route_fingerprints_cover_only_what_the_client_sent() {
        let pairs = [
            (rotation(1, "mesh-a", false), rotation(2, "mesh-a", true)),
            (
                Mutation::EditNode {
                    node_id: Uuid::from_u128(7),
                    incarnation: 1,
                    name: "edge".to_owned(),
                },
                Mutation::EditNode {
                    node_id: Uuid::from_u128(7),
                    incarnation: 2,
                    name: "edge".to_owned(),
                },
            ),
            (
                Mutation::ConfigureNode {
                    node: node(1),
                    name: None,
                    roles: None,
                    budgets: None,
                    tenancy: None,
                },
                Mutation::ConfigureNode {
                    node: node(3),
                    name: None,
                    roles: None,
                    budgets: None,
                    tenancy: None,
                },
            ),
            (
                Mutation::RemoveNode {
                    node: node(1),
                    force: false,
                },
                Mutation::RemoveNode {
                    node: node(4),
                    force: false,
                },
            ),
        ];
        for (first, replay) in &pairs {
            assert_eq!(print(first, Some(3)), print(replay, Some(3)));
            assert_ne!(print(first, Some(3)), print(replay, Some(4)));
        }
        assert_ne!(
            print(&rotation(1, "mesh-a", true), Some(3)),
            print(&rotation(1, "mesh-b", true), Some(3))
        );
        assert_ne!(
            print(
                &Mutation::RemoveNode {
                    node: node(1),
                    force: false
                },
                Some(3)
            ),
            print(
                &Mutation::RemoveNode {
                    node: node(1),
                    force: true
                },
                Some(3)
            )
        );
        assert_ne!(
            print(
                &Mutation::RemoveNode {
                    node: node(1),
                    force: false
                },
                Some(3)
            ),
            print(
                &Mutation::RemoveNode {
                    node: NodeActor {
                        node_id: Uuid::from_u128(9),
                        incarnation: 1,
                    },
                    force: false
                },
                Some(3)
            )
        );
    }

    /// The legacy candidate is exactly what daemons before `client_intent` stored for the
    /// node routes, follows the snapshot as it did then, and is absent for every route whose
    /// fingerprint did not change.
    #[test]
    fn legacy_fingerprint_is_the_earlier_definition_for_node_routes_only() {
        let earlier = |mutation: &Mutation, version: Option<u64>| {
            Fingerprint::of(&serde_json::to_vec(&(version, mutation)).expect("canonical"))
        };
        let edit = |incarnation| Mutation::EditNode {
            node_id: Uuid::from_u128(7),
            incarnation,
            name: "edge".to_owned(),
        };
        let configure = |incarnation| Mutation::ConfigureNode {
            node: node(incarnation),
            name: Some("edge".to_owned()),
            roles: None,
            budgets: None,
            tenancy: None,
        };
        let remove = |incarnation| Mutation::RemoveNode {
            node: node(incarnation),
            force: false,
        };
        let pairs = [
            (edit(1), edit(2)),
            (configure(1), configure(2)),
            (remove(1), remove(2)),
            (rotation(1, "mesh-a", true), rotation(1, "mesh-a", false)),
        ];
        for (first, replay) in &pairs {
            let legacy = legacy_fingerprint(first, Some(3)).expect("legacy");
            assert_eq!(legacy, Some(earlier(first, Some(3))));
            assert_ne!(legacy, Some(print(first, Some(3))));
            assert_ne!(legacy_fingerprint(replay, Some(3)).expect("legacy"), legacy);
            assert_eq!(print(first, Some(3)), print(replay, Some(3)));
        }
        let unchanged = Mutation::EditInstallation {
            name: "Canaveral".to_owned(),
        };
        assert_eq!(
            legacy_fingerprint(&unchanged, Some(3)).expect("legacy"),
            None
        );
        assert_eq!(print(&unchanged, Some(3)), earlier(&unchanged, Some(3)));
    }
}
