//! ext4 as a [`Tree`]: the code is `vendor/ext4-rs`, which writes the
//! volume's blocks where they are ([`Tree::IN_PLACE`]), as btrfs's does.

use std::sync::Arc;

use eclipsefs::ioctl::{XattrReply, XattrRequest};
use ext4::xattr::{full_name, split_name, XATTR_CREATE, XATTR_REPLACE};
use ext4::{Ext4, FileKind};
use fatserve::disk::Blocks;

use crate::dev::Dev;
use crate::path_bytes::{bytes_to_path, path_to_bytes as on_disk};
use crate::tree::{Entry, Kind, Numbers, Stat, Tree};
use crate::volume::Errno;

fn errno(e: ext4::Error) -> Errno {
    e.errno()
}

fn wall_clock() -> (u64, u32) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    (now.as_secs(), now.subsec_nanos())
}

impl Tree for Ext4 {
    const NAME: &'static str = "ext4";
    const MAGIC: u64 = 0xef53;
    const IN_PLACE: bool = true;

    fn mount<B: Blocks + Send + 'static>(dev: Dev<B>, read_only: bool) -> Result<Self, String> {
        let dev: Arc<dyn ext4::BlockDevice> = Arc::new(dev);
        let mut fs = Ext4::mount(dev, read_only).map_err(|e| format!("{e:?}"))?;
        // The keys of an encrypted volume are the kernel's (its keyrings,
        // the ioctls of `fs/fscrypt.rs`), and so are the checks of a verity
        // file's reads and the quota: refused here, the mount is the
        // kernel's own.
        if fs.has_feature_encrypt() {
            return Err(String::from("encrypted volume: the kernel mounts it"));
        }
        if fs.has_feature_verity() {
            return Err(String::from("volume with verity: the kernel mounts it"));
        }
        // Disk quota is `quotactl`'s, which reaches the kernel's mount.
        if fs.has_quota_feature() {
            return Err(String::from("volume with quota: the kernel mounts it"));
        }
        // The kernel's mount marks the MMP block clean at its unmount.
        if fs.has_feature_mmp() {
            let _ = fs.unmount();
            return Err(String::from("volume with mmp: the kernel mounts it"));
        }
        fs.set_clock(wall_clock);
        Ok(fs)
    }

    fn prepare(&mut self) -> Result<bool, Errno> {
        Ok(false)
    }

    fn generation(&self) -> u64 {
        0
    }

    fn sync(&mut self) -> Result<(), Errno> {
        Ext4::sync(self).map_err(errno)
    }

    fn root_ino(&self) -> u64 {
        Ext4::root_ino(self)
    }

    fn lookup(&mut self, dir: u64, name: &str) -> Result<u64, Errno> {
        Ext4::lookup(self, dir, &*on_disk(name)).map_err(errno)
    }

    fn stat(&mut self, ino: u64) -> Result<Stat, Errno> {
        let st = Ext4::stat(self, ino).map_err(errno)?;
        let kind = match st.kind {
            FileKind::Regular => Kind::Regular,
            FileKind::Dir => Kind::Dir,
            FileKind::Symlink => Kind::Symlink,
            FileKind::Fifo => Kind::Fifo,
            FileKind::Socket => Kind::Socket,
            FileKind::CharDevice | FileKind::BlockDevice => Kind::Device,
        };
        Ok(Stat {
            kind,
            mode: st.mode,
            nlink: st.nlink,
            uid: st.uid,
            gid: st.gid,
            size: st.size,
            rdev: st.rdev,
            atime: st.atime.0,
            mtime: st.mtime.0,
            ctime: st.ctime.0,
        })
    }

    fn readdir(&mut self, dir: u64) -> Result<Vec<Entry>, Errno> {
        Ok(Ext4::readdir(self, dir)
            .map_err(errno)?
            .into_iter()
            .map(|e| Entry {
                ino: e.ino,
                name: bytes_to_path(&e.name_bytes).into_owned(),
            })
            .collect())
    }

    fn read(&mut self, ino: u64, offset: u64, out: &mut [u8]) -> Result<usize, Errno> {
        Ext4::read(self, ino, offset, out).map_err(errno)
    }

    fn read_link(&mut self, ino: u64) -> Result<Vec<u8>, Errno> {
        Ext4::read_link(self, ino).map_err(errno)
    }

    fn write(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<usize, Errno> {
        Ext4::write(self, ino, offset, data).map_err(errno)
    }

    fn write_symlink(&mut self, ino: u64, offset: u64, data: &[u8]) -> Result<usize, Errno> {
        Ext4::write_symlink(self, ino, offset, data).map_err(errno)
    }

    fn create(&mut self, dir: u64, name: &str, kind: Kind, perms: u32) -> Result<u64, Errno> {
        let kind = match kind {
            Kind::Regular => FileKind::Regular,
            Kind::Dir => FileKind::Dir,
            Kind::Symlink => FileKind::Symlink,
            Kind::Fifo => FileKind::Fifo,
            Kind::Socket => FileKind::Socket,
            Kind::Device => return Err(libc::EOPNOTSUPP),
        };
        Ext4::create(self, dir, &*on_disk(name), kind, perms, 0).map_err(errno)
    }

    fn unlink(&mut self, dir: u64, name: &str) -> Result<(), Errno> {
        Ext4::unlink(self, dir, &*on_disk(name)).map_err(errno)
    }

    fn rename(&mut self, from: u64, name: &str, to: u64, to_name: &str) -> Result<(), Errno> {
        Ext4::rename(self, from, &*on_disk(name), to, &*on_disk(to_name)).map_err(errno)
    }

    fn truncate(&mut self, ino: u64, len: u64) -> Result<(), Errno> {
        Ext4::truncate(self, ino, len).map_err(errno)
    }

    fn set_attr(
        &mut self,
        ino: u64,
        perms: Option<u32>,
        uid: Option<u32>,
        gid: Option<u32>,
        mtime: Option<i64>,
    ) -> Result<(), Errno> {
        Ext4::set_attr(self, ino, perms, uid, gid, None, mtime.map(|s| (s, 0))).map_err(errno)
    }

    fn numbers(&self) -> Numbers {
        let st = self.fsinfo();
        Numbers {
            block_size: st.block_size,
            total_bytes: st.total_bytes,
            bytes_used: st.bytes_used,
        }
    }

    const EXTRAS: bool = true;

    fn xattr(
        &mut self,
        ino: u64,
        req: XattrRequest<'_>,
        read_only: bool,
        euid: u32,
        admin: bool,
    ) -> Result<XattrReply, Errno> {
        let name = match req {
            XattrRequest::Get(n) | XattrRequest::Set { name: n, .. } | XattrRequest::Remove(n) => n,
            XattrRequest::List => "",
        };
        if name.starts_with("trusted.") && !admin {
            return Err(libc::EPERM);
        }
        let split = |n: &str| split_name(n.as_bytes()).map(|(i, r)| (i, r.to_vec()));
        if req.changes() {
            if read_only {
                return Err(libc::EROFS);
            }
            let st = Ext4::stat(self, ino).map_err(errno)?;
            if st.uid != euid && !admin {
                return Err(libc::EPERM);
            }
            if name.starts_with("user.") && !matches!(st.kind, FileKind::Regular | FileKind::Dir) {
                return Err(libc::EPERM);
            }
        }
        Ok(match req {
            XattrRequest::List => {
                let mut names = Vec::new();
                for x in self.xattr_list(ino).map_err(errno)? {
                    if x.index == ext4::xattr::INDEX_TRUSTED && !admin {
                        continue;
                    }
                    if let Some(full) = full_name(x.index, &x.name) {
                        names.extend_from_slice(&full);
                        names.push(0);
                    }
                }
                XattrReply::Names(names)
            }
            XattrRequest::Get(n) => {
                let (i, rest) = split(n).ok_or(libc::EOPNOTSUPP)?;
                XattrReply::Value(self.xattr_get(ino, i, &rest).map_err(errno)?)
            }
            XattrRequest::Set { name, value, flags } => {
                let (i, rest) = split(name).ok_or(libc::EOPNOTSUPP)?;
                let flags = flags & (XATTR_CREATE | XATTR_REPLACE);
                self.xattr_set(ino, i, &rest, Some(value), flags)
                    .map_err(errno)?;
                XattrReply::Done
            }
            XattrRequest::Remove(name) => {
                let (i, rest) = split(name).ok_or(libc::EOPNOTSUPP)?;
                self.xattr_set(ino, i, &rest, None, 0).map_err(errno)?;
                XattrReply::Done
            }
        })
    }
}
