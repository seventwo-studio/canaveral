use crate::registry::{document::Layer, PullError, UnpackRefusal};
use flate2::write::MultiGzDecoder;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::io::{self, Write};

const TAR_BLOCK: usize = 512;
const MAX_METADATA: u64 = 16 * 1024;

pub(crate) struct LayerBudget<'a> {
    layer: &'a Layer,
    stream: Stream,
    hash: Sha256,
    received: u64,
}

enum Stream {
    Tar(Box<TarBudget>),
    Gzip(Box<MultiGzDecoder<TarBudget>>),
}

impl<'a> LayerBudget<'a> {
    pub(crate) fn new(
        layer: &'a Layer,
        remaining: u64,
        block_size: u64,
        lower_layers: u64,
    ) -> Self {
        let tar = TarBudget {
            remaining,
            block_size,
            header: [0; TAR_BLOCK],
            header_len: 0,
            payload: 0,
            end_blocks: 0,
            extension: None,
            metadata: Metadata::default(),
            lower_layers,
            installed: BTreeMap::new(),
            entry: String::new(),
            hash: Sha256::new(),
        };
        let stream = if layer.gzip {
            Stream::Gzip(Box::new(MultiGzDecoder::new(tar)))
        } else {
            Stream::Tar(Box::new(tar))
        };
        Self {
            layer,
            stream,
            hash: Sha256::new(),
            received: 0,
        }
    }

    pub(crate) fn push(&mut self, data: &[u8]) -> Result<(), PullError> {
        self.received = self
            .received
            .checked_add(data.len() as u64)
            .filter(|&received| received <= self.layer.size)
            .ok_or_else(|| self.tar().refusal("compressed-size"))?;
        self.hash.update(data);
        match &mut self.stream {
            Stream::Tar(budget) => budget.write_all(data),
            Stream::Gzip(decoder) => decoder.write_all(data),
        }
        .map_err(|error| self.tar().refusal(rule_of(&error, "gzip-stream")))
    }

    fn tar(&self) -> &TarBudget {
        match &self.stream {
            Stream::Tar(tar) => tar,
            Stream::Gzip(decoder) => decoder.get_ref(),
        }
    }

    #[cfg(test)]
    fn finish(self) -> Result<u64, PullError> {
        self.finish_with_diff(None)
    }

    pub(crate) fn finish_with_diff(mut self, diff_id: Option<&str>) -> Result<u64, PullError> {
        if self.received != self.layer.size {
            return Err(PullError::SizeMismatch);
        }
        if self.layer.digest != format!("sha256:{:x}", self.hash.finalize()) {
            return Err(PullError::DigestMismatch);
        }
        if let Stream::Gzip(decoder) = &mut self.stream {
            decoder
                .try_finish()
                .map_err(|error| decoder.get_ref().refusal(rule_of(&error, "gzip-trailer")))?;
        }
        let tar = match self.stream {
            Stream::Tar(tar) => *tar,
            Stream::Gzip(decoder) => {
                let entry = decoder.get_ref().entry.clone();
                decoder
                    .finish()
                    .map_err(|error| UnpackRefusal::at(rule_of(&error, "gzip-trailer"), &entry))?
            }
        };
        if tar.header_len != 0
            || tar.payload != 0
            || tar.end_blocks < 2
            || tar.metadata.kind.is_some()
        {
            return Err(tar.refusal("incomplete-tar"));
        }
        if diff_id.is_some_and(|id| id != format!("sha256:{:x}", tar.hash.finalize())) {
            return Err(PullError::DigestMismatch);
        }
        Ok(tar.remaining)
    }
}

struct TarBudget {
    remaining: u64,
    block_size: u64,
    header: [u8; TAR_BLOCK],
    header_len: usize,
    payload: u64,
    end_blocks: usize,
    extension: Option<Extension>,
    metadata: Metadata,
    lower_layers: u64,
    installed: BTreeMap<String, Installed>,
    entry: String,
    hash: Sha256,
}

