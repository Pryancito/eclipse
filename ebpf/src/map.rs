//! Maps: the memory a program keeps between runs and shares with userspace.
//!
//! Three types: `ARRAY` (preallocated, zeroed, indexed by a `u32`), `HASH`
//! (keys of any size, up to `max_entries` of them) and `RINGBUF` (records a
//! program reserves and submits). A pointer a program gets into a value
//! ([`Value`]) holds the memory it points at, so a `delete` while the
//! program runs frees nothing under it: the element goes when the last
//! holder lets go, as Linux's RCU grace period does.

use crate::mem::Bytes;
use crate::{map_type, Error, Result};
use alloc::collections::BTreeMap;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use spin::Mutex;

/// `BPF_ANY`, `BPF_NOEXIST`, `BPF_EXIST`, `BPF_F_LOCK`.
pub const ANY: u64 = 0;
pub const NOEXIST: u64 = 1;
pub const EXIST: u64 = 2;
pub const F_LOCK: u64 = 4;

/// `map_flags` this kernel takes.
pub const F_NO_PREALLOC: u32 = 1 << 0;
pub const F_NUMA_NODE: u32 = 1 << 2;
pub const F_RDONLY: u32 = 1 << 3;
pub const F_WRONLY: u32 = 1 << 4;
pub const F_RDONLY_PROG: u32 = 1 << 7;
pub const F_WRONLY_PROG: u32 = 1 << 8;

/// The largest key: a key comes from the program's stack.
pub const MAX_KEY: u32 = 512;
/// The largest value this kernel makes (Linux allows bigger; a megabyte is
/// past anything the tests and the usual programs use, and keeps a map from
/// being a kernel heap allocation the heap cannot give).
pub const MAX_VALUE: u32 = 1 << 20;
/// The most memory one map may take.
pub const MAX_MAP_BYTES: usize = 64 << 20;

/// What `BPF_MAP_CREATE` asked for.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Def {
    pub map_type: u32,
    pub key_size: u32,
    pub value_size: u32,
    pub max_entries: u32,
    pub flags: u32,
    pub name: [u8; 16],
}

/// A memory span a program may load from and store to: a map value or a
/// ring buffer record. Keeps the memory alive.
#[derive(Clone, Debug)]
pub struct Value {
    mem: Arc<Bytes>,
    base: usize,
    len: usize,
    /// A ring buffer record wraps round its data area at `mask + 1`.
    mask: Option<usize>,
}

impl Value {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    fn in_range(&self, off: usize, n: usize) -> bool {
        off.checked_add(n).is_some_and(|e| e <= self.len)
    }

    /// Where byte `off` of this span lives in its memory.
    fn at(&self, off: usize) -> usize {
        match self.mask {
            Some(m) => (self.base + off) & m,
            None => self.base + off,
        }
    }

    /// Whether `n` bytes from `off` are contiguous in memory.
    fn flat(&self, off: usize, n: usize) -> bool {
        match self.mask {
            None => true,
            Some(m) => n == 0 || self.at(off) + n - 1 <= m,
        }
    }

    pub fn read(&self, off: usize, out: &mut [u8]) -> bool {
        if !self.in_range(off, out.len()) {
            return false;
        }
        if self.flat(off, out.len()) {
            return self.mem.read(self.at(off), out);
        }
        out.iter_mut()
            .enumerate()
            .all(|(i, b)| self.mem.read(self.at(off + i), core::slice::from_mut(b)))
    }

    pub fn write(&self, off: usize, data: &[u8]) -> bool {
        if !self.in_range(off, data.len()) {
            return false;
        }
        if self.flat(off, data.len()) {
            return self.mem.write(self.at(off), data);
        }
        data.iter()
            .enumerate()
            .all(|(i, b)| self.mem.write(self.at(off + i), core::slice::from_ref(b)))
    }

    pub fn load(&self, off: usize, size: usize) -> Option<u64> {
        let mut b = [0u8; 8];
        self.read(off, &mut b[..size])
            .then(|| crate::mem::from_ne(&b[..size]))
    }

    pub fn store(&self, off: usize, size: usize, v: u64) -> bool {
        self.write(off, &crate::mem::to_ne(v)[..size])
    }

