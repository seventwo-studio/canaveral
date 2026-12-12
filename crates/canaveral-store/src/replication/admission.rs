//! Which forwarded commands a replication peer may submit.
//!
//! Every replica, learners included, holds the whole cluster state with its
//! credential verifiers, so a credential inside a command proves only that
//! the sender holds a replica, not that a client presented it. Authority to
//! change state for anyone other than the sender itself therefore belongs to
//! voters: a voter of every voter set forwards credential commands, signs in
//! an account whose password it verified, and relays the inventory report of
//! a node outside the replication membership that it authenticated over
//! mutual TLS. A learner forwards only what its own authenticated node and
//! incarnation do.
//!
//! Every mutation has an explicit rule here and anything else is refused, so
//! a new mutation is refused from peers until it gets one. The leader checks
//! the rule before it proposes a forwarded command, and every replica checks
//! it again when the command applies, against the membership committed before
//! the command in the log. A membership change between the two therefore
//! cannot widen what a forwarded command may do.

use super::PeerIdentity;
use crate::raft::{Membership, Payload, Prepared};
use canaveral_domain::{Actor, Command, CommandV2, Mutation, NodeActor};
use uuid::Uuid;

/// What the forwarding member must be for a command to apply.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Relay {
    /// The command carries a credential, which the domain checks. Every
    /// replica holds the verifiers, so only a voter may forward it.
    Credential,
    /// The command acts as the member's own node and incarnation.
    OwnNode,
    /// The command acts with control-node authority, which only a voter of
    /// every voter set holds.
    Voter,
    /// A voter relays the report of `node`, which must not be a member.
    Report { node: Uuid },
}

