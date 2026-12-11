use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_canaverald");

#[cfg(any(unix, feature = "installer"))]
#[test]
fn installer_commands_are_advertised_only_when_enabled() {
    let output = Command::new(BIN)
        .env_clear()
        .arg("--help")
        .output()
        .unwrap();
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    for command in ["install", "uninstall"] {
        let advertised = help
            .lines()
            .any(|line| line.split_whitespace().next() == Some(command));
        assert_eq!(advertised, cfg!(feature = "installer"), "{command}");
    }
}

#[cfg(all(unix, not(feature = "installer")))]
#[test]
fn installer_free_cli_rejects_both_service_commands() {
    for command in ["install", "uninstall"] {
        let output = Command::new(BIN).env_clear().arg(command).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("unrecognized subcommand"));
    }
}

#[cfg(all(not(unix), feature = "installer"))]
#[test]
fn installer_commands_report_unsupported_without_touching_state() {
    let expected = canaveral_install::Error::Unsupported.to_string();
    for command in ["install", "uninstall"] {
        for format in ["text", "json"] {
            let output = Command::new(BIN)
                .env_clear()
                .args([command, "--output", format])
                .output()
                .unwrap();
            assert_eq!(output.status.code(), Some(2));
            assert!(output.stdout.is_empty());
            if format == "json" {
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&output.stderr).unwrap(),
                    serde_json::json!({"code": "local_error", "title": expected})
                );
            } else {
                assert_eq!(
                    String::from_utf8(output.stderr).unwrap().trim_end(),
                    expected
                );
            }
        }
    }
}

#[cfg(all(not(unix), not(feature = "installer")))]
#[test]
fn installer_free_binary_reports_unsupported_daemon_platform() {
    let output = Command::new(BIN)
        .env_clear()
        .arg("install")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    assert_eq!(
        String::from_utf8(output.stderr).unwrap().trim_end(),
        "the Canaveral daemon requires Unix"
    );
}
