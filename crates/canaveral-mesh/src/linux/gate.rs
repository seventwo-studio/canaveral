#![allow(unsafe_code)]

use super::{context, program, wire};
use crate::{AppliedRevision, Gate, MAX_REGISTRATIONS};
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

const MAP_CREATE: u32 = 0;
const MAP_LOOKUP: u32 = 1;
const MAP_UPDATE: u32 = 2;
const MAP_DELETE: u32 = 3;
const MAP_NEXT: u32 = 4;
const PROG_LOAD: u32 = 5;
const OBJ_PIN: u32 = 6;
const OBJ_GET: u32 = 7;
const PROG_RUN: u32 = 10;
const OBJ_INFO: u32 = 15;
const PROG_QUERY: u32 = 16;
const LINK_CREATE: u32 = 28;
const TCX_LINK: u32 = 11;
use program::STATE_LEN;
const RELAY_LEN: usize = 16;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct State {
    pub deadline: u64,
    pub required: u64,
    pub epoch: u64,
    pub stamp: Option<AppliedRevision>,
    pub generation: u32,
}

impl State {
    fn encode(self) -> [u8; STATE_LEN] {
        let mut bytes = [0; STATE_LEN];
        put64(&mut bytes, 0, self.deadline);
        put64(&mut bytes, 8, self.epoch);
        if let Some(stamp) = self.stamp {
            put64(&mut bytes, 16, stamp.epoch);
            put64(&mut bytes, 24, stamp.revision);
            put32(&mut bytes, 44, 1);
        }
        put64(&mut bytes, 32, self.required);
        put32(&mut bytes, 40, self.generation);
        bytes
    }

    fn decode(bytes: &[u8; STATE_LEN]) -> io::Result<Self> {
        Ok(Self {
            deadline: wire::u64_at(bytes, 0)?,
            epoch: wire::u64_at(bytes, 8)?,
            stamp: match wire::u32_at(bytes, 44)? {
                0 => None,
                1 => Some(AppliedRevision {
                    epoch: wire::u64_at(bytes, 16)?,
                    revision: wire::u64_at(bytes, 24)?,
                }),
                _ => return Err(wire::malformed()),
            },
            required: wire::u64_at(bytes, 32)?,
            generation: wire::u32_at(bytes, 40)?,
        })
    }
}

pub struct KernelGate {
    directory: PathBuf,
    state_map: OwnedFd,
    renewal: OwnedFd,
    relay_map: OwnedFd,
    hooks: Vec<Hook>,
    #[cfg(all(test, feature = "linux-wire-tests"))]
    pub(super) pause_renewal: std::cell::Cell<bool>,
}

struct Hook {
    path: PathBuf,
    program_path: PathBuf,
    index: u32,
    attach_type: u32,
    mode: Option<program::Mode>,
    deny: OwnedFd,
    tag: [u8; 8],
    // These are never pinned or inherited. Death detaches the permit programs.
    permit: Option<OwnedFd>,
}

impl KernelGate {
    pub fn private_directory(directory: &Path) -> io::Result<()> {
        let metadata = fs::symlink_metadata(directory)?;
        // SAFETY: geteuid has no pointer arguments or side effects.
        if !metadata.is_dir()
            || metadata.uid() != unsafe { libc::geteuid() }
            || metadata.mode() & 0o777 != 0o700
        {
            return Err(io::Error::other(format!(
                "mesh pin directory {} must be owned by the service with mode 0700",
                directory.display()
            )));
        }
        Ok(())
    }

