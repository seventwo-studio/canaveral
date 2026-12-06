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
    let mutations = [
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
            Actor::Internal,
            Mutation::ReportInventory {
                node_id: id,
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
    let commands = mutations
        .into_iter()
        .map(|(actor, mutation)| {
            Command::V1(CommandV1 {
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

    let resources = [
        Resource::Installation(Installation {
            id,
            name: name.clone(),
            created_at: at,
            version,
        }),
        Resource::Node(Node {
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
        .map(Applied::Resource)
        .chain([
            Applied::Session(Session {
                id,
                account_id: id,
                created_at: at,
                expires_at,
            }),
            Applied::Empty,
        ])
        .chain(ErrorCode::ALL.iter().copied().map(Applied::Rejected))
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
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/command_v1.json"),
            &encoded,
        )
        .unwrap();
        return;
    }
    let golden = include_str!("command_v1.json");
    assert_eq!(encoded, golden);
    assert_eq!(serde_json::from_str::<Golden>(golden).unwrap(), fixture);
    assert!(serde_json::from_str::<Command>(r#"{"version":"2","command":{}}"#).is_err());
    assert!(serde_json::from_str::<Outcome>(r#"{"version":"2","outcome":{}}"#).is_err());
}
