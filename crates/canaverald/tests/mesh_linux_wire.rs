#![cfg(target_os = "linux")]

#[test]
#[ignore = "requires disposable Linux namespaces, WireGuard and TCX"]
fn enrolled_daemons_enforce_mesh_on_the_wire() {
    let status = std::process::Command::new("bash")
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../script/test_daemon_mesh_linux.sh"
        ))
        .arg(env!("CARGO_BIN_EXE_canaverald"))
        .status()
        .expect("start the daemon mesh fixture");
    assert!(status.success(), "daemon mesh fixture failed");
}
