use super::{
    contract_error, CapabilityFuture, CapabilityProvider, CapabilityResult, HostCapabilityProvider,
    ProviderBindings,
};
use canaveral_capability::{
    Advertisement, CommandId, Empty, Inspect, Limits, Operation, Reply, Request, TerminalId,
    TerminalRead, Written,
};
use canaveral_domain::{ErrorCode, LeaseTarget};
use std::{collections::BTreeMap, io, path::Path, sync::Arc, time::Duration};
use tokio::sync::Mutex;
use uuid::Uuid;

mod files;
mod pending;
mod process;
mod transport;

use transport::{Dialer, Pin};
pub use transport::{
    SshCredential, SshEndpoint, SshHostKey, SshKey, SshProjectSecret, SshSecretResolver, SshSocket,
    SshTransports,
};

const MAX_SSH_TRANSFER_BYTES: u64 = 4 * 1024 * 1024;
const MAX_SSH_TRANSFERS: u32 = 2;
const MAX_SSH_JOBS: usize = 2;
/// Two commands, two terminals and one file session, each on its own transport.
const MAX_SSH_TARGET_TRANSPORTS: usize = 2 * MAX_SSH_JOBS + 1;

const PROCESS_OPERATIONS: &[Operation] = &[
    Operation::CommandsRun,
    Operation::CommandsInspect,
    Operation::CommandsCancel,
    Operation::TerminalOpen,
    Operation::TerminalAttach,
    Operation::TerminalResize,
    Operation::TerminalWrite,
    Operation::TerminalReconnect,
    Operation::TerminalClose,
];
const FILE_OPERATIONS: &[Operation] = &[
    Operation::FilesList,
    Operation::FilesStat,
    Operation::FilesRead,
    Operation::FilesWrite,
    Operation::FilesUpload,
    Operation::FilesDownload,
    Operation::FilesDelete,
];

/// Supervisor-supplied identity and account for a single execution.
pub struct SshBinding {
    pub target: LeaseTarget,
    pub execution: Uuid,
    pub account: String,
    pub host_key: Option<SshHostKey>,
    /// Enable SFTP only for a supervisor-confined workspace. The remote
    /// filesystem must enforce the confinement independently of SFTP checks.
    pub confined_files: bool,
}

/// An SSH effect whose outcome the node could not establish for an execution.
#[derive(Debug, Eq, PartialEq)]
pub enum SshUnresolved {
    /// An exec request was sent for this command mutation without an exit
    /// report or explicit rejection.
    Command { mutation: u64 },
    /// A rename publishing an upload or write had no confirmed reply. The
    /// record names the attempt, destination, staging name, manifest and
    /// whether it replaced an existing file.
    Publication { record: serde_json::Value },
}

struct Session {
    channel: Uuid,
    commands: BTreeMap<u64, process::Job>,
    terminals: BTreeMap<u64, process::Job>,
    files: files::Files,
}

pub struct SshProvider {
    binding: SshBinding,
    dialer: Dialer,
    pending_exec: Arc<pending::Pending<MAX_SSH_JOBS>>,
    pending_publish: Arc<pending::Pending<1>>,
    limits: Limits,
    session: Mutex<Option<Session>>,
    /// A shared lock on the execution's state for as long as this provider
    /// exists, so removal cannot run while it is bound.
    _bound: ExecutionLock,
}

struct ExecutionLock(std::fs::File);

impl Drop for ExecutionLock {
    fn drop(&mut self) {
        // A concurrent spawn can inherit the open file description before
        // exec closes its CLOEXEC descriptor. Release this guard's lock now.
        let _ = rustix::fs::flock(&self.0, rustix::fs::FlockOperation::Unlock);
    }
}

fn lock_name(execution: Uuid) -> String {
    format!("ssh-{execution}.lock")
}

