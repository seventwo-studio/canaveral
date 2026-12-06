use super::{AGENT_CHANNEL, FIRMWARE_VARS, OVERLAY, QMP_SOCKET};
use crate::{Architecture, Boot, Network, VmSpec};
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
    clean_path(directory)?;
    for path in [&spec.disk.base, &spec.serial_log, &spec.agent_socket] {
        clean_path(path)?;
    }
    if spec.serial_log.parent() != Some(directory)
        || spec.agent_socket.parent() != Some(directory)
        || spec.serial_log == spec.agent_socket
        || spec.disk.base.starts_with(directory)
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    for path in [&spec.serial_log, &spec.agent_socket] {
        match path.file_name().and_then(|name| name.to_str()) {
            Some(name) if !super::RESERVED_NAMES.contains(&name) => {}
            _ => return Err(io::ErrorKind::InvalidInput.into()),
        }
    }
    for path in [
        spec.agent_socket.clone(),
        directory.join(QMP_SOCKET),
        directory.join(super::WATCH_SOCKET),
    ] {
        rustix::net::SocketAddrUnix::new(path)?;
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
        Boot::Firmware {
            code,
            variables_template,
        } => {
            clean_path(code)?;
            clean_path(variables_template)?;
        }
    }
    Ok(())
}

pub(super) fn build(spec: &VmSpec, directory: &Path, software: bool) -> io::Result<Vec<String>> {
    validate(spec, directory)?;
    let (machine, qemu_cpu) = match (spec.architecture, software) {
        (Architecture::X86_64, true) => ("q35", "max"),
        (Architecture::Aarch64, true) => ("virt", "max"),
        (Architecture::X86_64, false) => ("q35", "host"),
        (Architecture::Aarch64, false) => ("virt", "host"),
    };
    let mut arguments = vec![
        "-nodefaults".into(), "-no-user-config".into(), "-display".into(), "none".into(),
        "-monitor".into(), "none".into(), "-S".into(), "-accel".into(),
        if software { "tcg" } else { "kvm" }.into(),
        "-machine".into(), machine.into(), "-cpu".into(), qemu_cpu.into(),
        "-smp".into(), spec.vcpus.to_string(), "-m".into(), spec.memory_mib.to_string(),
        "-qmp".into(),
        format!("unix:{},server=on,wait=off", clean_path(&directory.join(QMP_SOCKET))?),
        "-blockdev".into(),
        json!({
            "driver": "raw", "node-name": "base", "read-only": true,
            "file": { "driver": "file", "filename": clean_path(&spec.disk.base)?, "read-only": true }
        }).to_string(),
        "-blockdev".into(),
        json!({
            "driver": "qcow2", "node-name": "boot", "backing": "base",
            "file": { "driver": "file", "filename": clean_path(&directory.join(OVERLAY))? }
        }).to_string(),
        "-device".into(), "virtio-blk-pci,drive=boot,bootindex=0".into(),
        "-chardev".into(),
        format!("file,id=serial,path={},append=on", clean_path(&spec.serial_log)?),
        "-serial".into(), "chardev:serial".into(),
        "-chardev".into(),
        format!("socket,id=agent,path={},server=on,wait=off", clean_path(&spec.agent_socket)?),
        "-device".into(), "virtio-serial-pci".into(),
        "-device".into(), format!("virtserialport,chardev=agent,name={AGENT_CHANNEL}"),
        "-nic".into(), "none".into(),
    ];
    if let Network::NamedAttachment(name) = &spec.network {
        arguments.extend([
            "-netdev".into(),
            format!("tap,id=link,ifname={name},script=no,downscript=no"),
            "-device".into(),
            "virtio-net-pci,netdev=link".into(),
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
        Boot::Firmware { code, .. } => {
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
            serial_log: "/private/vm/serial.log".into(),
            agent_socket: "/private/vm/agent.sock".into(),
        }
    }

    #[test]
    fn kernel_kvm_arguments() {
        let spec = spec();
        let actual = build(&spec, Path::new("/private/vm"), false).unwrap();
        assert_eq!(actual.join("\n") + "\n", include_str!("kernel-kvm.txt"));
    }

    #[test]
    fn firmware_tcg_arguments() {
        let mut spec = spec();
        spec.architecture = Architecture::Aarch64;
        spec.boot = Boot::Firmware {
            code: "/images/uefi.fd".into(),
            variables_template: "/images/vars.fd".into(),
        };
        spec.network = Network::None;
        let actual = build(&spec, Path::new("/private/vm"), true).unwrap();
        assert_eq!(actual.join("\n") + "\n", include_str!("firmware-tcg.txt"));
    }

    #[test]
    fn rejects_options_and_artifact_collisions() {
        let mut invalid = spec();
        invalid.network = Network::NamedAttachment("tap0,script=/bad".into());
        assert!(build(&invalid, Path::new("/private/vm"), false).is_err());
        let mut invalid = spec();
        invalid.serial_log = "/private/vm/run.json".into();
        assert!(build(&invalid, Path::new("/private/vm"), false).is_err());
        let mut invalid = spec();
        invalid.agent_socket = "/private/vm/../other/agent.sock".into();
        assert!(build(&invalid, Path::new("/private/vm"), false).is_err());
    }
}
