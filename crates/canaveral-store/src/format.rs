//! Coupled persistent and replication formats.
pub(crate) const SCHEMA_VERSION: u32 = 48;
pub(crate) const RAFT_FORMAT: u32 = 45;
pub(crate) const SNAPSHOT_FORMAT: &str = "CNVSNP40";
pub(crate) const FRAME_MAGIC: &[u8; 4] = b"CNVT";
pub(crate) const ALPN: &[u8] = b"canaveral-store/28";
