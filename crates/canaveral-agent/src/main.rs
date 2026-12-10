fn main() -> std::process::ExitCode {
    use canaveral_agent::Shared;
    use canaveral_agent_protocol::{Fault, IO_TIMEOUT};
    use tokio::io::AsyncWriteExt;

    #[cfg(target_os = "linux")]
    if canaveral_agent::protect_process().is_err() {
        eprintln!("could not protect private agent descriptors");
        return std::process::ExitCode::FAILURE;
    }
    // Process cleanup signals only children the agent alone collects.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if let Err(error) = canaveral_agent::establish_child_reaping() {
        eprintln!("could not keep exited children waitable: {error}");
        return std::process::ExitCode::FAILURE;
    }

    fn run() -> Option<std::process::ExitCode> {
        let mut args = std::env::args_os().skip(1);
        let root = std::path::PathBuf::from(args.next()?);
        let uid = args.next()?.to_str()?.parse().ok()?;
        let gid = args.next()?.to_str()?.parse().ok()?;
        let target = args.next()?.to_str()?.parse().ok()?;
        let channel = args.next();
        if args.next().is_some() {
            return None;
        }

        // The supervisor cannot feed an old incarnation back as a launch argument.
        let generation = uuid::Uuid::new_v4().as_u64_pair().1;
        let agent = match start(&root, uid, gid, target, generation) {
            Ok(agent) => agent,
            Err(error) => {
                eprintln!("{error}");
                return Some(std::process::ExitCode::FAILURE);
            }
        };
        let agent = Shared::new(agent);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .ok()?;
        let result = if let Some(channel) = channel {
            let fd = channel.to_str()?.strip_prefix("broker:")?;
            #[cfg(unix)]
            {
                let broker = inherited_broker(fd.parse().ok()?)?;
                runtime.block_on(canaveral_agent::serve_broker(
                    &agent,
                    broker,
                    generation,
                    canaveral_agent::TICK,
                ))
            }
            #[cfg(not(unix))]
            {
                let _ = fd;
                return None;
            }
        } else {
            runtime.block_on(async {
                let mut out = tokio::io::stdout();
                tokio::time::timeout(IO_TIMEOUT, async {
                    out.write_u64(generation).await?;
                    out.flush().await
                })
                .await
                .map_err(|_| Fault::Deadline)?
                .map_err(|_| Fault::Io)?;
                canaveral_agent::serve_with_tick(
                    &agent,
                    None,
                    tokio::io::stdin(),
                    out,
                    canaveral_agent::TICK,
                )
                .await
            })
        };
        // An inherited stdin read may still be waiting on a hostile peer.
        // Leave after resource cleanup without joining that blocking worker.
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
            Ok(()) | Err(Fault::Disconnected) if unresolved.is_empty() => {
                Some(std::process::ExitCode::SUCCESS)
            }
            Ok(()) | Err(Fault::Disconnected) => Some(std::process::ExitCode::FAILURE),
            Err(error) => {
                eprintln!("{error}");
                Some(std::process::ExitCode::FAILURE)
            }
        }
    }

    run().unwrap_or_else(|| {
        eprintln!("agent requires ROOT UID GID TARGET and an optional broker:FD");
        std::process::ExitCode::FAILURE
    })
}

/// The workspace root must be the root of its own mount. Test builds can
/// serve a temporary directory when the environment asks for it.
fn start(
    root: &std::path::Path,
    uid: u32,
    gid: u32,
    target: uuid::Uuid,
    generation: u64,
) -> Result<canaveral_agent::Agent, canaveral_agent::StartError> {
    #[cfg(all(
        feature = "unverified-workspace",
        any(target_os = "linux", target_os = "macos")
    ))]
    if std::env::var_os("CANAVERAL_AGENT_UNVERIFIED_WORKSPACE").is_some() {
        return canaveral_agent::Agent::with_unverified_workspace(
            root,
            uid,
            gid,
            target,
            generation,
            canaveral_capability::Limits::default(),
        );
    }
    canaveral_agent::Agent::new(root, uid, gid, target, generation)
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
    canaveral_agent::broker_from_fd(owned).ok()
}
