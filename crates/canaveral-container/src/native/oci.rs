use crate::{ContainerSpec, Error};
use serde_json::json;

#[cfg(target_os = "linux")]
pub(crate) const SPEC_TYPE: &str = "types.containerd.io/opencontainers/runtime-spec/1/Spec";
pub(super) const OWNER: &str = "canaveral.execution";

pub(super) fn spec(member: &ContainerSpec, cgroup: &str, owner: &str) -> Result<Vec<u8>, Error> {
    let architecture = match std::env::consts::ARCH {
        "x86_64" => "SCMP_ARCH_X86_64",
        "aarch64" => "SCMP_ARCH_AARCH64",
        _ => return Err(Error::EngineUnavailable),
    };
    let environment: Vec<_> = member
        .environment
        .iter()
        .map(|(key, value)| format!("{key}={value}"))
        .collect();
    // Moby's Apache-2.0 default is a compatibility reference. This list is a
    // deliberately smaller independent allowlist. See the crate contract.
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
        "fallocate",
        "fdatasync",
        "ftruncate",
        "fsync",
        "mkdir",
        "mkdirat",
        "renameat",
        "renameat2",
        "rmdir",
        "sched_setaffinity",
        "unlink",
        "unlinkat",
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
            "noNewPrivileges": true, "oomScoreAdj": 1000,
            "rlimits": [
                {"type":"RLIMIT_CORE","hard":0,"soft":0},
                {"type":"RLIMIT_NOFILE","hard":1024,"soft":1024}
            ],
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
            "cgroupsPath": cgroup,
            "resources": {
                "devices": [{"allow":false,"access":"rwm"}],
                "cpu":{"quota":u64::from(member.limits.cpu_millis)*100,"period":100000},
                "memory":{"limit":member.limits.memory_bytes,"swap":member.limits.memory_bytes},
                "pids":{"limit":member.limits.processes}
            },
            "maskedPaths":["/proc/acpi","/proc/kcore","/proc/keys","/proc/latency_stats","/proc/timer_list","/proc/scsi","/proc/sched_debug","/proc/timer_stats","/proc/interrupts","/proc/uptime","/sys/firmware"],
            "readonlyPaths":["/proc/asound","/proc/bus","/proc/fs","/proc/irq","/proc/sys","/proc/sysrq-trigger"],
            "seccomp": {
                "defaultAction":"SCMP_ACT_ERRNO",
                "architectures":[architecture],
                "syscalls":[
                    {"names":syscalls,"action":"SCMP_ACT_ALLOW"},
                    {"names":["clone"],"action":"SCMP_ACT_ALLOW",
                     "args":[{"index":0,"value":0x7e02_0080_u64,"valueTwo":0,"op":"SCMP_CMP_MASKED_EQ"}]},
                    {"names":["clone3"],"action":"SCMP_ACT_ERRNO","errnoRet":38},
                    {"names":["socket","socketpair"],"action":"SCMP_ACT_ALLOW",
                     "args":[{"index":0,"value":1,"op":"SCMP_CMP_EQ"}]},
                    {"names":["socket"],"action":"SCMP_ACT_ALLOW",
                     "args":[{"index":0,"value":2,"op":"SCMP_CMP_EQ"}]},
                    {"names":["socket"],"action":"SCMP_ACT_ALLOW",
                     "args":[{"index":0,"value":10,"op":"SCMP_CMP_EQ"}]},
                    {"names":["prctl"],"action":"SCMP_ACT_ALLOW",
                     "args":[{"index":0,"value":15,"op":"SCMP_CMP_EQ"}]},
                    {"names":["prctl"],"action":"SCMP_ACT_ALLOW",
                     "args":[{"index":0,"value":16,"op":"SCMP_CMP_EQ"}]},
                    {"names":["prctl"],"action":"SCMP_ACT_ALLOW",
                     "args":[{"index":0,"value":39,"op":"SCMP_CMP_EQ"}]}
                ]
            }
        },
        "annotations": {OWNER: owner, "canaveral.network": "isolated-placeholder"}
    });
    serde_json::to_vec(&value).map_err(|_| Error::EngineUnavailable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Limits;
    use serde_json::Value;

    fn member() -> ContainerSpec {
        ContainerSpec {
            name: "fixture".to_owned().try_into().unwrap(),
            image: format!("registry.example/test@sha256:{}", "a".repeat(64))
                .try_into()
                .unwrap(),
            command: vec!["/bin/process".into(), "fixture".into()],
            environment: [("LANG".into(), "C".into())].into(),
            limits: Limits {
                cpu_millis: 500,
                memory_bytes: 32 << 20,
                processes: 32,
            },
            volumes: Vec::new(),
            ports: Vec::new(),
            secrets: Vec::new(),
        }
    }

    fn actual(member: &ContainerSpec) -> Value {
        serde_json::from_slice(
            &spec(
                member,
                "/canaveral-fixture/r-fixture/member",
                "execution-fixture",
            )
            .unwrap(),
        )
        .unwrap()
    }

    #[test]
    fn oci_golden() {
        let actual = actual(&member());
        let mut expected: Value =
            serde_json::from_str(include_str!("../../tests/fixtures/oci.json")).unwrap();
        if cfg!(target_arch = "aarch64") {
            expected["linux"]["seccomp"]["architectures"] = json!(["SCMP_ARCH_AARCH64"]);
        }
        assert_eq!(actual, expected);
    }

    #[test]
    fn oci_limits_and_syscalls_are_deny_by_default() {
        for processes in [1, 32, 65536] {
            let mut member = member();
            member.limits.processes = processes;
            let value = actual(&member);
            let process = &value["process"];
            assert_eq!(process["noNewPrivileges"], true);
            assert_eq!(process["oomScoreAdj"], 1000);
            assert_eq!(process["user"]["uid"], 65534);
            assert!(process["capabilities"]
                .as_object()
                .unwrap()
                .values()
                .all(|list| list.as_array().unwrap().is_empty()));
            for (name, cap) in [("RLIMIT_CORE", 0), ("RLIMIT_NOFILE", 1024)] {
                assert!(process["rlimits"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|entry| entry["type"] == name
                        && entry["soft"] == cap
                        && entry["hard"] == cap));
            }
            assert_eq!(process["rlimits"].as_array().unwrap().len(), 2);
            assert_eq!(value["root"]["readonly"], true);
            assert_eq!(value["linux"]["resources"]["pids"]["limit"], processes);
            assert_eq!(
                value["linux"]["resources"]["memory"]["limit"],
                value["linux"]["resources"]["memory"]["swap"]
            );
            for masked in [
                "/proc/kcore",
                "/proc/sched_debug",
                "/proc/timer_stats",
                "/proc/interrupts",
                "/proc/uptime",
                "/sys/firmware",
            ] {
                assert!(value["linux"]["maskedPaths"]
                    .as_array()
                    .unwrap()
                    .contains(&Value::from(masked)));
            }
            assert_eq!(value["linux"]["seccomp"]["defaultAction"], "SCMP_ACT_ERRNO");
            let allow: Vec<_> = value["linux"]["seccomp"]["syscalls"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|rule| rule["action"] == "SCMP_ACT_ALLOW")
                .collect();
            for forbidden in [
                "unshare",
                "mount",
                "setns",
                "bpf",
                "ptrace",
                "io_uring_setup",
                "mknod",
                "mknodat",
            ] {
                assert!(!allow.iter().any(|rule| rule["names"]
                    .as_array()
                    .unwrap()
                    .contains(&Value::from(forbidden))));
            }
            for (name, wanted) in [
                ("socket", vec![1, 2, 10]),
                ("socketpair", vec![1]),
                ("prctl", vec![15, 16, 39]),
            ] {
                let mut selected = Vec::new();
                for rule in &allow {
                    if rule["names"]
                        .as_array()
                        .unwrap()
                        .contains(&Value::from(name))
                    {
                        let args = rule["args"]
                            .as_array()
                            .expect("sensitive syscall was allowed unconditionally");
                        assert_eq!(args.len(), 1);
                        assert_eq!(args[0]["index"], 0);
                        assert_eq!(args[0]["op"], "SCMP_CMP_EQ");
                        selected.push(args[0]["value"].as_i64().unwrap());
                    }
                }
                assert_eq!(selected, wanted, "{name}");
            }
        }
    }
}