    /// See [`Bytes::atomic`]. Needs the value naturally aligned in memory.
    pub fn atomic(&self, off: usize, size: usize, f: impl Fn(u64) -> Option<u64>) -> Option<u64> {
        if !self.in_range(off, size) || !self.flat(off, size) {
            return None;
        }
        self.mem.atomic(self.at(off), size, f)
    }

    /// Whether `other` is this span (the same memory, the same start).
    pub fn same(&self, other: &Value) -> bool {
        Arc::ptr_eq(&self.mem, &other.mem) && self.base == other.base
    }
}

/// `BPF_RINGBUF_BUSY_BIT`, `BPF_RINGBUF_DISCARD_BIT`, `BPF_RINGBUF_HDR_SZ`.
pub const RING_BUSY: u32 = 1 << 31;
pub const RING_DISCARD: u32 = 1 << 30;
pub const RING_HDR: usize = 8;

struct Ring {
    data: Arc<Bytes>,
    pos: Mutex<(u64, u64)>,
}

enum Kind {
    Array { mem: Arc<Bytes>, stride: usize },
    Hash(Mutex<BTreeMap<Vec<u8>, Arc<Bytes>>>),
    Ring(Ring),
}

/// One map.
pub struct Map {
    pub def: Def,
    pub id: u32,
    kind: Kind,
    frozen: AtomicBool,
}

impl core::fmt::Debug for Map {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "Map(id {}, {:?})", self.id, self.def)
    }
}

static NEXT_ID: AtomicU32 = AtomicU32::new(1);

fn round8(n: usize) -> Option<usize> {
    n.checked_add(7).map(|n| n & !7)
}

impl Def {
    /// The memory this map can come to take, which the kernel charges to
    /// whoever makes it. `Err` for a definition no map can have.
    pub fn check(&self) -> Result<usize> {
        let ks = self.key_size as usize;
        let vs = self.value_size as usize;
        let n = self.max_entries as usize;
        let known =
            F_NO_PREALLOC | F_NUMA_NODE | F_RDONLY | F_WRONLY | F_RDONLY_PROG | F_WRONLY_PROG;
        if self.flags & !known != 0
            || (self.flags & (F_RDONLY | F_WRONLY)) == (F_RDONLY | F_WRONLY)
            || (self.flags & (F_RDONLY_PROG | F_WRONLY_PROG)) == (F_RDONLY_PROG | F_WRONLY_PROG)
        {
            return Err(Error::Inval);
        }
        let bytes = match self.map_type {
            map_type::ARRAY => {
                if ks != 4 || vs == 0 || n == 0 || self.flags & F_NO_PREALLOC != 0 {
                    return Err(Error::Inval);
                }
                if self.value_size > MAX_VALUE {
                    return Err(Error::TooBig);
                }
                round8(vs)
                    .and_then(|s| s.checked_mul(n))
                    .ok_or(Error::NoMem)?
            }
            map_type::HASH => {
                if ks == 0 || vs == 0 || n == 0 {
                    return Err(Error::Inval);
                }
                if self.key_size > MAX_KEY || self.value_size > MAX_VALUE {
                    return Err(Error::TooBig);
                }
                // A tree node and its key beside the value.
                (ks + round8(vs).ok_or(Error::NoMem)? + 64)
                    .checked_mul(n)
                    .ok_or(Error::NoMem)?
            }
            map_type::RINGBUF => {
                let page = 4096;
                if ks != 0
                    || vs != 0
                    || n == 0
                    || !n.is_power_of_two()
                    || !n.is_multiple_of(page)
                    || self.flags & !F_NUMA_NODE != 0
                {
                    return Err(Error::Inval);
                }
                n
            }
            _ => return Err(Error::Inval),
        };
        if bytes > MAX_MAP_BYTES {
            return Err(Error::NoMem);
        }
        Ok(bytes)
    }
}

