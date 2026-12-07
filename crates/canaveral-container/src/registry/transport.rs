use super::document::{check_digest, manifest_type, Blob};
use super::{digest, valid_digest, PullError, RegistryClient, Repository, MANIFEST_ACCEPT};
use reqwest::header::{
    HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, CONTENT_ENCODING, CONTENT_TYPE, LOCATION,
    WWW_AUTHENTICATE,
};
use reqwest::{Response, StatusCode, Url};
use serde::Deserialize;

const MAX_REDIRECTS: usize = 5;
const MAX_AUTH_BYTES: u64 = 16 * 1024;
const MAX_URL_BYTES: usize = 4096;

pub(super) struct Session<'a> {
    client: &'a RegistryClient,
    name: &'a Repository,
    base: Url,
    token: Option<HeaderValue>,
    remaining: u64,
}

impl<'a> Session<'a> {
    pub(super) fn new(client: &'a RegistryClient, name: &'a Repository) -> Result<Self, PullError> {
        let base = Url::parse(&format!("{}://{}/", client.scheme(), name.registry))
            .map_err(|_| PullError::Reference)?;
        client.check_url(&base, PullError::Reference)?;
        Ok(Self {
            client,
            name,
            base,
            token: None,
            remaining: client.limits.total_bytes,
        })
    }

    pub(super) fn check_total(&self, count: u64) -> Result<(), PullError> {
        if count > self.remaining {
            return Err(PullError::TotalSize);
        }
        Ok(())
    }

    pub(super) async fn manifest(
        &mut self,
        selector: &str,
        expected: Option<&Blob>,
    ) -> Result<(Blob, Vec<u8>), PullError> {
        let max = self.client.limits.manifest_bytes;
        if let Some(expected) = expected {
            expected.validate_size(max, PullError::ManifestSize)?;
            if !manifest_type(&expected.media_type) {
                return Err(PullError::MediaType);
            }
            if selector != expected.digest {
                return Err(PullError::InvalidDocument);
            }
        }
        let response = self
            .get("manifests", selector, Some(MANIFEST_ACCEPT))
            .await?;
        let media_type = content_type(response.headers())
            .filter(|media| manifest_type(media))
            .ok_or(PullError::MediaType)?
            .to_owned();
        if expected.is_some_and(|desc| desc.media_type != media_type) {
            return Err(PullError::MediaType);
        }
        let header_digest =
            single_header(response.headers(), "docker-content-digest")?.map(str::to_owned);
        let mut body = Body::new(
            response,
            max,
            expected.map(|blob| blob.size),
            PullError::ManifestSize,
            &mut self.remaining,
        )?;
        let bytes = body.collect().await?;
        let digest = digest(&bytes);
        if (valid_digest(selector) && selector != digest)
            || header_digest.is_some_and(|header| header != digest)
        {
            return Err(PullError::DigestMismatch);
        }
        Ok((
            Blob {
                digest,
                size: bytes.len() as u64,
                media_type,
                urls: Vec::new(),
                data: None,
            },
            bytes,
        ))
    }

    pub(super) async fn config(&mut self, blob: &Blob) -> Result<Vec<u8>, PullError> {
        let response = self.get("blobs", &blob.digest, None).await?;
        check_blob_type(response.headers(), blob)?;
        check_header_digest(response.headers(), blob)?;
        let mut body = Body::new(
            response,
            self.client.limits.config_bytes,
            Some(blob.size),
            PullError::ConfigSize,
            &mut self.remaining,
        )?;
        let bytes = body.collect().await?;
        check_digest(&bytes, &blob.digest)?;
        Ok(bytes)
    }

