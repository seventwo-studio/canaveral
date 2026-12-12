// Generated from api/openapi.yaml by openapi-typescript. Do not edit.
export interface paths {
    "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/leases/{leaseId}/key": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        /**
         * Claim the lease key
         * @description The body names the request generation, as for cancel, renew and release. A claim
         *     naming another generation of this request ID returns ephemeral_transition and changes
         *     nothing.
         *     Only the submitter can claim the key. After issuance, a claim with the same or a
         *     different Operation-Id returns lease_key_already_issued. The server cannot recover
         *     the raw key if the 201 response was lost. A timed-out claim may have committed.
         *     Each handler pins its previous verifier
         *     digest at admission and may propose up to three times while that digest is unchanged.
         *     If another handler supersedes that digest, or all attempts race, the response is
         *     lease_key_claim_raced with Retry-After. Retry with the same Operation-Id. If
         *     that returns lease_key_already_issued and the client has no working key, it must
         *     release the lease and request a new one to get a key. A refusal recorded in a
         *     claim receipt keeps that outcome.
         *     A receipt with a conflicting fingerprint returns operation_conflict.
         */
        put: operations["issueLeaseKey"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/leases/{leaseId}/capabilities": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /**
         * Discover a lease's target capabilities
         * @description The returned channel identifies the host's session and must accompany every operation.
         *     Two advertisement requests per lease may run concurrently. Excess requests return
         *     capability_busy with Retry-After.
         */
        get: operations["getCapabilities"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/leases/{leaseId}/capabilities/{capabilityOperation}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        /**
         * Invoke a target operation
         * @description Use the capability contract's typed arguments and ordered mutation number. A retry uses
         *     the original channel and mutation. A missing target file or handle returns capability_not_found.
         *     Lease authority failures use concealed not_found. Use the capability WebSocket for files.upload,
         *     files.download, commands.inspect, terminal.attach, terminal.reconnect and terminal.write.
         *     Use the Network WebSocket for network.tunnel and network.forward.
         *     Directory creation uses files.write as its path and files.mkdir as its request operation.
         *     Lifecycle start, stop and restart require Operation-Id and empty arguments.
         *     Omit the ordered mutation number for Lifecycle. After the channel changes,
         *     rediscover it and resend the same operation and Operation-Id to recover its receipt.
         *     If the effect is uncertain, the host holds further Lifecycle effects while it observes
         *     the same execution. Snapshot and restore are reserved and return capability_unsupported.
         */
        put: operations["invokeCapability"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/leases/{leaseId}/capability-stream": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /**
         * Exchange capability requests and results over WebSocket
         * @description Negotiate canaveral.capability.v1. Send one CapabilityCall JSON text frame at a time
         *     and wait for its CapabilityFrame response before sending another. Use the last
         *     acknowledged cursor when reconnecting on the same channel. A disconnected in-flight
         *     mutation may have completed. Retry it with its original channel and mutation number.
         *     Only text requests refresh the five-minute idle deadline. The daemon accepts at most
         *     four sockets per lease and 32 in total. Remote targets are refused before upgrading.
         *     Server-initiated ends send a problem frame and then Close. Code 4400 means correct the
         *     request or framing. Code 4408 means reconnect after idle timeout. Code 4410 means stop
         *     using the ended or revoked credential. Code 4412 means rediscover the channel before
         *     sending new work. Code 1013 means retry with backoff.
         *     For TCP negotiate canaveral.network.v1 and send one NetworkOpen frame within five
         *     seconds. network.tunnel dials a guest port and network.forward opens a guest listener.
         *     Both are pinned to 127.0.0.1. Open a new WebSocket with accept and its opaque ticket to
         *     attach an incoming connection. The listener can reject the ticket. An open event
         *     confirms readiness. Binary frames contain between 1 and 32768 bytes and must fit
         *     within available send credit. A half_close event ends only its sender's direction.
         *     A clean close follows delivery to both local sockets. Close on a listener invalidates
         *     its tickets and waits for the guest to close the listener and its connections.
         *     Close on a data stream cancels it. Problem frames precede abnormal closes, including
         *     cancellation and channel loss. Tickets are single use and scoped to their live lease and channel.
         *     Network shares the same socket admission and live lease checks. Network streams
         *     have no Operation-Id, resume cursor, or replay.
         *     For Display negotiate canaveral.display.v1 and send one DisplaySubscribe frame
         *     within five seconds. Wait for open and grant 4194304 bytes to receive one current
         *     image. Buffer the binary chunks after frame and present the PNG only after frame_end
         *     and successful verification of the bytes and SHA-256 manifest. Resize precedes
         *     the first image with new dimensions. Send close to end the subscription. Send
         *     display.close on the capability PUT route to release the view.
         */
        get: operations["streamCapabilities"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/volumes": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        /** List volumes */
        get: operations["listVolumes"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/volumes/{resourceId}": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        /** Read volume */
        get: operations["getVolume"];
        /** Create volume */
        put: operations["createVolume"];
        post?: never;
        /** Mark for deletion volume */
        delete: operations["deleteVolume"];
        options?: never;
        head?: never;
        /**
         * Grow a volume
         * @description Returns volume_writer_busy while the copy is attached or a dispatch is in flight.
         */
        patch: operations["growVolume"];
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/volumes/{resourceId}/recovery": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        /** Read recovery status for a volume copy */
        get: operations["getVolumeRecovery"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/volumes/{resourceId}/clear-hold": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        get?: never;
        /**
         * Record an operator clear of a volume hold
         * @description Uses the current copy ID and epoch. Preserves writer ownership and detach proof requirements.
         */
        put: operations["clearVolumeHold"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/volumes/{resourceId}/discard-copy": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        get?: never;
        /**
         * Record operator discard of a stale volume copy
         * @description Releases the charge for the stale copy. The project keeps its logical quota charge until the volume is deleted.
         */
        put: operations["discardVolumeCopy"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/vms": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        /** List VM resources */
        get: operations["listVms"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/vms/{resourceId}": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        /** Read VM resource */
        get: operations["getVm"];
        /**
         * Create VM resource
         * @description Writes normally come from the direct manager. A stack assertion requires a project owner.
         */
        put: operations["createVm"];
        post?: never;
        /** Mark for deletion VM resource */
        delete: operations["deleteVm"];
        options?: never;
        head?: never;
        /**
         * Edit desired state for VM resource
         * @description Writes normally come from the direct manager. A stack assertion requires a project owner.
         */
        patch: operations["editVm"];
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/vms/{resourceId}/management": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        get?: never;
        /** Set management for VM resource */
        put: operations["manageVm"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/services": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        /** List service resources */
        get: operations["listServices"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/services/{resourceId}": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        /** Read service resource */
        get: operations["getService"];
        /**
         * Create service resource
         * @description Writes normally come from the direct manager. A stack assertion requires a project owner.
         */
        put: operations["createService"];
        post?: never;
        /** Mark for deletion service resource */
        delete: operations["deleteService"];
        options?: never;
        head?: never;
        /**
         * Edit desired state for service resource
         * @description Writes normally come from the direct manager. A stack assertion requires a project owner.
         */
        patch: operations["editService"];
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/services/{resourceId}/management": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        get?: never;
        /** Set management for service resource */
        put: operations["manageService"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/routes": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        /** List route resources */
        get: operations["listRoutes"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/routes/{resourceId}": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        /** Read route resource */
        get: operations["getRoute"];
        /**
         * Create route resource
         * @description Writes normally come from the direct manager. A stack assertion requires a project owner.
         */
        put: operations["createRoute"];
        post?: never;
        /** Mark for deletion route resource */
        delete: operations["deleteRoute"];
        options?: never;
        head?: never;
        /**
         * Edit desired state for route resource
         * @description Writes normally come from the direct manager. A stack assertion requires a project owner.
         */
        patch: operations["editRoute"];
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/routes/{resourceId}/management": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        get?: never;
        /** Set management for route resource */
        put: operations["manageRoute"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /** List ephemeral requests */
        get: operations["listEphemeral"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /** Read an ephemeral request */
        get: operations["getEphemeral"];
        /**
         * Submit an ephemeral request
         * @description After 128 refused submissions in one logical minute, a project receives rate_limited with Retry-After for additional refusals. Retry the same intent with the same operation ID.
         */
        put: operations["submitEphemeral"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/cancel": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        /**
         * Cancel a waiting ephemeral request
         * @description Before the queue deadline the request becomes cancelled. At or after the deadline, compared with the committed logical clock at apply, it becomes deadline_passed instead. Either way it stops charging waiting quota.
         */
        put: operations["cancelEphemeral"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/renew": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        /**
         * Renew an ephemeral lease
         * @description ttlSeconds is the remaining time from the committed logical clock at apply. A lease whose deadline has been reached cannot be renewed.
         */
        put: operations["renewEphemeral"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/release": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        /**
         * Release an ephemeral lease
         * @description Before the lease deadline the lease becomes released. At or after the deadline, compared with the committed logical clock at apply, it becomes expired instead. Quota and capacity return when the host confirms destruction.
         */
        put: operations["releaseEphemeral"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/ephemeral-requests/{requestId}/placement": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /** Explain placement for an ephemeral request */
        get: operations["explainEphemeral"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/ephemeral-policy": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /** Get organisation ephemeral policy */
        get: operations["getOrganisationEphemeralPolicy"];
        /** Set organisation ephemeral policy */
        put: operations["setOrganisationEphemeralPolicy"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/ephemeral-policy": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /** Get project ephemeral policy */
        get: operations["getProjectEphemeralPolicy"];
        /** Set project ephemeral policy */
        put: operations["setProjectEphemeralPolicy"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/ephemeral-ceiling": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /** Get organisation ephemeral ceiling */
        get: operations["getOrganisationEphemeralCeiling"];
        /** Set organisation ephemeral ceiling */
        put: operations["setOrganisationEphemeralCeiling"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/ephemeral-queue": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /** Get ephemeral queue */
        get: operations["getEphemeralQueue"];
        put?: never;
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/installation/hostname-limits": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /** Read hostname limits */
        get: operations["getHostnameLimits"];
        /** Set hostname limits */
        put: operations["setHostnameLimits"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/nodes/{nodeId}/shared-web-listeners": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                nodeId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        /** Read shared web listener reservations */
        get: operations["getSharedWebListeners"];
        /** Reserve shared web listeners on a node */
        put: operations["setSharedWebListeners"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/routes/{resourceId}/hostname": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        /** Read the hostname claim, DNS proof and certificate status */
        get: operations["getHostname"];
        /** Claim the exact hostname of an HTTPS route */
        put: operations["claimHostname"];
        post?: never;
        /** Withdraw the hostname claim */
        delete: operations["withdrawHostname"];
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/routes/{resourceId}/hostname/verification": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        get?: never;
        put?: never;
        /** Verify the TXT record at _canaveral.<hostname> and commit the result */
        post: operations["verifyHostname"];
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/installation/ingress-limits": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        /** Read ingress limits */
        get: operations["getIngressLimits"];
        /** Set ingress limits */
        put: operations["setIngressLimits"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/nodes/{nodeId}/ingress-addresses": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                nodeId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        /** Read ingress addresses */
        get: operations["getIngressAddresses"];
        /** Set ingress addresses */
        put: operations["setIngressAddresses"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/ingress-delegation": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        /** Read ingress delegation */
        get: operations["getIngressDelegation"];
        /** Set ingress delegation */
        put: operations["setIngressDelegation"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/members/{projectMemberId}/ingress-permission": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
                projectMemberId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        /** Read ingress permission */
        get: operations["getIngressPermission"];
        /** Set ingress permission */
        put: operations["setIngressPermission"];
        post?: never;
        delete?: never;
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
    "/organisations/{organisationId}/projects/{projectId}/routes/{resourceId}/publication": {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        /** Read ingress publication */
        get: operations["getIngressPublication"];
        /**
         * Reserve a TCP publication
         * @description Requires an explicit project member publication grant.
         */
        put: operations["publishIngress"];
        post?: never;
        /**
         * Withdraw a TCP publication
         * @description Requires an explicit project member publication grant. A project owner can also withdraw a claim.
         */
        delete: operations["withdrawIngress"];
        options?: never;
        head?: never;
        patch?: never;
        trace?: never;
    };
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
    "/installation/control-membership": {
        parameters: {
            query?: never;
            header?: never;
            path?: never;
            cookie?: never;
        };
        get?: never;
        /**
         * Prepare, apply, archive or withdraw a control membership intent
         * @description Reuse Operation-Id for every phase and retry of a change. Apply resumes against the pending joint revision when present. If a checkpoint is required, submit an archive request for the position shown by getControlSet and retry apply. A follower returns control_leader_required with the committed leader address in Canaveral-Leader.
         */
        put: operations["manageControlMembership"];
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
        IssuedLeaseKey: {
            leaseKey: string;
        };
        /** @enum {string} */
        CapabilityOperation: "files.list" | "files.stat" | "files.read" | "files.write" | "files.upload" | "files.download" | "files.delete" | "files.mkdir" | "terminal.open" | "terminal.attach" | "terminal.resize" | "terminal.write" | "terminal.reconnect" | "terminal.close" | "commands.run" | "commands.inspect" | "commands.cancel" | "display.open" | "display.frames" | "display.close" | "input.pointer" | "input.keys" | "input.text" | "input.gestures" | "accessibility.tree" | "accessibility.query" | "accessibility.act" | "apps.install" | "apps.launch" | "apps.terminate" | "apps.list" | "network.tunnel" | "network.forward" | "lifecycle.start" | "lifecycle.stop" | "lifecycle.restart" | "lifecycle.snapshot" | "lifecycle.restore";
        CapabilityCall: {
            channel: components["schemas"]["Id"];
            request: {
                /** @constant */
                version: 1;
                operation: components["schemas"]["CapabilityOperation"];
                mutation?: number;
                /** @description Operation-specific arguments from the capability contract. */
                arguments: Record<string, never>;
            };
        };
        CapabilityFrame: {
            /** @constant */
            type: "result";
            value: unknown;
        } | {
            /** @constant */
            type: "problem";
            problem: components["schemas"]["Problem"];
        };
        TargetCapabilities: {
            channel: components["schemas"]["Id"];
            /**
             * @description Selected file transfer transport when a provider is available. Managed-agent bulk data is reserved for a later protocol version.
             * @enum {string}
             */
            fileTransferRoute?: "managed_agent" | "ssh";
            advertisement: {
                /** @constant */
                version: 1;
                operations: components["schemas"]["CapabilityOperation"][];
                /** @description Readers may ignore additional advertised limit fields. */
                limits: {
                    list_entries: number;
                    list_bytes: number;
                    directory_scan_entries: number;
                    file_bytes: number;
                    transfer_bytes: number;
                    chunk_bytes: number;
                    concurrent_transfers: number;
                    concurrent_commands: number;
                    concurrent_terminals: number;
                    process_output_bytes: number;
                    terminal_replay_bytes: number;
                    timeout_ms: number;
                    idle_ms: number;
                    absolute_ms: number;
                    env_entries: number;
                    env_bytes: number;
                    stdin_bytes: number;
                    reconnect_ms: number;
                    receipts: number;
                    network?: components["schemas"]["NetworkLimits"];
                } & {
                    [key: string]: unknown;
                };
            };
        };
        /** @description Listener count cannot exceed stream count. Connect, accept and idle deadlines cannot exceed the absolute lifetime. */
        NetworkLimits: {
            /** @constant */
            endpoint: "ipv4_loopback";
            listeners: number;
            streams: number;
            window_bytes: number;
            connect_ms: number;
            accept_ms: number;
            idle_ms: number;
            lifetime_ms: number;
        };
        DisplaySubscribe: {
            channel: components["schemas"]["Id"];
            request: {
                /** @constant */
                version: 1;
                /** @constant */
                operation: "display.frames";
                arguments: {
                    view: number;
                    cursor: number;
                    control: number;
                };
            };
        };
        DisplayControl: {
            /** @constant */
            type: "close";
        } | {
            /** @constant */
            type: "credit";
            /** @constant */
            bytes: 4194304;
        };
        DisplayEvent: {
            /** @constant */
            type: "open";
        } | {
            /** @constant */
            type: "frame_end";
            sequence: number;
        } | {
            /** @constant */
            type: "resize";
            width: number;
            height: number;
        } | {
            /** @constant */
            type: "frame";
            frame: {
                sequence: number;
                width: number;
                height: number;
                /** @constant */
                mime: "image/png";
                manifest: {
                    bytes: number;
                    sha256: string;
                };
            };
        };
        NetworkOpen: {
            channel: components["schemas"]["Id"];
            request: {
                /** @enum {unknown} */
                operation: "network.tunnel" | "network.forward";
                port: number;
            } | {
                /** @constant */
                operation: "accept";
                ticket: components["schemas"]["Id"];
            };
        };
        NetworkControl: {
            /** @enum {unknown} */
            type: "half_close" | "close";
        } | {
            /** @constant */
            type: "reject";
            ticket: components["schemas"]["Id"];
        };
        NetworkEvent: {
            /** @enum {unknown} */
            type: "open" | "half_close" | "close";
        } | {
            /** @constant */
            type: "credit";
            bytes: number;
        } | {
            /** @constant */
            type: "incoming";
            ticket: components["schemas"]["Id"];
        };
        ImageRef: {
            id: components["schemas"]["Id"];
        };
        VolumeRef: {
            id: components["schemas"]["Id"];
        };
        SecretRef: {
            id: components["schemas"]["Id"];
        };
        PermanentManager: {
            /** @constant */
            kind: "direct";
        } | {
            /** @constant */
            kind: "stack";
            id: components["schemas"]["Id"];
        } | {
            /** @constant */
            kind: "gitops";
            id: components["schemas"]["Id"];
        } | {
            /** @constant */
            kind: "terraform";
            id: components["schemas"]["Id"];
        };
        PermanentWriteManager: {
            /** @constant */
            kind: "direct";
        } | {
            /** @constant */
            kind: "stack";
            id: components["schemas"]["Id"];
        };
        PermanentVmBoot: {
            /** @constant */
            platform: "linux";
            image: components["schemas"]["ImageRef"];
        } | {
            /** @constant */
            platform: "macos";
            image: components["schemas"]["ImageRef"];
        } | {
            /** @constant */
            platform: "windows";
            installMedia: components["schemas"]["ImageRef"];
            /** @constant */
            uefi: true;
            /** @constant */
            vtpm: true;
        };
        PermanentVmConfig: {
            /** @enum {unknown} */
            architecture: "aarch64" | "x86_64";
            resources: components["schemas"]["PermanentResourceAmounts"];
            boot: components["schemas"]["PermanentVmBoot"];
            volumes: components["schemas"]["VolumeRef"][];
            secrets: components["schemas"]["SecretRef"][];
        };
        /** @enum {unknown} */
        PermanentRestartPolicy: "always" | "on_failure" | "never";
        PermanentHealthCheck: {
            port: string;
            intervalSeconds: number;
            timeoutSeconds: number;
            failureThreshold: number;
            /** @default 2 */
            successThreshold?: number;
        };
        PermanentServicePort: {
            name: string;
            port: number;
        };
        PermanentContainer: {
            name: string;
            image: components["schemas"]["ImageRef"];
            resources: components["schemas"]["PermanentResourceAmounts"];
            ports: components["schemas"]["PermanentServicePort"][];
            healthCheck?: components["schemas"]["PermanentHealthCheck"] | null;
            restartPolicy: components["schemas"]["PermanentRestartPolicy"];
            volumes: components["schemas"]["VolumeRef"][];
            secrets: components["schemas"]["SecretRef"][];
            /** @description Replaces the image's Entrypoint and drops its Cmd, so only args follow it. Omit it to keep the image's Entrypoint. The first item is the absolute, normalized executable path of at most 256 bytes. Together with args, at most 64 items, each at most 4096 bytes without NUL, and at most 16384 bytes in total. */
            command?: string[];
            /** @description Replaces the image's Cmd. With command, these are the only arguments. Without command, args alone keep the image's Entrypoint; omit it to keep the image's Cmd, and an empty list removes it. The process is the resulting entrypoint followed by its arguments, and the host refuses it unless its first item is an absolute executable within the same bounds. */
            args?: string[];
        };
        /** @description Tenant quota counts declared resources. Isolated placements provisionally add 100 millicores and 128 MiB per replica to the node ledger. */
        PermanentServiceConfig: {
            /** @enum {unknown} */
            architecture: "aarch64" | "x86_64";
            containers: components["schemas"]["PermanentContainer"][];
            /** @description Desired count. Scale-down retires highest ordinals first and retains reservations pending proof. A service with writable volumes is limited to one replica. */
            replicas: number;
        };
        PermanentRouteConfig: {
            listener: {
                /** @constant */
                kind: "https";
                /** @description An exact DNS name. Input is limited to 1024 UTF-8 bytes and the canonical IDNA name to 242 bytes. */
                hostname: string;
            } | {
                /** @constant */
                kind: "tcp";
                port: number;
            };
            backend: {
                /** @constant */
                kind: "service";
                serviceId: components["schemas"]["Id"];
                port: string;
            } | {
                /** @constant */
                kind: "environment";
                requestId: components["schemas"]["Id"];
                port: number;
            };
            /** @enum {unknown} */
            audience: "public" | "project_members" | "mesh_only";
        };
        /** @enum {unknown} */
        PermanentState: "desired" | "deleting";
        /** @enum {unknown} */
        PermanentReplicaState: "starting" | "ready" | "not_ready" | "stopped" | "uncertain";
        /**
         * @description Why no host can take a service replica. See docs/core/containers.md.
         * @enum {unknown}
         */
        PlacementBlockReason: "no_eligible_host" | "tenancy_not_dedicated" | "platform_unsupported" | "role_missing" | "host_joining" | "host_removed" | "host_fenced" | "host_draining" | "host_not_enrolled" | "mesh_admission_missing" | "project_network_pool_exhausted" | "project_host_slices_exhausted" | "project_host_addresses_exhausted" | "host_project_network_limit" | "project_network_cleanup_pending" | "volume_host_mismatch" | "capacity_held" | "architecture_mismatch" | "insufficient_budget" | "image_source_not_allowed" | "images_unresolved" | "volume_unavailable";
        /** @description Derived from committed state when the service is read. */
        RemotePlacementStep: {
            /** @constant */
            state: "pending";
        } | {
            /** @constant */
            state: "placed";
            nodeId: components["schemas"]["Id"];
        } | {
            /** @constant */
            state: "blocked";
            reason: components["schemas"]["PlacementBlockReason"];
        };
        ServiceReplicaSteps: {
            replica: number;
            remotePlacement: components["schemas"]["RemotePlacementStep"];
        };
        VolumeBytes: number;
        VolumePlacement: {
            /** @constant */
            kind: "local";
            nodeId: components["schemas"]["Id"];
        } | {
            /** @constant */
            kind: "scheduled";
        } | {
            /** @constant */
            kind: "replicated";
            copies: number;
        };
        VolumeSpec: {
            sizeBytes: components["schemas"]["VolumeBytes"];
            placement: components["schemas"]["VolumePlacement"];
        };
        VolumeGrow: {
            sizeBytes: components["schemas"]["VolumeBytes"];
        };
        VolumeRecoveryInput: {
            copyId: components["schemas"]["Id"];
            epoch: components["schemas"]["Version"];
        };
        VolumeRecovery: {
            copyId: components["schemas"]["Id"];
            epoch: components["schemas"]["Version"];
            stale: boolean;
            held: boolean;
        };
        /** @enum {string} */
        VolumeState: "desired" | "deleting";
        /**
         * @description Allocation pending waits for the storage host allocator to plan and commit a copy. Engine refused and stale copy are recovery conditions.
         * @enum {string}
         */
        VolumeCondition: "allocation_pending" | "provision_pending" | "growth_pending" | "deletion_pending" | "attachment_pending" | "detach_unconfirmed" | "unavailable" | "engine_refused" | "stale_copy";
        VolumeObservation: {
            copyId: components["schemas"]["Id"];
            sizeBytes: components["schemas"]["VolumeBytes"] | null;
            attached: boolean;
        };
        VolumeResource: {
            id: components["schemas"]["Id"];
            project: components["schemas"]["ProjectScope"];
            version: components["schemas"]["Version"];
            generation: components["schemas"]["Version"];
            spec: components["schemas"]["VolumeSpec"];
            state: components["schemas"]["VolumeState"];
            observed: components["schemas"]["VolumeObservation"] | null;
            conditions: components["schemas"]["VolumeCondition"][];
        };
        VolumePage: {
            items: components["schemas"]["VolumeResource"][];
            nextCursor: components["schemas"]["Cursor"] | null;
            watchCursor: components["schemas"]["Cursor"] | null;
        };
        /** @enum {unknown} */
        PermanentConditionType: "reference_unresolved" | "volume_not_ready" | "volume_writer_busy" | "volume_detach_held" | "publication_pending" | "readiness_pending" | "not_ready" | "host_uncertain" | "management_drift" | "deletion_pending" | "scaling_down" | "placement_blocked";
        PermanentCondition: {
            type: components["schemas"]["PermanentConditionType"];
            reason: string;
            message?: string;
            choices?: string[];
        };
        PermanentWriteReceipt: {
            version: components["schemas"]["Version"];
        };
        PermanentPatch: {
            /** @description RFC 7396 merge patch on the stored spec. Omitted keys are preserved, null removes an optional key and arrays are replaced in full. */
            spec: Record<string, never>;
            manager?: components["schemas"]["PermanentWriteManager"];
        };
        PermanentReplicaReport: {
            permitId: components["schemas"]["Version"];
            replica: number;
            generation: components["schemas"]["Version"];
            sequence: components["schemas"]["Version"];
            state: components["schemas"]["PermanentReplicaState"];
            exits: number;
            restarts: number;
            stopEvidence: ("exit_confirmed" | "absence_confirmed") | null;
        };
        PermanentManagement: {
            manager: components["schemas"]["PermanentWriteManager"];
        };
        VmSpec: {
            /** @constant */
            schemaVersion: 1;
            name: string;
            workload: {
                /** @constant */
                kind: "vm";
                config: components["schemas"]["PermanentVmConfig"];
            };
        };
        VmWrite: {
            spec: components["schemas"]["VmSpec"];
            manager?: components["schemas"]["PermanentWriteManager"];
        };
        VmResource: {
            id: components["schemas"]["Id"];
            project: components["schemas"]["PermanentProjectScope"];
            spec: components["schemas"]["VmSpec"];
            version: components["schemas"]["Version"];
            generation: components["schemas"]["Version"];
            state: components["schemas"]["PermanentState"];
            managedBy: components["schemas"]["PermanentManager"];
            drift: components["schemas"]["PermanentManager"] | null;
            observed: components["schemas"]["PermanentReplicaReport"][];
            conditions: components["schemas"]["PermanentCondition"][];
        };
        VmPage: {
            items: components["schemas"]["VmResource"][];
            nextCursor: components["schemas"]["Cursor"] | null;
            watchCursor: components["schemas"]["Cursor"];
        };
        ServiceSpec: {
            /** @constant */
            schemaVersion: 1;
            name: string;
            workload: {
                /** @constant */
                kind: "service";
                config: components["schemas"]["PermanentServiceConfig"];
            };
        };
        ServiceWrite: {
            spec: components["schemas"]["ServiceSpec"];
            manager?: components["schemas"]["PermanentWriteManager"];
        };
        HostnameLimits: {
            /** @default 16 */
            projectHostnames: number;
            /** @default 256 */
            hostnameConnectionsPerNode: number;
            /** @default 4 */
            projectOrdersPerDay: number;
            /** @default 20 */
            installationOrdersPerDay: number;
        };
        SharedWebListeners: {
            addresses: components["schemas"]["IngressAddress"][];
            ports: (80 | 443)[];
        };
        ClaimHostname: {
            routeGeneration: components["schemas"]["Version"];
            nodes: components["schemas"]["Id"][];
        };
        /** @enum {unknown} */
        HostnameState: "pending" | "verified" | "active" | "withdrawing" | "released";
        HostnameVerification: {
            generation: components["schemas"]["Version"];
            observedAt: components["schemas"]["Timestamp"];
            verifier: {
                nodeId: components["schemas"]["Id"];
                incarnation: components["schemas"]["Version"];
            };
            /** @enum {unknown} */
            result: "matched" | "token_missing" | "lookup_failed" | "lookup_timed_out" | "answer_limit_exceeded" | "invalid_answer" | "hostname_unavailable";
        };
        HostnameStatus: {
            routeId: components["schemas"]["Id"];
            /** @description Canonical absolute DNS name without the trailing dot. */
            hostname: string;
            generation: components["schemas"]["Version"];
            state: components["schemas"]["HostnameState"];
            verification: components["schemas"]["HostnameVerification"] | null;
            /** @description Absolute TXT record owner with the _canaveral prefix and without the trailing dot. */
            txtName: string;
            txtValue: string;
            nodes: components["schemas"]["Id"][];
            readyNodes: components["schemas"]["Id"][];
            certificate: components["schemas"]["HostnameCertificateStatus"];
        };
        HostnameCertificateStatus: {
            /** @enum {unknown} */
            state: "not_requested" | "issuing" | "ready" | "renewing" | "expired" | "failed" | "withdrawing";
            /** @description Expiry of the last stored certificate in Unix seconds. */
            expiresAt: number | null;
            /** @description Committed start time of the last certificate attempt in Unix seconds. */
            lastAttemptAt: number | null;
            /** @enum {unknown} */
            failureReason: null | "cancelled" | "proof_recheck_failed" | "creation_uncertain" | "order_rejected" | "challenge_timed_out" | "validation_rejected" | "finalisation_rejected" | "certificate_rejected" | "hostname_wrapping_key_unavailable";
            /**
             * @description The control leader's wrapping-key issue while certificate work is paused.
             * @enum {unknown}
             */
            wrappingKeyIssue?: "missing" | "mismatch";
        };
        IngressLimits: {
            projectRoutes: number;
            projectConnections: number;
            nodeListeners: number;
            nodeConnections: number;
            /** @description Values below four are refused with ingress_refresh_rate_too_low. */
            nodeRefreshesPerFiveSeconds: number;
            /** @default 60 */
            connectionIdleSeconds?: number;
        };
        /** @description Exact IPv4 or IPv6 listener address. Wildcard, loopback and project or mesh addresses are excluded. */
        IngressAddress: string;
        IngressAddresses: {
            addresses: components["schemas"]["IngressAddress"][];
        };
        IngressDelegation: {
            ranges: {
                first: number;
                last: number;
            }[];
        };
        IngressPermission: {
            allowed: boolean;
        };
        IngressPublish: {
            routeGeneration: components["schemas"]["Version"];
            binds: {
                nodeId: components["schemas"]["Id"];
                addresses: components["schemas"]["IngressAddress"][];
            }[];
        };
        IngressStatus: {
            routeId: components["schemas"]["Id"];
            port: number | null;
            claimGeneration: components["schemas"]["Version"] | null;
            /** @enum {unknown} */
            state: "inert" | "pending" | "serving" | "withdrawing";
            /** @enum {unknown} */
            reason: "publication_required" | "listener_pending" | "backend_unresolved" | "no_ready_replica" | "node_unavailable" | "node_binding_withdrawn" | "bind_address_revoked" | "delegation_revoked" | "withdrawal_pending" | "serving" | "project_connection_share_exhausted" | "node_connection_limit_exhausted" | "connection_share_pending" | "descriptor_limit_insufficient" | "listener_address_in_use";
        };
        ServiceResource: {
            /** @description Publication placement and the current reason for withheld traffic on a single-resource read. */
            ingressRoutes?: components["schemas"]["IngressStatus"][];
            id: components["schemas"]["Id"];
            project: components["schemas"]["PermanentProjectScope"];
            spec: components["schemas"]["ServiceSpec"];
            version: components["schemas"]["Version"];
            generation: components["schemas"]["Version"];
            state: components["schemas"]["PermanentState"];
            managedBy: components["schemas"]["PermanentManager"];
            drift: components["schemas"]["PermanentManager"] | null;
            observed: components["schemas"]["PermanentReplicaReport"][];
            conditions: components["schemas"]["PermanentCondition"][];
            /** @description Present on a single service read while the service is desired. Absent from pages, watch events and write responses. */
            replicaSteps?: components["schemas"]["ServiceReplicaSteps"][];
            /** @description Present on a single service read with the output query parameter. Each desired replica slot has a host-local output state. A slot without a placement or with a confirmed missing tail reports tail_gone. */
            replicaOutput?: components["schemas"]["ServiceReplicaOutput"][];
        };
        ServiceReplicaOutput: {
            replica: number;
            /** @enum {unknown} */
            state: "running" | "exited";
            members: components["schemas"]["ServiceMemberOutput"][];
        } | {
            replica: number;
            /** @enum {unknown} */
            state: "tail_gone" | "host_unreachable" | "output_busy";
        };
        ServiceMemberOutput: {
            member: string;
            stdout: components["schemas"]["ServiceStreamTail"];
            stderr: components["schemas"]["ServiceStreamTail"];
        };
        ServiceStreamTail: {
            /** @description Up to 4 KiB of UTF-8 after terminal control escaping. */
            text: string;
            /** @description Older bytes or an incomplete UTF-8 fragment were dropped. */
            truncated: boolean;
        };
        ServicePage: {
            items: components["schemas"]["ServiceResource"][];
            nextCursor: components["schemas"]["Cursor"] | null;
            watchCursor: components["schemas"]["Cursor"];
        };
        RouteSpec: {
            /** @constant */
            schemaVersion: 1;
            name: string;
            workload: {
                /** @constant */
                kind: "route";
                config: components["schemas"]["PermanentRouteConfig"];
            };
        };
        RouteWrite: {
            spec: components["schemas"]["RouteSpec"];
            manager?: components["schemas"]["PermanentWriteManager"];
        };
        RouteResource: {
            /** @description Publication placement and the current reason for withheld traffic on a single-resource read. */
            ingressRoutes?: components["schemas"]["IngressStatus"][];
            id: components["schemas"]["Id"];
            project: components["schemas"]["PermanentProjectScope"];
            spec: components["schemas"]["RouteSpec"];
            version: components["schemas"]["Version"];
            generation: components["schemas"]["Version"];
            state: components["schemas"]["PermanentState"];
            managedBy: components["schemas"]["PermanentManager"];
            drift: components["schemas"]["PermanentManager"] | null;
            observed: components["schemas"]["PermanentReplicaReport"][];
            conditions: components["schemas"]["PermanentCondition"][];
        };
        RoutePage: {
            items: components["schemas"]["RouteResource"][];
            nextCursor: components["schemas"]["Cursor"] | null;
            watchCursor: components["schemas"]["Cursor"];
        };
        PermanentResourceAmounts: {
            cpuMillicores: number;
            memoryBytes: number;
            diskBytes: number;
            gpuMemoryBytes: number;
        };
        PermanentProjectScope: {
            organisationId: components["schemas"]["Id"];
            projectId: components["schemas"]["Id"];
        };
        /** @enum {unknown} */
        EphemeralKind: "linux_sandbox" | "desktop" | "mobile_device" | "browser_session";
        /** @enum {unknown} */
        EphemeralState: "waiting" | "admitted" | "ready" | "released" | "expired" | "preemption_notice" | "preempted" | "destroyed" | "cancelled" | "deadline_passed" | "refused";
        EphemeralSpec: {
            kind: components["schemas"]["EphemeralKind"];
            image: string;
            imageSource: components["schemas"]["EphemeralImageSource"];
            architecture: string;
            /** @enum {unknown} */
            workloadKind: "general" | "macos_guest" | "ios_simulator";
            resources: components["schemas"]["ResourceAmounts"];
            durationSeconds: number;
            access: components["schemas"]["EphemeralNetworkAccess"];
            priority: number;
            preemptible: boolean;
            queueDeadline: components["schemas"]["Timestamp"];
        };
        EphemeralSubmit: {
            kind: components["schemas"]["EphemeralKind"];
            image: string;
            imageSource: components["schemas"]["EphemeralImageSource"];
            architecture: string;
            /** @enum {unknown} */
            workloadKind: "general" | "macos_guest" | "ios_simulator";
            resources: components["schemas"]["ResourceAmounts"];
            durationSeconds: number;
            access: components["schemas"]["EphemeralNetworkAccess"];
            priority: number;
            preemptible: boolean;
            /** @description Defaults to the effective queue lifetime limit. */
            queueTtlSeconds?: number;
        };
        /** @enum {unknown} */
        EphemeralImageSource: "installation" | "registry";
        EphemeralNetworkAccess: ("internet" | "project_services" | "tunnel")[];
        EphemeralCapacity: {
            count: number;
            resources: components["schemas"]["ResourceAmounts"];
        };
        EphemeralPolicy: {
            waiting: components["schemas"]["EphemeralCapacity"];
            held: components["schemas"]["EphemeralCapacity"];
            maxSize: components["schemas"]["ResourceAmounts"];
            maxLifetimeSeconds: number;
            maxQueueSeconds: number;
            imageSources: components["schemas"]["EphemeralImageSource"][];
            networkAccess: components["schemas"]["EphemeralNetworkAccess"];
        };
        EphemeralPolicyImpact: {
            waitingOverLimit: number;
            /** @description Permanent slots and admitted ephemeral leases when combined held usage exceeds policy. */
            heldOverLimit: number;
        };
        /** @description Durable request. A refused submission returns this resource with a refusal reason. */
        EphemeralRequest: {
            id: components["schemas"]["Id"];
            generation: components["schemas"]["EphemeralGenerationNumber"];
            project: components["schemas"]["ProjectScope"];
            spec: components["schemas"]["EphemeralSpec"];
            createdAt: components["schemas"]["Timestamp"];
            version: components["schemas"]["Version"];
            state: components["schemas"]["EphemeralState"];
            /** @enum {unknown} */
            refusal: "ephemeral_quota" | "ephemeral_policy_denied" | "ephemeral_unsatisfiable" | null;
            lease: components["schemas"]["EphemeralLease"] | null;
        };
        EphemeralLease: {
            id: components["schemas"]["Id"];
            admittedAt: components["schemas"]["Timestamp"];
            deadline: components["schemas"]["Timestamp"];
            maxDeadline: components["schemas"]["Timestamp"];
            noticeDeadline: components["schemas"]["Timestamp"] | null;
            /** @enum {unknown} */
            endedAs: "released" | "expired" | "preempted" | "failed" | null;
            fenced: boolean;
        };
        EphemeralRenew: {
            /** @description Nominal remaining lease duration at apply time. With the issuer margin, it must extend the deadline within its lifetime limit. */
            ttlSeconds: number;
            generation: components["schemas"]["EphemeralGenerationNumber"];
        };
        /** @description Names the request generation the command acts on. */
        EphemeralGeneration: {
            generation: components["schemas"]["EphemeralGenerationNumber"];
        };
        /** @description Identifies one request among all the project has submitted under any request ID. Generations start at 1 and are never reused. A cancel, renew or release naming another generation than the request's current one returns ephemeral_transition and changes nothing. */
        EphemeralGenerationNumber: number;
        EphemeralPage: {
            items: components["schemas"]["EphemeralRequest"][];
            nextCursor: components["schemas"]["Cursor"] | null;
            watchCursor: null;
        };
        EphemeralPlacement: {
            fits: boolean;
            /** @enum {unknown} */
            reason: "ephemeral_transition" | "ephemeral_quota" | "unavailable" | null;
        };
        EphemeralQueue: {
            waiting: number;
        };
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
            /** @description Maximum logical bytes contributed to volume copies. Omission disables contribution. */
            volumeBytes?: number;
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
            /** @description The answering node's observed replication progress and promotion blockers. */
            progress: {
                nodeId: components["schemas"]["Id"];
                matched: components["schemas"]["ControlLogPosition"] | null;
                applied: components["schemas"]["ControlLogPosition"] | null;
                lastContactAgeMillis: number | null;
                /** @enum {unknown} */
                promotionBlocker: "configuration_changing" | "unknown_progress" | "enrolment_not_applied" | "behind_leader" | null;
            }[];
            awaitingConfirmation: {
                nodeId: components["schemas"]["Id"];
                lastConfirmed: components["schemas"]["ControlSetConfirmation"] | null;
            }[];
            pending: null | {
                operationId: components["schemas"]["Id"];
                intentPosition: components["schemas"]["ControlLogPosition"];
                expectedRevision: components["schemas"]["ControlLogPosition"];
                jointRevision: components["schemas"]["ControlLogPosition"] | null;
                checkpointRequired?: components["schemas"]["ControlLogPosition"];
                /** @description The answering node's latest failed archive attempt for this position. */
                archiveFailure?: {
                    position: components["schemas"]["ControlLogPosition"];
                    reason: string;
                    missingSigners: {
                        [key: string]: string;
                    };
                };
                /** @enum {unknown} */
                kind: "add_learner" | "remove_learner" | "transition_voters" | "update_endpoints" | "retire_leaf_pin";
                nodes: components["schemas"]["Id"][];
            };
        };
        ControlMembershipRequest: {
            /** @constant */
            action: "archive";
            position: components["schemas"]["ControlLogPosition"];
        } | {
            /** @constant */
            action: "prepare";
            expectedRevision: components["schemas"]["ControlLogPosition"];
            change: components["schemas"]["ControlMembershipChange"];
        } | {
            /** @constant */
            action: "apply";
            expectedRevision: components["schemas"]["ControlLogPosition"];
        } | {
            /** @constant */
            action: "withdraw";
            intentPosition: components["schemas"]["ControlLogPosition"];
        };
        ControlPeerIdentity: {
            installation_id: components["schemas"]["Id"];
            node_id: components["schemas"]["Id"];
            incarnation: components["schemas"]["Version"];
            epoch: components["schemas"]["Version"];
        };
        ControlEndpoints: {
            replication: string[];
            enrolment: string[];
            api: string | null;
        };
        ControlLeafSpki: number[] | null;
        ControlMembershipChange: {
            AddLearner?: {
                peer: {
                    identity: components["schemas"]["ControlPeerIdentity"];
                    addresses: string[];
                };
                ca: components["schemas"]["PublicControlCa"];
                endpoints: string[];
                leaf_spki: components["schemas"]["ControlLeafSpki"];
            };
            RemoveLearner?: {
                identity: components["schemas"]["ControlPeerIdentity"];
            };
            UpdateEndpoints?: {
                identity: components["schemas"]["ControlPeerIdentity"];
                endpoints: components["schemas"]["ControlEndpoints"];
                leaf_spki?: components["schemas"]["ControlLeafSpki"];
            };
            Transition?: {
                voters: components["schemas"]["Id"][];
                departing: {
                    [key: string]: "Remove" | {
                        RetainLearner: {
                            keep_ca: boolean;
                        };
                    };
                };
            };
        };
        ControlMembershipReceipt: {
            operationId: components["schemas"]["Id"];
            position: components["schemas"]["ControlLogPosition"];
            withdrawn?: boolean;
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
             * @description Maximum number of simultaneous ordinary reservations on this node, which is every reservation except failover claims. Failover claims do not count toward it and are never refused by it; they remain subject to capacity, the failover reserve and the other admission checks.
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
            /** @description A node dedicated to one organisation runs that organisation's containers directly. It can become shared only once no such direct reservation remains, otherwise the change returns node_has_direct_reservations; drain the node first. It cannot be dedicated to another organisation while any reservation of a different organisation remains (node_has_reservations). */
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
        /** @description Unix seconds. Expiry and lease timestamps use the installation clock anchored to UTC at bootstrap. */
        Timestamp: number;
        Version: number;
        Name: string;
        /** @description Opaque cursor scoped to the authenticated principal, view and installation. */
        Cursor: string;
        /** @enum {string} */
        ErrorCode: "hostname_reserved" | "hostname_verification_limited" | "hostname_invalid" | "hostname_already_claimed" | "hostname_unavailable" | "hostname_proof_stale" | "hostname_limit" | "hostname_connection_limit" | "hostname_project_order_limit" | "hostname_installation_order_limit" | "hostname_order_not_due" | "hostname_order_transition" | "hostname_order_pending" | "shared_web_listener_required" | "shared_web_listener_in_use" | "ingress_invalid" | "ingress_already_published" | "ingress_refresh_rate_too_low" | "ingress_wildcard_address" | "ingress_loopback_address" | "ingress_mesh_address" | "ingress_project_address" | "ingress_address_denied" | "ingress_port_not_delegated" | "ingress_port_taken" | "ingress_route_limit" | "ingress_listener_limit" | "ingress_attachment_unavailable" | "host_project_network_limit" | "project_host_addresses_exhausted" | "project_host_slices_exhausted" | "project_network_pool_exhausted" | "project_network_cleanup_pending" | "ingress_node_unavailable" | "ingress_platform_unavailable" | "ingress_withdrawal_pending" | "ingress_claim_stale" | "volume_size_invalid" | "volume_shrink" | "volume_topology_unsupported" | "volume_quota" | "volume_contribution" | "volume_referenced" | "volume_not_ready" | "volume_writer_busy" | "volume_detach_held" | "volume_report_stale" | "volume_report_authority" | "lease_key_already_issued" | "lease_key_claim_raced" | "capability_not_found" | "capability_unsupported" | "capability_unavailable" | "capability_remote" | "capability_busy" | "capability_lease_ended" | "capability_channel_lost" | "capability_publish_uncertain" | "ssh_host_key_changed" | "invalid_path" | "permission_denied" | "conflict" | "limit_exceeded" | "display_size_exceeded" | "integrity_mismatch" | "cancelled" | "deadline_exceeded" | "io" | "invalid_request" | "unauthenticated" | "invalid_credentials" | "forbidden" | "origin_rejected" | "not_found" | "method_not_allowed" | "request_timeout" | "operation_conflict" | "control_membership_required" | "control_checkpoint_required" | "control_leaf_key_inactive" | "already_exists" | "first_owner_setup_complete" | "parent_not_empty" | "membership_fanout_exceeded" | "last_owner" | "cursor_expired" | "version_conflict" | "payload_too_large" | "unsupported_media_type" | "upgrade_required" | "precondition_required" | "receipt_quota_exceeded" | "rate_limited" | "certificate_change_forbidden" | "node_identity_in_use" | "untrusted_certificate_issuer" | "role_has_reservations" | "assignment_already_reserved" | "reservation_limit_exceeded" | "stale_incarnation" | "last_control_node" | "node_has_reservations" | "node_has_direct_reservations" | "node_not_active" | "no_eligible_node" | "node_affinity_mismatch" | "node_excluded" | "node_fenced" | "node_draining" | "node_over_committed" | "node_tenancy_mismatch" | "platform_mismatch" | "macos_guest_limit" | "preemption_required" | "no_role" | "architecture_mismatch" | "insufficient_cpu" | "insufficient_memory" | "insufficient_disk" | "insufficient_gpu_memory" | "insufficient_failover_reserve" | "failover_reserve_occupied" | "budget_cpu_exceeded" | "budget_memory_exceeded" | "budget_disk_exceeded" | "budget_gpu_memory_exceeded" | "invalid_failover_reserve" | "permanent_quota" | "permanent_busy" | "permanent_management_conflict" | "permanent_report_authority" | "permanent_report_stale" | "permanent_placement_stale" | "ephemeral_intent_conflict" | "ephemeral_transition" | "ephemeral_quota" | "ephemeral_clock_unavailable" | "service_clock_unavailable" | "hostname_wrapping_key_unavailable" | "ephemeral_policy_denied" | "ephemeral_unsatisfiable" | "ephemeral_admission_changed" | "internal" | "unavailable" | "voter_required" | "loss_retention_full" | "control_quorum_unavailable" | "control_leader_required" | "control_leader_address_unavailable" | "enrolment_unavailable";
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
            /** @description Operator diagnostics for a control membership request. */
            detail?: string;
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
        KeyAction: "project:read" | "ephemeral:use" | "permanent:write";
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
            /** @description The answering replica's held loss prefix and latest durable voter evidence. */
            lossRetention?: {
                /** @enum {string} */
                condition: "loss_retention_held";
                oldestRetainedSlot: number;
                resolvingSlot: number;
                entries: number;
                bytes: number;
                warningBytes: number;
                maxBytes: number;
                warning: boolean;
                votersWithoutProof: components["schemas"]["Id"][];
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
                windowsUefi?: boolean;
                windowsVtpm?: boolean;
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
            /** @description Expires after 12 hours plus the ten-second issuer margin on the installation clock. */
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
            /** @default 86400 */
            ttlSeconds?: number;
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
            /** @default 86400 */
            ttlSeconds?: number;
            /** @description Optional issuer label visible in the organisation's setup audit. Canaveral credential prefixes are reserved. */
            note?: components["schemas"]["Name"] | null;
        };
        FirstOwnerSetupPut: {
            /** @description Client-chosen ID for the new setup audit record. */
            id: components["schemas"]["Id"];
            token: components["schemas"]["SetupToken"];
            /** @default 86400 */
            ttlSeconds?: number;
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
            kind: "installation" | "node" | "organisation" | "organisation_member" | "project" | "project_member" | "project_key" | "setup_audit" | "ephemeral" | "vm" | "service" | "route" | "volume";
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
            resource: components["schemas"]["Installation"] | components["schemas"]["Node"] | components["schemas"]["Organisation"] | components["schemas"]["OrganisationMember"] | components["schemas"]["Project"] | components["schemas"]["ProjectMember"] | components["schemas"]["ProjectKey"] | components["schemas"]["SetupAudit"] | components["schemas"]["EphemeralRequest"] | components["schemas"]["VmResource"] | components["schemas"]["ServiceResource"] | components["schemas"]["RouteResource"] | components["schemas"]["VolumeResource"];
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
                    code?: "volume_size_invalid" | "invalid_request" | "invalid_path" | "ingress_invalid" | "ingress_refresh_rate_too_low" | "ingress_wildcard_address" | "ingress_loopback_address" | "ingress_mesh_address" | "ingress_project_address" | "ingress_address_denied" | "hostname_reserved" | "hostname_invalid";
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
                    code?: "volume_report_authority" | "forbidden" | "origin_rejected" | "certificate_change_forbidden" | "permission_denied" | "ingress_port_not_delegated";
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
                    code?: "not_found" | "capability_not_found";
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
                    code?: "volume_shrink" | "volume_topology_unsupported" | "volume_quota" | "volume_contribution" | "volume_referenced" | "volume_not_ready" | "volume_writer_busy" | "volume_detach_held" | "volume_report_stale" | "permanent_quota" | "permanent_busy" | "permanent_management_conflict" | "permanent_report_authority" | "permanent_report_stale" | "permanent_placement_stale" | "ephemeral_intent_conflict" | "ephemeral_transition" | "ephemeral_quota" | "ephemeral_policy_denied" | "ephemeral_unsatisfiable" | "ephemeral_admission_changed" | "operation_conflict" | "already_exists" | "first_owner_setup_complete" | "parent_not_empty" | "membership_fanout_exceeded" | "last_owner" | "stale_incarnation" | "last_control_node" | "control_membership_required" | "node_has_reservations" | "node_has_direct_reservations" | "node_identity_in_use" | "role_has_reservations" | "node_not_active" | "failover_reserve_occupied" | "lease_key_already_issued" | "conflict" | "cancelled" | "control_checkpoint_required" | "control_leaf_key_inactive" | "ingress_already_published" | "ingress_port_taken" | "ingress_route_limit" | "ingress_listener_limit" | "ingress_attachment_unavailable" | "host_project_network_limit" | "project_host_addresses_exhausted" | "project_host_slices_exhausted" | "project_network_pool_exhausted" | "project_network_cleanup_pending" | "ingress_node_unavailable" | "ingress_platform_unavailable" | "ingress_withdrawal_pending" | "ingress_claim_stale" | "hostname_already_claimed" | "hostname_unavailable" | "hostname_proof_stale" | "hostname_limit" | "hostname_connection_limit" | "hostname_project_order_limit" | "hostname_installation_order_limit" | "hostname_order_pending" | "hostname_order_not_due" | "hostname_order_transition" | "shared_web_listener_required" | "shared_web_listener_in_use";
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
                    code?: "cursor_expired" | "capability_lease_ended";
                };
            };
        };
        /** @description Resource version changed */
        Problem412: {
            headers: {
                /** @description Current resource version on authorized permanent and volume mutations. */
                ETag?: string;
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
        /** @description Invalid node budget or target capability refusal. */
        Problem422: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/problem+json": components["schemas"]["Problem"] & ({
                    /** @constant */
                    status?: 422;
                    /** @enum {unknown} */
                    code?: "budget_cpu_exceeded" | "budget_memory_exceeded" | "budget_disk_exceeded" | "budget_gpu_memory_exceeded" | "invalid_failover_reserve" | "capability_unsupported" | "limit_exceeded" | "display_size_exceeded" | "integrity_mismatch";
                } | {
                    /** @enum {unknown} */
                    code?: "budget_cpu_exceeded" | "budget_memory_exceeded" | "budget_disk_exceeded" | "budget_gpu_memory_exceeded" | "invalid_failover_reserve";
                } | {
                    /** @enum {unknown} */
                    code?: "capability_unsupported" | "limit_exceeded" | "display_size_exceeded" | "integrity_mismatch";
                });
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
                    code?: "receipt_quota_exceeded" | "rate_limited" | "capability_busy" | "hostname_verification_limited";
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
        /** @description The store, the clock required for ephemeral leases or service endpoints, or a capability session is unavailable, a lease claim should be retried, or the node holds no voter's authority for the write (`voter_required`). Retry with backoff; for `voter_required`, send the request to a control voter. */
        Problem503: {
            headers: {
                /** @description For lease_key_claim_raced or loss_retention_full, wait this many seconds and retry using the same Operation-Id. */
                "Retry-After"?: number;
                /** @description The committed leader's API address for a control_leader_required response. */
                "Canaveral-Leader"?: string;
                [name: string]: unknown;
            };
            content: {
                "application/problem+json": components["schemas"]["Problem"] & {
                    /** @constant */
                    status?: 503;
                    /** @enum {unknown} */
                    code?: "unavailable" | "ephemeral_clock_unavailable" | "service_clock_unavailable" | "capability_unavailable" | "capability_remote" | "capability_channel_lost" | "capability_publish_uncertain" | "lease_key_claim_raced" | "voter_required" | "loss_retention_full" | "control_quorum_unavailable" | "control_leader_required" | "control_leader_address_unavailable" | "hostname_wrapping_key_unavailable";
                };
            };
        };
        /** @description Target capability I/O failed */
        Problem502: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/problem+json": components["schemas"]["Problem"] & {
                    /** @constant */
                    status?: 502;
                    /** @enum {unknown} */
                    code?: "io" | "ssh_host_key_changed";
                };
            };
        };
        /** @description Capability deadline exceeded */
        Problem504: {
            headers: {
                [name: string]: unknown;
            };
            content: {
                "application/problem+json": components["schemas"]["Problem"] & {
                    /** @constant */
                    status?: 504;
                    /** @enum {unknown} */
                    code?: "deadline_exceeded";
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
    headers: {
        /** @description Current committed installation time. */
        LogicalTime: number;
        /** @description Absolute logical expiry or deadline. */
        LogicalExpiry: number;
        /** @description Seconds until expiry, floored at zero. */
        RemainingSeconds: number;
    };
    pathItems: never;
}
export type $defs = Record<string, never>;
export interface operations {
    issueLeaseKey: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
                requestId: components["schemas"]["Id"];
                leaseId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["EphemeralGeneration"];
            };
        };
        responses: {
            /** @description The current key must be kept private. A successful retry returns a newly generated key. */
            201: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["IssuedLeaseKey"];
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
    getCapabilities: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
                requestId: components["schemas"]["Id"];
                leaseId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Agent contract version, supported operations and limits. */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["TargetCapabilities"];
                };
            };
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            410: components["responses"]["Problem410"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    invokeCapability: {
        parameters: {
            query?: never;
            header?: {
                /** @description Required for Lifecycle start, stop and restart. */
                "Operation-Id"?: components["schemas"]["Id"];
            };
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
                requestId: components["schemas"]["Id"];
                leaseId: components["schemas"]["Id"];
                capabilityOperation: "files.list" | "files.stat" | "files.read" | "files.write" | "files.upload" | "files.download" | "files.delete" | "terminal.open" | "terminal.attach" | "terminal.resize" | "terminal.write" | "terminal.reconnect" | "terminal.close" | "commands.run" | "commands.inspect" | "commands.cancel" | "display.open" | "display.frames" | "display.close" | "input.pointer" | "input.keys" | "input.text" | "input.gestures" | "accessibility.tree" | "accessibility.query" | "accessibility.act" | "apps.install" | "apps.launch" | "apps.terminate" | "apps.list" | "network.tunnel" | "network.forward" | "lifecycle.start" | "lifecycle.stop" | "lifecycle.restart" | "lifecycle.snapshot" | "lifecycle.restore";
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["CapabilityCall"];
            };
        };
        responses: {
            /** @description The contract-specific JSON result. */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": unknown;
                };
            };
            400: components["responses"]["Problem400"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            422: components["responses"]["Problem422"];
            426: components["responses"]["Problem426"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            502: components["responses"]["Problem502"];
            503: components["responses"]["Problem503"];
            504: components["responses"]["Problem504"];
        };
    };
    streamCapabilities: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
                requestId: components["schemas"]["Id"];
                leaseId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description WebSocket upgrade accepted. */
            101: {
                headers: {
                    [name: string]: unknown;
                };
                content?: never;
            };
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            426: components["responses"]["Problem426"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    listVolumes: {
        parameters: {
            query?: {
                /** @description nextCursor of the previous page, omitted for the first page. */
                cursor?: components["parameters"]["ListCursor"];
                limit?: components["parameters"]["Limit"];
            };
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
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
                    "application/json": components["schemas"]["VolumePage"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    getVolume: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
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
                    "application/json": components["schemas"]["VolumeResource"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    createVolume: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["VolumeSpec"];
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
                    "application/json": components["schemas"]["VolumeResource"] | components["schemas"]["PermanentWriteReceipt"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    deleteVolume: {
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
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Deletion recorded. The resource remains visible until removal is confirmed. */
            200: {
                headers: {
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["VolumeResource"] | components["schemas"]["PermanentWriteReceipt"];
                };
            };
            /** @description The volume had no provisioned copy or outstanding engine operation and was deleted. */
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
            410: components["responses"]["Problem410"];
            412: components["responses"]["Problem412"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    growVolume: {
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
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["VolumeGrow"];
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
                    "application/json": components["schemas"]["VolumeResource"] | components["schemas"]["PermanentWriteReceipt"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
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
    getVolumeRecovery: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Recovery status */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["VolumeRecovery"];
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
    clearVolumeHold: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["VolumeRecoveryInput"];
            };
        };
        responses: {
            /** @description Recovery action recorded */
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
    discardVolumeCopy: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["VolumeRecoveryInput"];
            };
        };
        responses: {
            /** @description Recovery action recorded */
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
    listVms: {
        parameters: {
            query?: {
                /** @description nextCursor of the previous page, omitted for the first page. */
                cursor?: components["parameters"]["ListCursor"];
                limit?: components["parameters"]["Limit"];
            };
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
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
                    "application/json": components["schemas"]["VmPage"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    getVm: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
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
                    "application/json": components["schemas"]["VmResource"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    createVm: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["VmWrite"];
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
                    "application/json": components["schemas"]["VmResource"] | components["schemas"]["PermanentWriteReceipt"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    deleteVm: {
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
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Deletion recorded. The resource remains visible until removal is confirmed. */
            200: {
                headers: {
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["VmResource"] | components["schemas"]["PermanentWriteReceipt"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            412: components["responses"]["Problem412"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    editVm: {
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
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["PermanentPatch"];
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
                    "application/json": components["schemas"]["VmResource"] | components["schemas"]["PermanentWriteReceipt"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            412: components["responses"]["Problem412"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    manageVm: {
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
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["PermanentManagement"];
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
                    "application/json": components["schemas"]["VmResource"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            412: components["responses"]["Problem412"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    listServices: {
        parameters: {
            query?: {
                /** @description nextCursor of the previous page, omitted for the first page. */
                cursor?: components["parameters"]["ListCursor"];
                limit?: components["parameters"]["Limit"];
            };
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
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
                    "application/json": components["schemas"]["ServicePage"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    getService: {
        parameters: {
            query?: {
                /** @description Request bounded host-local output and select which tail to prefer for each replica. Omit this parameter to skip the host read. */
                output?: "last_exit" | "running";
            };
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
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
                    "application/json": components["schemas"]["ServiceResource"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    createService: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["ServiceWrite"];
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
                    "application/json": components["schemas"]["ServiceResource"] | components["schemas"]["PermanentWriteReceipt"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    deleteService: {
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
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Deletion recorded. The resource remains visible until removal is confirmed. */
            200: {
                headers: {
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ServiceResource"] | components["schemas"]["PermanentWriteReceipt"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            412: components["responses"]["Problem412"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    editService: {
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
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["PermanentPatch"];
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
                    "application/json": components["schemas"]["ServiceResource"] | components["schemas"]["PermanentWriteReceipt"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            412: components["responses"]["Problem412"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    manageService: {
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
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["PermanentManagement"];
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
                    "application/json": components["schemas"]["ServiceResource"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            412: components["responses"]["Problem412"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    listRoutes: {
        parameters: {
            query?: {
                /** @description nextCursor of the previous page, omitted for the first page. */
                cursor?: components["parameters"]["ListCursor"];
                limit?: components["parameters"]["Limit"];
            };
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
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
                    "application/json": components["schemas"]["RoutePage"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    getRoute: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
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
                    "application/json": components["schemas"]["RouteResource"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    createRoute: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["parameters"]["organisationId"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["RouteWrite"];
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
                    "application/json": components["schemas"]["RouteResource"] | components["schemas"]["PermanentWriteReceipt"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    deleteRoute: {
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
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Deletion recorded. The resource remains visible until removal is confirmed. */
            200: {
                headers: {
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["RouteResource"] | components["schemas"]["PermanentWriteReceipt"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            412: components["responses"]["Problem412"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    editRoute: {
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
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["PermanentPatch"];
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
                    "application/json": components["schemas"]["RouteResource"] | components["schemas"]["PermanentWriteReceipt"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            412: components["responses"]["Problem412"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    manageRoute: {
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
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["PermanentManagement"];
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
                    "application/json": components["schemas"]["RouteResource"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            412: components["responses"]["Problem412"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    listEphemeral: {
        parameters: {
            query?: {
                /** @description nextCursor of the previous page, omitted for the first page. */
                cursor?: components["parameters"]["ListCursor"];
                limit?: components["parameters"]["Limit"];
            };
            header?: never;
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    "Canaveral-Logical-Time": components["headers"]["LogicalTime"];
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["EphemeralPage"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    getEphemeral: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
                requestId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    "Canaveral-Logical-Time": components["headers"]["LogicalTime"];
                    "Canaveral-Expires-At": components["headers"]["LogicalExpiry"];
                    "Canaveral-Remaining-Seconds": components["headers"]["RemainingSeconds"];
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["EphemeralRequest"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    submitEphemeral: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
                requestId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["EphemeralSubmit"];
            };
        };
        responses: {
            /** @description Success */
            201: {
                headers: {
                    "Canaveral-Logical-Time": components["headers"]["LogicalTime"];
                    "Canaveral-Expires-At": components["headers"]["LogicalExpiry"];
                    "Canaveral-Remaining-Seconds": components["headers"]["RemainingSeconds"];
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["EphemeralRequest"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    cancelEphemeral: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
                requestId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["EphemeralGeneration"];
            };
        };
        responses: {
            /** @description Success */
            200: {
                headers: {
                    "Canaveral-Logical-Time": components["headers"]["LogicalTime"];
                    "Canaveral-Expires-At": components["headers"]["LogicalExpiry"];
                    "Canaveral-Remaining-Seconds": components["headers"]["RemainingSeconds"];
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["EphemeralRequest"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    renewEphemeral: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
                requestId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["EphemeralRenew"];
            };
        };
        responses: {
            /** @description Success */
            200: {
                headers: {
                    "Canaveral-Logical-Time": components["headers"]["LogicalTime"];
                    "Canaveral-Expires-At": components["headers"]["LogicalExpiry"];
                    "Canaveral-Remaining-Seconds": components["headers"]["RemainingSeconds"];
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["EphemeralRequest"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    releaseEphemeral: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
                requestId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["EphemeralGeneration"];
            };
        };
        responses: {
            /** @description Success */
            200: {
                headers: {
                    "Canaveral-Logical-Time": components["headers"]["LogicalTime"];
                    "Canaveral-Expires-At": components["headers"]["LogicalExpiry"];
                    "Canaveral-Remaining-Seconds": components["headers"]["RemainingSeconds"];
                    /** @description Strong, quoted resource version. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["EphemeralRequest"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    explainEphemeral: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
                requestId: components["schemas"]["Id"];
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
                    "application/json": components["schemas"]["EphemeralPlacement"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    getOrganisationEphemeralPolicy: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["schemas"]["Id"];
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
                    "application/json": components["schemas"]["EphemeralPolicy"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    setOrganisationEphemeralPolicy: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["EphemeralPolicy"];
            };
        };
        responses: {
            /** @description Policy stored. Counts report over-limit waiting requests and held slots. Held slots include permanent resources. */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["EphemeralPolicyImpact"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    getProjectEphemeralPolicy: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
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
                    "application/json": components["schemas"]["EphemeralPolicy"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    setProjectEphemeralPolicy: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["EphemeralPolicy"];
            };
        };
        responses: {
            /** @description Policy stored. Counts report over-limit waiting requests and held slots. Held slots include permanent resources. */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["EphemeralPolicyImpact"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    getOrganisationEphemeralCeiling: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["schemas"]["Id"];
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
                    "application/json": components["schemas"]["EphemeralPolicy"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    setOrganisationEphemeralCeiling: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["EphemeralPolicy"];
            };
        };
        responses: {
            /** @description Policy stored. Counts report over-limit waiting requests and held slots. Held slots include permanent resources. */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["EphemeralPolicyImpact"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    getEphemeralQueue: {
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
                    "application/json": components["schemas"]["EphemeralQueue"];
                };
            };
            400: components["responses"]["Problem400"];
            401: components["responses"]["Problem401"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            410: components["responses"]["Problem410"];
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    getHostnameLimits: {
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
                    "application/json": components["schemas"]["HostnameLimits"];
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
    setHostnameLimits: {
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
                "application/json": components["schemas"]["HostnameLimits"];
            };
        };
        responses: {
            /** @description Accepted */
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
    getSharedWebListeners: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                nodeId: components["schemas"]["Id"];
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
                    "application/json": components["schemas"]["SharedWebListeners"];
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
    setSharedWebListeners: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                nodeId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["SharedWebListeners"];
            };
        };
        responses: {
            /** @description Accepted */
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
    getHostname: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    /** @description Hostname claim generation. */
                    ETag: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["HostnameStatus"];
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
    claimHostname: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["ClaimHostname"];
            };
        };
        responses: {
            /** @description Success */
            200: {
                headers: {
                    /** @description Hostname claim generation. */
                    ETag: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["HostnameStatus"];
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
    withdrawHostname: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
                /** @description Strong ETag of the resource, including quotation marks. */
                "If-Match": components["parameters"]["IfMatch"];
            };
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Accepted */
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
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
    verifyHostname: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
                /** @description Strong ETag of the resource, including quotation marks. */
                "If-Match": components["parameters"]["IfMatch"];
            };
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    /** @description Hostname claim generation. */
                    ETag: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["HostnameStatus"];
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
    getIngressLimits: {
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
                    "application/json": components["schemas"]["IngressLimits"];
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
    setIngressLimits: {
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
                "application/json": components["schemas"]["IngressLimits"];
            };
        };
        responses: {
            /** @description Accepted */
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
    getIngressAddresses: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                nodeId: components["schemas"]["Id"];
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
                    "application/json": components["schemas"]["IngressAddresses"];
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
    setIngressAddresses: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                nodeId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["IngressAddresses"];
            };
        };
        responses: {
            /** @description Accepted */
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
    getIngressDelegation: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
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
                    "application/json": components["schemas"]["IngressDelegation"];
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
    setIngressDelegation: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["IngressDelegation"];
            };
        };
        responses: {
            /** @description Accepted */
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
    getIngressPermission: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
                projectMemberId: components["schemas"]["Id"];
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
                    "application/json": components["schemas"]["IngressPermission"];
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
    setIngressPermission: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
                projectMemberId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["IngressPermission"];
            };
        };
        responses: {
            /** @description Accepted */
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
    getIngressPublication: {
        parameters: {
            query?: never;
            header?: never;
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Success */
            200: {
                headers: {
                    /** @description Publication generation when a claim exists. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["IngressStatus"];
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
    publishIngress: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
            };
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody: {
            content: {
                "application/json": components["schemas"]["IngressPublish"];
            };
        };
        responses: {
            /** @description Success */
            200: {
                headers: {
                    /** @description Publication generation when a claim exists. */
                    ETag?: string;
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["IngressStatus"];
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
    withdrawIngress: {
        parameters: {
            query?: never;
            header: {
                /** @description Client-chosen operation UUID. Preserve it when retrying the same intent. */
                "Operation-Id": components["parameters"]["OperationId"];
                /** @description Strong ETag of the resource, including quotation marks. */
                "If-Match": components["parameters"]["IfMatch"];
            };
            path: {
                organisationId: components["schemas"]["Id"];
                projectId: components["schemas"]["Id"];
                resourceId: components["schemas"]["Id"];
            };
            cookie?: never;
        };
        requestBody?: never;
        responses: {
            /** @description Accepted */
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
            413: components["responses"]["Problem413"];
            415: components["responses"]["Problem415"];
            428: components["responses"]["Problem428"];
            429: components["responses"]["Problem429"];
            500: components["responses"]["Problem500"];
            503: components["responses"]["Problem503"];
        };
    };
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
    manageControlMembership: {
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
                "application/json": components["schemas"]["ControlMembershipRequest"];
            };
        };
        responses: {
            /** @description The committed phase position. */
            200: {
                headers: {
                    [name: string]: unknown;
                };
                content: {
                    "application/json": components["schemas"]["ControlMembershipReceipt"];
                };
            };
            400: components["responses"]["Problem400"];
            403: components["responses"]["Problem403"];
            404: components["responses"]["Problem404"];
            405: components["responses"]["Problem405"];
            408: components["responses"]["Problem408"];
            409: components["responses"]["Problem409"];
            413: components["responses"]["Problem413"];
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
                workloadKind?: "general" | "macos_guest" | "ios_simulator" | "windows_guest" | "isolated_service";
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
                    /** @description Current committed installation time. Present when setup was issued. */
                    "Canaveral-Logical-Time": components["headers"]["LogicalTime"];
                    /** @description Absolute logical expiry or deadline. Present when setup was issued. */
                    "Canaveral-Expires-At": components["headers"]["LogicalExpiry"];
                    /** @description Seconds until expiry */
                    "Canaveral-Remaining-Seconds": components["headers"]["RemainingSeconds"];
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
                    "Canaveral-Logical-Time": components["headers"]["LogicalTime"];
                    "Canaveral-Expires-At": components["headers"]["LogicalExpiry"];
                    "Canaveral-Remaining-Seconds": components["headers"]["RemainingSeconds"];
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
                    "Canaveral-Logical-Time": components["headers"]["LogicalTime"];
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
                    "Canaveral-Logical-Time": components["headers"]["LogicalTime"];
                    "Canaveral-Expires-At": components["headers"]["LogicalExpiry"];
                    "Canaveral-Remaining-Seconds": components["headers"]["RemainingSeconds"];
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
                    "Canaveral-Logical-Time": components["headers"]["LogicalTime"];
                    "Canaveral-Expires-At": components["headers"]["LogicalExpiry"];
                    "Canaveral-Remaining-Seconds": components["headers"]["RemainingSeconds"];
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
                    "Canaveral-Logical-Time": components["headers"]["LogicalTime"];
                    "Canaveral-Expires-At": components["headers"]["LogicalExpiry"];
                    "Canaveral-Remaining-Seconds": components["headers"]["RemainingSeconds"];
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
                    "Canaveral-Logical-Time": components["headers"]["LogicalTime"];
                    "Canaveral-Expires-At": components["headers"]["LogicalExpiry"];
                    "Canaveral-Remaining-Seconds": components["headers"]["RemainingSeconds"];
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
                    "Canaveral-Logical-Time": components["headers"]["LogicalTime"];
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
                    "Canaveral-Logical-Time": components["headers"]["LogicalTime"];
                    "Canaveral-Expires-At": components["headers"]["LogicalExpiry"];
                    "Canaveral-Remaining-Seconds": components["headers"]["RemainingSeconds"];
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