impl Map {
    /// Make a map. The caller has checked who may and charged
    /// [`Def::check`]'s bytes.
    pub fn new(def: Def) -> Result<Arc<Map>> {
        def.check()?;
        let kind = match def.map_type {
            map_type::ARRAY => {
                let stride = round8(def.value_size as usize).ok_or(Error::NoMem)?;
                let total = stride
                    .checked_mul(def.max_entries as usize)
                    .ok_or(Error::NoMem)?;
                Kind::Array {
                    mem: Arc::new(Bytes::zeroed(total).ok_or(Error::NoMem)?),
                    stride,
                }
            }
            map_type::HASH => Kind::Hash(Mutex::new(BTreeMap::new())),
            map_type::RINGBUF => Kind::Ring(Ring {
                data: Arc::new(Bytes::zeroed(def.max_entries as usize).ok_or(Error::NoMem)?),
                pos: Mutex::new((0, 0)),
            }),
            _ => return Err(Error::Inval),
        };
        Ok(Arc::new(Map {
            def,
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            kind,
            frozen: AtomicBool::new(false),
        }))
    }

    pub fn is_ring(&self) -> bool {
        matches!(self.kind, Kind::Ring(_))
    }

    /// `BPF_MAP_FREEZE`: no more writes from userspace.
    pub fn freeze(&self) {
        self.frozen.store(true, Ordering::SeqCst);
    }

    pub fn frozen(&self) -> bool {
        self.frozen.load(Ordering::SeqCst)
    }

    fn array_index(&self, key: &[u8]) -> Option<usize> {
        let k = u32::from_ne_bytes(key.get(..4)?.try_into().ok()?) as usize;
        (k < self.def.max_entries as usize).then_some(k)
    }

    /// The value under `key`, as a span a program (or the syscall) reads
    /// and writes in place. `None` when there is none.
    pub fn lookup(&self, key: &[u8]) -> Option<Value> {
        if key.len() != self.def.key_size as usize {
            return None;
        }
        match &self.kind {
            Kind::Array { mem, stride } => {
                let i = self.array_index(key)?;
                Some(Value {
                    mem: mem.clone(),
                    base: i * stride,
                    len: self.def.value_size as usize,
                    mask: None,
                })
            }
            Kind::Hash(h) => h.lock().get(key).map(|mem| Value {
                mem: mem.clone(),
                base: 0,
                len: self.def.value_size as usize,
                mask: None,
            }),
            Kind::Ring(_) => None,
        }
    }

    /// `BPF_MAP_LOOKUP_ELEM` from userspace: the value's bytes.
    pub fn lookup_copy(&self, key: &[u8], out: &mut [u8]) -> Result<()> {
        if self.is_ring() {
            return Err(Error::NotSupp);
        }
        let v = self.lookup(key).ok_or(Error::NoEnt)?;
        if !v.read(0, out) {
            return Err(Error::Inval);
        }
        Ok(())
    }

    /// `BPF_MAP_UPDATE_ELEM`, from userspace or a program.
    pub fn update(&self, key: &[u8], value: &[u8], flags: u64) -> Result<()> {
        if flags & !(NOEXIST | EXIST) != 0 || flags & (NOEXIST | EXIST) == (NOEXIST | EXIST) {
            return Err(Error::Inval);
        }
        if key.len() != self.def.key_size as usize || value.len() != self.def.value_size as usize {
            return Err(Error::Inval);
        }
        match &self.kind {
            Kind::Array { .. } => {
                // `array_map_update_elem`.
                if flags == NOEXIST {
                    return Err(Error::Exist);
                }
                let v = self.lookup(key).ok_or(Error::TooBig)?;
                v.write(0, value);
                Ok(())
            }
            Kind::Hash(h) => {
                let mut h = h.lock();
                if let Some(old) = h.get(key) {
                    if flags == NOEXIST {
                        return Err(Error::Exist);
                    }
                    // A new element, as Linux's replace: a program holding
                    // the old one keeps reading it.
                    let new = new_elem(value)?;
                    let _ = old;
                    if let Some(slot) = h.get_mut(key) {
                        *slot = new;
                    }
                    return Ok(());
                }
                if flags == EXIST {
                    return Err(Error::NoEnt);
                }
                if h.len() >= self.def.max_entries as usize {
                    return Err(Error::TooBig);
                }
                let mut k = Vec::new();
                k.try_reserve_exact(key.len()).map_err(|_| Error::NoMem)?;
                k.extend_from_slice(key);
                h.insert(k, new_elem(value)?);
                Ok(())
            }
            Kind::Ring(_) => Err(Error::NotSupp),
        }
    }

