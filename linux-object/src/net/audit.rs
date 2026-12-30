//! `NETLINK_AUDIT` (`kernel/audit.c`, `kernel/auditfilter.c`): the socket an
//! audit daemon (or a test acting as one) talks to the kernel on, and the
//! records the kernel writes for it.
//!
//! What is here is what userspace asks of the kernel's audit:
//!
//! * `AUDIT_GET` / `AUDIT_SET`: on or off, and which socket is the daemon's
//!   (`AUDIT_STATUS_PID`). Records go to that socket; while there is none
//!   they wait in a short backlog, as `kauditd` holds them, for the next
//!   daemon to drain.
//! * `AUDIT_ADD_RULE` / `AUDIT_DEL_RULE` / `AUDIT_LIST_RULES`: rules. Only
//!   the exclude list (`AUDIT_FILTER_EXCLUDE`) does anything here: it is
//!   asked of every record before it is made, on the record's type
//!   (`AUDIT_MSGTYPE`), the executable of the task it is about
//!   (`AUDIT_EXE`) and its ids. The other lists are syscall auditing, which
//!   this kernel does not do: their rules are kept and listed, and change
//!   nothing.
//! * user messages (`AUDIT_USER*`, what libpam and `su` send): acked, and
//!   written down as records while audit is on.
//!
//! The records are Landlock's ([`crate::landlock`]): `AUDIT_LANDLOCK_ACCESS`
//! for a denial and `AUDIT_LANDLOCK_DOMAIN` for the domain it came from, in
//! the text `kernel/audit.c` gives them: `audit(SEC.MSEC:SERIAL): ...`.

use super::socket_address::*;
use crate::error::{LxError, LxResult};
use crate::fs::{FileLike, OpenFlags, PollEvents, PollStatus};
use crate::net::{Endpoint, Socket, SocketType, SysResult};
use crate::sync::{Event, EventBus};
use alloc::boxed::Box;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::sync::{Arc, Weak};
use alloc::vec::Vec;
use async_trait::async_trait;
use core::sync::atomic::{AtomicU32, Ordering};
use lock::Mutex;

// Needed by `impl_kobject!`
#[allow(unused_imports)]
use zircon_object::object::*;

/// `NETLINK_AUDIT`, the protocol of `socket(AF_NETLINK, _, 9)`.
pub const NETLINK_AUDIT: usize = 9;

pub const AUDIT_GET: u16 = 1000;
pub const AUDIT_SET: u16 = 1001;
pub const AUDIT_USER: u16 = 1005;
pub const AUDIT_LOGIN: u16 = 1006;
pub const AUDIT_SIGNAL_INFO: u16 = 1010;
pub const AUDIT_ADD_RULE: u16 = 1011;
pub const AUDIT_DEL_RULE: u16 = 1012;
pub const AUDIT_LIST_RULES: u16 = 1013;
pub const AUDIT_TRIM: u16 = 1014;
pub const AUDIT_MAKE_EQUIV: u16 = 1015;
pub const AUDIT_TTY_GET: u16 = 1016;
pub const AUDIT_TTY_SET: u16 = 1017;
pub const AUDIT_SET_FEATURE: u16 = 1018;
pub const AUDIT_GET_FEATURE: u16 = 1019;
/// `AUDIT_FIRST_USER_MSG ..= AUDIT_LAST_USER_MSG`.
const USER_MSG: core::ops::RangeInclusive<u16> = 1100..=1199;
/// `AUDIT_FIRST_USER_MSG2 ..= AUDIT_LAST_USER_MSG2`.
const USER_MSG2: core::ops::RangeInclusive<u16> = 2100..=2999;
/// Landlock's records.
pub const AUDIT_LANDLOCK_ACCESS: u16 = 1423;
pub const AUDIT_LANDLOCK_DOMAIN: u16 = 1424;

const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;
const NLM_F_REQUEST: u16 = 1;
const NLM_F_MULTI: u16 = 2;
const NLM_F_ACK: u16 = 4;
const NLMSG_HDRLEN: usize = 16;

const STATUS_ENABLED: u32 = 0x1;
const STATUS_FAILURE: u32 = 0x2;
const STATUS_PID: u32 = 0x4;
const STATUS_RATE_LIMIT: u32 = 0x8;
const STATUS_BACKLOG_LIMIT: u32 = 0x10;
const STATUS_BACKLOG_WAIT_TIME: u32 = 0x20;
const STATUS_LOST: u32 = 0x40;
/// `AUDIT_FEATURE_BITMAP_ALL` of what is honoured here: the backlog limit
/// and its wait time, the lost reset.
const FEATURE_BITMAP: u32 = 0x1 | 0x2 | 0x40;

const AUDIT_FILTER_EXCLUDE: u32 = 0x05;
/// `AUDIT_NR_FILTERS`.
const AUDIT_NR_FILTERS: u32 = 8;
const AUDIT_NEVER: u32 = 0;
const AUDIT_ALWAYS: u32 = 2;
const AUDIT_MAX_FIELDS: usize = 64;
const AUDIT_BITMASK_SIZE: usize = 64;
/// `sizeof(struct audit_rule_data)` without its strings.
const RULE_DATA_LEN: usize = 12 + 4 * AUDIT_BITMASK_SIZE + 3 * 4 * AUDIT_MAX_FIELDS + 4;
const AUDIT_MAX_KEY_LEN: usize = 256;

