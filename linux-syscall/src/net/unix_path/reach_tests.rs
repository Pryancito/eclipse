//! `bind`, `connect` and `sendto` of AF_UNIX pathnames through the
//! filesystem: a relative name is the working directory's, an unlinked
//! socket is gone, and reaching one takes write permission on its node.

use super::super::*;
use crate::on_a_thread::on_a_thread;
use alloc::boxed::Box;
use alloc::ffi::CString;
use rcore_fs_ramfs::RamFS;
use zircon_object::task::ROOT_JOB;

const AF_UNIX: usize = 1;
const SOCK_STREAM: usize = 1;
const SOCK_DGRAM: usize = 2;

fn a_process(pid: KoID) -> Arc<Process> {
    Process::create_with_fixed_id_ext(
        &ROOT_JOB,
        pid,
        "unix-path",
        LinuxProcess::new(RamFS::new(), 0),
    )
    .unwrap()
}

fn own<'a>(sys: &Syscall<'a>) -> Syscall<'a> {
    Syscall {
        thread: sys.thread,
        thread_fn: sys.thread_fn,
        syscall_entry: sys.syscall_entry,
    }
}

fn sockaddr_un(path: &str) -> ([u8; 110], usize) {
    let mut sa = [0u8; 110];
    sa[..2].copy_from_slice(&(AF_UNIX as u16).to_ne_bytes());
    sa[2..2 + path.len()].copy_from_slice(path.as_bytes());
    (sa, 2 + path.len() + 1)
}

async fn bind(s: &mut Syscall<'_>, fd: usize, path: &str) -> SysResult {
    let (sa, len) = sockaddr_un(path);
    s.sys_bind(fd, (sa.as_ptr() as usize).into(), len).await
}

async fn connect(s: &mut Syscall<'_>, fd: usize, path: &str) -> SysResult {
    let (sa, len) = sockaddr_un(path);
    s.sys_connect(fd, (sa.as_ptr() as usize).into(), len).await
}

fn mkdir(s: &Syscall<'_>, path: &str, mode: usize) {
    let c = CString::new(path).unwrap();
    s.sys_mkdirat(FileDesc::CWD, (c.as_ptr() as usize).into(), mode)
        .unwrap();
}

fn chdir(s: &Syscall<'_>, path: &str) {
    let c = CString::new(path).unwrap();
    s.sys_chdir((c.as_ptr() as usize).into()).unwrap();
}

#[test]
fn a_relative_name_is_the_working_directory_s() {
    let proc = a_process(43_401);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let mut s = own(sys);
            mkdir(&s, "/rel-a", 0o777);
            mkdir(&s, "/rel-b", 0o777);
            chdir(&s, "/rel-a");
            let server = s.sys_socket(AF_UNIX, SOCK_STREAM, 0).unwrap();
            assert_eq!(bind(&mut s, server, "srv.sock").await, Ok(0));
            assert_eq!(s.sys_listen(server, 8), Ok(0));
            // The same socket by its absolute name and by `./`.
            let c1 = s.sys_socket(AF_UNIX, SOCK_STREAM, 0).unwrap();
            assert_eq!(connect(&mut s, c1, "/rel-a/srv.sock").await, Ok(0));
            let c2 = s.sys_socket(AF_UNIX, SOCK_STREAM, 0).unwrap();
            assert_eq!(connect(&mut s, c2, "./srv.sock").await, Ok(0));
            // From elsewhere the relative name names something else.
            chdir(&s, "/rel-b");
            let c3 = s.sys_socket(AF_UNIX, SOCK_STREAM, 0).unwrap();
            assert_eq!(connect(&mut s, c3, "srv.sock").await, Err(LxError::ENOENT));
            // And the same name binds again there: it is another socket.
            let other = s.sys_socket(AF_UNIX, SOCK_STREAM, 0).unwrap();
            assert_eq!(bind(&mut s, other, "srv.sock").await, Ok(0));
        })
    });
}

#[test]
fn an_unlinked_socket_is_not_reached_any_more() {
    let proc = a_process(43_402);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let mut s = own(sys);
            mkdir(&s, "/unl", 0o777);
            let server = s.sys_socket(AF_UNIX, SOCK_STREAM, 0).unwrap();
            assert_eq!(bind(&mut s, server, "/unl/srv.sock").await, Ok(0));
            assert_eq!(s.sys_listen(server, 8), Ok(0));
            let rx = s.sys_socket(AF_UNIX, SOCK_DGRAM, 0).unwrap();
            assert_eq!(bind(&mut s, rx, "/unl/rx.sock").await, Ok(0));
            let dir = s
                .linux_process()
                .lookup_inode_at(FileDesc::CWD, "/unl", true)
                .unwrap();
            dir.unlink("srv.sock").unwrap();
            dir.unlink("rx.sock").unwrap();
            let c = s.sys_socket(AF_UNIX, SOCK_STREAM, 0).unwrap();
            assert_eq!(
                connect(&mut s, c, "/unl/srv.sock").await,
                Err(LxError::ENOENT)
            );
            let tx = s.sys_socket(AF_UNIX, SOCK_DGRAM, 0).unwrap();
            let (sa, len) = sockaddr_un("/unl/rx.sock");
            let byte = [1u8];
            assert_eq!(
                s.sys_sendto(
                    tx,
                    (byte.as_ptr() as usize).into(),
                    1,
                    0,
                    (sa.as_ptr() as usize).into(),
                    len,
                )
                .await,
                Err(LxError::ENOENT)
            );
        })
    });
}

