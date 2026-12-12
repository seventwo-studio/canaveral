use crate::{ErrorCode, KeyAction, OrganisationRole, ProjectRole};
use serde::{Deserialize, Serialize};

/// Effective grants for the exact resource scope being evaluated. Resolve these
/// from the same snapshot used for the operation, never from client claims.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Principal {
    Anonymous,
    LeaseKey,
    RevokedSession,
    Node,
    Internal,
    Setup {
        usable: bool,
    },
    Session {
        operator: bool,
        organisation: Option<OrganisationRole>,
        project: Option<ProjectRole>,
    },
    ProjectKey {
        in_project: bool,
        project_read: bool,
        ephemeral_use: bool,
        permanent_write: bool,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    SignIn,
    RedeemSetup,
    ReadMe,
    ReadEphemeral,
    ReadPermanent,
    ReadVolume,
    WriteVolume,
    WritePermanent,
    PublishIngress,
    ConfigureIngress,
    ManagePermanent,
    UseEphemeral,
    InvokeCapability,
    ManageOrganisationEphemeral,
    ManageProjectEphemeral,
    EditMe,
    SignOut,
    ReadInstallation,
    ReadInstallationDiagnostics,
    EditInstallation,
    ReadNode,
    EditNode,
    ManageCluster,
    ListOrganisations,
    ReadOrganisation,
    CreateOrganisation,
    EditOrganisation,
    ReadOrganisationMembers,
    ManageOrganisationMembers,
    ReadSetupAudit,
    IssueSetup,
    IssueFirstOwnerSetup,
    ListProjects,
    ReadProject,
    UseProject,
    ManageProjects,
    ReadProjectMembers,
    ManageProjectMembers,
    ReadGrantCandidates,
    ReadProjectKeys,
    ManageProjectKeys,
    WatchInstallation,
    WatchOrganisation,
    WatchProject,
    Internal,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Visibility {
    /// A route without an existing tenant object, or an already-visible object.
    Visible,
    /// The target is inside a tenant scope the actor cannot discover.
    Hidden,
}

pub const OPERATOR_ORGANISATION_FIELDS: &[&str] = &[
    "id",
    "name",
    "state",
    "createdAt",
    "memberCount",
    "projectCount",
    "ownerSetup",
];

pub fn authorise(
    principal: Principal,
    action: Action,
    visibility: Visibility,
) -> Result<(), ErrorCode> {
    use Action::*;
    use Principal::*;

    if action == InvokeCapability || principal == LeaseKey {
        return if principal == LeaseKey && action == InvokeCapability {
            Ok(())
        } else {
            Err(ErrorCode::NotFound)
        };
    }

    if matches!(
        action,
        ManageCluster | ReadNode | EditNode | ConfigureIngress
    ) {
        return match principal {
            Session { operator: true, .. } => Ok(()),
            Anonymous | RevokedSession | Setup { .. } => Err(ErrorCode::Unauthenticated),
            _ => Err(ErrorCode::NotFound),
        };
    }
    if action == ReadGrantCandidates {
        return match principal {
            Session {
                organisation: Some(OrganisationRole::Owner),
                ..
            }
            | Session {
                project: Some(ProjectRole::Owner),
                ..
            } => Ok(()),
            _ => Err(ErrorCode::NotFound),
        };
    }

    if action == ReadInstallationDiagnostics {
        return if matches!(principal, Session { operator: true, .. }) {
            Ok(())
        } else {
            Err(ErrorCode::NotFound)
        };
    }

    let allowed = match (principal, action) {
        (Anonymous, SignIn)
        | (Setup { usable: true } | Session { .. }, RedeemSetup)
        | (Principal::Internal, Action::Internal) => true,
        (_, SignIn | RedeemSetup) => return Err(ErrorCode::InvalidCredentials),
        (Anonymous | RevokedSession | Setup { .. } | Node, _) => {
            return Err(ErrorCode::Unauthenticated)
        }
        (Session { operator: true, .. }, IssueFirstOwnerSetup) => true,
        (_, IssueFirstOwnerSetup) => return Err(ErrorCode::NotFound),
        (Session { .. }, ReadMe | EditMe | SignOut | ListOrganisations) => true,
        (
            Session { operator: true, .. },
            ReadInstallation | EditInstallation | ReadNode | EditNode | ReadOrganisation
            | CreateOrganisation | EditOrganisation | WatchInstallation,
        ) => true,
        (
            Session {
                organisation: Some(_),
                ..
            },
            ReadOrganisation | WatchOrganisation | ListProjects,
        ) => true,
        (
            Session {
                organisation: Some(OrganisationRole::Owner),
                ..
            },
            ManageOrganisationEphemeral
            | ReadOrganisationMembers
            | ManageOrganisationMembers
            | ReadSetupAudit
            | IssueSetup
            | ReadProject
            | ManageProjects,
        ) => true,
        (
            Session {
                project: Some(_), ..
            },
            ReadProject | WatchProject | ReadEphemeral | ReadPermanent | ReadVolume,
        ) => true,
        (
            Session {
                project: Some(ProjectRole::Owner | ProjectRole::Member),
                ..
            },
            UseProject | UseEphemeral | WritePermanent | WriteVolume | PublishIngress,
        ) => true,
        (
            Session {
                project: Some(ProjectRole::Owner),
                ..
            },
            ReadProjectMembers
            | ManageProjectMembers
            | ReadProjectKeys
            | ManageProjectKeys
            | ManageProjectEphemeral
            | ManagePermanent,
        ) => true,
        (
            ProjectKey {
                in_project: true,
                project_read: true,
                ..
            },
            ReadProject | WatchProject | ReadPermanent | ReadVolume,
        ) => true,
        (
            ProjectKey {
                in_project: true,
                ephemeral_use: true,
                ..
            },
            ReadEphemeral | UseEphemeral,
        ) => true,
        (
            ProjectKey {
                in_project: true,
                permanent_write: true,
                ..
            },
            WritePermanent | WriteVolume,
        ) => true,
        _ => false,
    };

    if allowed {
        Ok(())
    } else if visibility == Visibility::Hidden {
        Err(ErrorCode::NotFound)
    } else {
        Err(ErrorCode::Forbidden)
    }
}

impl KeyAction {
    pub fn allows(self, action: Action) -> bool {
        matches!(
            (self, action),
            (
                Self::ProjectRead,
                Action::ReadProject
                    | Action::WatchProject
                    | Action::ReadPermanent
                    | Action::ReadVolume
            ) | (
                Self::EphemeralUse,
                Action::ReadEphemeral | Action::UseEphemeral
            ) | (
                Self::PermanentWrite,
                Action::WritePermanent | Action::WriteVolume
            )
        )
    }
}