impl TarBudget {
    fn refusal(&self, rule: &'static str) -> PullError {
        UnpackRefusal::at(rule, &self.entry)
    }

    fn charge(&mut self, bytes: u64, rule: &'static str) -> io::Result<()> {
        self.remaining = self
            .remaining
            .checked_sub(bytes)
            .ok_or_else(|| invalid_tar(rule))?;
        Ok(())
    }

    fn account_header(&mut self) -> io::Result<()> {
        if self.header.iter().all(|&byte| byte == 0) {
            self.entry.clear();
            self.end_blocks += 1;
            return Ok(());
        }
        let raw_name = self.header[..100]
            .split(|&byte| byte == 0)
            .next()
            .unwrap_or_default();
        self.entry = String::from_utf8_lossy(raw_name).into_owned();
        if self.end_blocks != 0 {
            return Err(invalid_tar("entry-after-tar-end"));
        }
        let (format, name) = header_name(&self.header)?;
        self.entry.clone_from(&name);
        let kind = self.header[156];
        let raw_size = octal(&self.header[124..136]).ok_or_else(|| invalid_tar("tar-size"))?;
        if matches!(kind, b'x' | b'L' | b'K') {
            let pax = kind == b'x';
            if !(1..=MAX_METADATA).contains(&raw_size)
                || (pax && (format != Format::Ustar || self.metadata.kind.is_some()))
                || (!pax && (format != Format::Gnu || self.metadata.kind == Some(b'x')))
                || (kind == b'L' && self.metadata.path.is_some())
                || (kind == b'K' && self.metadata.link.is_some())
            {
                return Err(invalid_tar("tar-extension-order-or-size"));
            }
            self.metadata.kind = Some(kind);
            self.extension = Some(Extension {
                kind,
                size: raw_size as usize,
                bytes: Vec::new(),
            });
            self.payload = padded(raw_size)?;
            return Ok(());
        }
        let metadata = std::mem::take(&mut self.metadata);
        let size = metadata.size.unwrap_or(raw_size);
        let effective = metadata.path.as_deref().unwrap_or(&name);
        self.entry = effective.into();
        let regular = matches!(kind, 0 | b'0');
        let link = matches!(kind, b'1' | b'2');
        if !matches!(kind, 0 | b'0' | b'1' | b'2' | b'5') {
            return Err(invalid_tar("unsupported-tar-entry-type"));
        }
        if name.is_empty() || (!regular && (raw_size != 0 || size != 0 || metadata.size.is_some()))
        {
            return Err(invalid_tar("invalid-tar-entry-name-or-size"));
        }
        if kind != b'5' && (name.ends_with('/') || effective.ends_with('/')) {
            return Err(invalid_tar("ambiguous-trailing-slash"));
        }
        if !link && metadata.link.is_some() {
            return Err(invalid_tar("link-override-on-non-link"));
        }
        let raw_link = field(&self.header[157..257])?;
        let target = metadata.link.as_deref().unwrap_or(raw_link);
        self.payload = padded(size)?;
        let copy_up = Self::account_path(&mut self.installed, effective, kind, target);
        // Charge both the expanded stream and space for filesystem entries
        // and block rounding, including directories and small files.
        self.charge(self.block_size.saturating_mul(2), "entry-block-budget")?;
        if copy_up {
            self.charge(self.lower_layers, "hardlink-copy-up-budget")?;
        }
        Ok(())
    }