fn execution_lock(
    directory: &std::fs::File,
    execution: Uuid,
    operation: rustix::fs::FlockOperation,
) -> io::Result<ExecutionLock> {
    use rustix::fs::{Mode, OFlags};
    let fd = rustix::fs::openat(
        directory,
        lock_name(execution).as_str(),
        OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::RUSR | Mode::WUSR,
    )?;
    rustix::fs::flock(&fd, operation)?;
    Ok(ExecutionLock(std::fs::File::from(fd)))
}

impl SshProvider {
    pub fn new(
        private_directory: &Path,
        binding: SshBinding,
        endpoint: Arc<dyn SshEndpoint>,
        credential: SshCredential,
        transports: SshTransports,
    ) -> io::Result<Arc<Self>> {
        if binding.execution.is_nil()
            || binding.account.is_empty()
            || binding.account.len() > 64
            || !binding
                .account
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
        {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let pin = Pin::new(private_directory, binding.execution, binding.host_key)?;
        let pending_exec = pending::Pending::new(pin.directory(), binding.execution, "exec");
        let pending_publish = pending::Pending::new(pin.directory(), binding.execution, "publish");
        let bound = execution_lock(
            &pin.directory(),
            binding.execution,
            rustix::fs::FlockOperation::NonBlockingLockShared,
        )?;
        let dialer = Dialer {
            endpoint,
            credential,
            pin,
            target: binding.target,
            execution: binding.execution,
            account: binding.account.clone(),
            per_target: Arc::new(tokio::sync::Semaphore::new(MAX_SSH_TARGET_TRANSPORTS)),
            node: transports,
        };
        Ok(Arc::new(Self {
            binding,
            dialer,
            pending_exec,
            pending_publish,
            limits: Limits {
                file_bytes: MAX_SSH_TRANSFER_BYTES,
                transfer_bytes: MAX_SSH_TRANSFER_BYTES,
                directory_scan_entries: 1024,
                concurrent_transfers: MAX_SSH_TRANSFERS,
                concurrent_commands: MAX_SSH_JOBS as u32,
                concurrent_terminals: MAX_SSH_JOBS as u32,
                env_entries: 4,
                ..Limits::default()
            },
            session: Mutex::new(None),
            _bound: bound,
        }))
    }

    /// Read the records no evidence resolved for an execution, changing
    /// nothing. The execution supervisor calls it at execution end, after
    /// fencing, and surfaces each record as a named condition before it
    /// calls [`Self::remove_execution`].
    pub fn unresolved_execution(
        private_directory: &Path,
        execution: Uuid,
    ) -> io::Result<Vec<SshUnresolved>> {
        if execution.is_nil() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let pin = Pin::new(private_directory, execution, None)?;
        let directory = pin.directory();
        let mut unresolved = Vec::new();
        for record in pending::read_all(&directory, execution, "exec", MAX_SSH_JOBS)? {
            let mutation = <[u8; 8]>::try_from(record.as_slice())
                .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
            unresolved.push(SshUnresolved::Command {
                mutation: u64::from_be_bytes(mutation),
            });
        }
        for record in pending::read_all(&directory, execution, "publish", 1)? {
            unresolved.push(SshUnresolved::Publication {
                record: serde_json::from_slice(&record)
                    .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?,
            });
        }
        Ok(unresolved)
    }

    /// Remove an ended execution's host-key pin, pending records and lock.
    ///
    /// Call it only after the outcomes from [`Self::unresolved_execution`]
    /// are recorded durably. It refuses with `WouldBlock` while a provider is
    /// still bound to the execution. Removal lifts the execution's command and
    /// file holds, so the execution ID must never be bound again. Leaving it
    /// uncalled is safe: the records stay and keep holding that execution.
    pub fn remove_execution(private_directory: &Path, execution: Uuid) -> io::Result<()> {
        if execution.is_nil() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let pin = Pin::new(private_directory, execution, None)?;
        let directory = pin.directory();
        let _exclusive = execution_lock(
            &directory,
            execution,
            rustix::fs::FlockOperation::NonBlockingLockExclusive,
        )?;
        pending::remove_all(&directory, execution, "exec", MAX_SSH_JOBS)?;
        pending::remove_all(&directory, execution, "publish", 1)?;
        pin.retire()?;
        match rustix::fs::unlinkat(
            &*directory,
            lock_name(execution).as_str(),
            rustix::fs::AtFlags::empty(),
        ) {
            Ok(()) | Err(rustix::io::Errno::NOENT) => {}
            Err(error) => return Err(error.into()),
        }
        directory.sync_all()
    }

    fn operations(&self) -> impl Iterator<Item = Operation> + '_ {
        let files = if self.binding.confined_files {
            FILE_OPERATIONS
        } else {
            &[]
        };
        PROCESS_OPERATIONS.iter().chain(files).copied()
    }

