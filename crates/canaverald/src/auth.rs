use crate::{
    api::{body, State},
    now, ApiResult,
};
use axum::{
    extract::Request,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use canaveral_domain::*;
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::{HashMap, VecDeque},
    hash::Hash,
    net::IpAddr,
    sync::Arc,
    time::{Duration, Instant},
};
use uuid::Uuid;

pub(crate) const COOKIE: &str = "cnv_session";

pub(crate) struct Credentials {
    pub actor: Actor,
    pub cookie: bool,
}

pub(crate) fn authenticate(headers: &HeaderMap) -> ApiResult<Credentials> {
    let bad = ErrorCode::Unauthenticated;
    if let Some(value) = single_header(headers, header::AUTHORIZATION.as_str(), bad)? {
        let (scheme, token) = value.split_once(' ').ok_or(bad)?;
        let actor = if scheme.eq_ignore_ascii_case("bearer") {
            Actor::Session(CredentialKind::Session.verifier(token).map_err(|_| bad)?)
        } else if scheme.eq_ignore_ascii_case("projectkey") {
            Actor::ProjectKey(
                CredentialKind::ProjectKey
                    .verifier(token)
                    .map_err(|_| bad)?,
            )
        } else {
            return Err(bad.into());
        };
        return Ok(Credentials {
            actor,
            cookie: false,
        });
    }

    let mut tokens = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|header| header.to_str().ok())
        .flat_map(|header| header.split(';'))
        .filter_map(|cookie| cookie.trim().strip_prefix("cnv_session="));
    let token = tokens.next();
    if tokens.next().is_some() {
        return Err(bad.into());
    }
    let actor = match token {
        Some(token) => Actor::Session(CredentialKind::Session.verifier(token).map_err(|_| bad)?),
        None => Actor::Anonymous,
    };
    Ok(Credentials {
        actor,
        cookie: token.is_some(),
    })
}

pub(crate) fn single_header<'a>(
    headers: &'a HeaderMap,
    key: &str,
    bad: ErrorCode,
) -> ApiResult<Option<&'a str>> {
    let mut values = headers.get_all(key).iter();
    let value = values
        .next()
        .map(|value| value.to_str().map_err(|_| bad))
        .transpose()?;
    if values.next().is_some() {
        return Err(bad.into());
    }
    Ok(value)
}

pub(crate) fn origin(headers: &HeaderMap, trusted: &str, required: bool) -> ApiResult<()> {
    let bad = ErrorCode::OriginRejected;
    match single_header(headers, header::ORIGIN.as_str(), bad)? {
        Some(origin) if origin == trusted => Ok(()),
        None if !required => Ok(()),
        _ => Err(bad.into()),
    }
}

pub(crate) fn cookie(value: &str, age: u64, secure: bool) -> HeaderValue {
    let secure = if secure { "; Secure" } else { "" };
    let value =
        format!("{COOKIE}={value}; Path=/api/v1; HttpOnly; SameSite=Strict; Max-Age={age}{secure}");
    let mut header = HeaderValue::from_str(&value).expect("canonical token and numeric age");
    header.set_sensitive(true);
    header
}

const WINDOW: Duration = Duration::from_secs(60);
const MAX_BUCKETS: usize = 4096;

#[derive(Default)]
pub(crate) struct RateLimit {
    accounts: HashMap<Uuid, VecDeque<Instant>>,
    sources: HashMap<IpAddr, VecDeque<Instant>>,
}

impl RateLimit {
    fn take(&mut self, account: Uuid, source: IpAddr, at: Instant) -> bool {
        reserve(&mut self.sources, source, at, 30) && reserve(&mut self.accounts, account, at, 5)
    }
}

