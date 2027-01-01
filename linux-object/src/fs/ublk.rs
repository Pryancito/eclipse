//! ublk: disks served by a program, as Linux's `drivers/block/ublk_drv.c`
//! has them. `/dev/ublk-control` makes and removes devices; each device is
//! a char node `/dev/ublkcN`, which its server (the "daemon") opens and
//! talks to over `io_uring` (`IORING_OP_URING_CMD`), and a disk
//! `/dev/ublkbN`, an ordinary [`BlockDev`] whose sectors are whatever the
//! server answers.
//!
//! # The protocol
//!
//! For each queue the server maps a table of request descriptors
//! (`struct ublksrv_io_desc`, read-only, at
//! `UBLKSRV_CMD_BUF_OFFSET + q * UBLK_MAX_QUEUE_DEPTH * 24`) and puts one
//! `UBLK_U_IO_FETCH_REQ` on its ring per tag, each naming a buffer of its
//! own. A request to the disk takes a fetched tag: its descriptor is
//! written, a write's data is copied into that tag's buffer, and the fetch
//! completes with `UBLK_IO_RES_OK`. The server does the I/O and answers
//! with `UBLK_U_IO_COMMIT_AND_FETCH_REQ`: the result (bytes, or `-errno`)
//! completes the disk's request, a read's data coming from the buffer, and
//! the tag is fetched again in the same command.
//!
//! The copies are done in the server's own context: the fetch waits on the
//! io_uring worker of the server's process, so its address space is the one
//! loaded when the request reaches it, and a commit is a call of the server.
//! The disk side never touches user memory: its data travels in a bounce
//! buffer of the request ([`Request`]).
//!
//! # When the server goes
//!
//! A fetch cancelled (its ring closed, its process killed) gives its tag
//! back, and a request already handed to it goes back to the queue. When
//! the last open of `/dev/ublkcN` closes -- the server is gone -- the device
//! stops, as Linux's does without `UBLK_F_USER_RECOVERY`: every request
//! waiting and every one to come fails with `EIO`, and `/dev/ublkbN` goes.
//! `UBLK_U_CMD_DEL_DEV` then removes what is left.
//!
//! What is left out: zero copy, `UBLK_F_USER_COPY`, `NEED_GET_DATA`, user
//! recovery, zoned disks, discard and write-zeroes (the disk has none to
//! offer, as one with no discard parameters).

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::future::Future;
use core::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use core::task::{Context, Poll, Waker};

use lock::Mutex;
use rcore_fs::vfs::{make_rdev, FileType, FsError, INode, Metadata, PollStatus, Result, Timespec};
use rcore_fs_devfs::DevFS;
use zcore_drivers::scheme::{BlockReadFuture, BlockScheme, Scheme};
use zcore_drivers::{DeviceError, DeviceResult};
use zircon_object::vm::VmObject;

use super::devfs::BlockDev;
use super::io_uring::Notify;
use crate::error::{LxError, LxResult};

#[cfg(test)]
mod tests;

// Control commands (`UBLK_CMD_*`, the `_IOC_NR` of `UBLK_U_CMD_*`).
pub const CMD_GET_QUEUE_AFFINITY: u32 = 0x01;
pub const CMD_GET_DEV_INFO: u32 = 0x02;
pub const CMD_ADD_DEV: u32 = 0x04;
pub const CMD_DEL_DEV: u32 = 0x05;
pub const CMD_START_DEV: u32 = 0x06;
pub const CMD_STOP_DEV: u32 = 0x07;
pub const CMD_SET_PARAMS: u32 = 0x08;
pub const CMD_GET_PARAMS: u32 = 0x09;
pub const CMD_GET_DEV_INFO2: u32 = 0x12;
pub const CMD_GET_FEATURES: u32 = 0x13;
pub const CMD_DEL_DEV_ASYNC: u32 = 0x14;

// I/O commands (`UBLK_IO_*`).
pub const IO_FETCH_REQ: u32 = 0x20;
pub const IO_COMMIT_AND_FETCH_REQ: u32 = 0x21;

/// `UBLK_IO_RES_OK`: the fetch has a request.
pub const IO_RES_OK: i32 = 0;
/// `UBLK_IO_RES_ABORT` (`-ENODEV`): the device stops, fetch no more.
pub const IO_RES_ABORT: i32 = -19;

// `UBLK_IO_OP_*`.
pub const OP_READ: u32 = 0;
pub const OP_WRITE: u32 = 1;
pub const OP_FLUSH: u32 = 2;

/// `UBLK_F_URING_CMD_COMP_IN_TASK`.
pub const F_URING_CMD_COMP_IN_TASK: u64 = 1 << 1;
/// `UBLK_F_CMD_IOCTL_ENCODE`: the commands are `_IOWR('u', nr, ..)`.
pub const F_CMD_IOCTL_ENCODE: u64 = 1 << 6;
/// What this driver does (`UBLK_F_ALL` of it), which `GET_FEATURES`
/// answers and `ADD_DEV` keeps of what it is asked.
pub const FEATURES: u64 = F_URING_CMD_COMP_IN_TASK | F_CMD_IOCTL_ENCODE;

/// `UBLK_S_DEV_DEAD`.
pub const S_DEV_DEAD: u16 = 0;
/// `UBLK_S_DEV_LIVE`.
pub const S_DEV_LIVE: u16 = 1;

