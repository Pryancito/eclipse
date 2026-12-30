//! File operations
//!
//! - read, pread, readv
//! - write, pwrite, writev
//! - lseek
//! - truncate, ftruncate
//! - sendfile, copy_file_range
//! - sync, fsync, fdatasync
//! - ioctl, fcntl
//! - access, faccessat

use super::*;
use linux_object::error::LxResult;
use linux_object::fs::devfs::DspDev;
use linux_object::fs::ioctl::{
    FIOASYNC, FIOCLEX, FIONBIO, FIONCLEX, FIONREAD, FIOQSIZE, TCGETS2, TCSETS2, TCSETSF2, TCSETSW2,
    TIOCGPTPEER, TIOCGWINSZ,
};
use linux_object::fs::wait_for_write_room;
use linux_object::process::IdKind;
use linux_object::{process::FsInfo, thread::ThreadExt, time::TimeSpec};
use rcore_fs::vfs::INode;

/// POSIX record locks, classic and open-file-description flavours, as
/// `fcntl(2)` numbers them.
///
/// They are at module level, and not inside `sys_fcntl` where they were
/// declared, because this is where it is decided whether a lock command
/// waits -- `F_SETLKW` and `F_OFD_SETLKW` do -- and `restart` has to report
/// on exactly that set. A constant in a method body cannot be named from
/// anywhere, so `restart` had its own copy of 38, free to be renumbered on
/// its own while this one went on deciding: the call that really waits would
/// then come back `EINTR` with `SA_RESTART` installed, which is the one
/// thing that file exists to prevent.
pub(crate) const F_GETLK: usize = 5;
/// `F_SETLK`: take a classic lock or fail; it answers `EAGAIN` and never
/// waits.
pub(crate) const F_SETLK: usize = 6;
/// `F_SETLKW`: take a classic lock, waiting for it. Cut short, it is
/// `-ERESTARTSYS`.
pub(crate) const F_SETLKW: usize = 7;
/// `F_OFD_GETLK`: ask about an open-file-description lock.
pub(crate) const F_OFD_GETLK: usize = 36;
/// `F_OFD_SETLK`: take one or fail, as `F_SETLK` does.
pub(crate) const F_OFD_SETLK: usize = 37;
/// `F_OFD_SETLKW`: take one, waiting for it, as `F_SETLKW` does.
pub(crate) const F_OFD_SETLKW: usize = 38;

/// Land one entry in the calling process's DRM ioctl trail for a call this
/// layer answered itself.
///
/// The three fd-table families (PRIME, syncobj export/import, eventfd) return
/// straight from `sys_ioctl` and never reach `drm_ioctl`, which is where every
/// other DRM call is recorded. Without this they would be a hole in the trail
/// precisely where a Vulkan driver gets the objects it later dereferences --
/// see `linux_object::fs::devfs::drm_trail`.
fn trail_drm(cmd: u32, arg1: usize, ret: i64) {
    linux_object::fs::devfs::drm_scheme::trail_record(cmd, arg1, ret);
}

/// Largest staging chunk that is served from the stack; anything bigger goes
/// through the heap. Same ceiling the read path uses.
const STAGING_STACK_BUF: usize = 512;

/// A kernel-side staging buffer of exactly `chunk` bytes, on the stack while it
/// is small and on the heap otherwise.
///
/// EVERY byte a write syscall hands to a file passes through one of these. The
/// bytes MUST be copied out of user memory before they reach `write`/
/// `write_at`, because a filesystem takes its own lock around that call and
/// then *reads the buffer under it*. If the buffer still points into user
/// memory, that read can touch a page that is not resident yet, and the page
/// fault is served by `FileFrameFiller`, which calls `INode::metadata()` and
/// `INode::read_at()` — back into the same filesystem, for a lock THIS cpu is
/// already holding. A ticket mutex is not re-entrant, so the cpu spins on
/// itself for ever and every other cpu queues behind it.
///
/// That is the btrfs `KERNEL STOP` seen on real hardware: `HOLDER cpu=3 at
/// btrfs_mount.rs:504` (the `inner` lock taken by `write_at`) with the same
/// `cpu=3` spinning at `btrfs_mount.rs:576` (`metadata()`, reached from the
/// fault) and six more cpus piled up behind it. Not an AB-BA cycle: one lock,
/// one cpu, taken twice.
///
/// `writev`/`pwritev` always staged their bytes this way; `write`/`pwrite` were
/// the two that handed the raw user slice straight through.
struct Staging {
    stack: [u8; STAGING_STACK_BUF],
    heap: alloc::vec::Vec<u8>,
    len: usize,
}

impl Staging {
    /// A buffer for chunks of `chunk` bytes. `ENOMEM` rather than a kernel
    /// abort when the heap cannot hold it (`try_zeroed_buf`).
    fn new(chunk: usize) -> LxResult<Self> {
        Ok(Staging {
            stack: [0u8; STAGING_STACK_BUF],
            heap: if chunk > STAGING_STACK_BUF {
                crate::try_zeroed_buf(chunk)?
            } else {
                alloc::vec::Vec::new()
            },
            len: chunk,
        })
    }

    /// The whole buffer, `chunk` bytes long.
    fn buf(&mut self) -> &mut [u8] {
        if self.len > STAGING_STACK_BUF {
            &mut self.heap[..]
        } else {
            &mut self.stack[..self.len]
        }
    }
}

/// SEEK_DATA (3) and SEEK_HOLE (4) on a filesystem that cannot tell holes
/// from data, as `generic_file_llseek_size` answers them: the whole file
/// is data and the end of file is the only hole.
fn seek_data_hole_generic(
    size: u64,
    whence: usize,
    offset: i64,
) -> linux_object::error::LxResult<u64> {
    const SEEK_DATA: usize = 3;
    if offset < 0 || offset as u64 >= size {
        return Err(LxError::ENXIO);
    }
    Ok(if whence == SEEK_DATA {
        offset as u64
    } else {
        size
    })
}

/// `lseek(2)`'s `whence`, which the syscall declares `int` and this tree read
/// as a `u8`.
///
/// The low byte of 0x100 is 0, so `lseek(fd, off, 0x100)` seeked to `off` from
/// the start of the file instead of answering EINVAL, and the caller then read
/// the wrong bytes with no error anywhere. The same truncation made
/// SEEK_DATA (3) and SEEK_HOLE (4) indistinguishable from nothing.
fn seek_from(whence: usize, offset: i64) -> linux_object::error::LxResult<SeekFrom> {
    const SEEK_SET: usize = 0;
    const SEEK_CUR: usize = 1;
    const SEEK_END: usize = 2;
    match whence {
        SEEK_SET => {
            // `vfs_setpos()`: a negative absolute position is EINVAL. Read as
            // `offset as u64` it became a position near 2^64 instead, which
            // comes back out of the syscall looking like an errno.
            if offset < 0 {
                return Err(LxError::EINVAL);
            }
            Ok(SeekFrom::Start(offset as u64))
        }
        // Negative is legal for both of these: they are relative. Linux checks
        // the *resulting* position, not the argument.
        SEEK_CUR => Ok(SeekFrom::Current(offset)),
        SEEK_END => Ok(SeekFrom::End(offset)),
        _ => Err(LxError::EINVAL),
    }
}

/// `sync_file_range(2)`'s flags (`<linux/fs.h>`).
const SYNC_FILE_RANGE_WAIT_BEFORE: usize = 1;
/// See [`SYNC_FILE_RANGE_WAIT_BEFORE`].
const SYNC_FILE_RANGE_WRITE: usize = 2;
/// See [`SYNC_FILE_RANGE_WAIT_BEFORE`].
const SYNC_FILE_RANGE_WAIT_AFTER: usize = 4;

/// Whether `sync_file_range` accepts this flag word, and if so whether it
/// asks for any write-back at all.
///
/// A bit the call does not have has to be `EINVAL`: that is how a caller finds
/// out this kernel is older than the flag it wanted, and a flag word taken
/// wholesale reports success for work nobody asked for in a way nobody can
/// see. An empty flag word is legal and means "do nothing", which is why the
/// answer is a bool and not just `Ok(())`.
fn sync_file_range_writes_back(flags: u32) -> LxResult<bool> {
    let flags = flags as usize;
    if flags & !(SYNC_FILE_RANGE_WAIT_BEFORE | SYNC_FILE_RANGE_WRITE | SYNC_FILE_RANGE_WAIT_AFTER)
        != 0
    {
        return Err(LxError::EINVAL);
    }
    Ok(flags != 0)
}

/// `sync_file_range`'s flag word out of its register: an `unsigned int`, so
/// the `__se_sys` wrapper keeps the low 32 bits before anything is checked.
fn sync_file_range_flags(register: usize) -> u32 {
    register as u32
}

/// What an EclipseFS ioctl needs from the calling process: its descriptors,
/// its view of the tree and its credentials.
struct FsIoctlCtx<'a> {
    proc: &'a LinuxProcess,
}

impl linux_object::fs::FsIoctlContext for FsIoctlCtx<'_> {
    fn file(&self, fd: i32) -> LxResult<Arc<File>> {
        self.proc.get_file(FileDesc::from(fd))
    }

    fn lookup(&self, path: &str) -> LxResult<Arc<dyn INode>> {
        self.proc.lookup_inode(path)
    }

    fn capable(&self, cap: u32) -> bool {
        self.proc.capable(cap)
    }

    fn euid(&self) -> u32 {
        self.proc.euid()
    }
}

mod fs_flags;
use fs_flags::fs_flags_ioctl;
#[cfg(test)]
mod drm_ioctl_layout_tests;
#[cfg(test)]
mod ioctl_number_tests;
#[cfg(test)]
mod permission_tests;
#[cfg(test)]
mod positional_io_tests;
mod positional_vec;
#[cfg(test)]
mod setlkw_tests;
#[cfg(test)]
mod sync_file_range_tests;
#[cfg(test)]
mod wire_layout_tests;

/// A char device of major 1 (`/dev/null`, `zero`, `full`, `random`,
/// `urandom`, `kmsg`...): `mem` devices that Linux never answers a terminal
/// ioctl for. `cmd > /dev/null` is the most common redirection there is, and
/// a made-up window size on it made musl's `isatty()` (a `TIOCGWINSZ` probe)
/// say the output was a terminal.
fn is_a_memory_device(file: &Arc<dyn FileLike>) -> bool {
    file.metadata()
        .is_ok_and(|m| m.type_ == rcore_fs::vfs::FileType::CharDevice && (m.rdev >> 8) & 0xfff == 1)
}

/// Whether an `EINVAL` from the file's own ioctl handler should be reported
/// as `ENOTTY`: the request is in the `0x54xx` terminal block and is not one
/// of the file ioctls that block also carries.
///
/// The block runs from `TCGETS` (0x5401) to [`FIOQSIZE`] (0x5460), which is
/// its last number, so the range is **inclusive**. An exclusive `..` here
/// leaves `FIOQSIZE` out by one, and then the exclusion below has nothing
/// left to do for it.
///
/// The five excluded requests are legal on every kind of fd -- pipes,
/// sockets, regular files -- and are answered at the VFS layer above, so an
/// `EINVAL` from one of them is the file's real answer and not "this is not
/// a terminal".
///
/// Two requests that look like they belong in that list do not.
/// `TIOCOUTQ` (0x5411) is a question about a terminal's output queue, so it
/// stays in the block. And [`FIOQSIZE`] is a VFS file ioctl, but not one
/// that applies to every fd: Linux answers it only for a directory, a
/// non-anonymous regular file or a symlink, and for anything else --- a
/// pipe, a socket --- it returns `ENOTTY` itself (`fs/ioctl.c`,
/// `do_vfs_ioctl`). So the block has to cover it, which is why the range
/// ends `..=FIOQSIZE` and not `..`: the number is the last one in the
/// block, and an exclusive bound would leave a pipe's `FIOQSIZE` answering
/// `EINVAL` where Linux answers `ENOTTY`.
///
/// Every number here is named rather than written out. This used to be a
/// bare `matches!(request, 0x541B | 0x5421 | ...)` whose last arm was
/// `0x545E` -- a number `<asm-generic/ioctls.h>` has never assigned -- while
/// the comment beside it called that arm `FIOQSIZE`, which is 0x5460.
/// `is_masked_device_ioctl`: the requests `do_vfs_ioctl` answers for every
/// file, which Landlock lets through on a device opened without
/// `IOCTL_DEV`.
fn landlock_ioctl_unmasked(request: u32) -> bool {
    matches!(
        request,
        0x5451 // FIOCLEX
            | 0x5450 // FIONCLEX
            | 0x5421 // FIONBIO
            | 0x5452 // FIOASYNC
            | 0x5460 // FIOQSIZE
            | 0xC004_5877 // FIFREEZE
            | 0xC004_5878 // FITHAW
            | 0xC020_660B // FS_IOC_FIEMAP
            | 2 // FIGETBSZ
            | 0x4004_9409 // FICLONE
            | 0x4020_940D // FICLONERANGE
            | 0xC018_9436 // FIDEDUPERANGE
            | 0x8011_1500 // FS_IOC_GETFSUUID
            | 0x8081_1501 // FS_IOC_GETFSSYSFSPATH
    )
}

pub(crate) fn tty_block_wants_enotty(request: usize) -> bool {
    ((0x5400..=FIOQSIZE).contains(&request)
        || matches!(request, TCGETS2 | TCSETS2 | TCSETSW2 | TCSETSF2))
        && !matches!(request, FIONREAD | FIONBIO | FIONCLEX | FIOCLEX | FIOASYNC)
}

