//! Durable local storage and exclusive writer handoff on Linux and macOS.

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod disk;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod local;

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub use local::{
    AttachReply, Attachment, Confinement, ConsumerId, CopyFloor, CopyId, Error, Exposure, Floors,
    Identity, Limits, LocalVolumes, Observation, OperationId, Outcome, ProofId, Refusal, Request,
    StopAttestation, Usage, VolumeId, VolumeState,
};