const AUDIT_PID: u32 = 0;
const AUDIT_MSGTYPE: u32 = 12;
const AUDIT_WATCH: u32 = 105;
const AUDIT_DIR: u32 = 107;
const AUDIT_FILTERKEY: u32 = 210;
const AUDIT_EXE: u32 = 112;
const AUDIT_SUBJ_USER: u32 = 13;
const AUDIT_OBJ_LEV_HIGH: u32 = 23;

const OP_BIT_MASK: u32 = 0x0800_0000;
const OP_LESS_THAN: u32 = 0x1000_0000;
const OP_GREATER_THAN: u32 = 0x2000_0000;
const OP_NOT_EQUAL: u32 = 0x3000_0000;
const OP_EQUAL: u32 = 0x4000_0000;
const OP_BIT_TEST: u32 = OP_BIT_MASK | OP_EQUAL;
const OP_LE: u32 = OP_LESS_THAN | OP_EQUAL;
const OP_GE: u32 = OP_GREATER_THAN | OP_EQUAL;
const OPERATORS: u32 = OP_EQUAL | OP_NOT_EQUAL | OP_BIT_MASK;

const CAP_AUDIT_WRITE: u32 = 29;
const CAP_AUDIT_CONTROL: u32 = 30;

/// Records a daemon socket keeps unread before the oldest is lost.
const QUEUE_MAX: usize = 8192;
/// `audit_backlog_limit`'s default: records held while no daemon reads.
const BACKLOG_LIMIT: u32 = 64;

/// One field of a rule: what it compares, how, and against what.
#[derive(Clone, PartialEq, Eq, Debug)]
struct Field {
    kind: u32,
    op: u32,
    value: u32,
    text: Option<Vec<u8>>,
}

/// A rule, as `AUDIT_ADD_RULE` gave it (`struct audit_krule`).
#[derive(Clone, PartialEq, Eq, Debug)]
struct Rule {
    list: u32,
    action: u32,
    mask: Vec<u32>,
    fields: Vec<Field>,
}

/// What a socket's reader is woken by.
struct Queue {
    msgs: Mutex<VecDeque<Vec<u8>>>,
    bus: Arc<Mutex<EventBus>>,
}

impl Queue {
    fn push(&self, msg: Vec<u8>) {
        let mut q = self.msgs.lock();
        if q.len() >= QUEUE_MAX {
            q.pop_front();
            STATE.lock().lost += 1;
        }
        q.push_back(msg);
        drop(q);
        self.bus.lock().set(Event::READABLE);
    }
}

struct State {
    enabled: u32,
    failure: u32,
    pid: u32,
    daemon: Weak<Queue>,
    rate_limit: u32,
    backlog_limit: u32,
    backlog_wait_time: u32,
    lost: u32,
    /// Records made while no daemon was there to read them.
    hold: VecDeque<Vec<u8>>,
    rules: Vec<Rule>,
    serial: u32,
}

lazy_static::lazy_static! {
    static ref STATE: Mutex<State> = Mutex::new(State {
        enabled: 0,
        failure: 1,
        pid: 0,
        daemon: Weak::new(),
        rate_limit: 0,
        backlog_limit: BACKLOG_LIMIT,
        backlog_wait_time: 60 * 1000,
        lost: 0,
        hold: VecDeque::new(),
        rules: Vec::new(),
        serial: 0,
    });
}

/// `audit_enabled`, readable without the lock: the hooks that would write a
/// record ask it first.
static ENABLED: AtomicU32 = AtomicU32::new(0);
/// Whether any exclude rule is in place (most records are then free to go).
static EXCLUDES: AtomicU32 = AtomicU32::new(0);

/// Whether audit is on (`audit_enabled`).
pub fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire) != 0
}

/// Who a record is about, for the exclude rules.
pub enum Origin {
    /// The calling task.
    Current,
    /// The kernel itself (a domain freed after its last task): no task,
    /// no executable.
    Kernel,
}

/// What the exclude rules see of a task. Read without the process's own
/// lock, which the caller may hold (a capability check runs under it): the
/// pid and the executable, from a leaf lock.
struct Task {
    pid: u32,
    exe: Option<String>,
}

fn current_task(need_exe: bool) -> Option<Task> {
    use crate::process::ProcessExt;
    let thread = kernel_hal::thread::get_current_thread()?
        .downcast::<zircon_object::task::Thread>()
        .ok()?;
    let proc = thread.proc();
    let linux = proc.try_linux()?;
    Some(Task {
        pid: proc.id() as u32,
        exe: need_exe.then(|| linux.exe_path_leaf()),
    })
}

