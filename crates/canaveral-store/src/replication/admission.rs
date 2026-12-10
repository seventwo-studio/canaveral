//! Which forwarded commands a replication peer may submit.
//!
//! A peer authenticates as one control node of the installation. A command
//! it forwards either carries its own credential, which the domain checks,
//! or acts with node or internal authority, which only the peer's node may
//! hold. The one exception is the inventory report a control node relays for
//! a member node it authenticated over mutual TLS; a peer can never act as
//! another replication member. Every mutation has an explicit rule here and
//! anything else is refused, so a new mutation is refused from peers until it
//! gets one.

use super::PeerIdentity;
use canaveral_domain::{Actor, Command, CommandV2, Mutation, NodeActor};
use uuid::Uuid;

/// Whether `peer` may submit `command` to the leader. `member` tells whether
/// a node belongs to the replication membership, learners included.
pub(crate) fn peer_may_propose(
    Command::V2(command): &Command,
    peer: PeerIdentity,
    member: impl Fn(Uuid) -> bool,
) -> bool {
    match command.actor {
        Actor::Anonymous
        | Actor::Session(_)
        | Actor::ProjectKey(_)
        | Actor::Setup(_)
        | Actor::Join(_) => credential_authorized(&command.mutation),
        Actor::Node(actor) if actor.node_id == peer.node_id => node_bound(actor, command),
        Actor::Node(actor) => relayed_report(actor, command) && !member(actor.node_id),
        Actor::Internal => internal_bound(peer, &command.mutation),
    }
}

/// A command acting as the peer's own node may only name that node where the
/// mutation has a node of its own.
fn node_bound(actor: NodeActor, command: &CommandV2) -> bool {
    match &command.mutation {
        Mutation::ReportInventory { .. } => relayed_report(actor, command),
        Mutation::PublishControlCa { node, .. } | Mutation::RotateNodeIdentity { node, .. } => {
            *node == actor
        }
        // The actor is the acting control node; the domain checks its control
        // role, the target node and, for activation, the certificate issuer.
        Mutation::ActivateNode { .. } | Mutation::ReplaceNodeEnrolmentKey { .. } => true,
        _ => false,
    }
}

/// An inventory report that names its own actor, as the domain requires.
fn relayed_report(actor: NodeActor, command: &CommandV2) -> bool {
    matches!(
        command.mutation,
        Mutation::ReportInventory { node_id, incarnation, .. }
            if NodeActor { node_id, incarnation } == actor
    )
}

/// Internal authority is trusted by the domain without a credential, so a
/// peer may use it only where the effect stays on its own node, or where the
/// forwarding daemon verified the account's password itself.
fn internal_bound(peer: PeerIdentity, mutation: &Mutation) -> bool {
    match mutation {
        Mutation::Initialise {
            installation_id,
            node_id,
            ..
        } => *installation_id == peer.installation_id && *node_id == peer.node_id,
        Mutation::Reserve { node, .. } | Mutation::Release { node, .. } => {
            node.node_id == peer.node_id
        }
        Mutation::SignIn { .. } => true,
        _ => false,
    }
}

