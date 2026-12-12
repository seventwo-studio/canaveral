use super::{
    pending::Pending,
    process::{acknowledge, close_channel},
    transport::{deadline, Connection, Dialer},
    CapabilityResult,
};
use canaveral_capability::{
    path_parts, ByteRange, Bytes, Download, DownloadReady, Empty, FileInfo, FileKind, Limits,
    Manifest, Operation, Page, Reply, Request, TransferId, TransferPosition, Upload, Verifier,
    Write, Written, CHUNK_BYTES,
};
use canaveral_domain::ErrorCode;
use russh_sftp::{
    client::{error::Error as SftpError, Config, RawSftpSession},
    protocol::{FileAttributes, OpenFlags, SftpHandle, StatusCode},
};
use std::{collections::BTreeMap, sync::Arc};
use uuid::Uuid;

const SFTP_PACKET: u32 = 64 * 1024;
const MAX_HANDLE_BYTES: usize = 256;

fn code(error: SftpError) -> ErrorCode {
    match error {
        SftpError::Status(status) => match status.status_code {
            StatusCode::NoSuchFile => ErrorCode::CapabilityNotFound,
            StatusCode::PermissionDenied => ErrorCode::CapabilityPermissionDenied,
            StatusCode::OpUnsupported => ErrorCode::CapabilityUnsupported,
            StatusCode::ConnectionLost | StatusCode::NoConnection => {
                ErrorCode::CapabilityChannelLost
            }
            _ => ErrorCode::CapabilityIo,
        },
        SftpError::Limited(_) => ErrorCode::CapabilityLimitExceeded,
        _ => ErrorCode::CapabilityChannelLost,
    }
}

async fn checked<T>(
    call: impl std::future::Future<Output = Result<T, SftpError>>,
) -> CapabilityResult<T> {
    deadline(call)
        .await
        .map_err(|_| ErrorCode::CapabilityChannelLost)?
        .map_err(code)
}

struct Uploading {
    intent: canaveral_capability::UploadBegin,
    verifier: Verifier,
    data: Vec<u8>,
}

#[derive(Default)]
pub(super) struct Files {
    session: Option<Sftp>,
    uploads: BTreeMap<u64, Uploading>,
    downloads: BTreeMap<u64, Vec<u8>>,
}

impl Files {
    /// The file session holds its own transport. One that has closed is
    /// replaced on the next call; the call that saw it close already failed.
    async fn remote(&mut self, dialer: &Dialer) -> CapabilityResult<&Sftp> {
        if self
            .session
            .as_ref()
            .is_some_and(|sftp| sftp.connection.handle.is_closed())
        {
            self.session = None;
        }
        if self.session.is_none() {
            self.session = Some(Sftp::open(dialer).await?);
        }
        self.session.as_ref().ok_or(ErrorCode::Internal)
    }

    fn admit(&self, limits: &Limits) -> CapabilityResult<()> {
        if self.uploads.len() + self.downloads.len() >= limits.concurrent_transfers as usize {
            return Err(ErrorCode::CapabilityLimitExceeded);
        }
        Ok(())
    }

