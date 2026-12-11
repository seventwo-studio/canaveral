use crate::{
    files::{json, Files, Precondition, Refusal},
    processes::{Processes, UnresolvedCleanup},
    DeferredReply, ServedTarget, StartError, OPERATIONS,
};
use canaveral_agent_protocol::Binding;
use canaveral_capability::*;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path as OsPath;
use std::sync::Arc;
use tokio::sync::Semaphore;
use tokio::time::Instant;
use uuid::Uuid;

pub struct Agent {
    target: Uuid,
    generation: u64,
    files: Files,
    processes: Processes,
    advertisement: Advertisement,
    managed_transfer_limits: Option<Limits>,
    file_worker: Arc<Semaphore>,
    receipts: BTreeMap<u64, (String, Reply)>,
    watermark: u64,
}

impl Agent {
    /// The supervisor launches this process under the configured identity.
    /// No elevation or identity change is performed by capability requests.
    /// The workspace root must be the root of its own mount; see
    /// [`StartError::WorkspaceNotMountRoot`].
    pub fn new(
        root: &OsPath,
        uid: u32,
        gid: u32,
        target: Uuid,
        generation: u64,
    ) -> std::result::Result<Self, StartError> {
        Self::with_limits(root, uid, gid, target, generation, Limits::default())
    }

    /// Opt in to a larger manifest bound for the managed transfer operations
    /// only. The supervisor must reserve staging capacity for this attachment.
    pub(crate) fn enable_managed_transfers(
        &mut self,
        root: &OsPath,
        staging_parent: &OsPath,
        bytes: u64,
    ) -> Result<()> {
        let transfer_limits = managed_limits(bytes)?;
        self.files.enable_managed_staging(root, staging_parent)?;
        self.advertisement.limits.transfer_bytes = bytes;
        self.advertisement.managed_staging = true;
        self.managed_transfer_limits = Some(transfer_limits);
        Ok(())
    }

    pub fn with_limits(
        root: &OsPath,
        uid: u32,
        gid: u32,
        target: Uuid,
        generation: u64,
        limits: Limits,
    ) -> std::result::Result<Self, StartError> {
        Self::build(
            root,
            uid,
            gid,
            target,
            generation,
            limits,
            Precondition::Verify,
        )
    }

    /// Test builds only: serve a temporary directory that is not a mount
    /// root, where the test itself is the only party that could rename a
    /// directory out of it. No build without the `unverified-workspace`
    /// feature has this constructor.
    #[cfg(any(test, feature = "unverified-workspace"))]
    pub fn with_unverified_workspace(
        root: &OsPath,
        uid: u32,
        gid: u32,
        target: Uuid,
        generation: u64,
        limits: Limits,
    ) -> std::result::Result<Self, StartError> {
        Self::build(
            root,
            uid,
            gid,
            target,
            generation,
            limits,
            Precondition::Unverified,
        )
    }

    fn build(
        root: &OsPath,
        uid: u32,
        gid: u32,
        target: Uuid,
        generation: u64,
        limits: Limits,
        precondition: Precondition,
    ) -> std::result::Result<Self, StartError> {
        use rustix::process;
        if uid == 0
            || process::geteuid().as_raw() != uid
            || process::getegid().as_raw() != gid
            || process::getuid().as_raw() != uid
            || process::getgid().as_raw() != gid
        {
            return Err(StartError::Identity);
        }
        if target.is_nil() || generation == 0 || !valid_limits(&limits) {
            return Err(StartError::Arguments);
        }
        let files = Files::new(root, precondition).map_err(start_error)?;
        let mut operations = OPERATIONS.to_vec();
        operations.extend([Operation::NetworkTunnel, Operation::NetworkForward]);
        Ok(Self {
            target,
            generation,
            files,
            processes: Processes::default(),
            advertisement: Advertisement {
                managed_staging: false,
                version: VERSION,
                operations,
                limits: Limits {
                    network: Some(limits.network.unwrap_or_default()),
                    ..limits
                },
            },
            managed_transfer_limits: None,
            file_worker: Arc::new(Semaphore::new(1)),
            receipts: BTreeMap::new(),
            watermark: 0,
        })
    }

    /// Process cleanup this incarnation could not complete and left to the
    /// supervisor, which reaps the workload. Each record also answers the
    /// resource's `commands.inspect` or terminal read with its failure.
    pub fn unresolved_cleanup(&self) -> Vec<UnresolvedCleanup> {
        self.processes.unresolved()
    }

