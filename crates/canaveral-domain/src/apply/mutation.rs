use super::*;

mod cluster;
pub(super) use cluster::{
    cluster_guard, current_node, ephemeral_assign, ephemeral_unassign, node_defaults, node_ledger,
    write_ledger,
};

pub(super) struct Access {
    pub action: Action,
    pub target: Target,
    pub method: Option<&'static str>,
    pub path: String,
}

pub(super) struct Plan {
    pub outcome: Applied,
    pub writes: Vec<(RecordKey, Record)>,
    pub events: Vec<(Subject, Change)>,
}

impl Plan {
    pub fn new(outcome: Applied) -> Self {
        Self {
            outcome,
            writes: Vec::new(),
            events: Vec::new(),
        }
    }

    pub(super) fn get(
        &self,
        reader: &impl Reader,
        key: &RecordKey,
    ) -> StorageResult<Option<Record>> {
        match self
            .writes
            .iter()
            .rev()
            .find(|(candidate, _)| candidate == key)
        {
            Some((_, Record::Pruned)) => Ok(None),
            Some((_, row)) => Ok(Some(row.clone())),
            None => reader.get(key),
        }
    }

    pub(super) fn put(&mut self, key: RecordKey, row: Record) {
        self.writes.push((key, row));
    }

    pub(super) fn upsert(&mut self, subject: Subject, value: Resource) {
        self.put(RecordKey::Subject(subject), Record::Resource(value.clone()));
        if !matches!(subject, Subject::Account(_)) {
            self.events
                .push((subject, Change::Upsert { resource: value }));
        }
    }

    fn returning(subject: Subject, value: Resource) -> Self {
        let mut plan = Self::new(Applied::Resource(value.clone()));
        plan.upsert(subject, value);
        plan
    }

    pub(super) fn delete(&mut self, object: Object, version: Version) -> Decision<()> {
        let subject = Subject::Object(object);
        self.put(RecordKey::Subject(subject), Record::Tombstone);
        let version = version.checked_add(1).ok_or(StoreError::Corrupt)?;
        self.events.push((subject, Change::Delete { version }));
        Ok(())
    }
}

