//! uprobes: a breakpoint on an instruction of a program, counted by a perf
//! event (`perf_event_open` with the `uprobe` PMU's type, the file in
//! `config1` and the offset in it in `config2`), on entry or, for a
//! *uretprobe*, on the function's return.
//!
//! As Linux does it on x86_64 (`kernel/events/uprobes.c`,
//! `arch/x86/kernel/uprobes.c`):
//!
//! - The first byte of the instruction becomes `int3` in the address space
//!   of the process the event follows (a private copy of the page, as a
//!   debugger's breakpoint).
//! - A thread that hits it traps; [`breakpoint`] counts the hit on the
//!   events that want it and sends the thread on as if the instruction had
//!   run where it was: emulated when it is a `nop` or a relative branch,
//!   otherwise copied into a slot of the process's `[uprobes]` page, where
//!   it runs and jumps back ([`insn`]).
//! - A uretprobe also swaps the return address on the stack for the
//!   page's trampoline, an `int3` of its own: the return lands there, the
//!   hit is counted, and the thread goes on at the real return address.
//!
//! What differs, and why it is enough for what tests ask of it: a probe is
//! put in the address spaces mapping the file *when the event is opened*
//! (not into a later `mmap` of it); the copy runs without single-stepping,
//! so a slot is never reused and two threads can be in one at once; Linux's
//! uprobe and uretprobe *syscalls* (a faster trampoline) are not used, so a
//! seccomp filter that kills every syscall never sees one (which is the
//! point `seccomp_bpf`'s `UPROBE` tests make about Linux's).
//!
//! The hot paths cost one relaxed load while nothing is probed: [`ANY`].
//! Only x86_64.

use alloc::{collections::BTreeMap, sync::Arc, sync::Weak, vec::Vec};
use core::sync::atomic::{AtomicBool, Ordering};
use lock::Mutex;
use zircon_object::object::KernelObject;
use zircon_object::vm::{MMUFlags, VmAddressRegion, VmObject, PAGE_SIZE};

pub mod insn;
use insn::{Insn, Plan, SLOT};

/// The `type` of the `uprobe` PMU (`/sys/bus/event_source/devices/uprobe/
/// type`). Linux hands dynamic PMUs numbers from `PERF_TYPE_MAX` (6) up,
/// and registers `kprobe` before `uprobe`: 7 is what it shows.
pub const PMU_TYPE: u32 = 7;
/// The `config` bit of a uretprobe (`format/retprobe` reads `config:0`).
pub const RETPROBE_BIT: u32 = 0;

/// How deep a thread's chain of pending uretprobes may get
/// (`MAX_URETPROBE_DEPTH`): past it, a return is not caught.
const MAX_DEPTH: usize = 64;

/// What a probe tells when it is hit: a perf event's counter.
pub trait Consumer: Send + Sync {
    /// One hit.
    fn hit(&self);
}

/// A consumer of a probe, and whether it wants the return.
#[derive(Clone)]
struct Hook {
    consumer: Arc<dyn Consumer>,
    ret: bool,
}

fn same(a: &Arc<dyn Consumer>, b: &Arc<dyn Consumer>) -> bool {
    Arc::as_ptr(a) as *const () == Arc::as_ptr(b) as *const ()
}

/// A probe on one address.
struct Probe {
    insn: Insn,
    /// Its out-of-line slot, for [`Plan::Xol`].
    slot: usize,
    /// The first byte, which `int3` replaced.
    first: u8,
    hooks: Vec<Hook>,
}

/// A return a uretprobe is waiting for.
#[derive(Clone)]
struct Return {
    /// The real return address.
    to: usize,
    /// Where on the stack it was (`rsp` at the function's entry).
    sp: usize,
    hooks: Vec<Arc<dyn Consumer>>,
}

/// One `[uprobes]` page.
struct XolPage {
    base: usize,
    /// The page's object; `None` in a forked child, whose copy of the page
    /// takes no new slots.
    vmo: Option<Arc<VmObject>>,
    /// The next free slot's offset.
    next: usize,
}

