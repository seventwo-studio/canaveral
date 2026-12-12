//! Coupled persistent and replication formats.
pub(crate) const SCHEMA_VERSION: u32 = 49;
pub(crate) const RAFT_FORMAT: u32 = 46;
pub(crate) const SNAPSHOT_FORMAT: &str = "CNVSNP41";
pub(crate) const FRAME_MAGIC: &[u8; 4] = b"CNVU";
pub(crate) const ALPN: &[u8] = b"canaveral-store/29";
