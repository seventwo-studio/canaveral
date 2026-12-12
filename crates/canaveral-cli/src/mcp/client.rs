use sha2::{Digest, Sha256};
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    bytes: u64,
    sha256: String,
}
use super::{Api, Failure, Options};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use futures_util::{stream, SinkExt, StreamExt};
use reqwest::{header, Method, RequestBuilder, Response, StatusCode};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio_tungstenite::tungstenite::{
    handshake::{client::generate_key, derive_accept_key},
    protocol::{Message, Role, WebSocketConfig},
};
use tokio_tungstenite::WebSocketStream;
use uuid::Uuid;

const MAX_API_BYTES: usize = 512 * 1024;
const MAX_LEASE_KEYS: usize = 32;
const MAX_REQUEST_SECONDS: u64 = 10;
const MAX_DISPLAY_BYTES: usize = 4 * 1024 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(MAX_REQUEST_SECONDS);

#[derive(Clone, Debug)]
pub(super) struct Problem {
    pub code: String,
    pub status: Option<u16>,
    pub operation_id: Option<Uuid>,
    pub api_code: Option<String>,
    pub retry_after: Option<u64>,
}

impl Problem {
    pub fn local(code: &str) -> Self {
        Self {
            code: code.into(),
            status: None,
            operation_id: None,
            api_code: None,
            retry_after: None,
        }
    }

    fn from_status(status: u16, body: &Value, id: Option<Uuid>, retry_after: Option<u64>) -> Self {
        let code = body["code"]
            .as_str()
            .filter(|code| {
                code.len() <= 64 && code.bytes().all(|c| c.is_ascii_lowercase() || c == b'_')
            })
            .unwrap_or("api_error");
        if id.is_some() && matches!(status, 408 | 504) {
            let mut problem = Self::transport(id);
            problem.api_code = Some(code.into());
            problem.status = Some(status);
            return problem;
        }
        Self {
            code: code.into(),
            status: Some(status),
            operation_id: id,
            api_code: None,
            retry_after,
        }
    }

    fn transport(id: Option<Uuid>) -> Self {
        let mut problem = Self::local(if id.is_some() {
            "outcome_unknown"
        } else {
            "transport_unavailable"
        });
        problem.operation_id = id;
        problem
    }
}

type Result<T> = std::result::Result<T, Problem>;
type Socket = WebSocketStream<reqwest::Upgraded>;

struct Claim {
    operation_id: Uuid,
    generation: u64,
    key: Option<header::HeaderValue>,
}

pub(super) struct Client {
    api: Api,
    key: header::HeaderValue,
    collection: String,
    leases: Mutex<HashMap<(Uuid, Uuid), Claim>>,
}

fn secret_header(scheme: &str, prefix: &str, key: &str) -> Option<header::HeaderValue> {
    let encoded = key.strip_prefix(prefix)?;
    if encoded.len() != 43 || URL_SAFE_NO_PAD.decode(encoded).ok()?.len() != 32 {
        return None;
    }
    let mut value = header::HeaderValue::from_str(&format!("{scheme} {key}")).ok()?;
    value.set_sensitive(true);
    Some(value)
}

impl Client {
    pub fn new(api: Api, options: Options) -> std::result::Result<Self, Failure> {
        let token = std::env::var("CANAVERAL_MCP_PROJECT_KEY")
            .ok()
            .and_then(|token| secret_header("ProjectKey", "cnv_key_", &token))
            .ok_or(crate::local(
                "CANAVERAL_MCP_PROJECT_KEY must contain a project key",
            ))?;
        Ok(Self {
            api,
            key: token,
            collection: format!(
                "/organisations/{}/projects/{}/ephemeral-requests",
                options.organisation, options.project
            ),
            leases: Mutex::new(HashMap::new()),
        })
    }

    fn request(&self, method: Method, path: &str, key: &header::HeaderValue) -> RequestBuilder {
        self.api
            .http
            .request(
                method,
                format!("{}/api/v1{}{path}", self.api.base, self.collection),
            )
            .header(header::AUTHORIZATION, key.clone())
            .timeout(REQUEST_TIMEOUT)
    }

