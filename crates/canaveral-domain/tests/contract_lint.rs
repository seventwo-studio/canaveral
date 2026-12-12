use canaveral_domain::{
    authorise, Action, ErrorCode, Organisation, OrganisationProjection, OrganisationRole,
    OrganisationState, OwnerSetup, Principal, ProjectRole, Visibility, HTTP_ROUTES,
    OPERATOR_ORGANISATION_FIELDS,
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

const CONTRACT: &str = include_str!("../../../api/openapi.yaml");

#[derive(Deserialize)]
struct Rule {
    action: Action,
    actors: Vec<String>,
    scope: String,
}

struct Actor {
    name: &'static str,
    principal: Principal,
}

fn session(organisation: Option<OrganisationRole>, project: Option<ProjectRole>) -> Principal {
    Principal::Session {
        operator: false,
        organisation,
        project,
    }
}

fn actors() -> Vec<Actor> {
    let member = Some(OrganisationRole::Member);
    [
        (
            "operator",
            Principal::Session {
                operator: true,
                organisation: None,
                project: None,
            },
        ),
        (
            "organisation_owner",
            session(Some(OrganisationRole::Owner), None),
        ),
        ("project_owner", session(member, Some(ProjectRole::Owner))),
        ("member", session(member, Some(ProjectRole::Member))),
        ("viewer", session(member, Some(ProjectRole::Viewer))),
        ("foreign_organisation_owner", session(None, None)),
        (
            "project_key",
            Principal::ProjectKey {
                in_project: true,
                project_read: true,
                ephemeral_use: true,
                permanent_write: false,
            },
        ),
        (
            "other_project_key",
            Principal::ProjectKey {
                in_project: false,
                project_read: true,
                ephemeral_use: true,
                permanent_write: false,
            },
        ),
        (
            "key_without_action",
            Principal::ProjectKey {
                in_project: true,
                project_read: false,
                ephemeral_use: false,
                permanent_write: false,
            },
        ),
        (
            "permanent_key",
            Principal::ProjectKey {
                in_project: true,
                project_read: false,
                ephemeral_use: false,
                permanent_write: true,
            },
        ),
        ("unauthenticated", Principal::Anonymous),
        ("revoked_session", Principal::RevokedSession),
        ("usable_setup", Principal::Setup { usable: true }),
        ("expired_setup", Principal::Setup { usable: false }),
        ("used_setup", Principal::Setup { usable: false }),
        ("node", Principal::Node),
        ("lease_key", Principal::LeaseKey),
    ]
    .into_iter()
    .map(|(name, principal)| Actor { name, principal })
    .collect()
}

fn validate_references(root: &Value, value: &Value) {
    match value {
        Value::Object(object) => {
            if let Some(reference) = object.get("$ref") {
                let reference = reference.as_str().unwrap();
                let pointer = reference
                    .strip_prefix('#')
                    .expect("contract references are local");
                assert!(
                    root.pointer(pointer).is_some(),
                    "unresolved reference {reference}"
                );
            }
            for child in object.values() {
                validate_references(root, child);
            }
        }
        Value::Array(values) => values
            .iter()
            .for_each(|value| validate_references(root, value)),
        _ => {}
    }
}

fn string_set(value: &Value) -> BTreeSet<&str> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|value| value.as_str().unwrap())
        .collect()
}

fn internal_problem(code: ErrorCode) -> Option<&'static str> {
    match code {
        ErrorCode::UntrustedCertificateIssuer => Some("EnrolmentProblem"),
        ErrorCode::ReservationLimitExceeded
        | ErrorCode::NodeOverCommitted
        | ErrorCode::NodeTenancyMismatch
        | ErrorCode::PlatformMismatch
        | ErrorCode::MacosGuestLimit
        | ErrorCode::PreemptionRequired
        | ErrorCode::NoEligibleNode
        | ErrorCode::NodeAffinityMismatch
        | ErrorCode::NodeExcluded
        | ErrorCode::NodeFenced
        | ErrorCode::NodeDraining
        | ErrorCode::NoRole
        | ErrorCode::ArchitectureMismatch
        | ErrorCode::InsufficientCpu
        | ErrorCode::InsufficientMemory
        | ErrorCode::InsufficientDisk
        | ErrorCode::InsufficientGpuMemory
        | ErrorCode::InsufficientFailoverReserve
        | ErrorCode::AssignmentAlreadyReserved => Some("PlacementProblem"),
        _ => None,
    }
}