pub(super) fn mutation_access(mutation: &Mutation) -> Decision<Access> {
    use crate::routes::*;
    use Mutation::*;
    let (route, target, ids): (HttpRoute, Target, &[Uuid]) = match *mutation {
        IssueIngressProjection { .. } => {
            return Ok(Access {
                action: Action::Internal,
                target: Target::Public,
                method: None,
                path: String::new(),
            })
        }
        SetHostnameLimits { .. } => (SET_HOSTNAME_LIMITS, Target::Installation, &[]),
        SetSharedWebListeners { ref node_id, .. } => (
            SET_SHARED_WEB_LISTENERS,
            Target::Installation,
            std::slice::from_ref(node_id),
        ),
        ClaimHostname { route, .. } => return ingress::route_access(route, CLAIM_HOSTNAME),
        VerifyHostname { route, .. } => return ingress::route_access(route, VERIFY_HOSTNAME),
        WithdrawHostname { route } => return ingress::route_access(route, WITHDRAW_HOSTNAME),
        AuthorizeHostnameServing { route, .. } => {
            return permanent::internal_path(route, "hostname-serving")
        }
        ObserveHostnameNode { route, .. } => {
            return permanent::internal_path(route, "hostname-observe")
        }
        CheckHostnameWrappingKey { .. } | UpdateHostnameAcmeAccount { .. } => {
            return Ok(Access {
                action: Action::Internal,
                target: Target::Public,
                method: None,
                path: String::new(),
            });
        }
        RefreshHostnameProof { .. } | BeginHostnameOrder { .. } | UpdateHostnameOrder { .. } => {
            // Claim generations and order revisions guard these internal
            // commands. The controller polls without public operation receipts.
            return Ok(Access {
                action: Action::Internal,
                target: Target::Public,
                method: None,
                path: String::new(),
            });
        }
        FinishHostnameOrder { route, .. } => {
            return permanent::internal_path(route, "hostname-finish-order")
        }
        SetIngressLimits { .. } => (SET_INGRESS_LIMITS, Target::Installation, &[]),
        SetIngressAddresses { ref node_id, .. } => {
            (SET_INGRESS_ADDRESSES, Target::Installation, &[*node_id])
        }
        SetIngressDelegation { project, .. } => (
            SET_INGRESS_DELEGATION,
            Target::Installation,
            &[project.organisation_id, project.project_id],
        ),
        SetIngressPermission { member, .. } => return ingress::member_access(member),
        PublishIngress { route, .. } => return ingress::route_access(route, PUBLISH_INGRESS),
        WithdrawIngress { route } => return ingress::route_access(route, WITHDRAW_INGRESS),
        ConfirmIngressWithdrawal { route, .. } => {
            return permanent::internal_path(route, "ingress-withdrawn")
        }
        RemotePlacement { .. } => {
            return Ok(Access {
                action: Action::Internal,
                target: Target::Public,
                method: None,
                path: String::new(),
            })
        }
        CreateVolume { object, .. } => return storage::access(object, CREATE_VOLUME, true),
        GrowVolume { object, .. } => return storage::access(object, GROW_VOLUME, false),
        DeleteVolume { object } => return storage::access(object, DELETE_VOLUME, false),
        AllocateVolume { object, .. } => return storage::internal_access(object, "allocate"),
        ReportVolume { object, .. } => return storage::internal_access(object, "report"),
        BeginVolumeOperation { object, .. } => return storage::internal_access(object, "dispatch"),
        ClearVolumeHold { object, .. } => return storage::access(object, CLEAR_VOLUME_HOLD, false),
        DiscardVolumeCopy { object, .. } => {
            return storage::access(object, DISCARD_VOLUME_COPY, false)
        }
        GrantVolumeAttachments { work } => {
            return permanent::internal_path(work.object, "grant-volumes")
        }
        RefreshPermanentVolumes { object, .. } => {
            return permanent::internal_path(object, "volume-status")
        }
        CreatePermanent { object, .. } => {
            return permanent::path(object, "PUT", Action::WritePermanent)
        }
        EditPermanent { object, .. } => {
            return permanent::path(object, "PATCH", Action::WritePermanent)
        }
        DeletePermanent { object } => {
            return permanent::path(object, "DELETE", Action::WritePermanent)
        }
        ManagePermanent { object, .. } => {
            return permanent::path(object, "PUT", Action::ManagePermanent)
        }
        PermitPermanentReport { object, .. } => return permanent::internal_path(object, "permit"),
        ReportPermanent { object, .. } => return permanent::internal_path(object, "report"),
        SetPermanentProtection { object, .. } => {
            return permanent::internal_path(object, "protection")
        }
        ReportServiceProbe { work, .. } => return permanent::internal_path(work.object, "probe"),
        RefreshServiceReadiness { work } => {
            return permanent::internal_path(work.object, "readiness")
        }
        UpdatePermanentRun { work, .. } => {
            return permanent::internal_path(work.object, "execution")
        }
        FencePermanentExecution { object, .. } => return permanent::internal_path(object, "fence"),
        FinishServiceScaleDown { object, .. } => {
            return permanent::internal_path(object, "finish-scale-down")
        }
        ConfirmPermanentRemoval { object } => {
            return permanent::internal_path(object, "confirm-removal")
        }
        Initialise { .. }
        | RefreshOperatorSetup { .. }
        | AdmitProtectedExecution { .. }
        | RenewProtectedExecution { .. }
        | RetireProtectedExecution { .. } => {
            return Ok(Access {
                action: Action::Internal,
                target: Target::Public,
                method: None,
                path: String::new(),
            });
        }
        ObserveHost { .. } | ReportInventory { .. } | ConfirmControlSet { .. } => {
            return Ok(Access {
                action: Action::Internal,
                target: Target::Public,
                method: None,
                path: String::new(),
            })
        }
        EnrolNode { node_id, .. } => return Ok(cluster::internal_access("enrol", node_id)),
        ActivateNode { node, .. } => return Ok(cluster::internal_access("activate", node.node_id)),
        PublishControlCa { node, .. } => {
            return Ok(cluster::internal_access("publish-control-ca", node.node_id))
        }
        AssignPermanent { object, .. } => return permanent::internal_path(object, "assign"),
        Assign { .. } | Unassign { .. } => {
            return Ok(cluster::internal_access("scheduler", Uuid::nil()))
        }
        SetPlacementHold { node, .. } => {
            return Ok(cluster::internal_access("placement-hold", node.node_id))
        }
        ReplaceNodeEnrolmentKey { node, .. } => {
            return Ok(cluster::internal_access(
                "replace-node-enrolment-key",
                node.node_id,
            ))
        }
        ConfigureNode { node, .. } => (
            EDIT_NODE,
            Target::Object(obj(Collection::Nodes, node.node_id)),
            &[node.node_id],
        ),
        RemoveNode { node, .. } => (DELETE_NODE, Target::Installation, &[node.node_id]),
        RotateNodeIdentity { node, .. } => {
            (ROTATE_NODE_IDENTITY, Target::Installation, &[node.node_id])
        }
        SetNodeDefaults { .. } => (SET_NODE_DEFAULTS, Target::Installation, &[]),
        CreateJoinToken { id, .. } => (CREATE_JOIN_TOKEN, Target::Installation, &[id]),
        RevokeJoinToken { id } => (REVOKE_JOIN_TOKEN, Target::Installation, &[id]),
        EditInstallation { .. } => (EDIT_INSTALLATION, Target::Installation, &[]),
        EditNode { node_id, .. } => (
            EDIT_NODE,
            Target::Object(obj(Collection::Nodes, node_id)),
            &[node_id],
        ),
        RelativeTime {
            mutation: ref inner,
            ..
        } if matches!(
            **inner,
            CreateOrganisation { setup: Some(_), .. }
                | CreateOrganisationMember { .. }
                | IssueSetup { .. }
                | IssueFirstOwnerSetup { .. }
                | SignIn { .. }
                | SubmitEphemeral { .. }
                | RenewEphemeral { .. }
        ) =>
        {
            return mutation_access(inner)
        }
        RelativeTime { .. } => return Err(ErrorCode::InvalidRequest.into()),
        AdvanceClock { .. } => return Err(StoreError::Corrupt.into()),
        SetEphemeralCeiling {
            organisation_id, ..
        } => (
            SET_ORG_EPHEMERAL_CEILING,
            Target::Organisation(organisation_id),
            &[organisation_id],
        ),
        SetEphemeralPolicy { scope, .. } => match scope {
            EphemeralScope::Organisation { organisation_id } => (
                SET_ORG_EPHEMERAL_POLICY,
                Target::Organisation(organisation_id),
                &[organisation_id],
            ),
            EphemeralScope::Project { project } => (
                SET_PROJECT_EPHEMERAL_POLICY,
                Target::Project(project),
                &[project.organisation_id, project.project_id],
            ),
        },
        SubmitEphemeral {
            project,
            request_id,
            ..
        } => (
            SUBMIT_EPHEMERAL,
            Target::Project(project),
            &[project.organisation_id, project.project_id, request_id],
        ),
        CancelEphemeral {
            project,
            request_id,
            ..
        } => (
            CANCEL_EPHEMERAL,
            Target::Project(project),
            &[project.organisation_id, project.project_id, request_id],
        ),
        RenewEphemeral {
            project,
            request_id,
            ..
        } => (
            RENEW_EPHEMERAL,
            Target::Project(project),
            &[project.organisation_id, project.project_id, request_id],
        ),
        ReleaseEphemeral {
            project,
            request_id,
            ..
        } => (
            RELEASE_EPHEMERAL,
            Target::Project(project),
            &[project.organisation_id, project.project_id, request_id],
        ),
        IssueLeaseKey { scope, .. } => (
            ISSUE_LEASE_KEY,
            Target::Project(scope.project),
            &[
                scope.project.organisation_id,
                scope.project.project_id,
                scope.request_id,
                scope.lease_id,
            ],
        ),
        AdmitEphemeral { .. }
        | ReadyEphemeral { .. }
        | ExpireEphemeral { .. }
        | NoticeEphemeralPreemption { .. }
        | CancelEphemeralPreemption { .. }
        | FinishEphemeralPreemption { .. }
        | FailEphemeral { .. }
        | DestroyEphemeral { .. } => return Ok(cluster::internal_access("ephemeral", Uuid::nil())),
        CreateOrganisation {
            organisation_id, ..
        } => (
            CREATE_ORGANISATION,
            Target::Installation,
            &[organisation_id],
        ),
        EditOrganisation {
            organisation_id, ..
        } => (
            EDIT_ORGANISATION,
            Target::Object(obj(Collection::Organisations, organisation_id)),
            &[organisation_id],
        ),
        CreateOrganisationMember {
            organisation_id,
            member_id,
            ..
        } => (
            CREATE_ORGANISATION_MEMBER,
            Target::Organisation(organisation_id),
            &[organisation_id, member_id],
        ),
        EditOrganisationMember {
            organisation_id,
            member_id,
            ..
        } => (
            EDIT_ORGANISATION_MEMBER,
            Target::Object(obj(
                Collection::OrganisationMembers { organisation_id },
                member_id,
            )),
            &[organisation_id, member_id],
        ),
        IssueSetup {
            organisation_id,
            member_id,
            ref setup,
            ..
        } => (
            ISSUE_SETUP_CREDENTIAL,
            Target::Object(obj(
                Collection::OrganisationMembers { organisation_id },
                member_id,
            )),
            &[organisation_id, setup.id],
        ),
        IssueFirstOwnerSetup {
            organisation_id, ..
        } => (
            ISSUE_FIRST_OWNER_SETUP,
            Target::Organisation(organisation_id),
            &[organisation_id],
        ),
        CreateProject { project, .. } => (
            CREATE_PROJECT,
            Target::Organisation(project.organisation_id),
            &[project.organisation_id, project.project_id],
        ),
        EditProject { project, .. } => (
            EDIT_PROJECT,
            Target::Object(project_object(project)),
            &[project.organisation_id, project.project_id],
        ),
        CreateProjectMember {
            project, member_id, ..
        } => (
            CREATE_PROJECT_MEMBER,
            Target::Project(project),
            &[project.organisation_id, project.project_id, member_id],
        ),
        EditProjectMember {
            project, member_id, ..
        } => (
            EDIT_PROJECT_MEMBER,
            Target::Object(obj(Collection::ProjectMembers { project }, member_id)),
            &[project.organisation_id, project.project_id, member_id],
        ),
        CreateProjectKey {
            project, key_id, ..
        } => (
            CREATE_PROJECT_KEY,
            Target::Project(project),
            &[project.organisation_id, project.project_id, key_id],
        ),
        Delete { object } => {
            let (route, ids): (HttpRoute, &[Uuid]) = match object.collection {
                Collection::Projects { organisation_id } => {
                    (DELETE_PROJECT, &[organisation_id, object.id])
                }
                Collection::OrganisationMembers { organisation_id } => {
                    (DELETE_ORGANISATION_MEMBER, &[organisation_id, object.id])
                }
                Collection::ProjectMembers { project } => (
                    DELETE_PROJECT_MEMBER,
                    &[project.organisation_id, project.project_id, object.id],
                ),
                Collection::ProjectKeys { project } => (
                    DELETE_PROJECT_KEY,
                    &[project.organisation_id, project.project_id, object.id],
                ),
                _ => return Err(ErrorCode::NotFound.into()),
            };
            return Ok(Access {
                action: route.action(),
                target: Target::Object(object),
                method: Some(route.method),
                path: route.path(ids),
            });
        }
        EditMe { .. } => (EDIT_ME, Target::Public, &[]),
        RedeemSetup { .. } | AcceptSetup { .. } => (REDEEM_SETUP, Target::Public, &[]),
        SignIn { session_id, .. } => (SIGN_IN, Target::Public, &[session_id]),
        SignOut => (SIGN_OUT, Target::Public, &[]),
    };
    let action = if route == SIGN_IN {
        Action::Internal
    } else {
        route.action()
    };
    Ok(Access {
        action,
        target,
        method: Some(route.method),
        path: route.path(ids),
    })
}