fn compare(op: u32, left: u32, right: u32) -> bool {
    match op {
        OP_EQUAL => left == right,
        OP_NOT_EQUAL => left != right,
        OP_LESS_THAN => left < right,
        OP_LE => left <= right,
        OP_GREATER_THAN => left > right,
        OP_GE => left >= right,
        OP_BIT_MASK => left & right != 0,
        OP_BIT_TEST => left & right == right,
        _ => false,
    }
}

/// `audit_filter_rules` for the exclude list: whether every field of
/// `rule` holds for a record of type `msgtype` about `task`.
fn rule_matches(rule: &Rule, msgtype: u16, task: Option<&Task>) -> bool {
    rule.fields.iter().all(|f| match f.kind {
        AUDIT_MSGTYPE => compare(f.op, msgtype as u32, f.value),
        // `audit_exe_compare`: a record with no task, or a task with no
        // executable, is not the executable named.
        AUDIT_EXE => {
            let same = task
                .and_then(|t| t.exe.as_deref())
                .is_some_and(|e| Some(e.as_bytes()) == f.text.as_deref());
            if f.op == OP_EQUAL {
                same
            } else {
                !same
            }
        }
        AUDIT_PID => task.is_some_and(|t| compare(f.op, t.pid, f.value)),
        // The ids are under the process's lock, which a record may be
        // written under: a rule on them matches nothing here.
        _ => false,
    })
}

/// `audit_log_start` + `audit_log_end`: write a record of type `msgtype`,
/// whose text is `body`, unless an exclude rule drops it.
pub fn log(msgtype: u16, body: &str, origin: Origin) {
    let excludes = EXCLUDES.load(Ordering::Acquire) != 0;
    let task = if excludes && matches!(origin, Origin::Current) {
        current_task(true)
    } else {
        None
    };
    let now = crate::time::TimeSpec::now();
    let mut st = STATE.lock();
    if excludes {
        for rule in st.rules.iter().filter(|r| r.list == AUDIT_FILTER_EXCLUDE) {
            if rule_matches(rule, msgtype, task.as_ref()) {
                if rule.action == AUDIT_NEVER {
                    return;
                }
                break;
            }
        }
    }
    st.serial = st.serial.wrapping_add(1).max(1);
    let text = alloc::format!(
        "audit({}.{:03}:{}): {}",
        now.sec,
        now.nsec / 1_000_000,
        st.serial,
        body
    );
    // `audit_log_end`: the header's length is the text's alone, which is
    // what auditd has always read.
    let mut msg = Vec::with_capacity(NLMSG_HDRLEN + text.len());
    push_header(&mut msg, text.len() as u32, msgtype, 0, 0);
    msg.extend_from_slice(text.as_bytes());
    debug!("audit: type={} {}", msgtype, text);
    match st.daemon.upgrade() {
        Some(q) => {
            drop(st);
            q.push(msg);
        }
        None => {
            if st.hold.len() >= st.backlog_limit.max(1) as usize {
                st.hold.pop_front();
                st.lost += 1;
            }
            st.hold.push_back(msg);
        }
    }
}

/// `audit_log_untrustedstring`: the string in quotes, or in hex when it
/// holds a quote, a space or a control character.
pub fn untrusted(s: &[u8]) -> String {
    if s.iter().any(|&c| c == b'"' || !(0x21..=0x7e).contains(&c)) {
        hex(s)
    } else {
        let mut out = String::with_capacity(s.len() + 2);
        out.push('"');
        out.extend(s.iter().map(|&c| c as char));
        out.push('"');
        out
    }
}

/// `audit_log_n_hex`.
pub fn hex(s: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len() * 2);
    for &c in s {
        out.push(DIGITS[(c >> 4) as usize] as char);
        out.push(DIGITS[(c & 0xf) as usize] as char);
    }
    out
}

fn push_header(buf: &mut Vec<u8>, len: u32, ty: u16, flags: u16, seq: u32) {
    buf.extend_from_slice(&len.to_ne_bytes());
    buf.extend_from_slice(&ty.to_ne_bytes());
    buf.extend_from_slice(&flags.to_ne_bytes());
    buf.extend_from_slice(&seq.to_ne_bytes());
    buf.extend_from_slice(&0u32.to_ne_bytes());
}

fn u32_at(b: &[u8], off: usize) -> Option<u32> {
    let s = b.get(off..off + 4)?;
    Some(u32::from_ne_bytes([s[0], s[1], s[2], s[3]]))
}

fn u16_at(b: &[u8], off: usize) -> Option<u16> {
    let s = b.get(off..off + 2)?;
    Some(u16::from_ne_bytes([s[0], s[1]]))
}

/// A reply to a request: `ty` with `payload`, to the asker's `seq`.
fn reply(ty: u16, flags: u16, seq: u32, payload: &[u8]) -> Vec<u8> {
    let mut msg = Vec::with_capacity(NLMSG_HDRLEN + payload.len());
    push_header(
        &mut msg,
        (NLMSG_HDRLEN + payload.len()) as u32,
        ty,
        flags,
        seq,
    );
    msg.extend_from_slice(payload);
    while msg.len() % 4 != 0 {
        msg.push(0);
    }
    msg
}

