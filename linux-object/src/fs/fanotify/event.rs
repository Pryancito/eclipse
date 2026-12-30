//! What a group queues and how a read hands it out (`struct
//! fanotify_event_metadata` and its info records).

use super::*;
use crate::fs::inotify::WatchKey;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use rcore_fs::vfs::INode;

/// `FAN_EVENT_METADATA_LEN`.
pub const METADATA_LEN: usize = 24;
/// `FANOTIFY_METADATA_VERSION`.
const METADATA_VERSION: u8 = 3;
/// `FANOTIFY_EVENT_ALIGN`.
const ALIGN: usize = 4;

const INFO_TYPE_FID: u8 = 1;
const INFO_TYPE_DFID_NAME: u8 = 2;
const INFO_TYPE_DFID: u8 = 3;
const INFO_TYPE_PIDFD: u8 = 4;
const INFO_TYPE_RANGE: u8 = 6;
const INFO_TYPE_OLD_DFID_NAME: u8 = 10;
const INFO_TYPE_NEW_DFID_NAME: u8 = 12;

/// `FILEID_INVALID`.
const FILEID_INVALID: i32 = 0xff;

/// What this kernel puts in a file handle: the inode number (8 bytes) and
/// the low half of the device (4), as `name_to_handle_at` gives it.
pub const HANDLE_BYTES: usize = 12;
/// `FILEID_INO32_GEN`, the type a handle carries.
pub const HANDLE_TYPE: i32 = 1;

/// `__kernel_fsid_t`.
pub type Fsid = (i32, i32);

/// The `f_fsid` `statfs` gives for a filesystem on device `dev`
/// (`u64_to_fsid(huge_encode_dev(dev))`).
pub fn fsid_of(dev: usize) -> Fsid {
    let d = dev as u64;
    (d as u32 as i32, (d >> 32) as u32 as i32)
}

/// A file handle: its type and bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fh {
    pub ty: i32,
    pub bytes: [u8; HANDLE_BYTES],
}

/// The handle `name_to_handle_at` gives the inode `key`.
pub fn handle_of(key: WatchKey) -> Fh {
    let (dev, ino) = key;
    let mut bytes = [0u8; HANDLE_BYTES];
    bytes[..8].copy_from_slice(&(ino as u64).to_ne_bytes());
    bytes[8..].copy_from_slice(&(dev as u32).to_ne_bytes());
    Fh {
        ty: HANDLE_TYPE,
        bytes,
    }
}

/// An object an event file can be opened on: an inode as some path, on
/// some mount, reached it.
#[derive(Clone)]
pub struct Target {
    pub inode: Arc<dyn INode>,
    pub path: String,
    pub key: WatchKey,
    pub mount: usize,
}

/// Who did it: the process (or thread, with `FAN_REPORT_TID`) by its id,
/// and the process, for a pidfd.
#[derive(Clone)]
pub struct Pid {
    pub koid: u64,
    pub proc: Weak<zircon_object::task::Process>,
}

/// An event's body, `FANOTIFY_EVENT_TYPE_*`.
#[derive(Clone)]
pub enum Body {
    Overflow,
    /// An event reported with an open file.
    Path(Target),
    /// A permission event: an open file, and a wait for its answer.
    Perm(Arc<super::perm::Perm>),
    /// An object's handle alone.
    Fid {
        fsid: Fsid,
        obj: Option<Fh>,
    },
    /// A directory's handle and an entry's name, maybe a second pair
    /// (`FAN_RENAME`), maybe the child's handle.
    Name {
        fsid: Fsid,
        dir: Option<Fh>,
        name: Option<String>,
        dir2: Option<Fh>,
        name2: Option<String>,
        child: Option<Fh>,
    },
}

/// One queued event.
#[derive(Clone)]
pub struct Event {
    pub mask: u32,
    pub pid: Option<Pid>,
    pub body: Body,
    /// What merging compares first (`fanotify_event->hash`).
    pub hash: u64,
}

fn fid_info_len(fh_len: usize, name_len: usize) -> usize {
    // header (4) + fsid (8) + file_handle (8) + handle + name and its NUL
    let mut len = 4 + 8 + 8 + fh_len;
    if name_len > 0 {
        len += name_len + 1;
    }
    len.div_ceil(ALIGN) * ALIGN
}

fn mix(h: u64, v: u64) -> u64 {
    (h ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15).rotate_left(29)
}

