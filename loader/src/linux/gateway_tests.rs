//! The Eclipse extension calls of the Zircon gateway, driven the way a
//! process drives them: a Linux process of its own, handles in its table,
//! and pointers into memory the test owns (under `libos` a user pointer is
//! a host address). What each test asserts is what the call promises in
//! its doc comment, above all the parts a driver or an attacker leans on:
//! who may make it, what a bad pointer costs, and what is left behind when
//! it fails.

extern crate std;

use super::*;
use kernel_hal::drivers::user::{self as udev, Transport, Wiring};
use linux_object::fs::{FileDesc, HandleFd, OpenFlags};
use linux_object::process::CAP_SYS_ADMIN;
use rcore_fs_ramfs::RamFS;
use zircon_object::dev::BusTransactionInitiator;
use zircon_object::ipc::{Channel, MessagePacket};
use zircon_object::object::{Handle, Rights};
use zircon_object::vm::{VmObject, PAGE_SIZE};

/// A pid no other test is using: `Process::create_linux` takes its pid
/// from the caller, and the tests share one process table.
pub(super) fn a_pid() -> KoID {
    use core::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0x5000_0000);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// A Linux process with the capabilities the first one has (all of them).
pub(super) fn a_process() -> Arc<Process> {
    let job = zircon_object::task::ROOT_JOB.clone();
    Process::create_linux(&job, RamFS::new(), 0, None, a_pid())
        .expect("a Linux process on an empty ramfs")
}

/// A Linux process without `CAP_SYS_ADMIN` in its effective set: an
/// ordinary program.
pub(super) fn an_unprivileged_process() -> Arc<Process> {
    let proc = a_process();
    proc.linux()
        .change_capabilities(|caps| {
            caps.effective &= !(1u64 << CAP_SYS_ADMIN);
            Ok(())
        })
        .expect("dropping a capability always works");
    assert!(!proc.linux().capable(CAP_SYS_ADMIN));
    proc
}

pub(super) fn call(proc: &Arc<Process>, num: u32, args: [usize; 6]) -> isize {
    eclipse_gateway_call(proc, num, &args)
}

pub(super) fn zx(e: ZxError) -> isize {
    e as isize
}

/// One end of a fresh channel in `proc`'s table with `rights`, and the
/// other end, kept by the test.
pub(super) fn a_channel(proc: &Arc<Process>, rights: Rights) -> (u32, Arc<Channel>) {
    let (ours, theirs) = Channel::create();
    (proc.add_handle(Handle::new(ours, rights)).unwrap(), theirs)
}

pub(super) fn ptr<T>(x: &mut T) -> usize {
    x as *mut T as usize
}

// ---- who may make which call ------------------------------------------

#[test]
fn only_the_device_disk_and_network_calls_are_the_administrators() {
    for num in [
        ECLIPSE_DEVICE_CLAIM,
        ECLIPSE_BLOCK_SERVE,
        ECLIPSE_NETSTACK_SERVE,
        ECLIPSE_NET_BORROW,
    ] {
        assert!(
            gateway_call_is_admins(num),
            "{:#x} is the administrator's",
            num
        );
    }
    // A channel turned into an fd and back, a redirect of the caller's own
    // syscalls, a server reading its own client: every process's.
    for num in [
        ECLIPSE_HANDLE_TO_FD,
        ECLIPSE_FD_TO_HANDLE,
        ECLIPSE_REDIRECT_SYSCALLS,
        ECLIPSE_REDIRECT_MEMORY,
        ECLIPSE_CHANNEL_REPLY_WAIT,
        ECLIPSE_FIFO_REPLY_WAIT,
        ECLIPSE_NET_LENT_TURN,
        ECLIPSE_INTERRUPT_WAIT_FOR,
    ] {
        assert!(!gateway_call_is_admins(num), "{:#x} is everyone's", num);
    }
}

#[test]
fn a_redirect_needs_no_new_privs_or_cap_sys_admin() {
    // The redirect survives execve: without this, a process could redirect
    // itself, exec a setuid-root binary and have its own other end answer
    // (and write the memory of) a program running as root.
    let proc = an_unprivileged_process();
    let (_, free) = kept_and_redirectable();
    let mut mask = mask_of(&[free]);
    let (value, _server) = a_channel(&proc, Rights::DEFAULT_CHANNEL);
    assert_eq!(
        call(
            &proc,
            ECLIPSE_REDIRECT_SYSCALLS,
            [value as usize, ptr(&mut mask), 0, 0, 0, 0]
        ),
        zx(ZxError::ACCESS_DENIED)
    );
    assert!(proc.linux().syscall_redirect().get().is_none());
    assert!(
        proc.get_object::<Channel>(value).is_ok(),
        "the handle stays"
    );
    // `prctl(PR_SET_NO_NEW_PRIVS)` first, as a seccomp filter needs.
    proc.linux().set_no_new_privs();
    assert_eq!(
        call(
            &proc,
            ECLIPSE_REDIRECT_SYSCALLS,
            [value as usize, ptr(&mut mask), 0, 0, 0, 0]
        ),
        0
    );
}

#[test]
fn a_process_without_cap_sys_admin_is_refused_before_anything_is_looked_at() {
    let proc = an_unprivileged_process();
    // A channel in its table with every right a serve call asks for: had
    // the call got as far as taking it, the handle would be gone.
    let (value, _peer) = a_channel(&proc, Rights::DEFAULT_CHANNEL);
    let mut claim = [0xaau64; CLAIM_WORDS];
    let claim_at = ptr(&mut claim);
    for (num, args) in [
        (
            ECLIPSE_DEVICE_CLAIM,
            [ECLIPSE_DEVICE_VIRTIO_BLK, 0, claim_at, 0, 0, 0],
        ),
        (
            ECLIPSE_BLOCK_SERVE,
            [value as usize, value as usize, 64, 0, 0, 0],
        ),
        (ECLIPSE_NETSTACK_SERVE, [value as usize, 1500, 0, 24, 0, 0]),
        (ECLIPSE_NET_BORROW, [0, claim_at, 1, 1, claim_at, 0]),
    ] {
        assert_eq!(
            call(&proc, num, args),
            zx(ZxError::ACCESS_DENIED),
            "{:#x} from an unprivileged process",
            num
        );
    }
    assert!(
        proc.get_object::<Channel>(value).is_ok(),
        "a refused call took the caller's handle"
    );
    assert_eq!(
        claim, [0xaa; CLAIM_WORDS],
        "a refused claim wrote to the caller"
    );
}

#[test]
fn a_number_past_the_extensions_is_not_supported() {
    let proc = a_process();
    assert_eq!(
        call(&proc, ECLIPSE_GATEWAY_EXT + 0x3fff, [0; 6]),
        zx(ZxError::NOT_SUPPORTED)
    );
}

// ---- eclipse_handle_to_fd ---------------------------------------------

#[test]
fn handle_to_fd_moves_the_handle_into_a_new_fd() {
    let proc = a_process();
    let (value, peer) = a_channel(&proc, Rights::DEFAULT_CHANNEL);
    let fd = call(&proc, ECLIPSE_HANDLE_TO_FD, [value as usize, 0, 0, 0, 0, 0]);
    assert!(fd >= 0, "handle_to_fd answered {}", fd);
    assert_eq!(
        proc.get_object::<Channel>(value).err(),
        Some(ZxError::BAD_HANDLE),
        "the handle is the fd's now, not the table's"
    );
    let file = proc
        .linux()
        .get_file_like(FileDesc::from(fd as usize))
        .expect("the new fd is open");
    let holder = file.downcast_arc::<HandleFd>().ok().expect("a HandleFd");
    let back = holder.take().expect("the fd holds the handle");
    let channel = back
        .object
        .clone()
        .downcast_arc::<Channel>()
        .ok()
        .expect("the channel");
    assert_eq!(channel.peer().ok().map(|p| p.id()), Some(peer.id()));
}

#[test]
fn handle_to_fd_refuses_flags_other_than_cloexec_and_nonblock_and_keeps_the_handle() {
    let proc = a_process();
    let (value, _peer) = a_channel(&proc, Rights::DEFAULT_CHANNEL);
    let bad = OpenFlags::APPEND.bits();
    assert_eq!(
        call(
            &proc,
            ECLIPSE_HANDLE_TO_FD,
            [value as usize, bad, 0, 0, 0, 0]
        ),
        zx(ZxError::INVALID_ARGS)
    );
    assert!(proc.get_object::<Channel>(value).is_ok());
    // And the two it takes are what the fd gets.
    let flags = (OpenFlags::CLOEXEC | OpenFlags::NON_BLOCK).bits();
    let fd = call(
        &proc,
        ECLIPSE_HANDLE_TO_FD,
        [value as usize, flags, 0, 0, 0, 0],
    );
    assert!(fd >= 0);
    assert!(proc
        .linux()
        .fd_cloexec(FileDesc::from(fd as usize))
        .expect("the fd is open"));
}

#[test]
fn handle_to_fd_without_the_transfer_right_leaves_the_handle_where_it_is() {
    let proc = a_process();
    let (value, _peer) = a_channel(&proc, Rights::DEFAULT_CHANNEL - Rights::TRANSFER);
    assert_eq!(
        call(&proc, ECLIPSE_HANDLE_TO_FD, [value as usize, 0, 0, 0, 0, 0]),
        zx(ZxError::ACCESS_DENIED)
    );
    assert!(
        proc.get_object::<Channel>(value).is_ok(),
        "a handle that could not be moved was consumed"
    );
    // A value that names nothing.
    assert_eq!(
        call(&proc, ECLIPSE_HANDLE_TO_FD, [0xdead, 0, 0, 0, 0, 0]),
        zx(ZxError::BAD_HANDLE)
    );
}