impl Relay {
    pub(super) fn needs_voter(self) -> bool {
        match self {
            Self::OwnNode => false,
            Self::Credential | Self::Voter | Self::Report { .. } => true,
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(super) enum AppendRelay {
    LeaderOnly,
    LocalOnly,
}

/// The membership, leader-command and loss-release entries enter through
/// local store APIs. Only a
/// verified Raft leader can relay the resulting entries in Append.
pub(super) fn append_relay(payload: &Payload) -> AppendRelay {
    match payload {
        Payload::Blank
        | Payload::Normal(Prepared::Command { .. })
        | Payload::Normal(
            Prepared::MembershipIntent(_)
            | Prepared::MembershipAbort { .. }
            | Prepared::ArchiveTrust(_)
            | Prepared::LeaderIntent(_)
            | Prepared::LeaderConfirmation { .. }
            | Prepared::ReleaseLossRetention(_),
        )
        | Payload::Membership(_)
        | Payload::Control(..) => AppendRelay::LeaderOnly,
        Payload::ControlProposal(_) => AppendRelay::LocalOnly,
    }
}

/// The rule for `peer` forwarding `command`, or `None` when no member may.
pub(crate) fn requirement(Command::V2(command): &Command, peer: PeerIdentity) -> Option<Relay> {
    // A relative lifetime changes when the inner mutation expires, measured
    // from committed time at apply, not who may send it. One level only: the
    // domain refuses a nested wrapper.
    if let Mutation::RelativeTime { mutation, .. } = &command.mutation {
        if matches!(**mutation, Mutation::RelativeTime { .. }) {
            return None;
        }
        let inner = CommandV2 {
            mutation: (**mutation).clone(),
            ..command.clone()
        };
        return requirement(&Command::V2(inner), peer);
    }
    let own = NodeActor {
        node_id: peer.node_id,
        incarnation: peer.incarnation,
    };
    match command.actor {
        Actor::Anonymous
        | Actor::Session(_)
        | Actor::ProjectKey(_)
        | Actor::Setup(_)
        | Actor::Join(_) => credential_authorized(&command.mutation).then_some(Relay::Credential),
        Actor::Node(actor) if actor == own => node_bound(actor, command),
        // Another incarnation of the peer's node is not the peer.
        Actor::Node(actor) if actor.node_id == peer.node_id => None,
        Actor::Node(actor) => reports_itself(actor, command).then_some(Relay::Report {
            node: actor.node_id,
        }),
        Actor::Internal => internal_bound(peer, &command.mutation),
    }
}

/// Whether `membership` lets `peer` forward `command`.
pub(crate) fn permitted(command: &Command, peer: PeerIdentity, membership: &Membership) -> bool {
    match requirement(command, peer) {
        None => false,
        Some(Relay::OwnNode) => member(peer, membership),
        Some(Relay::Credential | Relay::Voter) => voter(peer, membership),
        Some(Relay::Report { node }) => {
            voter(peer, membership) && membership.membership().get_node(&node).is_none()
        }
    }
}

pub(crate) fn member(peer: PeerIdentity, membership: &Membership) -> bool {
    membership
        .get_node(&peer.node_id)
        .is_some_and(|member| member.incarnation() == peer.incarnation)
}

/// Whether `peer` is a current voter of every voter set of `membership`.
pub(crate) fn voter(peer: PeerIdentity, membership: &Membership) -> bool {
    member(peer, membership)
        && !membership.get_joint_config().is_empty()
        && membership
            .get_joint_config()
            .iter()
            .all(|voters| voters.contains(&peer.node_id))
}

/// A command acting as the peer's own node.
fn node_bound(actor: NodeActor, command: &CommandV2) -> Option<Relay> {
    match &command.mutation {
        Mutation::ReportInventory { .. } => {
            reports_itself(actor, command).then_some(Relay::OwnNode)
        }
        Mutation::ObserveHostnameNode { node, .. }
        | Mutation::IssueIngressProjection { node, .. }
        | Mutation::ConfirmIngressWithdrawal { node, .. }
        | Mutation::ObserveHost { node, .. }
        | Mutation::ConfirmControlSet { node, .. } => (*node == actor).then_some(Relay::OwnNode),
        Mutation::RotateNodeIdentity { node, .. } => (*node == actor).then_some(Relay::OwnNode),
        // Publishing a CA adds a trust anchor for every node.
        Mutation::PublishControlCa { node, .. } => (*node == actor).then_some(Relay::Voter),
        // The actor is the control node that terminated the target node's
        // TLS; the domain checks its control role, the target node and, for
        // activation, that the certificate issuer is the actor's CA.
        Mutation::ActivateNode { .. } | Mutation::ReplaceNodeEnrolmentKey { .. } => {
            Some(Relay::Voter)
        }
        // The actor is the control node acting as the scheduler. The target
        // may be any node; the domain checks the actor's active control role.
        Mutation::Assign { .. } | Mutation::Unassign { .. } | Mutation::SetPlacementHold { .. } => {
            Some(Relay::Voter)
        }
        // The actor is the control node acting as the ephemeral scheduler.
        // The lease may be on any node; the domain checks the actor's active
        // control role.
        Mutation::AdmitEphemeral { .. }
        | Mutation::ExpireEphemeral { .. }
        | Mutation::NoticeEphemeralPreemption { .. }
        | Mutation::CancelEphemeralPreemption { .. }
        | Mutation::FinishEphemeralPreemption { .. } => Some(Relay::Voter),
        Mutation::AssignPermanent { .. }
        | Mutation::SetPermanentProtection { .. }
        | Mutation::PermitPermanentReport { .. }
        | Mutation::FencePermanentExecution { .. }
        | Mutation::FinishServiceScaleDown { .. }
        | Mutation::ConfirmPermanentRemoval { .. } => Some(Relay::Voter),
        // The actor is the host of the lease; the domain binds the command
        // to the lease assigned to that node and incarnation.
        Mutation::ReadyEphemeral { .. }
        | Mutation::FailEphemeral { .. }
        | Mutation::DestroyEphemeral { .. }
        | Mutation::ReportPermanent { .. } => Some(Relay::OwnNode),
        Mutation::AllocateVolume { .. } => Some(Relay::Voter),
        Mutation::BeginVolumeOperation { .. }
        | Mutation::ReportVolume { .. }
        | Mutation::RefreshPermanentVolumes { .. } => Some(Relay::OwnNode),
        Mutation::GrantVolumeAttachments { work } => {
            (work.node() == actor).then_some(Relay::OwnNode)
        }
        Mutation::UpdatePermanentRun { work, .. }
        | Mutation::ReportServiceProbe { work, .. }
        | Mutation::RefreshServiceReadiness { work } => {
            (work.node() == actor).then_some(Relay::OwnNode)
        }
        _ => None,
    }
}

/// A report or confirmation that names its own actor, as the domain requires.
fn reports_itself(actor: NodeActor, command: &CommandV2) -> bool {
    match command.mutation {
        Mutation::RotateNodeIdentity { node, ref identity } => {
            node == actor && command.if_match.is_some() && identity.mesh_endpoint().is_some()
        }
        Mutation::ReportInventory {
            node_id,
            incarnation,
            ..
        } => {
            NodeActor {
                node_id,
                incarnation,
            } == actor
        }
        Mutation::IssueIngressProjection { node, .. }
        | Mutation::ConfirmIngressWithdrawal { node, .. }
        | Mutation::ObserveHost { node, .. }
        | Mutation::ConfirmControlSet { node, .. } => node == actor,
        _ => false,
    }
}

/// Internal authority is trusted by the domain without a credential, so a
/// peer may use it only where the effect stays on its own node, or to sign
/// in an account whose password a control voter verified itself.
fn internal_bound(peer: PeerIdentity, mutation: &Mutation) -> Option<Relay> {
    match mutation {
        Mutation::Initialise {
            installation_id,
            node_id,
            ..
        } => (*installation_id == peer.installation_id && *node_id == peer.node_id)
            .then_some(Relay::OwnNode),
        Mutation::SignIn { .. } => Some(Relay::Voter),
        _ => None,
    }
}

/// Mutations the domain authorizes from the actor's own credential. The
/// match lists every mutation so a new one needs a decision here.
fn credential_authorized(mutation: &Mutation) -> bool {
    match mutation {
        // Node or internal authority only.
        Mutation::Initialise { .. }
        | Mutation::RefreshHostnameProof { .. }
        | Mutation::AuthorizeHostnameServing { .. }
        | Mutation::CheckHostnameWrappingKey { .. }
        | Mutation::UpdateHostnameAcmeAccount { .. }
        | Mutation::BeginHostnameOrder { .. }
        | Mutation::UpdateHostnameOrder { .. }
        | Mutation::FinishHostnameOrder { .. }
        | Mutation::ObserveHostnameNode { .. }
        | Mutation::RefreshOperatorSetup { .. }
        | Mutation::IssueIngressProjection { .. } | Mutation::ConfirmIngressWithdrawal { .. } | Mutation::ObserveHost { .. }
        | Mutation::ConfirmControlSet { .. }
        | Mutation::AdmitProtectedExecution { .. }
        | Mutation::RenewProtectedExecution { .. }
        | Mutation::RetireProtectedExecution { .. }
        | Mutation::ReportInventory { .. }
        | Mutation::ActivateNode { .. }
        | Mutation::PublishControlCa { .. }
        | Mutation::ReplaceNodeEnrolmentKey { .. }
        | Mutation::Assign { .. }
        | Mutation::SetPlacementHold { .. }
        | Mutation::Unassign { .. }
        | Mutation::SignIn { .. }
        // Clock ticks and remote placement require leader authority.
        | Mutation::AdvanceClock { .. }
        | Mutation::RemotePlacement { .. }
        | Mutation::AdmitEphemeral { .. }
        | Mutation::ReadyEphemeral { .. }
        | Mutation::ExpireEphemeral { .. }
        | Mutation::NoticeEphemeralPreemption { .. }
        | Mutation::CancelEphemeralPreemption { .. }
        | Mutation::FinishEphemeralPreemption { .. }
        | Mutation::FailEphemeral { .. }
        | Mutation::DestroyEphemeral { .. }
        | Mutation::AssignPermanent { .. }
        | Mutation::SetPermanentProtection { .. }
        | Mutation::UpdatePermanentRun { .. }
        | Mutation::ReportServiceProbe { .. }
        | Mutation::RefreshServiceReadiness { .. }
        | Mutation::PermitPermanentReport { .. }
        | Mutation::FencePermanentExecution { .. }
        | Mutation::FinishServiceScaleDown { .. }
        | Mutation::ConfirmPermanentRemoval { .. }
        | Mutation::ReportPermanent { .. }
        | Mutation::AllocateVolume { .. }
        | Mutation::BeginVolumeOperation { .. }
        | Mutation::ReportVolume { .. }
        | Mutation::RefreshPermanentVolumes { .. }
        | Mutation::GrantVolumeAttachments { .. } => false,
        // `requirement` unwraps a relative lifetime before this match.
        Mutation::RelativeTime { .. } => false,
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
        | Mutation::SignOut
        | Mutation::SetEphemeralCeiling { .. }
        | Mutation::SetEphemeralPolicy { .. }
        | Mutation::SubmitEphemeral { .. }
        | Mutation::CancelEphemeral { .. }
        | Mutation::RenewEphemeral { .. }
        | Mutation::ReleaseEphemeral { .. }
        | Mutation::IssueLeaseKey { .. }
        | Mutation::CreatePermanent { .. }
        | Mutation::EditPermanent { .. }
        | Mutation::DeletePermanent { .. }
        | Mutation::ManagePermanent { .. }
        | Mutation::CreateVolume { .. }
        | Mutation::GrowVolume { .. }
        | Mutation::DeleteVolume { .. }
        | Mutation::ClearVolumeHold { .. }
        | Mutation::SetHostnameLimits { .. }
        | Mutation::SetSharedWebListeners { .. }
        | Mutation::ClaimHostname { .. }
        | Mutation::VerifyHostname { .. }
        | Mutation::WithdrawHostname { .. }
        | Mutation::SetIngressLimits { .. } | Mutation::SetIngressAddresses { .. } | Mutation::SetIngressDelegation { .. } | Mutation::SetIngressPermission { .. } | Mutation::PublishIngress { .. } | Mutation::WithdrawIngress { .. } | Mutation::DiscardVolumeCopy { .. } => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::raft::Member;
    use std::collections::{BTreeMap, BTreeSet};

    /// The admission table in the store README, one row per mutation kind:
    /// the rule for the member that originates it.
    fn table(kind: &str) -> Option<Relay> {
        match kind {
            "refresh_operator_setup"
            | "refresh_hostname_proof"
            | "authorize_hostname_serving"
            | "check_hostname_wrapping_key"
            | "update_hostname_acme_account"
            | "begin_hostname_order"
            | "update_hostname_order"
            | "finish_hostname_order"
            | "admit_protected_execution"
            | "renew_protected_execution"
            | "retire_protected_execution" => None,
            "initialise"
            | "report_inventory"
            | "observe_hostname_node"
            | "issue_ingress_projection"
            | "confirm_ingress_withdrawal"
            | "observe_host"
            | "rotate_node_identity"
            | "confirm_control_set" => Some(Relay::OwnNode),
            "begin_volume_operation"
            | "report_volume"
            | "grant_volume_attachments"
            | "refresh_permanent_volumes"
            | "ready_ephemeral"
            | "fail_ephemeral"
            | "destroy_ephemeral"
            | "update_permanent_run"
            | "report_service_probe"
            | "refresh_service_readiness"
            | "report_permanent" => Some(Relay::OwnNode),
            "advance_clock" | "remote_placement" => None,
            // The fixture wraps an internal sign-in.
            "relative_time" => Some(Relay::Voter),
            "allocate_volume"
            | "admit_ephemeral"
            | "expire_ephemeral"
            | "notice_ephemeral_preemption"
            | "cancel_ephemeral_preemption"
            | "finish_ephemeral_preemption"
            | "activate_node"
            | "assign"
            | "publish_control_ca"
            | "replace_node_enrolment_key"
            | "set_placement_hold"
            | "assign_permanent"
            | "set_permanent_protection"
            | "permit_permanent_report"
            | "fence_permanent_execution"
            | "finish_service_scale_down"
            | "confirm_permanent_removal"
            | "sign_in"
            | "unassign" => Some(Relay::Voter),
            "create_volume"
            | "grow_volume"
            | "delete_volume"
            | "clear_volume_hold"
            | "set_hostname_limits"
            | "set_shared_web_listeners"
            | "claim_hostname"
            | "verify_hostname"
            | "withdraw_hostname"
            | "set_ingress_limits"
            | "set_ingress_addresses"
            | "set_ingress_delegation"
            | "set_ingress_permission"
            | "publish_ingress"
            | "withdraw_ingress"
            | "discard_volume_copy"
            | "accept_setup"
            | "cancel_ephemeral"
            | "configure_node"
            | "create_join_token"
            | "create_organisation"
            | "create_organisation_member"
            | "create_permanent"
            | "create_project"
            | "create_project_key"
            | "create_project_member"
            | "delete"
            | "delete_permanent"
            | "edit_installation"
            | "edit_me"
            | "edit_node"
            | "edit_organisation"
            | "edit_organisation_member"
            | "edit_permanent"
            | "edit_project"
            | "edit_project_member"
            | "enrol_node"
            | "issue_first_owner_setup"
            | "issue_lease_key"
            | "issue_setup"
            | "manage_permanent"
            | "redeem_setup"
            | "release_ephemeral"
            | "remove_node"
            | "renew_ephemeral"
            | "revoke_join_token"
            | "set_ephemeral_ceiling"
            | "set_ephemeral_policy"
            | "set_node_defaults"
            | "sign_out"
            | "submit_ephemeral" => Some(Relay::Credential),
            _ => panic!("missing relay class for {kind}"),
        }
    }

    fn peer(node: u128, incarnation: u64) -> PeerIdentity {
        PeerIdentity {
            installation_id: Uuid::from_u128(1),
            node_id: Uuid::from_u128(node),
            incarnation,
            epoch: 1,
        }
    }

    fn actor(peer: PeerIdentity) -> NodeActor {
        NodeActor {
            node_id: peer.node_id,
            incarnation: peer.incarnation,
        }
    }

    /// Voter sets over nodes 1 to 3; every listed node is a member with
    /// incarnation 1 except node 2, which is on incarnation 2.
    fn membership(voters: &[&[u128]], learners: &[u128]) -> Membership {
        let nodes = voters
            .iter()
            .flat_map(|set| set.iter())
            .chain(learners)
            .map(|&node| {
                let id = Uuid::from_u128(node);
                let incarnation = if node == 2 { 2 } else { 1 };
                (id, Member::new(id).with_incarnation(incarnation))
            })
            .collect::<BTreeMap<_, _>>();
        let config = voters
            .iter()
            .map(|set| set.iter().map(|&node| Uuid::from_u128(node)).collect())
            .collect::<Vec<BTreeSet<_>>>();
        Membership::new(None, openraft::Membership::new(config, nodes).unwrap())
    }

    #[test]
    fn control_entries_have_explicit_relay_classes() {
        use super::super::{
            MembershipChange, MembershipEffect, MembershipIntent, MembershipStep, Revision,
        };
        use openraft::vote::RaftLeaderId as _;
        let revision = Revision {
            term: 1,
            leader: Uuid::from_u128(1),
            index: 2,
        };
        let operation_id = Uuid::from_u128(3);
        let old = membership(&[&[1]], &[]);
        let effect = |step| MembershipEffect {
            operation_id,
            intent_position: super::super::LogPosition {
                term: 1,
                leader: revision.leader,
                index: 3,
            },
            previous: revision,
            step,
            domain_effect: None,
        };
        let leader = super::super::PeerIdentity {
            installation_id: Uuid::from_u128(1),
            node_id: revision.leader,
            incarnation: 1,
            epoch: 1,
        };
        let leader_command = Box::new(super::super::LeaderCommand {
            authority: super::super::LeaderCommandAuthority {
                leader,
                term: 1,
                membership: revision,
            },
            command: crate::tests::leader_test_command(),
        });
        let entries = [
            (
                "membership_intent",
                Payload::Normal(Prepared::MembershipIntent(Box::new(MembershipIntent {
                    operation_id,
                    expected_revision: revision,
                    change: MembershipChange::Transition {
                        voters: BTreeSet::from([revision.leader]),
                        departing: BTreeMap::new(),
                    },
                }))),
                AppendRelay::LeaderOnly,
            ),
            (
                "membership_abort",
                Payload::Normal(Prepared::MembershipAbort {
                    operation_id,
                    intent_position: effect(MembershipStep::Prepare).intent_position,
                }),
                AppendRelay::LeaderOnly,
            ),
            (
                "archive_trust",
                Payload::Normal(Prepared::ArchiveTrust(Box::new(
                    super::super::TrustCheckpointArchive {
                        position: effect(MembershipStep::Prepare).intent_position,
                        signatures: BTreeMap::new(),
                    },
                ))),
                AppendRelay::LeaderOnly,
            ),
            (
                "leader_intent",
                Payload::Normal(Prepared::LeaderIntent(leader_command.clone())),
                AppendRelay::LeaderOnly,
            ),
            (
                "leader_confirmation",
                Payload::Normal(Prepared::LeaderConfirmation {
                    intent: effect(MembershipStep::Prepare).intent_position,
                    request: leader_command.clone(),
                }),
                AppendRelay::LeaderOnly,
            ),
            (
                "release_loss_retention",
                Payload::Normal(Prepared::ReleaseLossRetention(Box::new(
                    super::super::loss_retention::Release::fixture(
                        leader_command.authority,
                        crate::raft::LogId::new(
                            crate::raft::Vote::new_committed(1, revision.leader)
                                .leader_id()
                                .to_committed(),
                            3,
                        ),
                    ),
                ))),
                AppendRelay::LeaderOnly,
            ),
            (
                "membership_add_learner",
                Payload::Control(old.membership().clone(), effect(MembershipStep::AddLearner)),
                AppendRelay::LeaderOnly,
            ),
            (
                "membership_remove_learner",
                Payload::Control(
                    old.membership().clone(),
                    effect(MembershipStep::RemoveLearner),
                ),
                AppendRelay::LeaderOnly,
            ),
            (
                "membership_update_endpoints",
                Payload::Control(
                    old.membership().clone(),
                    effect(MembershipStep::UpdateEndpoints),
                ),
                AppendRelay::LeaderOnly,
            ),
            (
                "membership_retire_leaf_pin",
                Payload::Control(
                    old.membership().clone(),
                    effect(MembershipStep::RetireLeafPin),
                ),
                AppendRelay::LeaderOnly,
            ),
            (
                "membership_joint",
                Payload::Control(old.membership().clone(), effect(MembershipStep::Joint)),
                AppendRelay::LeaderOnly,
            ),
            (
                "membership_final",
                Payload::Control(old.membership().clone(), effect(MembershipStep::Final)),
                AppendRelay::LeaderOnly,
            ),
            (
                "membership_proposal",
                Payload::ControlProposal(effect(MembershipStep::Joint)),
                AppendRelay::LocalOnly,
            ),
        ];
        for (name, entry, relay) in entries {
            assert_eq!(append_relay(&entry), relay, "{name}");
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
            Mutation::ObserveHostnameNode { node, .. }
            | Mutation::IssueIngressProjection { node, .. }
            | Mutation::ConfirmIngressWithdrawal { node, .. }
            | Mutation::ObserveHost { node, .. }
            | Mutation::ConfirmControlSet { node, .. }
            | Mutation::ActivateNode { node, .. }
            | Mutation::PublishControlCa { node, .. }
            | Mutation::ReplaceNodeEnrolmentKey { node, .. }
            | Mutation::RotateNodeIdentity { node, .. }
            | Mutation::AssignPermanent { node, .. }
            | Mutation::AllocateVolume { node, .. }
            | Mutation::Assign { node, .. }
            | Mutation::SetPlacementHold { node, .. }
            | Mutation::Unassign { node, .. } => *node = other,
            Mutation::Initialise { node_id, .. } => *node_id = other.node_id,
            Mutation::UpdatePermanentRun { work, .. }
            | Mutation::ReportServiceProbe { work, .. }
            | Mutation::RefreshServiceReadiness { work }
            | Mutation::GrantVolumeAttachments { work } => work.permit.node = other,
            _ => {}
        }
        Command::V2(command)
    }

    /// The command as `origin` itself would forward it: node actors and the
    /// node-local internal kinds name its own node and incarnation.
    fn from(command: &Command, origin: PeerIdentity) -> Command {
        let Command::V2(inner) = command;
        let node = actor(origin);
        match (&inner.actor, &inner.mutation) {
            (Actor::Node(_), Mutation::ActivateNode { .. })
            | (Actor::Node(_), Mutation::ReplaceNodeEnrolmentKey { .. }) => {
                with_actor(command, Actor::Node(node))
            }
            (Actor::Node(_), _) => with_actor(&with_node(command, node), Actor::Node(node)),
            (Actor::Internal, _) => with_node(command, node),
            _ => command.clone(),
        }
    }

    fn session() -> Actor {
        Actor::Session(serde_json::from_value(serde_json::to_value([7u8; 32]).unwrap()).unwrap())
    }

    #[test]
    fn every_forwarded_mutation_has_a_rule_and_its_denials() {
        let voters = membership(&[&[1, 2]], &[3]);
        // While voters change, only a voter of both sets is a voter.
        let joint = membership(&[&[1, 2], &[2, 3]], &[]);
        let voter = peer(1, 1);
        let learner = peer(3, 1);
        let commands = fixtures();
        let kinds: BTreeSet<_> = commands.iter().map(|(kind, _)| kind.as_str()).collect();
        assert_eq!(kinds.len(), 103, "the fixture names every mutation kind");
        for (kind, command) in &commands {
            let rule = table(kind);
            // The originator's own command follows the table.
            assert_eq!(
                requirement(&from(command, voter), voter),
                rule,
                "{kind}: rule"
            );
            // The same row under a client credential: an operator session may
            // rotate a node identity, which the domain checks.
            let credential_row =
                matches!(rule, Some(Relay::Credential)) || kind == "rotate_node_identity";
            // Each sender forwards the row as its own command and under a
            // session credential. Only a voter of every voter set holds
            // anything beyond its own node.
            for (label, sender, members, own, credential) in [
                ("a voter", voter, &voters, rule.is_some(), credential_row),
                (
                    "a learner",
                    learner,
                    &voters,
                    rule == Some(Relay::OwnNode),
                    false,
                ),
                ("a removed member", peer(4, 1), &voters, false, false),
                ("a previous incarnation", peer(2, 1), &voters, false, false),
                (
                    "a leaving voter",
                    voter,
                    &joint,
                    rule == Some(Relay::OwnNode),
                    false,
                ),
                (
                    "a joining voter",
                    learner,
                    &joint,
                    rule == Some(Relay::OwnNode),
                    false,
                ),
            ] {
                assert_eq!(
                    permitted(&from(command, sender), sender, members),
                    own,
                    "{kind} from {label}"
                );
                assert_eq!(
                    permitted(
                        &with_actor(&from(command, sender), session()),
                        sender,
                        members
                    ),
                    credential,
                    "{kind} as a session from {label}"
                );
            }
            // A current member cannot act for its node's other incarnation.
            let previous = peer(2, 1);
            let current = peer(2, 2);
            let other_incarnation = from(command, previous);
            assert_eq!(
                permitted(&other_incarnation, current, &voters),
                // Neither initialise nor sign-in names an incarnation.
                matches!(rule, Some(Relay::Credential))
                    || matches!(kind.as_str(), "initialise" | "sign_in" | "relative_time"),
                "{kind} for another incarnation of its own node"
            );
            // Nor for another member's node, whether it is a voter or a
            // learner.
            for (label, sender) in [("a voter", voter), ("a learner", learner)] {
                let other = if sender == voter { peer(3, 1) } else { voter };
                assert_eq!(
                    permitted(&from(command, other), sender, &voters),
                    sender == voter
                        && (matches!(rule, Some(Relay::Credential))
                            || matches!(kind.as_str(), "sign_in" | "relative_time")),
                    "{kind} naming another member, from {label}"
                );
            }
            // Internal authority only for the node-local kinds and sign-in.
            assert_eq!(
                permitted(
                    &with_actor(&from(command, voter), Actor::Internal),
                    voter,
                    &voters
                ),
                matches!(kind.as_str(), "initialise" | "sign_in" | "relative_time"),
                "{kind} as internal"
            );
            // A member that is not a voter refuses what needs one itself.
            assert_eq!(
                requirement(&from(command, learner), learner).is_some_and(Relay::needs_voter),
                matches!(rule, Some(Relay::Credential | Relay::Voter)),
                "{kind}: needs a voter"
            );
            assert_eq!(
                requirement(&with_actor(command, session()), learner)
                    .is_some_and(Relay::needs_voter),
                credential_row,
                "{kind} as a session: needs a voter"
            );
        }
        let (_, initialise) = commands
            .iter()
            .find(|(kind, _)| kind == "initialise")
            .expect("the fixture has an initialise command");
        assert!(permitted(&from(initialise, voter), voter, &voters));
        let foreign = PeerIdentity {
            installation_id: Uuid::from_u128(9),
            ..voter
        };
        assert!(!permitted(&from(initialise, voter), foreign, &voters));
        assert!(super::voter(voter, &voters));
        for (sender, members) in [(learner, &voters), (voter, &joint), (peer(2, 1), &voters)] {
            assert!(!super::voter(sender, members), "{sender:?}");
        }
    }

    #[test]
    fn relative_lifetime_takes_the_rule_of_the_wrapped_mutation() {
        let voters = membership(&[&[1, 2]], &[3]);
        let voter = peer(1, 1);
        let learner = peer(3, 1);
        let wrap = |command: &Command| {
            let Command::V2(mut command) = command.clone();
            command.mutation = Mutation::RelativeTime {
                seconds: Some(60),
                mutation: Box::new(command.mutation),
            };
            Command::V2(command)
        };
        for (kind, command) in fixtures() {
            if kind == "relative_time" {
                continue;
            }
            for sender in [voter, learner] {
                let own = from(&command, sender);
                assert_eq!(
                    requirement(&wrap(&own), sender),
                    requirement(&own, sender),
                    "{kind} wrapped"
                );
                assert_eq!(
                    permitted(&wrap(&own), sender, &voters),
                    permitted(&own, sender, &voters),
                    "{kind} wrapped, from {sender:?}"
                );
                assert_eq!(
                    requirement(&wrap(&wrap(&own)), sender),
                    None,
                    "{kind} wrapped twice"
                );
            }
        }
    }

    #[test]
    fn only_a_voter_relays_a_non_member_report() {
        let voters = membership(&[&[1, 2]], &[3]);
        let worker = NodeActor {
            node_id: Uuid::from_u128(7),
            incarnation: 4,
        };
        for (kind, command) in fixtures() {
            let relayed = with_actor(&with_node(&command, worker), Actor::Node(worker));
            let report = matches!(
                kind.as_str(),
                "report_inventory"
                    | "issue_ingress_projection"
                    | "confirm_ingress_withdrawal"
                    | "observe_host"
                    | "confirm_control_set"
            );
            assert_eq!(
                requirement(&relayed, peer(1, 1)),
                report.then_some(Relay::Report {
                    node: worker.node_id
                }),
                "{kind} relayed for a member node"
            );
            assert_eq!(
                permitted(&relayed, peer(1, 1), &voters),
                report,
                "{kind} relayed by a voter"
            );
            assert!(
                !permitted(&relayed, peer(3, 1), &voters),
                "{kind} relayed by a learner"
            );
            // The relayed node joins, or the relay leaves, before it applies.
            let joined = membership(&[&[1, 2]], &[3, 7]);
            assert!(
                !permitted(&relayed, peer(1, 1), &joined),
                "{kind} relayed for a node that joined"
            );
            let removed = membership(&[&[2]], &[3]);
            assert!(
                !permitted(&relayed, peer(1, 1), &removed),
                "{kind} relayed by a removed voter"
            );
        }
        let (_, rotation) = fixtures()
            .into_iter()
            .find(|(kind, _)| kind == "rotate_node_identity")
            .unwrap();
        let Command::V2(mut body) = with_actor(&with_node(&rotation, worker), Actor::Node(worker));
        let Mutation::RotateNodeIdentity { identity, .. } = &mut body.mutation else {
            unreachable!()
        };
        identity.mesh_public_key = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE=".into();
        identity.endpoints = vec!["wg://192.0.2.7:51820".into()];
        body.if_match = Some(1);
        let publication = Command::V2(body.clone());
        assert!(permitted(&publication, peer(1, 1), &voters));
        assert!(!permitted(&publication, peer(3, 1), &voters));
        assert!(!permitted(
            &publication,
            peer(1, 1),
            &membership(&[&[1, 2]], &[3, 7])
        ));
        body.if_match = None;
        assert!(!permitted(&Command::V2(body), peer(1, 1), &voters));
        let report = fixtures()
            .into_iter()
            .find(|(kind, _)| kind == "report_inventory")
            .unwrap()
            .1;
        // A voter never reports for another member, learners included.
        for member in [peer(2, 2), peer(3, 1)] {
            let forged = with_actor(
                &with_node(&report, actor(member)),
                Actor::Node(actor(member)),
            );
            assert!(!permitted(&forged, peer(1, 1), &voters), "{member:?}");
            assert!(permitted(&forged, member, &voters), "{member:?} itself");
        }
        let mismatched = with_actor(
            &with_node(&report, worker),
            Actor::Node(NodeActor {
                incarnation: 5,
                ..worker
            }),
        );
        assert_eq!(requirement(&mismatched, peer(1, 1)), None);
    }
}