pub(super) fn prepare(
    reader: &impl Reader,
    identity: Identity,
    command: &CommandV2,
) -> Decision<Plan> {
    let at = command.at;
    let version = command.if_match;
    match &command.mutation {
        Mutation::SetHostnameLimits { .. }
        | Mutation::SetSharedWebListeners { .. }
        | Mutation::ClaimHostname { .. }
        | Mutation::VerifyHostname { .. }
        | Mutation::RefreshHostnameProof { .. }
        | Mutation::WithdrawHostname { .. }
        | Mutation::AuthorizeHostnameServing { .. }
        | Mutation::ObserveHostnameNode { .. }
        | Mutation::CheckHostnameWrappingKey { .. }
        | Mutation::UpdateHostnameAcmeAccount { .. }
        | Mutation::BeginHostnameOrder { .. }
        | Mutation::UpdateHostnameOrder { .. }
        | Mutation::FinishHostnameOrder { .. } => hostname::prepare(reader, identity, command),
        Mutation::IssueIngressProjection { .. }
        | Mutation::SetIngressLimits { .. }
        | Mutation::SetIngressAddresses { .. }
        | Mutation::SetIngressDelegation { .. }
        | Mutation::SetIngressPermission { .. }
        | Mutation::PublishIngress { .. }
        | Mutation::WithdrawIngress { .. }
        | Mutation::ConfirmIngressWithdrawal { .. } => ingress::prepare(reader, identity, command),
        Mutation::RemotePlacement {
            controller,
            time,
            action,
        } => remote_service::prepare(reader, identity, command, *controller, *time, action),
        Mutation::CreateVolume { .. }
        | Mutation::GrowVolume { .. }
        | Mutation::DeleteVolume { .. }
        | Mutation::AllocateVolume { .. }
        | Mutation::BeginVolumeOperation { .. }
        | Mutation::ReportVolume { .. }
        | Mutation::ClearVolumeHold { .. }
        | Mutation::DiscardVolumeCopy { .. }
        | Mutation::GrantVolumeAttachments { .. }
        | Mutation::RefreshPermanentVolumes { .. } => storage::prepare(reader, identity, command),
        Mutation::CreatePermanent { .. }
        | Mutation::EditPermanent { .. }
        | Mutation::DeletePermanent { .. }
        | Mutation::ManagePermanent { .. }
        | Mutation::PermitPermanentReport { .. }
        | Mutation::ReportPermanent { .. }
        | Mutation::SetPermanentProtection { .. }
        | Mutation::ReportServiceProbe { .. }
        | Mutation::RefreshServiceReadiness { .. }
        | Mutation::UpdatePermanentRun { .. }
        | Mutation::FencePermanentExecution { .. }
        | Mutation::FinishServiceScaleDown { .. }
        | Mutation::ConfirmPermanentRemoval { .. } => permanent::prepare(reader, identity, command),
        Mutation::AdmitProtectedExecution { admission } => {
            crate::lease::check_admission(reader, admission)?.map_err(|reason| match reason {
                LeaseRefusal::SharedContainerHost => ErrorCode::NoEligibleNode,
                _ => ErrorCode::InvalidRequest,
            })?;
            let id = admission.execution.execution_generation;
            let mut plan = Plan::new(Applied::Empty);
            let permit = RecordKey::LeasePermit(admission.permit_id);
            match crate::lease::lease_ledger(reader, id)? {
                Some(current) if !current.retired && current.admission == *admission => {}
                Some(_) => return Err(ErrorCode::AlreadyExists.into()),
                None if reader.get(&permit)?.is_none() => {
                    plan.put(permit, Record::LeaseExecution(id));
                    plan.put(
                        RecordKey::LeaseAdmission(id),
                        Record::LeaseLedger(Box::new(LeaseLedger {
                            admission: *admission,
                            retired: false,
                            last: None,
                        })),
                    );
                }
                None => return Err(ErrorCode::AlreadyExists.into()),
            }
            Ok(plan)
        }
        Mutation::RenewProtectedExecution {
            renewal,
            committing_term,
        } => {
            check_lease_renewal(reader, renewal)?.map_err(|_| ErrorCode::InvalidRequest)?;
            let id = renewal.execution.execution_generation;
            let ledger = crate::lease::lease_ledger(reader, id)?.ok_or(StoreError::Corrupt)?;
            let mut plan = Plan::new(Applied::Empty);
            plan.put(
                RecordKey::LeaseAdmission(id),
                Record::LeaseLedger(Box::new(ledger.record(renewal, *committing_term)??)),
            );
            let node = renewal.execution.node;
            let contact = crate::host_contact::observe(reader, node, None)??;
            plan.put(
                RecordKey::HostContact(node.node_id),
                Record::HostContact(contact),
            );
            Ok(plan)
        }
        Mutation::RetireProtectedExecution {
            execution_generation,
        } => {
            let id = *execution_generation;
            let mut ledger = crate::lease::lease_ledger(reader, id)?.ok_or(ErrorCode::NotFound)?;
            let mut plan = Plan::new(Applied::Empty);
            if !ledger.retired {
                ledger.retired = true;
                plan.put(
                    RecordKey::LeaseAdmission(id),
                    Record::LeaseLedger(Box::new(ledger)),
                );
            }
            Ok(plan)
        }
        Mutation::RelativeTime { .. } | Mutation::AdvanceClock { .. } => {
            Err(StoreError::Corrupt.into())
        }
        Mutation::Initialise {
            installation_id,
            node_id,
            installation_name,
            node_name,
            inventory,
            operator_setup,
        } => {
            if resource(reader, Subject::Installation)?.is_some() {
                return Ok(Plan::new(Applied::Empty));
            }
            name(installation_name)?;
            name(node_name)?;
            expiry(at, operator_setup.expires_at, MAX_SETUP_LIFETIME)?;
            let mut plan = Plan::new(Applied::Empty);
            plan.put(
                RecordKey::Maintenance,
                Record::Maintenance(Maintenance {
                    at,
                    ..maintenance::clock(reader)?
                }),
            );
            plan.upsert(
                Subject::Installation,
                Resource::Installation(Installation {
                    id: *installation_id,
                    name: installation_name.clone(),
                    created_at: at,
                    version: 1,
                }),
            );
            let node = obj(Collection::Nodes, *node_id);
            let resource = Resource::Node(Node {
                id: *node_id,
                name: node_name.clone(),
                created_at: at,
                version: 1,
                inventory: inventory.clone(),
                cluster: Box::new(NodeCluster {
                    joined_at: at,
                    updated_at: at,
                    ..NodeCluster::default()
                }),
            });
            plan.outcome = Applied::Resource(resource.clone());
            plan.upsert(Subject::Object(node), resource);
            put_bootstrap_setup(&mut plan, operator_setup);
            Ok(plan)
        }
        Mutation::RefreshOperatorSetup { setup } => {
            if !matches!(
                reader.get(&RecordKey::BootstrapSetup)?,
                Some(Record::PendingSetup(_))
            ) {
                return Err(ErrorCode::Forbidden.into());
            }
            expiry(at, setup.expires_at, MAX_SETUP_LIFETIME)?;
            if reader.get(&RecordKey::Setup(setup.verifier))?.is_some() {
                return Err(ErrorCode::AlreadyExists.into());
            }
            let mut plan = Plan::new(Applied::Empty);
            put_bootstrap_setup(&mut plan, setup);
            Ok(plan)
        }
        Mutation::EditInstallation { name: new_name } => {
            name(new_name)?;
            let Some(Resource::Installation(mut value)) = resource(reader, Subject::Installation)?
            else {
                return Err(ErrorCode::NotFound.into());
            };
            expect_version(value.version, version)?;
            value.name.clone_from(new_name);
            Ok(Plan::returning(
                Subject::Installation,
                bumped(Resource::Installation(value))?,
            ))
        }
        Mutation::EditNode {
            node_id,
            incarnation,
            name: new_name,
        } => {
            name(new_name)?;
            let object = obj(Collection::Nodes, *node_id);
            let mut value = current_node(
                reader,
                NodeActor {
                    node_id: *node_id,
                    incarnation: *incarnation,
                },
            )?;
            expect_version(value.version, version)?;
            if value.cluster.state == NodeState::Removed {
                return Err(ErrorCode::NodeNotActive.into());
            }
            value.name.clone_from(new_name);
            value.cluster.updated_at = at;
            Ok(Plan::returning(
                Subject::Object(object),
                bumped(Resource::Node(value))?,
            ))
        }
        Mutation::CreateOrganisation {
            organisation_id,
            name: new_name,
            first_owner_id,
            setup,
        } => {
            name(new_name)?;
            let org = obj(Collection::Organisations, *organisation_id);
            free(reader, org)?;
            let mut plan = Plan::returning(
                Subject::Object(org),
                Resource::Organisation(Organisation {
                    id: *organisation_id,
                    name: new_name.clone(),
                    state: OrganisationState::Active,
                    created_at: at,
                    version: 1,
                    member_count: 1,
                    project_count: 0,
                    owner_setup: if setup.is_some() {
                        OwnerSetup::Pending
                    } else {
                        OwnerSetup::Complete
                    },
                }),
            );
            let mut member = new_org_member(
                *organisation_id,
                *first_owner_id,
                OrganisationRole::Owner,
                at,
            );
            let object = obj(
                Collection::OrganisationMembers {
                    organisation_id: *organisation_id,
                },
                *first_owner_id,
            );
            if let Some(setup) = setup {
                add_setup(
                    reader,
                    &mut plan,
                    object,
                    setup,
                    person(identity)?,
                    at,
                    None,
                )?;
            } else {
                link_membership(reader, &mut plan, object, &mut member, person(identity)?)?;
            }
            plan.upsert(
                Subject::Object(object),
                Resource::OrganisationMember(member),
            );
            Ok(plan)
        }
        Mutation::EditOrganisation {
            organisation_id,
            state,
        } => {
            let mut org = live_organisation(reader, *organisation_id)?;
            expect_version(org.version, version)?;
            if org.state == *state {
                return Ok(Plan::new(Applied::Resource(Resource::Organisation(org))));
            }
            org.state = *state;
            let subject = Subject::Object(obj(Collection::Organisations, org.id));
            let mut plan = Plan::returning(subject, bumped(Resource::Organisation(org))?);
            bump_access(
                reader,
                &mut plan,
                RecordKey::OrganisationRevision(*organisation_id),
            )?;
            Ok(plan)
        }
        Mutation::CreateOrganisationMember {
            organisation_id,
            member_id,
            role,
            setup,
        } => {
            let org = live_organisation(reader, *organisation_id)?;
            let object = obj(
                Collection::OrganisationMembers {
                    organisation_id: *organisation_id,
                },
                *member_id,
            );
            free(reader, object)?;
            let mut plan = Plan::returning(
                Subject::Object(object),
                Resource::OrganisationMember(new_org_member(
                    *organisation_id,
                    *member_id,
                    *role,
                    at,
                )),
            );
            add_setup(
                reader,
                &mut plan,
                object,
                setup,
                person(identity)?,
                at,
                None,
            )?;
            change_org_count(&mut plan, org, 1, 0)?;
            Ok(plan)
        }
        Mutation::EditOrganisationMember {
            organisation_id,
            member_id,
            role,
        } => {
            let object = obj(
                Collection::OrganisationMembers {
                    organisation_id: *organisation_id,
                },
                *member_id,
            );
            let Resource::OrganisationMember(mut member) = required(reader, object)? else {
                return Err(StoreError::Corrupt.into());
            };
            expect_version(member.version, version)?;
            if *role != OrganisationRole::Owner {
                other_org_owner(reader, object, &member)?;
            }
            let account = if member.role != *role {
                member.account_id
            } else {
                None
            };
            member.role = *role;
            let mut plan = Plan::returning(
                Subject::Object(object),
                bumped(Resource::OrganisationMember(member))?,
            );
            if let Some(account) = account {
                bump_access(
                    reader,
                    &mut plan,
                    RecordKey::OrganisationWatchRevision(*organisation_id, account),
                )?;
            }
            Ok(plan)
        }
        Mutation::IssueSetup {
            organisation_id,
            member_id,
            setup,
            note,
        } => {
            let object = obj(
                Collection::OrganisationMembers {
                    organisation_id: *organisation_id,
                },
                *member_id,
            );
            issue_setup(reader, identity, object, setup, note.as_deref(), at)
        }
        Mutation::IssueFirstOwnerSetup {
            organisation_id,
            setup,
            note,
        } => {
            let org = live_organisation(reader, *organisation_id)?;
            if org.owner_setup == OwnerSetup::Complete {
                return Err(ErrorCode::FirstOwnerSetupComplete.into());
            }
            // Until the first owner redeems, there is no active owner who
            // could add another seat or remove the initial one.
            let collection = Collection::OrganisationMembers {
                organisation_id: *organisation_id,
            };
            let members = reader.objects(collection, None, 2)?;
            let [(object, Record::Resource(Resource::OrganisationMember(member)))] =
                members.as_slice()
            else {
                return Err(StoreError::Corrupt.into());
            };
            if member.role != OrganisationRole::Owner || member.account_id.is_some() {
                return Err(StoreError::Corrupt.into());
            }
            issue_setup(reader, identity, *object, setup, note.as_deref(), at)
        }
        Mutation::CreateProject {
            project,
            name: new_name,
            first_owner_id,
        } => {
            name(new_name)?;
            let org = live_organisation(reader, project.organisation_id)?;
            let object = project_object(*project);
            free(reader, object)?;
            let Some(Resource::OrganisationMember(owner)) = grant(
                reader,
                RecordKey::OrganisationGrant(project.organisation_id, person(identity)?),
            )?
            else {
                return Err(StoreError::Corrupt.into());
            };
            let mut plan = Plan::returning(
                Subject::Object(object),
                Resource::Project(Project {
                    id: project.project_id,
                    project: *project,
                    name: new_name.clone(),
                    created_at: at,
                    version: 1,
                }),
            );
            let first_owner =
                new_project_member(*project, *first_owner_id, owner.id, ProjectRole::Owner, at);
            put_project_member(&mut plan, first_owner);
            change_org_count(&mut plan, org, 0, 1)?;
            Ok(plan)
        }
        Mutation::EditProject {
            project,
            name: new_name,
        } => {
            name(new_name)?;
            let object = project_object(*project);
            let Resource::Project(mut value) = required(reader, object)? else {
                return Err(StoreError::Corrupt.into());
            };
            expect_version(value.version, version)?;
            value.name.clone_from(new_name);
            Ok(Plan::returning(
                Subject::Object(object),
                bumped(Resource::Project(value))?,
            ))
        }
        Mutation::CreateProjectMember {
            project,
            member_id,
            organisation_member_id,
            role,
        } => {
            required(reader, project_object(*project))?;
            let membership = obj(
                Collection::OrganisationMembers {
                    organisation_id: project.organisation_id,
                },
                *organisation_member_id,
            );
            let Resource::OrganisationMember(OrganisationMember {
                account_id: Some(account),
                role: org_role,
                ..
            }) = required(reader, membership)?
            else {
                return Err(ErrorCode::NotFound.into());
            };
            let object = obj(Collection::ProjectMembers { project: *project }, *member_id);
            free(reader, object)?;
            if grant(
                reader,
                RecordKey::ProjectGrant(*project, *organisation_member_id),
            )?
            .is_some()
            {
                return Err(ErrorCode::AlreadyExists.into());
            }
            let value =
                new_project_member(*project, *member_id, *organisation_member_id, *role, at);
            let mut plan = Plan::new(Applied::Resource(Resource::ProjectMember(value.clone())));
            put_project_member(&mut plan, value);
            if org_role != OrganisationRole::Owner || *role == ProjectRole::Owner {
                bump_access(
                    reader,
                    &mut plan,
                    RecordKey::OrganisationWatchRevision(project.organisation_id, account),
                )?;
            }
            Ok(plan)
        }
        Mutation::EditProjectMember {
            project,
            member_id,
            role,
        } => {
            let object = obj(Collection::ProjectMembers { project: *project }, *member_id);
            let Resource::ProjectMember(mut value) = required(reader, object)? else {
                return Err(StoreError::Corrupt.into());
            };
            expect_version(value.version, version)?;
            if *role != ProjectRole::Owner {
                other_project_owner(reader, object, &value)?;
            }
            let changed = value.role != *role;
            let membership = value.organisation_member_id;
            value.role = *role;
            let mut plan = Plan::returning(
                Subject::Object(object),
                bumped(Resource::ProjectMember(value))?,
            );
            if *role == ProjectRole::Viewer {
                plan.put(RecordKey::IngressPermission(object), Record::Pruned);
            }
            if changed {
                touch_project_member(reader, &mut plan, *project, membership)?;
            }
            Ok(plan)
        }
        Mutation::CreateProjectKey {
            project,
            key_id,
            name: new_name,
            actions,
            verifier,
        } => {
            name(new_name)?;
            if actions.len() > 3
                || actions
                    .iter()
                    .enumerate()
                    .any(|(i, action)| actions[..i].contains(action))
            {
                return Err(ErrorCode::InvalidRequest.into());
            }
            required(reader, project_object(*project))?;
            let object = obj(Collection::ProjectKeys { project: *project }, *key_id);
            free(reader, object)?;
            let binding = RecordKey::ProjectKey(*verifier);
            if reader.get(&binding)?.is_some() {
                return Err(ErrorCode::AlreadyExists.into());
            }
            let mut plan = Plan::returning(
                Subject::Object(object),
                Resource::ProjectKey(ProjectKey {
                    id: *key_id,
                    project: *project,
                    name: new_name.clone(),
                    actions: actions.clone(),
                    created_at: at,
                    version: 1,
                }),
            );
            plan.put(binding, Record::Grant(object));
            Ok(plan)
        }
        Mutation::Delete { object } => delete(reader, *object, version),
        Mutation::EditMe { display_name } => {
            name(display_name)?;
            let account_id = person(identity)?;
            let subject = Subject::Account(account_id);
            let Some(Resource::Account(mut account)) = resource(reader, subject)? else {
                return Err(StoreError::Corrupt.into());
            };
            expect_version(account.version, version)?;
            let renamed = account.display_name != *display_name;
            account.display_name.clone_from(display_name);
            let mut plan = Plan::returning(subject, bumped(Resource::Account(account))?);
            if renamed {
                refresh_member_rows(reader, &mut plan, account_id)?;
            }
            Ok(plan)
        }
        Mutation::RedeemSetup {
            account_id,
            display_name,
            password,
        } => {
            let Identity::Setup {
                verifier,
                usable: true,
            } = identity
            else {
                return Err(StoreError::Corrupt.into());
            };
            redeem(
                reader,
                at,
                verifier,
                *account_id,
                Some((display_name, password)),
            )
        }
        Mutation::AcceptSetup { verifier } => {
            redeem(reader, at, *verifier, person(identity)?, None)
        }
        Mutation::SignIn {
            account_id,
            checked_version,
            session_id,
            verifier,
            expires_at,
        } => {
            expiry(at, *expires_at, MAX_SESSION_LIFETIME)?;
            let account = resource(reader, Subject::Account(*account_id))?;
            if !matches!(account, Some(Resource::Account(account)) if account.version == *checked_version)
            {
                return Err(ErrorCode::InvalidCredentials.into());
            }
            let key = RecordKey::Session(*verifier);
            let index = RecordKey::SessionId(*account_id, *session_id);
            if reader.get(&key)?.is_some() || reader.get(&index)?.is_some() {
                return Err(ErrorCode::AlreadyExists.into());
            }
            let session = Session {
                id: *session_id,
                account_id: *account_id,
                created_at: at,
                expires_at: *expires_at,
            };
            let mut plan = Plan::new(Applied::Session(session.clone()));
            plan.put(
                key,
                Record::Session {
                    session,
                    revoked: false,
                },
            );
            plan.put(index, Record::Tombstone);
            Ok(plan)
        }
        Mutation::SignOut => {
            let Actor::Session(verifier) = command.actor else {
                return Err(StoreError::Corrupt.into());
            };
            let key = RecordKey::Session(verifier);
            let Some(Record::Session { session, .. }) = reader.get(&key)? else {
                return Err(StoreError::Corrupt.into());
            };
            let mut plan = Plan::new(Applied::Empty);
            plan.put(
                key,
                Record::Session {
                    session,
                    revoked: true,
                },
            );
            Ok(plan)
        }
        Mutation::IssueLeaseKey {
            scope,
            generation,
            previous,
            verifier,
        } => lease_key::issue(
            reader,
            identity,
            at,
            *scope,
            *generation,
            *previous,
            *verifier,
        ),
        mutation
            if ephemeral::internal_command(mutation)
                || matches!(
                    mutation,
                    Mutation::SetEphemeralCeiling { .. }
                        | Mutation::SetEphemeralPolicy { .. }
                        | Mutation::SubmitEphemeral { .. }
                        | Mutation::CancelEphemeral { .. }
                        | Mutation::RenewEphemeral { .. }
                        | Mutation::ReleaseEphemeral { .. }
                ) =>
        {
            ephemeral::prepare(reader, identity, command)
        }
        mutation => cluster::prepare(reader, identity, command, mutation),
    }
}