/// `netlink_ack`: `NLMSG_ERROR` carrying `-errno` and the request's header.
fn ack(req: &[u8], errno: i32) -> Vec<u8> {
    let seq = u32_at(req, 8).unwrap_or(0);
    let mut payload = Vec::with_capacity(4 + NLMSG_HDRLEN);
    payload.extend_from_slice(&(-errno).to_ne_bytes());
    payload.extend_from_slice(&req[..NLMSG_HDRLEN]);
    reply(NLMSG_ERROR, 0, seq, &payload)
}

/// `struct audit_status` as `AUDIT_GET` answers it.
fn status_bytes(st: &State) -> Vec<u8> {
    let backlog = st.hold.len() as u32;
    let fields = [
        0,
        st.enabled,
        st.failure,
        if st.daemon.strong_count() > 0 {
            st.pid
        } else {
            0
        },
        st.rate_limit,
        st.backlog_limit,
        st.lost,
        backlog,
        FEATURE_BITMAP,
        st.backlog_wait_time,
        0,
    ];
    fields.iter().flat_map(|v| v.to_ne_bytes()).collect()
}

/// `audit_data_to_entry`: the rule a `struct audit_rule_data` describes.
fn parse_rule(data: &[u8]) -> LxResult<Rule> {
    if data.len() < RULE_DATA_LEN {
        return Err(LxError::EINVAL);
    }
    let w = |i: usize| u32_at(data, i * 4).unwrap_or(0);
    let flags = w(0);
    let action = w(1);
    let count = w(2) as usize;
    let list = flags & !0x10; // AUDIT_FILTER_PREPEND
    if list >= AUDIT_NR_FILTERS || list == 3 || (action != AUDIT_NEVER && action != AUDIT_ALWAYS) {
        return Err(LxError::EINVAL);
    }
    if count > AUDIT_MAX_FIELDS {
        return Err(LxError::EINVAL);
    }
    let mask: Vec<u32> = (0..AUDIT_BITMASK_SIZE).map(|i| w(3 + i)).collect();
    let base_fields = 3 + AUDIT_BITMASK_SIZE;
    let base_values = base_fields + AUDIT_MAX_FIELDS;
    let base_flags = base_values + AUDIT_MAX_FIELDS;
    let buflen = w(base_flags + AUDIT_MAX_FIELDS) as usize;
    let buf = &data[RULE_DATA_LEN..];
    if buflen > buf.len() {
        return Err(LxError::EINVAL);
    }
    let mut used = 0usize;
    let mut fields = Vec::with_capacity(count);
    for i in 0..count {
        let kind = w(base_fields + i);
        let value = w(base_values + i);
        let op = w(base_flags + i) & OPERATORS;
        if !matches!(
            op,
            OP_EQUAL
                | OP_NOT_EQUAL
                | OP_LESS_THAN
                | OP_LE
                | OP_GREATER_THAN
                | OP_GE
                | OP_BIT_MASK
                | OP_BIT_TEST
        ) {
            return Err(LxError::EINVAL);
        }
        let text_field = matches!(kind, AUDIT_WATCH | AUDIT_DIR | AUDIT_FILTERKEY | AUDIT_EXE)
            || (AUDIT_SUBJ_USER..=AUDIT_OBJ_LEV_HIGH).contains(&kind);
        let text = if text_field {
            let len = value as usize;
            if len > 4096 || used + len > buflen {
                return Err(LxError::EINVAL);
            }
            if kind == AUDIT_FILTERKEY && len > AUDIT_MAX_KEY_LEN {
                return Err(LxError::EINVAL);
            }
            if kind == AUDIT_EXE && op != OP_EQUAL && op != OP_NOT_EQUAL {
                return Err(LxError::EINVAL);
            }
            let t = buf[used..used + len].to_vec();
            used += len;
            Some(t)
        } else {
            None
        };
        if kind == AUDIT_MSGTYPE && list != AUDIT_FILTER_EXCLUDE && list != 6 {
            return Err(LxError::EINVAL);
        }
        fields.push(Field {
            kind,
            op,
            value,
            text,
        });
    }
    Ok(Rule {
        list,
        action,
        mask,
        fields,
    })
}

/// `audit_krule_to_data`, for `AUDIT_LIST_RULES`.
fn rule_bytes(rule: &Rule) -> Vec<u8> {
    let mut words = alloc::vec![0u32; RULE_DATA_LEN / 4];
    words[0] = rule.list;
    words[1] = rule.action;
    words[2] = rule.fields.len() as u32;
    for (i, m) in rule.mask.iter().enumerate().take(AUDIT_BITMASK_SIZE) {
        words[3 + i] = *m;
    }
    let base_fields = 3 + AUDIT_BITMASK_SIZE;
    let base_values = base_fields + AUDIT_MAX_FIELDS;
    let base_flags = base_values + AUDIT_MAX_FIELDS;
    let mut strings = Vec::new();
    for (i, f) in rule.fields.iter().enumerate() {
        words[base_fields + i] = f.kind;
        words[base_values + i] = f.value;
        words[base_flags + i] = f.op;
        if let Some(t) = &f.text {
            strings.extend_from_slice(t);
        }
    }
    words[base_flags + AUDIT_MAX_FIELDS] = strings.len() as u32;
    let mut out: Vec<u8> = words.iter().flat_map(|v| v.to_ne_bytes()).collect();
    out.extend_from_slice(&strings);
    out
}