impl Syscall<'_> {
    /// Reads from a specified file using a file descriptor. Before using this call,
    /// you must first obtain a file descriptor using the opensyscall. Returns bytes read successfully.
    /// - fd – file descriptor
    /// - base – pointer to the buffer to fill with read contents
    /// - len – number of bytes to read
    pub async fn sys_read(&self, fd: FileDesc, base: UserOutPtr<u8>, len: usize) -> SysResult {
        info!("read: fd={:?}, base={:?}, len={:#x}", fd, base, len);
        let proc = self.linux_process();
        let file_like = proc.get_file_like(fd)?;

        let chunk_size = len.min(crate::net::message_io_cap_for(&file_like, false));
        // `is_seekable` only changes the outcome for a multi-chunk request: it
        // decides whether to keep refilling the buffer past one `chunk_size`
        // slice. For a single-chunk read (`len <= chunk_size`, the overwhelming
        // majority) the loop terminates the same way either way, so skip the
        // `metadata()` probe — it would otherwise re-read the inode on every
        // read syscall.
        let is_seekable = if len > chunk_size {
            if let Ok(file) = file_like.clone().downcast_arc::<linux_object::fs::File>() {
                file.metadata()
                    .map(|meta| super::fills_read::fills_every_read(meta.type_, meta.rdev))
                    .unwrap_or(false)
            } else {
                false
            }
        } else {
            false
        };
        // Hybrid stack/heap buffer: line-oriented apps (busybox shell, getline,
        // fgetc) drive a stream of small reads — keep those alloc-free. The
        // ~64 KiB ceiling case still goes via the buddy allocator.
        // A large one is a kept buffer when there is one, and is not zeroed
        // whole for a read that fills a little of it (`RecvBuf`).
        let mut buf = crate::RecvBuf::new(chunk_size)?;
        let mut read_len = 0;

        while read_len < len {
            let current_len = (len - read_len).min(chunk_size);
            // [diag dd-efault] name the failing layer: is the EFAULT for a
            // >=4 KiB read produced by the file's read (inode/driver) or by
            // the copy-out below?
            let n = file_like
                .read(&mut buf.buf()[..current_len])
                .await
                .inspect_err(|e| {
                    // ONLY the EFAULT this diag hunts. It used to fire on ANY error,
                    // so every non-blocking read that returns EAGAIN -- what every
                    // event loop (labwc/Xwayland/wayland clients, and the oopslog
                    // poller) does thousands of times a second -- wrote a line
                    // through the UNCONDITIONAL klog. That flooded the slow UART
                    // console, stalled each read on the serial write, and starved
                    // the desktop until the session fell over a few seconds in.
                    if matches!(e, LxError::EFAULT) {
                        kernel_hal::klog_info!(
                            "[read-efault] fd={:?} len={:#x} current={:#x}: file_like.read -> {:?}",
                            fd,
                            len,
                            current_len,
                            e
                        );
                    }
                })?;
            if n == 0 {
                break;
            }
            // NOTE: an ETX (0x03) -> SIGINT conversion used to live HERE, keyed
            // only on `fd == 0`. That misfired catastrophically for any program
            // whose stdin is NOT a terminal: piping a binary through a pipeline
            // (`cat /bin/busybox | wc -c`, tar/gzip pipelines, X startup
            // scripts) killed the reader with a spurious SIGINT whenever a read
            // chunk happened to start with byte 0x03. Terminal interrupt
            // handling belongs to the line discipline, and both the VT `Stdin`
            // (termios ISIG, stdio.rs) and the PTY slaves (pty.rs, devfs/pty.rs)
            // already convert VINTR into SIGINT for the foreground pgrp
            // themselves — so the syscall-level check was pure downside and was
            // removed.
            base.add(read_len)
                .write_array(buf.wrote(n))
                .inspect_err(|e| {
                    // Unguarded is fine here: write_array only fails on a bad user
                    // address (the EFAULT this diag hunts), never on a benign/hot
                    // EAGAIN, so it cannot flood the way the read path above did.
                    kernel_hal::klog_info!(
                        "[read-efault] fd={:?} base={:#x} n={:#x}: write_array -> {:?}",
                        fd,
                        base.as_addr() + read_len,
                        n,
                        e
                    );
                })?;
            read_len += n;
            if n < current_len || !is_seekable {
                break;
            }
        }
        Ok(read_len)
    }

    /// Writes to a specified file using a file descriptor. Before using this call,
    /// you must first obtain a file descriptor using the open syscall. Returns bytes written successfully.
    /// - fd – file descriptor
    /// - base – pointer to the buffer write
    /// - len – number of bytes to write
    pub async fn sys_write(&self, fd: FileDesc, base: UserInPtr<u8>, len: usize) -> SysResult {
        info!("write: fd={:?}, base={:?}, len={:#x}", fd, base, len);
        // Diagnostic: surface X-server log/error lines into the dmesg ring so the
        // reason a graphics server aborts is visible even without its logfile.
        // Only stdout/stderr (where Xorg and the dynamic linker print — services
        // dup2 them onto their log files, keeping fd 1/2): the needle
        // substring scan used to run on EVERY write of every fd, taxing the
        // hottest syscall in the system for pipes, sockets and data files that
        // can never carry these markers.
        if <FileDesc as Into<i32>>::into(fd) <= 2 {
            let mut peek = [0u8; 512];
            let peek = &mut peek[..len.min(512)];
            if base.read_into(peek).is_ok() {
                super::xdiag::tee(peek);
            }
        }
        let proc = self.linux_process();
        // [ebadf-write] dbus-daemon dies with "Writing to pipe: Bad file
        // descriptor" on the fd dbus-launch hands it via --print-address, and
        // the execve CLOEXEC sweep is NOT what closes it. write(2) can answer
        // EBADF for two distinct reasons here, so name which one: the fd is
        // absent from the table, or it is present but its access mode is not
        // writable (File::write_at). Error path only — the fast path is
        // untouched.
        let file_like = proc.get_file_like(fd).inspect_err(|_| {
            kernel_hal::klog_info!(
                "[ebadf-write] fd={:?} ABSENT from the fd table (proc={:?}, live fds={:?})",
                fd,
                proc.execute_path(),
                proc.get_files().map(|f| {
                    let mut v: alloc::vec::Vec<i32> = f.keys().map(|k| (*k).into()).collect();
                    v.sort_unstable();
                    v
                })
            );
        })?;
        // A TUN or TAP device says what an empty packet is (`EINVAL`).
        if len == 0
            && file_like
                .downcast_ref::<linux_object::net::tun::TunFile>()
                .is_some()
        {
            return file_like.write(&[]);
        }
        let chunk_size = len.min(crate::net::message_io_cap_for(&file_like, true));
        let waits = self.waits_for_room(&file_like);
        let dsp = blocking_dsp(&file_like);
        let tty = console_tty(&file_like);
        // A disk's node: written asleep, see `File::write_asleep`.
        let disk = file_like
            .downcast_ref::<linux_object::fs::File>()
            .filter(|file| file.is_block_dev());
        // A file served from userspace is written a turn at a time, see
        // `File::served_write_turn`.
        let _turn = served_write_turn(&file_like).await;
        // The bytes are copied into kernel memory before the file sees them;
        // see `Staging` for the deadlock that a raw user slice caused here.
        let mut staging = Staging::new(chunk_size)?;
        let mut written = 0usize;
        while written < len {
            let n = (len - written).min(chunk_size);
            let chunk: &[u8] = {
                let dst = &mut staging.buf()[..n];
                base.add(written).read_into(dst)?;
                dst
            };
            if !self.hunter_allows_write(&file_like, chunk) {
                // hunter refused (ransomware, see `hunter_gate`): what was
                // already written stands, as for any mid-stream failure.
                if written > 0 {
                    break;
                }
                return Err(LxError::EPERM);
            }
            // A console frozen by Ctrl-S: wait asleep here rather than in
            // the spin inside its synchronous write.
            if let Some(tty) = &tty {
                if let Err(e) =
                    linux_object::fs::stdio::wait_while_output_stopped(tty.as_ref()).await
                {
                    // A signal mid-write: what is already out stands.
                    if written > 0 {
                        break;
                    }
                    return Err(e);
                }
            }
            // A blocking `/dev/dsp` waits for room asleep, not spinning
            // inside the synchronous write; see `DspDev::write_pcm_sleeping`.
            let res = match dsp
                .as_ref()
                .and_then(|i| i.as_any_ref().downcast_ref::<DspDev>())
            {
                Some(dsp) => dsp.write_pcm_sleeping(chunk).await,
                None => match disk {
                    Some(file) => match file.write_asleep(chunk).await {
                        Some(res) => res,
                        None => file_like.write(chunk),
                    },
                    None => file_like.write(chunk),
                },
            };
            let res = res.inspect_err(|&e| {
                if e == LxError::EBADF {
                    let path = file_like
                        .downcast_ref::<linux_object::fs::File>()
                        .map(|f| f.path().clone())
                        .unwrap_or_default();
                    kernel_hal::klog_info!(
                        "[ebadf-write] fd={:?} PRESENT but write refused: path={:?} \
                             flags={:?} (proc={:?})",
                        fd,
                        path,
                        file_like.flags(),
                        proc.execute_path()
                    );
                }
            });
            let w = match res {
                Ok(w) => w,
                Err(e) => match after_write_error(e, waits, written) {
                    // A blocking pipe writer waits for room and carries on:
                    // `pipe_write` returns only once every byte is in (or a
                    // signal cuts it short), never `EAGAIN`.
                    // What ends the wait instead of room (a signal, the
                    // socket's `SO_SNDTIMEO`) ends the write: what is
                    // already in stands, or else that is the answer.
                    AfterWriteError::Wait => match wait_for_write_room(&file_like).await {
                        Ok(_) => continue,
                        Err(_) if written > 0 => break,
                        Err(e) => return Err(e),
                    },
                    // A later chunk failing (e.g. EAGAIN once the socket
                    // buffer filled) must report the bytes already consumed,
                    // not the error — POSIX partial write. Erroring would
                    // make the caller resend data the file already took.
                    // A pipe whose readers went away mid-write still sends
                    // its `SIGPIPE` (see `sigpipe_after_partial`).
                    AfterWriteError::Partial => {
                        self.raise_sigpipe_after_partial(e, &file_like);
                        break;
                    }
                    AfterWriteError::Fail => {
                        self.raise_sigpipe_if_due(e, self.is_stream(&file_like));
                        return Err(e);
                    }
                },
            };
            // A write of 0 would otherwise spin forever; stop and report the
            // bytes written so far (short write).
            if w == 0 {
                break;
            }
            written += w;
        }
        Ok(written)
    }

    /// True for a pipe fd (either end).
    fn is_pipe(&self, file_like: &Arc<dyn FileLike>) -> bool {
        super::splice::pipe_inode(file_like).is_some()
    }

    /// True for a socket whose `write` queues into a bounded buffer, like a
    /// pipe, and answers `EAGAIN` when that is full (unix, UDP, TCP).
    fn is_bounded_socket(&self, file_like: &Arc<dyn FileLike>) -> bool {
        crate::net::queue_is_bounded(file_like)
    }

    /// A pipe or a socket: the fds whose `EPIPE` means "the other side is
    /// gone" and comes with `SIGPIPE` (`pipe_write`, `unix_stream_sendmsg`,
    /// `sk_stream_error`), as opposed to a device reusing the errno.
    /// A socket of datagrams is not one: `udp_sendmsg` and
    /// `unix_dgram_sendmsg` answer `EPIPE` after `SHUT_WR` and send nothing.
    fn is_stream(&self, file_like: &Arc<dyn FileLike>) -> bool {
        self.is_pipe(file_like) || file_like.as_socket().is_ok_and(crate::net::signals_epipe)
    }

    /// True for a pipe, unix/UDP socket, or eventfd without `O_NONBLOCK`: the
    /// fds whose `write` this syscall waits on, as `pipe_write`,
    /// `unix_stream_sendmsg`, `sock_alloc_send_skb` and `eventfd_write` do,
    /// instead of handing the caller the `EAGAIN` that only a non-blocking fd
    /// may see. A TCP socket is one of the bounded ones: its `write` used to
    /// wait for window on its own, in a loop that kept the CPU from the
    /// card's driver when that is a process.
    fn waits_for_room(&self, file_like: &Arc<dyn FileLike>) -> bool {
        (self.is_pipe(file_like)
            || self.is_bounded_socket(file_like)
            || file_like
                .downcast_ref::<linux_object::fs::EventFd>()
                .is_some()
            || is_served(file_like))
            && !file_like.flags().non_block()
    }

    /// `pipe_write` pairs its `-EPIPE` with `send_sig(SIGPIPE, current, 0)`,
    /// and every socket family does the same unless `MSG_NOSIGNAL` says
    /// otherwise (`write(2)` cannot say it): a writer whose reader has gone
    /// is killed unless it asked to be told instead. Without the signal,
    /// `yes | head -1` ran `yes` for ever.
    /// `send_sig(SIGXFSZ, current, 0)`: what a call that would make a file
    /// bigger than `RLIMIT_FSIZE` sends along with its `EFBIG`. The default
    /// action ends the process, the way `SIGPIPE`'s does for a writer to a
    /// closed pipe.
    pub(crate) fn raise_sigxfsz(&self) {
        self.thread
            .lock_linux()
            .signals
            .insert(linux_object::signal::Signal::SIGXFSZ);
    }

    /// The `SIGPIPE` of a write that already put some bytes in when it met
    /// `EPIPE`: see [`sigpipe_after_partial`].
    fn raise_sigpipe_after_partial(&self, e: LxError, file_like: &Arc<dyn FileLike>) {
        if sigpipe_after_partial(e, self.is_pipe(file_like)) {
            self.thread
                .lock_linux()
                .signals
                .insert(linux_object::signal::Signal::SIGPIPE);
        }
    }

    pub(super) fn raise_sigpipe_if_due(&self, e: LxError, stream: bool) {
        if sigpipe_due(e, stream) {
            self.thread
                .lock_linux()
                .signals
                .insert(linux_object::signal::Signal::SIGPIPE);
        }
    }

    /// read from or write to a file descriptor at a given offset
    /// reads up to count bytes from file descriptor fd at offset offset
    /// (from the start of the file) into the buffer starting at buf. The file offset is not changed.
    pub async fn sys_pread(
        &self,
        fd: FileDesc,
        base: UserOutPtr<u8>,
        len: usize,
        offset: u64,
    ) -> SysResult {
        info!(
            "pread: fd={:?}, base={:?}, len={}, offset={}",
            fd, base, len, offset
        );
        // `off_t` is signed: a negative offset is EINVAL, not an offset of
        // 2^64 - 1 handed to the filesystem, and so is a window that ends
        // past `LLONG_MAX` (`rw_verify_area`).
        let offset = linux_object::fs::user_rw_window(offset, len)?;
        let proc = self.linux_process();
        let file_like = proc.get_file_like(fd)?;

        let chunk_size = len.min(super::SYSCALL_IO_MAX);
        // Same hybrid buffer as sys_read — short positional reads (e.g. ELF
        // header probes during dlopen, libc pread of small struct slots) hit
        // the stack path.
        // A large one is a kept buffer when there is one, and is not zeroed
        // whole for a read that fills a little of it (`RecvBuf`).
        let mut buf = crate::RecvBuf::new(chunk_size)?;
        let mut read_len = 0;

        while read_len < len {
            let current_len = (len - read_len).min(chunk_size);
            let n = file_like
                .read_at(offset + read_len as u64, &mut buf.buf()[..current_len])
                .await?;
            if n == 0 {
                break;
            }
            base.add(read_len).write_array(buf.wrote(n))?;
            read_len += n;
            if n < current_len {
                break;
            }
        }
        Ok(read_len)
    }

    /// writes up to count bytes from the buffer
    /// starting at buf to the file descriptor fd at offset offset. The file offset is not changed.
    pub async fn sys_pwrite(
        &self,
        fd: FileDesc,
        base: UserInPtr<u8>,
        len: usize,
        offset: u64,
    ) -> SysResult {
        info!(
            "pwrite: fd={:?}, base={:?}, len={}, offset={}",
            fd, base, len, offset
        );
        // `rw_verify_area`, as for `pread`.
        let offset = linux_object::fs::user_rw_window(offset, len)?;
        let file_like = self.linux_process().get_file_like(fd)?;
        // Zero bytes still has to reach the file: that is where a descriptor
        // not open for writing answers EBADF.
        if len == 0 {
            return file_like.write_at(offset, &[]);
        }
        // Staged through kernel memory, chunked like `pwritev`: a raw user
        // slice here is the btrfs KERNEL STOP described on `Staging`.
        let chunk_size = len.min(super::SYSCALL_IO_MAX);
        let mut staging = Staging::new(chunk_size)?;
        let mut written = 0usize;
        while written < len {
            let n = (len - written).min(chunk_size);
            let chunk: &[u8] = {
                let dst = &mut staging.buf()[..n];
                base.add(written).read_into(dst)?;
                dst
            };
            if !self.hunter_allows_write(&file_like, chunk) {
                // hunter refused (ransomware, see `hunter_gate`): what was
                // already written stands, as for any mid-stream failure.
                if written > 0 {
                    break;
                }
                return Err(LxError::EPERM);
            }
            // A disk served by a process is written asleep: see
            // `File::write_at_asleep`.
            let at = offset + written as u64;
            let asleep = match file_like.downcast_ref::<File>() {
                Some(file) => file.write_at_asleep(at, chunk).await,
                None => None,
            };
            match asleep.unwrap_or_else(|| file_like.write_at(at, chunk)) {
                // A write of nothing would spin the loop for ever.
                Ok(0) => break,
                Ok(w) => {
                    written += w;
                    if w < n {
                        break;
                    }
                }
                // POSIX partial write: bytes already taken are the answer.
                Err(_) if written > 0 => break,
                Err(e) => return Err(e),
            }
        }
        Ok(written)
    }

    /// works just like read except that multiple buffers are filled.
    /// reads iov_count buffers from the file
    /// associated with the file descriptor fd into the buffers described by iov ("scatter input")
    pub async fn sys_readv(
        &self,
        fd: FileDesc,
        iov_ptr: UserInPtr<IoVecOut>,
        iov_count: usize,
    ) -> SysResult {
        info!("readv: fd={:?}, iov={:?}, count={}", fd, iov_ptr, iov_count);
        // `do_readv`: the descriptor (`EBADF`) before the iovec array
        // (`EFAULT`, `EINVAL`).
        let proc = self.linux_process();
        let file_like = proc.get_file_like(fd)?;
        let mut iovs = self.read_iovecs(iov_ptr, iov_count)?;
        let total_len = iovs
            .total_len()
            .min(crate::net::message_io_cap_for(&file_like, false));
        // Mirror the sys_read hybrid buffer: many readv callers (e.g. socket
        // headers + payload split into two small iovecs) request totals well
        // under 512 B, so keep those alloc-free.
        const STACK_BUF: usize = 512;
        let mut stack_buf = [0u8; STACK_BUF];
        let mut heap_buf: alloc::vec::Vec<u8> = if total_len > STACK_BUF {
            crate::try_zeroed_buf(total_len)?
        } else {
            alloc::vec::Vec::new()
        };
        let buf: &mut [u8] = if total_len > STACK_BUF {
            &mut heap_buf[..]
        } else {
            &mut stack_buf[..total_len]
        };
        let len = file_like.read(buf).await?;
        iovs.write_from_buf(&buf[..len])?;
        Ok(len)
    }

    /// works just like write except that multiple buffers are written out.
    /// writes iov_count buffers of data described
    /// by iov to the file associated with the file descriptor fd ("gather output").
    ///
    /// There is deliberately NO total-length limit here. Linux caps a writev
    /// only at `MAX_RW_COUNT` (~2 GiB); rejecting large totals with `EINVAL`
    /// instead is what killed every GLX client against the now-working
    /// Xwayland: xcb flushes big requests as `writev(fd, [queue, header,
    /// payload], 3)`, and an uncompressed `PutImage` of a 300×300 window is
    /// ~352 KiB — the old `> SYSCALL_IO_MAX -> EINVAL` answer made xcb mark
    /// the connection dead and the client exit with "XIO: fatal IO error 22
    /// (Invalid argument)" right after its window appeared. Instead, gather
    /// through a bounded kernel buffer in `SYSCALL_IO_MAX` chunks — the same
    /// bounded-copy iteration Linux does — and report a partial count when a
    /// later chunk cannot proceed (POSIX short write; xcb and stdio both
    /// resume from it).
    pub async fn sys_writev(
        &self,
        fd: FileDesc,
        iov_ptr: UserInPtr<IoVecIn>,
        iov_count: usize,
    ) -> SysResult {
        info!(
            "writev: fd={:?}, iov={:?}, count={}",
            fd, iov_ptr, iov_count
        );
        // `do_writev`: the descriptor before the iovec array.
        let proc = self.linux_process();
        let file_like = proc.get_file_like(fd)?;
        let iovs = self.read_iovecs(iov_ptr, iov_count)?;
        let total = iovs.total_len();
        let waits = self.waits_for_room(&file_like);
        // A disk's node: written asleep, as in `sys_write`.
        let disk = file_like
            .downcast_ref::<linux_object::fs::File>()
            .filter(|file| file.is_block_dev());
        let _turn = served_write_turn(&file_like).await;
        let mut buf =
            crate::try_zeroed_buf(total.min(crate::net::message_io_cap_for(&file_like, true)))?;
        let mut written = 0usize;
        while written < total {
            let n = iovs.read_bytes_at(written, &mut buf)?;
            if n == 0 {
                break;
            }
            // stdout/stderr only — see sys_write.
            if <FileDesc as Into<i32>>::into(fd) <= 2 {
                super::xdiag::tee(&buf[..n]);
            }
            if !self.hunter_allows_write(&file_like, &buf[..n]) {
                // hunter refused (ransomware, see `hunter_gate`): what was
                // already written stands, as for any mid-stream failure.
                if written > 0 {
                    break;
                }
                return Err(LxError::EPERM);
            }
            let res = match disk {
                Some(file) => match file.write_asleep(&buf[..n]).await {
                    Some(res) => res,
                    None => file_like.write(&buf[..n]),
                },
                None => file_like.write(&buf[..n]),
            };
            match res {
                Ok(w) => {
                    written += w;
                    // A pipe that took part of a chunk has no room for the
                    // rest yet; a blocking writer waits for it (below, on
                    // the next `Again`) rather than stopping short.
                    if w < n && !waits {
                        break;
                    }
                }
                Err(e) => match after_write_error(e, waits, written) {
                    // As in `sys_write`: a wait that ends without room
                    // leaves what is already in as the answer.
                    AfterWriteError::Wait => match wait_for_write_room(&file_like).await {
                        Ok(_) => {}
                        Err(_) if written > 0 => break,
                        Err(e) => return Err(e),
                    },
                    // Progress already made: report the partial count; the
                    // error will surface on the caller's next write. Erroring
                    // here instead would make the caller believe NOTHING was
                    // written and resend bytes the file already consumed.
                    AfterWriteError::Partial => {
                        self.raise_sigpipe_after_partial(e, &file_like);
                        break;
                    }
                    AfterWriteError::Fail => {
                        self.raise_sigpipe_if_due(e, self.is_stream(&file_like));
                        return Err(e);
                    }
                },
            }
        }
        Ok(written)
    }

    /// `preadv2`: [`sys_preadv`](Self::sys_preadv) plus per-call flags
    /// (see [linux man preadv2(2)](https://www.man7.org/linux/man-pages/man2/readv.2.html)).
    ///
    /// An offset of -1 means "use and update the current file position", i.e.
    /// plain `readv`. The RWF_* flags request behaviours this kernel does not
    /// implement (NOWAIT, HIPRI, DSYNC, ...), so any non-zero flag answers
    /// `EOPNOTSUPP` — the documented reply for unsupported flags, which callers
    /// treat as "fall back to preadv". Silently accepting RWF_NOWAIT and then
    /// blocking would be worse than refusing it.
    pub async fn sys_preadv2(
        &self,
        fd: FileDesc,
        iov_ptr: UserInPtr<IoVecOut>,
        iov_count: usize,
        offset: i64,
        flags: usize,
    ) -> SysResult {
        if flags != 0 {
            return Err(LxError::EOPNOTSUPP);
        }
        if offset == -1 {
            return self.sys_readv(fd, iov_ptr, iov_count).await;
        }
        self.sys_preadv(fd, iov_ptr, iov_count, offset as u64).await
    }

    /// `pwritev2`: [`sys_pwritev`](Self::sys_pwritev) plus per-call flags
    /// (see [linux man pwritev2(2)](https://www.man7.org/linux/man-pages/man2/readv.2.html)).
    ///
    /// Offset -1 falls back to `writev` semantics. `RWF_DSYNC`/`RWF_SYNC`
    /// make the file durable after the write (`fsync`, which on EclipseFS
    /// is one fsync log record). `RWF_ATOMIC` writes all or nothing, untorn
    /// by a crash, where `statx(STATX_WRITE_ATOMIC)` says the file can: one
    /// segment whose length is a power of two within the file's atomic unit,
    /// at an offset aligned to it, else `EINVAL`; `EOPNOTSUPP` on other
    /// filesystems. The other flags answer `EOPNOTSUPP` for the same reason
    /// as [`sys_preadv2`](Self::sys_preadv2).
    pub async fn sys_pwritev2(
        &self,
        fd: FileDesc,
        iov_ptr: UserInPtr<IoVecIn>,
        iov_count: usize,
        offset: i64,
        flags: usize,
    ) -> SysResult {
        if flags & !(RWF_DSYNC | RWF_SYNC | RWF_ATOMIC) != 0 {
            return Err(LxError::EOPNOTSUPP);
        }
        let written = if flags & RWF_ATOMIC != 0 {
            self.pwrite_atomic(fd, iov_ptr, iov_count, offset)?
        } else if offset == -1 {
            self.sys_writev(fd, iov_ptr, iov_count).await?
        } else {
            self.sys_pwritev(fd, iov_ptr, iov_count, offset as u64)
                .await?
        };
        if flags & (RWF_DSYNC | RWF_SYNC) != 0 && written > 0 {
            let file = self.linux_process().get_file(fd)?;
            file.inode().sync_all()?;
        }
        Ok(written)
    }

    /// The `RWF_ATOMIC` write of [`sys_pwritev2`](Self::sys_pwritev2).
    fn pwrite_atomic(
        &self,
        fd: FileDesc,
        iov_ptr: UserInPtr<IoVecIn>,
        iov_count: usize,
        offset: i64,
    ) -> SysResult {
        let file = self.linux_process().get_file(fd)?;
        let (min, max) = linux_object::fs::eclipsefs_atomic_write_unit(&file.inode())
            .ok_or(LxError::EOPNOTSUPP)?;
        // One segment (`stx_atomic_write_segments_max`).
        if iov_count != 1 {
            return Err(LxError::EINVAL);
        }
        let iovs = self.read_iovecs(iov_ptr, iov_count)?;
        let len = iovs.total_len();
        let pos = if offset == -1 {
            file.seek(SeekFrom::Current(0))?
        } else {
            linux_object::fs::user_offset(offset as u64)?
        };
        if !atomic_write_valid(len, pos, min as usize, max as usize) {
            return Err(LxError::EINVAL);
        }
        let mut buf = crate::try_zeroed_buf(len)?;
        if iovs.read_bytes_at(0, &mut buf)? != len {
            return Err(LxError::EFAULT);
        }
        let n = file.write_atomic_at(pos, &buf)?;
        if offset == -1 {
            file.seek(SeekFrom::Start(pos + n as u64))?;
        }
        Ok(n)
    }

    /// repositions the offset of the open file associated with the file descriptor fd
    /// to the argument offset according to the directive whence
    pub fn sys_lseek(&self, fd: FileDesc, offset: i64, whence: usize) -> SysResult {
        const SEEK_DATA: usize = 3;
        const SEEK_HOLE: usize = 4;
        let proc = self.linux_process();
        // `ksys_lseek`: the descriptor (`EBADF`) before the whence
        // (`EINVAL`), so `lseek(-1, 0, 99)` is `EBADF`.
        let file_like = proc.get_open_file_like(fd)?;
        if whence == SEEK_DATA || whence == SEEK_HOLE {
            let file = file_like.downcast_ref::<File>().ok_or(LxError::EINVAL)?;
            // A pipe or a FIFO has no `llseek` at all, so `vfs_llseek` fails
            // before the `whence` is looked at and all five answer ESPIPE.
            // Asking the file where it is now is how `File::seek` already
            // answers that, and it moves nothing. Without it these two
            // whences computed a position from an inode size of zero, which
            // puts every offset at or past the end, and answered ENXIO --
            // which a caller reads as "this is a seekable file and there is
            // no data from here on", so it treats the pipe as fully sparse
            // and stops reading it.
            file.seek(SeekFrom::Current(0))?;
            let pos = match linux_object::fs::eclipsefs_seek(file, whence, offset) {
                Some(r) => r?,
                None => {
                    match linux_object::fs::seek_data_hole_of(file, whence == SEEK_DATA, offset) {
                        Some(r) => r?,
                        None => {
                            seek_data_hole_generic(file.metadata()?.size as u64, whence, offset)?
                        }
                    }
                }
            };
            file.seek(SeekFrom::Start(pos))?;
            return Ok(pos as usize);
        }
        let pos = super::seek::espipe_first(&file_like, whence, seek_from(whence, offset))?;
        info!("lseek: fd={:?}, pos={:?}", fd, pos);

        // Use the FileLike seek so it works on non-`File` fds too — notably the
        // DRM PRIME dma-buf fd, which Mesa's software importer sizes with
        // lseek(SEEK_END). `get_file` would reject it with EBADF.
        let offset = file_like.seek(pos)?;
        Ok(offset as usize)
    }

    /// `faccessat(2)`'s mode word, which `do_faccessat()` validates rather than
    /// masks: `if (mode & ~S_IRWXO) return -EINVAL;`.
    ///
    /// Masking it with `& 0o7` instead turned a bad constant into F_OK, so
    /// `access(path, 8)` answered "yes, you may" for any file that merely
    /// exists -- the one answer a permission probe must never invent.
    fn access_mode(mode: usize) -> linux_object::error::LxResult<u16> {
        if mode & !0o7 != 0 {
            return Err(LxError::EINVAL);
        }
        Ok(mode as u16)
    }

    /// What `truncate(2)` says about the type of what the path names, before
    /// it asks anything about permissions (`do_sys_truncate`, `fs/open.c`):
    ///
    /// ```c
    /// error = -EISDIR;
    /// if (S_ISDIR(inode->i_mode)) goto dput_and_out;
    /// error = -EINVAL;
    /// if (!S_ISREG(inode->i_mode)) goto dput_and_out;
    /// ...
    /// error = inode_permission(idmap, inode, MAY_WRITE);
    /// ```
    ///
    /// Nothing asked this here: the write check went first, so `truncate`
    /// of a directory the caller could not write was `EACCES`, and of a
    /// device, a fifo or a socket in a ramfs it was whatever `resize` on a
    /// non-file answered (`EISDIR`, for a character device).
    fn truncate_type(type_: FileType) -> linux_object::error::LxResult {
        match type_ {
            FileType::Dir => Err(LxError::EISDIR),
            FileType::File => Ok(()),
            _ => Err(LxError::EINVAL),
        }
    }

    /// What `ftruncate(2)` says about the type of what the descriptor is open
    /// on: `EINVAL` for anything but a regular file (`do_sys_ftruncate`:
    /// `if (!S_ISREG(inode->i_mode) || !(f.file->f_mode & FMODE_WRITE))
    /// goto out_putf;` with `error = -EINVAL`). A directory is not `EISDIR`
    /// here, unlike `truncate`; the descriptor's own openness for writing is
    /// still the file's to judge.
    fn ftruncate_type(type_: FileType) -> linux_object::error::LxResult {
        if type_ == FileType::File {
            Ok(())
        } else {
            Err(LxError::EINVAL)
        }
    }

    /// `RLIMIT_FSIZE` on a call that sets a regular file's length
    /// (`inode_newsize_ok`): growing it past the limit is `EFBIG`, and a
    /// `SIGXFSZ`. A write's share of the limit is the file's to apply
    /// (`linux_object::fs::File`), and its signal the dispatcher's.
    ///
    /// Nothing here asked it at all once: the limit was stored, read back by
    /// `getrlimit` and never compared against anything, so
    /// `ftruncate(fd, 1 << 50)` from any process went straight to the
    /// filesystem. On the RAM-backed roots this kernel runs on, a `resize`
    /// commits every block it grows by, which is how one `ftruncate` to ~456
    /// MiB took the desktop out of memory (the incident this file's `warn!`
    /// below was added for). Then it was asked of every new length, so a file
    /// already past the limit could not be cut down to one that still was,
    /// and it came without the signal.
    fn check_fsize_growth(&self, size: u64, new_len: u64) -> linux_object::error::LxResult {
        let limit =
            self.linux_process()
                .rlimit(linux_object::process::RLIMIT_FSIZE, None, false)?;
        if grows_past_fsize(limit.cur, size, new_len) {
            warn!(
                "[rlimit] EFBIG: len={} > RLIMIT_FSIZE={} comm={}",
                new_len,
                limit.cur,
                self.zircon_process().name(),
            );
            self.raise_sigxfsz();
            return Err(LxError::EFBIG);
        }
        Ok(())
    }

    /// cause the regular file named by path to be truncated to a size of precisely length bytes.
    pub fn sys_truncate(&self, path: UserInPtr<u8>, len: usize) -> SysResult {
        let path = &*path.as_c_path()?;
        info!("truncate: path={:?}, len={}", path, len);
        let len = linux_object::fs::user_len(len)?;
        let proc = self.linux_process();
        let (inode, walked) = proc.lookup_inode_walked(FileDesc::CWD, path, true)?;
        let metadata = inode.metadata()?;
        Self::truncate_type(metadata.type_)?;
        proc.check_access(&metadata, 0o2, true)?;
        // `security_path_truncate`.
        if linux_object::landlock::current().is_some() {
            linux_object::landlock::fs::path_check(
                &proc.root_inode(),
                &walked.path(),
                Some(&inode),
                linux_object::landlock::access_fs::TRUNCATE,
            )?;
        }
        self.check_fsize_growth(metadata.size as u64, len as u64)?;
        if inode.fs_flags().map_or(false, |f| f & 0x30 != 0) {
            return Err(LxError::EPERM);
        }
        linux_object::fs::setid::remove_privs_of(proc, &inode, &metadata)?;
        linux_object::fs::resize_cached(&inode, len)
            .map_err(|e| linux_object::fs::fs_grow_error(&inode, e))?;
        Ok(0)
    }

    /// cause the regular file referenced by fd to be truncated to a size of precisely length bytes.
    pub fn sys_ftruncate(&self, fd: FileDesc, len: usize) -> SysResult {
        info!("ftruncate: fd={:?}, len={}", fd, len);
        // A negative length is EINVAL in Linux, not a request to grow the
        // file to sixteen exabytes.
        let len = linux_object::fs::user_len(len)?;
        let proc = self.linux_process();
        // A socket or an eventfd is "not a regular file" too.
        let file = proc.get_open_file_or(fd, LxError::EINVAL)?;
        let metadata = file.metadata()?;
        Self::ftruncate_type(metadata.type_)?;
        // `do_ftruncate`: a descriptor not open for writing is the same
        // `EINVAL` as a non-file (`!S_ISREG(..) || !(f_mode & FMODE_WRITE)`),
        // not the `EBADF` that `File::set_len` answers further down. That
        // `EBADF` is `fallocate`'s errno, and `ftruncate` does not share it.
        if !file.flags().writable() {
            return Err(LxError::EINVAL);
        }
        // `hook_file_truncate`: what the file was opened with decides.
        if !file.landlock_optional(linux_object::landlock::access_fs::TRUNCATE, None) {
            return Err(LxError::EACCES);
        }
        self.check_fsize_growth(metadata.size as u64, len as u64)?;
        // The desktop OOM was a single ftruncate growing one RAM-backed file
        // to ~456 MiB (117k live 4 KiB ramfs blocks in one resize). Name any
        // suspicious-sized truncate loudly: which file, how big, and who.
        if len >= 16 * 1024 * 1024 {
            warn!(
                "[ftruncate] BIG: len={} MiB path={} comm={}",
                len >> 20,
                file.path(),
                self.zircon_process().name(),
            );
        }
        // File seals: a memfd sealed against shrinking or growing refuses the
        // resize with EPERM (fcntl(2), F_SEAL_SHRINK / F_SEAL_GROW).
        if !linux_object::fs::memfd_resize_allowed(&file.inode(), len as u64) {
            return Err(LxError::EPERM);
        }
        linux_object::fs::setid::remove_privs_of(proc, &file.inode(), &metadata)?;
        file.set_len(len as u64)?;
        // Leak telemetry: the desktop OOM is unfreed memfd content, and
        // ftruncate is the call that sizes memfds — every 64th call, log the
        // live-memfd census (count, sizes, strong refs) so the growth and its
        // holder are visible in real time without waiting for the OOM.
        {
            use core::sync::atomic::{AtomicUsize, Ordering};
            static FTRUNCATE_N: AtomicUsize = AtomicUsize::new(0);
            if FTRUNCATE_N
                .fetch_add(1, Ordering::Relaxed)
                .is_multiple_of(64)
            {
                linux_object::fs::memfd_dump_live(8);
            }
        }
        Ok(0)
    }

    /// Announce an intention to access file data in a specific pattern
    /// (`posix_fadvise`). Acting on the hint is optional -- `generic_fadvise`
    /// itself does nothing for NORMAL, RANDOM and SEQUENTIAL on a backing
    /// device without readahead tuning -- but *which* hints exist is not, so
    /// an advice value this kernel has never heard of is `EINVAL` rather than
    /// a silent success.
    pub fn sys_fadvise64(
        &self,
        fd: FileDesc,
        offset: usize,
        len: usize,
        advice: usize,
    ) -> SysResult {
        info!(
            "fadvise64: fd={:?}, offset={}, len={}, advice={}",
            fd, offset, len, advice
        );
        // Honour Linux's EBADF for an invalid descriptor.
        let file = self.linux_process().get_open_file_like(fd)?;
        // `generic_fadvise` answers ESPIPE for a FIFO before it ever looks at
        // the hint: a node from `mkfifo` or a pipe from `pipe2`, which is a
        // FIFO to `fstat` as well.
        if matches!(file.metadata(), Ok(m) if m.type_ == FileType::NamedPipe) {
            return Err(LxError::ESPIPE);
        }
        // `generic_fadvise`: `len < 0` is EINVAL, judged after the FIFO test
        // and before the advice word. `len` is a `loff_t`; as a `usize` a
        // negative one was a very long hint, taken.
        crate::intarg::loff_len(len)?;
        if !fadvise_advice_known(advice) {
            return Err(LxError::EINVAL);
        }
        Ok(0)
    }

    /// Manipulate the allocated disk space for the file referenced by `fd`
    /// (`fallocate`).
    ///
    /// The `mode` word used to be read only for the one value `0`; everything
    /// else fell through to a successful no-op. Two of those modes promise the
    /// caller that the range **reads back as zeros afterwards**, and a no-op
    /// that claims success is how a caller ends up reading the old bytes out
    /// of a hole it believes it punched. There is no hole here to punch --
    /// these filesystems have no extent map to poke a gap into -- but the
    /// observable half of the promise is a write of zeros, so that is what the
    /// call does. The modes that shift a file's contents (COLLAPSE_RANGE,
    /// INSERT_RANGE) cannot be served at all, and say so with the same
    /// `EOPNOTSUPP` a Linux filesystem without support for them gives.
    pub fn sys_fallocate(&self, fd: FileDesc, mode: usize, offset: usize, len: usize) -> SysResult {
        info!(
            "fallocate: fd={:?}, mode={:#x}, offset={}, len={}",
            fd, mode, offset, len
        );
        // The order is `ksys_fallocate` then `vfs_fallocate`: the descriptor
        // first, then the offset and length, then the mode, then the
        // descriptor's ACCESS mode, then what kind of file this is. Which
        // matters at the one step where two of them can both be wrong: a
        // caller probing for a mode on a read-only descriptor is told about
        // the mode, not about the descriptor.
        let file_like = self.linux_process().get_open_file_like(fd)?;
        // `fallocate(2)`: EINVAL for a negative offset or a length that is
        // not positive.
        let offset = linux_object::fs::user_len(offset)?;
        let len = linux_object::fs::user_len(len)?;
        if len == 0 {
            return Err(LxError::EINVAL);
        }
        let op = fallocate_op(mode)?;
        let flags = file_like.flags();
        // EBADF for a descriptor not open for writing. `set_len` and `write_at`
        // both check this, but only once they are reached: without the check
        // here, `fallocate(ro_fd, 0, 0, 1)` on a file already that long
        // reported success on a descriptor it may not write a byte through.
        if !flags.writable() {
            return Err(LxError::EBADF);
        }
        let zeroing = matches!(op, FallocateOp::ZeroRange { .. });
        // `vfs_fallocate`'s `EPERM` for a punch is about an append-only
        // INODE (`IS_APPEND`, `chattr +a`), which nothing here can set; a
        // descriptor opened `O_APPEND` punches like any other.
        // A socket, an eventfd, an epoll: neither a regular file nor a block
        // device, which is `ENODEV` (`vfs_fallocate`), not `EBADF`.
        let file = file_like
            .downcast_arc::<linux_object::fs::File>()
            .map_err(|_| LxError::ENODEV)?;
        let meta = file.metadata()?;
        let resizable = match meta.type_ {
            FileType::File => true,
            FileType::Dir => return Err(LxError::EISDIR),
            FileType::NamedPipe => return Err(LxError::ESPIPE),
            // `S_ISBLK` is allowed. A block device has every one of its blocks
            // already, so there is nothing to preallocate and no length to
            // change -- but an order to zero a range is still an order to zero
            // it, and answering that one with a no-op would be the same lie.
            FileType::BlockDevice => false,
            _ => return Err(LxError::ENODEV),
        };
        let end = offset.checked_add(len).ok_or(LxError::EFBIG)?;
        // `shmem_fallocate`: a memfd sealed against growing refuses a range
        // past its end, `FALLOC_FL_KEEP_SIZE` or not, and one sealed against
        // writes refuses a punch or a zeroing.
        if !linux_object::fs::memfd_grow_allowed(&file.inode(), end as u64)
            || (zeroing && !linux_object::fs::memfd_write_allowed(&file.inode()))
        {
            return Err(LxError::EPERM);
        }
        let keep_size = match op {
            FallocateOp::Allocate { keep_size } | FallocateOp::ZeroRange { keep_size } => keep_size,
        };
        let grows = resizable && !keep_size;
        // Only a call that grows the file answers to `RLIMIT_FSIZE`
        // (`shmem_fallocate`, `ext4_fallocate`: `inode_newsize_ok` when the
        // new end is past `i_size`), and before anything is allocated.
        if grows {
            self.check_fsize_growth(meta.size as u64, end as u64)?;
        }
        // EclipseFS has an extent map: real preallocation, and a punched
        // hole that gives its blocks back instead of a write of zeros.
        if resizable {
            if let Some(res) =
                linux_object::fs::eclipsefs_fallocate(&file, mode as u32, offset as u64, len as u64)
            {
                res?;
                return Ok(0);
            }
        }
        fs_flags::fallocate_allowed(&file.inode(), mode)?;
        // A tmpfs takes the room now (`shmem_fallocate`), so writes into the
        // range cannot run out of it (xfstests generic/274), and it still
        // reads as a hole to `SEEK_DATA`.
        if matches!(op, FallocateOp::Allocate { .. }) && resizable {
            if let Some(res) = file.inode().preallocate(offset, len) {
                res.map_err(|e| linux_object::fs::fs_grow_error(&file.inode(), e))?;
            }
        }
        if grows && end > meta.size {
            file.set_len(end as u64)?;
        }
        // A punch gives the blocks back where the filesystem can (a tmpfs):
        // zeros written over the range kept them, so it was still data to
        // `SEEK_DATA` (xfstests generic/539).
        if mode & FALLOC_FL_PUNCH_HOLE != 0 {
            if let Some(res) = linux_object::fs::punch_cached(&file.inode(), offset, len) {
                res?;
                return Ok(0);
            }
        }
        if zeroing {
            // Where the file does not grow, only the part of the range that is
            // inside it can be made to read as zeros -- past the end it
            // already does.
            let zero_end = if grows { end } else { end.min(meta.size) };
            let mut at = offset;
            let zeros = alloc::vec![0u8; FALLOCATE_ZERO_CHUNK.min(zero_end.saturating_sub(at))];
            while at < zero_end {
                let n = zeros.len().min(zero_end - at);
                let written = file.fill_at(at as u64, &zeros[..n])?;
                if written == 0 {
                    return Err(LxError::EIO);
                }
                at += written;
            }
        }
        Ok(0)
    }

    /// copies data between one file descriptor and another.
    pub async fn sys_sendfile(
        &self,
        out_fd: FileDesc,
        in_fd: FileDesc,
        mut offset_ptr: UserInOutPtr<u64>,
        count: usize,
    ) -> SysResult {
        // `SYSCALL_DEFINE4(sendfile64)` copies `*offset` in first; then
        // `do_sendfile` takes the input (`EBADF` unless it is open for
        // reading), checks its window (`rw_verify_area`), and only then the
        // output (`EBADF` unless open for writing, `EINVAL` when it is
        // `O_APPEND`, from `do_splice_direct`).
        let read_offset = if offset_ptr.is_null() {
            None
        } else {
            Some(offset_ptr.read()?)
        };
        let proc = self.linux_process();
        let in_file = proc.get_open_file_like(in_fd)?;
        if !in_file.flags().readable() {
            return Err(LxError::EBADF);
        }
        // `rw_verify_area` runs before any clamp to `MAX_RW_COUNT`, and its
        // first line is `if ((ssize_t) count < 0) return -EINVAL`, offset or
        // not: `SIZE_MAX` is `EINVAL` (the idiom Linux takes is `SSIZE_MAX`).
        // The window test below alone let it through.
        linux_object::fs::user_len(count)?;
        if let Some(offset) = read_offset {
            linux_object::fs::user_offset_end(offset, count)?;
        }
        // Any file-like will do as the output: `sendfile(2)`'s reason to
        // exist is `out_fd` being a socket, and a socket is not a `File`.
        let out_file = proc.get_open_file_like(out_fd)?;
        if !out_file.flags().writable() {
            return Err(LxError::EBADF);
        }
        if out_file.flags().is_append() {
            return Err(LxError::EINVAL);
        }
        self.copy_files(
            &in_file,
            &mut offset_ptr,
            read_offset,
            &out_file,
            &mut UserInOutPtr::from(0usize),
            None,
            count,
        )
        .await
    }

    /// copies data between one file descriptor and anothe, read from specified offset and write new offset back
    pub async fn sys_copy_file_range(
        &self,
        in_fd: FileDesc,
        mut in_offset: UserInOutPtr<u64>,
        out_fd: FileDesc,
        mut out_offset: UserInOutPtr<u64>,
        count: usize,
        flags: usize,
    ) -> SysResult {
        info!(
            "copy_file_range: in={:?}, out={:?}, in_offset={:?}, out_offset={:?}, count={}, flags={}",
            in_fd, out_fd, in_offset, out_offset, count, flags
        );
        // `SYSCALL_DEFINE6(copy_file_range)`: both descriptors, then both
        // offsets copied in, then the flag word -- which Linux reserves, so
        // that the day one means something a program can tell a kernel that
        // honoured it from a kernel that dropped it.
        let proc = self.linux_process();
        let in_file = proc.get_open_file_like(in_fd)?;
        let out_file = proc.get_open_file_like(out_fd)?;
        let read_offset = if in_offset.is_null() {
            None
        } else {
            Some(in_offset.read()?)
        };
        let write_offset = if out_offset.is_null() {
            None
        } else {
            Some(out_offset.read()?)
        };
        copy_file_range_flags(flags)?;
        // `generic_file_rw_checks`: a directory on either side is `EISDIR`,
        // anything but two regular files `EINVAL` (since 5.3 this call is
        // for files only; `sendfile` and `splice` are for the rest), then
        // the access modes and an `O_APPEND` output are `EBADF`.
        let kinds = [copy_file_kind(&in_file)?, copy_file_kind(&out_file)?];
        if kinds.contains(&Some(FileType::Dir)) {
            return Err(LxError::EISDIR);
        }
        if kinds.iter().any(|k| *k != Some(FileType::File)) {
            return Err(LxError::EINVAL);
        }
        if !in_file.flags().readable()
            || !out_file.flags().writable()
            || out_file.flags().is_append()
        {
            return Err(LxError::EBADF);
        }
        // Both offsets are `off_t` read from a user pointer, and both are
        // *walked* by the copy below, so each needs the window checked and not
        // just the starting position -- see `user_offset_end`. Unvalidated, a
        // negative one arrived here as a number near 2^64 and went straight
        // into `read_at`/`seek`, and the `+=` further down wrapped on top.
        // `rw_verify_area` asks this after the checks above.
        for &offset in [read_offset, write_offset].iter().flatten() {
            linux_object::fs::user_offset_end(offset, count)?;
        }
        if let (Some(src), Some(dst)) = (
            in_file.downcast_ref::<File>(),
            out_file.downcast_ref::<File>(),
        ) {
            super::copy_checks::copy_file_checks(src, read_offset, dst, write_offset, count)?;
        }
        self.copy_files(
            &in_file,
            &mut in_offset,
            read_offset,
            &out_file,
            &mut out_offset,
            write_offset,
            count,
        )
        .await
    }

    /// The copy `sendfile` and `copy_file_range` share once each has judged
    /// its arguments: a reflink where one can be made, else `copy_range`,
    /// and the explicit offsets written back.
    #[allow(clippy::too_many_arguments)]
    async fn copy_files(
        &self,
        in_file: &Arc<dyn FileLike>,
        in_offset: &mut UserInOutPtr<u64>,
        read_offset: Option<u64>,
        out_file: &Arc<dyn FileLike>,
        out_offset: &mut UserInOutPtr<u64>,
        write_offset: Option<u64>,
        count: usize,
    ) -> SysResult {
        // Two files of one EclipseFS mount at block-aligned offsets: share
        // the blocks (a reflink, as btrfs does here) instead of copying them.
        if let (Some(src), Some(dst)) = (
            in_file.downcast_ref::<File>(),
            out_file.downcast_ref::<File>(),
        ) {
            if src.flags().readable() && dst.flags().writable() {
                let src_pos = match read_offset {
                    Some(off) => off,
                    None => src.seek(SeekFrom::Current(0))?,
                };
                let dst_pos = match write_offset {
                    Some(off) => off,
                    None => dst.seek(SeekFrom::Current(0))?,
                };
                if let Some(res) = linux_object::fs::eclipsefs_copy_reflink(
                    src,
                    src_pos,
                    dst,
                    dst_pos,
                    count as u64,
                ) {
                    let n = res?;
                    match read_offset {
                        Some(_) => in_offset.write(src_pos + n)?,
                        None => {
                            src.seek(SeekFrom::Start(src_pos + n))?;
                        }
                    }
                    match write_offset {
                        Some(_) => out_offset.write(dst_pos + n)?,
                        None => {
                            dst.seek(SeekFrom::Start(dst_pos + n))?;
                        }
                    }
                    return Ok(n as usize);
                }
            }
        }
        let waits = self.waits_for_room(out_file);
        let copied = copy_range(in_file, read_offset, out_file, write_offset, count, waits)
            .await
            .inspect_err(|&e| self.raise_sigpipe_if_due(e, self.is_stream(out_file)))?;
        if let Some(off) = copied.in_offset {
            in_offset.write(off)?;
        }
        if let Some(off) = copied.out_offset {
            out_offset.write(off)?;
        }
        Ok(copied.moved)
    }
}