/// `UBLK_MAX_QUEUE_DEPTH`.
pub const MAX_QUEUE_DEPTH: usize = 4096;
/// `UBLK_MAX_NR_QUEUES`.
pub const MAX_NR_QUEUES: usize = 4096;
/// `UBLK_IO_BUF_BITS`: the largest request, 32 MiB.
const MAX_IO_BUF_BYTES: u32 = 1 << 25;
/// Device ids handed out (`UBLK_MAX_UBLKS`).
const MAX_DEVICES: u32 = 1 << 20;
/// `sizeof(struct ublksrv_io_desc)`.
pub const IOD_SIZE: usize = 24;
/// `sizeof(struct ublksrv_ctrl_dev_info)`.
pub const INFO_SIZE: usize = 64;
/// `sizeof(struct ublk_params)` as this driver knows it: `len`, `types`,
/// `basic`, `discard`, `devt`, `zoned`.
pub const PARAMS_SIZE: usize = 112;
/// `UBLK_PARAM_TYPE_BASIC`.
pub const PARAM_TYPE_BASIC: u32 = 1;
/// `UBLK_FEATURES_LEN`.
const FEATURES_LEN: u16 = 8;

/// The char major of `/dev/ublkcN` and the block major of `/dev/ublkbN`:
/// dynamic ones on Linux (`alloc_chrdev_region`, `alloc_disk`), here fixed.
const UBLKC_MAJOR: usize = 241;
pub const UBLKB_MAJOR: usize = 252;
/// `MISC_MAJOR` and a dynamic minor for `/dev/ublk-control`.
const MISC_MAJOR: usize = 10;
const CONTROL_MINOR: usize = 120;

fn u16_at(b: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([b[at], b[at + 1]])
}
fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}
fn u64_at(b: &[u8], at: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(a)
}

/// The number of a command: `_IOC_NR` of an encoded one (type `'u'`), the
/// number itself of a plain one (before `UBLK_F_CMD_IOCTL_ENCODE`).
pub fn cmd_nr(cmd_op: u32) -> Option<u32> {
    if cmd_op <= 0xff {
        return Some(cmd_op);
    }
    if (cmd_op >> 8) & 0xff == b'u' as u32 {
        return Some(cmd_op & 0xff);
    }
    None
}

/// `struct ublksrv_ctrl_cmd`, the 32 bytes of a control command.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CtrlCmd {
    pub dev_id: u32,
    pub queue_id: u16,
    pub len: u16,
    pub addr: u64,
    pub data: u64,
}

impl CtrlCmd {
    pub fn parse(b: &[u8]) -> Self {
        Self {
            dev_id: u32_at(b, 0),
            queue_id: u16_at(b, 4),
            len: u16_at(b, 6),
            addr: u64_at(b, 8),
            data: u64_at(b, 16),
        }
    }
}

/// `struct ublksrv_io_cmd`, the 16 bytes of an I/O command.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IoCmd {
    pub q_id: u16,
    pub tag: u16,
    pub result: i32,
    pub addr: u64,
}

impl IoCmd {
    pub fn parse(b: &[u8]) -> Self {
        Self {
            q_id: u16_at(b, 0),
            tag: u16_at(b, 2),
            result: u32_at(b, 4) as i32,
            addr: u64_at(b, 8),
        }
    }
}

/// Who asks a control command: the owner a new device gets, and whether
/// it may make one (`CAP_SYS_ADMIN`; this driver has no unprivileged
/// devices).
#[derive(Debug, Clone, Copy)]
pub struct Caller {
    pub uid: u32,
    pub gid: u32,
    pub admin: bool,
}

/// A request to the disk, from its submission to its completion.
pub struct Request {
    op: u32,
    sector: u64,
    sectors: u32,
    /// What a write carries, what a read brings back.
    data: Mutex<Vec<u8>>,
    /// The result, `PENDING` until it comes.
    res: AtomicI64,
    done: Notify,
}

const PENDING: i64 = i64::MIN;

impl Request {
    fn new(op: u32, sector: u64, data: Vec<u8>) -> Arc<Self> {
        Arc::new(Self {
            op,
            sector,
            sectors: (data.len() / 512) as u32,
            data: Mutex::new(data),
            res: AtomicI64::new(PENDING),
            done: Notify::default(),
        })
    }

    fn len(&self) -> usize {
        self.sectors as usize * 512
    }

    /// The first completion counts; a request failed by a device going
    /// away is not completed again by a late commit.
    fn complete(&self, res: i32) {
        if self
            .res
            .compare_exchange(PENDING, res as i64, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            self.done.notify();
        }
    }

    async fn wait(&self) -> i32 {
        loop {
            let seen = self.done.gen();
            let r = self.res.load(Ordering::Acquire);
            if r != PENDING {
                return r as i32;
            }
            self.done.changed(seen).await;
        }
    }

    /// The descriptor the server reads (`struct ublksrv_io_desc`).
    fn iod(&self, addr: u64) -> [u8; IOD_SIZE] {
        let mut d = [0u8; IOD_SIZE];
        d[0..4].copy_from_slice(&self.op.to_le_bytes());
        d[4..8].copy_from_slice(&self.sectors.to_le_bytes());
        d[8..16].copy_from_slice(&self.sector.to_le_bytes());
        d[16..24].copy_from_slice(&addr.to_le_bytes());
        d
    }
}

/// Where a tag is.
enum Tag {
    /// No command of the server's on it.
    Idle,
    /// A fetch waits on it, with its buffer, and the request handed to it
    /// once there is one.
    Fetched {
        addr: u64,
        req: Option<Arc<Request>>,
        waker: Option<Waker>,
    },
    /// The server has its request, and answers it with a commit.
    Owned { req: Arc<Request>, addr: u64 },
}

