//! The `/proc/sys` files whose writes change a limit the kernel enforces
//! ([`crate::sysctl`] and the places named there): `kernel.pid_max`,
//! `kernel.printk`, `kernel.sched_rr_timeslice_ms`, `kernel.keys.*`,
//! `vm.overcommit_*`, `vm.min_free_kbytes`, `vm.panic_on_oom`,
//! `fs.nr_open`, `fs.pipe-max-size` and `fs.inotify.*`.
//!
//! A write out of range is `EINVAL` and changes nothing, as
//! `proc_dointvec_minmax` answers.

use super::*;
use crate::sysctl;

/// The first of the inode numbers the files take: one each, from here.
const FIRST_INODE: usize = 400;

fn lx(r: crate::error::LxResult<()>) -> Result<()> {
    r.map_err(|_| FsError::InvalidParam)
}

/// A writable file numbered `FIRST_INODE + slot`.
fn knob(slot: usize, generate: fn() -> String, store: fn(&str) -> Result<()>) -> Arc<dyn INode> {
    Arc::new(ProcSysWritableINode {
        inode: FIRST_INODE + slot,
        generate,
        store,
    })
}

// --- kernel ---------------------------------------------------------------

/// `kernel.pid_max` (301 to 4194304), the ceiling of the pids the pool
/// hands out from now on (LTP fork13 sets 32768).
pub(super) fn pid_max() -> Arc<dyn INode> {
    knob(
        0,
        || format!("{}\n", crate::process::pid_max()),
        |t| {
            let v = sysctl::parse_int_in(t, 301, 4_194_304).map_err(|_| FsError::InvalidParam)?;
            if zircon_object::object::set_pid_max(v as u32) {
                Ok(())
            } else {
                Err(FsError::InvalidParam)
            }
        },
    )
}

/// The files this module adds to `/proc/sys/kernel`, in listing order.
pub(super) const KERNEL_FILES: [&str; 3] = ["keys", "printk", "sched_rr_timeslice_ms"];

/// `/proc/sys/kernel/<name>` for a name of [`KERNEL_FILES`].
pub(super) fn kernel(name: &str) -> Option<Arc<dyn INode>> {
    Some(match name {
        "keys" => Arc::new(KeysDir),
        "printk" => knob(1, sysctl::printk_text, |t| lx(sysctl::set_printk(t))),
        // `sched_rr_handler`: milliseconds, any `int`; zero or less is the
        // default again.
        "sched_rr_timeslice_ms" => knob(
            2,
            || format!("{}\n", zircon_object::task::rr_timeslice_ns() / 1_000_000),
            |t| {
                let v = sysctl::parse_int_in(t, i32::MIN as i64, sysctl::INT_MAX)
                    .map_err(|_| FsError::InvalidParam)?;
                zircon_object::task::set_rr_timeslice_ms(v);
                Ok(())
            },
        ),
        _ => return None,
    })
}

/// `/proc/sys/kernel/keys`: the key quotas and the collector's delays.
struct KeysDir;

/// The directory's inode number; its files take the next six.
const KEYS_DIR_INODE: usize = FIRST_INODE + 20;

macro_rules! keys_knob {
    ($i:expr) => {
        knob(
            21 + $i,
            || format!("{}\n", sysctl::keys_value($i)),
            |t| lx(sysctl::set_keys_value($i, t)),
        )
    };
}

impl INode for KeysDir {
    fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
        Err(FsError::IsDir)
    }
    fn poll(&self) -> Result<PollStatus> {
        Ok(PollStatus {
            read: true,
            write: false,
            error: false,
            hangup: false,
        })
    }
    fn metadata(&self) -> Result<Metadata> {
        Ok(dir_metadata(KEYS_DIR_INODE, 0))
    }
    fn as_any_ref(&self) -> &dyn Any {
        self
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        crate::fs::procfs::proc_fs()
    }
    fn find(&self, name: &str) -> Result<Arc<dyn INode>> {
        match name {
            "." => Ok(Arc::new(KeysDir)),
            ".." => Ok(PROC_SYS_KERNEL_DIR.clone()),
            _ => match sysctl::KEYS_FILES.iter().position(|n| *n == name) {
                Some(0) => Ok(keys_knob!(0)),
                Some(1) => Ok(keys_knob!(1)),
                Some(2) => Ok(keys_knob!(2)),
                Some(3) => Ok(keys_knob!(3)),
                Some(4) => Ok(keys_knob!(4)),
                Some(5) => Ok(keys_knob!(5)),
                _ => Err(FsError::EntryNotFound),
            },
        }
    }
    fn get_entry(&self, id: usize) -> Result<String> {
        match id {
            0 => Ok(".".into()),
            1 => Ok("..".into()),
            _ => sysctl::KEYS_FILES
                .get(id - 2)
                .map(|n| String::from(*n))
                .ok_or(FsError::EntryNotFound),
        }
    }
}