    pub(super) async fn blob(&mut self, blob: &Blob) -> Result<Body<'_>, PullError> {
        let response = self.get("blobs", &blob.digest, None).await?;
        check_blob_type(response.headers(), blob)?;
        check_header_digest(response.headers(), blob)?;
        Body::new(
            response,
            self.client.limits.layer_bytes,
            Some(blob.size),
            PullError::LayerSize,
            &mut self.remaining,
        )
    }

    async fn get(
        &mut self,
        object: &str,
        selector: &str,
        accept: Option<&str>,
    ) -> Result<Response, PullError> {
        let url = self
            .base
            .join(&format!("/v2/{}/{object}/{selector}", self.name.repository))
            .map_err(|_| PullError::Reference)?;
        let mut response = self
            .client
            .get(url.clone(), self.token.clone(), accept)
            .await?;
        if response.status() == StatusCode::UNAUTHORIZED
            && response.url().origin() == self.base.origin()
        {
            let challenge = Challenge::parse(response.headers())?;
            let auth = self.token(&challenge).await?;
            response = self.client.get(url, Some(auth.clone()), accept).await?;
            self.token = Some(auth);
        }
        match response.status() {
            StatusCode::OK => Ok(response),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => Err(PullError::Authentication),
            _ => Err(PullError::Status),
        }
    }

    async fn token(&self, challenge: &Challenge) -> Result<HeaderValue, PullError> {
        let mut endpoint = Url::parse(&challenge.realm).map_err(|_| PullError::Authentication)?;
        self.client
            .check_url(&endpoint, PullError::Authentication)?;
        let scope = format!("repository:{}:pull", self.name.repository);
        if endpoint.query().is_some()
            || challenge
                .scope
                .as_ref()
                .is_some_and(|value| *value != scope)
        {
            return Err(PullError::Authentication);
        }
        let mut authorization = self
            .client
            .credentials
            .bearer_login(
                self.client.project,
                &self.name.registry,
                &self.name.repository,
                &endpoint,
            )?
            .map(|login| {
                if login.username.len() + login.password.len() > MAX_AUTH_BYTES as usize
                    || login.username.contains(':')
                {
                    return Err(PullError::Authentication);
                }
                let request = self
                    .client
                    .client
                    .get(endpoint.clone())
                    .basic_auth(login.username, Some(login.password))
                    .build()
                    .map_err(|_| PullError::Authentication)?;
                request
                    .headers()
                    .get(AUTHORIZATION)
                    .cloned()
                    .ok_or(PullError::Authentication)
            })
            .transpose()?;
        if let Some(header) = authorization.as_mut() {
            header.set_sensitive(true);
        }
        endpoint.query_pairs_mut().append_pair("scope", &scope);
        if let Some(service) = &challenge.service {
            endpoint.query_pairs_mut().append_pair("service", service);
        }
        let response = self
            .client
            .get(endpoint, authorization, Some("application/json"))
            .await?;
        if response.status() != StatusCode::OK {
            return Err(PullError::Authentication);
        }
        let mut remaining = MAX_AUTH_BYTES;
        let mut body = Body::new(
            response,
            MAX_AUTH_BYTES,
            None,
            PullError::Authentication,
            &mut remaining,
        )?;
        let bytes = body.collect().await?;
        let token: Token = serde_json::from_slice(&bytes).map_err(|_| PullError::Authentication)?;
        let token = match (token.token, token.access_token) {
            (Some(token), None) | (None, Some(token)) => token,
            (Some(token), Some(access)) if token == access => token,
            _ => return Err(PullError::Authentication),
        };
        if token.is_empty()
            || !token
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-._~+/=".contains(&byte))
        {
            return Err(PullError::Authentication);
        }
        let mut auth = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| PullError::Authentication)?;
        auth.set_sensitive(true);
        Ok(auth)
    }
}

impl RegistryClient {
    pub(super) fn check_url(&self, url: &Url, error: PullError) -> Result<(), PullError> {
        let https = url.scheme() == "https";
        #[cfg(test)]
        let https = https
            || (self.loopback_http
                && url.scheme() == "http"
                && url.host_str() == Some("127.0.0.1"));
        if !https
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || url.as_str().len() > MAX_URL_BYTES
        {
            return Err(error);
        }
        let literal = url
            .host_str()
            .and_then(|host| host.trim_matches(['[', ']']).parse().ok());
        if literal.is_some_and(|address| !self.access.permits(address)) {
            return Err(error);
        }
        Ok(())
    }

    pub(super) async fn get(
        &self,
        mut url: Url,
        mut authorization: Option<HeaderValue>,
        accept: Option<&str>,
    ) -> Result<Response, PullError> {
        self.check_url(&url, PullError::Redirect)?;
        for hop in 0..=MAX_REDIRECTS {
            let mut request = self.client.get(url.clone());
            if let Some(header) = &authorization {
                request = request.header(AUTHORIZATION, header.clone());
            }
            if let Some(accept) = accept {
                request = request.header(ACCEPT, accept);
            }
            let response = request.send().await.map_err(|_| PullError::Transport)?;
            if !matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308) {
                return Ok(response);
            }
            let location = single_header(response.headers(), LOCATION.as_str())
                .map_err(|_| PullError::Redirect)?
                .ok_or(PullError::Redirect)?;
            if hop == MAX_REDIRECTS || location.len() > MAX_URL_BYTES {
                return Err(PullError::Redirect);
            }
            let next = url.join(location).map_err(|_| PullError::Redirect)?;
            self.check_url(&next, PullError::Redirect)?;
            // A login was explicitly authorized for the exact token URL.
            // Registry bearer headers may follow same-origin redirects.
            if next.origin() != url.origin()
                || authorization
                    .as_ref()
                    .is_some_and(|header| header.as_bytes().starts_with(b"Basic "))
            {
                authorization = None;
            }
            url = next;
        }
        Err(PullError::Redirect)
    }
}

pub(super) struct Body<'a> {
    response: Response,
    limit: PullError,
    max: u64,
    exact: Option<u64>,
    consumed: u64,
    remaining: &'a mut u64,
}

impl<'a> Body<'a> {
    fn new(
        response: Response,
        max: u64,
        exact: Option<u64>,
        limit: PullError,
        remaining: &'a mut u64,
    ) -> Result<Self, PullError> {
        if single_header(response.headers(), CONTENT_ENCODING.as_str())?
            .is_some_and(|value| !value.eq_ignore_ascii_case("identity"))
        {
            return Err(PullError::MediaType);
        }
        let length = response.content_length();
        if length.is_some_and(|n| n > max) {
            return Err(limit);
        }
        if exact.zip(length).is_some_and(|(a, b)| a != b) {
            return Err(PullError::SizeMismatch);
        }
        if exact.or(length).is_some_and(|size| size > *remaining) {
            return Err(PullError::TotalSize);
        }
        Ok(Self {
            response,
            limit,
            max,
            exact: exact.or(length),
            consumed: 0,
            remaining,
        })
    }