#[test]
fn reaching_a_socket_takes_write_permission_on_its_node() {
    let proc = a_process(43_403);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let mut s = own(sys);
            s.linux_process().set_umask(0);
            mkdir(&s, "/perm", 0o777);
            mkdir(&s, "/closed", 0o755);
            // Root binds with umask 022: the node is 0755, root's.
            s.linux_process().set_umask(0o022);
            let server = s.sys_socket(AF_UNIX, SOCK_STREAM, 0).unwrap();
            assert_eq!(bind(&mut s, server, "/perm/root.sock").await, Ok(0));
            assert_eq!(s.sys_listen(server, 8), Ok(0));
            let md = s
                .linux_process()
                .lookup_inode_at(FileDesc::CWD, "/perm/root.sock", true)
                .unwrap()
                .metadata()
                .unwrap();
            assert_eq!(md.type_, linux_object::fs::vfs::FileType::Socket);
            assert_eq!(md.mode & 0o777, 0o755);
            // Now a user that is not the owner and has no write bit.
            s.linux_process().set_resuid(1000, 1000, 1000).unwrap();
            let c = s.sys_socket(AF_UNIX, SOCK_STREAM, 0).unwrap();
            assert_eq!(
                connect(&mut s, c, "/perm/root.sock").await,
                Err(LxError::EACCES)
            );
            // Nor may it take a name in a directory it cannot write.
            let mine = s.sys_socket(AF_UNIX, SOCK_STREAM, 0).unwrap();
            assert_eq!(
                bind(&mut s, mine, "/closed/squat.sock").await,
                Err(LxError::EACCES)
            );
            // Its own socket, in a directory it may write, it reaches.
            assert_eq!(bind(&mut s, mine, "/perm/mine.sock").await, Ok(0));
            assert_eq!(s.sys_listen(mine, 8), Ok(0));
            let c2 = s.sys_socket(AF_UNIX, SOCK_STREAM, 0).unwrap();
            assert_eq!(connect(&mut s, c2, "/perm/mine.sock").await, Ok(0));
        })
    });
}

#[test]
fn a_socket_is_reached_through_another_path_to_its_node() {
    // What a bind mount does: bubblewrap puts the session bus
    // (`$XDG_RUNTIME_DIR/bus`) at `/run/pressure-vessel/bus`, and Steam's
    // client could not reach it ("Can't find session bus"). On Linux
    // `connect` finds the socket by its inode. A hard link is the same
    // node under another name.
    let proc = a_process(43_409);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let mut s = own(sys);
            mkdir(&s, "/node-a", 0o777);
            mkdir(&s, "/node-b", 0o777);
            let server = s.sys_socket(AF_UNIX, SOCK_STREAM, 0).unwrap();
            assert_eq!(bind(&mut s, server, "/node-a/bus").await, Ok(0));
            assert_eq!(s.sys_listen(server, 8), Ok(0));
            let look = |s: &Syscall<'_>, path: &str| {
                s.linux_process()
                    .lookup_inode_at(FileDesc::CWD, path, true)
                    .unwrap()
            };
            let node = look(&s, "/node-a/bus");
            let other = look(&s, "/node-b");
            other.link("bus", &node).unwrap();
            let c = s.sys_socket(AF_UNIX, SOCK_STREAM, 0).unwrap();
            assert_eq!(
                connect(&mut s, c, "/node-b/bus").await,
                Ok(0),
                "the socket's node under another name did not reach it"
            );
            // A socket node nobody is bound to is still nobody's.
            let lone = s.sys_socket(AF_UNIX, SOCK_STREAM, 0).unwrap();
            assert_eq!(bind(&mut s, lone, "/node-a/gone").await, Ok(0));
            let gone = look(&s, "/node-a/gone");
            other.link("gone", &gone).unwrap();
            assert_eq!(s.sys_close(lone.into()), Ok(0));
            let c2 = s.sys_socket(AF_UNIX, SOCK_STREAM, 0).unwrap();
            // Linux finds the node, and nobody behind it: `ECONNREFUSED`,
            // the answer PulseAudio unlinks a stale socket file on.
            assert_eq!(
                connect(&mut s, c2, "/node-b/gone").await,
                Err(LxError::ECONNREFUSED)
            );
        })
    });
}

