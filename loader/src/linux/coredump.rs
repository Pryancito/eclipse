//! The dying thread's half of a core dump (`vfs_coredump`).
//!
//! A thread whose signal's default action is "core" claims the dump, kills
//! its siblings and holds them parked with their registers
//! (`coredump_wait`), writes the dump where `core_pattern` says -- a file,
//! a `|` helper's stdin or an `@` unix socket -- and only then lets the
//! process die, with `WCOREDUMP` in its status once the dump started.

use super::*;

mod umh;
use core::time::Duration;
use linux_object::coredump::{
    self as cd, collect,
    emit::{CoreSink, Emitter},
    pattern::{self, Corename},
    proto, Dumped,
};
use linux_object::fs::{FileLike, SeekFrom};
use linux_object::net::{RecvFlags, Socket, SocketType, UnixSocketState};

/// How long the dumper waits for its siblings to park: a thread that never
/// comes (stuck in the kernel) must not keep the dump from being written.
const HOLD_PATIENCE: Duration = Duration::from_secs(2);

/// Whether `signal`, about to be taken with its default action, dumps core.
pub(super) fn takes(thread: &CurrentThread, signal: Signal) -> bool {
    cd::dumps_core(signal)
        && thread.proc().id() != INIT_PID
        && thread
            .proc()
            .try_linux()
            .is_some_and(|lp| lp.signal_action(signal).handler == SIG_DFL)
}

/// A fault signal that `force_fault_signal` cannot deliver and that dumps
/// core: set back to its default, so that the run loop takes it and dumps.
pub(super) fn forced(thread: &CurrentThread, signal: Signal) -> bool {
    let proc = thread.proc();
    if !cd::dumps_core(signal) || proc.id() == INIT_PID {
        return false;
    }
    let Some(lp) = proc.try_linux() else {
        return false;
    };
    let mut action = lp.signal_action(signal);
    if action.handler != SIG_DFL {
        action.handler = SIG_DFL;
        lp.set_signal_action(signal, action);
    }
    true
}

/// A sibling on its way out of the run loop: wait here, with its registers,
/// while the dump is written.
pub(super) async fn park(thread: &CurrentThread) {
    let Some(lp) = thread.proc().try_linux() else {
        return;
    };
    if !lp.core.is_dumping() {
        return;
    }
    let ctx = thread.with_context(|c| *c).ok();
    lp.core.park(thread.id(), ctx).await;
}

/// Whether the dumper was killed (`dump_interrupted`).
fn interrupted(thread: &Arc<Thread>) -> bool {
    thread.state() == ThreadState::Dying || linux_object::process::fatal_signal_pending(thread)
}

/// Dump core for `signal` and kill the process. The context goes back to
/// the run loop, which finds the thread dying.
pub(super) async fn dump(
    thread: &CurrentThread,
    ctx: Box<UserContext>,
    signal: Signal,
    info: SigInfo,
) -> Box<UserContext> {
    let proc = thread.proc().clone();
    let lp = proc.linux();
    if !lp.core.claim(thread.id(), &ctx) {
        // Another thread dumps: this one is held like the rest.
        return ctx;
    }
    hold_siblings(&proc, thread.id()).await;
    let started = write(thread, &proc, signal, &info).await;
    let me: Arc<Thread> = thread.inner();
    let code = if started && !interrupted(&me) {
        linux_object::process::exit_code_killed_by_core(signal as u8)
    } else {
        linux_object::process::exit_code_killed_by(signal as u8)
    };
    error!(
        "[exit] pid={} ({}) killed by signal {:?}{}",
        proc.id(),
        proc.name(),
        signal,
        if started { " (core dumped)" } else { "" }
    );
    proc.exit(code);
    lp.core.finish();
    ctx
}

/// `zap_threads` + `coredump_wait`: kill every other thread and wait for
/// each to park or be gone.
async fn hold_siblings(proc: &Arc<Process>, me: KoID) {
    let lp = proc.linux();
    let siblings: Vec<Arc<Thread>> = proc
        .threads()
        .into_iter()
        .filter(|t| t.id() != me)
        .collect();
    for t in &siblings {
        zircon_object::task::Task::kill(t.as_ref());
    }
    let deadline = kernel_hal::timer::timer_now() + HOLD_PATIENCE;
    loop {
        let waiting = siblings
            .iter()
            .any(|t| t.state() != ThreadState::Dead && !lp.core.holds(t.id()));
        let now = kernel_hal::timer::timer_now();
        if !waiting || now >= deadline {
            return;
        }
        lp.core
            .wait_parked((now + Duration::from_millis(5)).min(deadline))
            .await;
    }
}

