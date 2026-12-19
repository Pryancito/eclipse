//! What hunter keeps its verdicts on a program under, when the program runs
//! from the file's page cache.
//!
//! The page cache outlives a write to the file and keeps its object id, so
//! that id could not be the key: a rewritten program would have been handed
//! the digest, or the clean bill, of the old one. With no key at all, every
//! `execve` of a program hunter has pins or signatures for read the whole file
//! again (8 s an exec for a 100 MB program under QEMU), which is what threw
//! away running from the page cache in the first place.
//!
//! The key here is a token that stands for "these bytes": one is handed out
//! for a file only while nothing can be changing it, and it stops being given
//! the moment anything may have. Never reused, so a verdict kept under an old
//! token is never found again.
//!
//! * Every change to the file's bytes moves its sequence number, a seqlock of
//!   sorts: `write(2)` and `truncate` make it odd while they run ([`writing`])
//!   and even again after; a change already made underneath the cache (a
//!   reflink, a writeback, a write found afterwards) moves it by two
//!   ([`changed`]). An odd number gives no token.
//! * A file whose cache was ever handed out `MAP_SHARED` gives no token for as
//!   long as that cache lives: a store through such a mapping changes the
//!   bytes with no call this module could see. The registry's shared set says
//!   so, and it only forgets a key when the cache itself goes; a new cache is
//!   a new object, and a new object is a new token.
//! * The token also stands for the file's size, `mtime` and cache object: a
//!   change made by a path that has no hook here but moves either still gives
//!   a new one.
//! * A verdict counts only if all of that still held after the scan
//!   ([`ContentKey::still_holds`]): otherwise it is forgotten again.
//!
//! What this does not do is hold the file still: Eclipse has no `ETXTBSY`,
//! so the bytes can change under a running program whatever hunter answered,
//! with or without a token. A token never makes that window any wider.

use alloc::collections::BTreeMap;
use core::sync::atomic::{fence, AtomicU64, Ordering};

use lazy_static::lazy_static;
use lock::Mutex;
use rcore_fs::vfs::{FileType, Metadata};
use zircon_object::object::KObjectBase;

/// Sequence numbers, by file: a collision only makes two files share one,
/// so a change to one costs the other its token too. Never the other way.
const SLOTS: usize = 4096;
static SEQ: [AtomicU64; SLOTS] = [const { AtomicU64::new(0) }; SLOTS];

fn slot(dev: usize, ino: usize) -> &'static AtomicU64 {
    let h = (dev as u64)
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .rotate_left(17)
        ^ (ino as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F);
    &SEQ[(h >> 32) as usize % SLOTS]
}

fn of_file(md: Option<&Metadata>) -> Option<&Metadata> {
    md.filter(|md| md.type_ == FileType::File)
}

/// The bytes of the file `md` describes have changed already.
pub(crate) fn changed(md: Option<&Metadata>) {
    if let Some(md) = of_file(md) {
        slot(md.dev, md.inode).fetch_add(2, Ordering::SeqCst);
    }
}