    /// Stop every command and terminal, collect what exits within the
    /// bounded window, and return every cleanup that is the supervisor's,
    /// including those recorded earlier. Call this before dropping the
    /// agent: `Drop` only signals and polls, and its handed-over processes
    /// are recorded nowhere, so for a dropped agent the supervisor's
    /// containment teardown is the required backstop.
    pub fn shutdown(&mut self) -> Vec<UnresolvedCleanup> {
        self.processes.shutdown()
    }

    fn call(&mut self, request: &Request, id: u64) -> Result<Value> {
        use Operation::*;
        let limits = &self.advertisement.limits;
        let transfer_limits = self.managed_transfer_limits.as_ref().unwrap_or(limits);
        let files = &mut self.files;
        let processes = &mut self.processes;
        match request.operation {
            FilesList => json(files.list(request.args()?, limits)?),
            FilesStat => json(files.stat(&request.args::<Path>()?.path)?),
            FilesRead => json(files.read(request.args()?, limits)?),
            FilesWrite => json(files.write(request.args()?, limits)?),
            FilesUpload => files.upload(request.args()?, id, transfer_limits),
            FilesDownload => files.download(request.args()?, id, transfer_limits),
            FilesMkdir => json(files.mkdir(request.args()?)?),
            FilesDelete => json(files.delete(&request.args::<Path>()?.path)?),
            CommandsRun => {
                let spec: Process = request.args()?;
                let directory = files.directory(&spec.cwd)?;
                json(processes.run(spec, directory, limits, id)?)
            }
            CommandsInspect => json(processes.inspect(request.args()?, limits)?),
            CommandsCancel => json(processes.cancel(request.args()?)?),
            TerminalOpen => {
                let args: canaveral_capability::TerminalOpen = request.args()?;
                let directory = files.directory(&args.process.cwd)?;
                json(processes.open_terminal(args, directory, limits, id)?)
            }
            TerminalAttach | TerminalReconnect => json(processes.read_terminal(
                request.args()?,
                request.operation == TerminalReconnect,
                limits.chunk_bytes,
            )?),
            TerminalResize => json(processes.resize(request.args()?)?),
            TerminalWrite => json(processes.write_terminal(request.args()?, limits)?),
            TerminalClose => json(processes.close_terminal(request.args()?)?),
            _ => Err(Error::CapabilityUnsupported),
        }
    }

    fn invoke_checked(&mut self, request: Request) -> Result<Reply> {
        let Some(id) = self.request_identity(&request)? else {
            return Ok(Reply::from_result(self.call(&request, 0)));
        };
        let fingerprint = Self::fingerprint(&request)?;
        if let Some(reply) = self.replay(id, &fingerprint) {
            return Ok(reply);
        }
        let reply = Reply::from_result(self.call(&request, id));
        Ok(self.record(id, fingerprint, reply))
    }

    fn prepare_file_work(
        &mut self,
        request: &Request,
    ) -> std::result::Result<DeferredReply<Self>, Reply> {
        let id = self
            .request_identity(request)
            .map_err(Reply::Error)?
            .ok_or(Reply::Error(Error::InvalidRequest))?;
        let fingerprint = Self::fingerprint(request).map_err(Reply::Error)?;
        if let Some(reply) = self.replay(id, &fingerprint) {
            return Err(reply);
        }
        let permit = self
            .file_worker
            .clone()
            .try_acquire_owned()
            .map_err(|_| Reply::Error(Error::LimitExceeded))?;
        self.tick().map_err(Reply::Error)?;
        let limits = self
            .managed_transfer_limits
            .as_ref()
            .ok_or(Reply::Error(Error::InvalidRequest))?;
        let work = match request.operation {
            Operation::FilesUpload => match request.args().map_err(Reply::Error)? {
                Upload::Finish(transfer) => self.files.verify_upload(transfer),
                _ => Err(Error::InvalidRequest),
            },
            Operation::FilesDownload => match request.args().map_err(Reply::Error)? {
                Download::Open(args) => self.files.copy_download(args, id, limits),
                _ => Err(Error::InvalidRequest),
            },
            _ => Err(Error::InvalidRequest),
        };
        let work = match work {
            Ok(work) => work,
            Err(error) => return Err(self.record(id, fingerprint, Reply::Error(error))),
        };
        Ok(DeferredReply::spawn(move |cancelled| {
            // This injection is available only in debug builds of the real agent.
            #[cfg(debug_assertions)]
            if let Some(gate) = std::env::var_os("CANAVERAL_TEST_FILE_WORK_GATE") {
                let gate = std::path::PathBuf::from(gate);
                while !gate.exists() && !cancelled.load(std::sync::atomic::Ordering::Acquire) {
                    std::thread::park_timeout(std::time::Duration::from_millis(10));
                }
            }
            let outcome = work(&cancelled);
            drop(permit);
            Box::new(move |agent: &mut Self, cancelled| {
                let reply = if cancelled {
                    Reply::Error(Error::Cancelled)
                } else {
                    Reply::from_result(outcome.and_then(|complete| complete(&mut agent.files)))
                };
                agent.record(id, fingerprint, reply)
            })
        }))
    }

