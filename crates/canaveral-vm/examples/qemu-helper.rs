//! Standalone helper entry point for the operator-run Linux test.

#[cfg(target_os = "linux")]
fn main() {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    let result = canaveral_vm::qemu::run_helper(&arguments);
    std::process::exit(if matches!(result, Some(Ok(()))) { 0 } else { 1 });
}

#[cfg(not(target_os = "linux"))]
fn main() {}
