#![cfg(all(unix, feature = "installer"))]

#[allow(dead_code)]
#[path = "../src/install_cli.rs"]
mod install_cli;

use canaveral_install::{
    testing::{self, Fake, FixtureDaemon},
    Error, Layout, Output, Platform, Result, StateFormat, SETUP_FILE,
};
use clap::Parser;
use serde_json::Value;
use std::{
    cell::RefCell,
    fs::{self, File},
    io::{BufReader, Write},
    net::SocketAddr,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const BIN: &str = env!("CARGO_BIN_EXE_canaverald");
const TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Parser)]
struct Cli {
    #[command(subcommand)]
    command: install_cli::ServiceCommand,
}

fn dispatch(host: &Fake, args: &[&str]) -> Result<Option<Value>> {
    let installer = host.installer();
    Cli::try_parse_from(std::iter::once("canaverald").chain(args.iter().copied()))
        .unwrap()
        .command
        .run_with(
            |version, options| installer.install_with_options(version, options),
            |removal| installer.uninstall(removal),
        )
}

fn generated_arguments(layout: Layout, definition: &str) -> Vec<&str> {
    match layout.platform {
        Platform::Linux => definition
            .lines()
            .find_map(|line| line.strip_prefix("ExecStart="))
            .unwrap()
            .split_ascii_whitespace()
            .collect(),
        Platform::MacOs => definition
            .split_once("<key>ProgramArguments</key>")
            .unwrap()
            .1
            .split_once("<array>")
            .unwrap()
            .1
            .split_once("</array>")
            .unwrap()
            .0
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(|line| {
                line.strip_prefix("<string>")
                    .unwrap()
                    .strip_suffix("</string>")
                    .unwrap()
            })
            .collect(),
    }
}

struct Service {
    layout: Layout,
    scratch: tempfile::TempDir,
    daemon: RefCell<Option<Child>>,
    address: RefCell<Option<SocketAddr>>,
    config: RefCell<PathBuf>,
}

impl Service {
    fn new(layout: Layout) -> Self {
        Self {
            layout,
            scratch: tempfile::tempdir().unwrap(),
            daemon: RefCell::default(),
            address: RefCell::default(),
            config: RefCell::default(),
        }
    }

    fn wait_for_listener(&self) -> Result<SocketAddr> {
        let until = Instant::now() + TIMEOUT;
        while Instant::now() < until {
            let stderr = fs::read_to_string(self.scratch.path().join("stderr"))?;
            for line in stderr.lines() {
                if let Ok(log) = serde_json::from_str::<Value>(line) {
                    if log["fields"]["message"] == "control role listening" {
                        let address: SocketAddr =
                            log["fields"]["address"].as_str().unwrap().parse().unwrap();
                        assert!(address.ip().is_loopback());
                        assert_ne!(address.port(), 8080);
                        return Ok(address);
                    }
                }
            }
            if self
                .daemon
                .borrow_mut()
                .as_mut()
                .unwrap()
                .try_wait()?
                .is_some()
            {
                return Err(Error::Invalid(
                    "fixture daemon exited before accepting service arguments",
                ));
            }
            thread::sleep(Duration::from_millis(20));
        }
        Err(Error::Unhealthy)
    }
}

impl FixtureDaemon for Service {
    fn start(&self, host: &Fake) -> Result<()> {
        self.stop();
        let layout = self.layout;
        let definition = fs::read_to_string(host.path(layout.definition))?;
        let args = generated_arguments(layout, &definition);
        assert_eq!(
            args,
            [
                layout.binary,
                "serve",
                "--system",
                "--config",
                layout.config,
                "--bind",
                "127.0.0.1:8080",
                "--state-dir",
                layout.state,
                "--runtime-dir",
                layout.runtime,
                "--origin",
                "http://127.0.0.1:8080",
            ]
        );
        *self.config.borrow_mut() = host.path(layout.config);
        let child = Command::new(host.path(layout.binary))
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .args(args[1..].iter().map(|arg| match *arg {
                "127.0.0.1:8080" => "127.0.0.1:0".into(),
                path if path.starts_with('/') => host.path(path).into_os_string(),
                other => other.into(),
            }))
            .stdin(Stdio::null())
            .stdout(File::create(self.scratch.path().join("stdout"))?)
            .stderr(File::create(self.scratch.path().join("stderr"))?)
            .spawn()?;
        *self.daemon.borrow_mut() = Some(child);
        *self.address.borrow_mut() = Some(self.wait_for_listener()?);
        Ok(())
    }