pub(super) fn name(name: &str) -> Decision<()> {
    if name.trim().is_empty() || name.chars().count() > 128 || name.chars().any(char::is_control) {
        return Err(ErrorCode::InvalidRequest.into());
    }
    Ok(())
}

fn expiry(at: Timestamp, expires_at: Timestamp, max_lifetime: u64) -> Decision<()> {
    if expires_at <= at || issuer_deadline(at, max_lifetime).is_some_and(|upper| expires_at > upper)
    {
        return Err(ErrorCode::InvalidRequest.into());
    }
    Ok(())
}

fn free(reader: &impl Reader, object: Object) -> Decision<()> {
    if reader
        .get(&RecordKey::Subject(Subject::Object(object)))?
        .is_some()
    {
        return Err(ErrorCode::AlreadyExists.into());
    }
    Ok(())
}

fn person(identity: Identity) -> Decision<Uuid> {
    match identity {
        Identity::Person { account, .. } => Ok(account),
        _ => Err(StoreError::Corrupt.into()),
    }
}

pub(super) fn expect_version(actual: Version, given: Option<Version>) -> Decision<()> {
    match given {
        None => Err(ErrorCode::PreconditionRequired.into()),
        Some(expected) if expected != actual => Err(ErrorCode::VersionConflict.into()),
        Some(_) => Ok(()),
    }
}

