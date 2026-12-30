//! The superblock's write-back error (`sb->s_wb_err`): a write that could
//! not reach the disk is reported by `syncfs(2)` once to every open file
//! description that has not yet seen it (`errseq_check_and_advance`), even
//! after the disk works again (generic/484).

use alloc::collections::BTreeMap;
use alloc::sync::{Arc, Weak};
use linux_object::error::{LxError, LxResult};
use linux_object::fs::File;
use lock::Mutex;

/// The error sequence of one filesystem: how many errors it has had, and
/// whether someone has been told of the last one.
#[derive(Clone, Copy, Default)]
struct Seq {
    count: u32,
    seen: bool,
}

/// By the filesystem's `st_dev`.
static SB_ERR: Mutex<BTreeMap<u64, Seq>> = Mutex::new(BTreeMap::new());
/// What each open file description last saw (`f->f_sb_err`), by its address.
static SAMPLES: Mutex<BTreeMap<usize, (Weak<File>, u32)>> = Mutex::new(BTreeMap::new());

fn dev_of(file: &File) -> Option<u64> {
    file.metadata().ok().map(|m| m.dev as u64)
}

/// Record an `EIO` of a write-back of `file` on its filesystem
/// (`mapping_set_error` sets the superblock's too), and pass `r` on.
pub(crate) fn note<T>(file: &File, r: LxResult<T>) -> LxResult<T> {
    if let (Err(LxError::EIO), Some(dev)) = (&r, dev_of(file)) {
        let mut errs = SB_ERR.lock();
        let seq = errs.entry(dev).or_default();
        seq.count = seq.count.wrapping_add(1);
        seq.seen = false;
    }
    r
}

/// `errseq_check_and_advance(&sb->s_wb_err, &file->f_sb_err)`: `EIO` if the
/// filesystem had an error `file` has not been told of. A description that
/// never asked takes the place an `open` would have sampled: before the
/// last error if nobody has seen it yet, at it otherwise.
pub(crate) fn check_and_advance(file: &Arc<File>) -> LxResult<()> {
    let Some(dev) = dev_of(file) else {
        return Ok(());
    };
    let mut errs = SB_ERR.lock();
    let Some(seq) = errs.get_mut(&dev) else {
        return Ok(());
    };
    let key = Arc::as_ptr(file) as usize;
    let mut samples = SAMPLES.lock();
    samples.retain(|_, (w, _)| w.strong_count() > 0);
    let sampled = match samples.get(&key) {
        Some((w, at)) if w.as_ptr() == Arc::as_ptr(file) => *at,
        _ if seq.seen => seq.count,
        _ => seq.count.wrapping_sub(1),
    };
    samples.insert(key, (Arc::downgrade(file), seq.count));
    if sampled == seq.count {
        return Ok(());
    }
    seq.seen = true;
    Err(LxError::EIO)
}