    pub async fn project(
        &self,
        path: &str,
        operation: Option<Uuid>,
        body: Option<&Value>,
        list: &[(String, String)],
    ) -> Result<Value> {
        let mut request = self
            .request(
                if operation.is_some() {
                    Method::PUT
                } else {
                    Method::GET
                },
                path,
                &self.key,
            )
            .query(list);
        if let Some(id) = operation {
            request = request.header("Operation-Id", id.to_string());
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let mut received = reply(request, operation).await?;
        if !received.body.is_object() {
            return Err(Problem::transport(operation));
        }
        for (header, property) in [
            ("canaveral-logical-time", "logicalTime"),
            ("canaveral-expires-at", "expiresAt"),
            ("canaveral-remaining-seconds", "remainingSeconds"),
        ] {
            if let Some(number) = received
                .headers
                .get(header)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.parse::<u64>().ok())
            {
                received.body[property] = json!(number);
            }
        }
        Ok(received.body)
    }

    pub async fn forget(&self, request: Uuid, state: &Value) {
        if let Some(generation) = state["generation"].as_u64() {
            self.leases
                .lock()
                .await
                .retain(|(id, _), claim| *id != request || claim.generation > generation);
        }
    }

    pub async fn status(&self, request: Uuid) -> Result<Value> {
        let state = self
            .project(&format!("/{request}"), None, None, &[])
            .await?;
        if request_ended(&state) {
            self.forget(request, &state).await;
        }
        Ok(state)
    }

    async fn sweep(&self, claims: Vec<((Uuid, Uuid), Uuid, u64)>) {
        // Poll at most one cache's worth of reads concurrently under the
        // normal HTTP timeout, with the cache unlocked.
        let checked = stream::iter(claims)
            .map(|(scope, operation_id, generation)| async move {
                let (request, lease) = scope;
                let ended = match self.project(&format!("/{request}"), None, None, &[]).await {
                    Ok(state) => lease_ended(&state, lease, generation),
                    Err(problem) => problem.code == "not_found",
                };
                ended.then_some((scope, operation_id))
            })
            .buffer_unordered(MAX_LEASE_KEYS)
            .collect::<Vec<_>>()
            .await;
        let mut leases = self.leases.lock().await;
        for (scope, operation_id) in checked.into_iter().flatten() {
            if leases
                .get(&scope)
                .is_some_and(|claim| claim.operation_id == operation_id)
            {
                leases.remove(&scope);
            }
        }
    }

    pub async fn target(&self, request: Uuid, lease: Uuid) -> Result<Target<'_>> {
        let path = format!("/{request}/leases/{lease}");
        let mut leases = self.leases.lock().await;
        if leases.len() >= MAX_LEASE_KEYS && !leases.contains_key(&(request, lease)) {
            let claims = leases
                .iter()
                .map(|(scope, claim)| (*scope, claim.operation_id, claim.generation))
                .collect();
            drop(leases);
            self.sweep(claims).await;
            leases = self.leases.lock().await;
            if leases.len() >= MAX_LEASE_KEYS && !leases.contains_key(&(request, lease)) {
                return Err(Problem::local("lease_key_limit"));
            }
        }
        let claim = match leases.entry((request, lease)) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let resource = self
                    .project(&format!("/{request}"), None, None, &[])
                    .await?;
                let generation = resource["generation"]
                    .as_u64()
                    .ok_or_else(|| Problem::transport(None))?;
                entry.insert(Claim {
                    operation_id: Uuid::new_v4(),
                    generation,
                    key: None,
                })
            }
        };
        if claim.key.is_none() {
            let id = claim.operation_id;
            let issued = reply(
                self.request(Method::PUT, &format!("{path}/key"), &self.key)
                    .header("Operation-Id", id.to_string())
                    .json(&json!({"generation": claim.generation})),
                Some(id),
            )
            .await;
            match issued {
                Ok(issued) => {
                    let token = issued.body["leaseKey"]
                        .as_str()
                        .and_then(|key| secret_header("LeaseKey", "cnv_lease_", key))
                        .ok_or_else(|| Problem::transport(Some(id)))?;
                    claim.key = Some(token);
                }
                Err(problem) => {
                    if problem.code != "outcome_unknown" && problem.code != "lease_key_claim_raced"
                    {
                        leases.remove(&(request, lease));
                    }
                    return Err(problem);
                }
            }
        }
        let key = claim.key.clone().expect("claimed lease");
        Ok(Target {
            client: self,
            scope: (request, lease),
            claim_id: claim.operation_id,
            path,
            key,
        })
    }
}