fn reserve<K: Eq + Hash>(
    buckets: &mut HashMap<K, VecDeque<Instant>>,
    key: K,
    at: Instant,
    max: usize,
) -> bool {
    if buckets.len() == MAX_BUCKETS && !buckets.contains_key(&key) {
        buckets.retain(|_, bucket| {
            bucket
                .back()
                .is_some_and(|last| at.duration_since(*last) < WINDOW)
        });
        if buckets.len() == MAX_BUCKETS {
            return false;
        }
    }
    let bucket = buckets.entry(key).or_default();
    while bucket
        .front()
        .is_some_and(|first| at.duration_since(*first) >= WINDOW)
    {
        bucket.pop_front();
    }
    if bucket.len() >= max {
        return false;
    }
    bucket.push_back(at);
    true
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Login {
    account_id: Uuid,
    password: String,
    delivery: Delivery,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Delivery {
    Cookie,
    Bearer,
}

pub(crate) async fn sign_in<S: Store>(
    state: &State<S>,
    req: Request,
    source: IpAddr,
    session_id: Uuid,
    operation_id: Uuid,
) -> ApiResult<Response> {
    let supplied_origin = req.headers().contains_key(header::ORIGIN);
    let input: Login = body(req).await?;
    if matches!(input.delivery, Delivery::Cookie) && !supplied_origin {
        return Err(ErrorCode::OriginRejected.into());
    }
    if input.password.is_empty() || input.password.len() > MAX_PASSWORD_BYTES {
        return Err(ErrorCode::InvalidRequest.into());
    }
    if !state
        .rate
        .lock()
        .await
        .take(input.account_id, source, Instant::now())
    {
        return Err(ErrorCode::RateLimited.into());
    }
    let login = state
        .read(
            Actor::Internal,
            QueryKind::Login {
                account_id: input.account_id,
            },
        )
        .await;
    let (version, hash) = match login {
        Ok(Versioned {
            value: View::Login {
                version, password, ..
            },
            ..
        }) => (Some(version), password),
        Err(error) if error.0 == ErrorCode::InvalidCredentials => (None, state.dummy.clone()),
        Err(error) => return Err(error),
        Ok(_) => return Err(ErrorCode::Internal.into()),
    };
    let permit = Arc::clone(&state.password_slots)
        .try_acquire_owned()
        .map_err(|_| ErrorCode::Unavailable)?;
    let password = input.password;
    let valid = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        hash.verifies(&password)
    })
    .await
    .map_err(|_| ErrorCode::Internal)?;
    let version = version
        .filter(|_| valid)
        .ok_or(ErrorCode::InvalidCredentials)?;
    let token = generate(CredentialKind::Session)?;
    let verifier = token_verifier(CredentialKind::Session, &token, ErrorCode::Internal)?;
    let at = now();
    let expires_at = at + MAX_SESSION_LIFETIME;
    let result = state
        .propose(CommandV1 {
            actor: Actor::Internal,
            at,
            operation: Some(Operation {
                id: operation_id,
                fingerprint: Fingerprint::of(b"sign-in"),
            }),
            if_match: None,
            mutation: Mutation::SignIn {
                account_id: input.account_id,
                checked_version: version,
                session_id,
                verifier,
                expires_at,
            },
        })
        .await?;
    let Applied::Session(session) = result else {
        return Err(ErrorCode::Internal.into());
    };
    let mut response = match input.delivery {
        Delivery::Bearer => (
            StatusCode::CREATED,
            Json(json!({
                "delivery": "bearer", "session": session, "token": token,
            })),
        )
            .into_response(),
        Delivery::Cookie => (
            StatusCode::CREATED,
            Json(json!({
                "delivery": "cookie", "session": session,
            })),
        )
            .into_response(),
    };
    if matches!(input.delivery, Delivery::Cookie) {
        response.headers_mut().insert(
            header::SET_COOKIE,
            cookie(&token, MAX_SESSION_LIFETIME, state.config.secure),
        );
    }
    Ok(response)
}

pub(crate) fn generate(kind: CredentialKind) -> ApiResult<String> {
    kind.generate().map_err(|_| ErrorCode::Internal.into())
}

pub(crate) fn token_verifier(
    kind: CredentialKind,
    token: &str,
    bad: ErrorCode,
) -> ApiResult<Verifier> {
    kind.verifier(token).map_err(|_| bad.into())
}
