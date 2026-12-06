//! Coupled persistent and replication formats.
pub(crate) const SCHEMA_VERSION: u32 = 28;
pub(crate) const RAFT_FORMAT: u32 = 25;
pub(crate) const SNAPSHOT_MAGIC: &[u8; 8] = b"CNVSNP20";
pub(crate) const FRAME_MAGIC: &[u8; 4] = b"CNVI";
pub(crate) const ALPN: &[u8] = b"canaveral-store/18";