fn lease_ended(state: &Value, lease: Uuid, generation: u64) -> bool {
    let Some(current_generation) = state["generation"].as_u64() else {
        return false;
    };
    if current_generation != generation {
        return current_generation > generation;
    }
    request_ended(state)
        || state["lease"]["id"]
            .as_str()
            .and_then(|id| Uuid::parse_str(id).ok())
            .is_some_and(|id| id != lease)
}

fn request_ended(state: &Value) -> bool {
    matches!(
        state["state"].as_str(),
        Some(
            "released"
                | "expired"
                | "preempted"
                | "destroyed"
                | "failed"
                | "cancelled"
                | "deadline_passed"
                | "refused"
        )
    ) || state["lease"]["endedAs"].is_string()
        || (state["lease"].is_object() && state["remainingSeconds"].as_u64() == Some(0))
}

/// Filter credential-shaped substrings in every response, including client IDs
/// and target text. Structured file bytes are checked before base64 encoding.
pub(super) fn redact(value: &mut Value) {
    match value {
        Value::String(text) => *text = redact_text(text),
        Value::Array(values) => values.iter_mut().for_each(redact),
        Value::Object(object) => {
            for (key, mut value) in std::mem::take(object) {
                redact(&mut value);
                object.insert(redact_text(&key), value);
            }
        }
        _ => {}
    }
}

fn redact_text(text: &str) -> String {
    const PREFIXES: [&[u8]; 3] = [b"cnv_key_", b"cnv_lease_", b"cnv_session_"];
    let mut output = String::with_capacity(text.len());
    let mut copied = 0;
    let mut priority = PREFIXES.len();
    for (index, byte) in text.bytes().enumerate() {
        if !byte.is_ascii_alphanumeric() && !matches!(byte, b'_' | b'-') {
            if priority < PREFIXES.len() {
                copied = index;
                priority = PREFIXES.len();
            }
        } else if byte == b'c' {
            // Preserve prefix precedence within each token: only an
            // earlier-priority marker starts a new replacement.
            if let Some(next) = PREFIXES[..priority]
                .iter()
                .position(|prefix| text.as_bytes()[index..].starts_with(prefix))
            {
                if priority == PREFIXES.len() {
                    output.push_str(&text[copied..index]);
                }
                output.push_str("[redacted]");
                priority = next;
            }
        }
    }
    if priority == PREFIXES.len() {
        output.push_str(&text[copied..]);
    }
    output
}

struct Received {
    body: Value,
    headers: header::HeaderMap,
}

async fn reply(request: RequestBuilder, id: Option<Uuid>) -> Result<Received> {
    let response = request.send().await.map_err(|_| Problem::transport(id))?;
    read_reply(response, id).await
}

async fn read_reply(mut response: Response, id: Option<Uuid>) -> Result<Received> {
    let status = response.status();
    let headers = response.headers().clone();
    let retry_after = headers
        .get(header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok());
    if !status.is_success()
        && matches!(status.as_u16(), 408 | 504)
        && response.content_length() == Some(0)
    {
        return Err(Problem::from_status(
            status.as_u16(),
            &Value::Null,
            id,
            retry_after,
        ));
    }
    let mut data = Vec::new();
    while let Some(bytes) = response.chunk().await.map_err(|_| Problem::transport(id))? {
        if data.len() + bytes.len() > MAX_API_BYTES {
            return Err(if id.is_some() {
                Problem::transport(id)
            } else {
                Problem::local("result_limit_exceeded")
            });
        }
        data.extend_from_slice(&bytes);
    }
    let body = if data.is_empty() {
        json!({})
    } else {
        serde_json::from_slice(&data).map_err(|_| {
            if status.is_success() {
                Problem::transport(id)
            } else {
                Problem::from_status(status.as_u16(), &Value::Null, id, retry_after)
            }
        })?
    };
    if !status.is_success() {
        return Err(Problem::from_status(
            status.as_u16(),
            &body,
            id,
            retry_after,
        ));
    }
    Ok(Received { body, headers })
}

