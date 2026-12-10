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
    check::<ErrorCode>(&golden, "error_codes");
}
