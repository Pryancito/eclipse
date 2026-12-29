//! The reports of a corrupted `Process::ext` fat pointer, out of line of
//! [`super::ProcessExt::linux`] and [`super::ProcessExt::try_linux`], which
//! halt the machine with what is known of the process, the writer and the
//! field instead of faulting later inside a lock acquisition.

use super::*;

/// The `ext` fat pointer's DATA word has been overwritten, and a
/// `downcast_ref` just handed out a reference built on it.
///
/// This is the half of the `ext` corruption that the report inside
/// [`ProcessExt::linux`] enumerates (`DATA ONLY: one 8-byte store over the
/// data word, vtable untouched`) and could never actually print. A downcast
/// checks the `TypeId`, which lives in the VTABLE word; with the vtable
/// untouched the downcast SUCCEEDS, so the failure arm never runs. The
/// reference it returns points at whatever was written over the field, and the
/// first field access through it faults there plus an offset -- seen on
/// hardware as
///
/// ```text
/// KERNEL NULL-RANGE PAGE FAULT cpu=6 vaddr=0x10 flags=WRITE
/// rip=... (<lock::ticket::TicketMutex<[linux_object::time::ItimerSlot; 3]>>::lock+0x67)
/// ```
///
/// i.e. a data word of 0 and the `itimers` mutex at offset 0x10 of a
/// `LinuxProcess` that is not there. That fault halts the machine from inside
/// a lock acquisition, naming the mutex and nothing about the process, the
/// writer or the field. Comparing against the birth snapshot before the
/// reference escapes turns it into a report that names all three.
///
/// Nothing here dereferences the ext: every value read belongs to the
/// `Process` itself.
#[cold]
#[inline(never)]
pub(super) fn ext_data_word_overwritten(whose: &str, proc: &Process) -> ! {
    let (data, vtable) = proc.ext_fat();
    let (born_data, born_vtable) = proc.ext_born();
    panic!(
        "{}: pid={} name={:?} status={:?} -- the ext DATA word was overwritten and the \
         downcast could not see it (the TypeId lives in the vtable word, which is \
         {}). fat data={:#x} vtable={:#x}, at birth data={:#x} vtable={:#x} -> {}; \
         canaries lo={:#x} hi={:#x} -> {}. Refusing to hand out &LinuxProcess at {:#x}: \
         the first field access through it would fault at {:#x}+offset inside whatever \
         lock it touches first, which is a halt that names the lock and not this process. \
         ext is written once in the constructor and never again, so this is a wild write \
         that landed on the field, not a construction path installing the wrong type",
        whose,
        proc.id(),
        trace_name(proc),
        proc.status(),
        if vtable == born_vtable {
            "intact"
        } else {
            "also moved"
        },
        data,
        vtable,
        born_data,
        born_vtable,
        proc.ext_drift().describe(),
        proc.ext_canary_values().0,
        proc.ext_canary_values().1,
        match proc.ext_canaries() {
            (true, true) => "both INTACT: a precise write to ext alone",
            (false, true) => "LOW broken: overrun growing upward from below",
            (true, false) => "HIGH broken: overrun growing downward from above",
            (false, false) => "BOTH broken: wide overrun across the field",
        },
        data,
        data,
    )
}

