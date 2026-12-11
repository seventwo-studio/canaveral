use crate::{Error, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const DEFAULT_MANAGED_TRANSFER_BYTES: u64 = 64 * 1024 * 1024;
pub const MAX_MANAGED_TRANSFER_BYTES: u64 = 2 * 1024 * 1024 * 1024;

pub const CHUNK_BYTES: usize = 32 * 1024;
pub const MAX_PATH_BYTES: usize = 4096;
pub const MAX_COMPONENT_BYTES: usize = 255;

/// TCP access offered by an isolated guest agent.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkLimits {
    pub endpoint: NetworkEndpoint,
    pub listeners: u8,
    pub streams: u8,
    pub window_bytes: u32,
    pub connect_ms: u32,
    pub accept_ms: u32,
    pub idle_ms: u32,
    pub lifetime_ms: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NetworkEndpoint {
    Ipv4Loopback,
}

impl Default for NetworkLimits {
    fn default() -> Self {
        Self {
            endpoint: NetworkEndpoint::Ipv4Loopback,
            listeners: 4,
            streams: 16,
            window_bytes: CHUNK_BYTES as u32,
            connect_ms: 5_000,
            accept_ms: 10_000,
            idle_ms: 900_000,
            lifetime_ms: 3_600_000,
        }
    }
}

impl NetworkLimits {
    pub fn is_valid(self) -> bool {
        let defaults = Self::default();
        macro_rules! bounded {
            ($($field:ident),+ $(,)?) => {
                $(self.$field > 0 && self.$field <= defaults.$field)&&+
            };
        }
        bounded!(
            listeners,
            streams,
            window_bytes,
            connect_ms,
            accept_ms,
            idle_ms,
            lifetime_ms
        ) && self.listeners <= self.streams
            && self.connect_ms <= self.lifetime_ms
            && self.accept_ms <= self.lifetime_ms
            && self.idle_ms <= self.lifetime_ms
    }
}

fn deserialize_network_limits<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<NetworkLimits>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let limits = NetworkLimits::deserialize(deserializer)?;
    if !limits.is_valid() {
        return Err(serde::de::Error::custom("invalid Network limits"));
    }
    Ok(Some(limits))
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct Limits {
    pub list_entries: u32,
    pub list_bytes: u32,
    pub directory_scan_entries: u32,
    pub file_bytes: u64,
    pub transfer_bytes: u64,
    pub chunk_bytes: u32,
    pub concurrent_transfers: u32,
    pub concurrent_commands: u32,
    pub concurrent_terminals: u32,
    pub process_output_bytes: u32,
    pub terminal_replay_bytes: u32,
    pub timeout_ms: u32,
    pub idle_ms: u32,
    pub absolute_ms: u32,
    pub env_entries: u32,
    pub env_bytes: u32,
    pub stdin_bytes: u32,
    pub reconnect_ms: u32,
    pub receipts: u32,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_network_limits"
    )]
    pub network: Option<NetworkLimits>,
}

