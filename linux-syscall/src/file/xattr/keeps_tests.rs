//! An attribute call asks the filesystem whether it keeps attributes with
//! `keeps_xattrs`, not by listing them. On btrfs a list reads every
//! attribute's item: generic/449 sets them one by one into the thousands,
//! and each `setxattr` paid for a list of all the ones before it.
//!
//! Fixed pids live in 48_13x here.

use super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use core::sync::atomic::{AtomicUsize, Ordering};
use linux_object::fs::vfs::{
    FileSystem, FileType, Metadata, Result as FsResult, XattrCall, XattrOut,
};
use linux_object::process::LinuxProcess;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::ROOT_JOB;

/// A tmpfs file that counts the lists it is asked for, and says whether it
/// keeps attributes itself or leaves that to the default.
struct Counting {
    file: Arc<dyn INode>,
    lists: AtomicUsize,
    says_so: bool,
}

impl INode for Counting {
    fn read_at(&self, offset: usize, buf: &mut [u8]) -> FsResult<usize> {
        self.file.read_at(offset, buf)
    }
    fn write_at(&self, offset: usize, buf: &[u8]) -> FsResult<usize> {
        self.file.write_at(offset, buf)
    }
    fn poll(&self) -> FsResult<linux_object::fs::vfs::PollStatus> {
        self.file.poll()
    }
    fn metadata(&self) -> FsResult<Metadata> {
        self.file.metadata()
    }
    fn fs(&self) -> Arc<dyn FileSystem> {
        self.file.fs()
    }
    fn as_any_ref(&self) -> &dyn core::any::Any {
        self
    }
    fn xattr(&self, call: XattrCall<'_>) -> Option<FsResult<XattrOut>> {
        if matches!(call, XattrCall::List) {
            self.lists.fetch_add(1, Ordering::SeqCst);
        }
        self.file.xattr(call)
    }
    fn keeps_xattrs(&self) -> bool {
        if self.says_so {
            true
        } else {
            self.xattr(XattrCall::List).is_some()
        }
    }
}

fn counting(says_so: bool) -> Arc<Counting> {
    let root = RamFS::new().root_inode();
    let file = root.create("f", FileType::File, 0o644).unwrap();
    Arc::new(Counting {
        file,
        lists: AtomicUsize::new(0),
        says_so,
    })
}

fn set_get_remove(pid: KoID, node: Arc<Counting>) {
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        pid,
        "xattr-keeps",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let inode: Arc<dyn INode> = node.clone();
            for i in 0..20 {
                let name = alloc::format!("user.a{i}");
                let set = XattrRequest::Set {
                    name: &name,
                    value: b"v",
                    flags: 0,
                };
                assert_eq!(sys.stored_xattr(&inode, "/f", set, 0, 0), Ok(0));
            }
            let mut out = [0u8; 8];
            let at = out.as_mut_ptr() as usize;
            assert_eq!(
                sys.stored_xattr(&inode, "/f", XattrRequest::Get("user.a3"), at, out.len()),
                Ok(1)
            );
            assert_eq!(&out[..1], b"v");
            assert_eq!(
                sys.stored_xattr(&inode, "/f", XattrRequest::Remove("user.a3"), 0, 0),
                Ok(0)
            );
        })
    });
}

#[test]
fn setting_getting_and_removing_attributes_lists_none_of_them() {
    let node = counting(true);
    set_get_remove(48_130, node.clone());
    assert_eq!(
        node.lists.load(Ordering::SeqCst),
        0,
        "an attribute call listed the file's attributes"
    );
}

/// The default answers the same question by listing, once a call: what a
/// filesystem that says nothing gets.
#[test]
fn a_filesystem_that_says_nothing_is_asked_by_a_list() {
    let node = counting(false);
    set_get_remove(48_131, node.clone());
    assert_eq!(node.lists.load(Ordering::SeqCst), 22);
}

/// A list still lists, and only once.
#[test]
fn a_list_is_one_list() {
    let node = counting(true);
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        48_132,
        "xattr-list",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    let inode: Arc<dyn INode> = node.clone();
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let set = XattrRequest::Set {
                name: "user.one",
                value: b"1",
                flags: 0,
            };
            assert_eq!(sys.stored_xattr(&inode, "/f", set, 0, 0), Ok(0));
            let mut out = [0u8; 32];
            let at = out.as_mut_ptr() as usize;
            let n = sys
                .stored_xattr(&inode, "/f", XattrRequest::List, at, out.len())
                .unwrap();
            assert_eq!(&out[..n], b"user.one\0");
        })
    });
    assert_eq!(node.lists.load(Ordering::SeqCst), 1);
}

/// A `listxattr` on a filesystem that does not say whether it keeps
/// attributes (the default asks for a list) still makes one list: that
/// list is the answer, and is not asked for twice.
#[test]
fn a_list_on_a_filesystem_that_says_nothing_is_one_list() {
    let node = counting(false);
    let proc = Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        48_133,
        "xattr-list-default",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap();
    let inode: Arc<dyn INode> = node.clone();
    on_a_thread(&proc, move |sys| {
        Box::pin(async move {
            let mut out = [0u8; 32];
            let at = out.as_mut_ptr() as usize;
            sys.stored_xattr(&inode, "/f", XattrRequest::List, at, out.len())
                .unwrap();
        })
    });
    assert_eq!(node.lists.load(Ordering::SeqCst), 1);
}
