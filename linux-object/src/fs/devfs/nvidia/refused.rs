//! What the RM refused, in dmesg.
//!
//! An RM escape answers in two places: the ioctl's return, and the status
//! the RM writes into the payload. libcuda gives up on either (a host
//! allocation it cannot finish is CUDA_ERROR_OPERATING_SYSTEM), but only
//! the first shows as a failed system call. So each refusal in a payload
//! is logged the first time it is seen for its escape, its class, control
//! or function, and its status, with who asked:
//!
//! ```text
//! [nvidiactl] pid 1086 (cuda-probe): RM_ALLOC class 0x3e: RM status 0x51
//! ```
//!
//! At most [`MAX_LINES`] lines in one boot.

use alloc::collections::BTreeSet;
use lock::Mutex;

use super::{caller_name_bytes, esc, nvctl, u32_at, u64_at, NV_OK};

/// The refusals logged so far: escape, what it was of, status.
static SEEN: Mutex<BTreeSet<(u32, u32, u32)>> = Mutex::new(BTreeSet::new());

/// Enough for every refusal of one CUDA program that keeps failing, and
/// not so many that one that tries everything fills the log.
const MAX_LINES: usize = 128;

/// A refusal read out of a payload: what was asked, as text after the
/// escape's name, the key that tells it from others of that escape, and the
/// status.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Refusal {
    pub name: &'static str,
    pub what: &'static str,
    pub key: u32,
    pub extra: u64,
    pub status: u32,
}

/// The status escape `nr` left in `payload`, when it is not NV_OK and the
/// payload is one of the layouts here (nvos.h).
pub(super) fn refusal(nr: u32, payload: &[u8]) -> Option<Refusal> {
    let len = payload.len();
    // (name, what, offset of the key, offset of a 64-bit detail, offset of
    // the status), each offset only for a payload of that size.
    let (name, what, key, extra, status) = match (nr, len) {
        // NVOS21 and NVOS64: the class.
        (esc::RM_ALLOC, 32) => ("RM_ALLOC", "class", Some(12), None, 28),
        (esc::RM_ALLOC, 48) => ("RM_ALLOC", "class", Some(12), None, 44),
        // NVOS54: the control's command.
        (esc::RM_CONTROL, 32) => ("RM_CONTROL", "cmd", Some(8), None, 28),
        // NVOS02 with its fd: the class, and the limit.
        (esc::RM_ALLOC_MEMORY, 56) => ("RM_ALLOC_MEMORY", "class", Some(12), Some(32), 40),
        // NVOS32: the function, and the size.
        (esc::RM_VID_HEAP_CONTROL, 184) => ("RM_VID_HEAP_CONTROL", "function", Some(8), None, 20),
        // NVOS33 with its fd: the length.
        (esc::RM_MAP_MEMORY, 56) => ("RM_MAP_MEMORY", "length", None, Some(24), 40),
        // NVOS00, NVOS34, NVOS55.
        (esc::RM_FREE, 16) => ("RM_FREE", "", None, None, 12),
        (esc::RM_UNMAP_MEMORY, 32) => ("RM_UNMAP_MEMORY", "", None, None, 24),
        (esc::RM_DUP_OBJECT, 28) => ("RM_DUP_OBJECT", "", None, None, 24),
        _ => return None,
    };
    let status = u32_at(payload, status);
    if status == NV_OK {
        return None;
    }
    Some(Refusal {
        name,
        what,
        key: key.map_or(0, |at| u32_at(payload, at)),
        extra: extra.map_or(0, |at| u64_at(payload, at)),
        status,
    })
}

/// Log what escape `nr` refused in `payload`, if it did, and it is new.
pub(super) fn note(nr: u32, payload: &[u8], caller: &nvctl::Caller) {
    let Some(r) = refusal(nr, payload) else {
        return;
    };
    if !first(&mut SEEN.lock(), nr, &r) {
        return;
    }
    let who = core::str::from_utf8(caller_name_bytes(caller)).unwrap_or("?");
    match (r.what, r.extra) {
        ("", _) => zcore_drivers::klog_warn!(
            "[nvidiactl] pid {} ({}): {}: RM status {:#x}",
            caller.pid,
            who,
            r.name,
            r.status
        ),
        ("length", len) => zcore_drivers::klog_warn!(
            "[nvidiactl] pid {} ({}): {} of {:#x} bytes: RM status {:#x}",
            caller.pid,
            who,
            r.name,
            len,
            r.status
        ),
        (what, 0) => zcore_drivers::klog_warn!(
            "[nvidiactl] pid {} ({}): {} {} {:#x}: RM status {:#x}",
            caller.pid,
            who,
            r.name,
            what,
            r.key,
            r.status
        ),
        (what, extra) => zcore_drivers::klog_warn!(
            "[nvidiactl] pid {} ({}): {} {} {:#x}, limit {:#x}: RM status {:#x}",
            caller.pid,
            who,
            r.name,
            what,
            r.key,
            extra,
            r.status
        ),
    }
}