/// Whether the caller holds `cap` (`netlink_capable` asks the sender).
fn capable(cap: u32) -> bool {
    use crate::process::ProcessExt;
    let Some(thread) = kernel_hal::thread::get_current_thread()
        .and_then(|t| t.downcast::<zircon_object::task::Thread>().ok())
    else {
        return true;
    };
    let proc = thread.proc();
    proc.try_linux().is_none_or(|l| l.capable(cap))
}

/// Whether the caller is in the initial user namespace: audit answers
/// nobody else (`audit_receive_msg`'s `ECONNREFUSED`, which libaudit takes
/// for "no audit here").
fn in_init_user_ns() -> bool {
    use crate::process::ProcessExt;
    kernel_hal::thread::get_current_thread()
        .and_then(|t| t.downcast::<zircon_object::task::Thread>().ok())
        .and_then(|t| t.proc().try_linux().map(|l| l.user_ns().is_initial()))
        .unwrap_or(true)
}

/// A `socket(AF_NETLINK, SOCK_RAW | SOCK_DGRAM, NETLINK_AUDIT)`.
pub struct AuditSocket {
    base: KObjectBase,
    queue: Arc<Queue>,
    port: AtomicU32,
    flags: Mutex<OpenFlags>,
    sock_type: SocketType,
    last_msg_flags: Mutex<i32>,
    /// `SO_RCVTIMEO` (`struct timeval`).
    rcvtimeo: Mutex<[u8; 16]>,
    sndtimeo: Mutex<[u8; 16]>,
}

impl AuditSocket {
    pub fn new(sock_type: SocketType) -> Self {
        let base = KObjectBase::new();
        let port = ((base.id % u64::from(u32::MAX)) as u32).max(1);
        AuditSocket {
            base,
            queue: Arc::new(Queue {
                msgs: Mutex::new(VecDeque::new()),
                bus: Arc::new(Mutex::new(EventBus::default())),
            }),
            port: AtomicU32::new(port),
            flags: Mutex::new(OpenFlags::RDWR),
            sock_type,
            last_msg_flags: Mutex::new(0),
            rcvtimeo: Mutex::new([0; 16]),
            sndtimeo: Mutex::new([0; 16]),
        }
    }

    fn take(&self, data: &mut [u8], consume: bool, full: bool) -> Option<usize> {
        let mut q = self.queue.msgs.lock();
        let msg = if consume {
            q.pop_front()?
        } else {
            q.front().cloned()?
        };
        if q.is_empty() {
            self.queue.bus.lock().clear(Event::READABLE);
        }
        drop(q);
        let n = msg.len().min(data.len());
        data[..n].copy_from_slice(&msg[..n]);
        *self.last_msg_flags.lock() = if msg.len() > data.len() { 0x20 } else { 0 };
        Some(if full { msg.len() } else { n })
    }

    async fn receive(&self, data: &mut [u8], consume: bool, full: bool) -> (SysResult, Endpoint) {
        let from = Endpoint::Netlink(NetlinkEndpoint::new(0, 0));
        let deadline = super::sockopt_deadline(&self.rcvtimeo.lock());
        loop {
            if let Some(n) = self.take(data, consume, full) {
                return (Ok(n), from);
            }
            if self.flags.lock().contains(OpenFlags::NON_BLOCK) {
                return (Err(LxError::EAGAIN), from);
            }
            {
                let q = self.queue.msgs.lock();
                if q.is_empty() {
                    self.queue.bus.lock().clear(Event::READABLE);
                }
            }
            if let Err(e) =
                crate::sync::wait_for_event_until(self.queue.bus.clone(), Event::READABLE, deadline)
                    .await
            {
                return (Err(e), from);
            }
        }
    }

    fn readable(&self) -> bool {
        !self.queue.msgs.lock().is_empty()
    }

    /// `audit_receive_msg` for one message: the replies go on this socket.
    fn request(&self, msg: &[u8]) {
        let ty = u16_at(msg, 4).unwrap_or(0);
        let flags = u16_at(msg, 6).unwrap_or(0);
        let seq = u32_at(msg, 8).unwrap_or(0);
        if flags & NLM_F_REQUEST == 0 {
            return;
        }
        let payload = &msg[NLMSG_HDRLEN..];
        let result = self.handle(ty, seq, payload);
        let errno = match result {
            Ok(()) => 0,
            Err(e) => e as i32,
        };
        if errno != 0 || flags & NLM_F_ACK != 0 {
            self.queue.push(ack(msg, errno));
        }
    }