/// What `copy_file_range` asks of each side before anything else: the type
/// of the file behind it, or `None` for a descriptor that is no file at all
/// (a socket, an eventfd), which is refused like any other non-regular one.
fn copy_file_kind(file: &Arc<dyn FileLike>) -> LxResult<Option<FileType>> {
    match file.downcast_ref::<File>() {
        Some(f) => Ok(Some(f.metadata()?.type_)),
        None => Ok(None),
    }
}

/// What `copy_range` moved and where the explicit offsets now stand: each
/// advanced by the bytes that reached the output, `None` where the caller gave
/// none (that side used and moved its own position).
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Copied {
    pub moved: usize,
    pub in_offset: Option<u64>,
    pub out_offset: Option<u64>,
}

/// Copy up to `count` bytes from `in_file` to `out_file`, the way
/// `do_splice_direct` does for `sendfile(2)` and `copy_file_range(2)`: **what
/// the input hands over is what the output took**, and a call that moved
/// anything reports that count rather than an error.
///
/// The old loop read a chunk, then wrote it with `?` on every write: a full
/// socket or pipe answered `EAGAIN` after some chunks were already out, the
/// error came back with no count, and the caller -- a web server sending a
/// file -- resent from the same offset, so the peer received the head of the
/// file twice. A blocking socket got that `EAGAIN` too, where `write(2)` on
/// the same fd waits. And a write of 0 bytes was reported as `EBADF`.
///
/// Now a write error goes through `after_write_error`, exactly as `write(2)`
/// does: wait for room when the fd is a blocking pipe or socket, report the
/// bytes already moved when there are any, and only fail when nothing moved.
/// The input position (`*off_in` or the fd's own) ends after the last byte
/// delivered, the output fd's own position is never touched when `off_out`
/// is given, and a chunk is `SYSCALL_IO_MAX`, not 1 KiB.
pub(crate) async fn copy_range(
    in_file: &Arc<dyn FileLike>,
    in_offset: Option<u64>,
    out_file: &Arc<dyn FileLike>,
    out_offset: Option<u64>,
    count: usize,
    waits: bool,
) -> linux_object::error::LxResult<Copied> {
    // EBADF for descriptors opened the wrong way round. `do_sendfile`
    // makes the same two checks, so they belong here and not at either
    // caller.
    if !in_file.flags().readable() || !out_file.flags().writable() {
        return Err(LxError::EBADF);
    }
    let read_start = match in_offset {
        Some(off) => off,
        None => in_file.seek(SeekFrom::Current(0))?,
    };
    // `MAX_RW_COUNT` (`do_sendfile`); a signal ends the copy between chunks.
    let count = count.min(0x7fff_f000);
    let mut buffer = crate::try_zeroed_buf(count.min(super::SYSCALL_IO_MAX))?;
    let mut moved = 0usize;
    let mut error = None;
    'copy: while moved < count {
        if let Err(e) = linux_object::process::check_signals() {
            error = Some(e);
            break;
        }
        let len = buffer.len().min(count - moved);
        // `user_offset_end` bounds the whole window for an explicit offset;
        // `checked_add` keeps the fd's own position honest too.
        let read_at = read_start
            .checked_add(moved as u64)
            .ok_or(LxError::EOVERFLOW)?;
        let read_len = match in_file.read_at(read_at, &mut buffer[..len]).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) => {
                error = Some(e);
                break;
            }
        };
        let mut written = 0usize;
        while written < read_len {
            let chunk = &buffer[written..read_len];
            let res = match out_offset {
                Some(off) => out_file.write_at(off + (moved + written) as u64, chunk),
                None => out_file.write(chunk),
            };
            match res {
                Ok(0) => {
                    moved += written;
                    break 'copy;
                }
                Ok(n) => written += n,
                Err(e) => match after_write_error(e, waits, moved + written) {
                    // As in `sys_write`: a wait that ends without room (a
                    // signal, `SO_SNDTIMEO`) leaves what is already out as
                    // the answer, and the input position still moves past it.
                    AfterWriteError::Wait => {
                        if let Err(e) = wait_for_write_room(out_file).await {
                            moved += written;
                            error = Some(e);
                            break 'copy;
                        }
                    }
                    AfterWriteError::Partial => {
                        moved += written;
                        break 'copy;
                    }
                    AfterWriteError::Fail => {
                        error = Some(e);
                        break 'copy;
                    }
                },
            }
        }
        moved += written;
    }
    if moved == 0 {
        if let Some(e) = error {
            return Err(e);
        }
    }
    let in_offset = match in_offset {
        Some(_) => Some(read_start + moved as u64),
        None => {
            in_file.seek(SeekFrom::Current(moved as i64))?;
            None
        }
    };
    Ok(Copied {
        moved,
        in_offset,
        out_offset: out_offset.map(|off| off + moved as u64),
    })
}

