//! Coupled persistent and replication formats.
pub(crate) const SCHEMA_VERSION: u32 = 46;
pub(crate) const RAFT_FORMAT: u32 = 43;
pub(crate) const SNAPSHOT_FORMAT: &str = "CNVSNP38";
pub(crate) const FRAME_MAGIC: &[u8; 4] = b"CNVR";
pub(crate) const ALPN: &[u8] = b"canaveral-store/26";
