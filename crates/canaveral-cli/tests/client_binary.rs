use std::process::Command;

#[test]
fn version_uses_the_installed_command_name() {
    let output = Command::new(env!("CARGO_BIN_EXE_canaveral"))
        .arg("--version")
        .env_clear()
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    assert_eq!(
        output.stdout,
        format!("canaveral {}\n", env!("CARGO_PKG_VERSION")).as_bytes()
    );
}
