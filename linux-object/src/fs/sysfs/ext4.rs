//! `/sys/fs/ext4/features` (`fs/ext4/sysfs.c`): what this kernel's ext4
//! does, one file per feature, each reading `supported`. xfstests asks for
//! `encryption` and `verity` there (`_require_scratch_verity`).

use alloc::sync::Arc;

use rcore_fs::vfs::{FileType, INode};

use super::Pseudo;

pub(super) const NAMES: &[&str] = &[
    "lazy_itable_init",
    "batched_discard",
    "meta_bg_resize",
    "encryption",
    "metadata_csum_seed",
    "verity",
];

/// The file `name` of the directory.
pub(super) fn feature(name: &str) -> Option<Arc<dyn INode>> {
    let at = NAMES.iter().position(|f| *f == name)?;
    Some(Arc::new(
        Pseudo::new("supported\n", FileType::File).numbered(super::ino::FS_EXT4_FEATURE + 1 + at),
    ))
}