struct QueueInner {
    tags: Vec<Tag>,
    /// Fetched tags with nothing handed to them, oldest first.
    free: VecDeque<u16>,
    /// Requests waiting for a tag.
    pending: VecDeque<Arc<Request>>,
    /// Tags fetched at least once (`nr_io_ready`).
    ever: Vec<bool>,
}

struct Queue {
    /// The descriptor table the server maps.
    iods: Arc<VmObject>,
    inner: Mutex<QueueInner>,
}

/// What changes over a device's life.
struct DevState {
    state: u16,
    pid: i32,
    params: Option<[u8; PARAMS_SIZE]>,
    /// `/dev/ublkbN`, while the disk is there.
    disk: bool,
    removed: bool,
}

/// One ublk device.
pub struct UblkDev {
    id: u32,
    nr_queues: u16,
    depth: u16,
    max_io: u32,
    flags: u64,
    srv_flags: u64,
    uid: u32,
    gid: u32,
    queues: Vec<Queue>,
    st: Mutex<DevState>,
    /// The device stopped: its server went, or was told to stop. Requests
    /// fail, fetches abort.
    gone: AtomicBool,
    /// Tags fetched for the first time, for `START_DEV` to wait on.
    ready: AtomicUsize,
    changed: Notify,
    /// Opens of `/dev/ublkcN` (`O_PATH` ones left out: they open nothing).
    opens: AtomicUsize,
    /// `/dev/ublkcN` is open (`UB_STATE_OPEN`): its server's, the one open
    /// it may have.
    claimed: AtomicBool,
    next_queue: AtomicUsize,
}

lazy_static::lazy_static! {
    static ref DEVICES: Mutex<BTreeMap<u32, Arc<UblkDev>>> = Mutex::new(BTreeMap::new());
}

fn find(id: u32) -> LxResult<Arc<UblkDev>> {
    DEVICES.lock().get(&id).cloned().ok_or(LxError::ENODEV)
}

fn cdev_name(id: u32) -> String {
    alloc::format!("ublkc{id}")
}

pub fn bdev_name(id: u32) -> String {
    alloc::format!("ublkb{id}")
}

/// The device `/dev/ublkbN` or `/dev/ublkcN` names.
pub fn by_name(name: &str) -> Option<Arc<UblkDev>> {
    let n = name
        .strip_prefix("ublkb")
        .or_else(|| name.strip_prefix("ublkc"))?;
    find(n.parse().ok()?).ok()
}

/// Its name in `/dev` made or gone, with the `IN_CREATE` or `IN_DELETE`
/// a watch on `/dev` sees (udev's job on Linux: the liburing test waits on
/// it).
fn dev_node(name: &str, node: Option<Arc<dyn INode>>) {
    use super::inotify::{registry, IN_CREATE, IN_DELETE};
    let Some(root) = super::DEVFS_ROOT.lock().clone() else {
        return;
    };
    let mask = match node {
        Some(n) => match root.add(name, n) {
            Ok(()) => IN_CREATE,
            Err(FsError::EntryExist) => return,
            Err(e) => {
                warn!("[ublk] /dev/{}: {:?}", name, e);
                return;
            }
        },
        None => match root.remove(name) {
            Ok(()) => IN_DELETE,
            Err(_) => return,
        },
    };
    if registry::active() {
        if let Some(key) = registry::key_of(&*root) {
            registry::notify(
                key,
                registry::What {
                    mask,
                    name: Some(name),
                    ..Default::default()
                },
            );
        }
    }
}

impl UblkDev {
    fn new(id: u32, info: &[u8], caller: Caller) -> LxResult<Arc<Self>> {
        let nr = u16_at(info, 0) as usize;
        let depth = u16_at(info, 2) as usize;
        if nr == 0 || nr > MAX_NR_QUEUES || depth == 0 || depth > MAX_QUEUE_DEPTH {
            return Err(LxError::EINVAL);
        }
        // One queue per CPU at most (`min(nr_hw_queues, nr_cpu_ids)`).
        let cpus = (kernel_hal::cpu::cpu_count() as usize).max(1);
        let nr = nr.min(cpus);
        let max_io = (u32_at(info, 8).min(MAX_IO_BUF_BYTES) & !0xfff).max(4096);
        let mut queues = Vec::with_capacity(nr);
        let table = depth * IOD_SIZE;
        for _ in 0..nr {
            let pages = table.div_ceil(4096);
            let iods = VmObject::new_paged(pages);
            // Committed now: a request writes its descriptor under the
            // queue's lock, which is no place to find a frame.
            iods.commit(0, pages * 4096).map_err(|_| LxError::ENOMEM)?;
            queues.push(Queue {
                iods,
                inner: Mutex::new(QueueInner {
                    tags: (0..depth).map(|_| Tag::Idle).collect(),
                    free: VecDeque::new(),
                    pending: VecDeque::new(),
                    ever: vec![false; depth],
                }),
            });
        }
        let flags = (u64_at(info, 24) & FEATURES) | F_URING_CMD_COMP_IN_TASK | F_CMD_IOCTL_ENCODE;
        Ok(Arc::new(Self {
            id,
            nr_queues: nr as u16,
            depth: depth as u16,
            max_io,
            flags,
            srv_flags: u64_at(info, 32),
            uid: caller.uid,
            gid: caller.gid,
            queues,
            st: Mutex::new(DevState {
                state: S_DEV_DEAD,
                pid: -1,
                params: None,
                disk: false,
                removed: false,
            }),
            gone: AtomicBool::new(false),
            ready: AtomicUsize::new(0),
            changed: Notify::default(),
            opens: AtomicUsize::new(0),
            claimed: AtomicBool::new(false),
            next_queue: AtomicUsize::new(0),
        }))
    }