fn bumped(mut value: Resource) -> Decision<Resource> {
    let version = value.version().checked_add(1).ok_or(StoreError::Corrupt)?;
    value.set_version(version);
    Ok(value)
}

fn live_organisation(reader: &impl Reader, id: Uuid) -> Decision<Organisation> {
    organisation(reader, id)?.ok_or(ErrorCode::NotFound.into())
}

fn change_org_count(
    plan: &mut Plan,
    mut org: Organisation,
    members: i64,
    projects: i64,
) -> Decision<()> {
    org.member_count = org
        .member_count
        .checked_add_signed(members)
        .ok_or(StoreError::Corrupt)?;
    org.project_count = org
        .project_count
        .checked_add_signed(projects)
        .ok_or(StoreError::Corrupt)?;
    let subject = Subject::Object(obj(Collection::Organisations, org.id));
    plan.upsert(subject, bumped(Resource::Organisation(org))?);
    Ok(())
}

fn new_org_member(
    organisation_id: Uuid,
    id: Uuid,
    role: OrganisationRole,
    at: Timestamp,
) -> OrganisationMember {
    OrganisationMember {
        id,
        organisation_id,
        account_id: None,
        display_name: None,
        role,
        created_at: at,
        version: 1,
    }
}

fn new_project_member(
    project: ProjectScope,
    id: Uuid,
    organisation_member_id: Uuid,
    role: ProjectRole,
    at: Timestamp,
) -> ProjectMember {
    ProjectMember {
        id,
        project,
        organisation_member_id,
        display_name: None,
        role,
        created_at: at,
        version: 1,
    }
}