    /// `BPF_MAP_DELETE_ELEM`.
    pub fn delete(&self, key: &[u8]) -> Result<()> {
        if key.len() != self.def.key_size as usize {
            return Err(Error::Inval);
        }
        match &self.kind {
            Kind::Array { .. } => Err(Error::Inval),
            Kind::Hash(h) => h.lock().remove(key).map(|_| ()).ok_or(Error::NoEnt),
            Kind::Ring(_) => Err(Error::NotSupp),
        }
    }

    /// `BPF_MAP_GET_NEXT_KEY`: the key after `key` (the first one when
    /// `key` is `None` or not in the map).
    pub fn next_key(&self, key: Option<&[u8]>, out: &mut [u8]) -> Result<()> {
        if out.len() != self.def.key_size as usize {
            return Err(Error::Inval);
        }
        match &self.kind {
            Kind::Array { .. } => {
                let next = match key.and_then(|k| self.array_index(k)) {
                    None => 0,
                    Some(i) => i + 1,
                };
                if next >= self.def.max_entries as usize {
                    return Err(Error::NoEnt);
                }
                out.copy_from_slice(&(next as u32).to_ne_bytes());
                Ok(())
            }
            Kind::Hash(h) => {
                let h = h.lock();
                let found = match key {
                    Some(k) if h.contains_key(k) => {
                        use core::ops::Bound::{Excluded, Unbounded};
                        h.range::<[u8], _>((Excluded(k), Unbounded)).next()
                    }
                    _ => h.iter().next(),
                };
                let (k, _) = found.ok_or(Error::NoEnt)?;
                out.copy_from_slice(k);
                Ok(())
            }
            Kind::Ring(_) => Err(Error::NotSupp),
        }
    }

    /// `bpf_ringbuf_reserve`: a record of `size` bytes, busy until it is
    /// submitted or discarded. `None` when the ring has no room.
    pub fn ring_reserve(&self, size: u64) -> Option<Value> {
        let Kind::Ring(r) = &self.kind else {
            return None;
        };
        let n = r.data.len() as u64;
        if size > n - RING_HDR as u64 {
            return None;
        }
        let total = (size + RING_HDR as u64 + 7) & !7;
        let mut pos = r.pos.lock();
        let (cons, prod) = *pos;
        if prod - cons + total > n {
            return None;
        }
        let mask = r.data.len() - 1;
        let hdr = (prod & mask as u64) as usize;
        r.data.store(hdr, 4, size | RING_BUSY as u64);
        r.data.store(hdr + 4, 4, 0);
        pos.1 = prod + total;
        Some(Value {
            mem: r.data.clone(),
            base: hdr + RING_HDR,
            len: size as usize,
            mask: Some(mask),
        })
    }

    /// `bpf_ringbuf_submit` / `bpf_ringbuf_discard` of a record from
    /// [`Map::ring_reserve`] on this map.
    pub fn ring_commit(&self, rec: &Value, discard: bool) -> bool {
        let Kind::Ring(r) = &self.kind else {
            return false;
        };
        if !Arc::ptr_eq(&rec.mem, &r.data) || rec.base < RING_HDR {
            return false;
        }
        let hdr = rec.base - RING_HDR;
        let flag = if discard { RING_DISCARD } else { 0 };
        r.data
            .atomic(hdr, 4, |old| {
                Some(((old as u32 & !RING_BUSY) | flag) as u64)
            })
            .is_some()
    }

    /// `bpf_ringbuf_output`: reserve, copy `data` in, submit.
    pub fn ring_output(&self, data: &[u8]) -> bool {
        match self.ring_reserve(data.len() as u64) {
            Some(rec) => {
                rec.write(0, data);
                self.ring_commit(&rec, false)
            }
            None => false,
        }
    }

    /// `bpf_ringbuf_query`.
    pub fn ring_query(&self, what: u64) -> u64 {
        let Kind::Ring(r) = &self.kind else {
            return 0;
        };
        let (cons, prod) = *r.pos.lock();
        match what {
            0 => prod - cons,
            1 => r.data.len() as u64,
            2 => cons,
            3 => prod,
            _ => 0,
        }
    }
}

fn new_elem(value: &[u8]) -> Result<Arc<Bytes>> {
    let b = Bytes::zeroed(value.len()).ok_or(Error::NoMem)?;
    b.write(0, value);
    Ok(Arc::new(b))
}