    fn handle(&self, ty: u16, seq: u32, payload: &[u8]) -> LxResult<()> {
        if !in_init_user_ns() {
            return Err(LxError::ECONNREFUSED);
        }
        // `audit_netlink_ok`.
        match ty {
            AUDIT_GET | AUDIT_SET | AUDIT_GET_FEATURE | AUDIT_SET_FEATURE | AUDIT_LIST_RULES
            | AUDIT_ADD_RULE | AUDIT_DEL_RULE | AUDIT_SIGNAL_INFO | AUDIT_TTY_GET
            | AUDIT_TTY_SET | AUDIT_TRIM | AUDIT_MAKE_EQUIV => {
                if !capable(CAP_AUDIT_CONTROL) {
                    return Err(LxError::EPERM);
                }
            }
            AUDIT_USER => {
                if !capable(CAP_AUDIT_WRITE) {
                    return Err(LxError::EPERM);
                }
            }
            t if USER_MSG.contains(&t) || USER_MSG2.contains(&t) => {
                if !capable(CAP_AUDIT_WRITE) {
                    return Err(LxError::EPERM);
                }
            }
            _ => return Err(LxError::EINVAL),
        }
        match ty {
            AUDIT_GET => {
                let body = status_bytes(&STATE.lock());
                self.queue.push(reply(AUDIT_GET, 0, seq, &body));
                Ok(())
            }
            AUDIT_SET => self.set(payload),
            AUDIT_GET_FEATURE => {
                let mut body = Vec::new();
                for v in [1u32, 0, 0, 0] {
                    body.extend_from_slice(&v.to_ne_bytes());
                }
                self.queue.push(reply(AUDIT_GET_FEATURE, 0, seq, &body));
                Ok(())
            }
            AUDIT_SET_FEATURE => {
                // Two features exist (loginuid immutability and its lock);
                // nothing here reads loginuid, so any setting is kept as none.
                if u32_at(payload, 0) != Some(1) {
                    return Err(LxError::EINVAL);
                }
                Ok(())
            }
            AUDIT_ADD_RULE => {
                let rule = parse_rule(payload)?;
                let mut st = STATE.lock();
                if st.rules.contains(&rule) {
                    return Err(LxError::EEXIST);
                }
                st.rules.push(rule);
                EXCLUDES.store(
                    st.rules.iter().any(|r| r.list == AUDIT_FILTER_EXCLUDE) as u32,
                    Ordering::Release,
                );
                Ok(())
            }
            AUDIT_DEL_RULE => {
                let rule = parse_rule(payload)?;
                let mut st = STATE.lock();
                let Some(i) = st.rules.iter().position(|r| *r == rule) else {
                    return Err(LxError::ENOENT);
                };
                st.rules.remove(i);
                EXCLUDES.store(
                    st.rules.iter().any(|r| r.list == AUDIT_FILTER_EXCLUDE) as u32,
                    Ordering::Release,
                );
                Ok(())
            }
            AUDIT_LIST_RULES => {
                let rules = STATE.lock().rules.clone();
                for r in &rules {
                    self.queue
                        .push(reply(AUDIT_LIST_RULES, NLM_F_MULTI, seq, &rule_bytes(r)));
                }
                self.queue.push(reply(NLMSG_DONE, NLM_F_MULTI, seq, &[]));
                Ok(())
            }
            AUDIT_SIGNAL_INFO => {
                // No daemon was ever signalled here: pid 0, uid -1.
                let mut body = Vec::new();
                body.extend_from_slice(&u32::MAX.to_ne_bytes());
                body.extend_from_slice(&0u32.to_ne_bytes());
                self.queue.push(reply(AUDIT_SIGNAL_INFO, 0, seq, &body));
                Ok(())
            }
            AUDIT_TTY_GET => {
                let body = [0u8; 8];
                self.queue.push(reply(AUDIT_TTY_GET, 0, seq, &body));
                Ok(())
            }
            AUDIT_TTY_SET | AUDIT_TRIM | AUDIT_MAKE_EQUIV => Ok(()),
            _ => {
                // A user message: written down while audit is on.
                if enabled() {
                    let text = payload
                        .iter()
                        .position(|&c| c == 0)
                        .map_or(payload, |n| &payload[..n]);
                    let task = current_task(false);
                    let body = alloc::format!(
                        "pid={} msg='{}'",
                        task.as_ref().map_or(0, |t| t.pid),
                        String::from_utf8_lossy(text)
                    );
                    log(ty, &body, Origin::Current);
                }
                Ok(())
            }
        }
    }

