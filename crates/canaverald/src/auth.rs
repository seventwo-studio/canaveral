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
    collections::{BTreeSet, HashMap, VecDeque},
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
const SOURCE_ATTEMPTS: usize = 30;
const ACCOUNT_ATTEMPTS: usize = 5;
pub(crate) const SIGN_IN_SLOTS: usize = 4;
pub(crate) const SETUP_SLOTS: usize = 2;

// Keep the exact account window bounded even when every attempt names a
// different account. Four slots at 64ms admit at most 3,756 verifications
// per minute, including unknown accounts and jobs whose requester left.
const VERIFY_INTERVAL: Duration = Duration::from_millis(64);

#[derive(Clone, Copy, Eq, Hash, Ord, PartialEq, PartialOrd)]
enum Prefix {
    V4(u32),
    V6(u64),
}

impl From<IpAddr> for Prefix {
    fn from(address: IpAddr) -> Self {
        match address.to_canonical() {
            IpAddr::V4(address) => Self::V4(u32::from(address) >> 8),
            IpAddr::V6(address) => Self::V6((u128::from(address) >> 64) as u64),
        }
    }
}

struct Buckets<K> {
    entries: HashMap<K, VecDeque<Instant>>,
    activity: BTreeSet<(Instant, K)>,
}

impl<K> Default for Buckets<K> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            activity: BTreeSet::new(),
        }
    }
}

impl<K: Copy + Eq + Ord + Hash> Buckets<K> {
    fn take(&mut self, key: K, at: Instant, max: usize) -> bool {
        while let Some(&(last, oldest)) = self.activity.first() {
            let expired = at.saturating_duration_since(last) >= WINDOW;
            let full = self.entries.len() >= MAX_BUCKETS && !self.entries.contains_key(&key);
            if !expired && !full {
                break;
            }
            self.activity.pop_first();
            self.entries.remove(&oldest);
        }
        let bucket = self.entries.entry(key).or_default();
        while bucket
            .front()
            .is_some_and(|first| at.saturating_duration_since(*first) >= WINDOW)
        {
            bucket.pop_front();
        }
        if bucket.len() >= max {
            return false;
        }
        if let Some(last) = bucket.back() {
            self.activity.remove(&(*last, key));
        }
        bucket.push_back(at);
        self.activity.insert((at, key));
        true
    }
}

#[derive(Default)]
pub(crate) struct RateLimit {
    accounts: Buckets<Uuid>,
    sign_in: Buckets<Prefix>,
    setup: Buckets<Prefix>,
}

impl RateLimit {
    pub fn setup(&mut self, source: IpAddr, at: Instant) -> bool {
        self.setup.take(source.into(), at, SOURCE_ATTEMPTS)
    }

    fn source(&mut self, source: IpAddr, at: Instant) -> bool {
        self.sign_in.take(source.into(), at, SOURCE_ATTEMPTS)
    }

    fn account(&mut self, account: Uuid, at: Instant) -> bool {
        self.accounts.take(account, at, ACCOUNT_ATTEMPTS)
    }
}

pub(crate) fn browser_cookie(headers: &HeaderMap) -> bool {
    !headers.contains_key(header::AUTHORIZATION)
        && headers
            .get_all(header::COOKIE)
            .iter()
            .filter_map(|value| value.to_str().ok())
            .flat_map(|value| value.split(';'))
            .any(|value| value.trim().starts_with("cnv_session="))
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

pub(crate) async fn sign_in<S: Store + 'static>(
    state: &Arc<State<S>>,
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
    if !state.rate.lock().await.source(source, Instant::now()) {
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
    let permit = Arc::clone(&state.sign_in_slots)
        .try_acquire_owned()
        .map_err(|_| ErrorCode::Unavailable)?;
    if !state
        .rate
        .lock()
        .await
        .account(input.account_id, Instant::now())
    {
        return Err(ErrorCode::RateLimited.into());
    }
    let password = input.password;
    let valid = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let started = Instant::now();
        let valid = hash.verifies(&password);
        std::thread::sleep(VERIFY_INTERVAL.saturating_sub(started.elapsed()));
        valid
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_windows_are_shared_by_prefix() {
        let at = Instant::now();
        for (one, same_prefix, different_prefix) in [
            ("192.0.2.1", "192.0.2.250", "192.0.3.1"),
            ("2001:db8:0:1::1", "2001:db8:0:1::32", "2001:db8:0:2::1"),
        ] {
            let mut limits = RateLimit::default();
            for _ in 0..SOURCE_ATTEMPTS {
                assert!(limits.source(one.parse().unwrap(), at));
            }
            assert!(!limits.source(same_prefix.parse().unwrap(), at));
            assert!(limits.source(different_prefix.parse().unwrap(), at));
            // Setup and sign-in source budgets are independent.
            assert!(limits.setup(same_prefix.parse().unwrap(), at));
        }
    }

    #[test]
    fn full_source_table_evicts_its_oldest_bucket() {
        let at = Instant::now();
        let mut sources = Buckets::<Prefix>::default();
        for n in 0..MAX_BUCKETS {
            assert!(sources.take(
                Prefix::V4(n as u32),
                at + Duration::from_micros(n as u64),
                1
            ));
        }
        let fresh = at + Duration::from_millis(5);
        assert!(sources.take(Prefix::V4(MAX_BUCKETS as u32), fresh, 1));
        assert_eq!(sources.entries.len(), MAX_BUCKETS);
        assert!(!sources.entries.contains_key(&Prefix::V4(0)));
        assert!(!sources.take(Prefix::V4(1), fresh, 1));
        assert!(sources.take(Prefix::V4(0), fresh, 1));
    }
}