    fn stop(&self) {
        self.address.borrow_mut().take();
        let Some(mut child) = self.daemon.borrow_mut().take() else {
            return;
        };
        if child.try_wait().ok().flatten().is_some() {
            return;
        }
        let _ = Command::new("/bin/kill")
            .args(["-TERM", &child.id().to_string()])
            .status();
        let until = Instant::now() + TIMEOUT;
        while Instant::now() < until {
            if let Some(status) = child.try_wait().unwrap() {
                assert!(status.success(), "temporary daemon failed to shut down");
                assert_eq!(
                    fs::metadata(self.scratch.path().join("stdout"))
                        .unwrap()
                        .len(),
                    0
                );
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
        let _ = child.kill();
        let _ = child.wait();
        panic!("temporary daemon did not shut down");
    }

    fn status(&self, program: &Path, args: &[&str]) -> Result<Output> {
        // All logical paths in the probe share the same root as the binary.
        let root = program
            .ancestors()
            .nth(self.layout.binary.split('/').count() - 1)
            .unwrap();
        let output = Command::new(program)
            .env_clear()
            .env("CANAVERAL_CORE_CONFIG", &*self.config.borrow())
            .args(args.iter().map(|arg| {
                if let Some(path) = arg.strip_prefix('/') {
                    root.join(path).into_os_string()
                } else {
                    (*arg).into()
                }
            }))
            .stdin(Stdio::null())
            .output()?;
        Ok(Output {
            status: output.status.code(),
            stdout: output.stdout,
            stderr: output.stderr,
        })
    }

    fn state_format(&self, program: Option<&Path>) -> Option<StateFormat> {
        // The candidate's formats are compiled in, as the daemon passes them.
        program.map_or_else(|| Some(install_cli::state_format()), testing::state_format)
    }

    fn api_ready(&self, deadline: Instant) -> bool {
        self.address
            .borrow()
            .is_some_and(|address| testing::api_ready(address, deadline))
    }

    fn confirm(&self, name: &str) -> Result<bool> {
        let (reader, mut stdin) = std::os::unix::net::UnixStream::pair()?;
        stdin.write_all(b"Canaveral\n")?;
        drop(stdin);
        testing::confirm_name(BufReader::new(reader), name)
    }
}

impl Drop for Service {
    fn drop(&mut self) {
        if let Some(mut child) = self.daemon.get_mut().take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn installer_commands_use_the_real_daemon_in_a_fake_root() {
    for (command, flag) in [
        ("install", "--allow-state-format-change"),
        ("uninstall", "--purge-all-state-without-confirmation"),
    ] {
        let help = Command::new(BIN)
            .args([command, "--help"])
            .output()
            .unwrap();
        assert!(help.status.success());
        assert!(String::from_utf8_lossy(&help.stdout).contains(flag));
    }

    // Test-profile debug sections can exceed the installer image limit on Linux.
    // Strip a copy so both fake roots still install and execute the real daemon.
    let scratch = tempfile::tempdir().unwrap();
    let fixture = scratch.path().join("canaverald");
    let output = Command::new("strip")
        .args(["-S", "-o"])
        .arg(&fixture)
        .arg(BIN)
        .output()
        .expect("run the platform strip tool");
    assert!(
        output.status.success(),
        "strip failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let image = fs::read(&fixture).unwrap();

    for platform in [Platform::Linux, Platform::MacOs] {
        let layout = platform.layout();
        let host = Fake::new(platform).with_daemon(image.clone(), Service::new(layout));
        let report = dispatch(&host, &["install"]).unwrap().unwrap();
        assert_eq!(report["change"], "installed");
        assert_eq!(report.as_object().unwrap().len(), 2);
        let setup = format!("{}/{SETUP_FILE}", layout.state);
        assert_eq!(report["setupCredentialFile"], setup);
        let installed = host.path(layout.binary);
        assert!(
            fs::read(&installed).unwrap() == image,
            "installer copied a different image"
        );
        // The installed binary's probe reports the formats compiled into it.
        assert_eq!(
            testing::state_format(&installed),
            Some(install_cli::state_format())
        );
        let setup = host.path(&setup);
        let metadata = fs::symlink_metadata(&setup).unwrap();
        assert_eq!(metadata.mode() & 0o777, 0o600);
        assert_eq!(metadata.uid(), rustix::process::geteuid().as_raw());
        assert_eq!(metadata.nlink(), 1);
        let token = fs::read_to_string(&setup).unwrap();
        assert!(canaveral_domain::CredentialKind::Setup
            .verifier(&token)
            .is_ok());
        assert!(!report.to_string().contains(&token));

        let state = host.path(layout.state);
        let identity_path = state.join("identity.json");
        let identity = fs::read(&identity_path).unwrap();
        assert!(state.join("store/state.sqlite3").is_file());
        assert!(dispatch(&host, &["uninstall"]).unwrap().is_none());
        assert!(!installed.exists() && !host.path(layout.definition).exists());
        assert!(state.join("store/state.sqlite3").is_file());
        assert!(host.path(layout.config).is_file());

        dispatch(&host, &["install"]).unwrap();
        assert_eq!(fs::read(identity_path).unwrap(), identity);
        assert!(
            fs::read_to_string(&setup).unwrap() == token,
            "restart replaced the setup credential"
        );
        assert!(dispatch(&host, &["uninstall", "--purge"])
            .unwrap()
            .is_none());
        for path in [
            layout.state,
            layout.runtime,
            layout.binary,
            layout.config,
            layout.definition,
            layout.manifest,
        ] {
            assert!(!host.path(path).exists(), "purge retained {path}");
        }
    }
}