fn fh_hash(fh: &Option<Fh>) -> u64 {
    match fh {
        Some(fh) => fh.bytes.iter().fold(fh.ty as u64, |h, b| mix(h, *b as u64)),
        None => 0,
    }
}

impl Event {
    pub fn overflow() -> Self {
        Event {
            mask: FAN_Q_OVERFLOW,
            pid: None,
            body: Body::Overflow,
            hash: 0,
        }
    }

    /// An event of `body`, with its merge hash.
    pub fn new(mask: u32, pid: Option<Pid>, body: Body) -> Self {
        let obj = match &body {
            Body::Overflow | Body::Perm(_) => 0,
            Body::Path(t) => mix(mix(t.key.0 as u64, t.key.1 as u64), t.mount as u64),
            Body::Fid { obj, .. } => fh_hash(obj),
            Body::Name {
                dir, name, child, ..
            } => {
                let n = name
                    .as_ref()
                    .map_or(0, |n| n.bytes().fold(7u64, |h, b| mix(h, b as u64)));
                mix(mix(fh_hash(dir), n), fh_hash(child))
            }
        };
        let p = pid.as_ref().map_or(0, |p| p.koid);
        let hash = mix(obj, p | (mask & FAN_ONDIR != 0) as u64);
        Event {
            mask,
            pid,
            body,
            hash,
        }
    }

    pub fn is_perm(&self) -> bool {
        matches!(self.body, Body::Perm(_))
    }

    pub fn is_overflow(&self) -> bool {
        matches!(self.body, Body::Overflow)
    }

    pub fn perm(&self) -> Option<&Arc<super::perm::Perm>> {
        match &self.body {
            Body::Perm(p) => Some(p),
            _ => None,
        }
    }

    fn path(&self) -> Option<&Target> {
        match &self.body {
            Body::Path(t) => Some(t),
            Body::Perm(p) => Some(&p.target),
            _ => None,
        }
    }

    fn dir_fh(&self) -> Option<(&Fh, Option<&str>)> {
        match &self.body {
            Body::Name {
                dir: Some(d), name, ..
            } => Some((d, name.as_deref())),
            _ => None,
        }
    }

    fn dir2_fh(&self) -> Option<(&Fh, Option<&str>)> {
        match &self.body {
            Body::Name {
                dir2: Some(d),
                name2,
                ..
            } => Some((d, name2.as_deref())),
            _ => None,
        }
    }

    fn object_fh(&self) -> Option<&Fh> {
        match &self.body {
            Body::Fid { obj, .. } => obj.as_ref(),
            Body::Name { child, .. } => child.as_ref(),
            _ => None,
        }
    }

    fn fsid(&self) -> Fsid {
        match &self.body {
            Body::Fid { fsid, .. } | Body::Name { fsid, .. } => *fsid,
            _ => (0, 0),
        }
    }

    fn has_range(&self) -> bool {
        self.perm().is_some_and(|p| p.range.is_some())
    }

    /// `fanotify_event_len`.
    pub fn len(&self, info_mode: u32) -> usize {
        let mut len = METADATA_LEN;
        let mut dot = 0;
        if self.dir_fh().is_some() || self.dir2_fh().is_some() {
            if let Some((_, name)) = self.dir_fh() {
                len += fid_info_len(HANDLE_BYTES, name.map_or(0, str::len));
            }
            if let Some((_, name)) = self.dir2_fh() {
                len += fid_info_len(HANDLE_BYTES, name.map_or(0, str::len));
            }
        } else if info_mode & FAN_REPORT_NAME != 0 && self.mask & FAN_ONDIR != 0 {
            dot = 1;
        }
        if self.object_fh().is_some() {
            len += fid_info_len(HANDLE_BYTES, dot);
        }
        if info_mode & FAN_REPORT_PIDFD != 0 {
            len += 8;
        }
        if self.has_range() {
            len += 24;
        }
        len
    }

