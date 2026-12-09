fn main() -> std::process::ExitCode {
    use canaveral_agent::Agent;
    use canaveral_agent_protocol::{Fault, IO_TIMEOUT};
    use tokio::io::AsyncWriteExt;

    #[cfg(target_os = "linux")]
    if canaveral_agent::protect_process().is_err() {
        eprintln!("could not protect private agent descriptors");
        return std::process::ExitCode::FAILURE;
    }

    fn run() -> Option<std::process::ExitCode> {
        let mut args = std::env::args_os().skip(1);
        let root = std::path::PathBuf::from(args.next()?);
        let uid = args.next()?.to_str()?.parse().ok()?;
        let gid = args.next()?.to_str()?.parse().ok()?;
        let target = args.next()?.to_str()?.parse().ok()?;
        let mut channel = None;
        let mut managed = None;
        let mut staging = None;
        for arg in args {
            let arg = arg.to_str()?;
            if let Some(fd) = arg.strip_prefix("broker:") {
                if channel.replace(fd.parse::<i32>().ok()?).is_some() {
                    return None;
                }
            } else if let Some(path) = arg.strip_prefix("managed-stage-parent:") {
                if path.is_empty() || staging.replace(std::path::PathBuf::from(path)).is_some() {
                    return None;
                }
            } else {
                let bytes = arg.strip_prefix("managed-transfer-bytes:")?;
                if managed.replace(bytes.parse::<u64>().ok()?).is_some() {
                    return None;
                }
            }
        }

        // The supervisor cannot feed an old incarnation back as a launch argument.
        let generation = uuid::Uuid::new_v4().as_u64_pair().1;
        let mut agent = match (staging, managed) {
            (None, None) => Agent::new(&root, uid, gid, target, generation).ok()?,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            (Some(path), bytes) => Agent::with_managed_transfer_limit(
                &root,
                &path,
                uid,
                gid,
                target,
                generation,
                bytes.unwrap_or_else(|| canaveral_capability::Limits::default().transfer_bytes),
            )
            .ok()?,
            _ => return None,
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .ok()?;
        let result = if let Some(fd) = channel {
            #[cfg(unix)]
            {
                let broker = inherited_broker(fd)?;
                runtime.block_on(canaveral_agent::serve_broker(
                    &mut agent,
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
                    &mut agent,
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
        match result {
            Ok(()) | Err(Fault::Disconnected) => Some(std::process::ExitCode::SUCCESS),
            Err(error) => {
                eprintln!("{error}");
                Some(std::process::ExitCode::FAILURE)
            }
        }
    }

    run().unwrap_or_else(|| {
        eprintln!("agent requires ROOT UID GID TARGET with optional broker:FD, managed-stage-parent:PATH and managed-transfer-bytes:BYTES");
        std::process::ExitCode::FAILURE
    })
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
