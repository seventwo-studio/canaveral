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
            Reply::Attached { .. } => "attached",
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
fn apple_fifo_frames_fit_pipe_buf_and_larger_frames_are_refused() {
    use canaveral_vm::apple_protocol::{
        self, Frame, Reply, Request, FIFO_FRAME_LIMIT, LEGACY_VERSION, VERSION,
    };
    use canaveral_vm::SupervisorToken;
    use std::time::Duration;
    use uuid::Uuid;

    // PIPE_BUF on macOS: the largest write a FIFO performs atomically.
    assert_eq!(FIFO_FRAME_LIMIT, 512);
    let golden: Value = serde_json::from_str(include_str!("contract-v1.json")).unwrap();
    let longest = |key: &str| {
        golden[key]
            .as_array()
            .unwrap()
            .iter()
            .max_by_key(|value| value.as_str().unwrap().len())
            .unwrap()
            .clone()
    };
    let code: ErrorCode = serde_json::from_value(longest("error_codes")).unwrap();
    let state: VmState = serde_json::from_value(longest("vm_states")).unwrap();
    let outcome: StopOutcome = serde_json::from_value(longest("stop_outcomes")).unwrap();
    let run = RunRef {
        instance: InstanceHandle::issue(Uuid::max(), Uuid::max()),
        generation: Uuid::max(),
    };
    // Every message the driver and helper exchange over the FIFOs, with the
    // widest field values and a protected run's owner token, fits in one
    // atomic write.
    let owner: SupervisorToken = serde_json::from_value(json!([Uuid::max(), Uuid::max()])).unwrap();
    let requests = [
        Request::Hello {
            versions: vec![VERSION, LEGACY_VERSION],
        },
        Request::Attach {
            run: run.clone(),
            ticket: Uuid::max(),
            parent_pid: u32::MAX,
        },
        Request::Arm {
            run: run.clone(),
            instant: ContinuousInstant::from_elapsed(Duration::MAX),
            epoch: u64::MAX,
        },
        Request::Start { run: run.clone() },
        Request::Pause { run: run.clone() },
        Request::Resume { run: run.clone() },
        Request::Stop { run: run.clone() },
        Request::Observe { run: run.clone() },
    ];
    for message in requests {
        let mut wire = Vec::new();
        let frame = Frame {
            id: u64::MAX,
            session: Some(Uuid::max()),
            owner: Some(owner),
            message,
        };
        apple_protocol::write_limited(&mut wire, &frame, FIFO_FRAME_LIMIT).unwrap();
        assert!(wire.len() <= FIFO_FRAME_LIMIT, "{} bytes", wire.len());
        let read: Frame<Request> =
            apple_protocol::read_limited(&wire[..], FIFO_FRAME_LIMIT).unwrap();
        assert_eq!(read, frame);
    }
    let replies = [
        Reply::Hello { version: VERSION },
        Reply::Ack,
        Reply::Attached {
            session: Uuid::max(),
        },
        Reply::Observed(Observation::new(state, Some(Uuid::max()))),
        Reply::Stopped {
            generation: Uuid::max(),
            outcome,
        },
        Reply::Error(DriverError::OutcomeUnknown(code)),
    ];
    for message in replies {
        let mut wire = Vec::new();
        let frame = Frame {
            id: u64::MAX,
            session: Some(Uuid::max()),
            owner: None,
            message,
        };
        apple_protocol::write_limited(&mut wire, &frame, FIFO_FRAME_LIMIT).unwrap();
        assert!(wire.len() <= FIFO_FRAME_LIMIT, "{} bytes", wire.len());
    }

    // Writing: exactly the limit passes in one write; one byte more is refused
    // before anything is written.
    let padded = |length: usize| {
        let empty = Frame {
            id: 0,
            session: None,
            owner: None,
            message: Value::String(String::new()),
        };
        let base = serde_json::to_vec(&empty).unwrap().len();
        Frame {
            message: Value::String("x".repeat(length - 4 - base)),
            ..empty
        }
    };
    let mut wire = Vec::new();
    apple_protocol::write_limited(&mut wire, &padded(FIFO_FRAME_LIMIT), FIFO_FRAME_LIMIT).unwrap();
    assert_eq!(wire.len(), FIFO_FRAME_LIMIT);
    let mut wire = Vec::new();
    let refused =
        apple_protocol::write_limited(&mut wire, &padded(FIFO_FRAME_LIMIT + 1), FIFO_FRAME_LIMIT);
    assert_eq!(refused.unwrap_err().kind(), std::io::ErrorKind::InvalidData);
    assert!(wire.is_empty());

    // Reading: a body that fills the limit is accepted; a longer announced
    // body is refused from its length prefix.
    let body = |length: usize| {
        let mut body = serde_json::to_vec(&Frame {
            id: 1,
            session: None,
            owner: None,
            message: Request::Start { run: run.clone() },
        })
        .unwrap();
        body.resize(length, b' ');
        let mut wire = (length as u32).to_be_bytes().to_vec();
        wire.extend(body);
        wire
    };
    let full = body(FIFO_FRAME_LIMIT - 4);
    assert_eq!(full.len(), FIFO_FRAME_LIMIT);
    apple_protocol::read_limited::<_, Request>(&full[..], FIFO_FRAME_LIMIT).unwrap();
    let over = body(FIFO_FRAME_LIMIT - 3);
    assert_eq!(
        apple_protocol::read_limited::<_, Request>(&over[..], FIFO_FRAME_LIMIT)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidData
    );
    // The standard I/O channel keeps the larger cap for configure.
    apple_protocol::read::<_, Request>(&over[..]).unwrap();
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