    pub fn preflight(directory: &Path, index: u32) -> io::Result<()> {
        Self::private_directory(directory)?;
        let path = CString::new(directory.as_os_str().as_bytes())?;
        // SAFETY: statfs writes this initialized result struct.
        let mut stat: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statfs(path.as_ptr(), &mut stat) } < 0 {
            return Err(io::Error::last_os_error());
        }
        if stat.f_type as u64 != 0xcafe4a11 {
            return Err(io::Error::other("mesh pin directory is not on bpffs"));
        }
        for attach_type in [program::INGRESS, program::EGRESS] {
            context(
                load(&program::deny(), attach_type),
                "probe mesh BPF program load (CAP_BPF and CAP_NET_ADMIN)",
            )?;
            context(
                query(index, attach_type),
                "probe mesh TCX query (Linux 6.6+ with TCX)",
            )?;
        }
        let probe = load(&program::deny(), 0)?;
        context(run_program(&probe, &[0; 64]), "probe mesh BPF_PROG_RUN")?;
        Ok(())
    }

    pub fn open(directory: &Path) -> io::Result<Self> {
        match fs::DirBuilder::new().mode(0o700).create(directory) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
        Self::private_directory(directory)?;
        let has_boundary = fs::read_dir(directory)?
            .collect::<Result<Vec<_>, _>>()?
            .iter()
            .any(|entry| entry.file_name() != "state" && entry.file_name() != "relay");
        if has_boundary && !directory.join("state").try_exists()? {
            return Err(io::Error::other(
                "mesh boundary pins survive without state; fence and reprovision the boundary",
            ));
        }
        let state_map = context(
            open_map(&directory.join("state"), STATE_LEN, 1),
            "open or create pinned BPF state map",
        )?;
        let relay_map = context(
            open_map(&directory.join("relay"), RELAY_LEN, MAX_REGISTRATIONS),
            "open or create pinned BPF relay map",
        )?;
        let renewal = context(
            load(&program::renew(state_map.as_raw_fd()), 0),
            "load mesh renewal commit program",
        )?;
        let this = Self {
            directory: directory.to_owned(),
            state_map,
            renewal,
            relay_map,
            hooks: Vec::new(),
            #[cfg(all(test, feature = "linux-wire-tests"))]
            pause_renewal: std::cell::Cell::new(false),
        };
        match this.state() {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound && !has_boundary => context(
                this.set_state(State::default()),
                "initialize BPF gate state",
            )?,
            Err(error) => return context(Err(error), "read BPF gate state"),
        }
        context(this.clear_relay(), "clear BPF relay permits")?;
        Ok(this)
    }

    pub fn protect(
        &mut self,
        label: &str,
        index: u32,
        attach_type: u32,
        mode: program::Mode,
    ) -> io::Result<()> {
        context(
            self.add_hook(label, index, attach_type, Some(mode)),
            format_args!("protect TCX hook {label} on ifindex {index}"),
        )
    }

    pub fn deny_host_ingress(&mut self, index: u32) -> io::Result<()> {
        context(
            self.add_hook("outside-host", index, program::INGRESS, None),
            format_args!("protect TCX outside bridge ingress on ifindex {index}"),
        )
    }

    fn add_hook(
        &mut self,
        label: &str,
        index: u32,
        attach_type: u32,
        mode: Option<program::Mode>,
    ) -> io::Result<()> {
        let path = self.directory.join(label);
        let program_path = self.directory.join(format!("{label}-prog"));
        let prog = load(&program::deny(), attach_type)?;
        let tag = info::<64>(&prog)?[8..16].try_into().unwrap();
        let deny = match object(&path, None) {
            Ok(fd) => fd,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !context(query(index, attach_type), "query empty TCX chain")?.is_empty() {
                    return Err(io::Error::other("foreign TCX program on mesh boundary"));
                }
                // With no attached link, a leftover program pin is safe to
                // replace in this private directory.
                unlink(&program_path)?;
                object(&program_path, Some(&prog))?;
                let link = context(
                    attach(&prog, index, attach_type, None),
                    "attach TCX deny link",
                )?;
                context(
                    object(&path, Some(&link)),
                    format_args!("pin TCX deny link {}", path.display()),
                )?;
                link
            }
            Err(error) => return Err(error),
        };
        let info = context(info::<64>(&deny), "read TCX deny link info")?;
        let id = wire::u32_at(&info, 4)?;
        if wire::u32_at(&info, 0)? != TCX_LINK
            || wire::u32_at(&info, 16)? != index
            || wire::u32_at(&info, 20)? != attach_type
            || context(query(index, attach_type), "verify pinned TCX deny chain")? != [id]
            || !expected_deny(&info, &program_path, &tag)?
        {
            return Err(io::Error::other("unexpected TCX links on mesh boundary"));
        }
        self.hooks.push(Hook {
            path,
            program_path,
            index,
            attach_type,
            mode,
            deny,
            tag,
            permit: None,
        });
        Ok(())
    }

    pub fn state(&self) -> io::Result<State> {
        let mut bytes = [0; STATE_LEN];
        map_bytes(MAP_LOOKUP, &self.state_map, 0, bytes.as_mut_ptr())?;
        State::decode(&bytes)
    }

    fn set_state(&self, state: State) -> io::Result<()> {
        let mut bytes = state.encode();
        map_bytes(MAP_UPDATE, &self.state_map, 0, bytes.as_mut_ptr())
    }

    pub fn close(&mut self) -> io::Result<()> {
        self.detach_permits();
        let mut state = self.state()?;
        state.deadline = 0;
        state.generation = advance(state.generation)?;
        self.set_state(state)
    }

    pub fn stamp(&mut self, stamp: Option<AppliedRevision>) -> io::Result<()> {
        let mut state = self.state()?;
        if state.deadline != 0 {
            return Err(io::Error::other("mesh admission is open"));
        }
        state.stamp = stamp;
        self.set_state(state)
    }

    pub fn open_grant(&mut self, gate: Gate) -> io::Result<()> {
        let mut state = self.state()?;
        if state.stamp.is_none() || state.deadline != 0 {
            return Err(io::Error::other(
                "mesh gate is not closed with an enforced stamp",
            ));
        }
        state.deadline =
            u64::try_from(gate.deadline.as_nanos()).map_err(|_| io::ErrorKind::InvalidInput)?;
        state.epoch = gate.epoch;
        state.required = gate.required_revision;
        let result = self.attach_permits().and_then(|()| self.set_state(state));
        if result.is_err() {
            self.detach_permits();
        }
        result
    }

    pub fn renew(&self, stamp: AppliedRevision, previous: Gate, next: Gate) -> io::Result<bool> {
        let mut state = self.state()?;
        if state.stamp != Some(stamp)
            || state.epoch != previous.epoch
            || u128::from(state.deadline) != previous.deadline.as_nanos()
            || state.required != previous.required_revision
        {
            return Err(io::Error::other("Linux mesh gate changed before renewal"));
        }
        let expected = state;
        #[cfg(all(test, feature = "linux-wire-tests"))]
        if self.pause_renewal.replace(false) {
            let until = previous.deadline + std::time::Duration::from_millis(50);
            let limit = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while super::native::boot_time()? < until {
                assert!(
                    std::time::Instant::now() < limit,
                    "renewal pause exceeded its fixture limit"
                );
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            println!("RENEWAL_PAUSE crossed old deadline before publication");
        }
        state.deadline =
            u64::try_from(next.deadline.as_nanos()).map_err(|_| io::ErrorKind::InvalidInput)?;
        state.required = next.required_revision;
        #[cfg(all(test, feature = "linux-wire-tests"))]
        if std::env::var("MESH_FIXTURE_MUTATION").as_deref() == Ok("late-renewal") {
            // Negative control: the earlier design, in which the caller's clock
            // sample decided and userspace published the extension afterwards.
            self.set_state(state)?;
            return Ok(true);
        }
        let committed = self.commit(expected, state)?;
        #[cfg(all(test, feature = "linux-wire-tests"))]
        if !committed {
            println!("RENEWAL_COMMIT refused expired");
        }
        Ok(committed)
    }

    /// Replaces `expected` with `next` in the kernel. The kernel reads its boot
    /// clock and replaces the value only while both deadlines are ahead of it,
    /// so a stall before this call cannot revive an expired grant. Returns
    /// false when a deadline has passed and the state is unchanged.
    pub(super) fn commit(&self, expected: State, next: State) -> io::Result<bool> {
        let frame = program::renewal_frame(&expected.encode(), &next.encode());
        let status = context(
            run_program(&self.renewal, &frame),
            "commit mesh renewal in kernel",
        )?;
        match status {
            program::RENEW_COMMITTED => Ok(true),
            program::RENEW_EXPIRED => Ok(false),
            program::RENEW_CHANGED => {
                Err(io::Error::other("Linux mesh gate changed during renewal"))
            }
            status if (status as i32) < 0 => Err(io::Error::from_raw_os_error(-(status as i32))),
            _ => Err(wire::malformed()),
        }
    }

    pub fn verify(&self) -> io::Result<()> {
        for (name, expected) in [("state", &self.state_map), ("relay", &self.relay_map)] {
            let current = object(&self.directory.join(name), None)?;
            if wire::u32_at(&info::<64>(&current)?, 4)? != wire::u32_at(&info::<64>(expected)?, 4)?
            {
                return Err(io::Error::other(format!("pinned mesh {name} map changed")));
            }
        }
        for hook in &self.hooks {
            let deny = info::<64>(&hook.deny)?;
            let deny_id = wire::u32_at(&deny, 4)?;
            let pinned = object(&hook.path, None)?;
            if wire::u32_at(&info::<64>(&pinned)?, 4)? != deny_id
                || !expected_deny(&deny, &hook.program_path, &hook.tag)?
            {
                return Err(io::Error::other("mesh TCX deny pin or program changed"));
            }
            let mut ids = Vec::new();
            if let Some(permit) = &hook.permit {
                ids.push(wire::u32_at(&info::<64>(permit)?, 4)?);
            }
            ids.push(deny_id);
            if query(hook.index, hook.attach_type)? != ids {
                return Err(io::Error::other("mesh TCX chain changed"));
            }
        }
        Ok(())
    }

    fn attach_permits(&mut self) -> io::Result<()> {
        for hook in &mut self.hooks {
            let id = wire::u32_at(&info::<64>(&hook.deny)?, 4)?;
            if query(hook.index, hook.attach_type)? != [id] {
                return Err(io::Error::other("mesh TCX deny link is not exclusive"));
            }
            let Some(mode) = hook.mode else {
                continue;
            };
            #[cfg(not(all(test, feature = "linux-wire-tests")))]
            let instructions =
                program::admit(mode, self.state_map.as_raw_fd(), self.relay_map.as_raw_fd());
            #[cfg(all(test, feature = "linux-wire-tests"))]
            let instructions = program::fixture_admit(
                mode,
                self.state_map.as_raw_fd(),
                self.relay_map.as_raw_fd(),
                hook.path.file_name().unwrap().to_str().unwrap(),
            );
            let prog = load(&instructions, hook.attach_type)?;
            let permit = attach(&prog, hook.index, hook.attach_type, Some(&hook.deny))?;
            let permit_id = wire::u32_at(&info::<64>(&permit)?, 4)?;
            if query(hook.index, hook.attach_type)? != [permit_id, id] {
                return Err(io::Error::other("invalid mesh TCX execution order"));
            }
            hook.permit = Some(permit);
        }
        Ok(())
    }

    fn detach_permits(&mut self) {
        for hook in &mut self.hooks {
            hook.permit = None;
        }
    }

    #[cfg(all(test, feature = "linux-wire-tests"))]
    pub(super) fn keep_permits_on_death(&self) -> io::Result<()> {
        for (index, hook) in self.hooks.iter().enumerate() {
            if let Some(permit) = &hook.permit {
                object(
                    &self.directory.join(format!("fixture-permit-{index}")),
                    Some(permit),
                )?;
            }
        }
        Ok(())
    }

    pub fn relay_permit(&self, mark: u32, generation: u32, deadline: u64) -> io::Result<()> {
        let mut bytes = [0; RELAY_LEN];
        put64(&mut bytes, 0, deadline);
        put32(&mut bytes, 8, generation);
        map_bytes(MAP_UPDATE, &self.relay_map, mark, bytes.as_mut_ptr())
    }

    pub fn revoke_relay(&self, mark: u32) -> io::Result<()> {
        match map_bytes(MAP_DELETE, &self.relay_map, mark, std::ptr::null_mut()) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    #[cfg(all(test, feature = "linux-wire-tests"))]
    pub(super) fn has_relay_permit(&self, mark: u32) -> io::Result<bool> {
        let mut bytes = [0; RELAY_LEN];
        match map_bytes(MAP_LOOKUP, &self.relay_map, mark, bytes.as_mut_ptr()) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn clear_relay(&self) -> io::Result<()> {
        for _ in 0..=MAX_REGISTRATIONS {
            let mut first = 0u32;
            let mut attributes = [0; 32];
            put32(&mut attributes, 0, self.relay_map.as_raw_fd() as u32);
            put64(&mut attributes, 16, &raw mut first as u64);
            match syscall(MAP_NEXT, &mut attributes) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error) => return Err(error),
                Ok(_) => self.revoke_relay(first)?,
            }
        }
        Err(io::Error::other("mesh relay map changed while opening"))
    }

    pub fn remove(&mut self) -> io::Result<()> {
        self.detach_permits();
        Self::remove_pins(&self.directory)?;
        self.hooks.clear();
        Ok(())
    }

    pub fn remove_overlay(&mut self) -> io::Result<()> {
        for label in ["overlay-in", "overlay-out"] {
            unlink(&self.directory.join(label))?;
            unlink(&self.directory.join(format!("{label}-prog")))?;
        }
        self.hooks.retain(|hook| {
            !hook
                .path
                .file_name()
                .is_some_and(|name| name == "overlay-in" || name == "overlay-out")
        });
        Ok(())
    }

    pub fn remove_pins(directory: &Path) -> io::Result<()> {
        match Self::private_directory(directory) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            result => result?,
        }
        for name in [
            "from-inside",
            "to-outside",
            "from-outside",
            "to-inside",
            "outside-host",
            "overlay-in",
            "overlay-out",
            "relay",
            "state",
            "probe-in",
            "probe-out",
        ] {
            unlink(&directory.join(name))?;
            unlink(&directory.join(format!("{name}-prog")))?;
        }
        fs::remove_dir(directory)
    }

    pub fn verify_boundary_detached(directory: &Path) -> io::Result<()> {
        match Self::private_directory(directory) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            result => result?,
        }
        for label in [
            "from-inside",
            "to-outside",
            "from-outside",
            "to-inside",
            "overlay-in",
            "overlay-out",
        ] {
            match object(&directory.join(label), None) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Ok(link) if wire::u32_at(&info::<64>(&link)?, 16)? == 0 => {}
                Ok(_) => {
                    return Err(io::Error::other(format!(
                        "cannot remove attached mesh pin {label}"
                    )))
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }
}

