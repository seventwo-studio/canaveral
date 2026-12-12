use super::*;

pub(super) fn internal_access(action: &str, id: Uuid) -> Access {
    Access {
        action: Action::Internal,
        target: Target::Public,
        method: Some("INTERNAL"),
        path: format!("/{action}/{id}"),
    }
}

fn node_object(id: Uuid) -> Object {
    obj(Collection::Nodes, id)
}
fn token_object(id: Uuid) -> Object {
    obj(Collection::JoinTokens, id)
}

fn read_node(reader: &impl Reader, id: Uuid) -> Decision<Node> {
    match required(reader, node_object(id))? {
        Resource::Node(value) => Ok(value),
        _ => Err(StoreError::Corrupt.into()),
    }
}

pub(in crate::apply) fn current_node(reader: &impl Reader, node: NodeActor) -> Decision<Node> {
    let value = read_node(reader, node.node_id)?;
    if value.cluster.incarnation != node.incarnation {
        return Err(ErrorCode::StaleIncarnation.into());
    }
    Ok(value)
}

pub(in crate::apply) fn node_defaults(reader: &impl Reader) -> StorageResult<NodeDefaults> {
    match reader.get(&RecordKey::NodeDefaults)? {
        None => Ok(NodeDefaults::default()),
        Some(Record::Resource(Resource::NodeDefaults(value))) => Ok(value),
        _ => Err(StoreError::Corrupt),
    }
}

pub(in crate::apply) fn node_ledger(
    reader: &impl Reader,
    id: Uuid,
) -> StorageResult<CapacityLedger> {
    match reader.get(&RecordKey::CapacityLedger(id))? {
        None => Ok(CapacityLedger::default()),
        Some(Record::CapacityLedger(value)) => Ok(value),
        _ => Err(StoreError::Corrupt),
    }
}

fn read_token(reader: &impl Reader, id: Uuid) -> Decision<JoinToken> {
    match required(reader, token_object(id))? {
        Resource::JoinToken(value) => Ok(value),
        _ => Err(StoreError::Corrupt.into()),
    }
}

fn authenticate_join(
    reader: &impl Reader,
    identity: Identity,
    at: Timestamp,
    node_id: Uuid,
    mesh_public_key: &str,
    enrolment_public_key: Option<&str>,
) -> Decision<(JoinToken, Option<Node>)> {
    let Identity::Join(verifier) = identity else {
        return Err(ErrorCode::InvalidCredentials.into());
    };
    let grant = reader.get(&RecordKey::JoinVerifier(verifier))?;
    let token_id = match grant {
        Some(Record::Grant(object)) => Some(object.id),
        _ => None,
    };
    // These are exact-key lookups, including when the verifier has no index row.
    // A real nil-ID token still requires its own authenticated verifier.
    let lookup_id = token_id.unwrap_or(Uuid::nil());
    let token = reader.get(&RecordKey::Subject(Subject::Object(token_object(
        lookup_id,
    ))))?;

    let bound = reader.get(&RecordKey::JoinBinding(lookup_id))?;
    let target = object_resource(reader, node_object(node_id))?;

    let decision = match (token_id, token, bound) {
        (Some(_), Some(Record::Resource(Resource::JoinToken(token))), bound) => {
            let unexpired = at < token.expires_at;
            match (token.state, bound) {
                (JoinTokenState::Available, None)
                    if unexpired
                        && (target.is_none()
                            || matches!(&target, Some(Resource::Node(value)) if value.cluster.state == NodeState::Removed)) =>
                {
                    Some((token, None))
                }
                // Expiry limits new claims only. A replay of a claim that was
                // bound before expiry must recover a lost reply, so after
                // expiry it needs the bound enrolment key, whose possession
                // the transport proves over the TLS session.
                (JoinTokenState::Used, Some(Record::JoinBinding(node)))
                    if node.id == node_id
                        && (unexpired || enrolment_public_key.is_some())
                        && node.cluster.identity.mesh_public_key == mesh_public_key
                        && node.cluster.identity.enrolment_public_key.as_deref()
                            == enrolment_public_key =>
                {
                    match target {
                        Some(Resource::Node(current))
                            if current.cluster.incarnation == node.cluster.incarnation
                                && current.cluster.state == NodeState::Joining =>
                        {
                            Some((token, Some(node)))
                        }
                        Some(Resource::Node(current))
                            if current.cluster.incarnation == node.cluster.incarnation
                                && current.cluster.state == NodeState::Active
                                && enrolment_public_key.is_some()
                                && current.cluster.identity.enrolment_public_key.as_deref()
                                    == enrolment_public_key =>
                        {
                            Some((token, Some(current)))
                        }
                        _ => None,
                    }
                }
                _ => None,
            }
        }
        _ => None,
    };
    decision.ok_or(ErrorCode::InvalidCredentials.into())
}

