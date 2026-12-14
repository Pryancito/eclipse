/// Return at once if no child has changed state.
pub const WNOHANG: u32 = 0x0000_0001;
/// Report a child stopped by a signal. `WSTOPPED` is the same bit.
pub const WUNTRACED: u32 = 0x0000_0002;
/// Report a child that has terminated. **`waitid` only.**
pub const WEXITED: u32 = 0x0000_0004;
/// Report a stopped child resumed by `SIGCONT`.
pub const WCONTINUED: u32 = 0x0000_0008;
/// Leave the child waitable: report its status without reaping it.
/// **`waitid` only.**
pub const WNOWAIT: u32 = 0x0100_0000;
/// Do not wait on children of other threads in this group.
pub const WNOTHREAD: u32 = 0x2000_0000;
/// Wait on every child, whatever its exit signal.
pub const WALL: u32 = 0x4000_0000;
/// Wait only on children that do not deliver `SIGCHLD`.
pub const WCLONE: u32 = 0x8000_0000;

/// What `kernel_wait4` accepts. `WEXITED` and `WNOWAIT` are NOT on it:
/// `wait4` always reaps and always reports an exit, so asking for either
/// by name is `EINVAL`.
pub const WAIT4: u32 = WNOHANG | WUNTRACED | WCONTINUED | WNOTHREAD | WALL | WCLONE;
/// What `do_waitid` accepts: everything `wait4` does, plus the two bits
/// that only mean something when the caller can say what it wants.
pub const WAITID: u32 = WAIT4 | WEXITED | WNOWAIT;
/// One of these must be named by `waitid`: it has no default interest,
/// unlike `wait4`, which always means "exited".
pub const WAITID_REQUIRED: u32 = WEXITED | WUNTRACED | WCONTINUED;
