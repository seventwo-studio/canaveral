use canaveral_capability::*;
use serde_json::{json, Value};

#[test]
fn operation_and_error_goldens() {
    let golden: Value = serde_json::from_str(include_str!("fixtures/contract-v1.json")).unwrap();
    let ops: Vec<Operation> = serde_json::from_value(golden["operations"].clone()).unwrap();
    assert_eq!(ops, Operation::ALL);
    assert_eq!(serde_json::to_value(&ops).unwrap(), golden["operations"]);
    let mut capabilities: Vec<Capability> = Vec::new();
    for op in ops {
        let capability = op.capability();
        if !capabilities.contains(&capability) {
            capabilities.push(capability);
        }
    }
    assert_eq!(
        serde_json::to_value(capabilities).unwrap(),
        golden["capabilities"]
    );
    let errors = [
        Error::CapabilityUnsupported,
        Error::InvalidRequest,
        Error::InvalidPath,
        Error::NotFound,
        Error::PermissionDenied,
        Error::Conflict,
        Error::LimitExceeded,
        Error::IntegrityMismatch,
        Error::CursorExpired,
        Error::Cancelled,
        Error::DeadlineExceeded,
        Error::Io,
        Error::Unknown,
    ];
    assert_eq!(serde_json::to_value(errors).unwrap(), golden["errors"]);
    assert_eq!(
        serde_json::from_value::<Vec<Error>>(golden["errors"].clone()).unwrap(),
        errors
    );

    let examples: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/requests-v1.json")).unwrap();
    assert_eq!(examples.len(), Operation::ALL.len());
    for (example, operation) in examples.into_iter().zip(Operation::ALL) {
        let request: Request = serde_json::from_value(example.clone()).unwrap();
        assert_eq!(request.operation, *operation);
        request.validate_arguments().unwrap();
        assert_eq!(serde_json::to_value(request).unwrap(), example);
    }

    let request = Request::new(
        Operation::FilesRead,
        None,
        Read {
            path: "notes.txt".into(),
            offset: 2,
            limit: 3,
        },
    )
    .unwrap();
    assert_eq!(serde_json::to_value(&request).unwrap(), golden["request"]);
    assert_eq!(
        serde_json::from_value::<Request>(golden["request"].clone()).unwrap(),
        request
    );
    let response = Reply::from_result(Ok(ByteRange {
        offset: 2,
        data: Bytes::new(b"abc".to_vec()).unwrap(),
        eof: true,
    }));
    assert_eq!(serde_json::to_value(&response).unwrap(), golden["response"]);
    assert_eq!(
        serde_json::from_value::<Reply>(golden["response"].clone()).unwrap(),
        response
    );
    assert_eq!(
        serde_json::to_value(Limits::default()).unwrap(),
        golden["limits"]
    );
}

#[test]
fn unknown_values_do_not_alias_supported_operations() {
    let request: Request = serde_json::from_value(json!({
        "version": 1, "operation": "files.rename", "arguments": {"from": "a", "to": "b"}
    }))
    .unwrap();
    assert_eq!(request.operation, Operation::Unknown);
    assert_eq!(
        serde_json::from_value::<Error>(json!("out_of_space")).unwrap(),
        Error::Unknown
    );
    assert_eq!(
        serde_json::from_value::<Capability>(json!("inspection")).unwrap(),
        Capability::Unknown
    );
    assert_eq!(
        serde_json::from_value::<ProcessState>(json!("frozen")).unwrap(),
        ProcessState::Unknown
    );
    assert!(serde_json::from_value::<Read>(
        json!({"path":"x","offset":0,"limit":1,"allow_symlinks":true})
    )
    .is_err());
    assert!(serde_json::from_value::<Request>(json!({
        "version": 1, "operation": "files.read", "arguments": {}, "privileged": true
    }))
    .is_err());
    assert_eq!(
        serde_json::from_value::<Upload>(json!({"step":"discard", "transfer": 1})).unwrap(),
        Upload::Unknown
    );
    let mut offer = Advertisement {
        managed_staging: false,
        version: 1,
        operations: vec![Operation::Unknown, Operation::FilesRead],
        limits: Limits::default(),
    };
    assert!(!offer.supports(request.operation));
    let legacy = serde_json::to_value(&offer).unwrap();
    assert!(legacy.get("managed_staging").is_none());
    assert_eq!(
        serde_json::from_value::<Advertisement>(legacy).unwrap(),
        offer
    );
    offer.managed_staging = true;
    let opted_in = serde_json::to_value(&offer).unwrap();
    assert_eq!(opted_in["managed_staging"], true);
    assert_eq!(
        serde_json::from_value::<Advertisement>(opted_in).unwrap(),
        offer
    );
}

