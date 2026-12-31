//! `/sys/fs/btrfs/features` besides `verity`: what this kernel's btrfs can
//! do, one file per feature, as Linux's `fs/btrfs/sysfs.c` lists them.
//! xfstests asks here before a test that needs a feature
//! (`_require_fs_sysfs_feature_attr`, `_btrfs_compression_algos`:
//! btrfs/354), and `btrfs-progs` before `send --proto`.
//!
//! Only what the in-kernel volume ([`btrfs`]) mounts and keeps: no RAID
//! profile but DUP, no block group tree, no zoned devices. Feature files
//! read `0`, as Linux's do (they say whether the feature may be turned on
//! while mounted); the others say what they are named for.

use alloc::sync::Arc;

use rcore_fs::vfs::{FileType, INode};

use super::Pseudo;

/// Everything the directory lists, `verity` first. `compress_lzo` and
/// `compress_zstd`: such extents are read, and a `compress=lzo`/`zstd`
/// mount compresses (with zlib).
pub(super) const NAMES: &[&str] = &[
    "verity",
    "mixed_backref",
    "default_subvol",
    "compress_lzo",
    "compress_zstd",
    "big_metadata",
    "extended_iref",
    "skinny_metadata",
    "no_holes",
    "free_space_tree",
    "simple_quota",
    "supported_checksums",
    "send_stream_version",
    "supported_sectorsizes",
];

/// The file `name` of the directory, but `verity` (the caller's).
pub(super) fn feature(name: &str) -> Option<Arc<dyn INode>> {
    let text = match name {
        "supported_checksums" => "crc32c\n",
        "send_stream_version" => "1\n",
        "supported_sectorsizes" => "4096\n",
        n if NAMES[1..].contains(&n) => "0\n",
        _ => return None,
    };
    let at = NAMES.iter().position(|&n| n == name).unwrap_or(0);
    Some(Arc::new(
        Pseudo::new(text, FileType::File).numbered(super::ino::FS_BTRFS_FEATURE + at),
    ))
}

#[cfg(test)]
mod tests {
    use super::super::SYS_ROOT;
    use alloc::string::String;

    fn read(path: &str) -> String {
        let node = SYS_ROOT.lookup(path).unwrap();
        String::from_utf8(super::super::tree_tests::contents(&node)).unwrap()
    }

    #[test]
    fn features_say_what_the_volume_takes() {
        assert_eq!(read("fs/btrfs/features/no_holes"), "0\n");
        assert_eq!(read("fs/btrfs/features/compress_zstd"), "0\n");
        assert_eq!(read("fs/btrfs/features/verity"), "0\n");
        assert_eq!(read("fs/btrfs/features/send_stream_version"), "1\n");
        assert!(SYS_ROOT.lookup("fs/btrfs/features/raid56").is_err());
        assert!(SYS_ROOT
            .lookup("fs/btrfs/features/block_group_tree")
            .is_err());
    }
}