fn unlink(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result,
    }
}

fn advance(generation: u32) -> io::Result<u32> {
    let next = generation.checked_add(1).ok_or_else(wire::malformed)?;
    if next & program::RELAY_MARK != 0 {
        return Err(io::Error::other("mesh gate generation exhausted"));
    }
    Ok(next)
}

fn open_map(path: &Path, size: usize, entries: usize) -> io::Result<OwnedFd> {
    let fd = match object(path, None) {
        Ok(fd) => fd,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let mut attributes = [0; 72];
            put32(&mut attributes, 0, 1); // BPF_MAP_TYPE_HASH, atomic whole-value replacement
            put32(&mut attributes, 4, 4);
            put32(&mut attributes, 8, size as u32);
            put32(&mut attributes, 12, entries as u32);
            let fd = context(
                descriptor(MAP_CREATE, &mut attributes),
                "BPF_MAP_CREATE hash map",
            )?;
            context(
                object(path, Some(&fd)),
                format_args!("pin BPF hash map {}", path.display()),
            )?;
            fd
        }
        Err(error) => return Err(error),
    };
    let info = info::<64>(&fd)?;
    if [
        wire::u32_at(&info, 0)?,
        wire::u32_at(&info, 8)?,
        wire::u32_at(&info, 12)?,
        wire::u32_at(&info, 16)?,
    ] != [1, 4, size as u32, entries as u32]
    {
        return Err(io::Error::other("unexpected pinned mesh BPF map"));
    }
    Ok(fd)
}

