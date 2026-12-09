use super::*;
use axum::body::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response};
use instant_acme::{BodyWrapper, BytesResponse, Error, HttpClient};
use serde_json::{json, Value};
use std::pin::Pin;
use std::sync::{Arc, Mutex};

const HOSTNAME: &str = "app.example.com";
const TOKEN: &str = "example_challenge_token_012345";
const ACCOUNT: &str = "/account/1";
const ORDER: &str = "/order/1";

fn url(path: &str) -> String {
    format!(
        "{}{}",
        Directory::Staging.url().trim_end_matches("/directory"),
        path
    )
}

struct FakeAuthority {
    phase: Phase,
    registered_key: Option<Value>,
    order_calls: usize,
    validation_calls: usize,
    finalise_calls: usize,
    certificate: String,
    lose_create_reply: bool,
    validation_problem: Option<(u16, &'static str)>,
    finalise_problem: Option<(u16, &'static str)>,
}

impl FakeAuthority {
    fn new() -> Arc<Mutex<Self>> {
        let issued = rcgen::generate_simple_self_signed(vec![HOSTNAME.into()]).unwrap();
        Arc::new(Mutex::new(Self {
            phase: Phase::Pending,
            registered_key: None,
            order_calls: 0,
            validation_calls: 0,
            finalise_calls: 0,
            certificate: issued.cert.pem(),
            lose_create_reply: false,
            validation_problem: None,
            finalise_problem: None,
        }))
    }

    fn order(&self) -> Value {
        let status = match self.phase {
            Phase::Pending => "pending",
            Phase::Ready => "ready",
            Phase::Processing => "processing",
            Phase::Valid => "valid",
            Phase::Invalid => "invalid",
        };
        json!({
            "status": status, "authorizations": [url("/authorization/1")],
            "finalize": url("/finalise/1"), "certificate": (self.phase == Phase::Valid).then(|| url("/certificate/1")),
        })
    }

    fn challenge(&self) -> Value {
        json!({"type":"http-01", "url":url("/challenge/1"), "token":TOKEN,
            "status":if self.phase == Phase::Pending {"pending"} else {"valid"}})
    }
}

fn problem(kind: &str) -> Value {
    json!({ "type": format!("urn:ietf:params:acme:error:{kind}") })
}

struct FakeHttp(Arc<Mutex<FakeAuthority>>);

impl HttpClient for FakeHttp {
    fn request(
        &self,
        request: Request<BodyWrapper<Bytes>>,
    ) -> Pin<Box<dyn Future<Output = Result<BytesResponse, Error>> + Send>> {
        let state = self.0.clone();
        Box::pin(async move {
            use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
            assert!(Directory::Staging.allows(request.uri()));
            let (parts, body) = request.into_parts();
            let body = body.collect().await.unwrap().to_bytes();
            let mut protected = Value::Null;
            let payload = if parts.method == hyper::Method::POST {
                let jws: Value = serde_json::from_slice(&body).unwrap();
                protected = serde_json::from_slice(
                    &URL_SAFE_NO_PAD
                        .decode(jws["protected"].as_str().unwrap())
                        .unwrap(),
                )
                .unwrap();
                let data = URL_SAFE_NO_PAD
                    .decode(jws["payload"].as_str().unwrap())
                    .unwrap();
                if data.is_empty() {
                    Value::Null
                } else {
                    serde_json::from_slice(&data).unwrap()
                }
            } else {
                Value::Null
            };
            let mut authority = state.lock().unwrap();
            let mut response = Response::builder().header("Replay-Nonce", "fixture-nonce");
            let body = match parts.uri.path() {
                "/directory" => {
                    json!({"newNonce": url("/nonce"), "newAccount": url("/account"), "newOrder": url("/new-order")})
                }
                "/nonce" => {
                    return Ok(BytesResponse::from(
                        response.status(200).body(Full::new(Bytes::new())).unwrap(),
                    ))
                }
                "/account" => {
                    assert_eq!(payload["termsOfServiceAgreed"], true);
                    let jwk = protected["jwk"].clone();
                    assert_eq!(jwk["crv"], "P-256");
                    let created = authority.registered_key.is_none();
                    if let Some(key) = &authority.registered_key {
                        assert_eq!(*key, jwk);
                    }
                    authority.registered_key = Some(jwk);
                    response = response
                        .status(if created { 201 } else { 200 })
                        .header("Location", url(ACCOUNT));
                    json!({"status":"valid"})
                }
                "/new-order" => {
                    assert_eq!(
                        payload["identifiers"],
                        json!([{"type":"dns","value":HOSTNAME}])
                    );
                    authority.order_calls += 1;
                    if authority.lose_create_reply {
                        return Err("fixture lost create reply".into());
                    }
                    response = response.status(201).header("Location", url(ORDER));
                    authority.order()
                }
                ORDER => {
                    assert!(payload.is_null());
                    authority.order()
                }
                "/authorization/1" => json!({
                    "identifier":{"type":"dns","value":HOSTNAME}, "wildcard":false,
                    "status": if authority.phase == Phase::Pending {"pending"} else {"valid"},
                    "challenges":[authority.challenge()]
                }),
                "/challenge/1" => {
                    assert_eq!(payload, json!({}));
                    authority.validation_calls += 1;
                    if let Some((status, kind)) = authority.validation_problem {
                        response = response
                            .status(status)
                            .header("Content-Type", "application/problem+json");
                        problem(kind)
                    } else {
                        authority.phase = Phase::Ready;
                        authority.challenge()
                    }
                }
                "/finalise/1" => {
                    assert!(!payload["csr"].as_str().unwrap().is_empty());
                    assert_eq!(authority.phase, Phase::Ready);
                    authority.finalise_calls += 1;
                    if let Some((status, kind)) = authority.finalise_problem {
                        response = response
                            .status(status)
                            .header("Content-Type", "application/problem+json");
                        problem(kind)
                    } else {
                        authority.phase = Phase::Valid;
                        return Err("fixture lost finalise reply".into());
                    }
                }
                "/certificate/1" => {
                    return Ok(BytesResponse::from(
                        response
                            .body(Full::new(Bytes::copy_from_slice(
                                authority.certificate.as_bytes(),
                            )))
                            .unwrap(),
                    ));
                }
                _ => panic!("unexpected fixture request"),
            };
            Ok(BytesResponse::from(
                response
                    .body(Full::new(Bytes::from(body.to_string())))
                    .unwrap(),
            ))
        })
    }
}

async fn adapter(state: Arc<Mutex<FakeAuthority>>, key: &AccountKey) -> AcmeAuthority {
    AcmeAuthority::restore_with_http(
        Directory::Staging,
        &url(ACCOUNT),
        key,
        Box::new(FakeHttp(state)),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn lost_finalise_reply_recovers_the_existing_order_before_sending_a_csr() {
    let fake = FakeAuthority::new();
    let key = AccountKey::generate().unwrap();
    let authority = adapter(fake.clone(), &key).await;
    assert_eq!(authority.account_id(), url(ACCOUNT));
    let locator = authority.new_order(HOSTNAME).await.unwrap();
    let request = CertificateRequest::new(HOSTNAME, &rcgen::KeyPair::generate().unwrap()).unwrap();
    assert_eq!(
        authority
            .finalise(&locator, &request, async { Ok(()) })
            .await
            .unwrap(),
        Phase::Pending
    );
    let observed = authority.inspect(&locator, HOSTNAME).await.unwrap();
    assert_eq!(observed.phase, Phase::Pending);
    let challenge = observed.challenge.unwrap();
    let wrong = Http01::new(TOKEN.into(), format!("{TOKEN}.{}", "A".repeat(43))).unwrap();
    assert_eq!(
        authority
            .validate(&locator, HOSTNAME, &wrong, async { Ok(()) })
            .await,
        Err(AuthorityError::InvalidChallenge)
    );
    assert_eq!(
        authority
            .validate(&locator, HOSTNAME, &challenge, async {
                Err(AuthorityError::ChallengeNotAcknowledged)
            })
            .await,
        Err(AuthorityError::ChallengeNotAcknowledged),
    );
    assert_eq!(
        authority.inspect(&locator, HOSTNAME).await.unwrap().phase,
        Phase::Pending
    );
    authority
        .validate(&locator, HOSTNAME, &challenge, async { Ok(()) })
        .await
        .unwrap();
    assert_eq!(
        authority
            .finalise(&locator, &request, async { Ok(()) })
            .await,
        Err(AuthorityError::Uncertain)
    );
    drop(authority);

    let restored_key = AccountKey::from_pkcs8(Zeroizing::new(key.pkcs8().to_vec())).unwrap();
    let resumed = adapter(fake.clone(), &restored_key).await;
    let locator = OrderLocator::from_stored(Directory::Staging, locator.0).unwrap();
    assert_eq!(
        resumed
            .finalise(&locator, &request, async { Ok(()) })
            .await
            .unwrap(),
        Phase::Valid
    );
    assert!(resumed
        .download(&locator, HOSTNAME)
        .await
        .unwrap()
        .is_some());
    assert_eq!(
        resumed.download(&locator, "other.example.com").await,
        Err(AuthorityError::InvalidAuthorization)
    );
    let state = fake.lock().unwrap();
    assert_eq!(
        (
            state.order_calls,
            state.validation_calls,
            state.finalise_calls
        ),
        (1, 1, 1)
    );
}

#[tokio::test]
async fn authority_distinguishes_rejected_posts_from_uncertain_outcomes() {
    let fake = FakeAuthority::new();
    let authority = adapter(fake.clone(), &AccountKey::generate().unwrap()).await;
    let locator = authority.new_order(HOSTNAME).await.unwrap();
    let challenge = authority
        .inspect(&locator, HOSTNAME)
        .await
        .unwrap()
        .challenge
        .unwrap();
    fake.lock().unwrap().validation_problem = Some((403, "unauthorized"));
    assert_eq!(
        authority
            .validate(&locator, HOSTNAME, &challenge, async { Ok(()) })
            .await,
        Err(AuthorityError::Rejected)
    );

    let request = CertificateRequest::new(HOSTNAME, &rcgen::KeyPair::generate().unwrap()).unwrap();
    fake.lock().unwrap().phase = Phase::Ready;
    for (problem, expected) in [
        ((400, "badCSR"), AuthorityError::Rejected),
        ((403, "orderNotReady"), AuthorityError::Uncertain),
        ((500, "serverInternal"), AuthorityError::Uncertain),
    ] {
        fake.lock().unwrap().finalise_problem = Some(problem);
        assert_eq!(
            authority
                .finalise(&locator, &request, async { Ok(()) })
                .await,
            Err(expected)
        );
    }
}

#[tokio::test]
async fn uncertain_creation_returns_without_a_second_order_request() {
    let fake = FakeAuthority::new();
    fake.lock().unwrap().lose_create_reply = true;
    let authority = adapter(fake.clone(), &AccountKey::generate().unwrap()).await;
    assert_eq!(
        authority.new_order("*.example.com").await,
        Err(AuthorityError::InvalidHostname)
    );
    assert_eq!(
        authority.new_order(HOSTNAME).await,
        Err(AuthorityError::Uncertain)
    );
    assert_eq!(fake.lock().unwrap().order_calls, 1);
}

#[test]
fn directory_locators_and_certificate_chain_have_strict_boundaries() {
    assert_eq!(
        Directory::from_url(Directory::Staging.url()).unwrap(),
        Directory::Staging
    );
    assert_eq!(
        Directory::from_url("https://example.com/directory"),
        Err(AuthorityError::DirectoryDenied)
    );
    assert_eq!(
        OrderLocator::from_stored(Directory::Production, url(ORDER)),
        Err(AuthorityError::InvalidLocator)
    );
    for url in [
        "http://example.com/order/1",
        "https://example.com/order/1",
        "https://acme-staging-v02.api.letsencrypt.org@example.com/order/1",
    ] {
        assert_eq!(
            OrderLocator::from_stored(Directory::Staging, url.into()),
            Err(AuthorityError::InvalidLocator)
        );
    }
    let fake = FakeAuthority::new();
    let chain = &fake.lock().unwrap().certificate;
    assert_eq!(check_chain(chain, HOSTNAME), Ok(()));
    assert_eq!(
        check_chain(chain, "other.example.com"),
        Err(AuthorityError::InvalidCertificate)
    );
    assert_eq!(
        check_chain(&format!("{chain}\nunexpected trailing data"), HOSTNAME),
        Err(AuthorityError::InvalidCertificate)
    );
}

#[tokio::test]
async fn account_registration_reuses_the_provisioned_key() {
    let fake = FakeAuthority::new();
    let key = AccountKey::generate().unwrap();
    let register = |accepted| {
        AcmeAuthority::register_with_http(
            Directory::Staging,
            AccountKey::from_pkcs8(Zeroizing::new(key.pkcs8().to_vec())).unwrap(),
            accepted,
            Box::new(FakeHttp(fake.clone())),
        )
    };
    assert_eq!(
        register(false).await.err(),
        Some(AuthorityError::TermsNotAccepted)
    );
    assert!(fake.lock().unwrap().registered_key.is_none());
    assert_eq!(register(true).await.unwrap().account_id(), url(ACCOUNT));
    assert_eq!(register(true).await.unwrap().account_id(), url(ACCOUNT));
}

#[tokio::test]
async fn production_transport_refuses_cross_authority_requests_before_io() {
    // The origin check must happen before connecting or consulting a trust store.
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_root_certificates(rustls::RootCertStore::empty())
    .with_no_client_auth();
    let connector = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(config)
        .https_only()
        .enable_http1()
        .build();
    let client = transport::Client::with_connector(Directory::Staging, connector);
    let request = Request::get(Directory::Production.url())
        .body(BodyWrapper::default())
        .unwrap();
    assert!(client.request(request).await.is_err());
}
