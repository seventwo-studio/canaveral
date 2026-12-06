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
    let offer = Advertisement {
        version: 1,
        operations: vec![Operation::Unknown, Operation::FilesRead],
        limits: Limits::default(),
    };
    assert!(!offer.supports(request.operation));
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
        "C:/a",
        "a\\b",
        "a/\0b",
        ".canaveral-tmp/x",
    ] {
        assert_eq!(path_parts(bad, true), Err(Error::InvalidPath), "{bad:?}");
    }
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
    let page = Page::fit(vec!["one", "two"], false, 36, |entry| (*entry).into()).unwrap();
    assert_eq!(page.entries, ["one"]);
    assert_eq!(page.cursor.as_deref(), Some("one"));
    assert_eq!(
        Page::fit(vec!["one"], false, 5, |entry| (*entry).into()),
        Err(Error::LimitExceeded)
    );
}

fn next(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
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
    let seed = std::env::var("CANAVERAL_TEST_SEED")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(1729);
    eprintln!("transfer property seed {seed}");
    let mut random = seed;
    for _ in 0..96 {
        let length = (next(&mut random) % (CHUNK_BYTES as u64 * 2)) as usize;
        let stride = 1 + (next(&mut random) % CHUNK_BYTES as u64) as usize;
        let bytes: Vec<_> = (0..length).map(|_| next(&mut random) as u8).collect();
        if !transfer_property(&bytes, stride) {
            let mut prefix = bytes.len();
            while prefix > 0 && !transfer_property(&bytes[..prefix / 2], stride) {
                prefix /= 2;
            }
            let mut stride = stride;
            while stride > 1 && !transfer_property(&bytes[..prefix], stride / 2) {
                stride /= 2;
            }
            panic!("transfer property seed={seed}, failing prefix={prefix}, stride={stride}");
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