    pub fn id(&self) -> u32 {
        self.id
    }

    /// `struct ublksrv_ctrl_dev_info` as it stands.
    pub fn info(&self) -> [u8; INFO_SIZE] {
        let st = self.st.lock();
        let mut b = [0u8; INFO_SIZE];
        b[0..2].copy_from_slice(&self.nr_queues.to_le_bytes());
        b[2..4].copy_from_slice(&self.depth.to_le_bytes());
        b[4..6].copy_from_slice(&st.state.to_le_bytes());
        b[8..12].copy_from_slice(&self.max_io.to_le_bytes());
        b[12..16].copy_from_slice(&self.id.to_le_bytes());
        b[16..20].copy_from_slice(&st.pid.to_le_bytes());
        b[24..32].copy_from_slice(&self.flags.to_le_bytes());
        b[32..40].copy_from_slice(&self.srv_flags.to_le_bytes());
        b[40..44].copy_from_slice(&self.uid.to_le_bytes());
        b[44..48].copy_from_slice(&self.gid.to_le_bytes());
        b
    }

    fn gone(&self) -> bool {
        self.gone.load(Ordering::Acquire)
    }

    fn all_tags(&self) -> usize {
        self.nr_queues as usize * self.depth as usize
    }

    /// The disk's size in sectors and its logical block, from the basic
    /// parameters.
    fn geometry(&self) -> (u64, usize) {
        match &self.st.lock().params {
            Some(p) => (u64_at(p, 8 + 16), 1usize << p[8 + 4]),
            None => (0, 512),
        }
    }

    /// The largest request handed to the server at once, in bytes.
    fn max_request(&self) -> usize {
        let mut max = self.max_io as usize;
        if let Some(p) = &self.st.lock().params {
            let sectors = u32_at(p, 8 + 8) as usize;
            if sectors != 0 {
                max = max.min(sectors * 512);
            }
        }
        max.max(512)
    }

    /// Hand `req` to fetched tag `tag` of queue `q`.
    fn assign(q: &Queue, inner: &mut QueueInner, tag: u16, req: Arc<Request>) {
        if let Tag::Fetched {
            addr,
            req: slot,
            waker,
        } = &mut inner.tags[tag as usize]
        {
            let _ = q.iods.write(tag as usize * IOD_SIZE, &req.iod(*addr));
            *slot = Some(req);
            if let Some(w) = waker.take() {
                w.wake();
            }
        }
    }

    /// Put `req` on a free tag, or in line for one.
    fn dispatch(&self, req: Arc<Request>) {
        let n = self.queues.len();
        let first = self.next_queue.fetch_add(1, Ordering::Relaxed) % n;
        for i in 0..n {
            let q = &self.queues[(first + i) % n];
            let mut g = q.inner.lock();
            if self.gone() {
                drop(g);
                req.complete(-(LxError::EIO as i32));
                return;
            }
            if let Some(tag) = g.free.pop_front() {
                Self::assign(q, &mut g, tag, req);
                return;
            }
        }
        let mut g = self.queues[first].inner.lock();
        if self.gone() {
            drop(g);
            req.complete(-(LxError::EIO as i32));
            return;
        }
        g.pending.push_back(req);
    }

    /// One request to the server, whole: its result.
    async fn submit(&self, op: u32, sector: u64, data: Vec<u8>) -> (i32, Arc<Request>) {
        let req = Request::new(op, sector, data);
        self.dispatch(req.clone());
        (req.wait().await, req)
    }

    /// Read `buf.len()` bytes from `sector`, in requests the server takes.
    async fn read(&self, sector: usize, buf: &mut [u8]) -> DeviceResult {
        let max = self.max_request();
        let mut done = 0;
        while done < buf.len() {
            let len = (buf.len() - done).min(max);
            let (res, req) = self
                .submit(OP_READ, (sector + done / 512) as u64, vec![0u8; len])
                .await;
            if res < 0 || res as usize != len {
                return Err(DeviceError::IoError);
            }
            buf[done..done + len].copy_from_slice(&req.data.lock()[..len]);
            done += len;
        }
        Ok(())
    }

    async fn write(&self, sector: usize, buf: &[u8]) -> DeviceResult {
        let max = self.max_request();
        let mut done = 0;
        while done < buf.len() {
            let len = (buf.len() - done).min(max);
            let (res, _) = self
                .submit(
                    OP_WRITE,
                    (sector + done / 512) as u64,
                    buf[done..done + len].to_vec(),
                )
                .await;
            if res < 0 || res as usize != len {
                return Err(DeviceError::IoError);
            }
            done += len;
        }
        Ok(())
    }

    async fn flush(&self) -> DeviceResult {
        let (res, _) = self.submit(OP_FLUSH, 0, Vec::new()).await;
        if res < 0 {
            return Err(DeviceError::IoError);
        }
        Ok(())
    }