/// Write the dump. `true` once it started (`COREDUMP_STATE_STARTED`): the
/// notes were gathered for a target that took them, or a socket server
/// said it would dump the process itself.
async fn write(
    thread: &CurrentThread,
    proc: &Arc<Process>,
    signal: Signal,
    info: &SigInfo,
) -> bool {
    let lp = proc.linux();
    let dumpable = lp.dumpable();
    if dumpable == 0 {
        return false;
    }
    let names = collect::Names::of(proc, thread.id(), signal as i32);
    let Some(corename) = pattern::parse(&cd::core_pattern(), &names.specifiers()) else {
        return false;
    };
    let me: Arc<Thread> = thread.inner();
    let dumped = Dumped {
        mask: cd::coredump_mask_of(dumpable) | cd::PIDFD_COREDUMPED,
        signal: signal as u32,
        code: info.code.0,
        tid: thread.id(),
    };
    let task_types = lp.coredump_filter() as u64;
    let rlimit = collect::core_limit(proc).cur;
    match corename {
        Corename::File(path) => {
            // `binfmt->min_coredump`: not even the headers fit.
            if rlimit < 4096 {
                return false;
            }
            let syscall = linux_syscall::Syscall {
                thread,
                thread_fn,
                syscall_entry: kernel_hal::context::syscall_entry as *const () as usize,
            };
            let Some(file) = syscall.open_core_file(&path) else {
                warn!("[coredump] pid={}: cannot open {:?}", proc.id(), path);
                return false;
            };
            let mut sink = FileSink { file, thread: me };
            kernel_dump(proc, &mut sink, rlimit, false, false, task_types, info).await;
            true
        }
        Corename::Socket { path, request } => {
            let sock = UnixSocketState::new();
            sock.set_socket_type(SocketType::SOCK_STREAM);
            lp.core.note_dumped(dumped);
            let connected = linux_object::process::killable_on(
                &me,
                UnixSocketState::connect_stream(&sock, &path),
            )
            .await;
            if !matches!(connected, Some(Ok(()))) {
                warn!(
                    "[coredump] pid={}: socket {:?}: {:?}",
                    proc.id(),
                    path,
                    connected
                );
                return false;
            }
            let mut sink = SockSink {
                sock: sock.clone(),
                thread: me.clone(),
            };
            let mut mask = proto::COREDUMP_KERNEL;
            let mut types = task_types;
            if request {
                match handshake(&mut sink, task_types).await {
                    Some(a) => {
                        mask = a.mask;
                        types = a.memory_types;
                    }
                    None => return false,
                }
            }
            if mask & proto::COREDUMP_REJECT != 0 {
                return false;
            }
            let mut started = false;
            if mask & proto::COREDUMP_KERNEL != 0 {
                let records = mask & proto::COREDUMP_RECORDS != 0;
                let sparse = mask & proto::COREDUMP_SPARSE != 0;
                kernel_dump(proc, &mut sink, u64::MAX, records, sparse, types, info).await;
                started = true;
            }
            let _ = Socket::shutdown(&*sock, 1);
            if mask & proto::COREDUMP_USERSPACE != 0 {
                started = true;
            }
            if mask & proto::COREDUMP_WAIT != 0 {
                // `coredump_sock_wait`: until the server closes its end.
                let mut b = [0u8; 1];
                let _ = linux_object::process::killable_on(&me, Socket::read(&*sock, &mut b)).await;
            }
            started
        }
        Corename::Pipe { argv, pidfd } => {
            if rlimit == 1 {
                // The helper's own crash (`umh_coredump_setup` set it to 1).
                return false;
            }
            let Some(_slot) = cd::PipeSlot::take() else {
                return false;
            };
            lp.core.note_dumped(dumped);
            let Some((file, helper)) = umh::start(argv, pidfd.then_some(proc)) else {
                warn!("[coredump] pid={}: core pattern helper failed", proc.id());
                return false;
            };
            let mut sink = PipeSink {
                file,
                thread: me.clone(),
            };
            kernel_dump(proc, &mut sink, u64::MAX, false, false, task_types, info).await;
            drop(sink);
            // `wait_for_dump_helpers`, with `core_pipe_limit` set.
            if cd::core_pipe_limit() != 0 {
                let helper: Arc<dyn zircon_object::object::KernelObject> = helper;
                let done = helper.wait_signal(zircon_object::object::Signal::PROCESS_TERMINATED);
                let _ = linux_object::process::killable_on(&me, done).await;
            }
            true
        }
    }
}

/// The `@@` handshake (`coredump_sock_request`): send the request, take
/// the server's ack and mark it. `None` when the server chose nothing
/// usable.
async fn handshake(sink: &mut SockSink, task_types: u64) -> Option<proto::Accepted> {
    if !sink.write_all(&proto::request(task_types)).await {
        return None;
    }
    let mut size = [0u8; 4];
    if !sink.peek_exact(&mut size).await {
        return None;
    }
    let usize = match proto::ack_size(size) {
        Ok(n) => n,
        Err(mark) => {
            sink.mark(mark).await;
            return None;
        }
    };
    let mut ack = alloc::vec![0u8; usize];
    if !sink.read_exact(&mut ack).await {
        return None;
    }
    match proto::check_ack(&ack, task_types) {
        Ok(a) => sink.mark(proto::Mark::ReqAck).await.then_some(a),
        Err(Some(mark)) => {
            sink.mark(mark).await;
            None
        }
        Err(None) => None,
    }
}

