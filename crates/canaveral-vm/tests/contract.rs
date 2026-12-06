use canaveral_vm::{
    ContinuousInstant, DriverError, ErrorCode, InstanceHandle, Observation, Prepared, Probe,
    RunRef, StopOutcome, VmSpec, VmState,
};
use serde::{de::DeserializeOwned, Serialize};
use serde_json::{json, Value};

fn roundtrip<T: DeserializeOwned + Serialize>(golden: &Value, key: &str) {
    let value = golden.get(key).unwrap_or_else(|| panic!("missing {key}"));
    let decoded: T =
        serde_json::from_value(value.clone()).unwrap_or_else(|error| panic!("{key}: {error}"));
    assert_eq!(serde_json::to_value(decoded).unwrap(), *value, "{key}");
}

#[test]
fn contract_v1_json() {
    let golden = serde_json::from_str(include_str!("contract-v1.json")).unwrap();
    roundtrip::<Probe>(&golden, "probe");
    roundtrip::<Prepared>(&golden, "prepared");
    roundtrip::<Observation>(&golden, "observation");
    roundtrip::<VmState>(&golden, "vm_state");
    roundtrip::<StopOutcome>(&golden, "stop_outcome");
    roundtrip::<DriverError>(&golden, "driver_error");
    roundtrip::<ErrorCode>(&golden, "error_code");
    roundtrip::<ContinuousInstant>(&golden, "continuous_instant");
    roundtrip::<RunRef>(&golden, "run_ref");
    roundtrip::<InstanceHandle>(&golden, "instance_handle");
    roundtrip::<VmSpec>(&golden, "vm_spec");
}

#[test]
fn future_wire_values_stay_unknown() {
    assert_eq!(
        serde_json::from_value::<DriverError>(json!({"OutcomeUnknown": "future_error"})).unwrap(),
        DriverError::OutcomeUnknown(ErrorCode::Unknown)
    );
    assert_eq!(
        serde_json::from_value::<Observation>(json!({"state": "future_state", "generation": null}))
            .unwrap(),
        Observation::new(VmState::Unknown, None)
    );
    assert_eq!(
        serde_json::from_value::<StopOutcome>(json!("future_stop_outcome")).unwrap(),
        StopOutcome::Unknown
    );
}

#[test]
fn apple_protocol_v1_frames() {
    verify_apple_protocol(include_str!("apple-protocol-v1.json"), false);
}

#[test]
fn apple_protocol_v2_frames() {
    verify_apple_protocol(include_str!("apple-protocol-v2.json"), true);
}

fn verify_apple_protocol(fixture: &str, install: bool) {
    use canaveral_vm::apple_protocol::{self, Frame, Message, Reply, Request, MAX_FRAME};
    let cases: Value = serde_json::from_str(fixture).unwrap();
    fn verify<T: Message + Serialize>(
        cases: &Value,
        kinds: &[&str],
        kind: impl Fn(&T) -> &'static str,
    ) {
        let mut missing: std::collections::BTreeSet<_> = kinds.iter().copied().collect();
        for case in cases.as_array().unwrap() {
            let frame: Frame<T> = serde_json::from_value(case.clone()).unwrap();
            let tag = kind(&frame.message);
            assert_eq!(case["message"]["kind"], tag);
            assert!(
                missing.remove(tag),
                "duplicate or unexpected fixture: {tag}"
            );
            let mut wire = Vec::new();
            apple_protocol::write(&mut wire, &frame).unwrap();
            assert_eq!(
                u32::from_be_bytes(wire[..4].try_into().unwrap()) as usize,
                wire.len() - 4
            );
            let restored = apple_protocol::read::<_, T>(&wire[..]).unwrap();
            assert_eq!(serde_json::to_value(restored).unwrap(), *case);
        }
        assert!(missing.is_empty(), "missing fixtures: {missing:?}");
    }
    macro_rules! verify_variants {
        ($kind:ty, $group:literal, { $($pattern:pat => $tag:literal),+ $(,)? }) => {
            let kinds: Vec<_> = [$($tag),+].into_iter().filter(|tag| install || *tag != "install").collect();
            verify::<$kind>(&cases[$group], &kinds, |value| match value {
                $($pattern => $tag),+
            })
        }
    }
    verify_variants!(Request, "requests", {
            Request::Hello { .. } => "hello",
            Request::Attach { .. } => "attach",
            Request::Configure { .. } => "configure",
            Request::Install { .. } => "install",
            Request::Arm { .. } => "arm",
            Request::Start { .. } => "start",
            Request::Pause { .. } => "pause",
            Request::Resume { .. } => "resume",
            Request::Stop { .. } => "stop",
            Request::Observe { .. } => "observe",
            Request::Unknown => "unknown",
    });
    verify_variants!(Reply, "replies", {
            Reply::Hello { .. } => "hello",
            Reply::Ack => "ack",
            Reply::Observed(_) => "observed",
            Reply::Stopped { .. } => "stopped",
            Reply::Error(_) => "error",
            Reply::Unknown => "unknown",
    });
    let unknown = json!({"id":22,"message":{"kind":"future","body":{"proof":"stopped"}}});
    assert_eq!(
        serde_json::from_value::<Frame<Request>>(unknown.clone())
            .unwrap()
            .message,
        Request::Unknown
    );
    assert_eq!(
        serde_json::from_value::<Frame<Reply>>(unknown)
            .unwrap()
            .message,
        Reply::Unknown
    );
    let oversize = ((MAX_FRAME + 1) as u32).to_be_bytes();
    assert!(apple_protocol::read::<_, Request>(&oversize[..]).is_err());
}