/// The file `fsync(2)` and `fdatasync(2)` flush, or the `EINVAL` Linux gives
/// a descriptor whose file has no `fsync` to call (`vfs_fsync_range`): a
/// pipe, a FIFO, a socket, an eventfd. `EBADF` only when `fd` is not open.
fn fsync_target(
    proc: &linux_object::process::LinuxProcess,
    fd: FileDesc,
) -> LxResult<Arc<linux_object::fs::File>> {
    let file = proc.get_open_file_or(fd, LxError::EINVAL)?;
    if matches!(
        file.metadata().map(|m| m.type_),
        Ok(FileType::NamedPipe | FileType::Socket)
    ) {
        return Err(LxError::EINVAL);
    }
    Ok(file)
}

impl Syscall<'_> {
    /// causes all buffered modifications to file metadata and data to be written to the underlying file systems.
    pub fn sys_sync(&self) -> SysResult {
        info!("sync:");
        self.sync_all_filesystems()?;
        Ok(0)
    }

    /// transfers ("flushes") all modified in-core data of (i.e., modified buffer cache pages for) the file
    /// referred to by the file descriptor fd to the disk device
    pub async fn sys_fsync(&self, fd: FileDesc) -> SysResult {
        info!("fsync: fd={:?}", fd);
        let proc = self.linux_process();
        let file = fsync_target(proc, fd)?;
        // The node of a disk served by a process: asleep until it has
        // flushed, which takes as long as the disk under it does.
        match file.sync_asleep().await {
            Some(synced) => synced?,
            None => file.sync_all()?,
        }
        Ok(0)
    }

    /// is similar to fsync(), but does not flush modified metadata unless that metadata is needed
    pub async fn sys_fdatasync(&self, fd: FileDesc) -> SysResult {
        info!("fdatasync: fd={:?}", fd);
        let proc = self.linux_process();
        let file = fsync_target(proc, fd)?;
        match file.sync_asleep().await {
            Some(synced) => synced?,
            None => file.sync_data()?,
        }
        Ok(0)
    }

    /// Commit filesystem caches of the filesystem containing `fd` to disk
    /// (see syncfs(2)). Unlike `sync`, only that one filesystem is flushed.
    pub fn sys_syncfs(&self, fd: FileDesc) -> SysResult {
        info!("syncfs: fd={:?}", fd);
        let proc = self.linux_process();
        // `syncfs` on a socket or an eventfd syncs the pseudo filesystem
        // behind it, which has nothing to write: 0, not `EBADF`.
        let Some(file) = proc
            .get_open_file_like(fd)?
            .downcast_arc::<linux_object::fs::File>()
            .ok()
        else {
            return Ok(0);
        };
        let fs = file.inode().fs();
        // Its files' `MAP_SHARED` stores first, and their errors with them.
        linux_object::fs::sync_page_cache(Some(&fs))?;
        fs.sync()?;
        Ok(0)
    }

    /// initiate file readahead into the page cache
    /// (see [linux man readahead(2)](https://www.man7.org/linux/man-pages/man2/readahead.2.html)).
    ///
    /// Purely an optimisation hint on Linux. File reads here are synchronous
    /// (no background page-cache fill to kick off), so after validating that
    /// `fd` names a real seekable file — the errors the man page requires —
    /// there is nothing useful left to start, and success is the honest reply.
    pub fn sys_readahead(&self, fd: FileDesc, offset: u64, count: usize) -> SysResult {
        info!("readahead: fd={:?}, offset={}, count={}", fd, offset, count);
        let proc = self.linux_process();
        let file_like = proc.get_file_like(fd)?;
        // `ksys_readahead`: EBADF unless the descriptor is open for reading,
        // then EINVAL unless it names something with a page cache to fill,
        // which a socket or an eventfd does not.
        if !file_like.flags().readable() {
            return Err(LxError::EBADF);
        }
        let file = file_like
            .downcast_arc::<linux_object::fs::File>()
            .map_err(|_| LxError::EINVAL)?;
        if !matches!(
            file.metadata().map(|m| m.type_),
            Ok(FileType::File) | Ok(FileType::BlockDevice)
        ) {
            return Err(LxError::EINVAL);
        }
        // Then `vfs_fadvise(POSIX_FADV_WILLNEED)`, which reads the count as
        // a `loff_t` and refuses a negative one.
        crate::intarg::loff_len(count)?;
        Ok(0)
    }

    /// sync a file segment with disk
    /// (see [linux man sync_file_range(2)](https://www.man7.org/linux/man-pages/man2/sync_file_range.2.html)).
    ///
    /// Flag validation per the man page; the actual sync is delegated to the
    /// file's `sync_data` when a write-back is requested — syncing more than
    /// the asked-for range is explicitly permitted behaviour, and it is the
    /// only granularity the filesystems here offer.
    pub fn sys_sync_file_range(
        &self,
        fd: FileDesc,
        offset: usize,
        nbytes: usize,
        flags: usize,
    ) -> SysResult {
        info!(
            "sync_file_range: fd={:?}, offset={}, nbytes={}, flags={:#x}",
            fd, offset, nbytes, flags
        );
        // `ksys_sync_file_range` (5.2+): `fdget(fd)` first, EBADF, and only
        // then `sync_file_range()`'s checks of the flags, the range and the
        // kind of file. They used to come first, which is the pre-5.2 order.
        let proc = self.linux_process();
        proc.get_file_like(fd)?;
        let writes_back = sync_file_range_writes_back(sync_file_range_flags(flags))?;
        // The range after the flags. Both are `loff_t`, so a negative offset
        // or length, or an end past `LLONG_MAX`, is EINVAL; read as `u64`
        // they were accepted and the whole file synced.
        crate::intarg::loff_range(offset, nbytes)?;
        // `sync_file_range`: `ESPIPE` for anything but a regular file, a
        // block device, a directory or a symlink -- a pipe, a FIFO, a socket.
        let file = proc.get_open_file_or(fd, LxError::ESPIPE)?;
        if !matches!(
            file.metadata()?.type_,
            FileType::File | FileType::BlockDevice | FileType::Dir | FileType::SymLink
        ) {
            return Err(LxError::ESPIPE);
        }
        if writes_back {
            file.sync_data()?;
        }
        Ok(0)
    }

    /// `SYNCOBJ_HANDLE_TO_FD` / `SYNCOBJ_FD_TO_HANDLE` (`drm.h`, core DRM,
    /// not driver-private) -- like PRIME dma-buf export/import above, these
    /// need process fd table access the DRM inode's `io_control` doesn't
    /// have. See [`linux_object::fs::SyncobjHandle`]'s module doc for what
    /// "export" means here: the syncobj table is a single global handle
    /// space (not per-process), so this just carries the already-globally-
    /// valid handle number across the fd boundary -- it doesn't move or
    /// copy any state, and closing the fd does NOT destroy the syncobj.
    /// Gated on the same `nvidia.nouveau_uapi` opt-in as the rest of the
    /// syncobj ioctls (`drm_scheme.rs`).
    fn sys_drm_syncobj_fd(
        &self,
        request: usize,
        arg1: usize,
        drm_file: Option<Arc<linux_object::fs::devfs::drm::DrmFileState>>,
    ) -> Result<Option<usize>, LxError> {
        // Match by ioctl NR + type only, IGNORING the encoded struct size.
        // `struct drm_syncobj_handle`'s UABI is append-only: its first 16 bytes
        // (handle@0, flags@4, fd@8, pad@12) are frozen, but newer kernels grew
        // the tail, bumping the size the ioctl number encodes -- Mesa now sends
        // 0xC018_64C1 (size 24) for HANDLE_TO_FD. A size-pinned 0xC010_64C1
        // silently misses it -> falls through to nouveau dispatch -> ENOSYS ->
        // the GL client's fence export fails -> its EXEC wait times out ->
        // VK_ERROR_DEVICE_LOST. We only ever touch the frozen 16-byte prefix
        // below, so accepting any size is safe. Same bug class and fix as the
        // deadline-sized SYNCOBJ_WAIT ioctls handled in `drm_scheme.rs`.
        const SYNCOBJ_HANDLE_TO_FD_NR: usize = 0xc1; // DRM_IOWR(0xc1, drm_syncobj_handle)
        const SYNCOBJ_FD_TO_HANDLE_NR: usize = 0xc2; // DRM_IOWR(0xc2, drm_syncobj_handle)
        const DRM_IOCTL_TYPE: usize = 0x64; // 'd'

        let nr = request & 0xff;
        if (request >> 8) & 0xff != DRM_IOCTL_TYPE
            || (nr != SYNCOBJ_HANDLE_TO_FD_NR && nr != SYNCOBJ_FD_TO_HANDLE_NR)
        {
            return Ok(None);
        }
        let is_handle_to_fd = nr == SYNCOBJ_HANDLE_TO_FD_NR;
        if !kernel_hal::drivers::nouveau_uapi_enabled() {
            return Ok(None);
        }

        let mut ptr = UserInOutPtr::<DrmSyncobjHandle>::from(arg1);
        let mut h = match ptr.read() {
            Ok(h) => h,
            Err(e) => {
                warn!("[drm] SYNCOBJ read(args @ {:#x}) EFAULT: {:?}", arg1, e);
                return Err(e.into());
            }
        };
        syncobj_fd_args_check(h.flags, h.pad)?;
        // `drm_syncobj_handle.point`, the word past the frozen prefix: only
        // in a request whose encoded size has it (`drm_ioctl` zero-fills a
        // shorter one, so a 16-byte caller names point 0).
        let size = (request >> 16) & 0x3fff;
        let tail = if size >= core::mem::size_of::<DrmSyncobjHandle>() + 8 {
            UserInPtr::<u64>::from(arg1 + core::mem::size_of::<DrmSyncobjHandle>())
                .read()
                .map_err(LxError::from)?
        } else {
            0
        };
        let point = syncobj_fd_point(h.flags, tail)?;
        let caller = self.zircon_process().id();
        // The DRM file's handle table, not only the caller's pid: a handle the
        // file holds for a process sharing it (`fork`) is the caller's to
        // export too (`drm_syncobj_find` looks in the file's idr).
        let pid = match &drm_file {
            Some(f)
                if is_handle_to_fd
                    && !kernel_hal::drivers::scheme::syncobj::usable_by(caller, h.handle) =>
            {
                f.syncobj_holder(h.handle).unwrap_or(caller)
            }
            _ => caller,
        };
        let import_sync_file = h.flags & 1 != 0;
        drm_syncobj_fd_op_at(self.linux_process(), pid, is_handle_to_fd, &mut h, point)?;
        // An opaque import is a new reference of this file's.
        if !is_handle_to_fd && !import_sync_file {
            if let Some(f) = &drm_file {
                f.note_syncobj(h.handle, caller);
            }
        }
        // `DRM_IOWR`: the struct goes back whichever way round, with the new
        // fd or the new handle in it.
        if let Err(e) = ptr.write(h) {
            warn!(
                "[drm] SYNCOBJ_{} write-back EFAULT: {:?}",
                if is_handle_to_fd {
                    "HANDLE_TO_FD"
                } else {
                    "FD_TO_HANDLE"
                },
                e
            );
            return Err(e.into());
        }
        Ok(Some(0))
    }

    /// `DMA_BUF_IOCTL_EXPORT_SYNC_FILE` (`export`) and `IMPORT_SYNC_FILE` on
    /// a dma-buf fd (`<linux/dma-buf.h>`): the fences on the buffer as a new
    /// sync_file fd, close-on-exec, or a sync_file's fence put on the buffer.
    /// The flags are read first (`sync_file_usage`), then the fd; a target
    /// that is not a dma-buf gets `ENOTTY` (the ioctl is unknown to that
    /// file), an fd that is not a sync_file, or not an fd at all, `EINVAL`
    /// (`sync_file_get_fence` finds no fence), both as in
    /// `dma_buf_export_sync_file` / `dma_buf_import_sync_file`. Neither
    /// existed: a dma-buf answered `ENOTTY` to both, so a client that fenced
    /// its buffer for an implicit-sync consumer (Xwayland's window copies,
    /// Mesa's WSI without `linux-drm-syncobj-v1`) was refused and the
    /// consumer read the buffer whenever it liked.
    fn sys_dma_buf_sync_file(
        &self,
        file: &Arc<dyn FileLike>,
        export: bool,
        arg1: usize,
    ) -> SysResult {
        use linux_object::fs::{sync_file_usage, DmaBuf, SyncobjHandle};

        // struct dma_buf_export_sync_file / dma_buf_import_sync_file
        // { __u32 flags; __s32 fd; }
        #[repr(C)]
        #[derive(Clone, Copy)]
        struct DmaBufSyncFile {
            flags: u32,
            fd: i32,
        }

        let Some(dmabuf) = file.downcast_ref::<DmaBuf>() else {
            return Err(LxError::ENOTTY);
        };
        let mut ptr = UserInOutPtr::<DmaBufSyncFile>::from(arg1);
        let mut data = ptr.read()?;
        let write = sync_file_usage(data.flags)?;
        let proc = self.linux_process();
        if export {
            // `SyncobjHandle` opens `O_CLOEXEC`, which is what
            // `get_unused_fd_flags(O_CLOEXEC)` gives the new fd.
            let sync_file = dmabuf.export_sync_file(write);
            let fd = proc.add_file(sync_file)?;
            data.fd = i32::from(fd);
            // `copy_to_user` failing is EFAULT with no fd left behind
            // (`fput` + `put_unused_fd`): the descriptor used to stay
            // installed, leaked, with its number never told.
            if let Err(e) = ptr.write(data) {
                let _ = proc.close_file(fd);
                return Err(e.into());
            }
            return Ok(0);
        }
        let target = proc
            .get_file_like(FileDesc::from(data.fd as usize))
            .map_err(|_| LxError::EINVAL)?;
        let fence = target
            .downcast_ref::<SyncobjHandle>()
            .ok_or(LxError::EINVAL)?;
        dmabuf.import_sync_file(write, fence)?;
        Ok(0)
    }

    /// `SYNC_IOC_MERGE` (`<linux/sync_file.h>`): a new sync_file fd that is
    /// ready once both the target fd and `fd2` are. Both must be sync_files:
    /// a target that is not one gets `ENOTTY` (the ioctl is unknown to that
    /// file), an `fd2` that is not one gets `ENOENT`, as in Linux.
    ///
    /// This is what Mesa's window-system code calls on every acquire of a
    /// swapchain image that has been presented before, to build the acquire
    /// semaphore out of the compositor's release fence and the image's last
    /// present fence. It had no implementation at all, so the acquire failed
    /// after the first `image_count` frames and zink killed the GLX
    /// swapchain; see `SyncobjHandle::merge`.
    fn sys_sync_file_merge(&self, file: &Arc<dyn FileLike>, arg1: usize) -> SysResult {
        use linux_object::fs::SyncobjHandle;

        // A syncobj fd has no ioctl at all (`drm_syncobj_file_fops`), and no
        // other file knows this one.
        let Some(first) = file.downcast_ref::<SyncobjHandle>() else {
            return Err(LxError::ENOTTY);
        };
        let mut ptr = UserInOutPtr::<SyncMergeData>::from(arg1);
        let mut data = ptr.read()?;
        sync_file_merge_op(
            self.linux_process(),
            self.zircon_process().id(),
            first,
            &mut data,
        )?;
        ptr.write(data)?;
        Ok(0)
    }

    /// Set parameters of device files.
    pub async fn sys_ioctl(
        &self,
        fd: FileDesc,
        request: usize,
        arg1: usize,
        arg2: usize,
        arg3: usize,
    ) -> SysResult {
        info!(
            "ioctl: fd={:?}, request={:#x}, args=[{:#x}, {:#x}, {:#x}]",
            fd, request, arg1, arg2, arg3
        );
        let proc = self.linux_process();
        let file_like = match proc.get_open_file_like(fd) {
            Ok(f) => f,
            Err(e) => {
                // A DRM ioctl ('d' = 0x64 family) on an fd that is NOT in the
                // fd table would otherwise fail EBADF with zero trace — make it
                // visible: this is how a stale/ghost fd in userspace shows up.
                if (request as u32 >> 8) & 0xff == 0x64 {
                    error!(
                        "[drm] pid={} ioctl {:#x}: fd {:?} NOT in fd table -> {:?}",
                        self.zircon_process().id(),
                        request as u32,
                        fd,
                        e
                    );
                }
                return Err(e);
            }
        };
        // `hook_file_ioctl`: a device opened without `IOCTL_DEV` answers
        // only the requests every file answers at the VFS layer.
        if let Some(file) = file_like.downcast_ref::<File>() {
            let ioctl_dev = linux_object::landlock::access_fs::IOCTL_DEV;
            if file.landlock_allowed() & ioctl_dev == 0
                && !landlock_ioctl_unmasked(request as u32)
                && file.inode().metadata().is_ok_and(|m| {
                    matches!(m.type_, FileType::CharDevice | FileType::BlockDevice)
                })
                && !file.landlock_optional(ioctl_dev, Some(request as u32))
            {
                return Err(LxError::EACCES);
            }
        }
        // `[x11-pace]`: the wall time of every DRM ioctl, sleeps included,
        // while an X11 client is flipping (one relaxed load otherwise).
        let _pace = drm_pace_span(&file_like, request as u32, self.zircon_process().id());
        // The one ioctl in the tree that has to BLOCK. `INode::io_control` is
        // synchronous, so a wait cannot happen inside it -- and the previous
        // attempt to wait anyway (a 16.7 ms busy spin) starved every other
        // coroutine on the CPU and looked like the machine freezing. Here we
        // are in the async syscall dispatcher, so the sleep is a real one; the
        // ioctl arm below then reports the sequence that genuinely completed.
        //
        // Gated on the fd actually being a DRM device, not on the request
        // number alone: sleeping is a side effect, and it must not be possible
        // to inflict it on an unrelated fd that happens to be handed this
        // number.
        let is_wait_vblank = {
            use linux_object::fs::devfs::drm_scheme::{is_drm_ioctl_nr, nr};
            let (n, min) = nr::WAIT_VBLANK;
            is_drm_ioctl_nr(request as u32, n, min)
        };
        if is_wait_vblank {
            if let Some(file) = file_like.downcast_ref::<File>() {
                if let Some(dev) = file
                    .inode()
                    .as_any_ref()
                    .downcast_ref::<linux_object::fs::devfs::DrmDev>()
                {
                    dev.wait_vblank_sleep(arg1).await?;
                }
            }
        }
        // Same async-sleep-before-sync-io_control pattern for SYNCOBJ_WAIT /
        // TIMELINE_WAIT (classic + deadline-sized). Without this the sync arm
        // spin-polls the whole timeout and pegs a core — the same starvation
        // WAIT_VBLANK used to cause.
        {
            let syncobj_cmd = request as u32;
            if linux_object::fs::devfs::drm_scheme::is_syncobj_wait_ioctl(syncobj_cmd) {
                if let Some(file) = file_like.downcast_ref::<File>() {
                    if let Some(dev) = file
                        .inode()
                        .as_any_ref()
                        .downcast_ref::<linux_object::fs::devfs::DrmDev>()
                    {
                        dev.syncobj_wait_sleep(syncobj_cmd, arg1).await?;
                    }
                }
            }
        }
        // Same pattern again for an atomic commit carrying IN_FENCE_FD: wait
        // for the client's rendering to land before the sync arm scans that
        // buffer out. Without this the fence was accepted and ignored, so an
        // explicit-sync compositor could have a half-drawn frame presented.
        let is_mode_atomic = {
            use linux_object::fs::devfs::drm_scheme::{is_drm_ioctl_nr, nr};
            let (n, min) = nr::MODE_ATOMIC;
            is_drm_ioctl_nr(request as u32, n, min)
        };
        if is_mode_atomic {
            if let Some(file) = file_like.downcast_ref::<File>() {
                if let Some(dev) = file
                    .inode()
                    .as_any_ref()
                    .downcast_ref::<linux_object::fs::devfs::DrmDev>()
                {
                    dev.atomic_in_fence_sleep(arg1).await?;
                }
            }
        }
        // And `GEM_CPU_PREP`, the one driver-private ioctl that blocks by
        // contract: Mesa calls it whenever it recycles or reads back a
        // buffer, and the sync arm can only busy-wait for the GPU, pegging a
        // core per call. Same split as the three above.
        if linux_object::fs::devfs::drm_scheme::is_cpu_prep_ioctl(request as u32) {
            if let Some(file) = file_like.downcast_ref::<File>() {
                if let Some(dev) = file
                    .inode()
                    .as_any_ref()
                    .downcast_ref::<linux_object::fs::devfs::DrmDev>()
                {
                    // The caller's queued EXECs first: the driver knows of a
                    // job's work on the buffer only once it has the job.
                    linux_object::fs::devfs::drm_scheme::exec_sched::drain_current().await;
                    dev.cpu_prep_sleep(request as u32, arg1).await?;
                }
            }
        }
        // And the waits of a nouveau `EXEC` that the GPU cannot take as an
        // ACQUIRE -- another process's fence, the compositor releasing the
        // client's buffer -- which the sync arm otherwise spins on, once a
        // frame. Same split as the four above.
        // The channel's ticket of an EXEC sent straight to the driver
        // (`exec_sched::NowTicket`): dropped when this call returns.
        let mut _exec_now_ticket = None;
        if linux_object::fs::devfs::drm_scheme::is_exec_ioctl(request as u32) {
            if let Some(file) = file_like.downcast_ref::<File>() {
                if let Some(dev) = file
                    .inode()
                    .as_any_ref()
                    .downcast_ref::<linux_object::fs::devfs::DrmDev>()
                {
                    // Linux's way first: a job that must wait is queued and
                    // the ioctl answers (`drm_scheme::exec_sched`).
                    use linux_object::fs::devfs::drm_scheme::exec_sched::ExecPath;
                    match dev.exec_queue(request as u32, arg1) {
                        ExecPath::Queued => return Ok(0),
                        // Held until the driver has had the EXEC (the end
                        // of this call): a job queued on the channel
                        // meanwhile was decided after it, and waits.
                        ExecPath::Now(ticket) => _exec_now_ticket = ticket,
                        ExecPath::AsBefore => dev.exec_wait_sleep(request as u32, arg1).await?,
                    }
                }
            }
        }
        // And the one wait that is not about the GPU finishing something, but
        // about it having STARTED: `GEM_NEW`/`VM_BIND`/`EXEC`/`CHANNEL_ALLOC` on the card that
        // scans out the console, while the deferred bring-up that attaches its
        // RM is still to come. The sync arm can only answer ENODEV, and NVK
        // turns one of those into `VK_ERROR_OUT_OF_DEVICE_MEMORY` and loses
        // the renderer for the whole session. Gated before the two downcasts,
        // like the waits above: this arm is on the path of every single ioctl,
        // and the gate is one relaxed load that is false for every boot that
        // schedules no console bring-up and for every ioctl after the one
        // that did. The ioctl itself is recognised inside, by NR
        // (`needs_rm_attached`), which lives in a crate this one only has as
        // a dev-dependency.
        if linux_object::fs::devfs::drm::console_bringup_unfinished() {
            if let Some(file) = file_like.downcast_ref::<File>() {
                if let Some(dev) = file
                    .inode()
                    .as_any_ref()
                    .downcast_ref::<linux_object::fs::devfs::DrmDev>()
                {
                    dev.console_bringup_sleep(request as u32).await?;
                }
            }
        }
        // And the implicit-sync half, for the legacy presents this kernel
        // actually runs (`drm.atomic` is opt-in, so wlroots drives SETCRTC and
        // PAGE_FLIP). Neither ioctl carries a fence, so the buffer used to be
        // scanned out the instant the ioctl arrived -- while the GPU could
        // still be drawing into it. The wait comes from the driver's own
        // per-owner ring fence; see `DrmDev::present_fence_sleep`.
        if linux_object::fs::devfs::drm_scheme::legacy_present_kind(request as u32).is_some() {
            if let Some(file) = file_like.downcast_ref::<File>() {
                if let Some(dev) = file
                    .inode()
                    .as_any_ref()
                    .downcast_ref::<linux_object::fs::devfs::DrmDev>()
                {
                    dev.present_fence_sleep(request as u32, arg1).await?;
                }
            }
        }
        // The filesystem ioctls of an EclipseFS mount (chattr, reflink,
        // snapshots, quotas, scrub, devices): some carry another descriptor
        // or a device path, which only the process can resolve.
        if let Some(file) = file_like.downcast_ref::<File>() {
            let ctx = FsIoctlCtx { proc };
            if let Some(res) = linux_object::fs::eclipsefs_ioctl(file, request as u32, arg1, &ctx) {
                return res;
            }
            if let Some(res) = fs_flags_ioctl(proc, file, request as u32, arg1) {
                return res;
            }
            // FICLONE family and FS_IOC_FIEMAP are answered at the VFS layer on Linux.
            // Without a supporting mount, falling through hits sfs's unknown-cmd
            // → EINVAL, which `cp`/`apt`/`dpkg` do not treat as "copy instead" (they want EOPNOTSUPP).
            if linux_object::fs::is_vfs_clone_ioctl(request as u32)
                || request as u32 == linux_object::fs::FS_IOC_FIEMAP
            {
                return Err(LxError::EOPNOTSUPP);
            }
        }
        // File ioctls served at the VFS layer, como en Linux (fs/ioctl.c
        // `do_vfs_ioctl`): they apply to EVERY fd kind — pipes, sockets,
        // files, device nodes — so the per-inode handlers never need to know
        // them. Rust's std is the load-bearing caller: `Command::output()`
        // sets both child report pipes nonblocking via `ioctl(FIONBIO)`
        // (sys/pal/unix/fd.rs `set_nonblocking`), and `TcpStream/UdpSocket::
        // set_nonblocking` do the same on sockets. With no VFS handling,
        // FIONBIO on a pipe fell through to the inode default -> ENOSYS ->
        // the ENOTTY normalization below -> std's `read_output` propagated
        // "Not a tty" into the `res.unwrap()` inside `Command::output()`
        // (library/std/src/sys/process/mod.rs) -> SIGABRT. That was
        // lunarbar's respawn crash loop: its volume probe runs
        // `wpctl`/`amixer` through `Command::output()` on every refresh
        // (tools/lunarbar/src/sysinfo.rs).
        //
        // Exact small values, never sign-extended (bit 31 clear), so there is
        // no collision with the DRM 0xC0xx_64xx family handled below. The
        // numbers come from `linux_object::fs::ioctl`, which is the one place
        // this kernel writes them: they used to be declared again right here,
        // and a second copy of an ABI number is a copy that can drift.
        match request {
            // FIONREAD/SIOCINQ: bytes waiting to be read. Legal on sockets and
            // pipes, and answered per object kind (see `FileLike::
            // readable_bytes`) -- an object with nothing to say falls through
            // to its own handler below.
            //
            // Unanswered, this reached `handle_net_ioctl`, which has no arm for
            // it, so a socket got ENOSYS -> the ENOTTY normalisation below ->
            // "Not a tty" for a perfectly ordinary question about a socket.
            // That is the errno Firefox's Wayland proxy died on:
            //   Warning: ProxiedConnection::TransferOrQueue() broken source
            //            socket : Not a tty
            FIONREAD => {
                // `SIOCINQ` on a listening stream is `EINVAL` (unix(7)/tcp(7)).
                // Without the check, a listener answered 0 as if empty.
                if file_like
                    .as_socket()
                    .map(|s| s.is_listening())
                    .unwrap_or(false)
                {
                    return Err(LxError::EINVAL);
                }
                // A regular file past its end says how far past, as a
                // negative count (`i_size - f_pos` in `file_ioctl`).
                let left = file_like
                    .downcast_ref::<linux_object::fs::File>()
                    .and_then(|f| f.regular_bytes_left());
                if let Some(left) = left {
                    let mut out: UserOutPtr<i32> = arg1.into();
                    out.write(left.clamp(i32::MIN as i64, i32::MAX as i64) as i32)?;
                    return Ok(0);
                }
                if let Some(n) = file_like.readable_bytes() {
                    let mut out: UserOutPtr<i32> = arg1.into();
                    out.write(n.min(i32::MAX as usize) as i32)?;
                    return Ok(0);
                }
            }
            // `FIGETBSZ`: the block size of the filesystem the file is on,
            // as an `int`; what is on no filesystem (a pipe, a socket) is
            // on one of a page.
            2 => {
                let size = file_like
                    .downcast_ref::<File>()
                    .and_then(|f| f.inode().metadata().ok())
                    .map_or(4096, |m| if m.blk_size == 0 { 4096 } else { m.blk_size });
                let mut out: UserOutPtr<i32> = arg1.into();
                out.write(size.min(i32::MAX as usize) as i32)?;
                return Ok(0);
            }
            // `FIOQSIZE`: the bytes a directory, a regular file or a
            // symlink occupies (`inode_get_bytes`, not `i_size`), as a
            // `loff_t`; anything else goes on to `ENOTTY`.
            FIOQSIZE => {
                let size = file_like
                    .downcast_ref::<linux_object::fs::File>()
                    .and_then(|f| f.quantity_size());
                if let Some(size) = size {
                    let mut out: UserOutPtr<i64> = arg1.into();
                    out.write(size)?;
                    return Ok(0);
                }
            }
            FIONBIO => {
                // The argument is a pointer to int: nonzero = O_NONBLOCK on.
                let on: UserInPtr<i32> = arg1.into();
                let on = on.read()? != 0;
                let mut flags = file_like.flags();
                flags.set(OpenFlags::NON_BLOCK, on);
                file_like.set_flags(flags)?;
                return Ok(0);
            }
            // Same shape as FIONBIO: nonzero = O_ASYNC / FASYNC on. The
            // ENOTTY remap below already exempted 0x5452 as a "VFS ioctl
            // answered elsewhere", but there was no arm here, so the call
            // still fell through to ENOTTY.
            FIOASYNC => {
                let on: UserInPtr<i32> = arg1.into();
                let on = on.read()? != 0;
                let mut flags = file_like.flags();
                flags.set(OpenFlags::ASYNC, on);
                super::fown::set_flags(&file_like, fd, flags)?;
                return Ok(0);
            }
            // Close-on-exec lives in the per-process fd table, exactly like
            // fcntl F_SETFD — never in the shared File object.
            FIOCLEX => {
                proc.set_fd_cloexec(fd, true)?;
                return Ok(0);
            }
            FIONCLEX => {
                proc.set_fd_cloexec(fd, false)?;
                return Ok(0);
            }
            _ => {}
        }
        // DRM PRIME (dma-buf) export/import and CREATE_LEASE — need process fd
        // access, so they are handled here rather than in the DRM inode's
        // io_control.
        //
        // libdrm defines these request numbers via `_IOWR(...)`, whose value
        // has bit 31 set (direction `_IOC_READ|_IOC_WRITE` == 0xC0...) and is
        // typed `int`. Passed to the variadic `ioctl(int, unsigned long, ...)`
        // it sign-extends to 64 bits — e.g. CREATE_LEASE arrives as
        // 0xFFFF_FFFF_C018_64C6, not 0xC018_64C6. The inode-level `io_control`
        // path never saw this because it takes `cmd: u32` (truncated), but here
        // `request` is the full 64-bit value, so mask to 32 bits before
        // matching. Without this the dispatch misses and the ioctl falls
        // through to ENOTTY ("Not a tty").
        let cmd = request as u32 as usize;
        // `/dev/nvidiactl` and `/dev/nvidia<N>`: the fd table and the caller's
        // credentials are part of the escape (see `nvidia.rs`).
        #[cfg(target_arch = "x86_64")]
        {
            // A prefetch of managed memory, a piece at a time.
            let mut done = Some(0);
            while let Some(from) = done {
                done = self.nvidia_migrate_ahead(&file_like, request, arg1, from);
                if done.is_some() {
                    kernel_hal::thread::yield_now().await;
                }
            }
            if let Some(ret) = self.sys_nvidia_ioctl(&file_like, request, arg1) {
                return ret;
            }
        }
        // `/dev/loopN` and `/dev/loop-control`: a backing file by fd.
        if let Some(ret) = self.sys_loop_ioctl(&file_like, request, arg1) {
            return ret;
        }
        // `/dev/net/tun`: making an interface is the administrator's, which
        // only this layer knows (`tun_set_iff`).
        if let Some(tun) = file_like.downcast_ref::<linux_object::net::tun::TunFile>() {
            let admin = self
                .linux_process()
                .capable(linux_object::process::CAP_NET_ADMIN);
            return tun.ioctl_as(request as u32, arg1, admin);
        }
        // `/dev/kvm` and its VM and vCPU fds: new fds, and `KVM_RUN`, which
        // has to be able to yield and stop for a signal (see `kvm.rs`).
        #[cfg(all(
            target_os = "none",
            any(
                target_arch = "x86_64",
                target_arch = "aarch64",
                target_arch = "riscv64"
            )
        ))]
        if let Some(ret) = self.sys_kvm_ioctl(&file_like, request, arg1).await {
            return ret;
        }
        let is_prime_or_lease = {
            use linux_object::fs::devfs::drm_scheme::{is_drm_ioctl_nr, nr};
            let c = cmd as u32;
            [
                nr::PRIME_FD_TO_HANDLE,
                nr::PRIME_HANDLE_TO_FD,
                nr::MODE_CREATE_LEASE,
            ]
            .iter()
            .any(|&(n, min)| is_drm_ioctl_nr(c, n, min))
        };
        if is_prime_or_lease {
            // `sys_drm_prime` logs only on genuine failures; the wrapper stays
            // silent on the hot path. Ok(None) means "not a PRIME request after
            // all"; fall through to the inode `io_control`.
            match self.sys_drm_prime(&file_like, cmd, arg1) {
                Ok(Some(ret)) => {
                    trail_drm(cmd as u32, arg1, ret as i64);
                    return Ok(ret);
                }
                Ok(None) => {}
                Err(e) => {
                    trail_drm(cmd as u32, arg1, -(e as i64));
                    return Err(e);
                }
            }
        }
        // SYNC_IOC_MERGE on a sync_file fd: needs the fd table (a second fd in,
        // a new fd out), so it is dispatched here like the DRM fd ioctls.
        if is_sync_ioc_merge(request as u32) {
            return self.sys_sync_file_merge(&file_like, arg1);
        }
        // DMA_BUF_IOCTL_SYNC that begins a CPU access: sleep for the
        // buffer's fences first (`dma_buf_begin_cpu_access`), then let the
        // ioctl itself answer. Flags it refuses are refused without a wait.
        if request == linux_object::fs::DMA_BUF_IOCTL_SYNC {
            if let Some(dmabuf) = file_like.downcast_ref::<linux_object::fs::DmaBuf>() {
                let flags = UserInPtr::<u64>::from(arg1).read();
                if let Some(write) = flags.ok().and_then(linux_object::fs::sync_begins_access) {
                    // Like an export: the caller's queued EXECs reach the
                    // driver first, so their fences are on the buffer.
                    linux_object::fs::devfs::drm_scheme::exec_sched::drain_current().await;
                    dmabuf.begin_cpu_access(write).await?;
                }
            }
        }
        // DMA_BUF_IOCTL_EXPORT_SYNC_FILE / IMPORT_SYNC_FILE on a dma-buf fd:
        // a sync_file fd out, or one in -- the fd table again.
        if let Some(export) = dma_buf_sync_file_ioctl(request as u32) {
            // An export names the buffer's work as the driver knows it: the
            // caller's queued EXECs reach it first (`exec_sched`).
            if export {
                linux_object::fs::devfs::drm_scheme::exec_sched::drain_current().await;
            }
            return self.sys_dma_buf_sync_file(&file_like, export, arg1);
        }
        // SYNCOBJ_HANDLE_TO_FD / SYNCOBJ_FD_TO_HANDLE — same fd-table-access
        // reasoning and sign-extension caveat as PRIME above. Match by ioctl NR
        // (0xc1/0xc2) + type ('d'=0x64) only, IGNORING the encoded struct size:
        // `struct drm_syncobj_handle` is UABI-frozen only in its first 16 bytes
        // and newer kernels grew it (Mesa now sends 0xC018_64C1 = size 24),
        // shifting the ioctl number a size-pinned constant would miss -> the
        // request would fall through to nouveau dispatch -> ENOSYS -> the GL
        // client's fence export fails -> VK_ERROR_DEVICE_LOST. `sys_drm_syncobj_fd`
        // re-validates NR + type before touching the (frozen) 16-byte prefix.
        if ((cmd >> 8) & 0xff) == 0x64 && matches!(cmd & 0xff, 0xc1 | 0xc2) {
            let drm_file = file_like.downcast_ref::<File>().and_then(|f| {
                f.inode()
                    .as_any_ref()
                    .downcast_ref::<linux_object::fs::devfs::DrmDev>()
                    .map(|d| d.file_state().clone())
            });
            match self.sys_drm_syncobj_fd(cmd, arg1, drm_file) {
                Ok(Some(ret)) => {
                    trail_drm(cmd as u32, arg1, ret as i64);
                    return Ok(ret);
                }
                Ok(None) => {}
                Err(e) => {
                    trail_drm(cmd as u32, arg1, -(e as i64));
                    return Err(e);
                }
            }
        }
        // SYNCOBJ_EVENTFD — same fd-table-access reasoning as the syncobj FD
        // ioctls above (it takes an eventfd), and the same sign-extension caveat.
        let is_syncobj_eventfd = {
            use linux_object::fs::devfs::drm_scheme::{is_drm_ioctl_nr, nr};
            let (n, min) = nr::SYNCOBJ_EVENTFD;
            is_drm_ioctl_nr(cmd as u32, n, min)
        };
        if is_syncobj_eventfd {
            let drm_file = file_like.downcast_ref::<File>().and_then(|f| {
                f.inode()
                    .as_any_ref()
                    .downcast_ref::<linux_object::fs::devfs::DrmDev>()
                    .map(|d| d.file_state().clone())
            });
            match self.sys_drm_syncobj_eventfd(cmd, arg1, drm_file) {
                Ok(Some(ret)) => {
                    trail_drm(cmd as u32, arg1, ret as i64);
                    return Ok(ret);
                }
                Ok(None) => {}
                Err(e) => {
                    trail_drm(cmd as u32, arg1, -(e as i64));
                    return Err(e);
                }
            }
        }
        // The controlling-terminal ioctls ask about the CALLER, which the
        // terminal's own `io_control` cannot: see `ctty.rs`.
        if let Some(done) = super::ctty::ioctl(self.zircon_process(), &file_like, cmd, arg1) {
            return done;
        }
        // `TIOCGPTPEER` on a pty master: open its slave end and return a NEW
        // fd (Linux 4.13+). Needs the fd table, so it lives here rather than
        // in the inode's ioctl. `arg1` carries the open flags (O_RDWR |
        // O_NOCTTY | O_CLOEXEC from rustix-openpty / glibc `openpty`).
        if cmd == TIOCGPTPEER {
            if let Some(file) = file_like.downcast_ref::<linux_object::fs::File>() {
                let inode = file.inode();
                if let Some(master) = inode
                    .as_any_ref()
                    .downcast_ref::<linux_object::fs::pty::PtyMaster>()
                {
                    // `None` is a locked pair (`pty_open`: `EIO` until
                    // `unlockpt(3)`); the master is open, it is our fd.
                    let slave = master.open_peer().ok_or(LxError::EIO)?;
                    // `ptm_open_peer`: the flag word is open(2)'s, but only
                    // the access mode, `O_NOCTTY`, `O_NONBLOCK` and
                    // `O_CLOEXEC` may be in it; anything else (`O_PATH`,
                    // `O_CREAT`, an unknown bit) is `EINVAL`.
                    let peer_flags = OpenFlags::RDWR
                        | OpenFlags::WRONLY
                        | OpenFlags::NOCTTY
                        | OpenFlags::NON_BLOCK
                        | OpenFlags::CLOEXEC;
                    if arg1 & !peer_flags.bits() != 0 {
                        return Err(LxError::EINVAL);
                    }
                    let flags = super::open_flags(arg1)?;
                    let path = alloc::format!("/dev/pts/{}", master.pty_id());
                    let peer = linux_object::fs::File::new(slave, flags, path);
                    let fd = proc.add_file(peer.clone())?;
                    // Taken once the fd is in, so an `EMFILE` takes nothing.
                    linux_object::fs::ctty::on_open(self.zircon_process(), &*peer, flags, "");
                    return Ok(fd.into());
                }
            }
        }
        // A PCM write or drain that blocks waits asleep here rather than
        // spinning inside the synchronous `io_control`: see
        // `PcmDev::writei_sleeping`. Its answer goes through the same
        // errno normalisation and logging as every other ioctl below.
        // The `SIOC*` requests that change the network are the
        // administrator's (`dev_ioctl`, `ip_rt_ioctl`, `arp_ioctl`).
        if linux_object::net::net_ioctl_changes(request)
            && file_like.as_socket().is_ok()
            && !proc.capable(linux_object::process::CAP_NET_ADMIN)
        {
            return Err(LxError::EPERM);
        }
        let pcm_wait = pcm_sleeping_ioctl(&file_like, request, arg1).await;
        // `TIOCGWINSZ` (get terminal window size).
        let ret = match pcm_wait.unwrap_or_else(|| file_like.ioctl(request, arg1, arg2, arg3)) {
            // Some programs insist on a valid window size and keep retrying
            // `TIOCGWINSZ` when it fails on a char device that is not a full
            // tty backend (e.g. DRM/fb). Only synthesize a size for char
            // devices that are not input nodes — pipes/sockets/regular files
            // must get `ENOTTY` so `isatty()` does not lie.
            //
            // Input device nodes (`/dev/input/mice`, `event*`) are excluded:
            // faking a window size there makes musl's `isatty()` (a TIOCGWINSZ
            // probe) report a tty, and kdrive/TinyX then treats the mouse as a
            // serial port and loops over serial mouse protocols.
            Err(LxError::ENOSYS) | Err(LxError::ENOTTY) | Err(LxError::EINVAL)
                if request == TIOCGWINSZ
                    && arg1 != 0
                    && file_like.is_char_device()
                    && !file_like.is_input_device()
                    && !is_a_memory_device(&file_like) =>
            {
                let mut ws = kernel_hal::console::console_win_size();
                if ws.ws_col == 0 {
                    ws.ws_col = 80;
                }
                if ws.ws_row == 0 {
                    ws.ws_row = 25;
                }
                let mut ptr: UserOutPtr<kernel_hal::console::ConsoleWinSize> = arg1.into();
                ptr.write(ws)?;
                Ok(0)
            }
            // A tty-class request on something that is not a char device
            // answers ENOTTY on Linux: the file's handler simply does not
            // know the request. Some of our inode impls say EINVAL instead
            // (sfs maps every unknown cmd to `FsError::IOCTLError` ->
            // EINVAL), which musl's `isatty()` tolerates but errno-checking
            // callers do not: that was the `[einval-hunt] IOCTL a1=0x5413
            // (TIOCGWINSZ) on fd 2 -> EINVAL` hit against a service's
            // log-file stderr. Which requests the block covers, and which
            // file ioctls inside it are left alone, is
            // `tty_block_wants_enotty`.
            Err(LxError::EINVAL)
                if tty_block_wants_enotty(request) && !file_like.is_char_device() =>
            {
                Err(LxError::ENOTTY)
            }
            // An unhandled ioctl maps to `ENOSYS` ("function not implemented")
            // via the generic FsError conversion, but the POSIX/Linux convention
            // for an ioctl that does not apply to a device is `ENOTTY`
            // ("inappropriate ioctl for device"). Returning `ENOSYS` makes some
            // programs treat it as fatal or retry in a loop, so normalise it.
            Err(LxError::ENOSYS) => Err(LxError::ENOTTY),
            other => other,
        };
        // Surface a genuinely unhandled/failed ioctl on the console (and serial),
        // the same way an invalid syscall number is — but throttle a program
        // busy-looping on the same failing request so it can't flood the console
        // thousands of times a second: log the first occurrence, then only every
        // 4096th repeat. `TIOCGWINSZ` returning `ENOTTY` is the normal "not a
        // terminal" answer (musl's `isatty()` probes devices this way), so it is
        // not logged at all.
        if let Err(e) = &ret {
            // ALSA HW_REFINE EINVAL is the `*_near` search; don't treat it as
            // an unhandled ioctl (see einval_hunt in lib.rs).
            let alsa_hw_refine = {
                let cmd = request as u32;
                ((cmd >> 8) & 0xff) == b'A' as u32 && (cmd & 0xff) == 0x10
            };
            if request != TIOCGWINSZ && !alsa_hw_refine {
                use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
                static LAST_REQ: AtomicU64 = AtomicU64::new(u64::MAX);
                static REPEATS: AtomicUsize = AtomicUsize::new(0);
                let n = if LAST_REQ.swap(request as u64, Ordering::Relaxed) == request as u64 {
                    REPEATS.fetch_add(1, Ordering::Relaxed) + 1
                } else {
                    REPEATS.store(0, Ordering::Relaxed);
                    0
                };
                if n == 0 || n % 4096 == 0 {
                    // warn, not error: many programs probe optional ioctls and
                    // handle the failure themselves (EOPNOTSUPP/ENOTTY is a
                    // legitimate answer). Boot with LOG=warn to see these when
                    // chasing a missing ioctl.
                    warn!(
                        "ioctl fd={:?} request={:#x} -> ERR {:?} (unhandled/failed){}",
                        fd,
                        request,
                        e,
                        if n > 0 { " [repeating, throttled]" } else { "" }
                    );
                }
            }
        }
        ret
    }

    /// Manipulate a file descriptor.
    /// - cmd – cmd flag
    /// - arg – additional parameters based on cmd
    pub async fn sys_fcntl(&self, fd: FileDesc, cmd: usize, arg: usize) -> SysResult {
        info!("fcntl: fd={:?}, cmd={}, arg={}", fd, cmd, arg);
        // memfd file seals (`F_LINUX_SPECIFIC_BASE + 9/10`), real ones. These
        // used to be accepted as no-ops that reported "no seals set", on the
        // reasoning that there is a single trusted address space. But a seal
        // the kernel denies having is worse than one it refuses to take:
        // Firefox seals every shared-memory segment against shrinking and then
        // refuses to map any segment whose F_GET_SEALS does not report it
        // (`Platform::IsSafeToMap`), so the no-op answer failed every IPC
        // buffer and every frame.
        const F_ADD_SEALS: usize = 1033;
        const F_GET_SEALS: usize = 1034;
        const F_SETPIPE_SZ: usize = 1031;
        const F_GETPIPE_SZ: usize = 1032;
        let proc = self.linux_process();
        let file_like = proc.get_file_like(fd)?;
        // `check_fcntl_cmd`: an `O_PATH` descriptor takes only the commands
        // about the descriptor itself; everything about the file is `EBADF`.
        const F_DUPFD_CLOEXEC: usize = 1030;
        if file_like.flags().is_path() && !matches!(cmd, 0..=3 | F_DUPFD_CLOEXEC) {
            return Err(LxError::EBADF);
        }
        if cmd == F_ADD_SEALS || cmd == F_GET_SEALS {
            // Seals exist only on memfds; every other fd answers EINVAL, as
            // Linux does for a filesystem without sealing support.
            let file = file_like.downcast_ref::<File>().ok_or(LxError::EINVAL)?;
            let inode = file.inode();
            let Some(seals) = linux_object::fs::memfd_seals(&inode) else {
                // A tmpfs file is shmem too: sealable, and created with
                // `F_SEAL_SEAL` (only a memfd starts without it), so it
                // reports that and refuses any more.
                const F_SEAL_SEAL: usize = 1;
                if inode.fs().info().ftype == rcore_fs::vfs::TMPFS_MAGIC
                    && inode.metadata()?.type_ == rcore_fs::vfs::FileType::File
                {
                    return if cmd == F_GET_SEALS {
                        Ok(F_SEAL_SEAL)
                    } else {
                        Err(LxError::EPERM)
                    };
                }
                return Err(LxError::EINVAL);
            };
            return if cmd == F_GET_SEALS {
                Ok(seals as usize)
            } else if !file.flags().writable() {
                // `memfd_add_seals`: sealing needs a descriptor open for
                // writing, so a read-only copy handed to a peer cannot seal
                // the owner's buffer shut.
                Err(LxError::EPERM)
            } else {
                linux_object::fs::memfd_add_seals(&inode, arg as u32).map(|_| 0)
            };
        }
        if matches!(
            cmd,
            F_GETLK | F_SETLK | F_SETLKW | F_OFD_GETLK | F_OFD_SETLK | F_OFD_SETLKW
        ) {
            let get = cmd == F_GETLK || cmd == F_OFD_GETLK;
            let wait = cmd == F_SETLKW || cmd == F_OFD_SETLKW;
            let ofd = cmd >= F_OFD_GETLK;
            return self
                .fcntl_record_lock(&file_like, get, wait, ofd, arg)
                .await;
        }
        if cmd == super::lease::F_SETLEASE || cmd == super::lease::F_GETLEASE {
            return self.fcntl_lease(fd, &file_like, cmd, arg);
        }
        if let Some(done) = super::fown::fcntl(&file_like, proc, cmd, arg) {
            return done;
        }
        // Pipe capacity (fcntl(2), F_SETPIPE_SZ/F_GETPIPE_SZ): valid only on
        // pipe fds — Linux answers EBADF for other fd kinds.
        if cmd == F_SETPIPE_SZ || cmd == F_GETPIPE_SZ {
            let file = file_like.downcast_ref::<File>().ok_or(LxError::EBADF)?;
            let inode = file.inode();
            let pipe = inode.downcast_ref::<Pipe>().ok_or(LxError::EBADF)?;
            return if cmd == F_GETPIPE_SZ {
                Ok(pipe.capacity())
            } else {
                let size = pipe_size_round(
                    arg,
                    pipe.capacity(),
                    proc.capable(linux_object::process::CAP_SYS_RESOURCE),
                )?;
                // EBUSY when more than that is already queued, as
                // `pipe_set_size` answers.
                pipe.set_capacity(size)?;
                // Linux returns the actual (rounded) capacity, not 0.
                Ok(size)
            };
        }
        if let Ok(cmd) = FcntlCmd::try_from(cmd) {
            match cmd {
                // FD_CLOEXEC is per-DESCRIPTOR state, kept in the process's fd
                // table (see LinuxProcessInner::cloexec_fds) — never in the
                // File object, which fork shares between processes.
                FcntlCmd::GETFD => Ok(proc.fd_cloexec(fd)? as usize),
                FcntlCmd::SETFD => {
                    proc.set_fd_cloexec(fd, (arg & 1) != 0)?;
                    Ok(0)
                }
                FcntlCmd::GETFL => Ok(file_like.status_flags().bits()),
                FcntlCmd::SETFL => {
                    // Only the status flags change (`SETFL_MASK`); the raw
                    // argument used to go in whole, so `F_SETFL(O_NONBLOCK)`
                    // also cleared the file's `O_CLOEXEC` record, which is
                    // `F_SETFD`'s to change.
                    let requested = OpenFlags::from_bits_truncate(arg);
                    let next = OpenFlags::after_setfl(file_like.flags(), requested);
                    // `O_DIRECT` on a pipe is packet mode, as from `pipe2`.
                    setfl_pipe_direct(&file_like, next);
                    super::fown::set_flags(&file_like, fd, next)?;
                    Ok(0)
                }
                FcntlCmd::DUPFD | FcntlCmd::DUPFD_CLOEXEC => {
                    let cloexec = cmd == FcntlCmd::DUPFD_CLOEXEC;
                    Ok(self.sys_dupfd_cloexec(fd, arg, cloexec)?)
                }
                _ => Err(LxError::EINVAL),
            }
        } else {
            Err(LxError::EINVAL)
        }
    }

    /// The lock half of `fcntl(2)`: F_GETLK probes, F_SETLK acquires or
    /// releases in one shot, F_SETLKW retries until the range frees up. The
    /// range table itself lives in [`linux_object::fs::record_lock`].
    async fn fcntl_record_lock(
        &self,
        file_like: &Arc<dyn FileLike>,
        get: bool,
        wait: bool,
        ofd: bool,
        arg: usize,
    ) -> SysResult {
        let mut ptr: UserInOutPtr<Flock> = arg.into();
        let fl = ptr.read()?;
        let (ret, back) = self
            .do_lock_file_wait(file_like, get, wait, ofd, fl)
            .await?;
        if let Some(fl) = back {
            ptr.write(fl)?;
        }
        Ok(ret)
    }

    /// The same thing with the copy to and from userspace taken out: a
    /// `struct flock` in, a return value and, for `F_GETLK`, the structure to
    /// write back.
    ///
    /// Split off because a 32-bit caller does not pass this structure. i386
    /// has two of its own --- a 16-byte `struct flock` whose offsets are
    /// `long`, and a 24-byte `struct flock64` --- so the compat layer converts
    /// and then asks for the same work. This is Linux's split too:
    /// `get_compat_flock` / `do_lock_file_wait` / `put_compat_flock`.
    pub(crate) async fn do_lock_file_wait(
        &self,
        file_like: &Arc<dyn FileLike>,
        get: bool,
        wait: bool,
        ofd: bool,
        mut fl: Flock,
    ) -> Result<(usize, Option<Flock>), LxError> {
        use linux_object::fs::record_lock::{self, LockRequest, F_RDLCK, F_UNLCK, F_WRLCK};

        // Record locks apply to files; pipes/sockets answer EBADF like Linux.
        let file = file_like.downcast_ref::<File>().ok_or(LxError::EBADF)?;
        let meta = file.metadata()?;
        let key = (meta.dev, meta.inode);

        // Resolve l_whence + l_start (+ negative l_len) to an absolute range.
        let base = match fl.l_whence {
            0 => 0i64,                                         // SEEK_SET
            1 => file_like.seek(SeekFrom::Current(0))? as i64, // SEEK_CUR
            2 => meta.size as i64,                             // SEEK_END
            _ => return Err(LxError::EINVAL),
        };
        let (start, end) = record_lock::resolve_range(base, fl.l_start, fl.l_len)?;
        // `fcntl_getlk` judges the type with the range, `fcntl_setlk` after
        // it; either way before the descriptor's mode.
        match fl.l_type {
            F_RDLCK | F_WRLCK => {}
            // `fcntl_getlk` refuses a probe for `F_UNLCK` except with
            // `F_OFD_GETLK`, which asks what the description itself holds
            // there (`posix_test_locks_conflict`).
            F_UNLCK if !get || ofd => {}
            _ => return Err(LxError::EINVAL),
        }
        // `check_fmode_for_setlk`: a read lock needs a descriptor open for
        // reading and a write lock one open for writing. A probe asks
        // nothing of the mode.
        if !get {
            let flags = file.flags();
            if (fl.l_type == F_RDLCK && !flags.readable())
                || (fl.l_type == F_WRLCK && !flags.writable())
            {
                return Err(LxError::EBADF);
            }
        }
        // An OFD lock's owner is the description, and its `l_pid` must be
        // 0 on the way in.
        if ofd && fl.l_pid != 0 {
            return Err(LxError::EINVAL);
        }
        let owner = if ofd {
            file as *const File as usize as KoID
        } else {
            self.zircon_process().id()
        };

        match fl.l_type {
            F_UNLCK if !get => {
                let req = LockRequest {
                    exclusive: false,
                    start,
                    end,
                    owner,
                    ofd,
                };
                // Carving a hole needs a lock for the far piece: ENOLCK.
                record_lock::setlk(key, &req, true)?;
                Ok((0, None))
            }
            F_RDLCK | F_WRLCK | F_UNLCK => {
                let req = LockRequest {
                    exclusive: fl.l_type == F_WRLCK,
                    start,
                    end,
                    owner,
                    ofd,
                };
                if get {
                    let found = if fl.l_type == F_UNLCK {
                        record_lock::getlk_own(key, &req)
                    } else {
                        record_lock::getlk(key, &req)
                    };
                    match found {
                        None => fl.l_type = F_UNLCK,
                        Some(c) => {
                            fl.l_type = c.type_;
                            fl.l_whence = 0;
                            fl.l_start = c.start as i64;
                            fl.l_len = c.len as i64;
                            fl.l_pid = c.pid as i32;
                        }
                    }
                    Ok((0, Some(fl)))
                } else if wait {
                    // Contended F_SETLKW: sleep until a lock goes, then try
                    // again; `EDEADLK` when the holder waits on us. Dropping
                    // the wait takes it off the table's waiter lists.
                    let mut waiting = record_lock::LockWait::new(key, req);
                    loop {
                        if waiting.attempt()? {
                            return Ok((0, None));
                        }
                        // An interruptible wait in Linux: a kill did not end
                        // it, so a process killed in it was reaped and stayed
                        // for as long as the lock it waited on was held.
                        linux_object::process::interruptible(waiting.wait_release()).await?;
                    }
                } else if record_lock::setlk(key, &req, false)? {
                    Ok((0, None))
                } else {
                    Err(LxError::EAGAIN)
                }
            }
            _ => Err(LxError::EINVAL),
        }
    }

    /// Checks whether the calling process can access the file pathname
    pub fn sys_access(&self, path: UserInPtr<u8>, mode: usize) -> SysResult {
        self.sys_faccessat(FileDesc::CWD, path, mode, 0)
    }

    /// Check user's permissions of a file relative to a directory file descriptor
    pub fn sys_faccessat(
        &self,
        dirfd: FileDesc,
        path: UserInPtr<u8>,
        mode: usize,
        flags: usize,
    ) -> SysResult {
        // `do_faccessat`: the mode, then the flags, then the name.
        let requested = Self::access_mode(mode)?;
        let flags = super::dir::at_flags(flags, super::dir::FACCESSAT_FLAGS)?;
        let path = &*path.as_c_path()?;
        info!(
            "faccessat: dirfd={:?}, path={:?}, mode={:#o}, flags={:?}",
            dirfd, path, mode, flags
        );
        let proc = self.linux_process();
        let follow = !flags.contains(AtFlags::SYMLINK_NOFOLLOW);
        // `AT_EMPTY_PATH` names the file `dirfd` is open on (`do_faccessat`
        // takes `LOOKUP_EMPTY`); without it an empty path is `ENOENT`.
        let use_effective = flags.contains(AtFlags::EACCESS);
        // The walk too is the real user's, unless `AT_EACCESS` says otherwise.
        let walker = if use_effective {
            Walker::Caller
        } else {
            Walker::RealIds
        };
        let inode = if flags.contains(AtFlags::EMPTY_PATH) && path.is_empty() {
            super::dir::inode_of_dirfd(proc, dirfd)?
        } else {
            proc.lookup_inode_at_by(dirfd, path, follow, walker)?
        };
        let metadata = inode.metadata()?;
        let verdict = proc.check_access(&metadata, requested, use_effective);
        linux_object::fs::fd_permission(verdict, &inode, self.zircon_process())?;
        Ok(0)
    }

    /// Change file mode by descriptor.
    pub fn sys_fchmod(&self, fd: FileDesc, mode: usize) -> SysResult {
        let proc = self.linux_process();
        // A unix socket's inode is its sockfs one, which `fchmod` changes
        // like any other (`notify_change`), and whose mode a later `bind`
        // gives the node it makes (gVisor `SocketTest.UnixSocketStat`). It
        // was `EBADF`, the answer for an fd that is not a file at all.
        let file_like = proc.get_file_like(fd)?;
        if let Some(unix) = file_like.downcast_ref::<linux_object::net::UnixSocketState>() {
            let mut metadata = unix.metadata()?;
            proc.chmod_metadata(&mut metadata, mode as u16)?;
            unix.set_perm(metadata.mode);
            return Ok(0);
        }
        let inode = proc.get_open_file(fd)?.inode();
        let mut metadata = inode.metadata()?;
        proc.chmod_metadata(&mut metadata, mode as u16)?;
        set_mode(&inode, &metadata)?;
        Ok(0)
    }

    /// Change file mode relative to a directory file descriptor.
    pub fn sys_fchmodat(
        &self,
        dirfd: FileDesc,
        path: UserInPtr<u8>,
        mode: usize,
        flags: usize,
    ) -> SysResult {
        // The flags are judged before the name is read.
        let flags = super::dir::at_flags(flags, super::dir::FCHMODAT_FLAGS)?;
        let path = &*path.as_c_path()?;
        let follow = !flags.contains(AtFlags::SYMLINK_NOFOLLOW);
        let proc = self.linux_process();
        // `AT_EMPTY_PATH` names the file `dirfd` is open on (`do_fchmodat`
        // takes `LOOKUP_EMPTY`); without it an empty path is `ENOENT`.
        let inode = if flags.contains(AtFlags::EMPTY_PATH) && path.is_empty() {
            super::dir::inode_of_dirfd(proc, dirfd)?
        } else {
            proc.lookup_inode_at(dirfd, path, follow)?
        };
        let mut metadata = inode.metadata()?;
        proc.chmod_metadata(&mut metadata, mode as u16)?;
        set_mode(&inode, &metadata)?;
        Ok(0)
    }

    /// Change file owner/group by descriptor.
    pub fn sys_fchown(&self, fd: FileDesc, uid: usize, gid: usize) -> SysResult {
        let proc = self.linux_process();
        let inode = proc.get_open_file(fd)?.inode();
        let mut metadata = inode.metadata()?;
        let uid = proc.id_down(IdKind::Uid, uid as u32)?;
        let gid = proc.id_down(IdKind::Gid, gid as u32)?;
        proc.chown_metadata(&mut metadata, uid, gid)?;
        inode.set_metadata(&metadata)?;
        Ok(0)
    }

    /// `lchown(2)`: the owner of a symbolic link and not of what it names.
    /// glibc's and musl's `lchown` make it by number here.
    #[cfg(target_arch = "x86_64")]
    pub fn sys_lchown(&self, path: UserInPtr<u8>, uid: usize, gid: usize) -> SysResult {
        let nofollow = AtFlags::SYMLINK_NOFOLLOW.bits();
        self.sys_fchownat(FileDesc::CWD, path, uid, gid, nofollow)
    }

    /// Change file owner/group relative to a directory file descriptor.
    pub fn sys_fchownat(
        &self,
        dirfd: FileDesc,
        path: UserInPtr<u8>,
        uid: usize,
        gid: usize,
        flags: usize,
    ) -> SysResult {
        // The flags are judged before the name is read.
        let flags = super::dir::at_flags(flags, super::dir::FCHOWNAT_FLAGS)?;
        let path = &*path.as_c_path()?;
        let follow = !flags.contains(AtFlags::SYMLINK_NOFOLLOW);
        let proc = self.linux_process();
        // `AT_EMPTY_PATH` names the file `dirfd` is open on (`do_fchownat`
        // takes `LOOKUP_EMPTY`); without it an empty path is `ENOENT`.
        let inode = if flags.contains(AtFlags::EMPTY_PATH) && path.is_empty() {
            super::dir::inode_of_dirfd(proc, dirfd)?
        } else {
            proc.lookup_inode_at(dirfd, path, follow)?
        };
        let mut metadata = inode.metadata()?;
        let uid = proc.id_down(IdKind::Uid, uid as u32)?;
        let gid = proc.id_down(IdKind::Gid, gid as u32)?;
        proc.chown_metadata(&mut metadata, uid, gid)?;
        inode.set_metadata(&metadata)?;
        Ok(0)
    }

    /// `utimes(2)`: set a file's access and modification times from a pair of
    /// `struct timeval` (microseconds), the older sibling of `utimensat`.
    ///
    /// Not a legacy curiosity: glibc's `utimes` is this syscall (musl's is
    /// `utimensat`), so on a glibc userspace every archive extractor and
    /// installer that restores timestamps calls it -- Firefox's font cache
    /// unpacking hit it and logged "Unable to revert mtime" for every
    /// directory it touched.
    #[cfg(target_arch = "x86_64")]
    pub fn sys_utimes(
        &mut self,
        pathname: UserInPtr<u8>,
        times: UserInPtr<[linux_object::time::TimeVal; 2]>,
    ) -> SysResult {
        info!("utimes: pathname={:?}, times={:?}", pathname, times);
        // Times before path: `do_futimesat` copies (EFAULT) and judges
        // (EINVAL) them before `do_utimes` walks it. Null is "now", as in
        // utimensat; a pair is two explicit times (`ATTR_ATIME_SET`). Read
        // at the caller's width: 32 bytes here, 16 to a 32-bit caller
        // (`compat_sys_utimes` -> `get_old_timeval32` twice).
        let times = crate::narrow::narrow_get_array_if_not_null(self.narrow_abi(), &times)?;
        let request = utimes_times(times, TimeSpec::now())?;
        let path = &*pathname.as_c_path()?;
        let inode = self.linux_process().lookup_inode(path)?;
        self.apply_utimes(&inode, request)
    }

    /// change file timestamps with nanosecond precision
    pub fn sys_utimensat(
        &mut self,
        dirfd: FileDesc,
        pathname: UserInPtr<u8>,
        times: UserInOutPtr<[TimeSpec; 2]>,
        flags: usize,
    ) -> SysResult {
        // See `sys_utimes`: the pair is 32 bytes here and 16 to a 32-bit
        // caller (`compat_sys_utimensat` -> `get_old_timespec32` twice), and
        // the width is the calling process's to answer.
        self.utimensat_at(dirfd, pathname, times, flags, self.narrow_abi())
    }

    /// The core both `utimensat` (280 / i386's 320) and `utimensat_time64`
    /// (i386's 412) reach, with the width of the pair handed in rather than
    /// asked of the process.
    ///
    /// 412 is the one a modern i386 musl actually calls, and its pair is a
    /// `struct __kernel_timespec[2]` --- 32 bytes from a 32-bit program, like
    /// the rest of the `*_time64` family, because that is what the `64` in
    /// the name means. So this is the one call in the family that is in BOTH
    /// of this layer's rules at once: by 320 the width is the process's, by
    /// 412 it is the call's. See [`crate::compat32::time64`].
    pub(crate) fn utimensat_at(
        &mut self,
        dirfd: FileDesc,
        pathname: UserInPtr<u8>,
        times: UserInOutPtr<[TimeSpec; 2]>,
        flags: usize,
        abi32: bool,
    ) -> SysResult {
        info!(
            "utimensat(raw): dirfd: {:?}, pathname: {:?}, times: {:?}, flags: {:#x}",
            dirfd, pathname, times, flags
        );
        let times = crate::narrow::narrow_get_array_if_not_null(abi32, &times)?;
        let proc = self.linux_process();
        let request = utimensat_times(times, TimeSpec::now())?;
        let inode = if pathname.is_null() {
            // `futimens(3)`, which glibc spells `utimensat(fd, NULL, times, 0)`;
            // a flag word here is EINVAL (`do_utimes`), whatever it holds.
            if flags != 0 {
                return Err(LxError::EINVAL);
            }
            info!("futimens: fd: {:?}, times: {:?}", dirfd, times);
            proc.get_open_file(dirfd)?.inode()
        } else {
            let pathname = &*pathname.as_c_path()?;
            info!(
                "utimensat: dirfd: {:?}, pathname: {:?}, times: {:?}, flags: {:#x}",
                dirfd, pathname, times, flags
            );
            let flags = super::dir::at_flags(flags, super::dir::UTIMENSAT_FLAGS)?;
            let follow = !flags.contains(AtFlags::SYMLINK_NOFOLLOW);
            // `AT_EMPTY_PATH` names the file `dirfd` is open on
            // (`do_utimes_path` takes `LOOKUP_EMPTY`); without it an empty
            // path is `ENOENT`.
            if flags.contains(AtFlags::EMPTY_PATH) && pathname.is_empty() {
                super::dir::inode_of_dirfd(proc, dirfd)?
            } else {
                proc.lookup_inode_at(dirfd, pathname, follow)?
            }
        };
        self.apply_utimes(&inode, request)
    }

    /// The tail every `utime` family call shares once it has the inode and
    /// the [`TimesToSet`]: the permission check of `utimes_common`, then the
    /// metadata write. Both `OMIT` is a success that touches nothing, before
    /// any permission is looked at, as in Linux.
    fn apply_utimes(&self, inode: &Arc<dyn INode>, request: TimesToSet) -> SysResult {
        let (atime, mtime, explicit) = match request {
            TimesToSet::Nothing => return Ok(0),
            TimesToSet::Touch(now) => (Some(now), Some(now), false),
            TimesToSet::Set { atime, mtime } => (atime, mtime, true),
        };
        let mut metadata = inode.metadata()?;
        fs_flags::utimes_allowed(inode, explicit)?;
        self.linux_process().check_utimes(&metadata, explicit)?;
        if let Some(t) = atime {
            metadata.atime = rcore_fs::vfs::Timespec {
                sec: t.sec as i64,
                nsec: t.nsec as i32,
            };
        }
        if let Some(t) = mtime {
            metadata.mtime = rcore_fs::vfs::Timespec {
                sec: t.sec as i64,
                nsec: t.nsec as i32,
            };
        }
        // `notify_change` stamps the change time on every attribute change,
        // a time set by hand included: ctime is the one time a caller cannot
        // choose (xfstests generic/221 looks for it after a `futimens`).
        let now = TimeSpec::now();
        metadata.ctime = rcore_fs::vfs::Timespec {
            sec: now.sec as i64,
            nsec: now.nsec as i32,
        };
        inode.set_metadata(&metadata)?;
        Ok(0)
    }

    /// Get filesystem statistics
    /// (see [linux man statfs(2)](https://man7.org/linux/man-pages/man2/statfs.2.html)).
    ///
    /// The `statfs` system call returns information about a mounted filesystem.
    /// `path` is the pathname of **any file** within the mounted filesystem.
    /// `buf` is a pointer to a `StatFs` structure.
    pub fn sys_statfs(&self, path: UserInPtr<u8>, mut buf: UserOutPtr<StatFs>) -> SysResult {
        let path = &*path.as_c_path()?;
        info!("statfs: path={:?}, buf={:?}", path, buf);

        // `user_path_at(AT_FDCWD, pathname, LOOKUP_FOLLOW)`, and where the walk
        // ended, which is what decides the mount.
        buf.write(self.statfs_of_path(path)?)?;
        Ok(0)
    }

    /// What `statfs(path)` answers, for the native call and the i386 ones
    /// (`compat32::statfs`) to lay out each in its own structure.
    pub(crate) fn statfs_of_path(&self, path: &str) -> LxResult<StatFs> {
        let (inode, walked) =
            self.linux_process()
                .lookup_inode_walked(FileDesc::CWD, path, true)?;
        Ok(statfs_at(&inode, &walked.path()))
    }

    /// Get filesystem statistics
    /// (see [linux man statfs(2)](https://man7.org/linux/man-pages/man2/statfs.2.html)).
    ///
    /// The `fstatfs` system call returns information about a mounted filesystem.
    /// `fd` is the descriptor referencing an open file.
    /// `buf` is a pointer to a `StatFs` structure.
    pub fn sys_fstatfs(&self, fd: FileDesc, mut buf: UserOutPtr<StatFs>) -> SysResult {
        info!("statfs: fd={:?}, buf={:?}", fd, buf);
        buf.write(self.statfs_of_fd(fd)?)?;
        Ok(0)
    }

    /// What `fstatfs(fd)` answers. See [`Self::statfs_of_path`].
    pub(crate) fn statfs_of_fd(&self, fd: FileDesc) -> LxResult<StatFs> {
        // Every descriptor is on a filesystem: one with no path, a pipe, a
        // socket or an anonymous object, is on the pseudo filesystem its
        // name says. Only a `File` used to answer, so a socket or an eventfd
        // was `EBADF` and a pipe said whatever its inode's filesystem was.
        let file_like = self.linux_process().get_file_like(fd)?;
        let statfs = match pseudo_fs_of(&file_like.link_name()) {
            Some(magic) => pseudo_statfs(magic),
            None => match file_like.downcast_arc::<File>() {
                Ok(file) => {
                    // An end of a FIFO is on no filesystem; its node is,
                    // and the path it was opened by names that node.
                    let inode = file.inode();
                    let node = inode.downcast_ref::<Pipe>().and_then(Pipe::fifo_node);
                    statfs_at(&node.unwrap_or(inode), file.path())
                }
                Err(_) => pseudo_statfs(ANON_INODE_FS_MAGIC),
            },
        };
        Ok(statfs)
    }
}