#[test]
fn contract_lint() {
    let contract: Value = serde_yaml_ng::from_str(CONTRACT).unwrap();
    assert_eq!(contract["openapi"], "3.1.0");
    assert_eq!(contract["servers"][0]["url"], "/api/v1");
    validate_references(&contract, &contract);
    assert_eq!(
        string_set(&contract["components"]["schemas"]["ErrorCode"]["enum"]),
        ErrorCode::ALL.iter().map(|code| code.code()).collect()
    );
    for code in ErrorCode::ALL {
        if internal_problem(*code).is_some() || *code == ErrorCode::EnrolmentUnavailable {
            continue;
        }
        let schema = &contract["components"]["responses"][format!("Problem{}", code.status())]
            ["content"]["application/problem+json"]["schema"];
        assert_eq!(schema["allOf"][0]["$ref"], "#/components/schemas/Problem");
        assert_eq!(
            schema["allOf"][1]["properties"]["status"]["const"],
            code.status()
        );
        assert_eq!(
            string_set(&schema["allOf"][1]["properties"]["code"]["enum"]),
            ErrorCode::ALL
                .iter()
                .filter(|candidate| candidate.status() == code.status()
                    && internal_problem(**candidate).is_none()
                    && **candidate != ErrorCode::EnrolmentUnavailable)
                .map(|candidate| candidate.code())
                .collect()
        );
    }

    let actors = actors();
    let mut routes: BTreeMap<_, _> = HTTP_ROUTES
        .iter()
        .map(|route| ((route.method.to_owned(), route.template.to_owned()), route))
        .collect();
    assert_eq!(routes.len(), HTTP_ROUTES.len(), "duplicate domain route");
    let mut ids = BTreeSet::new();
    let mut covered_statuses = BTreeSet::new();
    for (path, operations) in contract["paths"].as_object().unwrap() {
        for (method, operation) in operations.as_object().unwrap() {
            if method == "parameters" {
                continue;
            }
            assert!(matches!(
                method.as_str(),
                "get" | "put" | "post" | "patch" | "delete"
            ));
            let route = routes
                .remove(&(method.to_ascii_uppercase(), path.clone()))
                .unwrap_or_else(|| panic!("no domain route for {method} {path}"));
            assert_eq!(operation["x-domain-binding"], route.binding);
            let id = operation["operationId"].as_str().expect("operation ID");
            assert!(
                !id.is_empty() && ids.insert(id),
                "duplicate operation ID {id}"
            );
            assert!(
                operation["summary"]
                    .as_str()
                    .is_some_and(|summary| !summary.is_empty()),
                "{id}"
            );
            let responses = operation["responses"].as_object().unwrap();
            if matches!(id, "redeemSetup" | "watchResources") {
                assert_eq!(
                    responses["429"]["$ref"],
                    "#/components/responses/Problem429"
                );
                assert_eq!(
                    contract["components"]["responses"]["Problem429"]["headers"]["Retry-After"]
                        ["schema"]["type"],
                    "integer"
                );
            }
            assert!(
                responses
                    .keys()
                    .any(|status| status.starts_with('2') || status == "101"),
                "{id}"
            );
            let required_statuses: &[&str] = if id == "watchResources" {
                assert!(!responses.contains_key("401"));
                assert!(!responses.contains_key("404"));
                assert!(!responses.contains_key("410"));
                &["400", "403", "426", "429", "500", "503"]
            } else if matches!(
                id,
                "getCapabilities" | "invokeCapability" | "streamCapabilities"
            ) {
                assert!(!responses.contains_key("401"));
                &["403", "404", "500", "503"]
            } else if route.binding.starts_with("NodeLocal::")
                || matches!(
                    id,
                    "listGrantCandidates"
                        | "getNodeUsage"
                        | "getJoinMaterial"
                        | "getNodeDefaults"
                        | "setNodeDefaults"
                        | "rotateNodeIdentity"
                        | "removeNode"
                        | "listJoinTokens"
                        | "createJoinToken"
                        | "revokeJoinToken"
                )
            {
                &["400", "404", "500", "503"]
            } else {
                &["400", "401", "403", "404", "500", "503"]
            };
            assert!(responses.contains_key("408"), "{id} missing 408");
            for &status in required_statuses {
                assert!(responses.contains_key(status), "{id} missing {status}");
            }
            for (status, response) in responses {
                if status.starts_with(['4', '5']) {
                    let component = if id == "getJoinMaterial" && status == "503" {
                        "JoinMaterialUnavailable".to_owned()
                    } else {
                        format!("Problem{status}")
                    };
                    assert_eq!(
                        response["$ref"],
                        format!("#/components/responses/{component}")
                    );
                    covered_statuses.insert(status.parse::<u16>().unwrap());
                }
            }

            let params: Vec<_> = operation["parameters"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|param| param["$ref"].as_str())
                .collect();
            assert_eq!(
                params.contains(&"#/components/parameters/OperationId"),
                method != "get" && id != "invokeCapability",
                "{id}"
            );
            assert_eq!(
                params.contains(&"#/components/parameters/IfMatch"),
                method == "patch"
                    || (method == "delete" && id != "signOut")
                    || matches!(
                        id,
                        "manageVm" | "manageService" | "manageRoute" | "verifyHostname"
                    ),
                "{id}"
            );
            let rules: Vec<Rule> =
                serde_json::from_value(operation["x-authorization"].clone()).unwrap();
            assert_eq!(
                rules.iter().map(|rule| rule.action).collect::<Vec<_>>(),
                route.actions
            );
            for rule in rules {
                assert!(matches!(
                    rule.scope.as_str(),
                    "visible" | "installation" | "organisation" | "project"
                ));
                assert!(
                    rule.actors
                        .iter()
                        .all(|actor| actors.iter().any(|fixture| fixture.name == actor)),
                    "{id}"
                );
                for actor in &actors {
                    let expected = rule.actors.iter().any(|allowed| allowed == actor.name);
                    let visibility = if rule.scope != "visible"
                        && matches!(
                            actor.name,
                            "foreign_organisation_owner"
                                | "other_project_key"
                                | "key_without_action"
                        ) {
                        Visibility::Hidden
                    } else {
                        Visibility::Visible
                    };
                    let result = authorise(actor.principal, rule.action, visibility);
                    assert_eq!(
                        result.is_ok(),
                        expected,
                        "{method} {path}, {:?}, {}",
                        rule.action,
                        actor.name
                    );
                    if !expected && visibility == Visibility::Hidden {
                        assert_eq!(result, Err(ErrorCode::NotFound), "{id}, {}", actor.name);
                    }
                }
            }
        }
    }
    assert!(routes.is_empty(), "domain-only routes: {routes:?}");
    assert_eq!(
        covered_statuses,
        ErrorCode::ALL.iter().map(|code| code.status()).collect()
    );
    assert_eq!(
        contract["paths"]["/watch"]["get"]["x-websocket-message"]["$ref"],
        "#/components/schemas/WatchMessage"
    );
    let schema = &contract["components"]["schemas"]["Organisation"];
    let keys: BTreeSet<_> = schema["properties"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    let expected: BTreeSet<_> = OPERATOR_ORGANISATION_FIELDS.iter().copied().collect();
    assert_eq!(keys, expected);
    let value = serde_json::to_value(OrganisationProjection::from(Organisation {
        id: Uuid::nil(),
        name: "Test organisation".into(),
        state: OrganisationState::Active,
        created_at: 1,
        version: 3,
        member_count: 7,
        project_count: 2,
        owner_setup: OwnerSetup::Pending,
    }))
    .unwrap();
    assert_eq!(
        value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect::<BTreeSet<_>>(),
        expected
    );
}

#[test]
fn project_use_requires_member_or_owner() {
    for actor in actors() {
        assert_eq!(
            authorise(actor.principal, Action::UseProject, Visibility::Visible).is_ok(),
            matches!(actor.name, "project_owner" | "member"),
            "{}",
            actor.name
        );
    }
}

/// Check the JSON Schema vocabulary used by the resource, frame and problem
/// schemas. Unknown validation keywords fail so extending a schema cannot
/// silently weaken this test.
fn conforms(root: &Value, schema: &Value, value: &Value) -> bool {
    for (keyword, constraint) in schema.as_object().expect("schema object") {
        let passed = match keyword.as_str() {
            "$ref" => conforms(
                root,
                root.pointer(constraint.as_str().unwrap().strip_prefix('#').unwrap())
                    .unwrap(),
                value,
            ),
            "type" => match constraint.as_str().unwrap() {
                "object" => value.is_object(),
                "array" => value.is_array(),
                "string" => value.is_string(),
                "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
                "boolean" => value.is_boolean(),
                "null" => value.is_null(),
                kind => panic!("unsupported type {kind}"),
            },
            "const" => value == constraint,
            "enum" => constraint.as_array().unwrap().contains(value),
            "anyOf" => constraint
                .as_array()
                .unwrap()
                .iter()
                .any(|child| conforms(root, child, value)),
            "allOf" => constraint
                .as_array()
                .unwrap()
                .iter()
                .all(|child| conforms(root, child, value)),
            "oneOf" => {
                constraint
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|child| conforms(root, child, value))
                    .count()
                    == 1
            }
            "required" => constraint
                .as_array()
                .unwrap()
                .iter()
                .all(|name| value.get(name.as_str().unwrap()).is_some()),
            "additionalProperties" => {
                constraint == true
                    || value.as_object().is_some_and(|object| {
                        object
                            .keys()
                            .all(|name| schema["properties"].get(name).is_some())
                    })
            }
            "properties" => constraint.as_object().unwrap().iter().all(|(name, child)| {
                value
                    .get(name)
                    .is_none_or(|value| conforms(root, child, value))
            }),
            "items" => value
                .as_array()
                .is_some_and(|items| items.iter().all(|item| conforms(root, constraint, item))),
            "minimum" => value
                .as_u64()
                .is_some_and(|n| n >= constraint.as_u64().unwrap()),
            "maximum" => value
                .as_u64()
                .is_some_and(|n| n <= constraint.as_u64().unwrap()),
            "minLength" => value
                .as_str()
                .is_some_and(|s| s.chars().count() >= constraint.as_u64().unwrap() as usize),
            "maxLength" => value
                .as_str()
                .is_some_and(|s| s.chars().count() <= constraint.as_u64().unwrap() as usize),
            "minItems" => value
                .as_array()
                .is_some_and(|a| a.len() >= constraint.as_u64().unwrap() as usize),
            "maxItems" => value
                .as_array()
                .is_some_and(|a| a.len() <= constraint.as_u64().unwrap() as usize),
            "uniqueItems" => {
                constraint == false
                    || value.as_array().is_some_and(|a| {
                        a.iter()
                            .enumerate()
                            .all(|(index, item)| !a[..index].contains(item))
                    })
            }
            "format" => match constraint.as_str().unwrap() {
                "uuid" => value.as_str().is_some_and(|s| Uuid::parse_str(s).is_ok()),
                "uri" => value
                    .as_str()
                    .is_some_and(|s| s.contains(':') && !s.chars().any(char::is_whitespace)),
                format => panic!("unsupported format {format}"),
            },
            "pattern" => match constraint.as_str().unwrap() {
                "^[a-f0-9]{64}$" => value.as_str().is_some_and(|s| {
                    s.len() == 64
                        && s.bytes()
                            .all(|ch| ch.is_ascii_hexdigit() && !ch.is_ascii_uppercase())
                }),
                r"[^\s]" => value
                    .as_str()
                    .is_some_and(|s| s.chars().any(|ch| !ch.is_whitespace())),
                "^urn:canaveral:problem:[a-z_]+$" => value
                    .as_str()
                    .and_then(|s| s.strip_prefix("urn:canaveral:problem:"))
                    .is_some_and(|s| {
                        !s.is_empty() && s.bytes().all(|ch| ch.is_ascii_lowercase() || ch == b'_')
                    }),
                "^[a-z0-9](?:[a-z0-9-]*[a-z0-9])?$" => value.as_str().is_some_and(|s| {
                    !s.is_empty()
                        && !s.starts_with('-')
                        && !s.ends_with('-')
                        && s.bytes()
                            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
                }),
                pattern => panic!("unsupported pattern {pattern}"),
            },
            "multipleOf" => value
                .as_u64()
                .zip(constraint.as_u64())
                .is_some_and(|(value, divisor)| divisor != 0 && value.is_multiple_of(divisor)),
            "description" | "default" | "readOnly" | "contentEncoding" | "contentMediaType" => true,
            other => panic!("unsupported schema keyword {other}"),
        };
        if !passed {
            return false;
        }
    }
    true
}