    fn request_identity(&self, request: &Request) -> Result<Option<u64>> {
        match ContractVersion::from_wire(request.version) {
            Some(ContractVersion::V1) => {}
            None => return Err(Error::InvalidRequest),
        }
        if !self.advertisement.supports(request.operation) {
            return Err(Error::CapabilityUnsupported);
        }
        match (request.requires_mutation()?, request.mutation) {
            (false, None) => Ok(None),
            (true, Some(id)) if id > 0 => Ok(Some(id)),
            _ => Err(Error::InvalidRequest),
        }
    }

    fn fingerprint(request: &Request) -> Result<String> {
        let encoded = serde_json::to_vec(request).map_err(|_| Error::InvalidRequest)?;
        Ok(Manifest::of(&encoded).sha256)
    }

    fn replay(&self, id: u64, fingerprint: &str) -> Option<Reply> {
        (id <= self.watermark).then(|| match self.receipts.get(&id) {
            Some((old, reply)) if old == fingerprint => reply.clone(),
            _ => Reply::Error(Error::Conflict),
        })
    }

    fn record(&mut self, id: u64, fingerprint: String, reply: Reply) -> Reply {
        self.watermark = id;
        self.receipts.insert(id, (fingerprint, reply.clone()));
        if self.receipts.len() > self.advertisement.limits.receipts as usize {
            self.receipts.pop_first();
        }
        reply
    }
}

fn managed_limits(bytes: u64) -> Result<Limits> {
    if !(1..=MAX_MANAGED_TRANSFER_BYTES).contains(&bytes) {
        return Err(Error::LimitExceeded);
    }
    Ok(Limits {
        file_bytes: bytes,
        transfer_bytes: bytes,
        ..Limits::default()
    })
}

fn valid_limits(limits: &Limits) -> bool {
    let defaults = Limits::default();
    macro_rules! bounded {
        ($($field:ident),+ $(,)?) => {
            $(limits.$field > 0 && limits.$field <= defaults.$field)&&+
        };
    }
    bounded!(
        list_entries,
        list_bytes,
        directory_scan_entries,
        file_bytes,
        transfer_bytes,
        chunk_bytes,
        concurrent_transfers,
        concurrent_commands,
        concurrent_terminals,
        process_output_bytes,
        terminal_replay_bytes,
        timeout_ms,
        idle_ms,
        absolute_ms,
        env_entries,
        env_bytes,
        stdin_bytes,
        reconnect_ms,
        receipts,
    ) && limits.idle_ms <= limits.absolute_ms
        && limits.network.is_none_or(NetworkLimits::is_valid)
}

impl Target for Agent {
    fn advertisement(&self) -> &Advertisement {
        &self.advertisement
    }

    fn invoke(&mut self, request: Request) -> Reply {
        self.tick()
            .and_then(|()| self.invoke_checked(request))
            .unwrap_or_else(Reply::Error)
    }
}

impl ServedTarget for Agent {
    fn defer(
        &mut self,
        request: &Request,
    ) -> Option<std::result::Result<DeferredReply<Self>, Reply>> {
        if !request.managed_file_work() || self.managed_transfer_limits.is_none() {
            return None;
        }
        Some(self.prepare_file_work(request))
    }

    fn accepts(&self, binding: &Binding) -> bool {
        binding.target == self.target && binding.generation == self.generation
    }

    fn tick(&mut self) -> Result<()> {
        let now = Instant::now();
        self.files.tick(now);
        self.processes.tick(now, &self.advertisement.limits)
    }

