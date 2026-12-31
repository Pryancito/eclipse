//! The kernel configuration a program reads in `/proc/config.gz`.
//!
//! Test suites decide from it what to run: LTP's `tst_kconfig_check` reads
//! `CONFIG_*` options before a test with `.needs_kconfigs`, and with no
//! configuration anywhere the test breaks (`TBROK "Cannot parse kernel
//! .config"`) instead of running or saying it does not apply. A program that
//! ships with Eclipse cannot carry a `.config` of Linux's, so the kernel
//! says its own.
//!
//! **Only what Eclipse really has.** An option said here is a promise: a
//! test that needs it runs, and fails if it is not true. So every line below
//! names what backs it, and what Eclipse has in part only (keys without
//! `add_key`, cgroup limits that are kept but not enforced, `swapon` with no
//! swap) is left out, which is
//! "not set" to whoever reads it. A feature that lands adds its line here
//! with it.
//!
//! Every option is built in (`=y`): Eclipse has no modules.

use alloc::string::String;
use alloc::vec::Vec;

/// `(option, what in Eclipse backs it)`, for every architecture.
const COMMON: &[(&str, &str)] = &[
    ("CONFIG_64BIT", "all three architectures are 64-bit"),
    ("CONFIG_MMU", "paged address spaces"),
    ("CONFIG_SMP", "several CPUs"),
    ("CONFIG_MULTIUSER", "uids, gids, capabilities"),
    ("CONFIG_ADVISE_SYSCALLS", "madvise, fadvise64"),
    ("CONFIG_FUTEX", "futex"),
    ("CONFIG_FUTEX_PI", "FUTEX_LOCK_PI and friends"),
    ("CONFIG_EPOLL", "epoll_*"),
    ("CONFIG_SIGNALFD", "signalfd"),
    ("CONFIG_TIMERFD", "timerfd_*"),
    ("CONFIG_EVENTFD", "eventfd2"),
    (
        "CONFIG_AIO",
        "io_setup, io_submit, io_getevents (linux-syscall file/aio.rs)",
    ),
    ("CONFIG_INOTIFY_USER", "inotify_*"),
    (
        "CONFIG_FANOTIFY",
        "fanotify_init, fanotify_mark (fs/fanotify)",
    ),
    (
        "CONFIG_FANOTIFY_ACCESS_PERMISSIONS",
        "FAN_OPEN_PERM, FAN_ACCESS_PERM (fanotify/perm.rs)",
    ),
    ("CONFIG_DNOTIFY", "F_NOTIFY (fs/dnotify.rs)"),
    ("CONFIG_SYSVIPC", "msg*, sem*, shm*"),
    ("CONFIG_POSIX_MQUEUE", "mq_* (linux-object ipc)"),
    ("CONFIG_SYSCTL", "/proc/sys"),
    ("CONFIG_PROC_FS", "/proc"),
    ("CONFIG_PROC_SYSCTL", "/proc/sys"),
    ("CONFIG_SYSFS", "/sys"),
    ("CONFIG_DEVTMPFS", "/dev"),
    ("CONFIG_TMPFS", "tmpfs"),
    (
        "CONFIG_QUOTA",
        "disk quota on ext4 (fs/quota.rs, vendor/ext4-rs quota.rs)",
    ),
    (
        "CONFIG_QUOTACTL",
        "quotactl (linux-syscall file/file/quotactl.rs)",
    ),
    (
        "CONFIG_QFMT_V2",
        "the vfsv0/vfsv1 quota file format (vendor/ext4-rs quota.rs)",
    ),
    ("CONFIG_QUOTA_TREE", "the quota file's radix tree"),
    (
        "CONFIG_TMPFS_XATTR",
        "xattrs of a tmpfs inode (rcore-fs-ramfs)",
    ),
    ("CONFIG_NAMESPACES", "unshare, setns, clone"),
    ("CONFIG_UTS_NS", "CLONE_NEWUTS"),
    ("CONFIG_IPC_NS", "CLONE_NEWIPC"),
    ("CONFIG_USER_NS", "CLONE_NEWUSER"),
    ("CONFIG_PID_NS", "CLONE_NEWPID"),
    ("CONFIG_NET_NS", "CLONE_NEWNET (net/netns.rs)"),
    ("CONFIG_CGROUPS", "cgroup2 (linux-object cgroup)"),
    ("CONFIG_CGROUP_PIDS", "pids.max"),
    ("CONFIG_SECCOMP", "seccomp, PR_SET_SECCOMP"),
    ("CONFIG_SECCOMP_FILTER", "SECCOMP_SET_MODE_FILTER"),
    ("CONFIG_BPF_SYSCALL", "bpf (crate ebpf)"),
    ("CONFIG_SECURITY_LANDLOCK", "landlock_*"),
    ("CONFIG_COREDUMP", "core dumps, core_pattern"),
    ("CONFIG_BSD_PROCESS_ACCT", "acct"),
    ("CONFIG_BSD_PROCESS_ACCT_V3", "acct records of version 3"),
    ("CONFIG_NET", "sockets"),
    ("CONFIG_INET", "IPv4 (the stack process)"),
    ("CONFIG_IPV6", "IPv6 (the stack process)"),
    ("CONFIG_UNIX", "AF_UNIX"),
    ("CONFIG_PACKET", "AF_PACKET"),
    ("CONFIG_TUN", "/dev/net/tun (net/tun.rs)"),
    ("CONFIG_RDS", "AF_RDS (net/rds.rs)"),
    (
        "CONFIG_RDS_TCP",
        "its TCP transport, between sockets of this machine",
    ),
    ("CONFIG_BLK_DEV_LOOP", "/dev/loop-control, /dev/loopN"),
    ("CONFIG_KVM", "/dev/kvm"),
    (
        "CONFIG_TRACING",
        "tracefs and kprobe events (fs/tracefs.rs, kprobe/)",
    ),
    (
        "CONFIG_IO_URING",
        "io_uring_setup, io_uring_enter (linux-syscall file/io_uring.rs)",
    ),
    (
        "CONFIG_TIME_NS",
        "CLONE_NEWTIME, /proc/<pid>/timens_offsets",
    ),
    (
        "CONFIG_CHECKPOINT_RESTORE",
        "/proc/sys/kernel/ns_last_pid and the checkpoint files of /proc",
    ),
];