    pub fn bind(self: &Arc<Self>, bindings: &mut ProviderBindings) {
        for operation in self.operations() {
            bindings.bind(operation, Some(CapabilityProvider::Host(self.clone())));
        }
    }

    async fn dispatch(&self, session: &mut Session, request: Request) -> CapabilityResult<Reply> {
        use Operation::*;
        let reply = match request.operation {
            CommandsRun => {
                self.pending_exec.check()?;
                if session.commands.len() >= self.limits.concurrent_commands as usize {
                    let finished = session
                        .commands
                        .iter()
                        .find(|(_, job)| job.drained())
                        .map(|(&id, _)| id);
                    session
                        .commands
                        .remove(&finished.ok_or(ErrorCode::CapabilityLimitExceeded)?);
                }
                let id = mutation(&request)?;
                let spec = request.args().map_err(contract_error)?;
                let job = process::Job::open(
                    &self.dialer,
                    spec,
                    None,
                    &self.limits,
                    Some((&self.pending_exec, id)),
                )
                .await?;
                session.commands.insert(id, job);
                Reply::from_result(Ok(CommandId { command: id }))
            }
            CommandsInspect => {
                let args: Inspect = request.args().map_err(contract_error)?;
                let job = session
                    .commands
                    .get(&args.command)
                    .ok_or(ErrorCode::CapabilityNotFound)?;
                Reply::from_result(Ok(job.inspect(
                    args.stdout,
                    args.stderr,
                    self.limits.chunk_bytes,
                )?))
            }
            CommandsCancel => {
                let args: CommandId = request.args().map_err(contract_error)?;
                let job = session
                    .commands
                    .get(&args.command)
                    .ok_or(ErrorCode::CapabilityNotFound)?;
                job.cancel().await?;
                Reply::from_result(Ok(Empty {}))
            }
            TerminalOpen => {
                if session.terminals.len() >= self.limits.concurrent_terminals as usize {
                    return Err(ErrorCode::CapabilityLimitExceeded);
                }
                let id = mutation(&request)?;
                let args: canaveral_capability::TerminalOpen =
                    request.args().map_err(contract_error)?;
                let job = process::Job::open(
                    &self.dialer,
                    args.process,
                    Some((args.rows, args.cols)),
                    &self.limits,
                    None,
                )
                .await?;
                session.terminals.insert(id, job);
                Reply::from_result(Ok(TerminalId { session: id }))
            }
            TerminalAttach | TerminalReconnect => {
                let args: TerminalRead = request.args().map_err(contract_error)?;
                let job = session
                    .terminals
                    .get_mut(&args.session)
                    .ok_or(ErrorCode::CapabilityNotFound)?;
                let reconnect = Duration::from_millis(self.limits.reconnect_ms.into());
                Reply::from_result(Ok(job.attach(
                    args.cursor,
                    self.limits.chunk_bytes,
                    reconnect,
                )?))
            }
            TerminalResize => {
                let args: canaveral_capability::TerminalResize =
                    request.args().map_err(contract_error)?;
                let job = session
                    .terminals
                    .get(&args.session)
                    .ok_or(ErrorCode::CapabilityNotFound)?;
                job.resize(args.rows, args.cols).await?;
                Reply::from_result(Ok(Empty {}))
            }
            TerminalWrite => {
                let args: canaveral_capability::TerminalWrite =
                    request.args().map_err(contract_error)?;
                let job = session
                    .terminals
                    .get(&args.session)
                    .ok_or(ErrorCode::CapabilityNotFound)?;
                let data = args.data.into_vec();
                let bytes = data.len() as u32;
                job.write(data).await?;
                Reply::from_result(Ok(Written { bytes }))
            }
            TerminalClose => {
                let args: TerminalId = request.args().map_err(contract_error)?;
                let job = session
                    .terminals
                    .remove(&args.session)
                    .ok_or(ErrorCode::CapabilityNotFound)?;
                job.close().await?;
                Reply::from_result(Ok(Empty {}))
            }
            _ => {
                session
                    .files
                    .invoke(&self.dialer, request, &self.limits, &self.pending_publish)
                    .await?
            }
        };
        Ok(reply)
    }
}

