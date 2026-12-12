use super::{
    disk, owned_dir, read_optional, BootInstant, QemuDriver, Record, FIRECRACKER_REAP,
    FIRECRACKER_STAGE, LOCK_TIMEOUT,
};
use crate::{
    authorize_supervisor, firecracker::Runtime, qemu_owner::OwnedDirectory, DriverError, ErrorCode,
    InstanceHandle, Result, SupervisorToken,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashSet,
    fs, io,
    mem::MaybeUninit,
    ops::RangeInclusive,
    path::{Path, PathBuf},
    ptr,
};
use uuid::Uuid;

const PREFIX: &str = ".fc-identity-";
const FIRST_JAIL_ID: u32 = 65_536;

#[derive(Clone)]
pub(crate) struct FirecrackerPool {
    pub(crate) engine_directory: PathBuf,
    pub(crate) ids: RangeInclusive<u32>,
}

impl FirecrackerPool {
    pub(super) fn validate(&self) -> Result<()> {
        if self.ids.is_empty() || *self.ids.start() < FIRST_JAIL_ID || *self.ids.end() == u32::MAX {
            return Err(DriverError::Refused(
                ErrorCode::FirecrackerIdentityRangeInvalid,
            ));
        }
        self.ids
            .clone()
            .try_for_each(|id| check_identity_lookup(host_identity_exists(id)))
    }

    pub(super) fn runtime(&self, identity: u32) -> Runtime {
        Runtime {
            engine_directory: self.engine_directory.clone(),
            uid: identity,
            gid: identity,
        }
    }
}

fn host_identity_exists(id: u32) -> io::Result<bool> {
    let mut buffer = vec![0_u8; 1024];
    let mut account = MaybeUninit::<libc::passwd>::uninit();
    let mut group = MaybeUninit::<libc::group>::uninit();
    loop {
        let mut user_result = ptr::null_mut();
        let mut group_result = ptr::null_mut();
        // SAFETY: the reentrant NSS calls write to the provided records,
        // pointers, and scratch buffer. Only result pointer nullness is read.
        let status = unsafe {
            let len = buffer.len();
            let bytes = buffer.as_mut_ptr().cast();
            let status = libc::getpwuid_r(id, account.as_mut_ptr(), bytes, len, &mut user_result);
            if status != 0 || !user_result.is_null() {
                status
            } else {
                libc::getgrgid_r(id, group.as_mut_ptr(), bytes, len, &mut group_result)
            }
        };
        match status {
            0 => return Ok(!user_result.is_null() || !group_result.is_null()),
            libc::ERANGE if buffer.len() < 1024 * 1024 => buffer.resize(buffer.len() * 2, 0),
            error => return Err(io::Error::from_raw_os_error(error)),
        }
    }
}