pub(super) struct Target<'a> {
    client: &'a Client,
    scope: (Uuid, Uuid),
    claim_id: Uuid,
    path: String,
    key: header::HeaderValue,
}

fn call(channel: Uuid, operation: &str, mutation: Option<u64>, arguments: Value) -> Value {
    let mut call = json!({"channel":channel, "request":{"version":1,"operation":operation,"arguments":arguments}});
    if let Some(value) = mutation {
        call["request"]["mutation"] = json!(value);
    }
    call
}

impl Target<'_> {
    async fn evict_if_ended<T>(&self, result: Result<T>, lifecycle: bool) -> Result<T> {
        if result.as_ref().is_err_and(|problem| {
            // Lifecycle calls also return capability_lease_ended during
            // preemption notice, while other capabilities still work.
            problem.code == "not_found" || (!lifecycle && problem.code == "capability_lease_ended")
        }) {
            let mut leases = self.client.leases.lock().await;
            if leases
                .get(&self.scope)
                .is_some_and(|claim| claim.operation_id == self.claim_id)
            {
                leases.remove(&self.scope);
            }
        }
        result
    }

    pub async fn advertisement(&self) -> Result<Value> {
        let request = self.client.request(
            Method::GET,
            &format!("{}/capabilities", self.path),
            &self.key,
        );
        Ok(self
            .evict_if_ended(reply(request, None).await, false)
            .await?
            .body)
    }

    pub async fn invoke(
        &self,
        channel: Uuid,
        operation: &str,
        mutation: Option<u64>,
        args: Value,
        id: Option<Uuid>,
    ) -> Result<Value> {
        let request = self
            .client
            .request(
                Method::PUT,
                &format!("{}/capabilities/{operation}", self.path),
                &self.key,
            )
            .json(&call(channel, operation, mutation, args));
        let lifecycle = operation.starts_with("lifecycle.");
        let request = if lifecycle {
            request.header(
                "Operation-Id",
                id.expect("lifecycle operation ID").to_string(),
            )
        } else {
            request
        };
        Ok(self
            .evict_if_ended(reply(request, id).await, lifecycle)
            .await?
            .body)
    }

    async fn connect(&self, protocol: &'static str) -> Result<Socket> {
        let key = generate_key();
        let response = self
            .client
            .request(
                Method::GET,
                &format!("{}/capability-stream", self.path),
                &self.key,
            )
            .version(reqwest::Version::HTTP_11)
            .header(header::CONNECTION, "Upgrade")
            .header(header::UPGRADE, "websocket")
            .header("Sec-WebSocket-Version", "13")
            .header("Sec-WebSocket-Key", &key)
            .header("Sec-WebSocket-Protocol", protocol)
            .send()
            .await
            .map_err(|_| Problem::transport(None))?;
        if response.status() != StatusCode::SWITCHING_PROTOCOLS {
            read_reply(response, None).await?;
            return Err(Problem::local("invalid_api_response"));
        }
        let expected = derive_accept_key(key.as_bytes());
        let headers = response.headers();
        if headers
            .get("sec-websocket-accept")
            .and_then(|value| value.to_str().ok())
            != Some(expected.as_str())
            || headers
                .get("sec-websocket-protocol")
                .and_then(|value| value.to_str().ok())
                != Some(protocol)
        {
            return Err(Problem::local("invalid_api_response"));
        }
        let stream = response
            .upgrade()
            .await
            .map_err(|_| Problem::transport(None))?;
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_API_BYTES))
            .max_frame_size(Some(MAX_API_BYTES));
        Ok(WebSocketStream::from_raw_socket(stream, Role::Client, Some(config)).await)
    }

    pub async fn inspect(&self, channel: Uuid, args: Value) -> Result<Value> {
        let result = tokio::time::timeout(REQUEST_TIMEOUT, async {
            let mut socket = self.connect("canaveral.capability.v1").await?;
            send(&mut socket, call(channel, "commands.inspect", None, args)).await?;
            let frame = event(&mut socket).await?;
            if frame["type"] == "result" {
                Ok(frame["value"].clone())
            } else {
                Err(Problem::local("invalid_api_response"))
            }
        })
        .await
        .map_err(|_| Problem::transport(None))?;
        self.evict_if_ended(result, false).await
    }

    pub async fn screenshot(&self, channel: Uuid, view: u64) -> Result<Vec<u8>> {
        let result = tokio::time::timeout(REQUEST_TIMEOUT, async {
            let mut socket = self.connect("canaveral.display.v1").await?;
            send(
                &mut socket,
                call(
                    channel,
                    "display.frames",
                    None,
                    json!({"view":view,"cursor":0,"control":1}),
                ),
            )
            .await?;
            if event(&mut socket).await?["type"] != "open" {
                return Err(Problem::local("invalid_api_response"));
            }
            send(
                &mut socket,
                json!({"type":"credit","bytes":MAX_DISPLAY_BYTES}),
            )
            .await?;
            let mut manifest = None;
            let mut image = Vec::new();
            while let Some(message) = socket.next().await {
                match message.map_err(|_| Problem::transport(None))? {
                    Message::Text(text) => {
                        let frame = parse_event(text.as_str())?;
                        match frame["type"].as_str() {
                            Some("resize") if manifest.is_none() => {}
                            Some("frame")
                                if manifest.is_none() && frame["frame"]["mime"] == "image/png" =>
                            {
                                let expected: Manifest =
                                    serde_json::from_value(frame["frame"]["manifest"].clone())
                                        .map_err(|_| Problem::local("invalid_api_response"))?;
                                if expected.bytes > MAX_DISPLAY_BYTES as u64 {
                                    return Err(Problem::local("result_limit_exceeded"));
                                }
                                let sequence = frame["frame"]["sequence"]
                                    .as_u64()
                                    .filter(|value| *value != 0)
                                    .ok_or_else(|| Problem::local("invalid_api_response"))?;
                                let width = frame["frame"]["width"]
                                    .as_u64()
                                    .filter(|w| (1..=1280).contains(w))
                                    .ok_or_else(|| Problem::local("invalid_api_response"))?;
                                let height = frame["frame"]["height"]
                                    .as_u64()
                                    .filter(|h| (1..=1024).contains(h))
                                    .ok_or_else(|| Problem::local("invalid_api_response"))?;
                                manifest = Some((expected, sequence, width as u32, height as u32));
                            }
                            Some("frame_end") => {
                                let (expected, sequence, width, height) = manifest
                                    .ok_or_else(|| Problem::local("invalid_api_response"))?;
                                if frame["sequence"].as_u64() != Some(sequence)
                                    || expected.bytes != image.len() as u64
                                    || expected.sha256 != format!("{:x}", Sha256::digest(&image))
                                    || !valid_png_header(&image, width, height)
                                {
                                    return Err(Problem::local("integrity_mismatch"));
                                }
                                let _ = send(&mut socket, json!({"type":"close"})).await;
                                return Ok(image);
                            }
                            _ => return Err(Problem::local("invalid_api_response")),
                        }
                    }
                    Message::Binary(bytes)
                        if manifest.as_ref().is_some_and(|(expected, _, _, _)| {
                            image.len() + bytes.len() <= expected.bytes as usize
                        }) =>
                    {
                        image.extend_from_slice(&bytes)
                    }
                    Message::Ping(_) | Message::Pong(_) => {}
                    _ => return Err(Problem::local("invalid_api_response")),
                }
            }
            Err(Problem::transport(None))
        })
        .await
        .map_err(|_| Problem::transport(None))?;
        self.evict_if_ended(result, false).await
    }
}