fn bump_access(reader: &impl Reader, plan: &mut Plan, key: RecordKey) -> Decision<()> {
    let next = reader
        .change_bounds()?
        .1
         .0
        .checked_add(1)
        .ok_or(StoreError::Corrupt)?;
    plan.put(key, Record::AccessRevision(Cursor(next)));
    Ok(())
}

fn touch_project_member(
    reader: &impl Reader,
    plan: &mut Plan,
    project: ProjectScope,
    member_id: Uuid,
) -> Decision<()> {
    let membership = obj(
        Collection::OrganisationMembers {
            organisation_id: project.organisation_id,
        },
        member_id,
    );
    let Resource::OrganisationMember(OrganisationMember {
        account_id: Some(account),
        ..
    }) = required(reader, membership)?
    else {
        return Err(StoreError::Corrupt.into());
    };
    bump_access(
        reader,
        plan,
        RecordKey::OrganisationWatchRevision(project.organisation_id, account),
    )?;
    bump_access(
        reader,
        plan,
        RecordKey::ProjectWatchRevision(account, project),
    )
}

fn put_project_member(plan: &mut Plan, value: ProjectMember) {
    let object = obj(
        Collection::ProjectMembers {
            project: value.project,
        },
        value.id,
    );
    plan.put(
        RecordKey::ProjectGrant(value.project, value.organisation_member_id),
        Record::Grant(object),
    );
    plan.upsert(Subject::Object(object), Resource::ProjectMember(value));
}