fn object(path: &Path, pin: Option<&OwnedFd>) -> io::Result<OwnedFd> {
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut attributes = [0; 16];
    put64(&mut attributes, 0, path.as_ptr() as u64);
    if let Some(fd) = pin {
        put32(&mut attributes, 8, fd.as_raw_fd() as u32);
        syscall(OBJ_PIN, &mut attributes)?;
        return fd.try_clone();
    }
    descriptor(OBJ_GET, &mut attributes)
}

fn map_bytes(command: u32, fd: &OwnedFd, key: u32, value: *mut u8) -> io::Result<()> {
    let mut attributes = [0; 32];
    put32(&mut attributes, 0, fd.as_raw_fd() as u32);
    put64(&mut attributes, 8, &raw const key as u64);
    put64(&mut attributes, 16, value as u64);
    syscall(command, &mut attributes).map(|_| ())
}

fn info<const N: usize>(fd: &OwnedFd) -> io::Result<[u8; N]> {
    let mut output = [0u8; N];
    let mut attributes = [0; 16];
    put32(&mut attributes, 0, fd.as_raw_fd() as u32);
    put32(&mut attributes, 4, N as u32);
    put64(&mut attributes, 8, output.as_mut_ptr() as u64);
    syscall(OBJ_INFO, &mut attributes)?;
    Ok(output)
}

