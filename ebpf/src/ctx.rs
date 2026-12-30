//! The context a program is handed in r1, per program type.
//!
//! A socket filter gets a `struct __sk_buff`. Here it is a copy, built for
//! the run ([`SkBuff`]), not the kernel's own packet: the program reads the
//! fields the table below lets it, writes only `cb[]`, and the copy goes
//! away with the run.

use crate::prog_type;

/// `sizeof(struct __sk_buff)` in the UAPI this follows (Linux 6.x).
pub const SK_BUFF_SIZE: usize = 192;

/// Offsets of the `struct __sk_buff` fields a socket filter may read.
pub mod skb {
    pub const LEN: usize = 0;
    pub const PKT_TYPE: usize = 4;
    pub const MARK: usize = 8;
    pub const QUEUE_MAPPING: usize = 12;
    pub const PROTOCOL: usize = 16;
    pub const VLAN_PRESENT: usize = 20;
    pub const VLAN_TCI: usize = 24;
    pub const VLAN_PROTO: usize = 28;
    pub const PRIORITY: usize = 32;
    pub const INGRESS_IFINDEX: usize = 36;
    pub const IFINDEX: usize = 40;
    pub const TC_INDEX: usize = 44;
    pub const CB: usize = 48;
    pub const CB_END: usize = 68;
    pub const HASH: usize = 68;
    pub const NAPI_ID: usize = 84;
    pub const GSO_SEGS: usize = 164;
    pub const GSO_SIZE: usize = 176;
}

/// How a program of some type may touch its context at `off`, `size` bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
}

/// Whether a program of `prog_type` may make this access to its context.
/// Every allowed access is a whole field (or, for the tracing types, a
/// naturally aligned piece of the register file): nothing straddles.
pub fn valid(prog_type: u32, off: i64, size: usize, access: Access) -> bool {
    if off < 0 || off % size as i64 != 0 {
        return false;
    }
    let off = off as usize;
    match prog_type {
        prog_type::SOCKET_FILTER => {
            use skb::*;
            // `sk_filter_is_valid_access`: writes only to `cb[]`, reads of
            // the plain `u32` fields. `data`/`data_end` (direct packet
            // access), `tc_classid`, the socket's addresses and ports,
            // `tstamp`, `wire_len` and the pointers are not a socket
            // filter's.
            if size != 4 {
                return false;
            }
            match access {
                Access::Write => (CB..CB_END).contains(&off),
                Access::Read => off < 72 || off == NAPI_ID || off == GSO_SEGS || off == GSO_SIZE,
            }
        }
        // `kprobe_prog_is_valid_access`: reads of `struct pt_regs`.
        prog_type::KPROBE => access == Access::Read && off + size <= PT_REGS_SIZE,
        // A tracepoint's record: reads, up to `PERF_MAX_TRACE_SIZE`.
        prog_type::TRACEPOINT => access == Access::Read && off + size <= 2048,
        _ => false,
    }
}

/// `sizeof(struct pt_regs)` as a kprobe program sees it.
#[cfg(target_arch = "x86_64")]
pub const PT_REGS_SIZE: usize = 21 * 8;
#[cfg(target_arch = "aarch64")]
pub const PT_REGS_SIZE: usize = 34 * 8;
#[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
pub const PT_REGS_SIZE: usize = 32 * 8;

/// The context bytes of one run, and how big they are for each type.
pub fn size(prog_type: u32) -> usize {
    match prog_type {
        prog_type::SOCKET_FILTER => SK_BUFF_SIZE,
        prog_type::KPROBE => PT_REGS_SIZE,
        prog_type::TRACEPOINT => 2048,
        _ => 0,
    }
}

/// What a socket filter is told about the packet it looks at.
#[derive(Clone, Copy, Debug, Default)]
pub struct SkBuff {
    pub len: u32,
    pub protocol: u32,
    pub ifindex: u32,
    pub mark: u32,
    pub priority: u32,
}

impl SkBuff {
    /// The `struct __sk_buff` of this packet.
    pub fn to_bytes(&self) -> [u8; SK_BUFF_SIZE] {
        let mut b = [0u8; SK_BUFF_SIZE];
        let mut put = |off: usize, v: u32| b[off..off + 4].copy_from_slice(&v.to_le_bytes());
        put(skb::LEN, self.len);
        put(skb::PROTOCOL, self.protocol);
        put(skb::IFINDEX, self.ifindex);
        put(skb::INGRESS_IFINDEX, self.ifindex);
        put(skb::MARK, self.mark);
        put(skb::PRIORITY, self.priority);
        b
    }
}
