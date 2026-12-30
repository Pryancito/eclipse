//! `fsnotify()` for fanotify: one thing that happened, the marks it meets,
//! and the event each group that cares queues (`send_to_group`,
//! `fanotify_handle_event`, `fanotify_alloc_event`).

use super::event::{Body, Event, Pid};
use super::marks::{self, Entry, IterType, MarkState, ObjKey};
use super::*;
use crate::fs::inotify::WatchKey;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

/// The object an event is about.
#[derive(Clone, Copy)]
pub struct Obj<'a> {
    pub key: WatchKey,
    pub is_dir: bool,
    /// A regular file or a directory: what a group that reports open
    /// files takes events of.
    pub reg_or_dir: bool,
    /// The open file or path it was reached by, for an event that can be
    /// reported with a file (and filtered by mount).
    pub target: Option<&'a Target>,
}

impl<'a> Obj<'a> {
    /// `inode`, known as `key`, maybe reached by `target`.
    pub fn of(inode: &dyn rcore_fs::vfs::INode, key: WatchKey, target: Option<&'a Target>) -> Self {
        let ty = inode.metadata().map(|m| m.type_).ok();
        Obj {
            key,
            is_dir: ty == Some(rcore_fs::vfs::FileType::Dir),
            reg_or_dir: matches!(
                ty,
                Some(rcore_fs::vfs::FileType::Dir) | Some(rcore_fs::vfs::FileType::File)
            ),
            target,
        }
    }
}

/// What happened, in the shape `fsnotify` is called with.
pub enum Source<'a> {
    /// An event on `obj` its directory may hear of (`fsnotify_parent`):
    /// what a file or a path is used for.
    Child {
        obj: Obj<'a>,
        parent: Option<WatchKey>,
        name: &'a str,
        mask: u32,
    },
    /// An event on the inode alone (`fsnotify_inode`).
    Inode { obj: Obj<'a>, mask: u32 },
    /// A directory entry changed (`fsnotify_name`): `child` is named
    /// `name` in `dir`. A rename also names where it went.
    Dirent {
        dir: WatchKey,
        name: &'a str,
        child: Obj<'a>,
        mask: u32,
        moved: Option<(WatchKey, &'a str)>,
    },
}

/// The pieces of one `fsnotify()` call once the parent has been decided.
struct Call<'a> {
    mask: u32,
    /// The data's inode (the object).
    data: Obj<'a>,
    /// `dir` and `file_name`.
    dir: Option<WatchKey>,
    name: Option<&'a str>,
    /// The inode marks are looked up on (`inode`, which is `dir` for a
    /// directory entry event), and the second one (`inode2`).
    inode: WatchKey,
    inode2: Option<(WatchKey, IterType)>,
    /// For `FAN_RENAME`: the new directory and name.
    moved: Option<(WatchKey, &'a str)>,
}

/// `FS_EVENTS_POSS_TO_PARENT` of a connector mask that asks for its
/// children's events (`fsnotify_parent_needed_mask`).
fn parent_needed_mask(mask: u32) -> u32 {
    if mask & FAN_EVENT_ON_CHILD == 0 {
        return 0;
    }
    mask & FS_EVENTS_POSS_ON_CHILD
}

/// `fsnotify_inode_watches_children`.
fn watches_children(mask: u32) -> u32 {
    if mask & FAN_EVENT_ON_CHILD == 0 {
        return 0;
    }
    mask & FS_EVENTS_POSS_ON_CHILD
}

/// `fsnotify_parent` and `__fsnotify_parent`: whether `obj`'s event goes
/// with its directory and name, and whether the directory's marks take
/// part.
fn decide<'a>(src: &Source<'a>) -> Call<'a> {
    match *src {
        Source::Inode { obj, mask } => Call {
            mask: mask | if obj.is_dir { FAN_ONDIR } else { 0 },
            data: obj,
            dir: None,
            name: None,
            inode: obj.key,
            inode2: None,
            moved: None,
        },
        Source::Dirent {
            dir,
            name,
            child,
            mask,
            moved,
        } => Call {
            mask: mask | if child.is_dir { FAN_ONDIR } else { 0 },
            data: child,
            dir: Some(dir),
            name: Some(name),
            inode: dir,
            inode2: if mask & FAN_RENAME != 0 {
                moved.map(|(d, _)| (d, IterType::Inode2))
            } else {
                None
            },
            moved,
        },
        Source::Child {
            obj,
            parent,
            name,
            mut mask,
        } => {
            let none = Call {
                mask: mask | if obj.is_dir { FAN_ONDIR } else { 0 },
                data: obj,
                dir: None,
                name: None,
                inode: obj.key,
                inode2: None,
                moved: None,
            };
            let Some(parent) = parent.filter(|p| *p != obj.key) else {
                return none;
            };
            let p_mask = watches_children(marks::conn_mask(ObjKey::Inode(parent)));
            let parent_watched = p_mask != 0;
            if obj.is_dir {
                mask |= FAN_ONDIR;
                if !parent_watched {
                    return none;
                }
            }
            let mnt_mask = obj
                .target
                .map_or(0, |t| marks::conn_mask(ObjKey::Mount(t.mount)));
            let needed = !obj.is_dir
                && mask
                    & (parent_needed_mask(marks::conn_mask(ObjKey::Inode(obj.key)))
                        | parent_needed_mask(marks::conn_mask(ObjKey::Sb(obj.key.0)))
                        | parent_needed_mask(mnt_mask))
                    != 0;
            if !parent_watched && !needed {
                return none;
            }
            let interested = mask & p_mask & ALL_FSNOTIFY_EVENTS != 0;
            if interested {
                mask |= FAN_EVENT_ON_CHILD;
            }
            Call {
                mask,
                data: obj,
                dir: Some(parent),
                name: Some(name),
                inode: obj.key,
                inode2: interested.then_some((parent, IterType::Parent)),
                moved: None,
            }
        }
    }
}