fn guard_node(
    reader: &impl Reader,
    identity: Identity,
    expected: NodeActor,
    control: bool,
) -> Decision<Node> {
    let Identity::Node(actor) = identity else {
        return Err(ErrorCode::Unauthenticated.into());
    };
    if !control && actor.node_id != expected.node_id {
        return Err(ErrorCode::NotFound.into());
    }
    let source = current_node(reader, actor)?;
    if source.cluster.state != NodeState::Active || (control && !source.cluster.roles.control) {
        return Err(ErrorCode::Forbidden.into());
    }
    if actor != expected {
        current_node(reader, expected)?;
    }
    Ok(source)
}

pub(in crate::apply) fn cluster_guard(
    reader: &impl Reader,
    identity: Identity,
    command: &CommandV2,
) -> Decision<Option<Outcome>> {
    match &command.mutation {
        Mutation::ObserveHost { node, .. } => {
            guard_node(reader, identity, *node, false)?;
        }
        Mutation::ReportInventory {
            node_id,
            incarnation,
            ..
        } => {
            guard_node(
                reader,
                identity,
                NodeActor {
                    node_id: *node_id,
                    incarnation: *incarnation,
                },
                false,
            )?;
        }
        Mutation::ActivateNode {
            node,
            certificate_issuer,
            ..
        } => {
            let source = guard_node(reader, identity, *node, true)?;
            if source.id != certificate_issuer.node_id
                || !source
                    .cluster
                    .control_ca
                    .as_ref()
                    .is_some_and(|ca| ca.fingerprint() == certificate_issuer.ca_fingerprint)
            {
                return Err(ErrorCode::UntrustedCertificateIssuer.into());
            }
        }
        Mutation::PublishControlCa { node, .. } => {
            if !guard_node(reader, identity, *node, false)?
                .cluster
                .roles
                .control
            {
                return Err(ErrorCode::Forbidden.into());
            }
        }
        Mutation::ReplaceNodeEnrolmentKey { node, .. } => {
            guard_node(reader, identity, *node, true)?;
        }
        Mutation::ConfirmControlSet { node, .. } => {
            guard_node(reader, identity, *node, false)?;
        }
        Mutation::RotateNodeIdentity { node, .. } if matches!(identity, Identity::Node(_)) => {
            guard_node(reader, identity, *node, false)?;
        }
        Mutation::AssignPermanent { node, .. }
        | Mutation::Assign { node, .. }
        | Mutation::Unassign { node, .. }
        | Mutation::SetPlacementHold { node, .. } => {
            guard_node(reader, identity, *node, true)?;
        }
        Mutation::EditNode {
            node_id,
            incarnation,
            ..
        } => {
            if matches!(identity, Identity::Person { operator: true, .. }) {
                current_node(
                    reader,
                    NodeActor {
                        node_id: *node_id,
                        incarnation: *incarnation,
                    },
                )?;
            }
        }
        Mutation::ConfigureNode { node, .. }
        | Mutation::RemoveNode { node, .. }
        | Mutation::RotateNodeIdentity { node, .. } => {
            if matches!(identity, Identity::Person { operator: true, .. }) {
                current_node(reader, *node)?;
            }
        }
        Mutation::EnrolNode {
            node_id,
            mesh_public_key,
            enrolment_public_key,
            ..
        } => {
            let (_, bound) = authenticate_join(
                reader,
                identity,
                command.at,
                *node_id,
                mesh_public_key,
                enrolment_public_key.as_deref(),
            )?;
            return Ok(bound.map(|node| Applied::Resource(Resource::Node(node)).into()));
        }
        _ => {}
    }
    Ok(None)
}

fn unique_identity(
    reader: &impl Reader,
    id: Uuid,
    key: Option<&str>,
    fingerprint: Option<&str>,
) -> Decision<()> {
    if any_object(reader, Collection::Nodes, |object, resource| {
        Ok(object.id != id
            && matches!(resource, Resource::Node(node)
            if node.cluster.state != NodeState::Removed
                && (key == Some(node.cluster.identity.mesh_public_key.as_str())
                    || fingerprint.is_some_and(|candidate|
                        node.cluster.identity.certificate_fingerprint.as_deref() == Some(candidate)))))
    })? {
        return Err(ErrorCode::NodeIdentityInUse.into());
    }
    Ok(())
}

fn unique_ca(reader: &impl Reader, id: Uuid, ca: &PublicControlCa) -> Decision<()> {
    if any_object(reader, Collection::Nodes, |object, resource| {
        Ok(object.id != id
            && matches!(resource, Resource::Node(other)
            if other.cluster.control_ca.as_ref().is_some_and(|other| other.shares_key_with(ca))))
    })? {
        return Err(ErrorCode::NodeIdentityInUse.into());
    }
    Ok(())
}

fn unique_enrolment_key(reader: &impl Reader, id: Uuid, key: &str) -> Decision<()> {
    validate_public(key)?;
    if any_object(reader, Collection::Nodes, |object, resource| {
        Ok(object.id != id
            && matches!(resource, Resource::Node(other)
            if other.cluster.state != NodeState::Removed
                && other.cluster.identity.enrolment_public_key.as_deref() == Some(key)))
    })? {
        return Err(ErrorCode::NodeIdentityInUse.into());
    }
    Ok(())
}

