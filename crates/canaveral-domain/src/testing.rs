//! Reusable phase 0 Store conformance suite. Pass a fresh store and run this
//! future in the backend's usual async test runtime.

use crate::*;
use uuid::Uuid;

mod hostname;
pub use hostname::{hostname_conformance, hostname_project_fixture};
mod ingress;
pub use ingress::{ingress_conformance, ingress_conformance_at_checkpoint};

const AT: Timestamp = 1_000;

fn id(value: u128) -> Uuid {
    Uuid::from_u128(value)
}

fn verifier(kind: CredentialKind) -> Verifier {
    kind.verifier(&kind.generate().expect("test credential generation"))
        .unwrap()
}

fn setup(at: Timestamp, value: u128) -> SetupGrant {
    SetupGrant {
        id: id(value),
        verifier: verifier(CredentialKind::Setup),
        expires_at: at + 100,
    }
}

fn command(
    at: Timestamp,
    actor: Actor,
    seq: u128,
    version: Option<u64>,
    mutation: Mutation,
) -> Command {
    Command::V2(CommandV2 {
        actor,
        at,
        operation: Some(Operation {
            id: id(seq),
            fingerprint: Fingerprint::of(&seq.to_be_bytes()),
        }),
        if_match: version,
        mutation,
    })
}

async fn propose(store: &impl Store, command: Command) -> Applied {
    let Outcome::V1(result) = store.propose(command).await.expect("store proposal");
    result
}

/// Advance a prepared fixture transaction by one maintenance batch.
pub fn advance_fixture_clock(tx: &mut impl Transaction, at: Timestamp) -> StorageResult<()> {
    crate::apply::advance_fixture_clock(tx, at)
}

/// Panics if `rows`, a store's complete committed record set, breaks a
/// state invariant. Durable stores call this in their tests after every
/// command they apply, as the memory store does.
pub fn assert_ephemeral_invariants(
    rows: impl IntoIterator<Item = (RecordKey, Record)>,
    after: &dyn std::fmt::Debug,
) {
    crate::apply::assert_invariants(&crate::store::MemoryTransaction::from_rows(rows), after);
}

/// Advance a prepared memory fixture by one maintenance batch.
pub fn advance_memory_fixture_clock(store: &MemoryStore, at: Timestamp) {
    store.advance_fixture_clock(at).expect("advance test clock");
}