// ---- eclipse_fd_to_handle ---------------------------------------------

/// A channel end with `rights` behind a new fd of `proc`.
fn a_handle_fd(proc: &Arc<Process>, rights: Rights) -> (usize, Arc<Channel>) {
    let (value, peer) = a_channel(proc, rights);
    let fd = call(proc, ECLIPSE_HANDLE_TO_FD, [value as usize, 0, 0, 0, 0, 0]);
    assert!(fd >= 0);
    (fd as usize, peer)
}

#[test]
fn fd_to_handle_with_take_empties_the_fd() {
    let proc = a_process();
    let (fd, peer) = a_handle_fd(&proc, Rights::DEFAULT_CHANNEL);
    let mut out = 0u32;
    assert_eq!(
        call(
            &proc,
            ECLIPSE_FD_TO_HANDLE,
            [fd, ECLIPSE_FD_TAKE, ptr(&mut out), 0, 0, 0]
        ),
        0
    );
    let channel = proc.get_object::<Channel>(out).expect("the handle is back");
    assert_eq!(channel.peer().ok().map(|p| p.id()), Some(peer.id()));
    // The fd has nothing left to give.
    let mut again = 0u32;
    let second = call(
        &proc,
        ECLIPSE_FD_TO_HANDLE,
        [fd, ECLIPSE_FD_TAKE, ptr(&mut again), 0, 0, 0],
    );
    assert!(second < 0, "an emptied fd gave a second handle");
}

#[test]
fn fd_to_handle_without_take_duplicates_and_needs_the_duplicate_right() {
    let proc = a_process();
    // A channel's default rights leave DUPLICATE out, as Zircon's do.
    let (fd, _peer) = a_handle_fd(&proc, Rights::DEFAULT_CHANNEL);
    let mut out = 0u32;
    assert_eq!(
        call(&proc, ECLIPSE_FD_TO_HANDLE, [fd, 0, ptr(&mut out), 0, 0, 0]),
        zx(ZxError::ACCESS_DENIED)
    );
    let (fd, _peer) = a_handle_fd(&proc, Rights::DEFAULT_CHANNEL | Rights::DUPLICATE);
    assert_eq!(
        call(&proc, ECLIPSE_FD_TO_HANDLE, [fd, 0, ptr(&mut out), 0, 0, 0]),
        0
    );
    assert!(proc.get_object::<Channel>(out).is_ok());
    // A copy: the fd still has one to give.
    let mut taken = 0u32;
    assert_eq!(
        call(
            &proc,
            ECLIPSE_FD_TO_HANDLE,
            [fd, ECLIPSE_FD_TAKE, ptr(&mut taken), 0, 0, 0]
        ),
        0
    );
    assert_ne!(taken, out);
}

#[test]
fn fd_to_handle_with_a_bad_out_pointer_does_not_cost_the_fd_its_handle() {
    let proc = a_process();
    let (fd, _peer) = a_handle_fd(&proc, Rights::DEFAULT_CHANNEL);
    assert_eq!(
        call(
            &proc,
            ECLIPSE_FD_TO_HANDLE,
            [fd, ECLIPSE_FD_TAKE, 0, 0, 0, 0]
        ),
        zx(ZxError::INVALID_ARGS)
    );
    let mut out = 0u32;
    assert_eq!(
        call(
            &proc,
            ECLIPSE_FD_TO_HANDLE,
            [fd, ECLIPSE_FD_TAKE, ptr(&mut out), 0, 0, 0]
        ),
        0,
        "the handle went with the failed call"
    );
}

#[test]
fn fd_to_handle_refuses_unknown_flags_and_fds_that_hold_no_handle() {
    let proc = a_process();
    let (fd, _peer) = a_handle_fd(&proc, Rights::DEFAULT_CHANNEL);
    let mut out = 0u32;
    assert_eq!(
        call(&proc, ECLIPSE_FD_TO_HANDLE, [fd, 2, ptr(&mut out), 0, 0, 0]),
        zx(ZxError::INVALID_ARGS)
    );
    assert_eq!(
        call(
            &proc,
            ECLIPSE_FD_TO_HANDLE,
            [999, 0, ptr(&mut out), 0, 0, 0]
        ),
        zx(ZxError::BAD_HANDLE)
    );
    let (read, _write) = linux_object::fs::Pipe::create_pair();
    let read =
        linux_object::fs::File::new(Arc::new(read), OpenFlags::RDONLY, String::from("pipe_r:[]"));
    let pipe = proc.linux().add_file(read).expect("a pipe fd");
    assert_eq!(
        call(
            &proc,
            ECLIPSE_FD_TO_HANDLE,
            [usize::from(pipe), 0, ptr(&mut out), 0, 0, 0]
        ),
        zx(ZxError::WRONG_TYPE)
    );
}

// ---- eclipse_redirect_syscalls ----------------------------------------

/// A Linux syscall number that may never be redirected (`exit` on this
/// architecture), and one that may.
fn kept_and_redirectable() -> (u32, u32) {
    let kept = (0..512)
        .find(|&n| linux_syscall::never_redirected(n))
        .expect("exit is never redirected");
    let free = (0..512)
        .find(|&n| !linux_syscall::never_redirected(n))
        .expect("some syscall is");
    (kept, free)
}

fn mask_of(nums: &[u32]) -> [u64; 8] {
    let mut mask = [0u64; 8];
    for &n in nums {
        mask[n as usize / 64] |= 1 << (n % 64);
    }
    mask
}

#[test]
fn a_redirect_takes_the_channel_and_happens_once() {
    let proc = a_process();
    let (_, free) = kept_and_redirectable();
    let mut mask = mask_of(&[free]);
    let (value, _server) = a_channel(&proc, Rights::DEFAULT_CHANNEL);
    assert_eq!(
        call(
            &proc,
            ECLIPSE_REDIRECT_SYSCALLS,
            [value as usize, ptr(&mut mask), 0, 0, 0, 0]
        ),
        0
    );
    assert!(
        proc.get_object::<Channel>(value).is_err(),
        "the process can still reach its end of the redirect"
    );
    let redirect = proc.linux().syscall_redirect().get().cloned().expect("set");
    assert!(redirect.covers(free as usize));
    // A second one is refused, and its channel stays with the caller.
    let (other, _server) = a_channel(&proc, Rights::DEFAULT_CHANNEL);
    assert_eq!(
        call(
            &proc,
            ECLIPSE_REDIRECT_SYSCALLS,
            [other as usize, ptr(&mut mask), 0, 0, 0, 0]
        ),
        zx(ZxError::ALREADY_BOUND)
    );
    assert!(proc.get_object::<Channel>(other).is_ok());
}

#[test]
fn exit_and_sigreturn_cannot_be_redirected() {
    let proc = a_process();
    let (kept, free) = kept_and_redirectable();
    let mut mask = mask_of(&[free, kept]);
    let (value, _server) = a_channel(&proc, Rights::DEFAULT_CHANNEL);
    assert_eq!(
        call(
            &proc,
            ECLIPSE_REDIRECT_SYSCALLS,
            [value as usize, ptr(&mut mask), 0, 0, 0, 0]
        ),
        zx(ZxError::INVALID_ARGS)
    );
    assert!(proc.linux().syscall_redirect().get().is_none());
    assert!(proc.get_object::<Channel>(value).is_ok());
}

#[test]
fn a_redirect_needs_read_write_and_transfer_and_a_readable_mask() {
    let proc = a_process();
    let (_, free) = kept_and_redirectable();
    let mut mask = mask_of(&[free]);
    for missing in [Rights::READ, Rights::WRITE, Rights::TRANSFER] {
        let (value, _server) = a_channel(&proc, Rights::DEFAULT_CHANNEL - missing);
        assert_eq!(
            call(
                &proc,
                ECLIPSE_REDIRECT_SYSCALLS,
                [value as usize, ptr(&mut mask), 0, 0, 0, 0]
            ),
            zx(ZxError::ACCESS_DENIED),
            "a channel without {:?}",
            missing
        );
        assert!(proc.get_object::<Channel>(value).is_ok());
    }
    let (value, _server) = a_channel(&proc, Rights::DEFAULT_CHANNEL);
    assert_eq!(
        call(
            &proc,
            ECLIPSE_REDIRECT_SYSCALLS,
            [value as usize, 0, 0, 0, 0, 0]
        ),
        zx(ZxError::INVALID_ARGS)
    );
    assert!(proc.linux().syscall_redirect().get().is_none());
}

// ---- eclipse_redirect_memory ------------------------------------------

#[test]
fn a_server_reaches_only_the_memory_of_the_clients_it_serves() {
    let server = a_process();
    let (server_end, _) = a_channel(&server, Rights::DEFAULT_CHANNEL);
    let stranger = a_process();
    let mut buf = [0u8; 16];
    let mut other = 0u8;
    // A process that never redirected anything to this server.
    assert_eq!(
        call(
            &server,
            ECLIPSE_REDIRECT_MEMORY,
            [
                server_end as usize,
                stranger.id() as usize,
                ptr(&mut other),
                ptr(&mut buf),
                16,
                0
            ]
        ),
        zx(ZxError::ACCESS_DENIED)
    );
    // No such process.
    assert_eq!(
        call(
            &server,
            ECLIPSE_REDIRECT_MEMORY,
            [
                server_end as usize,
                0x7fff_ffff,
                ptr(&mut other),
                ptr(&mut buf),
                16,
                0
            ]
        ),
        zx(ZxError::NOT_FOUND)
    );
    // Flags it does not know, before anything else.
    assert_eq!(
        call(
            &server,
            ECLIPSE_REDIRECT_MEMORY,
            [server_end as usize, stranger.id() as usize, 0, 0, 0, 2]
        ),
        zx(ZxError::INVALID_ARGS)
    );
    assert_eq!(buf, [0; 16], "a refused copy wrote to the server");
}

