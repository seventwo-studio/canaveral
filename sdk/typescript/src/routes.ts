// Generated from api/openapi.yaml. Do not edit.
export const routes = {
  "getInstallation": {
    "method": "GET",
    "path": "/installation"
  },
  "editInstallation": {
    "method": "PATCH",
    "path": "/installation"
  },
  "getInstallationDiagnostics": {
    "method": "GET",
    "path": "/installation/diagnostics"
  },
  "listNodes": {
    "method": "GET",
    "path": "/nodes"
  },
  "getNode": {
    "method": "GET",
    "path": "/nodes/{nodeId}"
  },
  "editNode": {
    "method": "PATCH",
    "path": "/nodes/{nodeId}"
  },
  "listOrganisations": {
    "method": "GET",
    "path": "/organisations"
  },
  "getOrganisation": {
    "method": "GET",
    "path": "/organisations/{organisationId}"
  },
  "createOrganisation": {
    "method": "PUT",
    "path": "/organisations/{organisationId}"
  },
  "editOrganisation": {
    "method": "PATCH",
    "path": "/organisations/{organisationId}"
  },
  "listOrganisationMembers": {
    "method": "GET",
    "path": "/organisations/{organisationId}/members"
  },
  "getOrganisationMember": {
    "method": "GET",
    "path": "/organisations/{organisationId}/members/{organisationMemberId}"
  },
  "createOrganisationMember": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/members/{organisationMemberId}"
  },
  "editOrganisationMember": {
    "method": "PATCH",
    "path": "/organisations/{organisationId}/members/{organisationMemberId}"
  },
  "deleteOrganisationMember": {
    "method": "DELETE",
    "path": "/organisations/{organisationId}/members/{organisationMemberId}"
  },
  "listSetupAudit": {
    "method": "GET",
    "path": "/organisations/{organisationId}/setup-credentials"
  },
  "getSetupAudit": {
    "method": "GET",
    "path": "/organisations/{organisationId}/setup-credentials/{setupId}"
  },
  "issueSetupCredential": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/setup-credentials/{setupId}"
  },
  "listProjects": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects"
  },
  "getProject": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}"
  },
  "createProject": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/projects/{projectId}"
  },
  "editProject": {
    "method": "PATCH",
    "path": "/organisations/{organisationId}/projects/{projectId}"
  },
  "deleteProject": {
    "method": "DELETE",
    "path": "/organisations/{organisationId}/projects/{projectId}"
  },
  "listProjectMembers": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}/members"
  },
  "getProjectMember": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}/members/{projectMemberId}"
  },
  "createProjectMember": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/projects/{projectId}/members/{projectMemberId}"
  },
  "editProjectMember": {
    "method": "PATCH",
    "path": "/organisations/{organisationId}/projects/{projectId}/members/{projectMemberId}"
  },
  "deleteProjectMember": {
    "method": "DELETE",
    "path": "/organisations/{organisationId}/projects/{projectId}/members/{projectMemberId}"
  },
  "listProjectKeys": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}/keys"
  },
  "getProjectKey": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}/keys/{keyId}"
  },
  "createProjectKey": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/projects/{projectId}/keys/{keyId}"
  },
  "deleteProjectKey": {
    "method": "DELETE",
    "path": "/organisations/{organisationId}/projects/{projectId}/keys/{keyId}"
  },
  "getMe": {
    "method": "GET",
    "path": "/me"
  },
  "editMe": {
    "method": "PATCH",
    "path": "/me"
  },
  "redeemSetup": {
    "method": "PUT",
    "path": "/auth/setup"
  },
  "signIn": {
    "method": "PUT",
    "path": "/auth/sessions/{sessionId}"
  },
  "signOut": {
    "method": "DELETE",
    "path": "/auth/sessions/current"
  },
  "watchResources": {
    "method": "GET",
    "path": "/watch"
  }
} as const;