    pub(super) async fn next(&mut self) -> Result<Option<impl AsRef<[u8]> + use<'a>>, PullError> {
        let chunk = self.response.chunk().await.map_err(|_| {
            if self.exact.is_some_and(|size| self.consumed < size) {
                PullError::SizeMismatch
            } else {
                PullError::Transport
            }
        })?;
        let Some(chunk) = chunk else {
            if self.exact.is_some_and(|expected| self.consumed != expected) {
                return Err(PullError::SizeMismatch);
            }
            return Ok(None);
        };
        let size = chunk.len() as u64;
        if size > self.max - self.consumed {
            return Err(self.limit.clone());
        }
        self.consumed += size;
        if self.exact.is_some_and(|expected| self.consumed > expected) {
            return Err(PullError::SizeMismatch);
        }
        *self.remaining = self
            .remaining
            .checked_sub(size)
            .ok_or(PullError::TotalSize)?;
        Ok(Some(chunk))
    }

    async fn collect(&mut self) -> Result<Vec<u8>, PullError> {
        let mut data = Vec::new();
        while let Some(chunk) = self.next().await? {
            data.extend_from_slice(chunk.as_ref());
        }
        Ok(data)
    }
}

fn single_header<'a>(headers: &'a HeaderMap, name: &str) -> Result<Option<&'a str>, PullError> {
    let values = headers.get_all(name);
    let mut values = values.iter();
    let value = values
        .next()
        .map(|value| value.to_str().map_err(|_| PullError::Transport))
        .transpose()?;
    if values.next().is_some() {
        return Err(PullError::Transport);
    }
    Ok(value)
}

fn content_type(headers: &HeaderMap) -> Option<&str> {
    single_header(headers, CONTENT_TYPE.as_str())
        .ok()
        .flatten()
        .map(|value| {
            value
                .split_once(';')
                .map_or(value, |(media, _)| media)
                .trim()
        })
}

fn check_blob_type(headers: &HeaderMap, blob: &Blob) -> Result<(), PullError> {
    if single_header(headers, CONTENT_TYPE.as_str())?.is_some_and(|media| {
        let media = media
            .split_once(';')
            .map_or(media, |(media, _)| media)
            .trim();
        media != "application/octet-stream" && media != blob.media_type
    }) {
        return Err(PullError::MediaType);
    }
    Ok(())
}

fn check_header_digest(headers: &HeaderMap, blob: &Blob) -> Result<(), PullError> {
    if single_header(headers, "docker-content-digest")?.is_some_and(|value| value != blob.digest) {
        return Err(PullError::DigestMismatch);
    }
    Ok(())
}

struct Challenge {
    realm: String,
    service: Option<String>,
    scope: Option<String>,
}

impl Challenge {
    fn parse(headers: &HeaderMap) -> Result<Self, PullError> {
        let mut bearer = headers
            .get_all(WWW_AUTHENTICATE)
            .iter()
            .filter_map(|header| {
                let (scheme, parameters) = header.to_str().ok()?.split_once(' ')?;
                scheme.eq_ignore_ascii_case("bearer").then_some(parameters)
            });
        let mut raw = bearer.next().ok_or(PullError::Authentication)?.trim();
        if bearer.next().is_some() || raw.len() > MAX_URL_BYTES {
            return Err(PullError::Authentication);
        }
        let (mut realm, mut service, mut scope) = (None, None, None);
        loop {
            let (name, value) = raw.split_once('=').ok_or(PullError::Authentication)?;
            let value = value
                .trim_start()
                .strip_prefix('"')
                .ok_or(PullError::Authentication)?;
            let (value, rest) = value.split_once('"').ok_or(PullError::Authentication)?;
            // Registry challenge values are simple quoted strings. Refuse
            // escapes and controls rather than treating them as URL syntax.
            if value.is_empty() || value.bytes().any(|ch| ch == b'\\' || ch.is_ascii_control()) {
                return Err(PullError::Authentication);
            }
            let slot = match name.trim().to_ascii_lowercase().as_str() {
                "realm" => Some(&mut realm),
                "service" => Some(&mut service),
                "scope" => Some(&mut scope),
                _ => None,
            };
            if slot.is_some_and(|slot| slot.replace(value.to_owned()).is_some()) {
                return Err(PullError::Authentication);
            }
            let rest = rest.trim();
            if rest.is_empty() {
                break;
            }
            raw = rest
                .strip_prefix(',')
                .ok_or(PullError::Authentication)?
                .trim_start();
        }
        Ok(Self {
            realm: realm.ok_or(PullError::Authentication)?,
            service,
            scope,
        })
    }
}

#[derive(Deserialize)]
struct Token {
    token: Option<String>,
    access_token: Option<String>,
}