    pub async fn invoke(
        &mut self,
        dialer: &Dialer,
        request: Request,
        limits: &Limits,
        pending: &Arc<Pending<1>>,
    ) -> CapabilityResult<Reply> {
        let reply = match request.operation {
            Operation::FilesList => {
                let args = request.args().map_err(super::contract_error)?;
                Reply::from_result(Ok(self.remote(dialer).await?.list(args, limits).await?))
            }
            Operation::FilesStat => {
                let args: canaveral_capability::Path =
                    request.args().map_err(super::contract_error)?;
                let attrs = self.remote(dialer).await?.lookup(&args.path, false).await?;
                let name = args
                    .path
                    .rsplit('/')
                    .next()
                    .ok_or(ErrorCode::CapabilityInvalidPath)?;
                Reply::from_result(Ok(info(name.to_owned(), attrs)))
            }
            Operation::FilesRead => {
                let args: canaveral_capability::Read =
                    request.args().map_err(super::contract_error)?;
                if args.limit == 0 || args.limit > limits.chunk_bytes {
                    return Err(ErrorCode::CapabilityLimitExceeded);
                }
                let sftp = self.remote(dialer).await?;
                let handle = sftp.open_read(&args.path).await?;
                let read = sftp
                    .read(&handle, args.offset, args.limit, limits.file_bytes)
                    .await;
                checked(sftp.raw.close(handle)).await?;
                Reply::from_result(Ok(read?))
            }
            Operation::FilesWrite => {
                let args: Write = request.args().map_err(super::contract_error)?;
                pending.check()?;
                self.remote(dialer)
                    .await?
                    .write(
                        &args.path,
                        args.mode,
                        args.replace,
                        args.data.as_slice(),
                        (pending, mutation(&request)?),
                    )
                    .await?;
                Reply::from_result(Ok(Written {
                    bytes: args.data.as_slice().len() as u32,
                }))
            }
            Operation::FilesDelete => {
                pending.check()?;
                let args: canaveral_capability::Path =
                    request.args().map_err(super::contract_error)?;
                let sftp = self.remote(dialer).await?;
                let attrs = sftp.lookup(&args.path, false).await?;
                if attrs.is_dir() {
                    checked(sftp.raw.rmdir(args.path)).await?;
                } else if attrs.is_regular() {
                    checked(sftp.raw.remove(args.path)).await?;
                } else {
                    return Err(ErrorCode::CapabilityInvalidPath);
                }
                Reply::from_result(Ok(Empty {}))
            }
            Operation::FilesUpload => self.upload(dialer, request, limits, pending).await?,
            Operation::FilesDownload => self.download(dialer, request, limits).await?,
            _ => return Err(ErrorCode::CapabilityUnsupported),
        };
        Ok(reply)
    }

    async fn upload(
        &mut self,
        dialer: &Dialer,
        request: Request,
        limits: &Limits,
        pending: &Arc<Pending<1>>,
    ) -> CapabilityResult<Reply> {
        let args: Upload = request.args().map_err(super::contract_error)?;
        let position =
            |transfer, offset| Reply::from_result(Ok(TransferPosition { transfer, offset }));
        match args {
            Upload::Begin(intent) => {
                pending.check()?;
                self.admit(limits)?;
                check_mode(intent.mode)?;
                let verifier = Verifier::new(intent.manifest.clone(), limits.transfer_bytes)
                    .map_err(super::contract_error)?;
                self.remote(dialer)
                    .await?
                    .destination(&intent.path, intent.replace)
                    .await?;
                let id = mutation(&request)?;
                self.uploads.insert(
                    id,
                    Uploading {
                        data: Vec::with_capacity(verifier.manifest().bytes as usize),
                        intent,
                        verifier,
                    },
                );
                Ok(position(id, 0))
            }
            Upload::Chunk(args) => {
                let upload = self
                    .uploads
                    .get_mut(&args.transfer)
                    .ok_or(ErrorCode::CapabilityNotFound)?;
                upload
                    .verifier
                    .chunk(args.offset, &args.data)
                    .map_err(super::contract_error)?;
                upload.data.extend_from_slice(args.data.as_slice());
                Ok(position(args.transfer, upload.verifier.offset()))
            }
            Upload::Status(args) => {
                let upload = self
                    .uploads
                    .get(&args.transfer)
                    .ok_or(ErrorCode::CapabilityNotFound)?;
                Ok(position(args.transfer, upload.verifier.offset()))
            }
            Upload::Finish(args) => {
                pending.check()?;
                let upload = self
                    .uploads
                    .remove(&args.transfer)
                    .ok_or(ErrorCode::CapabilityNotFound)?;
                upload.verifier.finish().map_err(super::contract_error)?;
                let intent = &upload.intent;
                self.remote(dialer)
                    .await?
                    .write(
                        &intent.path,
                        intent.mode,
                        intent.replace,
                        &upload.data,
                        (pending, mutation(&request)?),
                    )
                    .await?;
                Ok(position(args.transfer, upload.verifier.offset()))
            }
            Upload::Abort(args) => {
                self.uploads
                    .remove(&args.transfer)
                    .ok_or(ErrorCode::CapabilityNotFound)?;
                Ok(Reply::from_result(Ok(Empty {})))
            }
            Upload::Unknown => Err(ErrorCode::CapabilityUnsupported),
        }
    }

