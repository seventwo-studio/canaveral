use std::io;

pub struct Case {
    pub name: &'static str,
    pub rule: &'static str,
    pub bytes: Vec<u8>,
}

pub fn cases() -> [Case; 3] {
    [
        Case {
            name: "legacy-directory",
            rule: "ambiguous-trailing-slash",
            bytes: directory(0, 512),
        },
        Case {
            name: "sized-directory",
            rule: "invalid-tar-entry-name-or-size",
            bytes: directory(b'5', 1024),
        },
        Case {
            name: "repeated-pax",
            rule: "tar-extension-order-or-size",
            bytes: repeated_pax(),
        },
    ]
}

// Use an ordinary, empty file to witness a header boundary without extracting
// anything. The Go reader sees it as a separate entry after the directory.
fn directory(kind: u8, size: usize) -> Vec<u8> {
    let mut archive = tar::Builder::new(Vec::new());
    let mut body = Vec::from(*header("marker", b'0', 0).as_bytes());
    if size == 1024 {
        body.extend_from_slice(header("padding", b'0', 0).as_bytes());
    }
    archive
        .append(&header("d/", kind, size), &body[..])
        .unwrap();
    archive.into_inner().unwrap()
}

fn repeated_pax() -> Vec<u8> {
    let mut archive = tar::Builder::new(Vec::new());
    let first = format!("1024 path={}\n", "a".repeat(1013));
    assert_eq!(first.len(), 1024);
    let second = b"9 path=p\n";
    for (name, body) in [
        ("PaxHeaders/first", first.as_bytes()),
        ("PaxHeaders/second", &second[..]),
    ] {
        archive
            .append(&header(name, b'x', body.len()), body)
            .unwrap();
    }
    archive
        .append(&header("before-override", b'0', 0), io::empty())
        .unwrap();
    archive
        .append(&header("marker", b'0', 0), io::empty())
        .unwrap();
    archive.into_inner().unwrap()
}

fn header(name: &str, kind: u8, size: usize) -> tar::Header {
    let mut header = tar::Header::new_ustar();
    header.set_path(name).unwrap();
    header.set_mode(0o644);
    header.set_size(size as u64);
    header.as_mut_bytes()[156] = kind;
    header.set_cksum();
    header
}
