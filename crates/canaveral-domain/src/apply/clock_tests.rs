//! Command time and the durable clock. Apply raises a command's time to the
//! durable clock, and only a command whose actor is accepted moves it.

use super::*;
use crate::store::MemoryTransaction;

const AT: Timestamp = 1_000;
/// Far enough ahead to expire every credential and prune every queued row.
const LATER: Timestamp = AT + 10 * RECEIPT_REPLAY_WINDOW;

fn verifier(kind: CredentialKind) -> Verifier {
    kind.verifier(&kind.generate().unwrap()).unwrap()
}

fn command(
    actor: Actor,
    at: Timestamp,
    seq: u128,
    if_match: Option<u64>,
    mutation: Mutation,
) -> Command {
    Command::V2(CommandV2 {
        actor,
        at,
        operation: Some(Operation {
            id: Uuid::from_u128(seq),
            fingerprint: Fingerprint::of(&seq.to_be_bytes()),
        }),
        if_match,
        mutation,
    })
}

fn rename(name: &str) -> Mutation {
    Mutation::EditMe {
        display_name: name.into(),
    }
}

/// An installation with a signed-in operator: the setup and the session are
/// queued for pruning.
fn installation() -> (Vec<Command>, Verifier) {
    let setup = verifier(CredentialKind::Setup);
    let session = verifier(CredentialKind::Session);
    let account_id = setup.setup_account_id();
    let log = vec![
        command(
            Actor::Internal,
            AT,
            1,
            None,
            Mutation::Initialise {
                installation_id: Uuid::from_u128(1),
                node_id: Uuid::from_u128(2),
                installation_name: "Clock installation".into(),
                node_name: "Clock node".into(),
                inventory: NodeInventory {
                    platform: HostPlatform::Linux,
                    architecture: "aarch64".into(),
                    logical_cpus: 1,
                    memory_bytes: 4096,
                    gpu_memory_bytes: None,
                    reported_at: AT,
                    disk: None,
                    os_name: None,
                    os_version: None,
                    virtualisation: None,
                    health: None,
                },
                operator_setup: SetupGrant {
                    id: Uuid::from_u128(3),
                    verifier: setup,
                    expires_at: AT + 100,
                },
            },
        ),
        command(
            Actor::Setup(setup),
            AT,
            2,
            None,
            Mutation::RedeemSetup {
                account_id,
                display_name: "Clock operator".into(),
                password: PasswordHash::prepare("fixture password, never used for login").unwrap(),
            },
        ),
        command(
            Actor::Internal,
            AT,
            3,
            None,
            Mutation::SignIn {
                account_id,
                checked_version: 1,
                session_id: Uuid::from_u128(4),
                verifier: session,
                expires_at: AT + 200,
            },
        ),
    ];
    (log, session)
}

/// Commands whose actor the domain refuses, all from far in the future.
fn refused_actors() -> Vec<(&'static str, Command)> {
    vec![
        (
            "unknown session",
            command(
                Actor::Session(verifier(CredentialKind::Session)),
                LATER,
                20,
                Some(1),
                rename("Unknown session"),
            ),
        ),
        (
            "unknown setup",
            command(
                Actor::Setup(verifier(CredentialKind::Setup)),
                LATER,
                21,
                None,
                Mutation::RedeemSetup {
                    account_id: Uuid::from_u128(22),
                    display_name: "Unknown setup".into(),
                    password: PasswordHash::prepare("fixture password, never used for login")
                        .unwrap(),
                },
            ),
        ),
        (
            "unknown project key",
            command(
                Actor::ProjectKey(verifier(CredentialKind::ProjectKey)),
                LATER,
                23,
                Some(1),
                rename("Unknown key"),
            ),
        ),
        (
            "anonymous",
            command(Actor::Anonymous, LATER, 24, Some(1), rename("Anonymous")),
        ),
    ]
}

fn applied(tx: &mut MemoryTransaction, command: Command) -> Applied {
    let Outcome::V1(applied) = apply(tx, command).unwrap();
    applied
}

fn installed(log: &[Command]) -> MemoryTransaction {
    let mut tx = MemoryTransaction::default();
    for command in log {
        assert!(
            !matches!(applied(&mut tx, command.clone()), Applied::Rejected(_)),
            "fixture command"
        );
    }
    tx
}

#[test]
fn refused_actor_leaves_clock_sessions_and_pruning_untouched() {
    let (log, session) = installation();
    let mut tx = installed(&log);
    let queued = maintenance::clock(&tx).unwrap();
    assert_eq!(queued.at, AT);
    assert!(queued.tail > queued.head, "setup and session await pruning");
    let before = tx.clone();
    for (label, command) in refused_actors() {
        assert!(
            matches!(applied(&mut tx, command), Applied::Rejected(_)),
            "{label}"
        );
        // No write at all: the clock, the session and the prune queue.
        assert_eq!(tx, before, "{label}");
    }
    // The session still acts at the committed time.
    assert!(matches!(
        applied(
            &mut tx,
            command(
                Actor::Session(session),
                AT + 1,
                30,
                Some(1),
                rename("Still")
            )
        ),
        Applied::Resource(Resource::Account(_))
    ));
}

#[test]
fn past_time_acts_at_the_durable_clock() {
    let (log, session) = installation();
    let mut tx = installed(&log);
    let actor = Actor::Session(session);
    assert!(matches!(
        applied(
            &mut tx,
            command(actor, AT + 150, 40, Some(1), rename("Later"))
        ),
        Applied::Resource(_)
    ));
    assert_eq!(maintenance::clock(&tx).unwrap().at, AT + 150);
    // A time before the clock acts at the clock, which never runs back.
    let Applied::Resource(Resource::Account(account)) =
        applied(&mut tx, command(actor, AT, 41, Some(2), rename("Earlier")))
    else {
        panic!("a past time from an accepted actor applies");
    };
    assert_eq!(account.version, 3);
    assert_eq!(maintenance::clock(&tx).unwrap().at, AT + 150);
    // Once the session has expired at the committed time, an earlier time
    // cannot revive it.
    let expired = AT + 250;
    let before = {
        let mut tx = tx.clone();
        maintenance::advance(&mut tx, expired).unwrap();
        tx
    };
    let mut advanced = before.clone();
    assert!(matches!(
        applied(
            &mut advanced,
            command(actor, AT, 42, Some(3), rename("Revived"))
        ),
        Applied::Rejected(_)
    ));
    assert_eq!(advanced, before);
}

#[test]
fn replaying_the_log_gives_the_same_state() {
    let (mut log, session) = installation();
    let actor = Actor::Session(session);
    for (seq, (_, refused)) in (50..).zip(refused_actors()) {
        log.push(refused);
        log.push(command(actor, AT + 1, seq, None, rename("Lookup")));
    }
    log.push(command(actor, AT - 500, 60, Some(1), rename("Past")));
    log.push(command(actor, AT + 2, 61, Some(2), rename("Present")));
    let replay = |log: &[Command]| {
        let mut tx = MemoryTransaction::default();
        let outcomes: Vec<_> = log
            .iter()
            .map(|command| applied(&mut tx, command.clone()))
            .collect();
        (tx, outcomes)
    };
    let (first, outcomes) = replay(&log);
    assert_eq!(replay(&log), (first.clone(), outcomes.clone()));
    // The replayed state is the one in which no refused actor moved time:
    // the session outlived every far-future refusal.
    assert_eq!(maintenance::clock(&first).unwrap().at, AT + 2);
    assert!(matches!(
        outcomes.last(),
        Some(Applied::Resource(Resource::Account(account))) if account.display_name == "Present"
    ));
}