    async fn download(
        &mut self,
        dialer: &Dialer,
        request: Request,
        limits: &Limits,
    ) -> CapabilityResult<Reply> {
        let args: Download = request.args().map_err(super::contract_error)?;
        match args {
            Download::Open(args) => {
                self.admit(limits)?;
                let sftp = self.remote(dialer).await?;
                let handle = sftp.open_read(&args.path).await?;
                let max = limits.transfer_bytes;
                let data = sftp.snapshot(&handle, max).await;
                checked(sftp.raw.close(handle)).await?;
                let data = data?;
                let manifest = Manifest::of(&data);
                let transfer = mutation(&request)?;
                self.downloads.insert(transfer, data);
                Ok(Reply::from_result(Ok(DownloadReady { transfer, manifest })))
            }
            Download::Read(args) => {
                if args.limit == 0 || args.limit > limits.chunk_bytes {
                    return Err(ErrorCode::CapabilityLimitExceeded);
                }
                let data = self
                    .downloads
                    .get(&args.transfer)
                    .ok_or(ErrorCode::CapabilityNotFound)?;
                let offset = usize::try_from(args.offset).map_err(|_| ErrorCode::InvalidRequest)?;
                let remaining = data.get(offset..).ok_or(ErrorCode::InvalidRequest)?;
                let count = remaining.len().min(args.limit as usize);
                let bytes =
                    Bytes::new(remaining[..count].to_vec()).map_err(super::contract_error)?;
                Ok(Reply::from_result(Ok(ByteRange {
                    offset: args.offset,
                    data: bytes,
                    eof: count == remaining.len(),
                })))
            }
            Download::Close(TransferId { transfer }) => {
                self.downloads
                    .remove(&transfer)
                    .ok_or(ErrorCode::CapabilityNotFound)?;
                Ok(Reply::from_result(Ok(Empty {})))
            }
            Download::Unknown => Err(ErrorCode::CapabilityUnsupported),
        }
    }
}

fn mutation(request: &Request) -> CapabilityResult<u64> {
    request
        .mutation
        .filter(|id| *id != 0)
        .ok_or(ErrorCode::InvalidRequest)
}

struct Sftp {
    raw: RawSftpSession,
    atomic_replace: bool,
    // Declared last so the SFTP session drops before its transport.
    connection: Connection,
}

impl Sftp {
    async fn open(dialer: &Dialer) -> CapabilityResult<Self> {
        let connection = dialer.connect().await?;
        let mut channel = connection.channel().await?;
        let accepted = async {
            deadline(channel.request_subsystem(true, "sftp"))
                .await?
                .map_err(|_| ErrorCode::CapabilityChannelLost)?;
            acknowledge(&mut channel).await
        }
        .await;
        match accepted {
            Ok(true) => {}
            result => {
                close_channel(&channel).await?;
                connection.close().await;
                return Err(result.err().unwrap_or(ErrorCode::CapabilityUnsupported));
            }
        }
        let raw = RawSftpSession::new_with_config(
            channel.into_stream(),
            Config {
                max_packet_len: SFTP_PACKET,
                max_concurrent_reads: 1,
                max_concurrent_writes: 1,
                ..Default::default()
            },
        );
        let version = checked(raw.init()).await?;
        if version.version != 3 {
            return Err(ErrorCode::CapabilityChannelLost);
        }
        Ok(Self {
            raw,
            atomic_replace: version
                .extensions
                .get("posix-rename@openssh.com")
                .is_some_and(|version| version == "1"),
            connection,
        })
    }

