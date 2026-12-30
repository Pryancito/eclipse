//! fanotify's groups, marks and events without a process: what
//! `fanotify_init` and `fanotify_mark` refuse, and what one `fsnotify()`
//! queues for a group with a mark.

use super::*;
use crate::process::UserNamespace;
use core::convert::TryInto;

fn caller(admin: bool) -> Caller {
    Caller {
        sys_admin: admin,
        audit_write: admin,
        owner: Owner {
            userns: 0,
            euid: if admin { 0 } else { 1000 },
        },
        userns_chain: alloc::vec![0],
        user_ns: UserNamespace::initial(),
    }
}

/// A reader that opens nothing: FID groups do not need one.
struct NoReader;

impl Reader for NoReader {
    fn open_event_file(&self, _: &Target, _: OpenFlags) -> LxResult<i32> {
        Err(LxError::EMFILE)
    }
    fn open_pidfd(&self, _: &event::Pid) -> LxResult<i32> {
        Err(LxError::ESRCH)
    }
    fn close(&self, _: i32) {}
    fn pid_vnr(&self, koid: u64) -> u32 {
        koid as u32
    }
    fn tgid(&self) -> u64 {
        0
    }
}

fn target(key: crate::fs::inotify::WatchKey, is_dir: bool) -> MarkTarget {
    MarkTarget {
        key,
        is_dir,
        is_reg: !is_dir,
        dev: key.0,
        mount: 1,
        fsid: fsid_of(key.0),
        root_fsid: fsid_of(key.0),
        handles: true,
        nouser: false,
        no_perm: false,
        hsm: false,
        open_for_write: false,
        admin_in_fs_ns: true,
    }
}

fn obj(key: crate::fs::inotify::WatchKey, is_dir: bool) -> Obj<'static> {
    Obj {
        key,
        is_dir,
        reg_or_dir: true,
        target: None,
    }
}

fn read_all(g: &Fanotify) -> alloc::vec::Vec<u8> {
    let mut buf = alloc::vec![0u8; 4096];
    let n = async_std::task::block_on(g.read_events(&mut buf, &NoReader)).unwrap();
    buf.truncate(n);
    buf
}

#[test]
fn init_refuses_what_linux_refuses() {
    // No privilege: only a FID group, and none of the admin flags.
    assert_eq!(
        Fanotify::new(FAN_CLASS_NOTIF, 0, &caller(false)).err(),
        Some(LxError::EPERM)
    );
    assert!(Fanotify::new(FAN_CLASS_NOTIF | FAN_REPORT_FID, 0, &caller(false)).is_ok());
    // A name without its directory's handle.
    assert_eq!(
        check_init(FAN_REPORT_NAME, 0, &caller(true)).err(),
        Some(LxError::EINVAL)
    );
    // FID reporting is for notification groups only.
    assert_eq!(
        check_init(FAN_CLASS_CONTENT | FAN_REPORT_FID, 0, &caller(true)).err(),
        Some(LxError::EINVAL)
    );
    // O_RDWR|O_WRONLY is no access mode.
    assert_eq!(check_init(0, 3, &caller(true)).err(), Some(LxError::EINVAL));
}

#[test]
fn mark_arguments_are_checked_before_the_descriptor() {
    // Bits above 32.
    assert_eq!(
        marks::check_args(FAN_MARK_ADD, 1 << 40).err(),
        Some(LxError::EINVAL)
    );
    // No mask to add.
    assert_eq!(
        marks::check_args(FAN_MARK_ADD, 0).err(),
        Some(LxError::EINVAL)
    );
    // Both ignore flags.
    assert_eq!(
        marks::check_args(
            FAN_MARK_ADD | FAN_MARK_IGNORE | FAN_MARK_IGNORED_MASK,
            FAN_OPEN as u64
        )
        .err(),
        Some(LxError::EINVAL)
    );
    // The old ignore flag drops the event flags.
    let (mask, umask) = marks::check_args(
        FAN_MARK_ADD | FAN_MARK_IGNORED_MASK,
        (FAN_OPEN | FAN_ONDIR) as u64,
    )
    .unwrap();
    assert_eq!(mask, FAN_OPEN);
    assert_eq!(umask, FANOTIFY_EVENT_FLAGS);
}