    /// The device stops: everything waiting fails, every fetch aborts,
    /// and the disk goes from `/dev`.
    fn stop(&self) {
        self.gone.store(true, Ordering::Release);
        for q in &self.queues {
            let mut failed = Vec::new();
            let mut wake = Vec::new();
            {
                let mut g = q.inner.lock();
                failed.extend(g.pending.drain(..));
                g.free.clear();
                for t in g.tags.iter_mut() {
                    match t {
                        Tag::Fetched { req, waker, .. } => {
                            failed.extend(req.take());
                            wake.extend(waker.take());
                        }
                        Tag::Owned { req, .. } => {
                            failed.push(req.clone());
                            *t = Tag::Idle;
                        }
                        Tag::Idle => {}
                    }
                }
            }
            for r in failed {
                r.complete(-(LxError::EIO as i32));
            }
            for w in wake {
                w.wake();
            }
        }
        self.changed.notify();
        let disk = {
            let mut st = self.st.lock();
            st.state = S_DEV_DEAD;
            core::mem::take(&mut st.disk)
        };
        if disk {
            dev_node(&bdev_name(self.id), None);
        }
    }

    fn queue_tag(&self, cmd: &IoCmd) -> LxResult<&Queue> {
        let q = self.queues.get(cmd.q_id as usize).ok_or(LxError::EINVAL)?;
        if cmd.tag >= self.depth {
            return Err(LxError::EINVAL);
        }
        Ok(q)
    }

    /// The commit half of `COMMIT_AND_FETCH_REQ`, in the server's context:
    /// a read's data from its buffer, then the request's completion.
    pub fn commit(&self, cmd: &IoCmd) -> LxResult {
        let q = self.queue_tag(cmd)?;
        let (req, addr) = {
            let mut g = q.inner.lock();
            let t = &mut g.tags[cmd.tag as usize];
            match core::mem::replace(t, Tag::Idle) {
                Tag::Owned { req, addr } => (req, addr),
                other => {
                    *t = other;
                    return Err(LxError::EINVAL);
                }
            }
        };
        let mut res = cmd.result;
        if req.op == OP_READ && res > 0 {
            let n = (res as usize).min(req.len());
            match kernel_hal::user::UserInPtr::<u8>::from(addr as usize).read_array(n) {
                Ok(bytes) => req.data.lock()[..n].copy_from_slice(&bytes),
                Err(_) => res = -(LxError::EIO as i32),
            }
        }
        req.complete(res);
        Ok(())
    }

    /// Put a fetch on tag `cmd.tag`: `IoCmd::addr` is its buffer.
    fn arm(&self, cmd: &IoCmd) -> core::result::Result<(), i32> {
        let q = self.queue_tag(cmd).map_err(|e| -(e as i32))?;
        let first = {
            let mut g = q.inner.lock();
            if self.gone() {
                return Err(IO_RES_ABORT);
            }
            let tag = cmd.tag as usize;
            if !matches!(g.tags[tag], Tag::Idle) {
                return Err(-(LxError::EINVAL as i32));
            }
            g.tags[tag] = Tag::Fetched {
                addr: cmd.addr,
                req: None,
                waker: None,
            };
            let first = !g.ever[tag];
            g.ever[tag] = true;
            match g.pending.pop_front() {
                Some(req) => Self::assign(q, &mut g, cmd.tag, req),
                None => g.free.push_back(cmd.tag),
            }
            first
        };
        if first {
            self.ready.fetch_add(1, Ordering::AcqRel);
            self.changed.notify();
        }
        Ok(())
    }

    fn poll_fetch(
        &self,
        cmd: &IoCmd,
        cx: &mut Context<'_>,
    ) -> Poll<core::result::Result<(Arc<Request>, u64), i32>> {
        let q = &self.queues[cmd.q_id as usize];
        let mut g = q.inner.lock();
        let gone = self.gone();
        let t = &mut g.tags[cmd.tag as usize];
        match t {
            Tag::Fetched { addr, req, waker } => {
                if let Some(r) = req.take() {
                    let addr = *addr;
                    *t = Tag::Owned {
                        req: r.clone(),
                        addr,
                    };
                    return Poll::Ready(Ok((r, addr)));
                }
                if gone {
                    *t = Tag::Idle;
                    g.free.retain(|f| *f != cmd.tag);
                    return Poll::Ready(Err(IO_RES_ABORT));
                }
                *waker = Some(cx.waker().clone());
                Poll::Pending
            }
            // Taken from under the fetch: the device stopped.
            _ => Poll::Ready(Err(IO_RES_ABORT)),
        }
    }

    /// A fetch that will not complete gives its tag back, and its request,
    /// if it had one, to whoever fetches next.
    fn disarm(&self, cmd: &IoCmd) {
        let q = &self.queues[cmd.q_id as usize];
        let mut g = q.inner.lock();
        let tag = cmd.tag as usize;
        if let Tag::Fetched { req, .. } = &mut g.tags[tag] {
            let req = req.take();
            g.tags[tag] = Tag::Idle;
            g.free.retain(|f| *f != cmd.tag);
            if let Some(r) = req {
                match g.free.pop_front() {
                    Some(other) => Self::assign(q, &mut g, other, r),
                    None => g.pending.push_front(r),
                }
            }
        }
    }

