use super::*;

#[derive(Default)]
pub(super) struct TxtFixture(
    Mutex<HashMap<String, Vec<Vec<u8>>>>,
    std::sync::atomic::AtomicUsize,
);

impl canaverald::HostnameTxtResolver for TxtFixture {
    fn lookup<'a>(&'a self, name: &'a str) -> canaverald::TxtLookup<'a> {
        self.1.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let records = self
            .0
            .lock()
            .unwrap()
            .get(name)
            .cloned()
            .unwrap_or_default();
        Box::pin(std::future::ready(Ok(records)))
    }
}

#[tokio::test]
async fn hostname_claim_verifies_replays_hides_and_withdraws_via_http() {
    let f = Fixture::build_with_ingress(true).await;
    ingress_cases::seed_hostnames(&f, false).await;
    let txt = Arc::new(TxtFixture::default());
    let diagnostics = Server::fixture_diagnostics::<_, false>(f.s.as_ref(), txt.clone()).await;
    let app = canaverald::router_with_diagnostics(
        Arc::clone(&f.s),
        canaverald::ApiConfig {
            origin: "http://example.com".into(),
            secure: false,
            dashboard: None,
            limits: Limits::default(),
            change_signal: canaverald::ChangeSignal::default(),
        },
        diagnostics,
    )
    .await
    .unwrap();
    let server = InProcess(hyper_util::service::TowerToHyperService::new(app));
    let operator = f.auth("operator");
    let limits = server
        .send(
            Method::GET,
            "/installation/hostname-limits",
            operator,
            None,
            None,
        )
        .await;
    limits.assert_status(200);
    assert_eq!(limits.json(), json!(HostnameLimits::default()));
    server
        .send(
            Method::PUT,
            "/installation/hostname-limits",
            operator,
            Some(limits.json()),
            None,
        )
        .await
        .assert_status(204);
    let listeners_path = format!("/nodes/{}/shared-web-listeners", f.node);
    let listeners = server
        .send(Method::GET, &listeners_path, operator, None, None)
        .await;
    listeners.assert_status(200);
    assert_eq!(
        listeners.json(),
        json!({"addresses":[ingress_cases::ADDRESS],"ports":[80,443]})
    );
    server
        .send(
            Method::PUT,
            &listeners_path,
            operator,
            Some(listeners.json()),
            None,
        )
        .await
        .assert_status(204);
    let owner = f.auth("project_owner");
    let path = format!("{}/routes/{}/hostname", f.project_path(), id(995));
    let verify_path = format!("{path}/verification");
    let body = json!({"routeGeneration":1,"nodes":[f.node]});
    let claim = server
        .send(Method::PUT, &path, owner, Some(body.clone()), None)
        .await;
    claim.assert_status(200);
    let status = claim.json();
    let generation = status["generation"].as_u64().unwrap();
    assert_eq!(status["state"], "pending");
    let certificate = json!({
        "state": "not_requested", "expiresAt": null, "lastAttemptAt": null, "failureReason": null
    });
    assert_eq!(status["certificate"], certificate);
    let read = server.send(Method::GET, &path, owner, None, None).await;
    read.assert_status(200);
    assert_eq!(read.json()["certificate"], certificate);
    let hidden = server
        .send(
            Method::GET,
            &path,
            f.auth("foreign_project_key"),
            None,
            None,
        )
        .await;
    let missing_path = format!("{}/routes/{}/hostname", f.project_path(), id(999));
    hidden.identical_missing(
        &server
            .send(
                Method::GET,
                &missing_path,
                f.auth("foreign_project_key"),
                None,
                None,
            )
            .await,
    );

    server
        .send(Method::POST, &verify_path, owner, None, None)
        .await
        .code(ErrorCode::PreconditionRequired);
    server
        .send(
            Method::POST,
            &verify_path,
            owner,
            None,
            Some(generation + 1),
        )
        .await
        .code(ErrorCode::VersionConflict);
    let operation = Uuid::new_v4();
    let mismatch = server
        .send_id(
            Method::POST,
            &verify_path,
            owner,
            None,
            Some(generation),
            operation,
        )
        .await;
    mismatch.assert_status(200);
    assert_eq!(mismatch.json()["verification"]["result"], "token_missing");
    assert_eq!(status["txtName"], "_canaveral.app-995.example.com");
    let name = format!("{}.", status["txtName"].as_str().unwrap());
    txt.0.lock().unwrap().insert(
        name,
        vec![status["txtValue"].as_str().unwrap().as_bytes().to_vec()],
    );
    let requests = txt.1.load(std::sync::atomic::Ordering::Relaxed);
    let replay = server
        .send_id(
            Method::POST,
            &verify_path,
            owner,
            None,
            Some(generation),
            operation,
        )
        .await;
    assert_eq!(replay.bytes, mismatch.bytes);
    assert_eq!(txt.1.load(std::sync::atomic::Ordering::Relaxed), requests);
    server
        .send(Method::POST, &verify_path, owner, None, Some(generation))
        .await
        .code(ErrorCode::HostnameVerificationLimited);
    assert_eq!(txt.1.load(std::sync::atomic::Ordering::Relaxed), requests);
    let at = mismatch.json()["verification"]["observedAt"]
        .as_u64()
        .unwrap();
    canaveral_domain::testing::tick_to(f.s.as_ref(), at + HOSTNAME_FAILED_PROOF_INTERVAL).await;
    let verified = server
        .send(Method::POST, &verify_path, owner, None, Some(generation))
        .await;
    verified.assert_status(200);
    assert_eq!(verified.json()["state"], "verified");
    assert_eq!(verified.json()["verification"]["result"], "matched");
    for (check, issue) in [
        (
            HostnameWrappingKeyCheck::Unavailable(HostnameWrappingKeyIssue::Missing),
            "missing",
        ),
        (HostnameWrappingKeyCheck::Present([9; 32]), ""),
        (HostnameWrappingKeyCheck::Present([8; 32]), "mismatch"),
    ] {
        assert_eq!(
            proposal(
                &f.s,
                Actor::Internal,
                Mutation::CheckHostnameWrappingKey { check },
                None,
                at
            )
            .await,
            Applied::Empty
        );
        let reply = server.send(Method::GET, &path, owner, None, None).await;
        reply.assert_status(200);
        let expected = if issue.is_empty() {
            certificate.clone()
        } else {
            json!({
                "state": "failed", "expiresAt": null, "lastAttemptAt": null,
                "failureReason": "hostname_wrapping_key_unavailable", "wrappingKeyIssue": issue
            })
        };
        assert_eq!(reply.json()["certificate"], expected);
    }
    server
        .send(Method::DELETE, &path, owner, None, Some(generation))
        .await
        .assert_status(204);
    let released = server.send(Method::GET, &path, owner, None, None).await;
    released.assert_status(200);
    assert_eq!(released.json()["state"], "released");
    let next = server
        .send(Method::PUT, &path, owner, Some(body), None)
        .await;
    next.assert_status(200);
    let next_generation = next.json()["generation"].as_u64().unwrap();
    assert!(generation < next_generation);
    let stale = server
        .send(
            Method::POST,
            &verify_path,
            owner,
            None,
            Some(next_generation),
        )
        .await;
    assert_eq!(stale.json()["verification"]["result"], "token_missing");
}

