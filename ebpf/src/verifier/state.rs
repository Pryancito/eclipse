//! What the verifier knows at one instruction: registers, stack, references.

use crate::insn::{FP, NREGS, STACK_SIZE};
use crate::scalar::Scalar;
use alloc::vec::Vec;

/// What a pointer points into.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The program's context (r1 at entry).
    Ctx,
    /// The stack; the offset is from r10 (so 0 and below).
    Stack,
    /// A map itself (`BPF_LD_MAP_FD`): only a helper argument.
    MapPtr(u16),
    /// A value of map `n` (`value_size` bytes).
    MapValue(u16),
    /// A ring buffer record of `size` bytes.
    Alloc(u32),
}

/// A pointer: where, at what offset range, and whether it may be NULL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ptr {
    pub kind: Kind,
    /// The offset into the object, as a range (signed bounds matter).
    pub off: Scalar,
    /// Registers that hold the same maybe-NULL pointer share an `id`: one
    /// NULL check settles them all.
    pub id: u32,
    /// The reference this pointer is (a ring buffer record), `0` if none.
    pub ref_id: u32,
    /// `*_OR_NULL`: not yet checked against NULL.
    pub null: bool,
}

impl Ptr {
    pub fn fixed_off(&self) -> Option<i64> {
        self.off.as_const().map(|v| v as i64)
    }

    pub fn name(&self) -> &'static str {
        match (self.kind, self.null) {
            (Kind::MapValue(_), true) => "map_value_or_null",
            (Kind::Alloc(_), true) => "alloc_mem_or_null",
            (Kind::Ctx, _) => "ctx",
            (Kind::Stack, _) => "fp",
            (Kind::MapPtr(_), _) => "map_ptr",
            (Kind::MapValue(_), _) => "map_value",
            (Kind::Alloc(_), _) => "alloc_mem",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reg {
    NotInit,
    Scalar(Scalar),
    Ptr(Ptr),
}

impl Reg {
    pub fn unknown() -> Reg {
        Reg::Scalar(Scalar::UNKNOWN)
    }
    pub fn konst(v: u64) -> Reg {
        Reg::Scalar(Scalar::konst(v))
    }
    pub fn is_ptr(&self) -> bool {
        matches!(self, Reg::Ptr(_))
    }
}

/// Eight bytes of stack.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    /// Bytes written with something that is not a whole register: bit `i`
    /// set means byte `i` of the slot (from its lowest address) holds a
    /// number the program wrote. `Bytes(0)`: never written.
    Bytes(u8),
    /// A whole register stored with an aligned 8-byte store.
    Spill(Reg),
}

impl Slot {
    pub const EMPTY: Slot = Slot::Bytes(0);
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct State {
    pub regs: [Reg; NREGS],
    /// Slot `i` covers the bytes `[-8(i+1), -8i)` from r10. Shorter than
    /// 64 when the deeper slots were never touched; no trailing empties.
    pub stack: Vec<Slot>,
    /// References (ring buffer records) the program holds.
    pub refs: Vec<u32>,
}

pub const SLOTS: usize = STACK_SIZE / 8;

impl State {
    pub fn entry() -> State {
        let mut regs = [Reg::NotInit; NREGS];
        regs[1] = Reg::Ptr(Ptr {
            kind: Kind::Ctx,
            off: Scalar::konst(0),
            id: 0,
            ref_id: 0,
            null: false,
        });
        regs[FP as usize] = Reg::Ptr(Ptr {
            kind: Kind::Stack,
            off: Scalar::konst(0),
            id: 0,
            ref_id: 0,
            null: false,
        });
        State {
            regs,
            stack: Vec::new(),
            refs: Vec::new(),
        }
    }

    pub fn slot(&self, i: usize) -> Slot {
        self.stack.get(i).copied().unwrap_or(Slot::EMPTY)
    }

    pub fn set_slot(&mut self, i: usize, s: Slot) {
        if i >= self.stack.len() {
            if s == Slot::EMPTY {
                return;
            }
            self.stack.resize(i + 1, Slot::EMPTY);
        }
        self.stack[i] = s;
        while self.stack.last() == Some(&Slot::EMPTY) {
            self.stack.pop();
        }
    }

    /// Every register and spilled register, to change in place.
    pub fn for_each_reg(&mut self, mut f: impl FnMut(&mut Reg)) {
        for r in self.regs.iter_mut() {
            f(r);
        }
        for s in self.stack.iter_mut() {
            if let Slot::Spill(r) = s {
                f(r);
            }
        }
    }

    /// Settle the maybe-NULL pointers of `id`: NULL (the number 0) or not.
    pub fn mark_null(&mut self, id: u32, is_null: bool) {
        let mut dropped_ref = 0;
        self.for_each_reg(|r| {
            if let Reg::Ptr(p) = r {
                if p.null && p.id == id {
                    if is_null {
                        if p.ref_id != 0 {
                            dropped_ref = p.ref_id;
                        }
                        *r = Reg::konst(0);
                    } else {
                        p.null = false;
                    }
                }
            }
        });
        if dropped_ref != 0 {
            self.refs.retain(|&x| x != dropped_ref);
        }
    }

    /// Give reference `ref_id` back: nothing that held it may be used.
    pub fn release(&mut self, ref_id: u32) {
        self.refs.retain(|&x| x != ref_id);
        for r in self.regs.iter_mut() {
            if matches!(r, Reg::Ptr(p) if p.ref_id == ref_id) {
                *r = Reg::NotInit;
            }
        }
        for s in self.stack.iter_mut() {
            if matches!(*s, Slot::Spill(Reg::Ptr(p)) if p.ref_id == ref_id) {
                *s = Slot::EMPTY;
            }
        }
        while self.stack.last() == Some(&Slot::EMPTY) {
            self.stack.pop();
        }
    }
}
