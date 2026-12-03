//! The edges an `O_ASYNC` owner is signalled on: a terminal has one here
//! although it offers none to `epoll`, and a file with none stays without.

use super::*;
use crate::fs::OpenFlags;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::task::Wake;
use core::sync::atomic::{AtomicUsize, Ordering};
use rcore_fs::vfs::INode;

struct Counter(AtomicUsize);

impl Wake for Counter {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

fn a_counter() -> (Arc<Counter>, Waker) {
    let counter = Arc::new(Counter(AtomicUsize::new(0)));
    (counter.clone(), Waker::from(counter))
}

/// A pty pair, both ends as the `File`s a process holds, and the master's
/// inode to write with. The master is kept alive by the returned `File`.
fn a_pty() -> (Arc<dyn FileLike>, Arc<dyn FileLike>, Arc<dyn INode>) {
    use crate::fs::pty::{alloc_ptmx, open_pts, PtyMaster};
    let master = alloc_ptmx(0);
    let id = master
        .downcast_ref::<PtyMaster>()
        .expect("alloc_ptmx gives a master")
        .pty_id();
    let unlock = 0i32;
    master
        .io_control(
            crate::fs::ioctl::TIOCSPTLCK as u32,
            &unlock as *const i32 as usize,
        )
        .expect("unlockpt");
    let slave = open_pts(id).expect("the pair is registered");
    let slave_file = File::new(slave, OpenFlags::RDWR, String::from("/dev/pts/x"));
    let master_file = File::new(master.clone(), OpenFlags::RDWR, String::from("/dev/ptmx"));
    (master_file, slave_file, master)
}

#[test]
fn a_pty_has_an_edge_for_sigio_and_none_for_epoll() {
    let (master, slave, master_inode) = a_pty();
    assert_eq!(
        slave.readiness_seq(PollEvents::IN),
        None,
        "epoll's EPOLLET on a terminal is still reported by level"
    );
    let seen = readiness_seq(&*slave, PollEvents::IN).expect("the slave has an edge");
    let (count, waker) = a_counter();
    let sub = subscribe_edge(&*slave, PollEvents::IN, &waker, seen);
    assert!(sub.is_some());
    assert_eq!(count.0.load(Ordering::SeqCst), 0, "nothing typed yet");
    master_inode.write_at(0, b"ls\n").unwrap();
    assert_eq!(
        count.0.load(Ordering::SeqCst),
        1,
        "a line reached the slave"
    );
    assert_ne!(readiness_seq(&*slave, PollEvents::IN), Some(seen));
    drop(sub);

    // And the other way: what the program prints is the master's to read.
    let seen = readiness_seq(&*master, PollEvents::IN).expect("the master has one");
    let (count, waker) = a_counter();
    let _sub = subscribe_edge(&*master, PollEvents::IN, &waker, seen);
    slave
        .downcast_ref::<File>()
        .unwrap()
        .inode()
        .write_at(0, b"hi")
        .unwrap();
    assert_eq!(
        count.0.load(Ordering::SeqCst),
        1,
        "output reached the master"
    );
}

#[test]
fn a_subscription_behind_the_counter_fires_at_once() {
    // The window between reading the counter and parking: a byte in it is
    // not lost, the subscription fires instead of parking.
    let (_master, slave, master_inode) = a_pty();
    let seen = readiness_seq(&*slave, PollEvents::IN).unwrap();
    master_inode.write_at(0, b"x\n").unwrap();
    let (count, waker) = a_counter();
    let _sub = subscribe_edge(&*slave, PollEvents::IN, &waker, seen);
    assert_eq!(count.0.load(Ordering::SeqCst), 1);
}

#[test]
fn a_pipe_s_edge_is_the_one_it_gives_epoll_and_a_regular_file_has_none() {
    use crate::fs::Pipe;
    use rcore_fs::vfs::FileSystem;
    let (read, write) = Pipe::create_pair();
    let read: Arc<dyn FileLike> = File::new(Arc::new(read), OpenFlags::RDONLY, String::from("r"));
    assert_eq!(
        readiness_seq(&*read, PollEvents::IN),
        read.readiness_seq(PollEvents::IN)
    );
    let seen = readiness_seq(&*read, PollEvents::IN).unwrap();
    let (count, waker) = a_counter();
    let _sub = subscribe_edge(&*read, PollEvents::IN, &waker, seen);
    write.write_at(0, b"x").unwrap();
    assert_eq!(count.0.load(Ordering::SeqCst), 1);

    let fs = rcore_fs_ramfs::RamFS::new();
    let inode = fs
        .root_inode()
        .create("f", rcore_fs::vfs::FileType::File, 0o644)
        .unwrap();
    let file: Arc<dyn FileLike> = File::new(inode, OpenFlags::RDWR, String::from("/f"));
    assert_eq!(readiness_seq(&*file, PollEvents::IN), None);
    let (_, waker) = a_counter();
    assert!(subscribe_edge(&*file, PollEvents::IN, &waker, 0).is_none());
}