    /// `copy_event_to_user`: the event into `out`, its file and pidfd
    /// opened for `reader`.
    pub fn copy_out(
        &self,
        group: &Fanotify,
        out: &mut [u8],
        reader: &dyn Reader,
    ) -> LxResult<usize> {
        let info_mode = group.flags() & FANOTIFY_INFO_MODES;
        let len = self.len(info_mode);
        if len > out.len() {
            return Err(LxError::EINVAL);
        }
        let unpriv = group.has(FANOTIFY_UNPRIV);
        let mut pid = self.pid.as_ref().map_or(0, |p| reader.pid_vnr(p.koid));
        if unpriv && self.pid.as_ref().is_none_or(|p| p.koid != reader.tgid()) {
            pid = 0;
        }
        let fd_error = group.has(FAN_REPORT_FD_ERROR);
        let mut fd: i32 = -(LxError::EBADF as i32);
        let mut opened = None;
        if !unpriv {
            if let Some(t) = self.path() {
                match reader.open_event_file(t, group.event_f_flags()) {
                    Ok(n) => {
                        fd = n;
                        opened = Some(n);
                    }
                    Err(e) => {
                        if !fd_error {
                            return Err(e);
                        }
                        fd = -(e as i32);
                    }
                }
            }
        }
        let meta_fd = if fd_error || fd >= 0 { fd } else { FAN_NOFD };
        let mut pidfd = -(LxError::ESRCH as i32);
        let mut opened_pidfd = None;
        if info_mode & FAN_REPORT_PIDFD != 0 {
            if pid != 0 {
                if let Some(p) = &self.pid {
                    match reader.open_pidfd(p) {
                        Ok(n) => {
                            pidfd = n;
                            opened_pidfd = Some(n);
                        }
                        Err(e) => pidfd = -(e as i32),
                    }
                }
            }
            if !fd_error && pidfd < 0 {
                pidfd = if pidfd == -(LxError::ESRCH as i32) {
                    FAN_NOPIDFD
                } else {
                    FAN_EPIDFD
                };
            }
        }
        out[..len].fill(0);
        out[0..4].copy_from_slice(&(len as u32).to_ne_bytes());
        out[4] = METADATA_VERSION;
        out[5] = 0;
        out[6..8].copy_from_slice(&(METADATA_LEN as u16).to_ne_bytes());
        out[8..16].copy_from_slice(&((self.mask & FANOTIFY_OUTGOING_EVENTS) as u64).to_ne_bytes());
        out[16..20].copy_from_slice(&meta_fd.to_ne_bytes());
        out[20..24].copy_from_slice(&(pid as i32).to_ne_bytes());
        let mut at = METADATA_LEN;
        self.copy_info(info_mode, pidfd, &mut out[at..len], &mut at);
        debug_assert_eq!(at, len);
        let _ = (opened, opened_pidfd);
        if let Some(p) = self.perm() {
            p.set_fd(fd);
        }
        Ok(len)
    }

    fn copy_info(&self, info_mode: u32, pidfd: i32, out: &mut [u8], at: &mut usize) {
        let fid_mode = info_mode & FANOTIFY_FID_BITS;
        let fsid = self.fsid();
        let mut pos = 0;
        let mut info_type = 0;
        if let Some((fh, name)) = self.dir_fh() {
            info_type = if name.is_some_and(|n| !n.is_empty()) {
                INFO_TYPE_DFID_NAME
            } else {
                INFO_TYPE_DFID
            };
            if self.mask & FAN_RENAME != 0 {
                info_type = INFO_TYPE_OLD_DFID_NAME;
            }
            pos += put_fid(
                &mut out[pos..],
                info_type,
                fsid,
                Some(fh),
                name.unwrap_or(""),
            );
        }
        if let Some((fh, name)) = self.dir2_fh() {
            info_type = INFO_TYPE_NEW_DFID_NAME;
            pos += put_fid(
                &mut out[pos..],
                INFO_TYPE_NEW_DFID_NAME,
                fsid,
                Some(fh),
                name.unwrap_or(""),
            );
        }
        if let Some(fh) = self.object_fh() {
            let mut dot = "";
            let ty = if fid_mode == FAN_REPORT_FID || info_type != 0 {
                INFO_TYPE_FID
            } else if fid_mode & FAN_REPORT_NAME != 0 && self.mask & FAN_ONDIR != 0 {
                dot = ".";
                INFO_TYPE_DFID_NAME
            } else if self.mask & FANOTIFY_DIRENT_EVENTS != 0 || self.mask & FAN_ONDIR != 0 {
                INFO_TYPE_DFID
            } else {
                INFO_TYPE_FID
            };
            pos += put_fid(&mut out[pos..], ty, fsid, Some(fh), dot);
        }
        if info_mode & FAN_REPORT_PIDFD != 0 {
            out[pos] = INFO_TYPE_PIDFD;
            out[pos + 2..pos + 4].copy_from_slice(&8u16.to_ne_bytes());
            out[pos + 4..pos + 8].copy_from_slice(&pidfd.to_ne_bytes());
            pos += 8;
        }
        if let Some((offset, count)) = self.perm().and_then(|p| p.range) {
            out[pos] = INFO_TYPE_RANGE;
            out[pos + 2..pos + 4].copy_from_slice(&24u16.to_ne_bytes());
            out[pos + 8..pos + 16].copy_from_slice(&offset.to_ne_bytes());
            out[pos + 16..pos + 24].copy_from_slice(&count.to_ne_bytes());
            pos += 24;
        }
        *at += pos;
    }
}

