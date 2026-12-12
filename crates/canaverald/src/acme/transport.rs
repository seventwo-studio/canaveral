use super::{AuthorityError, Directory, OPERATION_TIMEOUT};
use axum::body::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::{Request, StatusCode};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::{
    client::legacy::{connect::HttpConnector, Client as HyperClient},
    rt::TokioExecutor,
};
use instant_acme::{BodyWrapper, BytesResponse, Error, HttpClient};
use std::{future::Future, pin::Pin};

const MAX_RESPONSE_BYTES: usize = 256 * 1024;
type Connector = HttpsConnector<HttpConnector>;

pub(super) struct Client {
    directory: Directory,
    http: HyperClient<Connector, BodyWrapper<Bytes>>,
}

impl Client {
    pub(super) fn new(directory: Directory) -> Result<Self, AuthorityError> {
        let connector = HttpsConnectorBuilder::new()
            .with_provider_and_native_roots(rustls::crypto::ring::default_provider())
            .map_err(|_| AuthorityError::Unavailable)?
            .https_only()
            .enable_http1()
            .build();
        Ok(Self::with_connector(directory, connector))
    }

    pub(super) fn with_connector(directory: Directory, connector: Connector) -> Self {
        Self {
            directory,
            http: HyperClient::builder(TokioExecutor::new()).build(connector),
        }
    }
}

impl HttpClient for Client {
    fn request(
        &self,
        request: Request<BodyWrapper<Bytes>>,
    ) -> Pin<Box<dyn Future<Output = Result<BytesResponse, Error>> + Send>> {
        if !self.directory.allows(request.uri()) {
            return Box::pin(async {
                Err("ACME request is outside the configured authority".into())
            });
        }
        let response = self.http.request(request);
        Box::pin(async move {
            tokio::time::timeout(OPERATION_TIMEOUT, async move {
                let response = response
                    .await
                    .map_err(|_| Error::from("ACME transport unavailable"))?;
                if response.status().is_redirection()
                    || response.status() == StatusCode::SWITCHING_PROTOCOLS
                {
                    return Err("unsupported ACME response status".into());
                }
                let (parts, body) = response.into_parts();
                let bytes = Limited::new(body, MAX_RESPONSE_BYTES)
                    .collect()
                    .await
                    .map_err(|_| Error::from("could not read bounded ACME response body"))?
                    .to_bytes();
                Ok(BytesResponse::from(hyper::Response::from_parts(
                    parts,
                    Full::new(bytes),
                )))
            })
            .await
            .map_err(|_| Error::from("ACME transport timed out"))?
        })
    }
}