#[test]
fn the_client_of_a_redirect_is_the_one_whose_channel_peer_the_server_holds() {
    let client = a_process();
    let server = a_process();
    let (_, free) = kept_and_redirectable();
    let mut mask = mask_of(&[free]);
    let (client_end, server_end) = Channel::create();
    let value = client
        .add_handle(Handle::new(client_end, Rights::DEFAULT_CHANNEL))
        .unwrap();
    assert_eq!(
        call(
            &client,
            ECLIPSE_REDIRECT_SYSCALLS,
            [value as usize, ptr(&mut mask), 0, 0, 0, 0]
        ),
        0
    );
    let served = server
        .add_handle(Handle::new(server_end.clone(), Rights::DEFAULT_CHANNEL))
        .unwrap();
    // The server's handle needs READ and WRITE.
    let weak = server
        .add_handle(Handle::new(server_end, Rights::READ))
        .unwrap();
    let mut buf = [0u8; 8];
    assert_eq!(
        call(
            &server,
            ECLIPSE_REDIRECT_MEMORY,
            [
                weak as usize,
                client.id() as usize,
                0x1000,
                ptr(&mut buf),
                8,
                0
            ]
        ),
        zx(ZxError::ACCESS_DENIED)
    );
    // With them, the client is found; what is copied is up to its address
    // space, which has nothing mapped at 0x1000: no bytes, and no error.
    assert_eq!(
        call(
            &server,
            ECLIPSE_REDIRECT_MEMORY,
            [
                served as usize,
                client.id() as usize,
                0x1000,
                ptr(&mut buf),
                8,
                0
            ]
        ),
        0
    );
}

// ---- eclipse_channel_reply_wait, up to the wait -------------------------

#[test]
fn reply_wait_sends_nothing_when_actual_is_a_bad_pointer() {
    let proc = a_process();
    let (value, peer) = a_channel(&proc, Rights::DEFAULT_CHANNEL);
    let mut reply = *b"hello";
    let args = [value as usize, ptr(&mut reply), 5, 0, 0, 0];
    assert_eq!(reply_then(&proc, &args).err(), Some(ZxError::INVALID_ARGS));
    assert_eq!(
        peer.read().err(),
        Some(ZxError::SHOULD_WAIT),
        "a reply went out ahead of a call that could not finish"
    );
}

#[test]
fn reply_wait_refuses_a_reply_bigger_than_a_channel_message() {
    let proc = a_process();
    let (value, peer) = a_channel(&proc, Rights::DEFAULT_CHANNEL);
    let mut actual = 7u32;
    let args = [
        value as usize,
        0x1000,
        CHANNEL_MAX_MSG_BYTES + 1,
        0,
        0,
        ptr(&mut actual),
    ];
    assert_eq!(reply_then(&proc, &args).err(), Some(ZxError::OUT_OF_RANGE));
    assert_eq!(peer.read().err(), Some(ZxError::SHOULD_WAIT));
}

#[test]
fn reply_wait_writes_the_reply_and_needs_read_and_write() {
    let proc = a_process();
    let mut reply = *b"pong";
    let mut actual = 7u32;
    let (value, peer) = a_channel(&proc, Rights::DEFAULT_CHANNEL);
    let args = [value as usize, ptr(&mut reply), 4, 0, 0, ptr(&mut actual)];
    assert!(reply_then(&proc, &args).is_ok());
    assert_eq!(peer.read().expect("the reply").data, b"pong");
    assert_eq!(actual, 0, "actual is cleared before anything is sent");
    // No reply at all with a length of 0.
    assert!(reply_then(&proc, &[value as usize, 0, 0, 0, 0, ptr(&mut actual)]).is_ok());
    assert_eq!(peer.read().err(), Some(ZxError::SHOULD_WAIT));
    let (weak, _) = a_channel(&proc, Rights::DEFAULT_CHANNEL - Rights::WRITE);
    let args = [weak as usize, ptr(&mut reply), 4, 0, 0, ptr(&mut actual)];
    assert_eq!(reply_then(&proc, &args).err(), Some(ZxError::ACCESS_DENIED));
}

// ---- what a Linux process queues in Zircon objects is charged ----------

/// A Linux process filling a channel nobody reads is stopped by its own
/// kernel memory quota -- `NO_MEMORY`, nothing queued -- and not by the
/// kernel heap. What it queued comes back as it is read, and the rest when
/// the reading end dies with it unread.
#[test]
fn a_linux_process_filling_a_channel_hits_its_quota() {
    use zircon_object::object::queue_account;
    let proc = a_process();
    let kmem = proc.linux().kmem().clone();
    kmem.set_limit(kmem.charged() + 64 * 1024);
    let before = kmem.charged();
    let msg = || MessagePacket {
        data: alloc::vec![0; 1024],
        handles: Vec::new(),
    };
    let cost = msg().cost();
    let (writer, reader) = Channel::create();
    let mut queued = 0;
    let refused = loop {
        match writer.write_charged(msg(), queue_account(&proc)) {
            Ok(_) => queued += 1,
            Err(e) => break e,
        }
        assert!(queued < 1000, "never refused");
    };
    assert_eq!(refused, ZxError::NO_MEMORY);
    assert!(queued > 10, "{} messages before the quota", queued);
    assert_eq!(kmem.charged() - before, queued * cost);
    reader.read().unwrap();
    assert_eq!(
        kmem.charged() - before,
        (queued - 1) * cost,
        "a read gives back"
    );
    drop(reader);
    assert_eq!(
        kmem.charged(),
        before,
        "the reader's death gives back the rest"
    );
    drop(writer);

    // The gateway's own reply path is charged the same way.
    let mut reply = [0u8; 1024];
    let mut actual = 0u32;
    let (value, peer) = a_channel(&proc, Rights::DEFAULT_CHANNEL);
    let args = [
        value as usize,
        ptr(&mut reply),
        1024,
        0,
        0,
        ptr(&mut actual),
    ];
    let mut sent = 0;
    let refused = loop {
        match reply_then(&proc, &args) {
            Ok(_) => sent += 1,
            Err(e) => break e,
        }
        assert!(sent < 1000, "never refused");
    };
    assert_eq!(refused, ZxError::NO_MEMORY);
    drop(peer);
    assert_eq!(kmem.charged(), before, "and given back with the queue");
}

/// The same for a socket's bytes and a port's user packets.
#[test]
fn a_linux_process_is_charged_for_socket_bytes_and_port_packets() {
    use zircon_object::ipc::Socket;
    use zircon_object::object::queue_account;
    use zircon_object::signal::{PayloadRepr, Port, PortPacketRepr};
    let proc = a_process();
    let kmem = proc.linux().kmem().clone();
    kmem.set_limit(kmem.charged() + 16 * 1024);
    let before = kmem.charged();

    let (writer, reader) = Socket::create(0).unwrap();
    assert_eq!(
        writer.write_charged(&[0; 12 * 1024], queue_account(&proc)),
        Ok(12 * 1024)
    );
    assert_eq!(
        writer.write_charged(&[0; 8 * 1024], queue_account(&proc)),
        Err(ZxError::NO_MEMORY)
    );
    let mut buf = alloc::vec![0u8; 4096];
    reader.read(false, &mut buf).unwrap();
    assert_eq!(kmem.charged() - before, 8 * 1024, "a read gives back");
    drop(reader);
    assert_eq!(kmem.charged(), before, "the reader's death gives back");
    drop(writer);

    let port = Port::new(0).unwrap();
    let mut packets = 0;
    let refused = loop {
        let packet = PortPacketRepr {
            key: packets,
            status: 0,
            data: PayloadRepr::User([0; 32]),
        };
        match port.push_user_charged(packet, queue_account(&proc)) {
            Ok(()) => packets += 1,
            Err(e) => break e,
        }
        assert!(packets < 100_000, "never refused");
    };
    assert_eq!(refused, ZxError::NO_MEMORY);
    drop(port);
    assert_eq!(kmem.charged(), before, "the port's death gives back");
}

/// A Zircon process has no Linux account and is charged nothing.
#[test]
fn a_zircon_process_is_not_charged() {
    let _linux = a_process(); // the hook is in place
    let proc = Process::create(&zircon_object::task::ROOT_JOB.clone(), "zircon").unwrap();
    assert!(zircon_object::object::queue_account(&proc).is_none());
}

#[test]
fn reply_wait_obeys_the_channel_pending_limit() {
    let proc = a_process();
    let mut reply = *b"pong";
    let mut actual = 7u32;
    let (value, peer) = a_channel(&proc, Rights::DEFAULT_CHANNEL);
    let args = [value as usize, ptr(&mut reply), 4, 0, 0, ptr(&mut actual)];
    for _ in 0..zircon_object::ipc::MAX_PENDING_MESSAGE_COUNT {
        assert!(reply_then(&proc, &args).is_ok());
    }
    assert_eq!(
        reply_then(&proc, &args).err(),
        Some(ZxError::SHOULD_WAIT),
        "a peer that never reads must not grow its queue without end"
    );
    let mut queued = 0;
    while peer.read().is_ok() {
        queued += 1;
    }
    assert_eq!(queued, zircon_object::ipc::MAX_PENDING_MESSAGE_COUNT);
    assert!(reply_then(&proc, &args).is_ok(), "room again once it reads");
}

