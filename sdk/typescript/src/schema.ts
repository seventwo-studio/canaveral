// Generated from api/openapi.yaml by openapi-typescript. Do not edit.
export interface paths {
    "/installation": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /** Read installation settings */
        get: operations["getInstallation"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        /** Rename the installation */
        patch: operations["editInstallation"];
        trace?: never;
    };
    "/installation/diagnostics": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /** Read diagnostics from the answering control node */
        get: operations["getInstallationDiagnostics"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/installation/control-set": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /**
         * Read the committed control set and member confirmations
         * @description A linearizable read. Members whose last persisted confirmation differs from the current set are listed with the last position and voter sets they confirmed.
         */
        get: operations["getControlSet"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/placement": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /**
         * Explain placement for an operator-supplied request
         * @description Returns a decision for each node in UUID order and the selected node, if any. This read does not reserve anything or return assignment data.
         */
        get: operations["explainPlacement"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/nodes": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /**
         * List nodes
         * @description Each active control node with a published CA carries one entry in the cluster trust bundle.
         */
        get: operations["listNodes"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/nodes/{nodeId}/usage": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                nodeId: components["parameters"]["nodeId"];
            };
            cookie?: never;
        };
        /** Read aggregate node budget usage */
        get: operations["getNodeUsage"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/installation/join-material": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /** Read public join string material */
        get: operations["getJoinMaterial"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/nodes/{nodeId}": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                nodeId: components["parameters"]["nodeId"];
            };
            cookie?: never;
        };
        /** Read a node */
        get: operations["getNode"];
        put?: never;
        post?: never;
        /** Remove a node from the installation */
        delete: operations["removeNode"];
        options?: never;
        head?: never;
        /** Edit a node’s name, roles or budgets */
        patch: operations["editNode"];
        trace?: never;
    };
    "/organisations": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /** List visible organisations */
        get: operations["listOrganisations"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
            };
            cookie?: never;
        };
        /** Read organisation metadata */
        get: operations["getOrganisation"];
        /** Create an organisation and provision its first owner */
        put: operations["createOrganisation"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        /** Disable or re-enable an organisation */
        patch: operations["editOrganisation"];
        trace?: never;
    };
    "/organisations/{organisationId}/members": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
            };
            cookie?: never;
        };
        /** List organisation members */
        get: operations["listOrganisationMembers"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/members/{organisationMemberId}": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                organisationMemberId: components["parameters"]["organisationMemberId"];
            };
            cookie?: never;
        };
        /** Read an organisation member */
        get: operations["getOrganisationMember"];
        /** Provision an organisation member with a setup credential */
        put: operations["createOrganisationMember"];
        post?: never;
        /** Remove an organisation member */
        delete: operations["deleteOrganisationMember"];
        options?: never;
        head?: never;
        /** Change an organisation member role */
        patch: operations["editOrganisationMember"];
        trace?: never;
    };
    "/organisations/{organisationId}/setup-credentials": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
            };
            cookie?: never;
        };
        /** List setup credential audit records */
        get: operations["listSetupAudit"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/setup-credentials/{setupId}": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                setupId: components["parameters"]["setupId"];
            };
            cookie?: never;
        };
        /** Read a setup credential audit record */
        get: operations["getSetupAudit"];
        /**
         * Replace a pending member setup credential
         * @description Replaces any unredeemed credential for the member.
         */
        put: operations["issueSetupCredential"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/first-owner-setup": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
            };
            cookie?: never;
        };
        get?: never;
        /**
         * Replace the pending first owner's setup credential
         * @description The operator supplies a fresh credential, replacing any unredeemed credential for the pending first owner. Once setup is complete, a new operation returns 409 with code first_owner_setup_complete.
         */
        put: operations["issueFirstOwnerSetup"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
            };
            cookie?: never;
        };
        /** List visible projects in an organisation */
        get: operations["listProjects"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["parameters"]["projectId"];
            };
            cookie?: never;
        };
        /** Read a project */
        get: operations["getProject"];
        /** Create a project with the caller as first owner */
        put: operations["createProject"];
        post?: never;
        /** Delete an empty project */
        delete: operations["deleteProject"];
        options?: never;
        head?: never;
        /** Rename a project */
        patch: operations["editProject"];
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/members": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["parameters"]["projectId"];
            };
            cookie?: never;
        };
        /** List project members */
        get: operations["listProjectMembers"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/members/{projectMemberId}": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["parameters"]["projectId"];
                projectMemberId: components["parameters"]["projectMemberId"];
            };
            cookie?: never;
        };
        /** Read a project member */
        get: operations["getProjectMember"];
        /** Grant project access to an organisation member */
        put: operations["createProjectMember"];
        post?: never;
        /** Remove a project membership */
        delete: operations["deleteProjectMember"];
        options?: never;
        head?: never;
        /** Change a project member role */
        patch: operations["editProjectMember"];
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/keys": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["parameters"]["projectId"];
            };
            cookie?: never;
        };
        /** List project key metadata */
        get: operations["listProjectKeys"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/keys/{keyId}": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["parameters"]["projectId"];
                keyId: components["parameters"]["keyId"];
            };
            cookie?: never;
        };
        /** Read project key metadata */
        get: operations["getProjectKey"];
        /** Register a project key verifier */
        put: operations["createProjectKey"];
        post?: never;
        /** Revoke a project key */
        delete: operations["deleteProjectKey"];
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/projects/{projectId}/grant-candidates": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                projectId: components["parameters"]["projectId"];
            };
            cookie?: never;
        };
        /**
         * List organisation memberships eligible for a project grant
         * @description Requires grant management on the project or ownership of its organisation. Project IDs are unique within an organisation, so organisationId is required. Results contain only active memberships, ordered by membership ID. Missing projects, foreign projects and callers without access have the same 404 body.
         */
        get: operations["listGrantCandidates"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/me": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /** Read the signed-in account and its organisation memberships */
        get: operations["getMe"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        /**
         * Change the signed-in display name
         * @description An actual rename refreshes all the account's member rows atomically. If more than 4,096 rows would change, returns membership_fanout_exceeded.
         */
        patch: operations["editMe"];
        trace?: never;
    };
    "/auth/setup": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        /**
         * Redeem an unexpired setup credential
         * @description New accounts supply a display name and password. Signed-in accounts submit only the token to accept an organisation invitation. Bootstrap requires a new account. Used, expired and unknown tokens have the same error. A request exceeding the per-source setup limit gets 429 with rate_limited and Retry-After in seconds.
         */
        put: operations["redeemSetup"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/auth/sessions/{sessionId}": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                sessionId: components["parameters"]["sessionId"];
            };
            cookie?: never;
        };
        get?: never;
        /**
         * Sign in using an account ID and password
         * @description Failed verifications are limited per account and source prefix. Distributed failures trigger account-wide pacing. After a lost response, use a fresh session ID and operation ID to sign in again.
         */
        put: operations["signIn"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/auth/sessions/current": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        put?: never;
        post?: never;
        /** Revoke the current session */
        delete: operations["signOut"];
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/watch": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /**
         * Watch resources over WebSocket
         * @description Upgrade with subprotocol canaveral.watch.v1. Origin must match the configured origin when present and is required for browser cookie authentication.
         *
         *     Use scope=installation with no IDs, scope=organisation with organisationId, or scope=project with both IDs. A cursor resumes after the point it represents. With no cursor the server starts at the current checkpoint.
         *
         *     The server sends only UTF-8 JSON text messages matching WatchMessage in components. The client sends no application frames. The server sends a ping every 30 seconds by default and closes streams that miss two pongs. A checkpoint may follow an empty batch.
         *
         *     A well-formed upgrade that offers canaveral.watch.v1 and passes the Origin, Host and connection limit checks receives 101. If the server refuses access or cannot serve the stream, it sends exactly one problem frame and then closes:
         *     - 4401 (unauthenticated) when there is no valid session or credential.
         *     - 4403 (forbidden) when access is denied or lost. The problem frame body is byte-identical for a missing and a foreign scope.
         *     - 4409 (cursor_expired) when the cursor expires. This is the only watch cursor expiry signal. Relist and resume from the first page's watchCursor.
         *     - 1013 (unavailable) when the store is unavailable. Retry with backoff.
         *
         *     Problem frames never reset client backoff. Invalid upgrades and requests that fail the handshake checks receive a plain HTTP response. Before upgrade, exceeding the per-principal, total stream or pending authentication limit returns 429 with rate_limited and Retry-After in seconds. At the connection limit a plaintext listener attempts a rate-limited 429 response. TLS listeners and plaintext listeners with an exhausted refusal budget close excess connections without a response. A connection with incomplete headers at the header deadline is closed without a response. No event contains a credential.
         */
        get: operations["watchResources"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/installation/node-defaults": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /** Read defaults for joining nodes */
        get: operations["getNodeDefaults"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        /** Set the defaults applied to joining nodes */
        patch: operations["setNodeDefaults"];
        trace?: never;
    };
    "/nodes/{nodeId}/identity": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                nodeId: components["parameters"]["nodeId"];
            };
            cookie?: never;
        };
        get?: never;
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        /** Replace a node’s public identity material */
        patch: operations["rotateNodeIdentity"];
        trace?: never;
    };
    "/join-tokens": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /** List join token metadata */
        get: operations["listJoinTokens"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/join-tokens/{joinTokenId}": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                joinTokenId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        get?: never;
        /** Create a join token */
        put: operations["createJoinToken"];
        post?: never;
        /** Revoke a join token */
        delete: operations["revokeJoinToken"];
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
}
export type webhooks = Record<string, never>;
export interface components {
    schemas: {
        ResourceAmounts: {
            cpuMillicores: number;
            memoryBytes: number;
            diskBytes: number;
            gpuMemoryBytes: number;
        };
        /** @enum {string} */
        HostRoleV1: "vm" | "container" | "mobile-device" | "browser" | "model" | "volume" | "bucket" | "database" | "share" | "ingress" | "relay";
        NodeRoles: {
            control: boolean;
            host: components["schemas"]["HostRoleV1"][];
        };
        NodeUsage: {
            ledgerRevision: components["schemas"]["Version"];
            permanent: components["schemas"]["BucketUsage"];
            ephemeral: components["schemas"]["BucketUsage"];
            headroom: components["schemas"]["ResourceAmounts"];
        };
        BucketUsage: {
            configured: components["schemas"]["ResourceAmounts"];
            reserved: components["schemas"]["ResourceAmounts"];
            /** @description Configured budget less charged reservations, clamped to zero in each dimension. */
            free: components["schemas"]["ResourceAmounts"];
        };
        JoinMaterial: {
            installationId: components["schemas"]["Id"];
            endpoints: string[];
            authorities: components["schemas"]["PublicControlCa"][];
        };
        NodeBudgets: {
            permanent: components["schemas"]["ResourceAmounts"];
            ephemeral: components["schemas"]["ResourceAmounts"];
            headroom: components["schemas"]["ResourceAmounts"];
            failoverReserve?: components["schemas"]["ResourceAmounts"] | null;
        };
        PublicNodeIdentity: {
            /** @description The enrolled TLS subject public key in standard base64-encoded DER. */
            readonly enrolmentPublicKey?: string;
            certificateFingerprint: string | null;
            readonly certificateIssuer?: components["schemas"]["ControlCaIssuer"] | null;
            /** @description Empty for a bootstrap node before identity is provisioned. */
            meshPublicKey: string;
            endpoints: string[];
            revision: number;
        };
        ControlCaIssuer: {
            nodeId: components["schemas"]["Id"];
            caFingerprint: components["schemas"]["CaFingerprint"];
        };
        /** @description Lowercase hexadecimal SHA-256 of the certificate DER. */
        CaFingerprint: string;
        PublicControlCa: {
            fingerprint: components["schemas"]["CaFingerprint"];
            /** @description A public X.509 CA certificate in standard base64-encoded DER. */
            certificate: string;
        };
        NodeIdentityPatch: {
            meshPublicKey: string;
            endpoints: string[];
        };
        /** @enum {string} */
        NodeState: "joining" | "active" | "removed";
        ControlSetConfirmation: {
            epoch: components["schemas"]["Version"];
            term: number;
            index: number;
            leader: components["schemas"]["Id"];
            voterSets: components["schemas"]["Id"][][];
        };
        ControlSetReport: {
            current: components["schemas"]["ControlSetConfirmation"];
            awaitingConfirmation: {
                nodeId: components["schemas"]["Id"];
                lastConfirmed: components["schemas"]["ControlSetConfirmation"] | null;
            }[];
            pending: null | {
                operationId: components["schemas"]["Id"];
                intentPosition: components["schemas"]["ControlLogPosition"];
                expectedRevision: components["schemas"]["ControlLogPosition"];
                jointRevision: components["schemas"]["ControlLogPosition"] | null;
                /** @enum {unknown} */
                kind: "add_learner" | "remove_learner" | "transition_voters";
                nodes: components["schemas"]["Id"][];
            };
        };
        ControlLogPosition: {
            term: number;
            index: number;
            leader: components["schemas"]["Id"];
        };
        NodeCluster: {
            state: components["schemas"]["NodeState"];
            incarnation: components["schemas"]["Version"];
            roles: components["schemas"]["NodeRoles"];
            budgets: components["schemas"]["NodeBudgets"];
            identity: components["schemas"]["PublicNodeIdentity"];
            /** @description This node's trust-bundle entry. Null until published and after removal or loss of the control role. */
            readonly controlCa: components["schemas"]["PublicControlCa"] | null;
            readonly controlSetConfirmation?: components["schemas"]["ControlSetConfirmation"];
            joinedAt: components["schemas"]["Timestamp"];
            updatedAt: components["schemas"]["Timestamp"];
            ledgerRevision: components["schemas"]["Version"];
            overCommitted: boolean;
            placement: {
                fenced: boolean;
                draining: boolean;
            };
            /**
             * @description Maximum number of simultaneous reservations on this node.
             * @constant
             */
            readonly reservationLimit: 1024;
            tenancy: components["schemas"]["NodeTenancy"];
        };
        NodeTenancy: {
            /** @constant */
            kind: "shared";
        } | {
            /** @constant */
            kind: "dedicated";
            organisationId: components["schemas"]["Id"];
        };
        NodePatch: {
            name?: components["schemas"]["Name"];
            roles?: components["schemas"]["NodeRoles"];
            budgets?: components["schemas"]["NodeBudgets"];
            tenancy?: components["schemas"]["NodeTenancy"];
        };
        NodeDefaults: {
            roles: components["schemas"]["NodeRoles"];
            budgets: components["schemas"]["NodeBudgets"];
            version: components["schemas"]["Version"];
        };
        NodeDefaultsPatch: {
            roles: components["schemas"]["NodeRoles"];
            budgets: components["schemas"]["NodeBudgets"];
        };
        /** @enum {string} */
        JoinTokenState: "available" | "used" | "expired" | "revoked";
        JoinToken: {
            id: components["schemas"]["Id"];
            name: components["schemas"]["Name"] | null;
            roles: components["schemas"]["NodeRoles"] | null;
            state: components["schemas"]["JoinTokenState"];
            usedBy: components["schemas"]["Id"] | null;
            createdAt: components["schemas"]["Timestamp"];
            expiresAt: components["schemas"]["Timestamp"];
            version: components["schemas"]["Version"];
        };
        JoinTokenPut: {
            /** @description Generate 32 CSPRNG bytes and encode as canonical unpadded base64url. */
            token: string;
            /** @default 900 */
            ttlSeconds?: number;
            name?: components["schemas"]["Name"] | null;
            roles?: components["schemas"]["NodeRoles"] | null;
        };
        JoinTokenPage: {
            items: components["schemas"]["JoinToken"][];
            nextCursor: components["schemas"]["Cursor"] | null;
            watchCursor: null;
        };
        /** Format: uuid */
        Id: string;
        /** @description UTC Unix seconds. */
        Timestamp: number;
        Version: number;
        Name: string;
        /** @description Opaque cursor scoped to the authenticated principal, view and installation. */
        Cursor: string;
        /** @enum {string} */
        ErrorCode: "invalid_request" | "unauthenticated" | "invalid_credentials" | "forbidden" | "origin_rejected" | "not_found" | "method_not_allowed" | "request_timeout" | "operation_conflict" | "already_exists" | "first_owner_setup_complete" | "parent_not_empty" | "membership_fanout_exceeded" | "last_owner" | "cursor_expired" | "version_conflict" | "payload_too_large" | "unsupported_media_type" | "upgrade_required" | "precondition_required" | "receipt_quota_exceeded" | "rate_limited" | "certificate_change_forbidden" | "node_identity_in_use" | "untrusted_certificate_issuer" | "role_has_reservations" | "assignment_already_reserved" | "reservation_limit_exceeded" | "stale_incarnation" | "last_control_node" | "node_has_reservations" | "node_not_active" | "no_eligible_node" | "node_affinity_mismatch" | "node_excluded" | "node_fenced" | "node_draining" | "node_over_committed" | "node_tenancy_mismatch" | "platform_mismatch" | "macos_guest_limit" | "preemption_required" | "no_role" | "architecture_mismatch" | "insufficient_cpu" | "insufficient_memory" | "insufficient_disk" | "insufficient_gpu_memory" | "insufficient_failover_reserve" | "budget_cpu_exceeded" | "budget_memory_exceeded" | "budget_disk_exceeded" | "budget_gpu_memory_exceeded" | "invalid_failover_reserve" | "internal" | "unavailable" | "enrolment_unavailable";
        /** @description Internal refusal when an issuing control node or CA fingerprint does not match the trust bundle. */
        EnrolmentProblem: components["schemas"]["Problem"] & {
            /** @constant */
            status?: 409;
            /** @constant */
            code?: "untrusted_certificate_issuer";
        };
        PlacementNode: {
            nodeId: components["schemas"]["Id"];
            incarnation: components["schemas"]["Version"];
        };
        PlacementDecision: {
            /** @constant */
            kind: "place";
            node: components["schemas"]["PlacementNode"];
            expectedRevision: components["schemas"]["Version"];
            resources: components["schemas"]["ResourceAmounts"];
            borrowed: components["schemas"]["ResourceAmounts"];
        } | {
            /** @constant */
            kind: "blocked";
            /** @description Minimum resource shortfall that preemptible reservations could free. The scheduler has not selected or stopped any workloads. */
            preemption?: components["schemas"]["ResourceAmounts"];
            /** @enum {unknown} */
            reason: "node_not_active" | "no_eligible_node" | "node_affinity_mismatch" | "node_excluded" | "node_fenced" | "node_draining" | "node_over_committed" | "node_tenancy_mismatch" | "platform_mismatch" | "macos_guest_limit" | "preemption_required" | "no_role" | "architecture_mismatch" | "insufficient_cpu" | "insufficient_memory" | "insufficient_disk" | "insufficient_gpu_memory" | "insufficient_failover_reserve" | "assignment_already_reserved" | "reservation_limit_exceeded";
        };
        PlacementExplanation: {
            decision: components["schemas"]["PlacementDecision"];
            nodes: {
                node: components["schemas"]["PlacementNode"];
                decision: components["schemas"]["PlacementDecision"];
            }[];
        };
        /** @description Internal scheduler admission refusal. This schema is not returned by public routes. */
        PlacementProblem: components["schemas"]["Problem"] & {
            /** @constant */
            status?: 409;
            /** @enum {unknown} */
            code?: "node_not_active" | "no_eligible_node" | "node_affinity_mismatch" | "node_excluded" | "node_fenced" | "node_draining" | "node_over_committed" | "node_tenancy_mismatch" | "platform_mismatch" | "macos_guest_limit" | "preemption_required" | "no_role" | "architecture_mismatch" | "insufficient_cpu" | "insufficient_memory" | "insufficient_disk" | "insufficient_gpu_memory" | "insufficient_failover_reserve" | "assignment_already_reserved" | "reservation_limit_exceeded";
        };
        Problem: {
            /** Format: uri */
            type: string;
            title: string;
            status: number;
            code: components["schemas"]["ErrorCode"];
            /** @description JSON Pointer to the invalid field when supplied. */
            field?: string;
        };
        ProjectScope: {
            organisationId: components["schemas"]["Id"];
            projectId: components["schemas"]["Id"];
        };
        /** @enum {string} */
        OrganisationRole: "owner" | "member";
        /** @enum {string} */
        ProjectRole: "owner" | "member" | "viewer";
        /** @enum {string} */
        OrganisationState: "active" | "disabled";
        /**
         * @description Pending until the organisation's first owner redeems setup. Complete from creation if the operator takes ownership directly.
         * @enum {string}
         */
        OwnerSetup: "pending" | "complete";
        /** @enum {string} */
        KeyAction: "project:read";
        Installation: {
            id: components["schemas"]["Id"];
            createdAt: components["schemas"]["Timestamp"];
            version: components["schemas"]["Version"];
            name: components["schemas"]["Name"];
        };
        InstallationDiagnostics: {
            nodeId: components["schemas"]["Id"];
            daemonVersion: string;
            uptimeSeconds: number;
            roles: ("control" | "host")[];
            store: {
                schemaVersion: number;
                sizeBytes: number;
                lastApplied: number | null;
            };
        };
        NodeInventory: {
            /** @enum {string} */
            platform: "macos" | "linux";
            architecture: string;
            logicalCpus: number;
            memoryBytes: number;
            gpuMemoryBytes?: number;
            reportedAt: components["schemas"]["Timestamp"];
            disk?: {
                totalBytes: number;
                availableBytes: number;
            };
            osName?: string;
            osVersion?: string;
            virtualisation?: {
                kvm?: boolean;
                appleVirtualization?: boolean;
                nested?: boolean;
            };
            health?: {
                healthy: boolean;
                reportedAt: components["schemas"]["Timestamp"];
            };
        };
        Node: {
            id: components["schemas"]["Id"];
            createdAt: components["schemas"]["Timestamp"];
            version: components["schemas"]["Version"];
            name: components["schemas"]["Name"];
            cluster: components["schemas"]["NodeCluster"];
            inventory: components["schemas"]["NodeInventory"];
        };
        /** @description The operator sees seven fields (id, name, state, createdAt, memberCount, projectCount and ownerSetup) plus the version via ETag and watch metadata. The version changes only when one of the visible fields changes. */
        Organisation: {
            ownerSetup: components["schemas"]["OwnerSetup"];
            id: components["schemas"]["Id"];
            name: components["schemas"]["Name"];
            state: components["schemas"]["OrganisationState"];
            createdAt: components["schemas"]["Timestamp"];
            memberCount: number;
            projectCount: number;
        };
        /** @description Organisation metadata and its current version for If-Match. */
        OrganisationListItem: {
            ownerSetup: components["schemas"]["OwnerSetup"];
            version: components["schemas"]["Version"];
            id: components["schemas"]["Id"];
            name: components["schemas"]["Name"];
            state: components["schemas"]["OrganisationState"];
            createdAt: components["schemas"]["Timestamp"];
            memberCount: number;
            projectCount: number;
        };
        OrganisationMember: {
            id: components["schemas"]["Id"];
            createdAt: components["schemas"]["Timestamp"];
            version: components["schemas"]["Version"];
            organisationId: components["schemas"]["Id"];
            accountId: components["schemas"]["Id"] | null;
            /** @description The account's display name, or null for a pending seat. */
            readonly displayName: components["schemas"]["Name"] | null;
            role: components["schemas"]["OrganisationRole"];
        };
        Project: {
            id: components["schemas"]["Id"];
            createdAt: components["schemas"]["Timestamp"];
            version: components["schemas"]["Version"];
            name: components["schemas"]["Name"];
            project: components["schemas"]["ProjectScope"];
        };
        ProjectMember: {
            id: components["schemas"]["Id"];
            createdAt: components["schemas"]["Timestamp"];
            version: components["schemas"]["Version"];
            project: components["schemas"]["ProjectScope"];
            organisationMemberId: components["schemas"]["Id"];
            /** @description The linked account's display name. */
            readonly displayName: components["schemas"]["Name"];
            role: components["schemas"]["ProjectRole"];
        };
        ProjectKey: {
            id: components["schemas"]["Id"];
            createdAt: components["schemas"]["Timestamp"];
            version: components["schemas"]["Version"];
            project: components["schemas"]["ProjectScope"];
            name: components["schemas"]["Name"];
            actions: components["schemas"]["KeyAction"][];
        };
        SetupAudit: {
            id: components["schemas"]["Id"];
            createdAt: components["schemas"]["Timestamp"];
            version: components["schemas"]["Version"];
            organisationId: components["schemas"]["Id"];
            memberId: components["schemas"]["Id"];
            createdBy: components["schemas"]["Id"];
            redeemedBy: components["schemas"]["Id"] | null;
            expiresAt: components["schemas"]["Timestamp"];
            redeemedAt: components["schemas"]["Timestamp"] | null;
            /** @description The issuer's label, when supplied at issuance. */
            readonly note?: components["schemas"]["Name"];
        };
        Me: {
            account: components["schemas"]["Account"];
            memberships: components["schemas"]["OrganisationMember"][];
        };
        Account: {
            id: components["schemas"]["Id"];
            createdAt: components["schemas"]["Timestamp"];
            version: components["schemas"]["Version"];
            displayName: components["schemas"]["Name"];
            operator: boolean;
        };
        Session: {
            id: components["schemas"]["Id"];
            accountId: components["schemas"]["Id"];
            createdAt: components["schemas"]["Timestamp"];
            /** @description Expires at most 12 hours after creation. */
            expiresAt: components["schemas"]["Timestamp"];
        };
        /** @description Unpadded base64url of 32 CSPRNG bytes with the indicated prefix. */
        SetupToken: string;
        /** @description Unpadded base64url of 32 CSPRNG bytes with the indicated prefix. */
        ProjectKeyToken: string;
        /** @description Unpadded base64url of 32 CSPRNG bytes with the indicated prefix. */
        SessionToken: string;
        SetupGrant: {
            id: components["schemas"]["Id"];
            token: components["schemas"]["SetupToken"];
            /** @description Must be in the future and at most 24 hours after issuance. */
            expiresAt: components["schemas"]["Timestamp"];
        };
        NamePatch: {
            name: components["schemas"]["Name"];
        };
        OrganisationPut: {
            name: components["schemas"]["Name"];
            firstOwnerId: components["schemas"]["Id"];
            /** @description Omit or set null to make the calling operator the first owner. */
            setup?: components["schemas"]["SetupGrant"] | null;
        };
        OrganisationPatch: {
            state: components["schemas"]["OrganisationState"];
        };
        OrganisationMemberPut: {
            role: components["schemas"]["OrganisationRole"];
            setup: components["schemas"]["SetupGrant"];
        };
        OrganisationMemberPatch: {
            role: components["schemas"]["OrganisationRole"];
        };
        ProjectPut: {
            name: components["schemas"]["Name"];
            firstOwnerId: components["schemas"]["Id"];
        };
        ProjectMemberPut: {
            organisationMemberId: components["schemas"]["Id"];
            role: components["schemas"]["ProjectRole"];
        };
        ProjectMemberPatch: {
            role: components["schemas"]["ProjectRole"];
        };
        ProjectKeyPut: {
            name: components["schemas"]["Name"];
            actions: components["schemas"]["KeyAction"][];
            token: components["schemas"]["ProjectKeyToken"];
        };
        SetupIssuePut: {
            memberId: components["schemas"]["Id"];
            token: components["schemas"]["SetupToken"];
            /** @description Must be in the future and at most 24 hours after issuance. */
            expiresAt: components["schemas"]["Timestamp"];
            /** @description Optional issuer label visible in the organisation's setup audit. Canaveral credential prefixes are reserved. */
            note?: components["schemas"]["Name"] | null;
        };
        FirstOwnerSetupPut: {
            /** @description Client-chosen ID for the new setup audit record. */
            id: components["schemas"]["Id"];
            token: components["schemas"]["SetupToken"];
            /** @description Must be in the future and at most 24 hours after issuance. */
            expiresAt: components["schemas"]["Timestamp"];
            /** @description Optional issuer label visible in the organisation's setup audit. Canaveral credential prefixes are reserved. */
            note?: components["schemas"]["Name"] | null;
        };
        AccountPatch: {
            displayName: components["schemas"]["Name"];
        };
        /**
         * Format: password
         * @description Maximum 1024 UTF-8 bytes. At redemption, minimum 12 UTF-8 bytes.
         */
        Password: string;
        SetupRedeem: components["schemas"]["SetupRedeemNewAccount"] | components["schemas"]["SetupRedeemExistingAccount"];
        SetupRedeemExistingAccount: {
            token: components["schemas"]["SetupToken"];
        };
        SetupRedeemNewAccount: {
            token: components["schemas"]["SetupToken"];
            displayName: components["schemas"]["Name"];
            password: components["schemas"]["Password"];
        };
        SessionPut: {
            accountId: components["schemas"]["Id"];
            password: components["schemas"]["Password"];
            /** @enum {string} */
            delivery: "cookie" | "bearer";
        };
        BrowserSession: {
            /** @constant */
            delivery: "cookie";
            session: components["schemas"]["Session"];
        };
        BearerSession: {
            /** @constant */
            delivery: "bearer";
            session: components["schemas"]["Session"];
            token: components["schemas"]["SessionToken"];
        };
        SessionCreated: components["schemas"]["BrowserSession"] | components["schemas"]["BearerSession"];
        WatchSubject: {
            /** @enum {string} */
            kind: "installation" | "node" | "organisation" | "organisation_member" | "project" | "project_member" | "project_key" | "setup_audit";
            id: components["schemas"]["Id"];
            organisationId?: components["schemas"]["Id"];
            projectId?: components["schemas"]["Id"];
        };
        NodePage: {
            items: components["schemas"]["Node"][];
            nextCursor: components["schemas"]["Cursor"] | null;
            watchCursor: components["schemas"]["Cursor"] | null;
        };
        GrantCandidate: {
            membershipId: components["schemas"]["Id"];
            displayName: components["schemas"]["Name"];
        };
        GrantCandidatePage: {
            items: components["schemas"]["GrantCandidate"][];
            nextCursor: components["schemas"]["Cursor"] | null;
        };
        OrganisationPage: {
            items: components["schemas"]["OrganisationListItem"][];
            nextCursor: components["schemas"]["Cursor"] | null;
            watchCursor: components["schemas"]["Cursor"] | null;
        };
        OrganisationMemberPage: {
            items: components["schemas"]["OrganisationMember"][];
            nextCursor: components["schemas"]["Cursor"] | null;
            watchCursor: components["schemas"]["Cursor"] | null;
        };
        ProjectPage: {
            items: components["schemas"]["Project"][];
            nextCursor: components["schemas"]["Cursor"] | null;
            watchCursor: components["schemas"]["Cursor"] | null;
        };
        ProjectMemberPage: {
            items: components["schemas"]["ProjectMember"][];
            nextCursor: components["schemas"]["Cursor"] | null;
            watchCursor: components["schemas"]["Cursor"] | null;
        };
        ProjectKeyPage: {
            items: components["schemas"]["ProjectKey"][];
            nextCursor: components["schemas"]["Cursor"] | null;
            watchCursor: components["schemas"]["Cursor"] | null;
        };
        SetupAuditPage: {
            items: components["schemas"]["SetupAudit"][];
            nextCursor: components["schemas"]["Cursor"] | null;
            watchCursor: components["schemas"]["Cursor"] | null;
        };
        WatchUpsert: {
            /** @constant */
            version: 1;
            /** @constant */
            type: "upsert";
            cursor: components["schemas"]["Cursor"];
            subject: components["schemas"]["WatchSubject"];
            resource: components["schemas"]["Installation"] | components["schemas"]["Node"] | components["schemas"]["Organisation"] | components["schemas"]["OrganisationMember"] | components["schemas"]["Project"] | components["schemas"]["ProjectMember"] | components["schemas"]["ProjectKey"] | components["schemas"]["SetupAudit"];
            resourceVersion: components["schemas"]["Version"];
        };
        WatchDelete: {
            /** @constant */
            version: 1;
            /** @constant */
            type: "delete";
            cursor: components["schemas"]["Cursor"];
            subject: components["schemas"]["WatchSubject"];
            resourceVersion: components["schemas"]["Version"];
        };
        WatchCheckpoint: {
            /** @constant */
            version: 1;
            /** @constant */
            type: "checkpoint";
            cursor: components["schemas"]["Cursor"];
        };
        WatchProblem: {
            /** @constant */
            version: 1;
            /** @constant */
            type: "problem";
            problem: (components["schemas"]["Problem"] & {
                /** @constant */
                code?: "unauthenticated";
                /** @constant */
                status?: 401;
            }) | (components["schemas"]["Problem"] & {
                /** @constant */
                code?: "forbidden";
                /** @constant */
                status?: 403;
            }) | (components["schemas"]["Problem"] & {
                /** @constant */
                code?: "cursor_expired";
                /** @constant */
                status?: 410;
            }) | (components["schemas"]["Problem"] & {
                /** @constant */
                code?: "unavailable";
                /** @constant */
                status?: 503;
            });
        };
        WatchMessage: components["schemas"]["WatchUpsert"] | components["schemas"]["WatchDelete"] | components["schemas"]["WatchCheckpoint"] | components["schemas"]["WatchProblem"];
    };
    responses: {
        /** @description Invalid request */
        Problem400: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/problem+json": components["schemas"]["Problem"] & {
                    /** @constant */
                    status?: 400;
                    /** @enum {unknown} */
                    code?: "invalid_request";
                };
            };
        };
        /** @description Authentication required or credentials invalid */
        Problem401: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/problem+json": components["schemas"]["Problem"] & {
                    /** @constant */
                    status?: 401;
                    /** @enum {unknown} */
                    code?: "unauthenticated" | "invalid_credentials";
                };
            };
        };
        /** @description Forbidden or origin rejected */
        Problem403: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/problem+json": components["schemas"]["Problem"] & {
                    /** @constant */
                    status?: 403;
                    /** @enum {unknown} */
                    code?: "forbidden" | "origin_rejected" | "certificate_change_forbidden";
                };
            };
        };
        /** @description Resource not found */
        Problem404: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/problem+json": components["schemas"]["Problem"] & {
                    /** @constant */
                    status?: 404;
                    /** @enum {unknown} */
                    code?: "not_found";
                };
            };
        };
        /** @description Method not allowed */
        Problem405: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/problem+json": components["schemas"]["Problem"] & {
                    /** @constant */
                    status?: 405;
                    /** @enum {unknown} */
                    code?: "method_not_allowed";
                };
            };
        };
        /** @description The request body arrived late or the operation exceeded its deadline. Clients may retry with the same operation ID. */
        Problem408: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/problem+json": components["schemas"]["Problem"] & {
                    /** @constant */
                    status?: 408;
                    /** @enum {unknown} */
                    code?: "request_timeout";
                };
            };
        };
        /** @description Operation or resource conflict */
        Problem409: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/problem+json": components["schemas"]["Problem"] & {
                    /** @constant */
                    status?: 409;
                    /** @enum {unknown} */
                    code?: "operation_conflict" | "already_exists" | "first_owner_setup_complete" | "parent_not_empty" | "membership_fanout_exceeded" | "last_owner" | "stale_incarnation" | "last_control_node" | "node_has_reservations" | "node_identity_in_use" | "role_has_reservations" | "node_not_active";
                };
            };
        };
        /** @description Cursor expired */
        Problem410: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/problem+json": components["schemas"]["Problem"] & {
                    /** @constant */
                    status?: 410;
                    /** @enum {unknown} */
                    code?: "cursor_expired";
                };
            };
        };
        /** @description Resource version changed */
        Problem412: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/problem+json": components["schemas"]["Problem"] & {
                    /** @constant */
                    status?: 412;
                    /** @enum {unknown} */
                    code?: "version_conflict";
                };
            };
        };
        /** @description Request body too large */
        Problem413: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/problem+json": components["schemas"]["Problem"] & {
                    /** @constant */
                    status?: 413;
                    /** @enum {unknown} */
                    code?: "payload_too_large";
                };
            };
        };
        /** @description Unsupported media type */
        Problem415: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/problem+json": components["schemas"]["Problem"] & {
                    /** @constant */
                    status?: 415;
                    /** @enum {unknown} */
                    code?: "unsupported_media_type";
                };
            };
        };
        /** @description Invalid node budget. The field pointer identifies the offending budget. */
        Problem422: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/problem+json": components["schemas"]["Problem"] & {
                    /** @constant */
                    status?: 422;
                    /** @enum {unknown} */
                    code?: "budget_cpu_exceeded" | "budget_memory_exceeded" | "budget_disk_exceeded" | "budget_gpu_memory_exceeded" | "invalid_failover_reserve";
                };
            };
        };
        /** @description WebSocket upgrade required */
        Problem426: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/problem+json": components["schemas"]["Problem"] & {
                    /** @constant */
                    status?: 426;
                    /** @enum {unknown} */
                    code?: "upgrade_required";
                };
            };
        };
        /** @description If-Match required */
        Problem428: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/problem+json": components["schemas"]["Problem"] & {
                    /** @constant */
                    status?: 428;
                    /** @enum {unknown} */
                    code?: "precondition_required";
                };
            };
        };
        /** @description Request rate, connection limit or operation receipt quota exceeded */
        Problem429: {
            headers: {
                /** @description Seconds before the next attempt. */
                "Retry-After"?: number;
                [name: string]: unknown;
            };
            content: {
                "application/problem+json": components["schemas"]["Problem"] & {
                    /** @constant */
                    status?: 429;
                    /** @enum {unknown} */
                    code?: "receipt_quota_exceeded" | "rate_limited";
                };
            };
        };
        /** @description Internal error */
        Problem500: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/problem+json": components["schemas"]["Problem"] & {
                    /** @constant */
                    status?: 500;
                    /** @enum {unknown} */
                    code?: "internal";
                };
            };
        };
        /** @description Store unavailable */
        Problem503: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/problem+json": components["schemas"]["Problem"] & {
                    /** @constant */
                    status?: 503;
                    /** @enum {unknown} */
                    code?: "unavailable";
                };
            };
        };
        /** @description Store unavailable or no enrolment endpoint is advertised. */
        JoinMaterialUnavailable: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/problem+json": components["schemas"]["Problem"] & {
                    /** @constant */
                    status?: 503;
                    /** @enum {unknown} */
                    code?: "unavailable" | "enrolment_unavailable";
                };
            };
        };
    };
    parameters: {
        nodeId: components["schemas"]["Id"];
        organisationId: components["schemas"]["Id"];
        organisationMemberId: components["schemas"]["Id"];
        projectId: components["schemas"]["Id"];
        projectMemberId: components["schemas"]["Id"];
        keyId: components["schemas"]["Id"];
        setupId: components["schemas"]["Id"];
        sessionId: components["schemas"]["Id"];
        /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
        OperationId: components["schemas"]["Id"];
        /** @description Strong ETag of the resource, including quotation marks. */
        IfMatch: string;
        /** @description nextCursor of the previous page, omitted for the first page. */
        ListCursor: components["schemas"]["Cursor"];
        Limit: number;
    };
    requestBodies: never;
    headers: never;
    pathItems: never;
}
export type $defs = Record<string, never>;
export interface operations {
    getInstallation: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Installation"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    editInstallation: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
                /** @description Strong ETag of the resource, including quotation marks. */
                "If-Match": components["parameters"]["IfMatch"];
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["NamePatch"];
            };
        };
        responses: {
            /** @description Success */
            200: {
                headers: {
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Installation"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            412: components["responses"]["Problem412"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    getInstallationDiagnostics: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Diagnostics for the local control node */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["InstallationDiagnostics"];
                };
            };
            400: components["responses"]["Problem400"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    getControlSet: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description The current control set and any host members awaiting confirmation. */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ControlSetReport"];
                };
            };
            400: components["responses"]["Problem400"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    explainPlacement: {
        parameters: {
            query: {
                architecture: string;
                role: components["schemas"]["HostRoleV1"];
                bucket: "permanent" | "ephemeral";
                cpuMillicores: number;
                memoryBytes: number;
                diskBytes: number;
                gpuMemoryBytes: number;
                organisationId?: components["schemas"]["Id"];
                workloadKind?: "general" | "macos_guest" | "ios_simulator";
                preemptible?: boolean;
                /** @description Simulate an eligible permanent failover. */
                failover?: boolean;
                requiredNode?: components["schemas"]["Id"];
                excludedNodes?: components["schemas"]["Id"][];
            };
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description A placement preview at a consistent snapshot */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["PlacementExplanation"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    listNodes: {
        parameters: {
            query?: {
                /** @description nextCursor of the previous page, omitted for the first page. */
                cursor?: components["parameters"]["ListCursor"];
                limit?: components["parameters"]["Limit"];
            };
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["NodePage"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            410: components["responses"]["Problem410"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    getNodeUsage: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                nodeId: components["parameters"]["nodeId"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["NodeUsage"];
                };
            };
            400: components["responses"]["Problem400"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    getJoinMaterial: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["JoinMaterial"];
                };
            };
            400: components["responses"]["Problem400"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["JoinMaterialUnavailable"];
        };
    };
    getNode: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                nodeId: components["parameters"]["nodeId"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Node"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    removeNode: {
        parameters: {
            query?: {
                /** @description Allow removal with outstanding reservations. Reservations remain recorded. */
                force?: boolean;
            };
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
                /** @description Strong ETag of the resource, including quotation marks. */
                "If-Match": components["parameters"]["IfMatch"];
            };
            path: {
                nodeId: components["parameters"]["nodeId"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Completed */
            204: {
                headers: {
                    [name: string]: unknown;
                };
                content?: never;
            };
            400: components["responses"]["Problem400"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            412: components["responses"]["Problem412"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    editNode: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
                /** @description Strong ETag of the resource, including quotation marks. */
                "If-Match": components["parameters"]["IfMatch"];
            };
            path: {
                nodeId: components["parameters"]["nodeId"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["NodePatch"];
            };
        };
        responses: {
            /** @description Success */
            200: {
                headers: {
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Node"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            412: components["responses"]["Problem412"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            422: components["responses"]["Problem422"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    listOrganisations: {
        parameters: {
            query?: {
                /** @description nextCursor of the previous page, omitted for the first page. */
                cursor?: components["parameters"]["ListCursor"];
                limit?: components["parameters"]["Limit"];
            };
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["OrganisationPage"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            410: components["responses"]["Problem410"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    getOrganisation: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Organisation"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    createOrganisation: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["parameters"]["organisationId"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["OrganisationPut"];
            };
        };
        responses: {
            /** @description Resource created */
            201: {
                headers: {
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Organisation"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    editOrganisation: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
                /** @description Strong ETag of the resource, including quotation marks. */
                "If-Match": components["parameters"]["IfMatch"];
            };
            path: {
                organisationId: components["parameters"]["organisationId"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["OrganisationPatch"];
            };
        };
        responses: {
            /** @description Success */
            200: {
                headers: {
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Organisation"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            412: components["responses"]["Problem412"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    listOrganisationMembers: {
        parameters: {
            query?: {
                /** @description nextCursor of the previous page, omitted for the first page. */
                cursor?: components["parameters"]["ListCursor"];
                limit?: components["parameters"]["Limit"];
            };
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["OrganisationMemberPage"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            410: components["responses"]["Problem410"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    getOrganisationMember: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                organisationMemberId: components["parameters"]["organisationMemberId"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["OrganisationMember"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    createOrganisationMember: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["parameters"]["organisationId"];
                organisationMemberId: components["parameters"]["organisationMemberId"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["OrganisationMemberPut"];
            };
        };
        responses: {
            /** @description Resource created */
            201: {
                headers: {
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["OrganisationMember"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    deleteOrganisationMember: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
                /** @description Strong ETag of the resource, including quotation marks. */
                "If-Match": components["parameters"]["IfMatch"];
            };
            path: {
                organisationId: components["parameters"]["organisationId"];
                organisationMemberId: components["parameters"]["organisationMemberId"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Operation completed */
            204: {
                headers: {
                    [name: string]: unknown;
                };
                content?: never;
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            412: components["responses"]["Problem412"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    editOrganisationMember: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
                /** @description Strong ETag of the resource, including quotation marks. */
                "If-Match": components["parameters"]["IfMatch"];
            };
            path: {
                organisationId: components["parameters"]["organisationId"];
                organisationMemberId: components["parameters"]["organisationMemberId"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["OrganisationMemberPatch"];
            };
        };
        responses: {
            /** @description Success */
            200: {
                headers: {
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["OrganisationMember"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            412: components["responses"]["Problem412"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    listSetupAudit: {
        parameters: {
            query?: {
                /** @description nextCursor of the previous page, omitted for the first page. */
                cursor?: components["parameters"]["ListCursor"];
                limit?: components["parameters"]["Limit"];
            };
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SetupAuditPage"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            410: components["responses"]["Problem410"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    getSetupAudit: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                setupId: components["parameters"]["setupId"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SetupAudit"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    issueSetupCredential: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["parameters"]["organisationId"];
                setupId: components["parameters"]["setupId"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["SetupIssuePut"];
            };
        };
        responses: {
            /** @description Operation completed */
            204: {
                headers: {
                    [name: string]: unknown;
                };
                content?: never;
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    issueFirstOwnerSetup: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["parameters"]["organisationId"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["FirstOwnerSetupPut"];
            };
        };
        responses: {
            /** @description Operation completed */
            204: {
                headers: {
                    [name: string]: unknown;
                };
                content?: never;
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    listProjects: {
        parameters: {
            query?: {
                /** @description nextCursor of the previous page, omitted for the first page. */
                cursor?: components["parameters"]["ListCursor"];
                limit?: components["parameters"]["Limit"];
            };
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ProjectPage"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            410: components["responses"]["Problem410"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    getProject: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["parameters"]["projectId"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Project"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    createProject: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["parameters"]["projectId"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["ProjectPut"];
            };
        };
        responses: {
            /** @description Resource created */
            201: {
                headers: {
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Project"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    deleteProject: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
                /** @description Strong ETag of the resource, including quotation marks. */
                "If-Match": components["parameters"]["IfMatch"];
            };
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["parameters"]["projectId"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Operation completed */
            204: {
                headers: {
                    [name: string]: unknown;
                };
                content?: never;
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            412: components["responses"]["Problem412"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    editProject: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
                /** @description Strong ETag of the resource, including quotation marks. */
                "If-Match": components["parameters"]["IfMatch"];
            };
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["parameters"]["projectId"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["NamePatch"];
            };
        };
        responses: {
            /** @description Success */
            200: {
                headers: {
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Project"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            412: components["responses"]["Problem412"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    listProjectMembers: {
        parameters: {
            query?: {
                /** @description nextCursor of the previous page, omitted for the first page. */
                cursor?: components["parameters"]["ListCursor"];
                limit?: components["parameters"]["Limit"];
            };
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["parameters"]["projectId"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ProjectMemberPage"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            410: components["responses"]["Problem410"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    getProjectMember: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["parameters"]["projectId"];
                projectMemberId: components["parameters"]["projectMemberId"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ProjectMember"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    createProjectMember: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["parameters"]["projectId"];
                projectMemberId: components["parameters"]["projectMemberId"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["ProjectMemberPut"];
            };
        };
        responses: {
            /** @description Resource created */
            201: {
                headers: {
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ProjectMember"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    deleteProjectMember: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
                /** @description Strong ETag of the resource, including quotation marks. */
                "If-Match": components["parameters"]["IfMatch"];
            };
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["parameters"]["projectId"];
                projectMemberId: components["parameters"]["projectMemberId"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Operation completed */
            204: {
                headers: {
                    [name: string]: unknown;
                };
                content?: never;
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            412: components["responses"]["Problem412"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    editProjectMember: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
                /** @description Strong ETag of the resource, including quotation marks. */
                "If-Match": components["parameters"]["IfMatch"];
            };
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["parameters"]["projectId"];
                projectMemberId: components["parameters"]["projectMemberId"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["ProjectMemberPatch"];
            };
        };
        responses: {
            /** @description Success */
            200: {
                headers: {
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ProjectMember"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            412: components["responses"]["Problem412"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    listProjectKeys: {
        parameters: {
            query?: {
                /** @description nextCursor of the previous page, omitted for the first page. */
                cursor?: components["parameters"]["ListCursor"];
                limit?: components["parameters"]["Limit"];
            };
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["parameters"]["projectId"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ProjectKeyPage"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            410: components["responses"]["Problem410"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    getProjectKey: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["parameters"]["projectId"];
                keyId: components["parameters"]["keyId"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ProjectKey"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    createProjectKey: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["parameters"]["projectId"];
                keyId: components["parameters"]["keyId"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["ProjectKeyPut"];
            };
        };
        responses: {
            /** @description Resource created */
            201: {
                headers: {
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ProjectKey"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    deleteProjectKey: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
                /** @description Strong ETag of the resource, including quotation marks. */
                "If-Match": components["parameters"]["IfMatch"];
            };
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["parameters"]["projectId"];
                keyId: components["parameters"]["keyId"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Operation completed */
            204: {
                headers: {
                    [name: string]: unknown;
                };
                content?: never;
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            412: components["responses"]["Problem412"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    listGrantCandidates: {
        parameters: {
            query: {
                organisationId: components["schemas"]["Id"];
                /** @description nextCursor of the previous page, omitted for the first page. */
                cursor?: components["parameters"]["ListCursor"];
                limit?: components["parameters"]["Limit"];
            };
            header?: never;
            path: {
                projectId: components["parameters"]["projectId"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description A page of grant candidates */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["GrantCandidatePage"];
                };
            };
            400: components["responses"]["Problem400"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            410: components["responses"]["Problem410"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    getMe: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Me"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    editMe: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
                /** @description Strong ETag of the resource, including quotation marks. */
                "If-Match": components["parameters"]["IfMatch"];
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["AccountPatch"];
            };
        };
        responses: {
            /** @description Success */
            200: {
                headers: {
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Account"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            412: components["responses"]["Problem412"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    redeemSetup: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["SetupRedeem"];
            };
        };
        responses: {
            /** @description Resource created */
            201: {
                headers: {
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Account"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    signIn: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                sessionId: components["parameters"]["sessionId"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["SessionPut"];
            };
        };
        responses: {
            /** @description Resource created */
            201: {
                headers: {
                    /** @description Cookie delivery only. Sets cnv_session with HttpOnly, SameSite=Strict, Path=/api/v1 and Secure under TLS. */
                    "Set-Cookie"?: string;
                    "Cache-Control"?: "no-store";
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["SessionCreated"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    signOut: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Operation completed */
            204: {
                headers: {
                    /** @description Cookie delivery only. Clears cnv_session. */
                    "Set-Cookie"?: string;
                    [name: string]: unknown;
                };
                content?: never;
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    watchResources: {
        parameters: {
            query: {
                scope: "installation" | "organisation" | "project";
                organisationId?: components["schemas"]["Id"];
                projectId?: components["schemas"]["Id"];
                cursor?: components["schemas"]["Cursor"];
            };
            header: {
                /** @description Must offer canaveral.watch.v1. */
                "Sec-WebSocket-Protocol": string;
            };
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Switching Protocols */
            101: {
                headers: {
                    "Sec-WebSocket-Protocol"?: "canaveral.watch.v1";
                    [name: string]: unknown;
                };
                content?: never;
            };
            400: components["responses"]["Problem400"];
            403: components["responses"]["Problem403"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            426: components["responses"]["Problem426"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    getNodeDefaults: {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["NodeDefaults"];
                };
            };
            400: components["responses"]["Problem400"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    setNodeDefaults: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
                /** @description Strong ETag of the resource, including quotation marks. */
                "If-Match": components["parameters"]["IfMatch"];
            };
            path?: never;
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["NodeDefaultsPatch"];
            };
        };
        responses: {
            /** @description Success */
            200: {
                headers: {
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["NodeDefaults"];
                };
            };
            400: components["responses"]["Problem400"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            412: components["responses"]["Problem412"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            422: components["responses"]["Problem422"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    rotateNodeIdentity: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
                /** @description Strong ETag of the resource, including quotation marks. */
                "If-Match": components["parameters"]["IfMatch"];
            };
            path: {
                nodeId: components["parameters"]["nodeId"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["NodeIdentityPatch"];
            };
        };
        responses: {
            /** @description Success */
            200: {
                headers: {
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["Node"];
                };
            };
            400: components["responses"]["Problem400"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            412: components["responses"]["Problem412"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    listJoinTokens: {
        parameters: {
            query?: {
                /** @description nextCursor of the previous page, omitted for the first page. */
                cursor?: components["parameters"]["ListCursor"];
                limit?: components["parameters"]["Limit"];
            };
            header?: never;
            path?: never;
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["JoinTokenPage"];
                };
            };
            400: components["responses"]["Problem400"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            410: components["responses"]["Problem410"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    createJoinToken: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                joinTokenId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["JoinTokenPut"];
            };
        };
        responses: {
            /** @description Success */
            201: {
                headers: {
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["JoinToken"];
                };
            };
            400: components["responses"]["Problem400"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    revokeJoinToken: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
                /** @description Strong ETag of the resource, including quotation marks. */
                "If-Match": components["parameters"]["IfMatch"];
            };
            path: {
                joinTokenId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Completed */
            204: {
                headers: {
                    [name: string]: unknown;
                };
                content?: never;
            };
            400: components["responses"]["Problem400"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            412: components["responses"]["Problem412"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
}