    // Containerd resolves the parent through symlinks before installing
    // an entry. Only track paths whose parent was established in this
    // layer. An uncertain destination may alias any tracked path.
    fn account_path(
        installed: &mut BTreeMap<String, Installed>,
        path: &str,
        kind: u8,
        target: &str,
    ) -> bool {
        let path = if kind == b'5' {
            path.strip_suffix('/').unwrap_or(path)
        } else {
            path
        };
        let parent = path.rsplit_once('/').map(|(parent, _)| parent);
        let known_destination = canonical(path)
            && parent.is_none_or(|parent| installed.get(parent) == Some(&Installed::Directory));
        if !known_destination
            || (kind != b'5' && installed.get(path) == Some(&Installed::Directory))
        {
            installed.clear();
            return kind == b'1';
        }
        let fresh_target = kind == b'1' && installed.get(target) == Some(&Installed::Regular);
        installed.remove(path);
        // Keep bookkeeping bounded. Dropping a proof restores the
        // conservative lower-layer charge on subsequent hardlinks.
        if installed.len() < 4096 && path.len() <= 1024 {
            match kind {
                b'5' => {
                    installed.insert(path.into(), Installed::Directory);
                }
                0 | b'0' => {
                    installed.insert(path.into(), Installed::Regular);
                }
                _ => {}
            }
        }
        kind == b'1' && !fresh_target
    }
}

#[derive(PartialEq)]
enum Installed {
    Directory,
    Regular,
}

fn canonical(path: &str) -> bool {
    path.split('/')
        .all(|part| !matches!(part, "" | "." | "..") && !part.starts_with(".wh."))
}

