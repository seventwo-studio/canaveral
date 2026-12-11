//! Two macOS facts the native host needs have no safe binding: a
//! descriptor's extended ACL and the vnode of the running executable. Each
//! call below passes only an owned descriptor or a stack buffer of the exact
//! size the kernel fills, and every returned ACL is freed on drop.
#![allow(unsafe_code)]

use std::{
    ffi::{c_int, c_void},
    io,
    mem::{size_of, MaybeUninit},
    os::{
        fd::{AsFd, AsRawFd},
        unix::ffi::OsStringExt,
    },
    path::PathBuf,
    ptr,
};

type AclHandle = *mut c_void;

/// `ACL_TYPE_EXTENDED` from `<sys/acl.h>`.
const ACL_TYPE_EXTENDED: c_int = 0x0000_0100;
const ACL_FIRST_ENTRY: c_int = 0;
const ACL_NEXT_ENTRY: c_int = -1;
const ACL_EXTENDED_ALLOW: c_int = 1;
/// Permissions that let the grantee change a directory's entries, a file's
/// contents, or either's attributes, owner, mode or ACL: `ACL_WRITE_DATA`
/// (`ACL_ADD_FILE`), `ACL_DELETE`, `ACL_APPEND_DATA` (`ACL_ADD_SUBDIRECTORY`),
/// `ACL_DELETE_CHILD`, `ACL_WRITE_ATTRIBUTES`, `ACL_WRITE_EXTATTRIBUTES`,
/// `ACL_WRITE_SECURITY` and `ACL_CHANGE_OWNER`.
const WRITE_PERMISSIONS: [c_int; 8] = [
    1 << 2,
    1 << 4,
    1 << 5,
    1 << 6,
    1 << 8,
    1 << 10,
    1 << 12,
    1 << 13,
];

extern "C" {
    fn acl_get_fd_np(fd: c_int, kind: c_int) -> AclHandle;
    fn acl_get_entry(acl: AclHandle, entry_id: c_int, entry: *mut AclHandle) -> c_int;
    fn acl_get_tag_type(entry: AclHandle, tag: *mut c_int) -> c_int;
    fn acl_get_permset(entry: AclHandle, permset: *mut AclHandle) -> c_int;
    fn acl_get_perm_np(permset: AclHandle, permission: c_int) -> c_int;
    fn acl_free(object: *mut c_void) -> c_int;
}

struct Acl(AclHandle);

impl Drop for Acl {
    fn drop(&mut self) {
        // SAFETY: the handle came from acl_get_fd_np and is freed once.
        unsafe { acl_free(self.0) };
    }
}

/// Whether any allow entry of the descriptor's ACL grants a write permission.
/// Deny entries only remove access and are accepted.
pub(super) fn acl_grants_write(fd: impl AsFd) -> io::Result<bool> {
    // SAFETY: the descriptor is open for the duration of the call.
    let handle = unsafe { acl_get_fd_np(fd.as_fd().as_raw_fd(), ACL_TYPE_EXTENDED) };
    if handle.is_null() {
        let error = io::Error::last_os_error();
        return match error.raw_os_error() {
            Some(libc::ENOENT) => Ok(false),
            _ => Err(error),
        };
    }
    let acl = Acl(handle);
    let mut id = ACL_FIRST_ENTRY;
    loop {
        let mut entry = ptr::null_mut();
        // SAFETY: acl is a live ACL and entry is a valid out pointer. The
        // only failure is EINVAL past the last entry.
        if unsafe { acl_get_entry(acl.0, id, &mut entry) } != 0 {
            return Ok(false);
        }
        id = ACL_NEXT_ENTRY;
        let mut tag = 0;
        // SAFETY: entry belongs to acl, which outlives this iteration.
        if unsafe { acl_get_tag_type(entry, &mut tag) } != 0 {
            return Err(io::Error::last_os_error());
        }
        if tag != ACL_EXTENDED_ALLOW {
            continue;
        }
        let mut permissions = ptr::null_mut();
        // SAFETY: as above.
        if unsafe { acl_get_permset(entry, &mut permissions) } != 0 {
            return Err(io::Error::last_os_error());
        }
        for permission in WRITE_PERMISSIONS {
            // SAFETY: permissions belongs to entry.
            match unsafe { acl_get_perm_np(permissions, permission) } {
                0 => {}
                1 => return Ok(true),
                _ => return Err(io::Error::last_os_error()),
            }
        }
    }
}

/// `PROC_PIDREGIONPATHINFO` from `<sys/proc_info.h>`.
const PROC_PIDREGIONPATHINFO: c_int = 8;

/// `struct proc_regioninfo` from `<sys/proc_info.h>`.
#[repr(C)]
#[derive(Clone, Copy)]
struct RegionInfo {
    protection: u32,
    max_protection: u32,
    inheritance: u32,
    flags: u32,
    offset: u64,
    behavior: u32,
    user_wired_count: u32,
    user_tag: u32,
    pages_resident: u32,
    pages_shared_now_private: u32,
    pages_swapped_out: u32,
    pages_dirtied: u32,
    ref_count: u32,
    shadow_depth: u32,
    share_mode: u32,
    private_pages_resident: u32,
    shared_pages_resident: u32,
    obj_id: u32,
    depth: u32,
    address: u64,
    size: u64,
}

/// `struct proc_regionwithpathinfo` from `<sys/proc_info.h>`.
#[repr(C)]
#[derive(Clone, Copy)]
struct RegionWithPath {
    region: RegionInfo,
    vnode: libc::vnode_info_path,
}

pub(super) struct RunningImage {
    pub device: u32,
    pub inode: u64,
    pub path: PathBuf,
}

/// The vnode the kernel has mapped at this function's code, which is the
/// running executable, and the kernel's current name for it.
pub(super) fn running_image() -> io::Result<RunningImage> {
    let address = running_image as fn() -> io::Result<RunningImage> as usize as u64;
    let size = size_of::<RegionWithPath>() as c_int;
    let mut info = MaybeUninit::<RegionWithPath>::zeroed();
    // SAFETY: the buffer is writable and exactly `size` bytes long.
    let written = unsafe {
        libc::proc_pidinfo(
            std::process::id() as c_int,
            PROC_PIDREGIONPATHINFO,
            address,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if written != size {
        return Err(if written <= 0 {
            io::Error::last_os_error()
        } else {
            io::Error::other("short process region report")
        });
    }
    // SAFETY: zeroed is a valid value of these plain C structs, and the
    // kernel filled all of it.
    let info = unsafe { info.assume_init() };
    let region = info.region;
    if address < region.address || address - region.address >= region.size {
        return Err(io::Error::other(
            "the executable region does not contain this code",
        ));
    }
    let path: Vec<u8> = info
        .vnode
        .vip_path
        .iter()
        .flatten()
        .map(|byte| *byte as u8)
        .take_while(|byte| *byte != 0)
        .collect();
    if path.first() != Some(&b'/') {
        return Err(io::Error::other("the running executable has no path"));
    }
    let stat = info.vnode.vip_vi.vi_stat;
    Ok(RunningImage {
        device: stat.vst_dev,
        inode: stat.vst_ino,
        path: PathBuf::from(std::ffi::OsString::from_vec(path)),
    })
}
