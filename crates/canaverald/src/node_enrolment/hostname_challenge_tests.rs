use super::*;
use canaveral_domain::{
    Collection, HostnameChallengeResponse, HostnameOrderUpdate, HostnameProofResult,
    HostnameVerification, Object, PermanentKind, SharedWebListeners,
};
use canaverald::{
    acme::{
        self, AuthorityError, CertificateRequest, Directory, Http01, Observation, OrderAuthority,
        OrderLocator, Phase,
    },
    ingress::{ChallengeResponder, Clock, Horizon},
};
use std::future::Future;

#[derive(Default)]
struct FakeAuthority(AtomicU64);

impl OrderAuthority for FakeAuthority {
    async fn new_order(&self, _: &str) -> Result<OrderLocator, AuthorityError> {
        panic!("unexpected new order")
    }

    async fn inspect(&self, _: &OrderLocator, _: &str) -> Result<Observation, AuthorityError> {
        panic!("unexpected inspection")
    }

    async fn validate(
        &self,
        _: &OrderLocator,
        _: &str,
        _: &Http01,
        authorize: impl Future<Output = Result<(), AuthorityError>> + Send,
    ) -> Result<(), AuthorityError> {
        authorize.await?;
        self.0.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    async fn finalise(
        &self,
        _: &OrderLocator,
        _: &CertificateRequest,
        _: impl Future<Output = Result<(), AuthorityError>> + Send,
    ) -> Result<Phase, AuthorityError> {
        panic!("unexpected finalisation")
    }

    async fn download(&self, _: &OrderLocator, _: &str) -> Result<Option<String>, AuthorityError> {
        panic!("unexpected download")
    }
}

struct FixtureClock(Uuid);

impl Clock for FixtureClock {
    fn sample(&self) -> Option<(Uuid, u64)> {
        Some((self.0, 0))
    }
}

#[tokio::test]
async fn hostname_challenge_is_acknowledged_by_both_advertised_nodes_over_mtls() {
    let RenewalFixture {
        directory,
        store,
        listener,
        authority,
        operator,
        ..
    } = RenewalFixture::start().await;
    let endpoint = listener.local_addr().unwrap();
    let (stop, server) = serve_renewal_listener(
        listener,
        store.clone(),
        directory.path().to_owned(),
        Arc::new(renewal::Lane::new(OrdinaryRenewal::FixedEpoch)),
    );
    let trusted = [authority.certificate.clone()];
    let mut inventory = canaverald::inventory(directory.path(), true).await.unwrap();
    inventory.platform = HostPlatform::Linux;
    inventory.architecture = "aarch64".into();
    let mut nodes = Vec::new();
    for seed in [47, 48, 49] {
        nodes.push(
            tests::enrol_host(
                &store,
                operator,
                &inventory,
                endpoint,
                &trusted,
                [seed; 32],
                (canaveral_domain::HostRole::Ingress, None),
            )
            .await,
        );
    }
    let View::Clock(at) = store
        .read(Query {
            actor: Actor::Internal,
            at: 0,
            kind: QueryKind::Clock,
        })
        .await
        .unwrap()
        .unwrap()
        .value
    else {
        panic!("missing committed clock")
    };
    let (project, owner) =
        canaveral_domain::testing::hostname_project_fixture(store.as_ref(), at, operator, 501, 700)
            .await;
    let route = Object {
        collection: Collection::Permanent {
            project,
            resource_kind: PermanentKind::Route,
        },
        id: Uuid::from_u128(702),
    };
    let command = async |actor, if_match, mutation| {
        let operation = Some(Operation {
            id: Uuid::new_v4(),
            fingerprint: Fingerprint::of(&serde_json::to_vec(&mutation).unwrap()),
        });
        let proof = matches!(&mutation, Mutation::BeginHostnameOrder { .. })
            || matches!(&mutation, Mutation::UpdateHostnameOrder { update, .. } if update.requires_local_order_leader());
        let body = Command::V2(CommandV2 {
            actor,
            at,
            operation,
            if_match,
            mutation,
        });
        let Outcome::V1(applied) = if proof {
            let leader = store.leader_command_authority().await.unwrap();
            store
                .propose_leader_command(leader, body)
                .await
                .unwrap()
                .outcome
        } else {
            store.propose(body).await.unwrap()
        };
        applied
    };
    for ((_, leaf), address) in nodes.iter().zip(["192.0.2.1", "192.0.2.2", "192.0.2.3"]) {
        let node_id = leaf.subject.node_id;
        let addresses = vec![address.parse().unwrap()];
        assert_eq!(
            command(
                operator,
                None,
                Mutation::SetIngressAddresses {
                    node_id,
                    addresses: addresses.clone(),
                }
            )
            .await,
            Applied::Empty
        );
        assert_eq!(
            command(
                operator,
                None,
                Mutation::SetSharedWebListeners {
                    node_id,
                    listeners: SharedWebListeners {
                        addresses,
                        ports: vec![80, 443]
                    },
                }
            )
            .await,
            Applied::Empty
        );
    }
    let Applied::HostnameStatus(claim) = command(
        owner,
        None,
        Mutation::ClaimHostname {
            route,
            route_generation: 1,
            nodes: nodes[..2]
                .iter()
                .map(|(_, leaf)| leaf.subject.node_id)
                .collect(),
        },
    )
    .await
    else {
        panic!("missing claimed hostname")
    };
    let generation = claim.generation;
    assert!(matches!(
        command(
            owner,
            Some(generation),
            Mutation::VerifyHostname {
                route,
                verification: Some(HostnameVerification {
                    generation,
                    observed_at: at,
                    verifier: authority.node,
                    result: HostnameProofResult::Matched,
                }),
                ownership_epoch: 0,
            }
        )
        .await,
        Applied::HostnameStatus(_)
    ));
    let attempt_id = Uuid::from_u128(710);
    assert_eq!(
        command(
            Actor::Internal,
            None,
            Mutation::BeginHostnameOrder {
                route,
                generation,
                attempt_id
            }
        )
        .await,
        Applied::Empty
    );

    let wrapping_file = directory.path().join("hostname-wrapping-key");
    let directory = Directory::Staging;
    let locator = format!("{}/order/1", directory.url().trim_end_matches("/directory"));
    let response = HostnameChallengeResponse::new(
        "A".repeat(22),
        format!("{}.{}", "A".repeat(22), "B".repeat(43)),
    )
    .unwrap();
    for (expected_revision, update) in [
        (1, HostnameOrderUpdate::DispatchCreate),
        (
            2,
            HostnameOrderUpdate::RecordAuthorityOrder {
                authority_order: locator.clone(),
            },
        ),
        (
            3,
            HostnameOrderUpdate::PublishChallenge {
                authority_order: locator,
                response: response.clone(),
            },
        ),
    ] {
        assert_eq!(
            command(
                Actor::Internal,
                None,
                Mutation::UpdateHostnameOrder {
                    route,
                    generation,
                    attempt_id,
                    expected_revision,
                    update,
                }
            )
            .await,
            Applied::Empty
        );
    }
    let fetch = async |index: usize, challenge_ack| {
        let (key, leaf) = &nodes[index];
        let nonce = Uuid::new_v4();
        let reply = tokio::time::timeout(DEADLINE, async {
            let mut connection = connect(&[endpoint], &trusted, Some((key, leaf)))
                .await
                .unwrap();
            ingress::exchange(
                &mut connection,
                ingress::Request::Snapshot {
                    nonce,
                    observations: IngressObservations::Complete(Default::default()),
                    challenge_ack,
                },
            )
            .await
            .unwrap()
        })
        .await
        .unwrap();
        let Reply::IngressV1 { reply } = reply else {
            panic!("challenge projection refused")
        };
        assert!(reply.matches(nonce, leaf.subject, authority.node, true));
        *reply.projection.unwrap()
    };
    let fake = FakeAuthority::default();
    let validate = || acme::validate_published_challenge(store.as_ref(), &fake, directory, route);
    let waiting = Err(AuthorityError::ChallengeNotAcknowledged);
    assert_eq!(validate().await, waiting);
    assert!(fetch(2, Some(1)).await.hostname_challenges.is_empty());
    let first = fetch(0, None).await;
    let second = fetch(1, None).await;
    let path = format!("/.well-known/acme-challenge/{}", response.token());
    let host = "app.example.com".parse().unwrap();
    let clock = FixtureClock(Uuid::from_u128(1));
    let horizon = Horizon {
        boot: clock.0,
        sent_nanos: 0,
        lease_deadline_nanos: 25_000_000_000,
    };
    for (index, projection) in [first, second].into_iter().enumerate() {
        let responder =
            ChallengeResponder::from_projection(projection.node, &clock, horizon, &projection)
                .unwrap();
        let [grant] = projection.hostname_challenges.as_slice() else {
            panic!("advertised node did not receive exactly one challenge")
        };
        assert_eq!(grant.attempt_id, attempt_id);
        assert_eq!(
            responder.answer(
                &clock,
                grant.addresses[0],
                &hyper::Method::GET,
                &host,
                &path
            ),
            Some(response.key_authorization())
        );
        fetch(index, responder.acknowledgement(&clock)).await;
        if index == 0 {
            assert_eq!(validate().await, waiting);
            assert_eq!(fake.0.load(Ordering::Relaxed), 0);
        }
    }
    assert_eq!(validate().await, Ok(()));
    assert_eq!(fake.0.load(Ordering::Relaxed), 1);

    let read_order = async || {
        let view = store
            .read(Query {
                actor: Actor::Internal,
                at: 0,
                kind: QueryKind::Hostname(HostnameQuery::Order { route }),
            })
            .await
            .unwrap()
            .unwrap()
            .value;
        let View::HostnameOrder {
            claim,
            order: Some(order),
            ..
        } = view
        else {
            panic!("missing committed order");
        };
        (claim, order)
    };
    let update_order = async |expected_revision, update| {
        assert_eq!(
            command(
                Actor::Internal,
                None,
                Mutation::UpdateHostnameOrder {
                    route,
                    generation,
                    attempt_id,
                    expected_revision,
                    update,
                }
            )
            .await,
            Applied::Empty
        );
    };
    let wrapping_bytes = zeroize::Zeroizing::new([7; 32]);
    let wrapping = acme::WrappingKey::from_bytes(&wrapping_bytes);
    let wrapping = wrapping
        .check_or_register(
            store.as_ref(),
            store.leader_command_authority().await.unwrap(),
        )
        .await
        .unwrap();
    let (claim, order) = read_order().await;
    update_order(
        order.revision,
        wrapping.prepare_finalise(&claim, attempt_id).unwrap(),
    )
    .await;
    let (claim, order) = read_order().await;
    let csr = wrapping.certificate_request(&claim, &order).unwrap();
    let signer = rcgen::Issuer::new(
        rcgen::CertificateParams::default(),
        KeyPair::generate().unwrap(),
    );
    let leaf = rcgen::CertificateSigningRequestParams::from_der(&csr.as_der().into())
        .unwrap()
        .signed_by(&signer)
        .unwrap();
    update_order(order.revision, HostnameOrderUpdate::ConfirmFinalised).await;
    let (claim, order) = read_order().await;
    update_order(
        order.revision,
        wrapping
            .store_certificate(&claim, &order, leaf.pem())
            .unwrap(),
    )
    .await;

    let listener = IngressRetirement { route, generation };
    let fetch_key = async |index: usize| {
        let (key, leaf) = &nodes[index];
        let nonce = Uuid::new_v4();
        let reply = tokio::time::timeout(DEADLINE, async {
            let mut connection = connect(&[endpoint], &trusted, Some((key, leaf)))
                .await
                .unwrap();
            ingress::exchange(
                &mut connection,
                ingress::Request::Certificate { nonce, listener },
            )
            .await
            .unwrap()
        })
        .await
        .unwrap();
        match reply {
            Reply::IngressV1 { reply } => {
                assert!(reply.matches_certificate(nonce, leaf.subject, authority.node, listener));
                Ok(reply.certificate.unwrap())
            }
            Reply::Rejected { code } => Err(code),
            _ => panic!("unexpected certificate reply"),
        }
    };
    assert!(matches!(
        fetch_key(0).await,
        Err(ErrorCode::HostnameWrappingKeyUnavailable)
    ));
    private_file::write_durable(&wrapping_file, &[8; 32], false).unwrap();
    assert!(matches!(
        fetch_key(0).await,
        Err(ErrorCode::HostnameWrappingKeyUnavailable)
    ));
    private_file::write_durable(&wrapping_file, &wrapping_bytes[..], true).unwrap();
    let first_key = fetch_key(0).await.unwrap();
    let second_key = fetch_key(1).await.unwrap();
    assert_eq!(first_key.certificate.attempt_id, attempt_id);
    assert_eq!(first_key.chain_pem, leaf.pem());
    assert_eq!(second_key.chain_pem, first_key.chain_pem);
    assert!(second_key.private_key.as_slice() == first_key.private_key.as_slice());
    assert!(KeyPair::try_from(first_key.private_key.as_slice()).is_ok());
    let status = store
        .read(Query {
            actor: owner,
            at: 0,
            kind: QueryKind::Hostname(HostnameQuery::Status { route }),
        })
        .await
        .unwrap()
        .unwrap()
        .value;
    let View::HostnameStatus(status) = status else {
        panic!("missing public hostname status");
    };
    let status = serde_json::to_string(&status).unwrap();
    let raw = serde_json::to_string(first_key.private_key.as_slice()).unwrap();
    let encoded = STANDARD.encode(first_key.private_key.as_slice());
    assert!(!status.contains(&raw) && !status.contains(&encoded));
    assert!(matches!(fetch_key(2).await, Err(ErrorCode::NotFound)));

    assert_eq!(
        command(
            owner,
            Some(generation),
            Mutation::WithdrawHostname { route }
        )
        .await,
        Applied::Empty
    );
    assert!(fetch(0, None).await.hostname_challenges.is_empty());
    assert!(matches!(fetch_key(0).await, Err(ErrorCode::NotFound)));
    assert_eq!(validate().await, waiting);
    assert_eq!(fake.0.load(Ordering::Relaxed), 1);
    stop.send(()).unwrap();
    server.await.unwrap();
    Arc::try_unwrap(store)
        .ok()
        .unwrap()
        .shutdown()
        .await
        .unwrap();
}