/// Drive the replicated clock in fixtures without sleeping.
pub async fn tick_to(store: &impl Store, target: Timestamp) {
    let View::Clock(mut at) = store
        .read(Query {
            actor: Actor::Internal,
            at: 0,
            kind: QueryKind::Clock,
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("clock view")
    };
    while at < target {
        let elapsed_seconds = (target - at).min(5) as u8;
        assert_eq!(
            propose(
                store,
                command(
                    0,
                    Actor::Internal,
                    0,
                    None,
                    Mutation::AdvanceClock {
                        expected_at: at,
                        elapsed_seconds
                    }
                )
            )
            .await,
            Applied::Empty
        );
        at += u64::from(elapsed_seconds);
    }
}

async fn send(
    store: &impl Store,
    at: Timestamp,
    actor: Actor,
    seq: u128,
    version: Option<u64>,
    mutation: Mutation,
) -> Applied {
    propose(store, command(at, actor, seq, version, mutation)).await
}

async fn read(
    store: &impl Store,
    at: Timestamp,
    actor: Actor,
    kind: QueryKind,
) -> Result<Versioned<View>, ErrorCode> {
    store
        .read(Query { actor, at, kind })
        .await
        .expect("store read")
}

fn read_object(collection: Collection, id: Uuid) -> QueryKind {
    QueryKind::Get(Subject::Object(Object { collection, id }))
}

async fn sign_in(store: &impl Store, at: Timestamp, setup: &SetupGrant, seq: u128) -> Actor {
    let redeem = Mutation::RedeemSetup {
        account_id: setup.verifier.setup_account_id(),
        display_name: "Test account".to_owned(),
        password: PasswordHash::prepare("fixture password, never used for login").unwrap(),
    };
    let setup_actor = Actor::Setup(setup.verifier);
    for (timestamp, actor) in [
        (at, Actor::Setup(verifier(CredentialKind::Setup))),
        (at, Actor::Anonymous),
    ] {
        assert_eq!(
            read(store, timestamp, actor, QueryKind::CheckSetup).await,
            Err(ErrorCode::InvalidCredentials)
        );
    }
    let usable = read(store, at, setup_actor, QueryKind::CheckSetup)
        .await
        .unwrap();
    assert_eq!(usable.value, View::SetupUsable);
    assert_eq!(
        read(store, at, setup_actor, QueryKind::CheckSetup).await,
        Ok(usable)
    );
    assert!(matches!(
        send(store, at, setup_actor, seq, None, redeem.clone()).await,
        Applied::Resource(Resource::Account(_))
    ));
    assert_eq!(
        read(store, at, setup_actor, QueryKind::CheckSetup).await,
        Err(ErrorCode::InvalidCredentials)
    );
    assert_eq!(
        send(store, at, setup_actor, seq, None, redeem).await,
        Applied::Rejected(ErrorCode::InvalidCredentials)
    );
    let session = verifier(CredentialKind::Session);
    assert!(matches!(
        send(
            store,
            at,
            Actor::Internal,
            seq + 1,
            None,
            Mutation::SignIn {
                account_id: setup.verifier.setup_account_id(),
                checked_version: 1,
                session_id: id(seq + 1),
                verifier: session,
                expires_at: at + 200,
            }
        )
        .await,
        Applied::Session(_),
    ));
    Actor::Session(session)
}

fn project(organisation_id: Uuid) -> ProjectScope {
    ProjectScope {
        organisation_id,
        project_id: id(50),
    }
}

async fn create_org(
    store: &impl Store,
    at: Timestamp,
    operator: Actor,
    seq: u128,
) -> (Uuid, Actor) {
    let credentials = setup(at, seq);
    let organisation_id = id(seq);
    assert!(matches!(
        send(
            store,
            at,
            operator,
            seq,
            None,
            Mutation::CreateOrganisation {
                organisation_id,
                name: "Test organisation".to_owned(),
                first_owner_id: id(1),
                setup: Some(credentials.clone()),
            }
        )
        .await,
        Applied::Resource(Resource::Organisation(_))
    ));
    (
        organisation_id,
        sign_in(store, at, &credentials, seq + 1).await,
    )
}

async fn watch(
    store: &impl Store,
    at: Timestamp,
    actor: Actor,
    watch: WatchScope,
    limit: u16,
) -> (Scope, Cursor) {
    let point = read(store, at, actor, QueryKind::WatchCheckpoint(watch))
        .await
        .unwrap();
    let View::WatchCheckpoint(grant) = point.value else {
        panic!("missing watch grant")
    };
    (
        Scope {
            actor,
            at,
            watch,
            grant,
            limit,
        },
        point.cursor,
    )
}

async fn get_changes(store: &impl Store, scope: Scope, cursor: Cursor) -> Result<Batch, ErrorCode> {
    store.changes(scope, cursor).await.expect("store changes")
}

/// Verifies receipts, optimistic concurrency, tenancy, last-owner and child
/// invariants, tombstones, pagination, scoped change streams and revocation.
///
/// Call once against an uninitialised store. Panics identify a contract failure.
pub async fn store_conformance(store: &impl Store) {
    store_conformance_at(store, AT).await;
}

/// Run the suite with an explicit initial Unix timestamp.
pub async fn store_conformance_at(store: &impl Store, at: Timestamp) {
    store_conformance_at_with_clock(store, at, async |store, at| tick_to(store, at).await).await;
}

/// Run conformance with a backend fixture hook for the 24-hour pruning jump.
/// Short expiry checks still use replicated ticks through the Store.
pub async fn store_conformance_at_with_clock<S: Store>(
    store: &S,
    at: Timestamp,
    expire_receipts: impl AsyncFn(&S, Timestamp),
) {
    let bootstrap = setup(at, 1);
    let initialise = Mutation::Initialise {
        installation_id: id(1),
        node_id: id(1),
        installation_name: "Test installation".into(),
        node_name: "Test node".into(),
        inventory: NodeInventory {
            platform: HostPlatform::Linux,
            architecture: "aarch64".into(),
            logical_cpus: 1,
            memory_bytes: 4096,
            gpu_memory_bytes: None,
            disk: None,
            os_name: None,
            os_version: None,
            virtualisation: None,
            health: None,
            reported_at: at,
        },
        operator_setup: bootstrap.clone(),
    };
    assert_eq!(
        read(
            store,
            at,
            Actor::Internal,
            QueryKind::LocalNode { node_id: id(1) }
        )
        .await,
        Err(ErrorCode::NotFound)
    );
    let status = |setup| QueryKind::LocalInstallationStatus { setup: Some(setup) };
    assert_eq!(
        read(store, at, Actor::Internal, status(bootstrap.verifier)).await,
        Err(ErrorCode::NotFound),
    );
    let Applied::Resource(Resource::Node(node)) =
        send(store, at, Actor::Internal, 1, None, initialise.clone()).await
    else {
        panic!("initialisation did not return the local node");
    };
    assert_eq!(node.id, id(1));
    assert_eq!(
        read(
            store,
            at,
            Actor::Internal,
            QueryKind::LocalNode { node_id: id(1) }
        )
        .await
        .unwrap()
        .value,
        View::Resource(Resource::Node(node))
    );
    assert_eq!(
        read(
            store,
            at,
            Actor::Anonymous,
            QueryKind::LocalNode { node_id: id(1) }
        )
        .await,
        Err(ErrorCode::Unauthenticated)
    );
    assert_eq!(
        send(store, at, Actor::Internal, 2, None, initialise).await,
        Applied::Empty
    );
    let status_shape = |setup_active| View::LocalInstallationStatus {
        name: "Test installation".into(),
        setup_active,
    };
    for (timestamp, verifier, active) in [
        (at, bootstrap.verifier, true),
        (bootstrap.expires_at, bootstrap.verifier, true),
        (at, verifier(CredentialKind::Setup), false),
    ] {
        let reply = read(store, timestamp, Actor::Internal, status(verifier))
            .await
            .unwrap();
        assert_eq!(reply.value, status_shape(active));
    }
    let operator = sign_in(store, at, &bootstrap, 3).await;
    assert_eq!(
        read(store, at, Actor::Internal, status(bootstrap.verifier))
            .await
            .unwrap()
            .value,
        status_shape(false),
    );
    for actor in [
        Actor::Anonymous,
        operator,
        Actor::Setup(bootstrap.verifier),
        Actor::ProjectKey(verifier(CredentialKind::ProjectKey)),
    ] {
        assert!(read(store, at, actor, status(bootstrap.verifier))
            .await
            .is_err());
    }
    let (a, owner_a) = create_org(store, at, operator, 10).await;
    let (b, owner_b) = create_org(store, at, operator, 20).await;
    for node in [id(1), id(2)] {
        assert_eq!(
            read(store, at, owner_a, read_object(Collection::Nodes, node)).await,
            Err(ErrorCode::NotFound)
        );
    }
    let a_project = project(a);
    let b_project = project(b);
    let a_collection = Collection::Projects { organisation_id: a };
    let b_collection = Collection::Projects { organisation_id: b };
    let owners = Collection::ProjectMembers { project: a_project };
    let keys = Collection::ProjectKeys { project: a_project };
    let a_members = Collection::OrganisationMembers { organisation_id: a };
    let missing = read(store, at, owner_b, read_object(a_collection, id(51)))
        .await
        .unwrap_err();
    let edit = Mutation::EditProject {
        project: a_project,
        name: "Renamed".into(),
    };
    let first = Mutation::CreateProject {
        project: a_project,
        name: "A project".into(),
        first_owner_id: id(1),
    };
    let operation = command(at, owner_a, 100, None, first.clone());
    let original = propose(store, operation.clone()).await;
    assert!(matches!(
        original,
        Applied::Resource(Resource::Project(Project { version: 1, .. }))
    ));
    for candidate_project in [
        a_project,
        ProjectScope {
            project_id: id(51),
            ..a_project
        },
    ] {
        for actor in [owner_b, operator] {
            assert_eq!(
                read(
                    store,
                    at,
                    actor,
                    QueryKind::GrantCandidates {
                        project: candidate_project,
                        after: None,
                        limit: 1,
                    }
                )
                .await,
                Err(ErrorCode::NotFound)
            );
        }
    }
    assert_eq!(propose(store, operation.clone()).await, original);
    let foreign = command(at, owner_b, 100, None, first.clone());
    assert_eq!(
        propose(store, foreign).await,
        Applied::Rejected(ErrorCode::NotFound)
    );
    let foreign_error = read(store, at, owner_b, read_object(a_collection, id(50)))
        .await
        .unwrap_err();
    assert_eq!(
        serde_json::to_vec(&Problem::from(missing)).unwrap(),
        serde_json::to_vec(&Problem::from(foreign_error)).unwrap()
    );
    assert_eq!(
        read(store, at, operator, read_object(a_collection, id(50))).await,
        Err(ErrorCode::NotFound)
    );

    let mut changed_intent = operation.clone();
    let Command::V2(changed) = &mut changed_intent;
    changed.operation.as_mut().unwrap().fingerprint = Fingerprint::of(b"different intent");
    assert_eq!(
        propose(store, changed_intent).await,
        Applied::Rejected(ErrorCode::OperationConflict)
    );

    assert_eq!(
        send(store, at, owner_a, 101, Some(99), edit.clone()).await,
        Applied::Rejected(ErrorCode::VersionConflict)
    );
    let update = send(store, at, owner_a, 102, Some(1), edit.clone()).await;
    assert!(matches!(
        update,
        Applied::Resource(Resource::Project(Project { version: 2, .. }))
    ));
    assert_eq!(propose(store, operation).await, original);
    assert!(matches!(
        send(
            store,
            at,
            owner_b,
            100,
            None,
            Mutation::CreateProject {
                project: b_project,
                name: "B project".into(),
                first_owner_id: id(1),
            }
        )
        .await,
        Applied::Resource(Resource::Project(Project { version: 1, .. }))
    ));
    assert!(
        matches!(read(store, at, owner_b, read_object(b_collection, id(50))).await,
        Ok(Versioned { value: View::Resource(Resource::Project(Project { project: ProjectScope { organisation_id, .. }, .. })), .. })
        if organisation_id == b)
    );

    let list_orgs = |limit, after| QueryKind::List {
        collection: Collection::Organisations,
        after,
        limit,
    };
    let View::Page(first_page) = read(store, at, operator, list_orgs(1, None))
        .await
        .unwrap()
        .value
    else {
        panic!("expected page")
    };
    assert_eq!(first_page.next_after, Some(a));
    let View::Page(second_page) = read(store, at, operator, list_orgs(1, first_page.next_after))
        .await
        .unwrap()
        .value
    else {
        panic!("expected page")
    };
    assert_eq!(second_page.items.len(), 1);
    assert_eq!(second_page.next_after, None);
    let View::Page(tenant_page) = read(store, at, owner_a, list_orgs(1, None))
        .await
        .unwrap()
        .value
    else {
        panic!("expected page")
    };
    assert_eq!(tenant_page.items, first_page.items);
    assert_eq!(tenant_page.next_after, None);

    let (scope_a, cursor_a) = watch(
        store,
        at,
        owner_a,
        WatchScope::Project { project: a_project },
        1,
    )
    .await;
    let (scope_b, cursor_b) = watch(
        store,
        at,
        owner_b,
        WatchScope::Project { project: b_project },
        1,
    )
    .await;
    let key_verifier = verifier(CredentialKind::ProjectKey);
    let key_put = Mutation::CreateProjectKey {
        project: a_project,
        key_id: id(1),
        name: "Test key".into(),
        actions: vec![KeyAction::ProjectRead],
        verifier: key_verifier,
    };
    assert!(matches!(
        send(store, at, owner_a, 103, None, key_put.clone()).await,
        Applied::Resource(Resource::ProjectKey(_))
    ));
    assert!(matches!(
        send(store, at, owner_a, 104, Some(2), edit).await,
        Applied::Resource(Resource::Project(_))
    ));
    let project_key = Actor::ProjectKey(key_verifier);
    assert_eq!(
        read(
            store,
            at,
            project_key,
            QueryKind::Get(Subject::Object(Object {
                collection: Collection::Nodes,
                id: id(1)
            })),
        )
        .await,
        Err(ErrorCode::NotFound)
    );
    assert_eq!(
        read(
            store,
            at,
            project_key,
            QueryKind::GrantCandidates {
                project: a_project,
                after: None,
                limit: 1,
            }
        )
        .await,
        Err(ErrorCode::NotFound)
    );
    assert!(
        read(store, at, project_key, read_object(a_collection, id(50)))
            .await
            .is_ok()
    );
    assert_eq!(
        read(store, at, project_key, read_object(b_collection, id(50))).await,
        Err(ErrorCode::NotFound)
    );
    assert_eq!(
        read(store, at, project_key, read_object(keys, id(1))).await,
        Err(ErrorCode::NotFound)
    );

    let batch = get_changes(store, scope_a, cursor_a).await.unwrap();
    assert_eq!(batch.records.len(), 1);
    assert!(batch.more);
    assert!(matches!(
        batch.records[0].change,
        Change::Upsert {
            resource: Resource::ProjectKey(_)
        }
    ));
    let next = get_changes(store, scope_a, batch.cursor).await.unwrap();
    assert_eq!(next.records.len(), 1);
    assert!(!next.more);
    assert!(matches!(
        next.records[0].change,
        Change::Upsert {
            resource: Resource::Project(_)
        }
    ));
    let foreign_changes = get_changes(store, scope_b, cursor_b).await.unwrap();
    assert!(foreign_changes.records.is_empty());
    assert!(!foreign_changes.more);
    assert_eq!(
        get_changes(store, scope_a, Cursor(u64::MAX)).await,
        Err(ErrorCode::CursorExpired)
    );
    assert_eq!(
        get_changes(
            store,
            Scope {
                watch: scope_a.watch,
                ..scope_b
            },
            cursor_b
        )
        .await,
        Err(ErrorCode::NotFound)
    );

    let delete = |collection, id| Mutation::Delete {
        object: Object { collection, id },
    };
    assert_eq!(
        send(
            store,
            at,
            owner_a,
            105,
            Some(3),
            delete(a_collection, id(50))
        )
        .await,
        Applied::Rejected(ErrorCode::ParentNotEmpty)
    );
    assert_eq!(
        send(store, at, owner_a, 106, Some(1), delete(owners, id(1))).await,
        Applied::Rejected(ErrorCode::LastOwner)
    );
    assert_eq!(
        send(store, at, owner_a, 107, Some(2), delete(a_members, id(1))).await,
        Applied::Rejected(ErrorCode::LastOwner)
    );

    let (key_scope, key_cursor) = watch(store, at, project_key, scope_a.watch, 1).await;
    assert_eq!(
        send(store, at, owner_a, 108, Some(1), delete(keys, id(1))).await,
        Applied::Empty
    );
    assert_eq!(
        send(store, at, owner_a, 108, Some(1), delete(keys, id(1))).await,
        Applied::Empty
    );
    assert_eq!(
        get_changes(store, key_scope, key_cursor).await,
        Err(ErrorCode::Unauthenticated)
    );
    assert_eq!(
        send(store, at, owner_a, 109, None, key_put).await,
        Applied::Rejected(ErrorCode::AlreadyExists)
    );
    let deleted = get_changes(store, scope_a, next.cursor).await.unwrap();
    assert!(matches!(
        deleted.records[0].change,
        Change::Delete { version: 2 }
    ));

    let (org_scope, org_cursor) = watch(
        store,
        at,
        owner_a,
        WatchScope::Organisation { organisation_id: a },
        20,
    )
    .await;
    assert_eq!(
        send(
            store,
            at,
            owner_a,
            110,
            Some(3),
            delete(a_collection, id(50))
        )
        .await,
        Applied::Empty
    );
    assert_eq!(
        send(store, at, owner_a, 111, None, first).await,
        Applied::Rejected(ErrorCode::AlreadyExists)
    );
    assert_eq!(
        read(store, at, owner_a, read_object(a_collection, id(50))).await,
        Err(ErrorCode::NotFound)
    );
    assert_eq!(
        get_changes(store, org_scope, org_cursor).await,
        Err(ErrorCode::Forbidden)
    );

    let peer_setup = setup(at, 120);
    assert!(matches!(
        send(
            store,
            at,
            owner_a,
            120,
            None,
            Mutation::CreateOrganisationMember {
                organisation_id: a,
                member_id: id(2),
                role: OrganisationRole::Owner,
                setup: peer_setup.clone(),
            }
        )
        .await,
        Applied::Resource(Resource::OrganisationMember(_))
    ));
    let peer = sign_in(store, at, &peer_setup, 121).await;
    let shared_project = Mutation::CreateProject {
        project: ProjectScope {
            organisation_id: a,
            project_id: id(51),
        },
        name: "Shared project".into(),
        first_owner_id: id(1),
    };
    assert!(matches!(
        send(store, at, owner_a, 123, None, shared_project.clone()).await,
        Applied::Resource(Resource::Project(_))
    ));
    assert_eq!(
        send(store, at, peer, 123, None, shared_project.clone()).await,
        Applied::Rejected(ErrorCode::AlreadyExists)
    );

    let (active_scope, active_cursor) = watch(
        store,
        at,
        owner_a,
        WatchScope::Organisation { organisation_id: a },
        20,
    )
    .await;
    for (seq, state) in [
        (124, OrganisationState::Disabled),
        (125, OrganisationState::Active),
    ] {
        let View::Resource(org) = read(
            store,
            at,
            operator,
            read_object(Collection::Organisations, a),
        )
        .await
        .unwrap()
        .value
        else {
            panic!("expected organisation")
        };
        assert!(matches!(
            send(
                store,
                at,
                operator,
                seq,
                Some(org.version()),
                Mutation::EditOrganisation {
                    organisation_id: a,
                    state,
                }
            )
            .await,
            Applied::Resource(Resource::Organisation(_))
        ));
        if state == OrganisationState::Disabled {
            assert_eq!(
                send(store, at, owner_a, 123, None, shared_project.clone()).await,
                Applied::Rejected(ErrorCode::NotFound)
            );
        }
    }
    assert_eq!(
        get_changes(store, active_scope, active_cursor).await,
        Err(ErrorCode::Forbidden)
    );
    let active_org = read(
        store,
        at,
        operator,
        read_object(Collection::Organisations, a),
    )
    .await
    .unwrap();
    let View::Resource(active_resource) = active_org.value else {
        panic!("expected organisation")
    };
    assert_eq!(
        send(
            store,
            at,
            operator,
            126,
            Some(active_resource.version()),
            Mutation::EditOrganisation {
                organisation_id: a,
                state: OrganisationState::Active,
            }
        )
        .await,
        Applied::Resource(active_resource)
    );
    assert_eq!(
        read(
            store,
            at,
            operator,
            read_object(Collection::Organisations, a)
        )
        .await
        .unwrap()
        .cursor,
        active_org.cursor
    );

    // These fixtures each carry many prepared mutations across awaits.
    // Keep their futures out of the parent conformance test's stack frame.
    Box::pin(verify_cluster(store, at, operator, owner_a, owner_b)).await;
    Box::pin(verify_service_receipts(store, at, operator)).await;
    let at = at + 60;
    Box::pin(verify_volume_limits(store, at, operator)).await;
    verify_member_names(store, at, operator, owner_a, owner_b, b_project).await;
    assert_eq!(
        send(store, at, owner_b, 112, None, Mutation::SignOut).await,
        Applied::Empty
    );
    assert_eq!(
        get_changes(store, scope_b, cursor_b).await,
        Err(ErrorCode::Unauthenticated)
    );
    assert_eq!(
        send(
            store,
            at,
            owner_b,
            100,
            None,
            Mutation::CreateProject {
                project: b_project,
                name: "B project".into(),
                first_owner_id: id(1),
            }
        )
        .await,
        Applied::Rejected(ErrorCode::Unauthenticated)
    );
    verify_retention(store, at, operator).await;
    verify_first_owner_setup(store, at, operator, peer).await;
    verify_scoped_memberships(store, at, operator, a, owner_a, peer, expire_receipts).await;
}

async fn verify_first_owner_setup(
    store: &impl Store,
    at: Timestamp,
    operator: Actor,
    owner: Actor,
) {
    let organisation_id = id(8300);
    let organisation = read_object(Collection::Organisations, organisation_id);
    let initial = setup(at, 8300);
    let original_actor = Actor::Setup(initial.verifier);
    let create = Mutation::CreateOrganisation {
        organisation_id,
        name: "Pending first owner".into(),
        first_owner_id: id(1),
        setup: Some(initial),
    };
    assert!(matches!(
        send(store, at, operator, 8300, None, create).await,
        Applied::Resource(Resource::Organisation(Organisation {
            owner_setup: OwnerSetup::Pending,
            version: 1,
            ..
        }))
    ));
    assert!(read(store, at, original_actor, QueryKind::CheckSetup)
        .await
        .is_ok());
    let (installation, cursor) = watch(store, at, operator, WatchScope::Installation, 20).await;
    let replacement = setup(at, 8301);
    let replace = Mutation::IssueFirstOwnerSetup {
        organisation_id,
        setup: replacement.clone(),
        note: None,
    };
    let operation = command(at, operator, 8301, None, replace.clone());
    assert_eq!(propose(store, operation.clone()).await, Applied::Empty);
    assert_eq!(
        read(store, at, original_actor, QueryKind::CheckSetup).await,
        Err(ErrorCode::InvalidCredentials)
    );
    let after_replace = get_changes(store, installation, cursor).await.unwrap();
    assert!(after_replace.records.is_empty());
    assert!(matches!(
        read(store, at, operator, organisation.clone())
            .await
            .unwrap()
            .value,
        View::Resource(Resource::Organisation(Organisation { version: 1, .. }))
    ));

    let accept = Mutation::AcceptSetup {
        verifier: replacement.verifier,
    };
    assert!(matches!(
        send(store, at, owner, 8302, None, accept.clone()).await,
        Applied::Resource(Resource::Account(_))
    ));
    assert_eq!(
        send(store, at, owner, 8302, None, accept).await,
        Applied::Rejected(ErrorCode::InvalidCredentials)
    );
    assert_eq!(propose(store, operation).await, Applied::Empty);
    assert_eq!(
        send(store, at, operator, 8303, None, replace).await,
        Applied::Rejected(ErrorCode::FirstOwnerSetupComplete)
    );

    let View::Resource(
        resource @ Resource::Organisation(Organisation {
            owner_setup: OwnerSetup::Complete,
            version: 2,
            ..
        }),
    ) = read(store, at, operator, organisation).await.unwrap().value
    else {
        panic!("first-owner setup did not complete");
    };
    let projection = resource.api_body().unwrap();
    let fields = projection.as_object().unwrap();
    assert_eq!(fields.len(), 7);
    assert!(OPERATOR_ORGANISATION_FIELDS
        .iter()
        .all(|field| fields.contains_key(*field)));
    let result = get_changes(store, installation, after_replace.cursor)
        .await
        .unwrap();
    assert_eq!(result.records.len(), 1);
    assert_eq!(result.records[0].change, Change::Upsert { resource });

    // The new owner can read the usual member and audit upserts, but the
    // organisation metadata upsert is only on the installation scope.
    let (tenant, _) = watch(
        store,
        at,
        owner,
        WatchScope::Organisation { organisation_id },
        20,
    )
    .await;
    let tenant = get_changes(store, tenant, after_replace.cursor)
        .await
        .unwrap();
    assert_eq!(tenant.records.len(), 2);
    assert!(tenant.records.iter().all(|row| matches!(
        row.change,
        Change::Upsert {
            resource: Resource::OrganisationMember(_) | Resource::SetupAudit(_)
        }
    )));
}

async fn verify_member_names(
    store: &impl Store,
    at: Timestamp,
    operator: Actor,
    foreign_owner: Actor,
    owner: Actor,
    project: ProjectScope,
) {
    let organisation_id = project.organisation_id;
    let org_members = Collection::OrganisationMembers { organisation_id };
    let project_members = Collection::ProjectMembers { project };
    for collection in [org_members, project_members] {
        let query = read_object(collection, id(1));
        let View::Resource(member) = read(store, at, owner, query.clone()).await.unwrap().value
        else {
            panic!("expected member");
        };
        assert_eq!(member.api_body().unwrap()["displayName"], "Test account");
        for actor in [operator, foreign_owner] {
            assert_eq!(
                read(store, at, actor, query.clone()).await,
                Err(ErrorCode::NotFound)
            );
            assert!(matches!(
                read(
                    store,
                    at,
                    actor,
                    QueryKind::List {
                        collection,
                        after: None,
                        limit: 1,
                    }
                )
                .await,
                Err(ErrorCode::NotFound | ErrorCode::Forbidden)
            ));
        }
    }

    let (org_watch, org_cursor) = watch(
        store,
        at,
        owner,
        WatchScope::Organisation { organisation_id },
        3,
    )
    .await;
    let (project_watch, project_cursor) =
        watch(store, at, owner, WatchScope::Project { project }, 3).await;
    let (installation_watch, installation_cursor) =
        watch(store, at, operator, WatchScope::Installation, 3).await;
    let rename = command(
        at,
        owner,
        113,
        Some(1),
        Mutation::EditMe {
            display_name: "Renamed account".into(),
        },
    );
    let outcome = propose(store, rename.clone()).await;
    assert!(matches!(outcome, Applied::Resource(Resource::Account(_))));
    assert_eq!(propose(store, rename).await, outcome);
    let org = get_changes(store, org_watch, org_cursor).await.unwrap();
    let project = get_changes(store, project_watch, project_cursor)
        .await
        .unwrap();
    let hidden = get_changes(store, installation_watch, installation_cursor)
        .await
        .unwrap();
    assert_eq!(hidden.cursor, org.cursor);
    assert!(hidden.records.is_empty());
    assert_eq!(org.records.len(), 2);
    assert_eq!(project.records, org.records[1..]);
    for (record, collection) in org.records.iter().zip([org_members, project_members]) {
        let Change::Upsert { resource } = &record.change else {
            panic!("expected member upsert");
        };
        assert_eq!(
            record.subject,
            Subject::Object(Object {
                collection,
                id: id(1)
            })
        );
        assert_eq!(
            resource.api_body().unwrap()["displayName"],
            "Renamed account"
        );
        let View::Page(page) = read(
            store,
            at,
            owner,
            QueryKind::List {
                collection,
                after: None,
                limit: 1,
            },
        )
        .await
        .unwrap()
        .value
        else {
            panic!("expected member page");
        };
        assert_eq!(&page.items, std::slice::from_ref(resource));
    }
    let edit = Mutation::EditOrganisationMember {
        organisation_id,
        member_id: id(1),
        role: OrganisationRole::Owner,
    };
    assert_eq!(
        send(store, at, owner, 114, Some(2), edit.clone()).await,
        Applied::Rejected(ErrorCode::VersionConflict)
    );
    let edit = command(at, owner, 115, Some(3), edit);
    let recorded = propose(store, edit.clone()).await;
    assert!(
        matches!(&recorded, Applied::Resource(Resource::OrganisationMember(member))
        if member.version == 4 && member.display_name.as_deref() == Some("Renamed account"))
    );

    assert!(matches!(
        send(
            store,
            at,
            owner,
            116,
            Some(2),
            Mutation::EditMe {
                display_name: "Later account name".into(),
            },
        )
        .await,
        Applied::Resource(Resource::Account(_))
    ));
    let current = read(store, at, owner, read_object(org_members, id(1)))
        .await
        .unwrap();
    assert!(
        matches!(current.value, View::Resource(Resource::OrganisationMember(member))
        if member.version == 5 && member.display_name.as_deref() == Some("Later account name"))
    );
    assert_eq!(propose(store, edit).await, recorded);
}

async fn verify_scoped_memberships<S: Store>(
    store: &S,
    at: Timestamp,
    operator: Actor,
    org: Uuid,
    owner: Actor,
    peer: Actor,
    expire_receipts: impl AsyncFn(&S, Timestamp),
) {
    let second = id(8000);
    assert!(matches!(
        send(
            store,
            at,
            operator,
            8000,
            None,
            Mutation::CreateOrganisation {
                organisation_id: second,
                name: "Operator's organisation".into(),
                first_owner_id: id(1),
                setup: None,
            }
        )
        .await,
        Applied::Resource(Resource::Organisation(Organisation {
            owner_setup: OwnerSetup::Complete,
            version: 1,
            ..
        }))
    ));
    let invitation = setup(at, 8001);
    let open = Mutation::CreateOrganisationMember {
        organisation_id: org,
        member_id: id(3),
        role: OrganisationRole::Member,
        setup: invitation.clone(),
    };
    assert!(matches!(
        send(store, at, owner, 8001, None, open).await,
        Applied::Resource(Resource::OrganisationMember(_))
    ));
    let candidates = |after| QueryKind::GrantCandidates {
        project: ProjectScope {
            organisation_id: org,
            project_id: id(51),
        },
        after,
        limit: 1,
    };
    // Both the project creator and an organisation owner without a project grant
    // have access. The pending member does not appear on the second page.
    let View::GrantCandidates(first) = read(store, at, owner, candidates(None))
        .await
        .unwrap()
        .value
    else {
        panic!("expected grant candidates")
    };
    assert_eq!(first.next_after, Some(id(1)));
    assert_eq!(
        serde_json::to_value(&first.items[0]).unwrap(),
        serde_json::json!({
            "membershipId": id(1), "displayName": "Test account",
        })
    );
    let View::GrantCandidates(second_page) = read(store, at, peer, candidates(first.next_after))
        .await
        .unwrap()
        .value
    else {
        panic!("expected grant candidates")
    };
    assert_eq!(second_page.items[0].membership_id, id(2));
    assert_eq!(second_page.next_after, None);
    assert_eq!(
        read(store, at, operator, candidates(None)).await,
        Err(ErrorCode::NotFound)
    );

    let org_list = || QueryKind::List {
        collection: Collection::Organisations,
        after: None,
        limit: 200,
    };
    let View::Page(before) = read(store, at, operator, org_list()).await.unwrap().value else {
        panic!("expected organisations")
    };
    let accept = Mutation::AcceptSetup {
        verifier: invitation.verifier,
    };
    assert!(matches!(
        send(store, at, operator, 8002, None, accept.clone()).await,
        Applied::Resource(Resource::Account(_))
    ));
    assert_eq!(
        read(store, at, operator, candidates(None)).await,
        Err(ErrorCode::NotFound)
    );
    let View::Page(after) = read(store, at, operator, org_list()).await.unwrap().value else {
        panic!("expected organisations")
    };
    // Redemption changes private fields and audit data, but leaves the
    // organisation list (including its operator-visible version) identical.
    assert_eq!(before.items, after.items);
    let listed = after
        .items
        .iter()
        .find(|item| matches!(item, Resource::Organisation(value) if value.id == org))
        .unwrap();
    assert_eq!(listed.api_list_body().unwrap()["version"], listed.version());
    assert_eq!(
        send(store, at, peer, 8003, None, accept).await,
        Applied::Rejected(ErrorCode::InvalidCredentials)
    );
    let View::Me(me) = read(store, at, operator, QueryKind::Me)
        .await
        .unwrap()
        .value
    else {
        panic!("expected me")
    };
    assert!(me.account.operator);
    assert_eq!(me.memberships.len(), 2);

    let (a_scope, a_cursor) = watch(
        store,
        at,
        operator,
        WatchScope::Organisation {
            organisation_id: org,
        },
        200,
    )
    .await;
    let (b_scope, b_cursor) = watch(
        store,
        at,
        operator,
        WatchScope::Organisation {
            organisation_id: second,
        },
        200,
    )
    .await;
    let (owner_scope, owner_cursor) = watch(
        store,
        at,
        owner,
        WatchScope::Organisation {
            organisation_id: org,
        },
        200,
    )
    .await;
    assert_eq!(
        send(
            store,
            at,
            owner,
            8004,
            Some(2),
            Mutation::Delete {
                object: Object {
                    collection: Collection::OrganisationMembers {
                        organisation_id: org
                    },
                    id: id(3)
                },
            }
        )
        .await,
        Applied::Empty
    );
    assert_eq!(
        get_changes(store, a_scope, a_cursor).await,
        Err(ErrorCode::Forbidden)
    );

    // Operate under two receipt principals to exercise three pages while staying
    // inside quota. Keep the unrelated stream open across the full change scan.
    const PROJECTS: u128 = 451;
    for offset in 0..PROJECTS {
        let project = ProjectScope {
            organisation_id: org,
            project_id: id(9000 + offset),
        };
        let actor = if offset % 2 == 0 { owner } else { peer };
        assert!(matches!(
            send(
                store,
                at,
                actor,
                9000 + offset,
                None,
                Mutation::CreateProject {
                    project,
                    name: "Paging project".into(),
                    first_owner_id: id(1),
                }
            )
            .await,
            Applied::Resource(Resource::Project(_))
        ));
    }
    let invisible = get_changes(store, b_scope, b_cursor).await.unwrap();
    assert!(invisible.records.is_empty() && invisible.cursor > b_cursor);
    assert_eq!(
        get_changes(store, owner_scope, owner_cursor)
            .await
            .unwrap()
            .records
            .len(),
        200
    );

    let projects = Collection::Projects {
        organisation_id: org,
    };
    let mut after = None;
    let mut count = 0;
    for _ in 0..3 {
        let View::Page(page) = read(
            store,
            at,
            owner,
            QueryKind::List {
                collection: projects,
                after,
                limit: MAX_PAGE_SIZE,
            },
        )
        .await
        .unwrap()
        .value
        else {
            panic!("expected page")
        };
        count += page.items.len();
        after = page.next_after;
    }
    assert_eq!(count as u128, PROJECTS + 1);
    assert_eq!(after, None);

    let expired = setup(at, 8100);
    let member = Object {
        collection: Collection::OrganisationMembers {
            organisation_id: org,
        },
        id: id(4),
    };
    assert!(matches!(
        send(
            store,
            at,
            owner,
            8100,
            None,
            Mutation::CreateOrganisationMember {
                organisation_id: org,
                member_id: member.id,
                role: OrganisationRole::Member,
                setup: expired.clone(),
            }
        )
        .await,
        Applied::Resource(Resource::OrganisationMember(_))
    ));
    assert_eq!(
        send(
            store,
            at,
            owner,
            8101,
            Some(1),
            Mutation::Delete { object: member }
        )
        .await,
        Applied::Empty
    );

    // Duplicating an audit ID fails after both the organisation and member
    // writes have been planned. Neither business rows nor events may escape.
    let before = read(store, at, operator, QueryKind::Get(Subject::Installation))
        .await
        .unwrap()
        .cursor;
    let failed = id(8102);
    let used_in_second = setup(at, 8102);
    assert!(matches!(
        send(
            store,
            at,
            operator,
            8102,
            None,
            Mutation::CreateOrganisationMember {
                organisation_id: second,
                member_id: id(2),
                role: OrganisationRole::Member,
                setup: used_in_second.clone(),
            }
        )
        .await,
        Applied::Resource(Resource::OrganisationMember(_))
    ));
    let after_valid = read(store, at, operator, QueryKind::Get(Subject::Installation))
        .await
        .unwrap()
        .cursor;
    assert!(after_valid > before);
    let duplicate = SetupGrant {
        id: used_in_second.id,
        ..setup(at, 8103)
    };
    assert_eq!(
        send(
            store,
            at,
            operator,
            8103,
            None,
            Mutation::CreateOrganisationMember {
                organisation_id: second,
                member_id: failed,
                role: OrganisationRole::Member,
                setup: duplicate,
            }
        )
        .await,
        Applied::Rejected(ErrorCode::AlreadyExists)
    );
    assert_eq!(
        read(
            store,
            at,
            operator,
            read_object(
                Collection::OrganisationMembers {
                    organisation_id: second
                },
                failed
            )
        )
        .await,
        Err(ErrorCode::NotFound)
    );
    assert_eq!(
        read(store, at, operator, QueryKind::Get(Subject::Installation))
            .await
            .unwrap()
            .cursor,
        after_valid
    );

    tick_to(store, at + 100).await;
    assert_eq!(
        send(
            store,
            at + 100,
            operator,
            8104,
            None,
            Mutation::AcceptSetup {
                verifier: used_in_second.verifier
            }
        )
        .await,
        Applied::Rejected(ErrorCode::InvalidCredentials)
    );

    // A fresh account starts with zero account-scoped receipts.
    let quota_setup = SetupGrant {
        expires_at: at + 300,
        ..setup(at, 8200)
    };
    assert!(matches!(
        send(
            store,
            at + 100,
            operator,
            8200,
            None,
            Mutation::CreateOrganisationMember {
                organisation_id: second,
                member_id: id(3),
                role: OrganisationRole::Member,
                setup: quota_setup.clone(),
            }
        )
        .await,
        Applied::Resource(Resource::OrganisationMember(_))
    ));
    let quota_actor = sign_in(store, at + 100, &quota_setup, 8201).await;
    let rejected = Mutation::EditMe {
        display_name: String::new(),
    };
    for seq in 10_000..10_000 + u128::from(RECEIPT_QUOTA) {
        assert_eq!(
            send(store, at + 100, quota_actor, seq, Some(1), rejected.clone()).await,
            Applied::Rejected(ErrorCode::InvalidRequest)
        );
    }
    assert_eq!(
        send(
            store,
            at + 100,
            quota_actor,
            11_000,
            Some(1),
            rejected.clone()
        )
        .await,
        Applied::Rejected(ErrorCode::ReceiptQuotaExceeded)
    );
    assert_eq!(
        send(store, at + 100, quota_actor, 10_000, Some(1), rejected).await,
        Applied::Rejected(ErrorCode::InvalidRequest)
    );
    // The test backend may fast-forward the 24-hour interval directly.
    // Replicated ticks then drain any remaining eligible pruning batches.
    let later = at + 100 + RECEIPT_REPLAY_WINDOW;
    expire_receipts(store, later).await;
    tick_to(store, later + 320).await;
    let later = later + 320;
    assert_eq!(
        read(store, later, operator, QueryKind::Me).await,
        Err(ErrorCode::Unauthenticated)
    );
    let fresh_verifier = verifier(CredentialKind::Session);
    let signed = send(
        store,
        later,
        Actor::Internal,
        8202,
        None,
        Mutation::SignIn {
            account_id: quota_setup.verifier.setup_account_id(),
            checked_version: 1,
            session_id: id(8202),
            verifier: fresh_verifier,
            expires_at: later + 100,
        },
    )
    .await;
    assert!(
        matches!(signed, Applied::Session(_)),
        "sign-in after pruning: {signed:?}"
    );
    assert!(matches!(
        send(
            store,
            later,
            Actor::Session(fresh_verifier),
            10_000,
            Some(1),
            Mutation::EditMe {
                display_name: "New intent after pruning".into(),
            }
        )
        .await,
        Applied::Resource(Resource::Account(_))
    ));
}

async fn verify_retention(store: &impl Store, at: Timestamp, operator: Actor) {
    let View::Resource(Resource::Node(node)) = read(
        store,
        at,
        Actor::Internal,
        QueryKind::LocalNode { node_id: id(1) },
    )
    .await
    .unwrap()
    .value
    else {
        panic!("expected local node")
    };
    let (scope, before) = watch(store, at, operator, WatchScope::Installation, 1).await;
    for step in 1..=PHASE_ZERO_CHANGE_RETENTION as u64 {
        assert!(matches!(
            send(
                store,
                at,
                Actor::Node(NodeActor {
                    node_id: id(1),
                    incarnation: 1
                }),
                u128::from(step),
                None,
                Mutation::ReportInventory {
                    node_id: node.id,
                    incarnation: 1,
                    inventory: NodeInventory {
                        reported_at: node.inventory.reported_at + step,
                        ..node.inventory.clone()
                    },
                }
            )
            .await,
            Applied::Resource(Resource::Node(_))
        ));
    }
    assert_eq!(
        get_changes(store, scope, Cursor(before.0 - 1)).await,
        Err(ErrorCode::CursorExpired)
    );
    let batch = get_changes(store, scope, before).await.unwrap();
    assert_eq!(batch.cursor, Cursor(before.0 + 1));
    assert!(batch.more);
}

async fn verify_cluster(
    store: &impl Store,
    at: Timestamp,
    operator: Actor,
    owner: Actor,
    foreign: Actor,
) {
    verify_cluster_tenant_roles(store, at, operator).await;
    let bad = Err(ErrorCode::NotFound);
    let list_tokens = QueryKind::List {
        collection: Collection::JoinTokens,
        after: None,
        limit: 50,
    };
    let list_nodes = QueryKind::List {
        collection: Collection::Nodes,
        after: None,
        limit: 50,
    };
    let View::Page(before) = read(store, at, operator, list_nodes.clone())
        .await
        .unwrap()
        .value
    else {
        panic!("expected nodes")
    };
    assert_eq!(before.items.len(), 1);
    let hidden = serde_json::to_vec(&Problem::from(ErrorCode::NotFound)).unwrap();
    for actor in [owner, foreign, Actor::Anonymous] {
        assert_eq!(
            read(store, at, actor, list_tokens.clone()).await,
            if actor == Actor::Anonymous {
                Err(ErrorCode::Unauthenticated)
            } else {
                bad.clone()
            }
        );
        assert_eq!(
            read(store, at, actor, list_nodes.clone()).await,
            if actor == Actor::Anonymous {
                Err(ErrorCode::Unauthenticated)
            } else {
                bad.clone()
            }
        );
        let err = read(store, at, actor, QueryKind::NodeDefaults)
            .await
            .unwrap_err();
        if actor == Actor::Anonymous {
            assert_eq!(err, ErrorCode::Unauthenticated);
        } else {
            assert_eq!(serde_json::to_vec(&Problem::from(err)).unwrap(), hidden);
        }
    }

    let View::Resource(Resource::Node(local)) = read(
        store,
        at,
        Actor::Internal,
        QueryKind::LocalNode { node_id: id(1) },
    )
    .await
    .unwrap()
    .value
    else {
        panic!("expected saved bootstrap node")
    };
    let control = NodeActor {
        node_id: local.id,
        incarnation: 1,
    };
    let host = NodeActor {
        node_id: id(30_000),
        incarnation: 1,
    };
    let bootstrap = Actor::Node(control);
    let ca =
        PublicControlCa::from_base64(include_str!("../tests/fixtures/control-ca-1.b64")).unwrap();
    let issuer = ControlCaIssuer {
        node_id: control.node_id,
        ca_fingerprint: ca.fingerprint().to_owned(),
    };
    let Applied::Resource(Resource::Node(local)) = send(
        store,
        at,
        bootstrap,
        30_040,
        None,
        Mutation::PublishControlCa {
            node: control,
            ca: ca.clone(),
            enrolment_public_key: None,
        },
    )
    .await
    else {
        panic!("expected CA publication")
    };
    let View::Page(with_ca) = read(store, at, operator, list_nodes.clone())
        .await
        .unwrap()
        .value
    else {
        panic!("expected nodes")
    };
    assert!(
        matches!(&with_ca.items[0], Resource::Node(node) if node.cluster.control_ca.as_ref() == Some(&ca))
    );
    let roles = NodeRoles {
        control: false,
        host: [HostRole::Vm].into_iter().collect(),
    };
    let budgets = NodeBudgets {
        volume_bytes: 0,
        permanent: Resources {
            cpu_millicores: 500,
            ..Resources::default()
        },
        ephemeral: Resources {
            cpu_millicores: 200,
            ..Resources::default()
        },
        headroom: Resources {
            cpu_millicores: 100,
            ..Resources::default()
        },
        failover_reserve: None,
    };
    assert_eq!(
        send(
            store,
            at,
            operator,
            30_000,
            Some(local.version),
            Mutation::RemoveNode {
                node: control,
                force: true
            }
        )
        .await,
        Applied::Rejected(ErrorCode::LastControlNode)
    );
    assert!(matches!(
        send(
            store,
            at,
            operator,
            30_001,
            Some(1),
            Mutation::SetNodeDefaults {
                roles: roles.clone(),
                budgets,
            }
        )
        .await,
        Applied::Resource(Resource::NodeDefaults(_))
    ));
    assert_eq!(
        send(
            store,
            at,
            owner,
            30_001,
            Some(2),
            Mutation::SetNodeDefaults {
                roles: roles.clone(),
                budgets,
            }
        )
        .await,
        Applied::Rejected(ErrorCode::NotFound)
    );

    assert!(matches!(
        read(store, at, operator, QueryKind::NodeDefaults)
            .await
            .unwrap()
            .value,
        View::Resource(Resource::NodeDefaults(defaults))
            if defaults.version == 2 && defaults.roles == roles && defaults.budgets == budgets
    ));

    let token_id = id(30_002);
    let credential = verifier(CredentialKind::Join);
    let issue = Mutation::CreateJoinToken {
        id: token_id,
        verifier: credential,
        ttl_seconds: None,
        name: None,
        roles: None,
    };
    assert!(
        matches!(send(store, at, operator, 30_002, None, issue).await,
        Applied::Resource(Resource::JoinToken(JoinToken { expires_at, state: JoinTokenState::Available, .. }))
        if expires_at == at + 910)
    );
    let enrol = Mutation::EnrolNode {
        node_id: host.node_id,
        previous_incarnation: None,
        name: "Second node".into(),
        inventory: local.inventory.clone(),
        mesh_public_key: "opaque-public-key".into(),
        enrolment_public_key: None,
        endpoints: vec!["opaque-endpoint".into()],
    };
    let enrolled = send(
        store,
        at,
        Actor::Join(credential),
        30_003,
        None,
        enrol.clone(),
    )
    .await;
    assert!(matches!(&enrolled, Applied::Resource(Resource::Node(node))
        if node.cluster.state == NodeState::Joining && node.cluster.roles == roles && node.cluster.budgets == budgets));
    assert_eq!(
        send(
            store,
            at,
            Actor::Join(credential),
            30_004,
            None,
            enrol.clone()
        )
        .await,
        enrolled
    );
    assert_eq!(
        send(
            store,
            at,
            Actor::Join(verifier(CredentialKind::Join)),
            30_003,
            None,
            enrol.clone()
        )
        .await,
        Applied::Rejected(ErrorCode::InvalidCredentials)
    );
    let mut different = enrol.clone();
    if let Mutation::EnrolNode {
        mesh_public_key, ..
    } = &mut different
    {
        *mesh_public_key = "different-key".into();
    }
    assert_eq!(
        send(store, at, Actor::Join(credential), 30_003, None, different).await,
        Applied::Rejected(ErrorCode::InvalidCredentials)
    );
    let View::Page(tokens) = read(store, at, operator, list_tokens).await.unwrap().value else {
        panic!("expected tokens")
    };
    assert!(matches!(&tokens.items[0], Resource::JoinToken(JoinToken {
        state: JoinTokenState::Used, used_by: Some(id), ..
    }) if *id == host.node_id));

    let active = send(
        store,
        at,
        bootstrap,
        30_005,
        None,
        Mutation::ActivateNode {
            node: host,
            certificate_fingerprint: "opaque-certificate-fingerprint".into(),
            certificate_issuer: issuer,
            control_ca: None,
        },
    )
    .await;
    assert!(matches!(
        active,
        Applied::Resource(Resource::Node(ref node)) if node.cluster.state == NodeState::Active
    ));
    let Applied::Resource(Resource::Node(active_node)) = active else {
        unreachable!()
    };
    assert_eq!(
        send(
            store,
            at,
            Actor::Node(host),
            30_016,
            Some(active_node.version),
            Mutation::RotateNodeIdentity {
                node: host,
                identity: PublicNodeIdentity {
                    endpoints: vec!["updated-endpoint".into()],
                    ..active_node.cluster.identity.clone()
                },
            },
        )
        .await,
        Applied::Rejected(ErrorCode::Forbidden)
    );
    let mut identity = active_node.cluster.identity.clone();
    identity.mesh_public_key = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=".into();
    identity.endpoints.push("wg://192.0.2.15:51820".into());
    let rotate = Mutation::RotateNodeIdentity {
        node: host,
        identity,
    };
    let rotated = send(
        store,
        at,
        Actor::Node(host),
        30_015,
        Some(active_node.version),
        rotate.clone(),
    )
    .await;
    assert!(matches!(&rotated, Applied::Resource(Resource::Node(node))
        if node.cluster.identity.revision == active_node.cluster.identity.revision + 1));
    assert_eq!(
        send(
            store,
            at,
            Actor::Node(host),
            30_015,
            Some(active_node.version),
            rotate
        )
        .await,
        rotated
    );
    let report = Mutation::ReportInventory {
        node_id: host.node_id,
        incarnation: 1,
        inventory: NodeInventory {
            reported_at: local.inventory.reported_at + 1,
            ..local.inventory.clone()
        },
    };
    assert_eq!(
        send(store, at, bootstrap, 30_006, None, report.clone()).await,
        Applied::Rejected(ErrorCode::NotFound)
    );
    assert!(matches!(
        send(store, at, Actor::Node(host), 30_006, None, report.clone()).await,
        Applied::Resource(Resource::Node(_))
    ));

    let request = PlacementRequest {
        organisation_id: None,
        workload_kind: WorkloadKind::General,
        preemptible: false,
        bucket: Bucket::Permanent,
        architecture: local.inventory.architecture.clone(),
        role: HostRole::Vm,
        resources: Resources {
            cpu_millicores: 400,
            ..Resources::default()
        },
        failover: false,
        required_node: None,
        excluded_nodes: Default::default(),
    };
    assert!(matches!(
        send(
            store,
            at,
            bootstrap,
            30_007,
            None,
            Mutation::Assign {
                node: host,
                expected_revision: 1,
                workload_id: id(30_007),
                request: request.clone(),
                slot: None,
            }
        )
        .await,
        Applied::Resource(Resource::Node(_))
    ));
    let View::Resource(Resource::Node(node)) = read(
        store,
        at,
        Actor::Internal,
        QueryKind::LocalNode {
            node_id: host.node_id,
        },
    )
    .await
    .unwrap()
    .value
    else {
        panic!("expected second node")
    };
    let View::CapacityLedger(ledger) = read(
        store,
        at,
        Actor::Internal,
        QueryKind::CapacityLedger { node: host },
    )
    .await
    .unwrap()
    .value
    else {
        panic!("expected capacity ledger")
    };
    assert_eq!(ledger.revision, node.cluster.ledger_revision);
    assert_eq!(
        ledger
            .reservations
            .get(&id(30_007))
            .map(|item| item.resources),
        Some(request.resources)
    );

    let shrunk = send(
        store,
        at,
        operator,
        30_016,
        Some(node.version),
        Mutation::ConfigureNode {
            tenancy: None,
            node: host,
            name: None,
            roles: None,
            budgets: Some(NodeBudgets {
                permanent: Resources {
                    cpu_millicores: 300,
                    ..Resources::default()
                },
                ..budgets
            }),
        },
    )
    .await;
    let Applied::Resource(Resource::Node(node)) = shrunk else {
        panic!("expected configured node")
    };
    assert!(node.cluster.over_committed);
    assert_eq!(
        send(
            store,
            at,
            bootstrap,
            30_017,
            None,
            Mutation::Assign {
                node: host,
                expected_revision: node.cluster.ledger_revision,
                workload_id: id(30_017),
                request,
                slot: None,
            }
        )
        .await,
        Applied::Rejected(ErrorCode::NodeOverCommitted)
    );
    assert_eq!(
        send(
            store,
            at,
            operator,
            30_008,
            Some(node.version),
            Mutation::RemoveNode {
                node: host,
                force: false
            }
        )
        .await,
        Applied::Rejected(ErrorCode::NodeHasReservations)
    );
    assert!(matches!(
        send(
            store,
            at,
            bootstrap,
            30_009,
            None,
            Mutation::Unassign {
                node: host,
                expected_revision: node.cluster.ledger_revision,
                workload_id: id(30_007),
            }
        )
        .await,
        Applied::Recorded { .. }
    ));
    assert_eq!(
        send(
            store,
            at,
            operator,
            30_010,
            Some(node.version + 1),
            Mutation::RemoveNode {
                node: host,
                force: false
            }
        )
        .await,
        Applied::Empty
    );

    assert!(matches!(
        read(store, at, operator, read_object(Collection::Nodes, host.node_id)).await.unwrap().value,
        View::Resource(Resource::Node(node)) if node.cluster.state == NodeState::Removed
    ));
    let returning_credential = verifier(CredentialKind::Join);
    assert!(matches!(
        send(
            store,
            at,
            operator,
            30_011,
            None,
            Mutation::CreateJoinToken {
                id: id(30_011),
                verifier: returning_credential,
                ttl_seconds: Some(60),
                name: None,
                roles: None,
            }
        )
        .await,
        Applied::Resource(Resource::JoinToken(_))
    ));
    let mut return_enrol = enrol.clone();
    if let Mutation::EnrolNode {
        mesh_public_key, ..
    } = &mut return_enrol
    {
        *mesh_public_key = "fresh-public-key".into();
    }
    let returned = send(
        store,
        at,
        Actor::Join(returning_credential),
        30_012,
        None,
        return_enrol.clone(),
    )
    .await;
    assert!(matches!(
        returned,
        Applied::Resource(Resource::Node(node)) if node.cluster.incarnation == 2
    ));
    assert_eq!(
        send(store, at, Actor::Node(host), 30_013, None, report).await,
        Applied::Rejected(ErrorCode::StaleIncarnation)
    );
    assert_eq!(
        send(
            store,
            at,
            operator,
            30_014,
            Some(2),
            Mutation::RevokeJoinToken { id: id(30_011) }
        )
        .await,
        Applied::Empty
    );
    assert!(matches!(
        read(
            store,
            at,
            operator,
            read_object(Collection::JoinTokens, id(30_011))
        )
        .await
        .unwrap()
        .value,
        View::Resource(Resource::JoinToken(JoinToken {
            state: JoinTokenState::Revoked,
            ..
        }))
    ));
    assert_eq!(
        send(
            store,
            at,
            Actor::Join(returning_credential),
            30_012,
            None,
            enrol.clone()
        )
        .await,
        Applied::Rejected(ErrorCode::InvalidCredentials)
    );
    assert!(matches!(
        send(
            store,
            at,
            operator,
            30_018,
            None,
            Mutation::CreateJoinToken {
                id: id(30_018),
                verifier: verifier(CredentialKind::Join),
                ttl_seconds: Some(60),
                name: None,
                roles: None,
            }
        )
        .await,
        Applied::Resource(Resource::JoinToken(_))
    ));
    tick_to(store, at + 70).await;
    let View::Page(expired) = read(
        store,
        at + 60,
        operator,
        QueryKind::List {
            collection: Collection::JoinTokens,
            after: Some(id(30_011)),
            limit: 1,
        },
    )
    .await
    .unwrap()
    .value
    else {
        panic!("expected join token page")
    };
    assert!(matches!(
        &expired.items[0],
        Resource::JoinToken(JoinToken {
            state: JoinTokenState::Expired,
            ..
        })
    ));
}

async fn verify_cluster_tenant_roles(store: &impl Store, at: Timestamp, operator: Actor) {
    let (organisation_id, owner) = create_org(store, at, operator, 31_000).await;
    let project = project(organisation_id);
    assert!(matches!(
        send(
            store,
            at,
            owner,
            31_003,
            None,
            Mutation::CreateProject {
                project,
                name: "Tenant project".into(),
                first_owner_id: id(1),
            }
        )
        .await,
        Applied::Resource(Resource::Project(_))
    ));
    let invitation = setup(at, 31_004);
    assert!(matches!(
        send(
            store,
            at,
            owner,
            31_004,
            None,
            Mutation::CreateOrganisationMember {
                organisation_id,
                member_id: id(2),
                role: OrganisationRole::Member,
                setup: invitation.clone(),
            }
        )
        .await,
        Applied::Resource(Resource::OrganisationMember(_))
    ));
    let member = sign_in(store, at, &invitation, 31_005).await;
    assert!(matches!(
        send(
            store,
            at,
            owner,
            31_007,
            None,
            Mutation::CreateProjectMember {
                project,
                member_id: id(2),
                organisation_member_id: id(2),
                role: ProjectRole::Viewer,
            }
        )
        .await,
        Applied::Resource(Resource::ProjectMember(_))
    ));
    let nodes = QueryKind::List {
        collection: Collection::Nodes,
        after: None,
        limit: 50,
    };
    assert_eq!(
        read(store, at, member, nodes.clone()).await,
        Err(ErrorCode::NotFound)
    );
    assert!(matches!(
        send(
            store,
            at,
            owner,
            31_008,
            Some(1),
            Mutation::EditProjectMember {
                project,
                member_id: id(2),
                role: ProjectRole::Member,
            }
        )
        .await,
        Applied::Resource(Resource::ProjectMember(_))
    ));
    assert_eq!(
        read(store, at, member, nodes).await,
        Err(ErrorCode::NotFound)
    );
    assert_eq!(
        read(store, at, member, QueryKind::NodeDefaults).await,
        Err(ErrorCode::NotFound)
    );
}

async fn verify_volume_limits(store: &impl Store, at: Timestamp, operator: Actor) {
    let (organisation_id, owner) = create_org(store, at, operator, 89_000).await;
    let project = ProjectScope {
        organisation_id,
        project_id: id(90_000),
    };
    assert!(matches!(
        send(
            store,
            at,
            owner,
            90_000,
            None,
            Mutation::CreateProject {
                project,
                name: "Volume limits".into(),
                first_owner_id: id(1),
            }
        )
        .await,
        Applied::Resource(Resource::Project(_))
    ));
    let volume = |number| volume_object(project, id(number));
    let create = |number, size_bytes| Mutation::CreateVolume {
        object: volume(number),
        spec: VolumeSpec {
            size_bytes,
            placement: VolumePlacement::Scheduled,
        },
    };
    let grow = |number, size_bytes| Mutation::GrowVolume {
        object: volume(number),
        size_bytes,
    };
    let delete = |number| Mutation::DeleteVolume {
        object: volume(number),
    };
    assert_eq!(
        send(store, at, owner, 90_000, None, create(90_000, 4095)).await,
        Applied::Rejected(ErrorCode::VolumeSizeInvalid)
    );
    for index in 90_001..=90_005 {
        let bytes = match index {
            90_004 => MAX_VOLUME_BYTES - 4096,
            90_005 => 4096,
            _ => MAX_VOLUME_BYTES,
        };
        assert!(matches!(
            send(store, at, owner, index, None, create(index, bytes)).await,
            Applied::Resource(Resource::Volume(_))
        ));
    }
    assert_eq!(
        send(store, at, owner, 90_006, None, create(90_006, 4096)).await,
        Applied::Rejected(ErrorCode::VolumeQuota)
    );
    assert_eq!(
        send(store, at, owner, 90_007, Some(1), grow(90_005, 8192)).await,
        Applied::Rejected(ErrorCode::VolumeQuota)
    );
    assert_eq!(
        send(store, at, owner, 90_008, Some(1), delete(90_001)).await,
        Applied::Empty
    );
    assert!(matches!(
        send(store, at, owner, 90_009, Some(1), grow(90_005, 8192)).await,
        Applied::Resource(Resource::Volume(_))
    ));

    let View::Resource(Resource::Node(local)) = read(
        store,
        at,
        Actor::Internal,
        QueryKind::LocalNode { node_id: id(1) },
    )
    .await
    .unwrap()
    .value
    else {
        panic!("missing local node");
    };
    let node = NodeActor {
        node_id: local.id,
        incarnation: local.cluster.incarnation,
    };
    let host = Actor::Node(node);
    let mut roles = local.cluster.roles.clone();
    roles.host.insert(HostRole::Volume);
    let Applied::Resource(Resource::Node(local)) = send(
        store,
        at,
        host,
        90_010,
        None,
        Mutation::ReportInventory {
            node_id: node.node_id,
            incarnation: node.incarnation,
            inventory: NodeInventory {
                reported_at: local.inventory.reported_at + 1,
                disk: Some(DiskInventory {
                    total_bytes: 1 << 30,
                    available_bytes: 1 << 30,
                }),
                ..local.inventory
            },
        },
    )
    .await
    else {
        panic!("failed to advertise volume capacity");
    };
    let Applied::Resource(Resource::Node(local)) = send(
        store,
        at,
        operator,
        90_011,
        Some(local.version),
        Mutation::ConfigureNode {
            node,
            name: None,
            roles: Some(roles),
            budgets: Some(NodeBudgets {
                volume_bytes: 4096,
                ..local.cluster.budgets
            }),
            tenancy: Some(NodeTenancy::Dedicated {
                organisation_id: project.organisation_id,
            }),
        },
    )
    .await
    else {
        panic!("failed to configure volume capacity");
    };
    for number in [90_012, 90_013] {
        assert!(matches!(
            send(store, at, owner, number, None, create(number, 4096)).await,
            Applied::Resource(Resource::Volume(_))
        ));
    }
    let allocate = |number, expected_ledger| Mutation::AllocateVolume {
        object: volume(number),
        copy_id: id(number + 100),
        node,
        expected_ledger,
    };
    let revision = local.cluster.ledger_revision;
    assert!(matches!(
        send(store, at, host, 90_014, Some(1), allocate(90_012, revision)).await,
        Applied::Resource(Resource::Volume(_))
    ));
    assert_eq!(
        send(
            store,
            at,
            host,
            90_015,
            Some(1),
            allocate(90_013, revision + 1)
        )
        .await,
        Applied::Rejected(ErrorCode::VolumeContribution)
    );
    assert_eq!(
        send(store, at, owner, 90_016, Some(2), grow(90_012, 8192)).await,
        Applied::Rejected(ErrorCode::VolumeContribution)
    );
    assert_eq!(
        send(store, at, owner, 90_017, Some(2), delete(90_012)).await,
        Applied::Empty
    );
    assert!(matches!(
        send(
            store,
            at,
            host,
            90_018,
            Some(1),
            allocate(90_013, revision + 2)
        )
        .await,
        Applied::Resource(Resource::Volume(_))
    ));
    assert_eq!(
        send(store, at, owner, 90_019, Some(2), delete(90_013)).await,
        Applied::Empty
    );
}

async fn verify_service_receipts(store: &impl Store, at: Timestamp, operator: Actor) {
    let (organisation_id, owner) = create_org(store, at, operator, 89_100).await;
    let project = project(organisation_id);
    assert!(matches!(
        send(
            store,
            at,
            owner,
            89_101,
            None,
            Mutation::CreateProject {
                project,
                name: "Service receipts".into(),
                first_owner_id: id(1),
            }
        )
        .await,
        Applied::Resource(Resource::Project(_))
    ));
    let get = |kind, actor| read(store, at, actor, kind);
    let local = QueryKind::LocalNode { node_id: id(1) };
    let View::Resource(Resource::Node(host)) =
        get(local.clone(), Actor::Internal).await.unwrap().value
    else {
        panic!("no local fixture node")
    };
    let node = NodeActor {
        node_id: host.id,
        incarnation: host.cluster.incarnation,
    };
    let actor = Actor::Node(node);
    let object = Object {
        collection: Collection::Permanent {
            project,
            resource_kind: PermanentKind::Service,
        },
        id: id(90_000),
    };
    let mut roles = host.cluster.roles.clone();
    roles.host.insert(HostRole::Container);
    assert!(matches!(
        send(
            store,
            at,
            operator,
            90_001,
            Some(host.version),
            Mutation::ConfigureNode {
                node,
                name: None,
                roles: Some(roles),
                tenancy: Some(NodeTenancy::Dedicated {
                    organisation_id: project.organisation_id
                }),
                budgets: Some(NodeBudgets {
                    permanent: Resources {
                        cpu_millicores: 100,
                        ..Default::default()
                    },
                    ..Default::default()
                }),
            }
        )
        .await,
        Applied::Resource(_)
    ));
    let spec = PermanentSpec {
        schema_version: 1,
        name: "test-service".into(),
        workload: PermanentConfig::Service(ServiceSpec {
            architecture: "aarch64".into(),
            replicas: 2,
            containers: vec![ServiceContainer {
                name: "web".into(),
                image: ImageRef { id: id(1) },
                resources: Resources {
                    cpu_millicores: 10,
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
                    failure_threshold: 2,
                    success_threshold: 1,
                }),
                restart_policy: RestartPolicy::Never,
                volumes: Vec::new(),
                secrets: Vec::new(),
                command: None,
                args: None,
            }],
        }),
    };
    assert!(matches!(
        send(
            store,
            at,
            owner,
            90_002,
            None,
            Mutation::CreatePermanent {
                object,
                spec: Box::new(spec),
                manager: PermanentManager::Direct,
            }
        )
        .await,
        Applied::Resource(_)
    ));
    let shrink = command(
        at,
        owner,
        90_003,
        Some(1),
        Mutation::EditPermanent {
            object,
            patch: serde_json::json!({"workload":{"config":{"replicas":1}}}),
            manager: PermanentManager::Direct,
        },
    );
    let outcome = propose(store, shrink.clone()).await;
    assert!(matches!(outcome, Applied::Resource(_)));
    assert_eq!(propose(store, shrink).await, outcome);
    let finish = command(
        at,
        actor,
        90_004,
        None,
        Mutation::FinishServiceScaleDown { object, replica: 1 },
    );
    let outcome = propose(store, finish.clone()).await;
    assert!(matches!(outcome, Applied::Recorded { .. }));
    assert_eq!(propose(store, finish).await, outcome);

    let View::CapacityLedger(ledger) = get(QueryKind::CapacityLedger { node }, Actor::Internal)
        .await
        .unwrap()
        .value
    else {
        panic!("no ledger")
    };
    assert!(matches!(
        send(
            store,
            at,
            actor,
            90_005,
            None,
            Mutation::AssignPermanent {
                node,
                object,
                replica: 0,
                generation: 1,
                expected_revision: ledger.revision,
            }
        )
        .await,
        Applied::Resource(_)
    ));
    let Applied::PermanentPermit(permit) = send(
        store,
        at,
        actor,
        90_006,
        None,
        Mutation::PermitPermanentReport {
            node,
            object,
            replica: 0,
            generation: 1,
        },
    )
    .await
    else {
        panic!("no permit")
    };
    let work = PermanentWork {
        object,
        replica: 0,
        permit,
    };
    for (serial, update) in [
        (90_007, PermanentRunUpdate::Track { retiring: false }),
        (
            90_008,
            PermanentRunUpdate::MarkDispatched {
                operation_id: id(90_008),
                unstarted: true,
            },
        ),
        (
            90_009,
            PermanentRunUpdate::Observe(PermanentObservation {
                sequence: 1,
                exits: 0,
                restarts: 0,
                uncertain_if_live: false,
                state: PermanentObservationState::Running { ready: true },
            }),
        ),
    ] {
        let result = send(
            store,
            at,
            actor,
            serial,
            None,
            Mutation::UpdatePermanentRun { work, update },
        )
        .await;
        assert!(!matches!(result, Applied::Rejected(_)), "{result:?}");
    }
    let probe = command(
        at,
        actor,
        90_010,
        None,
        Mutation::ReportServiceProbe {
            work,
            report: ServiceProbeReport {
                version: 1,
                container: 0,
                sequence: 1,
                passed: true,
            },
        },
    );
    let outcome = propose(store, probe.clone()).await;
    assert!(matches!(outcome, Applied::Resource(_)));
    assert_eq!(propose(store, probe).await, outcome);
    let refresh = command(
        at,
        actor,
        90_011,
        None,
        Mutation::RefreshServiceReadiness { work },
    );
    assert_eq!(propose(store, refresh.clone()).await, Applied::Empty);
    assert_eq!(propose(store, refresh).await, Applied::Empty);
    let View::ServiceEndpoints(page) = get(
        QueryKind::ServiceEndpoints {
            object,
            consumer: None,
            after: None,
            limit: 1,
        },
        actor,
    )
    .await
    .unwrap()
    .value
    else {
        panic!("no endpoint view")
    };
    assert_eq!(page.items.len(), 1);
    assert_eq!(page.items[0].execution, work);

    let View::Resource(Resource::Permanent(value)) =
        get(QueryKind::Get(Subject::Object(object)), owner)
            .await
            .unwrap()
            .value
    else {
        panic!("no desired service");
    };
    assert!(matches!(
        send(
            store,
            at,
            owner,
            90_012,
            Some(value.version),
            Mutation::DeletePermanent { object }
        )
        .await,
        Applied::Resource(_)
    ));
    for (serial, update) in [
        (90_013, PermanentRunUpdate::Track { retiring: true }),
        (
            90_014,
            PermanentRunUpdate::Observe(PermanentObservation {
                sequence: 2,
                exits: 0,
                restarts: 0,
                uncertain_if_live: false,
                state: PermanentObservationState::Absent,
            }),
        ),
        (90_015, PermanentRunUpdate::Cleaned),
    ] {
        let result = send(
            store,
            at,
            actor,
            serial,
            None,
            Mutation::UpdatePermanentRun { work, update },
        )
        .await;
        assert!(!matches!(result, Applied::Rejected(_)), "{result:?}");
    }
    let View::CapacityLedger(ledger) = get(QueryKind::CapacityLedger { node }, Actor::Internal)
        .await
        .unwrap()
        .value
    else {
        panic!("no ledger");
    };
    let release = send(
        store,
        at,
        actor,
        90_016,
        None,
        Mutation::Unassign {
            node,
            expected_revision: ledger.revision,
            workload_id: permanent_assignment(object, 0),
        },
    )
    .await;
    assert!(!matches!(release, Applied::Rejected(_)), "{release:?}");
    assert_eq!(
        send(
            store,
            at,
            actor,
            90_017,
            None,
            Mutation::ConfirmPermanentRemoval { object }
        )
        .await,
        Applied::Empty
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future::Future,
        sync::Arc,
        task::{Context, Poll, Wake, Waker},
        thread,
    };

    struct ThreadWake(thread::Thread);

    impl Wake for ThreadWake {
        fn wake(self: Arc<Self>) {
            self.0.unpark();
        }
    }

    fn block_on<T>(future: impl Future<Output = T>) -> T {
        let waker = Waker::from(Arc::new(ThreadWake(thread::current())));
        let mut context = Context::from_waker(&waker);
        let mut future = std::pin::pin!(future);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(value) => return value,
                Poll::Pending => thread::park(),
            }
        }
    }

    #[test]
    fn memory_store_hostnames_conform() {
        block_on(hostname_conformance(
            &MemoryStore::default(),
            10,
            async |_, _| {},
        ));
    }

    #[test]
    fn memory_store_ingress_conforms() {
        block_on(ingress_conformance(&MemoryStore::default(), AT));
    }

    #[test]
    fn memory_store_conforms() {
        block_on(store_conformance_at_with_clock(
            &MemoryStore::default(),
            AT,
            async |store, at| {
                advance_memory_fixture_clock(store, at);
            },
        ));
    }
}
