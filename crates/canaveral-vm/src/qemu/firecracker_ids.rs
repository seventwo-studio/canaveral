use super::{disk, read_optional, BootInstant, QemuDriver, Record, LOCK_TIMEOUT};
use crate::{
    authorize_supervisor, firecracker::Runtime, DriverError, ErrorCode, InstanceHandle, Result,
    SupervisorToken,
};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, fs, ops::RangeInclusive, path::PathBuf};
use uuid::Uuid;

const PREFIX: &str = ".fc-identity-";

#[derive(Clone)]
pub(crate) struct FirecrackerPool {
    pub(crate) engine_directory: PathBuf,
    pub(crate) ids: RangeInclusive<u32>,
}

impl FirecrackerPool {
    pub(super) fn runtime(&self, identity: u32) -> Runtime {
        Runtime {
            engine_directory: self.engine_directory.clone(),
            uid: identity,
            gid: identity,
        }
    }
}

#[derive(Deserialize, Serialize)]
pub(super) struct Reservation {
    pub(super) handle: InstanceHandle,
    pub(super) verifier: [u8; 32],
    pub(super) identity: u32,
    pub(super) retiring: bool,
}

fn uncertain() -> DriverError {
    DriverError::OutcomeUnknown(ErrorCode::CannotReadOwnershipRecord)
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
            if let Some(id) = name.strip_prefix(PREFIX).and_then(|id| id.parse().ok()) {
                if let Some(reservation) = self.identity_reservation(id)? {
                    used.insert(reservation.identity);
                }
            } else if let Ok(id) = name
                .strip_prefix(".fc-stage-")
                .or_else(|| name.strip_prefix(".fc-reap-"))
                .unwrap_or(name)
                .parse()
            {
                if self.identity_reservation(id)?.is_none()
                    && entry.path().try_exists().map_err(|_| uncertain())?
                {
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
        };
        disk::write(&self.reservation_path(id), &reservation).map_err(|_| uncertain())?;
        Ok(reservation)
    }

    pub(super) fn retire_identity(&self, id: Uuid) -> Result<()> {
        let mut reservation = self.identity_reservation(id)?.ok_or_else(uncertain)?;
        reservation.retiring = true;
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
