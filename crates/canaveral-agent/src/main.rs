//! The shipped agent executable. It starts only on a workspace the kernel
//! verifies as the root of its own mount. It has no opt-out under any
//! feature combination: `agent_conformance::shipped_binary_has_no_workspace_opt_out`
//! checks this source and the built artifact.

fn main() -> std::process::ExitCode {
    canaveral_agent::executable::main(canaveral_agent::Agent::new)
}