#[async_std::test]
async fn reply_wait_reads_the_next_message_into_the_buffer() {
    let proc = a_process();
    let (value, peer) = a_channel(&proc, Rights::DEFAULT_CHANNEL);
    let mut buf = [0u8; 8];
    let mut actual = 0u32;
    let args = [value as usize, 0, 0, ptr(&mut buf), 8, ptr(&mut actual)];
    let channel = reply_then(&proc, &args).expect("nothing to send");
    peer.write(MessagePacket {
        data: b"ping".to_vec(),
        handles: Vec::new(),
    })
    .unwrap();
    assert_eq!(wait_then_read(channel, args).await, Ok(()));
    assert_eq!(actual, 4);
    assert_eq!(&buf[..4], b"ping");
}

#[async_std::test]
async fn reply_wait_leaves_a_message_too_big_for_the_buffer_queued() {
    let proc = a_process();
    let (value, peer) = a_channel(&proc, Rights::DEFAULT_CHANNEL);
    let mut buf = [0u8; 2];
    let mut actual = 0u32;
    let args = [value as usize, 0, 0, ptr(&mut buf), 2, ptr(&mut actual)];
    let channel = reply_then(&proc, &args).unwrap();
    peer.write(MessagePacket {
        data: b"ping".to_vec(),
        handles: Vec::new(),
    })
    .unwrap();
    assert_eq!(
        wait_then_read(channel.clone(), args).await,
        Err(ZxError::BUFFER_TOO_SMALL)
    );
    assert_eq!(actual, 4, "actual says how big a buffer it takes");
    assert_eq!(buf, [0; 2]);
    // Still there for a buffer that fits.
    let mut big = [0u8; 8];
    let args = [value as usize, 0, 0, ptr(&mut big), 8, ptr(&mut actual)];
    assert_eq!(wait_then_read(channel, args).await, Ok(()));
    assert_eq!(&big[..4], b"ping");
}

#[async_std::test]
async fn reply_wait_answers_peer_closed_once_the_queue_is_empty() {
    let proc = a_process();
    let (value, peer) = a_channel(&proc, Rights::DEFAULT_CHANNEL);
    let mut buf = [0u8; 8];
    let mut actual = 0u32;
    let args = [value as usize, 0, 0, ptr(&mut buf), 8, ptr(&mut actual)];
    let channel = reply_then(&proc, &args).unwrap();
    peer.write(MessagePacket {
        data: b"last".to_vec(),
        handles: Vec::new(),
    })
    .unwrap();
    drop(peer);
    assert_eq!(wait_then_read(channel.clone(), args).await, Ok(()));
    assert_eq!(&buf[..4], b"last");
    assert_eq!(
        wait_then_read(channel, args).await,
        Err(ZxError::PEER_CLOSED)
    );
}

// ---- eclipse_device_claim -----------------------------------------------

/// A register window the "device" answers through: the kernel resets a
/// virtio-mmio one by writing 0 to `Status` (offset 0x70) and reading it
/// back.
fn a_window() -> usize {
    let regs: &'static mut [u32; 64] = alloc::boxed::Box::leak(alloc::boxed::Box::new([0; 64]));
    regs[0x70 / 4] = 0xf; // DRIVER_OK and friends: a device that runs
    regs.as_mut_ptr() as usize
}

fn status_of(window: usize) -> u32 {
    // SAFETY: `a_window` leaked it; nothing else writes it but the reset.
    unsafe { ((window + 0x70) as *const u32).read_volatile() }
}

/// Reserve a virtio block device at `paddr` the way a bus does, and answer
/// its index among the reserved ones. The bus counts devices across every
/// test, so the index is looked up by the address.
fn a_reserved_disk(paddr: usize, size: usize, transport: Transport, vaddr: Option<usize>) -> usize {
    assert!(udev::reserve_virtio_blk(
        transport,
        paddr,
        size,
        Wiring { irq: None, vaddr }
    ));
    (0..4096)
        .find(|&i| udev::find(udev::VIRTIO_BLK, i).is_some_and(|d| d.paddr == paddr))
        .expect("the disk just reserved")
}

/// A physical address no other test reserves.
fn a_paddr() -> usize {
    use core::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0x9000_0000);
    NEXT.fetch_add(0x10_0000, Ordering::Relaxed)
}

fn claim(proc: &Arc<Process>, kind: usize, index: usize, out: usize) -> isize {
    call(proc, ECLIPSE_DEVICE_CLAIM, [kind, index, out, 0, 0, 0])
}

#[test]
fn a_claim_hands_over_the_registers_a_bti_and_where_the_window_is() {
    let proc = a_process();
    // A window that does not start on a page, as QEMU's virtio-mmio ones
    // do not on aarch64.
    let paddr = a_paddr() + 0x200;
    let index = a_reserved_disk(paddr, 0x200, Transport::VirtioMmio, Some(a_window()));
    let mut words = [0u64; CLAIM_WORDS];
    assert_eq!(
        claim(&proc, ECLIPSE_DEVICE_VIRTIO_BLK, index, ptr(&mut words)),
        0
    );
    let (regs, bti) = (words[0] as u32, (words[0] >> 32) as u32);
    let vmo = proc
        .get_object::<VmObject>(regs)
        .expect("word 0 low is a VMO");
    assert_eq!(vmo.len(), PAGE_SIZE, "the one page holding the window");
    assert!(proc.get_object::<BusTransactionInitiator>(bti).is_ok());
    assert_eq!(words[1] as u32 as u64, ECLIPSE_TRANSPORT_VIRTIO_MMIO);
    assert_eq!(words[1] >> 32, u32::MAX as u64, "no line known");
    assert_eq!(words[2], 0x200, "where the window starts in the VMO");
    assert_eq!(words[3], 0x200);
    assert_eq!(
        &words[4..7],
        &[0, 0, 0],
        "virtio-mmio needs nothing besides"
    );
    assert_eq!(words[7], 0, "no interrupt to give");
    assert_eq!(device_claim::held_by(&proc, udev::VIRTIO_BLK), Some(index));
}

#[test]
fn a_virtio_pci_claim_says_where_the_four_structures_are() {
    let proc = a_process();
    let paddr = a_paddr();
    let transport = Transport::VirtioPci {
        common: 0x0,
        notify: 0x3000,
        isr: 0x1000,
        device: 0x2000,
        notify_multiplier: 4,
    };
    let index = a_reserved_disk(paddr, 0x4000, transport, None);
    let mut words = [0u64; CLAIM_WORDS];
    assert_eq!(
        claim(&proc, ECLIPSE_DEVICE_VIRTIO_BLK, index, ptr(&mut words)),
        0
    );
    assert_eq!(words[1] as u32 as u64, ECLIPSE_TRANSPORT_VIRTIO_PCI);
    assert_eq!(words[4], 0x3000 << 32, "common low, notify high");
    assert_eq!(words[5], 0x1000 | 0x2000 << 32, "isr low, device high");
    assert_eq!(words[6], 4);
    let vmo = proc.get_object::<VmObject>(words[0] as u32).unwrap();
    assert_eq!(vmo.len(), 0x4000);
}

#[test]
fn a_process_given_a_dead_holders_pid_holds_nothing_of_its() {
    // The holder is still on file (its device is taken back only once its
    // threads are gone and the device reset), and its pid, reaped, is
    // somebody else's already.
    let first = a_process();
    let paddr = a_paddr();
    let index = a_reserved_disk(paddr, 0x200, Transport::VirtioMmio, Some(a_window()));
    let mut words = [0u64; CLAIM_WORDS];
    assert_eq!(
        claim(&first, ECLIPSE_DEVICE_VIRTIO_BLK, index, ptr(&mut words)),
        0
    );
    let job = zircon_object::task::ROOT_JOB.create_child().unwrap();
    let same_pid = Process::create_linux(&job, RamFS::new(), 0, None, first.id()).unwrap();
    assert_eq!(same_pid.id(), first.id());
    assert_eq!(device_claim::held_by(&first, udev::VIRTIO_BLK), Some(index));
    assert_eq!(
        device_claim::held_by(&same_pid, udev::VIRTIO_BLK),
        None,
        "the number is not the process"
    );
    assert_eq!(
        device_claim::owns_memory(&same_pid, paddr as u64, 0x200),
        None,
        "nor are the device's registers its memory"
    );
}

#[test]
fn a_device_has_one_driver_at_a_time() {
    let first = a_process();
    let second = a_process();
    let index = a_reserved_disk(a_paddr(), 0x200, Transport::VirtioMmio, Some(a_window()));
    let mut words = [0u64; CLAIM_WORDS];
    assert_eq!(
        claim(&first, ECLIPSE_DEVICE_VIRTIO_BLK, index, ptr(&mut words)),
        0
    );
    let mut theirs = [0u64; CLAIM_WORDS];
    assert_eq!(
        claim(&second, ECLIPSE_DEVICE_VIRTIO_BLK, index, ptr(&mut theirs)),
        zx(ZxError::ALREADY_BOUND)
    );
    assert_eq!(device_claim::held_by(&second, udev::VIRTIO_BLK), None);
}

