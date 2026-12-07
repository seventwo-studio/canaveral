use crate::{
    registry::{document::Layer, PullError},
    Error,
};
use flate2::write::MultiGzDecoder;
use sha2::{Digest, Sha256};
use std::io::{self, Write};

const TAR_BLOCK: usize = 512;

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
            lower_layers,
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

    pub(crate) fn push(&mut self, data: &[u8]) -> Result<(), Error> {
        self.received = self
            .received
            .checked_add(data.len() as u64)
            .filter(|&received| received <= self.layer.size)
            .ok_or(Error::ImageUnpackBudget)?;
        self.hash.update(data);
        match &mut self.stream {
            Stream::Tar(budget) => budget.write_all(data),
            Stream::Gzip(decoder) => decoder.write_all(data),
        }
        .map_err(|_| Error::ImageUnpackBudget)
    }

    #[cfg(test)]
    fn finish(self) -> Result<u64, Error> {
        self.finish_with_diff(None)
            .map_err(|_| Error::ImageUnpackBudget)
    }

    pub(crate) fn finish_with_diff(self, diff_id: Option<&str>) -> Result<u64, PullError> {
        if self.received != self.layer.size {
            return Err(PullError::SizeMismatch);
        }
        if self.layer.digest != format!("sha256:{:x}", self.hash.finalize()) {
            return Err(PullError::DigestMismatch);
        }
        let tar = match self.stream {
            Stream::Tar(tar) => *tar,
            Stream::Gzip(decoder) => decoder.finish().map_err(|_| PullError::UnpackBudget)?,
        };
        if tar.header_len != 0 || tar.payload != 0 || tar.end_blocks < 2 {
            return Err(PullError::UnpackBudget);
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
    lower_layers: u64,
    hash: Sha256,
}

impl TarBudget {
    fn charge(&mut self, bytes: u64) -> io::Result<()> {
        self.remaining = self.remaining.checked_sub(bytes).ok_or_else(invalid_tar)?;
        Ok(())
    }

    fn account_header(&mut self) -> io::Result<()> {
        if self.header.iter().all(|&byte| byte == 0) {
            self.end_blocks += 1;
            return Ok(());
        }
        if self.end_blocks != 0 {
            return Err(invalid_tar());
        }
        let kind = self.header[156];
        let size = octal(&self.header[124..136]).ok_or_else(invalid_tar)?;
        // These entry types have no hidden decoded lengths. Extensions
        // such as PAX and GNU sparse entries can override the raw length.
        if !matches!(kind, 0 | b'0' | b'1' | b'2' | b'5')
            || (!matches!(kind, 0 | b'0') && size != 0)
        {
            return Err(invalid_tar());
        }
        self.payload = size
            .div_ceil(TAR_BLOCK as u64)
            .checked_mul(TAR_BLOCK as u64)
            .ok_or_else(invalid_tar)?;
        // Charge both the expanded stream and space for filesystem entries
        // and block rounding, including directories and small files.
        self.charge(self.block_size.checked_mul(2).ok_or_else(invalid_tar)?)?;
        if kind == b'1' {
            // Overlayfs can copy up a hardlink target from a lower layer.
            self.charge(self.lower_layers)?;
        }
        Ok(())
    }
}

impl Write for TarBudget {
    fn write(&mut self, mut data: &[u8]) -> io::Result<usize> {
        let received = data.len();
        self.charge(received as u64)?;
        self.hash.update(data);
        while !data.is_empty() {
            if self.payload != 0 {
                let part = (data.len() as u64).min(self.payload) as usize;
                self.payload -= part as u64;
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
            }
        }
        Ok(received)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn invalid_tar() -> io::Error {
    io::Error::other("image archive exceeds budget or uses unsupported metadata")
}

fn octal(bytes: &[u8]) -> Option<u64> {
    let value = std::str::from_utf8(bytes).ok()?.trim_matches([' ', '\0']);
    u64::from_str_radix(value, 8).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{write::GzEncoder, Compression};

    fn archive(kind: u8, size: usize) -> Vec<u8> {
        let mut bytes = vec![0; TAR_BLOCK * (size.div_ceil(TAR_BLOCK) + 3)];
        bytes[0] = b'f';
        bytes[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
        bytes[156] = kind;
        bytes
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
            Err(Error::ImageUnpackBudget)
        ));
        let mut wrong = descriptor(&compressed, true);
        wrong.digest = "sha256:wrong".into();
        let mut accepted = LayerBudget::new(&wrong, budget, 4096, 0);
        accepted.push(&compressed).unwrap();
        assert!(matches!(accepted.finish(), Err(Error::ImageUnpackBudget)));
    }

    #[test]
    fn rejects_metadata_that_can_expand_beyond_the_tar_header() {
        for kind in *b"SxgL" {
            let bytes = archive(kind, 0);
            let layer = descriptor(&bytes, false);
            let mut budget = LayerBudget::new(&layer, 32_768, 4096, 0);
            assert!(matches!(budget.push(&bytes), Err(Error::ImageUnpackBudget)));
        }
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
            Err(Error::ImageUnpackBudget)
        ));
    }
}
