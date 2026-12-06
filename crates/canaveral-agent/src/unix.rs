use crate::{
    files::{json, Files},
    processes::Processes,
    ServedTarget, OPERATIONS,
};
use canaveral_agent_protocol::Binding;
use canaveral_capability::*;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::Path as OsPath;
use tokio::time::Instant;
use uuid::Uuid;

pub struct Agent {
    target: Uuid,
    generation: u64,
    files: Files,
    processes: Processes,
    advertisement: Advertisement,
    receipts: BTreeMap<u64, (String, Reply)>,
    watermark: u64,
}

impl Agent {
    /// The supervisor launches this process under the configured identity.
    /// No elevation or identity change is performed by capability requests.
    pub fn new(root: &OsPath, uid: u32, gid: u32, target: Uuid, generation: u64) -> Result<Self> {
        Self::with_limits(root, uid, gid, target, generation, Limits::default())
    }

    pub fn with_limits(
        root: &OsPath,
        uid: u32,
        gid: u32,
        target: Uuid,
        generation: u64,
        limits: Limits,
    ) -> Result<Self> {
        use rustix::process;
        if uid == 0
            || process::geteuid().as_raw() != uid
            || process::getegid().as_raw() != gid
            || process::getuid().as_raw() != uid
            || process::getgid().as_raw() != gid
        {
            return Err(Error::PermissionDenied);
        }
        if target.is_nil() || generation == 0 || !valid_limits(&limits) {
            return Err(Error::InvalidRequest);
        }
        let mut operations = OPERATIONS.to_vec();
        operations.extend([Operation::NetworkTunnel, Operation::NetworkForward]);
        Ok(Self {
            target,
            generation,
            files: Files::new(root)?,
            processes: Processes::default(),
            advertisement: Advertisement {
                version: VERSION,
                operations,
                limits: Limits {
                    network: Some(limits.network.unwrap_or_default()),
                    ..limits
                },
            },
            receipts: BTreeMap::new(),
            watermark: 0,
        })
    }

    fn call(&mut self, request: &Request, id: u64) -> Result<Value> {
        use Operation::*;
        let limits = &self.advertisement.limits;
        let files = &mut self.files;
        let processes = &mut self.processes;
        match request.operation {
            FilesList => json(files.list(request.args()?, limits)?),
            FilesStat => json(files.stat(&request.args::<Path>()?.path)?),
            FilesRead => json(files.read(request.args()?, limits)?),
            FilesWrite => json(files.write(request.args()?, limits)?),
            FilesUpload => files.upload(request.args()?, id, limits),
            FilesDownload => files.download(request.args()?, id, limits),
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

    fn mutation(request: &Request) -> Result<bool> {
        use Operation::*;
        Ok(match request.operation {
            FilesUpload => match request.args::<Upload>()? {
                Upload::Status(_) => false,
                Upload::Unknown => return Err(Error::CapabilityUnsupported),
                _ => true,
            },
            FilesDownload => match request.args::<Download>()? {
                Download::Read(_) => false,
                Download::Unknown => return Err(Error::CapabilityUnsupported),
                _ => true,
            },
            FilesWrite | FilesDelete | FilesMkdir | CommandsRun | CommandsCancel | TerminalOpen
            | TerminalResize | TerminalWrite | TerminalClose | TerminalReconnect => true,
            _ => false,
        })
    }

    fn invoke_checked(&mut self, request: Request) -> Result<Reply> {
        if request.version != VERSION {
            return Err(Error::InvalidRequest);
        }
        if !self.advertisement.supports(request.operation) {
            return Err(Error::CapabilityUnsupported);
        }
        let mutating = Self::mutation(&request)?;
        let id = match (mutating, request.mutation) {
            (false, None) => return Ok(Reply::from_result(self.call(&request, 0))),
            (true, Some(id)) if id > 0 => id,
            _ => return Err(Error::InvalidRequest),
        };
        let encoded = serde_json::to_vec(&request).map_err(|_| Error::InvalidRequest)?;
        let fingerprint = Manifest::of(&encoded).sha256;
        if id <= self.watermark {
            return match self.receipts.get(&id) {
                Some((old, reply)) if old == &fingerprint => Ok(reply.clone()),
                _ => Err(Error::Conflict),
            };
        }
        let reply = Reply::from_result(self.call(&request, id));
        self.watermark = id;
        self.receipts.insert(id, (fingerprint, reply.clone()));
        if self.receipts.len() > self.advertisement.limits.receipts as usize {
            self.receipts.pop_first();
        }
        Ok(reply)
    }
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
        && limits.network.is_none_or(valid_network_limits)
}

fn valid_network_limits(limits: NetworkLimits) -> bool {
    let defaults = NetworkLimits::default();
    macro_rules! bounded {
        ($($field:ident),+ $(,)?) => {
            $(limits.$field > 0 && limits.$field <= defaults.$field)&&+
        };
    }
    bounded!(
        listeners,
        streams,
        window_bytes,
        connect_ms,
        accept_ms,
        idle_ms,
        lifetime_ms
    ) && limits.listeners <= limits.streams
        && limits.idle_ms <= limits.lifetime_ms
        && limits.accept_ms <= limits.lifetime_ms
        && limits.connect_ms <= limits.lifetime_ms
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
    fn accepts(&self, binding: &Binding) -> bool {
        binding.target == self.target && binding.generation == self.generation
    }

    fn tick(&mut self) -> Result<()> {
        let now = Instant::now();
        self.files.tick(now);
        self.processes.tick(now, &self.advertisement.limits)
    }

    fn disconnected(&mut self) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use canaveral_agent_protocol::{self as wire, Message, NodeDriver, IO_TIMEOUT};

    #[tokio::test]
    async fn cleanup_error_is_replied_to_and_status_survives_on_wire() {
        let root = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).unwrap();
        let target = Uuid::from_u128(1);
        let mut agent = Agent::new(
            root.path(),
            rustix::process::getuid().as_raw(),
            rustix::process::getgid().as_raw(),
            target,
            1,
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
                crate::serve(&mut agent, binding.clone(), guest_read, guest_write),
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
}