fn check_identity_lookup(lookup: io::Result<bool>) -> Result<()> {
    match lookup {
        Ok(false) => Ok(()),
        Ok(true) => Err(DriverError::Refused(ErrorCode::FirecrackerIdentityInUse)),
        Err(_) => Err(DriverError::Refused(
            ErrorCode::FirecrackerIdentityLookupFailed,
        )),
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct Reservation {
    pub(super) handle: InstanceHandle,
    pub(super) verifier: [u8; 32],
    pub(super) identity: u32,
    pub(super) retiring: bool,
    /// The detached directory a retiring reservation may remove.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) directory: Option<OwnedDirectory>,
}

fn uncertain() -> DriverError {
    DriverError::OutcomeUnknown(ErrorCode::CannotReadOwnershipRecord)
}

pub(super) fn path_present(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(uncertain()),
    }
}

impl QemuDriver {
    fn reservation_path(&self, id: Uuid) -> PathBuf {
        self.config.root.join(format!("{PREFIX}{id}"))
    }

    pub(super) fn identity_reservation(&self, id: Uuid) -> Result<Option<Reservation>> {
        let reservation =
            read_optional::<Reservation>(&self.reservation_path(id)).map_err(|_| uncertain())?;
        if reservation.as_ref().is_some_and(|record| {
            record.handle.id != id || record.handle.installation != self.config.installation
        }) {
            return Err(uncertain());
        }
        Ok(reservation)
    }

    pub(super) fn runtime_matches(&self, owner: &Record) -> bool {
        match (&self.firecracker, &owner.firecracker) {
            (None, None) => true,
            (Some(pool), Some(runtime)) => {
                self.identity_reservation(owner.handle.id)
                    .is_ok_and(|value| {
                        value.is_some_and(|reservation| {
                            reservation.handle == owner.handle
                                && Some(reservation.verifier) == owner.supervisor_verifier
                                && pool.ids.contains(&reservation.identity)
                                && *runtime == pool.runtime(reservation.identity)
                        })
                    })
            }
            _ => false,
        }
    }

    pub(super) fn reserve_identity(&self, id: Uuid, pool: &FirecrackerPool) -> Result<Reservation> {
        let _pool_lock = disk::lock_path(
            &self.config.root.join(".fc-pool.lock"),
            BootInstant::after(LOCK_TIMEOUT),
        )
        .map_err(|_| uncertain())?;
        pool.validate()?;
        if let Some(reservation) = self.identity_reservation(id)? {
            authorize_supervisor(Some(reservation.verifier), self.supervisor)?;
            if reservation.retiring || !pool.ids.contains(&reservation.identity) {
                return Err(uncertain());
            }
            return Ok(reservation);
        }
        let mut used = HashSet::new();
        for entry in fs::read_dir(&self.config.root).map_err(|_| uncertain())? {
            let entry = entry.map_err(|_| uncertain())?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if let Some(other) = name
                .strip_prefix(PREFIX)
                .and_then(|id| id.parse::<Uuid>().ok())
            {
                // We hold this ID's lock stripe already. For other stripes,
                // try once to avoid a cycle with a prepare waiting for the pool.
                let same_stripe = other.as_bytes()[0] == id.as_bytes()[0];
                let other_lock = (!same_stripe)
                    .then(|| disk::lock(&self.config.root, other, BootInstant::now()).ok())
                    .flatten();
                if (same_stripe || other_lock.is_some())
                    && self.reclaim_unpublished_identity(other)?
                {
                    continue;
                }
                if let Some(reservation) = self.identity_reservation(other)? {
                    used.insert(reservation.identity);
                }
            } else if let Ok(id) = name
                .strip_prefix(".fc-stage-")
                .or_else(|| name.strip_prefix(".fc-reap-"))
                .unwrap_or(name)
                .parse()
            {
                if self.identity_reservation(id)?.is_none() && path_present(&entry.path())? {
                    // An instance from an older driver may still own IDs. Do
                    // not allocate even one until it has been drained.
                    return Err(uncertain());
                }
            }
        }
        let identity = pool
            .ids
            .clone()
            .find(|identity| !used.contains(identity))
            .ok_or(DriverError::Refused(
                ErrorCode::FirecrackerIdentityExhausted,
            ))?;
        let verifier = self
            .supervisor
            .as_ref()
            .map(SupervisorToken::verifier)
            .ok_or(DriverError::Refused(ErrorCode::SupervisorTokenRequired))?;
        let reservation = Reservation {
            handle: InstanceHandle::issue(self.config.installation, id),
            identity,
            verifier,
            retiring: false,
            directory: None,
        };
        disk::write(&self.reservation_path(id), &reservation).map_err(|_| uncertain())?;
        Ok(reservation)
    }

    // The caller holds this instance's stripe. Final and detached directories
    // can contain a published handle or live workload and are never reclaimed here.
    pub(super) fn reclaim_unpublished_identity(&self, id: Uuid) -> Result<bool> {
        let Some(reservation) = self.identity_reservation(id)? else {
            return Ok(false);
        };
        if reservation.retiring
            || path_present(&self.instance_directory(id))?
            || path_present(&self.firecracker_scratch(FIRECRACKER_REAP, id))?
        {
            return Ok(false);
        }
        let stage = self.firecracker_scratch(FIRECRACKER_STAGE, id);
        let receipt = stage.with_extension("owner");
        let stage_owner =
            read_optional::<owned_dir::StageIntent>(&receipt).map_err(|_| uncertain())?;
        if let Some(intent) = stage_owner {
            if intent.installation != self.config.installation
                || intent.verifier != Some(reservation.verifier)
            {
                return Err(uncertain());
            }
            self.remove_stage(id, &intent)?;
            fs::remove_file(receipt).map_err(|_| uncertain())?;
        } else if path_present(&stage)? {
            return Err(uncertain());
        }
        self.release_identity(id)?;
        Ok(true)
    }

    /// Marks the reservation retiring and records the directory that the
    /// detach moves, so only that directory can be reaped.
    pub(super) fn retire_identity(&self, id: Uuid, directory: &OwnedDirectory) -> Result<()> {
        let mut reservation = self.identity_reservation(id)?.ok_or_else(uncertain)?;
        if reservation
            .directory
            .as_ref()
            .is_some_and(|recorded| recorded != directory)
        {
            return Err(owned_dir::directory_mismatch());
        }
        reservation.retiring = true;
        reservation.directory = Some(directory.clone());
        disk::write(&self.reservation_path(id), &reservation).map_err(|_| uncertain())
    }

    pub(super) fn retiring_identity(&self, id: Uuid) -> Result<bool> {
        Ok(self.firecracker.is_some()
            && self
                .identity_reservation(id)?
                .is_some_and(|record| record.retiring))
    }

    pub(super) fn release_identity(&self, id: Uuid) -> Result<()> {
        // Commit removal of all owned instance paths before making this
        // identity selectable by another prepare.
        disk::sync(&self.config.root)
            .and_then(|_| fs::remove_file(self.reservation_path(id)))
            .and_then(|_| disk::sync(&self.config.root))
            .map_err(|_| uncertain())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_identity_when_host_lookup_fails() {
        assert_eq!(
            check_identity_lookup(Err(io::Error::from_raw_os_error(libc::EIO))),
            Err(DriverError::Refused(
                ErrorCode::FirecrackerIdentityLookupFailed
            ))
        );
    }
}
