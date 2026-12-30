//! Probes put into a real address space and hit as the trap path hits
//! them: counted, the thread sent on, the return caught, the instruction
//! given back.
//!
//! Under libos one host address space backs every test's, so each test
//! maps its code at an address of its own.

use super::*;
use alloc::collections::BTreeMap;
use core::cell::RefCell;
use core::convert::TryInto;
use core::sync::atomic::AtomicU64;

struct Count(AtomicU64);

impl Consumer for Count {
    fn hit(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

fn counter() -> (Arc<Count>, Arc<dyn Consumer>) {
    let c = Arc::new(Count(AtomicU64::new(0)));
    let d: Arc<dyn Consumer> = c.clone();
    (c, d)
}

fn hits(c: &Count) -> u64 {
    c.0.load(Ordering::Relaxed)
}

/// A stack the trapped thread's memory reads and writes, word by word;
/// everything else is read from `vmar`.
struct Mem<'a> {
    vmar: &'a VmAddressRegion,
    stack: RefCell<BTreeMap<usize, u8>>,
}

impl Mem<'_> {
    fn word(&self, at: usize) -> usize {
        let mut b = [0u8; 8];
        assert!(self.read(at, &mut b));
        u64::from_le_bytes(b) as usize
    }
}

impl UserMem for Mem<'_> {
    fn read(&self, addr: usize, buf: &mut [u8]) -> bool {
        let stack = self.stack.borrow();
        if stack.contains_key(&addr) {
            for (i, b) in buf.iter_mut().enumerate() {
                *b = stack[&(addr + i)];
            }
            return true;
        }
        crate::process::ptrace::peek(self.vmar, addr, buf)
    }
    fn write(&self, addr: usize, buf: &[u8]) -> bool {
        let mut stack = self.stack.borrow_mut();
        for (i, &b) in buf.iter().enumerate() {
            stack.insert(addr + i, b);
        }
        true
    }
}

/// A read-only, executable page holding `code` at `at`.
fn text(at: usize, code: &[(usize, &[u8])]) -> Arc<VmAddressRegion> {
    let vmar = VmAddressRegion::new_root();
    let vmo = VmObject::new_paged(1);
    vmo.write(0, &alloc::vec![0x90u8; PAGE_SIZE]).unwrap();
    for (off, bytes) in code {
        vmo.write(*off, bytes).unwrap();
    }
    let rx = MMUFlags::READ | MMUFlags::EXECUTE | MMUFlags::USER;
    assert_eq!(vmar.map(Some(at), vmo, 0, PAGE_SIZE, rx).unwrap(), at);
    vmar
}

fn byte(vmar: &VmAddressRegion, at: usize) -> u8 {
    let mut b = [0u8];
    assert!(crate::process::ptrace::peek(vmar, at, &mut b));
    b[0]
}

fn mem(vmar: &VmAddressRegion) -> Mem<'_> {
    Mem {
        vmar,
        stack: RefCell::new(BTreeMap::new()),
    }
}

#[test]
fn a_hit_on_a_nop_is_counted_and_goes_on_after_it() {
    let base = 0x2400_0000;
    let vmar = text(base, &[(0, &[0x0f, 0x1f, 0x44, 0, 0, 0xc3])]);
    let (count, c) = counter();
    register(&vmar, base, false, &c).unwrap();
    assert_eq!(byte(&vmar, base), 0xcc, "the int3 is in");
    let m = mem(&vmar);
    let mut f = Frame {
        rip: base + 1,
        rsp: 0x9000,
        rflags: 0,
    };
    assert!(breakpoint(&vmar, 1, &mut f, &m));
    assert_eq!(f.rip, base + 5);
    assert_eq!(hits(&count), 1);
    unregister(&c);
    assert_eq!(byte(&vmar, base), 0x0f, "the instruction is back");
}

#[test]
fn an_instruction_runs_out_of_line_and_jumps_back() {
    let base = 0x2401_0000;
    // mov eax, 1 ; ret
    let vmar = text(base, &[(0x10, &[0xb8, 1, 0, 0, 0, 0xc3])]);
    let (count, c) = counter();
    register(&vmar, base + 0x10, false, &c).unwrap();
    let m = mem(&vmar);
    let mut f = Frame {
        rip: base + 0x11,
        rsp: 0x9000,
        rflags: 0,
    };
    assert!(breakpoint(&vmar, 1, &mut f, &m));
    assert_eq!(hits(&count), 1);
    let slot = f.rip;
    let mut s = [0u8; 19];
    assert!(crate::process::ptrace::peek(&vmar, slot, &mut s));
    assert_eq!(&s[..5], &[0xb8, 1, 0, 0, 0]);
    assert_eq!(&s[5..11], &[0xff, 0x25, 0, 0, 0, 0]);
    assert_eq!(
        u64::from_le_bytes(s[11..19].try_into().unwrap()),
        (base + 0x15) as u64
    );
    assert!(near(slot, base));
    unregister(&c);
}

#[test]
fn a_call_is_made_by_the_kernel() {
    let base = 0x2402_0000;
    let vmar = text(base, &[(0x20, &[0xe8, 0x00, 0x01, 0, 0])]);
    let (_count, c) = counter();
    register(&vmar, base + 0x20, false, &c).unwrap();
    let m = mem(&vmar);
    m.write(0x8ff8, &[0; 8]);
    let mut f = Frame {
        rip: base + 0x21,
        rsp: 0x9000,
        rflags: 0,
    };
    assert!(breakpoint(&vmar, 1, &mut f, &m));
    assert_eq!(f.rip, base + 0x25 + 0x100);
    assert_eq!(f.rsp, 0x8ff8);
    assert_eq!(m.word(0x8ff8), base + 0x25);
    unregister(&c);
}