#[test]
fn complete_wire_vocabulary_roundtrips() {
    fn check<T: DeserializeOwned + Serialize>(golden: &Value, key: &str) {
        for value in golden[key].as_array().unwrap() {
            let item: T = serde_json::from_value(value.clone()).unwrap();
            assert_eq!(
                serde_json::to_value(item).unwrap(),
                *value,
                "{key}: {value}"
            );
        }
    }

    let golden = serde_json::from_str(include_str!("contract-v1.json")).unwrap();
    check::<VmState>(&golden, "vm_states");
    check::<StopOutcome>(&golden, "stop_outcomes");
    check::<canaveral_vm::WindowsPhase>(&golden, "windows_phases");
    check::<ErrorCode>(&golden, "error_codes");
}

#[test]
fn macos_restore_spec_roundtrips_with_legacy_boot_and_refuses_linux_routing() {
    use canaveral_vm::{firecracker, Boot, DriverError, ErrorCode, VmSpec};
    let fixture: Value = serde_json::from_str(include_str!("macos-restore-spec.json")).unwrap();
    let spec: VmSpec = serde_json::from_value(fixture.clone()).unwrap();
    let Boot::MacOsRestore { restore } = &spec.boot else {
        panic!("restore boot variant missing")
    };
    assert_eq!(restore.path, std::path::Path::new("/fixture/operator.ipsw"));
    assert_eq!(restore.sha256, [42; 32]);
    assert_eq!(serde_json::to_value(&spec).unwrap(), fixture);
    assert_eq!(
        firecracker::select_engine(&spec, firecracker::SandboxBoundary::HostCredentials),
        Err(DriverError::Refused(ErrorCode::WrongGuestOs))
    );
    assert_eq!(
        restore.staging_policy,
        canaveral_vm::MacOsRestoreStaging::CopyFallback
    );
    let mut clone_only = fixture.clone();
    clone_only["boot"]["MacOsRestore"]["restore"]["staging_policy"] = json!("clone-only");
    let explicit: VmSpec = serde_json::from_value(clone_only.clone()).unwrap();
    let Boot::MacOsRestore { restore } = &explicit.boot else {
        panic!("restore boot variant missing")
    };
    assert_eq!(
        restore.staging_policy,
        canaveral_vm::MacOsRestoreStaging::CloneOnly
    );
    assert_eq!(serde_json::to_value(explicit).unwrap(), clone_only);
    let mut legacy = fixture;
    legacy["boot"] = json!("MacOs");
    let restored: VmSpec = serde_json::from_value(legacy.clone()).unwrap();
    assert_eq!(restored.boot, Boot::MacOs);
    assert_eq!(serde_json::to_value(restored).unwrap(), legacy);
    legacy["boot"] =
        json!({"MacOsRestore":{"restore":{"path":"/fixture/operator.ipsw","sha256":[42]}}});
    assert!(serde_json::from_value::<VmSpec>(legacy).is_err());
}

#[test]
fn windows_spec_roundtrips_and_rejects_unsupported_inputs() {
    use canaveral_vm::{Architecture, Boot, DriverError, ErrorCode, Network, VmSpec, WindowsPhase};
    let fixture: Value = serde_json::from_str(include_str!("windows-boot-spec.json")).unwrap();
    let spec: VmSpec = serde_json::from_value(fixture.clone()).unwrap();
    assert_eq!(spec.validate_windows(), Ok(()));
    assert_eq!(serde_json::to_value(&spec).unwrap(), fixture);
    let mut defaults = fixture.clone();
    defaults["boot"]["Windows"]["firmware"]
        .as_object_mut()
        .unwrap()
        .remove("secure_boot");
    let defaults: VmSpec = serde_json::from_value(defaults).unwrap();
    let Boot::Windows(boot) = defaults.boot else {
        panic!("Windows boot expected")
    };
    assert!(boot.firmware.secure_boot);
    assert_eq!(
        serde_json::to_value(WindowsPhase::Install).unwrap(),
        json!("install")
    );
    assert_eq!(
        serde_json::from_value::<WindowsPhase>(json!("run")).unwrap(),
        WindowsPhase::Run
    );

    let mut invalid = spec.clone();
    invalid.architecture = Architecture::Aarch64;
    assert_eq!(
        invalid.validate_windows(),
        Err(DriverError::Refused(ErrorCode::WrongGuestOs))
    );
    for changed in [
        VmSpec {
            vcpus: 1,
            ..spec.clone()
        },
        VmSpec {
            memory_mib: 4095,
            ..spec.clone()
        },
        VmSpec {
            agent_channel: true,
            ..spec.clone()
        },
        VmSpec {
            serial_log: true,
            ..spec.clone()
        },
        VmSpec {
            network: Network::Isolated,
            ..spec.clone()
        },
        VmSpec {
            additional_devices: vec![canaveral_vm::AdditionalDevice::UsbController],
            ..spec.clone()
        },
    ] {
        assert_eq!(
            changed.validate_windows(),
            Err(DriverError::Refused(ErrorCode::UnsupportedOrInvalidVmSpec))
        );
    }
    assert_eq!(
        canaveral_vm::firecracker::select_engine(
            &spec,
            canaveral_vm::firecracker::SandboxBoundary::HostCredentials
        ),
        Err(DriverError::Refused(ErrorCode::WrongGuestOs))
    );
}