fn validate_public(value: &str) -> Decision<()> {
    if value.is_empty() || value.len() > 2_048 || value.chars().any(char::is_control) {
        return Err(ErrorCode::InvalidRequest.into());
    }
    Ok(())
}

fn validate_endpoints(values: &[String]) -> Decision<()> {
    if values.len() > 16 {
        return Err(ErrorCode::InvalidRequest.into());
    }
    for value in values {
        validate_public(value)?;
    }
    Ok(())
}

fn validate_mesh_publication(
    reader: &impl Reader,
    node: Uuid,
    identity: &PublicNodeIdentity,
) -> Decision<()> {
    use std::net::SocketAddr;

    let ordinary = |endpoint: &str| endpoint.parse::<SocketAddr>().ok();
    let addresses: Vec<_> = identity
        .endpoints
        .iter()
        .filter_map(|endpoint| ordinary(endpoint))
        .collect();
    let has_mesh = identity
        .endpoints
        .iter()
        .any(|endpoint| endpoint.starts_with(MESH_ENDPOINT_PREFIX));
    let mesh = identity.mesh_endpoint();
    if has_mesh && mesh.is_none_or(|address| addresses.contains(&address)) {
        return Err(ErrorCode::InvalidRequest.into());
    }
    let collision = any_object(reader, Collection::Nodes, |object, resource| {
        let Resource::Node(other) = resource else {
            return Ok(false);
        };
        if object.id == node || other.cluster.state != NodeState::Active {
            return Ok(false);
        }
        let other = &other.cluster.identity;
        Ok(mesh.is_some_and(|address| {
            other.endpoints.iter().any(|endpoint| {
                endpoint
                    .strip_prefix(MESH_ENDPOINT_PREFIX)
                    .unwrap_or(endpoint)
                    .parse::<SocketAddr>()
                    .ok()
                    == Some(address)
            })
        }) || other
            .mesh_endpoint()
            .is_some_and(|address| addresses.contains(&address)))
    })?;
    if collision {
        return Err(ErrorCode::NodeIdentityInUse.into());
    }
    Ok(())
}

fn protect_control(reader: &impl Reader, node: &Node) -> Decision<()> {
    if node.cluster.state != NodeState::Active || !node.cluster.roles.control {
        return Ok(());
    }
    let another = any_object(reader, Collection::Nodes, |object, resource| {
        Ok(object.id != node.id
            && matches!(resource, Resource::Node(other)
            if other.cluster.state == NodeState::Active && other.cluster.roles.control))
    })?;
    if another {
        Ok(())
    } else {
        Err(ErrorCode::LastControlNode.into())
    }
}

fn write_node(mut node: Node, at: Timestamp) -> Decision<Plan> {
    node.cluster.updated_at = at;
    Ok(Plan::returning(
        Subject::Object(node_object(node.id)),
        bumped(Resource::Node(node))?,
    ))
}

fn wire_budget_limit() -> Resources {
    Resources {
        cpu_millicores: MAX_API_INTEGER,
        memory_bytes: MAX_API_INTEGER,
        disk_bytes: MAX_API_INTEGER,
        gpu_memory_bytes: MAX_API_INTEGER,
    }
}

fn report_inventory(
    reader: &impl Reader,
    node_id: Uuid,
    inventory: &NodeInventory,
    at: Timestamp,
) -> Decision<Plan> {
    let mut node = read_node(reader, node_id)?;
    if inventory.reported_at <= node.inventory.reported_at {
        return Ok(Plan::new(Applied::Empty));
    }
    if node.inventory.architecture != inventory.architecture
        || node.inventory.platform != inventory.platform
    {
        return Err(ErrorCode::ArchitectureMismatch.into());
    }
    let capacity_changed = node.inventory.capacity() != inventory.capacity();
    node.inventory = inventory.clone();
    if capacity_changed {
        let mut ledger = node_ledger(reader, node_id)?;
        ledger.revision = ledger.revision.checked_add(1).ok_or(StoreError::Corrupt)?;
        write_ledger(node, ledger, at)
    } else {
        write_node(node, at)
    }
}