fn expected_deny(link: &[u8], path: &Path, tag: &[u8; 8]) -> io::Result<bool> {
    let fd = context(
        object(path, None),
        format_args!(
            "read verifier pin {}; reprovision an older boundary with the veth down",
            path.display()
        ),
    )?;
    let program = info::<64>(&fd)?;
    Ok(wire::u32_at(link, 8)? == wire::u32_at(&program, 4)? && program[8..16] == *tag)
}

fn query(index: u32, attach_type: u32) -> io::Result<Vec<u32>> {
    let mut programs = [0u32; 4];
    let mut ids = [0u32; 4];
    let mut attributes = [0; 64];
    put32(&mut attributes, 0, index);
    put32(&mut attributes, 4, attach_type);
    // The UAPI only emits link IDs when a program-ID array is supplied.
    put64(&mut attributes, 16, programs.as_mut_ptr() as u64);
    put32(&mut attributes, 24, ids.len() as u32);
    put64(&mut attributes, 40, ids.as_mut_ptr() as u64);
    syscall(PROG_QUERY, &mut attributes)?;
    let count = wire::u32_at(&attributes, 24)? as usize;
    ids.get(..count)
        .map(|ids| ids.to_vec())
        .ok_or_else(wire::malformed)
}

fn load(instructions: &[program::Instruction], attach_type: u32) -> io::Result<OwnedFd> {
    let mut log = vec![0u8; 16 * 1024];
    let mut attributes = [0; 72];
    put32(&mut attributes, 0, 3); // BPF_PROG_TYPE_SCHED_CLS
    put32(&mut attributes, 4, instructions.len() as u32);
    put64(&mut attributes, 8, instructions.as_ptr() as u64);
    put64(&mut attributes, 16, c"MIT".as_ptr() as u64);
    put32(&mut attributes, 24, 1);
    put32(&mut attributes, 28, log.len() as u32);
    put64(&mut attributes, 32, log.as_mut_ptr() as u64);
    put32(&mut attributes, 68, attach_type);
    descriptor(PROG_LOAD, &mut attributes).map_err(|error| {
        let end = log.iter().position(|byte| *byte == 0).unwrap_or(log.len());
        io::Error::other(format!(
            "load mesh TCX program: {error}: {}",
            String::from_utf8_lossy(&log[..end])
        ))
    })
}

