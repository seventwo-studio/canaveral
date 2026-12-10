//! The agent executable: argument parsing, process protection, the stdio
//! and broker transports, and shutdown. The shipped binary passes
//! [`crate::Agent::new`], which refuses a workspace that is not a verified
//! mount root. Nothing here reads the environment or offers another way to
//! start.

#[cfg(unix)]
use crate::Shared;
use crate::{Agent, StartError};
#[cfg(unix)]
use canaveral_agent_protocol::Fault;
use std::path::Path;
use std::process::ExitCode;
use uuid::Uuid;

/// Builds the agent from the workspace root, user, group, target and
/// generation.
pub type Start = fn(&Path, u32, u32, Uuid, u64) -> Result<Agent, StartError>;

/// Run the executable with `start` as the agent constructor.
pub fn main(start: Start) -> ExitCode {
    #[cfg(target_os = "linux")]
    if crate::protect_process().is_err() {
        eprintln!("could not protect private agent descriptors");
        return ExitCode::FAILURE;
    }
    // Process cleanup signals only children the agent alone collects.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Err(error) = crate::establish_child_reaping() {
        eprintln!("could not keep exited children waitable: {error}");
        return ExitCode::FAILURE;
    }
    run(start).unwrap_or_else(|| {
        eprintln!("agent requires ROOT UID GID TARGET and an optional broker:FD");
        ExitCode::FAILURE
    })
}

fn run(start: Start) -> Option<ExitCode> {
    let mut args = std::env::args_os().skip(1);
    let root = std::path::PathBuf::from(args.next()?);
    let uid: u32 = args.next()?.to_str()?.parse().ok()?;
    let gid: u32 = args.next()?.to_str()?.parse().ok()?;
    let target: Uuid = args.next()?.to_str()?.parse().ok()?;
    let channel = args.next();
    if args.next().is_some() {
        return None;
    }
    let broker = match &channel {
        Some(channel) => Some(
            channel
                .to_str()?
                .strip_prefix("broker:")?
                .parse::<i32>()
                .ok()?,
        ),
        None => None,
    };
    #[cfg(not(unix))]
    {
        // Stdio mode needs writes that stop at the abort-acknowledgement
        // deadline, and the broker needs Unix descriptors. Neither exists
        // here, so the executable serves no transport.
        let _ = (root, uid, gid, target, broker, start);
        eprintln!("this platform offers no transport with cancellable writes");
        Some(ExitCode::FAILURE)
    }
    #[cfg(unix)]
    {
        // The supervisor cannot feed an old incarnation back as a launch argument.
        let generation = Uuid::new_v4().as_u64_pair().1;
        let agent = match start(&root, uid, gid, target, generation) {
            Ok(agent) => agent,
            Err(error) => {
                eprintln!("{error}");
                return Some(ExitCode::FAILURE);
            }
        };
        let agent = Shared::new(agent);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .ok()?;
        let result = match broker {
            Some(fd) => {
                let broker = inherited_broker(fd)?;
                runtime.block_on(crate::serve_broker(&agent, broker, generation, crate::TICK))
            }
            None => runtime.block_on(serve_stdio(&agent, generation)),
        };
        // A target call may still run on a blocking thread. Leave it to the
        // shutdown below, which waits for it, without joining the pool here.
        runtime.shutdown_background();
        // Stop every process and report the cleanup left to the supervisor
        // before the registry is destroyed. This waits for a target call
        // that is still running.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let unresolved = agent.lock().shutdown();
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let unresolved: Vec<()> = Vec::new();
        for record in &unresolved {
            eprintln!("unresolved cleanup: {record:?}");
        }
        match result {
            Ok(()) | Err(Fault::Disconnected) if unresolved.is_empty() => Some(ExitCode::SUCCESS),
            Ok(()) | Err(Fault::Disconnected) => Some(ExitCode::FAILURE),
            Err(error) => {
                eprintln!("{error}");
                Some(ExitCode::FAILURE)
            }
        }
    }
}

/// Serve one diagnostic connection on standard input and output through
/// non-blocking descriptors driven by the reactor, whose every write is
/// checked against the abort-acknowledgement deadline just before it is
/// made (see [`crate::server`]). Blocking mode is restored where it was
/// changed once the channel has closed, but not if a fatal signal kills
/// the process.
#[cfg(unix)]
async fn serve_stdio(
    agent: &Shared<Agent>,
    generation: u64,
) -> canaveral_agent_protocol::Result<()> {
    use canaveral_agent_protocol::IO_TIMEOUT;
    use tokio::io::AsyncWriteExt;
    let (input, mut output, _restore) = match crate::stdio::standard() {
        Ok(stdio) => stdio,
        Err(error) => {
            eprintln!(
                "stdio mode needs a pipe, socket or terminal on standard input and output: {error}"
            );
            return Err(Fault::Io);
        }
    };
    tokio::time::timeout(IO_TIMEOUT, output.write_all(&generation.to_be_bytes()))
        .await
        .map_err(|_| Fault::Deadline)?
        .map_err(|_| Fault::Io)?;
    crate::serve_with_tick(agent, None, input, output, crate::TICK).await
}

#[cfg(unix)]
fn inherited_broker(fd: i32) -> Option<std::os::unix::net::UnixStream> {
    use std::os::fd::{FromRawFd, OwnedFd};
    // SAFETY: F_GETFD checks that fd is open; the supervisor transfers this
    // inherited descriptor's ownership to the binary. Exclude standard I/O.
    if fd < 3 || unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
        return None;
    }
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    crate::broker_from_fd(owned).ok()
}
