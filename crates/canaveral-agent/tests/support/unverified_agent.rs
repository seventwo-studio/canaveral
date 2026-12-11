//! TEST ONLY. The agent executable serving a workspace whose mount root is
//! NOT verified, so integration tests can run the executable against a
//! temporary directory. It exists only with the `unverified-workspace`
//! feature, which the crate enables solely through its own dev-dependency,
//! and which fails to compile without debug assertions. It is never
//! installed or packaged; the shipped binary is `canaveral-agent`.

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn main() -> std::process::ExitCode {
    canaveral_agent::executable::main(|root, uid, gid, target, generation| {
        canaveral_agent::Agent::with_unverified_workspace(
            root,
            uid,
            gid,
            target,
            generation,
            canaveral_capability::Limits::default(),
        )
    })
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn main() -> std::process::ExitCode {
    eprintln!("the unverified test agent serves files only on Linux and macOS");
    std::process::ExitCode::FAILURE
}