/// The probes of one address space.
struct Space {
    id: u64,
    vmar: Weak<VmAddressRegion>,
    probes: BTreeMap<usize, Probe>,
    pages: Vec<XolPage>,
    /// The uretprobe trampoline (the first byte of the first page), or 0.
    tramp: usize,
    /// Per thread, the returns waited for, innermost last.
    returns: BTreeMap<u64, Vec<Return>>,
}

static SPACES: Mutex<Vec<Space>> = Mutex::new(Vec::new());

/// Whether any address space has a probe: what the trap and fork paths
/// look at first.
static ANY: AtomicBool = AtomicBool::new(false);

/// Whether a probe may be anywhere.
pub fn any() -> bool {
    ANY.load(Ordering::Relaxed)
}

fn space_of<'a>(spaces: &'a mut Vec<Space>, vmar: &Arc<VmAddressRegion>) -> &'a mut Space {
    spaces.retain(|s| s.vmar.strong_count() > 0);
    let id = vmar.id();
    if let Some(i) = spaces.iter().position(|s| s.id == id) {
        return &mut spaces[i];
    }
    spaces.push(Space {
        id,
        vmar: Arc::downgrade(vmar),
        probes: BTreeMap::new(),
        pages: Vec::new(),
        tramp: 0,
        returns: BTreeMap::new(),
    });
    ANY.store(true, Ordering::Relaxed);
    spaces.last_mut().unwrap()
}

/// Why a probe could not be put.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// The address is not mapped, or the code could not be read or written.
    Fault,
    /// The instruction cannot carry a probe (`ENOTSUPP` in Linux).
    Unsupported,
    /// No room for the `[uprobes]` page.
    NoMemory,
}

/// The distance a slot may be from the code it stands for, with room for
/// the slot's own length.
const NEAR: usize = (1 << 31) - 2 * PAGE_SIZE;

fn near(a: usize, b: usize) -> bool {
    a.abs_diff(b) < NEAR
}

/// A slot near `addr` in `space`, or the page that would hold one has to be
/// mapped first (`None`).
fn take_slot(space: &mut Space, addr: usize) -> Option<usize> {
    let page = space
        .pages
        .iter_mut()
        .find(|p| p.next + SLOT <= PAGE_SIZE && near(p.base, addr))?;
    let slot = page.base + page.next;
    page.next += SLOT;
    Some(slot)
}

/// Map a `[uprobes]` page into `vmar` within reach of `addr`. Its first
/// byte is the uretprobe trampoline; the slots follow it.
fn map_page(vmar: &Arc<VmAddressRegion>, addr: usize) -> Result<XolPage, Error> {
    let vmo = VmObject::new_paged(1);
    // `int3` everywhere: the trampoline at 0, and in every slot not yet
    // written.
    vmo.write(0, &alloc::vec![0xccu8; PAGE_SIZE])
        .map_err(|_| Error::NoMemory)?;
    vmo.set_name("[uprobes]");
    let flags = MMUFlags::READ | MMUFlags::EXECUTE | MMUFlags::USER;
    let lo = addr.saturating_sub(NEAR).max(vmar.addr());
    let min = lo - vmar.addr();
    let max = addr.saturating_add(NEAR).saturating_sub(vmar.addr());
    let (overwrite, map_range, allow_faults) = (false, true, false);
    let base = vmar
        .map_ext_within(
            None,
            vmo.clone(),
            0,
            PAGE_SIZE,
            flags,
            flags,
            overwrite,
            map_range,
            allow_faults,
            min,
            max,
        )
        .map_err(|_| Error::NoMemory)?;
    Ok(XolPage {
        base,
        vmo: Some(vmo),
        next: SLOT,
    })
}

/// Map a page into `space`'s address space and keep it; the first one
/// mapped holds the trampoline. Mapped with no lock held: it can fault
/// pages in.
fn add_page(vmar: &Arc<VmAddressRegion>, addr: usize) -> Result<(), Error> {
    let page = map_page(vmar, addr)?;
    let mut spaces = SPACES.lock();
    let space = space_of(&mut spaces, vmar);
    if space.tramp == 0 {
        space.tramp = page.base;
    }
    space.pages.push(page);
    Ok(())
}