/// `coredump_write` with `elf_core_dump`.
async fn kernel_dump(
    proc: &Arc<Process>,
    sink: &mut dyn CoreSink,
    limit: u64,
    records: bool,
    sparse: bool,
    memory_types: u64,
    info: &SigInfo,
) -> bool {
    let lp = proc.linux();
    let threads = lp.core.threads();
    let snap = collect::snapshot(proc, memory_types);
    let notes = collect::notes(proc, &threads, info, &snap.vmas);
    let layout = cd::elf::layout(&notes, snap.vmas.clone(), 0);
    let mut em = Emitter::new(sink, limit, records, sparse);
    let whole = cd::elf::write(&layout, &mut em, |addr, buf| snap.read(addr, buf)).await;
    if !whole {
        em.mark_truncated();
    }
    em.finish().await && whole
}

/// A regular file.
struct FileSink {
    file: Arc<dyn FileLike>,
    thread: Arc<Thread>,
}

#[async_trait::async_trait]
impl CoreSink for FileSink {
    async fn write_all(&mut self, mut buf: &[u8]) -> bool {
        while !buf.is_empty() {
            match self.file.write(buf) {
                Ok(n) if n > 0 => buf = &buf[n..],
                _ => return false,
            }
        }
        true
    }
    fn seek_forward(&mut self, n: u64) -> bool {
        self.file.seek(SeekFrom::Current(n as i64)).is_ok()
    }
    fn seekable(&self) -> bool {
        true
    }
    fn interrupted(&self) -> bool {
        interrupted(&self.thread)
    }
}

/// The kernel's end of a helper's pipe: written as a blocking writer
/// would, until the helper stops reading.
struct PipeSink {
    file: Arc<dyn FileLike>,
    thread: Arc<Thread>,
}

#[async_trait::async_trait]
impl CoreSink for PipeSink {
    async fn write_all(&mut self, mut buf: &[u8]) -> bool {
        while !buf.is_empty() {
            match self.file.write(buf) {
                Ok(n) if n > 0 => buf = &buf[n..],
                Err(linux_object::error::LxError::EAGAIN) => {
                    let room = linux_object::fs::wait_for_write_room(&self.file);
                    let waited = linux_object::process::killable_on(&self.thread, room).await;
                    if !matches!(waited, Some(Ok(()))) {
                        return false;
                    }
                }
                _ => return false,
            }
        }
        true
    }
    fn seek_forward(&mut self, _n: u64) -> bool {
        false
    }
    fn seekable(&self) -> bool {
        false
    }
    fn interrupted(&self) -> bool {
        interrupted(&self.thread)
    }
}

/// The kernel's end of a coredump socket.
struct SockSink {
    sock: Arc<UnixSocketState>,
    thread: Arc<Thread>,
}

impl SockSink {
    /// `coredump_sock_mark`.
    async fn mark(&mut self, mark: proto::Mark) -> bool {
        self.write_all(&(mark as u32).to_le_bytes()).await
    }

    /// `MSG_WAITALL`: all of `buf`, or `false` at the end of the stream.
    async fn read_exact(&mut self, buf: &mut [u8]) -> bool {
        let mut got = 0;
        while got < buf.len() {
            let read = linux_object::process::killable_on(
                &self.thread,
                self.sock.recv_msg(&mut buf[got..], RecvFlags::NONE),
            )
            .await;
            match read {
                Some((Ok(n), _, _)) if n > 0 => got += n,
                _ => return false,
            }
        }
        true
    }

    /// `MSG_PEEK | MSG_WAITALL`: the first `buf.len()` bytes, left queued.
    async fn peek_exact(&mut self, buf: &mut [u8]) -> bool {
        loop {
            let read = linux_object::process::killable_on(
                &self.thread,
                self.sock.recv_msg(buf, RecvFlags::PEEK),
            )
            .await;
            match read {
                Some((Ok(n), _, _)) if n >= buf.len() => return true,
                Some((Ok(n), _, _)) if n > 0 => {
                    kernel_hal::thread::sleep_until(
                        kernel_hal::timer::timer_now() + Duration::from_millis(1),
                    )
                    .await
                }
                _ => return false,
            }
        }
    }
}

#[async_trait::async_trait]
impl CoreSink for SockSink {
    async fn write_all(&mut self, mut buf: &[u8]) -> bool {
        while !buf.is_empty() {
            if interrupted(&self.thread) {
                return false;
            }
            match Socket::write(&*self.sock, buf, None) {
                Ok(n) if n > 0 => buf = &buf[n..],
                Ok(_) | Err(linux_object::error::LxError::EAGAIN) => {
                    let room = linux_object::process::killable_on(
                        &self.thread,
                        self.sock.wait_send_room(buf.len().min(cd::emit::CHUNK)),
                    )
                    .await;
                    if !matches!(room, Some(None) | Some(Some(Ok(())))) {
                        return false;
                    }
                }
                Err(_) => return false,
            }
        }
        true
    }
    fn interrupted(&self) -> bool {
        interrupted(&self.thread)
    }
}
