//! Reusable phase 0 Store conformance suite. Pass a fresh store and run this
//! future in the backend's usual async test runtime.

use crate::*;
use uuid::Uuid;

const AT: Timestamp = 1_000;

fn id(value: u128) -> Uuid {
    Uuid::from_u128(value)
}

fn verifier(kind: CredentialKind) -> Verifier {
    kind.verifier(&kind.generate().expect("test credential generation"))
        .unwrap()
}

fn setup(value: u128) -> SetupGrant {
    SetupGrant {
        id: id(value),
        verifier: verifier(CredentialKind::Setup),
        expires_at: AT + 100,
    }
}

fn command(actor: Actor, seq: u128, version: Option<u64>, mutation: Mutation) -> Command {
    Command::V1(CommandV1 {
        actor,
        at: AT,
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

async fn send(
    store: &impl Store,
    actor: Actor,
    seq: u128,
    version: Option<u64>,
    mutation: Mutation,
) -> Applied {
    propose(store, command(actor, seq, version, mutation)).await
}

async fn read(
    store: &impl Store,
    actor: Actor,
    kind: QueryKind,
) -> Result<Versioned<View>, ErrorCode> {
    store
        .read(Query {
            actor,
            at: AT,
            kind,
        })
        .await
        .expect("store read")
}

fn read_object(collection: Collection, id: Uuid) -> QueryKind {
    QueryKind::Get(Subject::Object(Object { collection, id }))
}

async fn sign_in(store: &impl Store, setup: &SetupGrant, seq: u128) -> Actor {
    let redeem = Mutation::RedeemSetup {
        display_name: "Test account".to_owned(),
        password: PasswordHash::prepare("fixture password, never used for login").unwrap(),
    };
    let setup_actor = Actor::Setup(setup.verifier);
    assert!(matches!(
        send(store, setup_actor, seq, None, redeem.clone()).await,
        Applied::Resource(Resource::Account(_))
    ));
    assert_eq!(
        send(store, setup_actor, seq, None, redeem).await,
        Applied::Rejected(ErrorCode::InvalidCredentials)
    );
    let session = verifier(CredentialKind::Session);
    assert!(matches!(
        send(
            store,
            Actor::Internal,
            seq + 1,
            None,
            Mutation::SignIn {
                account_id: setup.verifier.setup_account_id(),
                checked_version: 1,
                session_id: id(seq + 1),
                verifier: session,
                expires_at: AT + 200,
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

async fn create_org(store: &impl Store, operator: Actor, seq: u128) -> (Uuid, Actor) {
    let credentials = setup(seq);
    let organisation_id = id(seq);
    assert!(matches!(
        send(
            store,
            operator,
            seq,
            None,
            Mutation::CreateOrganisation {
                organisation_id,
                name: "Test organisation".to_owned(),
                first_owner_id: id(1),
                setup: credentials.clone(),
            }
        )
        .await,
        Applied::Resource(Resource::Organisation(_))
    ));
    (organisation_id, sign_in(store, &credentials, seq + 1).await)
}

async fn watch(store: &impl Store, actor: Actor, watch: WatchScope, limit: u16) -> (Scope, Cursor) {
    let point = read(store, actor, QueryKind::WatchCheckpoint(watch))
        .await
        .unwrap();
    let View::WatchCheckpoint(grant) = point.value else {
        panic!("missing watch grant")
    };
    (
        Scope {
            actor,
            at: AT,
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
    let bootstrap = setup(1);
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
            disk: None,
            os_name: None,
            os_version: None,
            virtualisation: None,
            health: None,
            reported_at: AT,
        },
        operator_setup: bootstrap.clone(),
    };
    assert_eq!(
        read(store, Actor::Internal, QueryKind::LocalNode).await,
        Err(ErrorCode::NotFound)
    );
    let Applied::Resource(Resource::Node(node)) =
        send(store, Actor::Internal, 1, None, initialise.clone()).await
    else {
        panic!("initialisation did not return the local node");
    };
    assert_eq!(node.id, id(1));
    assert_eq!(
        read(store, Actor::Internal, QueryKind::LocalNode)
            .await
            .unwrap()
            .value,
        View::Resource(Resource::Node(node))
    );
    assert_eq!(
        read(store, Actor::Anonymous, QueryKind::LocalNode).await,
        Err(ErrorCode::Unauthenticated)
    );
    assert_eq!(
        send(store, Actor::Internal, 2, None, initialise).await,
        Applied::Empty
    );
    let operator = sign_in(store, &bootstrap, 3).await;
    let (a, owner_a) = create_org(store, operator, 10).await;
    let (b, owner_b) = create_org(store, operator, 20).await;
    for node in [id(1), id(2)] {
        assert_eq!(
            read(store, owner_a, read_object(Collection::Nodes, node)).await,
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
    let missing = read(store, owner_b, read_object(a_collection, id(51)))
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
    let operation = command(owner_a, 100, None, first.clone());
    let original = propose(store, operation.clone()).await;
    assert!(matches!(
        original,
        Applied::Resource(Resource::Project(Project { version: 1, .. }))
    ));
    assert_eq!(propose(store, operation.clone()).await, original);
    let foreign = command(owner_b, 100, None, first.clone());
    assert_eq!(
        propose(store, foreign).await,
        Applied::Rejected(ErrorCode::NotFound)
    );
    let foreign_error = read(store, owner_b, read_object(a_collection, id(50)))
        .await
        .unwrap_err();
    assert_eq!(
        serde_json::to_vec(&Problem::from(missing)).unwrap(),
        serde_json::to_vec(&Problem::from(foreign_error)).unwrap()
    );
    assert_eq!(
        read(store, operator, read_object(a_collection, id(50))).await,
        Err(ErrorCode::NotFound)
    );

    let mut changed_intent = operation.clone();
    let Command::V1(changed) = &mut changed_intent;
    changed.operation.as_mut().unwrap().fingerprint = Fingerprint::of(b"different intent");
    assert_eq!(
        propose(store, changed_intent).await,
        Applied::Rejected(ErrorCode::OperationConflict)
    );

    assert_eq!(
        send(store, owner_a, 101, Some(99), edit.clone()).await,
        Applied::Rejected(ErrorCode::VersionConflict)
    );
    let update = send(store, owner_a, 102, Some(1), edit.clone()).await;
    assert!(matches!(
        update,
        Applied::Resource(Resource::Project(Project { version: 2, .. }))
    ));
    assert_eq!(propose(store, operation).await, original);
    assert!(matches!(
        send(
            store,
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
        matches!(read(store, owner_b, read_object(b_collection, id(50))).await,
        Ok(Versioned { value: View::Resource(Resource::Project(Project { organisation_id, .. })), .. })
        if organisation_id == b)
    );

    let list_orgs = |limit, after| QueryKind::List {
        collection: Collection::Organisations,
        after,
        limit,
    };
    let View::Page(first_page) = read(store, operator, list_orgs(1, None))
        .await
        .unwrap()
        .value
    else {
        panic!("expected page")
    };
    assert_eq!(first_page.next_after, Some(a));
    let View::Page(second_page) = read(store, operator, list_orgs(1, first_page.next_after))
        .await
        .unwrap()
        .value
    else {
        panic!("expected page")
    };
    assert_eq!(second_page.items.len(), 1);
    assert_eq!(second_page.next_after, None);
    let View::Page(tenant_page) = read(store, owner_a, list_orgs(1, None))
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
        owner_a,
        WatchScope::Project { project: a_project },
        1,
    )
    .await;
    let (scope_b, cursor_b) = watch(
        store,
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
        send(store, owner_a, 103, None, key_put.clone()).await,
        Applied::Resource(Resource::ProjectKey(_))
    ));
    assert!(matches!(
        send(store, owner_a, 104, Some(2), edit).await,
        Applied::Resource(Resource::Project(_))
    ));
    let project_key = Actor::ProjectKey(key_verifier);
    assert!(read(store, project_key, read_object(a_collection, id(50)))
        .await
        .is_ok());
    assert_eq!(
        read(store, project_key, read_object(b_collection, id(50))).await,
        Err(ErrorCode::NotFound)
    );
    assert_eq!(
        read(store, project_key, read_object(keys, id(1))).await,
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
        send(store, owner_a, 105, Some(3), delete(a_collection, id(50))).await,
        Applied::Rejected(ErrorCode::ParentNotEmpty)
    );
    assert_eq!(
        send(store, owner_a, 106, Some(1), delete(owners, id(1))).await,
        Applied::Rejected(ErrorCode::LastOwner)
    );
    assert_eq!(
        send(store, owner_a, 107, Some(2), delete(a_members, id(1))).await,
        Applied::Rejected(ErrorCode::LastOwner)
    );

    let (key_scope, key_cursor) = watch(store, project_key, scope_a.watch, 1).await;
    assert_eq!(
        send(store, owner_a, 108, Some(1), delete(keys, id(1))).await,
        Applied::Empty
    );
    assert_eq!(
        send(store, owner_a, 108, Some(1), delete(keys, id(1))).await,
        Applied::Empty
    );
    assert_eq!(
        get_changes(store, key_scope, key_cursor).await,
        Err(ErrorCode::Unauthenticated)
    );
    assert_eq!(
        send(store, owner_a, 109, None, key_put).await,
        Applied::Rejected(ErrorCode::AlreadyExists)
    );
    let deleted = get_changes(store, scope_a, next.cursor).await.unwrap();
    assert!(matches!(
        deleted.records[0].change,
        Change::Delete { version: 2 }
    ));

    let (org_scope, org_cursor) = watch(
        store,
        owner_a,
        WatchScope::Organisation { organisation_id: a },
        20,
    )
    .await;
    assert_eq!(
        send(store, owner_a, 110, Some(3), delete(a_collection, id(50))).await,
        Applied::Empty
    );
    assert_eq!(
        send(store, owner_a, 111, None, first).await,
        Applied::Rejected(ErrorCode::AlreadyExists)
    );
    assert_eq!(
        read(store, owner_a, read_object(a_collection, id(50))).await,
        Err(ErrorCode::NotFound)
    );
    assert_eq!(
        get_changes(store, org_scope, org_cursor).await,
        Err(ErrorCode::Forbidden)
    );

    let peer_setup = setup(120);
    assert!(matches!(
        send(
            store,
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
    let peer = sign_in(store, &peer_setup, 121).await;
    let shared_project = Mutation::CreateProject {
        project: ProjectScope {
            organisation_id: a,
            project_id: id(51),
        },
        name: "Shared project".into(),
        first_owner_id: id(1),
    };
    assert!(matches!(
        send(store, owner_a, 123, None, shared_project.clone()).await,
        Applied::Resource(Resource::Project(_))
    ));
    assert_eq!(
        send(store, peer, 123, None, shared_project.clone()).await,
        Applied::Rejected(ErrorCode::AlreadyExists)
    );

    let (active_scope, active_cursor) = watch(
        store,
        owner_a,
        WatchScope::Organisation { organisation_id: a },
        20,
    )
    .await;
    for (seq, state) in [
        (124, OrganisationState::Disabled),
        (125, OrganisationState::Active),
    ] {
        let View::Resource(org) = read(store, operator, read_object(Collection::Organisations, a))
            .await
            .unwrap()
            .value
        else {
            panic!("expected organisation")
        };
        assert!(matches!(
            send(
                store,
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
                send(store, owner_a, 123, None, shared_project.clone()).await,
                Applied::Rejected(ErrorCode::NotFound)
            );
        }
    }
    assert_eq!(
        get_changes(store, active_scope, active_cursor).await,
        Err(ErrorCode::Forbidden)
    );

    assert_eq!(
        send(store, owner_b, 112, None, Mutation::SignOut).await,
        Applied::Empty
    );
    assert_eq!(
        get_changes(store, scope_b, cursor_b).await,
        Err(ErrorCode::Unauthenticated)
    );
    assert_eq!(
        send(
            store,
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
    fn memory_store_conforms() {
        block_on(store_conformance(&MemoryStore::default()));
    }

    #[test]
    fn retained_cursor_floor_is_exclusive() {
        let store = MemoryStore::default();
        block_on(async {
            let bootstrap = setup(1);
            let inventory = NodeInventory {
                platform: HostPlatform::Linux,
                architecture: "aarch64".into(),
                logical_cpus: 1,
                memory_bytes: 4096,
                disk: None,
                os_name: None,
                os_version: None,
                virtualisation: None,
                health: None,
                reported_at: AT,
            };
            assert!(matches!(
                send(
                    &store,
                    Actor::Internal,
                    1,
                    None,
                    Mutation::Initialise {
                        installation_id: id(1),
                        node_id: id(1),
                        installation_name: "Test installation".into(),
                        node_name: "Test node".into(),
                        inventory: inventory.clone(),
                        operator_setup: bootstrap.clone(),
                    }
                )
                .await,
                Applied::Resource(Resource::Node(_))
            ));
            let operator = sign_in(&store, &bootstrap, 3).await;
            for step in 1..=PHASE_ZERO_CHANGE_RETENTION as u64 {
                let report = Mutation::ReportInventory {
                    node_id: id(1),
                    inventory: NodeInventory {
                        reported_at: AT + step,
                        ..inventory.clone()
                    },
                };
                assert!(matches!(
                    send(&store, Actor::Internal, u128::from(step), None, report).await,
                    Applied::Resource(Resource::Node(_))
                ));
            }
            let (scope, _) = watch(&store, operator, WatchScope::Installation, 1).await;
            assert_eq!(
                get_changes(&store, scope, Cursor(1)).await,
                Err(ErrorCode::CursorExpired)
            );
            let batch = get_changes(&store, scope, Cursor(2)).await.unwrap();
            assert_eq!(batch.cursor, Cursor(3));
            assert!(batch.more);
        });
    }
}