// --- vm -------------------------------------------------------------------

/// `vm.overcommit_memory`: 0 heuristic, 1 always, 2 never.
pub(super) fn overcommit_memory() -> Arc<dyn INode> {
    knob(
        3,
        || format!("{}\n", sysctl::overcommit_memory()),
        |t| lx(sysctl::set_overcommit_memory(t)),
    )
}

/// The files this module adds to `/proc/sys/vm`, in listing order.
pub(super) const VM_FILES: [&str; 5] = [
    "min_free_kbytes",
    "overcommit_kbytes",
    "overcommit_ratio",
    "panic_on_oom",
    "swappiness",
];

/// `/proc/sys/vm/<name>` for a name of [`VM_FILES`].
pub(super) fn vm(name: &str) -> Option<Arc<dyn INode>> {
    Some(match name {
        "min_free_kbytes" => knob(4, min_free_kbytes, store_min_free_kbytes),
        "overcommit_kbytes" => knob(
            5,
            || format!("{}\n", sysctl::overcommit_kbytes()),
            |t| lx(sysctl::set_overcommit_kbytes(t)),
        ),
        "overcommit_ratio" => knob(
            6,
            || format!("{}\n", sysctl::overcommit_ratio()),
            |t| lx(sysctl::set_overcommit_ratio(t)),
        ),
        // The kernel never panics on OOM: the killer takes the culprit. So
        // 0, and read only.
        "panic_on_oom" => Arc::new(ProcSysValueINode(ProcSeqINode {
            inode: FIRST_INODE + 7,
            generate: || String::from("0\n"),
        })),
        // How readily reclaim sends anonymous memory to swap
        // (`crate::swap_reclaim`): 0 to 200, as since Linux 5.8.
        "swappiness" => knob(
            13,
            || format!("{}\n", crate::swap_reclaim::swappiness()),
            |t| {
                let v = sysctl::parse_int_in(t, 0, 200).map_err(|_| FsError::InvalidParam)?;
                crate::swap_reclaim::set_swappiness(v as usize);
                Ok(())
            },
        ),
        _ => return None,
    })
}

/// `vm.min_free_kbytes`: the free RAM userspace may not take, which the
/// frame allocator keeps for the kernel (`kernel_hal::mem::memory_reserve`).
fn min_free_kbytes() -> String {
    format!("{}\n", kernel_hal::mem::memory_reserve() / 1024)
}

/// `min_free_kbytes_sysctl_handler`: 0 to `INT_MAX` kilobytes. A reserve of
/// more than half of RAM would leave userspace nothing to run in, the
/// machine's end by another name, so that is `EINVAL` too.
fn store_min_free_kbytes(text: &str) -> Result<()> {
    let kb = sysctl::parse_int_in(text, 0, sysctl::INT_MAX).map_err(|_| FsError::InvalidParam)?;
    let bytes = (kb as usize).saturating_mul(1024);
    let (_, total) = kernel_hal::mem::memory_usage();
    if total != 0 && bytes > total / 2 {
        return Err(FsError::InvalidParam);
    }
    kernel_hal::mem::min_free::set(bytes);
    Ok(())
}

// --- fs -------------------------------------------------------------------

/// `fs.nr_open`.
pub(super) fn nr_open() -> Arc<dyn INode> {
    knob(
        8,
        || format!("{}\n", sysctl::nr_open()),
        |t| lx(sysctl::set_nr_open(t)),
    )
}

