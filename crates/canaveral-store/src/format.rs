//! Coupled persistent and replication formats.
pub(crate) const SCHEMA_VERSION: u32 = 50;
pub(crate) const RAFT_FORMAT: u32 = 47;
pub(crate) const SNAPSHOT_FORMAT: &str = "CNVSNP42";
pub(crate) const FRAME_MAGIC: &[u8; 4] = b"CNVV";
pub(crate) const ALPN: &[u8] = b"canaveral-store/30";
