use canaveral_domain::*;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
struct Golden {
    commands: Vec<Command>,
    outcomes: Vec<Outcome>,
}

fn samples() -> Golden {
    let id = Uuid::from_u128(1);
    let project = ProjectScope {
        organisation_id: id,
        project_id: id,
    };
    let object = Object {
        collection: Collection::ProjectKeys { project },
        id,
    };
    let name = "fixture".to_owned();
    let at = 100;
    let version = 1;
    let expires_at = 1000;
    let inventory = NodeInventory {
        platform: HostPlatform::Linux,
        architecture: "aarch64".to_owned(),
        disk: None,
        os_name: None,
        os_version: None,
        virtualisation: None,
        health: None,
        logical_cpus: 2,
        memory_bytes: 4096,
        gpu_memory_bytes: None,
        reported_at: at,
    };
    let state = OrganisationState::Active;
    let mut bytes = [0; 32];
    for (index, byte) in bytes.iter_mut().enumerate() {
        *byte = index as u8;
    }
    let verifier: Verifier = serde_json::from_value(serde_json::json!(bytes)).unwrap();
    let setup = SetupGrant {
        id,
        verifier,
        expires_at,
    };
    let password: PasswordHash =
        serde_json::from_value(serde_json::json!("fixture-phc-placeholder")).unwrap();
    let remote_service = Object {
        collection: Collection::Permanent {
            project,
            resource_kind: PermanentKind::Service,
        },
        id,
    };
    let controller = NodeActor {
        node_id: id,
        incarnation: 1,
    };
    let remote_node = NodeActor {
        node_id: Uuid::from_u128(2),
        incarnation: 2,
    };
    let remote_work = PermanentWork {
        object: remote_service,
        replica: 0,
        permit: ReportPermit {
            id: 9,
            generation: 1,
            reservation_revision: Some(5),
            node: remote_node,
            protection: PermanentProtection::Local,
        },
    };
    let image = RegistryBlob {
        digest: format!("sha256:{}", "ab".repeat(32)),
        size: 1337,
        media_type: "application/vnd.oci.image.manifest.v1+json".into(),
    };
    let time = PlacementTime {
        boot: id,
        elapsed_nanos: 1_500,
    };
    let remote = |action| {
        (
            Actor::Internal,
            Mutation::RemotePlacement {
                controller,
                time,
                action: Box::new(action),
            },
        )
    };
    let remote_report = |result| {
        remote(RemotePlacement::Report {
            progress: RemoteProgress {
                work: remote_work,
                sequence: 3,
                result,
            },
            enrolment_key: "fixture-enrolled-public-key".into(),
        })
    };
    let position = LeasePosition {
        term: 1,
        index: 2,
        leader: id,
    };
    let execution = ProtectedExecution {
        installation_id: id,
        workload_id: id,
        node: NodeActor {
            node_id: id,
            incarnation: 1,
        },
        generation: 1,
        execution_generation: id,
        epoch: LEASE_EPOCH,
        boot_origin: id,
        supervisor_origin: 1,
    };
    let route = Object {
        collection: Collection::Permanent {
            project,
            resource_kind: PermanentKind::Route,
        },
        id,
    };
    let ingress_member = Object {
        collection: Collection::ProjectMembers { project },
        id,
    };
    let session = Actor::Session(verifier);
    let listener_address = "192.0.2.1".parse().unwrap();
    let wrapped_key = WrappedHostnameKey {
        version: 1,
        nonce: [1; 12],
        ciphertext: vec![5; 48],
    };
    let proof = HostnameVerification {
        generation: 1,
        result: HostnameProofResult::Matched,
        observed_at: 99,
        verifier: controller,
    };
    let mutations = [
        (
            session,
            Mutation::SetHostnameLimits {
                limits: HostnameLimits::default(),
            },
        ),
        (
            session,
            Mutation::SetSharedWebListeners {
                node_id: remote_node.node_id,
                listeners: SharedWebListeners {
                    addresses: vec![listener_address],
                    ports: vec![80, 443],
                },
            },
        ),
        (
            session,
            Mutation::ClaimHostname {
                route,
                route_generation: 1,
                nodes: vec![remote_node.node_id],
            },
        ),
        (
            session,
            Mutation::VerifyHostname {
                route,
                verification: Some(proof),
                ownership_epoch: 1,
            },
        ),
        (session, Mutation::WithdrawHostname { route }),
        (
            Actor::Node(remote_node),
            Mutation::ObserveHostnameNode {
                route,
                generation: 1,
                node: remote_node,
                identity_revision: Some(3),
                withdrawn: true,
            },
        ),
        (
            Actor::Internal,
            Mutation::RefreshHostnameProof {
                route,
                verification: proof,
                ownership_epoch: 1,
            },
        ),
        (
            Actor::Internal,
            Mutation::AuthorizeHostnameServing {
                route,
                generation: 1,
                node: remote_node,
                deadline: 120,
            },
        ),
        (
            Actor::Internal,
            Mutation::BeginHostnameOrder {
                route,
                generation: 1,
                attempt_id: id,
            },
        ),
        (
            Actor::Internal,
            Mutation::FinishHostnameOrder {
                route,
                generation: 1,
                attempt_id: id,
            },
        ),
        (
            Actor::Internal,
            Mutation::CheckHostnameWrappingKey {
                check: HostnameWrappingKeyCheck::Present([9; 32]),
            },
        ),
        (
            Actor::Internal,
            Mutation::UpdateHostnameAcmeAccount {
                environment: AcmeEnvironment::Staging,
                expected_revision: 0,
                update: HostnameAcmeAccountUpdate::Prepare {
                    key: wrapped_key.clone(),
                },
            },
        ),
        (
            Actor::Internal,
            Mutation::UpdateHostnameOrder {
                route,
                generation: 1,
                attempt_id: id,
                expected_revision: 5,
                update: HostnameOrderUpdate::DispatchFinalise { key: wrapped_key },
            },
        ),
        (
            Actor::Internal,
            Mutation::UpdateHostnameOrder {
                route,
                generation: 1,
                attempt_id: id,
                expected_revision: 2,
                update: HostnameOrderUpdate::PublishChallenge {
                    authority_order: "https://example.com/orders/1".into(),
                    response: HostnameChallengeResponse::new(
                        "A".repeat(22),
                        format!("{}.{}", "A".repeat(22), "B".repeat(43)),
                    )
                    .unwrap(),
                },
            },
        ),
        (
            session,
            Mutation::SetIngressLimits {
                limits: IngressLimits::default(),
            },
        ),
        (
            session,
            Mutation::SetIngressAddresses {
                node_id: remote_node.node_id,
                addresses: vec![listener_address],
            },
        ),
        (
            session,
            Mutation::SetIngressDelegation {
                project,
                ranges: vec![IngressPortRange {
                    first: 9000,
                    last: 9100,
                }],
            },
        ),
        (
            session,
            Mutation::SetIngressPermission {
                member: ingress_member,
                allowed: true,
            },
        ),
        (
            session,
            Mutation::PublishIngress {
                route,
                route_generation: 1,
                binds: vec![IngressBind {
                    node_id: remote_node.node_id,
                    addresses: vec![listener_address],
                }],
            },
        ),
        (session, Mutation::WithdrawIngress { route }),
        (
            Actor::Node(remote_node),
            Mutation::IssueIngressProjection {
                node: remote_node,
                identity_revision: 3,
                challenge_ack: Some(1),
                observations: vec![IngressObservation {
                    listener: IngressRetirement {
                        route,
                        generation: 1,
                    },
                    state: IngressRuntimeState::ProjectConnectionShareExhausted,
                }]
                .into(),
            },
        ),
        (
            Actor::Node(remote_node),
            Mutation::ConfirmIngressWithdrawal {
                route,
                node: remote_node,
                identity_revision: Some(3),
                generation: 1,
            },
        ),
        remote(RemotePlacement::AttestMesh {
            node: remote_node,
            identity_revision: 3,
            expires_at: 105,
            observed: time,
        }),
        remote(RemotePlacement::ResolveImages {
            object: remote_service,
            generation: 1,
            images: Some(
                [(
                    id,
                    RegistryImageDescriptor {
                        name: RegistryRepository {
                            registry: "registry.example".into(),
                            repository: "fixture/hello".into(),
                        },
                        root: image.clone(),
                        manifest: image,
                        platform: RegistryPlatform::Arm64,
                    },
                )]
                .into(),
            ),
        }),
        remote(RemotePlacement::Reserve {
            object: remote_service,
            replica: 0,
            generation: 1,
            node: remote_node,
            ledger_revision: 4,
        }),
        remote(RemotePlacement::Offer {
            object: remote_service,
            replica: 0,
            generation: 1,
            node: remote_node,
        }),
        remote(RemotePlacement::Release {
            object: remote_service,
            replica: 0,
        }),
        remote(RemotePlacement::ActivateNetwork {
            project: remote_service.collection.project().unwrap(),
            node: remote_node,
            generation: 1,
            range_base: "10.161.0.0".parse().unwrap(),
            range_prefix: 24,
        }),
        remote(RemotePlacement::ReleaseNetworkAddress {
            project: remote_service.collection.project().unwrap(),
            node: remote_node,
            generation: 1,
            retirement: 2,
        }),
        remote(RemotePlacement::ReleaseNetwork {
            project: remote_service.collection.project().unwrap(),
            node: remote_node,
            generation: 1,
        }),
        remote_report(RemoteResult::Exited {
            container: 0,
            exit_status: 2,
        }),
        remote_report(RemoteResult::Probe {
            sample: ServiceProbeReport {
                version: 1,
                container: 0,
                sequence: 1,
                passed: true,
            },
        }),
        remote_report(RemoteResult::Absent),
        (
            Actor::ProjectKey(verifier),
            Mutation::IssueLeaseKey {
                scope: LeaseScope {
                    project,
                    request_id: id,
                    lease_id: id,
                },
                generation: 1,
                previous: None,
                verifier,
            },
        ),
        (
            Actor::ProjectKey(verifier),
            Mutation::IssueLeaseKey {
                scope: LeaseScope {
                    project,
                    request_id: id,
                    lease_id: id,
                },
                generation: 1,
                previous: Some(Fingerprint::of(verifier.as_bytes())),
                verifier,
            },
        ),
        (
            Actor::Internal,
            Mutation::AdvanceClock {
                expected_at: at,
                elapsed_seconds: 1,
            },
        ),
        (
            Actor::Internal,
            Mutation::AdmitProtectedExecution {
                admission: LeaseAdmission {
                    binding: LeaseBinding::Vm,
                    execution,
                    permit_id: 1,
                    admission: position,
                    required_revocation: 1,
                    roster: position,
                    voter_keys_digest: [1; 32],
                },
            },
        ),
        (
            Actor::Internal,
            Mutation::AdmitProtectedExecution {
                admission: LeaseAdmission {
                    execution: ProtectedExecution {
                        workload_id: permanent_assignment(remote_work.object, remote_work.replica),
                        node: remote_work.node(),
                        ..execution
                    },
                    binding: LeaseBinding::Container {
                        work: remote_work,
                        launch: Fingerprint::of(b"fixture-launch"),
                    },
                    permit_id: remote_work.permit.id,
                    admission: position,
                    required_revocation: 1,
                    roster: position,
                    voter_keys_digest: [1; 32],
                },
            },
        ),
        (
            Actor::Internal,
            Mutation::RenewProtectedExecution {
                committing_term: 1,
                renewal: LeaseRenewal {
                    execution,
                    permit_id: 1,
                    admission: position,
                    required_revocation: 1,
                    roster: position,
                    voter_keys_digest: [1; 32],
                    challenge: 1,
                    sent_nanos: 100,
                    duration_nanos: LEASE_DURATION_NS,
                    term_floor: 1,
                },
            },
        ),
        (
            Actor::Internal,
            Mutation::RetireProtectedExecution {
                execution_generation: id,
            },
        ),
        (
            Actor::Internal,
            Mutation::Initialise {
                installation_id: id,
                node_id: id,
                installation_name: name.clone(),
                node_name: name.clone(),
                inventory: inventory.clone(),
                operator_setup: setup.clone(),
            },
        ),
        (
            Actor::Internal,
            Mutation::RefreshOperatorSetup {
                setup: setup.clone(),
            },
        ),
        (
            Actor::Node(NodeActor {
                node_id: id,
                incarnation: 1,
            }),
            Mutation::ObserveHost {
                received_at: 100,
                node: NodeActor {
                    node_id: id,
                    incarnation: 1,
                },
                previous_revision: 0,
                inventory: inventory.clone(),
            },
        ),
        (
            Actor::Node(NodeActor {
                node_id: id,
                incarnation: 1,
            }),
            Mutation::ReportInventory {
                node_id: id,
                incarnation: 1,
                inventory: NodeInventory {
                    disk: Some(DiskInventory {
                        total_bytes: 4096,
                        available_bytes: 2048,
                    }),
                    os_name: Some("Linux".to_owned()),
                    os_version: Some("1".to_owned()),
                    virtualisation: Some(VirtualisationInventory {
                        kvm: Some(true),
                        apple_virtualization: None,
                        nested: None,
                        windows_uefi: None,
                        windows_vtpm: None,
                    }),
                    health: Some(NodeHealth {
                        healthy: true,
                        reported_at: at,
                    }),
                    ..inventory.clone()
                },
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::EditInstallation { name: name.clone() },
        ),
        (
            Actor::Session(verifier),
            Mutation::EditNode {
                node_id: id,
                incarnation: 1,
                name: name.clone(),
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::CreateOrganisation {
                organisation_id: id,
                name: name.clone(),
                first_owner_id: id,
                setup: Some(setup.clone()),
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::CreateOrganisation {
                organisation_id: id,
                name: name.clone(),
                first_owner_id: id,
                setup: None,
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::EditOrganisation {
                organisation_id: id,
                state,
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::CreateOrganisationMember {
                organisation_id: id,
                member_id: id,
                role: OrganisationRole::Owner,
                setup: setup.clone(),
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::EditOrganisationMember {
                organisation_id: id,
                member_id: id,
                role: OrganisationRole::Member,
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::IssueSetup {
                organisation_id: id,
                member_id: id,
                setup: setup.clone(),
                note: Some("For a new member".into()),
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::IssueFirstOwnerSetup {
                organisation_id: id,
                setup,
                note: None,
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::CreateProject {
                project,
                name: name.clone(),
                first_owner_id: id,
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::EditProject {
                project,
                name: name.clone(),
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::CreateProjectMember {
                project,
                member_id: id,
                organisation_member_id: id,
                role: ProjectRole::Viewer,
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::EditProjectMember {
                project,
                member_id: id,
                role: ProjectRole::Member,
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::CreateProjectKey {
                project,
                key_id: id,
                name: name.clone(),
                actions: vec![KeyAction::ProjectRead],
                verifier,
            },
        ),
        (Actor::Session(verifier), Mutation::Delete { object }),
        (
            Actor::Session(verifier),
            Mutation::EditMe {
                display_name: name.clone(),
            },
        ),
        (
            Actor::Setup(verifier),
            Mutation::RedeemSetup {
                account_id: id,
                display_name: name.clone(),
                password,
            },
        ),
        (Actor::Session(verifier), Mutation::AcceptSetup { verifier }),
        (
            Actor::Internal,
            Mutation::SignIn {
                account_id: id,
                checked_version: version,
                session_id: id,
                verifier,
                expires_at,
            },
        ),
        (Actor::Session(verifier), Mutation::SignOut),
    ];
    let node = NodeActor {
        node_id: id,
        incarnation: 1,
    };
    let roles = NodeRoles {
        control: true,
        host: [HostRole::Vm].into_iter().collect(),
    };
    let budgets = NodeBudgets::default();
    let ca = PublicControlCa::from_base64(include_str!("fixtures/control-ca-1.b64")).unwrap();
    let issuer = ControlCaIssuer {
        node_id: id,
        ca_fingerprint: ca.fingerprint().to_owned(),
    };
    let public = PublicNodeIdentity {
        certificate_fingerprint: Some("fingerprint".into()),
        certificate_issuer: Some(issuer.clone()),
        mesh_public_key: "public".into(),
        enrolment_public_key: None,
        endpoints: vec!["endpoint".into()],
        revision: 1,
    };
    let cluster_mutations = [
        (
            Actor::Session(verifier),
            Mutation::ConfigureNode {
                tenancy: None,
                node,
                name: None,
                roles: Some(roles.clone()),
                budgets: Some(budgets),
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::SetNodeDefaults {
                roles: roles.clone(),
                budgets,
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::CreateJoinToken {
                id,
                verifier,
                ttl_seconds: Some(900),
                name: None,
                roles: Some(roles.clone()),
            },
        ),
        (Actor::Session(verifier), Mutation::RevokeJoinToken { id }),
        (
            Actor::Join(verifier),
            Mutation::EnrolNode {
                node_id: id,
                previous_incarnation: None,
                name: "fixture".into(),
                inventory: inventory.clone(),
                mesh_public_key: "public".into(),
                enrolment_public_key: Some("enrolled-public-key".into()),
                endpoints: vec!["endpoint".into()],
            },
        ),
        (
            Actor::Node(node),
            Mutation::ActivateNode {
                node,
                certificate_fingerprint: "fingerprint".into(),
                certificate_issuer: issuer.clone(),
                control_ca: Some(ca.clone()),
            },
        ),
        (
            Actor::Node(node),
            Mutation::PublishControlCa {
                node,
                ca: ca.clone(),
                enrolment_public_key: Some("bootstrap-public-key".into()),
            },
        ),
        (
            Actor::Node(node),
            Mutation::ReplaceNodeEnrolmentKey {
                node,
                previous_key: "enrolled-public-key".into(),
                replacement_key: "other-public-key".into(),
            },
        ),
        (
            Actor::Node(node),
            Mutation::ConfirmControlSet {
                node,
                confirmation: ControlSetConfirmation {
                    epoch: 1,
                    term: 1,
                    index: 3,
                    leader: node.node_id,
                    voter_sets: vec![[node.node_id].into_iter().collect()],
                },
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::RemoveNode { node, force: true },
        ),
        (
            Actor::Node(node),
            Mutation::RotateNodeIdentity {
                node,
                identity: public,
            },
        ),
        (
            Actor::Node(node),
            Mutation::Assign {
                node,
                expected_revision: 1,
                workload_id: id,
                request: PlacementRequest {
                    organisation_id: Some(id),
                    workload_kind: WorkloadKind::General,
                    preemptible: false,
                    bucket: Bucket::Permanent,
                    architecture: "aarch64".into(),
                    role: HostRole::Vm,
                    resources: Resources {
                        cpu_millicores: 100,
                        ..Resources::default()
                    },
                    failover: false,
                    required_node: Some(id),
                    excluded_nodes: Default::default(),
                },
                slot: None,
            },
        ),
        (
            Actor::Node(node),
            Mutation::SetPlacementHold {
                node,
                expected_revision: 2,
                hold: PlacementHold {
                    fenced: true,
                    draining: false,
                },
            },
        ),
        (
            Actor::Node(node),
            Mutation::Unassign {
                node,
                expected_revision: 2,
                workload_id: id,
            },
        ),
        (
            Actor::Node(node),
            Mutation::AssignPermanent {
                object: Object {
                    collection: Collection::Permanent {
                        project: ProjectScope {
                            organisation_id: id,
                            project_id: id,
                        },
                        resource_kind: PermanentKind::Vm,
                    },
                    id,
                },
                replica: 0,
                generation: 1,
                node,
                expected_revision: 2,
            },
        ),
    ];
    let spec = EphemeralSpec {
        kind: EphemeralKind::LinuxSandbox,
        image: "fixture:1".into(),
        image_source: ImageSource::Installation,
        architecture: "aarch64".into(),
        workload_kind: WorkloadKind::General,
        resources: Resources {
            cpu_millicores: 10,
            ..Resources::default()
        },
        duration_seconds: 600,
        access: Default::default(),
        priority: 1,
        preemptible: true,
        queue_deadline: 500,
    };
    let ephemeral_mutations = [
        (
            Actor::Node(node),
            Mutation::NoticeEphemeralPreemption {
                trigger: EphemeralPreemption::Failover {
                    node,
                    workload_id: id,
                    expected_revision: 3,
                    request: PlacementRequest {
                        architecture: "aarch64".into(),
                        role: HostRole::Vm,
                        bucket: Bucket::Permanent,
                        resources: Resources {
                            cpu_millicores: 100,
                            ..Default::default()
                        },
                        failover: true,
                        organisation_id: None,
                        workload_kind: WorkloadKind::General,
                        preemptible: false,
                        required_node: Some(id),
                        excluded_nodes: Default::default(),
                    },
                },
            },
        ),
        (
            Actor::Node(node),
            Mutation::CancelEphemeralPreemption {
                node,
                workload_id: id,
                hold_id: id,
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::SetEphemeralCeiling {
                organisation_id: id,
                policy: EphemeralPolicy::default(),
            },
        ),
        (
            Actor::Node(node),
            Mutation::FailEphemeral {
                project,
                request_id: id,
                generation: 7,
                lease_id: id,
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::SetEphemeralPolicy {
                scope: EphemeralScope::Project { project },
                policy: EphemeralPolicy::default(),
            },
        ),
        (
            Actor::ProjectKey(verifier),
            Mutation::SubmitEphemeral {
                project,
                request_id: id,
                spec: spec.clone(),
            },
        ),
        (
            Actor::ProjectKey(verifier),
            Mutation::CancelEphemeral {
                project,
                request_id: id,
                generation: 7,
            },
        ),
        (
            Actor::Node(node),
            Mutation::AdmitEphemeral {
                expected: EphemeralAdmission {
                    project,
                    request_id: id,
                    generation: 7,
                    node,
                    expected_revision: 3,
                },
                lease_id: id,
            },
        ),
        (
            Actor::Node(node),
            Mutation::ReadyEphemeral {
                project,
                request_id: id,
                generation: 7,
                lease_id: id,
            },
        ),
        (
            Actor::ProjectKey(verifier),
            Mutation::RenewEphemeral {
                project,
                request_id: id,
                generation: 7,
                deadline: expires_at,
            },
        ),
        (
            Actor::ProjectKey(verifier),
            Mutation::ReleaseEphemeral {
                project,
                request_id: id,
                generation: 7,
            },
        ),
        (
            Actor::Node(node),
            Mutation::ExpireEphemeral {
                project,
                request_id: id,
                generation: 7,
            },
        ),
        (
            Actor::Node(node),
            Mutation::NoticeEphemeralPreemption {
                trigger: EphemeralPreemption::HigherPriority {
                    project,
                    request_id: id,
                    generation: 7,
                },
            },
        ),
        (
            Actor::Node(node),
            Mutation::FinishEphemeralPreemption {
                project,
                request_id: id,
                generation: 7,
                lease_id: id,
                hold_id: id,
            },
        ),
        (
            Actor::Node(node),
            Mutation::DestroyEphemeral {
                project,
                request_id: id,
                generation: 7,
                lease_id: id,
            },
        ),
    ];
    let relative = (
        Actor::Internal,
        Mutation::RelativeTime {
            seconds: None,
            mutation: Box::new(Mutation::SignIn {
                account_id: id,
                checked_version: version,
                session_id: id,
                verifier,
                expires_at: 0,
            }),
        },
    );
    let vm_spec = PermanentSpec {
        schema_version: 1,
        name: "fixture-vm".into(),
        workload: PermanentConfig::Vm(VmSpec {
            architecture: "x86_64".into(),
            resources: Resources {
                cpu_millicores: 100,
                ..Default::default()
            },
            boot: VmBoot::Linux {
                image: ImageRef { id },
            },
            volumes: vec![VolumeRef { id }],
            secrets: vec![SecretRef { id }],
        }),
    };
    let service_spec = PermanentSpec {
        schema_version: 1,
        name: "fixture-service".into(),
        workload: PermanentConfig::Service(ServiceSpec {
            architecture: "aarch64".into(),
            replicas: 3,
            containers: vec![
                ServiceContainer {
                    name: "web".into(),
                    image: ImageRef { id },
                    resources: Resources {
                        cpu_millicores: 100,
                        ..Default::default()
                    },
                    ports: vec![ServicePort {
                        name: "http".into(),
                        port: 8080,
                    }],
                    health_check: Some(HealthCheck {
                        port: "http".into(),
                        interval_seconds: 10,
                        timeout_seconds: 2,
                        failure_threshold: 3,
                        success_threshold: 2,
                    }),
                    restart_policy: RestartPolicy::OnFailure,
                    volumes: vec![],
                    secrets: vec![],
                    command: None,
                    args: None,
                },
                ServiceContainer {
                    name: "client".into(),
                    image: ImageRef { id },
                    resources: Resources {
                        cpu_millicores: 100,
                        ..Default::default()
                    },
                    ports: vec![],
                    health_check: None,
                    restart_policy: RestartPolicy::Never,
                    volumes: vec![],
                    secrets: vec![],
                    command: Some(vec!["/bin/wget".into()]),
                    args: Some(vec![
                        "-q".into(),
                        "-O-".into(),
                        "http://svc.cnv:8080/".into(),
                    ]),
                },
            ],
        }),
    };
    let route_spec = PermanentSpec {
        schema_version: 1,
        name: "fixture-route".into(),
        workload: PermanentConfig::Route(RouteSpec {
            listener: RouteListener::Https {
                hostname: "fixture.example".into(),
            },
            backend: RouteBackend::Service {
                service_id: id,
                port: "http".into(),
            },
            audience: RouteAudience::MeshOnly,
        }),
    };
    let permanent_object = Object {
        collection: Collection::Permanent {
            project,
            resource_kind: PermanentKind::Vm,
        },
        id,
    };
    let report = ReplicaReport {
        permit_id: 1,
        replica: 0,
        generation: 1,
        sequence: 2,
        state: ReplicaState::Stopped,
        exits: 1,
        restarts: 0,
        stop_evidence: Some(StopEvidence::ExitConfirmed),
    };
    let work = PermanentWork {
        object: permanent_object,
        replica: 0,
        permit: ReportPermit {
            id: 1,
            generation: 1,
            node,
            reservation_revision: Some(2),
            protection: PermanentProtection::Local,
        },
    };
    let permanent_mutations = [
        (
            Actor::Node(node),
            Mutation::SetPermanentProtection {
                object: permanent_object,
                protection: PermanentProtection::FailoverProtected,
            },
        ),
        (
            Actor::Node(node),
            Mutation::UpdatePermanentRun {
                work,
                update: PermanentRunUpdate::Track { retiring: true },
            },
        ),
        (
            Actor::Node(node),
            Mutation::UpdatePermanentRun {
                work,
                update: PermanentRunUpdate::MarkDispatched {
                    operation_id: work.object.id,
                    unstarted: true,
                },
            },
        ),
        (
            Actor::Node(node),
            Mutation::UpdatePermanentRun {
                work,
                update: PermanentRunUpdate::Hold(PermanentHold::Destroy),
            },
        ),
        (
            Actor::Node(node),
            Mutation::UpdatePermanentRun {
                work,
                update: PermanentRunUpdate::Resolve(PermanentResolution::Operator),
            },
        ),
        (
            Actor::Node(node),
            Mutation::UpdatePermanentRun {
                work,
                update: PermanentRunUpdate::Observe(PermanentObservation {
                    sequence: 4,
                    exits: 1,
                    restarts: 0,
                    state: PermanentObservationState::Absent,
                    uncertain_if_live: false,
                }),
            },
        ),
        (
            Actor::Node(node),
            Mutation::UpdatePermanentRun {
                work,
                update: PermanentRunUpdate::Observe(PermanentObservation {
                    sequence: 5,
                    exits: 0,
                    restarts: 0,
                    state: PermanentObservationState::Indeterminate {
                        reason: PermanentHold::Observe,
                    },
                    uncertain_if_live: false,
                }),
            },
        ),
        (
            Actor::Node(node),
            Mutation::UpdatePermanentRun {
                work,
                update: PermanentRunUpdate::Cleaned,
            },
        ),
        (
            Actor::Node(node),
            Mutation::FencePermanentExecution {
                object: permanent_object,
                replica: 0,
                permit_id: 1,
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::CreatePermanent {
                object: permanent_object,
                spec: Box::new(vm_spec.clone()),
                manager: PermanentManager::Direct,
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::EditPermanent {
                object: permanent_object,
                patch: serde_json::json!({"name":"edited"}),
                manager: PermanentManager::Stack { id },
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::DeletePermanent {
                object: permanent_object,
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::ManagePermanent {
                object: permanent_object,
                manager: PermanentManager::Stack { id },
            },
        ),
        (
            Actor::Node(node),
            Mutation::PermitPermanentReport {
                object: permanent_object,
                replica: 0,
                generation: 1,
                node,
            },
        ),
        (
            Actor::Node(node),
            Mutation::Assign {
                node,
                expected_revision: 3,
                workload_id: permanent_assignment(permanent_object, 0),
                request: PlacementRequest {
                    organisation_id: Some(id),
                    workload_kind: WorkloadKind::IsolatedService,
                    preemptible: false,
                    bucket: Bucket::Permanent,
                    architecture: "aarch64".into(),
                    role: HostRole::Container,
                    resources: Resources {
                        cpu_millicores: 200,
                        ..Resources::default()
                    },
                    failover: false,
                    required_node: Some(id),
                    excluded_nodes: Default::default(),
                },
                slot: Some(PermanentSlot {
                    object: permanent_object,
                    replica: 0,
                    generation: 1,
                }),
            },
        ),
        (
            Actor::Node(node),
            Mutation::ReportPermanent {
                object: permanent_object,
                report: report.clone(),
            },
        ),
        (
            Actor::Node(node),
            Mutation::ConfirmPermanentRemoval {
                object: permanent_object,
            },
        ),
    ];
    let service_object = Object {
        collection: Collection::Permanent {
            project,
            resource_kind: PermanentKind::Service,
        },
        ..permanent_object
    };
    let service_work = PermanentWork {
        object: service_object,
        ..work
    };
    let service_mutations = [
        Mutation::FinishServiceScaleDown {
            object: service_object,
            replica: 2,
        },
        Mutation::ReportServiceProbe {
            work: service_work,
            report: ServiceProbeReport {
                version: 1,
                container: 0,
                sequence: 5,
                passed: true,
            },
        },
        Mutation::RefreshServiceReadiness { work: service_work },
    ]
    .map(|mutation| (Actor::Node(node), mutation));
    let volume = volume_object(project, id);
    let volume_spec = VolumeSpec {
        size_bytes: 4096,
        placement: VolumePlacement::Scheduled,
    };
    let dispatch = VolumeDispatch {
        operation_id: 1,
        engine_generation: 1,
        engine_consumer: id,
        generation: 2,
        epoch: 2,
        consumer: Some(work),
        operation: VolumeOperation::ResolveDetach { proof_id: id },
        proof_id: Some(id),
        size_bytes: None,
    };
    let storage_mutations = [
        (
            Actor::Session(verifier),
            Mutation::CreateVolume {
                object: volume,
                spec: volume_spec,
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::GrowVolume {
                object: volume,
                size_bytes: 8192,
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::DeleteVolume { object: volume },
        ),
        (
            Actor::Node(node),
            Mutation::AllocateVolume {
                object: volume,
                copy_id: id,
                node,
                expected_ledger: 1,
            },
        ),
        (Actor::Node(node), Mutation::GrantVolumeAttachments { work }),
        (
            Actor::Node(node),
            Mutation::RefreshPermanentVolumes {
                object: work.object,
                replica: 0,
            },
        ),
        (
            Actor::Node(node),
            Mutation::BeginVolumeOperation {
                object: volume,
                copy_id: id,
                generation: 2,
                epoch: 2,
                operation: dispatch.operation,
            },
        ),
        (
            Actor::Node(node),
            Mutation::BeginVolumeOperation {
                object: volume,
                copy_id: id,
                generation: 2,
                epoch: 2,
                operation: VolumeOperation::Attach {
                    exposure: VolumeExposure::Path,
                },
            },
        ),
        (
            Actor::Node(node),
            Mutation::ReportVolume {
                object: volume,
                report: VolumeReport {
                    operation_id: 1,
                    copy_id: id,
                    generation: 2,
                    epoch: 2,
                    consumer: Some(work),
                    sequence: 3,
                    event: VolumeEvent::Detached { proof_id: Some(id) },
                },
            },
        ),
        (
            Actor::Node(node),
            Mutation::ReportVolume {
                object: volume,
                report: VolumeReport {
                    operation_id: 2,
                    copy_id: id,
                    generation: 2,
                    epoch: 2,
                    consumer: Some(work),
                    sequence: 4,
                    event: VolumeEvent::Refused {
                        reason: VolumeRefusal::NeverAttached,
                    },
                },
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::DiscardVolumeCopy {
                object: volume,
                copy_id: id,
                epoch: 2,
            },
        ),
        (
            Actor::Session(verifier),
            Mutation::ClearVolumeHold {
                object: volume,
                copy_id: id,
                epoch: 2,
            },
        ),
    ];
    let commands = mutations
        .into_iter()
        .chain(cluster_mutations)
        .chain(ephemeral_mutations)
        .chain([relative])
        .chain(permanent_mutations)
        .chain(service_mutations)
        .chain(storage_mutations)
        .map(|(actor, mutation)| {
            Command::V2(CommandV2 {
                actor,
                at,
                operation: Some(Operation {
                    id,
                    fingerprint: Fingerprint::of(b"canonical fixture"),
                }),
                if_match: Some(version),
                mutation,
            })
        })
        .collect();

    let vm_variant = |architecture: &str, boot: VmBoot| {
        let mut spec = vm_spec.clone();
        let PermanentConfig::Vm(vm) = &mut spec.workload else {
            unreachable!()
        };
        vm.architecture = architecture.into();
        vm.boot = boot;
        spec
    };
    let macos = vm_variant(
        "aarch64",
        VmBoot::Macos {
            image: ImageRef { id },
        },
    );
    let windows = vm_variant(
        "x86_64",
        VmBoot::Windows {
            install_media: ImageRef { id },
            uefi: true,
            vtpm: true,
        },
    );
    let permanent_resources = [vm_spec, macos, windows, service_spec, route_spec].map(|spec| {
        Resource::Permanent(Box::new(PermanentResource {
            id,
            project,
            spec,
            version,
            generation: 1,
            state: PermanentState::Desired,
            managed_by: PermanentManager::Stack { id },
            drift: Some(PermanentManager::Direct),
            observed: vec![report.clone()],
            conditions: [
                PermanentConditionType::ReferenceUnresolved.condition(),
                PermanentConditionType::ManagementDrift.condition(),
            ]
            .into_iter()
            .collect(),
            replica_steps: Vec::new(),
            ingress_routes: Vec::new(),
        }))
    });
    let resources = [
        Resource::Volume(Box::new(Volume {
            id,
            project,
            version,
            generation: 2,
            spec: volume_spec,
            state: VolumeState::Desired,
            observed: Some(VolumeObservation {
                copy_id: id,
                size_bytes: Some(4096),
                attached: false,
            }),
            conditions: vec![VolumeCondition::DetachUnconfirmed],
        })),
        Resource::NodeDefaults(NodeDefaults {
            roles,
            budgets,
            version,
        }),
        Resource::JoinToken(JoinToken {
            id,
            name: Some("fixture".into()),
            roles: None,
            state: JoinTokenState::Used,
            used_by: Some(id),
            created_at: at,
            expires_at,
            version,
        }),
        Resource::Installation(Installation {
            id,
            name: name.clone(),
            created_at: at,
            version,
        }),
        Resource::Node(Node {
            cluster: Box::new(NodeCluster {
                control_ca: Some(ca),
                identity: PublicNodeIdentity {
                    certificate_fingerprint: Some("fingerprint".into()),
                    certificate_issuer: Some(issuer),
                    ..PublicNodeIdentity::default()
                },
                ..NodeCluster::default()
            }),
            id,
            name: name.clone(),
            created_at: at,
            version,
            inventory,
        }),
        Resource::Organisation(Organisation {
            id,
            name: name.clone(),
            state,
            created_at: at,
            version,
            member_count: 2,
            project_count: 3,
            owner_setup: OwnerSetup::Complete,
        }),
        Resource::OrganisationMember(OrganisationMember {
            id,
            organisation_id: id,
            account_id: Some(id),
            display_name: None,
            role: OrganisationRole::Owner,
            created_at: at,
            version,
        }),
        Resource::Project(Project {
            id,
            project,
            name: name.clone(),
            created_at: at,
            version,
        }),
        Resource::ProjectMember(ProjectMember {
            id,
            project,
            organisation_member_id: id,
            display_name: None,
            role: ProjectRole::Owner,
            created_at: at,
            version,
        }),
        Resource::ProjectKey(ProjectKey {
            id,
            project,
            name: name.clone(),
            actions: vec![KeyAction::ProjectRead],
            created_at: at,
            version,
        }),
        Resource::SetupAudit(SetupAudit {
            id,
            organisation_id: id,
            member_id: id,
            created_by: id,
            redeemed_by: Some(id),
            created_at: at,
            expires_at,
            redeemed_at: Some(at + 1),
            note: None,
            version,
        }),
        Resource::Account(Account {
            id,
            display_name: name,
            operator: false,
            created_at: at,
            version,
        }),
    ];
    let outcomes = resources
        .into_iter()
        .chain(permanent_resources)
        .map(Applied::Resource)
        .chain([EphemeralState::Waiting, EphemeralState::Admitted, EphemeralState::Ready, EphemeralState::Released, EphemeralState::Expired, EphemeralState::PreemptionNotice, EphemeralState::Preempted, EphemeralState::Destroyed, EphemeralState::Cancelled, EphemeralState::DeadlinePassed, EphemeralState::Refused].into_iter().map(|state| {
            let lease = match state {
                EphemeralState::Waiting | EphemeralState::Cancelled | EphemeralState::DeadlinePassed | EphemeralState::Refused => None,
                _ => Some(EphemeralLease { id, node, admitted_at: at, deadline: issuer_deadline(at, 600).unwrap(), max_deadline: issuer_deadline(at, 3600).unwrap(),
                    notice_deadline: (state == EphemeralState::PreemptionNotice).then_some(issuer_deadline(at, 15).unwrap()),
                    ended_as: match state { EphemeralState::Released | EphemeralState::Expired | EphemeralState::Preempted => Some(state), EphemeralState::Destroyed => Some(EphemeralState::Released), _ => None },
                    notice_from: None,
                    notice_hold: (state == EphemeralState::PreemptionNotice).then_some(id),
                    fenced: false })
            };
            let value = serde_json::from_value(serde_json::json!({ "id": id, "generation": 7, "project": project, "spec": spec, "createdAt": at, "version": version, "state": state, "refusal": (state == EphemeralState::Refused).then_some(ErrorCode::EphemeralQuota), "lease": lease, "sequence": 0, "submittedTurn": 0 })).unwrap();
            Applied::Resource(Resource::Ephemeral(Box::new(value)))
        }))
        .chain([
            Applied::Session(Session {
                id,
                account_id: id,
                created_at: at,
                expires_at,
            }),
            Applied::EphemeralHold(Some(EphemeralHoldGrant { node_id: id, hold_id: id, expires_at: issuer_deadline(at, 60).unwrap(), notices: vec![EphemeralNotice { project, request_id: id, generation: 7, lease_id: id, node, hold_id: id, deadline: issuer_deadline(at, 15).unwrap() }] })),
            Applied::EphemeralHold(None),
            Applied::PermanentPermit(ReportPermit { id: 1, reservation_revision: Some(2), node, generation: 1, protection: PermanentProtection::Local }),
            Applied::PermanentReceipt { version: 1 },
            Applied::IngressProjection(Box::new(IngressProjection {
                version: INGRESS_PROJECTION_VERSION, node: remote_node, revision: 1, clock: at, grant_deadline: at + 35,
                hostname_challenges: Vec::new(),
                hostname_http: Vec::new(),
                hostname_https: Vec::new(),
                limits: IngressLimits::default(), publications: Vec::new(), preparations: vec![IngressPreparation { listener: IngressRetirement { route, generation: 1 }, assignment_id: id, source: "10.128.0.2".parse().unwrap(), source_slice_generation: 1 }], withdrawals: vec![IngressRetirement { route, generation: 1 }],
            })),
            Applied::IngressStatus(IngressStatus {
                route_id: id,
                port: Some(9000),
                claim_generation: Some(1),
                state: IngressState::Pending,
                reason: IngressReason::ListenerPending,
            }),
            Applied::VolumeDispatch(dispatch),
            Applied::Recorded { version: 4 },
            Applied::PermanentVersionConflict { version: 2 },
            Applied::EphemeralPolicyChanged { waiting: 1, held: 2 },
            Applied::Timed { outcome: Box::new(Applied::Empty), expires_at: issuer_deadline(at, 900).unwrap() },
            Applied::Empty,
        ])
        .chain(
            ErrorCode::ALL
                .iter()
                .copied()
                .filter(|code| *code != ErrorCode::LossRetentionFull)
                .map(Applied::Rejected),
        )
        .map(Outcome::from)
        .collect();
    Golden { commands, outcomes }
}

#[test]
fn command_roundtrip() {
    let fixture = samples();
    // One entry per line keeps the versioned golden format reviewable.
    let commands = fixture
        .commands
        .iter()
        .map(serde_json::to_string)
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .join(",\n    ");
    let outcomes = fixture
        .outcomes
        .iter()
        .map(serde_json::to_string)
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
        .join(",\n    ");
    let encoded = format!(
        "{{\n  \"commands\": [\n    {commands}\n  ],\n  \"outcomes\": [\n    {outcomes}\n  ]\n}}\n"
    );
    if std::env::var_os("CANAVERAL_UPDATE_GOLDEN").is_some() {
        std::fs::write(
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/command_v2.json"),
            &encoded,
        )
        .unwrap();
        return;
    }
    assert!(serde_json::to_string(&Outcome::from(Applied::Rejected(
        ErrorCode::LossRetentionFull
    )))
    .is_err());
    assert!(serde_json::from_str::<Outcome>(
        r#"{"version":"1","outcome":{"kind":"rejected","value":"loss_retention_full"}}"#
    )
    .is_err());
    let golden = include_str!("command_v2.json");
    assert_eq!(encoded, golden);
    assert_eq!(serde_json::from_str::<Golden>(golden).unwrap(), fixture);
    for mut command in serde_json::from_str::<serde_json::Value>(golden).unwrap()["commands"]
        .as_array()
        .unwrap()
        .iter()
        .cloned()
    {
        let action = &command["command"]["mutation"]["action"];
        if !action.is_null() {
            assert_eq!(
                serde_json::from_value::<PredecessorStep>(action.clone()).is_err(),
                matches!(
                    action["step"].as_str(),
                    Some(
                        "release"
                            | "release_network"
                            | "release_network_address"
                            | "activate_network"
                    )
                )
            );
        }
        let result = &command["command"]["mutation"]["action"]["progress"]["result"];
        if !result.is_null() {
            let absent = result["state"] == "absent";
            assert_eq!(
                serde_json::from_value::<PredecessorResult>(result.clone()).is_err(),
                absent
            );
        }
        let binding = command["command"]["mutation"]["admission"]["binding"].clone();
        if !binding.is_null() {
            let container = binding["kind"] == "container";
            assert_eq!(
                serde_json::from_value::<PredecessorBinding>(binding).is_err(),
                container
            );
            if container {
                let mut predecessor = command.clone();
                predecessor["command"]["mutation"]["admission"]["binding"]
                    .as_object_mut()
                    .unwrap()
                    .remove("launch")
                    .unwrap();
                assert!(serde_json::from_value::<Command>(predecessor).is_err());
            }
        }
        let admission = &mut command["command"]["mutation"]["admission"];
        if let Some(fields) = admission.as_object_mut() {
            assert!(fields.remove("binding").is_some());
            assert!(serde_json::from_value::<Command>(command).is_err());
        }
    }
    assert!(serde_json::from_str::<Command>(r#"{"version":"1","command":{}}"#).is_err());
    assert!(serde_json::from_str::<Outcome>(r#"{"version":"2","outcome":{}}"#).is_err());
}

/// Raft format 27 decoders for content that format 28 changed. They must
/// refuse the new absent result, the launch-bound container admission and
/// the deleting replica release step.
/// The additive service `command` and `args` fields have no such content
/// refusal, so the snapshot, frame and ALPN identities change with them.
#[derive(Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
#[allow(dead_code)]
enum PredecessorResult {
    Accepted,
    Started,
    Probe { sample: serde_json::Value },
    Exited { container: u16, exit_status: u32 },
    Refused { reason: serde_json::Value },
    Unknown,
}

#[derive(Deserialize)]
#[serde(tag = "step", rename_all = "snake_case")]
#[allow(dead_code)]
enum PredecessorStep {
    AttestMesh(serde_json::Map<String, serde_json::Value>),
    ResolveImages(serde_json::Map<String, serde_json::Value>),
    Reserve(serde_json::Map<String, serde_json::Value>),
    Offer(serde_json::Map<String, serde_json::Value>),
    Report(serde_json::Map<String, serde_json::Value>),
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
#[allow(dead_code)]
enum PredecessorBinding {
    Vm,
    Container { work: serde_json::Value },
}

#[test]
fn hostname_verification_command_golden() {
    let json = concat!(
        r#"{"version":"2","command":{"actor":{"kind":"internal"},"at":100,"operation":null,"ifMatch":null,"mutation":{"kind":"refresh_hostname_proof","route":{"collection":{"kind":"permanent","project":{"organisationId":"00000000-0000-0000-0000-000000000001","projectId":"00000000-0000-0000-0000-000000000002"},"resourceKind":"route"},"id":"00000000-0000-0000-0000-000000000003"},"#,
        r#""verification":{"generation":7,"result":"matched","observedAt":99,"verifier":{"nodeId":"00000000-0000-0000-0000-000000000004","incarnation":2}},"ownershipEpoch":5}}}"#,
    );
    let command: Command = serde_json::from_str(json).unwrap();
    let Command::V2(ref envelope) = command;
    assert!(matches!(
        envelope.mutation,
        Mutation::RefreshHostnameProof {
            verification: HostnameVerification {
                result: HostnameProofResult::Matched,
                generation: 7,
                ..
            },
            ownership_epoch: 5,
            ..
        }
    ));
    assert_eq!(serde_json::to_string(&command).unwrap(), json);
}