fn issue_setup(
    reader: &impl Reader,
    identity: Identity,
    object: Object,
    setup: &SetupGrant,
    note: Option<&str>,
    at: Timestamp,
) -> Decision<Plan> {
    if let Some(note) = note {
        validate_setup_note(note)?;
    }
    let Resource::OrganisationMember(member) = required(reader, object)? else {
        return Err(StoreError::Corrupt.into());
    };
    if member.account_id.is_some() {
        return Err(ErrorCode::AlreadyExists.into());
    }
    let mut plan = Plan::new(Applied::Empty);
    add_setup(
        reader,
        &mut plan,
        object,
        setup,
        person(identity)?,
        at,
        note.map(str::to_owned),
    )?;
    Ok(plan)
}

fn add_setup(
    reader: &impl Reader,
    plan: &mut Plan,
    member: Object,
    setup: &SetupGrant,
    creator: Uuid,
    at: Timestamp,
    note: Option<String>,
) -> Decision<()> {
    expiry(at, setup.expires_at, MAX_SETUP_LIFETIME)?;
    let organisation_id = member
        .collection
        .organisation()
        .ok_or(StoreError::Corrupt)?;
    let audit = obj(Collection::SetupCredentials { organisation_id }, setup.id);
    free(reader, audit)?;
    let key = RecordKey::Setup(setup.verifier);
    if reader.get(&key)?.is_some() {
        return Err(ErrorCode::AlreadyExists.into());
    }
    plan.upsert(
        Subject::Object(audit),
        Resource::SetupAudit(SetupAudit {
            id: setup.id,
            organisation_id,
            member_id: member.id,
            created_by: creator,
            redeemed_by: None,
            created_at: at,
            expires_at: setup.expires_at,
            redeemed_at: None,
            note,
            version: 1,
        }),
    );
    plan.put(
        key,
        Record::Setup(SetupRecord {
            expires_at: setup.expires_at,
            member: Some(member),
            audit: Some(audit),
            redeemed: false,
        }),
    );
    plan.put(
        RecordKey::PendingSetup(member),
        Record::PendingSetup(setup.verifier),
    );
    Ok(())
}

fn put_bootstrap_setup(plan: &mut Plan, setup: &SetupGrant) {
    plan.put(
        RecordKey::Setup(setup.verifier),
        Record::Setup(SetupRecord {
            expires_at: setup.expires_at,
            member: None,
            audit: None,
            redeemed: false,
        }),
    );
    plan.put(
        RecordKey::BootstrapSetup,
        Record::PendingSetup(setup.verifier),
    );
}

fn redeem(
    reader: &impl Reader,
    at: Timestamp,
    verifier: Verifier,
    id: Uuid,
    new_account: Option<(&str, &PasswordHash)>,
) -> Decision<Plan> {
    let subject = Subject::Account(id);
    let key = RecordKey::Setup(verifier);
    let Some(Record::Setup(mut setup)) = reader.get(&key)? else {
        return Err(StoreError::Corrupt.into());
    };
    setup.redeemed = true;
    let mut plan = if let Some((display_name, password)) = new_account {
        name(display_name)?;
        // The daemon derives this ID from the credential before proposal.
        if reader.get(&RecordKey::Subject(subject))?.is_some() {
            return Err(ErrorCode::InvalidCredentials.into());
        }
        let mut plan = Plan::returning(
            subject,
            Resource::Account(Account {
                id,
                display_name: display_name.to_owned(),
                operator: setup.member.is_none(),
                created_at: at,
                version: 1,
            }),
        );
        plan.put(RecordKey::Password(id), Record::Password(password.clone()));
        plan
    } else {
        let Some(account @ Resource::Account(_)) = resource(reader, subject)? else {
            return Err(StoreError::Corrupt.into());
        };
        Plan::new(Applied::Resource(account))
    };
    if let (Some(member), Some(audit)) = (setup.member, setup.audit) {
        let Resource::OrganisationMember(mut membership) = required(reader, member)? else {
            return Err(StoreError::Corrupt.into());
        };
        let mut org = live_organisation(reader, membership.organisation_id)?;
        if org.owner_setup == OwnerSetup::Pending {
            org.owner_setup = OwnerSetup::Complete;
            org.version = org.version.checked_add(1).ok_or(StoreError::Corrupt)?;
            let subject = Subject::Object(obj(Collection::Organisations, org.id));
            plan.put(
                RecordKey::Subject(subject),
                Record::Resource(Resource::Organisation(org.clone())),
            );
            plan.events
                .push((subject, Change::OwnerSetupCompleted { organisation: org }));
        }
        link_membership(reader, &mut plan, member, &mut membership, id)?;
        plan.put(RecordKey::PendingSetup(member), Record::Pruned);
        plan.upsert(
            Subject::Object(member),
            bumped(Resource::OrganisationMember(membership))?,
        );
        let Resource::SetupAudit(mut entry) = required(reader, audit)? else {
            return Err(StoreError::Corrupt.into());
        };
        entry.redeemed_by = Some(id);
        entry.redeemed_at = Some(at);
        plan.upsert(Subject::Object(audit), bumped(Resource::SetupAudit(entry))?);
    } else {
        plan.put(RecordKey::BootstrapSetup, Record::Tombstone);
    }
    plan.put(key, Record::Setup(setup));
    Ok(plan)
}

fn link_membership(
    reader: &impl Reader,
    plan: &mut Plan,
    object: Object,
    member: &mut OrganisationMember,
    account: Uuid,
) -> Decision<()> {
    let key = RecordKey::OrganisationGrant(member.organisation_id, account);
    if grant(reader, key.clone())?.is_some() {
        return Err(ErrorCode::AlreadyExists.into());
    }
    let mut memberships = membership_objects(reader, account)?;
    memberships.push(object);
    memberships.sort_unstable();
    member.account_id = Some(account);
    plan.put(key, Record::Grant(object));
    plan.put(
        RecordKey::AccountMemberships(account),
        Record::Memberships(memberships),
    );
    Ok(())
}