    fn disconnected(&mut self) {
        if self.managed_transfer_limits.is_some() {
            self.files.clear_transfers();
        }
        self.processes.detach(&self.advertisement.limits);
    }

    fn detach_terminal(&mut self, session: u64) {
        self.processes
            .detach_one(session, &self.advertisement.limits);
    }

    fn terminal_output(&mut self, args: TerminalRead, cap: u32) -> Result<ByteRange> {
        self.processes
            .read_terminal(args, false, cap)
            .map(|terminal| terminal.output)
    }
}

fn start_error(refusal: Refusal) -> StartError {
    match refusal {
        Refusal::Open(error) => StartError::Workspace(error),
        Refusal::NotMountRoot => StartError::WorkspaceNotMountRoot,
        Refusal::MountUnverified => StartError::WorkspaceMountUnverified,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use canaveral_agent_protocol::{self as wire, Message, NodeDriver, IO_TIMEOUT};

    /// The agent refuses to start on a workspace that is not the root of its
    /// own mount, with a typed error, and starts on a mount root.
    #[test]
    fn agent_refuses_a_workspace_that_is_not_a_mount_root() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let (uid, gid) = (
            rustix::process::getuid().as_raw(),
            rustix::process::getgid().as_raw(),
        );
        let target = Uuid::from_u128(1);
        assert_eq!(
            Agent::new(root.path(), uid, gid, target, 1).err(),
            Some(StartError::WorkspaceNotMountRoot)
        );
        assert!(Agent::new(OsPath::new("/dev"), uid, gid, target, 1).is_ok());
    }

    /// A root the kernel could not verify refuses with its own typed error,
    /// distinct from a root the kernel reports is not a mount root.
    #[test]
    fn unverified_mount_root_refuses_with_a_typed_error() {
        assert_eq!(
            start_error(Refusal::MountUnverified),
            StartError::WorkspaceMountUnverified
        );
        assert_eq!(
            start_error(Refusal::NotMountRoot),
            StartError::WorkspaceNotMountRoot
        );
        assert!(StartError::WorkspaceMountUnverified
            .to_string()
            .contains("could not be verified"));
    }

    #[tokio::test]
    async fn cleanup_error_is_replied_to_and_status_survives_on_wire() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let target = Uuid::from_u128(1);
        let mut agent = Agent::with_unverified_workspace(
            root.path(),
            rustix::process::getuid().as_raw(),
            rustix::process::getgid().as_raw(),
            target,
            1,
            Limits::default(),
        )
        .unwrap();
        let call = Request::new(
            Operation::CommandsRun,
            Some(1),
            Process {
                program: "/bin/cat".to_owned(),
                args: vec!["/dev/zero".to_owned()],
                cwd: String::new(),
                env: BTreeMap::new(),
                stdin: Bytes::default(),
                timeout_ms: 10_000,
            },
        )
        .unwrap();
        let command = agent.invoke(call).decode::<CommandId>().unwrap();
        agent.processes.fail_command_cleanup(command.command);
        let agent = crate::Shared::new(agent);

        let binding = Binding {
            target,
            generation: 1,
            session: Uuid::from_u128(2),
        };
        let (guest, node) = tokio::io::duplex(8192);
        let (guest_read, guest_write) = tokio::io::split(guest);
        let (node_read, node_write) = tokio::io::split(node);
        let (served, ()) = tokio::time::timeout(IO_TIMEOUT, async {
            tokio::join!(
                crate::serve(&agent, binding.clone(), guest_read, guest_write),
                async {
                    let mut driver = NodeDriver::connect(
                        node_read,
                        node_write,
                        binding.clone(),
                        vec![VERSION],
                        wire::Deadlines::default(),
                    )
                    .await
                    .unwrap();
                    let cancel =
                        Request::new(Operation::CommandsCancel, Some(2), &command).unwrap();
                    driver
                        .send(Message::Request {
                            id: 1,
                            request: cancel,
                        })
                        .await
                        .unwrap();
                    assert_eq!(
                        driver.next().await.unwrap(),
                        Message::Reply {
                            id: 1,
                            reply: Reply::Error(Error::PermissionDenied)
                        }
                    );
                    let inspect = Request::new(
                        Operation::CommandsInspect,
                        None,
                        Inspect {
                            command: command.command,
                            stdout: 0,
                            stderr: 0,
                        },
                    )
                    .unwrap();
                    driver
                        .send(Message::Request {
                            id: 2,
                            request: inspect,
                        })
                        .await
                        .unwrap();
                    let Message::Reply { id: 2, reply } = driver.next().await.unwrap() else {
                        panic!("expected command status")
                    };
                    let status = reply.decode::<CommandStatus>().unwrap();
                    assert_eq!(
                        (status.state, status.failure),
                        (ProcessState::Failed, Some(Error::PermissionDenied))
                    );
                }
            )
        })
        .await
        .unwrap();
        assert_eq!(served, Err(wire::Fault::Disconnected));
    }

    #[test]
    fn managed_transfer_bound_is_explicit_and_does_not_change_default_limits() {
        let baseline = Limits::default();
        assert_eq!(baseline.transfer_bytes, 64 * 1024 * 1024);
        let managed = managed_limits(MAX_MANAGED_TRANSFER_BYTES).unwrap();
        assert_eq!(managed.transfer_bytes, 2 * 1024 * 1024 * 1024);
        assert_eq!(managed.file_bytes, managed.transfer_bytes);
        assert_eq!(managed.chunk_bytes, baseline.chunk_bytes);
        assert!(!valid_limits(&managed));
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let uid = rustix::process::getuid().as_raw();
        let gid = rustix::process::getgid().as_raw();
        let target = Uuid::from_u128(1);
        for configured in [
            DEFAULT_MANAGED_TRANSFER_BYTES / 2,
            2 * DEFAULT_MANAGED_TRANSFER_BYTES,
        ] {
            let mut stock = Agent::with_unverified_workspace(
                root.path(),
                uid,
                gid,
                target,
                1,
                Limits::default(),
            )
            .unwrap();
            let staging = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
            let mut opted_in = Agent::with_unverified_workspace(
                root.path(),
                uid,
                gid,
                target,
                2,
                Limits::default(),
            )
            .unwrap();
            opted_in
                .enable_managed_transfers(root.path(), staging.path(), configured)
                .unwrap();
            let begin = Request::new(
                Operation::FilesUpload,
                Some(1),
                Upload::Begin(UploadBegin {
                    path: "large-file".into(),
                    manifest: Manifest {
                        bytes: baseline.transfer_bytes.max(configured) + 1,
                        sha256: "0".repeat(64),
                    },
                    replace: false,
                    mode: 0o600,
                }),
            )
            .unwrap();
            assert_eq!(
                stock.invoke(begin.clone()),
                Reply::Error(Error::LimitExceeded)
            );
            assert_eq!(
                opted_in.advertisement().limits.file_bytes,
                baseline.file_bytes
            );
            assert_eq!(opted_in.advertisement().limits.transfer_bytes, configured);
            assert!(!stock.advertisement().managed_staging);
            assert!(opted_in.advertisement().managed_staging);
            assert_eq!(opted_in.invoke(begin), Reply::Error(Error::LimitExceeded));
            let within_bound = Request::new(
                Operation::FilesUpload,
                Some(2),
                Upload::Begin(UploadBegin {
                    path: "large-file".into(),
                    manifest: Manifest {
                        bytes: configured,
                        sha256: "0".repeat(64),
                    },
                    replace: false,
                    mode: 0o600,
                }),
            )
            .unwrap();
            if configured > baseline.transfer_bytes {
                assert_eq!(
                    stock.invoke(within_bound.clone()),
                    Reply::Error(Error::LimitExceeded)
                );
            }
            let receipt = opted_in
                .invoke(within_bound)
                .decode::<TransferPosition>()
                .unwrap();
            assert_eq!((receipt.transfer, receipt.offset), (2, 0));
            let status = Request::new(
                Operation::FilesUpload,
                None,
                Upload::Status(TransferId {
                    transfer: receipt.transfer,
                }),
            )
            .unwrap();
            assert!(opted_in
                .invoke(status.clone())
                .decode::<TransferPosition>()
                .is_ok());
            opted_in.disconnected();
            assert_eq!(opted_in.invoke(status), Reply::Error(Error::NotFound));
            assert!(!root.path().join("large-file").exists());
        }

        assert_eq!(managed_limits(0), Err(Error::LimitExceeded));
        assert_eq!(
            managed_limits(MAX_MANAGED_TRANSFER_BYTES + 1),
            Err(Error::LimitExceeded)
        );
    }
}