fn valid_png_header(image: &[u8], width: u32, height: u32) -> bool {
    image.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\x0dIHDR")
        && image.get(16..20) == Some(width.to_be_bytes().as_slice())
        && image.get(20..24) == Some(height.to_be_bytes().as_slice())
}

async fn send(socket: &mut Socket, value: Value) -> Result<()> {
    socket
        .send(Message::Text(value.to_string().into()))
        .await
        .map_err(|_| Problem::transport(None))
}

async fn event(socket: &mut Socket) -> Result<Value> {
    while let Some(message) = socket.next().await {
        match message.map_err(|_| Problem::transport(None))? {
            Message::Text(text) => return parse_event(text.as_str()),
            Message::Ping(_) | Message::Pong(_) => {}
            _ => break,
        }
    }
    Err(Problem::transport(None))
}

fn parse_event(text: &str) -> Result<Value> {
    let frame: Value =
        serde_json::from_str(text).map_err(|_| Problem::local("invalid_api_response"))?;
    if frame["type"] == "problem" {
        let problem = &frame["problem"];
        return Err(Problem::from_status(
            problem["status"].as_u64().unwrap_or(500) as u16,
            problem,
            None,
            None,
        ));
    }
    Ok(frame)
}

#[cfg(test)]
mod tests {
    use super::*;
    use canaveral_domain::ErrorCode;

