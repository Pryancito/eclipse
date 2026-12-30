//! `mount -o subvol=PATH` and `-o subvolid=ID`: the volume's one
//! filesystem, seen from a subvolume's root directory. Linux keeps one
//! superblock per device and gives such a mount another root dentry; here
//! it is a thin view over the same [`BtrfsMountFs`] whose only difference is
//! [`FileSystem::root_inode`].

use alloc::sync::Arc;

use rcore_fs::vfs::{FileSystem, FsError, FsInfo, INode, Result};

use super::btrfs_mount::{btrfs_of, BtrfsMountFs};

/// The id of the top-level subvolume (`BTRFS_FS_TREE_OBJECTID`).
const TOP_LEVEL: u64 = 5;

struct SubvolView {
    fs: Arc<BtrfsMountFs>,
    root: u64,
}

impl FileSystem for SubvolView {
    fn sync(&self) -> Result<()> {
        self.fs.sync()
    }

    fn root_inode(&self) -> Arc<dyn INode> {
        self.fs.inode_of(self.root)
    }

    fn info(&self) -> FsInfo {
        self.fs.info()
    }

    fn updates_atime(&self) -> bool {
        self.fs.updates_atime()
    }

    fn shutdown(&self, flags: u32) -> Result<()> {
        self.fs.shutdown(flags)
    }

    fn is_shut_down(&self) -> bool {
        self.fs.is_shut_down()
    }
}

/// What `subvol=` and `subvolid=` in `data` ask for, the last of each
/// winning as in Linux's option parser.
fn wanted(data: &str) -> Result<(Option<&str>, Option<u64>)> {
    let (mut path, mut id) = (None, None);
    for o in data.split(',').map(str::trim) {
        if let Some(p) = o.strip_prefix("subvol=") {
            path = Some(p);
        } else if let Some(n) = o.strip_prefix("subvolid=") {
            // `subvolid=0` is the top level too (Linux maps 0 to 5).
            let n: u64 = n.parse().map_err(|_| FsError::InvalidParam)?;
            id = Some(if n == 0 { TOP_LEVEL } else { n });
        }
    }
    Ok((path, id))
}

/// `fs` (a btrfs just opened or shared) as `data`'s `subvol=` / `subvolid=`
/// asks to see it, the default subvolume when neither is given: unchanged
/// when that is the top level. A path that is missing is `ENOENT`; one that is not a subvolume's
/// root, or that is not the subvolume `subvolid=` names, is `EINVAL`.
pub(crate) fn subvol_view(fs: Arc<dyn FileSystem>, data: &str) -> Result<Arc<dyn FileSystem>> {
    let (path, mut id) = wanted(data)?;
    let (btrfs, top) = btrfs_of(&fs.root_inode()).ok_or(FsError::NotSupported)?;
    if path.is_none() && id.is_none() {
        // The default subvolume (`btrfs subvolume set-default`).
        match btrfs.locked().default_subvol() {
            Ok(TOP_LEVEL) | Err(_) => return Ok(fs),
            Ok(d) => id = Some(d),
        }
    }
    let root = btrfs.subvol_root(top, path, id)?;
    if root == top {
        return Ok(fs);
    }
    Ok(Arc::new(SubvolView { fs: btrfs, root }))
}

