//! A narrow control adapter running inside the existing watchdog's workload
//! cgroup. The lifecycle protocol stays internal to the driver.
use super::{
    args, owned_dir, process, quiet_command, read_owner, read_run, wire, BootInstant, QMP_SOCKET,
};
use crate::{
    firecracker::{engine_pin, render_config, Runtime, TAP},
    Boot, Network, VmSpec,
};
use serde_json::{json, Value};
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Read, Write},
    os::unix::{
        fs::{OpenOptionsExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::Path,
    process::{Child, Stdio},
    time::Duration,
};
use uuid::Uuid;

pub(super) const ENTRY: &str = "firecracker-adapter";
const JAIL: &str = "j/firecracker/microvm/root";
const API: &str = "j/firecracker/microvm/root/api";
pub(super) const VSOCK: &str = "j/firecracker/microvm/root/vsock";
const SYSTEM_IP: &[&str] = &["/usr/bin/ip", "/usr/sbin/ip", "/bin/ip", "/sbin/ip"];
const HTTP_MAX: usize = 64 * 1024;

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

pub(super) fn validate_config(runtime: &Runtime) -> io::Result<()> {
    if !rustix::process::geteuid().is_root() || runtime.uid == 0 || runtime.gid == 0 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    args::clean_path(&runtime.engine_directory).map(|_| ())
}

pub(super) fn validate_runtime(runtime: &Runtime) -> io::Result<()> {
    validate_config(runtime)?;
    let architecture = super::native_architecture().ok_or_else(invalid)?;
    let pin = engine_pin(architecture);
    crate::engine_store::verify_installation(
        &runtime.engine_directory,
        &[
            ("firecracker", pin.firecracker_sha256),
            ("jailer", pin.jailer_sha256),
        ],
    )
}

pub(super) fn validate_spec(spec: &VmSpec, directory: &Path) -> io::Result<()> {
    args::clean_path(&spec.disk.base)?;
    if rustix::net::SocketAddrUnix::new(directory.join(VSOCK)).is_err() {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let Boot::Kernel { kernel, initrd, .. } = &spec.boot else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    args::clean_path(kernel)?;
    if let Some(path) = initrd {
        args::clean_path(path)?;
    }
    render_config(spec)?;
    Ok(())
}

fn copy(mut source: impl Read, path: &Path) -> io::Result<File> {
    let mut output = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)?;
    io::copy(&mut source, &mut output)?;
    output.sync_all()?;
    Ok(output)
}

pub(super) fn stage(
    directory: &Path,
    spec: &VmSpec,
    runtime: &Runtime,
    base: &mut File,
) -> io::Result<()> {
    let Boot::Kernel { kernel, initrd, .. } = &spec.boot else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    for path in std::iter::once(kernel).chain(initrd.iter()) {
        crate::engine_store::verify_host_directory(path.parent().ok_or_else(invalid)?)?;
    }
    let disk = copy(base, &directory.join("sandbox-disk"))?;
    rustix::fs::fchown(
        &disk,
        Some(rustix::process::Uid::from_raw(runtime.uid)),
        Some(rustix::process::Gid::from_raw(runtime.gid)),
    )?;
    disk.sync_all()?;
    copy(
        crate::engine_store::open_host_file(kernel)?,
        &directory.join("sandbox-kernel"),
    )?;
    if let Some(initrd) = initrd {
        copy(
            crate::engine_store::open_host_file(initrd)?,
            &directory.join("sandbox-initrd"),
        )?;
    }
    Ok(())
}

fn stage_jail(instance: &File, spec: &VmSpec, runtime: &Runtime) -> io::Result<()> {
    // The watchdog starts the next adapter only after proving the previous
    // generation absent. The previous jail is removed relative to the
    // verified instance directory, without following links or entering
    // another mount, so a swapped entry never reaches outside it.
    owned_dir::remove_entry(instance, c"j")?;
    let jail = Path::new(JAIL);
    fs::create_dir_all(jail)?;
    fs::hard_link("sandbox-disk", jail.join("disk"))?;
    for (source, destination) in [("sandbox-kernel", "kernel"), ("sandbox-initrd", "initrd")] {
        if source == "sandbox-initrd"
            && !matches!(
                spec.boot,
                Boot::Kernel {
                    initrd: Some(_),
                    ..
                }
            )
        {
            continue;
        }
        let output = copy(File::open(source)?, &jail.join(destination))?;
        rustix::fs::fchown(
            &output,
            Some(rustix::process::Uid::from_raw(runtime.uid)),
            Some(rustix::process::Gid::from_raw(runtime.gid)),
        )?;
    }
    Ok(())
}

fn find_system_ip<T>(open: impl Fn(&Path) -> io::Result<T>) -> io::Result<(&'static Path, T)> {
    SYSTEM_IP
        .iter()
        .map(|path| Path::new(*path))
        .find_map(|path| open(path).ok().map(|file| (path, file)))
        .ok_or_else(|| io::Error::other("no trusted system ip executable"))
}

fn isolated_network(spec: &VmSpec, runtime: &Runtime) -> io::Result<()> {
    // SAFETY: this adapter is single-threaded here. The kernel creates a
    // private namespace with no links to the host. It disappears on exit.
    if unsafe { libc::unshare(libc::CLONE_NEWNET) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if spec.network != Network::None {
        let (ip, file) = find_system_ip(|path| {
            crate::engine_store::verify_host_directory(path.parent().ok_or_else(invalid)?)?;
            process::check_native_file(crate::engine_store::open_host_file(path)?)
        })?;
        let uid = runtime.uid.to_string();
        for argv in [
            &["tuntap", "add", "dev", TAP, "mode", "tap", "user", &uid][..],
            &["link", "set", "dev", TAP, "addrgenmode", "none"][..],
            &["link", "set", "dev", TAP, "up"][..],
        ] {
            let mut command = quiet_command(ip);
            command.args(argv);
            let executable = process::NativeExec::with_file(&command, file.try_clone()?)?;
            let child = process::spawn_executable(&mut command, executable, None, false)?;
            super::wait_tool(child)?;
        }
    }
    Ok(())
}

fn spawn_jailer(spec: &VmSpec, runtime: &Runtime, cgroup: &Path) -> io::Result<Child> {
    let parent = cgroup
        .strip_prefix("/sys/fs/cgroup")
        .map_err(io::Error::other)?;
    // The workload bootstrap has already joined the recorded leaf. The
    // jailer stays in it and keeps its default seccomp filters.
    let pin = engine_pin(super::native_architecture().ok_or_else(invalid)?);
    let jailer_path = runtime.engine_directory.join("jailer");
    let mut jailer = crate::engine_store::open_host_file(&jailer_path)?;
    crate::firecracker::verify_engine(&mut jailer, pin.jailer_sha256)?;
    let firecracker =
        crate::engine_store::open_host_file(&runtime.engine_directory.join("firecracker"))?;
    fs::create_dir("j/source")?;
    let engine = std::env::current_dir()?.join("j/source/firecracker");
    copy(firecracker, &engine)?;
    crate::firecracker::verify_engine(
        crate::engine_store::open_host_file(&engine)?,
        pin.firecracker_sha256,
    )?;
    fs::set_permissions(&engine, fs::Permissions::from_mode(0o555))?;
    let mut command = quiet_command(&jailer_path);
    command
        .args(["--id", "microvm", "--exec-file"])
        .arg(engine)
        .args([
            "--uid",
            &runtime.uid.to_string(),
            "--gid",
            &runtime.gid.to_string(),
        ])
        .args(["--cgroup-version", "2", "--parent-cgroup"])
        .arg(parent)
        .arg("--chroot-base-dir")
        .arg(std::env::current_dir()?.join("j"))
        .args(["--", "--api-sock", "/api"]);
    let mut diagnostics = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open("firecracker.stderr")?;
    writeln!(diagnostics, "starting pinned jailer for sandbox")?;
    command.stderr(Stdio::from(diagnostics));
    if spec.serial_log {
        command.stdout(Stdio::piped());
    }
    let executable = process::NativeExec::with_file(&command, jailer)?;
    let mut child = process::spawn_executable(&mut command, executable, None, false)?;
    if let Some(stdout) = child.stdout.take() {
        super::serial::collect(stdout, Path::new(super::SERIAL_LOG));
    }
    Ok(child)
}

pub(super) fn run(args: &[OsString]) -> io::Result<()> {
    let [generation, inherited] = args else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    let generation: Uuid = generation
        .to_str()
        .ok_or_else(invalid)?
        .parse()
        .map_err(io::Error::other)?;
    // The bootstrap validated this exact sealed-in input before exec.
    drop(process::take_inherited_base(inherited)?);
    let dir = Path::new(".");
    super::disk::private_directory(dir)?;
    let owner = read_owner(&dir.join(super::RECORD))?;
    // The working directory must be the instance directory this driver
    // created, not a copy of its records at the same path.
    let instance = File::from(rustix::fs::open(
        dir,
        owned_dir::DIRECTORY_FLAGS,
        rustix::fs::Mode::empty(),
    )?);
    let recorded = owner.directory.as_ref().ok_or_else(invalid)?;
    if !matches!(owned_dir::verify_directory(&instance, recorded), Ok(true)) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let runtime = owner.firecracker.ok_or_else(invalid)?;
    let run = read_run(dir)
        .map_err(io::Error::other)?
        .ok_or_else(invalid)?;
    let identity = run.identity.as_ref().ok_or_else(invalid)?;
    if run.generation != generation || run.boot != super::current_boot()? || !run.supervised {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    identity.verify_namespace_init()?;
    let cgroup = run.cgroup(owner.handle.id).ok_or_else(invalid)?;
    let result = run_generation(&instance, &owner.spec, &runtime, &cgroup);
    if let Err(error) = &result {
        if let Ok(mut log) = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open("firecracker.stderr")
        {
            let _ = writeln!(log, "sandbox adapter: {error}");
        }
    }
    result
}

fn run_generation(
    instance: &File,
    spec: &VmSpec,
    runtime: &Runtime,
    cgroup: &Path,
) -> io::Result<()> {
    validate_runtime(runtime)?;
    stage_jail(instance, spec, runtime)?;
    crash_fixture("jail");
    isolated_network(spec, runtime)?;
    crash_fixture("tap");
    let mut child = spawn_jailer(spec, runtime, cgroup)?;
    crash_fixture("engine");
    let result = serve(spec, &mut child);
    if child.try_wait()?.is_none() {
        let _ = child.kill();
    }
    let _ = child.wait();
    result
}

fn crash_fixture(_stage: &str) {
    #[cfg(feature = "testing")]
    if fs::read_to_string("fixture-firecracker-cut").is_ok_and(|value| value == _stage) {
        std::process::exit(86);
    }
}

fn serve(spec: &VmSpec, child: &mut Child) -> io::Result<()> {
    let deadline = BootInstant::after(super::START_TIMEOUT);
    loop {
        if let Some(status) = child.try_wait()? {
            return Err(io::Error::other(format!(
                "jailer exited before readiness: {status}"
            )));
        }
        if Path::new(API).exists() {
            break;
        }
        if deadline.expired() {
            return Err(io::ErrorKind::TimedOut.into());
        }
        deadline.sleep_slice();
    }

    let config = render_config(spec)?;
    let pid = child.id();
    for (path, body) in [
        ("/machine-config", &config["machine-config"]),
        ("/boot-source", &config["boot-source"]),
        ("/drives/root", &config["drives"][0]),
    ] {
        api(pid, "PUT", path, body, deadline)?;
    }
    if spec.network != Network::None {
        api(
            pid,
            "PUT",
            "/network-interfaces/isolated",
            &config["network-interfaces"][0],
            deadline,
        )?;
    }
    if spec.agent_channel {
        api(pid, "PUT", "/vsock", &config["vsock"], deadline)?;
    }
    crash_fixture("configured");
    let listener = UnixListener::bind(QMP_SOCKET)?;
    fs::set_permissions(QMP_SOCKET, fs::Permissions::from_mode(0o600))?;
    listener.set_nonblocking(true)?;
    loop {
        if let Some(status) = child.try_wait()? {
            return Err(io::Error::other(format!("Firecracker exited: {status}")));
        }
        match listener.accept() {
            Ok((socket, _)) => {
                if control(socket, child).unwrap_or(false) {
                    return Ok(());
                }
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                BootInstant::after(Duration::from_millis(5)).sleep_slice();
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

fn control(socket: UnixStream, child: &mut Child) -> io::Result<bool> {
    socket.set_nonblocking(true)?;
    let mut reader = BufReader::new(socket);
    let deadline = BootInstant::after(super::QMP_TIMEOUT);
    let greeting = b"{\"QMP\":{\"version\":{},\"capabilities\":[]}}\n";
    wire::write_all(reader.get_mut(), greeting, deadline)?;
    loop {
        let deadline = BootInstant::after(super::QMP_TIMEOUT);
        let request: Value = serde_json::from_slice(&wire::read_line(&mut reader, deadline)?)?;
        let command = request["execute"].as_str().ok_or_else(invalid)?;
        let pid = child.id();
        let reply = match command {
            "qmp_capabilities" => Ok(json!({})),
            "query-status" => api(pid, "GET", "/", &Value::Null, deadline).and_then(|state| {
                match state["state"].as_str() {
                    Some("Not started") => Ok(json!({"running": false, "status": "prelaunch"})),
                    Some("Running") => Ok(json!({"running": true, "status": "running"})),
                    Some("Paused") => Ok(json!({"running": false, "status": "paused"})),
                    _ => Err(invalid()),
                }
            }),
            "cont" => api(pid, "GET", "/", &Value::Null, deadline).and_then(|state| {
                match state["state"].as_str() {
                    Some("Not started") => api(
                        pid,
                        "PUT",
                        "/actions",
                        &json!({"action_type": "InstanceStart"}),
                        deadline,
                    ),
                    Some("Paused") => {
                        api(pid, "PATCH", "/vm", &json!({"state": "Resumed"}), deadline)
                    }
                    Some("Running") => Ok(Value::Null),
                    _ => Err(invalid()),
                }
            }),
            "stop" => api(pid, "GET", "/", &Value::Null, deadline).and_then(|state| {
                match state["state"].as_str() {
                    Some("Running") => {
                        api(pid, "PATCH", "/vm", &json!({"state": "Paused"}), deadline)
                    }
                    Some("Not started" | "Paused") => Ok(Value::Null),
                    _ => Err(invalid()),
                }
            }),
            "quit" => {
                child.kill()?;
                child.wait()?;
                return Ok(true);
            }
            _ => Err(io::ErrorKind::Unsupported.into()),
        };
        let mut frame = match reply {
            Ok(reply) => json!({"return": reply}),
            Err(_) => json!({"error": {"class": "GenericError", "desc": "sandbox control failed"}}),
        };
        if let Some(id) = request.get("id") {
            frame["id"] = id.clone();
        }
        let mut bytes = serde_json::to_vec(&frame)?;
        bytes.push(b'\n');
        wire::write_all(reader.get_mut(), &bytes, deadline)?;
    }
}

fn api(
    pid: u32,
    method: &str,
    path: &str,
    body: &Value,
    deadline: BootInstant,
) -> io::Result<Value> {
    let mut socket = wire::connect(Path::new(API), deadline)?;
    let actual = rustix::net::sockopt::socket_peercred(&socket)?;
    if actual.pid.as_raw_nonzero().get() as u32 != pid {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let body = if body.is_null() {
        Vec::new()
    } else {
        serde_json::to_vec(body)?
    };
    let mut header = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n");
    if !body.is_empty() {
        header.push_str(&format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ));
    }
    header.push_str("\r\n");
    wire::write_all(&mut socket, header.as_bytes(), deadline)?;
    wire::write_all(&mut socket, &body, deadline)?;
    let mut reader = BufReader::new(socket);
    let status = wire::read_line(&mut reader, deadline)?;
    let code = std::str::from_utf8(&status)
        .map_err(io::Error::other)?
        .split_ascii_whitespace()
        .nth(1)
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(invalid)?;
    if !(200..300).contains(&code) {
        return Err(io::Error::other(format!("{method} {path}: HTTP {code}")));
    }
    let mut length = 0;
    for _ in 0..32 {
        let line = wire::read_line(&mut reader, deadline)?;
        let line = std::str::from_utf8(&line).map_err(io::Error::other)?.trim();
        if line.is_empty() {
            if length == 0 {
                return Ok(Value::Null);
            }
            let mut data = vec![0; length];
            wire::read_exact(&mut reader, &mut data, deadline)?;
            return serde_json::from_slice(&data).map_err(io::Error::other);
        }
        if let Some((name, value)) = line.split_once(':') {
            if name.eq_ignore_ascii_case("content-length") && code != 204 {
                length = value
                    .trim()
                    .parse::<usize>()
                    .ok()
                    .filter(|len| *len <= HTTP_MAX)
                    .ok_or_else(invalid)?;
            }
        }
    }
    Err(invalid())
}

#[cfg(test)]
mod ip_tests {
    use super::*;

    #[test]
    fn only_trusted_fixed_ip_locations_are_candidates() {
        for expected in ["/usr/bin/ip", "/usr/sbin/ip", "/bin/ip", "/sbin/ip"] {
            let (path, ()) = find_system_ip(|path| {
                if path == Path::new(expected) {
                    Ok(())
                } else {
                    Err(io::ErrorKind::PermissionDenied.into())
                }
            })
            .unwrap();
            assert_eq!(path, Path::new(expected));
        }
        assert!(find_system_ip(|path| {
            assert!(SYSTEM_IP.contains(&path.to_str().unwrap()));
            Err::<(), _>(io::ErrorKind::PermissionDenied.into())
        })
        .is_err());
    }
}