pub(super) fn prepare(
    reader: &impl Reader,
    identity: Identity,
    command: &CommandV2,
    mutation: &Mutation,
) -> Decision<Plan> {
    let at = command.at;
    let version = command.if_match;
    match mutation {
        Mutation::ObserveHost {
            node,
            received_at,
            previous_revision,
            inventory,
        } => {
            let contact = crate::host_contact::observe(
                reader,
                *node,
                Some((*previous_revision, *received_at)),
            )??;
            let mut plan = report_inventory(reader, node.node_id, inventory, at)?;
            plan.put(
                RecordKey::HostContact(node.node_id),
                Record::HostContact(contact),
            );
            Ok(plan)
        }
        Mutation::ReportInventory {
            node_id, inventory, ..
        } => report_inventory(reader, *node_id, inventory, at),
        Mutation::ConfigureNode {
            node,
            name: new_name,
            roles,
            budgets,
            tenancy,
        } => {
            let mut value = current_node(reader, *node)?;
            expect_version(value.version, version)?;
            if value.cluster.state == NodeState::Removed {
                return Err(ErrorCode::NodeNotActive.into());
            }
            if new_name.is_none() && roles.is_none() && budgets.is_none() && tenancy.is_none() {
                return Err(ErrorCode::InvalidRequest.into());
            }
            if let Some(new_name) = new_name {
                name(new_name)?;
                value.name.clone_from(new_name);
            }
            let mut ledger = node_ledger(reader, node.node_id)?;
            if let Some(roles) = roles {
                if !roles.control {
                    protect_control(reader, &value)?;
                    value.cluster.control_ca = None;
                }
                if (!ledger.volume_copies.is_empty() && !roles.host.contains(&HostRole::Volume))
                    || ledger
                        .reservations
                        .values()
                        .any(|request| !roles.host.contains(&request.role))
                {
                    return Err(ErrorCode::RoleHasReservations.into());
                }
                value.cluster.roles = roles.clone();
            }
            if let Some(tenancy) = tenancy {
                if let NodeTenancy::Dedicated { organisation_id } = *tenancy {
                    organisation(reader, organisation_id)?.ok_or(ErrorCode::NotFound)?;
                }
                if (*tenancy != value.cluster.tenancy
                    && (!ledger.volume_copies.is_empty()
                        || !committed_host_networks(reader, node.node_id)?.is_empty()))
                    || ledger.reservations.values().any(|request| {
                        !tenancy.permits(request.organisation_id, request.workload_kind)
                    })
                {
                    return Err(ErrorCode::NodeHasReservations.into());
                }
                // A4: containers run directly only on a node dedicated to
                // their organisation. Sharing the node would let another
                // organisation land beside them, so the operator drains first.
                if *tenancy == NodeTenancy::Shared
                    && ledger.reservations.values().any(|request| {
                        crate::scheduler::runs_direct(request.role, request.workload_kind)
                    })
                {
                    return Err(ErrorCode::NodeHasDirectReservations.into());
                }
                value.cluster.tenancy = *tenancy;
            }
            if let Some(budgets) = budgets {
                budgets.validate(value.inventory.capacity())?;
                ledger.check_reserve_cap(*budgets)?;
                value.cluster.budgets = *budgets;
            }
            ledger.revision = ledger.revision.checked_add(1).ok_or(StoreError::Corrupt)?;
            value.cluster.ledger_revision = ledger.revision;
            value.cluster.over_committed =
                ledger.over_committed(value.cluster.budgets, value.inventory.capacity());
            let mut plan = write_node(value, at)?;
            plan.put(
                RecordKey::CapacityLedger(node.node_id),
                Record::CapacityLedger(ledger),
            );
            Ok(plan)
        }
        Mutation::SetNodeDefaults { roles, budgets } => {
            let previous = node_defaults(reader)?;
            expect_version(previous.version, version)?;
            budgets.validate(wire_budget_limit())?;
            let resource = bumped(Resource::NodeDefaults(NodeDefaults {
                roles: roles.clone(),
                budgets: *budgets,
                version: previous.version,
            }))?;
            let mut plan = Plan::new(Applied::Resource(resource.clone()));
            plan.put(RecordKey::NodeDefaults, Record::Resource(resource));
            Ok(plan)
        }
        Mutation::CreateJoinToken {
            id,
            verifier,
            ttl_seconds,
            name: token_name,
            roles,
        } => {
            if let Some(token_name) = token_name {
                name(token_name)?;
            }
            let ttl = ttl_seconds.unwrap_or(DEFAULT_JOIN_TTL_SECONDS);
            if !(MIN_JOIN_TTL_SECONDS..=MAX_JOIN_TTL_SECONDS).contains(&ttl) {
                return Err(ErrorCode::InvalidRequest.into());
            }
            let object = token_object(*id);
            free(reader, object)?;
            let index = RecordKey::JoinVerifier(*verifier);
            if reader.get(&index)?.is_some() {
                return Err(ErrorCode::AlreadyExists.into());
            }
            let value = Resource::JoinToken(JoinToken {
                id: *id,
                name: token_name.clone(),
                roles: roles.clone(),
                state: JoinTokenState::Available,
                used_by: None,
                created_at: at,
                expires_at: issuer_deadline(at, u64::from(ttl)).ok_or(ErrorCode::InvalidRequest)?,
                version: 1,
            });
            let mut plan = Plan::new(Applied::Resource(value.clone()));
            plan.put(
                RecordKey::Subject(Subject::Object(object)),
                Record::Resource(value),
            );
            plan.put(index, Record::Grant(object));
            Ok(plan)
        }
        Mutation::RevokeJoinToken { id } => {
            let mut token = read_token(reader, *id)?;
            expect_version(token.version, version)?;
            let mut plan = Plan::new(Applied::Empty);
            if token.state != JoinTokenState::Revoked {
                token.state = JoinTokenState::Revoked;
                plan.put(
                    RecordKey::Subject(Subject::Object(token_object(*id))),
                    Record::Resource(bumped(Resource::JoinToken(token))?),
                );
            }
            Ok(plan)
        }
        Mutation::EnrolNode {
            node_id,
            previous_incarnation,
            name: node_name,
            inventory,
            mesh_public_key,
            enrolment_public_key,
            endpoints,
        } => {
            let (mut token, _) = authenticate_join(
                reader,
                identity,
                at,
                *node_id,
                mesh_public_key,
                enrolment_public_key.as_deref(),
            )?;
            name(node_name)?;
            validate_public(mesh_public_key)?;
            validate_endpoints(endpoints)?;
            unique_identity(reader, *node_id, Some(mesh_public_key), None)?;
            if let Some(key) = enrolment_public_key {
                unique_enrolment_key(reader, *node_id, key)?;
            }
            let prior = match object_resource(reader, node_object(*node_id))? {
                Some(Resource::Node(node)) => Some(node),
                None => None,
                _ => return Err(StoreError::Corrupt.into()),
            };
            let defaults = node_defaults(reader)?;
            let roles = token.roles.clone().unwrap_or(defaults.roles);
            if enrolment_public_key.is_some() && roles.control {
                // This transport enrols inventory-only members. Control
                // membership needs a separate provisioned store and CA.
                return Err(ErrorCode::Forbidden.into());
            }
            defaults.budgets.validate(inventory.capacity())?;
            let mut ledger = node_ledger(reader, *node_id)?;
            let (incarnation, revision, created_at, version) = if let Some(old) = &prior {
                if previous_incarnation
                    .is_some_and(|incarnation| incarnation != old.cluster.incarnation)
                {
                    return Err(ErrorCode::StaleIncarnation.into());
                }
                if old.cluster.state != NodeState::Removed
                    || old.cluster.identity.mesh_public_key == *mesh_public_key
                {
                    return Err(ErrorCode::InvalidCredentials.into());
                }
                if !ledger.reservations.is_empty()
                    || !ledger.volume_copies.is_empty()
                    || !committed_host_networks(reader, *node_id)?.is_empty()
                {
                    return Err(ErrorCode::NodeHasReservations.into());
                }
                ledger.revision = ledger.revision.checked_add(1).ok_or(StoreError::Corrupt)?;
                (
                    old.cluster
                        .incarnation
                        .checked_add(1)
                        .ok_or(StoreError::Corrupt)?,
                    old.cluster
                        .identity
                        .revision
                        .checked_add(1)
                        .ok_or(StoreError::Corrupt)?,
                    old.created_at,
                    old.version.checked_add(1).ok_or(StoreError::Corrupt)?,
                )
            } else {
                if previous_incarnation.is_some() {
                    return Err(ErrorCode::InvalidCredentials.into());
                }
                (1, 1, at, 1)
            };
            let value = Node {
                id: *node_id,
                name: node_name.clone(),
                created_at,
                version,
                inventory: inventory.clone(),
                cluster: Box::new(NodeCluster {
                    state: NodeState::Joining,
                    incarnation,
                    roles,
                    budgets: defaults.budgets,
                    identity: PublicNodeIdentity {
                        certificate_fingerprint: None,
                        certificate_issuer: None,
                        mesh_public_key: mesh_public_key.clone(),
                        enrolment_public_key: enrolment_public_key.clone(),
                        endpoints: endpoints.clone(),
                        revision,
                    },
                    control_ca: None,
                    control_set_confirmation: None,
                    joined_at: at,
                    updated_at: at,
                    ledger_revision: ledger.revision,
                    over_committed: false,
                    placement: PlacementHold::default(),
                    tenancy: NodeTenancy::default(),
                }),
            };
            let mut plan = Plan::returning(
                Subject::Object(node_object(*node_id)),
                Resource::Node(value.clone()),
            );
            if let Some(old) = prior {
                permanent::prune_node_cleanup(
                    &mut plan,
                    reader,
                    NodeActor {
                        node_id: *node_id,
                        incarnation: old.cluster.incarnation,
                    },
                )?;
            }
            token.state = JoinTokenState::Used;
            token.used_by = Some(*node_id);
            plan.put(RecordKey::JoinBinding(token.id), Record::JoinBinding(value));
            plan.put(
                RecordKey::Subject(Subject::Object(token_object(token.id))),
                Record::Resource(bumped(Resource::JoinToken(token))?),
            );
            plan.put(
                RecordKey::CapacityLedger(*node_id),
                Record::CapacityLedger(ledger),
            );
            Ok(plan)
        }
        Mutation::ActivateNode {
            node,
            certificate_fingerprint,
            certificate_issuer,
            control_ca,
        } => {
            let mut value = current_node(reader, *node)?;
            if value.cluster.state != NodeState::Joining {
                return Err(ErrorCode::NodeNotActive.into());
            }
            validate_public(certificate_fingerprint)?;
            if value.cluster.roles.control != control_ca.is_some() {
                return Err(ErrorCode::InvalidRequest.into());
            }
            if let Some(ca) = control_ca {
                unique_ca(reader, node.node_id, ca)?;
            }
            unique_identity(reader, node.node_id, None, Some(certificate_fingerprint))?;
            value.cluster.identity.certificate_issuer = Some(certificate_issuer.clone());
            value.cluster.control_ca.clone_from(control_ca);
            value.cluster.state = NodeState::Active;
            value.cluster.identity.certificate_fingerprint = Some(certificate_fingerprint.clone());
            value.cluster.identity.revision = value
                .cluster
                .identity
                .revision
                .checked_add(1)
                .ok_or(StoreError::Corrupt)?;
            write_node(value, at)
        }
        Mutation::PublishControlCa {
            node,
            ca,
            enrolment_public_key,
        } => {
            let mut value = current_node(reader, *node)?;
            let mut changed = match &value.cluster.control_ca {
                Some(current) if current == ca => false,
                Some(_) => return Err(ErrorCode::CertificateChangeForbidden.into()),
                None => {
                    unique_ca(reader, node.node_id, ca)?;
                    value.cluster.control_ca = Some(ca.clone());
                    true
                }
            };
            if let Some(key) = enrolment_public_key {
                match &value.cluster.identity.enrolment_public_key {
                    Some(current) if current == key => {}
                    Some(_) => return Err(ErrorCode::CertificateChangeForbidden.into()),
                    None => {
                        unique_enrolment_key(reader, node.node_id, key)?;
                        value.cluster.identity.enrolment_public_key = Some(key.clone());
                        value.cluster.identity.revision = value
                            .cluster
                            .identity
                            .revision
                            .checked_add(1)
                            .ok_or(StoreError::Corrupt)?;
                        changed = true;
                    }
                }
            }
            if changed {
                write_node(value, at)
            } else {
                Ok(Plan::new(Applied::Resource(Resource::Node(value))))
            }
        }
        Mutation::RemoveNode { node, force } => {
            let mut value = current_node(reader, *node)?;
            expect_version(value.version, version)?;
            if value.cluster.state == NodeState::Removed {
                return Ok(Plan::new(Applied::Empty));
            }
            protect_control(reader, &value)?;
            let mut ledger = node_ledger(reader, node.node_id)?;
            if !force && (!ledger.reservations.is_empty() || !ledger.volume_copies.is_empty()) {
                return Err(ErrorCode::NodeHasReservations.into());
            }
            value.cluster.state = NodeState::Removed;
            value.cluster.control_ca = None;
            ledger.revision = ledger.revision.checked_add(1).ok_or(StoreError::Corrupt)?;
            let copies: Vec<_> = ledger.volume_copies.keys().copied().collect();
            let mut plan = write_ledger(value, ledger, at)?;
            storage::mark_node_copies_stale(&mut plan, reader, *node, &copies)?;
            permanent::prune_node_cleanup(&mut plan, reader, *node)?;
            plan.outcome = Applied::Empty;
            Ok(plan)
        }
        Mutation::RotateNodeIdentity {
            node,
            identity: replacement,
        } => {
            let mut value = current_node(reader, *node)?;
            expect_version(value.version, version)?;
            if value.cluster.state != NodeState::Active {
                return Err(ErrorCode::NodeNotActive.into());
            }
            if replacement.certificate_fingerprint != value.cluster.identity.certificate_fingerprint
                || replacement.certificate_issuer != value.cluster.identity.certificate_issuer
                || replacement.enrolment_public_key != value.cluster.identity.enrolment_public_key
            {
                return Err(ErrorCode::CertificateChangeForbidden.into());
            }
            if matches!(identity, Identity::Node(_))
                && !replacement.unchanged_non_mesh_endpoints(&value.cluster.identity)
            {
                return Err(ErrorCode::Forbidden.into());
            }
            unique_identity(
                reader,
                node.node_id,
                Some(&replacement.mesh_public_key),
                None,
            )?;
            validate_public(&replacement.mesh_public_key)?;
            validate_endpoints(&replacement.endpoints)?;
            validate_mesh_publication(reader, node.node_id, replacement)?;
            let revision = value
                .cluster
                .identity
                .revision
                .checked_add(1)
                .ok_or(StoreError::Corrupt)?;
            value.cluster.identity = PublicNodeIdentity {
                revision,
                ..replacement.clone()
            };
            write_node(value, at)
        }
        Mutation::ReplaceNodeEnrolmentKey {
            node,
            previous_key,
            replacement_key,
        } => {
            let mut value = current_node(reader, *node)?;
            if value.cluster.state != NodeState::Active {
                return Err(ErrorCode::NodeNotActive.into());
            }
            if value.cluster.identity.enrolment_public_key.as_deref() != Some(previous_key)
                || previous_key == replacement_key
            {
                return Err(ErrorCode::InvalidCredentials.into());
            }
            unique_enrolment_key(reader, node.node_id, replacement_key)?;
            value.cluster.identity.enrolment_public_key = Some(replacement_key.clone());
            value.cluster.identity.revision = value
                .cluster
                .identity
                .revision
                .checked_add(1)
                .ok_or(StoreError::Corrupt)?;
            write_node(value, at)
        }
        Mutation::AssignPermanent {
            object,
            replica,
            generation,
            node,
            expected_revision,
        } => {
            let resource = permanent::row(reader, *object)?;
            if permanent::protection(reader, *object)? != PermanentProtection::Local
                || resource.state != PermanentState::Desired
                || resource.generation != *generation
                || *replica >= resource.spec.replica_count()
            {
                return Err(ErrorCode::PermanentReportStale.into());
            }
            if permanent::restart_blocked(reader, *object, *replica, *generation)? {
                return Err(ErrorCode::PermanentBusy.into());
            }
            let needs = storage::requirements(reader, &resource, *replica, None)?;
            if let VolumeAccess::Blocked(reason) = needs.access {
                return Err(reason.into());
            }
            if needs.node.is_some_and(|required| required != *node) {
                return Err(ErrorCode::VolumeNotReady.into());
            }
            let target = current_node(reader, *node)?;
            let request = resource
                .spec
                .placement_for(resource.project, &target)
                .ok_or(ErrorCode::InvalidRequest)?;
            let workload_id = permanent_assignment(*object, *replica);
            let mut plan = prepare(
                reader,
                identity,
                command,
                &Mutation::Assign {
                    node: *node,
                    expected_revision: *expected_revision,
                    workload_id,
                    request,
                    slot: Some(PermanentSlot {
                        object: *object,
                        replica: *replica,
                        generation: *generation,
                    }),
                },
            )?;
            plan.put(
                RecordKey::PermanentReservation(workload_id),
                Record::PermanentReservation(PermanentReservation {
                    object: *object,
                    replica: *replica,
                    generation: *generation,
                    node: *node,
                }),
            );
            Ok(plan)
        }
        Mutation::ConfirmControlSet { node, confirmation } => {
            let mut value = current_node(reader, *node)?;
            if value.cluster.state != NodeState::Active {
                return Err(ErrorCode::NodeNotActive.into());
            }
            if confirmation.epoch == 0
                || confirmation.leader.is_nil()
                || !matches!(confirmation.voter_sets.as_slice(), [_] | [_, _])
                || confirmation
                    .voter_sets
                    .iter()
                    .any(|set| set.is_empty() || set.len() > 32 || set.iter().any(Uuid::is_nil))
            {
                return Err(ErrorCode::InvalidRequest.into());
            }
            if let Some(previous) = &value.cluster.control_set_confirmation {
                let old = (previous.epoch, previous.index);
                let new = (confirmation.epoch, confirmation.index);
                if new < old || confirmation == previous {
                    return Ok(Plan::new(Applied::Empty));
                }
                if new == old || (new.0 == old.0 && confirmation.term < previous.term) {
                    return Err(ErrorCode::OperationConflict.into());
                }
            }
            value.cluster.control_set_confirmation = Some(confirmation.clone());
            write_node(value, at)
        }
        Mutation::Assign {
            node,
            expected_revision,
            workload_id,
            request,
            slot,
        } => {
            let value = current_node(reader, *node)?;
            let mut ledger = node_ledger(reader, node.node_id)?;
            expect_version(ledger.revision, Some(*expected_revision))?;
            request.validate()?;
            permanent::bind_slot(reader, &value, *workload_id, request, slot.as_ref())?;
            let hold = ephemeral::assignment_hold(reader, node.node_id, at, &command.mutation)?;
            let key = RecordKey::AssignmentNode(*workload_id);
            match reader.get(&key)? {
                Some(Record::AssignmentNode(_)) => {
                    return Err(ErrorCode::AssignmentAlreadyReserved.into())
                }
                None => {}
                _ => return Err(StoreError::Corrupt.into()),
            }
            let borrowed = crate::scheduler::allocation(
                request,
                PlacementNode {
                    node: &value,
                    ledger: &ledger,
                },
            )
            .map_err(|refusal| refusal.reason)?;
            ledger.reserve(
                &value,
                *expected_revision,
                ReservationRequest {
                    workload_id: *workload_id,
                    organisation_id: request.organisation_id,
                    workload_kind: request.workload_kind,
                    preemptible: request.preemptible,
                    bucket: request.bucket,
                    architecture: request.architecture.clone(),
                    role: request.role,
                    resources: request.resources,
                    borrowed,
                    failover: request.failover,
                },
            )?;
            let revision = ledger.revision;
            let mut plan = write_ledger(value, ledger, at)?;
            plan.put(
                RecordKey::AssignmentRevision(*workload_id),
                Record::ExecutionRevision(revision),
            );
            plan.put(key, Record::AssignmentNode(node.node_id));
            if let Some(hold) = hold {
                ephemeral::consume_hold(&mut plan, reader, node.node_id, hold)?;
            }
            Ok(plan)
        }
        Mutation::SetPlacementHold {
            node,
            expected_revision,
            hold,
        } => {
            let mut value = current_node(reader, *node)?;
            let mut ledger = node_ledger(reader, node.node_id)?;
            expect_version(ledger.revision, Some(*expected_revision))?;
            if value.cluster.state != NodeState::Active
                && !(value.cluster.state == NodeState::Removed && hold.fenced)
            {
                return Err(ErrorCode::NodeNotActive.into());
            }
            if value.cluster.placement.fenced
                && !hold.fenced
                && !ingress::claimed_assignments(reader, *node)?.is_empty()
            {
                return Err(ErrorCode::IngressWithdrawalPending.into());
            }
            if value.cluster.placement == *hold {
                return Ok(Plan::new(Applied::Empty));
            }
            value.cluster.placement = *hold;
            ledger.revision = ledger.revision.checked_add(1).ok_or(StoreError::Corrupt)?;
            // A committed fenced hold is the control plane's confirmation that
            // the old node is excluded. Removal alone carries no such proof.
            let mut released = Vec::new();
            // Admission and snapshot validation keep ordinary reservations
            // within MAX_NODE_RESERVATIONS. Failover claims are exempt, so the
            // ledger has no fixed size: this loop clears it in full whatever
            // its length, because refusing a committed fence would stop Raft
            // apply on every member while the rows themselves are consistent.
            // Only a mismatched assignment index is corrupt.
            if hold.fenced {
                for &workload in ledger.reservations.keys() {
                    let key = RecordKey::AssignmentNode(workload);
                    if reader.get(&key)? != Some(Record::AssignmentNode(node.node_id)) {
                        return Err(StoreError::Corrupt.into());
                    }
                    released.push(key);
                }
                ledger.reservations.clear();
            }
            let mut plan = write_ledger(value, ledger, at)?;
            if hold.draining {
                permanent::drain(&mut plan, reader, *node)?;
            }
            if hold.fenced {
                permanent::fence(&mut plan, reader, *node)?;
                project_network::fence(&mut plan, reader, *node)?;
                ingress::fence(&mut plan, reader, *node)?;
            }
            let mut returned = ephemeral::HeldReturn::default();
            for key in released {
                let RecordKey::AssignmentNode(workload) = key else {
                    return Err(StoreError::Corrupt.into());
                };
                ephemeral::fence_lease(&mut plan, &mut returned, reader, workload, *node)?;
                plan.put(RecordKey::AssignmentRevision(workload), Record::Pruned);
                plan.put(RecordKey::PermanentReservation(workload), Record::Pruned);
                plan.put(key, Record::Pruned);
            }
            returned.write(&mut plan);
            Ok(plan)
        }
        Mutation::Unassign {
            node,
            expected_revision,
            workload_id,
        } => {
            if reader
                .get(&RecordKey::EphemeralAssignment(*workload_id))?
                .is_some()
            {
                return Err(ErrorCode::EphemeralTransition.into());
            }
            permanent::ensure_permanent_stopped(reader, *workload_id)?;
            unassign(reader, *node, *workload_id, *expected_revision, at)
        }
        _ => Err(StoreError::Corrupt.into()),
    }
}