impl BtrfsMountFs {
    /// The root directory handle the options name, from the top level `top`.
    fn subvol_root(&self, top: u64, path: Option<&str>, id: Option<u64>) -> Result<u64> {
        let mut fs = self.locked();
        let by_path = match path {
            Some(p) => {
                let mut at = top;
                for name in p.split('/').filter(|c| !c.is_empty() && *c != ".") {
                    at = fs.lookup(at, name).map_err(super::btrfs_mount::map_err)?;
                }
                if btrfs::ino_objectid(at) != fs.root_ino() {
                    return Err(FsError::InvalidParam);
                }
                Some(at)
            }
            None => None,
        };
        let by_id = match id {
            Some(TOP_LEVEL) => Some(top),
            Some(n) => {
                if !fs
                    .subvolumes()
                    .map_err(super::btrfs_mount::map_err)?
                    .contains(&n)
                {
                    return Err(FsError::EntryNotFound);
                }
                Some(fs.subvol_root_ino(n))
            }
            None => None,
        };
        match (by_path, by_id) {
            (Some(a), Some(b)) if a != b => Err(FsError::InvalidParam),
            (Some(a), _) | (None, Some(a)) => Ok(a),
            (None, None) => Ok(top),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::block_mount::MountBackend;
    use crate::fs::btrfs_mount::byte_name_tests::Formatter;
    use crate::fs::eclipsefs_mount::testdisk::RamDisk;
    use alloc::string::String;
    use lock::Mutex;
    use rcore_fs::vfs::FileType;

    fn names(dir: &Arc<dyn INode>) -> alloc::vec::Vec<String> {
        let mut v = alloc::vec::Vec::new();
        let mut i = 2;
        while let Ok(n) = dir.get_entry(i) {
            v.push(n);
            i += 1;
        }
        v.sort();
        v
    }

    /// `subvol=` and `subvolid=` show the subvolume's own files at the
    /// mount's root, and the same disk's top level still holds the subvolume.
    #[test]
    fn a_subvolume_mount_starts_at_the_subvolume() {
        let disk = Arc::new(RamDisk {
            bytes: Mutex::new(alloc::vec![0u8; 32 * 1024 * 1024]),
        });
        let opts = btrfs::mkfs::MkfsOptions {
            label: "B".into(),
            fsid: [9; 16],
            chunk_uuid: [1; 16],
            dev_uuid: [2; 16],
            subvol_uuid: [3; 16],
            now: (1_700_000_000, 0),
        };
        btrfs::mkfs::format(&Formatter(disk.clone()), &opts).unwrap();
        let fs: Arc<dyn FileSystem> =
            BtrfsMountFs::open(&MountBackend::Block(disk), false).unwrap();
        let top = fs.root_inode();
        let (b, top_ino) = btrfs_of(&top).unwrap();
        let id = {
            let mut v = b.locked();
            let id = v.subvol_create(top_ino, "sv").unwrap();
            let sv = v.subvol_root_ino(id);
            v.create(sv, "inside", btrfs::FileKind::Regular, 0o644, 0)
                .unwrap();
            id
        };
        b.forget_dirs();
        top.create("outside", FileType::File, 0o644).unwrap();

        let by_path = subvol_view(fs.clone(), "rw,subvol=/sv").unwrap();
        assert_eq!(names(&by_path.root_inode()), ["inside"]);
        let by_id = subvol_view(fs.clone(), &alloc::format!("subvolid={}", id)).unwrap();
        assert_eq!(names(&by_id.root_inode()), ["inside"]);
        let both = alloc::format!("subvol=sv,subvolid={}", id);
        assert!(subvol_view(fs.clone(), &both).is_ok());
        assert_eq!(
            names(&subvol_view(fs.clone(), "subvolid=5").unwrap().root_inode()),
            ["outside", "sv"]
        );

        assert_eq!(
            subvol_view(fs.clone(), "subvol=nope").err(),
            Some(FsError::EntryNotFound)
        );
        assert_eq!(
            subvol_view(fs.clone(), "subvol=outside").err(),
            Some(FsError::InvalidParam)
        );
        assert_eq!(
            subvol_view(fs.clone(), "subvol=sv,subvolid=5").err(),
            Some(FsError::InvalidParam)
        );
        assert_eq!(
            subvol_view(fs.clone(), "subvolid=999").err(),
            Some(FsError::EntryNotFound)
        );
    }

    #[test]
    fn the_last_option_of_each_kind_wins() {
        assert_eq!(
            wanted("rw,subvol=a,subvol=b/c").unwrap(),
            (Some("b/c"), None)
        );
        assert_eq!(wanted("subvolid=0").unwrap(), (None, Some(5)));
        assert_eq!(wanted("subvolid=257,noatime").unwrap(), (None, Some(257)));
        assert!(wanted("subvolid=x").is_err());
        assert_eq!(wanted("").unwrap(), (None, None));
    }
}
