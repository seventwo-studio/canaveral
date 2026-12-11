//! Linux sandbox request selection, engine pins and Firecracker configuration.
use crate::{Architecture, Boot, DriverError, ErrorCode, Network, Result, VmSpec};
#[cfg(any(test, target_os = "linux"))]
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io;

pub use crate::engine_store::verify_digest as verify_engine;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{Config, FirecrackerDriver};

/// Phase 4 can resolve an image reference into this digest-checked local input.
pub type LocalImage = crate::BootDisk;
pub const AGENT_PORT: u32 = 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SandboxEngine {
    Firecracker,
    Qemu,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SandboxBoundary {
    JailedMicroVm,
    HostCredentials,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SandboxSelection {
    engine: SandboxEngine,
    boundary: SandboxBoundary,
}

impl SandboxSelection {
    pub fn engine(self) -> SandboxEngine {
        self.engine
    }

    pub fn boundary(self) -> SandboxBoundary {
        self.boundary
    }
}

const LEGACY_ISOLATED_ATTACHMENT: &str = "isolated";

pub(crate) fn reject_legacy_isolated_attachment(spec: &VmSpec) -> Result<()> {
    if matches!(&spec.network, Network::NamedAttachment(name) if name == LEGACY_ISOLATED_ATTACHMENT)
    {
        return Err(DriverError::Refused(ErrorCode::LegacyIsolatedAttachment));
    }
    Ok(())
}

/// Route a sandbox with the specified minimum isolation. Only an explicit
/// `HostCredentials` acceptance permits selection of the QEMU sandbox route.
pub fn select_engine(spec: &VmSpec, accepted: SandboxBoundary) -> Result<SandboxSelection> {
    if spec.boot.is_macos() || spec.boot.is_windows() {
        return Err(DriverError::Refused(ErrorCode::WrongGuestOs));
    }
    reject_legacy_isolated_attachment(spec)?;
    if spec.additional_devices.is_empty()
        && matches!(spec.boot, Boot::Kernel { .. })
        && matches!(spec.network, Network::None | Network::Isolated)
    {
        Ok(SandboxSelection {
            engine: SandboxEngine::Firecracker,
            boundary: SandboxBoundary::JailedMicroVm,
        })
    } else if accepted == SandboxBoundary::HostCredentials {
        Ok(SandboxSelection {
            engine: SandboxEngine::Qemu,
            boundary: SandboxBoundary::HostCredentials,
        })
    } else {
        Err(DriverError::Refused(
            ErrorCode::SandboxHostCredentialsNotAccepted,
        ))
    }
}

#[derive(Clone, Copy)]
pub struct EnginePin {
    pub version: &'static str,
    pub archive: &'static str,
    pub archive_sha256: &'static str,
    pub firecracker_sha256: &'static str,
    pub jailer_sha256: &'static str,
}

pub const fn engine_pin(architecture: Architecture) -> EnginePin {
    let (archive, archive_sha256, firecracker_sha256, jailer_sha256) = match architecture {
        Architecture::X86_64 => (
            "https://github.com/firecracker-microvm/firecracker/releases/download/v1.18.0/firecracker-v1.18.0-x86_64.tgz",
            "1ac8eec866dd5eea14efecf6323e22b23eea24054545338a5b34bc5bca6623cd",
            "b33f46cd6d88834cf6a4f8d184f08f219809c636236bffd286d233a60602a2ba",
            "ddadbaa15b5c942271a83b7040ca7259c8ccf92a9e08d44cce0b86fa407ba460",
        ),
        Architecture::Aarch64 => (
            "https://github.com/firecracker-microvm/firecracker/releases/download/v1.18.0/firecracker-v1.18.0-aarch64.tgz",
            "2a6130ff0338901ff9d7fbd73ce046c6b1c6123889dc84a34d678aa53bd0c0c2",
            "6f9e08df0a0072e3e7086c51ff434c034d705845e349175a01beb3f9cc025ce3",
            "7ea8f46abdc6f1d1a0b58ce89ce6ca38be8a292a43d7e61cf88275318263c540",
        ),
    };
    EnginePin {
        version: "v1.18.0",
        archive,
        archive_sha256,
        firecracker_sha256,
        jailer_sha256,
    }
}

pub(crate) const TAP: &str = "sandbox0";

#[cfg(any(test, target_os = "linux"))]
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct Runtime {
    pub(crate) engine_directory: std::path::PathBuf,
    pub(crate) uid: u32,
    pub(crate) gid: u32,
}

/// Request bodies use only paths relative to the jail. No MMDS, balloon,
/// snapshot or additional drive configuration is rendered.
pub fn render_config(spec: &VmSpec) -> io::Result<Value> {
    let Boot::Kernel {
        initrd,
        command_line,
        ..
    } = &spec.boot
    else {
        return Err(io::ErrorKind::InvalidInput.into());
    };
    if select_engine(spec, SandboxBoundary::JailedMicroVm).is_err()
        || spec.vcpus == 0
        || spec.memory_mib == 0
    {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut boot = json!({"kernel_image_path": "/kernel", "boot_args": command_line});
    if initrd.is_some() {
        boot["initrd_path"] = "/initrd".into();
    }
    let mut config = json!({
        "boot-source": boot,
        "machine-config": {"vcpu_count": spec.vcpus, "mem_size_mib": spec.memory_mib},
        "drives": [{"drive_id": "root", "path_on_host": "/disk", "is_root_device": true, "is_read_only": false}],
        "network-interfaces": [],
    });
    if spec.network != Network::None {
        config["network-interfaces"] = json!([{"iface_id": "isolated", "host_dev_name": TAP}]);
    }
    if spec.agent_channel {
        config["vsock"] = json!({"guest_cid": 3, "uds_path": "/vsock"});
    }
    Ok::<Value, _>(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn spec() -> VmSpec {
        VmSpec {
            architecture: Architecture::X86_64,
            vcpus: 2,
            memory_mib: 256,
            disk: LocalImage {
                base: PathBuf::from("/images/root"),
                sha256: [0; 32],
            },
            boot: Boot::Kernel {
                kernel: "/images/kernel".into(),
                initrd: None,
                command_line: "quiet".into(),
            },
            network: Network::None,
            serial_log: false,
            agent_channel: true,
            additional_devices: Vec::new(),
        }
    }

    #[test]
    fn selection_and_device_rendering_are_explicit() {
        let mut request = spec();
        use SandboxBoundary::{HostCredentials, JailedMicroVm};
        assert_eq!(
            select_engine(&request, JailedMicroVm).unwrap().engine(),
            SandboxEngine::Firecracker
        );
        request
            .additional_devices
            .push(crate::AdditionalDevice::UsbController);
        assert_eq!(
            select_engine(&request, JailedMicroVm),
            Err(DriverError::Refused(
                ErrorCode::SandboxHostCredentialsNotAccepted
            ))
        );
        let accepted = select_engine(&request, HostCredentials).unwrap();
        assert_eq!(accepted.engine(), SandboxEngine::Qemu);
        assert_eq!(accepted.boundary(), HostCredentials);
        assert!(render_config(&request).is_err());
        request.additional_devices.clear();
        let config = render_config(&request).unwrap();
        assert_eq!(config["network-interfaces"], json!([]));
        assert_eq!(config["drives"][0]["path_on_host"], "/disk");
        assert_eq!(config["drives"][0]["is_read_only"], false);
        assert_eq!(config["vsock"]["guest_cid"], 3);
        assert_eq!(config["vsock"]["uds_path"], "/vsock");
        assert_eq!(
            config["machine-config"],
            json!({"vcpu_count": 2, "mem_size_mib": 256})
        );
        request.network = Network::Isolated;
        let config = render_config(&request).unwrap();
        assert_eq!(config["network-interfaces"][0]["host_dev_name"], TAP);
        request.network = Network::NamedAttachment("routed".into());
        assert_eq!(
            select_engine(&request, HostCredentials).unwrap().engine(),
            SandboxEngine::Qemu
        );
        assert!(render_config(&request).is_err());
        request.network = Network::None;
        request.boot = Boot::Efi;
        assert_eq!(
            select_engine(&request, HostCredentials).unwrap().engine(),
            SandboxEngine::Qemu
        );
        assert!(render_config(&request).is_err());
        request.boot = Boot::Kernel {
            kernel: "/arbitrary/name".into(),
            initrd: Some("/arbitrary/initrd".into()),
            command_line: "quiet".into(),
        };
        request.agent_channel = false;
        request.memory_mib = 64;
        let config = render_config(&request).unwrap();
        assert_eq!(config["boot-source"]["kernel_image_path"], "/kernel");
        assert_eq!(config["boot-source"]["initrd_path"], "/initrd");
        assert!(config.get("vsock").is_none());
        assert_eq!(config["machine-config"]["mem_size_mib"], 64);
        request.vcpus = 0;
        assert!(render_config(&request).is_err());
        request.vcpus = 1;
        request.memory_mib = 0;
        assert!(render_config(&request).is_err());
    }

    #[test]
    fn legacy_isolated_attachment_cannot_be_routed() {
        let mut request = spec();
        request.network = serde_json::from_str(r#"{"NamedAttachment":"isolated"}"#).unwrap();
        for boundary in [
            SandboxBoundary::JailedMicroVm,
            SandboxBoundary::HostCredentials,
        ] {
            assert_eq!(
                select_engine(&request, boundary),
                Err(DriverError::Refused(ErrorCode::LegacyIsolatedAttachment))
            );
        }
        assert!(render_config(&request).is_err());
    }

    #[test]
    fn release_pins_and_digest_refusal() {
        let digest = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        verify_engine(&b""[..], digest).unwrap();
        assert!(verify_engine(&b"modified"[..], digest).is_err());
        let expected = [
            (
                Architecture::X86_64,
                "x86_64",
                "1ac8eec866dd5eea14efecf6323e22b23eea24054545338a5b34bc5bca6623cd",
                "b33f46cd6d88834cf6a4f8d184f08f219809c636236bffd286d233a60602a2ba",
                "ddadbaa15b5c942271a83b7040ca7259c8ccf92a9e08d44cce0b86fa407ba460",
            ),
            (
                Architecture::Aarch64,
                "aarch64",
                "2a6130ff0338901ff9d7fbd73ce046c6b1c6123889dc84a34d678aa53bd0c0c2",
                "6f9e08df0a0072e3e7086c51ff434c034d705845e349175a01beb3f9cc025ce3",
                "7ea8f46abdc6f1d1a0b58ce89ce6ca38be8a292a43d7e61cf88275318263c540",
            ),
        ];
        for (arch, label, archive, firecracker, jailer) in expected {
            let pin = engine_pin(arch);
            assert!(pin.archive.ends_with(&format!(
                "/{}/firecracker-{}-{label}.tgz",
                pin.version, pin.version
            )));
            assert_eq!(pin.archive_sha256, archive, "{label} archive");
            assert_eq!(pin.firecracker_sha256, firecracker, "{label} firecracker");
            assert_eq!(pin.jailer_sha256, jailer, "{label} jailer");
        }
    }
}