pub(in crate::apply) fn write_ledger(
    mut value: Node,
    ledger: CapacityLedger,
    at: Timestamp,
) -> Decision<Plan> {
    let id = value.id;
    value.cluster.ledger_revision = ledger.revision;
    value.cluster.over_committed =
        ledger.over_committed(value.cluster.budgets, value.inventory.capacity());
    let mut plan = write_node(value, at)?;
    plan.put(
        RecordKey::CapacityLedger(id),
        Record::CapacityLedger(ledger),
    );
    Ok(plan)
}

pub(in crate::apply) fn ephemeral_assign(
    reader: &impl Reader,
    identity: Identity,
    command: &CommandV2,
    expected: &EphemeralAdmission,
    lease_id: Uuid,
    request: PlacementRequest,
) -> Decision<Plan> {
    prepare(
        reader,
        identity,
        command,
        &Mutation::Assign {
            node: expected.node,
            expected_revision: expected.expected_revision,
            workload_id: lease_id,
            request,
            slot: None,
        },
    )
}

pub(in crate::apply) fn ephemeral_unassign(
    reader: &impl Reader,
    node: NodeActor,
    workload_id: Uuid,
    at: Timestamp,
) -> Decision<Plan> {
    let ledger = node_ledger(reader, node.node_id)?;
    if !ledger.reservations.contains_key(&workload_id) {
        return Err(StoreError::Corrupt.into());
    }
    unassign(reader, node, workload_id, ledger.revision, at)
}

fn unassign(
    reader: &impl Reader,
    node: NodeActor,
    workload_id: Uuid,
    revision: Version,
    at: Timestamp,
) -> Decision<Plan> {
    let value = current_node(reader, node)?;
    let mut ledger = node_ledger(reader, node.node_id)?;
    ledger.release(workload_id, revision)?;
    if ledger.revision == revision {
        return Ok(Plan::new(Applied::Empty));
    }
    let key = RecordKey::AssignmentNode(workload_id);
    if reader.get(&key)? != Some(Record::AssignmentNode(node.node_id)) {
        return Err(StoreError::Corrupt.into());
    }
    let mut plan = write_ledger(value, ledger, at)?;
    plan.put(key, Record::Pruned);
    plan.put(RecordKey::AssignmentRevision(workload_id), Record::Pruned);
    plan.put(RecordKey::PermanentReservation(workload_id), Record::Pruned);
    project_network::retire_member(&mut plan, reader, node, workload_id)?;
    Ok(plan)
}
