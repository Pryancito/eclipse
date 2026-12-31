//! Multiple mount protection (`mmp`): a block the mounting host stamps
//! with a sequence number, so another host (or e2fsck) sees the volume is
//! in use. Only this kernel uses the disk, so no one is waited for: the
//! block is checked, claimed at a read-write mount and marked clean at
//! unmount, as Linux leaves it.

use crate::crc::crc32c;
use crate::fs::Ext4;
use crate::layout::*;
use crate::{le, Error, Result};

const MMP_MAGIC: u32 = 0x004D_4D50;
/// Unmounted cleanly.
const MMP_SEQ_CLEAN: u32 = 0xFF4D_4D50;
/// e2fsck has it.
const MMP_SEQ_FSCK: u32 = 0xE24D_4D50;
/// The largest number a mount stamps.
const MMP_SEQ_MAX: u32 = 0xE24D_4D4F;
const S_MMP_BLOCK: usize = 0x168;
const MMP_CSUM: usize = 1020;

impl Ext4 {
    fn mmp_block(&self) -> Option<u64> {
        (self.incompat() & INCOMPAT_MMP != 0).then(|| {
            le::u32(&self.sb, S_MMP_BLOCK) as u64
                | (le::u32(&self.sb, S_MMP_BLOCK + 4) as u64) << 32
        })
    }

    /// The MMP block, checked as `ext4_multi_mount_protect` reads it: a
    /// bad magic or checksum refuses the mount (ext4/011), as does a
    /// running e2fsck.
    fn mmp_read(&mut self, b: u64) -> Result<alloc::vec::Vec<u8>> {
        if b < self.first_data_block || b >= self.blocks_count {
            return Err(Error::Corrupt("MMP block number"));
        }
        let mut buf = alloc::vec![0u8; self.bs];
        self.dev.read_at(b * self.bs as u64, &mut buf)?;
        if le::u32(&buf, 0) != MMP_MAGIC {
            return Err(Error::Corrupt("MMP magic"));
        }
        if self.csum && le::u32(&buf, MMP_CSUM) != crc32c(self.seed, &buf[..MMP_CSUM]) {
            return Err(Error::Corrupt("MMP checksum"));
        }
        Ok(buf)
    }

    fn mmp_write(&mut self, b: u64, mut buf: alloc::vec::Vec<u8>, seq: u32) -> Result<()> {
        let (s, _) = self.now();
        le::put32(&mut buf, 4, seq);
        le::put32(&mut buf, 8, s as u32);
        le::put32(&mut buf, 12, (s >> 32) as u32);
        buf[16..80].fill(0);
        buf[16..23].copy_from_slice(b"eclipse");
        if self.csum {
            let c = crc32c(self.seed, &buf[..MMP_CSUM]);
            le::put32(&mut buf, MMP_CSUM, c);
        }
        self.dev.write_at(b * self.bs as u64, &buf)?;
        self.dev.sync()
    }

    /// At a read-write mount: the volume is this host's from now on.
    pub(crate) fn mmp_claim(&mut self) -> Result<()> {
        let Some(b) = self.mmp_block() else {
            return Ok(());
        };
        let buf = self.mmp_read(b)?;
        let seq = le::u32(&buf, 4);
        if seq == MMP_SEQ_FSCK {
            log::warn!("ext4: e2fsck is running on the volume (MMP)");
            return Err(Error::Busy);
        }
        // A number that is not the last one, nor a reserved one.
        let (s, n) = self.now();
        let mut new = ((s as u32) ^ n.rotate_left(7) ^ seq.rotate_left(11)) % MMP_SEQ_MAX;
        if new == 0 || new == seq {
            new = new.wrapping_add(1).max(1);
        }
        self.mmp_write(b, buf, new)
    }

    /// At unmount: the block says clean.
    pub(crate) fn mmp_release(&mut self) -> Result<()> {
        if self.read_only {
            return Ok(());
        }
        let Some(b) = self.mmp_block() else {
            return Ok(());
        };
        let buf = self.mmp_read(b)?;
        self.mmp_write(b, buf, MMP_SEQ_CLEAN)
    }
}