#[test]
fn resource_event_and_problem_samples_match_the_contract() {
    use canaveral_domain::{
        Applied, Change, ChangeRecord, Collection, Cursor, Me, Object, Outcome, PermanentKind,
        Problem, Resource, Subject, WatchMessage, WatchRefusal,
    };
    let root: Value = serde_yaml_ng::from_str(CONTRACT).unwrap();
    let golden: Value = serde_json::from_str(include_str!("command_v2.json")).unwrap();
    let schemas = &root["components"]["schemas"];
    let mut seen = BTreeSet::new();
    let object = |collection, id| Subject::Object(Object { collection, id });
    let cursor = "sealed-fixture".to_owned();
    for outcome in golden["outcomes"].as_array().unwrap() {
        let Outcome::V1(Applied::Resource(mut resource)) =
            serde_json::from_value(outcome.clone()).unwrap()
        else {
            continue;
        };
        match &mut resource {
            Resource::OrganisationMember(member) => {
                member.display_name = Some("Test account".into());
                let mut pending = member.clone();
                pending.account_id = None;
                pending.display_name = None;
                let body = Resource::OrganisationMember(pending).api_body().unwrap();
                assert!(body["displayName"].is_null());
                assert!(conforms(&root, &schemas["OrganisationMember"], &body));
            }
            Resource::ProjectMember(member) => member.display_name = Some("Test account".into()),
            Resource::SetupAudit(audit) => audit.note = Some("For a new member".into()),
            _ => {}
        }
        let (schema, subject) = match &resource {
            Resource::NodeDefaults(_) | Resource::JoinToken(_) => {
                let schema = if matches!(resource, Resource::NodeDefaults(_)) {
                    "NodeDefaults"
                } else {
                    "JoinToken"
                };
                assert!(seen.insert(schema));
                assert!(conforms(
                    &root,
                    &schemas[schema],
                    &resource.api_body().unwrap()
                ));
                continue;
            }
            Resource::Installation(_) => ("Installation", Subject::Installation),
            Resource::Node(value) => ("Node", object(Collection::Nodes, value.id)),
            Resource::Organisation(value) => {
                ("Organisation", object(Collection::Organisations, value.id))
            }
            Resource::OrganisationMember(value) => (
                "OrganisationMember",
                object(
                    Collection::OrganisationMembers {
                        organisation_id: value.organisation_id,
                    },
                    value.id,
                ),
            ),
            Resource::Project(value) => (
                "Project",
                object(
                    Collection::Projects {
                        organisation_id: value.project.organisation_id,
                    },
                    value.id,
                ),
            ),
            Resource::ProjectMember(value) => (
                "ProjectMember",
                object(
                    Collection::ProjectMembers {
                        project: value.project,
                    },
                    value.id,
                ),
            ),
            Resource::ProjectKey(value) => (
                "ProjectKey",
                object(
                    Collection::ProjectKeys {
                        project: value.project,
                    },
                    value.id,
                ),
            ),
            Resource::Permanent(value) => (
                match value.spec.kind() {
                    PermanentKind::Vm => "VmResource",
                    PermanentKind::Service => "ServiceResource",
                    PermanentKind::Route => "RouteResource",
                },
                object(
                    Collection::Permanent {
                        project: value.project,
                        resource_kind: value.spec.kind(),
                    },
                    value.id,
                ),
            ),
            Resource::Ephemeral(value) => (
                "EphemeralRequest",
                object(
                    Collection::Ephemeral {
                        project: value.project,
                    },
                    value.id,
                ),
            ),
            Resource::SetupAudit(value) => (
                "SetupAudit",
                object(
                    Collection::SetupCredentials {
                        organisation_id: value.organisation_id,
                    },
                    value.id,
                ),
            ),
            Resource::Volume(value) => (
                "VolumeResource",
                Subject::Object(canaveral_domain::volume_object(value.project, value.id)),
            ),
            Resource::Account(value) => {
                let me = Me {
                    account: value.clone(),
                    memberships: vec![],
                };
                assert!(conforms(
                    &root,
                    &schemas["Me"],
                    &serde_json::to_value(me).unwrap()
                ));
                ("Account", Subject::Account(value.id))
            }
        };
        seen.insert(schema);
        let body = resource.api_body().unwrap();
        assert!(conforms(&root, &schemas[schema], &body), "{schema}: {body}");
        if matches!(schema, "OrganisationMember" | "ProjectMember") {
            assert_eq!(
                schemas[schema]["properties"]["displayName"]["readOnly"],
                true
            );
            assert_eq!(body["displayName"], "Test account");
            let mut unnamed = body.clone();
            unnamed.as_object_mut().unwrap().remove("displayName");
            assert!(!conforms(&root, &schemas[schema], &unnamed));
            for suffix in ["Put", "Patch"] {
                assert!(
                    schemas[format!("{schema}{suffix}")]["properties"]["displayName"].is_null()
                );
            }
        }
        let list = resource.api_list_body().unwrap();
        let list_schema = match schema {
            "Organisation" => Some("OrganisationListItem"),
            "Node" | "OrganisationMember" | "Project" | "ProjectMember" | "ProjectKey" => {
                Some(schema)
            }
            _ => None,
        };
        if let Some(schema) = list_schema {
            assert!(conforms(&root, &schemas[schema], &list), "{schema}: {list}");
            assert_eq!(list["version"], resource.version());
        }
        let record = ChangeRecord {
            cursor: Cursor(1),
            subject,
            change: Change::Upsert { resource },
        };
        if let Some(frame) = WatchMessage::change(record, cursor.clone()).unwrap() {
            let frame = serde_json::to_value(frame).unwrap();
            assert!(
                conforms(&root, &schemas["WatchMessage"], &frame),
                "{schema}: {frame}"
            );
        } else {
            assert_eq!(schema, "Account");
        }
    }
    assert_eq!(
        seen,
        BTreeSet::from([
            "EphemeralRequest",
            "VmResource",
            "VolumeResource",
            "ServiceResource",
            "RouteResource",
            "Installation",
            "Node",
            "NodeDefaults",
            "JoinToken",
            "Organisation",
            "OrganisationMember",
            "Project",
            "ProjectMember",
            "ProjectKey",
            "SetupAudit",
            "Account"
        ])
    );
    let frame = WatchMessage::change(
        ChangeRecord {
            cursor: Cursor(2),
            subject: object(
                Collection::Projects {
                    organisation_id: Uuid::nil(),
                },
                Uuid::nil(),
            ),
            change: Change::Delete { version: 2 },
        },
        cursor.clone(),
    )
    .unwrap()
    .unwrap();
    for frame in [frame, WatchMessage::checkpoint(cursor)] {
        assert!(conforms(
            &root,
            &schemas["WatchMessage"],
            &serde_json::to_value(frame).unwrap()
        ));
    }
    for code in ErrorCode::ALL {
        let value = serde_json::to_value(Problem::from(*code)).unwrap();
        let response = if let Some(schema) = internal_problem(*code) {
            &schemas[schema]
        } else if *code == ErrorCode::EnrolmentUnavailable {
            &root["components"]["responses"]["JoinMaterialUnavailable"]["content"]
                ["application/problem+json"]["schema"]
        } else {
            &root["components"]["responses"][format!("Problem{}", code.status())]["content"]
                ["application/problem+json"]["schema"]
        };
        assert!(conforms(&root, response, &value), "{}", code.code());
    }
    let refusals = &root["paths"]["/watch"]["get"]["x-websocket-refusals"];
    assert_eq!(refusals.as_object().unwrap().len(), 4);
    for refusal in [
        WatchRefusal::Unauthenticated,
        WatchRefusal::NoAccess,
        WatchRefusal::CursorExpired,
        WatchRefusal::StoreUnavailable,
    ] {
        let code = refusal.error_code();
        assert_eq!(refusals[refusal.close_code().to_string()], code.code());
        let frame = serde_json::to_value(WatchMessage::problem(refusal)).unwrap();
        assert!(
            conforms(&root, &schemas["WatchMessage"], &frame),
            "{}",
            code.code()
        );
    }
    let candidate = canaveral_domain::GrantCandidate {
        membership_id: Uuid::nil(),
        display_name: "Test account".to_owned(),
    };
    let body = serde_json::json!({"items": [candidate], "nextCursor": null});
    assert!(conforms(&root, &schemas["GrantCandidatePage"], &body));
}