    /// `AUDIT_SET`: the fields the mask names.
    fn set(&self, payload: &[u8]) -> LxResult<()> {
        let w = |i: usize| u32_at(payload, i * 4).unwrap_or(0);
        let mask = w(0);
        let mut st = STATE.lock();
        if mask & STATUS_ENABLED != 0 {
            let v = w(1);
            if v > 2 {
                return Err(LxError::EINVAL);
            }
            // 2 is "locked": nothing changes it until reboot.
            if st.enabled == 2 {
                return Err(LxError::EPERM);
            }
            st.enabled = v;
            ENABLED.store(v, Ordering::Release);
        }
        if mask & STATUS_FAILURE != 0 {
            let v = w(2);
            if v > 2 {
                return Err(LxError::EINVAL);
            }
            st.failure = v;
        }
        if mask & STATUS_PID != 0 {
            let new_pid = w(3);
            let caller = current_task(false).map_or(0, |t| t.pid);
            let alive = st.daemon.upgrade();
            if new_pid == 0 {
                // Only the daemon unregisters itself.
                let mine = alive.as_ref().is_some_and(|q| Arc::ptr_eq(q, &self.queue));
                if alive.is_some() && !mine && caller != st.pid {
                    return Err(LxError::EACCES);
                }
                st.daemon = Weak::new();
                st.pid = 0;
            } else {
                // Replacing a healthy daemon is not allowed.
                if let Some(q) = &alive {
                    if !Arc::ptr_eq(q, &self.queue) && st.pid != new_pid {
                        return Err(LxError::EEXIST);
                    }
                }
                st.pid = new_pid;
                st.daemon = Arc::downgrade(&self.queue);
                // What waited for a daemon goes to this one.
                let held: Vec<Vec<u8>> = st.hold.drain(..).collect();
                drop(st);
                for m in held {
                    self.queue.push(m);
                }
                st = STATE.lock();
            }
        }
        if mask & STATUS_RATE_LIMIT != 0 {
            st.rate_limit = w(4);
        }
        if mask & STATUS_BACKLOG_LIMIT != 0 {
            st.backlog_limit = w(5);
        }
        if mask & STATUS_BACKLOG_WAIT_TIME != 0 {
            let v = w(9);
            if v > 10 * 60 * 1000 {
                return Err(LxError::EINVAL);
            }
            st.backlog_wait_time = v;
        }
        if mask & STATUS_LOST != 0 {
            st.lost = 0;
        }
        Ok(())
    }
}

#[async_trait]
impl Socket for AuditSocket {
    async fn read(&self, data: &mut [u8]) -> (SysResult, Endpoint) {
        self.receive(data, true, false).await
    }

    async fn peek(&self, data: &mut [u8]) -> (SysResult, Endpoint) {
        self.receive(data, false, false).await
    }

    /// `MSG_PEEK` and `MSG_TRUNC`, as `netlink_recvmsg` takes them.
    async fn recv_msg(
        &self,
        data: &mut [u8],
        flags: crate::net::RecvFlags,
    ) -> (SysResult, Endpoint, Vec<Arc<dyn FileLike>>) {
        if flags.dontwait && !self.readable() {
            let none = Endpoint::Netlink(NetlinkEndpoint::new(0, 0));
            return (Err(LxError::EAGAIN), none, Vec::new());
        }
        let (r, from) = self.receive(data, !flags.peek, flags.trunc).await;
        (r, from, Vec::new())
    }

    /// `netlink_sendmsg` + `audit_receive`: every message of the write, in
    /// order, as `netlink_rcv_skb` walks them.
    fn write(&self, data: &[u8], to: Option<Endpoint>) -> SysResult {
        if let Some(Endpoint::Netlink(nl)) = &to {
            if nl.port_id != 0 {
                return Err(LxError::ECONNREFUSED);
            }
        }
        let mut off = 0;
        while off + NLMSG_HDRLEN <= data.len() {
            let len = u32_at(data, off).unwrap_or(0) as usize;
            if len < NLMSG_HDRLEN || off + len > data.len() {
                break;
            }
            self.request(&data[off..off + len]);
            off += (len + 3) & !3;
        }
        Ok(data.len())
    }

    fn poll(&self, _events: PollEvents) -> (bool, bool, bool) {
        (self.readable(), true, false)
    }

    async fn connect(&self, endpoint: Endpoint) -> SysResult {
        match endpoint {
            Endpoint::Netlink(nl) if nl.port_id == 0 => Ok(0),
            Endpoint::Netlink(_) => Err(LxError::EOPNOTSUPP),
            _ => Err(LxError::EINVAL),
        }
    }

    fn disconnect(&self) -> SysResult {
        Ok(0)
    }

    fn bind(&self, endpoint: Endpoint) -> SysResult {
        let Endpoint::Netlink(nl) = endpoint else {
            return Err(LxError::EINVAL);
        };
        if nl.port_id != 0 {
            self.port.store(nl.port_id, Ordering::Relaxed);
        }
        Ok(0)
    }

    fn shutdown(&self, _howto: usize) -> SysResult {
        Err(LxError::EOPNOTSUPP)
    }

    fn endpoint(&self) -> Option<Endpoint> {
        Some(Endpoint::Netlink(NetlinkEndpoint::new(
            self.port.load(Ordering::Relaxed),
            0,
        )))
    }

    fn setsockopt(&self, level: usize, opt: usize, data: &[u8]) -> SysResult {
        const SOL_SOCKET: usize = 1;
        if level == SOL_SOCKET && (opt == 20 || opt == 21) {
            let tv = super::sockopt_timeval(data)?;
            *if opt == 20 {
                &self.rcvtimeo
            } else {
                &self.sndtimeo
            }
            .lock() = tv;
            return Ok(0);
        }
        super::setsockopt_unstored(self, level, opt, data)
    }

