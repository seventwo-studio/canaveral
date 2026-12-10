#![cfg(target_os = "linux")]

use canaveral_vm::{
    qemu::{Config, QemuDriver},
    Architecture, Boot, BootDisk, Driver, InstanceHandle, Limits, Network, RunRef, VmSpec, VmState,
};
use std::{
    env, fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

struct Running<'a>(&'a QemuDriver, InstanceHandle, Option<RunRef>);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        if let Some(run) = &self.2 {
            let _ = self.0.force_stop(run);
        }
        let _ = self.0.destroy(&self.1);
    }
}

fn path(name: &str) -> PathBuf {
    env::var_os(name)
        .unwrap_or_else(|| panic!("set {name}"))
        .into()
}

#[test]
#[ignore = "requires an operator-approved Linux KVM host and pinned boot artifacts"]
fn real_qemu_kvm_boot() {
    let root = tempfile::Builder::new()
        .prefix("cnv-kvm-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    let delegated = env::var_os("CNV_QEMU_CGROUP").map(PathBuf::from);
    let driver = QemuDriver::new(Config {
        installation: Uuid::new_v4(),
        root: root.path().to_path_buf(),
        qemu_system: path("CNV_QEMU_SYSTEM"),
        qemu_img: path("CNV_QEMU_IMG"),
        helper: path("CNV_QEMU_HELPER"),
        firmware: None,
        cgroup_subtree: delegated.clone(),
        limits: Limits {
            vcpus: 2,
            memory_mib: 2048,
        },
    })
    .unwrap();
    let probe = driver.probe().unwrap();
    assert!(probe.accelerator_present, "the current user needs /dev/kvm");
    let architecture = match std::env::consts::ARCH {
        "x86_64" => Architecture::X86_64,
        "aarch64" => Architecture::Aarch64,
        _ => panic!("unsupported Linux test architecture"),
    };
    assert!(probe.architectures.contains(&architecture));
    let sha256 = env::var("CNV_QEMU_BASE_SHA256").expect("set CNV_QEMU_BASE_SHA256");
    assert_eq!(sha256.len(), 64);
    assert!(sha256.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let mut checksum = [0; 32];
    for (index, byte) in checksum.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&sha256[index * 2..index * 2 + 2], 16).unwrap();
    }
    let id = Uuid::new_v4();
    let spec = VmSpec {
        architecture,
        vcpus: 1,
        memory_mib: 1024,
        disk: BootDisk {
            base: path("CNV_QEMU_BASE"),
            sha256: checksum,
        },
        boot: Boot::Kernel {
            kernel: path("CNV_QEMU_KERNEL"),
            initrd: env::var_os("CNV_QEMU_INITRD").map(PathBuf::from),
            command_line: env::var("CNV_QEMU_CMDLINE").expect("set CNV_QEMU_CMDLINE"),
        },
        network: Network::None,
        serial_log: true,
        agent_channel: true,
        additional_devices: Vec::new(),
    };
    let prepared = driver.prepare(id, &spec).unwrap();
    let serial = prepared.serial_log.unwrap();
    let mut vm = Running(&driver, prepared.instance, None);
    vm.2 = Some(driver.start(&vm.1).unwrap());
    let run = vm.2.as_ref().unwrap();
    if let Some(subtree) = delegated {
        assert_cgroup_layout(&driver, run, subtree);
    }
    let marker = env::var("CNV_QEMU_SERIAL_MARKER").expect("set CNV_QEMU_SERIAL_MARKER");
    assert!(!marker.is_empty());
    let limit = Instant::now() + Duration::from_secs(30);
    while !String::from_utf8_lossy(&fs::read(&serial).unwrap()).contains(&marker) {
        assert!(Instant::now() < limit, "serial boot marker did not arrive");
        thread::sleep(Duration::from_millis(100));
    }
    driver.pause(run).unwrap();
    assert_eq!(driver.observe(&vm.1).unwrap().state, VmState::Paused);
    driver.resume(run).unwrap();
    assert_eq!(driver.observe(&vm.1).unwrap().state, VmState::Running);
    driver.force_stop(run).unwrap();
    assert_eq!(driver.observe(&vm.1).unwrap().state, VmState::Stopped);
}

fn assert_cgroup_layout(driver: &QemuDriver, run: &RunRef, subtree: PathBuf) {
    let dir = driver.instance_directory(run.instance.id);
    let bytes = fs::read(dir.join("run.json")).unwrap();
    let record: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    let pid = record["identity"]["pid"].as_u64().unwrap();
    let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let watchdog: u64 = status
        .lines()
        .find_map(|line| line.strip_prefix("PPid:"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    assert!(watchdog > 1);
    let path = |pid| {
        let cgroup = fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
        let relative = cgroup
            .lines()
            .find_map(|line| line.strip_prefix("0::/"))
            .unwrap();
        PathBuf::from("/sys/fs/cgroup")
            .join(relative)
            .canonicalize()
            .unwrap()
    };
    let workload_path = path(pid);
    let watchdog_path = path(watchdog);
    let caller_path = path(std::process::id().into());
    let subtree = subtree.canonicalize().unwrap();
    assert_eq!(workload_path.parent(), Some(subtree.as_path()));
    assert_eq!(watchdog_path.parent(), Some(subtree.as_path()));
    assert_ne!(workload_path, watchdog_path);
    assert!(!watchdog_path.starts_with(caller_path));
}