#[test]
fn permanent_additive_responses_and_architecture_principle() {
    let root: Value = serde_yaml_ng::from_str(CONTRACT).unwrap();
    let golden: Value = serde_json::from_str(include_str!("command_v2.json")).unwrap();
    let mut vm = golden["outcomes"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|value| {
            let outcome: canaveral_domain::Outcome = serde_json::from_value(value.clone()).ok()?;
            let canaveral_domain::Outcome::V1(canaveral_domain::Applied::Resource(
                resource @ canaveral_domain::Resource::Permanent(_),
            )) = outcome
            else {
                return None;
            };
            let body = resource.api_body().ok()?;
            (body["spec"]["workload"]["kind"] == "vm").then_some(body)
        })
        .unwrap();
    for pointer in [
        "",
        "/spec",
        "/spec/workload",
        "/spec/workload/config",
        "/spec/workload/config/boot",
        "/observed/0",
        "/conditions/0",
    ] {
        vm.pointer_mut(pointer)
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert("futureField".into(), Value::Bool(true));
    }
    let schema = &root["components"]["schemas"]["VmResource"];
    assert!(conforms(&root, schema, &vm));
    vm["spec"]["schemaVersion"] = Value::String("1".into());
    assert!(!conforms(&root, schema, &vm));

    let architecture = include_str!("../../../docs/architecture.md");
    assert!(architecture.contains("6. **Declared, then reconciled.** Every permanent resource"));
    assert!(architecture.contains("| D36 | Service replica"));
    assert!(architecture.contains("| D37 | Failing health checks"));
    let permanent = include_str!("../../../docs/core/permanent.md")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(permanent.contains("names are unique within each project"));
    assert!(permanent.contains("Networks and ingress key by project and name"));
}