#[test]
fn a_bad_claim_pointer_does_not_cost_the_device() {
    let proc = a_process();
    let index = a_reserved_disk(a_paddr(), 0x200, Transport::VirtioMmio, Some(a_window()));
    assert_eq!(
        claim(&proc, ECLIPSE_DEVICE_VIRTIO_BLK, index, 0),
        zx(ZxError::INVALID_ARGS)
    );
    // A kernel address, as bare metal sees one.
    kernel_hal::user::set_strict_user_half(true);
    let kernel = claim(
        &proc,
        ECLIPSE_DEVICE_VIRTIO_BLK,
        index,
        0xffff_8000_0000_1000,
    );
    kernel_hal::user::set_strict_user_half(false);
    assert_eq!(kernel, zx(ZxError::INVALID_ARGS));
    let device = udev::find(udev::VIRTIO_BLK, index).unwrap();
    assert!(
        !device.is_claimed(),
        "a claim that wrote nothing took the device"
    );
    let mut words = [0u64; CLAIM_WORDS];
    assert_eq!(
        claim(&proc, ECLIPSE_DEVICE_VIRTIO_BLK, index, ptr(&mut words)),
        0
    );
}

#[test]
fn a_claim_of_an_unknown_kind_or_a_device_not_reserved_is_refused() {
    let proc = a_process();
    let mut words = [0xaau64; CLAIM_WORDS];
    for kind in [0, 99, usize::MAX] {
        assert_eq!(
            claim(&proc, kind, 0, ptr(&mut words)),
            zx(ZxError::INVALID_ARGS)
        );
    }
    assert_eq!(
        words, [0xaa; CLAIM_WORDS],
        "an unknown kind is refused first"
    );
    assert_eq!(
        claim(&proc, ECLIPSE_DEVICE_VIRTIO_BLK, 100_000, ptr(&mut words)),
        zx(ZxError::NOT_FOUND)
    );
    // A PCI identity is 32 bits.
    let args = [
        device_claim::ECLIPSE_DEVICE_PCI,
        0,
        ptr(&mut words),
        1 << 40,
        0,
        0,
    ];
    assert_eq!(
        call(&proc, ECLIPSE_DEVICE_CLAIM, args),
        zx(ZxError::INVALID_ARGS)
    );
    let args = [
        device_claim::ECLIPSE_DEVICE_PCI,
        0,
        ptr(&mut words),
        0x1234_5678,
        0,
        0,
    ];
    assert_eq!(
        call(&proc, ECLIPSE_DEVICE_CLAIM, args),
        zx(ZxError::NOT_FOUND)
    );
}