fn mutation(request: &Request) -> CapabilityResult<u64> {
    request
        .mutation
        .filter(|id| *id != 0)
        .ok_or(ErrorCode::InvalidRequest)
}

impl HostCapabilityProvider for SshProvider {
    fn file_transfer_route(&self) -> Option<super::FileTransferRoute> {
        Some(super::FileTransferRoute::Ssh)
    }

    fn advertisement(&self, target: LeaseTarget) -> Advertisement {
        Advertisement {
            managed_staging: false,
            version: canaveral_capability::VERSION,
            operations: self
                .operations()
                .filter(|_| target == self.binding.target)
                .collect(),
            limits: self.limits.clone(),
        }
    }

    fn invoke(
        &self,
        target: LeaseTarget,
        channel: Uuid,
        request: Request,
    ) -> CapabilityFuture<'_, Reply> {
        Box::pin(async move {
            if target != self.binding.target || !self.operations().any(|op| op == request.operation)
            {
                return Err(ErrorCode::CapabilityUnsupported);
            }
            let mut slot = self.session.lock().await;
            let session = slot.get_or_insert_with(|| Session {
                channel,
                commands: BTreeMap::new(),
                terminals: BTreeMap::new(),
                files: files::Files::default(),
            });
            if session.channel != channel {
                return Err(ErrorCode::CapabilityChannelLost);
            }
            self.dispatch(session, request).await
        })
    }

    fn disconnected(&self, target: LeaseTarget, channel: Uuid) -> CapabilityFuture<'_, ()> {
        Box::pin(async move {
            if target == self.binding.target {
                self.session
                    .lock()
                    .await
                    .take_if(|session| session.channel == channel);
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::fs::FlockOperation;

    #[test]
    fn dropping_the_execution_guard_releases_an_inherited_lock() {
        let temp = tempfile::tempdir().unwrap();
        let directory = std::fs::File::open(temp.path()).unwrap();
        let execution = Uuid::from_u128(1);
        let bound =
            execution_lock(&directory, execution, FlockOperation::NonBlockingLockShared).unwrap();
        // Like a fork before exec, a duplicate keeps the same open file
        // description alive even after the provider's descriptor is closed.
        let inherited = bound.0.try_clone().unwrap();
        assert_eq!(
            execution_lock(
                &directory,
                execution,
                FlockOperation::NonBlockingLockExclusive
            )
            .err()
            .unwrap()
            .kind(),
            io::ErrorKind::WouldBlock
        );
        drop(bound);
        let _exclusive = execution_lock(
            &directory,
            execution,
            FlockOperation::NonBlockingLockExclusive,
        )
        .unwrap();
        drop(inherited);
    }
}