    async fn parent(&self, path: &str, root: bool) -> CapabilityResult<()> {
        let parts = path_parts(path, root).map_err(super::contract_error)?;
        let mut prefix = String::new();
        for part in parts.iter().take(parts.len().saturating_sub(1)) {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(part);
            let dir = checked(self.raw.lstat(&prefix)).await?.attrs;
            if !dir.is_dir() {
                return Err(ErrorCode::CapabilityInvalidPath);
            }
        }
        Ok(())
    }

    async fn lookup(&self, path: &str, root: bool) -> CapabilityResult<FileAttributes> {
        self.parent(path, root).await?;
        Ok(
            checked(self.raw.lstat(if path.is_empty() { "." } else { path }))
                .await?
                .attrs,
        )
    }

    async fn open_read(&self, path: &str) -> CapabilityResult<SftpHandle> {
        if !self.lookup(path, false).await?.is_regular() {
            return Err(ErrorCode::CapabilityInvalidPath);
        }
        self.open_file(path, OpenFlags::READ, FileAttributes::default())
            .await
    }

    async fn open_file(
        &self,
        path: &str,
        flags: OpenFlags,
        attrs: FileAttributes,
    ) -> CapabilityResult<SftpHandle> {
        let handle = checked(self.raw.open(path, flags, attrs)).await?.handle;
        if handle.as_bytes().len() > MAX_HANDLE_BYTES {
            return Err(ErrorCode::CapabilityChannelLost);
        }
        Ok(handle)
    }

    async fn list(
        &self,
        args: canaveral_capability::List,
        limits: &Limits,
    ) -> CapabilityResult<Page<FileInfo>> {
        if args.limit == 0 || args.limit > limits.list_entries {
            return Err(ErrorCode::CapabilityLimitExceeded);
        }
        if !self.lookup(&args.path, true).await?.is_dir() {
            return Err(ErrorCode::CapabilityInvalidPath);
        }
        let prefix = format!("{}:", Manifest::of(args.path.as_bytes()).sha256);
        let after = args
            .cursor
            .as_deref()
            .map(|cursor| {
                let suffix = cursor
                    .strip_prefix(&prefix)
                    .ok_or(ErrorCode::CursorExpired)?;
                if path_parts(suffix, false).is_ok_and(|parts| parts.len() == 1) {
                    Ok(suffix)
                } else {
                    Err(ErrorCode::CursorExpired)
                }
            })
            .transpose()?;
        let handle = checked(self.raw.opendir(if args.path.is_empty() {
            "."
        } else {
            &args.path
        }))
        .await?
        .handle;
        if handle.as_bytes().len() > MAX_HANDLE_BYTES {
            return Err(ErrorCode::CapabilityChannelLost);
        }
        let entries = self
            .scan(
                &handle,
                after,
                args.limit as usize,
                limits.directory_scan_entries,
            )
            .await;
        checked(self.raw.close(handle)).await?;
        let (entries, more, skipped) = entries?;
        Page::fit(entries, more, limits.list_bytes as usize, skipped, |e| {
            format!("{prefix}{}", e.name)
        })
        .map_err(super::contract_error)
    }