    /// The fetch half of a fetch or a commit-and-fetch, which waits for a
    /// request in the server's context: what its completion says.
    pub async fn fetch(&self, cmd: IoCmd) -> i32 {
        let cmd = &cmd;
        if let Err(e) = self.arm(cmd) {
            return e;
        }
        struct Armed<'a>(&'a UblkDev, IoCmd, bool);
        impl Drop for Armed<'_> {
            fn drop(&mut self) {
                if self.2 {
                    self.0.disarm(&self.1);
                }
            }
        }
        let mut armed = Armed(self, *cmd, true);
        let got = core::future::poll_fn(|cx| self.poll_fetch(cmd, cx)).await;
        armed.2 = false;
        let (req, addr) = match got {
            Ok(x) => x,
            Err(e) => return e,
        };
        if req.op == OP_WRITE {
            let data = req.data.lock().clone();
            let mut out = kernel_hal::user::UserOutPtr::<u8>::from(addr as usize);
            if out.write_array(&data).is_err() {
                // Its buffer is not there: the request fails, and so does
                // the fetch.
                let q = &self.queues[cmd.q_id as usize];
                q.inner.lock().tags[cmd.tag as usize] = Tag::Idle;
                req.complete(-(LxError::EIO as i32));
                return -(LxError::EFAULT as i32);
            }
        }
        IO_RES_OK
    }

    /// `START_DEV` waits for this: every tag of every queue fetched once.
    fn all_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire) >= self.all_tags()
    }
}

/// Read `len` bytes of a command's buffer.
fn read_user(addr: u64, len: usize) -> LxResult<Vec<u8>> {
    if addr == 0 {
        return Err(LxError::EINVAL);
    }
    kernel_hal::user::UserInPtr::<u8>::from(addr as usize)
        .read_array(len)
        .map_err(|_| LxError::EFAULT)
}

fn write_user(addr: u64, bytes: &[u8]) -> LxResult {
    if addr == 0 {
        return Err(LxError::EINVAL);
    }
    kernel_hal::user::UserOutPtr::<u8>::from(addr as usize)
        .write_array(bytes)
        .map_err(|_| LxError::EFAULT)
}

/// Whether a control command has to wait (`START_DEV`, for the server's
/// fetches): it then runs as [`control_wait`], off the submitter.
pub fn control_waits(nr: u32) -> bool {
    nr == CMD_START_DEV
}

/// `ADD_DEV`: `cmd.addr` holds the `ublksrv_ctrl_dev_info` asked for, and
/// gets the one made.
fn add_dev(cmd: &CtrlCmd, caller: Caller) -> LxResult<usize> {
    if cmd.len as usize != INFO_SIZE || cmd.queue_id != u16::MAX {
        return Err(LxError::EINVAL);
    }
    let info = read_user(cmd.addr, INFO_SIZE)?;
    if u32_at(&info, 12) != cmd.dev_id {
        return Err(LxError::EINVAL);
    }
    let dev = {
        let mut list = DEVICES.lock();
        let id = if cmd.dev_id == u32::MAX {
            let mut i = 0;
            while list.contains_key(&i) {
                i += 1;
            }
            i
        } else {
            cmd.dev_id
        };
        if id >= MAX_DEVICES {
            return Err(LxError::EINVAL);
        }
        if list.contains_key(&id) {
            return Err(LxError::EEXIST);
        }
        let dev = UblkDev::new(id, &info, caller)?;
        list.insert(id, dev.clone());
        dev
    };
    if let Err(e) = write_user(cmd.addr, &dev.info()) {
        DEVICES.lock().remove(&dev.id);
        return Err(e);
    }
    dev_node(
        &cdev_name(dev.id),
        Some(Arc::new(UblkChar::new(dev.clone()))),
    );
    Ok(0)
}

/// `DEL_DEV`: the device stops if it has not, and goes.
fn del_dev(dev: &Arc<UblkDev>) -> LxResult<usize> {
    {
        let mut st = dev.st.lock();
        if st.removed {
            return Err(LxError::ENODEV);
        }
        st.removed = true;
    }
    dev.stop();
    DEVICES.lock().remove(&dev.id);
    dev_node(&cdev_name(dev.id), None);
    Ok(0)
}

fn set_params(dev: &UblkDev, cmd: &CtrlCmd) -> LxResult<usize> {
    let head = read_user(cmd.addr, 8)?;
    let len = (u32_at(&head, 0) as usize).min(PARAMS_SIZE);
    if len < 8 || (cmd.len as usize) < len {
        return Err(LxError::EINVAL);
    }
    let mut p = [0u8; PARAMS_SIZE];
    p[..len].copy_from_slice(&read_user(cmd.addr, len)?);
    p[0..4].copy_from_slice(&(len as u32).to_le_bytes());
    let types = u32_at(&p, 4);
    if types & PARAM_TYPE_BASIC != 0 {
        // `ublk_validate_params`: a logical block of 512 bytes to a page,
        // a physical one no smaller, and a request no larger than the
        // buffers.
        let (lbs, pbs) = (p[8 + 4], p[8 + 5]);
        if !(9..=12).contains(&lbs) || pbs < lbs {
            return Err(LxError::EINVAL);
        }
        let max = u32_at(&p, 8 + 8);
        if max as u64 * 512 > dev.max_io as u64 {
            return Err(LxError::EINVAL);
        }
    }
    let mut st = dev.st.lock();
    if st.state == S_DEV_LIVE {
        return Err(LxError::EACCES);
    }
    st.params = Some(p);
    Ok(0)
}

fn get_params(dev: &UblkDev, cmd: &CtrlCmd) -> LxResult<usize> {
    let head = read_user(cmd.addr, 8)?;
    let len = (u32_at(&head, 0) as usize).min(PARAMS_SIZE);
    if len < 8 || (cmd.len as usize) < len {
        return Err(LxError::EINVAL);
    }
    let p = dev.st.lock().params.unwrap_or([0u8; PARAMS_SIZE]);
    let mut out = p;
    out[0..4].copy_from_slice(&(len as u32).to_le_bytes());
    write_user(cmd.addr, &out[..len])?;
    Ok(0)
}