    #[tokio::test]
    async fn mcp_capability_lease_ended_evicts_except_during_lifecycle_notice() {
        let scope = (Uuid::new_v4(), Uuid::new_v4());
        let claim_id = Uuid::new_v4();
        let key = header::HeaderValue::from_static("fixture");
        let client = Client {
            api: Api {
                base: String::new(),
                http: reqwest::Client::new(),
                session_file: Default::default(),
                operation_id: None,
            },
            key: key.clone(),
            collection: String::new(),
            leases: Mutex::new(HashMap::from([(
                scope,
                Claim {
                    operation_id: claim_id,
                    generation: 1,
                    key: Some(key.clone()),
                },
            )])),
        };
        let target = Target {
            client: &client,
            scope,
            claim_id,
            path: String::new(),
            key,
        };
        // The API returns this same code for lifecycle calls during an active
        // preemption notice and for other capabilities when a lease has ended.
        let ended = Problem::local(ErrorCode::CapabilityLeaseEnded.code());
        for lifecycle in [true, false] {
            let result = target
                .evict_if_ended::<()>(Err(ended.clone()), lifecycle)
                .await;
            assert_eq!(result.unwrap_err().code, ended.code);
            assert_eq!(client.leases.lock().await.contains_key(&scope), lifecycle);
        }
    }

    #[test]
    fn mcp_preserves_stable_api_errors() {
        let operation = Uuid::from_u128(1);
        for code in ErrorCode::ALL {
            let body = json!({"code":code.code(),"detail":"arbitrary remote details"});
            let refusal = Problem::from_status(code.status(), &body, None, Some(2));
            assert_eq!(refusal.code, code.code());
            assert_eq!(refusal.status, Some(code.status()));
            assert_eq!(refusal.retry_after, Some(2));

            let refusal = Problem::from_status(code.status(), &body, Some(operation), None);
            if matches!(code.status(), 408 | 504) {
                assert_eq!(refusal.code, "outcome_unknown");
                assert_eq!(refusal.api_code.as_deref(), Some(code.code()));
            } else {
                assert_eq!(refusal.code, code.code());
            }
            assert_eq!(refusal.operation_id, Some(operation));
        }
    }

    #[test]
    fn mcp_redacts_credential_shaped_output() {
        let mut reply = json!({"id":"cnv_key_example","result":{
            "cnv_lease_example":"before cnv_lease_example after cnv_session_example"
        }});
        redact(&mut reply);
        assert_eq!(
            reply,
            json!({"id":"[redacted]","result":{
                "[redacted]":"before [redacted] after [redacted]"
            }})
        );
    }

    #[test]
    fn mcp_redacts_dense_markers_in_one_pass() {
        let input = "cnv_key_ ".repeat(MAX_API_BYTES / 9);
        let start = std::time::Instant::now();
        assert_eq!(redact_text(&input), "[redacted] ".repeat(MAX_API_BYTES / 9));
        assert!(start.elapsed() < Duration::from_secs(2));

        assert_eq!(
            redact_text("βcnv_session_a-cnv_lease_b_cnv_key_c-cnv_session_d😃cnv_key_"),
            "β[redacted][redacted][redacted]😃[redacted]"
        );
    }
}
