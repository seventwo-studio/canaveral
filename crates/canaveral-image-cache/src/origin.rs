use crate::{Error, ImageId, Revision};
use std::future::Future;
use std::sync::{Arc, Mutex, Weak};
use tokio::io::AsyncRead;
use tokio::sync::watch;

pub type OriginStream = Box<dyn AsyncRead + Unpin + Send>;

/// Opens an exact project revision. Implementations must yield cooperatively
/// and stop their source work when the open future or returned stream is dropped.
/// The stream must return EOF immediately after the declared number of bytes.
/// The deadline includes an EOF probe that detects oversized bodies.
pub trait Origin: Send + Sync + 'static {
    fn open(
        &self,
        image: ImageId,
        revision: Revision,
    ) -> impl Future<Output = Result<OriginStream, Error>> + Send;
}

#[derive(Clone, Default)]
pub struct Cancellation(Arc<CancelSource>);

#[derive(Default)]
struct CancelSource {
    cancelled: watch::Sender<bool>,
    flights: Mutex<Vec<Weak<Publication>>>,
}

impl Cancellation {
    pub fn cancel(&self) {
        let mut flights = self.0.flights.lock().unwrap();
        for flight in flights.drain(..).filter_map(|flight| flight.upgrade()) {
            flight.cancel();
        }
        self.0.cancelled.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.0.cancelled.borrow()
    }

    pub async fn cancelled(&self) {
        let _ = self
            .0
            .cancelled
            .subscribe()
            .wait_for(|cancelled| *cancelled)
            .await;
    }

    pub(crate) fn link(&self, flight: &Arc<Publication>) {
        let mut flights = self.0.flights.lock().unwrap();
        if self.is_cancelled() {
            flight.cancel();
        } else {
            flights.retain(|entry| entry.strong_count() > 0);
            let flight = Arc::downgrade(flight);
            if !flights.iter().any(|entry| entry.ptr_eq(&flight)) {
                flights.push(flight);
            }
        }
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Decision {
    #[default]
    Pending,
    Cancelled,
    Claimed,
}

#[derive(Default)]
pub(crate) struct Publication(Mutex<Decision>, watch::Sender<bool>);

impl Publication {
    pub fn cancel(&self) {
        let mut decision = self.0.lock().unwrap();
        if *decision == Decision::Pending {
            *decision = Decision::Cancelled;
            self.1.send_replace(true);
        }
    }

    pub fn claim(&self) -> bool {
        let mut decision = self.0.lock().unwrap();
        if *decision != Decision::Pending {
            return false;
        }
        *decision = Decision::Claimed;
        true
    }

    pub fn is_cancelled(&self) -> bool {
        *self.1.borrow()
    }

    pub async fn cancelled(&self) {
        let _ = self.1.subscribe().wait_for(|cancelled| *cancelled).await;
    }
}

#[cfg(any(test, feature = "testing"))]
pub mod fixtures {
    use super::*;
    use rustix::fs::{self, AtFlags, FileType, Mode, OFlags};
    use std::{collections::BTreeMap, fs::File, io::Cursor, path::Path};

    #[derive(Default)]
    pub struct MemoryOrigin(pub BTreeMap<ImageId, Vec<u8>>);

    impl Origin for MemoryOrigin {
        async fn open(&self, image: ImageId, _: Revision) -> Result<OriginStream, Error> {
            let bytes = self.0.get(&image).ok_or(Error::Origin)?.clone();
            Ok(Box::new(Cursor::new(bytes)))
        }
    }

    pub struct DirectoryOrigin(File);

    impl DirectoryOrigin {
        /// The operator supplies a trusted directory. Requests never supply paths.
        pub fn open_root(path: &Path) -> Result<Self, Error> {
            let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
            Ok(Self(fs::open(path, flags, Mode::empty())?.into()))
        }
    }

    impl Origin for DirectoryOrigin {
        async fn open(&self, image: ImageId, _: Revision) -> Result<OriginStream, Error> {
            let name = image.name();
            let stat =
                fs::statat(&self.0, &name, AtFlags::SYMLINK_NOFOLLOW).map_err(|_| Error::Origin)?;
            if FileType::from_raw_mode(stat.st_mode) != FileType::RegularFile {
                return Err(Error::Origin);
            }
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            let file = File::from(
                fs::openat(&self.0, &name, flags, Mode::empty()).map_err(|_| Error::Origin)?,
            );
            if !file.metadata()?.is_file() {
                return Err(Error::Origin);
            }
            Ok(Box::new(tokio::fs::File::from_std(file)))
        }
    }

    /// Minimal HTTP/1.1 fixture. Only an explicit loopback socket is accepted.
    #[cfg(feature = "testing-http")]
    pub struct HttpOrigin(std::net::SocketAddr);

    #[cfg(feature = "testing-http")]
    impl HttpOrigin {
        pub fn new(address: std::net::SocketAddr) -> Result<Self, Error> {
            if !address.ip().is_loopback() {
                return Err(Error::Invalid);
            }
            Ok(Self(address))
        }
    }

    #[cfg(feature = "testing-http")]
    impl Origin for HttpOrigin {
        async fn open(&self, image: ImageId, revision: Revision) -> Result<OriginStream, Error> {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut socket = tokio::net::TcpStream::connect(self.0)
                .await
                .map_err(|_| Error::Origin)?;
            let request = format!(
                "GET /{} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n",
                image.name(),
                self.0
            );
            socket
                .write_all(request.as_bytes())
                .await
                .map_err(|_| Error::Origin)?;
            let mut header = Vec::new();
            while !header.ends_with(b"\r\n\r\n") {
                if header.len() == 4096 {
                    return Err(Error::Origin);
                }
                header.push(socket.read_u8().await.map_err(|_| Error::Origin)?);
            }
            let header = std::str::from_utf8(&header).map_err(|_| Error::Origin)?;
            let mut lines = header.split("\r\n");
            if lines.next() != Some("HTTP/1.1 200 OK") {
                return Err(Error::Origin);
            }
            let mut sizes = lines.filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then_some(value.trim())
            });
            let declared: u64 = sizes
                .next()
                .ok_or(Error::Origin)?
                .parse()
                .map_err(|_| Error::Origin)?;
            if sizes.next().is_some() {
                return Err(Error::Origin);
            }
            if declared > revision.size {
                return Err(Error::Oversize);
            }
            // Read to close so the cache can detect bytes beyond the declared
            // revision. The cache's shared deadline bounds a stalled peer.
            Ok(Box::new(socket))
        }
    }
}