#[test]
fn a_return_probe_catches_the_return_and_gives_the_caller_back() {
    let base = 0x2403_0000;
    let vmar = text(base, &[(0x30, &[0xb8, 1, 0, 0, 0, 0xc3])]);
    let (entries, e) = counter();
    let (returns, r) = counter();
    register(&vmar, base + 0x30, false, &e).unwrap();
    register(&vmar, base + 0x30, true, &r).unwrap();
    let m = mem(&vmar);
    let caller = 0x40_1234usize;
    m.write(0x9000, &(caller as u64).to_le_bytes());
    let mut f = Frame {
        rip: base + 0x31,
        rsp: 0x9000,
        rflags: 0,
    };
    assert!(breakpoint(&vmar, 7, &mut f, &m));
    assert_eq!((hits(&entries), hits(&returns)), (1, 0));
    let tramp = m.word(0x9000);
    assert_ne!(tramp, caller, "the return address is the trampoline's");
    assert_eq!(byte(&vmar, tramp), 0xcc);
    // The `ret` lands on the trampoline with the slot popped.
    let mut back = Frame {
        rip: tramp + 1,
        rsp: 0x9008,
        rflags: 0,
    };
    assert!(breakpoint(&vmar, 7, &mut back, &m));
    assert_eq!(back.rip, caller);
    assert_eq!((hits(&entries), hits(&returns)), (1, 1));
    // Nothing more owed: another landing there is no probe's.
    let mut again = Frame {
        rip: tramp + 1,
        rsp: 0x9008,
        rflags: 0,
    };
    assert!(!breakpoint(&vmar, 7, &mut again, &m));
    unregister(&e);
    assert_eq!(byte(&vmar, base + 0x30), 0xcc, "still wanted by the other");
    unregister(&r);
    assert_eq!(byte(&vmar, base + 0x30), 0xb8);
}

#[test]
fn a_return_skipped_by_a_longjmp_is_dropped() {
    let base = 0x2404_0000;
    let vmar = text(base, &[(0x40, &[0x55, 0xc3])]);
    let (returns, r) = counter();
    register(&vmar, base + 0x40, true, &r).unwrap();
    let m = mem(&vmar);
    for (sp, to) in [(0x9000usize, 0x1111u64), (0x8f00, 0x2222)] {
        m.write(sp, &to.to_le_bytes());
        let mut f = Frame {
            rip: base + 0x41,
            rsp: sp,
            rflags: 0,
        };
        assert!(breakpoint(&vmar, 9, &mut f, &m));
    }
    let tramp = m.word(0x9000);
    // The inner call never returned; the outer one does.
    let mut f = Frame {
        rip: tramp + 1,
        rsp: 0x9008,
        rflags: 0,
    };
    assert!(breakpoint(&vmar, 9, &mut f, &m));
    assert_eq!(f.rip, 0x1111);
    assert_eq!(hits(&returns), 1);
    unregister(&r);
}

#[test]
fn a_taken_away_probe_lets_a_late_thread_run_the_instruction() {
    let base = 0x2405_0000;
    let vmar = text(base, &[(0x50, &[0x55])]);
    let (_count, c) = counter();
    register(&vmar, base + 0x50, false, &c).unwrap();
    unregister(&c);
    let m = mem(&vmar);
    let mut f = Frame {
        rip: base + 0x51,
        rsp: 0x9000,
        rflags: 0,
    };
    assert!(breakpoint(&vmar, 1, &mut f, &m));
    assert_eq!(f.rip, base + 0x50);
}

#[test]
fn an_instruction_that_cannot_carry_one_is_refused_and_left_alone() {
    let base = 0x2406_0000;
    let vmar = text(base, &[(0x60, &[0xcd, 0x80])]);
    let (_count, c) = counter();
    assert_eq!(
        register(&vmar, base + 0x60, false, &c),
        Err(Error::Unsupported)
    );
    assert_eq!(byte(&vmar, base + 0x60), 0xcd);
    assert_eq!(register(&vmar, 0x10, false, &c), Err(Error::Fault));
}

#[test]
fn a_fork_inherits_the_probes_with_nobody_counting() {
    let base = 0x2407_0000;
    let vmar = text(base, &[(0x70, &[0x0f, 0x1f, 0x00])]);
    let (count, c) = counter();
    register(&vmar, base + 0x70, false, &c).unwrap();
    let child = VmAddressRegion::new_root();
    forked(&vmar, &child, 1, 2);
    let m = mem(&vmar);
    let mut f = Frame {
        rip: base + 0x71,
        rsp: 0x9000,
        rflags: 0,
    };
    assert!(breakpoint(&child, 2, &mut f, &m));
    assert_eq!(f.rip, base + 0x73);
    assert_eq!(hits(&count), 0);
    exec_cleared(&child);
    let mut f = Frame {
        rip: base + 0x71,
        rsp: 0x9000,
        rflags: 0,
    };
    assert!(!breakpoint(&child, 2, &mut f, &m), "gone with the image");
    unregister(&c);
}

#[test]
fn a_jcc_follows_the_flags() {
    let base = 0x2408_0000;
    let vmar = text(base, &[(0x80, &[0x74, 0x10])]);
    let (_count, c) = counter();
    register(&vmar, base + 0x80, false, &c).unwrap();
    let m = mem(&vmar);
    for (flags, to) in [(1u64 << 6, base + 0x92), (0, base + 0x82)] {
        let mut f = Frame {
            rip: base + 0x81,
            rsp: 0x9000,
            rflags: flags,
        };
        assert!(breakpoint(&vmar, 1, &mut f, &m));
        assert_eq!(f.rip, to);
    }
    unregister(&c);
}