impl Write for TarBudget {
    fn write(&mut self, mut data: &[u8]) -> io::Result<usize> {
        let received = data.len();
        self.hash.update(data);
        while !data.is_empty() {
            if self.payload != 0 {
                let part = (data.len() as u64).min(self.payload) as usize;
                self.charge(part as u64, "expanded-byte-budget")?;
                self.payload -= part as u64;
                if let Some(extension) = &mut self.extension {
                    let content = part.min(extension.size - extension.bytes.len());
                    extension.bytes.extend_from_slice(&data[..content]);
                    if self.payload == 0 {
                        let extension = self
                            .extension
                            .take()
                            .ok_or_else(|| invalid_tar("tar-extension-state"))?;
                        self.metadata.apply(extension)?;
                    }
                }
                data = &data[part..];
                continue;
            }
            let part = data.len().min(TAR_BLOCK - self.header_len);
            self.header[self.header_len..self.header_len + part].copy_from_slice(&data[..part]);
            self.header_len += part;
            data = &data[part..];
            if self.header_len == TAR_BLOCK {
                self.header_len = 0;
                self.account_header()?;
                self.charge(TAR_BLOCK as u64, "expanded-byte-budget")?;
            }
        }
        Ok(received)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
struct Rule(&'static str);

impl std::fmt::Display for Rule {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(self.0)
    }
}

impl std::error::Error for Rule {}

fn invalid_tar(rule: &'static str) -> io::Error {
    io::Error::other(Rule(rule))
}

fn rule_of(error: &io::Error, fallback: &'static str) -> &'static str {
    error
        .get_ref()
        .and_then(|cause| cause.downcast_ref::<Rule>())
        .map_or(fallback, |rule| rule.0)
}

#[derive(PartialEq)]
enum Format {
    V7,
    Ustar,
    Gnu,
}

// Use a subset with one reading in Go's archive/tar. In particular the
// GNU tail is never a USTAR prefix, and only the unsigned checksum is allowed.
fn header_name(header: &[u8; TAR_BLOCK]) -> io::Result<(Format, String)> {
    let checksum: u64 = header
        .iter()
        .enumerate()
        .map(|(index, &byte)| {
            if (148..156).contains(&index) {
                32
            } else {
                u64::from(byte)
            }
        })
        .sum();
    if octal(&header[148..156]) != Some(checksum) {
        return Err(invalid_tar("tar-header-checksum"));
    }
    let format = match &header[257..265] {
        b"ustar\x0000" if !header[500..].ends_with(b"tar\0") => Format::Ustar,
        b"ustar  \0" if header[381..].iter().all(|&byte| byte == 0) => {
            // Invalid GNU times can make Go use the bytes as a USTAR prefix.
            optional_octal(&header[345..357])?;
            optional_octal(&header[357..369])?;
            Format::Gnu
        }
        [0, 0, 0, 0, 0, 0, 0, 0] if header[257..].iter().all(|&byte| byte == 0) => Format::V7,
        _ => return Err(invalid_tar("unsupported-tar-header-format")),
    };
    for number in [
        &header[100..108],
        &header[108..116],
        &header[116..124],
        &header[136..148],
    ] {
        optional_octal(number)?;
    }
    let name = field(&header[..100])?;
    if format == Format::Ustar {
        let prefix = field(&header[345..500])?;
        if !prefix.is_empty() {
            return Ok((format, format!("{prefix}/{name}")));
        }
    }
    Ok((format, name.into()))
}

fn field(bytes: &[u8]) -> io::Result<&str> {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    if bytes[end..].iter().any(|&b| b != 0) {
        return Err(invalid_tar("tar-string-padding"));
    }
    std::str::from_utf8(&bytes[..end]).map_err(|_| invalid_tar("tar-string-encoding"))
}

fn padded(size: u64) -> io::Result<u64> {
    size.div_ceil(TAR_BLOCK as u64)
        .checked_mul(TAR_BLOCK as u64)
        .ok_or_else(|| invalid_tar("tar-size"))
}

fn optional_octal(bytes: &[u8]) -> io::Result<()> {
    octal(bytes)
        .map(|_| ())
        .ok_or_else(|| invalid_tar("tar-numeric-encoding"))
}

fn octal(bytes: &[u8]) -> Option<u64> {
    // Whitespace and NUL are padding only. Base-256 and embedded NULs
    // are outside this subset, even where an extractor accepts them.
    let value = std::str::from_utf8(bytes).ok()?.trim_matches([' ', '\0']);
    if value.is_empty() {
        return Some(0);
    }
    if !value.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
        return None;
    }
    u64::from_str_radix(value, 8).ok()
}

struct Extension {
    kind: u8,
    size: usize,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct Metadata {
    kind: Option<u8>,
    path: Option<String>,
    link: Option<String>,
    size: Option<u64>,
}

impl Metadata {
    fn apply(&mut self, extension: Extension) -> io::Result<()> {
        if extension.kind != b'x' {
            let name = field(&extension.bytes)?;
            if name.is_empty() || extension.bytes.last() != Some(&0) {
                return Err(invalid_tar("gnu-long-name-or-link"));
            }
            if extension.kind == b'L' {
                self.path = Some(name.into());
            } else {
                self.link = Some(name.into());
            }
            return Ok(());
        }
        let mut rest =
            std::str::from_utf8(&extension.bytes).map_err(|_| invalid_tar("pax-invalid-record"))?;
        let mut keys = std::collections::BTreeSet::new();
        while !rest.is_empty() {
            let (len, _) = rest
                .split_once(' ')
                .ok_or_else(|| invalid_tar("pax-invalid-record"))?;
            let len = decimal::<usize>(len)
                .filter(|&n| n <= rest.len())
                .ok_or_else(|| invalid_tar("pax-invalid-record"))?;
            let (record, next) = rest
                .split_at_checked(len)
                .ok_or_else(|| invalid_tar("pax-invalid-record"))?;
            let record = record
                .strip_suffix('\n')
                .ok_or_else(|| invalid_tar("pax-invalid-record"))?;
            let (_, pair) = record
                .split_once(' ')
                .ok_or_else(|| invalid_tar("pax-invalid-record"))?;
            let (key, value) = pair
                .split_once('=')
                .ok_or_else(|| invalid_tar("pax-invalid-record"))?;
            if value.is_empty() || value.contains('\0') || !keys.insert(key) {
                return Err(invalid_tar("pax-invalid-record"));
            }
            match key {
                "path" => self.path = Some(value.into()),
                "linkpath" => self.link = Some(value.into()),
                "size" => {
                    self.size = Some(
                        decimal::<i64>(value).ok_or_else(|| invalid_tar("pax-invalid-record"))?
                            as u64,
                    );
                }
                "uid" | "gid" if decimal::<u32>(value).is_some() => {}
                "mtime" if pax_time(value) => {}
                // Unknown keys include sparse maps and every xattr.
                _ => return Err(invalid_tar("pax-unsupported-key-or-value")),
            }
            rest = next;
        }
        Ok(())
    }
}

fn decimal<T: std::str::FromStr>(value: &str) -> Option<T> {
    (!value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit()))
        .then(|| value.parse().ok())
        .flatten()
}

fn pax_time(value: &str) -> bool {
    let (seconds, fraction) = value
        .split_once('.')
        .map_or((value, None), |(s, f)| (s, Some(f)));
    let digits = seconds.strip_prefix('-').unwrap_or(seconds);
    !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && seconds.parse::<i64>().is_ok()
        && fraction.is_none_or(|value| {
            (1..=9).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit())
        })
}

#[cfg(test)]
#[path = "../tests/support/tar_framing.rs"]
mod tar_framing;

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};

    fn archive(kind: u8, size: usize) -> Vec<u8> {
        let mut bytes = vec![0; TAR_BLOCK * (size.div_ceil(TAR_BLOCK) + 3)];
        bytes[..TAR_BLOCK].copy_from_slice(&test_header("f", kind, size as u64));
        bytes
    }

    fn test_header(name: &str, kind: u8, size: u64) -> [u8; TAR_BLOCK] {
        let mut header = tar::Header::new_ustar();
        header.set_path(name).unwrap();
        header.set_mode(0o644);
        header.set_size(size);
        header.as_mut_bytes()[156] = kind;
        header.set_cksum();
        *header.as_bytes()
    }

    fn descriptor(data: &[u8], gzip: bool) -> Layer {
        Layer {
            digest: format!("sha256:{:x}", Sha256::digest(data)),
            size: data.len() as u64,
            gzip,
        }
    }

    #[test]
    fn verifies_each_layer_and_caps_the_combined_expanded_archive() {
        let archive = archive(b'0', 65_536);
        let mut compressor = GzEncoder::new(Vec::new(), Compression::default());
        compressor.write_all(&archive).unwrap();
        let compressed = compressor.finish().unwrap();
        let layer = descriptor(&compressed, true);
        let budget = archive.len() as u64 + 8192;
        let mut accepted = LayerBudget::new(&layer, budget, 4096, 0);
        for chunk in compressed.chunks(13) {
            accepted.push(chunk).unwrap();
        }
        assert_eq!(accepted.finish().unwrap(), 0);

        let mut exceeded = LayerBudget::new(&layer, budget - 1, 4096, 0);
        assert!(matches!(
            exceeded.push(&compressed).and_then(|()| exceeded.finish()),
            Err(PullError::UnpackBudget(_))
        ));
        let mut wrong = descriptor(&compressed, true);
        wrong.digest = "sha256:wrong".into();
        let mut accepted = LayerBudget::new(&wrong, budget, 4096, 0);
        accepted.push(&compressed).unwrap();
        assert!(matches!(accepted.finish(), Err(PullError::DigestMismatch)));
    }

    #[test]
    fn rejects_metadata_that_can_expand_beyond_the_tar_header() {
        for kind in *b"SxgL" {
            let bytes = archive(kind, 0);
            let layer = descriptor(&bytes, false);
            let mut budget = LayerBudget::new(&layer, 32_768, 4096, 0);
            assert!(matches!(
                budget.push(&bytes),
                Err(PullError::UnpackBudget(_))
            ));
        }
    }

    #[test]
    fn refuses_ambiguous_regular_name_ending_in_slash() {
        for case in tar_framing::cases() {
            assert!(
                matches!(scan(&case.bytes), Err(PullError::UnpackBudget(reason))
                if reason.rule == case.rule),
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn refuses_entry_after_tar_end_marker() {
        let mut bytes = vec![0; 2 * TAR_BLOCK];
        bytes.extend_from_slice(&test_header("after-end", b'0', 0));
        bytes.extend_from_slice(&[0; 2 * TAR_BLOCK]);
        assert!(matches!(scan(&bytes), Err(PullError::UnpackBudget(reason))
            if reason.rule == "entry-after-tar-end" && reason.entry == "after-end"));
    }

    #[test]
    fn accepts_local_pax_mtime_for_regular_file() {
        let mut writer = tar::Builder::new(Vec::new());
        writer
            .append_pax_extensions([("mtime", b"1700000000.125".as_slice())])
            .unwrap();
        let mut header = tar::Header::new_ustar();
        header.set_mode(0o644);
        header.set_size(1);
        writer.append_data(&mut header, "hello", &b"x"[..]).unwrap();
        let bytes = writer.into_inner().unwrap();
        let layer = descriptor(&bytes, false);
        let mut budget = LayerBudget::new(&layer, 32_768, 4096, 0);
        budget.push(&bytes).unwrap();
        budget.finish().unwrap();
    }

    fn scan(bytes: &[u8]) -> Result<u64, PullError> {
        let layer = descriptor(bytes, false);
        let mut budget = LayerBudget::new(&layer, 128 * 1024, 4096, 0);
        for chunk in bytes.chunks(31) {
            budget.push(chunk)?;
        }
        budget.finish()
    }

    #[test]
    fn pax_and_gnu_metadata_are_bounded_and_apply_to_one_entry() {
        let mut writer = tar::Builder::new(Vec::new());
        writer
            .append_pax_extensions([
                ("path", b"dir/pax-name".as_slice()),
                ("size", b"3"),
                ("uid", b"10"),
                ("gid", b"20"),
                ("mtime", b"1700000000.125"),
            ])
            .unwrap();
        let mut raw = tar::Header::from_byte_slice(&test_header("pax-file", b'0', 0)).clone();
        writer.append(&raw, &b"abc"[..]).unwrap();
        writer
            .append_pax_extensions([("linkpath", b"dir/pax-name".as_slice())])
            .unwrap();
        raw = tar::Header::from_byte_slice(&test_header("alias", b'2', 0)).clone();
        writer.append(&raw, &b""[..]).unwrap();
        assert!(scan(&writer.into_inner().unwrap()).is_ok());

        let mut writer = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_mode(0o644);
        header.set_size(1);
        writer
            .append_data(&mut header, "g".repeat(150), &b"a"[..])
            .unwrap();
        header.set_size(0);
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        writer
            .append_link(&mut header, "gnu-alias", "g".repeat(150))
            .unwrap();
        assert!(scan(&writer.into_inner().unwrap()).is_ok());

        for (key, value) in [
            ("path", "ambiguous/"),
            ("SCHILY.xattr.user.note", "no"),
            ("GNU.sparse.size", "12"),
            ("unknown", "value"),
            ("size", "-1"),
        ] {
            let mut writer = tar::Builder::new(Vec::new());
            writer
                .append_pax_extensions([(key, value.as_bytes())])
                .unwrap();
            let header = test_header("file", 0, 0);
            writer
                .append(tar::Header::from_byte_slice(&header), &b""[..])
                .unwrap();
            assert!(scan(&writer.into_inner().unwrap()).is_err(), "{key}");
        }
        let mut writer = tar::Builder::new(Vec::new());
        writer
            .append_pax_extensions([("path", b"orphaned".as_slice())])
            .unwrap();
        assert!(scan(&writer.into_inner().unwrap()).is_err());
    }

    #[test]
    fn refuses_ambiguous_format_encoding_and_checksum() {
        for (offset, byte) in [(124, 0x80), (260, b'X'), (25, b'x')] {
            let mut bytes = archive(b'0', 0);
            let mut header = tar::Header::from_byte_slice(&bytes[..512]).clone();
            header.as_mut_bytes()[offset] = byte;
            header.set_cksum();
            bytes[..512].copy_from_slice(header.as_bytes());
            assert!(scan(&bytes).is_err(), "offset {offset}");
        }
        let mut bytes = archive(b'0', 0);
        let mut header = tar::Header::from_byte_slice(&bytes[..512]).clone();
        header.as_mut_bytes()[508..512].copy_from_slice(b"tar\0");
        header.set_cksum();
        bytes[..512].copy_from_slice(header.as_bytes());
        assert!(scan(&bytes).is_err());
        let mut bytes = archive(b'0', 0);
        bytes[148] ^= 1;
        assert!(scan(&bytes).is_err());
    }

    #[test]
    fn hardlink_accounts_for_a_possible_overlay_copy_up() {
        let bytes = archive(b'1', 0);
        let layer = descriptor(&bytes, false);
        let no_copy = bytes.len() as u64 + 8192;
        let mut first_layer = LayerBudget::new(&layer, no_copy, 4096, 0);
        first_layer.push(&bytes).unwrap();
        assert_eq!(first_layer.finish().unwrap(), 0);
        let mut later_layer = LayerBudget::new(&layer, no_copy, 4096, 16384);
        assert!(matches!(
            later_layer.push(&bytes),
            Err(PullError::UnpackBudget(_))
        ));
    }
    #[test]
    fn ambiguous_destination_invalidates_hardlink_provenance() {
        for mutation in ["dir", "alias/file", ".wh.dir"] {
            let mut writer = tar::Builder::new(Vec::new());
            for (name, kind) in [("dir/", b'5'), ("dir/file", b'0'), (mutation, b'0')] {
                let header = test_header(name, kind, 0);
                writer
                    .append(tar::Header::from_byte_slice(&header), &[][..])
                    .unwrap();
            }
            let mut link = tar::Header::new_ustar();
            link.set_mode(0o644);
            link.set_size(0);
            link.set_entry_type(tar::EntryType::Link);
            writer.append_link(&mut link, "copy", "dir/file").unwrap();
            let bytes = writer.into_inner().unwrap();
            let layer = descriptor(&bytes, false);
            let mut budget = LayerBudget::new(&layer, 64 << 10, 4096, 48 << 10);
            let Err(PullError::UnpackBudget(reason)) = budget.push(&bytes) else {
                panic!("unsafe provenance for {mutation}");
            };
            assert_eq!(reason.rule, "hardlink-copy-up-budget");
            assert_eq!(reason.entry, "copy");
        }
    }

    #[test]
    fn unpack_diagnostic_keeps_code_and_escapes_bounded_entry() {
        let path = format!("bad\n\x1b{}", "x".repeat(145));
        let error = UnpackRefusal::at("entry-block-budget", &path);
        let message = error.to_string();
        assert!(message
            .starts_with("registry pull: UnpackBudget (entry-block-budget, entry \"bad\\n\\u{1b}"));
        assert!(!message.contains('\n') && !message.contains('\x1b'));
        assert!(message.ends_with("...\")") && message.len() < 170);
    }

    #[test]
    fn timezone_aliases_do_not_charge_the_base_image_per_alias() {
        let mut writer = tar::Builder::new(Vec::new());
        for path in [
            "usr/",
            "usr/share/",
            "usr/share/zoneinfo/",
            "usr/share/zoneinfo/America/",
        ] {
            let header = test_header(path, b'5', 0);
            writer
                .append(tar::Header::from_byte_slice(&header), &[][..])
                .unwrap();
        }
        let target = "usr/share/zoneinfo/America/Anguilla";
        let record = [0; 246];
        writer
            .append(
                tar::Header::from_byte_slice(&test_header(target, b'0', 246)),
                &record[..],
            )
            .unwrap();
        for index in 0..85 {
            let mut header = tar::Header::new_ustar();
            header.set_mode(0o644);
            header.set_size(0);
            header.set_entry_type(tar::EntryType::Link);
            writer
                .append_link(
                    &mut header,
                    format!("usr/share/zoneinfo/America/Alias-{index}"),
                    target,
                )
                .unwrap();
        }
        let bytes = writer.into_inner().unwrap();
        let lower = 13_152_256;
        let layer = descriptor(&bytes, false);
        let mut budget = LayerBudget::new(&layer, (1 << 30) - lower, 4096, lower);
        budget.push(&bytes).unwrap();
        assert_eq!(
            budget.finish().unwrap(),
            (1 << 30) - lower - bytes.len() as u64 - 90 * 8192
        );
    }
}
