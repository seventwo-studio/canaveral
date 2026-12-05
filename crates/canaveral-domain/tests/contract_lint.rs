use canaveral_domain::{
    authorise, Action, ErrorCode, Organisation, OrganisationProjection, OrganisationRole,
    OrganisationState, Principal, ProjectRole, Visibility, OPERATOR_ORGANISATION_FIELDS,
};
use serde::Deserialize;
use serde_json::Value;
use std::collections::BTreeSet;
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
        pending_first_owner: false,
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
                pending_first_owner: false,
            },
        ),
        (
            "operator_pending_first_owner",
            Principal::Session {
                operator: true,
                organisation: None,
                project: None,
                pending_first_owner: true,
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
            },
        ),
        (
            "other_project_key",
            Principal::ProjectKey {
                in_project: false,
                project_read: true,
            },
        ),
        (
            "key_without_action",
            Principal::ProjectKey {
                in_project: true,
                project_read: false,
            },
        ),
        ("unauthenticated", Principal::Anonymous),
        ("revoked_session", Principal::RevokedSession),
        ("usable_setup", Principal::Setup { usable: true }),
        ("expired_setup", Principal::Setup { usable: false }),
        ("used_setup", Principal::Setup { usable: false }),
        ("node", Principal::Node),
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
                .filter(|candidate| candidate.status() == code.status())
                .map(|candidate| candidate.code())
                .collect()
        );
    }

    let actors = actors();
    let mut ids = BTreeSet::new();
    let mut covered_statuses = BTreeSet::new();
    for (path, operations) in contract["paths"].as_object().unwrap() {
        for (method, operation) in operations.as_object().unwrap() {
            if method == "parameters" {
                continue;
            }
            assert!(matches!(
                method.as_str(),
                "get" | "put" | "patch" | "delete"
            ));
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
            assert!(
                responses
                    .keys()
                    .any(|status| status.starts_with('2') || status == "101"),
                "{id}"
            );
            for status in ["400", "401", "403", "404", "500", "503"] {
                assert!(responses.contains_key(status), "{id} missing {status}");
            }
            for (status, response) in responses {
                if status.starts_with(['4', '5']) {
                    assert_eq!(
                        response["$ref"],
                        format!("#/components/responses/Problem{status}")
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
                method != "get",
                "{id}"
            );
            assert_eq!(
                params.contains(&"#/components/parameters/IfMatch"),
                method == "patch" || (method == "delete" && id != "signOut"),
                "{id}"
            );
            let rules: Vec<Rule> =
                serde_json::from_value(operation["x-authorization"].clone()).unwrap();
            assert!(!rules.is_empty(), "{id}");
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
                    // In this fixture, the second operator is also allowed wherever the
                    // ordinary operator is allowed. Only setup issuance separates them.
                    let expected = rule.actors.iter().any(|allowed| {
                        allowed == actor.name
                            || (allowed == "operator"
                                && actor.name == "operator_pending_first_owner")
                    });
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