struct InProcess(hyper_util::service::TowerToHyperService<axum::Router>);

impl InProcess {
    async fn send(
        &self,
        method: Method,
        path: &str,
        auth: &Auth,
        body: Option<Value>,
        version: Option<u64>,
    ) -> Reply {
        self.send_id(method, path, auth, body, version, Uuid::new_v4())
            .await
    }

    async fn send_id(
        &self,
        method: Method,
        path: &str,
        auth: &Auth,
        body: Option<Value>,
        version: Option<u64>,
        op: Uuid,
    ) -> Reply {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        let mut builder = Request::builder()
            .method(method.clone())
            .uri(format!("/api/v1{path}"))
            .header("Operation-Id", op.to_string());
        if let Some(auth) = &auth.0 {
            builder = builder.header("Authorization", auth);
        }
        if let Some(version) = version {
            builder = builder.header("If-Match", format!("\"{version}\""));
        }
        let body = if let Some(body) = body {
            builder = builder.header("Content-Type", "application/json");
            Body::from(serde_json::to_vec(&body).unwrap())
        } else {
            Body::empty()
        };
        let request = builder.body(body).unwrap();
        let response = hyper::service::Service::call(&self.0, request)
            .await
            .unwrap();
        let (parts, body) = response.into_parts();
        let reply = Reply {
            status: parts.status.as_u16(),
            headers: parts.headers,
            bytes: to_bytes(body, 1024 * 1024).await.unwrap().to_vec(),
        };
        reply.validate(&method, path);
        reply
    }
}