/// One group's marks in one event, with how each took part.
struct GroupMarks {
    group: Arc<Fanotify>,
    marks: Vec<(IterType, Entry)>,
}

fn collect(call: &Call<'_>) -> Vec<GroupMarks> {
    let mut found: Vec<(IterType, Entry)> = Vec::new();
    for e in marks::on(ObjKey::Sb(call.data.key.0)) {
        found.push((IterType::Sb, e));
    }
    if let Some(t) = call.data.target {
        for e in marks::on(ObjKey::Mount(t.mount)) {
            found.push((IterType::Mount, e));
        }
    }
    for e in marks::on(ObjKey::Inode(call.inode)) {
        found.push((IterType::Inode, e));
    }
    if let Some((k, ty)) = call.inode2 {
        for e in marks::on(ObjKey::Inode(k)) {
            found.push((ty, e));
        }
    }
    let mut groups: Vec<GroupMarks> = Vec::new();
    for (ty, e) in found {
        let Some(g) = e.group.upgrade() else { continue };
        match groups.iter_mut().find(|gm| gm.group.id() == g.id()) {
            Some(gm) => gm.marks.push((ty, e)),
            None => groups.push(GroupMarks {
                group: g,
                marks: alloc::vec![(ty, e)],
            }),
        }
    }
    // `fsnotify_compare_groups`: the higher priority first.
    groups.sort_by(|a, b| {
        b.group
            .priority
            .cmp(&a.group.priority)
            .then(a.group.id().cmp(&b.group.id()))
    });
    groups
}

/// `send_to_group` and `fanotify_group_event_mask`: the mask `gm`'s group
/// reports `call` with, and which kinds of marks matched.
fn group_mask(gm: &GroupMarks, call: &Call<'_>) -> (u32, u32) {
    let mask = call.mask;
    let is_dir = mask & FAN_ONDIR != 0;
    if mask & FAN_MODIFY != 0 {
        for (_, e) in &gm.marks {
            let mut st = e.mark.state.lock();
            if st.flags & marks::SURV_MODIFY == 0 {
                st.ignore = 0;
            }
        }
    }
    let states: Vec<(IterType, MarkState)> = gm
        .marks
        .iter()
        .map(|(t, e)| (*t, *e.mark.state.lock()))
        .collect();
    // `send_to_group`
    let mut marks_mask = 0;
    let mut marks_ignore = 0;
    for (t, st) in &states {
        marks_mask |= st.mask;
        marks_ignore |= st.effective_ignore(is_dir, *t);
    }
    if mask & ALL_FSNOTIFY_EVENTS & marks_mask & !marks_ignore == 0 {
        return (0, 0);
    }
    // `fanotify_group_event_mask`
    let g = &gm.group;
    let fid_mode = g.fid_mode();
    if g.has(FAN_REPORT_MNT) {
        return (0, 0);
    } else if fid_mode == 0 {
        match call.data.target {
            Some(_) if call.data.reg_or_dir => {}
            _ => return (0, 0),
        }
    } else if fid_mode & FAN_REPORT_FID == 0 && call.dir.is_none() && !is_dir {
        return (0, 0);
    }
    let mut marks_mask = 0;
    let mut marks_ignore = 0;
    let mut matched = 0;
    for (t, st) in &states {
        marks_ignore |= st.effective_ignore(is_dir, *t);
        if !marks::mask_applicable(st.mask, is_dir, *t) {
            continue;
        }
        marks_mask |= st.mask;
        matched |= 1 << (*t as u32);
    }
    let test = mask & marks_mask & !marks_ignore;
    let mut user = FANOTIFY_OUTGOING_EVENTS | FANOTIFY_EVENT_FLAGS;
    if fid_mode != 0 {
        if test & !FANOTIFY_EVENT_FLAGS == 0 {
            return (0, 0);
        }
    } else {
        user &= !FANOTIFY_EVENT_FLAGS;
    }
    (test & user, matched)
}