impl Limits {
    /// Report the common limits across the bound providers. The node merges
    /// Network limits separately because they describe the bound endpoint.
    pub fn restrict(&mut self, other: &Self) {
        macro_rules! restrict {
            ($($field:ident),+ $(,)?) => {
                $(self.$field = self.$field.min(other.$field);)+
            };
        }
        restrict!(
            list_entries,
            list_bytes,
            directory_scan_entries,
            file_bytes,
            transfer_bytes,
            chunk_bytes,
            concurrent_transfers,
            concurrent_commands,
            concurrent_terminals,
            process_output_bytes,
            terminal_replay_bytes,
            timeout_ms,
            idle_ms,
            absolute_ms,
            env_entries,
            env_bytes,
            stdin_bytes,
            reconnect_ms,
            receipts,
        );
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            list_entries: 128,
            list_bytes: CHUNK_BYTES as u32,
            directory_scan_entries: 16_384,
            file_bytes: 64 * 1024 * 1024,
            transfer_bytes: 64 * 1024 * 1024,
            chunk_bytes: CHUNK_BYTES as u32,
            concurrent_transfers: 4,
            concurrent_commands: 4,
            concurrent_terminals: 4,
            process_output_bytes: 128 * 1024,
            terminal_replay_bytes: 128 * 1024,
            timeout_ms: 300_000,
            idle_ms: 300_000,
            absolute_ms: 3_600_000,
            env_entries: 64,
            env_bytes: 8 * 1024,
            stdin_bytes: CHUNK_BYTES as u32,
            reconnect_ms: 30_000,
            receipts: 128,
            network: None,
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page<T> {
    pub entries: Vec<T>,
    pub cursor: Option<String>,
    pub skipped: u32,
}

impl<T: Serialize> Page<T> {
    /// Trim a sorted page to its encoded byte budget, including the cursor.
    pub fn fit(
        mut entries: Vec<T>,
        mut more: bool,
        bytes: usize,
        skipped: u32,
        cursor: impl Fn(&T) -> String,
    ) -> Result<Self> {
        loop {
            let next = if more {
                Some(cursor(entries.last().ok_or(Error::LimitExceeded)?))
            } else {
                None
            };
            let page = Self {
                entries,
                cursor: next,
                skipped,
            };
            if serde_json::to_vec(&page).map_err(|_| Error::Io)?.len() <= bytes {
                return Ok(page);
            }
            entries = page.entries;
            entries.pop().ok_or(Error::LimitExceeded)?;
            more = true;
        }
    }
}

/// A portable relative path. The empty path denotes the root for directory calls.
/// Adapters must resolve each segment using pinned directory handles.
pub fn path_parts(path: &str, allow_root: bool) -> Result<Vec<&str>> {
    path_parts_for(path, allow_root, cfg!(windows))
}

pub fn path_parts_for(path: &str, allow_root: bool, windows: bool) -> Result<Vec<&str>> {
    if path.is_empty() && allow_root {
        return Ok(Vec::new());
    }
    if path.len() > MAX_PATH_BYTES || path.contains('\0') || (windows && path.contains(['\\', ':']))
    {
        return Err(Error::InvalidPath);
    }
    let parts: Vec<_> = path.split('/').collect();
    if parts.iter().any(|part| {
        part.is_empty()
            || matches!(*part, "." | "..")
            || part.len() > MAX_COMPONENT_BYTES
            || part.starts_with(".canaveral-")
    }) {
        return Err(Error::InvalidPath);
    }
    Ok(parts)
}

#[derive(Clone, Default, Eq, PartialEq)]
pub struct Bytes(Vec<u8>);

impl std::fmt::Debug for Bytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Bytes").field("len", &self.0.len()).finish()
    }
}

impl Bytes {
    pub fn new(data: Vec<u8>) -> Result<Self> {
        if data.len() > CHUNK_BYTES {
            return Err(Error::LimitExceeded);
        }
        Ok(Self(data))
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }

    pub fn into_vec(self) -> Vec<u8> {
        self.0
    }
}

impl Serialize for Bytes {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&STANDARD.encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for Bytes {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        use serde::de::Error as _;
        let text = String::deserialize(deserializer)?;
        if text.len() > CHUNK_BYTES.div_ceil(3) * 4 {
            return Err(D::Error::custom("chunk exceeds byte limit"));
        }
        let bytes = STANDARD
            .decode(text)
            .map_err(|_| D::Error::custom("invalid base64"))?;
        Self::new(bytes).map_err(|_| D::Error::custom("chunk exceeds byte limit"))
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub bytes: u64,
    pub sha256: String,
}

impl Manifest {
    pub fn validate(&self, max_bytes: u64) -> Result<()> {
        if self.bytes > max_bytes {
            return Err(Error::LimitExceeded);
        }
        if self.sha256.len() != 64
            || !self
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(Error::InvalidRequest);
        }
        Ok(())
    }

    pub fn of(bytes: &[u8]) -> Self {
        Self {
            bytes: bytes.len() as u64,
            sha256: format!("{:x}", Sha256::digest(bytes)),
        }
    }
}

/// Retain this verifier across detach/resume. A durable client can rebuild it
/// from its saved prefix before requesting the next offset.
pub struct Verifier {
    manifest: Manifest,
    offset: u64,
    digest: Sha256,
}

impl Verifier {
    pub fn new(manifest: Manifest, max_bytes: u64) -> Result<Self> {
        manifest.validate(max_bytes)?;
        Ok(Self {
            manifest,
            offset: 0,
            digest: Sha256::new(),
        })
    }

    pub fn manifest(&self) -> &Manifest {
        &self.manifest
    }

    pub fn offset(&self) -> u64 {
        self.offset
    }

    pub fn check(&self, offset: u64, data: &Bytes) -> Result<()> {
        let bytes = data.as_slice().len() as u64;
        if offset != self.offset || bytes == 0 || bytes > self.manifest.bytes - self.offset {
            return Err(Error::InvalidRequest);
        }
        Ok(())
    }

    pub fn chunk(&mut self, offset: u64, data: &Bytes) -> Result<()> {
        self.check(offset, data)?;
        self.digest.update(data.as_slice());
        self.offset += data.as_slice().len() as u64;
        Ok(())
    }

    pub fn finish(&self) -> Result<()> {
        if self.offset != self.manifest.bytes
            || format!("{:x}", self.digest.clone().finalize()) != self.manifest.sha256
        {
            return Err(Error::IntegrityMismatch);
        }
        Ok(())
    }
}
