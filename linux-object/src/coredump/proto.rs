//! The `@@` coredump socket protocol (`include/uapi/linux/coredump.h`,
//! `coredump_sock_request`): the kernel sends a `struct coredump_req`, the
//! server answers with a `struct coredump_ack` naming how the dump is to
//! go, and the kernel answers that with a one-word mark before any dump
//! byte. Only the decisions live here; the socket I/O is the caller's.

/// `COREDUMP_KERNEL`: the kernel writes the dump to the socket.
pub const COREDUMP_KERNEL: u64 = 1 << 0;
/// `COREDUMP_USERSPACE`: the server makes the dump itself.
pub const COREDUMP_USERSPACE: u64 = 1 << 1;
/// `COREDUMP_REJECT`: no dump at all.
pub const COREDUMP_REJECT: u64 = 1 << 2;
/// `COREDUMP_WAIT`: the dying process waits for the server to hang up.
pub const COREDUMP_WAIT: u64 = 1 << 3;
/// `COREDUMP_RECORDS`: the dump goes as a sequence of records.
pub const COREDUMP_RECORDS: u64 = 1 << 4;
/// `COREDUMP_SPARSE`: holes go as zero records, not as zeroes.
pub const COREDUMP_SPARSE: u64 = 1 << 5;
/// `COREDUMP_MEMORY_TYPES`: the ack's `memory_types` choose what is dumped.
pub const COREDUMP_MEMORY_TYPES: u64 = 1 << 6;

/// Every flag this kernel offers in `coredump_req.mask`.
pub const SUPPORTED: u64 = COREDUMP_KERNEL
    | COREDUMP_USERSPACE
    | COREDUMP_REJECT
    | COREDUMP_WAIT
    | COREDUMP_RECORDS
    | COREDUMP_SPARSE
    | COREDUMP_MEMORY_TYPES;

/// `COREDUMP_MEMORY_ALL`: the nine memory types, the bits of
/// `coredump_filter`.
pub const MEMORY_ALL: u64 = 0x1ff;

/// `COREDUMP_REQ_SIZE_VER1`: the request this kernel sends.
pub const REQ_SIZE: usize = 32;
/// `COREDUMP_ACK_SIZE_VER0`.
pub const ACK_SIZE_VER0: usize = 16;
/// `COREDUMP_ACK_SIZE_VER1`: the largest ack this kernel reads.
pub const ACK_SIZE_VER1: usize = 24;
/// `COREDUMP_RECORD_HEADER_SIZE_VER0`.
pub const RECORD_HEADER_SIZE: usize = 32;

/// `enum coredump_mark`: the word the kernel answers an ack with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum Mark {
    ReqAck = 0,
    MinSize = 1,
    MaxSize = 2,
    Unsupported = 3,
    Conflicting = 4,
}

/// `enum coredump_record_type`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum RecordType {
    Data = 0,
    End = 1,
    Zero = 2,
}

/// `struct coredump_req`, as the bytes that go on the socket.
pub fn request(memory_types: u64) -> [u8; REQ_SIZE] {
    let mut out = [0u8; REQ_SIZE];
    out[0..4].copy_from_slice(&(REQ_SIZE as u32).to_le_bytes());
    out[4..8].copy_from_slice(&(ACK_SIZE_VER1 as u32).to_le_bytes());
    out[8..16].copy_from_slice(&SUPPORTED.to_le_bytes());
    out[16..24].copy_from_slice(&memory_types.to_le_bytes());
    out[24..32].copy_from_slice(&MEMORY_ALL.to_le_bytes());
    out
}

/// `struct coredump_record_header` for `len` bytes at `offset`.
pub fn record_header(kind: RecordType, offset: u64, len: u64) -> [u8; RECORD_HEADER_SIZE] {
    let mut out = [0u8; RECORD_HEADER_SIZE];
    out[0..4].copy_from_slice(&(RECORD_HEADER_SIZE as u32).to_le_bytes());
    out[4..8].copy_from_slice(&(kind as u32).to_le_bytes());
    // flags (8..16) stay zero: none is defined.
    out[16..24].copy_from_slice(&offset.to_le_bytes());
    out[24..32].copy_from_slice(&len.to_le_bytes());
    out
}