/// The sound ioctls that block -- a PCM `WRITEI_FRAMES` on a blocking
/// descriptor, the PCM's `DRAIN` and the OSS `SNDCTL_DSP_SYNC` -- served by
/// the devices' sleeping waits. `None` for every other
/// request and every other file, which go to the synchronous `ioctl`.
/// A VT terminal, whose writes can be frozen by Ctrl-S: the inode, for
/// `sys_write` to wait out the freeze asleep
/// (`linux_object::fs::stdio::wait_while_output_stopped`).
fn console_tty(file_like: &Arc<dyn FileLike>) -> Option<Arc<dyn INode>> {
    use linux_object::fs::stdio::{Stdin, Stdout};
    let inode = file_like.downcast_ref::<File>()?.inode();
    let any = inode.as_any_ref();
    if any.downcast_ref::<Stdin>().is_none() && any.downcast_ref::<Stdout>().is_none() {
        return None;
    }
    Some(inode)
}

/// `/dev/dsp` opened without `O_NONBLOCK`: the inode, for `sys_write` to
/// hand its writes to `DspDev::write_pcm_sleeping`.
/// The `/dev/dsp` client `close(fd)` is about to release, when this fd is
/// the last reference to its open file: the fd table's and the caller's
/// handle, and nobody else's (a `dup`, a `fork`, an epoll interest list or a
/// wait in flight all hold one more).
fn dsp_released_by_close(file_like: &Arc<dyn FileLike>) -> Option<Arc<dyn INode>> {
    if Arc::strong_count(file_like) != 2 {
        return None;
    }
    let inode = file_like.downcast_ref::<File>()?.inode();
    if !inode
        .as_any_ref()
        .downcast_ref::<DspDev>()?
        .syncs_on_close()
    {
        return None;
    }
    Some(inode)
}