/// Wait, a while at most, for `done`.
pub(super) fn eventually(what: &str, done: impl Fn() -> bool) {
    for _ in 0..2000 {
        if done() {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    panic!("{}: still not so after two seconds", what);
}

#[test]
fn when_its_driver_dies_the_device_is_reset_and_free_to_be_claimed_again() {
    let window = a_window();
    let index = a_reserved_disk(a_paddr(), 0x200, Transport::VirtioMmio, Some(window));
    let driver = a_process();
    let mut words = [0u64; CLAIM_WORDS];
    assert_eq!(
        claim(&driver, ECLIPSE_DEVICE_VIRTIO_BLK, index, ptr(&mut words)),
        0
    );
    assert_eq!(
        status_of(window),
        0xf,
        "the claim itself leaves the device alone"
    );
    driver.exit(0);
    let device = udev::find(udev::VIRTIO_BLK, index).unwrap();
    eventually("the device is released", || !device.is_claimed());
    assert_eq!(status_of(window), 0, "released without being reset");
    let next = a_process();
    assert_eq!(
        claim(&next, ECLIPSE_DEVICE_VIRTIO_BLK, index, ptr(&mut words)),
        0
    );
}

#[test]
fn a_device_the_kernel_cannot_reset_stays_out_of_use_after_its_driver() {
    // Not mapped in the kernel: there is no way to stop it, and it may
    // still be doing DMA into what the dead driver pinned.
    let index = a_reserved_disk(a_paddr(), 0x200, Transport::VirtioMmio, None);
    let driver = a_process();
    let mut words = [0u64; CLAIM_WORDS];
    assert_eq!(
        claim(&driver, ECLIPSE_DEVICE_VIRTIO_BLK, index, ptr(&mut words)),
        0
    );
    driver.exit(0);
    eventually("the dead driver no longer holds it", || {
        device_claim::held_by(&driver, udev::VIRTIO_BLK).is_none()
    });
    let device = udev::find(udev::VIRTIO_BLK, index).unwrap();
    assert!(
        device.is_claimed(),
        "a device that could not be reset was given out again"
    );
    let next = a_process();
    assert_eq!(
        claim(&next, ECLIPSE_DEVICE_VIRTIO_BLK, index, ptr(&mut words)),
        zx(ZxError::ALREADY_BOUND)
    );
}

/// `count` pages of a caller's memory, mapped in a process of its own and
/// pinned by the kernel as an escape that hands them to the RM pins them
/// (`pin_user_pages`): their object, and the pages.
#[cfg(target_arch = "x86_64")]
fn a_callers_pinned_pages(
    count: usize,
) -> (
    Arc<VmObject>,
    kernel_hal::drivers::display::nvctl::UserPages,
) {
    use zircon_object::vm::MMUFlags;
    let caller = a_process();
    let vmo = VmObject::new_paged(count);
    let flags = MMUFlags::READ | MMUFlags::WRITE | MMUFlags::USER;
    let at = caller
        .vmar()
        .map(None, vmo.clone(), 0, count * PAGE_SIZE, flags)
        .expect("room in a new address space");
    let pages = linux_object::fs::devfs::nvidia::pin_user_pages(&caller.vmar(), at, count, true)
        .expect("mapped for writing");
    (vmo, pages)
}

/// Whether a page of `vmo`'s first `count` is pinned, by anyone: a pinned
/// page is not decommitted, and a refused decommit leaves every page.
#[cfg(target_arch = "x86_64")]
fn still_pinned(vmo: &Arc<VmObject>, count: usize) -> bool {
    match vmo.decommit(0, count * PAGE_SIZE) {
        Err(ZxError::BAD_STATE) => true,
        Ok(()) => false,
        Err(e) => panic!("decommit answered {:?}", e),
    }
}

/// The RM a process serves is lent a caller's pages (`eclipse_nvctl_serve`'s
/// lender): its device pins them too. Given back, the device loses them
/// and then the kernel does. Left by a driver that dies, the kernel's pin
/// goes at once (the frontend drops the loan, not given back) and the
/// device's does not: it may still be reading and writing them, so they
/// stay pinned until it has been reset.
#[cfg(target_arch = "x86_64")]
#[test]
fn pages_lent_to_a_driver_that_dies_stay_pinned_until_its_device_is_reset() {
    let window = a_window();
    let index = a_reserved_disk(a_paddr(), 0x200, Transport::VirtioMmio, Some(window));
    let driver = a_process();
    let mut words = [0u64; CLAIM_WORDS];
    assert_eq!(
        claim(&driver, ECLIPSE_DEVICE_VIRTIO_BLK, index, ptr(&mut words)),
        0
    );
    let lend = dev_serve::lender_for(&driver);
    let bti = || {
        driver
            .get_object::<BusTransactionInitiator>((words[0] >> 32) as u32)
            .unwrap()
    };

    // A driver that lives gives the loan back: nothing holds the pages
    // once the kernel lets go as well.
    let (vmo, pages) = a_callers_pinned_pages(2);
    let first = pages.phys[0] as usize;
    let loan = lend(&pages).expect("lent to the device it holds");
    assert!(bti().pins_cover(first, PAGE_SIZE), "the device's own pin");
    loan.give_back();
    assert!(!bti().pins_cover(first, PAGE_SIZE));
    assert!(still_pinned(&vmo, 2), "the kernel's pin outlasts the loan");
    drop(pages);
    assert!(!still_pinned(&vmo, 2));

    // A driver that is gone gives nothing back. What the frontend does of
    // its loans then (`remote::gone`): both halves dropped, the kernel's
    // pin first.
    let (vmo, pages) = a_callers_pinned_pages(2);
    let first = pages.phys[0] as usize;
    let loan = lend(&pages).expect("lent to the device it holds");
    drop((pages, loan));
    assert!(
        bti().pins_cover(first, PAGE_SIZE),
        "a loan dropped ungiven took the device's pin with it"
    );
    assert!(
        still_pinned(&vmo, 2),
        "pages a running device may write were let go"
    );

    driver.exit(0);
    eventually("the pages are let go", || {
        // Looked at in this order: a device seen running here was running
        // when the pages were last pinned.
        let stopped = status_of(window) == 0;
        let pinned = still_pinned(&vmo, 2);
        assert!(
            pinned || stopped,
            "the pages were unpinned under a device that had not been reset"
        );
        !pinned
    });
    let device = udev::find(udev::VIRTIO_BLK, index).unwrap();
    eventually("the device is released", || !device.is_claimed());
}

/// The same loan, of a driver whose device the kernel has no way to stop:
/// the device keeps the pages for good, as it keeps what its driver pinned
/// for it, and is given to nobody else.
#[cfg(target_arch = "x86_64")]
#[test]
fn pages_lent_to_a_driver_whose_device_cannot_be_reset_stay_pinned_for_good() {
    let index = a_reserved_disk(a_paddr(), 0x200, Transport::VirtioMmio, None);
    let driver = a_process();
    let mut words = [0u64; CLAIM_WORDS];
    assert_eq!(
        claim(&driver, ECLIPSE_DEVICE_VIRTIO_BLK, index, ptr(&mut words)),
        0
    );
    let lend = dev_serve::lender_for(&driver);
    let (vmo, pages) = a_callers_pinned_pages(3);
    let loan = lend(&pages).expect("lent to the device it holds");
    drop((pages, loan));
    assert!(still_pinned(&vmo, 3));

    driver.exit(0);
    eventually("the dead driver no longer holds it", || {
        device_claim::held_by(&driver, udev::VIRTIO_BLK).is_none()
    });
    // What taking the device back does it does at once, after that: long
    // done by now.
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert!(
        udev::find(udev::VIRTIO_BLK, index).unwrap().is_claimed(),
        "a device that could not be reset was given out again"
    );
    assert!(
        still_pinned(&vmo, 3),
        "pages a device nobody stopped may write were let go"
    );
}

/// A process that holds no device has nothing to lend to: the escape
/// fails, as one whose pages cannot be pinned.
#[cfg(target_arch = "x86_64")]
#[test]
fn pages_are_not_lent_to_a_process_that_holds_no_device() {
    let nobody = a_process();
    let (vmo, pages) = a_callers_pinned_pages(1);
    assert!(dev_serve::lender_for(&nobody)(&pages).is_none());
    drop(pages);
    assert!(!still_pinned(&vmo, 1));
}

// ---- the allowlist, by name -------------------------------------------

/// The generated table of Zircon numbers, `NAME = n,` per line.
fn zircon_numbers() -> Vec<(&'static str, u32)> {
    include_str!("../../../zircon-syscall/src/consts.rs")
        .lines()
        .filter_map(|line| {
            let (name, n) = line.trim().trim_end_matches(',').split_once(" = ")?;
            Some((name, n.parse().ok()?))
        })
        .collect()
}

#[test]
fn the_gateway_lets_through_exactly_the_syscalls_its_comment_names() {
    // The comments in `zircon_gateway_allows` name these; the numbers there
    // are bare, and a renumbered table would let something else through.
    let mut allowed: Vec<&str> = alloc::vec![
        "CHANNEL_CALL_ETC_NORETRY",
        "CHANNEL_CALL_NORETRY",
        "CHANNEL_CREATE",
        "CHANNEL_READ",
        "CHANNEL_READ_ETC",
        "CHANNEL_WRITE",
        "CHANNEL_WRITE_ETC",
        "EVENT_CREATE",
        "EVENTPAIR_CREATE",
        "FIFO_CREATE",
        "FIFO_READ",
        "FIFO_WRITE",
        "HANDLE_CLOSE",
        "HANDLE_CLOSE_MANY",
        "HANDLE_DUPLICATE",
        "HANDLE_REPLACE",
        "OBJECT_GET_INFO",
        "OBJECT_SIGNAL",
        "OBJECT_SIGNAL_PEER",
        "OBJECT_WAIT_ASYNC",
        "OBJECT_WAIT_MANY",
        "OBJECT_WAIT_ONE",
        "PORT_CANCEL",
        "PORT_CANCEL_KEY",
        "PORT_CREATE",
        "PORT_QUEUE",
        "PORT_WAIT",
        "SOCKET_CREATE",
        "SOCKET_READ",
        "SOCKET_SET_DISPOSITION",
        "SOCKET_WRITE",
        "SOCKET_SHUTDOWN",
        "TIMER_CANCEL",
        "TIMER_CREATE",
        "TIMER_SET",
        "VMO_CREATE",
        "VMO_CREATE_CHILD",
        "VMO_GET_SIZE",
        "VMO_READ",
        "VMO_SET_SIZE",
        "VMO_WRITE",
        "BTI_PIN",
        "BTI_RELEASE_QUARANTINE",
        "PMT_UNPIN",
        "VMO_CREATE_CONTIGUOUS",
        "VMO_SET_CACHE_POLICY",
        "VMO_OP_RANGE",
        "INTERRUPT_ACK",
        "INTERRUPT_BIND",
        "INTERRUPT_DESTROY",
        "INTERRUPT_WAIT",
    ];
    allowed.sort_unstable();
    let table = zircon_numbers();
    assert!(
        table.len() > 150,
        "the table did not parse: {} rows",
        table.len()
    );
    let mut passed: Vec<&str> = table
        .iter()
        .filter(|(_, n)| zircon_gateway_allows(*n))
        .map(|(name, _)| *name)
        .collect();
    passed.sort_unstable();
    assert_eq!(passed, allowed);
    // Nor anything past the table but below the extensions.
    let known: Vec<u32> = table.iter().map(|(_, n)| *n).collect();
    for n in 0..ECLIPSE_GATEWAY_EXT {
        if !known.contains(&n) {
            assert!(
                !zircon_gateway_allows(n),
                "{} names no syscall and passes",
                n
            );
        }
    }
}

#[test]
fn an_nvidia_gpu_s_holder_reaches_its_bars_and_only_the_config_registers_a_driver_may_write() {
    use super::device_pci::{ECLIPSE_DEVICE_PCI_FN, OP_BAR, OP_BAR_LEN, OP_CONFIG_WRITE, OP_PLACE};
    // The only test that names a reservation: NVIDIA GPUs are left to
    // userspace only when asked for.
    udev::set_reservation(Some("nvidia@0"), false);
    let regs = a_paddr();
    let aperture = a_paddr();
    let mut bars = [(0, 0); 6];
    bars[0] = (regs, 0x10_0000);
    bars[1] = (aperture, 0x10_0000);
    let place = udev::PciPlace {
        bus: 1,
        device: 2,
        function: 1,
        bars,
        ..udev::PciPlace::default()
    };
    assert!(udev::reserve_pci_fn(
        udev::NVIDIA,
        true,
        0x10de_1e89,
        place,
        regs,
        0x10_0000,
        || Wiring::default()
    ));
    let driver = a_process();
    let other = a_process();
    let kind = device_claim::ECLIPSE_DEVICE_NVIDIA;
    let pci = |proc: &Arc<Process>, op: usize, a: usize, b: usize, c: usize| {
        call(proc, ECLIPSE_DEVICE_PCI_FN, [kind, 0, op, a, b, c])
    };
    // Not claimed yet: nobody's.
    assert_eq!(pci(&driver, OP_BAR, 1, 0, 0), zx(ZxError::ACCESS_DENIED));
    let mut words = [0u64; CLAIM_WORDS];
    assert_eq!(claim(&driver, kind, 0, ptr(&mut words)), 0);
    assert_eq!(words[4], 0x10de_1e89, "the claim says which GPU it is");
    assert_eq!(pci(&other, OP_BAR, 1, 0, 0), zx(ZxError::ACCESS_DENIED));
    // BAR 1, write-combining: a VMO of its memory.
    let handle = pci(&driver, OP_BAR, 1, 1, 0);
    assert!(handle > 0, "{}", handle);
    let vmo = driver
        .get_object_with_rights::<VmObject>(handle as u32, Rights::MAP)
        .unwrap();
    assert_eq!(vmo.len(), 0x10_0000);
    // A BAR it does not have, and an unknown cache choice.
    assert_eq!(pci(&driver, OP_BAR, 2, 0, 0), zx(ZxError::OUT_OF_RANGE));
    assert_eq!(pci(&driver, OP_BAR, 6, 0, 0), zx(ZxError::OUT_OF_RANGE));
    assert_eq!(pci(&driver, OP_BAR, 0, 2, 0), zx(ZxError::INVALID_ARGS));
    // Where the function is, and how long each BAR is: what its driver
    // cannot find out by sizing the BARs itself.
    assert_eq!(pci(&driver, OP_PLACE, 0, 0, 0), 1 << 8 | 2 << 3 | 1);
    assert_eq!(pci(&driver, OP_BAR_LEN, 1, 0, 0), 0x10_0000);
    assert_eq!(pci(&driver, OP_BAR_LEN, 2, 0, 0), 0);
    assert_eq!(pci(&driver, OP_BAR_LEN, 6, 0, 0), zx(ZxError::OUT_OF_RANGE));
    assert_eq!(pci(&other, OP_PLACE, 0, 0, 0), zx(ZxError::ACCESS_DENIED));
    // The registers that place the function are the kernel's: refused
    // before anything reaches the bus.
    for (offset, width) in [(0x00, 4), (0x10, 4), (0x14, 2), (0x30, 4), (0x0e, 1)] {
        assert_eq!(
            pci(&driver, OP_CONFIG_WRITE, offset, width, 0),
            zx(ZxError::ACCESS_DENIED),
            "a write at {:#x}",
            offset
        );
    }
    assert_eq!(
        pci(&driver, OP_CONFIG_WRITE, 0x41, 2, 0),
        zx(ZxError::OUT_OF_RANGE)
    );
    assert_eq!(
        pci(&driver, OP_CONFIG_WRITE, 0x100, 4, 0),
        zx(ZxError::OUT_OF_RANGE)
    );
    assert_eq!(pci(&driver, 9, 0, 0, 0), zx(ZxError::INVALID_ARGS));
    // The functions it does not hold: read for a holder, and a bridge
    // above its own written for it. Refused before anything reaches the
    // bus for anybody else, and for a place, a width or a value that is
    // none.
    use super::device_pci::{OP_BRIDGE_CONTROL, OP_CONFIG_READ_AT, OP_RESTORE_BARS};
    let port = 0x16 << 8;
    for op in [OP_CONFIG_READ_AT, OP_BRIDGE_CONTROL, OP_RESTORE_BARS] {
        assert_eq!(
            pci(&other, op, port, 0, 4),
            zx(ZxError::ACCESS_DENIED),
            "op {} for a process that holds nothing",
            op
        );
    }
    for op in [OP_CONFIG_READ_AT, OP_BRIDGE_CONTROL] {
        assert_eq!(
            pci(&driver, op, 0x1_0000, 0, 4),
            zx(ZxError::INVALID_ARGS),
            "op {} at a place above every bus",
            op
        );
    }
    assert_eq!(
        pci(&driver, OP_CONFIG_READ_AT, port, 1, 2),
        zx(ZxError::OUT_OF_RANGE)
    );
    assert_eq!(
        pci(&driver, OP_CONFIG_READ_AT, port, 0x100, 4),
        zx(ZxError::OUT_OF_RANGE)
    );
    assert_eq!(
        pci(&driver, OP_BRIDGE_CONTROL, port, 0x1_0000, 0),
        zx(ZxError::INVALID_ARGS),
        "Bridge Control is 16 bits"
    );
    the_gem_table_takes_a_gpu_holder_at_its_word_on_its_own(&driver, &other, &words, aperture);
}

/// `eclipse_gem`, for the holder of a GPU (`udrv-nvidia`): its own handles,
/// its own memory, and nothing of the table once it is gone.
fn the_gem_table_takes_a_gpu_holder_at_its_word_on_its_own(
    driver: &Arc<Process>,
    other: &Arc<Process>,
    claim: &[u64; CLAIM_WORDS],
    aperture: usize,
) {
    use super::gem_serve::ECLIPSE_GEM;
    use kernel_hal::drivers::scheme::gem_mmap::{self, wire};
    use zircon_object::dev::{BusTransactionInitiator, IommuPerms};
    let mut out = [0u64; 4];
    let at = ptr(&mut out);
    let gem = |proc: &Arc<Process>, op: u32, a: u64, b: u64, c: u64, d: u64, out: usize| {
        call(
            proc,
            ECLIPSE_GEM,
            [
                op as usize,
                a as usize,
                b as usize,
                c as usize,
                d as usize,
                out,
            ],
        )
    };
    // Only a GPU's holder.
    assert_eq!(
        gem(other, wire::SLICE, 0, 0, 0, 0, at),
        zx(ZxError::ACCESS_DENIED)
    );
    assert_eq!(gem(driver, wire::SLICE, 0, 0, 0, 0, at), 0);
    let (base, end) = (out[0] as u32, out[1] as u32);
    assert!(base >= gem_mmap::DRIVER_HANDLE_BASE && end > base);
    // Memory it pinned through its GPU's initiator.
    let bti = (claim[0] >> 32) as u32;
    let bti = driver.get_object::<BusTransactionInitiator>(bti).unwrap();
    let vmo = VmObject::new_contiguous(2, kernel_hal::PAGE_SIZE.trailing_zeros() as usize).unwrap();
    let pmt = bti
        .pin(vmo, 0, 2 * kernel_hal::PAGE_SIZE, IommuPerms::PERM_READ)
        .unwrap();
    let phys = pmt.encode_addrs(false, true).unwrap()[0] as u64;
    let h = base as u64;
    let page = kernel_hal::PAGE_SIZE as u64;
    assert_eq!(gem(driver, wire::REGISTER, h, phys, 2 * page, 7, 0), 0);
    // Not past its end, nor memory it did not pin, nor another card's handle.
    assert_eq!(
        gem(driver, wire::REGISTER, h + 1, phys, 3 * page, 7, 0),
        zx(ZxError::ACCESS_DENIED)
    );
    assert_eq!(
        gem(driver, wire::REGISTER, h + 1, phys + 2 * page, page, 7, 0),
        zx(ZxError::ACCESS_DENIED)
    );
    assert_eq!(
        gem(driver, wire::REGISTER, base as u64 - 1, phys, page, 7, 0),
        zx(ZxError::ACCESS_DENIED)
    );
    // Its BAR is device memory, whatever the driver calls it. The kernel
    // reads such an object where it is, through its own window, so it maps
    // that first and takes no object it cannot map: here no bus scan has
    // left it a mapper yet.
    use kernel_hal::drivers::user::window;
    assert_eq!(
        gem(driver, wire::REGISTER, h + 2, aperture as u64, page, 7, 0),
        zx(ZxError::NO_RESOURCES)
    );
    assert!(!gem_mmap::is_device_memory(base + 2));
    assert_eq!(gem_mmap::lookup(base + 2), None);
    // Asked first, the kernel says so, and the driver places the object in
    // host memory instead. Only of its own BAR: not of what it pinned,
    // which is no device memory, nor of anyone else's.
    let window_onto = |phys: u64| gem(driver, wire::WINDOW, phys, page, 0, 0, 0);
    assert_eq!(window_onto(aperture as u64), 0);
    assert_eq!(window_onto(phys), zx(ZxError::ACCESS_DENIED));
    assert_eq!(window_onto(phys + 2 * page), zx(ZxError::ACCESS_DENIED));
    assert_eq!(
        gem(other, wire::WINDOW, aperture as u64, page, 0, 0, 0),
        zx(ZxError::ACCESS_DENIED)
    );
    // A mapper for this BAR alone: it stays kept, and every function the
    // other tests reserve is reached through it (`window::reach`).
    struct AtItsAlias(core::ops::Range<usize>);
    impl window::IoMapper for AtItsAlias {
        fn query_or_map(&self, paddr: usize, _size: usize) -> Option<usize> {
            self.0
                .contains(&paddr)
                .then(|| kernel_hal::mem::phys_to_virt(paddr))
        }
    }
    let bar = aperture..aperture + kernel_hal::PAGE_SIZE;
    let mapper: Arc<dyn window::IoMapper> = Arc::new(AtItsAlias(bar));
    window::keep_mapper(&mapper);
    assert_eq!(window_onto(aperture as u64), 1);
    assert_eq!(
        gem(driver, wire::REGISTER, h + 2, aperture as u64, page, 7, 0),
        0
    );
    assert!(gem_mmap::is_device_memory(base + 2));
    // The kernel's table has them: what mmap and PRIME read.
    assert_eq!(gem_mmap::lookup(base), Some((phys, 2 * page)));
    assert_eq!(gem(driver, wire::LOOKUP, h, 0, 0, 0, at), 0);
    assert_eq!(out[..2], [phys, 2 * page]);
    assert_eq!(gem(driver, wire::ADD_REF, h, 8, 0, 0, 0), 2);
    assert_eq!(gem(driver, wire::HOLDS, h, 8, 0, 0, 0), 1);
    assert_eq!(gem(driver, wire::DEC_REF, h, 8, 0, 0, 0), 3 + 1);
    let mut list = [0u64; 4];
    assert_eq!(gem(driver, wire::HOLDERS, h, 0, 0, 4, ptr(&mut list)), 1);
    assert_eq!(list[0], 7);
    assert_eq!(
        gem(driver, wire::LOOKUP_BY_PHYS_WITHIN, phys + 16, 0, 0, 0, 0),
        h as isize
    );
    the_gem_table_holds_the_memory_of_a_gpu_holder_s_objects(driver, &bti, base, &gem);
    let left = the_syncobj_table_reads_only_a_gpu_holder_s_own_memory(driver, other, phys);
    // Gone: its objects leave the table.
    driver.exit(0);
    eventually("its objects leave the table", || {
        gem_mmap::lookup(base).is_none()
    });
    assert!(!gem_mmap::is_device_memory(base + 2));
    // And the fence it left in flight is let go.
    use kernel_hal::drivers::scheme::syncobj;
    eventually("its fence is abandoned", || syncobj::query(left) == Some(1));
    syncobj::destroy(left);
}

/// An object a GPU's holder registers in host RAM: the table holds the VMO
/// it pinned it in, so whatever the driver unpins and closes, those pages
/// are nobody else's while the table names the object; the last holder
/// letting go lets them go. Memory it pinned in pieces it does not take.
fn the_gem_table_holds_the_memory_of_a_gpu_holder_s_objects(
    driver: &Arc<Process>,
    bti: &Arc<zircon_object::dev::BusTransactionInitiator>,
    base: u32,
    gem: &dyn Fn(&Arc<Process>, u32, u64, u64, u64, u64, usize) -> isize,
) {
    use kernel_hal::drivers::scheme::gem_mmap::{self, wire, DecRef};
    use zircon_object::dev::IommuPerms;
    let page = kernel_hal::PAGE_SIZE as u64;
    let pinned = |vmo: &Arc<VmObject>| {
        let pmt = bti
            .pin(vmo.clone(), 0, kernel_hal::PAGE_SIZE, IommuPerms::PERM_READ)
            .unwrap();
        let phys = pmt.encode_addrs(false, false).unwrap()[0] as u64;
        (pmt, phys)
    };
    let contiguous =
        || VmObject::new_contiguous(1, kernel_hal::PAGE_SIZE.trailing_zeros() as usize).unwrap();
    let h = base as u64 + 3;
    // Registered, then unpinned and closed by the driver: still there.
    let vmo = contiguous();
    let alive = Arc::downgrade(&vmo);
    let (pmt, phys) = pinned(&vmo);
    assert_eq!(gem(driver, wire::REGISTER, h, phys, page, 7, 0), 0);
    assert_eq!(gem_mmap::kept_count(h as u32), Some(1));
    pmt.unpin();
    drop((pmt, vmo));
    assert!(alive.upgrade().is_some(), "freed under the table");
    // A framebuffer's reference outlives the creator's close.
    assert_eq!(gem_mmap::add_ref(h as u32, u64::MAX), Some(2));
    assert_eq!(gem(driver, wire::DEC_REF, h, 7, 0, 0, 0), 3 + 1);
    assert!(alive.upgrade().is_some(), "freed under a holder");
    assert_eq!(gem_mmap::dec_ref(h as u32, u64::MAX), DecRef::Freed);
    assert!(alive.upgrade().is_none(), "kept past its last holder");
    // Dropped whoever holds it: kept for good, as the driver's pins are
    // once it is gone.
    let vmo = contiguous();
    let alive = Arc::downgrade(&vmo);
    let (pmt, phys) = pinned(&vmo);
    assert_eq!(gem(driver, wire::REGISTER, h, phys, page, 7, 0), 0);
    pmt.unpin();
    drop((pmt, vmo));
    assert_eq!(gem(driver, wire::UNREGISTER, h, 0, 0, 0, 0), 1);
    assert_eq!(gem_mmap::lookup(h as u32), None);
    assert!(alive.upgrade().is_some(), "freed under whoever held it");
    assert_eq!(gem(driver, wire::UNREGISTER, h, 0, 0, 0, 0), 0);
    // Pinned, but not in a contiguous VMO: nothing the table could hold.
    let paged = VmObject::new_paged(1);
    let (pmt, phys) = pinned(&paged);
    assert_eq!(
        gem(driver, wire::REGISTER, h, phys, page, 7, 0),
        zx(ZxError::ACCESS_DENIED)
    );
    assert_eq!(gem_mmap::lookup(h as u32), None);
    pmt.unpin();
}

/// `eclipse_syncobj`, for the holder of a GPU: fences in memory it pinned,
/// on the kernel's syncobjs, and its own channels told apart from every
/// other driver's. What it leaves in flight: the handle of a fence that
/// never lands.
fn the_syncobj_table_reads_only_a_gpu_holder_s_own_memory(
    driver: &Arc<Process>,
    other: &Arc<Process>,
    phys: u64,
) -> u32 {
    use super::syncobj_serve::ECLIPSE_SYNCOBJ;
    use kernel_hal::drivers::scheme::syncobj::{self, wire};
    let sync = |proc: &Arc<Process>, op: u32, inp: &[u64], out: &mut [u64]| {
        call(
            proc,
            ECLIPSE_SYNCOBJ,
            [
                op as usize,
                inp.as_ptr() as usize,
                inp.len(),
                out.as_mut_ptr() as usize,
                out.len(),
                0,
            ],
        )
    };
    let page = kernel_hal::PAGE_SIZE as u64;
    let zone = kernel_hal::mem::phys_to_virt(phys as usize + 64) as *mut u32;
    // SAFETY: the driver's pinned page, which the test writes as the GPU
    // would.
    let land = |v: u32| unsafe { core::ptr::write_volatile(zone, v) };
    land(0);
    let h = syncobj::create(false);
    let attach = |proc: &Arc<Process>, phys: u64, payload: u64, ctx: u64| {
        sync(
            proc,
            wire::ATTACH,
            &[h as u64, 1, phys, 0x1000, payload, ctx, 1],
            &mut [],
        )
    };
    // Only a GPU's holder, and only memory it pinned.
    assert_eq!(attach(other, phys + 64, 5, 3), zx(ZxError::ACCESS_DENIED));
    assert_eq!(
        attach(driver, phys + 2 * page, 5, 3),
        zx(ZxError::ACCESS_DENIED)
    );
    assert_eq!(attach(driver, phys + 66, 5, 3), zx(ZxError::ACCESS_DENIED));
    assert_eq!(
        attach(driver, phys + 64, 5, 1 << 16),
        zx(ZxError::INVALID_ARGS)
    );
    assert_eq!(attach(driver, phys + 64, 5, 3), 1);
    // Its fence, as it named it; the kernel's ctx is told apart.
    let mut out = [0u64; 8];
    assert_eq!(sync(driver, wire::PENDING_HW, &[h as u64, 1], &mut out), 1);
    assert_eq!(out[..4], [phys + 64, 0x1000, 5, 3]);
    let kernel = syncobj::pending_hw_fences(h, 1);
    assert_eq!(kernel.len(), 1);
    assert_ne!(kernel[0].3, 3, "a served ctx is never a kernel driver's");
    // Waiting is the driver's: the kernel only says whether it is over.
    let mut ready = alloc::vec![1u64];
    ready.extend(wire::waits(&[h], None));
    assert_eq!(sync(driver, wire::WAIT_READY, &ready, &mut []), 0);
    land(5);
    assert_eq!(sync(driver, wire::POLL_PENDING, &[], &mut []), 0);
    assert_eq!(sync(driver, wire::WAIT_READY, &ready, &mut []), 1);
    assert_eq!(syncobj::query(h), Some(1));
    // A line of the table, in words.
    let mut line = [0u64; 8];
    let len = sync(driver, wire::DESCRIBE, &wire::waits(&[h], None), &mut line);
    assert!(len > 0);
    let text = wire::bytes_of_words(&line, len as usize);
    assert!(core::str::from_utf8(&text).unwrap().contains("/1"));
    // A fence the card it serves names: read where the kernel maps it, on
    // the same channel as the driver's own, and never in another's memory.
    let served = super::syncobj_serve::served_fence(driver, phys + 64, 3);
    assert_eq!(
        served,
        Some((
            kernel_hal::mem::phys_to_virt(phys as usize + 64),
            kernel[0].3
        ))
    );
    assert_eq!(
        super::syncobj_serve::served_fence(driver, phys + 2 * page, 3),
        None
    );
    assert_eq!(
        super::syncobj_serve::served_fence(other, phys + 64, 3),
        None
    );
    // A submission the driver refused releases what it was to signal, as
    // failed, in the kernel's table: the driver's own table is empty, and
    // a `fail_point` answered there released no one.
    let t = syncobj::create(false);
    assert_eq!(
        sync(other, wire::FAIL, &[t as u64, 4, 0], &mut []),
        zx(ZxError::ACCESS_DENIED)
    );
    assert_eq!(sync(driver, wire::FAIL, &[t as u64, 4, 0], &mut []), 1);
    assert_eq!(syncobj::query(t), Some(4));
    assert!(syncobj::reached_by_timeout(&[t], Some(&[4])));
    assert_eq!(sync(driver, wire::FAIL, &[0xdead_0000, 1, 1], &mut []), 0);
    assert_eq!(
        sync(driver, wire::FAIL, &[t as u64, 4], &mut []),
        zx(ZxError::INVALID_ARGS)
    );
    syncobj::destroy(t);
    // One more, that never lands: the driver dies first.
    land(0);
    syncobj::reset(h);
    assert_eq!(attach(driver, phys + 64, 9, 3), 1);
    assert_eq!(syncobj::query(h), Some(0));
    h
}

/// `lsusb` listed nothing on a machine with five xHCI controllers and a
/// keyboard on one: `udrv-xhci` names its bus in `/sys/bus/usb` after the
/// controller's PCI place, asks for it with `OP_PLACE`, and got
/// `NOT_SUPPORTED`, because an xHCI's claim carries only its window and not
/// the whole function. Where it sits is the bus's own record of the function
/// whose BAR holds that window, and its holder is told; nothing else of the
/// function comes with it.
#[test]
fn an_xhci_s_holder_is_told_where_its_controller_sits() {
    use super::device_pci::{ECLIPSE_DEVICE_PCI_FN, OP_BAR, OP_CONFIG_READ, OP_PLACE};
    udev::leave_xhci(None, true);
    let bar = a_paddr();
    let mut bars = [(0, 0); 6];
    bars[0] = (bar, 0x1_0000);
    udev::record_pci_function(udev::PciPlace {
        bus: 0x17,
        device: 0,
        function: 2,
        bars,
        id: 0x10de_1ad8,
        class: 0x0c_0330,
    });
    assert!(udev::reserve_pci_if(
        udev::XHCI,
        true,
        0x10de_1ad8,
        bar,
        0x1_0000,
        || Wiring {
            irq: None,
            vaddr: Some(a_window()),
        }
    ));
    let index = (0..4096)
        .find(|&i| udev::find(udev::XHCI, i).is_some_and(|d| d.paddr == bar))
        .expect("the controller just reserved");
    let kind = device_claim::ECLIPSE_DEVICE_XHCI;
    let driver = a_process();
    let other = a_process();
    let pci = |proc: &Arc<Process>, op: usize| {
        call(proc, ECLIPSE_DEVICE_PCI_FN, [kind, index, op, 0, 1, 0])
    };
    assert_eq!(pci(&driver, OP_PLACE), zx(ZxError::ACCESS_DENIED));
    let mut words = [0u64; CLAIM_WORDS];
    assert_eq!(claim(&driver, kind, index, ptr(&mut words)), 0);
    assert_eq!(pci(&driver, OP_PLACE), 0x17 << 8 | 2);
    assert_eq!(pci(&other, OP_PLACE), zx(ZxError::ACCESS_DENIED));
    // The place is all: the function's BARs and configuration space stay
    // with the claims that hand over the whole of it.
    assert_eq!(pci(&driver, OP_BAR), zx(ZxError::NOT_SUPPORTED));
    assert_eq!(pci(&driver, OP_CONFIG_READ), zx(ZxError::NOT_SUPPORTED));
}