/// The uretprobe trampoline of `vmar`, mapped if it is not yet.
fn ensure_tramp(vmar: &Arc<VmAddressRegion>, addr: usize) -> Result<(), Error> {
    let has = space_of(&mut SPACES.lock(), vmar).tramp != 0;
    if has {
        Ok(())
    } else {
        add_page(vmar, addr)
    }
}

/// A free slot within reach of `addr`, and the object of its page.
fn take_slot_in(vmar: &Arc<VmAddressRegion>, addr: usize) -> Result<(usize, Arc<VmObject>), Error> {
    for _ in 0..2 {
        {
            let mut spaces = SPACES.lock();
            let space = space_of(&mut spaces, vmar);
            if let Some(slot) = take_slot(space, addr) {
                let vmo = space
                    .pages
                    .iter()
                    .find(|p| (p.base..p.base + PAGE_SIZE).contains(&slot))
                    .and_then(|p| p.vmo.clone())
                    .ok_or(Error::NoMemory)?;
                return Ok((slot, vmo));
            }
        }
        add_page(vmar, addr)?;
    }
    Err(Error::NoMemory)
}

/// Put a probe at `addr` in `vmar` for `consumer` (on the return when
/// `ret`). A second consumer at the same address shares the probe.
pub fn register(
    vmar: &Arc<VmAddressRegion>,
    addr: usize,
    ret: bool,
    consumer: &Arc<dyn Consumer>,
) -> Result<(), Error> {
    if !cfg!(target_arch = "x86_64") {
        return Err(Error::Unsupported);
    }
    let hook = Hook {
        consumer: consumer.clone(),
        ret,
    };
    if ret {
        ensure_tramp(vmar, addr)?;
    }
    {
        let mut spaces = SPACES.lock();
        let space = space_of(&mut spaces, vmar);
        if let Some(p) = space.probes.get_mut(&addr) {
            p.hooks.push(hook);
            return Ok(());
        }
    }
    let mut bytes = [0u8; insn::MAX_LEN];
    // The end of a mapping can come before 15 bytes do: read what there is.
    let mut got = bytes.len();
    while got > 0 && !crate::process::ptrace::peek(vmar, addr, &mut bytes[..got]) {
        got -= 1;
    }
    if got == 0 {
        return Err(Error::Fault);
    }
    let insn = insn::analyze(&bytes[..got]).map_err(|_| Error::Unsupported)?;
    // A uretprobe needs the trampoline even when the instruction needs no
    // slot.
    let mut slot = 0;
    if matches!(insn.plan, Plan::Xol { .. }) {
        let (at, vmo) = take_slot_in(vmar, addr)?;
        slot = at;
        let code = insn::slot_bytes(&bytes, insn, addr, slot).ok_or(Error::Unsupported)?;
        // A slot is written once, before the `int3` that leads to it.
        vmo.write(slot % PAGE_SIZE, &code)
            .map_err(|_| Error::NoMemory)?;
    }
    {
        let mut spaces = SPACES.lock();
        let space = space_of(&mut spaces, vmar);
        if let Some(p) = space.probes.get_mut(&addr) {
            // Put by someone else meanwhile.
            p.hooks.push(hook);
            return Ok(());
        }
        space.probes.insert(
            addr,
            Probe {
                insn,
                slot,
                first: bytes[0],
                hooks: alloc::vec![hook],
            },
        );
    }
    if !crate::process::ptrace::poke(vmar, addr, &[0xcc]) {
        let mut spaces = SPACES.lock();
        space_of(&mut spaces, vmar).probes.remove(&addr);
        return Err(Error::Fault);
    }
    Ok(())
}

