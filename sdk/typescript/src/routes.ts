// Generated from api/openapi.yaml. Do not edit.
export const routes = {
  "getInstallation": {
    "method": "GET",
    "path": "/installation",
    "query": []
  },
  "editInstallation": {
    "method": "PATCH",
    "path": "/installation",
    "query": []
  },
  "getInstallationDiagnostics": {
    "method": "GET",
    "path": "/installation/diagnostics",
    "query": []
  },
  "listNodes": {
    "method": "GET",
    "path": "/nodes",
    "query": [
      "cursor",
      "limit"
    ]
  },
  "getNode": {
    "method": "GET",
    "path": "/nodes/{nodeId}",
    "query": []
  },
  "editNode": {
    "method": "PATCH",
    "path": "/nodes/{nodeId}",
    "query": []
  },
  "listOrganisations": {
    "method": "GET",
    "path": "/organisations",
    "query": [
      "cursor",
      "limit"
    ]
  },
  "getOrganisation": {
    "method": "GET",
    "path": "/organisations/{organisationId}",
    "query": []
  },
  "createOrganisation": {
    "method": "PUT",
    "path": "/organisations/{organisationId}",
    "query": []
  },
  "editOrganisation": {
    "method": "PATCH",
    "path": "/organisations/{organisationId}",
    "query": []
  },
  "listOrganisationMembers": {
    "method": "GET",
    "path": "/organisations/{organisationId}/members",
    "query": [
      "cursor",
      "limit"
    ]
  },
  "getOrganisationMember": {
    "method": "GET",
    "path": "/organisations/{organisationId}/members/{organisationMemberId}",
    "query": []
  },
  "createOrganisationMember": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/members/{organisationMemberId}",
    "query": []
  },
  "editOrganisationMember": {
    "method": "PATCH",
    "path": "/organisations/{organisationId}/members/{organisationMemberId}",
    "query": []
  },
  "deleteOrganisationMember": {
    "method": "DELETE",
    "path": "/organisations/{organisationId}/members/{organisationMemberId}",
    "query": []
  },
  "listSetupAudit": {
    "method": "GET",
    "path": "/organisations/{organisationId}/setup-credentials",
    "query": [
      "cursor",
      "limit"
    ]
  },
  "getSetupAudit": {
    "method": "GET",
    "path": "/organisations/{organisationId}/setup-credentials/{setupId}",
    "query": []
  },
  "issueSetupCredential": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/setup-credentials/{setupId}",
    "query": []
  },
  "issueFirstOwnerSetup": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/first-owner-setup",
    "query": []
  },
  "listProjects": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects",
    "query": [
      "cursor",
      "limit"
    ]
  },
  "getProject": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}",
    "query": []
  },
  "createProject": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/projects/{projectId}",
    "query": []
  },
  "editProject": {
    "method": "PATCH",
    "path": "/organisations/{organisationId}/projects/{projectId}",
    "query": []
  },
  "deleteProject": {
    "method": "DELETE",
    "path": "/organisations/{organisationId}/projects/{projectId}",
    "query": []
  },
  "listProjectMembers": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}/members",
    "query": [
      "cursor",
      "limit"
    ]
  },
  "getProjectMember": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}/members/{projectMemberId}",
    "query": []
  },
  "createProjectMember": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/projects/{projectId}/members/{projectMemberId}",
    "query": []
  },
  "editProjectMember": {
    "method": "PATCH",
    "path": "/organisations/{organisationId}/projects/{projectId}/members/{projectMemberId}",
    "query": []
  },
  "deleteProjectMember": {
    "method": "DELETE",
    "path": "/organisations/{organisationId}/projects/{projectId}/members/{projectMemberId}",
    "query": []
  },
  "listProjectKeys": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}/keys",
    "query": [
      "cursor",
      "limit"
    ]
  },
  "getProjectKey": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}/keys/{keyId}",
    "query": []
  },
  "createProjectKey": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/projects/{projectId}/keys/{keyId}",
    "query": []
  },
  "deleteProjectKey": {
    "method": "DELETE",
    "path": "/organisations/{organisationId}/projects/{projectId}/keys/{keyId}",
    "query": []
  },
  "listGrantCandidates": {
    "method": "GET",
    "path": "/projects/{projectId}/grant-candidates",
    "query": [
      "organisationId",
      "cursor",
      "limit"
    ]
  },
  "getMe": {
    "method": "GET",
    "path": "/me",
    "query": []
  },
  "editMe": {
    "method": "PATCH",
    "path": "/me",
    "query": []
  },
  "redeemSetup": {
    "method": "PUT",
    "path": "/auth/setup",
    "query": []
  },
  "signIn": {
    "method": "PUT",
    "path": "/auth/sessions/{sessionId}",
    "query": []
  },
  "signOut": {
    "method": "DELETE",
    "path": "/auth/sessions/current",
    "query": []
  },
  "watchResources": {
    "method": "GET",
    "path": "/watch",
    "query": [
      "scope",
      "organisationId",
      "projectId",
      "cursor"
    ]
  }
} as const;