/// What the first four bytes of an ack say about its size: `Ok(size)` to
/// read that many, or the mark that refuses it.
pub fn ack_size(peeked: [u8; 4]) -> Result<usize, Mark> {
    let size = u32::from_le_bytes(peeked) as usize;
    if size < ACK_SIZE_VER0 {
        Err(Mark::MinSize)
    } else if size > ACK_SIZE_VER1 {
        Err(Mark::MaxSize)
    } else {
        Ok(size)
    }
}

/// What the server chose.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Accepted {
    /// The flags it raised, all of them ones this kernel offered.
    pub mask: u64,
    /// The memory types to dump: its own with `COREDUMP_MEMORY_TYPES`,
    /// the task's otherwise.
    pub memory_types: u64,
}

/// The checks `coredump_sock_request` makes of a whole ack, in its order.
/// `ack` is exactly the `size` bytes [`ack_size`] allowed; `task_types` are
/// the memory types the task selected. `Err(None)` is an ack that is not
/// what it said (its size field changed between the peek and the read):
/// the kernel gives up without a mark then.
pub fn check_ack(ack: &[u8], task_types: u64) -> Result<Accepted, Option<Mark>> {
    let usize = ack.len();
    let word32 = |o: usize| u32::from_le_bytes([ack[o], ack[o + 1], ack[o + 2], ack[o + 3]]);
    let word64 = |o: usize| {
        let mut b = [0u8; 8];
        b.copy_from_slice(&ack[o..o + 8]);
        u64::from_le_bytes(b)
    };
    if usize < ACK_SIZE_VER0 || word32(0) as usize != usize {
        return Err(None);
    }
    let spare = word32(4);
    let mask = word64(8);
    let memory_types = if usize >= ACK_SIZE_VER1 {
        word64(16)
    } else {
        0
    };
    if mask & !SUPPORTED != 0 {
        return Err(Some(Mark::Unsupported));
    }
    if (mask & (COREDUMP_USERSPACE | COREDUMP_KERNEL | COREDUMP_REJECT)).count_ones() != 1 {
        return Err(Some(Mark::Conflicting));
    }
    if spare != 0 {
        return Err(Some(Mark::Unsupported));
    }
    if mask & COREDUMP_RECORDS != 0 && mask & COREDUMP_KERNEL == 0 {
        return Err(Some(Mark::Conflicting));
    }
    if mask & COREDUMP_SPARSE != 0 && mask & COREDUMP_RECORDS == 0 {
        return Err(Some(Mark::Conflicting));
    }
    if mask & COREDUMP_MEMORY_TYPES != 0 {
        if usize < ACK_SIZE_VER1 {
            return Err(Some(Mark::MinSize));
        }
        if mask & COREDUMP_KERNEL == 0 {
            return Err(Some(Mark::Conflicting));
        }
        if memory_types & !MEMORY_ALL != 0 {
            return Err(Some(Mark::Unsupported));
        }
    } else if memory_types != 0 {
        return Err(Some(Mark::Unsupported));
    }
    Ok(Accepted {
        mask,
        memory_types: if mask & COREDUMP_MEMORY_TYPES != 0 {
            memory_types
        } else {
            task_types
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;
    #[allow(unused_imports)]
    use core::convert::TryInto;

    fn ack(size: u32, spare: u32, mask: u64, types: Option<u64>) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&size.to_le_bytes());
        v.extend_from_slice(&spare.to_le_bytes());
        v.extend_from_slice(&mask.to_le_bytes());
        if let Some(t) = types {
            v.extend_from_slice(&t.to_le_bytes());
        }
        v.resize(size as usize, 0);
        v
    }

    #[test]
    fn the_request_offers_every_feature_and_the_task_types() {
        let r = request(0x33);
        assert_eq!(u32::from_le_bytes(r[0..4].try_into().unwrap()), 32);
        assert_eq!(u32::from_le_bytes(r[4..8].try_into().unwrap()), 24);
        assert_eq!(u64::from_le_bytes(r[8..16].try_into().unwrap()), 0x7f);
        assert_eq!(u64::from_le_bytes(r[16..24].try_into().unwrap()), 0x33);
        assert_eq!(u64::from_le_bytes(r[24..32].try_into().unwrap()), 0x1ff);
    }

    #[test]
    fn the_size_is_held_to_the_two_versions() {
        assert_eq!(ack_size(15u32.to_le_bytes()), Err(Mark::MinSize));
        assert_eq!(ack_size(25u32.to_le_bytes()), Err(Mark::MaxSize));
        assert_eq!(ack_size(16u32.to_le_bytes()), Ok(16));
        assert_eq!(ack_size(20u32.to_le_bytes()), Ok(20));
        assert_eq!(ack_size(24u32.to_le_bytes()), Ok(24));
    }

    #[test]
    fn exactly_one_of_kernel_userspace_reject() {
        assert_eq!(
            check_ack(&ack(16, 0, COREDUMP_KERNEL | COREDUMP_WAIT, None), 0x33),
            Ok(Accepted {
                mask: COREDUMP_KERNEL | COREDUMP_WAIT,
                memory_types: 0x33
            })
        );
        assert_eq!(
            check_ack(&ack(16, 0, COREDUMP_KERNEL | COREDUMP_USERSPACE, None), 0),
            Err(Some(Mark::Conflicting))
        );
        assert_eq!(
            check_ack(&ack(16, 0, COREDUMP_WAIT, None), 0),
            Err(Some(Mark::Conflicting))
        );
        assert_eq!(
            check_ack(&ack(16, 0, 1 << 7, None), 0),
            Err(Some(Mark::Unsupported))
        );
    }

    #[test]
    fn records_need_the_kernel_and_sparse_needs_records() {
        assert_eq!(
            check_ack(&ack(16, 0, COREDUMP_USERSPACE | COREDUMP_RECORDS, None), 0),
            Err(Some(Mark::Conflicting))
        );
        assert_eq!(
            check_ack(&ack(16, 0, COREDUMP_KERNEL | COREDUMP_SPARSE, None), 0),
            Err(Some(Mark::Conflicting))
        );
        assert!(check_ack(
            &ack(
                16,
                0,
                COREDUMP_KERNEL | COREDUMP_RECORDS | COREDUMP_SPARSE,
                None
            ),
            0
        )
        .is_ok());
    }

    #[test]
    fn spare_and_unused_memory_types_must_be_zero() {
        assert_eq!(
            check_ack(&ack(16, 1, COREDUMP_KERNEL, None), 0),
            Err(Some(Mark::Unsupported))
        );
        assert_eq!(
            check_ack(&ack(24, 0, COREDUMP_KERNEL, Some(1)), 0),
            Err(Some(Mark::Unsupported))
        );
    }

    #[test]
    fn memory_types_replace_the_tasks_and_need_the_whole_field() {
        let m = COREDUMP_KERNEL | COREDUMP_MEMORY_TYPES;
        assert_eq!(
            check_ack(&ack(24, 0, m, Some(0x2)), 0x33),
            Ok(Accepted {
                mask: m,
                memory_types: 0x2
            })
        );
        assert_eq!(
            check_ack(&ack(24, 0, m, Some(0)), 0x33)
                .unwrap()
                .memory_types,
            0
        );
        assert_eq!(
            check_ack(&ack(20, 0, m, None), 0x33),
            Err(Some(Mark::MinSize))
        );
        assert_eq!(
            check_ack(
                &ack(24, 0, COREDUMP_USERSPACE | COREDUMP_MEMORY_TYPES, Some(1)),
                0
            ),
            Err(Some(Mark::Conflicting))
        );
        assert_eq!(
            check_ack(&ack(24, 0, m, Some(0x200)), 0),
            Err(Some(Mark::Unsupported))
        );
    }

    #[test]
    fn an_ack_whose_size_moved_is_dropped_without_a_mark() {
        let mut a = ack(24, 0, COREDUMP_KERNEL, None);
        a.truncate(16);
        assert_eq!(check_ack(&a, 0), Err(None));
    }

    #[test]
    fn a_record_header_is_the_uapi_layout() {
        let h = record_header(RecordType::Zero, 4096, 8192);
        assert_eq!(u32::from_le_bytes(h[0..4].try_into().unwrap()), 32);
        assert_eq!(u32::from_le_bytes(h[4..8].try_into().unwrap()), 2);
        assert_eq!(u64::from_le_bytes(h[8..16].try_into().unwrap()), 0);
        assert_eq!(u64::from_le_bytes(h[16..24].try_into().unwrap()), 4096);
        assert_eq!(u64::from_le_bytes(h[24..32].try_into().unwrap()), 8192);
    }
}