/// Take `consumer` off every probe; a probe nobody wants any more gets its
/// instruction back.
pub fn unregister(consumer: &Arc<dyn Consumer>) {
    if !any() {
        return;
    }
    let mut restore = Vec::new();
    {
        let mut spaces = SPACES.lock();
        for space in spaces.iter_mut() {
            for (&addr, p) in space.probes.iter_mut() {
                let before = p.hooks.len();
                p.hooks.retain(|h| !same(&h.consumer, consumer));
                if before != 0 && p.hooks.is_empty() {
                    restore.push((space.vmar.clone(), space.id, addr, p.first));
                }
            }
            for chain in space.returns.values_mut() {
                for r in chain.iter_mut() {
                    r.hooks.retain(|c| !same(c, consumer));
                }
            }
        }
    }
    // The byte first, the probe after: a thread that traps in between
    // still finds it and goes on.
    for (vmar, id, addr, first) in restore {
        let Some(vmar) = vmar.upgrade() else {
            continue;
        };
        if !crate::process::ptrace::poke(&vmar, addr, &[first]) {
            continue;
        }
        let mut spaces = SPACES.lock();
        if let Some(space) = spaces.iter_mut().find(|s| s.id == id) {
            if space.probes.get(&addr).is_some_and(|p| p.hooks.is_empty()) {
                space.probes.remove(&addr);
            }
        }
    }
}

/// A fork copied `parent`'s address space, `int3`s and `[uprobes]` page
/// included, into `child`: the child gets the probes too, with nobody
/// counting them (an event follows the process it was opened on), and the
/// returns its first thread `child_tid` owes, which are the forking
/// thread's `parent_tid`'s.
pub fn forked(
    parent: &VmAddressRegion,
    child: &Arc<VmAddressRegion>,
    parent_tid: u64,
    child_tid: u64,
) {
    if !any() {
        return;
    }
    let mut spaces = SPACES.lock();
    let Some(from) = spaces.iter().find(|s| s.id == parent.id()) else {
        return;
    };
    let probes: BTreeMap<usize, Probe> = from
        .probes
        .iter()
        .map(|(&a, p)| {
            (
                a,
                Probe {
                    insn: p.insn,
                    slot: p.slot,
                    first: p.first,
                    hooks: Vec::new(),
                },
            )
        })
        .collect();
    let pages: Vec<(usize, usize)> = from.pages.iter().map(|p| (p.base, p.next)).collect();
    let tramp = from.tramp;
    let owed: Vec<Return> = from
        .returns
        .get(&parent_tid)
        .map(|c| {
            c.iter()
                .map(|r| Return {
                    hooks: Vec::new(),
                    ..r.clone()
                })
                .collect()
        })
        .unwrap_or_default();
    let shared = parent.id() == child.id();
    let space = space_of(&mut spaces, child);
    if !shared {
        space.probes = probes;
        space.tramp = tramp;
        // The child's copies of the pages, full: a new probe of the child's
        // gets a page of its own.
        space.pages = pages
            .into_iter()
            .map(|(base, _)| XolPage {
                base,
                vmo: None,
                next: PAGE_SIZE,
            })
            .collect();
    }
    if !owed.is_empty() {
        space.returns.insert(child_tid, owed);
    }
}

/// `exec` cleared `vmar`: its probes went with the old image.
pub fn exec_cleared(vmar: &VmAddressRegion) {
    if !any() {
        return;
    }
    let id = vmar.id();
    SPACES.lock().retain(|s| s.id != id);
}

/// A thread `tid` has died: the returns it owed are owed by nobody.
pub fn thread_exited(vmar: &VmAddressRegion, tid: u64) {
    if !any() {
        return;
    }
    let id = vmar.id();
    if let Some(space) = SPACES.lock().iter_mut().find(|s| s.id == id) {
        space.returns.remove(&tid);
    }
}

/// What a probe hit needs of the trapped thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame {
    /// After the `int3` on the way in; where to go on, on the way out.
    pub rip: usize,
    /// The stack pointer.
    pub rsp: usize,
    /// The flags, which a `jcc` reads.
    pub rflags: u64,
}

