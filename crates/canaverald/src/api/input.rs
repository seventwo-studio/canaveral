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
    ttl_seconds: Option<u32>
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
    ttl_seconds: Option<u32>,
    note: Option<String>
});
input!(FirstOwnerSetupPut {
    id: Uuid,
    token: String,
    ttl_seconds: Option<u32>,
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
input!(EphemeralRenew {
    ttl_seconds: u32,
    generation: u64
});
input!(EphemeralGeneration { generation: u64 });
input!(EphemeralSubmit {
    kind: EphemeralKind,
    image: String,
    image_source: ImageSource,
    architecture: String,
    workload_kind: WorkloadKind,
    resources: Resources,
    duration_seconds: u32,
    access: std::collections::BTreeSet<NetworkAccess>,
    priority: u8,
    preemptible: bool,
    queue_ttl_seconds: Option<u32>,
});
input!(VolumeGrow { size_bytes: u64 });
input!(VolumeRecoveryInput {
    copy_id: Uuid,
    epoch: u64
});
input!(PermanentWrite { spec: serde_json::Value, manager: Option<PermanentManager> });
input!(PermanentManagementPut {
    manager: PermanentManager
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
            expires_at: 0,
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
        Mutation::VerifyHostname { route, .. } => serde_json::to_vec(&(version, route)),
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

pub(crate) fn timed(seconds: Option<u32>, mutation: Mutation) -> Mutation {
    Mutation::RelativeTime {
        seconds,
        mutation: Box::new(mutation),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IngressAddressInput {
    addresses: Vec<std::net::IpAddr>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IngressDelegationInput {
    ranges: Vec<IngressPortRange>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IngressPermissionInput {
    allowed: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct IngressPublishInput {
    binds: Vec<IngressBind>,
    route_generation: Version,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct HostnameClaimInput {
    route_generation: Version,
    nodes: Vec<Uuid>,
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
        (HostnameLimits, &Method::PUT) => Mutation::SetHostnameLimits {
            limits: body(request).await?,
        },
        (SharedWebListeners, &Method::PUT) => {
            let mut listeners: canaveral_domain::SharedWebListeners = body(request).await?;
            listeners.addresses.sort_unstable();
            listeners.ports.sort_unstable();
            Mutation::SetSharedWebListeners {
                node_id: required(ids.node_id)?,
                listeners,
            }
        }
        (Hostname, &Method::PUT) => {
            let mut input: HostnameClaimInput = body(request).await?;
            input.nodes.sort_unstable();
            Mutation::ClaimHostname {
                route: Endpoint::PermanentItem(PermanentKind::Route).object(&ids)?,
                route_generation: input.route_generation,
                nodes: input.nodes,
            }
        }
        (Hostname, &Method::DELETE) => Mutation::WithdrawHostname {
            route: Endpoint::PermanentItem(PermanentKind::Route).object(&ids)?,
        },
        (IngressLimits, &Method::PUT) => Mutation::SetIngressLimits {
            limits: body(request).await?,
        },
        (IngressAddresses, &Method::PUT) => {
            let mut input: IngressAddressInput = body(request).await?;
            input.addresses.sort_unstable();
            Mutation::SetIngressAddresses {
                node_id: required(ids.node_id)?,
                addresses: input.addresses,
            }
        }
        (IngressDelegation, &Method::PUT) => {
            let mut input: IngressDelegationInput = body(request).await?;
            input.ranges.sort_unstable();
            Mutation::SetIngressDelegation {
                project: ids.project()?,
                ranges: input.ranges,
            }
        }
        (IngressPermission, &Method::PUT) => {
            let input: IngressPermissionInput = body(request).await?;
            Mutation::SetIngressPermission {
                member: Endpoint::ProjectMember.object(&ids)?,
                allowed: input.allowed,
            }
        }
        (IngressPublication, &Method::PUT) => {
            let mut input: IngressPublishInput = body(request).await?;
            input.binds.sort_by_key(|bind| bind.node_id);
            for bind in &mut input.binds {
                bind.addresses.sort_unstable();
            }
            Mutation::PublishIngress {
                route: Endpoint::PermanentItem(PermanentKind::Route).object(&ids)?,
                binds: input.binds,
                route_generation: input.route_generation,
            }
        }
        (IngressPublication, &Method::DELETE) => Mutation::WithdrawIngress {
            route: Endpoint::PermanentItem(PermanentKind::Route).object(&ids)?,
        },
        (ClearVolumeHold, &Method::PUT) | (DiscardVolumeCopy, &Method::PUT) => {
            let input: VolumeRecoveryInput = body(request).await?;
            let object = endpoint.object(&ids)?;
            if matches!(endpoint, ClearVolumeHold) {
                Mutation::ClearVolumeHold {
                    object,
                    copy_id: input.copy_id,
                    epoch: input.epoch,
                }
            } else {
                Mutation::DiscardVolumeCopy {
                    object,
                    copy_id: input.copy_id,
                    epoch: input.epoch,
                }
            }
        }
        (Volume, &Method::PUT) => Mutation::CreateVolume {
            object: endpoint.object(&ids)?,
            spec: body::<VolumeSpec>(request).await?,
        },
        (Volume, &Method::PATCH) => Mutation::GrowVolume {
            object: endpoint.object(&ids)?,
            size_bytes: body::<VolumeGrow>(request).await?.size_bytes,
        },
        (Volume, &Method::DELETE) => Mutation::DeleteVolume {
            object: endpoint.object(&ids)?,
        },
        (PermanentItem(_), &Method::PUT) => {
            let input: PermanentWrite = body(request).await?;
            Mutation::CreatePermanent {
                object: endpoint.object(&ids)?,
                spec: Box::new(PermanentSpec::decode_write(input.spec)?),
                manager: input.manager.unwrap_or_default(),
            }
        }
        (PermanentItem(_), &Method::PATCH) => {
            let input: PermanentWrite = body(request).await?;
            Mutation::EditPermanent {
                object: endpoint.object(&ids)?,
                patch: input.spec,
                manager: input.manager.unwrap_or_default(),
            }
        }
        (PermanentItem(_), &Method::DELETE) => Mutation::DeletePermanent {
            object: endpoint.object(&ids)?,
        },
        (PermanentManagement(_), &Method::PUT) => Mutation::ManagePermanent {
            object: endpoint.object(&ids)?,
            manager: body::<PermanentManagementPut>(request).await?.manager,
        },
        (Logout, &Method::DELETE) => Mutation::SignOut,
        (EphemeralRequest, &Method::PUT) => {
            let input: EphemeralSubmit = body(request).await?;
            timed(
                input.queue_ttl_seconds,
                Mutation::SubmitEphemeral {
                    project: ids.project()?,
                    request_id: required(ids.request_id)?,
                    spec: EphemeralSpec {
                        kind: input.kind,
                        image: input.image,
                        image_source: input.image_source,
                        architecture: input.architecture,
                        workload_kind: input.workload_kind,
                        resources: input.resources,
                        duration_seconds: input.duration_seconds,
                        access: input.access,
                        priority: input.priority,
                        preemptible: input.preemptible,
                        queue_deadline: 0,
                    },
                },
            )
        }
        (CancelEphemeral, &Method::PUT) => Mutation::CancelEphemeral {
            project: ids.project()?,
            request_id: required(ids.request_id)?,
            generation: body::<EphemeralGeneration>(request).await?.generation,
        },
        (RenewEphemeral, &Method::PUT) => {
            let input: EphemeralRenew = body(request).await?;
            timed(
                Some(input.ttl_seconds),
                Mutation::RenewEphemeral {
                    project: ids.project()?,
                    request_id: required(ids.request_id)?,
                    generation: input.generation,
                    deadline: 0,
                },
            )
        }
        (ReleaseEphemeral, &Method::PUT) => Mutation::ReleaseEphemeral {
            project: ids.project()?,
            request_id: required(ids.request_id)?,
            generation: body::<EphemeralGeneration>(request).await?.generation,
        },
        (OrganisationEphemeralCeiling, &Method::PUT) => Mutation::SetEphemeralCeiling {
            organisation_id: ids.organisation()?,
            policy: body(request).await?,
        },
        (OrganisationEphemeralPolicy, &Method::PUT) => Mutation::SetEphemeralPolicy {
            scope: EphemeralScope::Organisation {
                organisation_id: ids.organisation()?,
            },
            policy: body(request).await?,
        },
        (ProjectEphemeralPolicy, &Method::PUT) => Mutation::SetEphemeralPolicy {
            scope: EphemeralScope::Project {
                project: ids.project()?,
            },
            policy: body(request).await?,
        },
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
            let duration = setup.as_ref().map(|grant| grant.ttl_seconds);
            let mutation = Mutation::CreateOrganisation {
                organisation_id: ids.organisation()?,
                name: name(value)?,
                first_owner_id,
                setup: setup.map(Grant::prepare).transpose()?,
            };
            match duration {
                Some(seconds) => timed(seconds, mutation),
                None => mutation,
            }
        }
        (Organisation, &Method::PATCH) => Mutation::EditOrganisation {
            organisation_id: ids.organisation()?,
            state: body::<StatePatch>(request).await?.state,
        },
        (OrganisationMember, &Method::PUT) => {
            let OrgMemberPut { role, setup } = body(request).await?;
            timed(
                setup.ttl_seconds,
                Mutation::CreateOrganisationMember {
                    organisation_id: ids.organisation()?,
                    member_id: required(ids.organisation_member_id)?,
                    role,
                    setup: setup.prepare()?,
                },
            )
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
                ttl_seconds,
                note,
            } = body(request).await?;
            if let Some(note) = note.as_deref() {
                validate_setup_note(note)?;
            }
            let setup = Grant {
                id: required(ids.setup_id)?,
                token,
                ttl_seconds,
            }
            .prepare()?;
            timed(
                ttl_seconds,
                Mutation::IssueSetup {
                    organisation_id: ids.organisation()?,
                    member_id,
                    setup,
                    note,
                },
            )
        }
        (FirstOwnerSetup, &Method::PUT) => {
            let FirstOwnerSetupPut {
                id,
                token,
                ttl_seconds,
                note,
            } = body(request).await?;
            if let Some(note) = note.as_deref() {
                validate_setup_note(note)?;
            }
            timed(
                ttl_seconds,
                Mutation::IssueFirstOwnerSetup {
                    organisation_id: ids.organisation()?,
                    setup: Grant {
                        id,
                        token,
                        ttl_seconds,
                    }
                    .prepare()?,
                    note,
                },
            )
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