    async fn scan(
        &self,
        handle: &SftpHandle,
        after: Option<&str>,
        keep: usize,
        maximum: u32,
    ) -> CapabilityResult<(Vec<FileInfo>, bool, u32)> {
        let mut scanned = 0u32;
        let mut skipped = 0u32;
        let mut kept = BTreeMap::new();
        let mut more = false;
        // An empty NAME packet is invalid, so each successful round consumes
        // part of the scan budget even if the server never reports EOF.
        loop {
            let batch = deadline(self.raw.readdir(handle.clone()))
                .await
                .map_err(|_| ErrorCode::CapabilityChannelLost)?;
            let batch = match batch {
                Ok(batch) if !batch.files.is_empty() => batch.files,
                Err(SftpError::Status(status)) if status.status_code == StatusCode::Eof => break,
                Err(error) => return Err(code(error)),
                _ => return Err(ErrorCode::CapabilityIo),
            };
            for entry in batch {
                scanned += 1;
                if scanned > maximum {
                    return Err(ErrorCode::CapabilityLimitExceeded);
                }
                let Ok(name) = entry.filename.into_string() else {
                    skipped += 1;
                    continue;
                };
                if name == "." || name == ".." {
                    continue;
                }
                if !path_parts(&name, false).is_ok_and(|parts| parts.len() == 1) {
                    skipped += 1;
                    continue;
                }
                if after.is_some_and(|after| name.as_str() <= after) {
                    continue;
                }
                kept.insert(name.clone(), info(name, entry.attrs));
                if kept.len() > keep {
                    kept.pop_last();
                    more = true;
                }
            }
        }
        Ok((kept.into_values().collect(), more, skipped))
    }

    async fn read_data(
        &self,
        handle: &SftpHandle,
        offset: u64,
        limit: u32,
    ) -> CapabilityResult<Vec<u8>> {
        let result = deadline(self.raw.read(handle.clone(), offset, limit))
            .await
            .map_err(|_| ErrorCode::CapabilityChannelLost)?;
        match result {
            Ok(data) if !data.data.is_empty() && data.data.len() <= limit as usize => Ok(data.data),
            Err(SftpError::Status(status)) if status.status_code == StatusCode::Eof => {
                Ok(Vec::new())
            }
            Err(error) => Err(code(error)),
            _ => Err(ErrorCode::CapabilityIo),
        }
    }

    async fn size(&self, handle: &SftpHandle, maximum: u64) -> CapabilityResult<u64> {
        let attrs = checked(self.raw.fstat(handle.clone())).await?.attrs;
        if !attrs.is_regular() {
            return Err(ErrorCode::CapabilityInvalidPath);
        }
        let size = attrs.size.ok_or(ErrorCode::CapabilityIo)?;
        if size > maximum {
            return Err(ErrorCode::CapabilityLimitExceeded);
        }
        Ok(size)
    }

    async fn read(
        &self,
        handle: &SftpHandle,
        offset: u64,
        limit: u32,
        max: u64,
    ) -> CapabilityResult<ByteRange> {
        let size = self.size(handle, max).await?;
        let remaining = size.checked_sub(offset).ok_or(ErrorCode::InvalidRequest)?;
        let data = if remaining == 0 {
            Vec::new()
        } else {
            self.read_data(handle, offset, (limit as u64).min(remaining) as u32)
                .await?
        };
        let eof = data.is_empty() || data.len() as u64 == remaining;
        Ok(ByteRange {
            offset,
            data: Bytes::new(data).map_err(super::contract_error)?,
            eof,
        })
    }

    async fn snapshot(&self, handle: &SftpHandle, maximum: u64) -> CapabilityResult<Vec<u8>> {
        let size = self.size(handle, maximum).await?;
        let mut content = Vec::with_capacity(size as usize);
        while content.len() as u64 != size {
            let offset = content.len() as u64;
            let data = self
                .read_data(
                    handle,
                    offset,
                    (size - offset).min(CHUNK_BYTES as u64) as u32,
                )
                .await?;
            if data.is_empty() {
                return Err(ErrorCode::CapabilityIntegrityMismatch);
            }
            content.extend(data);
        }
        if self.size(handle, maximum).await? != size {
            return Err(ErrorCode::CapabilityIntegrityMismatch);
        }
        Ok(content)
    }