/// The bytes of a file are being changed for as long as this lives.
pub(crate) struct Writing(&'static AtomicU64);

/// Before a change to the bytes of the file `md` describes: no token is
/// handed out for it until the answer is dropped, and none from before.
pub(crate) fn writing(md: Option<&Metadata>) -> Option<Writing> {
    let md = of_file(md)?;
    let seq = slot(md.dev, md.inode);
    seq.fetch_add(1, Ordering::SeqCst);
    Some(Writing(seq))
}

impl Drop for Writing {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

/// What a token was handed out for.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stands {
    seq: u64,
    cache: u64,
    size: usize,
    mtime: (i64, i32),
}

/// Tokens of the files run lately. A file that falls out is only scanned
/// again.
const MAX_TOKENS: usize = 1024;

lazy_static! {
    static ref TOKENS: Mutex<BTreeMap<(usize, usize), (Stands, u64)>> = Mutex::new(BTreeMap::new());
}

/// The key of one appraisal of a program run from its page cache.
pub struct ContentKey {
    seq: &'static AtomicU64,
    stands: Stands,
    /// What hunter keeps the verdicts under: from the space of kernel object
    /// ids, so no other image (a private copy, keyed by its object id) can
    /// ever have the same.
    pub token: u64,
}

/// The token of the file `md` describes, whose page cache `cache` (object
/// id) the program runs from: `None` while the bytes may be changing, or
/// may have been changed by a store through a mapping (`shared`).
pub(crate) fn key_of(md: &Metadata, cache: u64, shared: impl Fn() -> bool) -> Option<ContentKey> {
    let md = of_file(Some(md))?;
    let seq = slot(md.dev, md.inode);
    let now = seq.load(Ordering::SeqCst);
    if now & 1 != 0 || shared() {
        return None;
    }
    let stands = Stands {
        seq: now,
        cache,
        size: md.size,
        mtime: (md.mtime.sec, md.mtime.nsec),
    };
    let token = {
        let mut tokens = TOKENS.lock();
        match tokens.get(&(md.dev, md.inode)) {
            Some((was, token)) if *was == stands => *token,
            _ => {
                if tokens.len() >= MAX_TOKENS && !tokens.contains_key(&(md.dev, md.inode)) {
                    tokens.pop_first();
                }
                let token = KObjectBase::new_koid();
                tokens.insert((md.dev, md.inode), (stands, token));
                token
            }
        }
    };
    Some(ContentKey { seq, stands, token })
}

impl ContentKey {
    /// After the scan: whether the bytes it read were the ones the token
    /// stands for, the whole time. `shared` as for [`key_of`].
    pub fn still_holds(&self, shared: impl Fn() -> bool) -> bool {
        // The scan's reads come before the second look at the number.
        fence(Ordering::SeqCst);
        self.seq.load(Ordering::SeqCst) == self.stands.seq && !shared()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcore_fs::vfs::Timespec;

    fn file(ino: usize) -> Metadata {
        Metadata {
            dev: 0xe1ec,
            inode: ino,
            size: 4096,
            blk_size: 4096,
            blocks: 1,
            atime: Timespec { sec: 1, nsec: 0 },
            mtime: Timespec { sec: 1, nsec: 0 },
            ctime: Timespec { sec: 1, nsec: 0 },
            type_: FileType::File,
            mode: 0o755,
            nlinks: 1,
            uid: 0,
            gid: 0,
            rdev: 0,
        }
    }

    #[test]
    fn the_same_bytes_keep_their_token_and_a_change_gives_a_new_one() {
        let md = file(0x5e01);
        let a = key_of(&md, 7, || false).unwrap();
        assert!(a.still_holds(|| false));
        assert_eq!(key_of(&md, 7, || false).unwrap().token, a.token);
        changed(Some(&md));
        assert!(!a.still_holds(|| false));
        let b = key_of(&md, 7, || false).unwrap();
        assert_ne!(b.token, a.token);
    }

    #[test]
    fn no_token_while_a_write_runs_and_a_scan_across_one_does_not_count() {
        let md = file(0x5e02);
        let before = key_of(&md, 7, || false).unwrap();
        let w = writing(Some(&md));
        assert!(key_of(&md, 7, || false).is_none());
        assert!(!before.still_holds(|| false));
        drop(w);
        let after = key_of(&md, 7, || false).unwrap();
        assert_ne!(after.token, before.token);
        assert!(!before.still_holds(|| false));
    }

    #[test]
    fn a_shared_cache_size_mtime_or_new_cache_gives_no_reuse() {
        let mut md = file(0x5e03);
        assert!(key_of(&md, 7, || true).is_none());
        let a = key_of(&md, 7, || false).unwrap();
        assert!(!a.still_holds(|| true));
        assert_ne!(key_of(&md, 8, || false).unwrap().token, a.token);
        let b = key_of(&md, 8, || false).unwrap();
        md.size += 1;
        assert_ne!(key_of(&md, 8, || false).unwrap().token, b.token);
        let c = key_of(&md, 8, || false).unwrap();
        md.mtime.nsec += 1;
        assert_ne!(key_of(&md, 8, || false).unwrap().token, c.token);
    }

    #[test]
    fn a_directory_has_no_token() {
        let mut md = file(0x5e04);
        md.type_ = FileType::Dir;
        assert!(key_of(&md, 7, || false).is_none());
        assert!(writing(Some(&md)).is_none());
    }
}