#[test]
fn a_fid_group_hears_of_its_inode_and_merges_repeats() {
    let g = Fanotify::new(FAN_CLASS_NOTIF | FAN_REPORT_FID, 0, &caller(true)).unwrap();
    let key = (0xfa_0001, 77);
    g.apply_mark(
        FAN_MARK_ADD,
        FAN_ATTRIB | FAN_MODIFY,
        0,
        &target(key, false),
    )
    .unwrap();
    assert!(marks::active());
    fsnotify(Source::Inode {
        obj: obj(key, false),
        mask: FAN_ATTRIB,
    });
    fsnotify(Source::Inode {
        obj: obj(key, false),
        mask: FAN_ATTRIB,
    });
    // An event nobody asked for.
    fsnotify(Source::Inode {
        obj: obj(key, false),
        mask: FAN_ACCESS,
    });
    let buf = read_all(&g);
    let len = u32::from_ne_bytes(buf[0..4].try_into().unwrap()) as usize;
    assert_eq!(buf.len(), len, "the two ATTRIBs are one event");
    let mask = u64::from_ne_bytes(buf[8..16].try_into().unwrap());
    assert_eq!(mask, FAN_ATTRIB as u64);
    let fd = i32::from_ne_bytes(buf[16..20].try_into().unwrap());
    assert_eq!(fd, FAN_NOFD);
    // The FID record: type, the fsid, then the handle `handle_of` makes.
    assert_eq!(buf[24], 1);
    let fh = handle_of(key);
    let at = 24 + 4 + 8;
    assert_eq!(
        u32::from_ne_bytes(buf[at..at + 4].try_into().unwrap()) as usize,
        HANDLE_BYTES
    );
    assert_eq!(&buf[at + 8..at + 8 + HANDLE_BYTES], &fh.bytes[..]);
    // Removing the mask leaves nothing to report.
    g.apply_mark(
        FAN_MARK_REMOVE,
        FAN_ATTRIB | FAN_MODIFY,
        0,
        &target(key, false),
    )
    .unwrap();
    fsnotify(Source::Inode {
        obj: obj(key, false),
        mask: FAN_ATTRIB,
    });
    assert_eq!(g.inner.lock().queue.len(), 0);
    // Removing it again is ENOENT.
    assert_eq!(
        g.apply_mark(FAN_MARK_REMOVE, FAN_ATTRIB, 0, &target(key, false))
            .err(),
        Some(LxError::ENOENT)
    );
}

#[test]
fn a_directory_mark_hears_its_children_only_when_asked() {
    let g = Fanotify::new(FAN_CLASS_NOTIF | FAN_REPORT_DFID_NAME, 0, &caller(true)).unwrap();
    let dir = (0xfa_0002, 2);
    let child = (0xfa_0002, 3);
    g.apply_mark(FAN_MARK_ADD, FAN_CREATE, 0, &target(dir, true))
        .unwrap();
    fsnotify(Source::Dirent {
        dir,
        name: "new",
        child: obj(child, false),
        mask: FAN_CREATE,
        moved: None,
    });
    // A child's own event, which this mark did not ask to hear.
    fsnotify(Source::Child {
        obj: obj(child, false),
        parent: Some(dir),
        name: "new",
        mask: FAN_MODIFY,
    });
    let buf = read_all(&g);
    let len = u32::from_ne_bytes(buf[0..4].try_into().unwrap()) as usize;
    assert_eq!(buf.len(), len);
    assert_eq!(
        u64::from_ne_bytes(buf[8..16].try_into().unwrap()),
        FAN_CREATE as u64
    );
    // DFID_NAME record, ending in the name.
    assert_eq!(buf[24], 2);
    assert!(buf.windows(4).any(|w| w == b"new\0"));
}

#[test]
fn a_full_queue_reports_one_overflow() {
    let g = Fanotify::new(FAN_CLASS_NOTIF | FAN_REPORT_FID, 0, &caller(true)).unwrap();
    let max = g.max_events;
    for i in 0..max + 5 {
        let ev = event::Event::new(
            FAN_MODIFY,
            None,
            event::Body::Fid {
                fsid: (1, 0),
                obj: Some(handle_of((1, i))),
            },
        );
        g.insert(ev);
    }
    let inner = g.inner.lock();
    assert_eq!(inner.queue.len(), max + 1);
    assert!(inner.queue.back().unwrap().is_overflow());
}

#[test]
fn a_rename_seen_only_at_its_new_name_fits_its_length() {
    // A directory moved into a watched one from an unwatched one: only
    // the new parent and name are reported, and the object's own record
    // is a plain FID (no "." name), as `copy_info_records` writes it.
    let flags = FAN_CLASS_NOTIF | FAN_REPORT_DFID_NAME | FAN_REPORT_FID;
    let g = Fanotify::new(flags, 0, &caller(true)).unwrap();
    let ev = event::Event::new(
        FAN_RENAME | FAN_ONDIR,
        None,
        event::Body::Name {
            fsid: (1, 0),
            dir: None,
            name: None,
            dir2: Some(handle_of((1, 2))),
            name2: Some(String::from("test_dir2")),
            child: Some(handle_of((1, 3))),
        },
    );
    let want = ev.len(flags & FANOTIFY_INFO_MODES);
    let mut out = alloc::vec![0u8; 512];
    let n = ev.copy_out(&g, &mut out, &NoReader).unwrap();
    assert_eq!(n, want);
    assert_eq!(out[24], 12, "NEW_DFID_NAME first");
}