impl Syscall<'_> {
    /// Play out a `/dev/dsp` client's queue asleep before `close(2)` drops
    /// it. Linux `snd_pcm_oss_release` syncs on the last close, and so does
    /// `DspDev`'s `Drop` -- but `Drop` cannot sleep, and it spun one CPU for
    /// the whole tail of the stream (up to the device's buffer) every time an
    /// OSS player closed its fd: `cat musica.raw > /dev/dsp` ends that way.
    ///
    /// Only the last close waits, as in Linux. Anything that keeps the file
    /// alive past this close (a `dup`, a `fork`) skips it, and the drop of
    /// the last reference syncs as it always has.
    pub async fn sync_dsp_before_close(&self, fd: FileDesc) {
        let Ok(file_like) = self.linux_process().get_file_like(fd) else {
            return;
        };
        let Some(inode) = dsp_released_by_close(&file_like) else {
            return;
        };
        drop(file_like);
        if let Some(dsp) = inode.as_any_ref().downcast_ref::<DspDev>() {
            // An unconfigured stream has nothing to play: `Drop` takes the
            // same error and carries on.
            let _ = dsp.sync_sleeping().await;
        }
    }
}

/// A node a process serves (`devfs::ServedOpen`): its server never waits,
/// it answers `EAGAIN` when there is no room, and a blocking writer waits
/// in the kernel for the server to say there is, as a blocking reader does.
fn is_served(file_like: &Arc<dyn FileLike>) -> bool {
    file_like.downcast_ref::<File>().is_some_and(|f| {
        f.inode()
            .as_any_ref()
            .downcast_ref::<linux_object::fs::devfs::ServedOpen>()
            .is_some()
    })
}

