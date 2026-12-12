//! Coupled persistent and replication formats.
pub(crate) const SCHEMA_VERSION: u32 = 47;
pub(crate) const RAFT_FORMAT: u32 = 44;
pub(crate) const SNAPSHOT_FORMAT: &str = "CNVSNP39";
pub(crate) const FRAME_MAGIC: &[u8; 4] = b"CNVS";
pub(crate) const ALPN: &[u8] = b"canaveral-store/27";
