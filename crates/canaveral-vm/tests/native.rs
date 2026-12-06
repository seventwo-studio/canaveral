#![cfg(target_os = "linux")]

use canaveral_vm::{
    qemu::{Config, QemuDriver},
    Architecture, Boot, BootDisk, Driver, InstanceHandle, Limits, Network, Observation, VmSpec,
};
use std::{
    env, fs,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    thread,
    time::{Duration, Instant},
};
use uuid::Uuid;

struct Running<'a>(&'a QemuDriver, InstanceHandle);

impl Drop for Running<'_> {
    fn drop(&mut self) {
        let _ = self.0.force_stop(&self.1);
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
    let driver = QemuDriver::new(Config {
        installation: Uuid::new_v4(),
        root: root.path().to_path_buf(),
        qemu_system: path("CNV_QEMU_SYSTEM"),
        qemu_img: path("CNV_QEMU_IMG"),
        helper: path("CNV_QEMU_HELPER"),
        cgroup_subtree: env::var_os("CNV_QEMU_CGROUP").map(PathBuf::from),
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
    let dir = driver.instance_directory(id);
    let serial = dir.join("serial.log");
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
        serial_log: serial.clone(),
        agent_socket: dir.join("agent.sock"),
    };
    let vm = Running(&driver, driver.prepare(id, &spec).unwrap());
    driver.start(&vm.1).unwrap();
    let marker = env::var("CNV_QEMU_SERIAL_MARKER").expect("set CNV_QEMU_SERIAL_MARKER");
    assert!(!marker.is_empty());
    let limit = Instant::now() + Duration::from_secs(30);
    while !String::from_utf8_lossy(&fs::read(&serial).unwrap()).contains(&marker) {
        assert!(Instant::now() < limit, "serial boot marker did not arrive");
        thread::sleep(Duration::from_millis(100));
    }
    driver.pause(&vm.1).unwrap();
    assert_eq!(driver.observe(&vm.1), Ok(Observation::Paused));
    driver.resume(&vm.1).unwrap();
    assert_eq!(driver.observe(&vm.1), Ok(Observation::Running));
    driver.force_stop(&vm.1).unwrap();
    assert_eq!(driver.observe(&vm.1), Ok(Observation::Stopped));
}
