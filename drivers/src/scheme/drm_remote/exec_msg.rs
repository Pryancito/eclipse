//! An `EXEC`'s message (what [`super::ioctl::message`] makes of
//! `DRM_IOCTL_NOUVEAU_EXEC`) read, and its signals changed, by the DRM
//! core's job queue: Linux's `drm_sched` takes the job at the ioctl and
//! pushes it to the ring once its dependencies have signaled, and the
//! queue keeps the job as this message until then.
//!
//! The message: the DRM file (u64), the argument word (u64), the 40-byte
//! `struct drm_nouveau_exec` (`channel`@0, `push_count`@4, `wait_count`@8,
//! `sig_count`@12, `wait_ptr`@16, `sig_ptr`@24, `push_ptr`@32), then the
//! pushes (16 bytes each), the waits and the signals (`struct
//! drm_nouveau_sync`, 16 bytes: `flags`@0, `handle`@4, `timeline_value`@8),
//! in [`super::ioctl::NESTED`]'s order.

use alloc::vec::Vec;
use core::convert::TryInto;

/// Bytes ahead of the struct: the file and the argument word.
const HEAD: usize = 16;
/// `struct drm_nouveau_exec`.
const EXEC: usize = 40;
/// `struct drm_nouveau_exec_push`.
const PUSH: usize = 16;
/// `struct drm_nouveau_sync`.
const SYNC: usize = 16;
/// `DRM_NOUVEAU_SYNC_SYNCOBJ`, `_TIMELINE_SYNCOBJ` and the type mask.
const SYNC_SYNCOBJ: u32 = 0;
const SYNC_TIMELINE_SYNCOBJ: u32 = 1;
const SYNC_TYPE_MASK: u32 = 0xf;

/// One wait or signal of an `EXEC`: the syncobj, and the point (a binary
/// one's is 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sync {
    pub handle: u32,
    pub point: u64,
    pub timeline: bool,
}

/// What the queue needs to know of an `EXEC`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Exec {
    pub file: u64,
    pub channel: u32,
    pub push_count: u32,
    pub waits: Vec<Sync>,
    pub sigs: Vec<Sync>,
}

