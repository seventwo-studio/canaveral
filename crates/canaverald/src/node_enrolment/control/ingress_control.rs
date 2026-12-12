use super::*;
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct RefreshWindow {
    requests: BTreeMap<NodeActor, VecDeque<Instant>>,
}

impl RefreshWindow {
    fn admit(&mut self, node: NodeActor, now: Instant, limit: u16) -> bool {
        let age = Duration::from_millis(INGRESS_REFRESH_WINDOW_MILLIS);
        self.requests.retain(|_, times| {
            times
                .back()
                .is_some_and(|last| now.duration_since(*last) < age)
        });
        let times = self.requests.entry(node).or_default();
        while times
            .front()
            .is_some_and(|first| now.duration_since(*first) >= age)
        {
            times.pop_front();
        }
        if times.len() >= usize::from(limit) {
            return false;
        }
        times.push_back(now);
        true
    }
}

pub(super) async fn reply(
    services: Services<'_>,
    captured: &Cluster,
    chain: &[CertificateDer<'_>],
    request: ingress::Request,
) -> Result<ingress::Reply, Failure> {
    let store = services.store;
    let nonce = request.nonce();
    if nonce.is_nil() || !services.replicated {
        return Err(Failure::Api(ErrorCode::InvalidRequest));
    }
    let (leaf, intermediates) = chain.split_first().ok_or_else(crypto_error)?;
    let (subject, _) = captured.authenticate(leaf)?;
    captured
        .client_verifier()?
        .verify_client_cert(leaf, intermediates, UnixTime::now())
        .map_err(|_| Failure::Api(ErrorCode::InvalidCredentials))?;
    let node = subject.actor();
    if matches!(request, ingress::Request::Snapshot { .. }) {
        let limits = store
            .ingress_limits()
            .await
            .map_err(|_| Failure::Api(ErrorCode::Unavailable))?;
        if !services
            .limits
            .ingress
            .lock()
            .expect("ingress refresh budget")
            .admit(node, Instant::now(), limits.node_refreshes_per_five_seconds)
        {
            tracing::warn!(node = %node.node_id, "ingress projection refresh rate limited");
            return Err(Failure::Api(ErrorCode::RateLimited));
        }
    } else {
        Admission::node_request(&services.limits.ingress_withdrawals, node.node_id)?;
    }
    let cluster = cluster_for(store, true).await?;
    let (current, _) = cluster.authenticate(leaf)?;
    if current != subject
        || cluster.epoch != EPOCH
        || !cluster.authorities().contains(&services.ca.certificate)
    {
        return Err(Failure::Api(ErrorCode::Unavailable));
    }
    let host = cluster
        .nodes
        .iter()
        .find(|host| host.id == node.node_id)
        .ok_or_else(crypto_error)?;
    let mut certificate = None;
    let projection = match request {
        ingress::Request::Snapshot {
            observations,
            challenge_ack,
            ..
        } => {
            if !store.ephemeral_clock_available().await.unwrap_or(false) {
                return Err(Failure::Api(ErrorCode::ServiceClockUnavailable));
            }
            let Applied::IngressProjection(projection) = propose(
                store.as_ref(),
                services.signal,
                Actor::Node(node),
                Mutation::IssueIngressProjection {
                    node,
                    identity_revision: host.cluster.identity.revision,
                    observations,
                    challenge_ack,
                },
                None,
            )
            .await?
            else {
                return Err(crypto_error());
            };
            if !store.ephemeral_clock_available().await.unwrap_or(false) {
                return Err(Failure::Api(ErrorCode::ServiceClockUnavailable));
            }
            Some(projection)
        }
        ingress::Request::Certificate { listener, .. } => {
            if !store.ephemeral_clock_available().await.unwrap_or(false) {
                return Err(Failure::Api(ErrorCode::ServiceClockUnavailable));
            }
            let view = store
                .read(Query {
                    actor: Actor::Node(node),
                    at: 0,
                    kind: QueryKind::Hostname(HostnameQuery::IngressCertificate {
                        route: listener.route,
                        generation: listener.generation,
                        identity_revision: host.cluster.identity.revision,
                    }),
                })
                .await
                .map_err(|_| Failure::Api(ErrorCode::Unavailable))?
                .map_err(Failure::Api)?
                .value;
            let View::HostnameIngressCertificate { hostname, material } = view else {
                return Err(crypto_error());
            };
            let wrapping_key = private_file::hostname_wrapping_key(services.wrapping_key_file)
                .map_err(|code| {
                    tracing::debug!(
                        condition = "hostname_wrapping_key_unavailable",
                        issue = "missing",
                        "managed certificate delivery refused"
                    );
                    Failure::Api(code)
                })?;
            let wrapping_key = wrapping_key.check(store.as_ref()).await.map_err(|error| {
                tracing::debug!(condition = "hostname_wrapping_key_unavailable", %error, "managed certificate delivery refused");
                Failure::Api(ErrorCode::HostnameWrappingKeyUnavailable)
            })?;
            let private_key = wrapping_key
                .open_certificate(listener.route, &hostname, listener.generation, &material)
                .map_err(|_| Failure::Api(ErrorCode::HostnameWrappingKeyUnavailable))?;
            if !store.ephemeral_clock_available().await.unwrap_or(false) {
                return Err(Failure::Api(ErrorCode::ServiceClockUnavailable));
            }
            certificate = Some(ingress::CertificateDelivery {
                listener,
                hostname,
                certificate: material.certificate,
                chain_pem: material.chain_pem,
                private_key,
            });
            None
        }
        ingress::Request::Withdrawn { withdrawal, .. } => {
            let mutation = Mutation::ConfirmIngressWithdrawal {
                route: withdrawal.route,
                node,
                generation: withdrawal.generation,
                identity_revision: Some(host.cluster.identity.revision),
            };
            let fingerprint =
                Fingerprint::of(&serde_json::to_vec(&mutation).map_err(|_| crypto_error())?);
            let id = Uuid::from_bytes(fingerprint.bytes()[..16].try_into().expect("fixed length"));
            propose(
                store.as_ref(),
                services.signal,
                Actor::Node(node),
                mutation,
                Some(Operation { id, fingerprint }),
            )
            .await?;
            None
        }
    };
    Ok(ingress::Reply {
        nonce,
        recipient: subject,
        controller: services.ca.node,
        projection,
        certificate,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_limit_is_rolling_configurable_and_node_scoped() {
        let mut window = RefreshWindow::default();
        let node = NodeActor {
            node_id: Uuid::from_u128(1),
            incarnation: 1,
        };
        let other = NodeActor {
            node_id: Uuid::from_u128(2),
            incarnation: 1,
        };
        let now = Instant::now();
        assert!(window.admit(node, now, 2));
        assert!(window.admit(node, now + Duration::from_secs(4), 2));
        assert!(!window.admit(node, now + Duration::from_secs(4), 2));
        assert!(window.admit(other, now + Duration::from_secs(4), 2));
        assert!(window.admit(node, now + Duration::from_secs(5), 2));
        assert!(!window.admit(node, now + Duration::from_secs(5), 1));
    }
}