/// `copy_fid_info_to_user`: one `struct fanotify_event_info_fid`.
fn put_fid(out: &mut [u8], info_type: u8, fsid: Fsid, fh: Option<&Fh>, name: &str) -> usize {
    let fh_len = if fh.is_some() { HANDLE_BYTES } else { 0 };
    let len = fid_info_len(fh_len, name.len());
    out[0] = info_type;
    out[1] = 0;
    out[2..4].copy_from_slice(&(len as u16).to_ne_bytes());
    out[4..8].copy_from_slice(&fsid.0.to_ne_bytes());
    out[8..12].copy_from_slice(&fsid.1.to_ne_bytes());
    out[12..16].copy_from_slice(&(fh_len as u32).to_ne_bytes());
    let ty = fh.map_or(FILEID_INVALID, |f| f.ty);
    out[16..20].copy_from_slice(&ty.to_ne_bytes());
    let mut p = 20;
    if let Some(fh) = fh {
        out[p..p + HANDLE_BYTES].copy_from_slice(&fh.bytes);
        p += HANDLE_BYTES;
    }
    if !name.is_empty() {
        out[p..p + name.len()].copy_from_slice(name.as_bytes());
        p += name.len();
        out[p] = 0;
        p += 1;
    }
    out[p..len].fill(0);
    len
}

/// `fanotify_should_merge`.
fn should_merge(old: &Event, new: &Event) -> bool {
    if old.hash != new.hash {
        return false;
    }
    if old.pid.as_ref().map(|p| p.koid) != new.pid.as_ref().map(|p| p.koid) {
        return false;
    }
    if (old.mask & FAN_ONDIR) != (new.mask & FAN_ONDIR) {
        return false;
    }
    if (old.mask & FAN_RENAME) != (new.mask & FAN_RENAME) {
        return false;
    }
    match (&old.body, &new.body) {
        (Body::Path(a), Body::Path(b)) => a.key == b.key && a.mount == b.mount,
        (
            Body::Fid {
                fsid: fa, obj: oa, ..
            },
            Body::Fid {
                fsid: fb, obj: ob, ..
            },
        ) => oa.is_some() && fa == fb && oa == ob,
        (
            Body::Name {
                fsid: fa,
                dir: da,
                name: na,
                dir2: d2a,
                name2: n2a,
                child: ca,
            },
            Body::Name {
                fsid: fb,
                dir: db,
                name: nb,
                dir2: d2b,
                name2: n2b,
                child: cb,
            },
        ) => {
            da.is_some() && fa == fb && da == db && na == nb && d2a == d2b && n2a == n2b && ca == cb
        }
        _ => false,
    }
}

/// How many queued events of one hash bucket a new event is compared
/// with (`FANOTIFY_MAX_MERGE_EVENTS`).
const MAX_MERGE_EVENTS: usize = 128;
/// `FANOTIFY_HTABLE_SIZE`.
const BUCKETS: u64 = 128;

/// `fanotify_merge`: folds `new` into a queued event of the same object,
/// process and kind.
pub fn merge(queue: &mut VecDeque<Event>, new: &Event) -> bool {
    let bucket = new.hash % BUCKETS;
    let mut seen = 0;
    for old in queue.iter_mut().rev() {
        if old.is_perm() || old.is_overflow() || old.hash % BUCKETS != bucket {
            continue;
        }
        seen += 1;
        if seen > MAX_MERGE_EVENTS {
            break;
        }
        if should_merge(old, new) {
            old.mask |= new.mask;
            return true;
        }
    }
    false
}