#[test]
fn placement_block_reasons_and_steps_match_contract() {
    use canaveral_domain::{PlacementBlockReason, RemotePlacementStep, ReplicaSteps};
    let root: Value = serde_yaml_ng::from_str(CONTRACT).unwrap();
    let declared: Vec<String> = root["components"]["schemas"]["PlacementBlockReason"]["enum"]
        .as_array()
        .unwrap()
        .iter()
        .map(|name| name.as_str().unwrap().to_owned())
        .collect();
    let actual: Vec<String> = PlacementBlockReason::ALL
        .iter()
        .map(|reason| reason.reason().to_owned())
        .collect();
    assert_eq!(actual, declared);
    let schema = &root["components"]["schemas"]["ServiceReplicaSteps"];
    let mut steps = vec![
        RemotePlacementStep::Pending,
        RemotePlacementStep::Placed {
            node_id: Uuid::from_u128(7),
        },
    ];
    steps.extend(
        PlacementBlockReason::ALL
            .into_iter()
            .map(|reason| RemotePlacementStep::Blocked { reason }),
    );
    for remote_placement in steps {
        let value = serde_json::to_value(ReplicaSteps {
            replica: 3,
            remote_placement,
        })
        .unwrap();
        assert!(conforms(&root, schema, &value), "{value}");
    }
    for wrong in [
        serde_json::json!({"replica":3,"remotePlacement":{"state":"placed"}}),
        serde_json::json!({"replica":3,"remotePlacement":{"state":"blocked","reason":"later"}}),
        serde_json::json!({"replica":32,"remotePlacement":{"state":"pending"}}),
    ] {
        assert!(!conforms(&root, schema, &wrong), "{wrong}");
    }
}

#[test]
fn permanent_condition_types_match_contract() {
    use canaveral_domain::PermanentConditionType::*;
    let root: Value = serde_yaml_ng::from_str(CONTRACT).unwrap();
    let schema = &root["components"]["schemas"]["PermanentCondition"];
    let mut actual = BTreeSet::new();
    for kind in [
        ReferenceUnresolved,
        VolumeNotReady,
        VolumeWriterBusy,
        VolumeDetachHeld,
        PublicationPending,
        ReadinessPending,
        NotReady,
        HostUncertain,
        ManagementDrift,
        DeletionPending,
        ScalingDown,
        PlacementBlocked,
    ] {
        let condition = serde_json::to_value(kind.condition()).unwrap();
        assert!(conforms(&root, schema, &condition), "{condition}");
        actual.insert(condition["type"].as_str().unwrap().to_owned());
    }
    let declared = root["components"]["schemas"]["PermanentConditionType"]["enum"]
        .as_array()
        .unwrap();
    assert_eq!(
        actual,
        declared
            .iter()
            .map(|name| name.as_str().unwrap().to_owned())
            .collect()
    );
}
