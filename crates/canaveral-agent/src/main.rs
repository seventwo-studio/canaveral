fn main() -> std::process::ExitCode {
    use canaveral_agent::Agent;
    use canaveral_agent_protocol::{Binding, Fault};

    fn run() -> Option<std::process::ExitCode> {
        let mut args = std::env::args_os().skip(1);
        let root = std::path::PathBuf::from(args.next()?);
        let uid = args.next()?.to_str()?.parse().ok()?;
        let gid = args.next()?.to_str()?.parse().ok()?;
        let binding = Binding {
            target: args.next()?.to_str()?.parse().ok()?,
            generation: args.next()?.to_str()?.parse().ok()?,
            session: args.next()?.to_str()?.parse().ok()?,
        };
        if args.next().is_some() {
            return None;
        }
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_time()
            .build()
            .ok()?;
        let result = {
            let mut agent = Agent::new(&root, uid, gid, binding.target, binding.generation).ok()?;
            runtime.block_on(canaveral_agent::serve(
                &mut agent,
                binding,
                tokio::io::stdin(),
                tokio::io::stdout(),
            ))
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
        eprintln!("agent requires ROOT UID GID TARGET GENERATION SESSION and a matching unprivileged user");
        std::process::ExitCode::FAILURE
    })
}