/// The trapped thread's memory.
pub trait UserMem {
    /// Read `buf.len()` bytes at `addr`.
    fn read(&self, addr: usize, buf: &mut [u8]) -> bool;
    /// Write `buf` at `addr`.
    fn write(&self, addr: usize, buf: &[u8]) -> bool;
}

fn read_word(mem: &dyn UserMem, addr: usize) -> Option<usize> {
    let mut b = [0u8; 8];
    mem.read(addr, &mut b)
        .then(|| u64::from_le_bytes(b) as usize)
}

/// An `int3` trap of thread `tid` in `vmar`: whether it was a probe's (or
/// the trampoline's), with `frame` moved on to where the thread goes next.
/// `false` leaves it to be the `SIGTRAP` it otherwise is.
pub fn breakpoint(vmar: &VmAddressRegion, tid: u64, frame: &mut Frame, mem: &dyn UserMem) -> bool {
    if !any() {
        return false;
    }
    let Some(addr) = frame.rip.checked_sub(1) else {
        return false;
    };
    let id = vmar.id();
    let mut spaces = SPACES.lock();
    let Some(space) = spaces.iter_mut().find(|s| s.id == id) else {
        return false;
    };
    if space.tramp != 0 && addr == space.tramp {
        let Some(chain) = space.returns.get_mut(&tid) else {
            return false;
        };
        // Returns deeper than this one were skipped (`longjmp`): dropped.
        while chain.last().is_some_and(|r| r.sp + 8 < frame.rsp) {
            chain.pop();
        }
        let Some(r) = chain.pop().filter(|r| r.sp + 8 == frame.rsp) else {
            return false;
        };
        if chain.is_empty() {
            space.returns.remove(&tid);
        }
        drop(spaces);
        for c in &r.hooks {
            c.hit();
        }
        frame.rip = r.to;
        return true;
    }
    let Some(p) = space.probes.get(&addr) else {
        drop(spaces);
        // Taken away while this thread was on its way here: run the
        // instruction that is back in its place.
        let mut b = [0u8];
        if mem.read(addr, &mut b) && b[0] != 0xcc {
            frame.rip = addr;
            return true;
        }
        return false;
    };
    let (plan, len, slot) = (p.insn.plan, p.insn.len, p.slot);
    let entry: Vec<Arc<dyn Consumer>> = p
        .hooks
        .iter()
        .filter(|h| !h.ret)
        .map(|h| h.consumer.clone())
        .collect();
    let ret: Vec<Arc<dyn Consumer>> = p
        .hooks
        .iter()
        .filter(|h| h.ret)
        .map(|h| h.consumer.clone())
        .collect();
    let tramp = space.tramp;
    let depth = space.returns.get(&tid).map_or(0, Vec::len);
    drop(spaces);
    for c in &entry {
        c.hit();
    }
    if !ret.is_empty() && tramp != 0 && depth < MAX_DEPTH {
        if let Some(to) = read_word(mem, frame.rsp) {
            if mem.write(frame.rsp, &(tramp as u64).to_le_bytes()) {
                let mut spaces = SPACES.lock();
                if let Some(space) = spaces.iter_mut().find(|s| s.id == id) {
                    space.returns.entry(tid).or_default().push(Return {
                        to,
                        sp: frame.rsp,
                        hooks: ret,
                    });
                }
            }
        }
    }
    let next = addr + len;
    frame.rip = match plan {
        Plan::Skip => next,
        Plan::Jmp(rel) => next.wrapping_add(rel as usize),
        Plan::Jcc(cc, rel) => {
            if insn::condition(cc, frame.rflags) {
                next.wrapping_add(rel as usize)
            } else {
                next
            }
        }
        Plan::Call(rel) => {
            let sp = frame.rsp.wrapping_sub(8);
            if !mem.write(sp, &(next as u64).to_le_bytes()) {
                return false;
            }
            frame.rsp = sp;
            next.wrapping_add(rel as usize)
        }
        Plan::Xol { .. } => slot,
    };
    true
}

#[cfg(test)]
mod insn_tests;
#[cfg(test)]
mod tests;