/// [`ProcessExt::linux`] when the downcast fails: the report, out of line.
///
/// Kept out of `linux()` because it is the first thing every Linux syscall
/// asks, several times: inlined, this formatting made that function reserve
/// a 700-byte frame and save every callee-saved register on each call, for a
/// path that never runs. `#[cold]` keeps the fast path a downcast and a
/// compare; what this prints and when is unchanged.
#[cold]
#[inline(never)]
pub(super) fn linux_downcast_failed(this: &Process) -> &LinuxProcess {
    // Enumeration says this is UNREACHABLE by construction in a
    // `linux` build: process.rs:109 (create_with_fixed_id_ext) and
    // :212 (create_with_ext, the fork path) are the only creators
    // and both pass a LinuxProcess by value; `ext` is written once
    // in the constructor, never replaced, and Process has no Drop.
    // `Process::create` (ext = ()) is `zircon`-feature only. So a
    // failure here is NOT "a kernel process wandered in" -- it is
    // the ext fat pointer having been CORRUPTED. Dump both of its
    // words: a plausible-looking vtable pointer means a structured
    // overwrite by another allocation, zeros or garbage mean a
    // spray. That distinction is what makes the next occurrence
    // actionable, so print it before dying.
    let fat: [usize; 2] = unsafe {
        core::mem::transmute::<&dyn core::any::Any, [usize; 2]>(&**this.ext() as &dyn core::any::Any)
    };
    // What the field held when the process was built, snapshotted
    // before it was published to its job. Comparing against it says
    // which word moved -- and a match would mean the field was
    // never a LinuxProcess, disproving corruption entirely.
    let (born_data, born_vtable) = this.ext_born();
    // The vtable's own header identifies the concrete type without
    // a symbol table from a matching build: `size` and `align`
    // belong to the type, not to the link.
    let vt = zircon_object::task::vtable_info(fat[1]);
    // The canonical `LinuxProcess` vtable IN THIS BUILD, built from
    // a null thin pointer (never dereferenced -- only the vtable
    // word is read). If this equals the observed vtable then the
    // ext IS a LinuxProcess and the DOWNCAST is what is wrong, not
    // the field; the two TypeIds below then say why.
    let want_vtable: usize = {
        let p: *const LinuxProcess = core::ptr::null();
        let d: *const dyn core::any::Any = p;
        unsafe { core::mem::transmute::<*const dyn core::any::Any, [usize; 2]>(d)[1] }
    };
    let want_id = core::any::TypeId::of::<LinuxProcess>();
    let got_id = core::any::Any::type_id(&**this.ext());
    // Ask again. `ext` is immutable, so a downcast that fails once
    // and succeeds now would mean the first read was torn -- i.e.
    // the object is being written concurrently, which is a
    // different bug from a wrong type.
    let retry = this.ext().downcast_ref::<LinuxProcess>();
    let retry_ok = retry.is_some();
    if let Some(lp) = retry {
        // The field is written once at construction and never
        // again, so a downcast that fails and then immediately
        // succeeds did not see a different TYPE -- it saw an
        // inconsistent READ of a 16-byte field. Killing the kernel
        // over a transient read of a value we can now see is
        // correct is strictly worse than continuing with it. Log
        // loudly: this is a mitigation, and every line it prints is
        // still the bug.
        error!(
            "[ext-glitch] Process::linux(): pid={} name={:?} downcast failed then \
                         SUCCEEDED on retry -- ext read inconsistently, not a wrong type. \
                         fat data={:#x} vtable={:#x}, at birth data={:#x} vtable={:#x}, \
                         canaries lo={:#x} hi={:#x}",
            this.id(),
            // try_name: this diagnostic can be reached from inside
            // the object layer's own signal callback (file teardown
            // re-enters process accessors), where `name()` would
            // wait on the lock that callback holds -- a deadlock
            // that prints nothing, which is strictly worse than a
            // corruption report missing one name.
            trace_name(this),
            fat[0],
            fat[1],
            born_data,
            born_vtable,
            this.ext_canary_values().0,
            this.ext_canary_values().1,
        );
        return lp;
    }
    panic!(
        "Process::linux(): pid={} name={:?} status={:?} has no LinuxProcess ext \
                     (ext fat pointer: data={:#x} vtable={:#x} -> {:x?} (drop, size, align), \
                     LinuxProcess would be size={} align={} vtable={:#x} -> {}; \
                     TypeId want={:?} got={:?} -> {}; downcast retry={}; actual type: {}; \
                     canaries lo={:#x} hi={:#x} -> {}; \
                     at birth: data={:#x} vtable={:#x} -> {}) -- \
                     ext is immutable and always installed for Linux processes, so \
                     this means the ext was CORRUPTED, not that a kernel-internal \
                     process leaked in",
        this.id(),
        trace_name(this),
        this.status(),
        fat[0],
        fat[1],
        vt,
        core::mem::size_of::<LinuxProcess>(),
        core::mem::align_of::<LinuxProcess>(),
        want_vtable,
        if want_vtable == fat[1] {
            "SAME vtable: the ext IS a LinuxProcess and the downcast is what fails"
        } else {
            "DIFFERENT vtable: the ext really is another type"
        },
        want_id,
        got_id,
        if want_id == got_id {
            "EQUAL: downcast_ref should have succeeded"
        } else {
            "DIFFERENT: two type identities for one type"
        },
        retry_ok,
        // Name the type that is actually there. Across boots the
        // vtable word has been CONSTANT (0xffffff0000a655e8) while
        // `data` varied and stayed page-aligned -- so this is one
        // specific type being written over the field, not a spray.
        // A `Mutex<LinuxThread>` here would mean a Thread's ext
        // landed on a Process's, i.e. the two objects overlap.
        if this
            .ext()
            .downcast_ref::<Mutex<crate::thread::LinuxThread>>()
            .is_some()
        {
            "Mutex<LinuxThread> -- a THREAD's ext on a PROCESS"
        } else if this.ext().downcast_ref::<()>().is_some() {
            "() -- a zircon-created process"
        } else {
            "unrecognised"
        },
        this.ext_canary_values().0,
        this.ext_canary_values().1,
        // Intact guards => the writer hit `ext` EXACTLY, so hunt
        // something computing that field's address. Broken guards
        // => a wider overrun, and the side names its direction.
        match this.ext_canaries() {
            (true, true) => "both INTACT: a precise write to ext alone",
            (false, true) => "LOW broken: overrun growing upward from below",
            (true, false) => "HIGH broken: overrun growing downward from above",
            (false, false) => "BOTH broken: wide overrun across the field",
        },
        born_data,
        born_vtable,
        match (born_data == fat[0], born_vtable == fat[1]) {
            (true, true) =>
                "UNCHANGED: the ext was never a LinuxProcess -- not corruption, \
                             a construction path installs the wrong type",
            (true, false) => "VTABLE ONLY: one 8-byte store over the vtable word, data untouched",
            (false, true) => "DATA ONLY: one 8-byte store over the data word, vtable untouched",
            (false, false) => "BOTH words replaced: a whole fat pointer was assigned over ext",
        },
    )
}
