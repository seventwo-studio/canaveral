use crate::{ContainerSpec, Error};
use serde_json::json;

pub(super) const SPEC_TYPE: &str = "types.containerd.io/opencontainers/runtime-spec/1/Spec";
pub(super) const OWNER: &str = "canaveral.execution";

pub(super) fn spec(member: &ContainerSpec, id: &str, owner: &str) -> Result<Vec<u8>, Error> {
    let environment: Vec<_> = member
        .environment
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    // Allow ordinary application I/O, memory, process and thread operations.
    // Administrative interfaces (including namespace changes, mounting, BPF,
    // ptrace, keyrings and kernel modules) are denied by default.
    let syscalls: &[&str] = &[
        "access",
        "arch_prctl",
        "bind",
        "brk",
        "capget",
        "chdir",
        "clock_gettime",
        "clock_nanosleep",
        "close",
        "close_range",
        "connect",
        "dup",
        "dup2",
        "dup3",
        "epoll_create1",
        "epoll_ctl",
        "epoll_pwait",
        "epoll_pwait2",
        "epoll_wait",
        "eventfd2",
        "execve",
        "execveat",
        "exit",
        "exit_group",
        "faccessat",
        "faccessat2",
        "fcntl",
        "fstat",
        "fstatfs",
        "futex",
        "getcwd",
        "getdents64",
        "getegid",
        "geteuid",
        "getgid",
        "getgroups",
        "getpeername",
        "getpgid",
        "getpid",
        "getppid",
        "getrandom",
        "getrlimit",
        "getrusage",
        "getsockname",
        "getsockopt",
        "gettid",
        "gettimeofday",
        "getuid",
        "ioctl",
        "kill",
        "listen",
        "lseek",
        "madvise",
        "membarrier",
        "mmap",
        "mprotect",
        "mremap",
        "munmap",
        "nanosleep",
        "newfstatat",
        "openat",
        "pipe2",
        "poll",
        "ppoll",
        "pread64",
        "prlimit64",
        "pselect6",
        "pwrite64",
        "read",
        "readlink",
        "readlinkat",
        "readv",
        "recvfrom",
        "recvmmsg",
        "recvmsg",
        "restart_syscall",
        "rseq",
        "rt_sigaction",
        "rt_sigpending",
        "rt_sigprocmask",
        "rt_sigreturn",
        "rt_sigsuspend",
        "rt_sigtimedwait",
        "sched_getaffinity",
        "sched_yield",
        "select",
        "sendmmsg",
        "sendmsg",
        "sendto",
        "set_robust_list",
        "set_tid_address",
        "setpgid",
        "setsid",
        "setsockopt",
        "shutdown",
        "sigaltstack",
        "socket",
        "socketpair",
        "stat",
        "statfs",
        "statx",
        "sysinfo",
        "tgkill",
        "umask",
        "uname",
        "wait4",
        "waitid",
        "write",
        "writev",
        "accept",
        "accept4",
    ];
    let namespaces: Vec<_> = ["pid", "network", "ipc", "uts", "mount", "cgroup"]
        .into_iter()
        .map(|kind| json!({"type":kind}))
        .collect();
    let value = json!({
        "ociVersion": "1.1.0",
        "process": {
            "terminal": false, "user": {"uid": 65534, "gid": 65534},
            "args": member.command, "env": environment, "cwd": "/",
            "noNewPrivileges": true,
            "capabilities": {"bounding":[],"effective":[],"inheritable":[],"permitted":[],"ambient":[]}
        },
        "root": {"path":"rootfs", "readonly":true},
        "hostname": "container",
        "mounts": [
            {"destination":"/proc","type":"proc","source":"proc","options":["nosuid","noexec","nodev"]},
            {"destination":"/dev","type":"tmpfs","source":"tmpfs","options":["nosuid","noexec","mode=755","size=65536k"]},
            {"destination":"/tmp","type":"tmpfs","source":"tmpfs","options":["nosuid","noexec","nodev","mode=1777","size=65536k"]}
        ],
        "linux": {
            "namespaces": namespaces,
            "cgroupsPath": format!("/{id}"),
            "resources": {
                "devices": [{"allow":false,"access":"rwm"}],
                "cpu":{"quota":u64::from(member.limits.cpu_millis)*100,"period":100000},
                "memory":{"limit":member.limits.memory_bytes,"swap":member.limits.memory_bytes},
                "pids":{"limit":member.limits.processes}
            },
            "maskedPaths":["/proc/acpi","/proc/kcore","/proc/keys","/proc/latency_stats","/proc/timer_list","/proc/scsi"],
            "readonlyPaths":["/proc/asound","/proc/bus","/proc/fs","/proc/irq","/proc/sys","/proc/sysrq-trigger"],
            "seccomp": {
                "defaultAction":"SCMP_ACT_ERRNO",
                "syscalls":[
                    {"names":syscalls,"action":"SCMP_ACT_ALLOW"},
                    {"names":["clone"],"action":"SCMP_ACT_ALLOW",
                     "args":[{"index":0,"value":0x7e02_0080_u64,"valueTwo":0,"op":"SCMP_CMP_MASKED_EQ"}]},
                    {"names":["clone3"],"action":"SCMP_ACT_ERRNO","errnoRet":38}
                ]
            }
        },
        "annotations": {OWNER: owner, "canaveral.network": "isolated-placeholder"}
    });
    serde_json::to_vec(&value).map_err(|_| Error::EngineUnavailable)
}