fn blocking_dsp(file_like: &Arc<dyn FileLike>) -> Option<Arc<dyn INode>> {
    let flags = file_like.flags();
    // Not for a descriptor the write would refuse (`O_PATH`, read-only):
    // `File::write` answers those, with its `EBADF`.
    if flags.non_block() || !flags.writable() || flags.is_path() {
        return None;
    }
    let inode = file_like.downcast_ref::<File>()?.inode();
    inode.as_any_ref().downcast_ref::<DspDev>()?;
    Some(inode)
}

async fn pcm_sleeping_ioctl(
    file_like: &Arc<dyn FileLike>,
    request: usize,
    arg1: usize,
) -> Option<SysResult> {
    use linux_object::fs::devfs::{PcmBlockingIoctl, PcmDev};
    if file_like.flags().is_path() {
        return None;
    }
    let file = file_like.downcast_ref::<File>()?;
    let inode = file.inode();
    // A node a process serves, on an open that waits: its server answers
    // `EAGAIN` for what cannot be done yet, and the call waits for it here
    // (ALSA's `WRITEI_FRAMES` and `DRAIN` when the driver is a process).
    if let Some(served) = inode
        .as_any_ref()
        .downcast_ref::<linux_object::fs::devfs::ServedOpen>()
    {
        if file_like.flags().non_block() {
            return None;
        }
        return Some(served.ioctl_blocking(request as u32, arg1).await);
    }
    // And `SNDCTL_DSP_SYNC` on `/dev/dsp`, which waits out the queue.
    if DspDev::is_sync_ioctl(request as u32) {
        let dsp = inode.as_any_ref().downcast_ref::<DspDev>()?;
        return Some(dsp.sync_sleeping().await.map(|()| 0));
    }
    let kind = PcmBlockingIoctl::of(request as u32)?;
    let pcm = inode.as_any_ref().downcast_ref::<PcmDev>()?;
    let res = match kind {
        PcmBlockingIoctl::WriteiFrames if file_like.flags().non_block() => return None,
        PcmBlockingIoctl::WriteiFrames => pcm.writei_sleeping(arg1).await,
        PcmBlockingIoctl::Drain => pcm.drain_sleeping().await,
    };
    Some(res.map(|()| 0))
}

mod statfs_of;
use statfs_of::{pseudo_fs_of, pseudo_statfs, statfs_at, ANON_INODE_FS_MAGIC};

const F_LINUX_SPECIFIC_BASE: usize = 1024;

/// The file system statistics struct defined in linux
/// (see [linux man statfs(2)](https://man7.org/linux/man-pages/man2/statfs.2.html)).
#[repr(C)]
pub struct StatFs {
    pub(crate) f_type: i64,
    pub(crate) f_bsize: i64,
    pub(crate) f_blocks: u64,
    pub(crate) f_bfree: u64,
    pub(crate) f_bavail: u64,
    pub(crate) f_files: u64,
    pub(crate) f_ffree: u64,
    pub(crate) f_fsid: (i32, i32),
    pub(crate) f_namelen: isize,
    pub(crate) f_frsize: isize,
    pub(crate) f_flags: isize,
    pub(crate) f_spare: [isize; 4],
}

// 保证 `StatFs` 的定义和常见的 linux 一致
static_assertions::const_assert_eq!(120, core::mem::size_of::<StatFs>());

impl From<FsInfo> for StatFs {
    fn from(info: FsInfo) -> Self {
        StatFs {
            // Linux `f_type` is the filesystem magic (`statfs(2)`). Each VFS
            // fills `FsInfo::ftype`; a zero still falls back to EXT4 so
            // `df -T` never sees "unknown".
            f_type: if info.ftype != 0 {
                info.ftype as i64
            } else {
                0xEF53
            },
            f_bsize: info.bsize as _,
            f_blocks: info.blocks as _,
            f_bfree: info.bfree as _,
            f_bavail: info.bavail as _,
            f_files: info.files as _,
            f_ffree: info.ffree as _,
            // 一个由 OS 决定的号码，用于区分文件系统
            f_fsid: (0, 0),
            f_namelen: info.namemax as _,
            f_frsize: info.frsize as _,
            // The mount's flags, which the filesystem does not know: see
            // `statfs_at`.
            f_flags: 0,
            f_spare: [0; 4],
        }
    }
}

/// `F_SETFL` on a pipe: `O_DIRECT` turns packet mode on, its absence off,
/// as `pipe2(O_DIRECT)` sets it at the start.
fn setfl_pipe_direct(file_like: &Arc<dyn FileLike>, next: OpenFlags) {
    if let Some(file) = file_like.downcast_ref::<File>() {
        if let Some(pipe) = file.inode().downcast_ref::<Pipe>() {
            pipe.set_packet(next.contains(OpenFlags::DIRECT));
        }
    }
}

#[cfg(test)]
mod atime_tests;
#[cfg(test)]
mod not_a_file_tests;
#[cfg(test)]
mod setfl_pipe_direct_tests;
#[cfg(test)]
mod statfs_flags_tests;
#[cfg(test)]
mod statfs_pseudo_tests;
#[cfg(test)]
mod statfs_type_tests;

numeric_enum_macro::numeric_enum! {
    #[repr(usize)]
    #[allow(non_camel_case_types)]
    #[derive(Eq, PartialEq, Debug, Copy, Clone)]
    /// fcntl flags
    pub enum FcntlCmd {
        /// dup
        DUPFD = 0,
        /// get close_on_exec
        GETFD = 1,
        /// set/clear close_on_exec
        SETFD = 2,
        /// get file->f_flags
        GETFL = 3,
        /// set file->f_flags
        SETFL = 4,
        /// Get record locking info.
        GETLK = 5,
        /// Set record locking info (non-blocking).
        SETLK = 6,
        /// Set record locking info (blocking).
        SETLKW = 7,
        /// like F_DUPFD, but additionally set the close-on-exec flag
        DUPFD_CLOEXEC = F_LINUX_SPECIFIC_BASE + 6,
    }
}

/// `struct flock` from `<fcntl.h>` (x86-64/generic 64-bit layout: the i16
/// pair, 4 bytes padding, two i64s, an i32 and tail padding — 32 bytes).
#[repr(C)]
#[derive(Debug, Default, Clone, Copy)]
pub struct Flock {
    /// F_RDLCK / F_WRLCK / F_UNLCK.
    pub l_type: i16,
    /// SEEK_SET / SEEK_CUR / SEEK_END base for `l_start`.
    pub l_whence: i16,
    /// The alignment hole before `l_start`, spelt out so `F_GETLK` copies
    /// zeros out and not kernel stack bytes. Always zeros.
    pub _pad: [u8; 4],
    /// Offset relative to `l_whence`.
    pub l_start: i64,
    /// Byte count; 0 = to EOF and beyond, negative = the range before start.
    pub l_len: i64,
    /// Owner pid, filled in by F_GETLK.
    pub l_pid: i32,
    /// Tail padding, zeroed like `_pad`.
    pub _tail: [u8; 4],
}