#[cfg(target_arch = "x86_64")]
const ARCH: &[(&str, &str)] = &[("CONFIG_X86", "x86"), ("CONFIG_X86_64", "x86_64")];
#[cfg(target_arch = "aarch64")]
const ARCH: &[(&str, &str)] = &[("CONFIG_ARM64", "aarch64")];
#[cfg(target_arch = "riscv64")]
const ARCH: &[(&str, &str)] = &[("CONFIG_RISCV", "riscv64")];
#[cfg(not(any(
    target_arch = "x86_64",
    target_arch = "aarch64",
    target_arch = "riscv64"
)))]
const ARCH: &[(&str, &str)] = &[];

/// The configuration as a `.config` reads.
pub fn text() -> String {
    let mut s = String::from(
        "#\n# Eclipse OS kernel configuration: the options of Linux's that it has.\n#\n",
    );
    for (name, _) in ARCH.iter().chain(COMMON) {
        s.push_str(name);
        s.push_str("=y\n");
    }
    s
}

/// [`text`] compressed as `/proc/config.gz` holds it.
pub fn gz() -> Vec<u8> {
    gzip_stored(text().as_bytes())
}

/// `data` as a gzip member whose deflate stream is stored blocks: no
/// compression, which every `zcat` reads and which needs no compressor in
/// the kernel. The text is a few kilobytes.
fn gzip_stored(data: &[u8]) -> Vec<u8> {
    // ID1 ID2, CM = deflate, no flags, no mtime, no extra flags, OS = Unix.
    let mut out = Vec::with_capacity(data.len() + data.len() / 65535 * 5 + 28);
    out.extend_from_slice(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3]);
    let mut blocks = data.chunks(0xffff).peekable();
    if blocks.peek().is_none() {
        out.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
    }
    while let Some(block) = blocks.next() {
        // BFINAL on the last, BTYPE 00, then LEN and its complement.
        out.push(u8::from(blocks.peek().is_none()));
        let len = block.len() as u16;
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(block);
    }
    out.extend_from_slice(&crc32(data).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

/// The CRC-32 of gzip (IEEE 802.3, reflected, polynomial `0xedb88320`).
fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::convert::TryInto;

    /// Inflate a member of stored blocks, checking every field a reader
    /// checks: magic, method, each block's length against its complement,
    /// the CRC and the size.
    fn gunzip_stored(gz: &[u8]) -> Vec<u8> {
        assert_eq!(&gz[..4], &[0x1f, 0x8b, 8, 0]);
        let mut at = 10;
        let mut out = Vec::new();
        loop {
            let head = gz[at];
            assert_eq!(head & 6, 0, "a stored block");
            let len = u16::from_le_bytes([gz[at + 1], gz[at + 2]]);
            let nlen = u16::from_le_bytes([gz[at + 3], gz[at + 4]]);
            assert_eq!(len, !nlen);
            at += 5;
            out.extend_from_slice(&gz[at..at + len as usize]);
            at += len as usize;
            if head & 1 == 1 {
                break;
            }
        }
        let crc = u32::from_le_bytes(gz[at..at + 4].try_into().unwrap());
        let size = u32::from_le_bytes(gz[at + 4..at + 8].try_into().unwrap());
        assert_eq!(crc, crc32(&out));
        assert_eq!(size as usize, out.len());
        assert_eq!(at + 8, gz.len());
        out
    }

    #[test]
    fn the_crc_is_gzips() {
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
    }

    #[test]
    fn what_zcat_reads_back_is_the_text() {
        assert_eq!(gunzip_stored(&gz()), text().as_bytes());
        assert_eq!(gunzip_stored(&gzip_stored(b"")), b"");
        let big: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
        assert_eq!(gunzip_stored(&gzip_stored(&big)), big);
    }

    /// LTP's parser (`kconfig_parse_line`): `NAME=y` per line, `#` lines
    /// ignored, every option once.
    #[test]
    fn every_option_is_one_line_of_its_own() {
        let t = text();
        let mut seen = alloc::collections::BTreeSet::new();
        for line in t.lines().filter(|l| !l.starts_with('#')) {
            let name = line.strip_suffix("=y").expect(line);
            assert!(
                name.starts_with("CONFIG_") && !name.contains(' '),
                "{}",
                line
            );
            assert!(seen.insert(name), "{} twice", name);
        }
        for name in ["CONFIG_RDS", "CONFIG_RDS_TCP", "CONFIG_MMU"] {
            assert!(seen.contains(name), "{}", name);
        }
    }

    /// What Eclipse has only in part is not said: a test that needs it would
    /// run and fail on what is missing.
    #[test]
    fn what_eclipse_lacks_is_not_said() {
        let t = text();
        for absent in [
            "CONFIG_KEYS=",
            "CONFIG_SWAP=",
            "CONFIG_MEMCG=",
            "CONFIG_CFS_BANDWIDTH=",
            "CONFIG_USERFAULTFD=",
            "CONFIG_HUGETLBFS=",
            "CONFIG_NUMA=",
            "CONFIG_MODULES=",
        ] {
            assert!(!t.contains(absent), "{}", absent);
        }
    }
}