/// Whether `r` of escape `nr` is one to log, noting it if it is.
fn first(seen: &mut BTreeSet<(u32, u32, u32)>, nr: u32, r: &Refusal) -> bool {
    seen.len() < MAX_LINES && seen.insert((nr, r.key, r.status))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn put(b: &mut [u8], at: usize, v: u32) {
        b[at..at + 4].copy_from_slice(&v.to_le_bytes());
    }

    #[test]
    fn an_alloc_refused_names_its_class() {
        let mut p = [0u8; 32];
        put(&mut p, 12, 0x3e);
        assert_eq!(refusal(esc::RM_ALLOC, &p), None, "NV_OK is no refusal");
        put(&mut p, 28, 0x51);
        let r = refusal(esc::RM_ALLOC, &p).expect("refused");
        assert_eq!((r.name, r.key, r.status), ("RM_ALLOC", 0x3e, 0x51));
        let mut p = [0u8; 48];
        put(&mut p, 12, 0x71);
        put(&mut p, 44, 0x1f);
        let r = refusal(esc::RM_ALLOC, &p).expect("NVOS64 refused");
        assert_eq!((r.key, r.status), (0x71, 0x1f));
    }

    #[test]
    fn a_map_refused_says_how_long() {
        let mut p = [0u8; 56];
        p[24..32].copy_from_slice(&(64u64 << 20).to_le_bytes());
        put(&mut p, 40, 0x1a);
        let r = refusal(esc::RM_MAP_MEMORY, &p).expect("refused");
        assert_eq!((r.extra, r.status), (64 << 20, 0x1a));
    }

    /// Where each of the others has its status and what it was of (nvos.h).
    #[test]
    fn every_escape_is_read_where_its_struct_has_it() {
        for (nr, len, name, key, status) in [
            (esc::RM_CONTROL, 32, "RM_CONTROL", Some(8), 28),
            (esc::RM_ALLOC_MEMORY, 56, "RM_ALLOC_MEMORY", Some(12), 40),
            (
                esc::RM_VID_HEAP_CONTROL,
                184,
                "RM_VID_HEAP_CONTROL",
                Some(8),
                20,
            ),
            (esc::RM_FREE, 16, "RM_FREE", None, 12),
            (esc::RM_UNMAP_MEMORY, 32, "RM_UNMAP_MEMORY", None, 24),
            (esc::RM_DUP_OBJECT, 28, "RM_DUP_OBJECT", None, 24),
        ] {
            let mut p = alloc::vec![0u8; len];
            if let Some(key) = key {
                put(&mut p, key, 0xabcd);
            }
            assert_eq!(refusal(nr, &p), None, "{name} said NV_OK");
            put(&mut p, status, 0x51);
            let r = refusal(nr, &p).expect(name);
            assert_eq!((r.name, r.status), (name, 0x51));
            assert_eq!(r.key, key.map_or(0, |_| 0xabcd), "{name}");
        }
    }

    #[test]
    fn a_payload_of_another_size_is_not_read() {
        assert_eq!(refusal(esc::RM_CONTROL, &[0xffu8; 31]), None);
        assert_eq!(refusal(esc::RM_SHARE, &[0xffu8; 64]), None);
    }

    #[test]
    fn each_refusal_once_and_no_more_than_the_cap() {
        let mut seen = BTreeSet::new();
        let r = |key, status| Refusal {
            name: "RM_CONTROL",
            what: "cmd",
            key,
            extra: 0,
            status,
        };
        assert!(first(&mut seen, esc::RM_CONTROL, &r(1, 0x56)));
        assert!(!first(&mut seen, esc::RM_CONTROL, &r(1, 0x56)));
        assert!(first(&mut seen, esc::RM_CONTROL, &r(1, 0x1f)));
        for k in 2..(MAX_LINES as u32 + 10) {
            first(&mut seen, esc::RM_CONTROL, &r(k, 0x56));
        }
        assert_eq!(seen.len(), MAX_LINES);
    }
}
