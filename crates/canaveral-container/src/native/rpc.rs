use crate::Error;
use http_body_util::{BodyExt, Full};
use hyper::{body::Bytes, client::conn::http2, Request};
use hyper_util::rt::{TokioExecutor, TokioIo};
use prost::Message;
use std::os::unix::fs::MetadataExt;
use std::time::Duration;
use tokio::net::UnixStream;

const MAX_MESSAGE: usize = 8 * 1024 * 1024;

pub(super) struct Socket<'a> {
    pub path: &'a std::path::Path,
    pub uid: u32,
    pub hierarchy: (u64, u64),
}

impl Socket<'_> {
    pub(super) async fn invoke<T: Message + Default>(
        &self,
        namespace: &str,
        service: &str,
        method: &str,
        message: impl Message,
    ) -> Result<Option<T>, Error> {
        match self
            .invoke_stream(namespace, service, method, message)
            .await?
        {
            None => Ok(None),
            Some(mut records) if records.len() == 1 => Ok(records.pop()),
            _ => Err(Error::EngineUnavailable),
        }
    }

    pub(super) async fn invoke_stream<T: Message + Default>(
        &self,
        namespace: &str,
        service: &str,
        method: &str,
        message: impl Message,
    ) -> Result<Option<Vec<T>>, Error> {
        let run = async {
            let stream = UnixStream::connect(self.path)
                .await
                .map_err(|_| Error::EngineUnavailable)?;
            let peer = stream.peer_cred().map_err(|_| Error::EngineUnavailable)?;
            let pid = peer
                .pid()
                .filter(|pid| *pid > 0)
                .ok_or(Error::EngineUnavailable)?;
            if peer.uid() != self.uid
                || std::fs::read_link(format!("/proc/{pid}/ns/cgroup"))?
                    != std::fs::read_link("/proc/self/ns/cgroup")?
            {
                return Err(Error::EngineUnavailable);
            }
            let hierarchy = std::fs::metadata(format!("/proc/{pid}/root/sys/fs/cgroup"))?;
            if (hierarchy.dev(), hierarchy.ino()) != self.hierarchy {
                return Err(Error::EngineUnavailable);
            }
            let (mut client, connection) =
                http2::handshake(TokioExecutor::new(), TokioIo::new(stream))
                    .await
                    .map_err(|_| Error::EngineUnavailable)?;
            let _driver = AbortOnDrop(tokio::spawn(connection).abort_handle());
            call(&mut client, namespace, service, method, message).await
        };
        tokio::time::timeout(Duration::from_secs(8), run)
            .await
            .map_err(|_| Error::EngineUnavailable)?
    }
}

struct AbortOnDrop(tokio::task::AbortHandle);
impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn call<T: Message + Default>(
    client: &mut http2::SendRequest<Full<Bytes>>,
    namespace: &str,
    service: &str,
    method: &str,
    message: impl Message,
) -> Result<Option<Vec<T>>, Error> {
    let length = message.encoded_len();
    if length > MAX_MESSAGE {
        return Err(Error::EngineUnavailable);
    }
    let mut body = Vec::with_capacity(length + 5);
    body.push(0);
    body.extend((length as u32).to_be_bytes());
    message
        .encode(&mut body)
        .map_err(|_| Error::EngineUnavailable)?;
    let request = Request::post(format!(
        "http://localhost/containerd.services.{service}/{method}"
    ))
    .header("content-type", "application/grpc")
    .header("te", "trailers")
    .header("grpc-timeout", "8S")
    .header("containerd-namespace", namespace)
    .body(Full::new(Bytes::from(body)))
    .map_err(|_| Error::EngineUnavailable)?;
    let response = client
        .send_request(request)
        .await
        .map_err(|_| Error::EngineUnavailable)?;
    if !response.status().is_success()
        || !response
            .headers()
            .get("content-type")
            .is_some_and(|header| header.as_bytes().starts_with(b"application/grpc"))
    {
        return Err(Error::EngineUnavailable);
    }
    let mut status = response.headers().get("grpc-status").cloned();
    let mut stream = response.into_body();
    let mut received = Vec::new();
    while let Some(frame) = stream.frame().await {
        let frame = frame.map_err(|_| Error::EngineUnavailable)?;
        if let Some(data) = frame.data_ref() {
            if received.len() + data.len() > MAX_MESSAGE + 5 {
                return Err(Error::EngineUnavailable);
            }
            received.extend(data);
        }
        if let Some(trailers) = frame.trailers_ref() {
            status = trailers.get("grpc-status").cloned();
        }
    }
    match status.as_ref().map(|status| status.as_bytes()) {
        Some(b"5") if received.is_empty() => Ok(None),
        Some(b"0") => {
            let mut messages = Vec::new();
            let mut remaining = received.as_slice();
            while !remaining.is_empty() {
                let [0, a, b, c, d, payload @ ..] = remaining else {
                    return Err(Error::EngineUnavailable);
                };
                if messages.len() == 16384 {
                    return Err(Error::EngineUnavailable);
                }
                let length = u32::from_be_bytes([*a, *b, *c, *d]) as usize;
                let (message, rest) = payload
                    .split_at_checked(length)
                    .ok_or(Error::EngineUnavailable)?;
                messages.push(T::decode(message).map_err(|_| Error::EngineUnavailable)?);
                remaining = rest;
            }
            Ok(Some(messages))
        }
        _ => Err(Error::EngineUnavailable),
    }
}