fn attach(
    program: &OwnedFd,
    index: u32,
    attach_type: u32,
    before: Option<&OwnedFd>,
) -> io::Result<OwnedFd> {
    let mut attributes = [0; 32];
    put32(&mut attributes, 0, program.as_raw_fd() as u32);
    put32(&mut attributes, 4, index);
    put32(&mut attributes, 8, attach_type);
    if let Some(before) = before {
        put32(&mut attributes, 12, (1 << 3) | (1 << 13)); // BPF_F_BEFORE | BPF_F_LINK
        put32(&mut attributes, 16, before.as_raw_fd() as u32);
    }
    descriptor(LINK_CREATE, &mut attributes)
}

fn run_program(program: &OwnedFd, frame: &[u8]) -> io::Result<u32> {
    let mut attributes = [0; 40];
    put32(&mut attributes, 0, program.as_raw_fd() as u32);
    put32(&mut attributes, 8, frame.len() as u32);
    put64(&mut attributes, 16, frame.as_ptr() as u64);
    put32(&mut attributes, 32, 1); // repeat once
    syscall(PROG_RUN, &mut attributes)?;
    wire::u32_at(&attributes, 4)
}

fn put32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_ne_bytes());
}

fn put64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_ne_bytes());
}

fn syscall(command: u32, attributes: &mut [u8]) -> io::Result<libc::c_long> {
    // SAFETY: the command-specific UAPI buffer and all pointed-to data remain
    // valid for the duration of this synchronous syscall.
    let result = unsafe {
        libc::syscall(
            libc::SYS_bpf,
            command,
            attributes.as_mut_ptr(),
            attributes.len(),
        )
    };
    if result < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(result)
    }
}