#[test]
fn path_and_page_bounds() {
    for bad in [
        "../a",
        "a/..",
        "/a",
        "a//b",
        "a/./b",
        "a/",
        "a/\0b",
        ".canaveral-tmp/x",
    ] {
        assert_eq!(path_parts(bad, true), Err(Error::InvalidPath), "{bad:?}");
    }
    assert_eq!(path_parts_for("C:/a", true, true), Err(Error::InvalidPath));
    assert_eq!(path_parts_for("a\\b", true, true), Err(Error::InvalidPath));
    assert_eq!(path_parts_for("C:/a", true, false), Ok(vec!["C:", "a"]));
    assert_eq!(path_parts_for("a\\b", true, false), Ok(vec!["a\\b"]));
    assert_eq!(path_parts("", true), Ok(Vec::new()));
    assert_eq!(path_parts("foo/bar", false), Ok(vec!["foo", "bar"]));
    assert_eq!(
        path_parts(&"a".repeat(MAX_COMPONENT_BYTES + 1), false),
        Err(Error::InvalidPath)
    );
    assert_eq!(
        path_parts(&"a/".repeat(MAX_PATH_BYTES / 2 + 1), false),
        Err(Error::InvalidPath)
    );
    assert_eq!(
        Bytes::new(vec![0; CHUNK_BYTES + 1]),
        Err(Error::LimitExceeded)
    );
    assert!(serde_json::from_value::<Bytes>(json!("%%%")).is_err());
    let page = Page::fit(vec!["one", "two"], false, 47, 2, |entry| (*entry).into()).unwrap();
    assert_eq!(page.entries, ["one"]);
    assert_eq!(page.cursor.as_deref(), Some("one"));
    assert_eq!(
        Page::fit(vec!["one"], false, 5, 0, |entry| (*entry).into()),
        Err(Error::LimitExceeded)
    );
}

fn transfer_property(data: &[u8], stride: usize) -> bool {
    let manifest = Manifest::of(data);
    let mut verifier = Verifier::new(manifest, data.len() as u64).unwrap();
    for chunk in data.chunks(stride) {
        let offset = verifier.offset();
        let data = Bytes::new(chunk.to_vec()).unwrap();
        if verifier.chunk(offset + 1, &data) != Err(Error::InvalidRequest)
            || verifier.chunk(offset, &data).is_err()
        {
            return false;
        }
    }
    verifier.finish().is_ok() && verifier.offset() == data.len() as u64
}

#[test]
fn seeded_chunked_transfer_properties() {
    use canaveral_capability::conformance::property::{seeds, shrink, Generator};
    use std::hash::{BuildHasher, RandomState};
    let configured = std::env::var("CANAVERAL_TEST_SEED")
        .ok()
        .and_then(|value| value.parse().ok());
    for seed in seeds(configured, RandomState::new().hash_one("transfer")) {
        eprintln!("transfer property seed {seed}");
        let mut random = Generator::new(seed);
        let lengths = [
            CHUNK_BYTES - 1,
            CHUNK_BYTES,
            CHUNK_BYTES + 1,
            (1024 * 1024) + 1,
        ];
        for index in 0..28 {
            let length = lengths
                .get(index)
                .copied()
                .unwrap_or_else(|| random.sample(CHUNK_BYTES * 8));
            let stride = 1 + random.sample(CHUNK_BYTES);
            let bytes = random.bytes(length);
            if !transfer_property(&bytes, stride) {
                let (small, stride) =
                    shrink(bytes, stride, |data, step| !transfer_property(data, step));
                panic!(
                    "transfer property seed={seed}, failing length={}, stride={stride}",
                    small.len()
                );
            }
        }
    }
    let mut verifier = Verifier::new(Manifest::of(b"expected"), 8).unwrap();
    verifier
        .chunk(0, &Bytes::new(b"corrupt!".to_vec()).unwrap())
        .unwrap();
    assert_eq!(verifier.finish(), Err(Error::IntegrityMismatch));
    assert_eq!(
        Verifier::new(Manifest::of(b"too large"), 2).err(),
        Some(Error::LimitExceeded)
    );
    assert_eq!(
        Manifest {
            bytes: 0,
            sha256: "x".repeat(64)
        }
        .validate(0),
        Err(Error::InvalidRequest)
    );
}