mod pipe_size;
mod sync_all;
use pipe_size::pipe_size_round;

/// What `write(2)`/`writev(2)` do with an error from the file, given what
/// they already wrote and whether the fd is a pipe that blocks.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AfterWriteError {
    /// Park until the pipe has room, then write the rest.
    Wait,
    /// Report the bytes already taken; the error waits for the next call.
    Partial,
    /// Report the error.
    Fail,
}

/// `pipe_write`: a blocking writer never sees `EAGAIN`, it waits; every
/// other fd keeps the partial-write rule, and an error before any byte went
/// in is the call's answer.
pub(crate) fn after_write_error(e: LxError, waits: bool, written: usize) -> AfterWriteError {
    if e == LxError::EAGAIN && waits {
        AfterWriteError::Wait
    } else if written > 0 {
        AfterWriteError::Partial
    } else {
        AfterWriteError::Fail
    }
}

/// `SIGPIPE` goes with `EPIPE` from a pipe (`pipe_write`) or a socket
/// (`unix_stream_sendmsg`, `sk_stream_error`), not with the `EPIPE` a sound
/// device uses to say "underrun" (ALSA's `-EPIPE` is an `XRUN`, and no
/// signal comes with it).
pub(crate) fn sigpipe_due(e: LxError, stream: bool) -> bool {
    e == LxError::EPIPE && stream
}

/// A write that had put some bytes in when it met `EPIPE` returns their
/// count, and still sends `SIGPIPE` when the fd is a pipe: `pipe_write`
/// does `send_sig(SIGPIPE, current, 0)` on finding no reader whatever it
/// already wrote (`if (!ret) ret = -EPIPE` only picks the return value).
/// A blocking writer whose reader closed mid-write used to get its partial
/// count and no signal, so a program waiting for that `SIGPIPE` waited for
/// ever (gVisor `PipeTest.BlockPartialWriteClosed`). Sockets are not like
/// that: `unix_stream_sendmsg` signals only when `sent == 0`, and
/// `tcp_sendmsg` returns what it copied before looking at the error.
pub(crate) fn sigpipe_after_partial(e: LxError, pipe: bool) -> bool {
    e == LxError::EPIPE && pipe
}

/// The calls whose `EFBIG` comes with a `SIGXFSZ`: the ones that write a
/// file's bytes (`generic_write_check_limits` sends it when a write starts at
/// or past `RLIMIT_FSIZE`). The file answers `EFBIG` for the limit and the
/// call sends the signal only when that is its answer: a call that wrote
/// some bytes before reaching the limit returns their count, and no signal.
///
/// An `EFBIG` for a filesystem's own largest file (`MAX_LFS_FILESIZE`)
/// comes without it when there is no `RLIMIT_FSIZE`, as in Linux: the
/// dispatcher asks for a limit before it sends the signal.
pub(crate) fn writes_a_file(sys: &crate::Sys) -> bool {
    use crate::Sys;
    matches!(
        sys,
        Sys::WRITE
            | Sys::PWRITE64
            | Sys::WRITEV
            | Sys::PWRITEV
            | Sys::PWRITEV2
            | Sys::SENDFILE
            | Sys::COPY_FILE_RANGE
            | Sys::SPLICE
    )
}

/// Whether setting a file of `size` bytes to `new_len` breaks a
/// `RLIMIT_FSIZE` of `limit`. Only growing does: `inode_newsize_ok` looks at
/// the limit when `i_size < offset`, so a file already past the limit can
/// still be cut down to a length that is too.
pub(crate) fn grows_past_fsize(limit: u64, size: u64, new_len: u64) -> bool {
    limit != linux_object::process::RLIM_INFINITY && new_len > size && new_len > limit
}

#[cfg(test)]
mod pipe_size_tests;
#[cfg(test)]
mod pipe_write_tests;
#[cfg(test)]
mod staging_tests;

/// Two more arguments that the syscall declares wider than this tree read them:
/// `lseek`'s `whence` (an `int`, read as a `u8`) and `faccessat`'s `mode`
/// (validated by Linux, masked here).
///
/// Both failed the same way — silently and with a plausible answer. A bad
/// `whence` seeked to the offset instead of erroring, and a bad `mode` became
/// F_OK, which is the one answer a permission probe must never invent.
#[cfg(test)]
mod seek_and_access_tests;
#[cfg(test)]
mod truncate_type_tests;

/// The two length calls and the two filesystem-statistics calls, asked
/// through the syscalls: `truncate_type` and `ftruncate_type` have pure
/// tests above, but which syscall asks which of them -- they disagree about
/// a directory and about permissions -- is only visible end to end, and the
/// eight numbers of `statfs` had never been read back at all.
#[cfg(test)]
mod truncate_and_statfs_tests;

/// Where the two copying syscalls put their arguments. `copy_range` has
/// `copy_range_tests` for the loop itself; what nothing could see from
/// there is that `sendfile` hands the offset to the **input** and writes
/// the output at its own cursor, that an explicit offset comes back in the
/// caller's variable, and that both ends check their own window.
#[cfg(test)]
mod sendfile_and_copy_tests;

/// Which sync each of the five durability syscalls asks for. They all
/// return `Ok(0)` on a ramfs and differ only in the method they reach for,
/// so the module hands them a file that counts what it was asked, which
/// is also what makes `readahead`'s errors -- its whole contract, since
/// there is no page cache here to fill -- askable.
#[cfg(test)]
mod durability_tests;

/// What `fallocate` does to the file. `fallocate_mode_tests` decodes the
/// mode word; what nothing could see from there is that two of those modes
/// promise the range **reads back as zeros afterwards**, and that a caller
/// probing for a mode on a read-only descriptor is told about the mode.
#[cfg(test)]
mod fallocate_wiring_tests;

/// `SYNC_IOC_MERGE` is `_IOWR('>', 3, struct sync_merge_data)`: type `'>'`
/// (0x3e), nr 3, 48 bytes. Matched on type and nr, like the DRM syncobj fd
/// ioctls: the struct is UABI-frozen, and a size-pinned constant is how this
/// tree has lost ioctls before.
pub(crate) fn is_sync_ioc_merge(cmd: u32) -> bool {
    (cmd >> 8) & 0xff == 0x3e && cmd & 0xff == 3
}

/// `struct sync_merge_data` (`<linux/sync_file.h>`), what `SYNC_IOC_MERGE`
/// reads and writes back: `char name[32]; __s32 fd2; __s32 fence;
/// __u32 flags; __u32 pad;`.
///
/// It lives here, and not inside `Syscall::sys_sync_file_merge` where it was
/// declared, because the order of these fields is the ABI and a struct local
/// to a function body cannot be named by a test. The layout is pinned in
/// `drm_ioctl_layout_tests`.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SyncMergeData {
    /// The name Linux gives the merged fence, cut at 31 bytes and
    /// NUL-terminated by `sync_file_merge_op` before it is used and written
    /// back, as `data.name[sizeof(data.name) - 1] = '\0'` does.
    pub name: [u8; 32],
    pub fd2: i32,
    pub fence: i32,
    pub flags: u32,
    pub pad: u32,
}

/// `struct drm_mode_create_lease` (`drm.h`), the argument of
/// `DRM_IOCTL_MODE_CREATE_LEASE`: `__u64 object_ids; __u32 object_count;
/// __u32 flags; __u32 lessee_id; __s32 fd;`.
///
/// Here rather than inside `Syscall::sys_drm_prime` for the reason
/// [`SyncMergeData`] gives -- and `pub(super)` because that function now
/// lives next door, in `drm_prime`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct DrmModeCreateLease {
    object_ids: u64,
    object_count: u32,
    pub(super) flags: u32,
    pub(super) lessee_id: u32,
    pub(super) fd: i32,
}

/// The two syncobj-fd ioctls, the `sync_file` merge, and their UABI structs.
mod syncobj_fd;
use syncobj_fd::*;

#[cfg(test)]
mod sync_file_ioctl_tests;
#[cfg(test)]
mod sync_file_merge_table_tests;
#[cfg(test)]
mod syncobj_fd_ioctl_tests;
#[cfg(test)]
mod syncobj_fd_table_tests;

/// `posix_fadvise(2)` advice values. All of zCore's target arches
/// (x86_64/aarch64/riscv64) share the asm-generic numbering; s390 is the one
/// architecture that renumbers DONTNEED and NOREUSE, and this tree does not
/// target it.
const POSIX_FADV_NORMAL: usize = 0;
const POSIX_FADV_RANDOM: usize = 1;
const POSIX_FADV_SEQUENTIAL: usize = 2;
const POSIX_FADV_WILLNEED: usize = 3;
const POSIX_FADV_DONTNEED: usize = 4;
const POSIX_FADV_NOREUSE: usize = 5;

/// Whether `advice` is a value `posix_fadvise(2)` defines.
///
/// `madvise` in this same tree already answers this question for its own word
/// (`madvise_advice_known`, `vm.rs`), and `sync_file_range` answers it for
/// its flags thirty lines below. `fadvise` did not ask it at all, so every
/// number in the word -- a typo, a value from another architecture's
/// numbering, a `madvise` constant reached for by mistake -- came back as a
/// hint successfully taken. The two words are NOT the same list, which is the
/// whole reason each needs its own: `madvise` defines 8 (`MADV_FREE`) and
/// `fadvise` stops at 5.
pub(crate) fn fadvise_advice_known(advice: usize) -> bool {
    matches!(
        advice,
        POSIX_FADV_NORMAL
            | POSIX_FADV_RANDOM
            | POSIX_FADV_SEQUENTIAL
            | POSIX_FADV_WILLNEED
            | POSIX_FADV_DONTNEED
            | POSIX_FADV_NOREUSE
    )
}

/// How many zero bytes `fallocate` hands the file per write.
const FALLOCATE_ZERO_CHUNK: usize = 64 * 1024;

/// `fallocate(2)` modes (`include/uapi/linux/falloc.h`).
const FALLOC_FL_KEEP_SIZE: usize = 0x01;
const FALLOC_FL_PUNCH_HOLE: usize = 0x02;
const FALLOC_FL_COLLAPSE_RANGE: usize = 0x08;
const FALLOC_FL_ZERO_RANGE: usize = 0x10;
const FALLOC_FL_INSERT_RANGE: usize = 0x20;
const FALLOC_FL_UNSHARE_RANGE: usize = 0x40;

/// `FALLOC_FL_SUPPORTED_MASK` (`fs/open.c`). `FALLOC_FL_NO_HIDE_STALE` (0x04)
/// is deliberately NOT in it: no upstream filesystem implements it, so Linux
/// turns it away like any bit it does not know.
const FALLOC_FL_SUPPORTED_MASK: usize = FALLOC_FL_KEEP_SIZE
    | FALLOC_FL_PUNCH_HOLE
    | FALLOC_FL_COLLAPSE_RANGE
    | FALLOC_FL_ZERO_RANGE
    | FALLOC_FL_INSERT_RANGE
    | FALLOC_FL_UNSHARE_RANGE;

/// What a `fallocate(2)` `mode` word is asking for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FallocateOp {
    /// Make sure `[offset, offset + len)` is backed, growing the file to reach
    /// it unless `keep_size`.
    Allocate {
        /// `FALLOC_FL_KEEP_SIZE`: the file's length must not change.
        keep_size: bool,
    },
    /// The range must read back as zeros afterwards. `FALLOC_FL_PUNCH_HOLE`
    /// (which Linux requires to carry `KEEP_SIZE`) and `FALLOC_FL_ZERO_RANGE`
    /// both land here; only the second may grow the file.
    ZeroRange {
        /// `FALLOC_FL_KEEP_SIZE`: the file's length must not change.
        keep_size: bool,
    },
}

/// Read a `fallocate(2)` `mode` word, as `vfs_fallocate` does.
///
/// The three refusals that carry `EOPNOTSUPP` rather than `EINVAL` are not a
/// slip of the pen upstream: they say "this kernel could define that
/// combination and does not", which is what a caller probing for a feature
/// needs to hear, while `EINVAL` says "that combination will never mean
/// anything".
pub(crate) fn fallocate_op(mode: usize) -> Result<FallocateOp, LxError> {
    if mode & !FALLOC_FL_SUPPORTED_MASK != 0 {
        return Err(LxError::EOPNOTSUPP);
    }
    let keep_size = mode & FALLOC_FL_KEEP_SIZE != 0;
    if mode & FALLOC_FL_PUNCH_HOLE != 0 {
        // Punching and zeroing the same range are two different orders, and a
        // punch that is allowed to change the size is not a punch.
        if mode & FALLOC_FL_ZERO_RANGE != 0 || !keep_size {
            return Err(LxError::EOPNOTSUPP);
        }
    }
    // Collapse and insert must each be the only flag in the word; unshare
    // admits `KEEP_SIZE` beside it and nothing else.
    if mode & FALLOC_FL_COLLAPSE_RANGE != 0 && mode & !FALLOC_FL_COLLAPSE_RANGE != 0 {
        return Err(LxError::EINVAL);
    }
    if mode & FALLOC_FL_INSERT_RANGE != 0 && mode & !FALLOC_FL_INSERT_RANGE != 0 {
        return Err(LxError::EINVAL);
    }
    if mode & FALLOC_FL_UNSHARE_RANGE != 0
        && mode & !(FALLOC_FL_UNSHARE_RANGE | FALLOC_FL_KEEP_SIZE) != 0
    {
        return Err(LxError::EINVAL);
    }
    // Shifting every byte after `offset` is not something these filesystems
    // can do, and `EOPNOTSUPP` is exactly what a Linux filesystem without
    // support for it answers -- which is most of them.
    if mode & (FALLOC_FL_COLLAPSE_RANGE | FALLOC_FL_INSERT_RANGE) != 0 {
        return Err(LxError::EOPNOTSUPP);
    }
    if mode & (FALLOC_FL_PUNCH_HOLE | FALLOC_FL_ZERO_RANGE) != 0 {
        return Ok(FallocateOp::ZeroRange { keep_size });
    }
    // `UNSHARE_RANGE` asks for the range to stop being shared with a snapshot.
    // Nothing here shares extents, so plain allocation is the whole of it.
    Ok(FallocateOp::Allocate { keep_size })
}

/// The `flags` word of `copy_file_range(2)`, which defines none.
pub(crate) fn copy_file_range_flags(flags: usize) -> Result<(), LxError> {
    if flags != 0 {
        return Err(LxError::EINVAL);
    }
    Ok(())
}

#[cfg(test)]
mod fadvise_tests;

/// What a `utimensat(2)` / `utimes(2)` asks to be done to the file's times,
/// decoded as `utimes_common` does before it looks at the file: the
/// question of who may do it is [`LinuxProcess::check_utimes`]'s.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TimesToSet {
    /// Both `UTIME_OMIT`: success, and nothing is touched or checked.
    Nothing,
    /// A null `times`, or both `UTIME_NOW`: both times become this instant,
    /// and write access is enough (`ATTR_TOUCH`).
    Touch(TimeSpec),
    /// At least one time the caller chose (`ATTR_ATIME_SET` / `ATTR_MTIME_SET`):
    /// only the owner may. `None` is an `UTIME_OMIT` half, left as it is.
    Set {
        atime: Option<TimeSpec>,
        mtime: Option<TimeSpec>,
    },
}

/// `include/uapi/linux/stat.h`.
pub(crate) const UTIME_NOW: usize = (1 << 30) - 1;
pub(crate) const UTIME_OMIT: usize = (1 << 30) - 2;
const NSEC_PER_SEC: usize = 1_000_000_000;

/// `nsec_valid()`: `UTIME_NOW`, `UTIME_OMIT`, or a real nanosecond count.
fn nsec_valid(nsec: usize) -> bool {
    nsec == UTIME_NOW || nsec == UTIME_OMIT || nsec < NSEC_PER_SEC
}

/// The `times` of `utimensat(2)`, read the way `utimes_common` reads them.
///
/// Anything with a nanosecond field out of range is `EINVAL` before any
/// other consideration; both `UTIME_NOW` is the same as a null pointer;
/// both `UTIME_OMIT` asks for nothing; and an `UTIME_NOW` next to an
/// explicit value is that instant, set explicitly (the pair still needs
/// the owner: it is not a touch).
pub(crate) fn utimensat_times(times: Option<[TimeSpec; 2]>, now: TimeSpec) -> LxResult<TimesToSet> {
    let Some([a, m]) = times else {
        return Ok(TimesToSet::Touch(now));
    };
    if !nsec_valid(a.nsec) || !nsec_valid(m.nsec) {
        return Err(LxError::EINVAL);
    }
    if a.nsec == UTIME_NOW && m.nsec == UTIME_NOW {
        return Ok(TimesToSet::Touch(now));
    }
    if a.nsec == UTIME_OMIT && m.nsec == UTIME_OMIT {
        return Ok(TimesToSet::Nothing);
    }
    let one = |t: TimeSpec| match t.nsec {
        UTIME_OMIT => None,
        UTIME_NOW => Some(now),
        _ => Some(t),
    };
    Ok(TimesToSet::Set {
        atime: one(a),
        mtime: one(m),
    })
}

/// The `times` of `utimes(2)`: two `struct timeval`, both explicit, with a
/// microsecond field that must be one (`do_utimes` -> `get_timespec64`:
/// `EINVAL` past 999999). A null pointer is a touch.
#[cfg(any(target_arch = "x86_64", test))]
pub(crate) fn utimes_times(
    times: Option<[linux_object::time::TimeVal; 2]>,
    now: TimeSpec,
) -> LxResult<TimesToSet> {
    let Some([a, m]) = times else {
        return Ok(TimesToSet::Touch(now));
    };
    let one = |t: linux_object::time::TimeVal| -> LxResult<TimeSpec> {
        if t.usec >= 1_000_000 {
            return Err(LxError::EINVAL);
        }
        Ok(TimeSpec {
            sec: t.sec,
            nsec: t.usec * 1000,
        })
    };
    Ok(TimesToSet::Set {
        atime: Some(one(a)?),
        mtime: Some(one(m)?),
    })
}

#[cfg(test)]
mod utimes_gate_tests;
#[cfg(test)]
mod utimes_times_tests;

#[cfg(test)]
mod copy_file_range_flag_tests;
#[cfg(test)]
mod fallocate_mode_tests;
/// `utimes` through the syscall. Its pure half has `utimes_times_tests`
/// beside it; what only this can see is that the `timeval` microseconds
/// become nanoseconds on the way to the inode, and that a null pathname
/// here is a bad pointer and not the `futimens` of `utimensat`.
#[cfg(test)]
mod utimes_wiring_tests;

#[cfg(test)]
mod benches;
/// `sendfile(2)` and `copy_file_range(2)` on a ramfs file and a bounded,
/// socket-like output: own file for the size ceiling (`xtask tamano`), no
/// change to the tests.
#[cfg(test)]
mod copy_range_tests;

/// `pwritev2` flags (`include/uapi/linux/fs.h`).
const RWF_DSYNC: usize = 0x2;
const RWF_SYNC: usize = 0x4;
const RWF_ATOMIC: usize = 0x40;

/// `generic_atomic_write_valid`: a power-of-two length within the unit,
/// at an offset aligned to it.
fn atomic_write_valid(len: usize, pos: u64, min: usize, max: usize) -> bool {
    len.is_power_of_two() && len >= min && len <= max && pos.is_multiple_of(len as u64)
}

#[cfg(test)]
mod fcntl_families_tests;
#[cfg(test)]
mod read_write_refusal_tests;
#[cfg(test)]
mod record_lock_wiring_tests;
#[cfg(test)]
mod rwf_atomic_tests;
#[cfg(test)]
mod vfs_ioctl_tests;

/// The syscall halves of the two pipe-write rules `pipe_write_tests` decides
/// with pure helpers: the wait for room and the signal behind the `EPIPE`.
#[cfg(test)]
mod pipe_write_wiring_tests;

#[cfg(test)]
mod dsp_close_tests;
/// What the positional calls answer when the file takes less than it was
/// given, which nothing already in this tree does.
#[cfg(test)]
mod short_write_tests;

/// Memfd seals: `F_SEAL_GROW` and `F_SEAL_EXEC` kept, and who may add one.
#[cfg(test)]
mod memfd_seal_rule_tests;

/// `/dev/full`: zeros to read, `ENOSPC` to every write.
#[cfg(test)]
mod dev_full_tests;

/// The turn a `write(2)`/`writev(2)` to `file_like` waits for, asleep, and
/// holds while it writes: one for a file served from userspace (see
/// `File::served_write_turn`), none for anything else.
async fn served_write_turn(
    file_like: &Arc<dyn FileLike>,
) -> Option<linux_object::fs::WriteTurn<'_>> {
    match file_like.downcast_ref::<linux_object::fs::File>() {
        Some(file) => file.served_write_turn().await,
        None => None,
    }
}

/// The `[x11-pace]` span of a DRM ioctl (`None` for any other fd, or while
/// the accounting is off).
fn drm_pace_span(
    file_like: &Arc<dyn FileLike>,
    cmd: u32,
    pid: u64,
) -> Option<linux_object::fs::devfs::x11_pace::IoctlSpan> {
    use linux_object::fs::devfs::{drm_scheme as ds, x11_pace as pace};
    if (cmd >> 8) & 0xff != 0x64 || !pace::active() {
        return None;
    }
    let file = file_like.downcast_ref::<File>()?;
    file.inode()
        .as_any_ref()
        .downcast_ref::<linux_object::fs::devfs::DrmDev>()?;
    let kind = if ds::is_syncobj_wait_ioctl(cmd) {
        pace::Kind::SyncobjWait
    } else if ds::is_exec_ioctl(cmd) {
        pace::Kind::Exec
    } else if ds::is_cpu_prep_ioctl(cmd) {
        pace::Kind::CpuPrep
    } else {
        pace::Kind::Other
    };
    pace::IoctlSpan::begin(pid, kind)
}