/// The control commands that do not wait, on `/dev/ublk-control`.
pub fn control_now(nr: u32, cmd: &CtrlCmd, caller: Caller) -> LxResult<usize> {
    if nr == CMD_GET_FEATURES {
        if cmd.len != FEATURES_LEN {
            return Err(LxError::EINVAL);
        }
        write_user(cmd.addr, &FEATURES.to_le_bytes())?;
        return Ok(0);
    }
    let info_query = matches!(nr, CMD_GET_DEV_INFO | CMD_GET_DEV_INFO2 | CMD_GET_PARAMS);
    if !caller.admin && !info_query {
        return Err(LxError::EPERM);
    }
    if nr == CMD_ADD_DEV {
        return add_dev(cmd, caller);
    }
    let dev = find(cmd.dev_id)?;
    match nr {
        CMD_GET_DEV_INFO | CMD_GET_DEV_INFO2 => {
            if (cmd.len as usize) < INFO_SIZE {
                return Err(LxError::EINVAL);
            }
            write_user(cmd.addr, &dev.info())?;
            Ok(0)
        }
        CMD_GET_QUEUE_AFFINITY => {
            if cmd.queue_id >= dev.nr_queues || cmd.len < 8 || !cmd.len.is_multiple_of(8) {
                return Err(LxError::EINVAL);
            }
            // Every CPU, as one queue per CPU would not be here.
            let cpus = (kernel_hal::cpu::cpu_count() as usize).clamp(1, 64);
            let mask: u64 = if cpus == 64 {
                u64::MAX
            } else {
                (1 << cpus) - 1
            };
            let mut out = vec![0u8; cmd.len as usize];
            out[..8].copy_from_slice(&mask.to_le_bytes());
            write_user(cmd.addr, &out)?;
            Ok(0)
        }
        CMD_SET_PARAMS => set_params(&dev, cmd),
        CMD_GET_PARAMS => get_params(&dev, cmd),
        CMD_STOP_DEV => {
            dev.stop();
            Ok(0)
        }
        CMD_DEL_DEV | CMD_DEL_DEV_ASYNC => del_dev(&dev),
        _ => Err(LxError::EOPNOTSUPP),
    }
}

/// `START_DEV`: wait for the server to fetch on every tag, then the disk.
/// `cmd.data` is the server's pid.
pub async fn control_wait(nr: u32, cmd: &CtrlCmd, caller: Caller) -> LxResult<usize> {
    if nr != CMD_START_DEV {
        return control_now(nr, cmd, caller);
    }
    if !caller.admin {
        return Err(LxError::EPERM);
    }
    let dev = find(cmd.dev_id)?;
    let pid = cmd.data as i64;
    if pid <= 0 || pid > i32::MAX as i64 {
        return Err(LxError::EINVAL);
    }
    {
        let st = dev.st.lock();
        if st.state == S_DEV_LIVE {
            return Err(LxError::EEXIST);
        }
        if st
            .params
            .is_none_or(|p| u32_at(&p, 4) & PARAM_TYPE_BASIC == 0)
        {
            return Err(LxError::EINVAL);
        }
    }
    loop {
        let seen = dev.changed.gen();
        if dev.gone() {
            return Err(LxError::ENODEV);
        }
        if dev.all_ready() {
            break;
        }
        dev.changed.changed(seen).await;
    }
    {
        let mut st = dev.st.lock();
        if st.state == S_DEV_LIVE {
            return Err(LxError::EEXIST);
        }
        st.state = S_DEV_LIVE;
        st.pid = pid as i32;
        st.disk = true;
    }
    let block: Arc<dyn BlockScheme> = Arc::new(UblkBlock(dev.clone()));
    let node = BlockDev::new(dev.id as usize, block, bdev_name(dev.id));
    dev_node(&bdev_name(dev.id), Some(Arc::new(node)));
    Ok(0)
}

/// An open of `/dev/ublkcN` made (`File::new`). An `O_PATH` one does not
/// count: it opens nothing, and held past the server it would keep a dead
/// server's device from stopping.
pub fn opened(inode: &dyn INode, path_only: bool) {
    if path_only {
        return;
    }
    if let Some(c) = inode.downcast_ref::<UblkChar>() {
        c.dev.opens.fetch_add(1, Ordering::AcqRel);
    }
}

/// An open of `/dev/ublkcN` closed: the last one is the server gone
/// (`ublk_ch_release`), and the device stops.
pub fn closed(inode: &dyn INode, path_only: bool) {
    if path_only {
        return;
    }
    if let Some(c) = inode.downcast_ref::<UblkChar>() {
        if c.dev.opens.fetch_sub(1, Ordering::AcqRel) == 1 {
            c.dev.stop();
            c.dev.claimed.store(false, Ordering::Release);
        }
    }
}

/// The disk of a device, for its `/dev/ublkbN`.
pub struct UblkBlock(Arc<UblkDev>);

/// Wait for `f` with no executor to wait in: a [`BlockScheme`] call that
/// is not asynchronous (a buffered read of the node, a mount).
fn wait_sync<F: Future>(f: F) -> F::Output {
    struct Flag(AtomicBool);
    impl alloc::task::Wake for Flag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Release);
        }
    }
    let flag = Arc::new(Flag(AtomicBool::new(true)));
    let waker = Waker::from(flag.clone());
    let mut cx = Context::from_waker(&waker);
    let mut f = core::pin::pin!(f);
    let mut away = kernel_hal::thread::SyncWait::new();
    loop {
        if flag.0.swap(false, Ordering::AcqRel) {
            if let Poll::Ready(v) = f.as_mut().poll(&mut cx) {
                return v;
            }
        }
        away.yield_now();
    }
}