fn descriptor(command: u32, attributes: &mut [u8]) -> io::Result<OwnedFd> {
    let fd = syscall(command, attributes)? as i32;
    // SAFETY: these commands return a newly owned descriptor on success.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

#[cfg(all(test, feature = "linux-wire-tests"))]
pub(super) fn probe_tcx(index: u32, attach_type: u32) -> io::Result<()> {
    let program = context(
        load(&program::deny(), attach_type),
        "load BPF SCHED_CLS program",
    )?;
    let link = context(
        attach(&program, index, attach_type, None),
        "create TCX link",
    )?;
    let link_id = wire::u32_at(&context(info::<64>(&link), "read TCX link info")?, 4)?;
    if context(query(index, attach_type), "query TCX link IDs")? != [link_id] {
        return Err(io::Error::other("TCX probe did not find its sole link"));
    }
    // The test runs on a dedicated veth, and the final link reference is local.
    drop(link);
    if !context(query(index, attach_type), "query TCX chain after link drop")?.is_empty() {
        return Err(io::Error::other(
            "TCX probe link survived dropping its descriptor",
        ));
    }
    Ok(())
}

#[cfg(all(test, feature = "linux-wire-tests"))]
pub(super) fn probe_pin_integrity(directory: &Path, index: u32) -> io::Result<()> {
    let mut gate = KernelGate::open(directory)?;
    gate.protect("probe-in", index, program::INGRESS, program::Mode::Release)?;
    fs::remove_file(directory.join("state"))?;
    let error = KernelGate::open(directory).err().ok_or_else(|| {
        io::Error::other("reinitialized a missing state pin with live boundary pins")
    })?;
    if !error.to_string().contains("survive without state") {
        return Err(error);
    }
    object(&directory.join("state"), Some(&gate.state_map))?;
    let pass = load(&program::fixture_pass(), program::INGRESS)?;
    let mut attributes = [0; 16];
    put32(&mut attributes, 0, gate.hooks[0].deny.as_raw_fd() as u32);
    put32(&mut attributes, 4, pass.as_raw_fd() as u32);
    syscall(29, &mut attributes)?; // BPF_LINK_UPDATE
    let mut restarted = KernelGate::open(directory)?;
    let error = restarted
        .protect("probe-in", index, program::INGRESS, program::Mode::Release)
        .expect_err("adopted a pinned link with a changed program");
    if !error.to_string().contains("unexpected TCX links") {
        return Err(error);
    }
    gate.remove()
}