/// `fs.pipe-max-size`.
pub(super) fn pipe_max_size() -> Arc<dyn INode> {
    knob(
        9,
        || format!("{}\n", sysctl::pipe_max_size()),
        |t| lx(sysctl::set_pipe_max_size(t)),
    )
}

/// `fs.pipe-user-pages-hard` and `-soft`, with Linux's defaults (no hard
/// limit, 16384 pages before new pipes shrink). Pipes are not counted per
/// user here, so nothing would apply another value: the files read the
/// limits that hold and are read only.
pub(super) fn pipe_user_pages(name: &str) -> Option<Arc<dyn INode>> {
    let (inode, generate): (usize, fn() -> String) = match name {
        "pipe-user-pages-hard" => (31, || String::from("0\n")),
        "pipe-user-pages-soft" => (32, || String::from("16384\n")),
        _ => return None,
    };
    Some(Arc::new(ProcSysValueINode(ProcSeqINode {
        inode: FIRST_INODE + inode,
        generate,
    })))
}

/// `fs.inotify.max_user_watches`, `max_user_instances`, `max_queued_events`.
pub(super) fn inotify(name: &str) -> Option<Arc<dyn INode>> {
    Some(match name {
        "max_user_watches" => knob(
            10,
            || format!("{}\n", sysctl::inotify_max_user_watches()),
            |t| lx(sysctl::set_inotify_max_user_watches(t)),
        ),
        "max_user_instances" => knob(
            11,
            || format!("{}\n", sysctl::inotify_max_user_instances()),
            |t| lx(sysctl::set_inotify_max_user_instances(t)),
        ),
        "max_queued_events" => knob(
            12,
            || format!("{}\n", sysctl::inotify_max_queued_events()),
            |t| lx(sysctl::set_inotify_max_queued_events(t)),
        ),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(f: &Arc<dyn INode>) -> String {
        let mut buf = [0u8; 64];
        let n = f.read_at(0, &mut buf).unwrap();
        String::from(core::str::from_utf8(&buf[..n]).unwrap())
    }

    #[test]
    fn the_files_read_linux_defaults_and_are_writable() {
        assert_eq!(read(&kernel("printk").unwrap()), "7\t4\t1\t7\n");
        assert_eq!(read(&kernel("sched_rr_timeslice_ms").unwrap()), "100\n");
        assert_eq!(read(&vm("panic_on_oom").unwrap()), "0\n");
        assert_eq!(read(&vm("overcommit_ratio").unwrap()), "50\n");
        assert_eq!(read(&vm("swappiness").unwrap()), "60\n");
        assert_eq!(read(&nr_open()), "1048576\n");
        assert_eq!(read(&pipe_max_size()), "1048576\n");
        assert_eq!(read(&inotify("max_user_instances").unwrap()), "128\n");
        for f in [
            kernel("printk").unwrap(),
            nr_open(),
            pipe_max_size(),
            pid_max(),
        ] {
            assert_eq!(f.metadata().unwrap().mode, 0o644);
        }
        assert_eq!(vm("panic_on_oom").unwrap().metadata().unwrap().mode, 0o444);
    }

    #[test]
    fn a_value_out_of_range_is_refused() {
        assert!(nr_open().write_at(0, b"63\n").is_err());
        assert!(pid_max().write_at(0, b"300").is_err());
        assert!(pipe_max_size().write_at(0, b"-1").is_err());
        assert!(vm("overcommit_ratio").unwrap().write_at(0, b"x").is_err());
        assert!(vm("swappiness").unwrap().write_at(0, b"201").is_err());
        assert!(vm("swappiness").unwrap().write_at(0, b"-1").is_err());
        assert!(kernel("printk").unwrap().write_at(0, b"1 2 3 4 5").is_err());
    }

    #[test]
    fn the_keys_directory_lists_its_six_files() {
        let dir = kernel("keys").unwrap();
        let names: alloc::vec::Vec<String> = (2..8).map(|i| dir.get_entry(i).unwrap()).collect();
        assert_eq!(names, sysctl::KEYS_FILES.map(String::from).to_vec());
        assert_eq!(read(&dir.find("root_maxkeys").unwrap()), "1000000\n");
        assert_eq!(read(&dir.find("maxbytes").unwrap()), "20000\n");
        assert!(dir.find("nope").is_err());
    }
}
