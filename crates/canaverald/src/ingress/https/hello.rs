use super::HttpsRefusal;
use rustls::server::Acceptor;
use std::{io::Cursor, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt};

const RECORD_HEADER: usize = 5;
const MAX_RECORD: usize = 16 * 1024;
const HELLO_TIMEOUT: Duration = Duration::from_secs(2);

fn record_length(header: &[u8]) -> Option<usize> {
    let [22, 3, 0..=3, high, low] = *header else {
        return None;
    };
    let size = usize::from(u16::from_be_bytes([high, low]));
    (4..=MAX_RECORD).contains(&size).then_some(size)
}

pub(super) fn server_name(prefix: &[u8]) -> Option<String> {
    let (header, hello) = prefix.split_at_checked(RECORD_HEADER)?;
    if record_length(header)? != hello.len() {
        return None;
    }
    let [1, high, mid, low] = *hello.get(..4)? else {
        return None;
    };
    if u32::from_be_bytes([0, high, mid, low]) as usize != hello.len() - 4 {
        return None;
    }
    let mut acceptor = Acceptor::default();
    let mut input = Cursor::new(prefix);
    while input.position() < prefix.len() as u64 {
        if acceptor.read_tls(&mut input).ok()? == 0 {
            return None;
        }
    }
    let accepted = acceptor.accept().ok()??;
    let hello = accepted.client_hello();
    let name = hello.server_name()?;
    if !name.is_ascii() || name.ends_with('.') {
        return None;
    }
    let normalized = name.to_ascii_lowercase();
    (canaveral_domain::canonical_hostname(name).ok()? == normalized).then_some(normalized)
}

pub(super) async fn read_hello(
    stream: &mut (impl AsyncRead + Unpin),
) -> Result<(String, Vec<u8>), HttpsRefusal> {
    async fn read(stream: &mut (impl AsyncRead + Unpin)) -> Option<(String, Vec<u8>)> {
        let mut header = [0; RECORD_HEADER];
        stream.read_exact(&mut header).await.ok()?;
        let size = record_length(&header)?;
        let mut prefix = vec![0; RECORD_HEADER + size];
        prefix[..RECORD_HEADER].copy_from_slice(&header);
        stream.read_exact(&mut prefix[RECORD_HEADER..]).await.ok()?;
        Some((server_name(&prefix)?, prefix))
    }

    tokio::time::timeout(HELLO_TIMEOUT, read(stream))
        .await
        .map_err(|_| HttpsRefusal::ClientHelloTimeout)?
        .ok_or(HttpsRefusal::InvalidClientHello)
}