/// The current thread, as an event names it.
fn current_pid(tid: bool) -> Option<Pid> {
    let thread = kernel_hal::thread::get_current_thread()?
        .downcast::<zircon_object::task::Thread>()
        .ok()?;
    let proc = thread.proc().clone();
    let koid = if tid { thread.id() } else { proc.id() };
    Some(Pid {
        koid,
        proc: Arc::downgrade(&proc),
    })
}

/// `fanotify_alloc_event`: the event `g` queues for `call`, reported as
/// `mask`, matched by mark kinds `matched`.
fn make_event(g: &Fanotify, call: &Call<'_>, mask: u32, matched: u32) -> Option<Event> {
    let fid_mode = g.fid_mode();
    let ondir = mask & FAN_ONDIR != 0;
    let dirent = mask & FANOTIFY_DIRENT_EVENTS != 0;
    let data = call.data.key;
    // `fanotify_fid_inode` and `fanotify_dfid_inode`
    let mut id = if dirent && fid_mode & FAN_REPORT_TARGET_FID == 0 {
        call.dir
    } else {
        Some(data)
    };
    let mut dirid = if dirent {
        call.dir
    } else if call.data.is_dir {
        Some(data)
    } else {
        call.dir
    };
    let mut name: Option<&str> = call.name;
    let mut child = None;
    let mut name_event = false;
    let mut moved = None;
    if fid_mode & FAN_REPORT_DIR_FID != 0 && dirid.is_some() {
        // `fanotify_report_child_fid`
        let report_child = if dirent {
            fid_mode & FAN_REPORT_TARGET_FID != 0
        } else {
            fid_mode & FAN_REPORT_FID != 0 && !ondir
        };
        if report_child && id != dirid {
            child = id;
        }
        id = dirid;
        if fid_mode & FAN_REPORT_NAME == 0 {
            name_event = child.is_some();
            name = None;
        } else if dirent || !ondir {
            name_event = true;
        }
        if mask & FAN_RENAME != 0 {
            let sb = matched & (1 << IterType::Sb as u32) != 0;
            let report_old = sb || matched & (1 << IterType::Inode as u32) != 0;
            let report_new = sb || matched & (1 << IterType::Inode2 as u32) != 0;
            if !report_old {
                dirid = None;
                name = None;
            }
            if report_new {
                moved = call.moved;
            }
        }
    }
    let pid = current_pid(g.has(FAN_REPORT_TID));
    let fsid = fsid_of(data.0);
    let body = if mask & FANOTIFY_PERM_EVENTS != 0 {
        let target = call.data.target?.clone();
        Body::Perm(super::perm::Perm::new(target, None))
    } else if name_event && (name.is_some() || moved.is_some() || child.is_some()) {
        Body::Name {
            fsid,
            dir: dirid.map(handle_of),
            name: name.filter(|n| !n.is_empty()).map(String::from),
            dir2: moved.map(|(d, _)| handle_of(d)),
            name2: moved.map(|(_, n)| String::from(n)),
            child: child.map(handle_of),
        }
    } else if fid_mode != 0 {
        Body::Fid {
            fsid,
            obj: id.map(handle_of),
        }
    } else {
        let t = call.data.target?;
        Body::Path(t.clone())
    };
    Some(Event::new(mask, pid, body))
}

/// `fsnotify()` of an event that asks no permission.
pub fn fsnotify(src: Source<'_>) {
    if !marks::active() {
        return;
    }
    let call = decide(&src);
    if call.mask & FANOTIFY_PERM_EVENTS != 0 {
        return;
    }
    for gm in collect(&call) {
        let (mask, matched) = group_mask(&gm, &call);
        if mask == 0 {
            continue;
        }
        if let Some(ev) = make_event(&gm.group, &call, mask, matched) {
            gm.group.insert(ev);
        }
    }
}

/// `fsnotify()` of a permission event: each group that cares in turn,
/// until one says no. What the access answers.
pub async fn fsnotify_perm(src: Source<'_>) -> LxResult<()> {
    if !marks::perm_active() {
        return Ok(());
    }
    let call = decide(&src);
    // Held weakly while each answer is waited for: a listener that closes
    // its descriptor releases its group, and that answers the wait.
    #[allow(clippy::type_complexity)]
    let list: Vec<(alloc::sync::Weak<Fanotify>, Vec<(IterType, Entry)>)> = collect(&call)
        .into_iter()
        .map(|gm| (Arc::downgrade(&gm.group), gm.marks))
        .collect();
    for (weak, found) in list {
        let Some(group) = weak.upgrade() else {
            continue;
        };
        let gm = GroupMarks {
            group,
            marks: found,
        };
        let (mask, matched) = group_mask(&gm, &call);
        if mask == 0 {
            continue;
        }
        let Some(ev) = make_event(&gm.group, &call, mask, matched) else {
            continue;
        };
        let Some(p) = ev.perm().cloned() else {
            continue;
        };
        if !gm.group.insert(ev) {
            // Dropped for an overflow, or the group is closing: allowed.
            continue;
        }
        drop(gm);
        p.wait(&weak).await?;
    }
    Ok(())
}
