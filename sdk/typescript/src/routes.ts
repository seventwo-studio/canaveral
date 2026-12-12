// Generated from api/openapi.yaml. Do not edit.
export const routes = {
  "issueLeaseKey": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/leases/{leaseId}/key",
    "query": []
  },
  "getCapabilities": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/leases/{leaseId}/capabilities",
    "query": []
  },
  "invokeCapability": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/leases/{leaseId}/capabilities/{capabilityOperation}",
    "query": []
  },
  "streamCapabilities": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/leases/{leaseId}/capability-stream",
    "query": []
  },
  "listVolumes": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}/volumes",
    "query": [
      "cursor",
      "limit"
    ]
  },
  "getVolume": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}/volumes/{resourceId}",
    "query": []
  },
  "createVolume": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/projects/{projectId}/volumes/{resourceId}",
    "query": []
  },
  "growVolume": {
    "method": "PATCH",
    "path": "/organisations/{organisationId}/projects/{projectId}/volumes/{resourceId}",
    "query": []
  },
  "deleteVolume": {
    "method": "DELETE",
    "path": "/organisations/{organisationId}/projects/{projectId}/volumes/{resourceId}",
    "query": []
  },
  "getVolumeRecovery": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}/volumes/{resourceId}/recovery",
    "query": []
  },
  "clearVolumeHold": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/projects/{projectId}/volumes/{resourceId}/clear-hold",
    "query": []
  },
  "discardVolumeCopy": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/projects/{projectId}/volumes/{resourceId}/discard-copy",
    "query": []
  },
  "listVms": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}/vms",
    "query": [
      "cursor",
      "limit"
    ]
  },
  "getVm": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}/vms/{resourceId}",
    "query": []
  },
  "createVm": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/projects/{projectId}/vms/{resourceId}",
    "query": []
  },
  "editVm": {
    "method": "PATCH",
    "path": "/organisations/{organisationId}/projects/{projectId}/vms/{resourceId}",
    "query": []
  },
  "deleteVm": {
    "method": "DELETE",
    "path": "/organisations/{organisationId}/projects/{projectId}/vms/{resourceId}",
    "query": []
  },
  "manageVm": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/projects/{projectId}/vms/{resourceId}/management",
    "query": []
  },
  "listServices": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}/services",
    "query": [
      "cursor",
      "limit"
    ]
  },
  "getService": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}/services/{resourceId}",
    "query": []
  },
  "createService": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/projects/{projectId}/services/{resourceId}",
    "query": []
  },
  "editService": {
    "method": "PATCH",
    "path": "/organisations/{organisationId}/projects/{projectId}/services/{resourceId}",
    "query": []
  },
  "deleteService": {
    "method": "DELETE",
    "path": "/organisations/{organisationId}/projects/{projectId}/services/{resourceId}",
    "query": []
  },
  "manageService": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/projects/{projectId}/services/{resourceId}/management",
    "query": []
  },
  "listRoutes": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}/routes",
    "query": [
      "cursor",
      "limit"
    ]
  },
  "getRoute": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}/routes/{resourceId}",
    "query": []
  },
  "createRoute": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/projects/{projectId}/routes/{resourceId}",
    "query": []
  },
  "editRoute": {
    "method": "PATCH",
    "path": "/organisations/{organisationId}/projects/{projectId}/routes/{resourceId}",
    "query": []
  },
  "deleteRoute": {
    "method": "DELETE",
    "path": "/organisations/{organisationId}/projects/{projectId}/routes/{resourceId}",
    "query": []
  },
  "manageRoute": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/projects/{projectId}/routes/{resourceId}/management",
    "query": []
  },
  "listEphemeral": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests",
    "query": [
      "cursor",
      "limit"
    ]
  },
  "getEphemeral": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}",
    "query": []
  },
  "submitEphemeral": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}",
    "query": []
  },
  "cancelEphemeral": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/cancel",
    "query": []
  },
  "renewEphemeral": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/renew",
    "query": []
  },
  "releaseEphemeral": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/release",
    "query": []
  },
  "explainEphemeral": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/placement",
    "query": []
  },
  "getOrganisationEphemeralPolicy": {
    "method": "GET",
    "path": "/organisations/{organisationId}/ephemeral-policy",
    "query": []
  },
  "setOrganisationEphemeralPolicy": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/ephemeral-policy",
    "query": []
  },
  "getProjectEphemeralPolicy": {
    "method": "GET",
    "path": "/organisations/{organisationId}/projects/{projectId}/ephemeral-policy",
    "query": []
  },
  "setProjectEphemeralPolicy": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/projects/{projectId}/ephemeral-policy",
    "query": []
  },
  "getOrganisationEphemeralCeiling": {
    "method": "GET",
    "path": "/organisations/{organisationId}/ephemeral-ceiling",
    "query": []
  },
  "setOrganisationEphemeralCeiling": {
    "method": "PUT",
    "path": "/organisations/{organisationId}/ephemeral-ceiling",
    "query": []
  },
  "getEphemeralQueue": {
    "method": "GET",
    "path": "/ephemeral-queue",
    "query": []
  },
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
  "getControlSet": {
    "method": "GET",
    "path": "/installation/control-set",
    "query": []
  },
  "manageControlMembership": {
    "method": "PUT",
    "path": "/installation/control-membership",
    "query": []
  },
  "explainPlacement": {
    "method": "GET",
    "path": "/placement",
    "query": [
      "architecture",
      "role",
      "bucket",
      "cpuMillicores",
      "memoryBytes",
      "diskBytes",
      "gpuMemoryBytes",
      "organisationId",
      "workloadKind",
      "preemptible",
      "failover",
      "requiredNode",
      "excludedNodes"
    ]
  },
  "listNodes": {
    "method": "GET",
    "path": "/nodes",
    "query": [
      "cursor",
      "limit"
    ]
  },
  "getNodeUsage": {
    "method": "GET",
    "path": "/nodes/{nodeId}/usage",
    "query": []
  },
  "getJoinMaterial": {
    "method": "GET",
    "path": "/installation/join-material",
    "query": []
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
  "removeNode": {
    "method": "DELETE",
    "path": "/nodes/{nodeId}",
    "query": [
      "force"
    ]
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
  },
  "getNodeDefaults": {
    "method": "GET",
    "path": "/installation/node-defaults",
    "query": []
  },
  "setNodeDefaults": {
    "method": "PATCH",
    "path": "/installation/node-defaults",
    "query": []
  },
  "rotateNodeIdentity": {
    "method": "PATCH",
    "path": "/nodes/{nodeId}/identity",
    "query": []
  },
  "listJoinTokens": {
    "method": "GET",
    "path": "/join-tokens",
    "query": [
      "cursor",
      "limit"
    ]
  },
  "createJoinToken": {
    "method": "PUT",
    "path": "/join-tokens/{joinTokenId}",
    "query": []
  },
  "revokeJoinToken": {
    "method": "DELETE",
    "path": "/join-tokens/{joinTokenId}",
    "query": []
  }
} as const;