#[test]
fn result_and_transfer_goldens() {
    let results: Value = serde_json::from_str(include_str!("fixtures/results-v1.json")).unwrap();
    assert_eq!(results.as_object().unwrap().len(), RESULT_RECORDS.len());
    for (name, validate) in RESULT_RECORDS {
        let value = results
            .get(name)
            .unwrap_or_else(|| panic!("missing result fixture {name}"));
        assert!(validate(value), "invalid result fixture {name}");
        assert_eq!(
            roundtrip_result_record(name, value).as_ref(),
            Some(value),
            "result fixture {name}"
        );
    }
    let steps: Value = serde_json::from_str(include_str!("fixtures/transfers-v1.json")).unwrap();
    fn verify<T: serde::de::DeserializeOwned + serde::Serialize>(samples: &Value, tags: &[&str]) {
        let samples = samples.as_array().unwrap();
        assert_eq!(samples.len(), tags.len());
        for (sample, tag) in samples.iter().zip(tags) {
            assert_eq!(sample["step"], *tag);
            let parsed: T = serde_json::from_value(sample.clone()).unwrap();
            assert_eq!(serde_json::to_value(parsed).unwrap(), *sample);
        }
    }
    verify::<Upload>(&steps["upload"], Upload::STEPS);
    verify::<Download>(&steps["download"], Download::STEPS);
}

#[test]
fn shrinking_keeps_an_interior_failure() {
    use canaveral_capability::conformance::property::shrink;
    let (data, stride) = shrink(vec![1, 2, 91, 4, 5], 32, |data, step| {
        data.contains(&91) && step >= 3
    });
    assert_eq!((data, stride), (vec![91], 3));
}

#[test]
fn stream_roles_and_reply_shapes_cover_all_nine_capabilities() {
    let requests: Vec<Request> =
        serde_json::from_str(include_str!("fixtures/requests-v1.json")).unwrap();
    let roles = [
        (Operation::FilesUpload, StreamRole::Upload),
        (Operation::FilesDownload, StreamRole::Download),
        (Operation::TerminalAttach, StreamRole::TerminalOutput),
        (Operation::TerminalReconnect, StreamRole::TerminalOutput),
        (Operation::DisplayFrames, StreamRole::DisplayControl),
        (Operation::NetworkTunnel, StreamRole::Tunnel),
        (Operation::NetworkForward, StreamRole::ForwardControl),
    ];
    let mut capabilities = Vec::new();
    for call in &requests {
        let capability = call.operation.capability();
        if !capabilities.contains(&capability) {
            capabilities.push(capability);
        }
        let role = roles
            .iter()
            .find(|(operation, _)| *operation == call.operation)
            .map(|(_, role)| *role);
        assert_eq!(call.operation.stream_role(), role);
        match role {
            Some(StreamRole::Tunnel) => assert!(call.arguments["stream"].as_u64().unwrap() > 0),
            Some(StreamRole::ForwardControl | StreamRole::DisplayControl) => {
                assert!(call.arguments["control"].as_u64().unwrap() > 0)
            }
            _ => assert!(
                call.arguments.get("stream").is_none() && call.arguments.get("control").is_none()
            ),
        }
        if matches!(
            role,
            Some(StreamRole::Tunnel | StreamRole::ForwardControl | StreamRole::DisplayControl)
        ) {
            let validate = call.success_validator(ContractVersion::V1);
            assert!(validate(&json!({})));
            assert!(!validate(&json!({"stream":u64::MAX})));
        }
    }
    assert_eq!(capabilities.len(), 9);
}