/// A socket's own inode takes `fchmod(2)` (it was `EBADF`, as for an fd
/// that is no file), and `bind` gives the node it makes that mode less the
/// umask, as `unix_bind_bsd` takes `SOCK_INODE(sock)->i_mode` (gVisor
/// `SocketTest.UnixSocketStat`). An untouched socket still gives `0777`
/// less the umask.
#[test]
fn bind_gives_the_node_the_sockets_own_mode_less_the_umask() {
    let proc = a_process(43_491);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let mut s = own(sys);
            let fd = s.sys_socket(AF_UNIX, SOCK_STREAM, 0).unwrap();
            assert_eq!(s.sys_fchmod(FileDesc::from(fd), 0o765), Ok(0));
            let p = s.linux_process();
            let md = p
                .get_file_like(FileDesc::from(fd))
                .unwrap()
                .metadata()
                .unwrap();
            assert_eq!(md.mode, 0o765);
            s.sys_umask(0o123).unwrap();
            assert_eq!(bind(&mut s, fd, "/mode.sock").await, Ok(0));
            let node = |s: &Syscall<'_>, path: &str| {
                s.linux_process()
                    .lookup_inode_at(FileDesc::CWD, path, true)
                    .unwrap()
                    .metadata()
                    .unwrap()
            };
            let md = node(&s, "/mode.sock");
            assert_eq!(md.type_, rcore_fs::vfs::FileType::Socket);
            assert_eq!(md.mode, 0o765 & !0o123);
            let plain = s.sys_socket(AF_UNIX, SOCK_STREAM, 0).unwrap();
            assert_eq!(bind(&mut s, plain, "/plain.sock").await, Ok(0));
            assert_eq!(node(&s, "/plain.sock").mode, 0o777 & !0o123);
        })
    });
}

/// `unix_find_bsd`: a path that is there but is not a socket is
/// `ECONNREFUSED`, as a missing one is `ENOENT` (gVisor
/// `ConnectToFilePath`). And `unix_bind_bsd` makes the node before it asks
/// whether the socket is bound: a second bind at a taken path is
/// `EADDRINUSE`, at a free one `EINVAL` (os-test `unix/bind-bind-same`).
#[test]
fn a_path_that_is_no_socket_refuses_and_a_taken_one_is_in_use() {
    let proc = a_process(43_492);
    on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let mut s = own(sys);
            mkdir(&s, "/notsock", 0o777);
            let c = s.sys_socket(AF_UNIX, SOCK_STREAM, 0).unwrap();
            assert_eq!(
                connect(&mut s, c, "/notsock").await,
                Err(LxError::ECONNREFUSED)
            );
            assert_eq!(
                connect(&mut s, c, "/notsock/none").await,
                Err(LxError::ENOENT)
            );

            let fd = s.sys_socket(AF_UNIX, SOCK_STREAM, 0).unwrap();
            assert_eq!(bind(&mut s, fd, "/twice.sock").await, Ok(0));
            assert_eq!(
                bind(&mut s, fd, "/twice.sock").await,
                Err(LxError::EADDRINUSE)
            );
            assert_eq!(bind(&mut s, fd, "/other.sock").await, Err(LxError::EINVAL));
            // The refused bind left no node behind.
            assert!(s
                .linux_process()
                .lookup_inode_at(FileDesc::CWD, "/other.sock", true)
                .is_err());
        })
    });
}

/// gVisor `PeerCredAfterListen`: `listen` ends with `init_peercred(sk)`,
/// so `SO_PEERCRED` on the listener itself names its owner.
#[test]
fn a_listener_s_peer_credentials_are_its_own() {
    const SOL_SOCKET: usize = 1;
    const SO_PEERCRED: usize = 17;
    let proc = a_process(43_471);
    let pid = proc.id() as i32;
    let cred = on_a_thread(&proc, |sys| {
        Box::pin(async move {
            let mut s = own(sys);
            let server = s.sys_socket(AF_UNIX, SOCK_STREAM, 0).unwrap();
            assert_eq!(bind(&mut s, server, "/peercred-listen.sock").await, Ok(0));
            assert_eq!(s.sys_listen(server, 8), Ok(0));
            let mut cred = [0i32; 3];
            let mut len = 12u32;
            s.sys_getsockopt(
                server,
                SOL_SOCKET,
                SO_PEERCRED,
                (cred.as_mut_ptr() as usize).into(),
                UserInOutPtr::<u32>::from(&mut len as *mut u32 as usize),
            )
            .unwrap();
            cred
        })
    });
    assert_eq!(cred[0], pid);
}