    fn so_rcvtimeo(&self) -> [u8; 16] {
        super::sockopt_timeval_out(*self.rcvtimeo.lock())
    }

    fn so_sndtimeo(&self) -> [u8; 16] {
        super::sockopt_timeval_out(*self.sndtimeo.lock())
    }

    fn socket_type(&self) -> Option<SocketType> {
        Some(self.sock_type)
    }

    fn so_domain(&self) -> Option<u32> {
        Some(crate::net::Domain::AF_NETLINK as u32)
    }

    fn so_protocol(&self) -> Option<u32> {
        Some(NETLINK_AUDIT as u32)
    }

    fn take_msg_flags(&self) -> i32 {
        core::mem::replace(&mut *self.last_msg_flags.lock(), 0)
    }
}

zircon_object::impl_kobject!(AuditSocket);

#[async_trait]
impl FileLike for AuditSocket {
    fn metadata(&self) -> LxResult<rcore_fs::vfs::Metadata> {
        Ok(crate::fs::anon_metadata(
            rcore_fs::vfs::FileType::Socket,
            self.id() as usize,
        ))
    }

    fn flags(&self) -> OpenFlags {
        *self.flags.lock()
    }

    fn set_flags(&self, f: OpenFlags) -> LxResult {
        self.flags.lock().take_settable(f);
        Ok(())
    }

    async fn read(&self, buf: &mut [u8]) -> LxResult<usize> {
        Socket::read(self, buf).await.0
    }

    async fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> LxResult<usize> {
        Err(LxError::ESPIPE)
    }

    fn write(&self, buf: &[u8]) -> LxResult<usize> {
        Socket::write(self, buf, None)
    }

    fn poll(&self, _events: PollEvents) -> LxResult<PollStatus> {
        Ok(PollStatus {
            read: self.readable(),
            write: true,
            error: false,
            hangup: false,
        })
    }

    async fn async_poll(&self, events: PollEvents) -> LxResult<PollStatus> {
        FileLike::poll(self, events)
    }

    fn subscribe_readiness(
        &self,
        events: PollEvents,
        waker: &core::task::Waker,
    ) -> Option<crate::sync::ReadinessSub> {
        let mask = crate::fs::poll_events_to_bus_mask(events);
        Some(crate::sync::subscribe_readiness_on(
            &self.queue.bus,
            mask,
            waker,
        ))
    }

    fn readiness_seq(&self, events: PollEvents) -> Option<u64> {
        let mask = crate::fs::poll_events_to_bus_mask(events);
        Some(self.queue.bus.lock().seq_for(mask))
    }

    fn subscribe_edge(
        &self,
        events: PollEvents,
        waker: &core::task::Waker,
        seen: u64,
    ) -> Option<crate::sync::ReadinessSub> {
        let mask = crate::fs::poll_events_to_bus_mask(events);
        Some(crate::sync::subscribe_edge_on(
            &self.queue.bus,
            mask,
            waker,
            seen,
        ))
    }

    fn readable_bytes(&self) -> Option<usize> {
        Some(self.queue.msgs.lock().front().map_or(0, |m| m.len()))
    }

    fn as_socket(&self) -> LxResult<&dyn Socket> {
        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untrusted_strings_are_quoted_or_hex() {
        assert_eq!(untrusted(b"/tmp/a"), "\"/tmp/a\"");
        assert_eq!(untrusted(b"a b"), "612062");
        assert_eq!(untrusted(b"\0x"), "0078");
    }

    #[test]
    fn a_rule_reads_back_as_it_was_given() {
        let mut data = alloc::vec![0u8; RULE_DATA_LEN + 4];
        let put = |d: &mut Vec<u8>, i: usize, v: u32| {
            d[i * 4..i * 4 + 4].copy_from_slice(&v.to_ne_bytes())
        };
        put(&mut data, 0, AUDIT_FILTER_EXCLUDE);
        put(&mut data, 1, AUDIT_NEVER);
        put(&mut data, 2, 1);
        let base_fields = 3 + AUDIT_BITMASK_SIZE;
        put(&mut data, base_fields, AUDIT_EXE);
        put(&mut data, base_fields + AUDIT_MAX_FIELDS, 4);
        put(&mut data, base_fields + 2 * AUDIT_MAX_FIELDS, OP_NOT_EQUAL);
        put(&mut data, base_fields + 3 * AUDIT_MAX_FIELDS, 4);
        data[RULE_DATA_LEN..].copy_from_slice(b"/bin");
        let rule = parse_rule(&data).unwrap();
        assert_eq!(rule.fields[0].text.as_deref(), Some(&b"/bin"[..]));
        assert_eq!(rule_bytes(&rule), data);
        let me = Task {
            pid: 1,
            exe: Some("/bin".into()),
        };
        let other = Task {
            pid: 1,
            exe: Some("/sbin".into()),
        };
        assert!(!rule_matches(&rule, 1423, Some(&me)));
        assert!(rule_matches(&rule, 1423, Some(&other)));
        assert!(rule_matches(&rule, 1423, None));
    }
}