    async fn destination(&self, path: &str, replace: bool) -> CapabilityResult<()> {
        self.parent(path, false).await?;
        if replace && !self.atomic_replace {
            return Err(ErrorCode::CapabilityUnsupported);
        }
        match checked(self.raw.lstat(path)).await {
            Ok(existing) if !existing.attrs.is_regular() => Err(ErrorCode::CapabilityInvalidPath),
            Ok(_) if !replace => Err(ErrorCode::CapabilityConflict),
            Ok(_) | Err(ErrorCode::CapabilityNotFound) => Ok(()),
            Err(error) => Err(error),
        }
    }

    async fn write(
        &self,
        path: &str,
        mode: u16,
        replace: bool,
        data: &[u8],
        publication: (&Arc<Pending<1>>, u64),
    ) -> CapabilityResult<()> {
        check_mode(mode)?;
        self.destination(path, replace).await?;
        let temporary = format!(".canaveral-{}", Uuid::new_v4());
        let temporary = path.rsplit_once('/').map_or_else(
            || temporary.clone(),
            |(parent, _)| format!("{parent}/{temporary}"),
        );
        let handle = self
            .open_file(
                &temporary,
                OpenFlags::READ | OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
                FileAttributes {
                    permissions: Some(0o600),
                    ..Default::default()
                },
            )
            .await?;
        let result = async {
            for (index, chunk) in data.chunks(CHUNK_BYTES).enumerate() {
                checked(self.raw.write(
                    handle.clone(),
                    (index * CHUNK_BYTES) as u64,
                    chunk.to_vec(),
                ))
                .await?;
            }
            if self.snapshot(&handle, data.len() as u64).await? != data {
                return Err(ErrorCode::CapabilityIntegrityMismatch);
            }
            checked(self.raw.fsetstat(
                handle.clone(),
                FileAttributes {
                    permissions: Some(mode.into()),
                    ..Default::default()
                },
            ))
            .await?;
            Ok(())
        }
        .await;
        let close = checked(self.raw.close(handle)).await;
        let result = async {
            result.and(close.map(|_| ()))?;
            let manifest = Manifest::of(data);
            let record = serde_json::to_vec(&serde_json::json!({
                "attempt": publication.1,
                "destination": path,
                "staging": temporary,
                "manifest": manifest,
                "replace": replace,
            }))
            .map_err(|_| ErrorCode::Internal)?;
            let attempt = publication.0.begin(&record)?;
            let rename = if replace {
                deadline(self.raw.posix_rename(&temporary, path)).await
            } else {
                deadline(self.raw.rename(&temporary, path)).await
            };
            match rename {
                Ok(Ok(_)) => attempt.settle(),
                Ok(Err(SftpError::Status(status)))
                    if matches!(
                        status.status_code,
                        StatusCode::NoSuchFile
                            | StatusCode::PermissionDenied
                            | StatusCode::Failure
                            | StatusCode::BadMessage
                            | StatusCode::OpUnsupported
                    ) =>
                {
                    attempt.settle()?;
                    Err(code(SftpError::Status(status)))
                }
                _ => Err(ErrorCode::CapabilityChannelLost),
            }
        }
        .await;
        if result.is_err() && result != Err(ErrorCode::CapabilityChannelLost) {
            let _ = checked(self.raw.remove(temporary)).await;
        }
        result
    }
}

fn check_mode(mode: u16) -> CapabilityResult<()> {
    if mode > 0o777 {
        return Err(ErrorCode::InvalidRequest);
    }
    Ok(())
}

fn info(name: String, attrs: FileAttributes) -> FileInfo {
    let kind = if attrs.is_dir() {
        FileKind::Directory
    } else if attrs.is_regular() {
        FileKind::File
    } else {
        FileKind::Other
    };
    FileInfo {
        name,
        kind,
        bytes: attrs.len(),
    }
}