/// Mutations the domain authorizes from the actor's own credential. The
/// match lists every mutation so a new one needs a decision here.
fn credential_authorized(mutation: &Mutation) -> bool {
    match mutation {
        // Node or internal authority only.
        Mutation::Initialise { .. }
        | Mutation::RefreshOperatorSetup { .. }
        | Mutation::ReportInventory { .. }
        | Mutation::ActivateNode { .. }
        | Mutation::PublishControlCa { .. }
        | Mutation::ReplaceNodeEnrolmentKey { .. }
        | Mutation::Reserve { .. }
        | Mutation::Release { .. }
        | Mutation::SignIn { .. } => false,
        Mutation::EnrolNode { .. }
        | Mutation::ConfigureNode { .. }
        | Mutation::SetNodeDefaults { .. }
        | Mutation::CreateJoinToken { .. }
        | Mutation::RevokeJoinToken { .. }
        | Mutation::RemoveNode { .. }
        | Mutation::RotateNodeIdentity { .. }
        | Mutation::EditInstallation { .. }
        | Mutation::EditNode { .. }
        | Mutation::CreateOrganisation { .. }
        | Mutation::EditOrganisation { .. }
        | Mutation::CreateOrganisationMember { .. }
        | Mutation::EditOrganisationMember { .. }
        | Mutation::IssueSetup { .. }
        | Mutation::IssueFirstOwnerSetup { .. }
        | Mutation::CreateProject { .. }
        | Mutation::EditProject { .. }
        | Mutation::CreateProjectMember { .. }
        | Mutation::EditProjectMember { .. }
        | Mutation::CreateProjectKey { .. }
        | Mutation::Delete { .. }
        | Mutation::EditMe { .. }
        | Mutation::RedeemSetup { .. }
        | Mutation::AcceptSetup { .. }
        | Mutation::SignOut => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canaveral_domain::Verifier;
    use uuid::Uuid;

    const NODE_AUTHORITY: [&str; 9] = [
        "initialise",
        "refresh_operator_setup",
        "report_inventory",
        "activate_node",
        "publish_control_ca",
        "replace_node_enrolment_key",
        "rotate_node_identity",
        "reserve",
        "release",
    ];

    /// Nodes 1 and 2 are replication members; any other node is a member
    /// node that a control node serves.
    fn admit(command: &Command, peer: PeerIdentity) -> bool {
        peer_may_propose(command, peer, |id| id.as_u128() <= 2)
    }

    fn peer(node: u128) -> PeerIdentity {
        PeerIdentity {
            installation_id: Uuid::from_u128(1),
            node_id: Uuid::from_u128(node),
            incarnation: 1,
            epoch: 1,
        }
    }

    /// One command per mutation kind, all naming node 1 of installation 1.
    fn fixtures() -> Vec<(String, Command)> {
        let golden: serde_json::Value = serde_json::from_str(include_str!(
            "../../../canaveral-domain/tests/command_v2.json"
        ))
        .unwrap();
        golden["commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| {
                let kind = value["command"]["mutation"]["kind"].as_str().unwrap();
                (
                    kind.to_owned(),
                    serde_json::from_value(value.clone()).unwrap(),
                )
            })
            .collect()
    }

    fn with_actor(command: &Command, actor: Actor) -> Command {
        let Command::V2(mut command) = command.clone();
        command.actor = actor;
        Command::V2(command)
    }

    fn with_node(command: &Command, other: NodeActor) -> Command {
        let Command::V2(mut command) = command.clone();
        match &mut command.mutation {
            Mutation::ReportInventory {
                node_id,
                incarnation,
                ..
            } => {
                *node_id = other.node_id;
                *incarnation = other.incarnation;
            }
            Mutation::ActivateNode { node, .. }
            | Mutation::PublishControlCa { node, .. }
            | Mutation::ReplaceNodeEnrolmentKey { node, .. }
            | Mutation::RotateNodeIdentity { node, .. }
            | Mutation::Reserve { node, .. }
            | Mutation::Release { node, .. } => *node = other,
            Mutation::Initialise { node_id, .. } => *node_id = other.node_id,
            _ => {}
        }
        Command::V2(command)
    }

    #[test]
    fn peer_commands_with_node_authority_are_bound_to_the_peer() {
        let own = peer(1);
        let other = peer(2);
        let other_node = NodeActor {
            node_id: other.node_id,
            incarnation: 1,
        };
        let own_node = NodeActor {
            node_id: own.node_id,
            incarnation: 1,
        };
        let commands = fixtures();
        let kinds: std::collections::BTreeSet<_> =
            commands.iter().map(|(kind, _)| kind.as_str()).collect();
        assert_eq!(kinds.len(), 34, "the fixture names every mutation kind");
        for (kind, command) in &commands {
            let node_authority = NODE_AUTHORITY.contains(&kind.as_str());
            // As recorded: node and internal authority are refused from any
            // other node, credential actors are relayed for the domain.
            assert_eq!(
                admit(command, own),
                kind != "refresh_operator_setup",
                "{kind} from its own node"
            );
            assert_eq!(
                admit(command, other),
                !node_authority || kind == "sign_in",
                "{kind} from another node"
            );
            // Node authority for another node, even when sent by itself.
            if node_authority && kind != "refresh_operator_setup" {
                assert_eq!(
                    admit(&with_node(command, other_node), own),
                    matches!(
                        kind.as_str(),
                        "activate_node" | "replace_node_enrolment_key"
                    ),
                    "{kind} naming another node"
                );
            }
            // Internal authority only for the explicit node-local kinds.
            assert_eq!(
                admit(&with_actor(command, Actor::Internal), own),
                matches!(
                    kind.as_str(),
                    "initialise" | "reserve" | "release" | "sign_in"
                ),
                "{kind} as internal"
            );
            // A node actor only for the kinds a node performs itself.
            for (actor, sender) in [(own_node, own), (other_node, own), (own_node, other)] {
                let expected = actor.node_id == sender.node_id
                    && matches!(
                        kind.as_str(),
                        "report_inventory"
                            | "activate_node"
                            | "publish_control_ca"
                            | "replace_node_enrolment_key"
                            | "rotate_node_identity"
                    );
                assert_eq!(
                    admit(&with_actor(command, Actor::Node(actor)), sender),
                    expected,
                    "{kind} as node {actor:?} from {sender:?}"
                );
            }
            // A credential actor never carries node or internal authority. An
            // operator session may rotate a node identity; the domain checks it.
            let verifier: Verifier =
                serde_json::from_value(serde_json::to_value([7u8; 32]).unwrap()).unwrap();
            let session = Actor::Session(verifier);
            assert_eq!(
                admit(&with_actor(command, session), own),
                (!node_authority || kind == "rotate_node_identity") && kind != "sign_in",
                "{kind} as a session"
            );
        }
        let (_, initialise) = &commands[0];
        let foreign = PeerIdentity {
            installation_id: Uuid::from_u128(9),
            ..own
        };
        assert!(!admit(initialise, foreign));
        let stale = commands
            .iter()
            .find(|(kind, _)| kind == "report_inventory")
            .map(|(_, command)| {
                with_node(
                    command,
                    NodeActor {
                        incarnation: 2,
                        ..own_node
                    },
                )
            })
            .unwrap();
        assert!(!admit(&stale, own), "another incarnation");

        // A control node relays a member node's own report, but never acts as
        // another replication member, and relays nothing else.
        let worker = NodeActor {
            node_id: Uuid::from_u128(3),
            incarnation: 4,
        };
        for (kind, command) in &commands {
            let relayed = with_actor(&with_node(command, worker), Actor::Node(worker));
            for sender in [own, other] {
                assert_eq!(
                    admit(&relayed, sender),
                    kind == "report_inventory",
                    "{kind} relayed for a member node from {sender:?}"
                );
            }
        }
        let report = &commands
            .iter()
            .find(|(kind, _)| kind == "report_inventory")
            .unwrap()
            .1;
        let as_other = with_actor(&with_node(report, other_node), Actor::Node(other_node));
        assert!(!admit(&as_other, own), "a report for another member");
        assert!(admit(&as_other, other), "a member's own report");
        let mismatched = with_actor(
            &with_node(report, worker),
            Actor::Node(NodeActor {
                incarnation: 5,
                ..worker
            }),
        );
        assert!(
            !admit(&mismatched, own),
            "a relayed report for another incarnation"
        );
    }
}