fn any_object(
    reader: &impl Reader,
    collection: Collection,
    mut predicate: impl FnMut(Object, Resource) -> Decision<bool>,
) -> Decision<bool> {
    let mut after = None;
    loop {
        let rows = reader.objects(collection, after, MAX_PAGE_SIZE.into())?;
        let done = rows.len() < MAX_PAGE_SIZE.into();
        for (object, row) in rows {
            after = Some(object.id);
            if let Record::Resource(resource) = row {
                if predicate(object, resource)? {
                    return Ok(true);
                }
            }
        }
        if done {
            return Ok(false);
        }
    }
}

fn refresh_member_rows(reader: &impl Reader, plan: &mut Plan, account: Uuid) -> Decision<()> {
    let upsert = |plan: &mut Plan, object: Object, member: Resource| -> Decision<()> {
        if plan.events.len() >= PHASE_ZERO_CHANGE_RETENTION {
            return Err(ErrorCode::MembershipFanoutExceeded.into());
        }
        plan.upsert(Subject::Object(object), bumped(member)?);
        Ok(())
    };
    for object in membership_objects(reader, account)? {
        let Some(member @ Resource::OrganisationMember(_)) = object_resource(reader, object)?
        else {
            return Err(StoreError::Corrupt.into());
        };
        let organisation_id = object
            .collection
            .organisation()
            .ok_or(StoreError::Corrupt)?;
        upsert(plan, object, member)?;
        any_object(
            reader,
            Collection::Projects { organisation_id },
            |project, _| {
                let scope = ProjectScope {
                    organisation_id,
                    project_id: project.id,
                };
                match reader.get(&RecordKey::ProjectGrant(scope, object.id))? {
                    Some(Record::Grant(grant)) => upsert(plan, grant, required(reader, grant)?)?,
                    None | Some(Record::Tombstone) => {}
                    _ => return Err(StoreError::Corrupt.into()),
                }
                Ok(false)
            },
        )?;
    }
    Ok(())
}

fn other_org_owner(
    reader: &impl Reader,
    object: Object,
    member: &OrganisationMember,
) -> Decision<()> {
    if member.role != OrganisationRole::Owner {
        return Ok(());
    }
    let active_required = member.account_id.is_some();
    let another = any_object(reader, object.collection, |candidate, resource| {
        Ok(candidate != object
            && matches!(resource, Resource::OrganisationMember(value)
            if value.role == OrganisationRole::Owner && (!active_required || value.account_id.is_some())))
    })?;
    if !another {
        return Err(ErrorCode::LastOwner.into());
    }
    Ok(())
}

fn other_project_owner(
    reader: &impl Reader,
    object: Object,
    member: &ProjectMember,
) -> Decision<()> {
    if member.role != ProjectRole::Owner {
        return Ok(());
    }
    let another = any_object(reader, object.collection, |candidate, resource| {
        Ok(candidate != object
            && matches!(resource, Resource::ProjectMember(value) if value.role == ProjectRole::Owner))
    })?;
    if !another {
        return Err(ErrorCode::LastOwner.into());
    }
    Ok(())
}

fn delete(reader: &impl Reader, object: Object, version: Option<Version>) -> Decision<Plan> {
    let value = required(reader, object)?;
    let actual_version = value.version();
    expect_version(actual_version, version)?;
    let mut plan = Plan::new(Applied::Empty);
    match value {
        Resource::OrganisationMember(member) => {
            other_org_owner(reader, object, &member)?;
            let projects = Collection::Projects {
                organisation_id: member.organisation_id,
            };
            if any_object(reader, projects, |project, _| {
                let scope = ProjectScope {
                    organisation_id: member.organisation_id,
                    project_id: project.id,
                };
                Ok(grant(reader, RecordKey::ProjectGrant(scope, member.id))?.is_some())
            })? {
                return Err(ErrorCode::ParentNotEmpty.into());
            }
            if let Some(account) = member.account_id {
                plan.put(
                    RecordKey::OrganisationGrant(member.organisation_id, account),
                    Record::Tombstone,
                );
                let mut memberships = membership_objects(reader, account)?;
                memberships.retain(|member| *member != object);
                plan.put(
                    RecordKey::AccountMemberships(account),
                    Record::Memberships(memberships),
                );
                bump_access(
                    reader,
                    &mut plan,
                    RecordKey::MembershipRevision(member.organisation_id, account),
                )?;
            }
            plan.put(RecordKey::PendingSetup(object), Record::Pruned);
            change_org_count(
                &mut plan,
                live_organisation(reader, member.organisation_id)?,
                -1,
                0,
            )?;
        }
        Resource::Project(project) => {
            let scope = project.project;
            let usage = ephemeral::usage(reader, EphemeralScope::Project { project: scope })?;
            if usage.waiting.count != 0
                || usage.held.count != 0
                || storage::usage(reader, EphemeralScope::Project { project: scope })? != 0
                || permanent::usage(reader, EphemeralScope::Project { project: scope })?.count != 0
            {
                return Err(ErrorCode::ParentNotEmpty.into());
            }
            if any_object(
                reader,
                Collection::ProjectKeys { project: scope },
                |_, _| Ok(true),
            )? {
                return Err(ErrorCode::ParentNotEmpty.into());
            }
            let mut sole_owner = None;
            let nonempty = any_object(
                reader,
                Collection::ProjectMembers { project: scope },
                |object, member| {
                    if sole_owner.is_some() {
                        return Ok(true);
                    }
                    let Resource::ProjectMember(member) = member else {
                        return Err(StoreError::Corrupt.into());
                    };
                    if member.role != ProjectRole::Owner {
                        return Ok(true);
                    }
                    sole_owner = Some((object, member.organisation_member_id, member.version));
                    Ok(false)
                },
            )?;
            if nonempty {
                return Err(ErrorCode::ParentNotEmpty.into());
            }
            if let Some((owner, organisation_member_id, version)) = sole_owner {
                plan.put(
                    RecordKey::ProjectGrant(scope, organisation_member_id),
                    Record::Tombstone,
                );
                touch_project_member(reader, &mut plan, scope, organisation_member_id)?;
                plan.put(RecordKey::IngressPermission(owner), Record::Pruned);
                plan.delete(owner, version)?;
            }
            plan.put(RecordKey::IngressDelegation(scope), Record::Pruned);
            ingress::cleanup_budget(&mut plan, scope);
            ephemeral::drop_project(&mut plan, reader, scope)?;
            change_org_count(
                &mut plan,
                live_organisation(reader, scope.organisation_id)?,
                0,
                -1,
            )?;
        }
        Resource::ProjectMember(member) => {
            plan.put(RecordKey::IngressPermission(object), Record::Pruned);
            other_project_owner(reader, object, &member)?;
            plan.put(
                RecordKey::ProjectGrant(member.project, member.organisation_member_id),
                Record::Tombstone,
            );
            touch_project_member(
                reader,
                &mut plan,
                member.project,
                member.organisation_member_id,
            )?;
        }
        Resource::ProjectKey(_) => { /* Keep the verifier index reserved permanently. */ }
        _ => return Err(ErrorCode::NotFound.into()),
    }
    plan.delete(object, actual_version)?;
    Ok(plan)
}