impl Scheme for UblkBlock {
    fn name(&self) -> &str {
        "ublk"
    }
}

impl BlockScheme for UblkBlock {
    fn read_block(&self, block_id: usize, buf: &mut [u8]) -> DeviceResult {
        wait_sync(self.0.read(block_id, buf))
    }
    fn write_block(&self, block_id: usize, buf: &[u8]) -> DeviceResult {
        wait_sync(self.0.write(block_id, buf))
    }
    fn flush(&self) -> DeviceResult {
        wait_sync(self.0.flush())
    }
    fn block_count(&self) -> usize {
        self.0.geometry().0 as usize
    }
    fn logical_block_size(&self) -> usize {
        self.0.geometry().1
    }
    fn read_block_async<'a>(
        &'a self,
        block_id: usize,
        buf: &'a mut [u8],
    ) -> Option<BlockReadFuture<'a>> {
        Some(Box::pin(self.0.read(block_id, buf)))
    }
    fn write_block_async<'a>(
        &'a self,
        block_id: usize,
        buf: &'a [u8],
    ) -> Option<BlockReadFuture<'a>> {
        Some(Box::pin(self.0.write(block_id, buf)))
    }
    fn flush_async(&self) -> Option<BlockReadFuture<'_>> {
        Some(Box::pin(self.0.flush()))
    }
    fn max_transfer(&self) -> Option<usize> {
        Some(self.0.max_request())
    }
}

fn char_metadata(inode: usize, rdev: usize) -> Metadata {
    Metadata {
        dev: 1,
        inode,
        size: 0,
        blk_size: 0,
        blocks: 0,
        atime: Timespec { sec: 0, nsec: 0 },
        mtime: Timespec { sec: 0, nsec: 0 },
        ctime: Timespec { sec: 0, nsec: 0 },
        type_: FileType::CharDevice,
        mode: 0o600,
        nlinks: 1,
        uid: 0,
        gid: 0,
        rdev,
    }
}

/// `/dev/ublk-control`.
pub struct UblkControl {
    inode_id: usize,
}

impl UblkControl {
    pub fn new() -> Self {
        Self {
            inode_id: DevFS::new_inode_id(),
        }
    }
}

impl Default for UblkControl {
    fn default() -> Self {
        Self::new()
    }
}

/// `/dev/ublkcN`: the server's end of a device.
pub struct UblkChar {
    dev: Arc<UblkDev>,
    inode_id: usize,
}

impl UblkChar {
    fn new(dev: Arc<UblkDev>) -> Self {
        Self {
            dev,
            inode_id: DevFS::new_inode_id(),
        }
    }

    pub fn device(&self) -> &Arc<UblkDev> {
        &self.dev
    }

    /// An open of the node (`ublk_ch_open`): one at a time, `EBUSY` for a
    /// second. A second opener would share the server's tags, and, still
    /// holding the node when the server died, keep the device from
    /// stopping: every request to its disk would wait for good.
    pub fn claim(&self) -> LxResult {
        self.dev
            .claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ())
            .map_err(|_| LxError::EBUSY)
    }

    /// The descriptor table of the queue at `offset` (`ublk_ch_mmap`): only
    /// a whole table, mapped from its start.
    pub fn get_vmo(&self, offset: usize, len: usize) -> LxResult<Arc<VmObject>> {
        let stride = MAX_QUEUE_DEPTH * IOD_SIZE;
        if !offset.is_multiple_of(stride) {
            return Err(LxError::EINVAL);
        }
        let q = self
            .dev
            .queues
            .get(offset / stride)
            .ok_or(LxError::EINVAL)?;
        let table = (self.dev.depth as usize * IOD_SIZE).div_ceil(4096) * 4096;
        if len > table {
            return Err(LxError::EINVAL);
        }
        Ok(q.iods.clone())
    }
}

macro_rules! char_inode {
    ($t:ty, $rdev:expr) => {
        impl INode for $t {
            fn read_at(&self, _offset: usize, _buf: &mut [u8]) -> Result<usize> {
                Err(FsError::InvalidParam)
            }
            fn write_at(&self, _offset: usize, _buf: &[u8]) -> Result<usize> {
                Err(FsError::InvalidParam)
            }
            fn poll(&self) -> Result<PollStatus> {
                Ok(PollStatus {
                    read: false,
                    write: false,
                    error: false,
                    hangup: false,
                })
            }
            fn metadata(&self) -> Result<Metadata> {
                #[allow(clippy::redundant_closure_call)]
                Ok(char_metadata(self.inode_id, ($rdev)(self)))
            }
            fn as_any_ref(&self) -> &dyn core::any::Any {
                self
            }
        }
    };
}

char_inode!(UblkControl, |_: &UblkControl| make_rdev(
    MISC_MAJOR,
    CONTROL_MINOR
));
char_inode!(UblkChar, |c: &UblkChar| make_rdev(
    UBLKC_MAJOR,
    c.dev.id as usize
));

/// `/dev/ublk-control`, as a kernel with ublk built in has it.
pub fn init_nodes(root: &rcore_fs_devfs::DevINode) {
    match root.add("ublk-control", Arc::new(UblkControl::new())) {
        Ok(()) | Err(FsError::EntryExist) => {}
        Err(e) => warn!("[ublk] /dev/ublk-control: {:?}", e),
    }
}