impl Exec {
    /// The waits' handles and points, as the syncobj waits take them.
    pub fn wait_lists(&self) -> (Vec<u32>, Vec<u64>) {
        (
            self.waits.iter().map(|s| s.handle).collect(),
            self.waits.iter().map(|s| s.point).collect(),
        )
    }
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

fn syncs(b: &[u8], at: usize, n: usize) -> Option<Vec<Sync>> {
    (0..n)
        .map(|i| {
            let e = at + i * SYNC;
            let flags = u32_at(b, e)?;
            let handle = u32_at(b, e + 4)?;
            let value = u64_at(b, e + 8)?;
            match flags & SYNC_TYPE_MASK {
                SYNC_SYNCOBJ => Some(Sync {
                    handle,
                    point: 1,
                    timeline: false,
                }),
                SYNC_TIMELINE_SYNCOBJ => Some(Sync {
                    handle,
                    point: value,
                    timeline: true,
                }),
                _ => None,
            }
        })
        .collect()
}

/// Where the arrays start, and the counts, of a message that holds all
/// of them and nothing more.
fn layout(msg: &[u8]) -> Option<(usize, usize, usize, usize)> {
    let push = u32_at(msg, HEAD + 4)? as usize;
    let waits = u32_at(msg, HEAD + 8)? as usize;
    let sigs = u32_at(msg, HEAD + 12)? as usize;
    let pushes_at = HEAD + EXEC;
    let waits_at = pushes_at.checked_add(push.checked_mul(PUSH)?)?;
    let sigs_at = waits_at.checked_add(waits.checked_mul(SYNC)?)?;
    let end = sigs_at.checked_add(sigs.checked_mul(SYNC)?)?;
    (end == msg.len()).then_some((waits_at, sigs_at, waits, sigs))
}

/// The `EXEC` in `msg`; `None` for a message that is not one, or with a
/// wait or signal of a type only the driver knows (it answers those).
pub fn parse(msg: &[u8]) -> Option<Exec> {
    let (waits_at, sigs_at, waits, sigs) = layout(msg)?;
    Some(Exec {
        file: u64_at(msg, 0)?,
        channel: u32_at(msg, HEAD)?,
        push_count: u32_at(msg, HEAD + 4)?,
        waits: syncs(msg, waits_at, waits)?,
        sigs: syncs(msg, sigs_at, sigs)?,
    })
}

/// `msg` with its signals replaced by one, binary, on `handle`: the job's
/// own fence, which the queue has already linked every signal the caller
/// asked for to. A message with no signals gets that one signal too: the
/// job's fence is what a buffer wait (`CPU_PREP`, a scanout, an
/// `EXPORT_SYNC_FILE`) takes for a job still in the queue, whether or not
/// the caller asked to be told, as Linux's job has its scheduler fence
/// either way. `None` for a message that is not an `EXEC`. (The driver's
/// end points the struct at the arrays it rebuilds from the counts, so
/// `sig_ptr` need not change.)
pub fn with_one_sig(msg: &[u8], handle: u32) -> Option<Vec<u8>> {
    let (_, sigs_at, _, _) = layout(msg)?;
    let mut out = Vec::with_capacity(sigs_at + SYNC);
    out.extend_from_slice(&msg[..sigs_at]);
    out[HEAD + 12..HEAD + 16].copy_from_slice(&1u32.to_le_bytes());
    out.extend_from_slice(&SYNC_SYNCOBJ.to_le_bytes());
    out.extend_from_slice(&handle.to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes());
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(pushes: u32, waits: &[(u32, u32, u64)], sigs: &[(u32, u32, u64)]) -> Vec<u8> {
        let mut m = Vec::new();
        m.extend_from_slice(&0x1234u64.to_le_bytes());
        m.extend_from_slice(&0xdead_0000u64.to_le_bytes());
        m.extend_from_slice(&7u32.to_le_bytes());
        m.extend_from_slice(&pushes.to_le_bytes());
        m.extend_from_slice(&(waits.len() as u32).to_le_bytes());
        m.extend_from_slice(&(sigs.len() as u32).to_le_bytes());
        m.extend_from_slice(&0x1000u64.to_le_bytes());
        m.extend_from_slice(&0x2000u64.to_le_bytes());
        m.extend_from_slice(&0x3000u64.to_le_bytes());
        for i in 0..pushes {
            m.extend_from_slice(&(0x10_0000u64 * (i as u64 + 1)).to_le_bytes());
            m.extend_from_slice(&64u32.to_le_bytes());
            m.extend_from_slice(&0u32.to_le_bytes());
        }
        for &(f, h, v) in waits.iter().chain(sigs) {
            m.extend_from_slice(&f.to_le_bytes());
            m.extend_from_slice(&h.to_le_bytes());
            m.extend_from_slice(&v.to_le_bytes());
        }
        m
    }

    #[test]
    fn an_exec_is_read_with_its_waits_and_signals() {
        let m = msg(2, &[(0, 5, 99), (1, 6, 42)], &[(1, 8, 43)]);
        let e = parse(&m).unwrap();
        assert_eq!(e.file, 0x1234);
        assert_eq!(e.channel, 7);
        assert_eq!(e.push_count, 2);
        assert_eq!(
            e.waits,
            [
                Sync {
                    handle: 5,
                    point: 1,
                    timeline: false
                },
                Sync {
                    handle: 6,
                    point: 42,
                    timeline: true
                }
            ]
        );
        assert_eq!(e.wait_lists(), (alloc::vec![5, 6], alloc::vec![1, 42]));
        assert_eq!(
            e.sigs,
            [Sync {
                handle: 8,
                point: 43,
                timeline: true
            }]
        );
    }

    #[test]
    fn a_sync_of_another_type_or_a_short_message_is_left_to_the_driver() {
        assert!(parse(&msg(1, &[(2, 5, 0)], &[])).is_none());
        let m = msg(1, &[(0, 5, 0)], &[]);
        assert!(parse(&m[..m.len() - 1]).is_none());
        assert!(parse(&[]).is_none());
    }

    #[test]
    fn the_signals_become_the_jobs_own_fence() {
        let m = msg(1, &[(0, 5, 0)], &[(1, 8, 43), (0, 9, 0)]);
        let out = with_one_sig(&m, 77).unwrap();
        let e = parse(&out).unwrap();
        assert_eq!(
            e.sigs,
            [Sync {
                handle: 77,
                point: 1,
                timeline: false
            }]
        );
        // Everything ahead of the signals as it was, the count aside.
        assert_eq!(e.waits, parse(&m).unwrap().waits);
        assert_eq!(out[..HEAD + 12], m[..HEAD + 12]);
        assert_eq!(
            out[HEAD + 16..m.len() - 2 * SYNC],
            m[HEAD + 16..m.len() - 2 * SYNC]
        );
        // No signals: the job's fence is its one signal all the same.
        let bare = msg(1, &[], &[]);
        let out = with_one_sig(&bare, 77).expect("an EXEC");
        let e = parse(&out).unwrap();
        assert_eq!(
            e.sigs,
            [Sync {
                handle: 77,
                point: 1,
                timeline: false
            }]
        );
        assert_eq!(out.len(), bare.len() + SYNC);
        assert!(
            with_one_sig(&bare[..bare.len() - 1], 77).is_none(),
            "not an EXEC"
        );
    }
}
