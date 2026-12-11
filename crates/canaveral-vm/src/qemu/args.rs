use super::{AGENT_CHANNEL, FIRMWARE_VARS, OVERLAY, QMP_SOCKET};
use crate::{Architecture, Boot, Network, VmSpec, WindowsPhase};
use serde_json::json;
use std::{
    io,
    path::{Component, Path},
};

pub(super) fn clean_path(path: &Path) -> io::Result<&str> {
    let value = path
        .to_str()
        .filter(|value| !value.chars().any(|c| c.is_control() || c == ','))
        .ok_or(io::ErrorKind::InvalidInput)?;
    if !path.is_absolute()
        || path
            .components()
            .any(|component| matches!(component, Component::ParentDir | Component::CurDir))
        || value
            .split('/')
            .skip(1)
            .any(|part| part.is_empty() || part == ".")
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(value)
}

fn validate_tap(name: &str) -> io::Result<()> {
    if name.is_empty()
        || name.len() > 15
        || !name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    Ok(())
}

pub(super) fn validate(spec: &VmSpec, directory: &Path) -> io::Result<()> {
    crate::firecracker::reject_legacy_isolated_attachment(spec).map_err(io::Error::other)?;
    if spec.network == Network::Isolated || !spec.additional_devices.is_empty() {
        return Err(io::ErrorKind::Unsupported.into());
    }
    clean_path(directory)?;
    clean_path(&spec.disk.base)?;
    if spec.disk.base.starts_with(directory) {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    for name in [super::AGENT_SOCKET, QMP_SOCKET, super::WATCH_SOCKET] {
        rustix::net::SocketAddrUnix::new(directory.join(name))?;
    }
    if let Network::NamedAttachment(name) = &spec.network {
        validate_tap(name)?;
    }
    match &spec.boot {
        Boot::Kernel {
            kernel,
            initrd,
            command_line,
        } => {
            clean_path(kernel)?;
            if let Some(initrd) = initrd {
                clean_path(initrd)?;
            }
            if command_line.len() > 4096 || command_line.chars().any(char::is_control) {
                return Err(io::ErrorKind::InvalidInput.into());
            }
        }
        Boot::Efi => {}
        Boot::Windows(_) => super::windows::validate(spec, directory)?,
        Boot::MacOs | Boot::MacOsRestore { .. } => return Err(io::ErrorKind::Unsupported.into()),
    }
    Ok(())
}

pub(super) fn build(
    spec: &VmSpec,
    directory: &Path,
    software: bool,
    firmware: Option<&Path>,
    base_fd: i32,
    windows: Option<(WindowsPhase, uuid::Uuid)>,
) -> io::Result<Vec<String>> {
    validate(spec, directory)?;
    let (mut machine, mut qemu_cpu) = match (spec.architecture, software) {
        (Architecture::X86_64, true) => ("q35", "max"),
        (Architecture::Aarch64, true) => ("virt", "max"),
        (Architecture::X86_64, false) => ("q35", "host"),
        (Architecture::Aarch64, false) => ("virt", "host"),
    };
    if let Boot::Windows(request) = &spec.boot {
        machine = super::windows::machine(request);
        qemu_cpu = super::windows::CPU;
    }
    let disk_index = if windows.is_some_and(|(phase, _)| phase == WindowsPhase::Install) {
        1
    } else {
        0
    };
    let mut arguments = vec![
        "-nodefaults".into(),
        "-no-user-config".into(),
        "-display".into(),
        "none".into(),
        "-monitor".into(),
        "none".into(),
        "-S".into(),
        "-accel".into(),
        if software && !spec.boot.is_windows() {
            "tcg"
        } else {
            "kvm"
        }
        .into(),
        "-machine".into(),
        machine.into(),
        "-cpu".into(),
        qemu_cpu.into(),
        "-smp".into(),
        spec.vcpus.to_string(),
        "-m".into(),
        spec.memory_mib.to_string(),
        "-qmp".into(),
        format!(
            "unix:{},server=on,wait=off",
            clean_path(&directory.join(QMP_SOCKET))?
        ),
        "-add-fd".into(),
        format!("fd={base_fd},set=1"),
        "-blockdev".into(),
        json!({
            "driver": "raw", "node-name": "base", "read-only": true,
            "file": { "driver": "file", "filename": "/dev/fdset/1", "read-only": true }
        })
        .to_string(),
        "-blockdev".into(),
        json!({
            "driver": "qcow2", "node-name": "boot", "backing": "base",
            "file": { "driver": "file", "filename": clean_path(&directory.join(OVERLAY))? }
        })
        .to_string(),
        "-device".into(),
        if spec.boot.is_windows() {
            format!("ide-hd,bus=ide.0,drive=boot,bootindex={disk_index}")
        } else {
            "virtio-blk-pci,drive=boot,bootindex=0".into()
        },
    ];
    if spec.serial_log {
        arguments.extend([
            "-chardev".into(),
            "stdio,id=serial,signal=off".into(),
            "-serial".into(),
            "chardev:serial".into(),
        ]);
    }
    if spec.agent_channel {
        arguments.extend([
            "-chardev".into(),
            format!(
                "socket,id=agent,path={},server=on,wait=off",
                clean_path(&directory.join(super::AGENT_SOCKET))?
            ),
            "-device".into(),
            "virtio-serial-pci".into(),
            "-device".into(),
            format!("virtserialport,chardev=agent,name={AGENT_CHANNEL}"),
        ]);
    }
    arguments.extend(["-nic".into(), "none".into()]);
    if let Network::NamedAttachment(name) = &spec.network {
        arguments.extend([
            "-netdev".into(),
            format!("tap,id=link,ifname={name},script=no,downscript=no"),
            "-device".into(),
            if spec.boot.is_windows() {
                "e1000e,netdev=link"
            } else {
                "virtio-net-pci,netdev=link"
            }
            .into(),
        ]);
    }
    match &spec.boot {
        Boot::Kernel {
            kernel,
            initrd,
            command_line,
        } => {
            arguments.extend(["-kernel".into(), clean_path(kernel)?.into()]);
            if let Some(initrd) = initrd {
                arguments.extend(["-initrd".into(), clean_path(initrd)?.into()]);
            }
            if !command_line.is_empty() {
                arguments.extend(["-append".into(), command_line.clone()]);
            }
        }
        Boot::Efi => {
            let code = firmware.ok_or(io::ErrorKind::InvalidInput)?;
            arguments.extend([
                "-drive".into(),
                format!(
                    "if=pflash,unit=0,format=raw,readonly=on,file={}",
                    clean_path(code)?
                ),
                "-drive".into(),
                format!(
                    "if=pflash,unit=1,format=raw,file={}",
                    clean_path(&directory.join(FIRMWARE_VARS))?
                ),
            ]);
        }
        Boot::Windows(request) => {
            let (phase, id) = windows.ok_or(io::ErrorKind::InvalidInput)?;
            super::windows::extend_qemu_args(&mut arguments, request, directory, phase, id)?;
        }
        Boot::MacOs | Boot::MacOsRestore { .. } => return Err(io::ErrorKind::Unsupported.into()),
    }
    Ok(arguments)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BootDisk;

    fn spec() -> VmSpec {
        VmSpec {
            architecture: Architecture::X86_64,
            vcpus: 2,
            memory_mib: 512,
            disk: BootDisk {
                base: "/images/linux.raw".into(),
                sha256: [0; 32],
            },
            boot: Boot::Kernel {
                kernel: "/images/vmlinuz".into(),
                initrd: Some("/images/initrd".into()),
                command_line: "console=ttyS0 root=/dev/vda".into(),
            },
            network: Network::NamedAttachment("tap-42".into()),
            serial_log: true,
            agent_channel: true,
            additional_devices: Vec::new(),
        }
    }

    #[test]
    fn rejects_isolated_network_and_unimplemented_devices() {
        let mut request = spec();
        request.network = Network::Isolated;
        assert!(validate(&request, Path::new("/instance")).is_err());
        request.network = Network::NamedAttachment("isolated".into());
        assert!(validate(&request, Path::new("/instance")).is_err());
        request.network = Network::None;
        request
            .additional_devices
            .push(crate::AdditionalDevice::UsbController);
        assert!(validate(&request, Path::new("/instance")).is_err());
    }

    #[test]
    fn kernel_kvm_arguments() {
        let spec = spec();
        let actual = build(&spec, Path::new("/private/vm"), false, None, 3, None).unwrap();
        assert_eq!(actual.join("\n") + "\n", include_str!("kernel-kvm.txt"));
    }

    #[test]
    fn firmware_tcg_arguments() {
        let mut spec = spec();
        spec.architecture = Architecture::Aarch64;
        spec.boot = Boot::Efi;
        spec.network = Network::None;
        let actual = build(
            &spec,
            Path::new("/private/vm"),
            true,
            Some(Path::new("/images/uefi.fd")),
            3,
            None,
        )
        .unwrap();
        assert_eq!(actual.join("\n") + "\n", include_str!("firmware-tcg.txt"));
    }

    #[test]
    fn rejects_options_and_artifact_collisions() {
        let mut invalid = spec();
        invalid.network = Network::NamedAttachment("tap0,script=/bad".into());
        assert!(build(&invalid, Path::new("/private/vm"), false, None, 3, None).is_err());
        let mut invalid = spec();
        invalid.disk.base = "/private/vm/boot.qcow2".into();
        assert!(build(&invalid, Path::new("/private/vm"), false, None, 3, None).is_err());
    }
}
